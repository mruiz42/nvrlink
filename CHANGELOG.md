# Changelog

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
