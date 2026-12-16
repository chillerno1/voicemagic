use crate::error::ProviderError;
use crate::http::{apply_bearer_auth, build_http_client, join_endpoint, map_transport_err, truncate_body};
use async_trait::async_trait;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use std::sync::Arc;
use vm_protocol::{SttConfig, SttProviderKind};

pub const DEFAULT_STT_ENDPOINT_PATH: &str = "/v1/audio/transcriptions";

/// Pluggable speech-to-text backend.
#[async_trait]
pub trait SttBackend: Send + Sync {
    async fn transcribe_wav(&self, wav_bytes: &[u8]) -> Result<String, ProviderError>;
    fn is_enabled(&self) -> bool;
    fn label(&self) -> String;
}

/// Disabled STT adapter used when `[stt].kind = "none"`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisabledStt;

#[async_trait]
impl SttBackend for DisabledStt {
    async fn transcribe_wav(&self, _wav_bytes: &[u8]) -> Result<String, ProviderError> {
        Err(ProviderError::Disabled("stt"))
    }

    fn is_enabled(&self) -> bool {
        false
    }

    fn label(&self) -> String {
        "disabled".to_string()
    }
}

/// OpenAI-compatible `POST /v1/audio/transcriptions` multipart STT adapter.
#[derive(Debug, Clone)]
pub struct OpenAiCompatStt {
    client: reqwest::Client,
    endpoint_url: String,
    model: String,
    language: Option<String>,
    api_key_env: Option<String>,
    timeout_ms: u64,
}

impl OpenAiCompatStt {
    pub fn from_config(cfg: &SttConfig) -> Result<Self, ProviderError> {
        let model = cfg.model.trim();
        if model.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "stt.model must not be empty".to_string(),
            ));
        }
        let endpoint_url = join_endpoint(
            &cfg.base_url,
            &cfg.endpoint_path,
            DEFAULT_STT_ENDPOINT_PATH,
        )?;
        let client = build_http_client(cfg.timeout_ms, &cfg.extra_headers)?;
        let language = cfg
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        Ok(Self {
            client,
            endpoint_url,
            model: model.to_string(),
            language,
            api_key_env: cfg.api_key_env.clone(),
            timeout_ms: cfg.timeout_ms.max(1),
        })
    }

    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }
}

#[derive(Debug, Deserialize)]
struct TranscriptionResponse {
    text: String,
}

#[async_trait]
impl SttBackend for OpenAiCompatStt {
    async fn transcribe_wav(&self, wav_bytes: &[u8]) -> Result<String, ProviderError> {
        if wav_bytes.is_empty() {
            return Ok(String::new());
        }

        let file_part = Part::bytes(wav_bytes.to_vec())
            .file_name("command.wav")
            .mime_str("audio/wav")
            .map_err(|e| ProviderError::InvalidConfig(format!("invalid wav mime: {e}")))?;

        let mut form = Form::new()
            .text("model", self.model.clone())
            .part("file", file_part);

        if let Some(ref lang) = self.language {
            form = form.text("language", lang.clone());
        }

        let req = apply_bearer_auth(
            self.client.post(&self.endpoint_url).multipart(form),
            self.api_key_env.as_deref(),
        );

        let resp = req
            .send()
            .await
            .map_err(|e| map_transport_err(e, self.timeout_ms))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| map_transport_err(e, self.timeout_ms))?;

        if !status.is_success() {
            return Err(ProviderError::HttpStatus {
                status: status.as_u16(),
                body: truncate_body(&body),
            });
        }

        let parsed: TranscriptionResponse = serde_json::from_str(&body).map_err(|e| {
            ProviderError::InvalidResponse(format!(
                "expected JSON with 'text' field from STT endpoint: {e}; body={}",
                truncate_body(&body)
            ))
        })?;

        Ok(clean_transcript(&parsed.text))
    }

    fn is_enabled(&self) -> bool {
        true
    }

    fn label(&self) -> String {
        format!("openai-compat-stt({})", self.model)
    }
}

/// Builds a configured STT backend from `SttConfig`.
pub fn build_stt(cfg: &SttConfig) -> Result<Arc<dyn SttBackend>, ProviderError> {
    match cfg.kind {
        SttProviderKind::None => Ok(Arc::new(DisabledStt)),
        SttProviderKind::OpenaiCompat => Ok(Arc::new(OpenAiCompatStt::from_config(cfg)?)),
    }
}

const BRACKET_HALLUCINATIONS: &[&str] = &[
    "[blank_audio]",
    "[blank audio]",
    "[silence]",
    "[no_speech]",
    "[no speech]",
    "[inaudible]",
    "[music]",
    "[music playing]",
    "[applause]",
    "[laughter]",
    "[background noise]",
    "[static]",
    "(blank_audio)",
    "(blank audio)",
    "(silence)",
    "(no speech)",
    "(inaudible)",
    "(music)",
    "(music playing)",
    "(applause)",
    "(laughter)",
    "(background noise)",
    "(static)",
];

