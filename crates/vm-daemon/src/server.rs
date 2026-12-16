//! Owner-only UNIX domain socket NDJSON server (`$XDG_RUNTIME_DIR/voicemagic/control.sock`).
//!
//! Enforces `0700` parent directory permissions and `0600` socket permissions, safely
//! cleans stale socket files before bind, and multiplexes long-lived UI broadcast
//! subscribers alongside one-shot CLI / MCP command connections.

use crate::orchestrator::{EventSubscription, Orchestrator};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::fs;
use std::future::Future;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use vm_protocol::{ClientMessage, DaemonEvent};

const MAX_NDJSON_LINE_BYTES: usize = 4 * 1024 * 1024;
const OUTBOUND_CHANNEL_CAPACITY: usize = 128;

/// Bound owner-only Unix domain socket server backed by an [`Orchestrator`].
pub struct DaemonServer {
    socket_path: PathBuf,
    listener: UnixListener,
    orchestrator: Arc<Orchestrator>,
}

struct SocketCleanupGuard {
    path: PathBuf,
}

impl Drop for SocketCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl DaemonServer {
    /// Creates parent directory (`0700`), removes any stale socket safely, binds,
    /// and sets socket permissions to `0600`.
    pub fn bind(socket_path: PathBuf, orchestrator: Arc<Orchestrator>) -> Result<Self> {
        prepare_socket_path(&socket_path)?;

        let listener = UnixListener::bind(&socket_path).with_context(|| {
            format!("failed binding control socket at {}", socket_path.display())
        })?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).with_context(|| {
            format!(
                "failed setting 0600 permissions on control socket {}",
                socket_path.display()
            )
        })?;

        Ok(Self {
            socket_path,
            listener,
            orchestrator,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn orchestrator(&self) -> &Arc<Orchestrator> {
        &self.orchestrator
    }

    /// Runs the accept loop until `shutdown` resolves, then removes the socket file.
    pub async fn serve_until<F>(self, shutdown: F) -> Result<()>
    where
        F: Future<Output = ()>,
    {
        let _cleanup = SocketCleanupGuard {
            path: self.socket_path.clone(),
        };
        tracing::info!(socket = %self.socket_path.display(), "voicemagicd listening");

        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    tracing::info!("voicemagicd shutting down");
                    break;
                }
                accept_res = self.listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            let orch = Arc::clone(&self.orchestrator);
                            tokio::spawn(async move {
                                handle_connection(stream, orch).await;
                            });
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "control socket accept error");
                        }
                    }
                }
            }
        }

        // Cancel any in-flight turn/PTT cleanly on daemon shutdown.
        let _ = self.orchestrator.stop(Some("shutdown".to_string()));
        Ok(())
    }
}

/// Ensures owner-owned parent directories have mode `0700` (accepting shared sticky
/// dirs like `/tmp` without attempting to chmod them) and safely removes any stale socket file.
pub fn prepare_socket_path(socket_path: &Path) -> Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed creating socket parent directory {}",
                parent.display()
            )
        })?;
        let meta = fs::metadata(parent).with_context(|| {
            format!("failed reading metadata for {}", parent.display())
        })?;
        let current_uid = unsafe { libc::geteuid() };
        if meta.uid() == current_uid {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).with_context(|| {
                format!(
                    "failed setting 0700 permissions on socket parent directory {}",
                    parent.display()
                )
            })?;
        } else if (meta.mode() & 0o1000) == 0 {
            bail!(
                "socket parent directory {} is not owned by current user and lacks sticky bit",
                parent.display()
            );
        }
    }

    if let Ok(meta) = fs::symlink_metadata(socket_path) {
        if meta.file_type().is_socket() {
            if StdUnixStream::connect(socket_path).is_ok() {
                bail!(
                    "another voicemagicd instance is already listening on {}",
                    socket_path.display()
                );
            }
            fs::remove_file(socket_path).with_context(|| {
                format!(
                    "failed removing stale control socket {}",
                    socket_path.display()
                )
            })?;
        } else {
            bail!(
                "control socket path {} already exists and is not a UNIX socket",
                socket_path.display()
            );
        }
    }

    Ok(())
}

