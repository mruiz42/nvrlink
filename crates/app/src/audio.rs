//! Sound output: camera audio from one tile at a time, and the alert chime, mixed on one
//! device stream that a background thread opens on first use.
//!
//! A tile that should be heard gets a [`Feed`]; it sends the camera's packets, which the
//! audio thread decodes into a small jitter buffer. Taking a new feed (another camera)
//! or [`Audio::silence`] makes every older feed's packets ignored.

use std::collections::VecDeque;
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

use video::{AudioCodec, AudioDecoder};

use crate::notify::Health;

enum Cmd {
    Chime(f32),
    Packet {
        feed: u64,
        codec: AudioCodec,
        data: Vec<u8>,
    },
    /// Drop what is buffered (the camera changed, or sound was turned off).
    Flush,
}

struct Shared {
    /// Camera volume, f32 bits (0–1).
    volume: AtomicU32,
    /// The feed whose packets play; older feeds' packets are dropped.
    feed: AtomicU64,
    /// Camera sound packets handed to the output so far.
    packets: AtomicU64,
}

/// Handle to the sound output; cheap to clone.
#[derive(Clone)]
pub struct Audio {
    tx: Arc<Mutex<Option<SyncSender<Cmd>>>>,
    shared: Arc<Shared>,
    health: Arc<Mutex<Health>>,
}

/// Lets one tile's pipeline send its camera's audio.
#[derive(Clone)]
pub struct Feed {
    tx: SyncSender<Cmd>,
    id: u64,
    shared: Arc<Shared>,
}

