//! Diagnostics runner for `voicemagic doctor [--json]`.
//!
//! Checks configuration, Hyprland/Wayland actuation tools, PipeWire audio capture,
//! GTK4 + `gtk4-layer-shell` UI availability, daemon control socket reachability,
//! and configured `[vision]`, `[stt]`, and `[decider]` endpoints.

use crate::client;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use vm_hypr::{DesktopDriver, DriverHealth, HyprDriver, find_in_path};
use vm_protocol::{
    ClientMessage, Config, DeciderProviderKind, SttProviderKind, VisionProviderKind,
};
use vm_providers::{EndpointProbe, probe_config};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckStatus {
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSummary {
    pub mode: String,
    pub pointer_mode: String,
    pub stt: String,
    pub vision: String,
    pub decider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigCheck {
    pub ok: bool,
    pub path: String,
    pub exists: bool,
    pub summary: Option<ProviderSummary>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipeWireCheck {
    pub ok: bool,
    pub pw_record_ok: bool,
    pub socket_ok: bool,
    pub socket_path: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonCheck {
    pub ok: bool,
    pub socket_path: String,
    pub state: Option<String>,
    pub mode: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub healthy: bool,
    pub config: ConfigCheck,
    pub desktop: DriverHealth,
    pub pipewire: PipeWireCheck,
    pub ui: CheckStatus,
    pub daemon: DaemonCheck,
    pub endpoints: Vec<EndpointProbe>,
}

pub async fn run_doctor(
    explicit_config: Option<&Path>,
    explicit_socket: Option<&Path>,
) -> DoctorReport {
    // 1. Config load & active provider summary.
    let resolved_cfg_path = resolve_config_path(explicit_config);
    let cfg_exists = resolved_cfg_path.exists();
    let (cfg, config_check) = match load_config(explicit_config, &resolved_cfg_path) {
        Ok(cfg) => {
            let summary = build_provider_summary(&cfg);
            let detail = if cfg_exists {
                format!("loaded {}", resolved_cfg_path.display())
            } else {
                format!(
                    "using built-in defaults ({} not found)",
                    resolved_cfg_path.display()
                )
            };
            (
                Some(cfg),
                ConfigCheck {
                    ok: true,
                    path: resolved_cfg_path.display().to_string(),
                    exists: cfg_exists,
                    summary: Some(summary),
                    detail,
                },
            )
        }
        Err(err) => (
            None,
            ConfigCheck {
                ok: false,
                path: resolved_cfg_path.display().to_string(),
                exists: cfg_exists,
                summary: None,
                detail: err,
            },
        ),
    };

    let effective_cfg = cfg.clone().unwrap_or_default();
    let socket_path = explicit_socket
        .map(Path::to_path_buf)
        .unwrap_or_else(|| effective_cfg.resolved_socket_path());

    // 2-6. Run desktop, PipeWire, GTK4 UI, daemon socket, and endpoint probes concurrently.
    let hypr = HyprDriver::new().with_extra_apps(effective_cfg.apps.clone());
    let desktop_fut = hypr.doctor();
    let ui_fut = check_gtk4_layer_shell();
    let daemon_fut = check_daemon_socket(&socket_path);
    let endpoints_fut = probe_config(&effective_cfg);

    let pipewire = check_pipewire();
    let (desktop, ui, daemon, endpoints) =
        tokio::join!(desktop_fut, ui_fut, daemon_fut, endpoints_fut);

    let endpoints_ok = endpoints.iter().all(|p| p.reachable);
    let healthy = config_check.ok
        && desktop.is_healthy()
        && pipewire.ok
        && ui.ok
        && daemon.ok
        && endpoints_ok;

    DoctorReport {
        healthy,
        config: config_check,
        desktop,
        pipewire,
        ui,
        daemon,
        endpoints,
    }
}

pub fn print_report(report: &DoctorReport) {
    println!("VoiceMagic Doctor");
    println!("=================");
    println!(
        "{} Config: {}",
        tag(report.config.ok),
        report.config.detail
    );
    if let Some(ref s) = report.config.summary {
        println!("       mode={}  pointer_mode={}", s.mode, s.pointer_mode);
        println!("       vision={}  stt={}  decider={}", s.vision, s.stt, s.decider);
    }

    println!(
        "{} Desktop / Hyprland: ipc={} ydotoold={} grim={} wtype={} wl-copy={}",
        tag(report.desktop.is_healthy()),
        yes_no(report.desktop.hypr_socket_ok),
        yes_no(report.desktop.ydotool_socket_ok),
        yes_no(report.desktop.grim_ok),
        yes_no(report.desktop.wtype_ok),
        yes_no(report.desktop.wl_copy_ok),
    );
    if let Some(ref mon) = report.desktop.focused_monitor {
        println!(
            "       focused monitor: {} ({}x{} @ {:.2}x)",
            mon.name, mon.width, mon.height, mon.scale
        );
    }
    for note in &report.desktop.notes {
        println!("       note: {note}");
    }

    println!("{} PipeWire: {}", tag(report.pipewire.ok), report.pipewire.detail);
    println!("{} GTK4 UI: {}", tag(report.ui.ok), report.ui.detail);
    println!(
        "{} Daemon ({}): {}",
        tag(report.daemon.ok),
        report.daemon.socket_path,
        report.daemon.detail
    );

    println!("Endpoints:");
    for ep in &report.endpoints {
        let url_disp = if ep.url.is_empty() {
            "<unconfigured>"
        } else {
            &ep.url
        };
        println!("  {} {} ({url_disp}): {}", tag(ep.reachable), ep.name, ep.detail);
    }

    println!();
    if report.healthy {
        println!("Overall: READY");
    } else {
        println!("Overall: ISSUES DETECTED (see [FAIL] items above)");
    }
}

fn tag(ok: bool) -> &'static str {
    if ok { "[ OK ]" } else { "[FAIL]" }
}

fn yes_no(b: bool) -> &'static str {
    if b { "ok" } else { "missing" }
}

fn resolve_config_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    std::env::var("VOICEMAGIC_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(Config::default_config_path)
}

fn load_config(explicit: Option<&Path>, resolved: &Path) -> Result<Config, String> {
    match explicit {
        Some(path) => Config::load_from(path).map_err(|e| e.to_string()),
        None => Config::load_from(resolved).map_err(|e| e.to_string()),
    }
}

fn build_provider_summary(cfg: &Config) -> ProviderSummary {
    let stt = match cfg.stt.kind {
        SttProviderKind::None => "none (text-only)".to_string(),
        SttProviderKind::OpenaiCompat => {
            format!("openai-compat({} @ {})", cfg.stt.model, cfg.stt.base_url)
        }
    };
    let vision_kind = match cfg.vision.kind {
        VisionProviderKind::OpenaiCompat => "openai-compat",
        VisionProviderKind::Swooplet => "swooplet",
    };
    let vision = format!("{vision_kind}({} @ {})", cfg.vision.model, cfg.vision.base_url);
    let decider = match cfg.decider.kind {
        DeciderProviderKind::Local => "local".to_string(),
        kind => format!(
            "{kind:?}({} @ {})",
            cfg.decider.model.as_deref().unwrap_or("<unset>"),
            cfg.decider.base_url.as_deref().unwrap_or("<unset>")
        )
        .to_ascii_lowercase(),
    };
    ProviderSummary {
        mode: cfg.mode.to_string(),
        pointer_mode: format!("{:?}", cfg.pointer_mode).to_ascii_lowercase(),
        stt,
        vision,
        decider,
    }
}

fn check_pipewire() -> PipeWireCheck {
    let pw_record_ok = find_in_path("pw-record").is_some();
    let sock = resolved_pipewire_socket();
    let socket_ok = sock.as_ref().is_some_and(|p| {
        std::fs::metadata(p)
            .map(|m| m.file_type().is_socket())
            .unwrap_or(false)
            && StdUnixStream::connect(p).is_ok()
    });
    let ok = pw_record_ok && socket_ok;
    let detail = if ok {
        format!(
            "pw-record found and socket reachable ({})",
            sock.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
        )
    } else if !pw_record_ok {
        "pw-record not found in PATH".to_string()
    } else {
        format!(
            "pw-record found, but PipeWire socket unavailable ({})",
            sock.as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "$XDG_RUNTIME_DIR not set".to_string())
        )
    };

    PipeWireCheck {
        ok,
        pw_record_ok,
        socket_ok,
        socket_path: sock.map(|p| p.display().to_string()),
        detail,
    }
}

fn resolved_pipewire_socket() -> Option<PathBuf> {
    let remote = std::env::var("PIPEWIRE_REMOTE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "pipewire-0".to_string());

    if let Ok(pw_dir) = std::env::var("PIPEWIRE_RUNTIME_DIR")
        && !pw_dir.trim().is_empty()
    {
        return Some(PathBuf::from(pw_dir).join(&remote));
    }
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join(&remote));
    }
    None
}

