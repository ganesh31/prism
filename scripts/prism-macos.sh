#!/bin/bash
# Builds prism-engine and the desktop app, signs both, and runs the app with
# the arguments given. The app starts this engine if none is running.
# macOS only; the README has the commands for other systems.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/build-macos.sh"

engine=$(build . prism-engine prism-engine dev.prism.engine)
app=$(build apps/desktop prism-desktop prism dev.prism.app)
exec "$app" --engine "$engine" "$@"
