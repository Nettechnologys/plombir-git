//! card_9ff26bb95dc9: the gate judges `pr.head_sha`, the merge takes the branch.
//!
//! `pr.head_sha` is moved by the post-push hook, which is a detached task, so
//! between "`refs/heads/feature` moved to H2" and "the pull request row says
//! H2" there is a window. Inside it, branch protection counts approvals and
//! looks up status checks for H — and the merge that follows used to take
//! whatever the branch pointed at, i.e. H2: a commit no rule above ever looked
//! at, merged into a protected branch on the strength of another commit's
//! green pipeline.
//!
//! Auto-merge widens the same window on its own: it is woken *by* a green
//! pipeline for one specific commit (`try_auto_merges_for_head_commit` selects
//! pull requests by `head_sha == commit_sha`), so the commit it is about is in
//! the caller's hands and simply never reached the merge.
//!
//! Both halves are pinned here, and separately, because they are two different
//! mechanisms: the caller's own pin (`try_auto_merge` passing `pr.head_sha`)
//! and the gate's verdict (`check_merge_allowed` returning the head it judged,
//! which pins the REST path too). Either one alone would keep a test using
//! both of them green, so each has a fixture the other cannot rescue.

use sea_orm::Set;

use crate::common::git;

pub(crate) struct Fixture {
    _directory: tempfile::TempDir,
    pub(crate) db: sea_orm::DatabaseConnection,
    pub(crate) repo_root: std::path::PathBuf,
    pub(crate) owner: rg_db::entities::user::Model,
    pub(crate) repo: rg_db::entities::repository::Model,
    /// The worktree the fixture pushes from — the author's clone.
    worktree: tempfile::TempDir,
    /// The head commit the pull request row names.
    head_sha: String,
}

/// A repository with `main` and `feature`, and an open pull request from one to
/// the other whose row names the current tip of `feature`.
pub(crate) async fn fixture(name: &str) -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = crate::common::migrated_sqlite(&directory.path().join("test.db"), 2).await;
    let repo_root = directory.path().join("repos");

    let owner = rg_db::ops::user_ops::create_user(
        &db,
        name,
        &format!("{name}@example.invalid"),
        "",
        "Pin Owner",
    )
    .await
    .expect("create the account the repository hangs off");

    let repo =
        rg_core::repo::service::create_repo(&db, owner.id, name, None, false, &repo_root, None)
            .await
            .expect("create the repository");

    let worktree = tempfile::tempdir().expect("create the author's worktree");
    let path = worktree.path();
    let path_arg = path.to_str().expect("UTF-8 worktree path");
    let bare = repo_root.join(format!("{name}/{name}.git"));
    let bare_arg = bare.to_str().expect("UTF-8 bare repository path");

    git(&["init", "-q", "-b", "main", path_arg], None);
    git(&["config", "user.name", "Pin Author"], Some(path));
    git(&["config", "user.email", "pin@example.invalid"], Some(path));
    std::fs::write(path.join("base.txt"), "base\n").expect("write the base file");
    git(&["add", "."], Some(path));
    git(&["commit", "-qm", "base"], Some(path));
    git(&["remote", "add", "origin", bare_arg], Some(path));
    git(&["push", "-q", "origin", "main"], Some(path));

    git(&["checkout", "-q", "-b", "feature"], Some(path));
    std::fs::write(path.join("feature.txt"), "reviewed\n").expect("write the reviewed file");
    git(&["add", "."], Some(path));
    git(
        &["commit", "-qm", "the commit CI went green on"],
        Some(path),
    );
    git(&["push", "-q", "origin", "feature"], Some(path));
    let head_sha = rev_parse(path, "HEAD");

    let now = chrono::Utc::now();
    rg_db::ops::pull_request_ops::create(
        &db,
        rg_db::entities::pull_request::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo.id),
            number: Set(1),
            title: Set("a pull request whose head can move".to_string()),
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
            head_sha: Set(Some(head_sha.clone())),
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
            merged_at: Set(None),
            closed_at: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
            closing_issues: sea_orm::NotSet,
        },
    )
    .await
    .expect("create the pull request");

    Fixture {
        _directory: directory,
        db,
        repo_root,
        owner,
        repo,
        worktree,
        head_sha,
    }
}

fn rev_parse(cwd: &std::path::Path, rev: &str) -> String {
    rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run(&["rev-parse", rev], Some(cwd))
        .expect("run git rev-parse")
        .stdout_str()
        .trim()
        .to_string()
}

fn bare_path(fixture: &Fixture) -> std::path::PathBuf {
    fixture.repo_root.join(format!(
        "{}/{}.git",
        fixture.owner.username, fixture.repo.name
    ))
}

