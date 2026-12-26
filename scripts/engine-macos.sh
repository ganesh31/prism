#!/bin/bash
# Builds prism-engine, signs it, and runs it with the arguments given.
# macOS only; elsewhere use `cargo run -p prism-engine`.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/build-macos.sh"

engine=$(build . prism-engine prism-engine dev.prism.engine)
exec "$engine" "$@"