async fn check_gtk4_layer_shell() -> CheckStatus {
    // 1. Prefer running `voicemagic-ui --self-test` if the launcher script is discoverable.
    if let Some(ui_bin) = discover_ui_launcher() {
        let mut cmd = Command::new(&ui_bin);
        cmd.arg("--self-test");
        match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                return CheckStatus {
                    ok: true,
                    detail: if stdout.is_empty() {
                        format!("{} --self-test passed", ui_bin.display())
                    } else {
                        stdout
                    },
                };
            }
            Ok(Ok(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let detail = if !stderr.is_empty() { stderr } else { stdout };
                return CheckStatus {
                    ok: false,
                    detail: format!("{} --self-test failed: {detail}", ui_bin.display()),
                };
            }
            Ok(Err(err)) => {
                return CheckStatus {
                    ok: false,
                    detail: format!("failed spawning {}: {err}", ui_bin.display()),
                };
            }
            Err(_) => {
                return CheckStatus {
                    ok: false,
                    detail: format!("{} --self-test timed out", ui_bin.display()),
                };
            }
        }
    }

    // 2. Fallback: quick Python PyGObject probe for Gtk 4.0 + Gtk4LayerShell 1.0.
    let probe_script = "import ctypes, gi; \
        ctypes.CDLL('libgtk4-layer-shell.so', mode=ctypes.RTLD_GLOBAL); \
        gi.require_version('Gtk', '4.0'); \
        gi.require_version('Gtk4LayerShell', '1.0'); \
        from gi.repository import Gtk, Gtk4LayerShell; \
        print(f'gtk4={Gtk.get_major_version()}.{Gtk.get_minor_version()}.{Gtk.get_micro_version()} layer-shell={Gtk4LayerShell.get_major_version()}.{Gtk4LayerShell.get_minor_version()}.{Gtk4LayerShell.get_micro_version()}')";

    let mut cmd = Command::new("python3");
    cmd.args(["-c", probe_script]);
    match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            CheckStatus {
                ok: true,
                detail: format!("python3 GI probe ok ({stdout})"),
            }
        }
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            CheckStatus {
                ok: false,
                detail: format!("GTK4 / gtk4-layer-shell unavailable: {stderr}"),
            }
        }
        Ok(Err(err)) => CheckStatus {
            ok: false,
            detail: format!("python3 not available to check GTK4 bindings: {err}"),
        },
        Err(_) => CheckStatus {
            ok: false,
            detail: "GTK4 GI probe timed out".to_string(),
        },
    }
}

