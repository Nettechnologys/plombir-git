//! How an external runner and the server name a job to each other
//! ([`crate::ci_steps::HELD_JOBS_PROTOCOL`]).
//!
//! A runner keeps its registration over a restart, so to the server the process
//! that was killed in the middle of a job and the one that comes back are one
//! runner. Two things tell them apart: the list of the jobs a process holds,
//! which it sends when it asks for work, says it is alive or stops, and the
//! attempt it was handed, which it sends with every report about a job.

/// The jobs this runner holds, with every poll, heartbeat and deregistration:
/// `none`, or [`ClaimedJob`]s separated by commas. A runner below
/// [`crate::ci_steps::HELD_JOBS_PROTOCOL`] sends no such header.
pub const HELD_JOBS_HEADER: &str = "x-plombir-git-runner-jobs";

/// `true` with the polls of a runner that runs jobs only in containers: it is not
/// handed a job without an `image:`. A server that does not know the header hands
/// it one, and the runner fails the job instead of running it.
pub const CONTAINERS_ONLY_HEADER: &str = "x-plombir-git-runner-containers-only";

/// The attempt a report about a job is for, as the poll that handed the job out
/// named it.
pub const JOB_ATTEMPT_HEADER: &str = "x-plombir-git-job-attempt";

/// What [`HELD_JOBS_HEADER`] says for a runner without a job.
const NO_JOBS: &str = "none";

/// A job as it was handed to a runner: `<id>/<attempt>` on the wire, `<id>`
/// from a server that does not count attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimedJob {
    pub id: i64,
    pub attempt: Option<i64>,
}

impl From<i64> for ClaimedJob {
    fn from(id: i64) -> Self {
        Self { id, attempt: None }
    }
}

impl std::fmt::Display for ClaimedJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.attempt {
            Some(attempt) => write!(f, "{}/{attempt}", self.id),
            None => write!(f, "{}", self.id),
        }
    }
}

impl ClaimedJob {
    /// Whether this names `attempt` of job `id`.
    pub fn is(&self, id: i64, attempt: i64) -> bool {
        self.id == id && self.attempt.is_none_or(|named| named == attempt)
    }

    fn parse(text: &str) -> Option<Self> {
        let (id, attempt) = match text.split_once('/') {
            Some((id, attempt)) => (id, Some(attempt.parse().ok()?)),
            None => (text, None),
        };
        Some(Self {
            id: id.parse().ok()?,
            attempt,
        })
    }
}

/// `jobs` as [`HELD_JOBS_HEADER`] carries them.
pub fn format_held_jobs(jobs: &[ClaimedJob]) -> String {
    if jobs.is_empty() {
        return NO_JOBS.to_string();
    }
    jobs.iter()
        .map(ClaimedJob::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// What [`HELD_JOBS_HEADER`] says; `None` for what is not a list of jobs. Never
/// a shorter list: a job left out of it is taken for lost.
pub fn parse_held_jobs(text: &str) -> Option<Vec<ClaimedJob>> {
    if text.trim() == NO_JOBS {
        return Some(Vec::new());
    }
    text.split(',')
        .map(|job| ClaimedJob::parse(job.trim()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_jobs_read_back_as_they_were_written() {
        for jobs in [
            vec![],
            vec![ClaimedJob::from(7)],
            vec![
                ClaimedJob {
                    id: 12,
                    attempt: Some(3),
                },
                ClaimedJob::from(7),
            ],
        ] {
            assert_eq!(parse_held_jobs(&format_held_jobs(&jobs)), Some(jobs));
        }
    }

    #[test]
    fn a_list_with_one_unreadable_job_is_not_a_shorter_list() {
        for text in ["", "none, 7/1", "7/1,", "7/1, x", "7/", "/1", "7/1/2"] {
            assert_eq!(parse_held_jobs(text), None, "{text:?}");
        }
    }

    #[test]
    fn an_attempt_names_only_itself() {
        let claimed = ClaimedJob {
            id: 7,
            attempt: Some(2),
        };
        assert!(claimed.is(7, 2));
        assert!(!claimed.is(7, 3));
        assert!(!claimed.is(8, 2));
        assert!(ClaimedJob::from(7).is(7, 3));
    }
}
