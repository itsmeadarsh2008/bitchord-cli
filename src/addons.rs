//! Addons: pluggable music sources, in the spirit of upstream BitChord's
//! module sources.
//!
//! An addon is any executable file in `~/.config/bitchord/addons/` (or a
//! directory listed in `BITCHORD_ADDONS`). It speaks a tiny protocol over
//! argv/stdout:
//!
//! - `<addon> info` → `{"name": "...", "version": "..."}` (informational)
//! - `<addon> search "<query>"` → JSON array of songs:
//!   `[{"id": "...", "title": "...", "artist": "...", "album": "...",
//!      "duration": "3:45", "detail": "..."}]` (only `id`/`title` required)
//! - `<addon> fetch <id> <dest-path>` → downloads audio to `dest-path`,
//!   exit code 0 on success.
//!
//! `fetch` may write any container Symphonia understands (mp3/flac/m4a/ogg/
//! wav/…); the file is probed with no format hint before it is accepted.
//! Searches and fetches run on background threads and report over channels,
//! exactly like the YouTube source, so the TUI never blocks.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::library::{Track, TrackSource};
use crate::ytmusic::DownloadProgress;

/// Search timeout per addon.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Upper bound for one fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(180);

/// One song returned by an addon search.
#[derive(Debug, Clone)]
pub struct AddonSong {
    /// Opaque id, passed back to `fetch`.
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// `m:ss` label; parsed when possible.
    pub duration: String,
    /// Extra display info (plays, bitrate, …).
    pub detail: String,
    /// Optional artwork URL from the addon.
    pub art_url: String,
}

impl AddonSong {
    /// Parse the JSON object emitted by `<addon> search`.
    fn from_json(v: &serde_json::Value) -> Option<Self> {
        let obj = v.as_object()?;
        Some(Self {
            id: obj.get("id")?.as_str()?.to_string(),
            title: obj.get("title")?.as_str()?.to_string(),
            artist: obj
                .get("artist")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            album: obj
                .get("album")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            duration: obj
                .get("duration")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            detail: obj
                .get("detail")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            art_url: obj
                .get("art_url")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
        })
    }

    /// View a search hit as a playable track. The file may not exist yet —
    /// the app fetches it on play.
    pub fn to_track(&self, addon: &str) -> Track {
        Track {
            path: cached_path(addon, &self.id),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration_secs: crate::ytmusic::parse_duration_label(&self.duration),
            source: TrackSource::Addon {
                addon: addon.to_string(),
                id: self.id.clone(),
            },
            detail: self.detail.clone(),
            art_url: self.art_url.clone(),
        }
    }
}

/// A discovered addon: display name + executable path.
#[derive(Debug, Clone)]
pub struct Addon {
    pub name: String,
    pub cmd: PathBuf,
}

/// Directories searched for addons: `BITCHORD_ADDONS` (colon-separated) or
/// the default `~/.config/bitchord/addons/`.
pub fn addon_dirs() -> Vec<PathBuf> {
    if let Some(env) = std::env::var_os("BITCHORD_ADDONS") {
        return std::env::split_paths(&env).collect();
    }
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    vec![base.join(".config").join("bitchord").join("addons")]
}

/// Find all executable addons. Missing dirs are fine — no addons found.
pub fn discover() -> Vec<Addon> {
    let mut addons = Vec::new();
    for dir in addon_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_file() || !is_executable(&path) {
                continue;
            }
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            addons.push(Addon { name, cmd: path });
        }
    }
    addons.sort_by(|a, b| a.name.cmp(&b.name));
    addons
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Cache root for addon songs. `BITCHORD_CACHE` overrides the default
/// `~/.cache` (used by tests to stay hermetic).
fn cache_base() -> PathBuf {
    if let Some(dir) = std::env::var_os("BITCHORD_CACHE") {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".cache")
}

/// Cache location for one addon song. The `.media` suffix is intentional:
/// the container is whatever the addon wrote, so we probe with no hint.
pub fn cached_path(addon: &str, id: &str) -> PathBuf {
    cache_base()
        .join("bitchord")
        .join("addons")
        .join(sanitize(addon))
        .join(format!("{}.media", sanitize(id)))
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// True when the addon song is already fetched.
pub fn is_cached(addon: &str, id: &str) -> bool {
    let p = cached_path(addon, id);
    p.is_file() && p.metadata().map(|m| m.len() > 0).unwrap_or(false)
}

/// Search results delivered from the background thread.
#[derive(Debug)]
pub enum AddonSearchOutcome {
    Ok { songs: Vec<AddonSong> },
    Err { message: String },
}

/// Run `<addon> search <query>` in the background. The receiver gets exactly
/// one [`AddonSearchOutcome`].
pub fn search(addon: Addon, query: String) -> mpsc::Receiver<AddonSearchOutcome> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(format!("bitchord-addon-search-{}", addon.name))
        .spawn(move || {
            let outcome = run_search(&addon, &query);
            let _ = tx.send(outcome);
        })
        .expect("cannot spawn addon search thread");
    rx
}

