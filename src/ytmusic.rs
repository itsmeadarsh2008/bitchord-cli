//! YouTube Music source: search via `ytmapi-rs`, audio via `rusty_ytdl`.
//!
//! All network work runs on background threads with a private tokio runtime,
//! so the TUI never blocks. Search results and download progress are
//! delivered over `std::sync::mpsc` channels that the app pumps each tick.
//!
//! Downloaded audio is cached under `~/.cache/bitchord/yt/<video_id>.m4a`
//! and then played through the regular Symphonia pipeline, which means
//! seeking, duration probing and gapless-ish queueing all work unchanged.
//! Only non-WebM audio is fetched because Symphonia cannot decode Opus.

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

/// Search timeout: fail fast when offline instead of hanging the UI.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Bytes per download progress report.
const CHUNK_SIZE: u64 = 256 * 1024;

/// One song from YouTube Music search results.
#[derive(Debug, Clone)]
pub struct YtSong {
    /// YouTube video id (stable cache key).
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Duration label from the API, e.g. "3:45".
    pub duration: String,
    pub plays: String,
    /// Largest advertised thumbnail URL, empty when none.
    pub art_url: String,
}

impl YtSong {
    /// Duration in seconds parsed from the API's `m:ss` label.
    pub fn duration_secs(&self) -> Option<f64> {
        parse_duration_label(&self.duration)
    }
}

/// Parse `m:ss` / `h:mm:ss` labels from the YouTube Music API.
pub fn parse_duration_label(label: &str) -> Option<f64> {
    let parts: Vec<&str> = label.trim().split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let mut total: f64 = 0.0;
    for part in parts {
        let n: f64 = part.parse().ok()?;
        if !(0.0..60.0).contains(&n) && total > 0.0 {
            // Minutes/hours part may exceed 59 only as the leading component.
        }
        total = total * 60.0 + n;
    }
    if total > 0.0 {
        Some(total)
    } else {
        None
    }
}

/// Progress updates from a background download.
#[derive(Debug, Clone)]
pub enum DownloadProgress {
    Started {
        total_bytes: Option<u64>,
    },
    Progress {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Done {
        path: PathBuf,
    },
    Failed {
        message: String,
    },
}

/// 0.0–1.0 download progress ratio from byte counts.
pub fn progress_ratio(downloaded: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (downloaded as f64 / total as f64).clamp(0.0, 1.0)
    }
}

/// Search results delivered from the background thread.
#[derive(Debug)]
pub enum SearchOutcome {
    Ok { songs: Vec<YtSong> },
    Err { message: String },
}

/// Logged-in session for YouTube, via `BITCHORD_COOKIES` pointing at a
/// Netscape-format cookies file (exported from a browser). Authenticated
/// requests dodge throttling, age gates and login walls that stop anonymous
/// clients — the same reason the upstream app supports sign-in.
pub fn cookie_file() -> Option<String> {
    std::env::var("BITCHORD_COOKIES")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Proof-of-origin tokens for YouTube, via `BITCHORD_PO_TOKEN`.
///
/// One or comma-separated `client.context+token` values (e.g.
/// `web.gvs+TOKEN,android.gvs+TOKEN`), the format yt-dlp documents for
/// `--extractor-args youtube:po_token=…`. Passed straight through to yt-dlp
/// on both the download and mpv paths.
pub fn po_tokens() -> Vec<String> {
    std::env::var("BITCHORD_PO_TOKEN")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Hint appended to failures that are caused by auth/network refusals.
pub fn auth_hint(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    if lower.contains("signature solving failed")
        || lower.contains("n challenge solving failed")
        || lower.contains("javascript runtime")
        || lower.contains("js runtime")
        || lower.contains("only images are available")
    {
        return " — yt-dlp could not solve YouTube's player challenge; install Node.js and update yt-dlp (2026.11.23 or newer)";
    }
    if lower.contains("page needs to be reloaded") || lower.contains("cannot access local variable")
    {
        // The old tv_downgraded extraction path answers this way.
        return " — yt-dlp is too old for YouTube's current TV client; update yt-dlp (2026.11.23 or newer)";
    }
    if lower.contains("requested format is not available") {
        return " — no playable audio format was found; update yt-dlp and keep BITCHORD_COOKIES fresh";
    }
    if [
        "sign in",
        "log in",
        "login",
        "age",
        "confirm your age",
        "premium",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return " — sign in via BITCHORD_COOKIES to unlock it";
    }
    if lower.contains("http error 403") || lower.contains("403: forbidden") {
        return " — YouTube is throttling anonymous playback; set BITCHORD_COOKIES for full tracks";
    }
    ""
}

/// JavaScript runtime for yt-dlp's EJS challenge solver.
///
/// `BITCHORD_JS_RUNTIME` overrides the name or path; otherwise the first of
/// `node`, `deno` or `bun` on `PATH` wins. Without a runtime yt-dlp can only
/// use the clients that need no signature solving, which on current YouTube
/// often means no audio formats at all.
pub fn js_runtime() -> Option<String> {
    if let Ok(value) = std::env::var("BITCHORD_JS_RUNTIME") {
        let value = value.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    ["node", "deno", "bun"]
        .iter()
        .find(|name| command_on_path(name))
        .map(|name| (*name).to_string())
}

fn command_on_path(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
}

/// Build the `--extractor-args` value shared by the yt-dlp download and mpv
/// paths, or `None` when there is nothing to pass.
///
/// PO tokens must travel in one value: repeated `--extractor-args youtube:…`
/// flags override each other (same extractor), and mpv's
/// `--ytdl-raw-options` list keeps only one value per key.
fn build_extractor_args(tokens: &[String]) -> Option<String> {
    (!tokens.is_empty()).then(|| format!("youtube:po_token={}", tokens.join(",")))
}

/// Extractor args for the current environment's PO tokens.
pub fn ytdlp_extractor_args() -> Option<String> {
    build_extractor_args(&po_tokens())
}

/// Cache directory for downloaded YouTube audio.
pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".cache").join("bitchord").join("yt")
}

/// Where a video id's audio lives once downloaded.
pub fn cached_path(video_id: &str) -> PathBuf {
    cache_dir().join(format!("{video_id}.m4a"))
}

/// True when the video id is already fully downloaded.
pub fn is_cached(video_id: &str) -> bool {
    let p = cached_path(video_id);
    p.is_file() && p.metadata().map(|m| m.len() > 0).unwrap_or(false)
}

// -- Resolved stream URLs -------------------------------------------------
// One yt-dlp extraction (`-g`) yields a direct googlevideo URL that both
// instant playback (mpv loadfile) and the cache download can reuse, so
// browsing/preloading pays the extraction cost once, ahead of time.

type StreamCache =
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, (String, u64)>>>;

fn stream_cache() -> &'static StreamCache {
    static CACHE: std::sync::OnceLock<StreamCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()))
    })
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fresh cached direct stream URL for `video_id`, if one was resolved.
pub fn cached_stream_url(video_id: &str) -> Option<String> {
    let mut map = stream_cache().lock().unwrap_or_else(|e| e.into_inner());
    let (url, expires) = map.get(video_id)?;
    if *expires > now_unix() + 120 {
        Some(url.clone())
    } else {
        map.remove(video_id);
        None
    }
}

