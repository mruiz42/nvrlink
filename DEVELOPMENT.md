# Developing nvrlink

Notes for building, testing, and finding files. The [README](README.md) is the
guide for people using the app.

## Building

Rust 1.95 or newer, a C toolchain, and `clang` (for the FFmpeg bindings).

```sh
# Use your system's FFmpeg 9.x…
cargo build --release -p nvrlink

# …or build the same minimal, LGPL-only FFmpeg the releases ship with:
ci/ffmpeg/build.sh ffmpeg-dist        # Linux/macOS; needs nasm and libva headers on Linux
ci/package.sh ffmpeg-dist             # builds and packages into dist/
```

On Windows, use `ci/package.ps1` against a prebuilt LGPL FFmpeg (see
`.github/workflows/build.yml` and [NOTICE.md](NOTICE.md)).

Debug switches:

- `NVRLINK_HWACCEL=vaapi|cuda|videotoolbox|d3d11va|dxva2|none`
- `RUST_LOG=debug` (or `trace` — traces can include protocol data; don't post them publicly)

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
| `--stream sub\|main` | Stream quality for the grid (default: Settings / Auto) |
| `--playback` | Start in playback |
| `--layout <PRESET>` | Start with a layout: `1 4 6 8 9 10 13 16 25` |
| `--page <N>` | Start on page N |
| `--fresh` | Ignore the saved layout |
| `--hw auto\|off` | Hardware decoding on or off (default `auto`) |
| `--allow-unencrypted` | Accept devices that won't use AES (old firmware; trusted LAN only) |
| `--file <PATH>` | Replay a probe recording (needs `<name>_index.jsonl` next to it) |

For scripts, `NVRLINK_PASSWORD` together with `--host` signs in without the window
prompt. Prefer the sign-in window when you can: the env var is visible to other
programs running as your user.

## Working without a recorder

```bash
ci/make-test-clips.sh                 # writes probe-out/Camera_1..7.h264 (needs ffmpeg, ffprobe)
cargo run -p nvrlink -- --file probe-out/Camera_1.h264 --file probe-out/Camera_2.h264
```

`nvrlink-probe` (`cargo run -p nvrlink-probe -- --help`) logs in, lists channels, and
records a few seconds from each. Subcommands cover connections, shared sessions,
clips, PTZ, and replay.

## Layout

- `crates/app`: the GUI (eframe/egui, wgpu video tiles, rodio for sound)
- `crates/bc`: Reolink Baichuan protocol (vendored bairelay-neolink-core)
- `crates/video`: decode (HW + software), AAC/ADPCM audio, MP4 remux for clips
- `crates/probe`: device diagnostics CLI

## Logs and saved files

Each launch writes a log, and keeps the previous one as `nvrlink.prev.log`:

- macOS: `~/Library/Logs/nvrlink`
- Linux: `~/.local/state/nvrlink`
- Windows: `%LOCALAPPDATA%\nvrlink\logs`

Settings and layouts live in the OS app-data folder. Snapshots go to
`Pictures/nvrlink`. Clips go to `Movies/nvrlink` on macOS, or `Videos/nvrlink`
elsewhere.

## App icon

- Source: `assets/nvrlink.png` (256×256) — also used in the README and AUR packages
- Window / taskbar: `crates/app/assets/icon-32.rgba` (raw 32×32 RGBA)
- macOS packaging builds `AppIcon.icns` from the PNG when `sips` and `iconutil` are
  available (`ci/package.sh`)

## Security notes for developers

- nvrlink only uses AES-encrypted connections by default (`login_require_aes`).
  `--allow-unencrypted` is for old firmware on a network you trust.
- Keep port 9000 off the public internet.
- Don't commit captures that include login hashes or passwords.
