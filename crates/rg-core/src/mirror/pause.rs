//! How long a mirror is left alone whose remote ran into a time limit.
//!
//! Such a pass has kept one of the [`super::passes::AT_ONCE`] places for all of
//! that limit, and a few remotes that give a drop at a time could keep every
//! place for good. So the mirror waits at least as long as its remote took, and
//! twice as long after every further pass of the kind. A pass that ends any other
//! way, and new settings, begin the count again.
//!
//! Its LFS server is part of the remote ([`Shortfall`]). A pass that got some of
//! the objects through before the time was up is the first of the kind every time:
//! it gives its place back for as long as it had it, and a repository with more of
//! them than fit into one pass still gets there.

use chrono::Duration;
use rg_git::cli_gateway::GitCliError;

/// The shortest one, however short the limit was.
const SHORTEST: Duration = super::push::RETRY_AFTER_FAILURE;

/// The longest one: a remote that has recovered is found within a day.
const LONGEST: Duration = Duration::hours(24);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Pause {
    /// How many passes in a row ran into a limit, this one included.
    pub(super) timed_out: i32,
    pub(super) lasts: Duration,
}

/// The LFS server of a mirror ran into a time limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OutOfTime {
    /// How long the pass was at the objects.
    pub(super) lasted: std::time::Duration,
    /// Whether any object went through all the same.
    pub(super) moved: bool,
}

/// What a pass has to say of the LFS objects that did not go through.
#[derive(Debug, thiserror::Error)]
#[error("{text}")]
pub(super) struct Shortfall {
    pub(super) text: String,
    /// Set when time was the reason.
    pub(super) out_of_time: Option<OutOfTime>,
}

/// The pause after a pass whose LFS objects ran `out_of_time`.
pub(super) fn after_objects(out_of_time: OutOfTime, earlier: i32) -> Pause {
    let earlier = if out_of_time.moved { 0 } else { earlier };
    grown(out_of_time.lasted, earlier)
}

/// The pause after a pass that ended with `error` and had `earlier` passes of the
/// kind right before it. `None` when it was no time limit that ended it.
pub(super) fn after(error: &anyhow::Error, earlier: i32) -> Option<Pause> {
    let limit = error
        .chain()
        .find_map(|cause| match cause.downcast_ref::<GitCliError>()? {
            GitCliError::Timeout { timeout, .. } => Some(*timeout),
            GitCliError::WentQuiet { idle, .. } => Some(*idle),
            _ => None,
        });
    match limit {
        Some(limit) => Some(grown(limit, earlier)),
        None => error
            .downcast_ref::<Shortfall>()?
            .out_of_time
            .map(|out_of_time| after_objects(out_of_time, earlier)),
    }
}

/// The pause after a remote kept a pass waiting for `limit`, as it had `earlier`
/// ones right before it.
fn grown(limit: std::time::Duration, earlier: i32) -> Pause {
    let earlier = earlier.max(0);
    let first = Duration::from_std(limit).map_or(LONGEST, |limit| limit.clamp(SHORTEST, LONGEST));
    // Past the longest one long before the shift runs out of bits.
    let lasts = first * (1 << earlier.min(10));
    Pause {
        timed_out: earlier.saturating_add(1),
        lasts: lasts.min(LONGEST),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stopped_after(hours: u64) -> anyhow::Error {
        anyhow::Error::from(GitCliError::Timeout {
            command: "git fetch".to_string(),
            timeout: std::time::Duration::from_secs(hours * 60 * 60),
        })
        .context("the pass of a mirror")
    }

    fn fell_silent() -> anyhow::Error {
        GitCliError::WentQuiet {
            command: "git push".to_string(),
            idle: std::time::Duration::from_secs(5 * 60),
        }
        .into()
    }

    fn minutes(error: &anyhow::Error, earlier: i32) -> i64 {
        let pause = after(error, earlier).expect("a time limit ended it");
        assert_eq!(pause.timed_out, earlier.saturating_add(1));
        pause.lasts.num_minutes()
    }

    #[test]
    fn the_pause_grows_with_every_pass_that_ran_out_of_time() {
        let silent =
            [0, 1, 2, 3, 7, 8, 40, i32::MAX].map(|earlier| minutes(&fell_silent(), earlier));
        assert_eq!(silent, [10, 20, 40, 80, 1280, 1440, 1440, 1440]);
        // The place was taken for five hours: ten minutes give nobody a turn.
        let dripping = [0, 1, 2, 3].map(|earlier| minutes(&stopped_after(5), earlier));
        assert_eq!(dripping, [300, 600, 1200, 1440]);
        assert_eq!(minutes(&stopped_after(1000), 0), 1440);
    }

    /// card_b9a2561073e5: the objects of a mirror take its place in the queue as
    /// its refs do.
    #[test]
    fn an_lfs_server_that_ran_out_of_time_is_waited_for_like_git() {
        let hour = std::time::Duration::from_secs(60 * 60);
        let shortfall = |out_of_time| Shortfall {
            text: "2 LFS object(s) did not reach the push mirror".to_string(),
            out_of_time,
        };
        let ran_out = |moved| {
            let lasted = 2 * hour;
            shortfall(Some(OutOfTime { lasted, moved }))
        };
        let alone = anyhow::Error::from(ran_out(false));
        let with_git = anyhow::anyhow!("rejected").context(ran_out(false));
        for error in [&alone, &with_git] {
            let pauses = [0, 1, 2, 9].map(|earlier| minutes(error, earlier));
            assert_eq!(pauses, [120, 240, 480, 1440], "{error:#}");
        }
        // What git has to say of the time comes first.
        let git_too = fell_silent().context(ran_out(false));
        assert_eq!(minutes(&git_too, 0), 10);
        // With some of the objects through, the next pass has a chance too.
        let slow = after(&ran_out(true).into(), 7).expect("a time limit ended it");
        assert_eq!((slow.timed_out, slow.lasts.num_minutes()), (1, 120));
        assert_eq!(after(&shortfall(None).into(), 3), None);
    }

    #[test]
    fn another_failure_is_no_reason_to_wait() {
        assert_eq!(after(&anyhow::anyhow!("connection refused"), 3), None);
        let abandoned = GitCliError::Abandoned {
            command: "git push".to_string(),
        };
        assert_eq!(after(&abandoned.into(), 3), None);
    }
}
