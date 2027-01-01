//! Whose change a pull request is, for counting the approvals of it (F24,
//! card_1b189c69b5ec).
//!
//! "Requires N approvals" means N people who did not make the change looked at
//! it. `docs/branch-protection.md` lists who counts as having made it and why;
//! in short, everybody who
//!
//! - opened the pull request;
//! - pushed a branch to a commit that is in the pull request now
//!   (`branch_pushes`) — any of them, not only the last, on any branch of the
//!   repository the head is in or of the base, by an ordinary push, a forced
//!   one, the web editor or an applied suggestion;
//! - is the author or the committer of such a commit by its e-mail. That is no
//!   proof of anything, so it only ever takes an approval away; it is what is
//!   left of a push made before the server kept a record;
//! - owns the bot that did one of these, or started the agent run that did.
//!
//! "In the pull request" leaves out what was accepted before ([`settle`]): the
//! commits that a merge commit of this server brought, if somebody who did not
//! make that change approved the head it names or merged it. Without it everybody
//! who ever worked on `develop` made its merge into `main`, and a small team had
//! nobody left to approve a release. A squash and a rebase accept nothing: neither
//! says what it was made of.
//!
//! Every other merged pull request passes on everybody who made it, for a squash
//! and a rebase leave commits that nobody pushed. Who made a merged pull request
//! is asked of all it brought and of what was merged into it, whatever of that
//! was accepted before: each is read once, in any order ([`read_merged`]).
//!
//! Wherever the record leaves it open who made something, they all did. Where a
//! merged pull request cannot be read, or there are too many to, nobody can be
//! told from an author and no approval counts ([`Untold`]).
//!
//! A `Co-authored-by:` line is not among them. Anyone writes one about anyone,
//! and this server writes the reviewer's name there when their suggestion is
//! applied: counting it would take the approval of whoever reviewed with
//! suggestions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};

use rg_db::entities::{branch_push, pull_request, repository, user};
use rg_db::ops::{
    agent_run_ops, branch_push_ops, pr_review_ops, pull_request_ops, repo_ops, user_ops,
};

/// How much one check reads.
#[derive(Clone, Copy)]
struct Limits {
    /// The commits the pull request itself brings.
    own_commits: usize,
    /// The merged pull requests in it, and the commits those brought.
    pull_requests: usize,
    commits: usize,
}

const LIMITS: Limits = Limits {
    own_commits: 80_000,
    pull_requests: 200,
    commits: 20_000,
};

/// How much git may say of the commits of one pull request. The most of them that
/// [`LIMITS`] lets through have about 200 bytes each, so their number is refused long
/// before this.
const MAX_LISTING_BYTES: u64 = 64 * 1024 * 1024;

/// Why it cannot be told who made a change. Whoever is not known to have made
/// it may have, so there is no approval to count.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum Untold {
    #[error(
        "it brings more than {pull_requests} merged pull requests, or more than {commits} commits \
         in them"
    )]
    TooMuch {
        pull_requests: usize,
        commits: usize,
    },
    #[error("it brings more than {0} commits")]
    TooManyCommits(usize),
    #[error("the commits of merged pull request #{0}, which is in it, can no longer be read")]
    Unreadable(i64),
}

/// Everybody whose change a pull request is.
#[derive(Default)]
pub(super) struct ChangeAuthors {
    opener: Option<i64>,
    opener_owner: Option<i64>,
    /// Who opened the merged pull requests that are in it and were not accepted.
    merged_openers: HashSet<i64>,
    pushers: HashSet<i64>,
    pusher_owners: HashSet<i64>,
    run_starters: HashSet<i64>,
    /// E-mails of the commits' authors and committers, in lower case.
    emails: HashSet<String>,
}

impl ChangeAuthors {
    /// Read who made the change of `pr`, a pull request into `base`, or why that
    /// cannot be told.
    ///
    /// Fails when git or the database cannot answer: an approval that cannot
    /// be told from the author's own opens nothing.
    pub(super) async fn of(
        db: &DatabaseConnection,
        repo_root: &Path,
        base: &repository::Model,
        pr: &pull_request::Model,
    ) -> Result<Result<Self, Untold>> {
        Self::within(db, repo_root, base, pr, LIMITS).await
    }

