//! One server per SQLite database (adr/0075).

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use falcon_core::DatabaseConfig;

use crate::error::DbError;

/// The right to serve from a SQLite database, held by an advisory lock on
/// the file beside it, `<database>.lock`. The kernel lets go of it when the
/// process ends, however it ends, so a crash leaves nothing to clear.
///
/// The database file itself is never locked: SQLite keeps its own locks
/// there, and closing any other handle on the file drops them.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    /// Take the lock of the database `config` names. `None` when there is no
    /// file to share: PostgreSQL, or SQLite in memory.
    ///
    /// # Errors
    ///
    /// [`DbError::InUse`] when another process holds it, and
    /// [`DbError::InstanceLock`] when the lock file cannot be opened.
    pub fn acquire(config: &DatabaseConfig) -> Result<Option<Self>, DbError> {
        let Some(database) = config.sqlite_path() else {
            return Ok(None);
        };
        let path = lock_path(&database);
        let failed = |source| DbError::InstanceLock {
            path: path.clone(),
            source,
        };
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(failed)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Err(DbError::InUse { path: database }),
            Err(TryLockError::Error(source)) => Err(failed(source)),
        }
    }
}

/// `<database>.lock`, beside the file `database` finally names, so a link to
/// it does not get a lock of its own.
fn lock_path(database: &Path) -> PathBuf {
    let real = database
        .canonicalize()
        .unwrap_or_else(|_| database.to_path_buf());
    let mut path = real.into_os_string();
    path.push(".lock");
    path.into()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use assert_matches::assert_matches;

    use super::*;

    fn at(path: &Path) -> DatabaseConfig {
        DatabaseConfig {
            url: format!("sqlite://{}?mode=rwc", path.display()),
            ..DatabaseConfig::default()
        }
    }

    /// Issue #46: a second instance is refused while the first runs, also
    /// through a link, and served once it is gone.
    #[test]
    fn a_database_has_one_instance_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("falcon.sqlite");
        File::create(&database).unwrap();
        let link = dir.path().join("link.sqlite");
        std::os::unix::fs::symlink(&database, &link).unwrap();

        let first = InstanceLock::acquire(&at(&database)).unwrap();
        assert!(first.is_some());
        for path in [&database, &link] {
            let refused = InstanceLock::acquire(&at(path)).unwrap_err();
            assert_matches!(refused, DbError::InUse { .. });
        }
        let other = dir.path().join("other.sqlite");
        assert!(InstanceLock::acquire(&at(&other)).unwrap().is_some());

        drop(first);
        assert!(InstanceLock::acquire(&at(&database)).unwrap().is_some());
    }

    #[test]
    fn what_no_file_holds_is_not_locked() {
        for url in ["sqlite::memory:", "postgres://db/falcon"] {
            let config = DatabaseConfig {
                url: url.into(),
                ..DatabaseConfig::default()
            };
            assert!(InstanceLock::acquire(&config).unwrap().is_none(), "{url}");
        }
    }
}
