//! `nvrlink-probe ptz`: can nvrlink move a pan/tilt camera?
//!
//! Lists the camera's presets, then nudges it: left for `--seconds` tenths of a second
//! (default 10 = 1 s), stop, right for as long, stop; the same up and down. It ends about
//! where it started.

use std::time::Duration;

use anyhow::Result;
use bc::bc_protocol::Direction;

use crate::{Args, connect};

/// Speed sent with each move (the camera's scale; the official app uses about this).
const SPEED: f32 = 32.0;

pub async fn run(a: &Args, password: &str) -> Result<()> {
    let cam = connect(a, password, 0).await?;
    println!("✔ signed in");

    match cam.get_ptz_preset().await {
        Ok(p) => {
            let list = &p.preset_list.preset;
            println!("✔ presets: {}", list.len());
            for pr in list {
                println!(
                    "    {}: {}",
                    pr.id,
                    pr.name.as_deref().unwrap_or("(no name)")
                );
            }
        }
        Err(e) => println!("✘ presets: {e}"),
    }

    let nudge = Duration::from_millis(a.seconds.clamp(1, 50) * 100);
    for (go, back, name) in [
        (Direction::Left, Direction::Right, "left/right"),
        (Direction::Up, Direction::Down, "up/down"),
    ] {
        let mut ok = true;
        for d in [go, back] {
            let t = std::time::Instant::now();
            if let Err(e) = cam.send_ptz(d, SPEED).await {
                println!("✘ {d:?}: {e}");
                ok = false;
                break;
            }
            let answered = t.elapsed();
            tokio::time::sleep(nudge).await;
            if let Err(e) = cam.send_ptz(Direction::Stop, 0.0).await {
                println!("✘ stop after {d:?}: {e}");
                ok = false;
                break;
            }
            println!("  {d:?}: accepted in {} ms, stopped", answered.as_millis());
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if ok {
            println!("✔ {name}");
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), cam.logout()).await;
    println!("Did the picture move each way and come back? (watch it in the vendor app)");
    Ok(())
}
