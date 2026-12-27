//! The server's half of a live log an external runner sends while its job
//! runs (ADR-0001 D10, card_e925c7cedd46).
//!
//! The runner sends the log in numbered pieces (`x-job-log-seq: 0, 1, …`),
//! one at a time, retrying a piece until it is answered. The server masks
//! them — it holds the job's secrets, the runner does not know which of its
//! variables they are — and the masking has to see across pieces: a secret
//! cut by the border of two pieces is whole in neither. So per job this keeps:
//!
//! - a [`MaskStream`] holding back the end of what arrived until it can no
//!   longer be the start of a secret. Only what the stream emits is written
//!   and broadcast, so nothing unmasked reaches the database or a WebSocket;
//! - the number of the piece that stream goes on with, and how much was written.
//!
//! What may be written the database decides, by the number in the job's row
//! (`pipeline_ops::stream_job_log`): each piece once, whichever server it comes to,
//! and none after the job has its whole log or has ended. A piece is taken here
//! only once it is written there: if the write fails, the stream stays where it
//! was and the runner's retry of the same piece is a first attempt.
//!
//! The state is per process and bounded: at most [`MAX_JOBS`] jobs, each
//! holding what its stream holds (bounded by its longest secret form, see
//! `rg_process::log_mask`), and only while a runner is on the job ([`forget_ended`]).
//! A server that does not have it — after a restart, for a
//! job it dropped, sent to another server before — cannot tell whether a piece begins
//! with the second half of a secret. So it does not go on: the live log of the
//! attempt ends with a line that says so, and the final upload brings all of it.
//!
//! A job that was handed back runs again, and its new attempt sends its pieces
//! from 0: the entry is about one attempt ([`LiveEntry::turn_to`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rg_core::auth::log_mask::MaskStream;

/// Jobs whose live log is followed at once.
pub const MAX_JOBS: usize = 4096;

/// An entry nobody touched for this long is dropped to make room.
const IDLE_ENTRY: Duration = Duration::from_secs(60 * 60);

/// Where a job's live log stands.
pub enum LiveState {
    /// No piece was taken here.
    New,
    Open {
        next: i64,
        stream: MaskStream,
        /// How many bytes of it were written.
        written: usize,
    },
    /// The live log is over; later pieces are refused.
    Closed,
}

pub struct LiveEntry {
    pub state: LiveState,
    /// The attempt of the job the state is about.
    attempt: i64,
    touched: Instant,
}

/// What a numbered piece is to the state kept here.
#[derive(Debug, PartialEq, Eq)]
pub enum Place {
    /// The one the stream goes on with.
    Next,
    /// The last one taken, sent again.
    LastTaken,
    /// The text before it is not known here.
    Lost,
    /// One before the last, or one after the end.
    Refused,
}

#[derive(Default)]
pub struct LiveJobLogs {
    jobs: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<LiveEntry>>>>,
}

impl LiveJobLogs {
    /// The entry of `job_id`, made if it has none. Locking it orders every
    /// write to the job's live log.
    pub fn entry(&self, job_id: i64) -> Arc<tokio::sync::Mutex<LiveEntry>> {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = jobs.get(&job_id) {
            return entry.clone();
        }
        if jobs.len() >= MAX_JOBS {
            evict(&mut jobs);
        }
        let entry = Arc::new(tokio::sync::Mutex::new(LiveEntry {
            state: LiveState::New,
            attempt: 0,
            touched: Instant::now(),
        }));
        jobs.insert(job_id, entry.clone());
        entry
    }

    /// Drop what is kept of `job_id`, which has ended: the database takes no more
    /// of its live log.
    pub fn forget(&self, job_id: i64) {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&job_id);
    }

    /// The same if nothing was done with it since `then`: a job that was handed
    /// back may run again by now.
    fn forget_untouched_since(&self, job_id: i64, then: Instant) {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Whoever is about to lock it holds it as well.
        let untouched = jobs.get(&job_id).is_some_and(|entry| {
            Arc::strong_count(entry) == 1
                && entry.try_lock().is_ok_and(|entry| entry.touched < then)
        });
        if untouched {
            jobs.remove(&job_id);
        }
    }

    /// The jobs followed now.
    pub fn followed(&self) -> Vec<i64> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .copied()
            .collect()
    }
}

