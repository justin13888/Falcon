//! A PostgreSQL database for a test of whole server processes (adr/0037).

use std::os::unix::fs::symlink;
use std::path::PathBuf;

use sqlx::{AssertSqlSafe, Connection as _, PgConnection};
use uuid::Uuid;

/// The variable the nextest setup script sets to the server's socket
/// directory (`.config/nextest/postgres-server.sh`).
const SOCKET_DIR_ENV: &str = "FALCON_TEST_POSTGRES_SOCKET_DIR";

/// A database of its own on the run's PostgreSQL server, which any process
/// can reach at [`Self::url`]. Dies with the run's server.
///
/// Its test needs that server: it belongs in a module named `postgres`, by
/// which `.config/nextest.toml` picks the tests to start it for.
#[derive(Debug)]
pub struct PostgresDatabase {
    name: String,
    /// Holds a link to the socket directory: a socket path is limited to 107
    /// bytes, which one under a deep checkout can exceed.
    link: tempfile::TempDir,
}

impl PostgresDatabase {
    /// Create an empty database.
    ///
    /// # Panics
    ///
    /// Without the server, as under `cargo test`: a skipped test would prove
    /// nothing.
    pub async fn create() -> Self {
        let sockets = std::env::var_os(SOCKET_DIR_ENV).map(PathBuf::from).expect(
            "FALCON_TEST_POSTGRES_SOCKET_DIR is unset: run this test with cargo nextest, which \
             starts the PostgreSQL server",
        );
        let link = tempfile::tempdir().expect("a directory for the socket link");
        symlink(sockets, link.path().join("pg")).expect("link to the socket directory");
        let database = Self {
            name: format!("falcon_test_{}", Uuid::now_v7().simple()),
            link,
        };
        let mut admin = PgConnection::connect(&database.at("postgres"))
            .await
            .expect("connect to the run's PostgreSQL server");
        // The name is generated above: hex digits only.
        let create = format!("CREATE DATABASE \"{}\"", database.name);
        sqlx::raw_sql(AssertSqlSafe(create))
            .execute(&mut admin)
            .await
            .expect("create the test's database");
        database
    }

    /// The `database.url` of this database.
    #[must_use]
    pub fn url(&self) -> String {
        self.at(&self.name)
    }

    fn at(&self, database: &str) -> String {
        let socket = self.link.path().join("pg");
        format!(
            "postgres:///{database}?user=postgres&host={}",
            socket.display()
        )
    }
}
