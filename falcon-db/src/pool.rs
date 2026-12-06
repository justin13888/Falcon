//! Connection pool wrapper.
//!
//! Falcon uses SQLite via `sqlx`. The wrapper exists so the rest of the
//! workspace doesn't import `sqlx` types directly and so we can apply our
//! preferred pragmas (WAL, foreign keys, busy_timeout) in one place.

use std::str::FromStr;
use std::time::Duration;

use falcon_core::DatabaseConfig;
use sqlx::ConnectOptions as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use tracing::{info, instrument, warn};

use crate::error::DbError;

/// Pool of SQLite connections shared across repositories.
#[derive(Debug, Clone)]
pub struct Pool {
    pool: sqlx::SqlitePool,
}

impl Pool {
    /// Open a pool from a database URL like `sqlite::memory:` or
    /// `sqlite://data/falcon.sqlite?mode=rwc`.
    #[instrument(skip(config), fields(url = %sanitize_url(&config.url)))]
    pub async fn connect(config: &DatabaseConfig) -> Result<Self, DbError> {
        let mut opts = SqliteConnectOptions::from_str(&config.url)
            .map_err(DbError::Connect)?
            .journal_mode(SqliteJournalMode::Wal)
            // `FULL`, not `NORMAL` ([db/repositories] D1): in WAL mode
            // `NORMAL` skips the WAL fsync at commit, so a power loss (not a
            // process crash) can drop transactions the caller was told had
            // committed. Segment bytes are fsynced on close, so a dropped
            // `segments` row would leave footage on disk that is permanently
            // invisible to the API (bytes-without-row) — and eventually
            // orphan-swept. One fsync per commit at ~0.5 rows/s per camera
            // is trivial on the SSD the metadata plane runs on
            // ([operations/backup-restore] A3).
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5))
            // Checkpoint policy, stated rather than inherited ([db/repositories]
            // D9). SQLite applies `wal_autocheckpoint = 1000` implicitly; left
            // implicit, the only durability knob an operator can see is
            // `synchronous`, and the WAL's growth bound is invisible. Both
            // pragmas are per-connection, so they ride the connect options and
            // therefore apply to every pooled connection including ones opened
            // later to satisfy demand.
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

        // Boot-time integrity check, unconditional ([db/repositories] D):
        // the metadata database stays small (segment bytes live in object
        // storage; writes arrive at ~0.5 Hz per camera), so `quick_check`
        // costs milliseconds — and booting on a corrupt database would turn
        // every later query into an undiagnosable failure. `quick_check(1)`
        // reports the first problem only; a clean database yields one `ok`
        // row.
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
        Ok(Self { pool })
    }

    /// Apply the embedded SQLite migrations under `./migrations/sqlite`.
    #[instrument(skip(self))]
    pub async fn migrate(&self) -> Result<(), DbError> {
        sqlx::migrate!("./migrations/sqlite")
            .run(&self.pool)
            .await
            .map_err(DbError::Migrate)?;
        info!("migrations applied");
        Ok(())
    }

    /// Access the underlying sqlx pool. Repository implementations live in
    /// this crate; nothing outside should need this.
    pub(crate) fn inner(&self) -> &sqlx::SqlitePool {
        &self.pool
    }

    /// Publish the pool gauges `falcon_db_pool_connections{state ∈ {idle,
    /// active}}` from the pool's current counters
    /// ([core/observability] catalog). Called periodically by the composition
    /// root's `db-pool-metrics` task; cheap (two atomic reads).
    pub fn sample_metrics(&self) {
        let size = u64::from(self.pool.size());
        let idle = u64::try_from(self.pool.num_idle()).unwrap_or(0);
        let active = size.saturating_sub(idle);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_db_pool_connections", "state" => "idle").set(idle as f64);
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("falcon_db_pool_connections", "state" => "active").set(active as f64);
    }

    /// Run `PRAGMA wal_checkpoint(TRUNCATE)`: move every committed WAL frame
    /// into the main database file and reset the `-wal` file to empty
    /// ([db/repositories] D9).
    ///
    /// `TRUNCATE` takes the writer lock, so this is called at graceful
    /// shutdown *after* every writer has drained, never on the hot path. It
    /// is best-effort by design: a checkpoint that loses a race with the 5 s
    /// `busy_timeout` costs a larger WAL on the next boot and nothing else —
    /// every committed transaction is already durable in the WAL by
    /// `synchronous=FULL` (D1), so failing here can never lose data. The
    /// failure is logged and counted, not propagated.
    ///
    /// Emits `falcon_db_wal_checkpoint_seconds{mode}` and
    /// `falcon_db_wal_checkpoint_total{mode,result}`
    /// ([core/observability] catalog).
    pub async fn checkpoint_truncate(&self) {
        let started = std::time::Instant::now();
        // `wal_checkpoint` returns a row (busy, log, checkpointed); a `busy`
        // of 1 means the writer lock was not obtained and the checkpoint was
        // incomplete, which SQLite reports without raising an error.
        let outcome: Result<(i64, i64, i64), sqlx::Error> =
            sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
                .fetch_one(&self.pool)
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
    /// `database.checkpoint_on_shutdown` is set ([db/repositories] D9).
    ///
    /// Ordering matters: the checkpoint must precede the close, because a
    /// pool with no open connection cannot run a pragma.
    pub async fn shutdown(&self, checkpoint: bool) {
        if checkpoint {
            self.checkpoint_truncate().await;
        }
        self.pool.close().await;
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
        Ok(pool)
    }
}

