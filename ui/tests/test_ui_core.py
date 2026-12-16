"""Unit tests for VoiceMagic UI core modules (protocol, geometry, theme, confirm, packaging)."""

from __future__ import annotations

import json
import os
import socket
import sys
import tempfile
import threading
import time
import tomllib
import unittest
from pathlib import Path
from unittest import mock

# Ensure the repo's `ui/` directory is importable regardless of cwd.
UI_DIR = Path(__file__).resolve().parent.parent
REPO_DIR = UI_DIR.parent
if str(UI_DIR) not in sys.path:
    sys.path.insert(0, str(UI_DIR))

from voicemagic_ui.confirm import ConfirmController  # noqa: E402
from voicemagic_ui.geometry import (  # noqa: E402
    LabelPlacement,
    clamp_bar_position,
    default_bar_position,
    norm_rect_to_px,
    norm_to_px,
    place_label,
)
from voicemagic_ui.protocol import (  # noqa: E402
    Act,
    AudioLevelEvent,
    BarVisibilityEvent,
    BoxAction,
    BoxMark,
    ClickAction,
    ConfirmReply,
    ConfirmRequestEvent,
    ConfirmResolvedEvent,
    CopyRegionAction,
    DaemonSocketClient,
    DaemonState,
    DoubleClickAction,
    DragAction,
    ErrorEvent,
    ExecutionMode,
    GetStatus,
    LabelAction,
    LabelMark,
    LineAction,
    LineMark,
    MoveAction,
    Observe,
    OpenAction,
    OverlayClearEvent,
    OverlayMarkEvent,
    PressAction,
    ProtocolError,
    PttStart,
    PttStop,
    ResponseEvent,
    RightClickAction,
    ScrollAction,
    SetMode,
    SixClocks,
    StatusEvent,
    Stop,
    SubmitPrompt,
    Subscribe,
    ToggleBar,
    TranscriptEvent,
    TurnFinishedEvent,
    TypeAction,
    WaitAction,
    WindowOpAction,
    WindowOperation,
    WorkspaceAction,
    decode_client_message,
    decode_daemon_event,
    encode_client_message,
    encode_daemon_event,
    encode_ndjson_line,
    resolve_socket_path,
)
from voicemagic_ui.theme import (  # noqa: E402
    ThemeWatcher,
    default_palette,
    generate_gtk_css,
    load_omarchy_theme,
    parse_colors_toml,
)


