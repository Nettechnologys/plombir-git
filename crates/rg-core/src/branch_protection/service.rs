//! Branch protection service — protected branches + required status checks.

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{DatabaseConnection, EntityTrait, Set};

use rg_db::entities::protected_branch::{self, Model as ProtectedBranch};
use rg_db::entities::{pull_request, repository};
use rg_db::ops::{commit_status_ops, pipeline_ops, pr_review_ops, protected_branch_ops};

use super::authorship::{ChangeAuthors, Untold};
use crate::check_name::canonical;

fn classify_grant_write_error(error: anyhow::Error) -> anyhow::Error {
    match rg_db::user_grants::invalid_principal_message(&error) {
        Some(message) => crate::error::invalid_request(message),
        None => error,
    }
}

/// The most approvals a rule may ask for. More than any review has, and far
/// below a number nobody could mean.
const MAX_REQUIRED_APPROVALS: i64 = 100;

/// Refuse a rule that would not hold back what it says it does (F25,
/// card_1b189c69b5ec).
///
/// - Zero approvals, or fewer, is a requirement everything meets.
/// - Approvals and status checks belong to a pull request. Without
///   `require_pr` a push straight to the branch needs neither, so the rule
///   would only slow down those who open one.
///
/// A rule with every requirement off stays: it is how a branch is kept from
/// being deleted or force-pushed and nothing else.
fn validate_rule(
    require_pr: bool,
    require_status_check: bool,
    require_approval: bool,
    required_approvals: Option<i64>,
) -> Result<()> {
    if let Some(required) = required_approvals {
        if !(1..=MAX_REQUIRED_APPROVALS).contains(&required) {
            return Err(crate::error::invalid_request(format!(
                "required_approvals must be between 1 and {MAX_REQUIRED_APPROVALS}, got \
                 {required}; to ask for none, turn require_approval off"
            )));
        }
    }
    for (on, name) in [
        (require_approval, "require_approval"),
        (require_status_check, "require_status_check"),
    ] {
        if on && !require_pr {
            return Err(crate::error::invalid_request(format!(
                "{name} needs require_pr: without it anyone who can push changes the branch \
                 directly and the rule is never asked"
            )));
        }
    }
    Ok(())
}

/// Whether a push straight to the branch goes around what `rule` asks for.
///
/// [`validate_rule`] refuses to save one like that; those saved before it did are
/// still there and hold back as little as ever (card_320ca4072be8).
pub fn direct_push_bypasses(rule: &rg_db::entities::protected_branch::Model) -> bool {
    !rule.require_pr && (rule.require_approval || rule.require_status_check)
}

/// The most repositories [`report_rules_a_direct_push_bypasses`] names.
const MAX_REPORTED_REPOSITORIES: usize = 50;

/// Name every repository with a rule that [`direct_push_bypasses`].
///
/// The first of two steps: the next release turns `require_pr` on in these rules.
/// Until then whoever administers them can do it, and name those who are to push
/// all the same. A startup that continues, whatever is found.
pub async fn report_rules_a_direct_push_bypasses(db: &DatabaseConnection) {
    match rules_a_direct_push_bypasses(db).await {
        Ok(repositories) if repositories.is_empty() => {}
        Ok(repositories) => {
            let named = repositories.len().min(MAX_REPORTED_REPOSITORIES);
            tracing::warn!(
                rules = repositories
                    .iter()
                    .map(|(_, branches)| branches.len())
                    .sum::<usize>(),
                repositories = repositories.len(),
                names = repositories[..named]
                    .iter()
                    .map(|(name, branches)| format!("{name} ({})", branches.join(", ")))
                    .collect::<Vec<_>>()
                    .join("; "),
                "these branch protection rules ask for approvals or status checks and not for a \
                 pull request, so a direct push goes around them; the next release will turn \
                 require_pr on in them. Turn it on now, and add those who are to go on pushing \
                 directly to allowed_push_users"
            );
        }
        // Silence here reads exactly like "none", which is the answer the
        // operator would act on.
        Err(error) => tracing::warn!(
            error = %format!("{error:#}"),
            "could not check whether a direct push goes around any branch protection rule"
        ),
    }
}

/// `owner/name` of each repository with such rules, and their branches. One
/// without an owner goes by its id.
async fn rules_a_direct_push_bypasses(
    db: &DatabaseConnection,
) -> Result<Vec<(String, Vec<String>)>> {
    let mut repositories: Vec<(i64, String, Vec<String>)> = Vec::new();
    for (rule, repo) in protected_branch_ops::list_without_pull_request(db).await? {
        match repositories.last_mut() {
            Some((id, _, branches)) if *id == repo.id => branches.push(rule.branch_name),
            _ => {
                let owner =
                    crate::repo::service::repository_namespace_name(db, repo.owner_id, repo.org_id);
                // One whose owner cannot be found is named all the same, and
                // does not keep the others from being named.
                let name = match owner.await {
                    Ok(owner) => format!("{owner}/{}", repo.name),
                    Err(error) => {
                        tracing::warn!(
                            repo_id = repo.id,
                            error = %format!("{error:#}"),
                            "could not find out whose repository this is"
                        );
                        format!("repository #{}/{}", repo.id, repo.name)
                    }
                };
                repositories.push((repo.id, name, vec![rule.branch_name]));
            }
        }
    }
    Ok(repositories
        .into_iter()
        .map(|(_, name, branches)| (name, branches))
        .collect())
}

