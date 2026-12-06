//! Connection pool wrapper.
//!
//! Falcon persists through `sqlx` to one of two backends (adr/0006): SQLite
//! for a single node and PostgreSQL for HA. The wrapper keeps `sqlx` types
//! out of the rest of the workspace, picks the backend from the URL, and
//! applies each backend's connection settings (SQLite's WAL, foreign keys
//! and busy_timeout pragmas) in one place.

use std::ops::Range;
use std::str::FromStr;
use std::time::Duration;

use falcon_core::DatabaseConfig;
use sqlx::ConnectOptions as _;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use tracing::{info, instrument, warn};

use crate::error::DbError;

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
    #[instrument(skip(self))]
    pub async fn migrate(&self) -> Result<(), DbError> {
        match &self.inner {
            Inner::Sqlite(pool) => sqlx::migrate!("./migrations/sqlite").run(pool).await,
            Inner::Postgres(pool) => sqlx::migrate!("./migrations/postgres").run(pool).await,
        }
        .map_err(DbError::Migrate)?;
        info!("migrations applied");
        Ok(())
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
    /// active}}` from the pool's current counters
    /// ([core/observability] catalog). Called periodically by the composition
    /// root's `db-pool-metrics` task; cheap (two atomic reads).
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
    /// into the main database file and reset the `-wal` file to empty
    /// ([db/repositories] D9).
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
    /// `falcon_db_wal_checkpoint_total{mode,result}`
    /// ([core/observability] catalog).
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
    /// `database.checkpoint_on_shutdown` is set ([db/repositories] D9).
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

/// The URL with what may hold a secret removed, for logs and errors: the
/// query string (`?password=…` is legal in a PostgreSQL URL) and the
/// userinfo's password (`postgres://user:secret@host`). A string that is
/// not a URL may be a libpq keyword/value string (`host=db password=…`), so
/// its `password` pair is dropped too. A string is a URL only where what
/// precedes its first `://` is an RFC 3986 scheme, so a keyword/value
/// string holding `://` in a value is still read as one; a URL inside such a
/// string, as a word or a value, loses its userinfo password there too.
/// Both kinds of password span are found on the original string and every
/// one is removed, so neither reading can hide a password from the other.
fn sanitize_url(url: &str) -> String {
    let Some((scheme, rest)) = url
        .split_once("://")
        .filter(|(scheme, _)| is_url_scheme(scheme))
    else {
        let mut spans = userinfo_password_spans(url);
        spans.extend(password_pair_spans(url));
        let kept = without_spans(url, &spans);
        let kept = kept.trim();
        return kept.split('?').next().unwrap_or(kept).to_owned();
    };
    let rest = rest.split('?').next().unwrap_or(rest);
    let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    match authority.rsplit_once('@') {
        Some((userinfo, host)) => {
            let user = userinfo.split(':').next().unwrap_or_default();
            format!("{scheme}://{user}@{host}{path}")
        }
        None => format!("{scheme}://{rest}"),
    }
}

/// Whether `s` is an RFC 3986 scheme: a letter, then letters, digits, `+`,
/// `-`, or `.`. No scheme holds the `=` or whitespace of a libpq pair.
fn is_url_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// The byte span of every libpq `password = value` pair in `s`, each with
/// the whitespace before it, so removing it leaves the words around it
/// separated as they were. A value is single-quoted (with `\'` and `\\`
/// escapes) or runs to the next unescaped whitespace, as libpq parses a
/// keyword/value connection string.
fn password_pair_spans(s: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut pos = 0;
    while pos < s.len() {
        let word_start = s.len() - s[pos..].trim_start().len();
        let rest = &s[word_start..];
        if rest.is_empty() {
            break;
        }
        let key_end = rest
            .find(|c: char| c == '=' || c.is_whitespace())
            .unwrap_or(rest.len());
        let Some(value) = rest[key_end..].trim_start().strip_prefix('=') else {
            // A bare word, not a pair (`sqlite::memory:`, a file path).
            pos = word_start + key_end;
            continue;
        };
        let value = value.trim_start();
        let end = s.len() - value.len() + value_len(value);
        if &rest[..key_end] == "password" {
            spans.push(pos..end);
        }
        pos = end;
    }
    spans
}

/// The byte span of the userinfo password after every `://` in `s`: from
/// the userinfo's first `:` to its last `@`. The authority runs to the next
/// `/` or `?`, exactly as the URL branch of [`sanitize_url`] reads it, so a
/// password holding `#`, a quote, or whitespace is spanned here as it is
/// dropped there.
fn userinfo_password_spans(s: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut pos = 0;
    while let Some(i) = s[pos..].find("://") {
        let start = pos + i + "://".len();
        let tail = &s[start..];
        let authority_len = tail.find(['/', '?']).unwrap_or(tail.len());
        if let Some((userinfo, _)) = tail[..authority_len].rsplit_once('@')
            && let Some(colon) = userinfo.find(':')
        {
            spans.push(start + colon..start + userinfo.len());
        }
        pos = start + authority_len;
    }
    spans
}

/// `s` without any byte that falls inside one of `spans`.
fn without_spans(s: &str, spans: &[Range<usize>]) -> String {
    s.char_indices()
        .filter(|(i, _)| !spans.iter().any(|span| span.contains(i)))
        .map(|(_, c)| c)
        .collect()
}

/// The byte length of the libpq value `s` starts with.
fn value_len(s: &str) -> usize {
    let quoted = s.starts_with('\'');
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(usize::from(quoted)) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '\'' if quoted => return i + 1,
            c if !quoted && c.is_whitespace() => return i,
            _ => {}
        }
    }
    s.len()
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

    /// A PostgreSQL URL carries its password in the userinfo or the query;
    /// neither may reach a log line or an error message.
    #[test]
    fn sanitized_urls_hold_no_password() {
        for (url, shown) in [
            (
                "postgres://falcon:s3cret@db:5432/falcon",
                "postgres://falcon@db:5432/falcon",
            ),
            (
                "postgres://falcon@db/falcon?password=s3cret",
                "postgres://falcon@db/falcon",
            ),
            ("postgres://db/falcon", "postgres://db/falcon"),
            (
                "postgres://user:p@ss:w@rd@db/falcon",
                "postgres://user@db/falcon",
            ),
            (
                "sqlite://data/falcon.sqlite?mode=rwc",
                "sqlite://data/falcon.sqlite",
            ),
            ("sqlite::memory:", "sqlite::memory:"),
            ("sqlite::memory:?cache=shared", "sqlite::memory:"),
            ("data/falcon.sqlite", "data/falcon.sqlite"),
        ] {
            assert_eq!(sanitize_url(url), shown, "{url}");
        }
    }

    /// A libpq keyword/value string is not a URL, but carries its password
    /// as a `password=` pair, quoted or not, with or without spaces around
    /// `=`; the pair is dropped and every other pair kept.
    #[test]
    fn sanitized_key_value_strings_hold_no_password() {
        for (dsn, shown) in [
            ("host=db password=s3cret", "host=db"),
            (
                "host=db password=s3cret dbname=falcon",
                "host=db dbname=falcon",
            ),
            ("password = s3cret host=db", "host=db"),
            (
                "host=db password='s3 cret' user=falcon",
                "host=db user=falcon",
            ),
            (
                r"host=db password='it\'s s3cret' user=falcon",
                "host=db user=falcon",
            ),
            (
                r"host=db password=s3\ cret user=falcon",
                "host=db user=falcon",
            ),
            ("host=db password=s3?cret", "host=db"),
            ("host=db user=falcon", "host=db user=falcon"),
            // `://` in a later value or in the password itself does not
            // make the string a URL: no URL scheme holds `=` or whitespace.
            (
                "host=db password=s3cret application_name=a://b",
                "host=db application_name=a://b",
            ),
            (
                "host=db password=s3://cret user=falcon",
                "host=db user=falcon",
            ),
            ("password=s3://cret host=db", "host=db"),
            (
                "host=db password='s3 ://cret' user=falcon",
                "host=db user=falcon",
            ),
        ] {
            let sanitized = sanitize_url(dsn);
            assert_eq!(sanitized, shown, "{dsn}");
            assert!(!sanitized.contains("s3"), "{dsn} -> {sanitized}");
        }
    }

    /// A string the scheme guard does not read as a URL can still hold one,
    /// as a bare word or inside a value; its userinfo password is dropped
    /// there too, as the URL branch drops it.
    #[test]
    fn urls_inside_key_value_strings_hold_no_password() {
        for (dsn, shown) in [
            (
                " postgres://falcon:s3cret@db/falcon",
                "postgres://falcon@db/falcon",
            ),
            (
                "dbname=postgresql://falcon:s3cret@db/falcon",
                "dbname=postgresql://falcon@db/falcon",
            ),
            (
                "host=db dbname='postgresql://falcon:s3cret@db/falcon' user=falcon",
                "host=db dbname='postgresql://falcon@db/falcon' user=falcon",
            ),
            (
                "dbname=postgresql://falcon:s3:c@ret@db/falcon",
                "dbname=postgresql://falcon@db/falcon",
            ),
            (
                "application_name=a://falcon@db host=db",
                "application_name=a://falcon@db host=db",
            ),
            // A password holding `#`, a quote, or whitespace: the URL branch
            // ends the authority only at `/` or `?`, so neither does this.
            (
                " postgres://falcon:pa#s3cret@db/falcon",
                "postgres://falcon@db/falcon",
            ),
            (
                " postgres://falcon:pa's3cret@db/falcon",
                "postgres://falcon@db/falcon",
            ),
            (
                "dbname=postgres://falcon:pa s3cret@db/falcon",
                "dbname=postgres://falcon@db/falcon",
            ),
            // A password holding ` password=`: the userinfo span runs to its
            // last `@`, and libpq reads `1@db/falcon` as a password value, so
            // both spans go and nothing of either password is left.
            (
                "dbname=postgres://falcon:s3cret password=1@db/falcon",
                "dbname=postgres://falcon",
            ),
            // A quoted value holding `://` and a `:` before its closing
            // quote, then an `@` and a password pair: the userinfo span runs
            // across the closing quote, and the pair is still dropped.
            (
                "application_name='http://host:8080' user=me@corp password=s3cret",
                "application_name='http://host@corp",
            ),
        ] {
            let sanitized = sanitize_url(dsn);
            assert_eq!(sanitized, shown, "{dsn}");
            assert!(!sanitized.contains("s3"), "{dsn} -> {sanitized}");
        }
    }

    proptest::proptest! {
        /// Wherever `://` falls in a keyword/value string, before, inside,
        /// or after the password, the password never reaches the output.
        #[test]
        fn no_key_value_string_leaks_its_password(
            before in "[a-z_]{1,8}=[a-z0-9:/]{1,8}",
            secret in "S[A-Z0-9:/]{0,12}",
            after in "[a-z_]{1,8}=[a-z0-9:/]{0,8}",
        ) {
            let dsn = format!("{before} password={secret} {after}");
            let sanitized = sanitize_url(&dsn);
            proptest::prop_assert!(
                !sanitized.contains(&secret),
                "{} -> {}", dsn, sanitized
            );
        }

        /// A URL the scheme guard rejects loses its userinfo password
        /// whatever the password holds short of the `/`, `?`, and `@` that
        /// end it, as the URL branch reads it, a ` password=` pair included.
        #[test]
        fn no_rejected_url_leaks_its_userinfo_password(
            prefix in "( |[a-z_]{1,8}=|[a-z_]{1,8}=')",
            secret in "S[A-Z0-9:#' ]{0,12}",
            pair in proptest::option::of("[A-Z0-9:#' ]{0,6}"),
        ) {
            let tail = pair.map(|v| format!(" password={v}")).unwrap_or_default();
            let dsn = format!("{prefix}postgres://falcon:{secret}{tail}@db/falcon");
            let sanitized = sanitize_url(&dsn);
            proptest::prop_assert!(
                !sanitized.contains(&secret),
                "{} -> {}", dsn, sanitized
            );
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

    /// The checkpoint policy is **pinned, not inherited** ([db/repositories]
    /// D9). SQLite would apply `wal_autocheckpoint = 1000` implicitly and no
    /// `journal_size_limit` at all; both are stated so the durability policy
    /// is readable in one place and tunable for flash-wear-sensitive hosts.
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
        assert!(err.to_string().contains("backup-restore"), "{err}");
    }
}
