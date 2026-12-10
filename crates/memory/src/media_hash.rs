//! Pure-Rust image format sniffing, decompression-bomb-guarded decoding, and 64-bit dHash
//! perceptual fingerprinting for similar-image caching.

use image::{
    AnimationDecoder, GenericImage, ImageBuffer, ImageDecoder, ImageFormat, ImageReader, Limits,
    Rgba, codecs::gif::GifDecoder, imageops::FilterType,
};
use std::io::Cursor;

pub const MAX_DECODE_DIMENSION: u32 = 8_192;
pub const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GIF_SCAN_FRAMES: usize = 96;
const MAX_GIF_TILE_DIM: u32 = 384;
const MAX_GIF_SINGLE_DIM: u32 = 768;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormatKind {
    Png,
    Jpeg,
    Gif,
    Webp,
    Bmp,
}

impl ImageFormatKind {
    pub fn mime(&self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Bmp => "image/bmp",
        }
    }

    pub fn ext(&self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Bmp => "bmp",
        }
    }

    fn to_image_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Gif => ImageFormat::Gif,
            Self::Webp => ImageFormat::WebP,
            Self::Bmp => ImageFormat::Bmp,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedImageFingerprint {
    pub format: ImageFormatKind,
    pub width: u32,
    pub height: u32,
    pub dhash: u64,
}

/// Sniff image format strictly from magic bytes (never trusting file extensions or headers).
pub fn sniff_image_format(bytes: &[u8]) -> Option<ImageFormatKind> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(ImageFormatKind::Png);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(ImageFormatKind::Jpeg);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(ImageFormatKind::Gif);
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        return Some(ImageFormatKind::Webp);
    }
    if bytes.starts_with(b"BM") {
        return Some(ImageFormatKind::Bmp);
    }
    None
}

