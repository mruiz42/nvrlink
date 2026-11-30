//! Saved passwords, kept in the operating system's credential store: Keychain on macOS,
//! Credential Manager on Windows, Secret Service (GNOME Keyring / KWallet) on Linux.
//! nvrlink never writes a password to its own files.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A saved password is deleted when nvrlink hasn't signed in with it for this long.
pub const MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

const SERVICE: &str = "nvrlink";

fn account(user: &str, host: &str, port: u16) -> String {
    format!("{user}@{host}:{port}")
}

fn entry(user: &str, host: &str, port: u16) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, &account(user, host, port))
}

pub fn save(user: &str, host: &str, port: u16, password: &str) -> Result<(), String> {
    entry(user, host, port)
        .and_then(|e| e.set_password(password))
        .map_err(|e| e.to_string())
}

pub fn load(user: &str, host: &str, port: u16) -> Option<String> {
    match entry(user, host, port).and_then(|e| e.get_password()) {
        Ok(p) => Some(p),
        Err(keyring::Error::NoEntry) => None,
        Err(e) => {
            log::warn!("could not read the saved password: {e}");
            None
        }
    }
}

pub fn forget(user: &str, host: &str, port: u16) {
    match entry(user, host, port).and_then(|e| e.delete_credential()) {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(e) => log::warn!("could not delete the saved password: {e}"),
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// True when a password last used at `last_used` (unix seconds) has expired at `now`.
pub fn expired(last_used: u64, now: u64) -> bool {
    now.saturating_sub(last_used) > MAX_AGE.as_secs() || last_used > now + 24 * 60 * 60
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry() {
        let day = 24 * 60 * 60;
        let t = 1_800_000_000;
        assert!(!expired(t, t));
        assert!(!expired(t, t + 14 * day));
        assert!(expired(t, t + 14 * day + 1));
        // A timestamp far in the future (clock was wrong) is treated as expired.
        assert!(expired(t + 30 * day, t));
    }
}

#[cfg(test)]
mod keychain_tests {
    /// Touches the real OS keychain, so it only runs on request:
    /// `cargo test -p nvrlink -- --ignored keychain`
    #[test]
    #[ignore]
    fn keychain_round_trip() {
        let (u, h, p) = ("nvrlink-test", "192.0.2.99", 9000);
        super::save(u, h, p, "not-a-real-password").expect("save");
        assert_eq!(super::load(u, h, p).as_deref(), Some("not-a-real-password"));
        super::forget(u, h, p);
        assert_eq!(super::load(u, h, p), None);
    }
}
