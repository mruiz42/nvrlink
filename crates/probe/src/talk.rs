//! `nvrlink-probe talk`: can nvrlink speak through a camera's speaker?
//!
//! Signs in, lists which channels report two-way audio (ability info) and reads the
//! channel's talk ability (msg 10). Then it plays a tone through the speaker: `--seconds`
//! (default 3, at most 10) of a 440 Hz sine, encoded here as DVI-4 / IMA ADPCM in the
//! format the device asked for, and sent with talk config (msg 201), audio (msg 202) and
//! talk reset (msg 11).
//!
//! The ADPCM nibble order is not settled. RFC 3551 DVI4 puts the first sample in the high
//! nibble; IMA/WAV and GStreamer's encoder (which neolink uses) put it in the low one. By
//! default the tone is sent twice, low nibble first and then high nibble first. The right
//! order sounds like a clean tone; the wrong one sounds rough or crackly.
//!
//! `--via stream` (the default) sends one block per message and waits for the device's
//! reply to each (`BcCamera::talk_stream`). `--via buffer` sends four blocks per message
//! without waiting (`BcCamera::talk`).

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bc::bc::xml::{AudioConfig, TalkAbility, TalkConfig};
use bc::bc_protocol::BcCamera;

use crate::{Args, connect};

/// Tone frequency and level (a fifth of full scale: clearly audible, not harsh).
const TONE_HZ: f32 = 440.0;
/// Quiet: the camera plays it at its own speaker volume, often loud.
const TONE_LEVEL: f32 = 0.05;
/// Blocks sent at once before pacing starts, so the speaker doesn't run dry.
const LEAD_BLOCKS: usize = 4;

pub async fn run(a: &Args, password: &str) -> Result<()> {
    let channel: u8 = a
        .channels
        .trim()
        .parse()
        .context("talk takes one channel: --channels N")?;
    let main = connect(a, password, 0).await?;
    println!("✔ signed in");
    match main.version().await {
        Ok(v) => println!(
            "  model: {}  firmware: {}",
            v.model.as_deref().unwrap_or("?"),
            v.firmwareVersion
        ),
        Err(e) => println!("  ! version query failed: {e}"),
    }
    match main.get_abilityinfo().await {
        Ok(info) => {
            let tokens = [
                ("system", &info.system),
                ("network", &info.network),
                ("alarm", &info.alarm),
                ("image", &info.image),
                ("video", &info.video),
                ("security", &info.security),
                ("replay", &info.replay),
                ("PTZ", &info.ptz),
                ("IO", &info.io),
                ("streaming", &info.streaming),
            ];
            let mut any = false;
            for (name, token) in tokens {
                for m in token.iter().flat_map(|t| &t.sub_module) {
                    let audio: Vec<&str> = m
                        .ability_value
                        .split(',')
                        .map(str::trim)
                        .filter(|v| v.contains("audio") || v.contains("talk"))
                        .collect();
                    if !audio.is_empty() {
                        any = true;
                        let ch = m.channel_id.map_or("-".to_owned(), |c| c.to_string());
                        println!("  ability {name}, channel {ch}: {}", audio.join(", "));
                    }
                }
            }
            if !any {
                println!("  ! no audio or talk entries in the ability info");
            }
        }
        Err(e) => println!("  ! ability query failed: {e}"),
    }

    let cam = main.for_channel(channel).await;
    let ability = match tokio::time::timeout(Duration::from_secs(10), cam.talk_ability()).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            println!("✘ talk ability (channel {channel}): {e}");
            return finish(&main).await;
        }
        Err(_) => {
            println!("✘ talk ability (channel {channel}): no answer in 10 s");
            return finish(&main).await;
        }
    };
    print_ability(&ability);
    let config = talk_config(&ability, channel)?;
    let ac = &config.audio_config;
    let block = usize::from(ac.length_per_encoder / 2) + 4;
    let rate = u32::from(ac.sample_rate);
    println!(
        "  using: {} {} Hz, {}-byte blocks ({} samples), duplex {}, mode {}",
        ac.audio_type,
        rate,
        block,
        (block - 4) * 2,
        config.duplex,
        config.audio_stream_mode
    );
    if ac.audio_type != "adpcm" || rate == 0 || block <= 4 {
        finish(&main).await?;
        bail!("the device asks for a format this probe can't make");
    }

    let orders: &[bool] = match a.nibbles.as_str() {
        "low" => &[false],
        "high" => &[true],
        _ => &[false, true],
    };
    let seconds = a.seconds.clamp(1, 10);
    println!("  ! playing a tone through the camera's speaker now (its own volume setting)");
    for (i, &high_first) in orders.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let label = if high_first {
            "high nibble first"
        } else {
            "low nibble first"
        };
        let blocks = tone_blocks(rate, block, seconds, high_first);
        println!(
            "Sending {seconds} s of tone ({label}), {} blocks via {} …",
            blocks.len(),
            a.via
        );
        let t = Instant::now();
        let budget = Duration::from_secs(seconds + 8);
        let sent = if a.via == "buffer" {
            let data: Vec<u8> = blocks.concat();
            tokio::time::timeout(budget, cam.talk(&data, config.clone())).await
        } else {
            let (tx, rx) = crossbeam_channel::bounded::<Vec<u8>>(64);
            let per_block = Duration::from_secs_f64((block - 4) as f64 * 2.0 / f64::from(rate));
            // Paced like a microphone: a short lead, then one block per block of time.
            let feeder = std::thread::spawn(move || {
                let start = Instant::now();
                for (n, b) in blocks.into_iter().enumerate() {
                    if n >= LEAD_BLOCKS {
                        let due = start + per_block * (n - LEAD_BLOCKS) as u32;
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    }
                    if tx.send(b).is_err() {
                        return;
                    }
                }
            });
            let r = tokio::time::timeout(budget, cam.talk_stream(rx, config.clone())).await;
            let _ = feeder.join();
            r
        };
        let took = t.elapsed().as_secs_f32();
        match sent {
            Ok(Ok(())) => println!("✔ {label}: the device took it, finished in {took:.1} s"),
            Ok(Err(e)) => println!("✘ {label}: {e} (after {took:.1} s)"),
            Err(_) => {
                println!(
                    "✘ {label}: not finished after {took:.1} s (with --via stream: the device \
                     did not answer each audio message)"
                );
                match tokio::time::timeout(Duration::from_secs(5), cam.talk_stop()).await {
                    Ok(Ok(())) => println!("  talk stopped"),
                    Ok(Err(e)) => println!("  ! talk stop: {e}"),
                    Err(_) => println!("  ! talk stop: no answer in 5 s"),
                }
            }
        }
    }
    if orders.len() > 1 {
        println!("Which tone sounded clean: the first (low nibble first) or the second?");
    } else {
        println!("Did the tone sound clean?");
    }
    finish(&main).await
}

