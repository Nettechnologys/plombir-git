//! Review iterations: mentioning the bot in its pull request starts its next
//! run on that pull request's branch (ADR-0001 D11, card_5123a85574c3).
//!
//! The loop "review → change" closes without a person carrying the comments
//! over by hand. A review, or a line comment, that mentions `@bot` starts an
//! iteration when every check holds:
//!
//! 1. the pull request was opened by **this** bot, from a branch of the
//!    repository itself under the bot's prefix, and it is still open — a
//!    mention anywhere else is just a mention;
//! 2. a **person** wrote it (not a bot — the guard against a bot → bot loop —
//!    and not an agent run's token), and that person may write to the
//!    repository;
//! 3. every check of the first run that is about the bot and the instance
//!    ([`super::run`]'s D6): agents on, a profile switched on that lists the
//!    repository, a bot that may write here, something to run it on, no other
//!    active run of the bot in the repository, a run left today;
//! 4. fewer iterations on this pull request than the profile allows.
//!
//! Text a mention by somebody who cannot start a run is silent: the bot does
//! not answer strangers, so they cannot make it talk. The refusal still goes
//! to the audit log. Every other refusal is said on the pull request.
//!
//! **What the iteration reads.** Its task holds the review the bot has not
//! worked on yet: review bodies and line comments (with file and line)
//! written after the newest `review_cursor` of the earlier rounds on the pull
//! request that **succeeded**, by people with write access — the filter of
//! `super::trust`. A round that failed or was cancelled did not do what its
//! comments asked, so the next one reads them again. The cursor is read from
//! the runs, never from a "read" flag a person can click.
//!
//! **One run at a time.** A mention while the bot already works on the pull
//! request starts nothing: the unique `(repository_id, bot_id, active)` index
//! decides it, as for assignments, so two mentions racing are one run. The
//! bot says it will read the comment in its next round, and the cursor makes
//! that true — the comment was written after the running round's cursor.
//!
//! The iteration's token may push to the pull request's branch and nothing
//! else; its pushes, like the first run's, wait for a person to approve the
//! new head before CI runs (ADR-0001 D4).

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};

use rg_db::entities::{agent_run, pull_request, user};

use super::profile;
use super::run::{
    self, AgentRunLauncher, AssignmentOutcome, IterationTarget, Place, PlannedRun, Refusal,
    Reservation, RunTarget, Speaker,
};
use crate::db::DbPools as _;

/// A review or a line comment that may mention the bot of its pull request.
#[derive(Clone, Copy, Debug)]
pub struct ReviewMention<'a> {
    /// The pull request's row id.
    pub pull_request_id: i64,
    /// Who wrote it.
    pub author_id: i64,
    /// The text whose `@names` are mentions.
    pub text: &'a str,
    /// What the mention is, unique per piece of text: `review:<id>`,
    /// `review_comment:<id>`. The same text delivered twice is one run.
    pub source: &'a str,
}

/// Start the iteration `mention` asks for, if every check holds (see the
/// module docs). Called once the review or comment committed; never fails it.
pub async fn after_review_mention(
    db: &impl crate::db::DbPools,
    launcher: &AgentRunLauncher<'_>,
    mention: ReviewMention<'_>,
) -> AssignmentOutcome {
    match try_after_review_mention(db, launcher, mention).await {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::error!(
                pull_request_id = mention.pull_request_id,
                source = mention.source,
                error = %format!("{error:#}"),
                "a mention of a bot on its pull request could not be checked for an iteration"
            );
            AssignmentOutcome::NotAnAgent
        }
    }
}

/// Whether `text` mentions the account `username` — by the same reading of
/// `@names` the notifications use, so code and e-mail addresses mention
/// nobody.
pub(super) fn mentions(username: &str, text: &str) -> bool {
    crate::notification::thread::mentioned_usernames(text)
        .iter()
        .any(|name| name.eq_ignore_ascii_case(username))
}

/// Whether `pr` is one an iteration of `bot` may work on: opened by the bot,
/// from a branch of the repository itself under the bot's prefix, and open.
fn iterable(bot: &user::Model, pr: &pull_request::Model) -> bool {
    pr.state == "open"
        && !pr.was_merged()
        && pr.author_id == bot.id
        && pr.head_repo_id.is_none()
        && run::prefix_is_the_bots(&bot.username, &format!("refs/heads/{}", pr.head_branch))
}

/// The refusals a mention by somebody who may not start a run gets: written
/// down, never said.
pub(super) fn said_out_loud(refusal: &Refusal) -> bool {
    !matches!(refusal.reason, "not_a_person" | "assigner_cannot_write")
}

fn iteration_limit(limit: i64) -> Refusal {
    Refusal::new(
        "iteration_limit",
        format!(
            "I have worked on this pull request {limit} times, which is my limit. A person takes \
             it from here, or my owner can raise the limit under Settings → Agents."
        ),
    )
}

