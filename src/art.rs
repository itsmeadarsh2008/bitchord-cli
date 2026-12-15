//! Album art for the side panel.
//!
//! Rendering goes through `ratatui-image`: the terminal is queried once at
//! startup and the best supported protocol is used — Kitty graphics,
//! Sixel, or iTerm2 where available, with aspect-corrected half-blocks
//! everywhere else. When no picker could be created (tests, pipes), the
//! UI falls back to a small hand-rendered half-block grid (`fallback`).
//!
//! Decoding happens off the UI thread: the first request for a track
//! returns `None` (the panel shows a placeholder tile) while a worker
//! extracts the embedded cover — or, for YouTube tracks, fetches the
//! video thumbnail — and decodes it. Results are cached per path.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use image::{DynamicImage, GenericImageView, ImageReader};

/// Largest decoded cover dimension kept in memory; protocol widgets
/// resize from there to the widget area.
const MAX_ART_DIM: u32 = 1024;
/// Grid for the no-picker fallback renderer.
const FALLBACK_COLS: usize = 32;
const FALLBACK_ROWS: usize = 16;

/// A decoded cover plus its small half-block grid for fallback rendering.
#[derive(Debug, Clone)]
pub struct CachedArt {
    /// Full-size (capped) image for protocol widgets.
    pub image: DynamicImage,
    /// `FALLBACK_COLS` × `FALLBACK_ROWS*2` pixels.
    pub fallback: ArtImage,
}

/// A cover downscaled to a half-block pixel grid: `cols` wide and
/// `rows * 2` pixels tall (two vertical pixels per terminal cell).
#[derive(Debug, Clone)]
pub struct ArtImage {
    pub cols: usize,
    pub rows: usize,
    pixels: Vec<(u8, u8, u8)>,
}

impl ArtImage {
    pub fn pixel(&self, x: usize, y: usize) -> (u8, u8, u8) {
        self.pixels[y * self.cols + x]
    }
}

/// Decode encoded image bytes (JPEG/PNG), capping the longest side.
pub fn decode_image(bytes: &[u8]) -> Option<DynamicImage> {
    let img = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    Some(img.thumbnail(MAX_ART_DIM, MAX_ART_DIM))
}

/// Fit a decoded image to `cols` × `rows * 2` pixels, center-cropping to
/// square first. Used for the no-picker fallback grid.
pub fn grid_image(img: &DynamicImage, cols: usize, rows: usize) -> Option<ArtImage> {
    if cols == 0 || rows == 0 {
        return None;
    }
    let (w, h) = img.dimensions();
    let side = w.min(h);
    if side == 0 {
        return None;
    }
    let cropped = img.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    let fitted: DynamicImage = cropped.resize_exact(
        cols as u32,
        (rows * 2) as u32,
        image::imageops::FilterType::Triangle,
    );
    let rgb = fitted.to_rgb8();
    let pixels = rgb.pixels().map(|p| (p[0], p[1], p[2])).collect();
    Some(ArtImage { cols, rows, pixels })
}

/// Decode encoded image bytes directly to a half-block grid.
#[allow(dead_code)] // exercised by tests; production uses grid_image on the cached decode
pub fn decode_art(bytes: &[u8], cols: usize, rows: usize) -> Option<ArtImage> {
    grid_image(&decode_image(bytes)?, cols, rows)
}

