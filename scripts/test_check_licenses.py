"""Black-box policy and packaging tests without Cargo downloads or a desktop."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


class LicenseTests(unittest.TestCase):
    def audit(self, *licenses):
        packages = [dict(name=f"crate-{i}", version="1", license=value)
                    for i, value in enumerate(licenses)]
        with tempfile.TemporaryDirectory() as directory:
            metadata = Path(directory) / "metadata.json"
            metadata.write_text(json.dumps({"packages": packages}))
            return subprocess.run(
                [sys.executable, ROOT / "scripts/check-licenses.py", "--metadata-file", metadata],
                capture_output=True, text=True,
            )

    def test_alternatives(self):
        result = self.audit("MIT OR Apache-2.0 OR LGPL-2.1-or-later",
                            "Apache-2.0 OR GPL-2.0-only", "Apache-2.0 OR BSL-1.0",
                            "MIT/Apache-2.0", "Apache-2.0 WITH LLVM-exception",
                            "MIT OR GPL-2.0-only AND MPL-2.0",
                            "(MIT OR MPL-2.0) AND (ISC OR GPL-3.0-only)")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_required_notice(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            package = dict(name="jpeg-encoder", version="0.7.1",
                           license="(MIT OR Apache-2.0) AND IJG",
                           manifest_path=str(root / "Cargo.toml"))
            metadata = root / "metadata.json"
            metadata.write_text(json.dumps({"packages": [package]}))
            command = [sys.executable, ROOT / "scripts/check-licenses.py", "--metadata-file", metadata]
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("missing notice LICENSE-IJG", result.stderr)
            (root / "LICENSE-IJG").write_text("fixture notice")
            subprocess.run(command, check=True)

    def test_rejections(self):
        rejected = [None, "", "  ", "GPL-2.0-only", "LGPL-2.1-or-later", "AGPL-3.0-only",
                    "SSPL-1.0", "MPL-2.0", "OpenSSL", "MIT AND GPL-3.0-only",
                    "(MIT OR Apache-2.0) AND MPL-2.0", "MIT WITH LLVM-exception",
                    "MIT OR", "(MIT", "MIT Apache-2.0", "MIT OR (ISC AND)",
                    "(MIT OR Apache-2.0) AND IJG"]
        result = self.audit(*rejected)
        self.assertNotEqual(result.returncode, 0)
        for i in range(len(rejected)):
            self.assertIn(f"crate-{i} ", result.stderr)
        self.assertIn("<missing>", result.stderr)


class PackageTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for directory in ("scripts", "packaging/debian", "crates/wisp"):
            (self.root / directory).mkdir(parents=True)
        for path in ("scripts/build-release-tarball.sh", "scripts/check-licenses.py",
                     "packaging/debian/build-deb.sh", "crates/wisp/Cargo.toml",
                     "LICENSE-MIT", "LICENSE-APACHE", "README.md"):
            shutil.copy(ROOT / path, self.root / path)
        for path in ("assets", "kwin", "gnome", "packaging/arch"):
            (self.root / path).symlink_to(ROOT / path)
        self.env = dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}",
                        CARGO_TARGET_DIR=str(self.root / "target"), SOURCE_DATE_EPOCH="100")
        self.stub("cargo", """if [ "$1" = metadata ]; then
    echo '{"packages":[{"name":"fixture","version":"1","license":"MIT","manifest_path":"crates/wisp/Cargo.toml"}]}'
else
    test "$*" = 'build --release --locked -p wisp'
    mkdir -p target/release
    echo fixture > target/release/wisp
fi""")
        self.stub("scripts/check-elf.sh", 'echo "$*" > gate; exit "${GATE_EXIT:-0}"')

    def stub(self, name, body):
        path = self.root / name
        path.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
        path.chmod(0o755)

    def test_tarball(self):
        script = self.root / "scripts/build-release-tarball.sh"
        subprocess.run([script, "--enforce-glibc-2.35"], env=self.env, check=True)
        self.assertTrue((self.root / "gate").read_text().startswith("--max-glibc 2.35 "))
        archive, = (self.root / "target/dist").glob("*.tar.gz")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        self.assertEqual(Path(str(archive) + ".sha256").read_text().split()[0], digest)
        with tarfile.open(archive) as tar:
            self.assertEqual({Path(m.name).name for m in tar if m.isfile()},
                             {"wisp", "LICENSE-MIT", "LICENSE-APACHE", "README.md", "THIRD-PARTY-NOTICES"})
        subprocess.run([script], env=self.env, check=True)
        self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), digest)
        self.assertNotIn("--max-glibc", (self.root / "gate").read_text())

    def test_deb(self):
        self.stub("dpkg", "echo amd64")
        self.stub("dpkg-deb", """test "$1 $2" = '--root-owner-group --build'
cp -a "$3" package""")
        script = self.root / "packaging/debian/build-deb.sh"
        self.assertNotEqual(subprocess.run([script], env=dict(self.env, GATE_EXIT="1")).returncode, 0)
        self.assertFalse((self.root / "package").exists())
        subprocess.run([script], env=self.env, check=True)
        package = self.root / "package"
        self.assertIn("Depends: libc6 (>= 2.35)", (package / "DEBIAN/control").read_text())
        for alias in ("wispd", "wisp-setup", "wisp-app"):
            self.assertEqual(os.readlink(package / "usr/bin" / alias), "wisp")
        for path in ("bin/wisp", "lib/systemd/user/wispd.service", "share/doc/wisp/copyright",
                     "share/applications/wisp.desktop", "share/icons/hicolor/scalable/apps/wisp.svg",
                     "share/gnome-shell/extensions/wisp@fr-anz.github.io/extension.js",
                     "share/kwin/scripts/dev.wisp.kwin/contents/code/main.js"):
            self.assertTrue((package / "usr" / path).is_file(), path)
