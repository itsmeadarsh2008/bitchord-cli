//! Audio playback backend: Symphonia decodes, CPAL plays.
//!
//! Design: one decoder thread owns the Symphonia pipeline per track. Decoded
//! audio is resampled (linear) to the output device's native rate/channels
//! and pushed into a shared queue that the CPAL callback drains. Position is
//! measured from samples actually consumed by the callback, so the progress
//! bar tracks what you hear, not what is decoded.
//!
//! When no output device exists (headless/CI), the player falls back to a
//! silent "dummy" mode that still advances position on a timer so the TUI
//! and its tests keep working.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::library::Track;
use crate::mpv::{MpvCmd, MpvEvent, MpvHandle};

/// Default volume (0.0–1.0 scale; values above 1.0 amplify).
pub const DEFAULT_VOLUME: f32 = 1.0;
/// Seconds of decoded audio buffered ahead of the output.
const BUFFER_AHEAD_SECS: usize = 6;

/// Commands sent to the decoder thread.
enum Command {
    Play(Track),
    Stop,
    SeekTo(f64),
    SeekBy(f64),
    Quit,
}

/// Events flowing from the decoder thread to the app.
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    /// Current track finished playing.
    Ended,
    /// Something failed; carries a human-readable message.
    Error(String),
}

/// Queue shared between the decoder thread and the CPAL callback.
struct SharedQueue {
    /// Interleaved f32 samples at the output rate/channels.
    buf: Mutex<VecDeque<f32>>,
    /// Output frame count at which the track is fully drained (set at EOF).
    end_target: Mutex<Option<u64>>,
    /// Frames consumed by the output callback since track start.
    frames_played: AtomicU64,
    paused: AtomicBool,
    /// f32 bits, so the callback stays lock-free.
    volume_bits: AtomicU32,
    out_rate: u32,
    out_channels: u16,
}

impl SharedQueue {
    fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    fn position_secs(&self) -> f64 {
        self.frames_played.load(Ordering::Relaxed) as f64 / self.out_rate.max(1) as f64
    }
}

/// Silent-timer state used when no audio device is available.
struct DummyState {
    current: Option<Track>,
    base_secs: f64,
    started_at: Option<Instant>,
    ended_sent: bool,
}

/// One running mpv stream plus what is needed to retry it anonymously.
struct MpvStream {
    handle: MpvHandle,
    events: mpsc::Receiver<MpvEvent>,
    url: String,
    /// This spawn used the configured session, so a refusal can be retried
    /// anonymously for public videos.
    retry_anonymous: bool,
}

/// The playback backend owned by the app.
pub struct Player {
    cmd_tx: Option<mpsc::Sender<Command>>,
    events: mpsc::Receiver<PlayerEvent>,
    shared: Arc<SharedQueue>,
    dummy: Mutex<DummyState>,
    current: Mutex<Option<Track>>,
    has_output: bool,
    out_label: String,
    /// Active mpv stream, if remote playback is in use.
    mpv: Mutex<Option<MpvStream>>,
    // Held alive for as long as the player lives.
    _stream: Option<cpal::Stream>,
    _worker: Option<std::thread::JoinHandle<()>>,
}

impl Player {
    /// Create the backend, opening the default output device when possible.
    pub fn new() -> Self {
        let (event_tx, events) = mpsc::channel::<PlayerEvent>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();

        match open_output_spec() {
            Some((device, rate, channels, config)) => {
                let shared = Arc::new(SharedQueue {
                    buf: Mutex::new(VecDeque::with_capacity(
                        rate as usize * channels as usize * 2,
                    )),
                    end_target: Mutex::new(None),
                    frames_played: AtomicU64::new(0),
                    paused: AtomicBool::new(false),
                    volume_bits: AtomicU32::new(DEFAULT_VOLUME.to_bits()),
                    out_rate: rate,
                    out_channels: channels,
                });

                let cb_shared = Arc::clone(&shared);
                let stream = device.build_output_stream(
                    &config,
                    move |data: &mut [f32], _| output_callback(data, &cb_shared),
                    |err| eprintln!("bitchord: audio output error: {err}"),
                    None,
                );

                match stream {
                    Ok(stream) => {
                        if stream.play().is_err() {
                            return Self::dummy(events, &shared);
                        }
                        let worker_shared = Arc::clone(&shared);
                        let worker = std::thread::Builder::new()
                            .name("bitchord-decode".to_string())
                            .spawn(move || decoder_loop(cmd_rx, event_tx, worker_shared))
                            .ok();
                        match worker {
                            Some(handle) => {
                                let label = format!("{}Hz {}ch", rate, channels);
                                Self {
                                    cmd_tx: Some(cmd_tx),
                                    events,
                                    shared,
                                    dummy: Mutex::new(DummyState {
                                        current: None,
                                        base_secs: 0.0,
                                        started_at: None,
                                        ended_sent: false,
                                    }),
                                    current: Mutex::new(None),
                                    has_output: true,
                                    out_label: label,
                                    mpv: Mutex::new(None),
                                    _stream: Some(stream),
                                    _worker: Some(handle),
                                }
                            }
                            None => Self::dummy(events, &shared),
                        }
                    }
                    Err(_) => Self::dummy(events, &shared),
                }
            }
            None => {
                let shared = Arc::new(SharedQueue {
                    buf: Mutex::new(VecDeque::new()),
                    end_target: Mutex::new(None),
                    frames_played: AtomicU64::new(0),
                    paused: AtomicBool::new(true),
                    volume_bits: AtomicU32::new(DEFAULT_VOLUME.to_bits()),
                    out_rate: 48_000,
                    out_channels: 2,
                });
                Self::dummy(events, &shared)
            }
        }
    }

