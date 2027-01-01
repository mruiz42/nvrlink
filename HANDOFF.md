# nvrlink handoff, 2026-12-31

Working notes for whoever picks this up next. This file lives only on the `handoff` branch; don't merge it.
Goal: parity with the official Reolink app. 0.6.2 = bug fixes, 0.7.0 = events rework + camera settings.

## Where things stand

`main` is untouched since 0.6.1.

| PR | Branch | What | State |
|---|---|---|---|
| #52 | `deps/zbus-advisories` | security updates | ready, goes into `main` first |
| #47 | `fix/playback-time-and-picking` | right time, right clip, zoom at the cursor | ready |
| #50 | `fix/playback-and-window-follow-ups` | #31, stacked on #47 | ready |
| #48 | `fix/connection-reliability` | #32 | ready |
| #49 | `fix/log-privacy-and-settings` | #35 | ready |
| #51 | `fix/open-file-limit` | #26 | ready |
| #53 | `testing` | all of the above, to try on a Mac. Draft, never merge | CI green on all platforms |
| #54 | `feat/events-rework` | 0.7.0, #46, base `testing`. Draft | Linux and the audit pass; macOS and Windows were still waiting when this was written |
| #55 | `feat/settings-foundation` | 0.7.0 camera settings, base #54. Draft | **CI fails on all three platforms**, see below |
| none | `ci/aur-only-for-app-releases` | AUR publishes only for `v*` tags | not on GitHub: the token used lacks the `workflow` scope. Diff at the end |

- **#55:** the one error is Clippy's `type_complexity` at `crates/app/src/camera_settings_ui.rs:87` (`Vec<(&str, Vec<(usize, &Control, String)>)>`). CI stopped there, before the tests. Locally the app tests (377) and the new protocol tests passed; the full protocol, probe and detect suites were not run on its last commit.
- **#47 to #51:** only the dependency audit is red. #52 updates the affected packages.

