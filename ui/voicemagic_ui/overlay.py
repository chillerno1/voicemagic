"""Full-screen click-through GTK4 Layer-Shell annotation overlay for VoiceMagic.

Marks arrive with a short radar ping, hold, then fade out just before their TTL
expires. Each mark is recorded as its own small Cairo render node, so animating
one annotation never re-rasterises the whole (possibly ultrawide) screen, and
the frame-clock loop exists only while a mark is actually arriving or fading.
"""

from __future__ import annotations

import logging
import math
import time
from dataclasses import dataclass
from typing import Optional

from . import preload_layer_shell

preload_layer_shell()

import cairo  # noqa: E402
import gi  # noqa: E402

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("GLib", "2.0")
gi.require_version("Graphene", "1.0")
gi.require_version("Pango", "1.0")
gi.require_version("PangoCairo", "1.0")
gi.require_version("Gtk4LayerShell", "1.0")

from gi.repository import (  # noqa: E402
    Gdk,
    GLib,
    Graphene,
    Gtk,
    Gtk4LayerShell,
    Pango,
    PangoCairo,
)

from .geometry import (  # noqa: E402
    LabelPlacement,
    clamp,
    corner_brackets,
    mark_arrival_progress,
    mark_fade_alpha,
    mark_is_animating,
    mark_next_wake_ms,
    norm_rect_to_px,
    norm_to_px,
    place_label,
)
from .protocol import (  # noqa: E402
    OVERLAY_DEFAULT_TTL_MS,
    BoxMark,
    LabelMark,
    LineMark,
    OverlayMarkSpec,
)
from .theme import ThemePalette, default_palette, hex_to_rgb_floats  # noqa: E402
from .visuals import (  # noqa: E402
    TAU,
    WHITE,
    clamp01,
    ease_out_cubic,
    mix_rgb,
    motion_enabled,
    rounded_rect,
)

log = logging.getLogger(__name__)

OVERLAY_NAMESPACE = "voicemagic-overlay"
LABEL_MAX_WIDTH_PX = 360.0
LABEL_PAD_X = 10.0
LABEL_PAD_Y = 6.0
LABEL_RADIUS = 0.0
LABEL_POINTER_GAP = 16.0
LABEL_FONT = "JetBrainsMono Nerd Font, JetBrains Mono, Adwaita Mono, Monospace Bold 10"
TAG_FONT = "JetBrainsMono Nerd Font, JetBrains Mono, Adwaita Mono, Monospace Bold 9"

BULLSEYE_CLEARANCE = 8.0  # the stem stops short so the target dot stays visible
PING_RADIUS_PX = 46.0
MARK_BLEED_PX = 16.0  # room for glows and soft shadows around a mark's geometry

RGB = tuple[float, float, float]
Rect = tuple[float, float, float, float]


@dataclass
class _TimedMark:
    spec: OverlayMarkSpec
    expires_at: float
    born_at: float = 0.0


@dataclass(frozen=True)
class OverlayInk:
    """Palette resolved to Cairo-ready colours for annotation rendering."""

    accent: RGB
    accent_alt: RGB
    accent_cool: RGB
    surface: RGB
    deep: RGB
    background: RGB
    text: RGB
    is_light: bool

    @classmethod
    def from_palette(cls, palette: ThemePalette) -> "OverlayInk":
        return cls(
            accent=hex_to_rgb_floats(palette.accent),
            accent_alt=hex_to_rgb_floats(palette.accent_alt),
            accent_cool=hex_to_rgb_floats(palette.accent_cool),
            surface=hex_to_rgb_floats(palette.surface),
            deep=hex_to_rgb_floats(palette.background_deep),
            background=hex_to_rgb_floats(palette.background),
            text=hex_to_rgb_floats(palette.bright_foreground),
            is_light=palette.is_light,
        )


# ---------------------------------------------------------------------------
# Pure Cairo rendering (unit-testable on an ImageSurface)
# ---------------------------------------------------------------------------


def _rgba(cr: cairo.Context, color: RGB, alpha: float = 1.0) -> None:
    cr.set_source_rgba(color[0], color[1], color[2], clamp01(alpha))