    fn dummy(events: mpsc::Receiver<PlayerEvent>, shared: &Arc<SharedQueue>) -> Self {
        Self {
            cmd_tx: None,
            events,
            shared: Arc::clone(shared),
            dummy: Mutex::new(DummyState {
                current: None,
                base_secs: 0.0,
                started_at: None,
                ended_sent: false,
            }),
            current: Mutex::new(None),
            has_output: false,
            out_label: "no audio device".to_string(),
            mpv: Mutex::new(None),
            _stream: None,
            _worker: None,
        }
    }

    /// Stop any mpv stream without touching the local pipeline.
    fn kill_mpv(&self) {
        // Dropping the handle kills the process (see MpvHandle::drop).
        drop(self.mpv.lock().unwrap().take());
    }

    /// Send a command to the active mpv stream, if any.
    fn mpv_send(&self, cmd: MpvCmd) -> bool {
        if let Some(stream) = self.mpv.lock().unwrap().as_ref() {
            stream.handle.send(cmd);
            true
        } else {
            false
        }
    }

    /// Stream `url` through mpv, replacing anything currently playing.
    /// Returns false when mpv could not be started (caller falls back to
    /// download-then-play). The local decoder is parked either way.
    pub fn play_stream(&self, track: &Track, url: &str) -> bool {
        self.kill_mpv();
        // Park the local pipeline so the two backends never overlap.
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(Command::Stop);
        }
        self.shared.frames_played.store(0, Ordering::Relaxed);
        self.shared.buf.lock().unwrap().clear();
        // A session gets the whole track; anonymous stream URLs are capped
        // at roughly a minute of media on throttled networks.
        let signed_in = crate::ytmusic::cookie_file().is_some();
        match MpvHandle::spawn_with_auth(url, crate::mpv::default_sock_path(), signed_in) {
            Ok((handle, events)) => {
                *self.current.lock().unwrap() = Some(track.clone());
                self.shared.paused.store(false, Ordering::Relaxed);
                handle.send(MpvCmd::SetVolume(self.volume()));
                *self.mpv.lock().unwrap() = Some(MpvStream {
                    handle,
                    events,
                    url: url.to_string(),
                    retry_anonymous: signed_in,
                });
                true
            }
            Err(e) => {
                eprintln!("bitchord: {e:#}");
                false
            }
        }
    }

    /// Start playing `track`, replacing anything currently playing.
    pub fn play(&self, track: &Track) {
        self.kill_mpv();
        *self.current.lock().unwrap() = Some(track.clone());
        self.shared.frames_played.store(0, Ordering::Relaxed);
        self.shared.paused.store(false, Ordering::Relaxed);
        *self.shared.end_target.lock().unwrap() = None;
        self.shared.buf.lock().unwrap().clear();

        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(Command::Play(track.clone()));
        } else {
            let mut d = self.dummy.lock().unwrap();
            d.current = Some(track.clone());
            d.base_secs = 0.0;
            d.started_at = Some(Instant::now());
            d.ended_sent = false;
        }
    }

    /// Toggle pause/resume. No-op when nothing is loaded.
    pub fn toggle_pause(&self) {
        if self.current.lock().unwrap().is_none() {
            return;
        }
        if let Some(stream) = self.mpv.lock().unwrap().as_ref() {
            // The worker owns the flag: it computes the target from the
            // last mirrored state, sends it to mpv, and stores the result.
            // Flipping it here too would make the worker invert back.
            stream.handle.send(MpvCmd::TogglePause);
            return;
        }
        if self.has_output {
            let paused = self.shared.paused.load(Ordering::Relaxed);
            self.shared.paused.store(!paused, Ordering::Relaxed);
        } else {
            let mut d = self.dummy.lock().unwrap();
            if let Some(t0) = d.started_at.take() {
                d.base_secs += Instant::now().duration_since(t0).as_secs_f64();
            } else if d.current.is_some() {
                d.started_at = Some(Instant::now());
            }
        }
    }

    /// True when output is held (paused). False with nothing loaded.
    pub fn paused(&self) -> bool {
        if self.current.lock().unwrap().is_none() {
            return false;
        }
        if let Some(stream) = self.mpv.lock().unwrap().as_ref() {
            return stream.handle.shared.paused();
        }
        if self.has_output {
            self.shared.paused.load(Ordering::Relaxed)
        } else {
            self.dummy.lock().unwrap().started_at.is_none()
        }
    }

    /// Stop playback and forget the current track.
    pub fn stop(&self) {
        self.kill_mpv();
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(Command::Stop);
        } else {
            let mut d = self.dummy.lock().unwrap();
            d.current = None;
            d.base_secs = 0.0;
            d.started_at = None;
        }
        *self.current.lock().unwrap() = None;
        self.shared.frames_played.store(0, Ordering::Relaxed);
        self.shared.buf.lock().unwrap().clear();
    }

    /// Seek to an absolute position (seconds, clamped at zero).
    pub fn seek_to(&self, secs: f64) {
        let target = secs.max(0.0);
        if self.mpv_send(MpvCmd::SeekTo(target)) {
            return;
        }
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(Command::SeekTo(target));
        } else {
            let mut d = self.dummy.lock().unwrap();
            d.base_secs = target;
            if d.started_at.is_some() {
                d.started_at = Some(Instant::now());
            }
            d.ended_sent = false;
        }
    }

    /// Seek relative to the current position.
    pub fn seek_by(&self, delta: f64) {
        if self.mpv_send(MpvCmd::SeekBy(delta)) {
            return;
        }
        if self.cmd_tx.is_some() {
            if let Some(tx) = &self.cmd_tx {
                let _ = tx.send(Command::SeekBy(delta));
            }
        } else {
            let pos = self.position_secs();
            self.seek_to(pos + delta);
        }
    }

    /// Set volume on a 0.0–1.5 scale (values above 1.0 amplify).
    pub fn set_volume(&self, v: f32) {
        let v = v.clamp(0.0, 1.5);
        self.shared
            .volume_bits
            .store(v.to_bits(), Ordering::Relaxed);
        self.mpv_send(MpvCmd::SetVolume(v));
    }

    /// Current volume.
    pub fn volume(&self) -> f32 {
        self.shared.volume()
    }

    /// Playback position in seconds.
    pub fn position_secs(&self) -> f64 {
        if let Some(stream) = self.mpv.lock().unwrap().as_ref() {
            return stream.handle.shared.position_secs();
        }
        if self.has_output {
            self.shared.position_secs()
        } else {
            let d = self.dummy.lock().unwrap();
            let mut pos = d.base_secs;
            if let Some(t0) = d.started_at {
                pos += Instant::now().duration_since(t0).as_secs_f64();
            }
            if let Some(t) = d.current.as_ref().and_then(|t| t.duration_secs) {
                pos.min(t)
            } else {
                pos
            }
        }
    }

    /// Drain pending backend events (call once per UI tick).
    pub fn poll_events(&self) -> Vec<PlayerEvent> {
        let mut out: Vec<PlayerEvent> = self.events.try_iter().collect();
        let mut retry_msg: Option<String> = None;
        {
            let mut guard = self.mpv.lock().unwrap();
            if let Some(stream) = guard.as_mut() {
                for e in stream.events.try_iter() {
                    match e {
                        MpvEvent::Ended => out.push(PlayerEvent::Ended),
                        MpvEvent::Error(msg) => {
                            // A stale session should not strand a public
                            // video: one anonymous retry. Genuine network
                            // and solver failures fail either way.
                            if stream.retry_anonymous && crate::ytmusic::session_refused(&msg) {
                                retry_msg = Some(msg);
                            } else {
                                out.push(PlayerEvent::Error(msg));
                            }
                        }
                    }
                }
            }
        }
        if let Some(msg) = retry_msg {
            let old = self.mpv.lock().unwrap().take();
            if let Some(stream) = old {
                let url = stream.url;
                drop(stream.handle);
                match MpvHandle::spawn(&url, crate::mpv::default_sock_path()) {
                    Ok((handle, events)) => {
                        handle.send(MpvCmd::SetVolume(self.volume()));
                        *self.mpv.lock().unwrap() = Some(MpvStream {
                            handle,
                            events,
                            url,
                            retry_anonymous: false,
                        });
                    }
                    Err(e) => out.push(PlayerEvent::Error(format!(
                        "{msg}; anonymous retry failed: {e}"
                    ))),
                }
            }
        }
        if !self.has_output {
            let mut d = self.dummy.lock().unwrap();
            if !d.ended_sent {
                if let Some(track) = d.current.clone() {
                    if let Some(dur) = track.duration_secs {
                        let mut pos = d.base_secs;
                        if let Some(t0) = d.started_at {
                            pos += Instant::now().duration_since(t0).as_secs_f64();
                        }
                        if pos >= dur {
                            d.ended_sent = true;
                            d.started_at = None;
                            out.push(PlayerEvent::Ended);
                        }
                    }
                }
            }
        }
        out
    }

    /// False when running without an audio device (silent timer mode).
    pub fn has_output(&self) -> bool {
        self.has_output
    }

    /// Short label for the output, shown in the TUI footer.
    pub fn out_label(&self) -> String {
        if self.mpv.lock().unwrap().is_some() {
            return "mpv stream".to_string();
        }
        self.out_label.clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        drop(self.mpv.lock().unwrap().take());
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(Command::Quit);
        }
    }
}

