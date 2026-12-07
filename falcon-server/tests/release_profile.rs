//! The release profile unwinds panics (adr/0030, adr/0054): supervision
//! catches a panic at its task's boundary and restarts the task, which
//! `panic = "abort"` would turn into the death of the whole process.

#![allow(clippy::expect_used)]

/// The workspace manifest's `[profile.release]` table, up to the next table.
fn release_profile(manifest: &str) -> Option<&str> {
    let (_, rest) = manifest.split_once("[profile.release]\n")?;
    Some(rest.split("\n[").next().unwrap_or(rest))
}

#[test]
fn release_builds_unwind_so_a_panic_is_contained_to_its_task() {
    let manifest = include_str!("../../Cargo.toml");
    let release = release_profile(manifest).expect("the workspace defines a release profile");
    let panic: Vec<&str> = release
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("panic"))
        .collect();
    assert_eq!(
        panic,
        [r#"panic = "unwind""#],
        "the release profile must unwind panics"
    );
}
