"""Omarchy theme loader, GTK4 CSS generator, and live theme-change detector.

Reads `~/.config/omarchy/current/theme/colors.toml` (and falls back to
`~/.local/state/omarchy/current/theme/colors.toml` used by newer Omarchy
releases) via Python 3.11+ stdlib `tomllib`, supporting both classic
(`color1..color4`) and semantic (`red/green/yellow/blue`) Omarchy schemas,
with graceful fallback to a refined dark glass palette.
"""

from __future__ import annotations

import os
import re
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Optional

_HEX_RE = re.compile(r"^#?([0-9a-fA-F]{3}|[0-9a-fA-F]{6})$")


@dataclass(frozen=True)
class ThemePalette:
    """Resolved design tokens for the bar, overlay, and Cairo visuals.

    The first twelve colour fields are the original contract. The depth and
    aurora tokens after `source_path` are optional: left empty they are derived
    from the core colours in `__post_init__`, so older call sites keep working.
    """

    mode: str
    background: str
    surface: str
    surface_alt: str
    border: str
    foreground: str
    muted: str
    accent: str
    danger: str
    ok: str
    warn: str
    info: str
    source_path: Optional[Path] = None
    background_deep: str = ""
    accent_alt: str = ""
    accent_cool: str = ""
    bright_foreground: str = ""
    subtle_border: str = ""
    keycap_bg: str = ""

    def __post_init__(self) -> None:
        derived = derive_depth_tokens(
            mode=self.mode,
            background=self.background,
            foreground=self.foreground,
            accent=self.accent,
            danger=self.danger,
            ok=self.ok,
            info=self.info,
        )
        for name, fallback in derived.items():
            current = normalize_hex(getattr(self, name))
            object.__setattr__(self, name, current or fallback)

    @property
    def is_light(self) -> bool:
        return self.mode.lower() == "light"


def normalize_hex(value: Any) -> Optional[str]:
    """Validate and normalize a CSS hex color string to '#rrggbb'."""
    if not isinstance(value, str):
        return None
    m = _HEX_RE.match(value.strip())
    if not m:
        return None
    digits = m.group(1)
    if len(digits) == 3:
        digits = "".join(ch * 2 for ch in digits)
    return f"#{digits.lower()}"


def hex_to_rgb_floats(hex_color: str) -> tuple[float, float, float]:
    norm = normalize_hex(hex_color) or "#14161f"
    r = int(norm[1:3], 16) / 255.0
    g = int(norm[3:5], 16) / 255.0
    b = int(norm[5:7], 16) / 255.0
    return (r, g, b)


def hex_to_cairo_rgba(hex_color: str, alpha: float = 1.0) -> tuple[float, float, float, float]:
    r, g, b = hex_to_rgb_floats(hex_color)
    a = max(0.0, min(1.0, float(alpha)))
    return (r, g, b, a)


def hex_to_rgba_css(hex_color: str, alpha: float) -> str:
    norm = normalize_hex(hex_color) or "#14161f"
    r = int(norm[1:3], 16)
    g = int(norm[3:5], 16)
    b = int(norm[5:7], 16)
    a = max(0.0, min(1.0, float(alpha)))
    return f"rgba({r}, {g}, {b}, {a:.3f})"


def blend_hex(c1: str, c2: str, ratio: float) -> str:
    """Linearly interpolate between c1 (ratio=0) and c2 (ratio=1)."""
    t = max(0.0, min(1.0, float(ratio)))
    r1, g1, b1 = hex_to_rgb_floats(c1)
    r2, g2, b2 = hex_to_rgb_floats(c2)
    r = round((r1 * (1.0 - t) + r2 * t) * 255)
    g = round((g1 * (1.0 - t) + g2 * t) * 255)
    b = round((b1 * (1.0 - t) + b2 * t) * 255)
    return f"#{r:02x}{g:02x}{b:02x}"


def relative_luminance(hex_color: str) -> float:
    def channel(c: float) -> float:
        return c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4

    r, g, b = hex_to_rgb_floats(hex_color)
    return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)


def contrasting_text(bg_hex: str) -> str:
    """Pick crisp dark or light foreground color for text over bg_hex."""
    return "#0f1117" if relative_luminance(bg_hex) > 0.42 else "#f5f7fc"


def contrast_ratio(c1: str, c2: str) -> float:
    """WCAG contrast ratio between two colours (1.0 .. 21.0)."""
    l1 = relative_luminance(c1)
    l2 = relative_luminance(c2)
    hi, lo = (l1, l2) if l1 >= l2 else (l2, l1)
    return (hi + 0.05) / (lo + 0.05)


def ensure_contrast(color: str, against: str, minimum: float, toward: str) -> str:
    """Nudge `color` toward `toward` until it reaches `minimum` contrast on `against`.

    Keeps tinted text (accent, amber, muted captions) legible on any theme,
    including light themes where a pastel accent would otherwise wash out.
    """
    base = normalize_hex(color) or color
    if contrast_ratio(base, against) >= minimum:
        return base
    best = base
    for step in range(1, 11):
        best = blend_hex(base, toward, step / 10.0)
        if contrast_ratio(best, against) >= minimum:
            break
    return best


