use crate::act::{self, MouseButton, find_in_path, resolved_ydotool_socket};
use crate::capture;
use crate::error::{HyprError, Result};
use crate::ipc::HyprIpc;
use crate::types::{
    ActiveWindowInfo, CapturedFrame, CursorPos, DriverHealth, MonitorInfo, norm_to_monitor_px,
};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixDatagram as StdUnixDatagram;
use std::time::Duration;
use tokio::net::UnixStream;
use vm_protocol::{ActionStep, MAX_WAIT_MS};

#[async_trait]
pub trait DesktopDriver: Send + Sync {
    async fn focused_monitor(&self) -> Result<MonitorInfo>;
    async fn active_window(&self) -> Result<Option<ActiveWindowInfo>>;
    async fn visible_windows(&self) -> Result<Vec<ActiveWindowInfo>> {
        Ok(Vec::new())
    }
    async fn cursor_pos(&self) -> Result<CursorPos>;
    async fn capture_frame(&self, max_edge: u32, quality: u8) -> Result<CapturedFrame>;
    async fn execute_step(&self, step: &ActionStep, mon: &MonitorInfo) -> Result<()>;
    async fn doctor(&self) -> DriverHealth;
    async fn restore_window(&self, address: &str) -> Result<()>;
}

#[derive(Debug, Clone)]
pub struct HyprDriver {
    ipc: Option<HyprIpc>,
    init_error: Option<String>,
    extra_apps: BTreeMap<String, Vec<String>>,
}

impl Default for HyprDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl HyprDriver {
    /// Creates a live `HyprDriver` from environment variables. Never fails at
    /// construction time so `doctor()` can diagnose missing Hyprland env vars cleanly.
    pub fn new() -> Self {
        match HyprIpc::from_env() {
            Ok(ipc) => Self {
                ipc: Some(ipc),
                init_error: None,
                extra_apps: BTreeMap::new(),
            },
            Err(e) => Self {
                ipc: None,
                init_error: Some(e.to_string()),
                extra_apps: BTreeMap::new(),
            },
        }
    }

    /// Strict constructor that fails immediately if Hyprland IPC env vars are absent.
    pub fn from_env() -> Result<Self> {
        let ipc = HyprIpc::from_env()?;
        Ok(Self {
            ipc: Some(ipc),
            init_error: None,
            extra_apps: BTreeMap::new(),
        })
    }

    /// Constructs a `HyprDriver` bound to a custom `HyprIpc` instance (useful for tests).
    pub fn with_ipc(ipc: HyprIpc) -> Self {
        Self {
            ipc: Some(ipc),
            init_error: None,
            extra_apps: BTreeMap::new(),
        }
    }

    /// Attaches user-configured `[apps]` launcher overrides/additions from `Config`.
    pub fn with_extra_apps(mut self, extra_apps: BTreeMap<String, Vec<String>>) -> Self {
        self.extra_apps = extra_apps;
        self
    }

    pub fn ipc(&self) -> Result<&HyprIpc> {
        if let Some(ref ipc) = self.ipc {
            Ok(ipc)
        } else {
            // Re-probe env in case Hyprland variables were populated dynamically.
            Err(HyprError::IpcResponse(
                self.init_error
                    .clone()
                    .unwrap_or_else(|| "Hyprland IPC not initialized".to_string()),
            ))
        }
    }
}

fn validate_coord_pair(x: f64, y: f64) -> Result<()> {
    if !x.is_finite() || !y.is_finite() || !(0.0..=1000.0).contains(&x) || !(0.0..=1000.0).contains(&y)
    {
        return Err(HyprError::InvalidGeometry(format!(
            "coordinates ({x}, {y}) must be finite in [0, 1000]"
        )));
    }
    Ok(())
}

#[async_trait]
impl DesktopDriver for HyprDriver {
    async fn focused_monitor(&self) -> Result<MonitorInfo> {
        self.ipc()?.focused_monitor().await
    }

