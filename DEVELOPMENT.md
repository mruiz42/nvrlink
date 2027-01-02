# Developing nvrlink

How the app is built, the command-line options, and how the pictures in the README
were taken.

## How it works

nvrlink talks to your recorder directly over Reolink's native protocol (port 9000), the
same one the official apps use; you don't need RTSP or vendor software. Video is decoded
on the GPU (VA-API on Linux, VideoToolbox on macOS, D3D11VA on Windows, with automatic
software fallback) and drawn straight to the screen. One connection per recorder carries
every camera, playback and alerts, since recorders accept only a few. The optional AI
labels use the YOLOX object detector (Apache-2.0), run locally by the pure-Rust `tract`.

## Command-line options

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
| `--allow-unencrypted` | Accept every device that won't use AES, for this run (old firmware; see [SECURITY.md](SECURITY.md)) |
| `--file <PATH>` | Replay a probe recording (`<name>.h264` plus `<name>_index.jsonl`) |
| `--screenshot <PATH>` | Save a PPM of the window after `--screenshot-after` seconds (default 5), then exit |
| `--open-panel alerts\|tune` | Open the right-hand panel on that tab |
| `--open-settings <SECTION>` | Open Settings on `devices`, `video`, `display`, `alerts`, `labels` or `about` |

For scripts, `NVRLINK_PASSWORD` together with `--host` signs in without the window
prompt.

`--screenshot` starts from default settings and does not write them back, so a shot
does not pick up or replace the layout of whoever last used the app.

## Building from source

You need Rust 1.95 or newer, a C toolchain and `clang` (for the FFmpeg bindings).

```bash
# Use your system's FFmpeg 9.x…
cargo build --release -p nvrlink

# …or build the same minimal, LGPL-only FFmpeg the releases ship with:
ci/ffmpeg/build.sh ffmpeg-dist        # Linux/macOS; needs nasm and libva headers on Linux
ci/package.sh ffmpeg-dist             # builds and packages into dist/
                                      # macOS: .dmg (drag into Applications) and .zip
```

`nvrlink-probe` (`cargo run -p nvrlink-probe -- --help`) is a diagnostic tool. It logs in,
lists the channels and records a few seconds from each, which helps with bug reports.

To work on the interface without a recorder, generate test-pattern clips and replay them:

```bash
ci/make-test-clips.sh                 # writes probe-out/Camera_1..7.h264 (needs ffmpeg, ffprobe)
cargo run -p nvrlink -- --file probe-out/Camera_1.h264 --file probe-out/Camera_2.h264
```

## The icon

`ci/make-icon.py` draws `assets/nvrlink.png` and the sizes under `assets/icon/` from one
geometry: a camera lens (white ring, dark body) on a blue rounded square, with a red
recording light on the ring. Below 64 px it leaves out the fine detail so small sizes stay
crisp. It needs no third-party modules. Run it again after changing the mark, then
`iconutil -c icns assets/icon/nvrlink.iconset -o assets/icon/nvrlink.icns` on macOS.
`ci/package.sh` rebuilds the `.icns` into the app bundle. The running window loads
`assets/icon/256.png`. The Windows `.exe` embeds `assets/icon/nvrlink.ico` (see
`crates/app/build.rs`).

## README screenshots

The pictures in the README are the real window, playing public-domain stills. The
stills, their authors and licences are in [assets/readme/SOURCES.md](assets/readme/SOURCES.md).
Nothing in this path connects to a recorder.

```bash
ci/readme-shots.sh
```

That encodes the stills (`ci/make-readme-clips.sh`, into `probe-out/`, which is not
committed), builds a debug `nvrlink`, and saves `live.png`, `playback.png`, `alerts.png`
and `ai.png` into `assets/readme/`, at most 1800 px wide. It needs a display, ffmpeg and
ffprobe, and for the two AI shots the detector model
(`ci/fetch-models.sh target/models`). It takes a couple of minutes. Keep the window
visible while it runs: a hidden window never paints, so its shot times out after 90 s.

The Driveway clip sways slowly, because the detector ignores anything that stands still.
`NVRLINK_FAKE_LABELS=1` injects a motion event on it and the real detector labels it;
`alerts.png` and `ai.png` are crops of those runs (the alert list, and the Detection
window `NVRLINK_FAKE_ENLARGE=1` opens).

Playback has no recordings when every channel is a file, so the timeline would be empty.
`NVRLINK_FAKE_PLAYBACK=1` (only with `--file`, and only when `--host` is absent) fills
the calendar, the timeline and the event list with a scripted day. It opens no connection.
The script sets it for the playback shot. `NVRLINK_FAKE_PLAYBACK=events` is a day of
cameras that record only events. Both have a burst of events 8 minutes before the playhead,
to play as a Moment (not in the first minutes of a day).

With it, **Settings → Video → Keep event clips on this computer** makes the clips of the
scripted events from the test clips, in a folder of its own (`event-clips-sample` beside the
real one). Picking a marked event plays that file; at its end there is no recorder to go on
from.

With `NVRLINK_FAKE_DEVICES=1`, Settings → Cameras shows an imaginary camera.
`NVRLINK_FAKE_VIEWER=1` signs in there as a user who may only look.
`NVRLINK_FAKE_CAMERA=refuses` makes it refuse every change.
Settings → Devices shows imaginary disks; **Restart…** there does nothing, or fails with
`NVRLINK_FAKE_RESTART=refuses`. The imaginary clocks there can be set, or refuse with
`NVRLINK_FAKE_CLOCK=refuses`. **Users…** there changes imaginary users, or none with
`NVRLINK_FAKE_USERS=refuses`; `NVRLINK_FAKE_VIEWER=1` is a user who may only look there too.

`NVRLINK_FAKE_LENS=1` gives the selected test clip an imaginary zoom lens.
`NVRLINK_FAKE_SIREN=1` gives it a siren that makes no sound, and `refuses` one that fails.
`NVRLINK_FAKE_PTZ=1` makes it a pan/tilt camera with presets, a guard point and patrols;
`refuses` takes no command, and `NVRLINK_FAKE_VIEWER=1` is a user who may only look.

Other `NVRLINK_FAKE_*` switches, for shots of the device list and the AI labels, are
described on `crates/app/src/fake.rs`.

## Logs

nvrlink writes a log of each run (never your password) to `~/Library/Logs/nvrlink`
(macOS), `%LOCALAPPDATA%\nvrlink\logs` (Windows) or `~/.local/state/nvrlink` (Linux),
keeping the previous run's as `nvrlink.prev.log`.

`RUST_LOG=trace` logs contain protocol data, including login hashes, so don't post
them publicly.
