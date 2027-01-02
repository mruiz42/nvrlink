# Changelog

## 0.7.0 (2027-01-02)

**Experimental:** everything here that changes a camera or device is new and has been tried on
few models so far. That is the camera settings, optical zoom and focus, guard point, patrols,
auto-tracking and calibrating, the siren, setting the clock, restarting, and users. If
something doesn't work on yours, please open an issue with its model and firmware.

**On a Mac,** the first start needs one extra step, because nvrlink isn't notarised yet. After
dragging it onto Applications, run this once in Terminal:
`xattr -dr com.apple.quarantine /Applications/nvrlink.app`

**On Windows,** nvrlink is built and tested automatically, but hasn't been tried on a real PC.

### Playback: the right time and the right clip
- **The time shown is the recording's own.** Some cameras stamp their footage in local
  time where others use UTC, and the difference was added twice: a clip from 15:08 played
  with the marker at 7:08. Each recording's first picture is now checked against the
  recording's own start and end. Saved clips are cut by the corrected time too.
- **A click plays the clip you meant.** Between recordings, playback always took the next
  one, however close the click was to the one before. Now the nearest clip on the row you
  clicked plays, from its start, and the marker goes there at once. Hovering outlines the
  clip that would play and shows its time.
- **Any moment inside an event can be picked.** A click on an event's mark always played it
  from its start. On a mark wide enough to aim within, it now plays the time you clicked;
  narrow marks and the left edge still play the event from its start.
- **Zooming the timeline goes where you point.** Scrolling over it used to slide away from
  the pointer. Pinching works too, and scrolling sideways (or Shift and the wheel) moves
  along. The zoom buttons no longer jump to the playhead when you are looking elsewhere.
- The marker follows the camera you clicked, and a camera that has to skip ahead no longer
  takes the other tiles' clock with it.

### Playback by events (#46)
- **The event list covers the cameras on screen.** One camera: its events. A grid: those of
  the cameras on that page. The marks, the list and ◀ Event / Event ▶ now always agree.
- **Clicking an event keeps the grid** and selects its camera. Double-click it to watch that
  camera alone.
- **Cameras that record only events have one row per clip**, with its start, length and
  everything seen in it, even when the recorder doesn't say why it recorded.
- **When a clip ends, the next one starts at once.** The time between them used to pass in
  real time, with the last picture standing still. In a grid, only a time none of the
  cameras has footage for is skipped.
- **A camera with nothing recorded at that time says so**, and when its footage goes on.
  The recorder isn't asked for that footage until it is nearly time for it.
- Short events have wider marks, and the timeline opens on the part of the day that has
  footage.
- Events from the day before show their date.

### Moments
- Events that overlap, or follow each other within 45 seconds, are one **Moment**: one row in
  the event list. Click it to play them one after another, each on its own camera from just
  before it starts, without the time between. Events at the same time on two cameras play in
  turn, so you see both.
- A bar above the timeline has a piece for each event, to jump to it. **◀ Event** / **Event ▶**
  (**↓** / **↑**) go from event to event, then to the Moment before or after.
- In a grid the cameras stay, and the one whose event plays is selected. Double-click a
  Moment to watch each of its cameras alone in turn.
- **Leave Moment**, Esc, or picking anything else goes on with ordinary playback.
- The arrow on a Moment's row shows its events, each to be played on its own as before.

### Event clips on this computer
- **⚙ Settings → Video → Keep event clips on this computer** downloads the events of the day
  you look at in playback, in the background, with 5 seconds before and after (of a long
  event, its first two minutes). Off until you turn it on: the clips are footage that anyone
  who can open your files on this computer can watch.
- A small disk in the event list marks an event whose clip is here. Picking it plays it at
  once, and playback goes on from the recorder where the clip ends.
- It waits while anything else needs the recorder: a seek, a clip being saved, more than one
  camera playing, or a speed above 1×.
- Settings shows the folder and how much is used. Above the size you choose (5 GB at first)
  the clips not watched for longest are deleted. **Clear…** deletes them all, after asking,
  and removing a device deletes its clips.

