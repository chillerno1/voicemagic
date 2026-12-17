//! Native Swooplet-Omni-2B (`LFM3-Omni-2B`) multimodal computer-use planner backend.
//!
//! Speaks `llama-server`'s `/props` and `/completion` multimodal protocol using
//! Swooplet's exact training prompts, 32×32 block image resizing, two-pass
//! close-up crop grounding, action DSL → VoiceMagic `ActionStep` translation,
//! `tell` screen Q&A, `write` long-text drafting, `next` multi-step chaining,
//! and optional direct WAV audio input when external STT is disabled.

use crate::error::ProviderError;
use crate::http::{apply_bearer_auth, build_http_client, join_endpoint, map_transport_err, truncate_body};
use crate::vision::{PlanRequest, PlanResponse, TurnHistory, VisionPlannerBackend};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageEncoder};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio::sync::RwLock;
use vm_protocol::{
    ActionStep, ExecutionMode, MAX_BATCH_STEPS, VisionConfig, WindowOperation,
    is_allowlisted_open_target_with_extras, validate_batch_with_apps,
};

pub const DEFAULT_SWOOPLET_ENDPOINT_PATH: &str = "/completion";
pub const DEFAULT_MEDIA_MARKER: &str = "<__media__>";

const SWOOPLET_HEAD: &str =
    "<|im_start|>system\nYou control the computer. Answer only with actions.<|im_end|>\n<|im_start|>user\n";
const SWOOPLET_SAID: &str = "The person said:";
const SWOOPLET_ANSWER: &str = "<|im_end|>\n<|im_start|>assistant\n<think></think>";
const SWOOPLET_WRITER: &str = "You write text that is typed straight into the app the person has open. Reply with only that text, with no introduction, no explanation and no markdown. Use exactly what the person gave you and keep it short. Lists have one item per line. Emails start with the greeting and end with a short closing. Never invent names, times or facts; leave them out.";

/// Image token budgets (32×32 patches) matching Swooplet-Omni-2B training.
pub const SWOOPLET_LOOK_BLOCKS: u32 = 600;
pub const SWOOPLET_CLOSE_BLOCKS: u32 = 200;
pub const SWOOPLET_CLOSE_GROW: f64 = 1.6;
pub const SWOOPLET_CLOSE_PART: f64 = 0.3;

/// Native Swooplet-Omni-2B planner communicating with `llama-server`.
#[derive(Debug)]
pub struct SwoopletVisionPlanner {
    client: reqwest::Client,
    base_url: String,
    completion_url: String,
    props_url: String,
    model: String,
    api_key_env: Option<String>,
    temperature: f32,
    max_tokens: u32,
    timeout_ms: u64,
    close_up: bool,
    media_marker: RwLock<Option<String>>,
}

