//! Data keys made a day ahead (adr/0051): every camera's, and the
//! system's, DEKs for today and tomorrow are stored at boot and hourly, so
//! a database backup taken at any time already holds the keys of the next
//! day's footage, including cameras idle since their last seal.

use std::sync::Arc;
use std::time::Duration;

use falcon_core::{GracefulShutdown, spawn_supervised};
use falcon_db::CameraRepo;
use falcon_storage::{EncryptionError, Envelope, KeyScope, utc_day};
use jiff::Timestamp;
use jiff::civil::Date;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use super::store_error;

/// How often the keys are made ahead. A camera added since the last pass
/// has its next day's key from its first seal, or from the next pass.
pub(crate) const PROVISION_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Store the DEKs of `day` and the day after for `system` and for every
/// camera `cameras` holds, disabled ones included. Returns how many scopes
/// were provisioned.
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
    envelope.provision(KeyScope::System, day).await?;
    for (camera, _) in &cameras {
        envelope.provision(KeyScope::Camera(*camera), day).await?;
    }
    Ok(cameras.len() + 1)
}

/// Run [`provision_ahead`] for today now, then every
/// [`PROVISION_INTERVAL`], until shutdown. A failed pass is logged and
/// retried at the next.
pub(crate) fn spawn_provisioner(
    envelope: Arc<Envelope>,
    cameras: Arc<dyn CameraRepo>,
    shutdown: &GracefulShutdown,
) -> JoinHandle<()> {
    let cancel = shutdown.child_token();
    spawn_supervised("key-provisioner", shutdown.clone(), move || {
        let (envelope, cameras, cancel) = (envelope.clone(), cameras.clone(), cancel.clone());
        async move {
            let mut interval = tokio::time::interval(PROVISION_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let day = utc_day(Timestamp::now());
                        match provision_ahead(&envelope, cameras.as_ref(), day).await {
                            Ok(scopes) => debug!(scopes, %day, "data keys made ahead"),
                            Err(e) => warn!(error = %e,
                                "making tomorrow's data keys failed; retrying next interval"),
                        }
                    }
                }
            }
        }
    })
}
