//! Post-push hooks — the work that must happen after a `receive-pack` has
//! stored the pack, regardless of which transport carried the push.
//!
//! This lives in `rg-core` rather than next to one transport on purpose. It
//! used to be private to `rg-http`'s Smart-HTTP handler, so a push over SSH
//! silently ran *none* of it: no CI pipeline, no webhooks, no open-PR head-SHA
//! refresh, no auto-merge / merge-queue evaluation. Half the users (SSH is the
//! default once a key is registered) lived without automation and nothing in
//! the logs said so. Both transports now call [`post_push_hooks`].
//!
//! The one piece that cannot move down here is the real-time WebSocket fan-out:
//! the hub is an `rg-http` type, and `rg-core` must not depend on the HTTP
//! layer. [`PushNotifier`] is the seam — `rg_http::ws::NotificationHub`
//! implements it, and a caller without a hub passes `None`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use sea_orm::DatabaseConnection;

use crate::ci::CiTrigger;
use crate::email::SmtpConfig;
use crate::search::code_indexer::{CodeIndexer, CodeSource};
use rg_git::protocol::receive_pack::RefUpdate;

/// Sink for the real-time notifications a push produces (`ci_triggered`,
/// `push`), implemented by the HTTP layer's WebSocket hub.
///
/// Deliberately fire-and-forget and non-async: the hub's own helper already
/// detaches the send through `task_tracker::delivery_tracker()`, and the hook
/// path must never block on a socket fan-out.
pub trait PushNotifier: Send + Sync {
    /// Push `event_type` + `data` to the given user's channel.
    fn notify(&self, user_id: i64, event_type: &str, data: serde_json::Value);

    /// Tell the subscribers of job `job_id` its log grew by `log`, or, with
    /// `replaced`, was written whole again (the embedded runner's live log,
    /// card_e925c7cedd46). No default: a sink that drops it has to say so.
    fn job_log(&self, job_id: i64, log: &str, replaced: bool);
}

/// Where a ref move came from beyond the account that made it (ADR-0001 D4).
///
/// An agent run's token writes as its bot, so `pusher_id` alone cannot tell
/// the bot's ordinary automation from a run whose instructions may have been
/// written by whoever filed the issue. A run never sees the repository's CI
/// secrets, but a pipeline started by its push would — and the workflow files
/// on the agent's branch are the agent's to write. So a move an agent made
/// starts no pipeline by itself: no `push` pipeline, no `pull_request`
/// pipeline for the pull requests it synchronised. Everything else a push owes
/// still happens — head SHAs, webhooks, the watch fan-out, merge evaluation —
/// and a person releases CI for the agent's pull request by approving its head
/// (`pull_request::ci::fork_head_ci_is_approved`).
///
/// It has to be decided where the write is made, while the request that made
/// it is still current: the hooks run on a detached task, which sees no
/// credential at all. Every HTTP path that moves a ref therefore hands one to
/// `AppState::spawn_post_push_hooks` explicitly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PushOrigin {
    /// The attempt of an agent run whose token made the write, when one did.
    pub agent_run_attempt_id: Option<i64>,
    /// When the move is a merge the server made: whose it is. Webhooks are told
    /// of them, while `pusher_id` is whoever, if anybody, set the server going.
    pub merge: Option<MergeFor>,
}

/// Whoever had asked for a merge; `None` when their account is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MergeFor(pub Option<i64>);

impl PushOrigin {
    /// The origin the current request's credential gives the writes it makes.
    ///
    /// Read it inside the request: a detached task reads no credential and
    /// would call an agent's write a person's.
    pub fn of_current_credential() -> Self {
        Self {
            agent_run_attempt_id: crate::auth::credential_context::current()
                .and_then(|credential| credential.agent_run_attempt_id),
            merge: None,
        }
    }

    /// Whether an agent run made this write, so CI waits for a person.
    pub fn is_agent_run(self) -> bool {
        self.agent_run_attempt_id.is_some()
    }
}

/// Borrowed parameters for one post-push hook run.
pub struct PostPushParams<'a> {
    pub db: &'a DatabaseConnection,
    /// Root under which all repositories live.
    pub repo_root: &'a Path,
    /// The repository that received the push. Its id and not its name: the hooks
    /// run after the push was answered, and it may be renamed or transferred
    /// before they do, or while they do.
    pub repo_id: i64,
    /// The account that pushed, when the transport authenticated one.
    ///
    /// The watch fan-out names the pusher in the notification and uses this to
    /// keep them off their own recipient list, and the CI pipeline records it as
    /// `triggered_by`. `None` (an unauthenticated push on an open-access server)
    /// means nobody is excluded and the pipeline has no attributed actor.
    pub pusher_id: Option<i64>,
    /// Whether an agent run made the moves this run was handed — see
    /// [`PushOrigin`]. It describes those moves only: a merge the hooks
    /// perform in their wake is the server's.
    pub origin: PushOrigin,
    pub docker_enabled: bool,
    pub external_runners: bool,
    pub allow_host_runner: bool,
    /// Secret the CI job tokens are signed with. `None` = this caller has none
    /// (a local CLI run); it is passed through as `None` rather than as an empty
    /// secret, which would mint tokens signed with "".
    pub jwt_secret: Option<&'a str>,
    /// Secret the repository's CI secrets are encrypted with — a *different*
    /// knob from [`jwt_secret`](Self::jwt_secret) since card_d740512de0a8, so
    /// rotating the signing secret does not silently make every stored CI
    /// secret undecryptable. `None` means the same thing it means for
    /// `jwt_secret`: this caller has no key, so no secrets are injected.
    pub encryption_key: Option<&'a str>,
    /// Real-time notification sink. `None` = no WebSocket hub in this process.
    ///
    /// Shared rather than borrowed: the thread notifications the hooks cause
    /// (a CODEOWNERS review request, a pipeline that failed on its config) are
    /// delivered on detached tasks that outlive this borrow, through the
    /// pools [`Self::pools`] builds.
    pub notifier: Option<&'a Arc<dyn PushNotifier>>,
    pub smtp_config: &'a Option<SmtpConfig>,
    pub ci_engine: &'a dyn CiTrigger,
    pub external_url: Option<&'a str>,
    pub delivery_tracker: &'a crate::task_tracker::TaskTracker,
    /// The pool the hooks' steady writers queue on (`rg_db::open_write_pool`)
    /// — including code index refresh and notification fan-out. `None` writes
    /// through `db`.
    pub write_pool: Option<&'a DatabaseConnection>,
    /// `[limits]`, for the merges these hooks evaluate. See
    /// [`crate::pull_request::ci::PipelineCi::storage_limits`].
    pub storage_limits: crate::storage_quota::StorageLimits,
}

impl PostPushParams<'_> {
    /// This run's CI wiring, in the borrowed form a pipeline-triggering path
    /// takes (the merge queue, the pull-request trigger).
    fn pipeline_ci(&self) -> crate::pull_request::ci::PipelineCi<'_> {
        crate::pull_request::ci::PipelineCi {
            trigger: self.ci_engine,
            write_pool: self.write_pool,
            docker_enabled: self.docker_enabled,
            external_runners: self.external_runners,
            allow_host_runner: self.allow_host_runner,
            jwt_secret: self.jwt_secret,
            encryption_key: self.encryption_key,
            external_url: self.external_url,
            notifier: self.notifier.cloned(),
            storage_limits: self.storage_limits,
        }
    }

    /// Who a pipeline of a move `sender_id` made is started for.
    fn started_by(&self, sender_id: Option<i64>) -> crate::ci::StartedBy {
        crate::ci::StartedBy {
            triggered_by: self.pusher_id,
            sender_id,
        }
    }

    /// The read and write pools this run writes through, announcing the
    /// notification rows they write on this run's hub.
    fn pools(&self) -> crate::db::Db {
        crate::db::Db::new(self.db.clone(), self.write_pool.unwrap_or(self.db).clone())
            .with_notifier(self.notifier.cloned())
    }

    /// Fan a real-time event out to `user_id`, or drop it when the caller has
    /// no notification hub.
    fn notify(&self, user_id: i64, event_type: &str, data: serde_json::Value) {
        if let Some(notifier) = self.notifier {
            notifier.notify(user_id, event_type, data);
        }
    }
}

/// Owned, cheaply-clonable form of everything [`post_push_hooks`] needs beyond
/// the per-push arguments.
///
/// A transport builds this once at startup and calls [`PostPushContext::run`]
/// per accepted push, instead of threading a dozen fields through its own
/// config. `None` anywhere a transport holds an `Option<PostPushContext>` means
/// "this deployment has no post-push automation wired" — a legitimate state for
/// an open-access server with no database.
#[derive(Clone)]
pub struct PostPushContext {
    pub repo_root: PathBuf,
    pub docker_enabled: bool,
    pub external_runners: bool,
    pub allow_host_runner: bool,
    /// See [`PostPushParams::jwt_secret`].
    pub jwt_secret: Option<String>,
    /// See [`PostPushParams::encryption_key`].
    pub encryption_key: Option<String>,
    pub smtp_config: Option<SmtpConfig>,
    pub ci_engine: Arc<dyn CiTrigger + Send + Sync>,
    pub external_url: Option<String>,
    pub notifier: Option<Arc<dyn PushNotifier>>,
    /// Tracker used for detached post-push work spawned from this context.
    pub delivery_tracker: crate::task_tracker::TaskTracker,
    /// See [`PostPushParams::write_pool`].
    pub write_pool: Option<DatabaseConnection>,
    /// See [`PostPushParams::storage_limits`].
    pub storage_limits: crate::storage_quota::StorageLimits,
}

impl PostPushContext {
    /// Run every post-push hook for one accepted push.
    ///
    /// Call it from a **tracked** detached task through this context's
    /// `delivery_tracker`, never from a bare `tokio::spawn`: the client already
    /// has its success response, so a
    /// SIGTERM in the next few seconds would sever the work at its first await
    /// with no trace that it was owed.
    pub async fn run(
        &self,
        db: &DatabaseConnection,
        repo_id: i64,
        pusher_id: Option<i64>,
        ref_updates: &[RefUpdate],
    ) {
        self.run_with_origin(db, repo_id, pusher_id, PushOrigin::default(), ref_updates)
            .await;
    }

    /// [`Self::run`] for moves whose [`PushOrigin`] the caller knows — every
    /// path a token can write through.
    pub async fn run_with_origin(
        &self,
        db: &DatabaseConnection,
        repo_id: i64,
        pusher_id: Option<i64>,
        origin: PushOrigin,
        ref_updates: &[RefUpdate],
    ) {
        post_push_hooks(
            &PostPushParams {
                db,
                repo_root: &self.repo_root,
                repo_id,
                pusher_id,
                origin,
                docker_enabled: self.docker_enabled,
                external_runners: self.external_runners,
                allow_host_runner: self.allow_host_runner,
                jwt_secret: self.jwt_secret.as_deref(),
                encryption_key: self.encryption_key.as_deref(),
                notifier: self.notifier.as_ref(),
                smtp_config: &self.smtp_config,
                ci_engine: &*self.ci_engine,
                external_url: self.external_url.as_deref(),
                delivery_tracker: &self.delivery_tracker,
                write_pool: self.write_pool.as_ref(),
                storage_limits: self.storage_limits,
            },
            ref_updates,
        )
        .await;
    }

    /// Run the hooks a pull mirror's pass owes for the branches and tags it
    /// re-published, detached through the delivery tracker — see
    /// [`RefMoveOrigin::MirrorPass`] for which ones (card_dbc5a1debb0a).
    pub fn spawn_for_mirror_pass(
        &self,
        db: &DatabaseConnection,
        repo_id: i64,
        ref_updates: Vec<RefUpdate>,
    ) {
        self.spawn_unpushed_moves(db, repo_id, ref_updates, RefMoveOrigin::MirrorPass);
    }

    /// Bring the open pull requests of `repository` whose recorded head is not
    /// the tip of their branch up to it, with what a push owes them.
    ///
    /// For the heads a push could not record: the ref that keeps them could not
    /// be written then, or the server stopped before its hooks ran. The rows of
    /// a push that is being followed right now lag as well, so only the ones
    /// that still do after [`HEAD_CATCH_UP_GRACE`] are taken up.
    ///
    /// Several servers may do this at once and find the same: what a new head
    /// owes is started by the one that moves the row to it.
    pub async fn catch_up_pull_request_heads(
        &self,
        db: &DatabaseConnection,
        repository: &rg_db::entities::repository::Model,
    ) -> anyhow::Result<()> {
        use crate::pull_request::held_commits::lagging_heads;

        let lagging = lagging_heads(db, &self.repo_root, repository).await?;
        if lagging.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(HEAD_CATCH_UP_GRACE).await;
        for head in lagging_heads(db, &self.repo_root, repository).await? {
            if !lagging.contains(&head) {
                continue;
            }
            tracing::warn!(
                pr_id = head.pr_id,
                recorded = ?head.recorded,
                tip = %head.tip,
                "a pull request lags behind its branch; synchronizing it"
            );
            self.spawn_unpushed_moves(
                db,
                head.source_id,
                vec![RefUpdate {
                    old_sha: head.recorded.unwrap_or_else(|| "0".repeat(40)),
                    new_sha: head.tip,
                    refname: format!("refs/heads/{}", head.branch),
                    status: "ok".to_string(),
                    message: String::new(),
                }],
                RefMoveOrigin::HeadCatchUp,
            );
        }
        Ok(())
    }

    fn spawn_unpushed_moves(
        &self,
        db: &DatabaseConnection,
        repo_id: i64,
        ref_updates: Vec<RefUpdate>,
        moves: RefMoveOrigin,
    ) {
        if ref_updates.is_empty() {
            return;
        }
        let context = self.clone();
        let db = db.clone();
        self.delivery_tracker.spawn(async move {
            run_ref_move_hooks(
                &PostPushParams {
                    db: &db,
                    repo_root: &context.repo_root,
                    repo_id,
                    pusher_id: None,
                    origin: PushOrigin::default(),
                    docker_enabled: context.docker_enabled,
                    external_runners: context.external_runners,
                    allow_host_runner: context.allow_host_runner,
                    jwt_secret: context.jwt_secret.as_deref(),
                    encryption_key: context.encryption_key.as_deref(),
                    notifier: context.notifier.as_ref(),
                    smtp_config: &context.smtp_config,
                    ci_engine: &*context.ci_engine,
                    external_url: context.external_url.as_deref(),
                    delivery_tracker: &context.delivery_tracker,
                    write_pool: context.write_pool.as_ref(),
                    storage_limits: context.storage_limits,
                },
                &ref_updates,
                moves,
            )
            .await;
        });
    }

    /// This process's CI wiring, in the borrowed form a pipeline-triggering
    /// path takes (the merge queue, the pull-request trigger).
    pub fn pipeline_ci(&self) -> crate::pull_request::ci::PipelineCi<'_> {
        crate::pull_request::ci::PipelineCi {
            trigger: &*self.ci_engine,
            write_pool: self.write_pool.as_ref(),
            docker_enabled: self.docker_enabled,
            external_runners: self.external_runners,
            allow_host_runner: self.allow_host_runner,
            jwt_secret: self.jwt_secret.as_deref(),
            encryption_key: self.encryption_key.as_deref(),
            external_url: self.external_url.as_deref(),
            notifier: self.notifier.clone(),
            storage_limits: self.storage_limits,
        }
    }

    /// Evaluate the merges a new head commit unblocks and run the post-push
    /// hooks for every base branch they moved.
    ///
    /// This is the whole job of a caller that just made a commit reachable — a
    /// finished CI pipeline, an applied review suggestion. Doing only the first
    /// half is the defect of card_73a1ec5b32f3: the merge lands, the merge
    /// commit on `main` gets no pipeline, no `push` webhook and no watch
    /// notification, precisely in the flow auto-merge exists for.
    pub async fn evaluate_merges_and_spawn_hooks(
        &self,
        db: &DatabaseConnection,
        source_repo_id: i64,
        commit_sha: &str,
        actor_id: Option<i64>,
    ) {
        let merged = evaluate_merges_for_head_commit(
            db,
            &self.repo_root,
            source_repo_id,
            commit_sha,
            &self.pipeline_ci(),
        )
        .await;
        self.spawn_for_merged_refs(db, actor_id, merged);
    }

    /// Look again at the merges that wait for the commit of `pipeline`, now that it was
    /// canceled. Detached, for whoever canceled it waits for no merge.
    ///
    /// For whoever cancels a pipeline that is somebody else's: a person, or a new
    /// pipeline of its concurrency group. A pipeline that comes to its end by
    /// itself is announced by its runner. The queue does not call this for what it
    /// cancels in the middle of a pass, which goes on anyway.
    pub fn spawn_merges_after_cancel(
        &self,
        db: &DatabaseConnection,
        pipeline: &rg_db::entities::pipeline::Model,
    ) {
        if !crate::ci::checks_the_commit(&pipeline.trigger_type) {
            return;
        }
        let (context, db) = (self.clone(), db.clone());
        let (repo_id, sha) = (pipeline.repo_id, pipeline.commit_sha.clone());
        self.delivery_tracker.spawn(async move {
            context
                .evaluate_merges_and_spawn_hooks(&db, repo_id, &sha, None)
                .await;
        });
    }

    /// Trigger the `pull_request` pipeline for a PR that just became current,
    /// detached through the delivery tracker.
    ///
    /// Detached for the same reason the push hooks are: the caller has already
    /// answered its request, and reading the repository's workflows plus
    /// creating the pipeline rows has no business sitting in that response.
    /// Tracked rather than a bare `tokio::spawn` so a SIGTERM in the next few
    /// seconds does not sever it without trace (card_8d4148774f32).
    pub fn spawn_pull_request_ci(
        &self,
        db: &DatabaseConnection,
        pr: rg_db::entities::pull_request::Model,
        actor_id: Option<i64>,
    ) {
        self.spawn_pull_request_ci_for_action(db, pr, None, actor_id);
    }

    /// [`Self::spawn_pull_request_ci`] carrying the specific `pull_request`
    /// activity type (`opened`, `synchronize`, `reopened`).
    pub fn spawn_pull_request_ci_for_action(
        &self,
        db: &DatabaseConnection,
        pr: rg_db::entities::pull_request::Model,
        action: Option<&'static str>,
        actor_id: Option<i64>,
    ) {
        let context = self.clone();
        let db = db.clone();
        self.delivery_tracker.spawn(async move {
            crate::pull_request::ci::trigger_pull_request_ci_for_action_best_effort(
                &db,
                &context.repo_root,
                &pr,
                action,
                actor_id,
                &context.pipeline_ci(),
            )
            .await;
        });
    }

    /// Run the post-push hooks for base-branch moves merges just made, detached
    /// through the delivery tracker.
    ///
    /// One hook run per move rather than one for all of them: the moves can
    /// belong to different repositories (a fork PR merges into the upstream),
    /// and a run is scoped to a single repository.
    pub fn spawn_for_merged_refs(
        &self,
        db: &DatabaseConnection,
        actor_id: Option<i64>,
        merged: Vec<crate::pull_request::MergedRef>,
    ) {
        if merged.is_empty() {
            return;
        }
        let context = self.clone();
        let db = db.clone();
        self.delivery_tracker.spawn(async move {
            for merged_ref in merged {
                context
                    .run_with_origin(
                        &db,
                        merged_ref.repo_id,
                        actor_id,
                        PushOrigin {
                            merge: Some(MergeFor(merged_ref.merged_by)),
                            ..PushOrigin::default()
                        },
                        std::slice::from_ref(&merged_ref.update),
                    )
                    .await;
            }
        });
    }
}

/// Run both merge evaluations a new head commit can unblock — auto-merge and the
/// merge queue — and report every base-branch move they made.
///
/// The pair was copied byte-for-byte at six call sites (the push hooks below,
/// both CI-completion paths in `rg-ci`, the external runner's `finish_job`, and
/// the two review paths), and five of them dropped the ref moves on the floor,
/// so the most common auto-merge there is — "CI went green, the PR went in" —
/// produced a merge commit on `main` that no automation ever saw
/// (card_73a1ec5b32f3). One helper now, and its return value is the thing a
/// caller must not ignore.
///
/// Best-effort by design: a failed evaluation is logged, never propagated. The
/// caller has already finished the work it was actually asked to do (a CI job, a
/// review), and a merge that could not run must not turn that into an error.
pub async fn evaluate_merges_for_head_commit(
    db: &DatabaseConnection,
    repo_root: &Path,
    source_repo_id: i64,
    commit_sha: &str,
    ci: &crate::pull_request::ci::PipelineCi<'_>,
) -> Vec<crate::pull_request::MergedRef> {
    let mut merged_refs = Vec::new();
    match crate::pull_request::try_auto_merges_for_head_commit(
        &crate::db::Db::new(db.clone(), ci.write_pool.unwrap_or(db).clone())
            .with_notifier(ci.notifier.clone()),
        repo_root,
        source_repo_id,
        commit_sha,
        &ci.storage_limits,
    )
    .await
    {
        Ok(outcomes) => merged_refs.extend(
            outcomes
                .into_iter()
                .filter_map(|outcome| outcome.merge)
                .filter_map(|merge| merge.base_ref_update),
        ),
        Err(error) => {
            tracing::warn!(
                repo_id = source_repo_id,
                commit_sha,
                error = %format!("{error:#}"),
                "auto-merge evaluation for a new head commit failed"
            )
        }
    }
    let queue_run = crate::pull_request::merge_queue::process_for_head_commit_with_ci(
        db,
        repo_root,
        source_repo_id,
        commit_sha,
        ci,
    )
    .await;
    // The passes that ran before the failure merged pull requests for real, so
    // their ref moves are collected whether or not the evaluation as a whole
    // reached its end (card_94dbd5fd4bce).
    merged_refs.extend(
        queue_run
            .done
            .into_iter()
            .flat_map(|result| result.merged_ref_updates),
    );
    if let Some(error) = queue_run.error {
        tracing::warn!(
            repo_id = source_repo_id,
            commit_sha,
            error = %format!("{error:#}"),
            "merge queue evaluation for a new head commit failed"
        )
    }
    merged_refs
}

/// How deep a chain of hook-triggered merges may run in one hook run.
///
/// Each step of a legitimate chain closes a pull request, so a real workflow
/// converges in a couple of hops; anything longer is a cycle somebody built by
/// accident. Eight is far above any sane fan-out and still a hard stop. The last
/// move gets its hooks like the others, and no merge is evaluated for it: a merge
/// that waits is left to the regular pass of the server.
const MAX_MERGE_CASCADE_DEPTH: usize = 8;

/// Whether the hooks of a move at `depth` may merge what its new head allows.
fn may_merge_at(depth: usize) -> bool {
    depth < MAX_MERGE_CASCADE_DEPTH
}

/// The work list of ref updates one hook run has left to process.
///
/// The hooks can *cause* ref updates: they run auto-merge and the merge queue,
/// and a merge advances the base branch. That move owes the same hooks — but
/// running them by recursion would be a cycle with no visible bound
/// (hook → merge → hook → …) and, in an `async fn`, would not even compile
/// without boxing. So the cycle is a loop here, with both of its bounds written
/// down in one place where a test can hold them:
///
/// * every `(refname, new_sha)` is processed **at most once** per run, and
/// * a chain of merges may not run deeper than [`MAX_MERGE_CASCADE_DEPTH`]: the
///   hooks at that depth make no merge ([`may_merge_at`]), so every move of a branch
///   that was made has its hooks.
///
/// The first bound is what actually makes an infinite cascade impossible: a
/// merge produces a *new* commit, so a repeat can only come from a cycle. The
/// depth limit is the backstop for a cycle that keeps minting fresh commits.
struct RefUpdateCascade {
    pending: VecDeque<Move>,
    seen: HashSet<(i64, String, String)>,
}

