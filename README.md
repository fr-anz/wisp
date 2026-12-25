# Wisp

**A voice-and-vision desktop agent for Linux on Wayland, built for Niri.**

Say “Open Firefox and find the Rust book,” then “Jump to the chapter on ownership.” Wisp sees your desktop, launches apps, switches workspaces, clicks, drags and types. Spoken and typed goals use the same controls, with no mode flags or approval popups.

The [Quickshell HUD](ui/overlay.qml) brings Wisp’s glowing flame cursor to the bottom-right corner while you speak. A live mic meter shows what it hears. The flame glides along curved paths, leaves a comet trail, marks clicks with ripples and traces drags. It returns with a brief reply bubble, then disappears. The HUD never takes keyboard focus. Clicks pass through everywhere except the **Stop** button.

> [!WARNING]
> **Experimental. Bind `wisp stop` before your first goal.** Wisp can send messages, submit forms and delete items immediately. Each step can send a full screenshot, your goal, recent history and window metadata and accessibility data to your provider. Close private content, silence notifications and supervise the task.
>
> Wisp blocks known password managers on the active workspace and visible password fields it detects through AT-SPI. Detection can miss secrets. **Stop** cancels pending work and releases a held drag, but cannot undo delivered input or recall sent images.

## Quick start

Use **one unrotated Niri output**. Install Rust with Cargo, GIO and `wtype`. Add Quickshell for the HUD, plus `python-gobject` and `at-spi2-core` for accessibility checks. From the checkout, run these commands in your Niri session.

```sh
cargo build --locked --workspace
export PATH="$PWD/target/debug:$PATH"
wispd &
qs -p ui/overlay.qml &
wisp doctor
```

### Bind Stop and voice shortcuts

Add these lines inside the `binds { … }` block in `~/.config/niri/config.kdl`. Niri needs `wisp` on its own `PATH`. For a source build, replace `"wisp"` with the absolute path to `target/debug/wisp` in each binding.

```kdl
F8 repeat=false { spawn "wisp" "stop"; }
Mod+Space repeat=false { spawn "wisp" "ptt"; }
Mod+Shift+Space repeat=false { spawn "wisp" "talk"; }
```

### Choose a vision provider

**Sign in with ChatGPT.** With no provider file, Wisp uses OpenAI’s [open-source OAuth flow](https://developers.openai.com/siwc/token-sharing-open-source/sign-in). Install `xdg-utils` and grant plan access in your browser. No API key is required. Tokens stay in daemon memory, so sign in again after a restart.

```sh
wisp login --consent
wisp model
```

Use `wisp model SLUG` to select a listed model and `wisp logout` to sign out.

**OpenAI-compatible vision endpoint.** For a local VLM or a hosted model such as SubQ Savant, check that the server supports nonstreaming Chat Completions, system messages, PNG data URLs and strict JSON schema output. Set the full endpoint and model name in `~/.config/wisp/provider.toml`.

```toml
endpoint = "http://127.0.0.1:8080/v1/chat/completions"
model = "your-model-name"
vision = true
keyring = false

# Optional, if supported by the model
# reasoning_effort = "low"
# max_tokens = 512
```

Use HTTPS for remote servers. For bearer keys, enable `keyring` and follow the [Secret Service setup](docs/providers.md). Restart `wispd` after editing the file and check `wisp model`. Wisp never silently switches providers.

### Try a typed goal

```sh
wisp "Open Firefox and find the Rust book"
wisp --delay 3 "Open the first search result"
```

Use `--delay 1` through `--delay 5` to give yourself time to switch windows. Wisp checks the desktop after each action. Verify the result yourself, especially if the target moves.

## Local voice

Install PipeWire’s `pw-record` for capture and `pw-play` for feedback. Choose either recognizer below. Both installers use `curl` and verify downloaded model files against pinned SHA-256 hashes. Audio is transcribed locally. The resulting goal goes to your vision provider.

| Recognizer | Requirements | Install | Verify |
| --- | --- | --- | --- |
| Parakeet-TDT v3 INT8 + Silero VAD | `uv` or Python 3.12/3.13 with venv and pip | `wisp models install-parakeet` | `wisp models verify-parakeet` |
| Whisper Tiny English + Silero VAD | `whisper-cli` on the daemon’s `PATH` | `wisp models install` | `wisp models verify` |

Run `wisp stt` to inspect availability. The default `wisp stt auto` prefers Parakeet when its files and Python runtime pass checks, otherwise it tries Whisper. Pin a recognizer with `wisp stt parakeet` or `wisp stt whisper`. Parakeet keeps a local CPU worker warm between turns.

Run `wisp mic` to list inputs with `pactl`. Select one with `wisp mic SOURCE` or follow the system input with `wisp mic default`. The change takes effect on the next recording without changing the desktop default.

### Choose how to speak

| Command | How it works |
| --- | --- |
| `wisp ptt` | Tap once to record, again to send. Noise and silence never submit a command. Stop or the 30-second timeout discards the recording. |
| `wisp talk` | Speak one command. About 1.1 seconds of quiet ends it, or tap again to send early. |
| `wisp live` | Listen again after each reply. Say “stop” while listening or press Ctrl-C to exit. |

**Redirect mid-task** by triggering `wisp ptt` or `wisp talk` while Wisp is working. The daemon keeps up to eight recent turns in memory for follow-ups. `wisp reset` cancels work and clears that history.

Talk and live use a 90 Hz high-pass filter and an adaptive noise floor. A steady-noise escape ends capture when a quieter fan hum would otherwise hold the mic open. Silero voice activity detection filters speech during recognition.

For separate press and release bindings, use `wisp listen` and `wisp release`. Spoken feedback defaults to off. See the [audio guide](docs/m4.md) for `wisp speech`, local model imports and microphone overrides.

## Development and packaging

```sh
cargo test --workspace
WISP_DRIVE=1 probes/desktop.sh  # Disposable nested Niri session, requires a debug build
packaging/arch/build.sh        # Build the x86-64 Arch package under target/arch/
```

On Arch, run the build script as a regular user with `base-devel` and Cargo installed. The package includes a user service and HUD. Start the packaged overlay with `qs -p /usr/share/wisp/overlay.qml`.

[Desktop control and limits](docs/drive.md) · [Provider configuration](docs/providers.md) · [Audio and Arch setup](docs/m4.md)

*License selection is pending.*
