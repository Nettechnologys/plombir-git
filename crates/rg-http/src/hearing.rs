//! How long the server has heard nothing of a runner or a job
//! (card_cb86a7397c58).
//!
//! A runner that says nothing for a while is taken for gone, and what it was
//! running ends. It says it to a server, which writes the time to the database.
//! While that takes nothing, every runner is silent, whatever it says, and so it
//! is before this server began to look. So the watchdog counts how long it has
//! been able to hear anybody, and for each of them where the count stood when it
//! first saw their last word. What has been counted since is their silence.
//!
//! The count goes by a clock nobody sets. The times in the database only tell one
//! word from the next, also one that another server wrote down.
//!
//! What a job that was stopped holds up is for the database to say, so that is
//! where the time it could be heard is counted
//! ([`pipeline_concurrency_ops::keep_holds`]).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{DateTime, NaiveDateTime, Utc};
use rg_db::ops::{pipeline_concurrency_ops, pipeline_ops, runner_ops};
use rg_db::DatabaseConnection;

/// How often the watchdog listens.
pub(crate) const LISTEN_EVERY: Duration = Duration::from_secs(10);

/// How long the database may take to answer.
const PATIENCE: Duration = Duration::from_secs(5);

/// The longest time between two answers that is counted. Nobody has looked at
/// what happened in a longer one.
const LONGEST_GAP: Duration = Duration::from_secs(30);

/// The silence after which a runner is taken for gone.
pub const RUNNER_SILENCE: Duration = Duration::from_secs(90);

/// The silence after which a job is taken for lost.
pub const JOB_SILENCE: Duration = Duration::from_secs(10 * 60);

/// What tells one word of a runner from the next.
pub(crate) type RunnerWord = DateTime<Utc>;

/// What tells one word about a job from the next: the attempt, and its time.
pub(crate) type JobWord = (i64, NaiveDateTime);

/// The last words of the runners at work, and of the jobs.
type Words = (Vec<(i64, RunnerWord)>, Vec<(i64, JobWord)>);

/// Who has said something, and how long ago.
#[derive(Default)]
pub struct Hearing {
    /// For how long anybody could be heard, altogether.
    counted: Duration,
    /// When the database last answered, unless it has failed to since.
    answered: Option<Instant>,
    /// The last word of every runner at work, and the count at which it was new.
    runners: HashMap<i64, (RunnerWord, Duration)>,
    /// The last word about every job at work, and the count at which it was new.
    jobs: HashMap<i64, (JobWord, Duration)>,
}

impl Hearing {
    /// Ask at `now` who has said something. Runners are heard as long as `write`
    /// takes what they say.
    pub async fn listen(
        &mut self,
        now: Instant,
        db: &DatabaseConnection,
        write: &DatabaseConnection,
    ) {
        let words = async {
            runner_ops::take_a_write(write).await?;
            pipeline_concurrency_ops::keep_holds(write).await?;
            let runners = runner_ops::last_words(db).await?;
            anyhow::Ok((runners, pipeline_ops::last_words_of_jobs(db).await?))
        };
        let words = tokio::time::timeout(PATIENCE, words)
            .await
            .context("the database does not answer")
            .and_then(|words| words);
        if let Err(error) = &words {
            tracing::warn!(error = %format!("{error:#}"), "Runner watchdog: nothing is heard of the runners; this time is not counted as their silence");
        }
        self.heard(now, words.ok());
    }

    /// The database gave `words` at `now`, or none. Only the time between two
    /// answers in a row is counted: in any other somebody may have spoken in vain.
    fn heard(&mut self, now: Instant, words: Option<Words>) {
        let Some((runners, jobs)) = words else {
            self.answered = None;
            return;
        };
        if let Some(before) = self.answered.replace(now) {
            let passed = now.saturating_duration_since(before);
            if passed <= LONGEST_GAP {
                self.counted += passed;
            }
        }
        note(&mut self.runners, runners, self.counted);
        note(&mut self.jobs, jobs, self.counted);
    }

    /// The runners nothing was heard of for `silence`, with their last word.
    pub(crate) fn silent_runners(&self, silence: Duration) -> Vec<(i64, RunnerWord)> {
        silent(&self.runners, self.counted, silence)
    }

    /// The jobs nothing was heard of for `silence`, with the last word about them.
    pub(crate) fn silent_jobs(&self, silence: Duration) -> Vec<(i64, JobWord)> {
        silent(&self.jobs, self.counted, silence)
    }
}

/// Keep the `last` word of everybody at work, and nothing of anybody else.
fn note<Word: PartialEq>(
    known: &mut HashMap<i64, (Word, Duration)>,
    last: Vec<(i64, Word)>,
    counted: Duration,
) {
    let mut before = std::mem::take(known);
    known.extend(last.into_iter().map(|(id, word)| {
        let same = before.remove(&id).filter(|(known, _)| *known == word);
        (id, same.unwrap_or((word, counted)))
    }));
}

