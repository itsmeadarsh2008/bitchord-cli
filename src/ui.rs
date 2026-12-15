//! Ratatui rendering: header, library list, side panel, player bar, footer.
//!
//! The frame is deliberately flat: one row for the header, the list taking
//! everything else, one footer row, and a three-row rounded player block
//! at the very bottom (shiny title in its top border, thick progress
//! line in the middle, time/state in its bottom border). No bordered
//! boxes stacked on boxes in the main area — section headings and type
//! hierarchy (weight and brightness) carry the structure, and a single
//! accent colour marks what is active, selected or playing.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Wrap,
};
use ratatui::Frame;
use ratatui_image::protocol::StatefulProtocolType;
use ratatui_image::{Resize, StatefulImage};

use crate::app::{App, Mode, Source};
use crate::library::{format_secs, TrackSource};

/// The one accent: brand, active tab, playing marker, progress fill.
const ACCENT: Color = Color::Cyan;
/// Primary text.
const FG: Color = Color::White;
/// Secondary text.
const MUTED: Color = Color::Gray;
/// Tertiary text: hints, durations, metadata.
const FAINT: Color = Color::DarkGray;
/// Warnings and transient status messages only.
const WARN: Color = Color::Yellow;
/// Selected-row background (softer than `DarkGray`).
const SELECTED_BG: Color = Color::Rgb(44, 44, 44);

/// Nerd Font icons (Font Awesome set, present in every Nerd Font patch).
/// Requires a Nerd Font in the terminal; see README.
const ICON_PLAY: &str = "\u{f04b}";
const ICON_PAUSE: &str = "\u{f04c}";
const ICON_MUSIC: &str = "\u{f001}";
const ICON_NEXT: &str = "\u{f051}";
const ICON_PREV: &str = "\u{f048}";
const ICON_VOLUME: &str = "\u{f028}";
const ICON_VOLUME_OFF: &str = "\u{f026}";
const ICON_SHUFFLE: &str = "\u{f074}";
const ICON_REPEAT: &str = "\u{f01e}";
const ICON_SEARCH: &str = "\u{f002}";
const ICON_HDD: &str = "\u{f0a0}";
const ICON_YOUTUBE: &str = "\u{f167}";
const ICON_PLUG: &str = "\u{f1e6}";
const ICON_GEAR: &str = "\u{f013}";
const ICON_LIST: &str = "\u{f03a}";
const ICON_INFO: &str = "\u{f129}";
const ICON_IMAGE: &str = "\u{f03e}";
const ICON_STAR: &str = "\u{f005}";
const ICON_USER: &str = "\u{f007}";
/// Hi-Res badge glyph (nf-md-high_definition).
const ICON_HD: &str = "\u{f07cf}";
/// Lossless badge glyph (nf-md-standard_definition).
const ICON_SD: &str = "\u{f07ef}";
/// Lossless/lossy file badge glyph (Font Awesome file-audio-o).
const ICON_FILE_AUDIO: &str = "\u{f1c7}";
/// Hi-Res Lossless gold.
const GOLD: Color = Color::Rgb(255, 180, 60);

/// Top-level draw entry, called every tick.
pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Min(8),    // main
            Constraint::Length(1), // footer / message
            Constraint::Length(3), // player bar: rounded shining block
        ])
        .split(area);

    draw_header(frame, chunks[0], app);
    draw_main(frame, chunks[1], app);
    draw_footer(frame, chunks[2], app);
    draw_player_bar(frame, chunks[3], app);

    if app.mode == Mode::Help {
        draw_help(frame, area, app);
    } else if app.mode == Mode::AudioInfo {
        draw_audio_info(frame, area, app);
    }
}

/// Append `right` flush to the right edge of `width`, after at least two
/// spaces. The right text is truncated rather than pushing the left off.
fn with_right(mut spans: Vec<Span<'static>>, right: &str, width: u16) -> Line<'static> {
    let left_w = Line::from(spans.clone()).width();
    let budget = (width as usize).saturating_sub(left_w + 2);
    let right: String = right.chars().take(budget).collect();
    let pad = (width as usize).saturating_sub(left_w + right.chars().count());
    spans.push(Span::styled(
        format!("{}{}", " ".repeat(pad), right),
        Style::default().fg(FAINT),
    ));
    Line::from(spans)
}

/// Shorten `text` to at most `max_chars`, ending with `…` when cut.
fn truncate_end(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Shrink one span's text by up to `excess` chars (end-truncated).
/// Returns the unconsumed excess.
fn shrink_span(span: &mut Span<'static>, excess: usize) -> usize {
    let cur = span.content.clone();
    let len = cur.chars().count();
    let cut = len.min(excess);
    if cut == 0 {
        return excess;
    }
    let new_text = truncate_end(&cur, len - cut);
    *span = Span::styled(new_text, span.style);
    excess - cut
}

/// Shrink spans (in the given index order) until their total width fits
/// `budget`, end-truncating each in turn.
fn shrink_spans(spans: &mut Vec<Span<'static>>, budget: usize, order: &[usize]) {
    let used = Line::from(spans.clone()).width();
    let mut excess = used.saturating_sub(budget);
    for &idx in order {
        if excess == 0 {
            break;
        }
        if let Some(span) = spans.get_mut(idx) {
            excess = shrink_span(span, excess);
        }
    }
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let mut spans: Vec<Span<'static>> = vec![Span::styled(
        "BitChord",
        Style::default().fg(FG).add_modifier(Modifier::BOLD),
    )];

    let mut tabs: Vec<(String, bool, &'static str)> = vec![
        ("Local".to_string(), app.source == Source::Local, ICON_HDD),
        (
            "YouTube".to_string(),
            app.source == Source::YouTube,
            ICON_YOUTUBE,
        ),
    ];
    for (i, addon) in app.addons.iter().enumerate() {
        tabs.push((
            addon.name.clone(),
            app.source == Source::Addon(i),
            ICON_PLUG,
        ));
    }
    for (n, (label, active, icon)) in tabs.into_iter().enumerate() {
        let key = n + 1;
        let style = if active {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FAINT)
        };
        spans.push(Span::styled("   ", Style::default()));
        spans.push(Span::styled(icon.to_string(), style));
        spans.push(Span::styled(" ", Style::default()));
        spans.push(Span::styled(format!("{key} "), Style::default().fg(FAINT)));
        spans.push(Span::styled(label, style));
    }

    if app.mode == Mode::Search {
        spans.push(Span::styled("   ", Style::default()));
        spans.push(Span::styled(
            ICON_SEARCH.to_string(),
            Style::default().fg(ACCENT),
        ));
        spans.push(Span::styled(
            format!(" / {}", app.search),
            Style::default().fg(ACCENT),
        ));
    }

    let context = match app.source {
        Source::Local => app.music_dir.clone(),
        Source::YouTube if app.yt_searching => "searching…".to_string(),
        Source::YouTube => "cached downloads + search results".to_string(),
        Source::Addon(_) if app.addon_searching => "searching…".to_string(),
        Source::Addon(_) => "addon results".to_string(),
    };
    let right = format!("{} shown · {context}", app.visible_len());
    let line = with_right(spans, &right, area.width);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_main(frame: &mut Frame, area: Rect, app: &mut App) {
    // Below 64 cols the side panel would squeeze the library; the list
    // takes the full width and the player bar still carries the state.
    if area.width < 64 {
        draw_library(frame, area, app);
        return;
    }
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(65), Constraint::Percentage(35)])
        .split(area);
    draw_library(frame, chunks[0], app);
    // A two-column gutter before the side panel; both panels share the
    // frame's left edge.
    let side = Rect {
        x: chunks[1].x + 2,
        width: chunks[1].width.saturating_sub(2),
        ..chunks[1]
    };
    draw_side(frame, side, app);
}

/// `icon Label  sub` heading line shared by the two main panels.
fn heading<'a>(icon: &str, label: &str, sub: &str) -> Line<'a> {
    let mut spans = vec![
        Span::styled(icon.to_string(), Style::default().fg(ACCENT)),
        Span::styled(" ", Style::default()),
        Span::styled(
            label.to_string(),
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
    ];
    if !sub.is_empty() {
        spans.push(Span::styled(format!("  {sub}"), Style::default().fg(FAINT)));
    }
    Line::from(spans)
}

/// Column widths for the library table, derived from the list width
/// and the widest visible detail/duration strings so the right-hand
/// columns line up on every row. Track rows are two lines: title on
/// the first, artist · album on the second, with a small cover
/// thumbnail (half-blocks) at the left of both.
struct LibCols {
    /// Thumbnail width in cells (0 when the terminal is too narrow).
    thumb_w: usize,
    /// marker + star + index + the gap after the index (thumb excluded).
    prefix_w: usize,
    star_w: usize,
    idx_w: usize,
    title_w: usize,
    detail_w: usize,
    time_w: usize,
}

fn lib_columns(width: u16, tracks: &[&crate::library::Track], app: &App) -> LibCols {
    // The List reserves 2 cols for its highlight symbol ("▸ ").
    let inner = (width as usize).saturating_sub(2);
    let idx_w = format!("{}", tracks.len().max(1)).len();
    let star_w = if tracks.iter().any(|t| app.is_favorite(t)) {
        2
    } else {
        0
    };
    let time_w = tracks
        .iter()
        .map(|t| t.duration_label().chars().count())
        .max()
        .unwrap_or(5)
        .clamp(5, 8);
    let detail_w = tracks
        .iter()
        .map(|t| t.detail.chars().count())
        .max()
        .unwrap_or(0)
        .min(28);
    let thumb_w = if inner >= 40 {
        square_thumb_w(app, 2)
    } else {
        0
    };
    // thumb + marker(2) + star + idx + gap(1) + [gap(2)+detail] + gap(1)+time
    let fixed =
        thumb_w + 2 + star_w + idx_w + 1 + usize::from(detail_w > 0) * (2 + detail_w) + 1 + time_w;
    let title_w = inner.saturating_sub(fixed).max(1);
    LibCols {
        thumb_w,
        prefix_w: 2 + star_w + idx_w + 1,
        star_w,
        idx_w,
        title_w,
        detail_w,
        time_w,
    }
}

/// Thumbnail width in cells that renders pixel-square for `rows` cell
/// rows, from the terminal's real cell size (10×20 assumed without a
/// picker). Covers are square; a fixed width would show them landscape.
fn square_thumb_w(app: &App, rows: usize) -> usize {
    let (fw, fh) = app
        .picker
        .as_ref()
        .map(|p| {
            let f = p.font_size();
            (f.width.max(1) as usize, f.height.max(1) as usize)
        })
        .unwrap_or((10, 20));
    (rows * fh / fw).max(2)
}

/// One rendered line group of the library list: a group header or a
/// track (two lines: title + artist/album, plus an expansion line
/// for the selected row).
enum LibRow {
    Header(String, usize),
    Track(usize),
}

fn on_bg(style: Style, bg: Option<Color>) -> Style {
    match bg {
        Some(c) => style.bg(c),
        None => style,
    }
}

/// Animated level bars for the playing row (▂▃▅▇▅▃…), 60 ms/frame
/// so the bounce reads smoothly at high frame rates.
fn eq_bar() -> &'static str {
    const BARS: [&str; 6] = ["▂", "▃", "▅", "▇", "▅", "▃"];
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    BARS[(ms / 60) as usize % BARS.len()]
}

