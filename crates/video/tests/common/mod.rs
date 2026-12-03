//! Shared by the integration tests: what to do when this machine's FFmpeg can't run one.

use std::io::Write;

/// A test that can't run here (no `ffmpeg` CLI, encoder, muxer or demuxer). With
/// `NVRLINK_REQUIRE_FFMPEG=1` (CI's Linux job, which has all of them) it fails instead.
/// Otherwise it says so on the terminal: written straight to stderr, which the test
/// harness doesn't capture as it does `eprintln!`, so a skip never passes silently.
pub fn skip(why: &str) {
    if std::env::var_os("NVRLINK_REQUIRE_FFMPEG").is_some_and(|v| v == "1") {
        panic!("{why} (NVRLINK_REQUIRE_FFMPEG=1: this machine must run every FFmpeg test)");
    }
    let test = std::thread::current().name().unwrap_or("?").to_owned();
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
}
