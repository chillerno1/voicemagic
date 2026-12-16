use crate::http::{apply_bearer_auth, build_http_client, join_endpoint};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use vm_protocol::{Config, DeciderProviderKind, SttProviderKind};

const MAX_PROBE_TIMEOUT_MS: u64 = 3_000;
const MIN_PROBE_TIMEOUT_MS: u64 = 300;

/// Diagnostic probe result for one configured backend endpoint (`voicemagic doctor`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointProbe {
    pub name: String,
    pub url: String,
    pub reachable: bool,
    pub status_code: Option<u16>,
    pub models: Vec<String>,
    pub detail: String,
}

/// Probes the configured `[vision]`, `[stt]` (when enabled), and `[decider]`
/// (when remote) base URLs against `/health` and `/v1/models`.
pub async fn probe_config(cfg: &Config) -> Vec<EndpointProbe> {
    let mut results = Vec::new();

    let vision_probe = probe_endpoint(
        "vision",
        &cfg.vision.base_url,
        cfg.vision.api_key_env.as_deref(),
        &cfg.vision.extra_headers,
        cfg.vision.timeout_ms,
    );

    let stt_enabled = cfg.stt.kind != SttProviderKind::None;
    let decider_remote = cfg.decider.kind != DeciderProviderKind::Local;

    let stt_fut = async {
        if stt_enabled {
            Some(
                probe_endpoint(
                    "stt",
                    &cfg.stt.base_url,
                    cfg.stt.api_key_env.as_deref(),
                    &cfg.stt.extra_headers,
                    cfg.stt.timeout_ms,
                )
                .await,
            )
        } else {
            None
        }
    };

    let decider_fut = async {
        if !decider_remote {
            return None;
        }
        match cfg.decider.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => Some(
                probe_endpoint(
                    "decider",
                    url,
                    cfg.decider.api_key_env.as_deref(),
                    &cfg.decider.extra_headers,
                    cfg.decider.timeout_ms,
                )
                .await,
            ),
            None => Some(EndpointProbe {
                name: "decider".to_string(),
                url: String::new(),
                reachable: false,
                status_code: None,
                models: Vec::new(),
                detail: "decider.base_url is not configured".to_string(),
            }),
        }
    };

    let (vision_res, stt_res, decider_res) = tokio::join!(vision_probe, stt_fut, decider_fut);
    results.push(vision_res);
    if let Some(p) = stt_res {
        results.push(p);
    }
    if let Some(p) = decider_res {
        results.push(p);
    }

    results
}

/// Probes a single configured base URL at `/health` and `/v1/models`.
pub async fn probe_endpoint(
    name: &str,
    base_url: &str,
    api_key_env: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    configured_timeout_ms: u64,
) -> EndpointProbe {
    let trimmed_url = base_url.trim().trim_end_matches('/').to_string();
    let health_url = match join_endpoint(base_url, "/health", "/health") {
        Ok(u) => u,
        Err(e) => {
            return EndpointProbe {
                name: name.to_string(),
                url: trimmed_url,
                reachable: false,
                status_code: None,
                models: Vec::new(),
                detail: e.to_string(),
            };
        }
    };
    let models_url = match join_endpoint(base_url, "/v1/models", "/v1/models") {
        Ok(u) => u,
        Err(e) => {
            return EndpointProbe {
                name: name.to_string(),
                url: trimmed_url,
                reachable: false,
                status_code: None,
                models: Vec::new(),
                detail: e.to_string(),
            };
        }
    };

    let timeout_ms = configured_timeout_ms.clamp(MIN_PROBE_TIMEOUT_MS, MAX_PROBE_TIMEOUT_MS);
    let client = match build_http_client(timeout_ms, extra_headers) {
        Ok(c) => c,
        Err(e) => {
            return EndpointProbe {
                name: name.to_string(),
                url: trimmed_url,
                reachable: false,
                status_code: None,
                models: Vec::new(),
                detail: e.to_string(),
            };
        }
    };

    let health_fut = fetch_probe_url(&client, &health_url, api_key_env);
    let models_fut = fetch_probe_url(&client, &models_url, api_key_env);
    let (health_res, models_res) = tokio::join!(health_fut, models_fut);

    let mut models = Vec::new();
    let mut models_ok = false;
    let mut models_status: Option<u16> = None;
    let mut models_err: Option<String> = None;

    match models_res {
        Ok((code, body)) => {
            models_status = Some(code);
            if (200..300).contains(&code) {
                models_ok = true;
                models = extract_model_ids(&body);
            }
        }
        Err(err) => {
            models_err = Some(err);
        }
    }

    let mut health_ok = false;
    let mut health_status: Option<u16> = None;
    let mut health_err: Option<String> = None;

    match health_res {
        Ok((code, _body)) => {
            health_status = Some(code);
            if (200..300).contains(&code) {
                health_ok = true;
            }
        }
        Err(err) => {
            health_err = Some(err);
        }
    }

    let reachable = health_ok || models_ok;
    let status_code = if models_ok {
        models_status
    } else if health_ok {
        health_status
    } else {
        models_status.or(health_status)
    };

    let detail = if reachable {
        if !models.is_empty() {
            format!("ok ({} models)", models.len())
        } else if health_ok {
            format!("ok (health HTTP {})", health_status.unwrap_or(200))
        } else {
            format!("ok (models HTTP {})", models_status.unwrap_or(200))
        }
    } else if let Some(code) = status_code {
        match code {
            401 | 403 => format!("HTTP {code} (authentication failed; check api_key_env)"),
            _ => format!("HTTP {code} from /health and /v1/models"),
        }
    } else {
        health_err
            .or(models_err)
            .unwrap_or_else(|| "endpoint unreachable".to_string())
    };

    EndpointProbe {
        name: name.to_string(),
        url: trimmed_url,
        reachable,
        status_code,
        models,
        detail,
    }
}

async fn fetch_probe_url(
    client: &reqwest::Client,
    url: &str,
    api_key_env: Option<&str>,
) -> Result<(u16, String), String> {
    let req = apply_bearer_auth(client.get(url), api_key_env);
    let resp = req.send().await.map_err(|e| {
        if e.is_timeout() {
            "request timed out".to_string()
        } else if e.is_connect() {
            "connection refused or host unreachable".to_string()
        } else {
            format!("transport error: {e}")
        }
    })?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Ok((status, body))
}

pub(crate) fn extract_model_ids(body: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut ids = Vec::new();

    if let Some(arr) = val.get("data").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item.get("id").and_then(Value::as_str)
                && !id.trim().is_empty()
            {
                ids.push(id.trim().to_string());
            }
        }
    } else if let Some(arr) = val.get("models").and_then(Value::as_array) {
        for item in arr {
            let id = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str);
            if let Some(id) = id
                && !id.trim().is_empty()
            {
                ids.push(id.trim().to_string());
            }
        }
    }

    ids
}
