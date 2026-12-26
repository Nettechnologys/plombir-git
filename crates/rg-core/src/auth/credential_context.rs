//! What the credential behind the current request is allowed to do beyond its
//! account's own rights — the narrowing a Personal Access Token carries.
//!
//! An account's permissions are answered by the repository and branch gates.
//! A token can be narrower than its account: confined to a few repositories,
//! to a few MCP tools, or kept off protected branches (card_60a80311d512). The
//! first two are decided at the HTTP edge, where the route and the tool are
//! known. The third is not: a protected branch is moved by a merge, by a
//! server-side commit from the contents editor or a review suggestion, by the
//! merge queue — all of them deep in this crate, behind signatures that know
//! the acting *account* and nothing about the credential it presented.
//!
//! So the HTTP layer that resolved the token publishes what it allows here, for
//! the duration of the request, and [`refuse_protected_write`] is asked where a
//! write is *initiated* by the caller: [`crate::branch_protection::server_side::
//! ServerSideCommitPolicy::load`], which every server-side commit (contents
//! editor, review suggestions) passes through, and the REST routes that merge
//! or schedule a merge (merge, auto-merge, the merge queue). Not in
//! `check_merge_allowed`: that check also runs for merges the server performs on
//! other people's behalf inside the same request — the auto-merge an approval
//! completes, a queue pass — and a narrowing meant for this caller must not
//! fail those. Work detached from the request (a spawned task) runs outside the
//! scope and sees no narrowing at all, which is why the routes that *schedule*
//! a later merge refuse a narrowed token up front.
//!
//! A token issued for an agent run carries one more narrowing of the same
//! kind: the refs it may write at all (ADR-0001 D3). [`refuse_ref_outside_write_scope`]
//! asks it where the server moves a ref or makes a commit for the caller, and
//! [`refuse_write_scoped_merge`] refuses such a token every merge; receive-pack
//! holds a push to the same rule.
//!
//! The same context is what [`crate::audit::record`] stamps on every audit row
//! written during the request, so a mutation an agent made says which token —
//! and which MCP tool — it came through.

use std::future::Future;

use anyhow::Result;
use sea_orm::DatabaseConnection;

tokio::task_local! {
    static CREDENTIAL: Option<CredentialContext>;
}

/// The narrowing published for one request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CredentialContext {
    /// The account the credential belongs to.
    pub user_id: i64,
    /// The Personal Access Token presented, when it was one.
    pub token_id: Option<i64>,
    /// The MCP tool this request is serving, when it is an inner call made by
    /// this instance's MCP endpoint on the agent's behalf.
    pub mcp_tool: Option<String>,
    /// Whether every write landing on a protected branch is refused.
    pub deny_protected_writes: bool,
    /// The refs the credential may write at all, when it is confined to some
    /// (a token issued for an agent run, ADR-0001 D3) — matched by
    /// [`rg_git::protocol::receive_pack::ref_write_admitted`].
    pub write_ref_prefix: Option<String>,
    /// The attempt of an agent run the token was issued for (ADR-0001 D3).
    /// A write made through it is the agent's, and CI does not run on what an
    /// agent wrote until a person approves it (ADR-0001 D4,
    /// [`crate::push_hooks::PushOrigin`]).
    pub agent_run_attempt_id: Option<i64>,
}

/// Run `future` with `context` published as the current request's credential.
pub async fn scope<F: Future>(context: CredentialContext, future: F) -> F::Output {
    CREDENTIAL.scope(Some(context), future).await
}

/// The credential published for the current request, if any.
pub fn current() -> Option<CredentialContext> {
    CREDENTIAL.try_with(Clone::clone).ok().flatten()
}

/// Refuse a write to `branch` of `repo_id` when the current credential is kept
/// off protected branches and a protection rule covers that branch.
///
/// A rule covers a branch by the same matching the push path uses, so a token
/// cannot reach over a server-side path what it could not reach with `git
/// push`. The refusal is a typed `Forbidden` (403) and is written to the audit
/// log as `agent.scope_denied`; a rule lookup that fails propagates as the
/// server's own error.
pub async fn refuse_protected_write(
    db: &DatabaseConnection,
    repo_id: i64,
    branch: &str,
) -> Result<()> {
    let Some(context) = current().filter(|context| context.deny_protected_writes) else {
        return Ok(());
    };
    let rules = rg_db::ops::protected_branch_ops::list_rules_by_repo(db, repo_id).await?;
    let target = format!("refs/heads/{branch}");
    let protected = rules.iter().any(|rule| {
        rg_git::protocol::receive_pack::ref_matches_rejection_pattern(
            &target,
            &format!("refs/heads/{}", rule.protection.branch_name),
        )
    });
    if !protected {
        return Ok(());
    }

    let actor = crate::audit::AuditActor::resolve_after_the_fact(db, context.user_id).await;
    crate::audit::record(
        db,
        &actor,
        SCOPE_DENIED_ACTION,
        Some("repo"),
        Some(repo_id),
        None,
        None,
        Some(serde_json::json!({
            "reason": "protected_branch",
            "branch": branch,
        })),
    )
    .await;
    Err(crate::error::forbidden(
        crate::branch_protection::push_rules::token_protected_refusal(branch),
    ))
}

