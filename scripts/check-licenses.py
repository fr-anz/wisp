#!/usr/bin/env python3
"""Audit locked Cargo SPDX declarations and collect redistribution notices."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
ALLOWED = {
    "MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "BSD-2-Clause",
    "BSD-3-Clause", "ISC", "Zlib", "0BSD", "Unlicense", "CC0-1.0",
    "Unicode-3.0", "Unicode-DFS-2016", "BSL-1.0", "CDLA-Permissive-2.0",
}
# Additional terms for embedded fonts and JPEG code. Recheck on upgrades.
NOTICES = {
    ("jpeg-encoder", "0.7.1", "(MIT OR Apache-2.0) AND IJG"): ["LICENSE-IJG"],
    ("epaint_default_fonts", "0.38.1",
     "(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0"): [
        "fonts/" + name + ".txt" for name in
        ("Hack-Regular", "OFL", "UFL", "egui-icons", "emoji-icon-font-mit-license")
    ],
}


def allowed(expression):
    # Cargo historically used slash for OR. Consume even losing alternatives
    # so that malformed expressions cannot pass by short circuiting.
    tokens = iter(re.findall(r"[()/]|[^\s()/]+", expression))
    token = next(tokens, None)

    def take():
        nonlocal token
        value = token
        token = next(tokens, None)
        return value

    def identifier():
        if token in ("AND", "OR", "WITH") or not re.fullmatch(r"[A-Za-z0-9.-]+\+?", token or ""):
            raise ValueError
        return take()

    def term():
        if token == "(":
            take()
            result = alternative()
            if take() != ")":
                raise ValueError
            return result
        name = identifier()
        if token == "WITH":
            take()
            name += " WITH " + identifier()
        return name in ALLOWED

    def conjunction():
        result = term()
        while token == "AND":
            take()
            result &= term()
        return result

    def alternative():
        result = conjunction()
        while token in ("OR", "/"):
            take()
            result |= conjunction()
        return result

    try:
        return alternative() and token is None
    except ValueError:
        return False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--metadata-file", type=Path)
    parser.add_argument("--notices", type=Path, help="write collected notices")
    args = parser.parse_args()
    data = (args.metadata_file.read_bytes() if args.metadata_file else
            subprocess.check_output(["cargo", "metadata", "--locked", "--format-version", "1"], cwd=ROOT))
    packages = json.loads(data)["packages"]
    failures = []
    notices = ["This software is based in part on the work of the Independent JPEG Group."]
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        name, version = package["name"], package["version"]
        license = (package.get("license") or "").strip()
        required = NOTICES.get((name, version, license), [])
        if not required and not allowed(license):
            failures.append((name, version, license or "<missing>"))
            continue
        if required or args.notices:
            if not package.get("manifest_path"):
                failures.append((name, version, "missing manifest path for notices"))
                continue
            root = Path(package["manifest_path"]).parent
            files = {root / path for path in required}
            if args.notices:
                files.update(p for p in root.iterdir() if p.is_file() and
                             p.name.upper().startswith(("LICENSE", "NOTICE", "COPYING")))
            for path in sorted(files):
                if not path.is_file() or not path.stat().st_size:
                    failures.append((name, version, f"missing notice {path.name}"))
                else:
                    notices.append(f"{name} {version} / {path.name}\n{path.read_text(encoding='utf-8', errors='replace')}")
    for path in ("LICENSE-MIT", "LICENSE-APACHE", "assets/brand/fonts/OFL.txt"):
        if not (ROOT / path).is_file() or not (ROOT / path).stat().st_size:
            failures.append(("wisp", "-", f"missing notice {path}"))
    if failures:
        for row in [("Crate", "Version", "Rejected license or notice"), *failures]:
            print("{:<32} {:<16} {}".format(*row), file=sys.stderr)
        return 1
    if args.notices:
        args.notices.write_text("\n\n".join(notices), encoding="utf-8")
    print(f"PASS: {len(packages)} Cargo license declarations and required notices")
    return 0


if __name__ == "__main__":
    sys.exit(main())
