# Notices

nvrlink is licensed under the GNU Affero General Public License v3.0 or later
(see `LICENSE`).

nvrlink is an independent, unofficial project. It is not affiliated with, endorsed by or
supported by Reolink. "Reolink" is a trademark of its owner and is used here only to
describe compatibility.

## Third-party code

### bairelay-neolink-core (vendored in `crates/bc`)

`crates/bc` is a copy of **bairelay-neolink-core 1.1.2**
(<https://github.com/mgc8/bairelay>, upstream commit recorded in
`crates/bc/UPSTREAM_VCS_INFO.json`). It is a modernised vendor of **neolink_core** by
George Hilliard (thirtythreeforty) and Andrew King (QuantumEntangledAndy),
<https://github.com/QuantumEntangledAndy/neolink>. It is licensed AGPL-3.0-or-later.

### FFmpeg (shipped as shared libraries in release builds)

Release builds include FFmpeg libraries (`libavcodec`, `libavformat`, `libavutil`,
`libswscale`, and on Windows also `libswresample`), licensed under the
**GNU Lesser General Public License v2.1 or later**. They are dynamically linked and can
be replaced with your own build.

- **Linux and macOS:** FFmpeg 9.1, built from the official source release
  <https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz> (SHA-256
  `1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433`) by
  `ci/ffmpeg/build.sh`. That script contains the exact configuration used. No GPL or
  non-free components are enabled.
- **Windows:** the LGPL shared build `ffmpeg-n9.0.2-39-g7adfbe40dc-win64-lgpl-shared-9.0`
  from <https://github.com/BtbN/FFmpeg-Builds> (release `autobuild-2026-10-31-12-59`).
  Its license file is included as `FFMPEG-LICENSE.txt`, and its source is available from
  that project and from <https://git.ffmpeg.org/ffmpeg.git>.

### Rust crates

Other dependencies are Rust crates under their own licenses (mostly MIT / Apache-2.0),
listed in `Cargo.lock`.
