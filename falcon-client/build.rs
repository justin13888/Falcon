//! Generates the client from the committed OpenAPI document (adr/0002).
//!
//! The spec is `falcon-api/openapi.json`, which `falcon-api`'s own test holds
//! equal to the router, so a route change reaches this crate as a compile
//! error rather than a runtime surprise. The generated module lands in
//! `OUT_DIR` and is never committed. spargen prints the `rerun-if-changed`
//! directives for the spec itself, and audits this package's manifest
//! against the runtime dependencies the generated module needs (E023).

fn main() -> Result<(), std::env::VarError> {
    let out_dir = std::env::var("OUT_DIR")?;
    // jiff, not spargen's default `time`: it is the workspace's one time
    // crate (adr/0023), so a timestamp crosses from the client into Falcon's
    // own types without a second calendar library.
    let spec = spargen::Spec::new("../falcon-api/openapi.json")
        .with_datetime(spargen::DateTimeBackend::Jiff);
    spargen::generate(&spec.build(format!("{out_dir}/falcon_api.rs"))).expect_success();
    Ok(())
}