/// Pick an f32 output config: the default when it is f32, else the first
/// supported f32 config (preferring 48 kHz).
fn open_output_spec() -> Option<(cpal::Device, u32, u16, cpal::StreamConfig)> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let default = device.default_output_config().ok()?;

    if default.sample_format() == cpal::SampleFormat::F32 {
        let config: cpal::StreamConfig = default.clone().into();
        return Some((device, config.sample_rate.0, config.channels, config));
    }

    for cfg in device.supported_output_configs().ok()? {
        if cfg.sample_format() == cpal::SampleFormat::F32 {
            let min = cfg.min_sample_rate().0;
            let max = cfg.max_sample_rate().0;
            let rate = 48_000u32.clamp(min, max);
            let cfg = cfg.with_sample_rate(cpal::SampleRate(rate));
            let config: cpal::StreamConfig = cfg.clone().into();
            return Some((device, config.sample_rate.0, config.channels, config));
        }
    }
    None
}

/// CPAL data callback: drain the shared queue, applying pause + volume.
/// The position clock advances only by frames actually taken from the queue.
fn output_callback(data: &mut [f32], shared: &SharedQueue) {
    if shared.paused.load(Ordering::Relaxed) {
        data.fill(0.0);
        return;
    }
    let volume = shared.volume();
    let channels = shared.out_channels.max(1) as usize;
    let mut buf = shared.buf.lock().unwrap();
    let mut consumed_frames = 0u64;
    for frame in data.chunks_mut(channels) {
        let n = frame.len();
        if buf.len() < n {
            frame.fill(0.0);
            continue;
        }
        let drained: Vec<f32> = buf.drain(..n).collect();
        for (dst, sample) in frame.iter_mut().zip(drained) {
            *dst = sample * volume;
        }
        consumed_frames += 1;
    }
    if consumed_frames > 0 {
        shared
            .frames_played
            .fetch_add(consumed_frames, Ordering::Relaxed);
    }
}

