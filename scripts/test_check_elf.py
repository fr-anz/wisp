"""Exercise the ELF gate without a compiler or a host-specific ELF fixture."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().with_name("check-elf.sh")


class ElfGateTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.binary = self.root / "test binary"
        self.binary.touch()
        self.stub("readelf", """case "$1" in
    -d) echo "$DYNAMIC" ;;
    --version-info) echo "$VERSIONS" ;;
    *) exit 2 ;;
esac""")
        self.stub("ldd", 'echo "$RESOLVED"')
        self.libs = ["libgcc_s.so.1", "libm.so.6", "libc.so.6"]
        self.loader = "ld-linux-x86-64.so.2"
        self.extra = ""
        self.versions = "GLIBC_2.2.5 GLIBC_2.34\nGLIBC_2.9"

    def stub(self, name, body):
        tool = self.root / name
        tool.write_text(f"#!/bin/sh\n{body}\n")
        tool.chmod(0o755)

    def check(self, *args, error=None):
        dynamic = "\n".join(
            f" 0x01 (NEEDED) Shared library: [{lib}]"
            for lib in [*self.libs, self.loader]
        )
        resolved = "\n".join([
            "linux-vdso.so.1 (0x123)",
            *(f" {lib} => /lib/{lib} (0x123)" for lib in self.libs),
            f"/lib/{self.loader} (0x123)",
            self.extra,
        ])
        result = subprocess.run(
            [SCRIPT, *args, self.binary],
            env=dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}",
                     DYNAMIC=dynamic, RESOLVED=resolved, VERSIONS=self.versions),
            capture_output=True, text=True, timeout=5,
        )
        if error is None:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("PASS", result.stdout)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn(error, result.stderr)
        return result.stdout

    def test_baseline_loaders(self):
        for loader in ("ld-linux-x86-64.so.2", "ld-linux-aarch64.so.2"):
            with self.subTest(loader=loader):
                self.loader = loader
                output = self.check()
                self.assertIn(loader, output)
                self.assertIn("ldd: 5/5", output)

    def test_reports_all_unexpected_direct_dependencies(self):
        extras = ["libgtk-4.so.1", "libpipewire-0.3.so.0", "libonnxruntime.so"]
        self.libs.extend(extras)
        self.check(error="unexpected DT_NEEDED: " + " ".join(extras))

    def test_transitive_dependency_even_within_count(self):
        self.libs.pop()
        self.extra = "libssl.so.3 => /lib/libssl.so.3 (0x123)"
        self.check(error="unexpected ldd entry: libssl.so.3")

    def test_unresolved_dependency(self):
        self.extra = "libmissing.so => not found"
        self.check(error="libmissing.so not found")

    def test_count_limit(self):
        self.extra = "linux-gate.so.1 (0x123)"
        self.check(error="6 shared objects")

    def test_numeric_glibc_ceiling(self):
        for version in ("2.34", "2.35", "2.35.0", "2.35.1", "2.38", "3.0"):
            with self.subTest(version=version):
                self.versions = f"GLIBC_2.9 GLIBC_{version}\nGLIBC_2.2.5"
                error = None if version in ("2.34", "2.35", "2.35.0") else "exceeds 2.35"
                output = self.check("--max-glibc", "2.35", error=error)
                self.assertIn(f"Max GLIBC symbol version: {version}\n", output)

    def test_invalid_ceiling(self):
        self.check("--max-glibc", "2.35.1", error="Usage:")

    def test_missing_file(self):
        self.binary.unlink()
        self.check(error="file not found")

    def test_tool_failures(self):
        for tool in ("ldd", "readelf"):
            with self.subTest(tool=tool):
                self.stub(tool, "exit 1")
                self.check(error=f"{tool} failed" if tool == "ldd" else "readelf -d failed")