/// One ref move on the work list of a [`RefUpdateCascade`].
struct Move {
    /// Where it is, and under which name, is looked up when its turn comes: what
    /// is ahead of it can take minutes.
    repo_id: i64,
    update: RefUpdate,
    depth: usize,
    /// Whose doing it is, as webhooks are told.
    sender_id: Option<i64>,
}

/// The repository a ref move belongs to, as it is now ([`resolve_hook_target`]).
///
/// A cascade item is a ref move *plus* its repository, not a bare [`RefUpdate`]:
/// the merges the hooks run are evaluated by head commit, and a fork PR's base
/// branch lives in a different repository than the one that received the push.
/// Carrying the identity is what keeps the pipeline, the webhooks and the watch
/// fan-out pointed at the repository whose branch actually moved.
#[derive(Clone)]
struct HookTarget {
    repo_id: i64,
    /// The account that owns the repository personally, and is told about its
    /// pushes and pipelines for that reason. `None` for an organization
    /// repository: its `owner_id` names the organization's owner at creation,
    /// who may have been removed from it since, and the push and CI events
    /// carry the repository's name, ref and commit (security audit PR #11).
    /// Members hear about an organization repository through watching it,
    /// which asks who may read it.
    personal_owner_id: Option<i64>,
    /// Namespace — user or organization name.
    owner: String,
    name: String,
    /// Bare repository the ref lives in.
    path: PathBuf,
    /// The branch this repository's derived snapshots are taken from — the
    /// code-search index refresh below only fires for a move of this ref.
    default_branch: String,
}

/// [`HookTarget::personal_owner_id`] for `repo`.
fn personal_owner(repo: &rg_db::entities::repository::Model) -> Option<i64> {
    repo.org_id.is_none().then_some(repo.owner_id)
}

impl RefUpdateCascade {
    /// Seed the work list with the updates the transport actually received.
    fn new(repo_id: i64, initial: &[RefUpdate], sender_id: Option<i64>) -> Self {
        let mut cascade = Self {
            pending: VecDeque::new(),
            seen: HashSet::new(),
        };
        cascade.extend(repo_id, initial.iter().cloned(), 0, sender_id);
        cascade
    }

    /// Queue follow-up updates discovered at `depth`, dropping the ones handled
    /// before.
    fn extend(
        &mut self,
        repo_id: i64,
        updates: impl IntoIterator<Item = RefUpdate>,
        depth: usize,
        sender_id: Option<i64>,
    ) {
        for update in updates {
            if !self
                .seen
                .insert((repo_id, update.refname.clone(), update.new_sha.clone()))
            {
                tracing::debug!(
                    repo_id,
                    refname = %update.refname,
                    new_sha = %update.new_sha,
                    "post-push cascade skipped a ref move it had already handled in this run"
                );
                continue;
            }
            self.pending.push_back(Move {
                repo_id,
                update,
                depth,
                sender_id,
            });
        }
    }

    #[allow(clippy::should_implement_trait)]
    fn next(&mut self) -> Option<Move> {
        self.pending.pop_front()
    }
}

/// Where repository `repo_id` is and what it is called, for the hooks of a ref
/// move in it. `None` when it was deleted since, or that cannot be found out: the
/// push is already accepted, so the log is the only place an operator learns that
/// its CI, webhooks, PR maintenance and watch fan-out were all skipped, and which
/// of the two it was.
async fn resolve_hook_target(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
) -> Option<HookTarget> {
    let mut found = read_hook_target(db, repo_root, repo_id).await;
    // A rename moves the directory before the row says so. Whoever does that has
    // the repository to itself, so to get a share of it is to see it finished.
    // One that takes longer, or a directory that is missing for another reason, is
    // what the hooks themselves have to report.
    let is_missing = match &found {
        Ok(Some(target)) => matches!(tokio::fs::try_exists(&target.path).await, Ok(false)),
        _ => false,
    };
    if is_missing {
        let moved = crate::operation_lock::share_for_upload(repo_root, repo_id).await;
        if moved.is_ok() {
            found = read_hook_target(db, repo_root, repo_id).await;
        }
    }
    match found {
        Ok(Some(target)) => Some(target),
        Ok(None) => {
            tracing::warn!(repo_id, "Post-push: repo not found in DB, skipping hooks");
            None
        }
        Err(error) => {
            tracing::warn!(
                repo_id,
                error = %format!("{error:#}"),
                "Post-push: repo lookup failed, skipping hooks"
            );
            None
        }
    }
}

/// `target` as it is now, if the repository has moved on since that was read. What
/// was looked for where it was is missing there, or is of whoever has its name now.
async fn moved_since(params: &PostPushParams<'_>, target: &HookTarget) -> Option<HookTarget> {
    let now = resolve_hook_target(params.db, params.repo_root, target.repo_id).await?;
    (now.path != target.path).then_some(now)
}

async fn read_hook_target(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
) -> anyhow::Result<Option<HookTarget>> {
    let repo = rg_db::ops::repo_ops::find_by_id(db, repo_id).await?;
    let Some(repo) = repo.filter(|repo| repo.deleted_at.is_none()) else {
        return Ok(None);
    };
    let owner =
        crate::repo::service::repository_namespace_name(db, repo.owner_id, repo.org_id).await?;
    Ok(Some(HookTarget {
        repo_id,
        personal_owner_id: personal_owner(&repo),
        path: repo_root.join(format!("{owner}/{}.git", repo.name)),
        owner,
        name: repo.name,
        default_branch: repo.default_branch,
    }))
}

/// Who moved the refs a hook run starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefMoveOrigin {
    /// A client's push, or a server-side commit or merge made on someone's
    /// behalf: every hook runs.
    Push,
    /// A pull mirror's pass re-published its upstream's branches
    /// (card_dbc5a1debb0a). What the database derives from the branches still
    /// has to follow them — the head SHA of an open pull request, the
    /// auto-merge and merge-queue evaluation of the new head, the code-search
    /// snapshot. What a *push* announces does not: no `push` pipeline and no
    /// `pull_request` pipeline (running an upstream's workflows on this
    /// instance's runners is a decision nobody took), no `push` webhook and no
    /// watch notification for a person who pushed nothing.
    ///
    /// Only the moves the pass made are treated this way. A merge the
    /// evaluation performs is this server's own ref move, in a repository that
    /// is not the mirror, and owes the full set.
    MirrorPass,
    /// A move that was made and announced long ago, whose pull requests never
    /// followed it ([`PostPushContext::catch_up_pull_request_heads`]). They are
    /// owed everything a push owes them, their pipelines included, by the run
    /// that moves their row and by no other; the branch itself is owed nothing. It
    /// is about the commit the lag was found at: one the branch got since is owed by
    /// the hooks of its push, or by the next look. Who made the move only the record
    /// of the pushes can tell, and where it does not, the merge consent given for
    /// the old head does not carry over.
    HeadCatchUp,
}

/// How long a pull request may lag behind its branch before the lag counts as
/// one no running hook is about to close.
const HEAD_CATCH_UP_GRACE: Duration = Duration::from_secs(60);

/// The waits before a head that could not be kept is tried again within the
/// hook run of its push. What outlasts them is left to the next push and to
/// [`PostPushContext::catch_up_pull_request_heads`].
const UNHELD_HEAD_RETRIES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(5)];

/// Who moved the head of the pull requests a hook run synchronises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadMover {
    /// The account the run is attributed to, if any.
    Pusher,
    /// The agent run of [`PostPushParams::origin`].
    AgentRun,
    /// Whoever the record of the pushes names, if it does.
    Unknown,
}

/// Pull requests left at their old head because the new one could not be kept or
/// they were being merged, with what the move owes them once that is over.
struct UnheldHeads {
    repo_id: i64,
    branch: String,
    update: RefUpdate,
    depth: usize,
    sender_id: Option<i64>,
    pull_request_ci: bool,
    mover: HeadMover,
    pull_requests: HashSet<i64>,
}

/// Post-push hook: trigger CI pipeline and webhook for push events.
pub async fn post_push_hooks(params: &PostPushParams<'_>, ref_updates: &[RefUpdate]) {
    run_ref_move_hooks(params, ref_updates, RefMoveOrigin::Push).await;
}

/// Whether `sha` stands for no commit: a ref that is not there yet, or no longer. The
/// hooks have always taken an empty one for the same.
fn is_no_commit(sha: &str) -> bool {
    sha.bytes().all(|digit| digit == b'0')
}

async fn run_ref_move_hooks(
    params: &PostPushParams<'_>,
    ref_updates: &[RefUpdate],
    origin: RefMoveOrigin,
) {
    let repo_id = params.repo_id;
    let Some(mut seed) = resolve_hook_target(params.db, params.repo_root, repo_id).await else {
        return;
    };

    // Before anything reads the repository: a first push that landed on a
    // branch other than the one HEAD names leaves HEAD unborn next to a full
    // history, and every default-ref read — the repository page, `git clone`,
    // the archive download — then answers "empty repository" for a repository
    // that is not empty. Adopting the pushed branch must happen ahead of the
    // cascade, because the hooks below compare each ref against
    // `default_branch`.
    //
    // A mirror pass adopts the upstream's default branch itself, from the
    // upstream's own `HEAD` rather than from whichever branch moved.
    if origin == RefMoveOrigin::Push {
        if let Some(adopted) = adopt_unborn_head(params, &seed, ref_updates).await {
            seed.default_branch = adopted;
        }
    }

    // Resolved once, not per ref: the watch fan-out below needs the pusher's
    // username, and a tag push can carry dozens of updates.
    let pusher_name = match params.pusher_id {
        Some(pusher_id) => crate::notification::best_effort_user_by_id(
            params.db,
            pusher_id,
            seed.repo_id,
            "push",
            "actor",
        )
        .await
        .map(|user| user.username),
        None => None,
    };

    // Repositories whose branches or tags moved in this run, for their push
    // mirrors. Collected rather than marked per ref: a tag push carries dozens.
    let mut moved_repositories = std::collections::BTreeSet::new();

    let began = chrono::Utc::now();
    // As the refs were written: a branch that was deleted and created anew in one push
    // is there, and its deletion must not come last and cancel its pipelines.
    let mut ref_updates = ref_updates.to_vec();
    ref_updates.sort_by_key(|update| !is_no_commit(&update.new_sha));
    if let Some(ordered) = in_order_of_pipelines(params, &seed, &ref_updates).await {
        ref_updates = ordered;
    }
    let mut pipelines = crate::ci::PushPipelines::default();

    let sender_id = match params.origin.merge {
        Some(MergeFor(asked_by)) => asked_by,
        None => params.pusher_id,
    };
    let mut cascade = RefUpdateCascade::new(repo_id, &ref_updates, sender_id);
    let mut unheld: Vec<UnheldHeads> = Vec::new();
    let mut retries = UNHELD_HEAD_RETRIES.iter();
    loop {
        let Some(Move {
            repo_id,
            update,
            depth,
            sender_id,
        }) = cascade.next()
        else {
            // Everything else is done; what could not be kept is tried again
            // with nobody waiting behind it.
            if unheld.is_empty() {
                break;
            }
            let Some(delay) = retries.next() else {
                break;
            };
            tokio::time::sleep(*delay).await;
            for mut heads in std::mem::take(&mut unheld) {
                let target = resolve_hook_target(params.db, params.repo_root, heads.repo_id).await;
                let Some(target) = target else {
                    continue;
                };
                let synchronized = synchronize_pull_requests(
                    params,
                    &target,
                    &heads.branch,
                    &heads.update,
                    heads.sender_id,
                    PullRequestRuns::of_move(
                        heads.pull_request_ci,
                        origin,
                        heads.depth,
                        &mut pipelines,
                    ),
                    heads.mover,
                    Some(&heads.pull_requests),
                    may_merge_at(heads.depth),
                )
                .await;
                queue_merged_refs(&mut cascade, synchronized.merged, heads.depth + 1);
                if !synchronized.unheld.is_empty() {
                    heads.pull_requests = synchronized.unheld;
                    unheld.push(heads);
                }
            }
            continue;
        };
        if update.status != "ok" {
            continue;
        }
        let Some(mut target) = resolve_hook_target(params.db, params.repo_root, repo_id).await
        else {
            continue;
        };
        if update.refname.starts_with("refs/heads/") || update.refname.starts_with("refs/tags/") {
            moved_repositories.insert(repo_id);
        }

        tracing::info!(
            repo_id = target.repo_id,
            refname = %update.refname,
            new_sha = %update.new_sha,
            depth,
            "Post-push: triggering hooks"
        );

        // Not the moves a mirror pass or a catch-up started from; everything
        // the cascade adds below is a merge of this server's.
        let announced = origin == RefMoveOrigin::Push || depth > 0;
        // The moves an agent run made itself; a merge the cascade adds below is
        // this server's, released by whoever enabled it.
        let agent_move = depth == 0 && params.origin.is_agent_run();

        // 0. PR head-SHA refresh + auto-merge/merge-queue + protected-branch audit
        if let Some(branch_name) = update.refname.strip_prefix("refs/heads/") {
            let mover = match origin {
                _ if agent_move => HeadMover::AgentRun,
                RefMoveOrigin::HeadCatchUp if depth == 0 => HeadMover::Unknown,
                _ => HeadMover::Pusher,
            };
            let pull_request_ci = if mover == HeadMover::Unknown {
                may_run_ci_for_unknown_mover(params, &target, &update).await
            } else {
                announced && !agent_move
            };
            // A merge the maintenance performed advanced *another* branch, and
            // that move owes these same hooks. Back into the work list it goes
            // rather than into a recursive call (card_87c4912c51ed).
            let synchronized = post_push_branch_maintenance(
                params,
                &target,
                branch_name,
                &update,
                sender_id,
                PullRequestRuns::of_move(pull_request_ci, origin, depth, &mut pipelines),
                mover,
                may_merge_at(depth),
            )
            .await;
            queue_merged_refs(&mut cascade, synchronized.merged, depth + 1);
            if !synchronized.unheld.is_empty() {
                unheld.push(UnheldHeads {
                    repo_id,
                    branch: branch_name.to_string(),
                    update: update.clone(),
                    depth,
                    sender_id,
                    pull_request_ci,
                    mover,
                    pull_requests: synchronized.unheld,
                });
            }
            // Merges and pipelines of pull requests can have been made there.
            match resolve_hook_target(params.db, params.repo_root, repo_id).await {
                Some(now) => target = now,
                None => continue,
            }
        }

        if !announced {
            refresh_code_index_for_push(params, &target, &update);
            continue;
        }

        // 1. Trigger CI pipeline if .plombir-git-ci.yml exists — unless an
        // agent run wrote it (ADR-0001 D4): its workflow files are the agent's.
        // The same holds for a person's move of a ref under a run's write
        // prefix (card_12f264c1f2d6): the commit carries what the agent pushed
        // there, and CI for that branch goes through its pull request.
        if agent_move {
            tracing::info!(
                repo_id = target.repo_id,
                refname = %update.refname,
                agent_run_attempt_id = params.origin.agent_run_attempt_id,
                "Post-push: no push pipeline for a move an agent run made; CI waits for a person"
            );
        } else if agent_branch_move(params, &target, &update).await {
            tracing::info!(
                repo_id = target.repo_id,
                refname = %update.refname,
                "Post-push: no push pipeline for a branch an agent run writes; CI goes through its pull request"
            );
        } else if external_code_move(params, &target, &update).await {
            tracing::info!(
                repo_id = target.repo_id,
                refname = %update.refname,
                "Post-push: no push pipeline for a branch of an imported pull request from outside; \
                 CI waits for a person to approve this commit there"
            );
        } else if depth == 0 && pipelines.is_full() {
            leave_out_of_push(params, &target, &update, sender_id, &mut pipelines).await;
        } else if trigger_ci_for_push(params, &mut target, &update, sender_id).await && depth == 0 {
            pipelines.count_started();
        }

        // 2-3. Push + branch/tag webhooks and the real-time notification
        trigger_push_webhooks(params, &target, &update, sender_id).await;

        // 4. Watch fan-out.
        //
        // The real-time notification above goes to the personal owner alone, so
        // until card_dc66742badc5 a "Watch" subscription produced nothing for a
        // push: `notify_watchers_push` existed with no caller anywhere in the
        // tree. This is that caller. Read access is re-checked per recipient
        // inside `notification::notify_watchers`, so no gate is needed here.
        //
        // Onto this run's tracker rather than awaited: the walk is one query
        // pair per subscriber, and a repository with thousands of them would
        // otherwise hold up every later ref in this same push.
        crate::repo::service::notify_watchers_push(
            &params.pools(),
            params.delivery_tracker,
            target.repo_id,
            &target.name,
            pusher_name.as_deref().unwrap_or_default(),
            &update.refname,
        );

        // 5. Keep an existing code-search snapshot in step with the tree.
        refresh_code_index_for_push(params, &target, &update);
    }

    match crate::ci::publish_left_out(
        params.db,
        params.write_pool,
        params.notifier,
        repo_id,
        params.started_by(sender_id),
        &pipelines,
    )
    .await
    {
        Ok(None) => {}
        Ok(Some(pipeline_id)) => {
            tracing::warn!(
                repo_id,
                pipeline_id,
                "Post-push: the push was to start more pipelines than one push may; recorded which it left out"
            );
            let wiring = params.pipeline_ci();
            let target = resolve_hook_target(params.db, params.repo_root, repo_id).await;
            if let Some(target) = target {
                let looked_at = crate::pull_request::ci::fail_branches_left_out_meanwhile(
                    params.db,
                    &target.path,
                    repo_id,
                    began,
                    params.pusher_id,
                    &wiring,
                );
                if let Err(error) = looked_at.await {
                    tracing::error!(
                        repo_id,
                        error = %format!("{error:#}"),
                        "Post-push: the pull requests opened during the push were not looked at"
                    );
                }
            }
        }
        Err(error) => tracing::warn!(
            repo_id,
            error = %format!("{error:#}"),
            "Post-push: the push was to start more pipelines than one push may, and that could not be recorded"
        ),
    }

    // 6. Push mirrors: whatever moved has not reached them yet. Every origin
    // owes this — a pull mirror's pass, a merge and a push all change what the
    // repository holds. The push itself runs in the background; this only
    // marks the mirrors behind and wakes the loop that sends them.
    for repo_id in moved_repositories {
        crate::mirror::push::after_ref_move(params.write_pool.unwrap_or(params.db), repo_id).await;
    }
}

/// The moves of a push that may start more pipelines than one push does, with those
/// first that are to have one before the others: the default branch, then the branches
/// that require status checks and the heads of open pull requests into such branches,
/// then the other protected branches, and then the rest as they were pushed. `None` for
/// any other push.
async fn in_order_of_pipelines(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    ref_updates: &[RefUpdate],
) -> Option<Vec<RefUpdate>> {
    if ref_updates.len() < 2 {
        return None;
    }
    let default_ref = format!("refs/heads/{}", target.default_branch);
    match PipelineRanks::read(params.db, target, ref_updates).await {
        Ok(None) => None,
        Ok(Some(ranks)) => {
            let mut ordered = ref_updates.to_vec();
            ordered.sort_by_cached_key(|update| ranks.of(&default_ref, &update.refname));
            Some(ordered)
        }
        Err(error) => {
            tracing::warn!(
                repo_id = target.repo_id,
                error = %format!("{error:#}"),
                "Post-push: it could not be read which branches require status checks, so their pipelines are not started before others"
            );
            None
        }
    }
}

/// What [`in_order_of_pipelines`] goes by.
struct PipelineRanks {
    /// The refs whose checks a merge waits for.
    required: HashSet<String>,
    protected: HashSet<String>,
}

impl PipelineRanks {
    /// `None` when all the pipelines that `ref_updates` may start are few enough.
    async fn read(
        db: &DatabaseConnection,
        target: &HookTarget,
        ref_updates: &[RefUpdate],
    ) -> anyhow::Result<Option<Self>> {
        use rg_db::ops::{protected_branch_ops, pull_request_ops};

        let branches: Vec<String> = ref_updates
            .iter()
            .filter_map(|update| update.refname.strip_prefix("refs/heads/"))
            .map(str::to_string)
            .collect();
        let open = pull_request_ops::list_open_with_heads(db, target.repo_id, &branches).await?;
        if ref_updates.len() + open.len() <= crate::ci::MAX_PIPELINES_PER_PUSH {
            return Ok(None);
        }

        let mut rules = std::collections::HashMap::new();
        for repo_id in open.iter().map(|pr| pr.repo_id).chain([target.repo_id]) {
            if let std::collections::hash_map::Entry::Vacant(entry) = rules.entry(repo_id) {
                entry.insert(protected_branch_ops::list_by_repo(db, repo_id).await?);
            }
        }
        let is_ruled = |repo_id: i64, branch: &str, needs_check: bool| {
            let branch = format!("refs/heads/{branch}");
            rules.get(&repo_id).into_iter().flatten().any(|rule| {
                (rule.require_status_check || !needs_check)
                    && rg_git::protocol::receive_pack::ref_matches_rejection_pattern(
                        &branch,
                        &format!("refs/heads/{}", rule.branch_name),
                    )
            })
        };
        let named = |branch: &String| format!("refs/heads/{branch}");
        let of_pull_requests = open
            .iter()
            .filter(|pr| is_ruled(pr.repo_id, &pr.base_branch, true))
            .map(|pr| named(&pr.head_branch));
        let required = branches
            .iter()
            .filter(|branch| is_ruled(target.repo_id, branch, true))
            .map(named)
            .chain(of_pull_requests)
            .collect();
        let protected = branches
            .iter()
            .filter(|branch| is_ruled(target.repo_id, branch, false))
            .map(named)
            .collect();
        Ok(Some(Self {
            required,
            protected,
        }))
    }

    fn of(&self, default_ref: &str, refname: &str) -> u8 {
        if refname == default_ref {
            0
        } else if self.required.contains(refname) {
            1
        } else if self.protected.contains(refname) {
            2
        } else {
            3
        }
    }
}

/// Queue the hooks of base branches that merges just moved — under the
/// repository whose branch moved, which for a fork pull request is not the one
/// that received the push.
fn queue_merged_refs(
    cascade: &mut RefUpdateCascade,
    merged: Vec<crate::pull_request::MergedRef>,
    depth: usize,
) {
    for merged_ref in merged {
        cascade.extend(
            merged_ref.repo_id,
            [merged_ref.update],
            depth,
            merged_ref.merged_by,
        );
    }
}

/// Whether the pull requests of a move nobody can be named for may start a
/// pipeline: not for a branch an agent run writes, whose workflow files are the
/// agent's, and not for one a mirror brought from its upstream.
async fn may_run_ci_for_unknown_mover(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    update: &RefUpdate,
) -> bool {
    if agent_branch_move(params, target, update).await {
        return false;
    }
    match rg_db::ops::mirror_ops::find_by_repo_id(params.db, target.repo_id).await {
        Ok(mirror) => mirror.is_none(),
        Err(error) => {
            tracing::warn!(
                repo_id = target.repo_id,
                error = %format!("{error:#}"),
                "cannot tell whether a repository is a mirror; starting no pull request pipeline"
            );
            false
        }
    }
}