/// The push an author makes after the review and after CI went green, while the
/// pull request row still names the commit both were about.
fn move_the_head_branch(fixture: &Fixture) -> String {
    let path = fixture.worktree.path();
    std::fs::write(path.join("feature.txt"), "pushed after the verdict\n")
        .expect("rewrite the reviewed file");
    git(&["add", "."], Some(path));
    git(&["commit", "-qm", "pushed after the verdict"], Some(path));
    git(&["push", "-q", "origin", "feature"], Some(path));
    let moved = rev_parse(path, "HEAD");
    assert_ne!(
        moved, fixture.head_sha,
        "the head branch has to actually move"
    );
    assert_eq!(
        rev_parse(&bare_path(fixture), "refs/heads/feature"),
        moved,
        "the served repository is the one whose branch moved"
    );
    moved
}

/// Enable auto-merge on the pull request, the way `PUT .../auto-merge` does.
async fn enable_auto_merge(fixture: &Fixture) {
    enable_auto_merge_of(fixture, &fixture.head_sha).await;
}

/// [`enable_auto_merge`] by somebody who has seen `head`.
async fn enable_auto_merge_of(fixture: &Fixture, head: &str) {
    rg_core::pull_request::enable_auto_merge(
        &fixture.db,
        &fixture.owner.username,
        &fixture.repo.name,
        1,
        rg_core::pull_request::MergeStrategy::Merge,
        fixture.owner.id,
        Some(head),
    )
    .await
    .expect("enable auto-merge");
}

/// Protect `main` with `require_status_check` and give the pull request's head
/// commit the green pipeline that rule looks for.
async fn protect_main_with_a_green_pipeline(fixture: &Fixture) {
    rg_core::branch_protection::service::create_protection(
        &fixture.db,
        None,
        &fixture.owner.username,
        &fixture.repo.name,
        "main".to_string(),
        true,
        true,
        None,
        false,
        None,
        true,
        false,
        None,
    )
    .await
    .expect("protect main");

    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &fixture.db,
        fixture.repo.id,
        &fixture.head_sha,
        "refs/heads/feature",
        "push",
        Some(fixture.owner.id),
    )
    .await
    .expect("record the pipeline the rule looks up");
    rg_db::ops::pipeline_ops::update_pipeline_status(
        &fixture.db,
        pipeline.id,
        "success",
        None,
        None,
    )
    .await
    .expect("the pipeline is the green one");
}

async fn try_auto_merge(
    fixture: &Fixture,
) -> anyhow::Result<rg_core::pull_request::AutoMergeOutcome> {
    rg_core::pull_request::try_auto_merge(
        &fixture.db,
        &fixture.repo_root,
        &fixture.owner.username,
        &fixture.repo.name,
        1,
        &Default::default(),
    )
    .await
}

/// The unpinned REST path: `POST .../pulls/{n}/merge` passes no head of its own.
async fn merge_over_rest(fixture: &Fixture) -> anyhow::Result<rg_core::pull_request::MergeResult> {
    rg_core::pull_request::merge_pr(
        &fixture.db,
        &fixture.repo_root,
        &fixture.owner.username,
        &fixture.repo.name,
        1,
        fixture.owner.id,
        rg_core::pull_request::MergeStrategy::Merge,
        None,
        None,
        &Default::default(),
    )
    .await
}

fn assert_head_moved_refusal(error: &anyhow::Error, what: &str) {
    let message = rg_core::error::client_facing_message(error).unwrap_or_else(|| {
        panic!("{what} must be a refusal the caller can read, not a server failure: {error:#}")
    });
    assert_eq!(
        message, "the pull request head moved after it was verified; retry the merge",
        "{what} refused for the wrong reason"
    );
}

/// The card's acceptance case. Auto-merge is woken by the green pipeline of one
/// commit, branch protection counts that commit's checks — and the branch has
/// since moved on. Before the pin this merged the moved head.
#[tokio::test]
async fn a_protected_branch_does_not_auto_merge_a_head_the_rules_never_saw() {
    let fixture = fixture("pinprotected").await;
    protect_main_with_a_green_pipeline(&fixture).await;
    enable_auto_merge(&fixture).await;
    let base_before = rev_parse(&bare_path(&fixture), "refs/heads/main");
    let moved = move_the_head_branch(&fixture);

    let error = try_auto_merge(&fixture)
        .await
        .err()
        .unwrap_or_else(|| panic!("the moved head {moved} must not be merged"));
    assert_head_moved_refusal(&error, "an auto-merge onto a protected branch");

    assert_eq!(
        rev_parse(&bare_path(&fixture), "refs/heads/main"),
        base_before,
        "the protected branch must not have moved: the only commit with approvals \
         and a green pipeline is no longer what the head branch names"
    );
}