/// Refuse a report on check `context_name` of `repo_id` when the current
/// credential is kept off protected branches and a protection rule waits for
/// that check: reporting it green is what lets the merge into the branch
/// happen, and reporting it red is what holds it. A name that reads like the
/// check's is the check's ([`crate::check_name`]).
pub async fn refuse_required_status(
    db: &DatabaseConnection,
    repo_id: i64,
    context_name: &str,
) -> Result<()> {
    let Some(context) = current().filter(|context| context.deny_protected_writes) else {
        return Ok(());
    };
    let reported = crate::check_name::canonical(context_name);
    let mut required = false;
    for rule in rg_db::ops::protected_branch_ops::list_by_repo(db, repo_id).await? {
        required |= crate::branch_protection::service::required_check_names(&rule)?
            .iter()
            .any(|name| crate::check_name::canonical(name) == reported);
    }
    if !required {
        return Ok(());
    }
    record_write_scope_denial(
        db,
        &context,
        repo_id,
        serde_json::json!({
            "reason": "required_status_check",
            "context": context_name,
        }),
    )
    .await;
    Err(crate::error::forbidden(format!(
        "this token may not report '{context_name}': a branch protection rule waits for that check"
    )))
}

/// Refuse a write of `refname` in `repo_id` when the current credential is
/// confined to some refs and this is not one of them — or, for an agent run's
/// token, when it is the head of an open pull request that is not the run's
/// own ([`crate::branch_protection::push_rules::refs_held_from_agent_run`]).
///
/// Asked where the server moves a ref on the caller's behalf: every ref change
/// of [`crate::repo::refs`] (branch and tag creation and deletion) and every
/// server-side commit ([`crate::branch_protection::server_side::
/// ServerSideCommitPolicy::load`]). A push meets the same rule inside
/// receive-pack. The refusal is a typed `Forbidden` (403), journalled as
/// `agent.scope_denied` with the reason `write_ref_prefix` or
/// `pull_request_head`.
pub async fn refuse_ref_outside_write_scope(
    db: &DatabaseConnection,
    repo_id: i64,
    refname: &str,
    deletes: bool,
) -> Result<()> {
    let Some(context) = current() else {
        return Ok(());
    };
    let Some(scope) = context.write_ref_prefix.as_deref() else {
        return Ok(());
    };
    if rg_git::protocol::receive_pack::ref_write_admitted(scope, refname, deletes) {
        let Some(attempt_id) = context.agent_run_attempt_id else {
            return Ok(());
        };
        let held = crate::branch_protection::push_rules::refs_held_from_agent_run(
            db, repo_id, scope, attempt_id,
        )
        .await?;
        if !held.iter().any(|held| held == refname) {
            return Ok(());
        }
        record_write_scope_denial(
            db,
            &context,
            repo_id,
            serde_json::json!({
                "reason": "pull_request_head",
                "ref": refname,
                "deletes": deletes,
                "write_ref_prefix": scope,
            }),
        )
        .await;
        return Err(crate::error::forbidden(
            crate::branch_protection::push_rules::held_head_refusal(refname),
        ));
    }
    record_write_scope_denial(
        db,
        &context,
        repo_id,
        serde_json::json!({
            "reason": "write_ref_prefix",
            "ref": refname,
            "deletes": deletes,
            "write_ref_prefix": scope,
        }),
    )
    .await;
    Err(crate::error::forbidden(
        rg_git::protocol::receive_pack::write_scope_refusal(refname),
    ))
}

/// Refuse a merge — now, later, or by the queue — when the current credential
/// is confined to some refs.
///
/// A merge writes the base branch, which a token issued for an agent run must
/// never reach, whatever its name: not even a base under the token's own
/// prefix, because a merge is the person's decision (ADR-0001 D3). Refused at
/// the routes that merge or schedule a merge, for the same reason
/// [`refuse_protected_write`] is.
pub async fn refuse_write_scoped_merge(
    db: &DatabaseConnection,
    repo_id: i64,
    action: &str,
) -> Result<()> {
    let Some(context) = current() else {
        return Ok(());
    };
    let Some(scope) = context.write_ref_prefix.as_deref() else {
        return Ok(());
    };
    record_write_scope_denial(
        db,
        &context,
        repo_id,
        serde_json::json!({
            "reason": "write_ref_prefix",
            "action": action,
            "write_ref_prefix": scope,
        }),
    )
    .await;
    Err(crate::error::forbidden(WRITE_SCOPED_MERGE_REFUSAL))
}

/// What a token confined to some refs reads when it asks for a merge.
pub const WRITE_SCOPED_MERGE_REFUSAL: &str = "this token may not merge pull requests";

async fn record_write_scope_denial(
    db: &DatabaseConnection,
    context: &CredentialContext,
    repo_id: i64,
    details: serde_json::Value,
) {
    let actor = crate::audit::AuditActor::resolve_after_the_fact(db, context.user_id).await;
    crate::audit::record(
        db,
        &actor,
        SCOPE_DENIED_ACTION,
        Some("repo"),
        Some(repo_id),
        None,
        None,
        Some(details),
    )
    .await;
}

/// The audit action of every refusal a token's narrowing produces.
pub const SCOPE_DENIED_ACTION: &str = "agent.scope_denied";

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nothing_is_published_outside_a_scope() {
        assert_eq!(current(), None);
    }

    #[tokio::test]
    async fn a_scope_publishes_its_context_and_a_spawned_task_does_not_inherit_it() {
        let context = CredentialContext {
            user_id: 7,
            token_id: Some(3),
            mcp_tool: Some("create_issue".to_string()),
            deny_protected_writes: true,
            write_ref_prefix: Some("refs/heads/agent/bot/".to_string()),
            agent_run_attempt_id: Some(5),
        };
        scope(context.clone(), async {
            assert_eq!(current(), Some(context.clone()));
            // Detached work — post-push hooks, deliveries — is not the
            // request's, and must not run under its narrowing.
            let detached = tokio::spawn(async { current() }).await.unwrap();
            assert_eq!(detached, None);
        })
        .await;
        assert_eq!(current(), None);
    }
}
