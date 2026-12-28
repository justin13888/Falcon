//! Connection pool wrapper.
//!
//! Falcon persists through `sqlx` to one of two backends (adr/0006): SQLite
//! for a single node and PostgreSQL for HA. The wrapper keeps `sqlx` types
//! out of the rest of the workspace, picks the backend from the URL, and
//! applies each backend's connection settings (SQLite's WAL, foreign keys
//! and busy_timeout pragmas) in one place.

use std::str::FromStr;
use std::time::Duration;

use falcon_core::DatabaseConfig;
use sqlx::ConnectOptions as _;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use tracing::{info, instrument, warn};

use self::camera_renames::CameraRename;
use self::sanitize::sanitize_url;
use crate::error::DbError;

mod camera_renames;
mod sanitize;

/// The database a [`Pool`] talks to, chosen by the URL's scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// `sqlite:` URLs: one process owns the database file.
    Sqlite,
    /// `postgres://` and `postgresql://` URLs: the database every HA
    /// replica shares.
    Postgres,
}

impl Backend {
    /// The backend a database URL names, or `None` for any other scheme.
    #[must_use]
    pub fn from_url(url: &str) -> Option<Self> {
        if url.starts_with("sqlite:") {
            Some(Self::Sqlite)
        } else if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            Some(Self::Postgres)
        } else {
            None
        }
    }
}

/// The sqlx pool behind a [`Pool`]. Repositories reach it through
/// [`on_pool!`], never by matching it themselves.
#[derive(Debug, Clone)]
pub(crate) enum Inner {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

/// Run `$body` with `$p` bound to whichever sqlx pool backs `$pool`.
///
/// The body is compiled once per backend, so one query text serves both
/// wherever the SQL is portable. Both arms must evaluate to one type, so a
/// body ends in a backend-neutral value: rows decoded through
/// [`crate::row::DbRow`], `rows_affected()`, or a scalar.
macro_rules! on_pool {
    ($pool:expr, |$p:ident| $body:expr) => {
        match $pool.inner() {
            $crate::pool::Inner::Sqlite($p) => $body,
            $crate::pool::Inner::Postgres($p) => $body,
        }
    };
}
pub(crate) use on_pool;

/// Pool of database connections shared across repositories.
#[derive(Debug, Clone)]
pub struct Pool {
    inner: Inner,
}

impl Pool {
    /// Open a pool from a database URL: `sqlite::memory:`,
    /// `sqlite://data/falcon.sqlite?mode=rwc`, or
    /// `postgres://user:password@host/falcon`.
    #[instrument(skip(config), fields(url = %sanitize_url(&config.url)))]
    pub async fn connect(config: &DatabaseConfig) -> Result<Self, DbError> {
        let inner = match Backend::from_url(&config.url) {
            Some(Backend::Sqlite) => Inner::Sqlite(connect_sqlite(config).await?),
            Some(Backend::Postgres) => Inner::Postgres(connect_postgres(config).await?),
            None => {
                return Err(DbError::UnsupportedUrl {
                    url: sanitize_url(&config.url),
                });
            }
        };
        Ok(Self { inner })
    }

    /// The backend this pool talks to.
    #[must_use]
    pub fn backend(&self) -> Backend {
        match self.inner {
            Inner::Sqlite(_) => Backend::Sqlite,
            Inner::Postgres(_) => Backend::Postgres,
        }
    }

    /// Apply the embedded migrations of this pool's backend: under
    /// `./migrations/sqlite` or `./migrations/postgres` (adr/0006). On
    /// PostgreSQL sqlx holds an advisory lock while it migrates, so replicas
    /// booting together apply each migration once.
    ///
    /// Logs each camera that had to be renamed (adr/0089).
    #[instrument(skip(self))]
    pub async fn migrate(&self) -> Result<(), DbError> {
        for rename in self.apply_migrations().await? {
            rename.log();
        }
        info!("migrations applied");
        Ok(())
    }

