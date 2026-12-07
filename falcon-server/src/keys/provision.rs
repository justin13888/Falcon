//! Data keys made two days ahead (adr/0052): every camera's, and the
//! system's, DEKs for today, tomorrow and the day after are stored at boot
//! and hourly. Passes are not aligned to midnight, so a database backup
//! taken early on a day, before that day's first pass, holds what the
//! previous day's last pass stored; storing the day after tomorrow makes
//! that include the keys of the backup's next day, for cameras idle since
//! their last seal too.

use std::sync::Arc;
use std::time::Duration;

use falcon_core::{Clock, GracefulShutdown, spawn_supervised};
use falcon_db::CameraRepo;
use falcon_storage::{EncryptionError, Envelope, KeyScope, utc_day};
use jiff::civil::Date;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use super::store_error;

/// How often the keys are made ahead. A camera added since the last pass
/// has only the keys its own seals made (each seal day's and the next),
/// until the next pass.
pub(crate) const PROVISION_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Store the DEKs of `day`, the day after and the day after that for
/// `system` and for every camera `cameras` holds, disabled ones included.
/// Returns how many scopes were provisioned.
///
/// # Errors
///
/// The camera list's, the vault's or the store's error, at the first
/// scope that fails; the scopes before it stay provisioned.
pub(crate) async fn provision_ahead(
    envelope: &Envelope,
    cameras: &dyn CameraRepo,
    day: Date,
) -> Result<usize, EncryptionError> {
    let cameras = cameras.config_revisions().await.map_err(store_error)?;
    // `provision` stores a day and the day after, so provisioning today
    // and tomorrow stores all three. The last representable day has no
    // tomorrow, and nothing seals after it.
    let days = [Some(day), day.tomorrow().ok()];
    let scopes = std::iter::once(KeyScope::System)
        .chain(cameras.iter().map(|(camera, _)| KeyScope::Camera(*camera)));
    for scope in scopes {
        for day in days.iter().flatten() {
            envelope.provision(scope, *day).await?;
        }
    }
    Ok(cameras.len() + 1)
}

/// When footage is encrypted, run [`provision_ahead`] for `clock`'s UTC
/// day now, then every [`PROVISION_INTERVAL`], until shutdown, supervised
/// (adr/0054). A failed pass is logged and retried at the next interval.
///
/// `envelope` is the storage stack's, `None` with encryption off; there
/// are then no data keys to make, and no task is spawned.
pub(crate) fn spawn_provisioner(
    envelope: Option<Arc<Envelope>>,
    cameras: Arc<dyn CameraRepo>,
    clock: Arc<dyn Clock>,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    let envelope = envelope?;
    let cancel = shutdown.child_token();
    let handle = spawn_supervised("key-provisioner", shutdown.clone(), move || {
        let (envelope, cameras, cancel) = (envelope.clone(), cameras.clone(), cancel.clone());
        let clock = clock.clone();
        async move {
            let mut interval = tokio::time::interval(PROVISION_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let day = utc_day(clock.now());
                        match provision_ahead(&envelope, cameras.as_ref(), day).await {
                            Ok(scopes) => debug!(scopes, %day, "data keys made ahead"),
                            Err(e) => warn!(error = %e,
                                "making data keys ahead failed; retrying next interval"),
                        }
                    }
                }
            }
        }
    });
    Some(handle)
}