Mac build of `testing`: [this run](https://github.com/mruiz42/nvrlink/actions/runs/53073481056), artifact `nvrlink-macos`.

## Next

1. **Owner tries the Mac build.** #44 (marker showed 7:00 for a 15:08 clip) is fixed in theory only. The marker must match the clock in the picture, and the log in `~/Library/Logs/nvrlink` should have a line "frame times are ... corrected". Don't publish 0.6.2 before this is confirmed.
2. **Once the owner confirms and agrees to merge:** squash into `main` in the order #52, #47, #50 (retarget to `main`), #48, #49, #51, resolving CHANGELOG conflicts. Then close #53, move #54 and #55 to `main`, tick off #31, #32, #35, #37, and triage #33, #34, #36.
3. **#55:** fix the Clippy error and run all checks; left-align the labels in `row` in `camera_settings_ui.rs`; show values read-only to users who may not change them; try it on a camera (`nvrlink-probe settings`, then `--roundtrip`). Then zones, resolution/bitrate/codec, overlay, siren, zoom, disks, time, users, reboot.
4. **#54:** skipping from clip to clip has only been tested with a scripted recorder, not a real one.
5. Release 0.6.2, then 0.7.0. Rewrite #38 to match the roadmap below.

## Decisions

- Everything goes to `testing` first, the owner tries it on their Mac, and `main` stays clean. **No merge to `main` has been approved yet.**
- Each of these needs the owner's yes at the time: merging to `main`, tagging or publishing 0.6.2 and 0.7.0, and on a device the siren, reboot, users and switching recording off.
- On the owner's recorder, reading is fine. Changes only on a camera they name, and put back afterwards.
- Push notifications outside the local network are out of scope.
- The v0.5.2 draft release stays until the owner says to delete it.

Still needed from the owner for device testing: how to reach the recorder (password in a private file, never in chat or the repo), which camera showed 7:00, and which camera may be changed.

## Practical

- CI runs the checks in `CONTRIBUTING.md`. Clippy must run with `--all-targets -- -D warnings`.
- CHANGELOG headings must carry a version (`## 0.7.0 (unreleased)`): a test checks it.

## Plan for 0.7.0 and after

The approved plan, from the roadmap and the settings work on. Parts of 2.0 and 2.1 are already in #54 and #55.

| Release | Contents |
|---|---|
| **0.6.2** | Playback shows the right time and picks the right clip; reliability and log-privacy fixes |
| **0.7.0** | Events in playback reworked. Camera settings: detection; lights, siren, zoom; picture and stream; recording and device |
| 0.8.0 | Event actions (siren, email, FTP), privacy masks, patrol / guard / auto-tracking, line-crossing and similar zones, network, firmware update, disk format, first-time setup |
| 0.9.0 | Battery cameras, doorbells and chimes, Windows on real hardware (#2) |
| Later | Replay cache (#10), highlight reel (#25) |

### Step 2: 0.7.0

#### 2.0 Events in playback, reworked (independent of settings)

- **Only the cameras on screen.** The list and the event buttons use `event_rows` in `app.rs`, which covers every camera in the layout. Use `visible_rows`, as the timeline does. One camera shown: its events only. A grid: the cameras on that page, each row naming its camera.
- **Clicking an event in a grid keeps the grid**, and double-click opens that camera alone. Today one click leaves the grid, which would now also change the list under you.
- **Event-only cameras.** Each clip is one row with its start, length and kinds, even if the recorder lists no event for it. When a clip ends, go straight to the next one. In a grid, a camera with no footage at that time says so instead of jumping ahead.
- **Easier to hit.** Wider marks for short clips, and the timeline opens zoomed to where the footage is.
- One shared function picks the clip for timeline clicks, the list and the event buttons, so they can't disagree. The highlight reel (#25) can build on it later.

#### 2.1 Settings foundation (first settings PR; the others depend on it)

**Keep the device's XML.** The typed structs drop unknown fields: `LedState` has no `IRLedBrightness`, so writing it back would lose that value.
- `bc/xml.rs`: add a serde-skipped `raw` string to `BcXml`. `bc/de.rs` fills it for settings message ids only (never login); `serialize` writes it verbatim when set.
- New `bc/xml_edit.rs`: replace the text at a path and leave every other byte alone. A missing path is an error, never an added field.
- New `bc_protocol/settings.rs`: `read_setting(id)` and `change_setting(get_id, set_id, edits)`: read, edit, write, **read back and compare**. `set_helpers.rs` treats no reply as success, so read-back is the only proof.
- Move `set_ledstate` onto this path. List the changes in `NOTICE.md`.

**Probe.** New `nvrlink-probe settings`:
- Default: read-only dump per channel, with names, emails, UIDs, network names and passwords masked.
- `--roundtrip`: save the original to a file, change one value, read back, restore, and check the XML matches the original.

**App.**
- New `crates/app/src/camera_settings.rs`: one background task per open camera, modelled on `Ptz` in `ptz.rs` (command queue, shared state, error text), using the shared connection through `pipeline::connect`.
- New `camera_settings_ui.rs`: a **Cameras** section in `settings_ui.rs` with a camera picker and four tabs. Also opened from a tile's right-click menu.
- Show only what the camera reports (`get_support`, `get_abilityinfo`, and whether the read succeeded). A user without write permission sees values read-only.
- Each control shows saving, saved, or the error, and always ends on the device's own value.
- Offline sample data for tests and screenshots, following `fake.rs`.

#### 2.2 Settings features, one PR each

Message ids are from reolink_aio (MIT), used as a protocol reference. "Get / set".

| PR | Controls | Messages |
|---|---|---|
| Detection | Motion sensitivity; per-type AI sensitivity and delay; zones | 46/47, 342/343 |
| Lights, siren, zoom | Infrared, status light, spotlight, siren, zoom and focus. Live controls sit beside the pan/tilt pad | 208/209, 288, 289 or 438/290, 263, 294/295 |
| Picture and stream | Brightness, contrast, saturation, sharpness, day/night; name and time overlay; resolution, frame rate, bitrate, codec | 26/25, 44/45, 56/57; allowed values from 146 |
| Recording and device | Recording on/off, schedule, length after an event; disk status; time; users; reboot | 81/82, 54/55, 102, 104/105, 58/59, 23 |

Unknowns to settle from the probe dump before building the screen:
- **Zones:** the reference only reads sensitivity from 46, so the zone format is unconfirmed. If the recorder doesn't return a usable grid, zones move to 0.8.0 and the rest of Detection ships.
- **Overlay write (45)** and **writing a full schedule (82)**: not shown in the reference. Same rule.

Safety:
- Siren, reboot, deleting a user and switching recording off ask first. The signed-in user can't delete itself.
- Changing resolution or codec restarts that camera's tile; check that live view and playback recover.
- Fix `set_time`'s mixed UTC/local hours (#36) before exposing device time, and the merged per-channel abilities (#36) before relying on them.

#### 2.3 Release

README (new section, "What's next"), CHANGELOG, screenshots; rewrite #38 to match this roadmap; open issues for anything deferred and for 0.8.0.

0.7.0 can be cut after any feature PR if one of them stalls.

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