    async fn within(
        db: &DatabaseConnection,
        repo_root: &Path,
        base: &repository::Model,
        pr: &pull_request::Model,
        limits: Limits,
    ) -> Result<Result<Self, Untold>> {
        let base_branch = format!("refs/heads/{}", pr.base_branch);
        // The commit the approvals were given for, and the merge is pinned to.
        // A pull request that records none is merged as its branch stands.
        let head = match pr.head_sha.as_deref().filter(|sha| !sha.is_empty()) {
            Some(sha) => sha.to_owned(),
            None => format!("refs/heads/{}", pr.head_branch),
        };
        let source = Source {
            db,
            repo_root,
            base,
            limits,
        };
        // A head no repository holds cannot be merged either: the merge is
        // pinned to the same commit.
        let most = limits.own_commits;
        let history = history_of(source, pr, &base_branch, &head, most + 1)
            .await?
            .unwrap_or_default();
        if history.commits.len() > most {
            return Ok(Err(Untold::TooManyCommits(most)));
        }
        let (accepted, of_the_rest) = match settle(source, &history, &base_branch).await? {
            Ok(settled) => settled,
            Err(untold) => return Ok(Err(untold)),
        };
        let mut authors = Self::of_commits(source, pr, &history, &accepted).await?;
        authors.take_in(&of_the_rest);
        Ok(Ok(authors))
    }

    /// Who made what `pr` brings or brought: `history`, less what is `accepted`
    /// of it.
    async fn of_commits(
        source: Source<'_>,
        pr: &pull_request::Model,
        history: &History,
        accepted: &[bool],
    ) -> Result<Self> {
        let Source { db, base, .. } = source;
        let repositories: Vec<i64> = std::iter::once(base.id).chain(pr.head_repo_id).collect();
        let pushes = branch_push_ops::list_of_commits(db, &repositories, &history.ids()).await?;
        let pushes = history.pushes_with_more_than(accepted, pushes);

        let mut run_starters: HashSet<i64> = agent_run_ops::runs_on_pull_request(db, pr.id)
            .await?
            .into_iter()
            .map(|run| run.triggered_by)
            .collect();
        let attempts: HashSet<i64> = pushes
            .iter()
            .filter_map(|push| push.agent_run_attempt_id)
            .collect();
        for attempt in attempts {
            if let Some(run) = agent_run_ops::run_of_attempt(db, attempt).await? {
                run_starters.insert(run.triggered_by);
            }
        }

        Ok(Self {
            opener: Some(pr.author_id),
            opener_owner: user_ops::find_by_id(db, pr.author_id)
                .await?
                .and_then(|author| author.bot_owner_id),
            merged_openers: HashSet::new(),
            pushers: pushes.iter().filter_map(|push| push.pusher_id).collect(),
            pusher_owners: pushes
                .iter()
                .filter_map(|push| push.pusher_owner_id)
                .collect(),
            run_starters,
            emails: history.emails_outside(accepted),
        })
    }

    /// Those who made a change that is a part of this one made this one too.
    fn take_in(&mut self, part: &Self) {
        self.merged_openers.extend(part.opener);
        self.merged_openers.extend(&part.merged_openers);
        self.pushers.extend(&part.pushers);
        self.pusher_owners.extend(part.opener_owner);
        self.pusher_owners.extend(&part.pusher_owners);
        self.run_starters.extend(&part.run_starters);
        self.emails.extend(part.emails.iter().cloned());
    }

    /// What `person` did to be one of the authors, for the sentence that says
    /// why their approval does not count; `None` for somebody else.
    pub(super) async fn part_of(
        &self,
        db: &DatabaseConnection,
        person: &user::Model,
    ) -> Result<Option<&'static str>> {
        let part = if self.opener == Some(person.id) {
            "opened it"
        } else if self.opener_owner == Some(person.id) {
            "owns the bot that opened it"
        } else if self.pushers.contains(&person.id) {
            "pushed commits that are in it"
        } else if self.pusher_owners.contains(&person.id) {
            "owns the bot, or added the deploy key, that pushed commits in it"
        } else if self.run_starters.contains(&person.id) {
            "started the agent run that worked on it"
        } else if self.merged_openers.contains(&person.id) {
            "opened a merged pull request that is in it"
        } else if self.emails.contains(&person.email.to_lowercase()) {
            "is the author or committer of commits in it"
        } else if self.wrote_through_a_bot(db, person).await? {
            "owns the bot that is the author or committer of commits in it"
        } else {
            return Ok(None);
        };
        Ok(Some(part))
    }

    /// Whether a commit names a bot of `person`: by the e-mail of its account,
    /// or by the one an agent run's job commits under.
    async fn wrote_through_a_bot(
        &self,
        db: &DatabaseConnection,
        person: &user::Model,
    ) -> Result<bool> {
        Ok(user::Entity::find()
            .filter(user::Column::BotOwnerId.eq(person.id))
            .all(db)
            .await
            .context("db: list the bots of an approver")?
            .iter()
            .any(|bot| {
                self.emails.contains(&bot.email.to_lowercase())
                    || self
                        .emails
                        .contains(&format!("{}@agents.invalid", bot.username).to_lowercase())
            }))
    }
}

