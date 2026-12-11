#!/usr/bin/env bash
# Build nvrlink in release mode against the minimal FFmpeg from ci/ffmpeg/build.sh and
# package it with those libraries:
#   Linux: dist/nvrlink-<ver>-linux-<arch>.tar.gz  (binary + lib/, found via $ORIGIN rpath)
#   macOS: dist/nvrlink-<ver>-macos-<arch>.zip     (nvrlink.app with Frameworks/)
#
# Usage: ci/package.sh <ffmpeg-prefix> [out-dir]
set -euo pipefail

FF="$(cd "${1:?usage: package.sh <ffmpeg-prefix> [out-dir]}" && pwd)"
OUT="${2:-dist}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(uname -m)"
[ "$ARCH" = "aarch64" ] && ARCH=arm64

export FFMPEG_DIR="$FF"
export CARGO_TARGET_DIR="$ROOT/target/dist"
# Keep local paths (home directory, checkout location) out of the binary.
REMAP="--remap-path-prefix=$HOME=~ --remap-path-prefix=$ROOT=nvrlink"

sha() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
docs=(LICENSE README.md NOTICE.md CHANGELOG.md SECURITY.md)

case "$(uname -s)" in
Linux)
    export RUSTFLAGS="$REMAP -C link-arg=-Wl,-rpath,\$ORIGIN/lib"
    cargo build --release --locked -p nvrlink
    name="nvrlink-$VERSION-linux-$ARCH"
    dir="$OUT/$name"
    rm -rf "$dir"
    mkdir -p "$dir/lib"
    cp "$CARGO_TARGET_DIR/release/nvrlink" "$dir/"
    for l in avcodec avformat avutil swscale; do cp -P "$FF"/lib/lib$l.so* "$dir/lib/"; done
    cp "${docs[@]}" "$dir/"
    # Desktop icon sizes. The AUR package installs these into hicolor.
    mkdir -p "$dir/icons"
    for s in 32 48 128 256; do cp "$ROOT/assets/icon/$s.png" "$dir/icons/$s.png"; done
    tar czf "$OUT/$name.tar.gz" -C "$OUT" "$name"
    (cd "$OUT" && sha "$name.tar.gz" > "$name.tar.gz.sha256")
    echo "$OUT/$name.tar.gz"
    ;;
Darwin)
    export RUSTFLAGS="$REMAP -C link-arg=-Wl,-rpath,@executable_path/../Frameworks"
    cargo build --release --locked -p nvrlink
    name="nvrlink-$VERSION-macos-$ARCH"
    app="$OUT/nvrlink.app"
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Frameworks" "$app/Contents/Resources"
    cp "$CARGO_TARGET_DIR/release/nvrlink" "$app/Contents/MacOS/"
    # Finder and the Dock. iconutil reads the iconset ci/make-icon.py writes.
    iconutil -c icns "$ROOT/assets/icon/nvrlink.iconset" -o "$app/Contents/Resources/nvrlink.icns"
    for l in avcodec avformat avutil swscale; do cp -P "$FF"/lib/lib$l*.dylib "$app/Contents/Frameworks/"; done
    cp "${docs[@]}" "$app/Contents/Resources/"
    cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>nvrlink</string>
    <key>CFBundleDisplayName</key><string>nvrlink</string>
    <key>CFBundleIdentifier</key><string>io.github.mruiz42.nvrlink</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleExecutable</key><string>nvrlink</string>
    <key>CFBundleIconFile</key><string>nvrlink</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSLocalNetworkUsageDescription</key><string>nvrlink looks for cameras and recorders on your local network when you add a device.</string>
    <key>NSMicrophoneUsageDescription</key><string>nvrlink uses the microphone only while you hold Talk, to speak through the camera's speaker.</string>
</dict>
</plist>
EOF
    # Ad-hoc signature (no Apple developer ID): Gatekeeper will still warn on first launch.
    codesign --force --deep --sign - "$app"
    (cd "$OUT" && ditto -c -k --keepParent nvrlink.app "$name.zip" && sha "$name.zip" > "$name.zip.sha256")
    echo "$OUT/$name.zip"
    ;;
*)
    echo "use ci/package.ps1 on Windows" >&2
    exit 1
    ;;
esac
