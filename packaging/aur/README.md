# AUR packages

| Package | What it installs | Updated |
|---|---|---|
| `nvrlink-bin` | The Linux release archive: binary + bundled FFmpeg in `/opt/nvrlink`, `/usr/bin/nvrlink` symlink | Every release |
| `nvrlink-git` | Built from `main` against Arch's own `ffmpeg` (9.x) | Only when the PKGBUILD itself changes; `pkgver()` follows git |

Both install a desktop entry and conflict with each other (`provides=nvrlink`).

## nvrlink-bin: new release
1. In `nvrlink-bin/PKGBUILD`, set `pkgver` (and `pkgrel=1`).
2. `updpkgsums`, then compare the archive's sum with the release's `.sha256` file.
3. `makepkg -f` to test (`makepkg -si` to also install).
4. `makepkg --printsrcinfo > .SRCINFO`
5. Copy `PKGBUILD`, `.SRCINFO` and `nvrlink.desktop` into a clone of
   `ssh://aur@aur.archlinux.org/nvrlink-bin.git`; commit and push.

## nvrlink-git
Same steps 3–5 in `nvrlink-git/` with `ssh://aur@aur.archlinux.org/nvrlink-git.git`.
Users get new commits by rebuilding (`yay -S nvrlink-git` or `yay -Syu --devel`), so the
AUR copy only needs a push when dependencies or build steps change.
