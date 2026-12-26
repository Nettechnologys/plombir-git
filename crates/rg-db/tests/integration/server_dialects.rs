//! Statements whose SQL a server database spells differently from SQLite.
//!
//! Both defects behind this file lived in statements every SQLite test ran and
//! only one server backend refused, so each test here honours
//! `PLOMBIR_GIT_TEST_DATABASE_URL` and runs in the PostgreSQL and MySQL smoke
//! jobs. Without the variable the same assertions run on a throwaway SQLite
//! file.

use rg_db::entities::{
    ci_environment, commit_status, notification, oauth_account, protected_branch, pull_request,
    release, repository, wiki_page,
};
use rg_db::ops::lfs_lock_ops::{self, LockAttempt};
use rg_db::ops::oci_ops::{self, ManifestInsertOutcome};
use rg_db::ops::sso_provider_ops::{self, SsoProviderInput, SsoProviderUpdate};
use rg_db::ops::{
    branch_push_ops, ci_environment_ops, commit_status_ops, email_confirmation_ops,
    notification_ops, npm_dist_tag_ops, oauth_account_ops, org_ops, package_file_ops, package_ops,
    package_registry_ops, package_version_ops, pipeline_matrix_ops, pipeline_ops,
    protected_branch_ops, pull_request_ops, release_ops, runner_ops, thread_subscription_ops,
    user_ops, wiki_page_ops,
};
use rg_db::sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, NotSet, QueryFilter, Set,
    TransactionTrait,
};

struct Fixture {
    db: DatabaseConnection,
    user_id: i64,
    repo_id: i64,
    /// Holds the SQLite file for the test's lifetime; `None` on a server.
    _dir: Option<tempfile::TempDir>,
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
    rg_db::run_migrations(&db).await.expect("run migrations");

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
    // Its concurrency group is the exception: as on GitHub, the case of that name
    // does not count, on any of the databases (card_e7e839ab9027).
    for (group, expected) in [("deploy", 1), ("Deploy", 1), ("deploys", 0)] {
        let found = pipeline_ops::find_active_pipelines_by_group(db, repo_id, group)
            .await
            .expect("find the pipelines of a group")
            .len();
        if found != expected {
            mixed.push(format!(
                "{found} pipelines in group {group}, not {expected}"
            ));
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
        if let Err(error) = protected_branch_ops::create_with_push_grants(db, rule, None).await {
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
    // A name the server equates with one that has reported is said to be taken,
    // and the report of the other check stays as it was.
    match report("ci/build\u{200b}", "success").await {
        Ok(_) => {
            commit_status::Entity::delete_many()
                .filter(commit_status::Column::Context.eq("ci/build\u{200b}"))
                .filter(commit_status::Column::RepoId.eq(repo_id))
                .exec(db)
                .await
                .expect("take the double back");
        }
        Err(error) => {
            let taken = error.downcast_ref::<commit_status_ops::SameNameToTheDatabase>();
            assert_eq!(taken.expect("a taken name").other, "ci/build", "{error:#}");
        }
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
/// see a character that takes no room. A lookup of the one must still not answer
/// with the row of the other, and must not write to it (card_68c0134891d0).
#[tokio::test]
async fn a_name_that_only_looks_the_same_is_not_answered_for_another_on_every_backend() {
    let fixture = fixture().await;
    let db = &fixture.db;
    let (repo_id, user_id) = (fixture.repo_id, fixture.user_id);
    let now = chrono::Utc::now();
    let registry = package_registry_ops::find_or_create(db, repo_id, "npm")
        .await
        .expect("create a registry");
    let mut mixed: Vec<String> = Vec::new();
    for (name, double) in [
        ("\u{e9}tude", "e\u{301}tude"),
        ("release", "rel\u{200b}ease"),
    ] {
        let mut same = |what: &str, found: bool| {
            if found {
                mixed.push(format!("{what} {double:?} is the one of {name:?}"));
            }
        };

        let package = package_ops::create(db, registry.id, user_id, name, None, None, None)
            .await
            .expect("create a package");
        let found = package_ops::find_by_registry_and_name(db, registry.id, double).await;
        same("package", found.expect("find a package").is_some());

        let version = |number: &'static str| {
            package_version_ops::create(db, package.id, number, None, None, None, 1, None, None)
        };
        let first = version(name).await.expect("create a version");
        let other = version("2.0.0").await.expect("create another version");
        let found = package_version_ops::find_by_package_and_version(db, package.id, double).await;
        same("version", found.expect("find a version").is_some());
        let listed =
            package_version_ops::list_by_package_and_versions(db, package.id, vec![double.into()])
                .await
                .expect("find versions by their numbers");
        same("listed version", !listed.is_empty());

        // The tag of the one keeps its version, whatever becomes of the other.
        npm_dist_tag_ops::upsert(db, package.id, name, first.id)
            .await
            .expect("tag a version");
        let tagged = || async {
            npm_dist_tag_ops::list_by_package(db, package.id)
                .await
                .expect("list the tags")
                .into_iter()
                .find(|(tag, _)| tag == name)
                .map(|(_, version)| version.id)
        };
        let transaction = db.begin().await.expect("begin");
        match npm_dist_tag_ops::upsert(&transaction, package.id, double, other.id)
            .await
            .expect("tag another version")
        {
            true => transaction.commit().await.expect("commit"),
            false => transaction.rollback().await.expect("roll back"),
        }
        same("moved dist-tag", tagged().await != Some(first.id));
        npm_dist_tag_ops::delete(db, package.id, double)
            .await
            .expect("delete a tag");
        same("deleted dist-tag", tagged().await.is_none());

        package_file_ops::create(
            db,
            first.id,
            name,
            1,
            Default::default(),
            &format!("a/{name}"),
        )
        .await
        .expect("record a file");
        let holders = package_file_ops::versions_holding(db, registry.id, double).await;
        same("file", !holders.expect("find a file").is_empty());
        let stored = package_file_ops::exists_by_storage_path(db, &format!("a/{double}")).await;
        same("stored file", stored.expect("find a stored file"));

        let page = wiki_page::ActiveModel {
            repo_id: Set(repo_id),
            title: Set(name.to_string()),
            content: Set("text".to_string()),
            edit_version: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        wiki_page_ops::create(db, page).await.expect("write a page");
        let found = wiki_page_ops::find_by_repo_and_title(db, repo_id, double).await;
        same("page", found.expect("find a page").is_some());
    }
    assert!(mixed.is_empty(), "{}", mixed.join("\n"));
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
    let (runner, _) = runner_ops::register_runner(db, repo_id, "dialects", "[]", None, None, None)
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
        ci_environment_ops::create_with_approvers(db, environment(name), Vec::new())
            .await
            .expect("create an environment");
        let found = ci_environment_ops::find_by_name(db, repo_id, double).await;
        same("environment", found.expect("find one").is_some());

        org_ops::create_team(db, org.id, name, None, "read")
            .await
            .expect("create a team");
        let found = org_ops::find_team_by_name(db, org.id, double).await;
        same("team", found.expect("find a team").is_some());

        // Two that differ in case are two names to everybody.
        if name.eq_ignore_ascii_case(double) {
            let created =
                ci_environment_ops::create_with_approvers(db, environment(double), Vec::new());
            same("new environment", created.await.is_err());
            let created = org_ops::create_team(db, org.id, double, None, "read").await;
            same("new team", created.is_err());
        }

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
        let provider = sso_provider_ops::create(db, named(&slug))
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

        let renamed = sso_provider_ops::update_settings(db, provider.id, named(&double))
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
