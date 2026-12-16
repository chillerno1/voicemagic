use crate::error::ProviderError;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::collections::BTreeMap;
use std::time::Duration;
use vm_protocol::{Config, validate_base_url};

const MAX_ERROR_BODY_CHARS: usize = 512;

/// Builds a pooled HTTP client with redirects disabled, explicit timeouts, and
/// user-configured extra headers.
pub(crate) fn build_http_client(
    timeout_ms: u64,
    extra_headers: &BTreeMap<String, String>,
) -> Result<reqwest::Client, ProviderError> {
    let headers = parse_extra_headers(extra_headers)?;
    let total_ms = timeout_ms.max(1);
    let connect_ms = total_ms.clamp(1, 10_000);

    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(total_ms))
        .connect_timeout(Duration::from_millis(connect_ms))
        .pool_max_idle_per_host(4)
        .default_headers(headers)
        .user_agent("voicemagic/0.1")
        .build()
        .map_err(ProviderError::Http)
}

pub(crate) fn parse_extra_headers(
    extra_headers: &BTreeMap<String, String>,
) -> Result<HeaderMap, ProviderError> {
    let mut map = HeaderMap::new();
    for (k, v) in extra_headers {
        let name = HeaderName::from_bytes(k.trim().as_bytes()).map_err(|e| {
            ProviderError::InvalidConfig(format!("invalid HTTP header name '{k}': {e}"))
        })?;
        let value = HeaderValue::from_str(v.trim()).map_err(|e| {
            ProviderError::InvalidConfig(format!("invalid HTTP header value for '{k}': {e}"))
        })?;
        map.insert(name, value);
    }
    Ok(map)
}

/// Validates `base_url` and joins it with `endpoint_path` (falling back to
/// `default_path` when `endpoint_path` is empty).
pub(crate) fn join_endpoint(
    base_url: &str,
    endpoint_path: &str,
    default_path: &str,
) -> Result<String, ProviderError> {
    validate_base_url(base_url).map_err(|e| ProviderError::InvalidConfig(e.to_string()))?;
    let base = base_url.trim().trim_end_matches('/');
    let raw_path = endpoint_path.trim();
    let path = if raw_path.is_empty() {
        default_path.trim()
    } else {
        raw_path
    };
    let clean_path = path.trim_start_matches('/');
    if clean_path.is_empty() {
        Ok(base.to_string())
    } else {
        Ok(format!("{base}/{clean_path}"))
    }
}

/// Attaches `Authorization: Bearer <token>` when `api_key_env` resolves to a
/// non-empty environment variable via `Config::resolve_api_key`.
pub(crate) fn apply_bearer_auth(
    req: reqwest::RequestBuilder,
    api_key_env: Option<&str>,
) -> reqwest::RequestBuilder {
    if let Some(token) = Config::resolve_api_key(api_key_env) {
        req.bearer_auth(token)
    } else {
        req
    }
}

/// Maps transport errors into `ProviderError::Timeout` when reqwest reports a timeout.
pub(crate) fn map_transport_err(err: reqwest::Error, timeout_ms: u64) -> ProviderError {
    if err.is_timeout() {
        ProviderError::Timeout(timeout_ms)
    } else {
        ProviderError::Http(err)
    }
}

pub(crate) fn truncate_body(body: &str) -> String {
    let trimmed = body.trim();
    let count = trimmed.chars().count();
    if count <= MAX_ERROR_BODY_CHARS {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(MAX_ERROR_BODY_CHARS).collect();
        out.push_str("...");
        out
    }
}