fn run_search(addon: &Addon, query: &str) -> AddonSearchOutcome {
    let out = std::process::Command::new(&addon.cmd)
        .args(["search", query])
        .output();
    let out = match out {
        Ok(o) => o,
        Err(e) => {
            return AddonSearchOutcome::Err {
                message: format!("addon `{}` failed to run: {e}", addon.name),
            };
        }
    };
    if !out.status.success() {
        let tail = String::from_utf8_lossy(&out.stderr);
        let tail = tail.lines().last().unwrap_or("unknown error");
        return AddonSearchOutcome::Err {
            message: format!("addon `{}` search failed: {tail}", addon.name),
        };
    }
    let songs = match serde_json::from_slice::<serde_json::Value>(&out.stdout) {
        Ok(serde_json::Value::Array(items)) => {
            items.iter().filter_map(AddonSong::from_json).collect()
        }
        Ok(_) => {
            return AddonSearchOutcome::Err {
                message: format!("addon `{}` returned non-array JSON", addon.name),
            };
        }
        Err(e) => {
            return AddonSearchOutcome::Err {
                message: format!("addon `{}` returned bad JSON: {e}", addon.name),
            };
        }
    };
    AddonSearchOutcome::Ok { songs }
}

/// Run `<addon> fetch <id> <dest>` in the background, reporting progress.
/// Already-cached songs report [`DownloadProgress::Done`] immediately.
pub fn fetch(addon: Addon, id: String) -> mpsc::Receiver<DownloadProgress> {
    let (tx, rx) = mpsc::channel();
    let dest = cached_path(&addon.name, &id);
    if is_cached(&addon.name, &id) {
        let _ = tx.send(DownloadProgress::Done { path: dest });
        return rx;
    }
    std::thread::Builder::new()
        .name(format!("bitchord-addon-fetch-{}", addon.name))
        .spawn(move || {
            let _ = tx.send(DownloadProgress::Started { total_bytes: None });
            let result = run_fetch(&addon, &id, &dest);
            match result {
                Ok(()) => {
                    if let Err(e) = probe_cached_file(&dest) {
                        let _ = std::fs::remove_file(&dest);
                        let _ = tx.send(DownloadProgress::Failed {
                            message: format!(
                                "addon `{}` wrote an unsupported file: {e:#}",
                                addon.name
                            ),
                        });
                    } else {
                        let _ = tx.send(DownloadProgress::Done { path: dest });
                    }
                }
                Err(e) => {
                    let _ = tx.send(DownloadProgress::Failed {
                        message: format!("addon `{}` fetch failed: {e:#}", addon.name),
                    });
                }
            }
        })
        .expect("cannot spawn addon fetch thread");
    rx
}

fn run_fetch(addon: &Addon, id: &str, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).context("cannot create addon cache dir")?;
    }
    let out = std::process::Command::new(&addon.cmd)
        .args(["fetch", id, &dest.display().to_string()])
        .output()
        .with_context(|| format!("cannot run addon `{}`", addon.name))?;
    if !out.status.success() {
        let tail = String::from_utf8_lossy(&out.stderr);
        let tail = tail.lines().last().unwrap_or("unknown error");
        anyhow::bail!("{tail}");
    }
    if !dest.is_file() || dest.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
        anyhow::bail!("addon wrote no audio file");
    }
    Ok(())
}

/// Best-effort `info` for health checks; `None` when the addon is broken.
pub fn info(addon: &Addon) -> Option<(String, String)> {
    let out = std::process::Command::new(&addon.cmd)
        .arg("info")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    Some((
        v.get("name")
            .and_then(|s| s.as_str())
            .unwrap_or(&addon.name)
            .to_string(),
        v.get("version")
            .and_then(|s| s.as_str())
            .unwrap_or("?")
            .to_string(),
    ))
}

/// Header-only probe with no format hint: accepts anything Symphonia reads.
fn probe_cached_file(path: &Path) -> Result<()> {
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).context("cannot reopen cache file")?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    symphonia::default::get_probe()
        .format(
            &Hint::new(),
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("downloaded audio uses an unsupported container")?;
    Ok(())
}

