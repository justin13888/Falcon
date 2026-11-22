//! Model loading + SHA-256 integrity verification.
//!
//! At startup, [`ModelStore::ensure`] resolves the configured model path and
//! optionally verifies the file's SHA-256. If verification fails the server
//! refuses to start — better than running with corrupted or wrong weights.

use std::path::{Path, PathBuf};

use sha2::Digest as _;
use sha2::Sha256;
use tokio::io::AsyncReadExt as _;
use tracing::{info, instrument};

use crate::error::CvError;

#[derive(Debug, Clone)]
pub struct ModelHandle {
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug)]
pub struct ModelStore;

impl ModelStore {
    /// Ensure `path` exists and (if `expected_sha256` is provided) its
    /// SHA-256 matches. Returns a [`ModelHandle`] with the verified path.
    #[instrument(skip(expected_sha256), fields(path = %path.as_ref().display()))]
    pub async fn ensure(
        path: impl AsRef<Path>,
        expected_sha256: Option<&str>,
    ) -> Result<ModelHandle, CvError> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            return Err(CvError::ModelNotFound { path });
        }
        let mut file = tokio::fs::File::open(&path).await?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut size: u64 = 0;
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            #[allow(clippy::indexing_slicing)]
            hasher.update(&buf[..n]);
            size += n as u64;
        }
        let actual_hex = hex::encode(hasher.finalize());
        if let Some(expected) = expected_sha256 {
            let expected_lc = expected.to_ascii_lowercase();
            if expected_lc != actual_hex {
                return Err(CvError::IntegrityFailed {
                    path,
                    expected: expected_lc,
                    actual: actual_hex,
                });
            }
            info!(sha256 = %actual_hex, size, "model integrity verified");
        } else {
            info!(sha256 = %actual_hex, size, "model loaded (no integrity check configured)");
        }
        Ok(ModelHandle {
            path,
            size,
            sha256: actual_hex,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn write_tmp(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        f
    }

    #[tokio::test]
    async fn missing_model_returns_not_found() {
        let err = ModelStore::ensure("/nope/does-not-exist.onnx", None)
            .await
            .unwrap_err();
        assert!(matches!(err, CvError::ModelNotFound { .. }));
    }

    /// SHA-256 of `"hello falcon"`, computed with an independent tool
    /// (`printf 'hello falcon' | sha256sum`). Hard-coded so the test cannot
    /// pass by recomputing the expected value with the same (possibly
    /// misused) hasher as the code under test.
    const HELLO_FALCON_SHA256: &str =
        "1a2829dd80b1b245e78b65fb8abb1b4e1319495ab4c65fe58a3b9e68f352a7b8";

    #[tokio::test]
    async fn computes_sha256_and_size() {
        let f = write_tmp(b"hello falcon");
        let h = ModelStore::ensure(f.path(), None).await.unwrap();
        assert_eq!(h.size, 12);
        assert_eq!(h.sha256, HELLO_FALCON_SHA256);
    }

    #[tokio::test]
    async fn integrity_check_mismatch_errors() {
        let f = write_tmp(b"hello falcon");
        let err = ModelStore::ensure(f.path(), Some("00")).await.unwrap_err();
        assert!(matches!(err, CvError::IntegrityFailed { .. }));
    }

    #[tokio::test]
    async fn integrity_check_pass() {
        let f = write_tmp(b"hello falcon");
        ModelStore::ensure(f.path(), Some(HELLO_FALCON_SHA256))
            .await
            .unwrap();
    }
}