/// Point an unborn `HEAD` at the branch a first push actually created.
///
/// `create_repo` writes `HEAD -> refs/heads/<default_branch>` from what the
/// create request asked for, and nothing moved it afterwards. A client whose
/// history lives on another branch — `git push origin master` into a repository
/// created with `main`, which is every repository imported by hand from an
/// older tree — therefore left the repository holding a full history behind an
/// `HEAD` that still named a branch with no commits. Every read that resolves
/// the default ref then reports the repository as empty: the repository page
/// renders its "push an existing repository" setup screen, `git clone` warns
/// about a nonexistent remote HEAD and checks out nothing, and the archive
/// download has no tree to walk. Nothing anywhere said the branch was simply
/// spelled differently.
///
/// Only a genuinely unborn `HEAD` is adopted. A repository whose default branch
/// has commits keeps it — this never re-points `HEAD` at whatever branch was
/// pushed last, which would let a feature-branch push silently rewrite the
/// repository's default.
///
/// Returns the adopted branch when `HEAD` and the database row both moved, so
/// the caller's later per-ref work compares against the branch that is now the
/// default rather than the one the row carried on entry.
async fn adopt_unborn_head(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    ref_updates: &[RefUpdate],
) -> Option<String> {
    let default_branch = target.default_branch.clone();
    let updates = ref_updates.to_vec();
    let branch = match crate::repo::service::adopt_unborn_default_branch(
        params.db,
        params.repo_root,
        target.repo_id,
        move |path| {
            let advertisement = rg_git::ref_advertisement::collect(path)
                .with_context(|| format!("could not read HEAD at {}", path.display()))?;

            // A readable HEAD with a commit must never be repointed by a feature push.
            if advertisement.head_oid.is_some() {
                return Ok(None);
            }

            // Ignore a branch created and deleted in the same push.
            let created: Vec<&str> = updates
                .iter()
                .filter(|update| update.status == "ok")
                .filter(|update| !is_no_commit(&update.new_sha))
                .filter_map(|update| update.refname.strip_prefix("refs/heads/"))
                .filter(|branch| {
                    advertisement
                        .refs
                        .iter()
                        .any(|(_, refname)| refname == &format!("refs/heads/{branch}"))
                })
                .collect();

            Ok(crate::repo::default_branch::choose(
                &created,
                &default_branch,
            ))
        },
    )
    .await
    {
        Ok(branch) => branch?,
        // Fail closed: an unreadable ref store cannot establish an unborn HEAD.
        Err(error) => {
            tracing::warn!(
                repo_id = target.repo_id,
                path = %target.path.display(),
                error = %format!("{error:#}"),
                "Post-push: could not adopt the first pushed branch as HEAD"
            );
            return None;
        }
    };

    tracing::info!(
        repo_id = target.repo_id,
        from = %target.default_branch,
        to = branch,
        "Post-push: adopted the first pushed branch as the repository default"
    );
    Some(branch)
}

/// Section 5 of the post-push hook: refresh the repository's `code_fts`
/// snapshot when its default branch moves.
///
/// `code_fts` is a copy of one tree at one moment, and nothing used to move it
/// afterwards: the only producers were the `index-repo` CLI command and the AI
/// index endpoint. So `ai_search_code` refused a repository exactly once in its
/// life — the first query, before anyone had indexed it — and from then on kept
/// answering `200` out of a snapshot that drifted further from the tree with
/// every push. Files deleted a hundred commits ago were still findable, files
/// added since were not, and nothing anywhere said so (card_a1237efc85b7).
///
/// **Refresh, not build.** A repository with no snapshot is left without one:
/// indexing reads every blob of the tree and stores its text a second time, and
/// an instance where nobody uses AI code search should not pay that on every
/// push to every repository. Taking the first snapshot stays an explicit act
/// (`POST /ai/repos/{owner}/{name}/index`, or `plombir-git index-repo`); what this
/// fixes is that the act used to be permanent.
///
/// **Incremental.** The refresh diffs the published tree against the new one
/// and rewrites only the paths that changed, in one short transaction; a whole
/// rebuild is the fallback, written in chunks under a key readers do not see
/// until it is complete (card_cfaccf4c5241). Before that, every push re-read
/// the whole tree and rewrote it in ONE transaction that held SQLite's only
/// write lock for the duration — every other writer of the instance waited.
///
/// Detached onto the run's tracker rather than awaited, for the same reason the
/// watch fan-out is: a tree walk has no business delaying the CI trigger of the
/// next ref in the same push. Tracked rather than bare-spawned so a
/// SIGTERM in the next second cannot sever it silently.
fn refresh_code_index_for_push(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    update: &RefUpdate,
) {
    let Some(branch) = update.refname.strip_prefix("refs/heads/") else {
        return;
    };
    if branch != target.default_branch {
        return;
    }

    // A deleted default branch has no tree to index. Leaving the previous
    // snapshot in place is the same answer `index_repository` gives for a
    // failed traversal, and the repository is in a state where every other
    // read of it is empty too.
    if is_no_commit(&update.new_sha) {
        return;
    }

    let db = params.db.clone();
    let db_write = params.write_pool.unwrap_or(params.db).clone();
    let repo_root = params.repo_root.to_path_buf();
    let repo_id = target.repo_id;
    let ref_name = target.default_branch.clone();

    params.delivery_tracker.spawn(async move {
        // Waits for a rename under way.
        if resolve_hook_target(&db, &repo_root, repo_id)
            .await
            .is_none()
        {
            return;
        }
        let held = crate::repo::reading::hold_directory_of(&db, &repo_root, repo_id).await;
        let directory = match held {
            Ok(directory) => directory,
            Err(error) => {
                let error = format!("{error:#}");
                tracing::error!(
                    repo_id,
                    error,
                    "Post-push: no directory to index for code search"
                );
                return;
            }
        };
        let source = CodeSource::of_repository(&repo_root, &directory);
        let indexer = CodeIndexer::new(db).with_write_pool(db_write);
        match indexer.refresh_repository(repo_id, source, &ref_name).await {
            // Never indexed — see "refresh, not build" above.
            Ok(None) => {}
            Ok(Some(indexed_files)) => tracing::info!(
                repo_id,
                indexed_files,
                "Post-push: code search index refreshed"
            ),
            // It was renamed, transferred or deleted while it was read.
            Err(error) if error.is::<crate::error::TryAgain>() => tracing::info!(
                repo_id,
                "Post-push: the repository was moved meanwhile; code search keeps answering \
                 out of the previous snapshot until the next push or an explicit re-index"
            ),
            // The push is already accepted and the previous snapshot survives a
            // failed refresh intact, so this is the only place an operator
            // learns that code search is now answering out of a stale one.
            //
            // `error!` and not `warn!`: the refresh no longer gives up on a
            // third of a second of contention — each of its writes keeps trying
            // for `rg_db::contention::BULK_WRITE_BUDGET` (card_0b936c68e1ea), so
            // reaching this arm means the database stayed unwritable for half a
            // minute or the failure was never contention at all. Neither is
            // routine, and nothing else will retry: the next refresh happens on
            // the next push, which may be days away, so the remedy has to be in
            // the line an operator reads.
            Err(error) => tracing::error!(
                repo_id,
                error = %format!("{error:#}"),
                "Post-push: code search index refresh failed; code search keeps answering out of \
                 the previous snapshot until the next push or an explicit re-index of this \
                 repository"
            ),
        }
    });
}

const OPEN_PR_HEAD_REFRESH_ATTEMPTS: usize = 4;

#[derive(Default)]
struct OpenPrHeadSync {
    open_prs: Vec<rg_db::entities::pull_request::Model>,
    head_sha: Option<String>,
    unheld: HashSet<i64>,
    /// The rows this run moved, and nobody else, with the heads they had.
    moved: HashMap<i64, Option<String>>,
}

/// Which of the pull requests that a move brings to a new head get their pipeline.
enum PullRequestRuns<'a> {
    None,
    All,
    /// As many as the push that made the move may still start.
    Within(&'a mut crate::ci::PushPipelines),
}

impl<'a> PullRequestRuns<'a> {
    /// The merges of this server that a push leads to are not held to its limit, nor is
    /// a catch-up, which follows moves of many pushes.
    fn of_move(
        is_wanted: bool,
        origin: RefMoveOrigin,
        depth: usize,
        pipelines: &'a mut crate::ci::PushPipelines,
    ) -> Self {
        if !is_wanted {
            Self::None
        } else if origin == RefMoveOrigin::Push && depth == 0 {
            Self::Within(pipelines)
        } else {
            Self::All
        }
    }
}

/// What following a branch did for the pull requests opened from it.
#[derive(Default)]
struct SynchronizedPullRequests {
    /// The base branches merges of them moved.
    merged: Vec<crate::pull_request::MergedRef>,
    /// The ones still at their old head: the new one could not be kept.
    unheld: HashSet<i64>,
}

/// Reconcile the PR rows with the branch ref that exists *now*, not merely the
/// ref move that caused this hook task.
///
/// Hook tasks are detached from the push response and can finish out of order.
/// The database primitive protects each stale snapshot with CAS; this loop then
/// re-reads the Git ref so the newer transition retries when an older transition
/// happened to win the first write. Conversely, a delayed older hook observes
/// the newer ref and converges on it instead of retrying its obsolete SHA.
///
/// A catch-up is the exception. The hooks of the push that moved the branch on
/// announce its commit whether or not they find the rows there already, so a
/// catch-up that brought them to it would have it announced and run twice. It
/// only takes back what it did itself: a row it has just moved away from the very head
/// the branch is at again, or from none if the branch is gone. The hooks of that push
/// may have found the row right, and that head has been announced to it.
///
/// `before_move` is for a test to have the branch moved on right before a row is.
async fn synchronize_open_pr_heads(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    branch_name: &str,
    update: &RefUpdate,
    mover: HeadMover,
    before_move: &(dyn Fn() + Sync),
) -> anyhow::Result<OpenPrHeadSync> {
    let superseded = |head: &Option<String>| {
        mover == HeadMover::Unknown && head.as_deref() != Some(update.new_sha.as_str())
    };
    // One that is being merged is looked at again later: a merge that does not take
    // place leaves it open, at the head it had. Asked before the open ones are read as
    // well as after, because it may be over in between.
    let merging_from_branch = || async {
        let merging = rg_db::ops::pull_request_ops::list_merging_with_head(
            params.db,
            target.repo_id,
            branch_name,
        )
        .await?;
        anyhow::Ok(merging.into_iter().map(|pr| pr.id).collect::<HashSet<_>>())
    };
    let mut moved: HashMap<i64, Option<String>> = HashMap::new();
    for attempt in 1..=OPEN_PR_HEAD_REFRESH_ATTEMPTS {
        let merging = merging_from_branch().await?;
        let path = target.path.clone();
        let branch = branch_name.to_string();
        let head_before =
            crate::blocking::run_blocking_git("read PR head before refresh", move || {
                crate::repo::service::try_get_branch_sha(&path, &branch)
            })
            .await?;
        let is_way_back = superseded(&head_before);
        if is_way_back && !moved.values().any(|was| *was == head_before) {
            return Ok(OpenPrHeadSync::default());
        }
        let is_wanted = |pr: &rg_db::entities::pull_request::Model| {
            !is_way_back
                || (moved.get(&pr.id) == Some(&head_before)
                    && pr.head_sha.as_deref() == Some(update.new_sha.as_str()))
        };
        let new_head = head_before.as_deref();
        let refreshed = crate::pull_request::fork_source::refresh_open_heads(
            params.db,
            target.repo_id,
            branch_name,
            head_before.as_deref(),
            |pr| async move {
                if !is_wanted(&pr) {
                    return Ok(crate::pull_request::HeadConsent::Superseded);
                }
                let consent =
                    hold_head_of_branch(params, target, pr, update, mover, new_head).await?;
                before_move();
                Ok(consent)
            },
        )
        .await?;
        if is_way_back {
            moved.retain(|pr_id, _| !refreshed.moved.contains_key(pr_id));
        } else {
            moved.extend(refreshed.moved);
        }
        #[cfg(test)]
        standstill::at(standstill::Place::RowsMoved).await;
        let path = target.path.clone();
        let branch = branch_name.to_string();
        let head_after =
            crate::blocking::run_blocking_git("read PR head after refresh", move || {
                crate::repo::service::try_get_branch_sha(&path, &branch)
            })
            .await?;
        #[cfg(test)]
        standstill::at(standstill::Place::BranchSeen).await;
        if superseded(&head_after) {
            let is_from_there = |pr_id| moved.get(pr_id) == Some(&head_after);
            let is_left_behind = refreshed.open_prs.iter().any(|pr| {
                is_from_there(&pr.id) && pr.head_sha.as_deref() == Some(update.new_sha.as_str())
            });
            if is_left_behind || refreshed.unheld.iter().any(is_from_there) {
                continue;
            }
            return Ok(OpenPrHeadSync::default());
        }
        let mismatched_rows = refreshed
            .open_prs
            .iter()
            .filter(|pr| pr.head_sha.as_deref() != head_after.as_deref())
            .count();

        if refreshed.stale_rows > 0 {
            tracing::warn!(
                repo_id = target.repo_id,
                branch = %branch_name,
                attempt,
                stale_rows = refreshed.stale_rows,
                "post-push PR head refresh was overtaken by another"
            );
        }

        if head_before == head_after && mismatched_rows == 0 {
            let mut unheld = refreshed.unheld;
            unheld.extend(merging);
            unheld.extend(merging_from_branch().await?);
            for pr in &refreshed.open_prs {
                unheld.remove(&pr.id);
            }
            return Ok(OpenPrHeadSync {
                open_prs: refreshed.open_prs,
                head_sha: head_after,
                unheld,
                moved,
            });
        }

        tracing::debug!(
            repo_id = target.repo_id,
            branch = %branch_name,
            attempt,
            mismatched_rows,
            head_before = ?head_before,
            head_after = ?head_after,
            "post-push PR head refresh observed concurrent movement; retrying"
        );
    }

    anyhow::bail!(
        "open PR heads for branch '{branch_name}' did not converge after \
         {OPEN_PR_HEAD_REFRESH_ATTEMPTS} compare-and-swap attempts"
    )
}

/// Where a test has the run it started stand still, to do something meanwhile.
#[cfg(test)]
mod standstill {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use tokio::sync::Notify;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Place {
        /// The rows are moved, and the branch is not looked at again yet.
        RowsMoved,
        /// The branch is looked at again, and nothing is made of it yet.
        BranchSeen,
    }

    tokio::task_local! {
        static HERE: Arc<Standstill>;
    }

    pub struct Standstill {
        place: Place,
        was_there: AtomicBool,
        reached: Notify,
        go_on: Notify,
    }

    impl Standstill {
        pub fn new(place: Place) -> Arc<Self> {
            Arc::new(Self {
                place,
                was_there: AtomicBool::new(false),
                reached: Notify::new(),
                go_on: Notify::new(),
            })
        }

        /// Run `work`, and `meanwhile` while it stands still. It goes on after that.
        pub async fn run<T>(
            self: Arc<Self>,
            work: impl std::future::Future<Output = ()>,
            meanwhile: impl std::future::Future<Output = T>,
        ) -> T {
            let ((), done) = tokio::join!(HERE.scope(self.clone(), work), async {
                tokio::time::timeout(std::time::Duration::from_secs(30), self.reached.notified())
                    .await
                    .unwrap_or_else(|_| panic!("the run never got to {:?}", self.place));
                let done = meanwhile.await;
                self.go_on.notify_one();
                done
            });
            done
        }
    }

    /// Stand still if this is the place, the first time the run comes by.
    pub async fn at(place: Place) {
        let Ok(here) = HERE.try_with(Arc::clone) else {
            return;
        };
        if here.place == place && !here.was_there.swap(true, Ordering::SeqCst) {
            here.reached.notify_one();
            here.go_on.notified().await;
        }
    }
}

/// What [`crate::pull_request::refresh_open_heads`] asks before it moves the row
/// of `pr` to `new_head`, which the branch was found at.
///
/// That was before the row was read. In between a newer push may have moved both,
/// and the row would be taken back to this one: a swap that expects the newer head
/// has nothing against it. So the branch is read once more. If it still is where it
/// was, no row read before is ahead of it.
async fn hold_head_of_branch<'a>(
    params: &PostPushParams<'a>,
    target: &HookTarget,
    pr: rg_db::entities::pull_request::Model,
    update: &RefUpdate,
    mover: HeadMover,
    new_head: Option<&str>,
) -> anyhow::Result<crate::pull_request::HeadConsent<'a>> {
    use crate::pull_request::HeadConsent;

    let (path, branch) = (target.path.clone(), pr.head_branch.clone());
    let now = crate::blocking::run_blocking_git("read PR head before its row", move || {
        crate::repo::service::try_get_branch_sha(&path, &branch)
    })
    .await?;
    if now.as_deref() != new_head {
        return Ok(HeadConsent::Superseded);
    }
    // Asked after the branch was read: if it still is where it was read, that was
    // the branch of this repository, and not of another one that took its name.
    let place = read_hook_target(params.db, params.repo_root, target.repo_id).await?;
    if place.is_none_or(|place| place.path != target.path) {
        anyhow::bail!("the repository was moved while its branch was read");
    }
    // Without a branch there is nothing to merge. Whoever brings it back is asked
    // about then.
    let Some(new_head) = new_head else {
        return Ok(HeadConsent::Stands);
    };
    crate::pull_request::held_commits::follow_with(params.db, params.repo_root, &pr, new_head)
        .await?;
    Ok(HeadConsent::of(
        unconsented_head_move(params, target, &pr, update, mover, new_head).await,
        params.repo_root,
    ))
}

/// Section 0 of the post-push hook (branch updates only): synchronise the open
/// pull requests of the branch and emit the protected-branch acceptance audit
/// log. See [`synchronize_pull_requests`].
#[allow(
    clippy::too_many_arguments,
    reason = "one ref move and what it owes its pull requests"
)]
async fn post_push_branch_maintenance(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    branch_name: &str,
    update: &RefUpdate,
    sender_id: Option<i64>,
    pull_request_runs: PullRequestRuns<'_>,
    mover: HeadMover,
    may_merge: bool,
) -> SynchronizedPullRequests {
    let synchronized = synchronize_pull_requests(
        params,
        target,
        branch_name,
        update,
        sender_id,
        pull_request_runs,
        mover,
        None,
        may_merge,
    )
    .await;
    match rg_db::ops::protected_branch_ops::find_by_repo_and_branch(
        params.db,
        target.repo_id,
        branch_name,
    )
    .await
    {
        Ok(Some(_protection)) => {
            tracing::info!(
                branch = %branch_name,
                "Post-push: protected branch update accepted by pre-receive rules"
            );
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "Failed to check branch protection");
        }
        _ => {}
    }
    synchronized
}

/// Bring the open pull requests of a branch to its current head, run the
/// auto-merge / merge-queue evaluations for that commit, and report the
/// base-branch moves the merges it performed produced, so the caller can run
/// this same hook run over them (card_87c4912c51ed).
///
/// `pull_request_runs` is `None` for a move a mirror pass made: the pull
/// requests are still synchronised and evaluated, but the upstream's workflows
/// are not run on this instance (see [`RefMoveOrigin::MirrorPass`]).
///
/// The merge consent people gave a pull request goes together with its old head
/// when the move is one that consent does not cover — see
/// [`unconsented_head_move`] and [`crate::pull_request::HeadConsent`].
///
/// `only` narrows it to the pull requests an earlier pass over the same move
/// left behind, and to those this one moves; the others have had their webhook and
/// their pipeline.
///
/// Without `may_merge` nothing is merged, whatever the new head allows.
///
/// A move nobody can name the maker of was found by looking, and several may be
/// looking. Only the run that moved a pull request's row announces it then.
#[allow(
    clippy::too_many_arguments,
    reason = "one ref move, what it owes its pull requests, and which of them"
)]
async fn synchronize_pull_requests(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    branch_name: &str,
    update: &RefUpdate,
    sender_id: Option<i64>,
    pull_request_runs: PullRequestRuns<'_>,
    mover: HeadMover,
    only: Option<&HashSet<i64>>,
    may_merge: bool,
) -> SynchronizedPullRequests {
    let is_triggering = !matches!(pull_request_runs, PullRequestRuns::None);
    let mut outcome = SynchronizedPullRequests::default();
    let synchronize = |target| async move {
        synchronize_open_pr_heads(params, target, branch_name, update, mover, &|| {}).await
    };
    let mut synchronized = synchronize(target).await;
    // Once more where it is now. What was moved before stays this run's.
    let moved_on = moved_since(params, target).await;
    let target = moved_on.as_ref().unwrap_or(target);
    if moved_on.is_some() {
        synchronized = match (synchronized, synchronize(target).await) {
            (Ok(before), Ok(mut now)) => {
                now.moved.extend(before.moved);
                Ok(now)
            }
            // The rows it has moved are at their new head, and nobody else tells of
            // that.
            (Ok(before), Err(error)) => {
                tracing::warn!(
                    repo_id = target.repo_id,
                    branch = %branch_name,
                    error = %format!("{error:#}"),
                    "the pull requests of a branch could not be read again after a rename"
                );
                Ok(before)
            }
            (Err(_), now) => now,
        };
    }
    match synchronized {
        Ok(mut synchronized) => {
            if let Some(only) = only {
                // The others had their run, unless this one is what moved them: they
                // were opened since, or their source came back.
                let moved = &synchronized.moved;
                synchronized
                    .open_prs
                    .retain(|pr| only.contains(&pr.id) || moved.contains_key(&pr.id));
                synchronized.unheld.retain(|pr_id| only.contains(pr_id));
            }
            outcome.unheld = std::mem::take(&mut synchronized.unheld);
            if mover == HeadMover::Unknown {
                let moved = &synchronized.moved;
                if moved.is_empty() {
                    return outcome;
                }
                // Whichever server moved a row withdrew the consent that does not
                // cover its new head in the same transaction, so the merges can be
                // evaluated below for every pull request at this head.
                synchronized
                    .open_prs
                    .retain(|pr| moved.contains_key(&pr.id));
            }
            let protocol_head = (!is_no_commit(&update.new_sha)).then_some(update.new_sha.as_str());
            if protocol_head != synchronized.head_sha.as_deref() {
                tracing::warn!(
                    repo_id = target.repo_id,
                    branch = %branch_name,
                    hook_head = ?protocol_head,
                    current_head = ?synchronized.head_sha,
                    "post-push PR maintenance reconciled a delayed ref move to the current branch head"
                );
            }

            if let Some(head_sha) = synchronized.head_sha.as_deref() {
                if update.old_sha != update.new_sha && protocol_head == Some(head_sha) {
                    let pools = params.pools();
                    for pr in &synchronized.open_prs {
                        // An event of the repository the pull request is in, as
                        // opening and closing it are. `target` may be a fork,
                        // which nobody told about its base's pull requests.
                        if let Err(error) = crate::webhook::service::trigger_pr_synchronize(
                            &pools, pr, head_sha, sender_id,
                        )
                        .await
                        {
                            tracing::warn!(repo_id = pr.repo_id, pr_number = pr.number, error = %format!("{error:#}"), "failed to trigger PR synchronize webhook");
                        }
                    }
                }
                // The `pull_request` half of the event pair a forge emits for a
                // branch that has an open PR on it: the push gets its own `push`
                // pipeline below, and every PR this branch heads has been
                // synchronised and owes a pipeline of its own. Nothing produced
                // that event before card_074d93bfe327, so `on: pull_request`
                // selected workflows that never ran.
                //
                // The condition is the *ref move* this run is processing, not
                // "did the UPDATE above change a row": a server-side path may
                // have advanced the PR itself before handing the move over
                // (`advance_open_head_sha`, the applied-suggestion path), and
                // keying on the row would silently skip exactly those. Repeats
                // are bounded by the cascade's own `seen` set, which drops a
                // `(repo, refname, new_sha)` it has already handled. A catch-up
                // follows no ref move of its own; it has been narrowed to the
                // rows it changed above.
                let mut within = match pull_request_runs {
                    PullRequestRuns::Within(pipelines) => Some(pipelines),
                    PullRequestRuns::None | PullRequestRuns::All => None,
                };
                if is_triggering && update.old_sha != update.new_sha {
                    for pr in &synchronized.open_prs {
                        crate::pull_request::ci::trigger_within_best_effort(
                            params.db,
                            params.repo_root,
                            pr,
                            Some(crate::pull_request::ci::PR_ACTION_SYNCHRONIZE),
                            params.started_by(sender_id),
                            &params.pipeline_ci(),
                            within.as_deref_mut(),
                        )
                        .await;
                    }
                }
                if may_merge {
                    outcome.merged = evaluate_merges_for_head_commit(
                        params.db,
                        params.repo_root,
                        target.repo_id,
                        head_sha,
                        &params.pipeline_ci(),
                    )
                    .await;
                } else {
                    tracing::warn!(
                        repo_id = target.repo_id,
                        branch = %branch_name,
                        head_sha,
                        "a chain of merges has reached its longest; what this head allows to be \
                         merged is left to the next regular pass"
                    );
                }
            }
        }
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "failed to refresh PR head SHA after push")
        }
    }
    outcome
}

