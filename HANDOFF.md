# nvrlink handoff, updated 2027-01-01

Working notes for whoever picks this up next. This file lives only on the `handoff` branch; don't merge it.
Goal: parity with the official Reolink app. 0.6.2 = bug fixes, 0.7.0 = events rework + camera settings.

## Where things stand

`main` is untouched since 0.6.1. All code is committed and pushed, except the AUR change at the end of this file.

| PR | Branch | Base | What | CI |
|---|---|---|---|---|
| #52 | `deps/zbus-advisories` | `main` | security updates | green |
| #47 | `fix/playback-time-and-picking` | `main` | #44, #45: right time, right clip, zoom at the cursor | audit red |
| #50 | `fix/playback-and-window-follow-ups` | #47 | #31 | audit red |
| #48 | `fix/connection-reliability` | `main` | #32 | audit red |
| #49 | `fix/log-privacy-and-settings` | `main` | #35 | audit red |
| #51 | `fix/open-file-limit` | `main` | #26 | audit red |
| #53 | `testing` | `main` | all of 0.6.2 together. Draft, never merge | green |
| #54 | `feat/events-rework` | `testing` | 0.7.0, #46: playback by events. Draft | green |
| #55 | `feat/settings-foundation` | #54 | 0.7.0: camera settings. Draft | green |
| #56 | `feat/lens-zoom` | #55 | 0.7.0: optical zoom and focus. Draft | green |
| #57 | `fix/protocol-correctness` | #56 | #36. Draft | green |
| #58 | `fix/udp-robustness` | #57 | #33. Draft | green |
| #59 | `fix/labels-follow-ups` | #58 | #34. Draft | green |
| #60 | `feat/siren` | #59 | 0.7.0: siren. Draft | green |
| #61 | `feat/disks` | #60 | 0.7.0: disk status. Draft | green |
| #62 | `feat/restart` | #61 | 0.7.0: restart a device. Draft | green |
| #63 | `feat/stream-settings` | #62 | 0.7.0: resolution, frame rate, bitrate, codec. Draft | see the PR |
| #64 | `feat/time-settings` | #63 | 0.7.0: the device's clock. Draft | see the PR |
| #65 | `feat/users-settings` | #64 | 0.7.0: the device's users. Draft | see the PR |

