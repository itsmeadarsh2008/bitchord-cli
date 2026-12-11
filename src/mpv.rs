//! mpv streaming backend for remote playback (YouTube watch URLs, …).
//!
//! Local files keep playing through the Symphonia + CPAL pipeline. Remote
//! audio instead spawns `mpv --no-video` with an IPC socket, so seeking,
//! pausing, volume and format support come from mpv — no downloads, no
//! container restrictions, no throttled-format whack-a-mole.
//!
//! One worker thread owns the socket: it forwards [`MpvCmd`]s and polls
//! `time-pos` / `duration` / `eof-reached` / `pause` every 250 ms, mirroring
//! them into shared atomics. Track end and fatal errors travel over the same
//! event channel the Symphonia decoder uses, so the app pumps one queue.
//!
//! The binary is `mpv` on `PATH`, overridable with `MPV_BIN` (tests inject
//! a fake that speaks just enough IPC).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use anyhow::{Context, Result};

/// Poll interval for position/end state.
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Give mpv this long to bind its IPC socket.
const CONNECT_RETRIES: usize = 30;
const CONNECT_GAP: Duration = Duration::from_millis(100);

/// Commands sent to the mpv worker thread.
#[derive(Debug, Clone)]
pub enum MpvCmd {
    TogglePause,
    SeekBy(f64),
    SeekTo(f64),
    SetVolume(f32),
    Quit,
}

/// Events flowing back to the player (same channel as decoder events).
#[derive(Debug, Clone)]
pub enum MpvEvent {
    /// Track finished (mpv reports EOF).
    Ended,
    /// Something failed; human-readable message.
    Error(String),
}

/// Position/state mirrored from mpv, readable without touching the socket.
pub struct MpvShared {
    /// Last known position, milliseconds. `u64::MAX` = unknown yet.
    pos_ms: AtomicU64,
    /// Last known duration, milliseconds.
    dur_ms: AtomicU64,
    has_dur: AtomicBool,
    paused: AtomicBool,
    /// Set when the handle is torn down so socket errors exit silently.
    dead: AtomicBool,
}

impl MpvShared {
    fn new() -> Self {
        Self {
            pos_ms: AtomicU64::new(u64::MAX),
            dur_ms: AtomicU64::new(0),
            has_dur: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            dead: AtomicBool::new(false),
        }
    }

    pub fn position_secs(&self) -> f64 {
        match self.pos_ms.load(Ordering::Relaxed) {
            u64::MAX => 0.0,
            ms => ms as f64 / 1000.0,
        }
    }

    #[allow(dead_code)]
    pub fn duration_secs(&self) -> Option<f64> {
        self.has_dur
            .load(Ordering::Relaxed)
            .then(|| self.dur_ms.load(Ordering::Relaxed) as f64 / 1000.0)
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Local override (optimistic UI flip); the poll loop confirms it.
    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Relaxed);
    }
}

impl std::fmt::Debug for MpvShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MpvShared")
            .field("pos_secs", &self.position_secs())
            .field("paused", &self.paused())
            .finish_non_exhaustive()
    }
}

/// Handle to a running mpv instance. Dropping kills the process.
#[derive(Debug)]
pub struct MpvHandle {
    child: Option<std::process::Child>,
    cmd_tx: mpsc::Sender<MpvCmd>,
    pub shared: Arc<MpvShared>,
    // Kept alive; the worker exits itself on Quit / dead / socket loss.
    _worker: Option<std::thread::JoinHandle<()>>,
    sock_path: std::path::PathBuf,
    log_path: std::path::PathBuf,
}

impl MpvHandle {
    /// Spawn mpv for `url` (watch URL or direct media URL) with an IPC
    /// socket at `sock_path`. Returns the handle plus a receiver for events.
    /// mpv also writes `--log-file` output next to the socket so failures
    /// can report the real cause (403s, missing backends, …).
    pub fn spawn(
        url: &str,
        sock_path: std::path::PathBuf,
    ) -> Result<(Self, mpsc::Receiver<MpvEvent>)> {
        Self::spawn_with_auth(url, sock_path, false)
    }