/// Why moving `pr`'s head to `new_head`, the commit its branch is at now, withdraws
/// the merge consent given for the old head, or `None` when it does not.
///
/// `update` and `mover` are the move this run follows. A run that comes late finds
/// the branch at the commit of a later push and brings that one to the pull
/// request; whose it is, the record of the pushes tells. So it does for a catch-up,
/// which knows of no push.
async fn unconsented_head_move(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    pr: &rg_db::entities::pull_request::Model,
    update: &RefUpdate,
    mover: HeadMover,
    new_head: &str,
) -> Option<crate::pull_request::UnconsentedHeadMove> {
    use crate::pull_request::{recorded_head_move, unconsented_head_move};

    if mover != HeadMover::Unknown && update.new_sha == new_head {
        let attempt = (mover == HeadMover::AgentRun)
            .then_some(params.origin.agent_run_attempt_id)
            .flatten();
        return unconsented_head_move(params.db, pr, target.repo_id, params.pusher_id, attempt)
            .await;
    }
    recorded_head_move(
        params.db,
        pr,
        target.repo_id,
        &update.refname,
        new_head,
        mover == HeadMover::Unknown,
    )
    .await
}

/// Whether `update` moved a ref under the write prefix of one of the
/// repository's agent runs.
///
/// Fails closed: when the prefixes cannot be read the push starts no pipeline,
/// since starting one could hand an agent's workflow files the repository's
/// secrets. The move itself has already committed and is not affected.
async fn agent_branch_move(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    update: &RefUpdate,
) -> bool {
    match crate::pull_request::ci::ref_under_agent_write_prefix(
        params.db,
        target.repo_id,
        &update.refname,
    )
    .await
    {
        Ok(under) => under,
        Err(error) => {
            tracing::warn!(
                repo_id = target.repo_id,
                refname = %update.refname,
                error = %format!("{error:#}"),
                "CI gate: cannot read the agent runs' write prefixes; starting no push pipeline"
            );
            true
        }
    }
}

/// Whether `update` moved a branch that holds code from outside the repository
/// to a commit nobody approved for CI ([`crate::pull_request::external_head`]).
///
/// Fails closed, for the reason [`agent_branch_move`] does.
async fn external_code_move(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    update: &RefUpdate,
) -> bool {
    let held = async {
        let repository = rg_db::ops::repo_ops::find_by_id(params.db, target.repo_id)
            .await?
            .context("the repository is gone")?;
        crate::pull_request::external_head::is_held(
            params.db,
            &repository,
            &update.refname,
            &update.new_sha,
        )
        .await
    };
    held.await.unwrap_or_else(|error: anyhow::Error| {
        tracing::warn!(
            repo_id = target.repo_id,
            refname = %update.refname,
            error = %format!("{error:#}"),
            "CI gate: cannot tell whether this branch holds imported code; starting no push pipeline"
        );
        true
    })
}

/// A move that comes after its push has started as many pipelines as it may: say so in
/// `pipelines` if [`trigger_ci_for_push`] would have left one. A branch with an open pull
/// request gets a failed pipeline then, for a merge to wait for its checks.
async fn leave_out_of_push(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    update: &RefUpdate,
    sender_id: Option<i64>,
    pipelines: &mut crate::ci::PushPipelines,
) {
    if update.new_sha == crate::ci::NO_COMMIT {
        return;
    }
    let is_of_pull_request = is_head_of_open_pull_request(params.db, target, update).await;
    if !is_of_pull_request && !pipelines.may_look_up() {
        pipelines.leave_out_unknown();
        return;
    }
    let was_to_start = params
        .ci_engine
        .would_start_pipeline_async(crate::ci::WorkflowEventQuery {
            repo_path: &target.path,
            commit_sha: &update.new_sha,
            event: "push",
            event_action: None,
            ref_name: &update.refname,
            base_branch: None,
            previous_sha: Some(&update.old_sha),
        })
        .await;
    if let Err(error) = &was_to_start {
        tracing::warn!(
            repo_id = target.repo_id,
            refname = %update.refname,
            error = %format!("{error:#}"),
            "CI gate: cannot tell whether this move was to start a pipeline"
        );
    }
    match was_to_start {
        Ok(false) => {}
        _ if is_of_pull_request => {
            let failure = push_failure_params(params, target, update, sender_id);
            if let Err(error) = pipelines.fail(failure).await {
                tracing::error!(
                    repo_id = target.repo_id,
                    refname = %update.refname,
                    error = %format!("{error:#}"),
                    "it could not be recorded that the branch of a pull request got no pipeline"
                );
            }
        }
        Ok(true) => pipelines.leave_out(&update.refname),
        Err(_) => pipelines.leave_out_unknown(),
    }
}

/// Whether a pull request of this repository is open from the branch that moved. Yes
/// when that cannot be read.
async fn is_head_of_open_pull_request(
    db: &DatabaseConnection,
    target: &HookTarget,
    update: &RefUpdate,
) -> bool {
    let Some(branch) = update.refname.strip_prefix("refs/heads/") else {
        return false;
    };
    match rg_db::ops::pull_request_ops::list_open_with_head(db, target.repo_id, branch).await {
        Ok(open) => open.iter().any(|pr| pr.repo_id == target.repo_id),
        Err(error) => {
            tracing::warn!(
                repo_id = target.repo_id,
                refname = %update.refname,
                error = %format!("{error:#}"),
                "it could not be read whether a branch has an open pull request"
            );
            true
        }
    }
}

/// What a failed pipeline of a push is written with: the values that its successful
/// trigger hands the engine, for a retry to be filtered the way the push was, not the
/// way the repository stands whenever someone presses the button.
fn push_failure_params<'a>(
    params: &'a PostPushParams<'_>,
    target: &HookTarget,
    update: &'a RefUpdate,
    sender_id: Option<i64>,
) -> crate::ci::ConfigurationFailureParams<'a> {
    crate::ci::ConfigurationFailureParams {
        db: params.db,
        write_pool: params.write_pool,
        notifier: params.notifier,
        repo_id: target.repo_id,
        commit_sha: &update.new_sha,
        ref_name: &update.refname,
        trigger_type: "push",
        by: params.started_by(sender_id),
        base_branch: None,
        head_branch: None,
        previous_sha: Some(&update.old_sha),
        schedule: None,
    }
}

/// What became of the pipeline of a push.
enum PushPipeline {
    Started(i64),
    /// Nothing in the commit is for this push.
    NotWanted,
    /// Whether it wants one could not be read.
    Unreadable(anyhow::Error),
    Refused(anyhow::Error),
}

/// Start the pipeline that the commit of `update` wants, read where `target` is.
async fn start_push_pipeline(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    update: &RefUpdate,
    sender_id: Option<i64>,
) -> PushPipeline {
    let has_ci_config = params
        .ci_engine
        .has_ci_config_checked_async(&target.path, &update.new_sha)
        .await;
    match has_ci_config {
        Ok(true) => {}
        Ok(false) => return PushPipeline::NotWanted,
        Err(error) => return PushPipeline::Unreadable(error),
    }
    let started = params.ci_engine.trigger_pipeline_sent_by(
        crate::ci::TriggerPipelineParams {
            by_hand: false,
            db: params.db,
            repo_root: params.repo_root,
            repo_path: &target.path,
            repo_id: target.repo_id,
            commit_sha: &update.new_sha,
            ref_name: &update.refname,
            trigger_type: "push",
            event_action: None,
            // A push targets no branch other than the one it moves.
            base_branch: None,
            head_branch: None,
            // Where the ref stood before this push — the other half of what a
            // `paths:` filter needs. This is the one producer that knows it.
            previous_sha: Some(&update.old_sha),
            inputs: None,
            // The transport knows who pushed, and every other trigger path
            // records its actor, so a push pipeline had no reason to be the one
            // anonymous row in the table — `triggered_by` was hardcoded `None`
            // even when the push was authenticated.
            triggered_by: params.pusher_id,
            docker_enabled: params.docker_enabled,
            external_runners: params.external_runners,
            allow_host_runner: params.allow_host_runner,
            jwt_secret: params.jwt_secret,
            encryption_key: params.encryption_key,
            external_url: params.external_url,
            schedule: None,
        },
        sender_id,
    );
    match started.await {
        Ok(pipeline_id) => PushPipeline::Started(pipeline_id),
        Err(error) if error.is::<crate::ci::NoMatchingCiJobs>() => {
            tracing::info!(
                ref_name = %update.refname,
                "CI config selected no jobs for this push"
            );
            PushPipeline::NotWanted
        }
        // Another one for the same push would run everything twice.
        Err(error) => match error.downcast_ref::<crate::ci::PipelineNotStarted>() {
            Some(&crate::ci::PipelineNotStarted { pipeline_id }) => {
                tracing::warn!(
                    repo_id = target.repo_id,
                    pipeline_id,
                    ref_name = %update.refname,
                    error = %format!("{error:#}"),
                    "the CI pipeline of a push is recorded, but could not be started"
                );
                PushPipeline::Started(pipeline_id)
            }
            None => PushPipeline::Refused(error),
        },
    }
}

/// Section 1 of the post-push hook: trigger a CI pipeline when a
/// `.plombir-git-ci.yml` is present at the pushed commit, then fan out the
/// real-time owner notification and the optional SMTP email.
///
/// Whether there is a pipeline now, be it the one that failed on its configuration.
/// `target` is where the repository is after that: nobody comes back for a push
/// whose pipeline was missed because of a rename.
///
/// `sender_id` is whose the move is, as every webhook about it says.
async fn trigger_ci_for_push(
    params: &PostPushParams<'_>,
    target: &mut HookTarget,
    update: &RefUpdate,
    sender_id: Option<i64>,
) -> bool {
    let mut pipeline = start_push_pipeline(params, target, update, sender_id).await;
    let was_read = !matches!(pipeline, PushPipeline::Unreadable(_));
    let is_missed = !was_read || matches!(pipeline, PushPipeline::Refused(_));
    if is_missed && !is_no_commit(&update.new_sha) {
        let now = resolve_hook_target(params.db, params.repo_root, target.repo_id).await;
        // A rename that was given up leaves it where it was.
        if let Some(now) = now.filter(|now| !was_read || now.path != target.path) {
            *target = now;
            pipeline = start_push_pipeline(params, target, update, sender_id).await;
        }
    }
    let target = &*target;
    let pipeline_id = match pipeline {
        PushPipeline::Started(pipeline_id) => pipeline_id,
        PushPipeline::NotWanted => return false,
        PushPipeline::Unreadable(error) => {
            tracing::warn!(
                repo = %target.path.display(),
                "CI gate: cannot open repository, treating the commit as having no CI config: {error:#}"
            );
            return false;
        }
        PushPipeline::Refused(error) => {
            let published = crate::ci::publish_configuration_failure(
                push_failure_params(params, target, update, sender_id),
                &error,
            )
            .await;
            match &published {
                Ok(Some(pipeline_id)) => tracing::warn!(
                    pipeline_id,
                    error = %format!("{error:#}"),
                    "CI configuration was rejected after the push committed; recorded a failed pipeline"
                ),
                Ok(None) => tracing::warn!(
                    error = %format!("{error:#}"),
                    "failed to trigger CI pipeline"
                ),
                Err(record_error) => tracing::warn!(
                    trigger_error = %format!("{error:#}"),
                    error = %format!("{record_error:#}"),
                    "CI configuration was rejected after the push committed, but its failed pipeline could not be recorded"
                ),
            }
            return matches!(published, Ok(Some(_)));
        }
    };

    if compensate_pipeline_created_after_ref_deletion(params, target, update, pipeline_id).await {
        return true;
    }

    tracing::info!(pipeline_id, "CI pipeline triggered");

    let Some(owner_id) = target.personal_owner_id else {
        return true;
    };
    // Push real-time notification to repo owner
    params.notify(
        owner_id,
        "ci_triggered",
        serde_json::json!({
            "pipeline_id": pipeline_id,
            "repo": format!("{}/{}", target.owner, target.name),
            "ref": update.refname,
            "commit": update.new_sha,
        }),
    );

    // Durable channel jobs were inserted with the successful pipeline graph.
    true
}

fn ref_kind(ref_name: &str) -> Option<&'static str> {
    if ref_name.starts_with("refs/heads/") {
        Some("branch")
    } else if ref_name.starts_with("refs/tags/") {
        Some("tag")
    } else {
        None
    }
}

fn git_ref_exists(repo_path: &Path, ref_name: &str) -> anyhow::Result<bool> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    repo.try_find_reference(ref_name)
        .with_context(|| format!("failed to look up {ref_name} in repository: {repo_path:?}"))
        .map(|reference| reference.is_some())
}

async fn cancel_deleted_ref_pipeline(
    db: &DatabaseConnection,
    repo_id: i64,
    pipeline_id: i64,
    ref_name: &str,
    ref_kind: &str,
) {
    match rg_db::ops::pipeline_ops::cancel_pipeline_chain(db, pipeline_id).await {
        Ok(true) => tracing::info!(
            repo_id,
            pipeline_id,
            ref_name,
            ref_kind,
            "canceled CI work for a deleted git ref"
        ),
        // Another completion/cancellation won before the transaction ran.
        Ok(false) => {}
        Err(error) => tracing::warn!(
            repo_id,
            pipeline_id,
            ref_name,
            ref_kind,
            error = %format!("{error:#}"),
            "deleted git ref left CI work running"
        ),
    }
}

/// Close the other half of deleted-ref cancellation.
///
/// The deletion hook cancels every pipeline it can see. A delayed producer can
/// still return from `trigger_pipeline` after that query, so it must check the
/// ref after its rows exist and compensate when the ref is already gone. The
/// two checks overlap every ordering: deletion either sees the new pipeline, or
/// this producer sees the deletion. Only absence matters here — advancing a
/// live ref must not silently cancel CI for an earlier distinct commit.
async fn compensate_pipeline_created_after_ref_deletion(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    update: &RefUpdate,
    pipeline_id: i64,
) -> bool {
    let Some(ref_kind) = ref_kind(&update.refname) else {
        return false;
    };
    let is_there = |target: &HookTarget| {
        let (path, ref_name) = (target.path.clone(), update.refname.clone());
        crate::blocking::run_blocking_git("verify CI pipeline ref", move || {
            git_ref_exists(&path, &ref_name)
        })
    };
    let mut answer = is_there(target).await;
    if !matches!(answer, Ok(true)) {
        if let Some(now) = moved_since(params, target).await {
            answer = is_there(&now).await;
        }
    }
    match answer {
        Ok(true) => false,
        Ok(false) => {
            cancel_deleted_ref_pipeline(
                params.db,
                target.repo_id,
                pipeline_id,
                &update.refname,
                ref_kind,
            )
            .await;
            true
        }
        Err(error) => {
            // Uncertainty is not proof of deletion. Keep the accepted push's
            // pipeline and make the failed liveness check visible instead of
            // turning a damaged ref store into destructive false cancellation.
            tracing::warn!(
                repo_id = target.repo_id,
                pipeline_id,
                ref_name = %update.refname,
                ref_kind,
                error = %format!("{error:#}"),
                "could not verify git ref after CI pipeline trigger"
            );
            false
        }
    }
}

/// Cancel active CI work whose branch or tag has just been deleted.
///
/// Branches and tags are deliberately treated alike. A `push` pipeline is
/// recorded against the full ref, and once that ref is gone its verdict has no
/// live subject; leaving it active still hands jobs to runners and can block a
/// later recreation of the same ref through concurrency control. This is
/// best-effort because the receive-pack update has already committed, but a
/// failure is never silent: the common warning below is the operator's grep
/// point for every deleted-ref cancellation failure (card_c7a79e67b001).
async fn cancel_deleted_ref_pipelines(
    db: &DatabaseConnection,
    repo_id: i64,
    ref_name: &str,
    ref_kind: &str,
) {
    let active =
        match rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(db, repo_id, ref_name).await {
            Ok(pipelines) => pipelines,
            Err(error) => {
                tracing::warn!(
                    repo_id,
                    ref_name,
                    ref_kind,
                    error = %format!("{error:#}"),
                    "deleted git ref left CI work running"
                );
                return;
            }
        };

    for pipeline in active {
        cancel_deleted_ref_pipeline(db, repo_id, pipeline.id, ref_name, ref_kind).await;
    }
    let scope = crate::ci_cache::scope_digest(ref_name);
    if let Err(error) = rg_db::ops::ci_retention_ops::expire_cache_scope(db, repo_id, &scope).await
    {
        tracing::warn!(repo_id,ref_name,%error,"could not expire CI caches of the deleted ref");
    }
}

