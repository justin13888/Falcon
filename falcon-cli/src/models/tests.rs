#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::io::Write as _;
use std::path::Path;

use falcon_core::{DescriptionConfig, DetectionConfig, FaceConfig, PlateConfig, SearchConfig};
use proptest::prelude::*;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

/// `printf 'hello falcon' | sha256sum`, computed outside the code under
/// test so a misused hasher cannot agree with itself.
const HELLO: &[u8] = b"hello falcon";
const HELLO_SHA256: &str = "1a2829dd80b1b245e78b65fb8abb1b4e1319495ab4c65fe58a3b9e68f352a7b8";
const ZEROS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn file_url(path: &Path) -> String {
    Url::from_file_path(path).unwrap().to_string()
}

fn direct(name: &str, url: &str, bytes: &[u8]) -> PinnedModel {
    let digest = sha256(bytes);
    PinnedModel {
        name: name.to_owned(),
        file: format!("{name}.onnx"),
        sha256: digest.clone(),
        size: bytes.len() as u64,
        license: "test".to_owned(),
        bundled: true,
        description: "test".to_owned(),
        source: Source {
            url: url.to_owned(),
            sha256: digest,
            member: None,
            size: None,
        },
    }
}

fn zipped(name: &str, url: &str, archive: &[u8], member: &str, bytes: &[u8]) -> PinnedModel {
    PinnedModel {
        sha256: sha256(bytes),
        size: bytes.len() as u64,
        source: Source {
            url: url.to_owned(),
            sha256: sha256(archive),
            member: Some(member.to_owned()),
            size: Some(archive.len() as u64),
        },
        ..direct(name, url, bytes)
    }
}

/// A zip of `members`, each deflated or stored. CRCs are zero: the reader
/// does not check them, the digests do.
fn zip_of(members: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, bytes, deflate) in members {
        let data = if *deflate {
            let mut enc =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(bytes).unwrap();
            enc.finish().unwrap()
        } else {
            bytes.to_vec()
        };
        let method: u16 = if *deflate { 8 } else { 0 };
        let offset = out.len() as u32;
        let name = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&[20, 0, 0, 0]);
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&[0; 8]); // time, date, crc
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&[0; 8]);
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]); // extra, comment, disk, attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let central_at = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_at.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// --- the pinned manifest ---------------------------------------------------

#[test]
fn the_embedded_manifest_parses_and_bundles_the_detector() {
    let manifest = Manifest::parse(EMBEDDED_MANIFEST).unwrap();
    let bundled: Vec<&str> = manifest
        .select(&[], false)
        .unwrap()
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    assert_eq!(bundled, ["yolo11n"]);
}

/// Every default model path is a file the manifest installs into the
/// default `models/` directory, so a default install that ran `falcon
/// models fetch` (or the image) loads what was fetched.
#[test]
fn the_default_model_paths_are_pinned_files() {
    let manifest = Manifest::parse(EMBEDDED_MANIFEST).unwrap();
    let installed = |name: &str| {
        let model = manifest.models.iter().find(|m| m.name == name).unwrap();
        Path::new("models").join(&model.file)
    };
    let face = FaceConfig::default();
    assert_eq!(DetectionConfig::default().model_path, installed("yolo11n"));
    assert_eq!(face.detector_model_path, installed("scrfd-500m"));
    assert_eq!(face.embedder_model_path, installed("arcface-mbf"));
    let plates = PlateConfig::default();
    assert_eq!(plates.detector_model_path, installed("plate-detector"));
    assert_eq!(plates.reader_model_path, installed("plate-reader"));
    let search = SearchConfig::default();
    assert_eq!(search.image_model_path, installed("clip-image"));
    assert_eq!(search.text_model_path, installed("clip-text"));
    assert_eq!(search.vocabulary_path, installed("clip-vocabulary"));
    let descriptions = DescriptionConfig::default();
    assert_eq!(descriptions.vision_model_path, installed("smolvlm-vision"));
    assert_eq!(
        descriptions.embeddings_model_path,
        installed("smolvlm-embeddings")
    );
    assert_eq!(
        descriptions.decoder_model_path,
        installed("smolvlm-decoder")
    );
    assert_eq!(
        descriptions.vocabulary_path,
        installed("smolvlm-vocabulary")
    );
}

