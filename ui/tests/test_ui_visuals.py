"""Tests for the design layer: theme tokens, Cairo visuals, overlay marks, command island."""

from __future__ import annotations

import logging
import math
import sys
import tempfile
import unittest
from pathlib import Path

UI_DIR = Path(__file__).resolve().parent.parent
if str(UI_DIR) not in sys.path:
    sys.path.insert(0, str(UI_DIR))

import cairo  # noqa: E402
import gi  # noqa: E402

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("PangoCairo", "1.0")
from gi.repository import Gdk, Gtk, PangoCairo  # noqa: E402

from voicemagic_ui import visuals  # noqa: E402
from voicemagic_ui.bar import (  # noqa: E402
    BAR_WIDTH_PX,
    BAR_WINDOW_WIDTH_PX,
    LISTEN_CAPTION,
    STOPPABLE_STATES,
    WORKING_STATES,
    CommandBarWindow,
    bar_input_rect,
    format_duration_ms,
    format_turn_meta,
    stage_text_for,
    stop_label_for,
)
from voicemagic_ui.geometry import (  # noqa: E402
    MARK_ARRIVAL_MS,
    MARK_FADE_MS,
    corner_brackets,
    mark_arrival_progress,
    mark_fade_alpha,
    mark_is_animating,
    mark_next_wake_ms,
    place_label,
)
from voicemagic_ui.overlay import (  # noqa: E402
    OverlayInk,
    OverlayWindow,
    box_mark_bounds,
    box_tag_rect,
    draw_box_mark,
    draw_bullseye,
    draw_label_mark,
    draw_line_mark,
    draw_ping,
    inflate_rect,
    label_mark_bounds,
    line_mark_bounds,
    make_text_layout,
    union_rect,
)
from voicemagic_ui.protocol import (  # noqa: E402
    AudioLevelEvent,
    ClickAction,
    ConfirmReply,
    ConfirmRequestEvent,
    ConfirmResolvedEvent,
    DaemonState,
    ErrorEvent,
    ExecutionMode,
    PttStart,
    PttStop,
    SetAutopilot,
    SetMode,
    SixClocks,
    StatusEvent,
    Stop,
    SubmitPrompt,
    ToggleBar,
    TranscriptEvent,
    TurnFinishedEvent,
)
from voicemagic_ui.theme import (  # noqa: E402
    BAR_SHADOW_MARGIN,
    MONO_FONT_STACK,
    UI_FONT_STACK,
    ThemePalette,
    contrast_ratio,
    default_palette,
    derive_depth_tokens,
    ensure_contrast,
    generate_gtk_css,
    normalize_hex,
    parse_colors_toml,
)

LIGHT_TOML = """
mode = "light"
accent = "#1e66f5"
background = "#eff1f5"
lighter_background = "#e6e9ef"
foreground = "#4c4f69"
dark_foreground = "#6c6f85"
muted = "#9ca0b0"
red = "#d20f39"
green = "#40a02b"
yellow = "#df8e1d"
blue = "#1e66f5"
"""

CLASSIC_TOML = """
background = "#1a1b26"
foreground = "#c0caf5"
color0 = "#24283b"
color1 = "#f7768e"
color2 = "#9ece6a"
color3 = "#e0af68"
color4 = "#7aa2f7"
color5 = "#bb9af7"
color6 = "#7dcfff"
color7 = "#a9b1d6"
color8 = "#565f89"
color15 = "#c0caf5"
"""

DEPTH_TOKEN_FIELDS = (
    "background_deep",
    "accent_alt",
    "accent_cool",
    "bright_foreground",
    "subtle_border",
    "keycap_bg",
)


def _surface(width: int = 96, height: int = 96) -> tuple[cairo.ImageSurface, cairo.Context]:
    surface = cairo.ImageSurface(cairo.FORMAT_ARGB32, width, height)
    return surface, cairo.Context(surface)


def _ink_coverage(surface: cairo.ImageSurface) -> int:
    """Count pixels with any alpha (i.e. something was painted)."""
    surface.flush()
    data = bytes(surface.get_data())
    return sum(1 for i in range(3, len(data), 4) if data[i])


def _palettes() -> dict[str, ThemePalette]:
    return {
        "default-dark": default_palette(),
        "omarchy-light": parse_colors_toml(LIGHT_TOML),
        "classic-color0-15": parse_colors_toml(CLASSIC_TOML),
        "sparse": parse_colors_toml('accent = "#ff8800"\n'),
    }


class TestThemeDesignTokens(unittest.TestCase):
    """Depth / aurora tokens, contrast helpers, and CSS validity across theme families."""

    def test_palette_is_backward_compatible_with_twelve_core_fields(self) -> None:
        palette = ThemePalette(
            mode="dark",
            background="#101018",
            surface="#181824",
            surface_alt="#202030",
            border="#303044",
            foreground="#e0e0f0",
            muted="#8080a0",
            accent="#7aa2f7",
            danger="#f7768e",
            ok="#9ece6a",
            warn="#e0af68",
            info="#7dcfff",
        )
        self.assertIsNone(palette.source_path)
        for name in DEPTH_TOKEN_FIELDS:
            value = getattr(palette, name)
            self.assertEqual(normalize_hex(value), value, msg=f"{name} is not a valid hex colour")

    def test_explicit_depth_tokens_are_preserved_and_invalid_ones_replaced(self) -> None:
        base = default_palette()
        custom = ThemePalette(
            mode=base.mode,
            background=base.background,
            surface=base.surface,
            surface_alt=base.surface_alt,
            border=base.border,
            foreground=base.foreground,
            muted=base.muted,
            accent=base.accent,
            danger=base.danger,
            ok=base.ok,
            warn=base.warn,
            info=base.info,
            accent_alt="#ABCDEF",
            keycap_bg="not-a-colour",
        )
        self.assertEqual(custom.accent_alt, "#abcdef")
        self.assertEqual(custom.keycap_bg, base.keycap_bg)

    def test_contrast_ratio_bounds_and_symmetry(self) -> None:
        self.assertAlmostEqual(contrast_ratio("#000000", "#ffffff"), 21.0, places=3)
        self.assertAlmostEqual(contrast_ratio("#777777", "#777777"), 1.0, places=6)
        self.assertAlmostEqual(
            contrast_ratio("#1a1b26", "#c0caf5"), contrast_ratio("#c0caf5", "#1a1b26")
        )

    def test_ensure_contrast_nudges_only_when_needed(self) -> None:
        # Already legible: returned untouched (normalised).
        self.assertEqual(ensure_contrast("#FFFFFF", "#000000", 4.5, "#ffffff"), "#ffffff")
        # A pastel on a pale background must be pushed toward the dark anchor.
        fixed = ensure_contrast("#bcd0ff", "#eff1f5", 4.5, "#000000")
        self.assertNotEqual(fixed, "#bcd0ff")
        self.assertGreaterEqual(contrast_ratio(fixed, "#eff1f5"), 4.5)

    def test_derive_depth_tokens_follow_theme_mode(self) -> None:
        common = dict(accent="#7aa2f7", danger="#f7768e", ok="#9ece6a", info="#7dcfff")
        dark = derive_depth_tokens(mode="dark", background="#1a1b26", foreground="#c0caf5", **common)
        light = derive_depth_tokens(
            mode="light", background="#eff1f5", foreground="#4c4f69", **common
        )
        self.assertEqual(set(dark), set(DEPTH_TOKEN_FIELDS))
        self.assertEqual(set(light), set(DEPTH_TOKEN_FIELDS))
        # Dark themes get a deeper well and brighter text; light themes darker text.
        self.assertGreater(
            contrast_ratio(dark["bright_foreground"], "#1a1b26"),
            contrast_ratio("#c0caf5", "#1a1b26"),
        )
        self.assertGreater(
            contrast_ratio(light["bright_foreground"], "#eff1f5"),
            contrast_ratio("#4c4f69", "#eff1f5"),
        )
        self.assertLess(
            contrast_ratio(dark["background_deep"], "#000000"),
            contrast_ratio("#1a1b26", "#000000"),
        )
        # When the info colour is the accent, a distinct cool partner is synthesised.
        same = derive_depth_tokens(
            mode="dark",
            background="#1a1b26",
            foreground="#c0caf5",
            accent="#7aa2f7",
            danger="#f7768e",
            ok="#9ece6a",
            info="#7aa2f7",
        )
        self.assertNotEqual(same["accent_cool"], "#7aa2f7")

    def test_shadow_margin_and_font_stacks_are_sane(self) -> None:
        self.assertEqual(len(BAR_SHADOW_MARGIN), 4)
        self.assertTrue(all(isinstance(v, int) and v >= 0 for v in BAR_SHADOW_MARGIN))
        self.assertIn("monospace", MONO_FONT_STACK)
        self.assertIn("JetBrainsMono Nerd Font", MONO_FONT_STACK)
        self.assertIn("sans", UI_FONT_STACK.lower())

    def test_css_parses_with_zero_errors_for_every_theme_family(self) -> None:
        from voicemagic_ui.app import _load_css_into_provider

        top, right, bottom, left = BAR_SHADOW_MARGIN
        for name, palette in _palettes().items():
            with self.subTest(theme=name):
                css = generate_gtk_css(palette)
                errors = _load_css_into_provider(Gtk.CssProvider(), css)
                self.assertEqual(errors, [], msg=f"{name}: GTK4 CSS parse errors: {errors}")
                self.assertIn(f"margin: {top}px {right}px {bottom}px {left}px", css)
                for unsupported in ("backdrop-filter", "user-select", "cursor:", " gap:"):
                    self.assertNotIn(unsupported, css)

    def test_css_styles_every_class_the_command_island_uses(self) -> None:
        css = generate_gtk_css(default_palette())
        for selector in (
            ".vm-main-row",
            ".vm-chrome",
            ".vm-grip",
            "entry.vm-entry",
            "button.vm-mode-pill",
            ".vm-mode-drive",
            ".vm-mode-guide",
            ".vm-mode-dry-run",
            "button.vm-round-btn",
            "button.vm-mic-btn",
            ".vm-mic-active",
            "button.vm-send-btn",
            ".vm-send-ready",
            "button.vm-stop-btn",
            "button.vm-close-btn",
            ".vm-listen-drawer",
            ".vm-listen-caption",
            ".vm-stage-row",
            ".vm-stage-label",
            ".vm-stage-elapsed",
            ".vm-response-card",
            ".vm-card-prompt",
            ".vm-card-answer",
            ".vm-card-error",
            ".vm-card-edge",
            ".vm-card-kicker",
            ".vm-card-body",
            ".vm-meta-pill",
            "button.vm-dismiss-btn",
            ".vm-confirm-hovered",
            ".vm-risk-badge",
            ".vm-risk-high",
            ".vm-confirm-steps",
            ".vm-countdown-paused",
            "button.vm-deny-btn",
            "button.vm-approve-btn",
            ".vm-hints",
            ".vm-keycap",
            ".vm-dragging",
        ) + tuple(f".vm-state-{state.value}" for state in DaemonState if state != DaemonState.IDLE) + (
            ".vm-state-offline",
        ):
            self.assertIn(selector, css, msg=f"stylesheet is missing {selector}")

    def test_tinted_text_stays_legible_on_light_and_dark_themes(self) -> None:
        for name, palette in _palettes().items():
            with self.subTest(theme=name):
                self.assertGreaterEqual(
                    contrast_ratio(palette.bright_foreground, palette.background), 4.5
                )


