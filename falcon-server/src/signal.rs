//! Wire Ctrl-C and SIGTERM to graceful shutdown.

use falcon_core::GracefulShutdown;
use tracing::info;

pub(crate) async fn install(shutdown: GracefulShutdown) {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("ctrl-c received; shutting down");
        }
        _ = wait_sigterm() => {
            info!("SIGTERM received; shutting down");
        }
    }
    shutdown.trigger();
}

#[cfg(unix)]
async fn wait_sigterm() {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut s) = signal(SignalKind::terminate()) else {
        return std::future::pending().await;
    };
    s.recv().await;
}

#[cfg(not(unix))]
async fn wait_sigterm() {
    std::future::pending::<()>().await
}
