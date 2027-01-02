//! Playing the clip of an event from this computer's disk, until it ends and the recorder
//! takes over (see `run_replay`).

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::{Au, Backlog, DecoderLink, ReplayOpts, Tile, lock, replay_audio};
use crate::cache::{ClipReader, Media, Record};

/// How far ahead of the picture the clip is read, in ms of real time. At its end this is how
/// long the recorder has to start sending what comes next.
const LEAD_MS: i64 = 6_000;
/// But no more than this is kept in memory. Less than the backlog holds: what the recorder
/// sends next has to fit in too.
const LEAD_BYTES: usize = 16 << 20;
/// What is read in one go.
const BATCH_BYTES: usize = 1 << 20;
const BATCH_FRAMES: usize = 50;
/// A key frame this much before the time asked for is decoded but not shown, with what
/// follows up to there (ms).
const LONG_BEFORE_MS: i64 = 5_000;

/// How playing from the disk ended.
pub(super) enum End {
    /// All of it is read, up to this time (display ms; `None`: nothing of it could be). The
    /// last of it may still be queued.
    Over(Option<i64>),
    Stopped,
    DecoderGone,
}

/// Read a part of the clip, off the async threads. `None` instead of the reader: that was all.
async fn read(mut clip: ClipReader) -> (Option<ClipReader>, Vec<Record>) {
    let task = tokio::task::spawn_blocking(move || {
        let (mut out, mut bytes) = (Vec::new(), 0);
        while bytes < BATCH_BYTES && out.len() < BATCH_FRAMES {
            match clip.next() {
                Ok(Some(r)) => {
                    bytes += r.data.len();
                    out.push(r);
                }
                Ok(None) => return (None, out),
                Err(e) => {
                    log::warn!("a clip on disk is damaged, going on from the recorder: {e}");
                    return (None, out);
                }
            }
        }
        (Some(clip), out)
    });
    task.await.unwrap_or_default()
}

/// Move the clip to the key frame before `unix_ms`.
async fn seek(mut clip: ClipReader, unix_ms: i64) -> Option<ClipReader> {
    let task = tokio::task::spawn_blocking(move || match clip.seek(unix_ms) {
        Ok(()) => Some(clip),
        Err(e) => {
            log::warn!("can't read a clip on disk, going on from the recorder: {e}");
            None
        }
    });
    task.await.ok().flatten()
}

/// Play `clip` from `from` (display seconds).
pub(super) async fn play(
    tile: &Tile,
    dec: &mut DecoderLink,
    o: &ReplayOpts,
    from: i64,
    clip: ClipReader,
    backlog: &mut Backlog,
) -> End {
    let began = Instant::now();
    let zone = crate::clock::display_offset() * 1000;
    let speed = i64::from(o.speed.max(1));
    let from_ms = from * 1000;
    let mut read_to = from_ms;
    let mut hide_before = from_ms - LONG_BEFORE_MS;
    let mut got_video = false;
    let mut hidden = false;
    {
        let mut s = lock(&tile.status);
        s.pos = Some(from);
        s.from_disk = true;
    }
    tile.set_state("loading…");
    let mut clip = seek(clip, from_ms - zone).await;
    while let Some(open) = clip.take() {
        if tile.stopped() {
            return End::Stopped;
        }
        if tile.behind.swap(false, Ordering::Relaxed)
            && let Some(now) = o.clock.position_ms(Instant::now())
        {
            // The decoder can't keep up: go on where the clock is.
            *backlog = Backlog::default();
            read_to = now;
            hide_before = now - LONG_BEFORE_MS;
            clip = seek(open, now - zone).await;
            continue;
        }
        if !backlog.feed(&dec.tx)
            || dec.exited.try_recv() == Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        {
            return End::DecoderGone;
        }
        let ahead = read_to - o.clock.reached_ms();
        if ahead > LEAD_MS * speed || backlog.bytes > LEAD_BYTES {
            clip = Some(open);
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        let (rest, records) = read(open).await;
        clip = rest;
        for r in records {
            let (codec, key) = match r.media {
                Media::Audio(_) if hidden => continue,
                Media::Audio(codec) => {
                    replay_audio(tile, backlog, o.speed, codec, r.data);
                    continue;
                }
                Media::Video { codec, key } => (codec, key),
            };
            let pos = r.unix_ms + zone;
            read_to = read_to.max(pos);
            hidden = pos < hide_before;
            if !got_video {
                got_video = true;
                log::debug!(
                    "playback {}: from disk, first frame after {} ms",
                    tile.name,
                    began.elapsed().as_millis()
                );
                tile.set_state("playing");
            }
            backlog.push(Au {
                data: r.data,
                key,
                codec: Some(codec),
                // Only to tell the frames apart; not the camera's own counter.
                pts_us: Some(r.unix_ms * 1000),
                pos: Some(pos),
                hidden,
                audio: None,
            });
        }
    }
    lock(&tile.status).from_disk = false;
    log::debug!(
        "playback {}: the clip on disk ends at {}",
        tile.name,
        crate::clock::hms(read_to.div_euclid(1000))
    );
    End::Over(got_video.then_some(read_to))
}
