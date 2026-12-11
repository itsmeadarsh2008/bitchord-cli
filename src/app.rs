//! App state: library, selection, queue movement and player orchestration.
//!
//! The [`App`] owns the local [`Track`] list, the YouTube Music results, and
//! the [`Player`] backend. It translates UI intents (play selected, next,
//! search, …) into player calls and turns [`PlayerEvent`]s (track ended,
//! errors) into state changes. YouTube search and downloads run on
//! background threads; their results arrive over channels pumped each tick.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Instant;

use rand::seq::SliceRandom;
use rand::thread_rng;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::StatefulProtocol;

use crate::addons::{self, Addon, AddonSearchOutcome};
use crate::library::{Track, TrackSource};
use crate::player::{Player, PlayerEvent};
use crate::ytmusic::{self, DownloadProgress, SearchOutcome, YtClient};

/// Repeat behaviour after the queue ends (or per track).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatMode {
    /// Stop after the last track.
    #[default]
    Off,
    /// Loop the whole queue.
    All,
    /// Replay the current track.
    One,
}

impl RepeatMode {
    pub fn cycle(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        }
    }
}

/// Which music source the list view is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Source {
    /// Files scanned from disk.
    #[default]
    Local,
    /// YouTube Music: cached downloads plus search results.
    YouTube,
    /// One discovered addon, by index into [`App::addons`].
    Addon(usize),
}

/// Transient UI mode: normal browsing, typing a search, or help overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Normal,
    Search,
    Help,
}

/// Central application state.
pub struct App {
    /// Local tracks, in scan order.
    pub tracks: Vec<Track>,
    /// YouTube tracks: cached downloads, replaced by search results.
    pub yt_tracks: Vec<Track>,
    /// Discovered addons (extra sources).
    pub addons: Vec<Addon>,
    /// Current addon source's tracks (search results).
    pub addon_tracks: Vec<Track>,
    /// Indices into the active list surviving the current search filter.
    visible: Vec<usize>,
    /// Position inside `visible` (the highlighted row).
    pub selected: usize,
    /// Loaded track: (source list, index into it).
    current: Option<(Source, usize)>,
    /// Which source the list view is showing.
    pub source: Source,
    pub player: Player,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub mode: Mode,
    pub search: String,
    /// Last backend error / status line for the footer.
    pub message: Option<String>,
    /// Directory the local library was scanned from (for the header/rescan).
    pub music_dir: String,
    yt_client: Option<YtClient>,
    yt_search: Option<(String, mpsc::Receiver<SearchOutcome>)>,
    /// True while a YouTube search is in flight.
    pub yt_searching: bool,
    addon_search: Option<(usize, mpsc::Receiver<AddonSearchOutcome>, Instant)>,
    /// True while an addon search is in flight.
    pub addon_searching: bool,
    download: Option<mpsc::Receiver<DownloadProgress>>,
    /// When the current download started (both YT and addon fetches).
    download_since: Option<Instant>,
    /// Track waiting for its download to finish.
    pending: Option<(Source, Track)>,
    /// Latest download status line ("buffering… 45%").
    pub dl_status: Option<String>,
    /// Terminal graphics picker for album art (Kitty/Sixel/iTerm2/
    /// half-blocks). Queried once at startup via [`App::init_art_picker`];
    /// `None` (tests, no tty) falls back to hand-rendered half-blocks.
    pub picker: Option<Picker>,
    /// Live image protocol for the current track, keyed by
    /// (track path, area width, area height).
    pub art_protocol: Option<(ArtKey, StatefulProtocol)>,
    /// Hand-encoded Sixel image (used when the picker selects Sixel):
    /// our own crop+encode avoids ratatui-image's cursor-drifting clear.
    pub art_sixel: Option<(ArtKey, Option<crate::art::SixelImage>)>,
    /// Desired art key seen at a new size, with when it first appeared:
    /// rebuilds wait for the size to settle (150 ms) during resizes.
    pub art_pending: Option<(ArtKey, std::time::Instant)>,
    /// Set during draw when a stale Kitty image must be deleted; the
    /// terminal loop flushes the delete sequence after the frame.
    pub kitty_clear_pending: bool,
    /// In-flight metadata backfill for cached tracks lacking sidecars.
    meta_fill: Option<mpsc::Receiver<Vec<(String, ytmusic::YtMeta)>>>,
    meta_fill_started: bool,
    /// Track behind the current download (for its sidecar metadata).
    download_track: Option<Track>,
}

/// Identity of [`App::art_protocol`]: rebuild when track or area changes.
pub type ArtKey = (PathBuf, u16, u16);

