//! Ownership boundaries for synchronous work called from async services.

use std::any::Any;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    /// What the running task lets go of when it has made its last change.
    static UNTIL_DONE: Arc<dyn Any + Send + Sync>;

    /// Cancelled once the server stops, for work that would not end by itself
    /// before it.
    static STOP: CancellationToken;
}

/// Run `work`, which may be at a remote for hours, and end that once `stop` is
/// cancelled. The work itself goes on, and is over in a moment: it sees its git
/// fail, takes back what it had begun and gives up its leases, all of it before
/// the server closes the database.
pub async fn stopped_by<F: Future>(stop: CancellationToken, work: F) -> F::Output {
    STOP.scope(stop, work).await
}

/// Go on with `work` once whoever asked for it has their answer. The shutdown
/// waits for it, and it ends with the server like the work that began it
/// ([`stopped_by`]).
pub(crate) fn go_on_with(work: impl Future<Output = ()> + Send + 'static) {
    use tracing::Instrument as _;

    let stop = STOP.try_with(Clone::clone).unwrap_or_default();
    let work = stopped_by(stop, Box::pin(work)).in_current_span();
    crate::task_tracker::delivery_tracker().spawn(work);
}

/// Whether the server stops, and with it the running work ([`stopped_by`]).
pub(crate) fn is_stopping() -> bool {
    STOP.try_with(CancellationToken::is_cancelled)
        .unwrap_or(false)
}

/// What work answers that ended with the server.
pub(crate) fn stopping() -> anyhow::Error {
    crate::error::try_again("the server is being stopped; try again once it is back")
}

/// The outcome of `step`, or an error as soon as the server stops. For a step
/// that asks somebody else and may be dropped anywhere.
pub(crate) async fn unless_stopping<T>(step: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::select! {
        biased;
        () = asked_to_stop() => Err(stopping()),
        done = step => done,
    }
}

async fn asked_to_stop() {
    match STOP.try_with(Clone::clone) {
        Ok(stop) => stop.cancelled().await,
        Err(_) => std::future::pending().await,
    }
}

/// Run `work`, and drop `witness` when nothing it began writes to a repository
/// any more: not when `work` ends or is dropped, but when the last
/// [`change_repository`] it asked for has ended too.
pub(crate) async fn witnessed<F: Future>(
    witness: Arc<dyn Any + Send + Sync>,
    work: F,
) -> F::Output {
    UNTIL_DONE.scope(witness, work).await
}

/// [`run_blocking_git`] for a phase that writes to a repository somebody may
/// want to move or delete.
///
/// Dropping the task that asked does not stop the thread, so the thread takes
/// along the lock the operation works under
/// ([`OperationLock::scope`](crate::operation_lock::OperationLock::scope)), the
/// leases it runs under, the work it is a part of ([`crate::storage_work`]) and
/// whatever waits for the task to be over ([`witnessed`]). The git it starts has
/// the files of that lock open and of every lock around it: a server killed
/// outright leaves it at work, and they all stay taken until it is done.
pub(crate) async fn change_repository<T, F>(what: &'static str, operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let lock = crate::operation_lock::held();
    let leases = crate::lease::current();
    let work = crate::storage_work::current();
    let witness = UNTIL_DONE.try_with(Clone::clone).ok();
    let files = rg_process::files_held_by_children();
    run_blocking_git(what, move || {
        let changed = rg_process::with_file_held_by_children_of(files, operation);
        // In this order: whoever waited for the end finds the lock free.
        drop((lock, leases, work));
        drop(witness);
        changed
    })
    .await
}

/// Run one complete synchronous Git phase without occupying a Tokio worker.
///
/// Callers move every path, guarded remote and credential needed by the phase
/// into `operation`. Inner Git errors pass through unchanged; a panic or a
/// cancelled blocking task gains the name of the operation that was lost.
///
/// Dropping the future does not stop the thread, which finishes what it is at.
/// Only what git does at a remote is stopped, since that can take hours: the
/// cancelling of an import does not wait for it. Nor does the end of the server
/// ([`stopped_by`]), but there the future stays, and with it whatever the work
/// holds, until the thread is done.
pub async fn run_blocking_git<T, F>(what: &'static str, operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let waiting = Waiting::default();
    let abandoned = Arc::clone(&waiting.0);
    let mut thread =
        tokio::task::spawn_blocking(move || rg_process::until_abandoned(abandoned, operation));
    let done = tokio::select! {
        biased;
        done = &mut thread => done,
        () = asked_to_stop() => {
            waiting.give_up();
            thread.await
        }
    };
    drop(waiting);
    done.with_context(|| format!("{what} blocking task failed"))?
}

