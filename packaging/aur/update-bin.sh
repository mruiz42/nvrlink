#!/usr/bin/env bash
# Point nvrlink-bin/PKGBUILD at a published release: pkgver, pkgrel=1 and the archive's
# sha256 taken from the release's own .sha256 file. makepkg then checks the download.
#
# Usage: packaging/aur/update-bin.sh <version|tag>     e.g. 0.3.1 or v0.3.1
set -euo pipefail

ver="${1:?usage: update-bin.sh <version>}"
ver="${ver#v}"
[[ "$ver" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "not a release version: $ver" >&2; exit 1; }

pkgbuild="$(cd "$(dirname "$0")/nvrlink-bin" && pwd)/PKGBUILD"
url="https://github.com/mruiz42/nvrlink/releases/download/v$ver/nvrlink-$ver-linux-x86_64.tar.gz.sha256"
sum="$(curl -fsSL "$url" | cut -d' ' -f1)"
[[ "$sum" =~ ^[0-9a-f]{64}$ ]] || { echo "no valid checksum at $url" >&2; exit 1; }

sed -i -E \
    -e "s/^pkgver=.*/pkgver=$ver/" \
    -e "s/^pkgrel=.*/pkgrel=1/" \
    -e "s/^(sha256sums=\(')[0-9a-f]{64}'/\1$sum'/" \
    "$pkgbuild"
grep -qx "pkgver=$ver" "$pkgbuild" && grep -q "('$sum'" "$pkgbuild" \
    || { echo "PKGBUILD was not updated as expected" >&2; exit 1; }
echo "nvrlink-bin -> $ver ($sum)"