def derive_depth_tokens(
    *,
    mode: str,
    background: str,
    foreground: str,
    accent: str,
    danger: str,
    ok: str,
    info: str,
) -> dict[str, str]:
    """Derive the optional depth and aurora tokens from the core colours.

    Used when a theme (classic `color0..color15` or a sparse custom file) does
    not name them, so every palette always carries a complete token set.
    """
    light = mode.lower() == "light"
    if light:
        deep = blend_hex(background, foreground, 0.06)
        bright = blend_hex(foreground, "#000000", 0.35)
    else:
        deep = blend_hex(background, "#000000", 0.42)
        bright = blend_hex(foreground, "#ffffff", 0.38)
    # A cool partner only helps when it is visibly distinct from the accent.
    cool = info if contrast_ratio(info, accent) > 1.12 else blend_hex(accent, ok, 0.45)
    return {
        "background_deep": deep,
        "accent_alt": blend_hex(accent, danger, 0.42),
        "accent_cool": cool,
        "bright_foreground": bright,
        "subtle_border": blend_hex(background, foreground, 0.14),
        "keycap_bg": blend_hex(background, foreground, 0.09),
    }


def default_palette() -> ThemePalette:
    """Refined dark glass fallback palette when Omarchy colors.toml is unavailable."""
    return ThemePalette(
        mode="dark",
        background="#14161f",
        surface="#1c2030",
        surface_alt="#262b40",
        border="#3b4261",
        foreground="#e5eaf7",
        muted="#8e98b8",
        accent="#7aa2f7",
        danger="#f7768e",
        ok="#9ece6a",
        warn="#e0af68",
        info="#7dcfff",
        source_path=None,
    )


def candidate_theme_paths(explicit: Optional[Path] = None) -> list[Path]:
    """Return ordered list of Omarchy colors.toml candidate paths to inspect."""
    paths: list[Path] = []
    if explicit is not None:
        paths.append(Path(explicit).expanduser())
        return paths

    env_override = os.environ.get("VOICEMAGIC_THEME_TOML", "").strip()
    if env_override:
        paths.append(Path(env_override).expanduser())

    home = Path.home()
    paths.append(home / ".config" / "omarchy" / "current" / "theme" / "colors.toml")
    paths.append(home / ".local" / "state" / "omarchy" / "current" / "theme" / "colors.toml")
    return paths


def resolve_omarchy_colors_path(explicit: Optional[Path] = None) -> Optional[Path]:
    """Locate the first existing Omarchy colors.toml file."""
    for candidate in candidate_theme_paths(explicit):
        if candidate.is_file():
            return candidate
    return None


def _pick_color(data: dict[str, Any], keys: tuple[str, ...], fallback: str) -> str:
    for key in keys:
        norm = normalize_hex(data.get(key))
        if norm is not None:
            return norm
    return fallback


def parse_colors_toml(text: str, source_path: Optional[Path] = None) -> ThemePalette:
    """Parse Omarchy colors.toml content into a ThemePalette.

    Supports both flat keys (`color1`, `red`, `accent`, ...) and nested `[colors]`
    tables. Any missing or invalid entries fall back gracefully to dark glass.
    """
    base = default_palette()
    raw = tomllib.loads(text)
    if not isinstance(raw, dict):
        return base

    # Merge top-level keys with optional [colors] table if present.
    merged: dict[str, Any] = dict(raw)
    nested = raw.get("colors")
    if isinstance(nested, dict):
        merged.update(nested)

    bg = _pick_color(merged, ("background", "dark_background", "color0"), base.background)
    fg = _pick_color(
        merged,
        ("foreground", "bright_foreground", "light_foreground", "color7", "color15"),
        base.foreground,
    )
    accent = _pick_color(merged, ("accent", "blue", "color4", "cyan", "color6"), base.accent)
    danger = _pick_color(merged, ("color1", "red", "bright_red", "color9"), base.danger)
    ok = _pick_color(merged, ("color2", "green", "bright_green", "color10"), base.ok)
    warn = _pick_color(merged, ("color3", "yellow", "orange", "bright_yellow", "color11"), base.warn)
    info = _pick_color(merged, ("color4", "blue", "cyan", "bright_blue", "color12"), base.info)

    raw_mode = merged.get("mode")
    if isinstance(raw_mode, str) and raw_mode.strip().lower() in ("dark", "light"):
        mode = raw_mode.strip().lower()
    else:
        mode = "light" if relative_luminance(bg) > 0.5 else "dark"

    surface_fallback = blend_hex(bg, fg, 0.08)
    surface = _pick_color(
        merged,
        ("lighter_background", "surface", "color0"),
        surface_fallback,
    )
    # If surface ended up identical to background, lift slightly for visual depth.
    if surface == bg:
        surface = surface_fallback

    surface_alt_fallback = blend_hex(bg, fg, 0.14)
    surface_alt = _pick_color(
        merged,
        ("selection", "selection_background", "surface_alt", "color8"),
        surface_alt_fallback,
    )
    if surface_alt == bg:
        surface_alt = surface_alt_fallback

    muted_fallback = blend_hex(fg, bg, 0.42)
    muted = _pick_color(
        merged,
        ("dark_foreground", "muted", "color8"),
        muted_fallback,
    )

    border_fallback = blend_hex(bg, fg, 0.22)
    border = _pick_color(
        merged,
        ("border", "muted", "selection", "color8"),
        border_fallback,
    )

    derived = derive_depth_tokens(
        mode=mode,
        background=bg,
        foreground=fg,
        accent=accent,
        danger=danger,
        ok=ok,
        info=info,
    )
    background_deep = _pick_color(
        merged,
        ("darker_background", "dark_background", "background_deep"),
        derived["background_deep"],
    )
    if background_deep == bg:
        background_deep = derived["background_deep"]
    accent_alt = _pick_color(
        merged,
        ("accent_alt", "magenta", "bright_magenta", "color5", "color13"),
        derived["accent_alt"],
    )
    accent_cool = _pick_color(
        merged,
        ("accent_cool", "bright_cyan", "cyan", "color14", "color6"),
        derived["accent_cool"],
    )
    bright_foreground = _pick_color(
        merged,
        ("bright_foreground", "light_foreground", "color15"),
        derived["bright_foreground"],
    )
    # Never let a "bright" token read worse than the body text on this background.
    if contrast_ratio(bright_foreground, bg) < contrast_ratio(fg, bg):
        bright_foreground = fg
    subtle_border = _pick_color(merged, ("subtle_border",), blend_hex(bg, fg, 0.14))
    keycap_bg = _pick_color(merged, ("keycap_bg",), blend_hex(bg, fg, 0.09))

    return ThemePalette(
        mode=mode,
        background=bg,
        surface=surface,
        surface_alt=surface_alt,
        border=border,
        foreground=fg,
        muted=muted,
        accent=accent,
        danger=danger,
        ok=ok,
        warn=warn,
        info=info,
        source_path=source_path,
        background_deep=background_deep,
        accent_alt=accent_alt,
        accent_cool=accent_cool,
        bright_foreground=bright_foreground,
        subtle_border=subtle_border,
        keycap_bg=keycap_bg,
    )


