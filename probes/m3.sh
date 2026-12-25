#!/usr/bin/env bash
# Exercise client/daemon decisions without access to a desktop or provider.
set -euo pipefail
cd "$(dirname "$0")/.."
runtime=$(mktemp -d)
export XDG_RUNTIME_DIR="$runtime" XDG_CONFIG_HOME="$runtime" PATH="$PWD/target/debug:$PATH"
unset NIRI_SOCKET WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS
wispd &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true; wait "$daemon" || true; rm -rf -- "$runtime"' EXIT
for i in {1..50}; do [[ -S "$runtime/wisp/control.sock" ]] && break; sleep .05; done
ticket() {
    wisp status | awk '/^Deny: wisp deny / {print $4}'
}
if wisp assist --text "find wisp"; then exit 1; fi
wisp assist --demo "find bobble"
old=$(ticket)
wisp correct "$old" "find wisp"
if wisp allow "$old"; then exit 1; fi
wisp allow "$(ticket)" | grep -F 'Open Projects'
wisp allow "$(ticket)" | grep -F 'Share text'
wisp allow "$(ticket)" | grep -F 'Which repository'
wisp choose "$(ticket)" 2 | grep -F 'Open wisp-ui'
wisp allow "$(ticket)" | grep -F 'Share text'
wisp allow "$(ticket)" | grep -F 'verified opening wisp-ui'
wisp status | grep -F 'Pending: none'
test ! -e "$runtime/wisp/grants.toml"
echo 'PASS  offline assisted flow, correction, clarification and one-time approvals'
