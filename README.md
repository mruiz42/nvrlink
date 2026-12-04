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

## Features (v0.6.0)

- **Sign in from the window.** Optionally remember the password in your system keychain.
- **Several devices at once:** an NVR and stand-alone cameras side by side, each with its
  own group in the sidebar, on one timeline in your computer's time zone.
- **Live grid** of every channel on an NVR (or a single camera), with the camera names
  from the recorder.
- **Hardware decoding:** VA-API on Linux, VideoToolbox on macOS, D3D11VA on Windows, with
  automatic software fallback. Each tile shows which one it's using.
- **Layouts:** 1, 2×2, 3×3, 4×4, 5×5, plus 1 large + 5, 1 large + 7, 2 large + 8 and
  1 large centre + 12.
- **Drag and drop:** move tiles around, drag cameras in from the sidebar, or drop a tile on
  the sidebar to take it off the grid.
- **Pages** when you have more cameras than tiles.
- **Only what's on screen streams**, so flipping pages doesn't overload the recorder.
- **Remembers your layout** for each NVR.
- **One connection per recorder** for every camera, playback and alerts (recorders only
  accept a few in total).
- **Reconnects automatically**, with a countdown and Retry button, and recognises empty
  NVR channels.
- **Sound** from the selected camera, live and in playback.
- **Single-camera view** with digital zoom and full-resolution snapshots.
- **Pan and tilt** for cameras that move: a pad on the picture, arrow keys, speed and
  presets.
- **Two-way talk:** hold to speak through a camera's speaker.
- The pan/tilt pad and talk button appear only on cameras that report them; override per
  camera in **⚙ Settings → Devices → Controls** (Auto / Always show / Never show).
- **Finds devices** on the network (or a subnet you type) when adding one.
- **Save clips** as MP4: a marked range or an event in playback, or the last 30 s to
  5 min from live. Downloaded in HD from the recorder, many times faster than real time.
- **Playback of recordings:** a calendar, a timeline per camera, every camera playing in
  sync, speeds up to 8×.
- **Motion and AI events** (person, vehicle, animal, motion) on the timeline and in a
  clickable event list, with filters and ↑ / ↓ to step through them. Clicking an event
  plays that camera on its own.
- **Alerts** while nvrlink is open: the tile flashes, an alert list, desktop notifications
  and an optional chime, filtered by kind and camera.
- **Auto stream quality:** HD for large tiles, SD for small ones, or pin a camera to
  either.
- **Settings page** for the account, video, tile display and alerts, with per-camera
  stream quality and alert choices.
- **Incoming bandwidth** for the whole recorder and for each camera.
- **Encrypted connections only** by default; each device's encryption is listed in
  **⚙ Settings → Devices**, and a tile whose video isn't encrypted says so.

