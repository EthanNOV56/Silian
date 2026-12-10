//! Media binary processing:
//! - Pure-Rust `image` crate Bilibili videoshot sprite cropping (zero `python3-pil` dependency)
//! - `ffmpeg` full-track compact mono MP3 encoding for NetEase full-song listening
//! - `ffmpeg` compact MP4 transcoding for Bilibili short-video direct `video_url` delivery
//! - `ffmpeg` JPEG keyframe extraction fallback

use crate::types::MAX_KEYFRAME_BYTES;
use image::{GenericImageView, codecs::jpeg::JpegEncoder};
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub struct TempWorkDir {
    path: PathBuf,
}

impl TempWorkDir {
    pub fn new(prefix: &str) -> Option<Self> {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("{prefix}-{pid}-{n}"));
        fs::create_dir_all(&dir).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Some(Self { path: dir })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_ffmpeg_bounded(args: &[String], timeout_secs: u64) -> bool {
    let Ok(mut child) = Command::new("ffmpeg")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(5));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Crop evenly distributed storyboard frames from a Bilibili videoshot sprite sheet in pure Rust.
pub fn crop_bilibili_videoshot_sprite(
    sprite_bytes: &[u8],
    x_len: u32,
    y_len: u32,
    max_frames: usize,
) -> Vec<(String, Vec<u8>)> {
    let Ok(img) = image::load_from_memory(sprite_bytes) else {
        return Vec::new();
    };
    let (w, h) = img.dimensions();
    let cols = x_len.max(1);
    let rows = y_len.max(1);
    let cell_w = w / cols;
    let cell_h = h / rows;
    if cell_w == 0 || cell_h == 0 {
        return Vec::new();
    }
    let total = (cols as usize).saturating_mul(rows as usize);
    let count = max_frames.clamp(1, 6).min(total);
    let mut frames = Vec::with_capacity(count);
    for idx in 0..count {
        let cell = (((idx as f64) + 0.5) * (total as f64) / (count as f64)) as usize;
        let clamped_cell = cell.min(total.saturating_sub(1));
        let cx = ((clamped_cell as u32) % cols) * cell_w;
        let cy = ((clamped_cell as u32) / cols) * cell_h;
        let sub = img.crop_imm(cx, cy, cell_w, cell_h).to_rgb8();
        let mut out = Cursor::new(Vec::new());
        let mut enc = JpegEncoder::new_with_quality(&mut out, 82);
        if enc
            .encode(
                sub.as_raw(),
                sub.width(),
                sub.height(),
                image::ExtendedColorType::Rgb8,
            )
            .is_ok()
        {
            let bytes = out.into_inner();
            if !bytes.is_empty() && bytes.len() <= MAX_KEYFRAME_BYTES {
                frames.push(("image/jpeg".to_owned(), bytes));
            }
        }
    }
    frames
}

/// Encode the **entire** audio track (no 45s clipping) as compact mono MP3 within `max_payload_bytes`.
/// Automatically steps down bitrate (`64k -> 48k -> 32k`) for very long tracks to keep the full song.
pub fn prepare_full_track_audio(
    src_path: &Path,
    max_payload_bytes: usize,
) -> Option<(String, Vec<u8>)> {
    if !src_path.is_file() {
        return None;
    }
    let cap = max_payload_bytes.clamp(64 * 1024, 14 * 1024 * 1024);
    if has_ffmpeg()
        && let Some(work) = TempWorkDir::new("silian-audio-full")
    {
        for bitrate in ["64k", "48k", "32k"] {
            let out_mp3 = work.path().join(format!("full-{bitrate}.mp3"));
            let args = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-y".into(),
                "-i".into(),
                src_path.to_string_lossy().into_owned(),
                "-vn".into(),
                "-ac".into(),
                "1".into(),
                "-ar".into(),
                "24000".into(),
                "-b:a".into(),
                bitrate.into(),
                "-f".into(),
                "mp3".into(),
                out_mp3.to_string_lossy().into_owned(),
            ];
            if run_ffmpeg_bounded(&args, 60)
                && let Ok(raw) = fs::read(&out_mp3)
                && !raw.is_empty()
                && raw.len() <= cap
            {
                return Some(("audio/mpeg".to_owned(), raw));
            }
        }
    }

    // Fallback: if ffmpeg is unavailable or input is already small enough, send raw audio bytes.
    let meta = fs::metadata(src_path).ok()?;
    if meta.len() > 0 && (meta.len() as usize) <= cap {
        let raw = fs::read(src_path).ok()?;
        let ext = src_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mime = match ext.as_str() {
            "m4a" | "mp4" => "audio/mp4",
            "ogg" => "audio/ogg",
            "wav" => "audio/wav",
            "flac" => "audio/flac",
            _ => "audio/mpeg",
        };
        return Some((mime.to_owned(), raw));
    }
    None
}

