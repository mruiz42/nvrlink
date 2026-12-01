//! `nvrlink-probe clips`: what saving clips can rely on (0.5.0 investigation).
//!
//! Signs in once, then on that single connection:
//! 1. downloads (msg 143) `--seconds` of the first channel's latest recording, HD and SD,
//!    and reports how fast it arrives compared with real time and whether it ends by
//!    itself;
//! 2. downloads the same HD range while live SD streams run on every channel in
//!    `--channels`, and reports the longest pause in each live stream;
//! 3. starts two live previews of the same channel and stream with different handles (can
//!    a recorder and a tile each have their own, or must they share one?).
//!
//! Writes the downloaded video to `--out` (`chN_clip_main.h264` / `_sub.h264`) to check
//! it plays.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bc::bc::xml::XmlTime;
use bc::bc_protocol::{StreamData, StreamKind};
use bc::bcmedia::model::BcMedia;

use crate::{Args, connect};

/// (year, month, day).
type Date = (i32, u8, u8);

/// A download is over when nothing has come for this long.
const SILENCE: Duration = Duration::from_secs(10);
/// Give up on a download after this long whatever happens.
const LONGEST: Duration = Duration::from_secs(300);

#[derive(Default)]
struct Got {
    video: u64,
    keys: u64,
    audio: u64,
    bytes: u64,
    first: Option<Duration>,
    took: Duration,
    /// Camera microsecond stamps of the first and last video frame.
    us: Option<(u32, u32)>,
    first_key_time: Option<u32>,
    last_key_time: Option<u32>,
    /// How it ended.
    end: String,
}

impl Got {
    fn media_secs(&self) -> f64 {
        self.us
            .map_or(0.0, |(a, b)| f64::from(b.wrapping_sub(a)) / 1e6)
    }
}

async fn take_download(mut s: StreamData, save: Option<&Path>) -> Got {
    let mut file = save.and_then(|p| std::fs::File::create(p).ok());
    let start = Instant::now();
    let mut g = Got::default();
    loop {
        if start.elapsed() > LONGEST {
            g.end = format!("still going after {} s (stopped)", LONGEST.as_secs());
            break;
        }
        match tokio::time::timeout(SILENCE, s.get_data()).await {
            Err(_) => {
                g.end = format!("went quiet ({} s)", SILENCE.as_secs());
                break;
            }
            Ok(Err(e)) => {
                g.end = format!("stream ended: {e}");
                break;
            }
            Ok(Ok(Err(e))) => {
                g.end = format!("bad packet: {e}");
                break;
            }
            Ok(Ok(Ok(m))) => {
                let (data, us) = match m {
                    BcMedia::Iframe(f) => {
                        if g.keys == 0 {
                            g.first_key_time = f.time;
                        }
                        g.last_key_time = f.time.or(g.last_key_time);
                        g.keys += 1;
                        (f.data, f.microseconds)
                    }
                    BcMedia::Pframe(f) => (f.data, f.microseconds),
                    BcMedia::Aac(_) | BcMedia::Adpcm(_) => {
                        g.audio += 1;
                        continue;
                    }
                    _ => continue,
                };
                g.first.get_or_insert(start.elapsed());
                g.video += 1;
                g.bytes += data.len() as u64;
                g.us = Some(g.us.map_or((us, us), |(a, _)| (a, us)));
                if let Some(f) = file.as_mut() {
                    let _ = f.write_all(&data);
                }
                g.took = start.elapsed();
            }
        }
    }
    let _ = s.shutdown().await;
    g
}

fn report(label: &str, size: u64, g: &Got, offset: i64) {
    let media = g.media_secs();
    let wall = g.took.as_secs_f64().max(0.001);
    println!(
        "  {} {label}: announced {} KB, got {} KB, {} frames ({} key), audio {}",
        if g.video > 0 { "✔" } else { "✘" },
        size / 1024,
        g.bytes / 1024,
        g.video,
        g.keys,
        g.audio
    );
    println!(
        "      {media:.1} s of video in {wall:.1} s → {:.1}x real time; first frame after {} ms; {}",
        media / wall,
        g.first.map_or(0, |d| d.as_millis()),
        g.end
    );
    if let Some(t) = g.first_key_time {
        println!(
            "      starts at {}",
            hms((i64::from(t) + offset).rem_euclid(86_400))
        );
    }
}