/// The caller's own pin, with the gate's verdict removed from the picture: on an
/// unprotected base branch `check_merge_allowed` judges no head at all, so the
/// only thing standing between the green pipeline's commit and the branch tip is
/// `try_auto_merge` passing `pr.head_sha` down.
#[tokio::test]
async fn auto_merge_does_not_merge_a_head_it_was_not_woken_for() {
    let fixture = fixture("pinunprotected").await;
    enable_auto_merge(&fixture).await;
    let base_before = rev_parse(&bare_path(&fixture), "refs/heads/main");
    let moved = move_the_head_branch(&fixture);

    let error = try_auto_merge(&fixture)
        .await
        .err()
        .unwrap_or_else(|| panic!("the moved head {moved} must not be merged"));
    assert_head_moved_refusal(&error, "an auto-merge of a head that moved");

    assert_eq!(
        rev_parse(&bare_path(&fixture), "refs/heads/main"),
        base_before,
        "auto-merge merged a commit no pipeline of this pull request ever ran on"
    );
}

/// Somebody else moves the base branch of `fixture` while a rebase is pushed onto
/// it, the next `times`. Returns where they move it the first time.
fn lose_the_base(fixture: &Fixture, times: usize) -> String {
    use std::os::unix::fs::PermissionsExt;

    let path = fixture.worktree.path();
    git(&["checkout", "-q", "-b", "other", "main"], Some(path));
    std::fs::write(path.join("other.txt"), "other\n").expect("write the other file");
    git(&["add", "."], Some(path));
    git(&["commit", "-qm", "somebody else's merge"], Some(path));
    git(&["push", "-q", "origin", "other"], Some(path));
    let other = rev_parse(path, "HEAD");
    let base = rev_parse(path, "main");
    let hook = bare_path(fixture).join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncat >/dev/null\ncd \"${{GIT_DIR:-.}}\" || exit 1\n\
             [ \"$(cat lost 2>/dev/null | wc -l)\" -ge {times} ] && exit 0\necho >>lost\n\
             if grep -q {other} refs/heads/main; then tip={base}; else tip={other}; fi\n\
             echo $tip >refs/heads/main\nexit 1\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    other
}

fn times_lost(fixture: &Fixture) -> usize {
    let lost = std::fs::read(bare_path(fixture).join("lost")).expect("nothing was lost");
    lost.len()
}

/// Nothing wakes an auto-merge a second time when somebody else's merge gets to
/// the base branch first, so it goes onto the new tip by itself.
#[tokio::test]
async fn an_auto_merge_that_lost_the_base_branch_goes_onto_the_new_tip() {
    let fixture = fixture("pin-lost-base").await;
    let bare = bare_path(&fixture);
    let other = lose_the_base(&fixture, 1);
    rg_core::pull_request::enable_auto_merge(
        &fixture.db,
        &fixture.owner.username,
        &fixture.repo.name,
        1,
        rg_core::pull_request::MergeStrategy::Rebase,
        fixture.owner.id,
        Some(&fixture.head_sha),
    )
    .await
    .expect("enable auto-merge");

    let outcome = try_auto_merge(&fixture).await.expect("the second attempt");

    assert_eq!(times_lost(&fixture), 1);
    assert_eq!(outcome.status, "merged", "{:?}", outcome.reason);
    assert_eq!(rev_parse(&bare, "refs/heads/main^"), other);
}

/// A repository without workflows.
/// Whatever failed an attempt may fail every other write of the server as well,
/// so an auto-merge that is still wanted must not depend on one.
#[tokio::test]
async fn a_failed_auto_merge_stays_on_without_a_write_that_says_so() {
    use sea_orm::ConnectionTrait;

    let fixture = fixture("failedstayson").await;
    enable_auto_merge(&fixture).await;
    for trigger in [
        "CREATE TRIGGER no_merge BEFORE UPDATE OF state ON pull_requests \
         WHEN NEW.state = 'merging' BEGIN SELECT RAISE(ABORT, 'out of order'); END",
        "CREATE TRIGGER no_flag BEFORE UPDATE OF auto_merge_enabled ON pull_requests \
         WHEN NEW.auto_merge_enabled <> OLD.auto_merge_enabled \
         BEGIN SELECT RAISE(ABORT, 'out of order'); END",
    ] {
        fixture.db.execute_unprepared(trigger).await.unwrap();
    }

    let error = try_auto_merge(&fixture)
        .await
        .expect_err("the merge itself had to fail");

    assert!(format!("{error:#}").contains("claim PR merge"), "{error:#}");
    let pr = rg_db::ops::pull_request_ops::find_by_repo_and_number(&fixture.db, fixture.repo.id, 1)
        .await
        .unwrap()
        .unwrap();
    assert!(pr.auto_merge_enabled, "the auto-merge was lost");
}

/// A pull request that was closed and opened again waits for nobody's merge.
#[tokio::test]
async fn an_auto_merge_does_not_come_back_with_a_reopened_pull_request() {
    let fixture = fixture("reopenedoff").await;
    enable_auto_merge(&fixture).await;
    for state in ["closed", "open"] {
        rg_core::pull_request::update_pr(
            &fixture.db,
            &fixture.repo_root,
            &fixture.owner.username,
            &fixture.repo.name,
            1,
            None,
            None,
            Some(state.to_string()),
            None,
            fixture.owner.id,
            None,
        )
        .await
        .unwrap();
    }

    let waiting = rg_db::ops::pull_request_ops::list_waiting_auto_merges(&fixture.db)
        .await
        .unwrap();
    assert!(waiting.is_empty(), "{waiting:?}");
    let outcome = try_auto_merge(&fixture).await.unwrap();
    assert_eq!(outcome.status, "disabled");
}