/// Only models whose license lets Falcon redistribute them are bundled, and
/// plates are only read, and events only searched and described, by such
/// models, though they are not bundled (adr/0080, adr/0081, adr/0083).
#[test]
fn only_agpl_compatible_models_are_bundled() {
    let manifest = Manifest::parse(EMBEDDED_MANIFEST).unwrap();
    for model in &manifest.models {
        let redistributable = ["AGPL-3.0", "Apache-2.0", "MIT"]
            .iter()
            .any(|l| model.license.starts_with(l));
        let opt_in = ["plate-", "clip-", "smolvlm-"]
            .iter()
            .any(|p| model.name.starts_with(p));
        assert!(
            redistributable || !(model.bundled || opt_in),
            "{}",
            model.name
        );
        assert!(!(opt_in && model.bundled), "{}", model.name);
    }
}

#[test]
fn selection_defaults_to_bundled_and_takes_names_or_all() {
    let manifest = Manifest::parse(EMBEDDED_MANIFEST).unwrap();
    let names = |v: Vec<&PinnedModel>| v.iter().map(|m| m.name.clone()).collect::<Vec<_>>();
    assert_eq!(
        names(manifest.select(&["arcface-mbf".into()], false).unwrap()),
        ["arcface-mbf"]
    );
    assert_eq!(
        manifest.select(&[], true).unwrap().len(),
        manifest.models.len()
    );
    let err = manifest.select(&["nope".into()], false).unwrap_err();
    assert!(err.to_string().contains("yolo11n"), "{err}");
}

fn manifest_with(file: &str, sha: &str, extra: &str) -> String {
    format!(
        "schema = 1\n[[models]]\nname = \"m\"\nfile = \"{file}\"\nsha256 = \"{sha}\"\n\
         size = 1\nlicense = \"l\"\nbundled = true\ndescription = \"d\"\n\
         source = {{ url = \"file:///m\", sha256 = \"{sha}\"{extra} }}\n"
    )
}

#[test]
fn the_manifest_parser_refuses_what_could_escape_or_mislead() {
    assert!(Manifest::parse(&manifest_with("m.onnx", HELLO_SHA256, "")).is_ok());
    for file in ["../m.onnx", "a/m.onnx", ".m.onnx", ""] {
        assert!(
            Manifest::parse(&manifest_with(file, HELLO_SHA256, "")).is_err(),
            "{file:?}"
        );
    }
    let upper = HELLO_SHA256.to_ascii_uppercase();
    assert!(Manifest::parse(&manifest_with("m.onnx", &upper, "")).is_err());
    assert!(Manifest::parse(&manifest_with("m.onnx", "abc", "")).is_err());
    assert!(Manifest::parse(&manifest_with("m.onnx", HELLO_SHA256, ", extra = 1")).is_err());
    let twice = format!(
        "{}{}",
        manifest_with("m.onnx", HELLO_SHA256, ""),
        manifest_with("n.onnx", HELLO_SHA256, "").replace("schema = 1\n", "")
    );
    assert!(Manifest::parse(&twice).is_err());
    let schema2 = manifest_with("m.onnx", HELLO_SHA256, "").replace("schema = 1", "schema = 2");
    assert!(Manifest::parse(&schema2).is_err());
}

/// A direct download's source digest is the model's own; a manifest that
/// says otherwise is ambiguous about what is checked.
#[test]
fn a_direct_source_must_carry_the_model_digest() {
    let text = manifest_with("m.onnx", HELLO_SHA256, "").replacen(
        &format!("sha256 = \"{HELLO_SHA256}\" }}"),
        &format!("sha256 = \"{ZEROS}\" }}"),
        1,
    );
    assert!(Manifest::parse(&text).is_err());
}

