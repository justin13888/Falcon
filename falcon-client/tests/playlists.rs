//! HLS playlists stay out of the generated client, and nothing else does
//! (adr/0057).
//!
//! `falcon-api/openapi.json` need not declare a playlist for these to prove
//! anything: `fixtures/playlists.openapi.json` declares the three Falcon
//! serves, and one media segment that must survive.

#![allow(clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use spargen::{CargoIntegration, Code, DateTimeBackend, OmitRule, Report, Spec};

#[path = "../playlists.rs"]
mod playlists;

const PLAYLIST_MEDIA_TYPE: &str = "application/vnd.apple.mpegurl";

fn read(path: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    serde_json::from_str(&std::fs::read_to_string(path).expect("document is readable"))
        .expect("document is JSON")
}

fn committed() -> Value {
    read("../falcon-api/openapi.json")
}

fn fixture() -> Value {
    read("tests/fixtures/playlists.openapi.json")
}

/// The paths a playlist is served from: by name, or by the media type any
/// response declares. The second reading does not depend on how
/// `playlists::omit` finds them.
fn playlist_paths(document: &Value) -> BTreeSet<String> {
    document["paths"]
        .as_object()
        .expect("the document has paths")
        .iter()
        .filter(|(path, item)| {
            path.ends_with(".m3u8") || item.to_string().contains(PLAYLIST_MEDIA_TYPE)
        })
        .map(|(path, _)| path.clone())
        .collect()
}

/// The paths the build's rules omit from `document`.
fn omitted_paths(document: &Value) -> BTreeSet<String> {
    playlists::omit(Spec::new("unread.json"), document)
        .omissions()
        .rules
        .iter()
        .map(|rule| match rule {
            OmitRule::Path { path } => path.to_string(),
            other => unreachable!("only whole paths are omitted, got {other:?}"),
        })
        .collect()
}

/// Generates from `document`, as `build.rs` does when `omit` is set, and
/// returns the report and where the module was written.
fn generate(name: &str, document: &Value, omit: bool) -> (Report, PathBuf) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    // A module left by an earlier run would read as this run's output.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    let input = dir.join("openapi.json");
    let output = dir.join("client.rs");
    std::fs::write(&input, document.to_string()).expect("scratch document");

    let mut spec = Spec::new(input.to_str().expect("UTF-8 path").to_owned())
        .with_datetime(DateTimeBackend::Jiff);
    if omit {
        spec = playlists::omit(spec, document);
    }
    let build = spec
        .build(output.to_str().expect("UTF-8 path").to_owned())
        .with_cargo(CargoIntegration::Off);
    (spargen::generate(&build), output)
}

/// The path keys the diagnostics with `code` point into.
fn paths_reported(report: &Report, code: Code) -> BTreeSet<String> {
    report
        .diagnostics()
        .iter()
        .filter(|diagnostic| diagnostic.code == code)
        .map(|diagnostic| {
            let mut tokens = diagnostic.pointer.as_str().split('/').skip(1);
            assert_eq!(tokens.next(), Some("paths"), "{diagnostic}");
            let key = tokens.next().expect("a path key");
            key.replace("~1", "/").replace("~0", "~")
        })
        .collect()
}

/// The generated module without its provenance header, which names the input.
fn code(output: &Path) -> String {
    std::fs::read_to_string(output)
        .expect("a module was generated")
        .lines()
        .filter(|line| !line.starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_playlist_in_the_committed_document_is_omitted_and_nothing_else() {
    let document = committed();
    assert_eq!(omitted_paths(&document), playlist_paths(&document));
}

#[test]
fn every_playlist_in_the_fixture_is_omitted_and_nothing_else() {
    let expected = [
        "/streams/{camera_id}/master.m3u8",
        "/streams/{camera_id}/playlist.m3u8",
        "/streams/{camera_id}/vod.m3u8",
    ]
    .map(String::from)
    .into();
    let document = fixture();
    assert_eq!(playlist_paths(&document), expected);
    assert_eq!(omitted_paths(&document), expected);
}

/// The reason for the omission. When spargen accepts playlists this fails,
/// and adr/0057 is due for review.
#[test]
fn a_playlist_that_is_not_omitted_is_rejected() {
    let document = fixture();
    let (report, _) = generate("not-omitted", &document, false);
    assert!(!report.succeeded());
    assert_eq!(
        paths_reported(&report, Code::UnsupportedMediaType),
        playlist_paths(&document)
    );
}

#[test]
fn only_the_playlists_are_missing_from_the_generated_client() {
    let document = fixture();
    let (report, output) = generate("omitted", &document, true);
    report.expect_success();
    assert_eq!(
        paths_reported(&report, Code::OmittedConstruct),
        playlist_paths(&document)
    );
    let code = code(&output);
    assert!(code.contains("fn hls_init"), "media segments are kept");
    for playlist in ["hls_master", "hls_playlist", "hls_vod"] {
        assert!(!code.contains(playlist), "{playlist} was generated");
    }
}

/// This crate compiles the client of the committed document, so a client
/// identical to it compiles too.
#[test]
fn playlists_in_the_committed_document_leave_its_client_unchanged() {
    let mut without = committed();
    without["paths"]
        .as_object_mut()
        .expect("the document has paths")
        .retain(|path, _| !path.ends_with(".m3u8"));

    let mut with = without.clone();
    let fixture = fixture();
    for path in playlist_paths(&fixture) {
        with["paths"][&path] = fixture["paths"][&path].clone();
    }
    assert_eq!(playlist_paths(&with).len(), 3);

    let (report, with) = generate("with-playlists", &with, true);
    report.expect_success();
    let (report, without) = generate("without-playlists", &without, true);
    report.expect_success();
    assert!(code(&with) == code(&without), "the clients differ");
}

#[test]
fn any_other_unsupported_media_type_still_fails() {
    let mut document = fixture();
    document["paths"]["/export"] = json!({
        "get": {
            "operationId": "export",
            "responses": {
                "200": {
                    "description": "Not a playlist",
                    "content": { "application/vnd.example": {} }
                }
            }
        }
    });
    let (report, _) = generate("other-media-type", &document, true);
    assert!(!report.succeeded());
    assert_eq!(
        paths_reported(&report, Code::UnsupportedMediaType),
        BTreeSet::from(["/export".to_owned()])
    );
}
