//! Built-in MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio (`voicemagic mcp`).
//!
//! Exposes 11 VoiceMagic tools:
//! - Desktop control & observation: `voicemagic_observe`, `voicemagic_run`, `voicemagic_act`,
//!   `voicemagic_point`, `voicemagic_stop`, `voicemagic_status`
//! - Runtime & configuration management: `voicemagic_set_mode`, `voicemagic_set_autopilot`,
//!   `voicemagic_get_config`, `voicemagic_update_config`, `voicemagic_doctor`
//!
//! Control tools forward over the owner-only daemon UNIX socket and return clean structured
//! errors when `voicemagicd` is offline; configuration and diagnostic tools work even when
//! the daemon is stopped.

use crate::client::{self, DEFAULT_COMMAND_TIMEOUT, QUICK_COMMAND_TIMEOUT};
use crate::doctor;
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use vm_protocol::{
    ActionStep, ClientMessage, Config, ExecutionMode, SttProviderKind, validate_base_url,
    validate_batch_with_apps,
};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// Runs the MCP JSON-RPC 2.0 stdio loop until stdin reaches EOF.
pub async fn serve_stdio(socket_path: &Path, config_path: Option<&Path>) -> Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve_io(stdin, stdout, socket_path, config_path).await
}

/// Generic reader/writer loop for `voicemagic mcp` (directly unit-testable).
pub async fn serve_io<R, W>(
    mut reader: R,
    mut writer: W,
    socket_path: &Path,
    config_path: Option<&Path>,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = handle_raw_line(trimmed, socket_path, config_path).await {
            let mut out = serde_json::to_string(&response)?;
            out.push('\n');
            writer.write_all(out.as_bytes()).await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

/// Parses and dispatches one JSON-RPC 2.0 request line, returning `None` for notifications.
pub async fn handle_raw_line(
    raw: &str,
    socket_path: &Path,
    config_path: Option<&Path>,
) -> Option<Value> {
    let req: JsonRpcRequest = match serde_json::from_str(raw) {
        Ok(r) => r,
        Err(err) => {
            return Some(jsonrpc_error(
                Value::Null,
                -32700,
                format!("Parse error: {err}"),
            ));
        }
    };

    // JSON-RPC 2.0 notifications omit `id` and must not receive a response.
    let id = req.id?;

    let resp = match req.method.as_str() {
        "initialize" => jsonrpc_ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "voicemagic",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => jsonrpc_ok(id, json!({})),
        "tools/list" => jsonrpc_ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tool_call(id, &req.params, socket_path, config_path).await,
        other => jsonrpc_error(id, -32601, format!("Method not found: {other}")),
    };

    Some(resp)
}

/// Returns the 6 MCP tool definitions exposed by `voicemagic mcp`.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "voicemagic_observe",
            "description": "Capture current focused monitor frame metadata and active window information via voicemagicd.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_run",
            "description": "Execute a natural-language desktop command through VoiceMagic (FastPath + Vision planner + SafetyGate).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Natural-language instruction to perform on the desktop."
                    },
                    "pointing_only": {
                        "type": "boolean",
                        "description": "When true, forbids mutating actions and permits overlay annotations only."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_act",
            "description": "Validate and execute a batch of 1..=8 typed ActionStep objects through VoiceMagic's SafetyGate.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 8,
                        "description": "Typed ActionStep objects (move, click, double_click, right_click, drag, scroll, press, type, open, workspace, window_op, label, box, line, copy_region, wait).",
                        "items": { "type": "object" }
                    },
                    "pointing_only": {
                        "type": "boolean",
                        "description": "When true, rejects any mutating step."
                    }
                },
                "required": ["steps"],
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_point",
            "description": "Point to or highlight a UI element using non-mutating overlay annotations only (pointing never clicks).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Description of the UI element to locate and highlight."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_stop",
            "description": "Immediately cancel any in-flight turn, clear overlay annotations, and optionally record an Escape kill-switch tap.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reason": {
                        "type": "string",
                        "description": "Optional cancellation reason."
                    },
                    "escape": {
                        "type": "boolean",
                        "description": "When true, sends reason='escape' to feed the double-Escape KillSwitch."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_status",
            "description": "Query current voicemagicd state, execution mode, autopilot state, monotonic epoch, and bar visibility.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_set_mode",
            "description": "Switch VoiceMagic live execution mode ('drive' = Act, 'guide' = Point/highlight only, 'dry-run' = Preview without acting).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["drive", "guide", "dry-run"],
                        "description": "Target execution mode."
                    }
                },
                "required": ["mode"],
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_set_autopilot",
            "description": "Enable or disable continuous hands-free Autopilot voice listening on voicemagicd.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": {
                        "type": "boolean",
                        "description": "True to arm continuous hands-free voice listening, false to disarm."
                    }
                },
                "required": ["enabled"],
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_get_config",
            "description": "Read the active VoiceMagic configuration (config.toml merged with defaults, including voice/autopilot, stt, vision, decider, safety, apps, and shortcuts). Works even when voicemagicd is stopped.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_update_config",
            "description": "Deep-merge a partial JSON patch into VoiceMagic's config.toml, validate URLs/ranges/shortcuts, write atomically with 0600 permissions, and optionally restart voicemagicd.service. Pass env-var names in api_key_env (never raw secrets).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "patch": {
                        "type": "object",
                        "description": "Partial config object to deep-merge into config.toml (top-level keys: mode, pointer_mode, park_bar_during_capture, voice, stt, vision, decider, safety, apps, shortcuts). Set optional fields to null to clear them."
                    },
                    "reload": {
                        "type": "boolean",
                        "description": "When true (default), restart voicemagicd.service via systemd user manager so changes take effect immediately."
                    }
                },
                "required": ["patch"],
                "additionalProperties": false
            }
        },
        {
            "name": "voicemagic_doctor",
            "description": "Run VoiceMagic environment and provider diagnostics (config, Hyprland, grim, ydotool, wtype, PipeWire, GTK4 UI, daemon socket, and STT/Vision/Decider endpoint reachability). Works even when voicemagicd is stopped.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }
    ])
}

