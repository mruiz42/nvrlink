#!/usr/bin/env bash
# Generate synthetic camera recordings for UI work without a recorder:
#   ci/make-test-clips.sh [OUT_DIR] [COUNT]      (defaults: probe-out 7)
# Each clip is <OUT_DIR>/Camera_N.h264 plus Camera_N_index.jsonl, the format
# nvrlink-probe writes, so `nvrlink --file <OUT_DIR>/Camera_N.h264 …` replays it.
# Needs ffmpeg and ffprobe with libx264. The pictures are FFmpeg test patterns.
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

mkdir -p "$out"
for ((i = 1; i <= count; i++)); do
  src=${sources[$(((i - 1) % ${#sources[@]}))]}
  es="$out/Camera_$i.h264"
  index="$out/Camera_${i}_index.jsonl"
  # Baseline-style stream (no B-frames) with an access-unit delimiter on every
  # frame, so each demuxed packet is exactly one access unit.
  ffmpeg -loglevel error -y -f lavfi -i "$src" -t "$seconds" -pix_fmt yuv420p \
    -c:v libx264 -profile:v main -g $((fps * 2)) -bf 0 \
    -bsf:v h264_metadata=aud=insert -f h264 "$es"
  # One index line per access unit: key flag, timestamp (µs) and byte length.
  ffprobe -v error -select_streams v:0 -show_entries packet=size,flags -of csv=p=0 "$es" |
    awk -F, -v step=$((1000000 / fps)) \
      '{ kind = ($2 ~ /K/) ? "I" : "P";
         printf "{\"kind\":\"%s\",\"us\":%d,\"bytes\":%d}\n", kind, (NR - 1) * step, $1 }' \
      >"$index"
  # The replay reads frames back to back, so the lengths must cover the file exactly.
  total=$(awk -F'"bytes":' '{ sub(/}.*/, "", $2); s += $2 } END { print s }' "$index")
  size=$(wc -c <"$es" | tr -d ' ')
  if [[ "$total" != "$size" ]]; then
    echo "error: $index covers $total bytes but $es has $size" >&2
    exit 1
  fi
  echo "$es ($(wc -l <"$index" | tr -d ' ') frames)"
done
