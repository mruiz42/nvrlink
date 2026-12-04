<div align="center">

<img src="assets/nvrlink.png" width="88" alt="nvrlink icon">

# nvrlink

Watch your Reolink cameras and NVR on your computer.

Live view, playback, alerts, and saved clips — no cloud account, no vendor app,
and no RTSP setup.

[![Latest release](https://img.shields.io/github/v/release/mruiz42/nvrlink?label=release&color=2ea44f)](https://github.com/mruiz42/nvrlink/releases)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue)](LICENSE)
[![macOS](https://img.shields.io/badge/macOS-Apple%20Silicon-111111)](https://github.com/mruiz42/nvrlink/releases)
[![Linux](https://img.shields.io/badge/Linux-x86__64-f05a28)](https://github.com/mruiz42/nvrlink/releases)
[![Windows](https://img.shields.io/badge/Windows-x86__64-0078d4)](https://github.com/mruiz42/nvrlink/releases)

</div>

> **Unofficial.** nvrlink is an independent project. It is not affiliated with or endorsed
> by Reolink. "Reolink" is a trademark of its owner and is used only to describe
> compatibility.

<p align="center">
  <img src="assets/readme/live.png" width="920" alt="nvrlink live view: a sidebar of cameras on the left and a 2×2 grid of camera pictures filling the window.">
  <br>
  <em>Several cameras at once. The pictures are stock photos used as mock footage.</em>
</p>

<p align="center">
  <img src="assets/readme/playback.png" width="920" alt="nvrlink playback: one camera filling the window, an event list on the right, and a timeline of detections underneath.">
</p>

## Get started

1. [Download](https://github.com/mruiz42/nvrlink/releases) the app for your computer.
2. Open it and sign in with your recorder's (or camera's) address, user name, and
   password. Tick **Remember password** if you want to skip that next time.
3. Your cameras appear in the sidebar. Pick a layout and start watching.

You can add more than one device: an NVR and a stand-alone camera side by side.
Everything lines up on one timeline in your computer's time zone.

## Live view

- Choose a layout from the toolbar (1, 2×2, 3×3, and larger grids).
- Drag cameras from the sidebar onto tiles, or drag tiles to rearrange them.
- Click a tile to select it. The speaker button plays sound from that camera.
- Double-click a tile to watch it alone. Scroll to zoom, drag to move around, and
  **Snapshot** saves a still to your Pictures folder.
- Cameras that can move get a pan/tilt pad, arrow keys, speed, and presets.
- **Save clip** grabs the last 30 seconds, 2 minutes, or 5 minutes of the selected
  camera.

Only the cameras on screen stream, so flipping pages stays light on the recorder.
nvrlink reconnects on its own if a camera drops, and empty NVR channels are marked
clearly.

## Playback

Press **Playback** in the toolbar.

- Pick a day in the calendar. Days with footage are marked.
- Click or drag the timeline to jump. Events show as coloured marks: person,
  vehicle, animal, or motion.
- Click an event in the list to watch that camera. ↑ / ↓ steps through them.
- Mark a start and an end, then **Save clip**, or right-click an event to save it
  with a few seconds either side.

Clips download from the recorder in HD, much faster than real time, and are saved
as MP4 without re-encoding.

## Alerts

While nvrlink is open, a detection can:

- flash the camera's tile
- appear in the alert list behind the bell button
- show a desktop notification
- play a short chime

Turn kinds and cameras on or off in Settings. Plain motion is off by default, since
trees and headlights trigger it often.

## Download

Builds are on the [releases page](https://github.com/mruiz42/nvrlink/releases).

**Mac** (Apple Silicon). Unzip, then clear the download quarantine once and open the
app:

```bash
xattr -dr com.apple.quarantine nvrlink.app
open nvrlink.app
```

**Linux** (64-bit). Unpack the archive and run `nvrlink`. The FFmpeg libraries it
needs are in `lib/`. For hardware decoding, install your distribution's VA-API
driver (Intel, AMD, or NVIDIA). On Arch Linux, `nvrlink-bin` and `nvrlink-git` are
in the AUR.

**Windows** (64-bit). Unzip and run `nvrlink.exe`, keeping the DLLs next to it.
These builds are produced automatically; reports from real Windows PCs are welcome.

Each archive has a `.sha256` file. You can also check the signed build provenance:

```bash
gh attestation verify nvrlink-0.5.0-linux-x86_64.tar.gz --repo mruiz42/nvrlink
```

## Privacy

- Passwords are never written to nvrlink's own files. If you remember one, it goes
  in your system keychain and nowhere else.
- Connections are encrypted with AES by default. Old cameras that refuse encryption
  need an explicit flag; see [DEVELOPMENT.md](DEVELOPMENT.md).
- nvrlink talks only to the address you give it. No telemetry, no cloud.
- A log of each run (never your password) is kept next to your other app data.

## What's next

- **0.5.1:** talk through a camera's speaker, and find devices on your network
- **0.6.0:** label motion on cameras that don't have built-in AI detection

## Building it yourself

See [DEVELOPMENT.md](DEVELOPMENT.md) for how to build, run the tests, and where the
code lives.

## License

[GNU Affero General Public License v3.0](LICENSE) or later. Third-party notices,
including the protocol library and FFmpeg, are in [NOTICE.md](NOTICE.md).

The README screenshots use [Unsplash](https://unsplash.com) photos as stand-in
camera footage.
