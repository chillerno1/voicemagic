//! Lightweight NDJSON UNIX domain socket client for talking to `voicemagicd`.

use serde_json::Value;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use vm_protocol::{ClientMessage, DaemonEvent};

pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
pub const QUICK_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub struct DaemonResponse {
    pub ok: bool,
    pub data: Value,
    pub error: Option<String>,
}

#[derive(Debug)]
pub enum ClientError {
    Offline { path: PathBuf, detail: String },
    Timeout { path: PathBuf, timeout: Duration },
    Protocol(String),
    Io(std::io::Error),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline { path, detail } => write!(
                f,
                "voicemagicd is not reachable at {}: {detail}",
                path.display()
            ),
            Self::Timeout { path, timeout } => write!(
                f,
                "timed out after {} ms waiting for voicemagicd at {}",
                timeout.as_millis(),
                path.display()
            ),
            Self::Protocol(msg) => write!(f, "daemon protocol error: {msg}"),
            Self::Io(err) => write!(f, "socket I/O error: {err}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl ClientError {
    pub fn is_offline(&self) -> bool {
        matches!(self, Self::Offline { .. })
    }
}

/// Sends one [`ClientMessage`] over the control socket and awaits the matching
/// [`DaemonEvent::Response`].
pub async fn send_command(
    socket_path: &Path,
    message: &ClientMessage,
    timeout: Duration,
) -> Result<DaemonResponse, ClientError> {
    let connect_res = tokio::time::timeout(timeout, UnixStream::connect(socket_path)).await;
    let stream = match connect_res {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            return Err(match err.kind() {
                ErrorKind::NotFound | ErrorKind::ConnectionRefused => ClientError::Offline {
                    path: socket_path.to_path_buf(),
                    detail: err.to_string(),
                },
                _ => ClientError::Offline {
                    path: socket_path.to_path_buf(),
                    detail: err.to_string(),
                },
            });
        }
        Err(_) => {
            return Err(ClientError::Timeout {
                path: socket_path.to_path_buf(),
                timeout,
            });
        }
    };

    let mut payload =
        serde_json::to_string(message).map_err(|e| ClientError::Protocol(e.to_string()))?;
    payload.push('\n');

    let (read_half, mut write_half) = stream.into_split();
    let io_fut = async move {
        write_half
            .write_all(payload.as_bytes())
            .await
            .map_err(ClientError::Io)?;
        write_half.flush().await.map_err(ClientError::Io)?;

        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await.map_err(ClientError::Io)?;
            if n == 0 {
                return Err(ClientError::Protocol(
                    "daemon closed connection before replying".to_string(),
                ));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let ev: DaemonEvent = serde_json::from_str(trimmed)
                .map_err(|e| ClientError::Protocol(format!("invalid DaemonEvent JSON: {e}")))?;
            match ev {
                DaemonEvent::Response { ok, data, error } => {
                    return Ok(DaemonResponse { ok, data, error });
                }
                DaemonEvent::Error { message } => {
                    return Ok(DaemonResponse {
                        ok: false,
                        data: Value::Null,
                        error: Some(message),
                    });
                }
                _ => continue,
            }
        }
    };

    tokio::time::timeout(timeout, io_fut)
        .await
        .map_err(|_| ClientError::Timeout {
            path: socket_path.to_path_buf(),
            timeout,
        })?
}
