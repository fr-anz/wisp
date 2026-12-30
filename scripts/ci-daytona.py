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
from contextlib import contextmanager
import inspect
import io
import os
import random
import signal
import subprocess
import sys
import tarfile
import threading
import time
from pathlib import Path
from typing import Callable, TypeVar

REPO_ROOT = Path(__file__).resolve().parent.parent
DOCKERFILE_PATH = REPO_ROOT / "ci" / "Dockerfile"
REMOTE_ARCHIVE = "/tmp/wisp-src.tar.gz"
REMOTE_WORKDIR = "/workspace"

CHECKS: dict[str, str] = {
    "fmt": "cargo fmt --all -- --check",
    "clippy": "cargo clippy --workspace --all-targets -- -D warnings",
    "test": "cargo test --locked --workspace",
    "elf": "cargo build --locked -p wisp && ./scripts/check-elf.sh target/debug/wisp",
}

# Debug info can fill the 8 GiB sandbox, and the linker then dies with a bus error.
# Panics still report their file and line. The trap shows how much disk each check leaves.
CHECK_SETUP = "export CARGO_PROFILE_DEV_DEBUG=0; trap 'df -h . | tail -1' EXIT; "

CAPACITY_ERROR_MARKERS: tuple[str, ...] = (
    "memory limit exceeded",
    "cpu limit exceeded",
    "disk limit exceeded",
    "concurrency limit",
    "quota exceeded",
    "too many requests",
    "rate limit",
    "service unavailable",
    "temporarily unavailable",
    "http 429",
    "status code: 429",
    "http 503",
    "status code: 503",
)

T = TypeVar("T")


class SandboxCancelled(BaseException):
    """Raised on SIGTERM/SIGINT so finally blocks delete active Daytona sandboxes."""

    def __init__(self, signum: int) -> None:
        self.signum = signum
        try:
            name = signal.Signals(signum).name
        except ValueError:
            name = str(signum)
        super().__init__(f"Received signal {name} ({signum})")


def iter_exception_chain(exc: BaseException):
    seen: set[int] = set()
    current: BaseException | None = exc
    while current is not None and id(current) not in seen:
        seen.add(id(current))
        yield current
        current = current.__cause__ or current.__context__


def is_capacity_error(exc: BaseException) -> bool:
    """Return True when Daytona rejects sandbox creation due to transient capacity/quota limits."""
    for item in iter_exception_chain(exc):
        message = str(item).lower()
        if any(marker in message for marker in CAPACITY_ERROR_MARKERS):
            return True
    return False


def supported_lifecycle_kwargs(params_cls, auto_stop_minutes: int = 5) -> dict:
    """Pass auto_stop_interval only when supported by the installed Daytona SDK."""
    fields = getattr(params_cls, "model_fields", None)
    if isinstance(fields, dict):
        if "auto_stop_interval" in fields:
            return {"auto_stop_interval": auto_stop_minutes}
        return {}
    try:
        params = inspect.signature(params_cls).parameters
    except (TypeError, ValueError):
        return {}
    if "auto_stop_interval" in params:
        return {"auto_stop_interval": auto_stop_minutes}
    return {}


@contextmanager
def install_cancel_handlers():
    """Convert SIGTERM/SIGINT into SandboxCancelled so cleanup always runs."""
    if threading.current_thread() is not threading.main_thread():
        yield
        return

    signals = [signal.SIGTERM, signal.SIGINT]
    previous = {sig: signal.getsignal(sig) for sig in signals}

    def handle(signum: int, _frame) -> None:
        raise SandboxCancelled(signum)

    for sig in signals:
        signal.signal(sig, handle)
    try:
        yield
    finally:
        for sig, prev in previous.items():
            signal.signal(sig, prev)


def delete_sandbox(client, sandbox) -> None:
    """Best-effort sandbox deletion shielded from re-entrant cancellation signals."""
    in_main = threading.current_thread() is threading.main_thread()
    previous = {}
    if in_main:
        for sig in (signal.SIGTERM, signal.SIGINT):
            previous[sig] = signal.getsignal(sig)
            signal.signal(sig, signal.SIG_IGN)
    try:
        print(f"\nDeleting sandbox {sandbox.id}...", flush=True)
        client.delete(sandbox)
    except Exception as exc:  # noqa: BLE001 - never mask the original CI failure
        print(
            f"Warning: failed to delete sandbox {sandbox.id}: {exc}",
            file=sys.stderr,
            flush=True,
        )
    finally:
        for sig, prev in previous.items():
            signal.signal(sig, prev)


