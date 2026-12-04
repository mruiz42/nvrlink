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
docs=(LICENSE README.md NOTICE.md CHANGELOG.md DEVELOPMENT.md)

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
    for l in avcodec avformat avutil swscale; do cp -P "$FF"/lib/lib$l*.dylib "$app/Contents/Frameworks/"; done
    cp "${docs[@]}" "$app/Contents/Resources/"
    # App icon: build AppIcon.icns from assets/nvrlink.png when sips+iconutil exist
    # (macOS CI). Fall back to shipping the PNG and pointing CFBundleIconFile at it.
    ICON_SRC="$ROOT/assets/nvrlink.png"
    [ -f "$ICON_SRC" ] || { echo "package: missing app icon $ICON_SRC" >&2; exit 1; }
    ICON_PLIST_KEY="nvrlink"
    if command -v sips >/dev/null && command -v iconutil >/dev/null; then
        iconset_root="$(mktemp -d)"
        iconset="$iconset_root/AppIcon.iconset"
        mkdir -p "$iconset"
        sips -z 16 16     "$ICON_SRC" --out "$iconset/icon_16x16.png" >/dev/null
        sips -z 32 32     "$ICON_SRC" --out "$iconset/icon_16x16@2x.png" >/dev/null
        sips -z 32 32     "$ICON_SRC" --out "$iconset/icon_32x32.png" >/dev/null
        sips -z 64 64     "$ICON_SRC" --out "$iconset/icon_32x32@2x.png" >/dev/null
        sips -z 128 128   "$ICON_SRC" --out "$iconset/icon_128x128.png" >/dev/null
        sips -z 256 256   "$ICON_SRC" --out "$iconset/icon_128x128@2x.png" >/dev/null
        sips -z 256 256   "$ICON_SRC" --out "$iconset/icon_256x256.png" >/dev/null
        sips -z 512 512   "$ICON_SRC" --out "$iconset/icon_256x256@2x.png" >/dev/null
        sips -z 512 512   "$ICON_SRC" --out "$iconset/icon_512x512.png" >/dev/null
        sips -z 1024 1024 "$ICON_SRC" --out "$iconset/icon_512x512@2x.png" >/dev/null
        iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns" \
            || { echo "package: iconutil failed" >&2; exit 1; }
        rm -rf "$iconset_root"
        ICON_PLIST_KEY="AppIcon"
    else
        cp "$ICON_SRC" "$app/Contents/Resources/nvrlink.png"
        echo "package: sips/iconutil unavailable; bundled PNG as CFBundleIconFile" >&2
    fi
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
    <key>CFBundleIconFile</key><string>$ICON_PLIST_KEY</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
    # Ad-hoc signature (no Apple developer ID): Gatekeeper will still warn on first launch.
    codesign --force --deep --sign - "$app"
    (cd "$OUT" && ditto -c -k --norsrc --noextattr --keepParent nvrlink.app "$name.zip" && sha "$name.zip" > "$name.zip.sha256")
    echo "$OUT/$name.zip"
    ;;
*)
    echo "use ci/package.ps1 on Windows" >&2
    exit 1
    ;;
esac
