#!/usr/bin/env bash
# Build the minimal, LGPL-only, shared FFmpeg that nvrlink ships with:
# H.264 / HEVC / AAC decoding plus the platform's hardware decoder
# (VA-API on Linux, VideoToolbox on macOS). Windows uses a prebuilt LGPL build (see ci/).
#
# Usage: ci/ffmpeg/build.sh <install-prefix>
# Env:   FFMPEG_WORK=<dir>  reuse a download/build directory (default: a temp dir)
set -euo pipefail

VERSION=9.1
# ffmpeg-9.1.tar.xz, verified against FFmpeg's release signing key
# (FCF9 86EA 15E6 E293 A564 4F10 B432 2F04 D676 58D8).
SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433

PREFIX="${1:?usage: build.sh <install-prefix>}"
mkdir -p "$PREFIX"
PREFIX="$(cd "$PREFIX" && pwd)"
WORK="${FFMPEG_WORK:-$(mktemp -d)}"
mkdir -p "$WORK"
cd "$WORK"

tarball="ffmpeg-$VERSION.tar.xz"
[ -f "$tarball" ] || curl -sSfLO "https://ffmpeg.org/releases/$tarball"
if command -v sha256sum >/dev/null; then
    echo "$SHA256  $tarball" | sha256sum -c -
else
    echo "$SHA256  $tarball" | shasum -a 256 -c -
fi
rm -rf "ffmpeg-$VERSION"
tar xf "$tarball"
cd "ffmpeg-$VERSION"

# FFmpeg embeds its configure line (including --prefix) in the libraries, so configure
# with a neutral prefix and stage the install: no local build path ends up in a release.
NEUTRAL_PREFIX=/opt/nvrlink/ffmpeg
args=(
    --prefix="$NEUTRAL_PREFIX"
    --enable-shared --disable-static
    --disable-programs --disable-doc --disable-debug --disable-network
    # Only what we ask for below: no external libraries, so the result stays LGPL and small.
    --disable-autodetect --disable-everything
    --disable-avdevice --disable-avfilter --disable-swresample
    --enable-decoder=h264,hevc,aac
    --enable-parser=h264,hevc,aac
    # Demuxers + file protocol are used by the test suite (raw .h264/.hevc clips; mov
    # reads back the MP4s the app saves).
    --enable-demuxer=h264,hevc,aac,mov --enable-protocol=file
    # Saved clips: MP4 written from the camera's packets as they are (no encoder).
    --enable-muxer=mp4
)
case "$(uname -s)" in
    Linux)
        args+=(--enable-vaapi --enable-hwaccel=h264_vaapi,hevc_vaapi)
        jobs="$(nproc)"
        ;;
    Darwin)
        args+=(--enable-videotoolbox --enable-hwaccel=h264_videotoolbox,hevc_videotoolbox
               --install-name-dir=@rpath)
        jobs="$(sysctl -n hw.ncpu)"
        ;;
    *)
        echo "unsupported OS: $(uname -s)" >&2
        exit 1
        ;;
esac
if ! command -v nasm >/dev/null; then
    echo "warning: nasm not found; building without assembly (slower software decoding)" >&2
    args+=(--disable-x86asm)
fi

./configure "${args[@]}"
make -j"$jobs"
stage="$WORK/stage"
rm -rf "$stage"
make install DESTDIR="$stage"
cp -R "$stage$NEUTRAL_PREFIX"/. "$PREFIX"/
echo "FFmpeg $VERSION installed to $PREFIX"
