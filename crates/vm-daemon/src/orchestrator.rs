//! Core asynchronous turn orchestrator for `voicemagicd`.
//!
//! Coordinates Push-to-Talk capture & STT, zero-screenshot `FastPathMatcher`,
//! multimodal `VisionPlannerBackend` loop, 3-stage `SafetyGate` with fail-closed
//! UI confirmation, cooperative `InputGuard` human-takeover detection, monotonic
//! `epoch` cancellation, `KillSwitch`, bar parking, and six-clock JSONL telemetry.

use crate::telemetry::{RunLogEntry, RunLogger};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;
use vm_audio::{
    DEFAULT_MAX_UTTERANCE_BLOCKS, DEFAULT_PRE_ROLL_BLOCKS, PipeWireRecorder, PttBuffer, block_rms,
    encode_wav_16k_mono,
};
use vm_fastpath::{FastPathMatcher, is_pointing_prompt};
use vm_hypr::{
    ActiveWindowInfo, CursorPos, DesktopDriver, InputGuard, MonitorInfo, changed_ratio,
    expected_cursor_after_step,
};
use vm_protocol::{
    ActionStep, Config, DaemonEvent, DaemonState, ExecutionMode, OVERLAY_DEFAULT_TTL_MS,
    OverlayMarkSpec, SixClocks, validate_batch_with_apps,
};
use vm_providers::{
    DeciderBackend, PlanRequest, ProviderError, SttBackend, TurnHistory, VisionPlannerBackend,
};
use vm_safety::{KillSwitch, SafetyGate, Verdict};

const EVENT_BUS_CAPACITY: usize = 256;
const AUDIO_LEVEL_EMIT_INTERVAL_MS: u64 = 100; // ~10 Hz
pub const DEFAULT_SETTLE_BEFORE_CAPTURE_MS: u64 = 55;
pub const DEFAULT_CONFIRM_GRACE_MS: u64 = 2_000;

/// Dependencies injected into [`Orchestrator`] (live Hyprland/HTTP or mocks for tests).
pub struct OrchestratorDeps {
    pub config: Config,
    pub driver: Arc<dyn DesktopDriver>,
    pub stt: Arc<dyn SttBackend>,
    pub planner: Arc<dyn VisionPlannerBackend>,
    pub decider: Arc<dyn DeciderBackend>,
    pub settle_before_capture_ms: u64,
    pub confirm_grace_ms: u64,
}

impl OrchestratorDeps {
    pub fn new(
        config: Config,
        driver: Arc<dyn DesktopDriver>,
        stt: Arc<dyn SttBackend>,
        planner: Arc<dyn VisionPlannerBackend>,
        decider: Arc<dyn DeciderBackend>,
    ) -> Self {
        Self {
            config,
            driver,
            stt,
            planner,
            decider,
            settle_before_capture_ms: DEFAULT_SETTLE_BEFORE_CAPTURE_MS,
            confirm_grace_ms: DEFAULT_CONFIRM_GRACE_MS,
        }
    }
}

/// Structured outcome of a prompt or direct-action turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub epoch: u64,
    pub ok: bool,
    pub answer: Option<String>,
    pub steps_executed: usize,
    pub via: String,
    pub clocks: SixClocks,
    pub error: Option<String>,
}

/// Snapshot of daemon status returned for `GetStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub state: DaemonState,
    pub mode: ExecutionMode,
    pub epoch: u64,
    pub bar_visible: bool,
    pub bar_parked: bool,
    pub autopilot: bool,
    pub detail: Option<String>,
    pub last_transcript: Option<String>,
    pub last_answer: Option<String>,
    pub kill_switch: bool,
    pub ui_subscribers: usize,
}

/// Metadata returned for `ClientMessage::Observe`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserveResult {
    pub width: u32,
    pub height: u32,
    pub hash: String,
    pub jpeg_bytes_len: usize,
    pub monitor: MonitorInfo,
    pub active_window: Option<ActiveWindowInfo>,
}

/// RAII subscription handle that tracks connected `"ui"` clients and auto-fails-closed
/// any pending confirmation if the last UI subscriber disconnects.
pub struct EventSubscription {
    orchestrator: Arc<Orchestrator>,
    rx: broadcast::Receiver<DaemonEvent>,
    is_ui: bool,
}

impl EventSubscription {
    pub fn receiver_mut(&mut self) -> &mut broadcast::Receiver<DaemonEvent> {
        &mut self.rx
    }

    pub async fn recv(&mut self) -> Result<DaemonEvent, broadcast::error::RecvError> {
        self.rx.recv().await
    }
}

impl Drop for EventSubscription {
    fn drop(&mut self) {
        if self.is_ui {
            self.orchestrator.on_ui_disconnected();
        }
    }
}

struct PendingConfirm {
    id: String,
    tx: oneshot::Sender<(bool, String)>,
}

struct ActivePtt {
    epoch: u64,
    stop_tx: Option<oneshot::Sender<()>>,
    wav_rx: oneshot::Receiver<Option<(Vec<u8>, u64)>>,
    task: JoinHandle<()>,
}

struct RuntimeState {
    state: DaemonState,
    mode: ExecutionMode,
    bar_visible: bool,
    bar_parked: bool,
    autopilot: bool,
    detail: Option<String>,
    last_transcript: Option<String>,
    last_answer: Option<String>,
    active_turn: Option<JoinHandle<()>>,
    pending_confirm: Option<PendingConfirm>,
    ptt: Option<ActivePtt>,
    autopilot_task: Option<JoinHandle<()>>,
}

/// Stateful, thread-safe VoiceMagic turn orchestrator.
pub struct Orchestrator {
    config: Config,
    driver: Arc<dyn DesktopDriver>,
    stt: Arc<dyn SttBackend>,
    planner: Arc<dyn VisionPlannerBackend>,
    decider: Arc<dyn DeciderBackend>,
    safety_gate: SafetyGate,
    kill_switch: Arc<KillSwitch>,
    fastpath: Mutex<FastPathMatcher>,
    logger: RunLogger,
    epoch: AtomicU64,
    ui_subscribers: AtomicUsize,
    events_tx: broadcast::Sender<DaemonEvent>,
    runtime: Mutex<RuntimeState>,
    settle_before_capture_ms: u64,
    confirm_grace_ms: u64,
}

enum TurnAbort {
    Cancelled(String),
    Denied(String),
    Takeover { executed: usize },
    Failed(String),
}

impl Orchestrator {
    pub fn new(deps: OrchestratorDeps) -> Arc<Self> {
        let safety_gate = SafetyGate::from_config(&deps.config);
        let fastpath = FastPathMatcher::from_config(&deps.config);
        let logger = RunLogger::from_config(&deps.config);
        let mode = deps.config.mode;
        let (events_tx, _) = broadcast::channel(EVENT_BUS_CAPACITY);

        Arc::new(Self {
            config: deps.config,
            driver: deps.driver,
            stt: deps.stt,
            planner: deps.planner,
            decider: deps.decider,
            safety_gate,
            kill_switch: Arc::new(KillSwitch::new()),
            fastpath: Mutex::new(fastpath),
            logger,
            epoch: AtomicU64::new(0),
            ui_subscribers: AtomicUsize::new(0),
            events_tx,
            runtime: Mutex::new(RuntimeState {
                state: DaemonState::Idle,
                mode,
                bar_visible: false,
                bar_parked: false,
                autopilot: false,
                detail: None,
                last_transcript: None,
                last_answer: None,
                active_turn: None,
                pending_confirm: None,
                ptt: None,
                autopilot_task: None,
            }),
            settle_before_capture_ms: deps.settle_before_capture_ms,
            confirm_grace_ms: deps.confirm_grace_ms,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn kill_switch(&self) -> &Arc<KillSwitch> {
        &self.kill_switch
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    pub fn ui_subscriber_count(&self) -> usize {
        self.ui_subscribers.load(Ordering::SeqCst)
    }

    /// Registers a broadcast subscriber; clients named `"ui"` are counted for
    /// fail-closed confirmation availability.
    pub fn subscribe(self: &Arc<Self>, client: &str) -> EventSubscription {
        let is_ui = client.trim().eq_ignore_ascii_case("ui");
        if is_ui {
            self.ui_subscribers.fetch_add(1, Ordering::SeqCst);
        }
        EventSubscription {
            orchestrator: Arc::clone(self),
            rx: self.events_tx.subscribe(),
            is_ui,
        }
    }

    fn on_ui_disconnected(&self) {
        let prev = self.ui_subscribers.fetch_sub(1, Ordering::SeqCst);
        if prev <= 1 {
            self.cancel_pending_confirm("UI disconnected (fail-closed)");
        }
    }

    fn emit(&self, event: DaemonEvent) {
        let _ = self.events_tx.send(event);
    }

    fn is_stale(&self, turn_epoch: u64) -> bool {
        self.epoch.load(Ordering::SeqCst) != turn_epoch || self.kill_switch.is_stopped()
    }

    fn bump_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Builds a [`StatusSnapshot`] of current daemon state.
    pub fn status_snapshot(&self) -> StatusSnapshot {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        StatusSnapshot {
            state: rt.state,
            mode: rt.mode,
            epoch: self.current_epoch(),
            bar_visible: rt.bar_visible,
            bar_parked: rt.bar_parked,
            autopilot: rt.autopilot,
            detail: rt.detail.clone(),
            last_transcript: rt.last_transcript.clone(),
            last_answer: rt.last_answer.clone(),
            kill_switch: self.kill_switch.is_stopped(),
            ui_subscribers: self.ui_subscriber_count(),
        }
    }

    /// Builds the wire `DaemonEvent::Status` matching current state.
    pub fn status_event(&self) -> DaemonEvent {
        let s = self.status_snapshot();
        DaemonEvent::Status {
            state: s.state,
            mode: s.mode,
            epoch: s.epoch,
            bar_visible: s.bar_visible,
            autopilot: s.autopilot,
            detail: s.detail,
            last_transcript: s.last_transcript,
            last_answer: s.last_answer,
        }
    }

    fn broadcast_status(&self) {
        self.emit(self.status_event());
    }

    fn set_state(&self, state: DaemonState, detail: Option<String>) {
        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.state = state;
            rt.detail = detail;
        }
        self.broadcast_status();
    }

    /// Toggles user-desired floating bar visibility without being overwritten by parking.
    pub fn toggle_bar(&self) -> bool {
        let (visible, parked) = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.bar_visible = !rt.bar_visible;
            (rt.bar_visible, rt.bar_parked)
        };
        if !parked {
            self.emit(DaemonEvent::BarVisibility {
                visible,
                parked: false,
            });
        }
        self.broadcast_status();
        visible
    }

    fn park_bar(&self) {
        if !self.config.park_bar_during_capture {
            return;
        }
        let already_parked = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let prev = rt.bar_parked;
            rt.bar_parked = true;
            prev
        };
        if !already_parked {
            self.emit(DaemonEvent::BarVisibility {
                visible: false,
                parked: true,
            });
        }
    }

    fn unpark_bar(&self) {
        let restore = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if rt.bar_parked {
                rt.bar_parked = false;
                Some(rt.bar_visible)
            } else {
                None
            }
        };
        if let Some(visible) = restore {
            self.emit(DaemonEvent::BarVisibility {
                visible,
                parked: false,
            });
        }
    }

