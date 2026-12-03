#!/usr/bin/env bash
# Fetch the detector models into a directory and check each against ci/models.sha256:
#   ci/fetch-models.sh [DIR]                       (default: target/models)
# Files that are already present and correct are kept. A wrong download is deleted and the
# script exits 1, so a bad file never sits where the tests would pick it up.
#
# MODEL_BASE_URL overrides the release the files come from. The default is nvrlink's own
# `models-v1` release; this fetches the same bytes from YOLOX's upstream release (useful
# before models-v1 is published):
#   MODEL_BASE_URL=https://github.com/Megvii-BaseDetection/YOLOX/releases/download/0.1.1rc0 \
#     ci/fetch-models.sh target/models
# Models are never committed: they are tens of MB, and the app downloads them on request.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
dir=${1:-target/models}
base=${MODEL_BASE_URL:-https://github.com/mruiz42/nvrlink/releases/download/models-v1}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

mkdir -p "$dir"
status=0
while read -r want file; do
  [[ -z "$want" || "$want" == \#* ]] && continue
  path="$dir/$file"
  if [[ -f "$path" && "$(sha256_of "$path")" == "$want" ]]; then
    echo "OK $file (already present)"
    continue
  fi
  # Download to a temporary name so a failed or partial transfer never looks like a model.
  part="$path.part"
  if ! curl --fail --location --silent --show-error --retry 3 --output "$part" "$base/$file"; then
    rm -f "$part"
    echo "FAIL $file: download from $base failed" >&2
    status=1
    continue
  fi
  got=$(sha256_of "$part")
  if [[ "$got" != "$want" ]]; then
    rm -f "$part"
    echo "FAIL $file: checksum $got, expected $want" >&2
    status=1
    continue
  fi
  mv "$part" "$path"
  echo "OK $file"
done <"$here/models.sha256"
exit $status