### Camera settings
- **⚙ Settings → Cameras** changes what is kept in the camera itself, so it counts for every
  app. Also in a tile's right-click menu: **Camera settings…**
  - Detection: the sensitivity for motion, and for people, vehicles, animals, faces and
    packages, with how long each has to be in view.
  - Lights: infrared, the status light and the spotlight.
  - Picture: brightness, contrast, saturation, sharpness, day and night, HDR.
  - Stream: resolution, frame rate, bitrate and codec (H.264 or H.265) of the main and the
    sub stream, from what the camera lists as possible. This changes what is recorded too. A
    frame rate or bitrate that a new resolution can't have changes along with it.
  - Recording: on or off, how long it goes on after an event, and the length of its files.
- Only what the camera reports is shown. Every change is read back from the camera, and
  nothing else in its settings is touched. If it refuses, the control says why and goes back
  to what the camera has.
- Settings the camera lists as view only for the user you are signed in as are shown greyed
  out.
- **⚙ Settings → Cameras → Events**: whether the camera sends an email, uploads to an FTP
  server, notifies phones through Reolink's app, or sounds its siren when it detects
  something. Switching the siren on asks first. On and off only: servers, addresses and
  schedules stay as they are in Reolink's app. What the camera sends about email, FTP and
  push can hold passwords, so it is never logged.
- **Sound**: the volume of the speaker, of talking and of a doorbell, a doorbell's button
  sound, the pre-alarm, and noise reduction on or off.
- **Battery**: how full a camera's battery is and whether it is charging, and its motion
  sensor (PIR): on or off, sensitivity, fewer false alarms. Read only while that page is open.
- **Picture**: autofocus on or off.

### Optical zoom and focus
- **Lens ▾** in the toolbar, next to the pan/tilt presets, for a camera shown alone that has a
  lens that moves. It moves the camera's own lens; scrolling still enlarges only the picture.
- The **Presets ▾** menu stays open while you type a name for a new one.

### What a pan/tilt camera does by itself
- **Presets ▾** in the toolbar, for a pan/tilt camera shown alone, now also has:
  - Guard point: whether the camera returns to it, and after how long. **Go there** turns the
    camera to it; **Save here…** makes where it points now the guard point, after asking.
  - Patrols: start and stop the ones set up in the camera, and see which one is running.
  - **Auto-tracking** on or off.
  - **Calibrate…**, after asking: the camera turns all the way round.
