<div align="center">

# VoiceMagic

**Provider-agnostic voice & vision desktop copilot built natively for Linux Wayland / Hyprland (Omarchy).**

[![Release](https://img.shields.io/badge/release-v1.0.0-7aa2f7?style=flat-square)](https://github.com/chillerno1/voicemagic/releases/tag/v1.0.0)
[![License: MIT](https://img.shields.io/badge/license-MIT-9ece6a?style=flat-square)](LICENSE)
[![Wayland / Hyprland](https://img.shields.io/badge/desktop-Wayland%20%2F%20Hyprland-bb9af7?style=flat-square)](#prerequisites)
[![Rust + GTK4](https://img.shields.io/badge/stack-Rust%20%2B%20GTK4%20Layer--Shell-7dcfff?style=flat-square)](#architecture)
[![MCP Server](https://img.shields.io/badge/MCP-11%20tools%20built--in-e0af68?style=flat-square)](#mcp-server-agent-control--configuration)

*Speak naturally, pause, and watch your desktop act — with zero-screenshot FastPath shortcuts, click-through HUD annotations, hands-free Autopilot VAD, a fail-closed SafetyGate, native Omarchy theming, and a built-in MCP server.*

<br>

<img src="docs/assets/hero-command-bar.png" alt="VoiceMagic native Wayland GTK4 Layer-Shell command bar" width="880">

</div>

---

## Highlights

- **Hands-Free Autopilot & Silence Auto-Send** — Adaptive room noise-floor VAD detects when you stop speaking and acts automatically without clicking Send. Toggle **`AUTO`** for continuous hands-free listening, or hold your push-to-talk chord anytime.
- **Zero-Screenshot FastPath (`0 ms`)** — Exact phrases for workspaces (`workspace` / `desktop` / `pane` / `space 1..10`, `next`, `prev`), window ops, allowlisted apps, scroll, shortcuts, and custom `[shortcuts]` execute locally without touching a vision model.
- **Multimodal Vision + Action Planner** — Works with **any** OpenAI-compatible vision chat endpoint (`llama-server`, Ollama, vLLM, OpenRouter, OpenAI, or self-hosted gateways) and **any** OpenAI-compatible STT server (`whisper.cpp`, `faster-whisper`, OpenAI, Groq, or text-only `kind = "none"`).
- **Pointing Never Clicks** — `Point` (`guide`) mode and visual-locator prompts (`"point to …"`, `"highlight …"`, `"where is …"`) render sharp `0px` click-through Wayland Layer-Shell HUD brackets, callouts, and arrows while structurally rejecting all mutating actions.
- **Fail-Closed SafetyGate & Cooperative Takeover** — Static shell/injection hard-denies, destructive-action confirmation cards that pause on pointer hover and auto-deny at `0s`, automatic human mouse-takeover pause, and double-`Escape` `KillSwitch`.
- **Native Omarchy Desktop Integration** — Live `colors.toml` theme sync, razor-sharp `0px` floating command bar (zero flicker during capture), native Settings window (`⚙`), hide-on-close to the top bar, and a native Quickshell/Omarchy top-bar widget (`packaging/omarchy-plugin/`).
- **Built-in 11-Tool MCP Server** — Let any MCP-capable coding agent observe, drive, highlight, diagnose (`doctor`), and configure VoiceMagic's `config.toml` safely over stdio (`voicemagic mcp`).

---

## Visual Tour

### Hands-Free Voice Spectrum & Fail-Closed SafetyGate

Adaptive VAD listens for your natural pause (`900 ms` default) and dispatches immediately. Destructive or risky steps open a fail-closed confirmation card that pauses its countdown while hovered and auto-denies at zero.

<p align="center">
  <img src="docs/assets/voice-and-safety.png" alt="VoiceMagic listening spectrum and fail-closed confirmation card" width="960">
</p>

### Click-Through Wayland HUD (`Point` / Guide Mode)

In `Point` mode — or whenever you ask `"point to …"`, `"highlight …"`, or `"where is …"` — VoiceMagic renders crisp `0px` architectural brackets, callout tags, and connector arrows on a 100% click-through Wayland overlay (`cairo.Region()` empty input mask). Mutating steps are rejected before execution.

<p align="center">
  <img src="docs/assets/overlay-hud.png" alt="VoiceMagic click-through Wayland HUD overlay highlighting UI elements" width="920">
</p>

### Native Settings Window (`⚙` or `voicemagic-ui --settings`)

Configure execution mode, Autopilot & silence VAD timings, Vision / STT / Decider providers, and SafetyGate rules directly from the desktop UI. **SAVE & APPLY** validates URLs and ranges, writes `~/.config/voicemagic/config.toml` atomically (`0600`), preserves custom `[apps]` and `[shortcuts]`, and restarts `voicemagicd.service`.

<p align="center">
  <img src="docs/assets/settings-window.png" alt="VoiceMagic native Omarchy Settings window showing Voice and Vision tabs" width="960">
</p>

---

## Quick Start

### Prerequisites

- **Wayland / Hyprland** desktop session (built for Arch Linux / Omarchy)
- **Desktop tools:** `grim`, `ydotool` (+ `ydotoold`), `wtype`, `wl-clipboard` (`wl-copy`), `xdg-open`
- **Audio capture (optional, for voice/PTT/Autopilot):** PipeWire (`pw-record`)
- **UI runtime:** Python 3, `python-gobject`, `python-cairo`, `gtk4`, `gtk4-layer-shell` (zero third-party pip packages)
- **Build from source:** Rust toolchain (edition 2024)

### Build & Install from Source

```bash
git clone https://github.com/chillerno1/voicemagic.git
cd voicemagic
cargo build --release

# Install binaries and UI launcher
install -Dm755 target/release/voicemagicd ~/.local/bin/voicemagicd
install -Dm755 target/release/voicemagic  ~/.local/bin/voicemagic
ln -sf "$(pwd)/ui/voicemagic-ui" ~/.local/bin/voicemagic-ui

# Create initial config from template
mkdir -p ~/.config/voicemagic
cp packaging/config.example.toml ~/.config/voicemagic/config.toml

# Verify local environment and configured endpoints
voicemagic doctor
```

### Systemd User Services

If installed via an Arch / Omarchy package (`/usr/bin/voicemagicd`, `/usr/bin/voicemagic-ui`):

```bash
systemctl --user enable --now ydotool.service voicemagicd.service voicemagic-ui.service
```

If installed into `~/.local/bin/`, copy the units from `packaging/` and point `ExecStart=` at `%h/.local/bin/`:

```bash
mkdir -p ~/.config/systemd/user
sed 's|/usr/bin/|%h/.local/bin/|g' packaging/voicemagicd.service    > ~/.config/systemd/user/voicemagicd.service
sed 's|/usr/bin/|%h/.local/bin/|g' packaging/voicemagic-ui.service  > ~/.config/systemd/user/voicemagic-ui.service
systemctl --user daemon-reload
systemctl --user enable --now ydotool.service voicemagicd.service voicemagic-ui.service
```

### Hyprland Keybindings

Include [packaging/hyprland-voicemagic.conf](packaging/hyprland-voicemagic.conf) in your Hyprland config (or adapt for Hyprland Lua configs):

```ini
source = /usr/share/voicemagic/hyprland-voicemagic.conf
```

Default drop-in bindings:
- **`Super + Alt + V`** — toggle the floating command bar (`voicemagic toggle`)
- **Hold `Super + Alt + Space`** — push-to-talk (`voicemagic ptt-start` / `voicemagic ptt-stop`)
- **`Super + Alt + Escape`** — emergency stop, disarm Autopilot, and clear overlays (`voicemagic stop`)

### Omarchy Top-Bar Widget

Install the native Omarchy top-bar widget from [packaging/omarchy-plugin/](packaging/omarchy-plugin/):

```bash
mkdir -p ~/.config/omarchy/plugins
cp -r packaging/omarchy-plugin ~/.config/omarchy/plugins/local.voicemagic
omarchy bar put local.voicemagic --after omarchy.weather
```

- **Left-click** — show/hide the floating command bar (auto-relaunching services if quit)
- **Middle-click** — start or send voice recording
- **Right-click** — open native Omarchy control menu (Mode switcher, Show/Hide Bar, Autopilot toggle, Talk, Settings…, and **Quit VoiceMagic**)

Clicking `×` or pressing `Esc` hides the floating bar back to the top bar without stopping the daemon.

---

## Configuration

VoiceMagic loads `~/.config/voicemagic/config.toml` (override with `$VOICEMAGIC_CONFIG` or `--config`) plus environment overrides:

```
VOICEMAGIC_CONFIG       VOICEMAGIC_MODE         VOICEMAGIC_SOCKET
VOICEMAGIC_STT_URL      VOICEMAGIC_STT_MODEL
VOICEMAGIC_VISION_URL   VOICEMAGIC_VISION_MODEL
VOICEMAGIC_DECIDER_URL  VOICEMAGIC_DECIDER_MODEL
```

API keys are **never** stored in `config.toml` — reference an environment variable name via `api_key_env`.

<details>
<summary><strong>Example 1: Fully Local Offline Stack (llama-server + whisper.cpp)</strong></summary>

```toml
mode = "drive"
pointer_mode = "standard"
park_bar_during_capture = false

[voice]
auto_send_on_silence = true
autopilot = false
silence_ms = 900
onset_ms = 80
min_speech_ms = 260
no_speech_timeout_ms = 7000
vad_threshold = 380.0

[stt]
kind = "openai-compat"
base_url = "http://127.0.0.1:8178"
endpoint_path = "/v1/audio/transcriptions"
model = "whisper-1"

[vision]
kind = "openai-compat"
base_url = "http://127.0.0.1:8080"
endpoint_path = "/v1/chat/completions"
model = "default"
max_rounds = 12
max_image_edge = 2560
jpeg_quality = 88

[decider]
kind = "local"
risk_threshold = 0.6
```

</details>

<details>
<summary><strong>Example 2: Cloud OpenAI / OpenRouter</strong></summary>

```toml
mode = "drive"
pointer_mode = "standard"

[stt]
kind = "openai-compat"
base_url = "https://api.openai.com"
endpoint_path = "/v1/audio/transcriptions"
model = "whisper-1"
api_key_env = "OPENAI_API_KEY"

[vision]
kind = "openai-compat"
base_url = "https://openrouter.ai/api"
endpoint_path = "/v1/chat/completions"
model = "<provider/vision-model-id>"
api_key_env = "OPENROUTER_API_KEY"
extra_headers = { "X-Title" = "VoiceMagic" }

[decider]
kind = "local"
risk_threshold = 0.6
```

*(For text-only operation without a microphone or STT backend, set `[stt] kind = "none"`.)*

</details>

<details>
<summary><strong>Example 3: Custom Apps & Exact-Phrase FastPath Shortcuts</strong></summary>

```toml
[apps]
obsidian = ["obsidian"]
terminal = ["ghostty"]

[shortcuts]
"open obsidian" = [{ action = "open", target = "obsidian" }]
"lock screen"   = [{ action = "press", keys = "super+l" }]
```

</details>

---

## CLI Reference

```bash
voicemagic toggle                      # Toggle floating command bar
voicemagic ptt-start                   # Start voice capture (auto-sends on silence or ptt-stop)
voicemagic ptt-stop                    # Stop voice capture, transcribe, and execute immediately
voicemagic autopilot [on|off|toggle]   # Toggle continuous hands-free Autopilot listening
voicemagic ask open browser            # Submit prompt via FastPath or Vision
voicemagic ask --point save button     # Highlight only (pointing never clicks)
voicemagic stop [--escape]             # Cancel active turn, disarm Autopilot & clear overlays
voicemagic status [--json]             # Query state, mode, autopilot, epoch, visibility
voicemagic mode <drive|guide|dry-run>  # Switch execution mode
voicemagic observe [--json]            # Capture focused monitor metadata & active window
voicemagic doctor [--json]             # Diagnose config, tools, UI, daemon & provider endpoints
voicemagic mcp                         # Run built-in MCP JSON-RPC 2.0 server over stdio
```

---

## MCP Server (Agent Control & Configuration)

`voicemagic mcp` exposes a standard **Model Context Protocol (JSON-RPC 2.0 over stdio)** server so coding agents can both drive/observe the desktop **and** inspect, validate, and update VoiceMagic's configuration.

| Tool | Purpose | Works Offline |
| --- | --- | :---: |
| `voicemagic_observe` | Capture focused monitor metadata & active window info | — |
| `voicemagic_run` | Run a natural-language desktop command (FastPath + Vision + SafetyGate) | — |
| `voicemagic_act` | Validate and execute `1..=8` typed `ActionStep` objects through `SafetyGate` | — |
| `voicemagic_point` | Highlight a UI element with overlay marks only (never clicks) | — |
| `voicemagic_stop` | Cancel active turn, disarm Autopilot, clear overlays, or tap Escape kill-switch | — |
| `voicemagic_status` | Query daemon state, execution mode, autopilot flag, epoch, and bar visibility | — |
| `voicemagic_set_mode` | Switch live execution mode (`drive`, `guide`, `dry-run`) | — |
| `voicemagic_set_autopilot` | Enable or disable continuous hands-free Autopilot voice listening | — |
| `voicemagic_get_config` | Read active `config.toml` merged with defaults (never returns secret values) | Yes |
| `voicemagic_update_config` | Deep-merge & validate partial config patch, atomic `0600` write, optional reload | Yes |
| `voicemagic_doctor` | Full environment, Hyprland, PipeWire, GTK4 UI, and provider health report | Yes |

Register in any MCP-compatible client:

```json
{
  "mcpServers": {
    "voicemagic": {
      "command": "voicemagic",
      "args": ["mcp"]
    }
  }
}
```

---

## Architecture & Safety Invariants

| Crate / Path | Responsibility |
| --- | --- |
| `crates/vm-protocol` | Closed 16-action `ActionStep` schema, atomic batch validator, NDJSON wire protocol, `Config` + `VoiceConfig`, `SixClocks` telemetry, allowlists. |
| `crates/vm-providers` | Pluggable `SttBackend`, `VisionPlannerBackend` (single-image history pruning, JSON typo recovery, near-duplicate click suppression), `DeciderBackend`, endpoint prober. |
| `crates/vm-safety` | Host-enforced 3-stage `SafetyGate` (static hard-denies after shell-escape/`$IFS` normalization, destructive-action confirmations, fail-closed risk checks), double-Escape `KillSwitch`, secret redaction. |
| `crates/vm-fastpath` | Zero-screenshot exact-phrase matcher for workspaces (`workspace`/`desktop`/`pane`/`space`), window ops, allowlisted apps/folders, scroll/shortcuts, custom `[shortcuts]`, and `15 s` repeat memory. |
| `crates/vm-hypr` | Direct Hyprland UNIX socket IPC (classic & Hyprland 0.57+ Lua dispatchers), `grim` capture + JPEG downscale + `256×160` diff grid, argv-only `ydotool` (with Wayland motion flush) + `wtype` actuation, `InputGuard` takeover detection. |
| `crates/vm-audio` | PipeWire `pw-record` `16 kHz` mono PCM16 capture (`20 ms` frames), RMS VAD segmenter, push-to-talk buffer, WAV encoder. |
| `crates/vm-daemon` | `voicemagicd` async orchestrator, owner-only control socket (`0700`/`0600`), Autopilot loop, monotonic `epoch` fence, and `0600` redacted six-clock JSONL telemetry. |
| `crates/vm-cli` | `voicemagic` CLI, `doctor` diagnostics, and 11-tool stdio MCP server. |
| `ui/` & `packaging/` | Native GTK4 Layer-Shell bar, overlay HUD, Settings window (`ui/voicemagic-ui`), systemd units, Hyprland bindings, and Omarchy top-bar plugin (`packaging/omarchy-plugin/`). |

### Core Security Invariants

1. **Zero arbitrary shell execution** — Model output is restricted to the closed 16-action schema and validated atomically (`1..=8` steps) before step 1 executes. OS tools use argv-only spawning and stdin piping (`wtype -`).
2. **Host-enforced 3-stage `SafetyGate`** — Static hard-denies (`rm -rf`, `sudo`, `mkfs`, `dd if=`, `curl | sh`, `ctrl+alt+delete`, `super+shift+e`) are never bypassable. Destructive chords, window close, and embedded newlines require confirmation; risk errors/timeouts and countdowns fail **closed**.
3. **Pointing never clicks** — Pointing prompts and `guide` mode structurally reject all mutating steps.
4. **Cooperative takeover & `KillSwitch`** — Manual pointer drift beyond `pointer_mode` or `Stop` immediately increments the monotonic `epoch`, aborts in-flight turns, disarms Autopilot, and clears overlays. Double-tapping `Escape` within `1 s` latches `KillSwitch`.
5. **Single-image history & redacted local surfaces** — Prior base64 screenshots are never kept in history; the control socket is `0700`/`0600`, `config.toml` is written `0600`, and run logs redact bearer tokens and API keys.

---

## License

Released under the [MIT License](LICENSE).