async fn handle_tool_call(
    id: Value,
    params: &Value,
    socket_path: &Path,
    config_path: Option<&Path>,
) -> Value {
    let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(id, -32602, "Invalid params: missing string 'name'");
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    if !args.is_object() && !args.is_null() {
        return jsonrpc_error(id, -32602, "Invalid params: 'arguments' must be a JSON object");
    }

    match tool_name {
        "voicemagic_get_config" => return handle_get_config(id, config_path),
        "voicemagic_update_config" => return handle_update_config(id, &args, config_path).await,
        "voicemagic_doctor" => {
            let report = doctor::run_doctor(config_path, Some(socket_path)).await;
            let body = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
            return mcp_tool_result(id, body, false);
        }
        _ => {}
    }

    let (client_msg, timeout) = match parse_tool_invocation(tool_name, &args) {
        Ok(pair) => pair,
        Err(err_msg) => return jsonrpc_error(id, -32602, err_msg),
    };

    match client::send_command(socket_path, &client_msg, timeout).await {
        Ok(resp) => {
            let body = json!({
                "ok": resp.ok,
                "data": resp.data,
                "error": resp.error,
            });
            mcp_tool_result(id, body, !resp.ok)
        }
        Err(err) => {
            let body = json!({
                "ok": false,
                "offline": err.is_offline(),
                "socket": socket_path.display().to_string(),
                "error": err.to_string(),
            });
            mcp_tool_result(id, body, true)
        }
    }
}

fn resolve_config_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(env_p) = std::env::var("VOICEMAGIC_CONFIG")
        && !env_p.trim().is_empty()
    {
        return PathBuf::from(env_p);
    }
    Config::default_config_path()
}

fn handle_get_config(id: Value, config_path: Option<&Path>) -> Value {
    let path = resolve_config_path(config_path);
    let exists = path.exists();
    match Config::load_from(&path) {
        Ok(cfg) => {
            let cfg_val = serde_json::to_value(&cfg).unwrap_or(Value::Null);
            mcp_tool_result(
                id,
                json!({
                    "ok": true,
                    "config_path": path.display().to_string(),
                    "exists": exists,
                    "config": cfg_val,
                }),
                false,
            )
        }
        Err(err) => mcp_tool_result(
            id,
            json!({
                "ok": false,
                "config_path": path.display().to_string(),
                "exists": exists,
                "error": err.to_string(),
            }),
            true,
        ),
    }
}