    /// Apply the migrations and return the cameras they renamed.
    pub(crate) async fn apply_migrations(&self) -> Result<Vec<CameraRename>, DbError> {
        let renames_pending = camera_renames::pending(self).await;
        match &self.inner {
            Inner::Sqlite(pool) => sqlx::migrate!("./migrations/sqlite").run(pool).await,
            Inner::Postgres(pool) => sqlx::migrate!("./migrations/postgres").run(pool).await,
        }
        .map_err(DbError::Migrate)?;
        if !renames_pending {
            return Ok(Vec::new());
        }
        // The upgrade is done, and stands whether or not this can be read.
        Ok(camera_renames::read(self).await.unwrap_or_else(|error| {
            warn!(%error, "the cameras renamed are in the audit log alone, as camera.rename");
            Vec::new()
        }))
    }

    /// The underlying sqlx pool. Repository implementations live in this
    /// crate and reach it through [`on_pool!`]; nothing outside needs it.
    pub(crate) fn inner(&self) -> &Inner {
        &self.inner
    }

    /// The SQLite pool, for tests that inspect SQLite-only state (pragmas,
    /// the WAL file).
    #[cfg(test)]
    #[allow(
        clippy::panic,
        reason = "a test asked a PostgreSQL pool for SQLite state"
    )]
    pub(crate) fn sqlite(&self) -> &sqlx::SqlitePool {
        match &self.inner {
            Inner::Sqlite(pool) => pool,
            Inner::Postgres(_) => panic!("not a SQLite pool"),
        }
    }

    /// Publish the pool gauges `falcon_db_pool_connections{state ∈ {idle,
    /// active}}` from the pool's current counters. Called periodically by the
    /// composition root's `db-pool-metrics` task; cheap (two atomic reads).
    pub fn sample_metrics(&self) {
        let (size, idle) = match &self.inner {
            Inner::Sqlite(pool) => (pool.size(), pool.num_idle()),
            Inner::Postgres(pool) => (pool.size(), pool.num_idle()),
        };
        let size = u64::from(size);
        let idle = u64::try_from(idle).unwrap_or(0);
        let active = size.saturating_sub(idle);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_db_pool_connections", "state" => "idle").set(idle as f64);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_db_pool_connections", "state" => "active").set(active as f64);
    }

    /// Run `PRAGMA wal_checkpoint(TRUNCATE)`: move every committed WAL frame
    /// into the main database file and reset the `-wal` file to empty.
    ///
    /// `TRUNCATE` takes the writer lock, so this is called at graceful
    /// shutdown *after* every writer has drained, never on the hot path. It
    /// is best-effort by design: a checkpoint that loses a race with the 5 s
    /// `busy_timeout` costs a larger WAL on the next boot and nothing else —
    /// a skipped checkpoint leaves the WAL as it was, so failing here never
    /// loses a committed transaction. The failure is logged and counted, not
    /// propagated.
    ///
    /// PostgreSQL checkpoints on its own schedule, so on that backend this
    /// does nothing and counts nothing.
    ///
    /// Emits `falcon_db_wal_checkpoint_seconds{mode}` and
    /// `falcon_db_wal_checkpoint_total{mode,result}`.
    pub async fn checkpoint_truncate(&self) {
        let Inner::Sqlite(pool) = &self.inner else {
            return;
        };
        let started = std::time::Instant::now();
        // `wal_checkpoint` returns a row (busy, log, checkpointed); a `busy`
        // of 1 means the writer lock was not obtained and the checkpoint was
        // incomplete, which SQLite reports without raising an error.
        let outcome: Result<(i64, i64, i64), sqlx::Error> =
            sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
                .fetch_one(pool)
                .await;
        let result = match outcome {
            Ok((0, _log, _checkpointed)) => "ok",
            Ok((_busy, log, checkpointed)) => {
                warn!(
                    log_frames = log,
                    checkpointed_frames = checkpointed,
                    "WAL checkpoint could not take the writer lock; the WAL \
                     carries over to the next boot (no data is at risk)"
                );
                "busy"
            }
            Err(error) => {
                warn!(%error, "WAL checkpoint failed; the WAL carries over to \
                     the next boot (no data is at risk)");
                "err"
            }
        };
        metrics::histogram!("falcon_db_wal_checkpoint_seconds", "mode" => "truncate")
            .record(started.elapsed().as_secs_f64());
        metrics::counter!(
            "falcon_db_wal_checkpoint_total",
            "mode" => "truncate",
            "result" => result,
        )
        .increment(1);
    }

    /// Close every pooled connection, checkpointing first when
    /// `database.checkpoint_on_shutdown` is set.
    ///
    /// Ordering matters: the checkpoint must precede the close, because a
    /// pool with no open connection cannot run a pragma.
    pub async fn shutdown(&self, checkpoint: bool) {
        if checkpoint {
            self.checkpoint_truncate().await;
        }
        match &self.inner {
            Inner::Sqlite(pool) => pool.close().await,
            Inner::Postgres(pool) => pool.close().await,
        }
    }

    /// Write a compact, consistent copy of the database to the new file
    /// `path` with `VACUUM INTO`, while the pool stays in use (adr/0063).
    ///
    /// # Errors
    ///
    /// [`DbError::SnapshotUnsupported`] on PostgreSQL, or SQLite's error,
    /// such as when `path` already exists.
    #[instrument(skip(self))]
    pub async fn snapshot_into(&self, path: &std::path::Path) -> Result<(), DbError> {
        let Inner::Sqlite(pool) = &self.inner else {
            return Err(DbError::SnapshotUnsupported);
        };
        let Some(path) = path.to_str() else {
            return Err(DbError::Sqlx(sqlx::Error::Configuration(
                format!("snapshot path {} is not valid UTF-8", path.display()).into(),
            )));
        };
        sqlx::query("VACUUM INTO $1")
            .bind(path)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// Convenience for tests: build a pool against `sqlite::memory:` with
    /// migrations applied.
    pub async fn connect_in_memory_for_tests() -> Result<Self, DbError> {
        let cfg = DatabaseConfig {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            auto_migrate: true,
            ..DatabaseConfig::default()
        };
        let pool = Self::connect(&cfg).await?;
        pool.migrate().await?;
        // The database goes with its last connection, and the pool closes
        // one whose query was cancelled. This one stays until the process
        // ends.
        if let Inner::Sqlite(sqlite) = &pool.inner {
            std::mem::forget(sqlite.acquire().await?.detach());
        }
        Ok(pool)
    }

    /// For tests of a full disk: whether a pool from
    /// [`connect_in_memory_for_tests`](Self::connect_in_memory_for_tests)
    /// is refused more pages than it has.
    pub async fn set_full_for_tests(&self, full: bool) -> Result<(), DbError> {
        if let Inner::Sqlite(pool) = &self.inner {
            // Below its size, the limit is its size.
            let pages = if full { 1 } else { 1 << 30 };
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "PRAGMA max_page_count = {pages}"
            )))
            .execute(pool)
            .await?;
        }
        Ok(())
    }
}