/// Where the question is asked: the repository pull requests go into, and what
/// it takes to read it.
#[derive(Clone, Copy)]
struct Source<'a> {
    db: &'a DatabaseConnection,
    repo_root: &'a Path,
    base: &'a repository::Model,
    limits: Limits,
}

/// Which of the commits of `history` were accepted before, and who made what the
/// merged pull requests in the rest of it brought. A commit pushed past any pull
/// request is in neither.
///
/// `target` is the branch `history` is brought to. It stands in for the tip a
/// merge was made on where the row of a pull request records none.
async fn settle(
    source: Source<'_>,
    history: &History,
    target: &str,
) -> Result<Result<(Vec<bool>, ChangeAuthors), Untold>> {
    let mut accepted = vec![false; history.commits.len()];
    let in_it = merged_in(source, history).await?;
    let merged = match read_merged(source, &in_it, target).await? {
        Ok(merged) => merged,
        Err(untold) => return Ok(Err(untold)),
    };
    for pr in &in_it {
        let Some(merge) = history.merge_commit_of(pr) else {
            continue;
        };
        let authors = authors_of(&merged, &[pr.id]);
        if somebody_else_accepted(source, pr, merge.committer, &authors).await? {
            for commit in merge.brought {
                accepted[commit] = true;
            }
        }
    }
    let rest: Vec<i64> = in_it
        .iter()
        .filter(|pr| {
            let result = recorded(&pr.merge_commit_sha).and_then(|sha| history.places.get(sha));
            result.is_none_or(|&place| !accepted[place])
        })
        .map(|pr| pr.id)
        .collect();
    Ok(Ok((accepted, authors_of(&merged, &rest))))
}

/// The pull requests of the base merged as one of the commits of `history`.
///
/// One that came with an import is left out: what happened elsewhere is no answer
/// here, and its commits keep the authors they name.
async fn merged_in(source: Source<'_>, history: &History) -> Result<Vec<pull_request::Model>> {
    let mut merged =
        pull_request_ops::list_merged_as(source.db, source.base.id, &history.ids()).await?;
    merged.retain(|pr| pr.original_service.is_none() && pr.original_author.is_none());
    Ok(merged)
}

/// A merged pull request, read once.
struct Merged {
    /// Who made the commits it brought.
    authors: ChangeAuthors,
    /// The pull requests merged as one of those commits.
    parts: Vec<i64>,
}

/// Read each of `first` and of the pull requests merged into them, and into those:
/// a squash leaves nothing else of whoever pushed what it was made of.
async fn read_merged(
    source: Source<'_>,
    first: &[pull_request::Model],
    target: &str,
) -> Result<Result<HashMap<i64, Merged>, Untold>> {
    let Limits {
        pull_requests,
        commits,
        ..
    } = source.limits;
    let too_much = Untold::TooMuch {
        pull_requests,
        commits,
    };
    let mut known: HashSet<i64> = first.iter().map(|pr| pr.id).collect();
    let mut queue = first.to_vec();
    let mut read = HashMap::new();
    let mut left = commits;
    let mut next = 0;
    while let Some(pr) = queue.get(next).cloned() {
        next += 1;
        if queue.len() > pull_requests {
            return Ok(Err(too_much));
        }
        let base = recorded(&pr.base_sha).unwrap_or(target);
        let brought = match recorded(&pr.head_sha) {
            Some(head) => history_of(source, &pr, base, head, left + 1).await?,
            None => None,
        };
        let Some(brought) = brought else {
            return Ok(Err(Untold::Unreadable(pr.number)));
        };
        let Some(rest) = left.checked_sub(brought.commits.len()) else {
            return Ok(Err(too_much));
        };
        left = rest;
        let all_of_it = vec![false; brought.commits.len()];
        let authors = ChangeAuthors::of_commits(source, &pr, &brought, &all_of_it).await?;
        let mut parts = Vec::new();
        for part in merged_in(source, &brought).await? {
            parts.push(part.id);
            if known.insert(part.id) {
                queue.push(part);
            }
        }
        read.insert(pr.id, Merged { authors, parts });
    }
    Ok(Ok(read))
}

