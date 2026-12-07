//! The repository contract suite's harness (adr/0006, adr/0037).
//!
//! A contract test is an `async fn name(pool: Pool)` in a repository's test
//! module, listed in that module's [`contract_tests!`]. The macro runs it
//! once per backend, as `…::tests::sqlite::name` and
//! `…::tests::postgres::name`, each on a database nothing else touches:
//! a fresh SQLite file in its own temporary directory, or a fresh
//! PostgreSQL server in its own container. Nextest runs each test in its own
//! process, so nothing is shared between tests and their order is
//! irrelevant.
//!
//! The PostgreSQL arm needs a container runtime that testcontainers reaches
//! through `DOCKER_HOST` or the default Docker socket; without one it fails
//! rather than skipping, because a skipped contract test proves nothing.
//! `.config/nextest/container-host.sh` points `DOCKER_HOST` at a rootless
//! Podman socket when no Docker socket is present.

use falcon_core::DatabaseConfig;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::runners::AsyncRunner as _;
use testcontainers_modules::testcontainers::{ContainerAsync, ImageExt as _};

use crate::Pool;

/// The PostgreSQL image the suite runs against. The image's default
/// collation is `en_US.utf8`, not `C`, so the suite also proves the
/// `COLLATE "C"` columns order as SQLite does.
const POSTGRES_TAG: &str = "18";

/// A migrated database for one test, alive as long as this value is.
pub(crate) struct TestDb {
    pub(crate) pool: Pool,
    _owner: Owner,
}

/// What keeps the database alive: dropping it deletes the SQLite directory
/// or removes the PostgreSQL container.
enum Owner {
    Sqlite(#[allow(dead_code, reason = "held for its Drop")] tempfile::TempDir),
    Postgres(#[allow(dead_code, reason = "held for its Drop")] Box<ContainerAsync<Postgres>>),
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

    /// A PostgreSQL server of its own, started for this test.
    #[allow(clippy::unwrap_used)]
    pub(crate) async fn postgres() -> Self {
        let container = Postgres::default()
            .with_tag(POSTGRES_TAG)
            .start()
            .await
            .unwrap();
        let host = container.get_host().await.unwrap();
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
        Self {
            pool: migrated(url).await,
            _owner: Owner::Postgres(Box::new(container)),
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
        use crate::pool::Inner;
        use crate::testing::TestDb;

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
