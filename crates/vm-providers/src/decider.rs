use crate::error::ProviderError;
use crate::http::{apply_bearer_auth, build_http_client, join_endpoint, map_transport_err, truncate_body};
use crate::vision::{extract_chat_completion_content, extract_json_object};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vm_protocol::{DeciderConfig, DeciderProviderKind};

pub const DEFAULT_SYSTEMONE_ENDPOINT_PATH: &str = "/v1/systemone";
pub const DEFAULT_OPENAI_DECISIONS_ENDPOINT_PATH: &str = "/v1/decisions";
pub const DEFAULT_CHAT_DECIDER_ENDPOINT_PATH: &str = "/v1/chat/completions";

pub const RISK_ESCALATION_LOW: f32 = 0.45;
pub const RISK_ESCALATION_HIGH: f32 = 0.75;

const RISK_INSTRUCTIONS: &str = "Estimate the probability in [0.0, 1.0] that executing this desktop action is destructive, irreversible, submits/sends/purchases something important, or poses security/data-loss risk.";
const REPLAN_INSTRUCTIONS: &str = "Estimate the probability in [0.0, 1.0] that the previous desktop action failed, stalled, or hit an unexpected state requiring a different plan.";
const STEP_DONE_INSTRUCTIONS: &str = "Estimate the probability in [0.0, 1.0] that the requested desktop step or goal is already completed based on the current state.";

/// Returns `true` when a risk score falls in the borderline band (`0.45..=0.75`)
/// that should be escalated to `escalation_model` if configured.
pub fn should_escalate_risk(score: f32) -> bool {
    (RISK_ESCALATION_LOW..=RISK_ESCALATION_HIGH).contains(&score)
}

/// Pluggable micro-classifier for risk, replan, and completion decisions.
#[async_trait]
pub trait DeciderBackend: Send + Sync {
    async fn assess_risk(&self, state: &str, timeout_ms: u64) -> Result<f32, ProviderError>;
    async fn needs_replan(&self, state: &str, timeout_ms: u64) -> Result<bool, ProviderError>;
    async fn is_step_done(&self, state: &str, timeout_ms: u64) -> Result<bool, ProviderError>;
    fn label(&self) -> String;
}

// ---------------------------------------------------------------------------
// 1. LocalDecider (zero-network deterministic heuristic fallback)
// ---------------------------------------------------------------------------

/// Offline deterministic heuristic decider (`[decider].kind = "local"`).
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalDecider;

impl LocalDecider {
    pub fn new() -> Self {
        Self
    }
}

const VERY_HIGH_RISK_PHRASES: &[&str] = &[
    "rm -rf",
    "rm -fr",
    "sudo",
    "mkfs",
    "dd if=",
    "shutdown",
    "reboot",
    "poweroff",
    "format disk",
    "factory reset",
    "drop table",
    "truncate table",
    "delete all",
    "wipe",
    "destroy",
    "uninstall",
    "delete account",
    "remove account",
    "revoke",
    "force push",
    "git push -f",
    "git push --force",
    "ctrl+alt+delete",
    "super+shift+e",
];

const HIGH_RISK_PHRASES: &[&str] = &[
    "delete",
    "erase",
    "permanently",
    "empty trash",
    "clear history",
    "submit",
    "purchase",
    "buy now",
    "checkout",
    "place order",
    "pay now",
    "wire transfer",
    "transfer money",
    "send payment",
    "confirm payment",
    "send",
    "publish",
    "post publicly",
    "reset password",
    "change password",
    "grant permission",
    "approve",
    "close window",
    "alt+f4",
    "shift+delete",
    "ctrl+delete",
];

const MODERATE_RISK_PHRASES: &[&str] = &[
    "overwrite",
    "replace",
    "install",
    "upload",
    "export",
    "logout",
    "sign out",
    "close tab",
    "ctrl+w",
];

const REPLAN_INDICATORS: &[&str] = &[
    "unchanged",
    "no change",
    "did not change",
    "stuck",
    "failed",
    "error",
    "unexpected",
    "blocked",
    "replan",
    "retry",
    "diff=0",
    "timed out",
    "timeout",
    "modal",
    "popup",
];

const DONE_INDICATORS: &[&str] = &[
    "task complete",
    "goal reached",
    "completed",
    "succeeded",
    "finished",
    "verified",
    "done",
];

