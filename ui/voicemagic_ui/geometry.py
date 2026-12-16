"""Pure coordinate conversion and Opensky-style annotation label placement geometry."""

from __future__ import annotations

from dataclasses import dataclass

NORMALIZED_MAX: float = 1000.0
DEFAULT_EDGE_MARGIN: float = 8.0
DEFAULT_POINTER_GAP: float = 12.0
TOP_FLIP_PADDING: float = 40.0


def clamp(value: float, low: float, high: float) -> float:
    if high < low:
        return low
    if value < low:
        return low
    if value > high:
        return high
    return value


def norm_to_px(
    nx: float,
    ny: float,
    screen_w: float,
    screen_h: float,
) -> tuple[float, float]:
    """Convert normalized [0..1000] coordinates into pixel coordinates."""
    w = max(0.0, float(screen_w))
    h = max(0.0, float(screen_h))
    cx = clamp(float(nx), 0.0, NORMALIZED_MAX) / NORMALIZED_MAX * w
    cy = clamp(float(ny), 0.0, NORMALIZED_MAX) / NORMALIZED_MAX * h
    return (cx, cy)


def norm_rect_to_px(
    nx: float,
    ny: float,
    nw: float,
    nh: float,
    screen_w: float,
    screen_h: float,
) -> tuple[float, float, float, float]:
    """Convert a normalized [0..1000] rectangle (x, y, w, h) into pixel coordinates."""
    w = max(0.0, float(screen_w))
    h = max(0.0, float(screen_h))
    x0 = clamp(float(nx), 0.0, NORMALIZED_MAX)
    y0 = clamp(float(ny), 0.0, NORMALIZED_MAX)
    x1 = clamp(x0 + max(0.0, float(nw)), 0.0, NORMALIZED_MAX)
    y1 = clamp(y0 + max(0.0, float(nh)), 0.0, NORMALIZED_MAX)
    px = x0 / NORMALIZED_MAX * w
    py = y0 / NORMALIZED_MAX * h
    pw = (x1 - x0) / NORMALIZED_MAX * w
    ph = (y1 - y0) / NORMALIZED_MAX * h
    return (px, py, pw, ph)


@dataclass(frozen=True)
class LabelPlacement:
    """Computed pill box geometry + arrow-tip geometry for an annotation label."""

    box_x: float
    box_y: float
    box_w: float
    box_h: float
    tip_x: float
    tip_y: float
    placed_below: bool
    stem_base_x: float
    stem_base_y: float
    arrow_left_x: float
    arrow_right_x: float


def place_label(
    x: float,
    y: float,
    label_w: float,
    label_h: float,
    screen_w: float,
    screen_h: float,
    margin: float = DEFAULT_EDGE_MARGIN,
    gap: float = DEFAULT_POINTER_GAP,
) -> LabelPlacement:
    """Compute Opensky-style arrow-tip label placement within screen bounds.

    Rules:
    - Renders above the target point `(x, y)` by default.
    - Flips below the target when near the top edge:
      `y < label_h + 40 and y < screen_h / 2`.
    - Clamps the pill horizontally and vertically inside `margin` (default 8 px)
      from all screen edges.
    - Preserves the arrow pointer tip at `(x, y)` (clamped inside the screen)
      and clamps the arrow stem attachment inside the pill's horizontal flat span.
    """
    sw = max(1.0, float(screen_w))
    sh = max(1.0, float(screen_h))
    lw = max(1.0, float(label_w))
    lh = max(1.0, float(label_h))
    m = max(0.0, float(margin))
    g = max(0.0, float(gap))

    tip_x = clamp(float(x), 0.0, sw)
    tip_y = clamp(float(y), 0.0, sh)

    placed_below = (tip_y < lh + TOP_FLIP_PADDING) and (tip_y < sh / 2.0)

    raw_x = tip_x - lw / 2.0
    max_x = max(m, sw - m - lw)
    box_x = clamp(raw_x, m, max_x)

    if placed_below:
        raw_y = tip_y + g
    else:
        raw_y = tip_y - g - lh

    max_y = max(m, sh - m - lh)
    box_y = clamp(raw_y, m, max_y)

    # Keep the arrow base cleanly tucked inside the pill corners.
    arrow_half = min(8.0, lw * 0.18)
    corner_inset = min(14.0, lw * 0.25)
    stem_min_x = box_x + corner_inset
    stem_max_x = box_x + lw - corner_inset
    if stem_max_x < stem_min_x:
        stem_base_x = box_x + lw / 2.0
    else:
        stem_base_x = clamp(tip_x, stem_min_x, stem_max_x)

    stem_base_y = box_y if placed_below else (box_y + lh)
    arrow_left_x = max(box_x + 4.0, stem_base_x - arrow_half)
    arrow_right_x = min(box_x + lw - 4.0, stem_base_x + arrow_half)

    return LabelPlacement(
        box_x=box_x,
        box_y=box_y,
        box_w=lw,
        box_h=lh,
        tip_x=tip_x,
        tip_y=tip_y,
        placed_below=placed_below,
        stem_base_x=stem_base_x,
        stem_base_y=stem_base_y,
        arrow_left_x=arrow_left_x,
        arrow_right_x=arrow_right_x,
    )


