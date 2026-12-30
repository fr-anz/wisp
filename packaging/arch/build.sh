#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
out="$PWD/target/arch"
mkdir -p "$out"
version=$(sed -n 's/^pkgver=//p' packaging/arch/PKGBUILD)
archive="wisp-$version.tar.gz"
# Keep the full crates tree for the cross-crate error literal audit in check().
tar --transform="s,^,wisp-$version/," -czf "$out/$archive" Cargo.toml Cargo.lock LICENSE-MIT LICENSE-APACHE crates gnome assets docs packaging/arch/wispd.service
digest=$(sha256sum "$out/$archive" | cut -d' ' -f1)
sed "s/'SKIP'/'$digest'/" packaging/arch/PKGBUILD > "$out/PKGBUILD"
cd "$out"
makepkg --force "$@"
