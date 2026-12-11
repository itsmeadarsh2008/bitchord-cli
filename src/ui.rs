//! Ratatui rendering: header, library list, side panel, player bar, footer.

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph};
use ratatui::Frame;

use crate::app::{App, Mode, Source};
use crate::library::format_secs;

const ACCENT: Color = Color::Magenta;
const ACCENT_DIM: Color = Color::DarkGray;
const PLAYING: Color = Color::Green;

/// Top-level draw entry, called every tick.
pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // header
            Constraint::Min(8),    // main
            Constraint::Length(5), // player bar
            Constraint::Length(2), // footer / message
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

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let title = match app.mode {
        Mode::Search => format!("♪ BitChord  / {}", app.search),
        _ => format!("♪ BitChord — {}", app.source_label()),
    };
    let context = match app.source {
        Source::Local => app.music_dir.clone(),
        Source::YouTube if app.yt_searching => "searching…".to_string(),
        Source::YouTube => "cached downloads + search results".to_string(),
        Source::Addon(_) if app.addon_searching => "searching…".to_string(),
        Source::Addon(_) => "addon results".to_string(),
    };
    let mut spans = Vec::new();
    let mut tabs: Vec<(String, bool)> = vec![
        ("[1] Local".to_string(), app.source == Source::Local),
        ("[2] YouTube".to_string(), app.source == Source::YouTube),
    ];
    for (i, addon) in app.addons.iter().enumerate() {
        tabs.push((
            format!("[{}] {}", i + 3, addon.name),
            app.source == Source::Addon(i),
        ));
    }
    for (n, (label, active)) in tabs.into_iter().enumerate() {
        if n > 0 {
            spans.push(Span::styled("  ", Style::default()));
        }
        spans.push(tab_span(&label, active));
    }
    spans.push(Span::styled(
        format!(
            "  •  {} shown  •  {context}  •  / search  •  ? help",
            app.visible_len()
        ),
        Style::default().fg(Color::Gray),
    ));
    if app.mode == Mode::Search {
        spans.push(Span::styled(
            "  •  type to filter, Enter done",
            Style::default().fg(Color::Gray),
        ));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT_DIM))
        .title(Span::styled(
            title,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    let text = Paragraph::new(Line::from(spans))
        .block(block)
        .alignment(Alignment::Left);
    frame.render_widget(text, area);
}

fn tab_span(label: &str, active: bool) -> Span<'static> {
    if active {
        Span::styled(
            label.to_string(),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(label.to_string(), Style::default().fg(Color::DarkGray))
    }
}

fn draw_main(frame: &mut Frame, area: Rect, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(68), Constraint::Percentage(32)])
        .split(area);
    draw_library(frame, chunks[0], app);
    draw_side(frame, chunks[1], app);
}

