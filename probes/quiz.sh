#!/usr/bin/env bash
# Uses a running, signed-in wispd. Requires interactive preview consent.
set -euo pipefail
cd "$(dirname "$0")/.."
log=$(mktemp)
NO_AT_BRIDGE=0 GTK_A11Y=atspi GTK_MODULES=gail:atk-bridge /usr/bin/python3 probes/quiz.py >"$log" &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; cat "$log"; rm -f "$log"' EXIT
sleep 1
id=$(niri msg -j windows | /usr/bin/python3 -c 'import json,sys; w,=[w for w in json.load(sys.stdin) if w["pid"]==int(sys.argv[1])]; print(w["id"])' "$pid")
niri msg action focus-window --id "$id"
sleep .5
niri msg -j focused-window | /usr/bin/python3 -c 'import json,sys; assert json.load(sys.stdin)["pid"]==int(sys.argv[1])' "$pid"
target/debug/wisp assist --visual 'Answer both planet quiz questions correctly and report the final score.' Mars Jupiter Venus Saturn Earth Mercury
grep -Fxq 'Quiz complete · Score 2/2' "$log"
echo "PASS  two real button activations and final score"
