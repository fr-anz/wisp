# Desktop control and voice

Use one unrotated Niri output. Run `wisp` or `wisp app` to open settings and start the daemon and HUD. For command-line use, start the daemon with `wisp daemon`. Configure a [multimodal provider](providers.md), install GIO, and bind `wisp stop` to a shortcut. Run `wisp hud` separately for a floating mascot with a clickable **Stop** button.

The HUD uses `wlr-layer-shell` on Niri, KDE Plasma, Sway and Hyprland. HUD support alone does not enable desktop control. On [GNOME](gnome.md), the Shell extension places the overlay.

Before comparing screenshots, the daemon sends `Freeze(epoch, seq)` to the active HUD and waits for a matching `Frozen(epoch, seq)` so mascot animation cannot skew the comparison.

On Niri, Wisp uses pure-Rust Wayland clients for the virtual keyboard (`zwp_virtual_keyboard_v1`, with full Unicode support through XKB) and pointer (`zwlr_virtual_pointer_v1`). On [GNOME](gnome.md), Wisp sends input through the RemoteDesktop portal using EIS, with `Notify*` as a fallback in a new session.

**Goals start capture and execute immediately.** Wisp can send messages, submit forms and delete items without asking. Close private content and disable notifications first. Each model request includes the full output, goal, recent session memory, current task history with the model's own short notes from earlier steps, window and app IDs, window positions, focus, available accessibility context and a bounded list of installed app IDs and display names, including apps that are not open. The [application catalog](providers.md#shared-application-data) refreshes on the next task and excludes known blocked password managers. Gemini Live uses separate context without this catalog. The screenshot can include titles, field values and the overlay. AT-SPI reports control roles, focus, labels and estimated centers when available. Editable fields, entries, combo boxes and spin buttons use generic role names. The worker does not request field values or document text.

```sh
wisp open firefox
wisp --delay 3 "Open Find and type Jupiter"
wisp talk
wisp live
wisp stop
wisp reset
```

## Voice and memory

After [local audio setup](m4.md), press your talk shortcut once and speak. Silence ends recording automatically. Press again during recording to submit early or during execution to interrupt and redirect. For push-to-talk, tap `wisp ptt` once to record and again to submit, or bind `wisp listen` and `wisp release` separately. Local Live waits for feedback and listens again. Say “stop” while listening to exit local Live. Use `wisp stop` or Ctrl-C in either Live mode.

For local voice commands, keep the intended window focused while speaking. If focus changes after recording starts, Wisp asks you to say the command again instead of acting on the newly focused window. Explicit app and workspace switches still work. You can also start recording from Wisp's settings app, then switch to the window you want to control. Typed goals are unchanged.

With Parakeet selected, Wisp streams microphone PCM to a separate Rust worker for local speech detection and transcription. It writes no temporary WAV files and unloads the models when idle. Duplex Live bypasses the worker and streams audio and desktop images to the configured endpoint.

The daemon keeps up to eight recent turns in memory, including short goals, summaries, status and action counts. Reset cancels work and clears memory. Logout and daemon exit also clear it.

## Execution and limits

The model can launch an app by copying an exact installed desktop ID, including spaces or punctuation. These IDs are resolved to installed entries before GIO launches them, never passed to a shell. Unusual IDs are not saved in the workflow cache; its existing stricter app-name rules remain unchanged.

Wisp observes the desktop and can execute a proposal containing one to six actions. Before each action it checks cancellation and the action limit, rechecks the workspace, windows, output and accessibility safety, and validates the action. A changed scene causes reassessment. Between actions, intermediate key, type, submit and move actions defer screenshot capture; Wisp captures after the next other action or the last action in the batch. After `launch` and `focus`, it first waits for the window to finish appearing, for up to 1.2 seconds. A rejected action triggers a fresh observation and ends the batch. The model sees coordinate marks and a ring at the previous click on its copy of the screenshot. A `submit TEXT` action types one line (up to 512 bytes) and presses Return without another observation between typing and Return. Pointer motion can move focus. The model may act on outdated coordinates, so supervise tasks and stop if the target changes unexpectedly.

When you ask Wisp himself to move, `mascot X Y` sets his remembered resting place without moving the mouse or typing; `move X Y` still moves the mouse pointer. The mascot must be on screen, and **Stop** can cancel the move.

On GNOME, `place ID X Y` moves a window through the Shell extension, without the mouse. A maximized window is restored first, and the window is kept fully on screen. After updating Wisp, run `wisp gnome install`, then log out and back in to get it. Until then, and on other desktops, the model is told to drag the window's top bar instead.

The loop allows 25 proposals, four unsuccessful attempts, four plans in a row dropped because the screen changed, and three consecutive waits. The CLI reports the model’s answer or clarification. Verify the result yourself.

Wisp checks for known password managers on the active workspace and visible password fields reported by AT-SPI. The built-in pure-Rust AT-SPI worker uses the desktop accessibility bus (`at-spi2-core`). Run `wisp doctor` to check bus access. Wisp discards the screenshot after an incomplete check and captures a fresh one on retry. If the worker still cannot complete the check after three retries, Wisp stops desktop control. Detection is best effort and can miss secrets. Stop cancels pending input and releases a held drag button. Sent images and delivered input cannot be recalled.

Use `wisp watch-control --json` for activity events, `wisp watch-control` for on/off state and `wisp watch-mic` for microphone activity.

## Measuring speed

`python3 scripts/measure-tasks.py` runs four fixed tasks three times and prints where the time went. It uses your own provider and really controls the desktop, so quit Wisp first and leave the mouse and keyboard alone. Model requests may cost money. Saved workflows are set aside during the run and put back afterwards.

The script starts the daemon with `WISP_PROFILE=1`, which prints one line of timings per model request and one per task to standard error. It also prints a fixed reason when a password check does not finish. Unrecognized worker reasons appear as `Unknown AT-SPI failure`. These lines hold numbers, kinds of action and fixed reasons only, never goals, typed text, window titles or replies.
