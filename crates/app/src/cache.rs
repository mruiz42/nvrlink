//! nvrlink's own on-disk store of event clips, kept apart from the clips the user saves.
//!
//! One file per clip, holding the recorder's frames as they were sent, each with its Unix
//! time. The store is least-recently-used within a fixed cap and deletes only files it wrote
//! itself. `event_clips` fills it and plays from it.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bc::bc_protocol::StreamKind;
use video::{AudioCodec, Codec};

use crate::layout::ChannelKey;

/// Where the cache lives, per operating system. A separate type from `cfg!` so every branch
/// can be tested on any machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Os {
    Mac,
    Windows,
    Other,
}

impl Os {
    const THIS: Os = if cfg!(target_os = "macos") {
        Os::Mac
    } else if cfg!(windows) {
        Os::Windows
    } else {
        Os::Other
    };
}

/// The folder for cached clips under the operating system's cache location, or `None` with
/// no usable base (no home folder, or a relative path). `~/Library/Caches/nvrlink/event-clips`
/// (macOS), `%LOCALAPPDATA%\nvrlink\cache\event-clips` (Windows), `$XDG_CACHE_HOME/nvrlink/
/// event-clips` or `~/.cache/nvrlink/event-clips` (elsewhere).
pub fn cache_dir() -> Option<PathBuf> {
    cache_dir_from(Os::THIS, |k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

fn cache_dir_from(os: Os, env: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    // A relative base would put the cache wherever the app happened to start.
    let abs = |k: &str| env(k).filter(|p| p.is_absolute());
    let dir = match os {
        Os::Mac => abs("HOME")?.join("Library/Caches/nvrlink"),
        Os::Windows => abs("LOCALAPPDATA")?.join("nvrlink").join("cache"),
        Os::Other => abs("XDG_CACHE_HOME")
            .or_else(|| abs("HOME").map(|h| h.join(".cache")))?
            .join("nvrlink"),
    };
    Some(dir.join("event-clips"))
}

// ---- The record file --------------------------------------------------------------------
//
// Little-endian. Header: magic, version `u16`, stream tag `u8`, camera key length `u16` and its
// UTF-8 bytes. Then records, each: kind `u8` (1 video, 2 audio), codec `u8`, flags `u8` (bit 0:
// key frame), time `i64` (Unix ms), length `u32`, payload. Payloads are the recorder's bytes
// untouched, so a cached frame becomes an `Au` with no conversion.

const MAGIC: &[u8; 8] = b"NVRCLIP\0";
const VERSION: u16 = 1;
/// A record longer than this is corruption, not a frame; reading stops instead of allocating it.
const MAX_RECORD: u32 = 16 * 1024 * 1024;
const RECORD_HEAD: usize = 15;
const KIND_VIDEO: u8 = 1;
const KIND_AUDIO: u8 = 2;
const FLAG_KEY: u8 = 1;

/// Which camera and stream a clip is of. The camera is a `ChannelKey` (`host:port/chN`), so two
/// devices with the same channel number stay apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipKey {
    pub camera: ChannelKey,
    pub stream: StreamKind,
}

/// What a record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    /// An Annex-B access unit.
    Video { codec: Codec, key: bool },
    /// One camera audio packet (AAC ADTS frame, or one ADPCM block).
    Audio(AudioCodec),
}

/// One frame or sound packet and the Unix time (ms) it was recorded. Audio carries the time of
/// the video it came with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub media: Media,
    pub unix_ms: i64,
    pub data: Vec<u8>,
}

fn invalid(what: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn stream_tag(s: StreamKind) -> u8 {
    match s {
        StreamKind::Main => 0,
        StreamKind::Sub => 1,
        StreamKind::Extern => 2,
    }
}

fn stream_from_tag(t: u8) -> Option<StreamKind> {
    match t {
        0 => Some(StreamKind::Main),
        1 => Some(StreamKind::Sub),
        2 => Some(StreamKind::Extern),
        _ => None,
    }
}

/// The stream's part of a file name.
fn stream_word(s: StreamKind) -> &'static str {
    match s {
        StreamKind::Main => "hd",
        StreamKind::Sub => "sd",
        StreamKind::Extern => "ext",
    }
}

fn stream_from_word(w: &str) -> Option<StreamKind> {
    [StreamKind::Main, StreamKind::Sub, StreamKind::Extern]
        .into_iter()
        .find(|s| stream_word(*s) == w)
}

/// 64-bit FNV-1a of the camera key as 16 lower-case hex digits: the camera's part of a file
/// name, so no address or camera name is ever on disk in a file name or in a log line.
fn camera_hash(camera: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in camera.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn write_header(w: &mut impl Write, key: &ClipKey) -> io::Result<()> {
    let camera = key.camera.as_bytes();
    let len = u16::try_from(camera.len()).map_err(|_| invalid("camera key too long"))?;
    w.write_all(MAGIC)?;
    w.write_all(&VERSION.to_le_bytes())?;
    w.write_all(&[stream_tag(key.stream)])?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(camera)
}

/// What the start of a file says about it.
#[derive(Debug, PartialEq, Eq)]
enum Probe {
    /// One of ours, of the current version.
    Ours(ClipKey),
    /// Starts with our magic but is another version of the format.
    OtherVersion,
    /// Not a file the cache wrote (the magic is missing).
    NotOurs,
    /// Ends inside the header, as far as it goes matching what we write: what a crash right
    /// after creating an unfinished clip leaves.
    Truncated,
}

fn read_exact_or_none(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    match r.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

fn probe(r: &mut impl Read) -> io::Result<Probe> {
    const FIXED: usize = 8 + 2 + 1 + 2;
    let mut fixed = Vec::with_capacity(FIXED);
    r.take(FIXED as u64).read_to_end(&mut fixed)?;
    if fixed.len() < FIXED {
        // Short: ours if it starts with our magic, as far as it goes, whatever follows.
        let n = fixed.len().min(MAGIC.len());
        return Ok(if fixed[..n] == MAGIC[..n] {
            Probe::Truncated
        } else {
            Probe::NotOurs
        });
    }
    if &fixed[..8] != MAGIC {
        return Ok(Probe::NotOurs);
    }
    if u16::from_le_bytes([fixed[8], fixed[9]]) != VERSION {
        return Ok(Probe::OtherVersion);
    }
    let Some(stream) = stream_from_tag(fixed[10]) else {
        return Ok(Probe::NotOurs);
    };
    let mut camera = vec![0u8; usize::from(u16::from_le_bytes([fixed[11], fixed[12]]))];
    if !read_exact_or_none(r, &mut camera)? {
        return Ok(Probe::Truncated);
    }
    Ok(match String::from_utf8(camera) {
        Ok(camera) => Probe::Ours(ClipKey { camera, stream }),
        Err(_) => Probe::NotOurs,
    })
}

fn header_len(key: &ClipKey) -> u64 {
    (8 + 2 + 1 + 2 + key.camera.len()) as u64
}

fn video_codec_tag(c: Codec) -> u8 {
    match c {
        Codec::H264 => 0,
        Codec::Hevc => 1,
    }
}

fn audio_codec_tag(c: AudioCodec) -> u8 {
    match c {
        AudioCodec::Aac => 0,
        AudioCodec::Adpcm => 1,
    }
}

fn write_record(w: &mut impl Write, media: Media, unix_ms: i64, data: &[u8]) -> io::Result<()> {
    let len = u32::try_from(data.len())
        .ok()
        .filter(|n| *n <= MAX_RECORD)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "record too long"))?;
    let (kind, codec, flags) = match media {
        Media::Video { codec, key } => (KIND_VIDEO, video_codec_tag(codec), u8::from(key)),
        Media::Audio(codec) => (KIND_AUDIO, audio_codec_tag(codec), 0),
    };
    w.write_all(&[kind, codec, flags])?;
    w.write_all(&unix_ms.to_le_bytes())?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(data)
}

/// A record's fixed part, read before its payload.
struct Head {
    media: Media,
    unix_ms: i64,
    len: u32,
}

/// The next record's head, or `None` at the end of the clip (also when the file is cut short).
fn read_head(r: &mut impl Read) -> io::Result<Option<Head>> {
    let mut b = [0u8; RECORD_HEAD];
    if !read_exact_or_none(r, &mut b)? {
        return Ok(None);
    }
    let media = match (b[0], b[1]) {
        (KIND_VIDEO, 0) => Media::Video {
            codec: Codec::H264,
            key: b[2] & FLAG_KEY != 0,
        },
        (KIND_VIDEO, 1) => Media::Video {
            codec: Codec::Hevc,
            key: b[2] & FLAG_KEY != 0,
        },
        (KIND_AUDIO, 0) => Media::Audio(AudioCodec::Aac),
        (KIND_AUDIO, 1) => Media::Audio(AudioCodec::Adpcm),
        (kind, codec) => return Err(invalid(format!("unknown record {kind}/{codec}"))),
    };
    let unix_ms = i64::from_le_bytes(b[3..11].try_into().expect("8 bytes"));
    let len = u32::from_le_bytes(b[11..15].try_into().expect("4 bytes"));
    if len > MAX_RECORD {
        return Err(invalid(format!("record of {len} bytes")));
    }
    Ok(Some(Head {
        media,
        unix_ms,
        len,
    }))
}

/// Reads a clip frame by frame. Generic over the source so the format is tested in memory.
pub struct Reader<R: Read + Seek> {
    r: BufReader<R>,
    #[cfg(test)]
    key: ClipKey,
    data_start: u64,
    /// Set after an error: the rest of the file can't be trusted.
    done: bool,
}

