mod client;
mod doctor;
mod mcp;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use tracing_subscriber::EnvFilter;
use vm_protocol::{ClientMessage, Config, ExecutionMode};

#[derive(Debug, Parser)]
#[command(
    name = "voicemagic",
    version,
    about = "VoiceMagic CLI, diagnostics, and MCP bridge for Hyprland/Wayland"
)]
struct Cli {
    /// Optional path to config.toml (overrides $VOICEMAGIC_CONFIG).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Optional path to voicemagicd UNIX control socket (overrides config and $VOICEMAGIC_SOCKET).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Toggle the floating VoiceMagic command bar.
    Toggle,

    /// Begin Push-to-Talk microphone capture (for Hyprland `bind`).
    PttStart,

    /// End Push-to-Talk capture, transcribe, and execute (for Hyprland `bindr`).
    PttStop,

    /// Submit a text prompt directly to voicemagicd.
    Ask {
        /// Point/highlight only (structurally forbids mutating desktop actions).
        #[arg(long)]
        point: bool,

        /// Print raw JSON response from the daemon.
        #[arg(long)]
        json: bool,

        /// Prompt words to send.
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
    },

    /// Cancel any active turn, clear overlays, or trigger Escape kill-switch tap.
    Stop {
        /// Record an Escape tap into the daemon's double-Escape KillSwitch.
        #[arg(long)]
        escape: bool,
    },

    /// Query voicemagicd state, mode, epoch, and bar visibility.
    Status {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Switch daemon execution mode (`drive`, `guide`, or `dry-run`).
    Mode {
        /// Target execution mode.
        mode: ExecutionMode,
    },

    /// Control continuous hands-free Autopilot voice listening (`on`, `off`, or `toggle`).
    Autopilot {
        /// Target state (`on`, `off`, or `toggle`).
        #[arg(default_value = "toggle")]
        state: String,
    },

    /// Capture current focused monitor metadata and active window via voicemagicd.
    Observe {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Check config, Hyprland tools, PipeWire, GTK4 UI, daemon socket, and configured endpoints.
    Doctor {
        /// Output machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },

    /// Run built-in MCP JSON-RPC 2.0 server over stdio.
    Mcp,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Log strictly to stderr so stdout remains clean for `--json` and `mcp` JSON-RPC.
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(env_filter)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Doctor { json } => {
            let report = doctor::run_doctor(cli.config.as_deref(), cli.socket.as_deref()).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                doctor::print_report(&report);
            }
            Ok(())
        }
        Commands::Mcp => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            mcp::serve_stdio(&socket_path, cli.config.as_deref()).await
        }
        Commands::Toggle => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let resp = client::send_command(
                &socket_path,
                &ClientMessage::ToggleBar,
                client::QUICK_COMMAND_TIMEOUT,
            )
            .await?;
            ensure_ok(&resp)?;
            let visible = resp
                .data
                .get("bar_visible")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!("bar_visible={visible}");
            Ok(())
        }
        Commands::PttStart => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let resp = client::send_command(
                &socket_path,
                &ClientMessage::PttStart,
                client::QUICK_COMMAND_TIMEOUT,
            )
            .await?;
            ensure_ok(&resp)?;
            Ok(())
        }
        Commands::PttStop => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let resp = client::send_command(
                &socket_path,
                &ClientMessage::PttStop,
                client::QUICK_COMMAND_TIMEOUT,
            )
            .await?;
            ensure_ok(&resp)?;
            Ok(())
        }
        Commands::Ask {
            point,
            json,
            prompt,
        } => {
            let text = prompt.join(" ").trim().to_string();
            if text.is_empty() {
                bail!("prompt cannot be empty");
            }
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let msg = ClientMessage::SubmitPrompt {
                text,
                pointing_only: if point { Some(true) } else { None },
            };
            let resp =
                client::send_command(&socket_path, &msg, client::DEFAULT_COMMAND_TIMEOUT).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": resp.ok,
                        "data": resp.data,
                        "error": resp.error,
                    }))?
                );
                ensure_ok(&resp)?;
                return Ok(());
            }
            ensure_ok(&resp)?;
            let answer = resp
                .data
                .get("answer")
                .and_then(|v| v.as_str())
                .unwrap_or("Done");
            let via = resp
                .data
                .get("via")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let steps = resp
                .data
                .get("steps_executed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            println!("{answer} (via={via}, steps={steps})");
            Ok(())
        }
        Commands::Stop { escape } => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let reason = if escape {
                Some("escape".to_string())
            } else {
                Some("cli_stop".to_string())
            };
            let resp = client::send_command(
                &socket_path,
                &ClientMessage::Stop { reason },
                client::QUICK_COMMAND_TIMEOUT,
            )
            .await?;
            ensure_ok(&resp)?;
            let epoch = resp
                .data
                .get("epoch")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let ks = resp
                .data
                .get("kill_switch")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!("stopped (epoch={epoch}, kill_switch={ks})");
            Ok(())
        }
        Commands::Status { json } => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let resp = client::send_command(
                &socket_path,
                &ClientMessage::GetStatus,
                client::QUICK_COMMAND_TIMEOUT,
            )
            .await?;
            ensure_ok(&resp)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp.data)?);
            } else {
                let state = resp
                    .data
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let mode = resp
                    .data
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let epoch = resp
                    .data
                    .get("epoch")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let visible = resp
                    .data
                    .get("bar_visible")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let ks = resp
                    .data
                    .get("kill_switch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let autopilot = resp
                    .data
                    .get("autopilot")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                println!("state={state} mode={mode} autopilot={autopilot} epoch={epoch} bar_visible={visible} kill_switch={ks}");
                if let Some(detail) = resp.data.get("detail").and_then(|v| v.as_str())
                    && !detail.is_empty()
                {
                    println!("detail: {detail}");
                }
            }
            Ok(())
        }
        Commands::Mode { mode } => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let resp = client::send_command(
                &socket_path,
                &ClientMessage::SetMode { mode },
                client::QUICK_COMMAND_TIMEOUT,
            )
            .await?;
            ensure_ok(&resp)?;
            println!("mode={mode}");
            Ok(())
        }
        Commands::Autopilot { state } => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let enabled = match state.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "1" | "enable" => true,
                "off" | "false" | "0" | "disable" => false,
                "toggle" => {
                    let cur = client::send_command(
                        &socket_path,
                        &ClientMessage::GetStatus,
                        client::QUICK_COMMAND_TIMEOUT,
                    )
                    .await?;
                    ensure_ok(&cur)?;
                    !cur.data
                        .get("autopilot")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                }
                other => bail!("invalid autopilot state '{other}': expected on, off, or toggle"),
            };
            let resp = client::send_command(
                &socket_path,
                &ClientMessage::SetAutopilot { enabled },
                client::QUICK_COMMAND_TIMEOUT,
            )
            .await?;
            ensure_ok(&resp)?;
            let active = resp
                .data
                .get("autopilot")
                .and_then(|v| v.as_bool())
                .unwrap_or(enabled);
            println!("autopilot={active}");
            Ok(())
        }
        Commands::Observe { json } => {
            let socket_path = resolve_socket_path(cli.config.as_deref(), cli.socket.as_deref());
            let resp = client::send_command(
                &socket_path,
                &ClientMessage::Observe,
                client::QUICK_COMMAND_TIMEOUT,
            )
            .await?;
            ensure_ok(&resp)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp.data)?);
            } else {
                let w = resp.data.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
                let h = resp.data.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                let hash = resp
                    .data
                    .get("hash")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let short_hash = &hash[..hash.len().min(12)];
                let mon_name = resp
                    .data
                    .get("monitor")
                    .and_then(|m| m.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                println!("frame: {w}x{h} monitor={mon_name} hash={short_hash}");
                if let Some(win) = resp.data.get("active_window").filter(|v| !v.is_null()) {
                    let class = win.get("class").and_then(|v| v.as_str()).unwrap_or("");
                    let title = win.get("title").and_then(|v| v.as_str()).unwrap_or("");
                    let ws = win.get("workspace").and_then(|v| v.as_str()).unwrap_or("");
                    println!("active_window: [{ws}] {class} — {title}");
                } else {
                    println!("active_window: none");
                }
            }
            Ok(())
        }
    }
}

