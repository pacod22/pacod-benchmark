//! Times at the database's edge. The code keeps instants as `jiff::Timestamp`; sqlx reads and
//! writes `timestamptz` as `time::OffsetDateTime`, and they are converted here and nowhere else.
//! (jiff-sqlx for sqlx 0.9 needs jiff 1, which the rest of pacod does not use.) The rows with times
//! therefore implement `FromRow` by hand, with [`at`] and [`at_opt`].

use jiff::Timestamp;
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;

/// A `timestamptz` as read. PostgreSQL keeps microseconds, which both types hold exactly.
pub fn from_pg(t: OffsetDateTime) -> Timestamp {
    Timestamp::from_nanosecond(t.unix_timestamp_nanos()).expect("a timestamptz is within jiff's range")
}

/// A time to bind to a `timestamptz`.
pub fn to_pg(t: Timestamp) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(t.as_nanosecond()).expect("a jiff time is within time's range")
}

pub fn to_pg_opt(t: Option<Timestamp>) -> Option<OffsetDateTime> {
    t.map(to_pg)
}

/// The `timestamptz` column `col` of a row.
pub fn at(row: &PgRow, col: &str) -> sqlx::Result<Timestamp> {
    Ok(from_pg(row.try_get(col)?))
}

/// The `timestamptz` column `col` of a row, which may be null.
pub fn at_opt(row: &PgRow, col: &str) -> sqlx::Result<Option<Timestamp>> {
    Ok(row.try_get::<Option<OffsetDateTime>, _>(col)?.map(from_pg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_crosses_the_edge_unchanged() {
        for s in
            ["2026-12-02T11:15:23Z", "2026-12-02T11:15:23.123456Z", "1970-01-01T00:00:00Z", "1969-12-31T23:59:59.5Z"]
        {
            let t: Timestamp = s.parse().unwrap();
            assert_eq!(from_pg(to_pg(t)), t, "{s}");
        }
        assert_eq!(to_pg("2026-12-02T11:15:23.120Z".parse().unwrap()).unix_timestamp(), 1_796_210_123);
    }
}
