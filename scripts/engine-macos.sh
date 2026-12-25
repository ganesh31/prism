#!/bin/bash
# Builds prism-engine, signs it, and runs it with the arguments given.
# macOS only; elsewhere use `cargo run -p prism-engine`.
#
# The keychain remembers "Always Allow" by a program's signature. Cargo's own
# signature changes with every build, so macOS asks again after each one. An
# Apple Development certificate and a fixed identifier stay the same.
#
#   PRISM_SIGN_IDENTITY   the certificate's name or SHA-1 hash, as listed by
#                         `security find-identity -v -p codesigning`.
#                         Unset: runs the engine unsigned, as cargo would.
set -euo pipefail

if [ "$(uname)" != Darwin ]; then
    echo "This script is for macOS. Use: cargo run -p prism-engine -- $*" >&2
    exit 1
fi

# The checkout it is called from, which may be another worktree.
cd "$(git rev-parse --show-toplevel)"

# Cargo names the program it built, wherever the target directory is.
engine=$(cargo build -p prism-engine --bin prism-engine \
    --message-format=json-render-diagnostics |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p')

if [ -n "${PRISM_SIGN_IDENTITY:-}" ]; then
    # Only this one program: test programs keep cargo's signature.
    codesign --force --timestamp=none --identifier dev.prism.engine \
        --sign "$PRISM_SIGN_IDENTITY" "$engine"
fi

exec "$engine" "$@"