/// Says that nobody waits any more, by going.
#[derive(Default)]
struct Waiting(Arc<AtomicBool>);

impl Waiting {
    fn give_up(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.give_up();
    }
}

#[cfg(test)]
mod tests {
    use super::run_blocking_git;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// Filling every async worker with a Git wait must still leave a worker for
    /// a cheap request. Running `operation` directly makes the timing tooth fail
    /// while both workers wait at the barrier.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn synchronous_git_work_does_not_occupy_async_workers() {
        use std::sync::{Arc, Barrier};
        use std::time::{Duration, Instant};

        const PARALLEL_GIT_PHASES: usize = 2;
        let release = Arc::new(Barrier::new(PARALLEL_GIT_PHASES + 1));
        let release_thread = {
            let release = Arc::clone(&release);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(250));
                release.wait();
            })
        };

        let started_at = Instant::now();
        let (operations, entered): (Vec<_>, Vec<_>) = (0..PARALLEL_GIT_PHASES)
            .map(|marker| {
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let release = Arc::clone(&release);
                let operation = tokio::spawn(async move {
                    run_blocking_git("test Git phase", move || {
                        entered_tx.send(()).expect("test still awaits start signal");
                        release.wait();
                        Ok(marker)
                    })
                    .await
                });
                (operation, entered_rx)
            })
            .unzip();

        for entered in entered {
            entered.await.expect("Git phase starts");
        }
        let cheap_task = tokio::spawn(async { tokio::task::yield_now().await });
        tokio::time::timeout(Duration::from_millis(100), cheap_task)
            .await
            .expect("a cheap async task was delayed by synchronous Git work")
            .expect("cheap async task joins");
        assert!(
            started_at.elapsed() < Duration::from_millis(200),
            "synchronous Git work occupied every async worker"
        );

        for (expected, operation) in operations.into_iter().enumerate() {
            assert_eq!(
                operation
                    .await
                    .expect("Git phase task joins")
                    .expect("Git phase succeeds"),
                expected
            );
        }
        release_thread.join().expect("release thread joins");
    }

    #[tokio::test]
    async fn a_panicked_git_task_keeps_its_operation_context() {
        let error = run_blocking_git("fetching a fork", || -> anyhow::Result<()> {
            panic!("injected Git task panic")
        })
        .await
        .expect_err("a panicked blocking task must fail the caller");

        assert!(
            error
                .to_string()
                .contains("fetching a fork blocking task failed"),
            "JoinError lost the Git operation context: {error:#}"
        );
    }

    /// The helper probes scheduling. This guard proves that each production
    /// network Git sink is lexically inside the helper, so a later gix-only
    /// `spawn_blocking` cannot make the contract pass by itself.
    #[test]
    fn production_network_git_sinks_use_the_blocking_boundary() {
        let import = include_str!("import/service.rs");
        let mirror = include_str!("mirror/service.rs");
        let pulls = include_str!("pull_request/service.rs");

        // `change_repository` is a boundary only because all it is given to do
        // goes through `run_blocking_git`, and that leaves the async worker.
        let blocking = include_str!("blocking.rs");
        for (boundary, gate, work) in [
            (
                "change_repository",
                "run_blocking_git",
                Some("with_file_held_by_children_of"),
            ),
            ("run_blocking_git", "spawn_blocking", None),
        ] {
            let calls =
                |name| rust_source::production_function_call_sites(blocking, boundary, &[name]);
            let gates = calls(gate);
            assert_eq!(gates.len(), 1, "{boundary} must go through {gate} once");
            assert!(
                calls("operation").is_empty(),
                "{boundary} does the work where it was called"
            );
            if let Some(work) = work {
                let works = calls(work);
                assert_eq!(works.len(), 1, "{boundary} must do its work once");
                assert!(
                    rust_source::call_site_contains(blocking, gates[0], works[0]),
                    "{boundary} does its work outside {gate}"
                );
            }
        }

        for (source, function, boundary_name, boundary_count, blocking_calls) in [
            (
                import,
                "clone_repo_with_pull_heads",
                "change_repository",
                1,
                // The pull request heads are fetched by a sync helper the same
                // closure calls, under the same pinned invocation.
                &["transfer", "fetch_source_pull_heads"] as &[&str],
            ),
            (
                mirror,
                "run_sync_pass",
                "change_repository",
                1,
                &["clone_or_fetch"],
            ),
            // The fork fetch is one helper both share, so `--no-tags` cannot
            // drift between them.
            (
                pulls,
                "compute_diff",
                "change_repository",
                1,
                &["run_fork_fetch"],
            ),
            // The fetch, and the merge of a fork's head and of a branch. All of
            // them write refs, which the lock of the merge has to outlast.
            (
                pulls,
                "merge_claimed_pr",
                "change_repository",
                3,
                &["run_fork_fetch"],
            ),
        ] {
            let boundary =
                rust_source::production_function_call_sites(source, function, &[boundary_name]);
            assert_eq!(
                boundary.len(),
                boundary_count,
                "{function} must have {boundary_count} Git blocking boundaries, found {boundary:?}"
            );

            for blocking_call in blocking_calls {
                let calls = rust_source::production_function_call_sites(
                    source,
                    function,
                    &[*blocking_call],
                );
                assert_eq!(
                    calls.len(),
                    1,
                    "{function} must make one `{blocking_call}` call, found {calls:?}"
                );
                assert!(
                    boundary
                        .iter()
                        .any(|site| rust_source::call_site_contains(source, *site, calls[0])),
                    "{function}'s `{blocking_call}` call is outside its blocking boundary"
                );
            }
        }

        let without_the_lock = rust_source::production_function_call_sites(
            pulls,
            "merge_claimed_pr",
            &["run_blocking_git", "spawn_blocking"],
        );
        assert!(
            without_the_lock.is_empty(),
            "a merge must give its lock to every thread it starts: {without_the_lock:?}"
        );

        let diff_boundaries = rust_source::production_function_call_sites(
            pulls,
            "compute_diff",
            &["change_repository"],
        );
        let branch_checks = rust_source::production_function_call_sites(
            pulls,
            "compute_diff",
            &["require_pull_request_branch"],
        );
        assert_eq!(branch_checks.len(), 2, "{branch_checks:?}");
        assert!(
            branch_checks.iter().all(|call| diff_boundaries
                .iter()
                .any(|boundary| rust_source::call_site_contains(pulls, *boundary, *call))),
            "base and head ref checks must stay inside the blocking phase"
        );

        let wiki_boundaries = rust_source::production_function_call_sites(
            import,
            "import_wiki_pages_from_destination",
            &["change_repository"],
        );
        assert_eq!(
            wiki_boundaries.len(),
            1,
            "wiki import must have one network Git blocking boundary, found {wiki_boundaries:?}"
        );
        let wiki_git_calls = rust_source::production_function_call_sites(
            import,
            "import_wiki_pages_from_destination",
            &["run", "transfer"],
        );
        assert_eq!(
            wiki_git_calls.len(),
            2,
            "wiki import must keep both clone and ls-remote Git calls, found {wiki_git_calls:?}"
        );
        assert!(
            wiki_git_calls
                .iter()
                .all(|call| rust_source::call_site_contains(import, wiki_boundaries[0], *call)),
            "wiki import's clone and ls-remote calls must stay inside its blocking boundary"
        );
    }

    /// Local Git and filesystem phases are just as capable of exhausting the
    /// runtime as network Git. Keep every size-dependent sink lexically inside
    /// one of the blocking boundaries owned by its async service function.
    #[test]
    fn production_local_git_and_fs_sinks_use_the_blocking_boundary() {
        let review = include_str!("review/service.rs");
        let repositories = include_str!("repo/service.rs");
        let merge_queue = include_str!("pull_request/merge_queue.rs");

        for (source, function, expected_boundaries, blocking_calls) in [
            (
                review,
                "apply_suggestions",
                2,
                &["blob_size", "run", "update_files_in_commit"] as &[&str],
            ),
            (
                repositories,
                "create_repo_with_post_commit",
                2,
                &[
                    "create_dir_all",
                    "directory_name::create",
                    "into",
                    "set_bare_repo_head_to_branch",
                    "auto_init_repo",
                ],
            ),
            (
                repositories,
                "create_or_update_file",
                1,
                &[
                    "exists",
                    "try_get_branch_sha",
                    "read_path_entry",
                    "StagedWorktree::new",
                    "prepare_edit_worktree",
                    "write_and_stage",
                    "commit_staged",
                    "verify_created_commit",
                    "push_branch_with_lease",
                ],
            ),
            (
                repositories,
                "delete_file",
                1,
                &[
                    "exists",
                    "try_get_branch_sha",
                    "read_path_entry",
                    "StagedWorktree::new",
                    "prepare_edit_worktree",
                    "run",
                    "commit_staged",
                    "verify_created_commit",
                    "push_branch_with_lease",
                ],
            ),
            (
                repositories,
                "fork_repo",
                1,
                &[
                    "UncommittedRepositoryStorage::new",
                    "create_dir_all",
                    "path_to_git_url",
                    "path_for_new_entry",
                    "run",
                ],
            ),
            (merge_queue, "delete_merge_group_ref", 2, &["run"]),
            (merge_queue, "base_tip", 1, &["run"]),
            (
                merge_queue,
                "retire_losing_merge_group_pipeline",
                1,
                &["run"],
            ),
            (
                merge_queue,
                "ensure_merge_group_ci",
                3,
                &["run", "run_with_env", "merge_group_tree", "publish"],
            ),
        ] {
            let boundaries = rust_source::production_function_call_sites(
                source,
                function,
                &["run_blocking_git", "change_repository"],
            );
            assert_eq!(
                boundaries.len(),
                expected_boundaries,
                "{function} must keep {expected_boundaries} local Git/FS blocking boundaries, found {boundaries:?}"
            );

            for blocking_call in blocking_calls {
                let calls = rust_source::production_function_call_sites(
                    source,
                    function,
                    &[*blocking_call],
                );
                assert!(
                    !calls.is_empty(),
                    "{function} must keep at least one `{blocking_call}` call"
                );
                assert!(
                    calls.iter().all(|call| boundaries
                        .iter()
                        .any(|boundary| rust_source::call_site_contains(source, *boundary, *call))),
                    "{function}'s `{blocking_call}` calls must stay inside a blocking boundary: {calls:?}"
                );
            }
        }

        let fork_journal = rust_source::production_function_call_sites(
            repositories,
            "fork_repo",
            &["open_repository_creation"],
        );
        let fork_boundary = rust_source::production_function_call_sites(
            repositories,
            "fork_repo",
            &["run_blocking_git", "change_repository"],
        );
        assert_eq!(
            fork_journal.len(),
            1,
            "fork_repo must open exactly one recovery entry before it can clone"
        );
        assert_eq!(
            fork_boundary.len(),
            1,
            "fork_repo must own exactly one blocking clone boundary"
        );
        assert!(
            fork_journal[0].open_paren < fork_boundary[0].open_paren,
            "fork_repo must journal the target before blocking clone work can claim it"
        );

        let contents_api = include_str!("../../rg-http/src/api/repo_content.rs");
        for handler in ["create_or_update_file", "delete_file"] {
            for blocking_read in ["previous_branch_sha", "latest_commit_sha_or_log"] {
                let calls = rust_source::production_function_call_sites(
                    contents_api,
                    handler,
                    &[blocking_read],
                );
                assert!(
                    calls.is_empty(),
                    "the Contents {handler} handler must receive ref SHAs from its blocking service outcome, found `{blocking_read}` at {calls:?}"
                );
            }
        }
    }
}