- **AI labels on your computer (optional):** cameras without built-in AI report only
  plain motion. nvrlink can check those motion events with a local object detector and
  label them Person, Vehicle or Animal, so the alert filters work for them too and wind,
  shadows and rain stop alerting. Per camera you choose where labels come from (the
  camera, nvrlink, both, or the camera's checked by nvrlink), with a sensitivity setting.
  Off until you add a model in **⚙ Settings → AI labels**: **Download** (Standard, about
  36 MB, or Accurate, about 101 MB) or **Load model file…**. Frames never leave your
  computer.

## Install

Download the archive for your system from the
[Releases](https://github.com/mruiz42/nvrlink/releases) page, and check it against the
`.sha256` file next to it.

### Linux (x86-64)

```bash
tar xzf nvrlink-0.2.0-linux-x86_64.tar.gz
cd nvrlink-0.2.0-linux-x86_64
./nvrlink
```

The FFmpeg libraries it needs are bundled in `lib/`. For hardware decoding you need
**libva** and a VA-API driver from your distribution:
- Debian/Ubuntu: `libva2 libva-drm2` plus `intel-media-va-driver`, `mesa-va-drivers` or
  `nvidia-vaapi-driver`
- Arch: `libva` plus the matching driver

Without them nvrlink falls back to software decoding. Alert sounds use ALSA
(`libasound2`), which every desktop distribution already has.

### macOS (Apple Silicon)

Unzip `nvrlink-0.2.0-macos-arm64.zip`. The app isn't notarised, so clear the download
quarantine once, then open it as usual:

```bash
xattr -dr com.apple.quarantine nvrlink.app
open nvrlink.app
```

### Windows (x86-64)

Unzip `nvrlink-0.2.0-windows-x86_64.zip`, keep the DLLs next to `nvrlink.exe`, and
double-click `nvrlink.exe`. Windows SmartScreen may warn about an unsigned app the first
time.

### Checking a download

Each archive has a `.sha256` file and signed build provenance from GitHub Actions:

```bash
gh attestation verify nvrlink-0.2.0-linux-x86_64.tar.gz --repo mruiz42/nvrlink
```

## Usage

Start `nvrlink` and sign in with your NVR's (or camera's) address, user and password. Leave
**Channels** empty to show every channel. Tick **Remember password** to skip this next
time.

**Several devices:** **+ Add device** in the sidebar (or **⚙ Settings → Devices**) signs in
to another recorder or camera. Each recorder gets a group in the sidebar; stand-alone
cameras share one called **Devices**. Remembered devices stay listed when signed out:
double-click one to sign in. Devices with a saved password connect at start. Sign out,
Reconnect and Remove are in **⚙ Settings → Devices**.

**Live view:**
- Pick a layout from the toolbar.
- Drag tiles to rearrange them, or drag a camera from the sidebar onto a tile.
- Drop a tile on the sidebar, or right-click it, to remove it from the grid.
- Right-click a tile to pin it to HD or SD.
- **←** / **→** change page.
- Click a tile, or a camera in the sidebar, to select it. **🔈** in the toolbar turns sound on for the selected camera,
  with a volume slider next to it.
- Double-click a tile (or a camera in the sidebar) to watch that camera alone. There, scroll (or pinch) to zoom, drag
  to move around, and **Snapshot** saves the picture to `Pictures/nvrlink`. Double-click
  again or press Esc to go back.
- **Pan and tilt:** select a camera that can move (click it, or watch it alone) and hold
  an arrow on its picture to turn it; let go to stop. In the single-camera view the arrow
  keys work too. The toolbar has the speed and a **Presets** menu to go to a saved
  position or save the current one.
- **Talk:** select a camera with a speaker and hold the 🎙 button on its picture (or hold
  **T**) to speak through it; let go to stop.
- **Save clip ▾** in the toolbar saves the last 30 s, 2 min or 5 min of the selected
  camera.

**Playback:** press **⟲ Playback** in the toolbar.
- Pick a day in the calendar (days with footage are marked). Every camera on screen
  plays that day in sync.
- Click or drag on the timeline to jump; scroll over it to zoom.
- ⏪ / ⏩ skip 30 s; 1× to 8× set the speed.
- Coloured marks are events: red for a person, purple for a vehicle, orange for an animal,
  yellow for motion. The ■ buttons show or hide each kind, and ◀ Event / Event ▶ jump to
  the previous or next one.
- **🔔** opens the event list: click an event to watch that camera on its own, and
  **↑** / **↓** step through the events of every camera. **‹ Back to grid** (or Esc)
  returns to the layout at the same moment.
- Playback has its own layout, one camera to start with (**←** / **→** switch camera);
  pick a bigger layout to play several cameras in step. Playing many at once is heavy
  for a recorder, especially faster than 1×.
- **Saving clips:** mark a start and an end (**I** / **O**, or the buttons) and press
  **Save clip**, or right-click an event and choose **Save clip** (the event with 5 s
  either side). Without marks, a minute around the playhead is saved. Clips are at most
  an hour long.
- **● Live** goes back to live view.

**Clips** download in HD from the recorder, many times faster than real time, and are
saved as MP4 without re-encoding to `Movies/nvrlink` on macOS (`Videos/nvrlink` on Windows
and Linux). One saves at a time; the toolbar shows the progress, **Cancel**, and **Show**
when it's done.

**Alerts:** while nvrlink is open, a detection makes the camera's tile flash and adds it
to the list behind **🔔**. Click an alert to watch that camera. Desktop notifications and a chime
can be switched on or off, and alerts filtered by kind, in **⚙ Settings → Alerts**. Each
camera can have alerts off or its own choice of kinds there too; the **bell** at the end
of a camera's row in the sidebar mutes or unmutes it in one click (muted cameras show a
crossed bell). Plain motion is off by default.

**Settings (⚙):** devices (add, sign in or out, reconnect, remove; each one's encryption
and any encryption exception), stream quality and hardware decoding, what tiles show, and
alerts. Changes apply at once and are remembered.

### Command-line options

All optional. They fill in the sign-in form, or set how nvrlink starts.