/// How long the app waits for an addon search before giving up.
pub fn search_timeout() -> Duration {
    SEARCH_TIMEOUT
}

/// How long the app waits for an addon fetch before giving up.
pub fn fetch_timeout() -> Duration {
    FETCH_TIMEOUT
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Write a fake addon script. `mode` selects behaviour: "ok" answers
    /// search with two songs and fetch with a real wav; "badjson" answers
    /// search with garbage; "fail" exits 1 on fetch.
    fn fake_addon(dir: &Path, name: &str, mode: &str) -> PathBuf {
        let path = dir.join(name);
        let script = format!(
            r#"#!/bin/sh
cmd="$1"
if [ "$cmd" = "info" ]; then
  echo '{{"name": "{name}", "version": "0.1"}}'
elif [ "$cmd" = "search" ]; then
  if [ "{mode}" = "badjson" ]; then echo 'not json'; else
  echo '[{{"id": "s1", "title": "Song One", "artist": "Art", "album": "Alb", "duration": "2:30", "detail": "demo"}}, {{"id": "s2", "title": "Song Two"}}]'; fi
elif [ "$cmd" = "fetch" ]; then
  if [ "{mode}" = "fail" ]; then echo 'nope' >&2; exit 1; fi
  python3 -c "import wave,struct; w=wave.open('$3','wb'); w.setnchannels(1); w.setsampwidth(2); w.setframerate(8000); w.writeframes(struct.pack('<8000h', *([0]*8000))); w.close()"
fi
"#
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn discovers_executables_only() {
        let dir = test_dir("bitchord-test-addons-discover");
        fake_addon(&dir, "zz-demo", "ok");
        std::fs::write(dir.join("not-exec.sh"), "#!/bin/sh\necho hi\n").unwrap();
        std::env::set_var("BITCHORD_ADDONS", &dir);
        let found = discover();
        std::env::remove_var("BITCHORD_ADDONS");
        assert!(found.iter().any(|a| a.name == "zz-demo"));
        assert!(!found.iter().any(|a| a.name == "not-exec.sh"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_parses_songs_and_rejects_bad_json() {
        let dir = test_dir("bitchord-test-addons-search");
        let good = Addon {
            name: "good".to_string(),
            cmd: fake_addon(&dir, "good", "ok"),
        };
        let rx = search(good, "anything".to_string());
        match rx.recv_timeout(Duration::from_secs(15)).expect("outcome") {
            AddonSearchOutcome::Ok { songs } => {
                assert_eq!(songs.len(), 2);
                assert_eq!(songs[0].title, "Song One");
                assert_eq!(songs[0].artist, "Art");
                assert_eq!(songs[0].duration, "2:30");
                let track = songs[0].to_track("good");
                assert_eq!(track.duration_secs, Some(150.0));
                assert!(matches!(track.source, TrackSource::Addon { .. }));
            }
            AddonSearchOutcome::Err { message } => panic!("unexpected: {message}"),
        }
        let bad = Addon {
            name: "bad".to_string(),
            cmd: fake_addon(&dir, "bad", "badjson"),
        };
        let rx = search(bad, "anything".to_string());
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(15)).expect("outcome"),
            AddonSearchOutcome::Err { .. }
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fetch_writes_probed_file_and_fail_is_reported() {
        let dir = test_dir("bitchord-test-addons-fetch");
        // Sandbox the cache so the real ~/.cache is untouched.
        std::env::set_var("BITCHORD_CACHE", dir.join("cache-home"));
        let good = Addon {
            name: "good".to_string(),
            cmd: fake_addon(&dir, "good", "ok"),
        };
        let rx = fetch(good, "s1".to_string());
        let mut done = None;
        for _ in 0..30 {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(DownloadProgress::Done { path }) => {
                    done = Some(path);
                    break;
                }
                Ok(DownloadProgress::Failed { message }) => panic!("unexpected: {message}"),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let path = done.expect("fetch to finish");
        assert!(path.is_file());
        probe_cached_file(&path).expect("synthesized wav must probe clean");

        let bad = Addon {
            name: "badf".to_string(),
            cmd: fake_addon(&dir, "badf", "fail"),
        };
        let rx = fetch(bad, "s1".to_string());
        let mut failed = false;
        for _ in 0..30 {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(DownloadProgress::Failed { .. }) => {
                    failed = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(failed, "failing addon must report Failed");
        std::env::remove_var("BITCHORD_CACHE");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cache_paths_are_namespaced_and_safe() {
        let p = cached_path("../../evil", "a/b");
        let s = p.to_string_lossy();
        assert!(!s.contains(".."), "{s}");
        assert!(s.contains("evil"), "{s}");
    }
}
