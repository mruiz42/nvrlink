# Security and privacy

## Reporting a problem

Please report security problems privately: on GitHub, open the repository's **Security**
tab and choose **Report a vulnerability**. Don't open a public issue for them.

Say which version and platform you use, and which device (model and firmware) if it
matters. Please leave out passwords, addresses and camera footage. You'll get an answer
as soon as possible; fixes ship in the next release, credited to you if you like.

Only the latest release is supported.

## How nvrlink handles your data

**In short:** nvrlink talks only to your own devices, encrypted by default, with no cloud,
account or telemetry. A remembered password stays in your system's keychain. The only
internet request is the AI model download, when you click Download.

### Your password

- It's never logged or written to nvrlink's own files.
- If you tick **Remember password**, it's stored in your operating system's keychain
  (Keychain on macOS, Credential Manager on Windows, Secret Service on Linux), and nowhere
  else.
- The keychain entry is deleted when you sign out, when the device rejects it, or the next
  time nvrlink starts after 14 days without a sign-in.
- If the device rejects the password, nvrlink stops every connection and asks again,
  instead of retrying. Reolink devices lock the account after a few wrong attempts.
- `NVRLINK_PASSWORD` (for scripts) is visible to other programs running as your user, so
  prefer the sign-in window.

### Encryption

- nvrlink only uses connections the device encrypts with AES. If a device won't, nvrlink
  stops before sending anything derived from your password.
- The sign-in window then offers **Connect without encryption** for that device, spelling
  out the risk. **Remember for this device** keeps that exception for that address and
  port; it's listed in **⚙ Settings → Devices** (**Remove exception**). Other devices
  still have to encrypt. `--allow-unencrypted` accepts every device for one run.
- Use either only on a network you trust: video and commands then travel readable.
- Some devices encrypt commands but not video. **⚙ Settings → Devices** shows
  🔒 Encrypted only when the video is encrypted too, and "⚠ Video not encrypted"
  otherwise; those tiles show the warning as well.

### Your network

- **Use a strong, unique password.** The protocol's login can be brute-forced offline by
  someone who records it on your network.
- Keep port 9000 off the internet. Use a trusted LAN or a VPN.

### What stays on your computer

- **Settings:** each device's address, user name and channel list, plus layouts and
  settings, in your OS's app-data folder.
- **Event clips:** only after you turn on **⚙ Settings → Video → Keep event clips on this
  computer**. The events you look at in playback are then kept as files with picture and
  sound, **not encrypted**, in `~/Library/Caches/nvrlink/event-clips` (macOS),
  `%LOCALAPPDATA%\nvrlink\cache\event-clips` (Windows) or `~/.cache/nvrlink/event-clips`
  (Linux). On macOS and Linux the folder is closed to other users. **Clear…** there deletes
  them, and so does removing the device. Turning it off keeps what is there.
- **AI labels:** frames go only to the detector on your computer, never over the network.
- **Model download:** **Download** in **⚙ Settings → AI labels** fetches the model over
  HTTPS from this project's `models-v1` GitHub release, sending only `nvrlink/<version>` as
  its user agent, and checks it against a SHA-256 built into the app. **Load model file…**
  needs no internet at all.
- **Logs:** each run's log (never your password) goes to `~/Library/Logs/nvrlink` (macOS),
  `%LOCALAPPDATA%\nvrlink\logs` (Windows) or `~/.local/state/nvrlink` (Linux).
  `RUST_LOG=trace` logs contain protocol data, including login hashes, so don't post them
  publicly.

## Checking a download

Each release file has a `.sha256` checksum next to it, and signed build provenance from
GitHub Actions:

```bash
gh attestation verify nvrlink-<version>-linux-x86_64.tar.gz --repo mruiz42/nvrlink
```
