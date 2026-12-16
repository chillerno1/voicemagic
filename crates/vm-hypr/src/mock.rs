use crate::capture::encode_solid_frame;
use crate::driver::DesktopDriver;
use crate::error::{HyprError, Result};
use crate::types::{
    ActiveWindowInfo, CapturedFrame, CursorPos, DriverHealth, MonitorInfo,
    expected_cursor_after_step,
};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Mutex;
use vm_protocol::ActionStep;

#[derive(Debug)]
struct MockState {
    monitor: MonitorInfo,
    active_window: Option<ActiveWindowInfo>,
    cursor_pos: CursorPos,
    cursor_sequence: VecDeque<CursorPos>,
    frames: VecDeque<CapturedFrame>,
    last_frame: Option<CapturedFrame>,
    health: DriverHealth,
    executed_steps: Vec<ActionStep>,
    restored_windows: Vec<String>,
    capture_count: usize,
    fail_next_step: Option<String>,
}

/// Deterministic in-memory `DesktopDriver` for unit and integration tests.
#[derive(Debug)]
pub struct MockDriver {
    state: Mutex<MockState>,
}

impl Default for MockDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl MockDriver {
    pub fn new() -> Self {
        let monitor = MonitorInfo {
            name: "MOCK-1".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            transform: 0,
            focused: true,
        };
        let health = DriverHealth {
            hypr_socket_ok: true,
            ydotool_socket_ok: true,
            grim_ok: true,
            wtype_ok: true,
            wl_copy_ok: true,
            focused_monitor: Some(monitor.clone()),
            notes: Vec::new(),
        };
        Self {
            state: Mutex::new(MockState {
                monitor,
                active_window: Some(ActiveWindowInfo {
                    address: "0xmock0001".to_string(),
                    class: "mock.App".to_string(),
                    title: "Mock Window".to_string(),
                    pid: 1234,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    workspace: "1".to_string(),
                }),
                cursor_pos: CursorPos::new(960, 540),
                cursor_sequence: VecDeque::new(),
                frames: VecDeque::new(),
                last_frame: None,
                health,
                executed_steps: Vec::new(),
                restored_windows: Vec::new(),
                capture_count: 0,
                fail_next_step: None,
            }),
        }
    }

    pub fn with_monitor(self, monitor: MonitorInfo) -> Self {
        {
            let mut s = self.state.lock().expect("mock lock poisoned");
            s.health.focused_monitor = Some(monitor.clone());
            s.monitor = monitor;
        }
        self
    }

    pub fn with_active_window(self, window: Option<ActiveWindowInfo>) -> Self {
        self.state.lock().expect("mock lock poisoned").active_window = window;
        self
    }

    pub fn with_cursor_pos(self, pos: CursorPos) -> Self {
        self.state.lock().expect("mock lock poisoned").cursor_pos = pos;
        self
    }

    pub fn with_frames(self, frames: Vec<CapturedFrame>) -> Self {
        self.state.lock().expect("mock lock poisoned").frames = frames.into();
        self
    }

    pub fn push_frame(&self, frame: CapturedFrame) {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .frames
            .push_back(frame);
    }

    pub fn push_cursor_pos(&self, pos: CursorPos) {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .cursor_sequence
            .push_back(pos);
    }

    pub fn set_cursor_pos(&self, pos: CursorPos) {
        self.state.lock().expect("mock lock poisoned").cursor_pos = pos;
    }

    pub fn set_monitor(&self, monitor: MonitorInfo) {
        let mut s = self.state.lock().expect("mock lock poisoned");
        s.health.focused_monitor = Some(monitor.clone());
        s.monitor = monitor;
    }

    pub fn set_active_window(&self, window: Option<ActiveWindowInfo>) {
        self.state.lock().expect("mock lock poisoned").active_window = window;
    }

    pub fn set_health(&self, health: DriverHealth) {
        self.state.lock().expect("mock lock poisoned").health = health;
    }

    pub fn fail_next_step(&self, message: impl Into<String>) {
        self.state.lock().expect("mock lock poisoned").fail_next_step = Some(message.into());
    }

    pub fn executed_steps(&self) -> Vec<ActionStep> {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .executed_steps
            .clone()
    }

    pub fn clear_executed_steps(&self) {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .executed_steps
            .clear();
    }

    pub fn restored_windows(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .restored_windows
            .clone()
    }

    pub fn capture_count(&self) -> usize {
        self.state.lock().expect("mock lock poisoned").capture_count
    }
}

#[async_trait]
impl DesktopDriver for MockDriver {
    async fn focused_monitor(&self) -> Result<MonitorInfo> {
        Ok(self.state.lock().expect("mock lock poisoned").monitor.clone())
    }

    async fn active_window(&self) -> Result<Option<ActiveWindowInfo>> {
        Ok(self
            .state
            .lock()
            .expect("mock lock poisoned")
            .active_window
            .clone())
    }

    async fn cursor_pos(&self) -> Result<CursorPos> {
        let mut s = self.state.lock().expect("mock lock poisoned");
        if let Some(next) = s.cursor_sequence.pop_front() {
            s.cursor_pos = next;
        }
        Ok(s.cursor_pos)
    }

    async fn capture_frame(&self, max_edge: u32, quality: u8) -> Result<CapturedFrame> {
        let mut s = self.state.lock().expect("mock lock poisoned");
        s.capture_count += 1;
        if let Some(frame) = s.frames.pop_front() {
            s.last_frame = Some(frame.clone());
            return Ok(frame);
        }
        if let Some(ref last) = s.last_frame {
            return Ok(last.clone());
        }
        let mon = s.monitor.clone();
        let (log_w, log_h) = mon.logical_size();
        let w = (log_w.round() as u32).min(max_edge.max(1)).max(1);
        let h = (log_h.round() as u32).min(max_edge.max(1)).max(1);
        let frame = encode_solid_frame(mon, w, h, 32, quality)?;
        s.last_frame = Some(frame.clone());
        Ok(frame)
    }

    async fn execute_step(&self, step: &ActionStep, mon: &MonitorInfo) -> Result<()> {
        let mut s = self.state.lock().expect("mock lock poisoned");
        if let Some(msg) = s.fail_next_step.take() {
            return Err(HyprError::CommandFailed {
                program: "mock".to_string(),
                message: msg,
            });
        }
        s.executed_steps.push(step.clone());
        if let Some(pos) = expected_cursor_after_step(step, mon) {
            s.cursor_pos = pos;
        }
        Ok(())
    }

    async fn doctor(&self) -> DriverHealth {
        self.state.lock().expect("mock lock poisoned").health.clone()
    }

    async fn restore_window(&self, address: &str) -> Result<()> {
        self.state
            .lock()
            .expect("mock lock poisoned")
            .restored_windows
            .push(address.to_string());
        Ok(())
    }
}