/// Third line under the selected row: the metadata the two row lines
/// did not carry (format, folder, detail when it has no column).
fn expansion_text(track: &crate::library::Track, cols: &LibCols) -> String {
    let mut parts: Vec<String> = Vec::new();
    if cols.detail_w == 0 && !track.detail.is_empty() {
        parts.push(track.detail.clone());
    }
    if let Some(ext) = track.path.extension().and_then(|e| e.to_str()) {
        if !ext.is_empty() {
            parts.push(ext.to_ascii_uppercase());
        }
    }
    if matches!(track.source, TrackSource::Local) {
        if let Some(parent) = track
            .path
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
        {
            if !parent.is_empty() {
                parts.push(parent);
            }
        }
    }
    parts.join(" · ")
}

/// Whether the selected track will render an expansion line (kept in
/// sync with `expansion_text` for the row-height accounting).
fn expansion_nonempty(track: &crate::library::Track, detail_w: usize) -> bool {
    (detail_w == 0 && !track.detail.is_empty())
        || track
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| !e.is_empty())
        || (matches!(track.source, TrackSource::Local)
            && track
                .path
                .parent()
                .and_then(|p| p.file_name())
                .is_some_and(|n| !n.is_empty()))
}

/// Half-block thumbnail row: `w` cells of cell-row `row` of a
/// `rows_total`-tall miniature, box-averaged from the cover's fallback
/// grid so each cell blends its own patch instead of point-sampling
/// distant pixels. Blank spaces when the track has no (decoded) cover.
fn thumb_row(
    art: Option<&crate::art::CachedArt>,
    w: usize,
    row: usize,
    rows_total: usize,
) -> Vec<Span<'static>> {
    if w == 0 {
        return Vec::new();
    }
    let Some(art) = art else {
        return vec![Span::raw(" ".repeat(w))];
    };
    crate::art::thumb_cells(&art.fallback, w, rows_total)
        .into_iter()
        .skip(row.saturating_mul(w))
        .take(w)
        .map(|((tr, tg, tb), (br, bg, bb))| {
            Span::styled(
                "▀",
                Style::default()
                    .fg(Color::Rgb(tr, tg, tb))
                    .bg(Color::Rgb(br, bg, bb)),
            )
        })
        .collect()
}

/// Graphics-capable picker for thumbnail overlays (Kitty, Sixel or
/// iTerm2). Half-blocks — and no picker at all — keep the text-cell
/// thumbnails from [`thumb_row`].
fn overlay_picker(app: &App) -> Option<ratatui_image::picker::Picker> {
    let picker = app.picker.clone()?;
    match picker.protocol_type() {
        ratatui_image::picker::ProtocolType::Halfblocks => None,
        _ => Some(picker),
    }
}

/// One visible thumbnail slot: its cell rect plus the decoded cover to
/// draw there (`None` while the cover is still decoding).
type ThumbSlot = (
    Rect,
    Option<(crate::app::ArtKey, std::sync::Arc<crate::art::CachedArt>)>,
);

/// Protocol-image overlays for list thumbnails: each decoded cover is
/// drawn with the terminal graphics protocol at its thumb rect, at the
/// same fidelity as the now-playing art. Entries are pruned to the
/// viewport every frame; Kitty placements vanish once their
/// placeholder cells are overwritten, while Sixel rows without a cover
/// get an explicit erase so scrolled-away pixels cannot linger.
fn draw_thumb_overlays(frame: &mut Frame, app: &mut App, slots: &[ThumbSlot]) {
    let Some(picker) = overlay_picker(app) else {
        app.thumb_protocols.clear();
        app.thumb_sixels.clear();
        return;
    };
    let is_sixel = picker.protocol_type() == ratatui_image::picker::ProtocolType::Sixel;
    {
        let live: std::collections::HashSet<&crate::app::ArtKey> = slots
            .iter()
            .filter_map(|(_, s)| s.as_ref().map(|(k, _)| k))
            .collect();
        app.thumb_protocols.retain(|k, _| live.contains(k));
        app.thumb_sixels.retain(|k, _| live.contains(k));
    }
    for (rect, slot) in slots {
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        match slot {
            Some((key, cached)) => {
                if is_sixel {
                    let f = picker.font_size();
                    let tmux = picker.tmux_detected();
                    let entry = app.thumb_sixels.entry(key.clone()).or_insert_with(|| {
                        crate::art::encode_sixel(
                            &cached.image,
                            rect.width,
                            rect.height,
                            f.width,
                            f.height,
                            tmux,
                        )
                    });
                    if let Some(img) = entry.as_ref() {
                        frame.render_widget(SixelArt(img), *rect);
                    }
                } else {
                    let entry = app
                        .thumb_protocols
                        .entry(key.clone())
                        .or_insert_with(|| picker.new_resize_protocol(cached.image.clone()));
                    frame.render_stateful_widget(
                        StatefulImage::new().resize(Resize::Crop(None)),
                        *rect,
                        entry,
                    );
                }
            }
            None if is_sixel => {
                if let Some(clear) =
                    crate::art::sixel_clear(rect.width, rect.height, picker.tmux_detected())
                {
                    frame.render_widget(SixelArt(&clear), *rect);
                }
            }
            None => {}
        }
    }
}

