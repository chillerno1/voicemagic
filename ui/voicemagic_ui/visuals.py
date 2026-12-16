"""Bespoke Cairo motion graphics for the VoiceMagic command island.

Everything here is drawn by hand with Cairo so the island has its own visual
identity instead of stock toolkit widgets:

* `LivingOrbWidget`   - the state orb (glass idle, audio ripples, orbital comet,
                         amber shield, crimson ring).
* `VoiceWaveWidget`   - three overlapping aurora ribbons driven by microphone RMS.
* `ShimmerRailWidget` - a 3px indeterminate comet rail for long-running stages.
* `CountdownBarWidget`- the fail-closed confirmation countdown bar.
* `IconWidget`        - crisp vector glyphs that inherit the CSS `color`.

The module is split in two layers. The pure layer (easing, smoothing, geometry,
`draw_*` functions) only needs a `cairo.Context`, so it is unit-testable on an
`ImageSurface`. The widget layer wraps those functions in `Gtk.DrawingArea`s
whose frame-clock tick callbacks run *only* while the widget is both mapped and
actually animating, so an idle island costs no CPU at all.
"""

from __future__ import annotations

import math
from dataclasses import dataclass
from typing import Optional

import cairo
import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")

from gi.repository import Gdk, Gtk  # noqa: E402

from .theme import ThemePalette, default_palette, hex_to_rgb_floats  # noqa: E402

RGB = tuple[float, float, float]
RGBA = tuple[float, float, float, float]

TAU = math.tau
WHITE: RGB = (1.0, 1.0, 1.0)

# Orb modes. Daemon states map onto these through `orb_mode_for`.
ORB_IDLE = "idle"
ORB_LISTENING = "listening"
ORB_TRANSCRIBING = "transcribing"
ORB_THINKING = "thinking"
ORB_ACTING = "acting"
ORB_CONFIRMING = "confirming"
ORB_PAUSED = "paused"
ORB_ERROR = "error"
ORB_OFFLINE = "offline"

ORB_MODES = (
    ORB_IDLE,
    ORB_LISTENING,
    ORB_TRANSCRIBING,
    ORB_THINKING,
    ORB_ACTING,
    ORB_CONFIRMING,
    ORB_PAUSED,
    ORB_ERROR,
    ORB_OFFLINE,
)

# Only these modes run a frame-clock loop; every other mode is a static frame.
ANIMATED_ORB_MODES = frozenset(
    {ORB_LISTENING, ORB_TRANSCRIBING, ORB_THINKING, ORB_ACTING, ORB_CONFIRMING}
)

ICON_NAMES = (
    "mic",
    "bars",
    "send",
    "stop",
    "close",
    "grip",
    "mode-act",
    "mode-point",
    "mode-preview",
    "shield",
    "check",
    "pause",
)

# Audio smoothing: fast attack so speech onsets feel immediate, slow release so
# the ~10 Hz level feed from the daemon reads as fluid motion at 60 fps.
LEVEL_ATTACK_PER_S = 18.0
LEVEL_RELEASE_PER_S = 4.5

SHIMMER_PERIOD_S = 1.45
SHIMMER_TAIL_FRACTION = 0.42


# ---------------------------------------------------------------------------
# Pure helpers
# ---------------------------------------------------------------------------


def clamp01(value: float) -> float:
    """Clamp to 0..1, mapping NaN to 0 so bad input can never poison a draw."""
    if value != value:  # NaN
        return 0.0
    return 0.0 if value < 0.0 else 1.0 if value > 1.0 else float(value)


def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


def ease_out_cubic(t: float) -> float:
    t = clamp01(t)
    return 1.0 - (1.0 - t) ** 3


def ease_in_out_sine(t: float) -> float:
    t = clamp01(t)
    return 0.5 - 0.5 * math.cos(math.pi * t)


def mix_rgb(c1: RGB, c2: RGB, t: float) -> RGB:
    t = clamp01(t)
    return (lerp(c1[0], c2[0], t), lerp(c1[1], c2[1], t), lerp(c1[2], c2[2], t))


def rms_to_level(rms: float) -> float:
    """Map linear microphone RMS onto a perceptual 0..1 meter level."""
    try:
        value = float(rms)
    except (TypeError, ValueError):
        return 0.0
    if value != value or value <= 0.0:
        return 0.0
    return min(1.0, math.sqrt(value) * 2.2)


def smooth_toward(
    current: float,
    target: float,
    dt: float,
    *,
    attack: float = LEVEL_ATTACK_PER_S,
    release: float = LEVEL_RELEASE_PER_S,
) -> float:
    """Frame-rate independent exponential smoothing with separate rise/fall rates."""
    if dt <= 0.0:
        return current
    rate = attack if target > current else release
    blend = 1.0 - math.exp(-rate * dt)
    return current + (target - current) * blend


def orb_mode_for(state: str, connected: bool) -> str:
    """Resolve the orb mode from a daemon state value and the socket state."""
    if not connected:
        return ORB_OFFLINE
    return state if state in ORB_MODES else ORB_IDLE