class TestVisualMath(unittest.TestCase):
    """Pure animation / signal helpers behind the Cairo motion graphics."""

    def test_clamp_and_easing_are_bounded_and_monotonic(self) -> None:
        self.assertEqual(visuals.clamp01(-3.0), 0.0)
        self.assertEqual(visuals.clamp01(7.0), 1.0)
        self.assertEqual(visuals.clamp01(float("nan")), 0.0)
        for ease in (visuals.ease_out_cubic, visuals.ease_in_out_sine):
            self.assertAlmostEqual(ease(0.0), 0.0)
            self.assertAlmostEqual(ease(1.0), 1.0)
            self.assertAlmostEqual(ease(-1.0), 0.0)
            self.assertAlmostEqual(ease(2.0), 1.0)
            samples = [ease(i / 20.0) for i in range(21)]
            self.assertEqual(samples, sorted(samples))

    def test_mix_rgb_and_lerp(self) -> None:
        self.assertEqual(visuals.lerp(2.0, 6.0, 0.25), 3.0)
        self.assertEqual(visuals.mix_rgb((0.0, 0.0, 0.0), (1.0, 0.5, 0.0), 0.5), (0.5, 0.25, 0.0))
        self.assertEqual(visuals.mix_rgb((0.2, 0.2, 0.2), (1.0, 1.0, 1.0), -4.0), (0.2, 0.2, 0.2))

    def test_rms_to_level_matches_perceptual_curve_and_rejects_bad_input(self) -> None:
        self.assertEqual(visuals.rms_to_level(0.0), 0.0)
        self.assertEqual(visuals.rms_to_level(-0.5), 0.0)
        self.assertEqual(visuals.rms_to_level(float("nan")), 0.0)
        self.assertEqual(visuals.rms_to_level("loud"), 0.0)  # type: ignore[arg-type]
        self.assertAlmostEqual(visuals.rms_to_level(0.01), math.sqrt(0.01) * 2.2)
        self.assertEqual(visuals.rms_to_level(1.0), 1.0)

    def test_smooth_toward_rises_faster_than_it_falls(self) -> None:
        self.assertEqual(visuals.smooth_toward(0.3, 1.0, 0.0), 0.3)
        rise = visuals.smooth_toward(0.0, 1.0, 0.05)
        fall = 1.0 - visuals.smooth_toward(1.0, 0.0, 0.05)
        self.assertGreater(rise, fall)
        self.assertTrue(0.0 < rise < 1.0)
        # Converges without overshoot regardless of frame rate.
        value = 0.0
        for _ in range(400):
            value = visuals.smooth_toward(value, 0.6, 1 / 144)
        self.assertAlmostEqual(value, 0.6, places=4)

    def test_orb_mode_resolution_and_idle_modes_are_static(self) -> None:
        for state in DaemonState:
            self.assertEqual(visuals.orb_mode_for(state.value, True), state.value)
            self.assertEqual(visuals.orb_mode_for(state.value, False), visuals.ORB_OFFLINE)
        self.assertEqual(visuals.orb_mode_for("no-such-state", True), visuals.ORB_IDLE)
        # Idle CPU must be zero: resting modes never request an animation loop.
        for mode in (
            visuals.ORB_IDLE,
            visuals.ORB_PAUSED,
            visuals.ORB_ERROR,
            visuals.ORB_OFFLINE,
        ):
            self.assertFalse(visuals.orb_is_animated(mode), msg=mode)
        for mode in (
            visuals.ORB_LISTENING,
            visuals.ORB_TRANSCRIBING,
            visuals.ORB_THINKING,
            visuals.ORB_ACTING,
            visuals.ORB_CONFIRMING,
        ):
            self.assertTrue(visuals.orb_is_animated(mode), msg=mode)

    def test_wave_ribbons_are_pinned_at_both_ends_and_stay_in_bounds(self) -> None:
        self.assertAlmostEqual(visuals.wave_envelope(0.0), 0.0)
        self.assertAlmostEqual(visuals.wave_envelope(1.0), 0.0)
        self.assertAlmostEqual(visuals.wave_envelope(0.5), 1.0)
        quiet = visuals.wave_amplitude(0.0, 0.0)
        loud = visuals.wave_amplitude(1.0, 0.0, speaking=True)
        self.assertGreater(loud, quiet)
        self.assertGreater(quiet, 0.0)
        self.assertLessEqual(loud, 1.0)

        width, height = 560.0, 36.0
        for ribbon in range(visuals.WAVE_RIBBON_COUNT):
            for t in (0.0, 0.37, 5.2):
                points = visuals.wave_ribbon_points(width, height, t, 1.0, ribbon, speaking=True)
                self.assertAlmostEqual(points[0][0], 0.0)
                self.assertAlmostEqual(points[-1][0], width)
                self.assertAlmostEqual(points[0][1], height / 2.0)
                self.assertAlmostEqual(points[-1][1], height / 2.0)
                for _x, y in points:
                    self.assertTrue(0.0 <= y <= height, msg=f"ribbon {ribbon} left the canvas")

    def test_shimmer_comet_is_on_the_rail_for_most_of_each_sweep(self) -> None:
        period = visuals.SHIMMER_PERIOD_S
        tail = visuals.SHIMMER_TAIL_FRACTION
        samples = 400
        visible = 0
        previous = None
        for i in range(samples):
            head = visuals.shimmer_head(period * i / samples)
            if previous is not None:
                self.assertGreater(head, previous, msg="comet must only travel forwards")
            previous = head
            if head > 0.02 and head - tail < 0.98:
                visible += 1
        self.assertGreater(visible / samples, 0.85)

    def test_shimmer_head_sweeps_past_both_ends_and_loops(self) -> None:
        period = visuals.SHIMMER_PERIOD_S
        self.assertLess(visuals.shimmer_head(0.0), 0.0)
        self.assertGreater(visuals.shimmer_head(period * 0.999), 1.0)
        self.assertAlmostEqual(visuals.shimmer_head(0.2), visuals.shimmer_head(0.2 + period))
        self.assertEqual(visuals.shimmer_head(1.0, period=0.0), 0.0)

    def test_visual_colors_resolve_from_every_palette(self) -> None:
        for name, palette in _palettes().items():
            with self.subTest(theme=name):
                colors = visuals.VisualColors.from_palette(palette)
                self.assertEqual(colors.is_light, palette.is_light)
                for channel in colors.accent + colors.deep + colors.bright:
                    self.assertTrue(0.0 <= channel <= 1.0)


