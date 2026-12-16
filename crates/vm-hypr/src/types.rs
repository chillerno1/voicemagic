use serde::{Deserialize, Serialize};
use vm_protocol::ActionStep;

pub const DIFF_GRID_WIDTH: u32 = 256;
pub const DIFF_GRID_HEIGHT: u32 = 160;
pub const DIFF_GRID_LEN: usize = (DIFF_GRID_WIDTH * DIFF_GRID_HEIGHT) as usize;
pub const DIFF_PIXEL_THRESHOLD: u8 = 12;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub transform: u8,
    pub focused: bool,
}

impl MonitorInfo {
    /// Logical `(width, height)` in Hyprland's global layout coordinate space,
    /// accounting for output scale and 90°/270° rotation (`transform % 2 == 1`).
    pub fn logical_size(&self) -> (f64, f64) {
        let scale = if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        };
        let (phys_w, phys_h) = if self.transform % 2 == 1 {
            (self.height.max(1) as f64, self.width.max(1) as f64)
        } else {
            (self.width.max(1) as f64, self.height.max(1) as f64)
        };
        (phys_w / scale, phys_h / scale)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWindowInfo {
    #[serde(default)]
    pub address: String,
    pub class: String,
    pub title: String,
    pub pid: i32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub workspace: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorPos {
    pub x: i32,
    pub y: i32,
}

impl CursorPos {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    pub fn distance_to(self, other: CursorPos) -> f64 {
        let dx = (self.x - other.x) as f64;
        let dy = (self.y - other.y) as f64;
        dx.hypot(dy)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapturedFrame {
    pub jpeg_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub monitor: MonitorInfo,
    pub hash: String,
    pub diff_grid: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriverHealth {
    pub hypr_socket_ok: bool,
    pub ydotool_socket_ok: bool,
    pub grim_ok: bool,
    pub wtype_ok: bool,
    pub wl_copy_ok: bool,
    pub focused_monitor: Option<MonitorInfo>,
    pub notes: Vec<String>,
}

impl DriverHealth {
    pub fn is_healthy(&self) -> bool {
        self.hypr_socket_ok
            && self.ydotool_socket_ok
            && self.grim_ok
            && self.wtype_ok
            && self.wl_copy_ok
            && self.focused_monitor.is_some()
    }
}

/// Maps normalized `[0.0, 1000.0]` monitor coordinates (matching `vm_protocol::ActionStep`)
/// to global Hyprland logical pixel coordinates `(x, y)` on `mon`.
///
/// Accounts for monitor origin `(mon.x, mon.y)`, fractional/integer output `scale`,
/// and 90°/270° rotation (`transform % 2 == 1`). Coordinates are clamped to stay
/// inside `mon`'s logical bounds so `(1000.0, 1000.0)` never bleeds onto an adjacent monitor.
pub fn norm_to_monitor_px(norm_x: f64, norm_y: f64, mon: &MonitorInfo) -> (i32, i32) {
    let nx = if norm_x.is_finite() {
        norm_x.clamp(0.0, 1000.0)
    } else {
        0.0
    };
    let ny = if norm_y.is_finite() {
        norm_y.clamp(0.0, 1000.0)
    } else {
        0.0
    };

    let (log_w, log_h) = mon.logical_size();
    let max_offset_x = (log_w.round() as i32 - 1).max(0);
    let max_offset_y = (log_h.round() as i32 - 1).max(0);

    let offset_x = ((nx / 1000.0) * log_w).round() as i32;
    let offset_y = ((ny / 1000.0) * log_h).round() as i32;

    (
        mon.x + offset_x.clamp(0, max_offset_x),
        mon.y + offset_y.clamp(0, max_offset_y),
    )
}

/// Maps a normalized `[0.0, 1000.0]` rectangle `(x, y, w, h)` to global Hyprland
/// logical geometry `(gx, gy, gw, gh)` suitable for `grim -g`.
pub fn norm_rect_to_monitor_px(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    mon: &MonitorInfo,
) -> (i32, i32, u32, u32) {
    let nx = if x.is_finite() { x.clamp(0.0, 1000.0) } else { 0.0 };
    let ny = if y.is_finite() { y.clamp(0.0, 1000.0) } else { 0.0 };
    let nw = if w.is_finite() { w.clamp(0.0, 1000.0 - nx) } else { 0.0 };
    let nh = if h.is_finite() { h.clamp(0.0, 1000.0 - ny) } else { 0.0 };

    let (log_w, log_h) = mon.logical_size();
    let total_w = (log_w.round() as i32).max(1);
    let total_h = (log_h.round() as i32).max(1);

    let mut x1 = ((nx / 1000.0) * log_w).round() as i32;
    let mut y1 = ((ny / 1000.0) * log_h).round() as i32;
    let x2 = (((nx + nw) / 1000.0) * log_w).round() as i32;
    let y2 = (((ny + nh) / 1000.0) * log_h).round() as i32;

    x1 = x1.clamp(0, total_w - 1);
    y1 = y1.clamp(0, total_h - 1);
    let x2 = x2.clamp(x1 + 1, total_w);
    let y2 = y2.clamp(y1 + 1, total_h);

    (mon.x + x1, mon.y + y1, (x2 - x1) as u32, (y2 - y1) as u32)
}

/// Returns the expected cursor position in global logical pixels after executing `step`
/// on `mon`, if `step` moves the pointer to an explicit coordinate.
pub fn expected_cursor_after_step(step: &ActionStep, mon: &MonitorInfo) -> Option<CursorPos> {
    let (nx, ny) = match step {
        ActionStep::Move { x, y } => (*x, *y),
        ActionStep::Click { x: Some(x), y: Some(y) }
        | ActionStep::DoubleClick { x: Some(x), y: Some(y) }
        | ActionStep::RightClick { x: Some(x), y: Some(y) } => (*x, *y),
        ActionStep::Drag { x2, y2, .. } => (*x2, *y2),
        _ => return None,
    };
    let (px, py) = norm_to_monitor_px(nx, ny, mon);
    Some(CursorPos::new(px, py))
}

/// Computes the fraction of pixels in `[0.0, 1.0]` whose grayscale intensity changed
/// by at least `DIFF_PIXEL_THRESHOLD` between two `256x160` diff grids.
pub fn changed_ratio(prev: &[u8], curr: &[u8]) -> f32 {
    changed_ratio_with_threshold(prev, curr, DIFF_PIXEL_THRESHOLD)
}

/// Computes the fraction of pixels in `[0.0, 1.0]` whose grayscale intensity changed
/// by at least `pixel_threshold`.
pub fn changed_ratio_with_threshold(prev: &[u8], curr: &[u8], pixel_threshold: u8) -> f32 {
    if prev.is_empty() && curr.is_empty() {
        return 0.0;
    }
    if prev.len() != curr.len() {
        return 1.0;
    }
    let changed = prev
        .iter()
        .zip(curr.iter())
        .filter(|(a, b)| a.abs_diff(**b) >= pixel_threshold)
        .count();
    changed as f32 / prev.len() as f32
}
