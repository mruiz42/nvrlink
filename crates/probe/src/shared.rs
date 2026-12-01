//! `nvrlink-probe shared`: can one connection carry several cameras at once?
//!
//! Signs in once, then on that single connection:
//! 1. live: starts `--stream` on every channel in `--channels` at the same time and counts
//!    what arrives from each for `--seconds`;
//! 2. playback: plays today's latest recording of the first two channels at the same time,
//!    for 10 s.
//!
//! Recorders accept only a few connections in total; if this works, nvrlink can use one.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bc::bc::xml::XmlTime;
use bc::bc_protocol::StreamData;
use bc::bcmedia::model::BcMedia;

use crate::{Args, connect};

/// Preview handle for (stream base, channel); `None`: the library's default.
type HandleFor = fn(u32, u8) -> Option<u32>;

#[derive(Default)]
struct Count {
    video: u64,
    keys: u64,
    audio: u64,
    bytes: u64,
    first: Option<Duration>,
    /// Unix time of the first key frame (playback: where it really started).
    first_key_time: Option<u32>,
    error: Option<String>,
}

/// Channels from `--channels`: "0-6", "0,2,5" or a mix.
pub(crate) fn channels(spec: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if let Some((a, b)) = part.split_once('-') {
            let (a, b): (u8, u8) = (a.trim().parse()?, b.trim().parse()?);
            out.extend(a..=b);
        } else {
            out.push(part.parse()?);
        }
    }
    Ok(out)
}

async fn count(mut s: StreamData, secs: u64) -> Count {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(secs);
    let mut c = Count::default();
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, s.get_data()).await {
            Err(_) => break,
            Ok(Err(e)) => {
                c.error = Some(format!("stream ended: {e}"));
                break;
            }
            Ok(Ok(Err(e))) => c.error = Some(format!("bad packet: {e}")),
            Ok(Ok(Ok(m))) => {
                match m {
                    BcMedia::Iframe(f) => {
                        if c.keys == 0 {
                            c.first_key_time = f.time;
                        }
                        c.video += 1;
                        c.keys += 1;
                        c.bytes += f.data.len() as u64;
                    }
                    BcMedia::Pframe(f) => {
                        c.video += 1;
                        c.bytes += f.data.len() as u64;
                    }
                    BcMedia::Aac(_) | BcMedia::Adpcm(_) => c.audio += 1,
                    _ => continue,
                }
                c.first.get_or_insert(start.elapsed());
            }
        }
    }
    let _ = s.shutdown().await;
    c
}

fn report(label: &str, c: &Count, secs: u64) {
    if c.video == 0 {
        println!(
            "  ✘ {label}: no video{}",
            c.error
                .as_deref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default()
        );
        return;
    }
    println!(
        "  ✔ {label}: {} frames ({} key)  {:.1} fps  {} kbps  audio {}  first after {} ms{}",
        c.video,
        c.keys,
        c.video as f64 / secs as f64,
        c.bytes * 8 / 1000 / secs.max(1),
        c.audio,
        c.first.map_or(0, |d| d.as_millis()),
        c.error
            .as_deref()
            .map(|e| format!("  ({e})"))
            .unwrap_or_default()
    );
}

