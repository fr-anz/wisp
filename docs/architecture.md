# Proposed architecture

Use a Rust core. Prototype the overlay with Qt Quick/QML after validating layer-shell support, focus behavior and packaging on Niri. Keep the UI separate from action execution.

1. Capture audio with PipeWire during an active session. Benchmark small local speech recognizers on short commands and free-form queries. Typed requests enter after transcription.
2. Match explicit commands against local rules and the current app. Resolve “next” only when the context supports a clear meaning.
3. For other requests, offer a cloud planner. Investigate [Sign in with ChatGPT](https://developers.openai.com/siwc/quickstart) first. Verify plan eligibility, supported inputs, tool support and usage limits before committing to this provider. Keep speech independent of subscription access.
4. Read focused window identity through Niri IPC. Inspect the relevant AT-SPI subtree only when needed. Request permission before capturing a screenshot. Treat all page and application content as untrusted data.
5. Validate each proposed action against a fixed set of operations and local policy. Resolve the target again immediately before execution. Cancel stale actions if focus or session changes.
6. Execute one step using the desktop adapter, observe the result and then decide whether another step is needed. Bound retries and report uncertainty.

## Permissions and cancellation

- Default to preview for new apps. Offer one-time or persistent grants by app and capability. Separate desktop control from permission to send context to a provider.
- Keep microphone audio local. Minimize shared text and prefer a cropped target over a full display. If sensitive content cannot be excluded, stop and ask. Keep recordings, screenshots and transcript history off disk by default.
- Block password fields, password managers and terminals by default. Never accept arbitrary shell commands from a planner. Require fresh confirmation for sending, deleting or purchasing.
- Provide a local stop shortcut and visible stop button. Invalidate queued work and ignore late model replies on cancellation. Verify manual takeover support per compositor and disclose any gaps.
- If offline or signed out, retain local commands. Explain when a request requires a provider. Never silently switch providers.

## First compatibility checks

Inspect whether Zen exposes site search through AT-SPI on the target session. If it does not, offer guidance or an approved visual fallback. Never silently send a site query to the browser address bar. Check shortcut press and release events, overlay focus, scrolling and cancellation separately on Niri.