impl SwoopletVisionPlanner {
    pub fn from_config(cfg: &VisionConfig) -> Result<Self, ProviderError> {
        let model = cfg.model.trim();
        let model_label = if model.is_empty() {
            "Swooplet-Omni-2B".to_string()
        } else {
            model.to_string()
        };

        // If the user kept the OpenAI default path when switching kind to "swooplet",
        // route to llama-server's native `/completion` endpoint automatically.
        let raw_path = cfg.endpoint_path.trim();
        let effective_path = if raw_path.is_empty() || raw_path == "/v1/chat/completions" {
            DEFAULT_SWOOPLET_ENDPOINT_PATH
        } else {
            raw_path
        };

        let completion_url =
            join_endpoint(&cfg.base_url, effective_path, DEFAULT_SWOOPLET_ENDPOINT_PATH)?;
        let props_url = join_endpoint(&cfg.base_url, "/props", "/props")?;
        let client = build_http_client(cfg.timeout_ms, &cfg.extra_headers)?;

        Ok(Self {
            client,
            base_url: cfg.base_url.trim().trim_end_matches('/').to_string(),
            completion_url,
            props_url,
            model: model_label,
            api_key_env: cfg.api_key_env.clone(),
            temperature: cfg.temperature,
            max_tokens: cfg.max_tokens.max(64),
            timeout_ms: cfg.timeout_ms.max(1),
            close_up: cfg.swooplet_close_up,
            media_marker: RwLock::new(None),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn completion_url(&self) -> &str {
        &self.completion_url
    }

    async fn fetch_media_marker(&self) -> String {
        let req = apply_bearer_auth(
            self.client.get(&self.props_url),
            self.api_key_env.as_deref(),
        );
        if let Ok(resp) = req.send().await
            && resp.status().is_success()
            && let Ok(text) = resp.text().await
            && let Ok(val) = serde_json::from_str::<Value>(&text)
            && let Some(marker) = val
                .get("media_marker")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return marker.to_string();
        }
        DEFAULT_MEDIA_MARKER.to_string()
    }

    async fn resolve_media_marker(&self, force_refresh: bool) -> String {
        if !force_refresh {
            let guard = self.media_marker.read().await;
            if let Some(ref existing) = *guard {
                return existing.clone();
            }
        }
        let fresh = self.fetch_media_marker().await;
        let mut guard = self.media_marker.write().await;
        *guard = Some(fresh.clone());
        fresh
    }

    async fn complete(
        &self,
        prompt_string: &str,
        media: &[&[u8]],
        n_predict: u32,
    ) -> Result<String, ProviderError> {
        let prompt_val = if media.is_empty() {
            json!(prompt_string)
        } else {
            let encoded: Vec<String> = media
                .iter()
                .map(|bytes| BASE64_STANDARD.encode(bytes))
                .collect();
            json!({
                "prompt_string": prompt_string,
                "multimodal_data": encoded,
            })
        };

        let payload = json!({
            "prompt": prompt_val,
            "temperature": self.temperature,
            "n_predict": n_predict,
            "cache_prompt": true,
        });

        let http_req = apply_bearer_auth(
            self.client.post(&self.completion_url).json(&payload),
            self.api_key_env.as_deref(),
        );

        let resp = http_req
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

        let body_json: Value = serde_json::from_str(&body).map_err(|e| {
            ProviderError::InvalidResponse(format!(
                "swooplet completion endpoint returned invalid JSON: {e}; body={}",
                truncate_body(&body)
            ))
        })?;

        let raw = body_json
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ProviderError::InvalidResponse(format!(
                    "swooplet completion response missing string 'content': {}",
                    truncate_body(&body)
                ))
            })?;

        Ok(strip_think_tags(raw).trim().to_string())
    }
}

