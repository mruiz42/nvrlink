//! The AI-label model files on disk: where they live, how they arrive and what state they are in.
//!
//! The detector's model (YOLOX, see `detect::MODELS`) is not shipped in the app. The user either
//! clicks Download, which fetches it from the project's `models-v1` release over HTTPS (the only
//! internet request nvrlink makes, and only on that click), or picks a file they got elsewhere.
//! Either way the bytes go to `<file>.part`, are hashed while they are written, and are renamed
//! into place only if size and SHA-256 equal the pinned values. Nothing unverified is ever
//! handed to tract's parser, and a failed or cancelled transfer leaves no `.part` behind.
//!
//! The pure core is [`store_from_reader`] (unit-tested with in-memory readers); the ureq
//! download and the file dialog are thin wrappers. [`ModelManager`] runs each job on its own
//! thread and reports through atomics and a channel that the UI polls once per frame, so there
//! is no lock and no shared mutable state.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use detect::{HashingReader, MODELS, ModelSpec, VerifyError};

/// Size of one read/write step. Small enough that Cancel is noticed quickly, large enough to
/// keep syscall overhead negligible on a 100 MB file.
const CHUNK: usize = 64 * 1024;

/// ureq timeouts from the plan: fail fast when the host is unreachable, and give up on a
/// stalled transfer (but not on a slow one: there is deliberately no overall limit).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Where the models are stored: `~/Library/Application Support/nvrlink/models` (macOS),
/// `%LOCALAPPDATA%\nvrlink\models` (Windows; local rather than roaming because of the size),
/// `$XDG_DATA_HOME/nvrlink/models` or `~/.local/share/nvrlink/models` (elsewhere).
pub fn store_dir() -> Option<PathBuf> {
    store_dir_from(|k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

fn store_dir_from(env: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support/nvrlink/models"))
    } else if cfg!(windows) {
        env("LOCALAPPDATA").map(|d| d.join("nvrlink").join("models"))
    } else {
        env("XDG_DATA_HOME")
            .or_else(|| env("HOME").map(|h| h.join(".local/share")))
            .map(|d| d.join("nvrlink").join("models"))
    }
}

/// Why a store, download or load failed. `Display` is the text shown in Settings.
#[derive(Debug)]
pub enum StoreError {
    /// The user pressed Cancel.
    Cancelled,
    /// A file operation failed (`what` says which).
    Io {
        what: &'static str,
        source: io::Error,
    },
    /// The source stopped or errored part way (network drop, unreadable file).
    Read(io::Error),
    /// The HTTP request failed (DNS, TLS, status, redirect).
    Network(String),
    /// The server announced a size other than the catalog's.
    WrongAnnouncedSize { expected: u64, announced: u64 },
    /// The data ended before the catalog's size.
    Truncated { expected: u64, actual: u64 },
    /// The data went past the catalog's size.
    TooLarge { expected: u64 },
    /// Size matched but the SHA-256 differs from the pinned one.
    Mismatch,
    /// A picked file that is none of the supported models.
    NotSupported,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "cancelled"),
            Self::Io { what, source } => write!(f, "can't {what}: {source}"),
            Self::Read(e) => write!(f, "reading the model failed: {e}"),
            Self::Network(m) => write!(f, "download failed: {m}"),
            Self::WrongAnnouncedSize {
                expected,
                announced,
            } => write!(
                f,
                "the server announced {announced} bytes, expected {expected}"
            ),
            Self::Truncated { expected, actual } => {
                write!(f, "the file is incomplete ({actual} of {expected} bytes)")
            }
            Self::TooLarge { expected } => {
                write!(f, "the file is larger than expected ({expected} bytes)")
            }
            Self::Mismatch => write!(f, "the file's checksum doesn't match"),
            Self::NotSupported => write!(
                f,
                "This isn't one of the supported model files (checksum doesn't match)"
            ),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::Read(source) => Some(source),
            _ => None,
        }
    }
}

fn io_err(what: &'static str) -> impl Fn(io::Error) -> StoreError {
    move |source| StoreError::Io { what, source }
}

