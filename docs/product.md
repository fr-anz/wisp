# Product decisions

> **Historical plan.** The requirements and scenarios below describe the original design. Offline routing, action previews, per-app grants and confirmation prompts are not available in the current goal workflow.
>
> **Current behavior.** Spoken and typed goals can send full screenshots to the configured provider and execute immediately, including sending or deleting items. Bind `wisp stop` first. It cancels pending work but cannot undo input or recall images. See the [README](../README.md) for setup and the [desktop control guide](drive.md) for safety limits.

Start on Linux with Niri on Wayland. Keep compositor-specific behavior behind adapters so contributors can add other desktops.

## One assistant, two kinds of request

Wisp chooses the route automatically. “Open Downloads” resolves locally. “Find the tab with the recipe and show me the ingredients” needs context and may need a planner. If the target is unclear, ask a short question. For example, “Do you mean the recipe in Zen or the PDF?”

A live session remembers the last verified target so “the second one” can refer to the options just shown. Recheck the options if the window changes. Discard session context when the session ends.

## Interaction

- **Push to talk** is the proposed default. Hold to record and release to submit.
- **Live mode** starts explicitly. Keep a microphone indicator and a stop control visible throughout. Detect speech locally. Pause pending actions when the user starts speaking again.
- **Typed input** offers the same commands without a microphone.
- **Spoken feedback** has off, contextual and always modes. In contextual mode, speak questions and important failures. Keep routine successes visual. Avoid reading private content aloud and prevent assistant speech from triggering commands.

## Companion

Use a translucent surface with an expressive animated core. Keep it visible in a corner while Wisp runs, mostly still and without a label when idle. Expand into a live waveform and transcript when listening. During action, show the intended step and highlight the target without stealing keyboard focus. Expand for approvals, corrections and settings. Offer reduced motion and an opaque high-contrast appearance.

Distinguish listening locally, sharing context with a provider, awaiting permission, acting, paused and complete with text as well as motion. Show completion only when verified.
