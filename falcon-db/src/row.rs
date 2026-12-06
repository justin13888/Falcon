//! Reading a column the same way from either backend's row.
//!
//! A repository decodes its rows once, in a function generic over
//! [`DbRow`], so the row mapping cannot drift between SQLite and
//! PostgreSQL. A column type is usable when both backends decode it
//! ([`Column`]); the schemas keep that true by storing each Rust type in the
//! same storage form on both (adr/0036).

use sqlx::decode::Decode;
use sqlx::postgres::PgRow;
use sqlx::sqlite::SqliteRow;
use sqlx::types::Type;
use sqlx::{Postgres, Row as _, Sqlite};

/// A Rust type both backends decode from a column.
pub(crate) trait Column:
    for<'r> Decode<'r, Sqlite> + Type<Sqlite> + for<'r> Decode<'r, Postgres> + Type<Postgres>
{
}

impl<T> Column for T where
    T: for<'r> Decode<'r, Sqlite> + Type<Sqlite> + for<'r> Decode<'r, Postgres> + Type<Postgres>
{
}

/// A result row of either backend.
pub(crate) trait DbRow {
    /// Decode the column called `name`.
    fn column<T: Column>(&self, name: &str) -> Result<T, sqlx::Error>;
}

impl DbRow for SqliteRow {
    fn column<T: Column>(&self, name: &str) -> Result<T, sqlx::Error> {
        self.try_get(name)
    }
}

impl DbRow for PgRow {
    fn column<T: Column>(&self, name: &str) -> Result<T, sqlx::Error> {
        self.try_get(name)
    }
}