fn already_on_it() -> Refusal {
    Refusal::new(
        "iteration_in_progress",
        "I am already working on this pull request. I will read your comment in my next round: \
         mention me again once I have pushed.",
    )
}

async fn try_after_review_mention(
    db: &impl crate::db::DbPools,
    launcher: &AgentRunLauncher<'_>,
    mention: ReviewMention<'_>,
) -> Result<AssignmentOutcome> {
    let pools = db.owned();
    let read = pools.read();
    let Some(pr) = rg_db::ops::pull_request_ops::find_by_id(read, mention.pull_request_id).await?
    else {
        return Ok(AssignmentOutcome::NotAnAgent);
    };
    let Some(bot) = rg_db::ops::user_ops::find_by_id(read, pr.author_id).await? else {
        return Ok(AssignmentOutcome::NotAnAgent);
    };
    // 1. The bot's own open pull request, mentioned by name.
    if !bot.is_bot() || !mentions(&bot.username, mention.text) || !iterable(&bot, &pr) {
        return Ok(AssignmentOutcome::NotAnAgent);
    }
    let saved = profile::get(read, &bot).await?;
    if !launcher.enabled && saved.is_none() {
        return Ok(AssignmentOutcome::NotAnAgent);
    }
    let repository = rg_db::ops::repo_ops::find_by_id(read, pr.repo_id)
        .await?
        .context("the pull request's repository is gone")?;
    let (owner, name) = crate::repo::service::repository_identity(read, repository.id).await?;
    let speaker = Speaker { bot, owner, name };
    let place = Place::PullRequest(&pr);
    let refused = |refusal: Refusal| {
        let speaker = &speaker;
        let pools = &pools;
        async move {
            if said_out_loud(&refusal) {
                run::refuse(pools, speaker, place, Some(mention.author_id), &refusal).await;
            } else {
                run::record_refusal(pools, speaker, place, Some(mention.author_id), &refusal).await;
            }
            Ok(AssignmentOutcome::Refused(refusal))
        }
    };

    // 2. and 3. The checks the first run makes, with the mention's author in
    // the assigner's place.
    let checked = run::check_launch(
        read,
        launcher,
        &repository,
        &speaker.bot,
        saved.as_ref(),
        Some(mention.author_id),
    )
    .await?;
    let (job, runs_per_day) = match checked {
        Ok(checked) => checked,
        Err(refusal) => return refused(in_progress_here(read, &pr, refusal).await?).await,
    };
    let saved = saved.context("a mention that passed its checks has a profile")?;

    // 4. The profile's limit on iterations of one pull request.
    let earlier = rg_db::ops::agent_run_ops::runs_on_pull_request(read, pr.id).await?;
    let iterations = earlier
        .iter()
        .filter(|run| run.pull_request_id == Some(pr.id))
        .count() as i64;
    if iterations >= saved.profile.max_iterations {
        return refused(iteration_limit(saved.profile.max_iterations)).await;
    }
    let iteration = earlier.iter().map(|run| run.iteration).max().unwrap_or(1) + 1;
    let issue_id = earlier
        .iter()
        .find(|run| run.result_pull_request_id == Some(pr.id))
        .or_else(|| earlier.iter().rev().find(|run| run.issue_id.is_some()))
        .and_then(|run| run.issue_id);
    // Only a round that did the work moves the cursor (see the module docs).
    let since = earlier
        .iter()
        .filter(|run| run.status == "succeeded")
        .filter_map(|run| run.review_cursor)
        .max();

    // The commit the iteration starts from: the branch as it is now.
    let head = {
        let repo_path = run::repo_path(launcher, &speaker);
        let branch = pr.head_branch.clone();
        crate::blocking::run_blocking_git(
            "read a pull request's branch for an iteration",
            move || crate::repo::service::try_get_branch_sha(&repo_path, &branch),
        )
        .await?
    };
    let Some(commit_sha) = head else {
        return refused(Refusal::new(
            "branch_gone",
            format!(
                "I cannot continue: the branch `{}` of this pull request is gone.",
                pr.head_branch
            ),
        ))
        .await;
    };
    let requester = rg_db::ops::user_ops::find_by_id(read, mention.author_id)
        .await?
        .context("the mention's author passed the checks and is gone")?;

    // Taken before the review is read: what is written from here on reaches
    // this round or the next, never neither.
    let review_cursor = Utc::now();
    let task = super::trust::write_iteration_task(
        read,
        super::trust::IterationTaskSource {
            repository: &repository,
            owner: &speaker.owner,
            name: &speaker.name,
            pull_request: &pr,
            bot: &speaker.bot,
            requester: &requester,
            commit_sha: &commit_sha,
            iteration,
            since,
        },
    )
    .await?;
    let planned = PlannedRun {
        speaker: speaker.clone(),
        repository_id: repository.id,
        actor_id: requester.id,
        job,
        commit_sha,
        ref_name: format!("refs/heads/{}", pr.head_branch),
        runs_per_day,
        task,
        target: RunTarget::PullRequest(Box::new(IterationTarget {
            pull_request: pr.clone(),
            iteration,
            review_cursor,
        })),
    };
    let trigger_key = format!("pr_mention:{}:{}", mention.source, speaker.bot.id);
    let pr_id = pr.id;
    let write = pools.write();
    let (reserved, planned) =
        rg_db::contention::retry_transaction("record an agent run iteration", || {
            let mut planned = planned.clone();
            let trigger_key = &trigger_key;
            async move {
                let txn = write
                    .begin()
                    .await
                    .context("db: begin recording an agent run iteration")?;
                let reserved = async {
                    // The run names the issue and the pull request as well, and MySQL
                    // comes to them first. Whoever deletes one of them has the repository
                    // by then.
                    rg_db::ops::agent_profile_ops::hold_for_launch(&txn, planned.speaker.bot.id)
                        .await?;
                    rg_db::ops::administration_ops::lock_repository(&txn, planned.repository_id)
                        .await?;
                    // The owner may have lowered the limit since it was read, and another
                    // round may have come and gone.
                    let limit = match run::refresh_plan(&txn, launcher, &mut planned).await? {
                        Ok(limit) => limit,
                        Err(reason) => return Ok(Reservation::Refused(reason)),
                    };
                    let rounds = rg_db::ops::agent_run_ops::runs_on_pull_request(&txn, pr_id)
                        .await?
                        .iter()
                        // Not this very round, whose commit went through and did not say so.
                        .filter(|run| run.pull_request_id == Some(pr_id))
                        .filter(|run| run.trigger_key != *trigger_key)
                        .count() as i64;
                    if rounds >= limit {
                        return Ok(Reservation::Refused(iteration_limit(limit)));
                    }
                    run::reserve_in(&txn, &planned, issue_id, trigger_key).await
                };
                match reserved.await {
                    Ok(reserved) => {
                        txn.commit()
                            .await
                            .context("db: commit an agent run iteration")?;
                        Ok((reserved, planned))
                    }
                    Err(error) => {
                        if let Err(rollback) = txn.rollback().await {
                            tracing::warn!(
                                error = %format!("{rollback:#}"),
                                "an agent run iteration could not be rolled back"
                            );
                        }
                        Err(error)
                    }
                }
            }
        })
        .await?;
    match reserved {
        Reservation::Refused(refusal) => refused(in_progress_here(read, &pr, refusal).await?).await,
        Reservation::Run { run_id, attempt_id } => {
            Ok(run::enqueue(&pools, launcher, &planned, place, run_id, attempt_id).await)
        }
    }
}