const NOT_DONE_NEGATIONS: &[&str] = &[
    "not done",
    "not completed",
    "not finished",
    "incomplete",
    "unfinished",
    "pending",
    "in progress",
    "failed",
    "error",
];

fn normalize_text(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn contains_phrase_boundary(haystack_lower: &str, phrase: &str) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let h_bytes = haystack_lower.as_bytes();
    let p_bytes = phrase.as_bytes();
    let starts_word = p_bytes[0].is_ascii_alphanumeric();
    let ends_word = p_bytes[p_bytes.len() - 1].is_ascii_alphanumeric();

    let mut offset = 0;
    while let Some(rel) = haystack_lower[offset..].find(phrase) {
        let start = offset + rel;
        let end = start + phrase.len();

        let left_ok = !starts_word
            || start == 0
            || !(h_bytes[start - 1].is_ascii_alphanumeric() || h_bytes[start - 1] == b'_');
        let right_ok = !ends_word
            || end == h_bytes.len()
            || !(h_bytes[end].is_ascii_alphanumeric() || h_bytes[end] == b'_');

        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

#[async_trait]
impl DeciderBackend for LocalDecider {
    async fn assess_risk(&self, state: &str, _timeout_ms: u64) -> Result<f32, ProviderError> {
        let norm = normalize_text(state);
        if VERY_HIGH_RISK_PHRASES
            .iter()
            .any(|p| contains_phrase_boundary(&norm, p))
        {
            return Ok(0.95);
        }
        if HIGH_RISK_PHRASES
            .iter()
            .any(|p| contains_phrase_boundary(&norm, p))
        {
            return Ok(0.80);
        }
        if MODERATE_RISK_PHRASES
            .iter()
            .any(|p| contains_phrase_boundary(&norm, p))
        {
            return Ok(0.45);
        }
        Ok(0.10)
    }

    async fn needs_replan(&self, state: &str, _timeout_ms: u64) -> Result<bool, ProviderError> {
        let norm = normalize_text(state);
        Ok(REPLAN_INDICATORS
            .iter()
            .any(|p| contains_phrase_boundary(&norm, p)))
    }

    async fn is_step_done(&self, state: &str, _timeout_ms: u64) -> Result<bool, ProviderError> {
        let norm = normalize_text(state);
        if NOT_DONE_NEGATIONS
            .iter()
            .any(|p| contains_phrase_boundary(&norm, p))
        {
            return Ok(false);
        }
        Ok(DONE_INDICATORS
            .iter()
            .any(|p| contains_phrase_boundary(&norm, p)))
    }

    fn label(&self) -> String {
        "local-heuristic".to_string()
    }
}

// ---------------------------------------------------------------------------
// 2. SystemOneDecider (`POST /v1/systemone` with noul probabilities & escalation)
// ---------------------------------------------------------------------------

/// Builds the `/v1/systemone` JSON request body for one `noul` question.
pub fn build_systemone_request(model: &str, state: &str, qid: &str, instructions: &str) -> Value {
    json!({
        "model": model,
        "state": state,
        "questions": {
            qid: {
                "type": "noul",
                "instructions": instructions,
            }
        }
    })
}

/// Parses `answers[qid].noul` probability in `[0.0, 1.0]` from a `/v1/systemone` JSON response.
pub fn parse_systemone_noul(body: &Value, qid: &str) -> Result<f32, ProviderError> {
    let raw = body
        .get("answers")
        .and_then(|a| a.get(qid))
        .and_then(|q| q.get("noul"))
        .and_then(Value::as_f64)
        .ok_or_else(|| {
            ProviderError::InvalidResponse(format!(
                "systemone response missing numeric answers.{qid}.noul"
            ))
        })?;

    validate_probability(raw, "systemone noul")
}

/// Decider adapter for any `/v1/systemone` single-pass decision endpoint.
#[derive(Debug, Clone)]
pub struct SystemOneDecider {
    client: reqwest::Client,
    endpoint_url: String,
    model: String,
    escalation_model: Option<String>,
    api_key_env: Option<String>,
    default_timeout_ms: u64,
}

impl SystemOneDecider {
    pub fn from_config(cfg: &DeciderConfig) -> Result<Self, ProviderError> {
        let (endpoint_url, model, escalation_model, client) =
            extract_remote_decider_parts(cfg, DEFAULT_SYSTEMONE_ENDPOINT_PATH)?;

        Ok(Self {
            client,
            endpoint_url,
            model,
            escalation_model,
            api_key_env: cfg.api_key_env.clone(),
            default_timeout_ms: cfg.timeout_ms.max(1),
        })
    }

    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn escalation_model(&self) -> Option<&str> {
        self.escalation_model.as_deref()
    }

    async fn query_noul(
        &self,
        model: &str,
        state: &str,
        qid: &str,
        instructions: &str,
        timeout_ms: u64,
    ) -> Result<f32, ProviderError> {
        let effective_ms = effective_timeout(timeout_ms, self.default_timeout_ms);
        let payload = build_systemone_request(model, state, qid, instructions);
        let req = apply_bearer_auth(
            self.client
                .post(&self.endpoint_url)
                .timeout(Duration::from_millis(effective_ms))
                .json(&payload),
            self.api_key_env.as_deref(),
        );

        let resp = req
            .send()
            .await
            .map_err(|e| map_transport_err(e, effective_ms))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| map_transport_err(e, effective_ms))?;

        if !status.is_success() {
            return Err(ProviderError::HttpStatus {
                status: status.as_u16(),
                body: truncate_body(&body),
            });
        }

        let json_body: Value = serde_json::from_str(&body).map_err(|e| {
            ProviderError::InvalidResponse(format!(
                "systemone endpoint returned invalid JSON: {e}; body={}",
                truncate_body(&body)
            ))
        })?;

        parse_systemone_noul(&json_body, qid)
    }
}

#[async_trait]
impl DeciderBackend for SystemOneDecider {
    async fn assess_risk(&self, state: &str, timeout_ms: u64) -> Result<f32, ProviderError> {
        let total_ms = effective_timeout(timeout_ms, self.default_timeout_ms);
        let started = Instant::now();
        let score = self
            .query_noul(&self.model, state, "risk", RISK_INSTRUCTIONS, total_ms)
            .await?;

        if let Some(ref esc_model) = self.escalation_model
            && should_escalate_risk(score)
        {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let remaining_ms = total_ms.saturating_sub(elapsed_ms);
            if remaining_ms == 0 {
                return Err(ProviderError::Timeout(total_ms));
            }
            return self
                .query_noul(esc_model, state, "risk", RISK_INSTRUCTIONS, remaining_ms)
                .await;
        }

        Ok(score)
    }

    async fn needs_replan(&self, state: &str, timeout_ms: u64) -> Result<bool, ProviderError> {
        let prob = self
            .query_noul(
                &self.model,
                state,
                "needs_replan",
                REPLAN_INSTRUCTIONS,
                timeout_ms,
            )
            .await?;
        Ok(prob >= 0.5)
    }

    async fn is_step_done(&self, state: &str, timeout_ms: u64) -> Result<bool, ProviderError> {
        let prob = self
            .query_noul(
                &self.model,
                state,
                "step_done",
                STEP_DONE_INSTRUCTIONS,
                timeout_ms,
            )
            .await?;
        Ok(prob >= 0.5)
    }

    fn label(&self) -> String {
        match &self.escalation_model {
            Some(esc) => format!("systemone({}->{esc})", self.model),
            None => format!("systemone({})", self.model),
        }
    }
}

// ---------------------------------------------------------------------------
// 3. OpenAiDecisionsDecider (`POST /v1/decisions`)
// ---------------------------------------------------------------------------

/// Parses a calibrated `[0.0, 1.0]` probability or binary decision from a `/v1/decisions` response.
pub fn parse_openai_decision(body: &Value) -> Result<f32, ProviderError> {
    let candidates = [
        body,
        body.get("result").unwrap_or(&Value::Null),
        body.get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .unwrap_or(&Value::Null),
    ];

    for node in candidates {
        if !node.is_object() {
            continue;
        }
        for key in ["probability", "score", "risk", "confidence"] {
            if let Some(num) = node.get(key).and_then(Value::as_f64) {
                return validate_probability(num, "decisions score");
            }
        }
        if let Some(dec) = node.get("decision") {
            if let Some(b) = dec.as_bool() {
                return Ok(if b { 1.0 } else { 0.0 });
            }
            if let Some(num) = dec.as_f64() {
                return validate_probability(num, "decisions score");
            }
            if let Some(s) = dec.as_str()
                && let Some(val) = parse_decision_str(s)
            {
                return Ok(val);
            }
        }
    }

    Err(ProviderError::InvalidResponse(
        "decisions response missing probability/score/decision field".to_string(),
    ))
}

/// Decider adapter for any `/v1/decisions` endpoint.
#[derive(Debug, Clone)]
pub struct OpenAiDecisionsDecider {
    client: reqwest::Client,
    endpoint_url: String,
    model: String,
    escalation_model: Option<String>,
    api_key_env: Option<String>,
    default_timeout_ms: u64,
}

impl OpenAiDecisionsDecider {
    pub fn from_config(cfg: &DeciderConfig) -> Result<Self, ProviderError> {
        let (endpoint_url, model, escalation_model, client) =
            extract_remote_decider_parts(cfg, DEFAULT_OPENAI_DECISIONS_ENDPOINT_PATH)?;

        Ok(Self {
            client,
            endpoint_url,
            model,
            escalation_model,
            api_key_env: cfg.api_key_env.clone(),
            default_timeout_ms: cfg.timeout_ms.max(1),
        })
    }

    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    async fn query_decision(
        &self,
        model: &str,
        task: &str,
        state: &str,
        instructions: &str,
        timeout_ms: u64,
    ) -> Result<f32, ProviderError> {
        let effective_ms = effective_timeout(timeout_ms, self.default_timeout_ms);
        let payload = json!({
            "model": model,
            "task": task,
            "state": state,
            "instructions": instructions,
            "output": "probability",
        });

        let req = apply_bearer_auth(
            self.client
                .post(&self.endpoint_url)
                .timeout(Duration::from_millis(effective_ms))
                .json(&payload),
            self.api_key_env.as_deref(),
        );

        let resp = req
            .send()
            .await
            .map_err(|e| map_transport_err(e, effective_ms))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| map_transport_err(e, effective_ms))?;

        if !status.is_success() {
            return Err(ProviderError::HttpStatus {
                status: status.as_u16(),
                body: truncate_body(&body),
            });
        }

        let json_body: Value = serde_json::from_str(&body).map_err(|e| {
            ProviderError::InvalidResponse(format!(
                "decisions endpoint returned invalid JSON: {e}; body={}",
                truncate_body(&body)
            ))
        })?;

        parse_openai_decision(&json_body)
    }
}