/// Per-track decode state owned by the worker thread.
struct Active {
    track: Track,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::Decoder>,
    track_id: u32,
    resampler: Resampler,
    eof: bool,
}

/// Linear-interpolating resampler: source-interleaved f32 in, output-rate
/// interleaved f32 out, with channel mapping folded in.
struct Resampler {
    src_rate: u32,
    dst_rate: u32,
    src_ch: usize,
    dst_ch: usize,
    /// Fractional position (in source frames) into the next extended buffer.
    frac: f64,
    /// Last source frame, carried across packets for continuity.
    tail: Vec<f32>,
}

impl Resampler {
    fn new(src_rate: u32, dst_rate: u32, src_ch: usize, dst_ch: usize) -> Self {
        Self {
            src_rate: src_rate.max(1),
            dst_rate: dst_rate.max(1),
            src_ch: src_ch.max(1),
            dst_ch: dst_ch.max(1),
            frac: 0.0,
            tail: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.frac = 0.0;
        self.tail.clear();
    }

    /// Push one decoded packet (interleaved, `frames` source frames) and
    /// return resampled output frames (interleaved, dst channels).
    fn push(&mut self, interleaved: &[f32], frames: usize) -> Vec<f32> {
        if frames == 0 {
            return Vec::new();
        }
        // Extended buffer = previous tail frame + new frames.
        let mut ext: Vec<f32> = Vec::with_capacity((frames + 1) * self.src_ch);
        if self.tail.len() == self.src_ch {
            ext.extend_from_slice(&self.tail);
        }
        ext.extend_from_slice(&interleaved[..frames * self.src_ch]);
        let ext_frames = ext.len() / self.src_ch;

        let step = self.src_rate as f64 / self.dst_rate as f64;
        let mut out = Vec::new();
        let mut i = self.frac;
        while i + 1.0 <= ext_frames as f64 {
            let i0 = i.floor() as usize;
            let alpha = (i - i0 as f64) as f32;
            let a = &ext[i0 * self.src_ch..(i0 + 1) * self.src_ch];
            let b_idx = (i0 + 1).min(ext_frames - 1);
            let b = &ext[b_idx * self.src_ch..(b_idx + 1) * self.src_ch];
            for c in 0..self.dst_ch {
                out.push(lerp_channel(a, b, self.src_ch, self.dst_ch, c, alpha));
            }
            i += step;
        }

        // Carry the final frame into the next packet; rebase the fraction.
        self.tail = ext[(ext_frames - 1) * self.src_ch..].to_vec();
        self.frac = i - (ext_frames as f64 - 1.0);
        out
    }
}

/// Interpolate one output channel from a pair of source frames.
///
/// Mapping: mono duplicates to every channel; stereo-to-mono takes the mean;
/// otherwise channel `c` comes from source channel `c` (zero-padded).
fn lerp_channel(
    a: &[f32],
    b: &[f32],
    src_ch: usize,
    dst_ch: usize,
    out_c: usize,
    alpha: f32,
) -> f32 {
    if src_ch == 1 {
        return a[0] * (1.0 - alpha) + b[0] * alpha;
    }
    if dst_ch == 1 {
        let ma = a.iter().sum::<f32>() / src_ch as f32;
        let mb = b.iter().sum::<f32>() / src_ch as f32;
        return ma * (1.0 - alpha) + mb * alpha;
    }
    let pick = |f: &[f32]| -> f32 {
        if out_c < src_ch {
            f[out_c]
        } else {
            0.0
        }
    };
    pick(a) * (1.0 - alpha) + pick(b) * alpha
}

/// Worker entry point: decode the current track, honour commands.
fn decoder_loop(
    cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<PlayerEvent>,
    shared: Arc<SharedQueue>,
) {
    let mut active: Option<Active> = None;

    loop {
        // Drain all pending commands first so seeks/stops feel instant.
        let mut quit = false;
        // Block for commands while idle (nothing to decode).
        if active.is_none() {
            match cmd_rx.recv() {
                Ok(cmd) => {
                    if matches!(cmd, Command::Quit) {
                        break;
                    }
                    handle_command(cmd, &mut active, &shared, &event_tx);
                    continue;
                }
                Err(_) => break,
            }
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            if matches!(cmd, Command::Quit) {
                quit = true;
                break;
            }
            handle_command(cmd, &mut active, &shared, &event_tx);
        }
        if quit {
            break;
        }

        let Some(a) = active.as_mut() else {
            continue;
        };

        if a.eof {
            // Wait until the callback drains the tail, then report Ended.
            let done = match *shared.end_target.lock().unwrap() {
                Some(t) => shared.frames_played.load(Ordering::Relaxed) >= t,
                None => true,
            };
            if done {
                active = None;
                let _ = event_tx.send(PlayerEvent::Ended);
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
            continue;
        }

        // Backpressure: don't run too far ahead of the output.
        let cap =
            shared.out_rate as usize * shared.out_channels.max(1) as usize * BUFFER_AHEAD_SECS;
        if shared.buf.lock().unwrap().len() >= cap {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        // Decode a small batch per tick to stay responsive to commands.
        let mut hit_eof = false;
        for _ in 0..8 {
            match a.format.next_packet() {
                Ok(packet) => {
                    if packet.track_id() != a.track_id {
                        continue;
                    }
                    match a.decoder.decode(&packet) {
                        Ok(decoded) => push_decoded(&mut a.resampler, decoded, &shared),
                        Err(SymphoniaError::DecodeError(_)) => continue,
                        Err(SymphoniaError::ResetRequired) => {
                            let _ = a.decoder.reset();
                            a.resampler.reset();
                        }
                        Err(e) => {
                            let _ = event_tx.send(PlayerEvent::Error(format!(
                                "decode error in {}: {e}",
                                a.track.file_name()
                            )));
                            hit_eof = true;
                            break;
                        }
                    }
                }
                Err(SymphoniaError::ResetRequired) => {
                    let _ = a.decoder.reset();
                    a.resampler.reset();
                }
                Err(SymphoniaError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    hit_eof = true;
                    break;
                }
                Err(_) => {
                    hit_eof = true;
                    break;
                }
            }
            if shared.buf.lock().unwrap().len() >= cap {
                break;
            }
        }
        if hit_eof {
            a.eof = true;
            let remaining =
                shared.buf.lock().unwrap().len() as u64 / shared.out_channels.max(1) as u64;
            let target = shared.frames_played.load(Ordering::Relaxed) + remaining;
            *shared.end_target.lock().unwrap() = Some(target);
        }
    }
}

fn handle_command(
    cmd: Command,
    active: &mut Option<Active>,
    shared: &Arc<SharedQueue>,
    event_tx: &mpsc::Sender<PlayerEvent>,
) {
    match cmd {
        Command::Quit => {}
        Command::Play(track) => {
            let out_rate = shared.out_rate;
            let out_ch = shared.out_channels.max(1) as usize;
            match open_track(&track, out_rate, out_ch) {
                Ok(a) => {
                    shared.buf.lock().unwrap().clear();
                    *shared.end_target.lock().unwrap() = None;
                    shared.frames_played.store(0, Ordering::Relaxed);
                    shared.paused.store(false, Ordering::Relaxed);
                    *active = Some(a);
                }
                Err(e) => {
                    let _ = event_tx.send(PlayerEvent::Error(format!(
                        "cannot play {}: {e:#}",
                        track.file_name()
                    )));
                    *active = None;
                }
            }
        }
        Command::Stop => {
            *active = None;
            shared.buf.lock().unwrap().clear();
            *shared.end_target.lock().unwrap() = None;
            shared.frames_played.store(0, Ordering::Relaxed);
        }
        Command::SeekTo(target) => {
            if let Some(a) = active.as_mut() {
                apply_seek(a, shared, target);
            }
        }
        Command::SeekBy(delta) => {
            if let Some(a) = active.as_mut() {
                let pos = shared.position_secs();
                apply_seek(a, shared, (pos + delta).max(0.0));
            }
        }
    }
}

/// Open a track for decoding and build its [`Active`] state.
fn open_track(track: &Track, out_rate: u32, out_ch: usize) -> anyhow::Result<Active> {
    let file = std::fs::File::open(&track.path)
        .with_context(|| format!("cannot open {}", track.path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = track.path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("unsupported or unreadable audio format")?;
    let format = probed.format;

    let track_info = format.default_track().context("no playable track found")?;
    let track_id = track_info.id;
    let params = track_info.codec_params.clone();
    let src_rate = params.sample_rate.unwrap_or(48_000);
    let src_ch = params
        .channels
        .map(|c| c.count())
        .unwrap_or(2)
        .max(1)
        .min(8) as usize;

    let decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .context("unsupported codec")?;

    Ok(Active {
        track: track.clone(),
        format,
        decoder,
        track_id,
        resampler: Resampler::new(src_rate, out_rate, src_ch, out_ch),
        eof: false,
    })
}

/// Convert one decoded buffer to output samples and enqueue them.
fn push_decoded(resampler: &mut Resampler, decoded: AudioBufferRef, shared: &SharedQueue) {
    let spec = *decoded.spec();
    let frames = decoded.frames();
    let mut sample_buf = SampleBuffer::<f32>::new(frames as u64, spec);
    sample_buf.copy_interleaved_ref(decoded);
    let out = resampler.push(sample_buf.samples(), frames);
    if !out.is_empty() {
        shared.buf.lock().unwrap().extend(out);
    }
}

/// Best-effort seek: flush the pipeline and restart at `target` seconds.
fn apply_seek(active: &mut Active, shared: &SharedQueue, target: f64) {
    let target = target.max(0.0);
    let landed = active
        .format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from(target),
                track_id: Some(active.track_id),
            },
        )
        .ok()
        .map(|s| {
            // Convert the landed timestamp via this track's time base.
            let tb = active
                .format
                .tracks()
                .iter()
                .find(|t| t.id == active.track_id)
                .and_then(|t| t.codec_params.time_base);
            match tb {
                Some(tb) if tb.denom > 0 => s.actual_ts as f64 * tb.numer as f64 / tb.denom as f64,
                _ => target,
            }
        })
        .unwrap_or(target);
    let _ = active.decoder.reset();
    active.resampler.reset();
    active.eof = false;
    shared.buf.lock().unwrap().clear();
    *shared.end_target.lock().unwrap() = None;
    shared.frames_played.store(
        (landed.max(0.0) * shared.out_rate.max(1) as f64) as u64,
        Ordering::Relaxed,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_passthrough_at_same_rate() {
        // Stereo 48k -> 48k stereo should be (near-)transparent.
        let mut r = Resampler::new(48_000, 48_000, 2, 2);
        let input = vec![0.5f32, -0.5, 0.25, 0.75];
        let out = r.push(&input, 2);
        assert!(!out.is_empty());
        assert_eq!(out.len() % 2, 0);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 0.5).abs() < 1e-5);
    }

    #[test]
    fn resampler_mono_duplicated_to_stereo() {
        let mut r = Resampler::new(48_000, 48_000, 1, 2);
        let out = r.push(&[0.5, 0.25], 2);
        assert!(out.len() >= 2);
        assert!((out[0] - out[1]).abs() < 1e-5);
    }

    #[test]
    fn resampler_downsample_halves_frames() {
        let mut r = Resampler::new(48_000, 24_000, 1, 1);
        let input: Vec<f32> = (0..48).map(|i| i as f32 / 48.0).collect();
        let out = r.push(&input, 48);
        // ~24 output frames for 48 input frames at 2:1.
        assert!((out.len() as i32 - 24).abs() <= 2, "len={}", out.len());
        // Monotonic ramp survives resampling.
        assert!(out.first().unwrap() <= out.last().unwrap());
    }

    #[test]
    fn plays_generated_wav_to_completion() {
        use std::io::Write;
        // One second of silence; valid enough for Symphonia's WAV reader.
        let dir = std::env::temp_dir().join("bitchord-test-play");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("silence.wav");
        let rate = 8000u32;
        let data_bytes = rate * 2; // 1s mono 16-bit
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

        let track = crate::library::Track {
            path: path.clone(),
            title: "silence".to_string(),
            artist: String::new(),
            album: String::new(),
            duration_secs: Some(1.0),
            source: crate::library::TrackSource::Local,
            detail: String::new(),
            art_url: String::new(),
        };
        let player = Player::new();
        player.play(&track);
        assert!(!player.paused());

        // A 1s clip must finish (decoded or silent-timer) well inside 10s.
        let mut ended = false;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(100));
            for e in player.poll_events() {
                if matches!(e, PlayerEvent::Ended) {
                    ended = true;
                }
            }
            if ended {
                break;
            }
        }
        assert!(
            ended,
            "expected Ended for 1s clip (has_output={})",
            player.has_output()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Fake mpv for the retry test: records whether each spawn carries
    /// cookies. Signed-in spawns are refused (stale export), anonymous
    /// ones play.
    const RETRY_AWARE_MPV: &str = r#"#!/usr/bin/env python3
import json, os, socket, sys, time
arglog = os.environ["MPV_ARGLOG"]
auth = any(a.startswith("--ytdl-raw-options-append=cookies=") for a in sys.argv[1:])
with open(arglog, "a") as f:
    f.write(("auth" if auth else "anon") + "\n")
sock_path = None
log_path = None
for a in sys.argv[1:]:
    if a.startswith("--input-ipc-server="):
        sock_path = a.split("=", 1)[1]
    elif a.startswith("--log-file="):
        log_path = a.split("=", 1)[1]
if auth and log_path:
    with open(log_path, "w") as f:
        f.write("[   1.000][e][ytdl_hook] ERROR: [youtube] testvid: The page needs to be reloaded.\n")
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
        # Signed-in: never loads (session refused). Anonymous: short stream.
        finished = False if auth else el > 0.4
        if prop == "time-pos":
            data = None if (auth or finished) else min(el, 1.0)
        elif prop == "duration":
            data = None if (auth or finished) else 1.0
        elif prop == "eof-reached":
            data = False
        elif prop == "idle-active":
            data = True if auth else finished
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

    #[test]
    fn refused_session_stream_retries_anonymously() {
        use std::os::unix::fs::PermissionsExt;
        let _mpv = crate::test_support::MPV_BIN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _env = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join("bitchord-test-player-retry");
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-retry-mpv");
        std::fs::write(&fake, RETRY_AWARE_MPV).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let arglog = dir.join("spawns.txt");
        std::env::set_var("MPV_BIN", &fake);
        std::env::set_var("MPV_ARGLOG", &arglog);
        std::env::set_var("BITCHORD_COOKIES", "/tmp/player-retry-cookies.txt");

        let player = Player::new();
        let track = crate::library::Track {
            path: dir.join("stream.m4a"),
            title: "stream".to_string(),
            artist: String::new(),
            album: String::new(),
            duration_secs: None,
            source: crate::library::TrackSource::YouTube {
                video_id: "testvid".to_string(),
            },
            detail: String::new(),
            art_url: String::new(),
        };
        assert!(
            player.play_stream(&track, "https://example.invalid/watch?v=testvid"),
            "fake mpv should start"
        );

        let mut errors = Vec::new();
        let mut ended = false;
        for _ in 0..100 {
            for e in player.poll_events() {
                match e {
                    PlayerEvent::Error(m) => errors.push(m),
                    PlayerEvent::Ended => ended = true,
                }
            }
            if ended {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(player);
        std::env::remove_var("MPV_BIN");
        std::env::remove_var("MPV_ARGLOG");
        std::env::remove_var("BITCHORD_COOKIES");
        let spawns = std::fs::read_to_string(&arglog).unwrap_or_default();
        assert!(
            spawns.lines().any(|l| l == "auth"),
            "signed-in spawn missing:\n{spawns}"
        );
        assert!(
            spawns.lines().any(|l| l == "anon"),
            "anonymous retry missing:\n{spawns}"
        );
        assert!(errors.is_empty(), "retry surfaced an error: {errors:?}");
        assert!(ended, "anonymous stream should play to the end");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Regression: pause on an mpv stream flipped the shared flag in the
    /// player *and* again in the worker, so mpv got the opposite command
    /// and Space appeared to do nothing on YouTube streams.
    #[test]
    fn stream_pause_toggles_twice() {
        use std::os::unix::fs::PermissionsExt;
        let _mpv = crate::test_support::MPV_BIN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _env = crate::test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("BITCHORD_COOKIES");
        let dir = std::env::temp_dir().join("bitchord-test-player-pause");
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-pause-mpv");
        std::fs::write(&fake, RETRY_AWARE_MPV).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let arglog = dir.join("spawns.txt");
        std::env::set_var("MPV_BIN", &fake);
        std::env::set_var("MPV_ARGLOG", &arglog);

        let player = Player::new();
        let track = crate::library::Track {
            path: dir.join("stream.m4a"),
            title: "stream".to_string(),
            artist: String::new(),
            album: String::new(),
            duration_secs: None,
            source: crate::library::TrackSource::YouTube {
                video_id: "testvid".to_string(),
            },
            detail: String::new(),
            art_url: String::new(),
        };
        assert!(
            player.play_stream(&track, "https://example.invalid/watch?v=testvid"),
            "fake mpv should start"
        );
        assert!(!player.paused(), "stream starts unpaused");

        let wait_paused = |player: &Player, want: bool| {
            for _ in 0..60 {
                if player.paused() == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            player.paused() == want
        };

        player.toggle_pause();
        assert!(wait_paused(&player, true), "first Space should pause");
        player.toggle_pause();
        assert!(wait_paused(&player, false), "second Space should resume");

        drop(player);
        std::env::remove_var("MPV_BIN");
        std::env::remove_var("MPV_ARGLOG");
        let spawns = std::fs::read_to_string(&arglog).unwrap_or_default();
        assert!(
            spawns.lines().all(|l| l == "anon"),
            "no session configured, spawns should stay anonymous:\n{spawns}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lerp_channel_maps_channels() {
        let a = [0.0f32, 1.0];
        let b = [0.0f32, 1.0];
        // Stereo out: channel picks its own source channel.
        assert_eq!(lerp_channel(&a, &b, 2, 2, 0, 0.5), 0.0);
        assert_eq!(lerp_channel(&a, &b, 2, 2, 1, 0.5), 1.0);
        // Mono out: mean of sources.
        assert_eq!(lerp_channel(&a, &b, 2, 1, 0, 0.0), 0.5);
    }
}
