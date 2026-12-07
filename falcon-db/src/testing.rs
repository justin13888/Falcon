//! The repository contract suite's harness (adr/0006, adr/0037).
//!
//! A contract test is an `async fn name(pool: Pool)` in a repository's test
//! module, listed in that module's [`contract_tests!`]. The macro runs it
//! once per backend, as `…::tests::sqlite::name` and
//! `…::tests::postgres::name`, each on a database nothing else touches:
//! a fresh SQLite file in its own temporary directory, or a fresh
//! PostgreSQL database created for it. Nextest runs each test in its own
//! process, so nothing is shared between tests and their order is
//! irrelevant.
//!
//! The PostgreSQL databases live on one server per nextest run, which
//! `.config/nextest/postgres-server.sh` starts in a container with no
//! network. Tests reach it through a unix socket in a per-run directory,
//! which [`SOCKET_DIR_ENV`] names. No TCP port is published, so no test can
//! lose a race for one. Without that variable (e.g. under `cargo test`)
//! the PostgreSQL arm fails rather than skipping, because a skipped contract
//! test proves nothing.

use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::path::PathBuf;

use falcon_core::DatabaseConfig;
use sqlx::{AssertSqlSafe, Connection as _, PgConnection};
use uuid::Uuid;

use crate::Pool;

/// The variable the nextest setup script sets to the server's socket
/// directory.
pub(crate) const SOCKET_DIR_ENV: &str = "FALCON_TEST_POSTGRES_SOCKET_DIR";

/// A migrated database for one test, alive as long as this value is.
pub(crate) struct TestDb {
    pub(crate) pool: Pool,
    _owner: Owner,
}

/// What keeps the database alive: dropping it deletes the SQLite directory
/// or drops the PostgreSQL database.
enum Owner {
    Sqlite(#[allow(dead_code, reason = "held for its Drop")] tempfile::TempDir),
    Postgres(#[allow(dead_code, reason = "held for its Drop")] PgDatabase),
}

/// One test's database on the run's server.
pub(crate) struct PgDatabase {
    name: String,
    /// The socket directory, held open so connections reach it through
    /// `/proc/self/fd/N`. A socket path is limited to 107 bytes, which a
    /// directory under a deep checkout's target dir can exceed on its own.
    socket_dir: File,
}

impl PgDatabase {
    /// Create a database of its own on the run's server.
    #[allow(clippy::unwrap_used, clippy::panic, clippy::expect_used)]
    async fn create() -> Self {
        let dir = std::env::var_os(SOCKET_DIR_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                panic!(
                    "{SOCKET_DIR_ENV} is unset: the PostgreSQL contract tests need the server \
                 .config/nextest/postgres-server.sh starts, so run them with cargo nextest"
                )
            });
        let socket_dir = File::open(&dir)
            .unwrap_or_else(|e| panic!("open the socket directory {}: {e}", dir.display()));
        let db = Self {
            // v7's 74 random bits keep concurrent tests' names apart.
            name: format!("falcon_test_{}", Uuid::now_v7().simple()),
            socket_dir,
        };
        let mut admin = PgConnection::connect(&db.url("postgres"))
            .await
            .expect("connect to the run's PostgreSQL server");
        // The name is generated above: hex digits only.
        let create = format!("CREATE DATABASE \"{}\"", db.name);
        sqlx::raw_sql(AssertSqlSafe(create))
            .execute(&mut admin)
            .await
            .unwrap();
        admin.close().await.unwrap();
        db
    }

    /// The URL of `database` on the run's server, over its unix socket.
    fn url(&self, database: &str) -> String {
        format!(
            "postgres:///{database}?user=postgres&host=/proc/self/fd/{}",
            self.socket_dir.as_raw_fd()
        )
    }
}

impl Drop for PgDatabase {
    /// Best effort: a database left behind dies with the run's server, whose
    /// data directory is a tmpfs; dropping it only keeps a long run's memory
    /// flat. `FORCE` ends whatever connections the test's pool still holds.
    fn drop(&mut self) {
        let url = self.url("postgres");
        let drop = format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.name);
        // Drop cannot await, and runs on the test's runtime thread, which
        // cannot block on another future: use a runtime of its own.
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            rt.block_on(async {
                let mut admin = PgConnection::connect(&url).await.ok()?;
                sqlx::raw_sql(AssertSqlSafe(drop))
                    .execute(&mut admin)
                    .await
                    .ok()?;
                admin.close().await.ok()
            })
        })
        .join();
    }
}