const WHOLE_CLIP_HALLUCINATIONS: &[&str] = &[
    "thank you",
    "thank you very much",
    "thanks",
    "thanks for watching",
    "thank you for watching",
    "thanks for listening",
    "thank you for listening",
    "please subscribe",
    "like and subscribe",
    "subscribe",
    "see you next time",
    "bye",
    "bye-bye",
    "bye bye",
    "you",
    "mbc",
];

const UNCONDITIONAL_TRAILING_HALLUCINATIONS: &[&str] = &[
    "thanks for watching",
    "thank you for watching",
    "thanks for listening",
    "thank you for listening",
    "please subscribe",
    "like and subscribe",
    "see you next time",
];

const SENTENCE_TRAILING_HALLUCINATIONS: &[&str] = &[
    "thank you very much",
    "thank you",
    "thanks",
    "bye-bye",
    "bye bye",
    "bye",
];

/// Normalizes an STT transcript and strips common silence/trailing hallucinations.
pub fn clean_transcript(raw: &str) -> String {
    let mut text = raw.replace(['♪', '♫'], " ");

    // Remove bracketed/parenthesized non-speech tags case-insensitively.
    loop {
        let lower = text.to_ascii_lowercase();
        let mut removed = false;
        for tag in BRACKET_HALLUCINATIONS {
            if let Some(pos) = lower.find(tag) {
                text.replace_range(pos..pos + tag.len(), " ");
                removed = true;
                break;
            }
        }
        if !removed {
            break;
        }
    }

    text = collapse_whitespace(&text);
    if text.is_empty() {
        return String::new();
    }

    // Drop pure punctuation / ellipsis clips.
    if text.chars().all(|c| !c.is_alphanumeric()) {
        return String::new();
    }

    // Preserve literal typing/labeling commands verbatim after tag stripping.
    let lower_start = text.to_ascii_lowercase();
    let is_literal_cmd = lower_start.starts_with("type ")
        || lower_start.starts_with("type: ")
        || lower_start.starts_with("label ")
        || lower_start.starts_with("label: ");

    if !is_literal_cmd {
        // Strip trailing hallucination phrases repeatedly (e.g. "open browser. Thanks for watching. Thank you.").
        loop {
            let next_text = {
                let trimmed_punct = strip_trailing_punct(&text);
                let lower_clean = trimmed_punct.to_ascii_lowercase();

                if WHOLE_CLIP_HALLUCINATIONS.contains(&lower_clean.as_str()) {
                    return String::new();
                }

                let mut stripped: Option<String> = None;
                for phrase in UNCONDITIONAL_TRAILING_HALLUCINATIONS {
                    if let Some(prefix_len) = find_trailing_phrase(&lower_clean, phrase) {
                        let prefix = trimmed_punct[..prefix_len].trim_end();
                        let prefix =
                            prefix.trim_end_matches(['.', '!', '?', ',', ';', ':', '-', '—']);
                        stripped = Some(collapse_whitespace(prefix));
                        break;
                    }
                }

                if stripped.is_none() {
                    for phrase in SENTENCE_TRAILING_HALLUCINATIONS {
                        if let Some(prefix_len) = find_trailing_phrase(&lower_clean, phrase) {
                            let before = trimmed_punct[..prefix_len].trim_end();
                            if before.ends_with(['.', '!', '?', '…']) {
                                let prefix =
                                    before.trim_end_matches(['.', '!', '?', '…', ',', ';']);
                                stripped = Some(collapse_whitespace(prefix));
                                break;
                            }
                        }
                    }
                }

                stripped
            };

            match next_text {
                Some(updated) => {
                    text = updated;
                    if text.is_empty() {
                        return String::new();
                    }
                }
                None => break,
            }
        }
    }

    if text.chars().all(|c| !c.is_alphanumeric()) {
        return String::new();
    }

    text
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_trailing_punct(s: &str) -> &str {
    s.trim()
        .trim_end_matches(['.', '!', '?', ',', ';', '…', '"', '\''])
        .trim()
}

fn find_trailing_phrase(haystack_lower: &str, phrase: &str) -> Option<usize> {
    if !haystack_lower.ends_with(phrase) {
        return None;
    }
    let start = haystack_lower.len() - phrase.len();
    if start == 0 {
        return Some(0);
    }
    let prev = haystack_lower[..start].chars().next_back()?;
    if prev.is_whitespace() || matches!(prev, '.' | '!' | '?' | ',' | ';' | ':' | '-') {
        Some(start)
    } else {
        None
    }
}