/// The field of a rule a refused check name was given in.
const CHECK_FIELD: &str = "required_status_checks";

/// Create a branch protection rule for `by`, an administrator of the repository.
#[allow(clippy::too_many_arguments)]
pub async fn create_protection(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    branch_name: String,
    require_pr: bool,
    require_status_check: bool,
    required_status_checks: Option<Vec<String>>,
    require_approval: bool,
    required_approvals: Option<i64>,
    allow_force_push: bool,
    require_signed_commits: bool,
    allowed_push_user_ids: Option<Vec<i64>>,
) -> Result<ProtectedBranch> {
    rg_git::protocol::receive_pack::validate_branch_protection_pattern(&branch_name)
        .map_err(crate::error::invalid_request)?;
    validate_rule(
        require_pr,
        require_status_check,
        require_approval,
        required_approvals,
    )?;
    for name in required_status_checks.iter().flatten() {
        crate::check_name::validate(CHECK_FIELD, name)?;
    }

    // `Conflict`, not `InvalidRequest`: the branch name is well-formed and an
    // existing rule refuses it. The caller edits that rule or deletes it — the
    // request itself has nothing to fix. Same reading as `tag protection
    // pattern already exists`, its neighbour one route over, which already
    // answers 409.
    let already_protected =
        || crate::error::conflict(format!("branch '{branch_name}' is already protected"));

    // Check if protection already exists
    if protected_branch_ops::find_by_repo_and_branch(db, repo_id, &branch_name)
        .await?
        .is_some()
    {
        return Err(already_protected());
    }

    // Taken before `branch_name` moves into the model below, so the losing
    // insert can still name the branch it lost on.
    let duplicate = already_protected();
    let model = protected_branch::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        branch_name: Set(branch_name),
        require_pr: Set(require_pr),
        require_status_check: Set(require_status_check),
        // `?`, not `unwrap_or_default()`: the default is `""`, which is not
        // JSON, and the reader of this column now refuses a merge it cannot
        // parse. Writing a value that arms that refusal would trade an
        // impossible-in-practice serialization failure for a branch nobody can
        // merge into. Serializing a `Vec<String>` does not fail, so this only
        // ever changes what happens if that stops being true.
        required_status_checks: Set(required_status_checks
            .map(|v| serde_json::to_string(&v))
            .transpose()
            .context("serialize required_status_checks")?),
        require_approval: Set(require_approval),
        required_approvals: Set(required_approvals),
        allow_force_push: Set(allow_force_push),
        require_signed_commits: Set(require_signed_commits),
        // The common grant writer below fills this compatibility mirror and
        // the normalized FK rows in the same transaction.
        allowed_push_user_ids: Set(None),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
    };

    protected_branch_ops::create_with_push_grants(db, by, model, allowed_push_user_ids)
        .await
        .map_err(|error| {
            if rg_db::is_unique_violation_anyhow(&error) {
                duplicate
            } else {
                classify_grant_write_error(error)
            }
        })
}

/// List all branch protection rules for a repo.
pub async fn list_protections(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Vec<ProtectedBranch>> {
    protected_branch_ops::list_by_repo(db, repo_id).await
}

/// Get a branch protection rule by ID.
///
/// Deliberately **not** `pub`: a protection id is an instance-wide primary key,
/// so a caller outside this module holding one has no way to know which
/// repository it belongs to. The three unscoped primitives here exist only to
/// be wrapped by their `*_for_repo` siblings below, which re-anchor the id to
/// the repository the caller was actually authorized against. Making the
/// distinction a matter of module visibility rather than of naming discipline
/// means the wrong one is not merely discouraged from another crate — it is
/// invisible there.
async fn get_protection(db: &DatabaseConnection, protection_id: i64) -> Result<ProtectedBranch> {
    protected_branch_ops::find_by_id(db, protection_id)
        .await?
        .ok_or_else(|| crate::error::not_found("protection rule"))
}

/// Get a branch protection rule by ID, scoped to a repository route.
pub async fn get_protection_for_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    protection_id: i64,
) -> Result<ProtectedBranch> {
    let protection = get_protection(db, protection_id).await?;
    if protection.repo_id != repo_id {
        return Err(crate::error::not_found("protection rule"));
    }
    Ok(protection)
}

