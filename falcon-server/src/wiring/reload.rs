//! Which runtime settings run, and what happens when they change
//! (adr/0046).
//!
//! [`SettingsRuntime`] owns the running generation and the settings it was
//! built on. The serve loop asks it to boot, to poll the stored settings
//! for a change made elsewhere, and to reload on new settings; the
//! listener, the reply to the API writer and the process shutdown stay
//! with the serve loop. The build itself is behind [`Runtime`], so these
//! decisions are tested without models or cameras.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use falcon_core::{HealthSignal, RuntimeSettings};
use falcon_db::SettingsRepo;
use jiff::Timestamp;
use tracing::warn;

/// What builds and tears down one generation on a set of settings.
pub(super) trait Runtime {
    type Running;
    /// Build a generation on `settings`. Nothing it started survives a
    /// failure.
    async fn start(&self, settings: &RuntimeSettings) -> eyre::Result<Self::Running>;
    /// Stop a generation and wait a bounded time for its tasks.
    async fn stop(&self, running: Self::Running);
}

/// The running generation and the settings it runs.
pub(super) struct SettingsRuntime<R: Runtime> {
    runtime: R,
    repo: Arc<dyn SettingsRepo>,
    /// The `settings` health component: degraded while saved settings do
    /// not run.
    health: HealthSignal,
    /// What the running generation was built on.
    settings: RuntimeSettings,
    /// The stored revision the running settings were last compared with:
    /// the poll reloads only when it moves on to different settings.
    seen_revision: i64,
    current: Option<R::Running>,
}

impl<R: Runtime> SettingsRuntime<R> {
    /// Start the first generation on the stored settings. Settings that no
    /// longer start (a model file since removed) fall back to the
    /// defaults, with the `settings` health component degraded, so the API
    /// stays up to fix them.
    ///
    /// # Errors
    ///
    /// The settings cannot be read, or the defaults do not start either.
    pub(super) async fn boot(
        runtime: R,
        repo: Arc<dyn SettingsRepo>,
        health: HealthSignal,
    ) -> eyre::Result<Self> {
        let stored = repo
            .get()
            .await
            .map_err(|e| eyre::eyre!("could not read the runtime settings: {e}"))?;
        let mut settings = stored.settings;
        let first = match runtime.start(&settings).await {
            Ok(running) => running,
            Err(e) if settings != RuntimeSettings::default() => {
                tracing::error!(error = %e, "the stored settings do not start; running the defaults");
                health.degrade(format!(
                    "the stored settings do not start ({e}); running the defaults until they \
                     are saved again through PUT /api/settings"
                ));
                settings = RuntimeSettings::default();
                runtime.start(&settings).await?
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            runtime,
            repo,
            health,
            settings,
            seen_revision: stored.revision,
            current: Some(first),
        })
    }

    /// The running generation; `None` only after a failed reload ended it.
    pub(super) fn running(&self) -> Option<&R::Running> {
        self.current.as_ref()
    }

    /// The settings the running generation was built on.
    pub(super) fn settings(&self) -> &RuntimeSettings {
        &self.settings
    }

    /// Read the stored settings, and return them when they moved on to a
    /// revision this process has not compared and differ from what runs:
    /// a change made elsewhere (an import, another replica).
    pub(super) async fn poll(&mut self) -> Option<RuntimeSettings> {
        match self.repo.get().await {
            Ok(stored) if stored.revision != self.seen_revision => {
                self.seen_revision = stored.revision;
                if stored.settings == self.settings {
                    return None;
                }
                tracing::info!(revision = stored.revision, "the stored settings changed");
                Some(stored.settings)
            }
            Ok(_) => None,
            Err(e) => {
                warn!(error = %e, "could not read the runtime settings; retrying");
                None
            }
        }
    }

    /// Stop the running generation and start one on `next`. Settings equal
    /// to what runs change nothing.
    ///
    /// Answers `Ok(Ok(()))` when `next` runs, and `Ok(Err(reason))` when
    /// it did not start and the previous settings run again, stored again
    /// over the failed document, with the `settings` health component
    /// degraded.
    ///
    /// # Errors
    ///
    /// Neither `next` nor the previous settings start: nothing runs, and
    /// the process must stop.
    pub(super) async fn reload(
        &mut self,
        next: RuntimeSettings,
    ) -> eyre::Result<Result<(), String>> {
        if next == self.settings {
            return Ok(Ok(()));
        }
        if let Some(stopped) = self.current.take() {
            self.runtime.stop(stopped).await;
        }
        match self.runtime.start(&next).await {
            Ok(running) => {
                self.current = Some(running);
                self.settings = next;
                self.health.recover("the saved settings run");
                tracing::info!("runtime rebuilt on the new settings");
                Ok(Ok(()))
            }
            Err(e) => {
                tracing::warn!(error = %e, "the new settings do not start; restoring the previous");
                self.write_back(&next).await;
                match self.runtime.start(&self.settings).await {
                    Ok(running) => self.current = Some(running),
                    Err(again) => {
                        tracing::error!(error = %again, "the previous settings no longer start");
                        return Err(e);
                    }
                }
                self.health.degrade(format!(
                    "saved settings do not start ({e}); the previous settings run"
                ));
                Ok(Err(e.to_string()))
            }
        }
    }

    /// Store the running settings again over `failed`, so a restart runs
    /// them rather than retrying what just failed. Done here rather than by
    /// the API writer, which may have disconnected. A document saved after
    /// `failed` is newer and stays: the write names the revision `failed`
    /// is stored at, and the poll hands the newer one on.
    async fn write_back(&mut self, failed: &RuntimeSettings) {
        let stored = match self.repo.get().await {
            Ok(stored) if stored.settings == *failed => stored,
            Ok(_) => return,
            Err(e) => {
                tracing::error!(error = %e, "could not read the settings to restore the previous");
                return;
            }
        };
        match self
            .repo
            .put(&self.settings, stored.revision, Timestamp::now())
            .await
        {
            Ok(revision) => self.seen_revision = revision,
            Err(falcon_db::DbError::Conflict { .. }) => {}
            Err(e) => tracing::error!(error = %e, "could not restore the previous settings"),
        }
    }

    /// The running generation, for the final drain.
    pub(super) fn into_running(self) -> Option<R::Running> {
        self.current
    }
}
