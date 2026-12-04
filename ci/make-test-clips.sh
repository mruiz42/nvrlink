#!/usr/bin/env bash
# Generate synthetic camera recordings for UI work without a recorder:
#   ci/make-test-clips.sh [OUT_DIR] [COUNT]      (defaults: probe-out 7)
# Each clip is <OUT_DIR>/Camera_N.h264 plus Camera_N_index.jsonl, the format
# nvrlink-probe writes, so `nvrlink --file <OUT_DIR>/Camera_N.h264 …` replays it.
# Also writes Camera_labels.h264, a photo of a car park slowly swaying (for the AI-label
# screenshots, NVRLINK_FAKE_LABELS): the picture is crates/detect/tests/fixtures/carpark.png
# (CC0, see SOURCES.md there), so a detector finds a vehicle in it and the sway makes it move.
# Needs ffmpeg and ffprobe with libx264. The other pictures are FFmpeg test patterns.
set -euo pipefail

out=${1:-probe-out}
count=${2:-7}
fps=15
seconds=20
sources=(
  "smptehdbars=size=640x480:rate=$fps"
  "testsrc2=size=640x480:rate=$fps"
  "smptebars=size=640x480:rate=$fps"
  "mandelbrot=size=640x480:rate=$fps"
  "testsrc=size=640x360:rate=$fps"
  "rgbtestsrc=size=640x480:rate=$fps"
  "life=size=640x480:rate=$fps:mold=10:ratio=0.3"
  "cellauto=size=640x480:rate=$fps"
)

# make_clip NAME FFMPEG_ARGS...: encodes <out>/NAME.h264 and its index. The arguments are
# the input (and filters); the encoding settings are the same for every clip.
make_clip() {
  local name=$1
  shift
  local es="$out/$name.h264"
  local index="$out/${name}_index.jsonl"
  # Baseline-style stream (no B-frames) with an access-unit delimiter on every
  # frame, so each demuxed packet is exactly one access unit.
  ffmpeg -loglevel error -y "$@" -t "$seconds" -pix_fmt yuv420p \
    -c:v libx264 -profile:v main -g $((fps * 2)) -bf 0 \
    -bsf:v h264_metadata=aud=insert -f h264 "$es"
  # One index line per access unit: key flag, timestamp (µs) and byte length.
  ffprobe -v error -select_streams v:0 -show_entries packet=size,flags -of csv=p=0 "$es" |
    awk -F, -v step=$((1000000 / fps)) \
      '{ kind = ($2 ~ /K/) ? "I" : "P";
         printf "{\"kind\":\"%s\",\"us\":%d,\"bytes\":%d}\n", kind, (NR - 1) * step, $1 }' \
      >"$index"
  # The replay reads frames back to back, so the lengths must cover the file exactly.
  local total size
  total=$(awk -F'"bytes":' '{ sub(/}.*/, "", $2); s += $2 } END { print s }' "$index")
  size=$(wc -c <"$es" | tr -d ' ')
  if [[ "$total" != "$size" ]]; then
    echo "error: $index covers $total bytes but $es has $size" >&2
    exit 1
  fi
  echo "$es ($(wc -l <"$index" | tr -d ' ') frames)"
}

mkdir -p "$out"
for ((i = 1; i <= count; i++)); do
  make_clip "Camera_$i" -f lavfi -i "${sources[$(((i - 1) % ${#sources[@]}))]}"
done

# The car park, swaying left and right by up to 40 px over 10 s, so whatever is in the
# picture changes from frame to frame (the detector only counts moving things).
photo="$(dirname "${BASH_SOURCE[0]}")/../crates/detect/tests/fixtures/carpark.png"
make_clip Camera_labels -loop 1 -framerate "$fps" -i "$photo" \
  -vf "scale=720:472,crop=640:420:x='40+40*sin(2*PI*t/10)':y=26"