fn deep_merge_json(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(t_map), Value::Object(p_map)) => {
            for (k, v) in p_map {
                if let Some(existing) = t_map.get_mut(k) {
                    deep_merge_json(existing, v);
                } else {
                    t_map.insert(k.clone(), v.clone());
                }
            }
        }
        (slot, replacement) => {
            *slot = replacement.clone();
        }
    }
}

fn validate_config_struct(cfg: &Config) -> Result<(), String> {
    if cfg.stt.kind != SttProviderKind::None {
        validate_base_url(&cfg.stt.base_url).map_err(|e| format!("[stt].base_url: {e}"))?;
    }
    validate_base_url(&cfg.vision.base_url).map_err(|e| format!("[vision].base_url: {e}"))?;
    if let Some(ref url) = cfg.decider.base_url
        && !url.trim().is_empty()
    {
        validate_base_url(url).map_err(|e| format!("[decider].base_url: {e}"))?;
    }
    if !(10..=100).contains(&cfg.vision.jpeg_quality) {
        return Err("[vision].jpeg_quality must be between 10 and 100".to_string());
    }
    if !(0.0..=1.0).contains(&cfg.decider.risk_threshold) {
        return Err("[decider].risk_threshold must be between 0.0 and 1.0".to_string());
    }
    for (phrase, steps) in &cfg.shortcuts {
        if phrase.trim().is_empty() {
            return Err("shortcut phrase cannot be empty".to_string());
        }
        validate_batch_with_apps(steps, ExecutionMode::Drive, false, &cfg.apps)
            .map_err(|e| format!("shortcut '{phrase}': {e}"))?;
    }
    Ok(())
}

fn write_config_atomic(path: &Path, cfg: &Config) -> Result<(), String> {
    let serialized = toml::to_string_pretty(cfg)
        .map_err(|e| format!("failed serializing config to TOML: {e}"))?;
    // Guarantee clean roundtrip parsing before touching disk.
    let _: Config =
        toml::from_str(&serialized).map_err(|e| format!("serialized TOML failed validation: {e}"))?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating {}: {e}", parent.display()))?;
    }

    let tmp_name = format!(
        ".config.toml.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp_path)?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        f.write_all(serialized.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed writing {}: {err}", path.display()));
    }
    Ok(())
}

async fn handle_update_config(id: Value, args: &Value, config_path: Option<&Path>) -> Value {
    let Some(patch) = args.get("patch").filter(|v| v.is_object()) else {
        return jsonrpc_error(id, -32602, "Invalid params: 'patch' must be a JSON object");
    };
    let reload = match args.get("reload") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return jsonrpc_error(id, -32602, "Invalid params: 'reload' must be a boolean");
        }
    };

    let path = resolve_config_path(config_path);
    let base_cfg = if path.exists() {
        match fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|raw| toml::from_str::<Config>(&raw).map_err(|e| e.to_string()))
        {
            Ok(cfg) => cfg,
            Err(err) => {
                return mcp_tool_result(
                    id,
                    json!({
                        "ok": false,
                        "config_path": path.display().to_string(),
                        "error": format!("failed reading existing config: {err}"),
                    }),
                    true,
                );
            }
        }
    } else {
        Config::default()
    };

    let mut merged = match serde_json::to_value(&base_cfg) {
        Ok(v) => v,
        Err(err) => {
            return mcp_tool_result(
                id,
                json!({ "ok": false, "error": format!("internal config encode error: {err}") }),
                true,
            );
        }
    };
    deep_merge_json(&mut merged, patch);

    let updated: Config = match serde_json::from_value(merged) {
        Ok(c) => c,
        Err(err) => {
            return mcp_tool_result(
                id,
                json!({
                    "ok": false,
                    "config_path": path.display().to_string(),
                    "error": format!("invalid config patch: {err}"),
                }),
                true,
            );
        }
    };

    if let Err(err) = validate_config_struct(&updated) {
        return mcp_tool_result(
            id,
            json!({
                "ok": false,
                "config_path": path.display().to_string(),
                "error": err,
            }),
            true,
        );
    }

    if let Err(err) = write_config_atomic(&path, &updated) {
        return mcp_tool_result(
            id,
            json!({
                "ok": false,
                "config_path": path.display().to_string(),
                "error": err,
            }),
            true,
        );
    }

    let reloaded = if reload {
        tokio::process::Command::new("systemctl")
            .args(["--user", "restart", "voicemagicd.service"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success())
    } else {
        false
    };

    mcp_tool_result(
        id,
        json!({
            "ok": true,
            "config_path": path.display().to_string(),
            "reloaded": reloaded,
            "config": serde_json::to_value(&updated).unwrap_or(Value::Null),
        }),
        false,
    )
}