def orb_is_animated(mode: str) -> bool:
    return mode in ANIMATED_ORB_MODES


# (spatial cycles, temporal speed rad/s, amplitude share, phase offset)
_RIBBONS = (
    (1.30, 2.1, 1.00, 0.0),
    (2.05, -2.9, 0.70, 1.7),
    (3.10, 3.7, 0.44, 3.9),
)
WAVE_RIBBON_COUNT = len(_RIBBONS)


def wave_envelope(u: float) -> float:
    """Taper that pins both ends of a ribbon to the baseline."""
    return math.sin(math.pi * clamp01(u)) ** 2


def wave_amplitude(level: float, t: float, speaking: bool = False) -> float:
    """Overall 0..1 ribbon amplitude: a slow breath at silence, a swell with voice."""
    breath = 0.15 + 0.045 * math.sin(t * 1.6)
    drive = clamp01(level) ** 0.65
    return clamp01(breath + drive * (0.95 if speaking else 0.78))


def wave_ribbon_points(
    width: float,
    height: float,
    t: float,
    level: float,
    ribbon: int,
    *,
    speaking: bool = False,
    step: float = 4.0,
) -> list[tuple[float, float]]:
    """Sample one harmonic ribbon as `(x, y)` points across `width`."""
    cycles, speed, share, offset = _RIBBONS[ribbon % WAVE_RIBBON_COUNT]
    mid = height / 2.0
    reach = max(0.0, mid - 2.0) * share * wave_amplitude(level, t, speaking)
    count = max(2, int(math.ceil(max(1.0, width) / max(1.0, step))))
    points: list[tuple[float, float]] = []
    for i in range(count + 1):
        u = i / count
        carrier = math.sin(TAU * cycles * u + t * speed + offset)
        harmonic = 0.35 * math.sin(TAU * cycles * 2.3 * u - t * speed * 1.4 + offset * 0.6)
        y = mid - reach * wave_envelope(u) * (carrier + harmonic) / 1.35
        points.append((u * width, y))
    return points


def shimmer_head(t: float, period: float = SHIMMER_PERIOD_S) -> float:
    """Comet head position as a fraction of the rail width (overshoots both ends)."""
    if period <= 0.0:
        return 0.0
    phase = (t % period) / period
    # Mostly linear with a touch of ease, so the comet spends its time on the
    # rail instead of idling off either end.
    eased = 0.7 * phase + 0.3 * ease_in_out_sine(phase)
    return -0.04 + (1.08 + SHIMMER_TAIL_FRACTION) * eased


@dataclass(frozen=True)
class VisualColors:
    """Theme colours resolved to float RGB triples for Cairo."""

    accent: RGB
    accent_alt: RGB
    accent_cool: RGB
    ok: RGB
    warn: RGB
    danger: RGB
    foreground: RGB
    bright: RGB
    muted: RGB
    background: RGB
    deep: RGB
    is_light: bool = False

    @classmethod
    def from_palette(cls, palette: ThemePalette) -> "VisualColors":
        return cls(
            accent=hex_to_rgb_floats(palette.accent),
            accent_alt=hex_to_rgb_floats(palette.accent_alt),
            accent_cool=hex_to_rgb_floats(palette.accent_cool),
            ok=hex_to_rgb_floats(palette.ok),
            warn=hex_to_rgb_floats(palette.warn),
            danger=hex_to_rgb_floats(palette.danger),
            foreground=hex_to_rgb_floats(palette.foreground),
            bright=hex_to_rgb_floats(palette.bright_foreground),
            muted=hex_to_rgb_floats(palette.muted),
            background=hex_to_rgb_floats(palette.background),
            deep=hex_to_rgb_floats(palette.background_deep),
            is_light=palette.is_light,
        )


# ---------------------------------------------------------------------------
# Cairo primitives
# ---------------------------------------------------------------------------


def _rgba(cr: cairo.Context, color: RGB, alpha: float = 1.0) -> None:
    cr.set_source_rgba(color[0], color[1], color[2], clamp01(alpha))


def rounded_rect(cr: cairo.Context, x: float, y: float, w: float, h: float, r: float) -> None:
    r = max(0.0, min(r, w / 2.0, h / 2.0))
    cr.new_sub_path()
    cr.arc(x + w - r, y + r, r, -math.pi / 2.0, 0.0)
    cr.arc(x + w - r, y + h - r, r, 0.0, math.pi / 2.0)
    cr.arc(x + r, y + h - r, r, math.pi / 2.0, math.pi)
    cr.arc(x + r, y + r, r, math.pi, 1.5 * math.pi)
    cr.close_path()


