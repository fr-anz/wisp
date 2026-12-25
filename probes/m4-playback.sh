#!/usr/bin/env bash
# Route Wisp's actual pw-play into an isolated recording node, never host speakers.
set -euo pipefail
cd "$(dirname "$0")/.."
runtime=$(mktemp -d)
export XDG_RUNTIME_DIR="$runtime" PIPEWIRE_RUNTIME_DIR="$runtime" XDG_CONFIG_HOME="$runtime" PATH="$runtime:$PWD/target/debug:$PATH"
unset PIPEWIRE_REMOTE PIPEWIRE_CONFIG_DIR DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS NIRI_SOCKET
trap 'jobs -p | xargs -r kill 2>/dev/null || true; wait || true; rm -rf -- "$runtime"' EXIT
cat > "$runtime/pw-play" <<'EOF'
#!/bin/sh
exec /usr/bin/pw-play --target 0 -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }' "$@"
EOF
chmod +x "$runtime/pw-play"
pipewire -c /usr/share/pipewire/pipewire.conf >"$runtime/log" 2>&1 &
wispd &
sleep .4
test -S "$runtime/pipewire-0"
pw-record --target 0 --channels 1 --rate 24000 --format s16 --raw -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }' - > "$runtime/output" &
rec=$!
wisp speech contextual
if wisp ask unknown; then exit 1; fi
sleep .3
pw-link pw-play:output_MONO pw-record:input_MONO
if wisp listen >"$runtime/result" 2>&1; then exit 1; fi
grep 'Wait for spoken feedback' "$runtime/result"
sleep 2.5
kill -INT "$rec"
wait "$rec" || true
wisp status | grep 'Contextual · pw-play installed'
python3 - "$runtime/output" <<'PY'
import array,sys,pathlib
samples=array.array("h",pathlib.Path(sys.argv[1]).read_bytes())
assert len(samples)>24000 and max(samples)>500, len(samples)
print("PASS  PipeWire playback and mic interlock", len(samples),"samples")
PY
