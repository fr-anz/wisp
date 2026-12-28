#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
arch=$(dpkg --print-architecture)
version=$(awk -F '"' '/^version = / {print $2; exit}' crates/wisp/Cargo.toml)
target=${CARGO_TARGET_DIR:-target}
cargo build --release --locked -p wisp
./scripts/check-elf.sh --max-glibc 2.35 "$target/release/wisp"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
chmod 755 "$stage"
mkdir -p "$stage/DEBIAN" "$target/dist"
cat > "$stage/DEBIAN/control" <<EOF
Package: wisp
Version: $version-1
Architecture: $arch
Maintainer: Wisp Contributors <fr-anz@users.noreply.github.com>
Section: utils
Priority: optional
Depends: libc6 (>= 2.35), libgcc-s1
Description: Voice and vision desktop agent for Wayland
EOF
share=$stage/usr/share
install -Dm755 "$target/release/wisp" "$stage/usr/bin/wisp"
for alias in wispd wisp-setup wisp-app; do
    ln -s wisp "$stage/usr/bin/$alias"
done
install -Dm644 assets/wisp.desktop -t "$share/applications"
install -Dm644 assets/wisp.svg -t "$share/icons/hicolor/scalable/apps"
install -Dm644 assets/wisp-symbolic.svg -t "$share/icons/hicolor/symbolic/apps"
install -Dm644 packaging/arch/wispd.service -t "$stage/usr/lib/systemd/user"
gnome_id=wisp@fr-anz.github.io
install -Dm644 gnome/"$gnome_id"/{extension.js,metadata.json} -t "$share/gnome-shell/extensions/$gnome_id"
kwin=$share/kwin/scripts/dev.wisp.kwin
install -Dm644 kwin/wisp-kwin/metadata.json -t "$kwin"
install -Dm644 kwin/wisp-kwin/contents/code/main.js -t "$kwin/contents/code"
install -Dm644 README.md LICENSE-MIT LICENSE-APACHE -t "$share/doc/wisp"
python3 scripts/check-licenses.py --notices "$share/doc/wisp/THIRD-PARTY-NOTICES"
cat LICENSE-MIT LICENSE-APACHE "$share/doc/wisp/THIRD-PARTY-NOTICES" > "$share/doc/wisp/copyright"
rm "$share/doc/wisp/THIRD-PARTY-NOTICES"
dpkg-deb --root-owner-group --build "$stage" "$target/dist/wisp_${version}-1_$arch.deb"