pub async fn run(a: &Args, password: &str) -> Result<()> {
    let chans = if a.channels == "0" {
        (0..=6).collect()
    } else {
        channels(&a.channels).context("bad --channels")?
    };
    println!(
        "One connection to {}:{}, channels {chans:?}",
        a.host, a.port
    );
    let cam = connect(a, password, chans[0]).await?;
    println!("✔ signed in once");

    let mut views = Vec::new();
    for &ch in &chans {
        views.push((ch, std::sync::Arc::new(cam.for_channel(ch).await)));
    }

    // Each preview request carries a handle; the library's default is the same for every
    // channel (0 main / 256 sub), which may make a second preview replace the first.
    let base: u32 = if a.stream == bc::bc_protocol::StreamKind::Main {
        0
    } else {
        256
    };
    let schemes: [(&str, HandleFor); 4] = [
        ("default handle (same for all)", |_, _| None),
        ("A: handle = base + channel", |b, ch| {
            Some(b + u32::from(ch))
        }),
        ("B: handle = channel", |_, ch| Some(u32::from(ch))),
        ("C: handle = 2000 + channel", |_, ch| {
            Some(2000 + u32::from(ch))
        }),
    ];
    for (name, handle) in schemes {
        println!("Live, all at once, {} s, {name}:", a.seconds);
        let mut tasks = Vec::new();
        for (ch, v) in &views {
            match v
                .start_video_with_handle(a.stream, handle(base, *ch), 0, false)
                .await
            {
                Ok(s) => tasks.push((*ch, tokio::spawn(count(s, a.seconds)))),
                Err(e) => println!("  ✘ channel {ch}: start failed: {e}"),
            }
        }
        let mut ok = 0;
        for (ch, t) in tasks {
            let c = t.await?;
            ok += usize::from(c.video > 0);
            report(&format!("channel {ch}"), &c, a.seconds);
        }
        println!("  → {ok} of {} channels sent video", views.len());
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // Playback of every channel at once, a minute into its latest recording, twice: with
    // the seek message naming channel 0 (the library's old behaviour) and naming the
    // channel. Each must start near the asked time, not just send frames.
    let Some(t) = cam.get_time().await.ok().flatten() else {
        println!("✘ could not read the recorder's clock");
        let _ = tokio::time::timeout(Duration::from_secs(2), cam.logout()).await;
        return Ok(());
    };
    let offset = i64::from(t.offset().whole_seconds());
    let day = |h, m, s| XmlTime {
        year: t.year(),
        month: u8::from(t.month()),
        day: t.day(),
        hour: h,
        minute: m,
        second: s,
    };
    let mut plan = Vec::new();
    for (ch, v) in &views {
        match v
            .search_recordings(a.stream, day(0, 0, 0), day(23, 59, 59))
            .await
        {
            Ok(recs) => match recs.last() {
                Some(rec) => plan.push((*ch, v.clone(), rec.clone())),
                None => println!("  ✘ channel {ch}: no recordings today"),
            },
            Err(e) => println!("  ✘ channel {ch}: search failed: {e}"),
        }
    }
    for (name, zero) in [
        ("seek names channel 0 (old)", true),
        ("seek names the channel (new)", false),
    ] {
        println!("Playback of {} channels at once, 10 s, {name}:", plan.len());
        let mut tasks = Vec::new();
        for (ch, v, rec) in &plan {
            let from = plus(rec.start, 60).min(rec.end);
            let seek_channel = if zero { 0 } else { *ch };
            match v.start_replay_seeking(rec, from, 1, 0, seek_channel).await {
                Ok(s) => tasks.push((*ch, from, tokio::spawn(count(s, 10)))),
                Err(e) => println!("  ✘ channel {ch}: playback failed: {e}"),
            }
        }
        let mut good = 0;
        for (ch, from, task) in tasks {
            let c = task.await?;
            report(&format!("channel {ch}"), &c, 10);
            let asked = secs_of_day(&from);
            if let Some(k) = c.first_key_time {
                let got = (i64::from(k) + offset).rem_euclid(86_400);
                let ok = (got - asked).abs() <= 15;
                good += usize::from(ok && c.video > 0);
                println!(
                    "      asked {} → started {} {}",
                    hms(asked),
                    hms(got),
                    if ok { "✔" } else { "✘ wrong place" }
                );
            }
        }
        println!("  → {good} of {} started at the asked time", plan.len());
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    // As the app did: every playback set up at the same moment. If only some start, the
    // recorder keeps set-up state per connection and set-ups must take turns.
    println!(
        "Playback of {} channels, all set up at the same moment, 10 s:",
        plan.len()
    );
    let mut tasks = Vec::new();
    for (ch, v, rec) in &plan {
        let (ch, v, rec) = (*ch, v.clone(), rec.clone());
        tasks.push((
            ch,
            tokio::spawn(async move {
                let from = plus(rec.start, 60).min(rec.end);
                match v.start_replay(&rec, from, 1, 0).await {
                    Ok(s) => Ok(count(s, 10).await),
                    Err(e) => Err(e.to_string()),
                }
            }),
        ));
    }
    let mut good = 0;
    for (ch, task) in tasks {
        match task.await? {
            Ok(c) => {
                good += usize::from(c.video > 0);
                report(&format!("channel {ch}"), &c, 10);
            }
            Err(e) => println!("  ✘ channel {ch}: playback failed: {e}"),
        }
    }
    println!("  → {good} of {} sent video", plan.len());

    let _ = tokio::time::timeout(Duration::from_secs(2), cam.logout()).await;
    Ok(())
}

/// `t` plus `secs`, within the same day.
fn plus(t: XmlTime, secs: u32) -> XmlTime {
    let total = (secs_of_day(&t) as u32 + secs).min(86_399);
    XmlTime {
        hour: (total / 3600) as u8,
        minute: (total / 60 % 60) as u8,
        second: (total % 60) as u8,
        ..t
    }
}

fn secs_of_day(t: &XmlTime) -> i64 {
    i64::from(t.hour) * 3600 + i64::from(t.minute) * 60 + i64::from(t.second)
}

fn hms(s: i64) -> String {
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::channels;

    #[test]
    fn channel_lists() {
        assert_eq!(channels("0-3").unwrap(), [0, 1, 2, 3]);
        assert_eq!(channels("1, 4,6-7").unwrap(), [1, 4, 6, 7]);
        assert!(channels("x").is_err());
    }
}
