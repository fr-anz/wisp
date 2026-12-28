#!/usr/bin/env bash
# Rebuild the avatar shader. Needs qsb from Qt Shader Tools.
set -euo pipefail
cd "$(dirname "$0")"
qsb=$(command -v qsb-qt6 || command -v qsb || echo /usr/lib/qt6/bin/qsb)
"$qsb" --glsl "300 es,150" -o wisp.frag.qsb wisp.frag
