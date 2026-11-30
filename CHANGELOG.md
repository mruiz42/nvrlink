# Changelog

## 0.2.0 (2026-11-30)

Playback of recordings, and signing in from the window.

### Playback
- **Recordings over the native protocol:** no RTSP, HTTP API or vendor tools. A calendar
  marks the days with footage; the timeline has a row per camera; scroll to zoom; click
  or drag to jump.
- **Every camera on screen plays in sync.** Play/pause, ±30 s and 1×/2×/4×/8× speed.
  Playback carries on into the next recording and the next day.
- **Motion and AI events** (person, vehicle, animal, motion) are coloured on the
  timeline. Filter them by kind, and step through them with ◀ Event / Event ▶.
- **● Live / ⟲ Playback** switch in the toolbar; `--playback` starts in playback.

### Sign-in and everyday use
- **Sign in from the window** (address, user, password, channels), with clear errors for
  unreachable devices and wrong passwords. `nvrlink` with no options now just works,
  including by double-click on macOS and Windows. Sign out from the toolbar.
- **Optional "Remember password":** kept only in the OS keychain (Keychain, Credential
  Manager, Secret Service). Deleted on sign-out, when the device rejects it, or the next
  time nvrlink starts after 14 days without a sign-in.
- **Incoming bandwidth** in the toolbar, and per camera on each tile.
- `--channels` is optional and defaults to every channel the device reports.

### Security
- **Encrypted connections are required.** nvrlink stops before sending the password hash
  if a device won't use AES. Tiles show 🔒 AES. Old cameras on a trusted network can be
  allowed with `--allow-unencrypted`.
- **A rejected password stops every connection.** It used to retry forever, which could
  lock the account if the password changed while nvrlink was running. Now nvrlink
  returns to the sign-in screen after one rejection, and logins take turns.
- **Only a real rejection forgets a saved password.** Other sign-in failures, such as a
  dropped connection, no longer count as a wrong password.
- **Logout without AES sends nothing.** The protocol's logout message carries the plain
  password, so nvrlink only sends it inside an AES session.
- **Updated quick-xml** to 0.42 (RUSTSEC-2026-0194 and RUSTSEC-2026-0195: denial of
  service from crafted XML). Media frames larger than 16 MiB are rejected, rather than
  buffered.
- **If saving to the keychain fails, the toolbar says so** instead of failing silently.
- **Supply chain:** CI runs `cargo audit`, and release archives carry signed build
  provenance (`gh attestation verify <file> --repo mruiz42/nvrlink`).

### Protocol crate and tools
- Fixes:
  - FullAes messages that encrypt only their first part keep the plaintext rest. This
    fixes smeared playback video.
  - The media parser resynchronises after non-media blocks.
  - Legacy login messages honour their body length.
  - NVR playback data packets parse correctly.
- `nvrlink-probe replay` exercises calendar, search, events, playback and download.
- `nvrlink-probe dissect` decodes a packet capture of port-9000 traffic (with the
  account's password), to study protocol messages.

Known limitations:
- No audio yet, and no clip export.
- No settings page, and cameras have generic names.
- The macOS and Windows builds are produced by CI and haven't been tested on real
  hardware yet.

## 0.1.0 (2026-11-29)

First release.

- Live view of Reolink NVR channels and cameras over the native port-9000 protocol: no RTSP,
  no cloud, no vendor tools required.
- Hardware video decoding (VA-API on Linux, VideoToolbox on macOS, D3D11VA/DXVA2 on Windows)
  with automatic software fallback; YUV → RGB conversion on the GPU.
- Layout presets: 1, 2×2, 3×3, 4×4, 5×5, 1 large + 5, 1 large + 7, 2 large + 8 and
  1 large centre + 12.
- Drag and drop: rearrange tiles, drag cameras in from the sidebar, drop a tile on the
  sidebar to remove it.
- Pages when there are more cameras than tiles (← / → or the toolbar).
- Only cameras on screen stream; the layout is remembered per NVR.
- Automatic reconnect; empty NVR channels are detected and shown as such.

Known limitations: configuration is by command-line options, the password is entered at
launch, and there is no PTZ, audio, playback or device settings yet. The macOS and Windows
builds are produced by CI and have not yet been tested on real hardware.