/// Decoded cover for a track (same lookup as the side panel), but
/// only when the caller says the row is on screen — decoding is
/// queued in the background and the cache check is per-frame cheap,
/// yet there is no point warming covers nobody can see yet.
fn track_cover(track: &crate::library::Track) -> Option<std::sync::Arc<crate::art::CachedArt>> {
    let video_id = match &track.source {
        TrackSource::YouTube { video_id } => Some(video_id.as_str()),
        _ => None,
    };
    let art_url = if track.art_url.is_empty() {
        None
    } else {
        Some(track.art_url.as_str())
    };
    crate::art::art_for(&track.path, video_id, art_url)
}
fn draw_library(frame: &mut Frame, area: Rect, app: &mut App) {
    if app.catalog_level().is_some() {
        draw_catalog(frame, area, app);
        return;
    }
    let show_cols = area.height >= 7;
    let constraints: &[Constraint] = if show_cols {
        &[
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ]
    } else {
        &[Constraint::Length(1), Constraint::Min(0)]
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints.to_vec())
        .split(area);
    let (head_row, col_row, sep_row, body) = if show_cols {
        (chunks[0], Some(chunks[1]), Some(chunks[2]), chunks[3])
    } else {
        (chunks[0], None, None, chunks[1])
    };

    let tracks = app.visible_tracks();

    // -- display plan: group headers + track rows ---------------------
    // Built first so the scrollbar reservation (and therefore the list
    // width the columns are measured against) is known up front.
    let mut plan: Vec<LibRow> = Vec::new();
    if app.group_mode == crate::app::GroupMode::Flat {
        plan.extend((0..tracks.len()).map(LibRow::Track));
    } else {
        let mut order: Vec<usize> = (0..tracks.len()).collect();
        order.sort_by_key(|&i| app.group_key(tracks[i]).to_lowercase());
        let mut i = 0;
        while i < order.len() {
            let key = app.group_key(tracks[order[i]]);
            let mut j = i + 1;
            while j < order.len()
                && app.group_key(tracks[order[j]]).to_lowercase() == key.to_lowercase()
            {
                j += 1;
            }
            plan.push(LibRow::Header(key, j - i));
            plan.extend(order[i..j].iter().map(|&v| LibRow::Track(v)));
            i = j;
        }
    }
    let detail_w_est = tracks
        .iter()
        .map(|t| t.detail.chars().count())
        .max()
        .unwrap_or(0)
        .min(28);
    let heights: Vec<usize> = plan
        .iter()
        .map(|r| match r {
            LibRow::Header(_, _) => 1,
            LibRow::Track(v) => {
                2 + usize::from(*v == app.selected && expansion_nonempty(tracks[*v], detail_w_est))
            }
        })
        .collect();
    let total_lines: usize = heights.iter().sum();
    let need_scroll = total_lines > body.height as usize;
    let list_width = if need_scroll {
        body.width.saturating_sub(1)
    } else {
        body.width
    };
    let cols = lib_columns(list_width, &tracks, app);
    let item_w = (list_width as usize).saturating_sub(2); // highlight symbol

    // -- heading: counts, active filters, sort/group state ----------
    let (shown, total, secs, unknown) = app.visible_stats();
    let mut time_label = format_secs(secs);
    if unknown {
        time_label.push('+');
    }
    let mut sub = format!("  {shown}/{total} tracks · {time_label}");
    if app.fav_only {
        sub.push_str(" · ★ favorites");
    }
    if !app.search.is_empty() {
        sub.push_str(&format!(" · “{}”", app.search));
    }
    if let Some(crate::app::Drill::Album { album, .. }) = &app.drill {
        let disp = tracks
            .first()
            .map(|t| crate::app::album_key(t))
            .unwrap_or_else(|| album.clone());
        sub.push_str(&format!(" · {disp}"));
    }
    let head_spans = vec![
        Span::styled(ICON_LIST.to_string(), Style::default().fg(ACCENT)),
        Span::styled(" ", Style::default()),
        Span::styled(
            "Library".to_string(),
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
        Span::styled(sub, Style::default().fg(FAINT)),
    ];
    let sort_label = format!(
        "sort {} {} (o) · group {} (v)",
        app.sort_mode.label(),
        if app.sort_desc { "↓" } else { "↑" },
        app.group_mode.label()
    );
    let head = if area.width >= 80 {
        with_right(head_spans, &sort_label, area.width)
    } else {
        Line::from(head_spans)
    };
    frame.render_widget(Paragraph::new(head), head_row);

    // -- column headers ----------------------------------------------
    if let (Some(col_row), Some(sep_row)) = (col_row, sep_row) {
        let hstyle = Style::default().fg(FAINT).add_modifier(Modifier::BOLD);
        // Lead with the List's 2-col highlight symbol + thumbnail +
        // the 2-col marker (+ star column), so "#" sits over indices.
        let mut spans: Vec<Span<'static>> = vec![Span::styled(
            " ".repeat(2 + cols.thumb_w + 2 + cols.star_w),
            Style::default(),
        )];
        spans.push(Span::styled(format!("{:>w$}", "#", w = cols.idx_w), hstyle));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(truncate_end("TITLE", cols.title_w), hstyle));
        if cols.detail_w > 0 {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                format!("{:>w$}", "DETAIL", w = cols.detail_w),
                hstyle,
            ));
        }
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!("{:>w$}", "TIME", w = cols.time_w),
            hstyle,
        ));
        frame.render_widget(Paragraph::new(Line::from(spans)), col_row);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(list_width as usize),
                Style::default().fg(Color::Rgb(58, 58, 62)),
            ))),
            sep_row,
        );
    }

    if shown == 0 {
        let (icon, title, hint): (&str, &str, String) = if !app.search.is_empty() {
            (
                ICON_SEARCH,
                "No tracks match your search.",
                format!("“{}” — press Esc to clear the filter.", app.search),
            )
        } else if app.fav_only {
            (
                ICON_STAR,
                "No favorites in this view yet.",
                "Press l on a track to favorite it.".to_string(),
            )
        } else {
            match app.source {
                Source::Local => (
                    ICON_MUSIC,
                    "No tracks here.",
                    "Put audio files in your music dir, then press R to rescan.".to_string(),
                ),
                Source::YouTube => (
                    ICON_YOUTUBE,
                    "Nothing cached yet.",
                    "Press / and Enter to search YouTube Music.".to_string(),
                ),
                Source::Addon(_) => (
                    ICON_PLUG,
                    "No tracks yet.",
                    "Press / and Enter to search this addon.".to_string(),
                ),
            }
        };
        let lines = vec![
            Line::from(""),
            Line::from(vec![
                Span::styled(format!("  {icon} "), Style::default().fg(ACCENT)),
                Span::styled(
                    title.to_string(),
                    Style::default().fg(FG).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                format!("    {hint}"),
                Style::default().fg(MUTED),
            )),
        ];
        drop(tracks);
        app.lib_area = Some((body.x, body.y, list_width, body.height));
        app.lib_rows = Vec::new();
        app.lib_offset = 0;
        frame.render_widget(Paragraph::new(lines), body);
        return;
    }

    // -- rows ----------------------------------------------------------
    let current = app.highlight_index();
    let playing = app.is_playing();

    // Screen-line offset of each item (for the thumbnail window).
    let mut line_starts: Vec<usize> = Vec::with_capacity(plan.len());
    {
        let mut acc = 0usize;
        for h in &heights {
            line_starts.push(acc);
            acc += h;
        }
    }

    let mut items: Vec<ListItem> = Vec::with_capacity(plan.len());
    let mut row_map: Vec<Option<usize>> = Vec::with_capacity(total_lines);
    let mut selected_item: Option<usize> = None;
    // Protocol art draws over blank thumb cells when the terminal has
    // graphics; otherwise rows keep their half-block thumbnails.
    let graphics = overlay_picker(app).is_some();
    let mut thumb_slots: Vec<ThumbSlot> = Vec::new();
    for (item_idx, row) in plan.iter().enumerate() {
        match row {
            LibRow::Header(key, count) => {
                let icon = if app.group_mode == crate::app::GroupMode::Artist {
                    ICON_USER
                } else {
                    ICON_MUSIC
                };
                let left = format!("{icon} {key}");
                let right = if *count == 1 {
                    "1 track".to_string()
                } else {
                    format!("{count} tracks")
                };
                let budget = item_w.saturating_sub(right.chars().count() + 2);
                let text = truncate_end(&left, budget);
                let used = text.chars().count();
                let pad = item_w.saturating_sub(used + right.chars().count());
                let line = Line::from(vec![
                    Span::styled(
                        text,
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" ".repeat(pad), Style::default()),
                    Span::styled(right, Style::default().fg(FAINT)),
                ]);
                items.push(ListItem::new(line));
                row_map.push(None);
            }
            LibRow::Track(vidx) => {
                let t = tracks[*vidx];
                let is_current = Some(*vidx) == current;
                // Rows sit directly on the terminal background
                // (transparent); only the selection highlight paints
                // a fill, via the List's highlight style.
                let bg: Option<Color> = None;
                if *vidx == app.selected {
                    selected_item = Some(item_idx);
                }
                // Cover thumbnail: only warm/decode covers for rows
                // in last frame's viewport window.
                let line_start = line_starts[item_idx];
                let in_window = line_start >= app.lib_offset
                    && line_start < app.lib_offset + body.height as usize;
                let cover = if in_window { track_cover(t) } else { None };
                let shown = if graphics { None } else { cover.as_deref() };
                if graphics && cols.thumb_w > 0 && in_window {
                    let vis_h = (app.lib_offset + body.height as usize)
                        .saturating_sub(line_start)
                        .min(2);
                    if vis_h > 0 {
                        thumb_slots.push((
                            Rect {
                                x: body.x + 2,
                                y: body.y + (line_start - app.lib_offset) as u16,
                                width: cols.thumb_w as u16,
                                height: vis_h as u16,
                            },
                            cover
                                .clone()
                                .map(|c| ((t.path.clone(), cols.thumb_w as u16, 2), c)),
                        ));
                    }
                }

                let marker = if is_current {
                    if playing {
                        format!("{} ", eq_bar())
                    } else {
                        format!("{ICON_PAUSE} ")
                    }
                } else {
                    "  ".to_string()
                };
                let marker_style = if is_current && playing {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(FAINT)
                };
                let title_style = if is_current {
                    Style::default().fg(FG).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(FG)
                };
                let artist = if t.artist.trim().is_empty() {
                    "Unknown artist"
                } else {
                    t.artist.as_str()
                };

                // Line 1: thumb + marker + index + title + detail + time.
                let mut spans: Vec<Span<'static>> = thumb_row(shown, cols.thumb_w, 0, 2);
                spans.push(Span::styled(marker, on_bg(marker_style, bg)));
                if cols.star_w > 0 {
                    let (star, sstyle) = if app.is_favorite(t) {
                        (format!("{ICON_STAR} "), Style::default().fg(GOLD))
                    } else {
                        ("  ".to_string(), Style::default())
                    };
                    spans.push(Span::styled(star, on_bg(sstyle, bg)));
                }
                spans.push(Span::styled(
                    format!("{:>w$}", vidx + 1, w = cols.idx_w),
                    on_bg(Style::default().fg(FAINT), bg),
                ));
                spans.push(Span::styled(" ".to_string(), on_bg(Style::default(), bg)));
                spans.push(Span::styled(
                    truncate_end(&t.title, cols.title_w),
                    on_bg(title_style, bg),
                ));
                if cols.detail_w > 0 {
                    spans.push(Span::styled("  ".to_string(), on_bg(Style::default(), bg)));
                    let dstyle = if t.detail.contains("HI-RES") {
                        Style::default().fg(GOLD)
                    } else if t.detail.contains("LOSSLESS") {
                        Style::default().fg(ACCENT)
                    } else {
                        Style::default().fg(FAINT)
                    };
                    let detail = truncate_end(&t.detail, cols.detail_w);
                    let dpad = cols.detail_w.saturating_sub(detail.chars().count());
                    if dpad > 0 {
                        spans.push(Span::styled(" ".repeat(dpad), on_bg(Style::default(), bg)));
                    }
                    spans.push(Span::styled(detail, on_bg(dstyle, bg)));
                }
                spans.push(Span::styled(" ".to_string(), on_bg(Style::default(), bg)));
                let dur = t.duration_label();
                let tpad = cols.time_w.saturating_sub(dur.chars().count());
                if tpad > 0 {
                    spans.push(Span::styled(" ".repeat(tpad), on_bg(Style::default(), bg)));
                }
                let dur_style = if is_current {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(FAINT)
                };
                spans.push(Span::styled(dur, on_bg(dur_style, bg)));
                // Fill to the item width so the selection highlight
                // background runs edge to edge.
                let used = Line::from(spans.clone()).width();
                if used < item_w {
                    spans.push(Span::styled(
                        " ".repeat(item_w - used),
                        on_bg(Style::default(), bg),
                    ));
                }
                let mut lines = vec![Line::from(spans)];
                row_map.push(Some(*vidx));

                // Line 2: thumb + artist · album.
                let indent_w = cols.thumb_w + cols.prefix_w;
                let avail2 = item_w.saturating_sub(indent_w);
                let mut spans2: Vec<Span<'static>> = thumb_row(shown, cols.thumb_w, 1, 2);
                spans2.push(Span::styled(
                    " ".repeat(cols.prefix_w),
                    on_bg(Style::default(), bg),
                ));
                let artist_text = truncate_end(artist, avail2);
                let rem = avail2.saturating_sub(artist_text.chars().count());
                spans2.push(Span::styled(
                    artist_text,
                    on_bg(Style::default().fg(MUTED), bg),
                ));
                let album = t.album.trim();
                if rem > 3 && !album.is_empty() {
                    spans2.push(Span::styled(
                        " · ".to_string(),
                        on_bg(Style::default().fg(FAINT), bg),
                    ));
                    spans2.push(Span::styled(
                        truncate_end(album, rem - 3),
                        on_bg(Style::default().fg(FAINT), bg),
                    ));
                }
                lines.push(Line::from(spans2));
                row_map.push(Some(*vidx));

                // Line 3 (selected only): expansion metadata.
                if *vidx == app.selected {
                    let extra = expansion_text(t, &cols);
                    if !extra.is_empty() {
                        let budget = item_w.saturating_sub(indent_w + 2);
                        let text = truncate_end(&extra, budget);
                        let mut spans3: Vec<Span<'static>> = thumb_row(None, cols.thumb_w, 0, 2);
                        spans3.push(Span::styled(
                            " ".repeat(cols.prefix_w),
                            on_bg(Style::default(), bg),
                        ));
                        spans3.push(Span::styled("└ ", on_bg(Style::default().fg(ACCENT), bg)));
                        spans3.push(Span::styled(text, on_bg(Style::default().fg(FAINT), bg)));
                        lines.push(Line::from(spans3));
                        row_map.push(Some(*vidx));
                    }
                }
                items.push(ListItem::new(lines));
            }
        }
    }

    drop(tracks);
    app.lib_area = Some((body.x, body.y, list_width, body.height));
    app.lib_rows = row_map;

    let list = Rect {
        width: list_width,
        ..body
    };
    let widget = List::new(items)
        .highlight_style(
            Style::default()
                .bg(SELECTED_BG)
                .fg(FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");
    let mut state = ListState::default();
    state.select(selected_item.or(Some(0)));
    frame.render_stateful_widget(widget, list, &mut state);
    let first_item = state.offset();
    app.lib_offset = heights.iter().take(first_item).sum();

    if need_scroll {
        let bar_area = Rect {
            x: body.x + body.width.saturating_sub(1),
            y: body.y,
            width: 1,
            height: body.height,
        };
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("█")
            .track_symbol(Some("│"))
            .begin_symbol(None)
            .end_symbol(None)
            .thumb_style(Style::default().fg(ACCENT))
            .track_style(Style::default().fg(Color::Rgb(58, 58, 62)));
        let mut sb_state = ScrollbarState::new(total_lines)
            .viewport_content_length(body.height as usize)
            .position(app.lib_offset);
        frame.render_stateful_widget(scrollbar, bar_area, &mut sb_state);
    }
    draw_thumb_overlays(frame, app, &thumb_slots);
}

/// Catalog listing (albums / artists): big cover thumbnails, counts
/// and durations per entry. Enter drills in; Esc backs out (handled
/// in the keymap via `App::catalog_back`).
fn draw_catalog(frame: &mut Frame, area: Rect, app: &mut App) {
    use crate::app::{CatalogKind, Drill};
    let kind = app.catalog_level().expect("catalog level");
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    let (head_row, body) = (chunks[0], chunks[1]);

    let entries = app.catalog_entries();
    let total_tracks: usize = entries.iter().map(|e| e.track_indices.len()).sum();
    let (icon, label) = match kind {
        CatalogKind::Albums => (ICON_MUSIC, "Albums"),
        CatalogKind::Artists => (ICON_USER, "Artists"),
    };
    let mut sub = format!("  {} entries · {total_tracks} tracks", entries.len());
    if let Some(Drill::ArtistAlbums { artist, .. }) = &app.drill {
        sub.push_str(&format!(" · {artist}"));
    }
    if !app.search.is_empty() {
        sub.push_str(&format!(" · “{}”", app.search));
    }
    let head_spans = vec![
        Span::styled(icon.to_string(), Style::default().fg(ACCENT)),
        Span::styled(" ", Style::default()),
        Span::styled(
            label.to_string(),
            Style::default().fg(FG).add_modifier(Modifier::BOLD),
        ),
        Span::styled(sub, Style::default().fg(FAINT)),
    ];
    let sort_label = format!(
        "sort {} {} (o) · Enter open · Esc back",
        app.sort_mode.label(),
        if app.sort_desc { "↓" } else { "↑" }
    );
    let head = if area.width >= 80 {
        with_right(head_spans, &sort_label, area.width)
    } else {
        Line::from(head_spans)
    };
    frame.render_widget(Paragraph::new(head), head_row);

    const THUMB_H: usize = 3;
    let thumb_w: usize = square_thumb_w(app, THUMB_H);
    let total_lines = entries.len() * THUMB_H;
    let need_scroll = total_lines > body.height as usize;
    let list_width = if need_scroll {
        body.width.saturating_sub(1)
    } else {
        body.width
    };
    let item_w = (list_width as usize).saturating_sub(2);

    if entries.is_empty() {
        let hint = if !app.search.is_empty() {
            format!("“{}” — press Esc to clear the filter.", app.search)
        } else {
            "Press Enter on YouTube/addons to search, or R to rescan.".to_string()
        };
        let lines = vec![
            Line::from(""),
            Line::from(vec![
                Span::styled(format!("  {icon} "), Style::default().fg(ACCENT)),
                Span::styled(
                    "Nothing here yet.".to_string(),
                    Style::default().fg(FG).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                format!("    {hint}"),
                Style::default().fg(MUTED),
            )),
        ];
        app.lib_area = Some((body.x, body.y, list_width, body.height));
        app.lib_rows = Vec::new();
        app.lib_offset = 0;
        frame.render_widget(Paragraph::new(lines), body);
        return;
    }

    let playing = app.is_playing();
    let mut items: Vec<ListItem> = Vec::with_capacity(entries.len());
    let mut row_map: Vec<Option<usize>> = Vec::with_capacity(total_lines);
    // Protocol art draws over blank thumb cells when the terminal has
    // graphics; otherwise entries keep their half-block thumbnails.
    let graphics = overlay_picker(app).is_some();
    let mut thumb_slots: Vec<ThumbSlot> = Vec::new();
    for (eidx, e) in entries.iter().enumerate() {
        let line_start = eidx * THUMB_H;
        let in_window =
            line_start >= app.lib_offset && line_start < app.lib_offset + body.height as usize;
        // First track of the entry that has decoded art.
        let cover: Option<(std::path::PathBuf, std::sync::Arc<crate::art::CachedArt>)> =
            if in_window {
                e.track_indices.iter().find_map(|&i| {
                    app.track_at(i)
                        .and_then(|t| track_cover(t).map(|c| (t.path.clone(), c)))
                })
            } else {
                None
            };
        let shown = if graphics {
            None
        } else {
            cover.as_ref().map(|(_, c)| c.as_ref())
        };
        if graphics && in_window {
            let vis_h = (app.lib_offset + body.height as usize)
                .saturating_sub(line_start)
                .min(THUMB_H);
            if vis_h > 0 {
                thumb_slots.push((
                    Rect {
                        x: body.x + 2,
                        y: body.y + (line_start - app.lib_offset) as u16,
                        width: thumb_w as u16,
                        height: vis_h as u16,
                    },
                    cover
                        .clone()
                        .map(|(p, c)| ((p, thumb_w as u16, THUMB_H as u16), c)),
                ));
            }
        }
        let dur_label = {
            let mut s = format_secs(e.total_secs);
            if e.unknown_dur {
                s.push('+');
            }
            s
        };
        let count_label = if e.track_indices.len() == 1 {
            "1 track".to_string()
        } else {
            format!("{} tracks", e.track_indices.len())
        };
        let text_w = item_w.saturating_sub(thumb_w + 1);
        let marker_w = 3usize; // eq/pause icon or spaces + gap

        // Line 1: thumb + marker + title (duration right-aligned).
        let mut l1: Vec<Span<'static>> = thumb_row(shown, thumb_w, 0, THUMB_H);
        l1.push(Span::raw(" "));
        let (marker, mstyle) = if e.contains_current {
            if playing {
                (
                    format!("{} ", eq_bar()),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                )
            } else {
                (format!("{ICON_PAUSE} "), Style::default().fg(FAINT))
            }
        } else {
            ("  ".to_string(), Style::default())
        };
        let _ = marker_w;
        l1.push(Span::styled(marker, mstyle));
        let title_style = if e.contains_current {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FG).add_modifier(Modifier::BOLD)
        };
        let dur_w = dur_label.chars().count();
        let t_budget = text_w.saturating_sub(2 + dur_w + 1);
        let title = truncate_end(&e.title, t_budget);
        let t_used = title.chars().count();
        l1.push(Span::styled(title, title_style));
        let pad = text_w.saturating_sub(2 + t_used + dur_w);
        l1.push(Span::raw(" ".repeat(pad)));
        l1.push(Span::styled(dur_label.clone(), Style::default().fg(FAINT)));

        // Line 2: thumb + subtitle.
        let mut l2: Vec<Span<'static>> = thumb_row(shown, thumb_w, 1, THUMB_H);
        l2.push(Span::raw(" "));
        l2.push(Span::raw("  "));
        l2.push(Span::styled(
            truncate_end(&e.subtitle, text_w.saturating_sub(2)),
            Style::default().fg(MUTED),
        ));

        // Line 3: thumb + counts · duration · favorites.
        let mut l3: Vec<Span<'static>> = thumb_row(shown, thumb_w, 2, THUMB_H);
        l3.push(Span::raw(" "));
        l3.push(Span::raw("  "));
        let mut meta = format!("{count_label} · {dur_label}");
        if e.fav_count > 0 {
            meta.push_str(&format!(" · ★ {}", e.fav_count));
        }
        l3.push(Span::styled(
            truncate_end(&meta, text_w.saturating_sub(2)),
            Style::default().fg(FAINT),
        ));

        items.push(ListItem::new(vec![
            Line::from(l1),
            Line::from(l2),
            Line::from(l3),
        ]));
        row_map.extend([Some(eidx); THUMB_H]);
    }

    app.lib_area = Some((body.x, body.y, list_width, body.height));
    app.lib_rows = row_map;

    let list = Rect {
        width: list_width,
        ..body
    };
    let widget = List::new(items)
        .highlight_style(
            Style::default()
                .bg(SELECTED_BG)
                .fg(FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");
    let mut state = ListState::default();
    let sel = app.catalog_selected.min(entries.len() - 1);
    state.select(Some(sel));
    frame.render_stateful_widget(widget, list, &mut state);
    app.lib_offset = state.offset() * THUMB_H;

    if need_scroll {
        let bar_area = Rect {
            x: body.x + body.width.saturating_sub(1),
            y: body.y,
            width: 1,
            height: body.height,
        };
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("█")
            .track_symbol(Some("│"))
            .begin_symbol(None)
            .end_symbol(None)
            .thumb_style(Style::default().fg(ACCENT))
            .track_style(Style::default().fg(Color::Rgb(58, 58, 62)));
        let mut sb_state = ScrollbarState::new(total_lines)
            .viewport_content_length(body.height as usize)
            .position(app.lib_offset);
        frame.render_stateful_widget(scrollbar, bar_area, &mut sb_state);
    }
    draw_thumb_overlays(frame, app, &thumb_slots);
}
fn section_label(icon: &str, text: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(icon.to_string(), Style::default().fg(ACCENT)),
        Span::styled(" ", Style::default()),
        Span::styled(
            text.to_string(),
            Style::default().fg(FAINT).add_modifier(Modifier::BOLD),
        ),
    ])
}

/// Placeholder sleeve shown while a cover loads or when a track has none.
fn placeholder_lines(cols: usize, rows: usize) -> Vec<Line<'static>> {
    (0..rows)
        .map(|r| {
            let sleeve = Style::default().bg(SELECTED_BG);
            if r == rows / 2 && cols > 0 {
                let left = (cols - 1) / 2;
                let right = cols - left - 1;
                Line::from(vec![
                    Span::styled(" ".repeat(left), sleeve),
                    Span::styled(
                        ICON_IMAGE.to_string(),
                        Style::default().fg(ACCENT).bg(SELECTED_BG),
                    ),
                    Span::styled(" ".repeat(right), sleeve),
                ])
            } else {
                Line::from(Span::styled(" ".repeat(cols), sleeve))
            }
        })
        .collect()
}

/// Hand-rendered half-block grid for when no graphics picker is available.
fn fallback_lines(art: &crate::art::ArtImage, max_cols: usize) -> Vec<Line<'static>> {
    let cols = art.cols.min(max_cols);
    (0..art.rows)
        .map(|r| {
            let spans: Vec<Span<'static>> = (0..cols)
                .map(|x| {
                    let (tr, tg, tb) = art.pixel(x, r * 2);
                    let (br, bg, bb) = art.pixel(x, r * 2 + 1);
                    Span::styled(
                        "▀",
                        Style::default()
                            .fg(Color::Rgb(tr, tg, tb))
                            .bg(Color::Rgb(br, bg, bb)),
                    )
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

/// Widget placing a hand-encoded Sixel image: the payload lives in the
/// first cell (forced width 1), the covered cells are skipped so the
/// buffer diff does not draw text over the image.
struct SixelArt<'a>(&'a crate::art::SixelImage);

impl ratatui::widgets::Widget for SixelArt<'_> {
    fn render(self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        let w = area.width.min(self.0.cols);
        let h = area.height.min(self.0.rows);
        if w == 0 || h == 0 {
            return;
        }
        if let Some(cell) = buf.cell_mut((area.x, area.y)) {
            cell.set_symbol(&self.0.data).set_diff_option(
                ratatui::buffer::CellDiffOption::ForcedWidth(std::num::NonZeroU16::new(1).unwrap()),
            );
        }
        for y in area.y..area.y + h {
            for x in area.x..area.x + w {
                if x == area.x && y == area.y {
                    continue;
                }
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_diff_option(ratatui::buffer::CellDiffOption::Skip);
                }
            }
        }
    }
}

/// Draw album art into `area`: the detected graphics protocol (Kitty,
/// Sixel, iTerm2, or aspect-correct half-blocks) when a picker exists,
/// the fallback grid without one, and a placeholder sleeve while the
/// cover is still decoding.
fn draw_art(frame: &mut Frame, area: Rect, app: &mut App, track: &crate::library::Track) {
    let video_id = match &track.source {
        TrackSource::YouTube { video_id } => Some(video_id.as_str()),
        _ => None,
    };
    let art_url = if track.art_url.is_empty() {
        None
    } else {
        Some(track.art_url.as_str())
    };
    let cached = crate::art::art_for(&track.path, video_id, art_url);
    let key = (track.path.clone(), area.width, area.height);

    // Kitty images float above the text layer, so drop the previous
    // track's image explicitly; other protocols are overwritten with
    // the cells drawn over them.
    let stale_track = matches!(&app.art_protocol, Some((k, _)) if k.0 != track.path);
    if stale_track {
        let kitty = matches!(
            app.art_protocol.as_ref().map(|(_, p)| p.protocol_type()),
            Some(StatefulProtocolType::Kitty(_))
        );
        if kitty {
            // Frame no longer exposes the backend; flag it for the
            // terminal loop to flush after this draw.
            app.kitty_clear_pending = true;
        }
        app.art_protocol = None;
    }
    if matches!(&app.art_sixel, Some((k, _)) if k.0 != track.path) {
        app.art_sixel = None;
    }

    // Resize debounce: a different track rebuilds immediately; a new
    // size waits until stable for 150 ms (protocol widgets still adapt
    // to the current area meanwhile, so nothing goes stale-looking).
    let active_key: Option<crate::app::ArtKey> = app
        .art_sixel
        .as_ref()
        .map(|(k, _)| k.clone())
        .or_else(|| app.art_protocol.as_ref().map(|(k, _)| k.clone()));
    let rebuild = if active_key.as_ref() == Some(&key) {
        app.art_pending = None;
        false
    } else if active_key.as_ref().map_or(true, |k| k.0 != track.path) {
        app.art_pending = None;
        true
    } else {
        let now = std::time::Instant::now();
        let ready = matches!(&app.art_pending, Some((k, t)) if *k == key && now.duration_since(*t) >= std::time::Duration::from_millis(150));
        if ready {
            app.art_pending = None;
        } else if !matches!(&app.art_pending, Some((k, _)) if *k == key) {
            app.art_pending = Some((key.clone(), now));
        }
        ready
    };

    // Crop (not Fit) so the cover always fills the square box: no
    // pillarbox bars on the sides of square art or 4:3 thumbnails.
    if let (Some(picker), Some(cached)) = (app.picker.clone(), cached.clone()) {
        if picker.protocol_type() == ratatui_image::picker::ProtocolType::Sixel {
            // Hand-encoded Sixel (own crop+encode; see art::encode_sixel).
            let needs = rebuild;
            if needs {
                let f = picker.font_size();
                let encoded = crate::art::encode_sixel(
                    &cached.image,
                    area.width,
                    area.height,
                    f.width,
                    f.height,
                    picker.tmux_detected(),
                );
                app.art_sixel = Some((key, encoded));
            }
            if let Some((_, Some(img))) = &app.art_sixel {
                frame.render_widget(SixelArt(img), area);
                return;
            }
        } else {
            let needs = rebuild;
            if needs {
                app.art_protocol = Some((key, picker.new_resize_protocol(cached.image.clone())));
            }
            if let Some((_, proto)) = &mut app.art_protocol {
                frame.render_stateful_widget(
                    StatefulImage::new().resize(Resize::Crop(None)),
                    area,
                    proto,
                );
            }
            return;
        }
    }

    let lines = if app.picker.is_none() {
        match &cached {
            Some(cached) => fallback_lines(&cached.fallback, area.width as usize),
            None => placeholder_lines(area.width as usize, area.height as usize),
        }
    } else {
        placeholder_lines(area.width as usize, area.height as usize)
    };
    frame.render_widget(Paragraph::new(lines), area);
}

/// Art block size: a pixel-square box within the panel body, using the
/// terminal's real cell dimensions from the picker (10×20 assumed when
/// no picker exists). Rows are capped so the text stack below keeps its
/// room. Returns `(cols, rows)`; `(0, 0)` when art should not show.
fn art_box(body_w: u16, body_h: u16, font_w: u16, font_h: u16) -> (u16, u16) {
    if body_h < 16 || body_w < 8 {
        return (0, 0);
    }
    let (fw, fh) = (font_w.max(1) as u32, font_h.max(1) as u32);
    // Reserve: Details heading is outside `body`; inside it the label,
    // spacer and the compact text stack (title…session) need ~11 rows.
    let max_rows = (body_h - 11) as u32;
    let mut cols = (body_w as u32).min(48);
    let mut rows = (cols * fw + fh / 2) / fh;
    if rows > max_rows {
        rows = max_rows;
        cols = ((rows * fh) / fw).min(body_w as u32);
    }
    if rows >= 4 && cols >= 8 {
        (cols as u16, rows as u16)
    } else {
        (0, 0)
    }
}

fn draw_side(frame: &mut Frame, area: Rect, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    frame.render_widget(Paragraph::new(heading(ICON_INFO, "Details", "")), chunks[0]);
    let body = chunks[1];

    // Layout: NOW PLAYING label, pixel-square art block, then text.
    let current = app.current_track().cloned();
    let (font_w, font_h) = app
        .picker
        .as_ref()
        .map(|p| {
            let f = p.font_size();
            (f.width, f.height)
        })
        .unwrap_or((10, 20));
    let (art_w, art_h) = if current.is_some() {
        art_box(body.width, body.height, font_w, font_h)
    } else {
        (0, 0)
    };
    let label_rect = Rect { height: 1, ..body };
    let art_rect = Rect {
        x: body.x,
        y: body.y + 1,
        width: art_w,
        height: art_h,
    };
    let spacer = if art_h > 0 { 1 } else { 0 };
    let text_rect = Rect {
        y: body.y + 1 + art_h + spacer,
        height: body.height.saturating_sub(1 + art_h + spacer),
        ..body
    };

    frame.render_widget(
        Paragraph::new(section_label(ICON_MUSIC, "NOW PLAYING")),
        label_rect,
    );
    if art_h > 0 {
        if let Some(t) = &current {
            draw_art(frame, art_rect, app, t);
        }
    }

    let mut lines: Vec<Line> = Vec::new();
    match &current {
        Some(t) => {
            // Quality badge directly under the art, above the title.
            if let Some((tier, label)) = app.quality_badge() {
                let (icon, color) = match tier {
                    crate::app::QualityTier::HiResLossless => (ICON_HD, GOLD),
                    crate::app::QualityTier::Lossless => (ICON_SD, ACCENT),
                    crate::app::QualityTier::Lossy => (ICON_FILE_AUDIO, MUTED),
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        icon.to_string(),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" "),
                    Span::styled(
                        label,
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                ]));
            }
            lines.push(Line::from(Span::styled(
                t.title.clone(),
                Style::default().fg(FG).add_modifier(Modifier::BOLD),
            )));
            if !t.artist.is_empty() {
                lines.push(Line::from(Span::styled(
                    t.artist.clone(),
                    Style::default().fg(MUTED),
                )));
            }
            if !t.album.is_empty() {
                lines.push(Line::from(Span::styled(
                    t.album.clone(),
                    Style::default().fg(FAINT),
                )));
            }
            if !t.detail.is_empty() {
                lines.push(Line::from(Span::styled(
                    t.detail.clone(),
                    Style::default().fg(FAINT),
                )));
            }
        }
        None => {
            lines.push(Line::from(Span::styled(
                "Nothing playing.",
                Style::default().fg(FAINT),
            )));
            lines.push(Line::from(Span::styled(
                "Enter plays the highlighted track.",
                Style::default().fg(MUTED),
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(section_label(ICON_GEAR, "SESSION"));
    // Compact session: two lines instead of five rows, leaving vertical
    // room for the art above.
    let shuffle = if app.shuffle { "on" } else { "off" };
    let vol_pct = (app.player.volume() * 100.0).round() as i32;
    let vol_icon = if vol_pct > 0 {
        ICON_VOLUME
    } else {
        ICON_VOLUME_OFF
    };
    let proto_name = match app.picker.as_ref().map(|p| p.protocol_type()) {
        Some(ratatui_image::picker::ProtocolType::Kitty) => "kitty",
        Some(ratatui_image::picker::ProtocolType::Sixel) => "sixel",
        Some(ratatui_image::picker::ProtocolType::Iterm2) => "iterm2",
        _ => "halfblocks",
    };
    lines.push(Line::from(vec![
        Span::styled("source  ", Style::default().fg(FAINT)),
        Span::styled(
            format!(
                "{} · {} · {proto_name}",
                app.source_label(),
                app.player.out_label()
            ),
            Style::default().fg(MUTED),
        ),
    ]));
    if let Some(next) = app.up_next_title() {
        lines.push(Line::from(vec![
            Span::styled(format!("{ICON_NEXT} next  "), Style::default().fg(FAINT)),
            Span::styled(next, Style::default().fg(MUTED)),
        ]));
    }
    lines.push(Line::from(vec![
        Span::styled(
            format!("{vol_icon} {vol_pct}%   "),
            Style::default().fg(MUTED),
        ),
        Span::styled(
            format!("shuffle {shuffle} · repeat {}", app.repeat.label()),
            Style::default().fg(MUTED),
        ),
    ]));

    // Download progress lives here; the footer message is transient.
    if let Some(status) = &app.dl_status {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            status.clone(),
            Style::default().fg(WARN),
        )));
    }
    if !app.player.has_output() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "silent mode: no audio device",
            Style::default().fg(WARN),
        )));
    }

    let panel = Paragraph::new(lines).wrap(Wrap { trim: true });
    frame.render_widget(panel, text_rect);
}