/// [`LiveJobLogs::forget`] every job that no runner is on any more: one that was
/// canceled is told of nowhere here.
pub(crate) async fn forget_ended(state: &crate::AppState) {
    let asked_at = Instant::now();
    let followed = state.live_job_logs.followed();
    if followed.is_empty() {
        return;
    }
    match rg_db::ops::pipeline_ops::jobs_under_way(&state.db_write, &followed).await {
        Ok(under_way) => followed
            .iter()
            .filter(|job| !under_way.contains(job))
            .for_each(|job| state.live_job_logs.forget_untouched_since(*job, asked_at)),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "the live logs of jobs that ended stay in memory for now");
        }
    }
}

/// Drop what was idle for [`IDLE_ENTRY`], or else the least recently
/// touched entry no request holds.
fn evict(jobs: &mut HashMap<i64, Arc<tokio::sync::Mutex<LiveEntry>>>) {
    let now = Instant::now();
    jobs.retain(|_, entry| match entry.try_lock() {
        Ok(entry) => now.duration_since(entry.touched) < IDLE_ENTRY,
        Err(_) => true,
    });
    if jobs.len() < MAX_JOBS {
        return;
    }
    let oldest = jobs
        .iter()
        .filter_map(|(id, entry)| entry.try_lock().ok().map(|entry| (*id, entry.touched)))
        .min_by_key(|(_, touched)| *touched)
        .map(|(id, _)| id);
    if let Some(id) = oldest {
        jobs.remove(&id);
    }
}

impl LiveEntry {
    /// Turn to `attempt` of the job, which the request being served is about.
    /// A job that runs again numbers its pieces from 0 again, and the log that
    /// was closed was the earlier attempt's. `false` when a later attempt has
    /// begun already: what the request brings is not that one's.
    pub fn turn_to(&mut self, attempt: i64) -> bool {
        if attempt > self.attempt {
            self.attempt = attempt;
            self.state = LiveState::New;
        }
        attempt == self.attempt
    }

    pub fn place_of(&mut self, number: i64) -> Place {
        self.touched = Instant::now();
        match &self.state {
            LiveState::New if number == 0 => Place::Next,
            LiveState::Open { next, .. } if number == *next => Place::Next,
            LiveState::Open { next, .. } if number + 1 == *next => Place::LastTaken,
            LiveState::Open { next, .. } if number < *next => Place::Refused,
            LiveState::New | LiveState::Open { .. } => Place::Lost,
            LiveState::Closed => Place::Refused,
        }
    }

    /// Read the piece that is [`Place::Next`]: what to write of it, and the stream
    /// after it. `start` makes the stream of a job seen for the first time.
    /// [`Self::take`] takes the piece once that is written.
    ///
    /// `cut` says that it does not follow the piece before it. What is held of that
    /// one may be the first half of a secret, and is dropped.
    pub fn read(
        &self,
        text: &str,
        cut: bool,
        start: impl FnOnce() -> MaskStream,
    ) -> (String, MaskStream) {
        let mut stream = match &self.state {
            LiveState::Open { stream, .. } => stream.clone(),
            LiveState::New | LiveState::Closed => start(),
        };
        if cut {
            stream.cut();
        }
        (stream.push(text), stream)
    }

    /// How many bytes of the live log were written.
    pub fn written(&self) -> usize {
        match &self.state {
            LiveState::Open { written, .. } => *written,
            LiveState::New | LiveState::Closed => 0,
        }
    }

    /// Take piece `number`: `bytes` of it were written.
    pub fn take(&mut self, number: i64, stream: MaskStream, bytes: usize) {
        self.state = LiveState::Open {
            next: number + 1,
            stream,
            written: self.written() + bytes,
        };
    }

