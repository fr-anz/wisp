#!/usr/bin/env bash
# Never open a host audio device. Supply the M0 model directory or leave it absent.
set -euo pipefail
cd "$(dirname "$0")/.."
runtime=$(mktemp -d)
export XDG_RUNTIME_DIR="$runtime" XDG_DATA_HOME="$runtime/data" XDG_CONFIG_HOME="$runtime/config"
export PATH="$runtime:$PWD/target/debug:$PATH"
unset NIRI_SOCKET DISPLAY WAYLAND_DISPLAY WISP_MODEL WISP_VAD_MODEL
trap 'jobs -p | xargs -r kill 2>/dev/null || true; wait || true; rm -rf -- "$runtime"' EXIT
cat > "$runtime/pw-play" <<'EOF'
#!/bin/sh
cat > "$XDG_RUNTIME_DIR/played"
if test -f "$XDG_RUNTIME_DIR/disconnected"; then exit 1; fi
exec sleep 10
EOF
cat > "$runtime/pw-record" <<'EOF'
#!/bin/sh
touch "$XDG_RUNTIME_DIR/captured"
exec sleep 10
EOF
chmod +x "$runtime"/pw-*
mkdir "$runtime/bad"
echo wrong > "$runtime/bad/ggml-tiny.en.bin"
if wisp models install "$runtime/bad"; then exit 1; fi
test ! -e "$XDG_DATA_HOME/wisp/models/ggml-tiny.en.bin"
if [[ -d target/m0/whisper/models ]]; then
    export PATH="$PWD/target/m0/whisper/build/bin:$PATH"
    wisp models install target/m0/whisper/models
    wisp models verify
fi
wispd &
for i in {1..50}; do [[ -S "$runtime/wisp/control.sock" ]] && break; sleep .05; done
wisp doctor
wisp permissions | grep 'none'
if wisp ask unknown; then exit 1; fi
test ! -e "$runtime/played"
wisp speech contextual
if wisp ask unknown; then exit 1; fi
for i in {1..50}; do cmp -s crates/wispd/prompts/error.pcm "$runtime/played" && break; sleep .03; done
cmp crates/wispd/prompts/error.pcm "$runtime/played"
if wisp listen >"$runtime/rejected" 2>&1; then exit 1; fi
grep 'Wait for spoken feedback' "$runtime/rejected"
test ! -e "$runtime/captured"
wisp stop
sleep .6
touch "$runtime/disconnected"
wisp speech always
if wisp ask unknown; then exit 1; fi
for i in {1..50}; do [[ $(wisp status) == *"playback failed"* ]] && break; sleep .05; done
wisp status | grep 'playback failed'
wisp speech off
grep 'speech = "off"' "$XDG_CONFIG_HOME/wisp/config.toml"
echo 'PASS  bad model rejected, speech modes, capture interlock and output failure'