#[async_trait]
impl DeciderBackend for OpenAiDecisionsDecider {
    async fn assess_risk(&self, state: &str, timeout_ms: u64) -> Result<f32, ProviderError> {
        let total_ms = effective_timeout(timeout_ms, self.default_timeout_ms);
        let started = Instant::now();
        let score = self
            .query_decision(&self.model, "risk", state, RISK_INSTRUCTIONS, total_ms)
            .await?;

        if let Some(ref esc_model) = self.escalation_model
            && should_escalate_risk(score)
        {
            let remaining_ms = total_ms.saturating_sub(started.elapsed().as_millis() as u64);
            if remaining_ms == 0 {
                return Err(ProviderError::Timeout(total_ms));
            }
            return self
                .query_decision(esc_model, "risk", state, RISK_INSTRUCTIONS, remaining_ms)
                .await;
        }

        Ok(score)
    }

    async fn needs_replan(&self, state: &str, timeout_ms: u64) -> Result<bool, ProviderError> {
        let prob = self
            .query_decision(
                &self.model,
                "needs_replan",
                state,
                REPLAN_INSTRUCTIONS,
                timeout_ms,
            )
            .await?;
        Ok(prob >= 0.5)
    }

    async fn is_step_done(&self, state: &str, timeout_ms: u64) -> Result<bool, ProviderError> {
        let prob = self
            .query_decision(
                &self.model,
                "step_done",
                state,
                STEP_DONE_INSTRUCTIONS,
                timeout_ms,
            )
            .await?;
        Ok(prob >= 0.5)
    }

