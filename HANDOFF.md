# nvrlink handoff, updated 2027-01-02

Working notes for whoever picks this up next. This file lives only on the `handoff` branch; don't merge it.
Goal: parity with the official Reolink app. 0.6.2 = bug fixes, 0.7.0 = events rework + camera settings.

## Where things stand

**Changed on 2027-01-02: one release, 0.7.0, instead of 0.6.2, 0.7.0 and 0.8.0.** It is #71, draft, `staging` → `main`. `staging` holds everything from #47 to #70, plus the version, one combined changelog section and a short What's new page (`crates/app/whats-new.md`; details stay in `CHANGELOG.md`). Fixes for 0.7.0 go on `staging`. Where the notes below speak of 0.6.2 or 0.8.0, or of merging the PRs one by one, this replaces them. `testing` isn't moved: #54 is based on it.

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
| #63 | `feat/stream-settings` | #62 | 0.7.0: resolution, frame rate, bitrate, codec. Draft | green |
| #64 | `feat/time-settings` | #63 | 0.7.0: the device's clock. Draft | green |
| #65 | `feat/users-settings` | #64 | 0.7.0: the device's users. Draft | green |
| #66 | `fix/review-leftovers` | #65 | 0.7.0: the rest of #31, #32, #37. Draft | green |
| #67 | `feat/event-actions` | #66 | 0.8.0: email, FTP, push and siren on an event; sound; battery; autofocus. Draft | green |
| #68 | `feat/guard-patrol` | #67 | 0.8.0: guard point, patrols, auto-tracking, calibrating. Draft | green |
| #69 | `feat/moments` | #68 | 0.8.0: #25, a burst of events as one reel. Draft | green |
| #70 | `feat/clip-cache` | #69 | 0.8.0: #10, event clips on this computer. Draft | green |

