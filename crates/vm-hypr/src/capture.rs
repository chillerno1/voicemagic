use crate::error::{HyprError, Result};
use crate::types::{
    CapturedFrame, DIFF_GRID_HEIGHT, DIFF_GRID_WIDTH, MonitorInfo, norm_rect_to_monitor_px,
};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, Rgb, RgbImage};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const DEFAULT_MAX_IMAGE_EDGE: u32 = 2560;
pub const DEFAULT_JPEG_QUALITY: u8 = 88;

/// Captures the given monitor via `grim -o <name> -t png -l 1 -`, downscales to
/// `max(w, h) <= max_image_edge`, encodes JPEG at `jpeg_quality`, computes a
/// `blake3` hex hash, and extracts the `256x160` grayscale `diff_grid`.
pub async fn capture_monitor(
    monitor: &MonitorInfo,
    max_image_edge: u32,
    jpeg_quality: u8,
) -> Result<CapturedFrame> {
    let output = Command::new("grim")
        .args(["-o", &monitor.name, "-t", "png", "-l", "1", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| HyprError::CommandFailed {
            program: "grim".to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(HyprError::CommandFailed {
            program: "grim".to_string(),
            message: if stderr.is_empty() {
                format!("exited with {}", output.status)
            } else {
                stderr
            },
        });
    }

    let png_bytes = output.stdout;
    let monitor_owned = monitor.clone();
    tokio::task::spawn_blocking(move || {
        process_captured_image(&png_bytes, monitor_owned, max_image_edge, jpeg_quality)
    })
    .await
    .map_err(|e| HyprError::CommandFailed {
        program: "image-encode".to_string(),
        message: format!("blocking encode task failed: {e}"),
    })?
}

/// Decodes raw PNG/JPEG bytes, produces a `256x160` grayscale `diff_grid`, downscales
/// to `max(w, h) <= max_image_edge`, encodes JPEG at `jpeg_quality`, and hashes with `blake3`.
pub fn process_captured_image(
    image_bytes: &[u8],
    monitor: MonitorInfo,
    max_image_edge: u32,
    jpeg_quality: u8,
) -> Result<CapturedFrame> {
    let img = image::load_from_memory(image_bytes)?;
    encode_dynamic_image(img, monitor, max_image_edge, jpeg_quality)
}

/// Builds a valid `CapturedFrame` from a solid grayscale value (useful for tests & mocks).
pub fn encode_solid_frame(
    monitor: MonitorInfo,
    width: u32,
    height: u32,
    luma: u8,
    jpeg_quality: u8,
) -> Result<CapturedFrame> {
    let rgb = RgbImage::from_pixel(width.max(1), height.max(1), Rgb([luma, luma, luma]));
    encode_dynamic_image(
        DynamicImage::ImageRgb8(rgb),
        monitor,
        width.max(height),
        jpeg_quality,
    )
}

fn encode_dynamic_image(
    img: DynamicImage,
    monitor: MonitorInfo,
    max_image_edge: u32,
    jpeg_quality: u8,
) -> Result<CapturedFrame> {
    let diff_grid = img
        .resize_exact(DIFF_GRID_WIDTH, DIFF_GRID_HEIGHT, FilterType::Triangle)
        .to_luma8()
        .into_raw();

    let (w, h) = (img.width(), img.height());
    let resized = if max_image_edge > 0 && w.max(h) > max_image_edge {
        img.resize(max_image_edge, max_image_edge, FilterType::CatmullRom)
    } else {
        img
    };

    let rgb = resized.to_rgb8();
    let out_w = rgb.width();
    let out_h = rgb.height();

    let mut jpeg_bytes = Vec::with_capacity((out_w as usize * out_h as usize) / 8);
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, jpeg_quality.clamp(1, 100));
    encoder.encode_image(&rgb)?;

    let hash = blake3::hash(&jpeg_bytes).to_hex().to_string();

    Ok(CapturedFrame {
        jpeg_bytes,
        width: out_w,
        height: out_h,
        monitor,
        hash,
        diff_grid,
    })
}

/// Captures a normalized `[0, 1000]` rectangle on `mon` with `grim -g` and copies
/// the PNG bytes into the Wayland clipboard via `wl-copy --type image/png`.
pub async fn copy_region(mon: &MonitorInfo, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return Err(HyprError::InvalidGeometry(format!(
            "invalid copy_region rect ({x}, {y}, {w}, {h})"
        )));
    }
    let (gx, gy, gw, gh) = norm_rect_to_monitor_px(x, y, w, h, mon);
    copy_region_px(gx, gy, gw, gh).await
}

/// Captures a global logical pixel rectangle `(x, y, w, h)` via `grim -g` and pipes
/// PNG bytes directly into `wl-copy --type image/png`.
pub async fn copy_region_px(x: i32, y: i32, w: u32, h: u32) -> Result<()> {
    if w == 0 || h == 0 {
        return Err(HyprError::InvalidGeometry(format!(
            "copy_region_px requires positive size, got {w}x{h}"
        )));
    }
    let geom = format!("{x},{y} {w}x{h}");
    let grim_out = Command::new("grim")
        .args(["-g", &geom, "-t", "png", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| HyprError::CommandFailed {
            program: "grim".to_string(),
            message: e.to_string(),
        })?;

    if !grim_out.status.success() {
        let stderr = String::from_utf8_lossy(&grim_out.stderr).trim().to_string();
        return Err(HyprError::CommandFailed {
            program: "grim".to_string(),
            message: if stderr.is_empty() {
                format!("exited with {}", grim_out.status)
            } else {
                stderr
            },
        });
    }

    // Keep stdout/stderr attached to /dev/null so wl-copy's forked clipboard
    // server never holds open pipes that would block process completion.
    let mut child = Command::new("wl-copy")
        .args(["--type", "image/png"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| HyprError::CommandFailed {
            program: "wl-copy".to_string(),
            message: e.to_string(),
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&grim_out.stdout)
            .await
            .map_err(|e| HyprError::CommandFailed {
                program: "wl-copy".to_string(),
                message: format!("failed writing PNG to wl-copy stdin: {e}"),
            })?;
        stdin.shutdown().await.map_err(|e| HyprError::CommandFailed {
            program: "wl-copy".to_string(),
            message: format!("failed closing wl-copy stdin: {e}"),
        })?;
    }

    let status = child.wait().await.map_err(|e| HyprError::CommandFailed {
        program: "wl-copy".to_string(),
        message: e.to_string(),
    })?;

    if !status.success() {
        return Err(HyprError::CommandFailed {
            program: "wl-copy".to_string(),
            message: format!("exited with {status}"),
        });
    }
    Ok(())
}