class TestProtocolParity(unittest.TestCase):
    """Verify byte-for-byte JSON parity against crates/vm-protocol/src/lib.rs."""

    def test_all_client_messages_and_16_action_steps_roundtrip(self) -> None:
        all_actions = (
            MoveAction(x=120.5, y=340.25),
            ClickAction(x=500.0, y=250.0),
            ClickAction(x=None, y=None),
            DoubleClickAction(x=40.0, y=60.0),
            RightClickAction(x=None, y=None),
            DragAction(x1=10.0, y1=20.0, x2=300.0, y2=400.0),
            ScrollAction(dy=-240, dx=0),
            ScrollAction(dy=120, dx=-30),
            PressAction(keys="ctrl+shift+p"),
            TypeAction(text="hello voicemagic"),
            OpenAction(target="browser"),
            WorkspaceAction(target="3"),
            WindowOpAction(op=WindowOperation.FULLSCREEN),
            WindowOpAction(op=WindowOperation.TOGGLE_FLOAT),
            WindowOpAction(op=WindowOperation.CLOSE),
            WindowOpAction(op=WindowOperation.FOCUS_LAST),
            LabelAction(text="Save button", x=800.0, y=90.0),
            BoxAction(x=100.0, y=200.0, w=150.0, h=75.0, label="Submit"),
            BoxAction(x=50.0, y=50.0, w=20.0, h=20.0, label=None),
            LineAction(x1=10.0, y1=15.0, x2=900.0, y2=850.0),
            CopyRegionAction(x=10.0, y=20.0, w=100.0, h=50.0),
            WaitAction(ms=500),
        )

        messages = [
            Subscribe(client="ui"),
            ToggleBar(),
            SubmitPrompt(text="point to save", pointing_only=True),
            SubmitPrompt(text="open browser", pointing_only=None),
            PttStart(),
            PttStop(),
            Stop(reason="escape"),
            Stop(reason=None),
            SetMode(mode=ExecutionMode.DRIVE),
            SetMode(mode=ExecutionMode.GUIDE),
            SetMode(mode=ExecutionMode.DRY_RUN),
            ConfirmReply(id="confirm-42", approved=True),
            ConfirmReply(id="confirm-43", approved=False),
            GetStatus(),
            Observe(),
            Act(steps=all_actions, pointing_only=False),
        ]

        for msg in messages:
            raw = encode_client_message(msg)
            self.assertNotIn("\n", raw)
            parsed = json.loads(raw)
            self.assertIn("type", parsed)
            decoded = decode_client_message(raw)
            self.assertEqual(decoded, msg)

        # Verify exact Rust serde tag/enum strings.
        self.assertEqual(
            json.loads(encode_client_message(Subscribe(client="ui"))),
            {"type": "subscribe", "client": "ui"},
        )
        self.assertEqual(
            json.loads(encode_client_message(ToggleBar())),
            {"type": "toggle_bar"},
        )
        self.assertEqual(
            json.loads(encode_client_message(SetMode(mode=ExecutionMode.DRY_RUN))),
            {"type": "set_mode", "mode": "dry-run"},
        )
        self.assertEqual(
            json.loads(encode_client_message(ConfirmReply(id="abc", approved=False))),
            {"type": "confirm_reply", "id": "abc", "approved": False},
        )
        # Rust #[serde(default)] allows omitted optional fields on decode.
        self.assertEqual(
            decode_client_message('{"type":"submit_prompt","text":"hi"}'),
            SubmitPrompt(text="hi", pointing_only=None),
        )
        self.assertEqual(
            decode_client_message('{"type":"stop"}'),
            Stop(reason=None),
        )
        self.assertEqual(
            decode_client_message('{"type":"act","steps":[{"action":"click"},{"action":"scroll","dy":10}]}'),
            Act(steps=(ClickAction(None, None), ScrollAction(dy=10, dx=0)), pointing_only=None),
        )

    def test_all_daemon_events_roundtrip(self) -> None:
        events = [
            StatusEvent(
                state=DaemonState.IDLE,
                mode=ExecutionMode.DRIVE,
                epoch=0,
                bar_visible=False,
                detail=None,
                last_transcript=None,
                last_answer=None,
            ),
            StatusEvent(
                state=DaemonState.LISTENING,
                mode=ExecutionMode.GUIDE,
                epoch=7,
                bar_visible=True,
                detail="capturing",
                last_transcript="highlight settings",
                last_answer="Highlighted settings icon",
            ),
            StatusEvent(
                state=DaemonState.CONFIRMING,
                mode=ExecutionMode.DRY_RUN,
                epoch=8,
                bar_visible=True,
                detail=None,
                last_transcript="delete all",
                last_answer=None,
            ),
            BarVisibilityEvent(visible=True, parked=True),
            AudioLevelEvent(rms=0.084, speaking=True),
            TranscriptEvent(text="switch to workspace 2", source="stt", latency_ms=145),
            OverlayMarkEvent(mark=LabelMark(text="Settings", x=920.0, y=22.0), ttl_ms=7000),
            OverlayMarkEvent(
                mark=BoxMark(x=100.0, y=150.0, w=200.0, h=80.0, label="Menu"),
                ttl_ms=5000,
            ),
            OverlayMarkEvent(
                mark=LineMark(x1=10.0, y1=20.0, x2=990.0, y2=980.0),
                ttl_ms=4000,
            ),
            OverlayClearEvent(),
            ConfirmRequestEvent(
                id="req-99",
                summary="Close active window",
                reason="Destructive shortcut ctrl+w",
                risk_score=0.82,
                countdown_s=10,
                steps=(
                    PressAction(keys="ctrl+w"),
                    WindowOpAction(op=WindowOperation.CLOSE),
                ),
            ),
            ConfirmResolvedEvent(id="req-99", approved=False, reason="countdown expired"),
            TurnFinishedEvent(
                epoch=9,
                answer="Opened terminal",
                steps_executed=1,
                via="fastpath",
                clocks=SixClocks(obs_ms=0, net_ms=12, inf_ms=4, disp_ms=3, app_ms=15, fb_ms=2),
            ),
            ResponseEvent(ok=True, data={"epoch": 9}, error=None),
            ResponseEvent(ok=False, data=None, error="invalid batch"),
            ErrorEvent(message="provider gateway timeout"),
        ]

        for ev in events:
            raw = encode_daemon_event(ev)
            self.assertNotIn("\n", raw)
            decoded = decode_daemon_event(raw)
            self.assertEqual(decoded, ev)

        # Verify every DaemonState variant decodes.
        for state in DaemonState:
            payload = {
                "type": "status",
                "state": state.value,
                "mode": "drive",
                "epoch": 1,
                "bar_visible": True,
                "detail": None,
                "last_transcript": None,
                "last_answer": None,
            }
            ev = decode_daemon_event(payload)
            self.assertIsInstance(ev, StatusEvent)
            assert isinstance(ev, StatusEvent)
            self.assertEqual(ev.state, state)

    def test_protocol_rejects_malformed_inputs(self) -> None:
        bad_events = [
            "not json",
            "[]",
            '{"type":"unknown_event"}',
            '{"type":"audio_level","rms":true,"speaking":false}',
            '{"type":"bar_visibility","visible":"yes","parked":false}',
            '{"type":"overlay_mark","mark":{"kind":"triangle"},"ttl_ms":1000}',
            '{"type":"overlay_mark","mark":{"kind":"label","text":"x","x":1,"y":2},"ttl_ms":-5}',
            '{"type":"confirm_request","id":"1","summary":"s","reason":"r","risk_score":0.5,"countdown_s":-1,"steps":[]}',
        ]
        for raw in bad_events:
            with self.assertRaises(ProtocolError, msg=f"expected ProtocolError for {raw}"):
                decode_daemon_event(raw)

    def test_socket_path_resolution_priority(self) -> None:
        with mock.patch.dict(
            os.environ,
            {"VOICEMAGIC_SOCKET": "/env/vm.sock", "XDG_RUNTIME_DIR": "/run/user/1000"},
            clear=True,
        ):
            self.assertEqual(resolve_socket_path("/explicit/vm.sock"), Path("/explicit/vm.sock"))
            self.assertEqual(resolve_socket_path(), Path("/env/vm.sock"))

        with mock.patch.dict(os.environ, {"XDG_RUNTIME_DIR": "/run/user/1000"}, clear=True):
            self.assertEqual(
                resolve_socket_path(),
                Path("/run/user/1000/voicemagic/control.sock"),
            )

        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(resolve_socket_path(), Path("/tmp/voicemagic-control.sock"))

    def test_socket_client_subscribe_dispatch_and_reconnect(self) -> None:
        with tempfile.TemporaryDirectory(prefix="vm_sock_") as tmp:
            sock_path = Path(tmp) / "control.sock"
            received_on_server: list[dict] = []
            received_events: list = []
            conn_states: list[bool] = []
            server_conn_count = 0
            second_connect_evt = threading.Event()
            reply_received_evt = threading.Event()

            def run_mock_daemon() -> None:
                nonlocal server_conn_count
                srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                srv.bind(str(sock_path))
                srv.listen(2)
                srv.settimeout(4.0)
                try:
                    # First connection: read Subscribe + GetStatus, emit events, receive ConfirmReply, then drop.
                    conn, _ = srv.accept()
                    server_conn_count += 1
                    conn.settimeout(3.0)
                    rfile = conn.makefile("rb")
                    for _ in range(2):
                        line = rfile.readline()
                        received_on_server.append(json.loads(line.decode("utf-8")))
                    ev1 = StatusEvent(
                        state=DaemonState.CONFIRMING,
                        mode=ExecutionMode.DRIVE,
                        epoch=4,
                        bar_visible=True,
                    )
                    ev2 = OverlayMarkEvent(mark=LabelMark("Here", 500.0, 500.0), ttl_ms=3000)
                    conn.sendall((encode_daemon_event(ev1) + "\n").encode("utf-8"))
                    conn.sendall((encode_daemon_event(ev2) + "\n").encode("utf-8"))
                    reply_line = rfile.readline()
                    received_on_server.append(json.loads(reply_line.decode("utf-8")))
                    reply_received_evt.set()
                    rfile.close()
                    conn.close()

                    # Second connection: confirm automatic backoff reconnect + re-subscribe.
                    conn2, _ = srv.accept()
                    server_conn_count += 1
                    conn2.settimeout(3.0)
                    rfile2 = conn2.makefile("rb")
                    sub_line = rfile2.readline()
                    received_on_server.append(json.loads(sub_line.decode("utf-8")))
                    second_connect_evt.set()
                    rfile2.close()
                    conn2.close()
                finally:
                    srv.close()

            srv_thread = threading.Thread(target=run_mock_daemon, daemon=True)
            srv_thread.start()

            # Wait briefly for socket bind.
            deadline = time.monotonic() + 2.0
            while not sock_path.exists() and time.monotonic() < deadline:
                time.sleep(0.01)

            two_events_evt = threading.Event()

            def on_event(ev) -> None:
                received_events.append(ev)
                if len(received_events) >= 2:
                    two_events_evt.set()

            client = DaemonSocketClient(
                socket_path=sock_path,
                on_event=on_event,
                on_connection_change=lambda c, _r: conn_states.append(c),
                initial_backoff_s=0.05,
                max_backoff_s=0.1,
            )
            client.start()
            try:
                self.assertTrue(two_events_evt.wait(timeout=3.0))
                self.assertTrue(client.send(ConfirmReply(id="c1", approved=False)))
                self.assertTrue(reply_received_evt.wait(timeout=3.0))
                self.assertTrue(second_connect_evt.wait(timeout=3.0))
            finally:
                client.stop()
                srv_thread.join(timeout=3.0)

            self.assertEqual(server_conn_count, 2)
            self.assertEqual(received_on_server[0], {"type": "subscribe", "client": "ui"})
            self.assertEqual(received_on_server[1], {"type": "get_status"})
            self.assertEqual(
                received_on_server[2],
                {"type": "confirm_reply", "id": "c1", "approved": False},
            )
            self.assertEqual(received_on_server[3], {"type": "subscribe", "client": "ui"})
            self.assertIsInstance(received_events[0], StatusEvent)
            self.assertIsInstance(received_events[1], OverlayMarkEvent)
            self.assertIn(True, conn_states)
            self.assertIn(False, conn_states)

    def test_encode_ndjson_line_format(self) -> None:
        frame = encode_ndjson_line(PttStart())
        self.assertEqual(frame, b'{"type":"ptt_start"}\n')