/// Sections 2–3 of the post-push hook: fire the generic `push` webhook, the
/// branch/tag create/delete webhooks, and the real-time push notification.
async fn trigger_push_webhooks(
    params: &PostPushParams<'_>,
    target: &HookTarget,
    update: &RefUpdate,
    sender_id: Option<i64>,
) {
    let repo_id = target.repo_id;
    let webhook_db = params.pools();
    // 2. Trigger push webhook
    let payload = serde_json::json!({
        "ref": update.refname,
        "before": update.old_sha,
        "after": update.new_sha,
        // `full_name` is what the chat formats print after "in"; without it a
        // Slack push message named no repository at all.
        "repository": {
            "owner": target.owner,
            "name": target.name,
            "full_name": format!("{}/{}", target.owner, target.name),
        },
    });

    if let Err(e) = crate::webhook::service::trigger_event_with_tracker(
        &webhook_db,
        repo_id,
        "push",
        sender_id,
        &payload,
        params.delivery_tracker,
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "Failed to trigger push webhook");
    }

    // 3. Trigger branch/tag-specific webhooks
    if let Some(branch_name) = update.refname.strip_prefix("refs/heads/") {
        if is_no_commit(&update.old_sha) {
            // New branch created
            let payload = serde_json::json!({
                "event": "branch.created",
                "ref": branch_name,
                "ref_type": "branch",
            });
            if let Err(e) = crate::webhook::service::trigger_event_with_tracker(
                &webhook_db,
                repo_id,
                "branch.created",
                sender_id,
                &payload,
                params.delivery_tracker,
            )
            .await
            {
                tracing::warn!(
                    "Failed to trigger branch.created webhook for {}: {e}",
                    branch_name
                );
            }
        } else if is_no_commit(&update.new_sha) {
            // Branch deleted
            cancel_deleted_ref_pipelines(params.db, repo_id, &update.refname, "branch").await;
            let payload = serde_json::json!({
                "event": "branch.deleted",
                "ref": branch_name,
                "ref_type": "branch",
            });
            if let Err(e) = crate::webhook::service::trigger_event_with_tracker(
                &webhook_db,
                repo_id,
                "branch.deleted",
                sender_id,
                &payload,
                params.delivery_tracker,
            )
            .await
            {
                tracing::warn!(
                    "Failed to trigger branch.deleted webhook for {}: {e}",
                    branch_name
                );
            }
        }
    } else if let Some(tag_name) = update.refname.strip_prefix("refs/tags/") {
        if is_no_commit(&update.old_sha) {
            // New tag created
            let payload = serde_json::json!({
                "event": "tag.created",
                "ref": tag_name,
                "ref_type": "tag",
            });
            if let Err(e) = crate::webhook::service::trigger_event_with_tracker(
                &webhook_db,
                repo_id,
                "tag.created",
                sender_id,
                &payload,
                params.delivery_tracker,
            )
            .await
            {
                tracing::warn!(
                    "Failed to trigger tag.created webhook for {}: {e}",
                    tag_name
                );
            }
        } else if is_no_commit(&update.new_sha) {
            // Tag deletion is the same lifecycle boundary as branch deletion:
            // active work against the full ref has lost its subject.
            cancel_deleted_ref_pipelines(params.db, repo_id, &update.refname, "tag").await;
            let payload = serde_json::json!({
                "event": "tag.deleted",
                "ref": tag_name,
                "ref_type": "tag",
            });
            if let Err(e) = crate::webhook::service::trigger_event_with_tracker(
                &webhook_db,
                repo_id,
                "tag.deleted",
                sender_id,
                &payload,
                params.delivery_tracker,
            )
            .await
            {
                tracing::warn!(
                    "Failed to trigger tag.deleted webhook for {}: {e}",
                    tag_name
                );
            }
        }
    }

    // Push real-time notification for push event
    if let Some(owner_id) = target.personal_owner_id {
        params.notify(
            owner_id,
            "push",
            serde_json::json!({
                "repo": format!("{}/{}", target.owner, target.name),
                "ref": update.refname,
                "commit": update.new_sha,
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{migrated_memory_database, CapturedLogs};
    use sea_orm::{
        ColumnTrait as _, ConnectionTrait as _, EntityTrait as _, NotSet, QueryFilter as _,
        QueryOrder as _, Set,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::Notify;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    fn moved(refname: &str, new_sha: &str) -> RefUpdate {
        RefUpdate {
            old_sha: "1".repeat(40),
            new_sha: new_sha.to_string(),
            refname: refname.to_string(),
            status: "ok".to_string(),
            message: String::new(),
        }
    }

    struct RecordingPrCi {
        checked_commits: Mutex<Vec<String>>,
    }

    impl RecordingPrCi {
        fn new() -> Self {
            Self {
                checked_commits: Mutex::new(Vec::new()),
            }
        }
    }

    impl CiTrigger for RecordingPrCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            false
        }

        fn has_workflow_for_event(&self, query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            self.checked_commits
                .lock()
                .expect("CI recorder lock")
                .push(query.commit_sha.to_string());
            false
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            unreachable!("the test CI engine reports no pull_request workflow")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    struct RefusingPushCi;

    impl CiTrigger for RefusingPushCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            false
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            Box::pin(async {
                Err(crate::error::invalid_request(
                    "unsupported key `branch` in .gitea/workflows/push.yml",
                ))
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    struct DelayedPushCi {
        delay_first: AtomicBool,
        entered: Notify,
        release: Notify,
        graphs: Mutex<Vec<(String, i64, i64, i64)>>,
    }

    impl DelayedPushCi {
        fn new() -> Self {
            Self {
                delay_first: AtomicBool::new(true),
                entered: Notify::new(),
                release: Notify::new(),
                graphs: Mutex::new(Vec::new()),
            }
        }
    }

    impl CiTrigger for DelayedPushCi {
        fn has_ci_config(&self, _repo_path: &Path, commit_sha: &str) -> bool {
            !commit_sha.chars().all(|character| character == '0')
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            false
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            let delay = self.delay_first.swap(false, Ordering::SeqCst);
            Box::pin(async move {
                if delay {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                    params.db,
                    params.repo_id,
                    params.commit_sha,
                    params.ref_name,
                    params.trigger_type,
                    params.triggered_by,
                )
                .await?;
                let stage =
                    rg_db::ops::pipeline_ops::create_stage(params.db, pipeline.id, "test", 0)
                        .await?;
                let job = rg_db::ops::pipeline_ops::create_job(
                    params.db, stage.id, "test", "echo ok", None, None, None, None, None, None,
                    false, None, None, None,
                )
                .await?;
                self.graphs.lock().expect("push graph recorder").push((
                    params.commit_sha.to_string(),
                    pipeline.id,
                    stage.id,
                    job.id,
                ));
                Ok(pipeline.id)
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    fn git(args: &[&str], cwd: Option<&Path>) -> String {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(args, cwd)
            .expect("run git");
        output.ensure_success().expect("git command succeeds");
        output.stdout_str().trim().to_string()
    }

    async fn deletion_target(
        suffix: &str,
    ) -> (DatabaseConnection, tempfile::TempDir, Arc<HookTarget>) {
        let db = migrated_memory_database().await;
        let (sandbox, target) = target_in(&db, suffix).await;
        (db, sandbox, target)
    }

    async fn target_in(
        db: &DatabaseConnection,
        suffix: &str,
    ) -> (tempfile::TempDir, Arc<HookTarget>) {
        let sandbox = tempfile::tempdir().expect("create deleted-ref sandbox");
        let repo_root = sandbox.path().join("repos");
        let owner = rg_db::ops::user_ops::create_user(
            db,
            &format!("ref-delete-{suffix}"),
            &format!("ref-delete-{suffix}@example.invalid"),
            "",
            "Ref Delete",
        )
        .await
        .expect("create repository owner");
        let repo_name = format!("ref-delete-{suffix}");
        let repo = crate::repo::service::create_repo(
            db, owner.id, &repo_name, None, false, &repo_root, None,
        )
        .await
        .expect("create repository");
        let repo_path = repo_root.join(format!("{}/{repo_name}.git", owner.username));
        let target = Arc::new(HookTarget {
            repo_id: repo.id,
            personal_owner_id: Some(owner.id),
            owner: owner.username,
            name: repo_name,
            path: repo_path,
            default_branch: "main".to_string(),
        });
        (sandbox, target)
    }

    /// A rename moves the directory first and says so in the row last.
    #[tokio::test]
    async fn a_repository_on_the_move_is_found_where_it_arrives() {
        use crate::operation_lock::{take, Subject};

        let (db, _sandbox, target) = deletion_target("on-the-move").await;
        let repo_root = target.path.parent().and_then(Path::parent).unwrap();
        let moving = take(repo_root, Subject::Repository(target.repo_id))
            .await
            .expect("have the repository alone");
        let arrives_at = target.path.with_file_name("moved.git");
        std::fs::rename(&target.path, &arrives_at).expect("move the directory");

        let (found, ()) =
            tokio::join!(resolve_hook_target(&db, repo_root, target.repo_id), async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                rg_db::entities::repository::Entity::update_many()
                    .col_expr(
                        rg_db::entities::repository::Column::Name,
                        sea_orm::sea_query::Expr::value("moved"),
                    )
                    .filter(rg_db::entities::repository::Column::Id.eq(target.repo_id))
                    .exec(&db)
                    .await
                    .expect("say so in the row");
                drop(moving);
            });

        let found = found.expect("it is there");
        assert_eq!((found.name.as_str(), found.path), ("moved", arrives_at));
    }

    async fn active_ref_graph(
        db: &DatabaseConnection,
        repo_id: i64,
        ref_name: &str,
    ) -> (i64, i64, i64) {
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            db,
            repo_id,
            "1111111111111111111111111111111111111111",
            ref_name,
            "push",
            None,
        )
        .await
        .expect("create active pipeline");
        let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "test", 0)
            .await
            .expect("create active stage");
        let job = rg_db::ops::pipeline_ops::create_job(
            db, stage.id, "test", "echo ok", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create active job");
        (pipeline.id, stage.id, job.id)
    }

    async fn run_ref_deletion(db: &DatabaseConnection, target: &HookTarget, ref_name: &str) {
        let ci = RecordingPrCi::new();
        let smtp = None;
        let tracker = crate::task_tracker::TaskTracker::new();
        let repo_root = target
            .path
            .parent()
            .and_then(Path::parent)
            .expect("target path is rooted under owner/repository");
        let params = PostPushParams {
            db,
            repo_root,
            repo_id: target.repo_id,
            pusher_id: None,
            origin: PushOrigin::default(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            notifier: None,
            smtp_config: &smtp,
            ci_engine: &ci,
            external_url: None,
            delivery_tracker: &tracker,
            write_pool: None,
            storage_limits: Default::default(),
        };
        trigger_push_webhooks(
            &params,
            target,
            &RefUpdate {
                old_sha: "1".repeat(40),
                new_sha: "0".repeat(40),
                refname: ref_name.to_string(),
                status: "ok".to_string(),
                message: String::new(),
            },
            None,
        )
        .await;
    }

    async fn graph_statuses(
        db: &DatabaseConnection,
        pipeline_id: i64,
        stage_id: i64,
        job_id: i64,
    ) -> (String, String, String) {
        let pipeline = rg_db::ops::pipeline_ops::get_pipeline(db, pipeline_id)
            .await
            .expect("reload pipeline")
            .expect("pipeline still exists");
        let stage = rg_db::ops::pipeline_ops::get_stage_by_id(db, stage_id)
            .await
            .expect("reload stage")
            .expect("stage still exists");
        let job = rg_db::ops::pipeline_ops::get_job(db, job_id)
            .await
            .expect("reload job")
            .expect("job still exists");
        (pipeline.status, stage.status, job.status)
    }

    /// Security audit PR #11: the push event carries the repository's name,
    /// ref and commit, and went to `owner_id` — on an organization repository
    /// the organization's owner at creation, who may have been removed from
    /// it since. Only a personal repository's owner is told now.
    #[tokio::test(flavor = "current_thread")]
    async fn only_a_personal_repository_owner_hears_about_its_pushes() {
        #[derive(Default)]
        struct Recording(std::sync::Mutex<Vec<(i64, String)>>);
        impl PushNotifier for Recording {
            fn notify(&self, user_id: i64, event_type: &str, _data: serde_json::Value) {
                self.0
                    .lock()
                    .unwrap()
                    .push((user_id, event_type.to_string()));
            }

            fn job_log(&self, _job_id: i64, _log: &str, _replaced: bool) {}
        }

        let (db, _sandbox, personal) = deletion_target("notify-owner").await;
        let repo = rg_db::ops::repo_ops::find_by_id(&db, personal.repo_id)
            .await
            .unwrap()
            .expect("repository");
        assert_eq!(personal_owner(&repo), Some(repo.owner_id));
        let in_org = rg_db::entities::repository::Model {
            org_id: Some(1),
            ..repo
        };
        assert_eq!(
            personal_owner(&in_org),
            None,
            "an organization repository has no personal owner to tell"
        );

        for (target, expected) in [
            (
                personal.clone(),
                vec![(personal.personal_owner_id.unwrap(), "push".to_string())],
            ),
            (
                Arc::new(HookTarget {
                    repo_id: personal.repo_id,
                    personal_owner_id: None,
                    owner: personal.owner.clone(),
                    name: personal.name.clone(),
                    path: personal.path.clone(),
                    default_branch: personal.default_branch.clone(),
                }),
                Vec::new(),
            ),
        ] {
            let recording = Arc::new(Recording::default());
            let notifier: Arc<dyn PushNotifier> = recording.clone();
            let ci = RecordingPrCi::new();
            let smtp = None;
            let tracker = crate::task_tracker::TaskTracker::new();
            let repo_root = target.path.parent().and_then(Path::parent).unwrap();
            let params = PostPushParams {
                db: &db,
                repo_root,
                repo_id: target.repo_id,
                pusher_id: None,
                origin: PushOrigin::default(),
                docker_enabled: false,
                external_runners: false,
                allow_host_runner: false,
                jwt_secret: None,
                encryption_key: None,
                notifier: Some(&notifier),
                smtp_config: &smtp,
                ci_engine: &ci,
                external_url: None,
                delivery_tracker: &tracker,
                write_pool: None,
                storage_limits: Default::default(),
            };
            trigger_push_webhooks(
                &params,
                &target,
                &moved(
                    "refs/heads/main",
                    "0123456789012345678901234567890123456789",
                ),
                None,
            )
            .await;
            assert_eq!(*recording.0.lock().unwrap(), expected);
        }
    }

    /// The push is already committed when CI reads the repository-owned file.
    /// A typed refusal therefore becomes a failed run the committer can inspect
    /// instead of being reduced to the server warning this path used to emit.
    #[tokio::test(flavor = "current_thread")]
    async fn a_push_configuration_refusal_creates_a_visible_failed_pipeline() {
        let (db, _sandbox, target) = deletion_target("config-refusal").await;
        let ci = RefusingPushCi;
        let smtp = None;
        let tracker = crate::task_tracker::TaskTracker::new();
        let repo_root = target
            .path
            .parent()
            .and_then(Path::parent)
            .expect("target path is rooted under owner/repository");
        let params = PostPushParams {
            db: &db,
            repo_root,
            repo_id: target.repo_id,
            pusher_id: target.personal_owner_id,
            origin: PushOrigin::default(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            notifier: None,
            smtp_config: &smtp,
            ci_engine: &ci,
            external_url: None,
            delivery_tracker: &tracker,
            write_pool: None,
            storage_limits: Default::default(),
        };
        let update = moved(
            "refs/heads/main",
            "0123456789012345678901234567890123456789",
        );

        let mut target = HookTarget::clone(&target);
        trigger_ci_for_push(&params, &mut target, &update, None).await;

        let (pipelines, total) =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, target.repo_id, 0, 10)
                .await
                .expect("list push pipelines");
        assert_eq!(total, 1);
        assert_eq!(pipelines[0].status, "failed");
        assert_eq!(pipelines[0].trigger_type, "push");
        assert_eq!(pipelines[0].commit_sha, update.new_sha);
        // card_32422b3fdab1: `retry` takes this row like any other, and "run the
        // failed one again" is the most likely retry there is. Without the
        // revision the ref stood at, its `paths:` filters diff against the head
        // commit's first parent and see a narrower range than the push covered.
        assert_eq!(
            pipelines[0].previous_sha.as_deref(),
            Some(update.old_sha.as_str()),
            "the diagnostic row did not record where the ref stood before the push"
        );
        assert_eq!(
            pipelines[0].base_branch, None,
            "a push targets no branch other than the one it moves, and the row must not invent one"
        );
        let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, pipelines[0].id)
            .await
            .expect("list diagnostic jobs");
        let log = jobs[0].log.as_deref().expect("diagnostic log");
        assert!(log.contains(".gitea/workflows/push.yml"), "{log}");
        assert!(log.contains("branch"), "{log}");
    }

    /// Starts a pipeline for every branch and for no tag.
    struct BranchCi;

    impl CiTrigger for BranchCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("a push is no event of its own")
        }

        fn would_start_pipeline_async<'a>(
            &'a self,
            query: crate::ci::WorkflowEventQuery<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<bool>> + Send + 'a>>
        {
            Box::pin(async move { Ok(query.ref_name.starts_with("refs/heads/")) })
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            Box::pin(async move {
                if !params.ref_name.starts_with("refs/heads/") {
                    let none = crate::ci::NoMatchingCiJobs::new(params.ref_name);
                    return Err(anyhow::Error::new(none));
                }
                let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                    params.db,
                    params.repo_id,
                    params.commit_sha,
                    params.ref_name,
                    params.trigger_type,
                    params.triggered_by,
                )
                .await?;
                Ok(pipeline.id)
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// One push starts so many pipelines and no more, those of the branches that
    /// matter first. What it left out is on the pipelines page and is the CI of no
    /// commit; what would have started nothing is not counted.
    #[tokio::test(flavor = "current_thread")]
    async fn a_push_starts_a_limited_number_of_pipelines_and_names_the_rest() {
        const MAX: usize = crate::ci::MAX_PIPELINES_PER_PUSH;
        let (db, _sandbox, target) = deletion_target("many-refs").await;
        crate::branch_protection::service::create_protection(
            &db,
            None,
            target.repo_id,
            "release/*".to_string(),
            false,
            false,
            None,
            false,
            None,
            false,
            false,
            None,
        )
        .await
        .expect("protect the release branches");
        let as_user = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
        let tree = git(&["write-tree"], Some(&target.path));
        let commit = [&as_user[..], &["commit-tree", "-m", "one", &tree]].concat();
        let commit = git(&commit, Some(&target.path));
        let pushed = |others: usize| {
            let mut names = vec!["refs/tags/v1".to_string()];
            names.extend((0..others).map(|n| format!("refs/heads/b{n}")));
            names.extend(
                ["refs/tags/v2", "refs/heads/release/1", "refs/heads/main"].map(Into::into),
            );
            let updates: Vec<RefUpdate> = names.iter().map(|name| moved(name, &commit)).collect();
            for name in &names {
                git(&["update-ref", name, &commit], Some(&target.path));
            }
            updates
        };
        let smtp = None;
        let tracker = crate::task_tracker::TaskTracker::new();
        let repo_root = target.path.parent().and_then(Path::parent).unwrap();
        let params = PostPushParams {
            db: &db,
            repo_root,
            repo_id: target.repo_id,
            pusher_id: target.personal_owner_id,
            origin: PushOrigin::default(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            notifier: None,
            smtp_config: &smtp,
            ci_engine: &BranchCi,
            external_url: None,
            delivery_tracker: &tracker,
            write_pool: None,
            storage_limits: Default::default(),
        };
        let pipelines = || async {
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, target.repo_id, 0, 1000)
                .await
                .expect("list the pipelines")
                .0
        };

        // As many as may be, and two tags that start nothing: nothing to tell.
        post_push_hooks(&params, &pushed(MAX - 2)).await;
        let before = pipelines().await;
        assert_eq!(before.len(), MAX);
        assert!(before.iter().all(|started| started.commit_sha == commit));

        post_push_hooks(&params, &pushed(MAX + 28)).await;
        let mut new = pipelines().await;
        new.retain(|started| before.iter().all(|old| old.id != started.id));
        new.sort_by_key(|started| started.id);
        let record = new.pop().expect("the record of what was left out");
        let started: Vec<&str> = new.iter().map(|one| one.ref_name.as_str()).collect();
        let mut expected = vec!["refs/heads/main".to_string(), "refs/heads/release/1".into()];
        expected.extend((0..MAX - 2).map(|n| format!("refs/heads/b{n}")));
        assert_eq!(started, expected);

        assert_eq!(record.status, "failed");
        let first_left_out = format!("refs/heads/b{}", MAX - 2);
        assert_eq!(record.ref_name, first_left_out);
        let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, record.id)
            .await
            .unwrap();
        let log = jobs[0].log.as_deref().unwrap();
        for said in [
            "at most 100",
            "30 more were to start",
            &first_left_out,
            "and 10 more",
        ] {
            assert!(log.contains(said), "missing {said:?}: {log}");
        }
        assert!(!log.contains("refs/tags/"), "{log}");
        use rg_db::ops::pipeline_ops::{find_latest_by_repo_and_commit, PipelineSelector};
        let of_the_ref = PipelineSelector::OnRef(&first_left_out);
        let check = find_latest_by_repo_and_commit(&db, target.repo_id, &commit, of_the_ref)
            .await
            .unwrap();
        assert!(
            check.is_none(),
            "the record is a check of the commit: {check:?}"
        );
        let any = PipelineSelector::NotTriggeredBy("pull_request");
        let check = find_latest_by_repo_and_commit(&db, target.repo_id, &commit, any)
            .await
            .unwrap();
        assert_ne!(check.map(|check| check.id), Some(record.id));
    }

    /// Starts a pipeline for every push and every pull request, and counts how often
    /// it is asked whether a push was to start one.
    #[derive(Default)]
    struct EveryRefCi {
        looked_up: std::sync::atomic::AtomicUsize,
        /// No workflow is for pull requests.
        is_push_only: bool,
        /// Who pushes is written down, as whoever receives a push does.
        is_recorded: bool,
        /// So many look up at once whether a push was to start a pipeline, and none
        /// goes on before the others.
        together: Option<tokio::sync::Barrier>,
    }

    impl CiTrigger for EveryRefCi {
        fn has_ci_config(&self, _repo_path: &Path, commit_sha: &str) -> bool {
            // A deleted ref is at no commit, and there is nothing to run for it.
            commit_sha != "0".repeat(40)
        }

        fn has_workflow_for_event(&self, query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            !self.is_push_only || query.event != "pull_request"
        }

        fn would_start_pipeline_async<'a>(
            &'a self,
            _query: crate::ci::WorkflowEventQuery<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<bool>> + Send + 'a>>
        {
            self.looked_up.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                if let Some(together) = &self.together {
                    together.wait().await;
                }
                Ok(true)
            })
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            Box::pin(async move {
                let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                    params.db,
                    params.repo_id,
                    params.commit_sha,
                    params.ref_name,
                    params.trigger_type,
                    params.triggered_by,
                )
                .await?;
                Ok(pipeline.id)
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// Push `branches` of `target`, all to one new commit, and return it.
    async fn push_branches(
        db: &DatabaseConnection,
        target: &HookTarget,
        ci: &EveryRefCi,
        branches: &[String],
    ) -> String {
        let as_user = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
        let tree = git(&["write-tree"], Some(&target.path));
        let commit = [&as_user[..], &["commit-tree", "-m", "one", &tree]].concat();
        let commit = git(&commit, Some(&target.path));
        let mut updates = Vec::new();
        for branch in branches {
            let refname = format!("refs/heads/{branch}");
            git(&["update-ref", &refname, &commit], Some(&target.path));
            updates.push(moved(&refname, &commit));
            if ci.is_recorded {
                rg_db::ops::branch_push_ops::record(
                    db,
                    target.repo_id,
                    &refname,
                    &commit,
                    target.personal_owner_id,
                    None,
                    None,
                )
                .await
                .unwrap();
            }
        }
        follow_push(db, target, ci, &updates).await;
        commit
    }

    /// Run the hooks of a push that moved `updates` of `target`.
    async fn follow_push(
        db: &DatabaseConnection,
        target: &HookTarget,
        ci: &EveryRefCi,
        updates: &[RefUpdate],
    ) {
        let smtp = None;
        let tracker = crate::task_tracker::TaskTracker::new();
        let params = PostPushParams {
            db,
            repo_root: target.path.parent().and_then(Path::parent).unwrap(),
            repo_id: target.repo_id,
            pusher_id: target.personal_owner_id,
            origin: PushOrigin::default(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            notifier: None,
            smtp_config: &smtp,
            ci_engine: ci,
            external_url: None,
            delivery_tracker: &tracker,
            write_pool: None,
            storage_limits: Default::default(),
        };
        post_push_hooks(&params, updates).await;
    }

    /// Whichever of the two the client named first, the branch is there in the end:
    /// what ran for the old one is canceled, and what the new one started is not.
    #[tokio::test(flavor = "current_thread")]
    async fn a_branch_created_anew_in_one_push_keeps_its_pipeline() {
        let (db, _sandbox, target) = deletion_target("anew").await;
        let ci = EveryRefCi::default();
        let commit = push_branches(&db, &target, &ci, &["topic".to_string()]).await;

        let none = "0".repeat(40);
        let mut created = moved("refs/heads/topic", &commit);
        created.old_sha = none.clone();
        let mut deleted = moved("refs/heads/topic", &none);
        deleted.old_sha = commit;
        follow_push(&db, &target, &ci, &[created, deleted]).await;

        let statuses: Vec<_> = pipelines_of(&db, &target)
            .await
            .into_iter()
            .map(|pipeline| pipeline.status)
            .collect();
        assert_eq!(statuses, ["canceled", "pending"]);
    }

    fn wiring_of(ci: &EveryRefCi) -> crate::pull_request::ci::PipelineCi<'_> {
        crate::pull_request::ci::PipelineCi {
            trigger: ci,
            write_pool: None,
            notifier: None,
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            external_url: None,
            storage_limits: Default::default(),
        }
    }

    async fn pipelines_of(
        db: &DatabaseConnection,
        target: &HookTarget,
    ) -> Vec<rg_db::entities::pipeline::Model> {
        let listed =
            rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(db, target.repo_id, 0, 1000);
        let mut pipelines = listed.await.expect("list the pipelines").0;
        pipelines.sort_by_key(|pipeline| pipeline.id);
        pipelines
    }

    /// Open that many pull requests into `main`, from `p0` and on.
    async fn open_pull_requests(
        db: &DatabaseConnection,
        target: &HookTarget,
        count: usize,
    ) -> Vec<rg_db::entities::pull_request::Model> {
        let author = target.personal_owner_id.expect("a personal repository");
        let mut opened = Vec::new();
        for number in 0..count {
            let now = chrono::Utc::now();
            let row = rg_db::entities::pull_request::ActiveModel {
                repo_id: Set(target.repo_id),
                number: Set(number as i64 + 1),
                title: Set("one of many".to_string()),
                state: Set("open".to_string()),
                is_draft: Set(false),
                auto_merge_enabled: Set(false),
                author_id: Set(author),
                head_branch: Set(format!("p{number}")),
                base_branch: Set("main".to_string()),
                head_sha: Set(Some("1".repeat(40))),
                head_is_external: Set(false),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            let row = rg_db::ops::pull_request_ops::create(db, row).await;
            opened.push(row.expect("open a pull request"));
        }
        opened
    }

    /// The pipelines of open pull requests count in the limit of their push. The heads
    /// of those into a branch that requires checks come before a branch that is only
    /// protected, and one that got none does not pass on the run of another ref.
    #[tokio::test(flavor = "current_thread")]
    async fn pull_requests_share_the_limit_of_their_push() {
        const PULL_REQUESTS: usize = 60;
        let (db, _sandbox, target) = deletion_target("many-pulls").await;
        // A rule asks for checks only of what comes by a pull request.
        for (pattern, require_status_check) in [("main", true), ("keep/*", false)] {
            crate::branch_protection::service::create_protection(
                &db,
                None,
                target.repo_id,
                pattern.to_string(),
                require_status_check,
                require_status_check,
                None,
                false,
                None,
                false,
                false,
                None,
            )
            .await
            .expect("protect a branch");
        }
        let pull_requests = open_pull_requests(&db, &target, PULL_REQUESTS).await;
        let mut branches = vec!["other".to_string(), "keep/1".into()];
        branches.extend((0..PULL_REQUESTS).map(|n| format!("p{n}")));
        branches.push("main".into());
        let commit = push_branches(&db, &target, &EveryRefCi::default(), &branches).await;

        let pipelines = pipelines_of(&db, &target).await;
        let started: Vec<_> = pipelines
            .iter()
            .filter(|pipeline| pipeline.status != "failed")
            .collect();
        assert_eq!(started.len(), crate::ci::MAX_PIPELINES_PER_PUSH);
        assert_eq!(started[0].ref_name, "refs/heads/main");
        assert!(started[1..].iter().all(|pipeline| {
            let name = pipeline.ref_name.as_str();
            name.starts_with("refs/heads/p") || name.starts_with("refs/pull/")
        }));
        // Two for each: number 50 has its own and not that of its branch, and those
        // after it have none. That is 21, and two branches without a pull request.
        let failed: Vec<_> = pipelines
            .iter()
            .filter(|pipeline| pipeline.status == "failed")
            .collect();
        let (record, of_pull_requests) = failed.split_last().expect("what was left out");
        let named: Vec<&str> = of_pull_requests
            .iter()
            .map(|pipeline| pipeline.ref_name.as_str())
            .collect();
        let mut expected = vec!["refs/heads/p49".to_string()];
        for number in 51..=60 {
            expected.push(format!("refs/pull/{number}/head"));
            expected.push(format!("refs/heads/p{}", number - 1));
        }
        assert_eq!(named, expected);
        assert!(of_pull_requests.iter().all(|pipeline| {
            let is_of_branch = pipeline.ref_name.starts_with("refs/heads/");
            let base = (!is_of_branch).then_some("main");
            pipeline.commit_sha == commit && pipeline.base_branch.as_deref() == base
        }));
        assert_eq!(record.commit_sha, "0".repeat(40));
        let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, record.id)
            .await
            .unwrap();
        let log = jobs[0].log.as_deref().unwrap();
        assert!(log.contains("23 more were to start"), "{log}");

        // Everything that ran is green, at the very commit of all pull requests.
        for pipeline in started {
            rg_db::ops::pipeline_ops::update_pipeline_status(
                &db,
                pipeline.id,
                "success",
                None,
                None,
            )
            .await
            .unwrap();
        }
        let repo_root = target.path.parent().and_then(Path::parent).unwrap();
        let mut verdicts = Vec::new();
        for pr in [&pull_requests[0], &pull_requests[55]] {
            verdicts.push(
                crate::branch_protection::service::check_merge_allowed(
                    &db,
                    repo_root,
                    target.repo_id,
                    "main",
                    pr.id,
                )
                .await,
            );
        }
        assert!(verdicts[0].is_ok(), "{:?}", verdicts[0]);
        let refused = verdicts[1].as_ref().expect_err("its CI was not run");
        assert!(refused.to_string().contains("is failed"), "{refused:#}");
    }

    /// Where only pushes run workflows, a pull request whose branch got no pipeline has
    /// the failed one of its branch, however many there are, and does not pass on that
    /// of another branch at the commit. One notification stands for all of them.
    #[tokio::test(flavor = "current_thread")]
    async fn a_branch_left_out_of_its_push_fails_its_pull_request() {
        const PULL_REQUESTS: usize = 230;
        let (db, _sandbox, target) = deletion_target("push-only").await;
        crate::branch_protection::service::create_protection(
            &db,
            None,
            target.repo_id,
            "main".to_string(),
            true,
            true,
            None,
            false,
            None,
            false,
            false,
            None,
        )
        .await
        .expect("protect a branch");
        let pull_requests = open_pull_requests(&db, &target, PULL_REQUESTS).await;
        let ci = EveryRefCi {
            is_push_only: true,
            ..Default::default()
        };
        let branches: Vec<String> = (0..PULL_REQUESTS).map(|n| format!("p{n}")).collect();
        let commit = push_branches(&db, &target, &ci, &branches).await;

        let mut pipelines = pipelines_of(&db, &target).await;
        let record = pipelines.pop().expect("what was left out");
        assert_eq!(record.commit_sha, crate::ci::NO_COMMIT);
        let found: Vec<(&str, &str, bool)> = pipelines
            .iter()
            .map(|run| {
                assert_eq!(run.commit_sha, commit);
                let is_failed = run.status == "failed";
                (run.trigger_type.as_str(), run.ref_name.as_str(), is_failed)
            })
            .collect();
        let refs: Vec<String> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
        let expected: Vec<(&str, &str, bool)> = refs
            .iter()
            .enumerate()
            .map(|(at, name)| {
                (
                    "push",
                    name.as_str(),
                    at >= crate::ci::MAX_PIPELINES_PER_PUSH,
                )
            })
            .collect();
        assert_eq!(found, expected);

        // The branch that started last is green, and a later run of another ref too.
        for run in &pipelines[..crate::ci::MAX_PIPELINES_PER_PUSH] {
            rg_db::ops::pipeline_ops::update_pipeline_status(&db, run.id, "success", None, None)
                .await
                .unwrap();
        }
        let later = rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            target.repo_id,
            &commit,
            "refs/tags/v1",
            "push",
            None,
        )
        .await
        .unwrap();
        rg_db::ops::pipeline_ops::update_pipeline_status(&db, later.id, "success", None, None)
            .await
            .unwrap();
        let repo_root = target.path.parent().and_then(Path::parent).unwrap();
        for (at, is_allowed) in [(0, true), (100, false), (PULL_REQUESTS - 1, false)] {
            let verdict = crate::branch_protection::service::check_merge_allowed(
                &db,
                repo_root,
                target.repo_id,
                "main",
                pull_requests[at].id,
            )
            .await;
            assert_eq!(verdict.is_ok(), is_allowed, "{at}: {verdict:?}");
        }

        // All are told of the same one: the first that was left out.
        use rg_db::entities::notification;
        let told = || async {
            let rows = notification::Entity::find().all(&db).await.unwrap();
            let failed = rows.into_iter().map(|row| row.body.unwrap_or_default());
            failed.collect::<Vec<_>>()
        };
        let mut before = Vec::new();
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let now = told().await;
            if !now.is_empty() && now.len() == before.len() {
                break;
            }
            before = now;
        }
        let first = pipelines[crate::ci::MAX_PIPELINES_PER_PUSH].id;
        assert!(!before.is_empty(), "nobody was told");
        for text in &before {
            assert!(text.contains(&format!("#{first} ")), "{text}");
        }
    }

    /// card_4011711ebdfd: a pull request is opened once its branch got no pipeline
    /// because of the limit of its push, or while that push is still at it. It has a
    /// failed one of its branch then, once, and does not pass on that of another
    /// branch at the commit.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pull_request_opened_after_its_branch_was_left_out_has_its_failed_pipeline() {
        const MAX: usize = crate::ci::MAX_PIPELINES_PER_PUSH;
        let (db, _sandbox, target) = deletion_target("opened-later").await;
        crate::branch_protection::service::create_protection(
            &db,
            None,
            target.repo_id,
            "main".to_string(),
            true,
            true,
            None,
            false,
            None,
            false,
            false,
            None,
        )
        .await
        .expect("protect a branch");
        let pull_requests = open_pull_requests(&db, &target, MAX + 5).await;
        db.execute_unprepared("UPDATE pull_requests SET state = 'closed'")
            .await
            .unwrap();
        // The last one is opened after the push came by its branch.
        db.execute_unprepared(&format!(
            "CREATE TRIGGER opened_meanwhile BEFORE INSERT ON pipelines \
             WHEN new.commit_sha = '{}' BEGIN \
             UPDATE pull_requests SET state = 'open', updated_at = '2999-01-01T00:00:00+00:00', \
             head_sha = (SELECT commit_sha FROM pipelines LIMIT 1) WHERE id = {}; END;",
            crate::ci::NO_COMMIT,
            pull_requests[MAX + 4].id
        ))
        .await
        .unwrap();
        let ci = EveryRefCi {
            is_push_only: true,
            is_recorded: true,
            ..Default::default()
        };
        let branches: Vec<String> = (0..MAX + 5).map(|n| format!("p{n}")).collect();
        let commit = push_branches(&db, &target, &ci, &branches).await;
        db.execute_unprepared("UPDATE pipelines SET status = 'success' WHERE status <> 'failed'")
            .await
            .unwrap();
        let of_branch = |at: usize| {
            let (db, target) = (&db, &target);
            async move {
                let mut all = pipelines_of(db, target).await;
                all.retain(|run| run.ref_name == format!("refs/heads/p{at}"));
                // The record of the push is under the first name it left out.
                all.retain(|run| run.commit_sha != crate::ci::NO_COMMIT);
                all
            }
        };
        assert_eq!(of_branch(MAX + 4).await.len(), 1, "opened during the push");
        assert_eq!(of_branch(MAX).await.len(), 0);

        let repo_root = target.path.parent().and_then(Path::parent).unwrap();
        let wiring = wiring_of(&ci);
        let open = |at: usize, author: Option<i64>, wiring| {
            let (db, id, commit) = (&db, pull_requests[at].id, &commit);
            async move {
                db.execute_unprepared(&format!(
                    "UPDATE pull_requests SET state = 'open', head_sha = '{commit}' WHERE id = {id}"
                ))
                .await
                .unwrap();
                let pr = rg_db::ops::pull_request_ops::find_by_id(db, id);
                let pr = pr.await.unwrap().unwrap();
                crate::pull_request::trigger_pull_request_ci_for_action_best_effort(
                    db, repo_root, &pr, None, author, wiring,
                )
                .await;
            }
        };
        for (at, is_allowed) in [(0, true), (MAX, false), (MAX + 4, false)] {
            // The second time it is opened again.
            for _ in 0..2 {
                open(at, target.personal_owner_id, &wiring).await;
            }
            let own = of_branch(at).await;
            assert_eq!(own.len(), 1, "{at}: {own:?}");
            assert_eq!(own[0].status == "failed", !is_allowed, "{at}");
            assert_eq!(own[0].trigger_type, "push", "{at}");
            assert_eq!(own[0].commit_sha, commit, "{at}");
            let verdict = crate::branch_protection::service::check_merge_allowed(
                &db,
                repo_root,
                target.repo_id,
                "main",
                pull_requests[at].id,
            )
            .await;
            assert_eq!(verdict.is_ok(), is_allowed, "{at}: {verdict:?}");
        }

        // Two requests at once, neither of which has found a pipeline.
        let at_once = EveryRefCi {
            is_push_only: true,
            together: Some(tokio::sync::Barrier::new(2)),
            ..Default::default()
        };
        let at_once = wiring_of(&at_once);
        tokio::join!(
            open(MAX + 2, target.personal_owner_id, &at_once),
            open(MAX + 2, target.personal_owner_id, &at_once)
        );
        let own = of_branch(MAX + 2).await;
        assert_eq!(own.len(), 1, "opened twice at once: {own:?}");
        assert_eq!(own[0].status, "failed");

        // A branch no push of the time brought is as it was.
        db.execute_unprepared("UPDATE branch_pushes SET created_at = '2026-01-01T00:00:00+00:00'")
            .await
            .unwrap();
        open(MAX + 1, target.personal_owner_id, &wiring).await;
        assert_eq!(of_branch(MAX + 1).await.len(), 0);
    }

    /// Past the limit it is looked up so many times what was to start, and the number
    /// of the others is told.
    #[tokio::test(flavor = "current_thread")]
    async fn a_push_past_its_limit_looks_up_a_limited_number_of_refs() {
        let (db, _sandbox, target) = deletion_target("many-lookups").await;
        let ci = EveryRefCi::default();
        let branches: Vec<String> = (0..350).map(|n| format!("b{n}")).collect();
        push_branches(&db, &target, &ci, &branches).await;
        assert_eq!(ci.looked_up.load(Ordering::SeqCst), 200);
        let pipelines = pipelines_of(&db, &target).await;
        assert_eq!(pipelines.len(), crate::ci::MAX_PIPELINES_PER_PUSH + 1);
        let record = pipelines.last().unwrap().id;
        let jobs = rg_db::ops::pipeline_ops::list_jobs_by_pipeline(&db, record)
            .await
            .unwrap();
        let log = jobs[0].log.as_deref().unwrap();
        for said in ["200 more were to start", "50 more branches and tags"] {
            assert!(log.contains(said), "missing {said:?}: {log}");
        }
    }

    /// A deleted branch or tag has ended the reason its ref-addressed `push`
    /// work existed. Both decisions are explicit here: neither kind of ref may
    /// leave schedulable jobs behind (card_c7a79e67b001).
    #[tokio::test(flavor = "current_thread")]
    async fn cache_scope_uses_the_pipeline_ref_for_schedule_and_dispatch() {
        let (db, _sandbox, target) = deletion_target("cache-events").await;
        let repo = rg_db::ops::repo_ops::find_by_id(&db, target.repo_id)
            .await
            .unwrap()
            .unwrap();
        let main = format!("refs/heads/{}", repo.default_branch);
        for (event, reference) in [
            ("schedule", main.as_str()),
            ("workflow_dispatch", "refs/heads/topic"),
            ("workflow_dispatch", "refs/tags/v1"),
        ] {
            let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                &db,
                target.repo_id,
                &"1".repeat(40),
                reference,
                event,
                None,
            )
            .await
            .unwrap();
            let scope = crate::ci_cache::scope_of_pipeline(&db, pipeline.id)
                .await
                .unwrap();
            let expected = if reference == main {
                vec![reference]
            } else {
                vec![reference, main.as_str()]
            };
            assert_eq!(scope.read_scopes(), expected, "{event}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cache_deletion_invalidates_only_that_ref_and_late_reads_cannot_revive_it() {
        use crate::ci_cache::{self, CacheScope};
        use rg_db::ops::ci_retention_ops::{self as cache, CacheKeyMeta};
        let (db, _sandbox, target) = deletion_target("cache-scope").await;
        let temp = tempfile::tempdir().unwrap();
        let repo = target.repo_id;
        let dir = ci_cache::archive_dir(temp.path(), repo);
        std::fs::create_dir_all(&dir).unwrap();
        let version = "9".repeat(64);
        let mut rows = Vec::new();
        for reference in ["refs/heads/main", "refs/heads/feature", "refs/tags/feature"] {
            let scope = CacheScope::for_pipeline(reference, "main");
            let hash = scope.save_versioned_hash(&version, "key");
            let row = cache::replace_cache_entry_for_job(
                &db,
                repo,
                &hash,
                None,
                &hash,
                4096,
                None,
                7,
                Some(CacheKeyMeta {
                    scope_hash: &scope.own_scope_hash(),
                    version_hash: &version,
                    cache_key: "key",
                }),
                None,
            )
            .await
            .unwrap();
            if reference != "refs/heads/feature" {
                std::fs::write(dir.join(&hash), "data").unwrap();
            }
            rows.push((scope, row));
        }
        let lookup = |scope| {
            ci_cache::find_versioned_cache_entry(
                temp.path(),
                &db,
                repo,
                scope,
                &version,
                "key",
                &[],
            )
        };
        assert_eq!(
            lookup(&rows[1].0).await.unwrap().unwrap().entry.id,
            rows[0].1.id
        );
        for (scope, row) in &rows[1..] {
            std::fs::write(dir.join(&row.key_hash), "data").unwrap();
            assert_eq!(lookup(scope).await.unwrap().unwrap().entry.id, row.id);
            run_ref_deletion(&db, &target, scope.own_scope()).await;
            assert!(!cache::refresh_cache_entry(&db, row, 7).await.unwrap());
            assert_eq!(lookup(scope).await.unwrap().unwrap().entry.id, rows[0].1.id);
        }
        assert_eq!(cache::list_expired_cache(&db).await.unwrap().len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deleting_a_branch_or_tag_cancels_its_active_pipeline_graph() {
        let (db, _sandbox, target) = deletion_target("active").await;

        for ref_name in ["refs/heads/feature", "refs/tags/v1.0.0"] {
            let (pipeline_id, stage_id, job_id) =
                active_ref_graph(&db, target.repo_id, ref_name).await;

            run_ref_deletion(&db, &target, ref_name).await;

            assert_eq!(
                graph_statuses(&db, pipeline_id, stage_id, job_id).await,
                (
                    "canceled".to_string(),
                    "canceled".to_string(),
                    "canceled".to_string(),
                ),
                "deleting {ref_name} left part of its pipeline graph active"
            );
        }
    }

    /// A deletion is idempotent with respect to work that already produced a
    /// verdict: the active-ref query must keep the cancellation primitive away
    /// from the entire terminal graph.
    #[tokio::test(flavor = "current_thread")]
    async fn deleting_a_branch_leaves_a_terminal_pipeline_graph_unchanged() {
        let (db, _sandbox, target) = deletion_target("terminal").await;
        let ref_name = "refs/heads/finished";
        let (pipeline_id, stage_id, job_id) = active_ref_graph(&db, target.repo_id, ref_name).await;
        rg_db::ops::pipeline_ops::update_job_result(
            &db,
            job_id,
            "success",
            Some(0),
            None,
            None,
            None,
        )
        .await
        .expect("finish job");
        rg_db::ops::pipeline_ops::update_stage_status(&db, stage_id, "success", None, None)
            .await
            .expect("finish stage");
        rg_db::ops::pipeline_ops::update_pipeline_status(&db, pipeline_id, "success", None, None)
            .await
            .expect("finish pipeline");

        run_ref_deletion(&db, &target, ref_name).await;

        assert_eq!(
            graph_statuses(&db, pipeline_id, stage_id, job_id).await,
            (
                "success".to_string(),
                "success".to_string(),
                "success".to_string(),
            ),
            "deleting a branch rewrote a verdict its pipeline already reached"
        );
    }

    /// The deletion-side query and the producer-side ref check form one
    /// two-sided protocol. This schedule forces the gap between them: the old
    /// push reaches CI first but creates no rows until after deletion has
    /// completed its cancellation pass (card_b1b8403f37ac).
    #[tokio::test(flavor = "current_thread")]
    async fn a_delayed_push_cannot_create_ci_after_its_ref_was_deleted() {
        let (db, _sandbox, target) = deletion_target("late-producer").await;
        let worktree = tempfile::tempdir().expect("create push worktree");
        let worktree_arg = worktree.path().to_str().expect("UTF-8 worktree");
        let bare_arg = target.path.to_str().expect("UTF-8 bare repository");
        git(&["init", "-q", "-b", "feature", worktree_arg], None);
        git(
            &["config", "user.name", "Delayed push test"],
            Some(worktree.path()),
        );
        git(
            &["config", "user.email", "delayed-push@example.invalid"],
            Some(worktree.path()),
        );
        std::fs::write(worktree.path().join("state.txt"), "A\n").expect("write A");
        git(&["add", "."], Some(worktree.path()));
        git(&["commit", "-qm", "A"], Some(worktree.path()));
        let initial = git(&["rev-parse", "HEAD"], Some(worktree.path()));
        std::fs::write(worktree.path().join("state.txt"), "B\n").expect("write B");
        git(&["commit", "-qam", "B"], Some(worktree.path()));
        let delayed = git(&["rev-parse", "HEAD"], Some(worktree.path()));
        git(
            &["remote", "add", "origin", bare_arg],
            Some(worktree.path()),
        );
        git(&["push", "-q", "origin", "feature"], Some(worktree.path()));

        let ci = Arc::new(DelayedPushCi::new());
        let tracker = crate::task_tracker::TaskTracker::new();
        let repo_root = target
            .path
            .parent()
            .and_then(Path::parent)
            .expect("target path is rooted under owner/repository")
            .to_path_buf();
        let context = PostPushContext {
            repo_root,
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            smtp_config: None,
            ci_engine: ci.clone(),
            external_url: None,
            notifier: None,
            delivery_tracker: tracker.clone(),
            write_pool: None,
            storage_limits: Default::default(),
        };
        let delayed_update = RefUpdate {
            old_sha: initial,
            new_sha: delayed.clone(),
            refname: "refs/heads/feature".to_string(),
            status: "ok".to_string(),
            message: String::new(),
        };
        let entered = ci.entered.notified();
        let old_context = context.clone();
        let old_db = db.clone();
        let old_target = target.clone();
        tracker.spawn(async move {
            old_context
                .run(&old_db, old_target.repo_id, None, &[delayed_update])
                .await;
        });
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("old push reached the trigger barrier");

        git(
            &["update-ref", "-d", "refs/heads/feature"],
            Some(&target.path),
        );
        context
            .run(
                &db,
                target.repo_id,
                None,
                &[RefUpdate {
                    old_sha: delayed.clone(),
                    new_sha: "0".repeat(40),
                    refname: "refs/heads/feature".to_string(),
                    status: "ok".to_string(),
                    message: String::new(),
                }],
            )
            .await;
        assert!(
            rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(
                &db,
                target.repo_id,
                "refs/heads/feature",
            )
            .await
            .expect("query active pipelines before delayed producer resumes")
            .is_empty(),
            "the deletion cancellation pass must finish before the delayed pipeline exists"
        );

        ci.release.notify_one();
        tracker.close();
        tokio::time::timeout(Duration::from_secs(10), tracker.wait())
            .await
            .expect("all post-push work drained");
        tracker.reopen();

        let old_graph = ci
            .graphs
            .lock()
            .expect("push graph recorder")
            .first()
            .cloned()
            .expect("the delayed producer created one graph");
        assert_eq!(old_graph.0, delayed);
        assert_eq!(
            graph_statuses(&db, old_graph.1, old_graph.2, old_graph.3).await,
            (
                "canceled".to_string(),
                "canceled".to_string(),
                "canceled".to_string(),
            ),
            "the producer-side compensation must cancel the graph created after deletion"
        );

        // Recreate the ref and advance it once more. Both live commits deserve
        // their own CI: the compensation checks absence, not SHA equality.
        std::fs::write(worktree.path().join("state.txt"), "C\n").expect("write C");
        git(&["commit", "-qam", "C"], Some(worktree.path()));
        let recreated = git(&["rev-parse", "HEAD"], Some(worktree.path()));
        git(&["push", "-q", "origin", "feature"], Some(worktree.path()));
        context
            .run(
                &db,
                target.repo_id,
                None,
                &[RefUpdate {
                    old_sha: "0".repeat(40),
                    new_sha: recreated.clone(),
                    refname: "refs/heads/feature".to_string(),
                    status: "ok".to_string(),
                    message: String::new(),
                }],
            )
            .await;
        std::fs::write(worktree.path().join("state.txt"), "D\n").expect("write D");
        git(&["commit", "-qam", "D"], Some(worktree.path()));
        let advanced = git(&["rev-parse", "HEAD"], Some(worktree.path()));
        git(&["push", "-q", "origin", "feature"], Some(worktree.path()));
        context
            .run(
                &db,
                target.repo_id,
                None,
                &[RefUpdate {
                    old_sha: recreated.clone(),
                    new_sha: advanced.clone(),
                    refname: "refs/heads/feature".to_string(),
                    status: "ok".to_string(),
                    message: String::new(),
                }],
            )
            .await;

        let active = rg_db::ops::pipeline_ops::find_active_pipelines_by_ref(
            &db,
            target.repo_id,
            "refs/heads/feature",
        )
        .await
        .expect("query active pipelines for the live ref");
        let mut active_commits = active
            .into_iter()
            .map(|pipeline| pipeline.commit_sha)
            .collect::<Vec<_>>();
        active_commits.sort();
        let mut expected = vec![recreated, advanced];
        expected.sort();
        assert_eq!(
            active_commits, expected,
            "distinct sequential commits on a live ref must keep distinct CI runs"
        );
    }

    /// A delayed hook for A→B must reconcile the PR to the branch's current C,
    /// and the pull_request CI consumer must receive C rather than being dropped
    /// with the stale writer or triggered on B.
    #[tokio::test(flavor = "current_thread")]
    async fn a_delayed_hook_reconciles_to_the_live_ref_and_keeps_pr_ci() {
        let db = migrated_memory_database().await;
        let sandbox = tempfile::tempdir().expect("create hook sandbox");
        let repo_root = sandbox.path().join("repos");
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "headsync",
            "headsync@example.invalid",
            "",
            "Head Sync",
        )
        .await
        .expect("create repository owner");
        let repo = crate::repo::service::create_repo(
            &db,
            owner.id,
            "head-sync",
            None,
            false,
            &repo_root,
            None,
        )
        .await
        .expect("create repository");
        let repo_path = repo_root.join("headsync/head-sync.git");

        let worktree = tempfile::tempdir().expect("create worktree");
        let worktree_arg = worktree.path().to_str().expect("UTF-8 worktree");
        let bare_arg = repo_path.to_str().expect("UTF-8 bare repository");
        git(&["init", "-q", "-b", "feature", worktree_arg], None);
        git(
            &["config", "user.name", "PR head refresh test"],
            Some(worktree.path()),
        );
        git(
            &["config", "user.email", "head-refresh@example.invalid"],
            Some(worktree.path()),
        );
        std::fs::write(worktree.path().join("state.txt"), "A\n").expect("write A");
        git(&["add", "."], Some(worktree.path()));
        git(&["commit", "-qm", "A"], Some(worktree.path()));
        let initial = git(&["rev-parse", "HEAD"], Some(worktree.path()));
        std::fs::write(worktree.path().join("state.txt"), "B\n").expect("write B");
        git(&["commit", "-qam", "B"], Some(worktree.path()));
        let delayed = git(&["rev-parse", "HEAD"], Some(worktree.path()));
        std::fs::write(worktree.path().join("state.txt"), "C\n").expect("write C");
        git(&["commit", "-qam", "C"], Some(worktree.path()));
        let current = git(&["rev-parse", "HEAD"], Some(worktree.path()));
        git(
            &["remote", "add", "origin", bare_arg],
            Some(worktree.path()),
        );
        git(&["push", "-q", "origin", "feature"], Some(worktree.path()));

        let now = chrono::Utc::now();
        let pr = rg_db::ops::pull_request_ops::create(
            &db,
            rg_db::entities::pull_request::ActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                number: Set(1),
                title: Set("delayed hook".to_string()),
                body: Set(None),
                state: Set("open".to_string()),
                is_draft: Set(false),
                auto_merge_enabled: Set(false),
                auto_merge_strategy: Set(None),
                auto_merge_enabled_by_id: Set(None),
                auto_merge_enabled_at: Set(None),
                author_id: Set(owner.id),
                reviewer_id: Set(None),
                head_branch: Set("feature".to_string()),
                base_branch: Set("main".to_string()),
                head_sha: Set(Some(initial.clone())),
                merge_strategy: Set(None),
                merge_commit_sha: Set(None),
                base_sha: Set(None),
                head_repo_id: Set(None),
                head_is_external: Set(false),
                ci_approved_sha: Set(None),
                ci_approved_by: Set(None),
                ci_approved_at: Set(None),
                milestone_id: Set(None),
                labels: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                closed_at: Set(None),
                merged_at: Set(None),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
                closing_issues: sea_orm::NotSet,
            },
        )
        .await
        .expect("create open PR");

        let ci = RecordingPrCi::new();
        let smtp = None;
        let tracker = crate::task_tracker::TaskTracker::new();
        let params = PostPushParams {
            db: &db,
            repo_root: &repo_root,
            repo_id: repo.id,
            pusher_id: Some(owner.id),
            origin: PushOrigin::default(),
            docker_enabled: false,
            external_runners: false,
            allow_host_runner: false,
            jwt_secret: None,
            encryption_key: None,
            notifier: None,
            smtp_config: &smtp,
            ci_engine: &ci,
            external_url: None,
            delivery_tracker: &tracker,
            write_pool: None,
            storage_limits: Default::default(),
        };
        let target = HookTarget {
            repo_id: repo.id,
            personal_owner_id: Some(owner.id),
            owner: "headsync".to_string(),
            name: "head-sync".to_string(),
            path: repo_path.clone(),
            default_branch: "main".to_string(),
        };
        let stale_update = RefUpdate {
            old_sha: initial,
            new_sha: delayed,
            refname: "refs/heads/feature".to_string(),
            status: "ok".to_string(),
            message: String::new(),
        };
        let (logs, _guard) = CapturedLogs::capture();

        let synchronized = post_push_branch_maintenance(
            &params,
            &target,
            "feature",
            &stale_update,
            None,
            PullRequestRuns::All,
            HeadMover::Pusher,
            true,
        )
        .await;
        assert!(synchronized.merged.is_empty());
        assert!(synchronized.unheld.is_empty());

        let stored = rg_db::ops::pull_request_ops::find_by_id(&db, pr.id)
            .await
            .expect("reload PR")
            .expect("PR still exists");
        assert_eq!(stored.head_sha.as_deref(), Some(current.as_str()));
        assert_eq!(
            ci.checked_commits
                .lock()
                .expect("CI recorder lock")
                .as_slice(),
            [current.as_str()],
            "the delayed hook must keep pull_request CI and point it at the live head"
        );
        assert!(
            logs.rendered()
                .contains("reconciled a delayed ref move to the current branch head"),
            "the stale hook must be visible to operators: {}",
            logs.rendered()
        );
    }

    /// Runs a `pull_request` workflow of one pipeline row for every commit.
    struct PullRequestCi;

    impl CiTrigger for PullRequestCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            true
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            Box::pin(async move {
                let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
                    params.db,
                    params.repo_id,
                    params.commit_sha,
                    params.ref_name,
                    params.trigger_type,
                    params.triggered_by,
                )
                .await?;
                Ok(pipeline.id)
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    /// Pull requests `1` and `2` are open from `feature`, which is at `tip`
    /// while their rows are at `recorded`.
    struct Lag {
        db: DatabaseConnection,
        _sandbox: tempfile::TempDir,
        worktree: tempfile::TempDir,
        target: Arc<HookTarget>,
        repo_root: PathBuf,
        recorded: String,
        tip: String,
    }

    impl Lag {
        async fn new(db: DatabaseConnection) -> Self {
            use rg_db::entities::{pull_request, webhook};
            use sea_orm::ActiveModelTrait;

            let (sandbox, target) = target_in(&db, "lag").await;
            let repo_root = target
                .path
                .parent()
                .and_then(Path::parent)
                .expect("target path is rooted under owner/repository")
                .to_path_buf();
            let worktree = tempfile::tempdir().expect("create worktree");
            let path = worktree.path().to_str().unwrap();
            git(&["init", "-q", "-b", "feature", path], None);
            let mut lag = Self {
                db,
                _sandbox: sandbox,
                worktree,
                target,
                repo_root,
                recorded: String::new(),
                tip: String::new(),
            };
            lag.recorded = lag.push("recorded");
            lag.tip = lag.push("tip");

            let author = lag.target.personal_owner_id.expect("a personal repository");
            let now = chrono::Utc::now();
            for (number, base) in [(1, "main"), (2, "next")] {
                rg_db::ops::pull_request_ops::create(
                    &lag.db,
                    pull_request::ActiveModel {
                        repo_id: Set(lag.target.repo_id),
                        number: Set(number),
                        title: Set(format!("into {base}")),
                        state: Set("open".to_string()),
                        is_draft: Set(false),
                        auto_merge_enabled: Set(true),
                        auto_merge_strategy: Set(Some("merge".to_string())),
                        auto_merge_enabled_by_id: Set(Some(author)),
                        auto_merge_enabled_at: Set(Some(now)),
                        author_id: Set(author),
                        head_branch: Set("feature".to_string()),
                        base_branch: Set(base.to_string()),
                        head_sha: Set(Some(lag.recorded.clone())),
                        head_is_external: Set(false),
                        created_at: Set(now),
                        updated_at: Set(now),
                        ..Default::default()
                    },
                )
                .await
                .expect("open a pull request");
            }
            // Nothing may be delivered there; that it was tried is recorded.
            webhook::ActiveModel {
                repo_id: Set(lag.target.repo_id),
                scope_kind: Set("repo".to_string()),
                scope_id: Set(lag.target.repo_id),
                url: Set("http://127.0.0.1:9/".to_string()),
                content_type: Set("json".to_string()),
                active: Set(true),
                events: Set("pull_request.synchronize".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&lag.db)
            .await
            .expect("configure a webhook");
            lag
        }

        /// A new commit on the branch, without the hooks a push would run.
        fn push(&self, message: &str) -> String {
            git(
                &[
                    "-c",
                    "user.name=Lag",
                    "-c",
                    "user.email=lag@example.invalid",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    message,
                ],
                Some(self.worktree.path()),
            );
            git(
                &["push", "-q", self.target.path.to_str().unwrap(), "feature"],
                Some(self.worktree.path()),
            );
            git(&["rev-parse", "HEAD"], Some(self.worktree.path()))
        }

        fn server(&self) -> PostPushContext {
            PostPushContext {
                repo_root: self.repo_root.clone(),
                docker_enabled: false,
                external_runners: false,
                allow_host_runner: false,
                jwt_secret: None,
                encryption_key: None,
                smtp_config: None,
                ci_engine: Arc::new(PullRequestCi),
                external_url: None,
                notifier: None,
                delivery_tracker: crate::task_tracker::TaskTracker::new(),
                write_pool: None,
                storage_limits: Default::default(),
            }
        }

        fn params<'a>(&'a self, server: &'a PostPushContext) -> PostPushParams<'a> {
            PostPushParams {
                db: &self.db,
                repo_root: &server.repo_root,
                repo_id: self.target.repo_id,
                pusher_id: None,
                origin: PushOrigin::default(),
                docker_enabled: false,
                external_runners: false,
                allow_host_runner: false,
                jwt_secret: None,
                encryption_key: None,
                notifier: None,
                smtp_config: &server.smtp_config,
                ci_engine: &*server.ci_engine,
                external_url: None,
                delivery_tracker: &server.delivery_tracker,
                write_pool: None,
                storage_limits: Default::default(),
            }
        }

        fn catch_up(&self, server: &PostPushContext, from: &str, to: &str) {
            server.spawn_unpushed_moves(
                &self.db,
                self.target.repo_id,
                vec![branch_move(from, to)],
                RefMoveOrigin::HeadCatchUp,
            );
        }

        /// The hooks of the push that moved the branch.
        async fn hooks_of_the_push(&self, from: &str, to: &str) {
            self.server()
                .run(
                    &self.db,
                    self.target.repo_id,
                    self.target.personal_owner_id,
                    &[branch_move(from, to)],
                )
                .await;
        }

        async fn heads(&self) -> Vec<Option<String>> {
            rg_db::entities::pull_request::Entity::find()
                .order_by_asc(rg_db::entities::pull_request::Column::Number)
                .all(&self.db)
                .await
                .expect("read the pull requests")
                .into_iter()
                .map(|pr| pr.head_sha)
                .collect()
        }

        /// What the webhook was told, once nothing is on its way any more: the
        /// number of a pull request and its new head.
        async fn announced(&self) -> Vec<(i64, String)> {
            tokio::time::timeout(Duration::from_secs(30), async {
                while !crate::task_tracker::delivery_tracker().is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the deliveries end");
            let mut announced: Vec<_> = rg_db::entities::webhook_delivery::Entity::find()
                .all(&self.db)
                .await
                .expect("read the deliveries")
                .into_iter()
                .map(|delivery| {
                    let payload: serde_json::Value =
                        serde_json::from_str(&delivery.request_payload.expect("a payload"))
                            .expect("the payload is JSON");
                    (
                        payload["pull_request"]["number"].as_i64().unwrap(),
                        payload["head_sha"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            announced.sort();
            announced
        }

        /// The same of the pipelines of the pull requests.
        async fn run(&self) -> Vec<(i64, String)> {
            let mut run: Vec<_> = rg_db::entities::pipeline::Entity::find()
                .all(&self.db)
                .await
                .expect("read the pipelines")
                .into_iter()
                .filter_map(|pipeline| {
                    let number = pipeline
                        .ref_name
                        .strip_prefix("refs/pull/")?
                        .strip_suffix("/head")?
                        .parse()
                        .ok()?;
                    Some((number, pipeline.commit_sha))
                })
                .collect();
            run.sort();
            run
        }
    }

    fn branch_move(from: &str, to: &str) -> RefUpdate {
        RefUpdate {
            old_sha: from.to_string(),
            new_sha: to.to_string(),
            refname: "refs/heads/feature".to_string(),
            status: "ok".to_string(),
            message: String::new(),
        }
    }

    fn both_at(head: &str) -> Vec<(i64, String)> {
        vec![(1, head.to_string()), (2, head.to_string())]
    }

    impl Lag {
        /// The repository is renamed, and another one takes its name, without
        /// a branch.
        async fn is_renamed(&self) {
            use rg_db::entities::repository;
            use sea_orm::ActiveModelTrait;

            let path = &self.target.path;
            std::fs::rename(path, path.with_file_name("moved.git")).expect("move the directory");
            git(&["init", "-q", "--bare", path.to_str().unwrap()], None);
            repository::ActiveModel {
                id: Set(self.target.repo_id),
                name: Set("moved".to_string()),
                ..Default::default()
            }
            .update(&self.db)
            .await
            .expect("say so in the row");
        }
    }

    /// Has the repository renamed when it is first asked what a commit wants.
    struct RenamedAtTheGate<'a> {
        lag: &'a Lag,
        is_renamed: std::sync::atomic::AtomicBool,
    }

    impl CiTrigger for RenamedAtTheGate<'_> {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            unreachable!("the hooks ask the checked form")
        }

        fn has_ci_config_checked_async<'a>(
            &'a self,
            repo_path: &'a Path,
            commit_sha: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<bool>> + Send + 'a>>
        {
            Box::pin(async move {
                if !self
                    .is_renamed
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    self.lag.is_renamed().await;
                }
                crate::ci::has_ci_config_checked(repo_path, commit_sha)?;
                Ok(true)
            })
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("a push is no event of its own")
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            PullRequestCi.trigger_pipeline(params)
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    #[tokio::test]
    async fn a_push_gets_its_pipeline_when_the_repository_is_renamed_meanwhile() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let server = lag.server();
        let ci = RenamedAtTheGate {
            lag: &lag,
            is_renamed: Default::default(),
        };
        let params = PostPushParams {
            ci_engine: &ci,
            ..lag.params(&server)
        };
        let mut target = HookTarget::clone(&lag.target);
        let update = branch_move(&lag.recorded, &lag.tip);

        assert!(trigger_ci_for_push(&params, &mut target, &update, None).await);
        assert_eq!(target.name, "moved", "what follows is told the old name");
        let started = rg_db::entities::pipeline::Entity::find()
            .all(&lag.db)
            .await
            .expect("read the pipelines");
        let started: Vec<_> = started
            .iter()
            .map(|started| (started.ref_name.as_str(), started.status.as_str()))
            .collect();
        assert_eq!(started, [("refs/heads/feature", "pending")]);
    }

    /// The search index gets the files of the repository that was pushed to, also when its
    /// name leads elsewhere by the time they are read.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn what_was_pushed_is_indexed_when_the_repository_is_renamed_meanwhile() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let (work, bare) = (lag.worktree.path(), &lag.target.path);
        git(&["checkout", "-q", "--orphan", "main"], Some(work));
        let push = |file: &str| {
            std::fs::write(work.join(file), format!("fn {file}() {{}}\n")).unwrap();
            git(&["add", file], Some(work));
            lag.push(file);
            git(&["push", "-q", bare.to_str().unwrap(), "main"], Some(work));
        };
        push("first");
        let indexer = CodeIndexer::new(lag.db.clone());
        let id = lag.target.repo_id;
        assert_eq!(
            indexer
                .index_repository(id, CodeSource::at(bare), "main")
                .await
                .unwrap(),
            1
        );
        push("second");

        let server = lag.server();
        let update = RefUpdate {
            refname: "refs/heads/main".to_string(),
            ..branch_move(&lag.recorded, &lag.tip)
        };
        let head = crate::test_support::AwaitedFile::head(bare);
        refresh_code_index_for_push(&lag.params(&server), &lag.target, &update);
        let pipe = head.opened(bare).await;
        lag.is_renamed().await;
        head.give(pipe, &bare.with_file_name("moved.git")).await;
        server.delivery_tracker.close();
        server.delivery_tracker.wait().await;

        let indexed = indexer.indexed_file_count(id).await.unwrap();
        assert_eq!(indexed, 2, "the index is that of the first push");
    }

    /// Writes the pipeline down, has the repository renamed, and cannot start it.
    struct RenamedOnceRecorded<'a>(&'a Lag);

    impl CiTrigger for RenamedOnceRecorded<'_> {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            true
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("a push is no event of its own")
        }

        fn trigger_pipeline<'a>(
            &'a self,
            params: crate::ci::TriggerPipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>>
        {
            Box::pin(async move {
                let pipeline_id = PullRequestCi.trigger_pipeline(params).await?;
                self.0.is_renamed().await;
                Err(anyhow::anyhow!("the database is gone")
                    .context(crate::ci::PipelineNotStarted { pipeline_id }))
            })
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        {
            unreachable!("the test never resumes a pipeline")
        }
    }

    #[tokio::test]
    async fn a_push_whose_pipeline_is_recorded_gets_no_second_one() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let server = lag.server();
        let ci = RenamedOnceRecorded(&lag);
        let params = PostPushParams {
            ci_engine: &ci,
            ..lag.params(&server)
        };
        let mut target = HookTarget::clone(&lag.target);
        let update = branch_move(&lag.recorded, &lag.tip);

        assert!(trigger_ci_for_push(&params, &mut target, &update, None).await);
        let recorded = rg_db::entities::pipeline::Entity::find()
            .all(&lag.db)
            .await
            .expect("read the pipelines");
        assert_eq!(recorded.len(), 1, "{recorded:?}");
    }

    /// The rows are at their new head by then. Nobody comes back to say so.
    #[tokio::test]
    async fn pull_requests_that_were_moved_are_told_of_when_the_second_look_fails() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let server = lag.server();
        let params = lag.params(&server);
        let update = branch_move(&lag.recorded, &lag.tip);
        let work = async {
            synchronize_pull_requests(
                &params,
                &lag.target,
                "feature",
                &update,
                None,
                PullRequestRuns::All,
                HeadMover::Pusher,
                None,
                true,
            )
            .await;
        };
        standstill::Standstill::new(standstill::Place::BranchSeen)
            .run(work, async {
                lag.is_renamed().await;
                let moved = lag.target.path.with_file_name("moved.git");
                std::fs::remove_file(moved.join("HEAD")).expect("make it unreadable");
            })
            .await;
        assert_eq!(lag.announced().await, both_at(&lag.tip));
    }

    /// The other repository has no such branch, and that is not to be taken for the
    /// end of this one's.
    #[tokio::test]
    async fn pull_requests_follow_their_branch_when_the_repository_is_renamed_meanwhile() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let server = lag.server();
        let params = lag.params(&server);
        let update = branch_move(&lag.recorded, &lag.tip);
        lag.is_renamed().await;

        let misled = synchronize_open_pr_heads(
            &params,
            &lag.target,
            "feature",
            &update,
            HeadMover::Pusher,
            &|| {},
        );
        let misled = misled.await.expect("the pull requests are read");
        assert_eq!((misled.unheld.len(), misled.moved.len()), (2, 0));
        let recorded = Some(lag.recorded.clone());
        assert_eq!(lag.heads().await, [recorded.clone(), recorded]);

        synchronize_pull_requests(
            &params,
            &lag.target,
            "feature",
            &update,
            None,
            PullRequestRuns::All,
            HeadMover::Pusher,
            None,
            true,
        )
        .await;
        let tip = Some(lag.tip.clone());
        assert_eq!(lag.heads().await, [tip.clone(), tip]);
        assert_eq!(lag.announced().await, both_at(&lag.tip));
        assert_eq!(lag.run().await, both_at(&lag.tip));
    }

    /// Every server goes over the pull requests once a day, and two of them may
    /// find the same lag. What a new head owes is owed once: whoever moved the
    /// row to it starts that, not whoever noticed.
    ///
    /// Two pull requests are open from the branch, and each is a finding of its
    /// own, so one pass alone comes to the branch twice.
    #[tokio::test]
    async fn two_servers_that_find_one_lagging_head_announce_it_once() {
        use rg_db::entities::{pr_event, pull_request};

        let lag = Lag::new(migrated_memory_database().await).await;
        let repository = rg_db::ops::repo_ops::find_by_id(&lag.db, lag.target.repo_id)
            .await
            .expect("read the repository")
            .expect("the repository exists");
        let lagging =
            crate::pull_request::held_commits::lagging_heads(&lag.db, &lag.repo_root, &repository)
                .await
                .expect("look for lagging heads");
        assert_eq!(lagging.len(), 2, "{lagging:?}");

        let servers = [lag.server(), lag.server()];
        // Both have waited, looked again and found the same.
        for server in &servers {
            for head in &lagging {
                assert_eq!(head.tip, lag.tip);
                lag.catch_up(server, &lag.recorded, &head.tip);
            }
        }
        for server in &servers {
            server.delivery_tracker.close();
            server.delivery_tracker.wait().await;
        }

        for pr in pull_request::Entity::find()
            .all(&lag.db)
            .await
            .expect("read")
        {
            assert_eq!(pr.head_sha.as_deref(), Some(lag.tip.as_str()));
            assert_eq!(pr.state, "open");
            assert!(
                !pr.auto_merge_enabled,
                "the consent given for the old head was carried over to the new one"
            );
        }
        assert_eq!(
            lag.announced().await,
            both_at(&lag.tip),
            "a head that moved once was announced more than once"
        );
        assert_eq!(
            lag.run().await,
            both_at(&lag.tip),
            "one commit of a pull request was run more than once"
        );
        let withdrawn = pr_event::Entity::find()
            .all(&lag.db)
            .await
            .expect("read the timelines")
            .into_iter()
            .filter(|event| event.event_type == "auto_merge_disabled")
            .count();
        assert_eq!(withdrawn, 2);
    }

    /// The branch moves on after the catch-up has looked at it for the last time.
    /// Taken back to where a pull request was, deleted again included, nobody else
    /// corrects that row: the hooks of the push found it right. A pull request that
    /// was elsewhere is left behind, for those hooks or the next look to announce the
    /// commit to it.
    #[tokio::test]
    async fn a_catch_up_takes_its_own_moves_back_with_the_branch() {
        let mut wrong = Vec::new();
        // The rows before, before which of the moves the branch goes on, and where to.
        for (case, before, at_move, goes_to, expected) in [
            ("taken back", ["old", "old"], 1, "old", ["old", "old"]),
            ("deleted again", ["", ""], 1, "", ["", ""]),
            (
                "back for one",
                ["other", "old"],
                1,
                "other",
                ["other", "old"],
            ),
            (
                "back for the last",
                ["old", "other"],
                2,
                "other",
                ["found", "other"],
            ),
            ("gone on", ["old", "old"], 1, "other", ["found", "old"]),
        ] {
            let lag = Lag::new(migrated_memory_database().await).await;
            let other = lag.push("other");
            let commit = |name: &str| match name {
                "" => None,
                "old" => Some(lag.recorded.clone()),
                "found" => Some(lag.tip.clone()),
                "other" => Some(other.clone()),
                _ => unreachable!("{name}"),
            };
            let point_branch_at = |commit: Option<String>| {
                let feature = "refs/heads/feature";
                match &commit {
                    Some(commit) => git(&["update-ref", feature, commit], Some(&lag.target.path)),
                    None => git(&["update-ref", "-d", feature], Some(&lag.target.path)),
                }
            };
            point_branch_at(commit("found"));
            for (number, head) in (1..).zip(before) {
                rg_db::entities::pull_request::Entity::update_many()
                    .col_expr(
                        rg_db::entities::pull_request::Column::HeadSha,
                        sea_orm::sea_query::Expr::value(commit(head)),
                    )
                    .filter(rg_db::entities::pull_request::Column::Number.eq(number))
                    .exec(&lag.db)
                    .await
                    .expect("set the head");
            }

            // As the catch-up is started for the second one.
            let from = commit(before[1]).unwrap_or_else(|| "0".repeat(40));
            let server = lag.server();
            let moves = std::sync::atomic::AtomicUsize::new(0);
            let synchronized = synchronize_open_pr_heads(
                &lag.params(&server),
                &lag.target,
                "feature",
                &branch_move(&from, &lag.tip),
                HeadMover::Unknown,
                &|| {
                    if moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == at_move {
                        point_branch_at(commit(goes_to));
                    }
                },
            )
            .await;

            if lag.heads().await != expected.map(commit) {
                wrong.push(format!("{case}: the rows"));
            }
            if !synchronized.is_ok_and(|synchronized| synchronized.moved.is_empty()) {
                wrong.push(format!("{case}: something is owed for it"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A catch-up has moved both pull requests when the branch is taken back to where
    /// they were. `on_move` is called right before each move of a row, with its number.
    async fn taken_back_after_both_moved(lag: &Lag, on_move: &(dyn Fn(usize) + Sync)) {
        let server = lag.server();
        let moves = std::sync::atomic::AtomicUsize::new(0);
        synchronize_open_pr_heads(
            &lag.params(&server),
            &lag.target,
            "feature",
            &branch_move(&lag.recorded, &lag.tip),
            HeadMover::Unknown,
            &|| {
                let number = moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if number == 2 {
                    let back = ["update-ref", "refs/heads/feature", &lag.recorded];
                    git(&back, Some(&lag.target.path));
                }
                on_move(number);
            },
        )
        .await
        .expect("synchronize");
    }

    /// The hooks of another push have moved the first row on by the time it could be
    /// taken back. It is theirs then.
    #[tokio::test]
    async fn a_catch_up_takes_back_no_row_that_others_moved_since() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let theirs = "7".repeat(40);
        lag.db
            .execute_unprepared(&format!(
                "CREATE TRIGGER moved_on AFTER UPDATE OF head_sha ON pull_requests \
                 WHEN NEW.number = 1 AND NEW.head_sha = '{}' \
                 BEGIN UPDATE pull_requests SET head_sha = '{theirs}' WHERE id = NEW.id; END",
                lag.tip
            ))
            .await
            .expect("move the row on");

        taken_back_after_both_moved(&lag, &|_| {}).await;

        assert_eq!(
            lag.heads().await,
            [Some(theirs), Some(lag.recorded.clone())]
        );
    }

    /// The head a row is taken back to could not be held at first.
    #[tokio::test]
    async fn a_row_that_could_not_be_taken_back_is_tried_again() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let first = rg_db::entities::pull_request::Entity::find()
            .filter(rg_db::entities::pull_request::Column::Number.eq(1))
            .one(&lag.db)
            .await
            .expect("read")
            .expect("the first pull request");
        let lock = lag
            .target
            .path
            .join(format!("refs/plombir/pr/{}/head.lock", first.id));

        // The third move is that of the other row back.
        taken_back_after_both_moved(&lag, &|number| match number {
            2 => std::fs::write(&lock, "").expect("lock the ref"),
            3 => std::fs::remove_file(&lock).expect("unlock the ref"),
            _ => {}
        })
        .await;

        assert!(!lock.exists(), "nothing was taken back while it was locked");
        let recorded = Some(lag.recorded.clone());
        assert_eq!(lag.heads().await, [recorded.clone(), recorded]);
    }

    /// The hooks of a push read the branch, and then its pull requests. In between
    /// the branch goes on, and the hooks of that push have moved the rows already.
    /// To take them back would announce the older head, and withdraw the consent
    /// given for the newer one.
    #[tokio::test]
    async fn a_late_hook_takes_no_pull_request_back_to_an_older_head() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let latest = lag.push("pushed meanwhile");
        lag.hooks_of_the_push(&lag.recorded, &latest).await;
        let at_latest = vec![Some(latest.clone()), Some(latest.clone())];
        assert_eq!(lag.heads().await, at_latest);

        let server = lag.server();
        let params = lag.params(&server);
        let update = branch_move(&lag.recorded, &lag.tip);
        for found in [Some(lag.tip.as_str()), None] {
            let refreshed = crate::pull_request::refresh_open_heads(
                &lag.db,
                lag.target.repo_id,
                "feature",
                found,
                |pr| {
                    hold_head_of_branch(&params, &lag.target, pr, &update, HeadMover::Pusher, found)
                },
            )
            .await
            .expect("refresh");

            assert_eq!(lag.heads().await, at_latest, "found at {found:?}");
            assert!(refreshed.moved.is_empty());
            assert!(refreshed.unheld.is_empty(), "there is nothing to try again");
            assert_eq!(refreshed.stale_rows, 2);
        }
    }

    /// A push that arrives while a pull request is being merged. If the merge does not
    /// take place, the pull request is open again and about the new commit, which is
    /// announced and run like for any other.
    #[tokio::test]
    async fn a_pull_request_whose_merge_failed_follows_a_push_of_that_moment() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let first = rg_db::entities::pull_request::Entity::find()
            .one(&lag.db)
            .await
            .expect("read")
            .expect("the first pull request");
        assert!(rg_db::ops::pull_request_ops::claim_merge(
            &lag.db,
            first.id,
            "merge",
            None,
            |_| Vec::new()
        )
        .await
        .expect("claim it for a merge"));

        let merge_fails = async {
            loop {
                let heads = lag.heads().await;
                if heads.contains(&Some(lag.tip.clone())) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            rg_db::ops::pull_request_ops::restore_merge_claim(&lag.db, first.id)
                .await
                .expect("the merge did not take place");
        };
        tokio::join!(lag.hooks_of_the_push(&lag.recorded, &lag.tip), merge_fails);

        let at_tip = Some(lag.tip.clone());
        assert_eq!(lag.heads().await, [at_tip.clone(), at_tip]);
        assert_eq!(
            (lag.announced().await, lag.run().await),
            (both_at(&lag.tip), both_at(&lag.tip)),
            "announced and run"
        );
    }

    /// The branch goes on between the look that found the lag and the run that
    /// closes it. The hooks of that push owe the pull requests its commit; if they
    /// are lost as well, the next look finds that lag. Whichever it is, the commit
    /// is announced and run once.
    #[tokio::test]
    async fn a_commit_pushed_before_the_catch_up_is_announced_once() {
        for hooks_are_lost in [false, true] {
            let lag = Lag::new(migrated_memory_database().await).await;
            let latest = lag.push("pushed meanwhile");
            let server = lag.server();
            lag.catch_up(&server, &lag.recorded, &lag.tip);
            server.delivery_tracker.close();
            server.delivery_tracker.wait().await;

            if hooks_are_lost {
                let next_look = lag.server();
                if lag.heads().await != [Some(latest.clone()), Some(latest.clone())] {
                    lag.catch_up(&next_look, &lag.recorded, &latest);
                }
                next_look.delivery_tracker.close();
                next_look.delivery_tracker.wait().await;
            } else {
                lag.hooks_of_the_push(&lag.tip, &latest).await;
            }

            assert_eq!(
                (lag.announced().await, lag.run().await),
                (both_at(&latest), both_at(&latest)),
                "announced and run; hooks lost: {hooks_are_lost}"
            );
        }
    }

    /// The branch goes on while a catch-up that has moved the rows stands still at
    /// `place`, and the hooks of that push are done before it goes on. Answers with
    /// the commit pushed.
    async fn pushed_during_the_catch_up(lag: &Lag, place: standstill::Place) -> String {
        let server = lag.server();
        let update = [branch_move(&lag.recorded, &lag.tip)];
        let params = lag.params(&server);
        let latest = standstill::Standstill::new(place)
            .run(
                run_ref_move_hooks(&params, &update, RefMoveOrigin::HeadCatchUp),
                async {
                    let at_tip = Some(lag.tip.clone());
                    assert_eq!(lag.heads().await, [at_tip.clone(), at_tip], "{place:?}");
                    let latest = lag.push("pushed meanwhile");
                    lag.hooks_of_the_push(&lag.tip, &latest).await;
                    latest
                },
            )
            .await;
        let at_latest = Some(latest.clone());
        assert_eq!(
            lag.heads().await,
            [at_latest.clone(), at_latest],
            "{place:?}"
        );
        latest
    }

    /// The branch goes on after the catch-up has moved the rows, and the hooks of
    /// that push are done before it looks at the branch again. The commit it found is
    /// not the head any more, and it says nothing of it.
    #[tokio::test]
    async fn a_commit_pushed_during_the_catch_up_is_announced_once() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let latest = pushed_during_the_catch_up(&lag, standstill::Place::RowsMoved).await;

        assert_eq!(
            (lag.announced().await, lag.run().await),
            (both_at(&latest), both_at(&latest)),
            "announced and run"
        );
    }

    /// The branch goes on right after the catch-up has looked at it for the last time.
    /// The commit it found was the head then, and it owes it to the pull requests as the
    /// hooks of a push of its own would have: both commits are announced and run, each
    /// of them once.
    #[tokio::test]
    async fn a_commit_pushed_after_the_last_look_is_announced_beside_the_one_found() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let latest = pushed_during_the_catch_up(&lag, standstill::Place::BranchSeen).await;

        let mut both_commits = [both_at(&lag.tip), both_at(&latest)].concat();
        both_commits.sort();
        assert_eq!(
            (lag.announced().await, lag.run().await),
            (both_commits.clone(), both_commits),
            "announced and run"
        );
    }

    /// Who pushed what a catch-up finds is asked of the record of the pushes, and
    /// the consent to merge goes as it would have gone with the hooks of the push.
    #[tokio::test]
    async fn a_catch_up_judges_the_consent_by_the_recorded_push() {
        use rg_db::entities::{pr_event, pull_request};

        #[derive(Clone, Copy, Debug)]
        enum Push {
            ByTheOwner,
            ByAnAgentRun,
            ToAForkByAMaintainer,
            ToAForkByAFormerMaintainer,
        }
        for (push, reason) in [
            (Push::ByTheOwner, None),
            (Push::ByAnAgentRun, Some("agent_push")),
            (Push::ToAForkByAMaintainer, None),
            (
                Push::ToAForkByAFormerMaintainer,
                Some("push_without_write_access"),
            ),
        ] {
            let lag = Lag::new(migrated_memory_database().await).await;
            let pusher = lag.target.personal_owner_id.expect("an owner");
            if matches!(
                push,
                Push::ToAForkByAMaintainer | Push::ToAForkByAFormerMaintainer
            ) {
                let owner = rg_db::ops::user_ops::create_user(
                    &lag.db,
                    "base-owner",
                    "base-owner@example.invalid",
                    "",
                    "",
                )
                .await
                .expect("create the owner of the base repository");
                let base = crate::repo::service::create_repo(
                    &lag.db,
                    owner.id,
                    "base",
                    None,
                    false,
                    &lag.repo_root,
                    None,
                )
                .await
                .expect("create the base repository");
                pull_request::Entity::update_many()
                    .col_expr(
                        pull_request::Column::RepoId,
                        sea_orm::sea_query::Expr::value(base.id),
                    )
                    .col_expr(
                        pull_request::Column::HeadRepoId,
                        sea_orm::sea_query::Expr::value(lag.target.repo_id),
                    )
                    .exec(&lag.db)
                    .await
                    .expect("open the pull requests from a fork");
                crate::collaborator::service::add_collaborator(
                    &lag.db,
                    base.id,
                    pusher,
                    "write".to_string(),
                    None,
                )
                .await
                .expect("give the right to write");
            }
            rg_db::ops::branch_push_ops::record(
                &lag.db,
                lag.target.repo_id,
                "refs/heads/feature",
                &lag.tip,
                Some(pusher),
                None,
                matches!(push, Push::ByAnAgentRun).then_some(7),
            )
            .await
            .expect("record the push");
            if matches!(push, Push::ToAForkByAFormerMaintainer) {
                let base = pull_request::Entity::find()
                    .one(&lag.db)
                    .await
                    .expect("read a pull request")
                    .expect("it is open")
                    .repo_id;
                crate::collaborator::service::remove_collaborator(&lag.db, None, base, pusher)
                    .await
                    .expect("take the right to write back");
            }

            let server = lag.server();
            lag.catch_up(&server, &lag.recorded, &lag.tip);
            server.delivery_tracker.close();
            server.delivery_tracker.wait().await;

            assert_eq!(
                lag.heads().await,
                [Some(lag.tip.clone()), Some(lag.tip.clone())],
                "{push:?}"
            );
            let withdrawn: Vec<_> = pr_event::Entity::find()
                .all(&lag.db)
                .await
                .expect("read the timelines")
                .into_iter()
                .filter(|event| event.event_type == "auto_merge_disabled")
                .map(|event| {
                    let details: serde_json::Value =
                        serde_json::from_str(&event.metadata).expect("the details are JSON");
                    details["reason"].as_str().unwrap().to_string()
                })
                .collect();
            let expected: Vec<_> = reason.into_iter().flat_map(|reason| [reason; 2]).collect();
            assert_eq!(withdrawn, expected, "{push:?}");
        }
    }

    /// A pass that tries again brings every pull request of the branch to its head,
    /// one that was opened meanwhile too. That one is owed what the others are:
    /// nobody finds it behind any more.
    #[tokio::test]
    async fn a_pull_request_moved_by_a_later_try_is_announced() {
        let lag = Lag::new(migrated_memory_database().await).await;
        let left_behind = rg_db::entities::pull_request::Entity::find()
            .filter(rg_db::entities::pull_request::Column::Number.eq(1))
            .one(&lag.db)
            .await
            .expect("read a pull request")
            .expect("it is open");
        let server = lag.server();
        synchronize_pull_requests(
            &lag.params(&server),
            &lag.target,
            "feature",
            &branch_move(&lag.recorded, &lag.tip),
            None,
            PullRequestRuns::All,
            HeadMover::Pusher,
            Some(&HashSet::from([left_behind.id])),
            true,
        )
        .await;

        assert_eq!(
            (lag.heads().await, lag.announced().await, lag.run().await),
            (
                vec![Some(lag.tip.clone()), Some(lag.tip.clone())],
                both_at(&lag.tip),
                both_at(&lag.tip)
            )
        );
    }

    /// The hooks run auto-merge, auto-merge moves a branch, and that move is fed
    /// back into the hooks. Modelled here at its worst: *every* update produces
    /// another, forever. The loop must still end — before card_87c4912c51ed this
    /// shape did not exist at all, and the obvious way to write it (recursion)
    /// would have had no bound.
    #[test]
    fn a_self_feeding_cascade_stops_at_the_depth_limit() {
        let mut cascade = RefUpdateCascade::new(1, &[moved("refs/heads/main", "commit-0")], None);
        let mut processed = 0usize;

        while let Some(Move { repo_id, depth, .. }) = cascade.next() {
            processed += 1;
            assert!(
                processed <= MAX_MERGE_CASCADE_DEPTH + 1,
                "the cascade ran past its own bound — this is the infinite \
                 hook → merge → hook loop the work list exists to prevent"
            );
            // Each round mints a fresh commit, so the seen-set cannot stop it:
            // only the depth limit can.
            if !may_merge_at(depth) {
                continue;
            }
            cascade.extend(
                repo_id,
                [moved("refs/heads/main", &format!("commit-{}", depth + 1))],
                depth + 1,
                None,
            );
        }

        assert_eq!(
            processed,
            MAX_MERGE_CASCADE_DEPTH + 1,
            "the chain must run exactly the allowed depth (the seed plus \
             {MAX_MERGE_CASCADE_DEPTH} follow-ups) and then stop"
        );
    }

    /// A cycle that returns to a ref move already handled is the cheaper half of
    /// the bound, and the one that actually fires: a merge commit is unique, so
    /// seeing the same `(refname, new_sha)` twice means the chain closed a loop.
    #[test]
    fn the_same_ref_move_is_never_processed_twice() {
        let mut cascade =
            RefUpdateCascade::new(1, &[moved("refs/heads/main", "merge-commit")], None);
        let mut processed = 0usize;

        while let Some(Move {
            repo_id,
            update,
            depth,
            ..
        }) = cascade.next()
        {
            processed += 1;
            assert!(processed <= 2, "a repeated ref move must not be re-run");
            cascade.extend(repo_id, [update], depth + 1, None);
        }

        assert_eq!(
            processed, 1,
            "the second sighting of the same (refname, new_sha) must be dropped"
        );
    }

    /// The same `(refname, new_sha)` in a *different* repository is a different
    /// ref move: a fork PR merges into the upstream repository, so the moves a
    /// cascade discovers are not all in the repository that received the push,
    /// and deduplicating them by name alone would silently drop the upstream's
    /// hooks (card_73a1ec5b32f3).
    #[test]
    fn the_same_ref_name_in_another_repository_is_not_deduplicated() {
        let mut cascade =
            RefUpdateCascade::new(1, &[moved("refs/heads/main", "merge-commit")], None);
        cascade.extend(2, [moved("refs/heads/main", "merge-commit")], 1, None);

        let mut repos: Vec<i64> = Vec::new();
        while let Some(Move { repo_id, .. }) = cascade.next() {
            repos.push(repo_id);
        }

        assert_eq!(
            repos,
            vec![1, 2],
            "both repositories owe hooks for their own branch move"
        );
    }

    /// The hook run a merge owes must stay on the *tracked* spawn path, for the
    /// reason the pushed one does: whoever merged already has its response, so a
    /// bare `tokio::spawn` would be severed by a SIGTERM seconds later with no
    /// trace that the work was owed (card_8d4148774f32). `rg-http` guards its own
    /// half of this in `git_http.rs`.
    #[test]
    fn merged_ref_hooks_are_detached_through_the_delivery_tracker() {
        fn one_call(source: &str, name: &str) -> Result<rust_source::CallSite, String> {
            let calls = rust_source::production_function_call_sites(
                source,
                "spawn_for_merged_refs",
                &[name],
            );
            match calls.as_slice() {
                [call] => Ok(*call),
                _ => Err(format!(
                    "expected one `{name}` call in production `spawn_for_merged_refs`, found {}",
                    calls.len()
                )),
            }
        }

        fn contract(source: &str) -> Result<(), String> {
            let spawn = one_call(source, "self.delivery_tracker.spawn")?;
            let run = one_call(source, "run_with_origin")?;
            if !rust_source::call_site_contains(source, spawn, run) {
                return Err(format!(
                    "merge hook run at push_hooks.rs:{} is outside the tracked spawn at push_hooks.rs:{}",
                    run.line, spawn.line
                ));
            }
            Ok(())
        }

        fn without_call(source: &str, name: &str) -> String {
            let call = one_call(source, name).expect("mutation target must exist");
            let name_at = source[..call.open_paren]
                .rfind(name)
                .expect("call name must precede its opening parenthesis");
            let mut mutated = source.to_owned();
            mutated.replace_range(name_at..name_at + name.len(), &" ".repeat(name.len()));
            mutated
        }

        let source = include_str!("push_hooks.rs");
        contract(source).unwrap_or_else(|error| panic!("{error}"));

        for name in ["self.delivery_tracker.spawn", "run_with_origin"] {
            let mutated = without_call(source, name);
            assert!(
                contract(&mutated).is_err(),
                "removing `{name}` from production `spawn_for_merged_refs` must fail this guard"
            );
        }
    }

    #[test]
    fn merged_ref_tracking_guard_requires_the_run_inside_the_tracked_spawn() {
        const SOURCE: &str = r#"
fn spawn_for_merged_refs() {
    self.delivery_tracker.spawn(async move {});
    context.run();
}
"#;

        let spawn = rust_source::production_function_call_sites(
            SOURCE,
            "spawn_for_merged_refs",
            &["self.delivery_tracker.spawn"],
        );
        let run =
            rust_source::production_function_call_sites(SOURCE, "spawn_for_merged_refs", &["run"]);
        assert!(
            !rust_source::call_site_contains(SOURCE, spawn[0], run[0]),
            "a tracked spawn elsewhere in the function must not bless an untracked hook run"
        );
    }

    /// The bound must not punish a legitimate push: `git push --tags` carries one
    /// update per tag, all of them at depth 0.
    #[test]
    fn a_wide_push_batch_is_not_mistaken_for_a_cascade() {
        let updates: Vec<RefUpdate> = (0..50)
            .map(|index| moved(&format!("refs/tags/v{index}"), &format!("tag-{index}")))
            .collect();
        let mut cascade = RefUpdateCascade::new(1, &updates, None);

        let mut processed = 0usize;
        while cascade.next().is_some() {
            processed += 1;
        }

        assert_eq!(
            processed, 50,
            "every ref of a wide push must be processed — the depth limit bounds \
             chains of merges, not the size of one push"
        );
    }
}

/// The seed lookup decides whether *any* hook runs at all, and it runs after the
/// client already has its "push accepted". When it cannot reach the database,
/// the only record that CI, webhooks, PR maintenance and the watch fan-out were
/// skipped is one warning line — so that line must not blame a missing
/// repository (card_39515539e787).
#[cfg(test)]
mod seed_lookup_tests {
    use super::*;
    use crate::test_support::{migrated_memory_database, CapturedLogs};
    use sea_orm::ConnectionTrait;
    use std::future::Future;
    use std::pin::Pin;

    /// A CI engine that is never reached: both tests return before the cascade
    /// starts, and a double that panics would prove that as loudly as one that
    /// answers.
    struct UnreachableCi;

    impl CiTrigger for UnreachableCi {
        fn has_ci_config(&self, _repo_path: &Path, _commit_sha: &str) -> bool {
            unreachable!("the seed lookup returns before any hook runs")
        }

        fn has_workflow_for_event(&self, _query: crate::ci::WorkflowEventQuery<'_>) -> bool {
            unreachable!("the seed lookup returns before any hook runs")
        }

        fn trigger_pipeline<'a>(
            &'a self,
            _params: crate::ci::TriggerPipelineParams<'a>,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<i64>> + Send + 'a>> {
            unreachable!("the seed lookup returns before any hook runs")
        }

        fn resume_pipeline<'a>(
            &'a self,
            _params: crate::ci::ResumePipelineParams<'a>,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            unreachable!("the seed lookup returns before any hook runs")
        }
    }

    /// Run the hooks against `db` for one branch move, exactly as a transport
    /// would once the pack is stored.
    async fn run_hooks(db: &DatabaseConnection) {
        let ci = UnreachableCi;
        let delivery_tracker = crate::task_tracker::TaskTracker::new();
        let repo_root = PathBuf::from("/repos");
        post_push_hooks(
            &PostPushParams {
                db,
                repo_root: &repo_root,
                repo_id: 1,
                pusher_id: None,
                origin: PushOrigin::default(),
                docker_enabled: false,
                external_runners: false,
                allow_host_runner: false,
                jwt_secret: None,
                encryption_key: None,
                notifier: None,
                smtp_config: &None,
                ci_engine: &ci,
                external_url: None,
                delivery_tracker: &delivery_tracker,
                write_pool: None,
                storage_limits: Default::default(),
            },
            &[RefUpdate {
                old_sha: "0".repeat(40),
                new_sha: "a".repeat(40),
                refname: "refs/heads/main".to_string(),
                status: "ok".to_string(),
                message: String::new(),
            }],
        )
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_seed_lookup_that_could_not_run_names_the_database_failure() {
        let db = migrated_memory_database().await;
        db.execute_unprepared("PRAGMA foreign_keys = OFF;\nDROP TABLE repositories;")
            .await
            .expect("break the lookup the seed starts from");
        let (logs, _guard) = CapturedLogs::capture();

        // The push itself already succeeded; the hooks must not take the
        // process down with them.
        run_hooks(&db).await;

        let rendered = logs.rendered();
        for expected in [
            "Post-push: repo lookup failed, skipping hooks",
            "repo_id=1",
            "no such table: repositories",
        ] {
            assert!(
                rendered.contains(expected),
                "missing `{expected}` in {rendered}"
            );
        }
        assert!(
            !rendered.contains("repo not found in DB"),
            "a database outage must not be reported as a missing repository: {rendered}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_genuinely_absent_repository_still_reads_as_not_found() {
        let db = migrated_memory_database().await;
        let (logs, _guard) = CapturedLogs::capture();

        run_hooks(&db).await;

        let rendered = logs.rendered();
        assert!(
            rendered.contains("Post-push: repo not found in DB, skipping hooks"),
            "a repository that is simply absent must keep its own message: {rendered}"
        );
        assert!(
            !rendered.contains("repo lookup failed"),
            "nothing failed here — the lookup ran and answered `no such repository`: {rendered}"
        );
    }
}