def _halo(cr: cairo.Context, radius_in: float, radius_out: float, color: RGB, alpha: float) -> None:
    """Soft radial glow centred on the origin."""
    glow = cairo.RadialGradient(0.0, 0.0, radius_in, 0.0, 0.0, radius_out)
    glow.add_color_stop_rgba(0.0, color[0], color[1], color[2], clamp01(alpha))
    glow.add_color_stop_rgba(1.0, color[0], color[1], color[2], 0.0)
    cr.set_source(glow)
    cr.arc(0.0, 0.0, radius_out, 0.0, TAU)
    cr.fill()


def _glass_core(
    cr: cairo.Context,
    radius: float,
    inner: RGB,
    outer: RGB,
    *,
    glow_alpha: float = 0.22,
    is_light: bool = False,
) -> None:
    """A lit glass bead: halo, shaded body, rim light, and specular highlight."""
    _halo(cr, radius * 0.7, radius * 1.85, inner, glow_alpha)

    body = cairo.RadialGradient(-radius * 0.32, -radius * 0.38, radius * 0.08, 0.0, 0.0, radius)
    lit = mix_rgb(inner, WHITE, 0.55)
    body.add_color_stop_rgba(0.0, lit[0], lit[1], lit[2], 1.0)
    body.add_color_stop_rgba(0.55, inner[0], inner[1], inner[2], 0.98)
    body.add_color_stop_rgba(1.0, outer[0], outer[1], outer[2], 0.94)
    cr.set_source(body)
    cr.arc(0.0, 0.0, radius, 0.0, TAU)
    cr.fill()

    # Rim light keeps the bead crisp against both dark and light shells.
    cr.set_line_width(0.7)
    _rgba(cr, WHITE, 0.30 if is_light else 0.20)
    cr.arc(0.0, 0.0, max(0.1, radius - 0.35), 0.0, TAU)
    cr.stroke()

    # Specular highlight, upper left.
    cr.save()
    cr.translate(-radius * 0.30, -radius * 0.42)
    cr.scale(radius * 0.42, radius * 0.24)
    _rgba(cr, WHITE, 0.55)
    cr.arc(0.0, 0.0, 1.0, 0.0, TAU)
    cr.fill()
    cr.restore()


def _comet(
    cr: cairo.Context,
    radius: float,
    head_angle: float,
    span: float,
    tail: RGB,
    head: RGB,
    *,
    width: float = 2.2,
    segments: int = 26,
) -> None:
    """An orbital arc whose tail fades out behind a bright glowing head."""
    cr.set_line_cap(cairo.LINE_CAP_BUTT)
    start = head_angle - span
    seg = span / segments
    for i in range(segments):
        k = (i + 1) / segments
        color = mix_rgb(tail, head, k)
        _rgba(cr, color, k**1.7)
        cr.set_line_width(lerp(width * 0.45, width, k))
        a0 = start + i * seg
        # Slight overlap hides seams between segments.
        cr.arc(0.0, 0.0, radius, a0, a0 + seg * 1.25)
        cr.stroke()

    hx = radius * math.cos(head_angle)
    hy = radius * math.sin(head_angle)
    cr.save()
    cr.translate(hx, hy)
    _halo(cr, 0.0, width * 2.3, head, 0.55)
    bright = mix_rgb(head, WHITE, 0.55)
    _rgba(cr, bright, 1.0)
    cr.arc(0.0, 0.0, width * 0.62, 0.0, TAU)
    cr.fill()
    cr.restore()


def _shield_path(cr: cairo.Context, scale: float = 1.0) -> None:
    s = scale
    cr.new_path()
    cr.move_to(0.0, -6.4 * s)
    cr.line_to(5.2 * s, -4.4 * s)
    cr.line_to(5.2 * s, 0.2 * s)
    cr.curve_to(5.2 * s, 3.4 * s, 2.6 * s, 5.4 * s, 0.0, 6.6 * s)
    cr.curve_to(-2.6 * s, 5.4 * s, -5.2 * s, 3.4 * s, -5.2 * s, 0.2 * s)
    cr.line_to(-5.2 * s, -4.4 * s)
    cr.close_path()


# ---------------------------------------------------------------------------
# Orb
# ---------------------------------------------------------------------------


def draw_orb(
    cr: cairo.Context,
    size: float,
    mode: str,
    t: float,
    level: float,
    colors: VisualColors,
) -> None:
    """Draw the living orb for `mode` at time `t` into a `size` x `size` box."""
    if size <= 0.0:
        return
    level = clamp01(level)
    cr.save()
    cr.translate(size / 2.0, size / 2.0)
    cr.scale(size / 30.0, size / 30.0)  # design space: 30 units, origin centred
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    cr.set_line_join(cairo.LINE_JOIN_ROUND)

    if mode == ORB_LISTENING:
        _orb_listening(cr, t, level, colors)
    elif mode in (ORB_TRANSCRIBING, ORB_THINKING, ORB_ACTING):
        _orb_working(cr, mode, t, colors)
    elif mode == ORB_CONFIRMING:
        _orb_confirming(cr, t, colors)
    elif mode == ORB_PAUSED:
        _orb_paused(cr, colors)
    elif mode == ORB_ERROR:
        _orb_error(cr, colors)
    elif mode == ORB_OFFLINE:
        _orb_offline(cr, colors)
    else:
        _orb_idle(cr, colors)
    cr.restore()


