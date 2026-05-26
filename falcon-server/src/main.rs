//! Single-binary entrypoint for Falcon.
//!
//! The dependency graph (config, storage, db, event bus, cv models, camera
//! supervisors, axum router) is constructed in [`falcon_server::wiring`] and
//! driven to a `CancellationToken`-rooted graceful shutdown.

fn main() -> eyre::Result<()> {
    color_eyre::install()?;
    falcon_core::init_minimal("info")?;
    tracing::info!("falcon: scaffold only; CLI + wiring land in Phase 8");
    Ok(())
}
