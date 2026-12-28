//! How far the workflows of one run may grow while they are read
//! (card_091669220c88).
//!
//! A file is small, and what it says is not: a call brings the jobs of another
//! file, an action is given text that is ten times what it was given, a
//! variable is read a thousand times, a matrix writes a job for each of its
//! variants. Every one of them may stand in another, so there is one budget and
//! not a limit for each: whatever writes a text or a job a second time takes it
//! off here first.
//!
//! Where such a copy is made is not left to be remembered: a row of the database
//! takes [`Paid`] texts only (`job_row`), a variable that stands for a reference
//! is filled in only where there is room for it
//! (`rg_process::ci_steps::fill_placeholders`), and a job is given a variable
//! with the budget beside it (`GiteaJob::set_variable`). What a copy of a map or
//! a list takes is said by [`entry`] and [`names`], and by nobody else.

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The most jobs a pipeline may have, every variant of a matrix being one.
pub(crate) const MAX_PIPELINE_JOBS: usize = 1024;

/// The most text the workflows of a run may add to what their files hold, and
/// the most the rows of its jobs may.
const MAX_GROWN_BYTES: usize = 32 * MIB;

/// The most text one script may have. The reader that finds where a shell reads
/// a variable takes 40 bytes for each letter of it.
const MAX_SCRIPT_BYTES: usize = 4 * MIB;

/// What an entry of a map or a list takes beside its text. A thousand names of
/// two letters in a thousand jobs are a megabyte of text and a hundred of
/// entries.
const ENTRY_COST: usize = 64;

/// What one entry of a map takes.
pub(crate) fn entry(name: &str, value: &str) -> usize {
    ENTRY_COST + name.len() + value.len()
}

/// What a list or a set of `names` takes.
pub(crate) fn names<'a>(names: impl IntoIterator<Item = &'a String>) -> usize {
    names.into_iter().map(|name| entry(name, "")).sum()
}

const MIB: usize = 1024 * 1024;

fn in_mib(bytes: usize) -> String {
    format!("{}.{} MiB", bytes / MIB, bytes % MIB * 10 / MIB)
}

/// Refuses a script of `bytes` that is too long to be read.
pub(crate) fn script(bytes: usize) -> Result<(), String> {
    if bytes <= MAX_SCRIPT_BYTES {
        return Ok(());
    }
    Err(format!(
        "comes to {} once its variables are read, and may have at most {} MiB",
        in_mib(bytes),
        MAX_SCRIPT_BYTES / MIB
    ))
}

/// What is left for one run; a clone is the same budget. Once it is spent
/// nothing more is given, so a reader that cannot refuse leaves the text out,
/// and [`Budget::check`] refuses for it.
#[derive(Debug, Clone)]
pub(crate) struct Budget(Arc<Left>);

#[derive(Debug)]
struct Left {
    jobs: AtomicUsize,
    bytes: AtomicUsize,
    place: Mutex<String>,
    refused: OnceLock<Refusal>,
}

/// A text that has been taken off the budget. Only [`Budget::pay`] makes one.
#[derive(Debug, Clone)]
pub(crate) struct Paid(String);

impl std::ops::Deref for Paid {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<Paid> for String {
    fn from(text: Paid) -> Self {
        text.0
    }
}

#[derive(Debug)]
struct Refusal {
    place: String,
    reason: String,
}

impl Default for Budget {
    fn default() -> Self {
        Self(Arc::new(Left {
            jobs: AtomicUsize::new(MAX_PIPELINE_JOBS),
            bytes: AtomicUsize::new(MAX_GROWN_BYTES),
            place: Mutex::default(),
            refused: OnceLock::new(),
        }))
    }
}

impl Budget {
    /// Half of what is left now, as a budget of its own: what the files after one
    /// that is refused have. Halved, so that many of those together cannot spend
    /// more than two budgets.
    pub(crate) fn half(&self) -> Self {
        let half = |left: &AtomicUsize| AtomicUsize::new(left.load(Relaxed) / 2);
        Self(Arc::new(Left {
            jobs: half(&self.0.jobs),
            bytes: half(&self.0.bytes),
            place: Mutex::default(),
            refused: OnceLock::new(),
        }))
    }

