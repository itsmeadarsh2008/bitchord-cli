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

/// A discovered addon: display name + how to talk to it (local executable
/// or an HTTP addon server as documented at bitchord.kushagrasingh.in/docs).
#[derive(Debug, Clone)]
pub struct Addon {
    pub name: String,
    pub kind: AddonKind,
    /// Manifest cache for HTTP addons (filled on first use).
    manifest: std::sync::Arc<std::sync::Mutex<Option<Manifest>>>,
}

#[derive(Debug, Clone)]
pub enum AddonKind {
    /// Local executable speaking the argv protocol.
    Exec(PathBuf),
    /// HTTP addon server base URL (normalized, no trailing slash/path).
    Http { base: String, query: Vec<String> },
}

impl Addon {
    pub fn exec(name: String, cmd: PathBuf) -> Self {
        Self {
            name,
            kind: AddonKind::Exec(cmd),
            manifest: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn http(name: String, base_url: String, query: Vec<String>) -> Self {
        Self {
            name,
            kind: AddonKind::Http {
                base: base_url,
                query,
            },
            manifest: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn is_http(&self) -> bool {
        matches!(self.kind, AddonKind::Http { .. })
    }

    pub fn base_url(&self) -> Option<&str> {
        match &self.kind {
            AddonKind::Http { base, .. } => Some(base),
            AddonKind::Exec(_) => None,
        }
    }
}

/// Parsed HTTP addon manifest (`GET /manifest.json`).
#[derive(Debug, Clone, Default)]
pub struct Manifest {
    /// Stable addon id; validated present, kept for diagnostics.
    #[allow(dead_code)]
    pub id: String,
    pub name: String,
    pub version: String,
    /// Declares `bitchordAuth`: requests need the official Android app's
    /// hardware-backed proof, which this client cannot produce.
    pub auth_required: bool,
    /// `allowDownloads` manifest switch (default true).
    pub allow_downloads: bool,
    /// `quality=` value to send: first quality option, else "LOSSLESS".
    pub quality: String,
    /// Non-quality setting defaults, sent as extra query parameters.
    pub extra_params: Vec<(String, String)>,
}

/// Normalize a user-pasted addon root or manifest URL to
/// `(base, query_pairs)`: a trailing `/manifest.json` and the query
/// string are split off (the query — e.g. `?sources=tidal` or a token
/// prefix in the path — is preserved and re-sent on every request).
/// Returns `None` for non-http(s) input.
pub fn normalize_addon_url(raw: &str) -> Option<(String, Vec<String>)> {
    let trimmed = raw.trim();
    let (base_part, query_part) = match trimmed.split_once('?') {
        Some((b, q)) => (b, q),
        None => (trimmed, ""),
    };
    let base_part = base_part
        .strip_suffix("/manifest.json")
        .unwrap_or(base_part)
        .trim_end_matches('/');
    if !(base_part.starts_with("http://") || base_part.starts_with("https://")) {
        return None;
    }
    let query: Vec<String> = query_part
        .split('&')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    Some((base_part.to_string(), query))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_i64().is_some_and(|i| i != 0),
        serde_json::Value::String(s) => matches!(s.trim(), "true" | "1"),
        _ => false,
    }
}

fn scalar_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Parse a manifest document. `None` when the stable `id` is missing.
pub fn parse_manifest(v: &serde_json::Value) -> Option<Manifest> {
    let id = v.get("id")?.as_str()?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let mut manifest = Manifest {
        id,
        name: v
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        version: v.get("version").and_then(scalar_string).unwrap_or_default(),
        auth_required: v.get("bitchordAuth").is_some_and(truthy),
        allow_downloads: v.get("allowDownloads").map_or(true, truthy),
        quality: "LOSSLESS".to_string(),
        extra_params: Vec::new(),
    };
    if let Some(settings) = v.get("settings").and_then(|s| s.as_array()) {
        for setting in settings {
            let key = setting.get("key").and_then(|k| k.as_str()).unwrap_or("");
            if key == "quality" {
                if let Some(options) = setting.get("options").and_then(|o| o.as_array()) {
                    for opt in options {
                        if let Some(val) = opt
                            .get("value")
                            .and_then(scalar_string)
                            .filter(|s| !s.is_empty())
                        {
                            manifest.quality = val;
                            break;
                        }
                    }
                }
            } else if let Some(def) = setting.get("default").and_then(scalar_string) {
                if !key.is_empty() {
                    manifest.extra_params.push((key.to_string(), def));
                }
            }
        }
    }
    Some(manifest)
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

/// Find all addons: executables and `.url`/`.json`/`.txt` HTTP addon
/// descriptors in the addon dirs, plus any URLs from `BITCHORD_ADDON_URLS`
/// (comma-separated). Missing dirs are fine — no addons found.
pub fn discover() -> Vec<Addon> {
    let mut addons: Vec<Addon> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for dir in addon_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            if is_executable(&path) {
                addons.push(Addon::exec(stem, path));
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "url" | "json" | "txt") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let raw_url = if ext == "json" {
                serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v.get("url")
                            .or_else(|| v.get("base_url"))
                            .and_then(|u| u.as_str())
                            .map(str::to_string)
                    })
            } else {
                text.trim().lines().next().map(str::to_string)
            };
            if let Some((base, query)) = raw_url.as_deref().and_then(normalize_addon_url) {
                if seen.insert(base.clone()) {
                    addons.push(Addon::http(stem, base, query));
                }
            }
        }
    }
    if let Ok(env_urls) = std::env::var("BITCHORD_ADDON_URLS") {
        for raw in env_urls.split(',') {
            if let Some((base, query)) = normalize_addon_url(raw) {
                if seen.insert(base.clone()) {
                    let name = base
                        .split("://")
                        .nth(1)
                        .unwrap_or(&base)
                        .split('/')
                        .next()
                        .unwrap_or(&base)
                        .to_string();
                    addons.push(Addon::http(name, base, query));
                }
            }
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

/// GET JSON over HTTP on a throwaway runtime (background threads only).
fn http_get_json(url: &str, timeout_secs: u64) -> Result<serde_json::Value, String> {
    let url = url.to_string();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let client = rusty_ytdl::reqwest::Client::new();
        let resp = client
            .get(&url)
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            let snippet: String = text.chars().take(120).collect();
            return Err(format!("HTTP {status}: {snippet}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("bad JSON: {e}"))
    })
}

/// Build an addon request URL: base + path + params + the query pairs
/// carried in the pasted URL itself (e.g. `?sources=tidal`), preserved
/// on every request.
fn addon_url(addon: &Addon, path: &str, params: &[(String, String)]) -> String {
    let base = addon.base_url().unwrap_or_default();
    let mut parts: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect();
    if let AddonKind::Http { query, .. } = &addon.kind {
        parts.extend(query.iter().cloned());
    }
    if parts.is_empty() {
        format!("{base}{path}")
    } else {
        format!("{base}{path}?{}", parts.join("&"))
    }
}

/// Cached manifest for an HTTP addon, fetched on first use.
fn manifest_for(addon: &Addon, timeout_secs: u64) -> Option<Manifest> {
    manifest_result(addon, timeout_secs).ok()
}

fn manifest_result(addon: &Addon, timeout_secs: u64) -> Result<Manifest, String> {
    if let Some(m) = addon
        .manifest
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return Ok(m);
    }
    if addon.base_url().is_none() {
        return Err("not an HTTP addon".to_string());
    }
    let url = addon_url(addon, "/manifest.json", &[]);
    let v = http_get_json(&url, timeout_secs)?;
    let manifest = parse_manifest(&v).ok_or_else(|| "manifest missing id".to_string())?;
    *addon.manifest.lock().unwrap_or_else(|e| e.into_inner()) = Some(manifest.clone());
    Ok(manifest)
}

/// Cached manifest without fetching (already-fetched check for the UI).
pub fn manifest_cached(addon: &Addon) -> Option<Manifest> {
    addon
        .manifest
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Whether downloading from this addon is permitted (`allowDownloads`).
/// Uses the cached manifest when present; defaults to allowed.
pub fn allow_downloads(addon: &Addon) -> bool {
    manifest_cached(addon)
        .map(|m| m.allow_downloads)
        .unwrap_or(true)
}

const AUTH_UNSUPPORTED: &str =
    "addon requires the official BitChord Android app (addon auth); this client cannot authenticate to it";

/// Friendly message when an addon server rejects our stored per-user
/// token (expired, revoked, or mangled while copying). Returns `None`
/// for unrelated errors.
fn token_error_message(addon_name: &str, err: &str) -> Option<String> {
    let lower = err.to_lowercase();
    if lower.contains("401") && (lower.contains("token") || lower.contains("expired")) {
        Some(format!(
            "addon `{addon_name}` token expired or invalid — log in at the addon's site, \
             paste the fresh URL into ~/.config/bitchord/addons/{addon_name}.url ({err})"
        ))
    } else {
        None
    }
}

fn full_params(manifest: &Manifest, mut params: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut all = vec![("quality".to_string(), manifest.quality.clone())];
    all.append(&mut params);
    all.extend(manifest.extra_params.clone());
    all
}

/// A resolved playable stream from an HTTP addon.
#[derive(Debug, Clone)]
pub struct ResolvedStream {
    /// Absolute media or manifest URL.
    pub url: String,
    /// Declared transport: "none" (direct file), "hls", or "dash".
    pub manifest: String,
    /// Declared source bit depth (0 = unknown).
    pub bit_depth: u64,
    /// Declared codec (e.g. "flac"), empty when unknown.
    pub codec: String,
    /// Declared bitrate in bits/sec (0 = unknown).
    pub bitrate: u64,
}

/// Resolve a playable stream URL for an HTTP addon track, in the
/// background. The receiver gets exactly one result.
pub fn resolve_stream(addon: Addon, id: String) -> mpsc::Receiver<Result<ResolvedStream, String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(format!("bitchord-addon-resolve-{}", addon.name))
        .spawn(move || {
            let _ = tx.send(resolve_stream_sync(&addon, &id));
        })
        .ok();
    rx
}

fn resolve_stream_sync(addon: &Addon, id: &str) -> Result<ResolvedStream, String> {
    let manifest = manifest_result(addon, 10).map_err(|e| {
        token_error_message(&addon.name, &e)
            .unwrap_or_else(|| format!("addon `{}` manifest failed: {e}", addon.name))
    })?;
    if manifest.auth_required {
        return Err(AUTH_UNSUPPORTED.to_string());
    }
    let url = addon_url(
        addon,
        &format!("/stream/{}", percent_encode(id)),
        &full_params(&manifest, vec![]),
    );
    let v = http_get_json(&url, 15).map_err(|e| {
        if e.contains("401") {
            token_error_message(&addon.name, &e).unwrap_or_else(|| AUTH_UNSUPPORTED.to_string())
        } else {
            format!("addon `{}` stream failed: {e}", addon.name)
        }
    })?;
    resolved_from_json(&v, &addon.name)
}

/// Parse a `/stream` response body (unit-testable; network-free).
fn resolved_from_json(v: &serde_json::Value, addon_name: &str) -> Result<ResolvedStream, String> {
    if v.get("encrypted").and_then(|e| e.as_bool()) == Some(true) {
        return Err(format!(
            "addon `{}` returned an encrypted stream",
            addon_name
        ));
    }
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return Err(format!("addon `{}`: {err}", addon_name));
    }
    let media = v
        .get("url")
        .and_then(|u| u.as_str())
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .ok_or_else(|| format!("addon `{}` returned no playable URL", addon_name))?;
    let manifest = v
        .get("manifest")
        .and_then(|m| m.as_str())
        .unwrap_or("none")
        .to_ascii_lowercase();
    // Declared format metadata (docs: bitrate may be bps or kbps —
    // values under 10000 are kbps by convention).
    let bitrate_raw = v.get("bitrate").and_then(|b| b.as_u64()).unwrap_or(0);
    let bitrate = if bitrate_raw > 0 && bitrate_raw < 10_000 {
        bitrate_raw * 1000
    } else {
        bitrate_raw
    };
    Ok(ResolvedStream {
        url: media.to_string(),
        manifest,
        bit_depth: v.get("bitDepth").and_then(|b| b.as_u64()).unwrap_or(0),
        codec: v
            .get("codec")
            .and_then(|c| c.as_str())
            .unwrap_or_default()
            .to_string(),
        bitrate,
    })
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

fn from_http_json(v: &serde_json::Value) -> Option<AddonSong> {
    let id = v.get("id")?.as_str()?.to_string();
    let title = v.get("title")?.as_str()?.to_string();
    if id.is_empty() || title.is_empty() {
        return None;
    }
    let duration = match v.get("duration") {
        Some(serde_json::Value::Number(n)) => {
            crate::library::format_duration(n.as_f64().filter(|f| f.is_finite() && *f >= 0.0))
        }
        Some(serde_json::Value::String(s)) => match s.trim().parse::<f64>() {
            Ok(secs) if secs >= 0.0 => crate::library::format_duration(Some(secs)),
            _ => s.clone(),
        },
        _ => String::new(),
    };
    let detail = v
        .get("audioQuality")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("format").and_then(|x| x.as_str()))
        .unwrap_or_default()
        .to_string();
    let art_url = v
        .get("artworkURL")
        .or_else(|| v.get("albumArtworkURL"))
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    Some(AddonSong {
        id,
        title,
        artist: v
            .get("artist")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        album: v
            .get("album")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        duration,
        detail,
        art_url,
    })
}

fn run_search_http(addon: &Addon, query: &str) -> AddonSearchOutcome {
    let manifest = match manifest_result(addon, 10) {
        Ok(m) => m,
        Err(e) => {
            return AddonSearchOutcome::Err {
                message: token_error_message(&addon.name, &e)
                    .unwrap_or_else(|| format!("addon `{}` manifest failed: {e}", addon.name)),
            };
        }
    };
    if manifest.auth_required {
        return AddonSearchOutcome::Err {
            message: AUTH_UNSUPPORTED.to_string(),
        };
    }
    let url = addon_url(
        addon,
        "/search",
        &full_params(&manifest, vec![("q".to_string(), query.to_string())]),
    );
    let v = match http_get_json(&url, 15) {
        Ok(v) => v,
        Err(e) => {
            return AddonSearchOutcome::Err {
                message: if e.contains("401") {
                    token_error_message(&addon.name, &e)
                        .unwrap_or_else(|| AUTH_UNSUPPORTED.to_string())
                } else {
                    format!("addon `{}` search failed: {e}", addon.name)
                },
            };
        }
    };
    let Some(tracks) = v.get("tracks").and_then(|t| t.as_array()) else {
        return AddonSearchOutcome::Err {
            message: format!("addon `{}` returned no tracks array", addon.name),
        };
    };
    AddonSearchOutcome::Ok {
        songs: tracks.iter().filter_map(from_http_json).collect(),
    }
}

fn run_search(addon: &Addon, query: &str) -> AddonSearchOutcome {
    if addon.is_http() {
        return run_search_http(addon, query);
    }
    let cmd = match &addon.kind {
        AddonKind::Exec(cmd) => cmd,
        AddonKind::Http { .. } => unreachable!(),
    };
    let out = std::process::Command::new(cmd)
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
    if addon.is_http() {
        return run_fetch_http(addon, id, dest);
    }
    let cmd = match &addon.kind {
        AddonKind::Exec(cmd) => cmd,
        AddonKind::Http { .. } => unreachable!(),
    };
    let out = std::process::Command::new(cmd)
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

fn run_fetch_http(addon: &Addon, id: &str, dest: &Path) -> Result<()> {
    if let Some(m) = manifest_for(addon, 10) {
        if !m.allow_downloads {
            anyhow::bail!(
                "addon `{}` is streaming-only (allowDownloads=0)",
                addon.name
            );
        }
    }
    let resolved = resolve_stream_sync(addon, id).map_err(|e| anyhow::anyhow!(e))?;
    if resolved.manifest == "dash" || resolved.manifest == "hls" {
        anyhow::bail!(
            "addon `{}` stream is a {} manifest and cannot be cached as a file (stream it with mpv)",
            addon.name,
            resolved.manifest
        );
    }
    let media = resolved.url;
    use std::io::Write as _;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start download runtime")?;
    let mut file = std::fs::File::create(dest).context("cannot write addon cache file")?;
    let downloaded = rt.block_on(async {
        let client = rusty_ytdl::reqwest::Client::new();
        let mut resp = client
            .get(&media)
            .timeout(std::time::Duration::from_secs(180))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("stream download failed: {e}"))?;
        if !resp.status().is_success() {
            anyhow::bail!("stream download HTTP {}", resp.status());
        }
        let mut total: u64 = 0;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| anyhow::anyhow!("stream interrupted: {e}"))?
        {
            file.write_all(&chunk)
                .context("cannot write addon cache file")?;
            total += chunk.len() as u64;
        }
        Ok::<u64, anyhow::Error>(total)
    })?;
    file.flush().ok();
    if downloaded == 0 {
        let _ = std::fs::remove_file(dest);
        anyhow::bail!("addon stream download wrote no audio");
    }
    Ok(())
}