/// Per-character shiny sweep for the player-bar title: a bright window
/// travels along the text (agentic-assistant style), tinting nearby
/// glyphs cyan and the rest grey. Static accent when not animating.
/// Accent cyan as RGB (the named colour cannot be interpolated).
const ACCENT_RGB: (u8, u8, u8) = (0, 200, 200);
const WHITE_RGB: (u8, u8, u8) = (255, 255, 255);
const GRAY_RGB: (u8, u8, u8) = (118, 118, 118);

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> Color {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * t).round() as u8;
    Color::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// Gaussian falloff of a shine centred at fractional `pos`:
/// 1.0 at the centre, fading to ~0 a few units away. Fractional
/// positions (advanced every frame) are what make the sweep look
/// smooth at 120 fps instead of stepping cell to cell.
fn shine_glow(at: f64, pos: f64, sigma: f64) -> f64 {
    let d = at - pos;
    (-(d * d) / (2.0 * sigma * sigma)).exp()
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

fn shiny_spans(text: &str, animate: bool) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    if !animate {
        return vec![Span::styled(
            text.to_string(),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )];
    }
    // One char-length every ~50 ms: at 120 fps the highlight drifts
    // ~1 cell every 6 frames with a soft grey → cyan → white gradient.
    let pos = (now_ms() / 50.0) % (chars.len() as f64 + 24.0);
    chars
        .iter()
        .enumerate()
        .map(|(i, ch)| {
            let g = shine_glow(i as f64, pos, 2.4);
            let color = if g < 0.5 {
                lerp_rgb(GRAY_RGB, ACCENT_RGB, g * 2.0)
            } else {
                lerp_rgb(ACCENT_RGB, WHITE_RGB, (g - 0.5) * 2.0)
            };
            Span::styled(
                ch.to_string(),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            )
        })
        .collect()
}