/// An archive source is capped by its own pinned size, so it must carry
/// one; a direct source is capped by the model's size, so a second size
/// there could only disagree with it.
#[test]
fn a_source_size_is_pinned_exactly_for_archives() {
    let archive = |extra: &str| manifest_with("m.onnx", HELLO_SHA256, extra);
    let pinned = Manifest::parse(&archive(", member = \"m\", size = 9")).unwrap();
    assert_eq!(pinned.models[0].source_size(), 9);
    assert!(Manifest::parse(&archive(", member = \"m\"")).is_err());
    assert!(Manifest::parse(&manifest_with("m.onnx", HELLO_SHA256, ", size = 1")).is_err());
    let direct = Manifest::parse(&manifest_with("m.onnx", HELLO_SHA256, "")).unwrap();
    assert_eq!(direct.models[0].source_size(), 1);
}

/// Every archive the embedded manifest names is pinned at one size, so the
/// models sharing it share one cap.
#[test]
fn the_embedded_archive_sources_are_pinned_at_their_size() {
    let manifest = Manifest::parse(EMBEDDED_MANIFEST).unwrap();
    let mut sizes = HashMap::new();
    for model in manifest.models.iter().filter(|m| m.source.member.is_some()) {
        let size = model.source.size.unwrap();
        assert_eq!(
            *sizes.entry(model.source.url.as_str()).or_insert(size),
            size,
            "{}",
            model.name
        );
    }
    assert_eq!(
        sizes.get(
            "https://github.com/deepinsight/insightface/releases/download/v0.7/buffalo_sc.zip"
        ),
        Some(&14_969_382)
    );
}

// --- fetch over file:// ----------------------------------------------------

#[tokio::test]
async fn a_verified_download_is_installed_and_a_rerun_downloads_nothing() {
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = src.path().join("m.onnx");
    std::fs::write(&source, HELLO).unwrap();
    let model = direct("m", &file_url(&source), HELLO);
    assert_eq!(model.sha256, HELLO_SHA256);

    let first = fetch(&[&model], dir.path()).await.unwrap();
    assert_eq!(first[0].outcome, Outcome::Installed);
    assert_eq!(std::fs::read(dir.path().join("m.onnx")).unwrap(), HELLO);
    assert_eq!(dir_entries(dir.path()), ["m.onnx"]);

    // The source is gone, so a rerun that tried to download would fail.
    std::fs::remove_file(&source).unwrap();
    let second = fetch(&[&model], dir.path()).await.unwrap();
    assert_eq!(second[0].outcome, Outcome::Verified);
    assert_eq!(dir_entries(dir.path()), ["m.onnx"]);
}

#[tokio::test]
async fn a_digest_mismatch_fails_and_leaves_no_file() {
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = src.path().join("m.onnx");
    std::fs::write(&source, b"hello falcoN").unwrap();
    let model = direct("m", &file_url(&source), HELLO);

    let err = fetch(&[&model], dir.path()).await.unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
    assert!(dir_entries(dir.path()).is_empty());
}

#[tokio::test]
async fn a_file_with_other_bytes_is_replaced_by_the_pinned_one() {
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = src.path().join("m.onnx");
    std::fs::write(&source, HELLO).unwrap();
    std::fs::write(dir.path().join("m.onnx"), b"stale weights").unwrap();
    let model = direct("m", &file_url(&source), HELLO);

    let report = fetch(&[&model], dir.path()).await.unwrap();
    assert_eq!(report[0].outcome, Outcome::Replaced);
    assert_eq!(std::fs::read(dir.path().join("m.onnx")).unwrap(), HELLO);
    assert_eq!(dir_entries(dir.path()), ["m.onnx"]);
}

/// A failed replacement keeps the file that was there: the staging file is
/// what is discarded, never the installed one.
#[tokio::test]
async fn a_failed_replacement_leaves_the_existing_file_alone() {
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = src.path().join("m.onnx");
    std::fs::write(&source, b"tampered").unwrap();
    std::fs::write(dir.path().join("m.onnx"), b"stale weights").unwrap();
    let model = direct("m", &file_url(&source), HELLO);

    assert!(fetch(&[&model], dir.path()).await.is_err());
    assert_eq!(
        std::fs::read(dir.path().join("m.onnx")).unwrap(),
        b"stale weights"
    );
    assert_eq!(dir_entries(dir.path()), ["m.onnx"]);
}

