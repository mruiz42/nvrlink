#!/usr/bin/env bash
# Build nvrlink in release mode against the minimal FFmpeg from ci/ffmpeg/build.sh and
# package it with those libraries:
#   Linux: dist/nvrlink-<ver>-linux-<arch>.tar.gz  (binary + lib/, found via $ORIGIN rpath)
#   macOS: dist/nvrlink-<ver>-macos-<arch>.dmg     (drag nvrlink.app onto Applications)
#          and .zip of the same nvrlink.app (Frameworks/ bundled)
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

    # Disk image: open it and drag nvrlink.app onto the Applications folder.
    stage="$OUT/.dmg-stage"
    rm -rf "$stage" "$OUT/$name.dmg" "$OUT/$name.rw.dmg"
    mkdir -p "$stage"
    ditto "$app" "$stage/nvrlink.app"
    ln -s /Applications "$stage/Applications"
    # Read-write first so Finder can save icon positions, then compress to UDZO.
    hdiutil create -volname "nvrlink" -srcfolder "$stage" -ov -fs HFS+ \
        -format UDRW "$OUT/$name.rw.dmg" >/dev/null
    rm -rf "$stage"
    attach_out="$(hdiutil attach -readwrite -noverify -noautoopen "$OUT/$name.rw.dmg")"
    mnt="$(printf '%s\n' "$attach_out" | awk -F'\t' '/\/Volumes\// {print $NF; exit}')"
    [ -n "$mnt" ] || { echo "could not mount $name.rw.dmg" >&2; exit 1; }
    vol="$(basename "$mnt")"
    # Best-effort layout. The drag still works if Finder scripting is unavailable.
    if osascript >/dev/null <<EOF
tell application "Finder"
  tell disk "$vol"
    open
    set current view of container window to icon view
    set toolbar visible of container window to false
    set statusbar visible of container window to false
    set the bounds of container window to {200, 120, 760, 440}
    set viewOptions to the icon view options of container window
    set arrangement of viewOptions to not arranged
    set icon size of viewOptions to 128
    set position of item "nvrlink.app" of container window to {160, 180}
    set position of item "Applications" of container window to {420, 180}
    close
    open
    update without registering applications
    delay 1
    close
  end tell
end tell
EOF
    then
        :
    else
        echo "warning: could not set DMG window layout" >&2
    fi
    sync
    # Detach by device, not mount point, and retry. While Finder or Spotlight still holds
    # the volume, a detach can unmount it but fail to eject ("Resource busy"); a retry by
    # mount point then fails too, because the mount point is gone.
    dev="$(printf '%s\n' "$attach_out" | awk '/^\/dev\// {print $1; exit}')"
    [ -n "$dev" ] || { echo "could not find the device of $name.rw.dmg" >&2; exit 1; }
    detached=
    for _ in 1 2 3 4 5; do
        if hdiutil detach "$dev" >/dev/null 2>&1; then detached=1; break; fi
        sleep 3
    done
    [ -n "$detached" ] || hdiutil detach -force "$dev" >/dev/null
    hdiutil convert "$OUT/$name.rw.dmg" -format UDZO -imagekey zlib-level=9 \
        -o "$OUT/$name.dmg" >/dev/null
    rm -f "$OUT/$name.rw.dmg"
    (cd "$OUT" && sha "$name.dmg" > "$name.dmg.sha256")
    echo "$OUT/$name.dmg"
    echo "$OUT/$name.zip"
    ;;
*)
    echo "use ci/package.ps1 on Windows" >&2
    exit 1
    ;;
esac