/// Parse a `BITCHORD_ART_PROTOCOL` override value.
fn parse_art_protocol(value: &str) -> Option<ProtocolType> {
    match value.trim().to_ascii_lowercase().as_str() {
        "kitty" => Some(ProtocolType::Kitty),
        "sixel" => Some(ProtocolType::Sixel),
        "iterm2" | "iterm" => Some(ProtocolType::Iterm2),
        "halfblocks" | "halfblock" => Some(ProtocolType::Halfblocks),
        _ => None,
    }
}

impl App {
    pub fn new(tracks: Vec<Track>, music_dir: String, shuffle: bool, volume: f32) -> Self {
        let player = Player::new();
        player.set_volume(volume);
        let mut app = Self {
            visible: (0..tracks.len()).collect(),
            tracks,
            yt_tracks: ytmusic::load_cache(),
            addons: addons::discover(),
            addon_tracks: Vec::new(),
            selected: 0,
            current: None,
            source: Source::Local,
            player,
            shuffle,
            repeat: RepeatMode::default(),
            mode: Mode::Normal,
            search: String::new(),
            message: None,
            music_dir,
            yt_client: None,
            yt_search: None,
            yt_searching: false,
            addon_search: None,
            addon_searching: false,
            download: None,
            download_since: None,
            pending: None,
            dl_status: None,
            picker: None,
            art_protocol: None,
            art_sixel: None,
            art_pending: None,
            kitty_clear_pending: false,
            meta_fill: None,
            meta_fill_started: false,
            download_track: None,
        };
        app.apply_filter();
        app
    }

    /// Query the terminal for graphics support (Kitty/Sixel/iTerm2) and
    /// cell size. Must run before any stdin event reads; failure simply
    /// leaves the half-block fallback in charge.
    pub fn init_art_picker(&mut self) {
        let Some(mut picker) = Picker::from_query_stdio().ok() else {
            return;
        };
        let forced = std::env::var("BITCHORD_ART_PROTOCOL")
            .ok()
            .and_then(|v| parse_art_protocol(&v));
        let proto = forced.unwrap_or_else(|| {
            // WezTerm: ratatui-image's Kitty protocol relies on unicode
            // placeholders (U+10EEEE) that WezTerm has no glyph for, and
            // its iTerm2 placement misbehaves in practice. WezTerm's
            // native, reliable image protocol is Sixel — use that.
            let is_wezterm = std::env::var_os("WEZTERM_EXECUTABLE").is_some_and(|v| !v.is_empty());
            if is_wezterm {
                ProtocolType::Sixel
            } else {
                picker.protocol_type()
            }
        });
        picker.set_protocol_type(proto);
        self.picker = Some(picker);
    }

    // -- sources ----------------------------------------------------------------

    fn active_list(&self) -> &Vec<Track> {
        match self.source {
            Source::Local => &self.tracks,
            Source::YouTube => &self.yt_tracks,
            Source::Addon(_) => &self.addon_tracks,
        }
    }

    /// Display name of the current source (addon names included).
    pub fn source_label(&self) -> String {
        match self.source {
            Source::Local => "Local".to_string(),
            Source::YouTube => "YouTube Music".to_string(),
            Source::Addon(i) => self
                .addons
                .get(i)
                .map(|a| a.name.clone())
                .unwrap_or_else(|| format!("addon{i}")),
        }
    }

    /// Switch by tab number (`1` = Local, `2` = YouTube, `3+` = addons).
    /// Out-of-range numbers are ignored.
    pub fn set_source_by_index(&mut self, n: usize) {
        if n == 1 {
            self.set_source(Source::Local);
        } else if n == 2 {
            self.set_source(Source::YouTube);
        } else if n >= 3 {
            let i = n - 3;
            if i < self.addons.len() {
                self.set_source(Source::Addon(i));
            }
        }
    }

    /// Switch the visible source, resetting selection and cancelling any
    /// in-flight download (its track belongs to the other list).
    pub fn set_source(&mut self, source: Source) {
        if self.source == source {
            return;
        }
        self.source = source;
        self.selected = 0;
        self.download = None;
        self.download_track = None;
        self.download_since = None;
        self.pending = None;
        self.dl_status = None;
        self.set_search(String::new());
        let empty_hint = match source {
            Source::YouTube if self.yt_tracks.is_empty() => {
                Some("YouTube Music — press / and Enter to search".to_string())
            }
            Source::Addon(_) if self.addon_tracks.is_empty() => Some(format!(
                "{} — press / and Enter to search",
                self.source_label()
            )),
            _ => None,
        };
        self.message = empty_hint;
    }

    /// Lazily create the YouTube client (touches the network). Returns false
    /// and sets a message when YouTube is unreachable; local playback is
    /// unaffected.
    fn ensure_yt_client(&mut self) -> bool {
        if self.yt_client.is_none() {
            match YtClient::new() {
                Ok(c) => self.yt_client = Some(c),
                Err(e) => {
                    self.message = Some(format!("YouTube unavailable: {e:#}"));
                    return false;
                }
            }
        }
        true
    }