/// Visual state of the progress track (see [`progress_cells`]).
#[derive(Debug, PartialEq, Clone, Copy)]
enum BarMode {
    Playing,
    Paused,
    Buffering,
    Idle,
}

/// Progress-track cells for a given inner width. The played part is a
/// thick accent line with a smooth shine sweep gliding over it;
/// everything past the playhead stays the thin, dim track. The sweep is
/// clipped to the filled span, so the highlight never runs ahead of the
/// music. `now` is milliseconds on the animation clock.
fn progress_cells(cells: usize, ratio: Option<f64>, mode: BarMode, now: f64) -> Vec<Span<'static>> {
    let filled_f = ratio
        .map(|r| r * cells as f64)
        .unwrap_or(0.0)
        .clamp(0.0, cells as f64);
    let filled = filled_f.round() as usize;
    // Repeat the sweep every one-and-a-bit fills, decaying in and out,
    // so short fills still shimmer and long ones get a slow glint.
    // Same pace as the title shine: one cell every ~50 ms.
    let sweep = (now / 50.0) % (filled_f.max(1.0) + 8.0);
    let mut spans = Vec::with_capacity(cells);
    for i in 0..cells {
        let is_filled = (i as f64) < filled_f;
        let (ch, style) = match mode {
            BarMode::Paused if filled > 0 && i == filled - 1 => (
                '━',
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            BarMode::Playing if is_filled => {
                let g = shine_glow(i as f64 + 0.5, sweep, 3.2);
                if g > 0.04 {
                    (
                        '━',
                        Style::default().fg(lerp_rgb(ACCENT_RGB, WHITE_RGB, g.powf(1.4))),
                    )
                } else {
                    (
                        '━',
                        Style::default().fg(Color::Rgb(ACCENT_RGB.0, ACCENT_RGB.1, ACCENT_RGB.2)),
                    )
                }
            }
            _ if is_filled => ('━', Style::default().fg(ACCENT)),
            _ => ('─', Style::default().fg(FAINT)),
        };
        spans.push(Span::styled(ch.to_string(), style));
    }
    spans
}

