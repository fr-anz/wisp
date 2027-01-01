# Desktop control architecture

The CLI and desktop app submit goals to the Rust daemon, `wispd`. The Quickshell HUD shows activity and offers a Stop button without taking keyboard focus.

## Goal execution

1. Typed goals and transcribed voice requests enter the same desktop control loop. The CLI treats unreserved words such as `find` as goal text. Check the [CLI reference](../README.md) before trying an unfamiliar command.
2. The daemon observes the desktop. On Niri it uses compositor IPC and wlroots protocols. On [GNOME](gnome.md) it uses the RemoteDesktop portal for capture and input, and a Shell extension for windows and workspaces. `linux/desktop.rs` picks the backend. Each request can send a full screenshot, the goal, recent history, window metadata, available AT-SPI context and a bounded list of installed application IDs and names to the [configured provider](providers.md). The app list is read off the async runtime once per task that needs that provider, not per step. Gemini Live builds separate context without the list.
3. The provider proposes a step, asks for clarification or returns an answer. The daemon validates each proposed action, executes it and observes the result. A keyboard target that differs from the focused window goes back to the model for reassessment. Pointer coordinates can become stale.
4. The loop ends on completion, cancellation or a limit on actions, failures or waits. See [execution limits](drive.md#execution-and-limits).

## Desktop control loop

The normal loop in [`crates/wispd/src/engine/drive/`](../crates/wispd/src/engine/drive/) has four parts connected by bounded queues.

- **Perception** (`perception.rs`) reads windows and AT-SPI context, checks for password managers and password fields, and captures screenshots on demand. It assigns each new observation a monotonically increasing `ScreenVersion` within the task.
- **Planner** (`planner.rs`) calls the configured provider and tags each proposal with the `(TaskId, ScreenVersion)` it used.
- **Executor** (`executor.rs`) validates that pair before acting. Only the executor sends desktop input or changes window focus in this loop. It releases held keys and buttons on Stop. Its interface lets Gemini Live reuse it later.
- **Coordinator** (`coordinator.rs`) manages the task, tracks progress and history, waits for the mascot to land and enforces limits of 25 actions, four failures and three consecutive waits. Stop cancels pending work across the queues.

During a task, perception subscribes to Niri window, focus, workspace and overview events. While the model is thinking, it checks local metadata on those events, or polls every 250 ms on other desktops and after a stream failure. Title, layout and pixel changes alone trigger no accessibility checks or replans. A changed target triggers the workspace guard and an AT-SPI check. A safety failure stops the task. A confirmed target change cancels inference, advances the screen version and prompts one fresh capture for the next plan. Four dropped plans in a row stop the task, and a plan that is used resets the count. The watcher sends no screenshots. The coordinator waits for watching to disarm before execution, and the full synchronous check still runs before input.

The coordinator emits filtered `wisp_protocol::TaskEvent` messages for observers. Raw frames, window snapshots, accessibility trees and raw action arguments (including typed text) stay private to `wispd`; model replies, notes and errors pass through `wisp-protocol`'s privacy filter (which redacts common credential patterns, though ordinary desktop text echoed by the model can still appear).

## Safety and cancellation

Goals execute directly. There are no per-app grants, screenshot previews or confirmation prompts before sending, submitting or deleting. Close private content and silence notifications before starting.

Wisp blocks known password managers on the active workspace and visible password fields detected through AT-SPI. These checks can miss secrets.

Bind `wisp stop` before starting a goal. Stop cancels pending work and releases a held drag. It cannot undo delivered input or recall shared images.