    /// Fire a YouTube Music search in the background.
    pub fn yt_search_now(&mut self, query: String) {
        if query.trim().is_empty() {
            return;
        }
        if !self.ensure_yt_client() {
            return;
        }
        // Only one search at a time; the newest query wins.
        self.yt_search = Some((
            query.clone(),
            self.yt_client
                .as_ref()
                .expect("client")
                .search(query.clone()),
        ));
        self.yt_searching = true;
        self.message = Some(format!("searching YouTube Music for “{query}”…"));
    }

    /// Reload cached downloads into the YouTube list (offline-friendly).
    pub fn reload_cache(&mut self) {
        self.yt_tracks = ytmusic::load_cache();
        self.apply_filter();
        self.message = Some(format!("{} cached download(s)", self.yt_tracks.len()));
    }

    /// Fire an addon search in the background.
    pub fn addon_search_now(&mut self, index: usize, query: String) {
        if query.trim().is_empty() {
            return;
        }
        let Some(addon) = self.addons.get(index).cloned() else {
            return;
        };
        // Only one addon search at a time; the newest query wins.
        self.addon_search = Some((
            index,
            addons::search(addon.clone(), query.clone()),
            Instant::now(),
        ));
        self.addon_searching = true;
        self.message = Some(format!("searching {} for “{query}”…", addon.name));
    }

    /// Re-discover addon executables and health-check them (fast, no network).
    pub fn reload_addons(&mut self) {
        self.addons = addons::discover();
        if let Source::Addon(i) = self.source {
            if i >= self.addons.len() {
                self.set_source(Source::Local);
                self.message = Some("addon gone — back to Local".to_string());
                return;
            }
        }
        let mut parts = Vec::new();
        for addon in &self.addons {
            match addons::info(addon) {
                Some((_, version)) => parts.push(format!("{} {version}", addon.name)),
                None => parts.push(format!("{} (unhealthy)", addon.name)),
            }
        }
        self.message = Some(if parts.is_empty() {
            "no addons installed (see README)".to_string()
        } else {
            format!("addons: {}", parts.join(", "))
        });
    }

    /// Row the highlight marker should sit on, if the loaded track is in the
    /// currently visible list.
    pub fn highlight_index(&self) -> Option<usize> {
        let (src, idx) = self.current?;
        if src != self.source {
            return None;
        }
        self.visible.iter().position(|&i| i == idx)
    }

    // -- library / selection ------------------------------------------------

    /// Rows currently shown (after search filtering).
    pub fn visible_tracks(&self) -> Vec<&Track> {
        let list = self.active_list();
        self.visible.iter().filter_map(|&i| list.get(i)).collect()
    }

    pub fn visible_len(&self) -> usize {
        self.visible.len()
    }

    /// Track index (into the active list) behind visible row `row`.
    pub fn track_index_at(&self, row: usize) -> Option<usize> {
        self.visible.get(row).copied()
    }

    pub fn move_up(&mut self, n: usize) {
        if self.visible.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_sub(n);
    }

    pub fn move_down(&mut self, n: usize) {
        if self.visible.is_empty() {
            return;
        }
        self.selected = (self.selected + n).min(self.visible.len() - 1);
    }

    pub fn move_top(&mut self) {
        self.selected = 0;
    }

    pub fn move_bottom(&mut self) {
        if !self.visible.is_empty() {
            self.selected = self.visible.len() - 1;
        }
    }

    /// Keep the highlight on the current track (after filter changes).
    fn sync_selection_to_current(&mut self) {
        if let Some((src, cur)) = self.current {
            if src == self.source {
                if let Some(row) = self.visible.iter().position(|&i| i == cur) {
                    self.selected = row;
                    return;
                }
            }
        }
        if self.selected >= self.visible.len() {
            self.selected = self.visible.len().saturating_sub(1);
        }
    }

    // -- search ---------------------------------------------------------------

    pub fn set_search(&mut self, query: String) {
        self.search = query;
        self.apply_filter();
    }

    fn matches(track: &Track, q: &str) -> bool {
        track.title.to_lowercase().contains(q)
            || track.artist.to_lowercase().contains(q)
            || track.album.to_lowercase().contains(q)
            || track.detail.to_lowercase().contains(q)
            || track.file_name().to_lowercase().contains(q)
    }

    fn apply_filter(&mut self) {
        let q = self.search.to_lowercase();
        // Copy the (usually short) query-driven projection without holding a
        // borrow on the track vec while assigning `visible`.
        let keep: Vec<bool> = {
            let list = self.active_list();
            if q.is_empty() {
                vec![true; list.len()]
            } else {
                list.iter().map(|t| Self::matches(t, &q)).collect()
            }
        };
        self.visible = keep
            .into_iter()
            .enumerate()
            .filter(|(_, k)| *k)
            .map(|(i, _)| i)
            .collect();
        self.sync_selection_to_current();
        if self.selected >= self.visible.len() {
            self.selected = self.visible.len().saturating_sub(1);
        }
    }