- "Audit red" means only the dependency audit fails; #52 updates the affected packages. Linux, macOS and Windows pass.
- The top of the stack, `feat/users-settings` (#65), contains everything. Its build is the one to try: artifact `nvrlink-macos` of its latest run (also `nvrlink-linux`, `nvrlink-windows`).

## Not tested yet

- **#44 is not confirmed on the owner's recorder.** The fix is tested with made-up streams only.
- **#54:** going from clip to clip has been tried only with a scripted recorder.
- **#55 and #56: nothing has been tried on a real camera.** Message numbers, names and ranges come from reolink_aio. The spotlight modes are the least certain.
- **#55:** "View only" is known for motion and the lights by name, and for AI detection and picture by group. The ability names for the spotlight and recording aren't known, so the camera's refusal is shown there.
- **#56:** the change that keeps **Presets ▾** open hasn't been tried in the app, because it needs a pan/tilt camera. A click on a lens slider that lasts no time at all isn't registered; a normal press is.

- **#57 to #65: nothing has been tried on a real device.** No siren has been sounded and no device restarted. The disk values follow reolink_aio; the "disks" section of `nvrlink-probe settings` shows a real answer. In #58, the connection a camera opens on the local network is the least certain.
- **#63:** the format of a new resolution comes from a write that neolink captured; whether a recorder passes it on isn't known. Some devices may list a codec per resolution (`videoEncType` in the answer to 146): nvrlink doesn't read it. Check the dump.
- **#64:** set the clock only on a device the owner names. Playback and alerts after a changed offset have been tested with made-up answers only.
- **#65:** try it with a user made for it, never with one in use. Whether newer firmware wants the old password too isn't known.
- **Playback times in summer:** the correction for daylight saving works only when the device's clock is within 2 minutes of the real time (`read_offset` in `pipeline.rs`). Not changed.

## Next

1. **The owner tries the Mac build.** Play a clip from the camera that showed 7:00 for a 15:08 clip: the marker must match the clock in the picture, and the log in `~/Library/Logs/nvrlink` should have a line "frame times are ... corrected". Don't publish 0.6.2 before this is confirmed.
2. **Once the owner confirms and agrees to merge:** squash into `main` in the order #52, #47, #50 (retarget to `main`), #48, #49, #51, resolving CHANGELOG conflicts. Then close #53, move #54 to #65 onto `main`, tick off #31, #32, #35, #37; #33, #34 and #36 are worked through in #58, #59 and #57.
3. **Try #55 and #56 on a camera:** `nvrlink-probe settings` (read-only, private values masked), then a round trip on the camera the owner names, e.g. `nvrlink-probe settings --host <IP> --channels N --roundtrip 208/209:LedState/lightState=open` (it restores the value), then the same in the app.
4. **Build the rest of 0.7.0**, see below: zones, the name and time overlay, the schedule's hours. All three need the dump from step 3 to settle their format.
5. Release 0.6.2, then 0.7.0. Rewrite #38 to match the roadmap below.

## Decisions

- Everything goes to `testing` first, the owner tries it on their Mac, and `main` stays clean. **No merge to `main` has been approved yet.**
- Each of these needs the owner's yes at the time: merging to `main`, tagging or publishing 0.6.2 and 0.7.0, and on a device the siren, reboot, users and switching recording off.
- On the owner's recorder, reading is fine. Changes only on a camera they name, and put back afterwards.
- Push notifications outside the local network are out of scope.
- The v0.5.2 draft release stays until the owner says to delete it.
- Commit messages and PR texts don't mention AI tools.

Still needed from the owner for device testing: how to reach the recorder (password in a private file, never in chat or the repo), which camera showed 7:00, and which camera may be changed.

## Practical

- Start new 0.7.0 work from `feat/users-settings`, as a new branch with a draft PR on top of #65.
- CI runs the checks in `CONTRIBUTING.md`. Clippy must run with `--all-targets -- -D warnings`.
- CHANGELOG headings must carry a version (`## 0.7.0 (unreleased)`): a test checks it.
- Working without a camera (`DEVELOPMENT.md`): `NVRLINK_FAKE_DEVICES=1` fills Settings → Cameras, `NVRLINK_FAKE_VIEWER=1` signs in as a user who may only look, `NVRLINK_FAKE_LENS=1` gives a test clip a zoom lens, `NVRLINK_FAKE_SIREN=1` a silent siren, `NVRLINK_FAKE_PLAYBACK=events` is a day of event-only cameras. `NVRLINK_FAKE_CAMERA`, `_RESTART`, `_CLOCK` and `_USERS=refuses` make the imaginary devices refuse. They need `--file` test clips.
- **Several worktrees with one target folder:** cargo can take a crate built in another worktree for this one's, so tests may run the wrong code. Give each worktree its own target folder.
- `gh pr edit` failed with a projectCards error; `gh api -X PATCH repos/mruiz42/nvrlink/pulls/N -F body=@file` works.

### Where the settings code is

| File | What |
|---|---|
| `crates/bc/src/bc/xml_edit.rs` | changes one value in the camera's XML and leaves every other byte alone |
| `crates/bc/src/bc_protocol/settings.rs` | read, change, write, read back and compare |
| `crates/bc/src/bc_protocol/ptz.rs` | `get_lens`, `move_lens` |
| `crates/app/src/camera_settings.rs` | background task per camera; `CONTROLS` has one entry per setting, `Part::read_only` decides "View only" |
| `crates/app/src/camera_settings_ui.rs` | the Settings → Cameras page |
| `crates/app/src/lens.rs` | the zoom and focus task behind **Lens ▾** |
| `crates/app/src/siren.rs`, `storage.rs`, `restart.rs` | **Siren…**; the disks and **Restart…** under Settings → Devices |
| `crates/app/src/stream_settings.rs` | what the streams can be set to, and what has to change along |
| `crates/app/src/device_clock.rs` | the device's clock, and setting it |
| `crates/app/src/users.rs`, `users_ui.rs`, `crates/bc/src/bc_protocol/users.rs` | the device's users; `UserChange` has the rules |
| `crates/probe/src/settings.rs` | `nvrlink-probe settings` and `--roundtrip` |

## Roadmap

| Release | Contents |
|---|---|
| **0.6.2** | Playback shows the right time and picks the right clip; reliability and log-privacy fixes |
| **0.7.0** | Events in playback reworked. Camera settings: detection; lights, siren, zoom; picture and stream; recording and device |
| 0.8.0 | Event actions (siren, email, FTP), privacy masks, patrol / guard / auto-tracking, line-crossing and similar zones, network, firmware update, disk format, first-time setup |
| 0.9.0 | Battery cameras, doorbells and chimes, Windows on real hardware (#2) |
| Later | Replay cache (#10), highlight reel (#25) |

### 0.7.0: what is left

Message ids are from reolink_aio (MIT), used as a protocol reference only. "Get / set".

| Area | Done | Left | Messages for what is left |
|---|---|---|---|
| Detection | motion and AI sensitivity, AI delay | zones | 46/47, 342/343 |
| Lights, siren, zoom | infrared, status light, spotlight, zoom, focus, siren | | |
| Picture and stream | brightness, contrast, saturation, sharpness, day/night, HDR, resolution, frame rate, bitrate, codec | name and time overlay | 44/45 |
| Recording and device | on/off, length after an event, file length, disk status, restart, device time, users (add, delete, password) | the schedule's hours | 81/82 |

Settle from the probe dump before building the screen:
- **Zones:** the reference only reads sensitivity from 46, so the zone format is unconfirmed. If the recorder doesn't return a usable grid, zones move to 0.8.0 and the rest of Detection ships.
- **Overlay write (45)** and **writing a full schedule (82)**: not shown in the reference. Same rule.

Safety:
- Siren, reboot, deleting a user and switching recording off ask first. The signed-in user can't delete itself.
- Changing resolution or codec restarts that camera's tile; check that live view and playback recover.
- The clock is set with `device_clock.rs`, which keeps the device's zone. `set_time` (fixed in #57) is unused: it overwrites the zone.

To release: README (new section, "What's next"), CHANGELOG, screenshots; rewrite #38; open issues for anything deferred and for 0.8.0. 0.7.0 can be cut after any feature PR if one of them stalls.

### Checking it on devices

- **On the recorder:** `probe settings` on all channels, then `--roundtrip` on the named camera for each setting, ending with a dump that matches the first one.
- **In the app:** change each setting in nvrlink, confirm it with a fresh read, restore it. For 0.6.2, on the event-only camera, click near several clips at different zoom levels and check the clip, the marker and the time burned into the picture agree; save one and check it too. Then drop the network during live view and playback and check both recover.

## Unpushed AUR change

For `.github/workflows/aur.yml`; pushing it needs a token with the `workflow` scope.

```diff
diff --git a/.github/workflows/aur.yml b/.github/workflows/aur.yml
index b66befe..8399f18 100644
--- a/.github/workflows/aur.yml
+++ b/.github/workflows/aur.yml
@@ -21,7 +21,10 @@ concurrency: aur
 
 jobs:
   nvrlink-bin:
-    if: github.event_name == 'workflow_dispatch' || !github.event.release.prerelease
+    # App releases only (v*): the detector models are a release too (models-v1).
+    if: >-
+      github.event_name == 'workflow_dispatch' ||
+      (!github.event.release.prerelease && startsWith(github.event.release.tag_name, 'v'))
     runs-on: ubuntu-latest
     container: archlinux:base-devel
     env:
@@ -50,7 +53,10 @@ jobs:
         run: packaging/aur/push.sh nvrlink-bin /home/builder/pkg
 
   nvrlink-git:
-    if: github.event_name == 'workflow_dispatch' || !github.event.release.prerelease
+    # App releases only (v*): the detector models are a release too (models-v1).
+    if: >-
+      github.event_name == 'workflow_dispatch' ||
+      (!github.event.release.prerelease && startsWith(github.event.release.tag_name, 'v'))
     runs-on: ubuntu-latest
     container: archlinux:base-devel
     steps:
```
