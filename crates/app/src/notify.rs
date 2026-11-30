//! Desktop notifications and the alert chime. Both run on background threads so a slow
//! notification service or audio device never stalls the UI, and both fail quietly (the
//! first error is kept for the Settings page).

use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};

/// What happened when nvrlink last tried to notify or play a sound, for Settings.
#[derive(Clone, Debug, Default)]
pub struct Health {
    pub notify_error: Option<String>,
    pub sound_error: Option<String>,
}

pub struct Notifier {
    health: Arc<Mutex<Health>>,
    /// The audio thread (started on the first chime): volume per chime.
    chime: Option<Sender<f32>>,
}

impl Default for Notifier {
    fn default() -> Self {
        Self::new()
    }
}

impl Notifier {
    pub fn new() -> Self {
        Self {
            health: Arc::default(),
            chime: None,
        }
    }

    pub fn health(&self) -> Health {
        self.health.lock().unwrap().clone()
    }

    /// Show a desktop notification.
    pub fn notify(&self, title: String, body: String) {
        let health = self.health.clone();
        std::thread::spawn(move || {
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
        if self.chime.is_none() {
            let (tx, rx) = channel::<f32>();
            let health = self.health.clone();
            std::thread::Builder::new()
                .name("chime".into())
                .spawn(move || audio_thread(rx, health))
                .ok();
            self.chime = Some(tx);
        }
        if let Some(tx) = &self.chime {
            let _ = tx.send(volume.clamp(0.0, 1.0));
        }
    }
}

/// Owns the audio output (opened on the first chime, kept open afterwards).
fn audio_thread(rx: std::sync::mpsc::Receiver<f32>, health: Arc<Mutex<Health>>) {
    use std::num::NonZero;
    let mut sink = match rodio::DeviceSinkBuilder::open_default_sink() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("no audio output for alert sounds: {e}");
            health.lock().unwrap().sound_error = Some(e.to_string());
            return;
        }
    };
    sink.log_on_drop(false);
    let rate = NonZero::new(CHIME_RATE).expect("non-zero");
    let mono = NonZero::new(1).expect("non-zero");
    for volume in rx {
        let samples: Vec<f32> = chime_samples().into_iter().map(|s| s * volume).collect();
        sink.mixer()
            .add(rodio::buffer::SamplesBuffer::new(mono, rate, samples));
    }
}

const CHIME_RATE: u32 = 44_100;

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
