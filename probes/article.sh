#!/usr/bin/env bash
set -euo pipefail
[[ "$HOME" == "$XDG_RUNTIME_DIR" && "$NIRI_SOCKET" == "$HOME"/niri.wayland-1.*.sock ]]
export PATH="$PWD/../target/debug:$PATH"
wispd &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true; wait "$daemon" || true' EXIT
sleep .3
wisp screen
ticket() { awk '/^Allow once:/ {print $5}'; }
initial=$(wisp screen)
[[ "$initial" == *"Reading the night sky"* && "$initial" != *"SECRET"* && "$initial" != *"PRIVATE"* && "$initial" != *"rings are made"* ]]
if [[ ${WISP_ARTICLE_LIVE:-0} == 1 ]]; then
    wisp login
    trap 'wisp logout || true; kill "$daemon" 2>/dev/null || true; wait "$daemon" || true' EXIT
    preview=$(wisp assist --screen "Navigate to Jupiter")
    echo "$preview"
    /usr/bin/python3 -I -c '
import json,sys
data=json.loads(sys.stdin.read().splitlines()[2])
assert data["goal"]=="Navigate to Jupiter"
assert [i.get("text",i.get("paragraph")) for i in data["page"]]==["Field guide","Reading the night sky.","Moonrise","Saturn","Jupiter"]
' <<<"$preview"
    route=$(wisp allow "$(ticket <<<"$preview")")
    echo "$route"
    grep -Fx '["Jupiter"]' <<<"$route"
    wisp allow "$(ticket <<<"$route")"
    wisp screen | grep '"text":"Jupiter","visible":true'
    echo "PASS  live ChatGPT selection and verified navigation"
    exit
fi
old=$(wisp find Jupiter | ticket)
wtype -k Page_Down
sleep .6
if wisp allow "$old"; then exit 1; fi
wtype -k Home
sleep .6
route=$(wisp find Jupiter Moonrise)
echo "$route"
id=$(ticket <<<"$route")
if wisp allow "$id" --always; then exit 1; fi
wisp allow "$id"
wisp screen | grep 'Look east'
echo "PASS  scoped text, stale approval, verified multi-step navigation"
wtype -k Home
sleep .6
id=$(wisp find Jupiter | ticket)
wisp allow "$id" >"$HOME/run-result" 2>&1 &
running=$!
for i in {1..100}; do
    if [[ $(wisp status) == "Wisp busy"* ]]; then break; fi
    sleep .02
done
wisp stop
if wait "$running"; then exit 1; fi
grep Cancelled "$HOME/run-result"
sleep .5
wisp screen | grep 'Reading the night sky'
echo "PASS  cancelled navigation produced no later scroll"