struct NoCi;

impl rg_core::ci::CiTrigger for NoCi {
    fn has_ci_config(&self, _repo_path: &std::path::Path, _commit_sha: &str) -> bool {
        false
    }

    fn has_workflow_for_event(&self, _query: rg_core::ci::WorkflowEventQuery<'_>) -> bool {
        false
    }

    fn trigger_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::TriggerPipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<i64>> + Send + 'a>> {
        unreachable!("there is no workflow to run")
    }

    fn resume_pipeline<'a>(
        &'a self,
        _params: rg_core::ci::ResumePipelineParams<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        unreachable!("there is no workflow to run")
    }
}

async fn enqueue_a_rebase(fixture: &Fixture) {
    rg_db::ops::merge_queue_ops::enqueue(
        &fixture.db,
        fixture.repo.id,
        1,
        fixture.owner.id,
        "rebase",
    )
    .await
    .expect("enqueue")
    .expect("the pull request is there");
}

/// One pass over the queue, which must end.
async fn queue_pass(
    fixture: &Fixture,
) -> rg_core::pull_request::MergeQueueRun<rg_core::pull_request::MergeQueueProcessResult> {
    let ci = rg_core::pull_request::ci::PipelineCi {
        trigger: &NoCi,
        write_pool: None,
        docker_enabled: false,
        external_runners: false,
        allow_host_runner: false,
        jwt_secret: None,
        encryption_key: None,
        external_url: None,
        notifier: None,
        storage_limits: Default::default(),
    };
    let pass = rg_core::pull_request::process_repository_with_ci(
        &fixture.db,
        &fixture.repo_root,
        &fixture.repo,
        &ci,
    );
    tokio::time::timeout(std::time::Duration::from_secs(30), pass)
        .await
        .expect("the pass goes round in circles")
}

/// card_8b3d6710eaa7: losing that race is not a fault of the pull request, so its
/// queue entry is not failed for it either.
#[tokio::test]
async fn a_queued_merge_that_lost_the_base_branch_goes_onto_the_new_tip() {
    let fixture = fixture("pin-lost-queue").await;
    let bare = bare_path(&fixture);
    let other = lose_the_base(&fixture, 1);
    enqueue_a_rebase(&fixture).await;

    let run = queue_pass(&fixture).await;

    assert!(run.error.is_none(), "{:?}", run.error);
    assert_eq!(times_lost(&fixture), 1);
    assert_eq!(run.done.merged, vec![1], "{:?}", run.done);
    assert_eq!(rev_parse(&bare, "refs/heads/main^"), other);
}

/// A base branch that never stands still does not keep a pass from the other
/// repositories: it comes back to the entry the next time (review W16Q-N5).
#[tokio::test]
async fn a_queued_merge_that_keeps_losing_the_base_branch_waits_for_the_next_pass() {
    let fixture = fixture("pin-lost-often").await;
    lose_the_base(&fixture, 20);
    enqueue_a_rebase(&fixture).await;

    let run = queue_pass(&fixture).await;
    assert!(run.error.is_none(), "{:?}", run.error);
    assert_eq!(times_lost(&fixture), 6, "{:?}", run.done);
    assert!(run.done.waiting_reason.is_some(), "{:?}", run.done);
    let entry = rg_db::ops::merge_queue_ops::find_by_pr(&fixture.db, 1);
    let entry = entry.await.unwrap().expect("the entry stays");
    assert_eq!(entry.status, "queued");

    std::fs::remove_file(bare_path(&fixture).join("hooks/pre-receive")).unwrap();
    let run = queue_pass(&fixture).await;
    assert_eq!(run.done.merged, vec![1], "{:?}", run.done);
}

/// The gate's verdict, with the caller's pin removed from the picture: the REST
/// path pins nothing itself, so what refuses here is `check_merge_allowed`
/// carrying the head it judged. Without it, a protected branch merges a commit
/// whose approvals and status checks belong to an earlier one.
#[tokio::test]
async fn the_rest_path_merges_the_commit_branch_protection_judged() {
    let fixture = fixture("pinrest").await;
    protect_main_with_a_green_pipeline(&fixture).await;
    let base_before = rev_parse(&bare_path(&fixture), "refs/heads/main");
    let moved = move_the_head_branch(&fixture);

    let error = merge_over_rest(&fixture)
        .await
        .err()
        .unwrap_or_else(|| panic!("the moved head {moved} must not be merged"));
    assert_head_moved_refusal(&error, "a REST merge onto a protected branch");

    assert_eq!(
        rev_parse(&bare_path(&fixture), "refs/heads/main"),
        base_before,
        "the protected branch moved onto a commit its own rules never judged"
    );
}