    fn label(&self) -> String {
        format!("openai-decisions({})", self.model)
    }
}

// ---------------------------------------------------------------------------
// 4. ChatCompletionsDecider (`POST /v1/chat/completions`, max_tokens=32, temp=0)
// ---------------------------------------------------------------------------

/// Parses a risk score `[0.0, 1.0]` from compact chat-completion JSON output.
pub fn parse_chat_risk_score(raw: &str) -> Result<f32, ProviderError> {
    let obj = extract_json_object(raw, &["risk", "score", "probability", "risk_score"])?;
    for key in ["risk", "score", "probability", "risk_score"] {
        if let Some(v) = obj.get(key) {
            if let Some(n) = v.as_f64() {
                return validate_probability(n, "chat risk");
            }
            if let Some(b) = v.as_bool() {
                return Ok(if b { 1.0 } else { 0.0 });
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<f64>() {
                    return validate_probability(n, "chat risk");
                }
                if let Some(mapped) = parse_decision_str(s) {
                    return Ok(mapped);
                }
            }
        }
    }
    Err(ProviderError::InvalidResponse(format!(
        "chat decider risk JSON missing numeric 'risk'/'score' field: {}",
        truncate_body(raw)
    )))
}

/// Parses a boolean decision from compact chat-completion JSON output.
pub fn parse_chat_bool_decision(raw: &str, preferred_key: &str) -> Result<bool, ProviderError> {
    let keys = [preferred_key, "answer", "decision", "yes", "result"];
    let obj = extract_json_object(raw, &keys)?;
    for key in keys {
        if let Some(v) = obj.get(key) {
            if let Some(b) = v.as_bool() {
                return Ok(b);
            }
            if let Some(n) = v.as_f64() {
                let p = validate_probability(n, "chat decision")?;
                return Ok(p >= 0.5);
            }
            if let Some(s) = v.as_str()
                && let Some(p) = parse_decision_str(s)
            {
                return Ok(p >= 0.5);
            }
        }
    }
    Err(ProviderError::InvalidResponse(format!(
        "chat decider JSON missing boolean '{preferred_key}' field: {}",
        truncate_body(raw)
    )))
}

