//! What an export says of itself, signed (adr/0098): the hash of its file,
//! what it is of, what is missing from it, and what the clock did.
//!
//! The server signs through an [`Attestor`]; whoever is given the file checks
//! it with [`verify`], which needs no server.

use std::io::Read;

use async_trait::async_trait;
use aws_lc_rs::digest::{Context, SHA256};
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use falcon_core::{ClipRange, PortError, SignedManifest, Timelapse};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The form of [`Manifest`] this version writes and reads.
const FORMAT: &str = "falcon-export/1";
/// Footage this close together has no gap between: the timeline's tolerance.
const TOLERANCE: SignedDuration = SignedDuration::from_secs(1);

/// A stretch of time, `[from, to)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub from: Timestamp,
    pub to: Timestamp,
}

/// Add footage that begins no earlier than all before it.
pub(super) fn extend(footage: &mut Vec<Span>, next: Span) {
    match footage.last_mut() {
        Some(last) if next.from.duration_since(last.to) <= TOLERANCE && next.from >= last.from => {
            last.to = last.to.max(next.to);
        }
        _ => footage.push(next),
    }
}

/// What of `range` none of `footage` covers.
fn gaps(range: ClipRange, footage: &[Span]) -> Vec<Span> {
    let mut footage = footage.to_vec();
    footage.sort_by_key(|span| span.from);
    let mut gaps = Vec::new();
    let mut covered = range.from;
    let end = Span {
        from: range.to,
        to: range.to,
    };
    for span in footage.into_iter().chain([end]) {
        let next = span.from.min(range.to);
        if next.duration_since(covered) > TOLERANCE {
            gaps.push(Span {
                from: covered,
                to: next,
            });
        }
        covered = covered.max(span.to);
    }
    gaps
}

/// What the exporter knows of a finished file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub file: ManifestFile,
    pub range: ClipRange,
    pub timelapse: Option<Timelapse>,
    /// What the file holds, in its order.
    pub footage: Vec<Span>,
}

/// The file a manifest is of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub name: String,
    pub size_bytes: u64,
    /// In hexadecimal, as `sha256sum` prints it.
    pub sha256: String,
}

/// The camera an export is of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestCamera {
    pub id: Uuid,
    pub name: String,
}

/// A step of the server's clock, by which footage is stamped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockStep {
    pub at: Timestamp,
    pub detail: String,
}

/// How footage was sped up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpedUp {
    Speed(u32),
    DurationSeconds(u32),
}

/// What a server says of an export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub file: ManifestFile,
    pub camera: ManifestCamera,
    /// What was asked for.
    pub range: Span,
    pub timelapse: Option<SpedUp>,
    /// What the file holds. It is cut at keyframes, so it may begin before
    /// the range and end after it.
    pub footage: Vec<Span>,
    /// What of the range it does not hold.
    pub gaps: Vec<Span>,
    /// Steps of the server's clock known to have happened in the range.
    pub clock_steps: Vec<ClockStep>,
    pub falcon_version: String,
    pub exported_at: Timestamp,
}

impl Manifest {
    #[must_use]
    pub fn new(
        statement: Statement,
        camera_name: String,
        clock_steps: Vec<ClockStep>,
        falcon_version: String,
    ) -> Self {
        let Statement {
            file,
            range,
            timelapse,
            footage,
        } = statement;
        Self {
            format: FORMAT.to_owned(),
            file,
            camera: ManifestCamera {
                id: range.camera_id.as_uuid(),
                name: camera_name,
            },
            range: Span {
                from: range.from,
                to: range.to,
            },
            timelapse: timelapse.map(|timelapse| match timelapse {
                Timelapse::Speed(speed) => SpedUp::Speed(speed.get()),
                Timelapse::Seconds(seconds) => SpedUp::DurationSeconds(seconds.get()),
            }),
            gaps: gaps(range, &footage),
            footage,
            clock_steps,
            falcon_version,
            exported_at: Timestamp::now(),
        }
    }
}

/// Signs what a server says of its exports.
#[async_trait]
pub trait Attestor: Send + Sync + 'static {
    /// Sign `statement`, completed with what only the server knows.
    async fn attest(&self, statement: Statement) -> Result<SignedManifest, PortError>;
    /// The key its signatures are checked with, in Base64.
    async fn public_key(&self) -> Result<String, PortError>;
}

/// An Ed25519 key that signs manifests.
pub struct ManifestKey(Ed25519KeyPair);

impl std::fmt::Debug for ManifestKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ManifestKey").field(&self.public()).finish()
    }
}

