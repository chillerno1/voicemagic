use crate::error::{HyprError, Result};
use crate::types::{ActiveWindowInfo, CursorPos, MonitorInfo};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use vm_protocol::WindowOperation;

const IPC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyprEvent {
    pub kind: String,
    pub data: String,
}

/// Parses a single line from Hyprland's `.socket2.sock` (`EVENT>>DATA`).
pub fn parse_event_line(line: &str) -> Option<HyprEvent> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let (kind, data) = trimmed.split_once(">>")?;
    if kind.is_empty() {
        return None;
    }
    Some(HyprEvent {
        kind: kind.to_string(),
        data: data.to_string(),
    })
}

/// Resolves `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`.
pub fn hypr_socket_path() -> Result<PathBuf> {
    hypr_instance_dir().map(|d| d.join(".socket.sock"))
}

/// Resolves `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock`.
pub fn hypr_event_socket_path() -> Result<PathBuf> {
    hypr_instance_dir().map(|d| d.join(".socket2.sock"))
}

fn hypr_instance_dir() -> Result<PathBuf> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or(HyprError::MissingEnv("XDG_RUNTIME_DIR"))?;
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or(HyprError::MissingEnv("HYPRLAND_INSTANCE_SIGNATURE"))?;
    Ok(PathBuf::from(runtime_dir).join("hypr").join(sig))
}

#[derive(Debug, Clone)]
pub struct HyprIpc {
    socket_path: PathBuf,
    event_socket_path: PathBuf,
    lua_dispatch: Arc<AtomicBool>,
}

