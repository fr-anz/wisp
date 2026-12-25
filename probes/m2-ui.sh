#!/usr/bin/env bash
# Nested Niri, fake audio and a stalled recognizer. No host devices.
set -euo pipefail
cd "$(dirname "$0")/.."
unset WAYLAND_DISPLAY WAYLAND_SOCKET DISPLAY NIRI_SOCKET DBUS_SESSION_BUS_ADDRESS
export HOME
HOME=$(mktemp -d)
trap 'rm -rf -- "$HOME"' EXIT
export XDG_RUNTIME_DIR="$HOME" XDG_CONFIG_HOME="$HOME/config" XDG_CACHE_HOME="$HOME/cache"
export NIRI_DISABLE_SYSTEM_MANAGER_NOTIFY=1 LIBGL_ALWAYS_SOFTWARE=1
export PATH="$HOME:$PWD/target/debug:$PWD/target/m0/xvfb/usr/bin:$PATH"
export WISP_MODEL="$HOME/model" WISP_VAD_MODEL="$HOME/vad"
touch "$WISP_MODEL" "$WISP_VAD_MODEL"
cat > "$HOME/pw-record" <<'EOF'
#!/bin/sh
while true; do printf '\001\002%.0s' a b c d; sleep .05; done
EOF
cat > "$HOME/whisper-cli" <<'EOF'
#!/bin/sh
cat >/dev/null
echo started >> "$HOME/runs"
exec sleep 20
EOF
chmod +x "$HOME/pw-record" "$HOME/whisper-cli"
dbus-run-session --config-file=/usr/share/defaults/at-spi2/accessibility.conf -- xvfb-run -a -s '-screen 0 1280x900x24 -nolisten tcp' bash -eu <<'INNER'
trap 'jobs -p | xargs -r kill 2>/dev/null || true; wait || true' EXIT
niri -c "$PWD/probes/niri.kdl" >"$HOME/niri.log" 2>&1 &
export WAYLAND_DISPLAY=wayland-1 NIRI_SOCKET="$HOME/niri.wayland-1.$!.sock"
wispd &
for i in {1..100}; do [[ -S "$NIRI_SOCKET" && -S "$HOME/wisp/control.sock" ]] && break; sleep .05; done
test -S "$NIRI_SOCKET"
QT_QPA_PLATFORM=wayland qs -p "$PWD/ui/overlay.qml" >"$HOME/qs.log" 2>&1 &
layer() {
  niri msg -j layers | jq -er '[.[] | select(.namespace=="wisp-mic" and .keyboard_interactivity=="None")] | length'
}
wisp listen
for i in {1..50}; do [[ $(layer) == 1 ]] && break; sleep .1; done
[[ $(layer) == 1 ]] || { cat "$HOME/qs.log"; exit 1; }
if wisp listen; then exit 1; fi
wisp stop
for i in {1..50}; do [[ $(layer) == 0 ]] && break; sleep .1; done
[[ $(layer) == 0 && ! -f "$HOME/runs" ]]
if wisp release; then exit 1; fi
wisp listen
sleep .2
wisp release >"$HOME/result" 2>&1 &
release=$!
for i in {1..50}; do [[ -s "$HOME/runs" ]] && break; sleep .05; done
test -s "$HOME/runs"
if wisp release; then exit 1; fi
wisp stop
if wait "$release"; then exit 1; fi
grep -q Cancelled "$HOME/result"
[[ $(wc -l < "$HOME/runs") == 1 && $(layer) == 0 ]]
wisp status | grep 'Pending: none'
echo 'PASS  passive mic layer, duplicate activation/release, stop during capture and transcription'
INNER