#[async_trait]
impl VisionPlannerBackend for SwoopletVisionPlanner {
    async fn plan_turn(
        &self,
        req: &PlanRequest,
        history: &TurnHistory,
    ) -> Result<PlanResponse, ProviderError> {
        let mut marker = self.resolve_media_marker(false).await;
        let has_audio = req
            .audio_wav
            .as_deref()
            .is_some_and(|wav| !wav.is_empty());
        let has_text = !req.prompt.trim().is_empty();
        if !has_text && !has_audio {
            return Err(ProviderError::InvalidResponse(
                "swooplet turn requires either text prompt or audio clip".to_string(),
            ));
        }

        // Decode screenshot once so we can apply Swooplet's exact 32×32 block resize
        // and optional 30%×30% close-up crop. If decoding fails (e.g. tiny mock bytes
        // in tests), fall back to raw bytes directly without crashing.
        let decoded_img = if req.jpeg_bytes.is_empty() {
            None
        } else {
            image::load_from_memory(&req.jpeg_bytes).ok()
        };

        let first_image_bytes: Vec<u8> = if let Some(ref img) = decoded_img {
            encode_swooplet_png(img, SWOOPLET_LOOK_BLOCKS, 1.0)?
        } else {
            req.jpeg_bytes.clone()
        };

        let prompt_safe = sanitize_swooplet_text(&req.prompt);
        let (action_prompt, media_slices): (String, Vec<&[u8]>) =
            build_action_prompt(&marker, &prompt_safe, &first_image_bytes, req.audio_wav.as_deref());

        tracing::debug!(
            model = %self.model,
            endpoint = %self.completion_url,
            img_bytes = first_image_bytes.len(),
            has_audio,
            close_up = self.close_up,
            mode = %req.mode,
            pointing_only = req.pointing_only,
            "dispatching swooplet turn"
        );

        let raw_output = match self.complete(&action_prompt, &media_slices, 96).await {
            Ok(out) => out,
            Err(ProviderError::HttpStatus { status, .. })
                if matches!(status, 400 | 422 | 500) && !media_slices.is_empty() =>
            {
                // llama-server rotates its random media_marker on restart; refresh `/props`
                // and retry once transparently.
                let fresh = self.resolve_media_marker(true).await;
                if fresh != marker {
                    marker = fresh;
                    let (retry_prompt, retry_media) = build_action_prompt(
                        &marker,
                        &prompt_safe,
                        &first_image_bytes,
                        req.audio_wav.as_deref(),
                    );
                    self.complete(&retry_prompt, &retry_media, 96).await?
                } else {
                    return Err(ProviderError::HttpStatus {
                        status,
                        body: "swooplet completion rejected media prompt".to_string(),
                    });
                }
            }
            Err(err) => return Err(err),
        };
        let mut parsed = parse_swooplet_dsl(&raw_output);

        // Two-pass close-up crop refinement for coordinate clicks / shows.
        if self.close_up
            && let Some(ref full_img) = decoded_img
            && let Some((step_idx, how, nx, ny)) = find_refinable_point(&parsed)
        {
            let (w, h) = full_img.dimensions();
            if let Some((crop_x, crop_y, cw, ch, crop_png)) =
                crop_close_up(full_img, nx, ny, SWOOPLET_CLOSE_BLOCKS, SWOOPLET_CLOSE_GROW)
            {
                let (close_prompt, close_media) =
                    build_action_prompt(&marker, &prompt_safe, &crop_png, req.audio_wav.as_deref());
                match self.complete(&close_prompt, &close_media, 48).await {
                    Ok(close_raw) => {
                        let close_steps = parse_swooplet_dsl(&close_raw);
                        if let Some((_, _, qx, qy)) = find_refinable_point(&close_steps) {
                            let refined_x =
                                ((crop_x as f64 + qx * cw as f64) / w as f64).clamp(0.0, 1.0);
                            let refined_y =
                                ((crop_y as f64 + qy * ch as f64) / h as f64).clamp(0.0, 1.0);
                            tracing::debug!(
                                first_x = %(nx * 1000.0).round(),
                                first_y = %(ny * 1000.0).round(),
                                refined_x = %(refined_x * 1000.0).round(),
                                refined_y = %(refined_y * 1000.0).round(),
                                how = ?how,
                                "swooplet close-up refined target"
                            );
                            parsed[step_idx] = SwoopletStep::Point {
                                how,
                                x_frac: refined_x,
                                y_frac: refined_y,
                            };
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            error = %err,
                            "swooplet close-up pass failed; keeping first-pass coordinates"
                        );
                    }
                }
            }
        }

        // Handle `tell` follow-up: ask Swooplet to answer a question about the screen.
        if parsed.iter().any(|s| matches!(s, SwoopletStep::Tell)) {
            let (tell_prompt, tell_media) =
                build_tell_prompt(&marker, &prompt_safe, &first_image_bytes, req.audio_wav.as_deref());
            let answer = self
                .complete(&tell_prompt, &tell_media, self.max_tokens.clamp(128, 512))
                .await?;
            return Ok(PlanResponse {
                answer,
                done: true,
                steps: Vec::new(),
                next_prompt: None,
                raw_content: Some(raw_output),
            });
        }

        // Handle `write` follow-up: draft longer text and type it (or show it in guide mode).
        if parsed.iter().any(|s| matches!(s, SwoopletStep::Write)) {
            let (write_prompt, write_media) =
                build_write_prompt(&marker, &prompt_safe, req.audio_wav.as_deref());
            let drafted = self
                .complete(&write_prompt, &write_media, self.max_tokens.clamp(200, 600))
                .await?;
            let overlay_only = req.pointing_only || req.mode == ExecutionMode::Guide;
            if drafted.is_empty() || overlay_only {
                return Ok(PlanResponse {
                    answer: drafted,
                    done: true,
                    steps: Vec::new(),
                    next_prompt: None,
                    raw_content: Some(raw_output),
                });
            }
            let steps = vec![ActionStep::Type {
                text: drafted.clone(),
            }];
            validate_batch_with_apps(&steps, req.mode, req.pointing_only, &req.extra_apps)?;
            let mut resp = PlanResponse {
                answer: format!("Typing drafted text ({} chars)", drafted.chars().count()),
                done: true,
                steps,
                next_prompt: None,
                raw_content: Some(raw_output),
            };
            history.suppress_duplicate_if_needed(&mut resp);
            return Ok(resp);
        }

        let mut response = translate_swooplet_steps(&parsed, &raw_output, req)?;
        if !response.steps.is_empty() {
            validate_batch_with_apps(
                &response.steps,
                req.mode,
                req.pointing_only,
                &req.extra_apps,
            )?;
        }
        history.suppress_duplicate_if_needed(&mut response);
        Ok(response)
    }