```bash
nvrlink --host 192.0.2.10 --user admin --channels 0-7
nvrlink --host 192.0.2.20 --stream main --playback
```

| Option | Meaning |
|---|---|
| `--host <IP>` | NVR or camera address |
| `--port <PORT>` | Native port (default `9000`) |
| `--user <USER>` | Username (default `admin`) |
| `--channels <LIST>` | Channels to offer, e.g. `0,2,5` or `0-7` (default: all) |
| `--stream sub\|main` | Stream quality for the grid (default `sub`) |
| `--playback` | Start in playback |
| `--layout <PRESET>` | Start with a layout: `1 4 6 8 9 10 13 16 25` |
| `--page <N>` | Start on page N |
| `--fresh` | Ignore the saved layout |
| `--hw auto\|off` | Hardware decoding on or off (default `auto`) |
| `--allow-unencrypted` | Accept every device that won't use AES, for this run (old firmware; see below) |

For scripts, `NVRLINK_PASSWORD` together with `--host` signs in without the window
prompt.

## Privacy and security

- **Your password:**
  - It's never logged or written to nvrlink's own files.
  - If you tick **Remember password**, it's stored in your operating system's keychain
    (Keychain on macOS, Credential Manager on Windows, Secret Service on Linux), and
    nowhere else.
  - The keychain entry is deleted when you sign out, when the device rejects it, or the
    next time nvrlink starts after 14 days without a sign-in.
- **Wrong passwords:** if the device rejects the password, nvrlink stops every connection
  and asks again, instead of retrying. Reolink devices lock the account after a few wrong
  attempts.
- **Encryption:** nvrlink only uses connections the device encrypts with AES. If a device
  won't, nvrlink stops before sending anything derived from your password, and the sign-in
  window offers **Connect without encryption** for that device, spelling out the risk.
  Tick **Remember for this device** to not be asked again for that address and port; the
  exception is listed in **⚙ Settings → Devices** (**Remove exception**) and goes with the
  device. Other devices still have to encrypt. `--allow-unencrypted` accepts every device
  for one run. Use either only on a network you trust, because video and commands then
  travel readable.
- **Video encryption:** some devices encrypt commands but not video (plain AES rather than
  full AES). **⚙ Settings → Devices** shows 🔒 Encrypted only when the video is encrypted
  too, and "⚠ Video not encrypted" otherwise; their tiles show the warning as well.
- **Use a strong, unique password.** The protocol's login can be brute-forced offline by
  someone who records it on your network. Keep port 9000 off the internet: use a trusted
  LAN or a VPN.
- **Saved settings:** nvrlink keeps each device's address, user name and channel list,
  the layouts and settings in your OS's app-data folder.
- **No telemetry:** nvrlink connects only to the devices you add. Its one internet request
  is when you click **Download** in **⚙ Settings → AI labels**: it fetches that model file
  over HTTPS from this project's `models-v1` GitHub release (sending only
  `nvrlink/<version>` as its user agent) and checks it against a SHA-256 built into the
  app before using it. **Load model file…** needs no internet at all.
- **AI labels run locally:** frames go only to the detector on your computer, never over
  the network.
- **Logs:**
  - nvrlink writes a log of each run (never your password) to `~/Library/Logs/nvrlink`
    (macOS), `%LOCALAPPDATA%\nvrlink\logs` (Windows) or `~/.local/state/nvrlink`
    (Linux), keeping the previous run's as `nvrlink.prev.log`.
  - `RUST_LOG=trace` logs contain protocol data, including login hashes, so don't post
    them publicly.
  - `NVRLINK_PASSWORD` is visible to other programs running as your user, so prefer the
    sign-in window.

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

To work on the interface without a recorder, generate test-pattern clips and replay them:

```bash
ci/make-test-clips.sh                 # writes probe-out/Camera_1..7.h264 (needs ffmpeg, ffprobe)
cargo run -p nvrlink -- --file probe-out/Camera_1.h264 --file probe-out/Camera_2.h264
```

## Roadmap

- **0.6.1:** AI label extras: detection boxes on tiles, alert thumbnails, detection zones,
  finer tuning

## License

nvrlink is licensed under the **GNU Affero General Public License v3.0 or later**.

The protocol implementation comes from [neolink](https://github.com/QuantumEntangledAndy/neolink)
via [bairelay](https://github.com/mgc8/bairelay) (AGPL-3.0-or-later). Release builds bundle
FFmpeg under the LGPL 2.1 or later. See [NOTICE.md](NOTICE.md) for details and source links.