class TestCairoDrawing(unittest.TestCase):
    """Every custom-drawn element renders on an offscreen surface without raising."""

    def setUp(self) -> None:
        self.colors = {
            name: visuals.VisualColors.from_palette(palette)
            for name, palette in _palettes().items()
        }

    def test_orb_paints_every_mode_on_light_and_dark(self) -> None:
        for theme, colors in self.colors.items():
            for mode in visuals.ORB_MODES:
                for t in (0.0, 0.83):
                    with self.subTest(theme=theme, mode=mode, t=t):
                        surface, cr = _surface(30, 30)
                        visuals.draw_orb(cr, 30.0, mode, t, 0.6, colors)
                        self.assertGreater(_ink_coverage(surface), 40)

    def test_unknown_orb_mode_falls_back_to_a_visible_orb(self) -> None:
        surface, cr = _surface(30, 30)
        visuals.draw_orb(cr, 30.0, "mystery", 0.0, 0.0, self.colors["default-dark"])
        self.assertGreater(_ink_coverage(surface), 40)

    def test_every_icon_paints_inside_its_box(self) -> None:
        self.assertEqual(len(set(visuals.ICON_NAMES)), len(visuals.ICON_NAMES))
        for name in visuals.ICON_NAMES:
            for size in (9, 16):
                with self.subTest(icon=name, size=size):
                    surface, cr = _surface(size, size)
                    visuals.draw_icon(cr, name, float(size), (1.0, 1.0, 1.0, 1.0), t=0.4, level=0.5)
                    self.assertGreater(_ink_coverage(surface), 3, msg=f"{name} drew nothing")

    def test_voice_wave_shimmer_and_countdown_render(self) -> None:
        colors = self.colors["default-dark"]
        surface, cr = _surface(560, 36)
        visuals.draw_voice_wave(cr, 560.0, 36.0, 1.3, 0.8, True, colors)
        self.assertGreater(_ink_coverage(surface), 500)

        active, cr_active = _surface(560, 3)
        visuals.draw_shimmer_rail(cr_active, 560.0, 3.0, 0.7, colors, active=True)
        resting, cr_resting = _surface(560, 3)
        visuals.draw_shimmer_rail(cr_resting, 560.0, 3.0, 0.7, colors, active=False)
        active.flush()
        resting.flush()
        self.assertNotEqual(bytes(active.get_data()), bytes(resting.get_data()))

        running, cr_running = _surface(400, 4)
        visuals.draw_countdown_bar(cr_running, 400.0, 4.0, 0.5, False, colors)
        paused, cr_paused = _surface(400, 4)
        visuals.draw_countdown_bar(cr_paused, 400.0, 4.0, 0.5, True, colors)
        running.flush()
        paused.flush()
        # Hover-pause must be visibly different from the running amber bar.
        self.assertNotEqual(bytes(running.get_data()), bytes(paused.get_data()))

        for fraction in (-1.0, 0.0, 1.0, 9.0, float("nan")):
            _s, cr_edge = _surface(400, 4)
            visuals.draw_countdown_bar(cr_edge, 400.0, 4.0, fraction, False, colors)

    def test_degenerate_sizes_are_ignored(self) -> None:
        colors = self.colors["default-dark"]
        _s, cr = _surface(4, 4)
        visuals.draw_shimmer_rail(cr, 0.0, 3.0, 0.0, colors)
        visuals.draw_countdown_bar(cr, 0.0, 0.0, 0.5, False, colors)
        visuals.draw_voice_wave(cr, 0.0, 0.0, 0.0, 0.0, False, colors)
        visuals.draw_orb(cr, 0.0, visuals.ORB_IDLE, 0.0, 0.0, colors)


class TestOverlayMarkTimeline(unittest.TestCase):
    """Arrival ping / TTL fade timing and reticle geometry."""

    def test_arrival_progress_and_fade_alpha(self) -> None:
        self.assertEqual(mark_arrival_progress(0.0), 0.0)
        self.assertAlmostEqual(mark_arrival_progress(MARK_ARRIVAL_MS / 2.0), 0.5)
        self.assertEqual(mark_arrival_progress(MARK_ARRIVAL_MS * 4.0), 1.0)
        self.assertEqual(mark_arrival_progress(10.0, arrival_ms=0.0), 1.0)

        self.assertEqual(mark_fade_alpha(5000.0), 1.0)
        self.assertEqual(mark_fade_alpha(MARK_FADE_MS), 1.0)
        self.assertAlmostEqual(mark_fade_alpha(MARK_FADE_MS / 2.0), 0.5)
        self.assertEqual(mark_fade_alpha(0.0), 0.0)
        self.assertEqual(mark_fade_alpha(-20.0), 0.0)
        self.assertEqual(mark_fade_alpha(10.0, fade_ms=0.0), 1.0)
        ramp = [mark_fade_alpha(ms) for ms in range(0, int(MARK_FADE_MS) + 1, 25)]
        self.assertEqual(ramp, sorted(ramp))

    def test_marks_animate_only_while_arriving_or_fading(self) -> None:
        self.assertTrue(mark_is_animating(0.0, 7000.0))
        self.assertTrue(mark_is_animating(MARK_ARRIVAL_MS - 1.0, 6000.0))
        # Settled and far from expiry: the overlay must be completely idle.
        self.assertFalse(mark_is_animating(MARK_ARRIVAL_MS, 6000.0))
        self.assertFalse(mark_is_animating(3000.0, MARK_FADE_MS))
        self.assertTrue(mark_is_animating(6800.0, MARK_FADE_MS - 1.0))
        self.assertFalse(mark_is_animating(7000.0, 0.0))

    def test_next_wake_lands_on_each_phase_boundary(self) -> None:
        self.assertAlmostEqual(mark_next_wake_ms(100.0, 6900.0), MARK_ARRIVAL_MS - 100.0)
        self.assertAlmostEqual(mark_next_wake_ms(1000.0, 6000.0), 6000.0 - MARK_FADE_MS)
        self.assertAlmostEqual(mark_next_wake_ms(6800.0, 200.0), 200.0)
        self.assertEqual(mark_next_wake_ms(9000.0, -5.0), 0.0)
        # A TTL shorter than the fade still wakes exactly at expiry.
        self.assertAlmostEqual(mark_next_wake_ms(MARK_ARRIVAL_MS, 120.0), 120.0)

    def test_corner_brackets_hug_the_rectangle_and_never_overlap(self) -> None:
        brackets = corner_brackets(10.0, 20.0, 200.0, 100.0, 18.0)
        self.assertEqual(len(brackets), 4)
        self.assertEqual([b[1] for b in brackets], [(10.0, 20.0), (210.0, 20.0), (210.0, 120.0), (10.0, 120.0)])
        self.assertEqual(brackets[0], ((10.0, 38.0), (10.0, 20.0), (28.0, 20.0)))
        # Tiny target: arms are capped at half the short side.
        tiny = corner_brackets(0.0, 0.0, 12.0, 8.0, 18.0)
        self.assertEqual(tiny[0], ((0.0, 4.0), (0.0, 0.0), (4.0, 0.0)))
        self.assertEqual(tiny[2], ((12.0, 4.0), (12.0, 8.0), (8.0, 8.0)))
        degenerate = corner_brackets(5.0, 5.0, -3.0, 0.0, 18.0)
        self.assertEqual(degenerate[0], ((5.0, 5.0), (5.0, 5.0), (5.0, 5.0)))


