//! `falcon store`: see why a store is refused, and settle it.

use std::path::PathBuf;
use std::sync::Arc;

use eyre::{Result, WrapErr as _, eyre};
use falcon_core::{FalconConfig, init_minimal_stderr};
use falcon_db::{Pool, Repositories};
use falcon_storage::{StorageError, StoreFinding, StoreIdentity, StoreRole};

/// `falcon store ...`.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum StoreCommand {
    /// Show each configured store and whether it matches the database,
    /// changing nothing. Exits nonzero when any does not.
    Status,
    /// Make a store this database's, keeping the footage in it: after
    /// restoring the database or the store from a backup, or to take over
    /// another installation's store. The orphan sweep then deletes footage
    /// the database does not list once it is older than
    /// `storage.orphan_grace`; set `storage.orphan_sweep_enabled = false`
    /// first to keep it.
    Adopt(StoreArgs),
    /// Begin an empty store where another was recorded: after replacing or
    /// wiping a disk. Refuses a store that holds footage.
    Init(StoreArgs),
}

#[derive(Debug, clap::Args)]
pub(crate) struct StoreArgs {
    /// The store, as `falcon store status` prints it, such as
    /// `fs:/data/segments`. May be left out when only one is configured.
    pub(crate) store: Option<String>,
}

/// Run `falcon store`.
///
/// # Errors
///
/// When the configuration, the database or the store fails, no configured
/// store has the name given, or `status` finds a store that does not match.
pub(crate) fn run(config_path: Option<PathBuf>, command: &StoreCommand) -> Result<()> {
    let cfg = FalconConfig::load(config_path.as_deref())?;
    // Logs go to stderr; stdout carries only the report.
    let _guard = init_minimal_stderr(&cfg.observability.log_filter)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let report = runtime.block_on(execute(&cfg, command))?;
    println!("{}", report.text);
    if report.matched {
        Ok(())
    } else {
        Err(eyre!("not every store matches the database"))
    }
}

/// What a command found or did.
#[derive(Debug)]
pub(crate) struct Report {
    pub(crate) text: String,
    /// Whether every store looked at matches the database.
    pub(crate) matched: bool,
}

/// Carry out `command` against the database and stores `cfg` names.
pub(crate) async fn execute(cfg: &FalconConfig, command: &StoreCommand) -> Result<Report> {
    let pool = Pool::connect(&cfg.database).await?;
    if cfg.database.auto_migrate {
        pool.migrate().await?;
    }
    let result = settle(cfg, &Repositories::from_pool(pool.clone()), command).await;
    pool.shutdown(cfg.database.checkpoint_on_shutdown).await;
    result
}

async fn settle(
    cfg: &FalconConfig,
    repos: &Repositories,
    command: &StoreCommand,
) -> Result<Report> {
    let stores = configured(cfg, repos)?;
    let done = match command {
        StoreCommand::Status => return Ok(status(&stores).await),
        StoreCommand::Adopt(args) => {
            let store = select(&stores, args.store.as_deref())?;
            store.adopt().await.wrap_err("adopting the store")?;
            format!(
                "adopted {}; the orphan sweep deletes footage the database does not list",
                store.location()
            )
        }
        StoreCommand::Init(args) => {
            let store = select(&stores, args.store.as_deref())?;
            store.initialise().await.wrap_err("beginning the store")?;
            format!("began an empty store at {}", store.location())
        }
    };
    Ok(Report {
        text: done,
        matched: true,
    })
}

/// Every persistent store the configuration names.
pub(super) fn configured(
    cfg: &FalconConfig,
    repos: &Repositories,
) -> Result<Vec<Arc<StoreIdentity>>, StorageError> {
    let storage = &cfg.storage;
    let with_role = |role| move |backend| (role, backend);
    let mut stores = Vec::new();
    for (role, backend) in std::iter::once((StoreRole::Primary, &storage.primary))
        .chain(storage.fallbacks.iter().map(with_role(StoreRole::Fallback)))
        .chain(storage.replicas.iter().map(with_role(StoreRole::Replica)))
    {
        let reached = super::backend(cfg, backend)?;
        stores.extend(super::identity(cfg, backend, role, &reached, repos)?);
    }
    Ok(stores)
}

/// The store named, or the only one there is.
fn select<'a>(
    stores: &'a [Arc<StoreIdentity>],
    name: Option<&str>,
) -> Result<&'a Arc<StoreIdentity>> {
    let known = || {
        let names: Vec<&str> = stores.iter().map(|s| s.location()).collect();
        names.join(", ")
    };
    match (name, stores) {
        (_, []) => Err(eyre!("no persistent store is configured")),
        (None, [only]) => Ok(only),
        (None, _) => Err(eyre!("name one of the configured stores: {}", known())),
        (Some(name), _) => stores
            .iter()
            .find(|store| store.location() == name)
            .ok_or_else(|| eyre!("no store {name} is configured; there is: {}", known())),
    }
}

async fn status(stores: &[Arc<StoreIdentity>]) -> Report {
    let mut lines = Vec::new();
    let mut matched = true;
    for store in stores {
        let role = match store.role() {
            StoreRole::Primary => "primary",
            StoreRole::Fallback => "fallback",
            StoreRole::Replica => "replica",
        };
        let finding = match store.inspect().await {
            Ok(StoreFinding::Verified(record)) => format!(
                "verified, store {}, open {}",
                record.id,
                record.last_open.map_or(0, |open| open.sequence)
            ),
            Ok(StoreFinding::New) => "new, begun when the server starts".to_string(),
            Err(StorageError::StoreRefused { cause, .. }) => {
                matched = false;
                format!("refused: {cause}")
            }
            Err(e) => {
                matched = false;
                format!("not checked: {e}")
            }
        };
        lines.push(format!("{role} {}: {finding}", store.location()));
    }
    if lines.is_empty() {
        lines.push("no persistent store is configured".to_string());
    }
    Report {
        text: lines.join("\n"),
        matched,
    }
}
