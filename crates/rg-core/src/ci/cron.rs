//! The `on: schedule` cron dialect, as GitHub Actions reads it.
//!
//! Five fields, evaluated in UTC or in the time zone of the entry ([`TimeZone`]):
//! minute, hour, day of month, month, day of week. Each field is a comma-separated list of `*`, a value, a range `a-b`,
//! or either of those with a `/step`. Months and weekdays may also be written
//! by their three-letter English names, in any case. That is the POSIX `crontab`
//! syntax GitHub documents, and nothing more:
//!
//! - The `@hourly` / `@daily` / `@weekly` family is refused by name. GitHub
//!   does not accept it, so a workflow that spells it has never run there, and
//!   reading it here would make the same file mean two different things.
//! - A sixth field (seconds, or a year) is refused: one of the cron dialects
//!   that has it would read `0 0 3 * * *` as "03:00 every day" and another as
//!   "midnight on the 3rd".
//! - `N/step` with no range is read the way Gitea's scheduler reads it — the
//!   range `N-<max>` with that step — because a workflow moved from Gitea
//!   carries that spelling, and that is the only meaning any dialect gives it.
//!
//! Day of month and day of week follow the classic rule: when both are
//! restricted (neither starts with `*`), a day matches if *either* does —
//! `0 0 1 * MON` fires on the 1st and on every Monday. When either starts with
//! `*`, both have to match, which with the other one starred is just the other.
//!
//! A schedule that can never fire — `0 0 30 2 *` — is refused rather than
//! accepted: it would parse, be listed as a schedule, and never produce a run,
//! which is the silence `on:` validation exists to prevent.

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};

/// How far back [`CronSchedule::latest_tick_at_or_before`] looks for a day the
/// schedule fires on.
///
/// Long enough for the rarest schedule a five-field cron can say: February 29th
/// restricted to one weekday recurs only every 28 years, but nothing that rare
/// is worth a wider search — a schedule whose last tick is further away than
/// this has, for the scheduler's purposes, not fired.
const LOOKBACK_DAYS: i64 = 366 * 8;
const LOOKBACK: Duration = Duration::days(LOOKBACK_DAYS);

/// The `timezone:` of an entry, by its name in the IANA database.
///
/// The rules are those the server was built with, not those of the system it runs on: a
/// container often has none, and two replicas have to agree on every tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeZone(jiff::tz::TimeZone);

impl TimeZone {
    /// The zone called `name`, in upper or lower case, or what is wrong with the name.
    pub fn named(name: &str) -> Result<Self, String> {
        jiff::tz::TimeZoneDatabase::bundled()
            .get(name)
            .ok()
            .filter(|zone| zone.iana_name().is_some())
            .map(Self)
            .ok_or_else(|| {
                "it is no name of the IANA time zone database, such as `Europe/Prague` or \
                 `America/New_York`"
                    .to_string()
            })
    }

    /// The name as the database spells it.
    pub fn name(&self) -> &str {
        self.0.iana_name().unwrap_or_default()
    }

    /// How far the zone is ahead of UTC at `at`.
    fn offset_at(&self, at: DateTime<Utc>) -> Option<Duration> {
        let at = jiff::Timestamp::from_second(at.timestamp()).ok()?;
        Some(Duration::seconds(self.0.to_offset(at).seconds().into()))
    }

    /// When the clock was last changed, `at` included, and how far ahead of UTC it had
    /// been until then.
    fn last_change(&self, at: DateTime<Utc>) -> Option<(DateTime<Utc>, Duration)> {
        let after = jiff::Timestamp::from_second(at.timestamp().checked_add(1)?).ok()?;
        self.0.preceding(after).find_map(|change| {
            let changed = DateTime::from_timestamp(change.timestamp().as_second(), 0)?;
            let before = self.offset_at(changed.checked_sub_signed(Duration::seconds(1))?)?;
            // A change of the name alone, or of what counts as summer time, is none.
            (Some(before) != self.offset_at(changed)).then_some((changed, before))
        })
    }
}

/// A parsed `on: schedule` cron expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minutes: u64,
    hours: u32,
    days_of_month: u32,
    months: u16,
    days_of_week: u8,
    /// Whether the hour field was written starting with `*`.
    hour_star: bool,
    /// Whether the day-of-month field was written starting with `*`.
    dom_star: bool,
    /// Whether the day-of-week field was written starting with `*`.
    dow_star: bool,
}

