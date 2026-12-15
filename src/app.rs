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
use crate::library::{format_duration, format_secs, Track, TrackSource};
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

/// Library ordering applied to the visible rows. Display only: the
/// playback queue still follows the underlying source list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortMode {
    #[default]
    Source,
    Title,
    Artist,
    Album,
    Duration,
}

impl SortMode {
    pub fn cycle(self) -> Self {
        match self {
            SortMode::Source => SortMode::Title,
            SortMode::Title => SortMode::Artist,
            SortMode::Artist => SortMode::Album,
            SortMode::Album => SortMode::Duration,
            SortMode::Duration => SortMode::Source,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Source => "source",
            SortMode::Title => "title",
            SortMode::Artist => "artist",
            SortMode::Album => "album",
            SortMode::Duration => "time",
        }
    }
}

/// Library grouping applied to the visible rows (display only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupMode {
    #[default]
    Flat,
    Artist,
    Album,
}

impl GroupMode {
    pub fn cycle(self) -> Self {
        match self {
            GroupMode::Flat => GroupMode::Artist,
            GroupMode::Artist => GroupMode::Album,
            GroupMode::Album => GroupMode::Flat,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GroupMode::Flat => "flat",
            GroupMode::Artist => "artist",
            GroupMode::Album => "album",
        }
    }
}

/// Library presentation: plain track list, or a catalog of albums /
/// artists to browse (drill-down filters the track list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibView {
    #[default]
    Tracks,
    Albums,
    Artists,
}

impl LibView {
    pub fn cycle(self) -> Self {
        match self {
            LibView::Tracks => LibView::Albums,
            LibView::Albums => LibView::Artists,
            LibView::Artists => LibView::Tracks,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LibView::Tracks => "tracks",
            LibView::Albums => "albums",
            LibView::Artists => "artists",
        }
    }
}

/// One level of catalog drill-down. Keys are lowercased
/// [`artist_key`]/[`album_key`] values; display names ride along for
/// headings/messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drill {
    /// Tracks of one album. `from_artists`: back returns to that
    /// artist's album list instead of the top-level albums.
    Album {
        artist: String,
        album: String,
        from_artists: bool,
    },
    /// Albums of one artist.
    ArtistAlbums { key: String, artist: String },
}

/// Which catalog listing is on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogKind {
    Albums,
    Artists,
}

/// One row in a catalog listing (an album or an artist).
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    /// Album name, or artist name.
    pub title: String,
    /// Artist (albums) or "{n} album(s)" (artists).
    pub subtitle: String,
    /// Drill key: "{artist_lower}\u{1f}{album_lower}" for albums,
    /// artist_lower for artists.
    pub key: String,
    /// Indices into the active source list.
    pub track_indices: Vec<usize>,
    pub total_secs: f64,
    pub unknown_dur: bool,
    pub contains_current: bool,
    pub fav_count: usize,
}

/// Artist display key ("Unknown artist" when untagged).
pub fn artist_key(track: &Track) -> String {
    if track.artist.trim().is_empty() {
        "Unknown artist".to_string()
    } else {
        track.artist.clone()
    }
}

/// Album display key ("Unknown album" when untagged).
pub fn album_key(track: &Track) -> String {
    if track.album.trim().is_empty() {
        "Unknown album".to_string()
    } else {
        track.album.clone()
    }
}

/// Stable identity of a track across sources (for favorites).
pub fn track_key(track: &Track) -> String {
    match &track.source {
        TrackSource::Local => format!("local:{}", track.path.display()),
        TrackSource::YouTube { video_id } => format!("yt:{video_id}"),
        TrackSource::Addon { addon, id } => format!("addon:{addon}:{id}"),
    }
}

/// Favorites file: `$BITCHORD_FAVORITES`, else
/// `~/.config/bitchord/favorites.txt` (one [`track_key`] per line).
pub fn favorites_path() -> PathBuf {
    if let Some(p) = std::env::var_os("BITCHORD_FAVORITES") {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".config").join("bitchord").join("favorites.txt")
}

fn load_favorites() -> std::collections::HashSet<String> {
    match std::fs::read_to_string(favorites_path()) {
        Ok(text) => text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
        Err(_) => std::collections::HashSet::new(),
    }
}

