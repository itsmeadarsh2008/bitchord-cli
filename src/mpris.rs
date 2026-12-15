//! MPRIS media-player advertisement over the session bus.
//!
//! KDE Connect (and any MPRIS client) only sees players that announce
//! themselves on D-Bus. This module registers
//! `org.mpris.MediaPlayer2.bitchord`, publishes the current track,
//! playback state and volume, and routes remote commands (play, pause,
//! next, previous, seek, volume, quit) back into the app.
//!
//! The bus side lives on its own thread with its own tokio runtime; the
//! UI thread pushes a [`CoreSnapshot`] in every frame via
//! [`App::poll_mpris`] and drains incoming [`MprisCommand`]s there.
//! When no session bus exists (tests, minimal environments),
//! [`MprisHandle::start`] returns `None` and the app runs as before.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use zbus::object_server::SignalContext;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, ConnectionBuilder};

use crate::app::{App, RepeatMode};
use crate::library::{Track, TrackSource};

/// Object path serving both MPRIS interfaces.
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
/// Well-known bus name for this player.
const BUS_NAME: &str = "org.mpris.MediaPlayer2.bitchord";

/// Remote-control command from an MPRIS client, applied on the UI thread.
#[derive(Debug, Clone)]
enum MprisCommand {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    /// Relative seek, microseconds.
    Seek(i64),
    /// Absolute position, microseconds.
    SetPosition(i64),
    /// Volume 0.0–1.0.
    SetVolume(f64),
    Quit,
}

/// Everything an MPRIS client may read, minus the live position (which
/// changes continuously and is polled, never signalled).
#[derive(Debug, Clone, Default, PartialEq)]
struct CoreSnapshot {
    status: String,
    loop_status: String,
    shuffle: bool,
    volume: f64,
    title: String,
    artists: Vec<String>,
    album: String,
    length_us: Option<i64>,
    art_url: Option<String>,
    track_id: String,
    can_play: bool,
    can_pause: bool,
    can_next: bool,
    can_prev: bool,
    can_seek: bool,
}

/// Shared bus/UI state. The UI thread writes, the bus thread reads.
struct Shared {
    core: CoreSnapshot,
    /// Last reported position, microseconds.
    position_us: i64,
    /// Set when a remote seek lands; the watcher answers with `Seeked`.
    pending_seek: bool,
    revision: u64,
    cmds: VecDeque<MprisCommand>,
    last_track_key: String,
    track_counter: u64,
    /// Cover art URL resolved for the current track (avoids re-dumping).
    last_art_url: Option<String>,
}

impl Shared {
    fn initial() -> Self {
        Self {
            core: CoreSnapshot {
                status: "Stopped".to_string(),
                loop_status: "None".to_string(),
                track_id: "/org/bitchord/Track/0".to_string(),
                ..Default::default()
            },
            position_us: 0,
            pending_seek: false,
            revision: 0,
            cmds: VecDeque::new(),
            last_track_key: String::new(),
            track_counter: 0,
            last_art_url: None,
        }
    }
}

/// Live handle owned by [`App`]. `None` when no bus is available.
pub struct MprisHandle {
    shared: Arc<Mutex<Shared>>,
}

/// Build the advertisable core state for the app's current moment.
/// `track_id`/`art_url` are resolved by the caller (they only change
/// with the track).
fn snapshot_core(app: &App, track_id: &str, art_url: Option<String>) -> CoreSnapshot {
    let current = app.current_track();
    let status = match current {
        None => "Stopped",
        Some(_) if app.player.paused() => "Paused",
        Some(_) => "Playing",
    }
    .to_string();
    let loop_status = match app.repeat {
        RepeatMode::Off => "None",
        RepeatMode::One => "Track",
        RepeatMode::All => "Playlist",
    }
    .to_string();
    let length_us = current.and_then(|t| t.duration_secs).map(secs_to_us);
    let has_tracks = app.visible_len() > 0;
    CoreSnapshot {
        status,
        loop_status,
        shuffle: app.shuffle,
        volume: app.player.volume() as f64,
        title: current.map(|t| t.title.clone()).unwrap_or_default(),
        artists: current
            .map(|t| {
                if t.artist.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![t.artist.clone()]
                }
            })
            .unwrap_or_default(),
        album: current.map(|t| t.album.clone()).unwrap_or_default(),
        length_us,
        art_url,
        track_id: track_id.to_string(),
        can_play: has_tracks,
        can_pause: current.is_some(),
        can_next: has_tracks,
        can_prev: has_tracks,
        can_seek: length_us.is_some(),
    }
}

