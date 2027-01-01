//! Saving a stretch of recordings as an MP4: downloaded from the recorder (msg 143, many
//! times faster than real time) and written as it arrives, without re-encoding.
//!
//! Ranges come in display time (seconds) and are shifted to the device's own time here;
//! frame positions are device-local ms.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bc::bc_protocol::{BcCamera, StreamData, StreamKind};
use bc::bcmedia::model::{BcMedia, VideoType};
use video::{AudioCodec, Codec, Mp4Writer};

use crate::clock::{Day, FrameClock, from_xml, to_xml};
use crate::pipeline::{LoginGuard, device_offset};

/// Longest wait for a recorder reply (search, starting a download, its first data).
const REQUEST: Duration = Duration::from_secs(10);
/// A download never closes: this much quiet after data means it has sent everything.
const QUIET: Duration = Duration::from_secs(2);
/// Longest clip, in seconds (about 1 GB of HD).
pub const MAX_SECS: i64 = 3600;

/// How a save is going; shared with the UI.
#[derive(Default)]
pub struct Progress {
    /// 0–1000.
    permille: AtomicU32,
    cancel: AtomicBool,
}

impl Progress {
    pub fn fraction(&self) -> f32 {
        self.permille.load(Ordering::Relaxed) as f32 / 1000.0
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    fn set(&self, f: f64) {
        self.permille
            .store((f.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
    }
}

/// The parts of `from..=to` covered by recordings, cut at midnight (each download asks
/// within one recording of one day). `recs` are (start, end) in local seconds.
pub fn pieces(from: i64, to: i64, recs: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for &(rs, re) in recs {
        let (mut s, e) = (rs.max(from), re.min(to));
        while s <= e {
            let midnight = Day::from_local(s).start() + 86_399;
            let piece_end = e.min(midnight);
            out.push((s, piece_end));
            s = piece_end + 1;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// One packet of a download, positioned.
#[derive(Debug, PartialEq)]
pub enum Item {
    Video {
        data: Vec<u8>,
        key: bool,
        codec: Codec,
        pos: i64,
    },
    /// Sound as the camera sent it (AAC frames or one ADPCM block); `near` is the latest
    /// video position (audio carries no time).
    Audio {
        codec: AudioCodec,
        data: Vec<u8>,
        near: i64,
    },
}

impl Item {
    fn pos(&self) -> i64 {
        match self {
            Item::Video { pos, .. } => *pos,
            Item::Audio { near, .. } => *near,
        }
    }
}

/// What to do with what came in.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// Write these (in order).
    Write(Vec<Item>),
    /// Hold on: not at the start yet.
    Wait,
    /// Past the end.
    Done,
}

/// Cuts a download to `from..=to` (ms). A download starts at a key frame before the asked
/// time (the SD stream up to ~15 s before): the clip starts at the last key frame at or
/// before `from`, so it opens on a whole picture. After [`Cutter::resume_after`] (the next
/// piece), only frames after what was written count, from their first key frame.
pub struct Cutter {
    from: i64,
    to: i64,
    started: bool,
    /// Not started: the frames since the latest key frame.
    gop: Vec<Item>,
    /// Back-fill from before `from` allowed (the first piece only).
    back_fill: bool,
    last: Option<i64>,
}

impl Cutter {
    pub fn new(from_ms: i64, to_ms: i64) -> Self {
        Self {
            from: from_ms,
            to: to_ms,
            started: false,
            gop: Vec::new(),
            back_fill: true,
            last: None,
        }
    }

    /// A new download continues the clip: skip anything already written.
    pub fn resume_after(&mut self) {
        if let Some(last) = self.last {
            self.from = last + 1;
            self.started = false;
            self.back_fill = false;
            self.gop.clear();
        }
    }

    pub fn push(&mut self, item: Item) -> Step {
        let pos = item.pos();
        if let Item::Video { pos, .. } = &item
            && *pos > self.to
        {
            return Step::Done;
        }
        if self.started {
            if let Item::Video { pos, .. } = &item {
                self.last = Some(*pos);
            }
            return Step::Write(vec![item]);
        }
        match &item {
            Item::Video { key: true, .. } => {
                if !self.back_fill && pos < self.from {
                    self.gop.clear();
                    return Step::Wait;
                }
                self.gop.clear();
                self.gop.push(item);
            }
            // Nothing before the first key frame is usable.
            _ if self.gop.is_empty() => return Step::Wait,
            _ => self.gop.push(item),
        }
        if pos >= self.from {
            self.started = true;
            let out = std::mem::take(&mut self.gop);
            self.last = out
                .iter()
                .filter_map(|i| match i {
                    Item::Video { pos, .. } => Some(*pos),
                    Item::Audio { .. } => None,
                })
                .max();
            return Step::Write(out);
        }
        Step::Wait
    }
}

/// Turns a download's packets into positioned items (as playback does: key frames carry
/// Unix seconds, every frame camera microseconds).
pub struct Positions {
    times: FrameClock,
    last: Option<i64>,
}

impl Positions {
    pub fn new(times: FrameClock) -> Self {
        Self { times, last: None }
    }

    fn item(&mut self, media: BcMedia) -> Option<Item> {
        let (data, key, vt, us, time) = match media {
            BcMedia::Iframe(f) => (f.data, true, f.video_type, f.microseconds, f.time),
            BcMedia::Pframe(f) => (f.data, false, f.video_type, f.microseconds, None),
            BcMedia::Aac(a) => return self.audio(AudioCodec::Aac, a.data),
            BcMedia::Adpcm(a) => return self.audio(AudioCodec::Adpcm, a.data),
            _ => return None,
        };
        if let (true, Some(t)) = (key, time)
            && let Some(c) = self.times.key_frame(i64::from(t), us)
        {
            log::info!("clip download: frame times are {c:+} s off their recording; corrected");
        }
        let pos = self.times.position_ms(us)?;
        self.last = Some(pos);
        let codec = match vt {
            VideoType::H264 => Codec::H264,
            VideoType::H265 => Codec::Hevc,
        };
        Some(Item::Video {
            data,
            key,
            codec,
            pos,
        })
    }

    /// Sound, placed at the latest video (none before any).
    fn audio(&self, codec: AudioCodec, data: Vec<u8>) -> Option<Item> {
        self.last.map(|near| Item::Audio { codec, data, near })
    }
}

/// Writes items to the MP4, created at the first video.
struct Out {
    tmp: PathBuf,
    writer: Option<Mp4Writer>,
    codec: Option<Codec>,
    adpcm: AdpcmRate,
    /// Position of the first key frame (where the writer starts its wait for sound).
    first_key: Option<i64>,
}

/// The ADPCM rates cameras send, for [`AdpcmRate`] to snap to. Only these two: a factor
/// of two apart, a rough measurement can't mistake one for the other.
const ADPCM_RATES: [u32; 2] = [8_000, 16_000];

/// Video time the ADPCM has to span before its rate is decided. If the writer's wait for
/// the first sound ([`video::AUDIO_WAIT_MS`]) is running out first, the rate is decided
/// then from what has come (see `Out::write`), so the clip still gets its sound track.
const ADPCM_RATE_SPAN_MS: i64 = 1_000;

/// Works out the rate of a download's ADPCM sound, which the stream doesn't state
/// (cameras send 8 or 16 kHz, and a wrong guess plays at half or double speed): the
/// samples received against the video time they span, snapped to the nearest common
/// rate. Blocks wait here until that span is long enough to tell.
#[derive(Default)]
struct AdpcmRate {
    rate: Option<u32>,
    /// Blocks not written yet, with the video time each was placed at.
    held: Vec<(Vec<u8>, i64)>,
}

impl AdpcmRate {
    /// Add a block placed at video time `near`: returns the rate and the blocks now ready
    /// to write (none while the rate is still unknown).
    fn push(&mut self, block: Vec<u8>, near: i64) -> (u32, Vec<(Vec<u8>, i64)>) {
        if let Some(rate) = self.rate {
            return (rate, vec![(block, near)]);
        }
        self.held.push((block, near));
        let span = near - self.held[0].1;
        if span >= ADPCM_RATE_SPAN_MS {
            self.rate = Some(self.guess());
        }
        self.take()
    }

    /// Blocks are held, their rate not yet decided.
    fn waiting(&self) -> bool {
        self.rate.is_none() && !self.held.is_empty()
    }

    /// Decide now (at the end of the download, or before the writer stops waiting for
    /// sound): the rate (a guess from what came, if too little for the full span) and
    /// every block still held.
    fn finish(&mut self) -> (u32, Vec<(Vec<u8>, i64)>) {
        if self.rate.is_none() {
            self.rate = Some(self.guess());
        }
        self.take()
    }

    fn take(&mut self) -> (u32, Vec<(Vec<u8>, i64)>) {
        match self.rate {
            Some(rate) => (rate, std::mem::take(&mut self.held)),
            None => (0, Vec::new()),
        }
    }

    /// The rate the held blocks play at: the samples before the last block over the
    /// video time to it. 8 kHz (what the decoder always assumed) when they span too
    /// little to tell.
    fn guess(&self) -> u32 {
        const FALLBACK: u32 = 8_000;
        let (Some(first), Some(last)) = (self.held.first(), self.held.last()) else {
            return FALLBACK;
        };
        let span_ms = last.1 - first.1;
        if span_ms < ADPCM_RATE_SPAN_MS / 4 {
            return FALLBACK;
        }
        // Two samples per byte after the 4-byte block header.
        let samples: usize = self.held[..self.held.len() - 1]
            .iter()
            .map(|(b, _)| b.len().saturating_sub(4) * 2)
            .sum();
        let measured = samples as f64 * 1000.0 / span_ms as f64;
        ADPCM_RATES
            .into_iter()
            .min_by(|a, b| {
                let off = |r: u32| (measured / f64::from(r)).ln().abs();
                off(*a).total_cmp(&off(*b))
            })
            .unwrap_or(FALLBACK)
    }
}

impl Out {
    /// Returns false when the clip can't go on (the codec changed).
    fn write(&mut self, item: Item) -> Result<bool> {
        match item {
            Item::Video {
                data,
                key,
                codec,
                pos,
            } => {
                if self.writer.is_none() {
                    self.writer = Some(
                        Mp4Writer::create(&self.tmp, codec, true).context("creating the clip")?,
                    );
                    self.codec = Some(codec);
                }
                if self.codec != Some(codec) {
                    return Ok(false);
                }
                if key && self.first_key.is_none() {
                    self.first_key = Some(pos);
                }
                // The writer sets the clip up without sound once this frame is
                // AUDIO_WAIT_MS past the first key frame: hand it the held ADPCM first.
                if self.adpcm.waiting()
                    && self
                        .first_key
                        .is_some_and(|k| pos - k >= video::AUDIO_WAIT_MS)
                {
                    let ready = self.adpcm.finish();
                    self.write_adpcm(ready)?;
                }
                if let Some(w) = &mut self.writer {
                    w.video(&data, key, pos).context("writing the clip")?;
                }
            }
            Item::Audio { codec, data, near } => {
                if self.writer.is_none() {
                    return Ok(true);
                }
                match codec {
                    AudioCodec::Aac => {
                        if let Some(w) = &mut self.writer {
                            w.audio(&data, near).context("writing the clip")?;
                        }
                    }
                    // Written as PCM (MP4 players don't take IMA ADPCM), once its rate is
                    // known.
                    AudioCodec::Adpcm => {
                        let ready = self.adpcm.push(data, near);
                        self.write_adpcm(ready)?;
                    }
                }
            }
        }
        Ok(true)
    }

    fn write_adpcm(&mut self, (rate, blocks): (u32, Vec<(Vec<u8>, i64)>)) -> Result<()> {
        if let Some(w) = &mut self.writer {
            for (block, near) in blocks {
                w.adpcm(&block, rate, near).context("writing the clip")?;
            }
        }
        Ok(())
    }

    /// The download ended: write any sound still held, and hand the writer over.
    fn finish(&mut self) -> Result<Option<Mp4Writer>> {
        let held = self.adpcm.finish();
        self.write_adpcm(held)?;
        Ok(self.writer.take())
    }
}

/// A clip on disk.
#[derive(Debug, PartialEq)]
pub struct Saved {
    /// Where it went: the asked-for path, or a free name beside it if one appeared there
    /// during the download.
    pub path: PathBuf,
    /// It stops before the end asked for: the camera changed codec partway, and one MP4
    /// holds one codec.
    pub ends_early: bool,
}

/// Download `from..=to` (display local seconds) of `cam`'s channel in `stream` and save it as an
/// MP4 at `path` (written beside it first, then renamed without overwriting; the partial
/// file is removed if anything fails).
pub async fn save_clip(
    cam: &BcCamera,
    guard: &LoginGuard,
    stream: StreamKind,
    from: i64,
    to: i64,
    path: &Path,
    progress: &Progress,
) -> Result<Saved> {
    if to <= from {
        bail!("the clip has no length");
    }
    if to - from > MAX_SECS {
        bail!("clips are limited to an hour");
    }
    let tmp = path.with_extension("mp4.part");
    let mut out = Out {
        tmp: tmp.clone(),
        writer: None,
        codec: None,
        adpcm: AdpcmRate::default(),
        first_key: None,
    };
    let r = download_into(cam, guard, stream, from, to, progress, &mut out).await;
    let (r, writer) = match out.finish() {
        Ok(w) => (r, w),
        // The sound held back for its rate couldn't be written: the clip fails.
        Err(e) => (r.and(Err(e)), out.writer.take()),
    };
    let saved = conclude(r, writer, &tmp, path, progress)?;
    progress.set(1.0);
    Ok(saved)
}

/// Turn a finished download (`complete`: false when it stopped early) into the clip at
/// `path`. Every failure (the download, cancelling, finishing or renaming) removes `tmp`.
fn conclude(
    complete: Result<bool>,
    writer: Option<Mp4Writer>,
    tmp: &Path,
    path: &Path,
    progress: &Progress,
) -> Result<Saved> {
    let r = (|| {
        let complete = complete?;
        if progress.cancelled() {
            bail!("cancelled");
        }
        let w =
            writer.ok_or_else(|| anyhow::anyhow!("the recorder sent no video for that time"))?;
        w.finish().context("finishing the clip")?;
        let path = place(tmp, path)?;
        Ok(Saved {
            path,
            ends_early: !complete,
        })
    })();
    if r.is_err() {
        // The writer (and its open file) is dropped by now, so this works on Windows too.
        let _ = std::fs::remove_file(tmp);
    }
    r
}

/// Rename `tmp` to `path`, or to a free name beside it if a file appeared at `path`
/// since the name was picked: a save never replaces an existing file.
fn place(tmp: &Path, path: &Path) -> Result<PathBuf> {
    let dest = match (path.parent(), path.file_name().and_then(|n| n.to_str())) {
        (Some(dir), Some(name)) => crate::snapshot::unique_path(dir, name),
        _ => bail!("no file name in {}", path.display()),
    };
    std::fs::rename(tmp, &dest).with_context(|| format!("saving {}", dest.display()))?;
    Ok(dest)
}

/// Ask the recorder for `from..=to` (device seconds, within one recording and one day). The
/// caller holds the session's turns (`LoginGuard::replay_turn` and `download_turn`).
pub async fn start(cam: &BcCamera, stream: StreamKind, from: i64, to: i64) -> Result<StreamData> {
    let begin = cam.download_range(stream, to_xml(from), to_xml(to), 0);
    let Ok(begun) = tokio::time::timeout(REQUEST, begin).await else {
        // It may still start, with nobody to read it.
        cam.stop_download().await;
        bail!("starting the download timed out");
    };
    let (_, data) = begun.context("starting the download")?;
    Ok(data)
}

/// The next packet of a download that can be used; `None` once everything has come.
/// `got_any`: something has come already. Nothing is lost when this is dropped half way.
pub async fn next(
    data: &mut StreamData,
    positions: &mut Positions,
    got_any: &mut bool,
) -> Option<Item> {
    loop {
        let wait = if *got_any { QUIET } else { REQUEST };
        let media = match tokio::time::timeout(wait, data.get_data()).await {
            Err(_) | Ok(Err(_)) => return None,
            Ok(Ok(Err(e))) => {
                log::debug!("clip download: bad packet: {e}");
                continue;
            }
            Ok(Ok(Ok(m))) => m,
        };
        *got_any = true;
        if let Some(item) = positions.item(media) {
            return Some(item);
        }
    }
}

/// End a download before everything has come: the recorder would go on sending it, and it
/// does only one at a time.
pub async fn stop_early(cam: &BcCamera, mut data: StreamData) {
    let _ = data.shutdown().await;
    cam.stop_download().await;
}

/// Download `from..=to` (display seconds) into `out`. `Ok(false)`: it stopped early
/// because the camera changed codec; a cancel returns `Ok(true)` (the caller checks it).
async fn download_into(
    cam: &BcCamera,
    guard: &LoginGuard,
    stream: StreamKind,
    from: i64,
    to: i64,
    progress: &Progress,
    out: &mut Out,
) -> Result<bool> {
    let offset = device_offset(guard, cam).await?.unwrap_or(0);
    let shift = crate::pipeline::shift(guard, cam).await?;
    let (from, to, days) = device_span(from, to, shift);
    // The recordings of each day the range touches.
    let mut recs = Vec::new();
    for day in days {
        let _turn = guard.replay_turn().await;
        let found = tokio::time::timeout(
            REQUEST,
            cam.search_recordings(stream, to_xml(day.start()), to_xml(day.start() + 86_399)),
        )
        .await
        .context("searching recordings timed out")?
        .context("searching recordings")?;
        recs.extend(found.iter().map(|r| (from_xml(&r.start), from_xml(&r.end))));
    }
    let parts = pieces(from, to, &recs);
    if parts.is_empty() {
        bail!("there is no recording at that time");
    }
    let mut cutter = Cutter::new(from * 1000, to * 1000 + 999);
    let total = (to - from).max(1) as f64;
    for (s, e) in parts {
        if progress.cancelled() {
            return Ok(true);
        }
        cutter.resume_after();
        let _download = guard.download_turn().await;
        let mut data = {
            let _turn = guard.replay_turn().await;
            // Ask a second past the end: the recorder cuts at whole seconds.
            start(cam, stream, s, (e + 1).min(to + 1)).await?
        };
        let mut positions =
            Positions::new(FrameClock::new(offset, recording_around(&recs, (s, e)), s));
        let mut got_any = false;
        loop {
            if progress.cancelled() {
                stop_early(cam, data).await;
                return Ok(true);
            }
            let Some(item) = next(&mut data, &mut positions, &mut got_any).await else {
                break;
            };
            match cutter.push(item) {
                Step::Wait => {}
                Step::Done => break,
                Step::Write(items) => {
                    for i in items {
                        if let Item::Video { pos, .. } = &i {
                            progress.set((*pos as f64 / 1000.0 - from as f64) / total);
                        }
                        match out.write(i) {
                            Ok(true) => {}
                            ended => {
                                stop_early(cam, data).await;
                                if ended.is_ok() {
                                    log::info!("clip ends early: the camera changed codec");
                                }
                                return ended;
                            }
                        }
                    }
                }
            }
        }
        let _ = data.shutdown().await;
    }
    Ok(true)
}

/// The whole recording that piece `s..=e` (see [`pieces`]) was cut from: the device may send
/// from its start.
pub fn recording_around(recs: &[(i64, i64)], (s, e): (i64, i64)) -> (i64, i64) {
    recs.iter()
        .filter(|(a, b)| (*a..=*b).contains(&s))
        .fold((s, e), |(s, e), &(a, b)| (s.min(a), e.max(b)))
}

/// A display-time range in the device's own time (device = display + `shift`), and the
/// device days to search for its recordings.
fn device_span(from: i64, to: i64, shift: i64) -> (i64, i64, Vec<Day>) {
    let (from, to) = (from + shift, to + shift);
    let mut days = Vec::new();
    let mut day = Day::from_local(from);
    while day.start() <= to {
        days.push(day);
        day = day.add_days(1);
    }
    (from, to, days)
}

/// Where saved clips go: Movies/nvrlink on macOS, Videos/nvrlink elsewhere.
pub fn clips_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("XDG_VIDEOS_DIR").map(PathBuf::from)
        && p.is_absolute()
    {
        return p.join("nvrlink");
    }
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let folder = if cfg!(target_os = "macos") {
        "Movies"
    } else {
        "Videos"
    };
    match home {
        Some(h) if h.join(folder).is_dir() => h.join(folder).join("nvrlink"),
        Some(h) => h.join("nvrlink"),
        None => PathBuf::from("nvrlink"),
    }
}

/// "Front Door 2026-12-01 06-34-58.mp4": the camera's name and the clip's local start.
pub fn file_name(camera: &str, from: i64) -> String {
    crate::snapshot::file_name(camera, from).replace(".png", ".mp4")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(pos: i64, key: bool) -> Item {
        Item::Video {
            data: vec![],
            key,
            codec: Codec::H264,
            pos,
        }
    }
    fn a(near: i64) -> Item {
        Item::Audio {
            codec: AudioCodec::Aac,
            data: vec![],
            near,
        }
    }
    fn positions(step: Step) -> Vec<i64> {
        match step {
            Step::Write(items) => items.iter().map(Item::pos).collect(),
            other => panic!("expected writes, got {other:?}"),
        }
    }

    #[test]
    fn pieces_follow_recordings_and_midnight() {
        let day = crate::clock::days_from_civil(2026, 12, 1) * 86_400;
        // Two hour-long recordings with a gap; the range spans both.
        let recs = [(day + 3600, day + 7199), (day + 7300, day + 10_799)];
        assert_eq!(
            pieces(day + 7000, day + 7400, &recs),
            [(day + 7000, day + 7199), (day + 7300, day + 7400)]
        );
        // Nothing recorded there.
        assert!(pieces(day, day + 100, &recs).is_empty());
        // A recording across midnight is cut there.
        let night = [(day - 600, day + 600)];
        assert_eq!(
            pieces(day - 60, day + 60, &night),
            [(day - 60, day - 1), (day, day + 60)]
        );
    }

    #[test]
    fn the_clip_opens_on_the_key_frame_before_the_start() {
        let mut c = Cutter::new(10_000, 20_000);
        // Before any key frame: unusable.
        assert_eq!(c.push(v(4_000, false)), Step::Wait);
        assert_eq!(c.push(a(4_000)), Step::Wait);
        assert_eq!(c.push(v(5_000, true)), Step::Wait);
        assert_eq!(c.push(v(8_000, true)), Step::Wait);
        assert_eq!(c.push(v(9_000, false)), Step::Wait);
        assert_eq!(c.push(a(9_000)), Step::Wait);
        // Reaching the start writes from the latest key frame on.
        assert_eq!(
            positions(c.push(v(10_000, false))),
            [8_000, 9_000, 9_000, 10_000]
        );
        assert_eq!(positions(c.push(v(15_000, false))), [15_000]);
        assert_eq!(c.push(v(20_001, false)), Step::Done);
    }

    #[test]
    fn the_next_piece_skips_what_was_written() {
        let mut c = Cutter::new(0, 100_000);
        assert_eq!(positions(c.push(v(0, true))), [0]);
        assert_eq!(positions(c.push(v(1_000, false))), [1_000]);
        c.resume_after();
        // The next download starts a little early: those frames are dropped, and so is
        // anything until a key frame after the last one written.
        assert_eq!(c.push(v(500, true)), Step::Wait);
        assert_eq!(c.push(v(1_200, false)), Step::Wait);
        assert_eq!(positions(c.push(v(2_000, true))), [2_000]);
    }

    #[test]
    fn progress_and_cancel() {
        let p = Progress::default();
        p.set(0.25);
        assert!((p.fraction() - 0.25).abs() < 1e-3);
        p.set(7.0);
        assert_eq!(p.fraction(), 1.0);
        assert!(!p.cancelled());
        p.cancel();
        assert!(p.cancelled());
    }

    /// A camera-like download (key frames carrying Unix seconds, all frames camera µs)
    /// cut to a range and written: the MP4 holds the range from the key frame before it.
    #[test]
    fn a_download_becomes_a_clip() {
        use bc::bcmedia::model::{BcMediaAdpcm, BcMediaIframe, BcMediaPframe};
        let dir = std::env::temp_dir().join(format!("nvrlink-fetch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("in.h264");
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
            ])
            .args([
                "-frames:v",
                "60",
                "-c:v",
                "libx264",
                "-bf",
                "0",
                "-g",
                "10",
                "-f",
                "h264",
            ])
            .arg(&raw)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            skip("no ffmpeg CLI with libx264");
            return;
        }
        let mut input = video::ff::format::input(&raw).unwrap();
        let aus: Vec<(Vec<u8>, bool)> = input
            .packets()
            .map(|(_, p)| (p.data().unwrap().to_vec(), p.is_key()))
            .collect();
        assert_eq!(aus.len(), 60);
        // 6 s of video from Unix 1_764_000_000; the device is an hour ahead of UTC.
        let (unix0, offset) = (1_764_000_000i64, 3600);
        let local0 = unix0 + offset;
        let mut positions =
            Positions::new(FrameClock::new(offset, (local0, local0 + 6), local0 + 2));
        // Ask for 2.5 s – 4.5 s: written from the key frame at 2.0 s to 4.5 s.
        let mut cutter = Cutter::new(local0 * 1000 + 2500, local0 * 1000 + 4500);
        let out_path = dir.join("out.mp4");
        let mut out = Out {
            tmp: out_path.clone(),
            writer: None,
            codec: None,
            adpcm: AdpcmRate::default(),
            first_key: None,
        };
        let mut done = false;
        for (i, (data, key)) in aus.into_iter().enumerate() {
            let us = i as u32 * 100_000;
            let media = if key {
                BcMedia::Iframe(BcMediaIframe {
                    video_type: VideoType::H264,
                    microseconds: us,
                    time: Some((unix0 + i as i64 / 10) as u32),
                    data,
                })
            } else {
                BcMedia::Pframe(BcMediaPframe {
                    video_type: VideoType::H264,
                    microseconds: us,
                    data,
                })
            };
            // Each frame comes with 100 ms of ADPCM sound (800 samples at 8 kHz), as an
            // E1 Pro might send.
            let mut block = vec![0, 0, 0, 0];
            block.extend((0..400).map(|j| if j / 40 % 2 == 0 { 0x33 } else { 0xBB }));
            let sound = BcMedia::Adpcm(BcMediaAdpcm { data: block });
            let items = [media, sound].map(|m| positions.item(m).unwrap());
            for item in items {
                match cutter.push(item) {
                    Step::Write(items) => {
                        for it in items {
                            assert!(out.write(it).unwrap());
                        }
                    }
                    Step::Wait => {}
                    Step::Done => done = true,
                }
            }
            if done {
                break;
            }
        }
        assert!(done, "stops after the end");
        // Frames 20 (key, 2.0 s) to 45 (4.5 s).
        assert_eq!(out.finish().unwrap().unwrap().finish().unwrap(), 26);
        let clip = video::ff::format::input(&out_path).unwrap();
        let streams: Vec<_> = clip.streams().collect();
        let v = &streams[0];
        let secs = v.duration() as f64 * f64::from(v.time_base());
        assert!((2.4..=2.7).contains(&secs), "{secs}");
        // The ADPCM is kept, as 16-bit PCM.
        assert_eq!(streams.len(), 2, "the clip has a sound track");
        let a = &streams[1];
        assert_eq!(a.parameters().id(), video::ff::codec::Id::PCM_S16LE);
        let rate = unsafe { (*a.parameters().as_ptr()).sample_rate };
        assert_eq!(rate, 8_000, "the rate measured from the download");
        let asecs = a.duration() as f64 * f64::from(a.time_base());
        assert!((2.3..=2.7).contains(&asecs), "sound lasts {asecs} s");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adpcm_rate_is_measured_against_the_video_time() {
        // 100 ms of sound with each frame: 400 bytes at 8 kHz, 800 at 16 kHz.
        for (bytes, want) in [(400usize, 8_000u32), (800, 16_000)] {
            let mut r = AdpcmRate::default();
            let mut written = 0;
            let mut rate = 0;
            for i in 0..30i64 {
                let (at, ready) = r.push(vec![0; 4 + bytes], 5_000 + i * 100);
                if !ready.is_empty() {
                    rate = at;
                }
                written += ready.len();
            }
            assert_eq!(rate, want);
            let (at, rest) = r.finish();
            assert_eq!(at, want);
            assert_eq!(written + rest.len(), 30, "every block is written once");
        }
        // Too short to tell: held to the end, then the old 8 kHz.
        let mut r = AdpcmRate::default();
        assert!(r.push(vec![0; 804], 0).1.is_empty());
        assert_eq!(r.finish(), (8_000, vec![(vec![0; 804], 0)]));
    }

    /// ADPCM that starts 1.3 s after the first key frame: its rate span (1 s) would end
    /// after the writer's 2 s wait for sound, so it's decided early and the clip still
    /// gets its sound track.
    #[test]
    fn late_adpcm_still_gets_a_sound_track() {
        let dir = scratch("late-adpcm");
        let raw = dir.join("in.h264");
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .args(["testsrc=size=160x120:rate=10", "-frames:v", "40"])
            .args(["-c:v", "libx264", "-bf", "0", "-g", "10", "-f", "h264"])
            .arg(&raw)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            skip("no ffmpeg CLI with libx264");
            return;
        }
        let mut input = video::ff::format::input(&raw).unwrap();
        let aus: Vec<(Vec<u8>, bool)> = input
            .packets()
            .map(|(_, p)| (p.data().unwrap().to_vec(), p.is_key()))
            .collect();
        let out_path = dir.join("out.mp4");
        let mut out = Out {
            tmp: out_path.clone(),
            writer: None,
            codec: None,
            adpcm: AdpcmRate::default(),
            first_key: None,
        };
        let mut block = vec![0, 0, 0, 0];
        block.extend((0..400).map(|j| if j / 40 % 2 == 0 { 0x33 } else { 0xBB }));
        for (i, (data, key)) in aus.into_iter().enumerate() {
            let pos = i as i64 * 100;
            let video = Item::Video {
                data,
                key,
                codec: Codec::H264,
                pos,
            };
            assert!(out.write(video).unwrap());
            if pos >= 1_300 {
                let sound = Item::Audio {
                    codec: AudioCodec::Adpcm,
                    data: block.clone(),
                    near: pos,
                };
                assert!(out.write(sound).unwrap());
            }
        }
        out.finish().unwrap().unwrap().finish().unwrap();
        let clip = video::ff::format::input(&out_path).unwrap();
        assert_eq!(clip.streams().count(), 2, "the clip has a sound track");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A test that can't run here. With `NVRLINK_REQUIRE_FFMPEG=1` (CI's Linux job, which
    /// has the `ffmpeg` CLI) it fails instead; otherwise it says so straight to stderr,
    /// which the test harness doesn't capture as it does `eprintln!`. (The same as the
    /// video crate's `tests/common::skip`, which a unit test here can't reach.)
    fn skip(why: &str) {
        use std::io::Write;
        if std::env::var_os("NVRLINK_REQUIRE_FFMPEG").is_some_and(|v| v == "1") {
            panic!("{why} (NVRLINK_REQUIRE_FFMPEG=1: this machine must run every FFmpeg test)");
        }
        let test = std::thread::current().name().unwrap_or("?").to_owned();
        let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nvrlink-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_failed_save_removes_the_partial_file() {
        let dir = scratch("conclude");
        let (tmp, path) = (dir.join("c.mp4.part"), dir.join("c.mp4"));
        let p = Progress::default();
        for r in [Err(anyhow::anyhow!("timed out")), Ok(true)] {
            // A download error, or no video at all.
            std::fs::write(&tmp, b"partial").unwrap();
            assert!(conclude(r, None, &tmp, &path, &p).is_err());
            assert!(!tmp.exists());
        }
        // Cancelled.
        std::fs::write(&tmp, b"partial").unwrap();
        p.cancel();
        let e = conclude(Ok(true), None, &tmp, &path, &p).unwrap_err();
        assert_eq!(e.to_string(), "cancelled");
        assert!(!tmp.exists());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_never_replaces_an_existing_file() {
        let dir = scratch("place");
        let (tmp, path) = (dir.join("c.mp4.part"), dir.join("c.mp4"));
        std::fs::write(&tmp, b"new").unwrap();
        // Appeared during the download.
        std::fs::write(&path, b"old").unwrap();
        let got = place(&tmp, &path).unwrap();
        assert_eq!(got, dir.join("c (2).mp4"));
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read(&got).unwrap(), b"new");
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_display_range_is_shifted_into_device_days() {
        let at = |d: u8, h: i64, m: i64| {
            crate::clock::days_from_civil(2026, 12, d) * 86_400 + h * 3600 + m * 60
        };
        let day = |d: u8| Day::from_local(at(d, 0, 0));
        // Display 15:50–16:10 on Dec 1, device 8 h ahead: 23:50–00:10, two device days.
        let (from, to, days) = device_span(at(1, 15, 50), at(1, 16, 10), 8 * 3600);
        assert_eq!((from, to), (at(1, 23, 50), at(2, 0, 10)));
        assert_eq!(days, [day(1), day(2)]);
        // Display 23:50–00:10 across midnight, same shift: one device day.
        let (from, to, days) = device_span(at(1, 23, 50), at(2, 0, 10), 8 * 3600);
        assert_eq!((from, to), (at(2, 7, 50), at(2, 8, 10)));
        assert_eq!(days, [day(2)]);
        // No shift: unchanged.
        assert_eq!(device_span(at(1, 9, 0), at(1, 9, 5), 0).0, at(1, 9, 0));
    }

    #[test]
    fn clip_names() {
        let t = crate::clock::days_from_civil(2026, 12, 1) * 86_400 + 6 * 3600 + 34 * 60 + 58;
        assert_eq!(
            file_name("Front Door", t),
            "Front Door 2026-12-01 06-34-58.mp4"
        );
    }
}