    /// Like [`MpvHandle::spawn`], but `use_auth = true` spends the
    /// configured cookies. Signed-in TV extraction is the only path that
    /// gets full-length media on throttled networks; anonymous URLs are cut
    /// off after roughly a minute. Public streams that refuse the session
    /// can still fall back to [`MpvHandle::spawn`].
    pub fn spawn_with_auth(
        url: &str,
        sock_path: std::path::PathBuf,
        use_auth: bool,
    ) -> Result<(Self, mpsc::Receiver<MpvEvent>)> {
        let bin = std::env::var("MPV_BIN").unwrap_or_else(|_| "mpv".to_string());
        let _ = std::fs::remove_file(&sock_path);
        let log_path = sock_path.with_extension("log");
        let _ = std::fs::remove_file(&log_path);
        let mut cmd = std::process::Command::new(&bin);
        cmd.args([
            "--no-video",
            "--no-terminal",
            "--audio-display=no",
            "--idle=yes",
            "--no-input-default-bindings",
            "--no-config",
        ])
        .arg(format!("--input-ipc-server={}", sock_path.display()))
        .arg(format!("--log-file={}", log_path.display()));
        // The session, JS challenge solver and PO tokens ride along to
        // yt-dlp untouched. One `-append` per key: a comma-separated
        // raw-options value would split the commas in a PO token list and
        // keep only the last value per key.
        if use_auth {
            if let Some(cookies) = crate::ytmusic::cookie_file() {
                cmd.arg(format!("--ytdl-raw-options-append=cookies={cookies}"));
            }
        }
        if let Some(runtime) = crate::ytmusic::js_runtime() {
            cmd.arg(format!("--ytdl-raw-options-append=js-runtimes={runtime}"));
            cmd.arg("--ytdl-raw-options-append=remote-components=ejs:github");
        }
        if let Some(extractor_args) = crate::ytmusic::ytdlp_extractor_args() {
            cmd.arg(format!(
                "--ytdl-raw-options-append=extractor-args={extractor_args}"
            ));
        }
        let mut child = cmd
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .with_context(|| format!("cannot run {bin} (is mpv installed?)"))?;

        // Wait for the socket to appear.
        let mut sock = None;
        for _ in 0..CONNECT_RETRIES {
            if child.try_wait().ok().flatten().is_some() {
                anyhow::bail!("mpv exited immediately (bad URL or missing backend?)");
            }
            match UnixStream::connect(&sock_path) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(_) => std::thread::sleep(CONNECT_GAP),
            }
        }
        let sock = sock.context("mpv did not open its IPC socket in time")?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<MpvCmd>();
        let (event_tx, event_rx) = mpsc::channel::<MpvEvent>();
        let shared = Arc::new(MpvShared::new());
        let worker_shared = Arc::clone(&shared);
        let worker_log = log_path.clone();
        let worker = std::thread::Builder::new()
            .name("bitchord-mpv".to_string())
            .spawn(move || worker_loop(sock, cmd_rx, event_tx, worker_shared, worker_log))
            .ok();

        Ok((
            Self {
                child: Some(child),
                cmd_tx,
                shared,
                _worker: worker,
                sock_path,
                log_path,
            },
            event_rx,
        ))
    }

    pub fn send(&self, cmd: MpvCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Mark dead and kill the process. The worker exits silently on the
    /// following socket error.
    pub fn kill(&mut self) {
        self.shared.dead.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(MpvCmd::Quit);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.sock_path);
        let _ = std::fs::remove_file(&self.log_path);
    }
}

impl Drop for MpvHandle {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Default socket path for one mpv instance.
pub fn default_sock_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("bitchord-mpv-{}.sock", std::process::id()))
}

