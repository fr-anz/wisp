<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/lockup-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/brand/lockup.svg" />
    <img alt="Wisp" src="assets/brand/lockup.svg" height="60" />
  </picture>
</h1>

**A voice-and-vision desktop agent for Linux on Wayland, with support for Niri, GNOME, KDE Plasma 6, Hyprland and Sway.**

Say “Open Firefox and find the Rust book,” then “Jump to the chapter on ownership.” Wisp sees your desktop, launches apps, switches workspaces, clicks, drags and types. Spoken and typed goals use the same controls, with no mode flags or approval popups.

Wisp ships as a **single pure-Rust executable**. It provides settings (`wisp` or `wisp app`), the background daemon (`wisp daemon`), the mascot HUD (`wisp hud`), voice and desktop commands, and isolated worker processes. It runs without GTK, Qt or Python.

The built-in Rust HUD (`wisp hud`) is an animated mascot that points at what Wisp clicks. It waits in the bottom-right corner while the daemon runs, and you can drag it somewhere else. Ask Wisp to move himself and he stays there, remembering the spot just like after a drag. It shows microphone activity, pointer movement, clicks, drags and replies. It flies to each target and back home, in at most 700 ms at normal speed, and Wisp clicks when it lands. It never takes keyboard focus. While Wisp works, clicks pass through except on **Stop**; when idle, right-click the mascot for **Close mascot**.

> [!WARNING]
> **Experimental. Bind `wisp stop` before your first goal.** Wisp can send messages, submit forms and delete items immediately. Each step can send a full screenshot, your goal, recent history, window metadata, accessibility data and a bounded list of installed app IDs and names to your provider. Close private content, silence notifications and supervise the task.
>
> Wisp blocks known password managers on the active workspace and visible password fields it detects through AT-SPI. If the AT-SPI worker fails, Wisp stops desktop control. Run `wisp doctor` to check access to the accessibility bus. Detection can miss secrets. **Stop** cancels pending work and releases a held drag, but cannot undo delivered input or recall sent images.

## Desktop integration

Wisp uses native IPC on Niri, Hyprland and Sway, a Shell extension on GNOME and a KWin script on KDE Plasma 6. Unknown compositors fail closed for desktop control. Run `wisp doctor` before your first goal. Live hardware and compositor validation is still in progress.

For a portable installation, put the extracted `wisp` executable in a permanent directory on your PATH, such as `~/.local/bin`. Run `wisp install --user` from your desktop session to install the launcher, icons, systemd user unit and matching compositor bridge. These files reference the executable at its current location. Enable the extension or script in your desktop settings where applicable. Run `wisp uninstall --user` to remove unchanged integration files.

## Quick start

**On GNOME, follow the [GNOME guide](docs/gnome.md) instead.** On Niri, use **one unrotated output**. Install Rust with Cargo, GIO and GNU coreutils. Add `at-spi2-core` for accessibility checks. From the checkout, run these commands in your Niri session.

```sh
cargo build --locked --workspace
export PATH="$PWD/target/debug:$PATH"
wisp daemon &
wisp hud &
wisp doctor
```

In a VM, use `wisp hud --software` to force transparent software rendering. Wisp automatically falls back from `wgpu 30` (WGSL) to `tiny-skia` (Wayland `wl_shm`) when transparent Vulkan rendering is unavailable. With software rendering, the mascot rests while idle instead of repeating its idle gesture.

### Bind Stop and voice shortcuts

Add these lines inside the `binds { … }` block in `~/.config/niri/config.kdl`. Niri needs `wisp` on its own `PATH`. For a source build, replace `"wisp"` with the absolute path to `target/debug/wisp` in each binding.

```kdl
F8 repeat=false { spawn "wisp" "stop"; }
Mod+Space repeat=false { spawn "wisp" "ptt"; }
Mod+Shift+Space repeat=false { spawn "wisp" "talk"; }
```

### Open the desktop app