def _linear(x0: float, y0: float, x1: float, y1: float, c0: RGB, c1: RGB, alpha: float) -> cairo.LinearGradient:
    grad = cairo.LinearGradient(x0, y0, x1, y1)
    grad.add_color_stop_rgba(0.0, c0[0], c0[1], c0[2], clamp01(alpha))
    grad.add_color_stop_rgba(1.0, c1[0], c1[1], c1[2], clamp01(alpha))
    return grad


def _appear(progress: float) -> float:
    """Eased 0..1 entrance factor covering the first third of the arrival."""
    return ease_out_cubic(clamp01(progress / 0.32))


def inflate_rect(rect: Rect, pad: float) -> Rect:
    x, y, w, h = rect
    return (x - pad, y - pad, w + pad * 2.0, h + pad * 2.0)


def union_rect(a: Rect, b: Rect) -> Rect:
    x0 = min(a[0], b[0])
    y0 = min(a[1], b[1])
    x1 = max(a[0] + a[2], b[0] + b[2])
    y1 = max(a[1] + a[3], b[1] + b[3])
    return (x0, y0, x1 - x0, y1 - y0)


def make_text_layout(
    layout: Pango.Layout,
    text: str,
    *,
    font_desc: str = LABEL_FONT,
    max_width_px: float = LABEL_MAX_WIDTH_PX,
) -> tuple[Pango.Layout, float, float]:
    """Configure `layout` for annotation text and return it with its pixel size."""
    layout.set_font_description(Pango.FontDescription.from_string(font_desc))
    layout.set_wrap(Pango.WrapMode.WORD_CHAR)
    layout.set_width(int(max_width_px * Pango.SCALE))
    layout.set_text(text, -1)
    ink_w, ink_h = layout.get_pixel_size()
    return layout, float(max(1, ink_w)), float(max(1, ink_h))


def draw_ping(
    cr: cairo.Context,
    x: float,
    y: float,
    progress: float,
    color: RGB,
    *,
    start_radius: float = 7.0,
    end_radius: float = PING_RADIUS_PX,
) -> None:
    """Two staggered radar rings expanding from `(x, y)` during a mark's arrival."""
    if progress >= 1.0:
        return
    cr.save()
    for delay in (0.0, 0.24):
        local = (progress - delay) / (1.0 - delay)
        if local <= 0.0 or local >= 1.0:
            continue
        eased = ease_out_cubic(local)
        cr.set_line_width(0.6 + 2.0 * (1.0 - eased))
        _rgba(cr, color, 0.78 * (1.0 - local) ** 1.6)
        cr.arc(x, y, start_radius + (end_radius - start_radius) * eased, 0.0, TAU)
        cr.stroke()
    cr.restore()


def draw_bullseye(cr: cairo.Context, x: float, y: float, ink: OverlayInk) -> None:
    """Luminous target dot: soft halo, dark separation disc, ring, bright core."""
    cr.save()
    halo = cairo.RadialGradient(x, y, 2.0, x, y, 15.0)
    halo.add_color_stop_rgba(0.0, *ink.accent, 0.42)
    halo.add_color_stop_rgba(1.0, *ink.accent, 0.0)
    cr.set_source(halo)
    cr.arc(x, y, 15.0, 0.0, TAU)
    cr.fill()

    _rgba(cr, ink.deep, 0.62)
    cr.arc(x, y, 6.6, 0.0, TAU)
    cr.fill()

    cr.set_line_width(1.6)
    cr.set_source(_linear(x - 6.0, y - 6.0, x + 6.0, y + 6.0, ink.accent, ink.accent_alt, 0.98))
    cr.arc(x, y, 5.8, 0.0, TAU)
    cr.stroke()

    _rgba(cr, mix_rgb(ink.accent, WHITE, 0.72), 1.0)
    cr.arc(x, y, 2.4, 0.0, TAU)
    cr.fill()
    cr.restore()


