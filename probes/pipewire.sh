#!/usr/bin/env bash
# Exercise capture with a private graph and an existing recording. No device access.
set -euo pipefail
cd "$(dirname "$0")/../target/m0"
runtime=$(mktemp -d)
export XDG_RUNTIME_DIR="$runtime" PIPEWIRE_RUNTIME_DIR="$runtime" XDG_CONFIG_HOME="$runtime"
unset PIPEWIRE_REMOTE DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS PIPEWIRE_CONFIG_DIR
trap 'jobs -p | xargs -r kill 2>/dev/null || true; wait || true; rm -rf -- "$runtime"' EXIT
pipewire -c /usr/share/pipewire/pipewire.conf >"$runtime/pw.log" 2>&1 &
sleep .4
test -S "$runtime/pipewire-0"
args=(--target 0 --channels 1 --rate 16000 -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }')
pw-record "${args[@]}" "$runtime/capture.wav" &
recorder=$!
pw-play "${args[@]}" whisper/samples/jfk.wav &
player=$!
sleep .4
pw-link pw-play:output_MONO pw-record:input_MONO
timeout 18s tail --pid="$player" -f /dev/null
wait "$player"
kill -INT "$recorder"
wait "$recorder" || true
python3 - "$runtime/capture.wav" <<'PY'
import sys, wave
with wave.open(sys.argv[1]) as wav:
    assert wav.getframerate() == 16000 and wav.getnchannels() == 1
    assert 10 < wav.getnframes() / 16000 < 13
    assert any(wav.readframes(wav.getnframes()))
    print("PASS  private PipeWire speech capture", wav.getnframes(), "frames")
PY
