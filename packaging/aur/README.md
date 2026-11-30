# AUR package: nvrlink-bin

Repackages the Linux release archive: the binary and its bundled FFmpeg go to
`/opt/nvrlink`, with `/usr/bin/nvrlink` and a desktop entry.

## Updating for a new release
1. Set `pkgver` in `PKGBUILD` (reset `pkgrel=1`).
2. `updpkgsums`, then check the archive's sum against the release's `.sha256` file.
3. `makepkg -f` to test the build (`makepkg -si` to also install it).
4. `makepkg --printsrcinfo > .SRCINFO`
5. Copy `PKGBUILD`, `.SRCINFO` and `nvrlink.desktop` into a clone of
   `ssh://aur@aur.archlinux.org/nvrlink-bin.git`, then commit and push there.