async fn handle_connection(stream: UnixStream, orch: Arc<Orchestrator>) {
    let (read_half, mut write_half) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::channel::<DaemonEvent>(OUTBOUND_CHANNEL_CAPACITY);

    let writer_task = tokio::spawn(async move {
        while let Some(event) = out_rx.recv().await {
            let Ok(mut line) = serde_json::to_string(&event) else {
                continue;
            };
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if write_half.flush().await.is_err() {
                break;
            }
        }
    });

    let mut reader = BufReader::new(read_half);
    let mut is_subscribed = false;
    let mut forwarder_task: Option<JoinHandle<()>> = None;

    loop {
        let mut raw_buf = Vec::new();
        match read_bounded_line(&mut reader, &mut raw_buf, MAX_NDJSON_LINE_BYTES).await {
            Ok(LineRead::Eof) => break,
            Ok(LineRead::TooLong) => {
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: false,
                        data: serde_json::Value::Null,
                        error: Some(format!(
                            "NDJSON frame exceeds maximum length of {MAX_NDJSON_LINE_BYTES} bytes"
                        )),
                    })
                    .await;
                break;
            }
            Ok(LineRead::Line) => {}
            Err(err) => {
                tracing::debug!(error = %err, "client socket read ended");
                break;
            }
        }

        let trimmed = match std::str::from_utf8(&raw_buf) {
            Ok(s) => s.trim(),
            Err(_) => {
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: false,
                        data: serde_json::Value::Null,
                        error: Some("invalid UTF-8 in client message".to_string()),
                    })
                    .await;
                continue;
            }
        };
        if trimmed.is_empty() {
            continue;
        }

        let msg: ClientMessage = match serde_json::from_str(trimmed) {
            Ok(m) => m,
            Err(err) => {
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: false,
                        data: serde_json::Value::Null,
                        error: Some(format!("malformed ClientMessage: {err}")),
                    })
                    .await;
                continue;
            }
        };

        match msg {
            ClientMessage::Subscribe { client } => {
                if !is_subscribed {
                    is_subscribed = true;
                    let sub: EventSubscription = orch.subscribe(&client);
                    let fwd_tx = out_tx.clone();
                    forwarder_task = Some(tokio::spawn(async move {
                        forward_broadcast_events(sub, fwd_tx).await;
                    }));
                }
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: true,
                        data: json!({
                            "subscribed": true,
                            "client": client,
                        }),
                        error: None,
                    })
                    .await;
                // Push initial status immediately so the UI syncs state on connect.
                let _ = out_tx.send(orch.status_event()).await;
            }
            ClientMessage::ToggleBar => {
                let visible = orch.toggle_bar();
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: true,
                        data: json!({ "bar_visible": visible }),
                        error: None,
                    })
                    .await;
            }
            ClientMessage::GetStatus => {
                let snap = orch.status_snapshot();
                let data = serde_json::to_value(&snap).unwrap_or(serde_json::Value::Null);
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: true,
                        data,
                        error: None,
                    })
                    .await;
                if is_subscribed {
                    let _ = out_tx.send(orch.status_event()).await;
                }
            }
            ClientMessage::SetMode { mode } => {
                let new_mode = orch.set_mode(mode);
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: true,
                        data: json!({ "mode": new_mode }),
                        error: None,
                    })
                    .await;
            }
            ClientMessage::SetAutopilot { enabled } => match orch.set_autopilot(enabled) {
                Ok(active) => {
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: true,
                            data: json!({ "autopilot": active }),
                            error: None,
                        })
                        .await;
                }
                Err(err) => {
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: false,
                            data: serde_json::Value::Null,
                            error: Some(err),
                        })
                        .await;
                }
            },
            ClientMessage::Stop { reason } => {
                let (epoch, kill_switch) = orch.stop(reason);
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: true,
                        data: json!({
                            "epoch": epoch,
                            "kill_switch": kill_switch,
                        }),
                        error: None,
                    })
                    .await;
            }
            ClientMessage::ConfirmReply { id, approved } => {
                let resolved = orch.resolve_confirmation(&id, approved);
                let _ = out_tx
                    .send(DaemonEvent::Response {
                        ok: resolved,
                        data: json!({
                            "id": id,
                            "approved": approved,
                            "resolved": resolved,
                        }),
                        error: if resolved {
                            None
                        } else {
                            Some(format!("no pending confirmation with id '{id}'"))
                        },
                    })
                    .await;
            }
            ClientMessage::PttStart => match orch.ptt_start().await {
                Ok(epoch) => {
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: true,
                            data: json!({
                                "listening": true,
                                "epoch": epoch,
                            }),
                            error: None,
                        })
                        .await;
                }
                Err(err) => {
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: false,
                            data: serde_json::Value::Null,
                            error: Some(err),
                        })
                        .await;
                }
            },
            ClientMessage::PttStop => match orch.ptt_stop().await {
                Ok((epoch, duration_ms)) => {
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: true,
                            data: json!({
                                "epoch": epoch,
                                "duration_ms": duration_ms,
                            }),
                            error: None,
                        })
                        .await;
                }
                Err(err) => {
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: false,
                            data: serde_json::Value::Null,
                            error: Some(err),
                        })
                        .await;
                }
            },
            ClientMessage::Observe => match orch.observe().await {
                Ok(obs) => {
                    let data = serde_json::to_value(&obs).unwrap_or(serde_json::Value::Null);
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: true,
                            data,
                            error: None,
                        })
                        .await;
                }
                Err(err) => {
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: false,
                            data: serde_json::Value::Null,
                            error: Some(err),
                        })
                        .await;
                }
            },
            ClientMessage::SubmitPrompt {
                text,
                pointing_only,
            } => {
                if is_subscribed {
                    // Never block a UI subscriber reader so ConfirmReply / Stop remain readable.
                    let epoch = orch.spawn_prompt(text, pointing_only);
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: true,
                            data: json!({
                                "accepted": true,
                                "epoch": epoch,
                            }),
                            error: None,
                        })
                        .await;
                } else {
                    let outcome = orch.run_prompt(text, pointing_only).await;
                    let data = serde_json::to_value(&outcome).unwrap_or(serde_json::Value::Null);
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: outcome.ok,
                            data,
                            error: outcome.error,
                        })
                        .await;
                }
            }
            ClientMessage::Act {
                steps,
                pointing_only,
            } => {
                if is_subscribed {
                    let epoch = orch.spawn_act(steps, pointing_only);
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: true,
                            data: json!({
                                "accepted": true,
                                "epoch": epoch,
                            }),
                            error: None,
                        })
                        .await;
                } else {
                    let outcome = orch.run_act(steps, pointing_only).await;
                    let data = serde_json::to_value(&outcome).unwrap_or(serde_json::Value::Null);
                    let _ = out_tx
                        .send(DaemonEvent::Response {
                            ok: outcome.ok,
                            data,
                            error: outcome.error,
                        })
                        .await;
                }
            }
        }
    }

    if let Some(fwd) = forwarder_task {
        fwd.abort();
        let _ = fwd.await;
    }
    drop(out_tx);
    let _ = writer_task.await;
}

async fn forward_broadcast_events(
    mut sub: EventSubscription,
    out_tx: mpsc::Sender<DaemonEvent>,
) {
    loop {
        match sub.recv().await {
            Ok(ev) => {
                if out_tx.send(ev).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::debug!(skipped, "subscriber lagged behind broadcast channel");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

enum LineRead {
    Line,
    Eof,
    TooLong,
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<LineRead> {
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if buf.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line
            });
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if buf.len() + take > limit {
                reader.consume(take);
                buf.clear();
                return Ok(LineRead::TooLong);
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(LineRead::Line);
        }
        let len = available.len();
        if buf.len() + len > limit {
            reader.consume(len);
            buf.clear();
            return Ok(LineRead::TooLong);
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}