/// Testable boundary after the repository-scoped read and before the
/// conditional rule/grant transaction.
#[allow(clippy::too_many_arguments)]
async fn update_protection_after_read<F, Fut>(
    db: &DatabaseConnection,
    by: Option<i64>,
    mut protection: ProtectedBranch,
    require_pr: Option<bool>,
    require_status_check: Option<bool>,
    required_status_checks: Option<Vec<String>>,
    require_approval: Option<bool>,
    required_approvals: Option<i64>,
    allow_force_push: Option<bool>,
    require_signed_commits: Option<bool>,
    allowed_push_user_ids: Option<Vec<i64>>,
    after_read: F,
) -> Result<ProtectedBranch>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    after_read().await?;

    if let Some(v) = require_pr {
        protection.require_pr = v;
    }
    if let Some(v) = require_status_check {
        protection.require_status_check = v;
    }
    if let Some(v) = required_status_checks {
        // The settings page sends the whole rule. A name saved before names were
        // checked stays, so that the rest of the rule can be changed.
        let stored = protection.required_status_checks.as_deref();
        let stored: Vec<String> = stored
            .and_then(|names| serde_json::from_str(names).ok())
            .unwrap_or_default();
        for name in v.iter().filter(|name| !stored.contains(name)) {
            crate::check_name::validate(CHECK_FIELD, name)?;
        }
        // Same reasoning as the create path: `""` is not a list of no checks,
        // it is a value the merge gate cannot read.
        protection.required_status_checks =
            Some(serde_json::to_string(&v).context("serialize required_status_checks")?);
    }
    if let Some(v) = require_approval {
        protection.require_approval = v;
    }
    if let Some(v) = required_approvals {
        protection.required_approvals = Some(v);
    }
    if let Some(v) = allow_force_push {
        protection.allow_force_push = v;
    }
    if let Some(v) = require_signed_commits {
        protection.require_signed_commits = v;
    }
    protection.updated_at = Utc::now();

    match protected_branch_ops::update_with_push_grants(db, by, protection, allowed_push_user_ids)
        .await
        .map_err(classify_grant_write_error)?
    {
        Some(updated) => Ok(updated),
        None => Err(crate::error::not_found("protection rule")),
    }
}

/// Update a branch protection rule, scoped to a repository route.
#[allow(clippy::too_many_arguments)]
pub async fn update_protection_for_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    protection_id: i64,
    by: Option<i64>,
    require_pr: Option<bool>,
    require_status_check: Option<bool>,
    required_status_checks: Option<Vec<String>>,
    require_approval: Option<bool>,
    required_approvals: Option<i64>,
    allow_force_push: Option<bool>,
    require_signed_commits: Option<bool>,
    allowed_push_user_ids: Option<Vec<i64>>,
) -> Result<ProtectedBranch> {
    let protection = get_protection_for_repo(db, repo_id, protection_id).await?;
    // The rule this leaves behind, not the fields it names: turning
    // `require_pr` off is what empties the approvals an earlier call asked for.
    // A stored count is only looked at when it would be used, so a rule saved
    // before counts were checked can still have its other fields changed.
    let require_approval_after = require_approval.unwrap_or(protection.require_approval);
    validate_rule(
        require_pr.unwrap_or(protection.require_pr),
        require_status_check.unwrap_or(protection.require_status_check),
        require_approval_after,
        required_approvals.or(protection
            .required_approvals
            .filter(|_| require_approval_after)),
    )?;
    update_protection_after_read(
        db,
        by,
        protection,
        require_pr,
        require_status_check,
        required_status_checks,
        require_approval,
        required_approvals,
        allow_force_push,
        require_signed_commits,
        allowed_push_user_ids,
        || async { Ok(()) },
    )
    .await
}

/// Delete a branch protection rule. Unscoped — see [`get_protection`].
///
/// The caller's scope check and this `DELETE` are two statements, so a
/// concurrent delete can empty the row out from under it; zero rows reports
/// `not_found` rather than confirming a deletion this call did not perform.
async fn delete_protection(
    db: &DatabaseConnection,
    by: Option<i64>,
    protection_id: i64,
) -> Result<()> {
    if protected_branch_ops::delete_by_id(db, by, protection_id).await? {
        Ok(())
    } else {
        Err(crate::error::not_found("branch protection rule"))
    }
}

/// Delete a branch protection rule, scoped to a repository route.
pub async fn delete_protection_for_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    protection_id: i64,
    by: Option<i64>,
) -> Result<()> {
    get_protection_for_repo(db, repo_id, protection_id).await?;
    delete_protection(db, by, protection_id).await
}

// `check_push_allowed` used to live here: a second, drifted copy of the push
// gate with no caller anywhere in the tree. The push path is
// `push_rules::branch_protection_rejected_refs`, called from `git_http.rs`, and
// it is the only one — deleted rather than kept "for later", because "for later"
// is exactly the mechanism by which a second dialect of a gate comes back
// (card_ab36709fa0c7, card_1d07a85117ac).

/// What a merge gate decided, together with the commit it decided it on.
///
/// A bare `Ok(())` sends the caller looking for the head by itself, and the
/// nearest column — `pr.head_sha` — is the very row this gate read, so the
/// caller cannot tell "the commit the rules were counted for" from "whatever
/// the row says now". They are the same value only until the post-push hook
/// that moves the row lands, and the whole defect this type closes lives in
/// that gap (card_9ff26bb95dc9, card_758aa42d9d22).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeVerdict {
    /// The head commit the protection rules were evaluated against, when a rule
    /// actually read one. `None` when nothing judged a head at all — an
    /// unprotected branch, or a rule set requiring neither approvals nor status
    /// checks — and there is then no commit for the merge to be pinned to.
    pub judged_head_sha: Option<String>,
}

/// The current approvals of a pull request, split into those a required
/// approval count may rest on and those it may not.
#[derive(Default)]
struct ApprovalTally {
    counted: i64,
    /// Each approval that does not count: who gave it and why it does not.
    set_aside: Vec<String>,
    /// Set when nobody can be told from an author, and so none is counted.
    untold: Option<Untold>,
}