impl<R: Read + Seek> Reader<R> {
    /// Opens a clip from the start. Fails when the source is not a current-version clip.
    pub fn new(r: R) -> io::Result<Self> {
        let mut r = BufReader::new(r);
        let Probe::Ours(key) = probe(&mut r)? else {
            return Err(invalid("not a clip of this version"));
        };
        let data_start = header_len(&key);
        Ok(Self {
            r,
            #[cfg(test)]
            key,
            data_start,
            done: false,
        })
    }

    #[cfg(test)]
    pub fn key(&self) -> &ClipKey {
        &self.key
    }

    /// The next frame or sound packet, `Ok(None)` at the end. A clip cut short ends there
    /// without an error; a record that cannot be real is an error, after which the clip
    /// reads as ended.
    pub fn next(&mut self) -> io::Result<Option<Record>> {
        if self.done {
            return Ok(None);
        }
        let out = self.read_record();
        if !matches!(out, Ok(Some(_))) {
            self.done = true;
        }
        out
    }

    fn read_record(&mut self) -> io::Result<Option<Record>> {
        let Some(head) = read_head(&mut self.r)? else {
            return Ok(None);
        };
        let mut data = vec![0u8; head.len as usize];
        if !read_exact_or_none(&mut self.r, &mut data)? {
            return Ok(None);
        }
        Ok(Some(Record {
            media: head.media,
            unix_ms: head.unix_ms,
            data,
        }))
    }

    /// Moves to the last key frame at or before `unix_ms`, or to the start when there is none.
    /// The next `next()` returns that key frame.
    pub fn seek(&mut self, unix_ms: i64) -> io::Result<()> {
        self.r.seek(SeekFrom::Start(self.data_start))?;
        self.done = false;
        let mut best = self.data_start;
        loop {
            let at = self.r.stream_position()?;
            let Some(head) = read_head(&mut self.r)? else {
                break;
            };
            if let Media::Video { key, .. } = head.media {
                if head.unix_ms > unix_ms {
                    break;
                }
                if key {
                    best = at;
                }
            }
            self.r.seek_relative(i64::from(head.len))?;
        }
        self.r.seek(SeekFrom::Start(best))?;
        Ok(())
    }
}

// ---- File names -------------------------------------------------------------------------
//
// Finished: `<camera hash>-<hd|sd|ext>-<first s>-<last s>.nvrclip`.
// Unfinished: `<camera hash>-<hd|sd|ext>-<pid>-<n>.nvrclip.part`.

const CLIP_EXT: &str = ".nvrclip";
const PART_EXT: &str = ".nvrclip.part";

#[derive(Debug, PartialEq, Eq)]
struct ParsedName {
    hash: String,
    stream: StreamKind,
    /// A finished clip's first and last second; for a `.part` its pid and counter.
    a: i64,
    b: i64,
    part: bool,
}

/// A canonical number: digits only, no sign, no leading zero, so a name that parses is a
/// name the cache itself would have written.
fn canonical_number(s: &str) -> Option<i64> {
    let n: i64 = s.parse().ok()?;
    (n >= 0 && n.to_string() == s).then_some(n)
}

/// Parses a file name of exactly one of the two shapes above.
fn parse_name(name: &str) -> Option<ParsedName> {
    let (stem, part) = match name.strip_suffix(PART_EXT) {
        Some(stem) => (stem, true),
        None => (name.strip_suffix(CLIP_EXT)?, false),
    };
    let mut it = stem.split('-');
    let (hash, stream, a, b) = (it.next()?, it.next()?, it.next()?, it.next()?);
    if it.next().is_some() {
        return None;
    }
    let hash_ok = hash.len() == 16 && hash.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    if !hash_ok {
        return None;
    }
    let (a, b) = (canonical_number(a)?, canonical_number(b)?);
    // A clip's span runs forwards; a name that says otherwise is not one we wrote.
    if !part && a > b {
        return None;
    }
    Some(ParsedName {
        hash: hash.to_owned(),
        stream: stream_from_word(stream)?,
        a,
        b,
        part,
    })
}

fn clip_name(key: &ClipKey, from: i64, to: i64) -> String {
    format!(
        "{}-{}-{from}-{to}{CLIP_EXT}",
        camera_hash(&key.camera),
        stream_word(key.stream)
    )
}

/// A file in the cache folder that passed every check for being the cache's own.
struct Own {
    name: ParsedName,
    /// `None` when it is a clip of another version of the format.
    key: Option<ClipKey>,
    size: u64,
    modified: SystemTime,
}

