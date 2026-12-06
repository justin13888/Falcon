//! Write, or check, the committed OpenAPI description.
//!
//! ```text
//! cargo run -p falcon-api --example openapi            # write openapi.json
//! cargo run -p falcon-api --example openapi -- --check # fail on drift
//! ```
//!
//! `mise run openapi` and `mise run openapi:check` run these.

// A command-line tool: its diagnostics are for the person who ran it.
#![allow(clippy::print_stderr)]

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("openapi.json");
    let generated = match falcon_api::openapi_json() {
        Ok(json) => json,
        Err(e) => {
            eprintln!("cannot describe the API: {e}");
            return ExitCode::FAILURE;
        }
    };
    if std::env::args().any(|arg| arg == "--check") {
        let committed = std::fs::read_to_string(&path).unwrap_or_default();
        if committed == generated {
            return ExitCode::SUCCESS;
        }
        eprintln!(
            "{} is stale: run `mise run openapi` and commit the result",
            path.display()
        );
        return ExitCode::FAILURE;
    }
    if let Err(e) = std::fs::write(&path, generated) {
        eprintln!("cannot write {}: {e}", path.display());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