impl Feed {
    /// Queue one packet as it came from the camera (dropped if the output is behind or
    /// this feed is no longer the one playing).
    pub fn send(&self, codec: AudioCodec, data: Vec<u8>) {
        if self.shared.feed.load(Ordering::Relaxed) != self.id {
            return;
        }
        let sent = self.tx.try_send(Cmd::Packet {
            feed: self.id,
            codec,
            data,
        });
        if sent.is_ok() {
            self.shared.packets.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Audio {
    pub fn new(health: Arc<Mutex<Health>>) -> Self {
        Self {
            tx: Arc::default(),
            shared: Arc::new(Shared {
                volume: AtomicU32::new(1.0f32.to_bits()),
                feed: AtomicU64::new(0),
                packets: AtomicU64::new(0),
            }),
            health,
        }
    }

    fn sender(&self) -> Option<SyncSender<Cmd>> {
        let mut tx = self.tx.lock().unwrap();
        if tx.is_none() {
            let (s, r) = sync_channel(256);
            let (shared, health) = (self.shared.clone(), self.health.clone());
            std::thread::Builder::new()
                .name("audio".into())
                .spawn(move || audio_thread(r, shared, health))
                .ok()?;
            *tx = Some(s);
        }
        tx.clone()
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = self.sender()
            && let Err(TrySendError::Disconnected(_)) = tx.try_send(cmd)
        {
            // The thread ended (no output device): try again on next use.
            *self.tx.lock().unwrap() = None;
        }
    }

    /// Play the alert chime at `volume` (0–1).
    pub fn chime(&self, volume: f32) {
        self.send(Cmd::Chime(volume.clamp(0.0, 1.0)));
    }

    /// Camera sound packets handed to the output since the app started.
    pub fn packets(&self) -> u64 {
        self.shared.packets.load(Ordering::Relaxed)
    }

    /// Camera volume (0–1).
    pub fn set_volume(&self, volume: f32) {
        self.shared
            .volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// A feed for the camera to be heard from now on; older feeds go quiet.
    pub fn feed(&self) -> Option<Feed> {
        let id = self.shared.feed.fetch_add(1, Ordering::Relaxed) + 1;
        self.send(Cmd::Flush);
        Some(Feed {
            tx: self.sender()?,
            id,
            shared: self.shared.clone(),
        })
    }

    /// No camera is heard.
    pub fn silence(&self) {
        self.shared.feed.fetch_add(1, Ordering::Relaxed);
        if self.tx.lock().unwrap().is_some() {
            self.send(Cmd::Flush);
        }
    }
}

/// Jitter buffer between the decoder and the device.
struct Ring {
    samples: VecDeque<f32>,
    /// Waiting to fill up to `START` before playing (at the start and after running dry).
    filling: bool,
}

/// Buffered audio before playback starts, and the most kept (older samples are dropped
/// to stay close to live), in seconds.
const START: f32 = 0.25;
const MOST: f32 = 0.8;

/// A never-ending source reading the ring (silence while it fills), until `done`.
struct Stream {
    ring: Arc<Mutex<Ring>>,
    done: Arc<AtomicBool>,
    rate: u32,
    channels: u16,
    chunk: VecDeque<f32>,
    shared: Arc<Shared>,
}

impl Stream {
    fn refill(&mut self) {
        let start = (START * self.rate as f32) as usize * usize::from(self.channels);
        // About 10 ms at a time, in whole sample frames.
        let take = (self.rate as usize / 100).max(1) * usize::from(self.channels);
        let mut r = self.ring.lock().unwrap();
        if r.samples.is_empty() {
            r.filling = true;
        }
        if r.filling && r.samples.len() >= start {
            r.filling = false;
        }
        if r.filling {
            self.chunk.extend(std::iter::repeat_n(0.0, take));
        } else {
            let n = take.min(r.samples.len());
            self.chunk.extend(r.samples.drain(..n));
        }
    }
}

impl Iterator for Stream {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.done.load(Ordering::Relaxed) {
            return None;
        }
        if self.chunk.is_empty() {
            self.refill();
        }
        let v = f32::from_bits(self.shared.volume.load(Ordering::Relaxed));
        self.chunk.pop_front().map(|s| s * v)
    }
}

impl rodio::Source for Stream {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> rodio::ChannelCount {
        NonZero::new(self.channels).unwrap_or(NonZero::<u16>::MIN)
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        NonZero::new(self.rate).unwrap_or(NonZero::<u32>::MIN)
    }
    fn total_duration(&self) -> Option<std::time::Duration> {
        None
    }
}

/// Add decoded samples, dropping the oldest when far behind.
fn push(ring: &Mutex<Ring>, samples: &[f32], rate: u32, channels: u16) {
    let most = (MOST * rate as f32) as usize * usize::from(channels);
    let mut r = ring.lock().unwrap();
    r.samples.extend(samples.iter().copied());
    if r.samples.len() > most {
        // Keep whole sample frames together.
        let excess = r.samples.len() - most;
        let excess = excess - excess % usize::from(channels.max(1));
        r.samples.drain(..excess);
    }
}

/// The camera source in the mixer now: its (rate, channels), buffer and stop flag.
struct Playing {
    format: (u32, u16),
    ring: Arc<Mutex<Ring>>,
    done: Arc<AtomicBool>,
}

fn audio_thread(rx: Receiver<Cmd>, shared: Arc<Shared>, health: Arc<Mutex<Health>>) {
    let mut sink = match rodio::DeviceSinkBuilder::open_default_sink() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("no audio output: {e}");
            health.lock().unwrap().sound_error = Some(e.to_string());
            return;
        }
    };
    sink.log_on_drop(false);
    let mut decoder: Option<(u64, AudioDecoder)> = None;
    let mut stream: Option<Playing> = None;
    for cmd in rx {
        match cmd {
            Cmd::Chime(volume) => {
                let samples: Vec<f32> = crate::notify::chime_samples()
                    .into_iter()
                    .map(|s| s * volume)
                    .collect();
                sink.mixer().add(rodio::buffer::SamplesBuffer::new(
                    NonZero::<u16>::MIN,
                    NonZero::new(crate::notify::CHIME_RATE).expect("non-zero"),
                    samples,
                ));
            }
            Cmd::Flush => {
                if let Some(p) = &stream {
                    let mut r = p.ring.lock().unwrap();
                    r.samples.clear();
                    r.filling = true;
                }
            }
            Cmd::Packet { feed, codec, data } => {
                if feed != shared.feed.load(Ordering::Relaxed) {
                    continue;
                }
                // A new camera or format: a fresh decoder.
                if decoder
                    .as_ref()
                    .is_none_or(|(f, d)| *f != feed || d.codec() != codec)
                {
                    match AudioDecoder::new(codec) {
                        Ok(d) => decoder = Some((feed, d)),
                        Err(e) => {
                            log::debug!("audio decoder: {e}");
                            continue;
                        }
                    }
                }
                let Some((_, d)) = decoder.as_mut() else {
                    continue;
                };
                let pcm = match d.decode(&data) {
                    Ok(p) if !p.samples.is_empty() && p.rate > 0 => p,
                    Ok(_) => continue,
                    Err(e) => {
                        log::debug!("audio decode: {e}");
                        continue;
                    }
                };
                let format = (pcm.rate, pcm.channels);
                if stream.as_ref().is_none_or(|p| p.format != format) {
                    if let Some(p) = stream.take() {
                        p.done.store(true, Ordering::Relaxed);
                    }
                    let ring = Arc::new(Mutex::new(Ring {
                        samples: VecDeque::new(),
                        filling: true,
                    }));
                    let done = Arc::new(AtomicBool::new(false));
                    sink.mixer().add(Stream {
                        ring: ring.clone(),
                        done: done.clone(),
                        rate: pcm.rate,
                        channels: pcm.channels,
                        chunk: VecDeque::new(),
                        shared: shared.clone(),
                    });
                    stream = Some(Playing { format, ring, done });
                }
                if let Some(p) = &stream {
                    push(&p.ring, &pcm.samples, pcm.rate, pcm.channels);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(rate: u32) -> (Stream, Arc<Mutex<Ring>>) {
        let ring = Arc::new(Mutex::new(Ring {
            samples: VecDeque::new(),
            filling: true,
        }));
        let s = Stream {
            ring: ring.clone(),
            done: Arc::default(),
            rate,
            channels: 1,
            chunk: VecDeque::new(),
            shared: Arc::new(Shared {
                volume: AtomicU32::new(0.5f32.to_bits()),
                feed: AtomicU64::new(0),
                packets: AtomicU64::new(0),
            }),
        };
        (s, ring)
    }

    #[test]
    fn plays_silence_until_enough_is_buffered_then_the_samples() {
        let (mut s, ring) = stream(1000);
        push(&ring, &[1.0; 100], 1000, 1);
        // 100 ms buffered, 250 ms needed: silence.
        assert!((0..50).all(|_| s.next() == Some(0.0)));
        push(&ring, &[1.0; 200], 1000, 1);
        // Drain the silent chunk taken before, then the samples at half volume.
        let rest: Vec<f32> = (0..400).filter_map(|_| s.next()).collect();
        assert!(rest.contains(&0.5));
        assert!(rest.iter().all(|&x| x == 0.0 || x == 0.5));
    }

    #[test]
    fn keeps_close_to_live_by_dropping_the_oldest() {
        let ring = Mutex::new(Ring {
            samples: VecDeque::new(),
            filling: true,
        });
        let mut old = vec![0.1; 1000];
        old.extend([0.9; 500]);
        push(&ring, &old, 1000, 1);
        let r = ring.lock().unwrap();
        assert_eq!(r.samples.len(), 800);
        assert_eq!(r.samples.back(), Some(&0.9));
    }

    #[test]
    fn a_stopped_stream_ends() {
        let (mut s, _) = stream(1000);
        assert!(s.next().is_some());
        s.done.store(true, Ordering::Relaxed);
        assert!(s.next().is_none());
    }
}