fn silent<Word: Copy>(
    known: &HashMap<i64, (Word, Duration)>,
    counted: Duration,
    silence: Duration,
) -> Vec<(i64, Word)> {
    let mut silent: Vec<_> = known
        .iter()
        .filter(|(_, (_, since))| counted.saturating_sub(*since) >= silence)
        .map(|(id, (word, _))| (*id, *word))
        .collect();
    silent.sort_unstable_by_key(|(id, _)| *id);
    silent
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectOptions, ConnectionTrait, Database};

    const RUNNER: i64 = 7;
    const JOB: i64 = 8;

    /// A watchdog that listens every ten seconds.
    struct Watchdog {
        hearing: Hearing,
        now: Instant,
        /// What the clock on the wall said when the runner last did something.
        word: DateTime<Utc>,
    }

    impl Watchdog {
        fn new() -> Self {
            Self {
                hearing: Hearing::default(),
                now: Instant::now(),
                word: Utc::now(),
            }
        }

        fn listens(&mut self, answered: bool) {
            self.now += LISTEN_EVERY;
            let words = (
                vec![(RUNNER, self.word)],
                vec![(JOB, (1, self.word.naive_utc()))],
            );
            self.hearing.heard(self.now, answered.then_some(words));
        }

        fn listens_for(&mut self, seconds: u64, answered: bool) {
            for _ in 0..seconds / LISTEN_EVERY.as_secs() {
                self.listens(answered);
            }
        }

        fn runner_is_gone(&self) -> bool {
            !self.hearing.silent_runners(RUNNER_SILENCE).is_empty()
        }

        fn job_is_lost(&self) -> bool {
            !self.hearing.silent_jobs(JOB_SILENCE).is_empty()
        }
    }

    #[test]
    fn who_says_nothing_is_gone_once_that_was_heard_for_long_enough() {
        let mut watchdog = Watchdog::new();
        watchdog.listens(true);
        watchdog.listens_for(80, true);
        assert!(!watchdog.runner_is_gone());
        watchdog.listens(true);
        assert!(watchdog.runner_is_gone());
        assert!(!watchdog.job_is_lost());
        watchdog.listens_for(500, true);
        assert!(!watchdog.job_is_lost());
        watchdog.listens(true);
        assert!(watchdog.job_is_lost());
    }

    /// The server came up before its database did. What it did not hear until
    /// then is nobody's silence (review W16Q-R2).
    #[test]
    fn an_outage_at_the_start_leaves_everybody_their_whole_time() {
        let mut watchdog = Watchdog::new();
        watchdog.word -= chrono::Duration::hours(1);
        watchdog.listens(true);
        watchdog.listens_for(3600, false);
        watchdog.listens(true);
        assert!(!watchdog.runner_is_gone() && !watchdog.job_is_lost());
        watchdog.listens_for(80, true);
        assert!(!watchdog.runner_is_gone());
        watchdog.listens(true);
        assert!(watchdog.runner_is_gone());
        watchdog.listens_for(510, true);
        assert!(watchdog.job_is_lost());
    }

    #[test]
    fn an_outage_is_no_silence_and_does_not_start_the_count_anew() {
        let mut watchdog = Watchdog::new();
        watchdog.listens(true);
        watchdog.listens_for(60, true);
        watchdog.listens_for(3600, false);
        watchdog.listens(true);
        assert!(!watchdog.runner_is_gone());
        watchdog.listens_for(20, true);
        assert!(!watchdog.runner_is_gone());
        watchdog.listens(true);
        assert!(watchdog.runner_is_gone());
    }

    /// Whoever sets the clock ends nobody's job and saves none (W16Q-R3).
    #[test]
    fn the_clock_on_the_wall_may_go_either_way() {
        for hours in [-5, 5] {
            let mut watchdog = Watchdog::new();
            watchdog.listens(true);
            watchdog.listens_for(60, true);
            // The runner is there, and says so by the new time.
            watchdog.word += chrono::Duration::hours(hours);
            watchdog.listens(true);
            watchdog.listens_for(80, true);
            assert!(!watchdog.runner_is_gone(), "{hours}");
            watchdog.listens(true);
            assert!(watchdog.runner_is_gone(), "{hours}");
        }
    }

    /// Every other write fails: nobody is taken for gone, and nothing piles up.
    /// As soon as two in a row do not, the count goes on (W16Q-R3).
    #[test]
    fn answers_that_come_and_go_are_no_silence() {
        let mut watchdog = Watchdog::new();
        for _ in 0..500 {
            watchdog.listens(true);
            watchdog.listens(false);
        }
        assert!(!watchdog.runner_is_gone() && !watchdog.job_is_lost());
        for _ in 0..9 {
            assert!(!watchdog.runner_is_gone());
            watchdog.listens(true);
            watchdog.listens(true);
            watchdog.listens(false);
        }
        assert!(watchdog.runner_is_gone());
    }

    /// The server was stopped for a while, or its machine slept.
    #[test]
    fn a_time_in_which_nobody_listened_is_no_silence() {
        let mut watchdog = Watchdog::new();
        watchdog.listens(true);
        for _ in 0..20 {
            watchdog.now += LONGEST_GAP;
            watchdog.listens(true);
        }
        assert!(!watchdog.runner_is_gone());
    }

    #[test]
    fn whoever_is_not_at_work_any_more_is_forgotten() {
        let mut watchdog = Watchdog::new();
        watchdog.listens(true);
        watchdog.now += LISTEN_EVERY;
        watchdog
            .hearing
            .heard(watchdog.now, Some(Default::default()));
        assert!(watchdog.hearing.runners.is_empty() && watchdog.hearing.jobs.is_empty());
    }

    #[tokio::test]
    async fn a_database_that_takes_no_write_is_not_heard_through() {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await.unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let mut hearing = Hearing::default();
        let start = Instant::now();
        let mut counted = Vec::new();
        for (step, read_only) in [(0, "OFF"), (1, "OFF"), (2, "ON"), (3, "OFF"), (4, "OFF")] {
            db.execute_unprepared(&format!("PRAGMA query_only = {read_only}"))
                .await
                .unwrap();
            hearing.listen(start + LISTEN_EVERY * step, &db, &db).await;
            counted.push(hearing.counted.as_secs());
        }
        assert_eq!(counted, [0, 10, 10, 10, 20], "it can still be read then");
    }
}
