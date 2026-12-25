#!/usr/bin/env python3
"""Run Wisp's CI suite inside an ephemeral Daytona sandbox.

Usage:
    # Run CI against the current git HEAD (default, used in GitHub Actions):
    DAYTONA_API_KEY=... uv run --python 3.12 --with "daytona[v0-sdk]" python scripts/ci-daytona.py

    # Run CI including uncommitted local changes (excludes target/ and .git/):
    DAYTONA_API_KEY=... uv run --python 3.12 --with "daytona[v0-sdk]" python scripts/ci-daytona.py --dirty

    # Pre-bake a reusable Daytona snapshot from ci/Dockerfile for faster boots:
    DAYTONA_API_KEY=... uv run --python 3.12 --with "daytona[v0-sdk]" python scripts/ci-daytona.py --create-snapshot wisp-ci-trixie

    # Run CI using a pre-baked Daytona snapshot:
    DAYTONA_API_KEY=... DAYTONA_SNAPSHOT=wisp-ci-trixie uv run --python 3.12 --with "daytona[v0-sdk]" python scripts/ci-daytona.py
"""

from __future__ import annotations

import argparse
import io
import os
import subprocess
import tarfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DOCKERFILE_PATH = REPO_ROOT / "ci" / "Dockerfile"
REMOTE_ARCHIVE = "/tmp/wisp-src.tar.gz"
REMOTE_WORKDIR = "/workspace"

CHECKS: dict[str, str] = {
    "fmt": "cargo fmt --all -- --check",
    "clippy": "cargo clippy --workspace --all-targets -- -D warnings",
    "test": "cargo test --locked --workspace",
}


def import_daytona():
    """Import Daytona SDK v0 symbols (for app.daytona.io API keys)."""
    try:
        from daytona import Daytona, DaytonaConfig
        from daytona.v0 import (
            CreateSandboxFromImageParams,
            CreateSandboxFromSnapshotParams,
            CreateSnapshotParams,
            Image,
            Resources,
        )
    except ImportError as exc:
        raise SystemExit(
            'Daytona Python SDK with v0 extra is not installed. Run: pip install "daytona[v0-sdk]"'
        ) from exc

    return (
        Daytona,
        DaytonaConfig,
        Image,
        Resources,
        CreateSandboxFromImageParams,
        CreateSandboxFromSnapshotParams,
        CreateSnapshotParams,
    )


def make_client(Daytona, DaytonaConfig):
    api_key = os.environ.get("DAYTONA_API_KEY", "").strip()
    if not api_key:
        raise SystemExit("DAYTONA_API_KEY is not set.")

    return Daytona(DaytonaConfig(api_key=api_key))


def build_source_archive(dirty: bool) -> bytes:
    """Create a gzipped tarball of the workspace source."""
    if not dirty:
        proc = subprocess.run(
            ["git", "archive", "--format=tar.gz", "HEAD"],
            cwd=REPO_ROOT,
            capture_output=True,
            check=True,
        )
        return proc.stdout

    # Include tracked and untracked non-ignored files from the working tree.
    proc = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=REPO_ROOT,
        capture_output=True,
        check=True,
    )
    rel_paths = [p.decode("utf-8") for p in proc.stdout.split(b"\x00") if p]
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        for rel in rel_paths:
            full = REPO_ROOT / rel
            if full.exists() and not full.is_dir():
                tar.add(full, arcname=rel, recursive=False)
    return buf.getvalue()


def sh_quote(text: str) -> str:
    return "'" + text.replace("'", "'\"'\"'") + "'"


def exec_step(
    sandbox, label: str, command: str, timeout: int, cwd: str = REMOTE_WORKDIR
) -> None:
    """Run a shell command in the sandbox and fail fast on non-zero exit."""
    print(f"\n==> [{label}] {command}", flush=True)
    wrapped = f"bash -euo pipefail -c {sh_quote(command)}"
    response = sandbox.process.exec(wrapped, cwd=cwd, timeout=timeout)
    output = getattr(response, "result", "") or ""
    if output:
        print(output, end="" if output.endswith("\n") else "\n", flush=True)

    if response.exit_code != 0:
        raise SystemExit(f"Step '{label}' failed with exit code {response.exit_code}")


def create_snapshot(args) -> None:
    (
        Daytona,
        DaytonaConfig,
        Image,
        Resources,
        _FromImage,
        _FromSnapshot,
        CreateSnapshotParams,
    ) = import_daytona()

    image = Image.from_dockerfile(DOCKERFILE_PATH)
    resources = Resources(cpu=args.cpu, memory=args.memory, disk=args.disk)

    print(
        f"Creating Daytona snapshot '{args.create_snapshot}' from {DOCKERFILE_PATH.relative_to(REPO_ROOT)}...",
        flush=True,
    )
    params_kwargs: dict = {
        "name": args.create_snapshot,
        "image": image,
        "resources": resources,
    }
    region = (args.region or os.environ.get("DAYTONA_TARGET", "")).strip()
    if region:
        params_kwargs["region_id"] = region

    with make_client(Daytona, DaytonaConfig) as root:
        client = root.v0
        snapshot = client.snapshot.create(
            CreateSnapshotParams(**params_kwargs),
            on_logs=lambda chunk: print(chunk, end="", flush=True),
            timeout=float(args.boot_timeout),
        )
        print(
            f"\nSnapshot '{snapshot.name}' ({snapshot.id}) is ready (state: {snapshot.state})."
        )


