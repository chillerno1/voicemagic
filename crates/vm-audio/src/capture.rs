use crate::error::{AudioError, Result};
use crate::wav::{BLOCK_BYTES, CHANNELS, SAMPLE_RATE};
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

const CHANNEL_CAPACITY_BLOCKS: usize = 256;

/// Live PipeWire microphone capture backed by `pw-record`, delivering exact
/// `640`-byte (`20 ms`) 16 kHz mono PCM16 blocks over an async channel.
pub struct PipeWireRecorder {
    rx: mpsc::Receiver<Vec<u8>>,
    stop_tx: Option<oneshot::Sender<()>>,
    reader_task: JoinHandle<()>,
}

impl PipeWireRecorder {
    /// Starts capturing from the default PipeWire audio input source.
    pub fn start() -> Result<Self> {
        Self::start_with_target(None)
    }

    /// Starts capturing from an optional PipeWire target node name or serial.
    pub fn start_with_target(target: Option<&str>) -> Result<Self> {
        let rate_str = SAMPLE_RATE.to_string();
        let channels_str = CHANNELS.to_string();

        let mut cmd = Command::new("pw-record");
        // `--raw` is required so pw-record emits raw little-endian s16 PCM
        // instead of an AU (`.snd`) big-endian container header on stdout.
        cmd.args([
            "--raw",
            "--format",
            "s16",
            "--rate",
            &rate_str,
            "--channels",
            &channels_str,
            "--latency",
            "20ms",
        ]);
        if let Some(t) = target.map(str::trim).filter(|t| !t.is_empty()) {
            cmd.args(["--target", t]);
        }
        cmd.arg("-")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| AudioError::SpawnFailed {
            program: "pw-record".to_string(),
            message: e.to_string(),
        })?;

        let mut stdout = child.stdout.take().ok_or_else(|| AudioError::SpawnFailed {
            program: "pw-record".to_string(),
            message: "failed capturing pw-record stdout pipe".to_string(),
        })?;

        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY_BLOCKS);
        let (stop_tx, mut stop_rx) = oneshot::channel();

        let reader_task = tokio::spawn(async move {
            loop {
                let mut block = vec![0u8; BLOCK_BYTES];
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => {
                        break;
                    }
                    read_res = stdout.read_exact(&mut block) => {
                        match read_res {
                            Ok(_) => {
                                if tx.send(block).await.is_err() {
                                    break;
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                                break;
                            }
                            Err(e) => {
                                tracing::warn!("pw-record stdout read error: {e}");
                                break;
                            }
                        }
                    }
                }
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
        });

        Ok(Self {
            rx,
            stop_tx: Some(stop_tx),
            reader_task,
        })
    }

    /// Receives the next exact `640`-byte (`20 ms`) PCM16 block, or `None` when stopped.
    pub async fn next_block(&mut self) -> Option<Vec<u8>> {
        self.rx.recv().await
    }

    /// Returns a mutable handle to the block receiver for use in `tokio::select!`.
    pub fn receiver_mut(&mut self) -> &mut mpsc::Receiver<Vec<u8>> {
        &mut self.rx
    }

    /// Gracefully stops and reaps the underlying `pw-record` process.
    pub async fn stop(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let _ = (&mut self.reader_task).await;
    }
}

impl Drop for PipeWireRecorder {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        self.reader_task.abort();
    }
}

/// Checks whether `pw-record` is installed in `$PATH` and a live PipeWire daemon
/// socket is reachable.
pub fn check_pipewire_available() -> bool {
    if find_in_path("pw-record").is_none() {
        return false;
    }
    let Some(sock) = resolved_pipewire_socket() else {
        return false;
    };
    let is_sock = std::fs::metadata(&sock)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false);
    is_sock && StdUnixStream::connect(&sock).is_ok()
}

pub fn resolved_pipewire_socket() -> Option<PathBuf> {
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

fn find_in_path(bin: &str) -> Option<PathBuf> {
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