impl ManifestKey {
    /// A new key, as PKCS#8.
    ///
    /// # Errors
    ///
    /// When the system gives no randomness.
    pub fn generate() -> Result<Vec<u8>, Unspecified> {
        Ok(Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())?
            .as_ref()
            .to_vec())
    }

    /// # Errors
    ///
    /// [`ManifestError::Key`] when `pkcs8` is no such key.
    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, ManifestError> {
        Ed25519KeyPair::from_pkcs8(pkcs8)
            .map(Self)
            .map_err(|_| ManifestError::Key)
    }

    /// The public half, in Base64.
    #[must_use]
    pub fn public(&self) -> String {
        BASE64.encode(self.0.public_key())
    }

    /// # Errors
    ///
    /// [`ManifestError::Format`] when `manifest` cannot be written as JSON.
    pub fn sign(&self, manifest: &Manifest) -> Result<SignedManifest, ManifestError> {
        let manifest =
            serde_json::to_string(manifest).map_err(|e| ManifestError::Format(e.to_string()))?;
        Ok(SignedManifest {
            signature: BASE64.encode(self.0.sign(manifest.as_bytes())),
            public_key: self.public(),
            manifest,
        })
    }
}

/// Why a file is not what a manifest says, or a manifest not to be believed.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("the key is not an Ed25519 key")]
    Key,
    #[error("the manifest is signed with another key, {0}")]
    OtherKey(String),
    #[error("the manifest was changed, or its signature was: they do not match")]
    Signature,
    #[error("the manifest cannot be read: {0}")]
    Format(String),
    #[error("the file is not the one exported: {0}")]
    File(String),
    #[error("reading the file")]
    Read(#[from] std::io::Error),
}

/// The hash of a file in the making.
pub(super) struct FileHash(Context);

impl FileHash {
    pub(super) fn new() -> Self {
        Self(Context::new(&SHA256))
    }

    pub(super) fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub(super) fn finish(self) -> String {
        use std::fmt::Write as _;
        let digest = self.0.finish();
        digest.as_ref().iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
    }
}

