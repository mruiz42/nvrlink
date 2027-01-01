//! Restarting a signed-in device, from Settings → Devices. Asked first (see `Confirm`), and
//! sent once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bc::bc::xml::AbilityInfo;
use bc::bc_protocol::Error;

use crate::pipeline::{self, LiveOpts, Repaint};
use crate::talk::abilities;

/// How long the device may take to answer.
const REPLY: Duration = Duration::from_secs(8);
/// How long the page says that it is restarting. Its cameras connect again by themselves.
pub const TAKES: Duration = Duration::from_secs(120);

/// How the last request to a device went.
#[derive(Clone, Debug)]
pub enum Outcome {
    Sending,
    Restarting(Instant),
    Failed(String),
}

/// Where to send it.
pub enum Target {
    Device(LiveOpts),
    /// An imaginary device (screenshots and tests). It does as asked, or refuses with this.
    Sample(Result<(), String>),
}

impl Target {
    async fn restart(&self) -> anyhow::Result<()> {
        let o = match self {
            Target::Device(o) => o,
            Target::Sample(answer) => return answer.clone().map_err(anyhow::Error::msg),
        };
        let cam = pipeline::connect(o).await?;
        // Without an answer the device decides.
        let info = tokio::time::timeout(REPLY, cam.get_abilityinfo()).await;
        if matches!(info, Ok(Ok(info)) if view_only(&info, o.channel, "reboot")) {
            anyhow::bail!("the user you are signed in as may not restart it");
        }
        match tokio::time::timeout(REPLY, cam.restart()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(
                e @ (Error::UnintelligibleReply { .. } | Error::CameraServiceUnavailable { .. }),
            )) => Err(e.into()),
            // It may go down before its answer is out.
            Ok(Err(_)) | Err(_) => {
                anyhow::bail!("it didn't answer; it may be restarting all the same")
            }
        }
    }
}

/// The ability info says this login can see `function` of the device but not use it.
pub(crate) fn view_only(info: &AbilityInfo, channel: u8, function: &str) -> bool {
    let listed = abilities(&[&info.system], channel, false);
    let has = |right: &str| {
        let mut all = listed.iter();
        all.any(|a| a.strip_suffix(right) == Some(function))
    };
    has("_ro") && !has("_rw")
}

/// The restarts asked for since the app was started, by the device's key prefix.
#[derive(Default)]
pub struct Restarts {
    outcomes: HashMap<String, Arc<Mutex<Outcome>>>,
}

impl Restarts {
    /// None: not asked for, or so long ago that it is done.
    pub fn get(&self, prefix: &str) -> Option<Outcome> {
        let o = self.outcomes.get(prefix)?.lock().unwrap().clone();
        (!matches!(o, Outcome::Restarting(at) if at.elapsed() >= TAKES)).then_some(o)
    }

    /// Restart the device `prefix`. Nothing is sent while an earlier request is under way.
    pub fn start(
        &mut self,
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
        prefix: &str,
        target: Target,
    ) {
        if matches!(
            self.get(prefix),
            Some(Outcome::Sending | Outcome::Restarting(_))
        ) {
            return;
        }
        let outcome = Arc::new(Mutex::new(Outcome::Sending));
        self.outcomes.insert(prefix.to_owned(), outcome.clone());
        rt.spawn(async move {
            let got = match target.restart().await {
                Ok(()) => Outcome::Restarting(Instant::now()),
                Err(e) => {
                    log::warn!("restart: {e:#}");
                    Outcome::Failed(format!("{e:#}"))
                }
            };
            *outcome.lock().unwrap() = got;
            repaint();
        });
    }
}

/// The answer of the imaginary devices: `NVRLINK_FAKE_RESTART=refuses` for one that fails.
pub fn sample() -> Target {
    let refuses = std::env::var("NVRLINK_FAKE_RESTART").is_ok_and(|v| v == "refuses");
    Target::Sample(if refuses {
        Err("the device refused it".into())
    } else {
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc::xml::{AbilityInfoSubModule, AbilityInfoToken};

    async fn after(r: &Restarts) -> Outcome {
        for _ in 0..400 {
            match r.get("nvr/") {
                Some(Outcome::Sending) => tokio::time::sleep(Duration::from_millis(5)).await,
                Some(o) => return o,
                None => panic!("nothing was sent"),
            }
        }
        panic!("no answer");
    }

    #[tokio::test]
    async fn a_restart_is_sent_once() {
        let rt = tokio::runtime::Handle::current();
        let mut r = Restarts::default();
        assert!(r.get("nvr/").is_none());
        r.start(&rt, Arc::new(|| {}), "nvr/", Target::Sample(Ok(())));
        assert!(matches!(after(&r).await, Outcome::Restarting(_)));
        // While it restarts, another request isn't sent: this one would fail.
        let refuses = || Target::Sample(Err("no".into()));
        r.start(&rt, Arc::new(|| {}), "nvr/", refuses());
        assert!(matches!(after(&r).await, Outcome::Restarting(_)));
        // Another device has nothing to do with it, and a failure can be tried again.
        assert!(r.get("cam/").is_none());
        let mut r = Restarts::default();
        r.start(&rt, Arc::new(|| {}), "nvr/", refuses());
        assert!(matches!(after(&r).await, Outcome::Failed(why) if why == "no"));
        r.start(&rt, Arc::new(|| {}), "nvr/", Target::Sample(Ok(())));
        assert!(matches!(after(&r).await, Outcome::Restarting(_)));
    }

    #[test]
    fn a_login_that_may_only_look_is_told_so() {
        let info = |v: &str| AbilityInfo {
            system: Some(AbilityInfoToken {
                sub_module: vec![AbilityInfoSubModule {
                    channel_id: None,
                    ability_value: v.into(),
                }],
            }),
            ..Default::default()
        };
        assert!(view_only(&info("general_rw, reboot_ro"), 0, "reboot"));
        assert!(!view_only(&info("general_ro, reboot_rw"), 0, "reboot"));
        assert!(view_only(&info("general_ro, reboot_rw"), 0, "general"));
        // Nothing said about it: the device decides.
        assert!(!view_only(&info("general_ro"), 0, "reboot"));
    }
}
