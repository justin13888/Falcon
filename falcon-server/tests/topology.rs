//! The workspace's crate topology (adr/0077): every production dependency
//! edge between workspace crates is on the allowlist below, and the rules the record states hold. A new edge is a reviewed
//! change to this list, the record and `docs/concepts/architecture.md` together.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

/// Every workspace crate and the workspace crates it may depend on in
/// production (normal and build dependencies; dev-dependencies are free).
const ALLOWED: &[(&str, &[&str])] = &[
    ("falcon-core", &[]),
    ("falcon-media", &[]),
    ("falcon-ingest", &["falcon-core", "falcon-media"]),
    ("falcon-storage", &["falcon-core"]),
    ("falcon-db", &["falcon-core"]),
    (
        "falcon-record",
        &[
            "falcon-core",
            "falcon-db",
            "falcon-ingest",
            "falcon-media",
            "falcon-storage",
        ],
    ),
    (
        "falcon-vision",
        &["falcon-core", "falcon-ingest", "falcon-media"],
    ),
    // The alert-rule engine reads rules and the outbox through core ports
    // (adr/0072); its MQTT publisher went with adr/0003.
    ("falcon-alerts", &["falcon-core"]),
    (
        "falcon-live",
        &["falcon-core", "falcon-db", "falcon-media", "falcon-storage"],
    ),
    (
        "falcon-api",
        // falcon-storage is carried over from the moved code (adr/0029): the
        // readiness probe's `Storage` and `DiskMonitor`. The REST port
        // (adr/0033) dropped the falcon-live and falcon-media edges: HLS is
        // mounted by the server, and no API error wraps a `StreamError`.
        &[
            "falcon-core",
            "falcon-db",
            "falcon-storage",
            "falcon-vision",
        ],
    ),
    // Generated from falcon-api/openapi.json alone (adr/0002): it speaks
    // the API's wire format and shares no Rust type with the server.
    ("falcon-client", &[]),
    // The camera doctor runs the server's own record and analysis path,
    // and reads fragments back with the exporter's parser (adr/0048). The
    // admin commands call a running server through its client (adr/0077).
    (
        "falcon-cli",
        &[
            "falcon-client",
            "falcon-core",
            "falcon-db",
            "falcon-ingest",
            "falcon-live",
            "falcon-media",
            "falcon-record",
            "falcon-storage",
            "falcon-vision",
        ],
    ),
    (
        "falcon-server",
        &[
            "falcon-alerts",
            "falcon-api",
            "falcon-cli",
            "falcon-core",
            "falcon-db",
            "falcon-ingest",
            "falcon-live",
            "falcon-media",
            "falcon-record",
            "falcon-storage",
            "falcon-vision",
        ],
    ),
    (
        "testkit",
        &[
            "falcon-core",
            "falcon-db",
            "falcon-ingest",
            "falcon-media",
            "falcon-storage",
        ],
    ),
    ("falcon-bench", &["falcon-core", "testkit"]),
];

/// One workspace package as `cargo metadata` reports it.
struct Package {
    /// Workspace crates depended on in production.
    workspace_deps: BTreeSet<String>,
    /// Every production dependency, workspace or not.
    all_deps: BTreeSet<String>,
}

fn workspace() -> BTreeMap<String, Package> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.toml");
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .arg("--manifest-path")
        .arg(&manifest)
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let meta: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = meta["packages"].as_array().unwrap();
    let names: BTreeSet<String> = packages
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_owned())
        .collect();
    packages
        .iter()
        .map(|p| {
            let production = p["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["kind"].is_null() || d["kind"] == "build")
                .map(|d| d["name"].as_str().unwrap().to_owned());
            let all_deps: BTreeSet<String> = production.collect();
            let workspace_deps = all_deps
                .iter()
                .filter(|d| names.contains(*d))
                .cloned()
                .collect();
            (
                p["name"].as_str().unwrap().to_owned(),
                Package {
                    workspace_deps,
                    all_deps,
                },
            )
        })
        .collect()
}

#[test]
fn every_workspace_edge_is_on_the_allowlist() {
    let packages = workspace();
    let allowed: BTreeMap<&str, BTreeSet<String>> = ALLOWED
        .iter()
        .map(|(name, deps)| (*name, deps.iter().map(|d| (*d).to_owned()).collect()))
        .collect();
    let listed: BTreeSet<&str> = allowed.keys().copied().collect();
    let present: BTreeSet<&str> = packages.keys().map(String::as_str).collect();
    assert_eq!(
        listed, present,
        "the allowlist must name exactly the workspace's crates"
    );
    for (name, package) in &packages {
        assert_eq!(
            &package.workspace_deps,
            &allowed[name.as_str()],
            "{name}'s workspace dependencies differ from the allowlist"
        );
    }
}

#[test]
fn vision_reaches_the_database_only_through_ports() {
    let packages = workspace();
    assert!(
        !packages["falcon-vision"].all_deps.contains("falcon-db"),
        "falcon-vision must write through the DetectionSink port, not falcon-db"
    );
}

#[test]
fn media_does_no_io() {
    let packages = workspace();
    let deps = &packages["falcon-media"].all_deps;
    for io in [
        "tokio",
        "axum",
        "reqwest",
        "retina",
        "sqlx",
        "opendal",
        "falcon-storage",
        "falcon-db",
    ] {
        assert!(
            !deps.contains(io),
            "falcon-media must stay pure, found {io}"
        );
    }
}

#[test]
fn core_depends_on_no_workspace_crate() {
    let packages = workspace();
    assert!(packages["falcon-core"].workspace_deps.is_empty());
}
