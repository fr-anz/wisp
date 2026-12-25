# Building Wisp

**M4 is underway.** [Set up the local build, models and spoken replies](docs/m4.md). [Choose ChatGPT or a compatible model server](docs/providers.md) for assisted tasks and cropped window questions. [Screen mode](docs/screen.md) reads browser articles and navigates to a sequence of headings. See [voice setup and remaining work](docs/m2.md). See [typed control](docs/m1.md) for setup, supported commands and current limitations. The [M0 report](docs/m0.md) tracks compatibility checks. Live voice sessions and the interactive companion are still planned.

```sh
cargo build --locked --workspace
cargo test --locked --workspace
```

## Components and boundaries

| Component | Responsibility |
|---|---|
| `wispd` | Rust and Tokio user daemon. Own sessions, audio, routing, provider access, policy, execution and verification. |
| `wisp` | Rust CLI. Send requests to the daemon for scripts, Niri bindings and interactive debugging. |
| `wisp-ui` | Qt Quick/QML companion with a thin Qt host. Render daemon events, collect decisions and manage settings. No direct desktop execution or provider credentials. |

Start with Cargo members `crates/wispd`, `crates/wisp` and `crates/protocol`. Keep QML and its host under `ui/`. Put the compositor adapter inside the daemon until a second backend justifies extraction.

Use a user-only Unix socket under `$XDG_RUNTIME_DIR/wisp/`. Verify peer identity, bound message size and version the protocol. Include session and request IDs in messages. Serve stop requests independently of long-running work. Keep non-secret preferences in `$XDG_CONFIG_HOME/wisp/config.toml`. Store provider credentials in the desktop secret service. If unavailable, offer session-only sign-in.

## M0 · Validate the risky assumptions

Use a disposable desktop session, a test browser profile and non-sensitive fixtures. Record versions, reproduction steps, pass or fail and fallback for each probe. Do not assume one compositor's behavior applies to another.