    fn label(&self) -> String {
        format!("swooplet({})", self.model)
    }

    fn expects_json(&self) -> bool {
        false
    }

    fn supports_direct_audio(&self) -> bool {
        true
    }
}

/// Sanitize user text identically to Swooplet's `words::safe`.
pub fn sanitize_swooplet_text(s: &str) -> String {
    s.trim().replace('<', "(").replace('|', "/")
}

fn build_action_prompt<'a>(
    marker: &str,
    safe_prompt: &str,
    image_bytes: &'a [u8],
    audio_wav: Option<&'a [u8]>,
) -> (String, Vec<&'a [u8]>) {
    let mut media: Vec<&'a [u8]> = Vec::new();
    let mut prompt = String::from(SWOOPLET_HEAD);
    if !image_bytes.is_empty() {
        prompt.push_str(marker);
        prompt.push('\n');
        media.push(image_bytes);
    }
    prompt.push_str(SWOOPLET_SAID);
    if safe_prompt.is_empty()
        && let Some(wav) = audio_wav
        && !wav.is_empty()
    {
        prompt.push_str(marker);
        media.push(wav);
    } else {
        prompt.push(' ');
        prompt.push_str(safe_prompt);
    }
    prompt.push_str(SWOOPLET_ANSWER);
    (prompt, media)
}

fn build_tell_prompt<'a>(
    marker: &str,
    safe_prompt: &str,
    image_bytes: &'a [u8],
    audio_wav: Option<&'a [u8]>,
) -> (String, Vec<&'a [u8]>) {
    let mut media: Vec<&'a [u8]> = Vec::new();
    let mut prompt = String::from("<|im_start|>user\n");
    if !image_bytes.is_empty() {
        prompt.push_str(marker);
        prompt.push('\n');
        media.push(image_bytes);
    }
    if safe_prompt.is_empty()
        && let Some(wav) = audio_wav
        && !wav.is_empty()
    {
        prompt.push_str(marker);
        media.push(wav);
    } else {
        prompt.push_str(safe_prompt);
    }
    prompt.push_str(SWOOPLET_ANSWER);
    (prompt, media)
}

fn build_write_prompt<'a>(
    marker: &str,
    safe_prompt: &str,
    audio_wav: Option<&'a [u8]>,
) -> (String, Vec<&'a [u8]>) {
    let mut media: Vec<&'a [u8]> = Vec::new();
    let mut prompt = format!("<|im_start|>system\n{SWOOPLET_WRITER}<|im_end|>\n<|im_start|>user\n");
    if safe_prompt.is_empty()
        && let Some(wav) = audio_wav
        && !wav.is_empty()
    {
        prompt.push_str(marker);
        media.push(wav);
    } else {
        prompt.push_str(safe_prompt);
    }
    prompt.push_str(SWOOPLET_ANSWER);
    (prompt, media)
}

/// Exact Swooplet 32×32 block dimension calculator (`words::fit`).
pub fn swooplet_fit(w: u32, h: u32, max_blocks: u32, grow: f64) -> (u32, u32) {
    let wf = (w.max(1)) as f64;
    let hf = (h.max(1)) as f64;
    let s = grow.min((max_blocks as f64 * 1024.0 / (wf * hf)).sqrt());
    let mut a = ((wf * s / 32.0).round_ties_even() as u32).max(2);
    let mut b = ((hf * s / 32.0).round_ties_even() as u32).max(2);
    while a * b > max_blocks {
        if (a as f64 / b as f64) > (wf / hf) {
            a = a.saturating_sub(1).max(1);
        } else {
            b = b.saturating_sub(1).max(1);
        }
    }
    while a * b < 64 {
        a += 1;
        b += 1;
    }
    (a * 32, b * 32)
}