def run_ci(args) -> None:
    (
        Daytona,
        DaytonaConfig,
        Image,
        Resources,
        CreateSandboxFromImageParams,
        CreateSandboxFromSnapshotParams,
        _CreateSnapshotParams,
    ) = import_daytona()

    selected = [c.strip() for c in args.checks.split(",") if c.strip()]
    unknown = [c for c in selected if c not in CHECKS]
    if unknown:
        raise SystemExit(
            f"Unknown checks: {', '.join(unknown)}. Valid: {', '.join(CHECKS)}"
        )

    archive = build_source_archive(dirty=args.dirty)
    print(
        f"Packaged {'working tree' if args.dirty else 'HEAD'} ({len(archive) / 1024:.1f} KiB).",
        flush=True,
    )

    snapshot_name = (args.snapshot or os.environ.get("DAYTONA_SNAPSHOT", "")).strip()
    target = (args.region or os.environ.get("DAYTONA_TARGET", "")).strip() or None

    with make_client(Daytona, DaytonaConfig) as root:
        client = root.v0
        if snapshot_name:
            print(
                f"Starting Daytona sandbox from snapshot '{snapshot_name}'...",
                flush=True,
            )
            params = CreateSandboxFromSnapshotParams(
                snapshot=snapshot_name,
                ephemeral=True,
                target=target,
            )
            sandbox = client.create(params, timeout=float(args.boot_timeout))
        else:
            print(
                f"Starting Daytona sandbox from {DOCKERFILE_PATH.relative_to(REPO_ROOT)}...",
                flush=True,
            )
            image = Image.from_dockerfile(DOCKERFILE_PATH)
            resources = Resources(cpu=args.cpu, memory=args.memory, disk=args.disk)
            params = CreateSandboxFromImageParams(
                image=image,
                resources=resources,
                ephemeral=True,
                target=target,
            )
            sandbox = client.create(
                params,
                timeout=float(args.boot_timeout),
                on_snapshot_create_logs=lambda chunk: print(chunk, end="", flush=True),
            )

        print(f"Sandbox ready: {sandbox.id}", flush=True)
        try:
            sandbox.fs.upload_file(archive, REMOTE_ARCHIVE)
            exec_step(
                sandbox,
                "extract",
                (
                    f"mkdir -p {REMOTE_WORKDIR} && "
                    f"find {REMOTE_WORKDIR} -mindepth 1 -maxdepth 1 -exec rm -rf -- {{}} + && "
                    f"tar -xzf {REMOTE_ARCHIVE} -C {REMOTE_WORKDIR} && "
                    f"rm -f {REMOTE_ARCHIVE}"
                ),
                timeout=120,
                cwd="/",
            )
            for name in selected:
                exec_step(sandbox, name, CHECKS[name], timeout=args.step_timeout)
            print("\nAll Daytona CI checks passed.", flush=True)
        finally:
            print(f"\nDeleting sandbox {sandbox.id}...", flush=True)
            client.delete(sandbox)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Run Wisp CI in a Daytona sandbox.")
    parser.add_argument(
        "--snapshot",
        default="",
        help="Pre-baked Daytona snapshot name (defaults to DAYTONA_SNAPSHOT env var).",
    )
    parser.add_argument(
        "--create-snapshot",
        metavar="NAME",
        help="Build and register a reusable Daytona snapshot from ci/Dockerfile, then exit.",
    )
    parser.add_argument(
        "--region",
        default="",
        help="Optional Daytona region/target (defaults to DAYTONA_TARGET env var).",
    )
    parser.add_argument(
        "--dirty",
        action="store_true",
        help="Package uncommitted working-tree files instead of git HEAD.",
    )
    parser.add_argument(
        "--checks",
        default="fmt,clippy,test",
        help="Comma-separated checks to run (default: fmt,clippy,test).",
    )
    parser.add_argument(
        "--cpu", type=int, default=2, help="Sandbox vCPU count (default: 2)."
    )
    parser.add_argument(
        "--memory", type=int, default=4, help="Sandbox RAM in GiB (default: 4)."
    )
    parser.add_argument(
        "--disk", type=int, default=8, help="Sandbox disk in GiB (default: 8)."
    )
    parser.add_argument(
        "--boot-timeout",
        type=int,
        default=600,
        help="Snapshot build / sandbox creation timeout in seconds (default: 600).",
    )
    parser.add_argument(
        "--step-timeout",
        type=int,
        default=1200,
        help="Per-check command timeout in seconds (default: 1200).",
    )
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    if args.create_snapshot:
        create_snapshot(args)
    else:
        run_ci(args)


if __name__ == "__main__":
    main()
