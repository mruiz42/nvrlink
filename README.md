# nvrlink

A fast, native desktop viewer for **Reolink NVRs and cameras**, written in Rust, for Linux,
macOS and Windows.

nvrlink talks to your recorder directly over its native protocol (port 9000), the same one
the official apps use. You don't need RTSP, a cloud account or any vendor software. Video
is decoded on your GPU and drawn straight to the screen, so a grid of cameras uses very
little CPU.

> **Unofficial.** nvrlink is an independent project. It is not affiliated with or endorsed
> by Reolink. "Reolink" is a trademark of its owner and is used only to describe
> compatibility.

## Features (v0.1.0)

- **Live grid** of every channel on an NVR (or a single camera).
- **Hardware decoding:** VA-API on Linux, VideoToolbox on macOS, D3D11VA on Windows, with
  automatic software fallback. Each tile shows which one it's using.
- **Layouts:** 1, 2×2, 3×3, 4×4, 5×5, plus 1 large + 5, 1 large + 7, 2 large + 8 and
  1 large centre + 12.
- **Drag and drop:** move tiles around, drag cameras in from the sidebar, or drop a tile on
  the sidebar to take it off the grid.
- **Pages** when you have more cameras than tiles.
- **Only what's on screen streams**, so flipping pages doesn't overload the recorder.
- **Remembers your layout** for each NVR.
- **Reconnects automatically**, and recognises empty NVR channels.

Not there yet: PTZ, audio, playback of recordings, and device settings. See
[Roadmap](#roadmap).

## Install

Download the archive for your system from the
[Releases](https://github.com/mruiz42/nvrlink/releases) page, and check it against the
`.sha256` file next to it.

### Linux (x86-64)

```bash
tar xzf nvrlink-0.1.0-linux-x86_64.tar.gz
cd nvrlink-0.1.0-linux-x86_64
./nvrlink --help
```

The FFmpeg libraries it needs are bundled in `lib/`. For hardware decoding you need
**libva** and a VA-API driver from your distribution:
- Debian/Ubuntu: `libva2 libva-drm2` plus `intel-media-va-driver`, `mesa-va-drivers` or
  `nvidia-vaapi-driver`
- Arch: `libva` plus the matching driver

Without them nvrlink falls back to software decoding.

### macOS (Apple Silicon)

Unzip `nvrlink-0.1.0-macos-arm64.zip`. The app isn't notarised, so clear the download
quarantine once, then start it from Terminal (v0.1.0 is configured by command-line options):

```bash
xattr -dr com.apple.quarantine nvrlink.app
./nvrlink.app/Contents/MacOS/nvrlink --help
```

### Windows (x86-64)

Unzip `nvrlink-0.1.0-windows-x86_64.zip`, keep the DLLs next to `nvrlink.exe`, and run it
from a terminal:

```powershell
.\nvrlink.exe --help
```

## Usage

```bash
# All channels 1–8 of an NVR (channels are numbered from 0)
nvrlink --host 192.0.2.10 --user admin --channels 0-7

# A single camera, full-resolution main stream
nvrlink --host 192.0.2.20 --user admin --stream main
```

nvrlink asks for the password when it starts. You can also set it in the `NVRLINK_PASSWORD`
environment variable.

| Option | Meaning |
|---|---|
| `--host <IP>` | NVR or camera address |
| `--port <PORT>` | Native port (default `9000`) |
| `--user <USER>` | Username (default `admin`) |
| `--channels <LIST>` | Channels to offer, e.g. `0,2,5` or `0-7` (default `0`) |
| `--stream sub\|main` | Stream quality for the grid (default `sub`) |
| `--layout <PRESET>` | Start with a layout: `1 4 6 8 9 10 13 16 25` |
| `--page <N>` | Start on page N |
| `--fresh` | Ignore the saved layout |
| `--hw auto\|off` | Hardware decoding on or off (default `auto`) |

**In the window:**
- Pick a layout from the toolbar.
- Drag tiles to rearrange them, or drag a camera from the sidebar onto a tile.
- Drop a tile on the sidebar, or right-click it, to remove it from the grid.
- **←** / **→** change page.

## Privacy and security

- Your password is kept only in memory while nvrlink runs. It's never written to disk or
  logged.
- nvrlink connects only to the address you give it. It has no telemetry and makes no
  internet connections.
- The saved layout (camera addresses and their order) lives in your OS's app-data folder.
- The native protocol isn't fully encrypted on every firmware version. Use nvrlink on a
  trusted network, or over a VPN, rather than exposing port 9000 to the internet.

## Building from source

You need Rust 1.95 or newer, a C toolchain and `clang` (for the FFmpeg bindings).

```bash
# Use your system's FFmpeg 9.x…
cargo build --release -p nvrlink

# …or build the same minimal, LGPL-only FFmpeg the releases ship with:
ci/ffmpeg/build.sh ffmpeg-dist        # Linux/macOS; needs nasm and libva headers on Linux
ci/package.sh ffmpeg-dist            # builds and packages into dist/
```

`nvrlink-probe` (`cargo run -p nvrlink-probe -- --help`) is a diagnostic tool. It logs in,
lists the channels and records a few seconds from each, which helps with bug reports.

## Roadmap

- Single-camera view with PTZ, digital zoom and snapshots
- Live audio and two-way talk
- Motion and AI event list
- Adding devices in the app, with passwords in the OS keychain
- Playback of recordings

## License

nvrlink is licensed under the **GNU Affero General Public License v3.0 or later**.

The protocol implementation comes from [neolink](https://github.com/QuantumEntangledAndy/neolink)
via [bairelay](https://github.com/mgc8/bairelay) (AGPL-3.0-or-later). Release builds bundle
FFmpeg under the LGPL 2.1 or later. See [NOTICE.md](NOTICE.md) for details and source links.
