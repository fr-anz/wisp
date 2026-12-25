<div align="center">

# Wisp

**A voice-first, model-agnostic autonomous desktop agent for Linux Wayland (Niri).**

Speak naturally or type a goal — Wisp observes your screen, moves the cursor, clicks, types, navigates across apps, and lets you steer or interrupt it in real time.

[![Rust](https://img.shields.io/badge/Rust-Workspace-f74c00?logo=rust&logoColor=white)](Cargo.toml)
[![Wayland](https://img.shields.io/badge/Wayland-Niri-38bdf8?logo=wayland&logoColor=white)](docs/drive.md)
[![Quickshell](https://img.shields.io/badge/HUD-Quickshell-a78bfa)](ui/overlay.qml)
[![Status](https://img.shields.io/badge/Status-Experimental-eab308)](build.md)

</div>

---

## Highlights

- **Skydive-style voice workflow** — Tap `wisp ptt` to record and tap again to send. Use `wisp talk` for automatic silence detection or `wisp live` for continuous hands-free turns. Tap `wisp ptt` or `wisp talk` mid-task to interrupt and redirect Wisp while keeping up to 8 turns of session memory.
- **Autonomous desktop control** — Continuous Wayland screencopy, direct pointer targeting (left/double/right/middle click, hover, scroll), smooth drags, keyboard shortcuts, workspace switching, dynamic `.desktop` app launching, UI settling, and bounded recovery when a step fails or has no effect.
- **Live click-through Wayland HUD** — The [Quickshell overlay](ui/overlay.qml) pairs a floating sky-blue cursor with a mic meter and task status. It glides to each target and traces drags. Only the black Stop button takes clicks. A brief toast shows what Wisp heard and its reply.
- **Model-agnostic brain** — Connects via official **Sign in with ChatGPT** open-source OAuth (no API key required) or any **OpenAI-compatible multimodal endpoint** via `provider.toml` (local VLMs, self-hosted servers, or cloud providers).
- **Local-first safety net** — Password-manager & AT-SPI password-field blocking, local Parakeet or Whisper transcription, and an instant `wisp stop` kill switch.

---

## Architecture

```text
  Voice (PipeWire + Parakeet or Whisper)    CLI (`wisp`)    Quickshell HUD (`ui/overlay.qml`)
                      \                           |                           /
                       +----------------------> wispd <----------------------+
                                           (Unix socket IPC)
                                      /                         \
                            Model Adapter                    Desktop Engine
                      ┌────────────────────────┐      ┌──────────────────────────┐
                      │ • ChatGPT (SIWC OAuth) │      │ • Wayland screencopy     │
                      │ • OpenAI-compatible    │      │ • Wayland virtual mouse  │
                      │   vision endpoints     │      │ • wtype keyboard input   │
                      └────────────────────────┘      │ • Niri IPC & GIO launch  │
                                                      │ • Best-effort AT-SPI     │
                                                      └──────────────────────────┘
```

---

## Quick Start

### 1. Build & install locally

```sh
cargo build --locked --workspace
```

Optionally symlink the binaries onto your `PATH` (or build the Arch package with `packaging/arch/build.sh`):

```sh
ln -sf "$PWD/target/debug/wisp" ~/.local/bin/wisp
ln -sf "$PWD/target/debug/wispd" ~/.local/bin/wispd
```

### 2. Start the daemon & live HUD

```sh
wispd &
qs -p ui/overlay.qml &
```

### 3. Connect a model

Use your ChatGPT subscription (official open-source OAuth flow, session-only tokens in daemon memory):

```sh
wisp login --consent
wisp model
```

Or configure any OpenAI-compatible vision server in `~/.config/wisp/provider.toml` — see [docs/providers.md](docs/providers.md).

### 4. Set up local voice (optional)

Install `pw-record` for capture and `pw-play` for playback. Choose either local recognizer or install both. For Parakeet-TDT v3 INT8, use `uv` or Python 3.12/3.13 with venv and pip.

```sh
wisp models install-parakeet
wisp models verify-parakeet
wisp stt
```

The default `auto` setting prefers verified Parakeet and falls back to Whisper when Parakeet is unavailable. Use `wisp stt [auto|parakeet|whisper]` to inspect or save your preference. The first Parakeet transcription loads the model into a local CPU worker that stays warm between recordings.

For Whisper, install `whisper-cli` and download Tiny English and Silero VAD. You can also put `ggml-base.en.bin` in `~/.local/share/wisp/models/` for higher accuracy.

```sh
wisp models install
wisp doctor
```

### 5. Use Wisp

```sh
# Tap once to record, again to send. Silence never submits a recording.
wisp ptt

# Speak one command (auto-stops after ~1.1s of silence; tap again to submit or redirect mid-task)
wisp talk

# Continuous hands-free voice session (say "stop" or press Ctrl-C to exit)
wisp live

# Type any goal directly
wisp "open Firefox and search for Rust"

# Give yourself 3 seconds to switch workspaces first
wisp --delay 3 "scroll down and open the first link"
```

### Recommended Niri keybinds

Add to `~/.config/niri/config.kdl`:

```kdl
Mod+Space repeat=false { spawn "wisp" "ptt"; }
Mod+Shift+Space repeat=false { spawn "wisp" "talk"; }
F8 { spawn "wisp" "stop"; }
```

---

## Before running a goal

Wisp immediately sends full desktop images and recent task context to your configured provider. It can click, type, submit forms and delete items without prompting. Close private windows, disable notifications and bind `wisp stop` before starting.

## Command Reference

| Command | Description |
| --- | --- |
| `wisp "GOAL"` | Run autonomous desktop control directly for a typed goal |
| `wisp ptt` | Tap to start or redirect, tap again to send. Stop or the 30-second timeout discards audio. |
| `wisp talk` | Speak one hands-free command. Silence ends it automatically. |
| `wisp mic [SOURCE\|default]` | List microphones, select a PipeWire input, or follow the system default |
| `wisp live` | Continuous hands-free voice loop |
| `wisp reset` | Clear the 8-turn in-memory session history |
| `wisp stop` | Cancel active work immediately and release held inputs |
| `wisp login [--consent]` / `logout` | Sign in or revoke the in-memory ChatGPT session |
| `wisp model [SLUG]` | List or select available models |
| `wisp stt [auto\|parakeet\|whisper]` | Show available recognizers or save the local transcription backend |
| `wisp speech off\|contextual\|always` | Configure local spoken cues / optional `espeak-ng` replies |
| `wisp watch-control [--json]` | Stream live control / voice / cursor HUD events |
| `wisp listen` / `wisp release` | Start and submit push-to-talk capture |
| `wisp status` / `wisp doctor` | Inspect daemon state and local dependencies |

---

## Development, Testing & Packaging

```sh
# Unit & integration tests
cargo test --workspace

# Full end-to-end nested Niri verification (Wayland capture, virtual input, voice, overlay, cancellation)
WISP_DRIVE=1 probes/desktop.sh

# Build Arch Linux package (outputs target/arch/wisp-local-*.pkg.tar.zst)
packaging/arch/build.sh
```

---

## Documentation

- [Desktop control & voice guide](docs/drive.md) — Recovery loop, live HUD, and safety boundaries
- [Providers & vision setup](docs/providers.md) — ChatGPT OAuth vs. OpenAI-compatible servers
- [Local setup & audio](docs/m4.md) — Dependencies, Parakeet and Whisper model verification, spoken replies, and Arch packaging
- [Product requirements](PRD.md) & [Build plan](build.md) — Scope, design principles, and milestone log

---

## Experimental Status & Safety Notes

> [!WARNING]
> **Wisp is experimental software.** Close private windows and keep secrets out of goals and visible screens.
>
> - App accessibility (AT-SPI) is best-effort; apps without accessibility trees may prevent Wisp from recognizing sensitive controls automatically.
> - Always bind `wisp stop` to a reliable Niri shortcut.
> - Already-dispatched input and uploaded frames cannot be recalled.

*License selection is pending prior to formal public release.*
