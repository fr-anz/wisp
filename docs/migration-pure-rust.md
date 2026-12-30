# Pure-Rust Single-Binary Migration Plan

> **Status:** Stages 1–9 are implemented on `feat/pure-rust-migration`. Live compositor and hardware validation remains open.
>
> The stage descriptions below record design goals and acceptance criteria. Container smoke tests cover settings and the software HUD. Live focus, capture, input, password protection, portal revocation, GPU rendering and audio still need verification on each supported desktop.
> **License constraint:** All added crates and bundled assets must remain compatible with Wisp's `MIT OR Apache-2.0` dual license (see [`AGENTS.md`](../AGENTS.md)).

## Stage 9 verification

Every PR runs `python3 scripts/check-licenses.py` against locked Cargo metadata. The audit checks SPDX alternatives and required notices, including version-specific IJG and font terms. It does not verify downloaded model cards. Main pushes, version tags and manual runs also build on Ubuntu 22.04, Debian trixie, Fedora 41 and Arch. Ubuntu enforces the GLIBC 2.35 ceiling and builds the Debian package.

See [packaging instructions](../README.md#development-and-packaging) for local builds. Tarballs include SHA-256 checksums. Signing, publication, nested compositor E2E and the optional AppImage remain release work.

## Goal

Consolidate Wisp from its current multi-stack footprint — 3 Rust executables (`wisp`, `wispd`, `wisp-app`), GTK4/Libadwaita, Quickshell/Qt6, Python helpers (`portal.py`, `context.py`), a Parakeet Python virtualenv, and external CLI tools (`pw-record`, `pw-play`, `pactl`, `wtype`, `busctl`) — into **one pure-Rust executable (`wisp`)** with crash-isolated worker roles, minimal runtime dependencies, and first-class multi-distro Wayland compatibility across Arch/CachyOS, Fedora, Debian, Ubuntu, openSUSE, NixOS, and immutable desktops.

The **only** intentionally non-Rust component remaining is the minimal GNOME Shell extension (`gnome/wisp@fr-anz.github.io/extension.js`, embedded via `include_str!`) and a similarly small KWin D-Bus script for KDE Plasma, because neither compositor exposes an unprivileged general-purpose Wayland protocol for authoritative window inventory, PIDs, and focus.

---

## Non-Negotiable Invariants

Every stage of this migration must preserve or strengthen these guarantees:

1. **Zero GUI, audio, capture, or inference `DT_NEEDED` dependencies at startup.**
   - Target ELF dynamic library footprint (`ldd target/release/wisp`): only baseline system libraries (`linux-vdso`, `libgcc_s`, `libm`, `libc`, `ld-linux`), compiled against a **GLIBC ≤ 2.35** baseline container (Ubuntu 22.04) for portable releases.
   - `wisp stop` must launch, connect to the control socket, and cancel active work in **< 25 ms (p95)** even when graphics drivers, PipeWire, or ONNX Runtime are missing or broken.
2. **One executable, multiple isolated process roles.**
   - Never collapse the GUI, mascot GPU renderer, ONNX Runtime, AT-SPI bus walker, PipeWire capture, and desktop-control engine into a single crash domain.
   - A hung accessibility tree, crashed GPU driver, or OOM speech worker must leave `wisp daemon` responsive and `wisp stop` immediate.
3. **Fail-closed safety and privacy on every compositor.**
   - Password-manager workspace blocking, AT-SPI password-field detection, editable-field redaction, secret redaction, and `wisp stop` cancellation must never be weakened.
   - Missing or incomplete window/accessibility evidence must disable unsafe capture and input rather than silently degrading into unguarded automation.
4. **Preserve mascot and session lifecycle contracts.**
   - The mascot HUD remains transparent, non-focus-stealing, click-through except on **Stop**, idle drag handles and the idle **Close mascot** option, and freezes pixel-identically during screenshot comparisons.
   - Closing the settings window while a task or Live session is active must keep **Stop** accessible until work finishes (matching the existing `close_mascot` contract in `crates/wisp-app/src/main.rs`).

---

## Target Architecture

### Process Model (Single Executable `/usr/bin/wisp`)

```text
                           /usr/bin/wisp
                                 │
                    Minimal argument dispatcher
               (no GUI / GPU / PipeWire / ORT loaded)
                                 │
       ┌──────────────┬──────────┴──────────┬────────────────┐
       │              │                     │                │
     wisp        wisp daemon            wisp hud         wisp stop
  (Settings)      (Engine)             (Mascot)          wisp ptt
       │              │                     │            wisp listen
       │              │                     │            wisp release
       └──────────────┴──────────┬──────────┴────────────────┘
                                 │
                    Unix domain socket (same-UID,
                    typed wisp-protocol, build ID)
                                 │
            ┌────────────────────┼────────────────────┐
            │                    │                    │
  --internal-atspi-worker  --internal-stt-worker  --internal-capture-worker
```

| Invocation | Role |
| --- | --- |
| `wisp` / `wisp app` | Launches the settings GUI, ensures the daemon is running, manages HUD lifecycle. |
| `wisp daemon` | Headless background engine (systemd user service `wispd.service`). |
| `wisp hud` | Transparent, non-focus-stealing mascot overlay with Stop button. |
| `wisp stop` | Synchronous cancellation over the control socket; zero optional library loads. |
| `wisp ptt` / `listen` / `release` / `talk` / `live` | Voice triggers with explicit daemon-side request ownership (disconnecting a hotkey trigger must not accidentally drop accepted work; interactive invocations remain cancellable on disconnect). |
| `wisp doctor` | Structured per-subsystem capability and health probe (consumed by both CLI and GUI). |
| `wisp install --user` | Atomically installs desktop entry, icons, systemd user unit, and embedded compositor bridges (reversible). |
| `wisp --internal-*-worker` | Self-re-executed, crash- and timeout-isolated workers for AT-SPI, STT/VAD, and PipeWire capture. |

### Target Workspace Layout

```text
crates/
  wisp/               Single executable entry point & CLI/role dispatcher
  protocol/           Versioned typed IPC, capabilities, build identity
  engine/             Control loop, providers, fast-path, skills, safety ledger
  desktop/            Capability traits & adapters (niri, gnome, kwin, sway, hyprland)
  capture/            Wayland screencopy / ext-image-copy, portal + lazy PipeWire / DMA-BUF
  input/              Wayland virtual keyboard/pointer, EIS (reis), portal fallback
  accessibility/      Pure-Rust AT-SPI2 worker & fail-closed safety observation
  audio/              Deferred PipeWire audio + pure-Rust PulseAudio protocol fallback
  speech/             Parakeet-TDT INT8 (parakeet-rs + ort load-dynamic), Silero VAD, Whisper, TTS
  ui/                 Shared state, egui settings GUI, renderer-agnostic mascot pose/WGSL HUD
  integration/        Embedded systemd unit, desktop entry, GNOME extension, KWin bridge
  workers/            Self-re-exec worker harnesses & bounded IPC/SHM channels
```

### Target Crate Stack & License Audit

All direct dependencies below are verified compatible with `MIT OR Apache-2.0` (final lockfile must still pass an automated CI license & notice check, including transitive crates and model cards):

| Subsystem | Planned Stack | License | Notes |
| --- | --- | --- | --- |
| Settings GUI | `egui` + `egui-winit` + `egui-wgpu` (`wgpu 30`) + `AccessKit` | `MIT OR Apache-2.0` / `Apache-2.0` | `iced` is runner-up (weaker upstream AccessKit). `gpui` lacks clean Linux custom fragment shader callbacks. **`slint` is excluded** (`GPL-3.0-only` / custom Royalty-Free). |
| Mascot HUD | Direct Wayland (`wlr-layer-shell`) + `wgpu 30` WGSL + `tiny-skia` software fallback | `MIT` / `MIT OR Apache-2.0` / `BSD-3-Clause` | Renders `ui/wisp.frag` (ported to WGSL) only inside the mascot bounding box. **Important:** `wgpu-hal` GLES only advertises `CompositeAlphaMode::Opaque`, so non-Vulkan fallback uses offscreen GLES→`wl_shm` or CPU `tiny-skia` transparent `wl_shm` — never an opaque fullscreen window. |
| D-Bus & Portals | `zbus 5` | `MIT` | Calling ScreenCast/RemoteDesktop directly via `zbus 5` avoids pulling duplicate `zbus 5` (`atspi`) + `zbus 6` (`ashpd 0.14`) stacks. |
| AT-SPI2 | `atspi` + `zbus 5` | `MIT OR Apache-2.0` | Runs in `--internal-atspi-worker`; replaces `context.py` and `python-gobject`. |
| Wayland Protocols | `wayland-client`, `wayland-protocols`, `wayland-protocols-wlr`, `wayland-protocols-misc`, `smithay-client-toolkit`, `xkbcommon-dl` | `MIT` | Use `dlopen` feature on `wayland-backend` / `xkbcommon-dl` to keep `DT_NEEDED` clean. |
| PipeWire (Capture & Audio) | Lazy `dlopen("libpipewire-0.3.so.0")` via `libloading` against pinned PipeWire baseline headers | `ISC` / `MIT` | Avoids hard-linking `libpipewire` (preserving `wisp stop` and Ubuntu 22.04 PipeWire 0.3.48 compatibility). Supports SHM, linear DMA-BUF, and tiled EGL/Vulkan import; prefers ScreenCast v6 `pipewire-serial`. |
| Audio Fallback | `pulseaudio` (pure-Rust protocol client) | `MIT` | Avoids `cpal` on Linux because `cpal` pulls a mandatory ALSA dependency. |
| Remote Input | `reis` (`ConnectToEIS`) + native `wlr` virtual keyboard/pointer | `MIT` | Mutter 48–51 does not yet advertise `ei_text` (KWin Plasma 6.8 does), so keep preflight keymap validation on GNOME. |
| Local STT & VAD | `parakeet-rs` + `ort` (`load-dynamic`) + Silero ONNX | `MIT OR Apache-2.0` (ONNX Runtime: `MIT`) | Reuses Wisp's exact pinned `encoder-model.int8.onnx` and `decoder_joint-model.int8.onnx` weights (CC BY 4.0; Silero: MIT). Completely removes the Python venv. |
| Secret Storage | `secret-service` (Rust crypto backend) | `MIT OR Apache-2.0` | Replaces shelling out to `secret-tool`. |
| Local TTS | Keep external synthesizer option for now | External | `espeak-ng` and current `piper1-gpl` are **GPLv3** — never statically link them. Evaluate permissive ONNX VITS + permissive phonemizer later. |

---

## Compositor Capability Matrix

Replace the binary `Desktop::{Niri, Gnome}` switch in `crates/wispd/src/linux/desktop.rs` with independent probed capabilities (window identity, focus, capture, input, AT-SPI, shortcuts, HUD). Unknown compositors fail closed for desktop automation while keeping settings, diagnostics, and voice/model management working (plus an optional explicit guide-only mode where no input is dispatched).

| Compositor | Window Identity & Focus | Screen Capture | Input Injection | HUD Presentation |
| --- | --- | --- | --- | --- |
| **Niri** | Direct Niri JSON IPC | `ext-image-copy-capture` / `wlr-screencopy` | Native virtual pointer + virtual keyboard (XKB Unicode) | `wlr-layer-shell` |
| **GNOME (48–51+)** | Minimal Shell extension (app-ID + D-Bus/PID registered) | Combined `ScreenCast` + `RemoteDesktop` portal (PipeWire) | Portal EIS (`reis`) / `Notify*` fallback (preflight keymap check) | Extension-assisted overlay (with Mutter 48 capability handshake) |
| **KDE Plasma 6** | Scoped KWin D-Bus script | Combined portal (PipeWire) / `KWin.ScreenShot2` | Portal EIS (`reis`, `ei_text` where advertised) | `wlr-layer-shell` |
| **Sway / Hyprland** | Native IPC (`swaymsg`/socket, `hyprctl`/socket) | `ext-image-copy-capture` / `wlr-screencopy` | Native virtual pointer + virtual keyboard | `wlr-layer-shell` |
| **Unknown** | Unavailable (fail closed) | Blocked for automation | Blocked | In-app status only |

### Known Current Issues to Fix Early in the Migration
- **GNOME 48 HUD API risk:** `gnome/wisp@fr-anz.github.io/extension.js` calls `Meta.Window.set_type(DOCK)`, which is private in Mutter 48 and exported publicly starting in Mutter 49. Add an explicit HUD placement capability check instead of assuming `Snapshot` success implies safe HUD placement.
- **GNOME HUD title spoofing:** `extension.js` currently identifies and excludes the HUD from safety snapshots by title alone (`wisp-cursor`). Switch to a dedicated Wayland app ID (`dev.wisp.Hud`) + D-Bus/PID registration before excluding any window from observations.
- **Stalled lock during `Permit::dispatch`:** Move blocking Wayland roundtrips out from under the engine state mutex so a stalled compositor can never delay `wisp stop`.
- **Two-phase capture privacy (from DeskDive) & per-key focus check (from Cua):** Re-check password-manager/AT-SPI state immediately *after* frame acquisition (zeroizing and discarding the frame on change) and verify focus ownership during text entry.
- **Strict AT-SPI outcomes:** Return `Safe | Sensitive | Incomplete | Unavailable` so traversal budget exhaustion or failed app probes cannot silently pass as `Safe`.

---

## Staged Migration Roadmap

Each stage ships independently, keeps `main` green, and delivers immediate compatibility or reliability value without a big-bang rewrite.

### Stage 1 — Harden Contracts, Safety, and GNOME Extension
- Add regression tests covering: `wisp stop` during capture/inference/input, disconnect cancellation, password-manager & AT-SPI timeout/incomplete failure, portal closure, held-button release, secret redaction, and shader pose stability.
- Fix `extension.js` HUD registration (dedicated `dev.wisp.Hud` + D-Bus/PID tracking) and Mutter 48 capability handshake.
- Move blocking compositor roundtrips outside `Permit::dispatch`'s state lock.
- Add post-capture privacy re-validation (discard & zeroize pixels if workspace/AT-SPI protection changed mid-capture) and per-key focus verification.
- **Exit gate:** Full workspace test suite passes; baseline startup, stop latency, memory, and transcription fixtures recorded.

### Stage 2 — Unify CLI + Daemon Into One Executable & Typed IPC
- Convert `wispd` into a library crate invoked by `wisp daemon`; keep `wispd` as a compatibility alias/symlink during transition.
- Add typed status, capability map, build-ID handshake, and explicit request ownership to `crates/protocol/src/lib.rs` (keeping `Stop` backwards-compatible).
- Move `wisp-app` off CLI subprocess spawning (`crates/wisp-app/src/backend.rs`) and stdout scraping (`crates/wisp-app/src/pages.rs`) onto direct typed IPC over the Unix socket with live watcher updates.
- Add CI ELF/linkage gate (`readelf -d`, `readelf --version-info`, `ldd`) enforcing the 5-library baseline on `wisp`.
- **Exit gate:** Single `wisp` binary runs `wisp daemon`, `wisp stop`, `wisp ptt`, `wisp live`, and `wisp doctor`; no CLI/daemon version drift possible; `wisp stop` runs in a minimal container with zero GUI/audio/capture libraries.

### Stage 3 — Replace Python AT-SPI & D-Bus Helpers (`zbus 5` + `atspi`)
- Implement `wisp --internal-atspi-worker` using `atspi` + `zbus 5` with PID + `/proc` start-time correlation, 1.5 s hard deadline, kill-and-respawn on timeout, and explicit `Safe | Sensitive | Incomplete | Unavailable` outcomes.
- Replace `busctl`/`gdbus` shell-outs in GNOME desktop integration with typed `zbus 5` proxies.
- Run differential tests comparing Rust worker vs `context.py` across password-field, revealed-secret heuristic, editable-field, and unresponsive-app fixtures.
- Remove `crates/wispd/src/engine/drive/context.py` and the `python-gobject` requirement.
- **Exit gate:** 100% parity (and stricter incomplete-scan handling) on accessibility fixtures; zero Python needed on Niri for desktop control.

### Stage 4 — Replace Parakeet Python Virtualenv (`parakeet-rs` + `ort`)
- Implement `wisp --internal-stt-worker` using `parakeet-rs` (CPU INT8, default features off) + `ort` (`load-dynamic`) + Silero VAD ONNX, reading the existing SHA-256-verified model files in `~/.local/share/wisp/models/`.
- Stream bounded PCM directly to the worker instead of writing temporary WAV files; add idle unload and configurable memory/thread caps.
- Ship verified `libonnxruntime` runtime management (pinned SHA-256, private trusted path loaded via `ort::init_from`, atomic install).
- Verify transcript, punctuation, VAD segmentation, latency, and RSS parity against `parakeet.py` on fixed audio fixtures.
- Remove `crates/wispd/src/parakeet.py` and all `parakeet-venv` / `uv` / `pip` setup code.
- **Exit gate:** Zero Python dependency anywhere in Wisp's voice stack; existing downloaded Parakeet models work without re-downloading.

### Stage 5 — Native Media & Portal Capture (Deferred `dlopen` PipeWire)
- Build `crates/capture` and `crates/audio` around a single runtime-loaded `libpipewire-0.3.so.0` table (checked against PipeWire 0.3.48 baseline headers) plus pure-Rust `pulseaudio` fallback for audio.
- Replace `pw-record`, `pw-play`, and `pactl` (preserving stable device property names rather than ephemeral numeric node IDs, plus 16 kHz capture / 24 kHz duplex playback).
- Replace `crates/wispd/src/engine/drive/portal.py` with native `zbus 5` ScreenCast + RemoteDesktop negotiation (segregated rotating restore tokens, `pipewire-serial` node validation, `FrameSlot` renegotiation invalidation, SHM + linear DMA-BUF + tiled EGL/Vulkan import) inside `wisp --internal-capture-worker`.
- **Exit gate:** Zero Python left in the entire repository; GNOME and Niri capture + voice work without `python3`, `gstreamer`, `pw-record`, `pw-play`, or `pactl`.

### Stage 6 — Complete Native Input (`reis` EIS + Virtual Keyboard/Pointer)
- Add `reis` (`ConnectToEIS`) to the GNOME/KDE portal session (strictly respecting the portal rule: never mix `Notify*` and EIS on the same session; replace the session cleanly on fallback).
- Implement capability-negotiated text typing: Wayland virtual keyboard (XKB Unicode) → EIS `ei_text` (where advertised, e.g. Plasma 6.8+) → EIS/portal keymap preflight (reject untypeable text before typing any character).
- Remove the `wtype` subprocess fallback from `crates/wispd/src/engine/drive.rs` (eliminating duplicate-input risk after partial native errors).
- **Exit gate:** Zero `wtype` dependency; verified pointer, drag emergency-release, key combo, and Unicode/ASCII typing parity on Niri and GNOME.

### Stage 7 — Replace Quickshell/Qt Mascot HUD (`wgpu 30` WGSL + Wayland)
- Port `ui/WispAvatar.qml` animation/pose state and `ui/overlay.qml` flight/drag/meter/freeze logic into a renderer-independent Rust `avatar` module.
- Port `ui/wisp.frag` to WGSL, rendering only within the avatar's bounding rect.
- Build `wisp hud` owning its Wayland surface directly: `wlr-layer-shell` (overlay layer, `exclusive_zone = -1`, `keyboard_interactivity = none`, selective `wl_surface.set_input_region` click-through) on Niri/KDE/Sway/Hyprland, and registered extension-assisted overlay on GNOME.
- Implement explicit `Freeze(epoch, seq)` / `Frozen(epoch, seq)` daemon↔HUD handshake for screenshot diffing, plus transparent `wl_shm` software fallback (`tiny-skia`) when Vulkan alpha presentation is unavailable.
- Golden-image compare fixed poses, scales, colors, and software fallback against the existing Quickshell output.
- Remove `ui/overlay.qml`, `ui/WispAvatar.qml`, `ui/wisp.frag.qsb`, and the Quickshell/Qt dependency.
- **Exit gate:** Pixel-stable frozen HUD during comparisons, working Stop button and idle drag, zero redraw CPU while idle, functional transparent software fallback.

### Stage 8 — Replace GTK4/Libadwaita Settings App (`egui 0.38` + `wgpu 30` + `AccessKit`)
- Build the settings & control UI directly inside `wisp` using `egui` + `egui-winit` + `egui-wgpu` (sharing the same WGSL mascot preview callback and typed `wisp-protocol` client).
- Preserve all four surfaces (Control + live streaming status/Stop, Provider & Models, Voice & Audio, Shortcuts & System), `close_mascot` idle-wait lifecycle, and `--smoke-test`.
- Validate keyboard navigation, Orca screen reader via AccessKit, password-field semantics, fractional scaling, IBus/Fcitx5 IME, multilingual text entry, and clipboard handling on Niri and GNOME.
- Remove `crates/wisp-app` and GTK4/Libadwaita dependencies once parity is verified.
- **Exit gate:** `wisp` is a single pure-Rust executable with zero GTK, Qt, or Python dependencies and passes the 5-lib `ldd` gate.

### Stage 9 — Multi-Compositor Expansion, CI Matrix & Cross-Distro Packaging
- Add first-class **KDE Plasma** backend (KWin D-Bus script + portal/EIS + layer-shell HUD), followed by **Hyprland** and **Sway** (native IPC + existing direct Wayland capture/input + layer-shell HUD).
- Add multi-distro CI and compositor E2E matrix (modeled on Cua's Wayland CI):
  - Container build/test on **Ubuntu 22.04** (GLIBC 2.35 floor), **Debian 13**, **Fedora**, and **Arch**.
  - Headless/nested compositor E2E on Niri, Sway, GNOME, and KDE (pure Wayland + XWayland fixtures, background password manager, mid-capture password field, AT-SPI timeout, portal revocation, blocked-inference Stop, software HUD).
  - Automated license/notice audit (`cargo deny` or equivalent) across Rust crates and native assets.
- Publish release artifacts in priority order:
  1. Reproducible **GNU/Linux `x86_64` and `aarch64` tarballs** (GLIBC ≤ 2.35, `wisp install --user`, signed checksums).
  2. Native **Arch AUR (`PKGBUILD`)**, **Fedora COPR (`.rpm`)**, and **Debian/Ubuntu (`.deb`)** packages.
  3. **Nix flake + Home Manager module**.
  4. Optional **AppImage** once portal, PipeWire, and systemd/hotkey ergonomics are validated.
- Update `README.md`, `docs/`, `packaging/`, `Cargo.lock`, and systemd templates in sync with each stage per [`AGENTS.md`](../AGENTS.md).

---

## Release Acceptance Criteria

| Criterion | Target |
| --- | --- |
| Mandatory GUI / audio / capture / inference `DT_NEEDED` libs at startup | `0` (5 baseline ELF libs only) |
| Portable release GLIBC ceiling | `≤ 2.35` (Ubuntu 22.04) |
| Warm `wisp stop` startup + daemon acknowledgement | `< 25 ms` (p95) |
| Cancellation during stalled provider / STT / compositor call | Independent of stalled subsystem |
| Worker crash (AT-SPI, STT, capture, HUD) | `wisp daemon` survives and recovers |
| AT-SPI failure or incomplete traversal | Fail closed (blocks desktop control) |
| Mid-capture privacy state change | Frame zeroized and discarded |
| Duplicate input after transport error | `0` |
| Invalid speech model or ORT runtime SHA-256 | Refused before load |
| Idle HUD CPU / GPU redraws | `0` (event-driven wakeups only) |
| HUD during screenshot comparison | Pixel-identical (`Freeze` / `Frozen`) |
| Unsupported GPU / VM | Functional transparent `wl_shm` software HUD |
| Primary user installation artifact | Single `wisp` binary |

---

## Reference Projects Studied

Architectural patterns evaluated during planning (all reused concepts must respect `MIT OR Apache-2.0` licensing and attribution rules):

- **`trycua/cua`** (MIT) — Lazy `dlopen("libpipewire-0.3.so.0")`, per-key focus verification, Niri `ext-image-copy-capture`, multi-compositor Wayland E2E CI.
- **`lymvista/DeskDive`** (`MIT OR Apache-2.0`) — Single-binary Rust Wayland control, custom layer-shell HUD, two-phase post-capture privacy check with frame zeroization.
- **`agent-sh/computer-use-linux`** (MIT) — Compositor capability registry and structured diagnostics across GNOME, KDE, Niri, Hyprland, and Sway.
- **`walidboulanouar/freefall`** (MIT) — `zbus` portal/AT-SPI, `FrameSlot` renegotiation invalidation, DMA-BUF/EGL fallback, GLIBC ceiling & pinned PipeWire header packaging scripts.
- **`peteonrails/voxtype`** (MIT) — Pure-Rust `ort` Parakeet + independent frontend separation + multi-distro packaging.
- **`OttoOps/opendyv`** (Apache-2.0) — `egui` + `reis` EIS + per-source privacy health/freshness tracking.
- **`omerdeb/skydive-linux`** (Apache-2.0) & **`Valen-Team/open-skydive`** (Apache-2.0) — Secret-field heuristics and explicit guide-only capability degradation.
