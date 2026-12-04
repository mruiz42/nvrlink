# AUR packages

| Package | What it installs | Updated |
|---|---|---|
| `nvrlink-bin` | The Linux release archive: binary + bundled FFmpeg in `/opt/nvrlink`, `/usr/bin/nvrlink` symlink | Every release |
| `nvrlink-git` | Built from `main` against Arch's own `ffmpeg` (9.x) | Only when the PKGBUILD itself changes; `pkgver()` follows git |

Both install a desktop entry and conflict with each other (`provides=nvrlink`).

## nvrlink-bin: new release
**Automatic:** publishing a GitHub release runs `.github/workflows/aur.yml`, which points
the PKGBUILD at the release (`update-bin.sh`), builds it in an Arch container and pushes
to the AUR. It needs the `AUR_SSH_KEY` repository secret. Re-run it for any tag from the
Actions tab ("aur" → Run workflow). The PKGBUILD in this repo is only the template; it may
lag behind the AUR's `pkgver`.

**By hand:**
1. `packaging/aur/update-bin.sh <version>` (sets `pkgver`, `pkgrel=1` and the checksum
   from the release's `.sha256` file).
2. `cd packaging/aur/nvrlink-bin`
3. `makepkg -f` to test (`makepkg -si` to also install).
4. `makepkg --printsrcinfo > .SRCINFO`
5. Copy `PKGBUILD`, `.SRCINFO`, `nvrlink.desktop` and `nvrlink.png` into a clone of
   `ssh://aur@aur.archlinux.org/nvrlink-bin.git`; commit and push.

## nvrlink-git
Same steps 3–5 in `nvrlink-git/` with `ssh://aur@aur.archlinux.org/nvrlink-git.git`.
Users get new commits by rebuilding (`yay -S nvrlink-git` or `yay -Syu --devel`), so the
AUR copy only needs a push when dependencies or build steps change.