/// Open the SQLite pool with Falcon's pinned pragmas, then refuse a corrupt
/// file.
async fn connect_sqlite(config: &DatabaseConfig) -> Result<sqlx::SqlitePool, DbError> {
    let mut opts = SqliteConnectOptions::from_str(&config.url)
        .map_err(DbError::Connect)?
        .journal_mode(SqliteJournalMode::Wal)
        // `NORMAL` (adr/0036): in WAL mode a commit no longer fsyncs;
        // the WAL is synced at checkpoint. A process crash loses
        // nothing; a power loss can roll back the last commits. That is
        // safe because no commit promises bytes that are already
        // durable elsewhere: a fragment row names bytes in a spool that
        // is not fsynced either, and boot recovery reconciles every
        // chunk still `open` with the bytes that survived. A `sealed`
        // mark rolled back leaves an `open` chunk whose object exists,
        // which recovery seals again. Eight cameras commit about 4 rows
        // a second; `FULL` was one fsync each.
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5))
        // Checkpoint policy, stated rather than inherited. SQLite applies
        // `wal_autocheckpoint = 1000` implicitly; left implicit, the only
        // durability knob an operator can see is `synchronous`, and the WAL's
        // growth bound is invisible. Both pragmas are per-connection, so they
        // ride the connect options and therefore apply to every pooled
        // connection including ones opened later to satisfy demand.
        .pragma(
            "wal_autocheckpoint",
            config.wal_autocheckpoint_pages.to_string(),
        )
        .pragma(
            "journal_size_limit",
            config.journal_size_limit_bytes.to_string(),
        );
    // Sqlx defaults to logging every query at `Info` -- way too noisy for
    // a hot path. Move to `Debug`.
    opts = opts.log_statements(tracing::log::LevelFilter::Debug);

    let pool = SqlitePoolOptions::new()
        .max_connections(config.max_connections)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(opts)
        .await
        .map_err(DbError::Connect)?;

    // Boot-time integrity check, unconditional: the metadata database stays
    // small (segment bytes live in object storage; writes arrive at ~0.5 Hz
    // per camera), so `quick_check` costs milliseconds — and booting on a
    // corrupt database would turn every later query into an undiagnosable
    // failure. `quick_check(1)` reports the first problem only; a clean
    // database yields one `ok` row.
    let (integrity,): (String,) = sqlx::query_as("PRAGMA quick_check(1)")
        .fetch_one(&pool)
        .await
        .map_err(DbError::Connect)?;
    if integrity != "ok" {
        return Err(DbError::IntegrityCheck { detail: integrity });
    }

    info!(
        "connected to sqlite pool ({} max conns)",
        config.max_connections
    );
    Ok(pool)
}

