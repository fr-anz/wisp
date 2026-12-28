# Clean-room CI image for Wisp (Rust).
# Used by Daytona sandboxes (scripts/ci-daytona.py) and aligned with the
# GitHub Actions container fallback (.github/workflows/ci.yml).
FROM rust:1-trixie

RUN rustup component add rustfmt clippy

WORKDIR /workspace