/// Byte counters and the cancel flag shared between a job thread and the UI.
#[derive(Debug, Default)]
pub struct Progress {
    received: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
}

impl Progress {
    fn begin(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
        self.received.store(0, Ordering::Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// What the Settings page shows for one model size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelState {
    /// No file in the store.
    NotDownloaded,
    /// Startup check or file identification in progress.
    Checking,
    /// A download or a copy into the store is running.
    Downloading { received: u64, total: u64 },
    /// File present and verified; safe to hand to `Detector::load`.
    Ready,
    /// With a message for the user (download again, or load a file).
    Failed(String),
}

/// Copies `reader` to `writer` in chunks, counting into `progress`. Stops on cancel, and when
/// more than `limit` bytes arrive (a hostile or wrong server can't fill the disk).
fn copy_checked(
    reader: &mut impl Read,
    writer: &mut impl Write,
    progress: &Progress,
    limit: u64,
) -> Result<u64, StoreError> {
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        if progress.cancelled() {
            return Err(StoreError::Cancelled);
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(StoreError::Read(e)),
        };
        total += n as u64;
        if total > limit {
            return Err(StoreError::TooLarge { expected: limit });
        }
        writer
            .write_all(&buf[..n])
            .map_err(io_err("write the model file"))?;
        progress.received.store(total, Ordering::Relaxed);
    }
}

fn part_path(dir: &Path, spec: &ModelSpec) -> PathBuf {
    dir.join(format!("{}.part", spec.file))
}

/// Writes `reader` into `<dir>/<spec.file>` if, and only if, it is exactly the model `spec`
/// describes.
///
/// The data goes to `<file>.part` while it is hashed, is fsynced, and is renamed into place
/// last. On any error, including cancel, the `.part` is removed and no model file is created
/// or replaced.
///
/// # Errors
/// [`StoreError::Cancelled`], [`StoreError::Truncated`], [`StoreError::TooLarge`],
/// [`StoreError::Mismatch`], [`StoreError::Read`] or [`StoreError::Io`].
pub fn store_from_reader(
    reader: impl Read,
    spec: &ModelSpec,
    dir: &Path,
    progress: &Progress,
) -> Result<PathBuf, StoreError> {
    fs::create_dir_all(dir).map_err(io_err("create the model folder"))?;
    let part = part_path(dir, spec);
    let dest = dir.join(spec.file);
    progress.begin(spec.bytes);
    let result = write_verified(reader, spec, &part, progress)
        .and_then(|()| fs::rename(&part, &dest).map_err(io_err("save the model file")));
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result.map(|()| dest)
}

fn write_verified(
    reader: impl Read,
    spec: &ModelSpec,
    part: &Path,
    progress: &Progress,
) -> Result<(), StoreError> {
    let mut file = File::create(part).map_err(io_err("create the model file"))?;
    let mut hashing = HashingReader::new(reader);
    let actual = copy_checked(&mut hashing, &mut file, progress, spec.bytes)?;
    if actual != spec.bytes {
        return Err(StoreError::Truncated {
            expected: spec.bytes,
            actual,
        });
    }
    file.sync_all().map_err(io_err("write the model file"))?;
    if !hashing.finish().eq_ignore_ascii_case(spec.sha256) {
        return Err(StoreError::Mismatch);
    }
    // Last chance to honour Cancel before the file becomes visible.
    if progress.cancelled() {
        return Err(StoreError::Cancelled);
    }
    Ok(())
}

/// Hashes the file at `path` and returns the catalog model it is.
///
/// A size that no catalog entry has is rejected without reading the file, so picking a huge
/// unrelated file costs nothing.
///
/// # Errors
/// [`StoreError::NotSupported`] if it isn't a supported model, [`StoreError::Cancelled`],
/// [`StoreError::Read`] or [`StoreError::Io`].
fn identify_file(path: &Path, progress: &Progress) -> Result<&'static ModelSpec, StoreError> {
    let file = File::open(path).map_err(io_err("open the file"))?;
    let len = file.metadata().map_err(io_err("read the file"))?.len();
    if !MODELS.iter().any(|m| m.bytes == len) {
        return Err(StoreError::NotSupported);
    }
    progress.begin(len);
    let mut hashing = HashingReader::new(file);
    copy_checked(&mut hashing, &mut io::sink(), progress, len)?;
    detect::identify(&hashing.finish())
        .filter(|m| m.bytes == len)
        .ok_or(StoreError::NotSupported)
}