/// Everybody who made one of the pull requests `of`, or one merged into it on
/// whatever way.
fn authors_of(merged: &HashMap<i64, Merged>, of: &[i64]) -> ChangeAuthors {
    let mut authors = ChangeAuthors::default();
    let mut taken = HashSet::new();
    let mut next = of.to_vec();
    while let Some(id) = next.pop() {
        if !taken.insert(id) {
            continue;
        }
        if let Some(one) = merged.get(&id) {
            authors.take_in(&one.authors);
            next.extend(&one.parts);
        }
    }
    authors
}

fn recorded(sha: &Option<String>) -> Option<&str> {
    sha.as_deref().filter(|sha| !sha.is_empty())
}

/// Whether somebody who is none of its `authors` approved the head of `pr`, the
/// one its merge commit names, or merged it. They are held to what an approval
/// under a rule is held to: a person, not an author, who can write.
///
/// This server makes the merge commit and signs it with the account that merged:
/// `committer` is its e-mail.
async fn somebody_else_accepted(
    source: Source<'_>,
    pr: &pull_request::Model,
    committer: &str,
    authors: &ChangeAuthors,
) -> Result<bool> {
    let Source { db, base, .. } = source;
    let mut people = pr_review_ops::current_approvers(db, pr.id, recorded(&pr.head_sha)).await?;
    people.extend(user_ops::find_only_by_email_in_any_case(db, committer).await?);
    for person in people {
        if !person.is_bot()
            && authors.part_of(db, &person).await?.is_none()
            && crate::repo::service::can_write_repo(db, base, Some(person.id)).await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One commit a pull request brings.
struct Commit {
    id: String,
    /// All of its parents, the ones outside the pull request too.
    parents: Vec<String>,
    /// Of its author and its committer, in lower case.
    emails: [String; 2],
}

/// The commits a pull request brings, `base..head`, every one of them before
/// its parents.
#[derive(Default)]
struct History {
    commits: Vec<Commit>,
    /// Where in `commits` each one is.
    places: HashMap<String, usize>,
}

/// A merge commit that names what it was made of.
struct Merge<'a> {
    committer: &'a str,
    /// Where in the history the commits are that it brought, itself among them.
    brought: Vec<usize>,
}

impl History {
    fn new(commits: Vec<Commit>) -> Self {
        let places = commits
            .iter()
            .enumerate()
            .map(|(place, commit)| (commit.id.clone(), place))
            .collect();
        Self { commits, places }
    }

    fn ids(&self) -> Vec<String> {
        self.commits
            .iter()
            .map(|commit| commit.id.clone())
            .collect()
    }

    /// The merge commit `pr` was merged by, or `None` unless its two parents are
    /// the base and the head its row records. The row says neither for certain:
    /// both branches may move while it is written. A squash and a rebase name no
    /// head at all.
    fn merge_commit_of(&self, pr: &pull_request::Model) -> Option<Merge<'_>> {
        let base = recorded(&pr.base_sha)?;
        let head = recorded(&pr.head_sha)?;
        let result = *self.places.get(recorded(&pr.merge_commit_sha)?)?;
        let commit = &self.commits[result];
        (pr.merge_strategy.as_deref() == Some("merge") && commit.parents == [base, head]).then(
            || Merge {
                committer: &commit.emails[1],
                brought: self.range(base, result),
            },
        )
    }

    /// The commits reachable from the one at `result` and not from `base`. A
    /// `base` outside the pull request reaches nothing inside it.
    ///
    /// Every commit stands before its parents, so by the time one is taken all
    /// that lead to it have been, and the walk ends once only what `base`
    /// reaches is left.
    fn range(&self, base: &str, result: usize) -> Vec<usize> {
        let mut range = Vec::new();
        // The commits to look at next, and whether `base` reaches them.
        let mut next = BTreeMap::from([(result, false)]);
        if let Some(&base) = self.places.get(base) {
            next.insert(base, true);
        }
        while next.values().any(|below| !below) {
            let Some((place, below)) = next.pop_first() else {
                break;
            };
            if !below {
                range.push(place);
            }
            for parent in self.parents(place) {
                *next.entry(parent).or_insert(below) |= below;
            }
        }
        range
    }

    fn parents(&self, place: usize) -> impl Iterator<Item = usize> + '_ {
        self.commits[place]
            .parents
            .iter()
            .filter_map(|parent| self.places.get(parent).copied())
    }

    /// The pushes that left a branch at something not all accepted, the commits
    /// below the last one included.
    ///
    /// Which of two pushes brought a commit both contain is not known: a push is
    /// written down before it is made, so the first in the record may be one that
    /// failed. Both count.
    fn pushes_with_more_than(
        &self,
        accepted: &[bool],
        mut pushes: Vec<branch_push::Model>,
    ) -> Vec<branch_push::Model> {
        // Every commit stands before its parents, so from the end they come
        // first.
        let mut more = vec![false; self.commits.len()];
        for place in (0..self.commits.len()).rev() {
            more[place] = !accepted[place] || self.parents(place).any(|parent| more[parent]);
        }
        pushes.retain(|push| {
            self.places
                .get(&push.new_sha)
                .is_some_and(|&place| more[place])
        });
        pushes
    }

    fn emails_outside(&self, accepted: &[bool]) -> HashSet<String> {
        self.commits
            .iter()
            .zip(accepted)
            .filter(|(_, accepted)| !**accepted)
            .flat_map(|(commit, _)| &commit.emails)
            .filter(|email| !email.is_empty())
            .cloned()
            .collect()
    }
}

