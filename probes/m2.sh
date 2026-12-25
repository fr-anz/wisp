#!/usr/bin/env bash
# Use only the private graph and the existing M0 speech fixture.
set -euo pipefail
cd "$(dirname "$0")/.."
runtime=$(mktemp -d)
export XDG_RUNTIME_DIR="$runtime" PIPEWIRE_RUNTIME_DIR="$runtime" XDG_CONFIG_HOME="$runtime"
unset PIPEWIRE_REMOTE DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS PIPEWIRE_CONFIG_DIR NIRI_SOCKET
trap 'jobs -p | xargs -r kill 2>/dev/null || true; wait || true; rm -rf -- "$runtime"' EXIT
root="$PWD/target/m0/whisper"
export PATH="$runtime:$PWD/target/debug:$root/build/bin:$PATH"
export WISP_MODEL="$root/models/ggml-tiny.en.bin" WISP_VAD_MODEL="$root/models/ggml-silero-v6.2.0.bin"
cat > "$runtime/pw-record" <<'EOF'
#!/bin/sh
exec /usr/bin/pw-record --target 0 -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }' "$@"
EOF
chmod +x "$runtime/pw-record"
pipewire -c /usr/share/pipewire/pipewire.conf >"$runtime/pw.log" 2>&1 &
wispd &
sleep .4
test -S "$runtime/pipewire-0"
wisp listen
pw-play --target 0 --channels 1 --rate 16000 -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }' "$root/samples/jfk.wav" &
player=$!
sleep .4
pw-link pw-play:output_MONO pw-record:input_MONO
timeout 13s tail --pid="$player" -f /dev/null
wait "$player"
# The fixture is intentionally outside the command vocabulary.
if result=$(wisp release 2>&1); then exit 1; fi
echo "$result"
grep -qi 'fellow Americans' <<<"$result"
grep -q 'Unknown local command' <<<"$result"
wisp status | grep -q 'Pending: none'
echo 'PASS  private PipeWire → local Silero + Whisper → command rejection'