    async fn active_window(&self) -> Result<Option<ActiveWindowInfo>> {
        self.ipc()?.active_window().await
    }

    async fn visible_windows(&self) -> Result<Vec<ActiveWindowInfo>> {
        self.ipc()?.visible_windows_on_focused_monitor().await
    }

    async fn cursor_pos(&self) -> Result<CursorPos> {
        self.ipc()?.cursor_pos().await
    }

    async fn capture_frame(&self, max_edge: u32, quality: u8) -> Result<CapturedFrame> {
        let mon = self.focused_monitor().await?;
        capture::capture_monitor(&mon, max_edge, quality).await
    }

    async fn execute_step(&self, step: &ActionStep, mon: &MonitorInfo) -> Result<()> {
        tracing::debug!(step = %step.short_description(), monitor = %mon.name, "executing desktop step");
        match step {
            ActionStep::Move { x, y } => {
                validate_coord_pair(*x, *y)?;
                let (px, py) = norm_to_monitor_px(*x, *y, mon);
                act::move_cursor(self.ipc()?, px, py).await
            }
            ActionStep::Click { x, y } => {
                match (x, y) {
                    (Some(nx), Some(ny)) => {
                        validate_coord_pair(*nx, *ny)?;
                        let (px, py) = norm_to_monitor_px(*nx, *ny, mon);
                        act::move_cursor(self.ipc()?, px, py).await?;
                        // Let the target Wayland surface commit hover/focus from flushed pointer motion.
                        tokio::time::sleep(Duration::from_millis(35)).await;
                    }
                    (None, None) => {}
                    _ => {
                        return Err(HyprError::InvalidGeometry(
                            "click requires both x and y or neither".to_string(),
                        ));
                    }
                }
                act::click(MouseButton::Left, 1).await
            }
            ActionStep::DoubleClick { x, y } => {
                match (x, y) {
                    (Some(nx), Some(ny)) => {
                        validate_coord_pair(*nx, *ny)?;
                        let (px, py) = norm_to_monitor_px(*nx, *ny, mon);
                        act::move_cursor(self.ipc()?, px, py).await?;
                        tokio::time::sleep(Duration::from_millis(35)).await;
                    }
                    (None, None) => {}
                    _ => {
                        return Err(HyprError::InvalidGeometry(
                            "double_click requires both x and y or neither".to_string(),
                        ));
                    }
                }
                act::click(MouseButton::Left, 2).await
            }
            ActionStep::RightClick { x, y } => {
                match (x, y) {
                    (Some(nx), Some(ny)) => {
                        validate_coord_pair(*nx, *ny)?;
                        let (px, py) = norm_to_monitor_px(*nx, *ny, mon);
                        act::move_cursor(self.ipc()?, px, py).await?;
                        tokio::time::sleep(Duration::from_millis(35)).await;
                    }
                    (None, None) => {}
                    _ => {
                        return Err(HyprError::InvalidGeometry(
                            "right_click requires both x and y or neither".to_string(),
                        ));
                    }
                }
                act::click(MouseButton::Right, 1).await
            }
            ActionStep::Drag { x1, y1, x2, y2 } => {
                validate_coord_pair(*x1, *y1)?;
                validate_coord_pair(*x2, *y2)?;
                let (px1, py1) = norm_to_monitor_px(*x1, *y1, mon);
                let (px2, py2) = norm_to_monitor_px(*x2, *y2, mon);
                act::drag(self.ipc()?, px1, py1, px2, py2).await
            }
            ActionStep::Scroll { dy, dx } => act::scroll(*dx, *dy).await,
            ActionStep::Press { keys } => act::press_chord(keys).await,
            ActionStep::Type { text } => act::type_text(text).await,
            ActionStep::Open { target } => {
                act::open_target_with_apps(target, &self.extra_apps).await?;
                // Give launched desktop app a brief head start before next screenshot round.
                tokio::time::sleep(Duration::from_millis(450)).await;
                Ok(())
            }
            ActionStep::Workspace { target } => {
                self.ipc()?.switch_workspace(target).await?;
                // Let Hyprland finish the workspace transition before capturing the next frame.
                tokio::time::sleep(Duration::from_millis(220)).await;
                Ok(())
            }
            ActionStep::WindowOp { op } => self.ipc()?.window_op(*op).await,
            ActionStep::Label { .. } | ActionStep::Box { .. } | ActionStep::Line { .. } => {
                // Overlay annotations are rendered by the GTK4 overlay UI, not OS actuation.
                Ok(())
            }
            ActionStep::CopyRegion { x, y, w, h } => {
                validate_coord_pair(*x, *y)?;
                capture::copy_region(mon, *x, *y, *w, *h).await
            }
            ActionStep::Wait { ms } => {
                let capped = (*ms).min(MAX_WAIT_MS) as u64;
                tokio::time::sleep(Duration::from_millis(capped)).await;
                Ok(())
            }
        }
    }