async fn finish(cam: &BcCamera) -> Result<()> {
    let _ = tokio::time::timeout(Duration::from_secs(2), cam.logout()).await;
    Ok(())
}

fn print_ability(t: &TalkAbility) {
    println!("✔ talk ability (version {}):", t.version);
    let duplex: Vec<&str> = t.duplex_list.iter().map(|d| d.duplex.as_str()).collect();
    println!("    duplex: {}", duplex.join(", "));
    let modes: Vec<&str> = t
        .audio_stream_mode_list
        .iter()
        .map(|m| m.audio_stream_mode.as_str())
        .collect();
    println!("    stream modes: {}", modes.join(", "));
    for c in &t.audio_config_list {
        let c = &c.audio_config;
        println!(
            "    audio: {} {} Hz, {} bit, {} samples per block, {}, priority {:?}",
            c.audio_type,
            c.sample_rate,
            c.sample_precision,
            c.length_per_encoder,
            c.sound_track,
            c.priority
        );
    }
}

/// The talk config neolink sends: the first of each list the device offers.
fn talk_config(t: &TalkAbility, channel: u8) -> Result<TalkConfig> {
    let duplex = t.duplex_list.first().context("no duplex offered")?;
    let mode = t
        .audio_stream_mode_list
        .first()
        .context("no audio stream mode offered")?;
    let audio = &t
        .audio_config_list
        .first()
        .context("no audio config offered")?
        .audio_config;
    Ok(TalkConfig {
        version: "1.1".to_owned(),
        channel_id: channel,
        duplex: duplex.duplex.clone(),
        audio_stream_mode: mode.audio_stream_mode.clone(),
        audio_config: AudioConfig {
            priority: None,
            ..audio.clone()
        },
    })
}