class TestOverlayDrawing(unittest.TestCase):
    """Overlay marks render offscreen across the arrival timeline and stay inside their bounds."""

    def setUp(self) -> None:
        self.ink = OverlayInk.from_palette(default_palette())
        self.light_ink = OverlayInk.from_palette(parse_colors_toml(LIGHT_TOML))

    def test_rect_helpers(self) -> None:
        self.assertEqual(inflate_rect((10.0, 10.0, 20.0, 30.0), 5.0), (5.0, 5.0, 30.0, 40.0))
        self.assertEqual(
            union_rect((0.0, 0.0, 10.0, 10.0), (5.0, 20.0, 30.0, 5.0)), (0.0, 0.0, 35.0, 25.0)
        )

    def test_ink_tracks_theme_mode(self) -> None:
        self.assertFalse(self.ink.is_light)
        self.assertTrue(self.light_ink.is_light)

    def test_ping_is_visible_mid_flight_and_gone_when_settled(self) -> None:
        mid, cr_mid = _surface(120, 120)
        draw_ping(cr_mid, 60.0, 60.0, 0.4, self.ink.accent)
        self.assertGreater(_ink_coverage(mid), 50)
        done, cr_done = _surface(120, 120)
        draw_ping(cr_done, 60.0, 60.0, 1.0, self.ink.accent)
        self.assertEqual(_ink_coverage(done), 0)

    def test_label_mark_renders_inside_its_damage_bounds(self) -> None:
        for ink in (self.ink, self.light_ink):
            for progress in (0.0, 0.2, 0.6, 1.0):
                with self.subTest(light=ink.is_light, progress=progress):
                    surface, cr = _surface(800, 600)
                    layout, text_w, text_h = make_text_layout(
                        PangoCairo.create_layout(cr), "Click the blue Submit button"
                    )
                    self.assertGreater(text_w, 20.0)
                    pl = place_label(400.0, 300.0, text_w + 28.0, text_h + 16.0, 800.0, 600.0)
                    draw_label_mark(cr, layout, pl, ink, progress)
                    if progress >= 0.2:
                        self.assertGreater(_ink_coverage(surface), 400)
                    bx, by, bw, bh = label_mark_bounds(pl)
                    self._assert_ink_inside(surface, bx, by, bw, bh)

    def test_long_label_text_wraps_within_the_maximum_width(self) -> None:
        _surface_obj, cr = _surface(64, 64)
        _layout, text_w, text_h = make_text_layout(
            PangoCairo.create_layout(cr), "word " * 80, max_width_px=240.0
        )
        self.assertLessEqual(text_w, 241.0)
        self.assertGreater(text_h, 40.0)

    def test_box_mark_with_and_without_tag(self) -> None:
        box = (200.0, 150.0, 260.0, 140.0)
        for progress in (0.1, 0.5, 1.0):
            with self.subTest(progress=progress):
                surface, cr = _surface(800, 600)
                layout, tag_w, tag_h = make_text_layout(PangoCairo.create_layout(cr), "Search field")
                tag = box_tag_rect(box, tag_w + 20.0, tag_h + 10.0, 800.0, 600.0)
                draw_box_mark(cr, box, self.ink, progress, layout, tag)
                self.assertGreater(_ink_coverage(surface), 300)
                self._assert_ink_inside(surface, *box_mark_bounds(box, tag))

        bare, cr_bare = _surface(800, 600)
        draw_box_mark(cr_bare, box, self.ink)
        self.assertGreater(_ink_coverage(bare), 100)
        self._assert_ink_inside(bare, *box_mark_bounds(box, None))

    def test_box_tag_sits_above_or_drops_inside_at_the_top_edge(self) -> None:
        above = box_tag_rect((100.0, 200.0, 300.0, 100.0), 80.0, 24.0, 800.0, 600.0)
        self.assertLess(above[1] + above[3], 200.0)
        inside = box_tag_rect((100.0, 4.0, 300.0, 100.0), 80.0, 24.0, 800.0, 600.0)
        self.assertGreaterEqual(inside[1], 8.0)
        # Never pushed off the right edge of the screen.
        clipped = box_tag_rect((790.0, 200.0, 300.0, 100.0), 80.0, 24.0, 800.0, 600.0)
        self.assertLessEqual(clipped[0] + clipped[2], 792.0)

    def test_line_mark_and_bullseye_render(self) -> None:
        for progress in (0.15, 0.6, 1.0):
            with self.subTest(progress=progress):
                surface, cr = _surface(800, 600)
                draw_line_mark(cr, 120.0, 100.0, 640.0, 460.0, self.ink, progress)
                self.assertGreater(_ink_coverage(surface), 100)
                self._assert_ink_inside(surface, *line_mark_bounds(120.0, 100.0, 640.0, 460.0))
        # Zero-length line must not divide by zero.
        _s, cr_zero = _surface(100, 100)
        draw_line_mark(cr_zero, 50.0, 50.0, 50.0, 50.0, self.ink, 1.0)

        dot, cr_dot = _surface(60, 60)
        draw_bullseye(cr_dot, 30.0, 30.0, self.ink)
        self.assertGreater(_ink_coverage(dot), 30)

    def _assert_ink_inside(
        self, surface: cairo.ImageSurface, x: float, y: float, w: float, h: float
    ) -> None:
        """Nothing may be painted outside a mark's declared bounds (its render node is clipped)."""
        surface.flush()
        data = bytes(surface.get_data())
        stride = surface.get_stride()
        x0, y0 = math.floor(x), math.floor(y)
        x1, y1 = math.ceil(x + w), math.ceil(y + h)
        for row in range(surface.get_height()):
            row_inside = y0 <= row < y1
            base = row * stride
            for col in range(surface.get_width()):
                if row_inside and x0 <= col < x1:
                    continue
                if data[base + col * 4 + 3]:
                    self.fail(f"mark painted at ({col}, {row}) outside bounds {(x, y, w, h)}")


class TestOverlayWindowSizing(unittest.TestCase):
    """A four-edge-anchored layer surface must stay resizable to cover the output."""

    def test_overlay_is_resizable_exactly_when_it_is_a_layer_surface(self) -> None:
        if Gdk.Display.get_default() is None:
            self.skipTest("needs a Wayland/X11 display")
        logging.getLogger("voicemagic_ui.overlay").setLevel(logging.ERROR)
        window = OverlayWindow()
        try:
            # GTK collapses a non-resizable window to its natural size and ignores the
            # compositor's configure, which would shrink the overlay to a corner.
            self.assertEqual(window.get_resizable(), window.layer_shell_ready)
            self.assertFalse(window.get_can_target())
            self.assertFalse(window.is_animating)
        finally:
            window.destroy()