fn encode_swooplet_png(
    img: &DynamicImage,
    max_blocks: u32,
    grow: f64,
) -> Result<Vec<u8>, ProviderError> {
    let (w, h) = img.dimensions();
    let (tw, th) = swooplet_fit(w, h, max_blocks, grow);
    let resized = img.resize_exact(tw, th, FilterType::Lanczos3).to_rgb8();
    let mut out = Vec::with_capacity((tw * th) as usize);
    let encoder = PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilterType::Sub);
    encoder
        .write_image(resized.as_raw(), tw, th, image::ExtendedColorType::Rgb8)
        .map_err(|e| ProviderError::InvalidResponse(format!("PNG encode failed: {e}")))?;
    Ok(out)
}

fn crop_close_up(
    full_img: &DynamicImage,
    x_frac: f64,
    y_frac: f64,
    blocks: u32,
    grow: f64,
) -> Option<(u32, u32, u32, u32, Vec<u8>)> {
    let (w, h) = full_img.dimensions();
    if w < 64 || h < 64 {
        return None;
    }
    let cw = ((SWOOPLET_CLOSE_PART * w as f64) as u32).clamp(64, w);
    let ch = ((SWOOPLET_CLOSE_PART * h as f64) as u32).clamp(64, h);
    let cx = ((x_frac * w as f64) - (cw as f64 / 2.0))
        .clamp(0.0, (w - cw) as f64) as u32;
    let cy = ((y_frac * h as f64) - (ch as f64 / 2.0))
        .clamp(0.0, (h - ch) as f64) as u32;
    let cropped = full_img.crop_imm(cx, cy, cw, ch);
    let png = encode_swooplet_png(&cropped, blocks, grow).ok()?;
    Some((cx, cy, cw, ch, png))
}