/// The other half, and the one a pin that refuses everything would break: a head
/// that stayed put is the head both the rule and the caller are about, so both
/// paths still merge it.
#[tokio::test]
async fn a_head_that_stayed_put_still_merges_on_both_paths() {
    let auto = fixture("pinstillauto").await;
    protect_main_with_a_green_pipeline(&auto).await;
    enable_auto_merge(&auto).await;
    let outcome = try_auto_merge(&auto)
        .await
        .expect("auto-merge the verified head");
    assert_eq!(
        outcome.status, "merged",
        "the head never moved, so nothing was there to refuse: {:?}",
        outcome.reason
    );
    assert_ne!(
        rev_parse(&bare_path(&auto), "refs/heads/main"),
        rev_parse(&bare_path(&auto), "refs/heads/feature"),
        "a merge commit, not a fast-forward, is what this strategy makes"
    );

    let rest = fixture("pinstillrest").await;
    protect_main_with_a_green_pipeline(&rest).await;
    let base_before = rev_parse(&bare_path(&rest), "refs/heads/main");
    merge_over_rest(&rest)
        .await
        .expect("merge the verified head");
    assert_ne!(
        rev_parse(&bare_path(&rest), "refs/heads/main"),
        base_before,
        "the REST path refused a head that had not moved"
    );
}

/// The row follows the branch only after a while. A merge that nothing pins takes
/// the tip of the branch, and the row of the merged pull request names that commit:
/// it is not open any more, so nobody would correct it later.
#[tokio::test]
async fn a_merged_pull_request_names_the_head_that_was_merged() {
    use rg_core::pull_request::MergeStrategy;
    for strategy in [
        MergeStrategy::Merge,
        MergeStrategy::Squash,
        MergeStrategy::Rebase,
    ] {
        let fixture = fixture(&format!("pinmerged{}", strategy.as_str())).await;
        let moved = move_the_head_branch(&fixture);
        rg_core::pull_request::merge_pr(
            &fixture.db,
            &fixture.repo_root,
            &fixture.owner.username,
            &fixture.repo.name,
            1,
            fixture.owner.id,
            strategy,
            None,
            None,
            &Default::default(),
        )
        .await
        .expect("merge the tip of the branch");
        let pr = rg_core::pull_request::get_pr(
            &fixture.db,
            &fixture.owner.username,
            &fixture.repo.name,
            1,
        )
        .await
        .expect("read the pull request");
        assert_eq!(pr.state, "merged");
        assert_eq!(pr.head_sha, Some(moved), "{:?}", pr.merge_strategy);
    }
}

/// Who names no commit agrees to the head there was when they asked. A
/// transaction that starts again, or that waited for another writer, reads the
/// row anew, and what it finds there by then is not what they agreed to.
#[tokio::test]
async fn a_request_that_names_no_commit_stays_with_the_head_it_began_with() {
    use rg_core::pull_request::{enable_auto_merge, merge_queue, MergeStrategy};
    use sea_orm::{ConnectionTrait, EntityTrait};

    let fixture = fixture("pin-one-request").await;
    let db = &fixture.db;
    let row = || async {
        rg_db::entities::pull_request::Entity::find()
            .one(db)
            .await
            .unwrap()
            .unwrap()
    };
    let queued = || async {
        rg_db::ops::merge_queue_ops::list_by_repo(db, fixture.repo.id)
            .await
            .unwrap()
            .len()
    };
    let refused = |error: anyhow::Error| {
        let conflict = error
            .downcast_ref::<rg_core::error::Conflict>()
            .unwrap_or_else(|| panic!("{error:?}"));
        assert!(conflict.head_moved, "{conflict:?}");
    };
    let enqueue = |pr| {
        merge_queue::enqueue(
            db,
            &fixture.repo,
            pr,
            fixture.owner.id,
            MergeStrategy::Merge,
            None,
        )
    };
    let auto_merge = || {
        enable_auto_merge(
            db,
            &fixture.owner.username,
            &fixture.repo.name,
            1,
            MergeStrategy::Merge,
            fixture.owner.id,
            None,
        )
    };

    let at_the_start = row().await;
    let moved = format!("UPDATE pull_requests SET head_sha = '{}'", "b".repeat(40));
    db.execute_unprepared(&moved).await.unwrap();
    refused(enqueue(&at_the_start).await.expect_err("the head moved"));
    assert_eq!(queued().await, 0);
    let now = row().await;
    enqueue(&now).await.expect("the control: nothing moved");
    assert_eq!(queued().await, 1);

    // Its first statement takes the pull request out of the queue; the row is
    // read after that.
    db.execute_unprepared(&format!(
        "CREATE TRIGGER move_the_head AFTER UPDATE ON merge_queue_entries BEGIN \
         UPDATE pull_requests SET head_sha = '{}'; END",
        "c".repeat(40)
    ))
    .await
    .unwrap();
    refused(auto_merge().await.expect_err("the head moved"));
    assert!(!row().await.auto_merge_enabled);
    assert_eq!(queued().await, 1, "it stays where it was");
    db.execute_unprepared("DROP TRIGGER move_the_head")
        .await
        .unwrap();
    auto_merge().await.expect("the control: nothing moved");
    assert!(row().await.auto_merge_enabled);
}

