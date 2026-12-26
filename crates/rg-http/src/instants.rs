//! The dates a client names, held to the years every database keeps.
//!
//! MySQL writes a year as four digits, 1000 to 9999, and its driver refuses
//! any other; SQLite keeps a date as text, where a fifth digit sorts before the
//! first. RFC 3339 has four digits too, but an offset can carry the last day of
//! 9999 into the next year (card_92825dac99b1).

use chrono::{DateTime, Datelike as _, Utc};

use crate::error::AppError;

const YEARS: std::ops::RangeInclusive<i32> = 1000..=9999;

/// Read `value` of the request's `field`, which must name its offset.
pub(crate) fn parse(field: &str, value: &str) -> Result<DateTime<Utc>, AppError> {
    let instant = DateTime::parse_from_rfc3339(value).map_err(|_| {
        AppError::bad_request(format!(
            "{field} must be an RFC 3339 timestamp with an offset, e.g. 2030-01-01T00:00:00Z"
        ))
    })?;
    within_years(field, instant.with_timezone(&Utc))
}

/// `instant` when a database can keep it or compare with it.
pub(crate) fn within_years(field: &str, instant: DateTime<Utc>) -> Result<DateTime<Utc>, AppError> {
    if YEARS.contains(&instant.year()) {
        return Ok(instant);
    }
    Err(AppError::bad_request(format!(
        "{field} must be in the years {} to {}, in UTC",
        YEARS.start(),
        YEARS.end()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_is_read_in_utc_and_held_to_the_years_a_database_keeps() {
        for kept in [
            "1000-01-01T00:00:00Z",
            "1960-01-01T00:00:00+03:00",
            "2040-01-01T00:00:00Z",
            "9999-12-31T23:59:59.999999Z",
            "9999-12-31T23:59:59+01:00",
        ] {
            assert_eq!(
                parse("due_date", kept).unwrap(),
                kept.parse::<DateTime<Utc>>().unwrap()
            );
        }
        for refused in [
            "0999-12-31T23:59:59Z",
            "1000-01-01T00:00:00+01:00",
            "9999-12-31T23:59:59-01:00",
            "2030-01-01",
            "",
        ] {
            let error = parse("due_date", refused).unwrap_err();
            assert!(
                matches!(&error, AppError::BadRequest(message) if message.contains("due_date")),
                "{refused}: {error:?}"
            );
        }
    }
}
