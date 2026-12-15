//! BitChord CLI — a terminal music player (Ratatui + Symphonia).
//!
//! Browse and play a local music library from the terminal: Symphonia
//! decodes (mp3/flac/ogg/opus/wav/m4a/…), CPAL plays, Ratatui renders.

mod addons;
mod app;
mod art;
mod library;
mod mpris;
mod mpv;
mod player;
mod ui;
mod ytmusic;

/// Serializes tests that mutate process-wide environment variables.
#[cfg(test)]
pub(crate) mod test_support {
    /// Auth vars (`BITCHORD_COOKIES`, `BITCHORD_PO_TOKEN`) shared by the
    /// ytmusic, mpv and player tests.
    pub static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    /// `MPV_BIN` is process-wide and used by mpv and player tests.
    pub static MPV_BIN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
}

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers, MouseButton,
    MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use app::{App, Mode, RepeatMode, Source};

/// BitChord in your terminal: a local-library music player.
#[derive(Debug, Parser)]
#[command(
    name = "bitchord",
    version,
    about = "BitChord CLI — terminal music player"
)]
struct Cli {
    /// Music directory (or a single audio file) to play.
    /// Defaults to ~/Music when it exists, else the current directory.
    #[arg(value_name = "PATH")]
    path: Option<PathBuf>,

    /// Start with shuffle enabled.
    #[arg(long)]
    shuffle: bool,

    /// Initial volume (0.0–1.5, values above 1.0 amplify).
    #[arg(long, default_value_t = 1.0)]
    volume: f32,

    /// Repeat behaviour: off, all, or one.
    #[arg(long, value_parser = ["off", "all", "one"], default_value = "off")]
    repeat: String,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let explicit_path = cli.path.is_some();
    let music_path = match cli.path {
        Some(p) => p,
        None => {
            let home_music = home_music_dir();
            if home_music.is_dir() {
                home_music
            } else {
                PathBuf::from(".")
            }
        }
    };

    if !music_path.exists() {
        anyhow::bail!("path does not exist: {}", music_path.display());
    }

    let tracks = library::scan_library(&music_path);
    let music_dir = music_path.display().to_string();
    if tracks.is_empty() {
        eprintln!(
            "bitchord: no supported audio files found in {}",
            music_path.display()
        );
        eprintln!("supported: {}", library::SUPPORTED_EXTENSIONS.join(", "));
    }

    let mut app = App::new(tracks, music_dir.clone(), cli.shuffle, cli.volume);
    // No explicit path: land on YouTube Music (cached downloads), the
    // same place a fresh BitChord install opens.
    if !explicit_path {
        app.set_source(Source::YouTube);
    }
    app.repeat = match cli.repeat.as_str() {
        "all" => RepeatMode::All,
        "one" => RepeatMode::One,
        _ => RepeatMode::Off,
    };

    if !io::stdout().is_terminal() {
        anyhow::bail!("bitchord needs an interactive terminal (stdout is not a TTY)");
    }

    run_tui(&mut app, &music_path)
}

fn home_music_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Music"))
        .unwrap_or_else(|| PathBuf::from("Music"))
}

/// Main loop: poll input, pump the player, redraw every tick
/// (~120 fps while animating, ~10 fps when idle).
fn run_tui(app: &mut App, music_path: &PathBuf) -> anyhow::Result<()> {
    enable_raw_mode().context("cannot enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("cannot enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("cannot init terminal")?;
    // Query graphics support before the event loop reads stdin.
    app.init_art_picker();
    // Mouse: click to select in the library, double-click to play,
    // wheel to scroll. Enabled after the picker query consumed stdin.
    let _ = execute!(terminal.backend_mut(), EnableMouseCapture);

    let result = run_loop(&mut terminal, app, music_path);

    // Always restore the terminal, even after an error.
    let _ = execute!(terminal.backend_mut(), DisableMouseCapture);
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);

    result
}

fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    music_path: &PathBuf,
) -> anyhow::Result<()> {
    let mut prev_mode = app.mode;
    // MPRIS (KDE Connect): no-op when no session bus is available.
    app.mpris = crate::mpris::MprisHandle::start();
    loop {
        app.pump_events();
        if app.poll_mpris() {
            return Ok(());
        }
        // Closing a popup must force a full redraw: the cells under it
        // that belong to the album art are marked Skip, so ratatui's
        // diff would otherwise never repaint them and the popup's
        // border/text would stay burned into the image.
        if prev_mode != app.mode {
            if matches!(prev_mode, Mode::Help | Mode::AudioInfo) && app.mode == Mode::Normal {
                // Force a full repaint: resizing to the current area
                // clears the backend and resets ratatui's previous
                // buffer, so the next draw rewrites every cell —
                // including the Skip-marked album-art cells that the
                // diff would otherwise never repaint, leaving the
                // popup's border burned into the image. (terminal.clear
                // is avoided: it queries the cursor position on stdin
                // first, which can fail or swallow input on some
                // terminals.)
                if let Ok(size) = terminal.size() {
                    let _ = terminal.resize(ratatui::layout::Rect::from(size));
                }
            }
            prev_mode = app.mode;
        }
        terminal
            .draw(|frame| ui::draw(frame, app))
            .context("cannot draw UI")?;

        if app.kitty_clear_pending {
            app.kitty_clear_pending = false;
            use std::io::Write as _;
            let _ = terminal.backend_mut().write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\");
        }

        // Frame pacing: while the player bar animates (playing or
        // buffering) poll at ~120 fps so the shine/EQ sweeps glide;
        // when idle/paused a lazy 10 fps tick is plenty (input still
        // wakes the poll instantly either way).
        let tick = if app.animating() {
            Duration::from_millis(8)
        } else {
            Duration::from_millis(100)
        };
        if event::poll(tick).context("cannot poll input")? {
            match event::read().context("cannot read input")? {
                Event::Key(key) if key.kind != event::KeyEventKind::Release => {
                    if handle_key(app, music_path, key.code, key.modifiers) {
                        return Ok(());
                    }
                }
                Event::Mouse(mouse) => handle_mouse(app, mouse),
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
}

/// Mouse input in Normal mode: click a library row to select it,
/// double-click to play, wheel over the list to scroll, and
/// click/drag on the player bar's progress track to seek. Popups
/// and search keep their modal behaviour (mouse ignored there).
fn handle_mouse(app: &mut App, mouse: crossterm::event::MouseEvent) {
    if app.mode != Mode::Normal {
        return;
    }
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // The player bar's progress track is seekable: press
            // seeks, then dragging scrubs until release.
            if app.bar_row_hit(mouse.row) && app.seek_bar_at(mouse.column) {
                app.scrubbing = true;
            } else {
                app.mouse_select(mouse.column, mouse.row);
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if app.scrubbing {
                app.seek_bar_at(mouse.column);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            app.scrubbing = false;
        }
        MouseEventKind::ScrollDown | MouseEventKind::ScrollRight
            if in_library(app, mouse.column, mouse.row) =>
        {
            app.move_down(3);
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft
            if in_library(app, mouse.column, mouse.row) =>
        {
            app.move_up(3);
        }
        _ => {}
    }
}

fn in_library(app: &App, col: u16, row: u16) -> bool {
    match app.lib_area {
        Some((x, y, w, h)) => {
            col >= x && row >= y && col < x.saturating_add(w) && row < y.saturating_add(h)
        }
        None => false,
    }
}

/// Handle one keypress. Returns true when the app should quit.
fn handle_key(app: &mut App, music_path: &PathBuf, code: KeyCode, mods: KeyModifiers) -> bool {
    // Search mode eats nearly everything as text.
    if app.mode == Mode::Search {
        match code {
            KeyCode::Esc => {
                app.set_search(String::new());
                app.mode = Mode::Normal;
            }
            KeyCode::Enter => {
                let query = app.search.clone();
                app.mode = Mode::Normal;
                match app.source {
                    // Fire the remote search, then keep the query as the
                    // local filter over the incoming results.
                    Source::YouTube => app.yt_search_now(query),
                    Source::Addon(i) => app.addon_search_now(i, query),
                    Source::Local => {}
                }
            }
            KeyCode::Backspace => {
                let mut q = app.search.clone();
                q.pop();
                app.set_search(q);
            }
            KeyCode::Char(c) => {
                if !mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT) {
                    let mut q = app.search.clone();
                    q.push(c);
                    app.set_search(q);
                }
            }
            _ => {}
        }
        return false;
    }

    // Audio pipeline overlay: Esc/b closes, ? switches to help, q quits.
    if app.mode == Mode::AudioInfo {
        match code {
            KeyCode::Esc | KeyCode::Char('b') => app.mode = Mode::Normal,
            KeyCode::Char('?') => app.mode = Mode::Help,
            KeyCode::Char('q') => return true,
            _ => {}
        }
        return false;
    }

    // Help overlay: Esc/? closes, q still quits.
    if app.mode == Mode::Help {
        match code {
            KeyCode::Esc | KeyCode::Char('?') => app.mode = Mode::Normal,
            KeyCode::Char('q') => return true,
            _ => {}
        }
        return false;
    }

    let shift = mods.contains(KeyModifiers::SHIFT);
    match code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('?') => app.mode = Mode::Help,
        KeyCode::Char(c @ '1'..='9') => {
            let n = (c as u8 - b'0') as usize;
            app.set_source_by_index(n);
        }
        KeyCode::Char('j') | KeyCode::Down => app.move_down(if shift { 10 } else { 1 }),
        KeyCode::Char('k') | KeyCode::Up => app.move_up(if shift { 10 } else { 1 }),
        KeyCode::Char('g') | KeyCode::Home => app.move_top(),
        KeyCode::Char('G') | KeyCode::End => app.move_bottom(),
        KeyCode::PageDown => app.move_down(10),
        KeyCode::PageUp => app.move_up(10),
        KeyCode::Char('o') => app.cycle_sort(),
        KeyCode::Char('O') => app.toggle_sort_dir(),
        KeyCode::Char('v') => app.cycle_group(),
        KeyCode::Char('l') => app.toggle_favorite_selected(),
        KeyCode::Char('L') => app.toggle_fav_only(),
        KeyCode::Char('t') => app.jump_to_current(),
        KeyCode::Char('b') => app.mode = Mode::AudioInfo,
        KeyCode::Enter => app.play_selected(),
        KeyCode::Char(' ') => app.player.toggle_pause(),
        KeyCode::Char('n') => app.next(),
        KeyCode::Char('p') => app.prev(),
        KeyCode::Right | KeyCode::Char('f') => {
            app.player.seek_by(if shift { 30.0 } else { 5.0 });
        }
        KeyCode::Left => {
            app.player.seek_by(if shift { -30.0 } else { -5.0 });
        }
        KeyCode::Char('-') | KeyCode::Char('_') => {
            let v = app.player.volume();
            app.player.set_volume(v - 0.05);
        }
        KeyCode::Char('=') | KeyCode::Char('+') => {
            let v = app.player.volume();
            app.player.set_volume(v + 0.05);
        }
        KeyCode::Char('s') => {
            app.shuffle = !app.shuffle;
            app.message = Some(format!(
                "shuffle {}",
                if app.shuffle { "on" } else { "off" }
            ));
        }
        KeyCode::Char('r') => {
            app.repeat = app.repeat.cycle();
            app.message = Some(format!("repeat: {}", app.repeat.label()));
        }
        KeyCode::Char('/') => {
            app.mode = Mode::Search;
        }
        KeyCode::Char('R') => match app.source {
            Source::Local => app.rescan(music_path),
            Source::YouTube => app.reload_cache(),
            Source::Addon(_) => app.reload_addons(),
        },
        KeyCode::Char('c') | KeyCode::Char('C') => app.cycle_view(),
        KeyCode::Esc => {
            if !app.search.is_empty() {
                app.set_search(String::new());
            } else {
                // Back out of catalog drill-down / catalog view.
                app.catalog_back();
            }
        }
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};
    use std::io::Write as _;

    fn silent_wav(dir: &std::path::Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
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
    }

    #[test]
    fn keyboard_moves_selection_and_enter_plays() {
        let dir = std::env::temp_dir().join("bitchord-test-keys");
        let a = silent_wav(&dir, "a.wav");
        let b = silent_wav(&dir, "b.wav");
        let tracks = [a, b]
            .iter()
            .map(|p| crate::library::Track {
                path: p.clone(),
                title: p.file_stem().unwrap().to_string_lossy().into_owned(),
                artist: String::new(),
                album: String::new(),
                duration_secs: Some(1.0),
                source: crate::library::TrackSource::Local,
                detail: String::new(),
                art_url: String::new(),
            })
            .collect();
        let mut app = App::new(tracks, dir.to_string_lossy().into_owned(), false, 1.0);
        assert_eq!(app.visible_len(), 2, "fixture tracks not visible");

        handle_key(&mut app, &dir, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.selected, 1, "Down did not move selection");
        handle_key(&mut app, &dir, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.selected, 0, "Up did not move selection");
        handle_key(&mut app, &dir, KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(app.selected, 1, "j did not move selection");
        handle_key(&mut app, &dir, KeyCode::Char('k'), KeyModifiers::NONE);
        assert_eq!(app.selected, 0, "k did not move selection");

        handle_key(&mut app, &dir, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            app.current_track().is_some_and(|t| t.title == "a"),
            "Enter did not start the selected track"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
