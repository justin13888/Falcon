//! `falcon keys rotate` (adr/0051): re-wrap each data key from the old
//! master key to the one the configuration names, touching no footage.
//!
//! Stop the server first: a server still holding the old master key cannot
//! unwrap a data key it has not cached once that key moves. Running it
//! again finishes a run that stopped part-way.

use std::path::PathBuf;
use std::sync::Arc;

use eyre::{Result, WrapErr as _, eyre};
use falcon_core::{FalconConfig, init_minimal_stderr};
use falcon_db::{Pool, Repositories};
use falcon_storage::{EnvKeyVault, FileKeyVault, KeyVault, Rotation, build_key_vault, rotate};

use super::DbDekStore;

/// `falcon keys ...`.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum KeysCommand {
    /// Re-wrap every data key from the old master key to the one the
    /// configuration's `storage.encryption.key_vault` names, without
    /// rewriting any footage. Stop the server first, and start it with the
    /// new key after. Safe to run again: data keys already under the new
    /// key are left alone.
    Rotate(RotateArgs),
}

/// Where the old master key is read from: exactly one of the two.
#[derive(Debug, clap::Args)]
#[group(required = true, multiple = false)]
pub(crate) struct RotateArgs {
    /// A file holding the old master key's 32 raw bytes.
    #[arg(long, value_name = "PATH")]
    pub(crate) old_key_file: Option<PathBuf>,
    /// An environment variable holding the old master key in base64.
    #[arg(long, value_name = "VAR")]
    pub(crate) old_key_env: Option<String>,
}

impl RotateArgs {
    fn vault(&self) -> Result<Arc<dyn KeyVault>> {
        match (&self.old_key_file, &self.old_key_env) {
            (Some(path), _) => Ok(Arc::new(FileKeyVault::new(path.clone()))),
            (None, Some(var)) => Ok(Arc::new(EnvKeyVault::new(var.clone()))),
            (None, None) => Err(eyre!("name the old key: --old-key-file or --old-key-env")),
        }
    }
}

/// Run `falcon keys`.
///
/// # Errors
///
/// When either master key cannot be read, the database fails, a data key
/// labelled with the old key does not unwrap under it, or data keys under
/// a third master key remain.
pub(crate) fn run(config_path: Option<PathBuf>, command: KeysCommand) -> Result<()> {
    let KeysCommand::Rotate(args) = command;
    let cfg = FalconConfig::load(config_path.as_deref())?;
    // Logs go to stderr; stdout carries only the summary.
    let _guard = init_minimal_stderr(&cfg.observability.log_filter)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let rotation = runtime.block_on(rotate_database(&cfg, &args))?;
    println!("{}", summary(&rotation));
    if rotation.foreign.is_empty() {
        Ok(())
    } else {
        Err(eyre!(
            "{} data key(s) are under neither master key and were left alone",
            rotation.foreign.len()
        ))
    }
}

/// Rotate the data keys of the database `cfg` names.
pub(crate) async fn rotate_database(cfg: &FalconConfig, args: &RotateArgs) -> Result<Rotation> {
    let old = args
        .vault()?
        .current_key()
        .await
        .wrap_err("reading the old master key")?;
    let new = build_key_vault(&cfg.storage.encryption.key_vault)
        .current_key()
        .await
        .wrap_err("reading the new master key from storage.encryption.key_vault")?;
    let pool = Pool::connect(&cfg.database).await?;
    if cfg.database.auto_migrate {
        pool.migrate().await?;
    }
    let store = DbDekStore(Repositories::from_pool(pool.clone()).data_keys);
    let result = rotate(&store, &old, &new).await;
    pool.shutdown(cfg.database.checkpoint_on_shutdown).await;
    Ok(result?)
}

/// One line saying what a rotation did. Names master keys by id only.
pub(crate) fn summary(rotation: &Rotation) -> String {
    let mut line = format!(
        "re-wrapped {} data key(s) from master key {} to {}; {} already under {}",
        rotation.rewrapped, rotation.from, rotation.to, rotation.already_current, rotation.to
    );
    if !rotation.foreign.is_empty() {
        let mut others: Vec<String> = rotation
            .foreign
            .iter()
            .map(|(_, kek)| kek.to_string())
            .collect();
        others.sort();
        others.dedup();
        line.push_str(&format!(
            "; {} under other master keys ({})",
            rotation.foreign.len(),
            others.join(", ")
        ));
    }
    line
}
