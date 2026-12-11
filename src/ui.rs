//! Ratatui rendering: header, library list, side panel, player bar, footer.
//!
//! The frame is deliberately flat: one row for the header, the list taking
//! everything else, a one-row player bar (icon, track, shining thin
//! progress line, time), and one footer row. No bordered boxes stacked on
//! boxes — section headings and type hierarchy (weight and brightness)
//! carry the structure, and a single accent colour marks what is active,
//! selected or playing.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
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

/// Top-level draw entry, called every tick.
pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Min(8),    // main
            Constraint::Length(1), // player bar: shining thin line
            Constraint::Length(1), // footer / message
        ])
        .split(area);

    draw_header(frame, chunks[0], app);
    draw_main(frame, chunks[1], app);
    draw_player_bar(frame, chunks[2], app);
    draw_footer(frame, chunks[3], app);

    if app.mode == Mode::Help {
        draw_help(frame, area);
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

fn draw_library(frame: &mut Frame, area: Rect, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    frame.render_widget(Paragraph::new(heading(ICON_LIST, "Library", "")), chunks[0]);
    let body = chunks[1];

    if app.visible_len() == 0 {
        let hint = match app.source {
            Source::Local => "Put audio files in your music dir, then press R to rescan.",
            Source::YouTube => "Press / and Enter to search YouTube Music.",
            Source::Addon(_) => "Press / and Enter to search this addon.",
        };
        let msg = Paragraph::new(vec![
            Line::from(Span::styled(
                "No tracks match.",
                Style::default().fg(FG).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(hint.to_string(), Style::default().fg(MUTED))),
        ]);
        frame.render_widget(msg, body);
        return;
    }

    let current = app.highlight_index();
    let playing = app.is_playing();
    let items: Vec<ListItem> = app
        .visible_tracks()
        .iter()
        .enumerate()
        .map(|(row, t)| {
            let is_current = Some(row) == current;
            let marker = if is_current {
                if playing {
                    format!("{ICON_PLAY} ")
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
            let artist = if t.artist.is_empty() {
                "Unknown artist"
            } else {
                &t.artist
            };
            let mut spans = vec![
                Span::styled(marker.to_string(), marker_style),
                Span::styled(
                    t.title.clone(),
                    if is_current {
                        Style::default().fg(FG).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(FG)
                    },
                ),
                Span::styled(format!("  ·  {artist}"), Style::default().fg(MUTED)),
            ];
            if !t.detail.is_empty() {
                spans.push(Span::styled(
                    format!("  ·  {}", t.detail),
                    Style::default().fg(FAINT),
                ));
            }
            // Duration flush right, so the column scans as one edge.
            // Long titles are end-truncated (detail, then artist, then
            // title) so the duration always survives at the right edge.
            let dur = t.duration_label();
            let budget = (body.width as usize).saturating_sub(2 + dur.chars().count() + 2);
            shrink_spans(&mut spans, budget, &[3, 2, 1]);
            let used = Line::from(spans.clone()).width() + dur.chars().count();
            let pad = (body.width as usize).saturating_sub(used + 2).max(2);
            spans.push(Span::styled(
                format!("{}{}", " ".repeat(pad), dur),
                Style::default().fg(FAINT),
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items)
        .highlight_style(
            Style::default()
                .bg(SELECTED_BG)
                .fg(FG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");

    let mut state = ListState::default();
    state.select(Some(app.selected));
    frame.render_stateful_widget(list, body, &mut state);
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
    let cached = crate::art::art_for(&track.path, video_id);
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

fn draw_player_bar(frame: &mut Frame, area: Rect, app: &App) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    #[derive(PartialEq, Clone, Copy)]
    enum Mode {
        Playing,
        Paused,
        Buffering,
        Idle,
    }

    // No track name here by design: the list and the side panel already
    // say what is playing. The bar is status icon, progress, state.
    let (glyph, glyph_style, ratio, mode): (String, Style, Option<f64>, Mode) =
        if app.is_buffering() {
            (
                format!("{ICON_MUSIC} "),
                Style::default().fg(ACCENT),
                None,
                Mode::Buffering,
            )
        } else if let Some(t) = app.current_track() {
            let paused = app.player.paused();
            let glyph = if paused {
                format!("{ICON_PAUSE} ")
            } else {
                format!("{ICON_PLAY} ")
            };
            let glyph_style = if paused {
                Style::default().fg(FAINT)
            } else {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            };
            let _ = t;
            (
                glyph,
                glyph_style,
                Some(app.progress().unwrap_or(0.0).clamp(0.0, 1.0)),
                if paused { Mode::Paused } else { Mode::Playing },
            )
        } else {
            (
                format!("{ICON_MUSIC} "),
                Style::default().fg(FAINT),
                Some(0.0),
                Mode::Idle,
            )
        };

    // Right-hand cluster: state icons and volume appear only when the
    // terminal is wide enough to spare the cells; time always last.
    let width = area.width as usize;
    let mut segments: Vec<(String, Style)> = Vec::new();
    match mode {
        Mode::Buffering => {
            let status = app
                .dl_status
                .clone()
                .unwrap_or_else(|| "buffering…".to_string());
            segments.push((status, Style::default().fg(WARN)));
        }
        _ => {
            if width >= 56 {
                if app.shuffle {
                    segments.push((ICON_SHUFFLE.to_string(), Style::default().fg(ACCENT)));
                }
                if app.repeat != crate::app::RepeatMode::Off {
                    let label = if app.repeat == crate::app::RepeatMode::One {
                        format!("{ICON_REPEAT}1")
                    } else {
                        ICON_REPEAT.to_string()
                    };
                    segments.push((label, Style::default().fg(ACCENT)));
                }
            }
            if width >= 72 && mode != Mode::Idle {
                let pct = (app.player.volume() * 100.0).round() as i32;
                let icon = if pct > 0 {
                    ICON_VOLUME
                } else {
                    ICON_VOLUME_OFF
                };
                segments.push((format!("{icon} {pct}%"), Style::default().fg(MUTED)));
            }
            let time = match mode {
                Mode::Idle => "0:00 / --:--".to_string(),
                _ => format!(
                    "{} / {}",
                    format_secs(app.position_secs()),
                    app.current_track()
                        .map(|t| t.duration_label())
                        .unwrap_or_else(|| "--:--".to_string())
                ),
            };
            segments.push((time, Style::default().fg(MUTED)));
        }
    }
    let right_w: usize = segments
        .iter()
        .map(|(s, _)| s.chars().count())
        .sum::<usize>()
        + segments.len().saturating_sub(1);
    let icon_w = glyph.chars().count();
    // One separator space between bar and right cluster; the glyph
    // already carries its trailing space. Total fills the width exactly.
    let bar_cells = width.saturating_sub(icon_w + right_w + 1);

    // The shine: a bright window sweeping the bar while playing (or
    // indeterminate while buffering). Paused keeps a bright playhead.
    let filled = ratio
        .map(|r| (r * bar_cells as f64).round() as usize)
        .unwrap_or(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as usize)
        .unwrap_or(0);
    let sweep = (now_ms / 30) % (bar_cells + 16);
    let shine_at = |i: usize| -> bool {
        match mode {
            Mode::Playing | Mode::Buffering => i + 8 >= sweep && i < sweep,
            Mode::Paused => filled > 0 && i == filled - 1,
            Mode::Idle => false,
        }
    };
    let cell = |i: usize| -> (char, Style) {
        if shine_at(i) {
            (
                '━',
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )
        } else if i < filled {
            ('━', Style::default().fg(ACCENT))
        } else {
            ('─', Style::default().fg(FAINT))
        }
    };

    let mut spans: Vec<Span<'static>> = vec![Span::styled(glyph, glyph_style)];
    if bar_cells > 0 {
        // Group runs of equal style into single spans.
        let mut run = String::new();
        let mut run_style: Option<Style> = None;
        for i in 0..bar_cells {
            let (ch, style) = cell(i);
            if run_style == Some(style) {
                run.push(ch);
            } else {
                if !run.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut run), run_style.unwrap()));
                }
                run.push(ch);
                run_style = Some(style);
            }
        }
        if !run.is_empty() {
            spans.push(Span::styled(run, run_style.unwrap()));
        }
        spans.push(Span::raw(" "));
    }
    for (i, (text, style)) in segments.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(text, style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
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
            hint(" / search · ? help · q quit"),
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

fn draw_help(frame: &mut Frame, area: Rect) {
    let popup = centered_rect(60, 70, area);
    frame.render_widget(Clear, popup);
    let rows = vec![
        ("1–9", "switch source (local / YouTube / addons)"),
        ("j/k or ↑/↓", "move selection"),
        ("g / G", "jump to top / bottom"),
        ("Enter", "play selected track"),
        ("Space", "pause / resume"),
        ("n / p", "next / previous track"),
        ("← / →", "seek ∓ 5s (Shift: ∓ 30s)"),
        ("- / =", "volume down / up"),
        ("s", "toggle shuffle"),
        ("r", "cycle repeat off → all → one"),
        ("/", "search (on YouTube: Enter searches online)"),
        ("R", "rescan library / reload downloads"),
        ("?", "toggle this help"),
        ("q", "quit"),
    ];
    let lines: Vec<Line> = rows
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
    let help = Paragraph::new(lines)
        .style(Style::default().bg(Color::Black))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Keys ")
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

    /// The player bar is one shining thin line with no track name:
    /// status icon, progress, state/volume, time. At 20 rows it sits
    /// directly above the footer.
    #[test]
    fn player_bar_is_one_shining_row() {
        let backend = TestBackend::new(100, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = test_app();
        app.play_at(crate::app::Source::Local, 0);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let lines = rows(&terminal, 100, 20);
        assert_eq!(lines.len(), 20);
        // Row 18: the whole player bar. Row 19: footer hints.
        assert!(
            !lines[18].contains("Song"),
            "track name should not be in the bar:\n{}",
            lines[18]
        );
        assert!(
            lines[18].trim_end().ends_with("3:00"),
            "player time should end the row:\n{}",
            lines[18]
        );
        assert!(lines[18].contains('─'), "thin bar missing:\n{}", lines[18]);
        assert!(
            lines[18].contains(ICON_PLAY),
            "play icon missing:\n{}",
            lines[18]
        );
        assert!(
            lines[18].contains("100%"),
            "volume missing from bar:\n{}",
            lines[18]
        );
        assert_eq!(
            lines[18].chars().count(),
            100,
            "bar should fill the width exactly:\n{}",
            lines[18]
        );
        assert!(
            lines[19].contains("Enter play"),
            "footer hints missing:\n{}",
            lines[19]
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
        // Player bar (second from bottom): time survives at the right
        // edge and the bar itself is present.
        assert!(
            lines[22].trim_end().ends_with("3:45"),
            "player time pushed off:\n{}",
            lines[22]
        );
        assert!(lines[22].contains('─'), "thin bar missing:\n{}", lines[22]);
        // The bar carries no track name, so nothing to truncate there;
        // the list row below shows the end-truncation instead.
        assert!(
            lines[2].contains('…'),
            "list title not truncated:\n{}",
            lines[2]
        );
        // List row keeps its duration (followed by the side panel text
        // on the same terminal row).
        assert!(
            lines[2].contains("3:45"),
            "list duration pushed off:\n{}",
            lines[2]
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
        assert!(content.contains("No tracks match."), "empty state missing");
    }
}
