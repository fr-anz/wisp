"""Deterministic unit tests for scripts/ci-daytona.py."""

from __future__ import annotations

import importlib.util
import os
import signal
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent / "ci-daytona.py"


def load_module():
    spec = importlib.util.spec_from_file_location("ci_daytona", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ci_daytona = load_module()


class CheckSelectionTests(unittest.TestCase):
    def test_default_checks_include_elf_after_tests(self) -> None:
        with mock.patch("sys.argv", ["ci-daytona.py"]):
            checks = ci_daytona.parse_args().checks.split(",")
        self.assertEqual(checks, ["fmt", "clippy", "test", "elf"])
        self.assertEqual(
            ci_daytona.CHECKS["elf"],
            "cargo build --locked -p wisp && ./scripts/check-elf.sh target/debug/wisp",
        )


class CapacityDetectionTests(unittest.TestCase):
    def test_detects_daytona_memory_and_transient_capacity_errors(self) -> None:
        for message in [
            "Failed to create sandbox: Total memory limit exceeded. Maximum allowed: 10GiB.",
            "To increase concurrency limits, upgrade your organization's Tier.",
            "HTTP 429 Too Many Requests",
            "Service Unavailable (status code: 503)",
            "Workspace quota exceeded for organization",
        ]:
            with self.subTest(message=message):
                self.assertTrue(ci_daytona.is_capacity_error(RuntimeError(message)))

    def test_detects_chained_capacity_errors(self) -> None:
        cause = RuntimeError("Total memory limit exceeded. Maximum allowed: 10GiB.")
        outer = RuntimeError("sandbox creation failed")
        outer.__cause__ = cause
        self.assertTrue(ci_daytona.is_capacity_error(outer))

    def test_ignores_auth_and_configuration_errors(self) -> None:
        for message in [
            "Unauthorized (401): invalid API key",
            "Forbidden (403)",
            "Snapshot 'wisp-ci-trixie' not found",
            "Invalid Dockerfile syntax",
        ]:
            with self.subTest(message=message):
                self.assertFalse(ci_daytona.is_capacity_error(RuntimeError(message)))


class RetryBehaviorTests(unittest.TestCase):
    def test_retries_until_capacity_is_available(self) -> None:
        clock = [0.0]
        sleeps: list[float] = []
        attempts = [0]

        def fake_monotonic() -> float:
            return clock[0]

        def fake_sleep(seconds: float) -> None:
            sleeps.append(seconds)
            clock[0] += seconds

        def fake_create() -> str:
            attempts[0] += 1
            if attempts[0] < 3:
                raise RuntimeError(
                    "Failed to create sandbox: Total memory limit exceeded. Maximum allowed: 10GiB."
                )
            return "sandbox-ok"

        result = ci_daytona.create_sandbox_with_retry(
            fake_create,
            wait_timeout=120.0,
            retry_interval=10.0,
            max_interval=20.0,
            monotonic=fake_monotonic,
            sleep=fake_sleep,
            jitter=lambda: 0.0,
        )
        self.assertEqual(result, "sandbox-ok")
        self.assertEqual(attempts[0], 3)
        self.assertEqual(sleeps, [10.0, 15.0])

    def test_no_retry_when_delay_uses_remaining_budget(self) -> None:
        clock = [0.0]
        attempts: list[float] = []

        def fake_sleep(seconds: float) -> None:
            clock[0] += seconds

        def fake_create() -> str:
            attempts.append(clock[0])
            if len(attempts) == 1:
                raise RuntimeError("Total memory limit exceeded. Maximum allowed: 10GiB.")
            clock[0] += 30
            return "sandbox-ok"

        with self.assertRaisesRegex(SystemExit, "Timed out after 5s"):
            ci_daytona.create_sandbox_with_retry(
                fake_create,
                wait_timeout=5.0,
                monotonic=lambda: clock[0],
                sleep=fake_sleep,
                jitter=lambda: 0.0,
            )
        self.assertEqual(attempts, [0.0])

    def test_fails_fast_on_non_capacity_error(self) -> None:
        sleeps: list[float] = []

        def fake_create():
            raise RuntimeError("Snapshot not found")

        with self.assertRaisesRegex(RuntimeError, "Snapshot not found"):
            ci_daytona.create_sandbox_with_retry(
                fake_create,
                wait_timeout=120.0,
                retry_interval=10.0,
                sleep=sleeps.append,
            )
        self.assertEqual(sleeps, [])

    def test_stops_when_capacity_wait_budget_is_exhausted(self) -> None:
        clock = [0.0]
        sleeps: list[float] = []

        def fake_monotonic() -> float:
            return clock[0]

        def fake_sleep(seconds: float) -> None:
            sleeps.append(seconds)
            clock[0] += seconds

        def fake_create():
            raise RuntimeError("Total memory limit exceeded. Maximum allowed: 10GiB.")

        with self.assertRaises(SystemExit) as ctx:
            ci_daytona.create_sandbox_with_retry(
                fake_create,
                wait_timeout=25.0,
                retry_interval=10.0,
                max_interval=20.0,
                monotonic=fake_monotonic,
                sleep=fake_sleep,
                jitter=lambda: 0.0,
            )
        self.assertIn("Timed out", str(ctx.exception))
        self.assertEqual(sleeps, [10.0, 15.0])


class LifecycleAndCancellationTests(unittest.TestCase):
    def test_supported_lifecycle_kwargs_checks_fields_and_signature(self) -> None:
        class WithModelFields:
            model_fields = {"snapshot": object(), "auto_stop_interval": object()}

        class WithoutAutoStop:
            model_fields = {"snapshot": object()}

        class PlainWithParam:
            def __init__(self, snapshot: str, auto_stop_interval: int = 15) -> None:
                pass

        class PlainWithoutParam:
            def __init__(self, snapshot: str) -> None:
                pass

        self.assertEqual(
            ci_daytona.supported_lifecycle_kwargs(WithModelFields, 5),
            {"auto_stop_interval": 5},
        )
        self.assertEqual(ci_daytona.supported_lifecycle_kwargs(WithoutAutoStop, 5), {})
        self.assertEqual(
            ci_daytona.supported_lifecycle_kwargs(PlainWithParam, 5),
            {"auto_stop_interval": 5},
        )
        self.assertEqual(ci_daytona.supported_lifecycle_kwargs(PlainWithoutParam, 5), {})

    def test_sigterm_triggers_sandbox_cleanup_and_signal_exit_code(self) -> None:
        deleted: list[str] = []

        class FakeSandbox:
            id = "sbx-cancel-test"

            class fs:
                @staticmethod
                def upload_file(_archive: bytes, _dest: str) -> None:
                    pass

            class process:
                @staticmethod
                def exec(_cmd: str, cwd: str, timeout: int):
                    os.kill(os.getpid(), signal.SIGTERM)
                    return SimpleNamespace(exit_code=0, result="")

        class FakeV0:
            def create(self, _params, timeout: float):
                return FakeSandbox()

            def delete(self, sandbox) -> None:
                deleted.append(sandbox.id)

        class FakeRoot:
            v0 = FakeV0()

            def __enter__(self):
                return self

            def __exit__(self, *_exc):
                return False

        class FakeSnapshotParams:
            def __init__(self, **kwargs) -> None:
                self.kwargs = kwargs

        args = SimpleNamespace(
            snapshot="wisp-ci-trixie",
            region="",
            dirty=False,
            checks="fmt",
            cpu=2,
            memory=4,
            disk=8,
            boot_timeout=60,
            step_timeout=60,
            capacity_wait_timeout=60,
            capacity_retry_interval=1.0,
        )

        with (
            mock.patch.object(
                ci_daytona,
                "import_daytona",
                return_value=(
                    object,
                    object,
                    object,
                    object,
                    object,
                    FakeSnapshotParams,
                    object,
                ),
            ),
            mock.patch.object(ci_daytona, "make_client", return_value=FakeRoot()),
            mock.patch.object(ci_daytona, "build_source_archive", return_value=b"tar"),
        ):
            with self.assertRaises(SystemExit) as ctx:
                ci_daytona.run_ci(args)

        self.assertEqual(ctx.exception.code, 128 + int(signal.SIGTERM))
        self.assertEqual(deleted, ["sbx-cancel-test"])


if __name__ == "__main__":
    unittest.main()
