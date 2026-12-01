//! Desktop notifications and the alert chime. Both run on background threads (the chime
//! on the sound output in `audio`) so a slow notification service or audio device never
//! stalls the UI, and both fail quietly (the first error is kept for the Settings page).

use std::sync::{Arc, Mutex};

use crate::audio::Audio;

/// What happened when nvrlink last tried to notify or play a sound, for Settings.
#[derive(Clone, Debug, Default)]
pub struct Health {
    pub notify_error: Option<String>,
    pub sound_error: Option<String>,
}

pub struct Notifier {
    health: Arc<Mutex<Health>>,
    /// Sound output, shared with camera audio.
    audio: Audio,
}

impl Default for Notifier {
    fn default() -> Self {
        Self::new()
    }
}

impl Notifier {
    pub fn new() -> Self {
        let health: Arc<Mutex<Health>> = Arc::default();
        Self {
            audio: Audio::new(health.clone()),
            health,
        }
    }

    /// The sound output (camera audio plays through it too).
    pub fn audio(&self) -> &Audio {
        &self.audio
    }

    pub fn health(&self) -> Health {
        self.health.lock().unwrap().clone()
    }

    /// Show a desktop notification.
    pub fn notify(&self, title: String, body: String) {
        let health = self.health.clone();
        std::thread::spawn(move || {
            #[cfg(target_os = "macos")]
            mac_application();
            let r = notify_rust::Notification::new()
                .appname("nvrlink")
                .summary(&title)
                .body(&body)
                .timeout(notify_rust::Timeout::Milliseconds(8000))
                .show();
            let mut h = health.lock().unwrap();
            match r {
                Ok(_) => h.notify_error = None,
                Err(e) => {
                    if h.notify_error.is_none() {
                        log::warn!("desktop notification failed: {e}");
                    }
                    h.notify_error = Some(e.to_string());
                }
            }
        });
    }

    /// Play the chime at `volume` (0–1).
    pub fn chime(&mut self, volume: f32) {
        self.audio.chime(volume);
    }
}

/// macOS: say which application the notifications come from, once, before the first.
/// Left unset, the notification library looks up an app called "use_default" through
/// AppleScript, and macOS asks the user "Where is use_default?".
#[cfg(target_os = "macos")]
fn mac_application() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // Inside nvrlink.app its own identifier (see ci/package.sh); run from a terminal,
        // the Terminal's, which every Mac has.
        let in_bundle = std::env::current_exe()
            .is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"));
        let id = if in_bundle {
            "io.github.mruiz42.nvrlink"
        } else {
            "com.apple.Terminal"
        };
        if let Err(e) = notify_rust::set_application(id) {
            log::warn!("notifications: could not set the application ({id}): {e}");
        }
    });
}

pub const CHIME_RATE: u32 = 44_100;

/// A soft two-note chime (E6 then C6, each with a quick attack and exponential decay),
/// generated rather than shipped as a sound file.
pub fn chime_samples() -> Vec<f32> {
    let note = |freq: f32, secs: f32| {
        let n = (CHIME_RATE as f32 * secs) as usize;
        (0..n).map(move |i| {
            let t = i as f32 / CHIME_RATE as f32;
            let attack = (t / 0.01).min(1.0);
            let decay = (-t * 6.0).exp();
            let tone = (2.0 * std::f32::consts::PI * freq * t).sin()
                + 0.3 * (2.0 * std::f32::consts::PI * freq * 2.0 * t).sin();
            0.35 * attack * decay * tone
        })
    };
    note(1318.5, 0.18).chain(note(1046.5, 0.6)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chime_is_short_and_never_clips() {
        let s = chime_samples();
        let secs = s.len() as f32 / CHIME_RATE as f32;
        assert!((0.5..1.5).contains(&secs), "{secs}");
        assert!(s.iter().all(|x| x.abs() <= 1.0));
        assert!(s.iter().any(|x| x.abs() > 0.2), "audible");
    }
}
