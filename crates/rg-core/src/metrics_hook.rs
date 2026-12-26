//! Metrics observer hooks for events that originate inside `rg-core`.
//!
//! `rg-core` sits *below* `rg-http`, where the Prometheus registry and the
//! `recorder` live, so it cannot call the recorder directly. Instead the HTTP
//! layer installs lightweight function-pointer observers here at startup, and
//! core-crate workers (e.g. the background webhook delivery task) forward their
//! events through the `record_*` helpers. When no observer is installed —
//! tests, the CLI, any binary that never boots the metrics registry — the
//! helpers are cheap no-ops.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Observer invoked when a webhook delivery attempt finishes. The `bool` is
/// `true` when the endpoint returned a 2xx status, `false` for a non-2xx
/// response or a transport/SSRF error. Set once by the HTTP layer.
static WEBHOOK_DELIVERY_OBSERVER: OnceLock<fn(bool)> = OnceLock::new();

/// Install the webhook-delivery observer. Idempotent: the first installer wins,
/// later calls are ignored (a process only boots one metrics registry).
pub fn set_webhook_delivery_observer(observer: fn(bool)) {
    if WEBHOOK_DELIVERY_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record a completed webhook delivery. No-op when no observer is installed.
pub fn record_webhook_delivery(success: bool) {
    if let Some(observer) = WEBHOOK_DELIVERY_OBSERVER.get() {
        observer(success);
    }
}

/// Observer invoked when a pull request is merged. Recorded in the core service
/// (`merge_pr`) rather than the HTTP handler because three paths reach a merge —
/// the REST handler, auto-merge, and the merge queue — and only the service
/// function is common to all of them.
static PR_MERGED_OBSERVER: OnceLock<fn()> = OnceLock::new();

/// Install the pr-merged observer. Idempotent (first installer wins).
pub fn set_pr_merged_observer(observer: fn()) {
    if PR_MERGED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record a merged pull request. No-op when no observer is installed.
pub fn record_pr_merged() {
    if let Some(observer) = PR_MERGED_OBSERVER.get() {
        observer();
    }
}

/// Observer invoked when an issue comes into existence. Recorded on the
/// repository-local number allocator (`issue::service::insert_with_repo_number`)
/// rather than in the REST handler because two live paths reach it: filing an
/// issue over the API, and the import subsystem replaying somebody else's
/// tracker. The same rule the repository counters already follow — an entity
/// that came into existence on this instance is counted, whichever door it came
/// through.
static ISSUE_OPENED_OBSERVER: OnceLock<fn()> = OnceLock::new();

/// Install the issue-opened observer. Idempotent (first installer wins).
pub fn set_issue_opened_observer(observer: fn()) {
    if ISSUE_OPENED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record an issue that came into existence. No-op when no observer is
/// installed.
pub fn record_issue_opened() {
    if let Some(observer) = ISSUE_OPENED_OBSERVER.get() {
        observer();
    }
}

/// Observer invoked when an issue reaches the closed state. The REST handler
/// records the transition it performs; this covers the other way an issue
/// becomes closed on this instance — arriving that way from an import — so
/// `issues_opened_total - issues_closed_total` does not drift by the whole
/// imported backlog.
static ISSUE_CLOSED_OBSERVER: OnceLock<fn()> = OnceLock::new();

/// Install the issue-closed observer. Idempotent (first installer wins).
pub fn set_issue_closed_observer(observer: fn()) {
    if ISSUE_CLOSED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record an issue that is closed. No-op when no observer is installed.
pub fn record_issue_closed() {
    if let Some(observer) = ISSUE_CLOSED_OBSERVER.get() {
        observer();
    }
}

/// Observer invoked when a pull request comes into existence. Same split as
/// [`record_issue_opened`]: the allocator is what both the REST create and the
/// import share.
static PR_OPENED_OBSERVER: OnceLock<fn()> = OnceLock::new();

/// Install the pr-opened observer. Idempotent (first installer wins).
pub fn set_pr_opened_observer(observer: fn()) {
    if PR_OPENED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record a pull request that came into existence. No-op when no observer is
/// installed.
pub fn record_pr_opened() {
    if let Some(observer) = PR_OPENED_OBSERVER.get() {
        observer();
    }
}

/// Observer invoked when a repository is created. Recorded in the core service
/// (`create_repo_with_opts`) rather than the HTTP handler because the import
/// subsystem also creates repositories through that funnel.
static REPO_CREATED_OBSERVER: OnceLock<fn()> = OnceLock::new();

/// Install the repo-created observer. Idempotent (first installer wins).
pub fn set_repo_created_observer(observer: fn()) {
    if REPO_CREATED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record a created repository. No-op when no observer is installed.
pub fn record_repo_created() {
    if let Some(observer) = REPO_CREATED_OBSERVER.get() {
        observer();
    }
}

/// Observer invoked when a repository is deleted. Recorded in the core service
/// (`delete_repo`) rather than the HTTP handler because the handler is only one
/// of three paths that retire a repository: deleting an organization
/// (`retire_org_repositories`) and deleting an account
/// (`retire_account_repositories`) funnel through the same service function and
/// carry no handler of their own, so an organization with forty repositories
/// moved the `plombir_git_repositories` gauge by forty and
/// `plombir_git_repos_deleted_total` by nothing.
static REPO_DELETED_OBSERVER: OnceLock<fn()> = OnceLock::new();

/// Install the repo-deleted observer. Idempotent (first installer wins).
pub fn set_repo_deleted_observer(observer: fn()) {
    if REPO_DELETED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record a deleted repository. No-op when no observer is installed.
pub fn record_repo_deleted() {
    if let Some(observer) = REPO_DELETED_OBSERVER.get() {
        observer();
    }
}

/// Observer invoked when a new user account is auto-provisioned by an external
/// identity source inside `rg-core` (currently LDAP first-login). The `&str` is
/// a low-cardinality provenance label (e.g. `"ldap"`). Recorded here rather than
/// in the HTTP handler because directory auto-provision happens deep in the
/// login service, below the recorder. Set once by the HTTP layer.
static USER_PROVISIONED_OBSERVER: OnceLock<fn(&str)> = OnceLock::new();

/// Install the user-provisioned observer. Idempotent (first installer wins).
pub fn set_user_provisioned_observer(observer: fn(&str)) {
    if USER_PROVISIONED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record a user account auto-provisioned by an external identity source.
/// No-op when no observer is installed.
pub fn record_user_provisioned(source: &str) {
    if let Some(observer) = USER_PROVISIONED_OBSERVER.get() {
        observer(source);
    }
}

/// Observer invoked when the scheduled database backup finishes a run. The
/// `bool` is `true` for a snapshot that was written durably. Recorded here
/// rather than in the HTTP layer because the scheduler is a `rg-core` background
/// task; without it the only evidence a backup ran is a log line, and "the last
/// backup is older than N hours" is precisely the question an operator wants a
/// monitoring system — not a human reading logs — to answer.
static DB_BACKUP_OBSERVER: OnceLock<fn(bool)> = OnceLock::new();

/// Install the database-backup observer. Idempotent (first installer wins).
pub fn set_db_backup_observer(observer: fn(bool)) {
    if DB_BACKUP_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// When the last scheduled backup was written, in Unix seconds; 0 while there is
/// none, [`NO_BACKUP_SCHEDULE`] while backups are not scheduled at all.
///
/// A value and not an event: the scheduler learns it from the disk while the
/// server starts, before the HTTP layer has installed an observer, so it is
/// read when somebody asks for the metrics.
static LAST_DB_BACKUP: AtomicI64 = AtomicI64::new(NO_BACKUP_SCHEDULE);
const NO_BACKUP_SCHEDULE: i64 = -1;

fn unix_seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .unwrap_or(0)
}

/// Backups are scheduled from here on, and the last one was written at `last`.
pub fn set_db_backup_schedule(last: Option<SystemTime>) {
    LAST_DB_BACKUP.store(last.map_or(0, unix_seconds), Ordering::Relaxed);
}

/// When the last scheduled backup was written, in Unix seconds: `None` when
/// backups are not scheduled, 0 when there is none yet.
pub fn last_db_backup() -> Option<i64> {
    let last = LAST_DB_BACKUP.load(Ordering::Relaxed);
    (last != NO_BACKUP_SCHEDULE).then_some(last)
}

/// Record a finished scheduled database backup, for [`last_db_backup`] and the
/// observer, if one is installed.
pub fn record_db_backup(success: bool) {
    if success {
        LAST_DB_BACKUP.store(unix_seconds(SystemTime::now()), Ordering::Relaxed);
    }
    if let Some(observer) = DB_BACKUP_OBSERVER.get() {
        observer(success);
    }
}

/// Observer invoked when a CI job leaves the running set: the status the job
/// settled with, and its execution wall-clock when the runner measured one.
///
/// The external runner reports through `POST /runners/{id}/jobs/{job_id}/finish`
/// and is metered in the handler. The embedded runner has no handler to be
/// metered in — it settles the job itself, inside `rg-ci`, below the recorder —
/// so on the default configuration (`ci.external_runners = false`) nothing
/// produced `ci_jobs_total` or `ci_job_duration_seconds` at all
/// (card_e309fbb5a3fd).
static CI_JOB_FINISHED_OBSERVER: OnceLock<fn(&str, Option<std::time::Duration>)> = OnceLock::new();

/// Install the ci-job-finished observer. Idempotent (first installer wins).
pub fn set_ci_job_finished_observer(observer: fn(&str, Option<std::time::Duration>)) {
    if CI_JOB_FINISHED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record a CI job that reached a terminal status. No-op when no observer is
/// installed.
pub fn record_ci_job_finished(status: &str, duration: Option<std::time::Duration>) {
    if let Some(observer) = CI_JOB_FINISHED_OBSERVER.get() {
        observer(status, duration);
    }
}

/// Observer invoked when a CI pipeline reaches a terminal status. Same split as
/// [`record_ci_job_finished`]: metered in the finish handler for an external
/// runner, and nowhere at all for the embedded one until this hook.
static CI_PIPELINE_FINISHED_OBSERVER: OnceLock<fn(&str)> = OnceLock::new();

/// Install the ci-pipeline-finished observer. Idempotent (first installer wins).
pub fn set_ci_pipeline_finished_observer(observer: fn(&str)) {
    if CI_PIPELINE_FINISHED_OBSERVER.set(observer).is_err() {
        // Idempotent installer: the first metrics registry wins.
    }
}

/// Record a CI pipeline that reached a terminal status. No-op when no observer
/// is installed.
pub fn record_ci_pipeline_finished(status: &str) {
    if let Some(observer) = CI_PIPELINE_FINISHED_OBSERVER.get() {
        observer(status);
    }
}

#[cfg(test)]
mod tests {
    use super::{last_db_backup, record_db_backup, set_db_backup_schedule, unix_seconds};
    use std::time::{Duration, SystemTime};

    /// One test, because the value is the process's.
    #[test]
    fn the_last_backup_is_the_one_on_disk_until_the_next_good_run() {
        assert_eq!(last_db_backup(), None, "nobody scheduled a backup");
        set_db_backup_schedule(None);
        assert_eq!(last_db_backup(), Some(0), "scheduled, and none written yet");

        let yesterday = SystemTime::now() - Duration::from_secs(86_400);
        set_db_backup_schedule(Some(yesterday));
        record_db_backup(false);
        assert_eq!(last_db_backup(), Some(unix_seconds(yesterday)));

        record_db_backup(true);
        assert!(last_db_backup() > Some(unix_seconds(yesterday)));
    }
}
