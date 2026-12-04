//! Streaming SHA-256 of model files (100 MB for the Accurate model, so never read whole).

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::catalog::ModelSpec;

/// Why a model file failed its check.
#[derive(Debug)]
pub enum VerifyError {
    /// The file couldn't be opened or read.
    Io(io::Error),
    /// The size differs from the catalog (cheap check, done before hashing).
    WrongSize { expected: u64, actual: u64 },
    /// The content hash differs from the catalog.
    Mismatch { actual: String },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "can't read the model file: {e}"),
            Self::WrongSize { expected, actual } => {
                write!(f, "wrong file size ({actual} bytes, expected {expected})")
            }
            Self::Mismatch { .. } => write!(f, "checksum doesn't match"),
        }
    }
}

impl std::error::Error for VerifyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// A reader adapter that hashes everything read through it. Lets a download hash while it
/// streams to disk, with no second pass over the file.
pub struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> HashingReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    /// Lower-case hex SHA-256 of the bytes read so far.
    pub fn finish(self) -> String {
        hex(&self.hasher.finalize())
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

/// Reads `reader` to the end and returns its lower-case hex SHA-256.
///
/// # Errors
/// Any error from the reader.
pub fn sha256_reader(reader: impl Read) -> io::Result<String> {
    let mut r = HashingReader::new(reader);
    io::copy(&mut r, &mut io::sink())?;
    Ok(r.finish())
}

/// Checks that the file at `path` is exactly the model `spec` describes.
///
/// # Errors
/// [`VerifyError::Io`] on read failure, [`VerifyError::WrongSize`] or
/// [`VerifyError::Mismatch`] if the file isn't the pinned one.
pub fn verify(path: &Path, spec: &ModelSpec) -> Result<(), VerifyError> {
    let file = File::open(path).map_err(VerifyError::Io)?;
    let actual = file.metadata().map_err(VerifyError::Io)?.len();
    if actual != spec.bytes {
        return Err(VerifyError::WrongSize {
            expected: spec.bytes,
            actual,
        });
    }
    let actual = sha256_reader(file).map_err(VerifyError::Io)?;
    if actual.eq_ignore_ascii_case(spec.sha256) {
        Ok(())
    } else {
        Err(VerifyError::Mismatch { actual })
    }
}

fn hex(bytes: &[u8]) -> String {
    use fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn hashes_known_vector() {
        assert_eq!(sha256_reader(&b"abc"[..]).unwrap(), ABC);
    }

    #[test]
    fn hashing_reader_matches_after_partial_reads() {
        let mut r = HashingReader::new(&b"abc"[..]);
        let mut buf = [0u8; 1];
        while r.read(&mut buf).unwrap() > 0 {}
        assert_eq!(r.finish(), ABC);
    }

    fn spec(bytes: u64, sha256: &'static str) -> ModelSpec {
        ModelSpec {
            id: "t",
            label: "T",
            file: "t.onnx",
            input: 640,
            bytes,
            sha256,
        }
    }

    fn temp_file(name: &str, data: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("nvrlink-detect-{}-{name}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p
    }

    #[test]
    fn verify_accepts_exact_file_and_rejects_others() {
        let p = temp_file("verify", b"abc");
        assert!(verify(&p, &spec(3, ABC)).is_ok());
        assert!(matches!(
            verify(&p, &spec(4, ABC)),
            Err(VerifyError::WrongSize {
                expected: 4,
                actual: 3
            })
        ));
        let bad = "0".repeat(64);
        assert!(matches!(
            verify(&p, &spec(3, Box::leak(bad.into_boxed_str()))),
            Err(VerifyError::Mismatch { actual }) if actual == ABC
        ));
        std::fs::remove_file(&p).unwrap();
        assert!(matches!(verify(&p, &spec(3, ABC)), Err(VerifyError::Io(_))));
    }
}