/// Open the PostgreSQL pool. Durability and checkpointing are the server's
/// own settings, so nothing is pinned per connection.
async fn connect_postgres(config: &DatabaseConfig) -> Result<sqlx::PgPool, DbError> {
    let opts = PgConnectOptions::from_str(&config.url)
        .map_err(DbError::Connect)?
        // As for SQLite: statement logging at `Info` is far too noisy.
        .log_statements(tracing::log::LevelFilter::Debug);
    let pool = PgPoolOptions::new()
        .max_connections(config.max_connections)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(opts)
        .await
        .map_err(DbError::Connect)?;
    info!(
        "connected to postgres pool ({} max conns)",
        config.max_connections
    );
    Ok(pool)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::*;

    #[test]
    fn the_url_scheme_picks_the_backend() {
        for (url, backend) in [
            ("sqlite::memory:", Some(Backend::Sqlite)),
            (
                "sqlite://data/falcon.sqlite?mode=rwc",
                Some(Backend::Sqlite),
            ),
            ("postgres://falcon@db/falcon", Some(Backend::Postgres)),
            ("postgresql://falcon@db/falcon", Some(Backend::Postgres)),
            ("mysql://falcon@db/falcon", None),
            ("data/falcon.sqlite", None),
        ] {
            assert_eq!(Backend::from_url(url), backend, "{url}");
        }
    }

    #[tokio::test]
    async fn a_key_value_string_is_refused_without_its_password() {
        let cfg = DatabaseConfig {
            url: "host=db password=s3cret".into(),
            ..DatabaseConfig::default()
        };
        let err = Pool::connect(&cfg).await.unwrap_err();
        assert!(matches!(err, DbError::UnsupportedUrl { .. }), "{err}");
        assert!(!err.to_string().contains("s3cret"), "{err}");
    }

    #[tokio::test]
    async fn an_unknown_scheme_is_refused_without_its_secrets() {
        let cfg = DatabaseConfig {
            url: "mysql://falcon:s3cret@db/falcon".into(),
            ..DatabaseConfig::default()
        };
        let err = Pool::connect(&cfg).await.unwrap_err();
        assert!(matches!(err, DbError::UnsupportedUrl { .. }), "{err}");
        assert!(!err.to_string().contains("s3cret"), "{err}");
    }

    /// sqlx closes a connection whose query was cancelled, and an in-memory
    /// database goes with its last one: a test that cancels work then found
    /// no tables.
    #[tokio::test]
    async fn an_in_memory_database_outlives_its_connections() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let Inner::Sqlite(sqlite) = &pool.inner else {
            unreachable!()
        };
        sqlite.acquire().await.unwrap().close().await.unwrap();
        let cameras: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cameras")
            .fetch_one(sqlite)
            .await
            .unwrap();
        assert_eq!(cameras, (0,));
    }

    #[tokio::test]
    async fn in_memory_pool_runs_migrations() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        // Querying after migrate proves the schema is in place.
        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cameras")
            .fetch_one(pool.sqlite())
            .await
            .unwrap();
        assert_eq!(row.0, 0);
    }

    /// The pool runs WAL with `synchronous=NORMAL` (adr/0036): a commit does
    /// not fsync, and chunk recovery reconciles whatever a power loss rolls
    /// back. Asserted against a file-backed pool (the production shape, where
    /// WAL is real) by querying the effective pragmas: `PRAGMA synchronous`
    /// reports NORMAL as `1`.
    #[tokio::test]
    async fn pool_connections_run_wal_with_synchronous_normal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("falcon.db");
        let cfg = DatabaseConfig {
            url: format!("sqlite://{}?mode=rwc", path.display()),
            max_connections: 2,
            auto_migrate: true,
            ..DatabaseConfig::default()
        };
        let pool = Pool::connect(&cfg).await.unwrap();

        let (journal_mode,): (String,) = sqlx::query_as("PRAGMA journal_mode")
            .fetch_one(pool.sqlite())
            .await
            .unwrap();
        assert_eq!(journal_mode, "wal");

        let (synchronous,): (i64,) = sqlx::query_as("PRAGMA synchronous")
            .fetch_one(pool.sqlite())
            .await
            .unwrap();
        assert_eq!(synchronous, 1, "PRAGMA synchronous must be NORMAL (1)");
    }

    /// A snapshot is a whole database of its own: what was committed before
    /// it is there, rows still only in the WAL included, and an existing
    /// file is never overwritten.
    #[tokio::test]
    async fn a_snapshot_is_a_database_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, _path) = file_backed(&dir, DatabaseConfig::default()).await;
        write_burst(&pool, 3).await;
        let copy = dir.path().join("copy.sqlite");
        pool.snapshot_into(&copy).await.unwrap();
        write_burst(&pool, 1).await;
        assert!(pool.snapshot_into(&copy).await.is_err());

        let opened = Pool::connect(&DatabaseConfig {
            url: format!("sqlite://{}", copy.display()),
            ..DatabaseConfig::default()
        })
        .await
        .unwrap();
        let (rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM wal_burst")
            .fetch_one(opened.sqlite())
            .await
            .unwrap();
        assert_eq!(rows, 3);
    }

    /// Read `falcon_db_wal_checkpoint_total` out of a debugging-recorder
    /// snapshot as `(mode, result, count)` triples.
    fn checkpoint_counters(
        snapshotter: &metrics_util::debugging::Snapshotter,
    ) -> Vec<(String, String, u64)> {
        let mut rows: Vec<(String, String, u64)> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _unit, _desc, value)| {
                let (kind, key) = key.into_parts();
                if kind != metrics_util::MetricKind::Counter
                    || key.name() != "falcon_db_wal_checkpoint_total"
                {
                    return None;
                }
                let label = |name: &str| {
                    key.labels()
                        .find(|l| l.key() == name)
                        .map(|l| l.value().to_owned())
                };
                match value {
                    DebugValue::Counter(v) => Some((label("mode")?, label("result")?, v)),
                    _ => None,
                }
            })
            .collect();
        rows.sort();
        rows
    }

    /// `metrics::with_local_recorder` takes a synchronous closure, so the
    /// tests that assert metrics are plain `#[test]` fns that build their own
    /// current-thread runtime *inside* the recorder guard — a `#[tokio::test]`
    /// would already own the thread's runtime and could not nest one.
    fn block_on<F: std::future::Future<Output = ()>>(fut: F) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut);
    }

    /// Build a file-backed pool (the production shape — `sqlite::memory:`
    /// has no real WAL) and return it with the database path.
    async fn file_backed(
        dir: &tempfile::TempDir,
        cfg: DatabaseConfig,
    ) -> (Pool, std::path::PathBuf) {
        let path = dir.path().join("falcon.db");
        let cfg = DatabaseConfig {
            url: format!("sqlite://{}?mode=rwc", path.display()),
            ..cfg
        };
        let pool = Pool::connect(&cfg).await.unwrap();
        pool.migrate().await.unwrap();
        (pool, path)
    }

    /// Write `rows` rows into a scratch table, one transaction each, so the
    /// WAL accumulates frames the way per-segment commits do in production.
    async fn write_burst(pool: &Pool, rows: usize) {
        sqlx::query("CREATE TABLE IF NOT EXISTS wal_burst (id INTEGER PRIMARY KEY, blob BLOB)")
            .execute(pool.sqlite())
            .await
            .unwrap();
        let payload = vec![0u8; 4096];
        for _ in 0..rows {
            sqlx::query("INSERT INTO wal_burst (blob) VALUES (?)")
                .bind(&payload[..])
                .execute(pool.sqlite())
                .await
                .unwrap();
        }
    }

    fn wal_len(path: &std::path::Path) -> u64 {
        let wal = path.with_file_name(format!(
            "{}-wal",
            path.file_name().unwrap().to_str().unwrap()
        ));
        std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0)
    }

    /// The checkpoint policy is **pinned, not inherited**. SQLite would apply
    /// `wal_autocheckpoint = 1000` implicitly and no `journal_size_limit` at
    /// all; both are stated so the durability policy is readable in one place
    /// and tunable for flash-wear-sensitive hosts.
    #[tokio::test]
    async fn pool_pins_the_wal_checkpoint_policy() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, _path) = file_backed(&dir, DatabaseConfig::default()).await;

        let (autocheckpoint,): (i64,) = sqlx::query_as("PRAGMA wal_autocheckpoint")
            .fetch_one(pool.sqlite())
            .await
            .unwrap();
        assert_eq!(autocheckpoint, 1000, "wal_autocheckpoint must be pinned");

        let (size_limit,): (i64,) = sqlx::query_as("PRAGMA journal_size_limit")
            .fetch_one(pool.sqlite())
            .await
            .unwrap();
        assert_eq!(size_limit, 67_108_864, "journal_size_limit must be pinned");
    }

    /// A non-default policy must actually reach the connection, otherwise the
    /// config keys are decoration.
    #[tokio::test]
    async fn checkpoint_policy_is_configurable() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, _path) = file_backed(
            &dir,
            DatabaseConfig {
                wal_autocheckpoint_pages: 4000,
                journal_size_limit_bytes: 1_048_576,
                ..DatabaseConfig::default()
            },
        )
        .await;

        let (autocheckpoint,): (i64,) = sqlx::query_as("PRAGMA wal_autocheckpoint")
            .fetch_one(pool.sqlite())
            .await
            .unwrap();
        assert_eq!(autocheckpoint, 4000);
        let (size_limit,): (i64,) = sqlx::query_as("PRAGMA journal_size_limit")
            .fetch_one(pool.sqlite())
            .await
            .unwrap();
        assert_eq!(size_limit, 1_048_576);
    }

    /// Auto-checkpointing must bound the WAL under sustained commits. With
    /// `wal_autocheckpoint` disabled the same burst grows the WAL without
    /// limit — that contrast is the point of pinning the policy.
    #[tokio::test]
    async fn wal_stays_bounded_across_a_write_burst() {
        let bounded_dir = tempfile::tempdir().unwrap();
        let (bounded, bounded_path) = file_backed(&bounded_dir, DatabaseConfig::default()).await;
        write_burst(&bounded, 400).await;
        let bounded_wal = wal_len(&bounded_path);

        let unbounded_dir = tempfile::tempdir().unwrap();
        let (unbounded, unbounded_path) = file_backed(
            &unbounded_dir,
            DatabaseConfig {
                wal_autocheckpoint_pages: 0,
                ..DatabaseConfig::default()
            },
        )
        .await;
        write_burst(&unbounded, 400).await;
        let unbounded_wal = wal_len(&unbounded_path);

        assert!(
            bounded_wal < unbounded_wal,
            "auto-checkpointing must bound the WAL: bounded={bounded_wal} unbounded={unbounded_wal}"
        );
    }

    /// Graceful shutdown leaves an empty WAL, so the next boot's `quick_check`
    /// reads the main database file alone. Without this, the WAL survives
    /// every restart at whatever size the last burst left it.
    #[tokio::test]
    async fn shutdown_checkpoint_truncates_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, path) = file_backed(&dir, DatabaseConfig::default()).await;
        write_burst(&pool, 50).await;
        assert!(wal_len(&path) > 0, "burst must leave WAL frames behind");

        pool.shutdown(true).await;
        assert_eq!(
            wal_len(&path),
            0,
            "TRUNCATE checkpoint must reset the WAL to empty"
        );
    }

    /// `checkpoint_on_shutdown = false` must genuinely skip the checkpoint.
    ///
    /// Asserted through the counter rather than the WAL file, deliberately:
    /// SQLite runs its own checkpoint when the last connection closes, so the
    /// `-wal` file ends up empty either way and file size cannot distinguish
    /// the two paths. What the flag actually controls is whether Falcon takes
    /// the writer lock for a `TRUNCATE` before closing.
    #[test]
    fn shutdown_without_checkpoint_does_not_checkpoint() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let (pool, _path) = file_backed(&dir, DatabaseConfig::default()).await;
                write_burst(&pool, 20).await;
                pool.shutdown(false).await;
            });
        });
        assert!(
            checkpoint_counters(&snapshotter).is_empty(),
            "no checkpoint may run when the flag is off"
        );
    }

    /// The catalog row `falcon_db_wal_checkpoint_total{mode,result}` must
    /// actually be emitted, with the pinned labels.
    #[test]
    fn shutdown_checkpoint_emits_the_pinned_counters() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let (pool, _path) = file_backed(&dir, DatabaseConfig::default()).await;
                write_burst(&pool, 20).await;
                pool.shutdown(true).await;
            });
        });
        assert_eq!(
            checkpoint_counters(&snapshotter),
            vec![("truncate".to_owned(), "ok".to_owned(), 1)],
            "one successful truncate checkpoint must be counted"
        );
    }

    /// Boot-time `quick_check` must refuse a corrupt database file with the
    /// dedicated `IntegrityCheck` error pointing at the backup runbook.
    #[tokio::test]
    async fn corrupted_database_fails_boot_integrity_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("falcon.db");
        let cfg = DatabaseConfig {
            url: format!("sqlite://{}?mode=rwc", path.display()),
            max_connections: 1,
            auto_migrate: true,
            ..DatabaseConfig::default()
        };

        // Create a healthy, migrated database, then close every connection so
        // the WAL is checkpointed into the main file.
        {
            let pool = Pool::connect(&cfg).await.unwrap();
            pool.migrate().await.unwrap();
            pool.sqlite().close().await;
        }

        // Flip bytes in the middle of the second page — past the header, so
        // the file still opens but its checksums/structure no longer verify.
        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() > 4200, "migrated db spans multiple pages");
        for b in bytes.get_mut(4100..4200).unwrap() {
            *b ^= 0xFF;
        }
        std::fs::write(&path, &bytes).unwrap();

        let err = Pool::connect(&cfg).await.unwrap_err();
        assert!(
            matches!(err, DbError::IntegrityCheck { .. }),
            "expected IntegrityCheck, got: {err}"
        );
        assert!(
            err.to_string().contains("docs/operations/backup.md"),
            "{err}"
        );
    }
}
