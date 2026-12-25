# Model providers and window questions

For full-output capture and reviewed pointer, keyboard and app actions see [desktop control](drive.md).

Wisp keeps desktop control in the daemon. The selected model can return structured proposals. The same local validation, preview and approval rules apply to both backends. Plain typed commands, microphone transcription and local heading navigation work without a provider.

## Choose a backend

With no provider.toml, Wisp uses [ChatGPT sign-in](m3.md). To use a local or hosted Chat Completions server instead, create `$XDG_CONFIG_HOME/wisp/provider.toml` (default `~/.config/wisp/provider.toml`). Replace the example model with the name served by your endpoint.

```toml
endpoint = "http://127.0.0.1:8080/v1/chat/completions"
model = "your-model-name"
vision = false
keyring = false
```

Restart wispd after editing and check `wisp model`. Remove the file and restart to return to ChatGPT. Changing backends ends in-memory sessions. Sign out first to revoke a renewable ChatGPT session. An invalid configuration disables assistance. Wisp never retries using another backend.

Use HTTPS for remote endpoints. Plain HTTP is restricted to literal loopback addresses. URLs cannot contain credentials, query strings or fragments. The adapter does not follow redirects or use environment proxies. The server must support nonstreaming Chat Completions, system messages, strict JSON schema output and a single assistant response. Enable vision only for servers and models supporting PNG data URLs in image_url content. Native vendor protocols require their own adapter.

For a server requiring a bearer key, set `keyring = true` and save the key using Secret Service. Replace the URL with the exact canonical endpoint displayed by Wisp. Enter the secret at the prompt.

```sh
secret-tool store --label="Wisp model provider" application wisp endpoint https://example.org/v1/chat/completions
```

Provider billing, retention and usage limits depend on your endpoint. Wisp does not forward ChatGPT credentials to this backend. To remove a stored key use `secret-tool clear application wisp endpoint URL`. The login and logout commands apply to the ChatGPT backend.

## Ask a visual question

Use [accessible text](screen.md) first. When layout, diagrams or icons matter, use a single window crop.

```sh
wisp assist --vision "What does this diagram show?"
```

1. Select one non-sensitive window in the desktop picker. The helper reads one frame into memory and closes the portal session before review.
2. Drag over the region to share. Check the exact crop, question, model and destination in the dialog. Cancel if it contains sensitive information. Wisp cannot reliably detect private pixels or identify the selected application through every portal.
3. Choose **Share crop once** to send the crop, question and fixed response instructions. The model can answer or ask for clarification. No image response can dispatch desktop actions.

Capture uses the XDG ScreenCast portal, PipeWire, GStreamer and GTK 3. On Arch install python-gobject, gtk3, gst-plugins-base-libs, gst-plugin-pipewire, xdg-desktop-portal and a compatible window-selection backend. The helper supports linear 32-bit RGB layouts and reduces large windows to fit 960 × 580 before cropping. No clipboard writes, recording files or background video uploads. Stop cancels future work but cannot retract a request already sent.

## Run a visual task on Niri

Use this experimental mode with a non-sensitive, stable window. Give Wisp a goal and the exact names of the push buttons it can click. For example, in a disposable quiz with these six choices, run the following and focus the quiz within three seconds.

```sh
wisp --delay 3 assist --visual "Answer the planet quiz and report the score" Mars Jupiter Venus Saturn Earth Mercury
```

1. Wisp pins the focused Niri window and shows a local preview using Niri’s Mutter ScreenCast interface. This mode uses the full window and its own consent dialog. The separate crop command remains read-only.
2. Review the window, destination, goal and buttons. **Share window and run** allows up to five images of this window, including future content, and up to four button clicks in five minutes. Each request includes the goal, allowed labels, previous clicks and one image. Only approve buttons whose effects you understand and trust, even if the model chooses the wrong one. Avoid private content, transactions, destructive controls and untrusted applications.
3. Leave the window focused. Each proposed label must match one unique, visible, enabled AT-SPI push button in the active frame. A label can be used once. Wisp checks the window identity and image again before acting and looks for a changed image afterward. Repeated frames, focus changes, unsupported controls and ambiguous targets stop the task. Animations, hover changes or a blinking cursor can also stop it.
4. The final answer is the model’s reading of the last image. Verify the result yourself. Use `wisp stop` or interrupt the CLI to cancel future work. Sent images and dispatched clicks cannot be recalled.

This requires Niri, PipeWire, the capture libraries above and AT-SPI enabled in the target app. There is no free-form coordinate input, typing, cross-window control or continuous video. An app can change what a button does without changing its label. Wisp cannot guarantee that a button is safe.

## Checks

After building, run `probes/provider.py` for the loopback text adapter and `probes/vision.py` for synthetic frame and crop checks. The latter needs GStreamer's videotestsrc.

On Niri, `probes/visual-local.py` opens a disposable GTK quiz and uses local Tesseract with English data to choose buttons from three actual window captures. It tests the helper without a daemon or provider. With a configured vision-capable daemon, `probes/quiz.sh` opens the same fixture for an interactive provider test. Approve only the quiz preview and leave it focused until it closes. The probe checks the quiz’s own score independently of the model response.

The local OCR fixture passed. A live ChatGPT request returned an action, but the initial end-to-end test stopped on a delayed focus timestamp. The fix has been verified locally. Full live completion still needs verification.