fn discover_ui_launcher() -> Option<PathBuf> {
    if let Some(in_path) = find_in_path("voicemagic-ui") {
        return Some(in_path);
    }
    if let Ok(cwd) = std::env::current_dir() {
        let local = cwd.join("ui").join("voicemagic-ui");
        if local.is_file() {
            return Some(local);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        // Walk up from target/{debug,release}/voicemagic to find repo-local ui/voicemagic-ui.
        let mut cur = exe.parent();
        for _ in 0..4 {
            let Some(dir) = cur else { break };
            let candidate = dir.join("ui").join("voicemagic-ui");
            if candidate.is_file() {
                return Some(candidate);
            }
            cur = dir.parent();
        }
    }
    None
}

async fn check_daemon_socket(socket_path: &Path) -> DaemonCheck {
    match client::send_command(socket_path, &ClientMessage::GetStatus, Duration::from_millis(1_500))
        .await
    {
        Ok(resp) if resp.ok => {
            let state = resp.data.get("state").and_then(|v| v.as_str()).map(ToString::to_string);
            let mode = resp.data.get("mode").and_then(|v| v.as_str()).map(ToString::to_string);
            let detail = format!(
                "reachable (state={}, mode={})",
                state.as_deref().unwrap_or("unknown"),
                mode.as_deref().unwrap_or("unknown")
            );
            DaemonCheck {
                ok: true,
                socket_path: socket_path.display().to_string(),
                state,
                mode,
                detail,
            }
        }
        Ok(resp) => DaemonCheck {
            ok: false,
            socket_path: socket_path.display().to_string(),
            state: None,
            mode: None,
            detail: resp
                .error
                .unwrap_or_else(|| "daemon returned error status".to_string()),
        },
        Err(err) => DaemonCheck {
            ok: false,
            socket_path: socket_path.display().to_string(),
            state: None,
            mode: None,
            detail: err.to_string(),
        },
    }
}