/// `seconds` of a sine tone as ADPCM blocks of `block` bytes (a 4-byte header, then two
/// samples per byte).
fn tone_blocks(rate: u32, block: usize, seconds: u64, high_first: bool) -> Vec<Vec<u8>> {
    let per_block = (block - 4) * 2;
    let total = rate as usize * seconds as usize;
    let mut enc = Encoder::default();
    let mut out = Vec::new();
    let mut n = 0usize;
    while n < total {
        let pcm: Vec<i16> = (n..n + per_block)
            .map(|i| {
                let t = i as f32 / rate as f32;
                // Short fade in and out, so the tone doesn't click.
                let fade = (t / 0.02).min((seconds as f32 - t) / 0.02).clamp(0.0, 1.0);
                ((t * TONE_HZ * std::f32::consts::TAU).sin() * TONE_LEVEL * fade * 32767.0) as i16
            })
            .collect();
        out.push(enc.block(&pcm, high_first));
        n += per_block;
    }
    out
}

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const INDEX_STEP: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

/// IMA ADPCM encoder state, carried from block to block.
#[derive(Default)]
struct Encoder {
    pred: i32,
    index: i32,
}

impl Encoder {
    /// One block: predictor (i16 LE), step index, a zero byte, then the samples two per
    /// byte.
    fn block(&mut self, pcm: &[i16], high_first: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + pcm.len().div_ceil(2));
        out.extend_from_slice(&(self.pred as i16).to_le_bytes());
        out.push(self.index as u8);
        out.push(0);
        for pair in pcm.chunks(2) {
            let first = self.nibble(pair[0]);
            let second = self.nibble(pair.get(1).copied().unwrap_or(pair[0]));
            out.push(if high_first {
                (first << 4) | second
            } else {
                (second << 4) | first
            });
        }
        out
    }

    fn nibble(&mut self, sample: i16) -> u8 {
        let step = STEPS[self.index as usize];
        let mut diff = i32::from(sample) - self.pred;
        let mut n = 0u8;
        if diff < 0 {
            n = 8;
            diff = -diff;
        }
        let mut delta = step >> 3;
        if diff >= step {
            n |= 4;
            diff -= step;
            delta += step;
        }
        if diff >= step >> 1 {
            n |= 2;
            diff -= step >> 1;
            delta += step >> 1;
        }
        if diff >= step >> 2 {
            n |= 1;
            delta += step >> 2;
        }
        self.pred = if n & 8 != 0 {
            self.pred - delta
        } else {
            self.pred + delta
        }
        .clamp(-32768, 32767);
        self.index = (self.index + INDEX_STEP[usize::from(n & 7)]).clamp(0, 88);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app's decoder (`video::audio::decode_adpcm`) in miniature: low nibble first,
    /// the header is the predictor and is not played.
    fn decode(block: &[u8]) -> Vec<i32> {
        let mut pred = i32::from(i16::from_le_bytes([block[0], block[1]]));
        let mut index = i32::from(block[2]);
        let mut out = Vec::new();
        for &byte in &block[4..] {
            for n in [byte & 0x0F, byte >> 4] {
                let step = STEPS[index as usize];
                let mut diff = step >> 3;
                if n & 4 != 0 {
                    diff += step;
                }
                if n & 2 != 0 {
                    diff += step >> 1;
                }
                if n & 1 != 0 {
                    diff += step >> 2;
                }
                pred = if n & 8 != 0 { pred - diff } else { pred + diff }.clamp(-32768, 32767);
                index = (index + INDEX_STEP[usize::from(n & 7)]).clamp(0, 88);
                out.push(pred);
            }
        }
        out
    }

    #[test]
    fn the_tone_round_trips_through_a_decoder() {
        let blocks = tone_blocks(16_000, 516, 1, false);
        assert!(blocks.iter().all(|b| b.len() == 516));
        assert_eq!(blocks.len(), 16_000usize.div_ceil(1024));
        // The second block, away from the fade: close to the sine that went in.
        let pcm = decode(&blocks[1]);
        assert_eq!(pcm.len(), 1024);
        let worst = pcm
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                let t = (1024 + i) as f32 / 16_000.0;
                let want = (t * TONE_HZ * std::f32::consts::TAU).sin() * TONE_LEVEL * 32767.0;
                (s as f32 - want).abs()
            })
            .fold(0.0f32, f32::max);
        assert!(worst < 800.0, "worst error {worst}");
    }

    #[test]
    fn high_nibble_first_swaps_each_pair() {
        let low = tone_blocks(8_000, 68, 1, false);
        let high = tone_blocks(8_000, 68, 1, true);
        for (l, h) in low.iter().zip(&high) {
            assert_eq!(l[..4], h[..4]);
            for (a, b) in l[4..].iter().zip(&h[4..]) {
                assert_eq!(a.rotate_left(4), *b);
            }
        }
    }
}