/// Prepare a compact MP4 video body (`<= max_payload_bytes`) for direct `video_url` multimodal input.
/// Uses fast passthrough if the downloaded MP4 already fits the byte budget; otherwise transcodes
/// with `ffmpeg` preserving both visual frames and mono AAC audio.
pub fn prepare_compact_video(
    src_path: &Path,
    max_payload_bytes: usize,
) -> Option<(String, Vec<u8>)> {
    if !src_path.is_file() {
        return None;
    }
    let cap = max_payload_bytes.clamp(512 * 1024, 14 * 1024 * 1024);

    // Fast passthrough when already compact enough (<= 4 MiB) for snappy multimodal upload;
    // larger MP4s (e.g. 5..10 MiB) are transcoded down to ~1.5-3 MiB with ffmpeg first.
    let fast_passthrough_cap = cap.min(4 * 1024 * 1024);
    if let Ok(meta) = fs::metadata(src_path)
        && meta.len() > 0
        && (meta.len() as usize) <= fast_passthrough_cap
        && let Ok(raw) = fs::read(src_path)
        && is_mp4_header(&raw)
    {
        return Some(("video/mp4".to_owned(), raw));
    }

    if has_ffmpeg()
        && let Some(work) = TempWorkDir::new("silian-video-compact")
    {
        let profiles = [
            ("p1", "scale='min(480,iw)':-2", "2", "32", "48k"),
            ("p2", "scale='min(360,iw)':-2", "1", "36", "32k"),
        ];
        for (tag, vf, fps, crf, ab) in profiles {
            let out_mp4 = work.path().join(format!("compact-{tag}.mp4"));
            let args = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-y".into(),
                "-i".into(),
                src_path.to_string_lossy().into_owned(),
                "-vf".into(),
                vf.into(),
                "-r".into(),
                fps.into(),
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "veryfast".into(),
                "-crf".into(),
                crf.into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
                "-c:a".into(),
                "aac".into(),
                "-ac".into(),
                "1".into(),
                "-b:a".into(),
                ab.into(),
                "-movflags".into(),
                "+faststart".into(),
                out_mp4.to_string_lossy().into_owned(),
            ];
            if run_ffmpeg_bounded(&args, 90)
                && let Ok(raw) = fs::read(&out_mp4)
                && !raw.is_empty()
                && raw.len() <= cap
            {
                return Some(("video/mp4".to_owned(), raw));
            }
        }
    }

    None
}

fn is_mp4_header(bytes: &[u8]) -> bool {
    bytes.get(4..8) == Some(b"ftyp")
}

/// Extract evenly spaced JPEG keyframes from a local video file (fallback when direct video fails).
pub fn extract_video_keyframes(
    src_path: &Path,
    duration_seconds: u32,
    max_frames: usize,
) -> Vec<(String, Vec<u8>)> {
    if !src_path.is_file() || !has_ffmpeg() {
        return Vec::new();
    }
    let Some(work) = TempWorkDir::new("silian-frames") else {
        return Vec::new();
    };
    let count = max_frames.clamp(1, 6);
    let offsets: Vec<u32> = if (duration_seconds as usize) >= count * 4 {
        (0..count)
            .map(|i| {
                let num = (duration_seconds as usize) * (i + 1);
                (num / (count + 1)).max(1) as u32
            })
            .collect()
    } else {
        (0..count).map(|i| (i * 2) as u32).collect()
    };

    let mut frames = Vec::with_capacity(count);
    for (idx, sec) in offsets.into_iter().enumerate() {
        let out_jpg = work.path().join(format!("f{idx}.jpg"));
        let args = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-ss".into(),
            sec.to_string(),
            "-i".into(),
            src_path.to_string_lossy().into_owned(),
            "-frames:v".into(),
            "1".into(),
            "-vf".into(),
            "scale='min(768,iw)':-2".into(),
            "-q:v".into(),
            "5".into(),
            out_jpg.to_string_lossy().into_owned(),
        ];
        if run_ffmpeg_bounded(&args, 20)
            && let Ok(raw) = fs::read(&out_jpg)
            && !raw.is_empty()
            && raw.len() <= MAX_KEYFRAME_BYTES
        {
            frames.push(("image/jpeg".to_owned(), raw));
        }
    }
    frames
}

pub fn audio_format_from_mime(mime: &str) -> &'static str {
    let low = mime.to_ascii_lowercase();
    if low.contains("wav") {
        "wav"
    } else if low.contains("ogg") {
        "ogg"
    } else if low.contains("flac") {
        "flac"
    } else if low.contains("mp4") || low.contains("m4a") || low.contains("aac") {
        "m4a"
    } else {
        "mp3"
    }
}
