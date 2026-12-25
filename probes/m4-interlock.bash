# shellcheck shell=bash
# Sourced by both M4 probes. Stop discards capture before transcription.
export WISP_MODEL="$runtime/whisper-cli" WISP_VAD_MODEL="$runtime/whisper-cli"
ln -s /usr/bin/false "$runtime/whisper-cli"
cat > "$runtime/pw-record" <<'SH'
#!/bin/sh
test -e "$XDG_RUNTIME_DIR/finished" || touch "$XDG_RUNTIME_DIR/overlap"
touch "$XDG_RUNTIME_DIR/captured"
exec sleep 10
SH
chmod +x "$runtime/pw-record"

check_capture_interlock() {
    timeout 6 wisp listen &
    local listener=$!
    sleep .2
    kill -0 "$listener"
    test ! -e "$runtime/captured"
    test ! -e "$runtime/finished"
    "$@"
    wait "$listener"
    for _ in {1..50}; do
        [[ -e "$runtime/captured" ]] && break
        sleep .03
    done
    test -e "$runtime/finished"
    test -e "$runtime/captured"
    test ! -e "$runtime/overlap"
    wisp status | grep 'Contextual · pw-play installed'
    wisp stop
}