- Only what the camera reports is shown, and what is switched or set is read back from it.
  (Where its guard point is it doesn't tell: **Save here…** goes by its answer.) A user who
  may only look sees it all greyed out.

### Siren
- **Siren…** in the toolbar, for a camera shown alone that has one. It asks first, then sounds
  once and stops by itself.

### Storage
- **⚙ Settings → Devices** shows each device's hard disks or SD card: how big, how much is
  free, and a warning for one it can't record on, or when there is none.

### The devices' clocks
- **⚙ Settings → Devices** shows each device's own clock, its zone, and how far it is off.
  **Set to this computer's time** sets it, and asks first when it jumps by more than a minute.
  Only the clock changes: a device in another zone keeps its zone and shows the time there.

### Restarting a device
- **⚙ Settings → Devices → Restart…** restarts a recorder or camera, after asking. Its cameras
  connect again by themselves once it is back.

### Users of a device
- **⚙ Settings → Devices → Users…** lists who can sign in to a recorder or camera, and lets an
  administrator add a user, give one a new password, or delete one, after asking.
- The list is read from the device again after every change, and no other user is touched.
- The user you are signed in as can't be changed here. To change someone's level, delete the
  user and add them again.

### Connection
- **A device that loses power or its network is noticed** in about 30 seconds and
  reconnected. Before, nothing said it was gone and every request waited.
- One stream that stops being read no longer freezes the others from the same recorder.
- A recording the recorder refuses to start is closed again, instead of using up one of its
  few playback slots. The last moments of a recording are no longer lost.

### Security
- Linux: updated the desktop notification and portal libraries (`zbus`, `zvariant`), which
  could be made to stop answering or use up memory by another program on the same computer.

### Logs and settings
- **Logs no longer contain what a message said when it can't be read**, which could include
  user names and passwords: only its number, its size and the error.
- One damaged AI labels tuning value no longer resets every setting, and a missing value
  takes the camera's own preset.
- **⚙ Settings → What's new** is now a short list in plain words, with a link to this
  changelog for the details.

### Fewer "too many open files" errors (#26)
- macOS allows an app started from the Dock only 256 open files and connections. nvrlink
  now raises its own limit when it starts, and logs how many are open if it still runs out.

### Fixes
- Holding pan/tilt or talk is no longer cut short when the window is slow to redraw.
- Playback opened from a page without cameras shows a camera instead of an empty tile.
- The event list scrolls to the time you clicked even if its events were still loading, and
  ±30 s leaves it where you scrolled it.
- A clip whose saving is cancelled is no longer sent to its end by the recorder, which kept the
  next one waiting. Clips are downloaded one at a time from each device.
- Talk: when the camera refuses the sound, nvrlink says so. It looked as if it had been played.
- On a recorder, what you may do with one camera no longer depends on what you may do with the
  last one it lists.
- Connections over UDP (not used for a recorder on your network): a stray packet no longer ends
  them, and a stream no longer gets stuck when many packets arrive out of order.
- **Always watch** no longer takes a camera changing its stream for movement.
- Checks look first at where something is, not where it was a moment ago, and leave out
  pictures of another shape when a camera changes its stream during one.
- The time in the Detection window, and in the name of a saved picture, is when the picture was
  taken, not when the check was done.
- A camera that refuses video for a moment, as it may after a change of resolution, is tried
  again at once. Its tile waited a minute, saying that no camera was there.
- One damaged piece of a live stream no longer takes the good pictures and sound next to it
  along.
- Stopping a stream waits for the device to confirm it, for at most a few seconds. Before, the
  connection could close before the device had been told.
- After days on one connection, when its message numbers start again, an answer is no longer
  misread as video or given to another request.
- Playback: a day picked in the calendar is no longer undone by an earlier click still waiting
  or by ±30 s, and a camera whose next footage is a day later no longer moves the timeline
  there while the others still load.
- The event list stays where it is when you click a row that is on screen.
- ↓ and ◀ Event no longer get stuck when a person and a vehicle, say, are seen by one camera in
  the same second.
- A saved password the device rejects is no longer listed as saved.
- **⚙ Settings → AI labels** lists every camera set to Always watch, and says why one isn't
  being watched now.
- `--screenshot-after` and `--test-minimize` refuse a time that can't be waited for instead of
  crashing, and `--screenshot` also works while the window is minimized.

## 0.6.1 (2026-12-25)

### What's new
- **⚙ Settings → What's new** lists what changed in each version, newest first. The
  version you're running is open and highlighted; older ones fold away. It's this
  changelog, built into the app, so it always matches the version you have.

### Packaging
- **macOS releases include a disk image.** Open the `.dmg` and drag nvrlink into
  Applications. The `.zip` of the same app is still on the release.
- **The AUR's `nvrlink-git` builds again** with makepkg's default settings. makepkg's
  LTO option compiled the encryption library's C code into a form Rust's linker can't
  read, so the build stopped with "undefined symbol: ring_core_…" errors.

## 0.6.0 (2026-12-10)

### AI labels on your computer (#11)
- Cameras without built-in AI detection report only plain motion. nvrlink can now check
  those motion events with a local object detector (YOLOX, run by the pure-Rust `tract`
  runtime) and label them **Person**, **Vehicle** or **Animal**. Labelled events go
  through the normal alerts: filters, per-camera choices, tile flash, alert list,
  notification ("by nvrlink") and chime. Nothing found leaves the event as plain Motion.
- Only objects that move count, so a parked car or a garden statue doesn't turn wind into
  a Vehicle or Person alert.
- Works for cameras on screen (frames from the tile) and off screen (a short sub-stream
  fetch in the background, at most two at once per device).
- **⚙ Settings → AI labels:** off until you add a model. **Download** Standard (YOLOX-S,
  about 36 MB) or Accurate (YOLOX-M, about 101 MB) from this project's `models-v1`
  release, nvrlink's only internet request, checked against a built-in SHA-256; or
  **Load model file…**. Sensitivity Low / Normal / High, globally or per camera.
- **Labels from**, per camera (⚙ Settings → Alerts): Automatic, Camera, nvrlink,
  Camera + nvrlink, or Camera, checked by nvrlink (the camera's AI alerts only when
  nvrlink agrees; if the detector can't answer, the alert comes through anyway).
  Automatic uses nvrlink for cameras that report no AI (msg 199 `aitype`).
- Repeated motion is re-checked every 10 s, at most 6 times per event.

### AI labels you can trust
- **See why.** Turn on ⚙ Settings → AI labels → *Show detection boxes on tiles*: a tile
  draws the last check for ten seconds, solid boxes for what counted and grey dashed ones
  for what didn't, with the reason. Alerts nvrlink labelled show a picture of what it saw;
  click it to enlarge, list the boxes and **Save PNG**. Every check is also written to the
  log file (`check cam=…`, one line per picture with its boxes); switchable.
- **Tune AI** tab next to Alerts: per camera Low / Normal / High or **Custom** (score,
  smallest size and movement needed, per person / vehicle / animal), the labels that count,
  the stream checks use off screen, and **Test now**, which checks the camera on the spot.
- **Fewer false alerts, fewer misses.** Objects are followed from frame to frame, so a
  parked car whose brightness changes (infrared switching, auto-exposure) no longer counts
  as moving. People, vehicles and animals have their own score and size limits. Checks see
  the last second before the alert and look closer at small moving areas at the video's own
  resolution (far-away people). On the offline evaluation scenes (synthetic, Standard
  model) 0.6.0's rules scored 3 correct, 3 false and 3 missed (precision 50 %, recall 50 %);
  now 5 correct, 0 false and 1 missed (precision 100 %, recall 83 %).
- **Always watch** (per camera, Tune AI): for cameras whose own motion trigger misses,
  nvrlink watches the picture for movement itself, 5 times a second, and starts a check;
  it never raises a plain motion alert. At most 4 cameras per device; the cost is shown.
- **CPU threads for the detector** (⚙ Settings → AI labels): Auto uses half the cores, at
  most 4; a check takes less than half the time on 4 threads.
- Checks capture a frame every half second (up to 5, plus up to 3 from before the
  alert) instead of 3 one second apart.

### Pan/tilt and talk
- On NVR channels, the pan/tilt pad and the talk button appear only when the recorder
  lists them for that channel. Recorders list PTZ once for the whole device and answer
  the talk query the same for every channel, which put both on fixed cameras. Single
  cameras are unchanged.
- **⚙ Settings → Devices → Controls:** per camera, Pan/tilt and Talk can be Auto,
  Always show or Never show. Talk set to Always show on a camera that offered no
  two-way audio says so when pressed.

### Playback
- A click on the timeline, or on an event, right after picking another day stays where
  you clicked. It used to jump to the day's first recording, usually midnight, once that
  day's list had loaded (#24).
- Playing past midnight, the timeline and the calendar move on to the new day, and the
  time under the controls shows the playhead's own date.
- **Playback opens on the camera you were watching:** the one on screen in single view,
  else the outlined one on the page you're on, else the first camera on that page. It
  used to open the camera clicked last, even one on another page.
- **The event list follows the time you pick:** a click on the timeline, or ±30 s,
  scrolls the list to the nearest event. Stepping with ↑ / ↓ to an event that is off
  screen now scrolls to it too.

### With the window minimized or covered
- Alerts, AI checks, the cameras of a device that finishes signing in, and playback keep
  working while the window is minimized, fully covered by other windows or on another
  workspace. All of that used to wait until the window was shown again. A pan/tilt move
  or talk that was being held stops when the window goes out of sight.
- When the window comes back after ten seconds or more, the log notes how long it was out
  of sight and how much video and sound arrived meanwhile.

### Probe
- `nvrlink-probe abilities` lists the PTZ and two-way-audio ability entries, the preset
  count and the talk reply per channel; the default run prints each channel's `aitype`.

### Packaging
- AUR: `xdg-desktop-portal` is an optional dependency, for the "Load model file…" dialog.
- **App icon** in the window, the macOS Dock and Finder, the Windows .exe and the Linux
  menu (AUR packages install it into the hicolor theme).
- The README is now a short user guide with offline screenshots; build and developer
  notes moved to DEVELOPMENT.md; new SECURITY.md, CONTRIBUTING.md and a bug-report
  template. Release archives include SECURITY.md.
- `serde_json` 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659).

## 0.5.2 (2026-12-04)

### Sidebar
- **Click a camera** in the sidebar to select it, as on its tile: the grid turns to its
  page, and in single-camera playback it switches playback to that camera.
- **Double-click** watches it alone (putting it back on the grid first if it was taken off).
- The selected camera is marked in the sidebar too. Dragging onto a tile works as before.
- Click anywhere on a group's header to fold it.
- **Bell on each camera row:** click it to mute or unmute that camera's alerts (the same
  setting as ⚙ Settings → Alerts). A muted camera shows a crossed bell; otherwise the bell
  appears on hover. Clicking it doesn't select the camera.
