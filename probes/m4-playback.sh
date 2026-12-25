#!/usr/bin/env bash
# Route Wisp's actual pw-play into an isolated recording node, never host speakers.
set -euo pipefail
cd "$(dirname "$0")/.."
runtime=$(mktemp -d)
export XDG_RUNTIME_DIR="$runtime" PIPEWIRE_RUNTIME_DIR="$runtime" XDG_CONFIG_HOME="$runtime" PATH="$runtime:$PWD/target/debug:$PATH"
export XDG_DATA_HOME="$runtime/data"
unset PIPEWIRE_REMOTE PIPEWIRE_CONFIG_DIR DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS NIRI_SOCKET
trap 'jobs -p | xargs -r kill 2>/dev/null || true; wait || true; rm -rf -- "$runtime"' EXIT
cat > "$runtime/pw-play" <<'EOF'
#!/bin/sh
/usr/bin/pw-play --target 0 -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }' "$@" || exit 1
touch "$XDG_RUNTIME_DIR/finished"
EOF
chmod +x "$runtime/pw-play"
pipewire -c /usr/share/pipewire/pipewire.conf >"$runtime/log" 2>&1 &
source probes/m4-interlock.bash
wispd &
sleep .4
test -S "$runtime/pipewire-0"
/usr/bin/pw-record --target 0 --channels 1 --rate 24000 --format s16 --raw -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }' - > "$runtime/output" &
rec=$!
wisp speech contextual
if wisp unknown; then exit 1; fi
sleep .3
check_capture_interlock pw-link pw-play:output_MONO pw-record:input_MONO
kill -INT "$rec"
wait "$rec" || true
python3 - "$runtime/output" <<'PY'
import array,sys,pathlib
samples=array.array("h",pathlib.Path(sys.argv[1]).read_bytes())
assert len(samples)>24000 and max(samples)>500, len(samples)
print("PASS  PipeWire playback and mic interlock", len(samples),"samples")
PY
