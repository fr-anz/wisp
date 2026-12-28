# Wisp · Product requirements

> **Historical plan.** The requirements and scenarios below describe the original design. Offline routing, action previews, per-app grants and confirmation prompts are not available in the current goal workflow.
>
> **Current behavior.** Spoken and typed goals can send full screenshots to the configured provider and execute immediately, including sending or deleting items. Bind `wisp stop` first. It cancels pending work but cannot undo input or recall images. See the [README](README.md) for setup and the [desktop control guide](docs/drive.md) for safety limits.

**v0.1 public alpha · Planned · Linux, starting with Niri on Wayland**

Wisp lets people control their Linux desktop by speaking or typing. A person reading an article can say “scroll down” without leaving the page. They can also ask Wisp to find a repository, watch it work and say “actually, the second one” before it opens the wrong result.

The alpha succeeds when both interactions work in the same session, the user can stop either one immediately, and everyday commands still work offline.

## Audience and scope

The first users are Linux desktop users who want hands-free navigation and keyboard users who want to delegate a short task without switching to a chat window. The first supported setup is Niri on CachyOS or Arch Linux with Zen Browser. Publish the exact versions tested.

Wisp is open source. Basic control requires no account, cloud service or local language model. Voice requires a small local speech model. Assisted tasks require connectivity and an authorized provider. ChatGPT subscription sign-in is the preferred integration pending validation.

## Interaction requirements

| ID | Experience | Acceptance criteria |
|---|---|---|
| P1 | Push to talk, default | Hold to capture, release to submit once. Show when the mic is active and release it on cancellation or key release. |
| P2 | Live session | Explicitly toggle listening. Show a persistent mic indicator and stop control. New speech pauses pending actions. A correction replaces the old request. End the session to release the mic and clear context. |
| P3 | Typed request | Submit from the companion or CLI with microphone access denied. Use the same routing, permissions and cancellation as voice. |
| P4 | Local actions | Launch installed apps, open Downloads, scroll, navigate tabs, move windows between workspaces and control media. Ambiguous requests prompt for clarification. Unsupported actions explain what is missing. |
| P5 | Assisted tasks | Use the minimum approved context to propose one step at a time. Verify each result before continuing. Resolve follow-ups against current options. Stop on ambiguity, lost permission or a failed check. |
| P6 | Companion | Show the transcript, intended action, target app, sharing status and stop control. Keep the target focused during passive feedback. Distinguish verified completion from an unverified attempt. |
| P7 | Spoken replies | Offer off, contextual and always. Contextual mode speaks questions and important failures. Never read sensitive fields or treat Wisp's own speech as a command. |
| P8 | User control | Preview first for each new app. Support allow once, always allow and revoke per capability. Stop locally even during transcription, approval or a stalled cloud call. |

## How Wisp chooses an action

Prefer a native desktop operation, then a known shortcut scoped to the focused app, then an accessible control. Use AI when the task needs interpretation or several steps. Share a screenshot only if accessible context is insufficient and the user approves capture and disclosure. Ask a question when a target is ambiguous.

For example, “search for pizza ovens” on a shopping site should fill the site's search field. If Wisp sees two plausible fields, it asks which one. If neither can be identified safely, it stops. It must never substitute the browser address bar.

## Companion design

The mint Wisp mascot points at its target beside an opaque status label. Its pose and face convey state. See [BRANDING.md](BRANDING.md). Labels carry the same information for people who disable motion or cannot distinguish the colors.

| State | What the user sees |
|---|---|
| Idle | Hidden by default, with an optional quiet orb |
| Listening | Waveform, live transcript and microphone indicator |
| Planning | Current goal and a clear local or cloud indicator |
| Acting | Short action label and a highlight when the target can be located |
| Waiting | Expanded question or approval with target, effect and cancel option |
| Paused | Frozen movement and a reason, with resume or stop |
| Finished | Brief verified result, or an explanation of what could not be verified |

Support keyboard navigation, reduced motion and an opaque high-contrast appearance. Only explicit interaction with the panel should move keyboard focus to Wisp.

## Privacy and safety

- Keep audio local. Store no recordings, transcripts or screenshots on disk by default. Keep follow-up context in memory for the session.
- Separate permission to control an app from permission to share its content. Show the provider and data to be shared before consent. Never silently switch providers.
- Block terminals, password managers and sensitive fields by default. Skip capture when sensitive content cannot be excluded. Treat instructions found on screen as untrusted content.
- Require fresh confirmation for sending, deleting or buying. Decline unsupported actions. Never run model-generated shell commands.
- Pause on detected manual takeover. Document compositor limits. Stop cancels future input and discards late responses. It cannot undo an action already delivered.
- If signed out, offline or rate-limited, explain why an assisted request stopped and keep local commands available.

## Release scenarios

1. **Offline control.** With networking disabled and speech assets installed, open Downloads, launch an installed calculator and move its window to workspace two. Verify each result without a provider call.
2. **Browser navigation.** In Zen, scroll an article, switch tabs with “next” and fill a site's search field. Repeat with two fields and verify clarification before typing.
3. **Steering.** In a live session, ask Wisp to find a repository. Change the selection while a step is pending. Only the corrected target may open.
4. **Revocation.** Deny sharing, change focus during approval and stop during a delayed response. No stale action or unauthorized disclosure may occur.
5. **Accessible fallback.** With microphone access denied, use the keyboard to preview, approve and cancel. Repeat with reduced motion and speech disabled.

## Performance goals

These are targets for a warm session, not measured results. Report median and p95 separately for local and assisted tasks. Track recognition and task success alongside speed.

| Measurement | Target |
|---|---:|
| Activation to first visible frame | <100 ms |
| Final transcript to local route selection | <10 ms |
| End of speech to first local dispatch | <500 ms |
| End of speech to first cloud-assisted dispatch | <2 s |
| Local stop signal to blocked dispatch | <100 ms |
| Idle CPU, no active session | <1% of one core |
| Idle memory, speech model unloaded | <100 MiB |

## Outside v0.1

Wake words, long-term memory, local LLMs, additional providers, plugins, MCP, custom themes and other desktop backends are deferred. The first release does not require continuous screen streaming.

See the [build plan](build.md) for technical decisions, validation gates and release evidence.
