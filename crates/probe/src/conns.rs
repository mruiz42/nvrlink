//! `nvrlink-probe connections`: how many signed-in connections the device accepts at
//! once, and whether connections closed without signing out keep their slots taken.
//!
//! Three rounds of opening up to `--count` connections (channel 0, no streams):
//! 1. as many as the device allows;
//! 2. right after closing round 1's connections **without** signing out;
//! 3. right after signing round 2's connections out properly.
//!
//! If round 2 gets fewer than round 1, closed-but-not-signed-out sessions linger on the
//! device. Close nvrlink and the phone app first: they hold connections too.

use std::time::{Duration, Instant};

use anyhow::Result;
use bc::bc_protocol::BcCamera;

use crate::{Args, connect};

pub async fn run(a: &Args, password: &str) -> Result<()> {
    println!(
        "Connections test against {}:{} (up to {} at a time)",
        a.host, a.port, a.count
    );
    println!("Close nvrlink and the phone app first: they count too.\n");

    let held = round(1, "fresh", a, password).await;
    let first = held.len();
    println!("Closing them WITHOUT signing out …");
    drop(held);
    tokio::time::sleep(Duration::from_secs(2)).await;

    let held = round(2, "after closing without sign-out", a, password).await;
    let second = held.len();
    println!("Signing all {} out …", held.len());
    sign_out(held).await;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let held = round(3, "after signing out", a, password).await;
    let third = held.len();
    sign_out(held).await;

    println!(
        "\nSummary: {first} / {second} / {third} connections (fresh / no sign-out / sign-out)"
    );
    if first == a.count {
        println!("The device took every connection asked for; try a larger --count.");
    } else if second < first {
        println!(
            "Closing without signing out kept {} slot(s) taken: sign-out matters.",
            first - second
        );
    } else {
        println!("Closing without signing out freed the slots at once.");
    }
    Ok(())
}

async fn round(n: u32, what: &str, a: &Args, password: &str) -> Vec<BcCamera> {
    println!("Round {n} ({what}): opening …");
    let mut held = Vec::new();
    while held.len() < a.count {
        let t = Instant::now();
        match connect(a, password, 0).await {
            Ok(cam) => held.push(cam),
            Err(e) => {
                println!(
                    "  ✘ connection {} refused after {} ms: {e:#}",
                    held.len() + 1,
                    t.elapsed().as_millis()
                );
                break;
            }
        }
    }
    println!("  ✔ {} connection(s) open", held.len());
    held
}

async fn sign_out(held: Vec<BcCamera>) {
    for cam in &held {
        let _ = tokio::time::timeout(Duration::from_secs(2), cam.logout()).await;
    }
}