/// The commits `pr` brings to `base_revision` of the base at `head`, no more than
/// `limit` of them, or `None` when neither the repository its head is in nor the
/// base holds that commit.
async fn history_of(
    source: Source<'_>,
    pr: &pull_request::Model,
    base_revision: &str,
    head: &str,
    limit: usize,
) -> Result<Option<History>> {
    let Source {
        db,
        repo_root,
        base,
        ..
    } = source;
    let base_path = path_of(db, repo_root, base).await?;
    let mut head_paths = Vec::new();
    if let Some(id) = pr.head_repo_id {
        if let Some(fork) = repo_ops::find_by_id(db, id).await? {
            if fork.deleted_at.is_none() {
                head_paths.push(path_of(db, repo_root, &fork).await?);
            }
        }
    }
    // A name means the fork's branch and nothing in the base.
    if pr.head_repo_id.is_none() || !head.starts_with("refs/") {
        head_paths.push(base_path.clone());
    }
    let (base_revision, head) = (base_revision.to_owned(), head.to_owned());
    crate::blocking::run_blocking_git("read the commits of a pull request", move || {
        for head_path in &head_paths {
            let history = read_history(&base_path, &base_revision, head_path, &head, limit)?;
            if history.is_some() {
                return Ok(history);
            }
        }
        Ok(None)
    })
    .await
}

async fn path_of(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo: &repository::Model,
) -> Result<PathBuf> {
    let namespace =
        crate::repo::service::repository_namespace_name(db, repo.owner_id, repo.org_id).await?;
    Ok(repo_root.join(format!("{namespace}/{}.git", repo.name)))
}