Launch **Wisp** from the desktop launcher after installation, or run `wisp` or `wisp app`. Opening it starts the daemon and the mascot if they aren’t running. By default the mascot stays when the app closes; turn off **Keep mascot when the app closes** on the Control tab to close it after any current task ends. To close the mascot without the app, right-click it while idle and click **Close mascot**. The daemon keeps running, so shortcuts still work. The settings window has four tabs.

- **Control** shows live status, runs typed goals and offers **Start Live**, **Push-to-Talk** and **Stop**. Start or restart the daemon, launch or reload the HUD and pick the mascot color here. Turn off **Animate mascot movement** to make the mascot jump straight to each place, or set **Movement speed** from 50% (slower) to 200% (faster). Your speed is kept while animation is off. Slower flights make Wisp wait longer before each click.
- **Provider & Models** starts ChatGPT browser sign-in with one click. Choose SubQ AI, OpenAI API, OpenRouter, Local (Ollama or LM Studio) or Custom for compatible endpoints. Refresh the live model picker or enter a model, then set thinking effort.
- **Voice & Audio** selects the microphone, local recognizer and spoken feedback. Turn on **Show what Wisp heard** to see each local voice command in its own bubble before Wisp acts, so you can press **Stop** if it misheard. The bubble stays for 6 to 14 seconds, depending on length, and hides for a moment while Wisp takes a screenshot. It is off by default and does not cover Gemini Live.
- **Shortcuts & System** provides Niri bindings to copy and an option to start the daemon at login via the installed user service.

If an older daemon is still running after an update, the app offers **Restart**. Restarting stops any running task and may require signing in to ChatGPT again. If you started the daemon in a terminal, stop it there first, then start it again from the app.

**Test Connection** checks the model catalog without sending screenshots. **Save & Apply** reloads the provider and cancels active work. Wisp’s pure-Rust Secret Service client stores API keys in GNOME Keyring or another compatible keyring over D-Bus.

### Choose a vision provider from the CLI