fn cache_stream_url(video_id: &str, url: String) {
    let expires = stream_expiry(&url);
    stream_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(video_id.to_string(), (url, expires));
}

/// Drop a cached URL (e.g. after a 403 from it).
pub fn invalidate_stream_url(video_id: &str) {
    stream_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(video_id);
}

fn stream_expiry(url: &str) -> u64 {
    if let Some(pos) = url.find("expire=") {
        let digits: String = url[pos + 7..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(exp) = digits.parse::<u64>() {
            return exp;
        }
    }
    now_unix() + 3600
}

/// Background resolver: one thread owning a request channel. Each id is
/// resolved once (duplicates hit the cache check) via `yt-dlp -g`.
pub fn spawn_stream_resolver() -> mpsc::Sender<String> {
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::Builder::new()
        .name("bitchord-yt-resolve".to_string())
        .spawn(move || {
            while let Ok(video_id) = rx.recv() {
                if cached_stream_url(&video_id).is_some() {
                    continue;
                }
                if let Some(url) = resolve_stream_url(&video_id) {
                    cache_stream_url(&video_id, url);
                }
            }
        })
        .ok();
    tx
}

fn resolve_stream_url(video_id: &str) -> Option<String> {
    let cmd = std::env::var("BITCHORD_YTDLP").unwrap_or_else(|_| "yt-dlp".to_string());
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut args: Vec<String> = vec![
        "--no-playlist".into(),
        "--no-warnings".into(),
        "-f".into(),
        "bestaudio".into(),
        "--socket-timeout".into(),
        "15".into(),
        "--retries".into(),
        "1".into(),
    ];
    if let Some(runtime) = js_runtime() {
        args.push("--js-runtimes".into());
        args.push(runtime);
        args.push("--remote-components".into());
        args.push("ejs:github".into());
    }
    if let Some(cookies) = cookie_file() {
        args.push("--cookies".into());
        args.push(cookies);
    }
    if let Some(extractor_args) = ytdlp_extractor_args() {
        args.push("--extractor-args".into());
        args.push(extractor_args);
    }
    args.push("-g".into());
    args.push("--".into());
    args.push(url);
    let out = std::process::Command::new(&cmd).args(&args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().map(|l| l.trim().to_string()).find(|l| {
        l.starts_with("http") && (l.contains("googlevideo") || l.contains("videoplayback"))
    })
}

/// Shared YouTube client: API handle + HTTP client + tokio runtime.
#[derive(Clone)]
pub struct YtClient {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    rt: tokio::runtime::Runtime,
    yt: ytmapi_rs::YtMusic<ytmapi_rs::auth::noauth::NoAuthToken>,
    http: rusty_ytdl::reqwest::Client,
}

impl YtClient {
    /// Build the client. Touches the network (unauthenticated handshake),
    /// so callers should treat failure as "YouTube unavailable".
    pub fn new() -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("bitchord-yt")
            .build()
            .context("cannot start async runtime")?;
        let yt = rt
            .block_on(ytmapi_rs::YtMusic::new_unauthenticated())
            .context("cannot reach YouTube Music (are you online?)")?;
        let http = rusty_ytdl::reqwest::Client::new();
        Ok(Self {
            inner: Arc::new(ClientInner { rt, yt, http }),
        })
    }

    /// Search YouTube Music songs in the background. The receiver gets
    /// exactly one [`SearchOutcome`].
    pub fn search(&self, query: String) -> mpsc::Receiver<SearchOutcome> {
        let (tx, rx) = mpsc::channel();
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("bitchord-yt-search".to_string())
            .spawn(move || {
                let outcome = inner.rt.block_on(async {
                    tokio::time::timeout(SEARCH_TIMEOUT, inner.yt.search_songs(query.clone()))
                        .await
                        .map_err(|_| "search timed out".to_string())
                        .and_then(|r| r.map_err(|e| format!("search failed: {e}")))
                });
                let outcome = match outcome {
                    Ok(songs) => SearchOutcome::Ok {
                        songs: songs.iter().map(YtSong::from_api).collect(),
                    },
                    Err(message) => SearchOutcome::Err { message },
                };
                let _ = tx.send(outcome);
            })
            .expect("cannot spawn search thread");
        rx
    }

    /// Download a song's audio in the background, reporting progress.
    /// Already-cached songs report [`DownloadProgress::Done`] immediately.
    pub fn download(&self, video_id: String) -> mpsc::Receiver<DownloadProgress> {
        let (tx, rx) = mpsc::channel();
        if is_cached(&video_id) {
            let _ = tx.send(DownloadProgress::Done {
                path: cached_path(&video_id),
            });
            return rx;
        }
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("bitchord-yt-dl".to_string())
            .spawn(move || {
                let result = inner
                    .rt
                    .block_on(download_song(&inner.http, video_id.clone(), &tx));
                if let Err(e) = result {
                    // The inner error already identifies the video and both
                    // tiers; pass it through unchanged.
                    let _ = tx.send(DownloadProgress::Failed {
                        message: format!("{e:#}"),
                    });
                }
            })
            .expect("cannot spawn download thread");
        rx
    }

    /// Fetch display metadata (title/artist/duration) for cached ids that
    /// lack it, in the background. Results are written to sidecar files
    /// and also returned so the UI can patch its list in place.
    pub fn fill_metadata(&self, ids: Vec<String>) -> mpsc::Receiver<Vec<(String, YtMeta)>> {
        let (tx, rx) = mpsc::channel();
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("bitchord-yt-meta".to_string())
            .spawn(move || {
                let results = inner.rt.block_on(async {
                    let mut out = Vec::new();
                    for id in &ids {
                        use ytmapi_rs::common::{VideoID, YoutubeID};
                        let vid = VideoID::from_raw(id.clone());
                        let fetched = tokio::time::timeout(
                            Duration::from_secs(20),
                            inner.yt.get_watch_playlist_from_video_id(&vid),
                        )
                        .await;
                        if let Ok(Ok(tracks)) = fetched {
                            use ytmapi_rs::common::YoutubeID;
                            let hit = tracks
                                .iter()
                                .find(|t| t.video_id.get_raw() == id.as_str())
                                .or_else(|| tracks.first());
                            if let Some(t) = hit {
                                let meta = YtMeta {
                                    title: t.title.clone(),
                                    artist: t.author.clone(),
                                    duration_secs: parse_duration_label(&t.duration),
                                    art_url: t
                                        .thumbnails
                                        .iter()
                                        .max_by_key(|th| th.width)
                                        .map(|th| th.url.clone())
                                        .unwrap_or_default(),
                                };
                                write_meta_values(
                                    id,
                                    &meta.title,
                                    &meta.artist,
                                    "",
                                    meta.duration_secs,
                                    &meta.art_url,
                                );
                                out.push((id.clone(), meta));
                            }
                        }
                    }
                    out
                });
                let _ = tx.send(results);
            })
            .expect("cannot spawn metadata thread");
        rx
    }
}

/// Display metadata for a cached YouTube track.
#[derive(Debug, Clone)]
pub struct YtMeta {
    pub title: String,
    pub artist: String,
    pub duration_secs: Option<f64>,
    pub art_url: String,
}

impl YtSong {
    fn from_api(s: &ytmapi_rs::parse::SearchResultSong) -> Self {
        use ytmapi_rs::common::YoutubeID;
        Self {
            video_id: s.video_id.get_raw().to_string(),
            title: s.title.clone(),
            artist: s.artist.clone(),
            album: s.album.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
            duration: s.duration.clone(),
            plays: s.plays.clone(),
            art_url: s
                .thumbnails
                .iter()
                .max_by_key(|t| t.width)
                .map(|t| t.url.clone())
                .unwrap_or_default(),
        }
    }

    /// View a search hit as a playable [`Track`](crate::library::Track).
    /// The file may not exist yet — the app downloads it on play.
    pub fn to_track(&self) -> crate::library::Track {
        crate::library::Track {
            path: cached_path(&self.video_id),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration_secs: self.duration_secs(),
            source: crate::library::TrackSource::YouTube {
                video_id: self.video_id.clone(),
            },
            detail: self.plays.clone(),
            art_url: self.art_url.clone(),
        }
    }
}

/// Previously downloaded songs, newest first, as playable tracks.
/// Downloaded audio carries no title/artist tags (yt-dlp writes none and
/// the transcode strips any), so sidecar metadata written at download
/// time is applied over the file probe.
pub fn load_cache() -> Vec<crate::library::Track> {
    let mut tracks = crate::library::scan_library(&cache_dir());
    for t in &mut tracks {
        if let Some(stem) = t.path.file_stem().and_then(|s| s.to_str()) {
            let stem = stem.to_string();
            if let Some((title, artist, album, dur, art_url)) = read_meta(&stem) {
                if !title.is_empty() {
                    t.title = title;
                }
                if !artist.is_empty() {
                    t.artist = artist;
                }
                if !album.is_empty() {
                    t.album = album;
                }
                if t.duration_secs.is_none() {
                    t.duration_secs = dur;
                }
                if !art_url.is_empty() {
                    t.art_url = art_url;
                }
            }
            t.source = crate::library::TrackSource::YouTube { video_id: stem };
        }
    }
    tracks
}

/// Video ids in `tracks` whose display metadata is incomplete (title is
/// still just the id, or no artwork URL recorded): candidates for a
/// metadata backfill.
pub fn stale_ids(tracks: &[crate::library::Track]) -> Vec<String> {
    tracks
        .iter()
        .filter_map(|t| match &t.source {
            crate::library::TrackSource::YouTube { video_id }
                if t.title == *video_id || t.art_url.is_empty() =>
            {
                Some(video_id.clone())
            }
            _ => None,
        })
        .collect()
}

fn meta_path(video_id: &str) -> PathBuf {
    cache_dir().join(format!("{video_id}.json"))
}

/// Persist display metadata for a cached track, next to its audio file.
pub fn write_meta_values(
    video_id: &str,
    title: &str,
    artist: &str,
    album: &str,
    duration_secs: Option<f64>,
    art_url: &str,
) {
    let dir = cache_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let value = serde_json::json!({
        "title": title,
        "artist": artist,
        "album": album,
        "duration": duration_secs,
        "art_url": art_url,
    });
    let _ = std::fs::write(
        meta_path(video_id),
        serde_json::to_string(&value).unwrap_or_default(),
    );
}

/// Persist metadata from a fully-tagged track (e.g. a search result that
/// was just downloaded).
pub fn write_meta(video_id: &str, track: &crate::library::Track) {
    write_meta_values(
        video_id,
        &track.title,
        &track.artist,
        &track.album,
        track.duration_secs,
        &track.art_url,
    );
}

fn read_meta(video_id: &str) -> Option<(String, String, String, Option<f64>, String)> {
    let text = std::fs::read_to_string(meta_path(video_id)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some((
        v.get("title")?.as_str()?.to_string(),
        v.get("artist")?.as_str().unwrap_or_default().to_string(),
        v.get("album")?.as_str().unwrap_or_default().to_string(),
        v.get("duration").and_then(|d| d.as_f64()),
        v.get("art_url")
            .and_then(|a| a.as_str())
            .unwrap_or_default()
            .to_string(),
    ))
}

/// Artwork URL persisted for a cached track, empty when none recorded.
pub fn art_url_for(video_id: &str) -> String {
    read_meta(video_id)
        .map(|(_, _, _, _, art)| art)
        .unwrap_or_default()
}

/// Direct-downloadable containers: Symphonia reads these natively and the
/// cache keeps them as-is.
fn is_direct_container(path: &std::path::Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .as_deref(),
        Some("m4a" | "mp4" | "m4b")
    )
}

/// Download one song into the cache, taking whatever audio actually works:
///
/// 1. native pure-Rust m4a stream,
/// 2. `yt-dlp` restricted to m4a/mp4,
/// 3. `yt-dlp` best audio of any container, transcoded to m4a with ffmpeg
///    when Symphonia cannot read it directly.
///
/// Sends [`DownloadProgress`] updates along the way and `Done` once a
/// verified-playable file sits at the cache path.
async fn download_song(
    http: &rusty_ytdl::reqwest::Client,
    video_id: String,
    tx: &mpsc::Sender<DownloadProgress>,
) -> Result<()> {
    std::fs::create_dir_all(cache_dir()).context("cannot create cache dir")?;
    let dest = cached_path(&video_id);
    // Scratch stem for yt-dlp (`stem.%(ext)s` keeps the true container).
    let stem = dest.with_extension("dl");

    let native = tokio::time::timeout(
        Duration::from_secs(180),
        download_native(http, &video_id, tx),
    )
    .await
    .map_err(|_| anyhow::anyhow!("download timed out after 180s"))
    .and_then(|r| r);

    // A native download that cannot be decoded is discarded like any other
    // bad container, so yt-dlp still gets a chance to supply a playable one.
    let native_err = match native {
        Ok(()) => match probe_cached_file(&dest) {
            Ok(()) => {
                let _ = tx.send(DownloadProgress::Done { path: dest });
                return Ok(());
            }
            Err(e) => e,
        },
        Err(e) => e,
    };
    let _ = std::fs::remove_file(&dest);
    let _ = std::fs::remove_file(dest.with_extension("m4a.part"));

    // Tier 2: yt-dlp restricted to directly-playable containers. A file
    // that fails the container probe is discarded and tier 3 still runs.
    if let Ok(path) = download_via_ytdlp(
        &video_id,
        "bestaudio[ext=m4a]/bestaudio[ext=mp4]/bestaudio[ext=m4b]",
        &stem,
    ) {
        if probe_cached_file(&path).is_ok() {
            std::fs::rename(&path, &dest).context("cannot finalize cache file")?;
            let _ = tx.send(DownloadProgress::Done { path: dest });
            return Ok(());
        }
        let _ = std::fs::remove_file(&path);
    }

    // Tier 2.5: reuse the stream URL resolved for playback — one
    // extraction serves both, so this is a plain HTTP fetch.
    let mut resolved_file: Option<PathBuf> = None;
    if let Some(url) = cached_stream_url(&video_id) {
        match download_from_url(http, &url, &stem, tx).await {
            Ok(path) => resolved_file = Some(path),
            Err(_) => {
                invalidate_stream_url(&video_id);
                remove_scratch(&stem);
            }
        }
    }

    // Tier 3: whatever audio exists (often opus, which mpv streams fine
    // but Symphonia cannot decode). Transcode it into the cache.
    let any = match resolved_file {
        Some(path) => path,
        None => match download_via_ytdlp(&video_id, "bestaudio", &stem) {
            Ok(path) => path,
            Err(dlp_err) => {
                remove_scratch(&stem);
                return Err(anyhow::anyhow!(
                    "download {video_id} failed ({native_err:#}); yt-dlp: {dlp_err:#}"
                ));
            }
        },
    };
    let finished = (|| -> Result<()> {
        if is_direct_container(&any) {
            probe_cached_file(&any)?;
            std::fs::rename(&any, &dest).context("cannot finalize cache file")?;
        } else if have_ffmpeg() {
            let _ = tx.send(DownloadProgress::Started { total_bytes: None });
            transcode_to_m4a(&any, &dest)?;
            let _ = std::fs::remove_file(&any);
            probe_cached_file(&dest)?;
        } else {
            let ext = any
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("unknown");
            anyhow::bail!(
                "download {video_id}: only {ext} audio is available and ffmpeg is missing — install ffmpeg to cache it (mpv still streams it)"
            );
        }
        Ok(())
    })();
    if finished.is_err() {
        remove_scratch(&stem);
    }
    finished?;

    let _ = tx.send(DownloadProgress::Done { path: dest });
    Ok(())
}

/// Tier 1: fetch the best audio-only (non-WebM) stream with `rusty_ytdl`.
async fn download_native(
    http: &rusty_ytdl::reqwest::Client,
    video_id: &str,
    tx: &mpsc::Sender<DownloadProgress>,
) -> Result<()> {
    // Symphonia cannot decode Opus-in-WebM, so exclude that container —
    // same filter as youtui.
    let custom_filter = |format: &rusty_ytdl::VideoFormat| {
        format.has_audio && !format.has_video && format.mime_type.container != "webm"
    };
    let options = rusty_ytdl::VideoOptions {
        quality: rusty_ytdl::VideoQuality::HighestAudio,
        filter: rusty_ytdl::VideoSearchOptions::Custom(Arc::new(custom_filter)),
        download_options: rusty_ytdl::DownloadOptions {
            dl_chunk_size: Some(CHUNK_SIZE),
        },
        request_options: rusty_ytdl::RequestOptions {
            client: Some(http.clone()),
            ..Default::default()
        },
    };

    let video = rusty_ytdl::Video::new_with_options(video_id.to_string(), options)
        .context("invalid video id")?;
    let dest = cached_path(video_id);
    let tmp = dest.with_extension("m4a.part");

    let stream = video.stream().await.context("no playable audio stream")?;
    let total = Some(stream.content_length() as u64).filter(|&n| n > 0);
    let _ = tx.send(DownloadProgress::Started { total_bytes: total });

    let mut file = std::fs::File::create(&tmp).context("cannot write cache file")?;
    let mut downloaded: u64 = 0;
    while let Some(chunk) = stream.chunk().await.context("stream interrupted")? {
        file.write_all(&chunk).context("cannot write cache file")?;
        downloaded += chunk.len() as u64;
        let _ = tx.send(DownloadProgress::Progress {
            downloaded_bytes: downloaded,
            total_bytes: total,
        });
    }
    file.flush().ok();
    drop(file);
    // A throttled network can cut the stream at ~1 MiB while still ending
    // cleanly. Treat a known-length short read as a failed tier, so the
    // yt-dlp tiers get a chance instead of caching a truncated track.
    if let Some(total) = total {
        if downloaded != total {
            let _ = std::fs::remove_file(&tmp);
            anyhow::bail!("native download incomplete ({downloaded} of {total} bytes)");
        }
    }
    std::fs::rename(&tmp, &dest).context("cannot finalize cache file")?;
    Ok(())
}

/// Fetch a resolved direct stream URL to `stem.<ext>`, reporting
/// progress. The extension comes from the URL's `mime` parameter (or
/// the response content-type), defaulting to m4a.
async fn download_from_url(
    http: &rusty_ytdl::reqwest::Client,
    url: &str,
    stem: &std::path::Path,
    tx: &mpsc::Sender<DownloadProgress>,
) -> Result<PathBuf> {
    let resp = http.get(url).send().await.context("stream fetch failed")?;
    if !resp.status().is_success() {
        anyhow::bail!("stream fetch HTTP {}", resp.status());
    }
    let header_webm = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("webm"));
    let ext = if url.contains("mime=audio%2Fwebm") || url.contains("mime=audio/webm") || header_webm
    {
        "webm"
    } else {
        "m4a"
    };
    let total = resp.content_length().filter(|&n| n > 0);
    let _ = tx.send(DownloadProgress::Started { total_bytes: total });
    let path = PathBuf::from(format!("{}.{ext}", stem.display()));
    let mut file = std::fs::File::create(&path).context("cannot write cache file")?;
    let mut resp = resp;
    let mut downloaded: u64 = 0;
    while let Some(chunk) = resp.chunk().await.context("stream interrupted")? {
        file.write_all(&chunk).context("cannot write cache file")?;
        downloaded += chunk.len() as u64;
        let _ = tx.send(DownloadProgress::Progress {
            downloaded_bytes: downloaded,
            total_bytes: total,
        });
    }
    file.flush().ok();
    drop(file);
    if let Some(total) = total {
        if downloaded != total {
            let _ = std::fs::remove_file(&path);
            anyhow::bail!("stream download incomplete ({downloaded} of {total} bytes)");
        }
    }
    Ok(path)
}

