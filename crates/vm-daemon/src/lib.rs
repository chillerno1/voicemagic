//! VoiceMagic daemon library: turn orchestrator, owner-only control socket server,
//! and six-clock local JSONL telemetry.

pub mod orchestrator;
pub mod server;
pub mod telemetry;

pub use orchestrator::{
    DEFAULT_CONFIRM_GRACE_MS, DEFAULT_SETTLE_BEFORE_CAPTURE_MS, EventSubscription, ObserveResult,
    Orchestrator, OrchestratorDeps, StatusSnapshot, TurnOutcome,
};
pub use server::{DaemonServer, prepare_socket_path};
pub use telemetry::{RunLogEntry, RunLogger, utc_ymdhms_from_unix_secs};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use tokio::sync::oneshot;
    use vm_hypr::{CursorPos, MockDriver};
    use vm_protocol::{
        ActionStep, ClientMessage, Config, DaemonEvent, DaemonState, ExecutionMode,
        OverlayMarkSpec, PointerMode,
    };
    use vm_providers::{
        DeciderBackend, DisabledStt, LocalDecider, PlanRequest, PlanResponse, ProviderError,
        TurnHistory, VisionPlannerBackend,
    };

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vm-daemon-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct FakePlanner {
        responses: Mutex<VecDeque<Result<PlanResponse, ProviderError>>>,
        calls: AtomicUsize,
        delay_ms: u64,
    }

    impl FakePlanner {
        fn with_responses(responses: Vec<PlanResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().map(Ok).collect()),
                calls: AtomicUsize::new(0),
                delay_ms: 0,
            }
        }

        fn with_delay_ms(mut self, delay_ms: u64) -> Self {
            self.delay_ms = delay_ms;
            self
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl VisionPlannerBackend for FakePlanner {
        fn plan_turn<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _req: &'life1 PlanRequest,
            _history: &'life2 TurnHistory,
        ) -> Pin<Box<dyn Future<Output = Result<PlanResponse, ProviderError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Ok(PlanResponse {
                        answer: "done".to_string(),
                        done: true,
                        steps: Vec::new(),
                        next_prompt: None,
            raw_content: None,
                    })
                });
            let delay = self.delay_ms;
            Box::pin(async move {
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                next
            })
        }

        fn label(&self) -> String {
            "fake-vision".to_string()
        }
    }

    struct FixedRiskDecider {
        risk: f32,
    }

    impl DeciderBackend for FixedRiskDecider {
        fn assess_risk<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _state: &'life1 str,
            _timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<f32, ProviderError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            let risk = self.risk;
            Box::pin(async move { Ok(risk) })
        }

        fn needs_replan<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _state: &'life1 str,
            _timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(false) })
        }

        fn is_step_done<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _state: &'life1 str,
            _timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(true) })
        }

        fn label(&self) -> String {
            "fixed-risk-decider".to_string()
        }
    }

    fn make_test_config(tmp: &Path) -> Config {
        Config {
            runs_dir: Some(tmp.join("runs")),
            socket_path: Some(tmp.join("runtime").join("control.sock")),
            pointer_mode: PointerMode::Sensitive,
            ..Config::default()
        }
    }

    async fn send_client_msg(stream: &mut UnixStream, msg: &ClientMessage) -> DaemonEvent {
        let mut line = serde_json::to_string(msg).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await.unwrap();
        serde_json::from_str(resp_line.trim()).unwrap()
    }

    #[tokio::test]
    async fn fastpath_bypasses_vision_capture_and_executes_directly() {
        let tmp = unique_temp_dir("fastpath");
        let cfg = make_test_config(&tmp);
        let driver = Arc::new(MockDriver::new());
        let planner = Arc::new(FakePlanner::with_responses(vec![]));

        let mut deps = OrchestratorDeps::new(
            cfg,
            driver.clone(),
            Arc::new(DisabledStt),
            planner.clone(),
            Arc::new(LocalDecider::new()),
        );
        deps.settle_before_capture_ms = 0;

        let orch = Orchestrator::new(deps);
        let outcome = orch.run_prompt("workspace 3".to_string(), None).await;

        assert!(outcome.ok, "unexpected failure: {:?}", outcome.error);
        assert_eq!(outcome.via, "fastpath");
        assert_eq!(outcome.steps_executed, 1);
        assert_eq!(driver.capture_count(), 0, "fastpath must take 0 screenshots");
        assert_eq!(planner.call_count(), 0, "fastpath must make 0 VLM calls");
        assert_eq!(
            driver.executed_steps(),
            vec![ActionStep::Workspace {
                target: "3".to_string()
            }]
        );

        // Verify six-clock JSONL telemetry file was created with 0600 permissions.
        let runs_dir = tmp.join("runs");
        let dir_mode = std::fs::metadata(&runs_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let entries: Vec<_> = std::fs::read_dir(&runs_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        let file_mode = std::fs::metadata(&entries[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn pointing_prompt_rejects_mutating_clicks_and_emits_overlay_mark() {
        let tmp = unique_temp_dir("pointing");
        let cfg = make_test_config(&tmp);
        let driver = Arc::new(MockDriver::new());

        // 1. Planner erroneously returns a mutating Click on a pointing prompt -> MUST reject!
        let bad_planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "Clicking Save".to_string(),
            done: true,
            steps: vec![ActionStep::Click {
                x: Some(400.0),
                y: Some(300.0),
            }],
            next_prompt: None,
            raw_content: None,
        }]));

        let mut deps1 = OrchestratorDeps::new(
            cfg.clone(),
            driver.clone(),
            Arc::new(DisabledStt),
            bad_planner,
            Arc::new(LocalDecider::new()),
        );
        deps1.settle_before_capture_ms = 0;

        let orch1 = Orchestrator::new(deps1);
        let res1 = orch1
            .run_prompt("point to the save button".to_string(), None)
            .await;
        assert!(!res1.ok);
        assert!(
            res1.error
                .as_deref()
                .unwrap_or("")
                .contains("mutating action forbidden"),
            "expected MutatingActionForbidden error, got: {:?}",
            res1.error
        );
        assert!(driver.executed_steps().is_empty());

        // 2. Planner returns a valid overlay Label on a pointing prompt -> emits OverlayMark!
        let good_planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "Highlighted Save".to_string(),
            done: true,
            steps: vec![ActionStep::Label {
                text: "Save".to_string(),
                x: 420.0,
                y: 280.0,
            }],
            next_prompt: None,
            raw_content: None,
        }]));

        let mut deps2 = OrchestratorDeps::new(
            cfg,
            driver.clone(),
            Arc::new(DisabledStt),
            good_planner,
            Arc::new(LocalDecider::new()),
        );
        deps2.settle_before_capture_ms = 0;

        let orch2 = Orchestrator::new(deps2);
        let mut sub = orch2.subscribe("ui");
        let res2 = orch2
            .run_prompt("point to the save button".to_string(), None)
            .await;
        assert!(res2.ok, "expected pointing overlay success: {:?}", res2.error);
        assert_eq!(res2.steps_executed, 1);
        assert!(
            driver.executed_steps().is_empty(),
            "overlay marks must not call OS driver execute_step"
        );

        let mut saw_overlay_mark = false;
        while let Ok(ev) = sub.receiver_mut().try_recv() {
            if let DaemonEvent::OverlayMark { mark, .. } = ev {
                assert_eq!(
                    mark,
                    OverlayMarkSpec::Label {
                        text: "Save".to_string(),
                        x: 420.0,
                        y: 280.0,
                    }
                );
                saw_overlay_mark = true;
            }
        }
        assert!(saw_overlay_mark, "expected OverlayMark event on UI subscriber");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn safety_gate_denies_rm_rf_and_fails_closed_on_confirm_timeout_or_denial() {
        let tmp = unique_temp_dir("safety");
        let mut cfg = make_test_config(&tmp);
        cfg.mode = ExecutionMode::Drive;
        cfg.safety.confirm_countdown_s = 0; // fast deterministic timeout with short grace below
        let driver = Arc::new(MockDriver::new());

        // 1. Hard deny `rm -rf` even in Drive mode (zero execution).
        let deny_planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "Deleting".to_string(),
            done: true,
            steps: vec![ActionStep::Type {
                text: "rm -rf /tmp/demo".to_string(),
            }],
            next_prompt: None,
            raw_content: None,
        }]));
        let mut deps = OrchestratorDeps::new(
            cfg.clone(),
            driver.clone(),
            Arc::new(DisabledStt),
            deny_planner,
            Arc::new(FixedRiskDecider { risk: 0.0 }),
        );
        deps.settle_before_capture_ms = 0;
        deps.confirm_grace_ms = 80;
        let orch = Orchestrator::new(deps);

        let deny_outcome = orch.run_prompt("wipe temp dir".to_string(), None).await;
        assert!(!deny_outcome.ok);
        assert!(
            deny_outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("denied by safety gate"),
            "unexpected error: {:?}",
            deny_outcome.error
        );
        assert!(driver.executed_steps().is_empty());

        // 2. High-risk step with NO UI connected -> fails closed immediately!
        let risky_planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "Submitting".to_string(),
            done: true,
            steps: vec![ActionStep::Click {
                x: Some(500.0),
                y: Some(500.0),
            }],
            next_prompt: None,
            raw_content: None,
        }]));
        let mut deps2 = OrchestratorDeps::new(
            cfg.clone(),
            driver.clone(),
            Arc::new(DisabledStt),
            risky_planner,
            Arc::new(FixedRiskDecider { risk: 0.92 }),
        );
        deps2.settle_before_capture_ms = 0;
        deps2.confirm_grace_ms = 80;
        let orch2 = Orchestrator::new(deps2);

        let no_ui_outcome = orch2.run_prompt("submit payment".to_string(), None).await;
        assert!(!no_ui_outcome.ok);
        assert!(
            no_ui_outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("no UI connected")
        );
        assert!(driver.executed_steps().is_empty());

        // 3. UI connected but does NOT reply before countdown+grace -> fails closed on timeout!
        let timeout_planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "Closing".to_string(),
            done: true,
            steps: vec![ActionStep::Click {
                x: Some(500.0),
                y: Some(500.0),
            }],
            next_prompt: None,
            raw_content: None,
        }]));
        let mut deps3 = OrchestratorDeps::new(
            cfg.clone(),
            driver.clone(),
            Arc::new(DisabledStt),
            timeout_planner,
            Arc::new(FixedRiskDecider { risk: 0.90 }),
        );
        deps3.settle_before_capture_ms = 0;
        deps3.confirm_grace_ms = 80;
        let orch3 = Orchestrator::new(deps3);
        let mut ui_sub = orch3.subscribe("ui");

        let timeout_outcome = orch3.run_prompt("confirm action".to_string(), None).await;
        assert!(!timeout_outcome.ok);
        assert!(
            timeout_outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("timed out (fail-closed)"),
            "unexpected timeout error: {:?}",
            timeout_outcome.error
        );
        assert!(driver.executed_steps().is_empty());

        let mut saw_confirm_req = false;
        let mut saw_confirm_denied = false;
        while let Ok(ev) = ui_sub.receiver_mut().try_recv() {
            match ev {
                DaemonEvent::ConfirmRequest { .. } => saw_confirm_req = true,
                DaemonEvent::ConfirmResolved { approved: false, .. } => saw_confirm_denied = true,
                _ => {}
            }
        }
        assert!(saw_confirm_req);
        assert!(saw_confirm_denied);

        // 4. UI explicitly denies ConfirmRequest -> fails closed without execution!
        let deny_ui_planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "Submitting".to_string(),
            done: true,
            steps: vec![ActionStep::Click {
                x: Some(500.0),
                y: Some(500.0),
            }],
            next_prompt: None,
            raw_content: None,
        }]));
        let mut deps4 = OrchestratorDeps::new(
            cfg,
            driver.clone(),
            Arc::new(DisabledStt),
            deny_ui_planner,
            Arc::new(FixedRiskDecider { risk: 0.90 }),
        );
        deps4.settle_before_capture_ms = 0;
        deps4.confirm_grace_ms = 2_000;
        let orch4 = Orchestrator::new(deps4);
        let mut ui_sub4 = orch4.subscribe("ui");
        let orch4_bg = Arc::clone(&orch4);
        let responder = tokio::spawn(async move {
            while let Ok(ev) = ui_sub4.recv().await {
                if let DaemonEvent::ConfirmRequest { id, .. } = ev {
                    assert!(orch4_bg.resolve_confirmation(&id, false));
                    break;
                }
            }
        });

        let denied_outcome = orch4.run_prompt("confirm deletion".to_string(), None).await;
        responder.await.unwrap();
        assert!(!denied_outcome.ok);
        assert!(
            denied_outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("denied by user")
        );
        assert!(driver.executed_steps().is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn input_guard_takeover_aborts_mid_batch_when_cursor_moves() {
        let tmp = unique_temp_dir("takeover");
        let mut cfg = make_test_config(&tmp);
        cfg.pointer_mode = PointerMode::Sensitive;

        let driver = Arc::new(MockDriver::new().with_cursor_pos(CursorPos::new(960, 540)));
        // Sequence of cursor_pos() polls:
        // 1) Pre-planning anchor: (960, 540)
        // 2) Pre-step-0 check:    (960, 540) -> OK, step 0 (Move to 500,500 -> px 960,540) runs
        // 3) Pre-step-1 check:    (1400, 900) -> human moved pointer > 5px -> TAKEOVER!
        driver.push_cursor_pos(CursorPos::new(960, 540));
        driver.push_cursor_pos(CursorPos::new(960, 540));
        driver.push_cursor_pos(CursorPos::new(1400, 900));

        let planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "Move then type".to_string(),
            done: true,
            steps: vec![
                ActionStep::Move { x: 500.0, y: 500.0 },
                ActionStep::Type {
                    text: "should not execute".to_string(),
                },
            ],
            next_prompt: None,
            raw_content: None,
        }]));

        let mut deps = OrchestratorDeps::new(
            cfg,
            driver.clone(),
            Arc::new(DisabledStt),
            planner,
            Arc::new(FixedRiskDecider { risk: 0.05 }),
        );
        deps.settle_before_capture_ms = 0;

        let orch = Orchestrator::new(deps);
        let outcome = orch
            .run_prompt("move to center and type text".to_string(), None)
            .await;

        assert!(!outcome.ok);
        assert_eq!(outcome.error.as_deref(), Some("Paused · You took control"));
        assert_eq!(outcome.steps_executed, 1);
        assert_eq!(
            driver.executed_steps(),
            vec![ActionStep::Move { x: 500.0, y: 500.0 }],
            "step 2 must be aborted after human pointer takeover"
        );

        let snap = orch.status_snapshot();
        assert_eq!(snap.state, DaemonState::Paused);
        assert_eq!(snap.detail.as_deref(), Some("Paused · You took control"));
        assert!(snap.epoch > outcome.epoch, "takeover must bump epoch");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn unix_socket_roundtrip_handles_status_toggle_prompt_mode_stop_and_perms() {
        let tmp = unique_temp_dir("socket");
        let cfg = make_test_config(&tmp);
        let sock_path = cfg.resolved_socket_path();

        let driver = Arc::new(MockDriver::new());
        let planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "All set".to_string(),
            done: true,
            steps: vec![ActionStep::Wait { ms: 10 }],
            next_prompt: None,
            raw_content: None,
        }]));
        let mut deps = OrchestratorDeps::new(
            cfg,
            driver.clone(),
            Arc::new(DisabledStt),
            planner,
            Arc::new(LocalDecider::new()),
        );
        deps.settle_before_capture_ms = 0;

        let orch = Orchestrator::new(deps);
        let server = DaemonServer::bind(sock_path.clone(), Arc::clone(&orch)).unwrap();

        // Check owner-only permissions: 0700 parent dir and 0600 socket.
        let parent_mode = std::fs::metadata(sock_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let sock_mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o700);
        assert_eq!(sock_mode, 0o600);

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_handle = tokio::spawn(async move {
            server
                .serve_until(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        // 1. GetStatus
        let mut s1 = UnixStream::connect(&sock_path).await.unwrap();
        let resp = send_client_msg(&mut s1, &ClientMessage::GetStatus).await;
        match resp {
            DaemonEvent::Response { ok, data, error } => {
                assert!(ok, "GetStatus error: {error:?}");
                assert_eq!(data["state"], "idle");
                assert_eq!(data["mode"], "drive");
                assert_eq!(data["bar_visible"], false);
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // 2. ToggleBar
        let mut s2 = UnixStream::connect(&sock_path).await.unwrap();
        let resp = send_client_msg(&mut s2, &ClientMessage::ToggleBar).await;
        match resp {
            DaemonEvent::Response { ok, data, .. } => {
                assert!(ok);
                assert_eq!(data["bar_visible"], true);
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // 3. SubmitPrompt (FastPath over socket)
        let mut s3 = UnixStream::connect(&sock_path).await.unwrap();
        let resp = send_client_msg(
            &mut s3,
            &ClientMessage::SubmitPrompt {
                text: "scroll down".to_string(),
                pointing_only: None,
            },
        )
        .await;
        match resp {
            DaemonEvent::Response { ok, data, error } => {
                assert!(ok, "SubmitPrompt error: {error:?}");
                assert_eq!(data["via"], "fastpath");
                assert_eq!(data["steps_executed"], 1);
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // 4. SetMode
        let mut s4 = UnixStream::connect(&sock_path).await.unwrap();
        let resp = send_client_msg(
            &mut s4,
            &ClientMessage::SetMode {
                mode: ExecutionMode::Guide,
            },
        )
        .await;
        match resp {
            DaemonEvent::Response { ok, data, .. } => {
                assert!(ok);
                assert_eq!(data["mode"], "guide");
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // 5. Stop twice with "escape" -> bumps epoch & trips KillSwitch!
        let mut s5 = UnixStream::connect(&sock_path).await.unwrap();
        let r_stop1 = send_client_msg(
            &mut s5,
            &ClientMessage::Stop {
                reason: Some("escape".to_string()),
            },
        )
        .await;
        let epoch1 = match r_stop1 {
            DaemonEvent::Response { ok, data, .. } => {
                assert!(ok);
                assert_eq!(data["kill_switch"], false);
                data["epoch"].as_u64().unwrap()
            }
            other => panic!("expected Response, got {other:?}"),
        };

        let mut s6 = UnixStream::connect(&sock_path).await.unwrap();
        let r_stop2 = send_client_msg(
            &mut s6,
            &ClientMessage::Stop {
                reason: Some("escape".to_string()),
            },
        )
        .await;
        match r_stop2 {
            DaemonEvent::Response { ok, data, .. } => {
                assert!(ok);
                assert_eq!(data["kill_switch"], true);
                assert!(data["epoch"].as_u64().unwrap() > epoch1);
            }
            other => panic!("expected Response, got {other:?}"),
        }

        let _ = shutdown_tx.send(());
        server_handle.await.unwrap();
        assert!(!sock_path.exists(), "socket must be removed on shutdown");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn bar_parking_restores_visibility_without_overriding_user_hide() {
        let tmp = unique_temp_dir("parking");
        let mut cfg = make_test_config(&tmp);
        cfg.park_bar_during_capture = true;
        let driver = Arc::new(MockDriver::new());
        let planner = Arc::new(
            FakePlanner::with_responses(vec![PlanResponse {
                answer: "Done".to_string(),
                done: true,
                steps: Vec::new(),
                next_prompt: None,
            raw_content: None,
            }])
            .with_delay_ms(60),
        );

        let mut deps = OrchestratorDeps::new(
            cfg,
            driver,
            Arc::new(DisabledStt),
            planner,
            Arc::new(LocalDecider::new()),
        );
        deps.settle_before_capture_ms = 5;

        let orch = Orchestrator::new(deps);
        let mut sub = orch.subscribe("ui");

        // User opens bar.
        assert!(orch.toggle_bar());

        let orch_bg = Arc::clone(&orch);
        let turn_task = tokio::spawn(async move {
            orch_bg
                .run_prompt("check what is on screen".to_string(), None)
                .await
        });

        // Wait until bar gets parked, then simulate user explicitly hiding the bar mid-turn.
        let mut saw_parked = false;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(2), sub.recv()).await {
            if let DaemonEvent::BarVisibility {
                visible: false,
                parked: true,
            } = ev
            {
                saw_parked = true;
                assert!(!orch.toggle_bar());
                break;
            }
        }
        assert!(saw_parked, "expected bar to be parked before screenshot");

        let outcome = turn_task.await.unwrap();
        assert!(outcome.ok);

        // On unpark, restored visibility must remain false (respecting user's ToggleBar hide).
        let mut saw_unparked_hidden = false;
        while let Ok(ev) = sub.receiver_mut().try_recv() {
            if let DaemonEvent::BarVisibility {
                visible: false,
                parked: false,
            } = ev
            {
                saw_unparked_hidden = true;
            }
        }
        assert!(
            saw_unparked_hidden,
            "unpark must preserve user-initiated hide (visible=false, parked=false)"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn dry_run_mode_never_calls_driver_execute_step_and_logs_redacted_telemetry() {
        let tmp = unique_temp_dir("dryrun");
        let mut cfg = make_test_config(&tmp);
        cfg.mode = ExecutionMode::DryRun;
        let driver = Arc::new(MockDriver::new());
        let planner = Arc::new(FakePlanner::with_responses(vec![PlanResponse {
            answer: "Using Bearer super-secret-jwt-token".to_string(),
            done: true,
            steps: vec![ActionStep::Click {
                x: Some(200.0),
                y: Some(200.0),
            }],
            next_prompt: None,
            raw_content: None,
        }]));

        let mut deps = OrchestratorDeps::new(
            cfg,
            driver.clone(),
            Arc::new(DisabledStt),
            planner,
            Arc::new(FixedRiskDecider { risk: 0.05 }),
        );
        deps.settle_before_capture_ms = 0;

        let orch = Orchestrator::new(deps);
        let outcome = orch
            .run_prompt("click button with sk-secret123456789".to_string(), None)
            .await;

        assert!(outcome.ok);
        assert_eq!(outcome.steps_executed, 0);
        assert!(
            driver.executed_steps().is_empty(),
            "dry-run must never execute mutating steps on DesktopDriver"
        );

        let runs_dir = tmp.join("runs");
        let log_file = std::fs::read_dir(&runs_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let contents = std::fs::read_to_string(&log_file).unwrap();
        assert!(!contents.contains("sk-secret123456789"));
        assert!(!contents.contains("super-secret-jwt-token"));
        assert!(contents.contains("[REDACTED]"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn ui_subscriber_confirm_approval_and_disconnect_fail_closed() {
        let tmp = unique_temp_dir("ui-confirm");
        let cfg = make_test_config(&tmp);
        let sock_path = cfg.resolved_socket_path();

        let driver = Arc::new(MockDriver::new());
        let planner = Arc::new(FakePlanner::with_responses(vec![
            PlanResponse {
                answer: "Submitting form".to_string(),
                done: true,
                steps: vec![ActionStep::Click {
                    x: Some(300.0),
                    y: Some(400.0),
                }],
                next_prompt: None,
            raw_content: None,
            },
            PlanResponse {
                answer: "Second risky action".to_string(),
                done: true,
                steps: vec![ActionStep::Click {
                    x: Some(600.0),
                    y: Some(600.0),
                }],
                next_prompt: None,
            raw_content: None,
            },
        ]));

        let mut deps = OrchestratorDeps::new(
            cfg,
            driver.clone(),
            Arc::new(DisabledStt),
            planner,
            Arc::new(FixedRiskDecider { risk: 0.88 }),
        );
        deps.settle_before_capture_ms = 0;
        deps.confirm_grace_ms = 2_000;

        let orch = Orchestrator::new(deps);
        let server = DaemonServer::bind(sock_path.clone(), Arc::clone(&orch)).unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_handle = tokio::spawn(async move {
            server
                .serve_until(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });

        // 1. UI subscribes, sends SubmitPrompt on SAME socket, receives ConfirmRequest,
        //    replies approved=true on SAME socket (verifying zero deadlock!), step executes.
        let ui_stream = UnixStream::connect(&sock_path).await.unwrap();
        let (ui_read, mut ui_write) = ui_stream.into_split();
        let mut ui_reader = BufReader::new(ui_read);

        let sub_line = format!(
            "{}\n",
            serde_json::to_string(&ClientMessage::Subscribe {
                client: "ui".to_string()
            })
            .unwrap()
        );
        ui_write.write_all(sub_line.as_bytes()).await.unwrap();
        let prompt_line = format!(
            "{}\n",
            serde_json::to_string(&ClientMessage::SubmitPrompt {
                text: "click submit button".to_string(),
                pointing_only: None,
            })
            .unwrap()
        );
        ui_write.write_all(prompt_line.as_bytes()).await.unwrap();
        ui_write.flush().await.unwrap();

        let mut saw_finished = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(2), ui_reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            let ev: DaemonEvent = serde_json::from_str(line.trim()).unwrap();
            match ev {
                DaemonEvent::ConfirmRequest { id, .. } => {
                    let reply = format!(
                        "{}\n",
                        serde_json::to_string(&ClientMessage::ConfirmReply { id, approved: true })
                            .unwrap()
                    );
                    ui_write.write_all(reply.as_bytes()).await.unwrap();
                    ui_write.flush().await.unwrap();
                }
                DaemonEvent::TurnFinished { steps_executed, .. } => {
                    assert_eq!(steps_executed, 1);
                    saw_finished = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_finished, "expected TurnFinished after UI approved ConfirmRequest");
        assert_eq!(driver.executed_steps().len(), 1);

        // 2. UI disconnects mid-confirmation -> fails closed immediately without waiting for timeout!
        let orch_bg = Arc::clone(&orch);
        let second_turn = tokio::spawn(async move {
            orch_bg
                .run_prompt("click second risky button".to_string(), None)
                .await
        });

        let mut saw_second_confirm = false;
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline2 {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(2), ui_reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            let ev: DaemonEvent = serde_json::from_str(line.trim()).unwrap();
            if matches!(ev, DaemonEvent::ConfirmRequest { .. }) {
                saw_second_confirm = true;
                // Abruptly disconnect UI socket mid-confirmation.
                drop(ui_write);
                drop(ui_reader);
                break;
            }
        }
        assert!(saw_second_confirm);

        let second_outcome = tokio::time::timeout(Duration::from_secs(2), second_turn)
            .await
            .unwrap()
            .unwrap();
        assert!(!second_outcome.ok);
        assert!(
            second_outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("UI disconnected"),
            "expected fail-closed disconnect error, got: {:?}",
            second_outcome.error
        );
        assert_eq!(driver.executed_steps().len(), 1);

        let _ = shutdown_tx.send(());
        server_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn utc_calendar_conversion_matches_known_dates() {
        assert_eq!(utc_ymdhms_from_unix_secs(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_ymdhms_from_unix_secs(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(utc_ymdhms_from_unix_secs(1_709_164_800), (2024, 2, 29, 0, 0, 0));
    }
}
