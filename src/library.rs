//! Library scanning + metadata probing (powered by Symphonia).
//!
//! [`scan_library`] walks a directory for supported audio files and builds a
//! sorted [`Track`] list. Metadata (title/artist/album/duration) is probed
//! from file headers with Symphonia; anything missing falls back to the file
//! name so a track is always playable.

use std::path::{Path, PathBuf};
use std::time::Duration;

use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{StandardTagKey, Tag};
use symphonia::core::probe::Hint;

/// File extensions BitChord CLI will pick up (lowercase, no dot).
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "wav", "m4a", "mp4", "aac", "alac", "aiff", "aif", "wma",
];

/// Where a track's audio comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackSource {
    /// A file from the scanned local library.
    Local,
    /// A YouTube Music song, cached (or to be cached) by video id.
    YouTube { video_id: String },
    /// A song from an addon source, cached (or to be fetched) by id.
    Addon { addon: String, id: String },
}

/// One playable track in the library.
#[derive(Debug, Clone)]
pub struct Track {
    /// Absolute (or as-given) path to the audio file.
    pub path: PathBuf,
    /// Display title (embedded tag or file stem).
    pub title: String,
    /// Embedded artist tag, if any.
    pub artist: String,
    /// Embedded album tag, if any.
    pub album: String,
    /// Duration in seconds, when the container header reports it.
    pub duration_secs: Option<f64>,
    /// Where the audio comes from (local file vs YouTube Music).
    pub source: TrackSource,
    /// Extra display info, e.g. YouTube play counts. Empty for local files.
    pub detail: String,
}

impl Track {
    /// Human `m:ss` / `h:mm:ss` duration, or `--:--` when unknown.
    pub fn duration_label(&self) -> String {
        format_duration(self.duration_secs)
    }

    /// File name as a last-resort display string.
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }
}

/// Format an optional duration for the TUI.
pub fn format_duration(secs: Option<f64>) -> String {
    match secs {
        Some(s) if s.is_finite() && s >= 0.0 => {
            let total = s.round() as u64;
            let h = total / 3600;
            let m = (total % 3600) / 60;
            let sec = total % 60;
            if h > 0 {
                format!("{h}:{m:02}:{sec:02}")
            } else {
                format!("{m}:{sec:02}")
            }
        }
        _ => "--:--".to_string(),
    }
}

/// Format a raw seconds value (always finite inside the player).
pub fn format_secs(secs: f64) -> String {
    format_duration(Some(secs))
}

/// Recursively scan `root` for supported audio files.
///
/// The result is sorted by path so ordering is stable across runs.
/// Unreadable files are skipped; an empty dir simply yields no tracks.
pub fn scan_library(root: &Path) -> Vec<Track> {
    let mut tracks = Vec::new();

    if !root.exists() {
        return tracks;
    }

    // A lone file can be played directly: `bitchord song.flac`.
    if root.is_file() {
        if is_supported(root) {
            tracks.push(probe_track(root));
        }
        return tracks;
    }

    let walker = walkdir::WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && is_supported(e.path()));

    for entry in walker {
        tracks.push(probe_track(entry.path()));
    }

    tracks.sort_by(|a, b| a.path.cmp(&b.path));
    tracks
}

fn is_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| SUPPORTED_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Build a [`Track`] for one file, probing embedded metadata with Symphonia.
fn probe_track(path: &Path) -> Track {
    let fallback = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());

    let (title, artist, album, duration_secs) =
        probe_metadata(path).unwrap_or((None, None, None, None));

    Track {
        path: path.to_path_buf(),
        title: title.unwrap_or_else(|| fallback.clone()),
        artist: artist.unwrap_or_default(),
        album: album.unwrap_or_default(),
        duration_secs,
        source: TrackSource::Local,
        detail: String::new(),
    }
}

/// Probe title/artist/album/duration via Symphonia header metadata only.
///
/// Returns `None` when the file cannot be probed at all (caller falls back
/// to the file name). Never decodes audio, so this stays fast on big libs.
#[allow(clippy::type_complexity)]
fn probe_metadata(
    path: &Path,
) -> Option<(Option<String>, Option<String>, Option<String>, Option<f64>)> {
    let file = std::fs::File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &Default::default())
        .ok()?;

    let mut format = probed.format;

    // Duration: prefer the container's packet count * time base.
    let mut duration_secs: Option<f64> = None;
    if let Some(track) = format.default_track() {
        let params = &track.codec_params;
        if let (Some(n_frames), Some(tb)) = (params.n_frames, params.time_base) {
            let secs = (n_frames as f64) * (tb.numer as f64) / (tb.denom as f64);
            if secs.is_finite() && secs > 0.0 {
                duration_secs = Some(secs);
            }
        }
    }
    // Fallback: some containers only expose duration via metadata-less track
    // length; leave None (displayed as --:--) rather than full decode here.

    // Tags: current metadata revision first, then all revisions.
    let mut tags: Vec<Tag> = Vec::new();
    if let Some(rev) = format.metadata().current() {
        tags.extend(rev.tags().iter().cloned());
    }

    let pick = |key: StandardTagKey| {
        tags.iter()
            .find(|t| t.std_key == Some(key))
            .map(|t| t.value.to_string())
    };

    Some((
        pick(StandardTagKey::TrackTitle),
        pick(StandardTagKey::Artist),
        pick(StandardTagKey::Album),
        duration_secs,
    ))
}

/// Guess duration cheaply for tests: decode-free, header only.
#[allow(dead_code)]
pub fn probe_duration(path: &Path) -> Option<Duration> {
    probe_metadata(path)
        .and_then(|(_, _, _, d)| d)
        .map(Duration::from_secs_f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Write a minimal PCM WAV so tests don't need audio fixtures.
    fn write_test_wav(path: &Path, sample_rate: u32, secs: u32) {
        let n = (sample_rate * secs) as usize;
        let data_bytes = (n * 2) as u32;
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&1u16.to_le_bytes()).unwrap(); // mono
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        f.write_all(&(sample_rate * 2).to_le_bytes()).unwrap();
        f.write_all(&2u16.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        f.write_all(&vec![0u8; data_bytes as usize]).unwrap();
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Some(0.0)), "0:00");
        assert_eq!(format_duration(Some(65.0)), "1:05");
        assert_eq!(format_duration(Some(3723.0)), "1:02:03");
        assert_eq!(format_duration(None), "--:--");
        assert_eq!(format_duration(Some(f64::NAN)), "--:--");
    }

    #[test]
    fn probes_wav_duration_from_header() {
        let dir = std::env::temp_dir().join("bitchord-test-lib");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("tone.wav");
        write_test_wav(&wav, 8000, 2);
        let d = probe_duration(&wav).expect("wav duration");
        assert!((d.as_secs_f64() - 2.0).abs() < 0.05, "got {:?}", d);
        std::fs::remove_file(&wav).ok();
    }

    #[test]
    fn scans_only_supported_files_sorted() {
        let dir = std::env::temp_dir().join("bitchord-test-scan");
        std::fs::create_dir_all(&dir).unwrap();
        write_test_wav(&dir.join("b-song.wav"), 8000, 1);
        write_test_wav(&dir.join("a-song.wav"), 8000, 1);
        std::fs::write(dir.join("note.txt"), "nope").unwrap();
        let tracks = scan_library(&dir);
        assert_eq!(tracks.len(), 2);
        assert!(tracks[0].path.ends_with("a-song.wav"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
