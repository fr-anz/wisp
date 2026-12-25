# M8 · Voice and desktop control

Use this experimental mode for tasks that need coordinates, text entry or more than one application. For narrower access, use [screen mode](screen.md), a [single crop or approved buttons](providers.md), or a local command.

## Try a task

Run the matching new client and daemon. Configure a [vision provider](providers.md), bind `wisp stop` to a shortcut and start on a non-sensitive Niri workspace, even an empty one. Start from a shortcut or use the delay to switch away from the terminal.

```sh
wisp --delay 4 "Open Find and type Jupiter in the search field"
```

**Close private content and disable notifications before approving.** Wisp captures the entire output, including panels and overlays. Each upload sends a PNG, goal, recent session memory, task history (including proposed text), workspace window IDs, app IDs, focus, editable state and selected control labels and bounds to the displayed provider. The structured context omits window titles and field values. Both can appear in pixels.

A single quoted goal, `wisp assist "GOAL"` and `wisp assist --drive "GOAL"` all use desktop control. Use `wisp assist --text "GOAL"` for the older text-only review flow. The demo, screen, vision and visual flags retain their existing behavior.

## Speak and redirect

Complete [audio setup](m4.md), then bind `wisp talk` to a non-repeating shortcut. Leave the first client running. It prints the transcript and result. A second invocation or `wisp release` submits early. While a desktop task runs, `wisp talk` cancels further work and starts a new recording. Already delivered input stays in effect. The next task can refer to the interrupted one.

```sh
wisp talk
wisp talk --mode manual
wisp live --mode session
wisp speech contextual
wisp reset
```

Talk and live use the current mode unless overridden. Live waits for spoken feedback and listens again, including after an empty recording. Say “stop”, “cancel”, “exit”, “quit” or “never mind” during capture to end without a model call. Ctrl-C closes the client and cancels its in-flight request. Use `wisp stop` from another terminal or shortcut at any time. A local approval ticket pauses the conversation and ends the loop. Resolve it before restarting live.

PipeWire records mono 16 kHz PCM. Talk detects about 160 ms of speech and finishes after 1.1 seconds of quiet, with an 8-second onset timeout and a 20-second cap. Noise can delay or trigger detection. The original `wisp listen` and `wisp release` pair still has a 15-second limit. Both paths transcribe locally with Whisper and Silero. The daemon prefers `WISP_MODEL`, then an optional user-supplied `ggml-base.en.bin` in the model directory, then managed Tiny English. Install and verify still cover Tiny and Silero only.

Exact local actions such as “pause music” use existing local grants and focus checks. Without a ready vision provider, local commands use the ordinary ticket flow. With vision enabled, other spoken requests can start desktop control, including commands without saved grants. A session grant can allow immediate upload and action. Use `wisp ask` for explicitly local commands.

The daemon retains up to eight recent approved desktop turns in RAM across modes. Each includes a short goal, outcome, summary and action count. The provider receives this context on subsequent uploads. No screenshot or typed step history is stored in the turn list. Suspected credentials are redacted on a best-effort basis. Never dictate or display secrets. `wisp reset` cancels work and clears memory while preserving permissions. Logout and daemon exit also clear memory. Use `wisp revoke session` to remove session consent.

## Choose a permission mode

| Mode | Approval |
| --- | --- |
| `autonomous` (default) | **Allow task** covers capture, repeated uploads and routine desktop actions for one goal. |
| `manual` | Approve capture, inspect each preview and its text before **Share once**, then review every proposed action. |
| `session` | **Allow session** covers all session-mode tasks in this daemon until revoked. Selecting the mode alone grants nothing. |

```sh
wisp mode
wisp mode manual
wisp --delay 4 assist --drive --mode autonomous "Open the Find bar"
wisp mode session
wisp permissions
wisp revoke session
```

A per-run override leaves the default unchanged. Manual and autonomous preferences share `config.toml` with speech settings. The session selection and approval live in memory only. A restart restores the last saved preference. Switching to manual or autonomous, `wisp revoke session` and `wisp revoke all` cancel current work and clear session consent. Revocation leaves session mode selected if it was already selected, so the next session task asks again.

Run `qs -p /usr/share/wisp/overlay.qml` with the matching client on PATH for a click-through border, pointer ripples, drag paths and a live status pill. The overlay hides when idle and preserves the local microphone indicator. Use `wisp watch-control --json` for newline-delimited snapshots with `active`, `mode`, `phase`, `step`, `action`, `points` and a daemon-local increasing `seq`. Coordinates are thousandths of the output from the top left. The action label omits typed payloads. The JSON stream also contains `level` (0–1), `heard` (up to 120 characters) and `reply` (up to 200). The listening waveform reacts to microphone audio. Transcribing and working phases lead to a five-second done or error toast. Transcripts and replies may be visible in screen captures. `wisp watch-mic` still reports only on/off. Check `wisp status` or stream on/off events with `wisp watch-control`. Stay present. Use **Stop** in a dialog, interrupt the client or run `wisp stop` to cancel the current task. Stopping alone preserves session consent. Already dispatched input and uploads cannot be recalled.

## Sensitive actions and recovery