    // -- playback ---------------------------------------------------------------

    /// Play the highlighted row.
    pub fn play_selected(&mut self) {
        if let Some(idx) = self.track_index_at(self.selected) {
            self.play_at(self.source, idx);
        }
    }

    /// Play one index of the given source list, fetching first when the
    /// remote audio is not cached yet.
    pub fn play_at(&mut self, source: Source, idx: usize) {
        let list = match source {
            Source::Local => &self.tracks,
            Source::YouTube => &self.yt_tracks,
            Source::Addon(_) => &self.addon_tracks,
        };
        let Some(track) = list.get(idx).cloned() else {
            return;
        };
        match &track.source {
            TrackSource::YouTube { video_id } => {
                // Stream instantly through mpv; fill the cache behind it
                // for offline replay. Without mpv, fall back to
                // download-then-play (or straight playback when cached).
                let url = format!("https://www.youtube.com/watch?v={video_id}");
                if self.player.play_stream(&track, &url) {
                    self.current = Some((source, idx));
                    self.message = None;
                    self.dl_status = None;
                    self.pending = None;
                    if !ytmusic::is_cached(video_id) && self.ensure_yt_client() {
                        self.download_track = Some(track.clone());
                        let rx = self
                            .yt_client
                            .as_ref()
                            .expect("client")
                            .download(video_id.clone());
                        self.download = Some(rx);
                        self.download_since = Some(Instant::now());
                        self.dl_status = Some("caching in background…".to_string());
                    }
                    return;
                }
                // No mpv: download-then-play (or straight playback if cached).
                if ytmusic::is_cached(video_id) {
                    self.start_playback(source, idx, &track);
                } else {
                    if !self.ensure_yt_client() {
                        return;
                    }
                    let rx = self
                        .yt_client
                        .as_ref()
                        .expect("client")
                        .download(video_id.clone());
                    self.begin_fetch(source, track, rx);
                }
                // Both paths above clear the footer; restore the notice
                // unless client setup already reported its own error.
                if self.message.is_none() {
                    self.message = Some("mpv not found — downloading instead…".to_string());
                }
            }
            TrackSource::Addon { addon, id } if !addons::is_cached(addon, id) => {
                let Some(handle) = self.addons.iter().find(|a| &a.name == addon).cloned() else {
                    self.message = Some(format!("addon `{addon}` is no longer installed"));
                    return;
                };
                let rx = addons::fetch(handle, id.clone());
                self.begin_fetch(source, track, rx);
            }
            _ => self.start_playback(source, idx, &track),
        }
    }

    fn begin_fetch(&mut self, source: Source, track: Track, rx: mpsc::Receiver<DownloadProgress>) {
        self.download = Some(rx);
        self.download_since = Some(Instant::now());
        self.pending = Some((source, track));
        self.dl_status = Some("buffering…".to_string());
        self.message = None;
    }

    fn start_playback(&mut self, source: Source, idx: usize, track: &Track) {
        self.current = Some((source, idx));
        self.message = None;
        self.dl_status = None;
        self.pending = None;
        self.player.play(track);
    }

    /// Advance to the next track per shuffle/repeat rules.
    pub fn next(&mut self) {
        let len = self.active_list().len();
        if len == 0 {
            return;
        }
        let cur_in_source = self
            .current
            .filter(|(s, _)| *s == self.source)
            .map(|(_, i)| i);
        if self.shuffle && len > 1 {
            let mut rng = thread_rng();
            let mut idx = cur_in_source.unwrap_or(0);
            while Some(idx) == cur_in_source {
                idx = *(0..len).collect::<Vec<_>>().choose(&mut rng).unwrap();
            }
            self.play_at(self.source, idx);
            return;
        }
        let next = match cur_in_source {
            Some(i) if i + 1 < len => Some(i + 1),
            Some(_) => None, // at the end
            None => Some(0),
        };
        match next {
            Some(i) => self.play_at(self.source, i),
            None => {
                if self.repeat == RepeatMode::All {
                    self.play_at(self.source, 0);
                } else {
                    self.player.stop();
                    self.current = None;
                }
            }
        }
    }

    /// Go back to the previous track (or restart when deep into one).
    pub fn prev(&mut self) {
        if self.position_secs() > 3.0 {
            // Standard player behaviour: restart the track first.
            self.player.seek_to(0.0);
            return;
        }
        let cur_in_source = self
            .current
            .filter(|(s, _)| *s == self.source)
            .map(|(_, i)| i);
        match cur_in_source {
            Some(i) if i > 0 => self.play_at(self.source, i - 1),
            Some(_) => self.player.seek_to(0.0),
            None => {}
        }
    }