/// Compute 64-bit horizontal gradient dHash from a row-major 9x8 grayscale matrix.
pub fn compute_dhash_from_luma9x8(luma: &[u8; 72]) -> u64 {
    let mut hash = 0u64;
    for (y, row) in luma.as_chunks::<9>().0.iter().take(8).enumerate() {
        for (x, pair) in row.windows(2).take(8).enumerate() {
            if let [left, right] = pair
                && left > right
            {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    hash
}

/// Decode first frame with strict dimension/memory limits and compute 64-bit dHash.
pub fn compute_image_dhash(bytes: &[u8]) -> Result<DecodedImageFingerprint, String> {
    let format =
        sniff_image_format(bytes).ok_or_else(|| "unsupported image magic bytes".to_owned())?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format.to_image_format());
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);

    let img = reader
        .decode()
        .map_err(|e| format!("image decode failed: {e}"))?;
    let width = img.width();
    let height = img.height();
    if width == 0 || height == 0 {
        return Err("image has zero dimension".into());
    }
    let gray = img.to_luma8();
    let small = image::imageops::resize(&gray, 9, 8, FilterType::Triangle);
    let raw = small.as_raw();
    if raw.len() != 72 {
        return Err("unexpected resized grayscale buffer length".into());
    }
    let mut matrix = [0u8; 72];
    matrix.copy_from_slice(raw);
    let dhash = compute_dhash_from_luma9x8(&matrix);
    Ok(DecodedImageFingerprint {
        format,
        width,
        height,
        dhash,
    })
}

pub fn dhash_to_hex(hash: u64) -> String {
    format!("{hash:016x}")
}

pub fn dhash_from_hex(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.len() != 16 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(trimmed, 16).ok()
}

pub fn dhash_hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Transcode a GIF (static or animated) into a compact `image/png` suitable for OpenAI-compatible
/// multimodal Vision APIs that reject or mis-handle large multi-frame `image/gif` payloads.
///
/// - Single-frame GIFs -> resized (if `> 768px`) single-frame PNG (`panel_count = 1`).
/// - Multi-frame animated GIFs -> samples up to 4 evenly-spaced keyframes (bounded to at most 96
///   decoded frames and 64M cumulative pixels to prevent GIF bombs) and stitches them into a clean
///   `1x2` or `2x2` storyboard PNG (`panel_count = 2..=4`).
pub fn transcode_gif_for_vision(bytes: &[u8]) -> Result<(Vec<u8>, usize), String> {
    if sniff_image_format(bytes) != Some(ImageFormatKind::Gif) {
        return Err("not a gif image".into());
    }
    let decoder =
        GifDecoder::new(Cursor::new(bytes)).map_err(|e| format!("gif decoder init failed: {e}"))?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || w > MAX_DECODE_DIMENSION || h > MAX_DECODE_DIMENSION {
        return Err(format!("gif dimensions out of bounds: {w}x{h}"));
    }

    let mut frames: Vec<image::RgbaImage> = Vec::new();
    let mut cumulative_pixels: u64 = 0;
    for frame_res in decoder.into_frames().take(MAX_GIF_SCAN_FRAMES) {
        let frame = match frame_res {
            Ok(f) => f,
            Err(_) if !frames.is_empty() => break,
            Err(e) => return Err(format!("gif frame decode failed: {e}")),
        };
        let buf = frame.into_buffer();
        let px = u64::from(buf.width()).saturating_mul(u64::from(buf.height()));
        cumulative_pixels = cumulative_pixels.saturating_add(px);
        if cumulative_pixels > 64_000_000 && !frames.is_empty() {
            break;
        }
        frames.push(buf);
    }
    if frames.is_empty() {
        return Err("gif contains zero frames".into());
    }

    let encode_png = |img: &image::DynamicImage| -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .map_err(|e| format!("png encode failed: {e}"))?;
        Ok(out)
    };

    if frames.len() == 1 {
        let mut img = image::DynamicImage::ImageRgba8(frames.remove(0));
        if img.width() > MAX_GIF_SINGLE_DIM || img.height() > MAX_GIF_SINGLE_DIM {
            img = img.resize(MAX_GIF_SINGLE_DIM, MAX_GIF_SINGLE_DIM, FilterType::Triangle);
        }
        return Ok((encode_png(&img)?, 1));
    }

    let n = frames.len();
    let mut indices = if n == 2 {
        vec![0, 1]
    } else if n == 3 {
        vec![0, 1, 2]
    } else {
        vec![0, n / 3, (2 * n) / 3, n - 1]
    };
    indices.dedup();

    let tiles: Vec<image::RgbaImage> = indices
        .into_iter()
        .filter_map(|idx| frames.get(idx))
        .map(|frame| {
            let dyn_img = image::DynamicImage::ImageRgba8(frame.clone());
            if dyn_img.width() > MAX_GIF_TILE_DIM || dyn_img.height() > MAX_GIF_TILE_DIM {
                dyn_img
                    .resize(MAX_GIF_TILE_DIM, MAX_GIF_TILE_DIM, FilterType::Triangle)
                    .to_rgba8()
            } else {
                dyn_img.to_rgba8()
            }
        })
        .collect();

    let count = tiles.len();
    let tile_w = tiles.iter().map(|t| t.width()).max().unwrap_or(1);
    let tile_h = tiles.iter().map(|t| t.height()).max().unwrap_or(1);
    let (cols, rows) = if count <= 2 {
        (count as u32, 1u32)
    } else {
        (2u32, 2u32)
    };
    let gap: u32 = 4;
    let canvas_w = cols * tile_w + (cols - 1) * gap;
    let canvas_h = rows * tile_h + (rows - 1) * gap;
    let mut canvas: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(canvas_w, canvas_h, Rgba([24, 24, 24, 255]));

    for (i, tile) in tiles.iter().enumerate() {
        let c = (i as u32) % cols;
        let r = (i as u32) / cols;
        let ox = c * (tile_w + gap) + (tile_w.saturating_sub(tile.width())) / 2;
        let oy = r * (tile_h + gap) + (tile_h.saturating_sub(tile.height())) / 2;
        let _ = canvas.copy_from(tile, ox, oy);
    }

    let png = encode_png(&image::DynamicImage::ImageRgba8(canvas))?;
    Ok((png, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    fn make_gradient_rgb(w: u32, h: u32) -> ImageBuffer<Rgb<u8>, Vec<u8>> {
        ImageBuffer::from_fn(w, h, |x, y| {
            let r = ((x * 255) / w.max(1)) as u8;
            let g = ((y * 255) / h.max(1)) as u8;
            let b = (((x + y) * 127) / (w + h).max(1)) as u8;
            Rgb([r, g, b])
        })
    }

    fn encode_png(img: &ImageBuffer<Rgb<u8>, Vec<u8>>) -> Vec<u8> {
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img.clone())
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    fn encode_jpeg(img: &ImageBuffer<Rgb<u8>, Vec<u8>>) -> Vec<u8> {
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img.clone())
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        buf
    }

    #[test]
    fn dhash_similar_across_compression_and_resize_and_distinguishes_different() {
        let img_a = make_gradient_rgb(64, 64);
        let png_a = encode_png(&img_a);
        let resized =
            image::DynamicImage::ImageRgb8(img_a).resize_exact(48, 48, FilterType::Triangle);
        let mut jpg_a = Vec::new();
        resized
            .write_to(&mut Cursor::new(&mut jpg_a), ImageFormat::Jpeg)
            .unwrap();

        assert_ne!(crate::sha256_hex(&png_a), crate::sha256_hex(&jpg_a));
        let fp_a = compute_image_dhash(&png_a).unwrap();
        let fp_a2 = compute_image_dhash(&jpg_a).unwrap();
        assert_eq!(fp_a.format, ImageFormatKind::Png);
        assert_eq!(fp_a2.format, ImageFormatKind::Jpeg);
        assert!(
            dhash_hamming_distance(fp_a.dhash, fp_a2.dhash) <= 6,
            "expected similar dhash, dist={}",
            dhash_hamming_distance(fp_a.dhash, fp_a2.dhash)
        );

        let img_b = ImageBuffer::from_fn(64, 64, |x, y| {
            let v = if ((x / 8) + (y / 8)) % 2 == 0 {
                240u8
            } else {
                15u8
            };
            Rgb([v, 255 - v, v])
        });
        let jpg_b = encode_jpeg(&img_b);
        let fp_b = compute_image_dhash(&jpg_b).unwrap();
        assert!(
            dhash_hamming_distance(fp_a.dhash, fp_b.dhash) > 12,
            "expected distant dhash, dist={}",
            dhash_hamming_distance(fp_a.dhash, fp_b.dhash)
        );

        let hex = dhash_to_hex(fp_a.dhash);
        assert_eq!(hex.len(), 16);
        assert_eq!(dhash_from_hex(&hex), Some(fp_a.dhash));
    }

    #[test]
    fn rejects_invalid_magic_and_dimension_bomb_without_oom() {
        assert_eq!(sniff_image_format(b"not-an-image"), None);
        assert!(compute_image_dhash(b"not-an-image").is_err());

        // Craft a minimal PNG header claiming 50000x50000 dimensions (decompression bomb header).
        let mut bomb = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bomb.extend_from_slice(&13u32.to_be_bytes());
        bomb.extend_from_slice(b"IHDR");
        bomb.extend_from_slice(&50_000u32.to_be_bytes());
        bomb.extend_from_slice(&50_000u32.to_be_bytes());
        bomb.extend_from_slice(&[8, 2, 0, 0, 0]); // bit_depth=8, rgb, deflate, standard, none
        bomb.extend_from_slice(&[0u8; 4]); // crc placeholder
        assert_eq!(sniff_image_format(&bomb), Some(ImageFormatKind::Png));
        assert!(compute_image_dhash(&bomb).is_err());
    }

    #[test]
    fn transcode_gif_for_vision_handles_static_and_animated_gifs() {
        use image::{Frame, Rgba, codecs::gif::GifEncoder};

        let make_gif = |frame_count: usize| -> Vec<u8> {
            let mut out = Vec::new();
            {
                let mut enc = GifEncoder::new(&mut out);
                for i in 0..frame_count {
                    let v = ((i * 40) % 255) as u8;
                    let buf = ImageBuffer::from_pixel(
                        32,
                        24,
                        Rgba([v, 100, 200u8.saturating_sub(v), 255]),
                    );
                    enc.encode_frame(Frame::new(buf)).unwrap();
                }
            }
            out
        };

        // 1. Single-frame GIF -> 1-panel PNG.
        let gif1 = make_gif(1);
        assert_eq!(sniff_image_format(&gif1), Some(ImageFormatKind::Gif));
        let (png1, panels1) = transcode_gif_for_vision(&gif1).unwrap();
        assert_eq!(panels1, 1);
        assert_eq!(sniff_image_format(&png1), Some(ImageFormatKind::Png));

        // 2. Multi-frame animated GIF (6 frames) -> 4-panel 2x2 storyboard PNG.
        let gif6 = make_gif(6);
        assert_eq!(sniff_image_format(&gif6), Some(ImageFormatKind::Gif));
        let (png6, panels6) = transcode_gif_for_vision(&gif6).unwrap();
        assert_eq!(panels6, 4);
        assert_eq!(sniff_image_format(&png6), Some(ImageFormatKind::Png));
        let fp = compute_image_dhash(&png6).unwrap();
        assert_eq!(fp.width, 32 * 2 + 4);
        assert_eq!(fp.height, 24 * 2 + 4);
    }
}