/// Count the approvals branch protection accepts for the pull request's head.
///
/// "Requires N approvals" means N people other than those who made the change
/// looked at it and had the standing to say yes. Three kinds of approval are
/// recorded but cannot carry that meaning (card_25220b69c295):
///
/// - **A bot's.** An agent's verdict is not a review by a person, and one
///   owner's two bots could otherwise approve each other's pull requests and
///   meet any requirement with nobody looking. A bot may still post an
///   `approve` — it reads as advice — it just never counts.
/// - **The authors' side.** Not only whoever opened the pull request, but
///   everybody whose commits it brings, the owner of a bot that is one of them
///   and whoever started an agent run that is: see [`ChangeAuthors`].
/// - **A non-writer's.** Reviewing takes only read access, which on a public
///   repository is every account on the instance — a second account of the
///   author's included. An approval counts only from someone who could have
///   pushed the change themselves, and is checked now, not when it was given,
///   so a collaborator removed since stops counting.
async fn tally_approvals(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo: &repository::Model,
    pr: &pull_request::Model,
) -> Result<ApprovalTally> {
    let approvers = pr_review_ops::current_approvers(db, pr.id, pr.head_sha.as_deref()).await?;
    let mut tally = ApprovalTally::default();
    if approvers.is_empty() {
        return Ok(tally);
    }
    let authors = match ChangeAuthors::of(db, repo_root, repo, pr).await? {
        Ok(authors) => authors,
        Err(untold) => {
            tally.untold = Some(untold);
            return Ok(tally);
        }
    };
    for approver in approvers {
        let why_not = if approver.is_bot() {
            Some("is a bot")
        } else if let Some(part) = authors.part_of(db, &approver).await? {
            Some(part)
        } else if !crate::repo::service::can_write_repo(db, repo, Some(approver.id)).await? {
            Some("has no write access")
        } else {
            None
        };
        match why_not {
            Some(why) => tally.set_aside.push(format!("{} {why}", approver.username)),
            None => tally.counted += 1,
        }
    }
    Ok(tally)
}

/// The people whose request for changes stands and who could have approved
/// instead: a bot's or a reader's approval would not have counted, so neither
/// holds the merge up.
async fn standing_change_requests(
    db: &DatabaseConnection,
    repo: &repository::Model,
    pr: &pull_request::Model,
) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for reviewer in pr_review_ops::current_change_requesters(db, pr.id).await? {
        if !reviewer.is_bot()
            && crate::repo::service::can_write_repo(db, repo, Some(reviewer.id)).await?
        {
            names.push(reviewer.username);
        }
    }
    Ok(names)
}

/// Check if a PR merge is allowed under branch protection rules.
///
/// The `Ok` half carries [`MergeVerdict::judged_head_sha`]: approvals are
/// counted for one commit (`pr_review_ops::current_approvers`) and status
/// checks are looked up for one commit (`status_check_pipelines`), so the
/// answer "this merge
/// is allowed" is only ever true *of that commit*. Merging anything else —
/// including the branch tip, which is where `refs/heads/<head>` has moved on to
/// while the row lagged — would be a merge nothing here approved.
///
/// `repo_root` is where the repositories are: whose approvals count depends on
/// the commits the pull request brings.
pub async fn check_merge_allowed(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
    target_branch: &str,
    pr_id: i64,
) -> Result<MergeVerdict> {
    // Every merge path asks this — the REST merge, auto-merge, the merge queue
    // — and a merge into a pull mirror lasts only until its next pass
    // (card_97a2c0209056). A `409`, and the queue shows it as what it waits on.
    crate::mirror::write_guard::refuse_mirrored_write(db, repo_id).await?;
    let mut check = MergeCheck {
        db,
        repo_root,
        repo_id,
        target_branch,
        pr_id,
        pr: pull_request::Entity::find_by_id(pr_id)
            .one(db)
            .await
            .context("db: load the pull request to check its merge")?,
        approvals: None,
        verdict: MergeVerdict::default(),
    };
    let target_ref = format!("refs/heads/{target_branch}");
    // Push checks every matching rule, including glob rules. Merge must do the
    // same: choosing just the exact row (or one of several matching globs)
    // would let a less restrictive rule mask another rule's requirements.
    for protection in protected_branch_ops::list_by_repo(db, repo_id).await? {
        let rule_ref = format!("refs/heads/{}", protection.branch_name);
        if !rg_git::protocol::receive_pack::ref_matches_rejection_pattern(&target_ref, &rule_ref) {
            continue;
        }
        check_matching_merge_rule(&mut check, &protection).await?;
    }

    Ok(check.verdict)
}

/// One merge under check, for every rule that matches its branch.
///
/// The pull request is read once. A rule that read it again could find another
/// head, and the verdict would name a commit nobody's approval or CI was asked
/// about.
struct MergeCheck<'a> {
    db: &'a DatabaseConnection,
    repo_root: &'a std::path::Path,
    repo_id: i64,
    target_branch: &'a str,
    pr_id: i64,
    pr: Option<pull_request::Model>,
    /// The approvals of its head, once a rule has asked for them. They are the
    /// same for every rule, and telling whose change it is reads its history.
    approvals: Option<ApprovalTally>,
    verdict: MergeVerdict,
}