fn draw_player_bar(frame: &mut Frame, area: Rect, app: &mut App) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    // Mouse-seek geometry (set for the standard 3-row bar below).
    app.bar_track = None;

    let (title, artist, glyph, glyph_style, ratio, mode): (
        String,
        String,
        String,
        Style,
        Option<f64>,
        BarMode,
    ) = if app.is_buffering() {
        let t = app.pending_track().expect("pending while buffering");
        (
            t.title.clone(),
            t.artist.clone(),
            format!("{ICON_MUSIC} "),
            Style::default().fg(ACCENT),
            None,
            BarMode::Buffering,
        )
    } else if let Some(t) = app.current_track() {
        let paused = app.player.paused();
        (
            t.title.clone(),
            t.artist.clone(),
            if paused {
                format!("{ICON_PAUSE} ")
            } else {
                format!("{ICON_PLAY} ")
            },
            if paused {
                Style::default().fg(FAINT)
            } else {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            },
            Some(app.progress().unwrap_or(0.0).clamp(0.0, 1.0)),
            if paused {
                BarMode::Paused
            } else {
                BarMode::Playing
            },
        )
    } else {
        (
            "Nothing playing".to_string(),
            String::new(),
            String::new(),
            Style::default().fg(FAINT),
            Some(0.0),
            BarMode::Idle,
        )
    };

    let width = area.width as usize;
    let animate = matches!(mode, BarMode::Playing | BarMode::Buffering);

    // Bottom-row segments: state icons on the wide end, volume, time
    // last. Buffering shows its status text instead of the time.
    let mut left_segs: Vec<(String, Style)> = Vec::new();
    let mut right_segs: Vec<(String, Style)> = Vec::new();
    match mode {
        BarMode::Buffering => {
            let status = app
                .dl_status
                .clone()
                .unwrap_or_else(|| "buffering…".to_string());
            left_segs.push((status, Style::default().fg(WARN)));
        }
        _ => {
            let time = if mode == BarMode::Idle {
                "0:00 / --:--".to_string()
            } else {
                format!(
                    "{} / {}",
                    format_secs(app.position_secs()),
                    app.current_track()
                        .map(|t| t.duration_label())
                        .unwrap_or_else(|| "--:--".to_string())
                )
            };
            left_segs.push((time, Style::default().fg(MUTED)));
            if width >= 56 {
                if app.shuffle {
                    left_segs.push((ICON_SHUFFLE.to_string(), Style::default().fg(ACCENT)));
                }
                if app.repeat != crate::app::RepeatMode::Off {
                    let label = if app.repeat == crate::app::RepeatMode::One {
                        format!("{ICON_REPEAT}1")
                    } else {
                        ICON_REPEAT.to_string()
                    };
                    left_segs.push((label, Style::default().fg(ACCENT)));
                }
            }
            if width >= 72 && mode != BarMode::Idle {
                let pct = (app.player.volume() * 100.0).round() as i32;
                let icon = if pct > 0 {
                    ICON_VOLUME
                } else {
                    ICON_VOLUME_OFF
                };
                right_segs.push((format!("{icon} {pct}%"), Style::default().fg(MUTED)));
            }
        }
    }
    let segs_w = |segs: &[(String, Style)]| -> usize {
        segs.iter().map(|(s, _)| s.chars().count()).sum::<usize>() + segs.len().saturating_sub(1)
    };
    let join_segs = |segs: &[(String, Style)]| -> Vec<Span<'static>> {
        let mut out = Vec::new();
        for (i, (text, style)) in segs.iter().enumerate() {
            if i > 0 {
                out.push(Span::raw(" "));
            }
            out.push(Span::styled(text.clone(), *style));
        }
        out
    };

    // Progress cells for the available inner width.
    let bar_cells = |cells: usize| progress_cells(cells, ratio, mode, now_ms());

    // Truncated (title, artist) pair fitting `budget` cells: artist
    // shrinks first, then the title, both end-truncated with `…`.
    let fit_title = |budget: usize| -> (String, String) {
        let artist_span = if artist.is_empty() {
            Span::raw("")
        } else {
            Span::styled(format!(" — {artist}"), Style::default().fg(MUTED))
        };
        let mut pair = vec![Span::styled(title.clone(), Style::default()), artist_span];
        shrink_spans(&mut pair, budget, &[1, 0]);
        (pair[0].content.to_string(), pair[1].content.to_string())
    };

    let border = Style::default().fg(FAINT);
    let row = |y: u16| Rect {
        y,
        height: 1,
        ..area
    };

    if area.height == 1 {
        // Squeezed: single line — icon, shiny title, time flush right.
        let time_w = segs_w(&left_segs)
            + segs_w(&right_segs)
            + usize::from(!left_segs.is_empty() && !right_segs.is_empty());
        let budget = width.saturating_sub(glyph.chars().count() + time_w + 2);
        let (t, a) = fit_title(budget);
        let mut spans = vec![Span::styled(glyph, glyph_style)];
        spans.extend(shiny_spans(&t, animate));
        if !a.is_empty() {
            spans.push(Span::styled(a, Style::default().fg(MUTED)));
        }
        spans.push(Span::raw(" "));
        spans.extend(join_segs(&left_segs));
        if !right_segs.is_empty() {
            spans.push(Span::raw(" "));
            spans.extend(join_segs(&right_segs));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    // Top border: ╭─ {icon} {shiny title}{artist} ─────╮
    let prefix = 3usize; // "╭─ "
    let icon_w = glyph.chars().count();
    let (t, a) = fit_title(width.saturating_sub(prefix + icon_w + 2));
    let mut top: Vec<Span<'static>> = vec![
        Span::styled("╭─ ".to_string(), border),
        Span::styled(glyph.clone(), glyph_style),
    ];
    top.extend(shiny_spans(&t, animate));
    if !a.is_empty() {
        top.push(Span::styled(a.clone(), Style::default().fg(MUTED)));
    }
    let used = prefix + icon_w + t.chars().count() + a.chars().count();
    let fill = width.saturating_sub(used + 1).max(1);
    top.push(Span::styled("─".repeat(fill), border));
    top.push(Span::styled("╮".to_string(), border));
    frame.render_widget(Paragraph::new(Line::from(top)), row(area.y));

    if area.height == 2 {
        // Bottom row doubles as the progress track: ╰━━━…━━ time ╯
        let seg_w = segs_w(&left_segs)
            + segs_w(&right_segs)
            + usize::from(!left_segs.is_empty() && !right_segs.is_empty());
        let cells = width.saturating_sub(2 + seg_w + 1);
        let mut spans = vec![Span::styled("╰".to_string(), border)];
        spans.extend(bar_cells(cells));
        if seg_w > 0 {
            spans.push(Span::raw(" "));
            spans.extend(join_segs(&left_segs));
            if !right_segs.is_empty() {
                spans.push(Span::raw(" "));
                spans.extend(join_segs(&right_segs));
            }
        }
        spans.push(Span::styled("╯".to_string(), border));
        frame.render_widget(Paragraph::new(Line::from(spans)), row(area.y + 1));
        return;
    }

    // Middle: │ progress │ — also the mouse-seek track (click/drag).
    app.bar_track = Some((area.y + 1, area.x + 1, area.width.saturating_sub(2)));
    let mut mid = vec![Span::styled("│".to_string(), border)];
    mid.extend(bar_cells(width.saturating_sub(2)));
    mid.push(Span::styled("│".to_string(), border));
    frame.render_widget(Paragraph::new(Line::from(mid)), row(area.y + 1));

    // Bottom border: ╰─ {time/state} ──── {volume} ─╯
    let left_w = segs_w(&left_segs);
    let right_w = segs_w(&right_segs);
    let fill =
        width.saturating_sub(3 + left_w + right_w + usize::from(left_w > 0 && right_w > 0) + 2);
    let mut bottom: Vec<Span<'static>> = vec![Span::styled("╰─ ".to_string(), border)];
    bottom.extend(join_segs(&left_segs));
    if left_w > 0 && right_w > 0 {
        bottom.push(Span::raw(" "));
    }
    bottom.push(Span::styled("─".repeat(fill.max(1)), border));
    bottom.extend(join_segs(&right_segs));
    bottom.push(Span::styled("─╯".to_string(), border));
    frame.render_widget(Paragraph::new(Line::from(bottom)), row(area.y + 2));
}
fn draw_footer(frame: &mut Frame, area: Rect, app: &App) {
    if let Some(msg) = &app.message {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg.clone(),
                Style::default().fg(WARN),
            ))),
            area,
        );
    } else {
        // Icons in muted grey, key names in faint grey: the row stays a
        // whisper until a message needs it.
        let icon = |s: &'static str| Span::styled(s.to_string(), Style::default().fg(MUTED));
        let hint = |s: &str| Span::styled(s.to_string(), Style::default().fg(FAINT));
        let line = Line::from(vec![
            icon(ICON_PLAY),
            hint(" Enter play · "),
            icon(ICON_PAUSE),
            hint(" Space pause · "),
            icon(ICON_PREV),
            hint(" p · "),
            icon(ICON_NEXT),
            hint(" n · ←/→ seek · "),
            icon(ICON_SHUFFLE),
            hint(" s · "),
            icon(ICON_REPEAT),
            hint(" r · "),
            icon(ICON_VOLUME),
            hint(" -/= · "),
            icon(ICON_SEARCH),
            hint(" / search · c catalog · o sort · v group · l ★ fav · t now · "),
            icon(ICON_INFO),
            hint(" b audio · ? help · q quit"),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

/// Full audio-pipeline readout (`b`): decoder, source format,
/// processing, output and bit-perfect status for the current track.
fn draw_audio_info(frame: &mut Frame, area: Rect, app: &App) {
    let popup = centered_rect(70, 75, area);
    frame.render_widget(Clear, popup);
    let mut lines: Vec<Line> = app
        .audio_info()
        .into_iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(
                    format!("{k:<12}"),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(v, Style::default().fg(MUTED)),
            ])
        })
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "BITCHORD_BIT_PERFECT=1 → exclusive output (auto-fallback on failure)",
        Style::default().fg(FAINT),
    )));
    // Transparent background: the terminal's own background shows
    // through the popup (the Clear above only erases what's behind).
    let popup_widget = Paragraph::new(lines).wrap(Wrap { trim: true }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Audio pipeline (Esc closes) ")
            .border_style(Style::default().fg(FAINT)),
    );
    frame.render_widget(popup_widget, popup);
}