#[tokio::test]
async fn models_are_read_out_of_a_verified_archive_downloaded_once() {
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let deflated: Vec<u8> = (0..4096u32).flat_map(u32::to_le_bytes).collect();
    let archive = zip_of(&[("a.onnx", &deflated, true), ("b.onnx", HELLO, false)]);
    let source = src.path().join("pack.zip");
    std::fs::write(&source, &archive).unwrap();
    let url = file_url(&source);
    let a = zipped("a", &url, &archive, "a.onnx", &deflated);
    let b = zipped("b", &url, &archive, "b.onnx", HELLO);

    let reports = fetch(&[&a, &b], dir.path()).await.unwrap();
    assert!(reports.iter().all(|r| r.outcome == Outcome::Installed));
    assert_eq!(std::fs::read(dir.path().join("a.onnx")).unwrap(), deflated);
    assert_eq!(std::fs::read(dir.path().join("b.onnx")).unwrap(), HELLO);
}

#[tokio::test]
async fn an_archive_with_the_wrong_digest_is_never_opened() {
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = zip_of(&[("b.onnx", HELLO, false)]);
    let source = src.path().join("pack.zip");
    std::fs::write(&source, &archive).unwrap();
    let mut model = zipped("b", &file_url(&source), &archive, "b.onnx", HELLO);
    model.source.sha256 = ZEROS.to_owned();

    let err = fetch(&[&model], dir.path()).await.unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
    assert!(dir_entries(dir.path()).is_empty());
}

#[tokio::test]
async fn a_member_with_the_wrong_digest_leaves_no_file() {
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = zip_of(&[("b.onnx", b"hello falcoN", true)]);
    let source = src.path().join("pack.zip");
    std::fs::write(&source, &archive).unwrap();
    let mut model = zipped("b", &file_url(&source), &archive, "b.onnx", HELLO);
    model.sha256 = HELLO_SHA256.to_owned();

    assert!(fetch(&[&model], dir.path()).await.is_err());
    assert!(dir_entries(dir.path()).is_empty());
}

// --- fetch over HTTP -------------------------------------------------------

#[tokio::test]
async fn an_http_source_is_downloaded_and_verified() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/m.onnx"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(HELLO))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let model = direct("m", &format!("{}/m.onnx", server.uri()), HELLO);

    let report = fetch(&[&model], dir.path()).await.unwrap();
    assert_eq!(report[0].outcome, Outcome::Installed);
    assert_eq!(std::fs::read(dir.path().join("m.onnx")).unwrap(), HELLO);
}

#[tokio::test]
async fn an_http_error_installs_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404).set_body_bytes(HELLO))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let model = direct("m", &format!("{}/m.onnx", server.uri()), HELLO);

    assert!(fetch(&[&model], dir.path()).await.is_err());
    assert!(dir_entries(dir.path()).is_empty());
}

/// A body longer than the pin is cut off at the limit rather than read
/// whole, whatever the server claims.
#[tokio::test]
async fn an_http_body_over_the_pinned_size_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7u8; 4096]))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let model = direct("m", &format!("{}/m.onnx", server.uri()), HELLO);

    let err = fetch(&[&model], dir.path()).await.unwrap_err();
    assert!(format!("{err:#}").contains("limit"), "{err:#}");
    assert!(dir_entries(dir.path()).is_empty());
}

/// An archive body longer than its pinned source size is cut off there,
/// however large the endpoint makes it, rather than buffered until the
/// digest rejects it.
#[tokio::test]
async fn an_http_archive_over_its_pinned_size_is_refused() {
    let archive = zip_of(&[("b.onnx", HELLO, false)]);
    let mut padded = archive.clone();
    padded.extend_from_slice(&[0; 4096]);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(padded))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/pack.zip", server.uri());
    let model = zipped("b", &url, &archive, "b.onnx", HELLO);
    assert_eq!(model.source_size(), archive.len() as u64);

    let err = fetch(&[&model], dir.path()).await.unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("limit"), "{err}");
    assert!(!err.contains("SHA-256"), "{err}");
    assert!(dir_entries(dir.path()).is_empty());
}