/// Download with the `yt-dlp` binary when installed, using the given
/// `-f` format selector. Writes to `stem.%(ext)s` (keeping the true
/// container) and returns the file yt-dlp actually wrote.
///
/// When `BITCHORD_COOKIES` is set, the signed-in TV client is tried first:
/// YouTube caps anonymous stream URLs at roughly one minute of media (about
/// 1 MiB of audio) on throttled networks, so only a session gets the whole
/// track. A refused session falls back to an anonymous attempt once, so a
/// stale export does not strand public videos.
///
/// The binary is located via `BITCHORD_YTDLP` (used by tests to inject a
/// fake) or `yt-dlp` on `PATH`.
fn download_via_ytdlp(
    video_id: &str,
    format: &str,
    stem: &std::path::Path,
) -> Result<std::path::PathBuf> {
    // Never resume a scratch file left by an earlier tier or attempt: its
    // byte range may have come from a different (capped) URL.
    remove_scratch(stem);
    let with_cookies = cookie_file().is_some();
    match run_ytdlp(video_id, format, stem, with_cookies) {
        Ok(path) => Ok(path),
        Err(first_err) if with_cookies => {
            remove_scratch(stem);
            match run_ytdlp(video_id, format, stem, false) {
                Ok(path) => Ok(path),
                Err(retry_err) => {
                    let combined = format!("{first_err}; anonymous retry failed: {retry_err}");
                    Err(anyhow::anyhow!(
                        "yt-dlp failed for {video_id}: {combined}{}",
                        auth_hint(&retry_err)
                    ))
                }
            }
        }
        Err(err) => Err(anyhow::anyhow!(
            "yt-dlp failed for {video_id}: {err}{}",
            auth_hint(&err)
        )),
    }
}