def _orb_track(cr: cairo.Context, colors: VisualColors, alpha: float = 0.24) -> None:
    """Crisp Omarchy square telemetry frame (0px radius)."""
    cr.set_line_width(1.2)
    cr.set_line_join(cairo.LINE_JOIN_MITER)
    _rgba(cr, colors.foreground, alpha)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.stroke()


def _orb_idle(cr: cairo.Context, colors: VisualColors) -> None:
    """Architectural square waveform emblem matching Omarchy's sharp data-viz glyph."""
    _orb_track(cr, colors, 0.30)
    cr.set_line_width(1.8)
    cr.set_line_cap(cairo.LINE_CAP_SQUARE)
    cr.set_line_join(cairo.LINE_JOIN_MITER)
    _rgba(cr, colors.accent, 0.95)
    cr.move_to(-6.8, 2.2)
    cr.line_to(-3.4, -4.6)
    cr.line_to(0.0, 3.8)
    cr.line_to(3.4, -4.6)
    cr.line_to(6.8, 2.2)
    cr.stroke()


def _orb_listening(cr: cairo.Context, t: float, level: float, colors: VisualColors) -> None:
    """Crisp square emerald telemetry equalizer bars driven live by mic RMS."""
    cr.set_line_width(1.4)
    _rgba(cr, colors.ok, 0.85)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.stroke()
    _rgba(cr, colors.ok, 0.14)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.fill()
    xs = (-5.5, 0.0, 5.5)
    for idx, x in enumerate(xs):
        wave = 0.5 + 0.5 * math.sin(t * 9.0 + idx * 1.45)
        bar_h = 3.5 + (6.5 + 4.5 * wave) * (0.28 + 0.72 * level)
        _rgba(cr, colors.ok, 0.96)
        cr.rectangle(x - 1.5, -bar_h / 2.0, 3.0, bar_h)
        cr.fill()


def _orb_working(cr: cairo.Context, mode: str, t: float, colors: VisualColors) -> None:
    """Sharp rectilinear perimeter scanner + pulsing center pip."""
    accent = colors.accent_cool if mode == ORB_TRANSCRIBING else (
        colors.accent_alt if mode == ORB_ACTING else colors.accent
    )
    _orb_track(cr, colors, 0.22)
    # 4-corner stepped chase around the square perimeter.
    s = 10.5
    perim = 8.0 * s
    phase = (t * 0.95) % 1.0
    head = phase * perim
    span = perim * 0.34
    steps = 18
    cr.set_line_cap(cairo.LINE_CAP_BUTT)
    for i in range(steps):
        k = (i + 1) / steps
        d0 = (head - span + (i / steps) * span) % perim
        d1 = (head - span + ((i + 1) / steps) * span) % perim

        def _pt(d: float) -> tuple[float, float]:
            side = 2.0 * s
            if d < side:
                return (-s + d, -s)
            if d < 2.0 * side:
                return (s, -s + (d - side))
            if d < 3.0 * side:
                return (s - (d - 2.0 * side), s)
            return (-s, s - (d - 3.0 * side))

        p0, p1 = _pt(d0), _pt(d1)
        if abs(p1[0] - p0[0]) + abs(p1[1] - p0[1]) < s:
            _rgba(cr, accent, k**1.4)
            cr.set_line_width(2.0)
            cr.move_to(*p0)
            cr.line_to(*p1)
            cr.stroke()

    pulse = 0.55 + 0.45 * math.sin(t * 5.0)
    _rgba(cr, accent, pulse)
    cr.rectangle(-3.0, -3.0, 6.0, 6.0)
    cr.fill()


def _orb_confirming(cr: cairo.Context, t: float, colors: VisualColors) -> None:
    pulse = 0.5 + 0.5 * math.sin(t * TAU * 0.85)
    warn = colors.warn
    cr.set_line_width(1.5)
    _rgba(cr, warn, 0.55 + 0.45 * pulse)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.stroke()
    _rgba(cr, warn, 0.14 + 0.08 * pulse)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.fill()
    _rgba(cr, warn, 1.0)
    cr.rectangle(-1.1, -5.5, 2.2, 7.0)
    cr.rectangle(-1.1, 3.2, 2.2, 2.2)
    cr.fill()


def _orb_paused(cr: cairo.Context, colors: VisualColors) -> None:
    warn = colors.warn
    cr.set_line_width(1.4)
    _rgba(cr, warn, 0.72)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.stroke()
    _rgba(cr, warn, 0.95)
    cr.rectangle(-4.0, -4.5, 2.6, 9.0)
    cr.rectangle(1.4, -4.5, 2.6, 9.0)
    cr.fill()