def _pill_with_stem_path(cr: cairo.Context, pl: LabelPlacement, radius: float) -> None:
    """One continuous outline for the label pill and its pointer stem (no seam)."""
    x, y, w, h = pl.box_x, pl.box_y, pl.box_w, pl.box_h
    r = max(0.0, min(radius, w / 2.0, h / 2.0))
    left = max(x + r, pl.arrow_left_x)
    right = min(x + w - r, pl.arrow_right_x)
    has_stem = right - left >= 2.0

    # Stop short of the target so the bullseye remains fully visible.
    base_y = pl.stem_base_y
    direction = -1.0 if pl.placed_below else 1.0  # from the pill edge toward the target
    reach = abs(pl.tip_y - base_y) - BULLSEYE_CLEARANCE
    has_stem = has_stem and reach >= 3.0
    tip_y = base_y + direction * max(0.0, reach)
    tip_x = clamp(pl.tip_x, left - 10.0, right + 10.0) if has_stem else pl.stem_base_x

    cr.new_sub_path()
    cr.move_to(x + r, y)
    if has_stem and pl.placed_below:
        cr.line_to(left, y)
        cr.line_to(tip_x, tip_y)
        cr.line_to(right, y)
    cr.line_to(x + w - r, y)
    cr.arc(x + w - r, y + r, r, -math.pi / 2.0, 0.0)
    cr.arc(x + w - r, y + h - r, r, 0.0, math.pi / 2.0)
    if has_stem and not pl.placed_below:
        cr.line_to(right, y + h)
        cr.line_to(tip_x, tip_y)
        cr.line_to(left, y + h)
    cr.arc(x + r, y + h - r, r, math.pi / 2.0, math.pi)
    cr.arc(x + r, y + r, r, math.pi, 1.5 * math.pi)
    cr.close_path()


def _glass_panel(
    cr: cairo.Context,
    rect: Rect,
    radius: float,
    ink: OverlayInk,
    path_func,
    *,
    border_alpha: float = 0.96,
) -> None:
    """Fill + finish a crisp Omarchy-styled architectural panel."""
    x, y, w, h = rect
    sharp = radius <= 0.5
    join = cairo.LINE_JOIN_MITER if sharp else cairo.LINE_JOIN_ROUND

    # Subtle layered shadow (kept razor-sharp when radius is 0).
    for offset, grow, alpha in ((2.0, 0.0, 0.26), (4.0, 1.0, 0.14)):
        cr.save()
        cr.translate(0.0, offset)
        _rgba(cr, (0.0, 0.0, 0.0), alpha if not ink.is_light else alpha * 0.55)
        r_shadow = 0.0 if sharp else radius + grow
        rounded_rect(cr, x - grow, y - grow, w + grow * 2.0, h + grow * 2.0, r_shadow)
        cr.fill()
        cr.restore()

    # Subtle outer accent halo.
    path_func()
    cr.set_line_width(3.5 if sharp else 5.5)
    _rgba(cr, ink.accent, 0.14)
    cr.set_line_join(join)
    cr.stroke()

    # Flat Tokyo Night slab surface.
    top = mix_rgb(ink.surface, WHITE, 0.04 if not ink.is_light else 0.45)
    bottom = mix_rgb(ink.surface, ink.deep, 0.30)
    body = cairo.LinearGradient(0.0, y, 0.0, y + h)
    body.add_color_stop_rgba(0.0, *top, 0.97)
    body.add_color_stop_rgba(1.0, *bottom, 0.97)
    path_func()
    cr.set_source(body)
    cr.fill()

    # Crisp 1px architectural border.
    path_func()
    cr.set_line_width(1.2 if sharp else 1.4)
    cr.set_line_join(join)
    cr.set_source(_linear(x, y, x + w, y + h, ink.accent, ink.accent_alt, border_alpha))
    cr.stroke()


def label_mark_bounds(pl: LabelPlacement) -> Rect:
    pill = (pl.box_x, pl.box_y, pl.box_w, pl.box_h + 10.0)
    target = (pl.tip_x - PING_RADIUS_PX, pl.tip_y - PING_RADIUS_PX, PING_RADIUS_PX * 2.0, PING_RADIUS_PX * 2.0)
    return inflate_rect(union_rect(pill, target), MARK_BLEED_PX)