    fn unpark_for_confirm(&self) {
        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.bar_parked = false;
        }
        self.emit(DaemonEvent::BarVisibility {
            visible: true,
            parked: false,
        });
    }

    /// Switches execution mode (`drive`, `guide`, `dry-run`).
    pub fn set_mode(&self, mode: ExecutionMode) -> ExecutionMode {
        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.mode = mode;
            rt.detail = Some(format!("Mode set to {mode}"));
        }
        self.broadcast_status();
        mode
    }

    pub fn is_autopilot_enabled(&self) -> bool {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .autopilot
    }

    /// Enables or disables continuous hands-free Autopilot listening (VAD auto-send loop).
    pub fn set_autopilot(self: &Arc<Self>, enabled: bool) -> Result<bool, String> {
        if enabled {
            if !self.stt.is_enabled() && !self.planner.supports_direct_audio() {
                let msg = "Cannot enable Autopilot: STT is disabled in config".to_string();
                self.emit(DaemonEvent::Error {
                    message: msg.clone(),
                });
                return Err(msg);
            }
            self.kill_switch.reset();
            let should_spawn = {
                let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.autopilot = true;
                let running = rt
                    .autopilot_task
                    .as_ref()
                    .is_some_and(|h| !h.is_finished());
                !running
            };
            if should_spawn {
                let orch = Arc::clone(self);
                let handle = tokio::spawn(async move {
                    autopilot_loop(orch).await;
                });
                let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
                if rt.autopilot {
                    rt.autopilot_task = Some(handle);
                } else {
                    handle.abort();
                }
            }
            tracing::info!("Autopilot hands-free listening enabled");
            self.broadcast_status();
            Ok(true)
        } else {
            let (prev_task, was_auto_listening) = {
                let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.autopilot = false;
                let was_auto = rt.state == DaemonState::Listening && rt.ptt.is_none();
                if was_auto {
                    rt.state = DaemonState::Idle;
                    rt.detail = Some("Autopilot off".to_string());
                }
                (rt.autopilot_task.take(), was_auto)
            };
            if let Some(handle) = prev_task {
                handle.abort();
            }
            tracing::info!(was_auto_listening, "Autopilot hands-free listening disabled");
            self.broadcast_status();
            Ok(false)
        }
    }

    /// Resolves a pending UI confirmation request.
    pub fn resolve_confirmation(&self, id: &str, approved: bool) -> bool {
        let pending = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            match rt.pending_confirm.as_ref() {
                Some(p) if p.id == id => rt.pending_confirm.take(),
                _ => None,
            }
        };

        if let Some(pending) = pending {
            let reason = if approved {
                "approved".to_string()
            } else {
                "denied by user".to_string()
            };
            self.emit(DaemonEvent::ConfirmResolved {
                id: pending.id,
                approved,
                reason: reason.clone(),
            });
            let _ = pending.tx.send((approved, reason));
            true
        } else {
            false
        }
    }

    fn cancel_pending_confirm(&self, reason: &str) {
        let pending = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.pending_confirm.take()
        };
        if let Some(pending) = pending {
            let reason_str = reason.to_string();
            self.emit(DaemonEvent::ConfirmResolved {
                id: pending.id,
                approved: false,
                reason: reason_str.clone(),
            });
            let _ = pending.tx.send((false, reason_str));
        }
    }

    /// Cancels active turn/PTT/confirmations/autopilot, clears overlays, unparks bar, and
    /// feeds `KillSwitch::record_escape` when `reason == Some("escape")`.
    pub fn stop(&self, reason: Option<String>) -> (u64, bool) {
        let prev_autopilot = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.autopilot = false;
            rt.autopilot_task.take()
        };
        if let Some(handle) = prev_autopilot {
            handle.abort();
        }
        let new_epoch = self.cancel_in_flight("cancelled");

        let is_escape = reason
            .as_deref()
            .is_some_and(|r| r.trim().eq_ignore_ascii_case("escape"));
        let latched = if is_escape {
            self.kill_switch.record_escape(Instant::now())
        } else {
            self.kill_switch.is_stopped()
        };

        let (state, detail) = if latched {
            (
                DaemonState::Paused,
                Some(
                    self.kill_switch
                        .reason()
                        .unwrap_or_else(|| "Kill switch engaged".to_string()),
                ),
            )
        } else {
            (
                DaemonState::Idle,
                Some(match reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(r) => format!("Stopped ({r})"),
                    None => "Stopped".to_string(),
                }),
            )
        };
        self.set_state(state, detail);
        (new_epoch, latched)
    }

    fn cancel_in_flight(&self, confirm_reason: &str) -> u64 {
        let new_epoch = self.bump_epoch();
        let (prev_turn, prev_ptt) = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            (rt.active_turn.take(), rt.ptt.take())
        };
        if let Some(handle) = prev_turn {
            handle.abort();
        }
        if let Some(mut ptt) = prev_ptt {
            if let Some(tx) = ptt.stop_tx.take() {
                let _ = tx.send(());
            }
            ptt.task.abort();
        }
        self.cancel_pending_confirm(confirm_reason);
        self.emit(DaemonEvent::OverlayClear);
        self.unpark_bar();
        new_epoch
    }

    /// Captures current frame metadata + active window without running any action.
    pub async fn observe(&self) -> Result<ObserveResult, String> {
        let was_visible = {
            let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.bar_visible
        };
        if was_visible && self.config.park_bar_during_capture {
            self.park_bar();
            if self.settle_before_capture_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.settle_before_capture_ms)).await;
            }
        }

        let frame_res = self
            .driver
            .capture_frame(self.config.vision.max_image_edge, self.config.vision.jpeg_quality)
            .await;
        let active_window = self.driver.active_window().await.ok().flatten();

        if was_visible {
            self.unpark_bar();
        }

        let frame = frame_res.map_err(|e| format!("failed capturing screen frame: {e}"))?;
        Ok(ObserveResult {
            width: frame.width,
            height: frame.height,
            hash: frame.hash,
            jpeg_bytes_len: frame.jpeg_bytes.len(),
            monitor: frame.monitor,
            active_window,
        })
    }

    /// Starts Push-to-Talk recording via PipeWire and streams ~10 Hz `AudioLevel` events.
    pub async fn ptt_start(self: &Arc<Self>) -> Result<u64, String> {
        let my_epoch = self.cancel_in_flight("cancelled");
        self.kill_switch.reset();

        if !self.stt.is_enabled() && !self.planner.supports_direct_audio() {
            let msg = "STT is disabled in config ([stt].kind = \"none\")".to_string();
            self.set_state(DaemonState::Error, Some(msg.clone()));
            self.emit(DaemonEvent::Error {
                message: msg.clone(),
            });
            return Err(msg);
        }

        let mut recorder = PipeWireRecorder::start().map_err(|e| {
            let msg = format!("failed starting PipeWire recording: {e}");
            self.set_state(DaemonState::Error, Some(msg.clone()));
            self.emit(DaemonEvent::Error {
                message: msg.clone(),
            });
            msg
        })?;

        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (wav_tx, wav_rx) = oneshot::channel::<Option<(Vec<u8>, u64)>>();
        let orch = Arc::clone(self);

        let voice_cfg = self.config.voice.clone();
        let task = tokio::spawn(async move {
            let mut buffer = PttBuffer::new();
            let mut last_emit = Instant::now()
                .checked_sub(Duration::from_millis(AUDIO_LEVEL_EMIT_INTERVAL_MS))
                .unwrap_or_else(Instant::now);

            let base_thresh = voice_cfg.vad_threshold.max(80.0);
            let onset_blocks = (voice_cfg.onset_ms / 20).max(1) as usize;
            let silence_blocks = (voice_cfg.silence_ms / 20).max(5) as usize;
            let min_speech_blocks = (voice_cfg.min_speech_ms / 20).max(3) as usize;
            let no_speech_blocks = (voice_cfg.no_speech_timeout_ms / 20) as usize;

            let mut noise_floor: f32 = 0.0;
            let mut noise_samples: usize = 0;
            let mut onset_streak: usize = 0;
            let mut speech_started = false;
            let mut speech_blocks: usize = 0;
            let mut quiet_streak: usize = 0;
            let mut total_blocks: usize = 0;
            let mut auto_sent = false;
            let mut timed_out_silent = false;

            loop {
                if orch.is_stale(my_epoch) {
                    recorder.stop().await;
                    let _ = wav_tx.send(None);
                    return;
                }
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => {
                        break;
                    }
                    maybe_block = recorder.next_block() => {
                        match maybe_block {
                            Some(block) => {
                                total_blocks += 1;
                                let raw_rms = block_rms(&block);
                                let effective_thresh = if noise_samples >= 5 {
                                    base_thresh.max(noise_floor * 2.6)
                                } else {
                                    base_thresh
                                };
                                let speaking = raw_rms >= effective_thresh;
                                if !speaking && !speech_started {
                                    let clamped = raw_rms.min(2_500.0);
                                    if noise_samples == 0 {
                                        noise_floor = clamped;
                                    } else {
                                        noise_floor = noise_floor * 0.92 + clamped * 0.08;
                                    }
                                    noise_samples += 1;
                                }

                                // Normalize PCM16 RMS into [0.0, 1.0] for the UI audio meter.
                                let norm_rms = (raw_rms / 32_768.0).clamp(0.0, 1.0);
                                let pushed = buffer.push_block(&block);
                                if last_emit.elapsed() >= Duration::from_millis(AUDIO_LEVEL_EMIT_INTERVAL_MS) {
                                    orch.emit(DaemonEvent::AudioLevel { rms: norm_rms, speaking });
                                    last_emit = Instant::now();
                                }

                                if voice_cfg.auto_send_on_silence {
                                    if !speech_started {
                                        if speaking {
                                            onset_streak += 1;
                                            if onset_streak >= onset_blocks {
                                                speech_started = true;
                                                speech_blocks = onset_streak;
                                                quiet_streak = 0;
                                            }
                                        } else {
                                            onset_streak = 0;
                                            if no_speech_blocks > 0 && total_blocks >= no_speech_blocks {
                                                timed_out_silent = true;
                                                break;
                                            }
                                        }
                                    } else if speaking {
                                        speech_blocks += 1;
                                        quiet_streak = 0;
                                    } else {
                                        quiet_streak += 1;
                                        if speech_blocks >= min_speech_blocks && quiet_streak >= silence_blocks {
                                            auto_sent = true;
                                            break;
                                        }
                                    }
                                }

                                if !pushed {
                                    if speech_started && speech_blocks >= min_speech_blocks && voice_cfg.auto_send_on_silence {
                                        auto_sent = true;
                                    }
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                }
            }

            recorder.stop().await;
            if orch.is_stale(my_epoch) {
                let _ = wav_tx.send(None);
                return;
            }

            if timed_out_silent {
                {
                    let mut rt = orch.runtime.lock().unwrap_or_else(|e| e.into_inner());
                    if rt.ptt.as_ref().is_some_and(|p| p.epoch == my_epoch) {
                        rt.ptt = None;
                    }
                }
                let _ = wav_tx.send(None);
                orch.set_state(DaemonState::Idle, Some("No speech detected".to_string()));
                return;
            }

            if auto_sent && !buffer.is_empty() {
                let duration_ms = buffer.duration_ms();
                let wav = buffer.finish_wav();
                let claimed = {
                    let mut rt = orch.runtime.lock().unwrap_or_else(|e| e.into_inner());
                    if rt.ptt.as_ref().is_some_and(|p| p.epoch == my_epoch) {
                        rt.ptt = None;
                        true
                    } else {
                        false
                    }
                };
                if claimed {
                    tracing::info!(
                        epoch = my_epoch,
                        duration_ms,
                        wav_bytes = wav.len(),
                        "Silence detected; auto-sending voice utterance"
                    );
                    let _ = wav_tx.send(None);
                    let orch_run = Arc::clone(&orch);
                    let handle = tokio::spawn(async move {
                        orch_run.transcribe_and_run(my_epoch, wav).await;
                    });
                    orch.store_active_turn(handle);
                    return;
                }
                let _ = wav_tx.send(Some((wav, duration_ms)));
                return;
            }

            if buffer.is_empty() {
                let _ = wav_tx.send(None);
            } else {
                let duration_ms = buffer.duration_ms();
                let wav = buffer.finish_wav();
                let _ = wav_tx.send(Some((wav, duration_ms)));
            }
        });

        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.ptt = Some(ActivePtt {
                epoch: my_epoch,
                stop_tx: Some(stop_tx),
                wav_rx,
                task,
            });
        }
        self.set_state(DaemonState::Listening, Some("Listening…".to_string()));
        tracing::info!(epoch = my_epoch, "PTT recording started");
        Ok(my_epoch)
    }

    /// Stops Push-to-Talk recording, transcribes WAV via `SttBackend`, and dispatches the
    /// resulting non-empty transcript into the turn orchestrator.
    pub async fn ptt_stop(self: &Arc<Self>) -> Result<(u64, u64), String> {
        let active_ptt = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.ptt.take()
        };

        let Some(mut ptt) = active_ptt else {
            return Ok((self.current_epoch(), 0));
        };

        if let Some(tx) = ptt.stop_tx.take() {
            let _ = tx.send(());
        }

        let captured = tokio::time::timeout(Duration::from_secs(3), ptt.wav_rx)
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();

        let my_epoch = ptt.epoch;
        if self.is_stale(my_epoch) {
            return Ok((my_epoch, 0));
        }

        let Some((wav, duration_ms)) = captured else {
            tracing::info!(epoch = my_epoch, "PTT stopped with no audio captured");
            self.set_state(DaemonState::Idle, Some("No audio captured".to_string()));
            return Ok((my_epoch, 0));
        };
        tracing::info!(
            epoch = my_epoch,
            duration_ms,
            wav_bytes = wav.len(),
            "PTT stopped; dispatching transcription"
        );

        let orch = Arc::clone(self);
        let handle = tokio::spawn(async move {
            orch.transcribe_and_run(my_epoch, wav).await;
        });

        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = rt.active_turn.replace(handle) {
                prev.abort();
            }
        }

        Ok((my_epoch, duration_ms))
    }

    async fn transcribe_and_run(self: &Arc<Self>, my_epoch: u64, wav: Vec<u8>) {
        if self.is_stale(my_epoch) {
            return;
        }
        // Native omni-audio planners (e.g. Swooplet-Omni-2B) can consume WAV clips
        // directly when external STT is disabled (`[stt].kind = "none"`).
        if !self.stt.is_enabled() && self.planner.supports_direct_audio() {
            let label = "(voice audio)".to_string();
            {
                let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.last_transcript = Some(label.clone());
            }
            self.emit(DaemonEvent::Transcript {
                text: label,
                source: self.planner.label(),
                latency_ms: 0,
            });
            let _ = self
                .execute_prompt_with_audio_for_epoch(my_epoch, String::new(), Some(wav), None)
                .await;
            return;
        }
        self.set_state(DaemonState::Transcribing, Some("Transcribing…".to_string()));

        let t0 = Instant::now();
        let stt_res = self.stt.transcribe_wav(&wav).await;
        let latency_ms = t0.elapsed().as_millis() as u64;

        if self.is_stale(my_epoch) {
            return;
        }

        match stt_res {
            Ok(raw_text) => {
                let text = raw_text.trim().to_string();
                if text.is_empty() {
                    tracing::info!(epoch = my_epoch, latency_ms, "STT returned empty transcript");
                    self.set_state(DaemonState::Idle, Some("No speech detected".to_string()));
                    return;
                }
                tracing::info!(
                    epoch = my_epoch,
                    latency_ms,
                    transcript = %text,
                    "STT transcription complete"
                );
                {
                    let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
                    rt.last_transcript = Some(text.clone());
                }
                self.emit(DaemonEvent::Transcript {
                    text: text.clone(),
                    source: self.stt.label(),
                    latency_ms,
                });
                let _ = self.execute_prompt_for_epoch(my_epoch, text, None).await;
            }
            Err(err) => {
                let msg = format!("STT transcription failed: {err}");
                tracing::warn!(epoch = my_epoch, latency_ms, error = %msg, "STT failed");
                self.set_state(DaemonState::Error, Some(msg.clone()));
                self.emit(DaemonEvent::Error { message: msg });
            }
        }
    }

    /// Spawns a prompt turn asynchronously on the daemon without blocking the caller
    /// (used for subscribed UI connections so `ConfirmReply`/`Stop` remain readable).
    pub fn spawn_prompt(
        self: &Arc<Self>,
        text: String,
        explicit_pointing: Option<bool>,
    ) -> u64 {
        let my_epoch = self.prepare_new_turn(Some(text.clone()));
        let orch = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let _ = orch
                .execute_prompt_for_epoch(my_epoch, text, explicit_pointing)
                .await;
        });
        self.store_active_turn(handle);
        my_epoch
    }

    /// Runs a prompt turn as the daemon's active cancellable turn and awaits its outcome
    /// (used for one-shot CLI / MCP callers and tests).
    pub async fn run_prompt(
        self: &Arc<Self>,
        text: String,
        explicit_pointing: Option<bool>,
    ) -> TurnOutcome {
        let my_epoch = self.prepare_new_turn(Some(text.clone()));
        let (tx, rx) = oneshot::channel();
        let orch = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let outcome = orch
                .execute_prompt_for_epoch(my_epoch, text, explicit_pointing)
                .await;
            let _ = tx.send(outcome);
        });
        self.store_active_turn(handle);

        match rx.await {
            Ok(outcome) => outcome,
            Err(_) => TurnOutcome {
                epoch: my_epoch,
                ok: false,
                answer: None,
                steps_executed: 0,
                via: "cancelled".to_string(),
                clocks: SixClocks::default(),
                error: Some("turn cancelled".to_string()),
            },
        }
    }

    /// Spawns a direct typed-step batch asynchronously.
    pub fn spawn_act(
        self: &Arc<Self>,
        steps: Vec<ActionStep>,
        explicit_pointing: Option<bool>,
    ) -> u64 {
        let my_epoch = self.prepare_new_turn(None);
        let orch = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let _ = orch
                .execute_act_for_epoch(my_epoch, steps, explicit_pointing)
                .await;
        });
        self.store_active_turn(handle);
        my_epoch
    }

    /// Runs a direct typed-step batch as the active cancellable turn and awaits its outcome.
    pub async fn run_act(
        self: &Arc<Self>,
        steps: Vec<ActionStep>,
        explicit_pointing: Option<bool>,
    ) -> TurnOutcome {
        let my_epoch = self.prepare_new_turn(None);
        let (tx, rx) = oneshot::channel();
        let orch = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let outcome = orch
                .execute_act_for_epoch(my_epoch, steps, explicit_pointing)
                .await;
            let _ = tx.send(outcome);
        });
        self.store_active_turn(handle);

        match rx.await {
            Ok(outcome) => outcome,
            Err(_) => TurnOutcome {
                epoch: my_epoch,
                ok: false,
                answer: None,
                steps_executed: 0,
                via: "cancelled".to_string(),
                clocks: SixClocks::default(),
                error: Some("turn cancelled".to_string()),
            },
        }
    }

    fn prepare_new_turn(&self, transcript: Option<String>) -> u64 {
        let my_epoch = self.cancel_in_flight("cancelled");
        self.kill_switch.reset();
        if let Some(t) = transcript {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.last_transcript = Some(t);
        }
        my_epoch
    }

    fn store_active_turn(&self, handle: JoinHandle<()>) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = rt.active_turn.replace(handle) {
            prev.abort();
        }
    }

    async fn execute_act_for_epoch(
        &self,
        my_epoch: u64,
        steps: Vec<ActionStep>,
        explicit_pointing: Option<bool>,
    ) -> TurnOutcome {
        let mode = self.current_mode();
        let pointing_only = explicit_pointing.unwrap_or(false);
        let mut clocks = SixClocks::default();
        let prompt_desc = steps
            .iter()
            .map(ActionStep::short_description)
            .collect::<Vec<_>>()
            .join("; ");

        if let Err(err) = validate_batch_with_apps(&steps, mode, pointing_only, &self.config.apps) {
            return self.finalize_error(my_epoch, mode, &prompt_desc, "act", clocks, 0, err.to_string());
        }

        let initial_window = self.driver.active_window().await.ok().flatten();
        let safety_ctx = format!(
            "direct act | window: {}",
            window_label(initial_window.as_ref()).as_deref().unwrap_or("none")
        );

        let mut pre_cursor = if mode == ExecutionMode::Drive && steps.iter().any(|s| !s.is_overlay_only())
        {
            self.driver.cursor_pos().await.ok()
        } else {
            None
        };

        match self
            .check_safety_and_confirm(my_epoch, &steps, &safety_ctx, &prompt_desc)
            .await
        {
            Ok(confirmed_interactively) => {
                if confirmed_interactively && pre_cursor.is_some() {
                    // User may have moved the pointer to click Approve; re-anchor guard now.
                    pre_cursor = self.driver.cursor_pos().await.ok();
                }
            }
            Err(abort) => {
                return self.handle_abort(my_epoch, mode, &prompt_desc, "act", clocks, 0, abort);
            }
        }

        if self.is_stale(my_epoch) {
            return self.handle_abort(
                my_epoch,
                mode,
                &prompt_desc,
                "act",
                clocks,
                0,
                TurnAbort::Cancelled("cancelled".to_string()),
            );
        }

        let monitor = if mode != ExecutionMode::DryRun && steps.iter().any(|s| !s.is_overlay_only())
        {
            match self.driver.focused_monitor().await {
                Ok(m) => Some(m),
                Err(e) => {
                    return self.finalize_error(
                        my_epoch,
                        mode,
                        &prompt_desc,
                        "act",
                        clocks,
                        0,
                        format!("failed reading focused monitor: {e}"),
                    );
                }
            }
        } else {
            None
        };

        let t_disp = Instant::now();
        let exec_res = self
            .execute_steps(my_epoch, &steps, mode, monitor.as_ref(), pre_cursor)
            .await;
        clocks.disp_ms += t_disp.elapsed().as_millis() as u64;

        match exec_res {
            Ok((executed, _)) => {
                let answer = if mode == ExecutionMode::DryRun {
                    format!("Dry-run validated {} step(s): {prompt_desc}", steps.len())
                } else {
                    format!("Executed {} step(s)", executed.len())
                };
                self.finalize_success(
                    my_epoch,
                    mode,
                    &prompt_desc,
                    "act",
                    clocks,
                    executed.len(),
                    Some(answer),
                )
            }
            Err(abort) => {
                let executed = match &abort {
                    TurnAbort::Takeover { executed } => *executed,
                    _ => 0,
                };
                self.handle_abort(my_epoch, mode, &prompt_desc, "act", clocks, executed, abort)
            }
        }
    }

    async fn execute_prompt_for_epoch(
        &self,
        my_epoch: u64,
        text: String,
        explicit_pointing: Option<bool>,
    ) -> TurnOutcome {
        self.execute_prompt_with_audio_for_epoch(my_epoch, text, None, explicit_pointing)
            .await
    }

    async fn execute_prompt_with_audio_for_epoch(
        &self,
        my_epoch: u64,
        text: String,
        audio_wav: Option<Vec<u8>>,
        explicit_pointing: Option<bool>,
    ) -> TurnOutcome {
        let trimmed = text.trim().to_string();
        let has_audio = audio_wav.as_deref().is_some_and(|w| !w.is_empty());
        let mode = self.current_mode();
        if trimmed.is_empty() && !has_audio {
            return self.finalize_error(
                my_epoch,
                mode,
                &trimmed,
                "empty",
                SixClocks::default(),
                0,
                "prompt cannot be empty".to_string(),
            );
        }

        let pointing_only = explicit_pointing.unwrap_or_else(|| {
            if trimmed.is_empty() {
                false
            } else {
                is_pointing_prompt(&trimmed)
            }
        });

        // -----------------------------------------------------------------
        // Stage A: Zero-Screenshot Local FastPath
        // -----------------------------------------------------------------
        let fp_match = if trimmed.is_empty() {
            None
        } else {
            let mut matcher = self.fastpath.lock().unwrap_or_else(|e| e.into_inner());
            matcher.match_command(&trimmed)
        };

        if let Some(matched) = fp_match {
            let mut clocks = SixClocks::default();
            if let Err(err) =
                validate_batch_with_apps(&matched.steps, mode, pointing_only, &self.config.apps)
            {
                return self.finalize_error(
                    my_epoch,
                    mode,
                    &trimmed,
                    "fastpath",
                    clocks,
                    0,
                    err.to_string(),
                );
            }

            let active_win = self.driver.active_window().await.ok().flatten();
            let safety_ctx = format!(
                "prompt: {trimmed} | rule: {} | window: {}",
                matched.rule,
                window_label(active_win.as_ref()).as_deref().unwrap_or("none")
            );

            match self
                .check_safety_and_confirm(my_epoch, &matched.steps, &safety_ctx, &trimmed)
                .await
            {
                Ok(_) => {}
                Err(abort) => {
                    return self.handle_abort(
                        my_epoch,
                        mode,
                        &trimmed,
                        "fastpath",
                        clocks,
                        0,
                        abort,
                    );
                }
            }

            if self.is_stale(my_epoch) {
                return self.handle_abort(
                    my_epoch,
                    mode,
                    &trimmed,
                    "fastpath",
                    clocks,
                    0,
                    TurnAbort::Cancelled("cancelled".to_string()),
                );
            }

            let monitor = if mode != ExecutionMode::DryRun
                && matched.steps.iter().any(|s| !s.is_overlay_only())
            {
                match self.driver.focused_monitor().await {
                    Ok(m) => Some(m),
                    Err(e) => {
                        return self.finalize_error(
                            my_epoch,
                            mode,
                            &trimmed,
                            "fastpath",
                            clocks,
                            0,
                            format!("failed querying focused monitor: {e}"),
                        );
                    }
                }
            } else {
                None
            };

            self.set_state(DaemonState::Acting, Some(format!("FastPath: {}", matched.rule)));
            tracing::info!(
                epoch = my_epoch,
                mode = %mode,
                rule = %matched.rule,
                steps = matched.steps.len(),
                "fastpath executing"
            );
            let fp_mutating = mode == ExecutionMode::Drive
                && matched.steps.iter().any(ActionStep::is_mutating);
            if fp_mutating {
                self.park_bar();
                if batch_needs_focus_restore(&matched.steps)
                    && let Some(ref win) = active_win
                    && !win.address.is_empty()
                {
                    let _ = self.driver.restore_window(&win.address).await;
                }
            }
            // Only guard pointer takeover on FastPath batches that drive the pointer or
            // keyboard across multiple steps; moving the mouse must never abort a simple
            // workspace switch, window op, or app launch.
            let fp_needs_pointer_guard = mode == ExecutionMode::Drive
                && matched.steps.len() > 1
                && matched.steps.iter().any(|s| !s.is_overlay_only());
            let pre_cursor = if fp_needs_pointer_guard {
                self.driver.cursor_pos().await.ok()
            } else {
                None
            };
            let t_disp = Instant::now();
            let exec_res = self
                .execute_steps(my_epoch, &matched.steps, mode, monitor.as_ref(), pre_cursor)
                .await;
            clocks.disp_ms += t_disp.elapsed().as_millis() as u64;
            if fp_mutating {
                self.unpark_bar();
            }

            return match exec_res {
                Ok((executed, _)) => {
                    let answer = if mode == ExecutionMode::DryRun {
                        let desc = matched
                            .steps
                            .iter()
                            .map(ActionStep::short_description)
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("Dry-run fastpath ({}): {desc}", matched.rule)
                    } else {
                        format!("FastPath: {}", matched.rule)
                    };
                    self.finalize_success(
                        my_epoch,
                        mode,
                        &trimmed,
                        "fastpath",
                        clocks,
                        executed.len(),
                        Some(answer),
                    )
                }
                Err(abort) => {
                    let executed = match &abort {
                        TurnAbort::Takeover { executed } => *executed,
                        _ => 0,
                    };
                    self.handle_abort(my_epoch, mode, &trimmed, "fastpath", clocks, executed, abort)
                }
            };
        }

        // -----------------------------------------------------------------
        // Stage B: Multimodal Vision + Action Loop
        // -----------------------------------------------------------------
        {
            let mut matcher = self.fastpath.lock().unwrap_or_else(|e| e.into_inner());
            matcher.clear_repeat();
        }

        let via = self.planner.label();
        let mut clocks = SixClocks::default();
        let mut history = TurnHistory::new();
        let mut total_steps_executed: usize = 0;
        let mut last_answer: Option<String> = None;
        let mut prev_diff_grid: Option<Vec<u8>> = None;

        let max_rounds = self.config.vision.max_rounds.max(1);
        let mut active_prompt = trimmed.clone();
        let mut pending_audio = audio_wav;

        self.set_state(DaemonState::Thinking, Some("Observing screen…".to_string()));
        tracing::info!(
            epoch = my_epoch,
            mode = %mode,
            pointing_only,
            prompt = %trimmed,
            "starting vision turn"
        );

        for round in 0..max_rounds {
            if self.is_stale(my_epoch) {
                self.unpark_bar();
                return self.handle_abort(
                    my_epoch,
                    mode,
                    &trimmed,
                    &via,
                    clocks,
                    total_steps_executed,
                    TurnAbort::Cancelled("cancelled".to_string()),
                );
            }

            // Optionally park floating bar during screenshot capture (off by default to prevent flicker).
            if self.config.park_bar_during_capture {
                self.park_bar();
                if self.settle_before_capture_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(self.settle_before_capture_ms)).await;
                }
            }
            if self.is_stale(my_epoch) {
                self.unpark_bar();
                return self.handle_abort(
                    my_epoch,
                    mode,
                    &trimmed,
                    &via,
                    clocks,
                    total_steps_executed,
                    TurnAbort::Cancelled("cancelled".to_string()),
                );
            }

            let t_obs = Instant::now();
            let frame = match self
                .driver
                .capture_frame(
                    self.config.vision.max_image_edge,
                    self.config.vision.jpeg_quality,
                )
                .await
            {
                Ok(f) => f,
                Err(err) => {
                    self.unpark_bar();
                    return self.finalize_error(
                        my_epoch,
                        mode,
                        &trimmed,
                        &via,
                        clocks,
                        total_steps_executed,
                        format!("screen capture failed: {err}"),
                    );
                }
            };
            clocks.obs_ms += t_obs.elapsed().as_millis() as u64;
            self.unpark_bar();

            let diff_ratio = prev_diff_grid
                .as_deref()
                .map(|prev| changed_ratio(prev, &frame.diff_grid));
            prev_diff_grid = Some(frame.diff_grid.clone());

            if self.is_stale(my_epoch) {
                return self.handle_abort(
                    my_epoch,
                    mode,
                    &trimmed,
                    &via,
                    clocks,
                    total_steps_executed,
                    TurnAbort::Cancelled("cancelled".to_string()),
                );
            }

            let active_win = self.driver.active_window().await.ok().flatten();
            let active_win_label = window_label(active_win.as_ref());
            let active_addr = active_win.as_ref().map(|w| w.address.as_str());
            let visible_windows = self
                .driver
                .visible_windows()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|w| format_visible_window(&w, &frame.monitor, active_addr))
                .collect::<Vec<_>>();

            let req = PlanRequest {
                prompt: active_prompt.clone(),
                jpeg_bytes: frame.jpeg_bytes,
                audio_wav: pending_audio.take(),
                screen_width: frame.width,
                screen_height: frame.height,
                active_window: active_win_label.clone(),
                visible_windows,
                mode,
                pointing_only,
                extra_apps: self.config.apps.clone(),
            };

            self.set_state(
                DaemonState::Thinking,
                Some(format!(
                    "Thinking ({}×{}, round {}/{})…",
                    frame.width,
                    frame.height,
                    round + 1,
                    max_rounds
                )),
            );

            let t_inf = Instant::now();
            let mut plan = match self.planner.plan_turn(&req, &history).await {
                Ok(p) => p,
                Err(ProviderError::InvalidResponse(first_err)) if self.planner.expects_json() => {
                    tracing::warn!(
                        epoch = my_epoch,
                        round = round + 1,
                        error = %first_err,
                        "vision planner returned malformed output; retrying once"
                    );
                    let mut retry_hist = history.clone();
                    retry_hist.push_message(
                        "user",
                        "Your previous reply was not valid JSON. Reply with ONLY one valid JSON object matching the schema: {\"answer\":\"...\",\"done\":true,\"steps\":[...]}",
                    );
                    match self.planner.plan_turn(&req, &retry_hist).await {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(
                                epoch = my_epoch,
                                round = round + 1,
                                error = %err,
                                "vision planner failed after retry"
                            );
                            return self.finalize_error(
                                my_epoch,
                                mode,
                                &trimmed,
                                &via,
                                clocks,
                                total_steps_executed,
                                format!("vision planner failed: {err}"),
                            );
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        epoch = my_epoch,
                        round = round + 1,
                        error = %err,
                        "vision planner failed"
                    );
                    return self.finalize_error(
                        my_epoch,
                        mode,
                        &trimmed,
                        &via,
                        clocks,
                        total_steps_executed,
                        format!("vision planner failed: {err}"),
                    );
                }
            };
            clocks.inf_ms += t_inf.elapsed().as_millis() as u64;
            let planned_steps_summary = plan
                .steps
                .iter()
                .map(ActionStep::short_description)
                .collect::<Vec<_>>()
                .join(", ");
            tracing::info!(
                epoch = my_epoch,
                round = round + 1,
                inf_ms = clocks.inf_ms,
                steps = plan.steps.len(),
                planned = %planned_steps_summary,
                done = plan.done,
                answer = %plan.answer,
                "vision plan received"
            );

            if self.is_stale(my_epoch) {
                return self.handle_abort(
                    my_epoch,
                    mode,
                    &trimmed,
                    &via,
                    clocks,
                    total_steps_executed,
                    TurnAbort::Cancelled("cancelled".to_string()),
                );
            }

            history.suppress_duplicate_if_needed(&mut plan);

            if !plan.answer.trim().is_empty() {
                last_answer = Some(plan.answer.trim().to_string());
            }

            if plan.steps.is_empty() {
                break;
            }

            // Atomic validation (enforces closed 16-action schema, pointing-never-clicks,
            // guide mode, coordinate bounds, and open allowlist + user extra_apps).
            if let Err(err) =
                validate_batch_with_apps(&plan.steps, mode, pointing_only, &self.config.apps)
            {
                return self.finalize_error(
                    my_epoch,
                    mode,
                    &trimmed,
                    &via,
                    clocks,
                    total_steps_executed,
                    err.to_string(),
                );
            }

            // Host-enforced 3-stage SafetyGate + fail-closed UI confirmation.
            let safety_ctx = format!(
                "prompt: {trimmed} | window: {} | plan: {}",
                active_win_label.as_deref().unwrap_or("none"),
                plan.answer
            );
            match self
                .check_safety_and_confirm(my_epoch, &plan.steps, &safety_ctx, &trimmed)
                .await
            {
                Ok(_) => {}
                Err(abort) => {
                    return self.handle_abort(
                        my_epoch,
                        mode,
                        &trimmed,
                        &via,
                        clocks,
                        total_steps_executed,
                        abort,
                    );
                }
            }

            if self.is_stale(my_epoch) {
                return self.handle_abort(
                    my_epoch,
                    mode,
                    &trimmed,
                    &via,
                    clocks,
                    total_steps_executed,
                    TurnAbort::Cancelled("cancelled".to_string()),
                );
            }

            let step_summary = plan
                .steps
                .iter()
                .map(ActionStep::short_description)
                .collect::<Vec<_>>()
                .join(", ");

            // Restore the CURRENT round's active window focus ONLY for keyboard/window-targeted
            // steps (never steal focus back across workspaces or before clicking another window).
            let has_mutating = plan.steps.iter().any(ActionStep::is_mutating);
            let park_for_act = mode == ExecutionMode::Drive && has_mutating;
            if park_for_act {
                self.park_bar();
                if batch_needs_focus_restore(&plan.steps)
                    && let Some(ref win) = active_win
                    && !win.address.is_empty()
                {
                    let _ = self.driver.restore_window(&win.address).await;
                }
            }

            // Anchor cooperative InputGuard immediately before execution (after VLM
            // thinking and any confirmation dialog) so natural hand movement off the
            // floating bar while waiting for the model never causes false takeovers.
            let pre_cursor = if !pointing_only && mode == ExecutionMode::Drive {
                self.driver.cursor_pos().await.ok()
            } else {
                None
            };

            self.set_state(
                DaemonState::Acting,
                Some(format!("Acting: {step_summary}")),
            );

            let t_disp = Instant::now();
            let exec_res = self
                .execute_steps(my_epoch, &plan.steps, mode, Some(&frame.monitor), pre_cursor)
                .await;
            clocks.disp_ms += t_disp.elapsed().as_millis() as u64;
            if park_for_act {
                self.unpark_bar();
            }

            let (executed_steps, _had_mutating_exec) = match exec_res {
                Ok(pair) => pair,
                Err(abort) => {
                    let extra_executed = match &abort {
                        TurnAbort::Takeover { executed } => *executed,
                        _ => 0,
                    };
                    return self.handle_abort(
                        my_epoch,
                        mode,
                        &trimmed,
                        &via,
                        clocks,
                        total_steps_executed + extra_executed,
                        abort,
                    );
                }
            };
            total_steps_executed += executed_steps.len();

            // Record text-only round summary into TurnHistory (zero base64 retained!).
            let user_summary = match diff_ratio {
                Some(r) => format!("round {}: {trimmed} (prev_diff={r:.3})", round + 1),
                None => format!("round {}: {trimmed}", round + 1),
            };
            let assistant_summary = format!("answer={} | steps=[{step_summary}]", plan.answer);
            history.push_turn(user_summary, assistant_summary, Some(&plan.steps));

            if mode == ExecutionMode::DryRun {
                if last_answer.is_none() {
                    last_answer = Some(format!("Dry-run planned: {step_summary}"));
                }
                break;
            }

            if pointing_only || mode == ExecutionMode::Guide {
                break;
            }

            if plan.done {
                break;
            }
            if let Some(next_p) = plan.next_prompt.take() {
                let next_trimmed = next_p.trim();
                if !next_trimmed.is_empty() {
                    active_prompt = next_trimmed.to_string();
                }
            }

            // Give browsers/SPAs time to apply a click/key/scroll before capturing the next round's
            // screenshot, avoiding stale frames that trigger phantom re-clicks.
            let already_waited = matches!(
                plan.steps.last(),
                Some(ActionStep::Wait { .. } | ActionStep::Workspace { .. } | ActionStep::Open { .. })
            );
            if round + 1 < max_rounds && has_mutating && !already_waited {
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        }

        self.unpark_bar();
        self.finalize_success(
            my_epoch,
            mode,
            &trimmed,
            &via,
            clocks,
            total_steps_executed,
            last_answer,
        )
    }

    fn current_mode(&self) -> ExecutionMode {
        self.runtime.lock().unwrap_or_else(|e| e.into_inner()).mode
    }

    async fn check_safety_and_confirm(
        &self,
        my_epoch: u64,
        steps: &[ActionStep],
        safety_ctx: &str,
        summary_hint: &str,
    ) -> Result<bool, TurnAbort> {
        let verdict = self
            .safety_gate
            .assess_batch(steps, safety_ctx, Some(self.decider.as_ref()))
            .await;

        if self.is_stale(my_epoch) {
            return Err(TurnAbort::Cancelled("cancelled".to_string()));
        }

        match verdict {
            Verdict::Allow => Ok(false),
            Verdict::Deny { reason } => Err(TurnAbort::Denied(format!(
                "action denied by safety gate: {reason}"
            ))),
            Verdict::Confirm { reason, risk_score } => {
                self.await_user_confirmation(my_epoch, steps, summary_hint, reason, risk_score)
                    .await?;
                Ok(true)
            }
        }
    }

    async fn await_user_confirmation(
        &self,
        my_epoch: u64,
        steps: &[ActionStep],
        summary_hint: &str,
        reason: String,
        risk_score: f32,
    ) -> Result<(), TurnAbort> {
        let confirm_id = Uuid::new_v4().to_string();

        // Fail closed immediately when no UI subscriber is connected.
        if self.ui_subscriber_count() == 0 {
            let deny_reason = "confirmation required but no UI connected (fail-closed)".to_string();
            self.emit(DaemonEvent::ConfirmResolved {
                id: confirm_id,
                approved: false,
                reason: deny_reason.clone(),
            });
            return Err(TurnAbort::Denied(deny_reason));
        }

        // Unpark bar so the user can see and interact with the confirm card.
        self.unpark_for_confirm();

        let (tx, rx) = oneshot::channel::<(bool, String)>();
        {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.pending_confirm = Some(PendingConfirm {
                id: confirm_id.clone(),
                tx,
            });
            rt.state = DaemonState::Confirming;
            rt.detail = Some(reason.clone());
        }
        self.broadcast_status();

        let summary = if summary_hint.trim().is_empty() {
            steps
                .iter()
                .map(ActionStep::short_description)
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            summary_hint.trim().to_string()
        };

        let countdown_s = self.config.safety.confirm_countdown_s;
        self.emit(DaemonEvent::ConfirmRequest {
            id: confirm_id.clone(),
            summary,
            reason,
            risk_score,
            countdown_s,
            steps: steps.to_vec(),
        });

        let wait_dur = Duration::from_secs(u64::from(countdown_s))
            + Duration::from_millis(self.confirm_grace_ms);

        match tokio::time::timeout(wait_dur, rx).await {
            Ok(Ok((true, _))) => {
                if self.is_stale(my_epoch) {
                    Err(TurnAbort::Cancelled("cancelled".to_string()))
                } else {
                    Ok(())
                }
            }
            Ok(Ok((false, deny_reason))) => Err(TurnAbort::Denied(format!(
                "confirmation rejected: {deny_reason}"
            ))),
            Ok(Err(_)) => Err(TurnAbort::Cancelled("confirmation cancelled".to_string())),
            Err(_elapsed) => {
                let removed = {
                    let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
                    match rt.pending_confirm.as_ref() {
                        Some(p) if p.id == confirm_id => rt.pending_confirm.take(),
                        _ => None,
                    }
                };
                let timeout_reason = "confirmation timed out (fail-closed)".to_string();
                if let Some(p) = removed {
                    self.emit(DaemonEvent::ConfirmResolved {
                        id: p.id,
                        approved: false,
                        reason: timeout_reason.clone(),
                    });
                }
                Err(TurnAbort::Denied(timeout_reason))
            }
        }
    }

    async fn execute_steps(
        &self,
        my_epoch: u64,
        steps: &[ActionStep],
        mode: ExecutionMode,
        monitor: Option<&MonitorInfo>,
        pre_cursor: Option<CursorPos>,
    ) -> Result<(Vec<ActionStep>, bool), TurnAbort> {
        let mut executed = Vec::new();
        let mut had_mutating = false;

        let guard = InputGuard::new(self.config.pointer_mode);
        let mut expected_cursor = pre_cursor;
        let mut watch_state = pre_cursor.map(|pos| guard.watch(pos));
        let mut last_poll = Instant::now();

        for step in steps {
            if self.is_stale(my_epoch) {
                return Err(TurnAbort::Cancelled("cancelled".to_string()));
            }

            if let Some(mark) = action_step_to_overlay_mark(step) {
                self.emit(DaemonEvent::OverlayMark {
                    mark,
                    ttl_ms: OVERLAY_DEFAULT_TTL_MS,
                });
                executed.push(step.clone());
                continue;
            }

            if mode == ExecutionMode::DryRun {
                tracing::info!(step = %step.short_description(), "dry-run planned step");
                continue;
            }

            // Cooperative human takeover poll before every OS actuation step.
            if let Ok(observed) = self.driver.cursor_pos().await {
                match (watch_state.as_mut(), expected_cursor) {
                    (Some(ws), Some(exp)) => {
                        let dt_ms = last_poll.elapsed().as_millis() as u64;
                        last_poll = Instant::now();
                        if ws.check(observed, dt_ms) || guard.moved_during_action(exp, observed) {
                            self.trigger_human_takeover();
                            return Err(TurnAbort::Takeover {
                                executed: executed.len(),
                            });
                        }
                    }
                    _ => {
                        watch_state = Some(guard.watch(observed));
                        expected_cursor = Some(observed);
                        last_poll = Instant::now();
                    }
                }
            }

            if self.is_stale(my_epoch) {
                return Err(TurnAbort::Cancelled("cancelled".to_string()));
            }

            let mon = monitor.ok_or_else(|| {
                TurnAbort::Failed("missing focused monitor for desktop action".to_string())
            })?;

            self.driver
                .execute_step(step, mon)
                .await
                .map_err(|e| TurnAbort::Failed(format!("action execution failed: {e}")))?;

            if step.is_mutating() {
                had_mutating = true;
            }
            if let Some(next_pos) = expected_cursor_after_step(step, mon) {
                expected_cursor = Some(next_pos);
                if let Some(ws) = watch_state.as_mut() {
                    ws.reset(next_pos);
                } else {
                    watch_state = Some(guard.watch(next_pos));
                }
                last_poll = Instant::now();
            }

            executed.push(step.clone());
        }

        Ok((executed, had_mutating))
    }

    fn trigger_human_takeover(&self) {
        tracing::info!("human pointer takeover detected; pausing turn");
        let _ = self.bump_epoch();
        self.cancel_pending_confirm("human takeover");
        self.emit(DaemonEvent::OverlayClear);
        self.unpark_bar();
        self.set_state(
            DaemonState::Paused,
            Some("Paused · You took control".to_string()),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_success(
        &self,
        my_epoch: u64,
        mode: ExecutionMode,
        prompt: &str,
        via: &str,
        mut clocks: SixClocks,
        steps_executed: usize,
        answer: Option<String>,
    ) -> TurnOutcome {
        let t_fb = Instant::now();
        if !self.is_stale(my_epoch) {
            {
                let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.state = DaemonState::Idle;
                rt.detail = None;
                if let Some(ref ans) = answer {
                    rt.last_answer = Some(ans.clone());
                }
            }
            clocks.fb_ms = t_fb.elapsed().as_millis() as u64;
            self.emit(DaemonEvent::TurnFinished {
                epoch: my_epoch,
                answer: answer.clone(),
                steps_executed,
                via: via.to_string(),
                clocks: clocks.clone(),
            });
            self.broadcast_status();
        }

        self.write_run_log(RunLogEntry {
            timestamp: String::new(),
            epoch: my_epoch,
            mode,
            prompt: prompt.to_string(),
            answer: answer.clone(),
            via: via.to_string(),
            steps_executed,
            clocks: clocks.clone(),
            ok: true,
            error: None,
        });

        TurnOutcome {
            epoch: my_epoch,
            ok: true,
            answer,
            steps_executed,
            via: via.to_string(),
            clocks,
            error: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_error(
        &self,
        my_epoch: u64,
        mode: ExecutionMode,
        prompt: &str,
        via: &str,
        clocks: SixClocks,
        steps_executed: usize,
        error: String,
    ) -> TurnOutcome {
        if !self.is_stale(my_epoch) {
            self.set_state(DaemonState::Error, Some(error.clone()));
            self.emit(DaemonEvent::Error {
                message: error.clone(),
            });
        }

        self.write_run_log(RunLogEntry {
            timestamp: String::new(),
            epoch: my_epoch,
            mode,
            prompt: prompt.to_string(),
            answer: None,
            via: via.to_string(),
            steps_executed,
            clocks: clocks.clone(),
            ok: false,
            error: Some(error.clone()),
        });

        TurnOutcome {
            epoch: my_epoch,
            ok: false,
            answer: None,
            steps_executed,
            via: via.to_string(),
            clocks,
            error: Some(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_abort(
        &self,
        my_epoch: u64,
        mode: ExecutionMode,
        prompt: &str,
        via: &str,
        clocks: SixClocks,
        steps_executed: usize,
        abort: TurnAbort,
    ) -> TurnOutcome {
        match abort {
            TurnAbort::Cancelled(msg) => {
                self.write_run_log(RunLogEntry {
                    timestamp: String::new(),
                    epoch: my_epoch,
                    mode,
                    prompt: prompt.to_string(),
                    answer: None,
                    via: via.to_string(),
                    steps_executed,
                    clocks: clocks.clone(),
                    ok: false,
                    error: Some(msg.clone()),
                });
                TurnOutcome {
                    epoch: my_epoch,
                    ok: false,
                    answer: None,
                    steps_executed,
                    via: via.to_string(),
                    clocks,
                    error: Some(msg),
                }
            }
            TurnAbort::Takeover { .. } => {
                let msg = "Paused · You took control".to_string();
                self.write_run_log(RunLogEntry {
                    timestamp: String::new(),
                    epoch: my_epoch,
                    mode,
                    prompt: prompt.to_string(),
                    answer: None,
                    via: via.to_string(),
                    steps_executed,
                    clocks: clocks.clone(),
                    ok: false,
                    error: Some(msg.clone()),
                });
                TurnOutcome {
                    epoch: my_epoch,
                    ok: false,
                    answer: None,
                    steps_executed,
                    via: via.to_string(),
                    clocks,
                    error: Some(msg),
                }
            }
            TurnAbort::Denied(msg) | TurnAbort::Failed(msg) => {
                self.finalize_error(my_epoch, mode, prompt, via, clocks, steps_executed, msg)
            }
        }
    }

    fn write_run_log(&self, entry: RunLogEntry) {
        if let Err(err) = self.logger.record(entry) {
            tracing::warn!(error = %err, "failed writing six-clock telemetry entry");
        }
    }
}

fn action_step_to_overlay_mark(step: &ActionStep) -> Option<OverlayMarkSpec> {
    match step {
        ActionStep::Label { text, x, y } => Some(OverlayMarkSpec::Label {
            text: text.clone(),
            x: *x,
            y: *y,
        }),
        ActionStep::Box { x, y, w, h, label } => Some(OverlayMarkSpec::Box {
            x: *x,
            y: *y,
            w: *w,
            h: *h,
            label: label.clone(),
        }),
        ActionStep::Line { x1, y1, x2, y2 } => Some(OverlayMarkSpec::Line {
            x1: *x1,
            y1: *y1,
            x2: *x2,
            y2: *y2,
        }),
        _ => None,
    }
}

fn window_label(win: Option<&ActiveWindowInfo>) -> Option<String> {
    let w = win?;
    let title = w.title.trim();
    let class = w.class.trim();
    match (class.is_empty(), title.is_empty()) {
        (true, true) => None,
        (false, true) => Some(class.to_string()),
        (true, false) => Some(title.to_string()),
        (false, false) => Some(format!("{class} — {title}")),
    }
}

fn format_visible_window(
    win: &ActiveWindowInfo,
    mon: &MonitorInfo,
    active_addr: Option<&str>,
) -> Option<String> {
    let label = window_label(Some(win))?;
    let (log_w, log_h) = mon.logical_size();
    if log_w <= 0.0 || log_h <= 0.0 {
        return None;
    }
    let rel_x1 = (win.x - mon.x) as f64;
    let rel_y1 = (win.y - mon.y) as f64;
    let rel_x2 = rel_x1 + win.width.max(1) as f64;
    let rel_y2 = rel_y1 + win.height.max(1) as f64;
    // Skip windows completely outside the focused monitor.
    if rel_x2 <= 0.0 || rel_y2 <= 0.0 || rel_x1 >= log_w || rel_y1 >= log_h {
        return None;
    }
    let nx1 = ((rel_x1 / log_w) * 1000.0).clamp(0.0, 1000.0).round() as i32;
    let ny1 = ((rel_y1 / log_h) * 1000.0).clamp(0.0, 1000.0).round() as i32;
    let nx2 = ((rel_x2 / log_w) * 1000.0).clamp(0.0, 1000.0).round() as i32;
    let ny2 = ((rel_y2 / log_h) * 1000.0).clamp(0.0, 1000.0).round() as i32;
    let is_active = active_addr.is_some_and(|a| !a.is_empty() && a == win.address);
    let active_tag = if is_active { " [ACTIVE]" } else { "" };
    Some(format!("{label} (x={nx1}..{nx2}, y={ny1}..{ny2}){active_tag}"))
}

fn batch_needs_focus_restore(steps: &[ActionStep]) -> bool {
    for step in steps {
        match step {
            ActionStep::Click {
                x: Some(_),
                y: Some(_),
            }
            | ActionStep::DoubleClick {
                x: Some(_),
                y: Some(_),
            }
            | ActionStep::RightClick {
                x: Some(_),
                y: Some(_),
            }
            | ActionStep::Move { .. }
            | ActionStep::Drag { .. }
            | ActionStep::Workspace { .. }
            | ActionStep::Open { .. } => return false,
            ActionStep::Press { .. }
            | ActionStep::Type { .. }
            | ActionStep::WindowOp { .. }
            | ActionStep::Scroll { .. } => return true,
            _ => {}
        }
    }
    false
}

/// Continuous hands-free Autopilot voice loop: listens calmly while Idle using
/// adaptive noise-floor VAD, automatically transcribes and executes each utterance
/// when speech pauses, and re-arms once the turn completes.
async fn autopilot_loop(orch: Arc<Orchestrator>) {
    let voice_cfg = orch.config.voice.clone();
    let base_thresh = voice_cfg.vad_threshold.max(80.0);
    let onset_blocks = (voice_cfg.onset_ms / 20).max(1) as usize;
    let silence_blocks = (voice_cfg.silence_ms / 20).max(5) as usize;
    let min_speech_blocks = (voice_cfg.min_speech_ms / 20).max(3) as usize;
    let pre_roll_cap = DEFAULT_PRE_ROLL_BLOCKS;

    while orch.is_autopilot_enabled() && !orch.kill_switch.is_stopped() {
        // Wait until daemon is idle and no manual PTT / turn / confirmation is active.
        loop {
            if !orch.is_autopilot_enabled() || orch.kill_switch.is_stopped() {
                return;
            }
            let ready = {
                let rt = orch.runtime.lock().unwrap_or_else(|e| e.into_inner());
                let turn_busy = rt
                    .active_turn
                    .as_ref()
                    .is_some_and(|h| !h.is_finished());
                matches!(rt.state, DaemonState::Idle | DaemonState::Error)
                    && rt.ptt.is_none()
                    && rt.pending_confirm.is_none()
                    && !turn_busy
            };
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        let mut recorder = match PipeWireRecorder::start() {
            Ok(rec) => rec,
            Err(err) => {
                let msg = format!("Autopilot failed starting PipeWire recording: {err}");
                tracing::warn!("{msg}");
                {
                    let mut rt = orch.runtime.lock().unwrap_or_else(|e| e.into_inner());
                    rt.autopilot = false;
                }
                orch.emit(DaemonEvent::Error { message: msg });
                orch.broadcast_status();
                return;
            }
        };

        let mut pre_roll: VecDeque<Vec<u8>> = VecDeque::with_capacity(pre_roll_cap);
        let mut onset_buf: Vec<Vec<u8>> = Vec::with_capacity(onset_blocks);
        let mut utterance_pcm: Vec<u8> = Vec::new();
        let mut utterance_blocks: usize = 0;
        let mut speech_blocks: usize = 0;
        let mut quiet_streak: usize = 0;
        let mut speaking = false;
        let mut noise_floor: f32 = 0.0;
        let mut noise_samples: usize = 0;
        let mut last_emit = Instant::now()
            .checked_sub(Duration::from_millis(AUDIO_LEVEL_EMIT_INTERVAL_MS))
            .unwrap_or_else(Instant::now);

        let mut captured_wav: Option<Vec<u8>> = None;

        while let Some(block) = recorder.next_block().await {
            if !orch.is_autopilot_enabled() || orch.kill_switch.is_stopped() {
                break;
            }

            // Yield immediately if a manual PTT or typed prompt preempted us.
            let preempted = {
                let rt = orch.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.ptt.is_some()
                    || rt.pending_confirm.is_some()
                    || (!speaking
                        && !matches!(rt.state, DaemonState::Idle | DaemonState::Error))
            };
            if preempted {
                break;
            }

            let raw_rms = block_rms(&block);
            let effective_thresh = if noise_samples >= 5 {
                base_thresh.max(noise_floor * 2.6)
            } else {
                base_thresh
            };
            let loud = raw_rms >= effective_thresh;
            let norm_rms = (raw_rms / 32_768.0).clamp(0.0, 1.0);

            if !speaking {
                if loud {
                    onset_buf.push(block);
                    if onset_buf.len() >= onset_blocks {
                        speaking = true;
                        speech_blocks = onset_buf.len();
                        quiet_streak = 0;
                        utterance_pcm.clear();
                        utterance_blocks = 0;
                        for pre in pre_roll.drain(..) {
                            utterance_pcm.extend_from_slice(&pre);
                            utterance_blocks += 1;
                        }
                        for onset in onset_buf.drain(..) {
                            utterance_pcm.extend_from_slice(&onset);
                            utterance_blocks += 1;
                        }
                        orch.set_state(
                            DaemonState::Listening,
                            Some("Autopilot · listening…".to_string()),
                        );
                        orch.emit(DaemonEvent::AudioLevel {
                            rms: norm_rms,
                            speaking: true,
                        });
                        last_emit = Instant::now();
                    }
                } else {
                    let clamped = raw_rms.min(2_500.0);
                    if noise_samples == 0 {
                        noise_floor = clamped;
                    } else {
                        noise_floor = noise_floor * 0.92 + clamped * 0.08;
                    }
                    noise_samples += 1;
                    for stale in onset_buf.drain(..) {
                        if pre_roll.len() >= pre_roll_cap {
                            pre_roll.pop_front();
                        }
                        pre_roll.push_back(stale);
                    }
                    if pre_roll.len() >= pre_roll_cap {
                        pre_roll.pop_front();
                    }
                    pre_roll.push_back(block);
                }
                continue;
            }

            // Currently capturing a spoken utterance
            utterance_pcm.extend_from_slice(&block);
            utterance_blocks += 1;
            if last_emit.elapsed() >= Duration::from_millis(AUDIO_LEVEL_EMIT_INTERVAL_MS) {
                orch.emit(DaemonEvent::AudioLevel {
                    rms: norm_rms,
                    speaking: loud,
                });
                last_emit = Instant::now();
            }

            if loud {
                speech_blocks += 1;
                quiet_streak = 0;
                if utterance_blocks >= DEFAULT_MAX_UTTERANCE_BLOCKS {
                    captured_wav = Some(encode_wav_16k_mono(&utterance_pcm));
                    break;
                }
            } else {
                quiet_streak += 1;
                if quiet_streak >= silence_blocks || utterance_blocks >= DEFAULT_MAX_UTTERANCE_BLOCKS
                {
                    if speech_blocks >= min_speech_blocks {
                        captured_wav = Some(encode_wav_16k_mono(&utterance_pcm));
                        break;
                    }
                    // Brief transient (tap/cough): discard quietly and resume waiting.
                    speaking = false;
                    speech_blocks = 0;
                    quiet_streak = 0;
                    utterance_pcm.clear();
                    utterance_blocks = 0;
                    orch.set_state(DaemonState::Idle, None);
                }
            }
        }

        recorder.stop().await;

        if let Some(wav) = captured_wav
            && orch.is_autopilot_enabled()
            && !orch.kill_switch.is_stopped()
        {
            let my_epoch = orch.prepare_new_turn(None);
            tracing::info!(
                epoch = my_epoch,
                wav_bytes = wav.len(),
                "Autopilot captured utterance; dispatching turn"
            );
            orch.transcribe_and_run(my_epoch, wav).await;
            tokio::time::sleep(Duration::from_millis(350)).await;
        } else if speaking {
            // Exited while speaking without capturing (e.g. disabled or preempted).
            let still_auto_listening = {
                let rt = orch.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.state == DaemonState::Listening && rt.ptt.is_none()
            };
            if still_auto_listening {
                orch.set_state(DaemonState::Idle, None);
            }
        }
    }
}
