//! `nvrlink-probe replay`: try the playback messages against a real device.
//!
//! For the first channel in `--channels`: list the days this month with recordings, search
//! today's recordings, play `--seconds` of the most recent one and download 5 s of it. The
//! media is written like a live recording (`<tag>.hevc|h264` + `_index.jsonl`), so
//! `nvrlink --file` can show it.

use anyhow::{Context, Result};
use bc::bc::xml::XmlTime;

use crate::{Args, connect, dump};

/// Today's date on this computer (the NVR uses local time too).
fn today() -> Result<(i32, u8, u8)> {
    days_ago(0)
}

/// The date `n` days ago on this computer.
fn days_ago(n: u32) -> Result<(i32, u8, u8)> {
    let out = std::process::Command::new("date")
        .arg("-d")
        .arg(format!("-{n} day"))
        .arg("+%Y %m %d")
        .output()
        .context("running `date`")?;
    let s = String::from_utf8(out.stdout)?;
    let mut it = s.split_whitespace().map(str::parse::<i32>);
    match (it.next(), it.next(), it.next()) {
        (Some(Ok(y)), Some(Ok(m)), Some(Ok(d))) => Ok((y, m as u8, d as u8)),
        _ => anyhow::bail!("could not read today's date"),
    }
}

fn at(y: i32, mo: u8, d: u8, h: u8, mi: u8, s: u8) -> XmlTime {
    XmlTime {
        year: y,
        month: mo,
        day: d,
        hour: h,
        minute: mi,
        second: s,
    }
}

/// `t` plus `secs` seconds, within the same day (clamped to 23:59:59).
fn plus(t: XmlTime, secs: u32) -> XmlTime {
    let total = (u32::from(t.hour) * 3600 + u32::from(t.minute) * 60 + u32::from(t.second) + secs)
        .min(86_399);
    XmlTime {
        hour: (total / 3600) as u8,
        minute: (total / 60 % 60) as u8,
        second: (total % 60) as u8,
        ..t
    }
}

fn fmt(t: &XmlTime) -> String {
    format!(
        "{}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    )
}

pub async fn run(a: &Args, password: &str) -> Result<()> {
    let ch: u8 = a
        .channels
        .split([',', '-'])
        .next()
        .unwrap_or("0")
        .trim()
        .parse()
        .context("bad --channels")?;
    println!(
        "Connecting to {}:{} as {} (channel {ch}) …",
        a.host, a.port, a.user
    );
    let cam = connect(a, password, ch).await?;
    println!("✔ login OK");

    let (y, m, d) = today()?;
    match cam
        .record_days(at(y, m, 1, 0, 0, 0), at(y, m, 31, 23, 59, 59))
        .await
    {
        Ok(days) => println!("✔ days with recordings this month: {days:?}"),
        Err(e) => println!("✘ calendar (msg 142) failed: {e}"),
    }

    let recs = cam
        .search_recordings(a.stream, at(y, m, d, 0, 0, 0), at(y, m, d, 23, 59, 59))
        .await
        .context("search (msgs 14/15/16) failed")?;
    println!(
        "✔ {} recordings today ({} stream)",
        recs.len(),
        match a.stream {
            bc::bc_protocol::StreamKind::Main => "main",
            _ => "sub",
        }
    );
    for r in recs.iter().take(3).chain(recs.iter().rev().take(1)) {
        println!(
            "    {} → {}  {:>6} MB  {:?}{}",
            fmt(&r.start),
            fmt(&r.end),
            r.size / 1_000_000,
            r.record_types,
            if r.has_audio { "  audio" } else { "" }
        );
    }
    // NVRLINK_EVENTS_DAYS=N: also search the N-1 days before today.
    let n_days: u32 = std::env::var("NVRLINK_EVENTS_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    for back in 0..n_days {
        let (y, m, d) = days_ago(back)?;
        match cam
            .search_alarms(at(y, m, d, 0, 0, 0), at(y, m, d, 23, 59, 59))
            .await
        {
            Ok(a) => {
                println!("✔ {y}-{m:02}-{d:02}: {} motion/AI events", a.len());
                for e in a.iter().take(5) {
                    println!(
                        "    {} → {}  {}",
                        e.start_time.as_ref().map(fmt).unwrap_or_default(),
                        e.end_time.as_ref().map(fmt).unwrap_or_default(),
                        e.alarm_type.as_deref().unwrap_or("?")
                    );
                }
            }
            Err(e) => println!("✘ {y}-{m:02}-{d:02}: event search (msgs 272/273/274) failed: {e}"),
        }
    }
    if std::env::var_os("NVRLINK_EVENTS_ONLY").is_some() {
        let _ = cam.logout().await;
        return Ok(());
    }
    let Some(rec) = recs.last() else {
        println!("nothing to play");
        return Ok(());
    };

    // Start 30 s into the recording (or at its start if it is short), like a seek.
    let from = if rec.end > plus(rec.start, 60) {
        plus(rec.start, 30)
    } else {
        rec.start
    };
    println!(
        "… playing {} from {} for {} s",
        rec.name,
        fmt(&from),
        a.seconds
    );
    let stream = cam
        .start_replay(rec, from, 1, 0)
        .await
        .context("start playback (msgs 123/13/5) failed")?;
    let play = dump(a, stream, ch, &format!("ch{ch}_replay"), a.seconds).await?;
    println!("✔ playback: {play}");

    let to = plus(rec.start, 5);
    println!("… downloading {} → {}", fmt(&rec.start), fmt(&to));
    match cam.download_range(rec.stream, rec.start, to, 0).await {
        Ok((size, stream)) => {
            println!("  announced size: {size} bytes");
            let dl = dump(a, stream, ch, &format!("ch{ch}_download"), 20).await?;
            println!("✔ download: {dl}");
        }
        Err(e) => println!("✘ download (msg 143) failed: {e}"),
    }
    let _ = cam.logout().await;
    println!("files are in {}", a.out.display());
    Ok(())
}