/// Downsample a half-block pixel grid to a `cols` × `rows` cell
/// thumbnail, one `(top, bottom)` color pair per cell in row-major
/// order. Every source pixel belongs to exactly one cell half, so the
/// thumbnail covers the whole cover and each cell's halves are
/// vertically adjacent — unlike point-sampling, which pairs distant
/// rows and reads as interlaced noise at tiny sizes.
pub fn thumb_cells(grid: &ArtImage, cols: usize, rows: usize) -> Vec<((u8, u8, u8), (u8, u8, u8))> {
    if cols == 0 || rows == 0 || grid.cols == 0 {
        return Vec::new();
    }
    let (fw, ph) = (grid.cols, grid.pixels.len() / grid.cols.max(1));
    if ph == 0 {
        return Vec::new();
    }
    let avg = |x0: usize, x1: usize, y0: usize, y1: usize| -> (u8, u8, u8) {
        let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
        for y in y0..y1 {
            for x in x0..x1 {
                let (pr, pg, pb) = grid.pixel(x.min(fw - 1), y.min(ph - 1));
                r += pr as u32;
                g += pg as u32;
                b += pb as u32;
                n += 1;
            }
        }
        if n == 0 {
            let (pr, pg, pb) = grid.pixel(x0.min(fw - 1), y0.min(ph - 1));
            return (pr, pg, pb);
        }
        ((r / n) as u8, (g / n) as u8, (b / n) as u8)
    };
    let mut out = Vec::with_capacity(cols * rows);
    for cy in 0..rows {
        // Cell row covers pixel band [y0, y1); the top half takes its
        // upper part, the bottom half its lower part.
        let y0 = cy * ph / rows;
        let y1 = ((cy + 1) * ph / rows).max(y0 + 1);
        let mid = y0 + (y1 - y0) / 2;
        for cx in 0..cols {
            let x0 = cx * fw / cols;
            let x1 = ((cx + 1) * fw / cols).max(x0 + 1);
            let top = if mid > y0 {
                avg(x0, x1, y0, mid)
            } else {
                avg(x0, x1, y0, y0 + 1)
            };
            out.push((top, avg(x0, x1, mid, y1)));
        }
    }
    out
}

/// A cover encoded for the Sixel protocol, sized to a cell box.
#[derive(Debug, Clone)]
pub struct SixelImage {
    pub data: String,
    pub cols: u16,
    pub rows: u16,
}

/// Center-crop `img` to the target aspect and resize to exactly
/// `target_w`×`target_h` pixels (the in-process equivalent of
/// ImageMagick's `convert -resize WxH^ -gravity center -extent WxH`).
pub fn fit_image(img: &DynamicImage, target_w: u32, target_h: u32) -> DynamicImage {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || target_w == 0 || target_h == 0 {
        return img.clone();
    }
    let target_aspect = target_w as f64 / target_h as f64;
    let aspect = w as f64 / h as f64;
    let (cw, ch) = if aspect > target_aspect {
        (((h as f64 * target_aspect) as u32).max(1).min(w), h)
    } else {
        (w, (((w as f64 / target_aspect) as u32).max(1).min(h)))
    };
    img.crop_imm((w - cw) / 2, (h - ch) / 2, cw, ch)
        .resize_exact(target_w, target_h, image::imageops::FilterType::Triangle)
}

/// Fit `img` into `cols`×`rows` cells at `font_w`×`font_h` pixels per
/// cell and encode as Sixel. The payload first erases the target rect:
/// ECH does not move the cursor, and the down/up moves net to zero, so
/// the DCS lands exactly at the rect's top-left cell.
pub fn encode_sixel(
    img: &DynamicImage,
    cols: u16,
    rows: u16,
    font_w: u16,
    font_h: u16,
    is_tmux: bool,
) -> Option<SixelImage> {
    if cols == 0 || rows == 0 || font_w == 0 || font_h == 0 {
        return None;
    }
    let (tw, th) = (cols as u32 * font_w as u32, rows as u32 * font_h as u32);
    let fitted = fit_image(img, tw, th);
    let rgba = fitted.to_rgba8();
    let sixel = icy_sixel::sixel_encode(
        rgba.as_raw(),
        tw as usize,
        th as usize,
        &icy_sixel::EncodeOptions::default(),
    )
    .ok()?;

    let mut plain = erase_box(cols, rows);
    plain.reserve(sixel.len());
    plain.push_str(&sixel);
    let data = wrap_tmux(plain, is_tmux);
    Some(SixelImage { data, cols, rows })
}

/// Erase-only payload for a `cols` × `rows` cell box: the cursor-safe
/// clear [`encode_sixel`] erases with before drawing, without the DCS.
/// Rows whose cover is not decoded yet still need their old pixels
/// erased when a thumbnail overlay scrolled away.
pub fn sixel_clear(cols: u16, rows: u16, is_tmux: bool) -> Option<SixelImage> {
    if cols == 0 || rows == 0 {
        return None;
    }
    let data = wrap_tmux(erase_box(cols, rows), is_tmux);
    Some(SixelImage { data, cols, rows })
}

/// ECH-clear a `cols` × `rows` box and return the cursor to its
/// top-left cell: ECH does not move the cursor, and the down/up moves
/// net to zero, so following output lands exactly at the rect origin.
fn erase_box(cols: u16, rows: u16) -> String {
    let mut plain = String::with_capacity(64);
    for _ in 0..rows {
        plain.push_str(&format!("\x1b[{cols}X\x1b[1B"));
    }
    plain.push_str(&format!("\x1b[{rows}A"));
    plain
}

