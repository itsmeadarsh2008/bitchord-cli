//! BitChord CLI — a terminal music player (Ratatui + Symphonia).
//!
//! Browse and play a local music library from the terminal: Symphonia
//! decodes (mp3/flac/ogg/opus/wav/m4a/…), CPAL plays, Ratatui renders.

mod addons;
mod app;
mod art;
mod mpv;
mod library;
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
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use app::{App, Mode, RepeatMode, Source};

/// BitChord in your terminal: a local-library music player.
#[derive(Debug, Parser)]
#[command(name = "bitchord", version, about = "BitChord CLI — terminal music player")]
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

/// Main loop: poll input, pump the player, redraw at ~10 fps.
fn run_tui(app: &mut App, music_path: &PathBuf) -> anyhow::Result<()> {
    enable_raw_mode().context("cannot enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("cannot enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("cannot init terminal")?;
    // Query graphics support before the event loop reads stdin.
    app.init_art_picker();

    let result = run_loop(&mut terminal, app, music_path);

    // Always restore the terminal, even after an error.
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);

    result
}

fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    music_path: &PathBuf,
) -> anyhow::Result<()> {
    loop {
        app.pump_events();
        terminal
            .draw(|frame| ui::draw(frame, app))
            .context("cannot draw UI")?;

        if app.kitty_clear_pending {
            app.kitty_clear_pending = false;
            use std::io::Write as _;
            let _ = terminal
                .backend_mut()
                .write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\");
        }

        if event::poll(Duration::from_millis(100)).context("cannot poll input")? {
            match event::read().context("cannot read input")? {
                Event::Key(key) if key.kind != event::KeyEventKind::Release => {
                    if handle_key(app, music_path, key.code, key.modifiers) {
                        return Ok(());
                    }
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
}

/// Handle one keypress. Returns true when the app should quit.
fn handle_key(
    app: &mut App,
    music_path: &PathBuf,
    code: KeyCode,
    mods: KeyModifiers,
) -> bool {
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
        KeyCode::Char('g') => app.move_top(),
        KeyCode::Char('G') => app.move_bottom(),
        KeyCode::Enter => app.play_selected(),
        KeyCode::Char(' ') => app.player.toggle_pause(),
        KeyCode::Char('n') => app.next(),
        KeyCode::Char('p') => app.prev(),
        KeyCode::Right | KeyCode::Char('f') => {
            app.player.seek_by(if shift { 30.0 } else { 5.0 });
        }
        KeyCode::Left | KeyCode::Char('b') => {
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
        KeyCode::Esc => {
            if !app.search.is_empty() {
                app.set_search(String::new());
            }
        }
        _ => {}
    }
    false
}