fn resolve_socket_path(explicit_config: Option<&Path>, explicit_socket: Option<&Path>) -> PathBuf {
    if let Some(s) = explicit_socket {
        return s.to_path_buf();
    }
    let cfg = match explicit_config {
        Some(path) => Config::load_from(path).ok(),
        None => Config::load().ok(),
    }
    .unwrap_or_default();
    cfg.resolved_socket_path()
}

fn ensure_ok(resp: &client::DaemonResponse) -> Result<()> {
    if resp.ok {
        Ok(())
    } else {
        let msg = resp
            .error
            .clone()
            .unwrap_or_else(|| "daemon command failed".to_string());
        Err(anyhow::anyhow!(msg)).context("voicemagicd rejected command")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clap_parses_all_subcommands_cleanly() {
        let c1 = Cli::try_parse_from(["voicemagic", "toggle"]).unwrap();
        assert!(matches!(c1.command, Commands::Toggle));

        let c2 = Cli::try_parse_from(["voicemagic", "ptt-start"]).unwrap();
        assert!(matches!(c2.command, Commands::PttStart));

        let c3 = Cli::try_parse_from(["voicemagic", "ptt-stop"]).unwrap();
        assert!(matches!(c3.command, Commands::PttStop));

        let c4 = Cli::try_parse_from(["voicemagic", "ask", "--point", "save", "button"]).unwrap();
        match c4.command {
            Commands::Ask { point, prompt, .. } => {
                assert!(point);
                assert_eq!(prompt, vec!["save", "button"]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let c5 = Cli::try_parse_from(["voicemagic", "stop", "--escape"]).unwrap();
        assert!(matches!(c5.command, Commands::Stop { escape: true }));

        let c6 = Cli::try_parse_from(["voicemagic", "status", "--json"]).unwrap();
        assert!(matches!(c6.command, Commands::Status { json: true }));

        let c7 = Cli::try_parse_from(["voicemagic", "mode", "dry-run"]).unwrap();
        assert!(matches!(
            c7.command,
            Commands::Mode {
                mode: ExecutionMode::DryRun
            }
        ));

        let c8 = Cli::try_parse_from(["voicemagic", "observe", "--json"]).unwrap();
        assert!(matches!(c8.command, Commands::Observe { json: true }));

        let c9 = Cli::try_parse_from(["voicemagic", "doctor", "--json"]).unwrap();
        assert!(matches!(c9.command, Commands::Doctor { json: true }));

        let c10 = Cli::try_parse_from(["voicemagic", "mcp"]).unwrap();
        assert!(matches!(c10.command, Commands::Mcp));
    }
}