async fn check_matching_merge_rule(
    check: &mut MergeCheck<'_>,
    protection: &ProtectedBranch,
) -> Result<()> {
    let &mut MergeCheck {
        db,
        repo_root,
        repo_id,
        target_branch,
        pr_id,
        ref pr,
        ref mut approvals,
        ref mut verdict,
    } = check;
    if protection.require_signed_commits {
        return Err(crate::error::forbidden(format!(
            "branch '{}' requires cryptographically signed commits; server-side PR merge commits are not signed, so create and push a signed commit with an allowed identity",
            target_branch
        )));
    }

    // Check required approvals
    if protection.require_approval {
        // A rule stored before `validate_rule` may ask for zero, which let the
        // author merge alone while the settings page said "1 approval(s)".
        let required = protection.required_approvals.unwrap_or(1).max(1);
        let pr = pr
            .as_ref()
            .ok_or_else(|| crate::error::not_found("pull request"))?;
        let repo = repository::Entity::find_by_id(repo_id)
            .one(db)
            .await
            .context("db: load repository for approval count")?
            .ok_or_else(|| crate::error::not_found("repository"))?;
        let tally = match approvals.take() {
            Some(tally) => tally,
            None => tally_approvals(db, repo_root, &repo, pr).await?,
        };
        let tally = approvals.insert(tally);
        let change_requests = standing_change_requests(db, &repo, pr).await?;
        // The approvals just counted are the ones recorded against this head;
        // an approval given for another commit is not one of them. That makes
        // the head part of the verdict, not a detail of how it was reached.
        verdict.judged_head_sha = pr.head_sha.clone().filter(|sha| !sha.is_empty());
        if tally.counted < required {
            let mut message = format!(
                "merging into protected branch '{}' requires at least {} approval(s), got {}",
                target_branch, required, tally.counted
            );
            // The reviewer sees an approval on the pull request and a merge
            // refused for want of one; say why the two disagree.
            if let Some(untold) = &tally.untold {
                message.push_str(&format!(
                    ": no approval counts while it cannot be told who made the change, because \
                     {untold}; release it in smaller parts, or have an administrator of the \
                     repository turn require_approval off for this merge"
                ));
            }
            if !tally.set_aside.is_empty() {
                message.push_str(&format!(
                    " ({} more approval(s) do not count: {}; an approval counts only from a \
                     person with write access who took no part in the change)",
                    tally.set_aside.len(),
                    tally.set_aside.join(", ")
                ));
            }
            return Err(crate::error::forbidden(message));
        }
        // Enough approvals do not outvote somebody who asked for changes.
        if !change_requests.is_empty() {
            return Err(crate::error::forbidden(format!(
                "merging into protected branch '{target_branch}' is held: {} requested changes; \
                 it stays so until each of them approves the pull request, or somebody with \
                 write access dismisses their review",
                change_requests.join(", ")
            )));
        }
    }

    // Check required status checks
    if protection.require_status_check {
        // The flag is the gate; the name list only narrows it. Both halves of
        // that sentence were once conditions on running the gate at all.
        //
        // A stored list that does not decode is a broken row, not "no checks
        // are required". This whole block used to sit inside an `if let
        // Ok(...)`, so a column that failed to parse skipped *everything*
        // below it — the head-sha lookup, the pipeline lookup, the job
        // comparison — and `check_merge_allowed` returned `Ok(())`. The rule
        // stayed `true` in the database and lit up in the UI while every merge
        // into the protected branch went through with no CI checked at all.
        //
        // The push path (`push_rules::branch_protection_rejected_refs`) fails
        // *closed* on the same shape of data — an unreadable allow-list
        // refuses the push — and that is the whole difference: a broken row
        // there costs someone an unexplained 403, here it costs the branch its
        // protection. `?` makes an unreadable rule a server error, and a merge
        // that cannot be checked does not happen.
        //
        // An *absent* list (`NULL`) used to skip the block for the same
        // structural reason — one `if let Some(..)` out — and that one the
        // product itself hands to the operator: the settings form sends
        // `required_status_checks` only when the names field is non-empty
        // (`web/src/routes/[owner]/[repo]/settings/branches/+page.svelte`,
        // `parseStringList` returns `undefined` for a blank field), so ticking
        // "require status checks" and naming nothing — the most natural way to
        // say "I want a green CI" — minted a rule shown as enabled that gated
        // nothing. Note that the same intent stored as `[]` already gated
        // correctly: it decodes to an empty vec and falls through to the
        // pipeline lookup. `NULL` and `[]` are the same operator instruction
        // and now have the same effect — the flag alone requires a pipeline on
        // the head commit that finished `success`, and the names, when given,
        // additionally pin which jobs must be among the ones that passed.
        //
        // A named check may also be reported from outside, as a commit status:
        // a CI that is not this server's has no pipeline here.
        let required_checks = required_check_names(protection)?;

        let (pr, head_sha) = match pr.as_ref() {
            Some(pr) => match pr.head_sha.clone() {
                Some(sha) if !sha.is_empty() => (pr, sha),
                _ => {
                    return Err(crate::error::forbidden(format!(
                        "branch '{}' requires status checks but no CI pipeline found for PR {}",
                        target_branch, pr_id
                    )));
                }
            },
            None => {
                return Err(crate::error::forbidden(format!(
                    "branch '{}' requires status checks but no CI pipeline found for PR {}",
                    target_branch, pr_id
                )));
            }
        };

        // Same as the approval count above: the pipeline is looked up *for this
        // commit*, so the verdict is about it and about nothing else.
        verdict.judged_head_sha = Some(head_sha.clone());

        // The reports on the names the rule asks for, made to this repository
        // about this commit. A report made to a fork is the fork's word. Of two
        // names that read the same (`check_name::canonical`) both must be green.
        let mut reported = std::collections::HashMap::<String, bool>::new();
        if !required_checks.is_empty() {
            let asked: std::collections::HashSet<String> =
                required_checks.iter().map(|name| canonical(name)).collect();
            for status in commit_status_ops::list_by_sha(db, repo_id, &head_sha).await? {
                let name = canonical(&status.context);
                if asked.contains(&name) {
                    *reported.entry(name).or_insert(true) &= status.state == "success";
                }
            }
        }

        let candidates = status_check_pipelines(db, repo_id, pr, &head_sha).await?;
        let run = candidates.verdict();
        if run.is_none() && reported.is_empty() {
            return Err(crate::error::forbidden(format!(
                "branch '{}' requires status checks to pass, but no CI pipeline has run for commit {}",
                target_branch,
                &head_sha[..8.min(head_sha.len())]
            )));
        }
        // A pipeline every job of which was skipped has checked nothing. The names say
        // of themselves whether they passed; without any it is the whole answer. An
        // older server stored it as a `success`.
        let skipped = match run {
            Some(p) if p.status == "skipped" => true,
            Some(p) if p.status == "success" => {
                pipeline_ops::every_job_was_skipped(db, p.id).await?
            }
            _ => false,
        };
        if let Some(p) = run.filter(|_| skipped && required_checks.is_empty()) {
            return Err(crate::error::forbidden(format!(
                "branch '{}' requires status checks to pass, but every job of pipeline #{} was \
                 skipped, so nothing has checked commit {}; let at least one job run for this \
                 pull request, or have an administrator of the repository name the checks \
                 the rule requires",
                target_branch,
                p.id,
                &head_sha[..8.min(head_sha.len())]
            )));
        }
        if let Some(p) = run.filter(|p| !skipped && p.status != "success") {
            return Err(crate::error::forbidden(format!(
                "branch '{}' requires all status checks to pass, but pipeline #{} is {}",
                target_branch, p.id, p.status
            )));
        }

        let mut jobs = match run {
            Some(p) => job_results(db, p.id).await?,
            None => Default::default(),
        };
        // A required check the pull request's run did not *run* — it has no such
        // job, or skipped it — may be one for the push of the branch: of an
        // `on: push` workflow, or with an `if:` that asks for one. That job's
        // verdict is the branch's own latest run at this very commit. One the pull
        // request's run did run is judged there and nowhere else.
        if let Some(branch_run) = candidates.branch_run_beside_pull_request() {
            let not_run =
                |result: Option<&JobResult>| matches!(result, None | Some(JobResult::Skipped));
            if required_checks
                .iter()
                .any(|name| not_run(jobs.get(&canonical(name))))
            {
                for (name, result) in job_results(db, branch_run.id).await? {
                    if not_run(jobs.get(&name)) {
                        jobs.insert(name, result);
                    }
                }
            }
        }

        // A job and a report of one name must both have passed: a report does
        // not stand in for a job this server ran, nor the other way round. So
        // GitHub reads a check and a commit status of one name.
        let missing: Vec<_> = required_checks
            .iter()
            .filter(|name| {
                let name = canonical(name);
                match (jobs.get(&name), reported.get(&name)) {
                    (None, None) => true,
                    (job, report) => {
                        job.is_some_and(|job| *job != JobResult::Passed) || report == Some(&false)
                    }
                }
            })
            .collect();

        if !missing.is_empty() {
            return Err(crate::error::forbidden(format!(
                "branch '{}' requires status checks {:?} to pass, but {:?} are missing or failed",
                target_branch, required_checks, missing
            )));
        }

        tracing::info!(
            branch = %target_branch,
            pipeline_id = ?run.map(|p| p.id),
            checks = ?required_checks,
            "Branch protection: all status checks passed"
        );
    }
    Ok(())
}

