//! `nvrlink-probe abilities`: what the ability info and the queries say about pan/tilt and
//! two-way audio, per channel.
//!
//! nvrlink shows the PTZ pad and the mic button from these answers; on an NVR some fixed
//! cameras look capable. This prints the raw evidence (no frames, no password, nothing
//! played or moved) so the rules can be checked against the real recorder:
//! - every PTZ ability entry with its channel, and every `two_way_audio_*` entry;
//! - per channel: the number of presets and the talk ability reply.

use std::time::Duration;

use anyhow::Result;
use bc::bc::xml::AbilityInfo;

use crate::{Args, connect, shared, talk};

/// Ability values that matter for the pad and the mic button.
fn relevant(value: &str) -> bool {
    value.contains("two_way_audio") || value.contains("talk")
}

fn print_entries(info: &AbilityInfo) {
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
    for (name, token) in tokens {
        for m in token.iter().flat_map(|t| &t.sub_module) {
            let ch = m.channel_id.map_or("-".to_owned(), |c| c.to_string());
            if name == "PTZ" {
                println!("  PTZ          channel {ch}: {}", m.ability_value);
                continue;
            }
            let wanted: Vec<&str> = m
                .ability_value
                .split(',')
                .map(str::trim)
                .filter(|v| relevant(v))
                .collect();
            if !wanted.is_empty() {
                println!("  {name:<12} channel {ch}: {}", wanted.join(", "));
            }
        }
    }
}

pub async fn run(a: &Args, password: &str) -> Result<()> {
    let main = connect(a, password, 0).await?;
    println!("✔ signed in");
    let count = match main.get_support().await {
        Ok(s) => {
            println!("  channels reported: {:?}", s.channel_num);
            s.channel_num
        }
        Err(e) => {
            println!("  ! support query failed: {e}");
            None
        }
    };
    println!("Ability entries (channel - means the entry names no channel):");
    match main.get_abilityinfo().await {
        Ok(info) => print_entries(&info),
        Err(e) => println!("  ! ability query failed: {e}"),
    }
    let channels: Vec<u8> = if a.channels == "all" {
        (0..count.unwrap_or(1).min(64) as u8).collect()
    } else {
        shared::channels(&a.channels)?
    };
    for c in channels {
        println!("Channel {c}:");
        let cam = main.for_channel(c).await;
        match cam.get_ptz_preset().await {
            Ok(p) => println!("  presets: {}", p.preset_list.preset.len()),
            Err(e) => println!("  presets: {e}"),
        }
        match tokio::time::timeout(Duration::from_secs(10), cam.talk_ability()).await {
            Ok(Ok(t)) => talk::print_ability(&t),
            Ok(Err(e)) => println!("  talk ability: {e}"),
            Err(_) => println!("  talk ability: no answer in 10 s"),
        }
    }
    println!(
        "Note: the parsed talk reply has no channel ids; for the raw XML run again with \
         NVRLINK_TRACE_XML=1 RUST_LOG=bairelay_neolink_core=trace (it logs decrypted XML; \
         check it for passwords before sharing)."
    );
    Ok(())
}