def _orb_error(cr: cairo.Context, colors: VisualColors) -> None:
    danger = colors.danger
    _rgba(cr, danger, 0.15)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.fill()
    cr.set_line_width(1.6)
    _rgba(cr, danger, 0.95)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.stroke()
    cr.rectangle(-1.2, -5.5, 2.4, 7.0)
    cr.rectangle(-1.2, 3.2, 2.4, 2.4)
    cr.fill()


def _orb_offline(cr: cairo.Context, colors: VisualColors) -> None:
    ring = mix_rgb(colors.danger, colors.muted, 0.35)
    cr.set_line_width(1.3)
    cr.set_dash([3.0, 2.5])
    _rgba(cr, ring, 0.85)
    cr.rectangle(-10.5, -10.5, 21.0, 21.0)
    cr.stroke()
    cr.set_dash([])
    _rgba(cr, colors.muted, 0.85)
    cr.rectangle(-2.0, -2.0, 4.0, 4.0)
    cr.fill()


# ---------------------------------------------------------------------------
# Voice wave, shimmer rail, countdown bar
# ---------------------------------------------------------------------------


def _aurora_gradient(
    width: float,
    colors: VisualColors,
    alpha: float,
    shift: int = 0,
) -> cairo.LinearGradient:
    """Horizontal aurora gradient that fades to nothing at both ends."""
    stops = [colors.ok, colors.accent_cool, colors.accent, colors.accent_alt]
    stops = stops[shift % 4:] + stops[: shift % 4]
    grad = cairo.LinearGradient(0.0, 0.0, max(1.0, width), 0.0)
    grad.add_color_stop_rgba(0.0, stops[0][0], stops[0][1], stops[0][2], 0.0)
    for idx, color in enumerate(stops):
        offset = 0.12 + 0.76 * (idx / 3.0)
        grad.add_color_stop_rgba(offset, color[0], color[1], color[2], clamp01(alpha))
    grad.add_color_stop_rgba(1.0, stops[3][0], stops[3][1], stops[3][2], 0.0)
    return grad


def _trace(cr: cairo.Context, points: list[tuple[float, float]]) -> None:
    cr.move_to(*points[0])
    for x, y in points[1:]:
        cr.line_to(x, y)