fn sanitize_url(url: &str) -> String {
    // Strip query params (could contain credentials in non-sqlite backends);
    // for the sqlite URLs we use, this is just defensive.
    url.split('?').next().unwrap_or(url).to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::*;

    #[tokio::test]
    async fn in_memory_pool_runs_migrations() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        // Querying after migrate proves the schema is in place.
        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cameras")
            .fetch_one(pool.inner())
            .await
            .unwrap();
        assert_eq!(row.0, 0);
    }

    /// The pool must run `synchronous=FULL` ([db/repositories] D1): in WAL
    /// mode `NORMAL` does not fsync the WAL at commit, so a power loss could
    /// drop a committed `segments` row whose bytes were already fsynced —
    /// bytes-without-row, footage invisible to the API. Asserted against a
    /// file-backed pool (the production shape, where WAL is real) by querying
    /// the effective pragma: `PRAGMA synchronous` reports FULL as `2`.
    #[tokio::test]
    async fn pool_connections_run_synchronous_full() {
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
            .fetch_one(pool.inner())
            .await
            .unwrap();
        assert_eq!(journal_mode, "wal");

        let (synchronous,): (i64,) = sqlx::query_as("PRAGMA synchronous")
            .fetch_one(pool.inner())
            .await
            .unwrap();
        assert_eq!(synchronous, 2, "PRAGMA synchronous must be FULL (2)");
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
            .execute(pool.inner())
            .await
            .unwrap();
        let payload = vec![0u8; 4096];
        for _ in 0..rows {
            sqlx::query("INSERT INTO wal_burst (blob) VALUES (?)")
                .bind(&payload[..])
                .execute(pool.inner())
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

    /// The checkpoint policy is **pinned, not inherited** ([db/repositories]
    /// D9). SQLite would apply `wal_autocheckpoint = 1000` implicitly and no
    /// `journal_size_limit` at all; both are stated so the durability policy
    /// is readable in one place and tunable for flash-wear-sensitive hosts.
    #[tokio::test]
    async fn pool_pins_the_wal_checkpoint_policy() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, _path) = file_backed(&dir, DatabaseConfig::default()).await;

        let (autocheckpoint,): (i64,) = sqlx::query_as("PRAGMA wal_autocheckpoint")
            .fetch_one(pool.inner())
            .await
            .unwrap();
        assert_eq!(autocheckpoint, 1000, "wal_autocheckpoint must be pinned");

        let (size_limit,): (i64,) = sqlx::query_as("PRAGMA journal_size_limit")
            .fetch_one(pool.inner())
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
            .fetch_one(pool.inner())
            .await
            .unwrap();
        assert_eq!(autocheckpoint, 4000);
        let (size_limit,): (i64,) = sqlx::query_as("PRAGMA journal_size_limit")
            .fetch_one(pool.inner())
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

    /// Graceful shutdown leaves an empty WAL, so the next boot's
    /// `quick_check` reads the main database file alone ([db/repositories]
    /// D9). Without this, the WAL survives every restart at whatever size the
    /// last burst left it.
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
    /// actually be emitted, with the pinned labels
    /// ([core/observability]).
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
            pool.inner().close().await;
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
        assert!(err.to_string().contains("backup-restore"), "{err}");
    }
}