/// Identifies the picked file by its hash and copies it into the store.
///
/// Only a file whose SHA-256 is in the catalog is accepted; it is then stored through
/// [`store_from_reader`], which verifies it a second time while copying (so a file that changes
/// between the two passes is caught too).
///
/// # Errors
/// As [`identify_file`] and [`store_from_reader`].
pub fn load_from_file(
    path: &Path,
    dir: &Path,
    progress: &Progress,
) -> Result<&'static ModelSpec, StoreError> {
    let spec = identify_file(path, progress)?;
    let file = File::open(path).map_err(io_err("open the file"))?;
    store_from_reader(file, spec, dir, progress)?;
    Ok(spec)
}

/// Deletes the stored file (and any `.part`) for `spec`. A missing file is not an error.
///
/// # Errors
/// [`StoreError::Io`] if deletion fails for another reason.
pub fn remove(dir: &Path, spec: &ModelSpec) -> Result<(), StoreError> {
    for p in [dir.join(spec.file), part_path(dir, spec)] {
        match fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err("remove the model file")(e)),
        }
    }
    Ok(())
}

/// Startup check: deletes leftover `.part` files (from a crash or kill) and verifies each
/// stored model against the catalog. Hashing a stored file takes up to 0.4 s, so call this off
/// the UI thread. The result has one state per [`MODELS`] entry, in order.
pub fn check_store(dir: &Path) -> Vec<ModelState> {
    MODELS
        .iter()
        .map(|spec| {
            if let Err(e) = fs::remove_file(part_path(dir, spec))
                && e.kind() != io::ErrorKind::NotFound
            {
                log::warn!("can't remove the leftover {}.part: {e}", spec.file);
            }
            let path = dir.join(spec.file);
            if !path.exists() {
                return ModelState::NotDownloaded;
            }
            match detect::verify(&path, spec) {
                Ok(()) => ModelState::Ready,
                Err(VerifyError::Io(e)) => ModelState::Failed(format!("can't read the model: {e}")),
                Err(e) => ModelState::Failed(format!("the stored model is damaged ({e})")),
            }
        })
        .collect()
}

/// Rejects a response whose announced length isn't the catalog's. A missing header passes: the
/// byte count and hash checks in [`store_from_reader`] still apply.
fn check_content_length(announced: Option<u64>, spec: &ModelSpec) -> Result<(), StoreError> {
    match announced {
        Some(n) if n != spec.bytes => Err(StoreError::WrongAnnouncedSize {
            expected: spec.bytes,
            announced: n,
        }),
        _ => Ok(()),
    }
}

/// HTTP client for the one download: HTTPS only (redirects included, GitHub hands off to its
/// asset CDN), OS trust store, the proxy from the environment, and no identifying data beyond
/// the app name and version.
fn http_agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .https_only(true)
        .tls_config(tls)
        .user_agent(concat!("nvrlink/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_per_read(Some(IDLE_READ_TIMEOUT))
        .build()
        .into()
}

/// Downloads `spec` from the catalog URL into the store. Blocking: run it on a thread.
fn download(spec: &ModelSpec, dir: &Path, progress: &Progress) -> Result<PathBuf, StoreError> {
    let response = http_agent()
        .get(&spec.url())
        .call()
        .map_err(|e| StoreError::Network(e.to_string()))?;
    check_content_length(response.body().content_length(), spec)?;
    store_from_reader(response.into_body().into_reader(), spec, dir, progress)
}

/// Shows the native "open file" dialog for a model file. Blocking and modal: call it from the
/// UI thread (macOS requires that) and hand the path to [`ModelManager::start_load_file`].
/// `None` if the user cancelled.
pub fn pick_model_file() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("Load model file")
        .add_filter("ONNX model", &["onnx"])
        .pick_file()
}