| Probe | Evidence needed | If blocked |
|---|---|---|
| ChatGPT authorization | Review the [open-source sign-in guide](https://developers.openai.com/siwc/token-sharing-open-source/sign-in). With an eligible test account, verify consent, a minimal structured proposal, cancellation and sign-out. Test image input separately. | Keep local mode usable. Mark unavailable provider capabilities explicitly. Never substitute a billed API key. |
| Niri control | Demonstrate shortcut press and release, focus identity, workspace movement, scoped scrolling, stop and manual takeover detection. Record which operations need a portal or other permission. | Disable unsupported operations and expose the reason. Offer toggle or typed input if release events are unavailable. |
| Zen accessibility | Inspect AT-SPI2 on a fixture with a site search field, a second field and a password field. Distinguish browser chrome from page content. Verify focus and result. | Ask for clarification or use an approved visual fallback. Do not type into an uncertain target. |
| QML overlay | Verify Layer Shell integration, transparency, keyboard focus, pointer pass-through, fractional scaling and placement across outputs. | Use a compact explicitly opened panel while investigating overlay support. |
| Speech | Capture via PipeWire. Compare small whisper.cpp models with Silero VAD on short commands, names and corrections. Measure endpoint delay, accuracy, cold load and memory. | Choose a smaller model or adjust endpointing. Preserve typed mode. |
| Capture | Verify portal consent, window selection, cropping and denial. Confirm that unrelated windows and Wisp itself stay out of shared context. | Disable visual sharing if isolation cannot be guaranteed. |

**Exit** — Document a working local path and a capability matrix. Unverified cloud features stay disabled. Local development can continue independently, but the assisted alpha requires a validated provider path.

## M1 · Typed control and safety first

1. Implement the socket protocol, fake desktop adapter and typed preview. Add the real Niri adapter only after the fake passes cancellation and focus-change tests.
2. Implement a finite set of typed actions such as launch app, open directory, scroll, switch tab, move window and control media. Resolve app IDs through installed desktop entries and Downloads through XDG user directories.
3. Route native actions before app-specific shortcuts and AT-SPI controls. Bind requests to a target window and check the target again immediately before dispatch.
4. Enforce preview, one-time grants, persistent grants and revocation in the daemon. Check permissions again after waiting for approval. Label unverifiable results explicitly.

CLI contract through M2

| Command | Behavior |
|---|---|
| `wisp ask --preview "open downloads"` | Show the proposed action without dispatching input |
| `wisp ask "open downloads"` | Submit a typed request through policy |
| `wisp listen` / `wisp release` | Begin push-to-talk capture and submit on release |
| `wisp toggle` | Start or end a live session |
| `wisp stop` | Cancel pending work and end listening, even when already idle |
| `wisp status` | Show session state, supported capabilities and missing permissions |

**Exit** — P3, P4 and P8 pass with typed input. A denied grant, stale target or cancelled request produces zero subsequent desktop input.

## M2 · Voice and companion

- Feed bounded in-memory PipeWire audio into local VAD and transcription workers. Never execute partial transcripts. On release, finalize once. On cancellation, discard buffered samples.
- Build the passive QML overlay first, then the interactive panel. Preserve the original target when opening the panel and revalidate it before execution.
- Bind global activation and stop through the compositor. During live mode, pause dispatch on speech onset. Invalidate superseded work before accepting a correction.
- Add visible mic and sharing indicators, keyboard controls, reduced motion and high contrast. End capture if the UI disappears during live mode.

**Exit** — P1, P2 and P6 pass. Repeat the offline scenario by voice. Test duplicate releases, silence, device removal and cancellation during transcription.

## M3 · Assisted tasks

1. Implement only the provider capabilities verified in M0. Use separate grants for local control, sharing text and sharing images. Filter sensitive fields before building any provider payload.
2. Supply the current goal and the smallest relevant accessible subtree. Use short-lived element references. Request a cropped screenshot only after other targeting fails and consent is granted.
3. Accept one schema-validated action, clarification or completion proposal per turn. Reject unknown operations, stale references and unbounded arguments. Route every action through the same local policy as typed commands.
4. Re-observe after each step. Stop on a failed check, repeated state or exhausted step budget. Require fresh confirmation for consequential effects. Never retry a potentially completed side effect automatically.
5. Tag work with a session generation. On stop or correction, invalidate the generation before cancelling workers. Check it at dispatch and ignore late replies.

**Exit** — P5 and P8 pass against a fake provider and an authorized live test. Cover malformed responses, page text that attempts to redirect the agent, denied capture, expired authorization, network loss and a late reply after stop.

## M4 · Public alpha

- Add first-run capability checks, model download with integrity verification, optional sign-in and a permission manager. Make the local-only path easy to choose.
- Select a local speech output backend and implement P7. Test feedback suppression with speakers, headphones and a disconnected output device.
- Prepare an Arch package. Test install, launch, upgrade and uninstall in a clean environment. Document all runtime dependencies, shortcut setup, permission prompts and known limitations.
- Choose a license before publication. Review model and dependency redistribution terms. Publish tested versions, benchmark results and a short demo using disposable data.

**Exit** — Run all five [release scenarios](PRD.md#release-scenarios), document results and resolve any safety failure before release.

## Verification routine

Run the Rust checks from the repository root.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Keep automated tests independent of a real microphone, desktop and account. Use mock adapters, a delayed fake provider and deterministic session events. Run live integration tests separately in the disposable session. Add QML lint and UI test commands when the Qt host is selected.

For performance runs, record monotonic timestamps for activation, first frame, speech end, transcript finalization, route selection, proposal, dispatch and verification. Measure stop delivery independently. Report successful trials, failures and sample counts. Separate cold and warm runs, local and assisted paths, and time spent waiting for human approval. Record hardware, speech model, compositor version and network conditions. Measure idle CPU and memory across the whole application.
