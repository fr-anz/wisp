#!/usr/bin/env bash
# Keep pacman's root, database and logs in a private tmpfs. No host installation.
set -euo pipefail
cd "$(dirname "$0")/.."
(( $# == 1 || $# == 2 )) || { echo "usage: $0 PACKAGE [UPGRADE]" >&2; exit 2; }
args=()
for f in "$@"; do args+=("$(realpath -e "$f")"); done
bwrap --unshare-all --die-with-parent --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --uid 0 --gid 0 \
  --clearenv --setenv PATH /usr/bin --setenv HOME /tmp --setenv XDG_RUNTIME_DIR /tmp/run \
  bash -eu -s -- "${args[@]}" <<'INNER'
root=/tmp/root
mkdir -pm700 "$XDG_RUNTIME_DIR" "$root"/var/lib/pacman "$root"/var/cache/pacman/pkg "$root"/var/log
printf '[options]\nArchitecture = auto\nLocalFileSigLevel = Optional\n' >/tmp/pacman.conf
pm=(pacman --config /tmp/pacman.conf --root "$root" --noconfirm)
for file in "$@"; do
    "${pm[@]}" -U --assume-installed glibc --assume-installed gcc-libs "$file"
    "${pm[@]}" -Qk wisp-local
    test -f "$root/usr/share/wisp/overlay.qml"
    test -f "$root/usr/share/wisp/WispAvatar.qml"
    test -f "$root/usr/share/wisp/wisp.frag.qsb"
    test -f "$root/usr/share/gnome-shell/extensions/wisp@fr-anz.github.io/extension.js"
    test -f "$root/usr/share/gnome-shell/extensions/wisp@fr-anz.github.io/metadata.json"
    test -f "$root/usr/lib/systemd/user/wispd.service"
    "$root/usr/bin/wispd" &
    pid=$!
    for i in {1..50}; do [[ -S "$XDG_RUNTIME_DIR/wisp/control.sock" ]] && break; sleep .05; done
    "$root/usr/bin/wisp" doctor
    "$root/usr/bin/wisp" stop
    kill "$pid"
    wait "$pid"
done
"${pm[@]}" -R wisp-local
for item in bin/wisp bin/wispd share/wisp/{overlay.qml,WispAvatar.qml,wisp.frag.qsb} lib/systemd/user/wispd.service share/gnome-shell/extensions/wisp@fr-anz.github.io; do
    test ! -e "$root/usr/$item"
done
echo "PASS  isolated pacman lifecycle ($# package versions)"
INNER
