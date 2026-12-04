//! The pinned list of supported models: names, sizes, input size and SHA-256.
//!
//! Only files whose hash is listed here are ever given to tract's parser, so a swapped or
//! corrupted download can't reach it. `ci/models.sha256` must stay equal to this table (a test
//! checks it).

/// Where the app downloads models from: a dedicated `models-v1` release, independent of the
/// app version. The files are byte-identical to YOLOX release 0.1.1rc0 (Apache-2.0).
pub const MODEL_BASE_URL: &str = "https://github.com/mruiz42/nvrlink/releases/download/models-v1";

/// One supported model file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelSpec {
    /// Stable id stored in settings (`"standard"`, `"accurate"`).
    pub id: &'static str,
    /// Name shown in the UI.
    pub label: &'static str,
    /// File name, both on the release and in the store directory.
    pub file: &'static str,
    /// Square network input size in pixels.
    pub input: u32,
    /// Exact file size in bytes.
    pub bytes: u64,
    /// Lower-case hex SHA-256 of the file.
    pub sha256: &'static str,
}

impl ModelSpec {
    /// Download URL for this model under [`MODEL_BASE_URL`].
    pub fn url(&self) -> String {
        format!("{MODEL_BASE_URL}/{}", self.file)
    }
}

/// Supported models. Index 0 is the default (Standard).
pub static MODELS: [ModelSpec; 2] = [
    ModelSpec {
        id: "standard",
        label: "Standard",
        file: "yolox_s.onnx",
        input: 640,
        bytes: 35_858_002,
        sha256: "c5c2d13e59ae883e6af3b45daea64af4833a4951c92d116ec270d9ddbe998063",
    },
    ModelSpec {
        id: "accurate",
        label: "Accurate",
        file: "yolox_m.onnx",
        input: 640,
        bytes: 101_259_744,
        sha256: "21ff6cfdeb53b013bac2249599e55f00bff3cfdfdab37ed7a4620818c1d15b3f",
    },
];

/// The model whose SHA-256 is `hash` (hex, any case), if it is a supported one.
pub fn identify(hash: &str) -> Option<&'static ModelSpec> {
    MODELS.iter().find(|m| m.sha256.eq_ignore_ascii_case(hash))
}

/// The model with settings id `id`.
pub fn find(id: &str) -> Option<&'static ModelSpec> {
    MODELS.iter().find(|m| m.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identify_matches_hash_in_any_case() {
        let m = &MODELS[1];
        assert_eq!(identify(m.sha256), Some(m));
        assert_eq!(identify(&m.sha256.to_uppercase()), Some(m));
        assert_eq!(identify("00"), None);
    }

    #[test]
    fn find_by_id() {
        assert_eq!(find("standard").map(|m| m.file), Some("yolox_s.onnx"));
        assert!(find("nano").is_none());
    }

    #[test]
    fn urls_sit_under_the_base() {
        assert_eq!(
            MODELS[0].url(),
            "https://github.com/mruiz42/nvrlink/releases/download/models-v1/yolox_s.onnx"
        );
    }

    #[test]
    fn hashes_are_64_lowercase_hex() {
        for m in &MODELS {
            assert_eq!(m.sha256.len(), 64);
            assert!(
                m.sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            );
        }
    }

    /// CI fetches models by `ci/models.sha256`; the app checks `MODELS`. They must agree.
    #[test]
    fn ci_hash_file_matches_catalog() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../ci/models.sha256");
        let text = std::fs::read_to_string(path).expect("ci/models.sha256");
        let mut lines: Vec<(&str, &str)> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.split_once("  ").expect("`<hash>  <file>` line"))
            .collect();
        let mut want: Vec<(&str, &str)> = MODELS.iter().map(|m| (m.sha256, m.file)).collect();
        lines.sort();
        want.sort();
        assert_eq!(lines, want);
    }
}
