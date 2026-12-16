//! Local six-clock telemetry writer (`$XDG_STATE_HOME/voicemagic/runs/YYYY-MM-DD.jsonl`).
//!
//! Creates the runs directory with mode `0700`, writes JSONL entries with mode `0600`,
//! and redacts bearer tokens, API key prefixes, and configured runtime secrets.

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use vm_protocol::{Config, ExecutionMode, SixClocks};
use vm_safety::redact;

/// Single redacted JSONL telemetry record for a completed or aborted turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLogEntry {
    pub timestamp: String,
    pub epoch: u64,
    pub mode: ExecutionMode,
    pub prompt: String,
    pub answer: Option<String>,
    pub via: String,
    pub steps_executed: usize,
    pub clocks: SixClocks,
    pub ok: bool,
    pub error: Option<String>,
}

/// Appends redacted [`RunLogEntry`] lines to `<runs_dir>/YYYY-MM-DD.jsonl`.
#[derive(Debug, Clone)]
pub struct RunLogger {
    runs_dir: PathBuf,
    extra_secrets: Vec<String>,
}

impl RunLogger {
    pub fn from_config(cfg: &Config) -> Self {
        let mut extra_secrets = Vec::new();
        for env_name in [
            cfg.stt.api_key_env.as_deref(),
            cfg.vision.api_key_env.as_deref(),
            cfg.decider.api_key_env.as_deref(),
        ] {
            if let Some(secret) = Config::resolve_api_key(env_name)
                && !extra_secrets.contains(&secret)
            {
                extra_secrets.push(secret);
            }
        }
        Self {
            runs_dir: cfg.resolved_runs_dir(),
            extra_secrets,
        }
    }

    pub fn new(runs_dir: PathBuf, extra_secrets: Vec<String>) -> Self {
        Self {
            runs_dir,
            extra_secrets,
        }
    }

    pub fn runs_dir(&self) -> &Path {
        &self.runs_dir
    }

    /// Redacts sensitive fields and appends the entry to today's UTC JSONL log file.
    pub fn record(&self, mut entry: RunLogEntry) -> std::io::Result<PathBuf> {
        let secret_refs: Vec<&str> = self.extra_secrets.iter().map(String::as_str).collect();
        entry.prompt = redact(&entry.prompt, &secret_refs);
        entry.answer = entry.answer.map(|a| redact(&a, &secret_refs));
        entry.error = entry.error.map(|e| redact(&e, &secret_refs));

        let now_secs = current_unix_secs();
        let (year, month, day, hour, min, sec) = utc_ymdhms_from_unix_secs(now_secs);
        if entry.timestamp.is_empty() {
            entry.timestamp =
                format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z");
        }

        fs::create_dir_all(&self.runs_dir)?;
        fs::set_permissions(&self.runs_dir, fs::Permissions::from_mode(0o700))?;

        let file_path = self
            .runs_dir
            .join(format!("{year:04}-{month:02}-{day:02}.jsonl"));

        let mut line = serde_json::to_string(&entry)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&file_path)?;
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600))?;
        file.write_all(line.as_bytes())?;
        file.flush()?;

        Ok(file_path)
    }
}

pub fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Pure civil calendar conversion (Howard Hinnant algorithm) from Unix timestamp in UTC.
pub fn utc_ymdhms_from_unix_secs(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = (if month <= 2 { y + 1 } else { y }) as i32;

    (year, month, day, hour, min, sec)
}
