//! One owner per camera for headless preview streams.
//!
//! The watch's own tile ([`crate::watch`]) and the labeler's short fetches
//! ([`crate::labeler`]) both open the camera's sub-stream on one preview handle, and two
//! simultaneous streams on one handle replace each other on the recorder's connection. This
//! gate lets only one of them hold the camera's stream at a time:
//!
//! - a check that finds the watch's tile running reads from it instead of fetching;
//! - the watch starts no tile while a fetch of that camera runs or is still winding down;
//! - a fetch waits for the watch's previous tile and the previous fetch's tile to be gone.
//!
//! Both sides decide under the one lock, so neither can slip a stream in between the other's
//! look and its start.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::layout::ChannelKey;
use crate::pipeline::Tile;

#[derive(Default)]
struct Entry {
    /// The latest tile the watch started (it may have stopped since).
    watch: Option<Arc<Tile>>,
    /// Fetches running.
    fetches: usize,
    /// Tiles of fetches that may still be up or winding down. A claim only adds to it, so
    /// one that is dropped unused loses nothing a later claim must wait for.
    fetch_tiles: Vec<Arc<Tile>>,
}

/// Shared by the watcher and the labeler; clones refer to the same gate.
#[derive(Clone, Default)]
pub struct Streams(Arc<Mutex<HashMap<ChannelKey, Entry>>>);

/// What a check may do for a camera that has no tile shown.
pub enum Claim {
    /// The watch's tile is running: read from it, start nothing.
    Reuse(Arc<Tile>),
    /// Start a fetch, once every tile in `wait` is gone. Dropping `guard` ends the claim.
    Own {
        guard: FetchGuard,
        wait: Vec<Arc<Tile>>,
    },
}

/// A fetch's hold on its camera's stream; the watch starts no tile while one exists.
/// Dropping it stops the fetch's tile, however the fetch ends (also when the runtime drops
/// its task before it ever ran).
pub struct FetchGuard {
    streams: Streams,
    key: ChannelKey,
    tile: Arc<Tile>,
}

impl Drop for FetchGuard {
    fn drop(&mut self) {
        self.tile.stop();
        if let Some(e) = self.streams.lock().get_mut(&self.key) {
            e.fetches = e.fetches.saturating_sub(1);
        }
    }
}

fn finished(t: &Tile) -> bool {
    t.stopped() && t.decoder_done()
}

impl Streams {
    fn lock(&self) -> MutexGuard<'_, HashMap<ChannelKey, Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A check of `key` needs frames and no tile is shown: reuse the watch's running tile,
    /// else claim the stream for a fetch whose tile is `fetch`.
    pub fn claim_fetch(&self, key: &str, fetch: &Arc<Tile>) -> Claim {
        let mut map = self.lock();
        let e = map.entry(key.to_owned()).or_default();
        if let Some(t) = e.watch.as_ref().filter(|t| !t.stopped()) {
            return Claim::Reuse(t.clone());
        }
        e.fetch_tiles.retain(|t| !finished(t));
        // The watch's tile stays recorded: a claim that comes to nothing must not make
        // a later one forget to wait for its decoder.
        let wait = e
            .watch
            .iter()
            .filter(|t| !finished(t))
            .chain(&e.fetch_tiles)
            .cloned()
            .collect();
        e.fetch_tiles.push(fetch.clone());
        e.fetches += 1;
        Claim::Own {
            guard: FetchGuard {
                streams: self.clone(),
                key: key.to_owned(),
                tile: fetch.clone(),
            },
            wait,
        }
    }

    /// The watch wants its own tile for `key`. Returns `make()`'s tile, registered so checks
    /// reuse it, or `None` while a fetch holds or is still releasing the stream (ask again
    /// later).
    pub fn start_watch(&self, key: &str, make: impl FnOnce() -> Arc<Tile>) -> Option<Arc<Tile>> {
        let mut map = self.lock();
        let e = map.entry(key.to_owned()).or_default();
        e.fetch_tiles.retain(|t| !finished(t));
        if e.fetches > 0 || !e.fetch_tiles.is_empty() {
            return None;
        }
        let tile = make();
        e.watch = Some(tile.clone());
        Some(tile)
    }

    /// Drops what is known of the cameras under `prefix` (a device signed out).
    pub fn forget(&self, prefix: &str) {
        self.lock().retain(|key, _| !key.starts_with(prefix));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(id: u64) -> Arc<Tile> {
        Tile::new(id, "a/ch0".into())
    }

    #[test]
    fn a_fetch_reuses_a_running_watch_tile() {
        let s = Streams::default();
        let watch = s
            .start_watch("a/ch0", || tile(1))
            .expect("nothing in the way");
        match s.claim_fetch("a/ch0", &tile(2)) {
            Claim::Reuse(t) => assert!(Arc::ptr_eq(&t, &watch)),
            Claim::Own { .. } => panic!("a second stream on the same handle"),
        }
    }

    #[test]
    fn the_watch_waits_for_a_fetch_and_its_tile_to_go() {
        let s = Streams::default();
        let fetch = tile(2);
        let Claim::Own { guard, wait } = s.claim_fetch("a/ch0", &fetch) else {
            panic!("no watch tile to reuse");
        };
        assert!(wait.is_empty());
        assert!(
            s.start_watch("a/ch0", || tile(1)).is_none(),
            "fetch running"
        );
        drop(guard);
        assert!(fetch.stopped(), "the guard stops the fetch's tile");
        assert!(s.start_watch("a/ch0", || tile(1)).is_some(), "all gone");
    }

    #[test]
    fn the_watch_waits_while_the_fetch_tile_winds_down() {
        let s = Streams::default();
        let fetch = tile(2);
        // A decoder still running after the stop.
        fetch.set_decoders_for_test(1);
        let Claim::Own { guard, .. } = s.claim_fetch("a/ch0", &fetch) else {
            panic!("own");
        };
        drop(guard);
        assert!(
            s.start_watch("a/ch0", || tile(1)).is_none(),
            "still winding down"
        );
        fetch.set_decoders_for_test(0);
        assert!(s.start_watch("a/ch0", || tile(1)).is_some());
    }

    #[test]
    fn a_claim_dropped_unused_leaves_the_wait_for_the_watchs_tile_intact() {
        let s = Streams::default();
        let watch = s.start_watch("a/ch0", || tile(1)).unwrap();
        watch.set_decoders_for_test(1);
        watch.stop();
        // A claim that never starts (no fetch slot): its guard goes at once.
        drop(s.claim_fetch("a/ch0", &tile(2)));
        let Claim::Own { wait, .. } = s.claim_fetch("a/ch0", &tile(3)) else {
            panic!("the watch tile stopped");
        };
        assert!(
            wait.iter().any(|t| Arc::ptr_eq(t, &watch)),
            "still waits for it"
        );
    }

    #[test]
    fn a_fetch_waits_for_the_watchs_stopped_tile_to_go() {
        let s = Streams::default();
        let watch = s.start_watch("a/ch0", || tile(1)).unwrap();
        watch.set_decoders_for_test(1);
        watch.stop();
        let Claim::Own { wait, .. } = s.claim_fetch("a/ch0", &tile(2)) else {
            panic!("the watch tile stopped");
        };
        assert_eq!(wait.len(), 1);
        assert!(Arc::ptr_eq(&wait[0], &watch));
    }
}
