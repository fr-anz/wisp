#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
# Never send input to the caller's session.
unset WAYLAND_DISPLAY WAYLAND_SOCKET DISPLAY NIRI_SOCKET DBUS_SESSION_BUS_ADDRESS AT_SPI_BUS_ADDRESS
XDG_RUNTIME_DIR=$(mktemp -d)
export XDG_RUNTIME_DIR
trap 'rm -rf -- "$XDG_RUNTIME_DIR"' EXIT
export XDG_CONFIG_HOME="$XDG_RUNTIME_DIR/config" XDG_CACHE_HOME="$XDG_RUNTIME_DIR/cache"
export NIRI_DISABLE_SYSTEM_MANAGER_NOTIFY=1 LIBGL_ALWAYS_SOFTWARE=1
export PATH="$PWD/../target/m0/xvfb/usr/bin:$PATH"
dbus-run-session --config-file=/usr/share/defaults/at-spi2/accessibility.conf -- xvfb-run -a -s '-screen 0 1280x900x24 -nolisten tcp' bash -eu <<'INNER'
niri -c "$PWD/niri.kdl" >"$XDG_RUNTIME_DIR/niri.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
for i in {1..100}; do
  if ! kill -0 "$pid"; then cat "$XDG_RUNTIME_DIR/niri.log"; exit 1; fi
  [[ -S "$XDG_RUNTIME_DIR/niri.wayland-1.$pid.sock" ]] && break
  sleep .05
done
export WAYLAND_DISPLAY=wayland-1 NIRI_SOCKET="$XDG_RUNTIME_DIR/niri.wayland-1.$pid.sock"
test -S "$NIRI_SOCKET"
niri msg -j outputs | jq -e 'keys == ["winit"]' >/dev/null
sleep .5
xdotool windowfocus "$(xdotool search --name ^niri$ | head -1)"
xdotool keydown F8
sleep .4
test -f "$XDG_RUNTIME_DIR/stop"
xdotool keyup F8
echo "PASS  nested Niri received the stop binding on press"

if [[ ${WISP_DRIVE:-0} == 1 ]]; then
    export HOME="$XDG_RUNTIME_DIR" GIO_USE_VFS=local NO_AT_BRIDGE=0 GDK_BACKEND=wayland
    export AT_SPI_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS" GTK_MODULES=gail:atk-bridge
    /usr/lib/at-spi2-registryd >"$HOME/reg.log" 2>&1 &
    registry=$!
    trap 'kill "$registry" "$pid" 2>/dev/null || true; wait || true' EXIT
    sleep .3
    /usr/bin/python3 -u drive.py
    exit
fi

z=$(flatpak info --show-location app.zen_browser.zen)/files/zen
export HOME="$XDG_RUNTIME_DIR" GIO_USE_VFS=local MOZ_ENABLE_WAYLAND=1
export AT_SPI_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS" TMPDIR="$HOME"
mkdir "$HOME/profile"
cat > "$HOME/profile/user.js" <<'PREFS'
user_pref("accessibility.force_disabled", -1);
user_pref("zen.welcome-screen.seen", true);
PREFS
if [[ ${WISP_ARTICLE:-0} == 1 ]]; then cp article.html "$HOME/site.html"; else cp site.html "$HOME/"; fi
/usr/lib/at-spi2-registryd >"$HOME/reg.log" 2>&1 &
registry=$!
sleep .2
bwrap --unshare-net --die-with-parent --ro-bind / / --dev /dev --tmpfs /dev/shm \
  --proc /proc --bind "$HOME" "$HOME" --setenv LD_LIBRARY_PATH "$z" \
  "$z/zen" --no-remote --profile "$HOME/profile" "file://$HOME/site.html" >"$HOME/zen.log" 2>&1 &
zen=$!
trap 'kill "$zen" "$registry" "$pid" ${overlay:+"$overlay"} 2>/dev/null || true; wait || true' EXIT

focused() { niri msg -j focused-window; }
for i in {1..100}; do
    if focused | jq -e '.title? | strings | startswith("Wisp fixture")' >/dev/null; then break; fi
    sleep .1
done
id=$(focused | jq -er 'select(.app_id=="zen" and (.title|startswith("Wisp fixture"))) | .id')
QT_QPA_PLATFORM=wayland qs -p "$PWD/overlay.qml" >"$HOME/qs.log" 2>&1 &
overlay=$!
check_overlay() {
    niri msg -j layers | jq -e 'any(.[]; .namespace=="wisp-m0" and .keyboard_interactivity=="None")' >/dev/null
    focused | jq -e --argjson id "$id" '.id==$id' >/dev/null
}
sleep 2
check_overlay
if [[ ${WISP_ARTICLE:-0} == 1 ]]; then bash article.sh; exit; fi
if [[ ${WISP_M1:-0} == 1 ]]; then
    bash ./m1.sh
    exit
fi
wtype -k Page_Down
sleep .6
focused | jq -e '.title | startswith("Wisp scrolled")' >/dev/null
wtype -k Home
sleep .6
focused | jq -e '.title | startswith("Wisp fixture")' >/dev/null
echo "PASS  Wayland Page Down and Home on focused fixture"
/usr/bin/python3 -I accessibility.py
# Center of the overlay on the nested 1280 x 800 output.
niri msg -j outputs | jq -e '.winit.logical | .width==1280 and .height==800' >/dev/null
xdotool mousemove 640 748 sleep .4 click 5 click 5
sleep .6
focused | jq -e '.title | startswith("Wisp scrolled")' >/dev/null
niri msg output winit scale 1.25
sleep .5
niri msg -j outputs | jq -e '.winit.logical.scale==1.25' >/dev/null
check_overlay
echo "PASS  scroll through QML layer, retain focus at 100% and 125%"
workspace=$(niri msg -j workspaces | jq -er '.[] | select(.idx==2) | .id')
niri msg action move-window-to-workspace --window-id "$id" 2
focused | jq -e --argjson id "$id" --argjson ws "$workspace" '.id==$id and .workspace_id==$ws' >/dev/null
echo "PASS  move fixture window by ID and verify destination"
INNER