/// One yt-dlp invocation. Returns the stderr tail on failure so the caller
/// can decide whether an anonymous retry is worth it.
fn run_ytdlp(
    video_id: &str,
    format: &str,
    stem: &std::path::Path,
    with_cookies: bool,
) -> std::result::Result<std::path::PathBuf, String> {
    let cmd = std::env::var("BITCHORD_YTDLP").unwrap_or_else(|_| "yt-dlp".to_string());
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let template = format!("{}.%(ext)s", stem.display());
    let mut args: Vec<String> = vec![
        "--no-playlist".into(),
        "--no-progress".into(),
        "--no-warnings".into(),
        "-f".into(),
        format.into(),
        "--socket-timeout".into(),
        "15".into(),
        "--retries".into(),
        "2".into(),
    ];
    // YouTube's current player needs the EJS challenge solver for the
    // authenticated TV client; without it yt-dlp may find only images.
    if let Some(runtime) = js_runtime() {
        args.push("--js-runtimes".into());
        args.push(runtime);
        args.push("--remote-components".into());
        args.push("ejs:github".into());
    }
    if with_cookies {
        if let Some(cookies) = cookie_file() {
            args.push("--cookies".into());
            args.push(cookies);
        }
    }
    if let Some(extractor_args) = ytdlp_extractor_args() {
        args.push("--extractor-args".into());
        args.push(extractor_args);
    }
    args.push("-o".into());
    args.push(template);
    args.push("--".into());
    args.push(url);
    let out = std::process::Command::new(&cmd)
        .args(&args)
        .output()
        .map_err(|e| format!("cannot run {cmd}: {e} (is yt-dlp installed?)"))?;
    if !out.status.success() {
        // Last few non-empty stderr lines: the first lines are progress
        // noise, the last line alone is often truncated context.
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
        let n = lines.len().saturating_sub(3);
        let tail = lines[n..].join(" / ").chars().take(300).collect::<String>();
        return Err(if tail.is_empty() {
            "unknown error".to_string()
        } else {
            tail
        });
    }
    find_written(stem).ok_or_else(|| "yt-dlp reported success but wrote no file".to_string())
}

