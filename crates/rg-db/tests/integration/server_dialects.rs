//! Statements whose SQL a server database spells differently from SQLite.
//!
//! Both defects behind this file lived in statements every SQLite test ran and
//! only one server backend refused, so each test here honours
//! `PLOMBIR_GIT_TEST_DATABASE_URL` and runs in the PostgreSQL and MySQL smoke
//! jobs. Without the variable the same assertions run on a throwaway SQLite
//! file.

use rg_db::entities::{
    access_token, audit_log, ci_environment, comment_reaction, commit_status, issue, issue_comment,
    known_browser, lfs_object, milestone, mirror, mirror_sync_lease, notification, oauth_account,
    oci_publication_lease, pipeline_job, pr_review, protected_branch, protected_tag, pull_request,
    push_mirror, release, repository, review_comment, wiki_page,
};
use rg_db::ops::ci_schedule_ops::{self, TickClaim};
use rg_db::ops::comment_kind::CommentKind;
use rg_db::ops::comment_reaction_ops::{self, Added};
use rg_db::ops::imported_object_ops::{self, ObjectKind, SourceRepository};
use rg_db::ops::lfs_lock_ops::{self, LockAttempt, LockQuery};
use rg_db::ops::oci_ops::{self, ManifestInsertOutcome};
use rg_db::ops::sso_provider_ops::{self, SsoProviderInput, SsoProviderUpdate};
use rg_db::ops::{
    artifact_ops, audit_log_ops, branch_push_ops, ci_environment_ops, commit_status_ops,
    email_confirmation_ops, issue_comment_ops, issue_ops, lfs_object_ops, login_log_ops,
    mirror_ops, notification_ops, npm_dist_tag_ops, oauth_account_ops, org_ops, package_file_ops,
    package_ops, package_registry_ops, package_version_ops, pipeline_matrix_ops, pipeline_ops,
    protected_branch_ops, protected_tag_ops, pull_request_ops, push_mirror_ops, release_ops,
    review_comment_ops, runner_ops, thread_subscription_ops, user_ops, wiki_page_ops,
};
use rg_db::sea_orm::sea_query::Expr;
use rg_db::sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr,
    EntityTrait, NotSet, QueryFilter, Set, Statement, TransactionTrait,
};

mod job_turns;
mod jobs_without_logs;
mod skipped_pipelines;

struct Fixture {
    db: DatabaseConnection,
    user_id: i64,
    repo_id: i64,
    /// Holds the SQLite file for the test's lifetime; `None` on a server.
    _dir: Option<tempfile::TempDir>,
}

/// Run the migrations. One that [`upgrade_again`] made another test forget is run
/// by whichever test comes first, beside the statements of all the others, and the
/// server may end it to resolve a deadlock.
async fn migrate(db: &DatabaseConnection) {
    for attempt in 1.. {
        match rg_db::run_migrations(db).await {
            Ok(()) => return,
            Err(error) if attempt < 20 && rg_db::is_retryable_transaction_error_anyhow(&error) => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(error) => panic!("run migrations: {error:#}"),
        }
    }
}

/// A migrated database with an account and a repository of its own. Names carry
/// a uuid, so repeated runs against one server database never meet.
async fn fixture() -> Fixture {
    let (url, dir) = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => (url, None),
        _ => {
            let dir = tempfile::tempdir().expect("create a directory for the SQLite file");
            let path = dir.path().join("dialects.db");
            (format!("sqlite://{}?mode=rwc", path.display()), Some(dir))
        }
    };
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to the test database");
    migrate(&db).await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("dialect{}", &suffix[..10]);
    let user = rg_db::ops::user_ops::create_user(
        &db,
        &name,
        &format!("{name}@example.com"),
        "",
        "Dialects",
    )
    .await
    .expect("create the account the rows hang off");
    let now = chrono::Utc::now();
    let repo = rg_db::ops::repo_ops::create(
        &db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(user.id),
            name: Set(name),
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
    .expect("create the repository the rows hang off");
    Fixture {
        db,
        user_id: user.id,
        repo_id: repo.id,
        _dir: dir,
    }
}