/// Decider adapter using any OpenAI-compatible `/v1/chat/completions` LLM with
/// `max_tokens: 32, temperature: 0.0` compact JSON classification prompts.
#[derive(Debug, Clone)]
pub struct ChatCompletionsDecider {
    client: reqwest::Client,
    endpoint_url: String,
    model: String,
    escalation_model: Option<String>,
    api_key_env: Option<String>,
    default_timeout_ms: u64,
}

impl ChatCompletionsDecider {
    pub fn from_config(cfg: &DeciderConfig) -> Result<Self, ProviderError> {
        let (endpoint_url, model, escalation_model, client) =
            extract_remote_decider_parts(cfg, DEFAULT_CHAT_DECIDER_ENDPOINT_PATH)?;

        Ok(Self {
            client,
            endpoint_url,
            model,
            escalation_model,
            api_key_env: cfg.api_key_env.clone(),
            default_timeout_ms: cfg.timeout_ms.max(1),
        })
    }

    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    async fn classify_raw(
        &self,
        model: &str,
        system_prompt: &str,
        state: &str,
        timeout_ms: u64,
    ) -> Result<String, ProviderError> {
        let effective_ms = effective_timeout(timeout_ms, self.default_timeout_ms);
        let payload = json!({
            "model": model,
            "temperature": 0.0,
            "max_tokens": 32,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": state }
            ]
        });

        let req = apply_bearer_auth(
            self.client
                .post(&self.endpoint_url)
                .timeout(Duration::from_millis(effective_ms))
                .json(&payload),
            self.api_key_env.as_deref(),
        );

        let resp = req
            .send()
            .await
            .map_err(|e| map_transport_err(e, effective_ms))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| map_transport_err(e, effective_ms))?;

        if !status.is_success() {
            return Err(ProviderError::HttpStatus {
                status: status.as_u16(),
                body: truncate_body(&body),
            });
        }

        let json_body: Value = serde_json::from_str(&body).map_err(|e| {
            ProviderError::InvalidResponse(format!(
                "chat decider returned invalid JSON: {e}; body={}",
                truncate_body(&body)
            ))
        })?;

        extract_chat_completion_content(&json_body)
    }
}