/// Outcome of a background job, sent to [`ModelManager::poll`].
enum JobResult {
    Checked(Vec<ModelState>),
    Stored(&'static ModelSpec),
    Failed(StoreError),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Check,
    /// Index into [`MODELS`].
    Download(usize),
    LoadFile,
}

struct Job {
    kind: JobKind,
    progress: Arc<Progress>,
    rx: mpsc::Receiver<JobResult>,
}

/// Result of the latest "Load model file…".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadStatus {
    Idle,
    /// Hashing or copying the picked file.
    Working,
    /// Rejected or failed, with the text to show.
    Failed(String),
    /// The file was identified as this model and stored (its state is now Ready).
    Done(&'static ModelSpec),
}

/// Owner of the store's state. Lives in the app, is driven from the UI thread: call [`poll`]
/// once per frame (and keep repainting while [`busy`]), start jobs from button handlers.
///
/// At most one job runs at a time; that keeps two transfers from sharing a `.part` file and
/// matches the single progress line in Settings.
///
/// [`poll`]: ModelManager::poll
/// [`busy`]: ModelManager::busy
pub struct ModelManager {
    /// The store directory, or why there isn't one.
    dir: Result<PathBuf, String>,
    /// One per [`MODELS`] entry. Overridden by the running job while it runs.
    states: Vec<ModelState>,
    job: Option<Job>,
    load: LoadStatus,
}

impl ModelManager {
    /// A manager for the platform's store directory. All states start as `Checking`; call
    /// [`start_check`](Self::start_check) next.
    pub fn new() -> Self {
        Self::with_dir(store_dir().ok_or_else(|| "no home folder".to_owned()))
    }

    fn with_dir(dir: Result<PathBuf, String>) -> Self {
        let state = match &dir {
            Ok(_) => ModelState::Checking,
            Err(why) => ModelState::Failed(format!("Can't store the model: {why}")),
        };
        Self {
            states: vec![state; MODELS.len()],
            dir,
            job: None,
            load: LoadStatus::Idle,
        }
    }

    /// True while a job runs (the UI should keep repainting to show progress).
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    /// The state to show for `spec`; live byte counts while it downloads.
    pub fn state(&self, spec: &ModelSpec) -> ModelState {
        let Some(i) = index(spec) else {
            return ModelState::NotDownloaded;
        };
        match &self.job {
            Some(job) if job.kind == JobKind::Check => ModelState::Checking,
            Some(job) if job.kind == JobKind::Download(i) => ModelState::Downloading {
                received: job.progress.received.load(Ordering::Relaxed),
                total: job.progress.total.load(Ordering::Relaxed),
            },
            _ => self.states[i].clone(),
        }
    }

    /// Progress of a running "Load model file…": `(received, total)` bytes, if one runs.
    pub fn load_progress(&self) -> Option<(u64, u64)> {
        self.job
            .as_ref()
            .filter(|j| j.kind == JobKind::LoadFile)
            .map(|j| {
                (
                    j.progress.received.load(Ordering::Relaxed),
                    j.progress.total.load(Ordering::Relaxed),
                )
            })
    }

    /// Outcome of the latest "Load model file…".
    pub fn load_status(&self) -> &LoadStatus {
        &self.load
    }

    /// The verified model file for `spec`, if it is Ready. This is the only path that may go to
    /// `Detector::load`.
    pub fn ready_path(&self, spec: &ModelSpec) -> Option<PathBuf> {
        let i = index(spec)?;
        // Only a job that may rewrite this file takes it away: a download of another model
        // must not stop a detector that is running. A check or a file load (target unknown
        // until hashed) could replace any model.
        let touches = self.job.as_ref().is_some_and(|j| match j.kind {
            JobKind::Download(d) => d == i,
            JobKind::Check | JobKind::LoadFile => true,
        });
        match (&self.dir, &self.states[i]) {
            (Ok(dir), ModelState::Ready) if !touches => Some(dir.join(spec.file)),
            _ => None,
        }
    }