/// `refusal`, said as "I will read it next round" when what it refuses is a
/// second run beside one already working on this same pull request.
async fn in_progress_here(
    db: &sea_orm::DatabaseConnection,
    pr: &pull_request::Model,
    refusal: Refusal,
) -> Result<Refusal> {
    if refusal.reason != "run_in_progress" {
        return Ok(refusal);
    }
    let on_this_one = agent_run::Entity::find()
        .filter(agent_run::Column::RepositoryId.eq(pr.repo_id))
        .filter(agent_run::Column::BotId.eq(pr.author_id))
        .filter(agent_run::Column::Active.eq(true))
        .one(db)
        .await
        .context("db: look for the bot's active run")?
        .is_some_and(|active| {
            active.pull_request_id == Some(pr.id) || active.result_pull_request_id == Some(pr.id)
        });
    Ok(if on_this_one {
        already_on_it()
    } else {
        refusal
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_mention_by_name_addresses_the_bot() {
        assert!(mentions("alice-agent", "@alice-agent please fix the test"));
        assert!(mentions("alice-agent", "thanks @Alice-Agent!"));
        for text in [
            "alice-agent, fix it",
            "mail alice-agent@example.test",
            "`@alice-agent` in code",
            "@alice-agent-two",
            "",
        ] {
            assert!(!mentions("alice-agent", text), "{text:?} addressed the bot");
        }
    }

    #[test]
    fn a_refusal_for_a_stranger_is_not_said() {
        for silent in ["not_a_person", "assigner_cannot_write"] {
            assert!(!said_out_loud(&Refusal::new(silent, "x")));
        }
        for said in [
            "iteration_limit",
            "run_in_progress",
            "repository_not_allowed",
        ] {
            assert!(said_out_loud(&Refusal::new(said, "x")));
        }
    }
}
