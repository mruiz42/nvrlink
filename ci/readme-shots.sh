#!/usr/bin/env bash
# Photograph the real window for the README. Public-domain stills only: nothing here
# talks to a recorder. Writes assets/readme/{live,playback,alerts,ai}.png.
#
#   ci/readme-shots.sh
#
# Needs a display, ffmpeg, a debug build of nvrlink (this script builds it) and, for the
# AI shots, the detector model in target/models (ci/fetch-models.sh target/models).
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
ci/make-readme-clips.sh "$root/probe-out"
cargo build -p nvrlink
bin="$root/target/debug/nvrlink"
# Each run gets 90 s: a window that is hidden (another desktop, minimised) never paints,
# so its screenshot would never be taken. Keep the window visible while this runs.
run() { perl -e 'alarm 90; exec @ARGV' "$@" || echo "a run failed or timed out: $*" >&2; }
models="$root/target/models"
shots="$(mktemp -d)"
trap 'rm -rf "$shots"' EXIT
# A throwaway home: the run's log and app data stay out of the real ones.
mkdir -p "$shots/home"
export HOME="$shots/home"

files=(
  --file "$root/probe-out/Driveway.h264"
  --file "$root/probe-out/Yard.h264"
  --file "$root/probe-out/Gate.h264"
  --file "$root/probe-out/Porch.h264"
)

# Grid. The panel stays closed (a --screenshot run starts from defaults).
run "$bin" "${files[@]}" --layout 4 \
  --screenshot "$shots/live.ppm" --screenshot-after 6

# Playback opens on the first clip. The scripted day fills the calendar and the
# timeline; the event list is the right-hand panel.
run env NVRLINK_FAKE_PLAYBACK=1 "$bin" "${files[@]}" --layout 4 --playback --open-panel alerts \
  --screenshot "$shots/playback.ppm" --screenshot-after 6

# AI labels: Driveway (the swaying car park) gets a motion event and the real detector
# labels it. The first check runs once enough frames are buffered, so wait 30 s.
ai=(env NVRLINK_FAKE_LABELS=1 NVRLINK_MODEL_DIR="$models")
if [[ -f "$models/yolox_s.onnx" ]]; then
  run "${ai[@]}" "$bin" "${files[@]}" --layout 4 --open-panel alerts \
    --screenshot "$shots/alerts.ppm" --screenshot-after 30
  run "${ai[@]}" NVRLINK_FAKE_ENLARGE=1 "$bin" "${files[@]}" --layout 4 --open-panel alerts \
    --screenshot "$shots/ai.ppm" --screenshot-after 30
else
  echo "no model in $models: skipping alerts.png and ai.png" >&2
fi

# The window is 1280x800 points; crops are in points, scaled to the shot's pixels.
# alerts: the top row of tiles and the alert list (the fake device list stays out).
# ai: the Detection window the first alert opens.
crop() { # crop X Y W H, in points
  echo "crop=iw*$3/1280:ih*$4/800:iw*$1/1280:ih*$2/800"
}
fit="scale='min(1800,iw)':-2"
out="$root/assets/readme"
mkdir -p "$out"
save() { # save NAME [FILTER]
  local name=$1 vf=${2:+$2,}$fit
  [[ -f "$shots/$name.ppm" ]] || return 0
  ffmpeg -loglevel error -y -i "$shots/$name.ppm" -vf "$vf" "$out/$name.png"
  echo "wrote assets/readme/$name.png"
}
save live
save playback
save alerts "$(crop 222 0 1058 413)"
save ai "$(crop 17 18 338 435)"