/// Converts an MCP `(tool_name, arguments)` pair into a typed [`ClientMessage`].
pub fn parse_tool_invocation(
    tool_name: &str,
    args: &Value,
) -> Result<(ClientMessage, std::time::Duration), String> {
    if !args.is_object() && !args.is_null() {
        return Err("Invalid params: 'arguments' must be a JSON object".to_string());
    }

    match tool_name {
        "voicemagic_observe" => Ok((ClientMessage::Observe, QUICK_COMMAND_TIMEOUT)),
        "voicemagic_status" => Ok((ClientMessage::GetStatus, QUICK_COMMAND_TIMEOUT)),
        "voicemagic_set_mode" => {
            let raw_mode = args
                .get("mode")
                .and_then(Value::as_str)
                .ok_or_else(|| "Invalid params: 'mode' must be a string".to_string())?;
            let mode: ExecutionMode = raw_mode
                .parse()
                .map_err(|_| format!("Invalid params: unknown mode '{raw_mode}'"))?;
            Ok((ClientMessage::SetMode { mode }, QUICK_COMMAND_TIMEOUT))
        }
        "voicemagic_set_autopilot" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "Invalid params: 'enabled' must be a boolean".to_string())?;
            Ok((ClientMessage::SetAutopilot { enabled }, QUICK_COMMAND_TIMEOUT))
        }
        "voicemagic_stop" => {
            let escape = args
                .get("escape")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason = if escape {
                Some("escape".to_string())
            } else {
                args.get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| Some("mcp_stop".to_string()))
            };
            Ok((ClientMessage::Stop { reason }, QUICK_COMMAND_TIMEOUT))
        }
        "voicemagic_run" => {
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Invalid params: 'prompt' must be a non-empty string".to_string())?;
            let pointing_only = match args.get("pointing_only") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => {
                    return Err("Invalid params: 'pointing_only' must be a boolean".to_string());
                }
            };
            Ok((
                ClientMessage::SubmitPrompt {
                    text: prompt.to_string(),
                    pointing_only,
                },
                DEFAULT_COMMAND_TIMEOUT,
            ))
        }
        "voicemagic_point" => {
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Invalid params: 'prompt' must be a non-empty string".to_string())?;
            Ok((
                ClientMessage::SubmitPrompt {
                    text: prompt.to_string(),
                    pointing_only: Some(true),
                },
                DEFAULT_COMMAND_TIMEOUT,
            ))
        }
        "voicemagic_act" => {
            let raw_steps = args
                .get("steps")
                .ok_or_else(|| "Invalid params: missing 'steps' array".to_string())?;
            let steps: Vec<ActionStep> = serde_json::from_value(raw_steps.clone())
                .map_err(|e| format!("Invalid params: invalid 'steps' ActionStep schema: {e}"))?;
            let pointing_only = match args.get("pointing_only") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => {
                    return Err("Invalid params: 'pointing_only' must be a boolean".to_string());
                }
            };
            Ok((
                ClientMessage::Act {
                    steps,
                    pointing_only,
                },
                DEFAULT_COMMAND_TIMEOUT,
            ))
        }
        other => Err(format!("Unknown MCP tool: '{other}'")),
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn mcp_tool_result(id: Value, payload: Value, is_error: bool) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    jsonrpc_ok(
        id,
        json!({
            "content": [
                {
                    "type": "text",
                    "text": text,
                }
            ],
            "isError": is_error,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use vm_protocol::DaemonEvent;

    fn non_existent_socket() -> PathBuf {
        std::env::temp_dir().join(format!(
            "vm-cli-mcp-missing-{}.sock",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn mcp_initialize_notification_and_tools_list() {
        let sock = non_existent_socket();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n"
        );

        let mut output = Vec::new();
        serve_io(std::io::Cursor::new(input.as_bytes()), &mut output, &sock, None)
            .await
            .unwrap();

        let text = String::from_utf8(output).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();

        // Notification produced no response; exactly 3 responses returned.
        assert_eq!(lines.len(), 3);

        // 1. initialize
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "voicemagic");

        // 2. tools/list contains all 11 VoiceMagic tools
        assert_eq!(lines[1]["id"], 2);
        let tools = lines[1]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "voicemagic_observe",
                "voicemagic_run",
                "voicemagic_act",
                "voicemagic_point",
                "voicemagic_stop",
                "voicemagic_status",
                "voicemagic_set_mode",
                "voicemagic_set_autopilot",
                "voicemagic_get_config",
                "voicemagic_update_config",
                "voicemagic_doctor",
            ]
        );

        // 3. ping
        assert_eq!(lines[2]["id"], 3);
        assert_eq!(lines[2]["result"], json!({}));
    }

    #[test]
    fn mcp_parse_tool_invocation_validates_all_six_tools_and_rejects_bad_args() {
        assert_eq!(
            parse_tool_invocation("voicemagic_observe", &json!({}))
                .unwrap()
                .0,
            ClientMessage::Observe
        );
        assert_eq!(
            parse_tool_invocation("voicemagic_status", &json!({}))
                .unwrap()
                .0,
            ClientMessage::GetStatus
        );
        assert_eq!(
            parse_tool_invocation("voicemagic_point", &json!({ "prompt": "save icon" }))
                .unwrap()
                .0,
            ClientMessage::SubmitPrompt {
                text: "save icon".to_string(),
                pointing_only: Some(true),
            }
        );
        assert_eq!(
            parse_tool_invocation(
                "voicemagic_run",
                &json!({ "prompt": "open browser", "pointing_only": false })
            )
            .unwrap()
            .0,
            ClientMessage::SubmitPrompt {
                text: "open browser".to_string(),
                pointing_only: Some(false),
            }
        );
        assert_eq!(
            parse_tool_invocation("voicemagic_stop", &json!({ "escape": true }))
                .unwrap()
                .0,
            ClientMessage::Stop {
                reason: Some("escape".to_string()),
            }
        );
        assert_eq!(
            parse_tool_invocation(
                "voicemagic_act",
                &json!({ "steps": [{ "action": "workspace", "target": "2" }] })
            )
            .unwrap()
            .0,
            ClientMessage::Act {
                steps: vec![ActionStep::Workspace {
                    target: "2".to_string(),
                }],
                pointing_only: None,
            }
        );

        assert_eq!(
            parse_tool_invocation("voicemagic_set_mode", &json!({ "mode": "guide" }))
                .unwrap()
                .0,
            ClientMessage::SetMode {
                mode: ExecutionMode::Guide
            }
        );
        assert_eq!(
            parse_tool_invocation("voicemagic_set_autopilot", &json!({ "enabled": true }))
                .unwrap()
                .0,
            ClientMessage::SetAutopilot { enabled: true }
        );
        assert!(parse_tool_invocation("voicemagic_set_mode", &json!({ "mode": "bad" })).is_err());
        assert!(parse_tool_invocation("voicemagic_set_autopilot", &json!({})).is_err());
        assert!(parse_tool_invocation("voicemagic_run", &json!({})).is_err());
        assert!(parse_tool_invocation("voicemagic_point", &json!({ "prompt": "   " })).is_err());
        assert!(
            parse_tool_invocation("voicemagic_act", &json!({ "steps": [{"action": "bogus"}] }))
                .is_err()
        );
        assert!(parse_tool_invocation("unknown_tool", &json!({})).is_err());
    }

    #[tokio::test]
    async fn mcp_tools_call_returns_structured_offline_error_and_forwards_live_socket() {
        // 1. Offline daemon returns structured MCP isError=true response (no crash).
        let missing_sock = non_existent_socket();
        let offline_req = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "voicemagic_status",
                "arguments": {}
            }
        })
        .to_string();
        let offline_resp = handle_raw_line(&offline_req, &missing_sock, None)
            .await
            .unwrap();
        assert_eq!(offline_resp["id"], 10);
        assert_eq!(offline_resp["result"]["isError"], true);
        let text = offline_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["offline"], true);

        // 2. Unknown tool returns JSON-RPC -32602 Invalid params.
        let bad_tool_req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "nonexistent", "arguments": {} }
        })
        .to_string();
        let bad_resp = handle_raw_line(&bad_tool_req, &missing_sock, None)
            .await
            .unwrap();
        assert_eq!(bad_resp["error"]["code"], -32602);

        // 3. Malformed JSON returns JSON-RPC -32700 Parse error.
        let parse_err = handle_raw_line("{not-json", &missing_sock, None)
            .await
            .unwrap();
        assert_eq!(parse_err["error"]["code"], -32700);

        // 4. Live Unix socket forwarding round-trip.
        let dir = std::env::temp_dir().join(format!(
            "vm-cli-mcp-live-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("control.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let mock_daemon = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let msg: ClientMessage = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(
                msg,
                ClientMessage::SubmitPrompt {
                    text: "highlight settings".to_string(),
                    pointing_only: Some(true),
                }
            );
            let reply = DaemonEvent::Response {
                ok: true,
                data: json!({ "answer": "Highlighted Settings", "steps_executed": 1 }),
                error: None,
            };
            let mut out = serde_json::to_string(&reply).unwrap();
            out.push('\n');
            write_half.write_all(out.as_bytes()).await.unwrap();
        });

        let point_req = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "voicemagic_point",
                "arguments": { "prompt": "highlight settings" }
            }
        })
        .to_string();
        let live_resp = handle_raw_line(&point_req, &sock_path, None).await.unwrap();
        assert_eq!(live_resp["id"], 12);
        assert_eq!(live_resp["result"]["isError"], false);
        let live_text = live_resp["result"]["content"][0]["text"].as_str().unwrap();
        let live_payload: Value = serde_json::from_str(live_text).unwrap();
        assert_eq!(live_payload["ok"], true);
        assert_eq!(live_payload["data"]["answer"], "Highlighted Settings");

        mock_daemon.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_config_get_and_update_merges_validates_and_writes_0600() {
        let dir = std::env::temp_dir().join(format!(
            "vm-cli-mcp-cfg-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let missing_sock = non_existent_socket();

        // 1. Read defaults when file does not exist yet.
        let get_req = json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": { "name": "voicemagic_get_config", "arguments": {} }
        })
        .to_string();
        let get_resp = handle_raw_line(&get_req, &missing_sock, Some(&cfg_path))
            .await
            .unwrap();
        assert_eq!(get_resp["result"]["isError"], false);
        let get_body: Value =
            serde_json::from_str(get_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(get_body["ok"], true);
        assert_eq!(get_body["exists"], false);
        assert_eq!(get_body["config"]["voice"]["auto_send_on_silence"], true);

        // 2. Patch voice + vision settings (reload=false in test).
        let upd_req = json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "voicemagic_update_config",
                "arguments": {
                    "reload": false,
                    "patch": {
                        "voice": { "silence_ms": 750, "autopilot": true },
                        "vision": { "model": "generic-vlm", "max_image_edge": 1920 }
                    }
                }
            }
        })
        .to_string();
        let upd_resp = handle_raw_line(&upd_req, &missing_sock, Some(&cfg_path))
            .await
            .unwrap();
        assert_eq!(upd_resp["result"]["isError"], false);
        let upd_body: Value =
            serde_json::from_str(upd_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(upd_body["ok"], true);
        assert_eq!(upd_body["config"]["voice"]["silence_ms"], 750);
        assert_eq!(upd_body["config"]["voice"]["autopilot"], true);
        assert_eq!(upd_body["config"]["vision"]["model"], "generic-vlm");
        assert_eq!(upd_body["config"]["vision"]["jpeg_quality"], 88);

        let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config.toml must be written 0600");

        // 3. Invalid URL patch is rejected cleanly without corrupting config.toml.
        let bad_req = json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "voicemagic_update_config",
                "arguments": {
                    "reload": false,
                    "patch": { "vision": { "base_url": "ftp://invalid" } }
                }
            }
        })
        .to_string();
        let bad_resp = handle_raw_line(&bad_req, &missing_sock, Some(&cfg_path))
            .await
            .unwrap();
        assert_eq!(bad_resp["result"]["isError"], true);
        let reloaded = Config::load_from(&cfg_path).unwrap();
        assert_eq!(reloaded.vision.model, "generic-vlm");
        assert_eq!(reloaded.voice.silence_ms, 750);

        let _ = fs::remove_dir_all(&dir);
    }
}
