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
    Started { total_bytes: Option<u64> },
    Progress { downloaded_bytes: u64, total_bytes: Option<u64> },
    Done { path: PathBuf },
    Failed { message: String },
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

    let native = tokio::time::timeout(
        Duration::from_secs(180),
        download_native(http, &video_id, tx),
    )
    .await
    .map_err(|_| anyhow::anyhow!("download timed out after 180s"))
    .and_then(|r| r);

    if let Err(native_err) = native {
        let _ = std::fs::remove_file(dest.with_extension("m4a.part"));
        // Tier 2: yt-dlp handles PO-token challenges and extractor changes
        // that the native client cannot.
        if let Err(dlp_err) = download_via_ytdlp(&video_id, &dest) {
            anyhow::bail!("download failed ({native_err:#}); yt-dlp fallback also failed ({dlp_err:#})");
        }
    }

    // Sanity: make sure Symphonia can actually read what we saved.
    probe_cached_file(&dest)?;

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

    let video =
        rusty_ytdl::Video::new_with_options(video_id.to_string(), options)
            .context("invalid video id")?;
    let dest = cached_path(video_id);
    let tmp = dest.with_extension("m4a.part");

    let stream = video.stream().await.context("no playable audio stream")?;
    let total = Some(stream.content_length() as u64).filter(|&n| n > 0);
    let _ = tx.send(DownloadProgress::Started {
        total_bytes: total,
    });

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
    std::fs::rename(&tmp, &dest).context("cannot finalize cache file")?;
    Ok(())
}

/// Tier 2: download with the `yt-dlp` binary when installed.
///
/// The binary is located via `BITCHORD_YTDLP` (used by tests to inject a
/// fake) or `yt-dlp` on `PATH`. Prefers m4a/mp4 audio since Symphonia cannot
/// decode Opus; the container probe afterwards rejects anything else.
fn download_via_ytdlp(video_id: &str, dest: &std::path::Path) -> Result<()> {
    let cmd =
        std::env::var("BITCHORD_YTDLP").unwrap_or_else(|_| "yt-dlp".to_string());
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    // yt-dlp picks the real extension; we normalize to `dest` afterwards.
    let stem = dest.with_extension("");
    let template = format!("{}.%(ext)s", stem.display());
    let out = std::process::Command::new(&cmd)
        .args([
            "--no-playlist",
            "--no-progress",
            "--no-warnings",
            "-f",
            "bestaudio[ext=m4a]/bestaudio[ext=mp4]/bestaudio",
            "--socket-timeout",
            "15",
            "--retries",
            "2",
            "-o",
            &template,
            "--",
            &url,
        ])
        .output()
        .map_err(|e| anyhow::anyhow!("cannot run {cmd}: {e} (is yt-dlp installed?)"))?;
    if !out.status.success() {
        let tail = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = tail.lines().collect();
        let tail = tail.last().unwrap_or(&"unknown error");
        anyhow::bail!("yt-dlp failed: {tail}");
    }
    // Find whatever yt-dlp actually wrote and normalize it to `dest`.
    let written = std::fs::read_dir(stem.parent().unwrap_or(std::path::Path::new(".")))
        .context("cannot list cache dir")?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            p.file_stem() == stem.file_stem()
                && p.extension().is_some()
                && p != dest
        });
    match written {
        Some(src) => {
            if src != dest {
                std::fs::rename(&src, dest).context("cannot finalize cache file")?;
            }
            Ok(())
        }
        None if dest.is_file() => Ok(()),
        None => anyhow::bail!("yt-dlp reported success but wrote no file"),
    }
}

/// Header-only check that the cached file is a supported container.
fn probe_cached_file(path: &std::path::Path) -> Result<()> {
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).context("cannot reopen cache file")?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .context("downloaded audio uses an unsupported container")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            cached_path("abc123"),
            cache_dir().join("abc123.m4a")
        );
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
        let rx = client.search("Beatles Hey Jude".to_string());
        let outcome = rx.recv_timeout(Duration::from_secs(30)).expect("outcome");
        let songs = match outcome {
            SearchOutcome::Ok { songs } => songs,
            SearchOutcome::Err { message } => panic!("search failed: {message}"),
        };
        assert!(!songs.is_empty(), "expected songs");
        let rx = client.download(songs[0].video_id.clone());
        let mut done = None;
        for _ in 0..120 {
            match rx.recv_timeout(Duration::from_secs(10)) {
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
