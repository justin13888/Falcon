//! Single-binary entrypoint for Falcon.
//!
//! The dependency graph (config, storage, db, event bus, cv models, camera
//! supervisors, axum router) is constructed in [`falcon_server::wiring`] and
//! driven to a `CancellationToken`-rooted graceful shutdown.

fn main() -> eyre::Result<()> {
    color_eyre::install()?;
    // Phase 0: placeholder. Real CLI / wiring is added in Phase 8.
    println!("falcon: not yet implemented; run `cargo build --workspace` to verify scaffold");
    Ok(())
}