    /// Verifies what is in the store and deletes leftover `.part` files, on a thread.
    pub fn start_check(&mut self) -> Result<(), String> {
        let dir = self.job_dir()?;
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(Progress::default());
        spawn("model-check", tx, move || {
            JobResult::Checked(check_store(&dir))
        })?;
        self.job = Some(Job {
            kind: JobKind::Check,
            progress,
            rx,
        });
        Ok(())
    }

    /// Starts downloading `spec` from the catalog URL. The caller must only call this from a
    /// user click: it is the app's only internet request.
    pub fn start_download(&mut self, spec: &'static ModelSpec) -> Result<(), String> {
        let i = index(spec).ok_or("not a supported model")?;
        let dir = self.job_dir()?;
        let progress = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let p = Arc::clone(&progress);
        spawn("model-download", tx, move || {
            match download(spec, &dir, &p) {
                Ok(_) => JobResult::Stored(spec),
                Err(e) => JobResult::Failed(e),
            }
        })?;
        self.job = Some(Job {
            kind: JobKind::Download(i),
            progress,
            rx,
        });
        Ok(())
    }

    /// Hashes the picked file on a thread and, if it is a supported model, copies it into the
    /// store. Anything else ends in [`LoadStatus::Failed`].
    pub fn start_load_file(&mut self, path: PathBuf) -> Result<(), String> {
        let dir = self.job_dir()?;
        let progress = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let p = Arc::clone(&progress);
        spawn("model-load", tx, move || {
            match load_from_file(&path, &dir, &p) {
                Ok(spec) => JobResult::Stored(spec),
                Err(e) => JobResult::Failed(e),
            }
        })?;
        self.load = LoadStatus::Working;
        self.job = Some(Job {
            kind: JobKind::LoadFile,
            progress,
            rx,
        });
        Ok(())
    }

    /// Asks the running download or file load to stop. It ends within one chunk, or when the
    /// network read times out (30 s at worst), and leaves no `.part`.
    pub fn cancel(&self) {
        if let Some(job) = &self.job {
            job.progress.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Deletes `spec`'s stored file.
    ///
    /// # Errors
    /// While a job runs, or if the file can't be deleted (the state is then unchanged).
    pub fn remove(&mut self, spec: &ModelSpec) -> Result<(), String> {
        let i = index(spec).ok_or("not a supported model")?;
        let dir = self.job_dir()?;
        remove(&dir, spec).map_err(|e| e.to_string())?;
        self.states[i] = ModelState::NotDownloaded;
        Ok(())
    }

    /// Collects a finished job's result. Cheap; call every frame.
    pub fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        let result = match job.rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => JobResult::Failed(StoreError::Network(
                "the worker stopped unexpectedly".into(),
            )),
        };
        let kind = job.kind;
        self.job = None;
        self.apply(kind, result);
    }

    fn apply(&mut self, kind: JobKind, result: JobResult) {
        match (kind, result) {
            (_, JobResult::Checked(states)) => self.states = states,
            (JobKind::LoadFile, JobResult::Stored(spec)) => {
                self.set_state(spec, ModelState::Ready);
                self.load = LoadStatus::Done(spec);
            }
            (_, JobResult::Stored(spec)) => self.set_state(spec, ModelState::Ready),
            (JobKind::LoadFile, JobResult::Failed(e)) => {
                self.load = match e {
                    StoreError::Cancelled => LoadStatus::Idle,
                    e => LoadStatus::Failed(e.to_string()),
                };
            }
            (JobKind::Download(i), JobResult::Failed(e)) => {
                self.states[i] = match e {
                    StoreError::Cancelled => ModelState::NotDownloaded,
                    e => ModelState::Failed(e.to_string()),
                };
            }
            // A failed check can't happen (check_store has no error path).
            (JobKind::Check, JobResult::Failed(_)) => {}
        }
    }

    fn set_state(&mut self, spec: &ModelSpec, state: ModelState) {
        if let Some(i) = index(spec) {
            self.states[i] = state;
        }
    }