impl HyprIpc {
    pub fn from_env() -> Result<Self> {
        let dir = hypr_instance_dir()?;
        Ok(Self {
            socket_path: dir.join(".socket.sock"),
            event_socket_path: dir.join(".socket2.sock"),
            lua_dispatch: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn with_paths(socket_path: PathBuf, event_socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            event_socket_path,
            lua_dispatch: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn event_socket_path(&self) -> &Path {
        &self.event_socket_path
    }

    /// Sends a raw Hyprland IPC request over `.socket.sock` and returns the full response.
    pub async fn request_raw(&self, command: &str) -> Result<String> {
        if command.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
            return Err(HyprError::IpcResponse(
                "IPC command must not contain control characters".to_string(),
            ));
        }
        let path = self.socket_path.clone();
        let fut = async {
            let mut stream = UnixStream::connect(&path).await.map_err(|source| {
                HyprError::SocketIo {
                    path: path.clone(),
                    source,
                }
            })?;
            stream
                .write_all(command.as_bytes())
                .await
                .map_err(|source| HyprError::SocketIo {
                    path: path.clone(),
                    source,
                })?;
            stream.shutdown().await.map_err(|source| HyprError::SocketIo {
                path: path.clone(),
                source,
            })?;
            let mut buf = Vec::with_capacity(4096);
            stream
                .read_to_end(&mut buf)
                .await
                .map_err(|source| HyprError::SocketIo {
                    path: path.clone(),
                    source,
                })?;
            Ok::<String, HyprError>(String::from_utf8_lossy(&buf).into_owned())
        };

        tokio::time::timeout(IPC_TIMEOUT, fut)
            .await
            .map_err(|_| HyprError::IpcTimeout {
                command: command.to_string(),
                timeout_ms: IPC_TIMEOUT.as_millis() as u64,
            })?
    }

    /// Queries a JSON Hyprland IPC endpoint such as `"j/monitors"`, `"j/cursorpos"`,
    /// `"j/activewindow"`, or `"j/clients"`.
    pub async fn query_json<T: DeserializeOwned>(&self, query: &str) -> Result<T> {
        let raw = self.request_raw(query).await?;
        let parsed = serde_json::from_str::<T>(raw.trim())?;
        Ok(parsed)
    }

    /// Executes a Hyprland dispatcher command (e.g., `"dispatch movecursor 100 200"`
    /// or `"movecursor 100 200"`).
    ///
    /// Automatically supports both classic Hyprlang IPC (`dispatch movecursor x y`)
    /// and Hyprland 0.57+ Lua IPC (`dispatch hl.dsp.cursor.move({x=..., y=...})`),
    /// caching Lua mode on the first Lua shorthand response.
    pub async fn dispatch(&self, cmd: &str) -> Result<()> {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return Err(HyprError::IpcResponse(
                "dispatch command cannot be empty".to_string(),
            ));
        }
        let stripped = trimmed.strip_prefix("dispatch ").unwrap_or(trimmed).trim();

        if self.lua_dispatch.load(Ordering::Relaxed)
            && let Some(lua_wire) = legacy_to_lua_dispatch(stripped)
        {
            let resp = self.request_raw(&lua_wire).await?;
            let trimmed_resp = resp.trim();
            return if trimmed_resp.eq_ignore_ascii_case("ok") {
                Ok(())
            } else {
                Err(HyprError::IpcResponse(format!(
                    "'{lua_wire}' returned '{trimmed_resp}'"
                )))
            };
        }

        let wire = if trimmed.starts_with("dispatch ") {
            trimmed.to_string()
        } else {
            format!("dispatch {trimmed}")
        };
        let resp = self.request_raw(&wire).await?;
        let trimmed_resp = resp.trim();
        if trimmed_resp.eq_ignore_ascii_case("ok") {
            return Ok(());
        }

        // Hyprland 0.57+ Lua config mode treats `dispatch ...` as `hl.dispatch(...)`.
        if trimmed_resp.contains("hl.dispatch")
            && let Some(lua_wire) = legacy_to_lua_dispatch(stripped)
        {
            self.lua_dispatch.store(true, Ordering::Relaxed);
            let lua_resp = self.request_raw(&lua_wire).await?;
            let lua_trimmed = lua_resp.trim();
            return if lua_trimmed.eq_ignore_ascii_case("ok") {
                Ok(())
            } else {
                Err(HyprError::IpcResponse(format!(
                    "'{lua_wire}' returned '{lua_trimmed}'"
                )))
            };
        }

        Err(HyprError::IpcResponse(format!(
            "'{wire}' returned '{trimmed_resp}'"
        )))
    }

    pub async fn monitors(&self) -> Result<Vec<MonitorInfo>> {
        let raw: Vec<RawHyprMonitor> = self.query_json("j/monitors").await?;
        Ok(raw
            .into_iter()
            .filter(|m| !m.disabled)
            .map(MonitorInfo::from)
            .collect())
    }

    pub async fn focused_monitor(&self) -> Result<MonitorInfo> {
        let monitors = self.monitors().await?;
        monitors
            .iter()
            .find(|m| m.focused)
            .cloned()
            .or_else(|| monitors.into_iter().next())
            .ok_or(HyprError::NoFocusedMonitor)
    }

    pub async fn cursor_pos(&self) -> Result<CursorPos> {
        self.query_json("j/cursorpos").await
    }

    pub async fn active_window(&self) -> Result<Option<ActiveWindowInfo>> {
        let raw: RawHyprWindow = self.query_json("j/activewindow").await?;
        Ok(raw.into_info())
    }

    pub async fn clients(&self) -> Result<Vec<ActiveWindowInfo>> {
        let raw: Vec<RawHyprWindow> = self.query_json("j/clients").await?;
        Ok(raw.into_iter().filter_map(RawHyprWindow::into_info).collect())
    }

    /// Returns visible (mapped, non-hidden) windows on the focused monitor's active workspace.
    pub async fn visible_windows_on_focused_monitor(&self) -> Result<Vec<ActiveWindowInfo>> {
        let raw_monitors: Vec<RawHyprMonitor> = self.query_json("j/monitors").await?;
        let active_ws = raw_monitors
            .iter()
            .filter(|m| !m.disabled)
            .find(|m| m.focused)
            .or_else(|| raw_monitors.iter().find(|m| !m.disabled))
            .map(|m| m.active_workspace.resolved_name())
            .unwrap_or_default();

        let raw_clients: Vec<RawHyprWindow> = self.query_json("j/clients").await?;
        let mut out = Vec::new();
        for win in raw_clients {
            if !win.mapped || win.hidden || win.size[0] <= 0 || win.size[1] <= 0 {
                continue;
            }
            let ws_name = win.workspace.resolved_name();
            if !active_ws.is_empty() && ws_name != active_ws {
                continue;
            }
            if let Some(info) = win.into_info() {
                out.push(info);
            }
        }
        Ok(out)
    }

    pub async fn move_cursor(&self, x: i32, y: i32) -> Result<()> {
        self.dispatch(&format!("movecursor {x} {y}")).await
    }

    pub async fn switch_workspace(&self, target: &str) -> Result<()> {
        let arg = parse_workspace_dispatch_arg(target)?;
        self.dispatch(&format!("workspace {arg}")).await
    }

    pub async fn window_op(&self, op: WindowOperation) -> Result<()> {
        let cmd = match op {
            WindowOperation::Fullscreen => "fullscreen 0",
            WindowOperation::ToggleFloat => "togglefloating",
            WindowOperation::Close => "killactive",
            WindowOperation::FocusLast => "focuscurrentorlast",
        };
        self.dispatch(cmd).await
    }

    pub async fn focus_window(&self, address: &str) -> Result<()> {
        let addr = address.trim();
        let valid = !addr.is_empty()
            && addr.len() <= 64
            && addr
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !valid {
            return Err(HyprError::InvalidWindowAddress(address.to_string()));
        }
        self.dispatch(&format!("focuswindow address:{addr}")).await
    }

    /// Connects to `.socket2.sock` and streams parsed Hyprland events until the
    /// socket closes or the receiver is dropped.
    pub async fn subscribe_events(&self) -> Result<mpsc::Receiver<HyprEvent>> {
        let path = self.event_socket_path.clone();
        let stream = UnixStream::connect(&path).await.map_err(|source| {
            HyprError::SocketIo {
                path: path.clone(),
                source,
            }
        })?;

        let (tx, rx) = mpsc::channel(128);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(event) = parse_event_line(&line)
                    && tx.send(event).await.is_err()
                {
                    break;
                }
            }
        });
        Ok(rx)
    }
}