class TestCommandIslandHelpers(unittest.TestCase):
    """Pure formatting / geometry helpers of the command island."""

    def test_format_duration(self) -> None:
        self.assertEqual(format_duration_ms(0), "")
        self.assertEqual(format_duration_ms(-5), "")
        self.assertEqual(format_duration_ms(float("nan")), "")
        self.assertEqual(format_duration_ms("soon"), "")  # type: ignore[arg-type]
        self.assertEqual(format_duration_ms(420), "420ms")
        self.assertEqual(format_duration_ms(1200), "1.2s")
        self.assertEqual(format_duration_ms(9960), "10s")
        self.assertEqual(format_duration_ms(14_400), "14s")
        self.assertEqual(format_duration_ms(65_000), "1m 05s")

    def test_format_turn_meta(self) -> None:
        self.assertEqual(format_turn_meta(1200, 1), "1.2s · 1 step")
        self.assertEqual(format_turn_meta(3400, 4), "3.4s · 4 steps")
        self.assertEqual(format_turn_meta(800, 0), "800ms")
        self.assertEqual(format_turn_meta(0, 2), "2 steps")
        self.assertEqual(format_turn_meta(0, 0), "")

    def test_stage_text_prefers_daemon_detail(self) -> None:
        self.assertEqual(
            stage_text_for(DaemonState.THINKING, "Observing 3440×1440 screen…"),
            "Observing 3440×1440 screen…",
        )
        self.assertEqual(
            stage_text_for(DaemonState.ACTING, "  Acting:\n click(525, 196) "),
            "Acting: click(525, 196)",
        )
        self.assertEqual(stage_text_for(DaemonState.THINKING, None), "THINKING")
        self.assertEqual(stage_text_for(DaemonState.TRANSCRIBING, "   "), "TRANSCRIBING")
        self.assertEqual(stage_text_for(DaemonState.PAUSED, ""), "PAUSED")

    def test_stop_label_and_state_sets(self) -> None:
        self.assertEqual(stop_label_for(DaemonState.LISTENING), "Cancel")
        for state in (DaemonState.TRANSCRIBING, DaemonState.THINKING, DaemonState.ACTING):
            self.assertEqual(stop_label_for(state), "Stop")
            self.assertIn(state, WORKING_STATES)
            self.assertIn(state, STOPPABLE_STATES)
        self.assertIn(DaemonState.CONFIRMING, STOPPABLE_STATES)
        self.assertNotIn(DaemonState.IDLE, STOPPABLE_STATES)
        self.assertNotIn(DaemonState.ERROR, STOPPABLE_STATES)
        self.assertNotIn(DaemonState.LISTENING, WORKING_STATES)

    def test_input_rect_excludes_the_shadow_gutter(self) -> None:
        top, right, bottom, left = BAR_SHADOW_MARGIN
        self.assertEqual(BAR_WINDOW_WIDTH_PX, BAR_WIDTH_PX + left + right)
        self.assertEqual(
            bar_input_rect(BAR_WINDOW_WIDTH_PX, 120),
            (left, top, BAR_WIDTH_PX, 120 - top - bottom),
        )
        self.assertEqual(bar_input_rect(100, 80, (0, 0, 0, 0)), (0, 0, 100, 80))
        x, y, w, h = bar_input_rect(4, 4)
        self.assertEqual((w, h), (0, 0))

    def test_listen_caption_names_the_push_to_talk_chord(self) -> None:
        self.assertIn("SUPER+SHIFT+V", LISTEN_CAPTION.upper())


def _display_available() -> bool:
    try:
        return bool(Gtk.init_check()) and Gdk.Display.get_default() is not None
    except Exception:
        return False