/// Live frames and the longest pause between them.
#[derive(Default)]
struct Live {
    frames: u64,
    longest_gap: Duration,
}

async fn watch_live(mut s: StreamData, until: tokio::sync::watch::Receiver<bool>) -> Live {
    let mut l = Live::default();
    let mut last = Instant::now();
    while !*until.borrow() {
        match tokio::time::timeout(Duration::from_millis(500), s.get_data()).await {
            Err(_) => {}
            Ok(Err(_)) | Ok(Ok(Err(_))) => break,
            Ok(Ok(Ok(BcMedia::Iframe(_) | BcMedia::Pframe(_)))) => {
                l.frames += 1;
                l.longest_gap = l.longest_gap.max(last.elapsed());
                last = Instant::now();
            }
            Ok(Ok(Ok(_))) => {}
        }
    }
    l.longest_gap = l.longest_gap.max(last.elapsed());
    let _ = s.shutdown().await;
    l
}

pub async fn run(a: &Args, password: &str) -> Result<()> {
    let chans = crate::shared::channels(&a.channels).context("bad --channels")?;
    let first = chans[0];
    println!(
        "One connection to {}:{}, channels {chans:?}",
        a.host, a.port
    );
    let cam = connect(a, password, first).await?;
    println!("✔ signed in once");
    let t = cam
        .get_time()
        .await
        .ok()
        .flatten()
        .context("could not read the recorder's clock")?;
    let offset = i64::from(t.offset().whole_seconds());
    // Today and yesterday (just after midnight today has nothing yet).
    let days = [(t, "today"), (t - Duration::from_secs(86_400), "yesterday")];
    let at = |d: Date, s: i64| XmlTime {
        year: d.0,
        month: d.1,
        day: d.2,
        hour: (s / 3600) as u8,
        minute: (s / 60 % 60) as u8,
        second: (s % 60) as u8,
    };
    // The longest recording on any of the channels (motion-only cameras record short
    // clips). A channel's latest recording today may still be being written, so its last
    // 30 s are left alone.
    let mut best: Option<(u8, Date, i64, i64)> = None;
    for &c in &chans {
        let v = cam.for_channel(c).await;
        for (i, (when, label)) in days.iter().enumerate() {
            let d = (when.year(), u8::from(when.month()), when.day());
            match v
                .search_recordings(StreamKind::Main, at(d, 0), at(d, 86_399))
                .await
            {
                Ok(recs) => {
                    let n = recs.len();
                    let longest = recs
                        .iter()
                        .enumerate()
                        .map(|(j, r)| {
                            let still = i == 0 && j + 1 == n;
                            (secs(&r.start), secs(&r.end) - if still { 30 } else { 0 })
                        })
                        .max_by_key(|(s, e)| e - s);
                    println!(
                        "  channel {c}: {n} recordings {label}, longest {} s",
                        longest.map_or(0, |(s, e)| (e - s).max(0))
                    );
                    if let Some((s, e)) = longest
                        && best.is_none_or(|(_, _, bs, be)| e - s > be - bs)
                    {
                        best = Some((c, d, s, e));
                    }
                }
                Err(e) => println!("  channel {c}: {label}: search failed: {e}"),
            }
        }
    }
    let Some((ch, d, start, end)) = best.filter(|(_, _, s, e)| e - s >= 10) else {
        println!("✘ no recording of at least 10 s today or yesterday on {chans:?}");
        return Ok(());
    };
    let len = (end - start).min(a.seconds as i64);
    let (from, to) = (at(d, end - len), at(d, end));
    println!(
        "Channel {ch}: {len} s from {}-{:02}-{:02} {} to {}",
        d.0,
        d.1,
        d.2,
        hms(secs(&from)),
        hms(secs(&to))
    );
    let view = cam.for_channel(ch).await;

    // 1. Downloads alone.
    println!("Download alone:");
    for (kind, name) in [(StreamKind::Main, "main"), (StreamKind::Sub, "sub")] {
        let path = a.out.join(format!("ch{ch}_clip_{name}.h264"));
        let asked = Instant::now();
        match view.download_range(kind, from, to, 0).await {
            Ok((size, s)) => {
                let set_up = asked.elapsed();
                let g = take_download(s, Some(&path)).await;
                report(
                    &format!("{name} (set-up {} ms)", set_up.as_millis()),
                    size,
                    &g,
                    offset,
                );
            }
            Err(e) => println!("  ✘ {name}: download (msg 143) failed: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // 2. Download while live SD runs on every channel.
    println!("Download (main) while live sub streams on {chans:?}:");
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut lives = Vec::new();
    for &c in &chans {
        let v = cam.for_channel(c).await;
        match v.start_video(StreamKind::Sub, 0, false).await {
            Ok(s) => lives.push((c, tokio::spawn(watch_live(s, stop_rx.clone())))),
            Err(e) => println!("  ✘ live channel {c}: {e}"),
        }
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    match view.download_range(StreamKind::Main, from, to, 0).await {
        Ok((size, s)) => {
            let g = take_download(s, None).await;
            report("main, with live running", size, &g, offset);
        }
        Err(e) => println!("  ✘ download failed with live running: {e}"),
    }
    let _ = stop_tx.send(true);
    for (c, task) in lives {
        let l = task.await?;
        println!(
            "  {} live channel {c}: {} frames, longest pause {} ms",
            if l.longest_gap < Duration::from_secs(2) {
                "✔"
            } else {
                "✘"
            },
            l.frames,
            l.longest_gap.as_millis()
        );
    }

    // 3. Two previews of the same channel and stream.
    println!("Two live sub previews of channel {ch} at once (different handles), 10 s:");
    let base = 256 + u32::from(ch);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut pair = Vec::new();
    for handle in [base, base + 32] {
        match view
            .start_video_with_handle(StreamKind::Sub, Some(handle), 0, false)
            .await
        {
            Ok(s) => pair.push((handle, tokio::spawn(watch_live(s, stop_rx.clone())))),
            Err(e) => println!("  ✘ handle {handle}: {e}"),
        }
    }
    tokio::time::sleep(Duration::from_secs(10)).await;
    let _ = stop_tx.send(true);
    let mut ok = 0;
    for (h, task) in pair {
        let l = task.await?;
        ok += usize::from(l.frames > 50);
        println!("  handle {h}: {} frames", l.frames);
    }
    println!(
        "  → {}",
        if ok == 2 {
            "both ran: the recorder sends the same stream twice"
        } else {
            "only one ran: a tile and the buffer must share one stream"
        }
    );

    // 4. How fresh is the newest footage a download can get (the recording still being
    // written)? "Save the last 2 minutes" depends on it.
    println!("Download of the last 60 s up to now (channel {first}, main):");
    match cam.get_time().await.ok().flatten() {
        Some(now) => {
            let now_s = i64::from(now.hour()) * 3600
                + i64::from(now.minute()) * 60
                + i64::from(now.second());
            let d = (now.year(), u8::from(now.month()), now.day());
            if now_s < 120 {
                println!("  (skipped: too close to midnight, try again in a few minutes)");
            } else {
                let v = cam.for_channel(first).await;
                match v
                    .download_range(StreamKind::Main, at(d, now_s - 60), at(d, now_s), 0)
                    .await
                {
                    Ok((size, s)) => {
                        let g = take_download(s, None).await;
                        report("last 60 s", size, &g, offset);
                        match g.last_key_time {
                            Some(k) => println!(
                                "      newest key frame {} → {} s behind now ({})",
                                hms((i64::from(k) + offset).rem_euclid(86_400)),
                                now_s - (i64::from(k) + offset).rem_euclid(86_400),
                                hms(now_s)
                            ),
                            None => println!("      no key frame came back"),
                        }
                    }
                    Err(e) => println!("  ✘ download of the last 60 s failed: {e}"),
                }
            }
        }
        None => println!("  ✘ could not read the recorder's clock"),
    }

    let _ = tokio::time::timeout(Duration::from_secs(2), cam.logout()).await;
    println!("Video files are in {}", a.out.display());
    Ok(())
}

fn secs(t: &XmlTime) -> i64 {
    i64::from(t.hour) * 3600 + i64::from(t.minute) * 60 + i64::from(t.second)
}

fn hms(s: i64) -> String {
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}
