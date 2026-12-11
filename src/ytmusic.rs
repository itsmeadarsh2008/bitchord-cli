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
                let result =
                    inner
                        .rt
                        .block_on(download_song(&inner.http, video_id.clone(), &tx));
                if let Err(e) = result {
                    let _ = tx.send(DownloadProgress::Failed {
                        message: format!("download failed: {e:#}"),
                    });
                }
            })
            .expect("cannot spawn download thread");
        rx
    }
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
        }
    }
}

/// Previously downloaded songs, newest first, as playable tracks.
pub fn load_cache() -> Vec<crate::library::Track> {
    let mut tracks = crate::library::scan_library(&cache_dir());
    for t in &mut tracks {
        if let Some(stem) = t.path.file_stem().and_then(|s| s.to_str()) {
            t.source = crate::library::TrackSource::YouTube {
                video_id: stem.to_string(),
            };
        }
    }
    tracks
}

/// Download one song into the cache: native pure-Rust stream first, `yt-dlp`
/// binary as fallback. Sends [`DownloadProgress`] updates along the way and
/// `Done` once the file is verified playable.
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

    // Tier 3: whatever audio exists (often opus, which mpv streams fine
    // but Symphonia cannot decode). Transcode it into the cache.
    let any = match download_via_ytdlp(&video_id, "bestaudio", &stem) {
        Ok(path) => path,
        Err(dlp_err) => {
            remove_scratch(&stem);
            return Err(anyhow::anyhow!(
                "download {video_id} failed ({native_err:#}); yt-dlp: {dlp_err:#}"
            ));
        }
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

    /// Hermetic test of the yt-dlp fallback plumbing: a fake `yt-dlp`
    /// script synthesizes a real m4a via ffmpeg, so the container probe runs
    /// for real without touching the network.
    #[test]
    fn ytdlp_fallback_plumbing_with_fake_binary() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("bitchord-test-ytdlp");
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-ytdlp.sh");
        std::fs::write(
            &fake,
            "#!/bin/sh\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-o\" ]; then out=\"$a\"; fi\n  prev=\"$a\"\ndone\nout=$(echo \"$out\" | sed 's/%(ext)s/m4a/')\nexec ffmpeg -hide_banner -loglevel error -y -f lavfi -i \"sine=frequency=440:duration=1\" -c:a aac \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("BITCHORD_YTDLP", &fake);
        let dest = dir.join("cache").join("testvid.m4a");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        download_via_ytdlp("testvid", &dest).expect("fake download");
        assert!(dest.is_file(), "fake yt-dlp should produce the file");
        probe_cached_file(&dest).expect("synthesized m4a must probe clean");
        std::env::remove_var("BITCHORD_YTDLP");
        std::fs::remove_dir_all(&dir).ok();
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