fn save_favorites(favorites: &std::collections::HashSet<String>) {
    let path = favorites_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut lines: Vec<&String> = favorites.iter().collect();
    lines.sort();
    let text = lines
        .into_iter()
        .map(|l| l.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let _ = std::fs::write(&path, text);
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
    AudioInfo,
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
    /// Display ordering of the visible rows (`o` / `O`).
    pub sort_mode: SortMode,
    /// Reverse the sort order (unknown durations stay last).
    pub sort_desc: bool,
    /// Display grouping of the visible rows (`v`).
    pub group_mode: GroupMode,
    /// Library presentation (`c` cycles): tracks / albums / artists.
    pub view: LibView,
    /// Catalog drill-down level, when inside an album/artist.
    pub drill: Option<Drill>,
    /// Highlighted catalog entry (albums/artists listings).
    pub catalog_selected: usize,
    /// Favorited track keys (`l` toggles, `L` filters to them only).
    pub favorites: std::collections::HashSet<String>,
    /// Show only favorited tracks.
    pub fav_only: bool,
    /// Library list geometry from the last draw, for mouse input:
    /// (x, y, width, height) of the list body.
    pub lib_area: Option<(u16, u16, u16, u16)>,
    /// One entry per rendered list row: the visible-row index for track
    /// rows (an expanded selected row repeats its index), `None` for
    /// group headers. Rebuilt every draw; used by mouse clicks.
    pub lib_rows: Vec<Option<usize>>,
    /// First rendered row shown (ListState offset after the last draw).
    pub lib_offset: usize,
    /// Last mouse click (when, column, row) for double-click detection.
    last_click: Option<(Instant, u16, u16)>,
    /// Player-bar progress track from the last draw: (row y, first
    /// filled column x, cell count). Clicks/drags on it seek.
    pub bar_track: Option<(u16, u16, u16)>,
    /// True between a press on the progress bar and its release
    /// (drag-scrubbing).
    pub scrubbing: bool,
    /// Loaded track: (source list, index into it). The index is only
    /// a *located hint* — after a search replaces a list it points at
    /// a different song — so identity lives in `current_key` /
    /// `current_snapshot` and the index is re-located by key whenever
    /// a list is replaced (`relocate_current`).
    current: Option<(Source, usize)>,
    /// Stable [`track_key`] of the loaded track.
    current_key: Option<String>,
    /// Clone of the loaded track, for display when it is no longer
    /// in the (replaced) source list.
    current_snapshot: Option<Track>,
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
    /// Live protocols for visible list thumbnails (Kitty/iTerm2 path),
    /// keyed like [`ArtKey`]. Pruned to the viewport every frame; Kitty
    /// placements vanish once their placeholder cells are overwritten.
    pub thumb_protocols: std::collections::HashMap<ArtKey, StatefulProtocol>,
    /// Hand-encoded Sixel thumbnails, same keys (Sixel picker).
    pub thumb_sixels: std::collections::HashMap<ArtKey, Option<crate::art::SixelImage>>,
    /// Desired art key seen at a new size, with when it first appeared:
    /// rebuilds wait for the size to settle (150 ms) during resizes.
    pub art_pending: Option<(ArtKey, std::time::Instant)>,
    /// Stream-URL resolver channel (created lazily; resolves in the
    /// background so playback starts instantly from the cache).
    resolver_tx: Option<mpsc::Sender<String>>,
    /// Selection being debounced for preload, with when it first showed.
    preload_candidate: Option<(String, std::time::Instant)>,
    /// Ids already sent to the resolver this session.
    preload_requested: std::collections::HashSet<String>,
    /// Current-track id whose successor was already preloaded.
    next_preload_for: Option<String>,
    /// Set during draw when a stale Kitty image must be deleted; the
    /// terminal loop flushes the delete sequence after the frame.
    pub kitty_clear_pending: bool,
    /// MPRIS bus handle (KDE Connect, media keys). `None` when no
    /// session bus is available; everything else runs unchanged.
    pub mpris: Option<crate::mpris::MprisHandle>,
    /// In-flight metadata backfill for cached tracks lacking sidecars.
    meta_fill: Option<mpsc::Receiver<Vec<(String, ytmusic::YtMeta)>>>,
    meta_fill_started: bool,
    /// In-flight HTTP addon stream resolution (receiver, started-at).
    resolving: Option<(
        mpsc::Receiver<Result<addons::ResolvedStream, String>>,
        Instant,
    )>,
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

fn fmt_rate(hz: u64) -> String {
    if hz == 0 {
        "—".to_string()
    } else if hz % 1000 == 0 {
        format!("{}kHz", hz / 1000)
    } else if hz % 100 == 0 {
        format!("{:.1}kHz", hz as f64 / 1000.0)
    } else {
        format!("{hz}Hz")
    }
}
fn fmt_bitrate(bps: u64) -> String {
    if bps == 0 {
        "—".to_string()
    } else if bps >= 1_000_000 {
        format!("{:.2} Mbps", bps as f64 / 1_000_000.0)
    } else {
        format!("{} kbps", (bps + 500) / 1000)
    }
}
fn depth_from_format(fmt: &str) -> u64 {
    match fmt {
        "u8" | "s8" => 8,
        "u16" | "s16" => 16,
        "u24" | "s24" => 24,
        "u32" | "s32" | "float" => 32,
        "double" => 64,
        _ => 0,
    }
}
fn fmt_depth(bits: u64, fmt: &str) -> String {
    match (bits, fmt.is_empty()) {
        (0, _) => "—".to_string(),
        (b, true) => format!("{b}-bit"),
        (b, false) => format!("{b}-bit ({fmt})"),
    }
}
fn pcm_rate(rate: u64, ch: u64, bits: u64) -> String {
    if rate == 0 || ch == 0 || bits == 0 {
        return "—".to_string();
    }
    let bps = rate * ch * bits;
    if bps >= 1_000_000 {
        format!("{:.2} Mbps", bps as f64 / 1_000_000.0)
    } else {
        format!("{} KB/s", bps / 8 / 1000)
    }
}
fn fmt_ch(ch: u64) -> String {
    if ch == 0 {
        "—".to_string()
    } else {
        format!("{ch}ch")
    }
}

/// Quality tier shown as a badge under the album art.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityTier {
    HiResLossless,
    Lossless,
    Lossy,
}

/// Classify a source format for the quality badge. `codec` may be a
/// container extension ("flac", "mp3") or an mpv codec name ("FLAC (Free
/// Lossless Audio Codec)" — first word wins).
fn classify_quality(
    codec: &str,
    bits: u64,
    rate: u64,
    bitrate_bps: u64,
) -> Option<(QualityTier, String)> {
    let first = codec
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if first.is_empty() {
        return None;
    }
    let is_lossless_codec = matches!(
        first.as_str(),
        "flac" | "alac" | "wav" | "wave" | "ape" | "wv"
    ) || first.starts_with("pcm")
        || first.starts_with("dsd");
    if is_lossless_codec && (bits >= 16 || bits == 0) {
        if bits >= 24 && rate >= 48_000 {
            return Some((
                QualityTier::HiResLossless,
                format!("HI-RES LOSSLESS · {bits}-bit / {}", fmt_rate(rate)),
            ));
        }
        let label = if bits > 0 && rate > 0 {
            format!("LOSSLESS · {bits}-bit / {}", fmt_rate(rate))
        } else {
            "LOSSLESS".to_string()
        };
        return Some((QualityTier::Lossless, label));
    }
    let codec_label = first.to_ascii_uppercase();
    let label = if bitrate_bps > 0 {
        format!("{codec_label} · {}", fmt_bitrate(bitrate_bps))
    } else {
        codec_label
    };
    Some((QualityTier::Lossy, label))
}

/// Container bitrate derived from file size and duration (Symphonia
/// does not expose a bitrate field).
fn local_bitrate(track: &Track) -> u64 {
    match (track.duration_secs, std::fs::metadata(&track.path)) {
        (Some(d), Ok(m)) if d > 0.0 && m.len() > 0 => (m.len() as f64 * 8.0 / d).round() as u64,
        _ => 0,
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
            sort_mode: SortMode::default(),
            sort_desc: false,
            group_mode: GroupMode::default(),
            view: LibView::default(),
            drill: None,
            catalog_selected: 0,
            favorites: load_favorites(),
            fav_only: false,
            lib_area: None,
            lib_rows: Vec::new(),
            lib_offset: 0,
            last_click: None,
            bar_track: None,
            scrubbing: false,
            current: None,
            current_key: None,
            current_snapshot: None,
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
            thumb_protocols: std::collections::HashMap::new(),
            thumb_sixels: std::collections::HashMap::new(),
            art_pending: None,
            resolver_tx: None,
            preload_candidate: None,
            preload_requested: std::collections::HashSet::new(),
            next_preload_for: None,
            resolving: None,
            kitty_clear_pending: false,
            mpris: None,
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
        self.resolving = None;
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
        self.relocate_current();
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

    /// The list behind a source (for identity-based lookups).
    fn source_list(&self, source: Source) -> &Vec<Track> {
        match source {
            Source::Local => &self.tracks,
            Source::YouTube => &self.yt_tracks,
            Source::Addon(_) => &self.addon_tracks,
        }
    }

    /// Source a track belongs to (addon resolved by name).
    fn source_of_track(&self, track: &Track) -> Source {
        match &track.source {
            TrackSource::Local => Source::Local,
            TrackSource::YouTube { .. } => Source::YouTube,
            TrackSource::Addon { addon, .. } => self
                .addons
                .iter()
                .position(|a| &a.name == addon)
                .map(Source::Addon)
                .unwrap_or(Source::Local),
        }
    }

    /// Record `track` as the loaded track: location hint + identity.
    fn set_current(&mut self, source: Source, idx: Option<usize>, track: &Track) {
        self.current = idx.map(|i| (source, i));
        self.current_key = Some(track_key(track));
        self.current_snapshot = Some(track.clone());
    }

    fn clear_current(&mut self) {
        self.current = None;
        self.current_key = None;
        self.current_snapshot = None;
    }

    /// True when `track` is the loaded track, by stable identity —
    /// never by list position (positions shift under replacements).
    fn current_is(&self, track: &Track) -> bool {
        matches!(&self.current_key, Some(k) if *k == track_key(track))
    }

    /// Re-locate the loaded track in its (just replaced) source list
    /// by identity. When it is gone, `current` clears but the
    /// snapshot keeps the player bar honest about what is playing.
    fn relocate_current(&mut self) {
        let Some(key) = self.current_key.clone() else {
            return;
        };
        let Some(snapshot) = self.current_snapshot.clone() else {
            return;
        };
        let src = self.source_of_track(&snapshot);
        self.current = self
            .source_list(src)
            .iter()
            .position(|t| track_key(t) == key)
            .map(|i| (src, i));
    }

    /// Row the highlight marker should sit on, if the loaded track is in the
    /// currently visible list.
    pub fn highlight_index(&self) -> Option<usize> {
        let (src, idx) = self.current?;
        if src != self.source {
            return None;
        }
        let list = self.source_list(src);
        self.visible
            .iter()
            .position(|&i| i == idx && list.get(i).is_some_and(|t| self.current_is(t)))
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

    /// Track by index into the active source list (catalog art).
    pub fn track_at(&self, idx: usize) -> Option<&Track> {
        self.active_list().get(idx)
    }

    /// Track index (into the active list) behind visible row `row`.
    pub fn track_index_at(&self, row: usize) -> Option<usize> {
        self.visible.get(row).copied()
    }

    pub fn move_up(&mut self, n: usize) {
        if self.catalog_level().is_some() {
            self.catalog_selected = self.catalog_selected.saturating_sub(n);
            return;
        }
        if self.visible.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_sub(n);
    }

    pub fn move_down(&mut self, n: usize) {
        if self.catalog_level().is_some() {
            let len = self.catalog_entries().len();
            if len > 0 {
                self.catalog_selected = (self.catalog_selected + n).min(len - 1);
            }
            return;
        }
        if self.visible.is_empty() {
            return;
        }
        self.selected = (self.selected + n).min(self.visible.len() - 1);
    }

    pub fn move_top(&mut self) {
        if self.catalog_level().is_some() {
            self.catalog_selected = 0;
            return;
        }
        self.selected = 0;
    }

    pub fn move_bottom(&mut self) {
        if self.catalog_level().is_some() {
            self.clamp_catalog();
            let len = self.catalog_entries().len();
            if len > 0 {
                self.catalog_selected = len - 1;
            }
            return;
        }
        if !self.visible.is_empty() {
            self.selected = self.visible.len() - 1;
        }
    }

    /// Keep the highlight on the current track (after filter changes).
    fn sync_selection_to_current(&mut self) {
        if let Some(row) = self.highlight_index() {
            self.selected = row;
            return;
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

    /// Drill-down predicate: does this track belong to the catalog
    /// level currently drilled into?
    fn drill_matches(&self, track: &Track) -> bool {
        match &self.drill {
            None => true,
            Some(Drill::Album { artist, album, .. }) => {
                artist_key(track).to_lowercase() == *artist
                    && album_key(track).to_lowercase() == *album
            }
            Some(Drill::ArtistAlbums { key, .. }) => artist_key(track).to_lowercase() == *key,
        }
    }

    fn apply_filter(&mut self) {
        let q = self.search.to_lowercase();
        // Copy the (usually short) query-driven projection without holding a
        // borrow on the track vec while assigning `visible`.
        let mut idxs: Vec<usize> = {
            let list = self.active_list();
            list.iter()
                .enumerate()
                .filter(|(_, t)| {
                    (q.is_empty() || Self::matches(t, &q))
                        && (!self.fav_only || self.favorites.contains(&track_key(t)))
                        && self.drill_matches(t)
                })
                .map(|(i, _)| i)
                .collect()
        };
        if self.sort_mode != SortMode::Source {
            let list = self.active_list();
            let mode = self.sort_mode;
            let desc = self.sort_desc;
            idxs.sort_by(|&a, &b| {
                let (Some(ta), Some(tb)) = (list.get(a), list.get(b)) else {
                    return std::cmp::Ordering::Equal;
                };
                Self::track_cmp(ta, tb, mode, desc)
            });
        }
        self.visible = idxs;
        self.sync_selection_to_current();
        if self.selected >= self.visible.len() {
            self.selected = self.visible.len().saturating_sub(1);
        }
    }

    /// Ordering for [`SortMode`]: ascending by the mode's key, flipped
    /// when `desc` — except unknown durations, which stay last either way.
    fn track_cmp(a: &Track, b: &Track, mode: SortMode, desc: bool) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let cmp = match mode {
            SortMode::Source => Ordering::Equal,
            SortMode::Title => a
                .title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.title.cmp(&b.title)),
            SortMode::Artist => (
                a.artist.to_lowercase(),
                a.album.to_lowercase(),
                a.title.to_lowercase(),
            )
                .cmp(&(
                    b.artist.to_lowercase(),
                    b.album.to_lowercase(),
                    b.title.to_lowercase(),
                )),
            SortMode::Album => (
                a.album.to_lowercase(),
                a.artist.to_lowercase(),
                a.title.to_lowercase(),
            )
                .cmp(&(
                    b.album.to_lowercase(),
                    b.artist.to_lowercase(),
                    b.title.to_lowercase(),
                )),
            SortMode::Duration => match (a.duration_secs, b.duration_secs) {
                (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
            },
        };
        if desc {
            match mode {
                SortMode::Duration if a.duration_secs.is_none() || b.duration_secs.is_none() => cmp,
                _ => cmp.reverse(),
            }
        } else {
            cmp
        }
    }

    /// Re-run the filter, keeping the selection on the same track when
    /// it is still visible (used by sort/favorite view changes).
    fn apply_filter_keep_selection(&mut self) {
        let keep = self.track_index_at(self.selected);
        self.apply_filter();
        if let Some(k) = keep {
            if let Some(p) = self.visible.iter().position(|&i| i == k) {
                self.selected = p;
            }
        }
    }

    /// Cycle the library sort order (`o`), keeping the selection put.
    pub fn cycle_sort(&mut self) {
        self.sort_mode = self.sort_mode.cycle();
        self.apply_filter_keep_selection();
        self.message = Some(format!(
            "sort: {} {}",
            self.sort_mode.label(),
            if self.sort_desc { "↓" } else { "↑" }
        ));
    }

    /// Toggle sort direction (`O`); from source order, starts at title.
    pub fn toggle_sort_dir(&mut self) {
        if self.sort_mode == SortMode::Source {
            self.cycle_sort();
            return;
        }
        self.sort_desc = !self.sort_desc;
        self.apply_filter_keep_selection();
        self.message = Some(format!(
            "sort: {} {}",
            self.sort_mode.label(),
            if self.sort_desc { "↓" } else { "↑" }
        ));
    }

    /// Cycle the library grouping (`v`): flat → artist → album.
    pub fn cycle_group(&mut self) {
        self.group_mode = self.group_mode.cycle();
        self.message = Some(format!("group: {}", self.group_mode.label()));
    }

    /// The highlighted track, if any.
    pub fn selected_track(&self) -> Option<&Track> {
        self.visible_tracks().get(self.selected).copied()
    }

    pub fn is_favorite(&self, track: &Track) -> bool {
        self.favorites.contains(&track_key(track))
    }

    /// Favorite/unfavorite the highlighted track (`l`), persisted.
    pub fn toggle_favorite_selected(&mut self) {
        let Some(track) = self.selected_track().cloned() else {
            return;
        };
        let key = track_key(&track);
        if self.favorites.remove(&key) {
            self.message = Some(format!("removed favorite: {}", track.title));
            save_favorites(&self.favorites);
            if self.fav_only {
                self.apply_filter_keep_selection();
            }
        } else {
            self.favorites.insert(key);
            save_favorites(&self.favorites);
            self.message = Some(format!("★ favorite: {}", track.title));
        }
    }

    /// Toggle the favorites-only filter (`L`).
    pub fn toggle_fav_only(&mut self) {
        self.fav_only = !self.fav_only;
        self.apply_filter_keep_selection();
        self.message = Some(format!(
            "favorites only {}",
            if self.fav_only { "on" } else { "off" }
        ));
    }

    /// Move the highlight onto the playing track (`t`), when it is in
    /// the current view.
    pub fn jump_to_current(&mut self) {
        if self.catalog_level().is_some() {
            self.view = LibView::Tracks;
            self.drill = None;
            self.catalog_selected = 0;
            self.apply_filter();
        }
        match self.highlight_index() {
            Some(i) => {
                self.selected = i;
                self.message = Some("playing track".to_string());
            }
            None => self.message = Some("current track is not in this view".to_string()),
        }
    }

    /// (shown, total, known-seconds, any-unknown) for the active source.
    pub fn visible_stats(&self) -> (usize, usize, f64, bool) {
        let list = self.active_list();
        let (mut secs, mut unknown) = (0.0f64, false);
        for t in self.visible_tracks() {
            match t.duration_secs {
                Some(d) if d.is_finite() && d >= 0.0 => secs += d,
                _ => unknown = true,
            }
        }
        (self.visible.len(), list.len(), secs, unknown)
    }

    /// Group header key for a track under the current [`GroupMode`].
    /// Empty for the flat view.
    pub fn group_key(&self, track: &Track) -> String {
        match self.group_mode {
            GroupMode::Artist => artist_key(track),
            GroupMode::Album => album_key(track),
            GroupMode::Flat => String::new(),
        }
    }

    /// True while the player bar animates (playing or buffering):
    /// the terminal loop runs at full frame rate for these states
    /// and drops to a lazy tick otherwise.
    pub fn animating(&self) -> bool {
        self.is_playing() || self.is_buffering()
    }

    /// Seek to a fraction (0.0–1.0) of the current track's duration.
    pub fn seek_to_fraction(&mut self, frac: f64) {
        let Some(dur) = self.duration_secs() else {
            return;
        };
        if dur <= 0.0 {
            return;
        }
        let target = frac.clamp(0.0, 1.0) * dur;
        self.player.seek_to(target);
        self.message = Some(format!(
            "seek {} / {}",
            format_secs(target),
            format_duration(Some(dur))
        ));
    }

    /// True when `row` is on one of the player bar's three rows.
    pub fn bar_row_hit(&self, row: u16) -> bool {
        match self.bar_track {
            Some((y, _, _)) => row + 1 >= y && row <= y + 1,
            None => false,
        }
    }

    /// Seek by clicking/dragging on the progress track at `col`.
    /// Returns false when no track geometry is known yet.
    pub fn seek_bar_at(&mut self, col: u16) -> bool {
        let Some((_, x0, w)) = self.bar_track else {
            return false;
        };
        if w == 0 {
            return false;
        }
        let frac = (col as i32 - x0 as i32) as f64 / w as f64;
        self.seek_to_fraction(frac);
        true
    }

    // -- catalog (albums / artists browse) -------------------------------

    /// Which catalog listing is showing, if any (track levels and
    /// the plain track view return `None`).
    pub fn catalog_level(&self) -> Option<CatalogKind> {
        match (&self.view, &self.drill) {
            (_, Some(Drill::ArtistAlbums { .. })) => Some(CatalogKind::Albums),
            (LibView::Albums, None) => Some(CatalogKind::Albums),
            (LibView::Artists, None) => Some(CatalogKind::Artists),
            _ => None,
        }
    }

    /// Entries of the current catalog listing, grouped from the
    /// active source's tracks (search names filter entries,
    /// favorites-only narrows to their tracks), ordered by the
    /// current sort mode.
    pub fn catalog_entries(&self) -> Vec<CatalogEntry> {
        let Some(kind) = self.catalog_level() else {
            return Vec::new();
        };
        let list = self.active_list();
        let q = self.search.to_lowercase();
        let mut order: Vec<CatalogEntry> = Vec::new();
        let mut pos: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (i, t) in list.iter().enumerate() {
            if self.fav_only && !self.favorites.contains(&track_key(t)) {
                continue;
            }
            if let Some(Drill::ArtistAlbums { key, .. }) = &self.drill {
                if artist_key(t).to_lowercase() != *key {
                    continue;
                }
            }
            let (key, title, subtitle) = match kind {
                CatalogKind::Albums => {
                    let a = artist_key(t);
                    let al = album_key(t);
                    (
                        format!("{}\u{1f}{}", a.to_lowercase(), al.to_lowercase()),
                        al,
                        a,
                    )
                }
                CatalogKind::Artists => {
                    let a = artist_key(t);
                    (a.to_lowercase(), a, String::new())
                }
            };
            let idx = match pos.get(&key) {
                Some(&p) => p,
                None => {
                    pos.insert(key.clone(), order.len());
                    order.push(CatalogEntry {
                        title,
                        subtitle,
                        key,
                        track_indices: Vec::new(),
                        total_secs: 0.0,
                        unknown_dur: false,
                        contains_current: false,
                        fav_count: 0,
                    });
                    order.len() - 1
                }
            };
            let e = &mut order[idx];
            e.track_indices.push(i);
            match t.duration_secs {
                Some(d) if d.is_finite() && d >= 0.0 => e.total_secs += d,
                _ => e.unknown_dur = true,
            }
            if self.current_is(t) {
                e.contains_current = true;
            }
            if self.favorites.contains(&track_key(t)) {
                e.fav_count += 1;
            }
        }
        if kind == CatalogKind::Artists {
            for e in &mut order {
                let mut albums = std::collections::HashSet::new();
                for &i in &e.track_indices {
                    if let Some(t) = list.get(i) {
                        albums.insert(album_key(t).to_lowercase());
                    }
                }
                e.subtitle = if albums.len() == 1 {
                    "1 album".to_string()
                } else {
                    format!("{} albums", albums.len())
                };
            }
        }
        if !q.is_empty() {
            order.retain(|e| {
                e.title.to_lowercase().contains(&q) || e.subtitle.to_lowercase().contains(&q)
            });
        }
        let mode = self.sort_mode;
        let desc = self.sort_desc;
        order.sort_by(|a, b| Self::catalog_cmp(a, b, kind, mode, desc));
        order
    }

    fn catalog_cmp(
        a: &CatalogEntry,
        b: &CatalogEntry,
        kind: CatalogKind,
        mode: SortMode,
        desc: bool,
    ) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let by_title = || {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.subtitle.to_lowercase().cmp(&b.subtitle.to_lowercase()))
        };
        let mut cmp = match mode {
            SortMode::Source => Ordering::Equal,
            SortMode::Duration => match (a.unknown_dur, b.unknown_dur) {
                (false, true) => Ordering::Less,
                (true, false) => Ordering::Greater,
                (true, true) => by_title(),
                (false, false) => a
                    .total_secs
                    .partial_cmp(&b.total_secs)
                    .unwrap_or(Ordering::Equal)
                    .then_with(by_title),
            },
            SortMode::Artist if kind == CatalogKind::Albums => a
                .subtitle
                .to_lowercase()
                .cmp(&b.subtitle.to_lowercase())
                .then_with(by_title),
            _ => by_title(),
        };
        if desc {
            if !(mode == SortMode::Duration && (a.unknown_dur || b.unknown_dur)) {
                cmp = cmp.reverse();
            }
        }
        cmp
    }

    fn clamp_catalog(&mut self) {
        let len = self.catalog_entries().len();
        if self.catalog_selected >= len {
            self.catalog_selected = len.saturating_sub(1);
        }
    }

    /// Cycle the library presentation (`c`): tracks → albums → artists.
    pub fn cycle_view(&mut self) {
        self.drill = None;
        self.view = self.view.cycle();
        self.catalog_selected = 0;
        self.apply_filter();
        self.message = Some(format!("view: {}", self.view.label()));
    }

    /// Back one catalog level (Esc). Returns false at the top track
    /// view, where Esc keeps its filter-clearing meaning.
    pub fn catalog_back(&mut self) -> bool {
        match self.drill.take() {
            Some(Drill::Album {
                artist,
                from_artists: true,
                ..
            }) => {
                let display = self
                    .visible_tracks()
                    .first()
                    .map(|t| artist_key(t))
                    .unwrap_or_else(|| artist.clone());
                self.drill = Some(Drill::ArtistAlbums {
                    key: artist,
                    artist: display,
                });
            }
            Some(Drill::Album { .. } | Drill::ArtistAlbums { .. }) => {}
            None => {
                if self.view != LibView::Tracks {
                    self.view = LibView::Tracks;
                    self.catalog_selected = 0;
                    self.apply_filter();
                    return true;
                }
                return false;
            }
        }
        self.catalog_selected = 0;
        self.apply_filter();
        true
    }

    /// Open the highlighted catalog entry (album → its tracks,
    /// artist → their albums).
    pub fn activate_catalog(&mut self) {
        let Some(kind) = self.catalog_level() else {
            return;
        };
        let entries = self.catalog_entries();
        let Some(entry) = entries.get(self.catalog_selected).cloned() else {
            return;
        };
        match kind {
            CatalogKind::Albums => {
                let from_artists = matches!(self.drill, Some(Drill::ArtistAlbums { .. }));
                let mut parts = entry.key.splitn(2, '\u{1f}');
                let (Some(a), Some(b)) = (parts.next(), parts.next()) else {
                    return;
                };
                self.drill = Some(Drill::Album {
                    artist: a.to_string(),
                    album: b.to_string(),
                    from_artists,
                });
                let n = entry.track_indices.len();
                self.message = Some(format!(
                    "{} — {} · {}",
                    entry.subtitle,
                    entry.title,
                    if n == 1 {
                        "1 track".to_string()
                    } else {
                        format!("{n} tracks")
                    }
                ));
            }
            CatalogKind::Artists => {
                self.drill = Some(Drill::ArtistAlbums {
                    key: entry.key.clone(),
                    artist: entry.title.clone(),
                });
                self.message = Some(format!("{} — {}", entry.title, entry.subtitle));
            }
        }
        self.catalog_selected = 0;
        self.selected = 0;
        self.apply_filter();
    }

    /// Title of the track `next()` would play, for the side panel.
    pub fn up_next_title(&self) -> Option<String> {
        let (src, idx) = self.current?;
        if src != self.source {
            return None;
        }
        let cur = self.source_list(src).get(idx)?;
        if !self.current_is(cur) {
            return None;
        }
        self.active_list().get(idx + 1).map(|t| t.title.clone())
    }

    /// Mouse click on the library list (screen coordinates): selects the
    /// row; a second click on the same row within 500 ms plays it.
    pub fn mouse_select(&mut self, col: u16, row: u16) {
        let Some((x, y, w, h)) = self.lib_area else {
            return;
        };
        if col < x || row < y || col >= x.saturating_add(w) || row >= y.saturating_add(h) {
            return;
        }
        let vis = self.lib_offset.saturating_add((row - y) as usize);
        let Some(Some(vidx)) = self.lib_rows.get(vis) else {
            return; // group header or past the end
        };
        let vidx = *vidx;
        let now = Instant::now();
        let double = matches!(self.last_click, Some((t, c, r))
            if c == col && r == row && now.duration_since(t) < std::time::Duration::from_millis(500));
        if self.catalog_level().is_some() {
            // lib_rows holds catalog entry indices in catalog levels;
            // a double-click opens the entry instead of playing.
            self.catalog_selected = vidx;
            if double {
                self.last_click = None;
                self.activate_catalog();
            } else {
                self.last_click = Some((now, col, row));
            }
            return;
        }
        self.selected = vidx;
        if double {
            self.last_click = None;
            self.play_selected();
        } else {
            self.last_click = Some((now, col, row));
        }
    }

    // -- playback ---------------------------------------------------------------

    /// Play the highlighted row. When that row is already the loaded
    /// track (by identity, not list position — a fresh search may
    /// have replaced the list under the same index), Enter toggles
    /// pause instead of restarting it.
    pub fn play_selected(&mut self) {
        if self.catalog_level().is_some() {
            self.activate_catalog();
            return;
        }
        let Some(idx) = self.track_index_at(self.selected) else {
            return;
        };
        let Some(track) = self.active_list().get(idx).cloned() else {
            return;
        };
        if self.current_is(&track) {
            self.player.toggle_pause();
            return;
        }
        self.play_at(self.source, idx);
    }

    /// Play one index of the given source list, fetching first when the
    /// remote audio is not cached yet.
    pub fn play_at(&mut self, source: Source, idx: usize) {
        let Some(track) = self.source_list(source).get(idx).cloned() else {
            return;
        };
        self.play_track(source, track, Some(idx));
    }

    /// Play `track` from `source`, fetching first when the remote
    /// audio is not cached yet. `idx` is its index in the source
    /// list when known (the identity is recorded either way).
    fn play_track(&mut self, source: Source, track: Track, idx: Option<usize>) {
        match &track.source {
            TrackSource::YouTube { video_id } => {
                // Stream instantly through mpv; fill the cache behind it
                // for offline replay. Without mpv, fall back to
                // download-then-play (or straight playback when cached).
                let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
                // Pre-resolved direct URL when the preload already ran:
                // mpv starts fetching media immediately, no extraction.
                let resolved = ytmusic::cached_stream_url(video_id);
                let url = resolved.as_deref().unwrap_or(&watch_url);
                if self.player.play_stream(&track, url, &watch_url, None) {
                    if resolved.is_none() {
                        self.request_resolve(video_id);
                    }
                    self.set_current(source, idx, &track);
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
                if handle.is_http() {
                    // Resolve a direct stream URL in the background and
                    // play through mpv (manifests/HLS/DASH included);
                    // the cache fill behind it is optional per manifest.
                    self.pending = Some((source, track.clone()));
                    self.resolving =
                        Some((addons::resolve_stream(handle, id.clone()), Instant::now()));
                    self.dl_status = Some("resolving…".to_string());
                    self.message = None;
                    return;
                }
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

    fn start_playback(&mut self, source: Source, idx: Option<usize>, track: &Track) {
        self.set_current(source, idx, track);
        self.message = None;
        self.dl_status = None;
        self.pending = None;
        self.player.play(track);
    }

    /// Advance to the next track per shuffle/repeat rules.
    pub fn next(&mut self) {
        self.relocate_current();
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
                    self.clear_current();
                }
            }
        }
    }

    /// Go back to the previous track (or restart when deep into one).
    pub fn prev(&mut self) {
        self.relocate_current();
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
                    } else if let Some(track) = self.current_snapshot.clone() {
                        // The list was replaced under the loaded track
                        // (e.g. a new search): replay the snapshot
                        // itself, by identity — never whatever now
                        // sits at the old index.
                        let src = self.source_of_track(&track);
                        let idx = self
                            .source_list(src)
                            .iter()
                            .position(|t| track_key(t) == track_key(&track));
                        self.play_track(src, track, idx);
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
            self.schedule_preloads();
        }
        self.pump_meta_fill();
        self.pump_resolve();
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

    /// Queue a background stream-URL resolution for `video_id` (once per
    /// session per id; the resolver thread dedups via the shared cache).
    fn request_resolve(&mut self, video_id: &str) {
        if cfg!(test)
            || ytmusic::cached_stream_url(video_id).is_some()
            || !self.preload_requested.insert(video_id.to_string())
        {
            return;
        }
        if self.resolver_tx.is_none() {
            self.resolver_tx = Some(ytmusic::spawn_stream_resolver());
        }
        let _ = self
            .resolver_tx
            .as_ref()
            .expect("resolver")
            .send(video_id.to_string());
    }

    /// Preload stream URLs ahead of playing: the highlighted track
    /// (debounced 250 ms so fast browsing doesn't queue stale resolves)
    /// and the successor of whatever is currently playing.
    fn schedule_preloads(&mut self) {
        if cfg!(test) {
            return;
        }
        let selected_id = self
            .visible_tracks()
            .get(self.selected)
            .and_then(|t| match &t.source {
                TrackSource::YouTube { video_id } => Some(video_id.clone()),
                _ => None,
            });
        match selected_id {
            Some(id) => {
                let ready = matches!(&self.preload_candidate, Some((cid, t)) if *cid == id && t.elapsed() >= std::time::Duration::from_millis(250));
                if ready {
                    self.request_resolve(&id);
                } else if !matches!(&self.preload_candidate, Some((cid, _)) if *cid == id) {
                    self.preload_candidate = Some((id, Instant::now()));
                }
            }
            None => self.preload_candidate = None,
        }

        let current_id = self.current_track().and_then(|t| match &t.source {
            TrackSource::YouTube { video_id } => Some(video_id.clone()),
            _ => None,
        });
        if let Some(cur) = current_id {
            if self.next_preload_for.as_deref() != Some(cur.as_str()) {
                self.next_preload_for = Some(cur.clone());
                if let Some(pos) = self.yt_tracks.iter().position(
                    |t| matches!(&t.source, TrackSource::YouTube { video_id } if *video_id == cur),
                ) {
                    if let Some(next) = self.yt_tracks.get(pos + 1) {
                        if let TrackSource::YouTube { video_id } = &next.source {
                            let next_id = video_id.clone();
                            self.request_resolve(&next_id);
                        }
                    }
                }
            }
        }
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

    /// Deliver a resolved HTTP addon stream: play it through mpv, then
    /// fill the cache behind playback when the manifest allows downloads.
    fn pump_resolve(&mut self) {
        let Some((rx, since)) = self.resolving.take() else {
            return;
        };
        if since.elapsed() > addons::search_timeout() {
            self.message = Some("addon resolve timed out".to_string());
            self.pending = None;
            self.dl_status = None;
            return;
        }
        match rx.try_recv() {
            Ok(Ok(resolved)) => {
                let Some((src, track)) = self.pending.take() else {
                    return;
                };
                self.dl_status = None;
                let (addon_name, track_id) = match &track.source {
                    TrackSource::Addon { addon, id } => (addon.clone(), id.clone()),
                    _ => (String::new(), String::new()),
                };
                let handle = self.addons.iter().find(|a| a.name == addon_name).cloned();
                let cacheable = resolved.manifest != "dash" && resolved.manifest != "hls";
                if self
                    .player
                    .play_stream(&track, &resolved.url, &resolved.url, Some(&resolved))
                {
                    // Relocate by identity; the list may have shifted.
                    let key = track_key(&track);
                    let idx = self
                        .source_list(src)
                        .iter()
                        .position(|t| track_key(t) == key);
                    self.set_current(src, idx, &track);
                    self.message = None;
                    if let Some(handle) = handle {
                        if cacheable
                            && addons::allow_downloads(&handle)
                            && !addons::is_cached(&addon_name, &track_id)
                        {
                            self.download_track = Some(track.clone());
                            self.download = Some(addons::fetch(handle, track_id));
                            self.download_since = Some(Instant::now());
                            self.dl_status = Some("caching in background…".to_string());
                        }
                    }
                } else {
                    // No mpv: download then play locally.
                    self.message = Some("mpv not found — downloading instead…".to_string());
                    self.pending = Some((src, track.clone()));
                    if let Some(handle) = handle {
                        self.download_track = Some(track);
                        self.download = Some(addons::fetch(handle, track_id.clone()));
                        self.download_since = Some(Instant::now());
                        self.dl_status = Some("buffering…".to_string());
                    }
                }
            }
            Ok(Err(message)) => {
                self.message = Some(message);
                self.pending = None;
                self.dl_status = None;
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.resolving = Some((rx, since));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.message = Some("addon resolver exited".to_string());
                self.pending = None;
                self.dl_status = None;
            }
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
                self.relocate_current();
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
                self.relocate_current();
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
                    // The list may have shifted; relocate by identity.
                    let key = track_key(&track);
                    let idx = self
                        .source_list(src)
                        .iter()
                        .position(|t| track_key(t) == key);
                    self.start_playback(src, idx, &track);
                }
            }
        } else {
            // Still in flight.
            self.download = Some(rx);
        }
    }

    pub fn current_track(&self) -> Option<&Track> {
        // Prefer the live list entry (fresh metadata), but only when
        // the located index still holds the loaded track — after a
        // list replacement it may point at a different song. Fall
        // back to the snapshot taken at play time.
        if let Some((src, idx)) = self.current {
            if let Some(t) = self.source_list(src).get(idx) {
                if self.current_is(t) {
                    return Some(t);
                }
            }
        }
        self.current_snapshot.as_ref()
    }

    /// Track currently waiting for its download, if any.
    pub fn pending_track(&self) -> Option<&Track> {
        self.pending.as_ref().map(|(_, t)| t)
    }

    pub fn position_secs(&self) -> f64 {
        self.player.position_secs()
    }

    /// Live audio pipeline stages for the help overlay: decoder →
    /// processing → output, with the current format where known.
    /// Full audio-info rows (key, value) for the pipeline popup/help:
    /// backend, decoder, source format, processing, output, volume and
    /// bit-perfect status — mirroring upstream BitChord's output status.
    pub fn audio_info(&self) -> Vec<(String, String)> {
        let pct = (self.player.volume() * 100.0).round() as i32;
        let volume = ("volume".to_string(), format!("{pct}%"));
        if let Some(shared) = self.player.mpv_shared() {
            let track_name = self
                .current_track()
                .map(|t| {
                    if t.artist.is_empty() {
                        t.title.clone()
                    } else {
                        format!("{} — {}", t.title, t.artist)
                    }
                })
                .unwrap_or_default();
            let declared_codec = self.player.stream_codec();
            let codec = if declared_codec.is_empty() {
                shared.codec()
            } else {
                declared_codec
            };
            let rate = shared.rate_hz();
            let ch = shared.channels();
            let fmt = shared.sample_format();
            // Declared depth (e.g. 24-bit from the stream response) wins
            // over mpv's decoded sample format (s32 for 24-bit FLAC).
            let declared_bits = self.player.stream_bit_depth();
            let bits = if declared_bits > 0 {
                declared_bits
            } else {
                depth_from_format(&fmt)
            };
            let out_rate = shared.out_rate_hz();
            let bit_perfect = self.player.mpv_bit_perfect();
            let processing = if bit_perfect {
                if out_rate > 0 && out_rate == rate {
                    "none — exclusive, native rate".to_string()
                } else {
                    "none — exclusive".to_string()
                }
            } else if rate > 0 && out_rate > 0 && rate != out_rate {
                format!("mpv swresample {} → {}", fmt_rate(rate), fmt_rate(out_rate))
            } else {
                "mpv internal (shared)".to_string()
            };
            let ao = shared.ao_name();
            let mut output = if ao.is_empty() {
                self.player.out_label()
            } else {
                ao
            };
            if out_rate > 0 {
                output.push_str(&format!(" · {}", fmt_rate(out_rate)));
            }
            if shared.out_channels() > 0 {
                output.push_str(&format!(" · {}", fmt_ch(shared.out_channels())));
            }
            let out_fmt = shared.out_format();
            if !out_fmt.is_empty() {
                output.push_str(&format!(" · {out_fmt}"));
            }
            let status = if crate::mpv::bit_perfect_failed() {
                "exclusive failed → shared fallback (remembered)"
            } else if bit_perfect {
                "exclusive"
            } else {
                "shared"
            };
            let io_rates = if out_rate > 0 && rate > 0 {
                format!("{} → {}", fmt_rate(rate), fmt_rate(out_rate))
            } else {
                fmt_rate(rate)
            };
            let stream_bitrate = {
                let d = self.player.stream_bitrate();
                if d > 0 {
                    d
                } else {
                    shared.bitrate()
                }
            };
            let mut rows = vec![
                ("track".to_string(), track_name),
                ("backend".to_string(), self.player.out_label()),
                (
                    "decoder".to_string(),
                    if codec.is_empty() {
                        "mpv (ffmpeg)".to_string()
                    } else {
                        format!(
                            "mpv · {}",
                            codec.split_whitespace().next().unwrap_or(&codec)
                        )
                    },
                ),
                ("sample-rate".to_string(), fmt_rate(rate)),
                ("bit-depth".to_string(), fmt_depth(bits, &fmt)),
                ("bitrate".to_string(), fmt_bitrate(stream_bitrate)),
                ("pcm-rate".to_string(), pcm_rate(rate, ch, bits)),
                ("io-rates".to_string(), io_rates),
                ("processing".to_string(), processing),
                ("output".to_string(), output),
                ("status".to_string(), status.to_string()),
            ];
            rows.push(volume);
            return rows;
        }
        if let Some(track) = self.current_track() {
            let ext = track
                .path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("audio")
                .to_ascii_lowercase();
            let src_rate = self.player.src_rate_hz();
            let src_ch = self.player.src_channels();
            let bits = self.player.src_bits();
            let out_rate = self.player.out_rate_hz() as u64;
            let processing = if src_rate > 0 && src_rate == out_rate {
                "none (rates matched)".to_string()
            } else if src_rate > 0 {
                format!(
                    "linear resample {} → {}",
                    fmt_rate(src_rate),
                    fmt_rate(out_rate)
                )
            } else {
                "linear resample → CPAL shared".to_string()
            };
            let bitrate = local_bitrate(track);
            let track_name = if track.artist.is_empty() {
                track.title.clone()
            } else {
                format!("{} — {}", track.title, track.artist)
            };
            let io_rates = if src_rate > 0 && out_rate > 0 {
                format!("{} → {}", fmt_rate(src_rate), fmt_rate(out_rate))
            } else if src_rate > 0 {
                fmt_rate(src_rate)
            } else {
                "—".to_string()
            };
            return vec![
                ("track".to_string(), track_name),
                ("backend".to_string(), "local pipeline".to_string()),
                ("decoder".to_string(), format!("Symphonia · {ext}")),
                ("sample-rate".to_string(), fmt_rate(src_rate)),
                ("bit-depth".to_string(), fmt_depth(bits, "")),
                ("bitrate".to_string(), fmt_bitrate(bitrate)),
                ("pcm-rate".to_string(), pcm_rate(src_rate, src_ch, bits)),
                ("io-rates".to_string(), io_rates),
                ("processing".to_string(), processing),
                ("output".to_string(), self.player.out_label()),
                ("status".to_string(), "shared (CPAL)".to_string()),
                volume,
            ];
        }
        if self.pending_track().is_some() {
            return vec![("state".to_string(), "buffering …".to_string()), volume];
        }
        vec![
            ("state".to_string(), "idle — nothing playing".to_string()),
            volume,
        ]
    }
    /// Human-readable pipeline lines (used in the help overlay).
    pub fn audio_pipeline(&self) -> Vec<String> {
        self.audio_info()
            .into_iter()
            .map(|(k, v)| format!("{k}  {v}"))
            .collect()
    }

    /// Quality badge for the current (or buffering) track, shown under
    /// the album art: tier plus a short spec label.
    pub fn quality_badge(&self) -> Option<(QualityTier, String)> {
        if let Some(shared) = self.player.mpv_shared() {
            let fmt = shared.sample_format();
            let declared_bits = self.player.stream_bit_depth();
            let bits = if declared_bits > 0 {
                declared_bits
            } else {
                depth_from_format(&fmt)
            };
            let declared_codec = self.player.stream_codec();
            let codec = if declared_codec.is_empty() {
                shared.codec()
            } else {
                declared_codec
            };
            let declared_br = self.player.stream_bitrate();
            let bitrate = if declared_br > 0 {
                declared_br
            } else {
                shared.bitrate()
            };
            return classify_quality(&codec, bits, shared.rate_hz(), bitrate);
        }
        let track = self.current_track().or_else(|| self.pending_track())?;
        let ext = track
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        let bits = self.player.src_bits();
        let rate = self.player.src_rate_hz();
        classify_quality(ext, bits, rate, local_bitrate(track))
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
        // Snapshot-based: the located index clears when a search
        // replaces the list, but the audio is still playing.
        self.current_snapshot.is_some() && !self.player.paused()
    }

    /// True while waiting for a YouTube download before playback.
    pub fn is_buffering(&self) -> bool {
        self.pending.is_some()
    }

    /// Rescan the local music directory, keeping the current track when possible.
    pub fn rescan(&mut self, music_dir: &std::path::Path) {
        let local_current = matches!(
            &self.current_snapshot,
            Some(t) if matches!(t.source, TrackSource::Local)
        );
        self.tracks = crate::library::scan_library(music_dir);
        self.relocate_current();
        if self.source == Source::Local {
            self.apply_filter();
        }
        // The loaded local file vanished from disk: stop rather than
        // keep "playing" an untracked file.
        if local_current && self.current.is_none() {
            self.player.stop();
            self.clear_current();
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
    fn sort_cycles_and_preserves_selection() {
        let tracks = vec![
            test_track("zebra", Some(10.0)),
            test_track("apple", Some(300.0)),
            test_track("mango", None),
        ];
        let mut app = App::new(tracks, "/music".to_string(), false, 0.8);
        app.selected = 0; // zebra
        app.cycle_sort(); // Source -> Title asc
        let titles: Vec<&str> = app
            .visible_tracks()
            .iter()
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(titles, ["apple", "mango", "zebra"]);
        assert_eq!(app.selected, 2, "selection stays on zebra");
        app.toggle_sort_dir(); // desc
        let titles: Vec<&str> = app
            .visible_tracks()
            .iter()
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(titles, ["zebra", "mango", "apple"]);
        assert_eq!(app.selected, 0);
        // Duration: unknown stays last in both directions.
        let mut by_time: Vec<Option<f64>> = tracks_durations(&app);
        app.sort_mode = SortMode::Duration;
        app.sort_desc = false;
        app.apply_filter_keep_selection();
        by_time = tracks_durations(&app);
        assert_eq!(by_time, [Some(10.0), Some(300.0), None]);
        app.toggle_sort_dir();
        assert_eq!(tracks_durations(&app), [Some(300.0), Some(10.0), None]);
    }

    fn tracks_durations(app: &App) -> Vec<Option<f64>> {
        app.visible_tracks()
            .iter()
            .map(|t| t.duration_secs)
            .collect()
    }

    #[test]
    fn favorites_toggle_filter_and_persist() {
        let sandbox = std::env::temp_dir().join("bitchord-test-fav");
        let _ = std::fs::remove_dir_all(&sandbox);
        std::fs::create_dir_all(&sandbox).unwrap();
        std::env::set_var("BITCHORD_FAVORITES", sandbox.join("favorites.txt"));

        let mut app = test_app();
        assert!(!app.is_favorite(&app.tracks[0].clone()));
        app.toggle_favorite_selected(); // alpha
        assert!(app.is_favorite(&app.tracks[0].clone()));
        let saved = std::fs::read_to_string(sandbox.join("favorites.txt")).unwrap();
        assert!(saved.contains("local:/music/alpha"), "{saved}");

        // A fresh App loads the same favorites from disk.
        let mut app2 = test_app();
        assert!(app2.is_favorite(&app2.tracks[0].clone()));
        app2.toggle_fav_only();
        assert_eq!(app2.visible_len(), 1);
        assert_eq!(app2.visible_tracks()[0].title, "alpha");
        app2.toggle_fav_only();
        assert_eq!(app2.visible_len(), 3);

        std::env::remove_var("BITCHORD_FAVORITES");
        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn mouse_click_selects_and_double_click_plays() {
        let mut app = test_app();
        app.lib_area = Some((0, 3, 50, 10));
        // Row 0 expanded (2 lines), row 1, a header, row 2.
        app.lib_rows = vec![Some(0), Some(0), Some(1), None, Some(2)];
        app.lib_offset = 0;
        app.mouse_select(5, 5); // third line -> visible row 1
        assert_eq!(app.selected, 1);
        app.mouse_select(5, 6); // header line: no-op
        assert_eq!(app.selected, 1);
        app.mouse_select(5, 5); // different row double-click target…
        app.mouse_select(5, 5); // …second click plays it
        assert_eq!(app.highlight_index(), Some(1));
        // Click outside the list: no-op.
        app.mouse_select(5, 20);
        assert_eq!(app.selected, 1);
    }

    fn catalog_app() -> App {
        let mk = |name: &str, artist: &str, album: &str, dur: Option<f64>| {
            let mut t = test_track(name, dur);
            t.artist = artist.to_string();
            t.album = album.to_string();
            t
        };
        let tracks = vec![
            mk("one", "Alpha Artist", "Fruits", Some(60.0)),
            mk("two", "Alpha Artist", "Fruits", Some(120.0)),
            mk("three", "Beta Band", "Zoo", Some(180.0)),
            mk("four", "Beta Band", "Zoo", None),
            mk("five", "", "", Some(30.0)),
        ];
        App::new(tracks, "/music".to_string(), false, 0.8)
    }

    #[test]
    fn catalog_entries_group_albums_and_artists() {
        let mut app = catalog_app();
        app.view = LibView::Albums;
        let albums = app.catalog_entries();
        assert_eq!(albums.len(), 3);
        assert_eq!(albums[0].title, "Fruits");
        assert_eq!(albums[0].subtitle, "Alpha Artist");
        assert_eq!(albums[0].track_indices.len(), 2);
        assert_eq!(albums[0].total_secs, 180.0);
        assert_eq!(albums[1].title, "Zoo");
        assert_eq!(albums[2].title, "Unknown album");
        assert_eq!(albums[2].subtitle, "Unknown artist");

        // Playing a track marks its album entry.
        app.play_at(Source::Local, 2); // three (Beta/Zoo)
        let albums = app.catalog_entries();
        assert!(albums[1].contains_current);
        assert!(!albums[0].contains_current);

        app.view = LibView::Artists;
        let artists = app.catalog_entries();
        assert_eq!(artists.len(), 3);
        assert_eq!(artists[0].title, "Alpha Artist");
        assert_eq!(artists[0].subtitle, "1 album");
        assert_eq!(artists[2].title, "Unknown artist");
        assert_eq!(artists[2].track_indices.len(), 1);
    }

    #[test]
    fn catalog_drill_down_and_back() {
        let mut app = catalog_app();
        app.cycle_view(); // Tracks -> Albums
        assert_eq!(app.view, LibView::Albums);
        assert_eq!(app.visible_len(), 5);

        // Open Beta/Zoo (second entry in source order).
        app.catalog_selected = 1;
        app.play_selected(); // catalog: activates, does not play
        assert!(app.drill.is_some());
        assert_eq!(app.catalog_level(), None, "inside album: track list");
        assert_eq!(app.visible_len(), 2);
        assert_eq!(app.visible_tracks()[0].title, "three");

        assert!(app.catalog_back());
        assert_eq!(app.view, LibView::Albums);
        assert_eq!(app.catalog_level(), Some(CatalogKind::Albums));

        // Artists -> Beta Band -> Zoo -> tracks, then back twice.
        app.cycle_view(); // -> Artists
        app.catalog_selected = 1; // Beta Band
        app.activate_catalog();
        assert_eq!(app.catalog_level(), Some(CatalogKind::Albums));
        assert_eq!(app.catalog_entries().len(), 1);
        app.activate_catalog(); // Zoo
        assert_eq!(app.visible_len(), 2);
        assert!(app.catalog_back()); // back to Beta's albums
        assert_eq!(app.catalog_level(), Some(CatalogKind::Albums));
        assert!(app.catalog_back()); // back to Artists
        assert_eq!(app.view, LibView::Artists);
        assert!(app.catalog_back()); // back to Tracks
        assert_eq!(app.view, LibView::Tracks);
        assert!(!app.catalog_back(), "top level: Esc free again");
    }

    #[test]
    fn catalog_movement_uses_entry_selection() {
        let mut app = catalog_app();
        app.view = LibView::Albums;
        app.move_down(1);
        assert_eq!(app.catalog_selected, 1);
        assert_eq!(app.selected, 0, "track selection untouched in catalog");
        app.move_bottom();
        assert_eq!(app.catalog_selected, 2);
        app.move_up(99);
        assert_eq!(app.catalog_selected, 0);
    }

    #[test]
    fn seek_bar_at_maps_column_to_fraction() {
        let mut app = test_app();
        assert!(!app.seek_bar_at(10), "no bar geometry yet");
        app.play_at(Source::Local, 0); // alpha, 120 s
        app.bar_track = Some((18, 1, 98));
        assert!(app.bar_row_hit(17) && app.bar_row_hit(18) && app.bar_row_hit(19));
        assert!(!app.bar_row_hit(16) && !app.bar_row_hit(20));
        assert!(app.seek_bar_at(50)); // (50-1)/98 = 0.5
        assert_eq!(app.message.as_deref(), Some("seek 1:00 / 2:00"));
        assert!(app.seek_bar_at(1)); // frac 0
        assert_eq!(app.message.as_deref(), Some("seek 0:00 / 2:00"));
        assert!(app.seek_bar_at(500)); // clamped past the end
        assert_eq!(app.message.as_deref(), Some("seek 2:00 / 2:00"));
    }

    #[test]
    fn play_after_list_replacement_switches_track_not_pause() {
        // Regression: after a new search replaces the list, row 0 is
        // a different song than the one loaded at (source, 0).
        // Enter used to toggle-pause the old track (same index);
        // it must play the newly selected track instead.
        let mut app = test_app();
        app.play_at(Source::Local, 0); // alpha
        assert_eq!(app.current_track().map(|t| t.title.as_str()), Some("alpha"));
        assert!(!app.player.paused());

        // Simulate a re-search replacing the list (alpha gone, beta first).
        let beta = test_track("beta", Some(200.0));
        app.tracks = vec![beta, test_track("gamma", None)];
        app.relocate_current();
        app.apply_filter();
        app.selected = 0; // beta row

        // Display still reports the actually-playing track (snapshot),
        // and no row is falsely marked as the playing one.
        assert_eq!(app.current_track().map(|t| t.title.as_str()), Some("alpha"));
        assert_eq!(app.highlight_index(), None);

        app.play_selected();
        assert_eq!(app.current_track().map(|t| t.title.as_str()), Some("beta"));
        assert!(
            !app.player.paused(),
            "Enter played beta instead of pausing alpha"
        );

        // Enter on the actually-playing row still toggles pause.
        app.play_selected();
        assert!(app.player.paused());
        app.play_selected();
        assert!(!app.player.paused());
    }

    #[test]
    fn relocate_current_follows_track_to_its_new_index() {
        let mut app = test_app();
        app.play_at(Source::Local, 0); // alpha at index 0
                                       // Reorder the underlying list: alpha now at index 2.
        let mut tracks = app.tracks.clone();
        tracks.rotate_left(1);
        app.tracks = tracks;
        app.relocate_current();
        app.apply_filter();
        assert_eq!(app.current_track().map(|t| t.title.as_str()), Some("alpha"));
        assert_eq!(app.highlight_index(), Some(2));
        // next() advances from alpha's real position (end) and stops.
        app.next();
        assert!(!app.is_playing());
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
    fn quality_badge_classifies_tiers() {
        use super::QualityTier::*;
        assert_eq!(
            classify_quality("flac", 24, 96_000, 3_000_000),
            Some((
                HiResLossless,
                "HI-RES LOSSLESS · 24-bit / 96kHz".to_string()
            ))
        );
        assert_eq!(
            classify_quality("FLAC (Free Lossless Audio Codec)", 16, 44_100, 1_411_200),
            Some((Lossless, "LOSSLESS · 16-bit / 44.1kHz".to_string()))
        );
        assert_eq!(
            classify_quality("mp3", 0, 44_100, 320_000),
            Some((Lossy, "MP3 · 320 kbps".to_string()))
        );
        assert_eq!(
            classify_quality("aac", 0, 48_000, 0),
            Some((Lossy, "AAC".to_string()))
        );
        assert_eq!(classify_quality("", 0, 0, 0), None);
    }

    #[test]
    fn quality_badge_for_local_track() {
        let mut app = test_app();
        assert!(app.quality_badge().is_none(), "idle has no badge");
        app.tracks[0].path = std::path::PathBuf::from("/music/alpha.mp3");
        app.play_at(Source::Local, 0);
        let (tier, label) = app.quality_badge().expect("badge for playing track");
        assert_eq!(tier, QualityTier::Lossy);
        assert!(label.starts_with("MP3"), "{label}");
    }

    #[test]
    fn audio_pipeline_describes_current_backend() {
        let mut app = test_app();
        assert!(
            app.audio_pipeline()[0].contains("idle"),
            "{:?}",
            app.audio_pipeline()
        );
        app.play_at(Source::Local, 0);
        let lines = app.audio_pipeline();
        assert!(lines.iter().any(|l| l.contains("Symphonia")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("volume")), "{lines:?}");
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
        app.addons = vec![crate::addons::Addon::exec(
            "demo".to_string(),
            PathBuf::from("/bin/true"),
        )];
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
        app.addons = vec![crate::addons::Addon::exec(
            "demo".to_string(),
            PathBuf::from("/bin/true"),
        )];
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

    #[test]
    fn yt_search_replacement_keeps_playing_track_identity() {
        // Regression: playing song A, then searching again replaces
        // yt_tracks. The player must keep reporting A (it is still
        // the audio playing), with no row falsely marked current —
        // and Enter on row 0 (song B) must not be mistaken for
        // "the already-playing track".
        let song = |id: &str, title: &str| crate::ytmusic::YtSong {
            video_id: id.to_string(),
            title: title.to_string(),
            artist: "Artist".to_string(),
            album: String::new(),
            duration: "3:00".to_string(),
            plays: String::new(),
            art_url: String::new(),
        };
        let mut app = test_app();
        let a = song("aaa", "Song A").to_track();
        app.yt_tracks = vec![a.clone()];
        app.set_current(Source::YouTube, Some(0), &a);
        app.set_source(Source::YouTube);

        // Second search: entirely different results.
        let (tx, rx) = mpsc::channel();
        app.yt_search = Some(("other".to_string(), rx));
        app.yt_searching = true;
        tx.send(SearchOutcome::Ok {
            songs: vec![song("bbb", "Song B")],
        })
        .unwrap();
        app.pump_events();

        assert_eq!(app.yt_tracks.len(), 1);
        assert_eq!(
            app.current_track().map(|t| t.title.as_str()),
            Some("Song A")
        );
        assert_eq!(app.highlight_index(), None);
        let b = app.yt_tracks[0].clone();
        assert!(
            !app.current_is(&b),
            "Song B must not count as the playing track"
        );
        assert!(app.current_is(&a));

        // Searching once more brings A back at row 0: identity
        // re-locates it, so the marker returns to the right row.
        let (tx, rx) = mpsc::channel();
        app.yt_search = Some(("again".to_string(), rx));
        app.yt_searching = true;
        tx.send(SearchOutcome::Ok {
            songs: vec![song("aaa", "Song A")],
        })
        .unwrap();
        app.pump_events();
        assert_eq!(app.highlight_index(), Some(0));
        assert_eq!(
            app.current_track().map(|t| t.title.as_str()),
            Some("Song A")
        );
    }
}