fn read_history(
    base_path: &Path,
    base_revision: &str,
    head_path: &Path,
    head: &str,
    limit: usize,
) -> Result<Option<History>> {
    let git = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    // The commit a revision names, or `None` when the repository has none.
    // Anything else git has to say is a check that did not run.
    let resolve = |path: &Path, revision: &str| -> Result<Option<String>> {
        let output = git.run(
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{revision}^{{commit}}"),
            ],
            Some(path),
        )?;
        if output.success() {
            // `--end-of-options` is echoed by some versions of git.
            return Ok(output.stdout_str().lines().last().map(str::to_owned));
        }
        anyhow::ensure!(
            output.status.code() == Some(1),
            "git could not look up {revision}: {}",
            output.stderr_str().trim()
        );
        Ok(None)
    };

    let Some(head) = resolve(head_path, head)? else {
        return Ok(None);
    };
    let base = resolve(base_path, base_revision)?;

    let limit = format!("--max-count={limit}");
    let mut args = vec![
        "rev-list",
        "--topo-order",
        "--format=%H%x00%P%x00%ae%x00%ce",
        limit.as_str(),
        head.as_str(),
    ];
    if let Some(base) = base.as_deref() {
        args.extend(["--not", base]);
    }
    // A fork does not have what the base gained since; git is lent the base's
    // objects to walk both sides.
    let objects = std::path::absolute(base_path.join("objects"))
        .context("locate the base repository's objects")?;
    let objects = objects
        .to_str()
        .context("the base repository's path is not UTF-8")?;
    let lent = [("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects)];
    let env: &[(&str, &str)] = if head_path == base_path { &[] } else { &lent };
    let output = git.run_bounded_with_env(&args, Some(head_path), env, MAX_LISTING_BYTES)?;
    output
        .ensure_success()
        .context("git could not list the commits of a pull request")?;

    let mut commits = Vec::new();
    for line in output.stdout_str().lines() {
        // `rev-list --format` puts a `commit <id>` line before each of ours.
        let mut fields = line.split('\0');
        let (Some(id), Some(parents), Some(author), Some(committer)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        commits.push(Commit {
            id: id.to_owned(),
            parents: parents.split_whitespace().map(str::to_owned).collect(),
            emails: [author.to_lowercase(), committer.to_lowercase()],
        });
    }
    Ok(Some(History::new(commits)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A history out of `(commit, parents)`, every commit before its parents.
    /// Each one's author is `<commit>@example.test`.
    fn history(commits: &[(&str, &[&str])]) -> History {
        History::new(
            commits
                .iter()
                .map(|(id, parents)| Commit {
                    id: id.to_string(),
                    parents: parents.iter().map(|parent| parent.to_string()).collect(),
                    emails: [format!("{id}@example.test"), String::new()],
                })
                .collect(),
        )
    }

    /// The `id`th push, by the person of the same number.
    fn push(id: i64, ref_name: &str, new_sha: &str) -> branch_push::Model {
        branch_push::Model {
            id,
            repository_id: 1,
            ref_name: ref_name.to_string(),
            new_sha: new_sha.to_string(),
            pusher_id: Some(id),
            pusher_owner_id: None,
            agent_run_attempt_id: None,
            created_at: Default::default(),
        }
    }

    /// A pull request merged by `strategy`, as its row tells it.
    fn row(strategy: &str, base: &str, head: &str, result: &str) -> pull_request::Model {
        pull_request::Model {
            id: 1,
            repo_id: 1,
            number: 1,
            title: String::new(),
            body: None,
            state: "merged".to_string(),
            is_draft: false,
            auto_merge_enabled: false,
            auto_merge_strategy: None,
            auto_merge_enabled_by_id: None,
            auto_merge_enabled_at: None,
            author_id: 1,
            original_author: None,
            original_author_id: None,
            original_service: None,
            closing_issues: None,
            reviewer_id: None,
            head_branch: "work".to_string(),
            base_branch: "develop".to_string(),
            head_sha: Some(head.to_string()),
            merge_strategy: Some(strategy.to_string()),
            merge_commit_sha: Some(result.to_string()),
            base_sha: Some(base.to_string()),
            head_repo_id: None,
            head_is_external: false,
            ci_approved_sha: None,
            ci_approved_by: None,
            ci_approved_at: None,
            milestone_id: None,
            labels: None,
            created_at: Default::default(),
            updated_at: Default::default(),
            closed_at: None,
            merged_at: None,
        }
    }

    /// `direct` was pushed to the branch before the pull request of `a` and `b`
    /// was merged, and the pull request had taken it in already. Only a merge
    /// commit of the recorded base and head says what it brought.
    #[test]
    fn only_a_merge_of_the_recorded_base_and_head_says_what_it_brought() {
        let history = history(&[
            ("later", &["merge"]),
            ("merge", &["direct", "b"]),
            ("b", &["a", "direct"]),
            ("direct", &["main"]),
            ("a", &["main"]),
        ]);
        let brought = |pr: pull_request::Model| {
            let merge = history.merge_commit_of(&pr)?;
            let mut ids: Vec<_> = merge
                .brought
                .iter()
                .map(|&place| history.commits[place].id.as_str())
                .collect();
            ids.sort();
            Some(ids)
        };
        assert_eq!(
            brought(row("merge", "direct", "b", "merge")),
            Some(vec!["a", "b", "merge"])
        );
        for told_wrong in [
            row("merge", "main", "b", "merge"),
            row("merge", "direct", "a", "merge"),
            row("merge", "direct", "", "merge"),
            row("merge", "direct", "b", "elsewhere"),
            row("squash", "direct", "b", "merge"),
            row("rebase", "direct", "b", "merge"),
            row("squash", "merge", "b", "later"),
            row("rebase", "merge", "later", "later"),
        ] {
            assert_eq!(brought(told_wrong.clone()), None, "{told_wrong:?}");
        }
    }

    /// Pull requests that were merged into each other are gone through once, and
    /// nobody who made one of them is lost.
    #[test]
    fn whoever_made_a_part_made_the_whole() {
        let one = |opener: i64, parts: &[i64]| Merged {
            authors: ChangeAuthors {
                opener: Some(opener),
                pushers: HashSet::from([opener * 10]),
                ..Default::default()
            },
            parts: parts.to_vec(),
        };
        let merged = HashMap::from([
            (1, one(1, &[2, 3])),
            (2, one(2, &[1, 3])),
            (3, one(3, &[1, 2])),
            (4, one(4, &[])),
        ]);
        for id in 1..=3 {
            let authors = authors_of(&merged, &[id]);
            assert_eq!(authors.merged_openers, HashSet::from([1, 2, 3]));
            assert_eq!(authors.pushers, HashSet::from([10, 20, 30]));
        }
        assert_eq!(authors_of(&merged, &[4]).pushers, HashSet::from([40]));
        assert!(authors_of(&merged, &[]).pushers.is_empty());
    }

    /// Carol wrote two commits, bob pushed and opened them, alice squashed them,
    /// and only the merged pull request leads back to carol. She is an author up
    /// to the last commit and pull request that are read, and past either nobody
    /// is told from one; nor when the commits are gone, or when the pull request itself
    /// brings more than are read.
    #[tokio::test]
    async fn an_author_only_a_merged_pull_request_names_is_known_or_nobody_is() {
        use super::super::push_record::PushRecord;
        use rg_db::entities::deploy_key;
        use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

        let db = crate::test_support::migrated_memory_database().await;
        let root = tempfile::tempdir().unwrap();
        let mut people = Vec::new();
        for name in ["alice", "bob", "carol", "eve", "dave"] {
            let email = format!("{name}@example.test");
            people.push(
                user_ops::create_user(&db, name, &email, "", name)
                    .await
                    .unwrap(),
            );
        }
        let [alice, bob, carol, eve, dave] = people.try_into().unwrap();
        let now = chrono::Utc::now();
        let base = repo_ops::create(
            &db,
            repository::ActiveModel {
                owner_id: Set(alice.id),
                name: Set("app".into()),
                is_private: Set(false),
                default_branch: Set("main".into()),
                stars_count: Set(0),
                forks_count: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let bare = root.path().join("alice/app.git");
        std::fs::create_dir_all(&bare).unwrap();
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        git.run_or_bail(&["init", "--quiet", "--bare", bare.to_str().unwrap()], None)
            .unwrap();
        // Of no files, on top of `parent`.
        let commit = |message: &str, author: &user::Model, parent: Option<&str>| {
            let mut args = vec![
                "commit-tree",
                "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
                "-m",
                message,
            ];
            if let Some(parent) = parent {
                args.extend(["-p", parent]);
            }
            let env = [
                ("GIT_AUTHOR_NAME", author.username.as_str()),
                ("GIT_AUTHOR_EMAIL", author.email.as_str()),
                ("GIT_COMMITTER_NAME", author.username.as_str()),
                ("GIT_COMMITTER_EMAIL", author.email.as_str()),
            ];
            let made = git.run_with_env(&args, Some(&bare), &env).unwrap();
            made.ensure_success().unwrap();
            made.stdout_str().trim().to_owned()
        };
        let main = commit("main", &alice, None);
        let one = commit("one", &carol, Some(&main));
        let two = commit("two", &carol, Some(&one));
        let squash = commit("squash", &bob, Some(&main));
        git.run_or_bail(&["update-ref", "refs/heads/main", &main], Some(&bare))
            .unwrap();

        let insert = |mut pr: pull_request::Model, number: i64, author: &user::Model| {
            pr.repo_id = base.id;
            pr.number = number;
            pr.author_id = author.id;
            let mut pr = pr.into_active_model().reset_all();
            pr.id = sea_orm::NotSet;
            pr.insert(&db)
        };
        let merged = insert(row("squash", &main, &two, &squash), 1, &bob)
            .await
            .unwrap();
        let mut release = row("merge", &main, &squash, "");
        release.state = "open".into();
        release.base_branch = "main".into();
        release.merge_commit_sha = None;
        let release = insert(release, 2, &eve).await.unwrap();

        let made_within =
            |limits: Limits| ChangeAuthors::within(&db, root.path(), &base, &release, limits);
        let made_by = |pull_requests: usize, commits: usize| {
            made_within(Limits {
                own_commits: 1,
                pull_requests,
                commits,
            })
        };
        let authors = made_by(1, 2).await.unwrap().expect("all of it is read");
        assert_eq!(
            authors.part_of(&db, &carol).await.unwrap(),
            Some("is the author or committer of commits in it")
        );

        // Whoever added a deploy key answers for what is pushed with it, while that is
        // known.
        for added_by in [None, Some(alice.id)] {
            let key = deploy_key::ActiveModel {
                repo_id: Set(base.id),
                created_by_id: Set(added_by),
                title: Set("robot".into()),
                public_key: Set(format!("ssh-ed25519 {added_by:?}")),
                fingerprint: Set(format!("SHA256:{added_by:?}")),
                read_only: Set(false),
                created_at: Set(now),
                ..Default::default()
            };
            let key = key.insert(&db).await.unwrap();
            let push = PushRecord::load(&db, base.id, None, Some(key.id), None);
            let push = push.await.unwrap();
            push.write("refs/heads/develop", &squash).await.unwrap();

            let authors = made_by(1, 2).await.unwrap().expect("all of it is read");
            let part = added_by
                .map(|_| "owns the bot, or added the deploy key, that pushed commits in it");
            assert_eq!(authors.part_of(&db, &alice).await.unwrap(), part);
            assert_eq!(authors.part_of(&db, &dave).await.unwrap(), None);
        }

        for (pull_requests, commits) in [(0, 2), (1, 1)] {
            assert_eq!(
                made_by(pull_requests, commits).await.unwrap().err(),
                Some(Untold::TooMuch {
                    pull_requests,
                    commits
                })
            );
        }
        let own_commits = 0;
        assert_eq!(
            made_within(Limits {
                own_commits,
                ..LIMITS
            })
            .await
            .unwrap()
            .err(),
            Some(Untold::TooManyCommits(own_commits))
        );
        for gone in [Some("b".repeat(40)), None] {
            let mut merged = merged.clone().into_active_model();
            merged.head_sha = Set(gone);
            merged.update(&db).await.unwrap();
            assert_eq!(
                made_by(1, 2).await.unwrap().err(),
                Some(Untold::Unreadable(1))
            );
        }
    }

    /// One push brings many commits and is recorded by its last. That one being
    /// accepted later does not accept what came below it, whoever else has a
    /// push on record with it: that one may have failed.
    #[test]
    fn a_push_counts_for_every_commit_below_the_last_it_left() {
        let history = history(&[
            ("accepted", &["below"]),
            ("below", &["clean"]),
            ("clean", &["main"]),
        ]);
        let pushes = vec![
            push(1, "refs/heads/develop", "below"),
            push(2, "refs/heads/a", "accepted"),
            push(3, "refs/heads/b", "clean"),
            push(4, "refs/heads/c", "elsewhere"),
        ];
        let who: Vec<i64> = history
            .pushes_with_more_than(&[true, false, true], pushes)
            .iter()
            .map(|push| push.id)
            .collect();
        assert_eq!(who, [1, 2]);
        assert_eq!(
            history.emails_outside(&[true, false, true]),
            HashSet::from(["below@example.test".to_string()])
        );
    }
}
