use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;
use vm_daemon::{DaemonServer, Orchestrator, OrchestratorDeps};
use vm_hypr::HyprDriver;
use vm_protocol::{Config, ExecutionMode};
use vm_providers::{build_decider, build_stt, build_vision_planner};

#[derive(Debug, Parser)]
#[command(
    name = "voicemagicd",
    version,
    about = "VoiceMagic Wayland/Hyprland voice-and-vision desktop copilot daemon"
)]
struct DaemonArgs {
    /// Path to config.toml (overrides $VOICEMAGIC_CONFIG and ~/.config/voicemagic/config.toml).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Path to UNIX domain control socket (overrides config and $VOICEMAGIC_SOCKET).
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Override initial execution mode (drive | guide | dry-run).
    #[arg(long)]
    mode: Option<ExecutionMode>,

    /// Log verbosity filter (e.g. trace, debug, info, warn, error).
    #[arg(long, default_value = "info")]
    log_level: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = DaemonArgs::parse();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(args.log_level.as_str()));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .init();

    let mut cfg = match args.config {
        Some(ref path) => Config::load_from(path)
            .with_context(|| format!("failed loading config from {}", path.display()))?,
        None => Config::load().context("failed loading VoiceMagic configuration")?,
    };

    if let Some(socket) = args.socket {
        cfg.socket_path = Some(socket);
    }
    if let Some(mode) = args.mode {
        cfg.mode = mode;
    }

    let socket_path = cfg.resolved_socket_path();
    let stt = build_stt(&cfg.stt).context("failed initializing STT provider")?;
    let planner =
        build_vision_planner(&cfg.vision).context("failed initializing Vision planner provider")?;
    let decider = build_decider(&cfg.decider).context("failed initializing Decider provider")?;
    let driver = Arc::new(HyprDriver::new().with_extra_apps(cfg.apps.clone()));

    tracing::info!(
        mode = %cfg.mode,
        pointer_mode = ?cfg.pointer_mode,
        stt = %stt.label(),
        vision = %planner.label(),
        decider = %decider.label(),
        socket = %socket_path.display(),
        runs_dir = %cfg.resolved_runs_dir().display(),
        "starting voicemagicd"
    );

    let start_autopilot = cfg.voice.autopilot;
    let deps = OrchestratorDeps::new(cfg, driver, stt, planner, decider);
    let orchestrator = Orchestrator::new(deps);
    if start_autopilot && let Err(err) = orchestrator.set_autopilot(true) {
        tracing::warn!(error = %err, "could not start Autopilot on boot");
    }
    let server = DaemonServer::bind(socket_path, orchestrator)?;

    server.serve_until(shutdown_signal()).await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
