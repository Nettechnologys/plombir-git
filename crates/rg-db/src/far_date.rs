//! A date that may lie further away than a server's `TIMESTAMP` reaches.
//!
//! sqlx sends a `DateTime<Utc>` to MySQL as a `TIMESTAMP`. MariaDB makes a
//! `NULL` of such a value when it lies outside the range of that type, whatever
//! the column is, and says nothing: a token that was to expire in 9999 never did
//! (card_70f43ddf1617). The range is 1970 to 2106, and to 2038 before 11.5.
//!
//! A date with an offset is sent as text there, which a `DATETIME` column keeps
//! from the year 1000 to 9999. The other databases are sent what they were.

use std::fmt;
use std::ops::Deref;

use chrono::{DateTime, FixedOffset, SubsecRound as _, Utc};
use sea_orm::sea_query::{ArrayType, ColumnType, Nullable, Value, ValueType, ValueTypeErr};
use sea_orm::sqlx::{self, Row as _, ValueRef as _};
use sea_orm::{ColIdx, DatabaseBackend, DbErr, QueryResult, RuntimeErr, TryGetError, TryGetable};
use serde::{Deserialize, Serialize};

/// A moment a row keeps or is compared with, however far away.
///
/// The zero date, which a server that is not strict writes for one it cannot
/// hold, reads as [`FarDate::LOST`]: a limit that cannot be read has run out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FarDate(DateTime<Utc>);

impl FarDate {
    /// What stands in for a date that is there but says nothing.
    pub const LOST: Self = Self(DateTime::UNIX_EPOCH);

    /// `date` to compare the rows of a database with. SQLite keeps a moment in
    /// every digit it was given, so there the bound keeps its own.
    pub fn bound(backend: DatabaseBackend, date: DateTime<Utc>) -> Self {
        match backend {
            DatabaseBackend::Sqlite => Self(date),
            _ => date.into(),
        }
    }
}

impl From<DateTime<Utc>> for FarDate {
    /// Held to the microseconds a server keeps: text with more is rounded up,
    /// which takes the last second of 9999 out of range.
    fn from(date: DateTime<Utc>) -> Self {
        Self(date.trunc_subsecs(6))
    }
}

impl From<FarDate> for DateTime<Utc> {
    fn from(date: FarDate) -> Self {
        date.0
    }
}

impl Deref for FarDate {
    type Target = DateTime<Utc>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for FarDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl PartialEq<DateTime<Utc>> for FarDate {
    fn eq(&self, other: &DateTime<Utc>) -> bool {
        self.0 == *other
    }
}

impl PartialOrd<DateTime<Utc>> for FarDate {
    fn partial_cmp(&self, other: &DateTime<Utc>) -> Option<std::cmp::Ordering> {
        self.0.partial_cmp(other)
    }
}

impl From<FarDate> for Value {
    fn from(date: FarDate) -> Self {
        date.0.fixed_offset().into()
    }
}

impl Nullable for FarDate {
    fn null() -> Value {
        <DateTime<FixedOffset> as Nullable>::null()
    }
}

impl ValueType for FarDate {
    fn try_from(value: Value) -> Result<Self, ValueTypeErr> {
        <DateTime<FixedOffset> as ValueType>::try_from(value).map(|date| Self(date.to_utc()))
    }

    fn type_name() -> String {
        "FarDate".to_owned()
    }

    fn array_type() -> ArrayType {
        <DateTime<FixedOffset> as ValueType>::array_type()
    }

    fn column_type() -> ColumnType {
        ColumnType::TimestampWithTimeZone
    }
}

impl TryGetable for FarDate {
    fn try_get_by<I: ColIdx>(row: &QueryResult, index: I) -> Result<Self, TryGetError> {
        if let Some(row) = row.try_as_mysql_row() {
            let raw = row
                .try_get_raw(index.as_sqlx_mysql_index())
                .map_err(unread)?;
            // The driver calls the zero date null; only a null has no bytes.
            if raw.is_null() && <&[u8] as sqlx::Decode<'_, sqlx::MySql>>::decode(raw).is_ok() {
                return Ok(Self::LOST);
            }
        }
        DateTime::<Utc>::try_get_by(row, index).map(Self)
    }
}

fn unread(error: sqlx::Error) -> TryGetError {
    TryGetError::DbErr(DbErr::Query(RuntimeErr::SqlxError(error.into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_is_sent_as_text_a_server_keeps_whole() {
        let sent = |date: &str| {
            let date = FarDate::from(date.parse::<DateTime<Utc>>().unwrap());
            Value::from(date).chrono_as_naive_utc_in_string().unwrap()
        };
        assert_eq!(sent("2040-01-01T03:00:00+03:00"), "2040-01-01 00:00:00");
        // One digit more, and a server rounds it into the year 10000.
        assert_eq!(
            sent("9999-12-31T23:59:59.9999999Z"),
            "9999-12-31 23:59:59.999999"
        );
    }
}