class TestGeometryPlacement(unittest.TestCase):
    """Verify Opensky-style arrow-tip placement across standard and 3440x1440 ultrawide."""

    def _assert_in_bounds(
        self,
        p: LabelPlacement,
        screen_w: float,
        screen_h: float,
        margin: float = 8.0,
    ) -> None:
        self.assertGreaterEqual(p.box_x, margin - 1e-6)
        self.assertGreaterEqual(p.box_y, margin - 1e-6)
        self.assertLessEqual(p.box_x + p.box_w, screen_w - margin + 1e-6)
        self.assertLessEqual(p.box_y + p.box_h, screen_h - margin + 1e-6)
        # Arrow base must stay inside the pill box horizontally.
        self.assertGreaterEqual(p.arrow_left_x, p.box_x)
        self.assertLessEqual(p.arrow_right_x, p.box_x + p.box_w)
        self.assertLessEqual(p.arrow_left_x, p.stem_base_x)
        self.assertGreaterEqual(p.arrow_right_x, p.stem_base_x)

    def test_center_renders_above_target(self) -> None:
        p = place_label(960, 540, 180, 36, 1920, 1080, margin=8)
        self.assertFalse(p.placed_below)
        self.assertLess(p.box_y + p.box_h, p.tip_y)
        self.assertAlmostEqual(p.box_x + p.box_w / 2.0, 960.0)
        self.assertAlmostEqual(p.tip_x, 960.0)
        self.assertAlmostEqual(p.tip_y, 540.0)
        self.assertAlmostEqual(p.stem_base_y, p.box_y + p.box_h)
        self._assert_in_bounds(p, 1920, 1080, margin=8)

    def test_top_edge_flip_condition(self) -> None:
        # Near top edge: y < label_h + 40 and y < screen_h / 2 -> flips below.
        label_h = 40.0
        flipped = place_label(500, label_h + 39.0, 160, label_h, 3440, 1440, margin=8)
        self.assertTrue(flipped.placed_below)
        self.assertGreater(flipped.box_y, flipped.tip_y)
        self.assertAlmostEqual(flipped.stem_base_y, flipped.box_y)
        self._assert_in_bounds(flipped, 3440, 1440, margin=8)

        # At exact threshold y == label_h + 40 -> stays above.
        above = place_label(500, label_h + 40.0, 160, label_h, 3440, 1440, margin=8)
        self.assertFalse(above.placed_below)
        self.assertLess(above.box_y + above.box_h, above.tip_y)
        self._assert_in_bounds(above, 3440, 1440, margin=8)

        # Short display where y >= screen_h / 2 should NOT flip below even if y < label_h + 40.
        short_screen = place_label(200, 65.0, 120, 40.0, 400, 120, margin=8)
        self.assertFalse(short_screen.placed_below)
        self._assert_in_bounds(short_screen, 400, 120, margin=8)

    def test_ultrawide_3440x1440_corners_and_edges(self) -> None:
        sw, sh = 3440.0, 1440.0
        lw, lh = 240.0, 44.0
        points = [
            (0.0, 0.0, True),
            (4.0, 6.0, True),
            (3440.0, 0.0, True),
            (3436.0, 10.0, True),
            (0.0, 1440.0, False),
            (5.0, 1434.0, False),
            (3440.0, 1440.0, False),
            (3435.0, 1432.0, False),
            (1720.0, 720.0, False),
        ]
        for x, y, expect_below in points:
            p = place_label(x, y, lw, lh, sw, sh, margin=8.0)
            self.assertEqual(p.placed_below, expect_below, msg=f"point=({x},{y})")
            self.assertAlmostEqual(p.tip_x, x)
            self.assertAlmostEqual(p.tip_y, y)
            self._assert_in_bounds(p, sw, sh, margin=8.0)

    def test_normalized_0_to_1000_conversions(self) -> None:
        self.assertEqual(norm_to_px(0, 0, 3440, 1440), (0.0, 0.0))
        self.assertEqual(norm_to_px(500, 500, 3440, 1440), (1720.0, 720.0))
        self.assertEqual(norm_to_px(1000, 1000, 3440, 1440), (3440.0, 1440.0))
        # Out-of-range coordinates clamp cleanly to screen boundaries.
        self.assertEqual(norm_to_px(-50, 1200, 3440, 1440), (0.0, 1440.0))

        rx, ry, rw, rh = norm_rect_to_px(250, 500, 500, 250, 3440, 1440)
        self.assertAlmostEqual(rx, 860.0)
        self.assertAlmostEqual(ry, 720.0)
        self.assertAlmostEqual(rw, 1720.0)
        self.assertAlmostEqual(rh, 360.0)

    def test_draggable_bar_position_defaults_and_clamping(self) -> None:
        # 3440x1440 ultrawide top-center default
        dx, dy = default_bar_position(580, 3440, top_margin=20)
        self.assertEqual(dx, 1430)
        self.assertEqual(dy, 20)

        # Clamps strictly within monitor bounds on drag
        self.assertEqual(clamp_bar_position(-200, -50, 580, 180, 3440, 1440, edge_margin=8), (8, 8))
        self.assertEqual(
            clamp_bar_position(5000, 3000, 580, 180, 3440, 1440, edge_margin=8),
            (3440 - 580 - 8, 1440 - 180 - 8),
        )
        self.assertEqual(clamp_bar_position(800, 420, 580, 180, 3440, 1440, edge_margin=8), (800, 420))

    def test_hypr_cursorpos_parsing_for_open_loop_drag(self) -> None:
        from voicemagic_ui.bar import parse_hypr_cursorpos

        self.assertEqual(parse_hypr_cursorpos("1768, 476\n"), (1768, 476))
        self.assertEqual(parse_hypr_cursorpos("0,0"), (0, 0))
        self.assertIsNone(parse_hypr_cursorpos(""))
        self.assertIsNone(parse_hypr_cursorpos("invalid"))