struct Field {
    name: &'static str,
    min: u32,
    max: u32,
    names: &'static [&'static str],
}

const MINUTE: Field = Field {
    name: "minute",
    min: 0,
    max: 59,
    names: &[],
};
const HOUR: Field = Field {
    name: "hour",
    min: 0,
    max: 23,
    names: &[],
};
const DAY_OF_MONTH: Field = Field {
    name: "day of month",
    min: 1,
    max: 31,
    names: &[],
};
const MONTH: Field = Field {
    name: "month",
    min: 1,
    max: 12,
    names: &[
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ],
};
const DAY_OF_WEEK: Field = Field {
    name: "day of week",
    min: 0,
    max: 6,
    names: &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"],
};

impl Field {
    fn value(&self, text: &str) -> Result<u32, String> {
        if let Some(index) = self
            .names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(text))
        {
            return Ok(self.min + index as u32);
        }
        let value: u32 = text
            .parse()
            .ok()
            .filter(|_| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .ok_or_else(|| {
                let names = if self.names.is_empty() {
                    String::new()
                } else {
                    format!(" or one of {}", self.names.join(", "))
                };
                format!(
                    "the {} field has `{text}`, which is not a number from {} to {}{names}",
                    self.name, self.min, self.max
                )
            })?;
        if !(self.min..=self.max).contains(&value) {
            return Err(format!(
                "the {} field has {value}, outside {}-{}",
                self.name, self.min, self.max
            ));
        }
        Ok(value)
    }

    /// The set of values one field selects, as a bit mask indexed by value.
    fn parse(&self, text: &str) -> Result<u64, String> {
        let mut mask = 0u64;
        for item in text.split(',') {
            if item.is_empty() {
                return Err(format!(
                    "the {} field `{text}` has an empty list entry",
                    self.name
                ));
            }
            let (range, step) = match item.split_once('/') {
                Some((range, step)) => {
                    let step: u32 =
                        step.parse().ok().filter(|step| *step > 0).ok_or_else(|| {
                            format!(
                                "the {} field `{item}` has the step `{step}`, which is not a \
                                 positive number",
                                self.name
                            )
                        })?;
                    (range, Some(step))
                }
                None => (item, None),
            };
            let (start, end) = if range == "*" {
                (self.min, self.max)
            } else if let Some((start, end)) = range.split_once('-') {
                let (start, end) = (self.value(start)?, self.value(end)?);
                if start > end {
                    return Err(format!(
                        "the {} field `{item}` is a range that runs backwards",
                        self.name
                    ));
                }
                (start, end)
            } else {
                let start = self.value(range)?;
                // `N/step` reads as `N-<max>/step`; a bare value is itself.
                (start, if step.is_some() { self.max } else { start })
            };
            let step = step.unwrap_or(1);
            // card_a6cb498b142d: the step is any positive `u32` a workflow
            // author wrote, and `value += step` overflowed on a huge one —
            // a panic in a debug build, and in release a wrap back below
            // `end` that walked every value of the field, so `59/4294967295`
            // ran each minute instead of at :59. A step that leaves the field
            // simply ends the walk, as it does in every cron.
            let mut value = Some(start);
            while let Some(current) = value.filter(|value| *value <= end) {
                mask |= 1 << current;
                value = current.checked_add(step);
            }
        }
        Ok(mask)
    }
}

