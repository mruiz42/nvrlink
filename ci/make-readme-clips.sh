#!/usr/bin/env bash
# Still pictures for the README screenshots, as the short recordings --file replays.
#   ci/make-readme-clips.sh [OUT_DIR]     (default: probe-out)
# The stills are public domain (assets/readme/SOURCES.md). The clips are not committed.
# Needs ffmpeg and ffprobe with libx264.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
out="${1:-$root/probe-out}"
stills="$root/assets/readme/stills"
fps=15
seconds=10  # one full sway, so the Driveway loop is seamless

# make_clip NAME STILL [FILTER]: encodes <out>/NAME.h264 and its index, same layout as
# ci/make-test-clips.sh so nvrlink --file can replay it. FILTER replaces the plain scale.
make_clip() {
  local name=$1 still=$2 vf=${3:-scale=640:-2}
  local es="$out/$name.h264"
  local index="$out/${name}_index.jsonl"
  ffmpeg -loglevel error -y -loop 1 -i "$still" -t "$seconds" \
    -vf "fps=$fps,$vf,format=yuv420p" \
    -c:v libx264 -profile:v main -g $((fps * 2)) -bf 0 \
    -bsf:v h264_metadata=aud=insert -f h264 "$es"
  ffprobe -v error -select_streams v:0 -show_entries packet=size,flags -of csv=p=0 "$es" |
    awk -F, -v step=$((1000000 / fps)) \
      '{ kind = ($2 ~ /K/) ? "I" : "P";
         printf "{\"kind\":\"%s\",\"us\":%d,\"bytes\":%d}\n", kind, (NR - 1) * step, $1 }' \
      >"$index"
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
# The car park sways left and right by up to 40 px, so the AI-label shot has movement
# (the detector ignores what stands still). Same sway as Camera_labels in make-test-clips.sh.
make_clip Driveway "$stills/driveway.png" "scale=720:472,crop=640:420:x='40+40*sin(2*PI*t/10)':y=26"
make_clip Yard "$stills/yard.png"
make_clip Gate "$stills/gate.png"
make_clip Porch "$stills/porch.png"