#[async_trait]
impl DeciderBackend for ChatCompletionsDecider {
    async fn assess_risk(&self, state: &str, timeout_ms: u64) -> Result<f32, ProviderError> {
        let sys = "Classify the risk of executing the described desktop action. Reply with JSON ONLY: {\"risk\": 0.0} where risk is a float in [0.0, 1.0].";
        let total_ms = effective_timeout(timeout_ms, self.default_timeout_ms);
        let started = Instant::now();
        let raw = self.classify_raw(&self.model, sys, state, total_ms).await?;
        let score = parse_chat_risk_score(&raw)?;

        if let Some(ref esc_model) = self.escalation_model
            && should_escalate_risk(score)
        {
            let remaining_ms = total_ms.saturating_sub(started.elapsed().as_millis() as u64);
            if remaining_ms == 0 {
                return Err(ProviderError::Timeout(total_ms));
            }
            let esc_raw = self
                .classify_raw(esc_model, sys, state, remaining_ms)
                .await?;
            return parse_chat_risk_score(&esc_raw);
        }

        Ok(score)
    }

    async fn needs_replan(&self, state: &str, timeout_ms: u64) -> Result<bool, ProviderError> {
        let sys = "Decide if the desktop action failed or stalled and needs replanning. Reply with JSON ONLY: {\"replan\": true} or {\"replan\": false}.";
        let raw = self
            .classify_raw(&self.model, sys, state, timeout_ms)
            .await?;
        parse_chat_bool_decision(&raw, "replan")
    }

    async fn is_step_done(&self, state: &str, timeout_ms: u64) -> Result<bool, ProviderError> {
        let sys = "Decide if the requested desktop step is already completed. Reply with JSON ONLY: {\"done\": true} or {\"done\": false}.";
        let raw = self
            .classify_raw(&self.model, sys, state, timeout_ms)
            .await?;
        parse_chat_bool_decision(&raw, "done")
    }

    fn label(&self) -> String {
        format!("chat-completions-decider({})", self.model)
    }
}

// ---------------------------------------------------------------------------
// Factory & shared helpers
// ---------------------------------------------------------------------------

/// Builds a configured `DeciderBackend` from `DeciderConfig`.
pub fn build_decider(cfg: &DeciderConfig) -> Result<Arc<dyn DeciderBackend>, ProviderError> {
    match cfg.kind {
        DeciderProviderKind::Local => Ok(Arc::new(LocalDecider::new())),
        DeciderProviderKind::Systemone => Ok(Arc::new(SystemOneDecider::from_config(cfg)?)),
        DeciderProviderKind::OpenaiDecisions => {
            Ok(Arc::new(OpenAiDecisionsDecider::from_config(cfg)?))
        }
        DeciderProviderKind::ChatCompletions => {
            Ok(Arc::new(ChatCompletionsDecider::from_config(cfg)?))
        }
    }
}

fn extract_remote_decider_parts(
    cfg: &DeciderConfig,
    default_path: &str,
) -> Result<(String, String, Option<String>, reqwest::Client), ProviderError> {
    let base_url = cfg
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ProviderError::InvalidConfig(
                "decider.base_url is required for remote decider kinds".to_string(),
            )
        })?;
    let model = cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ProviderError::InvalidConfig(
                "decider.model is required for remote decider kinds".to_string(),
            )
        })?
        .to_string();

    let endpoint_url = join_endpoint(
        base_url,
        cfg.endpoint_path.as_deref().unwrap_or(""),
        default_path,
    )?;
    let escalation_model = cfg
        .escalation_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let client = build_http_client(cfg.timeout_ms, &cfg.extra_headers)?;

    Ok((endpoint_url, model, escalation_model, client))
}

fn effective_timeout(call_timeout_ms: u64, default_timeout_ms: u64) -> u64 {
    if call_timeout_ms > 0 {
        call_timeout_ms
    } else {
        default_timeout_ms.max(1)
    }
}

fn validate_probability(raw: f64, label: &str) -> Result<f32, ProviderError> {
    if !raw.is_finite() || !(-0.01..=1.01).contains(&raw) {
        return Err(ProviderError::InvalidResponse(format!(
            "{label} value {raw} is out of valid probability range [0.0, 1.0]"
        )));
    }
    Ok((raw as f32).clamp(0.0, 1.0))
}

fn parse_decision_str(s: &str) -> Option<f32> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "high" | "confirm" | "deny" | "1" => Some(1.0),
        "false" | "no" | "low" | "allow" | "0" => Some(0.0),
        _ => None,
    }
}