/// The four checks before the cache touches a file it did not just create: the name has
/// exactly one of the two shapes, it is a regular file (not a link, not a folder) directly in
/// the folder, it starts with our magic, and its camera hash matches the one in its name.
/// Anything else is not ours and is never deleted or counted.
///
/// `Ok(None)` is for a file that is missing, or was read and is genuinely not ours. A failure
/// to look or read (no file handles left, no permission) is an error instead, so that a
/// passing problem is never taken for "not ours".
fn classify(dir: &Path, file_name: &str) -> io::Result<Option<Own>> {
    let not_found = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    let Some(name) = parse_name(file_name) else {
        return Ok(None);
    };
    let path = dir.join(file_name);
    // `symlink_metadata` does not follow a link, so a link named like a clip is not a file.
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return Ok(None),
        Err(e) if not_found(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let probed = match File::open(&path).and_then(|mut f| probe(&mut f)) {
        Ok(p) => p,
        Err(e) if not_found(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let key = match probed {
        // A header cut short is only credible on an unfinished clip.
        Probe::Truncated if name.part => None,
        Probe::Truncated => return Ok(None),
        Probe::Ours(key) => {
            if camera_hash(&key.camera) != name.hash || key.stream != name.stream {
                return Ok(None);
            }
            Some(key)
        }
        Probe::OtherVersion => None,
        Probe::NotOurs => return Ok(None),
    };
    Ok(Some(Own {
        name,
        key,
        size: meta.len(),
        modified: meta.modified().unwrap_or(UNIX_EPOCH),
    }))
}

/// How long an unfinished clip must go untouched before the next start treats it as left over.
const STALE_PART: Duration = Duration::from_secs(10 * 60);

/// How often skipped unfinished clips are looked at again.
const SWEEP_EVERY: Duration = Duration::from_secs(60);

fn is_stale(modified: SystemTime) -> bool {
    SystemTime::now()
        .duration_since(modified)
        // A modified time in the future (the clock was set back) is no sign of a live writer.
        .map_or(true, |age| age > STALE_PART)
}

/// What `remove_own` did.
#[derive(Debug, PartialEq, Eq)]
enum Removed {
    Done,
    /// There was nothing to delete.
    Gone,
    /// The file is not one the cache wrote, so it was left alone.
    NotOurs,
}

/// Deletes a file only after `classify` accepts it.
///
/// # Errors
/// When the delete itself fails.
fn remove_own(dir: &Path, file_name: &str) -> io::Result<Removed> {
    match fs::symlink_metadata(dir.join(file_name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Removed::Gone),
        _ => {}
    }
    if classify(dir, file_name)?.is_none() {
        return Ok(Removed::NotOurs);
    }
    match fs::remove_file(dir.join(file_name)) {
        Ok(()) => Ok(Removed::Done),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Removed::Gone),
        Err(e) => Err(e),
    }
}

// ---- The cache --------------------------------------------------------------------------

/// What `Cache::reserve` decided.
enum Reserved {
    /// The same clip is already in the index or being completed.
    Duplicate,
    /// The name's file is still being deleted for another clip.
    Taken,
    /// Over the cap, or only clips in use could make room.
    NoRoom,
    /// Booked; these clips left the index and their files are to be deleted.
    Victims(Vec<(String, Clip)>),
}

/// What became of a finished clip.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The clip is in the cache (or an identical span already was).
    Kept,
    /// It was not kept: it has no video, it is over the cap, or the room could not be made
    /// without deleting a clip in use. Nothing was deleted for it.
    Refused,
}

/// Least-recently-used order: when it was last used, then a counter that breaks ties exactly
/// within a run. After a restart only the file's modified time is known and the counter is 0.
type Used = (SystemTime, u64);

struct Clip {
    key: ClipKey,
    from: i64,
    to: i64,
    size: u64,
    used: Used,
    /// Readers holding this clip. A pinned clip is never deleted.
    pins: u32,
    /// To be deleted once nobody reads it, and not offered any more.
    doomed: bool,
}

#[derive(Default)]
struct State {
    /// By file name.
    clips: HashMap<String, Clip>,
    total: u64,
    counter: u64,
    /// Final names booked by clips being completed. A second clip of the same name is not
    /// completed alongside.
    pending: HashSet<String>,
    /// Names of victims booked for deletion whose files may still exist.
    deleting: HashSet<String>,
    /// Unfinished clips of another process that open found too fresh to remove.
    skipped: Vec<String>,
    /// When `skipped` was last looked at; `None` means due now.
    swept: Option<Instant>,
}

impl State {
    fn stamp(&mut self) -> Used {
        self.counter += 1;
        (SystemTime::now(), self.counter)
    }

    fn forget(&mut self, name: &str) -> Option<Clip> {
        let clip = self.clips.remove(name)?;
        self.total -= clip.size;
        Some(clip)
    }
}

struct Inner {
    dir: PathBuf,
    cap: AtomicU64,
    state: Mutex<State>,
    parts: AtomicU64,
}

/// The on-disk store. Cheap to clone; every clone is the same cache.
#[derive(Clone)]
pub struct Cache {
    inner: Arc<Inner>,
}

impl Cache {
    /// Opens the cache at `dir` (created if missing) with a size cap in bytes. Indexes the
    /// finished clips the cache wrote earlier and removes its unfinished or old-format ones.
    /// Anything else in `dir` is left alone and not counted.
    ///
    /// # Errors
    /// When `dir` can't be created or listed.
    pub fn open(dir: &Path, cap: u64) -> io::Result<Cache> {
        fs::create_dir_all(dir)?;
        only_for_this_user(dir);
        let mut state = State::default();
        for entry in fs::read_dir(dir)? {
            let Ok(entry) = entry else {
                log::warn!("cache: skipped a folder entry that can't be read");
                continue;
            };
            let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let own = match classify(dir, &file_name) {
                Ok(Some(own)) => own,
                Ok(None) => continue,
                Err(e) => {
                    log::warn!("cache: can't look at {file_name}: {e}");
                    continue;
                }
            };
            match own.key {
                Some(key) if !own.name.part => {
                    state.total += own.size;
                    state.clips.insert(
                        file_name,
                        Clip {
                            key,
                            from: own.name.a,
                            to: own.name.b,
                            size: own.size,
                            used: (own.modified, 0),
                            pins: 0,
                            doomed: false,
                        },
                    );
                }
                // An unfinished clip may be another running nvrlink's: a live writer keeps
                // touching it, so only a long-untouched one is a leftover.
                _ if own.name.part && !is_stale(own.modified) => state.skipped.push(file_name),
                // Unfinished, or another version: of no use and ours to remove.
                _ => match remove_own(dir, &file_name) {
                    Ok(Removed::Done) => log::debug!("cache: removed leftover {file_name}"),
                    Ok(_) => {}
                    Err(e) => log::warn!("cache: can't remove leftover {file_name}: {e}"),
                },
            }
        }
        state.swept = Some(Instant::now());
        log::info!(
            "cache: {} holds {} clips, {} MB",
            dir.display(),
            state.clips.len(),
            state.total / 1_000_000
        );
        Ok(Cache {
            inner: Arc::new(Inner {
                dir: dir.to_owned(),
                cap: AtomicU64::new(cap),
                state: Mutex::new(state),
                parts: AtomicU64::new(0),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // The state is consistent between statements, so a panic elsewhere doesn't poison it.
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Looks again, at most once a minute, at unfinished clips of other processes that open
    /// found too fresh, and removes those that have since gone stale.
    fn sweep_leftovers(&self) {
        let names = {
            let mut state = self.lock();
            let due = state.swept.is_none_or(|t| t.elapsed() >= SWEEP_EVERY);
            if state.skipped.is_empty() || !due {
                return;
            }
            state.swept = Some(Instant::now());
            std::mem::take(&mut state.skipped)
        };
        let mut still_live = Vec::new();
        for name in names {
            match classify(&self.inner.dir, &name) {
                Ok(Some(own)) if !is_stale(own.modified) => still_live.push(name),
                Ok(Some(_)) => match remove_own(&self.inner.dir, &name) {
                    Ok(Removed::Done) => log::debug!("cache: removed leftover {name}"),
                    Ok(_) => {}
                    Err(e) => log::warn!("cache: can't remove leftover {name}: {e}"),
                },
                Ok(None) => {}
                Err(e) => {
                    log::warn!("cache: can't look at {name}: {e}");
                    still_live.push(name);
                }
            }
        }
        self.lock().skipped.extend(still_live);
    }

    /// The bytes the cached clips take, and how many there are.
    pub fn usage(&self) -> (u64, usize) {
        let state = self.lock();
        (state.total, state.clips.len())
    }

    pub fn cap(&self) -> u64 {
        self.inner.cap.load(Ordering::Relaxed)
    }

    /// Another size cap in bytes: the least recently used clips go until the rest fits.
    pub fn set_cap(&self, cap: u64) {
        self.inner.cap.store(cap, Ordering::Relaxed);
        let victims = {
            let mut state = self.lock();
            let over = state.total.saturating_sub(cap);
            let names = Self::oldest(&state, over).0;
            Self::book(&mut state, names)
        };
        self.delete_or_keep(victims);
    }

    /// Deletes every clip of the cameras `which` says yes to. One that is being read goes as
    /// soon as it is closed, and is not offered any more.
    pub fn remove_cameras(&self, which: impl Fn(&str) -> bool) {
        let victims = {
            let mut state = self.lock();
            let mut names = Vec::new();
            for (name, clip) in &mut state.clips {
                if !which(&clip.key.camera) {
                    continue;
                }
                if clip.pins > 0 {
                    clip.doomed = true;
                } else {
                    names.push(name.clone());
                }
            }
            Self::book(&mut state, names)
        };
        self.delete_or_keep(victims);
    }

    /// Takes clips out of the index for deletion.
    fn book(state: &mut State, names: Vec<String>) -> Vec<(String, Clip)> {
        let victims: Vec<_> = names
            .into_iter()
            .filter_map(|n| state.forget(&n).map(|c| (n, c)))
            .collect();
        state
            .deleting
            .extend(victims.iter().map(|(n, _)| n.clone()));
        victims
    }

    /// Deletes the victims' files. One that can't be deleted now is back in the books.
    fn delete_or_keep(&self, victims: Vec<(String, Clip)>) {
        let failed = self.delete_victims(victims);
        let mut state = self.lock();
        for (name, clip) in failed {
            state.total += clip.size;
            state.clips.insert(name, clip);
        }
    }

    /// The least recently used clips nobody reads that free `need` bytes, and what they free
    /// (less than `need` when there aren't enough).
    fn oldest(state: &State, need: u64) -> (Vec<String>, u64) {
        let mut idle: Vec<_> = state.clips.iter().filter(|(_, c)| c.pins == 0).collect();
        idle.sort_by(|(an, a), (bn, b)| (a.used, an).cmp(&(b.used, bn)));
        let mut freed = 0;
        let mut names = Vec::new();
        for (victim, clip) in idle {
            if freed >= need {
                break;
            }
            freed += clip.size;
            names.push(victim.clone());
        }
        (names, freed)
    }

    /// Starts a new clip. Nothing is kept until `ClipWriter::finish`.
    ///
    /// # Errors
    /// When the unfinished file can't be created.
    pub fn writer(&self, key: ClipKey) -> io::Result<ClipWriter> {
        self.sweep_leftovers();
        let (path, file) = self.create_part(&key)?;
        let mut out = BufWriter::new(file);
        // Flushed at once, so a crash leaves a header the next start recognises as ours.
        if let Err(e) = write_header(&mut out, &key).and_then(|()| out.flush()) {
            drop(out);
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        Ok(ClipWriter {
            cache: self.clone(),
            key,
            path,
            out: Some(out),
            first: None,
            last: 0,
        })
    }

    /// Creates the unfinished file under a name that does not exist yet. `create_new` neither
    /// truncates a file nor follows a link at that name; a taken name is skipped.
    fn create_part(&self, key: &ClipKey) -> io::Result<(PathBuf, File)> {
        for _ in 0..16 {
            let n = self.inner.parts.fetch_add(1, Ordering::Relaxed);
            let name = format!(
                "{}-{}-{}-{n}{PART_EXT}",
                camera_hash(&key.camera),
                stream_word(key.stream),
                std::process::id()
            );
            let path = self.inner.dir.join(name);
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => return Ok((path, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free name for an unfinished clip",
        ))
    }

    /// The finished clip of `key` that covers the whole span `from..=to` (Unix seconds), as
    /// its file name. Of several, the one with the narrowest span, then the lowest name.
    fn find(state: &State, key: &ClipKey, from: i64, to: i64) -> Option<String> {
        state
            .clips
            .iter()
            .filter(|(_, c)| !c.doomed && c.key == *key && c.from <= from && to <= c.to)
            .min_by_key(|(n, c)| (c.to - c.from, (*n).clone()))
            .map(|(n, _)| n.clone())
    }

    /// Gives a finished `.part` its final name and indexes it, making room under the cap
    /// first. The caller removes the `.part` unless this returns `Kept`.
    ///
    /// The lock is held only to decide and to book: victims are taken out of the index and
    /// the new clip's bytes are counted before the files are deleted and renamed, so a
    /// concurrent `contains` from the UI never waits on the disk.
    fn adopt(&self, part: &Path, key: &ClipKey, from: i64, to: i64) -> io::Result<Outcome> {
        self.sweep_leftovers();
        let size = fs::metadata(part)?.len();
        let name = clip_name(key, from, to);
        let dest = self.inner.dir.join(&name);
        // Something is at the final name that the cache does not know: not ours to replace.
        match fs::symlink_metadata(&dest) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                log::warn!("cache: can't check {name}: {e}");
                return Ok(Outcome::Refused);
            }
            Ok(_) if self.lock().clips.contains_key(&name) => return self.already_cached(part),
            Ok(_) => {
                log::warn!("cache: {name} is taken by a file the cache did not write");
                return Ok(Outcome::Refused);
            }
        }
        let victims = match self.reserve(&name, size) {
            Reserved::Duplicate => return self.already_cached(part),
            Reserved::Taken | Reserved::NoRoom => {
                log::debug!("cache: no room for {name} ({size} bytes)");
                return Ok(Outcome::Refused);
            }
            Reserved::Victims(v) => v,
        };
        let failed = self.delete_victims(victims);
        if !failed.is_empty() {
            self.unreserve(&name, size, failed);
            return Ok(Outcome::Refused);
        }
        match self.place(part, &dest) {
            Ok(true) => {}
            Ok(false) => {
                self.unreserve(&name, size, Vec::new());
                return Ok(Outcome::Refused);
            }
            Err(e) => {
                self.unreserve(&name, size, Vec::new());
                return Err(e);
            }
        }
        let mut state = self.lock();
        state.pending.remove(&name);
        let used = state.stamp();
        let clip = Clip {
            key: key.clone(),
            from,
            to,
            size,
            used,
            pins: 0,
            doomed: false,
        };
        // Nothing should be indexed under a pending name; if it is, keep the books right.
        if let Some(old) = state.clips.insert(name.clone(), clip) {
            state.total -= old.size;
            if let Some(c) = state.clips.get_mut(&name) {
                c.pins = old.pins;
            }
        }
        log::debug!("cache: kept {name} ({size} bytes)");
        Ok(Outcome::Kept)
    }

    /// The same span is already cached or on its way; the new copy adds nothing.
    fn already_cached(&self, part: &Path) -> io::Result<Outcome> {
        fs::remove_file(part)?;
        Ok(Outcome::Kept)
    }

    /// Gives the finished `part` its final name without replacing anything: a hard link fails
    /// when the name exists, where a rename would silently overwrite. Returns `false` when
    /// the name was taken. Where hard links are not supported, falls back to checking and
    /// renaming, which leaves a small gap.
    fn place(&self, part: &Path, dest: &Path) -> io::Result<bool> {
        match fs::hard_link(part, dest) {
            Ok(()) => {
                if let Err(e) = fs::remove_file(part) {
                    // The clip is in place; the extra name goes at the next start.
                    log::warn!("cache: can't remove the unfinished name: {e}");
                }
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                log::warn!("cache: the final name was taken just now");
                Ok(false)
            }
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                if fs::symlink_metadata(dest).is_ok() {
                    return Ok(false);
                }
                fs::rename(part, dest).map(|()| true)
            }
            Err(e) => Err(e),
        }
    }

    /// Books `size` bytes and the final `name` for a new clip. Picks the least recently used
    /// clips that are not in use until it fits under the cap, takes them out of the index and
    /// returns them for deletion. Nothing changes unless it returns `Victims`.
    fn reserve(&self, name: &str, size: u64) -> Reserved {
        let cap = self.cap();
        if size > cap {
            return Reserved::NoRoom;
        }
        let mut state = self.lock();
        if state.clips.contains_key(name) || state.pending.contains(name) {
            return Reserved::Duplicate;
        }
        // Its file may still be waiting to be deleted as another clip's victim.
        if state.deleting.contains(name) {
            return Reserved::Taken;
        }
        let need = (state.total + size).saturating_sub(cap);
        let (names, freed) = Self::oldest(&state, need);
        if freed < need {
            return Reserved::NoRoom;
        }
        let victims = Self::book(&mut state, names);
        state.pending.insert(name.to_owned());
        state.total += size;
        Reserved::Victims(victims)
    }

    /// Deletes the victims' files. A file already gone, or no longer one of ours, is just
    /// dropped from the books. Returns the victims whose delete failed.
    fn delete_victims(&self, victims: Vec<(String, Clip)>) -> Vec<(String, Clip)> {
        let names: Vec<_> = victims.iter().map(|(n, _)| n.clone()).collect();
        let mut failed = Vec::new();
        for (name, clip) in victims {
            match remove_own(&self.inner.dir, &name) {
                Ok(Removed::Done) => log::debug!("cache: evicted {name}"),
                Ok(Removed::Gone) => log::debug!("cache: {name} was already gone"),
                Ok(Removed::NotOurs) => log::warn!("cache: {name} is no longer a clip of ours"),
                Err(e) => {
                    log::warn!("cache: can't delete {name}: {e}");
                    failed.push((name, clip));
                }
            }
        }
        let mut state = self.lock();
        for name in names {
            state.deleting.remove(&name);
        }
        drop(state);
        failed
    }

    /// Gives back a booking: the new clip's bytes and name, and clips that could not be
    /// deleted.
    fn unreserve(&self, name: &str, size: u64, failed: Vec<(String, Clip)>) {
        let mut state = self.lock();
        state.pending.remove(name);
        state.total -= size;
        for (name, clip) in failed {
            state.total += clip.size;
            state.clips.insert(name, clip);
        }
    }

    /// Opens the clip of `key` that covers the span `from..=to` (Unix seconds) for reading.
    /// Counts as a use, and the clip can't be deleted while the reader lives. `None` on a miss.
    pub fn open_clip(&self, key: &ClipKey, from: i64, to: i64) -> Option<ClipReader> {
        // Pin first, so the clip can't be evicted while its file is opened outside the lock.
        let (name, used) = {
            let mut state = self.lock();
            let name = Self::find(&state, key, from, to)?;
            let used = state.stamp();
            let clip = state.clips.get_mut(&name)?;
            clip.used = used;
            clip.pins += 1;
            (name, used)
        };
        let path = self.inner.dir.join(&name);
        let reader = match File::open(&path).and_then(Reader::new) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("cache: can't open {name}: {e}");
                self.give_up_on(&name, &e);
                return None;
            }
        };
        // The modified time carries the order of use across a restart. Best effort: the
        // in-memory order is exact either way.
        if let Err(e) = touch(&path, used.0) {
            log::warn!("cache: can't mark {name} used: {e}");
        }
        Some(ClipReader {
            reader: Some(reader),
            cache: self.clone(),
            name,
        })
    }

    /// After a failed open: forgets a clip whose file is gone or damaged (and removes the
    /// damaged file when it is still recognisably ours), unless someone else is reading it.
    /// A passing I/O error forgets nothing.
    fn give_up_on(&self, name: &str, error: &io::Error) {
        let gone = error.kind() == io::ErrorKind::NotFound;
        let damaged = error.kind() == io::ErrorKind::InvalidData;
        let mut state = self.lock();
        let Some(clip) = state.clips.get_mut(name) else {
            return;
        };
        clip.pins = clip.pins.saturating_sub(1);
        if !(gone || damaged) || clip.pins > 0 {
            return;
        }
        state.forget(name);
        drop(state);
        if damaged {
            match remove_own(&self.inner.dir, name) {
                Ok(Removed::Done) => log::debug!("cache: removed damaged {name}"),
                Ok(_) => {}
                Err(e) => log::warn!("cache: can't remove damaged {name}: {e}"),
            }
        }
    }

    /// Whether a clip covers the span `from..=to` (Unix seconds). Does not count as a use.
    #[cfg(test)]
    pub fn contains(&self, key: &ClipKey, from: i64, to: i64) -> bool {
        self.size_of(key, from, to).is_some()
    }

    /// The size of the clip that covers the span `from..=to` (Unix seconds), if there is one.
    /// Does not count as a use.
    pub fn size_of(&self, key: &ClipKey, from: i64, to: i64) -> Option<u64> {
        let state = self.lock();
        let name = Self::find(&state, key, from, to)?;
        state.clips.get(&name).map(|c| c.size)
    }
}

/// Keeps other users of this computer out of the cache folder (best effort; on Windows the
/// user's own app folder is that already).
fn only_for_this_user(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)) {
            log::warn!("cache: can't close the folder to other users: {e}");
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Sets a file's modified time. Opened for writing only because Windows requires it.
fn touch(path: &Path, when: SystemTime) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_modified(when)
}

/// A clip open for reading. While it lives the clip is not deleted.
pub struct ClipReader {
    /// `None` only while it is dropped.
    reader: Option<Reader<File>>,
    cache: Cache,
    name: String,
}

impl ClipReader {
    /// See `Reader::next`.
    pub fn next(&mut self) -> io::Result<Option<Record>> {
        self.reader.as_mut().map_or(Ok(None), Reader::next)
    }

    /// See `Reader::seek`.
    pub fn seek(&mut self, unix_ms: i64) -> io::Result<()> {
        self.reader.as_mut().map_or(Ok(()), |r| r.seek(unix_ms))
    }

    /// The first and last Unix second it covers.
    pub fn span(&self) -> (i64, i64) {
        let state = self.cache.lock();
        state
            .clips
            .get(&self.name)
            .map_or((0, 0), |c| (c.from, c.to))
    }
}

impl Drop for ClipReader {
    fn drop(&mut self) {
        // Windows doesn't delete an open file.
        self.reader = None;
        let victims = {
            let mut state = self.cache.lock();
            let Some(clip) = state.clips.get_mut(&self.name) else {
                return;
            };
            clip.pins = clip.pins.saturating_sub(1);
            if !clip.doomed || clip.pins > 0 {
                return;
            }
            Cache::book(&mut state, vec![self.name.clone()])
        };
        self.cache.delete_or_keep(victims);
    }
}

/// Opens the cache at `dir` under `cap`, unless there is no folder or it overlaps the
/// folder of the saved clips (see `apart`): then there is no cache.
fn open_apart_from(dir: Option<PathBuf>, saved: &Path, cap: u64) -> Option<Cache> {
    let Some(dir) = dir else {
        log::warn!("cache: no cache folder for this user; event clips will not be kept");
        return None;
    };
    if !apart(&dir, saved) {
        log::warn!("cache: the cache folder overlaps the saved clips folder; no cache is kept");
        return None;
    }
    match Cache::open(&dir, cap) {
        Ok(cache) => Some(cache),
        Err(e) => {
            log::warn!("cache: can't open {}: {e}", dir.display());
            None
        }
    }
}

impl Cache {
    /// The cache at `dir` (see [`cache_dir`]) with the size cap `cap` in bytes. `None` (with a
    /// warning) when there is no such folder, it overlaps the folder of the clips the user
    /// saves, or it can't be opened: every lookup then misses.
    pub fn open_at(dir: Option<PathBuf>, cap: u64) -> Option<Cache> {
        open_apart_from(dir, &crate::fetch::clips_dir(), cap)
    }
}

/// Writes one clip. Dropping it without `finish` removes the unfinished file.
pub struct ClipWriter {
    cache: Cache,
    key: ClipKey,
    path: PathBuf,
    /// `None` once the clip has failed or finished.
    out: Option<BufWriter<File>>,
    first: Option<i64>,
    last: i64,
}

impl ClipWriter {
    /// Adds a video access unit as the recorder sent it, with its Unix time in ms.
    ///
    /// # Errors
    /// When the time is negative, the data is over 16 MiB, or the write fails. The clip is
    /// then discarded and later calls fail too.
    pub fn video(&mut self, codec: Codec, key: bool, unix_ms: i64, data: &[u8]) -> io::Result<()> {
        if unix_ms < 0 {
            self.discard();
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative time"));
        }
        self.put(Media::Video { codec, key }, unix_ms, data)?;
        self.first.get_or_insert(unix_ms);
        self.last = self.last.max(unix_ms);
        Ok(())
    }

    /// Adds a camera audio packet as sent, with the Unix time (ms) of the video it came with.
    ///
    /// # Errors
    /// As for `video`.
    pub fn audio(&mut self, codec: AudioCodec, unix_ms: i64, data: &[u8]) -> io::Result<()> {
        if unix_ms < 0 {
            self.discard();
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative time"));
        }
        self.put(Media::Audio(codec), unix_ms, data)
    }

    fn put(&mut self, media: Media, unix_ms: i64, data: &[u8]) -> io::Result<()> {
        let Some(out) = self.out.as_mut() else {
            return Err(io::Error::other("the clip was already discarded"));
        };
        let result = write_record(out, media, unix_ms, data);
        if let Err(e) = &result {
            log::warn!("cache: write failed, clip discarded: {e}");
            self.discard();
        }
        result
    }

    /// Closes and removes the unfinished file.
    fn discard(&mut self) {
        if self.out.take().is_some()
            && let Err(e) = fs::remove_file(&self.path)
        {
            log::warn!("cache: can't remove the unfinished clip: {e}");
        }
    }

    /// Completes the clip: makes room under the cap, then gives it its final name.
    ///
    /// # Errors
    /// When the clip already failed, or the file can't be closed or renamed (it is then gone).
    pub fn finish(mut self) -> io::Result<Outcome> {
        let out = self
            .out
            .take()
            .ok_or_else(|| io::Error::other("the clip was already discarded"))?;
        let flushed = out.into_inner().map_err(io::IntoInnerError::into_error);
        let result = flushed.and_then(|file| {
            drop(file);
            match self.first {
                Some(first) => {
                    self.cache
                        .adopt(&self.path, &self.key, first / 1000, self.last / 1000)
                }
                None => Ok(Outcome::Refused),
            }
        });
        if !matches!(result, Ok(Outcome::Kept)) {
            let _ = fs::remove_file(&self.path);
        }
        result
    }
}

impl Drop for ClipWriter {
    fn drop(&mut self) {
        self.discard();
    }
}

/// Whether the cache folder and the saved clips folder are clear of each other: not the same
/// folder, and neither inside the other. Compared after resolving symlinks in the part that
/// exists, so a link can't hide an overlap.
pub fn apart(cache: &Path, saved: &Path) -> bool {
    let (cache, saved) = (resolve(cache), resolve(saved));
    !(cache.starts_with(&saved) || saved.starts_with(&cache))
}

/// `path` with symlinks resolved as far as it exists, then `.` and `..` folded in the rest
/// (neither folder need exist yet). The existing part goes first: folding `..` before
/// resolving a link would step out of the link's folder instead of its target's parent.
fn resolve(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut existing = PathBuf::new();
    let mut tail = Vec::new();
    for c in path.components() {
        if tail.is_empty() {
            let next = existing.join(c);
            if next.exists() {
                existing = next;
                continue;
            }
        }
        tail.push(c);
    }
    let mut out = existing.canonicalize().unwrap_or(existing);
    for c in tail {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_the_os_cache_location() {
        // Bases must be absolute on the OS running the test: "/home/u" has no drive letter, so
        // on Windows it is relative and would be refused.
        let root = PathBuf::from(if cfg!(windows) { r"C:\" } else { "/" });
        let at = |p: &str| root.join(p);
        let env = |k: &str| match k {
            "HOME" => Some(at("home/u")),
            "XDG_CACHE_HOME" => Some(at("xdg")),
            "LOCALAPPDATA" => Some(at("local")),
            _ => None,
        };
        let tail = |p: Option<PathBuf>| p.unwrap();
        assert_eq!(
            tail(cache_dir_from(Os::Mac, env)),
            at("home/u/Library/Caches/nvrlink/event-clips")
        );
        assert_eq!(
            tail(cache_dir_from(Os::Windows, env)),
            at("local/nvrlink/cache/event-clips")
        );
        assert_eq!(
            tail(cache_dir_from(Os::Other, env)),
            at("xdg/nvrlink/event-clips")
        );
        // XDG_CACHE_HOME unset or relative: fall back to ~/.cache.
        let home_only = |k: &str| (k == "HOME").then(|| at("home/u"));
        let relative = |k: &str| match k {
            "HOME" => Some(at("home/u")),
            "XDG_CACHE_HOME" => Some(PathBuf::from("rel")),
            _ => None,
        };
        for e in [&home_only as &dyn Fn(&str) -> Option<PathBuf>, &relative] {
            assert_eq!(
                tail(cache_dir_from(Os::Other, e)),
                at("home/u/.cache/nvrlink/event-clips")
            );
        }
    }

    fn video(ms: i64, key: bool, data: &[u8]) -> Record {
        Record {
            media: Media::Video {
                codec: Codec::H264,
                key,
            },
            unix_ms: ms,
            data: data.to_vec(),
        }
    }

    fn audio(ms: i64, codec: AudioCodec, data: &[u8]) -> Record {
        Record {
            media: Media::Audio(codec),
            unix_ms: ms,
            data: data.to_vec(),
        }
    }

    fn key(camera: &str, stream: StreamKind) -> ClipKey {
        ClipKey {
            camera: camera.into(),
            stream,
        }
    }

    fn encode(key: &ClipKey, recs: &[Record]) -> Vec<u8> {
        let mut out = Vec::new();
        write_header(&mut out, key).unwrap();
        for r in recs {
            write_record(&mut out, r.media, r.unix_ms, &r.data).unwrap();
        }
        out
    }

    fn read_all(r: &mut Reader<io::Cursor<Vec<u8>>>) -> Vec<Record> {
        std::iter::from_fn(|| r.next().unwrap()).collect()
    }

    #[test]
    fn records_come_back_with_their_times() {
        let k = key("192.0.2.1:9000/ch0", StreamKind::Sub);
        let recs = vec![
            video(36_000_000, true, b"\0\0\0\x01key0"),
            audio(36_000_000, AudioCodec::Aac, b"aac0"),
            video(36_000_040, false, b"\0\0\0\x01delta"),
            audio(36_000_040, AudioCodec::Adpcm, b"adpcm"),
            Record {
                media: Media::Video {
                    codec: Codec::Hevc,
                    key: true,
                },
                unix_ms: 36_004_000,
                data: b"hevc".to_vec(),
            },
        ];
        let mut r = Reader::new(io::Cursor::new(encode(&k, &recs))).unwrap();
        assert_eq!(r.key(), &k);
        assert_eq!(read_all(&mut r), recs);
    }

    #[test]
    fn reading_from_a_time_starts_at_the_key_frame_before_it() {
        let k = key("c", StreamKind::Main);
        let recs = vec![
            audio(0, AudioCodec::Aac, b"a"),
            video(0, true, b"k0"),
            video(2_000, false, b"d"),
            audio(4_000, AudioCodec::Aac, b"a4"),
            video(4_000, true, b"k4"),
            video(5_000, false, b"d5"),
            video(8_000, true, b"k8"),
        ];
        let mut r = Reader::new(io::Cursor::new(encode(&k, &recs))).unwrap();
        r.seek(5_000).unwrap();
        assert_eq!(r.next().unwrap().unwrap().data, b"k4");
        // Exactly on a key frame lands on it; before the first key frame lands on the start.
        r.seek(8_000).unwrap();
        assert_eq!(r.next().unwrap().unwrap().data, b"k8");
        r.seek(-1).unwrap();
        assert_eq!(r.next().unwrap().unwrap().data, b"a");
        // Seeking again after reading to the end works.
        while r.next().unwrap().is_some() {}
        r.seek(4_500).unwrap();
        assert_eq!(r.next().unwrap().unwrap().data, b"k4");
    }

    #[test]
    fn a_clip_cut_short_ends_without_an_error() {
        let k = key("c", StreamKind::Main);
        let full = encode(&k, &[video(0, true, b"first"), video(40, false, b"second")]);
        // Cut inside the second record's payload, then inside its head.
        for cut in [full.len() - 2, full.len() - 6 - RECORD_HEAD + 3] {
            let mut r = Reader::new(io::Cursor::new(full[..cut].to_vec())).unwrap();
            assert_eq!(read_all(&mut r), [video(0, true, b"first")]);
            r.seek(10).unwrap();
            assert_eq!(r.next().unwrap().unwrap().data, b"first");
        }
    }

    #[test]
    fn a_record_that_cannot_be_real_stops_the_read() {
        let k = key("c", StreamKind::Main);
        let mut bytes = encode(&k, &[video(0, true, b"ok")]);
        let mut bad = Vec::new();
        write_record(&mut bad, video(40, false, b"x").media, 40, b"x").unwrap();
        bad[11..15].copy_from_slice(&(MAX_RECORD + 1).to_le_bytes());
        bytes.extend(bad);
        write_record(&mut bytes, video(80, false, b"after").media, 80, b"after").unwrap();
        let mut r = Reader::new(io::Cursor::new(bytes)).unwrap();
        assert_eq!(r.next().unwrap().unwrap().data, b"ok");
        assert!(r.next().is_err());
        assert!(
            r.next().unwrap().is_none(),
            "nothing after the bad record is trusted"
        );
        // The writer refuses what the reader would refuse.
        let big = video(0, true, &vec![0; MAX_RECORD as usize + 1]);
        assert!(write_record(&mut Vec::new(), big.media, 0, &big.data).is_err());
    }

    #[test]
    fn only_a_clip_of_this_version_opens() {
        let mut v2 = encode(&key("c", StreamKind::Main), &[]);
        v2[8..10].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(probe(&mut v2.as_slice()).unwrap(), Probe::OtherVersion);
        assert!(Reader::new(io::Cursor::new(v2)).is_err());
        assert_eq!(
            probe(&mut &b"not a clip at all"[..]).unwrap(),
            Probe::NotOurs
        );
        assert_eq!(probe(&mut &b"NVRC"[..]).unwrap(), Probe::Truncated);
        assert_eq!(probe(&mut &b""[..]).unwrap(), Probe::Truncated);
        assert_eq!(probe(&mut &b"NVRX"[..]).unwrap(), Probe::NotOurs);
        // Whole magic, then whatever: still the start of one of ours.
        assert_eq!(probe(&mut &b"NVRCLIP\0\x07"[..]).unwrap(), Probe::Truncated);
        let whole = encode(&key("c", StreamKind::Main), &[]);
        assert_eq!(
            probe(&mut &whole[..whole.len() - 1]).unwrap(),
            Probe::Truncated
        );
    }

    #[test]
    fn names_use_a_stable_hash_and_stream_words() {
        // FNV-1a 64 test vector: the empty string hashes to the offset basis.
        assert_eq!(camera_hash(""), "cbf29ce484222325");
        assert_eq!(camera_hash("a"), "af63dc4c8601ec8c");
        assert_ne!(
            camera_hash("192.0.2.1:9000/ch0"),
            camera_hash("192.0.2.2:9000/ch0")
        );
        for s in [StreamKind::Main, StreamKind::Sub, StreamKind::Extern] {
            assert_eq!(stream_from_word(stream_word(s)), Some(s));
            assert_eq!(stream_from_tag(stream_tag(s)), Some(s));
        }
    }

    /// A folder of its own under the system temp folder, removed afterwards.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("nvrlink-cache-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn names(&self) -> Vec<String> {
            let mut v: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const CAM: &str = "192.0.2.1:9000/ch1";

    fn hd(camera: &str) -> ClipKey {
        key(camera, StreamKind::Main)
    }

    /// Adds a clip of two video frames, at `from` and `to` seconds, each with `pad` bytes.
    fn put(cache: &Cache, k: &ClipKey, from: i64, to: i64, pad: usize) -> Outcome {
        let mut w = cache.writer(k.clone()).unwrap();
        w.video(Codec::H264, true, from * 1000, &vec![7; pad])
            .unwrap();
        w.video(Codec::H264, false, to * 1000, &vec![7; pad])
            .unwrap();
        w.finish().unwrap()
    }

    #[test]
    fn a_clip_is_found_by_camera_stream_and_span() {
        let dir = Scratch::new("find");
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        // 10:00:00 to 10:02:00.
        assert_eq!(put(&cache, &hd(CAM), 36_000, 36_120, 10), Outcome::Kept);
        assert!(cache.contains(&hd(CAM), 36_030, 36_090), "inside");
        assert!(cache.contains(&hd(CAM), 36_000, 36_120), "exactly the clip");
        assert!(
            !cache.contains(&hd(CAM), 36_060, 36_180),
            "reaches past the end"
        );
        assert!(
            !cache.contains(&hd(CAM), 35_990, 36_060),
            "starts before it"
        );
        assert!(
            !cache.contains(&hd("192.0.2.1:9000/ch2"), 36_030, 36_090),
            "another camera"
        );
        assert!(
            !cache.contains(&key(CAM, StreamKind::Sub), 36_030, 36_090),
            "another stream"
        );
        // The same channel number on another device.
        assert!(!cache.contains(&hd("192.0.2.2:9000/ch1"), 36_030, 36_090));
    }

    #[test]
    fn a_clip_that_is_not_finished_is_never_offered_and_leaves_nothing() {
        let dir = Scratch::new("unfinished");
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        // Dropped without finish: the app closed or the fill was cancelled.
        let mut w = cache.writer(hd(CAM)).unwrap();
        w.video(Codec::H264, true, 36_000_000, b"x").unwrap();
        assert_eq!(dir.names().len(), 1, "the unfinished file exists meanwhile");
        drop(w);
        assert!(dir.names().is_empty());
        assert!(!cache.contains(&hd(CAM), 36_000, 36_000));
        // A write that fails part of the way: a record too long to be real.
        let mut w = cache.writer(hd(CAM)).unwrap();
        w.video(Codec::H264, true, 36_000_000, b"x").unwrap();
        let big = vec![0; MAX_RECORD as usize + 1];
        assert!(w.video(Codec::H264, false, 36_001_000, &big).is_err());
        assert!(dir.names().is_empty(), "the part that was written is gone");
        assert!(
            w.video(Codec::H264, false, 36_002_000, b"y").is_err(),
            "later writes fail too"
        );
        assert!(w.finish().is_err());
        assert!(!cache.contains(&hd(CAM), 36_000, 36_000));
        assert!(dir.names().is_empty());
        assert_eq!(cache.usage().0, 0);
    }

    #[test]
    fn the_same_span_added_twice_is_kept_once() {
        let dir = Scratch::new("twice");
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        // Two fills of one event running at once, finishing one after the other.
        let k = hd(CAM);
        let (mut a, mut b) = (
            cache.writer(k.clone()).unwrap(),
            cache.writer(k.clone()).unwrap(),
        );
        for w in [&mut a, &mut b] {
            w.video(Codec::H264, true, 36_000_000, &[7; 10]).unwrap();
            w.video(Codec::H264, false, 36_010_000, &[7; 10]).unwrap();
        }
        assert_eq!(a.finish().unwrap(), Outcome::Kept);
        let total = cache.usage().0;
        assert_eq!(b.finish().unwrap(), Outcome::Kept);
        assert_eq!(cache.usage().0, total);
        assert_eq!(dir.names().len(), 1, "no leftover part");
    }

    #[test]
    fn a_clip_without_video_is_not_kept() {
        let dir = Scratch::new("novideo");
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        let mut w = cache.writer(hd(CAM)).unwrap();
        w.audio(AudioCodec::Aac, 36_000_000, b"a").unwrap();
        assert_eq!(w.finish().unwrap(), Outcome::Refused);
        assert!(dir.names().is_empty());
    }

    #[test]
    fn opening_a_clip_marks_it_used_and_contains_does_not() {
        let dir = Scratch::new("used");
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        let k = hd(CAM);
        let mut w = cache.writer(k.clone()).unwrap();
        w.video(Codec::H264, true, 36_000_500, b"key").unwrap();
        w.audio(AudioCodec::Adpcm, 36_000_500, b"snd").unwrap();
        w.video(Codec::H264, false, 36_001_500, b"delta").unwrap();
        w.finish().unwrap();
        let file = dir.0.join(dir.names().remove(0));
        let long_ago = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        touch(&file, long_ago).unwrap();
        let modified = || fs::metadata(&file).unwrap().modified().unwrap();

        assert!(cache.contains(&k, 36_000, 36_001));
        assert_eq!(modified(), long_ago, "checking is not using");

        let mut r = cache.open_clip(&k, 36_000, 36_001).expect("a hit");
        assert!(modified() > long_ago, "opening is using");
        assert_eq!(r.span(), (36_000, 36_001));
        r.seek(36_001_000).unwrap();
        let got: Vec<_> = std::iter::from_fn(|| r.next().unwrap()).collect();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], video(36_000_500, true, b"key"));
        assert_eq!(got[1], audio(36_000_500, AudioCodec::Adpcm, b"snd"));
        assert_eq!(got[2], video(36_001_500, false, b"delta"));
        assert!(
            cache.open_clip(&k, 36_000, 36_100).is_none(),
            "a miss opens nothing"
        );
    }

    fn cam(n: u32) -> ClipKey {
        hd(&format!("192.0.2.1:9000/ch{n}"))
    }

    /// A cache that holds exactly two clips of `put(.., 100)`, with clips 1 and 2 in it.
    fn full_of_two(name: &str) -> (Scratch, Cache) {
        let dir = Scratch::new(name);
        let probe = Cache::open(&dir.0, 10_000).unwrap();
        put(&probe, &cam(0), 36_000, 36_010, 100);
        let one = probe.usage().0;
        fs::remove_dir_all(&dir.0).unwrap();
        let cache = Cache::open(&dir.0, 2 * one + one / 2).unwrap();
        assert_eq!(put(&cache, &cam(1), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(put(&cache, &cam(2), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(cache.usage().0, 2 * one);
        (dir, cache)
    }

    fn held(cache: &Cache) -> Vec<u32> {
        (1..=3)
            .filter(|n| cache.contains(&cam(*n), 36_000, 36_010))
            .collect()
    }

    #[test]
    fn the_cap_deletes_the_least_recently_used() {
        let (dir, cache) = full_of_two("lru");
        assert_eq!(put(&cache, &cam(3), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(held(&cache), [2, 3], "the oldest went, the rest stayed");
        assert_eq!(dir.names().len(), 2);

        // A clip read again is kept over an older one.
        let (_dir, cache) = full_of_two("lru-read");
        drop(cache.open_clip(&cam(1), 36_000, 36_010).unwrap());
        put(&cache, &cam(3), 36_000, 36_010, 100);
        assert_eq!(held(&cache), [1, 3]);

        // Only checking for it does not keep it.
        let (_dir, cache) = full_of_two("lru-contains");
        assert!(cache.contains(&cam(1), 36_000, 36_010));
        put(&cache, &cam(3), 36_000, 36_010, 100);
        assert_eq!(held(&cache), [2, 3]);
    }

    #[test]
    fn a_clip_over_the_cap_is_refused_and_nothing_goes_for_it() {
        let (dir, cache) = full_of_two("toobig");
        assert_eq!(
            put(&cache, &cam(3), 36_000, 36_010, 10_000),
            Outcome::Refused
        );
        assert_eq!(held(&cache), [1, 2]);
        assert_eq!(dir.names().len(), 2, "and no part of it is left");
    }

    #[test]
    fn a_clip_in_use_is_passed_over() {
        let (dir, cache) = full_of_two("pinned");
        // Clip 2 is read from, and held; clip 1 is then used after it. So 2 is the least
        // recently used, and is in use.
        let held_2 = cache.open_clip(&cam(2), 36_000, 36_010).unwrap();
        drop(cache.open_clip(&cam(1), 36_000, 36_010).unwrap());
        assert_eq!(put(&cache, &cam(3), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(
            held(&cache),
            [2, 3],
            "the next least recently used went instead"
        );

        // With every clip that could go in use, the new one is refused and nothing goes.
        let held_3 = cache.open_clip(&cam(3), 36_000, 36_010).unwrap();
        assert_eq!(put(&cache, &cam(1), 36_000, 36_010, 100), Outcome::Refused);
        assert_eq!(held(&cache), [2, 3]);
        assert_eq!(dir.names().len(), 2);
        // Let go, and there is room again.
        drop((held_2, held_3));
        assert_eq!(put(&cache, &cam(1), 36_000, 36_010, 100), Outcome::Kept);
    }

    #[test]
    fn a_smaller_cap_deletes_the_least_recently_used_at_once() {
        let (dir, cache) = full_of_two("smaller");
        drop(cache.open_clip(&cam(1), 36_000, 36_010).unwrap());
        let (bytes, clips) = cache.usage();
        assert_eq!(clips, 2);
        cache.set_cap(bytes / 2);
        assert_eq!(held(&cache), [1]);
        assert_eq!(cache.usage(), (bytes / 2, 1));
        assert_eq!(dir.names().len(), 1);
        // And a bigger one makes room.
        cache.set_cap(10_000);
        for n in [2, 3] {
            put(&cache, &cam(n), 36_000, 36_010, 100);
        }
        assert_eq!(held(&cache), [1, 2, 3]);
    }

    #[test]
    fn the_clips_of_some_cameras_are_deleted_even_while_one_is_read() {
        let (dir, cache) = full_of_two("remove");
        cache.set_cap(10_000);
        put(&cache, &cam(3), 36_000, 36_010, 100);
        let mut reading = cache.open_clip(&cam(1), 36_000, 36_010).unwrap();
        assert_eq!(reading.span(), (36_000, 36_010));
        let gone = [cam(1).camera, cam(2).camera];
        cache.remove_cameras(|c| gone.iter().any(|g| g == c));
        assert_eq!(held(&cache), [3], "neither is offered any more");
        assert!(reading.next().unwrap().is_some(), "the reader carries on");
        assert_eq!(dir.names().len(), 2);
        drop(reading);
        assert_eq!(dir.names().len(), 1, "then its file goes too");
        cache.remove_cameras(|_| true);
        assert_eq!(cache.usage(), (0, 0));
        assert!(dir.names().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_folder_is_closed_to_other_users() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Scratch::new("private");
        let _cache = Cache::open(&dir.0, 10_000).unwrap();
        let mode = fs::metadata(&dir.0).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// Makes a file look untouched for an hour, by its modified time.
    fn age(path: &Path) {
        touch(path, SystemTime::now() - Duration::from_secs(3_600)).unwrap();
    }

    /// Writes a file in the shape of a cached clip's name, with `bytes` in it.
    fn lookalike(dir: &Scratch, k: &ClipKey, from: i64, to: i64, bytes: &[u8]) -> PathBuf {
        let path = dir.0.join(clip_name(k, from, to));
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn only_the_caches_own_files_are_deleted() {
        let (dir, cache) = full_of_two("own");
        let total = cache.usage().0;
        drop(cache);
        // Things the cache did not write: a stranger's file, our name with no magic, our name
        // with a foreign camera hash, a folder named like a clip, and a link named like one.
        let stranger = dir.0.join("holiday.mp4");
        fs::write(&stranger, vec![1u8; 5_000]).unwrap();
        let no_magic = lookalike(&dir, &cam(5), 36_000, 36_010, &vec![2u8; 5_000]);
        let mut wrong_hash = encode(&cam(6), &[]);
        wrong_hash.extend([3u8; 5_000]);
        let borrowed = lookalike(&dir, &cam(7), 36_000, 36_010, &wrong_hash);
        let folder = dir.0.join(clip_name(&cam(8), 36_000, 36_010));
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("inner.txt"), b"keep").unwrap();
        let nested = folder.join(clip_name(&cam(9), 36_000, 36_010));
        fs::write(&nested, encode(&cam(9), &[])).unwrap();
        #[cfg(unix)]
        let link = {
            let target = dir.0.join("elsewhere.dat");
            fs::write(&target, encode(&cam(10), &[video(0, true, b"x")])).unwrap();
            let link = dir.0.join(clip_name(&cam(10), 36_000, 36_010));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            link
        };
        // A lookalike with the very name of the clip about to be added.
        let collider = lookalike(&dir, &cam(11), 36_000, 36_010, &vec![4u8; 5_000]);
        // `borrowed` has our magic but its camera hash is not the one in its name.
        fs::rename(&borrowed, dir.0.join(clip_name(&cam(7), 36_000, 36_010))).unwrap();

        let cache = Cache::open(&dir.0, total).unwrap();
        assert_eq!(cache.usage().0, total, "none of those count toward the cap");
        // Making room evicts clips 1 and 2 in turn and never goes near the others.
        assert_eq!(put(&cache, &cam(3), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(put(&cache, &cam(4), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(held(&cache), [3], "1 and 2 were evicted");
        assert!(stranger.is_file() && no_magic.is_file() && borrowed.is_file());
        // Adding a clip whose final name a stranger holds is refused, and the stranger keeps
        // its bytes.
        let before = cache.usage().0;
        assert_eq!(put(&cache, &cam(11), 36_000, 36_010, 100), Outcome::Refused);
        assert_eq!(fs::read(&collider).unwrap(), vec![4u8; 5_000]);
        assert_eq!(cache.usage().0, before);
        assert!(
            dir.names().iter().all(|n| !n.ends_with(PART_EXT)),
            "no part left"
        );
        assert_eq!(fs::read(&no_magic).unwrap(), vec![2u8; 5_000]);
        assert!(folder.join("inner.txt").is_file() && nested.is_file());
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // And the cache refuses to delete them even when asked to by name.
        for f in [&no_magic, &borrowed, &folder] {
            let name = f.file_name().unwrap().to_str().unwrap();
            assert_eq!(
                remove_own(&dir.0, name).unwrap(),
                Removed::NotOurs,
                "{name}"
            );
        }
        assert!(no_magic.is_file() && borrowed.is_file() && folder.is_dir());
    }

    #[test]
    fn leftovers_of_the_cache_are_removed_at_open() {
        let dir = Scratch::new("leftover");
        let k = hd(CAM);
        // An unfinished clip of ours, and a finished one of another version of the format.
        let part = dir
            .0
            .join(format!("{}-hd-1-0{PART_EXT}", camera_hash(&k.camera)));
        fs::write(&part, encode(&k, &[video(0, true, b"x")])).unwrap();
        age(&part);
        // What a crash right after creating a part leaves: nothing, or a piece of the header.
        let empty = dir
            .0
            .join(format!("{}-hd-2-0{PART_EXT}", camera_hash(&k.camera)));
        fs::write(&empty, b"").unwrap();
        let cut = dir
            .0
            .join(format!("{}-hd-3-0{PART_EXT}", camera_hash(&k.camera)));
        fs::write(&cut, &MAGIC[..5]).unwrap();
        age(&empty);
        age(&cut);
        // One another running nvrlink is still writing is not ours to remove yet.
        let live = dir
            .0
            .join(format!("{}-hd-4-0{PART_EXT}", camera_hash(&k.camera)));
        fs::write(&live, encode(&k, &[video(0, true, b"x")])).unwrap();
        let mut other = encode(&k, &[]);
        other[8..10].copy_from_slice(&9u16.to_le_bytes());
        let old = lookalike(&dir, &k, 36_000, 36_010, &other);
        // A part-shaped file that is not ours stays.
        let alien = dir.0.join(format!("{}-sd-1-0{PART_EXT}", camera_hash("z")));
        fs::write(&alien, b"mine").unwrap();
        age(&alien);
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        assert!(!part.exists() && !old.exists() && !empty.exists() && !cut.exists());
        assert!(live.is_file(), "recent: a live writer's");
        assert!(alien.is_file());
        assert!(!cache.contains(&k, 36_000, 36_010));
        assert_eq!(cache.usage().0, 0);
    }

    #[test]
    fn clips_and_their_order_survive_a_restart() {
        let (dir, cache) = full_of_two("restart");
        let total = cache.usage().0;
        // Clip 1 was read after clip 2: say so in the files' times, not by sleeping.
        let file = |n: u32| dir.0.join(clip_name(&cam(n), 36_000, 36_010));
        let at = |s| UNIX_EPOCH + std::time::Duration::from_secs(s);
        touch(&file(2), at(2_000_000)).unwrap();
        touch(&file(1), at(3_000_000)).unwrap();
        drop(cache);
        // An unfinished clip was left behind when the app closed.
        let part = dir
            .0
            .join(format!("{}-hd-1-0{PART_EXT}", camera_hash(&cam(1).camera)));
        fs::write(&part, encode(&cam(1), &[video(0, true, b"x")])).unwrap();
        age(&part);

        let cache = Cache::open(&dir.0, total).unwrap();
        assert!(!part.exists(), "removed, and never found");
        assert_eq!(held(&cache), [1, 2], "finished clips are found");
        assert_eq!(cache.usage().0, total, "and their sizes count");
        assert_eq!(put(&cache, &cam(3), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(held(&cache), [1, 3], "the one used first goes first");
        // Restarting again keeps what is left.
        drop(cache);
        let cache = Cache::open(&dir.0, total).unwrap();
        assert_eq!(held(&cache), [1, 3]);
    }

    #[test]
    fn no_cache_where_the_saved_clips_are() {
        let dir = Scratch::new("saved");
        let saved = dir.0.join("Movies/nvrlink");
        fs::create_dir_all(&saved).unwrap();
        fs::write(saved.join("clip.mp4"), b"mine").unwrap();
        let before = || {
            let mut v: Vec<_> = walk(&saved);
            v.sort();
            v
        };
        let was = before();
        // Inside the saved clips, the same folder, and the saved clips inside the cache.
        for cache_dir in [saved.join("event-clips"), saved.clone(), dir.0.clone()] {
            assert!(open_apart_from(Some(cache_dir.clone()), &saved, 1_000).is_none());
            assert_eq!(before(), was, "nothing written or deleted in {cache_dir:?}");
        }
        assert!(!saved.join("event-clips").exists());
        assert!(open_apart_from(None, &saved, 1_000).is_none(), "no folder");
        // A folder clear of it works.
        let own = dir.0.join("Caches/nvrlink/event-clips");
        let cache = open_apart_from(Some(own.clone()), &saved, 1_000).expect("clear of it");
        put(&cache, &cam(1), 36_000, 36_010, 10);
        assert!(own.is_dir());
        assert_eq!(before(), was);
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                out.extend(walk(&p));
            }
            out.push(p);
        }
        out
    }

    #[test]
    fn a_link_at_the_next_part_name_is_not_followed() {
        let dir = Scratch::new("partlink");
        let outside = Scratch::new("partlink-outside");
        let target = outside.0.join("precious.dat");
        fs::write(&target, b"precious").unwrap();
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        let name = format!(
            "{}-hd-{}-0{PART_EXT}",
            camera_hash(&hd(CAM).camera),
            std::process::id()
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dir.0.join(&name)).unwrap();
        #[cfg(not(unix))]
        fs::write(dir.0.join(&name), b"squatter").unwrap();
        let mut w = cache.writer(hd(CAM)).expect("takes another name");
        w.video(Codec::H264, true, 36_000_000, b"x").unwrap();
        w.finish().unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"precious");
        assert!(cache.contains(&hd(CAM), 36_000, 36_000));
    }

    #[test]
    fn clips_deleted_behind_the_caches_back_do_not_hold_it_full() {
        let (dir, cache) = full_of_two("gone");
        for n in [1, 2] {
            fs::remove_file(dir.0.join(clip_name(&cam(n), 36_000, 36_010))).unwrap();
        }
        assert_eq!(put(&cache, &cam(3), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(held(&cache), [2, 3], "only as many were dropped as needed");
        // The second one is gone too: dropped when the room is needed again.
        assert_eq!(put(&cache, &cam(1), 36_000, 36_010, 100), Outcome::Kept);
        assert_eq!(
            cache.usage().0,
            fs::metadata(dir.0.join(clip_name(&cam(3), 36_000, 36_010)))
                .unwrap()
                .len()
                * 2
        );
    }

    #[test]
    fn a_clip_whose_file_vanished_is_forgotten_but_not_while_read() {
        let (dir, cache) = full_of_two("vanished");
        let file = |n: u32| dir.0.join(clip_name(&cam(n), 36_000, 36_010));
        let reading = cache.open_clip(&cam(1), 36_000, 36_010).unwrap();
        fs::remove_file(file(1)).unwrap();
        fs::remove_file(file(2)).unwrap();
        // Clip 1 is in use by `reading`: a second open fails but must not drop it.
        assert!(cache.open_clip(&cam(1), 36_000, 36_010).is_none());
        assert!(cache.contains(&cam(1), 36_000, 36_010));
        drop(reading);
        // Clip 2 is gone and nobody holds it: forgotten.
        assert!(cache.open_clip(&cam(2), 36_000, 36_010).is_none());
        assert!(!cache.contains(&cam(2), 36_000, 36_010));
        // The counts stay sound: dropping a pin never goes below zero.
        assert!(cache.open_clip(&cam(1), 36_000, 36_010).is_none());
        assert!(!cache.contains(&cam(1), 36_000, 36_010));
    }

    #[test]
    fn a_damaged_clip_is_forgotten_and_removed_when_it_is_ours() {
        let (dir, cache) = full_of_two("damaged");
        let file = |n: u32| dir.0.join(clip_name(&cam(n), 36_000, 36_010));
        // Another version of the format: still recognisably ours.
        let mut bytes = fs::read(file(1)).unwrap();
        bytes[8..10].copy_from_slice(&9u16.to_le_bytes());
        fs::write(file(1), bytes).unwrap();
        assert!(cache.open_clip(&cam(1), 36_000, 36_010).is_none());
        assert!(!cache.contains(&cam(1), 36_000, 36_010));
        assert!(!file(1).exists());
        // With the magic gone it is no longer provably ours: forgotten, but left alone.
        fs::write(file(2), vec![0u8; 400]).unwrap();
        assert!(cache.open_clip(&cam(2), 36_000, 36_010).is_none());
        assert!(!cache.contains(&cam(2), 36_000, 36_010));
        assert!(file(2).exists());
        assert_eq!(cache.usage().0, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_not_mistaken_for_a_stranger() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cache) = full_of_two("unreadable");
        let file = |n: u32| dir.0.join(clip_name(&cam(n), 36_000, 36_010));
        for n in [1, 2] {
            fs::set_permissions(file(n), fs::Permissions::from_mode(0o000)).unwrap();
        }
        if File::open(file(1)).is_ok() {
            return; // running as root: permissions do not apply
        }
        assert!(classify(&dir.0, &file(1).file_name().unwrap().to_string_lossy()).is_err());
        let total = cache.usage().0;
        // Neither can be deleted for the room, so the new clip is refused and they stay booked.
        assert_eq!(put(&cache, &cam(3), 36_000, 36_010, 100), Outcome::Refused);
        assert_eq!(held(&cache), [1, 2]);
        assert_eq!(cache.usage().0, total);
        for n in [1, 2] {
            fs::set_permissions(file(n), fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[test]
    fn a_part_too_fresh_at_open_is_removed_later_once_it_is_stale() {
        let dir = Scratch::new("sweep");
        let k = hd(CAM);
        let part = dir
            .0
            .join(format!("{}-hd-1-0{PART_EXT}", camera_hash(&k.camera)));
        fs::write(&part, encode(&k, &[video(0, true, b"x")])).unwrap();
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        assert!(part.exists(), "fresh at open: possibly another process's");
        // Not looked at again within the minute, even when stale.
        age(&part);
        put(&cache, &cam(1), 36_000, 36_010, 10);
        assert!(part.exists());
        // A minute on: still fresh is kept, stale goes.
        cache.lock().swept = None;
        touch(&part, SystemTime::now()).unwrap();
        put(&cache, &cam(2), 36_000, 36_010, 10);
        assert!(part.exists());
        age(&part);
        cache.lock().swept = None;
        put(&cache, &cam(3), 36_000, 36_010, 10);
        assert!(!part.exists());
    }

    #[test]
    fn a_modified_time_in_the_future_is_stale() {
        assert!(is_stale(SystemTime::now() + Duration::from_secs(3_600)));
        assert!(!is_stale(SystemTime::now()));
    }

    #[test]
    fn a_name_that_runs_backwards_is_not_ours() {
        let h = camera_hash("c");
        assert!(parse_name(&format!("{h}-hd-10-20{CLIP_EXT}")).is_some());
        assert!(parse_name(&format!("{h}-hd-20-10{CLIP_EXT}")).is_none());
        assert!(parse_name(&format!("{h}-hd-10-99999999999999999999{CLIP_EXT}")).is_none());
    }

    #[test]
    fn sound_with_a_negative_time_fails_the_clip() {
        let dir = Scratch::new("negaudio");
        let cache = Cache::open(&dir.0, 10_000).unwrap();
        let mut w = cache.writer(hd(CAM)).unwrap();
        assert!(w.audio(AudioCodec::Aac, -1, b"a").is_err());
        assert!(dir.names().is_empty());
    }

    #[test]
    fn dot_dot_after_a_link_is_resolved_through_the_link() {
        let dir = Scratch::new("resolve");
        let real = dir.0.join("real/deep");
        fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, dir.0.join("link")).unwrap();
            // link/.. is real/, not the scratch folder.
            let got = resolve(&dir.0.join("link/../new"));
            assert_eq!(got, resolve(&dir.0.join("real")).join("new"));
        }
        assert!(!apart(&dir.0.join("real/deep/.."), &dir.0.join("real")));
    }

    #[test]
    fn the_cache_never_overlaps_the_saved_clips() {
        let p = Path::new;
        assert!(!apart(p("/m/nvrlink"), p("/m/nvrlink")), "the same folder");
        assert!(
            !apart(p("/m/nvrlink/cache"), p("/m/nvrlink")),
            "cache inside saved"
        );
        assert!(!apart(p("/m"), p("/m/nvrlink")), "saved inside cache");
        assert!(
            !apart(p("/m/nvrlink/"), p("/m/nvrlink/../nvrlink")),
            "same, spelled differently"
        );
        assert!(
            apart(p("/c/nvrlink/event-clips"), p("/m/nvrlink")),
            "siblings"
        );
        // A name that merely starts with the other's name is not inside it.
        assert!(apart(p("/m/nvrlink-cache"), p("/m/nvrlink")));
    }

    #[test]
    fn no_folder_without_a_usable_base() {
        for os in [Os::Mac, Os::Windows, Os::Other] {
            assert!(cache_dir_from(os, |_| None).is_none());
            assert!(cache_dir_from(os, |_| Some(PathBuf::from("rel"))).is_none());
        }
    }
}
