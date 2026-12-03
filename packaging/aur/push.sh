#!/usr/bin/env bash
# Push a prepared AUR package folder (PKGBUILD, .SRCINFO, nvrlink.desktop) to the AUR.
# Used by .github/workflows/aur.yml; needs AUR_SSH_KEY (a private key listed on the account).
#
# Usage: packaging/aur/push.sh <pkgname> <folder>
set -euo pipefail

pkg="${1:?usage: push.sh <pkgname> <folder>}"
src="$(cd "${2:?usage: push.sh <pkgname> <folder>}" && pwd)"
test -n "${AUR_SSH_KEY:-}" || { echo "::error::The AUR_SSH_KEY secret is not set"; exit 1; }

ssh_dir="$(mktemp -d)"
trap 'rm -rf "$ssh_dir"' EXIT
printf '%s\n' "$AUR_SSH_KEY" > "$ssh_dir/key"
chmod 600 "$ssh_dir/key"
# Host key checked against the fingerprints published on aur.archlinux.org.
echo 'aur.archlinux.org ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEuBKrPzbawxA/k2g6NcyV5jmqwJ2s+zpgZGZ7tpLIcN' > "$ssh_dir/known_hosts"
export GIT_SSH_COMMAND="ssh -i $ssh_dir/key -o IdentitiesOnly=yes -o UserKnownHostsFile=$ssh_dir/known_hosts -o StrictHostKeyChecking=yes"

work="$ssh_dir/repo"
git clone -q "ssh://aur@aur.archlinux.org/$pkg.git" "$work"
cp "$src/PKGBUILD" "$src/.SRCINFO" "$src/nvrlink.desktop" "$work/"
cd "$work"
ver="$(sed -n 's/^\tpkgver = //p' .SRCINFO)-$(sed -n 's/^\tpkgrel = //p' .SRCINFO)"
git config user.name mruiz42
git config user.email 42258072+mruiz42@users.noreply.github.com
git add PKGBUILD .SRCINFO nvrlink.desktop
if git diff --cached --quiet; then
    echo "The AUR already has $pkg $ver"
    exit 0
fi
git commit -q -m "$pkg $ver"
git push -q origin HEAD:master
echo "Pushed $pkg $ver"