/// The same cap holds for a `file://` archive, checked before it is read.
#[tokio::test]
async fn a_file_archive_over_its_pinned_size_is_refused() {
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = zip_of(&[("b.onnx", HELLO, false)]);
    let source = src.path().join("pack.zip");
    std::fs::write(&source, &archive).unwrap();
    let mut model = zipped("b", &file_url(&source), &archive, "b.onnx", HELLO);
    model.source.size = Some(archive.len() as u64 - 1);

    let err = format!("{:#}", fetch(&[&model], dir.path()).await.unwrap_err());
    assert!(err.contains("limit"), "{err}");
    assert!(dir_entries(dir.path()).is_empty());
}

#[tokio::test]
async fn an_unsupported_scheme_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let model = direct("m", "ftp://example.invalid/m.onnx", HELLO);
    let err = fetch(&[&model], dir.path()).await.unwrap_err();
    assert!(format!("{err:#}").contains("scheme"), "{err:#}");
}

// --- zip reader ------------------------------------------------------------

#[test]
fn zip_reports_a_missing_member() {
    let archive = zip_of(&[("a", HELLO, false)]);
    assert!(zip::extract(&archive, "b", 1024).is_err());
}

#[test]
fn zip_refuses_a_member_over_the_limit() {
    let archive = zip_of(&[("a", HELLO, true)]);
    assert!(zip::extract(&archive, "a", HELLO.len() as u64 - 1).is_err());
}

/// `archive` with the bytes at `field` of its first central directory entry
/// replaced by `value`.
fn patch_central(mut archive: Vec<u8>, field: usize, value: &[u8]) -> Vec<u8> {
    let eocd = archive.len() - 22;
    let central = u32::from_le_bytes(archive[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    archive[central + field..central + field + value.len()].copy_from_slice(value);
    archive
}

/// The error `extract` gives for `archive`, which must be one.
fn zip_error(archive: &[u8]) -> String {
    format!("{:#}", zip::extract(archive, "a", 1024).unwrap_err())
}

/// A member whose header understates its size is refused, not truncated.
#[test]
fn zip_refuses_a_member_larger_than_recorded() {
    let archive = patch_central(zip_of(&[("a", HELLO, true)]), 24, &3u32.to_le_bytes());
    assert!(zip::extract(&archive, "a", 1024).is_err());
}

/// The archive is untouched but for the refused field: the same archive
/// reads back, so each refusal is that field's and nothing else's.
#[test]
fn zip_refuses_an_encrypted_member() {
    let archive = zip_of(&[("a", HELLO, false)]);
    assert_eq!(zip::extract(&archive, "a", 1024).unwrap(), HELLO);
    let err = zip_error(&patch_central(archive, 8, &1u16.to_le_bytes()));
    assert!(err.contains("encrypted"), "{err}");
}

/// A `u32::MAX` compressed size, size, or local header offset is a Zip64
/// placeholder whose real value sits in an extra field this reader does not
/// parse; reading it as a 32-bit value would be wrong, so it is refused.
#[test]
fn zip_refuses_each_zip64_placeholder() {
    for field in [20, 24, 42] {
        let archive = patch_central(
            zip_of(&[("a", HELLO, false)]),
            field,
            &u32::MAX.to_le_bytes(),
        );
        let err = zip_error(&archive);
        assert!(err.contains("Zip64"), "field {field}: {err}");
    }
}

#[test]
fn zip_refuses_an_unsupported_compression_method() {
    // 12 is bzip2: a real method, but neither stored nor deflated.
    let archive = patch_central(zip_of(&[("a", HELLO, false)]), 10, &12u16.to_le_bytes());
    let err = zip_error(&archive);
    assert!(
        err.contains("compression method 12 is not supported"),
        "{err}"
    );
}

proptest! {
    /// Any member, stored or deflated, among others, reads back exactly.
    #[test]
    fn zip_round_trips_any_member(
        bytes in proptest::collection::vec(any::<u8>(), 0..2048),
        deflate in any::<bool>(),
    ) {
        let archive = zip_of(&[("x", b"other", false), ("m", &bytes, deflate)]);
        prop_assert_eq!(zip::extract(&archive, "m", 4096).unwrap(), bytes);
    }

    /// Arbitrary bytes never panic the reader.
    #[test]
    fn zip_never_panics_on_garbage(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let _ = zip::extract(&bytes, "m", 4096);
    }
}
