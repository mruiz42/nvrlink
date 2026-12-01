#!/usr/bin/env bash
# Build nvrlink, sign it with a stable identity and run it (macOS dev builds).
#
# Plain `cargo run` gives the binary an ad-hoc signature that changes every build, and
# the keychain ties "Always Allow" to that signature: each new build asks for the
# keychain password again, once per remembered device. Signed with a certificate, the
# keychain remembers the certificate instead, so "Always Allow" survives rebuilds.
#
#   ci/dev-run-mac.sh [--release] [nvrlink args…]
#
# Identity: $NVRLINK_SIGN_ID, else the first "Apple Development" identity in the
# keychain. Without one it runs unsigned (and warns).
set -euo pipefail
cd "$(dirname "$0")/.."

profile=debug
cargo_flags=()
if [[ "${1:-}" == "--release" ]]; then
    profile=release
    cargo_flags+=(--release)
    shift
fi

cargo build -p nvrlink "${cargo_flags[@]}"
bin="target/$profile/nvrlink"

id="${NVRLINK_SIGN_ID:-}"
if [[ -z "$id" ]]; then
    id=$(security find-identity -v -p codesigning |
        awk -F'"' '/Apple Development/ {print $2; exit}')
fi
if [[ -n "$id" ]]; then
    codesign --force --sign "$id" --identifier nvrlink "$bin"
else
    echo "warning: no signing identity; the keychain will ask again after each build" >&2
fi

exec "$bin" "$@"