// ── Helpers ───────────────────────────────────────────────────────────

/// The checks `rule` names. A list that does not decode is an error, never "no
/// names".
pub(crate) fn required_check_names(rule: &ProtectedBranch) -> Result<Vec<String>> {
    let Some(names) = &rule.required_status_checks else {
        return Ok(Vec::new());
    };
    serde_json::from_str(names).with_context(|| {
        format!(
            "stored required_status_checks of protected branch '{}' \
             is not a JSON array of check names",
            rule.branch_name
        )
    })
}

/// What a required check reads of the jobs of one name in a pipeline. Of several,
/// the greatest counts: one that passed is enough, and one that ran is no longer
/// skipped.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum JobResult {
    Skipped,
    /// It ran and did not pass, or has not ended.
    NotPassed,
    Passed,
}

/// The [`JobResult`] of each name in the pipeline, as [`canonical`] writes it.
async fn job_results(
    db: &DatabaseConnection,
    pipeline_id: i64,
) -> Result<std::collections::HashMap<String, JobResult>> {
    let mut results = std::collections::HashMap::new();
    for (name, status) in pipeline_ops::job_names_and_statuses(db, pipeline_id).await? {
        let result = match status.as_str() {
            "success" => JobResult::Passed,
            "skipped" => JobResult::Skipped,
            _ => JobResult::NotPassed,
        };
        let known = results.entry(canonical(&name)).or_insert(result);
        *known = result.max(*known);
    }
    Ok(results)
}