def draw_label_mark(
    cr: cairo.Context,
    layout: Pango.Layout,
    pl: LabelPlacement,
    ink: OverlayInk,
    progress: float = 1.0,
) -> None:
    """Specular glass label pill with a crisp stem and a luminous bullseye."""
    draw_ping(cr, pl.tip_x, pl.tip_y, progress, ink.accent)

    appear = _appear(progress)
    cr.save()
    if appear < 1.0:
        cr.push_group()
        # The pill glides the last few pixels into place from the target side.
        slide = (1.0 - appear) * 7.0
        cr.translate(0.0, -slide if pl.placed_below else slide)

    rect = (pl.box_x, pl.box_y, pl.box_w, pl.box_h)
    _glass_panel(cr, rect, LABEL_RADIUS, ink, lambda: _pill_with_stem_path(cr, pl, LABEL_RADIUS))

    _rgba(cr, ink.text, 0.99)
    cr.move_to(pl.box_x + LABEL_PAD_X, pl.box_y + LABEL_PAD_Y)
    PangoCairo.update_layout(cr, layout)
    PangoCairo.show_layout(cr, layout)

    if appear < 1.0:
        cr.pop_group_to_source()
        cr.paint_with_alpha(appear)
    cr.restore()

    draw_bullseye(cr, pl.tip_x, pl.tip_y, ink)


def box_tag_rect(box: Rect, tag_w: float, tag_h: float, screen_w: float, screen_h: float) -> Rect:
    """Place a box's tag above its top-left corner, or inside when hugging the top edge."""
    px, py, _pw, _ph = box
    tag_x = clamp(px, 8.0, max(8.0, screen_w - 8.0 - tag_w))
    if py - tag_h - 7.0 >= 8.0:
        tag_y = py - tag_h - 7.0
    else:
        tag_y = clamp(py + 7.0, 8.0, max(8.0, screen_h - 8.0 - tag_h))
    return (tag_x, tag_y, tag_w, tag_h)


def box_mark_bounds(box: Rect, tag: Optional[Rect]) -> Rect:
    bounds = inflate_rect(box, 28.0)
    if tag is not None:
        bounds = union_rect(bounds, inflate_rect(tag, 14.0))
    return inflate_rect(bounds, MARK_BLEED_PX)


def draw_box_mark(
    cr: cairo.Context,
    box: Rect,
    ink: OverlayInk,
    progress: float = 1.0,
    tag_layout: Optional[Pango.Layout] = None,
    tag: Optional[Rect] = None,
) -> None:
    """Corner-bracket reticle that locks onto a region, with a frosted tag pill."""
    px, py, pw, ph = box
    if pw <= 1.0 or ph <= 1.0:
        return
    appear = _appear(progress)
    settle = ease_out_cubic(progress)
    # Crisp Omarchy 0px architectural HUD brackets + sharp tag box.
    radius = 0.0

    cr.save()
    cr.set_line_cap(cairo.LINE_CAP_SQUARE)
    cr.set_line_join(cairo.LINE_JOIN_MITER)

    # Lock-on ping: sharp expanding rectangular outline that dissolves.
    if progress < 1.0:
        grow = 22.0 * settle
        cr.set_line_width(0.8 + 1.4 * (1.0 - settle))
        _rgba(cr, ink.accent, 0.72 * (1.0 - progress) ** 1.6)
        cr.rectangle(px - grow, py - grow, pw + grow * 2.0, ph + grow * 2.0)
        cr.stroke()

    # Subtle flat inner tint and 1px hairline border.
    cr.rectangle(px, py, pw, ph)
    _rgba(cr, ink.accent, 0.08 * appear)
    cr.fill_preserve()
    cr.set_line_width(1.0)
    _rgba(cr, ink.accent, 0.40 * appear)
    cr.stroke()

    # Sharp 90-degree L corner brackets.
    spread = (1.0 - settle) * 14.0
    arm = clamp(min(pw, ph) * 0.24, 7.0, 22.0)
    brackets = corner_brackets(px - spread, py - spread, pw + spread * 2.0, ph + spread * 2.0, arm)
    for width, alpha in ((5.0, 0.18), (2.2, 0.98)):
        cr.set_line_width(width)
        _rgba(cr, ink.accent, alpha * appear)
        for end_a, corner, end_b in brackets:
            cr.move_to(*end_a)
            cr.line_to(*corner)
            cr.line_to(*end_b)
        cr.stroke()
    cr.restore()

    if tag_layout is not None and tag is not None:
        tx, ty, tw, th = tag
        cr.save()
        if appear < 1.0:
            cr.push_group()
        _glass_panel(cr, tag, 0.0, ink, lambda: cr.rectangle(tx, ty, tw, th), border_alpha=0.92)
        # Leading square status pip.
        _rgba(cr, ink.accent, 1.0)
        cr.rectangle(tx + 7.0, ty + th / 2.0 - 2.5, 5.0, 5.0)
        cr.fill()
        _rgba(cr, ink.text, 0.99)
        cr.move_to(tx + 17.0, ty + 4.0)
        PangoCairo.update_layout(cr, tag_layout)
        PangoCairo.show_layout(cr, tag_layout)
        if appear < 1.0:
            cr.pop_group_to_source()
            cr.paint_with_alpha(appear)
        cr.restore()


