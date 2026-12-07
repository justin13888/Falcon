//! `falcon config import FILE` (adr/0046): move cameras and runtime
//! settings from a file into the database the bootstrap configuration
//! names.
//!
//! The file has the shape the single configuration file used to have, so
//! an old `falcon.toml` imports as it is; its bootstrap sections are
//! ignored. Each settings section present replaces that section of the
//! stored settings. Each camera is upserted by its `id`; a camera's
//! password is read once from the variable its `password_env` names and
//! sealed under the master key. Everything is checked before anything is
//! written. A running server applies the result within its poll interval.

use std::path::Path;

use eyre::{Result, WrapErr as _, bail};
use falcon_core::{
    CameraConfig, CameraPassword, CameraState, ConfigImport, FalconConfig, RecordingSettings,
};
use falcon_db::{CameraRecord, Repositories};
use falcon_storage::{CameraCredentials, CredentialSealer};
use jiff::Timestamp;

/// What an import wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Imported {
    pub(crate) created: usize,
    pub(crate) updated: usize,
    /// The settings revision written, when the file carried settings.
    pub(crate) settings_revision: Option<i64>,
}

/// Run the command against the bootstrap configuration at `config_path`.
pub(crate) fn run(config_path: Option<&Path>, file: &Path) -> Result<()> {
    let cfg = FalconConfig::load(config_path)?;
    let import = ConfigImport::load(file)?;
    // Logs go to stderr; stdout carries only the summary.
    let _guard = falcon_core::init_minimal_stderr(&cfg.observability.log_filter)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let pool = falcon_db::Pool::connect(&cfg.database).await?;
        if cfg.database.auto_migrate {
            pool.migrate().await?;
        }
        let repos = Repositories::from_pool(pool.clone());
        let sealer = CredentialSealer::new(falcon_storage::build_key_vault(
            &cfg.storage.encryption.key_vault,
        ));
        let env = |name: &str| std::env::var(name).ok();
        let result = import_into(&repos, &sealer, &import, &env).await;
        pool.shutdown(cfg.database.checkpoint_on_shutdown).await;
        let imported = result?;
        println!(
            "imported {} new and {} updated cameras{}",
            imported.created,
            imported.updated,
            imported
                .settings_revision
                .map(|r| format!(" and the settings (revision {r})"))
                .unwrap_or_default()
        );
        Ok(())
    })
}

/// One camera ready to write: its record, credentials sealed.
struct Prepared {
    label: String,
    record: CameraRecord,
    /// Written to `recording_json`, the file defaults included (adr/0046).
    recording: RecordingSettings,
}

/// Check every camera and resolve every password, then write. Nothing is
/// written unless everything checks.
pub(crate) async fn import_into(
    repos: &Repositories,
    sealer: &CredentialSealer,
    import: &ConfigImport,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Imported> {
    let settings = if import.has_settings() {
        let stored = repos.settings.get().await?;
        let merged = import.apply_to(stored.settings);
        merged.check().map_err(|e| eyre::eyre!("settings: {e}"))?;
        Some((merged, stored.revision))
    } else {
        None
    };

    let mut prepared = Vec::with_capacity(import.cameras.len());
    let mut checked_key = false;
    for (label, camera) in &import.cameras {
        refuse_userinfo(label, camera)?;
        let credentials = match (&camera.username, &camera.password_env) {
            (None, None) => None,
            (Some(username), Some(var)) => {
                let password = env(var).ok_or_else(|| {
                    eyre::eyre!(
                        "cameras.{label}: the password variable `{var}` (password_env) is not set"
                    )
                })?;
                Some(CameraCredentials {
                    username: username.clone(),
                    password: CameraPassword::new(password),
                })
            }
            (Some(_), None) => {
                bail!("cameras.{label}: a username needs password_env naming its password")
            }
            (None, Some(_)) => bail!("cameras.{label}: password_env needs a username"),
        };
        let credentials_sealed = match credentials {
            Some(credentials) => {
                if !checked_key {
                    sealer.check_key().await.wrap_err(
                        "camera credentials are sealed under the master key, which cannot be read",
                    )?;
                    checked_key = true;
                }
                Some(sealer.seal(camera.id, &credentials).await?)
            }
            None => None,
        };
        prepared.push(Prepared {
            label: label.clone(),
            record: record(camera, credentials_sealed),
            recording: camera.recording.clone(),
        });
    }

    let mut imported = Imported::default();
    if let Some((settings, revision)) = settings {
        imported.settings_revision = Some(
            repos
                .settings
                .put(&settings, revision, Timestamp::now())
                .await
                .wrap_err("settings changed while importing; run the import again")?,
        );
    }
    for Prepared {
        label,
        mut record,
        recording,
    } in prepared
    {
        let id = record.camera.id;
        let written = match repos.cameras.get_record(id).await? {
            Some(existing) => {
                record.camera.state = existing.camera.state;
                record.camera.state_detail = existing.camera.state_detail;
                record.camera.created_at = existing.camera.created_at;
                // The import replaces the whole configuration it read; a
                // write in between is a conflict, not silently undone.
                record.config_revision = existing.config_revision;
                repos.cameras.update_record(&record).await.map(|_| false)
            }
            None => repos.cameras.create_record(&record).await.map(|()| true),
        };
        let created = written.wrap_err_with(|| format!("cameras.{label}"))?;
        // Unchanged settings are not rewritten, so re-importing a file
        // does not bump the camera's revision twice.
        let recording = Some(recording);
        if repos.cameras.get_recording(id).await.ok() != Some(recording.clone()) {
            repos
                .cameras
                .set_recording(id, recording)
                .await
                .wrap_err_with(|| format!("cameras.{label}.recording"))?;
        }
        match created {
            true => imported.created += 1,
            false => imported.updated += 1,
        }
    }
    Ok(imported)
}

/// Credentials ride in `username` and `password_env`, never in a URL, which
/// is stored in clear.
fn refuse_userinfo(label: &str, camera: &CameraConfig) -> Result<()> {
    let urls = [
        Some(&camera.url),
        camera.substream_url.as_ref(),
        camera.onvif_url.as_ref(),
    ];
    for url in urls.into_iter().flatten() {
        if !url.username().is_empty() || url.password().is_some() {
            bail!(
                "cameras.{label}: a URL carries credentials; give them as username and \
                 password_env instead"
            );
        }
    }
    Ok(())
}

fn record(camera: &CameraConfig, credentials_sealed: Option<Vec<u8>>) -> CameraRecord {
    let identity = camera.identity();
    let now = Timestamp::now();
    CameraRecord {
        camera: falcon_db::Camera {
            id: identity.id,
            name: identity.name,
            url: identity.url.to_string(),
            transport: match identity.transport {
                falcon_core::RtspTransport::Tcp => "tcp".to_owned(),
                falcon_core::RtspTransport::Udp => "udp".to_owned(),
            },
            state: CameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        },
        settings: camera.settings(),
        zones: camera.zones.clone(),
        masks: camera.masks.clone(),
        credentials_sealed,
        config_revision: 0,
    }
}

#[cfg(test)]
mod tests;
