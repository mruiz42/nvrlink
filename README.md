# nvrlink

**Watch and manage your Reolink NVR and cameras from your desktop.** Live view, playback,
clips, alerts and two-way talk in one fast window, on Linux, macOS and Windows, with no
cloud account and nothing leaving your network.

> **Unofficial.** nvrlink is an independent project. It is not affiliated with or endorsed
> by Reolink. "Reolink" is a trademark of its owner and is used only to describe
> compatibility.

## What you can do

- **Watch all your cameras at once** in a grid you arrange by dragging, from 1 to 25 per
  page, or one camera full-size with zoom and snapshots.
- **Several devices together:** an NVR and stand-alone cameras side by side.
- **Play back recordings** of every camera in sync, with a calendar, a timeline and the
  recorded events (person, vehicle, animal, motion) to jump between.
- **Save clips** as MP4, from playback or the last few minutes of live video, in HD.
- **Get alerts** while nvrlink is open: the tile flashes, a desktop notification, an
  optional chime. Choose which kinds and which cameras; mute one with a click.
- **Smarter alerts for cameras without AI** (optional): nvrlink can check their motion
  events on your computer and tell a person or a car from wind and shadows.
- **Pan, tilt and talk** on cameras that support them.
- **Sound** from the selected camera.
- **Light and fast:** video is decoded on your graphics card, and only what's on screen is
  streamed.
- **Private:** connects straight to your devices, encrypted; no cloud, no account, no
  telemetry.

