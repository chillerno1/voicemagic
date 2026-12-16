pub mod act;
pub mod capture;
pub mod driver;
pub mod error;
pub mod input_guard;
pub mod ipc;
pub mod mock;
pub mod types;

pub use act::{
    Modifier, MouseButton, OpenCommand, ParsedChord, click, drag, find_in_path, move_cursor,
    open_target, parse_chord, pixels_to_wheel_ticks, press_chord, resolve_open_command,
    resolve_open_command_with_finder, resolved_ydotool_socket, scroll, type_text,
};
pub use capture::{
    DEFAULT_JPEG_QUALITY, DEFAULT_MAX_IMAGE_EDGE, capture_monitor, copy_region, copy_region_px,
    encode_solid_frame, process_captured_image,
};
pub use driver::{DesktopDriver, HyprDriver};
pub use error::{HyprError, Result};
pub use input_guard::{
    CONTROLLER_ACTION_PX, CONTROLLER_ANCHOR_PX, CONTROLLER_DRIFT_PX_PER_SEC, CONTROLLER_MAX_DT_MS,
    CONTROLLER_OUTER_CEILING_PX, InputGuard, PointerThresholds, SENSITIVE_ACTION_PX,
    SENSITIVE_WATCH_PX, STANDARD_ACTION_PX, STANDARD_WATCH_PX, WatchState, moved_during_action,
    thresholds_for,
};
pub use ipc::{
    HyprEvent, HyprIpc, hypr_event_socket_path, hypr_socket_path, legacy_to_lua_dispatch,
    parse_event_line, parse_workspace_dispatch_arg,
};
pub use mock::MockDriver;
pub use types::{
    ActiveWindowInfo, CapturedFrame, CursorPos, DIFF_GRID_HEIGHT, DIFF_GRID_LEN,
    DIFF_PIXEL_THRESHOLD, DIFF_GRID_WIDTH, DriverHealth, MonitorInfo, changed_ratio,
    changed_ratio_with_threshold, expected_cursor_after_step, norm_rect_to_monitor_px,
    norm_to_monitor_px,
};

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use vm_protocol::{
        ALLOWLISTED_APPS, ALLOWLISTED_FOLDERS, ActionStep, PointerMode, WindowOperation,
    };

    fn make_monitor(
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        scale: f64,
        transform: u8,
    ) -> MonitorInfo {
        MonitorInfo {
            name: "DP-1".to_string(),
            x,
            y,
            width,
            height,
            scale,
            transform,
            focused: true,
        }
    }

    #[test]
    fn monitor_coord_mapping_standard_and_origin() {
        let mon = make_monitor(1920, 100, 2560, 1440, 1.0, 0);
        assert_eq!(norm_to_monitor_px(0.0, 0.0, &mon), (1920, 100));
        assert_eq!(norm_to_monitor_px(500.0, 500.0, &mon), (3200, 820));
        // Clamped strictly inside monitor bounds so 1000 never spills onto an adjacent monitor.
        assert_eq!(norm_to_monitor_px(1000.0, 1000.0, &mon), (1920 + 2559, 100 + 1439));
    }

    #[test]
    fn monitor_coord_mapping_hidpi_scale() {
        let mon = make_monitor(0, 0, 3840, 2160, 2.0, 0);
        assert_eq!(mon.logical_size(), (1920.0, 1080.0));
        assert_eq!(norm_to_monitor_px(500.0, 250.0, &mon), (960, 270));
        assert_eq!(norm_to_monitor_px(1000.0, 1000.0, &mon), (1919, 1079));

        let frac = make_monitor(1920, 0, 2560, 1440, 1.5, 0);
        assert_eq!(norm_to_monitor_px(0.0, 0.0, &frac), (1920, 0));
        assert_eq!(norm_to_monitor_px(500.0, 500.0, &frac), (1920 + 853, 480));
        assert_eq!(norm_to_monitor_px(1000.0, 1000.0, &frac), (1920 + 1706, 959));
    }

    #[test]
    fn monitor_coord_mapping_90_and_270_rotation() {
        // 1920x1080 rotated 90° -> logical 1080x1920
        let rot90 = make_monitor(3440, 0, 1920, 1080, 1.0, 1);
        assert_eq!(rot90.logical_size(), (1080.0, 1920.0));
        assert_eq!(norm_to_monitor_px(500.0, 500.0, &rot90), (3440 + 540, 960));
        assert_eq!(norm_to_monitor_px(1000.0, 1000.0, &rot90), (3440 + 1079, 1919));

        // 3840x2160 rotated 270° at 2x scale -> logical 1080x1920
        let rot270_scaled = make_monitor(-1080, 0, 3840, 2160, 2.0, 3);
        assert_eq!(rot270_scaled.logical_size(), (1080.0, 1920.0));
        assert_eq!(norm_to_monitor_px(0.0, 0.0, &rot270_scaled), (-1080, 0));
        assert_eq!(norm_to_monitor_px(500.0, 500.0, &rot270_scaled), (-540, 960));
        assert_eq!(norm_to_monitor_px(1000.0, 1000.0, &rot270_scaled), (-1, 1919));

        // 180° rotation (transform = 2) keeps landscape orientation
        let rot180 = make_monitor(0, 0, 1920, 1080, 1.0, 2);
        assert_eq!(rot180.logical_size(), (1920.0, 1080.0));
    }

    #[test]
    fn norm_rect_mapping_respects_origin_scale_rotation() {
        let mon = make_monitor(100, 200, 3840, 2160, 2.0, 1);
        // Logical size is 1080x1920
        let rect = norm_rect_to_monitor_px(250.0, 500.0, 500.0, 250.0, &mon);
        assert_eq!(rect, (100 + 270, 200 + 960, 540, 480));
        let full = norm_rect_to_monitor_px(0.0, 0.0, 1000.0, 1000.0, &mon);
        assert_eq!(full, (100, 200, 1080, 1920));
    }

    #[test]
    fn diff_grid_changed_ratio_works_accurately() {
        let base = vec![100u8; DIFF_GRID_LEN];
        assert_eq!(changed_ratio(&base, &base), 0.0);

        // Sub-threshold noise (delta = 5 < 12) stays 0.0
        let noisy = vec![105u8; DIFF_GRID_LEN];
        assert_eq!(changed_ratio(&base, &noisy), 0.0);

        // Exactly half pixels changed by >= 12
        let mut half = base.clone();
        for p in half.iter_mut().take(DIFF_GRID_LEN / 2) {
            *p = 200;
        }
        let ratio = changed_ratio(&base, &half);
        assert!((ratio - 0.5).abs() < 1e-6);

        // All pixels changed
        let inverted = vec![250u8; DIFF_GRID_LEN];
        assert_eq!(changed_ratio(&base, &inverted), 1.0);

        // Mismatched sizes count as full change
        assert_eq!(changed_ratio(&base, &[0u8; 10]), 1.0);
        assert_eq!(changed_ratio(&[], &[]), 0.0);
    }

    #[test]
    fn process_captured_image_downscales_hashes_and_builds_diff_grid() {
        let mon = make_monitor(0, 0, 3440, 1440, 1.0, 0);
        let img = RgbImage::from_fn(2880, 1440, |x, _| {
            if x < 1440 {
                Rgb([20, 40, 60])
            } else {
                Rgb([220, 200, 180])
            }
        });
        let mut png_buf = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut png_buf, ImageFormat::Png)
            .unwrap();

        let frame =
            process_captured_image(png_buf.get_ref(), mon.clone(), 1440, 78).expect("process ok");
        assert_eq!(frame.width, 1440);
        assert_eq!(frame.height, 720);
        assert_eq!(frame.diff_grid.len(), DIFF_GRID_LEN);
        assert_eq!(frame.hash.len(), 64);
        assert_eq!(frame.hash, blake3::hash(&frame.jpeg_bytes).to_hex().as_str());
        // JPEG SOI marker
        assert_eq!(&frame.jpeg_bytes[..2], &[0xFF, 0xD8]);
        // Left side of diff grid is dark, right side is bright
        assert!(frame.diff_grid[10] < 80);
        assert!(frame.diff_grid[240] > 160);
    }

    #[test]
    fn chord_parsing_maps_modifiers_and_reverses_release_order() {
        let c1 = parse_chord("primary+shift+T").unwrap();
        assert_eq!(c1.modifiers, vec![Modifier::Ctrl, Modifier::Shift]);
        assert_eq!(c1.key, "t");
        assert_eq!(
            c1.to_wtype_args(),
            vec!["-M", "ctrl", "-M", "shift", "-k", "t", "-m", "shift", "-m", "ctrl"]
        );

        let c2 = parse_chord("super+Return").unwrap();
        assert_eq!(c2.modifiers, vec![Modifier::Super]);
        assert_eq!(c2.key, "Return");
        assert_eq!(c2.to_wtype_args(), vec!["-M", "logo", "-k", "Return", "-m", "logo"]);

        let c3 = parse_chord("control+alt+shift+meta+F12").unwrap();
        assert_eq!(c3.modifiers.len(), 4);
        assert_eq!(c3.key, "F12");

        let single = parse_chord("Escape").unwrap();
        assert!(single.modifiers.is_empty());
        assert_eq!(single.to_wtype_args(), vec!["-k", "Escape"]);

        assert_eq!(parse_chord("pageup").unwrap().key, "Prior");
        assert_eq!(parse_chord("pgdn").unwrap().key, "Next");
        assert_eq!(parse_chord("bracketleft").unwrap().key, "bracketleft");
    }

    #[test]
    fn chord_parsing_rejects_injections_and_invalid_chords() {
        let bad_cases = [
            "",
            "   ",
            "ctrl+",
            "+a",
            "ctrl++a",
            "ctrl",
            "ctrl+a; rm -rf /",
            "ctrl+$(whoami)",
            "ctrl+`id`",
            "-M ctrl -k a",
            "ctrl+a\nb",
            "ctrl+a b",
            "ctrl+control+a",
            "ctrl+primary+c",
            "ctrl+shift+alt+super+primary+a", // 5 modifiers > 4
            "foo+a",
            "ctrl+UnknownKey",
            "a+b",
        ];
        for bad in bad_cases {
            assert!(
                parse_chord(bad).is_err(),
                "expected chord '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn wheel_tick_conversion() {
        assert_eq!(pixels_to_wheel_ticks(0), 0);
        assert_eq!(pixels_to_wheel_ticks(10), 1);
        assert_eq!(pixels_to_wheel_ticks(-10), -1);
        assert_eq!(pixels_to_wheel_ticks(120), 1);
        assert_eq!(pixels_to_wheel_ticks(240), 2);
        assert_eq!(pixels_to_wheel_ticks(-360), -3);
        assert_eq!(pixels_to_wheel_ticks(180), 2);
    }

    #[test]
    fn open_target_enforces_strict_allowlist_and_fallbacks() {
        // Every allowlisted app and folder resolves when Omarchy/standard tools exist
        for &app in ALLOWLISTED_APPS {
            let cmd = resolve_open_command_with_finder(app, |b| {
                matches!(
                    b,
                    "omarchy-launch-browser"
                        | "omarchy-launch-terminal"
                        | "omarchy-launch-files"
                        | "omarchy-launch-editor"
                        | "omarchy-launch-spotify"
                        | "omarchy-menu"
                        | "omacalc"
                        | "omawrite"
                        | "chromium"
                )
            });
            assert!(cmd.is_ok(), "allowlisted app '{app}' should resolve: {cmd:?}");
        }
        for &folder in ALLOWLISTED_FOLDERS {
            let cmd = resolve_open_command_with_finder(folder, |_| false).unwrap();
            assert_eq!(cmd.program, "xdg-open");
            assert_eq!(cmd.args.len(), 1);
        }

        // Terminal fallback chain when omarchy-launch-terminal is absent
        let term = resolve_open_command_with_finder("terminal", |b| b == "kitty").unwrap();
        assert_eq!(term.program, "kitty");

        // Browser fallback to xdg-open https://
        let browser = resolve_open_command_with_finder("browser", |_| false).unwrap();
        assert_eq!(browser.program, "xdg-open");
        assert_eq!(browser.args, vec!["https://"]);

        // Disallowed / injection targets strictly rejected
        for bad in ["/bin/sh", "bash -c id", "rm", "curl", "../etc/passwd", ""] {
            assert!(matches!(
                resolve_open_command_with_finder(bad, |_| true),
                Err(HyprError::DisallowedOpenTarget(_))
            ));
        }
    }

    #[test]
    fn input_guard_sensitive_and_standard_modes() {
        let origin = CursorPos::new(500, 500);

        // Sensitive: action = 6px, watch = 5px
        assert!(!moved_during_action(origin, CursorPos::new(506, 500), PointerMode::Sensitive));
        assert!(moved_during_action(origin, CursorPos::new(507, 500), PointerMode::Sensitive));

        let mut ws = InputGuard::new(PointerMode::Sensitive).watch(origin);
        assert!(!ws.check(CursorPos::new(505, 500), 20));
        assert!(!ws.tripped());
        assert!(ws.check(CursorPos::new(506, 500), 20));
        assert!(ws.tripped());

        // Standard: action = 10px, watch = 10px
        assert!(!moved_during_action(origin, CursorPos::new(510, 500), PointerMode::Standard));
        assert!(moved_during_action(origin, CursorPos::new(511, 500), PointerMode::Standard));

        let mut std_ws = InputGuard::new(PointerMode::Standard).watch(origin);
        assert!(!std_ws.check(CursorPos::new(506, 508), 50)); // dist = 10.0 exact
        assert!(std_ws.check(CursorPos::new(507, 508), 50)); // dist > 10.0
    }

    #[test]
    fn input_guard_controller_drift_anti_stall_and_64px_ceiling() {
        let origin = CursorPos::new(1000, 1000);

        // Action threshold is 16px
        assert!(!moved_during_action(origin, CursorPos::new(1016, 1000), PointerMode::Controller));
        assert!(moved_during_action(origin, CursorPos::new(1017, 1000), PointerMode::Controller));

        // Slow stick drift at 20 px/s (2 px every 100 ms <= 25 px/s) is absorbed up to 64px ceiling
        let mut ws = WatchState::new(origin, PointerMode::Controller);
        for step in 1..=32 {
            // step 32 => offset 64px (exact ceiling, not exceeded)
            let tripped = ws.check(CursorPos::new(1000 + step * 2, 1000), 100);
            assert!(!tripped, "step {step} (offset {}) should not trip", step * 2);
        }
        // Step 33 => offset 66px > 64px hard outer ceiling -> trips!
        assert!(ws.check(CursorPos::new(1066, 1000), 100));
        assert!(ws.tripped());

        // Anti-stall dt cap (150ms): even if event loop stalls for 5 seconds (5000ms),
        // drift allowance is capped at 25 * 0.15 = 3.75px, so a 21px jump trips (> 16 + 3.75).
        let mut stall_ws = WatchState::new(origin, PointerMode::Controller);
        assert!(!stall_ws.check(CursorPos::new(1019, 1000), 5_000)); // 19 - 3.75 = 15.25 <= 16
        let mut stall_ws2 = WatchState::new(origin, PointerMode::Controller);
        assert!(stall_ws2.check(CursorPos::new(1020, 1000), 5_000)); // 20 - 3.75 = 16.25 > 16
    }

    #[test]
    fn workspace_and_event_line_parsing() {
        assert_eq!(parse_workspace_dispatch_arg("1").unwrap(), "1");
        assert_eq!(parse_workspace_dispatch_arg("10").unwrap(), "10");
        assert_eq!(parse_workspace_dispatch_arg("next").unwrap(), "r+1");
        assert_eq!(parse_workspace_dispatch_arg("prev").unwrap(), "r-1");
        assert_eq!(parse_workspace_dispatch_arg("previous").unwrap(), "r-1");
        assert!(parse_workspace_dispatch_arg("0").is_err());
        assert!(parse_workspace_dispatch_arg("11").is_err());
        assert!(parse_workspace_dispatch_arg("next;kill").is_err());

        let ev = parse_event_line("activewindow>>kitty,zsh\n").unwrap();
        assert_eq!(ev.kind, "activewindow");
        assert_eq!(ev.data, "kitty,zsh");
        assert!(parse_event_line("malformed").is_none());
    }

    #[tokio::test]
    async fn hypr_ipc_roundtrips_over_unix_socket() {
        let dir = std::env::temp_dir().join(format!(
            "vm-hypr-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join(".socket.sock");
        let ev_sock = dir.join(".socket2.sock");

        let listener = UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut req = String::new();
                conn.read_to_string(&mut req).await.unwrap();
                let resp = match req.as_str() {
                    "j/monitors" => r#"[{"name":"HDMI-A-1","x":0,"y":0,"width":3440,"height":1440,"scale":1,"transform":0,"focused":true,"disabled":false}]"#,
                    "j/cursorpos" => r#"{"x":123,"y":456}"#,
                    "j/activewindow" => r#"{"address":"0xabc","class":"kitty","title":"shell","pid":42,"at":[10,20],"size":[800,600],"workspace":{"id":2,"name":"2"}}"#,
                    "dispatch movecursor 100 200" => "ok",
                    _ => "err",
                };
                conn.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let ipc = HyprIpc::with_paths(sock.clone(), ev_sock.clone());
        let mon = ipc.focused_monitor().await.unwrap();
        assert_eq!(mon.name, "HDMI-A-1");
        assert_eq!(mon.width, 3440);

        let pos = ipc.cursor_pos().await.unwrap();
        assert_eq!(pos, CursorPos::new(123, 456));

        let win = ipc.active_window().await.unwrap().unwrap();
        assert_eq!(win.address, "0xabc");
        assert_eq!(win.class, "kitty");
        assert_eq!(win.workspace, "2");
        assert_eq!((win.x, win.y, win.width, win.height), (10, 20, 800, 600));

        ipc.move_cursor(100, 200).await.unwrap();

        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mock_driver_records_steps_and_updates_cursor() {
        let mon = make_monitor(0, 0, 1920, 1080, 1.0, 0);
        let driver = MockDriver::new().with_monitor(mon.clone());

        assert!(driver.doctor().await.is_healthy());
        let frame = driver.capture_frame(1440, 78).await.unwrap();
        assert_eq!(frame.diff_grid.len(), DIFF_GRID_LEN);
        assert_eq!(driver.capture_count(), 1);

        let steps = vec![
            ActionStep::Move { x: 500.0, y: 500.0 },
            ActionStep::Click { x: Some(250.0), y: Some(500.0) },
            ActionStep::Type { text: "hello".into() },
            ActionStep::WindowOp { op: WindowOperation::ToggleFloat },
        ];
        for s in &steps {
            driver.execute_step(s, &mon).await.unwrap();
        }
        assert_eq!(driver.executed_steps(), steps);
        assert_eq!(driver.cursor_pos().await.unwrap(), CursorPos::new(480, 540));

        // Scripted cursor jump (for takeover tests)
        driver.push_cursor_pos(CursorPos::new(700, 700));
        assert_eq!(driver.cursor_pos().await.unwrap(), CursorPos::new(700, 700));

        driver.restore_window("0xdeadbeef").await.unwrap();
        assert_eq!(driver.restored_windows(), vec!["0xdeadbeef"]);
    }

    #[tokio::test]
    async fn hypr_ipc_handles_empty_activewindow_clients_dispatch_and_events() {
        let dir = std::env::temp_dir().join(format!(
            "vm-hypr-test2-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join(".socket.sock");
        let ev_sock = dir.join(".socket2.sock");

        let listener = UnixListener::bind(&sock).unwrap();
        let ev_listener = UnixListener::bind(&ev_sock).unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut req = String::new();
                conn.read_to_string(&mut req).await.unwrap();
                let resp = match req.as_str() {
                    "j/activewindow" => "{}",
                    "j/clients" => r#"[{"address":"0x1","class":"foot","title":"term","pid":10,"at":[0,0],"size":[800,600],"workspace":{"id":1,"name":"1"}}]"#,
                    "dispatch workspace r+1" => "ok",
                    "dispatch fullscreen 0" => "ok",
                    "dispatch focuswindow address:0x1" => "ok",
                    _ => "unknown command",
                };
                conn.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let ev_server = tokio::spawn(async move {
            let (mut conn, _) = ev_listener.accept().await.unwrap();
            conn.write_all(b"workspace>>2\nactivewindow>>foot,term\n")
                .await
                .unwrap();
        });

        let ipc = HyprIpc::with_paths(sock.clone(), ev_sock.clone());
        assert_eq!(ipc.active_window().await.unwrap(), None);
        let clients = ipc.clients().await.unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].address, "0x1");

        ipc.switch_workspace("next").await.unwrap();
        ipc.window_op(WindowOperation::Fullscreen).await.unwrap();
        ipc.focus_window("0x1").await.unwrap();

        // Reject invalid / injection window addresses before hitting IPC
        assert!(matches!(
            ipc.focus_window("0x1\ndispatch killactive").await,
            Err(HyprError::InvalidWindowAddress(_))
        ));
        assert!(matches!(
            ipc.focus_window("").await,
            Err(HyprError::InvalidWindowAddress(_))
        ));

        // Event stream over .socket2.sock
        let mut rx = ipc.subscribe_events().await.unwrap();
        let e1 = rx.recv().await.unwrap();
        let e2 = rx.recv().await.unwrap();
        assert_eq!(e1, HyprEvent { kind: "workspace".into(), data: "2".into() });
        assert_eq!(e2, HyprEvent { kind: "activewindow".into(), data: "foot,term".into() });

        server.await.unwrap();
        ev_server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hypr_ipc_auto_falls_back_to_lua_dispatch_and_caches_mode() {
        assert_eq!(
            legacy_to_lua_dispatch("movecursor 1885 343").as_deref(),
            Some("dispatch hl.dsp.cursor.move({x=1885, y=343})")
        );
        assert_eq!(
            legacy_to_lua_dispatch("workspace r+1").as_deref(),
            Some("dispatch hl.dsp.focus({workspace=\"r+1\"})")
        );
        assert_eq!(
            legacy_to_lua_dispatch("focuswindow address:0x55a").as_deref(),
            Some("dispatch hl.dsp.focus({window=\"address:0x55a\"})")
        );
        assert_eq!(
            legacy_to_lua_dispatch("focuscurrentorlast").as_deref(),
            Some("dispatch hl.dsp.focus({last=true})")
        );
        assert_eq!(
            legacy_to_lua_dispatch("fullscreen 0").as_deref(),
            Some("dispatch hl.dsp.window.fullscreen()")
        );

        let dir = std::env::temp_dir().join(format!(
            "vm-hypr-lua-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join(".socket.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            // 1) Legacy movecursor rejected with Hyprland 0.57 Lua hint.
            // 2) Auto-retry with Lua syntax -> ok.
            // 3) Next call goes directly to Lua syntax (cached, zero retry!).
            let expected = [
                (
                    "dispatch movecursor 100 200",
                    "error: 3 [string \"return hl.dispatch(movecursor 100 200)\"]:1: ')' expected",
                ),
                ("dispatch hl.dsp.cursor.move({x=100, y=200})", "ok"),
                ("dispatch hl.dsp.focus({window=\"address:0xabc\"})", "ok"),
            ];
            for (want, reply) in expected {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                conn.read_to_end(&mut buf).await.unwrap();
                assert_eq!(String::from_utf8(buf).unwrap(), want);
                conn.write_all(reply.as_bytes()).await.unwrap();
            }
        });

        let ipc = HyprIpc::with_paths(sock.clone(), dir.join(".socket2.sock"));
        ipc.move_cursor(100, 200).await.unwrap();
        ipc.focus_window("0xabc").await.unwrap();

        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires live Hyprland desktop session"]
    async fn live_readonly_hypr_doctor_and_capture() {
        let driver = HyprDriver::new();
        let health = driver.doctor().await;
        assert!(health.is_healthy(), "unhealthy driver: {health:?}");
        let mon = driver.focused_monitor().await.unwrap();
        let _pos = driver.cursor_pos().await.unwrap();
        let _win = driver.active_window().await.unwrap();
        let frame = driver.capture_frame(1440, 78).await.unwrap();
        assert!(frame.width <= 1440 && frame.height <= 1440);
        assert_eq!(frame.diff_grid.len(), DIFF_GRID_LEN);
        assert_eq!(&frame.jpeg_bytes[..2], &[0xFF, 0xD8]);
        assert_eq!(frame.monitor.name, mon.name);
    }
}