fn draw_help(frame: &mut Frame, area: Rect, app: &App) {
    let popup = centered_rect(65, 85, area);
    frame.render_widget(Clear, popup);
    let rows = vec![
        ("1–9", "switch source (local / YouTube / addons)"),
        ("j/k or ↑/↓", "move selection"),
        ("g / G · Home/End", "jump to top / bottom"),
        ("PgUp / PgDn", "jump 10 rows"),
        ("o / O", "cycle library sort / reverse it"),
        ("v", "group rows: flat → artist → album"),
        ("l / L", "favorite track / show favorites only"),
        ("t", "jump to the playing track"),
        ("c", "library view: tracks → albums → artists"),
        (
            "Enter / Esc (catalog)",
            "open album or artist / back a level",
        ),
        (
            "mouse",
            "click select · double-click play · wheel scroll · drag player bar to seek",
        ),
        ("Enter", "play selected track"),
        ("Space", "pause / resume"),
        ("n / p", "next / previous track"),
        ("← / →", "seek ∓ 5s (Shift: ∓ 30s)"),
        ("- / =", "volume down / up"),
        ("s", "toggle shuffle"),
        ("r", "cycle repeat off → all → one"),
        ("/", "search (on YouTube: Enter searches online)"),
        ("b", "audio pipeline info"),
        ("R", "rescan library / reload downloads"),
        ("?", "toggle this help"),
        ("q", "quit"),
    ];
    let mut lines: Vec<Line> = rows
        .into_iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(
                    format!("{k:<12}"),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(v.to_string(), Style::default().fg(MUTED)),
            ])
        })
        .collect();
    // Live audio pipeline under the keys.
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Audio pipeline",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )));
    for line in app.audio_pipeline() {
        let (key, rest) = line.split_once("  ").unwrap_or((&line, ""));
        lines.push(Line::from(vec![
            Span::styled(
                format!("{key:<12}"),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(rest.to_string(), Style::default().fg(MUTED)),
        ]));
    }
    // Transparent background (see draw_audio_info).
    let help = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Keys & audio (Esc closes) ")
            .border_style(Style::default().fg(FAINT)),
    );
    frame.render_widget(help, popup);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn test_app() -> App {
        let tracks = vec![crate::library::Track {
            path: std::path::PathBuf::from("/music/song.mp3"),
            title: "Song".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            duration_secs: Some(180.0),
            source: crate::library::TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        }];
        App::new(tracks, "/music".to_string(), false, 1.0)
    }

    fn rows(terminal: &Terminal<TestBackend>, width: u16, height: u16) -> Vec<String> {
        let buf = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn renders_full_layout_without_panic() {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = test_app();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(content.contains("BitChord"), "header brand missing");
        assert!(content.contains("Song"), "track row missing");
        assert!(content.contains("Library"), "library heading missing");
        assert!(content.contains("Details"), "side panel missing");
    }

    /// The player bar is a rounded three-row block at the very bottom:
    /// shiny title in the top border, thick progress in the middle,
    /// time/volume in the bottom border. The footer sits above it.
    #[test]
    fn player_bar_is_rounded_block_at_bottom() {
        let backend = TestBackend::new(100, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = test_app();
        app.play_at(crate::app::Source::Local, 0);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let lines = rows(&terminal, 100, 20);
        assert_eq!(lines.len(), 20);
        // Row 16: footer hints (above the player). Rows 17-19: block.
        assert!(
            lines[16].contains("Enter play"),
            "footer should sit above the player bar:\n{}",
            lines[16]
        );
        assert!(
            lines[17].contains('╭') && lines[17].contains('╮') && lines[17].contains("Song"),
            "rounded top border with title missing:\n{}",
            lines[17]
        );
        assert!(
            lines[17].contains(ICON_PLAY),
            "play icon missing from top border:\n{}",
            lines[17]
        );
        assert!(
            lines[18].contains('│') && lines[18].contains('─'),
            "thick progress row missing:\n{}",
            lines[18]
        );
        assert!(
            lines[19].contains('╰') && lines[19].contains('╯'),
            "rounded bottom border missing:\n{}",
            lines[19]
        );
        assert!(
            lines[19].contains("3:00") && lines[19].contains("100%"),
            "time/volume missing from bottom border:\n{}",
            lines[19]
        );
        assert_eq!(
            lines[17].chars().count(),
            100,
            "top border should fill the width exactly:\n{}",
            lines[17]
        );
        // Progress track geometry for mouse seeking: middle row (18),
        // columns 1..99.
        assert_eq!(app.bar_track, Some((18, 1, 98)));
    }

    /// The thick accent fill stops at the playhead: nothing lights up
    /// at zero progress, half a track fills exactly half, and the
    /// animated shine is clipped to the played span even when its
    /// sweep phase lands past the playhead.
    #[test]
    fn progress_highlight_stops_at_playhead() {
        let sym = |s: &Span<'_>| s.content.to_string();
        let zero = progress_cells(98, Some(0.0), BarMode::Playing, 0.0);
        assert!(
            zero.iter().all(|s| sym(s) == "─"),
            "bar lit cells before playback"
        );

        let half = progress_cells(100, Some(0.5), BarMode::Playing, 0.0);
        let last = half
            .iter()
            .rposition(|s| sym(s) == "━")
            .expect("no filled cells");
        assert_eq!(last, 49, "half the track should be filled");
        assert!(
            half[last + 1..].iter().all(|s| sym(s) == "─"),
            "track highlighted beyond the playhead"
        );

        // Sweep phase 30 with only 25 filled cells: the gaussian glow
        // sits past the playhead and must not paint anything there.
        let clipped = progress_cells(100, Some(0.25), BarMode::Playing, 30.0 * 50.0);
        let last = clipped
            .iter()
            .rposition(|s| sym(s) == "━")
            .expect("no filled cells");
        assert_eq!(last, 24, "shine leaked beyond the playhead");
        assert!(clipped[25..].iter().all(|s| sym(s) == "─"));

        // Idle and buffering have no played span to draw.
        for mode in [BarMode::Idle, BarMode::Buffering] {
            let cells = progress_cells(40, None, mode, 0.0);
            assert!(cells.iter().all(|s| sym(s) == "─"), "{mode:?} lit cells");
        }
        // Paused keeps the fill and marks the head.
        let paused = progress_cells(100, Some(0.5), BarMode::Paused, 0.0);
        assert_eq!(paused.iter().filter(|s| sym(s) == "━").count(), 50);
    }

    #[test]
    fn shine_helpers_are_smooth_and_bounded() {
        assert!((shine_glow(5.0, 5.0, 3.0) - 1.0).abs() < 1e-9);
        assert!(shine_glow(60.0, 5.0, 3.0) < 1e-6);
        assert!(shine_glow(6.0, 5.0, 3.0) > shine_glow(8.0, 5.0, 3.0));
        assert!(shine_glow(4.0, 5.0, 3.0) > shine_glow(2.0, 5.0, 3.0));
        assert_eq!(
            lerp_rgb((0, 0, 0), (255, 255, 255), 0.5),
            Color::Rgb(128, 128, 128)
        );
        assert_eq!(
            lerp_rgb(ACCENT_RGB, WHITE_RGB, 2.0),
            Color::Rgb(255, 255, 255)
        );
        assert_eq!(
            lerp_rgb(ACCENT_RGB, WHITE_RGB, -1.0),
            Color::Rgb(0, 200, 200)
        );
    }

    #[test]
    fn renders_nerd_font_icons_and_art_placeholder() {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = test_app();
        app.play_at(crate::app::Source::Local, 0);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(content.contains(ICON_PLAY), "play icon missing");
        assert!(content.contains(ICON_IMAGE), "art placeholder missing");
        assert!(content.contains(ICON_VOLUME), "volume icon missing");
        assert!(content.contains("100%"), "volume should start at 100%");
    }

    /// With a picker present, art goes through ratatui-image's protocol
    /// widget (half-blocks here; Kitty/Sixel/iTerm2 on capable terminals).
    #[test]
    fn art_renders_through_picker_protocol() {
        use ratatui_image::picker::Picker;
        let dir = std::env::temp_dir().join("bitchord-test-ui-art");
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
                "sine=frequency=440:duration=30",
                "-f",
                "lavfi",
                "-i",
                "color=c=#cc3300:s=120x120:d=1",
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
                "-metadata:s:v",
                "title=Cover",
                "-metadata:s:v",
                "comment=Cover (front)",
            ])
            .arg(&song)
            .output()
            .expect("ffmpeg");
        assert!(
            made.status.success(),
            "ffmpeg cover synthesis: {}",
            String::from_utf8_lossy(&made.stderr)
        );

        let tracks = crate::library::scan_library(&dir);
        let mut app = App::new(tracks, dir.to_string_lossy().into_owned(), false, 1.0);
        app.picker = Some(Picker::halfblocks());
        app.play_at(crate::app::Source::Local, 0);

        let backend = TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut rendered = false;
        for _ in 0..200 {
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            // Solid cover areas render as spaces with the cover colour as
            // background (or foreground). ffmpeg's colour conversion shifts
            // #cc3300 slightly, so match a tolerant reddish range (the
            // placeholder sleeve is neutral grey, well outside it).
            let coverish =
                |c: Color| matches!(c, Color::Rgb(r, g, b) if r > 150 && g < 80 && b < 30);
            rendered = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|c| coverish(c.bg) || coverish(c.fg));
            if rendered {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(rendered, "protocol half-block art never rendered");
        assert!(app.art_protocol.is_some(), "protocol not stored");
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn art_box_is_pixel_square() {
        // 38-wide panel, 26 tall, 10x20 cells: height-capped to a square
        // 30x15 cells (300x300 px) instead of letterboxing in 38x12.
        assert_eq!(art_box(38, 26, 10, 20), (30, 15));
        // Wider/shorter cells keep the same pixel square.
        let (c, r) = art_box(38, 26, 9, 18);
        assert_eq!((c as u32 * 9).abs_diff(r as u32 * 18), 0);
        // Short panels give art no room.
        assert_eq!(art_box(38, 10, 10, 20), (0, 0));
        // Narrow panel: width-driven square.
        let (c, r) = art_box(20, 40, 10, 20);
        assert_eq!((c, r), (20, 10));
    }

    /// Long titles end-truncate rather than pushing the duration or the
    /// player-bar time off the right edge.
    #[test]
    fn long_titles_truncate_with_duration_visible() {
        let long = "Flower In A Hurricane [From GTAVI: Original Score] (feat. King Gizzard & The Lizard Wizard)".to_string();
        let tracks = vec![crate::library::Track {
            path: std::path::PathBuf::from("/music/long.mp3"),
            title: long,
            artist: "Justice, Tame Impala, SZA & Grand Theft Auto VI".to_string(),
            album: String::new(),
            duration_secs: Some(225.0),
            source: crate::library::TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        }];
        let mut app = App::new(tracks, "/music".to_string(), false, 1.0);
        app.play_at(crate::app::Source::Local, 0);
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let lines = rows(&terminal, 80, 24);
        // Player block (bottom three rows at 24 rows: 21 top border,
        // 22 progress, 23 bottom border with the time).
        assert!(
            lines[21].contains('…'),
            "player title not truncated:\n{}",
            lines[21]
        );
        assert!(lines[22].contains('─'), "thin bar missing:\n{}", lines[22]);
        assert!(
            lines[23].contains("3:45"),
            "player time pushed off:\n{}",
            lines[23]
        );
        // Library rows start at row 4 (header, Library heading, column
        // headers, separator, then the first track row).
        assert!(
            lines[4].contains('…'),
            "list title not truncated:\n{}",
            lines[4]
        );
        assert!(
            lines[4].contains("3:45"),
            "list duration pushed off:\n{}",
            lines[4]
        );
    }

    #[test]
    fn narrow_terminal_hides_side_panel() {
        let backend = TestBackend::new(50, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = test_app();
        app.play_at(crate::app::Source::Local, 0);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(text.contains("Library"), "library missing");
        assert!(
            !text.contains("Details"),
            "side panel should hide when narrow"
        );
        assert!(text.contains("3:00"), "player time missing when narrow");
    }

    #[test]
    fn grouped_library_renders_artist_headers_and_columns() {
        let mk = |title: &str, artist: &str| crate::library::Track {
            path: std::path::PathBuf::from(format!("/music/{title}.mp3")),
            title: title.to_string(),
            artist: artist.to_string(),
            album: "Album".to_string(),
            duration_secs: Some(180.0),
            source: crate::library::TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        };
        let tracks = vec![
            mk("One", "Alpha Artist"),
            mk("Two", "Beta Artist"),
            mk("Three", "Alpha Artist"),
        ];
        let mut app = App::new(tracks, "/music".to_string(), false, 1.0);
        app.group_mode = crate::app::GroupMode::Artist;
        let backend = TestBackend::new(130, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(text.contains("TITLE"), "column headers missing:\n{text}");
        assert!(text.contains("Alpha Artist"), "group header missing");
        assert!(text.contains("Beta Artist"), "second group header missing");
        assert!(text.contains("2 tracks"), "group count missing");
        assert!(text.contains("Three"), "grouped track missing");
        assert!(app.lib_rows.contains(&Some(0)), "mouse row map missing");
        assert!(app.lib_rows.contains(&None), "header rows unmapped");
        // Transparent background: no zebra or group-header fills; the
        // only painted rows are the selection highlight (Rgb 44,44,44).
        let fills: std::collections::HashSet<Color> = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.bg)
            .filter(|c| *c != Color::Reset)
            .collect();
        assert!(
            fills.iter().all(|c| *c == SELECTED_BG),
            "unexpected row fills: {fills:?}"
        );
    }

    #[test]
    fn library_columns_survive_narrow_and_wide_terminals() {
        for w in [50u16, 80, 120, 180] {
            let backend = TestBackend::new(w, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut app = test_app();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol().to_string())
                .collect();
            assert!(text.contains("Song"), "track missing at width {w}");
            assert!(text.contains("3:00"), "duration missing at width {w}");
            assert!(text.contains("TIME"), "time header missing at width {w}");
        }
    }

    #[test]
    fn popup_backgrounds_are_transparent() {
        for mode in [crate::app::Mode::Help, crate::app::Mode::AudioInfo] {
            let backend = TestBackend::new(100, 30);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut app = test_app();
            app.mode = mode;
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            let buf = terminal.backend().buffer();
            let blacks = buf
                .content()
                .iter()
                .filter(|c| c.bg == Color::Black)
                .count();
            assert_eq!(
                blacks, 0,
                "popup in mode {mode:?} paints a black background"
            );
            // And the popup really rendered (border corner present).
            let text: String = buf
                .content()
                .iter()
                .map(|c| c.symbol().to_string())
                .collect();
            assert!(text.contains('┌'), "popup border missing in mode {mode:?}");
        }
    }

    #[test]
    fn favorite_star_renders_in_library() {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = test_app();
        app.favorites.insert(crate::app::track_key(&app.tracks[0]));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(text.contains(ICON_STAR), "favorite star missing:\n{text}");
    }

    #[test]
    fn long_library_renders_scrollbar() {
        let tracks: Vec<crate::library::Track> = (0..60)
            .map(|i| crate::library::Track {
                path: std::path::PathBuf::from(format!("/music/track{i:02}.mp3")),
                title: format!("Track {i:02}"),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                duration_secs: Some(180.0),
                source: crate::library::TrackSource::Local,
                detail: String::new(),
                art_url: String::new(),
            })
            .collect();
        let mut app = App::new(tracks, "/music".to_string(), false, 1.0);
        app.move_bottom();
        let backend = TestBackend::new(100, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(text.contains('█'), "scrollbar thumb missing:\n{text}");
        assert!(
            text.contains("Track 59"),
            "last track not scrolled into view"
        );
        assert!(app.lib_offset > 0, "list did not scroll to the bottom");
    }

    #[test]
    fn catalog_and_track_rows_render_cover_thumbnails() {
        let dir = std::env::temp_dir().join("bitchord-test-ui-catalog");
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
                "sine=frequency=440:duration=30",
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
                "-metadata:s:v",
                "title=Cover",
                "-metadata:s:v",
                "comment=Cover (front)",
            ])
            .arg(&song)
            .output()
            .expect("ffmpeg");
        assert!(
            made.status.success(),
            "ffmpeg: {}",
            String::from_utf8_lossy(&made.stderr)
        );

        let track = crate::library::Track {
            path: song.clone(),
            title: "Cover Song".to_string(),
            artist: "Cover Artist".to_string(),
            album: "Cover Album".to_string(),
            duration_secs: Some(30.0),
            source: crate::library::TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        };

        // Draw until the async cover decode lands, then snapshot text.
        let render_until_thumb = |app: &mut App| -> String {
            let backend = TestBackend::new(120, 30);
            let mut terminal = Terminal::new(backend).unwrap();
            for _ in 0..100 {
                terminal.draw(|f| draw(f, app)).unwrap();
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|c| c.symbol().to_string())
                    .collect();
                if text.contains('▀') {
                    return text;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            String::new()
        };

        // Track view: two-line rows carry a mini cover thumbnail.
        let mut app = App::new(vec![track.clone()], "/music".to_string(), false, 1.0);
        let text = render_until_thumb(&mut app);
        assert!(
            text.contains('▀'),
            "track thumbnail never rendered:\n{text}"
        );
        assert!(text.contains("Cover Song"), "track title missing");

        // Albums catalog: entry shows the same cover, bigger.
        let mut app = App::new(vec![track], "/music".to_string(), false, 1.0);
        app.view = crate::app::LibView::Albums;
        let text = render_until_thumb(&mut app);
        assert!(
            text.contains('▀'),
            "catalog thumbnail never rendered:\n{text}"
        );
        assert!(text.contains("Cover Album"), "album entry missing:\n{text}");
        assert!(text.contains("Albums"), "catalog heading missing");
        assert!(text.contains("1 track"), "entry count missing");
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn protocol_thumbnails_overlay_list_rows() {
        // Same embedded-cover fixture as the half-block thumbnail test.
        let dir = std::env::temp_dir().join("bitchord-test-ui-overlay");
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
                "sine=frequency=440:duration=30",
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
                "-metadata:s:v",
                "title=Cover",
                "-metadata:s:v",
                "comment=Cover (front)",
            ])
            .arg(&song)
            .output()
            .expect("ffmpeg");
        assert!(
            made.status.success(),
            "ffmpeg: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        let track = crate::library::Track {
            path: song.clone(),
            title: "Cover Song".to_string(),
            artist: "Cover Artist".to_string(),
            album: "Cover Album".to_string(),
            duration_secs: Some(30.0),
            source: crate::library::TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        };

        // Forced Kitty picker: the overlay populates once the cover decodes.
        let mut app = App::new(vec![track], "/music".to_string(), false, 1.0);
        let mut kitty = ratatui_image::picker::Picker::halfblocks();
        kitty.set_protocol_type(ratatui_image::picker::ProtocolType::Kitty);
        app.picker = Some(kitty);
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        for _ in 0..200 {
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if !app.thumb_protocols.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(
            app.thumb_protocols.len(),
            1,
            "kitty overlay never populated"
        );
        let key = app.thumb_protocols.keys().next().unwrap();
        assert_eq!((key.1, key.2), (4, 2), "track thumb key size: {key:?}");

        // Forced Sixel picker: the same slot encodes instead.
        let mut sixel = ratatui_image::picker::Picker::halfblocks();
        sixel.set_protocol_type(ratatui_image::picker::ProtocolType::Sixel);
        app.picker = Some(sixel);
        for _ in 0..20 {
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if app.thumb_sixels.values().any(|v| v.is_some()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let img = app
            .thumb_sixels
            .values()
            .find_map(|v| v.as_ref())
            .expect("sixel overlay never encoded");
        assert!(
            img.data.contains("\x1b[4X"),
            "sixel overlay skips the erase prefix: {:?}",
            &img.data[..img.data.len().min(80)]
        );

        // Losing the picker clears the overlay state.
        app.picker = None;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        assert!(app.thumb_protocols.is_empty() && app.thumb_sixels.is_empty());
        drop(app);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn renders_tiny_terminals_without_panic() {
        for (w, h) in [(40u16, 10u16), (24, 8), (10, 4)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut app = test_app();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            app.mode = crate::app::Mode::Help;
            terminal.draw(|f| draw(f, &mut app)).unwrap();
        }
    }

    #[test]
    fn renders_empty_library_and_help() {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(Vec::new(), "/music".to_string(), false, 0.8);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(content.contains("No tracks here."), "empty state missing");
        app.mode = crate::app::Mode::Help;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().to_string())
            .collect();
        assert!(content.contains("Keys"), "help popup missing");
    }
}
