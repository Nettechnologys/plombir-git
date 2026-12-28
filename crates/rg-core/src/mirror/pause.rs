//! How long a mirror is left alone whose remote ran into a time limit.
//!
//! Such a pass has kept one of the [`super::passes::AT_ONCE`] places for all of
//! that limit, and a few remotes that give a drop at a time could keep every
//! place for good. So the mirror waits at least as long as its remote took, and
//! twice as long after every further pass of the kind. A pass that ends any other
//! way, and new settings, begin the count again.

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

/// The pause after a pass that ended with `error` and had `earlier` passes of the
/// kind right before it. `None` when it was no time limit that ended it.
pub(super) fn after(error: &anyhow::Error, earlier: i32) -> Option<Pause> {
    let limit = error
        .chain()
        .find_map(|cause| match cause.downcast_ref::<GitCliError>()? {
            GitCliError::Timeout { timeout, .. } => Some(*timeout),
            GitCliError::WentQuiet { idle, .. } => Some(*idle),
            _ => None,
        })?;
    let earlier = earlier.max(0);
    let first = Duration::from_std(limit).map_or(LONGEST, |limit| limit.clamp(SHORTEST, LONGEST));
    // Past the longest one long before the shift runs out of bits.
    let lasts = first * (1 << earlier.min(10));
    Some(Pause {
        timed_out: earlier.saturating_add(1),
        lasts: lasts.min(LONGEST),
    })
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

    #[test]
    fn another_failure_is_no_reason_to_wait() {
        assert_eq!(after(&anyhow::anyhow!("connection refused"), 3), None);
        let abandoned = GitCliError::Abandoned {
            command: "git push".to_string(),
        };
        assert_eq!(after(&abandoned.into(), 3), None);
    }
}
