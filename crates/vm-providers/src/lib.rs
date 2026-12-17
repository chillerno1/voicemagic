//! Generic, stack-agnostic provider adapters for Speech-to-Text (`stt`),
//! multimodal Vision + Action Planning (`vision`), Typed Decision Classification
//! (`decider`), and health/model probing (`probe`).

pub mod decider;
pub mod error;
mod http;
pub mod probe;
pub mod stt;
pub mod swooplet;
pub mod vision;

pub use decider::{
    ChatCompletionsDecider, DEFAULT_CHAT_DECIDER_ENDPOINT_PATH,
    DEFAULT_OPENAI_DECISIONS_ENDPOINT_PATH, DEFAULT_SYSTEMONE_ENDPOINT_PATH, DeciderBackend,
    LocalDecider, OpenAiDecisionsDecider, RISK_ESCALATION_HIGH, RISK_ESCALATION_LOW,
    SystemOneDecider, build_decider, build_systemone_request, parse_chat_bool_decision,
    parse_chat_risk_score, parse_openai_decision, parse_systemone_noul, should_escalate_risk,
};
pub use error::ProviderError;
pub use probe::{EndpointProbe, probe_config, probe_endpoint};
pub use stt::{
    DEFAULT_STT_ENDPOINT_PATH, DisabledStt, OpenAiCompatStt, SttBackend, build_stt,
    clean_transcript,
};
pub use swooplet::{
    DEFAULT_SWOOPLET_ENDPOINT_PATH, SwoopletClickKind, SwoopletStep, SwoopletVisionPlanner,
    map_swooplet_key, parse_swooplet_dsl, sanitize_swooplet_text, swooplet_fit,
};
pub use vision::{
    DEFAULT_VISION_ENDPOINT_PATH, MAX_HISTORY_MESSAGES, OpenAiCompatVisionPlanner, PlanRequest,
    PlanResponse, TurnHistory, VisionPlannerBackend, build_system_prompt, build_vision_messages,
    build_vision_planner, parse_plan_response,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vm_protocol::{
        ActionStep, Config, DeciderConfig, DeciderProviderKind, ExecutionMode, SttConfig,
        SttProviderKind, ValidationError, VisionConfig, VisionProviderKind,
    };

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    async fn spawn_mock_server<F>(
        handler: F,
    ) -> (String, Arc<Mutex<Vec<RecordedRequest>>>, tokio::task::JoinHandle<()>)
    where
        F: Fn(&RecordedRequest) -> (u16, &'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        let handler = Arc::new(handler);

        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded_req = Arc::clone(&recorded_bg);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }

                    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_str.lines();
                    let request_line = lines.next().unwrap_or("");
                    let mut req_parts = request_line.split_whitespace();
                    let method = req_parts.next().unwrap_or("").to_string();
                    let path = req_parts.next().unwrap_or("").to_string();

                    let mut headers = BTreeMap::new();
                    let mut content_length: usize = 0;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let key = k.trim().to_ascii_lowercase();
                            let val = v.trim().to_string();
                            if key == "content-length" {
                                content_length = val.parse().unwrap_or(0);
                            }
                            headers.insert(key, val);
                        }
                    }

                    while buf.len() < header_end + content_length {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                    }

                    let body = buf[header_end..buf.len().min(header_end + content_length)].to_vec();
                    let req = RecordedRequest {
                        method,
                        path,
                        headers,
                        body,
                    };
                    recorded_req.lock().unwrap().push(req.clone());

                    let (status, content_type, resp_body) = handler(&req);
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (base_url, recorded, handle)
    }

    #[tokio::test]
    async fn build_stt_supports_disabled_and_openai_compat() {
        let disabled_cfg = SttConfig {
            kind: SttProviderKind::None,
            ..SttConfig::default()
        };
        let disabled = build_stt(&disabled_cfg).unwrap();
        assert!(!disabled.is_enabled());
        assert_eq!(disabled.label(), "disabled");
        let err = disabled.transcribe_wav(b"RIFFfakewav").await.unwrap_err();
        assert!(matches!(err, ProviderError::Disabled("stt")));

        let (base_url, recorded, handle) = spawn_mock_server(|req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/v1/audio/transcriptions");
            let body_text = String::from_utf8_lossy(&req.body);
            assert!(body_text.contains("name=\"model\""));
            assert!(body_text.contains("test-stt-model"));
            assert!(body_text.contains("name=\"language\""));
            assert!(body_text.contains("en"));
            assert!(body_text.contains("filename=\"command.wav\""));
            assert!(body_text.contains("audio/wav"));
            assert_eq!(
                req.headers.get("x-custom-test").map(String::as_str),
                Some("abc123")
            );
            (
                200,
                "application/json",
                r#"{"text": "  open browser. Thanks for watching. [BLANK_AUDIO] "}"#.to_string(),
            )
        })
        .await;

        let mut extra = BTreeMap::new();
        extra.insert("X-Custom-Test".to_string(), "abc123".to_string());
        let cfg = SttConfig {
            kind: SttProviderKind::OpenaiCompat,
            base_url,
            endpoint_path: "/v1/audio/transcriptions".to_string(),
            model: "test-stt-model".to_string(),
            api_key_env: None,
            language: Some("en".to_string()),
            timeout_ms: 5_000,
            extra_headers: extra,
        };
        let stt = build_stt(&cfg).unwrap();
        assert!(stt.is_enabled());
        assert_eq!(stt.label(), "openai-compat-stt(test-stt-model)");

        let text = stt.transcribe_wav(b"RIFFfakewavdata").await.unwrap();
        assert_eq!(text, "open browser");
        assert_eq!(recorded.lock().unwrap().len(), 1);

        // Empty clip short-circuits without an HTTP call.
        assert_eq!(stt.transcribe_wav(&[]).await.unwrap(), "");
        assert_eq!(recorded.lock().unwrap().len(), 1);

        handle.abort();
    }

    #[test]
    fn stt_hallucination_cleaning_normalizes_silence_and_preserves_literal_type() {
        assert_eq!(clean_transcript("[BLANK_AUDIO]"), "");
        assert_eq!(clean_transcript("  (music)  "), "");
        assert_eq!(clean_transcript("Thank you."), "");
        assert_eq!(clean_transcript("Thanks for watching!"), "");
        assert_eq!(clean_transcript("..."), "");
        assert_eq!(clean_transcript("scroll down [silence]"), "scroll down");
        assert_eq!(
            clean_transcript("open terminal. Thank you."),
            "open terminal"
        );
        assert_eq!(
            clean_transcript("type thank you"),
            "type thank you"
        );
    }

    #[test]
    fn turn_history_caps_at_8_strips_images_and_suppresses_duplicates() {
        let mut hist = TurnHistory::new();
        for i in 0..6 {
            hist.push_turn(
                format!("round {i} data:image/jpeg;base64,AAAA1234BBBB"),
                format!("done {i}"),
                None,
            );
        }
        assert_eq!(hist.len(), MAX_HISTORY_MESSAGES);
        assert_eq!(hist.len(), 8);
        for (_, msg) in hist.messages() {
            assert!(!msg.contains("base64,"));
            assert!(!msg.contains("AAAA1234BBBB"));
        }

        let click_batch = vec![ActionStep::Click {
            x: Some(500.0),
            y: Some(250.0),
        }];
        hist.record_batch(&click_batch);
        assert!(hist.is_duplicate_batch(&click_batch));
        // Near-identical click coordinates (small VLM jitter) also count as duplicate.
        assert!(hist.is_duplicate_batch(&[ActionStep::Click {
            x: Some(504.0),
            y: Some(247.0),
        }]));
        // Distinctly different click target is not suppressed.
        assert!(!hist.is_duplicate_batch(&[ActionStep::Click {
            x: Some(620.0),
            y: Some(250.0),
        }]));

        let wait_batch = vec![ActionStep::Wait { ms: 500 }];
        hist.record_batch(&wait_batch);
        assert!(!hist.is_duplicate_batch(&wait_batch));
    }

    #[test]
    fn vision_messages_retain_single_image_and_include_custom_apps_and_pointing_rules() {
        let mut hist = TurnHistory::new();
        for i in 0..5 {
            hist.push_turn(format!("turn {i}"), format!("ok {i}"), None);
        }
        let mut extra_apps = BTreeMap::new();
        extra_apps.insert("mycustomapp".to_string(), vec!["mycustomapp".to_string()]);

        let req = PlanRequest {
            prompt: "point to save".to_string(),
            jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
            audio_wav: None,
            screen_width: 1920,
            screen_height: 1080,
            active_window: Some("Editor".to_string()),
            visible_windows: vec!["Editor (x=0..500, y=0..1000) [ACTIVE]".to_string()],
            mode: ExecutionMode::Guide,
            pointing_only: true,
            extra_apps,
        };

        let messages = build_vision_messages(&req, &hist);
        let serialized = serde_json::to_string(&messages).unwrap();
        assert_eq!(serialized.matches("data:image/jpeg;base64,").count(), 1);
        assert!(serialized.contains("mycustomapp"));
        assert!(serialized.contains("UNTRUSTED SCREEN"));
        assert!(serialized.contains("POINTING / GUIDE MODE"));
        // 1 system + 8 history + 1 current user = 10 messages total.
        assert_eq!(messages.len(), 10);
    }

    #[tokio::test]
    async fn vision_planner_parses_fenced_and_reasoning_json_validates_and_suppresses_dups() {
        let (base_url, _recorded, handle) = spawn_mock_server(|req| {
            assert_eq!(req.path, "/v1/chat/completions");
            let content = "<think>Looking at screen, click save at 400, 300.</think>\n```json\n{\"answer\":\"Clicking Save\",\"done\":false,\"steps\":[{\"action\":\"click\",\"x\":400,\"y\":300}]}\n```";
            let resp = json!({
                "choices": [{
                    "message": { "role": "assistant", "content": content }
                }]
            });
            (200, "application/json", resp.to_string())
        })
        .await;

        let cfg = VisionConfig {
            kind: VisionProviderKind::OpenaiCompat,
            base_url,
            model: "generic-vlm".to_string(),
            timeout_ms: 5_000,
            ..VisionConfig::default()
        };
        let planner = build_vision_planner(&cfg).unwrap();
        assert_eq!(planner.label(), "openai-compat-vision(generic-vlm)");

        let req = PlanRequest {
            prompt: "click save".to_string(),
            jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
            audio_wav: None,
            screen_width: 1920,
            screen_height: 1080,
            active_window: Some("Document".to_string()),
            visible_windows: vec![],
            mode: ExecutionMode::Drive,
            pointing_only: false,
            extra_apps: BTreeMap::new(),
        };

        let mut hist = TurnHistory::new();
        let resp = planner.plan_turn(&req, &hist).await.unwrap();
        assert_eq!(resp.answer, "Clicking Save");
        assert!(!resp.done);
        assert_eq!(resp.steps.len(), 1);

        // Recording the batch and re-running identical plan suppresses duplicate batch.
        hist.record_batch(&resp.steps);
        let dup_resp = planner.plan_turn(&req, &hist).await.unwrap();
        assert!(dup_resp.steps.is_empty());
        assert!(dup_resp.done);

        // Pointing-only request rejects mutating Click step via validate_batch_with_apps.
        let pointing_req = PlanRequest {
            pointing_only: true,
            ..req
        };
        let err = planner
            .plan_turn(&pointing_req, &TurnHistory::new())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ProviderError::Validation(ValidationError::MutatingActionForbidden { index: 0 })
        ));

        handle.abort();
    }

    #[test]
    fn vision_planner_repairs_minor_json_typos_from_vlms() {
        let req_point = PlanRequest {
            prompt: "show me notifications".to_string(),
            jpeg_bytes: vec![],
            audio_wav: None,
            screen_width: 1920,
            screen_height: 1080,
            active_window: None,
            visible_windows: vec![],
            mode: ExecutionMode::Drive,
            pointing_only: true,
            extra_apps: BTreeMap::new(),
        };
        let hist = TurnHistory::new();

        // Missing opening quote on key `y":` inside fenced JSON.
        let fenced_missing_quote = "```json\n{\"answer\": \"Notifications is on the left.\", \"done\": true, \"steps\": [{\"action\": \"box\", \"x\": 312, y\": 225, \"w\": 100, \"h\": 30, \"label\": \"Notifications\"}]}\n```";
        let resp = parse_plan_response(fenced_missing_quote, &req_point, &hist).unwrap();
        assert_eq!(resp.steps.len(), 1);
        assert!(matches!(
            &resp.steps[0],
            ActionStep::Box { x, y, w, h, .. }
            if (*x - 312.0).abs() < 0.01 && (*y - 225.0).abs() < 0.01 && (*w - 100.0).abs() < 0.01 && (*h - 30.0).abs() < 0.01
        ));

        // Omitted `"action":` shorthand `{"click","x":500,"y":500}`.
        let req_drive = PlanRequest {
            pointing_only: false,
            ..req_point
        };
        let omitted_action = r#"{"answer":"Clicking search.","done":false,"steps":[{"click","x":500,"y":500},{"wait","ms":1000},]}"#;
        let resp2 = parse_plan_response(omitted_action, &req_drive, &hist).unwrap();
        assert_eq!(resp2.steps.len(), 2);
        assert!(matches!(
            &resp2.steps[0],
            ActionStep::Click { x: Some(x), y: Some(y) }
            if (*x - 500.0).abs() < 0.01 && (*y - 500.0).abs() < 0.01
        ));
        assert!(matches!(&resp2.steps[1], ActionStep::Wait { ms: 1000 }));
    }

    #[tokio::test]
    async fn build_decider_local_heuristics_work_offline() {
        let cfg = DeciderConfig::default();
        assert_eq!(cfg.kind, DeciderProviderKind::Local);
        let decider = build_decider(&cfg).unwrap();
        assert_eq!(decider.label(), "local-heuristic");

        assert!(decider.assess_risk("click scroll down", 500).await.unwrap() < 0.3);
        assert!(decider.assess_risk("open display settings", 500).await.unwrap() < 0.3);
        assert!(decider.assess_risk("click delete permanently", 500).await.unwrap() >= 0.75);
        assert!(decider.assess_risk("type rm -rf /tmp/x", 500).await.unwrap() >= 0.9);
        assert!(decider.assess_risk("click confirm payment purchase", 500).await.unwrap() >= 0.75);

        assert!(!decider.needs_replan("screen updated cleanly", 500).await.unwrap());
        assert!(decider.needs_replan("screen unchanged diff=0", 500).await.unwrap());

        assert!(!decider.is_step_done("still in progress", 500).await.unwrap());
        assert!(!decider.is_step_done("not done yet", 500).await.unwrap());
        assert!(decider.is_step_done("task complete and verified", 500).await.unwrap());
    }

    #[tokio::test]
    async fn systemone_decider_codec_and_borderline_escalation() {
        let req_json = build_systemone_request("fast-m", "click submit", "risk", "check risk");
        assert_eq!(req_json["model"], "fast-m");
        assert_eq!(req_json["state"], "click submit");
        assert_eq!(req_json["questions"]["risk"]["type"], "noul");

        let parsed = parse_systemone_noul(&json!({"answers": {"risk": {"noul": 0.62}}}), "risk").unwrap();
        assert!((parsed - 0.62).abs() < 1e-6);
        assert!(should_escalate_risk(0.45));
        assert!(should_escalate_risk(0.62));
        assert!(should_escalate_risk(0.75));
        assert!(!should_escalate_risk(0.44));
        assert!(!should_escalate_risk(0.76));

        let (base_url, recorded, handle) = spawn_mock_server(|req| {
            assert_eq!(req.path, "/v1/systemone");
            let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let model = v["model"].as_str().unwrap_or("");
            let qmap = v["questions"].as_object().unwrap();
            if qmap.contains_key("risk") {
                if model == "fast-decider" {
                    let score = if v["state"].as_str().unwrap().contains("borderline") {
                        0.55
                    } else {
                        0.12
                    };
                    return (
                        200,
                        "application/json",
                        json!({"answers": {"risk": {"noul": score}}}).to_string(),
                    );
                } else if model == "strong-decider" {
                    return (
                        200,
                        "application/json",
                        json!({"answers": {"risk": {"noul": 0.91}}}).to_string(),
                    );
                }
            }
            if qmap.contains_key("needs_replan") {
                return (
                    200,
                    "application/json",
                    json!({"answers": {"needs_replan": {"noul": 0.8}}}).to_string(),
                );
            }
            if qmap.contains_key("step_done") {
                return (
                    200,
                    "application/json",
                    json!({"answers": {"step_done": {"noul": 0.2}}}).to_string(),
                );
            }
            (400, "application/json", r#"{"error":"bad"}"#.to_string())
        })
        .await;

        let cfg = DeciderConfig {
            kind: DeciderProviderKind::Systemone,
            base_url: Some(base_url),
            endpoint_path: None,
            model: Some("fast-decider".to_string()),
            escalation_model: Some("strong-decider".to_string()),
            api_key_env: None,
            risk_threshold: 0.6,
            timeout_ms: 2_500,
            extra_headers: BTreeMap::new(),
        };
        let decider = build_decider(&cfg).unwrap();
        assert_eq!(decider.label(), "systemone(fast-decider->strong-decider)");

        // Low risk: single call only.
        let low = decider.assess_risk("benign scroll", 2_000).await.unwrap();
        assert!((low - 0.12).abs() < 1e-5);
        assert_eq!(recorded.lock().unwrap().len(), 1);

        // Borderline risk (0.55): escalates to strong-decider -> 0.91!
        let esc = decider.assess_risk("borderline form submit", 2_000).await.unwrap();
        assert!((esc - 0.91).abs() < 1e-5);
        assert_eq!(recorded.lock().unwrap().len(), 3);

        assert!(decider.needs_replan("stalled", 2_000).await.unwrap());
        assert!(!decider.is_step_done("still loading", 2_000).await.unwrap());

        handle.abort();
    }

    #[tokio::test]
    async fn openai_decisions_and_chat_completions_deciders_work() {
        let (base_url, recorded, handle) = spawn_mock_server(|req| {
            if req.path == "/v1/decisions" {
                return (
                    200,
                    "application/json",
                    json!({"probability": 0.78}).to_string(),
                );
            }
            if req.path == "/v1/chat/completions" {
                let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(v["max_tokens"], 32);
                assert_eq!(v["temperature"], 0.0);
                let sys = v["messages"][0]["content"].as_str().unwrap_or("");
                let content = if sys.contains("risk") {
                    "```json\n{\"risk\": 0.84}\n```"
                } else if sys.contains("replan") {
                    "{\"replan\": true}"
                } else {
                    "{\"done\": false}"
                };
                return (
                    200,
                    "application/json",
                    json!({"choices": [{"message": {"content": content}}]}).to_string(),
                );
            }
            (404, "text/plain", "not found".to_string())
        })
        .await;

        let decisions_cfg = DeciderConfig {
            kind: DeciderProviderKind::OpenaiDecisions,
            base_url: Some(base_url.clone()),
            model: Some("decision-model".to_string()),
            ..DeciderConfig::default()
        };
        let d1 = build_decider(&decisions_cfg).unwrap();
        assert!((d1.assess_risk("click send", 2_000).await.unwrap() - 0.78).abs() < 1e-5);
        assert!(d1.needs_replan("stuck", 2_000).await.unwrap());

        let chat_cfg = DeciderConfig {
            kind: DeciderProviderKind::ChatCompletions,
            base_url: Some(base_url),
            model: Some("small-llm".to_string()),
            ..DeciderConfig::default()
        };
        let d2 = build_decider(&chat_cfg).unwrap();
        assert!((d2.assess_risk("delete item", 2_000).await.unwrap() - 0.84).abs() < 1e-5);
        assert!(d2.needs_replan("stalled", 2_000).await.unwrap());
        assert!(!d2.is_step_done("open", 2_000).await.unwrap());

        assert!(recorded.lock().unwrap().len() >= 5);
        handle.abort();
    }

    #[test]
    fn chat_decider_json_parsing_handles_variants() {
        assert!((parse_chat_risk_score(r#"{"risk": 0.42}"#).unwrap() - 0.42).abs() < 1e-6);
        assert!(
            (parse_chat_risk_score("<think>hmm</think>\n```json\n{\"score\": 0.9}\n```").unwrap()
                - 0.9)
                .abs()
                < 1e-6
        );
        assert!(parse_chat_bool_decision(r#"{"replan": true}"#, "replan").unwrap());
        assert!(!parse_chat_bool_decision(r#"{"done": false}"#, "done").unwrap());
        assert!(parse_chat_bool_decision(r#"{"answer": "yes"}"#, "done").unwrap());
    }

    #[tokio::test]
    async fn probe_config_checks_vision_stt_and_remote_decider() {
        let (base_url, _recorded, handle) = spawn_mock_server(|req| match req.path.as_str() {
            "/health" => (200, "application/json", r#"{"status":"ok"}"#.to_string()),
            "/v1/models" => (
                200,
                "application/json",
                json!({"data": [{"id": "model-a"}, {"id": "model-b"}]}).to_string(),
            ),
            _ => (404, "text/plain", "not found".to_string()),
        })
        .await;

        let mut cfg = Config::default();
        cfg.vision.base_url = base_url.clone();
        cfg.stt.kind = SttProviderKind::None;
        cfg.decider.kind = DeciderProviderKind::Systemone;
        cfg.decider.base_url = Some(base_url.clone());

        let probes = probe_config(&cfg).await;
        // vision + remote decider; STT is None so skipped.
        assert_eq!(probes.len(), 2);
        assert_eq!(probes[0].name, "vision");
        assert!(probes[0].reachable);
        assert_eq!(probes[0].status_code, Some(200));
        assert_eq!(probes[0].models, vec!["model-a", "model-b"]);
        assert_eq!(probes[1].name, "decider");
        assert!(probes[1].reachable);

        // Enabling STT adds the third probe.
        cfg.stt.kind = SttProviderKind::OpenaiCompat;
        cfg.stt.base_url = base_url;
        cfg.decider.kind = DeciderProviderKind::Local;
        let probes2 = probe_config(&cfg).await;
        assert_eq!(probes2.len(), 2);
        assert_eq!(probes2[0].name, "vision");
        assert_eq!(probes2[1].name, "stt");
        assert!(probes2[1].reachable);

        handle.abort();
    }

    #[tokio::test]
    async fn http_client_disables_redirects() {
        let (base_url, _recorded, handle) = spawn_mock_server(|_req| {
            (
                302,
                "text/plain",
                "redirect".to_string(),
            )
        })
        .await;

        let cfg = SttConfig {
            kind: SttProviderKind::OpenaiCompat,
            base_url,
            model: "m".to_string(),
            timeout_ms: 2_000,
            ..SttConfig::default()
        };
        let stt = build_stt(&cfg).unwrap();
        let err = stt.transcribe_wav(b"RIFF1234").await.unwrap_err();
        assert!(matches!(err, ProviderError::HttpStatus { status: 302, .. }));
        handle.abort();
    }

    #[tokio::test]
    async fn api_key_env_sends_bearer_token_and_config_errors_are_rejected() {
        const TEST_KEY_ENV: &str = "VOICEMAGIC_AGENT1_TEST_TOKEN";
        // SAFETY: isolated test-only env var name not shared with any other test.
        unsafe { std::env::set_var(TEST_KEY_ENV, "tok-secret-999") };

        let (base_url, recorded, handle) = spawn_mock_server(|req| {
            assert_eq!(
                req.headers.get("authorization").map(String::as_str),
                Some("Bearer tok-secret-999")
            );
            (200, "application/json", r#"{"text": "copy"}"#.to_string())
        })
        .await;

        let stt_cfg = SttConfig {
            kind: SttProviderKind::OpenaiCompat,
            base_url,
            model: "stt-m".to_string(),
            api_key_env: Some(TEST_KEY_ENV.to_string()),
            timeout_ms: 2_000,
            ..SttConfig::default()
        };
        let stt = build_stt(&stt_cfg).unwrap();
        assert_eq!(stt.transcribe_wav(b"RIFFdata").await.unwrap(), "copy");
        assert_eq!(recorded.lock().unwrap().len(), 1);

        // SAFETY: clean up isolated test-only env var.
        unsafe { std::env::remove_var(TEST_KEY_ENV) };
        handle.abort();

        // Missing base_url / model rejected for remote deciders.
        for kind in [
            DeciderProviderKind::Systemone,
            DeciderProviderKind::OpenaiDecisions,
            DeciderProviderKind::ChatCompletions,
        ] {
            let bad = DeciderConfig {
                kind,
                base_url: None,
                model: None,
                ..DeciderConfig::default()
            };
            assert!(matches!(
                build_decider(&bad),
                Err(ProviderError::InvalidConfig(_))
            ));
        }

        // Embedded credentials in base URL rejected.
        let bad_vision = VisionConfig {
            base_url: "http://user:pass@127.0.0.1:8080".to_string(),
            ..VisionConfig::default()
        };
        assert!(matches!(
            build_vision_planner(&bad_vision),
            Err(ProviderError::InvalidConfig(_))
        ));
    }

    #[test]
    fn parse_plan_response_supports_raw_preamble_guide_and_extra_apps() {
        let mut extra_apps = BTreeMap::new();
        extra_apps.insert("obsidian".to_string(), vec!["obsidian".to_string()]);
        let req = PlanRequest {
            prompt: "open obsidian".to_string(),
            jpeg_bytes: vec![],
            audio_wav: None,
            screen_width: 1920,
            screen_height: 1080,
            active_window: None,
            visible_windows: vec![],
            mode: ExecutionMode::Drive,
            pointing_only: false,
            extra_apps: extra_apps.clone(),
        };

        // Preamble + inline JSON without fence.
        let raw = r#"I see the desktop clearly. Executing: {"answer":"Opening Obsidian","done":true,"steps":[{"action":"open","target":"obsidian"}]}"#;
        let parsed = parse_plan_response(raw, &req, &TurnHistory::new()).unwrap();
        assert_eq!(parsed.answer, "Opening Obsidian");
        assert!(parsed.done);
        assert_eq!(
            parsed.steps,
            vec![ActionStep::Open {
                target: "obsidian".to_string()
            }]
        );

        // Guide mode allows overlay-only Label/Box/Line.
        let guide_req = PlanRequest {
            mode: ExecutionMode::Guide,
            pointing_only: false,
            extra_apps,
            ..req
        };
        let overlay_raw = r#"{"answer":"Highlighted Save","done":true,"steps":[{"action":"box","x":100,"y":100,"w":80,"h":40,"label":"Save"}]}"#;
        let overlay_parsed = parse_plan_response(overlay_raw, &guide_req, &TurnHistory::new()).unwrap();
        assert_eq!(overlay_parsed.steps.len(), 1);

        // Out-of-range systemone noul probability rejected.
        assert!(parse_systemone_noul(&json!({"answers": {"risk": {"noul": 2.5}}}), "risk").is_err());

        // OpenAI decisions variants.
        assert_eq!(parse_openai_decision(&json!({"decision": true})).unwrap(), 1.0);
        assert_eq!(parse_openai_decision(&json!({"decision": "no"})).unwrap(), 0.0);
        assert!(
            (parse_openai_decision(&json!({"choices": [{"score": 0.4}]})).unwrap() - 0.4).abs()
                < 1e-6
        );
    }

    #[tokio::test]
    async fn probe_handles_unauthorized_and_missing_decider_url() {
        let (base_url, _recorded, handle) = spawn_mock_server(|_req| {
            (401, "application/json", r#"{"error":"unauthorized"}"#.to_string())
        })
        .await;

        let mut cfg = Config::default();
        cfg.vision.base_url = base_url;
        cfg.stt.kind = SttProviderKind::None;
        cfg.decider.kind = DeciderProviderKind::Systemone;
        cfg.decider.base_url = None;

        let probes = probe_config(&cfg).await;
        assert_eq!(probes.len(), 2);
        assert!(!probes[0].reachable);
        assert_eq!(probes[0].status_code, Some(401));
        assert!(probes[0].detail.contains("401"));

        assert_eq!(probes[1].name, "decider");
        assert!(!probes[1].reachable);
        assert!(probes[1].detail.contains("not configured"));

        handle.abort();
    }

    #[test]
    fn swooplet_fit_and_dsl_parser_match_training_contract() {
        let (w, h) = swooplet_fit(1920, 1080, 600, 1.0);
        assert_eq!(w % 32, 0);
        assert_eq!(h % 32, 0);
        assert!((w / 32) * (h / 32) <= 600);
        assert!((w / 32) * (h / 32) >= 64);

        let steps = parse_swooplet_dsl("click 412 087\nkey save\nscroll down 5\ntype hello world\nnext press enter");
        assert_eq!(steps.len(), 5);
        assert!(matches!(steps[0], SwoopletStep::Point { how: SwoopletClickKind::Click, .. }));
        assert_eq!(steps[1], SwoopletStep::Key { name: "save".into(), count: 1 });
        assert_eq!(steps[2], SwoopletStep::Scroll { direction: "down".into(), amount: 5 });
        assert_eq!(steps[3], SwoopletStep::Type("hello world".into()));
        assert_eq!(steps[4], SwoopletStep::Next("press enter".into()));

        assert_eq!(map_swooplet_key("save"), "ctrl+s");
        assert_eq!(map_swooplet_key("newtab"), "ctrl+t");
        assert_eq!(map_swooplet_key("cmd+k"), "ctrl+k");
    }

    #[tokio::test]
    async fn swooplet_planner_close_up_tell_write_pointing_and_direct_audio() {
        use image::codecs::png::PngEncoder;
        use image::ImageEncoder;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Build a valid 400x300 RGB PNG so 30%×30% crop (120×90) runs without clamping.
        let mut png_bytes = Vec::new();
        let raw = vec![128u8; 400 * 300 * 3];
        PngEncoder::new(&mut png_bytes)
            .write_image(&raw, 400, 300, image::ExtendedColorType::Rgb8)
            .unwrap();

        let completion_calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&completion_calls);

        let (base_url, recorded, handle) = spawn_mock_server(move |req| {
            if req.path == "/props" {
                return (
                    200,
                    "application/json",
                    r#"{"media_marker":"<__media_TEST__>"}"#.to_string(),
                );
            }
            if req.path == "/completion" {
                let n = calls_bg.fetch_add(1, Ordering::SeqCst);
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let pstr = body["prompt"]["prompt_string"]
                    .as_str()
                    .or_else(|| body["prompt"].as_str())
                    .unwrap_or("");
                if pstr.contains("click the seven button") {
                    // First pass -> 500 500; close-up pass -> 250 750 inside 30%x30% crop.
                    let content = if n == 0 { "click 500 500" } else { "click 250 750" };
                    return (200, "application/json", json!({"content": content}).to_string());
                }
                if pstr.contains("what is on screen") {
                    let content = if pstr.contains("Answer only with actions") {
                        "tell"
                    } else {
                        "A calculator window is open."
                    };
                    return (200, "application/json", json!({"content": content}).to_string());
                }
                if pstr.contains("write a grocery list") {
                    let content = if pstr.contains("Answer only with actions") {
                        "write"
                    } else {
                        "milk\neggs\nbread"
                    };
                    return (200, "application/json", json!({"content": content}).to_string());
                }
                if pstr.contains("The person said:<__media_TEST__>") {
                    // Direct audio + image multimodal_data (2 entries)
                    assert_eq!(body["prompt"]["multimodal_data"].as_array().unwrap().len(), 2);
                    return (
                        200,
                        "application/json",
                        json!({"content": "key save\nnext close the window"}).to_string(),
                    );
                }
                return (200, "application/json", json!({"content": "show 200 300"}).to_string());
            }
            (404, "text/plain", "not found".to_string())
        })
        .await;

        let cfg = VisionConfig {
            kind: VisionProviderKind::Swooplet,
            base_url,
            endpoint_path: "/v1/chat/completions".to_string(), // auto-maps to /completion
            model: "Swooplet-Omni-2B".to_string(),
            timeout_ms: 5_000,
            swooplet_close_up: true,
            ..VisionConfig::default()
        };
        let planner = build_vision_planner(&cfg).unwrap();
        assert_eq!(planner.label(), "swooplet(Swooplet-Omni-2B)");
        assert!(!planner.expects_json());
        assert!(planner.supports_direct_audio());

        // 1. Two-pass close-up click refinement.
        let req_click = PlanRequest {
            prompt: "click the seven button".to_string(),
            jpeg_bytes: png_bytes.clone(),
            audio_wav: None,
            screen_width: 320,
            screen_height: 200,
            active_window: None,
            visible_windows: vec![],
            mode: ExecutionMode::Drive,
            pointing_only: false,
            extra_apps: BTreeMap::new(),
        };
        let res1 = planner.plan_turn(&req_click, &TurnHistory::new()).await.unwrap();
        assert!(res1.done);
        assert_eq!(res1.steps.len(), 1);
        // Crop is 30%x30% centered on (500.5, 500.5) => x=[350..650], y=[350..650];
        // q=(0.2505, 0.7505) => refined ~(425, 575).
        match &res1.steps[0] {
            ActionStep::Click { x: Some(x), y: Some(y) } => {
                assert!((*x - 425.0).abs() < 5.0, "unexpected refined x={x}");
                assert!((*y - 575.0).abs() < 5.0, "unexpected refined y={y}");
            }
            other => panic!("expected refined Click, got {other:?}"),
        }

        // 2. Pointing-only converts `click` into non-mutating `Label`.
        let req_point = PlanRequest {
            prompt: "where is the seven button?".to_string(),
            pointing_only: true,
            mode: ExecutionMode::Guide,
            ..req_click.clone()
        };
        let res_point = planner.plan_turn(&req_point, &TurnHistory::new()).await.unwrap();
        assert!(matches!(&res_point.steps[0], ActionStep::Label { text, .. } if text == "the seven button"));

        // 3. `tell` follow-up answers screen question with no steps.
        let req_tell = PlanRequest {
            prompt: "what is on screen".to_string(),
            ..req_click.clone()
        };
        let res_tell = planner.plan_turn(&req_tell, &TurnHistory::new()).await.unwrap();
        assert_eq!(res_tell.answer, "A calculator window is open.");
        assert!(res_tell.steps.is_empty());
        assert!(res_tell.done);

        // 4. `write` follow-up drafts text and emits Type step.
        let req_write = PlanRequest {
            prompt: "write a grocery list".to_string(),
            ..req_click.clone()
        };
        let res_write = planner.plan_turn(&req_write, &TurnHistory::new()).await.unwrap();
        assert_eq!(
            res_write.steps,
            vec![ActionStep::Type {
                text: "milk\neggs\nbread".to_string()
            }]
        );

        // 5. Direct omni audio WAV + `next` chaining.
        let req_audio = PlanRequest {
            prompt: String::new(),
            audio_wav: Some(b"RIFFfakewav".to_vec()),
            ..req_click
        };
        let res_audio = planner.plan_turn(&req_audio, &TurnHistory::new()).await.unwrap();
        assert_eq!(
            res_audio.steps,
            vec![ActionStep::Press {
                keys: "ctrl+s".to_string()
            }]
        );
        assert!(!res_audio.done);
        assert_eq!(res_audio.next_prompt.as_deref(), Some("close the window"));

        assert!(recorded.lock().unwrap().iter().any(|r| r.path == "/props"));
        handle.abort();
    }
}
