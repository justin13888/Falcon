//! Timestamps as `TEXT`, in one fixed-width form, on both backends.
//!
//! Every timestamp column is `TEXT`, and the repositories filter and sort on
//! them with plain string comparison (`occurred_at >= $1`, `ORDER BY
//! started_at`). That is only correct if every stored value has the same
//! width, so the string order is the time order. jiff's `Display` prints
//! the shortest exact fraction (`…:00Z`, `…:00.5Z`), and `Z` sorts after
//! the digits, so `…:00Z` would compare later than `…:00.5Z`. [`SqlTimestamp`]
//! always writes nine fractional digits instead (see [`SqlTimestamp::to_text`]):
//! `2026-11-22T10:00:00.123456789Z`.
//!
//! PostgreSQL stores the same text rather than `timestamptz` (adr/0037):
//! `timestamptz` keeps microseconds, so a nanosecond `Timestamp` would not
//! round-trip, and the two backends would order ties differently. Its
//! timestamp columns are `COLLATE "C"`, so they compare byte by byte as
//! SQLite's do, whatever the database's default collation.

use jiff::Timestamp;
use sqlx::decode::Decode;
use sqlx::encode::{Encode, IsNull};
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgArgumentBuffer, PgTypeInfo, PgValueRef};
use sqlx::sqlite::{SqliteArgumentsBuffer, SqliteTypeInfo, SqliteValueRef};
use sqlx::types::Type;
use sqlx::{Postgres, Sqlite};

/// A [`Timestamp`] bound to or read from a `TEXT` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SqlTimestamp(pub(crate) Timestamp);

impl SqlTimestamp {
    /// The stored form: RFC 3339 in UTC with exactly nine fractional digits.
    /// Fixed-width, and so order-preserving, for years 0000 through 9999.
    pub(crate) fn to_text(self) -> String {
        format!("{:.9}", self.0)
    }
}

impl From<Timestamp> for SqlTimestamp {
    fn from(ts: Timestamp) -> Self {
        Self(ts)
    }
}

impl Type<Sqlite> for SqlTimestamp {
    fn type_info() -> SqliteTypeInfo {
        <str as Type<Sqlite>>::type_info()
    }

    fn compatible(ty: &SqliteTypeInfo) -> bool {
        <str as Type<Sqlite>>::compatible(ty)
    }
}

impl Encode<'_, Sqlite> for SqlTimestamp {
    fn encode_by_ref(&self, buf: &mut SqliteArgumentsBuffer) -> Result<IsNull, BoxDynError> {
        Encode::<Sqlite>::encode(self.to_text(), buf)
    }
}

impl<'r> Decode<'r, Sqlite> for SqlTimestamp {
    fn decode(value: SqliteValueRef<'r>) -> Result<Self, BoxDynError> {
        let text = <&str as Decode<Sqlite>>::decode(value)?;
        Ok(Self(text.parse::<Timestamp>()?))
    }
}

impl Type<Postgres> for SqlTimestamp {
    fn type_info() -> PgTypeInfo {
        <str as Type<Postgres>>::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        <str as Type<Postgres>>::compatible(ty)
    }
}

impl Encode<'_, Postgres> for SqlTimestamp {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        Encode::<Postgres>::encode(self.to_text(), buf)
    }
}

impl<'r> Decode<'r, Postgres> for SqlTimestamp {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        let text = <&str as Decode<Postgres>>::decode(value)?;
        Ok(Self(text.parse::<Timestamp>()?))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// 0001-01-01T00:00:00Z through 9999-12-31T23:59:59Z, in seconds.
    const MIN_SECOND: i64 = -62_135_596_800;
    const MAX_SECOND: i64 = 253_402_300_799;

    fn timestamp() -> impl Strategy<Value = Timestamp> {
        (MIN_SECOND..=MAX_SECOND, 0..1_000_000_000i32)
            .prop_map(|(s, ns)| Timestamp::new(s, ns).unwrap())
    }

    #[test]
    fn whole_and_fractional_seconds_have_the_same_width() {
        let whole = SqlTimestamp(Timestamp::new(1_700_000_000, 0).unwrap()).to_text();
        let half = SqlTimestamp(Timestamp::new(1_700_000_000, 500_000_000).unwrap()).to_text();
        assert_eq!(whole, "2023-11-14T22:13:20.000000000Z");
        assert_eq!(half, "2023-11-14T22:13:20.500000000Z");
        assert!(whole < half);
    }

    proptest! {
        /// String order is time order, which every `TEXT` comparison and
        /// `ORDER BY` on a timestamp column relies on.
        #[test]
        fn encoding_preserves_order(a in timestamp(), b in timestamp()) {
            let (ea, eb) = (SqlTimestamp(a).to_text(), SqlTimestamp(b).to_text());
            prop_assert_eq!(ea.len(), eb.len());
            prop_assert_eq!(ea.cmp(&eb), a.cmp(&b));
        }

        /// Nanosecond precision survives the round trip.
        #[test]
        fn encoding_round_trips(t in timestamp()) {
            prop_assert_eq!(SqlTimestamp(t).to_text().parse::<Timestamp>().unwrap(), t);
        }
    }

    /// The `sqlx` impls bind and read the same form through a real
    /// connection, nullable columns included.
    #[tokio::test]
    async fn binds_and_decodes_through_sqlite() {
        use sqlx::Connection as _;
        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .unwrap();
        let t = SqlTimestamp(Timestamp::new(1_700_000_000, 42).unwrap());
        let (stored, back, none): (String, SqlTimestamp, Option<SqlTimestamp>) =
            sqlx::query_as("SELECT ?1, ?1, ?2")
                .bind(t)
                .bind(None::<SqlTimestamp>)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(stored, "2023-11-14T22:13:20.000000042Z");
        assert_eq!(back, t);
        assert_eq!(none, None);
    }
}
