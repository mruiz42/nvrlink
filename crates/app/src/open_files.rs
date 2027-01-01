//! How many files and sockets the app may have open.
//!
//! Every connection, video decoder and GPU buffer takes some. macOS gives an app started
//! from the Dock only 256, and past that every new connection fails with "too many open
//! files" (#26).

/// What to ask for. More than the app ever needs, and within macOS's own ceiling
/// (`OPEN_MAX`, 10240), which it doesn't report as the hard limit.
#[cfg(unix)]
const WANTED: libc::rlim_t = 10_240;

/// Raise this process's own limit as far as the system allows, up to [`WANTED`]. Other
/// programs are not affected.
#[cfg(unix)]
pub fn raise_limit() {
    let Some(mut limit) = limits() else { return };
    let before = limit.rlim_cur;
    let wanted = WANTED.min(limit.rlim_max);
    if before >= wanted {
        return;
    }
    limit.rlim_cur = wanted;
    // SAFETY: `limit` is a valid rlimit that outlives the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } == 0 {
        log::info!("open file limit raised from {before} to {wanted}");
    } else {
        log::warn!(
            "open file limit stays at {before}: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(unix)]
fn limits() -> Option<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit that outlives the call.
    (unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0).then_some(limit)
}

/// Windows has no such limit for sockets.
#[cfg(not(unix))]
pub fn raise_limit() {}

/// Log what is open when `e` says the limit was reached: the number tells a limit that is
/// too low from files that are never closed.
pub fn note_if_exhausted(e: &anyhow::Error) {
    #[cfg(unix)]
    if is_exhausted(e) {
        // Opening the directory needs a free slot itself, so this can fail too.
        let open = std::fs::read_dir("/dev/fd").map(|d| d.count());
        log::error!(
            "too many open files: {} open, limit {}",
            open.map_or("an unknown number".into(), |n| n.to_string()),
            limits().map_or(0, |l| l.rlim_cur)
        );
    }
    #[cfg(not(unix))]
    let _ = e;
}

#[cfg(unix)]
fn is_exhausted(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        let io = match c.downcast_ref::<bc::Error>() {
            Some(bc::Error::Io(io)) => Some(&**io),
            _ => c.downcast_ref::<std::io::Error>(),
        };
        io.and_then(std::io::Error::raw_os_error)
            .is_some_and(|code| code == libc::EMFILE || code == libc::ENFILE)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_limit_is_raised_and_never_lowered() {
        let before = limits().unwrap();
        raise_limit();
        let after = limits().unwrap();
        assert!(after.rlim_cur >= before.rlim_cur);
        assert!(after.rlim_cur >= WANTED.min(before.rlim_max));
        assert_eq!(after.rlim_max, before.rlim_max);
    }

    #[test]
    fn running_out_is_told_from_other_failures() {
        let os = |code| std::io::Error::from_raw_os_error(code);
        let e = anyhow::Error::from(bc::Error::from(os(libc::EMFILE))).context("could not connect");
        assert!(is_exhausted(&e));
        let e = anyhow::Error::from(bc::Error::from(os(libc::ECONNREFUSED)));
        assert!(!is_exhausted(&e));
    }
}
