#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
limit=()
if [[ ${1:-} == --enforce-glibc-2.35 ]]; then
    limit=(--max-glibc 2.35)
    shift
fi
if (( $# )); then
    echo "Usage: $0 [--enforce-glibc-2.35]" >&2
    exit 2
fi

cargo build --release --locked -p wisp
target=${CARGO_TARGET_DIR:-target}
./scripts/check-elf.sh "${limit[@]}" "$target/release/wisp"
version=$(awk -F '"' '/^version = / {print $2; exit}' crates/wisp/Cargo.toml)
name="wisp-$version-$(uname -m)-unknown-linux-gnu"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$target/dist" "$stage/$name"
install -m755 "$target/release/wisp" "$stage/$name/"
install -m644 LICENSE-MIT LICENSE-APACHE README.md "$stage/$name/"
python3 scripts/check-licenses.py --notices "$stage/$name/THIRD-PARTY-NOTICES"
tar --sort=name --mtime="@${SOURCE_DATE_EPOCH:-0}" --owner=0 --group=0 \
    --numeric-owner --mode='u+rwX,go+rX,go-w' -C "$stage" -cf - "$name" |
    gzip -n > "$target/dist/$name.tar.gz"
cd "$target/dist"
sha256sum "$name.tar.gz" | tee "$name.tar.gz.sha256"