def default_bar_position(
    bar_w: float,
    screen_w: float,
    top_margin: float = 20.0,
    edge_margin: float = DEFAULT_EDGE_MARGIN,
) -> tuple[int, int]:
    """Return top-centered `(x, y)` coordinates for the floating command bar."""
    sw = max(1.0, float(screen_w))
    bw = max(1.0, float(bar_w))
    m = max(0.0, float(edge_margin))
    centered_x = (sw - bw) / 2.0
    max_x = max(m, sw - bw - m)
    return (int(round(clamp(centered_x, m, max_x))), int(round(max(m, top_margin))))


def clamp_bar_position(
    x: float,
    y: float,
    bar_w: float,
    bar_h: float,
    screen_w: float,
    screen_h: float,
    edge_margin: float = DEFAULT_EDGE_MARGIN,
) -> tuple[int, int]:
    """Clamp floating command bar `(x, y)` strictly inside monitor bounds."""
    sw = max(1.0, float(screen_w))
    sh = max(1.0, float(screen_h))
    bw = max(1.0, float(bar_w))
    bh = max(1.0, float(bar_h))
    m = max(0.0, float(edge_margin))
    max_x = max(m, sw - bw - m)
    max_y = max(m, sh - bh - m)
    return (int(round(clamp(float(x), m, max_x))), int(round(clamp(float(y), m, max_y))))


# ---------------------------------------------------------------------------
# Overlay mark animation timeline & reticle geometry
# ---------------------------------------------------------------------------

MARK_ARRIVAL_MS = 650.0
MARK_FADE_MS = 350.0

Point = tuple[float, float]


def mark_arrival_progress(age_ms: float, arrival_ms: float = MARK_ARRIVAL_MS) -> float:
    """Linear 0..1 progress of a mark's arrival animation (`1.0` once settled)."""
    if arrival_ms <= 0.0:
        return 1.0
    return clamp(float(age_ms) / arrival_ms, 0.0, 1.0)


def mark_fade_alpha(remaining_ms: float, fade_ms: float = MARK_FADE_MS) -> float:
    """Opacity of a mark given the time left before its TTL expires.

    Fully opaque until the final `fade_ms`, then a smoothstep ramp down to 0.
    """
    remaining = float(remaining_ms)
    if remaining <= 0.0:
        return 0.0
    if fade_ms <= 0.0 or remaining >= fade_ms:
        return 1.0
    t = remaining / fade_ms
    return t * t * (3.0 - 2.0 * t)


def mark_is_animating(
    age_ms: float,
    remaining_ms: float,
    arrival_ms: float = MARK_ARRIVAL_MS,
    fade_ms: float = MARK_FADE_MS,
) -> bool:
    """True while a live mark is still arriving or already fading out."""
    if remaining_ms <= 0.0:
        return False
    return age_ms < arrival_ms or remaining_ms < fade_ms


def mark_next_wake_ms(
    age_ms: float,
    remaining_ms: float,
    arrival_ms: float = MARK_ARRIVAL_MS,
    fade_ms: float = MARK_FADE_MS,
) -> float:
    """Milliseconds until a mark next changes phase (settles, starts fading, expires)."""
    candidates = [float(remaining_ms)]
    if age_ms < arrival_ms:
        candidates.append(arrival_ms - float(age_ms))
    if remaining_ms > fade_ms:
        candidates.append(float(remaining_ms) - fade_ms)
    return max(0.0, min(candidates))


def corner_brackets(
    x: float,
    y: float,
    w: float,
    h: float,
    arm: float,
) -> tuple[tuple[Point, Point, Point], ...]:
    """Return the four L-shaped corner brackets of a reticle around a rectangle.

    Each bracket is `(end_a, corner, end_b)`; arms never exceed half a side, so
    opposite brackets cannot overlap on small targets.
    """
    w = max(0.0, float(w))
    h = max(0.0, float(h))
    a = clamp(float(arm), 0.0, min(w, h) / 2.0)
    x2 = x + w
    y2 = y + h
    return (
        ((x, y + a), (x, y), (x + a, y)),
        ((x2 - a, y), (x2, y), (x2, y + a)),
        ((x2, y2 - a), (x2, y2), (x2 - a, y2)),
        ((x + a, y2), (x, y2), (x, y2 - a)),
    )