/// Check that `signed` was signed with the key whose public half is `key`,
/// and that `file` is the one it is of. Returns what it says.
///
/// # Errors
///
/// Which of the two is not so.
pub fn verify(
    mut file: impl Read,
    signed: &SignedManifest,
    key: &str,
) -> Result<Manifest, ManifestError> {
    let key = key.trim();
    let public = BASE64.decode(key).map_err(|_| ManifestError::Key)?;
    if public.len() != 32 {
        return Err(ManifestError::Key);
    }
    if signed.public_key != key {
        return Err(ManifestError::OtherKey(signed.public_key.clone()));
    }
    let signature = BASE64
        .decode(&signed.signature)
        .map_err(|_| ManifestError::Signature)?;
    UnparsedPublicKey::new(&ED25519, &public)
        .verify(signed.manifest.as_bytes(), &signature)
        .map_err(|_| ManifestError::Signature)?;

    let format = |e: serde_json::Error| ManifestError::Format(e.to_string());
    let value: serde_json::Value = serde_json::from_str(&signed.manifest).map_err(format)?;
    if value.get("format").and_then(|f| f.as_str()) != Some(FORMAT) {
        return Err(ManifestError::Format(
            "a newer version of Falcon wrote it".into(),
        ));
    }
    let manifest: Manifest = serde_json::from_value(value).map_err(format)?;

    let (mut hash, mut size) = (FileHash::new(), 0u64);
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        hash.update(buffer.get(..read).unwrap_or_default());
        size += read as u64;
    }
    if size != manifest.file.size_bytes {
        return Err(ManifestError::File(format!(
            "it has {size} bytes, not {}",
            manifest.file.size_bytes
        )));
    }
    let hash = hash.finish();
    if hash != manifest.file.sha256 {
        return Err(ManifestError::File(format!(
            "its SHA-256 is {hash}, not {}",
            manifest.file.sha256
        )));
    }
    Ok(manifest)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::CameraId;
    use proptest::prelude::*;

    use super::*;

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + second).unwrap()
    }

    fn span(from: i64, to: i64) -> Span {
        Span {
            from: at(from),
            to: at(to),
        }
    }

    fn range(from: i64, to: i64) -> ClipRange {
        ClipRange {
            camera_id: CameraId::new(),
            from: at(from),
            to: at(to),
        }
    }

    fn signed(file: &[u8]) -> (ManifestKey, SignedManifest) {
        let mut hash = FileHash::new();
        hash.update(file);
        let statement = Statement {
            file: ManifestFile {
                name: "a.mp4".into(),
                size_bytes: file.len() as u64,
                sha256: hash.finish(),
            },
            range: range(0, 60),
            timelapse: None,
            footage: vec![span(-1, 20), span(30, 61)],
        };
        let manifest = Manifest::new(statement, "Porch".into(), Vec::new(), "1.2.3".into());
        let key = ManifestKey::from_pkcs8(&ManifestKey::generate().unwrap()).unwrap();
        let signed = key.sign(&manifest).unwrap();
        (key, signed)
    }

    #[test]
    fn a_file_and_its_manifest_check_out() {
        let (key, signed) = signed(b"footage");
        let manifest = verify(&b"footage"[..], &signed, &key.public()).unwrap();
        // As `printf footage | sha256sum` says.
        let hash = "066d608d0c4d58f529cf925607900e9e0dd8f0da251e43028986149ce242d44b";
        assert_eq!(manifest.file.sha256, hash);
        assert_eq!(manifest.camera.name, "Porch");
        assert_eq!(manifest.gaps, [span(20, 30)]);
    }

    #[test]
    fn another_key_is_told_apart_from_a_change() {
        let (key, mut signed) = signed(b"footage");
        let (other, forged) = super::tests::signed(b"footage");
        let check =
            |signed: &SignedManifest, key: &str| verify(&b"footage"[..], signed, key).unwrap_err();
        assert!(matches!(
            check(&forged, &key.public()),
            ManifestError::OtherKey(_)
        ));
        // Whoever signs a change with a key of their own cannot hide it.
        let claimed = SignedManifest {
            public_key: key.public(),
            ..forged
        };
        assert!(matches!(
            check(&claimed, &key.public()),
            ManifestError::Signature
        ));
        assert!(matches!(check(&signed, "nonsense"), ManifestError::Key));
        signed.signature = other.sign_bytes(b"");
        assert!(matches!(
            check(&signed, &key.public()),
            ManifestError::Signature
        ));
    }

    impl ManifestKey {
        fn sign_bytes(&self, bytes: &[u8]) -> String {
            BASE64.encode(self.0.sign(bytes))
        }
    }

    #[test]
    fn a_later_format_is_named_as_such() {
        let (key, _) = signed(b"");
        let manifest = r#"{"format":"falcon-export/2"}"#.to_owned();
        let signed = SignedManifest {
            signature: key.sign_bytes(manifest.as_bytes()),
            public_key: key.public(),
            manifest,
        };
        let refused = verify(&b""[..], &signed, &key.public()).unwrap_err();
        assert!(refused.to_string().contains("newer version"), "{refused}");
    }

    #[test]
    fn gaps_are_what_the_footage_leaves_of_the_range() {
        for (footage, expected) in [
            (vec![], vec![span(0, 60)]),
            (vec![span(-5, 65)], vec![]),
            (vec![span(1, 59)], vec![]),
            (vec![span(5, 50)], vec![span(0, 5), span(50, 60)]),
            // Out of order, as after a step back, and overlapping.
            (
                vec![span(30, 60), span(0, 20), span(10, 15)],
                vec![span(20, 30)],
            ),
        ] {
            assert_eq!(gaps(range(0, 60), &footage), expected, "{footage:?}");
        }
    }

    #[test]
    fn footage_a_second_apart_is_one_stretch() {
        let mut footage = Vec::new();
        for next in [span(0, 2), span(2, 4), span(5, 6), span(8, 9), span(3, 4)] {
            extend(&mut footage, next);
        }
        assert_eq!(footage, [span(0, 6), span(8, 9), span(3, 4)]);
    }

    proptest! {
        /// Any byte of the file, the manifest or the signature.
        #[test]
        fn any_change_is_found(
            file in proptest::collection::vec(any::<u8>(), 1..200),
            which in 0usize..3,
            at in any::<proptest::sample::Index>(),
            flip in 1u8..128,
        ) {
            let (key, mut signed) = signed(&file);
            let mut changed = file.clone();
            match which {
                0 => changed[at.index(file.len())] ^= flip,
                1 => {
                    let mut bytes = signed.manifest.clone().into_bytes();
                    let at = at.index(bytes.len());
                    bytes[at] = bytes[at] % 128 ^ flip;
                    signed.manifest = String::from_utf8(bytes).unwrap();
                }
                _ => {
                    let mut raw = BASE64.decode(&signed.signature).unwrap();
                    let at = at.index(raw.len());
                    raw[at] ^= flip;
                    signed.signature = BASE64.encode(raw);
                }
            }
            prop_assert!(verify(&changed[..], &signed, &key.public()).is_err());
        }

        #[test]
        fn a_shorter_or_longer_file_is_found(
            file in proptest::collection::vec(any::<u8>(), 1..200),
        ) {
            let (key, signed) = signed(&file);
            let longer = [&file[..], &[0]].concat();
            prop_assert!(verify(&file[1..], &signed, &key.public()).is_err());
            prop_assert!(verify(&longer[..], &signed, &key.public()).is_err());
        }
    }
}
