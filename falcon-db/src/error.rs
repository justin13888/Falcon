//! Error types for the `falcon-db` crate.

use falcon_core::{ExportError, PortError};

/// Errors raised by database operations.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database connection failed: {0}")]
    Connect(#[source] sqlx::Error),

    #[error(
        "unsupported database URL {url:?}: use sqlite: for a single node or \
         postgres:// for HA"
    )]
    UnsupportedUrl { url: String },

    #[error("migration failed: {0}")]
    Migrate(#[source] sqlx::migrate::MigrateError),

    #[error(
        "sqlite integrity check failed: {detail}. The database file is corrupt; \
         restore it from a backup (docs/operations/backup.md) — the \
         segment bytes in object storage are unaffected."
    )]
    IntegrityCheck { detail: String },

    #[error(
        "another falcon serves the database {}: SQLite serves one server at a time; stop it \
         first, or use PostgreSQL to run several",
        path.display()
    )]
    InUse { path: std::path::PathBuf },

    #[error("could not take the instance lock {}: {source}", path.display())]
    InstanceLock {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("snapshots cover SQLite only: back PostgreSQL up with its own tools")]
    SnapshotUnsupported,

    #[error("not found: {entity} {id}")]
    NotFound { entity: &'static str, id: String },

    #[error("conflict: {entity} {key:?} already exists")]
    Conflict { entity: &'static str, key: String },

    /// The name belongs to another one, which the caller may not know; the
    /// write changed nothing.
    #[error("another {entity} is named {name:?}; choose another name")]
    NameTaken { entity: &'static str, name: String },

    /// A retention hold (adr/0066) pins footage the delete would take.
    #[error(
        "held: {entity} {id} has footage under a retention hold; delete its holds, and let its \
         running exports finish, first"
    )]
    Held { entity: &'static str, id: String },

    #[error("invalid row for {entity}: {source}")]
    InvalidRow {
        entity: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("sqlx error: {0}")]
    Sqlx(#[from] sqlx::Error),
}

/// A lost or failed query is worth asking for again; anything else is a
/// fault.
impl From<DbError> for ExportError {
    fn from(e: DbError) -> Self {
        match e {
            DbError::Connect(_) | DbError::Sqlx(_) => Self::OutOfReach(PortError::new(e)),
            e => Self::Failed(PortError::new(e)),
        }
    }
}

impl DbError {
    /// Classify a generic `sqlx::Error` into `Conflict` if it's a unique
    /// constraint violation, or pass through.
    pub fn from_sqlx(entity: &'static str, key: impl Into<String>, err: sqlx::Error) -> Self {
        if let sqlx::Error::Database(ref db) = err
            && db.is_unique_violation()
        {
            return Self::Conflict {
                entity,
                key: key.into(),
            };
        }
        Self::Sqlx(err)
    }
}
