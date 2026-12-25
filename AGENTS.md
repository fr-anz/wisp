# Agent and Contributor Guide

Rules for coding agents and contributors working in `fr-anz/wisp`.

## License and Dependencies

- Wisp is dual-licensed under **MIT OR Apache-2.0** (`LICENSE-MIT`, `LICENSE-APACHE`).
- Before adding a new crate dependency or bundling any asset, verify its license is compatible with `MIT OR Apache-2.0`.
- Do not commit secrets, tokens, API keys, or third-party model weights. Speech models are downloaded at runtime with pinned SHA-256 verification.

## Branching, Commits, and Pull Requests

- **One branch per issue or feature.** Branch off `main` with a descriptive prefix:
  - `feat/<short-slug>` — new capability or enhancement
  - `fix/<short-slug>` — bug fix
  - `docs/<short-slug>` — documentation-only updates
  - `chore/<short-slug>` — tooling, CI, packaging, refactors
- Never push feature or bug-fix work directly to `main`; open a Pull Request instead.
- **Keep PRs focused.** Address one issue or cohesive change per PR. Avoid unrelated drive-by refactors.
- **Tag issues explicitly.**
  - Reference the issue in commits when relevant (e.g., `ci, license: add MIT/Apache-2.0 and hybrid Daytona CI (#17)`).
  - Include `Closes #<number>` (or `Refs #<number>` for partial work) in the PR description so GitHub links and tracks the issue automatically.
- **Clear PR descriptions.** State what changed, why, the exact verification commands you ran, and any behavior not tested on a live Niri desktop.

## Local Hooks and Pre-PR Verification

Enable the repo's zero-dependency git hooks once per clone:

```sh
git config core.hooksPath .githooks
```

- **Pre-commit (`.githooks/pre-commit`):** runs `cargo fmt --all -- --check` on staged Rust/Cargo changes (fast).
- **Pre-push (`.githooks/pre-push`):** runs `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings`.

### Mandatory Pre-PR Checklist

Before opening or updating any PR, run all three workspace checks locally and ensure they pass cleanly:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

When `DAYTONA_API_KEY` is configured and you want a clean-room CI verification matching GitHub Actions, you can also run:

```sh
uv run --python 3.12 --with "daytona[v0-sdk]" python scripts/ci-daytona.py --dirty
```

## Code, Tests, and Docs Hygiene

- **Tests required.** Add or update automated tests for every bug fix or behavior change. Keep tests deterministic and independent of a live Niri compositor, microphone, or cloud account.
- **No warnings or sloppy suppressions.** Fix clippy warnings rather than adding `#[allow(...)]` unless there is a clear, documented reason.
- **Keep docs and packaging in sync.** When changing CLI commands, system dependencies, Cargo manifests, or installed files, update `README.md`, `docs/`, `packaging/arch/PKGBUILD`, `packaging/arch/build.sh`, and `Cargo.lock` in the same PR.
- **Safety-critical paths.** Never weaken password-field/password-manager protection, `wisp stop` cancellation, or secret redaction without explicit discussion on the issue.