def line_mark_bounds(x1: float, y1: float, x2: float, y2: float) -> Rect:
    rect = (min(x1, x2), min(y1, y2), abs(x2 - x1), abs(y2 - y1))
    return inflate_rect(rect, PING_RADIUS_PX + MARK_BLEED_PX)


def draw_line_mark(
    cr: cairo.Context,
    x1: float,
    y1: float,
    x2: float,
    y2: float,
    ink: OverlayInk,
    progress: float = 1.0,
) -> None:
    """Gradient vector that draws itself from origin to a luminous arrowhead."""
    length = math.hypot(x2 - x1, y2 - y1)
    appear = _appear(progress)
    drawn = ease_out_cubic(clamp01(progress / 0.6))
    ex = x1 + (x2 - x1) * drawn
    ey = y1 + (y2 - y1) * drawn

    cr.save()
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    cr.set_line_join(cairo.LINE_JOIN_ROUND)

    if length > 0.5:
        cr.move_to(x1, y1)
        cr.line_to(ex, ey)
        cr.set_line_width(7.5)
        _rgba(cr, ink.accent, 0.22 * appear)
        cr.stroke_preserve()
        cr.set_line_width(2.6)
        cr.set_source(_linear(x1, y1, x2, y2, ink.accent, ink.accent_cool, 0.98 * appear))
        cr.stroke()

        # Arrowhead chevron at the travelling end.
        ux = (x2 - x1) / length
        uy = (y2 - y1) / length
        head = min(11.0, max(5.0, length * 0.25))
        for sign in (1.0, -1.0):
            ang = math.atan2(uy, ux) + sign * math.radians(152.0)
            cr.move_to(ex, ey)
            cr.line_to(ex + head * math.cos(ang), ey + head * math.sin(ang))
        cr.set_line_width(2.6)
        _rgba(cr, ink.accent_cool, 0.98 * appear)
        cr.stroke()

    # Origin ring.
    _rgba(cr, ink.deep, 0.70 * appear)
    cr.arc(x1, y1, 4.6, 0.0, TAU)
    cr.fill_preserve()
    cr.set_line_width(1.6)
    _rgba(cr, ink.accent, 0.98 * appear)
    cr.stroke()
    cr.restore()

    # Destination ping + luminous dot once the vector has landed.
    if progress > 0.35:
        draw_ping(cr, x2, y2, (progress - 0.35) / 0.65, ink.accent_cool, end_radius=PING_RADIUS_PX * 0.8)
    if drawn >= 0.98:
        cr.save()
        halo = cairo.RadialGradient(x2, y2, 1.5, x2, y2, 13.0)
        halo.add_color_stop_rgba(0.0, *ink.accent_cool, 0.45)
        halo.add_color_stop_rgba(1.0, *ink.accent_cool, 0.0)
        cr.set_source(halo)
        cr.arc(x2, y2, 13.0, 0.0, TAU)
        cr.fill()
        _rgba(cr, mix_rgb(ink.accent_cool, WHITE, 0.70), 1.0)
        cr.arc(x2, y2, 2.6, 0.0, TAU)
        cr.fill()
        cr.restore()