/// The third site of the same root, one step upstream of the merge: the diff a
/// reviewer approves.
///
/// It used to be computed from `refs/heads/<head>` — the branch tip — while the
/// approval the reviewer then submits is recorded against `pr.head_sha`, and the
/// merge is now pinned to that same commit. Left as it was, the fix above would
/// have moved the window rather than closed it: the reviewer would read the
/// content of H2 and hand a green light to H.
#[tokio::test]
async fn the_diff_shows_the_commit_the_review_will_be_recorded_against() {
    let fixture = fixture("pindiff").await;
    let moved = move_the_head_branch(&fixture);

    let diff = rg_core::pull_request::compute_diff(
        &fixture.db,
        &fixture.repo_root,
        &fixture.owner.username,
        &fixture.repo.name,
        1,
    )
    .await
    .expect("compute the pull request diff");

    let patch = diff
        .files_changed
        .iter()
        .find(|file| file.path == "feature.txt")
        .and_then(|file| file.patch.clone())
        .expect("the changed file carries its patch");
    assert!(
        patch.contains("reviewed"),
        "the diff must show the head the pull request row names ({}), \
         which is what an approval submitted now is recorded against: {patch}",
        fixture.head_sha
    );
    assert!(
        !patch.contains("pushed after the verdict"),
        "the diff shows the branch tip {moved}, which no approval will cover: {patch}"
    );
}

pub(crate) mod fork_auto_merge_approval_tests {
    use super::*;
    use rg_db::entities::pull_request;
    use rg_db::ops::pull_request_ops;
    use sea_orm::ActiveModelTrait;

    pub(crate) async fn fork(f: &Fixture) -> rg_db::entities::repository::Model {
        let forker = rg_db::ops::user_ops::create_user(
            &f.db,
            "forkauthor",
            "forkauthor@example.invalid",
            "unused",
            "Fork author",
        )
        .await
        .unwrap();
        let fork = rg_core::repo::service::fork_repo(
            &f.db,
            forker.id,
            None,
            None,
            &f.owner.username,
            &f.repo,
            &rg_core::blob_storage::LocalBlobStorage::new(&f.repo_root),
            &f.repo_root,
            &Default::default(),
        )
        .await
        .unwrap()
        .repo;
        let mut current: pull_request::ActiveModel = pr(f).await.into();
        current.head_repo_id = Set(Some(fork.id));
        current.author_id = Set(forker.id);
        current.update(&f.db).await.unwrap();
        let path = f
            .repo_root
            .join(format!("{}/{}.git", forker.username, fork.name));
        git(
            &["remote", "set-url", "origin", path.to_str().unwrap()],
            Some(f.worktree.path()),
        );
        fork
    }

    async fn pr(f: &Fixture) -> pull_request::Model {
        pull_request_ops::find_by_repo_and_number(&f.db, f.repo.id, 1)
            .await
            .unwrap()
            .unwrap()
    }

    async fn approve(f: &Fixture, head: &str) {
        assert!(
            pull_request_ops::approve_ci_for_head(&f.db, pr(f).await.id, head, f.owner.id)
                .await
                .unwrap()
        );
    }

