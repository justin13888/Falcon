//! Drift guard: `deploy/falcon.example.toml` must always pass
//! `falcon config-validate`.
//!
//! The example is the config the compose stack mounts verbatim, so a key that
//! drifts from `FalconConfig` (or a cross-field combination the validator
//! rejects) breaks the documented deployment. `deny_unknown_fields` makes any
//! stray key fail here rather than in an operator's boot log.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command;

#[test]
fn example_config_passes_config_validate() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("deploy/falcon.example.toml");
    assert!(example.exists(), "missing {}", example.display());

    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .args(["--config", example.to_str().unwrap(), "config-validate"])
        // The example enables encryption with the env key vault; the validator
        // only requires the variable to be non-empty at validation time.
        .env("FALCON_MASTER_KEY", "drift-guard-placeholder")
        .output()
        .expect("run falcon config-validate");

    assert!(
        output.status.success(),
        "config-validate failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