fn wrap_tmux(plain: String, is_tmux: bool) -> String {
    if is_tmux {
        format!("\x1bPtmux;{}\x1b\\", plain.replace('\x1b', "\x1b\x1b"))
    } else {
        plain
    }
}

enum ArtState {
    Pending,
    Ready(Option<Arc<CachedArt>>),
}

fn cache() -> &'static Mutex<HashMap<PathBuf, ArtState>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, ArtState>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Art for `path`, decoding in the background on first request. `None`
/// while pending or when the track has no cover (callers show a
/// placeholder tile).
pub fn art_for(
    path: &Path,
    video_id: Option<&str>,
    art_url: Option<&str>,
) -> Option<Arc<CachedArt>> {
    let key = path.to_path_buf();
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    match map.get(&key) {
        Some(ArtState::Ready(art)) => return art.clone(),
        Some(ArtState::Pending) => return None,
        None => {}
    }
    map.insert(key.clone(), ArtState::Pending);
    drop(map);

    let path = path.to_path_buf();
    let video_id = video_id.map(str::to_string);
    let art_url = art_url.filter(|u| !u.is_empty()).map(str::to_string);
    std::thread::Builder::new()
        .name("bitchord-art".to_string())
        .spawn(move || {
            let bytes = crate::library::embedded_art(&path)
                .or_else(|| {
                    art_url
                        .as_deref()
                        .and_then(|u| fetch_bytes(&artwork_at(u, 512)))
                })
                .or_else(|| video_id.as_deref().and_then(fetch_art));
            let art = bytes.as_deref().and_then(decode_image).and_then(|image| {
                grid_image(&image, FALLBACK_COLS, FALLBACK_ROWS)
                    .map(|fallback| Arc::new(CachedArt { image, fallback }))
            });
            let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
            map.insert(key, ArtState::Ready(art));
        })
        .ok();
    None
}

/// Artwork URL rewritten for a `px` display size, mirroring upstream
/// BitChord's `artworkAt`: `wNNN-hNNN` and `=sNNN` size hints are reset
/// to `px`, and i.ytimg renditions are upgraded by target size. The
/// source thumbnails run to ~1400px, so asking for more is free.
pub fn artwork_at(url: &str, px: u32) -> String {
    let is_ytimg = url.contains("ytimg.com") || url.contains("img.youtube.com");
    if is_ytimg {
        const NAMES: [&str; 6] = [
            "maxresdefault",
            "sddefault",
            "hq720",
            "hqdefault",
            "mqdefault",
            "default",
        ];
        for name in NAMES {
            let needle = format!("/{name}.");
            if let Some(pos) = url.find(&needle) {
                let target = if px >= 480 {
                    "maxresdefault"
                } else if px >= 240 {
                    "sddefault"
                } else if ["maxresdefault", "sddefault", "hq720"].contains(&name) {
                    "hqdefault"
                } else {
                    return url.to_string();
                };
                if target == name {
                    return url.to_string();
                }
                // Signed query params (`sqp`/`rs`) are tied to the
                // rendition they were issued for; drop them on change.
                let tail = url[pos + needle.len() - 1..]
                    .split('?')
                    .next()
                    .unwrap_or_default();
                let mut out = url[..pos + 1].to_string();
                out.push_str(target);
                out.push_str(tail);
                return out;
            }
        }
        return url.to_string();
    }
    rewrite_eq_s(&rewrite_wh(url, px), px)
}

fn rewrite_wh(url: &str, px: u32) -> String {
    let b = url.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'w' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j + 1 < b.len() && b[j] == b'-' && b[j + 1] == b'h' {
                let mut k = j + 2;
                while k < b.len() && b[k].is_ascii_digit() {
                    k += 1;
                }
                if k > j + 2 {
                    return format!("{}w{px}-h{px}{}", &url[..i], &url[k..]);
                }
            }
        }
        i += 1;
    }
    url.to_string()
}

fn rewrite_eq_s(url: &str, px: u32) -> String {
    if let Some(pos) = url.find("=s") {
        let start = pos + 2;
        let mut k = start;
        while k < url.len() && url.as_bytes()[k].is_ascii_digit() {
            k += 1;
        }
        if k > start {
            return format!("{}=s{px}{}", &url[..pos], &url[k..]);
        }
    }
    url.to_string()
}