class TestOmarchyTheme(unittest.TestCase):
    """Verify Omarchy colors.toml loading, fallback palette, CSS generation, and hot-reload."""

    def test_parse_classic_omarchy_colors_toml(self) -> None:
        toml_text = """
        background = "#1a1b26"
        foreground = "#c0caf5"
        accent = "#7aa2f7"
        color0 = "#24283b"
        color1 = "#f7768e"
        color2 = "#9ece6a"
        color3 = "#e0af68"
        color4 = "#7dcfff"
        color8 = "#565f89"
        """
        palette = parse_colors_toml(toml_text)
        self.assertEqual(palette.mode, "dark")
        self.assertEqual(palette.background, "#1a1b26")
        self.assertEqual(palette.foreground, "#c0caf5")
        self.assertEqual(palette.accent, "#7aa2f7")
        self.assertEqual(palette.danger, "#f7768e")
        self.assertEqual(palette.ok, "#9ece6a")
        self.assertEqual(palette.warn, "#e0af68")
        self.assertEqual(palette.info, "#7dcfff")
        self.assertEqual(palette.surface, "#24283b")

    def test_parse_modern_omarchy_semantic_colors_toml(self) -> None:
        toml_text = """
        mode = "light"
        accent = "#1e66f5"
        selection = "#ccd0da"
        muted = "#9ca0b0"
        background = "#eff1f5"
        lighter_background = "#e6e9ef"
        foreground = "#4c4f69"
        dark_foreground = "#6c6f85"
        red = "#d20f39"
        green = "#40a02b"
        yellow = "#df8e1d"
        blue = "#1e66f5"
        """
        palette = parse_colors_toml(toml_text)
        self.assertTrue(palette.is_light)
        self.assertEqual(palette.background, "#eff1f5")
        self.assertEqual(palette.foreground, "#4c4f69")
        self.assertEqual(palette.accent, "#1e66f5")
        self.assertEqual(palette.danger, "#d20f39")
        self.assertEqual(palette.ok, "#40a02b")
        self.assertEqual(palette.warn, "#df8e1d")
        self.assertEqual(palette.info, "#1e66f5")

    def test_missing_or_corrupt_theme_falls_back_gracefully(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "does-not-exist.toml"
            self.assertEqual(load_omarchy_theme(missing), default_palette())

            corrupt = Path(tmp) / "broken.toml"
            corrupt.write_text("accent = [not valid toml", encoding="utf-8")
            self.assertEqual(load_omarchy_theme(corrupt), default_palette())

    def test_generated_css_contains_palette_and_parses_cleanly_in_gtk4(self) -> None:
        palette = parse_colors_toml(
            """
            background = "#1e1e2e"
            foreground = "#cdd6f4"
            accent = "#89b4fa"
            color1 = "#f38ba8"
            color2 = "#a6e3a1"
            color3 = "#f9e2af"
            color4 = "#89dceb"
            """
        )
        css = generate_gtk_css(palette)
        for token in (
            palette.foreground,
            palette.accent,
            palette.danger,
            palette.ok,
            palette.warn,
            ".vm-pill",
            ".vm-confirm-card",
            "window.voicemagic-overlay-window",
        ):
            self.assertIn(token, css)

        # Validate CSS directly against GTK4's CssProvider parser.
        from voicemagic_ui.app import _load_css_into_provider
        import gi

        gi.require_version("Gtk", "4.0")
        from gi.repository import Gtk

        provider = Gtk.CssProvider()
        errors = _load_css_into_provider(provider, css)
        self.assertEqual(errors, [], msg=f"Unexpected GTK4 CSS parse errors: {errors}")

    def test_theme_watcher_detects_live_updates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            theme_file = Path(tmp) / "colors.toml"
            theme_file.write_text('accent = "#112233"\n', encoding="utf-8")
            watcher = ThemeWatcher(explicit_path=theme_file)
            self.assertEqual(watcher.palette.accent, "#112233")
            self.assertIsNone(watcher.check_changed())

            # Rewrite with different size & content.
            theme_file.write_text('accent = "#445566"\nbackground = "#101018"\n', encoding="utf-8")
            updated = watcher.check_changed()
            self.assertIsNotNone(updated)
            assert updated is not None
            self.assertEqual(updated.accent, "#445566")
            self.assertEqual(updated.background, "#101018")
            self.assertIsNone(watcher.check_changed())


class TestFailClosedConfirm(unittest.TestCase):
    """Verify SafetyGate confirmation countdown hover-pause and fail-closed auto-deny."""

    def _sample_request(self, req_id: str = "req-1", countdown_s: int = 5) -> ConfirmRequestEvent:
        return ConfirmRequestEvent(
            id=req_id,
            summary="Delete selected directory",
            reason="Destructive command detected",
            risk_score=0.91,
            countdown_s=countdown_s,
            steps=(PressAction(keys="shift+delete"),),
        )

    def test_hover_pauses_and_zero_auto_denies_fail_closed(self) -> None:
        ctrl = ConfirmController()
        ctrl.start(self._sample_request(req_id="c-42", countdown_s=4))
        self.assertTrue(ctrl.active)
        self.assertAlmostEqual(ctrl.fraction(), 1.0)

        # Advance 1.5s normally -> 2.5s left.
        self.assertIsNone(ctrl.tick(1500))
        self.assertEqual(ctrl.remaining_ms, 2500)
        self.assertAlmostEqual(ctrl.fraction(), 2500 / 4000)

        # Hover pauses countdown indefinitely (even if > countdown_s elapses).
        ctrl.set_hovered(True)
        self.assertIsNone(ctrl.tick(10_000))
        self.assertEqual(ctrl.remaining_ms, 2500)
        self.assertTrue(ctrl.active)

        # Leave hover -> resumes from 2.5s.
        ctrl.set_hovered(False)
        self.assertIsNone(ctrl.tick(2000))
        self.assertEqual(ctrl.remaining_ms, 500)
        self.assertTrue(ctrl.active)

        # Hitting 0 automatically fails closed with approved=False.
        reply = ctrl.tick(600)
        self.assertEqual(reply, ConfirmReply(id="c-42", approved=False))
        self.assertFalse(ctrl.active)
        self.assertEqual(ctrl.remaining_ms, 0)

        # Idempotent: subsequent ticks or clicks produce no duplicate reply.
        self.assertIsNone(ctrl.tick(1000))
        self.assertIsNone(ctrl.approve())
        self.assertIsNone(ctrl.deny())

    def test_manual_approve_and_external_resolve(self) -> None:
        ctrl = ConfirmController()
        ctrl.start(self._sample_request(req_id="c-approve", countdown_s=10))
        self.assertEqual(ctrl.approve(), ConfirmReply(id="c-approve", approved=True))
        self.assertFalse(ctrl.active)
        self.assertIsNone(ctrl.deny())

        ctrl.start(self._sample_request(req_id="c-ext", countdown_s=10))
        self.assertFalse(
            ctrl.resolve_external(ConfirmResolvedEvent(id="other-id", approved=False, reason="x"))
        )
        self.assertTrue(ctrl.active)
        self.assertTrue(
            ctrl.resolve_external(
                ConfirmResolvedEvent(id="c-ext", approved=False, reason="cancelled")
            )
        )
        self.assertFalse(ctrl.active)


class TestPackagingFiles(unittest.TestCase):
    """Sanity-check packaging artifacts without touching user config."""

    def test_config_example_toml_matches_protocol_schema(self) -> None:
        cfg_path = REPO_DIR / "packaging" / "config.example.toml"
        raw = cfg_path.read_text(encoding="utf-8")
        # Ensure the example config contains no personal home paths or private LAN hosts.
        self.assertNotIn("/home/", raw)
        self.assertNotIn("/Users/", raw)

        data = tomllib.loads(raw)
        self.assertEqual(data["mode"], "drive")
        self.assertEqual(data["pointer_mode"], "sensitive")

        self.assertEqual(data["stt"]["kind"], "openai-compat")
        self.assertEqual(data["stt"]["base_url"], "http://127.0.0.1:8178")
        self.assertEqual(data["stt"]["endpoint_path"], "/v1/audio/transcriptions")
        self.assertEqual(data["stt"]["model"], "whisper-1")

        self.assertEqual(data["vision"]["kind"], "openai-compat")
        self.assertEqual(data["vision"]["base_url"], "http://127.0.0.1:8080")
        self.assertEqual(data["vision"]["endpoint_path"], "/v1/chat/completions")
        self.assertEqual(data["vision"]["model"], "default")
        self.assertEqual(data["vision"]["max_rounds"], 12)
        self.assertEqual(data["vision"]["max_image_edge"], 2560)
        self.assertEqual(data["vision"]["jpeg_quality"], 88)

        self.assertEqual(data["decider"]["kind"], "local")
        self.assertAlmostEqual(data["decider"]["risk_threshold"], 0.6)

        self.assertTrue(data["safety"]["confirmations"])
        self.assertEqual(data["safety"]["confirm_countdown_s"], 10)
        self.assertTrue(data["safety"]["fail_closed_on_risk_error"])

    def test_systemd_and_hyprland_snippets_present(self) -> None:
        daemon_svc = (REPO_DIR / "packaging" / "voicemagicd.service").read_text(encoding="utf-8")
        ui_svc = (REPO_DIR / "packaging" / "voicemagic-ui.service").read_text(encoding="utf-8")
        hypr_conf = (REPO_DIR / "packaging" / "hyprland-voicemagic.conf").read_text(
            encoding="utf-8"
        )

        for var in ("WAYLAND_DISPLAY", "HYPRLAND_INSTANCE_SIGNATURE", "XDG_RUNTIME_DIR"):
            self.assertIn(var, daemon_svc)
            self.assertIn(var, ui_svc)
        self.assertIn("Restart=on-failure", daemon_svc)
        self.assertIn("PartOf=graphical-session.target", daemon_svc)
        self.assertIn("After=graphical-session.target voicemagicd.service", ui_svc)

        self.assertIn("voicemagic toggle", hypr_conf)
        self.assertIn("voicemagic ptt-start", hypr_conf)
        self.assertIn("voicemagic ptt-stop", hypr_conf)
        self.assertIn("voicemagic stop", hypr_conf)
        self.assertIn("layerrule = noanim, voicemagic-overlay", hypr_conf)


if __name__ == "__main__":
    unittest.main()
