use crate::error::{HyprError, Result};
use crate::ipc::HyprIpc;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use vm_protocol::{MAX_PRESS_CHARS, is_allowlisted_open_target};

const MAX_CHORD_MODIFIERS: usize = 4;
const DRAG_INTERPOLATION_STEPS: i32 = 12;
const DRAG_STEP_DELAY_MS: u64 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn ydotool_click_code(self) -> &'static str {
        match self {
            Self::Left => "0xC0",
            Self::Right => "0xC1",
            Self::Middle => "0xC2",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Super,
}

impl Modifier {
    /// Returns the exact modifier token expected by `wtype -M` / `-m`.
    pub fn wtype_name(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl",
            Self::Shift => "shift",
            Self::Alt => "alt",
            Self::Super => "logo",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedChord {
    pub modifiers: Vec<Modifier>,
    pub key: &'static str,
}

impl ParsedChord {
    /// Builds argv for `wtype -M <mod> ... -k <key> -m <mod_rev> ...`.
    pub fn to_wtype_args(&self) -> Vec<String> {
        let mut args = Vec::with_capacity(self.modifiers.len() * 4 + 2);
        for m in &self.modifiers {
            args.push("-M".to_string());
            args.push(m.wtype_name().to_string());
        }
        args.push("-k".to_string());
        args.push(self.key.to_string());
        for m in self.modifiers.iter().rev() {
            args.push("-m".to_string());
            args.push(m.wtype_name().to_string());
        }
        args
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// Resolves the active `ydotoold` UNIX socket path from `YDOTOOL_SOCKET`,
/// `$XDG_RUNTIME_DIR/.ydotool_socket`, or `/tmp/.ydotool_socket`.
pub fn resolved_ydotool_socket() -> Option<PathBuf> {
    if let Ok(sock) = std::env::var("YDOTOOL_SOCKET")
        && !sock.trim().is_empty()
    {
        return Some(PathBuf::from(sock));
    }
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.trim().is_empty()
    {
        let p = PathBuf::from(xdg).join(".ydotool_socket");
        if p.exists() {
            return Some(p);
        }
    }
    let fallback = PathBuf::from("/tmp/.ydotool_socket");
    if fallback.exists() {
        return Some(fallback);
    }
    None
}

/// Searches `$PATH` for an executable binary with the given name.
pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    if bin.is_empty() || bin.contains('/') {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111 != 0)
        {
            return Some(candidate);
        }
    }
    None
}

fn ydotool_command() -> Command {
    let mut cmd = Command::new("ydotool");
    if std::env::var_os("YDOTOOL_SOCKET").is_none()
        && let Some(sock) = resolved_ydotool_socket()
    {
        cmd.env("YDOTOOL_SOCKET", sock);
    }
    cmd
}

async fn run_command_checked(mut cmd: Command, program: &str) -> Result<()> {
    let output = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| HyprError::CommandFailed {
            program: program.to_string(),
            message: e.to_string(),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(HyprError::CommandFailed {
            program: program.to_string(),
            message: if stderr.is_empty() {
                format!("exited with {}", output.status)
            } else {
                stderr
            },
        });
    }
    Ok(())
}

/// Emits a zero-net-displacement synthetic uinput nudge (`+1, 0` then `-1, 0`) so
/// Hyprland updates `follow_mouse` window focus and delivers `wl_pointer.motion` / `:hover`
/// to the surface underneath after `movecursor`.
pub async fn flush_pointer_motion() {
    for dx in ["1", "-1"] {
        let mut cmd = ydotool_command();
        cmd.args(["mousemove", "-x", dx, "-y", "0"]);
        let _ = run_command_checked(cmd, "ydotool").await;
    }
}

/// Moves the pointer directly via Hyprland UNIX socket IPC (`dispatch movecursor X Y`)
/// and flushes real pointer motion so Wayland surfaces update focus and hover state.
pub async fn move_cursor(ipc: &HyprIpc, x: i32, y: i32) -> Result<()> {
    ipc.move_cursor(x, y).await?;
    flush_pointer_motion().await;
    Ok(())
}

/// Performs a mouse click (or multi-click when `count > 1`) via `ydotool click`.
pub async fn click(button: MouseButton, count: u32) -> Result<()> {
    let repeats = count.max(1);
    let mut cmd = ydotool_command();
    cmd.args(["click", "-D", "35"]);
    if repeats > 1 {
        cmd.args(["--repeat", &repeats.to_string()]);
    }
    cmd.arg(button.ydotool_click_code());
    run_command_checked(cmd, "ydotool").await
}

async fn ydotool_click_raw(code: &str) -> Result<()> {
    let mut cmd = ydotool_command();
    cmd.args(["click", code]);
    run_command_checked(cmd, "ydotool").await
}

struct LeftButtonGuard {
    released: bool,
}

impl LeftButtonGuard {
    fn new() -> Self {
        Self { released: false }
    }

    fn disarm(&mut self) {
        self.released = true;
    }
}

impl Drop for LeftButtonGuard {
    fn drop(&mut self) {
        if !self.released {
            let mut cmd = std::process::Command::new("ydotool");
            if std::env::var_os("YDOTOOL_SOCKET").is_none()
                && let Some(sock) = resolved_ydotool_socket()
            {
                cmd.env("YDOTOOL_SOCKET", sock);
            }
            let _ = cmd
                .args(["click", "0x80"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}

/// Drags with the left mouse button from `(x1, y1)` to `(x2, y2)` using Hyprland
/// IPC `movecursor` + `ydotool` button down/up, unconditionally releasing the
/// left button (`0x80`) even on intermediate error or future cancellation.
pub async fn drag(ipc: &HyprIpc, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<()> {
    tracing::debug!(x1, y1, x2, y2, "executing drag");
    ipc.move_cursor(x1, y1).await?;
    flush_pointer_motion().await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    ydotool_click_raw("0x40").await?;
    let mut guard = LeftButtonGuard::new();

    let move_result: Result<()> = async {
        for i in 1..=DRAG_INTERPOLATION_STEPS {
            let t = i as f64 / DRAG_INTERPOLATION_STEPS as f64;
            let ix = (x1 as f64 + (x2 - x1) as f64 * t).round() as i32;
            let iy = (y1 as f64 + (y2 - y1) as f64 * t).round() as i32;
            ipc.move_cursor(ix, iy).await?;
            tokio::time::sleep(Duration::from_millis(DRAG_STEP_DELAY_MS)).await;
        }
        Ok(())
    }
    .await;

    let up_result = ydotool_click_raw("0x80").await;
    guard.disarm();
    move_result?;
    up_result
}

/// Converts a scroll delta in pixels to discrete wheel ticks: `sign * max(1, round(|d| / 120))`.
pub fn pixels_to_wheel_ticks(delta: i32) -> i32 {
    if delta == 0 {
        return 0;
    }
    let mag = ((delta.unsigned_abs() as f64) / 120.0).round() as i32;
    let clamped = mag.max(1);
    if delta > 0 { clamped } else { -clamped }
}

/// Scrolls via `ydotool mousemove -w -- <wx> <wy>`.
pub async fn scroll(dx: i32, dy: i32) -> Result<()> {
    if dx == 0 && dy == 0 {
        return Ok(());
    }
    let wx = pixels_to_wheel_ticks(dx);
    let wy = pixels_to_wheel_ticks(dy);
    let mut cmd = ydotool_command();
    cmd.args([
        "mousemove",
        "-w",
        "--",
        &wx.to_string(),
        &wy.to_string(),
    ]);
    run_command_checked(cmd, "ydotool").await
}

/// Types UTF-8 text via `wtype -` over stdin so no text ever appears in argv or a shell.
pub async fn type_text(text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let mut child = Command::new("wtype")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| HyprError::CommandFailed {
            program: "wtype".to_string(),
            message: e.to_string(),
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|e| HyprError::CommandFailed {
                program: "wtype".to_string(),
                message: format!("failed writing text to wtype stdin: {e}"),
            })?;
        stdin.shutdown().await.map_err(|e| HyprError::CommandFailed {
            program: "wtype".to_string(),
            message: format!("failed closing wtype stdin: {e}"),
        })?;
    }

    let output = child
        .wait_with_output()
        .await
        .map_err(|e| HyprError::CommandFailed {
            program: "wtype".to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(HyprError::CommandFailed {
            program: "wtype".to_string(),
            message: if stderr.is_empty() {
                format!("exited with {}", output.status)
            } else {
                stderr
            },
        });
    }
    Ok(())
}

/// Parses and strictly validates a key chord string such as `"ctrl+shift+t"`,
/// `"primary+v"`, or `"Return"`.
///
/// Rejects control characters, whitespace, shell/flag injection payloads, unknown
/// keysyms, duplicate modifiers, and chords with more than 4 modifiers.
pub fn parse_chord(keys: &str) -> Result<ParsedChord> {
    let trimmed = keys.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PRESS_CHARS {
        return Err(HyprError::InvalidChord {
            chord: keys.to_string(),
            reason: "chord is empty or exceeds max length".to_string(),
        });
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(HyprError::InvalidChord {
            chord: keys.to_string(),
            reason: "chord must not contain whitespace or control characters".to_string(),
        });
    }

    let parts: Vec<&str> = trimmed.split('+').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(HyprError::InvalidChord {
            chord: keys.to_string(),
            reason: "empty token in chord".to_string(),
        });
    }

    let (mod_parts, key_part) = parts.split_at(parts.len() - 1);
    if mod_parts.len() > MAX_CHORD_MODIFIERS {
        return Err(HyprError::InvalidChord {
            chord: keys.to_string(),
            reason: format!("too many modifiers (max {MAX_CHORD_MODIFIERS})"),
        });
    }

    let mut modifiers = Vec::with_capacity(mod_parts.len());
    for raw_mod in mod_parts {
        let m = parse_modifier(raw_mod).ok_or_else(|| HyprError::InvalidChord {
            chord: keys.to_string(),
            reason: format!("unknown modifier '{raw_mod}'"),
        })?;
        if modifiers.contains(&m) {
            return Err(HyprError::InvalidChord {
                chord: keys.to_string(),
                reason: format!("duplicate modifier '{raw_mod}'"),
            });
        }
        modifiers.push(m);
    }

    let key = parse_xkb_key(key_part[0]).ok_or_else(|| HyprError::InvalidChord {
        chord: keys.to_string(),
        reason: format!("disallowed or unknown key symbol '{}'", key_part[0]),
    })?;

    Ok(ParsedChord { modifiers, key })
}

fn parse_modifier(token: &str) -> Option<Modifier> {
    match token.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "primary" => Some(Modifier::Ctrl),
        "shift" => Some(Modifier::Shift),
        "alt" => Some(Modifier::Alt),
        "super" | "meta" => Some(Modifier::Super),
        _ => None,
    }
}

fn parse_xkb_key(token: &str) -> Option<&'static str> {
    let lower = token.to_ascii_lowercase();
    match lower.as_str() {
        "return" | "enter" => Some("Return"),
        "escape" | "esc" => Some("Escape"),
        "backspace" | "bs" => Some("BackSpace"),
        "tab" => Some("Tab"),
        "space" | "spacebar" => Some("space"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "prior" | "pageup" | "page_up" | "pgup" => Some("Prior"),
        "next" | "pagedown" | "page_down" | "pgdn" => Some("Next"),
        "delete" | "del" => Some("Delete"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "insert" | "ins" => Some("Insert"),
        "print" => Some("Print"),
        "minus" => Some("minus"),
        "equal" | "equals" => Some("equal"),
        "plus" => Some("plus"),
        "bracketleft" => Some("bracketleft"),
        "bracketright" => Some("bracketright"),
        "slash" => Some("slash"),
        "backslash" => Some("backslash"),
        "period" => Some("period"),
        "comma" => Some("comma"),
        "semicolon" => Some("semicolon"),
        "apostrophe" => Some("apostrophe"),
        "grave" => Some("grave"),
        "f1" => Some("F1"),
        "f2" => Some("F2"),
        "f3" => Some("F3"),
        "f4" => Some("F4"),
        "f5" => Some("F5"),
        "f6" => Some("F6"),
        "f7" => Some("F7"),
        "f8" => Some("F8"),
        "f9" => Some("F9"),
        "f10" => Some("F10"),
        "f11" => Some("F11"),
        "f12" => Some("F12"),
        "a" => Some("a"),
        "b" => Some("b"),
        "c" => Some("c"),
        "d" => Some("d"),
        "e" => Some("e"),
        "f" => Some("f"),
        "g" => Some("g"),
        "h" => Some("h"),
        "i" => Some("i"),
        "j" => Some("j"),
        "k" => Some("k"),
        "l" => Some("l"),
        "m" => Some("m"),
        "n" => Some("n"),
        "o" => Some("o"),
        "p" => Some("p"),
        "q" => Some("q"),
        "r" => Some("r"),
        "s" => Some("s"),
        "t" => Some("t"),
        "u" => Some("u"),
        "v" => Some("v"),
        "w" => Some("w"),
        "x" => Some("x"),
        "y" => Some("y"),
        "z" => Some("z"),
        "0" => Some("0"),
        "1" => Some("1"),
        "2" => Some("2"),
        "3" => Some("3"),
        "4" => Some("4"),
        "5" => Some("5"),
        "6" => Some("6"),
        "7" => Some("7"),
        "8" => Some("8"),
        "9" => Some("9"),
        _ => None,
    }
}

/// Executes a validated key chord via `wtype -M <mod> ... -k <key> -m <mod_rev> ...`.
pub async fn press_chord(keys: &str) -> Result<()> {
    let chord = parse_chord(keys)?;
    let mut cmd = Command::new("wtype");
    cmd.args(chord.to_wtype_args());
    run_command_checked(cmd, "wtype").await
}

/// Resolves an allowlisted `ActionStep::Open { target }` into a direct argv-only command.
pub fn resolve_open_command(target: &str) -> Result<OpenCommand> {
    resolve_open_command_with_finder(target, |bin| find_in_path(bin).is_some())
}

/// Pure testable variant of `resolve_open_command` using a caller-supplied binary lookup.
pub fn resolve_open_command_with_finder<F>(target: &str, has_bin: F) -> Result<OpenCommand>
where
    F: Fn(&str) -> bool,
{
    if !is_allowlisted_open_target(target) {
        return Err(HyprError::DisallowedOpenTarget(target.to_string()));
    }
    let norm = target.trim().to_ascii_lowercase();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));

    let pick_first = |candidates: &[&str]| -> Option<OpenCommand> {
        candidates.iter().find(|&&b| has_bin(b)).map(|&b| OpenCommand {
            program: b.to_string(),
            args: Vec::new(),
        })
    };

    let xdg_open = |arg: String| OpenCommand {
        program: "xdg-open".to_string(),
        args: vec![arg],
    };

    let cmd = match norm.as_str() {
        "browser" => pick_first(&["omarchy-launch-browser"])
            .unwrap_or_else(|| xdg_open("https://".to_string())),
        "chrome" => pick_first(&[
            "google-chrome-stable",
            "google-chrome",
            "chromium",
            "omarchy-launch-browser",
        ])
        .unwrap_or_else(|| xdg_open("https://".to_string())),
        "chromium" => pick_first(&["chromium", "chromium-browser", "omarchy-launch-browser"])
            .unwrap_or_else(|| xdg_open("https://".to_string())),
        "terminal" => pick_first(&[
            "omarchy-launch-terminal",
            "ghostty",
            "alacritty",
            "kitty",
            "foot",
            "wezterm",
        ])
        .ok_or_else(|| HyprError::CommandFailed {
            program: "terminal".to_string(),
            message: "no supported terminal emulator found in PATH".to_string(),
        })?,
        "files" => pick_first(&["omarchy-launch-files"])
            .unwrap_or_else(|| xdg_open(home.to_string_lossy().into_owned())),
        "notes" => pick_first(&["omawrite", "obsidian", "omarchy-launch-editor"]).unwrap_or_else(
            || {
                let docs = dirs::document_dir().unwrap_or_else(|| home.join("Documents"));
                xdg_open(docs.to_string_lossy().into_owned())
            },
        ),
        "calculator" => pick_first(&["omacalc", "gnome-calculator", "qalculate-gtk", "kcalc"])
            .ok_or_else(|| HyprError::CommandFailed {
                program: "calculator".to_string(),
                message: "no supported calculator found in PATH".to_string(),
            })?,
        "settings" => pick_first(&["omarchy-menu", "gnome-control-center"])
            .unwrap_or_else(|| xdg_open(home.to_string_lossy().into_owned())),
        "mail" => pick_first(&["thunderbird", "geary"])
            .unwrap_or_else(|| xdg_open("mailto:".to_string())),
        "calendar" => pick_first(&["gnome-calendar", "thunderbird"])
            .unwrap_or_else(|| xdg_open("https://calendar.google.com".to_string())),
        "music" => pick_first(&["omarchy-launch-spotify", "spotify", "rhythmbox"])
            .unwrap_or_else(|| {
                let music = dirs::audio_dir().unwrap_or_else(|| home.join("Music"));
                xdg_open(music.to_string_lossy().into_owned())
            }),
        "spotify" => pick_first(&["omarchy-launch-spotify", "spotify"])
            .unwrap_or_else(|| xdg_open("https://open.spotify.com/".to_string())),
        "slack" => pick_first(&["slack"])
            .unwrap_or_else(|| xdg_open("https://app.slack.com/".to_string())),
        "discord" => pick_first(&["discord", "vesktop"])
            .unwrap_or_else(|| xdg_open("https://discord.com/app".to_string())),
        "editor" => pick_first(&["omarchy-launch-editor", "code", "zed", "omawrite"])
            .ok_or_else(|| HyprError::CommandFailed {
                program: "editor".to_string(),
                message: "no supported editor found in PATH".to_string(),
            })?,
        "home" => xdg_open(home.to_string_lossy().into_owned()),
        "desktop" => {
            let dir = dirs::desktop_dir().unwrap_or_else(|| home.join("Desktop"));
            xdg_open(dir.to_string_lossy().into_owned())
        }
        "downloads" => {
            let dir = dirs::download_dir().unwrap_or_else(|| home.join("Downloads"));
            xdg_open(dir.to_string_lossy().into_owned())
        }
        "documents" => {
            let dir = dirs::document_dir().unwrap_or_else(|| home.join("Documents"));
            xdg_open(dir.to_string_lossy().into_owned())
        }
        "pictures" => {
            let dir = dirs::picture_dir().unwrap_or_else(|| home.join("Pictures"));
            xdg_open(dir.to_string_lossy().into_owned())
        }
        "videos" => {
            let dir = dirs::video_dir().unwrap_or_else(|| home.join("Videos"));
            xdg_open(dir.to_string_lossy().into_owned())
        }
        "projects" => {
            let dir = home.join("Projects");
            xdg_open(dir.to_string_lossy().into_owned())
        }
        _ => return Err(HyprError::DisallowedOpenTarget(target.to_string())),
    };

    Ok(cmd)
}

/// Spawns an allowlisted application or folder target detached (`Stdio::null()`).
pub async fn open_target(target: &str) -> Result<()> {
    let empty = std::collections::BTreeMap::new();
    open_target_with_apps(target, &empty).await
}

/// Spawns an allowlisted or user-configured `[apps]` target detached (`Stdio::null()`).
pub async fn open_target_with_apps(
    target: &str,
    extra_apps: &std::collections::BTreeMap<String, Vec<String>>,
) -> Result<()> {
    let norm = target.trim().to_ascii_lowercase();
    let open_cmd = if let Some((_, argv)) = extra_apps
        .iter()
        .find(|(k, v)| k.trim().to_ascii_lowercase() == norm && !v.is_empty())
    {
        OpenCommand {
            program: argv[0].clone(),
            args: argv[1..].to_vec(),
        }
    } else {
        resolve_open_command(target)?
    };
    let mut cmd = Command::new(&open_cmd.program);
    cmd.args(&open_cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().map_err(|e| HyprError::CommandFailed {
        program: open_cmd.program.clone(),
        message: e.to_string(),
    })?;

    // Reap exit status asynchronously so detached helpers do not accumulate zombies.
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}