In every mode, inspect **Allow once** carefully. Red rings mark pointer targets. Wisp checks English accessibility labels locally for actions such as sending, deleting, buying, granting access and signing out. It checks click and drag targets against available bounds in image coordinates (0–999). A focused sensitive button or missing bounds on a sensitive control can trigger extra reviews. Return prompts when a consequential label is present. Ordinary searches and URL entry can proceed automatically. Delete, cut, paste, confirmation-like text and suspected secrets also trigger review. A visible AT-SPI password field blocks further uploads and input. Missing, misleading or localized labels and custom controls can defeat detection. Use manual mode when unsure and never enter secrets.

Automatic tasks allow up to 20 attempts and 21 uploads. Wisp waits briefly for the UI to settle and reports rejected proposals and unchanged screens to the model for reassessment. It stops after three unsuccessful attempts or before repeating the same input on the same focused screen. A one-second wait can repeat up to three times. Manual mode allows 12 attempts and 13 uploads and stops on invalid input or an ineffective action. A clarification ends the task. Check any claimed result against the app.

## Scope and limits

- One unrotated Niri output. Use a recent compositor advertising wlr screencopy and virtual pointer. Install wtype, Python, PyGObject, Pycairo, GTK 3 and AT-SPI. Use GIO for launching. The desktop mode uses Wayland directly. The existing window modes use PipeWire.
- Drive accepts arbitrary apps, including terminals and Electron windows. It refuses workspaces with recognized password managers such as Bitwarden, KeePassXC, 1Password and Seahorse. AT-SPI is best effort. Missing or partial trees leave Wisp reliant on pixels. Shell input can execute commands, and Return may submit a form without warning. Keep secrets, private clipboard data and unrelated windows out of reach.
- Pointer actions include move, left, double, right and middle clicks, drags and wheel scrolling by one to five steps. Keyboard input needs a focused window. Single-line text works without an editable accessibility flag. Navigation, F1–F12, editing, clipboard and common browser shortcuts are available.
- Focus uses a window ID from the current workspace. Switch with `workspace N` (1–99). Launch aliases include calculator, files, firefox, zen, brave, spotify, chromium, chrome and terminal. Otherwise use an installed desktop ID or name containing 1–64 ASCII letters, digits, dots, underscores or hyphens. Wisp resolves desktop entries in XDG application directories and passes the file to GIO. Launch verification can be inconclusive when the app reports a different Wayland ID.
- Each task times out after 10 minutes. A new dialog or app after input becomes the next observation. Before dispatch, a workspace or window change or a large image difference discards the proposal. Automatic modes can reobserve twice. Manual mode and checks immediately after confirmation stop on stale input. Wisp cannot lock focus or reliably detect every user movement under Wayland.
- Local sampling targets one frame every 150 ms. One shared in-memory slot holds the newest frame. Work in progress retains its reference image. Wisp sends individual PNGs up to 1200 × 760. It does not send continuous video. Revisited frames in the same focused window are detected by digest, and stale proposals are discarded.

## Implementation references

Studied [Open Skydive’s action vocabulary](https://github.com/Valen-Team/open-skydive/blob/3f4dbd34aea51098aaf75a22dc0d88f8c45a2c00/src/actions.mjs), [capture comparisons](https://github.com/Valen-Team/open-skydive/blob/3f4dbd34aea51098aaf75a22dc0d88f8c45a2c00/desktop/capture.mjs) and [approval policy](https://github.com/Valen-Team/open-skydive/blob/3f4dbd34aea51098aaf75a22dc0d88f8c45a2c00/src/safety-floor.mjs). Wisp uses thousandths of the image with a strict 0–999 range, local validation and an approval overlay. Pixels count as changed when a channel differs by more than 16. A 0.05% difference (0.018% for small text edits), a window transition or changed accessibility data signals a possible effect. Staleness thresholds are 0.2% in manual mode or after confirmation and 3% otherwise.

[Freefall’s frame slot](https://github.com/walidboulanouar/freefall/blob/3e3ff81aa4eb66c88b6e5cfe7e66a194e7bd8209/clients/linux/src/frames.rs), [input modes](https://github.com/walidboulanouar/freefall/blob/3e3ff81aa4eb66c88b6e5cfe7e66a194e7bd8209/clients/linux/src/input.rs) and [planner loop](https://github.com/walidboulanouar/freefall/blob/3e3ff81aa4eb66c88b6e5cfe7e66a194e7bd8209/src/freefall/brain/loop.py) informed the separation of observation, planning and input. The test desktop advertised zero RemoteDesktop portal devices. Wisp binds Niri’s Wayland protocols directly and retains separate narrow window modes. It waits for complete validated proposals before dispatch.

## Regression test

Build the workspace, then run `WISP_DRIVE=1 probes/desktop.sh` on the development machine. This uses nested Niri under Xvfb with a private session bus and temporary home, a loopback Chat Completions fixture, GTK controls and Tesseract English data. The fixture substitutes synthetic PipeWire and Whisper commands on the nested daemon PATH. It checks direct goals, memory reset, voice redirection, early submission and spoken cancellation. It runs Quickshell and verifies both passive layers and the JSON state stream, all permission modes, recovery, sensitive approvals, password blocking, cancellation, actual pointer and keyboard events, launching a second disposable app and returning focus. Test-only approvals are confined to that nested session.
