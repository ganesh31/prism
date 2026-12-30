#!/bin/bash
# Builds prism-engine and the desktop app, and runs the app with the arguments
# given. The app starts this engine if none is running.
# Linux on x86-64 only; prism-macos.sh is the one for macOS, and the README has
# the commands for other systems.
set -euo pipefail

if [ "$(uname -sm)" != "Linux x86_64" ]; then
    echo "This script is for Linux on x86-64. The README has the commands for other systems." >&2
    exit 1
fi

# Builds the checkout it is called from, which may be another worktree.
root=$(git rev-parse --show-toplevel)

# build <folder in the checkout> <package> <program>
# Builds that one program and prints where it is.
build() {
    # Only the build moves to the folder: relative paths in the script's
    # arguments stay the caller's. Cargo names the program it built, wherever
    # the target directory is.
    (
        cd "$root/$1" &&
        cargo build -p "$2" --bin "$3" \
            --message-format=json-render-diagnostics |
            sed -n 's/.*"executable":"\([^"]*\)".*/\1/p'
    )
}

engine=$(build . prism-engine prism-engine)
app=$(build apps/desktop prism-desktop prism)
exec "$app" --engine "$engine" "$@"