/// Days in `month` of a leap year — the most a schedule can ever see.
fn longest_month(month: u32) -> u32 {
    match month {
        2 => 29,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl CronSchedule {
    /// Parse one `- cron:` value, or say what is wrong with it in a sentence
    /// that names the field.
    pub fn parse(expression: &str) -> Result<Self, String> {
        let trimmed = expression.trim();
        if let Some(macro_name) = trimmed.strip_prefix('@') {
            return Err(format!(
                "`@{macro_name}` is a cron shorthand GitHub Actions does not accept; write the \
                 five fields out (`@daily` is `0 0 * * *`)"
            ));
        }
        let fields = trimmed.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return Err(format!(
                "a schedule has five fields — minute, hour, day of month, month, day of week — \
                 and `{trimmed}` has {}",
                fields.len()
            ));
        }
        let schedule = Self {
            minutes: MINUTE.parse(fields[0])?,
            hours: HOUR.parse(fields[1])? as u32,
            days_of_month: DAY_OF_MONTH.parse(fields[2])? as u32,
            months: MONTH.parse(fields[3])? as u16,
            days_of_week: DAY_OF_WEEK.parse(fields[4])? as u8,
            hour_star: fields[1].starts_with('*'),
            dom_star: fields[2].starts_with('*'),
            dow_star: fields[4].starts_with('*'),
        };
        if !schedule.can_fire() {
            return Err(format!(
                "`{trimmed}` names a day of the month none of its months has, so it never fires"
            ));
        }
        Ok(schedule)
    }

    /// Whether some calendar day matches. Only day of month against month can
    /// rule every day out: a restricted weekday always comes round, and with
    /// both restricted either one is enough.
    fn can_fire(&self) -> bool {
        if !self.dom_star && !self.dow_star {
            return true;
        }
        (1..=12).any(|month| {
            self.months & (1 << month) != 0
                && (1..=longest_month(month)).any(|day| self.days_of_month & (1 << day) != 0)
        })
    }

    fn matches_day(&self, date: NaiveDate) -> bool {
        if self.months & (1 << date.month()) == 0 {
            return false;
        }
        let dom = self.days_of_month & (1 << date.day()) != 0;
        let dow = self.days_of_week & (1 << date.weekday().num_days_from_sunday()) != 0;
        if self.dom_star || self.dow_star {
            dom && dow
        } else {
            dom || dow
        }
    }

    /// The latest moment `<= at` this schedule fires in UTC, to the minute.
    ///
    /// `None` when it has not fired within [`LOOKBACK_DAYS`] — which for a
    /// schedule [`Self::parse`] accepted means one rarer than the scheduler
    /// cares about.
    pub fn latest_tick_at_or_before(&self, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let at = at.naive_utc();
        let tick = self.latest_between(at.checked_sub_signed(LOOKBACK)?, at)?;
        Some(tick.and_utc())
    }

    /// [`Self::latest_tick_at_or_before`] for fields that say what a clock in
    /// `zone` shows.
    ///
    /// Where the clock is put forward, a time it never shows is the moment it is:
    /// `30 2 * * *` fires at 3:00 that night, which is GitHub's documented rule. Where
    /// it is put back it shows an hour twice. GitHub says nothing of that; here an entry
    /// with an hour of its own fires the first time only, as in the cron of Unix, and
    /// one whose hour begins with `*` goes on through both.
    pub fn latest_tick_in(&self, zone: &TimeZone, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let oldest = at.checked_sub_signed(LOOKBACK)?;
        let mut at = at;
        // From one change of the clock to the one before it.
        while at >= oldest {
            let offset = zone.offset_at(at)?;
            let shown = at.naive_utc().checked_add_signed(offset)?;
            let change = zone.last_change(at);
            let Some((changed, before)) = change.filter(|(changed, _)| *changed >= oldest) else {
                let tick = self.latest_between(shown.checked_sub_signed(LOOKBACK)?, shown)?;
                return Some(tick.checked_sub_signed(offset)?.and_utc());
            };
            let from = changed.naive_utc().checked_add_signed(offset)?;
            let until = changed.naive_utc().checked_add_signed(before)?;
            if let Some(tick) = self.latest_between(from, shown) {
                let again = tick < until;
                if self.hour_star || !again {
                    return Some(tick.checked_sub_signed(offset)?.and_utc());
                }
            }
            let last_skipped = from.checked_sub_signed(Duration::minutes(1))?;
            if self.latest_between(until, last_skipped).is_some() {
                return Some(changed);
            }
            at = changed.checked_sub_signed(Duration::minutes(1))?;
        }
        None
    }

    /// The latest time `<= at` that matches, to the minute, unless it is before `from`.
    fn latest_between(&self, from: NaiveDateTime, at: NaiveDateTime) -> Option<NaiveDateTime> {
        let mut date = at.date();
        let mut limit = (at.hour(), at.minute());
        while date >= from.date() && at >= from {
            if self.matches_day(date) {
                if let Some((hour, minute)) = self.latest_time_at_or_before(limit) {
                    let tick = date.and_time(NaiveTime::from_hms_opt(hour, minute, 0)?);
                    return Some(tick).filter(|tick| *tick >= from);
                }
            }
            date = date.checked_sub_signed(Duration::days(1))?;
            limit = (23, 59);
        }
        None
    }

    fn latest_time_at_or_before(&self, (hour, minute): (u32, u32)) -> Option<(u32, u32)> {
        for candidate_hour in (0..=hour).rev() {
            if self.hours & (1 << candidate_hour) == 0 {
                continue;
            }
            let top = if candidate_hour == hour { minute } else { 59 };
            if let Some(candidate_minute) = (0..=top)
                .rev()
                .find(|candidate| self.minutes & (1 << candidate) != 0)
            {
                return Some((candidate_hour, candidate_minute));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("test timestamp")
            .with_timezone(&Utc)
    }

    fn latest(expression: &str, now: &str) -> String {
        CronSchedule::parse(expression)
            .unwrap_or_else(|error| panic!("`{expression}` must parse: {error}"))
            .latest_tick_at_or_before(at(now))
            .unwrap_or_else(|| panic!("`{expression}` has a tick before {now}"))
            .to_rfc3339()
    }

    #[test]
    fn the_latest_tick_is_found_to_the_minute() {
        assert_eq!(
            latest("0 3 * * *", "2026-10-20T14:37:59Z"),
            "2026-10-20T03:00:00+00:00"
        );
        assert_eq!(
            latest("0 3 * * *", "2026-10-20T02:59:00Z"),
            "2026-10-19T03:00:00+00:00"
        );
        // A tick exactly at `now` is the latest one.
        assert_eq!(
            latest("*/15 * * * *", "2026-10-20T14:45:00Z"),
            "2026-10-20T14:45:00+00:00"
        );
        assert_eq!(
            latest("*/15 * * * *", "2026-10-20T14:44:59Z"),
            "2026-10-20T14:30:00+00:00"
        );
        assert_eq!(
            latest("30 9-17/4 * * *", "2026-10-20T16:10:00Z"),
            "2026-10-20T13:30:00+00:00"
        );
    }

    #[test]
    fn names_ranges_and_lists_select_what_they_say() {
        // 2026-10-20 is a Tuesday.
        assert_eq!(
            latest("0 12 * * mon,Fri", "2026-10-20T10:00:00Z"),
            "2026-10-19T12:00:00+00:00"
        );
        assert_eq!(
            latest("0 0 1 JAN-MAR *", "2026-10-20T00:00:00Z"),
            "2026-03-01T00:00:00+00:00"
        );
        assert_eq!(
            latest("15,45 * * * *", "2026-10-20T10:44:00Z"),
            "2026-10-20T10:15:00+00:00"
        );
        // Gitea's `N/step`: the range N-<max>.
        assert_eq!(
            latest("5/20 * * * *", "2026-10-20T10:44:00Z"),
            "2026-10-20T10:25:00+00:00"
        );
    }

    #[test]
    fn day_of_month_and_day_of_week_follow_the_classic_rule() {
        // Both restricted: either one is enough — the 1st, or any Monday.
        assert_eq!(
            latest("0 0 1 * MON", "2026-10-20T00:00:00Z"),
            "2026-10-19T00:00:00+00:00"
        );
        assert_eq!(
            latest("0 0 1 * MON", "2026-10-02T00:00:00Z"),
            "2026-10-01T00:00:00+00:00"
        );
        // A starred day of month leaves the weekday as the only condition.
        assert_eq!(
            latest("0 0 * * SUN", "2026-10-20T00:00:00Z"),
            "2026-10-18T00:00:00+00:00"
        );
        // `*/2` starts with `*`, so it is ANDed, not ORed, with the weekday.
        assert_eq!(
            latest("0 0 */2 * MON", "2026-10-20T00:00:00Z"),
            "2026-10-19T00:00:00+00:00"
        );
        assert_eq!(
            latest("0 0 */2 * TUE", "2026-10-20T00:00:00Z"),
            "2026-10-13T00:00:00+00:00"
        );
    }

    #[test]
    fn a_leap_day_schedule_reaches_back_to_the_last_leap_year() {
        assert_eq!(
            latest("0 0 29 2 *", "2026-10-20T00:00:00Z"),
            "2024-02-29T00:00:00+00:00"
        );
    }

    #[test]
    fn what_github_does_not_accept_is_refused_by_name() {
        for (expression, named) in [
            ("@daily", "@daily"),
            ("@hourly", "five fields"),
            ("0 0 * *", "has 4"),
            ("0 0 3 * * *", "has 6"),
            ("60 * * * *", "outside 0-59"),
            ("* 24 * * *", "outside 0-23"),
            ("* * 0 * *", "outside 1-31"),
            ("* * * 13 *", "outside 1-12"),
            ("* * * * 7", "outside 0-6"),
            ("* * * * MONDAY", "MON"),
            ("*/0 * * * *", "positive number"),
            ("10-5 * * * *", "runs backwards"),
            ("1,,2 * * * *", "empty list entry"),
            ("? * * * *", "not a number"),
            ("0 0 30 2 *", "never fires"),
            ("0 0 31 4,6,9,11 *", "never fires"),
        ] {
            let error = CronSchedule::parse(expression)
                .expect_err(&format!("`{expression}` must be refused"));
            assert!(
                error.contains(named),
                "`{expression}`: the refusal must say why ({named}), got: {error}"
            );
        }
    }

    /// card_a6cb498b142d: a step past the field's width selects only the
    /// start. `u32::MAX` used to overflow `value += step` — a panic here, and
    /// in release a wrap that selected every minute of the hour.
    #[test]
    fn a_step_wider_than_the_field_selects_only_its_start() {
        for expression in [
            "59/4294967295 * * * *",
            "59/60 * * * *",
            "*/4294967295 * * * *",
        ] {
            let schedule = CronSchedule::parse(expression)
                .unwrap_or_else(|error| panic!("`{expression}` must parse: {error}"));
            let start = if expression.starts_with('*') { 0 } else { 59 };
            assert_eq!(
                schedule.minutes,
                1u64 << start,
                "`{expression}` must select minute {start} alone"
            );
        }
        assert_eq!(
            latest("59/4294967295 * * * *", "2026-11-25T12:30:00Z"),
            "2026-11-25T11:59:00+00:00"
        );
        assert_eq!(
            latest("0 23/4294967295 * * *", "2026-11-25T12:30:00Z"),
            "2026-11-24T23:00:00+00:00"
        );
    }

    #[test]
    fn a_never_firing_day_rescued_by_a_weekday_is_accepted() {
        // Both restricted, so the weekday alone is enough to fire.
        CronSchedule::parse("0 0 30 2 MON").expect("a Monday always comes round");
    }

    /// Every tick of `expression` in `zone` from `from` to `to`, looked for each minute as
    /// the scheduler does.
    fn ticks(expression: &str, zone: &str, from: &str, to: &str) -> Vec<String> {
        let schedule = CronSchedule::parse(expression).unwrap();
        let zone = TimeZone::named(zone).unwrap();
        let (mut now, to) = (at(from), at(to));
        let mut found = Vec::new();
        while now <= to {
            let tick = schedule.latest_tick_in(&zone, now).unwrap();
            assert!(tick <= now, "{expression}: {tick} is after {now}");
            if tick >= at(from) && found.last() != Some(&tick) {
                assert!(
                    found.last().is_none_or(|last| *last < tick),
                    "{found:?} {tick}"
                );
                found.push(tick);
            }
            now += Duration::minutes(1);
        }
        let shown = |tick: &DateTime<Utc>| tick.format("%m-%dT%H:%M").to_string();
        found.iter().map(shown).collect()
    }

    /// card_1896cfed00da: an entry with a `timezone:` keeps to the clock of that place.
    #[test]
    fn an_entry_fires_by_the_clock_of_its_zone() {
        type Case<'a> = (&'a str, &'a str, &'a str, &'a str, &'a [&'a str]);
        let cases: &[Case] = &[
            // Winter and summer.
            (
                "30 9 * * *",
                "Europe/Prague",
                "2026-01-10T00:00:00Z",
                "2026-01-10T23:59:00Z",
                &["01-10T08:30"],
            ),
            (
                "30 9 * * *",
                "Europe/Prague",
                "2026-07-10T00:00:00Z",
                "2026-07-10T23:59:00Z",
                &["07-10T07:30"],
            ),
            // Half an hour off, and a zone that never changes its clock.
            (
                "0 0 * * *",
                "Asia/Kolkata",
                "2026-05-01T00:00:00Z",
                "2026-05-01T23:59:00Z",
                &["05-01T18:30"],
            ),
            // The day is that of the zone too: Monday in Auckland is Sunday in UTC.
            (
                "0 8 * * MON",
                "Pacific/Auckland",
                "2026-07-04T00:00:00Z",
                "2026-07-07T00:00:00Z",
                &["07-05T20:00"],
            ),
            // 2026-03-08, 2:00 in New York is 3:00: GitHub's own example.
            (
                "30 2 * * *",
                "America/New_York",
                "2026-03-07T00:00:00Z",
                "2026-03-09T23:59:00Z",
                &["03-07T07:30", "03-08T07:00", "03-09T06:30"],
            ),
            // What the skipped hour asked for several times is one run.
            (
                "*/20 2 * * *",
                "America/New_York",
                "2026-03-08T00:00:00Z",
                "2026-03-08T23:59:00Z",
                &["03-08T07:00"],
            ),
            (
                "*/20 * * * *",
                "America/New_York",
                "2026-03-08T06:30:00Z",
                "2026-03-08T07:30:00Z",
                &["03-08T06:40", "03-08T07:00", "03-08T07:20"],
            ),
            (
                "0 2,3 * * *",
                "America/New_York",
                "2026-03-08T00:00:00Z",
                "2026-03-08T23:59:00Z",
                &["03-08T07:00"],
            ),
            // 2026-11-01, 1:00 to 2:00 comes twice there.
            (
                "30 1 * * *",
                "America/New_York",
                "2026-10-31T00:00:00Z",
                "2026-11-02T23:59:00Z",
                &["10-31T05:30", "11-01T05:30", "11-02T06:30"],
            ),
            (
                "0,30 1,2 * * *",
                "America/New_York",
                "2026-11-01T00:00:00Z",
                "2026-11-01T23:59:00Z",
                &["11-01T05:00", "11-01T05:30", "11-01T07:00", "11-01T07:30"],
            ),
            (
                "30 * * * *",
                "America/New_York",
                "2026-11-01T05:00:00Z",
                "2026-11-01T07:59:00Z",
                &["11-01T05:30", "11-01T06:30", "11-01T07:30"],
            ),
            // The clock is put back over midnight: the first of the month begins once.
            (
                "30 0 1 11 *",
                "America/Havana",
                "2026-11-01T00:00:00Z",
                "2026-11-02T00:00:00Z",
                &["11-01T04:30"],
            ),
            // By half an hour.
            (
                "15 2 * * *",
                "Australia/Lord_Howe",
                "2026-10-03T00:00:00Z",
                "2026-10-04T23:59:00Z",
                &["10-03T15:30", "10-04T15:15"],
            ),
        ];
        for &(expression, zone, from, to, expected) in cases {
            assert_eq!(
                ticks(expression, zone, from, to),
                expected,
                "{expression} {zone}"
            );
        }
    }

    /// Without a change of the clock between them, a zone is UTC and a number.
    #[test]
    fn a_zone_agrees_with_utc_where_they_are_the_same() {
        let mut now = at("2026-03-20T00:00:00Z");
        for expression in [
            "0 3 * * *",
            "*/7 */5 1,15 * MON",
            "0 0 29 2 *",
            "59 23 31 12 *",
        ] {
            let schedule = CronSchedule::parse(expression).unwrap();
            for _ in 0..500 {
                now += Duration::minutes(97);
                let utc = schedule.latest_tick_at_or_before(now);
                assert!(utc.is_some());
                for zone in ["UTC", "Etc/UTC", "Africa/Abidjan"] {
                    let zone = TimeZone::named(zone).unwrap();
                    assert_eq!(
                        schedule.latest_tick_in(&zone, now),
                        utc,
                        "{expression} {now}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_name_that_is_no_zone_is_refused() {
        for name in [
            "",
            " ",
            "Europe/Prag",
            "CEST-2",
            "+02:00",
            "Etc/Unknown",
            "local",
            "../UTC",
        ] {
            assert!(TimeZone::named(name).is_err(), "{name}");
        }
        for (written, name) in [
            ("UTC", "UTC"),
            ("utc", "UTC"),
            ("Etc/UTC", "Etc/UTC"),
            ("Europe/Prague", "Europe/Prague"),
            ("europe/PRAGUE", "Europe/Prague"),
            ("us/eastern", "US/Eastern"),
            (
                "America/Argentina/Buenos_Aires",
                "America/Argentina/Buenos_Aires",
            ),
            ("est5edt", "EST5EDT"),
        ] {
            assert_eq!(TimeZone::named(written).unwrap().name(), name, "{written}");
        }
    }
}