def load_omarchy_theme(path: Optional[Path] = None) -> ThemePalette:
    """Load the active Omarchy theme or gracefully fall back to the dark glass palette."""
    resolved = resolve_omarchy_colors_path(path)
    if resolved is None:
        return default_palette()
    try:
        content = resolved.read_text(encoding="utf-8")
        return parse_colors_toml(content, source_path=resolved)
    except (OSError, tomllib.TOMLDecodeError, ValueError):
        return default_palette()


# Compact transparent gutter around the sharp Omarchy slab (top, right, bottom, left).
BAR_SHADOW_MARGIN = (6, 8, 10, 8)

UI_FONT_STACK = '"Adwaita Sans", "Inter", "Cantarell", sans-serif'
MONO_FONT_STACK = '"JetBrainsMono Nerd Font", "JetBrains Mono", "Adwaita Mono", monospace'


def generate_gtk_css(palette: ThemePalette) -> str:
    """Generate strictly valid GTK4 CSS for the command island from a ThemePalette.

    Only properties GTK4 actually implements are emitted, so the provider loads
    with zero parse errors or warnings on both dark and light themes.
    """
    p = palette
    light = p.is_light
    rgba = hex_to_rgba_css
    bg = p.background
    fg = p.foreground

    # --- Text ramp -------------------------------------------------------
    text_primary = p.bright_foreground
    text_secondary = ensure_contrast(blend_hex(p.muted, fg, 0.50), bg, 4.5, fg)
    text_tertiary = ensure_contrast(blend_hex(p.muted, fg, 0.15), bg, 3.0, fg)

    # Tinted "ink" colours that stay readable on the shell in either mode.
    accent_ink = ensure_contrast(p.accent, bg, 4.0, fg)
    cool_ink = ensure_contrast(p.accent_cool, bg, 4.0, fg)
    alt_ink = ensure_contrast(p.accent_alt, bg, 4.0, fg)
    ok_ink = ensure_contrast(p.ok, bg, 4.0, fg)
    warn_ink = ensure_contrast(p.warn, bg, 4.0, fg)
    danger_ink = ensure_contrast(p.danger, bg, 4.0, fg)

    on_accent = contrasting_text(p.accent)
    on_ok = contrasting_text(p.ok)

    # --- Surfaces (Omarchy razor-sharp flat Tokyo Night slab) -------------
    shell_bg = rgba(bg, 0.975 if light else 0.965)
    header_bg = rgba(p.background_deep, 0.94 if light else 0.96)
    hairline = rgba(fg, 0.22 if light else 0.16)
    divider = rgba(fg, 0.14 if light else 0.11)

    tint_1 = rgba(fg, 0.055)
    tint_2 = rgba(fg, 0.095)
    tint_3 = rgba(fg, 0.150)
    well_bg = rgba(p.background_deep, 0.72 if light else 0.85)
    seg_active_bg = p.bright_foreground if not light else p.accent
    seg_active_fg = contrasting_text(seg_active_bg)

    if light:
        shadow_key = "rgba(15, 23, 42, 0.14)"
    else:
        shadow_key = "rgba(0, 0, 0, 0.45)"

    m_top, m_right, m_bottom, m_left = BAR_SHADOW_MARGIN

    def frame_shadow(color: str, strength: float = 1.0) -> str:
        """Crisp Omarchy 1px accent halo + tight drop shadow."""
        return (
            f"0 0 0 1px {rgba(color, 0.25 * strength)}, "
            f"0 4px 10px {shadow_key}"
        )

    return f"""
window.voicemagic-overlay-window,
window.voicemagic-bar-window {{
    background-color: transparent;
    background-image: none;
    box-shadow: none;
}}

/* ------------------------------------------------------------------ */
/* Omarchy Architectural Shell (0px corners, 1px hairline grid)        */
/* ------------------------------------------------------------------ */

.vm-pill {{
    font-family: {MONO_FONT_STACK};
    font-size: 12.5px;
    color: {fg};
    background-color: {shell_bg};
    background-image: none;
    border: 1px solid {rgba(p.accent, 0.65)};
    border-radius: 0px;
    margin: {m_top}px {m_right}px {m_bottom}px {m_left}px;
    padding: 0;
    box-shadow: 0 4px 12px {shadow_key};
    transition: border-color 180ms ease, box-shadow 200ms ease;
}}

.vm-pill.vm-state-listening {{
    border-color: {p.ok};
    box-shadow: {frame_shadow(p.ok, 1.15)};
}}

.vm-pill.vm-state-transcribing {{
    border-color: {p.accent_cool};
    box-shadow: {frame_shadow(p.accent_cool, 1.0)};
}}

.vm-pill.vm-state-thinking {{
    border-color: {p.accent};
    box-shadow: {frame_shadow(p.accent, 1.0)};
}}

.vm-pill.vm-state-acting {{
    border-color: {p.accent_alt};
    box-shadow: {frame_shadow(p.accent_alt, 1.05)};
}}

.vm-pill.vm-state-confirming {{
    border-color: {p.warn};
    box-shadow: {frame_shadow(p.warn, 1.25)};
}}

.vm-pill.vm-state-paused {{
    border-color: {rgba(p.warn, 0.72)};
}}

.vm-pill.vm-state-error {{
    border-color: {p.danger};
    box-shadow: {frame_shadow(p.danger, 1.15)};
}}

.vm-pill.vm-state-offline {{
    border-color: {rgba(p.danger, 0.52)};
}}

/* Top architectural header bar (matches Omarchy Agent Activity strip) */
.vm-header-bar {{
    background-color: {header_bg};
    border-bottom: 1px solid {divider};
    padding: 5px 8px 5px 8px;
}}

.vm-header-title {{
    font-family: {MONO_FONT_STACK};
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 1.0px;
    color: {text_primary};
}}

.vm-header-status {{
    font-family: {MONO_FONT_STACK};
    font-size: 10px;
    font-weight: 600;
    letter-spacing: 0.9px;
    color: {text_tertiary};
}}

.vm-pill.vm-state-listening .vm-header-status {{
    color: {ok_ink};
}}

.vm-pill.vm-state-thinking .vm-header-status,
.vm-pill.vm-state-transcribing .vm-header-status {{
    color: {accent_ink};
}}

.vm-pill.vm-state-acting .vm-header-status {{
    color: {alt_ink};
}}

.vm-pill.vm-state-confirming .vm-header-status,
.vm-pill.vm-state-paused .vm-header-status {{
    color: {warn_ink};
}}

.vm-pill.vm-state-error .vm-header-status,
.vm-pill.vm-state-offline .vm-header-status {{
    color: {danger_ink};
}}

.vm-main-row {{
    padding: 7px 8px 7px 10px;
}}

.vm-prompt-glyph {{
    font-family: {MONO_FONT_STACK};
    font-size: 15px;
    font-weight: 700;
    color: {accent_ink};
    margin-right: 4px;
}}

/* ------------------------------------------------------------------ */
/* Drag chrome                                                         */
/* ------------------------------------------------------------------ */

.vm-chrome {{
    padding: 1px 4px 1px 2px;
    border-radius: 0px;
    transition: background-color 140ms ease;
}}

.vm-chrome:hover {{
    background-color: {tint_1};
}}

.vm-grip {{
    color: {rgba(fg, 0.34)};
    transition: color 140ms ease;
}}

.vm-chrome:hover .vm-grip {{
    color: {rgba(fg, 0.75)};
}}

.vm-pill.vm-dragging .vm-grip {{
    color: {accent_ink};
}}

/* ------------------------------------------------------------------ */
/* Prompt entry                                                        */
/* ------------------------------------------------------------------ */

.vm-pill entry.vm-entry {{
    font-family: {MONO_FONT_STACK};
    background-color: transparent;
    background-image: none;
    border: none;
    border-radius: 0px;
    box-shadow: none;
    outline: none;
    color: {text_primary};
    caret-color: {p.accent};
    font-size: 13px;
    font-weight: 400;
    min-height: 28px;
    padding: 0 6px 0 2px;
}}

.vm-pill entry.vm-entry:focus-within {{
    outline: none;
    box-shadow: none;
}}

.vm-pill entry.vm-entry > text > placeholder {{
    color: {text_tertiary};
}}

.vm-pill entry.vm-entry > text > selection {{
    background-color: {rgba(p.accent, 0.34)};
    color: {text_primary};
}}

/* ------------------------------------------------------------------ */
/* Buttons: razor-sharp 0px Omarchy controls                           */
/* ------------------------------------------------------------------ */

.vm-pill button {{
    background-color: transparent;
    background-image: none;
    border: 1px solid transparent;
    border-radius: 0px;
    box-shadow: none;
    text-shadow: none;
    -gtk-icon-shadow: none;
    outline: none;
    min-width: 0;
    min-height: 0;
    padding: 0;
    margin: 0;
    font-family: {MONO_FONT_STACK};
    font-weight: 600;
    transition:
        background-color 120ms ease,
        border-color 120ms ease,
        color 120ms ease;
}}

.vm-pill button:focus-visible {{
    outline: 1px solid {p.accent};
    outline-offset: 0px;
}}

.vm-pill button:disabled {{
    opacity: 0.45;
}}

/* Segmented 3-way mode bar [ ACT | POINT | PREVIEW ] like 15M|1H|7D */
.vm-mode-seg {{
    border: 1px solid {hairline};
    background-color: {rgba(p.background_deep, 0.72)};
    border-radius: 0px;
}}

.vm-pill button.vm-mode-pill,
.vm-pill button.vm-mode-seg-btn {{
    border-radius: 0px;
    border: none;
    border-right: 1px solid {divider};
    min-height: 20px;
    padding: 0 8px;
    font-size: 10px;
    letter-spacing: 0.7px;
    color: {text_tertiary};
    background-color: transparent;
}}

.vm-pill button.vm-mode-seg-btn:last-child {{
    border-right: none;
}}

.vm-pill button.vm-mode-seg-btn:hover {{
    color: {text_primary};
    background-color: {tint_1};
}}

.vm-pill button.vm-mode-seg-btn.vm-mode-seg-active {{
    color: {seg_active_fg};
    background-color: {seg_active_bg};
    font-weight: 700;
}}

.vm-pill button.vm-mode-pill.vm-mode-drive {{
    color: {accent_ink};
    background-color: {rgba(p.accent, 0.14)};
    border: 1px solid {rgba(p.accent, 0.45)};
}}

.vm-pill button.vm-mode-pill.vm-mode-guide {{
    color: {cool_ink};
    background-color: {rgba(p.accent_cool, 0.14)};
    border: 1px solid {rgba(p.accent_cool, 0.45)};
}}

.vm-pill button.vm-mode-pill.vm-mode-dry-run {{
    color: {alt_ink};
    background-color: {rgba(p.accent_alt, 0.14)};
    border: 1px solid {rgba(p.accent_alt, 0.45)};
}}

.vm-pill button.vm-round-btn {{
    border-radius: 0px;
    min-width: 28px;
    min-height: 26px;
    padding: 0 7px;
}}

.vm-pill button.vm-mic-btn {{
    color: {text_secondary};
    background-color: {tint_1};
    border-color: {hairline};
    font-size: 10.5px;
    letter-spacing: 0.6px;
}}

.vm-pill button.vm-mic-btn:hover {{
    color: {text_primary};
    background-color: {tint_2};
    border-color: {rgba(fg, 0.36)};
}}

.vm-pill button.vm-mic-btn.vm-mic-active {{
    color: {on_ok};
    background-color: {p.ok};
    border-color: {p.ok};
    padding: 0 10px;
    font-size: 10.5px;
    font-weight: 700;
    letter-spacing: 0.7px;
}}

.vm-pill button.vm-mic-btn.vm-mic-active:hover {{
    background-color: {blend_hex(p.ok, "#ffffff", 0.12)};
}}

.vm-pill button.vm-send-btn {{
    color: {text_tertiary};
    background-color: {tint_1};
    border-color: {divider};
}}

.vm-pill button.vm-send-btn:hover {{
    color: {text_primary};
    background-color: {tint_2};
    border-color: {hairline};
}}

.vm-pill button.vm-send-btn.vm-send-ready {{
    color: {on_accent};
    background-color: {p.accent};
    border-color: {p.accent};
}}

.vm-pill button.vm-send-btn.vm-send-ready:hover {{
    background-color: {blend_hex(p.accent, "#ffffff", 0.12)};
}}

.vm-pill button.vm-stop-btn {{
    border-radius: 0px;
    min-height: 26px;
    padding: 0 9px;
    font-size: 10.5px;
    letter-spacing: 0.6px;
    color: {danger_ink};
    background-color: {rgba(p.danger, 0.12)};
    border-color: {rgba(p.danger, 0.52)};
}}

.vm-pill button.vm-stop-btn:hover {{
    color: {contrasting_text(p.danger)};
    background-color: {p.danger};
    border-color: {p.danger};
}}

.vm-pill button.vm-close-btn {{
    border-radius: 0px;
    min-width: 22px;
    min-height: 22px;
    color: {text_tertiary};
    border: 1px solid transparent;
}}

.vm-pill button.vm-close-btn:hover {{
    color: {text_primary};
    background-color: {tint_2};
    border-color: {divider};
}}

/* ------------------------------------------------------------------ */
/* Drawers                                                             */
/* ------------------------------------------------------------------ */

.vm-listen-drawer {{
    border-top: 1px solid {divider};
    background-color: {rgba(p.background_deep, 0.45)};
    padding: 6px 12px 8px 12px;
}}

.vm-listen-caption {{
    font-family: {MONO_FONT_STACK};
    color: {ok_ink};
    font-size: 10.5px;
    letter-spacing: 0.5px;
}}

.vm-stage-row {{
    padding: 6px 12px 7px 12px;
}}

.vm-stage-label {{
    font-family: {MONO_FONT_STACK};
    color: {text_secondary};
    font-size: 11.5px;
}}

.vm-stage-working .vm-stage-label {{
    color: {text_primary};
}}

.vm-stage-elapsed {{
    font-family: {MONO_FONT_STACK};
    font-size: 10.5px;
    color: {accent_ink};
}}

/* ------------------------------------------------------------------ */
/* Response / error card                                               */
/* ------------------------------------------------------------------ */

.vm-response-card {{
    margin: 0;
    padding: 9px 10px 9px 10px;
    border-radius: 0px;
    background-color: {rgba(p.background_deep, 0.42)};
    border-top: 1px solid {divider};
    border-right: none;
    border-bottom: none;
    border-left: none;
}}

.vm-card-edge {{
    min-width: 2px;
    border-radius: 0px;
    background-color: {p.accent};
}}

.vm-response-card.vm-card-prompt .vm-card-edge {{
    background-color: {rgba(fg, 0.36)};
}}

.vm-response-card.vm-card-answer .vm-card-edge {{
    background-color: {p.accent};
}}

.vm-response-card.vm-card-error {{
    background-color: {rgba(p.danger, 0.10)};
    border-top-color: {rgba(p.danger, 0.45)};
}}

.vm-response-card.vm-card-error .vm-card-edge {{
    background-color: {p.danger};
}}

.vm-card-kicker {{
    font-family: {MONO_FONT_STACK};
    font-size: 9.5px;
    font-weight: 700;
    letter-spacing: 1.2px;
    color: {text_tertiary};
}}

.vm-response-card.vm-card-answer .vm-card-kicker {{
    color: {accent_ink};
}}

.vm-response-card.vm-card-error .vm-card-kicker {{
    color: {danger_ink};
}}

.vm-card-prompt-text {{
    font-family: {MONO_FONT_STACK};
    color: {text_secondary};
    font-size: 11.5px;
}}

.vm-response-card.vm-card-prompt .vm-card-prompt-text {{
    color: {fg};
    font-size: 12px;
}}

.vm-card-body {{
    font-family: {MONO_FONT_STACK};
    color: {text_primary};
    font-size: 12.5px;
    line-height: 1.42;
}}

.vm-meta-pill {{
    font-family: {MONO_FONT_STACK};
    font-size: 9.5px;
    color: {text_secondary};
    background-color: {tint_1};
    border: 1px solid {divider};
    border-radius: 0px;
    padding: 1px 6px;
}}

.vm-pill button.vm-dismiss-btn {{
    border-radius: 0px;
    min-width: 18px;
    min-height: 18px;
    color: {text_tertiary};
}}

.vm-pill button.vm-dismiss-btn:hover {{
    color: {text_primary};
    background-color: {tint_2};
}}

/* ------------------------------------------------------------------ */
/* SafetyGate confirmation card                                        */
/* ------------------------------------------------------------------ */

.vm-confirm-card {{
    margin: 0;
    padding: 10px 12px 10px 12px;
    border-radius: 0px;
    background-color: {rgba(p.warn, 0.08)};
    border-top: 1px solid {rgba(p.warn, 0.65)};
    transition: border-color 140ms ease, background-color 140ms ease;
}}

.vm-confirm-card.vm-confirm-hovered {{
    border-top-color: {p.accent};
    background-color: {rgba(p.accent, 0.08)};
}}

.vm-confirm-icon {{
    color: {warn_ink};
}}

.vm-confirm-title {{
    font-family: {MONO_FONT_STACK};
    color: {warn_ink};
    font-size: 10.5px;
    font-weight: 700;
    letter-spacing: 1.0px;
}}

.vm-risk-badge {{
    font-family: {MONO_FONT_STACK};
    font-size: 9.5px;
    font-weight: 700;
    color: {warn_ink};
    background-color: {rgba(p.warn, 0.14)};
    border: 1px solid {rgba(p.warn, 0.50)};
    border-radius: 0px;
    padding: 1px 6px;
}}

.vm-risk-badge.vm-risk-high {{
    color: {danger_ink};
    background-color: {rgba(p.danger, 0.16)};
    border-color: {rgba(p.danger, 0.60)};
}}

.vm-confirm-summary {{
    font-family: {MONO_FONT_STACK};
    color: {text_primary};
    font-size: 12.5px;
    font-weight: 600;
}}

.vm-confirm-reason {{
    font-family: {MONO_FONT_STACK};
    color: {text_secondary};
    font-size: 11px;
}}

.vm-confirm-steps {{
    font-family: {MONO_FONT_STACK};
    font-size: 11px;
    color: {fg};
    background-color: {well_bg};
    border: 1px solid {divider};
    border-radius: 0px;
    padding: 6px 8px;
}}

.vm-countdown-label {{
    font-family: {MONO_FONT_STACK};
    font-size: 10px;
    color: {warn_ink};
}}

.vm-countdown-label.vm-countdown-paused {{
    color: {accent_ink};
}}

.vm-pill button.vm-deny-btn,
.vm-pill button.vm-approve-btn {{
    border-radius: 0px;
    min-height: 24px;
    padding: 0 12px;
    font-size: 10.5px;
    letter-spacing: 0.7px;
}}

.vm-pill button.vm-deny-btn {{
    color: {fg};
    background-color: {tint_1};
    border-color: {hairline};
}}

.vm-pill button.vm-deny-btn:hover {{
    color: {danger_ink};
    background-color: {rgba(p.danger, 0.16)};
    border-color: {p.danger};
}}

.vm-pill button.vm-approve-btn {{
    color: {on_ok};
    background-color: {p.ok};
    border-color: {p.ok};
}}

.vm-pill button.vm-approve-btn:hover {{
    background-color: {blend_hex(p.ok, "#ffffff", 0.12)};
}}

/* ------------------------------------------------------------------ */
/* Keycap hint strip                                                   */
/* ------------------------------------------------------------------ */

.vm-hints {{
    padding: 5px 10px 6px 10px;
    border-top: 1px solid {divider};
    background-color: {header_bg};
}}

.vm-keycap {{
    font-family: {MONO_FONT_STACK};
    font-size: 9.5px;
    color: {text_secondary};
    background-color: {rgba(p.keycap_bg, 0.95)};
    border: 1px solid {hairline};
    border-radius: 0px;
    padding: 0 4px;
}}

.vm-hint-text {{
    font-family: {MONO_FONT_STACK};
    font-size: 9.5px;
    color: {text_tertiary};
}}

.vm-hint-sep {{
    font-size: 9.5px;
    color: {rgba(fg, 0.22)};
}}

/* ------------------------------------------------------------------ */
/* Header Autopilot toggle & Settings icon buttons                     */
/* ------------------------------------------------------------------ */

.vm-pill button.vm-auto-btn {{
    font-family: {MONO_FONT_STACK};
    font-size: 9.5px;
    font-weight: 600;
    letter-spacing: 0.6px;
    color: {text_secondary};
    background-color: {tint_1};
    border: 1px solid {hairline};
    border-radius: 0px;
    padding: 0 6px;
    min-height: 22px;
    min-width: 36px;
    transition: background-color 120ms ease, color 120ms ease, border-color 120ms ease;
}}

.vm-pill button.vm-auto-btn:hover {{
    background-color: {tint_2};
    color: {text_primary};
    border-color: {rgba(p.ok, 0.55)};
}}

.vm-pill button.vm-auto-btn.vm-auto-active {{
    background-color: {p.ok};
    color: {contrasting_text(p.ok)};
    border-color: {p.ok};
    font-weight: 700;
}}

.vm-pill button.vm-settings-btn {{
    color: {text_tertiary};
    background-color: transparent;
    border: 1px solid transparent;
    border-radius: 0px;
    min-width: 22px;
    min-height: 22px;
    padding: 0 3px;
    font-family: {MONO_FONT_STACK};
    font-size: 12px;
    transition: background-color 120ms ease, color 120ms ease, border-color 120ms ease;
}}

.vm-pill button.vm-settings-btn:hover {{
    background-color: {tint_2};
    color: {text_primary};
    border-color: {hairline};
}}

/* ------------------------------------------------------------------ */
/* Omarchy 0px Settings Window                                         */
/* ------------------------------------------------------------------ */

window.vm-settings-window {{
    background-color: {p.background_deep};
    background-image: none;
    color: {fg};
}}

.vm-settings-shell {{
    background-color: {p.background_deep};
    background-image: none;
    color: {fg};
    border: 1px solid {p.accent};
    border-radius: 0px;
}}

.vm-settings-header {{
    background-color: {p.background};
    border-bottom: 1px solid {divider};
    padding: 8px 12px;
}}

.vm-settings-tabs {{
    border: 1px solid {hairline};
    border-radius: 0px;
    background-color: {p.background_deep};
}}

.vm-settings-shell button.vm-settings-tab {{
    font-family: {MONO_FONT_STACK};
    font-size: 10px;
    font-weight: 600;
    letter-spacing: 0.7px;
    color: {text_secondary};
    background-color: transparent;
    background-image: none;
    box-shadow: none;
    border: none;
    border-right: 1px solid {divider};
    border-radius: 0px;
    padding: 5px 10px;
    min-height: 24px;
}}

.vm-settings-shell button.vm-settings-tab:last-child {{
    border-right: none;
}}

.vm-settings-shell button.vm-settings-tab:hover {{
    background-color: {tint_2};
    color: {text_primary};
}}

.vm-settings-shell button.vm-settings-tab.vm-settings-tab-active {{
    background-color: {p.accent};
    background-image: none;
    color: {contrasting_text(p.accent)};
    font-weight: 700;
}}

.vm-settings-body,
.vm-settings-shell scrolledwindow,
.vm-settings-shell viewport {{
    background-color: {p.background_deep};
    background-image: none;
}}

.vm-settings-body {{
    padding: 12px 14px;
}}

.vm-settings-section {{
    font-family: {MONO_FONT_STACK};
    font-size: 9.5px;
    font-weight: 700;
    letter-spacing: 1.0px;
    color: {accent_ink};
    margin-top: 6px;
    margin-bottom: 2px;
}}

.vm-settings-label {{
    font-family: {MONO_FONT_STACK};
    font-size: 11px;
    color: {text_primary};
}}

.vm-settings-hint {{
    font-family: {MONO_FONT_STACK};
    font-size: 9.5px;
    color: {text_tertiary};
}}

.vm-settings-shell entry.vm-settings-input {{
    font-family: {MONO_FONT_STACK};
    font-size: 11.5px;
    color: {text_primary};
    background-color: {p.surface};
    background-image: none;
    border: 1px solid {hairline};
    border-radius: 0px;
    padding: 4px 8px;
    min-height: 26px;
    box-shadow: none;
    outline: none;
}}

.vm-settings-shell entry.vm-settings-input:focus-within {{
    border-color: {p.accent};
}}

.vm-settings-shell dropdown.vm-settings-dropdown > button {{
    font-family: {MONO_FONT_STACK};
    font-size: 11px;
    color: {text_primary};
    background-color: {p.surface};
    background-image: none;
    box-shadow: none;
    border: 1px solid {hairline};
    border-radius: 0px;
    padding: 3px 8px;
    min-height: 26px;
}}

.vm-settings-shell switch.vm-settings-switch {{
    border-radius: 0px;
    border: 1px solid {hairline};
    background-color: {p.surface};
    background-image: none;
}}

.vm-settings-shell switch.vm-settings-switch:checked {{
    background-color: {p.ok};
    border-color: {p.ok};
}}

.vm-settings-shell switch.vm-settings-switch slider {{
    border-radius: 0px;
    background-color: {text_primary};
    background-image: none;
}}

.vm-settings-footer {{
    background-color: {p.background};
    border-top: 1px solid {divider};
    padding: 8px 12px;
}}

.vm-settings-status-ok {{
    font-family: {MONO_FONT_STACK};
    font-size: 10.5px;
    color: {ok_ink};
}}

.vm-settings-status-err {{
    font-family: {MONO_FONT_STACK};
    font-size: 10.5px;
    color: {danger_ink};
}}

.vm-settings-shell button.vm-settings-save {{
    font-family: {MONO_FONT_STACK};
    font-size: 10.5px;
    font-weight: 700;
    letter-spacing: 0.6px;
    background-color: {p.accent};
    background-image: none;
    box-shadow: none;
    color: {contrasting_text(p.accent)};
    border: 1px solid {p.accent};
    border-radius: 0px;
    padding: 5px 14px;
    min-height: 26px;
}}

.vm-settings-shell button.vm-settings-save:hover {{
    background-color: {p.accent_alt};
    border-color: {p.accent_alt};
}}

.vm-settings-shell button.vm-settings-cancel {{
    font-family: {MONO_FONT_STACK};
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.5px;
    color: {text_secondary};
    background-color: transparent;
    background-image: none;
    box-shadow: none;
    border: 1px solid {hairline};
    border-radius: 0px;
    padding: 5px 12px;
    min-height: 26px;
}}

.vm-settings-shell button.vm-settings-cancel:hover {{
    background-color: {tint_2};
    color: {text_primary};
}}

.vm-settings-shell button.vm-settings-btn {{
    color: {text_secondary};
    background-color: transparent;
    background-image: none;
    box-shadow: none;
    border: 1px solid transparent;
    border-radius: 0px;
    min-width: 24px;
    min-height: 24px;
    padding: 0 4px;
    font-family: {MONO_FONT_STACK};
    font-size: 13px;
}}

.vm-settings-shell button.vm-settings-btn:hover {{
    background-color: {tint_2};
    color: {text_primary};
    border-color: {hairline};
}}

/* ------------------------------------------------------------------ */
/* Right-click context popover (Omarchy sharp menu)                    */
/* ------------------------------------------------------------------ */

popover.vm-context-menu > contents {{
    background-color: {rgba(p.background_deep, 0.98)};
    color: {fg};
    border: 1px solid {rgba(p.accent, 0.72)};
    border-radius: 0px;
    padding: 4px;
    box-shadow: 0 4px 12px {shadow_key};
}}

popover.vm-context-menu button.vm-menu-item {{
    font-family: {MONO_FONT_STACK};
    font-size: 11px;
    letter-spacing: 0.4px;
    color: {fg};
    background-color: transparent;
    border: 1px solid transparent;
    border-radius: 0px;
    padding: 5px 10px;
    min-height: 24px;
}}

popover.vm-context-menu button.vm-menu-item:hover {{
    background-color: {tint_2};
    color: {text_primary};
    border-color: {divider};
}}

popover.vm-context-menu button.vm-menu-quit {{
    color: {danger_ink};
}}

popover.vm-context-menu button.vm-menu-quit:hover {{
    background-color: {p.danger};
    color: {contrasting_text(p.danger)};
    border-color: {p.danger};
}}

popover.vm-context-menu separator {{
    background-color: {divider};
    min-height: 1px;
    margin: 3px 0;
}}

/* ------------------------------------------------------------------ */
/* Tooltips                                                            */
/* ------------------------------------------------------------------ */

tooltip {{
    background-color: {rgba(p.background_deep, 0.98)};
    color: {fg};
    border: 1px solid {hairline};
    border-radius: 0px;
    padding: 4px 8px;
    box-shadow: none;
}}

tooltip label {{
    font-family: {MONO_FONT_STACK};
    font-size: 10.5px;
    color: {fg};
}}
"""