fn strip_think_tags(raw: &str) -> String {
    let mut out = raw.to_string();
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(start) = lower.find("<think>") else {
            break;
        };
        if let Some(rel_end) = lower[start + 7..].find("</think>") {
            let end = start + 7 + rel_end + 8;
            out.replace_range(start..end, "");
        } else {
            out.truncate(start);
            break;
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwoopletClickKind {
    Click,
    Double,
    Right,
    Show,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SwoopletStep {
    Point {
        how: SwoopletClickKind,
        x_frac: f64,
        y_frac: f64,
    },
    Drag {
        x1_frac: f64,
        y1_frac: f64,
        x2_frac: f64,
        y2_frac: f64,
    },
    Scroll {
        direction: String,
        amount: u32,
    },
    Type(String),
    Key {
        name: String,
        count: u32,
    },
    Window(String),
    Open(String),
    Risk(String),
    Next(String),
    Write,
    Tell,
    Look,
    Wait,
    Unknown(String),
}

fn parse_three_digits(s: &str) -> Option<u32> {
    if s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

fn frac_from_thousandths(n: u32) -> f64 {
    ((n as f64 + 0.5) / 1000.0).clamp(0.0, 1.0)
}

/// Parses Swooplet's line-oriented action DSL into typed [`SwoopletStep`]s.
pub fn parse_swooplet_dsl(raw: &str) -> Vec<SwoopletStep> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .take(24)
        .map(parse_swooplet_line)
        .collect()
}

pub fn parse_swooplet_line(line: &str) -> SwoopletStep {
    let l = line.trim();
    let (verb, rest) = l.split_once(' ').unwrap_or((l, ""));
    let rest = rest.trim();
    let parts: Vec<&str> = rest.split_whitespace().collect();

    let click_kind = match verb {
        "click" => Some(SwoopletClickKind::Click),
        "double" => Some(SwoopletClickKind::Double),
        "right" => Some(SwoopletClickKind::Right),
        "show" => Some(SwoopletClickKind::Show),
        _ => None,
    };
    if let Some(how) = click_kind {
        if let [sx, sy] = parts.as_slice()
            && let (Some(x), Some(y)) = (parse_three_digits(sx), parse_three_digits(sy))
        {
            return SwoopletStep::Point {
                how,
                x_frac: frac_from_thousandths(x),
                y_frac: frac_from_thousandths(y),
            };
        }
        return SwoopletStep::Unknown(l.to_string());
    }

    match verb {
        "drag" => {
            if let [a, b, c, d] = parts.as_slice()
                && let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                    parse_three_digits(a),
                    parse_three_digits(b),
                    parse_three_digits(c),
                    parse_three_digits(d),
                )
            {
                return SwoopletStep::Drag {
                    x1_frac: frac_from_thousandths(x1),
                    y1_frac: frac_from_thousandths(y1),
                    x2_frac: frac_from_thousandths(x2),
                    y2_frac: frac_from_thousandths(y2),
                };
            }
            SwoopletStep::Unknown(l.to_string())
        }
        "scroll" => match parts.as_slice() {
            [dir @ ("top" | "bottom")] => SwoopletStep::Scroll {
                direction: (*dir).to_string(),
                amount: 0,
            },
            [dir @ ("up" | "down" | "left" | "right")] => SwoopletStep::Scroll {
                direction: (*dir).to_string(),
                amount: 5,
            },
            [dir @ ("up" | "down" | "left" | "right"), n] => match n.parse::<u32>() {
                Ok(cnt) => SwoopletStep::Scroll {
                    direction: (*dir).to_string(),
                    amount: cnt.clamp(1, 25),
                },
                Err(_) => SwoopletStep::Unknown(l.to_string()),
            },
            _ => SwoopletStep::Unknown(l.to_string()),
        },
        "type" if !rest.is_empty() => SwoopletStep::Type(rest.to_string()),
        "key" => match parts.as_slice() {
            [k] => SwoopletStep::Key {
                name: k.to_ascii_lowercase(),
                count: 1,
            },
            [k, n] => match n.parse::<u32>() {
                Ok(cnt) => SwoopletStep::Key {
                    name: k.to_ascii_lowercase(),
                    count: cnt.clamp(1, MAX_BATCH_STEPS as u32),
                },
                Err(_) => SwoopletStep::Unknown(l.to_string()),
            },
            _ => SwoopletStep::Unknown(l.to_string()),
        },
        "window"
            if matches!(
                rest,
                "left" | "right" | "full" | "minimize" | "close" | "next"
            ) =>
        {
            SwoopletStep::Window(rest.to_string())
        }
        "open" if !rest.is_empty() => SwoopletStep::Open(rest.to_string()),
        "risk" => SwoopletStep::Risk(rest.to_string()),
        "next" if !rest.is_empty() => SwoopletStep::Next(rest.to_string()),
        "write" if rest.is_empty() => SwoopletStep::Write,
        "tell" if rest.is_empty() => SwoopletStep::Tell,
        "look" if rest.is_empty() => SwoopletStep::Look,
        "wait" if rest.is_empty() => SwoopletStep::Wait,
        _ => SwoopletStep::Unknown(l.to_string()),
    }
}

fn find_refinable_point(steps: &[SwoopletStep]) -> Option<(usize, SwoopletClickKind, f64, f64)> {
    let mut found = None;
    for (idx, step) in steps.iter().enumerate() {
        if let SwoopletStep::Point {
            how,
            x_frac,
            y_frac,
        } = *step
        {
            if found.is_some() {
                // Multi-point sequence; skip close-up ambiguity.
                return None;
            }
            found = Some((idx, how, x_frac, y_frac));
        }
    }
    found
}

/// Maps Swooplet semantic key names into Linux/Wayland `vm-hypr` key chords.
pub fn map_swooplet_key(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "copy" => "ctrl+c",
        "paste" => "ctrl+v",
        "cut" => "ctrl+x",
        "undo" => "ctrl+z",
        "redo" => "ctrl+y",
        "save" => "ctrl+s",
        "selectall" => "ctrl+a",
        "find" => "ctrl+f",
        "newtab" => "ctrl+t",
        "address" => "ctrl+l",
        "closetab" => "ctrl+w",
        "tab1" => "ctrl+1",
        "tab2" => "ctrl+2",
        "tab3" => "ctrl+3",
        "tab4" => "ctrl+4",
        "tab5" => "ctrl+5",
        "tab6" => "ctrl+6",
        "tab7" => "ctrl+7",
        "tab8" => "ctrl+8",
        "tab9" => "ctrl+9",
        "back" => "alt+left",
        "forward" => "alt+right",
        "reload" | "refresh" => "ctrl+r",
        "bold" => "ctrl+b",
        "italic" => "ctrl+i",
        "zoomin" => "ctrl+plus",
        "zoomout" => "ctrl+minus",
        "zoomreset" => "ctrl+0",
        "enter" | "return" => "return",
        "escape" | "esc" => "escape",
        "tab" => "tab",
        "space" => "space",
        "backspace" => "backspace",
        "delete" | "del" => "delete",
        "up" => "up",
        "down" => "down",
        "left" => "left",
        "right" => "right",
        "home" => "home",
        "end" => "end",
        "pageup" | "pgup" => "pageup",
        "pagedown" | "pgdn" => "pagedown",
        _ => {
            // Normalize macOS-style `cmd+` or `command+` emitted by the model to Linux `ctrl+`.
            if let Some(rest) = lower
                .strip_prefix("cmd+")
                .or_else(|| lower.strip_prefix("command+"))
            {
                return format!("ctrl+{rest}");
            }
            return lower;
        }
    };
    mapped.to_string()
}

fn short_target_label(prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return "Target".to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    let prefixes = [
        "where is ",
        "where's ",
        "point to ",
        "point at ",
        "show me ",
        "show ",
        "highlight ",
        "find ",
        "click on ",
        "click ",
    ];
    let stripped = prefixes
        .iter()
        .find_map(|p| lower.strip_prefix(p).map(|_| &trimmed[p.len()..]))
        .unwrap_or(trimmed)
        .trim()
        .trim_matches(|c: char| matches!(c, '?' | '.' | '!' | '"'));
    let label = if stripped.is_empty() {
        "Target"
    } else {
        stripped
    };
    label.chars().take(48).collect()
}

fn translate_swooplet_steps(
    parsed: &[SwoopletStep],
    raw_output: &str,
    req: &PlanRequest,
) -> Result<PlanResponse, ProviderError> {
    let overlay_only = req.pointing_only || req.mode == ExecutionMode::Guide;
    let mut actions: Vec<ActionStep> = Vec::new();
    let mut next_prompt: Option<String> = None;
    let mut risk_notes: Vec<String> = Vec::new();
    let mut unknown_lines: Vec<String> = Vec::new();
    let mut saw_wait = false;

    let push_capped = |out: &mut Vec<ActionStep>, step: ActionStep| {
        if out.len() < MAX_BATCH_STEPS {
            out.push(step);
        }
    };

    for step in parsed {
        match step {
            SwoopletStep::Point {
                how,
                x_frac,
                y_frac,
            } => {
                let x = (x_frac * 1000.0).clamp(0.0, 1000.0);
                let y = (y_frac * 1000.0).clamp(0.0, 1000.0);
                if overlay_only || *how == SwoopletClickKind::Show {
                    push_capped(
                        &mut actions,
                        ActionStep::Label {
                            text: short_target_label(&req.prompt),
                            x,
                            y,
                        },
                    );
                } else {
                    let act = match how {
                        SwoopletClickKind::Click => ActionStep::Click {
                            x: Some(x),
                            y: Some(y),
                        },
                        SwoopletClickKind::Double => ActionStep::DoubleClick {
                            x: Some(x),
                            y: Some(y),
                        },
                        SwoopletClickKind::Right => ActionStep::RightClick {
                            x: Some(x),
                            y: Some(y),
                        },
                        SwoopletClickKind::Show => unreachable!(),
                    };
                    push_capped(&mut actions, act);
                }
            }
            SwoopletStep::Drag {
                x1_frac,
                y1_frac,
                x2_frac,
                y2_frac,
            } => {
                let x1 = (x1_frac * 1000.0).clamp(0.0, 1000.0);
                let y1 = (y1_frac * 1000.0).clamp(0.0, 1000.0);
                let x2 = (x2_frac * 1000.0).clamp(0.0, 1000.0);
                let y2 = (y2_frac * 1000.0).clamp(0.0, 1000.0);
                if overlay_only {
                    push_capped(&mut actions, ActionStep::Line { x1, y1, x2, y2 });
                } else {
                    push_capped(&mut actions, ActionStep::Drag { x1, y1, x2, y2 });
                }
            }
            SwoopletStep::Scroll { direction, amount } => {
                if overlay_only {
                    continue;
                }
                match direction.as_str() {
                    "top" => push_capped(
                        &mut actions,
                        ActionStep::Press {
                            keys: "ctrl+home".to_string(),
                        },
                    ),
                    "bottom" => push_capped(
                        &mut actions,
                        ActionStep::Press {
                            keys: "ctrl+end".to_string(),
                        },
                    ),
                    "up" => push_capped(
                        &mut actions,
                        ActionStep::Scroll {
                            dx: 0,
                            dy: ((*amount).max(1) as i32 * 120).min(3_000),
                        },
                    ),
                    "down" => push_capped(
                        &mut actions,
                        ActionStep::Scroll {
                            dx: 0,
                            dy: -(((*amount).max(1) as i32 * 120).min(3_000)),
                        },
                    ),
                    "right" => push_capped(
                        &mut actions,
                        ActionStep::Scroll {
                            dx: ((*amount).max(1) as i32 * 120).min(3_000),
                            dy: 0,
                        },
                    ),
                    "left" => push_capped(
                        &mut actions,
                        ActionStep::Scroll {
                            dx: -(((*amount).max(1) as i32 * 120).min(3_000)),
                            dy: 0,
                        },
                    ),
                    _ => {}
                }
            }
            SwoopletStep::Type(text) => {
                if !overlay_only {
                    push_capped(&mut actions, ActionStep::Type { text: text.clone() });
                }
            }
            SwoopletStep::Key { name, count } => {
                if !overlay_only {
                    let chord = map_swooplet_key(name);
                    for _ in 0..(*count).clamp(1, MAX_BATCH_STEPS as u32) {
                        push_capped(&mut actions, ActionStep::Press { keys: chord.clone() });
                    }
                }
            }
            SwoopletStep::Window(op) => {
                if overlay_only {
                    continue;
                }
                match op.as_str() {
                    "full" => push_capped(
                        &mut actions,
                        ActionStep::WindowOp {
                            op: WindowOperation::Fullscreen,
                        },
                    ),
                    "close" => push_capped(
                        &mut actions,
                        ActionStep::WindowOp {
                            op: WindowOperation::Close,
                        },
                    ),
                    "next" => push_capped(
                        &mut actions,
                        ActionStep::WindowOp {
                            op: WindowOperation::FocusLast,
                        },
                    ),
                    "left" => push_capped(
                        &mut actions,
                        ActionStep::Press {
                            keys: "super+left".to_string(),
                        },
                    ),
                    "right" => push_capped(
                        &mut actions,
                        ActionStep::Press {
                            keys: "super+right".to_string(),
                        },
                    ),
                    _ => {}
                }
            }
            SwoopletStep::Open(target) => {
                if !overlay_only
                    && let Some(resolved) = resolve_open_target(target, &req.extra_apps)
                {
                    push_capped(&mut actions, ActionStep::Open { target: resolved });
                }
            }
            SwoopletStep::Risk(note) => {
                if !note.is_empty() {
                    risk_notes.push(note.clone());
                }
            }
            SwoopletStep::Next(rest) => {
                next_prompt = Some(rest.clone());
            }
            SwoopletStep::Wait => {
                saw_wait = true;
            }
            SwoopletStep::Write | SwoopletStep::Tell | SwoopletStep::Look => {}
            SwoopletStep::Unknown(line) => {
                unknown_lines.push(line.clone());
            }
        }
    }

    let mut answer = if !actions.is_empty() {
        let summary = actions
            .iter()
            .map(ActionStep::short_description)
            .collect::<Vec<_>>()
            .join(", ");
        if risk_notes.is_empty() {
            format!("Swooplet: {summary}")
        } else {
            format!("Swooplet [risk: {}]: {summary}", risk_notes.join(", "))
        }
    } else if saw_wait {
        "Waiting (command incomplete or no action needed).".to_string()
    } else if !unknown_lines.is_empty() {
        unknown_lines.join("\n")
    } else {
        raw_output.trim().to_string()
    };

    if let Some(ref next) = next_prompt {
        if !answer.is_empty() {
            answer.push_str(&format!(" (next: {next})"));
        } else {
            answer = format!("Next: {next}");
        }
    }

    let done = next_prompt.is_none() || actions.is_empty() || overlay_only;
    Ok(PlanResponse {
        answer,
        done,
        steps: actions,
        next_prompt,
        raw_content: Some(raw_output.to_string()),
    })
}

fn resolve_open_target(raw: &str, extra_apps: &BTreeMap<String, Vec<String>>) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase();
    if is_allowlisted_open_target_with_extras(&norm, extra_apps) {
        return Some(norm);
    }
    let alias = match norm.as_str() {
        "firefox" | "brave" | "safari" | "edge" | "web browser" => Some("browser"),
        "file manager" | "nautilus" | "finder" => Some("files"),
        "calc" | "gnome calculator" => Some("calculator"),
        "console" | "kitty" | "alacritty" | "ghostty" => Some("terminal"),
        _ => None,
    };
    alias.map(ToString::to_string)
}