fn fetch_bytes(url: &str) -> Option<Vec<u8>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        let client = rusty_ytdl::reqwest::Client::new();
        let resp = client
            .get(url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.bytes().await.ok().map(|b| b.to_vec())
    })
}

/// Remote art for a YouTube track: the thumbnail URL recorded from
/// search/backfill (sized to 512px), else the best i.ytimg rendition
/// that exists (maxresdefault → sddefault → hqdefault).
fn fetch_art(video_id: &str) -> Option<Vec<u8>> {
    let stored = crate::ytmusic::art_url_for(video_id);
    if !stored.is_empty() {
        if let Some(bytes) = fetch_bytes(&artwork_at(&stored, 512)) {
            return Some(bytes);
        }
    }
    fetch_thumbnail(video_id)
}

/// Best available i.ytimg rendition for a video id.
fn fetch_thumbnail(video_id: &str) -> Option<Vec<u8>> {
    if video_id.is_empty()
        || !video_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    for rendition in ["maxresdefault", "sddefault", "hqdefault"] {
        let url = format!("https://i.ytimg.com/vi/{video_id}/{rendition}.jpg");
        if let Some(bytes) = fetch_bytes(&url) {
            return Some(bytes);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    fn png_bytes(img: &DynamicImage) -> Vec<u8> {
        use image::ImageFormat;
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn decodes_and_downscales_to_cell_grid() {
        // 8x4: left half red, right half blue. Center square crop keeps
        // 2 red + 2 blue columns; fitted to 4 cols x 4 pixel rows.
        let mut img = ImageBuffer::<Rgb<u8>, Vec<u8>>::new(8, 4);
        for (x, _y, p) in img.enumerate_pixels_mut() {
            *p = if x < 4 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            };
        }
        let bytes = png_bytes(&DynamicImage::ImageRgb8(img));
        let art = decode_art(&bytes, 4, 2).expect("decode");
        assert_eq!((art.cols, art.rows), (4, 2));
        // Edge pixels blend neighbours slightly under parallel resize.
        let (r, g, b) = art.pixel(0, 0);
        assert!(
            r > 200 && g < 60 && b < 60,
            "left should be red, got ({r},{g},{b})"
        );
        let (r, g, b) = art.pixel(3, 3);
        assert!(
            b > 200 && r < 60 && g < 60,
            "right should be blue, got ({r},{g},{b})"
        );
    }

    #[test]
    fn artwork_at_rewrites_size_hints() {
        assert_eq!(
            artwork_at("https://lh3.googleusercontent.com/a/AUo000=w226-h226", 512),
            "https://lh3.googleusercontent.com/a/AUo000=w512-h512"
        );
        assert_eq!(
            artwork_at("https://lh3.googleusercontent.com/a/xyz=s226", 512),
            "https://lh3.googleusercontent.com/a/xyz=s512"
        );
        assert_eq!(
            artwork_at("https://i.ytimg.com/vi/abc123/hqdefault.jpg", 512),
            "https://i.ytimg.com/vi/abc123/maxresdefault.jpg"
        );
        assert_eq!(
            artwork_at("https://i.ytimg.com/vi/abc123/maxresdefault.jpg", 100),
            "https://i.ytimg.com/vi/abc123/hqdefault.jpg"
        );
        assert_eq!(
            artwork_at(
                "https://i.ytimg.com/vi/abc123/hq720.jpg?sqp=-oaymwEK&rs=AMzJL3m4",
                512
            ),
            "https://i.ytimg.com/vi/abc123/maxresdefault.jpg",
            "signed query dropped on rendition change"
        );
        assert_eq!(
            artwork_at("https://example.com/cover.jpg", 512),
            "https://example.com/cover.jpg"
        );
    }

    #[test]
    fn sixel_encode_is_square_and_anchored_at_origin() {
        let img = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(100, 50, Rgb([200, 60, 0])));
        // 8 cols x 8 rows at 10x20 px cells = 80x160 px box.
        let enc = encode_sixel(&img, 8, 8, 10, 20, false).expect("encode");
        assert!(
            enc.data.contains("\"1;1;80;160"),
            "raster attrs missing: {}",
            &enc.data[..enc.data.len().min(80)]
        );
        // The clear ends with cursor-up back at the origin row, then the
        // DCS draws from there (ECH itself does not move the cursor).
        let dcs = enc.data.find("\x1bP").expect("dcs intro");
        assert!(
            enc.data[..dcs].ends_with("\x1b[8A"),
            "clear must end at the origin row: {:?}",
            &enc.data[..dcs]
        );
        assert!(
            !enc.data[..dcs].contains("\x1b[8D"),
            "no cursor-left: ECH does not move the cursor"
        );
        // Tmux passthrough wraps and doubles escapes.
        let tmux = encode_sixel(&img, 8, 8, 10, 20, true).expect("encode tmux");
        assert!(tmux.data.starts_with("\x1bPtmux;"));
        assert!(tmux.data.contains("\x1b\x1bP"));
    }

    #[test]
    fn caps_huge_images() {
        let img = DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, Vec<u8>>::new(2000, 100));
        let bytes = png_bytes(&img);
        let decoded = decode_image(&bytes).expect("decode");
        assert!(
            decoded.width() <= MAX_ART_DIM && decoded.height() <= MAX_ART_DIM,
            "got {:?}",
            decoded.dimensions()
        );
    }

    #[test]
    fn rejects_garbage_and_empty_grids() {
        assert!(decode_art(b"not an image", 4, 2).is_none());
        assert!(decode_art(b"", 4, 2).is_none());
    }

    fn banded_grid() -> ArtImage {
        // 32 cols x 32 pixel rows: red on top, blue below.
        let (cols, rows) = (32usize, 16usize);
        let mut pixels = Vec::with_capacity(cols * rows * 2);
        for y in 0..rows * 2 {
            for _ in 0..cols {
                pixels.push(if y < rows { (255, 0, 0) } else { (0, 0, 255) });
            }
        }
        ArtImage { cols, rows, pixels }
    }

    #[test]
    fn thumb_cells_keep_halves_adjacent_and_covering() {
        // Library rows: 6 wide, 2 tall over the 32x32 grid.
        let cells = thumb_cells(&banded_grid(), 6, 2);
        assert_eq!(cells.len(), 12);
        for (top, bottom) in cells.iter().take(6) {
            assert_eq!((*top, *bottom), ((255, 0, 0), (255, 0, 0)));
        }
        for (top, bottom) in cells.iter().skip(6) {
            assert_eq!((*top, *bottom), ((0, 0, 255), (0, 0, 255)));
        }
        // Catalog rows: 9 wide, 3 tall.
        let cells = thumb_cells(&banded_grid(), 9, 3);
        assert_eq!(cells.len(), 27);
        for (top, bottom) in cells.iter().take(9) {
            assert_eq!((*top, *bottom), ((255, 0, 0), (255, 0, 0)));
        }
        for (top, bottom) in cells.iter().skip(18) {
            assert_eq!((*top, *bottom), ((0, 0, 255), (0, 0, 255)));
        }
    }

    #[test]
    fn thumb_cells_average_bands_instead_of_point_sampling() {
        // Vertical gradient: pixel row y has grey value y*8.
        let (cols, rows) = (32usize, 16usize);
        let mut pixels = Vec::with_capacity(cols * rows * 2);
        for y in 0..rows * 2 {
            for _ in 0..cols {
                pixels.push((y as u8 * 8, y as u8 * 8, y as u8 * 8));
            }
        }
        let grid = ArtImage { cols, rows, pixels };
        let cells = thumb_cells(&grid, 8, 2);
        assert_eq!(cells.len(), 16);
        // Row 0 covers pixel rows 0..16: top ~= avg(0..8)*8, bottom ~= avg(8..16)*8.
        for ((tr, _, _), (br, _, _)) in cells.iter().take(8) {
            assert!((*tr as i16 - 28).abs() <= 1, "top {tr}");
            assert!((*br as i16 - 92).abs() <= 1, "bottom {br}");
        }
        // Row 1 covers pixel rows 16..32.
        for ((tr, _, _), (br, _, _)) in cells.iter().skip(8) {
            assert!((*tr as i16 - 156).abs() <= 1, "top {tr}");
            assert!((*br as i16 - 220).abs() <= 1, "bottom {br}");
        }
        assert!(thumb_cells(&grid, 0, 2).is_empty());
        assert!(thumb_cells(&grid, 8, 0).is_empty());
    }
}