# ---------------------------------------------------------------------------
# Canvas + window
# ---------------------------------------------------------------------------


class _MarkCanvas(Gtk.Widget):
    """Leaf widget that records one small Cairo render node per live mark."""

    __gtype_name__ = "VoiceMagicMarkCanvas"

    def __init__(self, owner: "OverlayWindow") -> None:
        super().__init__()
        self._owner = owner
        self.set_hexpand(True)
        self.set_vexpand(True)
        self.set_focusable(False)
        self.set_can_target(False)

    def do_snapshot(self, snapshot: Gtk.Snapshot) -> None:
        self._owner._snapshot_marks(snapshot, self.get_width(), self.get_height())

    def do_size_allocate(self, _width: int, _height: int, _baseline: int) -> None:
        self._owner._apply_empty_input_region()


class OverlayWindow(Gtk.Window):
    """Full-screen Wayland OVERLAY layer-shell window that passes 100% of clicks through."""

    def __init__(
        self,
        application: Optional[Gtk.Application] = None,
        palette: Optional[ThemePalette] = None,
    ) -> None:
        super().__init__(application=application)
        self._palette: ThemePalette = palette or default_palette()
        self._ink = OverlayInk.from_palette(self._palette)
        self._marks: list[_TimedMark] = []
        self._expiry_source_id: Optional[int] = None
        self._anim_tick_id: Optional[int] = None
        self._bound_surface: Optional[Gdk.Surface] = None

        # CRITICAL: initialize gtk4-layer-shell BEFORE realizing or presenting.
        self._layer_shell_ready = False
        if Gdk.Display.get_default() is not None and Gtk4LayerShell.is_supported():
            Gtk4LayerShell.init_for_window(self)
            Gtk4LayerShell.set_layer(self, Gtk4LayerShell.Layer.OVERLAY)
            Gtk4LayerShell.set_namespace(self, OVERLAY_NAMESPACE)
            Gtk4LayerShell.set_keyboard_mode(self, Gtk4LayerShell.KeyboardMode.NONE)
            Gtk4LayerShell.set_exclusive_zone(self, -1)
            for edge in (
                Gtk4LayerShell.Edge.TOP,
                Gtk4LayerShell.Edge.BOTTOM,
                Gtk4LayerShell.Edge.LEFT,
                Gtk4LayerShell.Edge.RIGHT,
            ):
                Gtk4LayerShell.set_anchor(self, edge, True)
                Gtk4LayerShell.set_margin(self, edge, 0)
            self._layer_shell_ready = True
        else:
            log.warning("Gtk4LayerShell reports unsupported; overlay running in fallback window mode")

        self.set_decorated(False)
        # A non-resizable GtkWindow ignores the size the compositor configures and
        # collapses to its natural size, so a four-edge-anchored layer surface must
        # stay resizable to actually cover the output.
        self.set_resizable(self._layer_shell_ready)
        self.set_focusable(False)
        self.set_can_target(False)
        self.add_css_class("voicemagic-overlay-window")

        self._drawing_area = _MarkCanvas(self)
        self.set_child(self._drawing_area)

        self.connect("realize", self._on_realize)
        self.connect("map", self._on_map)

    @property
    def layer_shell_ready(self) -> bool:
        return self._layer_shell_ready

    @property
    def active_mark_count(self) -> int:
        return len(self._marks)

    @property
    def is_animating(self) -> bool:
        """True while the frame-clock loop is installed (arrival ping or fade-out)."""
        return self._anim_tick_id is not None

    def apply_theme(self, palette: ThemePalette) -> None:
        self._palette = palette
        self._ink = OverlayInk.from_palette(palette)
        self._drawing_area.queue_draw()

    def add_mark(self, mark: OverlayMarkSpec, ttl_ms: int = OVERLAY_DEFAULT_TTL_MS) -> None:
        effective_ttl = ttl_ms if ttl_ms > 0 else OVERLAY_DEFAULT_TTL_MS
        now = time.monotonic()
        expires_at = now + (effective_ttl / 1000.0)
        self._prune_expired_locked()
        self._marks.append(_TimedMark(spec=mark, expires_at=expires_at, born_at=now))
        if not self.get_visible():
            self.set_visible(True)
        self._apply_empty_input_region()
        self._schedule_expiry_timer()
        self._sync_animation_tick()
        self._drawing_area.queue_draw()

    def clear_marks(self) -> None:
        self._marks.clear()
        self._cancel_expiry_timer()
        self._stop_animation_tick()
        self._drawing_area.queue_draw()
        if self.get_visible():
            self.set_visible(False)

    # ------------------------------------------------------------------
    # Click-through empty input region enforcement
    # ------------------------------------------------------------------

    def _on_realize(self, _widget: Gtk.Widget) -> None:
        self._attach_surface_hooks()
        self._apply_empty_input_region()

    def _on_map(self, _widget: Gtk.Widget) -> None:
        self._attach_surface_hooks()
        self._apply_empty_input_region()
        self._sync_animation_tick()

    def _attach_surface_hooks(self) -> None:
        surface = self.get_surface()
        if surface is None or surface is self._bound_surface:
            return
        self._bound_surface = surface
        for sig in ("notify::width", "notify::height", "layout"):
            try:
                surface.connect(sig, lambda *_args: self._apply_empty_input_region())
            except TypeError:
                pass

    def _apply_empty_input_region(self) -> None:
        surface = self.get_surface()
        if surface is not None and hasattr(surface, "set_input_region"):
            try:
                surface.set_input_region(cairo.Region())
            except Exception as exc:
                log.debug("Failed setting empty input region on overlay surface: %s", exc)

    # ------------------------------------------------------------------
    # TTL expiration + animation scheduling
    # ------------------------------------------------------------------

    def _timeline(self, item: _TimedMark, now: float) -> tuple[float, float]:
        """Return `(age_ms, remaining_ms)` for a mark."""
        return ((now - item.born_at) * 1000.0, (item.expires_at - now) * 1000.0)

    def _any_animating(self, now: float) -> bool:
        if not motion_enabled():
            return False
        return any(mark_is_animating(*self._timeline(item, now)) for item in self._marks)

    def _prune_expired_locked(self) -> bool:
        now = time.monotonic()
        before = len(self._marks)
        self._marks = [item for item in self._marks if item.expires_at > now]
        return len(self._marks) != before

    def _cancel_expiry_timer(self) -> None:
        if self._expiry_source_id is not None:
            GLib.source_remove(self._expiry_source_id)
            self._expiry_source_id = None

    def _schedule_expiry_timer(self) -> None:
        """Arm one timer for the next phase change of any mark.

        The timer is authoritative for expiry, so marks are still removed on
        time even if the frame clock is not running (hidden or unmapped surface).
        """
        self._cancel_expiry_timer()
        if not self._marks:
            return
        now = time.monotonic()
        if motion_enabled():
            wake_ms = min(mark_next_wake_ms(*self._timeline(item, now)) for item in self._marks)
        else:
            wake_ms = min((item.expires_at - now) * 1000.0 for item in self._marks)
        delay_ms = max(15, int(math.ceil(wake_ms)) + 8)
        self._expiry_source_id = GLib.timeout_add(delay_ms, self._on_expiry_tick)

    def _on_expiry_tick(self) -> bool:
        self._expiry_source_id = None
        self._prune_expired_locked()
        self._drawing_area.queue_draw()
        if self._marks:
            self._schedule_expiry_timer()
            self._sync_animation_tick()
        else:
            self._stop_animation_tick()
            if self.get_visible():
                self.set_visible(False)
        return False

    def _stop_animation_tick(self) -> None:
        if self._anim_tick_id is not None:
            self._drawing_area.remove_tick_callback(self._anim_tick_id)
            self._anim_tick_id = None

    def _sync_animation_tick(self) -> None:
        """Run the frame-clock loop only while a mark is arriving or fading."""
        wanted = bool(self._marks) and self._any_animating(time.monotonic())
        if wanted and self._anim_tick_id is None:
            self._anim_tick_id = self._drawing_area.add_tick_callback(self._on_animation_tick)
        elif not wanted:
            self._stop_animation_tick()

    def _on_animation_tick(self, _widget: Gtk.Widget, _frame_clock: Gdk.FrameClock) -> bool:
        self._drawing_area.queue_draw()
        if self._marks and self._any_animating(time.monotonic()):
            return True
        self._anim_tick_id = None
        return False

    # ------------------------------------------------------------------
    # Rendering
    # ------------------------------------------------------------------

    def _snapshot_marks(self, snapshot: Gtk.Snapshot, width: int, height: int) -> None:
        if width <= 0 or height <= 0 or not self._marks:
            return
        now = time.monotonic()
        animate = motion_enabled()
        for item in self._marks:
            age_ms, remaining_ms = self._timeline(item, now)
            if remaining_ms <= 0.0:
                continue
            progress = mark_arrival_progress(age_ms) if animate else 1.0
            alpha = mark_fade_alpha(remaining_ms) if animate else 1.0
            if alpha <= 0.003:
                continue
            try:
                self._snapshot_mark(snapshot, item.spec, width, height, progress, alpha)
            except Exception:  # never let one bad mark take down the overlay
                log.exception("Failed rendering overlay mark %r", item.spec)

    def _snapshot_mark(
        self,
        snapshot: Gtk.Snapshot,
        spec: OverlayMarkSpec,
        width: int,
        height: int,
        progress: float,
        alpha: float,
    ) -> None:
        ink = self._ink
        canvas = self._drawing_area

        if isinstance(spec, LabelMark):
            px, py = norm_to_px(spec.x, spec.y, width, height)
            layout, text_w, text_h = make_text_layout(canvas.create_pango_layout(None), spec.text)
            placement = place_label(
                px,
                py,
                text_w + LABEL_PAD_X * 2.0,
                text_h + LABEL_PAD_Y * 2.0,
                width,
                height,
                margin=8.0,
                gap=LABEL_POINTER_GAP,
            )
            bounds = label_mark_bounds(placement)
            painter = lambda cr: draw_label_mark(cr, layout, placement, ink, progress)  # noqa: E731
        elif isinstance(spec, BoxMark):
            box = norm_rect_to_px(spec.x, spec.y, spec.w, spec.h, width, height)
            if box[2] <= 1.0 or box[3] <= 1.0:
                return
            tag_layout: Optional[Pango.Layout] = None
            tag: Optional[Rect] = None
            if spec.label and spec.label.strip():
                tag_layout, tw, th = make_text_layout(
                    canvas.create_pango_layout(None),
                    spec.label.strip(),
                    font_desc=TAG_FONT,
                    max_width_px=max(140.0, min(LABEL_MAX_WIDTH_PX, box[2])),
                )
                tag = box_tag_rect(box, tw + 28.0, th + 8.0, width, height)
            bounds = box_mark_bounds(box, tag)
            painter = lambda cr: draw_box_mark(cr, box, ink, progress, tag_layout, tag)  # noqa: E731
        elif isinstance(spec, LineMark):
            x1, y1 = norm_to_px(spec.x1, spec.y1, width, height)
            x2, y2 = norm_to_px(spec.x2, spec.y2, width, height)
            bounds = line_mark_bounds(x1, y1, x2, y2)
            painter = lambda cr: draw_line_mark(cr, x1, y1, x2, y2, ink, progress)  # noqa: E731
        else:
            return

        # Clip the node to the screen so off-screen bleed never allocates texture.
        bx = max(0.0, math.floor(bounds[0]))
        by = max(0.0, math.floor(bounds[1]))
        bw = min(float(width), math.ceil(bounds[0] + bounds[2])) - bx
        bh = min(float(height), math.ceil(bounds[1] + bounds[3])) - by
        if bw <= 0.0 or bh <= 0.0:
            return
        node_rect = Graphene.Rect().init(bx, by, bw, bh)

        fading = alpha < 0.999
        if fading:
            snapshot.push_opacity(alpha)
        cr = snapshot.append_cairo(node_rect)
        painter(cr)
        if fading:
            snapshot.pop()