- The device right-click menu is gone: Sign out, Reconnect and Remove are in
  **⚙ Settings → Devices**. Double-click a signed-out device still signs in, and an offline
  device keeps its Reconnect button.

### Encryption
- **Connect without encryption (#4):** when a device won't encrypt, the sign-in window
  says what that exposes and offers to connect it anyway, optionally remembered for that
  device (its address and port) only. Remembered exceptions are listed in ⚙ Settings →
  Devices with **Remove exception**; removing one while the device is connected
  unencrypted signs it out (its saved password is kept). The default stays encrypted-only;
  `--allow-unencrypted` still accepts every device for one run.
- **Encryption per device:** ⚙ Settings → Devices shows each connected device's
  encryption. 🔒 only when the video is encrypted too (full AES); plain AES, which leaves
  the video readable, is "⚠ Video not encrypted".
- Tiles no longer show "🔒 AES". They warn whenever the video isn't encrypted, now
  including plain AES ("⚠ VIDEO NOT ENCRYPTED"), even with stream details hidden.
- Settings → Devices shows "signing in…" (no button) for a device signing in; it used to
  offer Sign in, which started a second sign-in.

### Protocol
- **Snapshots (msg 109) come back whole (#15).** The recorder's first picture chunks could
  arrive before nvrlink listened for them and were lost, leaving the picture short by
  10 000 or 20 000 bytes on some channels. (The app itself doesn't use msg 109; the probe
  does.)

### Development
- `NVRLINK_FAKE_DEVICES=1` (with `--file` test clips only) shows fake devices at
  192.0.2.x for offline screenshots of the sidebar and Settings; `=offer` also opens the
  encryption offer. Nothing is saved or connected.
- `--test-drag` takes `bell:N` points and a hover-only form (`cam:N` without `>`).

## 0.5.1 (2026-12-03)

Talk through a camera, find devices on the network, and quicker stops.

### Two-way talk
- **Hold to talk:** select a camera with a speaker and hold the 🎙 button on its picture
  (or hold **T**). Sound goes out only while it's held, with a red on-air marker; let go
  and it stops. Works in any layout, not only the single-camera view.
- Offered on cameras that answer the talk query (the E1 Pro does, though it doesn't list
  talk among its abilities). A busy speaker is taken over.
- The macOS app asks for microphone permission.

### Find devices
- **+ Add device** and the first-run sign-in screen list cameras and recorders found on
  the local network; click one to fill in its address (you still type the password).
- **Scan this network** tries port 9000 on every address of your computer's networks, for
  devices that don't answer the search.
- **Other network:** type a range (`192.0.2.0/24`, `192.0.2.*`, up to a /22) to scan
  devices on another subnet, such as a camera VLAN.

### Pan and tilt
- The pad follows the **selected camera** in any layout (on tiles big enough for it). The
  arrow keys move the camera in the single-camera view; in the grid they turn the page.

### Reliability
- Tiles stop within about a second when closed; Sign out and Quit wait at most ~3 s for a
  stuck connection.
- A live tile whose decoder stops restarts by itself; in playback it shows Retry.

### Clips
- Clips from cameras that send ADPCM sound (the E1 Pro) keep it, as PCM at the camera's
  rate (8 or 16 kHz).

### Fixes and tidying
- **Sign out** and **Remove device** ask first.
- Keychain entries of devices dropped from the list are deleted; a signed-in device stays
  listed until it signs out.
- The calendar's month dots follow each device's time zone, and still show when the
  device clock can't be read.
- T and the arrow keys don't act on the camera while a dialog or menu is open.

## 0.5.0 (2026-12-01)

Save clips, several devices at once, and pan/tilt.

### Save clips
- **From playback:** mark a start and an end (I / O, or the buttons) and choose
  **Save clip**, or right-click an event. Without marks, a minute around the playhead
  is saved.
- **From live:** Save clip › last 30 s, 2 min or 5 min of the selected camera.
- Clips download from the recorder in HD, many times faster than real time, and are
  saved as MP4 (H.264/H.265 and AAC as recorded, no re-encoding) to `Movies/nvrlink`
  (`Videos/nvrlink` on Windows and Linux).
- One clip at a time, with progress, **Cancel** and **Show** in the toolbar.

### Several devices at once
- Sign in to more than one recorder or camera: **+ Add device** in the sidebar or in
  Settings › Devices. Saved devices with a saved password connect at start.
- The sidebar has a group per recorder and puts single cameras (an E1 Pro, say) together
  under **Devices**. Groups fold.
- **Signed-out devices stay listed.** Double-click or right-click one to sign in; with
  devices remembered, nvrlink opens on its normal window rather than the sign-in screen.
- One device refusing its password or going offline leaves the others alone.
- **One timeline in your computer's time zone.** Every device's footage, events, alerts
  and clip names line up, whatever zone each device is set to.

### Pan and tilt
- A camera that can move gets a pad on its picture in the single-camera view: hold an
  arrow (or an arrow key) to move, let go to stop. A speed slider and a **Presets** menu
  (go to a preset, save the current position) sit beside it.

### Playback
- Opens on the **selected camera alone**, whatever layout was used last time.
- On today, the event list covers the **last 24 hours**, so the evening's events don't
  vanish at midnight.

### Fixes
- Opening playback could freeze the window (today's event list locked its data twice).

### Diagnostics
- nvrlink keeps a log: `~/Library/Logs/nvrlink` (macOS), `%LOCALAPPDATA%\nvrlink\logs`
  (Windows), `~/.local/state/nvrlink` (Linux). It records crashes with a backtrace and
  how each run ended; the previous run is kept as `nvrlink.prev.log`.

## 0.4.0 (2026-12-01)

Sound, a proper single-camera view, and connections that hold up.

### Sound
- **Hear a camera:** the 🔈 button in the toolbar turns sound on, with a volume slider.
  You hear the selected camera; a speaker on its tile shows which one. Both are
  remembered.
- In playback, sound keeps pace with the picture at 1× and is muted at other speeds.
- The alert chime plays through the same output, so it mixes with camera sound.

### Watching one camera
- **Click a tile to select it** (an outline marks it). It stays selected until you click
  another one.
- **Double-click a tile** to watch that camera alone; double-click again, Esc or
  ‹ Back to grid to return.
- **Digital zoom** there: scroll or pinch to zoom up to 8×, drag to move around, Reset to
  see the whole picture.
- **Snapshot** saves the current picture at full resolution to `Pictures/nvrlink`, named
  after the camera and the time.

### Playback
- **Cameras stay in step:** every playback tile follows one shared clock, so they show
  the same moment instead of drifting apart. A tile that falls too far behind catches up
  by starting again at the current time.
- Several playback tiles play together reliably on the shared connection.
- Faster than 1×, Auto quality plays SD, so a 4K camera can keep up.
- Playback opens on **one camera**; choose a bigger layout for several.

### Connections
- **One connection per recorder.** Recorders accept only a few connections in total
  (7 on the test NVR, counting every app and device); nvrlink used one per tile, so
  tiles were refused with "Cannot contact camera at given address". It now signs in once
  and carries every camera, playback, alerts and lookups over that connection.
- **Faster seeking:** playback no longer signs in again for every tile; the picture
  appears about half a second after a click.
- A tile that can't connect shows **Reconnecting in N s** with a **Retry now** button;
  live retries wait at most 15 s. Playback shows **Retry** after its last attempt.
- The calendar and the day's recordings retry when the recorder is busy, instead of
  showing no recordings until playback is reopened.
- `nvrlink-probe connections` and `nvrlink-probe shared` test how many connections a
  device accepts and whether one connection can carry several cameras.

### Fixes
- macOS: an alert's notification no longer opens a "Where is use_default?" dialog.

**Upgrading:** update every computer running nvrlink. Older versions use a connection
per camera and can take all of the recorder's connections on their own.

## 0.3.1 (2026-11-30)

Watching an event is one click, and each camera can have its own settings.

### Playback
- **Click an event, watch that camera:** clicking an event in the list, on the timeline,
  or an alert plays that camera on its own, full size and in HD. One playback session
  loads far more reliably than a grid of them.
- **‹ Back to grid** (or Esc) returns to the playback layout at the same moment.
- The event list shows the events of every camera in the layout, not only the page on
  screen, and **↑ / ↓** switch camera as they step through them.

### Settings
- **Per-camera stream quality** under Video: Default, HD or SD for each camera (the same
  choice as the tile's right-click menu).
- **Per-camera alerts** under Alerts: switch a camera off, or give it its own choice of
  kinds (for example vehicles only on a camera facing the road). Cameras without their
  own choice follow "What to alert on".

### Fixes
- Playback resumes from where it was after a pause, a speed change or a layout change,
  instead of jumping back to the last seek.
- Arrow keys and Esc no longer act on playback while a menu is open.

## 0.3.0 (2026-11-30)

Alerts, an event list, a settings page and real camera names. nvrlink is now something
you can leave open.

### Alerts
- **Live alerts while nvrlink is open,** from the recorder's own motion and AI detection
  (person, vehicle, animal, motion):
  - the camera's tile flashes in the colour of what was seen
  - an **alert list** behind the 🔔 toolbar button, with an unread count. Click an alert
    to watch that moment in playback.
  - a **desktop notification** (Notification Center, Windows toasts, Linux notifications)
  - an optional **chime**, with a volume setting
- **Filters per kind and per camera,** and a repeat delay per camera. Plain motion is off
  by default, since trees, rain and headlights trigger it.
- **Fast:** alerts follow the recorder's live pushes. When a push says only "motion", the
  event search is asked from 2 s later what it was, so a person or vehicle alert arrives
  within seconds. Recorders that don't push are checked every 5 s instead.

### Playback
- **Event list** in the right-hand panel: every event on the cameras shown, newest first,
  with overlapping events of the same kind merged. Click one to watch it; **↑ / ↓** step
  through them, and clicking an event on the timeline jumps to its start.
- **Opens where every camera has footage:** five minutes ago, or earlier when a camera's
  recordings don't reach that far yet. Before, such cameras showed "no more recordings".
- **Smooth playback:** frames are shown at the pace of their timestamps. The recorder
  sends playback in bursts, which used to show as stutter.
- **Its own layout,** 2×2 by default and remembered separately from live view. Each
  playback tile is a session the recorder reads from disk, so fewer at once keeps it
  responsive.
- A playback tile retries when the recorder refuses or drops it, staying in step with
  the timeline.

### Settings and video
- **A settings page** behind ⚙ in the toolbar: account and sign-out, stream quality,
  hardware decoding, what tiles show, alerts, and about. Changes apply at once and are
  saved.
- **Camera names and models** come from the recorder, in the sidebar, on tiles, on the
  timeline and in alerts.
- **Auto stream quality:** HD for large tiles (single view, the big tile of a "1 large"
  layout), SD for small ones. Or choose all-SD or all-HD. Right-click a tile to pin that
  camera to HD or SD.

### Interface
- A tidier toolbar: cameras, layouts and pages on the left, live / playback, then
  bandwidth, the camera count, 🔔 and ⚙ on the right.
- Tile names and stream details sit on a dark backing, so they stay readable on bright
  video.
- Tiles without video say what's happening: a spinner while connecting, or "No video"
  with the reason.

### Reliability
- **Many cameras at once:** each tile opens its connection only when its sign-in turn
  comes. Connections that waited idle to sign in were dropped by the recorder, so with
  many cameras some tiles failed to stream.

### For developers
- `ci/make-test-clips.sh` generates test-pattern recordings, to work on the interface
  without a recorder.
- `RUST_LOG=nvrlink::pipeline=debug` logs how fast the recorder delivers playback video.

Known limitations:
- No audio yet, and no clip export.
- The Windows build is produced by CI and hasn't been tested on real hardware yet.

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