pub fn parse_workspace_dispatch_arg(target: &str) -> Result<String> {
    let norm = target.trim().to_ascii_lowercase();
    if let Ok(num) = norm.parse::<u8>()
        && (1..=10).contains(&num)
    {
        return Ok(num.to_string());
    }
    match norm.as_str() {
        "next" => Ok("r+1".to_string()),
        "prev" | "previous" => Ok("r-1".to_string()),
        _ => Err(HyprError::InvalidWorkspace(target.to_string())),
    }
}

/// Translates classic Hyprlang dispatcher syntax (without leading `"dispatch "`) into
/// Hyprland 0.57+ Lua `hl.dsp.*` syntax for `.socket.sock` IPC.
pub fn legacy_to_lua_dispatch(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.starts_with("hl.dsp.") {
        return Some(format!("dispatch {trimmed}"));
    }
    let mut parts = trimmed.split_whitespace();
    let verb = parts.next()?;
    match verb {
        "movecursor" => {
            let x: i32 = parts.next()?.parse().ok()?;
            let y: i32 = parts.next()?.parse().ok()?;
            Some(format!("dispatch hl.dsp.cursor.move({{x={x}, y={y}}})"))
        }
        "workspace" => {
            let arg = parts.next()?;
            if arg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'_')) {
                Some(format!("dispatch hl.dsp.focus({{workspace=\"{arg}\"}})"))
            } else {
                None
            }
        }
        "fullscreen" => Some("dispatch hl.dsp.window.fullscreen()".to_string()),
        "togglefloating" => Some("dispatch hl.dsp.window.float()".to_string()),
        "killactive" => Some("dispatch hl.dsp.window.close()".to_string()),
        "focuscurrentorlast" => Some("dispatch hl.dsp.focus({last=true})".to_string()),
        "focuswindow" => {
            let target = parts.next()?;
            if target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
            {
                Some(format!("dispatch hl.dsp.focus({{window=\"{target}\"}})"))
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct RawHyprMonitor {
    #[serde(default)]
    name: String,
    #[serde(default)]
    x: i32,
    #[serde(default)]
    y: i32,
    #[serde(default)]
    width: i32,
    #[serde(default)]
    height: i32,
    #[serde(default = "default_scale")]
    scale: f64,
    #[serde(default)]
    transform: u8,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    disabled: bool,
    #[serde(default, rename = "activeWorkspace")]
    active_workspace: RawHyprWorkspace,
}

fn default_scale() -> f64 {
    1.0
}

impl From<RawHyprMonitor> for MonitorInfo {
    fn from(m: RawHyprMonitor) -> Self {
        Self {
            name: m.name,
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
            scale: m.scale,
            transform: m.transform,
            focused: m.focused,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawHyprWorkspace {
    #[serde(default)]
    id: i32,
    #[serde(default)]
    name: String,
}

impl RawHyprWorkspace {
    fn resolved_name(&self) -> String {
        if !self.name.is_empty() {
            self.name.clone()
        } else if self.id != 0 {
            self.id.to_string()
        } else {
            String::new()
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawHyprWindow {
    #[serde(default)]
    address: String,
    #[serde(default)]
    class: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    pid: i32,
    #[serde(default)]
    at: [i32; 2],
    #[serde(default)]
    size: [i32; 2],
    #[serde(default = "default_true")]
    mapped: bool,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    workspace: RawHyprWorkspace,
}

fn default_true() -> bool {
    true
}

impl RawHyprWindow {
    fn into_info(self) -> Option<ActiveWindowInfo> {
        if self.address.is_empty() && self.class.is_empty() && self.pid == 0 {
            return None;
        }
        let workspace = self.workspace.resolved_name();
        Some(ActiveWindowInfo {
            address: self.address,
            class: self.class,
            title: self.title,
            pid: self.pid,
            x: self.at[0],
            y: self.at[1],
            width: self.size[0],
            height: self.size[1],
            workspace,
        })
    }
}