    async fn doctor(&self) -> DriverHealth {
        let mut notes = Vec::new();

        let (hypr_socket_ok, focused_monitor) = match self.ipc() {
            Ok(ipc) => match ipc.focused_monitor().await {
                Ok(mon) => (true, Some(mon)),
                Err(e) => {
                    notes.push(format!("Hyprland IPC check failed: {e}"));
                    (false, None)
                }
            },
            Err(e) => {
                notes.push(format!("Hyprland IPC unavailable: {e}"));
                (false, None)
            }
        };

        let ydotool_bin_ok = find_in_path("ydotool").is_some();
        if !ydotool_bin_ok {
            notes.push("ydotool binary not found in PATH".to_string());
        }
        let ydotool_socket_ok = match resolved_ydotool_socket() {
            Some(sock) => {
                let is_sock = std::fs::metadata(&sock)
                    .map(|m| m.file_type().is_socket())
                    .unwrap_or(false);
                if !is_sock {
                    notes.push(format!(
                        "ydotool socket path {} is not a UNIX socket",
                        sock.display()
                    ));
                    false
                } else if !ydotool_bin_ok {
                    false
                } else {
                    // ydotoold typically binds a SOCK_DGRAM UNIX socket (fall back to SOCK_STREAM
                    // if a build uses stream sockets). Connecting sends zero bytes.
                    let dgram_ok = StdUnixDatagram::unbound()
                        .and_then(|d| d.connect(&sock))
                        .is_ok();
                    if dgram_ok {
                        true
                    } else {
                        match tokio::time::timeout(
                            Duration::from_millis(500),
                            UnixStream::connect(&sock),
                        )
                        .await
                        {
                            Ok(Ok(_)) => true,
                            Ok(Err(e)) => {
                                notes.push(format!(
                                    "failed connecting to ydotoold socket {}: {e}",
                                    sock.display()
                                ));
                                false
                            }
                            Err(_) => {
                                notes.push(format!(
                                    "timed out connecting to ydotoold socket {}",
                                    sock.display()
                                ));
                                false
                            }
                        }
                    }
                }
            }
            None => {
                notes.push(
                    "ydotool socket not found ($YDOTOOL_SOCKET or $XDG_RUNTIME_DIR/.ydotool_socket)"
                        .to_string(),
                );
                false
            }
        };

        let grim_ok = find_in_path("grim").is_some();
        if !grim_ok {
            notes.push("grim binary not found in PATH".to_string());
        }

        let wtype_ok = find_in_path("wtype").is_some();
        if !wtype_ok {
            notes.push("wtype binary not found in PATH".to_string());
        }

        let wl_copy_ok = find_in_path("wl-copy").is_some();
        if !wl_copy_ok {
            notes.push("wl-copy binary not found in PATH".to_string());
        }

        DriverHealth {
            hypr_socket_ok,
            ydotool_socket_ok,
            grim_ok,
            wtype_ok,
            wl_copy_ok,
            focused_monitor,
            notes,
        }
    }

    async fn restore_window(&self, address: &str) -> Result<()> {
        self.ipc()?.focus_window(address).await
    }
}