/// Best-effort `info` for health checks; `None` when the addon is broken.
pub fn info(addon: &Addon) -> Option<(String, String)> {
    if addon.is_http() {
        let m = manifest_for(addon, 5)?;
        return Some((
            if m.name.is_empty() {
                addon.name.clone()
            } else {
                m.name
            },
            if m.version.is_empty() {
                "?".to_string()
            } else {
                m.version
            },
        ));
    }
    let cmd = match &addon.kind {
        AddonKind::Exec(cmd) => cmd,
        AddonKind::Http { .. } => unreachable!(),
    };
    let out = std::process::Command::new(cmd).arg("info").output().ok()?;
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
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
    fn http_addon_url_and_manifest_parsing() {
        assert_eq!(
            normalize_addon_url("https://audio.example.com/manifest.json"),
            Some(("https://audio.example.com".to_string(), Vec::new()))
        );
        assert_eq!(
            normalize_addon_url("https://audio.example.com/"),
            Some(("https://audio.example.com".to_string(), Vec::new()))
        );
        assert_eq!(
            normalize_addon_url("https://host.example/TOKEN/quality/manifest.json?sources=tidal"),
            Some((
                "https://host.example/TOKEN/quality".to_string(),
                vec!["sources=tidal".to_string()]
            ))
        );
        assert_eq!(normalize_addon_url("ftp://x.example"), None);
        assert_eq!(percent_encode("a b/c?d"), "a%20b%2Fc%3Fd");
        assert_eq!(percent_encode("ok-._~"), "ok-._~");

        let v: serde_json::Value = serde_json::json!({
            "id": "dev.example.addon",
            "name": "Demo",
            "version": "1.2.0",
            "resources": ["search", "stream"],
            "allowDownloads": 0,
            "settings": [
                {"key": "quality", "type": "select", "default": "lossless",
                 "options": [{"value": "max", "label": "Max"}, {"value": "high", "label": "High"}]},
                {"key": "region", "default": "us"}
            ]
        });
        let m = parse_manifest(&v).expect("manifest");
        assert_eq!(m.quality, "max", "first quality option wins");
        assert!(!m.allow_downloads);
        assert!(!m.auth_required);
        assert_eq!(
            m.extra_params,
            vec![("region".to_string(), "us".to_string())]
        );

        let v2: serde_json::Value = serde_json::json!({
            "id": "x", "bitchordAuth": "true"
        });
        let m2 = parse_manifest(&v2).expect("manifest2");
        assert!(m2.auth_required);
        assert!(m2.allow_downloads, "default allowed");
        assert_eq!(m2.quality, "LOSSLESS");
    }

    #[test]
    fn resolved_stream_parses_declared_format() {
        let v: serde_json::Value = serde_json::json!({
            "url": "https://cdn.example.com/track.mpd",
            "manifest": "DASH",
            "codec": "flac",
            "bitDepth": 24,
            "bitrate": 4608,
            "encrypted": false
        });
        let r = resolved_from_json(&v, "demo").expect("resolved");
        assert_eq!(r.manifest, "dash");
        assert_eq!(r.bit_depth, 24);
        assert_eq!(r.codec, "flac");
        assert_eq!(r.bitrate, 4_608_000, "kbps convention normalized to bps");
        let enc: serde_json::Value = serde_json::json!({
            "url": "https://x/y.flac", "encrypted": true
        });
        assert!(resolved_from_json(&enc, "demo").is_err());
    }

    #[test]
    fn token_error_message_detects_expired_tokens() {
        let expired = token_error_message(
            "zerounified",
            "HTTP 401 Unauthorized: {\"error\":\"Invalid or expired Discord token.\"}",
        )
        .expect("401 token error recognized");
        assert!(expired.contains("zerounified"), "{expired}");
        assert!(expired.contains(".url"), "{expired}");
        assert!(token_error_message("x", "HTTP 403 Forbidden").is_none());
        assert!(token_error_message("x", "HTTP 401").is_none());
    }

    #[test]
    fn http_search_track_parsing() {
        let v: serde_json::Value = serde_json::json!({
            "id": "t1", "title": "Song", "artist": "Art", "album": "Alb",
            "duration": 242.5, "artworkURL": "https://x/art.jpg",
            "format": "flac", "audioQuality": "LOSSLESS"
        });
        let s = from_http_json(&v).expect("song");
        assert_eq!(s.duration, "4:03");
        assert_eq!(s.art_url, "https://x/art.jpg");
        assert_eq!(s.detail, "LOSSLESS");
        assert!(from_http_json(&serde_json::json!({"title": "no id"})).is_none());
    }

    #[test]
    fn discovers_http_url_files() {
        let _guard = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = test_dir("bitchord-test-addons-url");
        std::fs::write(
            dir.join("demo.url"),
            "https://audio.example.com/manifest.json\n",
        )
        .unwrap();
        std::env::set_var("BITCHORD_ADDONS", &dir);
        let found = discover();
        std::env::remove_var("BITCHORD_ADDONS");
        let http = found
            .iter()
            .find(|a| a.name == "demo")
            .expect("url addon discovered");
        assert_eq!(http.base_url(), Some("https://audio.example.com"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_parses_songs_and_rejects_bad_json() {
        let dir = test_dir("bitchord-test-addons-search");
        let good = Addon::exec("good".to_string(), fake_addon(&dir, "good", "ok"));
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
        let bad = Addon::exec("bad".to_string(), fake_addon(&dir, "bad", "badjson"));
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
        let good = Addon::exec("good".to_string(), fake_addon(&dir, "good", "ok"));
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

        let bad = Addon::exec("badf".to_string(), fake_addon(&dir, "badf", "fail"));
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