    /// No live piece after this.
    pub fn close(&mut self) {
        self.touched = Instant::now();
        self.state = LiveState::Closed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rg_core::auth::log_mask::LogMask;

    fn mask() -> LogMask {
        LogMask::new(&["secret-value-123".to_string()])
    }

    fn send(entry: &mut LiveEntry, number: i64, text: &str) -> Result<String, Place> {
        match entry.place_of(number) {
            Place::Next => {
                let (emitted, stream) = entry.read(text, false, || mask().stream());
                entry.take(number, stream, emitted.len());
                Ok(emitted)
            }
            place => Err(place),
        }
    }

    fn fresh() -> LiveEntry {
        LiveEntry {
            state: LiveState::New,
            attempt: 0,
            touched: Instant::now(),
        }
    }

    #[test]
    fn a_secret_cut_by_two_pieces_is_masked_across_them() {
        let mut entry = fresh();
        let first = send(&mut entry, 0, "key=secret-").unwrap();
        assert!(!first.contains("secret-"), "{first}");
        let second = send(&mut entry, 1, "value-123 and more text").unwrap();
        let written = format!("{first}{second}");
        assert!(written.starts_with("key=***"), "{written}");
        assert!(!written.contains("value-123"), "{written}");
        assert_eq!(entry.written(), written.len());
    }

    #[test]
    fn a_piece_sent_twice_is_read_once() {
        let mut entry = fresh();
        for number in 0..3 {
            assert!(send(&mut entry, number, "a line\n").is_ok());
            assert_eq!(send(&mut entry, number, "a line\n"), Err(Place::LastTaken));
        }
        assert_eq!(send(&mut entry, 0, "a line\n"), Err(Place::Refused));
        assert!(send(&mut entry, 3, "a line\n").is_ok());
    }

    #[test]
    fn a_piece_whose_write_failed_is_read_again_as_new() {
        let mut entry = fresh();
        assert_eq!(entry.place_of(0), Place::Next);
        let (first, _) = entry.read("hello world\n", false, || mask().stream());
        // Not taken: the write failed.
        assert_eq!(entry.place_of(0), Place::Next);
        let (again, _) = entry.read("hello world\n", false, || mask().stream());
        assert_eq!(first, again);
    }

    /// W18L-R6: the line that says why a live log ends does not follow what was
    /// sent before it, and let go of the half of a secret that was held.
    #[test]
    fn half_a_secret_before_a_cut_is_never_shown() {
        for cut in [true, false] {
            let mut entry = fresh();
            let first = send(&mut entry, 0, "key=secret-val").unwrap();
            assert_eq!(first, "key=");
            let (why, stream) = entry.read("\nit ends here\n", cut, || mask().stream());
            assert_eq!(why.contains("secret-val"), !cut, "{why}");
            assert!(why.ends_with("\nit ends here\n"), "{why}");
            entry.take(1, stream, why.len());
            assert_eq!(send(&mut entry, 2, "on\n").unwrap(), "on\n");
        }
    }

    /// W18L-R3: what came before a piece may end with the first half of a secret.
    #[test]
    fn a_piece_after_something_unknown_is_not_read() {
        let mut entry = fresh();
        assert_eq!(send(&mut entry, 1, "value-123\n"), Err(Place::Lost));
        send(&mut entry, 0, "key=secret-").unwrap();
        assert_eq!(send(&mut entry, 2, "value-123\n"), Err(Place::Lost));
    }

    #[test]
    fn nothing_is_taken_after_the_final_log() {
        let mut entry = fresh();
        send(&mut entry, 0, "first\n").unwrap();
        entry.close();
        for number in 0..3 {
            assert_eq!(send(&mut entry, number, "late\n"), Err(Place::Refused));
        }
    }

    #[test]
    fn an_attempt_that_runs_again_is_followed_from_its_first_piece() {
        let mut entry = fresh();
        assert!(entry.turn_to(1));
        send(&mut entry, 0, "first\n").unwrap();
        entry.close();
        assert!(entry.turn_to(2));
        assert!(send(&mut entry, 0, "again\n").is_ok());
        assert!(!entry.turn_to(1), "a late piece of the first attempt");
        assert_eq!(send(&mut entry, 0, "again\n"), Err(Place::LastTaken));
    }

    #[test]
    fn the_jobs_followed_stay_bounded() {
        let logs = LiveJobLogs::default();
        for job in 0..(MAX_JOBS as i64 + 10) {
            drop(logs.entry(job));
        }
        assert!(logs.followed().len() <= MAX_JOBS);
    }

    /// W18L-N12: a job that was handed back is in no runner's hands when it is
    /// asked about, and may be in one's when the answer is here.
    #[tokio::test]
    async fn a_job_that_runs_again_meanwhile_is_followed_on() {
        let logs = LiveJobLogs::default();
        for job in 1..=3 {
            send(&mut *logs.entry(job).lock().await, 0, "first\n").unwrap();
        }
        std::thread::sleep(Duration::from_millis(2));
        let asked_at = Instant::now();
        send(&mut *logs.entry(2).lock().await, 1, "again\n").unwrap();
        let held = logs.entry(3);
        for job in 1..=3 {
            logs.forget_untouched_since(job, asked_at);
        }
        let mut followed = logs.followed();
        followed.sort_unstable();
        assert_eq!(followed, [2, 3]);
        drop(held);
        logs.forget_untouched_since(3, asked_at);
        assert_eq!(logs.followed(), [2]);
    }
}