The goal: for everyday use you shouldn't need the official app. See the
[Roadmap](#roadmap) for what's coming.

## Install

Download the file for your system from the
[Releases](https://github.com/mruiz42/nvrlink/releases) page.

- **Windows (64-bit):** unzip `nvrlink-<version>-windows-x86_64.zip`, keep the files
  together, and double-click `nvrlink.exe`. Windows may warn about an unsigned app the
  first time: **More info → Run anyway**.
- **macOS (Apple Silicon):** unzip `nvrlink-<version>-macos-arm64.zip`. The app isn't
  notarised yet, so the first time run this once in Terminal, then open it as usual:
  ```bash
  xattr -dr com.apple.quarantine nvrlink.app
  ```
- **Arch Linux:** install `nvrlink-bin` (or `nvrlink-git`) from the AUR.
- **Other Linux (x86-64):** unpack `nvrlink-<version>-linux-x86_64.tar.gz` and run
  `./nvrlink` inside it. For hardware video decoding, install your distribution's VA-API
  driver (Debian/Ubuntu: `intel-media-va-driver`, `mesa-va-drivers` or
  `nvidia-vaapi-driver`); without it nvrlink still works, using the CPU.

<details>
<summary>Checking a download</summary>

Each file has a `.sha256` checksum next to it, and signed build provenance from GitHub
Actions:

```bash
gh attestation verify nvrlink-<version>-linux-x86_64.tar.gz --repo mruiz42/nvrlink
```
</details>

## Getting started

1. Open nvrlink.
2. Type your NVR's (or camera's) **address**, **user** and **password**, and tick
   **Remember password** if you like.
3. Your cameras appear. Double-click one to watch it alone; press **⟲ Playback** to watch
   recordings; **⚙** opens the settings.

To add another NVR or camera, click **+ Add device** in the sidebar.

## Using nvrlink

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

**AI labels (optional):** cameras without built-in AI only report "motion", so wind,
shadows and rain set them off. In **⚙ Settings → AI labels**, click **Download** (about
36 MB, once) and tick **Label motion with nvrlink's detector**: nvrlink then looks at those
motion events itself and labels them Person, Vehicle or Animal, so you're only alerted
for what you care about. It runs on your computer; no video leaves it. For each camera,
**⚙ Settings → Alerts → Labels from** chooses whose labels to trust (the camera's own AI,
nvrlink's, or both), and you can make it stricter or looser with **Sensitivity**.

**AI labels you can trust:** when nvrlink labels a motion event, you can see why and
change how strict it is.
- **Boxes on the picture.** Turn on **Show detection boxes on tiles** (⚙ Settings → AI
  labels) and a tile shows what the last check found for ten seconds: solid boxes for
  what counted, grey dashed ones for what didn't, with the reason ("not moving", "too
  small", "low score").
- **Pictures in the alert list.** An alert nvrlink labelled shows a small picture of what
  it saw. Click it to enlarge it, read the list of boxes, and **Save PNG** (boxes included)
  to `Pictures/nvrlink`.
- **Tune AI** is a tab next to Alerts in the right panel. Select a camera and pick Low,
  Normal, High or **Custom** (how sure the detector must be, how big the object must be and
  how far it must move, for people, vehicles and animals separately), which labels count,
  and whether checks of a camera that isn't on screen use its sub-stream or main stream.
  **Test now** checks the camera right away and shows the result, so you can try a change
  without waiting for an event.
- **Always watch** (per camera, in Tune AI) is for a camera whose own motion detection
  misses things: nvrlink watches its picture for movement itself, a few times a second, and
  runs a check when it sees some. It only starts checks; it never raises plain motion
  alerts. Up to four cameras per device; ⚙ Settings → AI labels shows what it costs.
- **Before and after.** nvrlink keeps the last second or so of each camera that uses its
  labels, so a check also sees what came into view just before the alert. Small, far-away
  objects are checked closer up (both switchable under ⚙ Settings → AI labels).
- **Speed.** ⚙ Settings → AI labels sets how many processor threads the detector may use
  (Auto is half your cores, at most 4).
- **The log.** Every check is written to nvrlink's log file, one line for the verdict and
  one per picture with its boxes, so a surprising alert (or a missing one) can be
  explained afterwards. Switch it off in the same place.

**Pan/tilt and talk buttons** only appear on cameras that can do it. If nvrlink gets a
camera wrong, set it to **Always show** or **Never show** in **⚙ Settings → Devices →
Controls**.

**Settings (⚙):** devices (add, sign in or out, reconnect, remove; each one's encryption
and any encryption exception), stream quality and hardware decoding, what tiles show,
alerts and AI labels. Changes apply at once and are remembered.

## Privacy and security

**In short:** nvrlink talks only to your own devices, encrypted by default, and has
no cloud, account or telemetry. Your password stays in your system's keychain (if you ask
it to remember it). The one optional internet request is downloading the AI model, when
you click Download.

<details>
<summary>Details</summary>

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

</details>

## Roadmap

The aim is that for common tasks you don't need to open the official app.

- **Next (0.6.1): camera detection settings from nvrlink:** motion sensitivity and zones,
  AI sensitivity and delay, per camera; plus detection boxes on the picture and alert
  thumbnails for nvrlink's own labels.
- **Later:** more of the everyday settings and tasks of the official client, release by
  release, leaving out what few people need.

Ideas and bug reports are welcome in the
[issues](https://github.com/mruiz42/nvrlink/issues).

## For developers and power users

### How it works

nvrlink talks to your recorder directly over Reolink's native protocol (port 9000), the
same one the official apps use; you don't need RTSP or vendor software. Video is decoded
on the GPU (VA-API on Linux, VideoToolbox on macOS, D3D11VA on Windows, with automatic
software fallback) and drawn straight to the screen. One connection per recorder carries
every camera, playback and alerts, since recorders accept only a few. The optional AI
labels use the YOLOX object detector (Apache-2.0), run locally by the pure-Rust `tract`.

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

### Building from source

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

## License

nvrlink is licensed under the **GNU Affero General Public License v3.0 or later**.

The protocol implementation comes from [neolink](https://github.com/QuantumEntangledAndy/neolink)
via [bairelay](https://github.com/mgc8/bairelay) (AGPL-3.0-or-later). Release builds bundle
FFmpeg under the LGPL 2.1 or later. See [NOTICE.md](NOTICE.md) for details and source links.