/// The pipelines a pull request's status checks are judged by.
struct StatusCheckPipelines {
    /// The latest run of the pull request itself (`refs/pull/<n>/head`).
    pull_request: Option<rg_db::entities::pipeline::Model>,
    /// The latest run on the head commit that no pull request produced — the
    /// push of the branch, a manual run. One of the pull request's own branch goes
    /// before those of other refs at the commit.
    branch: Option<rg_db::entities::pipeline::Model>,
}

impl StatusCheckPipelines {
    /// The run whose status is the verdict: the pull request's own when it has
    /// one, the branch's otherwise — a repository with only `on: push`
    /// workflows gates its pull requests on those.
    ///
    /// Not simply the latest run on the commit: a push to the pull request's
    /// branch publishes its own pipeline *after* the pull request's, so the
    /// latest was routinely a run of another event — once, a red diagnostic
    /// for "no workflow is triggered by push" — and it refused a green pull
    /// request (card_1d3af3ad4f55).
    fn verdict(&self) -> Option<&rg_db::entities::pipeline::Model> {
        self.pull_request.as_ref().or(self.branch.as_ref())
    }

    /// The branch's run when the verdict is the pull request's — the place a
    /// required check that only a push runs is found.
    fn branch_run_beside_pull_request(&self) -> Option<&rg_db::entities::pipeline::Model> {
        self.pull_request.as_ref().and(self.branch.as_ref())
    }
}

async fn status_check_pipelines(
    db: &DatabaseConnection,
    repo_id: i64,
    pr: &pull_request::Model,
    head_sha: &str,
) -> Result<StatusCheckPipelines> {
    let pull_request_ref = crate::pull_request::ci::pull_request_ref(pr);
    let pull_request = pipeline_ops::find_latest_by_repo_and_commit(
        db,
        repo_id,
        head_sha,
        pipeline_ops::PipelineSelector::OnRef(&pull_request_ref),
    )
    .await
    .context("db: find the pull request's pipeline for status check")?;
    // The branch of a fork is another one than that of its name here.
    let own_ref = format!("refs/heads/{}", pr.head_branch);
    let own = pr
        .head_repo_id
        .is_none()
        .then_some(pipeline_ops::PipelineSelector::OnRef(&own_ref));
    let any =
        pipeline_ops::PipelineSelector::NotTriggeredBy(crate::pull_request::ci::PULL_REQUEST_EVENT);
    let mut branch = None;
    for selector in own.into_iter().chain([any]) {
        branch = pipeline_ops::find_latest_by_repo_and_commit(db, repo_id, head_sha, selector)
            .await
            .context("db: find the branch pipeline for status check")?;
        if branch.is_some() {
            break;
        }
    }
    Ok(StatusCheckPipelines {
        pull_request,
        branch,
    })
}

#[cfg(test)]
mod update_delete_tests {
    use super::*;
    use sea_orm::{ColumnTrait, EntityTrait, NotSet, PaginatorTrait, QueryFilter, Set};