def draw_voice_wave(
    cr: cairo.Context,
    width: float,
    height: float,
    t: float,
    level: float,
    speaking: bool,
    colors: VisualColors,
) -> None:
    """Draw an Omarchy-style stepped telemetry spectrum driven by microphone RMS."""
    if width <= 2.0 or height <= 2.0:
        return
    level = clamp01(level)
    mid = height / 2.0
    cr.save()

    # Crisp 1px baseline rule.
    _rgba(cr, colors.foreground, 0.14)
    cr.rectangle(0.0, math.floor(mid), width, 1.0)
    cr.fill()

    bars = max(16, min(56, int(width // 9)))
    slot_w = width / bars
    bar_w = max(2.0, math.floor(slot_w * 0.56))
    amp = wave_amplitude(level, t, speaking)
    max_half = max(2.0, mid - 2.0)

    for i in range(bars):
        u = (i + 0.5) / bars
        env = wave_envelope(u)
        h1 = 0.5 + 0.5 * math.sin(TAU * 2.2 * u + t * 5.2)
        h2 = 0.5 + 0.5 * math.sin(TAU * 4.7 * u - t * 3.8 + 1.1)
        mag = env * amp * (0.35 + 0.45 * h1 + 0.20 * h2)
        bar_h = max(2.0, math.floor(mag * max_half * 2.0))
        x = math.floor(i * slot_w + (slot_w - bar_w) / 2.0)
        y = math.floor(mid - bar_h / 2.0)
        col = mix_rgb(colors.ok, colors.accent, u) if speaking else mix_rgb(colors.accent, colors.accent_cool, u)
        _rgba(cr, col, 0.45 + 0.50 * clamp01(mag * 1.4))
        cr.rectangle(x, y, bar_w, bar_h)
        cr.fill()

    cr.restore()


def draw_shimmer_rail(
    cr: cairo.Context,
    width: float,
    height: float,
    t: float,
    colors: VisualColors,
    *,
    active: bool = True,
) -> None:
    """Draw the hairline track and, while `active`, a gradient comet sweeping it."""
    if width <= 0.0 or height <= 0.0:
        return
    cr.save()
    _rgba(cr, colors.foreground, 0.09)
    cr.rectangle(0.0, 0.0, width, height)
    cr.fill()

    if active:
        # A faint aurora wash keeps the rail reading as live between sweeps.
        cr.set_source(_aurora_gradient(width, colors, 0.26, 2))
        cr.rectangle(0.0, 0.0, width, height)
        cr.fill()
        head = shimmer_head(t) * width
        tail = SHIMMER_TAIL_FRACTION * width
        grad = cairo.LinearGradient(head - tail, 0.0, head, 0.0)
        a, b = colors.accent, colors.accent_alt
        tip = mix_rgb(b, WHITE, 0.45)
        grad.add_color_stop_rgba(0.0, a[0], a[1], a[2], 0.0)
        grad.add_color_stop_rgba(0.45, a[0], a[1], a[2], 0.90)
        grad.add_color_stop_rgba(0.88, b[0], b[1], b[2], 1.0)
        grad.add_color_stop_rgba(1.0, tip[0], tip[1], tip[2], 1.0)
        cr.set_source(grad)
        cr.rectangle(head - tail, 0.0, tail, height)
        cr.fill()
    cr.restore()


def draw_countdown_bar(
    cr: cairo.Context,
    width: float,
    height: float,
    fraction: float,
    paused: bool,
    colors: VisualColors,
) -> None:
    """Draw the fail-closed countdown: sharp 0px bar, amber while running, accent while paused."""
    if width <= 0.0 or height <= 0.0:
        return
    fraction = clamp01(fraction)
    cr.save()
    _rgba(cr, colors.foreground, 0.12)
    cr.rectangle(0.0, 0.0, width, height)
    cr.fill()

    fill_w = width * fraction
    if fill_w > 0.5:
        if paused:
            color = colors.accent
        else:
            urgency = clamp01((0.35 - fraction) / 0.35)
            color = mix_rgb(colors.warn, colors.danger, urgency * 0.85)
        _rgba(cr, color, 0.96)
        cr.rectangle(0.0, 0.0, fill_w, height)
        cr.fill()
    cr.restore()


# ---------------------------------------------------------------------------
# Icons (16-unit design grid, stroke-based, inherit a single colour)
# ---------------------------------------------------------------------------


def draw_icon(
    cr: cairo.Context,
    name: str,
    size: float,
    color: RGBA,
    *,
    t: float = 0.0,
    level: float = 0.0,
) -> None:
    """Draw vector glyph `name` into a `size` x `size` box using `color`."""
    if size <= 0.0:
        return
    cr.save()
    cr.scale(size / 16.0, size / 16.0)
    cr.set_source_rgba(*color)
    cr.set_line_width(1.5)
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    cr.set_line_join(cairo.LINE_JOIN_ROUND)

    if name == "mic":
        rounded_rect(cr, 5.6, 1.7, 4.8, 8.0, 2.4)
        cr.stroke()
        cr.new_sub_path()
        cr.arc(8.0, 7.5, 4.7, 0.0, math.pi)
        cr.stroke()
        cr.move_to(8.0, 12.2)
        cr.line_to(8.0, 14.3)
        cr.move_to(5.7, 14.3)
        cr.line_to(10.3, 14.3)
        cr.stroke()
    elif name == "bars":
        swell = 0.30 + 0.70 * clamp01(level)
        for i, x in enumerate((3.2, 6.4, 9.6, 12.8)):
            wobble = 0.5 + 0.5 * math.sin(t * 7.5 + i * 1.45)
            half = 1.3 + 4.6 * swell * (0.35 + 0.65 * wobble)
            rounded_rect(cr, x - 0.95, 8.0 - half, 1.9, half * 2.0, 0.95)
        cr.fill()
    elif name == "send":
        cr.set_line_width(1.8)
        cr.move_to(8.0, 13.0)
        cr.line_to(8.0, 3.5)
        cr.move_to(3.9, 7.5)
        cr.line_to(8.0, 3.3)
        cr.line_to(12.1, 7.5)
        cr.stroke()
    elif name == "stop":
        rounded_rect(cr, 4.1, 4.1, 7.8, 7.8, 2.0)
        cr.fill()
    elif name == "close":
        cr.set_line_width(1.6)
        cr.move_to(4.4, 4.4)
        cr.line_to(11.6, 11.6)
        cr.move_to(11.6, 4.4)
        cr.line_to(4.4, 11.6)
        cr.stroke()
    elif name == "grip":
        for gx in (5.6, 10.4):
            for gy in (3.6, 8.0, 12.4):
                cr.new_sub_path()
                cr.arc(gx, gy, 1.15, 0.0, TAU)
        cr.fill()
    elif name == "mode-act":
        # Pointer arrow: this mode really clicks.
        cr.move_to(4.2, 2.4)
        cr.line_to(4.2, 12.6)
        cr.line_to(7.0, 10.2)
        cr.line_to(8.9, 14.2)
        cr.line_to(10.7, 13.4)
        cr.line_to(8.8, 9.5)
        cr.line_to(12.4, 9.3)
        cr.close_path()
        cr.set_line_width(1.0)
        cr.fill_preserve()
        cr.stroke()
    elif name == "mode-point":
        # Reticle: highlights a target without touching it.
        cr.arc(8.0, 8.0, 4.6, 0.0, TAU)
        cr.stroke()
        for x0, y0, x1, y1 in (
            (8.0, 1.3, 8.0, 3.4),
            (8.0, 12.6, 8.0, 14.7),
            (1.3, 8.0, 3.4, 8.0),
            (12.6, 8.0, 14.7, 8.0),
        ):
            cr.move_to(x0, y0)
            cr.line_to(x1, y1)
        cr.stroke()
        cr.arc(8.0, 8.0, 1.5, 0.0, TAU)
        cr.fill()
    elif name == "mode-preview":
        # Eye: look, do not touch.
        cr.move_to(1.5, 8.0)
        cr.curve_to(4.0, 3.5, 12.0, 3.5, 14.5, 8.0)
        cr.curve_to(12.0, 12.5, 4.0, 12.5, 1.5, 8.0)
        cr.close_path()
        cr.stroke()
        cr.arc(8.0, 8.0, 2.1, 0.0, TAU)
        cr.fill()
    elif name == "shield":
        cr.save()
        cr.translate(8.0, 8.0)
        _shield_path(cr, 1.0)
        cr.restore()
        cr.stroke()
        cr.move_to(5.6, 8.0)
        cr.line_to(7.4, 9.8)
        cr.line_to(10.5, 6.2)
        cr.stroke()
    elif name == "check":
        cr.set_line_width(1.8)
        cr.move_to(3.6, 8.5)
        cr.line_to(6.8, 11.5)
        cr.line_to(12.5, 4.8)
        cr.stroke()
    elif name == "pause":
        rounded_rect(cr, 4.4, 3.6, 2.6, 8.8, 1.0)
        rounded_rect(cr, 9.0, 3.6, 2.6, 8.8, 1.0)
        cr.fill()
    cr.restore()


# ---------------------------------------------------------------------------
# Widgets
# ---------------------------------------------------------------------------


def motion_enabled() -> bool:
    """Honour the desktop-wide reduced-motion preference."""
    settings = Gtk.Settings.get_default()
    if settings is None:
        return True
    try:
        return bool(settings.get_property("gtk-enable-animations"))
    except TypeError:
        return True


class _AnimatedArea(Gtk.DrawingArea):
    """DrawingArea whose frame-clock loop exists only while mapped and animating."""

    def __init__(self, width: int, height: int, palette: Optional[ThemePalette] = None) -> None:
        super().__init__()
        self.set_content_width(width)
        self.set_content_height(height)
        self.set_can_target(False)
        self.set_focusable(False)
        self._colors = VisualColors.from_palette(palette or default_palette())
        self._wants_animation = False
        self._tick_id: Optional[int] = None
        self._last_frame_us: Optional[int] = None
        self._clock = 0.0
        self.set_draw_func(self._on_draw)
        self.connect("map", self._on_map_changed)
        self.connect("unmap", self._on_map_changed)

    @property
    def is_ticking(self) -> bool:
        """True while a frame-clock callback is installed (used by tests)."""
        return self._tick_id is not None

    @property
    def wants_animation(self) -> bool:
        return self._wants_animation

    def set_palette(self, palette: ThemePalette) -> None:
        self._colors = VisualColors.from_palette(palette)
        self.queue_draw()

    def _set_wants_animation(self, wanted: bool) -> None:
        self._wants_animation = bool(wanted)
        self._sync_tick()
        self.queue_draw()

    def _on_map_changed(self, _widget: Gtk.Widget) -> None:
        self._sync_tick()

    def _sync_tick(self) -> None:
        should_run = self._wants_animation and self.get_mapped() and motion_enabled()
        if should_run and self._tick_id is None:
            self._last_frame_us = None
            self._tick_id = self.add_tick_callback(self._on_tick)
        elif not should_run and self._tick_id is not None:
            self.remove_tick_callback(self._tick_id)
            self._tick_id = None

    def _on_tick(self, _widget: Gtk.Widget, frame_clock: Gdk.FrameClock) -> bool:
        now = frame_clock.get_frame_time()
        if self._last_frame_us is None:
            dt = 0.0
        else:
            dt = min(0.1, max(0.0, (now - self._last_frame_us) / 1_000_000.0))
        self._last_frame_us = now
        self._clock += dt
        self._advance(dt)
        self.queue_draw()
        return True

    def _advance(self, dt: float) -> None:
        """Per-frame state update hook for subclasses."""

    def _on_draw(
        self,
        _area: Gtk.DrawingArea,
        cr: cairo.Context,
        width: int,
        height: int,
    ) -> None:
        self._paint(cr, float(width), float(height))

    def _paint(self, cr: cairo.Context, width: float, height: float) -> None:
        raise NotImplementedError


class LivingOrbWidget(_AnimatedArea):
    """The island's state orb. Static when idle, alive only while something happens."""

    def __init__(self, size: int = 30, palette: Optional[ThemePalette] = None) -> None:
        super().__init__(size, size, palette)
        self._mode = ORB_IDLE
        self._level = 0.0
        self._level_target = 0.0
        self.add_css_class("vm-orb")

    @property
    def mode(self) -> str:
        return self._mode

    def set_mode(self, mode: str) -> None:
        mode = mode if mode in ORB_MODES else ORB_IDLE
        if mode == self._mode:
            return
        self._mode = mode
        if mode != ORB_LISTENING:
            self._level = 0.0
            self._level_target = 0.0
        self._set_wants_animation(orb_is_animated(mode))

    def set_level(self, level: float) -> None:
        self._level_target = clamp01(level)
        if not self.is_ticking:
            # Reduced motion: follow the level directly with static frames.
            self._level = self._level_target
            self.queue_draw()

    def _advance(self, dt: float) -> None:
        self._level = smooth_toward(self._level, self._level_target, dt)

    def _paint(self, cr: cairo.Context, width: float, height: float) -> None:
        size = min(width, height)
        cr.translate((width - size) / 2.0, (height - size) / 2.0)
        draw_orb(cr, size, self._mode, self._clock, self._level, self._colors)


class VoiceWaveWidget(_AnimatedArea):
    """Full-width aurora ribbons that breathe at silence and swell with the voice."""

    def __init__(self, height: int = 36, palette: Optional[ThemePalette] = None) -> None:
        super().__init__(0, height, palette)
        self.set_hexpand(True)
        self._level = 0.0
        self._level_target = 0.0
        self._speaking = False
        self.add_css_class("vm-voice-wave")

    def set_active(self, active: bool) -> None:
        if not active:
            self._level = 0.0
            self._level_target = 0.0
            self._speaking = False
        if bool(active) != self._wants_animation:
            self._set_wants_animation(bool(active))

    def set_level(self, level: float, speaking: bool = False) -> None:
        self._level_target = clamp01(level)
        self._speaking = bool(speaking)
        if not self.is_ticking:
            self._level = self._level_target
            self.queue_draw()

    def _advance(self, dt: float) -> None:
        self._level = smooth_toward(self._level, self._level_target, dt)

    def _paint(self, cr: cairo.Context, width: float, height: float) -> None:
        draw_voice_wave(cr, width, height, self._clock, self._level, self._speaking, self._colors)


class ShimmerRailWidget(_AnimatedArea):
    """A 3px hairline whose gradient comet sweeps while a stage is running."""

    def __init__(self, height: int = 3, palette: Optional[ThemePalette] = None) -> None:
        super().__init__(0, height, palette)
        self.set_hexpand(True)
        self.add_css_class("vm-shimmer-rail")

    def set_active(self, active: bool) -> None:
        if bool(active) != self._wants_animation:
            self._set_wants_animation(bool(active))

    def _paint(self, cr: cairo.Context, width: float, height: float) -> None:
        draw_shimmer_rail(
            cr,
            width,
            height,
            self._clock,
            self._colors,
            active=self._wants_animation and motion_enabled(),
        )


class CountdownBarWidget(_AnimatedArea):
    """Confirmation countdown bar. Redraws only when its fraction changes."""

    def __init__(self, height: int = 4, palette: Optional[ThemePalette] = None) -> None:
        super().__init__(0, height, palette)
        self.set_hexpand(True)
        self._fraction = 1.0
        self._paused = False
        self.add_css_class("vm-countdown-bar")

    @property
    def fraction(self) -> float:
        return self._fraction

    @property
    def paused(self) -> bool:
        return self._paused

    def set_fraction(self, fraction: float) -> None:
        fraction = clamp01(fraction)
        if fraction != self._fraction:
            self._fraction = fraction
            self.queue_draw()

    def set_paused(self, paused: bool) -> None:
        if bool(paused) != self._paused:
            self._paused = bool(paused)
            self.queue_draw()

    def _paint(self, cr: cairo.Context, width: float, height: float) -> None:
        draw_countdown_bar(cr, width, height, self._fraction, self._paused, self._colors)


class IconWidget(_AnimatedArea):
    """A vector glyph that takes its colour from the CSS `color` of its context."""

    def __init__(self, name: str, size: int = 16) -> None:
        super().__init__(size, size, None)
        self._name = name
        self._level = 0.0
        self.set_valign(Gtk.Align.CENTER)
        self.set_halign(Gtk.Align.CENTER)
        self.add_css_class("vm-icon")

    @property
    def icon_name(self) -> str:
        return self._name

    def set_icon(self, name: str, *, animated: bool = False) -> None:
        changed = name != self._name
        self._name = name
        if bool(animated) != self._wants_animation:
            self._set_wants_animation(bool(animated))
        elif changed:
            self.queue_draw()

    def set_level(self, level: float) -> None:
        self._level = clamp01(level)
        if not self.is_ticking:
            self.queue_draw()

    def _resolve_color(self) -> RGBA:
        try:
            rgba = self.get_color()
        except AttributeError:  # GTK < 4.10
            rgba = self.get_style_context().get_color()
        return (rgba.red, rgba.green, rgba.blue, rgba.alpha)

    def _paint(self, cr: cairo.Context, width: float, height: float) -> None:
        size = min(width, height)
        cr.translate((width - size) / 2.0, (height - size) / 2.0)
        draw_icon(cr, self._name, size, self._resolve_color(), t=self._clock, level=self._level)