    /// The part of a workflow read from here on, for a reader that cannot
    /// refuse: [`Self::check`] names it.
    pub(crate) fn enter(&self, place: impl Into<String>) {
        *self.0.place.lock().unwrap_or_else(PoisonError::into_inner) = place.into();
    }

    /// Takes the `bytes` of a text about to be written. The reason does not say
    /// where: whoever refuses for it does.
    pub(crate) fn text(&self, bytes: usize) -> Result<(), String> {
        let rest = self.rest_of_text(bytes)?;
        self.0.bytes.store(rest, Relaxed);
        Ok(())
    }

    /// Whether a text that has come to `bytes` may still be put together, for
    /// one that is taken off as a whole. It is refused with this answer: what
    /// [`Self::pay`] is given afterwards is short and wrong.
    pub(crate) fn has_room(&self, bytes: usize) -> bool {
        self.rest_of_text(bytes).is_ok()
    }

    /// Takes `text`, for a row of the database.
    pub(crate) fn pay(&self, text: String) -> Result<Paid, String> {
        self.text(text.len())?;
        Ok(Paid(text))
    }

    fn rest_of_text(&self, bytes: usize) -> Result<usize, String> {
        self.rest(&self.0.bytes, MAX_GROWN_BYTES, bytes, |grown| {
            format!(
                "the run comes to {} of added text here, and may have at most {} MiB of text \
                 beside what its files hold: every copy of a variable, an input, an action or a \
                 job counts",
                in_mib(grown),
                MAX_GROWN_BYTES / MIB
            )
        })
    }

    /// [`Self::text`] of a text that is written `times` times.
    pub(crate) fn texts(&self, bytes: usize, times: usize) -> Result<(), String> {
        self.text(bytes.saturating_mul(times))
    }

    /// `value`, unless there is no room for it.
    pub(crate) fn fits(&self, value: String) -> Option<String> {
        self.text(value.len()).is_ok().then_some(value)
    }

    /// Takes `count` jobs about to be made.
    pub(crate) fn jobs(&self, count: usize) -> Result<(), String> {
        let rest = self.rest(&self.0.jobs, MAX_PIPELINE_JOBS, count, |jobs| {
            format!(
                "the pipeline comes to {jobs} jobs here, and may have at most {MAX_PIPELINE_JOBS} \
                 jobs: those that calls bring and every variant of a matrix count"
            )
        })?;
        self.0.jobs.store(rest, Relaxed);
        Ok(())
    }

    /// Takes what a pipeline has already: `jobs` of them, their rows of `bytes`.
    pub(crate) fn written(&self, jobs: u64, bytes: u64) -> Result<(), String> {
        let count = |number| usize::try_from(number).unwrap_or(usize::MAX);
        self.jobs(count(jobs))?;
        self.text(count(bytes))
    }

    /// Where the budget was refused to somebody and why, if it was.
    pub(crate) fn check(&self) -> Result<(), String> {
        match self.0.refused.get() {
            None => Ok(()),
            Some(Refusal { place, reason }) if place.is_empty() => Err(reason.clone()),
            Some(Refusal { place, reason }) => Err(format!("{place}: {reason}")),
        }
    }

    /// What is left once `amount` is taken; one run is read by one task.
    fn rest(
        &self,
        left: &AtomicUsize,
        limit: usize,
        amount: usize,
        reason: impl FnOnce(usize) -> String,
    ) -> Result<usize, String> {
        if let Some(refusal) = self.0.refused.get() {
            return Err(refusal.reason.clone());
        }
        let now = left.load(Relaxed);
        if let Some(rest) = now.checked_sub(amount) {
            return Ok(rest);
        }
        let refusal = self.0.refused.get_or_init(|| Refusal {
            place: self
                .0
                .place
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            reason: reason((limit - now).saturating_add(amount)),
        });
        Err(refusal.reason.clone())
    }
}