    /// The store directory, if no job is running.
    fn job_dir(&self) -> Result<PathBuf, String> {
        if self.job.is_some() {
            return Err("another model job is still running".into());
        }
        self.dir
            .clone()
            .map_err(|why| format!("Can't store the model: {why}"))
    }
}

fn index(spec: &ModelSpec) -> Option<usize> {
    MODELS.iter().position(|m| m.id == spec.id)
}

/// Runs `work` on a named thread and sends its result to `tx`.
fn spawn(
    name: &str,
    tx: mpsc::Sender<JobResult>,
    work: impl FnOnce() -> JobResult + Send + 'static,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            // The receiver is gone only if the app is closing.
            let _ = tx.send(work());
        })
        .map(drop)
        .map_err(|e| format!("can't start a background task: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A throwaway directory removed on drop. Unique per test so parallel tests don't collide.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "nvrlink-model-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A test-only spec for `data` (the catalog's real files are 36 MB and up).
    fn spec_for(data: &[u8]) -> ModelSpec {
        let hash = detect::sha256_reader(data).unwrap();
        ModelSpec {
            id: "test",
            label: "Test",
            file: "test.onnx",
            input: 640,
            bytes: data.len() as u64,
            sha256: Box::leak(hash.into_boxed_str()),
        }
    }

    const DATA: &[u8] = b"pretend this is a model file";

    fn files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn good_data_becomes_the_model_file() {
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        let p = Progress::default();
        let path = store_from_reader(DATA, &spec, &dir.0, &p).unwrap();
        assert_eq!(path, dir.0.join("test.onnx"));
        assert_eq!(fs::read(&path).unwrap(), DATA);
        assert_eq!(files(&dir.0), ["test.onnx"]);
        assert_eq!(p.received.load(Ordering::Relaxed), DATA.len() as u64);
        assert!(detect::verify(&path, &spec).is_ok());
    }

    #[test]
    fn wrong_bytes_fail_and_leave_nothing() {
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        let mut bad = DATA.to_vec();
        bad[3] ^= 1;
        let err = store_from_reader(&bad[..], &spec, &dir.0, &Progress::default()).unwrap_err();
        assert!(matches!(err, StoreError::Mismatch), "{err}");
        assert!(files(&dir.0).is_empty());
    }

    #[test]
    fn a_mismatch_does_not_replace_an_existing_good_file() {
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        store_from_reader(DATA, &spec, &dir.0, &Progress::default()).unwrap();
        let mut bad = DATA.to_vec();
        bad[0] ^= 1;
        assert!(store_from_reader(&bad[..], &spec, &dir.0, &Progress::default()).is_err());
        assert_eq!(fs::read(dir.0.join("test.onnx")).unwrap(), DATA);
        assert_eq!(files(&dir.0), ["test.onnx"]);
    }

    #[test]
    fn truncated_data_fails() {
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        let err = store_from_reader(&DATA[..10], &spec, &dir.0, &Progress::default()).unwrap_err();
        assert!(
            matches!(err, StoreError::Truncated { expected, actual } if expected == DATA.len() as u64 && actual == 10),
            "{err}"
        );
        assert!(files(&dir.0).is_empty());
    }

    #[test]
    fn oversized_data_fails() {
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        let mut long = DATA.to_vec();
        long.extend_from_slice(b"extra");
        let err = store_from_reader(&long[..], &spec, &dir.0, &Progress::default()).unwrap_err();
        assert!(matches!(err, StoreError::TooLarge { .. }), "{err}");
        assert!(files(&dir.0).is_empty());
    }

    /// A reader that fails after some bytes, like a dropped connection.
    struct Flaky(usize);

    impl Read for Flaky {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset"));
            }
            let n = self.0.min(buf.len()).min(4);
            buf[..n].fill(7);
            self.0 -= n;
            Ok(n)
        }
    }

    #[test]
    fn a_read_error_fails_and_cleans_the_part() {
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        let err = store_from_reader(Flaky(8), &spec, &dir.0, &Progress::default()).unwrap_err();
        assert!(matches!(err, StoreError::Read(_)), "{err}");
        assert!(files(&dir.0).is_empty());
    }

    #[test]
    fn cancelled_leaves_no_part() {
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        let p = Progress::default();
        p.cancel.store(true, Ordering::Relaxed);
        let err = store_from_reader(DATA, &spec, &dir.0, &p).unwrap_err();
        assert!(matches!(err, StoreError::Cancelled), "{err}");
        assert!(files(&dir.0).is_empty());
    }

    #[test]
    fn cancel_during_the_copy_is_noticed() {
        /// Cancels after the first chunk has been handed out.
        struct CancelAfterFirst<'a>(&'a Progress, bool);
        impl Read for CancelAfterFirst<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.1 {
                    self.0.cancel.store(true, Ordering::Relaxed);
                }
                self.1 = true;
                buf[0] = 1;
                Ok(1)
            }
        }
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        let p = Progress::default();
        let err = store_from_reader(CancelAfterFirst(&p, false), &spec, &dir.0, &p).unwrap_err();
        assert!(matches!(err, StoreError::Cancelled), "{err}");
        assert!(files(&dir.0).is_empty());
    }

    #[test]
    fn startup_check_removes_leftover_parts_of_catalog_files_only() {
        let dir = TempDir::new();
        let s = &MODELS[0];
        fs::write(dir.0.join(format!("{}.part", s.file)), b"half").unwrap();
        fs::write(dir.0.join("notes.part"), b"mine").unwrap();
        let states = check_store(&dir.0);
        assert_eq!(states, vec![ModelState::NotDownloaded; MODELS.len()]);
        assert_eq!(files(&dir.0), ["notes.part"]);
    }

    #[test]
    fn startup_check_flags_a_damaged_file() {
        let dir = TempDir::new();
        fs::write(dir.0.join(MODELS[1].file), b"not a model").unwrap();
        let states = check_store(&dir.0);
        assert_eq!(states[0], ModelState::NotDownloaded);
        assert!(matches!(&states[1], ModelState::Failed(m) if m.contains("damaged")));
    }

    #[test]
    fn remove_deletes_file_and_part_and_tolerates_absence() {
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        fs::write(dir.0.join("test.onnx"), DATA).unwrap();
        fs::write(dir.0.join("test.onnx.part"), b"x").unwrap();
        remove(&dir.0, &spec).unwrap();
        assert!(files(&dir.0).is_empty());
        remove(&dir.0, &spec).unwrap();
    }

    #[test]
    fn load_from_file_rejects_files_that_are_not_catalog_models() {
        let dir = TempDir::new();
        let src = dir.0.join("picked.onnx");
        fs::write(&src, DATA).unwrap();
        let store = dir.0.join("store");
        let err = load_from_file(&src, &store, &Progress::default()).unwrap_err();
        assert!(matches!(err, StoreError::NotSupported), "{err}");
        assert!(!store.exists(), "nothing is created for a rejected file");
    }

    #[test]
    fn a_catalog_sized_file_with_the_wrong_hash_is_rejected() {
        let dir = TempDir::new();
        let src = dir.0.join("picked.onnx");
        // Sparse file of exactly the Standard model's size, but all zeroes.
        let f = File::create(&src).unwrap();
        f.set_len(MODELS[0].bytes).unwrap();
        let err = identify_file(&src, &Progress::default()).unwrap_err();
        assert!(matches!(err, StoreError::NotSupported), "{err}");
    }

    #[test]
    fn identify_file_and_copy_use_the_hash_not_the_name() {
        // Exercise the same two steps load_from_file runs, with a test spec standing in for the
        // 36 MB catalog file.
        let dir = TempDir::new();
        let spec = spec_for(DATA);
        let src = dir.0.join("whatever-name.bin");
        fs::write(&src, DATA).unwrap();
        let hash = detect::sha256_reader(File::open(&src).unwrap()).unwrap();
        assert_eq!(hash, spec.sha256);
        let store = dir.0.join("store");
        store_from_reader(
            File::open(&src).unwrap(),
            &spec,
            &store,
            &Progress::default(),
        )
        .unwrap();
        assert_eq!(fs::read(store.join("test.onnx")).unwrap(), DATA);
    }

    #[test]
    fn content_length_must_match_when_present() {
        let spec = spec_for(DATA);
        assert!(check_content_length(Some(DATA.len() as u64), &spec).is_ok());
        assert!(check_content_length(None, &spec).is_ok());
        assert!(matches!(
            check_content_length(Some(1), &spec),
            Err(StoreError::WrongAnnouncedSize { .. })
        ));
    }

    #[test]
    fn store_dir_is_under_the_per_user_data_folder() {
        let env = |k: &str| match k {
            "HOME" => Some(PathBuf::from("/home/u")),
            "XDG_DATA_HOME" => Some(PathBuf::from("/xdg")),
            "LOCALAPPDATA" => Some(PathBuf::from("/local")),
            _ => None,
        };
        let d = store_dir_from(env).unwrap();
        assert!(d.ends_with("nvrlink/models"), "{d:?}");
        assert!(store_dir_from(|_| None).is_none());
    }

    #[test]
    fn http_agent_builds_without_touching_the_network() {
        let _ = http_agent();
    }

    #[test]
    fn manager_without_a_store_dir_reports_why() {
        let mut m = ModelManager::with_dir(Err("no home folder".into()));
        assert!(
            matches!(m.state(&MODELS[0]), ModelState::Failed(s) if s.starts_with("Can't store"))
        );
        assert!(m.start_download(&MODELS[0]).is_err());
        assert!(!m.busy());
    }

    #[test]
    fn manager_check_then_load_file_rejects_junk_and_stays_usable() {
        let dir = TempDir::new();
        let store = dir.0.join("store");
        let mut m = ModelManager::with_dir(Ok(store.clone()));
        assert_eq!(m.state(&MODELS[0]), ModelState::Checking);
        m.start_check().unwrap();
        assert!(m.start_check().is_err(), "one job at a time");
        wait(&mut m);
        assert_eq!(m.state(&MODELS[0]), ModelState::NotDownloaded);

        let junk = dir.0.join("junk.onnx");
        fs::write(&junk, DATA).unwrap();
        m.start_load_file(junk).unwrap();
        wait(&mut m);
        assert!(matches!(m.load_status(), LoadStatus::Failed(s) if s.contains("supported")));
        assert_eq!(m.state(&MODELS[0]), ModelState::NotDownloaded);
        assert!(m.ready_path(&MODELS[0]).is_none());
    }

    #[test]
    fn manager_applies_job_results() {
        let mut m = ModelManager::with_dir(Ok(PathBuf::from("/nonexistent")));
        m.apply(
            JobKind::Download(0),
            JobResult::Failed(StoreError::Mismatch),
        );
        assert!(matches!(m.state(&MODELS[0]), ModelState::Failed(_)));
        m.apply(
            JobKind::Download(0),
            JobResult::Failed(StoreError::Cancelled),
        );
        assert_eq!(m.state(&MODELS[0]), ModelState::NotDownloaded);
        m.apply(JobKind::LoadFile, JobResult::Stored(&MODELS[1]));
        assert_eq!(m.state(&MODELS[1]), ModelState::Ready);
        assert_eq!(
            m.ready_path(&MODELS[1]),
            Some(PathBuf::from("/nonexistent/yolox_m.onnx"))
        );
        assert_eq!(m.load_status(), &LoadStatus::Done(&MODELS[1]));
    }

    #[test]
    fn a_download_of_another_model_keeps_the_ready_one() {
        let mut m = ModelManager::with_dir(Ok(PathBuf::from("/nonexistent")));
        m.apply(JobKind::LoadFile, JobResult::Stored(&MODELS[1]));
        let job = |kind| Job {
            kind,
            progress: Arc::new(Progress::default()),
            rx: mpsc::channel().1,
        };
        m.job = Some(job(JobKind::Download(0)));
        assert!(m.ready_path(&MODELS[1]).is_some(), "unrelated download");
        m.job = Some(job(JobKind::Download(1)));
        assert!(m.ready_path(&MODELS[1]).is_none(), "its own download");
        m.job = Some(job(JobKind::LoadFile));
        assert!(m.ready_path(&MODELS[1]).is_none(), "a load may replace it");
    }

    /// Polls until the running job finishes (the jobs here take milliseconds).
    fn wait(m: &mut ModelManager) {
        for _ in 0..500 {
            m.poll();
            if !m.busy() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("job did not finish");
    }
}
