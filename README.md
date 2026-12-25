# Wisp

A voice companion for Linux desktops. Say “next tab” for a quick action, or ask for a task and steer it as it works.

**M1 · Typed local control.** [Run the daemon and CLI](docs/m1.md) on Niri. Use previews, per-app approvals and a local stop command. Voice and the companion are planned for M2.

```sh
cargo build --locked --workspace
./target/debug/wispd
```

In a second terminal, run `./target/debug/wisp ask --preview "open downloads"`.

## Planned experience

Hold a shortcut to speak once, or start a live session for follow-ups. A small glass-like companion expands into a waveform and shows the transcript. When Wisp finds a control, it highlights the target before acting. You can interrupt it, correct the target, or switch to typing.

Everyday commands should work offline after a small speech model is installed. More complex tasks can use a cloud planner with permission. No local language model is required.

## Start here

- [M1 usage and tests](docs/m1.md) cover the commands available today.
- [M0 findings](docs/m0.md) document the compatibility probes and open checks.
- [Product requirements](PRD.md) define the v0.1 scope and acceptance criteria.
- [Build plan](build.md) covers technical validation, implementation order and verification.

## Earlier design notes

The PRD and build plan take precedence over these notes.

- [Product and interaction design](docs/product.md)
- [Architecture and privacy](docs/architecture.md)
- [First release and acceptance checks](docs/roadmap.md)

The project is intended for open-source release. Choose a license before publishing.