- "Audit red" means only the dependency audit fails; #52 updates the affected packages. Linux, macOS and Windows pass.
- The top of the stack, `feat/clip-cache` (#70), contains everything. 0.7.0 ends at #66; for a build with only that, take #66's.
  The top one's build is the one to try: artifact `nvrlink-macos` of its latest run (also `nvrlink-linux`, `nvrlink-windows`).

## Not tested yet

- **#54:** going from clip to clip has been tried only with a scripted recorder.
- **#55 and #56: nothing has been tried on a real camera.** Message numbers, names and ranges come from reolink_aio. The spotlight modes are the least certain.
- **#55:** "View only" is known for motion and the lights by name, and for AI detection and picture by group. The ability names for the spotlight and recording aren't known, so the camera's refusal is shown there.
- **#56:** the change that keeps **Presets ▾** open hasn't been tried in the app, because it needs a pan/tilt camera. A click on a lens slider that lasts no time at all isn't registered; a normal press is.

- **#57 to #70: nothing has been tried on a real device.** No siren has been sounded and no device restarted. The disk values follow reolink_aio; the "disks" section of `nvrlink-probe settings` shows a real answer. In #58, the connection a camera opens on the local network is the least certain.
- **#63:** the format of a new resolution comes from a write that neolink captured; whether a recorder passes it on isn't known. Some devices may list a codec per resolution (`videoEncType` in the answer to 146): nvrlink doesn't read it. Check the dump.
- **#64:** set the clock only on a device the owner names. Playback and alerts after a changed offset have been tested with made-up answers only.
- **#65:** try it with a user made for it, never with one in use. Whether newer firmware wants the old password too isn't known.
- **#66:** stopping a live stream now waits up to 2 s for the camera's answer. Watch for slow switching between cameras.
- **#67:** the formats for FTP, noise reduction and autofocus have no capture behind them. Email and FTP are hidden when a camera has `linkages`, which is a guess.
- **#68:** what a move by hand does to a running patrol. Calibrate only with the owner's yes: the camera turns all the way round.
- **#69:** how long the jump to the next event takes on the recorder.
- **#70:** whether the recorder takes message 144 (stop a download), and whether a download slows playback beside it. Off by default.
- **Playback times in summer:** the correction for daylight saving works only when the device's clock is within 2 minutes of the real time (`read_offset` in `pipeline.rs`). Not changed.

## Next

1. **#44 is confirmed** by the owner on 2027-01-02: the timeline matches the clock in the picture.
2. **What changes a camera or device ships as experimental** (the owner's decision). They tried it and it worked, but it needs more testing. Marked in `CHANGELOG.md`, `whats-new.md` and the README.
3. **Once the owner agrees to merge:** check that the date in `CHANGELOG.md` and `whats-new.md` is the release day (a test keeps them the same), merge #71, close #47 to #70, tick off the issues. Then, with their yes, tag `v0.7.0`: CI makes a draft release, which the owner publishes.
4. **After 0.7.0:** zones, the name and time overlay, the schedule's hours. All three need a dump from `nvrlink-probe settings` (read-only) on the owner's recorder. Rewrite #38 to match the roadmap below.

## Decisions

- Everything goes to `testing` first, the owner tries it on their Mac, and `main` stays clean. **No merge to `main` has been approved yet.**
- Each of these needs the owner's yes at the time: merging to `main`, tagging or publishing 0.6.2 and 0.7.0, and on a device the siren, reboot, users and switching recording off.
- On the owner's recorder, reading is fine. Changes only on a camera they name, and put back afterwards.
- Push notifications outside the local network are out of scope.
- The v0.5.2 draft release was deleted on 2027-01-02 at the owner's request; its tag stays.
- **A v0.7.0 test draft release exists** (built from `staging` 68cb0c3, no tag) for the owner to try on their Mac. Delete it before tagging `v0.7.0`, or CI's final draft clashes with it. Merging and tagging wait for the owner's yes.
- Commit messages and PR texts don't mention AI tools.

Still needed from the owner for device testing: how to reach the recorder (password in a private file, never in chat or the repo), which camera showed 7:00, and which camera may be changed.

## Practical

- Start new work from `feat/clip-cache`, as a new branch with a draft PR on top of #70.
- New features go under `## 0.8.0 (unreleased)` in CHANGELOG, fixes under 0.7.0.
- CI runs the checks in `CONTRIBUTING.md`. Clippy must run with `--all-targets -- -D warnings`.
- CHANGELOG headings must carry a version (`## 0.7.0 (unreleased)`): a test checks it.
- Working without a camera (`DEVELOPMENT.md`): `NVRLINK_FAKE_DEVICES=1` fills Settings → Cameras, `NVRLINK_FAKE_VIEWER=1` signs in as a user who may only look, `NVRLINK_FAKE_LENS=1` gives a test clip a zoom lens, `NVRLINK_FAKE_SIREN=1` a silent siren, `NVRLINK_FAKE_PTZ=1` (or `refuses`, without `NVRLINK_FAKE_DEVICES`) a pan/tilt head, `NVRLINK_FAKE_PLAYBACK=events` is a day of event-only cameras, with a Moment 8 minutes back. With it, event clips are made from the test clips. `NVRLINK_FAKE_CAMERA`, `_RESTART`, `_CLOCK` and `_USERS=refuses` make the imaginary devices refuse. They need `--file` test clips.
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
| `crates/app/src/guard.rs`, `guard_ui.rs` | guard point, patrols, auto-tracking, calibrating; what turns the camera goes through `ptz.rs` |
| `crates/app/src/playback/moments.rs` | Moments: grouping, and the reel being played |
| `crates/app/src/event_clips.rs`, `cache.rs`, `pipeline/from_disk.rs` | event clips: downloading, the files, playing them |
| `crates/probe/src/settings.rs` | `nvrlink-probe settings` and `--roundtrip` |

## Roadmap

| Release | Contents |
|---|---|
| **0.6.2** | Playback shows the right time and picks the right clip; reliability and log-privacy fixes |
| **0.7.0** | Events in playback reworked. Camera settings: detection; lights, siren, zoom; picture and stream; recording and device |
| 0.8.0 | Built: event actions, sound, patrol / guard / auto-tracking, Moments (#25), event clips (#10). Left: privacy masks, line-crossing and similar zones, first-time setup |
| 0.9.0 | Battery cameras (charge and motion sensor are built), doorbells and chimes, Windows on real hardware (#2) |
| Left out on purpose | Network settings, firmware update, disk format: a mistake there can cut the owner off or lose footage. Only if they ask, and with a device to test on |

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