/// Seconds to whole microseconds for `mpris:length`/`Position`.
fn secs_to_us(d: f64) -> i64 {
    (d.max(0.0) * 1_000_000.0) as i64
}

/// Stable identity of the current track for change detection.
fn current_key(app: &App) -> Option<String> {
    app.current_track().map(|t| match &t.source {
        TrackSource::YouTube { video_id } => format!("yt:{video_id}"),
        _ => format!("file:{}", t.path.display()),
    })
}

/// Cover art URL for the current track: the remote thumbnail when the
/// track has one, else the embedded picture dumped to a cache file.
fn resolve_art_url(track: &Track) -> Option<String> {
    if !track.art_url.is_empty() {
        return Some(track.art_url.clone());
    }
    cached_art_file(track).map(|p| format!("file://{}", percent_encode(&p.display().to_string())))
}

/// Dump an embedded picture to the MPRIS art cache (once per track).
fn cached_art_file(track: &Track) -> Option<PathBuf> {
    let bytes = crate::library::embedded_art(&track.path)?;
    let ext = if bytes.starts_with(&[0xFF, 0xD8]) {
        "jpg"
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else {
        return None;
    };
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    track.path.to_string_lossy().hash(&mut hasher);
    let dir = mpris_art_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(format!("{:x}.{ext}", hasher.finish()));
    if !file.exists() {
        std::fs::write(&file, &bytes).ok()?;
    }
    Some(file)
}

fn mpris_art_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| {
                let mut p = PathBuf::from(h);
                p.push(".cache");
                p
            })
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("bitchord").join("mpris-art")
}

fn percent_encode(s: &str) -> String {
    s.replace('%', "%25")
        .replace(' ', "%20")
        .replace('#', "%23")
}

/// Owned D-Bus value for metadata building (`Value` converts
/// broadly; `OwnedValue` only accepts borrowed zvariant types).
fn owned<'a>(v: impl Into<Value<'a>>) -> Option<OwnedValue> {
    OwnedValue::try_from(v.into()).ok()
}

/// MPRIS metadata dictionary for a snapshot (pure; unit-tested).
fn metadata_map(core: &CoreSnapshot) -> HashMap<String, OwnedValue> {
    let mut m = HashMap::new();
    if let Ok(path) = ObjectPath::try_from(core.track_id.as_str()) {
        if let Some(v) = owned(path) {
            m.insert("mpris:trackid".to_string(), v);
        }
    }
    if let Some(len) = core.length_us {
        if let Some(v) = owned(len) {
            m.insert("mpris:length".to_string(), v);
        }
    }
    if !core.title.is_empty() {
        if let Some(v) = owned(core.title.clone()) {
            m.insert("xesam:title".to_string(), v);
        }
    }
    if !core.artists.is_empty() {
        if let Some(v) = owned(core.artists.clone()) {
            m.insert("xesam:artist".to_string(), v);
        }
    }
    if !core.album.is_empty() {
        if let Some(v) = owned(core.album.clone()) {
            m.insert("xesam:album".to_string(), v);
        }
    }
    if let Some(url) = &core.art_url {
        if let Some(v) = owned(url.clone()) {
            m.insert("mpris:artUrl".to_string(), v);
        }
    }
    m
}

// -- D-Bus interfaces --------------------------------------------------------

struct MprisRoot {
    shared: Arc<Mutex<Shared>>,
}