**Sign in with ChatGPT.** With no provider file, Wisp uses OpenAI’s [open-source OAuth flow](https://developers.openai.com/siwc/token-sharing-open-source/sign-in). Install `xdg-utils` and grant plan access in your browser. No API key is required. Wisp saves the refresh token, client ID, account subject and plan-use consent in your system Secret Service keyring (for example GNOME Keyring), so sign-in survives daemon restarts and reboots. Access tokens stay in daemon memory; no tokens are written to files. Without a working keyring, sign-in remains session only, as shown in the login result and `wisp status`.

```sh
wisp login --consent
wisp model
```

Use `wisp model SLUG` to select a listed model and `wisp logout` to delete the saved sign-in before attempting remote revocation, even when offline. If deletion fails, Wisp reports that the token may still be stored; unlock the keyring and retry. You can also remove the **Wisp ChatGPT sign-in** item (`application=wisp`, `session=chatgpt`) in your keyring manager after stopping the daemon, so an active session cannot save it again. Wisp remembers the model after a restart. Until you choose one, it uses the first model OpenAI lists for your account.

**OpenAI-compatible vision endpoint.** Set the full Chat Completions URL and model in `~/.config/wisp/provider.toml`, enable vision and run `wisp reload-provider`. See [provider configuration](docs/providers.md) for a local example, protocol requirements and key storage.

### Try a typed goal

```sh
wisp "Open Firefox and find the Rust book"
wisp --delay 3 "Open the first search result"
```

Use `--delay 1` through `--delay 5` to give yourself time to switch windows. Wisp checks the desktop after each action. Verify the result yourself, especially if the target moves.

Wisp uses area averaging to downscale screenshots. Coordinate marks and a ring at the last click help the model aim. AT-SPI supplies control centers where available, including entries, lists and tree items. The model can use `submit TEXT` to type one line and press Return in one step. Compatible providers reuse HTTP connections across requests.

## CLI reference

| Command | Purpose |
| --- | --- |
| `wisp`, `wisp app`, `wisp setup`, `wisp settings` | Open the desktop app. |
| `wisp daemon` | Start the daemon. The Arch package also provides `wispd` as a compatibility alias. |
| `wisp hud [--software]` | Start the mascot overlay. Use `--software` to render on the CPU. |
| `wisp model [SLUG]` | List models or select one. |
| `wisp effort [default\|low\|medium\|high\|max\|xhigh]` | Show or set reasoning effort. |
| `wisp reload-provider` | Reload provider settings and clear task history. |
| `wisp mic [SOURCE]` | List inputs or select a source. Use `default` for the system input. |
| `wisp stt [auto\|parakeet\|whisper]` | Inspect or select the local recognizer. |
| `wisp gnome install`, `wisp gnome uninstall` | Set up or remove the GNOME Shell extension and the F8 stop shortcut. |
| `wisp color [RRGGBB\|default]` | Show or set the mascot color, such as `wisp color ff8a3d`. The HUD updates right away. |
| `wisp stop` | Cancel recording, live listening or the current task. |
| `wisp status`, `wisp doctor` | Show daemon state or diagnose missing dependencies. |

## Voice and Live

Wisp loads PipeWire’s `libpipewire-0.3.so.0` on demand for microphone discovery, recording and playback. If PipeWire is unavailable, a pure-Rust client connects to a PulseAudio-compatible server.

For local transcription, choose either recognizer below. Both installers use `curl` and verify downloaded model files against pinned SHA-256 hashes. **Gemini Live duplex streams audio and desktop images instead of using a local recognizer.**

| Recognizer | Requirements | Install | Verify |
| --- | --- | --- | --- |
| Parakeet-TDT v3 INT8 + Silero VAD | `tar` for ONNX Runtime 1.23.2 (installed automatically) | `wisp models install-parakeet` | `wisp models verify-parakeet` |
| Whisper Tiny English + Silero VAD | `whisper-cli` on the daemon’s `PATH` | `wisp models install` | `wisp models verify` |

Run `wisp stt` to inspect availability. The default `wisp stt auto` prefers Parakeet when its models and ONNX Runtime pass verification. Otherwise it tries Whisper. Pin a recognizer with `wisp stt parakeet` or `wisp stt whisper`.

**Upgrading Parakeet?** Rerun `wisp models install-parakeet` to install the SHA-256-verified runtime. Wisp reuses verified models without downloading them again. The crash-isolated Rust worker streams PCM directly for transcription and unloads automatically when idle.

Run `wisp mic` to list inputs by stable name. Select one with `wisp mic SOURCE` or follow the system input with `wisp mic default`. The change takes effect on the next recording without changing the desktop default.

### Choose how to speak

| Command | How it works |
| --- | --- |
| `wisp ptt` | Tap once to record, again to send. Noise and silence never submit a command. Stop or the 30-second timeout discards the recording. |
| `wisp talk` | Speak one command. About 0.8 seconds of quiet ends it, or tap again to send early. |
| `wisp live` | Select duplex when `$XDG_CONFIG_HOME/wisp/live.toml` exists (default `~/.config/wisp/live.toml`), otherwise local. The app’s **Start Live** shows the mode and sharing details before starting. |
| `wisp live --local` | Transcribe on-device and listen again after each reply. Desktop tasks can still send text and screenshots to the vision provider. Say “stop” while listening, press Stop, run `wisp stop` or press Ctrl-C. |
| `wisp live --duplex` | Stream microphone audio and desktop images to the configured endpoint (default `wss://generativelanguage.googleapis.com`). Press Stop, run `wisp stop` or press Ctrl-C. Spoken “stop” is not a local cancel command in this mode. |

**Redirect mid-task** by triggering `wisp ptt` or `wisp talk` while Wisp is working. The daemon keeps up to eight recent turns in memory for follow-ups. `wisp reset` cancels work and clears that history.

Talk and local Live use a 90 Hz high-pass filter and an adaptive noise floor. A steady-noise escape ends capture when a quieter fan hum would otherwise hold the mic open. Silero voice activity detection filters speech during recognition.

For separate press and release bindings, use `wisp listen` and `wisp release`. Spoken feedback defaults to off. See the [audio guide](docs/m4.md) for `wisp speech`, local model imports and microphone overrides.

## Development and packaging

```sh
git config core.hooksPath .githooks  # Enable pre-commit (fmt) and pre-push (fmt + clippy) hooks
cargo test --locked --workspace
WISP_DRIVE=1 probes/desktop.sh       # Disposable nested Niri session, requires a debug build
packaging/arch/build.sh              # Build the x86-64 Arch package under target/arch/
```

The workspace tests use `syn` to audit fixed error literals in the daemon, capture and protocol sources against the privacy filter. Keep those source trees together when running tests from a package archive.

On Arch, run the build script as a regular user with `base-devel` and Cargo installed. The package requires `coreutils`, `gcc-libs` and `glibc`. It installs one executable, `wisp`, with compatibility symlinks for `wispd`, `wisp-setup` and `wisp-app`. It also includes the desktop entry, icons, GNOME Shell extension, documentation and `wispd.service` user unit.

### Other distributions

Use a current stable Rust toolchain, a C/C++ build toolchain, GNU tar, gzip, binutils and Python 3 for release builds. Python runs the build-time license audit.

- **Portable Linux** — Run `scripts/build-release-tarball.sh --enforce-glibc-2.35` on Ubuntu 22.04 for the host architecture. Omit the flag to report the highest GLIBC symbol version without imposing a ceiling. From `target/dist/`, run `sha256sum -c *.sha256` before extracting. Archive timestamps default to zero and respect `SOURCE_DATE_EPOCH`.
- **Debian/Ubuntu** — Run `packaging/debian/build-deb.sh` with dpkg installed on a GLIBC 2.35 build host. Install the resulting package with `sudo apt install ./target/dist/wisp_*.deb`.
- **Nix** — Run `nix build .#`. For Home Manager, add Wisp as a flake input named `wisp`, import `inputs.wisp.homeManagerModules.default` and set `services.wisp.enable = true;`. Set `services.wisp.enableHud = true;` to start the HUD with your graphical session. Override `services.wisp.package` to select another build.
- **Fedora/COPR** — Use [wisp.spec](packaging/fedora/wisp.spec) with the matching source archive and an offline vendor archive. In a clean checkout at the release tag, prepare the second source with the following commands, then supply both archives to the RPM build.

```sh
mkdir -p target/rpm/.cargo
cargo vendor --locked target/rpm/vendor > target/rpm/.cargo/config.toml
sed -i 's|target/rpm/vendor|vendor|g' target/rpm/.cargo/config.toml
python3 scripts/check-licenses.py --notices target/rpm/THIRD-PARTY-NOTICES
tar -C target/rpm -czf wisp-vendor-0.1.0.tar.gz vendor .cargo THIRD-PARTY-NOTICES
```

### Continuous integration

Every PR checks locked SPDX expressions and required notices with `python3 scripts/check-licenses.py`. The audit permits the additional JPEG and font terms only for the reviewed versions of `jpeg-encoder` and `epaint_default_fonts`. Main pushes, `v*` tags and manual runs also build and smoke-test on Ubuntu 22.04, Debian trixie, Fedora 41 and Arch Linux.

CI runs `cargo fmt`, `cargo clippy`, and `cargo test --locked --workspace` automatically on pushes and pull requests via [GitHub Actions](.github/workflows/ci.yml) — executing inside a [Daytona](https://daytona.io) sandbox when `DAYTONA_API_KEY` is configured and falling back to a `rust:1-trixie` container job on fork PRs. You can also run the Daytona CI script locally with `uv run --python 3.12 --with "daytona[v0-sdk]" python scripts/ci-daytona.py`.

[Desktop control and limits](docs/drive.md) · [Provider configuration](docs/providers.md) · [Audio and Arch setup](docs/m4.md) · [Brand guidelines](BRANDING.md)

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in Wisp by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

Optional local speech models are downloaded on demand at runtime by `wisp models install*` and are not redistributed with Wisp: Whisper Tiny (`MIT`), Silero VAD (`MIT`), and NVIDIA Parakeet-TDT v3 (`CC-BY-4.0`).

The bundled brand wordmark font [Lilita One Regular](assets/brand/fonts/LilitaOne-Regular.ttf) is licensed under the [SIL Open Font License, Version 1.1](assets/brand/fonts/OFL.txt).
