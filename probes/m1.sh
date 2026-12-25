#!/usr/bin/env bash
# Run via WISP_M1=1 probes/desktop.sh. Never target the host compositor.
set -euo pipefail
[[ "$HOME" == "$XDG_RUNTIME_DIR" && -f "$HOME/site.html" && -f "$HOME/stop" ]]
[[ "$NIRI_SOCKET" == "$HOME"/niri.wayland-1.*.sock ]]
niri msg -j outputs | jq -e 'keys == ["winit"]' >/dev/null
export PATH="$PWD/../target/debug:$PATH"
# Disposable desktop entries and media player. No host apps or music.
export XDG_DATA_HOME="$HOME/data"
mkdir -p "$XDG_DATA_HOME/applications" "$HOME/Downloads" "$XDG_CONFIG_HOME" "$HOME/bin"
export PATH="$HOME/bin:$PATH"
cat > "$HOME/bin/playerctl" <<'PLAYER'
#!/bin/sh
if [ "$1" = -l ]; then echo fixture; exit; fi
[ "$1" = --player ] && [ "$2" = fixture ] || exit 1
case "$3" in
  pause) echo Paused > "$HOME/playback" ;;
  status) cat "$HOME/playback" ;;
  *) exit 1 ;;
esac
PLAYER
chmod +x "$HOME/bin/playerctl"
echo 'XDG_DOWNLOAD_DIR="$HOME/Downloads"' > "$XDG_CONFIG_HOME/user-dirs.dirs"
printf '[Default Applications]\ninode/directory=org.gnome.Nautilus.desktop\n' > "$XDG_CONFIG_HOME/mimeapps.list"
for app in org.gnome.Calculator org.gnome.Nautilus; do
    cat > "$XDG_DATA_HOME/applications/$app.desktop" <<ENTRY
[Desktop Entry]
Type=Application
Name=Test $app
Exec=$HOME/bin/record-launch $app %f
MimeType=inode/directory;
ENTRY
done
cat > "$HOME/bin/record-launch" <<'RECORD'
#!/bin/sh
echo "$@" > "$HOME/launch"
RECORD
chmod +x "$HOME/bin/record-launch"
if [[ ${WISP_M4_VOICE:-0} == 1 ]]; then
    export PIPEWIRE_RUNTIME_DIR="$HOME" PATH="$PWD/../target/m0/whisper/build/bin:$PATH"
    unset PIPEWIRE_REMOTE PIPEWIRE_CONFIG_DIR WISP_MODEL WISP_VAD_MODEL
    wisp models install ../target/m0/whisper/models
    pipewire -c /usr/share/pipewire/pipewire.conf >"$HOME/pw.log" 2>&1 &
    graph=$!
    cat > "$HOME/bin/pw-record" <<'CAPTURE'
#!/bin/sh
exec /usr/bin/pw-record --target 0 -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }' "$@"
CAPTURE
    chmod +x "$HOME/bin/pw-record"
    bwrap --unshare-net --die-with-parent --ro-bind / / --dev /dev --tmpfs /dev/shm --proc /proc --bind "$HOME" "$HOME" wispd &
else
    wispd &
fi
daemon=$!
trap 'kill "$daemon" ${graph:+"$graph"} 2>/dev/null || true; wait "$daemon" || true' EXIT
for i in {1..50}; do
  [[ -S "$HOME/wisp/control.sock" ]] && break
  sleep .05
done
kill -0 "$daemon"
wisp status
[[ $(stat -c %a "$HOME/wisp/control.sock") == 600 ]]
if wispd 2>/dev/null; then exit 1; fi
ticket() { wisp ask "$1" | awk '/^Allow once:/ {print $5}'; }
title() { niri msg -j focused-window | jq -e --arg prefix "$1" '.title|startswith($prefix)' >/dev/null; }
wisp ask --preview "scroll down" | grep '^Preview:'
first=$(ticket "scroll down")
wisp deny "$first"
second=$(ticket "scroll down")
wisp stop
if wisp allow "$second" 2>/dev/null; then exit 1; fi
wisp --delay 3 ask "scroll down" > "$HOME/delayed" 2>&1 &
pending=$!
for i in {1..50}; do
  if [[ $(wisp status) == "Wisp busy"* ]]; then break; fi
  sleep .02
done
wisp stop
if wait "$pending"; then exit 1; fi
grep 'Cancelled' "$HOME/delayed"
title "Wisp fixture"
echo "PASS  preview, denial and stop sent no input"

if [[ ${WISP_M4_VOICE:-0} == 1 ]]; then
    test -S "$HOME/pipewire-0"
    spoken() {
        wisp listen
        pw-play --target 0 --channels 1 --rate 16000 -P 'adapter.auto-port-config = { mode = dsp monitor = false position = preserve }' "voice/$1.wav" &
        local player=$!
        sleep .35
        pw-link pw-play:output_MONO pw-record:input_MONO
        timeout 6s tail --pid="$player" -f /dev/null
        wait "$player"
        local reply
        reply=$(wisp release)
        echo "$reply"
        grep -F "$2" <<< "$reply"
        wisp allow "$(awk '/^Allow once:/ {print $5}' <<< "$reply")"
    }
    spoken downloads 'Downloads with org.gnome.Nautilus'
    sleep .3
    grep -Fx "org.gnome.Nautilus $HOME/Downloads" "$HOME/launch"
    spoken calculator 'Launch org.gnome.Calculator'
    sleep .3
    grep -Fx org.gnome.Calculator "$HOME/launch"
    spoken move 'Move to workspace 2' | tee "$HOME/moved"
    grep '^Verified:' "$HOME/moved"
    echo 'PASS  offline voice, disposable launch handlers and verified Zen move'
    exit
fi
third=$(ticket "scroll down")
wisp allow "$third" --always
sleep .6
title "Wisp scrolled"
wisp ask "scroll up"
sleep .6
title "Wisp fixture"
wisp revoke zen:scroll
wisp deny "$(ticket 'scroll down')"
echo "PASS  scoped scroll, stored permission and revocation"

wtype -M ctrl -k t -m ctrl
sleep .6
wisp allow "$(ticket 'previous tab')"
sleep .6
title "Wisp fixture"
echo "PASS  previous tab returned to the fixture"
before=$(niri msg -j workspaces | jq -er '.[] | select(.idx==2) | .id')
wisp allow "$(ticket 'move this to workspace two')" | grep '^Verified:'
# Niri renumbers the destination when it removes the empty source workspace.
niri msg -j focused-window | jq -e --argjson id "$before" '.workspace_id==$id' >/dev/null
echo "PASS  verified workspace move"

wisp allow "$(ticket 'open calculator')"
sleep .3
grep -Fx org.gnome.Calculator "$HOME/launch"
wisp allow "$(ticket 'open downloads')"
sleep .3
grep -Fx "org.gnome.Nautilus $HOME/Downloads" "$HOME/launch"
wisp allow "$(ticket 'pause music')" | grep '^Verified:'
grep -Fx Paused "$HOME/playback"
echo "PASS  GIO desktop launch, XDG Downloads and simulated player"