class ThemeWatcher:
    """Detects live Omarchy theme changes (including atomic symlink swaps)."""

    def __init__(self, explicit_path: Optional[Path] = None) -> None:
        self._explicit_path = explicit_path
        self._last_fingerprint: Optional[tuple[Optional[str], int, int, int]] = None
        self._palette: ThemePalette = load_omarchy_theme(explicit_path)
        self._last_fingerprint = self._compute_fingerprint()

    @property
    def palette(self) -> ThemePalette:
        return self._palette

    def _compute_fingerprint(self) -> tuple[Optional[str], int, int, int]:
        resolved = resolve_omarchy_colors_path(self._explicit_path)
        if resolved is None:
            return (None, 0, 0, 0)
        try:
            real = str(resolved.resolve())
            st = resolved.stat()
            return (real, st.st_ino, st.st_mtime_ns, st.st_size)
        except OSError:
            return (None, 0, 0, 0)

    def check_changed(self) -> Optional[ThemePalette]:
        """Return a new ThemePalette if the active theme file changed, else None."""
        fp = self._compute_fingerprint()
        if fp == self._last_fingerprint:
            return None
        self._last_fingerprint = fp
        new_palette = load_omarchy_theme(self._explicit_path)
        if new_palette != self._palette:
            self._palette = new_palette
            return new_palette
        return None
