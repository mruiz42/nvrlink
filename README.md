<div align="center">

<img src="assets/nvrlink.png" width="88" alt="nvrlink icon">

# nvrlink

Live view, playback and alerts for your Reolink NVR, on your computer.

[![Latest release](https://img.shields.io/github/v/release/mruiz42/nvrlink?label=release&color=2ea44f)](https://github.com/mruiz42/nvrlink/releases)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue)](LICENSE)
[![macOS](https://img.shields.io/badge/macOS-Apple%20Silicon-111111)](https://github.com/mruiz42/nvrlink/releases)
[![Linux](https://img.shields.io/badge/Linux-x86__64-f05a28)](https://github.com/mruiz42/nvrlink/releases)
[![Windows](https://img.shields.io/badge/Windows-x86__64-0078d4)](https://github.com/mruiz42/nvrlink/releases)

</div>

<p align="center">
  <img src="assets/readme/live.png" width="920" alt="nvrlink showing four cameras at once, with the camera list on the left.">
</p>

> **Unofficial.** Not affiliated with or endorsed by Reolink. "Reolink" is a trademark of
> its owner, used only to describe compatibility.

## Get started

1. [Download nvrlink](#download) for your computer. **On a Mac,** the first start needs
   [one extra step](#first-start-on-a-mac).
2. Enter your NVR's (or camera's) **address**, **user** and **password**.
3. Your cameras appear. That's it.

nvrlink connects straight to your devices, encrypted. No cloud, no account.

## Watch

- **Pick a layout** in the toolbar. Drag cameras from the sidebar onto tiles.
- **Double-click** a camera to watch it alone. Scroll to zoom, **Snapshot** to save a picture.
- **🔈** turns on sound for the selected camera.
- **Pan, tilt and talk** appear on cameras that can do them: hold an arrow, or hold 🎙.

<details>
<summary>More</summary>

- Drag tiles to rearrange them. Drop one on the sidebar, or right-click it, to remove it.
  **←** / **→** change page.
- Right-click a tile to pin it to HD or SD.
- In the single view, drag to move around; double-click or Esc goes back. Snapshots go to
  `Pictures/nvrlink`.
- Pan and tilt: the arrow keys work in the single view; the toolbar has the speed and a
  **Presets** menu. Talk: hold **T** as well as 🎙.
- What a pan/tilt camera does by itself is in the **Presets** menu too: the guard point it
  returns to, its patrols, auto-tracking and calibrating. New patrols can't be set up here.
- Optical zoom and focus: **Lens ▾** in the single view, on cameras with a lens that moves.
- **Siren…** in the single view sounds the camera's siren once, after asking, on cameras that
  have one.
- **Save clip ▾** saves the last 30 seconds, 2 minutes or 5 minutes of the selected camera,
  in HD.
- If pan, tilt or talk shows up on the wrong camera, set it to **Always show** or **Never
  show** in **⚙ Settings → Devices → Controls**.
- To add another NVR or camera, click **+ Add device** in the sidebar.
- **⚙ Settings → Devices** shows the disks or card in each device, and how full they are,
  and its clock, which **Set to this computer's time** sets. **Restart…** there restarts the
  device, after asking. **Users…** lists who can sign in to it; an administrator can add and
  delete users there, and change their passwords.

</details>

## Play back

<p align="center">
  <img src="assets/readme/playback.png" width="920" alt="Playback of one camera: a calendar of days with footage, a timeline with coloured event marks, and the list of person, vehicle, animal and motion events.">
</p>

- Press **⟲ Playback** and pick a day. Days with footage are marked.
- The coloured marks on the timeline are events: **red** person, **purple** vehicle,
  **orange** animal, **yellow** motion. Click one to jump to it.
- Mark a start and end (**I** / **O**) and press **Save clip** to save an MP4.

<details>
<summary>More</summary>

- Drag on the timeline to jump. Scroll or pinch over it to zoom in on the pointer; scroll
  sideways (or Shift and the wheel) to move along.
- Between two recordings, a click plays the nearest one on that camera's row; hover to see
  which. On a wide event mark, a click plays that moment, and its left edge the start.
- ⏪ / ⏩ skip 30 seconds, 1× to 8× set the speed. ◀ Event / Event ▶ jump between events;
  the ■ buttons hide a kind.
- **🔔** lists the events of the cameras on screen. Click one to play it, **↑** / **↓** to
  step through them. In a grid, double-click one to watch that camera alone, and
  **‹ Back to grid** (or Esc) to return.
- Events close together (at most 45 seconds apart, on any camera on screen) are one row, a
  **Moment**. Click it to play them one after another without the time between, each on its
  own camera; double-click to watch each camera alone. The bar above the timeline jumps
  between them, the row's arrow lists them, and **Leave Moment** (or Esc) plays on as usual.
- On a camera that records only events, each clip is one row and one mark, with everything
  seen in it. When it ends, the next one starts at once.
- In a grid, a camera with nothing recorded at that time says when its footage goes on.
  A time without footage on any of them is skipped.
- Playback opens on one camera; **←** / **→** switch. A bigger layout plays several in step,
  which is heavy for a recorder, especially above 1×.
- Right-click an event and choose **Save clip** to save it with 5 seconds either side.
  Without marks, a minute around the playhead is saved. Clips are up to an hour, download
  in HD faster than real time, and go to `Movies/nvrlink` on macOS (`Videos/nvrlink`
  elsewhere).
- **⚙ Settings → Video → Keep event clips on this computer** downloads the events of the day
  you look at in the background, so that picking one plays it at once. Those on your computer
  have a small disk in the list. Above 1×, SD still comes from the recorder.
- **● Live** goes back to live view.

</details>

## Alerts

<p align="center">
  <img src="assets/readme/alerts.png" width="920" alt="Two cameras, with a list of alerts on the right: a vehicle and a person on the Driveway camera, each with a small picture.">
</p>

- When a camera detects something, its tile flashes and the alert appears behind **🔔**.
- Click an alert to watch that camera.
- Turn on desktop notifications or a chime, and choose which cameras and kinds alert you,
  in **⚙ Settings → Alerts**.

## Camera settings

> **Experimental.** Changing a camera or device from nvrlink is new and has been tried on few
> models so far. That includes its lens, guard point, patrols, siren, clock, users and
> restarting it. If something doesn't work on yours, please
> [open an issue](https://github.com/mruiz42/nvrlink/issues).

- **⚙ Settings → Cameras** (or right-click a camera and choose **Camera settings…**) changes
  the camera itself: detection sensitivity, lights, picture, recording, and the resolution,
  frame rate, bitrate and codec of its streams (which changes its recordings too).
- Also what the camera does by itself when it detects something (email, FTP, Reolink's app,
  siren), its volume, and a battery camera's charge and motion sensor.
- Only what your camera reports is shown, and every change is checked with the camera.

## AI labels

<img src="assets/readme/ai.png" width="340" align="right" alt="The detection window: the camera picture with boxes around cars and a person, and the list of what was found, with scores.">

Cameras without built-in AI only report "motion", so wind, shadows and rain set them off.
nvrlink can check those events itself and label them **Person**, **Vehicle** or
**Animal**, on your computer. No video leaves it.

Turn it on in **⚙ Settings → AI labels**: click **Download** (about 36 MB, once), then tick
**Label motion with nvrlink's detector**.

You can see why it decided: click an alert's picture for the boxes and scores, or turn on
**Show detection boxes on tiles**.

<details>
<summary>More</summary>

- **⚙ Settings → Alerts → Labels from** chooses whose labels to trust per camera: the
  camera's own AI, nvrlink's, or both. **Sensitivity** makes that stricter or looser.
- On tiles, solid boxes are what counted; grey dashed ones are what didn't, with the reason
  ("not moving", "too small", "low score").
- **Tune AI** (the tab next to Alerts) sets, per camera and for people, vehicles and
  animals separately, how sure, how big and how far moving something must be. **Test now**
  checks the camera immediately.
- **Always watch** is for a camera whose own motion detection misses things. nvrlink
  watches its picture and runs a check when it sees movement. Up to four cameras per
  device.
- Every check is written to the log, so a surprising alert can be explained afterwards.

</details>

<br clear="right">

## Download

Get the latest from the [releases page](https://github.com/mruiz42/nvrlink/releases).

- **Windows (64-bit):** unzip and run `nvrlink.exe`. If Windows warns about an unsigned app:
  **More info → Run anyway**.
- **macOS (Apple Silicon):** open the `.dmg` and drag nvrlink onto Applications, then see
  [First start on a Mac](#first-start-on-a-mac). A `.zip` of the same app is on the release
  if you prefer to unzip it.
- **Arch Linux:** `nvrlink-bin` (or `nvrlink-git`) from the AUR.
- **Other Linux (x86-64):** unpack the `.tar.gz` and run `./nvrlink`. For hardware video
  decoding, install your VA-API driver (Debian/Ubuntu: `intel-media-va-driver`,
  `mesa-va-drivers` or `nvidia-vaapi-driver`).

Each download has a `.sha256` checksum and signed build provenance:
`gh attestation verify <file> --repo mruiz42/nvrlink`.

### First start on a Mac

nvrlink isn't notarised by Apple yet, so macOS blocks it the first time. Run this once in
Terminal, then open it as usual:

```bash
xattr -dr com.apple.quarantine /Applications/nvrlink.app
```

Or without Terminal: open nvrlink once, let macOS block it, then go to **System Settings →
Privacy & Security** and click **Open Anyway**. On macOS 14 and older you can also
right-click nvrlink in Applications and choose **Open**.

## Privacy

nvrlink talks only to your own devices, encrypted, with no cloud, account or telemetry. A
remembered password stays in your system's keychain. The only internet request is the AI
model download, when you click Download.

Footage stays on the recorder unless you save a clip or turn on **Keep event clips on this
computer**. Those clips are not encrypted.

How it handles passwords, encryption and logs, and how to report a security problem:
[SECURITY.md](SECURITY.md).

## What's next

The aim: for everyday tasks, you shouldn't need the official app. Next up is
the rest of the camera settings (detection zones, the name and time in the picture, and
recording schedules), then device setup.

Questions, ideas and bugs: [open an issue](https://github.com/mruiz42/nvrlink/issues).
To build it yourself or help out: [DEVELOPMENT.md](DEVELOPMENT.md) and
[CONTRIBUTING.md](CONTRIBUTING.md).

## License

[GNU Affero General Public License v3.0](LICENSE) or later.

The protocol implementation comes from [neolink](https://github.com/QuantumEntangledAndy/neolink)
via [bairelay](https://github.com/mgc8/bairelay) (AGPL-3.0-or-later). Release builds bundle
FFmpeg under the LGPL 2.1 or later. See [NOTICE.md](NOTICE.md) for details and source links.

---

<sub>Screenshot photos, all public domain: <a href="https://commons.wikimedia.org/wiki/File:TGSIs_in_car_park_driveway_Townsville_104_9310.jpg">car park</a> by John Robert McPherson (CC0), <a href="https://commons.wikimedia.org/wiki/File:Big_dog_in_backyard.jpg">dog</a> by Leon Brooks, <a href="https://commons.wikimedia.org/wiki/File:Black-tailed_buck_by_night_(7000602924).jpg">deer at night</a> by the U.S. Fish and Wildlife Service, <a href="https://commons.wikimedia.org/wiki/File:Garden_on_the_Stoop_(Unsplash).jpg">porch</a> by Annie Spratt (CC0). They play from files, so some screenshots show "Files" or example addresses where your recorder would be. Details in <a href="assets/readme/SOURCES.md">assets/readme/SOURCES.md</a>.</sub>
