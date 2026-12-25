# First release plan

> **Historical plan.** The requirements and scenarios below describe the original design. Offline routing, action previews, per-app grants and confirmation prompts are not available in the current goal workflow.
>
> **Current behavior.** Spoken and typed goals can send full screenshots to the configured provider and execute immediately, including sending or deleting items. Bind `wisp stop` first. It cancels pending work but cannot undo input or recall images. See the [README](../README.md) for setup and the [desktop control guide](drive.md) for safety limits.

## 1. Local control

Start with typed previews in a disposable test session. Add Niri actions and per-app permissions, then local speech and the overlay.

- “Open calculator” launches a registered calculator or reports that none is installed.
- “Scroll down” scrolls the focused article without changing focus.
- “Next” selects the next tab in Zen and asks for clarification in ambiguous contexts.
- “Open Downloads” opens the configured downloads directory with networking disabled.
- Measure end of speech to proposal separately from execution and verification. Report median and p95 with hardware and model details.

## 2. Live interaction

- Verify push-to-talk releases the microphone and live mode remains visibly active until stopped.
- Interrupt an action with a correction. Verify no queued step from the original request runs.
- Test contextual speech, mute, keyboard-only operation and reduced motion.

## 3. Assisted tasks

- “Search for pizza ovens” fills the site's search field. If there are two possible fields, ask which one. Verify that the address bar remains untouched.
- Test a multi-step request with a follow-up correction, a denied permission and a network interruption.
- Check that previews produce no desktop input, sensitive fields remain excluded and a late provider response cannot resume a cancelled task.

## Before public release

Choose an open-source license, review speech model redistribution terms, document provider data flow and publish a tested desktop compatibility matrix. Prioritize additional Linux adapters based on contributors and test coverage.
