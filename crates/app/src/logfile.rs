//! A log file next to the terminal output, and panics written into it.
//!
//! Started from the Dock, Finder or a shortcut there is no terminal, so without this a
//! panic leaves no trace. Each launch starts a fresh `nvrlink.log` and keeps the last one
//! as `nvrlink.prev.log` (the one that crashed, once the app has been opened again).

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Where logs go: `~/Library/Logs/nvrlink` (macOS), `%LOCALAPPDATA%\nvrlink\logs`
/// (Windows), `$XDG_STATE_HOME/nvrlink` or `~/.local/state/nvrlink` (elsewhere).
pub fn dir() -> Option<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Logs/nvrlink"))
    } else if cfg!(windows) {
        env("LOCALAPPDATA").map(|d| d.join("nvrlink").join("logs"))
    } else {
        env("XDG_STATE_HOME")
            .or_else(|| env("HOME").map(|h| h.join(".local/state")))
            .map(|d| d.join("nvrlink"))
    }
}

/// Copies everything to stderr and, if it opened, the log file.
struct Tee(Option<Arc<Mutex<File>>>);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write_all(buf);
        if let Some(f) = &self.0
            && let Ok(mut f) = f.lock()
        {
            let _ = f.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = &self.0
            && let Ok(mut f) = f.lock()
        {
            let _ = f.flush();
        }
        io::stderr().flush()
    }
}

fn open() -> Option<(PathBuf, File)> {
    let dir = dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("nvrlink.log");
    let _ = std::fs::rename(&path, dir.join("nvrlink.prev.log"));
    let file = File::create(&path).ok()?;
    Some((path, file))
}

/// Set up logging (`RUST_LOG` still wins) and the panic hook. Call once, first thing.
pub fn init() {
    let opened = open();
    let file = opened.as_ref().and_then(|(_, f)| f.try_clone().ok());
    #[cfg(unix)]
    trap_signals(file.as_ref());
    #[cfg(unix)]
    watch_signals();
    let file = file.map(|f| Arc::new(Mutex::new(f)));
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,nvrlink=info"),
    )
    .target(env_logger::Target::Pipe(Box::new(Tee(file.clone()))))
    .init();
    if let Some((path, _)) = &opened {
        log::info!(
            "nvrlink {} log: {}",
            env!("CARGO_PKG_VERSION"),
            path.display()
        );
    }

    // The default hook prints to stderr only. Add the thread, the place and a backtrace
    // to the file (always captured: a crash is rare and the trace is the whole point).
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(f) = &file {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("unnamed");
            let bt = std::backtrace::Backtrace::force_capture();
            if let Ok(mut f) = f.lock() {
                let _ = writeln!(f, "PANIC in thread '{name}': {info}\n{bt}");
                let _ = f.flush();
            }
        }
        default(info);
    }));
}

/// The log file's descriptor, for the signal handler (which may only call write(2)).
#[cfg(unix)]
static LOG_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Note who sent SIGTERM / SIGHUP / SIGINT (the sending process id) in the log, then
/// die of the signal as before. Only async-signal-safe calls in here.
#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    let pid = if info.is_null() {
        -1
    } else {
        // SAFETY: the kernel passes a valid siginfo with SA_SIGINFO.
        unsafe { (*info).si_pid() }
    };
    let mut buf = [0u8; 96];
    let mut n = 0;
    let mut put = |s: &[u8]| {
        for &b in s {
            if n < buf.len() {
                buf[n] = b;
                n += 1;
            }
        }
    };
    put(b"SIGNAL ");
    put(match sig {
        libc::SIGTERM => b"SIGTERM",
        libc::SIGHUP => b"SIGHUP",
        libc::SIGINT => b"SIGINT",
        _ => b"?",
    });
    put(b" from pid ");
    let mut digits = [0u8; 12];
    let mut d = 0;
    let mut v = pid.unsigned_abs();
    if pid < 0 {
        put(b"-");
    }
    loop {
        digits[d] = b'0' + (v % 10) as u8;
        d += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while d > 0 {
        d -= 1;
        put(&digits[d..d + 1]);
    }
    put(b"\n");
    // SAFETY: write(2), signal(2) and raise(3) are async-signal-safe.
    unsafe {
        let fd = LOG_FD.load(std::sync::atomic::Ordering::Relaxed);
        if fd >= 0 {
            libc::write(fd, buf.as_ptr().cast(), n);
        }
        libc::write(2, buf.as_ptr().cast(), n);
        // The watcher thread names the sender (not possible in here) and then exits.
        // A second signal, or a first one before the watcher runs, ends it at once.
        if SIGNALLED
            .compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
            || !WATCHING.load(Ordering::SeqCst)
        {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
        SENDER.store(pid, Ordering::SeqCst);
    }
}

#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
static SIGNALLED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(unix)]
static SENDER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(unix)]
static WATCHING: AtomicBool = AtomicBool::new(false);

/// The program a process runs, if it can still be found.
#[cfg(unix)]
fn program_of(pid: i32) -> String {
    std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()
        .map(|o| {
            let s = String::from_utf8_lossy(&o.stdout);
            s.trim().chars().take(300).collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(already gone)".to_owned())
}

/// Waits for a trapped signal, logs who sent it, and ends the process with it.
#[cfg(unix)]
fn watch_signals() {
    let started = std::thread::Builder::new()
        .name("signals".into())
        .spawn(|| {
            loop {
                let sig = SIGNALLED.load(Ordering::SeqCst);
                if sig != 0 {
                    // Let the handler store the sender.
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    let pid = SENDER.load(Ordering::SeqCst);
                    log::error!("signal {sig} from pid {pid}: {}", program_of(pid));
                    log::logger().flush();
                    // SAFETY: restoring the default action and re-raising.
                    unsafe {
                        libc::signal(sig, libc::SIG_DFL);
                        libc::raise(sig);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        })
        .is_ok();
    WATCHING.store(started, Ordering::SeqCst);
}

#[cfg(unix)]
fn trap_signals(file: Option<&File>) {
    use std::os::fd::AsRawFd;
    if let Some(f) = file {
        LOG_FD.store(f.as_raw_fd(), std::sync::atomic::Ordering::Relaxed);
    }
    for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        // SAFETY: a zeroed sigaction with a valid handler and SA_SIGINFO.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}