    async fn fixture() -> (tempfile::TempDir, DatabaseConnection, ProtectedBranch, i64) {
        let directory = tempfile::tempdir().expect("tempdir");
        let db = rg_db::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                directory.path().join("protected-branch-race.db").display()
            ),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .expect("connect sqlite");
        rg_db::run_migrations(&db).await.expect("run migrations");

        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "protected-branch-race-owner",
            "protected-branch-race-owner@example.invalid",
            "",
            "Branch Owner",
        )
        .await
        .expect("create owner");
        let replacement = rg_db::ops::user_ops::create_user(
            &db,
            "protected-branch-race-replacement",
            "protected-branch-race-replacement@example.invalid",
            "",
            "Replacement Pusher",
        )
        .await
        .expect("create replacement pusher");
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner.id),
                name: Set("protected-branch-race-repo".to_string()),
                description: Set(None),
                is_private: Set(false),
                default_branch: Set("main".to_string()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .expect("create repository");
        let protection = protected_branch_ops::create_with_push_grants(
            &db,
            None,
            protected_branch::ActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                branch_name: Set("main".to_string()),
                require_pr: Set(true),
                require_status_check: Set(false),
                required_status_checks: Set(None),
                require_approval: Set(false),
                required_approvals: Set(None),
                allow_force_push: Set(false),
                require_signed_commits: Set(false),
                allowed_push_user_ids: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
            Some(vec![owner.id]),
        )
        .await
        .expect("create protected branch");

        (directory, db, protection, replacement.id)
    }

    #[tokio::test]
    async fn delete_after_the_scoped_read_is_typed_not_found_and_replaces_no_grants() {
        let (_directory, db, protection, replacement_id) = fixture().await;
        let protection_id = protection.id;

        let error = update_protection_after_read(
            &db,
            None,
            protection,
            Some(false),
            None,
            None,
            None,
            None,
            None,
            Some(true),
            Some(vec![replacement_id]),
            || async {
                assert!(
                    protected_branch_ops::delete_by_id(&db, None, protection_id).await?,
                    "the injected DELETE must remove the protected branch"
                );
                Ok(())
            },
        )
        .await
        .expect_err("a DELETE that wins after the scoped read must abort the PATCH");

        let not_found = error
            .downcast_ref::<crate::error::NotFound>()
            .expect("the losing PATCH must stay classifiable as HTTP 404");
        assert_eq!(not_found.resource, "protection rule");
        assert!(
            protected_branch_ops::find_by_id(&db, protection_id)
                .await
                .expect("look for a resurrected protection")
                .is_none(),
            "the losing PATCH must not recreate the deleted protection"
        );
        assert_eq!(
            rg_db::entities::protected_branch_push_grant::Entity::find()
                .filter(
                    rg_db::entities::protected_branch_push_grant::Column::ProtectedBranchId
                        .eq(protection_id),
                )
                .count(&db)
                .await
                .expect("count grants left for the deleted protection"),
            0,
            "neither the old nor requested grant set may survive the DELETE"
        );
    }

    /// card_320ca4072be8: such a rule can only come from an earlier version, and
    /// the server names it at its start.
    #[tokio::test]
    async fn a_rule_that_a_direct_push_goes_around_is_named() {
        let (_directory, db, rule, _) = fixture().await;
        assert!(!direct_push_bypasses(&rule));
        assert_eq!(rules_a_direct_push_bypasses(&db).await.unwrap(), []);

        let mut found = Vec::new();
        for (pr, approval, checks) in [
            (false, false, false),
            (false, true, false),
            (false, false, true),
            (true, true, true),
        ] {
            let old = protected_branch::ActiveModel {
                id: Set(rule.id),
                require_pr: Set(pr),
                require_approval: Set(approval),
                require_status_check: Set(checks),
                ..Default::default()
            };
            let old = sea_orm::ActiveModelTrait::update(old, &db).await.unwrap();
            let named = rules_a_direct_push_bypasses(&db).await.unwrap();
            assert_eq!(!named.is_empty(), direct_push_bypasses(&old));
            found.extend(named);
        }
        let [(name, branches), again] = &found[..] else {
            panic!("{found:?}")
        };
        assert!(
            name.ends_with("/protected-branch-race-repo") && !name.starts_with('/'),
            "{name}"
        );
        assert_eq!(*branches, ["main"]);
        assert_eq!(again, &found[0]);
    }

    /// A repository whose owner is gone does not keep the others from being named.
    #[tokio::test]
    async fn a_rule_of_a_repository_without_an_owner_hides_no_other() {
        let (_directory, db, rule, _) = fixture().await;
        let repo = rg_db::ops::repo_ops::find_by_id(&db, rule.repo_id)
            .await
            .unwrap()
            .unwrap();
        let mut second: rg_db::entities::repository::ActiveModel = repo.clone().into();
        second.id = sea_orm::NotSet;
        second.name = Set("second".to_string());
        let second = sea_orm::ActiveModelTrait::insert(second, &db)
            .await
            .unwrap();
        let mut old: protected_branch::ActiveModel = rule.clone().into();
        old.require_pr = Set(false);
        old.require_approval = Set(true);
        let mut another = old.clone();
        another.id = sea_orm::NotSet;
        another.repo_id = Set(second.id);
        sea_orm::ActiveModelTrait::insert(another, &db)
            .await
            .unwrap();
        sea_orm::ActiveModelTrait::update(old, &db).await.unwrap();
        sea_orm::ConnectionTrait::execute_unprepared(
            &db,
            &format!(
                "PRAGMA foreign_keys = OFF; \
                 UPDATE repositories SET owner_id = 987654 WHERE id = {}; \
                 PRAGMA foreign_keys = ON;",
                repo.id
            ),
        )
        .await
        .unwrap();

        let named = rules_a_direct_push_bypasses(&db).await.unwrap();
        let [(orphan, _), (other, _)] = &named[..] else {
            panic!("{named:?}")
        };
        assert_eq!(*orphan, format!("repository #{}/{}", repo.id, repo.name));
        assert!(other.ends_with("/second"), "{other}");
    }

    #[tokio::test]
    async fn a_successful_patch_commits_the_rule_and_both_grant_representations() {
        let (_directory, db, protection, replacement_id) = fixture().await;

        let updated = update_protection_after_read(
            &db,
            None,
            protection,
            Some(false),
            Some(true),
            Some(vec!["ci".to_string()]),
            Some(true),
            Some(2),
            Some(true),
            Some(true),
            Some(vec![replacement_id]),
            || async { Ok(()) },
        )
        .await
        .expect("update protected branch and grants");

        assert!(!updated.require_pr);
        assert!(updated.require_status_check);
        assert!(updated.require_approval);
        assert_eq!(updated.required_approvals, Some(2));
        assert!(updated.allow_force_push);
        assert!(updated.require_signed_commits);
        assert_eq!(
            rg_db::user_grants::load_verified(
                &db,
                rg_db::user_grants::Target::ProtectedBranch(updated.id),
                updated.allowed_push_user_ids.as_deref(),
            )
            .await
            .expect("load and cross-check both branch grant representations"),
            vec![replacement_id]
        );
    }
}