@unittest.skipUnless(_display_available(), "needs a Wayland/X11 display")
class TestCommandIslandBehaviour(unittest.TestCase):
    """Drive the real GTK widget tree (never shown) through daemon events and user actions."""

    def setUp(self) -> None:
        # Plain unittest runs have no layer-shell preload; the fallback notice is expected.
        logging.getLogger("voicemagic_ui.bar").setLevel(logging.ERROR)
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.sent: list[object] = []
        self.accept = True

        def send(msg: object) -> bool:
            if self.accept:
                self.sent.append(msg)
            return self.accept

        self.bar = CommandBarWindow(
            send_message=send,
            start_visible=False,
            position_path=Path(self._tmp.name) / "bar-position.json",
        )
        # Never map a layer surface onto the developer's live desktop from a unit test.
        self.bar._sync_visibility = lambda: None  # type: ignore[method-assign]
        self.addCleanup(self._teardown_bar)
        self.bar.set_connected(True)

    def _teardown_bar(self) -> None:
        bar = self.bar
        bar._stop_confirm_timer()
        bar._stop_stage_clock()
        bar._cancel_note_timer()
        bar.destroy()

    def _status(self, state: DaemonState, detail: str | None = None, **kwargs: object) -> None:
        self.bar.handle_status(
            StatusEvent(
                state=state,
                mode=kwargs.pop("mode", ExecutionMode.DRIVE),  # type: ignore[arg-type]
                epoch=1,
                bar_visible=False,
                detail=detail,
                **kwargs,  # type: ignore[arg-type]
            )
        )

    def _confirm_request(self, req_id: str = "c-1", countdown_s: int = 5) -> ConfirmRequestEvent:
        return ConfirmRequestEvent(
            id=req_id,
            summary="Click “Delete repository”",
            reason="Destructive action detected",
            risk_score=0.91,
            countdown_s=countdown_s,
            steps=(ClickAction(x=0.4, y=0.2),),
        )

    def _revealed(self) -> dict[str, bool]:
        bar = self.bar
        return {
            "listen": bar._listen_revealer.get_reveal_child(),
            "stage": bar._stage_revealer.get_reveal_child(),
            "response": bar._response_revealer.get_reveal_child(),
            "confirm": bar._confirm_revealer.get_reveal_child(),
            "stop": bar._stop_revealer.get_reveal_child(),
        }

    def test_idle_island_is_calm(self) -> None:
        bar = self.bar
        self._status(DaemonState.IDLE)
        self.assertEqual(
            self._revealed(),
            {"listen": False, "stage": False, "response": False, "confirm": False, "stop": False},
        )
        self.assertEqual(bar._orb.mode, visuals.ORB_IDLE)
        self.assertFalse(bar._orb.wants_animation)
        self.assertFalse(bar._orb.is_ticking)
        self.assertFalse(bar._rail.is_ticking)
        self.assertFalse(bar._wave.is_ticking)
        self.assertIsNone(bar._stage_clock_id)
        self.assertIsNone(bar._confirm_timer_id)
        self.assertTrue(bar._send_btn.get_visible())
        self.assertFalse(bar._send_btn.has_css_class("vm-send-ready"))

    def test_offline_island_is_marked_and_fails_soft(self) -> None:
        bar = self.bar
        bar.set_connected(False, "socket closed")
        self.assertTrue(bar._pill.has_css_class("vm-state-offline"))
        self.assertEqual(bar._orb.mode, visuals.ORB_OFFLINE)
        self.assertIn("socket closed", bar._chrome.get_tooltip_text())
        self.assertIn("Connecting", bar._entry.get_placeholder_text())

        # A prompt typed while offline is kept, not silently dropped.
        self.accept = False
        bar._entry.set_text("open the settings")
        bar._submit_entry()
        self.assertEqual(bar._entry.get_text(), "open the settings")
        self.assertEqual(self.sent, [])
        self.assertFalse(bar._response_revealer.get_reveal_child())

        # A mic press that cannot reach the daemon never looks armed.
        bar._mic_btn.set_active(True)
        self.assertFalse(bar._mic_btn.get_active())
        self.assertFalse(bar._mic_btn.has_css_class("vm-mic-active"))

    def test_working_states_drive_stage_drawer_and_stop_button(self) -> None:
        bar = self.bar
        self._status(DaemonState.THINKING, "Observing 3440×1440 screen…")
        shown = self._revealed()
        self.assertTrue(shown["stage"])
        self.assertTrue(shown["stop"])
        self.assertFalse(shown["listen"])
        self.assertEqual(bar._stage_label.get_text(), "Observing 3440×1440 screen…")
        self.assertEqual(bar._stop_label.get_text(), "Stop")
        self.assertTrue(bar._pill.has_css_class("vm-state-thinking"))
        self.assertTrue(bar._stage_box.has_css_class("vm-stage-working"))
        self.assertTrue(bar._rail.wants_animation)
        self.assertIsNotNone(bar._stage_clock_id)
        self.assertTrue(bar._stage_elapsed.get_text().endswith("s"))

        self._status(DaemonState.ACTING, "Acting: click(525, 196)")
        self.assertEqual(bar._stage_label.get_text(), "Acting: click(525, 196)")
        self.assertTrue(bar._pill.has_css_class("vm-state-acting"))
        self.assertFalse(bar._pill.has_css_class("vm-state-thinking"))

        self._status(DaemonState.THINKING)
        self.assertEqual(bar._stage_label.get_text(), "THINKING")

        bar._on_stop_clicked(bar._stop_btn)
        self.assertEqual(self.sent, [Stop(reason="ui_stop")])

        self._status(DaemonState.IDLE)
        self.assertFalse(self._revealed()["stage"])
        self.assertFalse(self._revealed()["stop"])
        self.assertFalse(bar._rail.wants_animation)
        self.assertIsNone(bar._stage_clock_id)
        self.assertEqual(bar._stage_elapsed.get_text(), "")

    def test_listening_morphs_mic_into_send_pill_without_echoing_ptt(self) -> None:
        bar = self.bar
        self._status(DaemonState.LISTENING)
        shown = self._revealed()
        self.assertTrue(shown["listen"])
        self.assertTrue(shown["stop"])
        self.assertFalse(shown["stage"])
        self.assertEqual(bar._stop_label.get_text(), "Cancel")
        self.assertTrue(bar._mic_btn.get_active())
        self.assertTrue(bar._mic_btn.has_css_class("vm-mic-active"))
        self.assertTrue(bar._mic_label.get_visible())
        self.assertEqual(bar._mic_icon.icon_name, "bars")
        self.assertFalse(bar._send_btn.get_visible())
        self.assertTrue(bar._wave.wants_animation)
        # Daemon-driven state sync must not be echoed back as a PTT command.
        self.assertEqual(self.sent, [])

        bar.handle_audio_level(AudioLevelEvent(rms=0.04, speaking=True))

        # Clicking the glowing pill sends the recording.
        bar._mic_btn.set_active(False)
        self.assertEqual(self.sent, [PttStop()])

        self._status(DaemonState.TRANSCRIBING)
        self.assertFalse(self._revealed()["listen"])
        self.assertFalse(bar._mic_btn.has_css_class("vm-mic-active"))
        self.assertEqual(bar._mic_icon.icon_name, "mic")
        self.assertFalse(bar._wave.wants_animation)
        self.assertTrue(bar._send_btn.get_visible())
        self.assertEqual(self.sent, [PttStop()])

    def test_mic_click_from_idle_starts_push_to_talk(self) -> None:
        self._status(DaemonState.IDLE)
        self.bar._mic_btn.set_active(True)
        self.assertEqual(self.sent, [PttStart()])

    def test_typed_prompt_round_trip_fills_the_response_card(self) -> None:
        bar = self.bar
        self._status(DaemonState.IDLE)
        bar._entry.set_text("   ")
        bar._submit_entry()
        self.assertEqual(self.sent, [])

        bar._entry.set_text("  what is on screen?  ")
        self.assertTrue(bar._send_btn.has_css_class("vm-send-ready"))
        bar._submit_entry()
        self.assertEqual(self.sent, [SubmitPrompt(text="what is on screen?")])
        self.assertEqual(bar._entry.get_text(), "")
        self.assertFalse(bar._send_btn.has_css_class("vm-send-ready"))
        self.assertTrue(self._revealed()["response"])
        self.assertTrue(bar._response_card.has_css_class("vm-card-prompt"))
        self.assertEqual(bar._card_prompt.get_text(), "what is on screen?")
        self.assertFalse(bar._card_body.get_visible())

        bar.handle_turn_finished(
            TurnFinishedEvent(
                epoch=1,
                answer="A terminal and a browser.",
                steps_executed=1,
                via="vision",
                clocks=SixClocks(obs_ms=200, net_ms=100, inf_ms=800, disp_ms=100),
            )
        )
        self.assertTrue(bar._response_card.has_css_class("vm-card-answer"))
        self.assertFalse(bar._response_card.has_css_class("vm-card-prompt"))
        self.assertEqual(bar._card_kicker.get_text(), "ANSWER")
        self.assertEqual(bar._card_body.get_text(), "A terminal and a browser.")
        self.assertEqual(bar._card_prompt.get_text(), "what is on screen?")
        self.assertEqual(bar._card_meta.get_text(), "1.2s · 1 step")
        self.assertTrue(bar._card_meta.get_visible())

        bar._on_card_dismiss(bar._dismiss_btn)
        self.assertFalse(self._revealed()["response"])
        # A later status replay must not resurrect a card the user dismissed.
        self._status(DaemonState.IDLE, last_answer="A terminal and a browser.")
        self.assertFalse(self._revealed()["response"])

    def test_turn_without_answer_reports_steps(self) -> None:
        bar = self.bar
        bar.handle_turn_finished(
            TurnFinishedEvent(
                epoch=2, answer=None, steps_executed=3, via="driver", clocks=SixClocks(inf_ms=2500)
            )
        )
        self.assertEqual(bar._card_kicker.get_text(), "DONE")
        self.assertEqual(bar._card_body.get_text(), "3 steps via driver")
        self.assertEqual(bar._card_meta.get_text(), "2.5s")

    def test_transcript_and_error_cards(self) -> None:
        bar = self.bar
        bar.handle_transcript(TranscriptEvent(text="open the browser", source="voice", latency_ms=340))
        self.assertEqual(bar._card_kicker.get_text(), "HEARD")
        self.assertIn("open the browser", bar._card_prompt.get_text())
        self.assertEqual(bar._card_meta.get_text(), "340ms")

        bar.handle_error(ErrorEvent(message="Vision backend unreachable"))
        self.assertTrue(bar._response_card.has_css_class("vm-card-error"))
        self.assertEqual(bar._card_kicker.get_text(), "ERROR")
        self.assertEqual(bar._card_body.get_text(), "Vision backend unreachable")
        self.assertTrue(bar._pill.has_css_class("vm-state-error"))
        self.assertEqual(bar._orb.mode, visuals.ORB_ERROR)
        self.assertFalse(self._revealed()["stop"])

    def test_first_status_after_connect_back_fills_but_never_flashes_a_note(self) -> None:
        bar = self.bar
        self._status(
            DaemonState.IDLE,
            "No speech detected",
            last_transcript="open files",
            last_answer="Opened the file manager.",
        )
        self.assertFalse(self._revealed()["stage"])
        self.assertTrue(self._revealed()["response"])
        self.assertEqual(bar._card_body.get_text(), "Opened the file manager.")
        self.assertEqual(bar._card_prompt.get_text(), "open files")

        # A genuinely new idle detail shows once as a transient note, deduplicated on repeat.
        self._status(DaemonState.THINKING)
        self._status(DaemonState.IDLE, "Stopped")
        self.assertTrue(self._revealed()["stage"])
        self.assertEqual(bar._stage_label.get_text(), "Stopped")
        self.assertFalse(bar._rail.wants_animation)
        timer = bar._note_timer_id
        self.assertIsNotNone(timer)
        self._status(DaemonState.IDLE, "Stopped")
        self.assertEqual(bar._note_timer_id, timer)
        bar._on_note_timeout()
        self.assertFalse(self._revealed()["stage"])

    def test_mode_pill_cycles_and_tracks_daemon_mode(self) -> None:
        bar = self.bar
        self.assertTrue(bar._mode_btn.has_css_class("vm-mode-drive"))
        self.assertTrue(bar._mode_seg_btns[ExecutionMode.DRIVE].has_css_class("vm-mode-seg-active"))
        self.assertEqual(bar._mode_label.get_text(), "ACT")
        bar._on_mode_clicked(bar._mode_btn)
        self.assertEqual(self.sent, [SetMode(mode=ExecutionMode.GUIDE)])
        self.assertTrue(bar._mode_btn.has_css_class("vm-mode-guide"))
        self.assertTrue(bar._mode_seg_btns[ExecutionMode.GUIDE].has_css_class("vm-mode-seg-active"))
        self.assertFalse(bar._mode_seg_btns[ExecutionMode.DRIVE].has_css_class("vm-mode-seg-active"))
        self.assertFalse(bar._mode_btn.has_css_class("vm-mode-drive"))
        self.assertEqual(bar._mode_label.get_text(), "POINT")
        self.assertEqual(bar._mode_icon.icon_name, "mode-point")
        self.assertIn("point", bar._entry.get_placeholder_text())

        self._status(DaemonState.IDLE, mode=ExecutionMode.DRY_RUN)
        self.assertTrue(bar._mode_btn.has_css_class("vm-mode-dry-run"))
        self.assertTrue(bar._mode_seg_btns[ExecutionMode.DRY_RUN].has_css_class("vm-mode-seg-active"))
        self.assertEqual(bar._mode_label.get_text(), "PREVIEW")
        self.assertEqual(bar._mode_icon.icon_name, "mode-preview")

    def test_segmented_mode_switcher_selects_mode_directly(self) -> None:
        bar = self.bar
        bar._set_mode_direct(ExecutionMode.DRY_RUN)
        self.assertEqual(self.sent, [SetMode(mode=ExecutionMode.DRY_RUN)])
        self.assertTrue(bar._mode_seg_btns[ExecutionMode.DRY_RUN].has_css_class("vm-mode-seg-active"))
        # Clicking the already-active segment is a no-op.
        bar._set_mode_direct(ExecutionMode.DRY_RUN)
        self.assertEqual(len(self.sent), 1)
        bar._set_mode_direct(ExecutionMode.GUIDE)
        self.assertEqual(self.sent[-1], SetMode(mode=ExecutionMode.GUIDE))
        self.assertTrue(bar._mode_seg_btns[ExecutionMode.GUIDE].has_css_class("vm-mode-seg-active"))

    def test_close_hides_to_top_bar_and_only_explicit_quit_exits(self) -> None:
        quit_calls: list[bool] = []
        bar = CommandBarWindow(
            send_message=lambda msg: (self.sent.append(msg), True)[1],
            on_quit=lambda: quit_calls.append(True),
            start_visible=True,
            position_path=Path(self._tmp.name) / "bar-pos-quit.json",
        )
        bar._sync_visibility = lambda: None  # type: ignore[method-assign]
        self.addCleanup(bar.destroy)
        bar.set_connected(True)

        # Clicking close hides to the top bar via ToggleBar — never quits.
        bar._on_close_clicked(bar._close_btn)
        self.assertEqual(self.sent, [ToggleBar()])
        self.assertFalse(bar._desired_visible)
        self.assertEqual(quit_calls, [])

        # Window close-request (e.g. Super+W / compositor close) intercepts and hides cleanly.
        self.sent.clear()
        bar._desired_visible = True
        intercepted = bar._on_window_close_request(bar)
        self.assertTrue(intercepted)
        self.assertEqual(self.sent, [ToggleBar()])
        self.assertFalse(bar._desired_visible)
        self.assertEqual(quit_calls, [])

        # Hiding when already hidden does not toggle the bar back open.
        self.sent.clear()
        bar._hide_to_bar()
        self.assertEqual(self.sent, [])

        # Explicit Quit from the right-click context menu invokes on_quit.
        bar._request_quit()
        self.assertEqual(quit_calls, [True])

    def test_autopilot_toggle_and_settings_callback(self) -> None:
        settings_opened: list[bool] = []
        bar = CommandBarWindow(
            send_message=lambda msg: (self.sent.append(msg), True)[1],
            on_open_settings=lambda: settings_opened.append(True),
            start_visible=False,
            position_path=Path(self._tmp.name) / "bar-pos-auto.json",
        )
        bar._sync_visibility = lambda: None  # type: ignore[method-assign]
        self.addCleanup(bar.destroy)
        bar.set_connected(True)

        self.assertFalse(bar._autopilot_btn.has_css_class("vm-auto-active"))
        bar._on_autopilot_clicked(bar._autopilot_btn)
        self.assertEqual(self.sent, [SetAutopilot(enabled=True)])
        self.assertTrue(bar._autopilot_btn.has_css_class("vm-auto-active"))

        # Daemon status event turns autopilot back off and updates header & button cleanly.
        bar.handle_status(
            StatusEvent(
                state=DaemonState.IDLE,
                mode=ExecutionMode.DRIVE,
                epoch=2,
                bar_visible=False,
                autopilot=False,
            )
        )
        self.assertFalse(bar._autopilot_btn.has_css_class("vm-auto-active"))

        # Settings button invokes on_open_settings callback.
        bar._on_settings_clicked(bar._settings_btn)
        self.assertEqual(settings_opened, [True])

    def test_settings_toml_codec_preserves_custom_tables_and_validates(self) -> None:
        from voicemagic_ui.settings import (
            load_config_dict,
            save_config_atomic,
            validate_config_dict,
        )

        cfg_path = Path(self._tmp.name) / "config.toml"
        cfg_path.write_text(
            'mode = "drive"\n'
            'pointer_mode = "standard"\n\n'
            '[vision]\n'
            'base_url = "http://127.0.0.1:8080"\n'
            'model = "generic-vision"\n\n'
            '[apps]\n'
            'notes = ["obsidian"]\n',
            encoding="utf-8",
        )
        loaded = load_config_dict(cfg_path)
        self.assertEqual(loaded["pointer_mode"], "standard")
        self.assertEqual(loaded["voice"]["auto_send_on_silence"], True)
        self.assertEqual(loaded["apps"], {"notes": ["obsidian"]})

        loaded["voice"]["silence_ms"] = 750
        loaded["park_bar_during_capture"] = False
        saved = save_config_atomic(loaded, cfg_path)
        self.assertEqual(saved, cfg_path)
        reloaded = load_config_dict(cfg_path)
        self.assertEqual(reloaded["voice"]["silence_ms"], 750)
        self.assertEqual(reloaded["apps"], {"notes": ["obsidian"]})

        bad = dict(reloaded)
        bad["vision"] = dict(reloaded["vision"], base_url="ftp://invalid")
        self.assertTrue(validate_config_dict(bad))

    def test_confirmation_auto_denies_fail_closed_at_zero(self) -> None:
        bar = self.bar
        self._status(DaemonState.THINKING, "Planning…")
        bar.handle_confirm_request(self._confirm_request("c-timeout", countdown_s=3))
        self.assertTrue(bar.confirm_controller.active)
        shown = self._revealed()
        self.assertTrue(shown["confirm"])
        self.assertTrue(shown["stop"])
        self.assertFalse(shown["stage"])
        self.assertFalse(shown["response"])
        self.assertTrue(bar._pill.has_css_class("vm-state-confirming"))
        self.assertEqual(bar._risk_badge.get_text(), "Risk 0.91")
        self.assertTrue(bar._risk_badge.has_css_class("vm-risk-high"))
        self.assertTrue(bar._confirm_steps.get_text().startswith("1. "))
        self.assertTrue(bar._countdown_label.get_text().startswith("Auto-denying in 3.0s"))
        self.assertAlmostEqual(bar._countdown_bar.fraction, 1.0)
        self.assertIsNotNone(bar._confirm_timer_id)
        self.assertEqual(self.sent, [])

        # Drive the countdown deterministically instead of waiting on the main loop.
        bar._stop_confirm_timer()
        bar._confirm_last_tick_mono -= 1.0
        self.assertTrue(bar._on_confirm_tick())
        self.assertTrue(bar.confirm_controller.active)
        self.assertLess(bar._countdown_bar.fraction, 0.7)
        self.assertEqual(self.sent, [])

        bar._confirm_last_tick_mono -= 5.0
        self.assertFalse(bar._on_confirm_tick())
        self.assertEqual(self.sent, [ConfirmReply(id="c-timeout", approved=False)])
        self.assertFalse(bar.confirm_controller.active)
        self.assertFalse(self._revealed()["confirm"])
        self.assertEqual(
            bar._card_body.get_text(), "Confirmation timed out — denied (fail-closed)."
        )
        self.assertTrue(bar._response_card.has_css_class("vm-card-error"))
        # No second reply, ever.
        self.assertFalse(bar._on_confirm_tick())
        bar._on_confirm_approve(None)
        self.assertEqual(len(self.sent), 1)

    def test_hover_pauses_countdown_and_leaving_resumes_without_a_jump(self) -> None:
        bar = self.bar
        bar.handle_confirm_request(self._confirm_request("c-hover", countdown_s=4))
        bar._stop_confirm_timer()

        bar._on_confirm_hover_enter(None, 0.0, 0.0)  # type: ignore[arg-type]
        self.assertTrue(bar.confirm_controller.hovered)
        self.assertTrue(bar._confirm_card.has_css_class("vm-confirm-hovered"))
        self.assertTrue(bar._countdown_bar.paused)
        self.assertTrue(bar._countdown_label.get_text().startswith("Paused while hovering"))
        self.assertTrue(bar._countdown_label.has_css_class("vm-countdown-paused"))

        # Far longer than the countdown elapses while hovered: still pending, nothing sent.
        bar._confirm_last_tick_mono -= 60.0
        self.assertTrue(bar._on_confirm_tick())
        self.assertTrue(bar.confirm_controller.active)
        self.assertAlmostEqual(bar._countdown_bar.fraction, 1.0)
        self.assertEqual(self.sent, [])

        # Time spent hovering is not charged when the pointer leaves.
        bar._confirm_last_tick_mono -= 60.0
        bar._on_confirm_hover_leave(None)  # type: ignore[arg-type]
        self.assertFalse(bar._countdown_bar.paused)
        self.assertFalse(bar._confirm_card.has_css_class("vm-confirm-hovered"))
        self.assertTrue(bar._on_confirm_tick())
        self.assertTrue(bar.confirm_controller.active)
        self.assertGreater(bar._countdown_bar.fraction, 0.95)
        self.assertTrue(bar._countdown_label.get_text().startswith("Auto-denying in"))

    def test_approve_deny_and_stop_reply_exactly_once(self) -> None:
        bar = self.bar
        bar.handle_confirm_request(self._confirm_request("c-yes"))
        bar._on_confirm_approve(bar._approve_btn)
        self.assertEqual(self.sent, [ConfirmReply(id="c-yes", approved=True)])
        self.assertFalse(self._revealed()["confirm"])
        self.assertIsNone(bar._confirm_timer_id)

        self.sent.clear()
        bar.handle_confirm_request(self._confirm_request("c-no"))
        bar._on_confirm_deny(bar._deny_btn)
        bar._on_confirm_deny(bar._deny_btn)
        self.assertEqual(self.sent, [ConfirmReply(id="c-no", approved=False)])

        self.sent.clear()
        bar.handle_confirm_request(self._confirm_request("c-stop"))
        bar._on_stop_clicked(bar._stop_btn)
        self.assertEqual(
            self.sent, [ConfirmReply(id="c-stop", approved=False), Stop(reason="ui_stop")]
        )
        self.assertFalse(bar.confirm_controller.active)

    def test_escape_denies_confirmation_then_stops_then_hides(self) -> None:
        bar = self.bar
        esc = Gdk.KEY_Escape
        no_mods = Gdk.ModifierType(0)

        self.assertFalse(bar._on_key_pressed(None, Gdk.KEY_a, 0, no_mods))  # type: ignore[arg-type]

        bar.handle_confirm_request(self._confirm_request("c-esc"))
        self.assertTrue(bar._on_key_pressed(None, esc, 0, no_mods))  # type: ignore[arg-type]
        self.assertEqual(self.sent, [ConfirmReply(id="c-esc", approved=False)])
        self.assertFalse(bar.confirm_controller.active)

        self.sent.clear()
        self._status(DaemonState.ACTING)
        self.assertTrue(bar._on_key_pressed(None, esc, 0, no_mods))  # type: ignore[arg-type]
        self.assertEqual(self.sent, [Stop(reason="escape")])

        self.sent.clear()
        self._status(DaemonState.IDLE)
        self.assertTrue(bar._on_key_pressed(None, esc, 0, no_mods))  # type: ignore[arg-type]
        self.assertEqual(self.sent, [ToggleBar()])

    def test_external_resolution_and_disconnect_close_the_card_without_replying(self) -> None:
        bar = self.bar
        bar.handle_confirm_request(self._confirm_request("c-ext"))
        bar.handle_confirm_resolved(ConfirmResolvedEvent(id="other", approved=True, reason=""))
        self.assertTrue(bar.confirm_controller.active)
        self.assertTrue(self._revealed()["confirm"])

        bar.handle_confirm_resolved(
            ConfirmResolvedEvent(id="c-ext", approved=False, reason="cancelled by CLI")
        )
        self.assertFalse(bar.confirm_controller.active)
        self.assertFalse(self._revealed()["confirm"])
        self.assertIsNone(bar._confirm_timer_id)
        self.assertEqual(bar._card_kicker.get_text(), "DENIED")
        self.assertEqual(bar._card_body.get_text(), "cancelled by CLI")

        bar.handle_confirm_request(self._confirm_request("c-ok"))
        bar.handle_confirm_resolved(ConfirmResolvedEvent(id="c-ok", approved=True, reason="voice"))
        self.assertFalse(self._revealed()["confirm"])
        self.assertEqual(bar._note_text, "Approved: voice")

        # Daemon vanishes mid-confirmation: fail closed locally, approve is now inert.
        bar.handle_confirm_request(self._confirm_request("c-gone"))
        bar.set_connected(False, "daemon exited")
        self.assertFalse(bar.confirm_controller.active)
        self.assertFalse(self._revealed()["confirm"])
        self.assertIsNone(bar._confirm_timer_id)
        bar._on_confirm_approve(bar._approve_btn)
        self.assertEqual(self.sent, [])

    def test_low_risk_request_without_reason_or_steps(self) -> None:
        bar = self.bar
        bar.handle_confirm_request(
            ConfirmRequestEvent(
                id="c-low", summary="Open a URL", reason="  ", risk_score=0.3, countdown_s=5, steps=()
            )
        )
        self.assertFalse(bar._risk_badge.has_css_class("vm-risk-high"))
        self.assertFalse(bar._confirm_reason.get_visible())
        self.assertFalse(bar._confirm_steps.get_visible())

    def test_island_keeps_its_width_with_very_long_content(self) -> None:
        bar = self.bar
        long_text = "supercalifragilistic " * 60
        self._status(DaemonState.THINKING, long_text)
        bar.handle_error(ErrorEvent(message=long_text))
        bar._entry.set_text(long_text)
        bar.handle_confirm_request(
            ConfirmRequestEvent(
                id="c-long",
                summary=long_text,
                reason=long_text,
                risk_score=0.8,
                countdown_s=5,
                steps=(ClickAction(x=0.1, y=0.1),) * 6,
            )
        )
        _minimum, natural, _min_base, _nat_base = bar._pill.measure(Gtk.Orientation.HORIZONTAL, -1)
        self.assertEqual(natural, BAR_WINDOW_WIDTH_PX)

    def test_theme_can_be_swapped_live(self) -> None:
        self.bar.apply_theme(parse_colors_toml(LIGHT_TOML))
        self.bar.apply_theme(default_palette())

    def test_hint_strip_lists_the_documented_shortcuts(self) -> None:
        texts: list[str] = []
        child = self.bar._hints_footer.get_first_child()
        while child is not None:
            if isinstance(child, Gtk.Label):
                texts.append(child.get_text())
            child = child.get_next_sibling()
        for chord in ("Super+Alt+V", "Super+Shift+V", "Super+Alt+Esc", "R-Click"):
            self.assertIn(chord, texts)
        for word in ("toggle", "talk", "stop", "menu", "Hold"):
            self.assertIn(word, texts)


if __name__ == "__main__":
    unittest.main()
