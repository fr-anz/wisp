# Desktop control architecture

The CLI and desktop app submit goals to the Rust daemon, `wispd`. The Quickshell HUD shows activity and offers a Stop button without taking keyboard focus.

## Goal execution

1. Typed goals and transcribed voice requests enter the same desktop control loop. The CLI treats unreserved words such as `find` as goal text. Check the [CLI reference](../README.md) before trying an unfamiliar command.
2. The daemon observes the desktop. On Niri it uses compositor IPC and wlroots protocols. On [GNOME](gnome.md) it uses the RemoteDesktop portal for capture and input, and a Shell extension for windows and workspaces. `linux/desktop.rs` picks the backend. Each request can send a full screenshot, the goal, recent history, window metadata, available AT-SPI context and a bounded list of installed application IDs and names to the [configured provider](providers.md). The app list is read off the async runtime once per task that needs that provider, not per step. Gemini Live builds separate context without the list.
3. The provider proposes a step, asks for clarification or returns an answer. The daemon validates each proposed action, executes it and observes the result. A keyboard target that differs from the focused window goes back to the model for reassessment. Pointer coordinates can become stale.
4. The loop ends on completion, cancellation or a limit on proposals, failures or waits. See [execution limits](drive.md#execution-and-limits).

## Safety and cancellation

Goals execute directly. There are no per-app grants, screenshot previews or confirmation prompts before sending, submitting or deleting. Close private content and silence notifications before starting.

Wisp blocks known password managers on the active workspace and visible password fields detected through AT-SPI. These checks can miss secrets.

Bind `wisp stop` before starting a goal. Stop cancels pending work and releases a held drag. It cannot undo delivered input or recall shared images.