impl TestDb {
    /// A file-backed SQLite database: the production shape, with a real WAL.
    #[allow(clippy::unwrap_used)]
    pub(crate) async fn sqlite() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("falcon.sqlite").display()
        );
        Self {
            pool: migrated(url).await,
            _owner: Owner::Sqlite(dir),
        }
    }

    /// A PostgreSQL database of its own, on the run's server.
    pub(crate) async fn postgres() -> Self {
        let db = PgDatabase::create().await;
        Self {
            pool: migrated(db.url(&db.name)).await,
            _owner: Owner::Postgres(db),
        }
    }
}

#[allow(clippy::unwrap_used)]
async fn migrated(url: String) -> Pool {
    let cfg = DatabaseConfig {
        url,
        max_connections: 4,
        ..DatabaseConfig::default()
    };
    let pool = Pool::connect(&cfg).await.unwrap();
    pool.migrate().await.unwrap();
    pool
}

/// Run each named `async fn(Pool)` of the calling module once per backend.
macro_rules! contract_tests {
    ($($name:ident),+ $(,)?) => {
        mod sqlite {
            $(
                #[tokio::test]
                async fn $name() {
                    let db = $crate::testing::TestDb::sqlite().await;
                    super::$name(db.pool.clone()).await;
                }
            )+
        }

        mod postgres {
            $(
                #[tokio::test]
                async fn $name() {
                    let db = $crate::testing::TestDb::postgres().await;
                    super::$name(db.pool.clone()).await;
                }
            )+
        }
    };
}
pub(crate) use contract_tests;

#[cfg(test)]
mod tests {
    // Under a `postgres` module so the nextest filter that starts the
    // PostgreSQL server selects them.
    mod postgres {
        use sqlx::{Connection as _, PgConnection};

        use crate::pool::Inner;
        use crate::testing::{Owner, PgDatabase, TestDb};

        #[allow(clippy::panic)]
        fn pg(db: &TestDb) -> &PgDatabase {
            match &db._owner {
                Owner::Postgres(pg) => pg,
                Owner::Sqlite(_) => panic!("not a PostgreSQL test database"),
            }
        }

        #[allow(clippy::unwrap_used, clippy::panic)]
        async fn current_database(db: &TestDb) -> String {
            let Inner::Postgres(pool) = db.pool.inner() else {
                panic!("not a PostgreSQL pool");
            };
            sqlx::query_scalar("SELECT current_database()")
                .fetch_one(pool)
                .await
                .unwrap()
        }

        /// Each test gets a database nothing else touches, never the
        /// server's shared `postgres` database.
        #[tokio::test]
        async fn each_test_db_is_a_database_of_its_own() {
            let a = TestDb::postgres().await;
            let b = TestDb::postgres().await;
            let (a_name, b_name) = (current_database(&a).await, current_database(&b).await);
            assert_eq!(a_name, pg(&a).name);
            assert_eq!(b_name, pg(&b).name);
            assert_ne!(a_name, b_name);
            assert_ne!(a_name, "postgres");
        }

        /// Dropping a test database drops it on the server, whether or not
        /// its pool's connections have closed yet.
        #[tokio::test]
        #[allow(clippy::unwrap_used)]
        async fn dropping_a_test_db_drops_its_database() {
            let observer = TestDb::postgres().await;
            let db = TestDb::postgres().await;
            let name = current_database(&db).await;
            drop(db);

            let mut admin = PgConnection::connect(&pg(&observer).url("postgres"))
                .await
                .unwrap();
            let left: i64 =
                sqlx::query_scalar("SELECT count(*) FROM pg_database WHERE datname = $1")
                    .bind(&name)
                    .fetch_one(&mut admin)
                    .await
                    .unwrap();
            assert_eq!(left, 0, "{name} outlived its TestDb");
        }

        /// The suite's server publishes no TCP port, so no test can lose a
        /// race for one (issue #115): it is reached only over its unix
        /// socket.
        #[tokio::test]
        #[allow(clippy::unwrap_used, clippy::panic)]
        async fn server_listens_on_no_tcp_address() {
            let db = TestDb::postgres().await;
            let Inner::Postgres(pool) = db.pool.inner() else {
                panic!("not a PostgreSQL pool");
            };
            let listen: String = sqlx::query_scalar("SHOW listen_addresses")
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(listen, "", "the test server must not listen on TCP");
        }
    }
}