def create_sandbox_with_retry(
    create_fn: Callable[[], T],
    *,
    wait_timeout: float,
    retry_interval: float = 15.0,
    max_interval: float = 30.0,
    monotonic: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
    jitter: Callable[[], float] = random.random,
) -> T:
    """Limit elapsed time before retries; running attempts count but are not cancelled."""
    start = monotonic()
    interval = max(1.0, float(retry_interval))
    cap = max(interval, float(max_interval))
    attempt = 0

    while True:
        attempt += 1
        try:
            return create_fn()
        except Exception as exc:
            if not is_capacity_error(exc):
                raise
            elapsed = monotonic() - start
            remaining = float(wait_timeout) - elapsed
            if remaining <= 0:
                raise SystemExit(
                    f"Timed out after {elapsed:.0f}s waiting for Daytona capacity: {exc}"
                ) from exc
            jitter_factor = 1.0 + 0.25 * max(0.0, min(1.0, float(jitter())))
            delay = min(remaining, interval * jitter_factor)
            first_line = str(exc).splitlines()[0] if str(exc) else type(exc).__name__
            print(
                f"Daytona capacity limit reached on attempt {attempt} ({first_line}); "
                f"retrying in {delay:.1f}s ({remaining:.0f}s budget left)...",
                flush=True,
            )
            sleep(delay)
            elapsed = monotonic() - start
            if elapsed >= float(wait_timeout):
                raise SystemExit(
                    f"Timed out after {elapsed:.0f}s waiting for Daytona capacity: {exc}"
                ) from exc
            interval = min(cap, interval * 1.5)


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

    with install_cancel_handlers(), make_client(Daytona, DaytonaConfig) as root:
        client = root.v0
        sandbox = None
        try:
            if snapshot_name:
                print(
                    f"Starting Daytona sandbox from snapshot '{snapshot_name}'...",
                    flush=True,
                )
                params = CreateSandboxFromSnapshotParams(
                    snapshot=snapshot_name,
                    ephemeral=True,
                    target=target,
                    **supported_lifecycle_kwargs(CreateSandboxFromSnapshotParams),
                )
                sandbox = create_sandbox_with_retry(
                    lambda: client.create(params, timeout=float(args.boot_timeout)),
                    wait_timeout=float(args.capacity_wait_timeout),
                    retry_interval=float(args.capacity_retry_interval),
                )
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
                    **supported_lifecycle_kwargs(CreateSandboxFromImageParams),
                )
                sandbox = create_sandbox_with_retry(
                    lambda: client.create(
                        params,
                        timeout=float(args.boot_timeout),
                        on_snapshot_create_logs=lambda chunk: print(
                            chunk, end="", flush=True
                        ),
                    ),
                    wait_timeout=float(args.capacity_wait_timeout),
                    retry_interval=float(args.capacity_retry_interval),
                )

            print(f"Sandbox ready: {sandbox.id}", flush=True)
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
                exec_step(
                    sandbox,
                    name,
                    CHECK_SETUP + CHECKS[name],
                    timeout=args.step_timeout,
                )
            print("\nAll Daytona CI checks passed.", flush=True)
        except SandboxCancelled as exc:
            print(f"\n{exc}; aborting CI run.", file=sys.stderr, flush=True)
            raise SystemExit(128 + exc.signum) from None
        finally:
            if sandbox is not None:
                delete_sandbox(client, sandbox)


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
        default="fmt,clippy,test,elf",
        help="Comma-separated checks to run (default: fmt,clippy,test,elf).",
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
    parser.add_argument(
        "--capacity-wait-timeout",
        type=int,
        default=600,
        help=(
            "Elapsed seconds allowed before a capacity retry (default: 600); "
            "running creation attempts count toward the limit but are not cancelled."
        ),
    )
    parser.add_argument(
        "--capacity-retry-interval",
        type=float,
        default=15.0,
        help="Initial retry delay in seconds when Daytona capacity is full (default: 15).",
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