fn worker_loop(
    sock: UnixStream,
    cmd_rx: mpsc::Receiver<MpvCmd>,
    event_tx: mpsc::Sender<MpvEvent>,
    shared: Arc<MpvShared>,
    log_path: std::path::PathBuf,
) {
    let reader_sock = match sock.try_clone() {
        Ok(s) => s,
        Err(e) => {
            if !shared.dead.load(Ordering::Relaxed) {
                let _ = event_tx.send(MpvEvent::Error(format!("mpv IPC failed: {e}")));
            }
            return;
        }
    };
    let mut writer = sock;
    let mut reader = BufReader::new(reader_sock);
    if let Err(e) = writer.set_write_timeout(Some(Duration::from_secs(2))) {
        let _ = e;
    }
    if let Err(e) = reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(2)))
    {
        let _ = e;
    }

    let mut request_id: u64 = 1;
    let mut line = String::new();
    // Latch: have we ever seen a loaded position? Guards the idle check
    // below against the brief unloaded window right after spawn.
    let mut started = false;
    // Consecutive ticks idle without ever starting: unplayable input.
    let mut idle_streak = 0u32;

    loop {
        // 1. Commands first so pause/seek feel instant.
        let mut quit = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                MpvCmd::Quit => {
                    quit = true;
                    break;
                }
                MpvCmd::TogglePause => {
                    let p = !shared.paused.load(Ordering::Relaxed);
                    send_cmd(
                        &mut writer,
                        &mut request_id,
                        &["set_property", "pause", if p { "yes" } else { "no" }],
                    );
                    // Mirror immediately so the UI flips this tick; the
                    // poll below keeps it honest if mpv disagrees.
                    shared.set_paused(p);
                }
                MpvCmd::SeekBy(d) => {
                    send_cmd(
                        &mut writer,
                        &mut request_id,
                        &["seek", &d.to_string(), "relative"],
                    );
                }
                MpvCmd::SeekTo(t) => {
                    send_cmd(
                        &mut writer,
                        &mut request_id,
                        &["seek", &t.to_string(), "absolute"],
                    );
                }
                MpvCmd::SetVolume(v) => {
                    let pct = (v * 100.0).clamp(0.0, 100.0).round() as i64;
                    send_cmd(
                        &mut writer,
                        &mut request_id,
                        &["set_property", "volume", &pct.to_string()],
                    );
                }
            }
        }
        if quit {
            break;
        }

        // 2. Poll state. End of track is `eof-reached`, or — since mpv
        // unloads to idle (all properties go null) — having started and
        // then finding the player idle.
        {
            let ids = [
                send_query(&mut writer, &mut request_id, "time-pos"),
                send_query(&mut writer, &mut request_id, "duration"),
                send_query(&mut writer, &mut request_id, "eof-reached"),
                send_query(&mut writer, &mut request_id, "pause"),
                send_query(&mut writer, &mut request_id, "idle-active"),
            ];
            let mut got = [None, None, None, None, None];
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        // mpv died or the socket broke: report once, unless
                        // this handle was torn down on purpose.
                        if !shared.dead.load(Ordering::Relaxed) {
                            let _ = event_tx
                                .send(MpvEvent::Error("mpv closed its IPC socket".to_string()));
                        }
                        return;
                    }
                    Ok(_) => {}
                }
                let v: serde_json::Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(_) => continue, // event or noise: ignore
                };
                // Response? (events carry "event", responses "request_id".)
                let rid = v.get("request_id").and_then(|r| r.as_u64());
                match rid {
                    Some(r) if ids.contains(&r) => {
                        let i = ids.iter().position(|&x| x == r).unwrap();
                        got[i] = Some(v);
                        if got.iter().all(|g| g.is_some()) {
                            break;
                        }
                    }
                    _ => continue, // mpv event or stale response: ignore
                }
            }

            if let Some(v) = got[0].take() {
                if let Some(pos) = v.get("data").and_then(|d| d.as_f64()) {
                    if pos.is_finite() && pos >= 0.0 {
                        shared
                            .pos_ms
                            .store((pos * 1000.0) as u64, Ordering::Relaxed);
                        started = true;
                    }
                }
            }
            if let Some(v) = got[1].take() {
                match v.get("data").and_then(|d| d.as_f64()) {
                    Some(d) if d.is_finite() && d > 0.0 => {
                        shared.dur_ms.store((d * 1000.0) as u64, Ordering::Relaxed);
                        shared.has_dur.store(true, Ordering::Relaxed);
                    }
                    _ => shared.has_dur.store(false, Ordering::Relaxed),
                }
            }
            let eof = got[2]
                .take()
                .and_then(|v| v.get("data").and_then(|d| d.as_bool()))
                .unwrap_or(false);
            if let Some(v) = got[3].take() {
                if let Some(p) = v.get("data").and_then(|d| d.as_bool()) {
                    shared.paused.store(p, Ordering::Relaxed);
                }
            }
            let idle = got[4]
                .take()
                .and_then(|v| v.get("data").and_then(|d| d.as_bool()))
                .unwrap_or(false);
            if eof || (started && idle) {
                let _ = event_tx.send(MpvEvent::Ended);
                return;
            }
            if idle && !started {
                // Loaded nothing for a while: bad URL, missing backend,
                // throttled media, or a login wall. Pull mpv's own diagnosis
                // from its log.
                idle_streak += 1;
                if idle_streak >= 10 {
                    let detail = tail_log(&log_path)
                        .unwrap_or_else(|| "bad URL or unsupported input".to_string());
                    let hint = crate::ytmusic::auth_hint(&detail);
                    let _ = event_tx.send(MpvEvent::Error(format!(
                        "mpv could not play this ({detail}{hint})"
                    )));
                    return;
                }
            } else {
                idle_streak = 0;
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

fn send_cmd(writer: &mut UnixStream, next_id: &mut u64, args: &[&str]) -> u64 {
    let id = *next_id;
    *next_id += 1;
    let msg = serde_json::json!({ "command": args, "request_id": id });
    let _ = writer.write_all(format!("{msg}\n").as_bytes());
    id
}

fn send_query(writer: &mut UnixStream, next_id: &mut u64, prop: &str) -> u64 {
    send_cmd(writer, next_id, &["get_property", prop])
}

/// Best-effort diagnosis from mpv's log file: last telling line, capped.
/// Prefers lines mentioning errors, HTTP failures, or missing pieces — the
/// things that actually explain an unload that never started.
fn tail_log(path: &std::path::Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let lines: Vec<&str> = content
        .lines()
        .map(strip_log_prefix)
        .filter(|l| !l.is_empty())
        .collect();
    // Prefer a named cause (HTTP status, denial) over generic chatter,
    // scanning from the end; fall back to any error-ish line, then anything.
    let rank = |l: &str| {
        let lower = l.to_lowercase();
        let hit = |keys: &[&str]| keys.iter().any(|k| lower.contains(k));
        // yt-dlp's own extractor error explains why mpv fell back to
        // treating the URL as a file ("Failed to recognize file format") —
        // keep it, even though that generic line comes later in the log.
        if hit(&[
            "error: [youtube]",
            "requested format is not available",
            "page needs to be reloaded",
        ]) {
            4
        } else if hit(&["youtube-dl failed"]) {
            3
        } else if hit(&["http error", "403", "404", "forbidden", "denied", "sign in"]) {
            2
        } else if hit(&[
            "error",
            "failed",
            "unavailable",
            "no video",
            "could not",
            "timed out",
        ]) {
            1
        } else {
            0
        }
    };
    // Forward scan: max_by_key keeps the *last* top-ranked line, i.e. the
    // most recent named cause.
    let picked = lines
        .iter()
        .max_by_key(|l| rank(l))
        .copied()
        .filter(|l| rank(l) > 0)
        .or_else(|| lines.last().copied())?;
    // Cap length for the footer.
    let short: String = picked.chars().take(220).collect();
    if short.trim().is_empty() {
        None
    } else {
        Some(short)
    }
}

/// Strip mpv's `[timestamp][level][module]` prefixes down to the message.
fn strip_log_prefix(mut line: &str) -> &str {
    loop {
        let t = line.trim_start();
        if !t.starts_with('[') {
            break;
        }
        match t.find(']') {
            Some(i) => line = t[i + 1..].trim_start(),
            None => break,
        }
    }
    line.trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mpv_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::test_support::MPV_BIN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Fake mpv: speaks just enough IPC for the worker (time-pos advances
    /// ~realtime, then unloads to idle). Usage:
    /// `MPV_BIN=<script>`, argv: `... --input-ipc-server=<sock> <url>`.
    /// Dumps argv to $MPV_ARGLOG when set (for arg-passthrough tests).
    const FAKE_MPV: &str = r#"#!/usr/bin/env python3
import json, os, socket, sys, time
arglog = os.environ.get("MPV_ARGLOG")
if arglog:
    open(arglog, "w").write("\n".join(sys.argv[1:]) + "\n")
sock_path = None
for a in sys.argv[1:]:
    if a.startswith("--input-ipc-server="):
        sock_path = a.split("=", 1)[1]
if os.path.exists(sock_path):
    os.unlink(sock_path)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(1)
srv.settimeout(10)
conn, _ = srv.accept()
conn.settimeout(5)
f = conn.makefile("r")
t0 = time.time()
paused = False
for raw in f:
    try:
        msg = json.loads(raw)
    except Exception:
        continue
    rid = msg.get("request_id", 0)
    cmd = msg.get("command", [])
    if not isinstance(cmd, list) or not cmd:
        continue
    if cmd[0] == "get_property":
        prop = cmd[1] if len(cmd) > 1 else ""
        el = 0.0 if paused else time.time() - t0
        # Like real mpv with --idle: after the "track" ends the player
        # unloads (positions go null) and reports idle.
        finished = el > 1.2
        if prop == "time-pos":
            data = None if finished else min(el, 5.0)
        elif prop == "duration":
            data = None if finished else 5.0
        elif prop == "eof-reached":
            data = False
        elif prop == "idle-active":
            data = finished
        elif prop == "pause":
            data = paused
        else:
            data = None
        conn.sendall((json.dumps({"request_id": rid, "error": "success", "data": data}) + "\n").encode())
    elif cmd[0] == "set_property" and len(cmd) > 2:
        if cmd[1] == "pause":
            paused = cmd[2] in ("yes", True)
        conn.sendall((json.dumps({"request_id": rid, "error": "success"}) + "\n").encode())
    elif cmd[0] == "seek":
        conn.sendall((json.dumps({"request_id": rid, "error": "success"}) + "\n").encode())
"#;

    fn fake_mpv(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-mpv");
        std::fs::write(&path, FAKE_MPV).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn streams_advance_pause_and_end() {
        let _guard = mpv_guard();
        let dir = std::env::temp_dir().join("bitchord-test-mpv");
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("MPV_BIN", fake_mpv(&dir));
        let sock = dir.join("t.sock");

        let (mut handle, rx) = MpvHandle::spawn("https://example.invalid/x", sock).expect("spawn");
        // Position advances on its own clock.
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            handle.shared.position_secs() > 0.0,
            "position should advance"
        );
        // Pause round-trips through the worker.
        handle.send(MpvCmd::TogglePause);
        std::thread::sleep(Duration::from_millis(600));
        assert!(handle.shared.paused(), "pause should stick");
        handle.send(MpvCmd::TogglePause);
        // Seeks don't error the worker out of existence.
        handle.send(MpvCmd::SeekBy(5.0));
        handle.send(MpvCmd::SetVolume(0.5));
        // Fake flips eof-reached after ~1.2s of *unpaused* time.
        let mut ended = false;
        for _ in 0..40 {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(MpvEvent::Ended) => {
                    ended = true;
                    break;
                }
                Ok(MpvEvent::Error(e)) => panic!("unexpected mpv error: {e}"),
                Err(_) => {}
            }
        }
        assert!(ended, "expected Ended from fake mpv");
        handle.kill();
        std::env::remove_var("MPV_BIN");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Needs a real mpv binary. Local file only — no network.
    #[test]
    #[ignore]
    fn real_mpv_plays_local_file() {
        use std::io::Write;
        let _guard = mpv_guard();
        let dir = std::env::temp_dir().join("bitchord-test-mpv-real");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("tone.wav");
        let rate = 8000u32;
        let n = rate as usize; // 1s mono 16-bit
        let mut f = std::fs::File::create(&wav).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + n as u32 * 2).to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap();
        f.write_all(&rate.to_le_bytes()).unwrap();
        f.write_all(&(rate * 2).to_le_bytes()).unwrap();
        f.write_all(&2u16.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&(n as u32 * 2).to_le_bytes()).unwrap();
        f.write_all(&vec![0u8; n * 2]).unwrap();
        drop(f);

        std::env::remove_var("MPV_BIN"); // real binary, not the fake
        let sock = dir.join("real.sock");
        let (mut handle, rx) =
            MpvHandle::spawn(wav.to_str().unwrap(), sock).expect("real mpv spawn");
        let mut ended = false;
        for _ in 0..60 {
            if handle.shared.position_secs() > 0.0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            handle.shared.position_secs() > 0.0,
            "real mpv should report position"
        );
        for _ in 0..60 {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(MpvEvent::Ended) => {
                    ended = true;
                    break;
                }
                Ok(MpvEvent::Error(e)) => panic!("real mpv error: {e}"),
                Err(_) => {}
            }
        }
        assert!(ended, "1s file should end");
        handle.kill();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Fake mpv that never loads anything: always idle, no position.
    /// The worker must give up with an Error, not hang.
    const NEVER_LOADS: &str = r#"#!/usr/bin/env python3
import json, os, socket, sys
arglog = os.environ.get("MPV_ARGLOG")
if arglog:
    open(arglog, "w").write("\n".join(sys.argv[1:]) + "\n")
sock_path = None
for a in sys.argv[1:]:
    if a.startswith("--input-ipc-server="):
        sock_path = a.split("=", 1)[1]
if os.path.exists(sock_path):
    os.unlink(sock_path)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(1)
srv.settimeout(10)
conn, _ = srv.accept()
conn.settimeout(5)
f = conn.makefile("r")
for raw in f:
    try:
        msg = json.loads(raw)
    except Exception:
        continue
    rid = msg.get("request_id", 0)
    cmd = msg.get("command", [])
    if not isinstance(cmd, list) or not cmd or cmd[0] != "get_property":
        continue
    prop = cmd[1] if len(cmd) > 1 else ""
    data = True if prop == "idle-active" else None
    conn.sendall((json.dumps({"request_id": rid, "error": "success", "data": data}) + "\n").encode())
"#;

    #[test]
    fn never_loading_stream_errors_instead_of_hanging() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = mpv_guard();
        let dir = std::env::temp_dir().join("bitchord-test-mpv-never");
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-never");
        std::fs::write(&fake, NEVER_LOADS).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("MPV_BIN", &fake);
        let sock = dir.join("never.sock");

        let (mut handle, rx) = MpvHandle::spawn("https://example.invalid/x", sock).expect("spawn");
        let mut failed = None;
        for _ in 0..40 {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(MpvEvent::Error(e)) => {
                    failed = Some(e);
                    break;
                }
                Ok(MpvEvent::Ended) => panic!("unexpected Ended for a stream that never loads"),
                Err(_) => {}
            }
        }
        let msg = failed.expect("expected an Error, not a hang");
        assert!(msg.contains("could not play"), "{msg}");
        handle.kill();
        std::env::remove_var("MPV_BIN");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tail_log_prefers_the_telling_line() {
        let dir = std::env::temp_dir().join("bitchord-test-mpv-log");
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("x.log");
        std::fs::write(
            &log,
            "[   0.001][i][cplayer] starting up\n[   1.002][v][ytdl_hook] resolving\n[   2.047][e][curl] HTTP error 403\n[   2.048][e][timeline] done\n",
        )
        .unwrap();
        let picked = tail_log(&log).expect("log line");
        assert_eq!(picked, "HTTP error 403");
        assert!(!tail_log(&dir.join("missing.log")).is_some());

        // The extractor error is the root cause; the generic "Failed to
        // recognize file format" that follows is a symptom.
        std::fs::write(
            &log,
            "[   0.001][v][ytdl_hook] resolving\n[   2.044][e][ytdl_hook] ERROR: [youtube] abc: Requested format is not available. Use --list-formats for a list of available formats\n[   2.045][e][ytdl_hook] youtube-dl failed: unexpected error occurred\n[   2.046][e][cplayer] Failed to recognize file format.\n",
        )
        .unwrap();
        assert_eq!(
            tail_log(&log).unwrap(),
            "ERROR: [youtube] abc: Requested format is not available. Use --list-formats for a list of available formats"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn auth_env_reaches_mpv_args() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = mpv_guard();
        // These env vars are also used by the ytmusic tests.
        let _env = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join("bitchord-test-mpv-args");
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-args");
        std::fs::write(&fake, NEVER_LOADS).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("MPV_BIN", &fake);
        let arglog = dir.join("argv.txt");
        std::env::set_var("MPV_ARGLOG", &arglog);
        std::env::set_var("BITCHORD_COOKIES", "/tmp/test-cookies.txt");
        std::env::set_var("BITCHORD_PO_TOKEN", "web.gvs+TOK123");
        std::env::set_var("BITCHORD_JS_RUNTIME", "node");
        let sock = dir.join("args.sock");
        // NEVER_LOADS never starts playback; we only need it alive long
        // enough to record argv, then tear down. This is the signed-in
        // path used for full-length playback.
        let (mut handle, _rx) =
            MpvHandle::spawn_with_auth("https://example.invalid/x", sock, true).expect("spawn");
        let mut args = String::new();
        for _ in 0..50 {
            if let Ok(text) = std::fs::read_to_string(&arglog) {
                if !text.trim().is_empty() {
                    args = text;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        handle.kill();
        std::env::remove_var("MPV_BIN");
        std::env::remove_var("MPV_ARGLOG");
        std::env::remove_var("BITCHORD_COOKIES");
        std::env::remove_var("BITCHORD_PO_TOKEN");
        std::env::remove_var("BITCHORD_JS_RUNTIME");
        assert!(
            args.contains("--ytdl-raw-options-append=cookies=/tmp/test-cookies.txt"),
            "cookies missing from mpv invocation:\n{args}"
        );
        // The old `-tv_downgraded` workaround broke the modern TV client;
        // the extractor args must only carry the PO token.
        assert!(
            args.contains(
                "--ytdl-raw-options-append=extractor-args=youtube:po_token=web.gvs+TOK123"
            ),
            "PO token missing from mpv invocation:\n{args}"
        );
        assert!(
            !args.contains("player_client="),
            "stale player-client override still present:\n{args}"
        );
        // YouTube's current player needs yt-dlp's challenge solver.
        assert!(
            args.contains("--ytdl-raw-options-append=js-runtimes=node"),
            "JS runtime missing from mpv invocation:\n{args}"
        );
        assert!(
            args.contains("--ytdl-raw-options-append=remote-components=ejs:github"),
            "EJS solver missing from mpv invocation:\n{args}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Plain `spawn` (the default) must omit cookies, but PO tokens are
    /// still useful without a session.
    #[test]
    fn default_mpv_spawn_is_anonymous() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = mpv_guard();
        let _env = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join("bitchord-test-mpv-anon-args");
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-anon-args");
        std::fs::write(&fake, NEVER_LOADS).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("MPV_BIN", &fake);
        let arglog = dir.join("argv.txt");
        std::env::set_var("MPV_ARGLOG", &arglog);
        std::env::set_var("BITCHORD_COOKIES", "/tmp/test-cookies.txt");
        std::env::set_var("BITCHORD_PO_TOKEN", "web.gvs+TOK123");
        let sock = dir.join("anon.sock");
        let (mut handle, _rx) = MpvHandle::spawn("https://example.invalid/x", sock).expect("spawn");
        let mut args = String::new();
        for _ in 0..50 {
            if let Ok(text) = std::fs::read_to_string(&arglog) {
                if !text.trim().is_empty() {
                    args = text;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        handle.kill();
        std::env::remove_var("MPV_BIN");
        std::env::remove_var("MPV_ARGLOG");
        std::env::remove_var("BITCHORD_COOKIES");
        std::env::remove_var("BITCHORD_PO_TOKEN");
        assert!(
            !args.contains("cookies="),
            "default spawn kept cookies:\n{args}"
        );
        assert!(
            !args.contains("player_client="),
            "default spawn kept the signed-in client override:\n{args}"
        );
        assert!(
            args.contains(
                "--ytdl-raw-options-append=extractor-args=youtube:po_token=web.gvs+TOK123"
            ),
            "po token dropped from the anonymous spawn:\n{args}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_binary_is_a_clean_error() {
        let _guard = mpv_guard();
        std::env::set_var("MPV_BIN", "/nonexistent/mpv-binary-xyz");
        let sock = std::env::temp_dir().join("bitchord-test-mpv-missing.sock");
        let err = MpvHandle::spawn("https://example.invalid/x", sock).unwrap_err();
        assert!(err.to_string().contains("mpv"), "{err:#}");
        std::env::remove_var("MPV_BIN");
    }
}