    /// Handle one backend event.
    pub fn on_player_event(&mut self, event: PlayerEvent) {
        match event {
            PlayerEvent::Ended => match self.repeat {
                RepeatMode::One => {
                    if let Some((src, i)) = self.current {
                        self.play_at(src, i);
                    }
                }
                _ => self.next(),
            },
            PlayerEvent::Error(msg) => {
                // The footer truncates; keep the full text on disk so a
                // pasted error can actually be diagnosed.
                log_error(&msg);
                self.message = Some(msg);
            }
        }
    }

    /// Pump backend + source events; call once per UI tick.
    pub fn pump_events(&mut self) {
        for event in self.player.poll_events() {
            self.on_player_event(event);
        }
        if self.source == Source::YouTube {
            self.maybe_fill_metadata();
        }
        self.pump_meta_fill();
        self.pump_yt_search();
        self.pump_addon_search();
        self.pump_download();
    }

    /// Backfill title/artist for cached YouTube tracks that only have a
    /// video id to show. Runs once per session, in the background.
    fn maybe_fill_metadata(&mut self) {
        if self.meta_fill_started || self.meta_fill.is_some() {
            return;
        }
        let ids = ytmusic::stale_ids(&self.yt_tracks);
        self.meta_fill_started = true;
        if ids.is_empty() {
            return;
        }
        // Tests stay hermetic: no network threads from unit tests.
        if cfg!(test) {
            return;
        }
        if !self.ensure_yt_client() {
            return;
        }
        let rx = self.yt_client.as_ref().expect("client").fill_metadata(ids);
        self.meta_fill = Some(rx);
    }

    fn pump_meta_fill(&mut self) {
        let Some(rx) = self.meta_fill.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(results) => {
                for (id, meta) in results {
                    for t in &mut self.yt_tracks {
                        let mine = matches!(&t.source, TrackSource::YouTube { video_id } if *video_id == id);
                        if mine {
                            if !meta.title.is_empty() {
                                t.title = meta.title.clone();
                            }
                            if !meta.artist.is_empty() {
                                t.artist = meta.artist.clone();
                            }
                            if t.duration_secs.is_none() {
                                t.duration_secs = meta.duration_secs;
                            }
                            if !meta.art_url.is_empty() {
                                t.art_url = meta.art_url.clone();
                            }
                        }
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.meta_fill = Some(rx);
            }
            Err(mpsc::TryRecvError::Disconnected) => {}
        }
    }

    fn pump_addon_search(&mut self) {
        let Some((index, rx, since)) = self.addon_search.take() else {
            return;
        };
        if since.elapsed() > addons::search_timeout() {
            self.addon_searching = false;
            self.message = Some("addon search timed out".to_string());
            return;
        }
        match rx.try_recv() {
            Ok(AddonSearchOutcome::Ok { songs }) => {
                self.addon_searching = false;
                let addon = self
                    .addons
                    .get(index)
                    .map(|a| a.name.clone())
                    .unwrap_or_default();
                let n = songs.len();
                self.addon_tracks = songs.iter().map(|s| s.to_track(&addon)).collect();
                if matches!(self.source, Source::Addon(i) if i == index) {
                    self.selected = 0;
                    self.apply_filter();
                }
                self.message = Some(format!("{n} result(s) from {addon}"));
            }
            Ok(AddonSearchOutcome::Err { message }) => {
                self.addon_searching = false;
                self.message = Some(message);
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.addon_search = Some((index, rx, since));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.addon_searching = false;
                self.message = Some("addon search failed: worker gone".to_string());
            }
        }
    }

    fn pump_yt_search(&mut self) {
        let Some((query, rx)) = self.yt_search.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(SearchOutcome::Ok { songs }) => {
                self.yt_searching = false;
                self.yt_tracks = songs.iter().map(|s| s.to_track()).collect();
                let n = self.yt_tracks.len();
                if self.source == Source::YouTube {
                    self.selected = 0;
                    self.apply_filter();
                }
                self.message = Some(format!("{n} result(s) for “{query}”"));
            }
            Ok(SearchOutcome::Err { message }) => {
                self.yt_searching = false;
                self.message = Some(message);
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.yt_search = Some((query, rx));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.yt_searching = false;
                self.message = Some("search failed: worker gone".to_string());
            }
        }
    }