/// The addresses of all environments of a list come in one statement: of each the one
/// of the job that succeeded last, not of the last one that ended.
#[tokio::test]
async fn every_environment_has_the_address_of_its_last_success_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let now = chrono::Utc::now();
    let pipeline =
        pipeline_ops::create_pipeline(db, fixture.repo_id, "a1", "refs/heads/main", "push", None)
            .await
            .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create a stage");
    let mut ids = Vec::new();
    for name in ["site", "docs", "never", "of a failure"] {
        let environment = ci_environment::ActiveModel {
            repo_id: Set(fixture.repo_id),
            name: Set(name.to_string()),
            protected: Set(false),
            required_approvals: Set(0),
            allowed_approver_ids: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let made = ci_environment_ops::create_with_approvers(db, None, environment, Vec::new());
        ids.push(made.await.expect("create an environment").id);
    }
    // The minute it ended in, how it ended and what it left.
    for (environment, minute, status, address) in [
        (0, Some(3), "success", Some("https://site/3")),
        (0, Some(1), "success", Some("https://site/1")),
        (0, Some(5), "failed", Some("https://site/5")),
        (0, Some(6), "success", None),
        (0, None, "running", Some("https://site/now")),
        (1, Some(2), "success", Some("https://docs/first")),
        (1, Some(2), "success", Some("https://docs/second")),
        (3, Some(1), "failed", Some("https://failed/1")),
    ] {
        let job = pipeline_ops::create_job(
            db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create a job");
        let ended = minute.map(|minute| {
            let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
            day.and_hms_opt(0, minute, 0).unwrap()
        });
        pipeline_job::ActiveModel {
            id: Set(job.id),
            environment_id: Set(Some(ids[environment])),
            status: Set(status.to_string()),
            finished_at: Set(ended),
            environment_url: Set(address.map(str::to_owned)),
            ..Default::default()
        }
        .update(db)
        .await
        .expect("write how the job ended");
    }

    let found = ci_environment_ops::last_addresses(db, &ids).await;
    let expected = [(ids[0], "https://site/3"), (ids[1], "https://docs/second")];
    assert_eq!(
        found.expect("find the addresses"),
        expected.map(|(id, url)| (id, url.to_owned())).into()
    );
    let none = ci_environment_ops::last_addresses(db, &[]).await;
    assert!(none.expect("find none").is_empty());
}

/// W18L-R3: which piece of a live log is written the database decides, for every
/// server on it. Each is written once, and none after the job has its whole log or
/// has ended, whichever way it did. The attempt after that begins with its own.
#[tokio::test]
async fn a_live_log_takes_each_piece_once_while_its_attempt_runs_on_every_backend() {
    use rg_db::ops::pipeline_ops::LiveLogPiece::{Refused, Written, WrittenBefore};

    let fixture = fixture().await;
    let db = &fixture.db;
    let whole = |id: i64| async move {
        let slice = pipeline_ops::get_job_log_slice(db, id, 0, 10_000)
            .await
            .expect("read the log")
            .expect("the job exists");
        assert_eq!(
            slice.content.as_deref().unwrap_or_default().chars().count() as i64,
            slice.total_length.unwrap_or_default()
        );
        slice.content.unwrap_or_default()
    };
    let piece = |id: i64, attempt: i64, number: i64, text: &'static str| async move {
        pipeline_ops::stream_job_log(db, id, attempt, number, text)
            .await
            .unwrap_or_else(|error| panic!("write piece {number}: {error:#}"))
    };

    for ending in ["whole log", "canceled", "out of time", "handed back", "cut"] {
        let pipeline = pipeline_ops::create_pipeline(
            db,
            fixture.repo_id,
            "1111111111111111111111111111111111111111",
            "refs/heads/main",
            "push",
            None,
        )
        .await
        .expect("create a pipeline");
        let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
            .await
            .expect("create a stage");
        let id = pipeline_ops::create_job(
            db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create a job")
        .id;
        assert_eq!(
            piece(id, 0, 0, "early").await,
            Refused,
            "it does not run yet"
        );
        assert!(pipeline_ops::start_job_if_active(db, id, None)
            .await
            .expect("start the job"));
        assert_eq!(pipeline_ops::attempt_of_job(db, id).await.expect("ask"), 1);

        assert_eq!(piece(id, 1, 0, "wörld ").await, Written);
        assert_eq!(piece(id, 1, 0, "wörld ").await, WrittenBefore);
        // All of it is held back: nothing to write, and it is taken.
        assert_eq!(piece(id, 1, 1, "").await, Written);
        assert_eq!(piece(id, 1, 0, "wörld ").await, Refused);
        assert_eq!(piece(id, 1, 3, "after a gap").await, Refused);
        assert_eq!(piece(id, 2, 2, "of another attempt").await, Refused);
        // Two servers at once: one of them writes it.
        let (one, other) = tokio::join!(piece(id, 1, 2, "終\n"), piece(id, 1, 2, "終\n"));
        assert!(
            matches!(
                (one, other),
                (Written, WrittenBefore) | (WrittenBefore, Written)
            ),
            "{one:?} and {other:?}"
        );
        assert_eq!(whole(id).await, "wörld 終\n");

        match ending {
            "whole log" => pipeline_ops::update_job_log(db, id, "all of it")
                .await
                .expect("store the whole log"),
            "canceled" => assert!(pipeline_ops::cancel_pipeline_chain(db, pipeline.id)
                .await
                .expect("cancel")),
            "out of time" => {
                let ended = pipeline_ops::finish_embedded_job(
                    db,
                    pipeline.id,
                    stage.id,
                    id,
                    "failed",
                    Some(-1),
                    Some("all of it"),
                    None,
                )
                .await
                .expect("finish");
                assert!(ended.job_settled);
            }
            "handed back" => assert!(pipeline_ops::hand_back_active_job(db, id)
                .await
                .expect("hand back")
                .is_queued()),
            _ => {
                let said = pipeline_ops::end_live_job_log(db, id, 1, "no more")
                    .await
                    .expect("end it");
                assert_eq!(said.as_deref(), Some("\n[plombir-git] no more\n"));
            }
        }
        let after = whole(id).await;
        assert_eq!(piece(id, 1, 3, "late").await, Refused, "{ending}");
        assert_eq!(piece(id, 1, 2, "終\n").await, Refused, "{ending}");
        let again = pipeline_ops::end_live_job_log(db, id, 1, "no more")
            .await
            .expect("end it again");
        assert_eq!(again, None, "{ending}");
        assert_eq!(whole(id).await, after, "{ending}");

        if ending == "handed back" {
            assert!(pipeline_ops::start_job_if_active(db, id, None)
                .await
                .expect("start it again"));
            assert_eq!(piece(id, 1, 3, "late").await, Refused);
            assert_eq!(piece(id, 2, 0, "again\n").await, Written);
            assert_eq!(whole(id).await, format!("{after}again\n"));
            // The whole log of an attempt after the first is stored in pieces too.
            pipeline_ops::update_job_log(db, id, "again\n")
                .await
                .expect("store the whole log");
            assert_eq!(piece(id, 2, 1, "late").await, Refused);
            assert_eq!(whole(id).await, format!("{after}again\n"));
        }
    }
}

/// card_82a14157d5d7: a server of v0.4.6 put a job back in the queue and did not
/// close the log of its attempt. Whoever takes the job next does, once. What a
/// job that never started has in its log says why it waits, and is replaced.
#[tokio::test]
async fn a_claim_keeps_the_log_an_older_server_left_open_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let (runner, _) =
        runner_ops::register_runner(db, None, fixture.repo_id, "takes", "[]", None, None, None)
            .await
            .expect("register a runner");
    let pipeline = pipeline_ops::create_pipeline(
        db,
        fixture.repo_id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create a stage");
    for started in [true, false] {
        let id = pipeline_ops::create_job(
            db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create a job")
        .id;
        if started {
            let now = chrono::Utc::now().naive_utc();
            assert!(pipeline_ops::start_job_if_active(db, id, Some(now))
                .await
                .expect("start it"));
        }
        pipeline_ops::append_job_log(db, id, "wörld 終\n")
            .await
            .expect("write into its log");
        db.execute_unprepared(&format!(
            "UPDATE pipeline_jobs SET status = 'pending' WHERE id = {id}"
        ))
        .await
        .expect("put it back as v0.4.6 did");

        assert!(pipeline_ops::assign_job(db, id, runner.id)
            .await
            .expect("claim it"));
        assert!(pipeline_ops::start_job_if_active(db, id, None)
            .await
            .expect("start it"));
        let attempt = pipeline_ops::attempt_of_job(db, id).await.expect("ask");
        let shown = pipeline_ops::stream_job_log(db, id, attempt, 0, "live\n")
            .await
            .expect("show a line");
        assert_eq!(shown, pipeline_ops::LiveLogPiece::Written);
        pipeline_ops::update_job_log(db, id, "all of it")
            .await
            .expect("store the whole log");

        let log = pipeline_ops::get_job_log_slice(db, id, 0, 10_000)
            .await
            .expect("read the log")
            .expect("the job exists")
            .content
            .unwrap_or_default();
        let kept = "wörld 終\n\n[plombir-git] Attempt 1 was interrupted; the job runs again \
                    from the start.\n";
        let expected = format!("{}all of it", if started { kept } else { "" });
        assert_eq!(log, expected, "started: {started}");
    }
}

/// W18E-N8: a variant that is canceled because another one failed keeps what it
/// has shown, with the reason after it, and shows no more. One that has printed
/// nothing has the reason alone.
#[tokio::test]
async fn a_variant_canceled_by_fail_fast_keeps_its_live_log_on_every_backend() {
    use rg_db::ops::pipeline_ops::LiveLogPiece;

    let fixture = fixture().await;
    let db = &fixture.db;
    let pipeline = pipeline_ops::create_pipeline(
        db,
        fixture.repo_id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "test", 0)
        .await
        .expect("create a stage");
    let mut variants = Vec::new();
    for name in ["fails", "prints", "again", "waits"] {
        let id = pipeline_ops::create_job(
            db, stage.id, name, "true", None, None, None, None, None, None, false, None, None, None,
        )
        .await
        .expect("create a variant")
        .id;
        pipeline_matrix_ops::set_matrix_membership(db, id, "test", true, None)
            .await
            .expect("make it a variant");
        if name != "waits" {
            assert!(pipeline_ops::start_job_if_active(db, id, None)
                .await
                .expect("start it"));
        }
        variants.push(id);
    }
    let [fails, prints, again, waits] = variants[..] else {
        unreachable!()
    };
    for id in [prints, again] {
        let written = pipeline_ops::stream_job_log(db, id, 1, 0, "wörld\n")
            .await
            .expect("show a line");
        assert_eq!(written, LiveLogPiece::Written);
    }
    // Its second attempt has shown nothing yet.
    assert!(pipeline_ops::hand_back_active_job(db, again)
        .await
        .expect("hand it back")
        .is_queued());
    assert!(pipeline_ops::start_job_if_active(db, again, None)
        .await
        .expect("start it again"));
    let log = |id: i64| async move {
        pipeline_ops::get_job_log_slice(db, id, 0, 1000)
            .await
            .expect("read the log")
            .expect("the job exists")
            .content
            .unwrap_or_default()
    };
    let kept = log(again).await;
    assert!(kept.starts_with("wörld\n"), "{kept}");

    let ended = pipeline_ops::finish_embedded_job(
        db,
        pipeline.id,
        stage.id,
        fails,
        "failed",
        Some(1),
        Some("no\n"),
        None,
    )
    .await
    .expect("finish");
    assert!(ended.job_settled);

    let reason = "Canceled: `fails` failed, and the matrix job's strategy.fail-fast is on.\n";
    assert_eq!(log(prints).await, format!("wörld\n\n{reason}"));
    assert_eq!(log(again).await, format!("{kept}{reason}"));
    assert_eq!(log(waits).await, reason);
    for (id, attempt) in [(prints, 1), (again, 2)] {
        let job = pipeline_ops::get_job(db, id)
            .await
            .expect("read it")
            .expect("the job exists");
        assert_eq!(
            (job.status.as_str(), job.live_log_next),
            ("canceled", pipeline_ops::LIVE_LOG_IS_OVER)
        );
        let before = log(id).await;
        for number in 0..2 {
            let late = pipeline_ops::stream_job_log(db, id, attempt, number, "late\n")
                .await
                .expect("send a late piece");
            assert_eq!(late, LiveLogPiece::Refused);
        }
        assert_eq!(log(id).await, before);
    }
}

/// The upgrade to that number, with a job running: it has sent pieces, and has 0
/// for the next one, so its live log ends and its whole log is stored as ever.
#[tokio::test]
async fn a_job_that_runs_during_the_upgrade_ends_its_live_log_on_every_backend() {
    use rg_db::ops::pipeline_ops::LiveLogPiece;

    let fixture = fixture().await;
    let db = &fixture.db;
    let pipeline = pipeline_ops::create_pipeline(
        db,
        fixture.repo_id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create a stage");
    let id = pipeline_ops::create_job(
        db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("create a job")
    .id;
    assert!(pipeline_ops::start_job_if_active(db, id, None)
        .await
        .expect("start the job"));
    // As the release before wrote its pieces: 0, 1 and 2, without a number.
    pipeline_ops::append_job_log(db, id, "sent before\n")
        .await
        .expect("store what was sent");
    // The upgrade runs once more over a column that is there.
    upgrade_again(db, "m20261226_000022_live_log_next").await;

    assert_eq!(
        pipeline_ops::stream_job_log(db, id, 1, 3, "half of a secret")
            .await
            .expect("send the next one"),
        LiveLogPiece::Refused
    );
    assert!(pipeline_ops::end_live_job_log(db, id, 1, "no more")
        .await
        .expect("end it")
        .is_some());
    let log = |id: i64| async move {
        pipeline_ops::get_job_log_slice(db, id, 0, 1000)
            .await
            .expect("read the log")
            .expect("the job exists")
            .content
            .unwrap_or_default()
    };
    assert_eq!(log(id).await, "sent before\n\n[plombir-git] no more\n");
    pipeline_ops::update_job_log(db, id, "sent before\nand all the rest\n")
        .await
        .expect("store the whole log");
    assert_eq!(log(id).await, "sent before\nand all the rest\n");
}

/// A job's log is cut by the database: `substr` over the stored base, then the
/// appended chunks. PostgreSQL refused the statement outright, so every read
/// of a log answered 500 there (card_077b1aab471d).
#[tokio::test]
async fn a_job_log_is_read_in_pages_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let pipeline = pipeline_ops::create_pipeline(
        db,
        fixture.repo_id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create a stage");
    let job = pipeline_ops::create_job(
        db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("create a job");
    let page = |offset: i64, limit: i64| async move {
        let slice = pipeline_ops::get_job_log_slice(db, job.id, offset, limit)
            .await
            .unwrap_or_else(|error| panic!("read log at {offset}+{limit}: {error:#}"))
            .expect("the job exists");
        assert_eq!(slice.stage_id, stage.id);
        (
            slice.content.unwrap_or_default(),
            slice.total_length.unwrap_or_default(),
        )
    };

    assert_eq!(page(0, 100).await, (String::new(), 0), "no log yet");

    // The stored base: offsets count characters, not bytes.
    pipeline_ops::update_job_log(db, job.id, "héllo wörld")
        .await
        .expect("store the base log");
    assert_eq!(page(0, 5).await, ("héllo".to_string(), 11));
    assert_eq!(page(5, 100).await, (" wörld".to_string(), 11));
    // How `rg_core::agent` asks for the length alone.
    assert_eq!(page(0, 0).await, (String::new(), 11));

    // A chunk appended behind the base, and a page that spans both.
    pipeline_ops::append_job_log(db, job.id, "終 done")
        .await
        .expect("append a chunk");
    assert_eq!(page(6, 7).await, ("wörld\n終".to_string(), 18));
    assert_eq!(page(12, 100).await, ("終 done".to_string(), 18));

    // The route admits any offset below `i64::MAX`. Past the end is an empty
    // page, not a number the backend's `substr` has no overload for.
    for offset in [18, i64::from(i32::MAX), 1 << 40, i64::MAX - 1] {
        assert_eq!(page(offset, 262_144).await, (String::new(), 18));
    }
}

/// Taking part subscribes an account once and never overrules what is already
/// there. MySQL has no `DO NOTHING` and refused the statement, so there nobody
/// followed a thread and no event in one was delivered (card_be2c9392797f).
#[tokio::test]
async fn taking_part_in_a_thread_keeps_the_first_row_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    // The account is this test's own, so the subject id needs no issue behind
    // it to keep the key apart from other runs.
    let (kind, subject) = ("issue", fixture.repo_id);
    let take_part = |reason: &'static str| async move {
        thread_subscription_ops::subscribe_if_absent(
            db,
            fixture.user_id,
            fixture.repo_id,
            kind,
            subject,
            reason,
        )
        .await
        .unwrap_or_else(|error| panic!("subscribe as {reason}: {error:#}"));
        let row = thread_subscription_ops::find(db, fixture.user_id, kind, subject)
            .await
            .expect("read the subscription")
            .expect("the subscription exists");
        (row.id, row.subscribed, row.reason)
    };

    let (id, subscribed, reason) = take_part("author").await;
    assert_eq!((subscribed, reason.as_str()), (true, "author"));
    assert_eq!(
        take_part("commented").await,
        (id, true, "author".to_string()),
        "a later reason does not replace the first"
    );
    assert_eq!(
        thread_subscription_ops::list_subscribers(db, kind, subject)
            .await
            .expect("list subscribers"),
        [fixture.user_id]
    );

    thread_subscription_ops::set(db, fixture.user_id, fixture.repo_id, kind, subject, false)
        .await
        .expect("unsubscribe");
    assert_eq!(
        take_part("commented").await,
        (id, false, "manual".to_string()),
        "an explicit unsubscribe survives taking part again"
    );
}

/// `insert_digest_manifest` decides by the outcome of an insert that yields to
/// an existing row. On MySQL that insert is a no-op update of the key, and the
/// driver counts the matched row as affected, so the outcome has to be asked
/// of the real server.
#[tokio::test]
async fn an_insert_that_yields_says_so_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let namespace = format!("dialects/{}", uuid::Uuid::new_v4().simple());
    let registry = oci_ops::find_or_create_repo(db, fixture.repo_id, &namespace, fixture.user_id)
        .await
        .expect("create an OCI repository");
    let digest = format!("sha256:{}", "a".repeat(64));
    for expected in [
        ManifestInsertOutcome::Inserted,
        ManifestInsertOutcome::Existing,
        ManifestInsertOutcome::Existing,
    ] {
        let outcome = oci_ops::insert_digest_manifest(
            db,
            registry.id,
            &digest,
            "application/vnd.oci.image.manifest.v1+json",
            2,
            "{}",
            2,
            &[],
        )
        .await
        .expect("insert the manifest");
        assert_eq!(outcome, expected);
    }
}

/// card_695cbb087758: a publication says that it goes on, and nobody can say it
/// for another. An update that finds the row says so also when the time in it
/// is the one it writes.
#[tokio::test]
async fn a_publication_renews_its_own_lease_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let now = chrono::Utc::now();
    let object = lfs_object_ops::create(
        db,
        lfs_object::ActiveModel {
            repo_id: Set(fixture.repo_id),
            oid: Set(format!("{:0>64}", uuid::Uuid::new_v4().simple())),
            size: Set(1),
            uploaded: Set(false),
            created_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("register an LFS object");
    let key = format!("oci/{}", uuid::Uuid::new_v4().simple());

    let run_out = |minutes| chrono::Utc::now() - chrono::Duration::minutes(minutes);
    let bid = |token: &'static str, minutes| {
        let (key, id) = (key.clone(), object.id);
        async move {
            let object = lfs_object_ops::bid_for_publication_lease(db, id, token, run_out(minutes))
                .await
                .expect("bid for the object");
            let blob = oci_ops::bid_for_publication_lease(db, &key, token, run_out(minutes))
                .await
                .expect("bid for the key");
            (object, blob)
        }
    };
    let renew = |token: &'static str| {
        let (key, id) = (key.clone(), object.id);
        async move {
            let object = lfs_object_ops::renew_publication_lease(db, id, token)
                .await
                .expect("renew the lease of the object");
            let blob = oci_ops::renew_publication_lease(db, &key, token)
                .await
                .expect("renew the lease of the key");
            (object, blob)
        }
    };
    use lfs_object_ops::PublicationLeaseBid as ObjectBid;
    use oci_ops::PublicationLeaseBid as BlobBid;

    assert_eq!(
        bid("a-push", 15).await,
        (ObjectBid::Granted, BlobBid::Granted)
    );
    lfs_object::Entity::update_many()
        .col_expr(lfs_object::Column::PublisherSince, Expr::value(run_out(16)))
        .filter(lfs_object::Column::Id.eq(object.id))
        .exec(db)
        .await
        .expect("age the lease of the object");
    oci_publication_lease::Entity::update_many()
        .col_expr(
            oci_publication_lease::Column::Since,
            Expr::value(run_out(16)),
        )
        .filter(oci_publication_lease::Column::StorageKey.eq(key.as_str()))
        .exec(db)
        .await
        .expect("age the lease of the key");

    assert_eq!(renew("another-push").await, (false, false));
    assert_eq!(renew("a-push").await, (true, true));
    assert_eq!(renew("a-push").await, (true, true), "in the same second");
    assert_eq!(
        bid("another-push", 15).await,
        (ObjectBid::Busy, BlobBid::Busy)
    );

    // Whoever took it over has it, and the first one is told.
    assert_eq!(
        bid("another-push", -1).await,
        (ObjectBid::TakenOver, BlobBid::TakenOver)
    );
    assert_eq!(renew("a-push").await, (false, false));
}

/// A job prints whatever its commands print. PostgreSQL has no NUL in its text,
/// so one byte of a binary on the job's output lost the whole log there.
#[tokio::test]
async fn a_job_log_keeps_everything_but_the_nul() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let pipeline = pipeline_ops::create_pipeline(
        db,
        fixture.repo_id,
        "2222222222222222222222222222222222222222",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create a stage");
    let job = pipeline_ops::create_job(
        db, stage.id, "build", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("create a job");

    pipeline_ops::update_job_log(db, job.id, "one\0two")
        .await
        .expect("replace the log");
    pipeline_ops::append_job_log(db, job.id, "three\0")
        .await
        .expect("append to the log");
    let slice = pipeline_ops::get_job_log_slice(db, job.id, 0, 100)
        .await
        .expect("read the log")
        .expect("the job exists");
    assert_eq!(
        slice.content.as_deref(),
        Some("one\u{fffd}two\nthree\u{fffd}")
    );
    assert_eq!(slice.total_length, Some(14));
}

/// Git refs, paths and the ids other systems hand out are compared by their
/// letters *and* their case. MySQL's default collation folds the case, so a
/// push to `Feature` found the pull request of `feature`, and a name that
/// differed only in case could not be stored at all (card_4ca2a54bcbd1).
///
/// Every mix-up is collected, so one run names all of them.
#[tokio::test]
async fn names_that_differ_in_case_are_different_names_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let (repo_id, user_id) = (fixture.repo_id, fixture.user_id);
    let now = chrono::Utc::now();
    let mut mixed: Vec<String> = Vec::new();

    // A pull request belongs to one head branch.
    pull_request::ActiveModel {
        repo_id: Set(repo_id),
        number: Set(1),
        title: Set("reviewed".to_string()),
        state: Set("open".to_string()),
        is_draft: Set(false),
        auto_merge_enabled: Set(false),
        author_id: Set(user_id),
        head_branch: Set("feature".to_string()),
        base_branch: Set("main".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("open a pull request");
    let heads = |branch: &'static str| async move {
        pull_request_ops::list_open_with_head(db, repo_id, branch)
            .await
            .expect("find the pull requests of a branch")
            .len()
    };
    assert_eq!(heads("feature").await, 1);
    if heads("Feature").await != 0 {
        mixed.push("a push to `Feature` finds the pull request of `feature`".into());
    }

    // So does a pipeline.
    pipeline_ops::create_pipeline_row(
        db,
        pipeline_ops::NewPipeline {
            repo_id,
            commit_sha: "3333333333333333333333333333333333333333",
            ref_name: "refs/heads/feature",
            trigger_type: "push",
            triggered_by: None,
            concurrency_group: Some("deploy"),
            dispatch_inputs: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        },
    )
    .await
    .expect("create a pipeline");
    for (ref_name, expected) in [("refs/heads/feature", 1), ("refs/heads/Feature", 0)] {
        let found = pipeline_ops::find_active_pipelines_by_ref(db, repo_id, ref_name)
            .await
            .expect("find the pipelines of a ref")
            .len();
        if found != expected {
            mixed.push(format!("{found} pipelines on {ref_name}, not {expected}"));
        }
    }

    // Two branches can each have a protection rule.
    for branch in ["stable", "Stable"] {
        let rule = protected_branch::ActiveModel {
            repo_id: Set(repo_id),
            branch_name: Set(branch.to_string()),
            require_pr: Set(true),
            require_status_check: Set(false),
            require_approval: Set(false),
            allow_force_push: Set(false),
            require_signed_commits: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        if let Err(error) =
            protected_branch_ops::create_with_push_grants(db, None, rule, None).await
        {
            mixed.push(format!("protecting {branch}: {error:#}"));
        }
    }
    for branch in ["stable", "Stable", "STABLE"] {
        let rule = protected_branch_ops::find_by_repo_and_branch(db, repo_id, branch)
            .await
            .expect("find the rule of a branch");
        let found = rule.map(|rule| rule.branch_name);
        let expected = (branch != "STABLE").then(|| branch.to_string());
        if found != expected {
            mixed.push(format!("the rule of {branch} is {found:?}"));
        }
    }

    // Two tags can each have a release.
    for tag in ["v1.0-rc", "v1.0-RC"] {
        let row = release::ActiveModel {
            repo_id: Set(repo_id),
            tag_name: Set(tag.to_string()),
            target_commitish: Set("main".to_string()),
            title: Set(tag.to_string()),
            is_draft: Set(false),
            is_prerelease: Set(false),
            author_id: Set(Some(user_id)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        if let Err(error) = release_ops::create(db, row).await {
            mixed.push(format!("releasing {tag}: {error:#}"));
        }
    }

    // Two files can each be locked.
    for path in ["art/Logo.psd", "art/logo.psd"] {
        match lfs_lock_ops::create(db, repo_id, path, None, user_id, now)
            .await
            .expect("lock a file")
        {
            LockAttempt::Created(_) => {}
            LockAttempt::Held(lock) => {
                mixed.push(format!("{path} is held by the lock on {}", lock.path));
            }
        }
    }

    // Two checks can each report on a commit.
    let sha = "4444444444444444444444444444444444444444";
    let report = |context: &'static str, state: &str| {
        let status = commit_status::ActiveModel {
            repo_id: Set(repo_id),
            sha: Set(sha.to_string()),
            state: Set(state.to_string()),
            context: Set(context.to_string()),
            description: Set(None),
            target_url: Set(None),
            creator_id: Set(Some(user_id)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        commit_status_ops::create_or_update(db, repo_id, sha, context, status)
    };
    for (context, state) in [("ci/build", "failure"), ("CI/Build", "success")] {
        report(context, state).await.expect("report a check");
    }
    let mut reported: Vec<_> = commit_status_ops::list_by_sha(db, repo_id, sha)
        .await
        .expect("list the checks of a commit")
        .into_iter()
        .map(|status| (status.context, status.state))
        .collect();
    reported.sort();
    let expected = [("CI/Build", "success"), ("ci/build", "failure")]
        .map(|(context, state)| (context.to_string(), state.to_string()));
    if reported != expected {
        mixed.push(format!("the checks of one commit are {reported:?}"));
    }

    // Two packages can each have a name.
    let registry = package_registry_ops::find_or_create(db, repo_id, "npm")
        .await
        .expect("create a registry");
    for name in ["jsonstream", "JSONStream"] {
        let package = package_ops::find_or_create(db, registry.id, user_id, name, None, None, None)
            .await
            .expect("create a package");
        if package.name != name {
            mixed.push(format!("publishing {name} landed in {}", package.name));
        }
    }

    // An id from another system names one account there.
    let provider = format!("sso{}", uuid::Uuid::new_v4().simple());
    oauth_account::ActiveModel {
        user_id: Set(user_id),
        provider: Set(provider.clone()),
        provider_user_id: Set("AbCdEf".to_string()),
        provider_username: Set("somebody".to_string()),
        email: Set("somebody@example.com".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("link an external account");
    for (uid, linked) in [("AbCdEf", true), ("aBcDeF", false)] {
        let found = oauth_account_ops::find_by_provider_and_uid(db, &provider, uid)
            .await
            .expect("find an external account");
        if found.is_some() != linked {
            mixed.push(format!("external id {uid} is linked: {}", !linked));
        }
    }

    assert!(mixed.is_empty(), "{}", mixed.join("\n"));
}

/// MySQL takes `é` in one code point and in two for the same name, and does not
/// see a character that takes no room. Everywhere else they are two names, so
/// both can be there, and asking for the one never answers with the other
/// (card_68c0134891d0, card_0abda51b2004).
#[tokio::test]
async fn names_that_only_look_the_same_stand_side_by_side_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let mut wrong: Vec<String> = Vec::new();
    // The same letter in one code point and in two, and a character that takes
    // no room.
    for pair in [
        ["\u{e9}tude", "e\u{301}tude"],
        ["release", "rel\u{200b}ease"],
    ] {
        // Written one after the other, then read: what the second write did to
        // the first shows as well.
        for name in pair {
            write_everything_named(&fixture, name, &mut wrong).await;
        }
        for name in pair {
            read_everything_named(&fixture, name, &mut wrong).await;
        }
        // Dropping the one leaves the other.
        let registry = package_registry_ops::find_or_create(db, fixture.repo_id, "generic")
            .await
            .expect("find the registry");
        let tagged = package_ops::find_by_registry_and_name(db, registry.id, "tagged")
            .await
            .expect("find the tagged package")
            .expect("the tagged package");
        npm_dist_tag_ops::delete(db, tagged.id, pair[1])
            .await
            .expect("delete a tag");
        let left: Vec<String> = npm_dist_tag_ops::list_by_package(db, tagged.id)
            .await
            .expect("list the tags")
            .into_iter()
            .map(|(tag, _)| tag)
            .collect();
        if !left.iter().any(|tag| tag == pair[0]) || left.iter().any(|tag| tag == pair[1]) {
            wrong.push(format!("deleting dist-tag {:?} left {left:?}", pair[1]));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Make one of everything that a name has to be the only one of, all called
/// `name`, each saying so in a column of its own.
async fn write_everything_named(fixture: &Fixture, name: &str, wrong: &mut Vec<String>) {
    let (db, repo_id, user_id) = (&fixture.db, fixture.repo_id, fixture.user_id);
    let now = chrono::Utc::now();
    let mut refused = |what: &str, error: String| {
        wrong.push(format!("{what} {name:?} is refused: {error}"));
    };

    // A package, a version, a file and a dist-tag. Those of the second name
    // hang off packages of their own, so that one refusal does not hide the
    // next.
    let registry = package_registry_ops::find_or_create(db, repo_id, "generic")
        .await
        .expect("create a registry");
    let package = |name: &'static str| {
        package_ops::find_or_create(db, registry.id, user_id, name, None, None, None)
    };
    let version = |package: i64, number: &str, of: &str| {
        let (number, of) = (number.to_string(), of.to_string());
        async move {
            package_version_ops::create(db, package, &number, None, None, Some(&of), 1, None, None)
                .await
        }
    };
    if let Err(error) =
        package_ops::create(db, registry.id, user_id, name, Some(name), None, None).await
    {
        refused("package", error.to_string());
    }
    let versions = package("versions").await.expect("create a package").id;
    if let Err(error) = version(versions, name, name).await {
        refused("version", error.to_string());
    }
    // The key a protocol derives is unique beside the version it comes from.
    let keyed = package("keyed").await.expect("create a package").id;
    let number: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
    if let Err(error) = package_version_ops::create(
        db,
        keyed,
        &number,
        Some(name),
        None,
        Some(name),
        1,
        None,
        None,
    )
    .await
    {
        refused("version key", error.to_string());
    }
    let variants = package("variants").await.expect("create a package").id;
    if let Err(error) = package_version_ops::create_with_protocol_identity(
        db,
        variants,
        "1.0.0",
        None,
        name,
        None,
        Some(name),
        1,
        None,
        None,
    )
    .await
    {
        refused("version variant", error.to_string());
    }
    let holder = package("files").await.expect("create a package").id;
    let holder = match package_version_ops::find_by_package_and_version(db, holder, "1.0.0")
        .await
        .expect("find the version of the files")
    {
        Some(holder) => holder.id,
        None => {
            version(holder, "1.0.0", "files")
                .await
                .expect("create the version of the files")
                .id
        }
    };
    if let Err(error) = package_file_ops::create(
        db,
        holder,
        name,
        1,
        Default::default(),
        &format!("{holder}/{name}"),
    )
    .await
    {
        refused("package file", error.to_string());
    }
    let tagged = package("tagged").await.expect("create a package").id;
    let pointed = version(tagged, &number, name)
        .await
        .expect("create the version of a tag");
    if let Err(error) = npm_dist_tag_ops::upsert(db, tagged, name, pointed.id).await {
        refused("dist-tag", error.to_string());
    }

    let page = wiki_page::ActiveModel {
        repo_id: Set(repo_id),
        title: Set(name.to_string()),
        content: Set(name.to_string()),
        edit_version: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    if let Err(error) = wiki_page_ops::create(db, page).await {
        refused("wiki page", format!("{error:#}"));
    }
    let rule = protected_branch::ActiveModel {
        repo_id: Set(repo_id),
        branch_name: Set(name.to_string()),
        require_pr: Set(true),
        require_status_check: Set(false),
        required_status_checks: Set(Some(name.to_string())),
        require_approval: Set(false),
        allow_force_push: Set(false),
        require_signed_commits: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    if let Err(error) = protected_branch_ops::create_with_push_grants(db, None, rule, None).await {
        refused("branch rule", format!("{error:#}"));
    }
    let rule = protected_tag::ActiveModel {
        repo_id: Set(repo_id),
        pattern: Set(name.to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    if let Err(error) = protected_tag_ops::create_with_push_grants(db, None, rule, None).await {
        refused("tag rule", format!("{error:#}"));
    }
    let release = release::ActiveModel {
        repo_id: Set(repo_id),
        tag_name: Set(name.to_string()),
        target_commitish: Set("main".to_string()),
        title: Set(name.to_string()),
        is_draft: Set(false),
        is_prerelease: Set(false),
        author_id: Set(Some(user_id)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    if let Err(error) = release_ops::create(db, release).await {
        refused("release", format!("{error:#}"));
    }
    let sha = "5555555555555555555555555555555555555555";
    let status = commit_status::ActiveModel {
        repo_id: Set(repo_id),
        sha: Set(sha.to_string()),
        state: Set("success".to_string()),
        context: Set(name.to_string()),
        description: Set(Some(name.to_string())),
        target_url: Set(None),
        creator_id: Set(Some(user_id)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    if let Err(error) = commit_status_ops::create_or_update(db, repo_id, sha, name, status).await {
        refused("check", format!("{error:#}"));
    }
    match lfs_lock_ops::create(db, repo_id, name, Some(name), user_id, now).await {
        Ok(LockAttempt::Created(_)) => {}
        Ok(LockAttempt::Held(lock)) => refused("lock", format!("held by {:?}", lock.path)),
        Err(error) => refused("lock", format!("{error:#}")),
    }
    // Seen for the first time, and then due.
    for (minute, expected) in [(1_000, TickClaim::Recorded), (1_010, TickClaim::Claimed)] {
        let claim = ci_schedule_ops::claim_tick(db, repo_id, name, "0 3 * * *", minute, 5)
            .await
            .expect("claim a tick");
        if claim != expected {
            refused("schedule", format!("{claim:?} at {minute}"));
        }
    }
    let begun = imported_object_ops::begin(db, &source(repo_id), ObjectKind::Release, name).await;
    if let Err(error) = begun {
        refused("imported object", format!("{error:#}"));
    }
    let linked = oauth_account::ActiveModel {
        user_id: Set(user_id),
        provider: Set(format!("sso{repo_id}")),
        provider_user_id: Set(name.to_string()),
        provider_username: Set(name.to_string()),
        email: Set("somebody@example.com".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await;
    if let Err(error) = linked {
        refused("external account", error.to_string());
    }
    // A sign-in provider, and the one account everybody has with it.
    let slug = format!("{name}{repo_id}");
    let provider = SsoProviderInput {
        name,
        slug: &slug,
        provider_type: "oidc",
        ..Default::default()
    };
    if let Err(error) = sso_provider_ops::create(db, None, provider).await {
        refused("sign-in provider", error.to_string());
    }
    let linked =
        oauth_account_ops::link(db, user_id, &slug, "1", name, "somebody@example.com").await;
    if let Err(error) = linked {
        refused("account of a provider", error.to_string());
    }
}

fn source(repo_id: i64) -> SourceRepository<'static> {
    SourceRepository {
        repo_id,
        origin: "github:https://example.com:443",
        source_repo_id: 7,
    }
}

/// Ask for everything [`write_everything_named`] made, by its name. Each answer
/// has to be the row that says `name`.
async fn read_everything_named(fixture: &Fixture, name: &str, wrong: &mut Vec<String>) {
    let (db, repo_id) = (&fixture.db, fixture.repo_id);
    let mut check = |what: &str, found: Option<String>| {
        if found.as_deref() != Some(name) {
            wrong.push(format!("{what} {name:?} is answered with {found:?}"));
        }
    };

    let registry = package_registry_ops::find_or_create(db, repo_id, "generic")
        .await
        .expect("find the registry");
    let package = |name: &str| {
        let name = name.to_string();
        async move {
            package_ops::find_by_registry_and_name(db, registry.id, &name)
                .await
                .expect("find a package")
        }
    };
    let holder = |name: &'static str| {
        let found = package(name);
        async move { found.await.expect("the package is there").id }
    };
    check(
        "package",
        package(name).await.and_then(|found| found.description),
    );
    let versions = holder("versions").await;
    let found = package_version_ops::find_by_package_and_version(db, versions, name)
        .await
        .expect("find a version");
    check("version", found.and_then(|found| found.metadata));
    let listed = package_version_ops::list_by_package_and_versions(db, versions, vec![name.into()])
        .await
        .expect("find versions by their numbers");
    check(
        "listed versions",
        listed
            .iter()
            .map(|one| one.version.clone())
            .reduce(|a, b| a + &b),
    );
    let keyed = holder("keyed").await;
    let found = package_version_ops::find_by_package_and_protocol_version_key(db, keyed, name)
        .await
        .expect("find a version by its key");
    check("version key", found.and_then(|found| found.metadata));
    let variants = package_version_ops::list_by_package(db, holder("variants").await)
        .await
        .expect("list the variants");
    let variant = variants
        .into_iter()
        .find(|found| found.protocol_variant_key == name);
    check("version variant", variant.and_then(|found| found.metadata));

    let holders = package_file_ops::versions_holding(db, registry.id, name)
        .await
        .expect("find who holds a file");
    let mut files = Vec::new();
    for holder in holders {
        for file in package_file_ops::list_by_version(db, holder.id)
            .await
            .expect("list the files of a version")
        {
            if file.storage_path == format!("{}/{name}", holder.id) {
                files.push(file.filename);
            }
        }
    }
    check("package file", files.pop());
    let tags = npm_dist_tag_ops::list_by_package(db, holder("tagged").await)
        .await
        .expect("list the tags");
    let tag = tags.into_iter().find(|(tag, _)| tag == name);
    check("dist-tag", tag.and_then(|(_, version)| version.metadata));

    let page = wiki_page_ops::find_by_repo_and_title(db, repo_id, name)
        .await
        .expect("find a page");
    check("wiki page", page.map(|page| page.content));
    let rule = protected_branch_ops::find_by_repo_and_branch(db, repo_id, name)
        .await
        .expect("find a branch rule");
    check(
        "branch rule",
        rule.and_then(|rule| rule.required_status_checks),
    );
    let rules = protected_tag_ops::list_by_repo(db, repo_id)
        .await
        .expect("list the tag rules");
    let rule = rules.into_iter().find(|rule| rule.pattern == name);
    check("tag rule", rule.map(|rule| rule.pattern));
    let release = release_ops::find_by_repo_and_tag(db, repo_id, name)
        .await
        .expect("find a release");
    check("release", release.map(|release| release.title));
    let sha = "5555555555555555555555555555555555555555";
    let checks = commit_status_ops::list_by_sha(db, repo_id, sha)
        .await
        .expect("list the checks of a commit");
    let status = checks.into_iter().find(|status| status.context == name);
    check("check", status.and_then(|status| status.description));
    let query = LockQuery {
        path: Some(name),
        ..Default::default()
    };
    let (mut locks, _) = lfs_lock_ops::list(db, repo_id, &query, 10)
        .await
        .expect("list the locks on a path");
    check("lock", locks.pop().and_then(|lock| lock.ref_name));
    let ticks = ci_schedule_ops::list_for_repo(db, repo_id)
        .await
        .expect("list the schedules");
    let tick = ticks.into_iter().find(|tick| tick.workflow == name);
    check(
        "schedule",
        tick.filter(|tick| tick.last_tick_minute == 1_010)
            .map(|tick| tick.workflow),
    );
    let object = imported_object_ops::find(db, &source(repo_id), ObjectKind::Release, name)
        .await
        .expect("find an imported object");
    check("imported object", object.map(|object| object.source_id));
    let account = oauth_account_ops::find_by_provider_and_uid(db, &format!("sso{repo_id}"), name)
        .await
        .expect("find an external account");
    check(
        "external account",
        account.map(|account| account.provider_username),
    );
    let slug = format!("{name}{repo_id}");
    let provider = sso_provider_ops::find_by_slug(db, &slug)
        .await
        .expect("find a sign-in provider");
    check("sign-in provider", provider.map(|provider| provider.name));
    let account = oauth_account_ops::find_by_provider_and_uid(db, &slug, "1")
        .await
        .expect("find an account of a provider");
    check(
        "account of a provider",
        account.map(|account| account.provider_username),
    );
}

/// A name is still the only one of its kind: the very same bytes are refused,
/// also where the database compared by its collation before.
#[tokio::test]
async fn the_very_same_name_is_refused_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let name = "e\u{301}tude";
    let registry = package_registry_ops::find_or_create(db, fixture.repo_id, "generic")
        .await
        .expect("create a registry");
    let create = || package_ops::create(db, registry.id, fixture.user_id, name, None, None, None);
    let first = create().await.expect("create a package");
    let refused = |what: &str, again: Result<(), DbErr>| match again {
        Ok(()) => panic!("there are two of {what} {name:?}"),
        Err(error) => assert!(rg_db::is_unique_violation(&error), "{what}: {error}"),
    };
    refused("package", create().await.map(drop));
    let version =
        || package_version_ops::create(db, first.id, name, None, None, None, 1, None, None);
    let one = version().await.expect("create a version");
    refused("version", version().await.map(drop));
    let file = || package_file_ops::create(db, one.id, name, 1, Default::default(), "a/b");
    file().await.expect("record a file");
    refused("file", file().await.map(drop));
}

/// What a workflow, an organization or a push names: an environment, a matrix
/// job, a team and a branch. Each is the one that has the very name, on MySQL as
/// on SQLite and PostgreSQL (W12C-R1).
#[tokio::test]
async fn a_name_a_workflow_or_an_organization_chose_is_answered_only_for_itself_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let (repo_id, user_id) = (fixture.repo_id, fixture.user_id);
    let now = chrono::Utc::now();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let org = org_ops::create_org(
        db,
        &format!("org{}", &suffix[..10]),
        None,
        None,
        user_id,
        "public",
    )
    .await
    .expect("create an organization");
    let (runner, _) =
        runner_ops::register_runner(db, None, repo_id, "dialects", "[]", None, None, None)
            .await
            .expect("register a runner");
    let mut mixed: Vec<String> = Vec::new();
    for (name, double) in [
        ("build", "Build"),
        ("caf\u{e9}", "cafe\u{301}"),
        ("release", "rel\u{200b}ease"),
    ] {
        let mut same = |what: &str, found: bool| {
            if found {
                mixed.push(format!("{what} {double:?} is the one of {name:?}"));
            }
        };

        let environment = |name: &str| ci_environment::ActiveModel {
            repo_id: Set(repo_id),
            name: Set(name.to_string()),
            protected: Set(false),
            required_approvals: Set(0),
            allowed_approver_ids: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        ci_environment_ops::create_with_approvers(db, None, environment(name), Vec::new())
            .await
            .expect("create an environment");
        let found = ci_environment_ops::find_by_name(db, repo_id, double).await;
        same("environment", found.expect("find one").is_some());

        org_ops::create_team(db, org.id, name, None, "read")
            .await
            .expect("create a team");
        let found = org_ops::find_team_by_name(db, org.id, double).await;
        same("team", found.expect("find a team").is_some());

        // They are two names to everybody, so both can be there.
        let created =
            ci_environment_ops::create_with_approvers(db, None, environment(double), Vec::new());
        same("new environment", created.await.is_err());
        let created = org_ops::create_team(db, org.id, double, None, "read").await;
        same("new team", created.is_err());

        let sha = "5555555555555555555555555555555555555555";
        let branch = format!("refs/heads/{name}");
        branch_push_ops::record(db, repo_id, &branch, sha, Some(user_id), None, None)
            .await
            .expect("record a push");
        let branch = format!("refs/heads/{double}");
        let found = branch_push_ops::latest_of_branch_at(db, repo_id, &branch, sha).await;
        same("push of branch", found.expect("find a push").is_some());

        // A mail about the one title does not settle what is owed for the other.
        let owed = notification::ActiveModel {
            user_id: Set(user_id),
            event_type: Set("issue".to_string()),
            title: Set(name.to_string()),
            body: Set(Some(name.to_string())),
            is_read: Set(false),
            created_at: Set(now),
            email_pending: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("write a notification");
        for sent in [
            notification::Model {
                title: double.to_string(),
                ..owed.clone()
            },
            notification::Model {
                body: Some(double.to_string()),
                ..owed.clone()
            },
        ] {
            let cleared = notification_ops::clear_email_pending(db, &[sent]).await;
            same("mail", cleared.expect("clear what was sent") != 0);
        }

        // Two matrix jobs of one stage, each one variant at a time.
        let pipeline =
            pipeline_ops::create_pipeline(db, repo_id, sha, "refs/heads/main", "push", None)
                .await
                .expect("create a pipeline");
        let stage = pipeline_ops::create_stage(db, pipeline.id, "test", 0)
            .await
            .expect("create a stage");
        let variant = |group: &'static str, n: u32| async move {
            let title = format!("{group} [n={n}]");
            let job = pipeline_ops::create_job(
                db, stage.id, &title, "true", None, None, None, None, None, None, false, None,
                None, None,
            )
            .await
            .expect("create a job");
            pipeline_matrix_ops::set_matrix_membership(db, job.id, group, true, Some(1))
                .await
                .expect("make it a variant");
            job.id
        };
        let failing = variant(name, 1).await;
        let waiting = variant(name, 2).await;
        let others = [variant(double, 1).await, variant(double, 2).await];
        let job = |id: i64| async move {
            pipeline_ops::get_job(db, id)
                .await
                .expect("read a job")
                .expect("the job is there")
        };
        assert!(pipeline_ops::assign_job(db, failing, runner.id)
            .await
            .expect("hand out a variant"));
        let handed_out = pipeline_ops::assign_job(db, others[0], runner.id).await;
        same("full matrix", !handed_out.expect("hand out the other"));
        assert!(pipeline_ops::start_job_if_active(db, failing, None)
            .await
            .expect("start a variant"));
        pipeline_ops::finish_runner_job(
            db,
            runner.id,
            &job(failing).await,
            "failed",
            Some(1),
            None,
            Some(now.naive_utc()),
        )
        .await
        .expect("fail a variant");
        assert_eq!(job(waiting).await.status, "canceled", "fail-fast");
        for other in others {
            same("canceled matrix", job(other).await.status == "canceled");
        }
    }
    assert!(mixed.is_empty(), "{}", mixed.join("\n"));
}

/// An address is one whatever its capitals, and nothing else about it is: `á` is
/// not `a`. MySQL's collation says it is, and an account was found by the address
/// of somebody else (W12C-R2).
#[tokio::test]
async fn an_account_is_not_found_by_an_address_that_only_looks_like_its_own_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let user = user_ops::find_by_id(db, fixture.user_id)
        .await
        .expect("read the account")
        .expect("the account");
    let mut mixed: Vec<String> = Vec::new();

    let shouted = user_ops::find_by_email(db, &user.email.to_uppercase())
        .await
        .expect("look an address up");
    assert_eq!(shouted.map(|user| user.id), Some(user.id));
    let shouted = user_ops::find_only_by_email_in_any_case(db, &user.email)
        .await
        .expect("look an address up");
    assert_eq!(shouted.map(|user| user.id), Some(user.id));

    for double in [
        user.email.replacen('a', "\u{e1}", 1),
        user.email.replacen('a', "a\u{200b}", 1),
    ] {
        let mut same = |what: &str, found: bool| {
            if found {
                mixed.push(format!("{what} {double:?} is the one of {:?}", user.email));
            }
        };
        let found = user_ops::find_by_email(db, &double).await;
        same("account", found.expect("look an address up").is_some());
        let found = user_ops::find_only_by_email_in_any_case(db, &double).await;
        same("merger", found.expect("look an address up").is_some());
        let marked = user_ops::mark_email_verified(db, user.id, &double).await;
        same("proof", marked.expect("mark an address").is_some());
    }

    // Two people waiting for the mail that lets them register.
    let start = chrono::Utc::now() - chrono::Duration::minutes(1);
    let expires = chrono::Utc::now() + chrono::Duration::hours(1);
    let waiting = format!("w{}", user.email);
    let double = waiting.replacen('a', "\u{e1}", 1);
    let token = |of: &str| format!("{of}{}", uuid::Uuid::new_v4().simple());
    let first = token("first");
    let register = |email: String, token: String| async move {
        email_confirmation_ops::replace_pending_registration(
            db, &email, "somebody", "hash", &token, expires,
        )
        .await
        .expect("wait for an address")
    };
    register(waiting.clone(), first.clone()).await;
    let mailed = email_confirmation_ops::mailed_since(db, &double, start).await;
    if mailed.expect("look for a mail") {
        mixed.push(format!("mail to {waiting:?} is mail to {double:?}"));
    }
    register(double.clone(), token("second")).await;
    let link = email_confirmation_ops::find_live(db, &first).await;
    if link.expect("look a link up").is_none() {
        mixed.push(format!("{double:?} took the link of {waiting:?}"));
    }

    assert!(mixed.is_empty(), "{}", mixed.join("\n"));
}

/// A directory takes a `uid` for the same one in any case (RFC 4519).
#[tokio::test]
async fn a_directory_account_is_found_by_its_uid_in_any_case_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let uid = format!("u{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let email = format!("{uid}@example.com");
    let account = user_ops::create_ldap_user(db, 1, &uid, &email, None, Some(&uid))
        .await
        .expect("create an account");
    for typed in [uid.clone(), uid.to_uppercase()] {
        let found = user_ops::find_by_ldap_provider_and_uid(db, 1, &typed)
            .await
            .expect("look a uid up");
        assert_eq!(found.map(|user| user.id), Some(account.id), "{typed}");
    }
    let elsewhere = user_ops::find_by_ldap_provider_and_uid(db, 2, &uid).await;
    assert!(elsewhere.expect("look a uid up").is_none());
}

/// The links of a provider name it by its slug, and the code compares the two
/// byte for byte. So does the database, or a provider cannot be renamed from
/// `Corp` to `corp`, and signs in under a name nobody can unlink (W12C-R2).
#[tokio::test]
async fn a_sign_in_provider_is_the_one_of_the_very_slug_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    // A slug has thirty characters.
    let suffix = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let mut mixed: Vec<String> = Vec::new();
    for (name, double) in [("Corp", "corp"), ("caf\u{e9}", "cafe\u{301}")] {
        let (slug, double) = (format!("{name}{suffix}"), format!("{double}{suffix}"));
        let mut same = |what: &str, found: bool| {
            if found {
                mixed.push(format!("{what} {double:?} is the one of {slug:?}"));
            }
        };
        fn named(slug: &str) -> SsoProviderInput<'_> {
            SsoProviderInput {
                name: "Corp",
                slug,
                provider_type: "oidc",
                enabled: true,
                ..Default::default()
            }
        }
        let provider = sso_provider_ops::create(db, None, named(&slug))
            .await
            .expect("create a provider");
        oauth_account_ops::link(
            db,
            fixture.user_id,
            &slug,
            "subject",
            "somebody",
            "somebody@example.com",
        )
        .await
        .expect("link an account")
        .expect("the link");

        let found = sso_provider_ops::find_by_slug(db, &double).await;
        same("provider", found.expect("find a provider").is_some());
        let found = oauth_account_ops::find_by_provider_and_uid(db, &double, "subject").await;
        same("link", found.expect("find a link").is_some());
        let held = oauth_account_ops::count_by_provider(db, &double).await;
        same("count of links", held.expect("count the links") != 0);

        let renamed = sso_provider_ops::update_settings(db, None, provider.id, named(&double))
            .await
            .expect("rename a provider");
        let carried = matches!(
            &renamed,
            SsoProviderUpdate::Written {
                moved_identities: 1,
                ..
            }
        );
        same("new slug", !carried);
        if carried {
            let found = oauth_account_ops::find_by_provider_and_uid(db, &double, "subject").await;
            assert!(found.expect("find a link").is_some(), "{double:?}");
            let found = oauth_account_ops::find_by_provider_and_uid(db, &slug, "subject").await;
            same("old link", found.expect("find a link").is_some());
        }
    }
    assert!(mixed.is_empty(), "{}", mixed.join("\n"));
}

/// Cargo and NuGet find a package whatever the case of its name, PyPI whatever
/// its separators as well. Two first publications under two spellings are
/// therefore one package, and only the database can hold that against two
/// servers publishing at once.
#[tokio::test]
async fn a_package_name_is_one_package_by_the_rule_of_its_protocol_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let user_id = fixture.user_id;
    for (package_type, name, again) in [
        ("cargo", "DemoLib", "demolib"),
        ("nuget", "Demo.Lib", "demo.lib"),
        ("pypi", "Demo_Lib", "demo.-lib"),
    ] {
        let registry = package_registry_ops::find_or_create(db, fixture.repo_id, package_type)
            .await
            .expect("create a registry");
        let first = package_ops::create(db, registry.id, user_id, name, None, None, None)
            .await
            .expect("create a package");
        // What the loser of a race does: it has read that there is none.
        match package_ops::create(db, registry.id, user_id, again, None, None, None).await {
            Ok(second) => panic!("{package_type} has {name} and {} apart", second.name),
            Err(error) => assert!(rg_db::is_unique_violation(&error), "{error}"),
        }
        let found = package_ops::find_or_create(db, registry.id, user_id, again, None, None, None)
            .await
            .expect("find the package under its other spelling");
        assert_eq!((found.id, found.name.as_str()), (first.id, name));

        let race = |name: &'static str| {
            package_ops::find_or_create(db, registry.id, user_id, name, None, None, None)
        };
        let (one, other) = tokio::join!(race("Raced_name"), race("raced_Name"));
        assert_eq!(
            one.expect("publish first").id,
            other.expect("publish at the same time").id,
            "{package_type}"
        );
    }
}

/// Bring the database to where the release before `migration` left it, and
/// upgrade it again. The migration's own record is what goes: it changes rows,
/// not the schema, and the rows the test needs are written by the test.
///
/// An upgrade has its database to itself. On a server the other tests write to
/// the same one meanwhile, so one that lost a collision with them starts again.
async fn upgrade_again(db: &DatabaseConnection, migration: &str) {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one_at_a_time = ONE_AT_A_TIME.lock().await;
    db.execute_unprepared(&format!(
        "DELETE FROM seaql_migrations WHERE version = '{migration}'"
    ))
    .await
    .expect("forget the migration");
    migrate(db).await;
}

/// The three public providers every instance is born with stand switched off
/// and without keys. An administrator who fills one in and switches it on has
/// not said that anybody with an account there may have one here
/// (card_5b58b82bcb34). A provider somebody set up keeps what it says.
#[tokio::test]
async fn an_untouched_public_provider_creates_no_accounts_on_every_backend() {
    use rg_db::entities::sso_provider;

    let fixture = fixture().await;
    let db = &fixture.db;
    let creates_accounts = |slug: &'static str| async move {
        rg_db::ops::sso_provider_ops::find_by_slug(db, slug)
            .await
            .expect("read the provider")
            .unwrap_or_else(|| panic!("{slug} is one of the providers an instance is born with"))
            .auto_provision
    };
    for slug in ["github", "google", "gitlab"] {
        assert!(!creates_accounts(slug).await, "a new instance: {slug}");
    }

    // An instance of the release before, which had `true` for all of them.
    let write = |slug: &'static str, enabled: bool, client_id: Option<&'static str>| async move {
        let row = rg_db::ops::sso_provider_ops::find_by_slug(db, slug)
            .await
            .expect("read the provider")
            .expect("the provider");
        let mut row: sso_provider::ActiveModel = row.into();
        row.enabled = Set(enabled);
        row.client_id = Set(client_id.map(str::to_string));
        row.auto_provision = Set(true);
        row.update(db).await.expect("write the provider");
    };
    write("github", true, Some("client")).await;
    write("google", false, Some("client")).await;
    write("gitlab", false, Some("")).await;
    let directory = format!(
        "directory-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let now = chrono::Utc::now();
    let directory = sso_provider::ActiveModel {
        name: Set("Directory".to_string()),
        slug: Set(directory),
        provider_type: Set("ldap".to_string()),
        enabled: Set(false),
        auto_provision: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("a directory of the instance's own");

    const MIGRATION: &str = "m20261226_000020_untouched_sso_providers";
    // Twice: a start cut off after the write and before its record.
    for _ in 0..2 {
        upgrade_again(db, MIGRATION).await;
        assert!(!creates_accounts("gitlab").await, "untouched");
        assert!(creates_accounts("github").await, "in use");
        assert!(creates_accounts("google").await, "set up, and off for now");
        let kept = rg_db::ops::sso_provider_ops::find_by_id(db, directory.id)
            .await
            .expect("read the directory")
            .expect("the directory");
        assert!(kept.auto_provision, "not one an instance is born with");
    }

    // A server's database is there for the next run.
    write("github", false, None).await;
    write("google", false, None).await;
    upgrade_again(db, MIGRATION).await;
}

/// An issue and a pull request of `fixture`'s repository in `milestone`.
async fn planned_work(fixture: &Fixture, number: i64, milestone: i64) -> (i64, i64) {
    let now = chrono::Utc::now();
    let issue = rg_db::entities::issue::ActiveModel {
        repo_id: Set(fixture.repo_id),
        number: Set(number),
        title: Set("planned".to_string()),
        state: Set("open".to_string()),
        author_id: Set(fixture.user_id),
        milestone_id: Set(Some(milestone)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&fixture.db)
    .await
    .expect("open an issue");
    let pull = pull_request::ActiveModel {
        repo_id: Set(fixture.repo_id),
        number: Set(number + 1),
        title: Set("planned".to_string()),
        state: Set("open".to_string()),
        is_draft: Set(false),
        auto_merge_enabled: Set(false),
        author_id: Set(fixture.user_id),
        head_branch: Set("work".to_string()),
        base_branch: Set("main".to_string()),
        milestone_id: Set(Some(milestone)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&fixture.db)
    .await
    .expect("open a pull request");
    (issue.id, pull.id)
}

/// The milestones an issue and a pull request name.
async fn milestones_of(db: &DatabaseConnection, work: (i64, i64)) -> (Option<i64>, Option<i64>) {
    let issue = rg_db::entities::issue::Entity::find_by_id(work.0)
        .one(db)
        .await
        .expect("read the issue")
        .expect("the issue");
    let pull = pull_request::Entity::find_by_id(work.1)
        .one(db)
        .await
        .expect("read the pull request")
        .expect("the pull request");
    (issue.milestone_id, pull.milestone_id)
}

async fn new_milestone(fixture: &Fixture, title: &str) -> i64 {
    let now = chrono::Utc::now();
    rg_db::ops::milestone_ops::create(
        &fixture.db,
        rg_db::entities::milestone::ActiveModel {
            repo_id: Set(fixture.repo_id),
            title: Set(title.to_string()),
            state: Set("open".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create a milestone")
    .id
}

/// Deleting a milestone takes its issues and pull requests out of it, and
/// those of another keep theirs (card_b4d057ac5a87).
#[tokio::test]
async fn a_deleted_milestone_is_named_by_nothing_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let gone = new_milestone(&fixture, "1.0").await;
    let kept = new_milestone(&fixture, "2.0").await;
    let left = planned_work(&fixture, 1, gone).await;
    let untouched = planned_work(&fixture, 3, kept).await;

    assert!(rg_db::ops::milestone_ops::delete_by_id(db, gone)
        .await
        .expect("delete the milestone"));

    assert_eq!(milestones_of(db, left).await, (None, None));
    assert_eq!(milestones_of(db, untouched).await, (Some(kept), Some(kept)));
    assert!(
        !rg_db::ops::milestone_ops::delete_by_id(db, gone)
            .await
            .expect("delete it again"),
        "a milestone was deleted twice"
    );
}

/// What earlier releases left behind goes with the upgrade: an issue and a
/// pull request that name a milestone deleted long ago.
#[tokio::test]
async fn the_upgrade_forgets_milestones_that_are_gone_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let kept = new_milestone(&fixture, "2.0").await;
    let gone = new_milestone(&fixture, "1.0").await;
    let left = planned_work(&fixture, 1, gone).await;
    let untouched = planned_work(&fixture, 3, kept).await;
    // As those releases deleted one.
    rg_db::entities::milestone::Entity::delete_by_id(gone)
        .exec(db)
        .await
        .expect("delete the row alone");
    assert_eq!(milestones_of(db, left).await, (Some(gone), Some(gone)));

    for _ in 0..2 {
        upgrade_again(db, "m20261226_000021_milestones_that_are_gone").await;
        assert_eq!(milestones_of(db, left).await, (None, None));
        assert_eq!(milestones_of(db, untouched).await, (Some(kept), Some(kept)));
    }
}

/// Whoever is putting an issue into a milestone holds it, and a delete that
/// comes meanwhile waits and then clears that issue as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_milestone_is_not_deleted_past_an_issue_on_its_way_in_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let milestone = new_milestone(&fixture, "1.0").await;
    let work = planned_work(&fixture, 1, milestone).await;
    rg_db::entities::issue::Entity::update_many()
        .col_expr(
            rg_db::entities::issue::Column::MilestoneId,
            rg_db::sea_orm::sea_query::Expr::value(Option::<i64>::None),
        )
        .filter(rg_db::entities::issue::Column::Id.eq(work.0))
        .exec(db)
        .await
        .expect("take the issue out");

    let writer = db.begin().await.expect("begin");
    assert!(rg_db::ops::milestone_ops::hold(&writer, milestone)
        .await
        .expect("hold the milestone"));
    let delete = {
        let db = db.clone();
        tokio::spawn(async move { rg_db::ops::milestone_ops::delete_by_id(&db, milestone).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!delete.is_finished(), "the delete went past the issue");
    rg_db::entities::issue::Entity::update_many()
        .col_expr(
            rg_db::entities::issue::Column::MilestoneId,
            rg_db::sea_orm::sea_query::Expr::value(milestone),
        )
        .filter(rg_db::entities::issue::Column::Id.eq(work.0))
        .exec(&writer)
        .await
        .expect("put the issue in");
    writer.commit().await.expect("commit");

    assert!(delete.await.expect("join").expect("delete the milestone"));
    assert_eq!(milestones_of(db, work).await, (None, None));

    let late = db.begin().await.expect("begin");
    assert!(!rg_db::ops::milestone_ops::hold(&late, milestone)
        .await
        .expect("look for the milestone"));
    late.rollback().await.expect("roll back");
}

/// Change the name of an account that was read, after somebody else did.
async fn rename_after_somebody_else(db: &DatabaseConnection, user_id: i64) -> anyhow::Result<()> {
    let read = Statement::from_string(
        db.get_database_backend(),
        format!("SELECT display_name FROM users WHERE id = {user_id}"),
    );
    let rename =
        |name: &str| format!("UPDATE users SET display_name = '{name}' WHERE id = {user_id}");
    let transaction = db.begin().await?;
    transaction.query_one_raw(read).await?;
    db.execute_unprepared(&rename(&uuid::Uuid::new_v4().simple().to_string()))
        .await?;
    transaction.execute_unprepared(&rename("second")).await?;
    transaction.commit().await?;
    Ok(())
}

/// MariaDB 11.8 refuses to write a row that has changed since the transaction
/// read (1020), where MySQL and PostgreSQL carry on. Most transactions are
/// written for the latter: two jobs that wrote their logs at one time were
/// enough to lose one (card_f29a1809b232).
#[tokio::test]
async fn a_row_changed_since_it_was_read_is_written_on_every_server() {
    let fixture = fixture().await;
    // SQLite has one writer, and refuses a transaction that read before it.
    if fixture.db.get_database_backend() == DatabaseBackend::Sqlite {
        return;
    }
    rename_after_somebody_else(&fixture.db, fixture.user_id)
        .await
        .expect("write a row somebody else has written since");
}

/// A server that does refuse it has rolled the transaction back, as it does for
/// a deadlock, and says so by number alone: its SQLSTATE is `HY000`
/// (card_0dd56e4d1cc3).
#[tokio::test]
async fn a_transaction_the_server_rolled_back_is_begun_again() {
    let fixture = fixture().await;
    let db = &fixture.db;
    if db.get_database_backend() != DatabaseBackend::MySql {
        return;
    }
    // Both connections of the pool, so whichever begins has it.
    let first = db.begin().await.expect("take a connection");
    let second = db.begin().await.expect("take the other connection");
    let on = "SET SESSION innodb_snapshot_isolation = ON";
    let known = first.execute_unprepared(on).await.is_ok();
    assert_eq!(second.execute_unprepared(on).await.is_ok(), known);
    first.rollback().await.expect("give the connection back");
    second.rollback().await.expect("give the connection back");
    if !known {
        return; // MySQL has no such setting.
    }

    let attempts = std::sync::atomic::AtomicUsize::new(0);
    rg_db::contention::retry_transaction("rename an account", || async {
        if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            return rename_after_somebody_else(db, fixture.user_id).await;
        }
        Ok(())
    })
    .await
    .expect("begin the refused transaction again");
    assert_eq!(attempts.into_inner(), 2, "the server refused nothing");
}

/// A wait for a lock that ran out is not begun again: MySQL lets it last 50
/// seconds, and each new try as long. MySQL also leaves the transaction open and
/// what it did before in it, which must not be kept, nor go to whoever takes the
/// connection next.
#[tokio::test]
async fn a_wait_for_a_lock_that_ran_out_is_not_begun_again() {
    let fixture = fixture().await;
    let (db, user_id, repo_id) = (&fixture.db, fixture.user_id, fixture.repo_id);
    let limit = match db.get_database_backend() {
        DatabaseBackend::Sqlite => return, // It has no locks of rows.
        DatabaseBackend::MySql => "SET SESSION innodb_lock_wait_timeout = 1",
        DatabaseBackend::Postgres => "SET SESSION lock_timeout = '1s'",
        _ => unreachable!("no other database is supported"),
    };
    let rename =
        |name: &str| format!("UPDATE users SET display_name = '{name}' WHERE id = {user_id}");
    let describe =
        |text: &str| format!("UPDATE repositories SET description = '{text}' WHERE id = {repo_id}");
    let name = |row: Option<rg_db::sea_orm::QueryResult>| {
        row.expect("the account is there")
            .try_get_by_index::<Option<String>>(0)
            .expect("a name")
    };
    let read = Statement::from_string(
        db.get_database_backend(),
        format!("SELECT display_name FROM users WHERE id = {user_id}"),
    );

    let holder = db.begin().await.expect("begin to hold the row");
    holder
        .execute_unprepared(&describe("held"))
        .await
        .expect("hold the row");
    // The other connection of the pool, the only one left.
    db.execute_unprepared(limit)
        .await
        .expect("limit the wait for a lock");

    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let error = rg_db::contention::retry_transaction("describe a repository", || async {
        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let transaction = db.begin().await?;
        transaction.execute_unprepared(&rename("half")).await?;
        transaction.execute_unprepared(&describe("late")).await?;
        transaction.commit().await?;
        Ok(())
    })
    .await
    .expect_err("the row is held");
    assert_eq!(attempts.into_inner(), 1, "{error:#}");
    let error = error.downcast_ref::<DbErr>().expect("the server's answer");
    assert!(rg_db::is_contention(error), "{error}");
    assert!(!rg_db::is_retryable_transaction_error(error), "{error}");

    let kept = name(
        db.query_one_raw(read.clone())
            .await
            .expect("read the account"),
    );
    assert_eq!(kept.as_deref(), Some("Dialects"), "half of it was kept");
    // Seen from the other connection only if no transaction was left open here.
    db.execute_unprepared(&rename("after"))
        .await
        .expect("use the connection again");
    holder.rollback().await.expect("let the row go");
    let one = db.begin().await.expect("take a connection");
    for row in [
        one.query_one_raw(read.clone()).await,
        db.query_one_raw(read).await,
    ] {
        let kept = name(row.expect("read the account"));
        assert_eq!(
            kept.as_deref(),
            Some("after"),
            "a transaction was left open"
        );
    }
    one.rollback().await.expect("give the connection back");
}

/// The setting that makes MariaDB behave like MySQL is made on every connection
/// of a pool. The account of a test may do nothing but use its database.
#[tokio::test]
async fn every_connection_writes_what_has_changed() {
    let fixture = fixture().await;
    if fixture.db.get_database_backend() != DatabaseBackend::MySql {
        return;
    }
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("a server");
    let pool = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 3)
        .await
        .expect("connect with three connections");
    let setting = Statement::from_string(
        DatabaseBackend::MySql,
        "SHOW SESSION VARIABLES LIKE 'innodb_snapshot_isolation'",
    );
    let mut connections = Vec::new();
    for _ in 0..3 {
        connections.push(pool.begin().await.expect("take a connection"));
    }
    for connection in &connections {
        let row = connection
            .query_one_raw(setting.clone())
            .await
            .expect("ask for the setting");
        // MySQL has none.
        if let Some(row) = row {
            assert_eq!(row.try_get_by_index::<String>(1).unwrap(), "OFF");
        }
    }
    drop(connections);
    pool.close().await.expect("close the pool");
}

/// MariaDB makes a `NULL` of a date outside the range of its `TIMESTAMP` when it
/// is sent as one, and nothing is later than that (card_70f43ddf1617).
#[tokio::test]
async fn a_window_of_far_dates_finds_what_happened_in_it() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let name = format!("window{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    login_log_ops::log_attempt(db, None, &name, "local", None, None, true, None)
        .await
        .expect("record a sign-in");
    let entry = audit_log::ActiveModel {
        action: Set(name.clone()),
        resource_type: Set(Some("window".to_string())),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    audit_log_ops::insert(db, entry)
        .await
        .expect("record an action");

    let date = |text: &str| Some(text.parse::<chrono::DateTime<chrono::Utc>>().unwrap());
    let mut wrong = Vec::new();
    for (from, to, expected) in [
        (date("1000-01-01T00:00:00Z"), None, 1),
        (None, date("9999-12-31T23:59:59.9999999Z"), 1),
        (date("9999-01-01T00:00:00Z"), None, 0),
        (None, date("1960-01-01T00:00:00Z"), 0),
    ] {
        let (_, sign_ins) =
            login_log_ops::list_paginated(db, 0, 10, Some(&name), None, None, from, to)
                .await
                .expect("list the sign-ins");
        let (_, actions) =
            audit_log_ops::list_paginated(db, 0, 10, None, Some(&name), None, from, to)
                .await
                .expect("list the actions");
        if (sign_ins, actions) != (expected, expected) {
            wrong.push(format!(
                "{from:?} to {to:?}: {sign_ins} sign-ins and {actions} actions, not {expected}"
            ));
        }
    }

    // The bounds belong to the window: it is as long as the moment one of them
    // happened at, in the digits the list shows it in.
    let (sign_ins, _) =
        login_log_ops::list_paginated(db, 0, 1, Some(&name), None, None, None, None)
            .await
            .expect("list the sign-in");
    let (actions, _) = audit_log_ops::list_paginated(db, 0, 1, None, Some(&name), None, None, None)
        .await
        .expect("list the action");
    let at = Some(sign_ins[0].created_at);
    let (_, sign_ins) = login_log_ops::list_paginated(db, 0, 1, Some(&name), None, None, at, at)
        .await
        .expect("list the sign-ins of a moment");
    let at = Some(actions[0].created_at);
    let (_, actions) = audit_log_ops::list_paginated(db, 0, 1, None, Some(&name), None, at, at)
        .await
        .expect("list the actions of a moment");
    if (sign_ins, actions) != (1, 1) {
        wrong.push(format!(
            "a window of one moment: {sign_ins} sign-ins and {actions} actions, not 1"
        ));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The query the documentation gives for what has no limit runs on every
/// database, and shows a token without one (card_70f43ddf1617).
#[tokio::test]
async fn the_documented_query_lists_what_has_no_limit() {
    let (_, section) = include_str!("../../../../docs/cli.md")
        .split_once("### Limits MariaDB lost")
        .expect("the section");
    let (_, query) = section.split_once("```sql\n").expect("the query");
    let (query, _) = query.split_once("```").expect("the end of the query");

    let fixture = fixture().await;
    let db = &fixture.db;
    let far = "2040-01-01T00:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    let now = chrono::Utc::now();
    let repository = rg_db::ops::repo_ops::find_by_id(db, fixture.repo_id)
        .await
        .expect("look the repository up")
        .expect("the repository")
        .name;
    let (mut expected, mut ids) = (Vec::new(), Vec::new());
    for limit in [None, Some(far)] {
        let token = access_token::ActiveModel {
            user_id: Set(fixture.user_id),
            name: Set("deploy".to_string()),
            token_hash: Set(uuid::Uuid::new_v4().simple().to_string()),
            scopes: Set("repo".to_string()),
            expires_at: Set(limit.map(Into::into)),
            created_at: Set(now),
            repo_restricted: Set(false),
            deny_protected_merge: Set(false),
            allow_git: Set(false),
            ..Default::default()
        };
        let token = token.insert(db).await.expect("store a token");
        if limit.is_none() {
            expected.push(["token", "", "deploy", ""].map(str::to_string));
            ids.push(token.id);
        }
        // One that was closed may be the reason that nothing said it was late.
        for (state, seconds) in [("open", 0), ("closed", 1)] {
            let milestone = milestone::ActiveModel {
                repo_id: Set(fixture.repo_id),
                title: Set("release".to_string()),
                state: Set(state.to_string()),
                due_date: Set(limit.map(Into::into)),
                created_at: Set(now + chrono::Duration::seconds(seconds)),
                updated_at: Set(now),
                ..Default::default()
            };
            let milestone = milestone.insert(db).await.expect("store a milestone");
            if limit.is_none() {
                expected.push(["milestone", &repository, "release", state].map(str::to_string));
                ids.push(milestone.id);
            }
        }
    }

    let owner = user_ops::find_by_id(db, fixture.user_id)
        .await
        .expect("look the owner up")
        .expect("the owner")
        .username;
    let rows = db
        .query_all_raw(Statement::from_string(db.get_database_backend(), query))
        .await
        .expect("run the documented query");
    let (listed, listed_ids): (Vec<_>, Vec<i64>) = rows
        .iter()
        .filter(|row| row.try_get::<String>("", "owner").unwrap() == owner)
        .map(|row| {
            let value = |name| row.try_get::<String>("", name).unwrap();
            assert!(row
                .try_get::<chrono::DateTime<chrono::Utc>>("", "created_at")
                .is_ok());
            let words = ["kind", "repository", "name", "state"].map(value);
            (words, row.try_get::<i64>("", "id").unwrap())
        })
        .unzip();
    assert_eq!(listed, expected);
    assert_eq!(listed_ids, ids);
}

/// card_4daf63cdfe5d: a pass may be hours about one mirror, and the queue leaves
/// out the one it is at.
#[tokio::test]
async fn a_mirror_that_a_pass_is_at_is_not_due_on_every_backend() {
    let Fixture {
        db, repo_id, _dir, ..
    } = fixture().await;
    let now = chrono::Utc::now();
    let pulled = mirror_ops::create(
        &db,
        mirror::ActiveModel {
            repo_id: Set(repo_id),
            url: Set("https://upstream.example.invalid/a.git".to_owned()),
            sync_interval_seconds: Set(3600),
            next_sync_at: Set(Some((now - chrono::Duration::hours(1)).into())),
            status: Set(mirror::STATUS_ACTIVE.to_owned()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create a pull mirror");
    let pushed = push_mirror_ops::create(
        &db,
        push_mirror::ActiveModel {
            repo_id: Set(repo_id),
            url: Set("https://target.example.invalid/a.git".to_owned()),
            sync_on_commit: Set(true),
            sync_interval_seconds: Set(3600),
            force: Set(false),
            enabled: Set(true),
            next_sync_at: Set(Some((now - chrono::Duration::hours(1)).into())),
            pending_revision: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create a push mirror");
    // Other tests have mirrors in a server database too.
    let due = || async {
        let pulls = mirror_ops::list_due_sync(&db, 100_000).await.expect("list");
        let pushes = push_mirror_ops::list_due(&db, 100_000).await.expect("list");
        let listed = (
            pulls.iter().any(|mirror| mirror.id == pulled.id),
            pushes.iter().any(|mirror| mirror.id == pushed.id),
        );
        let still = (
            mirror_ops::still_due(&db, pulled.id).await.expect("ask"),
            push_mirror_ops::still_due(&db, pushed.id)
                .await
                .expect("ask"),
        );
        assert_eq!(listed, (still.0.is_some(), still.1.is_some()));
        listed
    };
    assert_eq!(due().await, (true, true));

    let stale_before = chrono::Utc::now() - mirror_ops::SYNC_LEASE_STALE_AFTER;
    mirror_ops::bid_for_sync_lease(&db, repo_id, "a-pass", stale_before)
        .await
        .expect("bid");
    assert!(push_mirror_ops::acquire_lease(&db, pushed.id, "a-pass")
        .await
        .expect("take the lease"));
    assert_eq!(due().await, (false, false));

    // card_6fe91b46afe4: seven hours later nobody has heard of the passes, until
    // they say that they go on. Another pass cannot say it for them.
    let taken = now - chrono::Duration::hours(7);
    mirror_sync_lease::Entity::update_many()
        .col_expr(mirror_sync_lease::Column::Since, Expr::value(taken))
        .filter(mirror_sync_lease::Column::RepoId.eq(repo_id))
        .exec(&db)
        .await
        .expect("age the lease of the pull mirror");
    push_mirror::Entity::update_many()
        .col_expr(push_mirror::Column::LeaseAcquiredAt, Expr::value(taken))
        .filter(push_mirror::Column::Id.eq(pushed.id))
        .exec(&db)
        .await
        .expect("age the lease of the push mirror");
    assert_eq!(due().await, (true, true));
    for (token, holds) in [("another-pass", false), ("a-pass", true)] {
        let renewed = (
            mirror_ops::renew_sync_lease(&db, repo_id, token)
                .await
                .expect("renew"),
            push_mirror_ops::renew_lease(&db, pushed.id, token)
                .await
                .expect("renew"),
        );
        assert_eq!(renewed, (holds, holds), "{token}");
        assert_eq!(due().await, (!holds, !holds), "{token}");
    }

    assert!(mirror_ops::release_sync_lease(&db, repo_id, "a-pass")
        .await
        .expect("release"));
    assert!(push_mirror_ops::release_lease(&db, pushed.id, "a-pass")
        .await
        .expect("release"));
    assert_eq!(due().await, (true, true));
}

/// card_77dbcc2f4a5c: a job left to stop holds its group for as long as a server has
/// listened, by the times this server database keeps.
#[tokio::test]
async fn a_hold_keeps_what_was_left_of_it_on_every_backend() {
    use rg_db::entities::{pipeline_job, runner_job_stop};
    use rg_db::ops::pipeline_concurrency_ops::{forget_overdue_stops, keep_holds, waits_for};

    let fixture = fixture().await;
    let db = &fixture.db;
    let in_the_group = || async {
        let new = pipeline_ops::NewPipeline {
            repo_id: fixture.repo_id,
            commit_sha: "1111111111111111111111111111111111111111",
            ref_name: "refs/heads/main",
            trigger_type: "push",
            triggered_by: None,
            concurrency_group: Some("deploy"),
            dispatch_inputs: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        };
        pipeline_ops::create_pipeline_row(db, new)
            .await
            .expect("create a pipeline")
    };
    let (canceled, next) = (in_the_group().await, in_the_group().await);
    let stage = pipeline_ops::create_stage(db, canceled.id, "deploy", 0)
        .await
        .expect("create a stage");
    let job = pipeline_ops::create_job(
        db, stage.id, "deploy", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("create a job");
    let (runner, _) =
        runner_ops::register_runner(db, None, fixture.repo_id, "holds", "[]", None, None, None)
            .await
            .expect("register a runner");
    pipeline_job::Entity::update_many()
        .col_expr(pipeline_job::Column::Status, Expr::value("running"))
        .col_expr(pipeline_job::Column::RunnerId, Expr::value(runner.id))
        .filter(pipeline_job::Column::Id.eq(job.id))
        .exec(db)
        .await
        .expect("begin the job");
    assert!(pipeline_ops::cancel_pipeline_chain(db, canceled.id)
        .await
        .expect("cancel"));

    let hold = || async {
        runner_job_stop::Entity::find_by_id(job.id)
            .one(db)
            .await
            .expect("read the hold")
    };
    let set = |held_until: i64, heard_at: Option<i64>| async move {
        let at = |seconds| chrono::Utc::now() + chrono::Duration::seconds(seconds);
        runner_job_stop::Entity::update_many()
            .col_expr(
                runner_job_stop::Column::HeldUntil,
                Expr::value(at(held_until)),
            )
            .col_expr(
                runner_job_stop::Column::HeardAt,
                Expr::value(heard_at.map(at)),
            )
            .filter(runner_job_stop::Column::JobId.eq(job.id))
            .exec(db)
            .await
            .expect("age the hold");
    };
    // What it was, whether it holds and is there, and the time it has once a server
    // listens again.
    for (held_until, heard_at, holds, left) in [
        (120, Some(0), true, 120),
        (-8 * 60, Some(-10 * 60), true, 120),
        (3600 + 120, Some(3600), true, 120),
        (120, None, true, 120),
        (-60, Some(0), false, 0),
        (-11 * 60, Some(-10 * 60), false, 0),
        (-60, None, false, 0),
    ] {
        let case = format!("until {held_until}, heard {heard_at:?}");
        set(held_until, heard_at).await;
        let holder = || async {
            let waiting = waits_for(db, std::slice::from_ref(&next)).await;
            waiting
                .expect("ask who holds the group")
                .contains_key(&next.id)
        };
        assert_eq!(holder().await, holds, "{case}");
        for _ in 0..2 {
            keep_holds(db).await.expect("listen");
            assert_eq!(holder().await, holds, "{case}");
        }
        if holds {
            forget_overdue_stops(db).await.expect("forget");
            let hold = hold().await.unwrap_or_else(|| panic!("{case}: it is gone"));
            let now = (hold.held_until - chrono::Utc::now()).num_seconds();
            assert!((left - 15..=left + 1).contains(&now), "{case}: {now}");
        }
    }
    forget_overdue_stops(db).await.expect("forget");
    assert!(hold().await.is_none(), "it is over");

    // It ran out while a server listened, and none does for a while after that.
    let now = chrono::Utc::now();
    let ran_out = runner_job_stop::ActiveModel {
        job_id: Set(job.id),
        pipeline_id: Set(canceled.id),
        repo_id: Set(fixture.repo_id),
        concurrency_key: Set("deploy".to_string()),
        held_until: Set(now - chrono::Duration::seconds(5)),
        heard_at: Set(Some(now - chrono::Duration::seconds(10))),
    };
    runner_job_stop::Entity::insert(ran_out)
        .exec_without_returning(db)
        .await
        .expect("hold the group");
    for _ in 0..4 {
        keep_holds(db).await.expect("listen");
        let waiting = waits_for(db, std::slice::from_ref(&next)).await;
        assert!(waiting.expect("ask who holds the group").is_empty());
        let row = hold().await.expect("the sweep removes it, and nobody else");
        let earlier = |at: chrono::DateTime<chrono::Utc>| at - chrono::Duration::seconds(40);
        runner_job_stop::Entity::update_many()
            .col_expr(
                runner_job_stop::Column::HeldUntil,
                Expr::value(earlier(row.held_until)),
            )
            .col_expr(
                runner_job_stop::Column::HeardAt,
                Expr::value(row.heard_at.map(earlier)),
            )
            .filter(runner_job_stop::Column::JobId.eq(job.id))
            .exec(db)
            .await
            .expect("age the hold");
    }
    forget_overdue_stops(db).await.expect("forget");
    assert!(hold().await.is_none(), "it is over, and stays so");
}

/// card_4b94e789b9f4: an archive that a row names is never cleared away.
#[tokio::test]
async fn the_files_of_a_jobs_artifacts_are_listed_on_every_backend() {
    let Fixture {
        db, repo_id, _dir, ..
    } = fixture().await;
    let pipeline =
        pipeline_ops::create_pipeline(&db, repo_id, "abc", "refs/heads/main", "push", None)
            .await
            .expect("create a pipeline");
    let stage = pipeline_ops::create_stage(&db, pipeline.id, "build", 0)
        .await
        .expect("create a stage");
    let mut jobs = Vec::new();
    for name in ["first", "second"] {
        let job = pipeline_ops::create_job(
            &db, stage.id, name, "true", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create a job");
        jobs.push(job.id);
    }
    let created = [(jobs[0], "a.tar"), (jobs[0], "b.zip"), (jobs[1], "c.tar")];
    for (job, file) in created {
        artifact_ops::create_artifact(&db, job, file, file, 1, None, None)
            .await
            .expect("create an artifact");
    }

    for (job, expected) in [(jobs[0], vec!["a.tar", "b.zip"]), (jobs[1], vec!["c.tar"])] {
        let mut files = artifact_ops::list_file_paths(&db, job).await.expect("list");
        files.sort();
        assert_eq!(files, expected);
    }
}

/// An issue and a pull request, each with a comment on it.
async fn two_comments(db: &DatabaseConnection, repo_id: i64, author: i64, number: i64) -> [i64; 4] {
    let now = chrono::Utc::now();
    let issue = issue::ActiveModel {
        repo_id: Set(repo_id),
        number: Set(number),
        title: Set("Reactions".to_string()),
        state: Set("open".to_string()),
        author_id: Set(author),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("create an issue");
    let comment = issue_comment::ActiveModel {
        issue_id: Set(issue.id),
        author_id: Set(author),
        body: Set("words".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("comment on the issue");
    let pull = pull_request::ActiveModel {
        repo_id: Set(repo_id),
        number: Set(number),
        title: Set("Reactions".to_string()),
        state: Set("open".to_string()),
        is_draft: Set(false),
        auto_merge_enabled: Set(false),
        author_id: Set(author),
        head_branch: Set("feature".to_string()),
        base_branch: Set("main".to_string()),
        head_is_external: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("create a pull request");
    let review = pr_review::ActiveModel {
        pr_id: Set(pull.id),
        repo_id: Set(repo_id),
        reviewer_id: Set(author),
        action: Set("comment".to_string()),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("review the pull request");
    let remark = review_comment::ActiveModel {
        review_id: Set(review.id),
        pr_id: Set(pull.id),
        author_id: Set(author),
        path: Set("a.rs".to_string()),
        body: Set("words".to_string()),
        commit_named: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("comment on the pull request");
    [issue.id, comment.id, pull.id, remark.id]
}

async fn react(
    db: &DatabaseConnection,
    kind: CommentKind,
    comment: i64,
    user: i64,
    content: &str,
) -> Added {
    comment_reaction_ops::add(db, kind, comment, user, content)
        .await
        .expect("react to a comment")
}

/// card_17593f7f902c: a person has each reaction to a comment once, however
/// often and however simultaneously they ask for it, and the summary of a page
/// counts everybody, names the first ten and finds the reader's own.
#[tokio::test]
async fn reactions_are_given_once_and_summed_up_on_every_backend() {
    let Fixture {
        db,
        user_id,
        repo_id,
        _dir,
    } = fixture().await;
    let [_, comment, _, remark] = two_comments(&db, repo_id, user_id, 1).await;
    let [_, silent_comment, _, silent_remark] = two_comments(&db, repo_id, user_id, 2).await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let mut people = Vec::new();
    for n in 0..12 {
        let name = format!("reacts{}{n}", &suffix[..8]);
        let person =
            user_ops::create_user(&db, &name, &format!("{name}@example.com"), "", "Reacts")
                .await
                .expect("create an account");
        people.push((person.id, name));
    }

    // The one without reactions is of the same kind. The number of another kind is
    // that of a comment some other test may have written, and reacted to.
    for (kind, id, silent) in [
        (CommentKind::Issue, comment, silent_comment),
        (CommentKind::Review, remark, silent_remark),
    ] {
        let person = people[0].0;
        let at_once: Vec<_> = (0..8)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move { react(&db, kind, id, person, "eyes").await })
            })
            .collect();
        let mut ids = std::collections::HashSet::new();
        let mut new = 0;
        for answer in at_once {
            match answer.await.expect("one of the simultaneous reactions") {
                Added::New(reaction) => {
                    new += 1;
                    ids.insert(reaction.id);
                }
                Added::Before(reaction) => {
                    ids.insert(reaction.id);
                }
                Added::NothingToReactTo => panic!("the comment is there"),
            }
        }
        assert_eq!((new, ids.len()), (1, 1), "{kind:?}");
        for (person, _) in &people[1..] {
            assert!(matches!(
                react(&db, kind, id, *person, "eyes").await,
                Added::New(_)
            ));
        }
        // No two of the names are the same to the database.
        for content in ["+1", "-1", "laugh", "hooray", "confused", "heart", "rocket"] {
            assert!(
                matches!(react(&db, kind, id, user_id, content).await, Added::New(_)),
                "{content}"
            );
        }

        let (last, _) = people[11];
        let own = comment_reaction_ops::list(&db, kind, id, Some("eyes"), (11, 5))
            .await
            .expect("the last page");
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].user_id, last);
        for (reader, own_id) in [
            (Some(last), Some(own[0].id)),
            (Some(user_id), None),
            (None, None),
        ] {
            let found = comment_reaction_ops::summaries(&db, kind, &[silent, id], reader)
                .await
                .expect("sum up");
            assert_eq!(found.len(), 1, "a comment without reactions: {found:?}");
            let of_comment = &found[&id];
            assert_eq!(of_comment.len(), 8);
            let eyes = of_comment
                .iter()
                .find(|summary| summary.content == "eyes")
                .expect("the eyes");
            assert_eq!((eyes.count, eyes.own_id), (12, own_id), "{reader:?}");
            let first: Vec<_> = people[..10].iter().map(|(_, name)| name.clone()).collect();
            assert_eq!(eyes.users, first);
        }

        assert!(
            !comment_reaction_ops::remove(&db, kind, id, user_id, own[0].id)
                .await
                .expect("ask for somebody else's")
        );
        let other = match kind {
            CommentKind::Issue => CommentKind::Review,
            CommentKind::Review => CommentKind::Issue,
        };
        assert!(
            !comment_reaction_ops::remove(&db, other, id, last, own[0].id)
                .await
                .expect("ask at the other kind of comment")
        );
        assert!(comment_reaction_ops::remove(&db, kind, id, last, own[0].id)
            .await
            .expect("take back one's own"));
        assert!(
            !comment_reaction_ops::remove(&db, kind, id, last, own[0].id)
                .await
                .expect("ask again")
        );
    }
    assert_eq!(
        react(&db, CommentKind::Issue, i64::MAX, user_id, "eyes").await,
        Added::NothingToReactTo
    );
}

/// card_17593f7f902c: a reaction goes with its comment, whatever the comment
/// goes with, and with the account that gave it.
#[tokio::test]
async fn reactions_go_with_what_they_hang_on_on_every_backend() {
    let Fixture {
        db,
        user_id,
        repo_id,
        _dir,
    } = fixture().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("leaves{}", &suffix[..10]);
    let leaves = user_ops::create_user(&db, &name, &format!("{name}@example.com"), "", "Leaves")
        .await
        .expect("create an account")
        .id;
    let left = |user: i64| {
        let db = db.clone();
        async move {
            comment_reaction::Entity::find()
                .filter(comment_reaction::Column::UserId.eq(user))
                .all(&db)
                .await
                .expect("read the reactions")
                .len()
        }
    };

    let mut threads = Vec::new();
    for number in 1..=4 {
        let thread = two_comments(&db, repo_id, user_id, number).await;
        for who in [user_id, leaves] {
            react(&db, CommentKind::Issue, thread[1], who, "heart").await;
            react(&db, CommentKind::Review, thread[3], who, "heart").await;
        }
        threads.push(thread);
    }
    assert_eq!((left(user_id).await, left(leaves).await), (8, 8));

    let [_, comment, _, remark] = threads[0];
    issue_comment_ops::delete_with_attachments(&db, comment)
        .await
        .expect("delete the comment");
    assert_eq!(left(user_id).await, 7);
    review_comment_ops::delete_with_attachments(&db, remark)
        .await
        .expect("delete the review comment");
    assert_eq!(left(user_id).await, 6);

    let [issue, _, pull, _] = threads[1];
    issue_ops::delete_with_attachments(&db, None, repo_id, issue)
        .await
        .expect("delete the issue");
    assert_eq!(left(user_id).await, 5);
    pull_request_ops::delete_with_dependents(&db, None, repo_id, pull)
        .await
        .expect("delete the pull request");
    assert_eq!((left(user_id).await, left(leaves).await), (4, 4));

    assert!(user_ops::delete_by_id(&db, leaves)
        .await
        .expect("delete the account"));
    assert_eq!((left(user_id).await, left(leaves).await), (4, 0));
}

/// card_ff84ff3e3a40: an account takes the rows of its repositories along, and the
/// issues and pull requests in them go in portions after it. Whoever goes on with it
/// needs to know no more than the name the deletion left. The deleted repository of an
/// account that stays keeps everything.
#[tokio::test]
async fn what_the_repositories_of_a_deleted_account_left_goes_in_portions_on_every_backend() {
    use rg_db::ops::{repo_ops, repository_purge_ops};
    use rg_db::sea_orm::PaginatorTrait;

    let theirs = fixture().await;
    let db = &theirs.db;
    let (stays, kept) = fixture_beside(&theirs).await;
    let mut threads = Vec::new();
    for (author, repo_id, comments) in [(theirs.user_id, theirs.repo_id, 5), (stays, kept, 1)] {
        let mut rows = Vec::new();
        for number in 1..=3 {
            rows.push(two_comments(db, repo_id, author, number).await);
        }
        let now = chrono::Utc::now();
        for _ in 1..comments {
            issue_comment::ActiveModel {
                issue_id: Set(rows[0][0]),
                author_id: Set(author),
                body: Set("words".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("comment on the issue again");
        }
        // Somebody else is told of it, and that row does not go with the account.
        notification::ActiveModel {
            user_id: Set(stays),
            event_type: Set("issue".to_string()),
            title: Set("Reactions".to_string()),
            repo_id: Set(Some(repo_id)),
            is_read: Set(false),
            created_at: Set(now),
            subject_type: Set(Some("issue".to_string())),
            subject_id: Set(Some(rows[0][0])),
            email_pending: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("notify the other account");
        repo_ops::soft_delete_unless_mirror_syncing(db, repo_id, now)
            .await
            .expect("delete the repository");
        threads.push(rows);
    }
    let left = |of: usize| {
        let db = theirs.db.clone();
        let rows = threads[of].clone();
        let repo_id = [theirs.repo_id, kept][of];
        async move {
            let [issues, _, pulls, remarks] =
                [0, 1, 2, 3].map(|kind| rows.iter().map(|row| row[kind]).collect::<Vec<_>>());
            [
                issue_comment::Entity::find()
                    .filter(issue_comment::Column::IssueId.is_in(issues.clone()))
                    .count(&db)
                    .await,
                issue::Entity::find()
                    .filter(issue::Column::Id.is_in(issues))
                    .count(&db)
                    .await,
                review_comment::Entity::find()
                    .filter(review_comment::Column::Id.is_in(remarks))
                    .count(&db)
                    .await,
                pr_review::Entity::find()
                    .filter(pr_review::Column::PrId.is_in(pulls.clone()))
                    .count(&db)
                    .await,
                pull_request::Entity::find()
                    .filter(pull_request::Column::Id.is_in(pulls))
                    .count(&db)
                    .await,
                notification::Entity::find()
                    .filter(notification::Column::RepoId.eq(repo_id))
                    .count(&db)
                    .await,
            ]
            .map(|count| count.expect("count what is left"))
        }
    };

    assert!(user_ops::delete_by_id(&theirs.db, theirs.user_id)
        .await
        .expect("delete the account"));
    assert!(repo_ops::find_by_id(&theirs.db, theirs.repo_id)
        .await
        .expect("read the repository")
        .is_none());
    assert_eq!(left(0).await, [7, 3, 3, 3, 3, 1], "nothing has gone yet");

    // Two at a time, and each portion is there before the next one is asked for.
    let mut seen = Vec::new();
    for kind in repository_purge_ops::EVERYTHING {
        while repository_purge_ops::delete_portion(&theirs.db, theirs.repo_id, kind, 2)
            .await
            .expect("delete a portion")
        {
            assert!(repository_purge_ops::pending(&theirs.db)
                .await
                .expect("list what is to be done")
                .contains(&theirs.repo_id));
            seen.push(left(0).await);
            assert!(seen.len() < 20, "it does not come to an end: {seen:?}");
        }
    }
    assert_eq!(
        seen,
        [
            [5, 3, 3, 3, 3, 1],
            [3, 3, 3, 3, 3, 1],
            [1, 3, 3, 3, 3, 1],
            [0, 3, 3, 3, 3, 1],
            [0, 1, 3, 3, 3, 1],
            [0, 0, 3, 3, 3, 1],
            [0, 0, 1, 3, 3, 1],
            [0, 0, 0, 3, 3, 1],
            [0, 0, 0, 1, 1, 1],
            [0, 0, 0, 0, 0, 1],
            [0, 0, 0, 0, 0, 0],
        ]
    );
    repository_purge_ops::finish(&theirs.db, theirs.repo_id)
        .await
        .expect("finish");
    let pending = repository_purge_ops::pending(&theirs.db)
        .await
        .expect("list what is to be done");
    assert!(!pending.contains(&theirs.repo_id) && !pending.contains(&kept));
    // Three of its own comments, and nothing of it has gone.
    assert_eq!(left(1).await, [3, 3, 3, 3, 3, 1]);
}

/// Another account in the same database, with a repository of its own.
async fn fixture_beside(theirs: &Fixture) -> (i64, i64) {
    use rg_db::ops::repo_ops;

    let db = &theirs.db;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("stays{}", &suffix[..10]);
    let stays = user_ops::create_user(db, &name, &format!("{name}@example.com"), "", "Stays")
        .await
        .expect("create the account that stays")
        .id;
    let created_at = chrono::Utc::now();
    let repo = repo_ops::create(
        db,
        repository::ActiveModel {
            owner_id: Set(stays),
            name: Set(name),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            stars_count: Set(0),
            forks_count: Set(0),
            created_at: Set(created_at),
            updated_at: Set(created_at),
            ..Default::default()
        },
    )
    .await
    .expect("create the repository of the account that stays")
    .id;
    (stays, repo)
}

/// Two rows of everything that belongs to `repo_id` without a foreign key to it, as
/// the table, the column that tells the row, and its value.
async fn what_no_key_ties_to(
    db: &DatabaseConnection,
    repo_id: i64,
    owner: i64,
) -> Vec<(&'static str, &'static str, i64)> {
    use rg_db::entities::{
        artifact, job_log_chunk, oci_blob, oci_manifest, oci_repository, oci_tag, oci_upload,
        package, package_file, package_registry, package_version, pipeline, pipeline_job,
        pipeline_stage, wiki_revision,
    };
    let now = chrono::Utc::now();
    let text = |words: &str| Set(words.to_string());
    let mut rows = Vec::new();
    macro_rules! insert {
        ($table:ident { $($field:ident: $value:expr),* $(,)? }) => {{
            let row = $table::ActiveModel { $($field: $value,)* ..Default::default() }
                .insert(db)
                .await
                .unwrap_or_else(|error| panic!("write to {}: {error}", stringify!($table)));
            let table = rg_db::sea_orm::EntityName::table_name(&$table::Entity).to_string();
            rows.push((&*table.leak(), "id", row.id));
            row.id
        }};
    }
    for n in 0..2 {
        insert!(milestone {
            repo_id: Set(repo_id),
            title: Set(format!("m{n}")),
            state: text("open"),
            created_at: Set(now),
            updated_at: Set(now),
        });
        let page = insert!(wiki_page {
            repo_id: Set(repo_id),
            title: Set(format!("p{n}")),
            content: text("words"),
            edit_version: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
        });
        insert!(protected_branch {
            repo_id: Set(repo_id),
            branch_name: Set(format!("b{n}")),
            require_pr: Set(false),
            require_status_check: Set(false),
            require_approval: Set(false),
            allow_force_push: Set(false),
            require_signed_commits: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
        });
        let pipeline = insert!(pipeline {
            repo_id: Set(repo_id),
            commit_sha: text("abc"),
            ref_name: text("refs/heads/main"),
            status: text("success"),
            trigger_type: text("push"),
            created_at: Set(now.naive_utc()),
        });
        let registry = insert!(package_registry {
            repo_id: Set(repo_id),
            package_type: Set(format!("kind{n}")),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
        });
        let image = insert!(oci_repository {
            repo_id: Set(repo_id),
            namespace: Set(format!("of{repo_id}/image{n}")),
            owner_id: Set(owner),
            is_public: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
        });
        insert!(lfs_object {
            repo_id: Set(repo_id),
            oid: Set(format!("{n:064}")),
            size: Set(1),
            uploaded: Set(true),
            created_at: Set(now),
        });
        for m in 0..2 {
            insert!(wiki_revision {
                wiki_page_id: Set(page),
                content: text("words"),
                version: Set(m),
                created_at: Set(now),
            });
            let stage = insert!(pipeline_stage {
                pipeline_id: Set(pipeline),
                name: Set(format!("s{m}")),
                stage_order: Set(m),
                status: text("success"),
            });
            let job = insert!(pipeline_job {
                stage_id: Set(stage),
                repo_id: Set(Some(repo_id)),
                name: text("build"),
                script: text("true"),
                allow_failure: Set(false),
                when_condition: text("on_success"),
                status: text("success"),
                log_length: Set(0),
                log_kept: Set(0),
                log_kept_bytes: Set(0),
                attempt: Set(1),
                live_log_next: Set(0),
            });
            insert!(artifact {
                job_id: Set(job),
                name: text("a"),
                size: Set(1),
                created_at: Set(now),
                file_path: Set(format!("artifacts/jobs/{job}/a")),
            });
            job_log_chunk::Entity::insert(job_log_chunk::ActiveModel {
                job_id: Set(job),
                start_offset: Set(0),
                end_offset: Set(5),
                content: text("words"),
            })
            .exec_without_returning(db)
            .await
            .expect("write a piece of a log");
            rows.push(("job_log_chunks", "job_id", job));
            let package = insert!(package {
                package_registry_id: Set(registry),
                owner_id: Set(owner),
                name: Set(format!("package{m}")),
                is_public: Set(false),
                download_count: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
            });
            let version = insert!(package_version {
                package_id: Set(package),
                version: text("1.0.0"),
                protocol_variant_key: text(""),
                size: Set(1),
                is_yanked: Set(false),
                download_count: Set(0),
                created_at: Set(now),
            });
            insert!(package_file {
                version_id: Set(version),
                filename: text("f"),
                size: Set(1),
                storage_path: text("packages/f"),
                created_at: Set(now),
            });
            let manifest = insert!(oci_manifest {
                oci_repository_id: Set(image),
                digest: Set(format!("sha256:{m}")),
                media_type: text("m"),
                size: Set(1),
                manifest_json: text("{}"),
                schema_version: Set(2),
                created_at: Set(now),
                updated_at: Set(now),
            });
            insert!(oci_tag {
                oci_repository_id: Set(image),
                tag: Set(format!("t{m}")),
                oci_manifest_id: Set(manifest),
                created_at: Set(now),
                updated_at: Set(now),
            });
            insert!(oci_blob {
                oci_repository_id: Set(image),
                digest: Set(format!("sha256:{m}")),
                media_type: text("m"),
                size: Set(1),
                storage_path: text("oci/b"),
                created_at: Set(now),
            });
            insert!(oci_upload {
                oci_repository_id: Set(image),
                uuid: Set(uuid::Uuid::new_v4().to_string()),
                bytes_uploaded: Set(0),
                upload_path: text("oci/u"),
                created_at: Set(now),
                expires_at: Set(now),
            });
        }
    }
    rows
}

/// card_91da6ffb60ad: with an account goes everything in its repositories that no
/// foreign key takes along. The deleted repository of an account that stays keeps it.
#[tokio::test]
async fn nothing_in_the_repositories_of_a_deleted_account_stays_on_every_backend() {
    use rg_db::ops::repository_purge_ops;

    let theirs = fixture().await;
    let stays = fixture_beside(&theirs).await;
    let mut rows = Vec::new();
    for (owner, repo_id) in [(theirs.user_id, theirs.repo_id), stays] {
        rows.push(what_no_key_ties_to(&theirs.db, repo_id, owner).await);
        rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
            &theirs.db,
            repo_id,
            chrono::Utc::now(),
        )
        .await
        .expect("delete the repository");
    }
    let left = |of: usize| {
        let (db, rows) = (&theirs.db, &rows[of]);
        async move {
            let mut left = Vec::new();
            for row @ (table, column, id) in rows {
                let sql = format!("SELECT {column} FROM {table} WHERE {column} = {id}");
                let found = db
                    .query_one_raw(Statement::from_string(db.get_database_backend(), sql))
                    .await
                    .expect("look for a row");
                if found.is_some() {
                    left.push(*row);
                }
            }
            left
        }
    };

    assert!(user_ops::delete_by_id(&theirs.db, theirs.user_id)
        .await
        .expect("delete the account"));
    let kept_no_longer = rows[0].iter().filter(|row| row.0 == "artifacts").count();
    assert_eq!(kept_no_longer, 4);
    let artifacts = repository_purge_ops::artifacts(&theirs.db, theirs.repo_id, 0, 3)
        .await
        .expect("list the artifacts");
    assert_eq!(artifacts.len(), 3, "no more than it was asked for");
    let after = artifacts[2].0;
    let rest = repository_purge_ops::artifacts(&theirs.db, theirs.repo_id, after, 3)
        .await
        .expect("list the rest of them");
    assert_eq!(rest.len(), 1);
    let ids: Vec<i64> = artifacts.iter().chain(&rest).map(|(id, _)| *id).collect();
    repository_purge_ops::delete_artifacts(&theirs.db, &ids)
        .await
        .expect("delete the artifacts");
    for kind in repository_purge_ops::EVERYTHING {
        while repository_purge_ops::delete_portion(&theirs.db, theirs.repo_id, kind, 3)
            .await
            .expect("delete a portion")
        {}
    }
    assert_eq!(left(0).await, []);
    assert_eq!(left(1).await, rows[1]);
}

/// Held by a test for as long as it has the next numbers named: two that name them at
/// once in one database name the same.
static NEXT_NUMBERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The numbers that the next repositories get, all of them to be purged. More than the
/// tests beside this one can take before it does.
async fn name_the_next_numbers(theirs: &Fixture) -> Vec<i64> {
    use rg_db::entities::repository_purge;

    let (_, last) = fixture_beside(theirs).await;
    let named: Vec<i64> = (last + 1..=last + 30).collect();
    repository_purge::Entity::insert_many(named.iter().map(|repo_id| {
        repository_purge::ActiveModel {
            repo_id: Set(*repo_id),
            created_at: Set(chrono::Utc::now()),
        }
    }))
    .exec_without_returning(&theirs.db)
    .await
    .expect("name the numbers");
    named
}

async fn let_go(db: &DatabaseConnection, named: &[i64]) {
    for repo_id in named {
        rg_db::ops::repository_purge_ops::finish(db, *repo_id)
            .await
            .expect("let a number go");
    }
}

fn another_repository(theirs: &Fixture) -> repository::ActiveModel {
    repository::ActiveModel {
        owner_id: Set(theirs.user_id),
        name: Set(format!("next-{}", uuid::Uuid::new_v4().simple())),
        is_private: Set(false),
        default_branch: Set("main".to_string()),
        stars_count: Set(0),
        forks_count: Set(0),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
}

/// W23S-N2: everything under a number on the list is deleted, so no new repository gets
/// one, whatever the count of the database says.
#[tokio::test]
async fn a_new_repository_does_not_get_a_number_that_is_being_purged_on_every_backend() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ours = fixture().await;
    let db = &ours.db;
    let _alone = NEXT_NUMBERS.lock().await;
    let named = name_the_next_numbers(&ours).await;
    let looked = std::sync::Arc::new(AtomicUsize::new(0));
    let count = looked.clone();
    let mut creating = db.clone();
    creating.set_metric_callback(move |info| {
        if info.statement.sql.contains("repository_purges") {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });

    let created = rg_db::ops::repo_ops::create(&creating, another_repository(&ours)).await;

    let_go(db, &named).await;
    if db.get_database_backend() == DatabaseBackend::Sqlite {
        // The count goes back with the transaction: it is refused until the purge ends.
        let error = created.expect_err("a number that is being purged was given out");
        assert!(
            format!("{error:#}").contains("still being purged"),
            "{error:#}"
        );
        assert_eq!(looked.load(Ordering::SeqCst), 2, "it tries in vain");
        assert!(!rg_db::ops::repository_purge_ops::is_there(db, named[0])
            .await
            .expect("look for the row"));
    } else {
        let given = created.expect("the next number that is free").id;
        assert!(!named.contains(&given), "{given} of {named:?}");
    }
    rg_db::ops::repo_ops::create(db, another_repository(&ours))
        .await
        .expect("a number is free again");
}

/// W23S-N5: a purge that ends while a repository is created makes room for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_purge_that_ends_meanwhile_does_not_refuse_a_new_repository_on_every_backend() {
    let ours = fixture().await;
    if ours.db.get_database_backend() == DatabaseBackend::Sqlite {
        return; // Nothing is purged there while the creation has the only writer.
    }
    let _alone = NEXT_NUMBERS.lock().await;
    let named = name_the_next_numbers(&ours).await;
    // Held up once it has read that its number is taken, until none is any more.
    let (ask, mut asked) = tokio::sync::mpsc::unbounded_channel::<std::sync::mpsc::Sender<()>>();
    let mut creating = ours.db.clone();
    creating.set_metric_callback(move |info| {
        if info.statement.sql.contains("repository_purges") {
            let (done, purged) = std::sync::mpsc::channel();
            if ask.send(done).is_ok() {
                purged.recv_timeout(std::time::Duration::from_secs(60)).ok();
            }
        }
    });
    let (db, numbers) = (ours.db.clone(), named.clone());
    let purging = tokio::spawn(async move {
        let done = asked.recv().await.expect("the creation looks at the list");
        let_go(&db, &numbers).await;
        done.send(()).expect("the creation waits");
    });

    let created = rg_db::ops::repo_ops::create(&creating, another_repository(&ours)).await;

    purging.await.expect("the purge ends");
    created.expect("the next number is free");
}

/// The database knows of every table whose rows say which repository they are of. One
/// without a foreign key has to be in the purge, or its rows stay for good.
#[tokio::test]
async fn every_table_of_a_repository_has_a_foreign_key_or_is_purged() {
    if std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").is_ok_and(|url| !url.is_empty()) {
        return; // One schema is asked, that of SQLite.
    }
    // Written by hand, not taken from the code that is asked about.
    let known = [
        ("code_fts", "goes when the repository is deleted"),
        ("issues", "purged"),
        ("lfs_objects", "purged"),
        ("milestones", "purged"),
        ("notification_deliveries", "goes a month after it was sent"),
        ("notifications", "purged"),
        ("oci_repository", "purged"),
        ("package_registry", "purged"),
        ("pipeline_job_turns", "goes with its job"),
        ("pipeline_jobs", "purged"),
        ("pipelines", "purged"),
        ("pr_reviews", "goes with its pull request"),
        ("protected_branches", "purged"),
        ("pull_requests", "purged"),
        ("repository_purges", "says what is to be purged"),
        ("runner_job_stops", "goes with its job"),
        ("webhooks", "goes when the repository is deleted"),
        ("wiki_pages", "purged"),
    ];
    let fixture = fixture().await;
    let db = &fixture.db;
    let sql = "SELECT t.name AS name FROM sqlite_master t JOIN pragma_table_info(t.name) c \
               WHERE t.type = 'table' AND c.name IN ('repo_id', 'repository_id') \
               AND NOT EXISTS (SELECT 1 FROM pragma_foreign_key_list(t.name) k \
               WHERE k.\"from\" = c.name AND k.\"table\" = 'repositories') ORDER BY t.name";
    let rows = db
        .query_all_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
        .await
        .expect("read the schema");
    let tables: Vec<String> = rows
        .iter()
        .map(|row| row.try_get("", "name").expect("a name"))
        .collect();
    assert_eq!(tables, known.map(|(table, _)| table));
}

/// card_13acfa985d25: MySQL's `TIMESTAMP` refuses a date after January 2038, and
/// MariaDB makes a `NULL` of one that is sent as such: from then on, or from 2106 on
/// since 11.5.
#[tokio::test]
async fn a_mirror_may_be_due_after_the_end_of_a_timestamp() {
    let Fixture {
        db,
        user_id,
        repo_id,
        _dir,
    } = fixture().await;
    let now = chrono::Utc::now();
    let far = |year: i32| -> chrono::DateTime<chrono::Utc> {
        format!("{year}-03-04T05:06:07.123456Z").parse().unwrap()
    };
    let pulled = mirror::ActiveModel {
        repo_id: Set(repo_id),
        url: Set("https://upstream.example.invalid/a.git".to_owned()),
        sync_interval_seconds: Set(3600),
        next_sync_at: Set(Some(far(2139).into())),
        status: Set(mirror::STATUS_ACTIVE.to_owned()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let pulled = mirror_ops::create(&db, pulled)
        .await
        .expect("create a pull mirror");
    let pushed = push_mirror::ActiveModel {
        repo_id: Set(repo_id),
        url: Set("https://target.example.invalid/a.git".to_owned()),
        sync_on_commit: Set(true),
        sync_interval_seconds: Set(3600),
        force: Set(false),
        enabled: Set(true),
        next_sync_at: Set(Some(far(2139).into())),
        pending_revision: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let pushed = push_mirror_ops::create(&db, pushed)
        .await
        .expect("create a push mirror");
    let pull = || async {
        let row = mirror_ops::find_by_id(&db, pulled.id).await.expect("read");
        row.expect("the pull mirror").next_sync_at
    };
    let push = || async {
        let row = push_mirror_ops::find_for_repo(&db, repo_id, pushed.id).await;
        row.expect("read").expect("the push mirror").next_sync_at
    };
    assert_eq!(
        (pull().await, push().await),
        (Some(far(2139).into()), Some(far(2139).into()))
    );

    // How a pass ended is written by statements of its own.
    let ended = mirror::ActiveModel {
        next_sync_at: Set(Some(far(2140).into())),
        ..Default::default()
    };
    assert!(mirror_ops::finish_pass(&db, pulled.id, ended)
        .await
        .expect("record the pass of the pull mirror"));
    assert_eq!(pull().await, Some(far(2140).into()));
    for (year, fails) in [(2141, true), (2142, false)] {
        assert!(push_mirror_ops::acquire_lease(&db, pushed.id, "a-pass")
            .await
            .expect("take the lease"));
        let recorded = if fails {
            push_mirror_ops::record_failure(&db, pushed.id, "a-pass", "no", 0, far(year)).await
        } else {
            push_mirror_ops::record_success(&db, pushed.id, "a-pass", 0, Some(far(year))).await
        };
        assert!(recorded.expect("record the pass of the push mirror"));
        assert_eq!(push().await, Some(far(year).into()));
    }
    // A push leaves it alone where the mirror waits for its remote.
    let waits = push_mirror::ActiveModel {
        id: Set(pushed.id),
        repo_id: Set(repo_id),
        timed_out_passes: Set(1),
        ..Default::default()
    };
    push_mirror_ops::update(&db, None, waits)
        .await
        .expect("make it wait");
    push_mirror_ops::mark_ref_moved(&db, repo_id)
        .await
        .expect("move a ref");
    assert_eq!(push().await, Some(far(2142).into()));

    let browser = known_browser::ActiveModel {
        id: NotSet,
        user_id: Set(user_id),
        witness_hash: Set(rg_db::token_digest("a browser of 2039")),
        created_at: Set(now),
        expires_at: Set(far(2139).into()),
    };
    let browser = browser.insert(&db).await.expect("remember a browser");
    assert_eq!(browser.expires_at, far(2139));
}