fn draw_library(frame: &mut Frame, area: Rect, app: &mut App) {
    if app.visible_len() == 0 {
        let hint = match app.source {
            Source::Local => "Put audio files in your music dir, then press R to rescan.",
            Source::YouTube => "Press / and Enter to search YouTube Music.",
            Source::Addon(_) => "Press / and Enter to search this addon.",
        };
        let msg = Paragraph::new(vec![
            Line::from("No tracks match."),
            Line::from(""),
            Line::from(hint),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Library ")
                .border_style(Style::default().fg(ACCENT_DIM)),
        )
        .alignment(Alignment::Center);
        frame.render_widget(msg, area);
        return;
    }

    let current = app.highlight_index();
    let items: Vec<ListItem> = app
        .visible_tracks()
        .iter()
        .enumerate()
        .map(|(row, t)| {
            let marker = if Some(row) == current {
                if app.is_playing() {
                    "▶ "
                } else {
                    "⏸ "
                }
            } else {
                "  "
            };
            let artist = if t.artist.is_empty() {
                "Unknown artist".to_string()
            } else {
                t.artist.clone()
            };
            let mut spans = vec![
                Span::styled(marker, Style::default().fg(PLAYING).add_modifier(Modifier::BOLD)),
                Span::styled(
                    t.title.clone(),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  ·  {artist}"), Style::default().fg(Color::Gray)),
            ];
            if !t.detail.is_empty() {
                spans.push(Span::styled(
                    format!("  ·  {}", t.detail),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            spans.push(Span::styled(
                format!("  {}", t.duration_label()),
                Style::default().fg(Color::DarkGray),
            ));
            let line = Line::from(spans);
            let style = if Some(row) == current {
                Style::default().fg(PLAYING)
            } else {
                Style::default()
            };
            ListItem::new(line).style(style)
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Library  ({} shown) ", app.visible_len()))
                .border_style(Style::default().fg(ACCENT_DIM)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");

    let mut state = ListState::default();
    state.select(Some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw_side(frame: &mut Frame, area: Rect, app: &App) {
    let mut lines: Vec<Line> = Vec::new();

    lines.push(Line::from(vec![Span::styled(
        "Now playing",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )]));
    lines.push(Line::from(""));

    match app.current_track() {
        Some(t) => {
            lines.push(Line::from(vec![Span::styled(
                t.title.clone(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )]));
            lines.push(Line::from(Span::styled(
                if t.artist.is_empty() {
                    "Unknown artist".to_string()
                } else {
                    t.artist.clone()
                },
                Style::default().fg(Color::Gray),
            )));
            if !t.album.is_empty() {
                lines.push(Line::from(Span::styled(
                    t.album.clone(),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            lines.push(Line::from(""));
            let status = if app.player.paused() { "⏸ paused" } else { "▶ playing" };
            lines.push(Line::from(Span::styled(
                status,
                Style::default().fg(PLAYING),
            )));
            lines.push(Line::from(Span::styled(
                format!(
                    "{} / {}",
                    format_secs(app.position_secs()),
                    t.duration_label()
                ),
                Style::default().fg(Color::Gray),
            )));
        }
        None => {
            lines.push(Line::from(Span::styled(
                "Nothing playing.",
                Style::default().fg(Color::DarkGray),
            )));
            lines.push(Line::from(Span::styled(
                "Enter plays the highlight.",
                Style::default().fg(Color::DarkGray),
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        "Session",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )]));
    lines.push(Line::from(""));
    let shuffle = if app.shuffle { "on" } else { "off" };
    for (k, v) in [
        ("source", app.source_label()),
        ("volume", format!("{}%", (app.player.volume() * 100.0).round() as i32)),
        ("shuffle", shuffle.to_string()),
        ("repeat", app.repeat.label().to_string()),
        ("output", app.player.out_label().to_string()),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!("{k}: "), Style::default().fg(Color::DarkGray)),
            Span::styled(v, Style::default().fg(Color::Gray)),
        ]));
    }
    if let Some(status) = &app.dl_status {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            status.clone(),
            Style::default().fg(Color::Yellow),
        )));
    } else if app.yt_searching {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "searching YouTube Music…",
            Style::default().fg(Color::Yellow),
        )));
    }
    if !app.player.has_output() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "silent mode: no audio device",
            Style::default().fg(Color::Yellow),
        )));
    }

    let panel = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Details ")
            .border_style(Style::default().fg(ACCENT_DIM)),
    );
    frame.render_widget(panel, area);
}

fn draw_player_bar(frame: &mut Frame, area: Rect, app: &App) {
    let (title, ratio, label) = if app.is_buffering() {
        let t = app.pending_track().expect("pending while buffering");
        let status = app.dl_status.clone().unwrap_or_else(|| "buffering…".to_string());
        (format!(" {} — {} ", t.title, t.artist), 0.0, status)
    } else {
        match app.current_track() {
            Some(t) => {
                let ratio = app.progress().unwrap_or(0.0).clamp(0.0, 1.0);
                let label = format!(
                    "{} / {}",
                    format_secs(app.position_secs()),
                    t.duration_label()
                );
                (format!(" {} — {} ", t.title, t.artist), ratio, label)
            }
            None => (" — ".to_string(), 0.0, "0:00 / --:--".to_string()),
        }
    };
    let gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(ACCENT_DIM)),
        )
        .gauge_style(Style::default().fg(ACCENT).bg(Color::Black))
        .ratio(ratio)
        .label(label);
    frame.render_widget(gauge, area);
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);

    if let Some(msg) = &app.message {
        frame.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(
                msg.clone(),
                Style::default().fg(Color::Yellow),
            )])),
            chunks[0],
        );
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(
                status_line(app),
                Style::default().fg(Color::DarkGray),
            )])),
            chunks[0],
        );
    }

    frame.render_widget(
        Paragraph::new(Line::from(vec![Span::styled(
            "1-9 sources • Enter play • Space pause • n/p next/prev • ←/→ seek • -/= vol • s shuffle • r repeat • R rescan • ? help • q quit",
            Style::default().fg(Color::DarkGray),
        )])),
        chunks[1],
    );
}

fn status_line(app: &App) -> String {
    match app.current_track() {
        Some(t) => format!(
            "{} • {} • vol {}%",
            if app.player.paused() { "paused" } else { "playing" },
            t.file_name(),
            (app.player.volume() * 100.0).round() as i32
        ),
        None => "stopped • pick a track and press Enter".to_string(),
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
        }];
        App::new(tracks, "/music".to_string(), false, 0.8)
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
        assert!(content.contains("Details"), "side panel missing");
    }

    #[test]
    fn renders_empty_library_and_help() {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(Vec::new(), "/music".to_string(), false, 0.8);
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        app.mode = crate::app::Mode::Help;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
    }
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
                Span::styled(v, Style::default().fg(Color::Gray)),
            ])
        })
        .collect();
    let help = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" BitChord keys (Esc closes) ")
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(help, popup);
}