    /// Nobody is left to merge as: the request is over, and not put back for
    /// every later push to try and fail again (card_82e3cceb8c8e).
    #[tokio::test]
    async fn the_auto_merge_of_a_disabled_account_is_called_off() {
        let f = fixture("autodisabled").await;
        enable_auto_merge(&f).await;
        let before = rev_parse(&bare_path(&f), "refs/heads/main");
        rg_db::ops::user_ops::update_by_id(&f.db, f.owner.id, None, None, None, Some(false))
            .await
            .unwrap();
        let outcome = try_auto_merge(&f).await;
        let after = pr(&f).await;
        assert!(
            !after.auto_merge_enabled && after.auto_merge_enabled_by_id.is_none(),
            "the auto-merge of a disabled account stays armed"
        );
        assert_eq!(rev_parse(&bare_path(&f), "refs/heads/main"), before);
        let outcome = outcome.expect("it is over, which is an answer and not a failure");
        assert_eq!(outcome.status, "disabled");
        assert!(outcome.reason.unwrap().contains("active account"));
        let events = rg_db::ops::pr_event_ops::list_by_pr(&f.db, after.id)
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.event_type == "auto_merge_disabled"),
            "the page of the pull request does not say so: {events:?}"
        );
    }

    #[tokio::test]
    async fn enabling_auto_merge_does_not_approve_a_fork_head() {
        let f = fixture("autoforkfirst").await;
        fork(&f).await;
        enable_auto_merge(&f).await;
        let before = rev_parse(&bare_path(&f), "refs/heads/main");
        let outcome = try_auto_merge(&f).await.unwrap();
        assert_eq!(outcome.status, "pending");
        assert!(outcome.reason.unwrap().contains("needs CI approval"));
        assert!(outcome.merge.is_none());
        assert_eq!(rev_parse(&bare_path(&f), "refs/heads/main"), before);
        assert!(pr(&f).await.auto_merge_enabled);
    }

    #[tokio::test]
    async fn resolving_a_fork_conflict_does_not_merge_an_unapproved_new_head() {
        let f = fixture("autoforkmove").await;
        let fork = fork(&f).await;
        let path = f.worktree.path();
        std::fs::write(path.join("base.txt"), "fork change\n").unwrap();
        git(&["commit", "-qam", "fork conflict"], Some(path));
        git(&["push", "-q", "origin", "feature"], Some(path));
        let h1 = rev_parse(path, "HEAD");
        rg_core::pull_request::refresh_open_heads(&f.db, fork.id, "feature", Some(&h1), |_| {
            std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands))
        })
        .await
        .unwrap();
        approve(&f, &h1).await;

        git(&["checkout", "-q", "main"], Some(path));
        std::fs::write(path.join("base.txt"), "base change\n").unwrap();
        git(&["commit", "-qam", "base conflict"], Some(path));
        git(
            &["push", "-q", bare_path(&f).to_str().unwrap(), "main"],
            Some(path),
        );
        let before = rev_parse(&bare_path(&f), "refs/heads/main");
        enable_auto_merge_of(&f, &h1).await;
        let Err(error) = try_auto_merge(&f).await else {
            panic!("approved H1 must actually conflict");
        };
        assert!(
            rg_core::error::client_facing_message(&error)
                .unwrap_or_default()
                .contains("conflict"),
            "{error:#}"
        );
        assert!(
            pr(&f).await.auto_merge_enabled,
            "background failure keeps this attempt armed"
        );

        // The fork author replaces the conflicting head with a mergeable payload.
        git(&["checkout", "-q", "feature"], Some(path));
        git(&["reset", "--hard", "main"], Some(path));
        std::fs::write(path.join("payload.txt"), "not yet approved\n").unwrap();
        git(&["add", "."], Some(path));
        git(&["commit", "-qm", "unapproved replacement"], Some(path));
        git(&["push", "-q", "--force", "origin", "feature"], Some(path));
        let h2 = rev_parse(path, "HEAD");
        assert_ne!(h1, h2);
        rg_core::pull_request::refresh_open_heads(&f.db, fork.id, "feature", Some(&h2), |_| {
            std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands))
        })
        .await
        .unwrap();
        let outcomes = rg_core::pull_request::try_auto_merges_for_head_commit(
            &f.db,
            &f.repo_root,
            fork.id,
            &h2,
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].status, "pending");
        assert!(outcomes[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("needs CI approval"));
        assert!(outcomes[0].merge.is_none());
        assert_eq!(rev_parse(&bare_path(&f), "refs/heads/main"), before);
        assert_eq!(pr(&f).await.state, "open");

        // Explicit approval of H2 is sufficient for the CI gate this test is
        // about. The head moved through `refresh_open_heads` directly, not the
        // post-push hooks: a real push by the fork author would also have
        // withdrawn the auto-merge itself (card_103cc54294b1,
        // `rg-http` `fork_push_merge_consent_tests`).
        approve(&f, &h2).await;
        let outcome = try_auto_merge(&f).await.unwrap();
        assert_eq!(outcome.status, "merged");
        let head = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &["merge-base", "--is-ancestor", &h2, "refs/heads/main"],
                Some(&bare_path(&f)),
            )
            .unwrap();
        head.ensure_success().unwrap();
    }

    #[tokio::test]
    async fn an_old_auto_merge_attempt_does_not_stand_after_a_cancel_or_for_a_new_request() {
        let f = fixture("autoattempt").await;
        enable_auto_merge(&f).await;
        let old = pr(&f).await;
        assert!(pull_request_ops::auto_merge_stands(&f.db, &old)
            .await
            .unwrap());
        rg_core::pull_request::disable_auto_merge(
            &f.db,
            &f.owner.username,
            &f.repo.name,
            1,
            f.owner.id,
        )
        .await
        .unwrap();
        assert!(!pull_request_ops::auto_merge_stands(&f.db, &old)
            .await
            .unwrap());
        let canceled = pr(&f).await;
        assert!(!canceled.auto_merge_enabled);
        assert!(canceled.auto_merge_strategy.is_none());
        assert!(canceled.auto_merge_enabled_by_id.is_none());
        assert!(canceled.auto_merge_enabled_at.is_none());

        rg_core::pull_request::enable_auto_merge(
            &f.db,
            &f.owner.username,
            &f.repo.name,
            1,
            rg_core::pull_request::MergeStrategy::Squash,
            f.owner.id,
            canceled.head_sha.as_deref(),
        )
        .await
        .unwrap();
        let current = pr(&f).await;
        assert_ne!(current.auto_merge_strategy, old.auto_merge_strategy);
        assert!(!pull_request_ops::auto_merge_stands(&f.db, &old)
            .await
            .unwrap());
        pull_request_ops::clear_auto_merge_attempt(&f.db, &old)
            .await
            .unwrap();
        let retained = pr(&f).await;
        assert!(retained.auto_merge_enabled);
        assert_eq!(
            retained.auto_merge_enabled_at,
            current.auto_merge_enabled_at
        );
        assert_eq!(
            retained.auto_merge_enabled_by_id,
            current.auto_merge_enabled_by_id
        );
        assert_eq!(retained.auto_merge_strategy, current.auto_merge_strategy);
        assert!(pull_request_ops::auto_merge_stands(&f.db, &current)
            .await
            .unwrap());
        assert!(pr(&f).await.auto_merge_enabled);
        pull_request_ops::clear_auto_merge_attempt(&f.db, &current)
            .await
            .unwrap();
        assert!(!pr(&f).await.auto_merge_enabled);
    }
    /// The fork author's push lands while an auto-merge is attempted. The
    /// withdrawal reaches that attempt too: it fails on the moved head and is not
    /// made again.
    #[tokio::test]
    async fn a_head_move_while_an_auto_merge_is_attempted_withdraws_it_for_good() {
        let f = fixture("autoheld").await;
        fork(&f).await;
        enable_auto_merge(&f).await;
        let attempt = pr(&f).await;
        assert!(pull_request_ops::auto_merge_stands(&f.db, &attempt)
            .await
            .unwrap());

        rg_core::pull_request::refresh_open_heads(
            &f.db,
            attempt.head_repo_id.unwrap(),
            "feature",
            Some(&"1".repeat(40)),
            |_| {
                std::future::ready(Ok(rg_core::pull_request::HeadConsent::Withdrawn {
                    cause: rg_core::pull_request::UnconsentedHeadMove::WithoutBaseWriteAccess {
                        pusher_id: Some(attempt.author_id),
                    },
                    repo_root: &f.repo_root,
                }))
            },
        )
        .await
        .unwrap();
        assert!(!pull_request_ops::auto_merge_stands(&f.db, &attempt)
            .await
            .unwrap());

        let after = pr(&f).await;
        assert!(
            !after.auto_merge_enabled,
            "the consent outlived the push that withdrew it"
        );
        assert!(after.auto_merge_enabled_by_id.is_none());
        assert!(after.auto_merge_strategy.is_none());
        assert!(after.auto_merge_enabled_at.is_none());
        let events: Vec<String> = rg_db::ops::pr_event_ops::list_by_pr(&f.db, after.id)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.event_type)
            .collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| *event == "auto_merge_disabled")
                .count(),
            1,
            "the withdrawal is on the timeline once: {events:?}"
        );
    }
    #[tokio::test]
    async fn equivalent_timestamp_requests_stand_for_each_other_and_can_be_disarmed() {
        let f = fixture("autoequivalent").await;
        enable_auto_merge(&f).await;
        let old = pr(&f).await;
        assert!(pull_request_ops::auto_merge_stands(&f.db, &old)
            .await
            .unwrap());
        rg_core::pull_request::disable_auto_merge(
            &f.db,
            &f.owner.username,
            &f.repo.name,
            1,
            f.owner.id,
        )
        .await
        .unwrap();
        enable_auto_merge(&f).await;
        // Force the whole-second timestamp equivalence MySQL may produce.
        let mut twin: pull_request::ActiveModel = pr(&f).await.into();
        twin.auto_merge_enabled_at = Set(old.auto_merge_enabled_at);
        let twin = twin.update(&f.db).await.unwrap();
        assert!(pull_request_ops::auto_merge_stands(&f.db, &twin)
            .await
            .unwrap());
        assert!(pull_request_ops::auto_merge_stands(&f.db, &old)
            .await
            .unwrap());
        let restored = pr(&f).await;
        assert!(restored.auto_merge_enabled);
        assert_eq!(restored.auto_merge_strategy, old.auto_merge_strategy);
        assert_eq!(
            restored.auto_merge_enabled_by_id,
            old.auto_merge_enabled_by_id
        );
        assert_eq!(restored.auto_merge_enabled_at, old.auto_merge_enabled_at);
        assert!(pull_request_ops::clear_auto_merge_attempt(&f.db, &old)
            .await
            .unwrap());
        let cleared = pr(&f).await;
        assert!(!cleared.auto_merge_enabled);
        assert!(cleared.auto_merge_strategy.is_none());
        assert!(cleared.auto_merge_enabled_by_id.is_none());
        assert!(cleared.auto_merge_enabled_at.is_none());
        let events = rg_db::ops::pr_event_ops::list_by_pr(&f.db, old.id)
            .await
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event_type == "auto_merge_disabled"
                    && serde_json::from_str::<serde_json::Value>(&e.metadata).unwrap()["reason"]
                        == "enable_failed")
                .count(),
            1
        );
    }
}