    fn pump_download(&mut self) {
        let Some(rx) = self.download.take() else {
            return;
        };
        if self
            .download_since
            .is_some_and(|t| t.elapsed() > addons::fetch_timeout())
        {
            self.download_since = None;
            self.pending = None;
            self.dl_status = None;
            self.message = Some("download timed out".to_string());
            return;
        }
        let mut done_path: Option<std::path::PathBuf> = None;
        let mut failed: Option<String> = None;
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(DownloadProgress::Started { total_bytes }) => {
                    self.dl_status = Some(match total_bytes {
                        Some(t) => format!("buffering… ({:.1} MB)", t as f64 / 1e6),
                        None => "buffering…".to_string(),
                    });
                }
                Ok(DownloadProgress::Progress {
                    downloaded_bytes,
                    total_bytes,
                }) => {
                    // Buffering a pending track vs filling the cache behind
                    // an mpv stream: say which.
                    let verb = if self.pending.is_some() {
                        "buffering"
                    } else {
                        "caching"
                    };
                    self.dl_status = Some(match total_bytes {
                        Some(total) if total > 0 => {
                            let pct =
                                (ytmusic::progress_ratio(downloaded_bytes, total) * 100.0) as u64;
                            format!("{verb}… {pct}%")
                        }
                        _ => format!("{verb}… {:.1} MB", downloaded_bytes as f64 / 1e6),
                    });
                }
                Ok(DownloadProgress::Done { path }) => {
                    done_path = Some(path);
                }
                Ok(DownloadProgress::Failed { message }) => {
                    failed = Some(message);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if failed.is_none() && done_path.is_none() && disconnected {
            failed = Some("download failed: worker gone".to_string());
        }
        if let Some(message) = failed {
            self.download = None;
            self.download_track = None;
            self.download_since = None;
            self.dl_status = None;
            // The footer clips long backend errors; keep the full text on
            // disk so a pasted error can actually be diagnosed.
            log_error(&message);
            // A foreground fetch (pending) failing is fatal to the intent:
            // report it loud. A background cache fill failing while mpv
            // streams is just a note — playback continues.
            if self.pending.take().is_some() {
                self.message = Some(message);
            } else {
                self.message = Some(format!(
                    "background cache failed (streaming continues): {message}"
                ));
            }
        } else if let Some(path) = done_path {
            self.download = None;
            self.download_since = None;
            self.dl_status = None;
            // Persist display metadata beside the audio so the cached
            // list shows titles instead of raw video ids after restart.
            if let Some(t) = self.download_track.take() {
                if let TrackSource::YouTube { video_id } = &t.source {
                    ytmusic::write_meta(video_id, &t);
                }
            }
            if let Some((src, track)) = self.pending.take() {
                if let TrackSource::YouTube { video_id } = &track.source {
                    ytmusic::write_meta(video_id, &track);
                }
                if track.path == path {
                    // The list may have shifted; relocate by path.
                    let idx = match src {
                        Source::Local => self.tracks.iter().position(|t| t.path == path),
                        Source::YouTube => self.yt_tracks.iter().position(|t| t.path == path),
                        Source::Addon(_) => self.addon_tracks.iter().position(|t| t.path == path),
                    };
                    match idx {
                        Some(i) => self.start_playback(src, i, &track),
                        None => {
                            self.current = None;
                            self.player.play(&track);
                        }
                    }
                }
            }
        } else {
            // Still in flight.
            self.download = Some(rx);
        }
    }

    pub fn current_track(&self) -> Option<&Track> {
        let (src, idx) = self.current?;
        match src {
            Source::Local => self.tracks.get(idx),
            Source::YouTube => self.yt_tracks.get(idx),
            Source::Addon(_) => self.addon_tracks.get(idx),
        }
    }

    pub fn position_secs(&self) -> f64 {
        self.player.position_secs()
    }

    pub fn duration_secs(&self) -> Option<f64> {
        self.current_track().and_then(|t| t.duration_secs)
    }

    /// 0.0–1.0 progress ratio, when duration is known.
    pub fn progress(&self) -> Option<f64> {
        match self.duration_secs() {
            Some(d) if d > 0.0 => Some((self.position_secs() / d).clamp(0.0, 1.0)),
            _ => None,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.current.is_some() && !self.player.paused()
    }

    /// True while waiting for a YouTube download before playback.
    pub fn is_buffering(&self) -> bool {
        self.pending.is_some()
    }

    /// Rescan the local music directory, keeping the current track when possible.
    pub fn rescan(&mut self, music_dir: &std::path::Path) {
        let keep_path = self.current_track().map(|t| t.path.clone());
        self.tracks = crate::library::scan_library(music_dir);
        if self.source == Source::Local {
            self.current = keep_path.and_then(|p| {
                self.tracks
                    .iter()
                    .position(|t| t.path == p)
                    .map(|i| (Source::Local, i))
            });
            self.apply_filter();
            if self.current.is_none() {
                self.player.stop();
            }
        }
        let n = self.tracks.len();
        self.message = Some(format!("library rescanned: {n} tracks"));
    }
}

/// Append a backend error to the persistent log
/// (`~/.cache/bitchord/errors.log`, or `$BITCHORD_CACHE/bitchord/errors.log`
/// when that override is set). Rotates past 200 KB so it cannot grow
/// without bound.
pub fn log_error(message: &str) {
    let base = std::env::var_os("BITCHORD_CACHE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".cache")
        });
    log_error_to(&base, message);
}

fn log_error_to(base: &std::path::Path, message: &str) {
    let dir = base.join("bitchord");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("errors.log");
    if path.metadata().map(|m| m.len()).unwrap_or(0) > 200_000 {
        let _ = std::fs::remove_file(&path);
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("{ts} {message}\n");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::TrackSource;
    use std::path::PathBuf;

    fn test_track(name: &str, duration: Option<f64>) -> Track {
        Track {
            path: PathBuf::from(format!("/music/{name}")),
            title: name.to_string(),
            artist: "artist".to_string(),
            album: String::new(),
            duration_secs: duration,
            source: TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        }
    }

    fn test_app() -> App {
        let tracks = vec![
            test_track("alpha", Some(120.0)),
            test_track("beta", Some(200.0)),
            test_track("gamma", None),
        ];
        App::new(tracks, "/music".to_string(), false, 0.8)
    }

    #[test]
    fn filter_matches_title_artist_album_filename() {
        let mut app = test_app();
        app.set_search("BETA".to_string());
        assert_eq!(app.visible_len(), 1);
        assert_eq!(app.visible_tracks()[0].title, "beta");
        app.set_search("artist".to_string());
        assert_eq!(app.visible_len(), 3);
        app.set_search(String::new());
        assert_eq!(app.visible_len(), 3);
    }

    #[test]
    fn next_stops_at_end_without_repeat() {
        let mut app = test_app();
        app.play_at(Source::Local, 2);
        app.next();
        assert!(!app.is_playing());
        assert_eq!(app.highlight_index(), None);
    }

    #[test]
    fn next_wraps_with_repeat_all() {
        let mut app = test_app();
        app.repeat = RepeatMode::All;
        app.play_at(Source::Local, 2);
        app.next();
        assert_eq!(app.highlight_index(), Some(0));
    }

    #[test]
    fn repeat_one_replays_on_ended() {
        let mut app = test_app();
        app.repeat = RepeatMode::One;
        app.play_at(Source::Local, 1);
        app.on_player_event(PlayerEvent::Ended);
        assert_eq!(app.highlight_index(), Some(1));
    }

    #[test]
    fn repeat_mode_cycles() {
        assert_eq!(RepeatMode::Off.cycle(), RepeatMode::All);
        assert_eq!(RepeatMode::All.cycle(), RepeatMode::One);
        assert_eq!(RepeatMode::One.cycle(), RepeatMode::Off);
    }

    #[test]
    fn selection_clamps_on_movement() {
        let mut app = test_app();
        app.move_down(99);
        assert_eq!(app.selected, 2);
        app.move_up(99);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn art_protocol_override_parses() {
        use ratatui_image::picker::ProtocolType;
        assert_eq!(parse_art_protocol("kitty"), Some(ProtocolType::Kitty));
        assert_eq!(parse_art_protocol(" SIXEL "), Some(ProtocolType::Sixel));
        assert_eq!(parse_art_protocol("iterm2"), Some(ProtocolType::Iterm2));
        assert_eq!(
            parse_art_protocol("Halfblocks"),
            Some(ProtocolType::Halfblocks)
        );
        assert_eq!(parse_art_protocol("bogus"), None);
        assert_eq!(parse_art_protocol(""), None);
    }

    #[test]
    fn source_switch_resets_selection_and_filter() {
        let mut app = test_app();
        app.set_search("alpha".to_string());
        assert_eq!(app.visible_len(), 1);
        app.set_source(Source::YouTube);
        assert_eq!(app.source, Source::YouTube);
        assert_eq!(app.selected, 0);
        // Back to local restores the full list.
        app.set_source(Source::Local);
        assert_eq!(app.visible_len(), 3);
    }

    #[test]
    fn addon_search_outcome_fills_addon_tracks_offline() {
        use crate::addons::AddonSong;
        use std::time::Instant;

        let mut app = test_app();
        app.addons = vec![crate::addons::Addon {
            name: "demo".to_string(),
            cmd: PathBuf::from("/bin/true"),
        }];
        let (tx, rx) = mpsc::channel();
        app.addon_search = Some((0, rx, Instant::now()));
        app.addon_searching = true;
        tx.send(crate::addons::AddonSearchOutcome::Ok {
            songs: vec![AddonSong {
                id: "x1".to_string(),
                title: "Addon Hit".to_string(),
                artist: "Someone".to_string(),
                album: String::new(),
                duration: "1:00".to_string(),
                detail: "demo".to_string(),
                art_url: String::new(),
            }],
        })
        .unwrap();
        app.set_source(Source::Addon(0));
        app.pump_events();
        assert!(!app.addon_searching);
        assert_eq!(app.addon_tracks.len(), 1);
        assert_eq!(app.addon_tracks[0].title, "Addon Hit");
        assert!(matches!(
            app.addon_tracks[0].source,
            TrackSource::Addon { .. }
        ));
    }

    #[test]
    fn addon_fetch_done_starts_playback() {
        use crate::addons::AddonSong;

        // Sandbox the addon cache so the real ~/.cache is untouched.
        let sandbox = std::env::temp_dir().join("bitchord-test-app-addon");
        std::env::set_var("BITCHORD_CACHE", &sandbox);
        let mut app = test_app();
        app.addons = vec![crate::addons::Addon {
            name: "demo".to_string(),
            cmd: PathBuf::from("/bin/true"),
        }];
        let track = AddonSong {
            id: "x1".to_string(),
            title: "Cached Hit".to_string(),
            artist: "Someone".to_string(),
            album: String::new(),
            duration: "1:00".to_string(),
            detail: String::new(),
            art_url: String::new(),
        }
        .to_track("demo");
        // Pretend the file is cached: play_at goes straight to playback.
        std::fs::create_dir_all(track.path.parent().unwrap()).unwrap();
        std::fs::write(&track.path, b"fake-audio-bytes").unwrap();
        app.addon_tracks = vec![track];
        app.set_source(Source::Addon(0));
        app.play_selected();
        assert!(app.pending.is_none());
        assert!(app.is_playing() || app.current_track().is_some());
        std::env::remove_var("BITCHORD_CACHE");
        std::fs::remove_dir_all(&sandbox).ok();
    }

    #[test]
    fn failed_foreground_fetch_reports_loud() {
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        app.download = Some(rx);
        app.download_since = Some(Instant::now());
        app.pending = Some((Source::YouTube, test_track("x", None)));
        tx.send(DownloadProgress::Failed {
            message: "boom".to_string(),
        })
        .unwrap();
        app.pump_download();
        let msg = app.message.clone().unwrap();
        assert!(msg.contains("boom"));
        assert!(!msg.contains("streaming continues"));
    }

    #[test]
    fn error_events_land_in_footer_and_log() {
        // Footer path (no env involved).
        let mut app = test_app();
        app.on_player_event(PlayerEvent::Error("boom-log-me".to_string()));
        assert!(app.message.as_deref() == Some("boom-log-me"));

        // Log path, hermetic via explicit base dir (no env races).
        let sandbox = std::env::temp_dir().join("bitchord-test-errlog");
        log_error_to(&sandbox, "boom-log-disk");
        log_error_to(&sandbox, "boom-log-disk-2");
        let log = std::fs::read_to_string(sandbox.join("bitchord").join("errors.log")).unwrap();
        assert!(log.contains("boom-log-disk"), "{log}");
        assert!(log.contains("boom-log-disk-2"), "{log}");
        std::fs::remove_dir_all(&sandbox).ok();
    }

    #[test]
    fn failed_background_fill_reports_soft() {
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        app.download = Some(rx);
        app.download_since = Some(Instant::now());
        app.pending = None; // background cache fill, mpv streaming
        tx.send(DownloadProgress::Failed {
            message: "boom".to_string(),
        })
        .unwrap();
        app.pump_download();
        let msg = app.message.clone().unwrap();
        assert!(msg.contains("streaming continues"));
        assert!(msg.contains("boom"));
    }

    #[test]
    fn search_outcome_fills_youtube_tracks_offline() {
        // No network: inject the outcome channel directly.
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        app.yt_search = Some(("test".to_string(), rx));
        app.yt_searching = true;
        let songs = vec![crate::ytmusic::YtSong {
            video_id: "abc123".to_string(),
            title: "Hey Jude".to_string(),
            artist: "The Beatles".to_string(),
            album: "1".to_string(),
            duration: "7:11".to_string(),
            plays: "1B plays".to_string(),
            art_url: String::new(),
        }];
        tx.send(SearchOutcome::Ok { songs }).unwrap();
        app.set_source(Source::YouTube);
        app.pump_events();
        assert!(!app.yt_searching);
        assert_eq!(app.yt_tracks.len(), 1);
        assert_eq!(app.yt_tracks[0].title, "Hey Jude");
        assert_eq!(app.yt_tracks[0].duration_secs, Some(431.0));
        assert_eq!(
            app.yt_tracks[0].source,
            TrackSource::YouTube {
                video_id: "abc123".to_string()
            }
        );
    }
}