impl MprisRoot {
    fn push(&self, cmd: MprisCommand) {
        if let Ok(mut s) = self.shared.lock() {
            s.cmds.push_back(cmd);
        }
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl MprisRoot {
    #[zbus(property)]
    fn identity(&self) -> String {
        "bitchord".to_string()
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "bitchord".to_string()
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec!["file".to_string(), "http".to_string(), "https".to_string()]
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        vec![
            "audio/mpeg".to_string(),
            "audio/mp3".to_string(),
            "audio/flac".to_string(),
            "audio/mp4".to_string(),
            "audio/x-m4a".to_string(),
            "audio/aac".to_string(),
            "audio/ogg".to_string(),
            "audio/opus".to_string(),
            "audio/wav".to_string(),
            "audio/x-wav".to_string(),
        ]
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    fn quit(&self) {
        self.push(MprisCommand::Quit);
    }

    fn raise(&self) {}
}

struct MprisPlayer {
    shared: Arc<Mutex<Shared>>,
}

impl MprisPlayer {
    fn core(&self) -> CoreSnapshot {
        self.shared
            .lock()
            .map(|s| s.core.clone())
            .unwrap_or_default()
    }

    fn push(&self, cmd: MprisCommand) {
        if let Ok(mut s) = self.shared.lock() {
            s.cmds.push_back(cmd);
        }
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl MprisPlayer {
    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.core().status
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        self.core().loop_status
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        self.core().shuffle
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        metadata_map(&self.core())
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.core().volume
    }

    #[zbus(property)]
    fn set_volume(&self, volume: f64) {
        self.push(MprisCommand::SetVolume(volume.clamp(0.0, 1.0)));
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        self.shared.lock().map(|s| s.position_us).unwrap_or(0)
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.core().can_next
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.core().can_prev
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.core().can_play
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.core().can_pause
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.core().can_seek
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }

    fn next(&self) {
        self.push(MprisCommand::Next);
    }

    fn previous(&self) {
        self.push(MprisCommand::Previous);
    }

    fn pause(&self) {
        self.push(MprisCommand::Pause);
    }

    fn play_pause(&self) {
        self.push(MprisCommand::Toggle);
    }

    fn stop(&self) {
        self.push(MprisCommand::Pause);
    }

    fn play(&self) {
        self.push(MprisCommand::Play);
    }

    /// Relative seek in microseconds (may be negative).
    fn seek(&self, offset: i64) {
        self.push(MprisCommand::Seek(offset));
    }

    /// Absolute seek in microseconds to the track in `track_id`.
    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) {
        let current = self
            .shared
            .lock()
            .map(|s| s.core.track_id.clone())
            .unwrap_or_default();
        if track_id.to_string() != current {
            return;
        }
        self.push(MprisCommand::SetPosition(position.max(0)));
    }

    #[zbus(signal)]
    async fn seeked(
        #[zbus(signal_context)] ctxt: &SignalContext<'_>,
        position: i64,
    ) -> zbus::Result<()>;
}

// -- background service -----------------------------------------------------

async fn serve(shared: Arc<Mutex<Shared>>) -> zbus::Result<Connection> {
    let conn = ConnectionBuilder::session()?
        .name(BUS_NAME)?
        .serve_at(
            OBJECT_PATH,
            MprisRoot {
                shared: shared.clone(),
            },
        )?
        .serve_at(OBJECT_PATH, MprisPlayer { shared })?
        .build()
        .await?;
    Ok(conn)
}

/// Emit property changes and `Seeked` until the process exits.
async fn watch_forever(conn: Connection, shared: Arc<Mutex<Shared>>) {
    let path = ObjectPath::try_from(OBJECT_PATH).expect("static object path");
    let mut last: Option<CoreSnapshot> = None;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let (core, pos, seek) = match shared.lock() {
            Ok(mut s) => {
                let seek = s.pending_seek;
                s.pending_seek = false;
                (s.core.clone(), s.position_us, seek)
            }
            Err(_) => continue,
        };
        if last.as_ref() != Some(&core) {
            if let Ok(ctxt) = SignalContext::new(&conn, path.clone()) {
                if let Ok(player) = conn
                    .object_server()
                    .interface::<ObjectPath<'_>, MprisPlayer>(path.clone())
                    .await
                {
                    let iface = player.get().await;
                    iface.metadata_changed(&ctxt).await.ok();
                    iface.playback_status_changed(&ctxt).await.ok();
                    iface.volume_changed(&ctxt).await.ok();
                    iface.shuffle_changed(&ctxt).await.ok();
                    iface.loop_status_changed(&ctxt).await.ok();
                }
            }
            last = Some(core);
        }
        if seek {
            if let Ok(ctxt) = SignalContext::new(&conn, path.clone()) {
                MprisPlayer::seeked(&ctxt, pos).await.ok();
            }
        }
    }
}

impl MprisHandle {
    /// Register on the session bus and serve MPRIS in the background.
    /// Returns `None` when no bus is reachable or the name is taken,
    /// in which case the app simply runs without MPRIS.
    pub fn start() -> Option<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let shared = Arc::new(Mutex::new(Shared::initial()));
        let conn = runtime.block_on(connect(shared.clone())).ok()?;
        let thread_shared = shared.clone();
        std::thread::spawn(move || {
            runtime.block_on(watch_forever(conn, thread_shared));
        });
        Some(Self { shared })
    }

    /// Async variant of [`MprisHandle::start`] for contexts that
    /// already run a runtime (tests); the watcher joins the ambient
    /// runtime instead of a private thread.
    pub async fn start_async() -> Option<Self> {
        let shared = Arc::new(Mutex::new(Shared::initial()));
        let conn = connect(shared.clone()).await.ok()?;
        let task_shared = shared.clone();
        tokio::spawn(async move { watch_forever(conn, task_shared).await });
        Some(Self { shared })
    }
}

/// Connect to the session bus, claim the player name and serve both
/// MPRIS interfaces.
async fn connect(shared: Arc<Mutex<Shared>>) -> zbus::Result<Connection> {
    serve(shared).await
}

// -- UI-thread sync ----------------------------------------------------------

impl App {
    /// Push state to the bus and apply pending remote commands.
    /// Returns true when a remote client asked to quit.
    pub fn poll_mpris(&mut self) -> bool {
        let Some(shared) = self.mpris.as_ref().map(|h| h.shared.clone()) else {
            return false;
        };
        let cmds: Vec<MprisCommand> = shared
            .lock()
            .map(|mut s| std::mem::take(&mut s.cmds).into_iter().collect())
            .unwrap_or_default();
        let mut quit = false;
        let mut seeked = false;
        for cmd in cmds {
            match cmd {
                MprisCommand::Play => {
                    if self.current_track().is_some() {
                        if self.player.paused() {
                            self.player.toggle_pause();
                        }
                    } else {
                        self.play_selected();
                    }
                }
                MprisCommand::Pause => {
                    if self.is_playing() {
                        self.player.toggle_pause();
                    }
                }
                MprisCommand::Toggle => self.player.toggle_pause(),
                MprisCommand::Next => self.next(),
                MprisCommand::Previous => self.prev(),
                MprisCommand::Seek(off) => {
                    self.player.seek_by(off as f64 / 1_000_000.0);
                    seeked = true;
                }
                MprisCommand::SetPosition(pos) => {
                    self.player.seek_to(pos.max(0) as f64 / 1_000_000.0);
                    seeked = true;
                }
                MprisCommand::SetVolume(v) => self.player.set_volume(v.clamp(0.0, 1.0) as f32),
                MprisCommand::Quit => quit = true,
            }
        }

        let key = current_key(self).unwrap_or_default();
        let (track_id, art_url) = match shared.lock() {
            Ok(mut s) => {
                if s.last_track_key != key {
                    s.last_track_key = key;
                    s.track_counter += 1;
                    let art = self.current_track().and_then(resolve_art_url);
                    s.last_art_url = art.clone();
                    (format!("/org/bitchord/Track/{}", s.track_counter), art)
                } else {
                    (
                        format!("/org/bitchord/Track/{}", s.track_counter),
                        s.last_art_url.clone(),
                    )
                }
            }
            Err(_) => return quit,
        };
        // First poll ever still uses Track/0 until a track is current.
        let track_id = if track_id.ends_with("/Track/0") {
            "/org/bitchord/Track/0".to_string()
        } else {
            track_id
        };
        let core = snapshot_core(self, &track_id, art_url);
        let position_us = secs_to_us(self.player.position_secs());
        if let Ok(mut s) = shared.lock() {
            if s.core != core {
                s.core = core;
                s.revision += 1;
            }
            s.position_us = position_us;
            s.pending_seek |= seeked;
        }
        quit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::TrackSource;

    fn test_track(title: &str, duration: Option<f64>) -> Track {
        Track {
            path: PathBuf::from(format!("/music/{title}")),
            title: title.to_string(),
            artist: "Some Artist".to_string(),
            album: "Some Album".to_string(),
            duration_secs: duration,
            source: TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        }
    }

    #[test]
    fn time_conversions_are_exact_microseconds() {
        assert_eq!(secs_to_us(326.0), 326_000_000);
        assert_eq!(secs_to_us(0.034), 34_000);
        assert_eq!(secs_to_us(-5.0), 0);
    }

    #[test]
    fn stopped_snapshot_has_no_track_metadata() {
        let app = App::new(
            vec![test_track("a", Some(120.0))],
            "/music".to_string(),
            false,
            1.0,
        );
        let core = snapshot_core(&app, "/org/bitchord/Track/0", None);
        assert_eq!(core.status, "Stopped");
        assert_eq!(core.loop_status, "None");
        assert!(!core.shuffle);
        assert!((core.volume - 1.0).abs() < f64::EPSILON);
        assert!(core.can_play);
        assert!(!core.can_pause);
        assert!(!core.can_seek);
        let meta = metadata_map(&core);
        assert!(meta.contains_key("mpris:trackid"));
        assert!(!meta.contains_key("xesam:title"));
        assert!(!meta.contains_key("mpris:length"));
    }

    #[test]
    fn metadata_map_carries_full_track() {
        let core = CoreSnapshot {
            status: "Playing".to_string(),
            loop_status: "Playlist".to_string(),
            shuffle: true,
            volume: 0.5,
            title: "Song".to_string(),
            artists: vec!["Singer".to_string()],
            album: "Record".to_string(),
            length_us: Some(180_000_000),
            art_url: Some("file:///tmp/cover.jpg".to_string()),
            track_id: "/org/bitchord/Track/7".to_string(),
            can_play: true,
            can_pause: true,
            can_next: true,
            can_prev: true,
            can_seek: true,
        };
        let meta = metadata_map(&core);
        assert_eq!(meta.len(), 6);
        assert!(meta.contains_key("mpris:trackid"));
        assert!(meta.contains_key("mpris:length"));
        assert!(meta.contains_key("xesam:title"));
        assert!(meta.contains_key("xesam:artist"));
        assert!(meta.contains_key("xesam:album"));
        assert!(meta.contains_key("mpris:artUrl"));
    }

    #[test]
    fn embedded_cover_is_cached_as_file_url() {
        let dir = std::env::temp_dir().join("bitchord-test-mpris-art");
        std::fs::create_dir_all(&dir).unwrap();
        let song = dir.join("covered.mp3");
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-f",
                "lavfi",
                "-i",
                "color=c=#3366cc:s=120x120:d=1",
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-c:a",
                "libmp3lame",
                "-c:v",
                "png",
                "-id3v2_version",
                "3",
            ])
            .arg(&song)
            .output()
            .expect("ffmpeg");
        assert!(made.status.success());
        let track = Track {
            path: song,
            title: "Cover".to_string(),
            artist: String::new(),
            album: String::new(),
            duration_secs: None,
            source: TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        };
        let url = resolve_art_url(&track).expect("embedded art url");
        assert!(url.starts_with("file://"), "got {url}");
        let file = url.trim_start_matches("file://").replace("%20", " ");
        assert!(std::path::Path::new(&file).exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// End-to-end against the real session bus: register, sync a
    /// fixture app, and read the properties back as any MPRIS client
    /// (KDE Connect) would. Skips when the bus is missing or the name
    /// is already taken by a running instance.
    #[tokio::test]
    async fn live_bus_registers_player() {
        use crossterm::event::{KeyCode, KeyModifiers};
        use std::io::Write as _;
        use zbus::fdo::PropertiesProxy;
        use zbus::names::InterfaceName;

        let player_iface = InterfaceName::try_from("org.mpris.MediaPlayer2.Player").unwrap();
        let root_iface = InterfaceName::try_from("org.mpris.MediaPlayer2").unwrap();

        // One second of silence; valid enough for Symphonia's reader.
        let dir = std::env::temp_dir().join("bitchord-test-mpris-play");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("tone.wav");
        {
            let rate = 8000u32;
            let data_bytes = rate * 2;
            let mut f = std::fs::File::create(&wav).unwrap();
            f.write_all(b"RIFF").unwrap();
            f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
            f.write_all(b"WAVEfmt ").unwrap();
            f.write_all(&16u32.to_le_bytes()).unwrap();
            f.write_all(&1u16.to_le_bytes()).unwrap();
            f.write_all(&1u16.to_le_bytes()).unwrap();
            f.write_all(&rate.to_le_bytes()).unwrap();
            f.write_all(&(rate * 2).to_le_bytes()).unwrap();
            f.write_all(&2u16.to_le_bytes()).unwrap();
            f.write_all(&16u16.to_le_bytes()).unwrap();
            f.write_all(b"data").unwrap();
            f.write_all(&data_bytes.to_le_bytes()).unwrap();
            f.write_all(&vec![0u8; data_bytes as usize]).unwrap();
        }
        let track = Track {
            path: wav,
            title: "tone".to_string(),
            artist: "Some Artist".to_string(),
            album: String::new(),
            duration_secs: Some(1.0),
            source: TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        };
        let mut app = App::new(vec![track], dir.to_string_lossy().into_owned(), false, 1.0);

        let Some(handle) = MprisHandle::start_async().await else {
            eprintln!("SKIP: no session bus or name taken");
            std::fs::remove_dir_all(&dir).ok();
            return;
        };
        app.mpris = Some(handle);
        assert!(!app.poll_mpris());
        // Let the watcher emit at least once.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let conn = Connection::session().await.expect("session bus");
        let proxy = PropertiesProxy::builder(&conn)
            .destination(BUS_NAME)
            .expect("destination")
            .path(OBJECT_PATH)
            .expect("path")
            .build()
            .await
            .expect("proxy");
        let status = proxy
            .get(player_iface.clone(), "PlaybackStatus")
            .await
            .expect("PlaybackStatus");
        assert_eq!(String::try_from(status).unwrap(), "Stopped");
        let identity = proxy.get(root_iface, "Identity").await.expect("Identity");
        assert_eq!(String::try_from(identity).unwrap(), "bitchord");

        // Play through the normal key handler, then confirm the bus
        // reports it as playing with its title.
        crate::handle_key(&mut app, &dir, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.poll_mpris());
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let status = proxy
            .get(player_iface.clone(), "PlaybackStatus")
            .await
            .expect("PlaybackStatus playing");
        assert_eq!(String::try_from(status).unwrap(), "Playing");
        let meta = proxy.get(player_iface, "Metadata").await.expect("Metadata");
        let meta: HashMap<String, OwnedValue> = HashMap::try_from(meta).expect("metadata dict");
        let title = meta
            .get("xesam:title")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| String::try_from(v).ok())
            .expect("title in metadata");
        assert_eq!(title, "tone");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Remote-control round trip: drive the player purely through D-Bus
    /// method calls and property sets (what KDE Connect sends) and
    /// confirm the app and the bus both follow. Skips without a bus.
    #[tokio::test]
    async fn remote_commands_drive_playback() {
        use zbus::fdo::PropertiesProxy;
        use zbus::names::InterfaceName;

        let player_iface = InterfaceName::try_from("org.mpris.MediaPlayer2.Player").unwrap();

        let dir = std::env::temp_dir().join("bitchord-test-mpris-remote");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = |name: &str| {
            use std::io::Write as _;
            let path = dir.join(name);
            let rate = 8000u32;
            let data_bytes = rate * 2;
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(b"RIFF").unwrap();
            f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
            f.write_all(b"WAVEfmt ").unwrap();
            f.write_all(&16u32.to_le_bytes()).unwrap();
            f.write_all(&1u16.to_le_bytes()).unwrap();
            f.write_all(&1u16.to_le_bytes()).unwrap();
            f.write_all(&rate.to_le_bytes()).unwrap();
            f.write_all(&(rate * 2).to_le_bytes()).unwrap();
            f.write_all(&2u16.to_le_bytes()).unwrap();
            f.write_all(&16u16.to_le_bytes()).unwrap();
            f.write_all(b"data").unwrap();
            f.write_all(&data_bytes.to_le_bytes()).unwrap();
            f.write_all(&vec![0u8; data_bytes as usize]).unwrap();
            drop(f);
            path
        };
        let mk = |name: &str, path: PathBuf| Track {
            path,
            title: name.to_string(),
            artist: String::new(),
            album: String::new(),
            duration_secs: Some(1.0),
            source: TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        };
        let mut app = App::new(
            vec![mk("one", wav("one.wav")), mk("two", wav("two.wav"))],
            dir.to_string_lossy().into_owned(),
            false,
            1.0,
        );
        let Some(handle) = MprisHandle::start_async().await else {
            eprintln!("SKIP: no session bus or name taken");
            std::fs::remove_dir_all(&dir).ok();
            return;
        };
        app.mpris = Some(handle);
        assert!(!app.poll_mpris());

        let conn = Connection::session().await.expect("session bus");
        let methods = zbus::Proxy::new(&conn, BUS_NAME, OBJECT_PATH, &player_iface as &str)
            .await
            .expect("method proxy");
        let props = PropertiesProxy::builder(&conn)
            .destination(BUS_NAME)
            .expect("destination")
            .path(OBJECT_PATH)
            .expect("path")
            .build()
            .await
            .expect("property proxy");
        let status = || async {
            let v = props
                .get(player_iface.clone(), "PlaybackStatus")
                .await
                .expect("PlaybackStatus");
            String::try_from(v).unwrap()
        };

        // Play starts the selected track, Pause stops it again.
        methods
            .call::<_, _, ()>("Play", &())
            .await
            .expect("remote Play");
        assert!(app.poll_mpris());
        assert!(app.is_playing(), "remote Play did not start playback");
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert_eq!(status().await, "Playing");
        methods
            .call::<_, _, ()>("Pause", &())
            .await
            .expect("remote Pause");
        assert!(app.poll_mpris());
        assert!(!app.is_playing(), "remote Pause did not pause");

        // Next moves to the second track and the bus publishes it.
        methods
            .call::<_, _, ()>("Next", &())
            .await
            .expect("remote Next");
        assert!(app.poll_mpris());
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let meta = props
            .get(player_iface.clone(), "Metadata")
            .await
            .expect("Metadata");
        let meta: HashMap<String, OwnedValue> = HashMap::try_from(meta).expect("metadata dict");
        let title = meta
            .get("xesam:title")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| String::try_from(v).ok())
            .expect("title after Next");
        assert_eq!(title, "two");

        // Volume follows the property setter.
        let half = Value::from(0.5f64);
        props
            .set(player_iface, "Volume", &half)
            .await
            .expect("remote volume");
        assert!(app.poll_mpris());
        assert!((app.player.volume() - 0.5).abs() < 0.01);
        std::fs::remove_dir_all(&dir).ok();
    }
}
