# Clean-room CI image for Wisp (Rust + GTK 4.14+ / Libadwaita 1.6+).
# Used by Daytona sandboxes (scripts/ci-daytona.py) and aligned with the
# GitHub Actions container fallback (.github/workflows/ci.yml).
FROM rust:1-trixie

RUN apt-get update && apt-get install -y --no-install-recommends \
    libgtk-4-dev \
    libadwaita-1-dev \
    pkg-config \
    ca-certificates \
    git \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add rustfmt clippy

WORKDIR /workspace
