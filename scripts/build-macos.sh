# Sourced by engine-macos.sh and prism-macos.sh; not run by itself.
#
# The keychain remembers "Always Allow" by a program's signature. Cargo's own
# signature changes with every build, so macOS asks again after each one. An
# Apple Development certificate and a fixed identifier stay the same.
#
#   PRISM_SIGN_IDENTITY   the certificate's name or SHA-1 hash, as listed by
#                         `security find-identity -v -p codesigning`.
#                         Unset: the program stays unsigned, as cargo made it.

if [ "$(uname)" != Darwin ]; then
    echo "This script is for macOS. The README has the commands for other systems." >&2
    exit 1
fi

# Builds the checkout it is called from, which may be another worktree.
root=$(git rev-parse --show-toplevel)

# build <folder in the checkout> <package> <program> <identifier>
# Builds and signs that one program and prints where it is. Test programs keep
# cargo's signature.
build() {
    local program
    # Only the build moves to the folder: relative paths in the script's
    # arguments stay the caller's. Cargo names the program it built, wherever
    # the target directory is.
    program=$(
        cd "$root/$1" &&
        cargo build -p "$2" --bin "$3" \
            --message-format=json-render-diagnostics |
            perl -CO -MJSON::PP -ne '
                my $path = decode_json($_)->{executable};
                print $path if defined $path;'
    ) || return
    if [ -n "${PRISM_SIGN_IDENTITY:-}" ]; then
        codesign --force --timestamp=none --identifier "$4" \
            --sign "$PRISM_SIGN_IDENTITY" "$program" || return
    fi
    printf '%s\n' "$program"
}