/// Files in the cache dir whose name starts with `<stem>.` and is not a
/// yt-dlp temp sidecar. The stem itself already ends in `.dl`, so comparing
/// `file_stem()` would never match `<id>.dl.m4a` — compare the prefix.
fn find_written(stem: &std::path::Path) -> Option<std::path::PathBuf> {
    let parent = stem.parent().unwrap_or_else(|| std::path::Path::new("."));
    let stem_name = stem.file_name()?.to_string_lossy();
    let prefix = format!("{stem_name}.");
    std::fs::read_dir(parent)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
                && !matches!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("part" | "ytdl")
                )
        })
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
}

/// Delete yt-dlp scratch downloads for `stem` after a failed cache fill, so
/// partial files neither pile up nor show up as bogus tracks on the next scan.
fn remove_scratch(stem: &std::path::Path) {
    let Some(parent) = stem.parent() else { return };
    let Some(name) = stem.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!("{name}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&prefix))
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// True when a signed-in attempt failed in a way an anonymous retry might
/// survive: a stale cookie export, a format only the web client mints, or an
/// actual login/age gate. A 403, network error or missing JS solver is not
/// included — anonymous would fail the same way.
pub fn session_refused(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "sign in",
        "log in",
        "login",
        "confirm your age",
        "age-restricted",
        "age restricted",
        "premium",
        "members-only",
        "members only",
        "private video",
        "join this channel",
        "page needs to be reloaded",
        "requested format is not available",
        "only images are available",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// True when ffmpeg is available for audio transcoding.
fn have_ffmpeg() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Transcode any audio ffmpeg reads into AAC-in-MP4 that Symphonia eats.
fn transcode_to_m4a(src: &std::path::Path, dest: &std::path::Path) -> Result<()> {
    let out = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(src)
        .args(["-vn", "-c:a", "aac", "-movflags", "+faststart"])
        .arg(dest)
        .output()
        .context("cannot run ffmpeg (is it installed?)")?;
    if !out.status.success() {
        let tail = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!(
            "ffmpeg transcode failed: {}",
            tail.lines().last().unwrap_or(&"unknown error")
        );
    }
    Ok(())
}

/// Header-only probe with an optional format hint. No hint sniffs every
/// registered reader — the right check for addon/unknown containers.
fn probe_with_hint(path: &std::path::Path, hint_ext: Option<&str>) -> Result<()> {
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).context("cannot reopen cache file")?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = hint_ext {
        hint.with_extension(ext);
    }
    symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("downloaded audio uses an unsupported container")?;
    Ok(())
}

/// Header-only check that the cached file is the expected container.
fn probe_cached_file(path: &std::path::Path) -> Result<()> {
    probe_with_hint(path, Some("m4a"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes tests that touch auth env vars shared with the mpv tests.
    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn parses_api_duration_labels() {
        assert_eq!(parse_duration_label("3:45"), Some(225.0));
        assert_eq!(parse_duration_label("1:02:03"), Some(3723.0));
        assert_eq!(parse_duration_label("0:30"), Some(30.0));
        assert_eq!(parse_duration_label("live"), None);
        assert_eq!(parse_duration_label(""), None);
        assert_eq!(parse_duration_label("abc:def"), None);
    }

    #[test]
    fn cache_paths_are_stable() {
        assert_eq!(cached_path("abc123"), cache_dir().join("abc123.m4a"));
    }

    #[test]
    fn download_progress_ratios() {
        assert_eq!(progress_ratio(50, 100), 0.5);
        assert_eq!(progress_ratio(150, 100), 1.0);
        assert_eq!(progress_ratio(50, 0), 0.0);
    }

    /// Shared fake `yt-dlp`: dumps argv to $YTDLP_ARGLOG when set, then
    /// synthesizes real audio via ffmpeg (m4a by default, opus-in-webm when
    /// $YTDLP_FAKE_EXT=webm) so the container probe runs for real without
    /// touching the network.
    fn fake_ytdlp(dir: &std::path::Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join(name);
        std::fs::write(
            &fake,
            "#!/bin/sh\n[ -n \"$YTDLP_ARGLOG\" ] && printf '%s\\n' \"$@\" > \"$YTDLP_ARGLOG\"\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-o\" ]; then out=\"$a\"; fi\n  prev=\"$a\"\ndone\next=\"${YTDLP_FAKE_EXT:-m4a}\"\nout=$(echo \"$out\" | sed \"s/%(ext)s/$ext/\")\nif [ \"$ext\" = \"webm\" ]; then\nexec ffmpeg -hide_banner -loglevel error -y -f lavfi -i \"sine=frequency=440:duration=1\" -c:a libopus \"$out\"\nfi\nexec ffmpeg -hide_banner -loglevel error -y -f lavfi -i \"sine=frequency=440:duration=1\" -c:a aac \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    /// Hermetic test of the yt-dlp fallback plumbing: a fake `yt-dlp`
    /// script synthesizes a real m4a via ffmpeg, so the container probe runs
    /// for real without touching the network.
    #[test]
    fn ytdlp_fallback_plumbing_with_fake_binary() {
        let _guard = env_guard();
        let dir = std::env::temp_dir().join("bitchord-test-ytdlp");
        std::fs::create_dir_all(&dir).unwrap();
        let fake = fake_ytdlp(&dir, "fake-ytdlp.sh");
        std::env::set_var("BITCHORD_YTDLP", &fake);
        // Production stems end in `.dl`, so yt-dlp writes `testvid.dl.m4a`.
        let stem = dir.join("cache").join("testvid.dl");
        std::fs::create_dir_all(stem.parent().unwrap()).unwrap();
        let written = download_via_ytdlp("testvid", "bestaudio", &stem).expect("fake download");
        assert!(written.is_file(), "fake yt-dlp should produce the file");
        assert_eq!(written.file_name().unwrap(), "testvid.dl.m4a");
        probe_cached_file(&written).expect("synthesized m4a must probe clean");
        std::env::remove_var("BITCHORD_YTDLP");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Fake yt-dlp that demands a session ("Sign in to confirm your age")
    /// but downloads real audio when `--cookies` is supplied.
    fn fake_ytdlp_requiring_cookies(dir: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("fake-login-wall.sh");
        std::fs::write(
            &fake,
            "#!/bin/sh\nif [ -n \"$YTDLP_ARGLOG\" ]; then\n  printf '%s\\n' '---' \"$@\" >> \"$YTDLP_ARGLOG\"\nfi\nout=\"\"\nprev=\"\"\ncookies=0\nfor a in \"$@\"; do\n  [ \"$a\" = \"--cookies\" ] && cookies=1\n  if [ \"$prev\" = \"-o\" ]; then out=\"$a\"; fi\n  prev=\"$a\"\ndone\nif [ \"$cookies\" = 0 ]; then\n  echo 'ERROR: [youtube] testvid: Sign in to confirm your age. Use --cookies-from-browser or --cookies for the authentication.' >&2\n  exit 1\nfi\nout=$(echo \"$out\" | sed \"s/%(ext)s/m4a/\")\nexec ffmpeg -hide_banner -loglevel error -y -f lavfi -i \"sine=frequency=440:duration=1\" -c:a aac \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[test]
    fn signed_in_download_uses_cookies() {
        let _guard = env_guard();
        let dir = std::env::temp_dir().join("bitchord-test-ytdlp-auth");
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("BITCHORD_YTDLP", fake_ytdlp_requiring_cookies(&dir));
        std::env::set_var("BITCHORD_JS_RUNTIME", "node");
        let arglog = dir.join("argv.txt");
        std::env::set_var("YTDLP_ARGLOG", &arglog);
        std::env::set_var("BITCHORD_COOKIES", "/tmp/test-cookies.txt");
        std::env::set_var("BITCHORD_PO_TOKEN", "web.gvs+TOK123, android.gvs+TOK456");
        let stem = dir.join("cache").join("testvid.dl");
        std::fs::create_dir_all(stem.parent().unwrap()).unwrap();
        let written =
            download_via_ytdlp("testvid", "bestaudio", &stem).expect("signed-in download");
        assert!(
            written.is_file(),
            "signed-in download should write the file"
        );
        probe_cached_file(&written).expect("downloaded file must probe clean");
        std::env::remove_var("BITCHORD_YTDLP");
        std::env::remove_var("BITCHORD_JS_RUNTIME");
        std::env::remove_var("YTDLP_ARGLOG");
        std::env::remove_var("BITCHORD_COOKIES");
        std::env::remove_var("BITCHORD_PO_TOKEN");
        drop(_guard);

        let log = std::fs::read_to_string(&arglog).expect("argv captured");
        let attempts: Vec<&str> = log.split("---\n").skip(1).collect();
        assert_eq!(attempts.len(), 1, "signed-in first should succeed:\n{log}");
        let attempt = attempts[0];
        assert!(
            attempt.contains("--cookies\n/tmp/test-cookies.txt"),
            "cookies missing from signed-in attempt:\n{attempt}"
        );
        // The old `-tv_downgraded` workaround broke the modern TV client;
        // the extractor args must only carry the combined PO tokens.
        assert!(
            attempt.contains("youtube:po_token=web.gvs+TOK123,android.gvs+TOK456"),
            "combined PO tokens missing:\n{attempt}"
        );
        assert!(
            !attempt.contains("player_client="),
            "stale player-client override still present:\n{attempt}"
        );
        // YouTube's current player needs yt-dlp's challenge solver.
        assert!(
            attempt.contains("--js-runtimes\nnode"),
            "JS runtime missing:\n{attempt}"
        );
        assert!(
            attempt.contains("--remote-components\nejs:github"),
            "EJS solver missing:\n{attempt}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Fake yt-dlp whose signed-in extraction is refused ("the page needs to
    /// be reloaded") but which synthesizes audio when invoked anonymously.
    fn fake_ytdlp_refusing_session(dir: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("fake-refused-session.sh");
        std::fs::write(
            &fake,
            "#!/bin/sh\nif [ -n \"$YTDLP_ARGLOG\" ]; then\n  printf '%s\\n' '---' \"$@\" >> \"$YTDLP_ARGLOG\"\nfi\nout=\"\"\nprev=\"\"\ncookies=0\nfor a in \"$@\"; do\n  [ \"$a\" = \"--cookies\" ] && cookies=1\n  if [ \"$prev\" = \"-o\" ]; then out=\"$a\"; fi\n  prev=\"$a\"\ndone\nif [ \"$cookies\" = 1 ]; then\n  echo 'ERROR: [youtube] testvid: The page needs to be reloaded.' >&2\n  exit 1\nfi\nout=$(echo \"$out\" | sed \"s/%(ext)s/m4a/\")\nexec ffmpeg -hide_banner -loglevel error -y -f lavfi -i \"sine=frequency=440:duration=1\" -c:a aac \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[test]
    fn refused_session_retries_anonymously() {
        let _guard = env_guard();
        let dir = std::env::temp_dir().join("bitchord-test-ytdlp-anon-retry");
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("BITCHORD_YTDLP", fake_ytdlp_refusing_session(&dir));
        std::env::set_var("BITCHORD_JS_RUNTIME", "node");
        let arglog = dir.join("argv.txt");
        std::env::set_var("YTDLP_ARGLOG", &arglog);
        std::env::set_var("BITCHORD_COOKIES", "/tmp/test-cookies.txt");
        std::env::set_var("BITCHORD_PO_TOKEN", "web.gvs+TOK123");
        let stem = dir.join("cache").join("testvid.dl");
        std::fs::create_dir_all(stem.parent().unwrap()).unwrap();
        let written = download_via_ytdlp("testvid", "bestaudio", &stem).expect("anonymous retry");
        assert!(written.is_file(), "anonymous retry should write the file");
        probe_cached_file(&written).expect("retried download must probe clean");
        std::env::remove_var("BITCHORD_YTDLP");
        std::env::remove_var("BITCHORD_JS_RUNTIME");
        std::env::remove_var("YTDLP_ARGLOG");
        std::env::remove_var("BITCHORD_COOKIES");
        std::env::remove_var("BITCHORD_PO_TOKEN");
        drop(_guard);

        let log = std::fs::read_to_string(&arglog).expect("argv captured");
        let attempts: Vec<&str> = log.split("---\n").skip(1).collect();
        assert_eq!(
            attempts.len(),
            2,
            "expected signed-in then anonymous:\n{log}"
        );
        assert!(
            attempts[0].contains("--cookies"),
            "signed-in attempt sent no cookies:\n{}",
            attempts[0]
        );
        assert!(
            !attempts[1].contains("--cookies"),
            "anonymous retry kept cookies:\n{}",
            attempts[1]
        );
        assert!(
            attempts[1].contains("youtube:po_token=web.gvs+TOK123"),
            "PO token dropped from anonymous retry:\n{}",
            attempts[1]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn session_refused_matches_stale_session_errors() {
        assert!(session_refused("Sign in to confirm your age"));
        assert!(session_refused(
            "This video is available to Music Premium members"
        ));
        assert!(session_refused("The page needs to be reloaded"));
        assert!(session_refused("Requested format is not available"));
        assert!(!session_refused("HTTP Error 403: Forbidden"));
        assert!(!session_refused("Signature solving failed"));
        assert!(!session_refused("connection reset by peer"));
    }

    #[test]
    fn extractor_args_keep_po_tokens_in_one_value() {
        assert_eq!(build_extractor_args(&[]), None);
        assert_eq!(
            build_extractor_args(&["web.gvs+A".to_string()]),
            Some("youtube:po_token=web.gvs+A".to_string())
        );
        assert_eq!(
            build_extractor_args(&["web.gvs+A".to_string(), "android.gvs+B".to_string()]),
            Some("youtube:po_token=web.gvs+A,android.gvs+B".to_string())
        );
    }

    #[test]
    fn stream_url_cache_roundtrip_and_expiry() {
        let id = "cachetest01";
        invalidate_stream_url(id);
        cache_stream_url(
            id,
            "https://rr1---sn-x.googlevideo.com/videoplayback?expire=9999999999".to_string(),
        );
        assert_eq!(
            cached_stream_url(id).as_deref(),
            Some("https://rr1---sn-x.googlevideo.com/videoplayback?expire=9999999999")
        );
        // Expired between now and the 120s safety margin: treated as gone.
        cache_stream_url(
            id,
            "https://rr1---sn-x.googlevideo.com/videoplayback?expire=1".to_string(),
        );
        assert_eq!(cached_stream_url(id), None);
        invalidate_stream_url(id);
    }

    #[test]
    fn sidecar_metadata_overrides_cache_probe() {
        let _guard = env_guard();
        let dir = std::env::temp_dir().join("bitchord-test-sidecar");
        let cache = dir.join(".cache").join("bitchord").join("yt");
        std::fs::create_dir_all(&cache).unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &dir);

        std::fs::write(cache.join("TESTVID1234.m4a"), b"not really audio").unwrap();
        std::fs::write(cache.join("BAREVID0001.m4a"), b"also not audio").unwrap();
        write_meta_values(
            "TESTVID1234",
            "Blue in Green",
            "Miles Davis",
            "Kind of Blue",
            Some(537.0),
            "https://lh3.googleusercontent.com/a=s226",
        );

        let tracks = load_cache();
        let tagged = tracks
            .iter()
            .find(|t| t.title == "Blue in Green")
            .expect("sidecar title applied");
        assert_eq!(tagged.artist, "Miles Davis");
        assert_eq!(tagged.album, "Kind of Blue");
        assert_eq!(tagged.duration_secs, Some(537.0));
        assert_eq!(tagged.art_url, "https://lh3.googleusercontent.com/a=s226");
        assert_eq!(
            stale_ids(&tracks),
            vec!["BAREVID0001".to_string()],
            "only the bare cache file should need a backfill"
        );

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        drop(_guard);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn finds_output_beside_ytdlp_temp_sidecars() {
        let dir = std::env::temp_dir().join("bitchord-test-ytdlp-find");
        std::fs::create_dir_all(&dir).unwrap();
        let stem = dir.join("vid.dl");
        let final_file = dir.join("vid.dl.m4a");
        std::fs::write(dir.join("vid.dl.m4a.part"), b"partial").unwrap();
        std::fs::write(dir.join("vid.dl.m4a.ytdl"), b"meta").unwrap();
        std::fs::write(&final_file, b"audio").unwrap();
        assert_eq!(find_written(&stem), Some(final_file.clone()));
        // Scratch cleanup removes every `<stem>.*` file, but never the
        // finalized `<id>.m4a` cache entry.
        let cached = dir.join("vid.m4a");
        std::fs::write(&cached, b"cached").unwrap();
        remove_scratch(&stem);
        assert!(!dir.join("vid.dl.m4a.part").exists());
        assert!(!dir.join("vid.dl.m4a.ytdl").exists());
        assert!(!final_file.exists(), "scratch download is cleaned up");
        assert!(cached.exists(), "cache file must never be removed");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn transcodes_opus_webm_to_playable_m4a() {
        use symphonia::core::codecs::DecoderOptions;
        use symphonia::core::formats::FormatOptions;
        use symphonia::core::io::MediaSourceStream;
        use symphonia::core::meta::MetadataOptions;
        use symphonia::core::probe::Hint;

        let dir = std::env::temp_dir().join("bitchord-test-transcode");
        std::fs::create_dir_all(&dir).unwrap();
        // Real opus-in-webm, synthesized locally.
        let src = dir.join("tone.webm");
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "libopus",
            ])
            .arg(&src)
            .output()
            .expect("ffmpeg with libopus");
        assert!(out.status.success(), "ffmpeg opus synthesis");
        // The container parses, but no Opus decoder is compiled in — this
        // gap is exactly why the cache path transcodes.
        let file = std::fs::File::open(&src).unwrap();
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let probed = symphonia::default::get_probe()
            .format(
                &Hint::new(),
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .expect("webm container must parse");
        let params = probed
            .format
            .default_track()
            .expect("audio track")
            .codec_params
            .clone();
        assert!(
            symphonia::default::get_codecs()
                .make(&params, &DecoderOptions::default())
                .is_err(),
            "opus decode must be unavailable"
        );
        let dest = dir.join("tone.m4a");
        transcode_to_m4a(&src, &dest).expect("transcode");
        probe_cached_file(&dest).expect("transcoded m4a must probe clean");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn auth_hint_points_at_cookies_for_login_walls() {
        assert!(auth_hint("Sign in to confirm your age").contains("BITCHORD_COOKIES"));
        assert!(
            auth_hint("ERROR: [youtube] x: The page needs to be reloaded.")
                .contains("update yt-dlp")
        );
        assert!(
            auth_hint("ERROR: [youtube] x: Requested format is not available")
                .contains("update yt-dlp")
        );
        assert!(
            auth_hint("Signature solving failed: some formats may be missing").contains("Node.js")
        );
        assert!(auth_hint("HTTP error 403").contains("throttling"));
        assert!(auth_hint("HTTP error 403").contains("BITCHORD_COOKIES"));
        assert!(auth_hint("all good").is_empty());
    }

    /// Live network test: download a real song and check the cache
    /// (ignored by default). Success implies the container probe passed.
    #[test]
    #[ignore]
    fn live_download_caches_playable_audio() {
        let client = YtClient::new().expect("client");
        // Hey Jude (official video): known to serve an m4a stream.
        let rx = client.download("A_MjCqQoLLA".to_string());
        let mut done = None;
        // Native extraction can spend a while before falling through to
        // yt-dlp, so allow a generous silent gap between progress events.
        for _ in 0..40 {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(DownloadProgress::Done { path }) => {
                    done = Some(path);
                    break;
                }
                Ok(DownloadProgress::Failed { message }) => panic!("{message}"),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let path = done.expect("download to finish");
        let size = path.metadata().expect("cache file").len();
        assert!(size > 100_000, "suspiciously small file: {size} bytes");
    }

    /// Live network test: metadata backfill returns an artwork URL.
    #[test]
    #[ignore]
    fn live_fill_metadata_writes_art_url() {
        let client = YtClient::new().expect("client");
        let rx = client.fill_metadata(vec!["A_MjCqQoLLA".to_string()]);
        let res = rx.recv_timeout(Duration::from_secs(30)).expect("results");
        eprintln!("fill result: {res:?}");
        assert!(!res.is_empty(), "no metadata returned");
        assert!(!res[0].1.art_url.is_empty(), "art_url missing: {res:?}");
    }

    /// Live network test: search YouTube Music (ignored by default).
    #[test]
    #[ignore]
    fn live_search_returns_songs() {
        let client = YtClient::new().expect("client");
        let rx = client.search("Beatles Hey Jude".to_string());
        let outcome = rx.recv_timeout(Duration::from_secs(30)).expect("outcome");
        match outcome {
            SearchOutcome::Ok { songs, .. } => {
                assert!(!songs.is_empty(), "expected songs");
            }
            SearchOutcome::Err { message, .. } => panic!("search failed: {message}"),
        }
    }
}
