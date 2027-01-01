//! Runtime smoke for PostgreSQL/MySQL CI service containers.
//!
//! Run with:
//! `PLOMBIR_GIT_TEST_DATABASE_URL=... cargo test -p rg-core --test multi_backend_smoke -- --ignored`

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, NotSet, QueryFilter, QuerySelect, Set, Statement, TransactionTrait,
};

#[path = "integration/common/commit_in_flight.rs"]
mod commit_in_flight;
#[path = "integration/common/merge_closes_issues.rs"]
mod merge_closes_issues;
#[path = "integration/common/old_job_logs.rs"]
mod old_job_logs;

/// Assert a spawned probe is still parked behind the boundary under test — and
/// say what it actually did when it is not.
///
/// `assert!(timeout(window, &mut probe).await.is_err())` reads `Err` as "still
/// parked". A probe that returned an error, and a probe that panicked, both
/// resolve the future *immediately* — so `is_err()` is false and the assertion
/// reports the opposite of the truth: "it crossed the boundary" when in fact it
/// never got in, with the real failure left in the probe's own output.
async fn assert_probe_stays_blocked<T>(probe: &mut tokio::task::JoinHandle<T>, crossed: &str)
where
    T: std::fmt::Debug,
{
    match tokio::time::timeout(std::time::Duration::from_millis(200), probe).await {
        Err(_still_parked) => {}
        Ok(Ok(outcome)) => {
            panic!("{crossed} — the probe finished with {outcome:?} instead of waiting")
        }
        Ok(Err(panic)) => {
            panic!("{crossed} — the probe panicked instead of waiting: {panic}")
        }
    }
}

/// Retire a runner as the watchdog does that has just read its row.
async fn retire_as_read(db: &DatabaseConnection, runner_id: i64) -> anyhow::Result<Option<u64>> {
    let runner = rg_db::ops::runner_ops::find_by_id(db, runner_id)
        .await?
        .expect("the runner is there");
    rg_db::ops::runner_ops::retire_unreachable_runner(db, runner_id, runner.last_seen_at)
        .await
        .map(|settled| settled.map(|settled| settled.handed_back))
}

/// Wait until this process has the file at `path` open `times` times: whoever is to
/// wait for a lock on it has got that far.
async fn wait_until_open(path: &std::path::Path, times: usize) {
    if !cfg!(target_os = "linux") {
        return tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let path = path.canonicalize().expect("find the file");
    let opened = || {
        std::fs::read_dir("/proc/self/fd")
            .expect("list the open files")
            .filter_map(|file| std::fs::read_link(file.ok()?.path()).ok())
            .filter(|file| *file == path)
            .count()
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while opened() < times {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("nobody waits for the lock");
}

/// The audit log's line about the deletion of row `id`, by an account that has
/// that very id: whoever is deleted may be who asked for it.
fn deletion_line(resource_type: &str, id: i64) -> rg_db::ops::audit_log_ops::AuditEntry {
    rg_db::ops::audit_log_ops::AuditEntry::new(rg_db::entities::audit_log::ActiveModel {
        user_id: Set(Some(id)),
        action: Set(format!("{resource_type}.delete")),
        resource_type: Set(Some(resource_type.to_string())),
        resource_id: Set(Some(id)),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    })
}

/// How often the audit log says that row `id` was deleted.
async fn deletion_lines(db: &DatabaseConnection, resource_type: &str, id: i64) -> usize {
    use rg_db::entities::audit_log::{Column, Entity};
    Entity::find()
        .filter(Column::Action.eq(format!("{resource_type}.delete")))
        .filter(Column::ResourceId.eq(id))
        .all(db)
        .await
        .expect("read the audit log")
        .len()
}

/// A repository row in the namespace given by `org_id` (`None` = personal).
fn namespace_repo(
    owner_id: i64,
    org_id: Option<i64>,
    name: &str,
) -> rg_db::entities::repository::ActiveModel {
    let now = chrono::Utc::now();
    rg_db::entities::repository::ActiveModel {
        id: NotSet,
        owner_id: Set(owner_id),
        name: Set(name.to_string()),
        description: Set(None),
        is_private: Set(false),
        default_branch: Set("main".to_string()),
        fork_id: Set(None),
        stars_count: Set(0),
        forks_count: Set(0),
        org_id: Set(org_id),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        origin_repo_id: Set(None),
    }
}

/// The hashes of a user's *live* backup codes, oldest first.
async fn live_backup_hashes<C: ConnectionTrait>(db: &C, user_id: i64) -> Vec<String> {
    let mut rows = rg_db::ops::mfa_backup_code_ops::list_codes(db, user_id)
        .await
        .expect("read stored backup codes");
    rows.sort_by_key(|row| row.id);
    rows.into_iter()
        .filter(|row| !row.used)
        .map(|row| row.code_hash)
        .collect()
}

fn backup_hashes(codes: &[String]) -> Vec<String> {
    codes
        .iter()
        .map(|code| rg_db::ops::mfa_backup_code_ops::hash_code(code))
        .collect()
}

async fn repo_fts_snapshot(db: &DatabaseConnection, repo_id: i64) -> Option<(String, String)> {
    let backend = db.get_database_backend();
    db.query_one_raw(Statement::from_sql_and_values(
        backend,
        rg_db::prepare_sql(
            backend,
            "SELECT name, description FROM repos_fts WHERE rowid = ?",
        ),
        [repo_id.into()],
    ))
    .await
    .expect("read repository FTS row")
    .map(|row| {
        (
            row.try_get("", "name").expect("decode FTS name"),
            row.try_get("", "description")
                .expect("decode FTS description"),
        )
    })
}

async fn exercise_organization_update_contract(
    db: &DatabaseConnection,
    org: rg_db::entities::organization::Model,
    owner_id: i64,
    suffix: &str,
) -> rg_db::entities::organization::Model {
    let org = rg_db::ops::org_ops::update_org(
        db,
        None,
        org.id,
        Some("Cross-backend organization"),
        Some("ordinary organization update"),
        Some("private"),
        Some(true),
    )
    .await
    .expect("update smoke-test organization")
    .expect("smoke-test organization still exists");
    assert_eq!(
        org.display_name.as_deref(),
        Some("Cross-backend organization")
    );
    assert_eq!(
        org.description.as_deref(),
        Some("ordinary organization update")
    );
    assert_eq!(org.visibility, "private");
    assert!(org.members_can_create_repos);

    // Not `retiring{suffix}`: the account-retirement contract of the same run
    // holds that name, and one owner name has one holder (card_8f3f821705f2).
    let retiring_org = rg_db::ops::org_ops::create_org(
        db,
        &format!("retiringorg{suffix}"),
        None,
        None,
        owner_id,
        "public",
    )
    .await
    .expect("create organization for the absent update outcome");
    assert!(
        !retiring_org.members_can_create_repos,
        "a new organization keeps repository creation to its owners and admins"
    );
    assert!(
        rg_db::ops::org_ops::begin_org_retirement(db, retiring_org.id, None)
            .await
            .expect("claim organization for retirement")
    );
    assert!(
        rg_db::ops::org_ops::update_org(
            db,
            None,
            retiring_org.id,
            Some("Too late"),
            Some("must not overwrite a closing namespace"),
            Some("private"),
            Some(true),
        )
        .await
        .expect("a retiring organization is an outcome, not a database error")
        .is_none(),
        "a production DELETE claim must make the organization absent to PATCH"
    );
    let retiring_row = rg_db::ops::org_ops::get_org(db, retiring_org.id)
        .await
        .expect("read the claimed organization")
        .expect("retirement keeps the row until storage is retired");
    assert!(retiring_row.deleted_at.is_some());
    assert_eq!(retiring_row.display_name, None);
    let line = deletion_line("org", retiring_org.id);
    assert!(
        rg_db::ops::org_ops::delete_org_with_audit(db, retiring_org.id, &line)
            .await
            .expect("finish deleting the smoke-test organization")
    );
    assert_eq!(deletion_lines(db, "org", retiring_org.id).await, 1);
    assert!(rg_db::ops::org_ops::update_org(
        db,
        None,
        retiring_org.id,
        Some("Still too late"),
        None,
        None,
        None,
    )
    .await
    .expect("a deleted organization is an outcome, not a database error")
    .is_none());

    org
}

async fn exercise_admin_user_mutation_contract(db: &DatabaseConnection, suffix: &str) {
    let ordinary = rg_db::ops::user_ops::create_user(
        db,
        &format!("adminmutation{suffix}"),
        &format!("adminmutation{suffix}@example.invalid"),
        "unused",
        "Admin Mutation Smoke",
    )
    .await
    .expect("create the ordinary admin-mutation account");
    let updated = rg_db::ops::user_ops::update_by_id(
        db,
        ordinary.id,
        Some(Some("Portable Admin Update".to_string())),
        Some(Some("portable admin bio".to_string())),
        Some(true),
        None,
    )
    .await
    .expect("update an open account")
    .expect("the ordinary admin-mutation account remains open");
    assert_eq!(
        updated.display_name.as_deref(),
        Some("Portable Admin Update")
    );
    assert_eq!(updated.bio.as_deref(), Some("portable admin bio"));
    assert!(updated.is_admin);

    let unchanged = rg_db::ops::user_ops::update_by_id(
        db,
        ordinary.id,
        Some(updated.display_name.clone()),
        Some(updated.bio.clone()),
        Some(updated.is_admin),
        Some(updated.is_active),
    )
    .await
    .expect("repeat an unchanged admin update")
    .expect("a MySQL zero-change result is not a missing account");
    assert_eq!(unchanged.id, ordinary.id);

    rg_db::ops::user_ops::record_failed_login(db, ordinary.id, 5)
        .await
        .expect("seed a failed login on the open account");
    let unlocked = rg_db::ops::user_ops::reset_login_failures_if_open(db, &ordinary)
        .await
        .expect("reset failures on the open account")
        .expect("the ordinary unlock target remains open");
    assert_eq!(unlocked.login_attempts, 0);
    assert!(unlocked.locked_until.is_none());

    let retiring_patch = rg_db::ops::user_ops::create_user(
        db,
        &format!("adminpatchgone{suffix}"),
        &format!("adminpatchgone{suffix}@example.invalid"),
        "unused",
        "Retiring Admin Patch",
    )
    .await
    .expect("create the retiring admin-PATCH account");
    assert!(
        rg_db::ops::user_ops::begin_user_retirement(db, retiring_patch.id)
            .await
            .expect("claim the admin-PATCH account for retirement")
    );
    assert!(
        rg_db::ops::user_ops::update_by_id(
            db,
            retiring_patch.id,
            Some(Some("Too Late".to_string())),
            None,
            Some(true),
            None,
        )
        .await
        .expect("retirement is an outcome, not an admin-PATCH database error")
        .is_none(),
        "admin PATCH accepted an account already claimed for deletion"
    );
    let retiring_patch_row = rg_db::ops::user_ops::find_by_id(db, retiring_patch.id)
        .await
        .expect("read the retiring admin-PATCH account")
        .expect("retirement keeps the account row until storage is retired");
    assert_eq!(
        retiring_patch_row.display_name.as_deref(),
        Some("Retiring Admin Patch")
    );
    assert!(!retiring_patch_row.is_admin);
    let line = deletion_line("user", retiring_patch.id);
    assert!(
        rg_db::ops::user_ops::delete_by_id_with_audit(db, retiring_patch.id, &line)
            .await
            .expect("finish deleting the admin-PATCH account")
    );
    assert_eq!(deletion_lines(db, "user", retiring_patch.id).await, 1);
    assert!(rg_db::ops::user_ops::update_by_id(
        db,
        retiring_patch.id,
        Some(Some("Still Too Late".to_string())),
        None,
        None,
        None,
    )
    .await
    .expect("physical deletion is an outcome, not an admin-PATCH database error")
    .is_none());

    let retiring_unlock = rg_db::ops::user_ops::create_user(
        db,
        &format!("adminunlockgone{suffix}"),
        &format!("adminunlockgone{suffix}@example.invalid"),
        "unused",
        "Retiring Admin Unlock",
    )
    .await
    .expect("create the retiring admin-unlock account");
    rg_db::ops::user_ops::record_failed_login(db, retiring_unlock.id, 5)
        .await
        .expect("seed a failure on the retiring unlock target");
    assert!(
        rg_db::ops::user_ops::begin_user_retirement(db, retiring_unlock.id)
            .await
            .expect("claim the admin-unlock account for retirement")
    );
    assert!(
        rg_db::ops::user_ops::reset_login_failures_if_open(db, &retiring_unlock)
            .await
            .expect("retirement is an outcome, not an admin-unlock database error")
            .is_none(),
        "admin unlock accepted an account already claimed for deletion"
    );
    let retiring_unlock_row = rg_db::ops::user_ops::find_by_id(db, retiring_unlock.id)
        .await
        .expect("read the retiring admin-unlock account")
        .expect("retirement keeps the account row until storage is retired");
    assert_eq!(retiring_unlock_row.login_attempts, 1);
    assert!(rg_db::ops::user_ops::delete_by_id(db, retiring_unlock.id)
        .await
        .expect("finish deleting the admin-unlock account"));
    assert!(
        rg_db::ops::user_ops::reset_login_failures_if_open(db, &retiring_unlock)
            .await
            .expect("physical deletion is an outcome, not an admin-unlock database error")
            .is_none()
    );
}

async fn exercise_login_finalization_contract(db: &DatabaseConnection, suffix: &str) {
    let plain = rg_db::ops::user_ops::create_user(
        db,
        &format!("loginfinalplain{suffix}"),
        &format!("loginfinalplain{suffix}@example.invalid"),
        "unused",
        "Plain Login Finalization",
    )
    .await
    .expect("create the plain login-finalization account");
    rg_db::ops::user_ops::record_failed_login(db, plain.id, 5)
        .await
        .expect("seed a failed primary-factor attempt");
    let plain = rg_db::ops::user_ops::finalize_password_login(db, &plain)
        .await
        .expect("finalize an open plain account")
        .expect("the plain account remains open");
    assert_eq!(plain.login_attempts, 0);
    assert!(plain.locked_until.is_none());
    assert!(
        plain.last_login_at.is_some(),
        "a primary factor completes login while MFA is off"
    );

    // The password is proof for the account it was checked against, not for the
    // one that has another password, or other sessions, by now.
    use rg_db::ops::user_ops::{finalize_password_login, reset_login_failures_if_open};
    rg_db::ops::user_ops::record_failed_login(db, plain.id, 5)
        .await
        .expect("seed a failure that a refused login must leave");
    for checked in [
        rg_db::entities::user::Model {
            session_version: plain.session_version - 1,
            ..plain.clone()
        },
        rg_db::entities::user::Model {
            password_hash: "the one before".into(),
            ..plain.clone()
        },
    ] {
        assert!(finalize_password_login(db, &checked)
            .await
            .expect("a changed password is an outcome")
            .is_none());
        assert!(reset_login_failures_if_open(db, &checked)
            .await
            .expect("a changed password is an outcome")
            .is_none());
        let kept = rg_db::ops::user_ops::find_by_id(db, plain.id)
            .await
            .expect("read the account")
            .expect("the account exists");
        assert_eq!(kept.login_attempts, 1, "a refused login reset the count");
    }
    for _ in 0..2 {
        assert!(reset_login_failures_if_open(db, &plain)
            .await
            .expect("nothing changed")
            .is_some());
    }

    let mfa = rg_db::ops::user_ops::create_user(
        db,
        &format!("loginfinalmfa{suffix}"),
        &format!("loginfinalmfa{suffix}@example.invalid"),
        "unused",
        "MFA Login Finalization",
    )
    .await
    .expect("create the MFA login-finalization account");
    rg_db::ops::user_ops::enable_mfa(db, mfa.id)
        .await
        .expect("enable MFA for the login-finalization account");
    rg_db::ops::user_ops::record_failed_login(db, mfa.id, 5)
        .await
        .expect("seed a failed MFA attempt");
    let pending = rg_db::ops::user_ops::finalize_primary_login(db, mfa.id)
        .await
        .expect("finalize the MFA primary factor")
        .expect("the MFA account remains open");
    assert!(pending.mfa_enabled);
    assert_eq!(
        pending.login_attempts, 1,
        "a fresh primary-factor challenge erased the second-factor failure"
    );
    assert_eq!(pending.last_login_at, None);
    let pending = rg_db::ops::user_ops::reset_login_failures_if_open(db, &pending)
        .await
        .expect("finalize a password-only noninteractive attempt")
        .expect("the MFA account remains open");
    assert_eq!(
        pending.login_attempts, 1,
        "password-only proof erased MFA failures"
    );
    let reauthenticated =
        rg_db::ops::user_ops::reset_login_failures_after_reauthentication(db, &pending)
            .await
            .expect("finalize full reauthentication")
            .expect("the proved account and factor remain current");
    assert_eq!(reauthenticated.login_attempts, 0);
    assert_eq!(reauthenticated.last_login_at, None);
    assert!(
        rg_db::ops::user_ops::reset_login_failures_after_reauthentication(db, &reauthenticated)
            .await
            .expect("repeat reauthentication without changed counters")
            .is_some(),
        "a MySQL zero-change update must not reject valid proof"
    );
    rg_db::ops::user_ops::record_failed_login(db, mfa.id, 5)
        .await
        .unwrap();
    rg_db::ops::user_ops::invalidate_sessions(db, mfa.id)
        .await
        .unwrap();
    assert!(
        rg_db::ops::user_ops::reset_login_failures_after_reauthentication(db, &pending)
            .await
            .expect("classify stale reauthentication proof")
            .is_none()
    );
    assert!(
        rg_db::ops::user_ops::record_successful_login_for_proved_account(db, &pending)
            .await
            .expect("classify a stale login proof")
            .is_none()
    );
    let current = rg_db::ops::user_ops::find_by_id(db, mfa.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.login_attempts, 1);
    assert_eq!(current.last_login_at, None);
    let completed = rg_db::ops::user_ops::record_successful_login_for_proved_account(db, &current)
        .await
        .expect("finalize the second factor")
        .expect("the MFA account remains open");
    assert!(completed.last_login_at.is_some());

    let retiring = rg_db::ops::user_ops::create_user(
        db,
        &format!("loginfinalretire{suffix}"),
        &format!("loginfinalretire{suffix}@example.invalid"),
        "unused",
        "Retiring Login Finalization",
    )
    .await
    .expect("create the retiring login-finalization account");
    assert!(rg_db::ops::user_ops::begin_user_retirement(db, retiring.id)
        .await
        .expect("claim the login-finalization account for retirement"));
    assert!(
        rg_db::ops::user_ops::finalize_primary_login(db, retiring.id)
            .await
            .expect("retirement is an outcome, not a database error")
            .is_none()
    );
    assert!(
        rg_db::ops::user_ops::record_successful_login_for_proved_account(db, &retiring)
            .await
            .expect("retirement is an outcome, not a database error")
            .is_none()
    );

    let deleted = rg_db::ops::user_ops::create_user(
        db,
        &format!("loginfinaldelete{suffix}"),
        &format!("loginfinaldelete{suffix}@example.invalid"),
        "unused",
        "Deleted Login Finalization",
    )
    .await
    .expect("create the deleted login-finalization account");
    assert!(rg_db::ops::user_ops::delete_by_id(db, deleted.id)
        .await
        .expect("delete the login-finalization account"));
    assert!(
        rg_db::ops::user_ops::record_successful_login_for_proved_account(db, &deleted)
            .await
            .expect("physical deletion is an outcome, not a database error")
            .is_none()
    );
}

async fn exercise_standing_credential_finalization_contract(db: &DatabaseConnection, suffix: &str) {
    let open = rg_db::ops::user_ops::create_user(
        db,
        &format!("credentialowner{suffix}"),
        &format!("credentialowner{suffix}@example.invalid"),
        "unused",
        "Standing Credential Owner",
    )
    .await
    .expect("create the open standing-credential owner");
    rg_db::ops::user_ops::record_failed_login(db, open.id, 5)
        .await
        .expect("seed account state the credential finalizer must preserve");
    let before = rg_db::ops::user_ops::find_by_id(db, open.id)
        .await
        .expect("read standing-credential owner before finalization")
        .expect("standing-credential owner exists");
    let finalized = rg_db::ops::user_ops::finalize_standing_credential_owner(db, open.id)
        .await
        .expect("finalize an open standing-credential owner")
        .expect("the standing-credential owner remains open");
    assert_eq!(finalized.login_attempts, before.login_attempts);
    assert_eq!(finalized.locked_until, before.locked_until);
    assert_eq!(finalized.last_login_at, before.last_login_at);
    assert_eq!(finalized.session_version, before.session_version);
    assert_eq!(
        finalized.updated_at, before.updated_at,
        "standing-credential proof claimed to edit the account"
    );

    let retiring = rg_db::ops::user_ops::create_user(
        db,
        &format!("credentialretire{suffix}"),
        &format!("credentialretire{suffix}@example.invalid"),
        "unused",
        "Retiring Credential Owner",
    )
    .await
    .expect("create the retiring standing-credential owner");
    assert!(rg_db::ops::user_ops::begin_user_retirement(db, retiring.id)
        .await
        .expect("claim standing-credential owner for retirement"));
    assert!(
        rg_db::ops::user_ops::finalize_standing_credential_owner(db, retiring.id)
            .await
            .expect("retirement is an outcome, not a database error")
            .is_none(),
        "standing credential accepted an owner already claimed for retirement"
    );

    let deleted = rg_db::ops::user_ops::create_user(
        db,
        &format!("credentialdelete{suffix}"),
        &format!("credentialdelete{suffix}@example.invalid"),
        "unused",
        "Deleted Credential Owner",
    )
    .await
    .expect("create the deleted standing-credential owner");
    assert!(rg_db::ops::user_ops::delete_by_id(db, deleted.id)
        .await
        .expect("delete standing-credential owner"));
    assert!(
        rg_db::ops::user_ops::finalize_standing_credential_owner(db, deleted.id)
            .await
            .expect("physical deletion is an outcome, not a database error")
            .is_none(),
        "standing credential accepted a physically deleted owner"
    );

    // A bot has no standing of its own: its credentials stand while the person
    // it answers to does (card_9a450a31eb2d).
    let bot = rg_db::ops::user_ops::create_bot(
        db,
        open.id,
        &format!("credentialbot{suffix}"),
        &format!("credentialbot{suffix}@example.invalid"),
        None,
    )
    .await
    .expect("create the bot");
    assert!(
        rg_db::ops::user_ops::finalize_standing_credential_owner(db, bot.id)
            .await
            .expect("finalize a bot whose owner stands")
            .is_some(),
        "standing credential refused a bot whose owner stands"
    );
    rg_db::ops::user_ops::update_by_id(db, open.id, None, None, None, Some(false))
        .await
        .expect("disable the bot's owner");
    assert!(
        rg_db::ops::user_ops::finalize_standing_credential_owner(db, bot.id)
            .await
            .expect("a disabled owner is an outcome, not a database error")
            .is_none(),
        "standing credential accepted a bot whose owner is disabled"
    );
}

async fn create_running_ci_job(
    db: &DatabaseConnection,
    stage_id: i64,
) -> rg_db::entities::pipeline_job::Model {
    let job = rg_db::ops::pipeline_ops::create_job(
        db, stage_id, "build", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("create CI job-token job");
    rg_db::ops::pipeline_ops::update_job_result(db, job.id, "running", None, None, None, None)
        .await
        .expect("mark CI job-token job running");
    rg_db::ops::pipeline_ops::get_job(db, job.id)
        .await
        .expect("read running CI job-token job")
        .expect("running CI job-token job exists")
}

async fn assert_ci_entity_schema_types(db: &DatabaseConnection) {
    const BIGINT_COLUMNS: &[(&str, &str)] = &[
        ("pipelines", "id"),
        ("pipelines", "repo_id"),
        ("pipelines", "triggered_by"),
        ("pipeline_stages", "id"),
        ("pipeline_stages", "pipeline_id"),
        ("pipeline_jobs", "id"),
        ("pipeline_jobs", "stage_id"),
        ("pipeline_jobs", "runner_id"),
        ("pipeline_jobs", "timeout_seconds"),
        ("pipeline_jobs", "environment_id"),
        ("ci_environments", "id"),
        ("ci_environments", "repo_id"),
        ("ci_environment_approvals", "id"),
        ("ci_environment_approvals", "job_id"),
        ("ci_environment_approvals", "environment_id"),
        ("ci_environment_approvals", "approved_by"),
    ];
    const NAIVE_DATETIME_COLUMNS: &[(&str, &str)] = &[
        ("pipelines", "started_at"),
        ("pipelines", "finished_at"),
        ("pipelines", "created_at"),
        ("pipeline_stages", "started_at"),
        ("pipeline_stages", "finished_at"),
        ("pipeline_jobs", "started_at"),
        ("pipeline_jobs", "finished_at"),
        ("pipeline_jobs", "updated_at"),
    ];
    const UTC_DATETIME_COLUMNS: &[(&str, &str)] = &[
        ("ci_environments", "created_at"),
        ("ci_environments", "updated_at"),
        ("ci_environment_approvals", "created_at"),
    ];

    let (schema, bigint, naive_datetime, utc_datetime) = match db.get_database_backend() {
        DatabaseBackend::Postgres => (
            "current_schema()",
            "bigint",
            "timestamp without time zone",
            "timestamp with time zone",
        ),
        DatabaseBackend::MySql => ("DATABASE()", "bigint", "datetime", "timestamp"),
        DatabaseBackend::Sqlite => panic!("CI server-schema contract requires PostgreSQL/MySQL"),
        _ => unreachable!("no other database is supported"),
    };
    let rows = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT table_name AS ci_table_name, column_name AS ci_column_name, \
                        data_type AS ci_data_type FROM information_schema.columns \
                 WHERE table_schema = {schema} AND table_name IN \
                   ('pipelines', 'pipeline_stages', 'pipeline_jobs', \
                    'ci_environments', 'ci_environment_approvals')"
            ),
        ))
        .await
        .expect("read CI schema types");
    let actual = rows
        .into_iter()
        .map(|row| {
            (
                row.try_get::<String>("", "ci_table_name").unwrap(),
                row.try_get::<String>("", "ci_column_name").unwrap(),
                row.try_get::<String>("", "ci_data_type").unwrap(),
            )
        })
        .collect::<Vec<_>>();

    for (columns, expected) in [
        (BIGINT_COLUMNS, bigint),
        (NAIVE_DATETIME_COLUMNS, naive_datetime),
        (UTC_DATETIME_COLUMNS, utc_datetime),
    ] {
        for (table, column) in columns {
            let data_type = actual
                .iter()
                .find(|(actual_table, actual_column, _)| {
                    actual_table == table && actual_column == column
                })
                .map(|(_, _, data_type)| data_type.as_str());
            assert_eq!(
                data_type,
                Some(expected),
                "{table}.{column} drifted from its SeaORM entity type"
            );
        }
    }
}

async fn exercise_ci_job_token_finalization_contract(db: &DatabaseConnection, suffix: &str) {
    assert_ci_entity_schema_types(db).await;

    let owner = rg_db::ops::user_ops::create_user(
        db,
        &format!("cijobowner{suffix}"),
        &format!("cijobowner{suffix}@example.invalid"),
        "unused",
        "CI Job Token Owner",
    )
    .await
    .expect("create CI job-token owner");
    let repo = rg_db::ops::repo_ops::create(
        db,
        namespace_repo(owner.id, None, &format!("cijobrepo{suffix}")),
    )
    .await
    .expect("create CI job-token repository");
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo.id,
        "0000000000000000000000000000000000000000",
        "refs/heads/main",
        "push",
        Some(owner.id),
    )
    .await
    .expect("create CI job-token pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create CI job-token stage");

    let running = create_running_ci_job(db, stage.id).await;
    let finalized = rg_db::ops::pipeline_ops::finalize_ci_job_token_job(db, running.id)
        .await
        .expect("finalize live CI job-token job")
        .expect("live CI job-token job remains usable");
    assert_eq!(finalized.status, running.status);
    assert_eq!(finalized.updated_at, running.updated_at);
    assert_eq!(finalized.stage_id, running.stage_id);

    rg_db::ops::pipeline_ops::update_job_result(db, running.id, "canceled", None, None, None, None)
        .await
        .expect("cancel CI job-token job");
    assert!(
        rg_db::ops::pipeline_ops::finalize_ci_job_token_job(db, running.id)
            .await
            .expect("cancellation is an outcome, not a database error")
            .is_none(),
        "canceled CI job remained usable by its token"
    );

    let deleted = create_running_ci_job(db, stage.id).await;
    rg_db::entities::pipeline_job::Entity::delete_by_id(deleted.id)
        .exec(db)
        .await
        .expect("delete CI job-token job");
    assert!(
        rg_db::ops::pipeline_ops::finalize_ci_job_token_job(db, deleted.id)
            .await
            .expect("physical deletion is an outcome, not a database error")
            .is_none(),
        "deleted CI job remained usable by its token"
    );
}

/// card_874068a11b6d: what the server asks and writes about the jobs a runner
/// names, and about the one it lost.
async fn exercise_lost_runner_job_contract(db: &DatabaseConnection, repo_id: i64, runner_id: i64) {
    use rg_db::ops::{pipeline_ops, runner_ops};

    let pipeline = pipeline_ops::create_pipeline(
        db,
        repo_id,
        "3333333333333333333333333333333333333333",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .expect("create the lost job's pipeline");
    let stage = pipeline_ops::create_stage(db, pipeline.id, "deploy", 0)
        .await
        .expect("create the lost job's stage");
    let job_id = pipeline_ops::create_job(
        db, stage.id, "deploy", "echo ok", None, None, None, None, None, None, false, None, None,
        None,
    )
    .await
    .expect("create the lost job")
    .id;
    let read = || async {
        pipeline_ops::get_job(db, job_id)
            .await
            .expect("read the lost job")
            .expect("the lost job exists")
    };

    // Handed out in an answer nobody read, and handed out again.
    for attempt in 1..=2 {
        assert!(pipeline_ops::assign_job(db, job_id, runner_id)
            .await
            .expect("assign the job"));
        let assigned = read().await;
        assert_eq!(assigned.attempt, attempt);
        if attempt == 1 {
            assert!(pipeline_ops::hand_back_unstarted_job(db, &assigned)
                .await
                .expect("hand the unread job back")
                .is_queued());
        }
    }
    assert!(
        pipeline_ops::start_runner_job(db, &read().await, chrono::Utc::now().naive_utc())
            .await
            .expect("start the job")
    );
    runner_ops::take_a_write(db)
        .await
        .expect("the heartbeat of no runner");
    let runners = runner_ops::last_words(db).await.expect("the last words");
    assert!(runners.iter().any(|(id, _)| *id == runner_id));
    let jobs = pipeline_ops::last_words_of_jobs(db)
        .await
        .expect("the last words about jobs");
    assert!(jobs
        .iter()
        .any(|(id, (attempt, _))| (*id, *attempt) == (job_id, 2)));
    runner_ops::update_heartbeat_of_held_jobs(db, runner_id, &[(job_id, Some(2))])
        .await
        .expect("name the job");
    // A stop that does not name it leaves it.
    assert!(runner_ops::stop_runner_holding(db, runner_id, &[])
        .await
        .expect("stop the runner")
        .is_some());
    let later = chrono::Utc::now().naive_utc() + chrono::Duration::minutes(1);
    let open = pipeline_ops::open_jobs_of_runner(db, runner_id, Some(later))
        .await
        .expect("list the runner's silent jobs");
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].id, open[0].status.as_str()), (job_id, "running"));

    // The watchdog had read an older word of the runner than its last.
    let seen = runner_ops::find_by_id(db, runner_id)
        .await
        .expect("read the runner")
        .expect("the runner is there")
        .last_seen_at;
    assert!(pipeline_ops::fail_job_of_silent_runner(
        db,
        &open[0],
        "too early",
        seen - chrono::Duration::minutes(2)
    )
    .await
    .expect("leave the job of a runner that is there")
    .is_none());
    assert_eq!(read().await.status, "running");

    let ended =
        pipeline_ops::fail_job_of_silent_runner(db, &open[0], "the runner no longer has it", seen)
            .await
            .expect("end the lost job")
            .expect("nothing was heard of the job");
    assert_eq!(
        ended.completed_pipeline.map(|pipeline| pipeline.status),
        Some("failed".to_string())
    );
    let lost = read().await;
    assert_eq!(lost.status, "failed");
    let log = pipeline_ops::get_job_log_slice(db, job_id, 0, 10_000)
        .await
        .expect("read the lost job's log")
        .and_then(|slice| slice.content)
        .unwrap_or_default();
    assert!(log.contains("the runner no longer has it"), "{log:?}");
    runner_ops::mark_polling_runner_online(db, runner_id)
        .await
        .expect("bring the runner back");
}

async fn exercise_ci_graph_transition_contract(db: &DatabaseConnection, suffix: &str) {
    let owner = rg_db::ops::user_ops::create_user(
        db,
        &format!("cigraphowner{suffix}"),
        &format!("cigraphowner{suffix}@example.invalid"),
        "unused",
        "CI Graph Owner",
    )
    .await
    .expect("create CI graph owner");
    let repo = rg_db::ops::repo_ops::create(
        db,
        namespace_repo(owner.id, None, &format!("cigraphrepo{suffix}")),
    )
    .await
    .expect("create CI graph repository");
    let (runner, _) = rg_db::ops::runner_ops::register_runner(
        db,
        None,
        repo.id,
        &format!("cigraphrunner{suffix}"),
        "[]",
        None,
        None,
        None,
    )
    .await
    .expect("create CI graph runner");

    let manual_pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo.id,
        "1111111111111111111111111111111111111111",
        "refs/heads/main",
        "manual",
        Some(owner.id),
    )
    .await
    .expect("create manual CI pipeline");
    let manual_stage = rg_db::ops::pipeline_ops::create_stage(db, manual_pipeline.id, "manual", 0)
        .await
        .expect("create manual CI stage");
    let manual_job = rg_db::ops::pipeline_ops::create_job(
        db,
        manual_stage.id,
        "manual",
        "true",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        Some("manual"),
        None,
    )
    .await
    .expect("create manual CI job");
    rg_db::ops::pipeline_ops::update_stage_status(db, manual_stage.id, "manual", None, None)
        .await
        .expect("pause manual CI stage");
    rg_db::ops::pipeline_ops::update_pipeline_status(db, manual_pipeline.id, "manual", None, None)
        .await
        .expect("pause manual CI pipeline");
    assert!(
        rg_db::ops::pipeline_ops::play_manual_job_and_resume_pipeline_chain(
            db,
            manual_pipeline.id,
            manual_stage.id,
            manual_job.id,
        )
        .await
        .expect("release manual CI graph")
    );
    assert_eq!(
        rg_db::ops::pipeline_ops::get_job(db, manual_job.id)
            .await
            .expect("read released manual job")
            .expect("manual job exists")
            .status,
        "pending"
    );
    assert_eq!(
        rg_db::ops::pipeline_ops::get_stage_by_id(db, manual_stage.id)
            .await
            .expect("read released manual stage")
            .expect("manual stage exists")
            .status,
        "pending"
    );
    assert_eq!(
        rg_db::ops::pipeline_ops::get_pipeline(db, manual_pipeline.id)
            .await
            .expect("read released manual pipeline")
            .expect("manual pipeline exists")
            .status,
        "pending"
    );

    assert!(
        rg_db::ops::pipeline_ops::assign_job(db, manual_job.id, runner.id)
            .await
            .expect("assign manual job to the runner")
    );
    let assigned_manual_job = rg_db::ops::pipeline_ops::get_job(db, manual_job.id)
        .await
        .expect("read assigned manual job")
        .expect("manual job exists");
    assert_eq!(assigned_manual_job.attempt, 1);
    let start = || async {
        rg_db::ops::pipeline_ops::start_runner_job(
            db,
            &assigned_manual_job,
            chrono::Utc::now().naive_utc(),
        )
        .await
        .expect("start the assigned manual job")
    };
    assert!(start().await);
    let running = rg_db::ops::pipeline_ops::get_pipeline(db, manual_pipeline.id)
        .await
        .expect("read started manual pipeline")
        .expect("manual pipeline exists");
    assert_eq!(running.status, "running");
    assert!(running.started_at.is_some());
    assert_eq!(
        rg_db::ops::pipeline_ops::get_stage_by_id(db, manual_stage.id)
            .await
            .expect("read started manual stage")
            .expect("manual stage exists")
            .status,
        "running"
    );
    // A runner that did not hear the answer starts again.
    assert!(start().await);
    assert_eq!(
        rg_db::ops::runner_ops::find_by_id(db, runner.id)
            .await
            .expect("read the CI graph runner")
            .expect("CI graph runner exists")
            .status,
        "busy"
    );
    let finished = rg_db::ops::pipeline_ops::finish_runner_job(
        db,
        runner.id,
        &assigned_manual_job,
        "success",
        Some(0),
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .expect("finish the CI graph transaction");
    assert!(finished.job_settled);
    assert_eq!(
        finished
            .completed_pipeline
            .as_ref()
            .map(|pipeline| pipeline.status.as_str()),
        Some("success")
    );
    assert_eq!(
        rg_db::ops::runner_ops::find_by_id(db, runner.id)
            .await
            .expect("read finished CI graph runner")
            .expect("CI graph runner exists")
            .status,
        "online"
    );

    exercise_lost_runner_job_contract(db, repo.id, runner.id).await;

    let approval_pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo.id,
        "2222222222222222222222222222222222222222",
        "refs/heads/main",
        "push",
        Some(owner.id),
    )
    .await
    .expect("create approval CI pipeline");
    let approval_stage =
        rg_db::ops::pipeline_ops::create_stage(db, approval_pipeline.id, "approval", 0)
            .await
            .expect("create approval CI stage");
    let approval_job = rg_db::ops::pipeline_ops::create_job(
        db,
        approval_stage.id,
        "approval",
        "true",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("create approval CI job");
    rg_db::ops::pipeline_ops::update_job_result(
        db,
        approval_job.id,
        "waiting_approval",
        None,
        None,
        None,
        None,
    )
    .await
    .expect("gate approval job");
    rg_db::ops::pipeline_ops::update_stage_status(
        db,
        approval_stage.id,
        "waiting_approval",
        None,
        None,
    )
    .await
    .expect("gate approval stage");
    rg_db::ops::pipeline_ops::update_pipeline_status(
        db,
        approval_pipeline.id,
        "waiting_approval",
        None,
        None,
    )
    .await
    .expect("gate approval pipeline");
    let released = rg_db::ops::pipeline_ops::release_approved_job_and_resume_approval_chain(
        db,
        approval_pipeline.id,
        approval_stage.id,
        approval_job.id,
    )
    .await
    .expect("release approval CI graph");
    assert_eq!(
        released,
        rg_db::ops::pipeline_ops::ApprovalRelease {
            released: true,
            resumed_pipeline: true,
        }
    );
    assert_eq!(
        rg_db::ops::pipeline_ops::get_job(db, approval_job.id)
            .await
            .expect("read released approval job")
            .expect("approval job exists")
            .status,
        "pending"
    );
    assert_eq!(
        rg_db::ops::pipeline_ops::get_stage_by_id(db, approval_stage.id)
            .await
            .expect("read released approval stage")
            .expect("approval stage exists")
            .status,
        "pending"
    );
    assert_eq!(
        rg_db::ops::pipeline_ops::get_pipeline(db, approval_pipeline.id)
            .await
            .expect("read released approval pipeline")
            .expect("approval pipeline exists")
            .status,
        "pending"
    );

    exercise_embedded_ci_graph_transitions(db, repo.id, owner.id, suffix).await;
    exercise_initial_ci_graph_roll_up(db, repo.id, owner.id, suffix).await;
}

/// The in-process runner's own transitions, on the same backend matrix.
///
/// `SELECT ... FOR UPDATE` is the part of these transactions with no SQLite
/// equivalent (SeaQuery omits it there), so "the graph moves as one" is a claim
/// that has to be re-made against a server that really does take the lock —
/// which is what this file exists for. The transitions are the three the
/// embedded runner publishes: a job completion that rolls its parents up, a
/// skipped stage, and a gate pause.
/// The roll-up the request that publishes a graph performs for itself.
///
/// It locks the pipeline and then every one of its stages before writing, and
/// that lock is the half a SQLite-only test cannot answer for: `FOR UPDATE` is
/// what SeaORM emits on PostgreSQL and MySQL and what it drops on SQLite, so
/// the portable shape of `settle_initial_graph` and the gate beside it is only
/// observed here (card_fff21eed27fe).
async fn exercise_initial_ci_graph_roll_up(
    db: &DatabaseConnection,
    repo_id: i64,
    owner_id: i64,
    suffix: &str,
) {
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo_id,
        "4444444444444444444444444444444444444444",
        "refs/heads/main",
        "push",
        Some(owner_id),
    )
    .await
    .expect("create the freshly published pipeline");

    let mut stage_ids = Vec::new();
    for (order, name) in [(0, "build"), (1, "deploy")] {
        let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, name, order)
            .await
            .expect("create a published stage");
        let job = rg_db::ops::pipeline_ops::create_job(
            db,
            stage.id,
            &format!("{name}-excluded{suffix}"),
            "true",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("create a published job");
        rg_db::ops::pipeline_ops::update_job_result(
            db,
            job.id,
            "skipped",
            None,
            None,
            None,
            Some(chrono::Utc::now().naive_utc()),
        )
        .await
        .expect("publish the job as excluded on arrival");
        stage_ids.push(stage.id);
    }

    rg_db::ops::pipeline_ops::settle_initial_graph(db, pipeline.id)
        .await
        .expect("roll a freshly published graph up");
    for stage_id in &stage_ids {
        assert_eq!(
            rg_db::ops::pipeline_ops::get_stage_by_id(db, *stage_id)
                .await
                .expect("read a rolled-up stage")
                .expect("the rolled-up stage exists")
                .status,
            "success",
            "a stage whose every job arrived skipped must get its verdict"
        );
    }
    assert_eq!(
        rg_db::ops::pipeline_ops::get_pipeline(db, pipeline.id)
            .await
            .expect("read the rolled-up pipeline")
            .expect("the rolled-up pipeline exists")
            .status,
        "skipped",
        "the pipeline must end with the stages it owns, and nothing of it ran"
    );

    let gated = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo_id,
        "5555555555555555555555555555555555555555",
        "refs/heads/main",
        "push",
        Some(owner_id),
    )
    .await
    .expect("create the pipeline whose first stage is gated");
    let gated_stage = rg_db::ops::pipeline_ops::create_stage(db, gated.id, "release", 0)
        .await
        .expect("create the gated stage");
    let gated_job = rg_db::ops::pipeline_ops::create_job(
        db,
        gated_stage.id,
        &format!("hold{suffix}"),
        "true",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("create the gated job");
    rg_db::ops::pipeline_ops::update_job_result(db, gated_job.id, "manual", None, None, None, None)
        .await
        .expect("park the job on its manual gate");

    assert!(
        rg_db::ops::pipeline_ops::pause_initial_stage_at_manual(db, gated.id, gated_stage.id)
            .await
            .expect("park the first stage of an external-runner pipeline"),
        "the gate the job declares must reach the graph"
    );
    for (level, status) in [
        (
            "stage",
            rg_db::ops::pipeline_ops::get_stage_by_id(db, gated_stage.id)
                .await
                .expect("read the gated stage")
                .expect("the gated stage exists")
                .status,
        ),
        (
            "pipeline",
            rg_db::ops::pipeline_ops::get_pipeline(db, gated.id)
                .await
                .expect("read the gated pipeline")
                .expect("the gated pipeline exists")
                .status,
        ),
    ] {
        assert_eq!(status, "manual", "the published {level} left its gate");
    }
}

async fn exercise_embedded_ci_graph_transitions(
    db: &DatabaseConnection,
    repo_id: i64,
    owner_id: i64,
    suffix: &str,
) {
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo_id,
        "3333333333333333333333333333333333333333",
        "refs/heads/main",
        "push",
        Some(owner_id),
    )
    .await
    .expect("create embedded CI pipeline");
    let first_stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "build", 0)
        .await
        .expect("create embedded build stage");
    let second_stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "deploy", 1)
        .await
        .expect("create embedded deploy stage");
    let build_job = rg_db::ops::pipeline_ops::create_job(
        db,
        first_stage.id,
        &format!("build{suffix}"),
        "true",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("create embedded build job");
    let deploy_job = rg_db::ops::pipeline_ops::create_job(
        db,
        second_stage.id,
        &format!("deploy{suffix}"),
        "true",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("create embedded deploy job");
    rg_db::ops::pipeline_ops::update_job_result(
        db,
        deploy_job.id,
        "manual",
        None,
        None,
        None,
        None,
    )
    .await
    .expect("leave the embedded deploy job to a person");
    rg_db::ops::pipeline_ops::update_pipeline_status(db, pipeline.id, "running", None, None)
        .await
        .expect("start embedded pipeline");
    rg_db::ops::pipeline_ops::update_stage_status(db, first_stage.id, "running", None, None)
        .await
        .expect("start embedded build stage");
    assert!(
        rg_db::ops::pipeline_ops::start_job_if_active(db, build_job.id, None)
            .await
            .expect("start embedded build job")
    );

    let finished = rg_db::ops::pipeline_ops::finish_embedded_job(
        db,
        pipeline.id,
        first_stage.id,
        build_job.id,
        "success",
        Some(0),
        Some("embedded build log"),
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .expect("finish the embedded build job");
    assert!(finished.job_settled);
    assert_eq!(
        finished.stage_status.as_deref(),
        Some("success"),
        "the completion that finished the stage must carry its roll-up"
    );
    assert_eq!(
        finished.pipeline_status, None,
        "a pipeline with a stage still to run must not be rolled up"
    );

    assert!(rg_db::ops::pipeline_ops::pause_embedded_stage_at_gate(
        db,
        pipeline.id,
        second_stage.id,
        "manual",
    )
    .await
    .expect("park the embedded deploy stage on its gate"));
    for (level, status) in [
        (
            "stage",
            rg_db::ops::pipeline_ops::get_stage_by_id(db, second_stage.id)
                .await
                .expect("read parked embedded stage")
                .expect("parked embedded stage exists")
                .status,
        ),
        (
            "pipeline",
            rg_db::ops::pipeline_ops::get_pipeline(db, pipeline.id)
                .await
                .expect("read parked embedded pipeline")
                .expect("parked embedded pipeline exists")
                .status,
        ),
    ] {
        assert_eq!(status, "manual", "the embedded {level} left its gate");
    }

    assert!(
        rg_db::ops::pipeline_ops::skip_embedded_stage(db, pipeline.id, second_stage.id)
            .await
            .expect("skip the embedded deploy stage")
            .stage_settled
    );
    assert_eq!(
        rg_db::ops::pipeline_ops::get_job(db, deploy_job.id)
            .await
            .expect("read skipped embedded job")
            .expect("skipped embedded job exists")
            .status,
        "skipped",
        "the stage was skipped over a job that never learned about it"
    );
    assert_eq!(
        rg_db::ops::pipeline_ops::get_pipeline(db, pipeline.id)
            .await
            .expect("read finished embedded pipeline")
            .expect("finished embedded pipeline exists")
            .status,
        "success",
        "skipping the last stage is what finishes the embedded run"
    );

    assert!(
        !rg_db::ops::pipeline_ops::settle_embedded_stage(
            db,
            pipeline.id,
            first_stage.id,
            "failed",
            Some(chrono::Utc::now().naive_utc()),
        )
        .await
        .expect("a refused stage verdict is an answer, not an error")
        .stage_settled,
        "a settled stage must not be rewritten by a late runner verdict"
    );
}

async fn exercise_ci_secret_update_contract(db: &DatabaseConnection, repo_id: i64, actor_id: i64) {
    let created = rg_db::ops::ci_secret_ops::upsert(
        db,
        repo_id,
        None,
        "PORTABLE_DEPLOY_TOKEN",
        "ciphertext-initial",
        actor_id,
    )
    .await
    .expect("create the smoke-test CI secret")
    .expect("a first PUT creates the CI secret");
    let updated = rg_db::ops::ci_secret_ops::upsert(
        db,
        repo_id,
        None,
        "PORTABLE_DEPLOY_TOKEN",
        "ciphertext-rotated",
        actor_id,
    )
    .await
    .expect("update the smoke-test CI secret")
    .expect("the observed CI secret still exists");
    assert_eq!(updated.id, created.id);
    assert_eq!(updated.encrypted_value, "ciphertext-rotated");

    let unchanged = rg_db::ops::ci_secret_ops::update_existing(
        db,
        updated.id,
        repo_id,
        &updated.encrypted_value,
        updated.updated_at,
    )
    .await
    .expect("repeat an unchanged CI secret update")
    .expect("a MySQL zero-change result is not a missing row");
    assert_eq!(unchanged.id, updated.id);

    let key = rg_core::auth::encryption::derive_key("portable-ci-secret-test-key");
    let maximum = "x".repeat(65_536);
    let encrypted = rg_core::auth::encryption::encrypt(&maximum, &key).unwrap();
    assert!(
        encrypted.len() > 65_535,
        "ciphertext must exceed MySQL TEXT"
    );
    let stored = rg_db::ops::ci_secret_ops::upsert(
        db,
        repo_id,
        None,
        "PORTABLE_DEPLOY_TOKEN",
        &encrypted,
        actor_id,
    )
    .await
    .expect("store the maximum CI secret ciphertext")
    .expect("the CI secret still exists");
    let reread = rg_db::ops::ci_secret_ops::find_by_repo_and_name(
        db,
        repo_id,
        None,
        "PORTABLE_DEPLOY_TOKEN",
    )
    .await
    .expect("read the maximum CI secret")
    .expect("the maximum CI secret exists");
    assert_eq!(reread.id, stored.id);
    assert_eq!(
        rg_core::auth::encryption::decrypt(&reread.encrypted_value, &key).unwrap(),
        maximum
    );

    assert!(rg_db::ops::ci_secret_ops::delete_by_repo_and_name(
        db,
        None,
        repo_id,
        None,
        "PORTABLE_DEPLOY_TOKEN",
    )
    .await
    .expect("delete the smoke-test CI secret"));
    assert!(
        rg_db::ops::ci_secret_ops::update_existing(
            db,
            updated.id,
            repo_id,
            "ciphertext-too-late",
            chrono::Utc::now(),
        )
        .await
        .expect("a deleted CI secret is an outcome, not a database error")
        .is_none(),
        "the losing update must not recreate the deleted CI secret"
    );
}

async fn exercise_commit_status_parent_delete_contract(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
) {
    let now = chrono::Utc::now();
    let created = rg_db::ops::commit_status_ops::create_or_update(
        db,
        repo_id,
        "portable-status-sha",
        "portable/status",
        rg_db::entities::commit_status::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            sha: Set("portable-status-sha".to_string()),
            state: Set("pending".to_string()),
            context: Set("portable/status".to_string()),
            description: Set(Some("portable initial report".to_string())),
            target_url: Set(None),
            creator_id: Set(Some(actor_id)),
            created_at: Set(now),
            updated_at: Set(now),
        },
    )
    .await
    .expect("create the portable commit status")
    .expect("the portable repository exists");
    let updated = rg_db::ops::commit_status_ops::create_or_update(
        db,
        repo_id,
        "portable-status-sha",
        "portable/status",
        rg_db::entities::commit_status::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            sha: Set("portable-status-sha".to_string()),
            state: Set("success".to_string()),
            context: Set("portable/status".to_string()),
            description: Set(Some("portable updated report".to_string())),
            target_url: Set(None),
            creator_id: Set(Some(actor_id)),
            created_at: Set(now),
            updated_at: Set(chrono::Utc::now()),
        },
    )
    .await
    .expect("repeat the portable commit status")
    .expect("the observed status still exists");
    assert_eq!(updated.id, created.id);
    assert_eq!(updated.state, "success");

    let unchanged: rg_db::entities::commit_status::ActiveModel = updated.clone().into();
    let unchanged = rg_db::ops::commit_status_ops::update_existing(db, updated.clone(), unchanged)
        .await
        .expect("repeat an unchanged commit status update")
        .expect("a MySQL zero-change result is not a missing row");
    assert_eq!(unchanged.id, updated.id);

    rg_db::entities::repository::Entity::delete_by_id(repo_id)
        .exec(db)
        .await
        .expect("delete the portable commit-status repository");
    let mut too_late: rg_db::entities::commit_status::ActiveModel = updated.clone().into();
    too_late.state = Set("error".to_string());
    too_late.description = Set(Some("must not resurrect".to_string()));
    too_late.updated_at = Set(chrono::Utc::now());
    assert!(
        rg_db::ops::commit_status_ops::update_existing(db, updated, too_late)
            .await
            .expect("parent deletion is an outcome, not a database error")
            .is_none(),
        "the losing portable update claimed a status deleted by its parent"
    );
    assert!(
        rg_db::ops::commit_status_ops::list_by_sha(db, repo_id, "portable-status-sha")
            .await
            .expect("look for a resurrected portable status")
            .is_empty()
    );
}

async fn exercise_retention_watch_parent_delete_contract(
    db: &DatabaseConnection,
    deleted_repo_id: i64,
    surviving_repo_id: i64,
    watcher_id: i64,
) {
    let policy =
        rg_db::ops::ci_retention_ops::upsert_policy(db, None, deleted_repo_id, 30, 7, None)
            .await
            .expect("create the portable retention policy")
            .expect("the portable policy repository exists")
            .is;
    let policy = rg_db::ops::ci_retention_ops::apply_policy(db, policy, 30, 7, None)
        .await
        .expect("repeat an unchanged portable policy update")
        .expect("a MySQL zero-change policy result is not a missing row");

    rg_db::ops::repo_watch_ops::set_watch_state(db, watcher_id, deleted_repo_id, "watching")
        .await
        .expect("create the portable repository-cascade watch")
        .expect("both watch parents exist");
    let repository_watch = rg_db::entities::repo_watch::Entity::find()
        .filter(rg_db::entities::repo_watch::Column::UserId.eq(watcher_id))
        .filter(rg_db::entities::repo_watch::Column::RepoId.eq(deleted_repo_id))
        .one(db)
        .await
        .expect("read the portable repository-cascade watch")
        .expect("the portable repository-cascade watch exists");
    let repository_watch = rg_db::ops::repo_watch_ops::apply_state(
        db,
        repository_watch,
        "watching",
        chrono::Utc::now(),
    )
    .await
    .expect("repeat an unchanged portable watch update")
    .expect("a MySQL zero-change watch result is not a missing row");

    rg_db::ops::repo_watch_ops::set_watch_state(db, watcher_id, surviving_repo_id, "watching")
        .await
        .expect("create the portable user-cascade watch")
        .expect("both watch parents exist");
    let user_watch = rg_db::entities::repo_watch::Entity::find()
        .filter(rg_db::entities::repo_watch::Column::UserId.eq(watcher_id))
        .filter(rg_db::entities::repo_watch::Column::RepoId.eq(surviving_repo_id))
        .one(db)
        .await
        .expect("read the portable user-cascade watch")
        .expect("the portable user-cascade watch exists");

    rg_db::entities::repository::Entity::delete_by_id(deleted_repo_id)
        .exec(db)
        .await
        .expect("delete the portable policy/watch repository");
    assert!(
        rg_db::ops::ci_retention_ops::apply_policy(db, policy, 90, 14, None)
            .await
            .expect("repository deletion is a policy outcome, not a database error")
            .is_none(),
        "the losing portable update claimed a policy deleted by its repository"
    );
    assert!(
        rg_db::ops::repo_watch_ops::apply_state(
            db,
            repository_watch,
            "ignoring",
            chrono::Utc::now(),
        )
        .await
        .expect("repository deletion is a watch outcome, not a database error")
        .is_none(),
        "the losing portable update claimed a watch deleted by its repository"
    );

    rg_db::entities::user::Entity::delete_by_id(watcher_id)
        .exec(db)
        .await
        .expect("delete the portable watcher");
    assert!(
        rg_db::ops::repo_watch_ops::apply_state(db, user_watch, "ignoring", chrono::Utc::now(),)
            .await
            .expect("user deletion is a watch outcome, not a database error")
            .is_none(),
        "the losing portable update claimed a watch deleted by its user"
    );
    assert!(
        rg_db::ops::repo_ops::find_by_id(db, surviving_repo_id)
            .await
            .expect("read the repository owned by somebody else")
            .is_some(),
        "deleting the watcher deleted somebody else's portable repository"
    );
    assert!(
        rg_db::ops::repo_watch_ops::get_watch_state(db, watcher_id, surviving_repo_id)
            .await
            .expect("look for a resurrected portable watch")
            .is_none()
    );
}

async fn portable_merge_queue_pr(
    db: &DatabaseConnection,
    repo_id: i64,
    author_id: i64,
    number: i64,
) -> rg_db::entities::pull_request::Model {
    let now = chrono::Utc::now();
    rg_db::entities::pull_request::ActiveModel {
        repo_id: Set(repo_id),
        number: Set(number),
        title: Set(format!("portable merge queue PR {number}")),
        state: Set("open".to_string()),
        is_draft: Set(false),
        auto_merge_enabled: Set(false),
        author_id: Set(author_id),
        head_branch: Set(format!("portable-feature-{number}")),
        head_sha: Set(Some("a".repeat(40))),
        base_branch: Set("main".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("create portable merge-queue pull request")
}

/// What a pass writes about an entry that breaks, against the time and the head
/// as the backend gives them back.
async fn exercise_failing_queue_entry_contract(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
) {
    use rg_db::ops::merge_queue_ops;
    let pr = portable_merge_queue_pr(db, repo_id, actor_id, 3).await;
    let head = pr.head_sha.as_deref();
    let fresh = merge_queue_ops::enqueue(db, repo_id, pr.id, actor_id, "merge")
        .await
        .expect("enqueue the portable failing fixture")
        .expect("the portable parents remain live");
    let other = "b".repeat(40);
    assert!(
        !merge_queue_ops::note_failure(db, &fresh, Some(&other))
            .await
            .expect("note a failure on another head"),
        "a failure on another head was counted"
    );
    assert!(merge_queue_ops::note_failure(db, &fresh, head)
        .await
        .expect("note a failure"));
    let failing = merge_queue_ops::find_by_pr(db, pr.id)
        .await
        .expect("read the portable failing entry")
        .expect("the entry stays");
    assert!(failing.failing_since.is_some());
    assert!(
        !merge_queue_ops::give_up(db, &fresh, head, "portable")
            .await
            .expect("give up as read before the failure"),
        "an entry was given up on an old reading"
    );
    assert!(
        !merge_queue_ops::give_up(db, &failing, Some(&other), "portable")
            .await
            .expect("give up on another head"),
        "an entry was given up for another head"
    );
    assert!(merge_queue_ops::forget_failure(db, &failing, head)
        .await
        .expect("forget the failure"));
    assert!(
        !merge_queue_ops::give_up(db, &failing, head, "portable")
            .await
            .expect("give up after the failure was forgotten"),
        "an entry was given up over a failure that ended"
    );
    assert!(merge_queue_ops::note_failure(db, &fresh, head)
        .await
        .expect("note another failure"));
    let failing = merge_queue_ops::find_by_pr(db, pr.id)
        .await
        .expect("read the portable entry again")
        .expect("the entry stays");
    assert!(merge_queue_ops::give_up(db, &failing, head, "portable")
        .await
        .expect("give up the entry as it is"));
    let failed = merge_queue_ops::find_by_pr(db, pr.id)
        .await
        .expect("read the given up entry")
        .expect("the entry stays");
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.failure_reason.as_deref(), Some("portable"));
}

/// An entry a pass has claimed is given back to the queue, unless the head was
/// moved without consent meanwhile: it is canceled then, for the reason of the move.
async fn exercise_released_queue_entry_contract(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
) {
    use rg_db::ops::{
        merge_queue_ops::{self, Released},
        pull_request_ops,
    };
    let pr = portable_merge_queue_pr(db, repo_id, actor_id, 4).await;
    let entry = merge_queue_ops::enqueue(db, repo_id, pr.id, actor_id, "merge")
        .await
        .expect("enqueue the portable released fixture")
        .expect("the portable parents remain live");
    let status = || async {
        let entry = merge_queue_ops::find_by_pr(db, pr.id)
            .await
            .expect("read the portable released entry")
            .expect("the entry stays");
        (entry.status, entry.failure_reason)
    };

    // One whose merge was cut short remembers that until it is given back otherwise.
    let mut began = None;
    for cut_short in [true, true, false, false] {
        assert!(merge_queue_ops::claim(db, entry.id, entry.attempt_number)
            .await
            .expect("claim the portable entry"));
        let running = merge_queue_ops::find_by_pr(db, pr.id)
            .await
            .expect("read the claimed entry")
            .expect("the entry stays");
        assert!(running.started_at.is_some());
        assert_eq!(running.failing_since, began);
        merge_queue_ops::release(db, entry.id, entry.attempt_number, cut_short)
            .await
            .expect("release the portable entry");
        began = running.started_at.filter(|_| cut_short);
    }

    for withdrawn in [false, true] {
        assert!(merge_queue_ops::claim(db, entry.id, entry.attempt_number)
            .await
            .expect("claim the portable entry"));
        if withdrawn {
            let moved = pull_request_ops::move_open_head_without_consent(
                db,
                pr.id,
                pr.head_sha.as_deref(),
                Some(&"b".repeat(40)),
                "portable",
            )
            .await
            .expect("move the head without consent")
            .expect("nobody else moved the head");
            assert!(moved.queue_entry.is_none(), "a running entry was canceled");
        }
        let released = merge_queue_ops::release(db, entry.id, entry.attempt_number, false)
            .await
            .expect("release the portable entry");
        if withdrawn {
            let Released::Canceled(canceled) = released else {
                panic!("an entry without consent was {released:?}");
            };
            assert_eq!(canceled.failure_reason.as_deref(), Some("portable"));
            assert_eq!(status().await, ("canceled".to_string(), None));
        } else {
            assert!(matches!(released, Released::Queued), "{released:?}");
            assert_eq!(status().await, ("queued".to_string(), None));
        }
    }
    assert!(matches!(
        merge_queue_ops::release(db, entry.id, entry.attempt_number, false)
            .await
            .expect("release a finished entry"),
        Released::NotHeld
    ));
}

/// W15S-R1 and W15S-R2: whether a job of a merge group may be let go on, by the
/// work that failed beside it and by the entry of the queue.
async fn exercise_merge_group_gate_contract(db: &DatabaseConnection, repo_id: i64, actor_id: i64) {
    use rg_db::ops::{merge_queue_ops, pipeline_ops};

    let pr = portable_merge_queue_pr(db, repo_id, actor_id, 11).await;
    let entry = merge_queue_ops::enqueue(db, repo_id, pr.id, actor_id, "merge")
        .await
        .expect("enqueue the portable gated fixture")
        .expect("the portable parents remain live");
    let sha = "c".repeat(40);
    let pipeline_id = pipeline_ops::create_pipeline(
        db,
        repo_id,
        &sha,
        &format!("refs/merge-queue/{}", entry.id),
        pipeline_ops::MERGE_GROUP_TRIGGER,
        None,
    )
    .await
    .expect("create the pipeline of a merge group")
    .id;
    let stage_id = pipeline_ops::create_stage(db, pipeline_id, "build", 0)
        .await
        .expect("create the stage of a merge group")
        .id;
    let mut jobs = Vec::new();
    for (name, allowed, status) in [
        ("allowed", true, "failed"),
        ("test", false, "success"),
        ("deploy", false, "manual"),
    ] {
        let job_id = pipeline_ops::create_job(
            db,
            stage_id,
            name,
            "true",
            None,
            None,
            None,
            None,
            None,
            None,
            allowed,
            None,
            (status == "manual").then_some("manual"),
            None,
        )
        .await
        .expect("create a job of a merge group")
        .id;
        pipeline_ops::update_job_result(db, job_id, status, None, None, None, None)
            .await
            .expect("settle a job of a merge group");
        jobs.push(job_id);
    }
    pipeline_ops::update_stage_status(db, stage_id, "manual", None, None)
        .await
        .expect("park the stage of a merge group");
    pipeline_ops::update_pipeline_status(db, pipeline_id, "manual", None, None)
        .await
        .expect("park the pipeline of a merge group");
    let play = || {
        pipeline_ops::play_manual_job_and_resume_pipeline_chain(db, pipeline_id, stage_id, jobs[2])
    };
    let refused = |played: anyhow::Result<bool>| {
        played.is_err_and(|error| error.is::<pipeline_ops::MergeGroupOver>())
    };

    assert!(refused(play().await), "no entry names the pipeline");
    assert!(merge_queue_ops::set_merge_group(
        db,
        entry.id,
        entry.attempt_number,
        &sha,
        &sha,
        &sha,
        pipeline_id,
    )
    .await
    .expect("name the pipeline"));
    let settle = |status: &'static str| {
        pipeline_ops::update_job_result(db, jobs[1], status, None, None, None, None)
    };
    settle("failed").await.expect("fail a job of a merge group");
    assert!(refused(play().await), "a job of the group has failed");
    settle("success")
        .await
        .expect("pass a job of a merge group");
    assert!(play().await.expect("play a job of a sound merge group"));
}

async fn exercise_auto_merge_attempt_contract(
    db: &DatabaseConnection,
    owner: &rg_db::entities::user::Model,
    repo: &rg_db::entities::repository::Model,
) {
    use rg_db::ops::pull_request_ops;
    let pr = portable_merge_queue_pr(db, repo.id, owner.id, 9).await;
    let enabled = rg_core::pull_request::enable_auto_merge(
        db,
        // It is in no queue that it could leave a ref of.
        std::path::Path::new("no-repositories"),
        repo.id,
        pr.number,
        rg_core::pull_request::MergeStrategy::Merge,
        owner.id,
        pr.head_sha.as_deref(),
    )
    .await
    .expect("enable using the backend's timestamp precision");
    let stored = pull_request_ops::find_by_id(db, pr.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(enabled.auto_merge_enabled_at, stored.auto_merge_enabled_at);
    let waiting = || async {
        let mut waiting = pull_request_ops::list_waiting_auto_merges(db)
            .await
            .expect("list the auto-merges that wait");
        waiting.retain(|(id, _)| *id == pr.id);
        waiting
    };
    assert_eq!(waiting().await, [(pr.id, stored.updated_at)]);
    let stands = || async {
        pull_request_ops::auto_merge_stands(db, &enabled)
            .await
            .expect("look whether the auto-merge stands")
    };
    assert!(stands().await);
    let claim = || async {
        pull_request_ops::claim_merge(db, pr.id, "merge", Some(&enabled), |_| Vec::new())
            .await
            .expect("claim the merge of an auto-merge")
    };
    assert!(claim().await);
    pull_request_ops::restore_merge_claim(db, pr.id)
        .await
        .expect("give the claim back");
    assert!(pull_request_ops::clear_auto_merge_attempt(db, &enabled)
        .await
        .unwrap());
    assert!(!stands().await);
    assert!(!claim().await, "what was called off is not merged");
    assert!(waiting().await.is_empty(), "it was called off");
    let cleared = pull_request_ops::find_by_id(db, pr.id)
        .await
        .unwrap()
        .unwrap();
    assert!(!cleared.auto_merge_enabled);
    assert!(cleared.auto_merge_enabled_at.is_none());
    assert!(cleared.auto_merge_strategy.is_none());
    assert!(cleared.auto_merge_enabled_by_id.is_none());
    assert!(!pull_request_ops::clear_auto_merge_attempt(db, &enabled)
        .await
        .unwrap());
    let events = rg_db::ops::pr_event_ops::list_by_pr(db, pr.id)
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event_type == "auto_merge_disabled")
            .count(),
        1
    );
}

/// Keep the existing-row enqueue contract honest on backends whose no-op
/// `UPDATE` counts differ. This covers queued/running idempotency, terminal row
/// recycling, stale-attempt fencing, and both parent-cascade outcomes without
/// relying on SQLite-only triggers.
async fn exercise_merge_queue_parent_delete_contract(
    db: &DatabaseConnection,
    pr_delete_repo_id: i64,
    repo_delete_repo_id: i64,
    actor_id: i64,
) {
    let pr = portable_merge_queue_pr(db, pr_delete_repo_id, actor_id, 1).await;
    let first =
        rg_db::ops::merge_queue_ops::enqueue(db, pr_delete_repo_id, pr.id, actor_id, "merge")
            .await
            .expect("enqueue the portable first attempt")
            .expect("the portable parents remain live");
    let queued =
        rg_db::ops::merge_queue_ops::enqueue(db, pr_delete_repo_id, pr.id, actor_id, "squash")
            .await
            .expect("repeat the portable queued enqueue")
            .expect("a backend no-op update is not absence");
    assert_eq!(queued.id, first.id);
    assert_eq!(queued.attempt_number, first.attempt_number);
    assert_eq!(
        queued.strategy, "merge",
        "a live enqueue keeps its strategy"
    );

    assert!(
        rg_db::ops::merge_queue_ops::claim(db, first.id, first.attempt_number)
            .await
            .expect("claim the portable queue attempt")
    );
    let running =
        rg_db::ops::merge_queue_ops::enqueue(db, pr_delete_repo_id, pr.id, actor_id, "rebase")
            .await
            .expect("repeat the portable running enqueue")
            .expect("a running no-op update is not absence");
    assert_eq!(running.status, "running");
    assert_eq!(running.attempt_number, first.attempt_number);

    assert!(rg_db::ops::merge_queue_ops::finish(
        db,
        first.id,
        first.attempt_number,
        "failed",
        Some("portable fixture failure".to_string()),
    )
    .await
    .expect("finish the portable first attempt"));
    let recycled =
        rg_db::ops::merge_queue_ops::enqueue(db, pr_delete_repo_id, pr.id, actor_id, "rebase")
            .await
            .expect("recycle the portable terminal attempt")
            .expect("the portable parents remain live");
    assert_eq!(recycled.id, first.id);
    assert_eq!(recycled.attempt_number, first.attempt_number + 1);
    assert_eq!(recycled.status, "queued");
    assert_eq!(recycled.strategy, "rebase");
    assert!(
        !rg_db::ops::merge_queue_ops::claim(db, first.id, first.attempt_number)
            .await
            .expect("refuse the stale portable attempt"),
        "recycling weakened the attempt fence"
    );

    rg_db::entities::pull_request::Entity::delete_by_id(pr.id)
        .exec(db)
        .await
        .expect("delete the portable pull request");
    assert!(
        rg_db::ops::merge_queue_ops::adopt_existing(
            db,
            recycled,
            actor_id,
            "merge",
            chrono::Utc::now(),
        )
        .await
        .expect("PR deletion is an enqueue outcome, not a database error")
        .is_none(),
        "a stale portable live snapshot survived its PR cascade"
    );

    exercise_failing_queue_entry_contract(db, repo_delete_repo_id, actor_id).await;
    exercise_released_queue_entry_contract(db, repo_delete_repo_id, actor_id).await;
    exercise_merge_group_gate_contract(db, repo_delete_repo_id, actor_id).await;

    let terminal_pr = portable_merge_queue_pr(db, repo_delete_repo_id, actor_id, 2).await;
    let terminal = rg_db::ops::merge_queue_ops::enqueue(
        db,
        repo_delete_repo_id,
        terminal_pr.id,
        actor_id,
        "merge",
    )
    .await
    .expect("enqueue the portable terminal fixture")
    .expect("the portable terminal parents remain live");
    assert!(rg_db::ops::merge_queue_ops::finish(
        db,
        terminal.id,
        terminal.attempt_number,
        "failed",
        Some("portable terminal fixture".to_string()),
    )
    .await
    .expect("finish the portable terminal fixture"));
    let terminal = rg_db::ops::merge_queue_ops::find_by_pr(db, terminal_pr.id)
        .await
        .expect("read the portable terminal snapshot")
        .expect("the portable terminal snapshot exists");
    rg_db::entities::repository::Entity::delete_by_id(repo_delete_repo_id)
        .exec(db)
        .await
        .expect("delete the portable queue repository");
    assert!(
        rg_db::ops::merge_queue_ops::adopt_existing(
            db,
            terminal,
            actor_id,
            "squash",
            chrono::Utc::now(),
        )
        .await
        .expect("repository deletion is an enqueue outcome, not a database error")
        .is_none(),
        "a stale portable terminal snapshot survived its repository cascade"
    );
    assert!(rg_db::ops::merge_queue_ops::find_by_pr(db, terminal_pr.id)
        .await
        .expect("look for a resurrected portable queue entry")
        .is_none());
}

/// The three backend-sensitive outcomes of the cache publication protocol:
/// conflict updates stay whole, stale readers cannot repoint/delete a newer
/// publication, and a real parent deletion is never retried into resurrection.
async fn exercise_ci_cache_eviction_contract(db: &DatabaseConnection, repo_id: i64) {
    // Publications that read the same row, or that there is none: one takes its
    // place, the others are answered with that one, and none ends in a deadlock.
    let mut before: Option<String> = None;
    for round in 0..5 {
        let answers = futures::future::join_all((0..6).map(|job| {
            let before = before.clone();
            async move {
                rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
                    db,
                    repo_id,
                    "portable-cache-race",
                    before.as_deref(),
                    &format!("portable-{round}-{job}.tar"),
                    job,
                    Some(&format!("sha-{round}-{job}")),
                    7,
                    None,
                    None,
                )
                .await
                .expect("a publication beside others of its key")
            }
        }))
        .await;
        let winner = &answers[0];
        assert!(answers
            .iter()
            .all(|answer| answer.file_path == winner.file_path));
        let job = winner.size;
        assert_eq!(winner.file_path, format!("portable-{round}-{job}.tar"));
        assert_eq!(winner.sha256, Some(format!("sha-{round}-{job}")));
        before = Some(winner.file_path.clone());
    }

    let key = "portable-cache-eviction";
    let old = rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
        db,
        repo_id,
        key,
        None,
        "portable-old.tar",
        3,
        Some("portable-old-sha"),
        7,
        None,
        None,
    )
    .await
    .expect("publish the initial portable cache entry");
    let fresh = rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
        db,
        repo_id,
        key,
        Some("portable-old.tar"),
        "portable-fresh.tar",
        5,
        Some("portable-fresh-sha"),
        7,
        None,
        None,
    )
    .await
    .expect("replace the portable cache entry");
    assert_eq!(
        fresh.id, old.id,
        "the conflict update replaced the row identity"
    );
    assert_eq!(fresh.file_path, "portable-fresh.tar");
    assert_eq!(fresh.size, 5);
    assert_eq!(fresh.sha256.as_deref(), Some("portable-fresh-sha"));

    assert!(
        !rg_db::ops::ci_retention_ops::refresh_cache_entry(db, &old, 7)
            .await
            .expect("classify a stale portable cache refresh"),
        "a stale reader pointed the row back at the old publication",
    );

    // Prove that publication identity — not a currently-fresh expiry — keeps a
    // stale eviction from deleting the replacement on every supported backend.
    let mut expired_fresh: rg_db::entities::ci_cache_entry::ActiveModel = fresh.clone().into();
    expired_fresh.expires_at = Set((chrono::Utc::now() - chrono::Duration::days(1)).into());
    let expired_fresh = expired_fresh
        .update(db)
        .await
        .expect("expire the fresh portable cache entry");
    assert!(
        !rg_db::ops::ci_retention_ops::delete_cache_entry_if_expired(db, &old)
            .await
            .expect("classify a stale portable cache eviction"),
        "a stale eviction deleted the fresh publication",
    );
    let current = rg_db::ops::ci_retention_ops::find_cache_entry(db, repo_id, key)
        .await
        .expect("read the fresh portable cache entry")
        .expect("the fresh portable cache entry survives");
    assert_eq!(current.file_path, "portable-fresh.tar");

    // What has expired stays so: the caches of a deleted branch expire at once.
    assert!(
        !rg_db::ops::ci_retention_ops::refresh_cache_entry(db, &expired_fresh, 7)
            .await
            .expect("classify a refresh of an expired portable cache"),
        "a reader brought an expired publication back",
    );
    let mut live: rg_db::entities::ci_cache_entry::ActiveModel = expired_fresh.clone().into();
    live.expires_at = Set((chrono::Utc::now() + chrono::Duration::hours(1)).into());
    live.update(db)
        .await
        .expect("let the portable cache entry live again");
    assert!(
        rg_db::ops::ci_retention_ops::refresh_cache_entry(db, &expired_fresh, 7)
            .await
            .expect("refresh the exact portable publication"),
        "the exact publication was not refreshed",
    );
    assert!(
        !rg_db::ops::ci_retention_ops::delete_cache_entry_if_expired(db, &expired_fresh)
            .await
            .expect("classify the stale post-refresh eviction"),
        "an expired snapshot deleted the same publication after it was refreshed",
    );

    let current = rg_db::ops::ci_retention_ops::find_cache_entry(db, repo_id, key)
        .await
        .expect("read the refreshed portable cache entry")
        .expect("the refreshed portable cache entry survives");
    let mut expired_again: rg_db::entities::ci_cache_entry::ActiveModel = current.into();
    expired_again.expires_at = Set((chrono::Utc::now() - chrono::Duration::days(1)).into());
    let expired_again = expired_again
        .update(db)
        .await
        .expect("expire the portable cache entry again");
    assert!(
        rg_db::ops::ci_retention_ops::delete_cache_entry_if_expired(db, &expired_again)
            .await
            .expect("delete the exact expired portable publication"),
        "the exact expired publication was not deleted",
    );

    rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
        db,
        repo_id,
        key,
        None,
        "portable-after-eviction.tar",
        7,
        Some("portable-after-eviction-sha"),
        7,
        None,
        None,
    )
    .await
    .expect("recreate the cache entry after ordinary eviction");
    rg_db::entities::repository::Entity::delete_by_id(repo_id)
        .exec(db)
        .await
        .expect("delete the portable cache repository");
    assert!(
        rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
            db,
            repo_id,
            key,
            None,
            "portable-must-not-resurrect.tar",
            11,
            Some("portable-must-not-resurrect-sha"),
            7,
            None,
            None,
        )
        .await
        .is_err(),
        "cache upsert recreated a row after repository cascade",
    );
    assert!(
        rg_db::ops::ci_retention_ops::find_cache_entry(db, repo_id, key)
            .await
            .expect("look for a resurrected portable cache entry")
            .is_none(),
        "repository cascade left a cache entry behind",
    );
}

async fn exercise_oauth_account_touch_contract(
    db: &DatabaseConnection,
    user_id: i64,
    suffix: &str,
) {
    let provider = format!("oauth-touch-{suffix}");
    let created = rg_db::ops::oauth_account_ops::link(
        db,
        user_id,
        &provider,
        "portable-subject",
        "portable-user",
        "portable-user@example.invalid",
    )
    .await
    .expect("create the smoke-test OAuth account")
    .expect("the first link remains present");

    let repeated = rg_db::ops::oauth_account_ops::link(
        db,
        user_id,
        &provider,
        "portable-subject",
        "portable-user",
        "portable-user@example.invalid",
    )
    .await
    .expect("converge with the existing smoke-test OAuth account")
    .expect("the existing link remains present");
    assert_eq!(repeated.id, created.id);

    let touched = rg_db::ops::oauth_account_ops::touch_existing(db, created.id)
        .await
        .expect("touch the existing smoke-test OAuth account")
        .expect("the touched OAuth account remains present");
    assert_eq!(touched.id, created.id);

    assert!(
        rg_db::ops::oauth_account_ops::delete_by_id(db, created.id, user_id)
            .await
            .expect("delete the smoke-test OAuth account")
    );
    assert!(
        rg_db::ops::oauth_account_ops::touch_existing(db, created.id)
            .await
            .expect("a deleted OAuth account is an outcome, not a database error")
            .is_none(),
        "the losing touch must not recreate the deleted external identity"
    );
}

async fn exercise_notification_read_contract(db: &DatabaseConnection, user_id: i64) {
    let single = rg_db::ops::notification_ops::create_notification(
        db,
        user_id,
        "smoke",
        "portable single read",
        None,
        None,
    )
    .await
    .expect("create the single-read smoke notification");
    rg_db::ops::notification_ops::create_notification(
        db,
        user_id,
        "smoke",
        "portable batch read",
        None,
        None,
    )
    .await
    .expect("create the batch-read smoke notification");

    assert!(
        rg_db::ops::notification_ops::mark_notification_read_for_user(db, single.id, user_id)
            .await
            .expect("mark one notification read")
    );
    assert!(
        rg_db::ops::notification_ops::mark_notification_read_for_user(db, single.id, user_id)
            .await
            .expect("repeat an unchanged notification read update"),
        "a MySQL zero-change result is still a present notification"
    );
    assert_eq!(
        rg_db::ops::notification_ops::mark_all_read(db, user_id)
            .await
            .expect("mark the remaining unread notification"),
        1
    );
    assert_eq!(
        rg_db::ops::notification_ops::mark_all_read(db, user_id)
            .await
            .expect("repeat the idempotent batch update"),
        0
    );

    assert!(
        rg_db::ops::notification_ops::delete_notification_for_user(db, single.id, user_id)
            .await
            .expect("delete the single-read smoke notification")
    );
    assert!(
        !rg_db::ops::notification_ops::mark_notification_read_for_user(db, single.id, user_id)
            .await
            .expect("a deleted notification is an outcome, not a database error")
    );
}

async fn exercise_ldap_identity_sync_contract(db: &DatabaseConnection, suffix: &str) {
    let provider_name = format!("LDAP Sync Smoke {suffix}");
    let provider_slug = format!("ldap-sync-{suffix}");
    let provider = rg_db::ops::sso_provider_ops::create(
        db,
        None,
        rg_db::ops::sso_provider_ops::SsoProviderInput {
            name: &provider_name,
            slug: &provider_slug,
            provider_type: "ldap",
            enabled: true,
            auto_provision: true,
            ..Default::default()
        },
    )
    .await
    .expect("create the LDAP sync provider");
    let username = format!("ldapsync{suffix}");
    let email = format!("{username}@example.invalid");
    let user = rg_db::ops::user_ops::create_ldap_user(
        db,
        provider.id,
        &username,
        &email,
        Some("Original Directory Name"),
        Some(&username),
    )
    .await
    .expect("create the LDAP sync account");

    let synced = rg_db::ops::user_ops::sync_ldap_identity(
        db,
        user.id,
        provider.id,
        Some("Refreshed Directory Name"),
        Some(&username),
    )
    .await
    .expect("sync the live LDAP identity")
    .expect("the live LDAP identity remains present");
    assert_eq!(
        synced.display_name.as_deref(),
        Some("Refreshed Directory Name")
    );
    assert_eq!(synced.email, email, "LDAP sync rewrote authoritative email");

    assert!(rg_db::ops::user_ops::begin_user_retirement(db, user.id)
        .await
        .expect("claim the LDAP account for retirement"));
    assert!(
        rg_db::ops::user_ops::sync_ldap_identity(
            db,
            user.id,
            provider.id,
            Some("Too Late"),
            Some(&username),
        )
        .await
        .expect("retirement is an outcome, not an LDAP database error")
        .is_none(),
        "LDAP sync accepted an account already claimed for deletion"
    );
    let retiring = rg_db::ops::user_ops::find_by_id(db, user.id)
        .await
        .expect("read the retiring LDAP account")
        .expect("retirement keeps the account row until storage is retired");
    assert_eq!(
        retiring.display_name.as_deref(),
        Some("Refreshed Directory Name"),
        "the refused sync changed a retiring account"
    );

    assert!(rg_db::ops::user_ops::delete_by_id(db, user.id)
        .await
        .expect("finish deleting the LDAP sync account"));
    assert!(
        rg_db::ops::user_ops::sync_ldap_identity(
            db,
            user.id,
            provider.id,
            Some("Still Too Late"),
            Some(&username),
        )
        .await
        .expect("physical deletion is an outcome, not an LDAP database error")
        .is_none(),
        "LDAP sync recreated a physically deleted account"
    );
    assert!(
        rg_db::ops::sso_provider_ops::delete_by_id(db, None, provider.id)
            .await
            .expect("delete the LDAP sync provider")
    );
}

async fn exercise_mfa_account_delete_contract(db: &DatabaseConnection, suffix: &str) {
    let ordinary = rg_db::ops::user_ops::create_user(
        db,
        &format!("mfaordinary{suffix}"),
        &format!("mfaordinary{suffix}@example.invalid"),
        "unused",
        "Portable MFA Lifecycle",
    )
    .await
    .expect("create the ordinary MFA lifecycle account");
    let stored = rg_db::ops::user_ops::stage_pending_totp_secret(db, ordinary.id, "ciphertext")
        .await
        .expect("store the smoke-test TOTP secret")
        .expect("the ordinary MFA account remains open");
    // The setup step writes the pending slot and nothing else: the column the
    // login path verifies against stays empty until a code has proved somebody
    // holds the new secret (card_08400088bb40). The promotion below is one SQL
    // column-to-column copy, which is exactly the kind of statement that can
    // differ between backends — hence checking it here rather than only on
    // SQLite.
    assert_eq!(stored.pending_totp_secret.as_deref(), Some("ciphertext"));
    assert_eq!(
        stored.totp_secret, None,
        "the setup step published a secret nobody has confirmed"
    );
    let codes = vec!["portable-one".to_string(), "portable-two".to_string()];
    let enabled = rg_db::ops::user_ops::enable_mfa_with_backup_codes(db, ordinary.id, &codes)
        .await
        .expect("enable MFA and publish backup codes")
        .expect("the ordinary MFA account remains open");
    assert!(enabled.mfa_enabled);
    let promoted = rg_db::ops::user_ops::find_by_id(db, ordinary.id)
        .await
        .expect("read the account the enrolment armed")
        .expect("the ordinary MFA account remains open");
    assert_eq!(
        promoted.totp_secret.as_deref(),
        Some("ciphertext"),
        "enrolment did not promote the staged secret into the live column"
    );
    assert_eq!(
        promoted.pending_totp_secret, None,
        "a promoted secret is still offered as an enrolment in flight"
    );
    let disabled = rg_db::ops::user_ops::disable_mfa(db, ordinary.id)
        .await
        .expect("disable MFA and revoke backup codes")
        .expect("the ordinary MFA account remains open");
    assert!(!disabled.mfa_enabled);
    assert_eq!(disabled.totp_secret, None);
    assert_eq!(disabled.pending_totp_secret, None);
    assert!(rg_db::ops::mfa_backup_code_ops::list_codes(db, ordinary.id)
        .await
        .expect("list codes after ordinary MFA disable")
        .is_empty());

    let setup_target = rg_db::ops::user_ops::create_user(
        db,
        &format!("mfasetupgone{suffix}"),
        &format!("mfasetupgone{suffix}@example.invalid"),
        "unused",
        "Portable Retiring MFA Setup",
    )
    .await
    .expect("create the retiring MFA setup account");
    assert!(
        rg_db::ops::user_ops::begin_user_retirement(db, setup_target.id)
            .await
            .expect("claim the MFA setup account for retirement")
    );
    assert!(
        rg_db::ops::user_ops::stage_pending_totp_secret(db, setup_target.id, "too-late")
            .await
            .expect("retirement is an outcome, not a TOTP database error")
            .is_none(),
        "TOTP setup accepted an account already claimed for deletion"
    );
    assert!(rg_db::ops::user_ops::delete_by_id(db, setup_target.id)
        .await
        .expect("finish deleting the MFA setup account"));
    assert!(
        rg_db::ops::user_ops::stage_pending_totp_secret(db, setup_target.id, "still-too-late")
            .await
            .expect("physical deletion is an outcome, not a TOTP database error")
            .is_none()
    );

    let enable_target = rg_db::ops::user_ops::create_user(
        db,
        &format!("mfaenablegone{suffix}"),
        &format!("mfaenablegone{suffix}@example.invalid"),
        "unused",
        "Portable Retiring MFA Enable",
    )
    .await
    .expect("create the retiring MFA enable account");
    assert!(
        rg_db::ops::user_ops::begin_user_retirement(db, enable_target.id)
            .await
            .expect("claim the MFA enable account for retirement")
    );
    assert!(
        rg_db::ops::user_ops::enable_mfa_with_backup_codes(db, enable_target.id, &codes)
            .await
            .expect("retirement is an outcome, not an MFA enable database error")
            .is_none(),
        "MFA enable accepted an account already claimed for deletion"
    );
    assert!(
        rg_db::ops::mfa_backup_code_ops::list_codes(db, enable_target.id)
            .await
            .expect("list codes after refused MFA enable")
            .is_empty(),
        "the refused MFA enable published recovery credentials"
    );

    let disable_target = rg_db::ops::user_ops::create_user(
        db,
        &format!("mfadisablegone{suffix}"),
        &format!("mfadisablegone{suffix}@example.invalid"),
        "unused",
        "Portable Retiring MFA Disable",
    )
    .await
    .expect("create the retiring MFA disable account");
    rg_db::ops::user_ops::enable_mfa_with_backup_codes(db, disable_target.id, &codes)
        .await
        .expect("seed the MFA disable account")
        .expect("the MFA disable account is open before retirement");
    assert!(
        rg_db::ops::user_ops::begin_user_retirement(db, disable_target.id)
            .await
            .expect("claim the MFA disable account for retirement")
    );
    assert!(
        rg_db::ops::user_ops::disable_mfa(db, disable_target.id)
            .await
            .expect("retirement is an outcome, not an MFA disable database error")
            .is_none(),
        "MFA disable accepted an account already claimed for deletion"
    );
    let retiring = rg_db::ops::user_ops::find_by_id(db, disable_target.id)
        .await
        .expect("read the retiring MFA disable account")
        .expect("retirement keeps the account row until storage is retired");
    assert!(
        retiring.mfa_enabled,
        "the refused MFA disable changed the flag"
    );
    assert_eq!(
        rg_db::ops::mfa_backup_code_ops::list_codes(db, disable_target.id)
            .await
            .expect("list codes after refused MFA disable")
            .len(),
        codes.len(),
        "the refused MFA disable partially revoked recovery credentials"
    );
    assert!(rg_db::ops::user_ops::delete_by_id(db, disable_target.id)
        .await
        .expect("finish deleting the MFA disable account"));
    assert!(rg_db::ops::user_ops::disable_mfa(db, disable_target.id)
        .await
        .expect("physical deletion is an outcome, not an MFA disable database error")
        .is_none());
    assert!(
        rg_db::ops::mfa_backup_code_ops::list_codes(db, disable_target.id)
            .await
            .expect("list codes after account deletion")
            .is_empty(),
        "backup credentials outlived the deleted account"
    );
}

async fn exercise_password_reset_account_delete_contract(db: &DatabaseConnection, suffix: &str) {
    async fn issue(
        db: &DatabaseConnection,
        user_id: i64,
        raw: &str,
    ) -> rg_db::entities::password_reset_token::Model {
        use sha2::Digest;

        let hash = hex::encode(sha2::Sha256::digest(raw.as_bytes()));
        rg_db::ops::password_reset_token_ops::create(
            db,
            user_id,
            &hash,
            chrono::Utc::now() + chrono::Duration::minutes(15),
        )
        .await
        .expect("issue portable password-reset token")
    }

    let ordinary = rg_db::ops::user_ops::create_user(
        db,
        &format!("resetordinary{suffix}"),
        &format!("resetordinary{suffix}@example.invalid"),
        "old-portable-hash",
        "Portable Password Reset",
    )
    .await
    .expect("create ordinary password-reset account");
    let ordinary_token = issue(db, ordinary.id, &format!("ordinary-reset-{suffix}")).await;
    let completed = rg_db::ops::password_reset_token_ops::complete_password_reset(
        db,
        ordinary_token.id,
        ordinary.id,
        "new-portable-hash",
    )
    .await
    .expect("complete portable password reset")
    .expect("ordinary password reset was refused");
    assert_eq!(completed.password_hash, "new-portable-hash");
    assert_eq!(completed.session_version, ordinary.session_version + 1);
    assert!(
        rg_db::ops::password_reset_token_ops::find_by_hash(db, &ordinary_token.token_hash)
            .await
            .expect("read completed portable reset token")
            .is_none(),
        "completed reset left a sibling token alive"
    );

    let retiring = rg_db::ops::user_ops::create_user(
        db,
        &format!("resetretiring{suffix}"),
        &format!("resetretiring{suffix}@example.invalid"),
        "retiring-old-hash",
        "Portable Retiring Password Reset",
    )
    .await
    .expect("create retiring password-reset account");
    let retiring_token = issue(db, retiring.id, &format!("retiring-reset-{suffix}")).await;
    assert!(rg_db::ops::user_ops::begin_user_retirement(db, retiring.id)
        .await
        .expect("claim portable password-reset account for retirement"));
    assert!(
        rg_db::ops::password_reset_token_ops::complete_password_reset(
            db,
            retiring_token.id,
            retiring.id,
            "must-not-land",
        )
        .await
        .expect("retirement is an outcome, not a password-reset database error")
        .is_none(),
        "password reset accepted a retiring account"
    );
    let stored = rg_db::ops::user_ops::find_by_id(db, retiring.id)
        .await
        .expect("read portable retiring reset account")
        .expect("retirement keeps the account row until storage is retired");
    assert_eq!(stored.password_hash, "retiring-old-hash");
    assert_eq!(stored.session_version, retiring.session_version);
    let stored_token =
        rg_db::ops::password_reset_token_ops::find_by_hash(db, &retiring_token.token_hash)
            .await
            .expect("read refused portable reset token")
            .expect("refused portable reset deleted its token");
    assert!(!stored_token.used, "refused portable reset spent its token");

    assert!(rg_db::ops::user_ops::delete_by_id(db, retiring.id)
        .await
        .expect("finish portable password-reset account deletion"));
    assert!(
        rg_db::ops::password_reset_token_ops::complete_password_reset(
            db,
            retiring_token.id,
            retiring.id,
            "still-must-not-land",
        )
        .await
        .expect("physical deletion is an outcome, not a password-reset database error")
        .is_none(),
        "password reset accepted a physically deleted account"
    );
}

async fn exercise_package_version_yank_contract(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
    suffix: &str,
) {
    let registry = rg_db::ops::package_registry_ops::find_or_create(db, repo_id, "cargo")
        .await
        .expect("create the smoke-test package registry");
    let package = rg_db::ops::package_ops::create(
        db,
        registry.id,
        actor_id,
        &format!("yank-smoke-{suffix}"),
        None,
        None,
        None,
    )
    .await
    .expect("create the smoke-test package");
    let version = rg_db::ops::package_version_ops::create(
        db,
        package.id,
        "1.0.0",
        None,
        Some("1.0.0"),
        None,
        0,
        None,
        Some(actor_id),
    )
    .await
    .expect("create the smoke-test package version");

    let yanked = rg_db::ops::package_version_ops::set_yanked(db, version.id, true)
        .await
        .expect("yank the smoke-test package version")
        .expect("the smoke-test package version still exists");
    assert!(yanked.is_yanked);
    let unchanged = rg_db::ops::package_version_ops::set_yanked(db, version.id, true)
        .await
        .expect("repeat an unchanged package version yank")
        .expect("a MySQL zero-change result is not a missing package version");
    assert!(unchanged.is_yanked);
    let unyanked = rg_db::ops::package_version_ops::set_yanked(db, version.id, false)
        .await
        .expect("unyank the smoke-test package version")
        .expect("the smoke-test package version still exists");
    assert!(!unyanked.is_yanked);

    assert_eq!(
        rg_db::ops::package_version_ops::delete_by_id(db, version.id)
            .await
            .expect("delete the smoke-test package version"),
        1
    );
    assert!(
        rg_db::ops::package_version_ops::set_yanked(db, version.id, true)
            .await
            .expect("a deleted package version is an outcome, not a database error")
            .is_none(),
        "the losing yank must not recreate the deleted package version"
    );
}

async fn exercise_release_asset_mutation_contract(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
    suffix: &str,
) {
    let now = chrono::Utc::now();
    let release = rg_db::ops::release_ops::create(
        db,
        rg_db::entities::release::ActiveModel {
            id: NotSet,
            repo_id: Set(repo_id),
            tag_name: Set(format!("asset-smoke-{suffix}")),
            target_commitish: Set("main".to_string()),
            title: Set("Release asset mutation smoke".to_string()),
            body: Set(None),
            is_draft: Set(false),
            is_prerelease: Set(false),
            author_id: Set(Some(actor_id)),
            created_at: Set(now),
            updated_at: Set(now),
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
        },
    )
    .await
    .expect("create release for the asset mutation smoke");
    let model = rg_db::entities::release_asset::ActiveModel {
        id: NotSet,
        release_id: Set(release.id),
        filename: Set("portable.bin".to_string()),
        size: Set(8),
        content_type: Set("application/octet-stream".to_string()),
        download_count: Set(0),
        uploader_id: Set(Some(actor_id)),
        created_at: Set(now),
        sha256: Set(None),
        attestation: Set(None),
    };
    let reserved = rg_db::ops::release_ops::reserve_asset_id(db, model.clone())
        .await
        .expect("reserve an id for the file of a release");
    assert!(
        rg_db::ops::release_ops::find_asset_by_id(db, reserved)
            .await
            .expect("look for the reserved row")
            .is_none(),
        "a reserved id lists a file whose bytes are not stored"
    );
    let another = rg_db::ops::release_ops::create_asset(db, model.clone())
        .await
        .expect("create another asset meanwhile");
    assert_ne!(another.id, reserved, "a reserved id was given away");
    let asset = rg_db::ops::release_ops::create_asset(
        db,
        rg_db::entities::release_asset::ActiveModel {
            id: Set(reserved),
            ..model
        },
    )
    .await
    .expect("create release asset for the mutation smoke");
    assert_eq!(asset.id, reserved);

    let envelope = r#"{"payloadType":"application/vnd.in-toto+json"}"#.to_string();
    let signed =
        rg_db::ops::release_ops::set_asset_attestation(db, asset.id, Some(envelope.clone()))
            .await
            .expect("set the smoke-test asset attestation")
            .expect("the smoke-test release asset still exists");
    assert_eq!(signed.attestation.as_deref(), Some(envelope.as_str()));
    let unchanged =
        rg_db::ops::release_ops::set_asset_attestation(db, asset.id, Some(envelope.clone()))
            .await
            .expect("repeat an unchanged asset attestation update")
            .expect("a MySQL zero-change result is not a missing release asset");
    assert_eq!(unchanged.id, asset.id);

    let (first, second) = tokio::join!(
        rg_db::ops::release_ops::increment_download_count(db, asset.id),
        rg_db::ops::release_ops::increment_download_count(db, asset.id),
    );
    assert!(first.expect("first concurrent asset download increment"));
    assert!(second.expect("second concurrent asset download increment"));
    let counted = rg_db::ops::release_ops::find_asset_by_id(db, asset.id)
        .await
        .expect("read the counted release asset")
        .expect("the counted release asset still exists");
    assert_eq!(counted.download_count, 2);

    assert!(
        rg_db::ops::release_ops::delete_asset_by_id(db, asset.id, None)
            .await
            .expect("delete the smoke-test release asset")
    );
    assert!(
        rg_db::ops::release_ops::set_asset_attestation(db, asset.id, Some(envelope))
            .await
            .expect("a deleted asset is an outcome, not an attestation database error")
            .is_none()
    );
    assert!(
        !rg_db::ops::release_ops::increment_download_count(db, asset.id)
            .await
            .expect("a deleted asset is an outcome, not a counter database error")
    );
}

/// SQLx 0.9 stopped choosing the MySQL session collation and leaves it to the
/// server; rg-db keeps SQLx 0.8's. Every trigger an upgraded install has was
/// created under it, so a fresh install must create its triggers the same way.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn mysql_sessions_and_triggers_keep_the_upgraded_collation() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    if db.get_database_backend() != DatabaseBackend::MySql {
        return;
    }

    let session = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT @@collation_connection AS c",
        ))
        .await
        .expect("read the session collation")
        .expect("one row");
    assert_eq!(
        session.try_get::<String>("", "c").expect("decode"),
        "utf8mb4_unicode_ci"
    );

    let separator = if database_url.contains('?') { '&' } else { '?' };
    for (query, collation) in [
        ("charset=utf8mb4", "utf8mb4_unicode_ci"),
        // The server's own name for `utf8` is `utf8mb3`.
        ("charset=utf8", "utf8mb3_unicode_ci"),
        ("charset=latin1", "latin1_swedish_ci"),
        ("collation=utf8mb4_bin", "utf8mb4_bin"),
    ] {
        let url = format!("{database_url}{separator}{query}");
        let session = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .expect("connect with a url of its own")
            .query_one_raw(Statement::from_string(
                DatabaseBackend::MySql,
                "SELECT @@collation_connection AS c",
            ))
            .await
            .expect("read the session collation")
            .expect("one row");
        assert_eq!(
            session.try_get::<String>("", "c").expect("decode"),
            collation,
            "{query}"
        );
    }

    let triggers = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT DISTINCT COLLATION_CONNECTION AS c FROM information_schema.TRIGGERS \
             WHERE TRIGGER_SCHEMA = DATABASE()",
        ))
        .await
        .expect("read the trigger collations");
    let collations: Vec<String> = triggers
        .iter()
        .map(|row| row.try_get::<String>("", "c").expect("decode"))
        .collect();
    assert_eq!(collations, ["utf8mb4_unicode_ci"]);
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn ci_secret_conditional_update_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("secretpatch{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "CI Secret Patch Smoke",
    )
    .await
    .expect("create CI secret update owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("secretpatchrepo{suffix}")),
    )
    .await
    .expect("create CI secret update repository");

    exercise_ci_secret_update_contract(&db, repo.id, owner.id).await;
}

/// A bot's agent profile (ADR-0001) writes, rewrites and cascades the same
/// way on every backend: the sealed key and the command are `TEXT`, the
/// repository list is replaced in one transaction, and deleting the bot takes
/// the profile and its list.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn agent_profile_round_trip_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("agentowner{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Agent Profile Smoke",
    )
    .await
    .expect("create agent profile owner");
    let first = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("agentrepo{suffix}")),
    )
    .await
    .expect("create first repository");
    let second = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("agentrepotwo{suffix}")),
    )
    .await
    .expect("create second repository");
    let bot = rg_core::user::bots::create_bot(
        &db,
        rg_core::user::service::LdapDirectories {
            encryption_key: "test-encryption-key",
            transport_policy: &Default::default(),
        },
        owner.id,
        &format!("agentbot{suffix}"),
        None,
    )
    .await
    .expect("create bot");

    let key = rg_core::auth::encryption::derive_key("agent-profile-smoke");
    let long_command = format!(
        "run-agent {}",
        "x".repeat(rg_core::agent::profile::MAX_COMMAND_CHARS - 10)
    );
    let update = |repository_ids: Vec<i64>, model_key, command: &str| {
        rg_core::agent::profile::ProfileUpdate {
            enabled: true,
            preset: "custom".to_string(),
            image: Some("ghcr.io/acme/agent:1".to_string()),
            command: Some(command.to_string()),
            runner_tags: Some(vec!["docker".to_string(), "gpu".to_string()]),
            model_key,
            timeout_secs: Some(rg_core::agent::profile::MAX_TIMEOUT_SECS),
            max_runs_per_day: None,
            max_iterations: None,
            can_create_issues: false,
            max_issues_per_run: None,
            egress_allow: Vec::new(),
            repository_ids,
        }
    };
    let saved = rg_core::agent::profile::save(
        &db,
        &key,
        &bot,
        update(
            vec![second.id, first.id, first.id],
            rg_core::agent::profile::ModelKey::Set("sk-smoke-0123456789".to_string()),
            &long_command,
        ),
    )
    .await
    .expect("save the profile");
    assert_eq!(saved.repository_ids, {
        let mut ids = vec![first.id, second.id];
        ids.sort_unstable();
        ids
    });
    assert_eq!(
        saved.profile.command.as_deref(),
        Some(long_command.as_str())
    );
    assert_eq!(saved.runner_tags(), vec!["docker", "gpu"]);
    let sealed = saved
        .profile
        .model_key_encrypted
        .clone()
        .expect("key stored");
    assert_eq!(
        rg_core::auth::encryption::decrypt(&sealed, &key).unwrap(),
        "sk-smoke-0123456789"
    );

    let rewritten = rg_core::agent::profile::save(
        &db,
        &key,
        &bot,
        update(
            vec![second.id],
            rg_core::agent::profile::ModelKey::Keep,
            "run-agent",
        ),
    )
    .await
    .expect("rewrite the profile");
    assert_eq!(
        rewritten.profile.id, saved.profile.id,
        "a rewrite is an update"
    );
    assert_eq!(rewritten.repository_ids, vec![second.id]);
    assert_eq!(rewritten.profile.model_key_encrypted, Some(sealed));
    assert_eq!(rewritten.profile.created_at, saved.profile.created_at);

    // The row itself, so what is checked is the backend's own cascade.
    rg_db::entities::user::Entity::delete_by_id(bot.id)
        .exec(&db)
        .await
        .expect("delete the bot row");
    assert!(rg_db::ops::agent_profile_ops::find_by_bot(&db, bot.id)
        .await
        .unwrap()
        .is_none());
    assert!(
        rg_db::ops::agent_profile_ops::repository_ids(&db, saved.profile.id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// The agent-run rows (card_621be18a01e5) hold their keys and cascades the
/// same way on every backend: one run per trigger, one active run per bot in a
/// repository beside any number of finished ones, one row per attempt, one
/// token per attempt; deleting the issue, the pull requests or the pipeline
/// keeps the run, deleting the run takes its attempts and their token, and
/// deleting the repository takes the runs.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn agent_run_keys_and_cascades_are_portable() {
    use rg_db::entities::{access_token, agent_run, agent_run_attempt, issue, pull_request};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("runowner{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Agent Run Smoke",
    )
    .await
    .expect("create run owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("runrepo{suffix}")),
    )
    .await
    .expect("create repository");
    let bot = rg_core::user::bots::create_bot(
        &db,
        rg_core::user::service::LdapDirectories {
            encryption_key: "test-encryption-key",
            transport_policy: &Default::default(),
        },
        owner.id,
        &format!("runbot{suffix}"),
        None,
    )
    .await
    .expect("create bot");
    let now = chrono::Utc::now();
    let issue = issue::ActiveModel {
        repo_id: Set(repo.id),
        number: Set(1),
        title: Set("give the bot something".to_string()),
        state: Set("open".to_string()),
        author_id: Set(owner.id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("create issue");
    let iterated = portable_merge_queue_pr(&db, repo.id, bot.id, 2).await;
    let opened = portable_merge_queue_pr(&db, repo.id, bot.id, 3).await;
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo.id,
        "0000000000000000000000000000000000000000",
        "refs/heads/main",
        "push",
        Some(owner.id),
    )
    .await
    .expect("create pipeline");

    let run = |key: String, active: Option<bool>| agent_run::ActiveModel {
        bot_id: Set(bot.id),
        repository_id: Set(repo.id),
        issue_id: Set(Some(issue.id)),
        pull_request_id: Set(Some(iterated.id)),
        iteration: Set(2),
        triggered_by: Set(owner.id),
        trigger_key: Set(key),
        status: Set(if active.is_some() {
            "running"
        } else {
            "succeeded"
        }
        .to_string()),
        active: Set(active),
        result_pull_request_id: Set(Some(opened.id)),
        write_ref_prefix: Set(Some(format!("refs/heads/agent/runbot{suffix}/"))),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    // A trigger key as long as the column allows reads back whole.
    let long_key = format!("mention:{suffix}:{}", "k".repeat(200));
    let live = run(long_key.clone(), Some(true))
        .insert(&db)
        .await
        .expect("the active run");
    assert_eq!(live.trigger_key, long_key);
    assert!(
        run(long_key.clone(), None).insert(&db).await.is_err(),
        "a second delivery of one trigger inserted a second run"
    );
    assert!(
        run(format!("assigned:{suffix}:2"), Some(true))
            .insert(&db)
            .await
            .is_err(),
        "a second active run of one bot in one repository"
    );
    for n in 3..5 {
        run(format!("assigned:{suffix}:{n}"), None)
            .insert(&db)
            .await
            .expect("finished runs sit beside the active one");
    }
    // Three runs under one prefix: the CI gate reads it once.
    assert_eq!(
        rg_db::ops::agent_run_ops::write_ref_prefixes(&db, repo.id)
            .await
            .expect("list the prefixes"),
        vec![format!("refs/heads/agent/runbot{suffix}/")]
    );
    // A run that iterates writes to one branch, and `Fix` is not `fix`.
    let mut branches: Vec<_> = ["Fix", "fix", "f\u{ed}x"]
        .iter()
        .map(|branch| format!("refs/heads/agent/runbot{suffix}/{branch}"))
        .collect();
    for (n, branch) in branches.iter().enumerate() {
        let mut iterates = run(format!("mention:{suffix}:{n}"), None);
        iterates.write_ref_prefix = Set(Some(branch.clone()));
        iterates.insert(&db).await.expect("a run that iterates");
    }
    branches.push(format!("refs/heads/agent/runbot{suffix}/"));
    branches.sort();
    let mut listed = rg_db::ops::agent_run_ops::write_ref_prefixes(&db, repo.id)
        .await
        .expect("list the prefixes");
    listed.sort();
    assert_eq!(listed, branches);
    // Disarming is conditional on the flag, so a second writer records nothing.
    assert!(
        !rg_db::ops::pull_request_ops::disarm_auto_merge(&db, opened.id)
            .await
            .expect("disarm a pull request with no auto-merge")
    );
    pull_request::Entity::update_many()
        .col_expr(
            pull_request::Column::AutoMergeEnabled,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(pull_request::Column::Id.eq(opened.id))
        .exec(&db)
        .await
        .expect("arm auto-merge");
    assert!(
        rg_db::ops::pull_request_ops::disarm_auto_merge(&db, opened.id)
            .await
            .expect("disarm auto-merge")
    );
    assert!(
        !rg_db::ops::pull_request_ops::disarm_auto_merge(&db, opened.id)
            .await
            .expect("disarm it again")
    );

    let attempt = |number: i64| agent_run_attempt::ActiveModel {
        run_id: Set(live.id),
        attempt: Set(number),
        pipeline_id: Set(Some(pipeline.id)),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    let first = attempt(1).insert(&db).await.expect("the first attempt");
    assert!(
        attempt(1).insert(&db).await.is_err(),
        "two attempts with one number"
    );
    attempt(2).insert(&db).await.expect("a retry is a new row");

    let token = |name: &str, attempt_id: i64| {
        rg_core::auth::access_token::issue(
            &db,
            rg_core::auth::access_token::NewAccessToken {
                user_id: bot.id,
                name: name.to_string(),
                scopes: "repo".to_string(),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                repository_ids: Some(vec![repo.id]),
                mcp_tools: Some("create_pr,read_file".to_string()),
                deny_protected_merge: true,
                write_ref_prefix: Some(format!("refs/heads/agent/runbot{suffix}/")),
                allow_git: true,
                agent_run_attempt_id: Some(attempt_id),
            },
        )
    };
    let issued = token("run", first.id).await.expect("the attempt's token");
    assert_eq!(
        issued.token.write_ref_prefix.as_deref(),
        Some(format!("refs/heads/agent/runbot{suffix}/").as_str())
    );
    assert!(issued.token.allow_git);
    assert!(
        token("second", first.id).await.is_err(),
        "one attempt held two tokens"
    );

    // The record of what the agent did outlives what it worked on.
    rg_db::entities::pipeline::Entity::delete_by_id(pipeline.id)
        .exec(&db)
        .await
        .expect("delete the pipeline");
    issue::Entity::delete_by_id(issue.id)
        .exec(&db)
        .await
        .expect("delete the issue");
    for pr in [iterated.id, opened.id] {
        pull_request::Entity::delete_by_id(pr)
            .exec(&db)
            .await
            .expect("delete a pull request");
    }
    let kept = agent_run::Entity::find_by_id(live.id)
        .one(&db)
        .await
        .unwrap()
        .expect("the run outlived its issue and pull requests");
    assert_eq!(
        (
            kept.issue_id,
            kept.pull_request_id,
            kept.result_pull_request_id
        ),
        (None, None, None)
    );
    let attempts = agent_run_attempt::Entity::find()
        .filter(agent_run_attempt::Column::RunId.eq(live.id))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts.iter().all(|attempt| attempt.pipeline_id.is_none()));

    // The run takes its attempts and their token with it.
    agent_run::Entity::delete_by_id(live.id)
        .exec(&db)
        .await
        .expect("delete the run");
    assert!(agent_run_attempt::Entity::find()
        .filter(agent_run_attempt::Column::RunId.eq(live.id))
        .one(&db)
        .await
        .unwrap()
        .is_none());
    assert!(
        access_token::Entity::find_by_id(issued.token.id)
            .one(&db)
            .await
            .unwrap()
            .is_none(),
        "the run's token outlived the run"
    );

    // The runs outlive the bot, and go with the repository.
    rg_db::entities::user::Entity::delete_by_id(bot.id)
        .exec(&db)
        .await
        .expect("delete the bot row");
    let runs_of = |repository_id: i64| {
        agent_run::Entity::find()
            .filter(agent_run::Column::RepositoryId.eq(repository_id))
            .all(&db)
    };
    // Two, and the three that iterate.
    assert_eq!(runs_of(repo.id).await.unwrap().len(), 5);
    rg_db::entities::repository::Entity::delete_by_id(repo.id)
        .exec(&db)
        .await
        .expect("delete the repository row");
    assert!(runs_of(repo.id).await.unwrap().is_empty());
}

/// Who pushed what outlives the accounts and goes with the repository
/// (card_1b189c69b5ec). A repository's deletion as a person asks for it keeps
/// the row of the repository, and takes these all the same.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn branch_pushes_outlive_accounts_and_go_with_the_repository() {
    use rg_db::ops::branch_push_ops;

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let account = |role: &str| {
        let username = format!("{role}{suffix}");
        let db = db.clone();
        async move {
            rg_db::ops::user_ops::create_user(
                &db,
                &username,
                &format!("{username}@example.invalid"),
                "unused",
                "Branch Push Smoke",
            )
            .await
            .expect("create an account")
        }
    };
    let owner = account("pushowner").await;
    let pusher = account("pusher").await;
    let bot = rg_core::user::bots::create_bot(
        &db,
        rg_core::user::service::LdapDirectories {
            encryption_key: "test-encryption-key",
            transport_policy: &Default::default(),
        },
        owner.id,
        &format!("pushbot{suffix}"),
        None,
    )
    .await
    .expect("create bot");
    let mut repositories = Vec::new();
    for name in ["kept", "erased", "deleted"] {
        repositories.push(
            rg_db::ops::repo_ops::create(
                &db,
                namespace_repo(owner.id, None, &format!("{name}{suffix}")),
            )
            .await
            .expect("create repository")
            .id,
        );
    }

    // A SHA-256 object id and a ref name longer than MySQL's VARCHAR(255).
    let sha = "ab".repeat(32);
    let long_ref = format!("refs/heads/{}", "ветка/".repeat(60));
    for &repository in &repositories {
        for pusher in [Some(pusher.id), None] {
            branch_push_ops::record(&db, repository, &long_ref, &sha, pusher, None, None)
                .await
                .expect("record a push");
        }
        branch_push_ops::record(
            &db,
            repository,
            "refs/heads/x",
            &"0".repeat(40),
            None,
            None,
            None,
        )
        .await
        .expect("record a push of another commit");
    }

    // The bot's pushes are admitted while it is there and recorded after it is
    // gone: whose it was is known all the same.
    let mut admitted = Vec::new();
    for &repository in &repositories {
        let policy = rg_core::branch_protection::push_rules::load_receive_pack_policy(
            &db,
            repository,
            Some(bot.id),
            None,
            false,
            None,
            None,
        )
        .await
        .expect("load the policy of the bot's push");
        admitted.push(policy.before_publish.expect("a push is recorded"));
    }
    for id in [bot.id, pusher.id] {
        rg_db::entities::user::Entity::delete_by_id(id)
            .exec(&db)
            .await
            .expect("an account that pushed is deletable");
    }
    let update = |status: &str, refname: &str| rg_git::protocol::receive_pack::RefUpdate {
        old_sha: "0".repeat(40),
        new_sha: sha.clone(),
        refname: refname.to_string(),
        status: status.to_string(),
        message: String::new(),
    };
    for push in admitted {
        push.before_publish(
            std::path::Path::new("no-branch-is-deleted"),
            &mut [
                update("ok", &long_ref),
                update("error", "refs/heads/refused"),
                update("ok", "refs/tags/v1"),
            ],
        )
        .await
        .expect("record the bot's push");
    }
    // More commits than one statement asks about.
    let mut commits: Vec<String> = (0..1500).map(|n| format!("{n:040x}")).skip(1).collect();
    commits.push(sha.clone());
    let pushes_of = |repository: i64| {
        let (db, commits) = (&db, &commits);
        async move {
            branch_push_ops::list_of_commits(db, &[repository], commits)
                .await
                .expect("list the pushes")
        }
    };
    let pushes = pushes_of(repositories[0]).await;
    assert!(pushes.iter().all(|push| push.ref_name == long_ref));
    let mut who: Vec<_> = pushes
        .iter()
        .map(|push| (push.pusher_id, push.pusher_owner_id))
        .collect();
    who.sort();
    let mut expected = vec![
        (None, None),
        (Some(pusher.id), None),
        (Some(bot.id), Some(owner.id)),
    ];
    expected.sort();
    assert_eq!(who, expected);

    rg_db::entities::repository::Entity::delete_by_id(repositories[1])
        .exec(&db)
        .await
        .expect("erase a repository row");
    assert!(pushes_of(repositories[1]).await.is_empty());
    rg_db::ops::repo_ops::soft_delete_with_audit(
        &db,
        repositories[2],
        chrono::Utc::now(),
        &deletion_line("repo", repositories[2]),
        None,
    )
    .await
    .expect("delete a repository");
    assert_eq!(deletion_lines(&db, "repo", repositories[2]).await, 1);
    assert!(pushes_of(repositories[2]).await.is_empty());
    assert_eq!(pushes_of(repositories[0]).await.len(), 3);
}

/// The task a run keeps is at most `MAX_TASK_CHARS` characters of anybody's
/// text — four bytes each in UTF-8 at worst — and reads back whole. A `TEXT`
/// column on MySQL holds 64 KiB, and strict mode refused such a task with the
/// whole assignment it was written in.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn an_agent_run_task_at_its_ceiling_fits_its_row() {
    use rg_db::entities::agent_run;

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("taskowner{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Agent Task Smoke",
    )
    .await
    .expect("create run owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("taskrepo{suffix}")),
    )
    .await
    .expect("create repository");
    let bot = rg_core::user::bots::create_bot(
        &db,
        rg_core::user::service::LdapDirectories {
            encryption_key: "test-encryption-key",
            transport_policy: &Default::default(),
        },
        owner.id,
        &format!("taskbot{suffix}"),
        None,
    )
    .await
    .expect("create bot");

    let task = "\u{1F600}".repeat(rg_core::agent::trust::MAX_TASK_CHARS);
    let run = agent_run::ActiveModel {
        bot_id: Set(bot.id),
        repository_id: Set(repo.id),
        iteration: Set(1),
        triggered_by: Set(owner.id),
        trigger_key: Set(format!("assigned:{suffix}:1")),
        status: Set("queued".to_string()),
        active: Set(Some(true)),
        task: Set(Some(task.clone())),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("a task at its ceiling fits its run");
    let stored = agent_run::Entity::find_by_id(run.id)
        .one(&db)
        .await
        .expect("read the run back")
        .expect("the run exists");
    assert_eq!(stored.task.as_deref(), Some(task.as_str()));
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn commit_status_parent_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("statuspatch{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Commit Status Patch Smoke",
    )
    .await
    .expect("create commit-status update owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("statuspatchrepo{suffix}")),
    )
    .await
    .expect("create commit-status update repository");

    exercise_commit_status_parent_delete_contract(&db, repo.id, owner.id).await;
}

/// card_033274aa098f: a layer that is pushed again is new to the collector of
/// unused ones, and its row stays the one there is.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn an_image_layer_pushed_again_is_a_day_younger() {
    use rg_db::ops::oci_ops::{find_blob, find_or_create_repo, insert_blob};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("layers{}", &suffix[..10]);
    let mail = format!("{name}@example.invalid");
    let owner = rg_db::ops::user_ops::create_user(&db, &name, &mail, "unused", "Layers")
        .await
        .unwrap();
    let repo = rg_db::ops::repo_ops::create(&db, namespace_repo(owner.id, None, &name))
        .await
        .unwrap();
    let images = find_or_create_repo(&db, repo.id, &format!("{name}/{name}"), owner.id)
        .await
        .unwrap()
        .id;
    let push = || insert_blob(&db, images, "sha256:layer", "layer", 5, "oci/layer");
    push().await.unwrap();
    let first = find_blob(&db, images, "sha256:layer").await.unwrap();
    let first = first.unwrap();
    let day_ago = first.created_at - chrono::Duration::days(1);
    let mut aged: rg_db::entities::oci_blob::ActiveModel = first.clone().into();
    aged.created_at = Set(day_ago);
    aged.update(&db).await.unwrap();

    push().await.unwrap();
    let again = find_blob(&db, images, "sha256:layer").await.unwrap();
    let again = again.unwrap();
    assert_eq!((again.id, again.size), (first.id, first.size));
    assert!(
        again.created_at >= first.created_at,
        "{} is not after {}",
        again.created_at,
        first.created_at
    );
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn retention_and_watch_parent_deletes_are_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let owner_name = format!("policywatchowner{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &owner_name,
        &format!("{owner_name}@example.invalid"),
        "unused",
        "Policy Watch Parent Owner",
    )
    .await
    .expect("create policy/watch repository owner");
    let watcher_name = format!("policywatcher{suffix}");
    let watcher = rg_db::ops::user_ops::create_user(
        &db,
        &watcher_name,
        &format!("{watcher_name}@example.invalid"),
        "unused",
        "Policy Watch Parent Watcher",
    )
    .await
    .expect("create portable watcher");
    let deleted_repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("policywatchgone{suffix}")),
    )
    .await
    .expect("create repository for the portable repository cascade");
    let surviving_repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("policywatchlive{suffix}")),
    )
    .await
    .expect("create repository for the portable user cascade");

    exercise_retention_watch_parent_delete_contract(
        &db,
        deleted_repo.id,
        surviving_repo.id,
        watcher.id,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn merge_queue_parent_deletes_are_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let owner_name = format!("queueparent{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &owner_name,
        &format!("{owner_name}@example.invalid"),
        "unused",
        "Merge Queue Parent Owner",
    )
    .await
    .expect("create portable merge-queue owner");
    let pr_delete_repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("queueprgone{suffix}")),
    )
    .await
    .expect("create repository for the portable PR cascade");
    let repo_delete_repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("queuerepogone{suffix}")),
    )
    .await
    .expect("create repository for the portable repository cascade");

    exercise_auto_merge_attempt_contract(&db, &owner, &pr_delete_repo).await;

    exercise_merge_queue_parent_delete_contract(
        &db,
        pr_delete_repo.id,
        repo_delete_repo.id,
        owner.id,
    )
    .await;
}

/// S7: one source branch can feed PRs whose authors have different current
/// publication rights. Exercise the real refresh and its nullable per-row CAS
/// on server backends, including the list's same-repository/fork alternatives.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn private_fork_head_refresh_freezes_each_unauthorized_pr_on_server_database() {
    use rg_db::ops::{pull_request_ops, repo_collaborator_ops, repo_ops, user_ops};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set; this test never self-skips");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    let backend = db.get_database_backend();
    assert!(
        matches!(backend, DatabaseBackend::Postgres | DatabaseBackend::MySql),
        "the portable S7 regression requires a server database, got {backend:?}"
    );
    eprintln!("S7 private-fork head refresh backend: {backend:?}");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let owner_name = format!("headowner{suffix}");
    let author_name = format!("headauthor{suffix}");
    let owner = user_ops::create_user(
        &db,
        &owner_name,
        &format!("{owner_name}@example.invalid"),
        "unused",
        "Private Source Owner",
    )
    .await
    .unwrap();
    let author = user_ops::create_user(
        &db,
        &author_name,
        &format!("{author_name}@example.invalid"),
        "unused",
        "Revocable Source Writer",
    )
    .await
    .unwrap();
    let mut source = namespace_repo(owner.id, None, &format!("headsource{suffix}"));
    source.is_private = Set(true);
    let source = repo_ops::create(&db, source).await.unwrap();
    let base = repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("headbase{suffix}")),
    )
    .await
    .unwrap();
    let other = repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("headother{suffix}")),
    )
    .await
    .unwrap();
    let collaborator = repo_collaborator_ops::create(
        &db,
        rg_db::entities::repo_collaborator::ActiveModel {
            id: NotSet,
            repo_id: Set(source.id),
            user_id: Set(author.id),
            permission: Set("write".to_string()),
            created_at: Set(chrono::Utc::now()),
        },
    )
    .await
    .unwrap();

    let initial = "1111111111111111111111111111111111111111";
    let published = "2222222222222222222222222222222222222222";
    let moved = "3333333333333333333333333333333333333333";
    let recreated = "4444444444444444444444444444444444444444";
    let winner = "5555555555555555555555555555555555555555";
    let stale = "6666666666666666666666666666666666666666";
    let mut prs = Vec::new();
    for (repo_id, number, author_id, head_repo_id, branch, state) in [
        (base.id, 1, owner.id, Some(source.id), "feature", "open"),
        (base.id, 2, author.id, Some(source.id), "feature", "open"),
        (source.id, 1, owner.id, None, "feature", "open"),
        (base.id, 3, owner.id, Some(source.id), "feature", "closed"),
        (base.id, 4, owner.id, Some(source.id), "other", "open"),
        // Matching base/branch alone must not select another fork's head.
        (source.id, 2, owner.id, Some(other.id), "feature", "open"),
    ] {
        let now = chrono::Utc::now();
        prs.push(
            pull_request_ops::create(
                &db,
                rg_db::entities::pull_request::ActiveModel {
                    repo_id: Set(repo_id),
                    number: Set(number),
                    title: Set(format!("portable private-source PR {repo_id}/{number}")),
                    state: Set(state.to_string()),
                    is_draft: Set(false),
                    auto_merge_enabled: Set(false),
                    author_id: Set(author_id),
                    head_repo_id: Set(head_repo_id),
                    head_branch: Set(branch.to_string()),
                    base_branch: Set("main".to_string()),
                    head_sha: Set(Some(initial.to_string())),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );
    }
    let ids = |rows: &[rg_db::entities::pull_request::Model]| {
        let mut ids = rows.iter().map(|pr| pr.id).collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    };
    let listed = pull_request_ops::list_open_with_head(&db, source.id, "feature")
        .await
        .unwrap();
    assert_eq!(ids(&listed), ids(&prs[..3]));
    let first = rg_core::pull_request::refresh_open_heads(
        &db,
        source.id,
        "feature",
        Some(published),
        |_| std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands)),
    )
    .await
    .unwrap();
    assert_eq!(first.stale_rows, 0);
    assert_eq!(ids(&first.open_prs), ids(&prs[..3]));
    assert!(first
        .open_prs
        .iter()
        .all(|pr| pr.head_sha.as_deref() == Some(published)));

    repo_collaborator_ops::update_permission(&db, None, collaborator.id, "read".to_string())
        .await
        .unwrap()
        .expect("downgrade the author's source grant");
    // Deliberately no cache invalidation: publication must use current grants.
    let live_ids = ids(&[prs[0].clone(), prs[2].clone()]);
    for next in [Some(moved), None, Some(recreated)] {
        let refreshed =
            rg_core::pull_request::refresh_open_heads(&db, source.id, "feature", next, |_| {
                std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands))
            })
            .await
            .unwrap();
        assert_eq!(
            refreshed.stale_rows, 0,
            "frozen rows must not cause retries"
        );
        assert_eq!(ids(&refreshed.open_prs), live_ids);
        assert!(refreshed
            .open_prs
            .iter()
            .all(|pr| pr.head_sha.as_deref() == next));
        let frozen = pull_request_ops::find_by_id(&db, prs[1].id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frozen.head_sha.as_deref(), Some(published));
    }

    // An older observation loses after a newer writer wins; changing one PR
    // must not advance its frozen neighbour on the same source branch.
    assert!(pull_request_ops::compare_and_swap_open_head_sha(
        &db,
        prs[0].id,
        Some(recreated),
        Some(winner)
    )
    .await
    .unwrap()
    .is_some());
    assert!(pull_request_ops::compare_and_swap_open_head_sha(
        &db,
        prs[0].id,
        Some(recreated),
        Some(stale)
    )
    .await
    .unwrap()
    .is_none());
    assert_eq!(
        pull_request_ops::find_by_id(&db, prs[0].id)
            .await
            .unwrap()
            .unwrap()
            .head_sha
            .as_deref(),
        Some(winner)
    );
    assert_eq!(
        pull_request_ops::find_by_id(&db, prs[1].id)
            .await
            .unwrap()
            .unwrap()
            .head_sha
            .as_deref(),
        Some(published),
        "a successful per-PR CAS must not advance the frozen neighbour"
    );
    assert!(
        pull_request_ops::compare_and_swap_open_head_sha(
            &db,
            prs[3].id,
            Some(initial),
            Some(stale)
        )
        .await
        .unwrap()
        .is_none(),
        "closed PRs cannot advance even with the expected head"
    );
    for pr in &prs[3..] {
        assert_eq!(
            pull_request_ops::find_by_id(&db, pr.id)
                .await
                .unwrap()
                .unwrap()
                .head_sha
                .as_deref(),
            Some(initial),
            "closed, other-branch and other-source PRs must remain untouched"
        );
    }
    repo_collaborator_ops::update_permission(&db, None, collaborator.id, "write".to_string())
        .await
        .unwrap()
        .expect("restore the author's publication grant");
    // A grant may retain a short negative-cache entry. Invalidate only when
    // granting, as the product mutation does; the downgrade above must work
    // without invalidation so it proves that positive grants are not leased.
    rg_core::repo::service::invalidate_perm_cache_user(&db, source.id, author.id);
    let resumed =
        rg_core::pull_request::refresh_open_heads(&db, source.id, "feature", Some(winner), |_| {
            std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands))
        })
        .await
        .unwrap();
    assert_eq!(resumed.stale_rows, 0);
    assert_eq!(ids(&resumed.open_prs), ids(&prs[..3]));
    assert!(resumed
        .open_prs
        .iter()
        .all(|pr| pr.head_sha.as_deref() == Some(winner)));
    eprintln!("S7 private-fork head refresh contract passed on {backend:?}");
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn ci_cache_eviction_upsert_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("cacheevict{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "CI Cache Eviction Smoke",
    )
    .await
    .expect("create portable cache owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("cacheevictrepo{suffix}")),
    )
    .await
    .expect("create portable cache repository");

    exercise_ci_cache_eviction_contract(&db, repo.id).await;
}

/// Settings of a repository and the line about them, the branch rules that a
/// direct push goes around, and the deletion of an image and of a release with
/// their lines: each is one transaction whose statements these servers read
/// differently from SQLite.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn repository_settings_old_branch_rules_and_deletions_with_their_lines() {
    use rg_db::ops::{oci_ops, protected_branch_ops, release_ops, repo_ops};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("lines{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Lines Smoke",
    )
    .await
    .expect("create the owner");
    let repo = repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("linesrepo{suffix}")),
    )
    .await
    .expect("create the repository");
    let now = chrono::Utc::now();

    let settings = repo_ops::SettingsUpdate {
        by: None,
        description: Some(Some("changed".to_string())),
        is_private: Some(true),
        default_branch: Some("dev".to_string()),
        visibility_audit: Some(deletion_line("smoke-visibility", repo.id)),
    };
    // The second time the visibility stays as it is, and there is nothing to say.
    for _ in 0..2 {
        assert!(repo_ops::update_settings(&db, repo.id, &settings)
            .await
            .expect("change the settings"));
        let row = repo_ops::find_by_id(&db, repo.id)
            .await
            .expect("read the repository")
            .expect("the repository exists");
        assert_eq!(
            (
                row.description.as_deref(),
                row.is_private,
                &*row.default_branch
            ),
            (Some("changed"), true, "dev")
        );
        assert_eq!(deletion_lines(&db, "smoke-visibility", repo.id).await, 1);
    }

    for (branch, require_pr, require_approval) in [
        ("kept", true, true),
        ("free", false, false),
        ("old", false, true),
    ] {
        protected_branch_ops::create_with_push_grants(
            &db,
            None,
            rg_db::entities::protected_branch::ActiveModel {
                repo_id: Set(repo.id),
                branch_name: Set(branch.to_string()),
                require_pr: Set(require_pr),
                require_status_check: Set(false),
                required_status_checks: Set(None),
                require_approval: Set(require_approval),
                required_approvals: Set(None),
                allow_force_push: Set(false),
                require_signed_commits: Set(false),
                allowed_push_user_ids: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("create a branch rule");
    }
    let old: Vec<_> = protected_branch_ops::list_without_pull_request(&db)
        .await
        .expect("list the old rules")
        .into_iter()
        .filter(|(_, of)| of.id == repo.id)
        .map(|(rule, _)| rule.branch_name)
        .collect();
    assert_eq!(old, ["old"]);

    let image = oci_ops::find_or_create_repo(&db, repo.id, &format!("{username}/image"), owner.id)
        .await
        .expect("create the image");
    let digest = format!("sha256:{}", "a".repeat(64));
    oci_ops::upsert_tag_manifest(
        &db,
        image.id,
        "latest",
        &digest,
        "application/vnd.oci.image.manifest.v1+json",
        2,
        "{}",
        2,
        &[],
    )
    .await
    .expect("push the image");
    let line = deletion_line("smoke-image", image.id);
    for (deleted, lines) in [(true, 1), (false, 1)] {
        assert_eq!(
            oci_ops::delete_tag(&db, image.id, "latest", Some(&line))
                .await
                .expect("delete the tag"),
            deleted
        );
        assert_eq!(deletion_lines(&db, "smoke-image", image.id).await, lines);
    }
    for outcome in [
        oci_ops::ManifestDeleteOutcome::Deleted,
        oci_ops::ManifestDeleteOutcome::Missing,
    ] {
        assert_eq!(
            oci_ops::delete_manifest_by_digest(&db, image.id, &digest, Some(&line))
                .await
                .expect("delete the manifest"),
            outcome
        );
        assert_eq!(deletion_lines(&db, "smoke-image", image.id).await, 2);
    }

    let release = release_ops::create(
        &db,
        rg_db::entities::release::ActiveModel {
            repo_id: Set(repo.id),
            tag_name: Set("v1".to_string()),
            target_commitish: Set("main".to_string()),
            title: Set("One".to_string()),
            body: Set(None),
            is_draft: Set(false),
            is_prerelease: Set(false),
            author_id: Set(Some(owner.id)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create the release");
    let transaction = db.begin().await.expect("begin");
    release_ops::lock(&transaction, release.id)
        .await
        .expect("lock the release");
    assert_eq!(
        release_ops::list_assets(&transaction, release.id)
            .await
            .expect("list its files"),
        []
    );
    assert!(release_ops::delete_by_id(&transaction, release.id)
        .await
        .expect("delete the release"));
    transaction.commit().await.expect("commit");
}

/// The leases of a server that is gone are found by what their tokens begin
/// with, and a removal by what it ends with: `LIKE`, on every table that has a
/// lease.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn the_leases_of_a_dead_server_are_released_on_every_backend() {
    use rg_db::ops::{lease_ops, lfs_object_ops, oci_ops};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("leases{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Lease Smoke",
    )
    .await
    .expect("create the owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("leasesrepo{suffix}")),
    )
    .await
    .expect("create the repository");
    let (dead, alive) = (format!("srv-{suffix}-"), format!("srv-{suffix}0-"));
    let long_ago = chrono::Utc::now() - chrono::Duration::days(30);
    let object = |oid: String, token: String| rg_db::entities::lfs_object::ActiveModel {
        repo_id: Set(repo.id),
        oid: Set(oid),
        size: Set(1),
        uploaded: Set(true),
        created_at: Set(long_ago),
        publisher_token: Set(Some(token)),
        publisher_since: Set(Some(chrono::Utc::now())),
        last_claimed_at: Set(None),
        ..Default::default()
    };
    let removing = lfs_object_ops::removing_token(&format!("{dead}1"));
    for (oid, token) in [
        ("a", format!("{dead}1")),
        ("b", removing),
        ("c", format!("{alive}1")),
    ] {
        lfs_object_ops::create(&db, object(oid.repeat(64), token))
            .await
            .expect("record an LFS object");
    }
    for (key, token) in [("dead", &dead), ("alive", &alive)] {
        oci_ops::bid_for_publication_lease(&db, &format!("{key}/{suffix}"), token, long_ago)
            .await
            .expect("lease a registry key");
    }

    let released = lease_ops::release_of_server(&db, &dead).await.unwrap();

    assert_eq!(released, 3);
    let mut objects = Vec::new();
    for oid in ["a", "b", "c"] {
        let row = lfs_object_ops::find_by_repo_and_oid(&db, repo.id, &oid.repeat(64))
            .await
            .unwrap()
            .unwrap();
        objects.push((row.uploaded, row.publisher_token.is_some()));
    }
    assert_eq!(objects, [(true, false), (false, false), (true, true)]);
}

/// Push mirrors write their state with single conditional `UPDATE`s —
/// `COALESCE`, `CASE` and a lease predicate — and keep a remote address in a
/// `TEXT` column. Each of those is a place where a backend can disagree.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn push_mirror_state_transitions_are_portable() {
    use rg_db::ops::push_mirror_ops;

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("pushmirror{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Push Mirror Smoke",
    )
    .await
    .expect("create push mirror owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("pushmirrorrepo{suffix}")),
    )
    .await
    .expect("create push mirror repository");

    // Longer than MySQL's default VARCHAR(255).
    let url = format!("https://mirror.example.com/{}/repo.git", "a".repeat(300));
    let now = chrono::Utc::now();
    let mirror = push_mirror_ops::create(
        &db,
        rg_db::entities::push_mirror::ActiveModel {
            repo_id: Set(repo.id),
            url: Set(url.clone()),
            username: Set(Some("b".repeat(300))),
            password_encrypted: Set(None),
            sync_on_commit: Set(true),
            sync_interval_seconds: Set(0),
            force: Set(false),
            enabled: Set(true),
            next_sync_at: Set(None),
            pending_since: Set(None),
            pending_revision: Set(0),
            last_sync_at: Set(None),
            last_success_at: Set(None),
            last_sync_error: Set(None),
            lease_token: Set(None),
            lease_acquired_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("a long remote address fits");
    assert_eq!(mirror.url, url);

    assert_eq!(
        push_mirror_ops::mark_ref_moved(&db, repo.id).await.unwrap(),
        1
    );
    let marked = push_mirror_ops::find_for_repo(&db, repo.id, mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(marked.pending_revision, 1);
    assert!(
        marked.pending_since.is_some(),
        "COALESCE did not stamp the lag"
    );
    assert!(
        marked.next_sync_at.is_some(),
        "CASE did not make a sync-on-commit mirror due"
    );
    // The earliest come first, and other tests leave some in this database.
    let due = push_mirror_ops::list_due(&db, 100_000).await.unwrap();
    assert!(
        due.iter().any(|row| row.id == mirror.id),
        "the due listing missed it"
    );

    assert!(push_mirror_ops::acquire_lease(&db, mirror.id, "first")
        .await
        .unwrap());
    assert!(!push_mirror_ops::acquire_lease(&db, mirror.id, "second")
        .await
        .unwrap());
    // A move during the pass: the pass started from revision 1, the row is at 2.
    push_mirror_ops::mark_ref_moved(&db, repo.id).await.unwrap();
    assert!(
        push_mirror_ops::record_success(&db, mirror.id, "first", 1, None)
            .await
            .unwrap()
    );
    let behind = push_mirror_ops::find_for_repo(&db, repo.id, mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        behind.pending_since.is_some(),
        "a move during the pass was forgotten"
    );
    assert!(
        behind.next_sync_at.is_some(),
        "the missed move is not due again"
    );
    assert_eq!(behind.lease_token, None);

    assert!(push_mirror_ops::acquire_lease(&db, mirror.id, "third")
        .await
        .unwrap());
    assert!(
        push_mirror_ops::record_success(&db, mirror.id, "third", 2, None)
            .await
            .unwrap()
    );
    let caught_up = push_mirror_ops::find_for_repo(&db, repo.id, mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(caught_up.pending_since, None);
    assert_eq!(
        caught_up.next_sync_at, None,
        "an interval of 0 schedules nothing"
    );

    assert!(push_mirror_ops::acquire_lease(&db, mirror.id, "fourth")
        .await
        .unwrap());
    assert!(push_mirror_ops::record_failure(
        &db,
        mirror.id,
        "fourth",
        &"e".repeat(70_000),
        2,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await
    .unwrap());
    let failed = push_mirror_ops::find_for_repo(&db, repo.id, mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        failed.last_sync_error.as_deref().is_some_and(
            |error| error.len() <= rg_db::ops::MAX_SYNC_ERROR_BYTES + "… (truncated)".len()
        ),
        "a long failure was not bounded"
    );
    // The fourth pass ran into a time limit: a ref move leaves the pause as it is.
    assert_eq!(failed.timed_out_passes, 2);
    push_mirror_ops::mark_ref_moved(&db, repo.id).await.unwrap();
    let paused = push_mirror_ops::find_for_repo(&db, repo.id, mirror.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused.next_sync_at, failed.next_sync_at);
    assert_eq!(paused.pending_revision, failed.pending_revision + 1);
    let (failing, _) = push_mirror_ops::health(&db).await.unwrap();
    assert!(failing >= 1);
    assert!(
        push_mirror_ops::delete_for_repo(&db, None, repo.id, mirror.id)
            .await
            .unwrap()
    );
}

/// card_a3336549de13: a pull mirror's pass records its failure in the same
/// statement that moves `next_sync_at` on. git's stderr — whose `remote:` lines
/// the upstream writes — can outgrow MySQL's 64 KiB `TEXT`, and an `UPDATE`
/// that did not fit left the mirror in its old state and due on every tick.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn a_pull_mirror_records_a_failure_longer_than_a_text_column() {
    use rg_db::ops::mirror_ops;

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("pullmirror{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Pull Mirror Smoke",
    )
    .await
    .expect("create pull mirror owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("pullmirrorrepo{suffix}")),
    )
    .await
    .expect("create pull mirror repository");

    let now = chrono::Utc::now();
    let mirror = mirror_ops::create(
        &db,
        rg_db::entities::mirror::ActiveModel {
            repo_id: Set(repo.id),
            url: Set("https://mirror.example.com/upstream.git".to_string()),
            username: Set(None),
            password_encrypted: Set(None),
            sync_interval_seconds: Set(3600),
            next_sync_at: Set(Some((now - chrono::Duration::seconds(5)).into())),
            last_sync_at: Set(None),
            last_sync_error: Set(None),
            status: Set(rg_db::entities::mirror::STATUS_ACTIVE.to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create pull mirror");
    assert!(
        mirror_ops::list_due_sync(&db, 1_000)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == mirror.id),
        "baseline: the mirror is due"
    );

    // What `finish_pass` writes for a failed pass: 100 KiB of upstream text,
    // two bytes per character so a byte cut would split one.
    let next_sync = chrono::Utc::now() + chrono::Duration::seconds(3600);
    let mut model: rg_db::entities::mirror::ActiveModel = mirror.clone().into();
    model.last_sync_at = Set(Some(chrono::Utc::now()));
    model.next_sync_at = Set(Some(next_sync.into()));
    model.last_sync_error = Set(Some(format!("remote: {}", "ё".repeat(50 * 1024))));
    model.status = Set(rg_db::entities::mirror::STATUS_ERROR.to_string());
    assert!(mirror_ops::finish_pass(&db, mirror.id, model)
        .await
        .expect("a long failure must still be recorded"));

    let failed = mirror_ops::find_by_id(&db, mirror.id)
        .await
        .unwrap()
        .expect("the mirror row");
    assert_eq!(failed.status, rg_db::entities::mirror::STATUS_ERROR);
    let error = failed.last_sync_error.expect("the failure is recorded");
    assert!(error.starts_with("remote: ёё"), "the head was lost");
    assert!(error.ends_with("… (truncated)"), "the cut is not marked");
    assert!(error.len() <= rg_db::ops::MAX_SYNC_ERROR_BYTES + "… (truncated)".len());
    assert!(
        failed
            .next_sync_at
            .is_some_and(|at| at > chrono::Utc::now()),
        "the schedule did not move on"
    );
    assert!(
        !mirror_ops::list_due_sync(&db, 1_000)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == mirror.id),
        "the failed mirror is still due on the next tick"
    );
    mirror_ops::delete_by_id_unless_syncing(
        &db,
        None,
        mirror.id,
        repo.id,
        chrono::Utc::now() - mirror_ops::SYNC_LEASE_STALE_AFTER,
    )
    .await
    .expect("clean up the pull mirror");
}

/// card_8753fa2f5564: an import whose source withheld a thousand LFS objects
/// under long paths still finishes as `completed`. Written whole, its stats
/// outgrew MySQL's 64 KiB `TEXT`; the `UPDATE` failed and the task stayed
/// `running` until the stale sweep marked a finished import failed.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn an_import_with_a_thousand_failures_is_recorded_as_completed() {
    use rg_core::import::service::{ImportStats, MAX_STORED_STATS_BYTES};
    use rg_db::ops::import_task_ops;

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("importer{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Import Smoke",
    )
    .await
    .expect("create importer");
    let now = chrono::Utc::now();
    let task = import_task_ops::create(
        &db,
        rg_db::entities::import_task::ActiveModel {
            user_id: Set(owner.id),
            platform: Set("github".to_string()),
            source_url: Set("https://github.com/example/source".to_string()),
            target_owner: Set(username.clone()),
            target_name: Set(format!("imported{suffix}")),
            status: Set("importing".to_string()),
            progress: Set(95),
            import_repo: Set(true),
            import_issues: Set(false),
            import_pull_requests: Set(false),
            import_wiki: Set(false),
            import_releases: Set(false),
            import_labels: Set(false),
            import_milestones: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create import task");

    let stats = ImportStats {
        repo_cloned: true,
        lfs_objects_failed: (0..1000)
            .map(|index| rg_core::lfs::fetch::LfsFetchFailure {
                oid: format!("{index:064x}"),
                path: format!("assets/{index}/{}.bin", "deep/".repeat(40)),
                reason: "the source did not offer this object".to_string(),
            })
            .collect(),
        ..Default::default()
    };
    assert!(
        serde_json::to_string(&stats).unwrap().len() > 64 * 1024,
        "baseline: the stats written whole do not fit a MySQL TEXT"
    );

    import_task_ops::mark_completed(
        &db,
        task.id,
        &stats.stored_json(),
        &stats.completion_stage(),
    )
    .await
    .expect("a finished import must be recorded as completed");

    let row = import_task_ops::find_by_id(&db, task.id)
        .await
        .unwrap()
        .expect("the import task row");
    assert_eq!(row.status, "completed");
    let stored = row.stats.expect("the stats are recorded");
    assert!(stored.len() <= MAX_STORED_STATS_BYTES);
    let value: serde_json::Value = serde_json::from_str(&stored).expect("stats stay JSON");
    let kept = value["lfs_objects_failed"].as_array().unwrap().len() as u64;
    assert!(kept > 0);
    assert_eq!(
        kept + value["lfs_objects_failed_omitted"].as_u64().unwrap(),
        1000
    );
    assert!(row
        .stage
        .is_some_and(|stage| stage.contains("1000 LFS object(s)")));
}

/// card_2a0f4ba3b59d: the ceiling `rg_core::ci` holds `workflow_dispatch`
/// inputs to is one `pipelines.dispatch_inputs` can keep on every backend —
/// and the first byte past it is refused as the caller's request, not handed
/// to MySQL to fail with `1406 Data too long`.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn dispatch_inputs_at_the_ceiling_fit_the_pipeline_row() {
    use rg_core::ci::MAX_DISPATCH_INPUTS_JSON_BYTES;

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("dispatch{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Dispatch Inputs Smoke",
    )
    .await
    .expect("create dispatch owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("dispatchrepo{suffix}")),
    )
    .await
    .expect("create dispatch repository");

    // Multi-byte values: the column counts bytes, and so must the ceiling.
    let mut inputs = std::collections::HashMap::new();
    inputs.insert("target".to_string(), "staging".to_string());
    let overhead = serde_json::to_string(&std::collections::HashMap::from([
        ("target".to_string(), "staging".to_string()),
        ("notes".to_string(), String::new()),
    ]))
    .unwrap()
    .len();
    let room = MAX_DISPATCH_INPUTS_JSON_BYTES - overhead;
    let mut notes = "ž".repeat(room / 2);
    notes.push_str(&"x".repeat(room % 2));
    inputs.insert("notes".to_string(), notes);
    let stored = serde_json::to_string(&inputs).unwrap();
    assert_eq!(stored.len(), MAX_DISPATCH_INPUTS_JSON_BYTES);
    rg_core::ci::validate_dispatch_inputs_size(&inputs).expect("a map at the ceiling is accepted");

    let row = rg_db::ops::pipeline_ops::create_pipeline_row(
        &db,
        rg_db::ops::pipeline_ops::NewPipeline {
            repo_id: repo.id,
            commit_sha: "0123456789abcdef0123456789abcdef01234567",
            ref_name: "refs/heads/main",
            trigger_type: rg_core::ci::WORKFLOW_DISPATCH_EVENT,
            triggered_by: Some(owner.id),
            concurrency_group: None,
            dispatch_inputs: Some(&stored),
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        },
    )
    .await
    .expect("dispatch inputs at the ceiling must fit the pipeline row");
    let read_back = rg_db::ops::pipeline_ops::get_pipeline(&db, row.id)
        .await
        .unwrap()
        .expect("the pipeline row");
    let replayed: std::collections::HashMap<String, String> =
        serde_json::from_str(read_back.dispatch_inputs.as_deref().expect("inputs stored"))
            .expect("stored inputs stay JSON");
    assert_eq!(
        replayed, inputs,
        "a retry must replay the inputs byte for byte"
    );

    inputs.get_mut("notes").unwrap().push('x');
    let refused = rg_core::ci::validate_dispatch_inputs_size(&inputs)
        .expect_err("one byte past the ceiling must be refused");
    assert!(refused
        .downcast_ref::<rg_core::error::InvalidRequest>()
        .is_some());
    assert!(format!("{refused:#}").contains("'notes'"));
}

/// Text a person writes fits its column on every backend at the ceiling the
/// API enforces, and one character past it is refused as a bad request, not a
/// database error (card_9ea48ee6a422). On MySQL these columns were
/// `VARCHAR(255)`, and strict mode turned any longer body into a `500`.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn free_text_at_the_ceiling_round_trips() {
    use rg_core::text_limits::{MAX_BODY_CHARS, MAX_LINE_CHARS, MAX_PATH_CHARS};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    if db.get_database_backend() == DatabaseBackend::MySql {
        assert_free_text_columns_are_wide(&db).await;
    }

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("freetext{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Free Text Smoke",
    )
    .await
    .expect("create free-text owner");
    let repo_name = format!("freetext{suffix}");
    let repo = rg_db::ops::repo_ops::create(&db, namespace_repo(owner.id, None, &repo_name))
        .await
        .expect("create free-text repository");

    // Four-byte characters: the column has to hold the bytes, not the count.
    let body = "😀".repeat(MAX_BODY_CHARS);
    let title = "😀".repeat(MAX_LINE_CHARS);
    let over_body = format!("{body}x");
    let over_title = format!("{title}x");
    let refused = |result: anyhow::Result<()>, what: &str| {
        let error = result.expect_err(&format!("{what} past the ceiling must be refused"));
        assert!(
            error
                .downcast_ref::<rg_core::error::InvalidRequest>()
                .is_some(),
            "{what} past the ceiling must be a bad request, got: {error:#}"
        );
    };

    // Issue and its comment.
    let issue = rg_core::issue::service::create_issue(
        &db,
        repo.id,
        owner.id,
        title.clone(),
        Some(body.clone()),
        None,
        None,
        None,
        None,
    )
    .await
    .expect("an issue at the ceiling is created");
    let stored = rg_db::entities::issue::Entity::find_by_id(issue.id)
        .one(&db)
        .await
        .unwrap()
        .expect("the issue row");
    assert_eq!(stored.title, title);
    assert_eq!(stored.body.as_deref(), Some(body.as_str()));
    refused(
        rg_core::issue::service::create_issue(
            &db,
            repo.id,
            owner.id,
            over_title.clone(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .map(drop),
        "an issue title",
    );
    refused(
        rg_core::issue::service::create_issue(
            &db,
            repo.id,
            owner.id,
            "t".into(),
            Some(over_body.clone()),
            None,
            None,
            None,
            None,
        )
        .await
        .map(drop),
        "an issue body",
    );

    let comment =
        rg_core::issue::service::add_comment(&db, repo.id, issue.number, owner.id, body.clone())
            .await
            .expect("a comment at the ceiling is created");
    let stored = rg_db::entities::issue_comment::Entity::find_by_id(comment.id)
        .one(&db)
        .await
        .unwrap()
        .expect("the comment row");
    assert_eq!(stored.body, body);
    refused(
        rg_core::issue::service::add_comment(
            &db,
            repo.id,
            issue.number,
            owner.id,
            over_body.clone(),
        )
        .await
        .map(drop),
        "a comment",
    );

    // Pull request, its review and an inline comment with a suggestion. The
    // row is written directly: opening one through the service needs branches.
    let now = chrono::Utc::now();
    let pr = rg_db::entities::pull_request::ActiveModel {
        repo_id: Set(repo.id),
        number: Set(issue.number + 1),
        title: Set(title.clone()),
        body: Set(Some(body.clone())),
        state: Set("open".to_string()),
        is_draft: Set(false),
        auto_merge_enabled: Set(false),
        author_id: Set(owner.id),
        head_branch: Set("feature".to_string()),
        base_branch: Set("main".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("a pull request at the ceiling is stored");
    assert_eq!(pr.body.as_deref(), Some(body.as_str()));

    let review = rg_core::review::service::submit_review(
        &db,
        repo.id,
        pr.number,
        owner.id,
        rg_core::review::service::ReviewAction::Comment,
        Some(body.clone()),
        None,
    )
    .await
    .expect("a review at the ceiling is submitted");
    let stored = rg_db::entities::pr_review::Entity::find_by_id(review.id)
        .one(&db)
        .await
        .unwrap()
        .expect("the review row");
    assert_eq!(stored.body.as_deref(), Some(body.as_str()));
    refused(
        rg_core::review::service::submit_review(
            &db,
            repo.id,
            pr.number,
            owner.id,
            rg_core::review::service::ReviewAction::Comment,
            Some(over_body.clone()),
            None,
        )
        .await
        .map(drop),
        "a review",
    );

    let path = format!("{}.rs", "😀".repeat(MAX_PATH_CHARS - 3));
    let inline = rg_core::review::service::create_review_comment(
        &db,
        repo.id,
        pr.number,
        None,
        owner.id,
        path.clone(),
        Some(1),
        None,
        Some("RIGHT".to_string()),
        None,
        body.clone(),
        Some(body.clone()),
        None,
        None,
    )
    .await
    .expect("an inline comment at the ceiling is created");
    let stored = rg_db::entities::review_comment::Entity::find_by_id(inline.id)
        .one(&db)
        .await
        .unwrap()
        .expect("the inline comment row");
    assert_eq!(stored.path, path);
    assert_eq!(stored.body, body);
    assert_eq!(stored.suggestion.as_deref(), Some(body.as_str()));
    refused(
        rg_core::review::service::create_review_comment(
            &db,
            repo.id,
            pr.number,
            None,
            owner.id,
            "a.rs".to_string(),
            Some(1),
            None,
            Some("RIGHT".to_string()),
            None,
            over_body.clone(),
            None,
            None,
            None,
        )
        .await
        .map(drop),
        "an inline comment",
    );

    // Wiki page: the update copies the old content into a revision.
    rg_core::wiki::service::create_page(&db, repo.id, "Home", &body, Some(&body), Some(owner.id))
        .await
        .expect("a wiki page at the ceiling is created");
    let updated = format!("{}y", &body[..body.len() - "😀".len()]);
    rg_core::wiki::service::update_page(
        &db,
        repo.id,
        "Home",
        &updated,
        Some("edit"),
        Some(owner.id),
        None,
    )
    .await
    .expect("a wiki page at the ceiling is updated");
    let page = rg_core::wiki::service::get_page(&db, repo.id, "Home")
        .await
        .expect("read the wiki page back")
        .expect("the wiki page");
    assert_eq!(page.content, updated);
    let revisions = rg_core::wiki::service::list_revisions(&db, repo.id, "Home")
        .await
        .expect("list wiki revisions");
    assert!(
        revisions.iter().any(|revision| revision.content == body),
        "the revision keeps the content it replaced"
    );
    refused(
        rg_core::wiki::service::create_page(&db, repo.id, "Other", &over_body, None, None)
            .await
            .map(drop),
        "a wiki page",
    );

    // Release, notification, CI job script and full log.
    let release = rg_core::release::service::create_release(
        &db,
        repo.id,
        owner.id,
        "v1",
        &title,
        Some(&body),
        "main",
        false,
        false,
        std::path::Path::new("/nonexistent"),
    )
    .await
    .expect("a release at the ceiling is created");
    assert_eq!(release.body.as_deref(), Some(body.as_str()));

    let notification_title = format!("{username}/{repo_name} #{}: {title}", issue.number);
    let notification = rg_db::ops::notification_ops::create_notification(
        &db,
        owner.id,
        "issue_comment",
        &notification_title,
        Some(&body),
        Some(repo.id),
    )
    .await
    .expect("a notification about a title at the ceiling is stored");
    assert_eq!(notification.title, notification_title);

    let pipeline = rg_db::ops::pipeline_ops::create_pipeline_row(
        &db,
        rg_db::ops::pipeline_ops::NewPipeline {
            repo_id: repo.id,
            commit_sha: "0123456789abcdef0123456789abcdef01234567",
            ref_name: "refs/heads/main",
            trigger_type: "push",
            triggered_by: Some(owner.id),
            concurrency_group: None,
            dispatch_inputs: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        },
    )
    .await
    .expect("create the free-text pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
        .await
        .expect("create the free-text stage");
    let script = "cargo test --workspace --locked\n".repeat(64);
    let job = rg_db::ops::pipeline_ops::create_job(
        &db, stage.id, "test", &script, None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .expect("a job with a long script is created");
    assert_eq!(job.script, script);
    // What a runner uploads in replace mode: the whole log, up to 8 MiB.
    let log = "line of output ✓\n".repeat(64 * 1024);
    rg_db::ops::pipeline_ops::update_job_log(&db, job.id, &log)
        .await
        .expect("a full job log is stored");
    let stored = rg_db::ops::pipeline_ops::get_job(&db, job.id)
        .await
        .unwrap()
        .expect("the job row");
    assert_eq!(stored.log.as_deref(), Some(log.as_str()));

    // The names a workflow file chooses, at the ceiling `rg-ci` refuses past
    // (card_51b860efc19c), and an image reference longer than 255 that the
    // engine's own grammar accepts.
    let grouped = rg_db::ops::pipeline_ops::create_pipeline_row(
        &db,
        rg_db::ops::pipeline_ops::NewPipeline {
            repo_id: repo.id,
            commit_sha: "0123456789abcdef0123456789abcdef01234567",
            ref_name: "refs/heads/main",
            trigger_type: "push",
            triggered_by: Some(owner.id),
            concurrency_group: Some(title.as_str()),
            dispatch_inputs: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        },
    )
    .await
    .expect("a concurrency group at the ceiling is stored");
    assert_eq!(grouped.concurrency_group.as_deref(), Some(title.as_str()));
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, grouped.id, &title, 0)
        .await
        .expect("a stage name at the ceiling is stored");
    assert_eq!(stage.name, title);
    let image = format!(
        "registry.example.com/{}:{}@sha256:{}",
        "a".repeat(200),
        "t".repeat(128),
        "0".repeat(64)
    );
    assert!(image.len() > 255);
    rg_process::image_reference::validate_image_reference(&image)
        .expect("the engine accepts this reference");
    let job = rg_db::ops::pipeline_ops::create_job(
        &db,
        stage.id,
        &title,
        "true",
        Some(image.as_str()),
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("a job name at the ceiling and a long image are stored");
    assert_eq!(job.name, title);
    assert_eq!(job.image.as_deref(), Some(image.as_str()));

    // A commit status: `context` in `VARCHAR(255)`, `description` and
    // `target_url` in `VARCHAR(500)` on every backend.
    use rg_core::text_limits::MAX_STATUS_TEXT_CHARS;
    let sha = "89abcdef0123456789abcdef0123456789abcdef";
    let description = "😀".repeat(MAX_STATUS_TEXT_CHARS);
    let target_url = format!(
        "https://ci.example.com/{}",
        "u".repeat(MAX_STATUS_TEXT_CHARS - "https://ci.example.com/".len())
    );
    let status = rg_core::repo::service::create_commit_status(
        &db,
        repo.id,
        sha,
        "success",
        &title,
        Some(description.as_str()),
        Some(target_url.as_str()),
        owner.id,
    )
    .await
    .expect("a commit status at every ceiling is stored");
    assert_eq!(status.context, title);
    assert_eq!(status.description.as_deref(), Some(description.as_str()));
    assert_eq!(status.target_url.as_deref(), Some(target_url.as_str()));
    let over_description = format!("{description}x");
    let over_target_url = format!("{target_url}x");
    for (what, context, description, target_url, sha) in [
        ("a status context", over_title.as_str(), None, None, sha),
        (
            "a status description",
            "ci",
            Some(over_description.as_str()),
            None,
            sha,
        ),
        (
            "a status target_url",
            "ci",
            None,
            Some(over_target_url.as_str()),
            sha,
        ),
        (
            "a status sha",
            "ci",
            None,
            None,
            "0123456789abcdef0123456789abcdef0123456789abcdef",
        ),
    ] {
        refused(
            rg_core::repo::service::create_commit_status(
                &db,
                repo.id,
                sha,
                "success",
                context,
                description,
                target_url,
                owner.id,
            )
            .await
            .map(drop),
            what,
        );
    }
}

/// The MySQL columns `m20261016_000001_free_text_columns_mysql` widens, read
/// back from the schema rather than from the migration's own list.
async fn assert_free_text_columns_are_wide(db: &DatabaseConnection) {
    let expected = [
        ("issues", "body", "mediumtext"),
        ("issues_fts", "body", "mediumtext"),
        ("issue_comments", "body", "mediumtext"),
        ("pull_requests", "body", "mediumtext"),
        ("pr_reviews", "body", "mediumtext"),
        ("pr_events", "body", "mediumtext"),
        ("review_comments", "body", "mediumtext"),
        ("review_comments", "suggestion", "mediumtext"),
        ("review_comments", "path", "text"),
        ("notifications", "title", "text"),
        ("notifications", "body", "mediumtext"),
        ("wiki_pages", "content", "mediumtext"),
        ("wiki_pages", "message", "mediumtext"),
        ("wiki_pages_fts", "content", "mediumtext"),
        ("wiki_revisions", "content", "mediumtext"),
        ("wiki_revisions", "message", "mediumtext"),
        ("releases", "body", "mediumtext"),
        ("milestones", "description", "mediumtext"),
        ("packages", "description", "text"),
        ("packages", "homepage", "text"),
        ("packages", "repository_url", "text"),
        // m20261128_000002_agent_run_launch_state
        ("agent_runs", "task", "mediumtext"),
        ("pipeline_jobs", "script", "mediumtext"),
        ("pipeline_jobs", "log", "mediumtext"),
        ("pipeline_jobs", "tags", "text"),
        ("pipeline_jobs", "cache_key", "text"),
        // m20261016_000002_pipeline_job_image_mysql_text
        ("pipeline_jobs", "image", "text"),
        ("protected_branches", "allowed_push_user_ids", "text"),
        ("protected_branches", "required_status_checks", "text"),
        ("runners", "labels", "text"),
    ];
    for (table, column, data_type) in expected {
        let row = db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::MySql,
                "SELECT DATA_TYPE FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND COLUMN_NAME = ?",
                [table.into(), column.into()],
            ))
            .await
            .expect("read the column type")
            .unwrap_or_else(|| panic!("{table}.{column} exists"));
        let actual: String = row.try_get_by_index(0).expect("DATA_TYPE");
        assert_eq!(actual, data_type, "{table}.{column}");
    }

    // The ratchet: every `VARCHAR(255)` left on MySQL is one somebody looked
    // at. sea-query's `.string()` is unbounded on PostgreSQL and SQLite and
    // 255 characters here, so a new column a person writes into would pass
    // every other test and answer `500` on MySQL alone.
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND DATA_TYPE = 'varchar' \
             AND CHARACTER_MAXIMUM_LENGTH = 255",
        ))
        .await
        .expect("list the VARCHAR(255) columns");
    let actual: std::collections::BTreeSet<String> = rows
        .iter()
        .map(|row| {
            let table: String = row.try_get_by_index(0).expect("TABLE_NAME");
            let column: String = row.try_get_by_index(1).expect("COLUMN_NAME");
            format!("{table}.{column}")
        })
        .collect();
    let known: std::collections::BTreeSet<String> = NARROW_MYSQL_COLUMNS
        .iter()
        .flat_map(|(table, columns)| {
            columns
                .iter()
                .map(move |column| format!("{table}.{column}"))
        })
        .collect();
    let new: Vec<_> = actual.difference(&known).collect();
    assert!(
        new.is_empty(),
        "new VARCHAR(255) columns on MySQL: {new:?}. Text a person writes needs TEXT or \
         MEDIUMTEXT there (see m20261016_000001_free_text_columns_mysql) and a ceiling in \
         rg_core::text_limits; a column the server fills with something short belongs in \
         NARROW_MYSQL_COLUMNS"
    );
    let gone: Vec<_> = known.difference(&actual).collect();
    assert!(
        gone.is_empty(),
        "NARROW_MYSQL_COLUMNS names columns that are no longer VARCHAR(255): {gone:?}"
    );
}

/// The `VARCHAR(255)` columns MySQL holds after every migration, as of
/// 2026-10-16 (card_9ea48ee6a422). Each is filled by the server with something
/// bounded — an id, a digest, a state, a name validated at the door. The CI
/// names a workflow file chooses (job, stage, concurrency group) and a commit
/// status context are refused past 255 characters before the write
/// (card_51b860efc19c). The `on: schedule` ledger key and the provenance it
/// replays — a workflow file name and a `- cron:` entry — are refused past 255
/// bytes as well, the cron when the workflow is read and the file name before a
/// tick is claimed: the ledger keys a unique index on them, which MySQL cannot
/// build over `TEXT`. An imported object's `original_author` is a source login,
/// refused past 255 characters before the write, and `original_service` is
/// `github`, `gitlab` or `<platform>:<host>`, held to 255 bytes by
/// `SourceOrigin` (card_04088376105b). The names a person gives a token, a
/// board, a board column, a runner, a package or an account's address, and the
/// branches of a pull request, are refused past 255 characters; a new ref past
/// 255 bytes, its `refs/heads/` included, is refused by the push itself
/// (card_eccda2fd5010). A column joins this list only with
/// the same answer.
const NARROW_MYSQL_COLUMNS: &[(&str, &[&str])] = &[
    ("access_tokens", &["name", "scopes", "token_hash"]),
    // A key the server builds from an event kind and ids, under a unique
    // index MySQL cannot put on TEXT (card_621be18a01e5).
    ("agent_runs", &["trigger_key"]),
    ("artifacts", &["name", "sha256"]),
    ("attachments", &["content_type", "filename", "sha256"]),
    ("audit_log", &["resource_name", "username"]),
    ("board_columns", &["color", "name"]),
    ("boards", &["name"]),
    ("ci_cache_entries", &["sha256"]),
    ("ci_environments", &["name"]),
    ("ci_schedule_ticks", &["cron", "workflow"]),
    ("ci_secrets", &["name"]),
    ("commit_signing_keys", &["fingerprint", "kind", "title"]),
    ("commit_statuses", &["context"]),
    ("deploy_keys", &["fingerprint", "title"]),
    ("email_confirmations", &["email"]),
    (
        "import_tasks",
        &["platform", "stage", "status", "target_name", "target_owner"],
    ),
    // The address of another server, the name of an object there (its number,
    // id or tag) and a branch: keys, and two of them under a unique index.
    ("imported_objects", &["branch", "origin", "source_id"]),
    ("issue_comments", &["original_author", "original_service"]),
    (
        "issues",
        &["original_author", "original_service", "state", "title"],
    ),
    ("labels", &["color", "description", "name"]),
    ("lfs_objects", &["oid", "publisher_token"]),
    ("login_logs", &["failure_reason", "username"]),
    (
        "merge_queue_entries",
        &[
            "merge_group_base_sha",
            "merge_group_head_sha",
            "merge_group_sha",
            "status",
            "strategy",
        ],
    ),
    ("milestones", &["state", "title"]),
    ("mirror_sync_lease", &["token"]),
    ("mirrors", &["status"]),
    ("notifications", &["event_type"]),
    ("npm_dist_tag_sets", &["initialization_token"]),
    ("npm_dist_tags", &["tag"]),
    (
        "oauth_accounts",
        &["email", "provider", "provider_user_id", "provider_username"],
    ),
    ("oci_blob", &["digest", "media_type", "storage_path"]),
    ("oci_manifest", &["digest", "media_type"]),
    ("oci_publication_lease", &["token"]),
    ("oci_repository", &["namespace"]),
    ("oci_tag", &["tag"]),
    ("oci_upload", &["digest", "upload_path", "uuid"]),
    ("organization_members", &["role"]),
    (
        "organizations",
        &["description", "display_name", "name", "visibility"],
    ),
    ("owner_names", &["name", "name_key"]),
    (
        "package_files",
        &["filename", "sha1", "sha256", "sha512", "storage_path"],
    ),
    ("package_registry", &["package_type"]),
    (
        "package_versions",
        &[
            "protocol_variant_key",
            "protocol_version_key",
            "semver",
            "sha256",
            "version",
        ],
    ),
    ("packages", &["name", "protocol_name_key"]),
    ("passkey_credentials", &["name"]),
    ("pipeline_concurrency_locks", &["group_name"]),
    (
        "pipeline_jobs",
        &["environment_name", "name", "status", "when_condition"],
    ),
    ("pipeline_stages", &["name", "status"]),
    (
        "pipelines",
        &[
            "commit_sha",
            "concurrency_group",
            "ref_name",
            "schedule_cron",
            "schedule_workflow",
            "status",
            "trigger_type",
        ],
    ),
    ("pr_events", &["event_type"]),
    (
        "pr_reviews",
        &["action", "commit_id", "original_author", "original_service"],
    ),
    ("protected_branches", &["branch_name"]),
    ("protected_tags", &["pattern"]),
    (
        "pull_requests",
        &[
            "auto_merge_strategy",
            "base_branch",
            // A commit id the merge or the import writes (card_95b947a371fc).
            "base_sha",
            "head_branch",
            "head_sha",
            "labels",
            "merge_commit_sha",
            "merge_strategy",
            "original_author",
            "original_service",
            "state",
            "title",
        ],
    ),
    ("release_assets", &["content_type", "filename", "sha256"]),
    (
        "releases",
        &[
            "original_author",
            "original_service",
            "tag_name",
            "target_commitish",
            "title",
        ],
    ),
    ("repo_collaborators", &["permission"]),
    ("repo_watches", &["watch_state"]),
    ("repositories", &["default_branch", "name", "name_key"]),
    ("repository_redirects", &["name"]),
    (
        "repository_transfer_lease",
        &["destination_namespace", "source_namespace", "token"],
    ),
    (
        "review_comments",
        &["commit_id", "side", "start_side", "suggestion_commit_sha"],
    ),
    (
        "runners",
        &["arch", "name", "os", "status", "token_hash", "version"],
    ),
    ("seaql_migrations", &["version"]),
    ("ssh_keys", &["fingerprint", "title"]),
    ("sso_providers", &["ldap_host", "scopes"]),
    ("team_members", &["role"]),
    ("teams", &["description", "name", "permission"]),
    (
        "users",
        &[
            "avatar_url",
            "display_name",
            "email",
            "ldap_uid",
            "password_hash",
            "username",
        ],
    ),
    ("webauthn_ceremony_spend", &["ceremony_id"]),
    ("webhook_deliveries", &["delivery_id", "event"]),
    ("webhooks", &["content_type", "scope_kind"]),
    ("wiki_pages", &["sha", "title"]),
];

/// Names MySQL has to compare by case, read back from the schema rather than
/// from the migration's own list (card_4ca2a54bcbd1).
const CASE_SENSITIVE_MYSQL_COLUMNS: &[(&str, &[&str])] = &[
    ("agent_runs", &["trigger_key"]),
    ("branch_pushes", &["ref_name"]),
    ("ci_environments", &["name"]),
    ("ci_schedule_ticks", &["cron", "workflow"]),
    ("commit_signing_keys", &["fingerprint"]),
    ("commit_statuses", &["context"]),
    ("deploy_keys", &["fingerprint"]),
    (
        "imported_objects",
        &["branch", "branch_sha", "kind", "origin", "source_id"],
    ),
    ("lfs_locks", &["path", "ref_name"]),
    ("npm_dist_tags", &["tag"]),
    ("oauth_accounts", &["provider_user_id"]),
    ("oci_tag", &["tag"]),
    ("package_files", &["filename", "storage_path"]),
    (
        "package_versions",
        &["protocol_variant_key", "protocol_version_key", "version"],
    ),
    ("packages", &["name", "protocol_name_key"]),
    ("passkey_credentials", &["credential_id"]),
    ("pipeline_concurrency_locks", &["group_name"]),
    ("pipeline_jobs", &["matrix_group"]),
    (
        "pipelines",
        &[
            "base_branch",
            "concurrency_group",
            "head_branch",
            "ref_name",
            "schedule_workflow",
        ],
    ),
    ("protected_branches", &["branch_name"]),
    ("protected_tags", &["pattern"]),
    ("pull_requests", &["base_branch", "head_branch"]),
    ("releases", &["tag_name", "target_commitish"]),
    ("ssh_keys", &["fingerprint"]),
    ("teams", &["name"]),
    ("webauthn_ceremony_spend", &["ceremony_id"]),
    ("wiki_pages", &["title"]),
];

/// Text under a unique index that may stay in MySQL's default collation, and
/// why. Naming a column that has no such index is harmless.
const FOLDED_UNIQUE_MYSQL_COLUMNS: &[&str] = &[
    // An account, an organization, a repository or an address is one whatever
    // its case, on every backend.
    "organizations.name",
    "owner_names.name",
    "owner_names.name_key",
    "repositories.name",
    "repositories.name_key",
    "repositories.namespace_key",
    "repository_redirects.name",
    "repository_redirects.namespace_kind",
    "users.email",
    "users.ldap_uid",
    "users.username",
    // Written in one case only: the server makes them (hex, uuid, a constant),
    // or its door refuses the other case.
    "access_tokens.token_hash",
    "agent_run_quotas.day",
    "attachments.blob_key",
    "attachments.uuid",
    "ci_cache_entries.key_hash",
    "ci_secrets.name",
    "ci_variables.name",
    "comment_reactions.content",
    "commit_statuses.sha",
    "email_confirmations.token_hash",
    "instance_signing_keys.kid",
    "known_browsers.witness_hash",
    "lfs_objects.oid",
    "mfa_backup_codes.code_hash",
    "notification_deliveries.channel",
    "notification_deliveries.event_id",
    "notification_deliveries.event_key",
    "oci_blob.digest",
    "oci_manifest.digest",
    "oci_publication_lease.storage_key",
    "oci_repository.namespace",
    "oci_upload.uuid",
    "org_ci_variables.name",
    "package_registry.package_type",
    "password_reset_tokens.token_hash",
    "repo_number_floors.space",
    "runners.token_hash",
    "seaql_migrations.version",
    "thread_subscriptions.subject_type",
    "withheld_pushes.commit_sha",
    "withheld_pushes.ref_key",
    // Labels a person reads, not names anything is looked up by across a
    // boundary.
    "board_columns.name",
    "boards.name",
    "labels.name",
    "milestones.title",
];

/// Case-sensitive columns whose values are ASCII by construction, so that no two
/// of them only look the same, and why.
const ASCII_UNIQUE_MYSQL_COLUMNS: &[&str] = &[
    // The server makes them: a digest, or words and numbers it puts together.
    "agent_runs.trigger_key",
    "commit_signing_keys.fingerprint",
    "deploy_keys.fingerprint",
    "imported_objects.kind",
    "pipeline_concurrency_locks.group_name",
    "ssh_keys.fingerprint",
    "webauthn_ceremony_spend.ceremony_id",
    // A parser lets nothing else through: a URL, five cron fields, the tag
    // grammar of the OCI specification, base64url.
    "ci_schedule_ticks.cron",
    "imported_objects.origin",
    "oci_tag.tag",
    "passkey_credentials.credential_id",
];

/// Git, a file tree, a package client and an identity provider all tell
/// `Feature` from `feature`. PostgreSQL and SQLite do too; MySQL does only in a
/// column whose collation says so.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn mysql_compares_identifiers_by_case() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 5)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    if db.get_database_backend() != DatabaseBackend::MySql {
        return;
    }
    let columns = |sql: &'static str| {
        let db = &db;
        async move {
            db.query_all_raw(Statement::from_string(DatabaseBackend::MySql, sql))
                .await
                .expect("read the MySQL catalogue")
                .iter()
                .map(|row| {
                    let table: String = row.try_get_by_index(0).expect("TABLE_NAME");
                    let column: String = row.try_get_by_index(1).expect("COLUMN_NAME");
                    format!("{table}.{column}")
                })
                .collect::<std::collections::BTreeSet<_>>()
        }
    };

    let sensitive = columns(
        "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND COLLATION_NAME LIKE '%\\_cs'",
    )
    .await;
    let expected: std::collections::BTreeSet<String> = CASE_SENSITIVE_MYSQL_COLUMNS
        .iter()
        .flat_map(|(table, columns)| {
            columns
                .iter()
                .map(move |column| format!("{table}.{column}"))
        })
        .collect();
    let folded: Vec<_> = expected.difference(&sensitive).collect();
    assert!(
        folded.is_empty(),
        "MySQL compares these without their case: {folded:?}"
    );

    // sqlx 0.8 takes a column with a `_bin` collation for bytes and refuses to
    // read it into a `String`, so every query of the table would fail.
    let binary = columns(
        "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = DATABASE() AND COLLATION_NAME LIKE '%\\_bin'",
    )
    .await;
    assert!(
        binary.is_empty(),
        "sqlx cannot read these as text: {binary:?}"
    );

    // The ratchet: a unique index is where folding the case turns two names
    // into a refused write, so a new one says which kind of name it holds.
    let unique = columns(
        "SELECT DISTINCT c.TABLE_NAME, c.COLUMN_NAME FROM information_schema.STATISTICS s \
         JOIN information_schema.COLUMNS c ON c.TABLE_SCHEMA = s.TABLE_SCHEMA \
          AND c.TABLE_NAME = s.TABLE_NAME AND c.COLUMN_NAME = s.COLUMN_NAME \
         WHERE s.TABLE_SCHEMA = DATABASE() AND s.NON_UNIQUE = 0 \
           AND c.COLLATION_NAME IS NOT NULL",
    )
    .await;
    let unexplained: Vec<_> = unique
        .difference(&sensitive)
        .filter(|column| !FOLDED_UNIQUE_MYSQL_COLUMNS.contains(&column.as_str()))
        .collect();
    assert!(
        unexplained.is_empty(),
        "unique on MySQL without their case: {unexplained:?}. A name another system tells apart \
         by case belongs in CASE_SENSITIVE_MYSQL_COLUMNS, with a migration that gives its column a \
         case-sensitive collation; anything else in FOLDED_UNIQUE_MYSQL_COLUMNS with a reason"
    );

    // Case is not all of it: the collation still takes `é` in one code point
    // for `é` in two, and does not see a zero-width space. A unique index on
    // such a column refuses a name every other database accepts.
    let by_collation: Vec<_> = unique
        .intersection(&sensitive)
        .filter(|column| !ASCII_UNIQUE_MYSQL_COLUMNS.contains(&column.as_str()))
        .collect();
    assert!(
        by_collation.is_empty(),
        "unique on MySQL by their collation: {by_collation:?}. The index of a name somebody else \
         chose goes over its bytes, a generated `<column>_exact` as in \
         m20261226_000018_names_unique_by_their_bytes_mysql; a column that only holds ASCII \
         belongs in ASCII_UNIQUE_MYSQL_COLUMNS with a reason"
    );
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn credential_change_links_and_factor_reset_are_portable() {
    use rg_db::ops::{
        email_confirmation_ops as links, password_reset_token_ops as resets, user_ops,
    };
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 5)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("links-{}", &suffix[..10]);
    let user = user_ops::create_user(
        &db,
        &name,
        &format!("{name}@example.test"),
        "fixture-old-hash",
        "Links",
    )
    .await
    .unwrap();
    // create_user is the external-identity fixture helper. Address changes
    // require a local password account, just like the HTTP registration path.
    let user = rg_db::entities::user::ActiveModel {
        id: Set(user.id),
        auth_provider: Set("local".into()),
        ..Default::default()
    }
    .update(&db)
    .await
    .unwrap();
    let expiry = chrono::Utc::now() + chrono::Duration::hours(1);
    let next_email = format!("next-{name}@example.test");
    let hash = format!("email-{suffix}");
    assert!(
        links::replace_pending_email_change(&db, &user, &next_email, &hash, expiry)
            .await
            .unwrap()
    );
    let link = links::find_live(&db, &hash).await.unwrap().unwrap();
    let reset = resets::create(&db, user.id, &format!("reset-{suffix}"), expiry)
        .await
        .unwrap();
    let (one, two) = tokio::join!(
        user_ops::complete_email_change(&db, &link),
        user_ops::complete_email_change(&db, &link)
    );
    assert_eq!(
        usize::from(one.unwrap().is_some()) + usize::from(two.unwrap().is_some()),
        1
    );
    assert!(
        resets::complete_password_reset(&db, reset.id, user.id, "old-address-attack")
            .await
            .unwrap()
            .is_none()
    );
    assert!(!resets::replace_for_current_account(
        &db,
        &user,
        &format!("late-reset-{suffix}"),
        expiry
    )
    .await
    .unwrap());
    assert!(!links::replace_pending_email_change(
        &db,
        &user,
        &user.email,
        &format!("late-email-{suffix}"),
        expiry
    )
    .await
    .unwrap());
    let current = user_ops::find_by_id(&db, user.id).await.unwrap().unwrap();
    assert_eq!(current.email, next_email);
    assert_eq!(current.password_hash, user.password_hash);
    assert!(resets::replace_for_current_account(
        &db,
        &current,
        &format!("new-reset-{suffix}"),
        expiry
    )
    .await
    .unwrap());
    let second_hash = format!("second-email-{suffix}");
    assert!(
        links::replace_pending_email_change(&db, &current, &user.email, &second_hash, expiry)
            .await
            .unwrap()
    );
    let second = links::find_live(&db, &second_hash).await.unwrap().unwrap();
    let updated =
        user_ops::change_password(&db, user.id, &current.password_hash, "fixture-new-hash")
            .await
            .unwrap()
            .unwrap();
    assert!(user_ops::complete_email_change(&db, &second)
        .await
        .unwrap()
        .is_none());
    assert_eq!(updated.email, next_email);
    user_ops::enable_mfa(&db, user.id).await.unwrap();
    let before_reset = user_ops::find_by_id(&db, user.id).await.unwrap().unwrap();
    let third_hash = format!("third-email-{suffix}");
    assert!(links::replace_pending_email_change(
        &db,
        &before_reset,
        &user.email,
        &third_hash,
        expiry
    )
    .await
    .unwrap());
    rg_db::ops::passkey_credential_ops::create(
        &db,
        user.id,
        &format!("passkey-{suffix}"),
        "fixture-json",
        "portable key",
        "localhost",
    )
    .await
    .unwrap();
    let outcome = rg_core::user::account::reset_mfa(&db, None, user.id)
        .await
        .unwrap();
    assert!(outcome.totp_removed);
    assert_eq!(outcome.passkeys_removed, 1);
    assert_eq!(
        outcome.user.session_version,
        before_reset.session_version + 1
    );
    assert!(links::find_live(&db, &third_hash).await.unwrap().is_none());
    assert!(
        user_ops::record_successful_login_for_proved_account(&db, &before_reset)
            .await
            .unwrap()
            .is_none()
    );
    // Lock updates that change no value and timestamp precision are backend
    // details, not reasons to reject a current proved account.
    let completed = user_ops::record_successful_login_for_proved_account(&db, &outcome.user)
        .await
        .unwrap()
        .unwrap();
    assert!(completed.last_login_at.is_some());
    assert!(
        user_ops::record_successful_login_for_proved_account(&db, &completed)
            .await
            .unwrap()
            .is_some()
    );
}

/// A security notice the queue refuses must not undo what it reports. Only
/// PostgreSQL proves the savepoint behind that: there one failed INSERT aborts
/// the whole transaction, while SQLite and MySQL undo the statement alone.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn a_refused_notice_keeps_the_lock_and_the_spent_code() {
    use rg_db::ops::{mfa_backup_code_ops as codes, user_ops};
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 5)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let name = format!("notice-{suffix}");
    let user_id = user_ops::create_user(
        &db,
        &name,
        &format!("{name}@example.test"),
        "unused",
        "Notice",
    )
    .await
    .unwrap()
    .id;
    let backup_codes = [format!("first-{suffix}"), format!("second-{suffix}")];
    codes::set_codes(&db, user_id, &backup_codes).await.unwrap();

    let trigger = format!("refuse_notice_{suffix}");
    // A task of its own, so that a failed assertion still drops the trigger.
    let refused = tokio::spawn({
        let (db, trigger, code) = (db.clone(), trigger.clone(), backup_codes[0].clone());
        async move {
            refuse_notices_of(&db, &trigger, user_id).await;

            assert!(codes::verify_and_consume(&db, user_id, &code)
                .await
                .unwrap());
            assert!(
                !codes::verify_and_consume(&db, user_id, &code)
                    .await
                    .unwrap(),
                "the refused notice gave the spent code back"
            );

            assert!(user_ops::record_failed_login(&db, user_id, 1)
                .await
                .unwrap());
            let locked = user_ops::find_by_id(&db, user_id).await.unwrap().unwrap();
            assert_eq!(locked.login_attempts, 1);
            assert!(
                locked
                    .locked_until
                    .is_some_and(|until| until > chrono::Utc::now()),
                "the refused notice undid the lock"
            );
            assert_eq!(notices_of(&db, user_id).await, [""; 0]);
        }
    })
    .await;
    stop_refusing_notices(&db, &trigger).await;
    if let Err(error) = refused {
        std::panic::resume_unwind(error.into_panic());
    }

    // The same account gets its notice once the queue takes it, so the trigger
    // is what refused the two above.
    assert!(codes::verify_and_consume(&db, user_id, &backup_codes[1])
        .await
        .unwrap());
    assert_eq!(notices_of(&db, user_id).await, ["backup_code_used"]);

    // Expire the refused lock and race five contenders that each qualify to
    // open a new window: only the winner queues one account_locked notice.
    let mut expired: rg_db::entities::user::ActiveModel = user_ops::find_by_id(&db, user_id)
        .await
        .unwrap()
        .unwrap()
        .into();
    expired.locked_until = Set(Some(chrono::Utc::now() - chrono::Duration::minutes(1)));
    expired.update(&db).await.unwrap();
    let (a, b, c, d, e) = tokio::join!(
        user_ops::record_failed_login(&db, user_id, 1),
        user_ops::record_failed_login(&db, user_id, 1),
        user_ops::record_failed_login(&db, user_id, 1),
        user_ops::record_failed_login(&db, user_id, 1),
        user_ops::record_failed_login(&db, user_id, 1),
    );
    for result in [a, b, c, d, e] {
        assert!(result.expect("concurrent failed login after expiry"));
    }
    let mut keys = notices_of(&db, user_id).await;
    keys.sort();
    assert_eq!(keys, ["account_locked", "backup_code_used"]);
}

async fn notices_of(db: &DatabaseConnection, user_id: i64) -> Vec<String> {
    use rg_db::entities::notification_delivery as delivery;
    delivery::Entity::find()
        .filter(delivery::Column::UserId.eq(user_id))
        .all(db)
        .await
        .expect("read the notices of the account")
        .into_iter()
        .map(|row| row.event_key)
        .collect()
}

/// Refuse the notices of one account and nobody else's: the database is shared
/// with the tests that run beside this one.
async fn refuse_notices_of(db: &DatabaseConnection, trigger: &str, user_id: i64) {
    let statements = match db.get_database_backend() {
        DatabaseBackend::Postgres => vec![
            format!(
                "CREATE FUNCTION {trigger}_fn() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'fixture notice refused'; END $$"
            ),
            format!(
                "CREATE TRIGGER {trigger} BEFORE INSERT ON notification_deliveries \
                 FOR EACH ROW WHEN (NEW.user_id = {user_id}) EXECUTE FUNCTION {trigger}_fn()"
            ),
        ],
        DatabaseBackend::MySql => vec![format!(
            "CREATE TRIGGER {trigger} BEFORE INSERT ON notification_deliveries FOR EACH ROW \
             BEGIN IF NEW.user_id = {user_id} THEN \
             SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'fixture notice refused'; \
             END IF; END"
        )],
        other => panic!("expected a server database, got {other:?}"),
    };
    for statement in statements {
        db.execute_unprepared(&statement)
            .await
            .expect("install the refusing trigger");
    }
}

async fn stop_refusing_notices(db: &DatabaseConnection, trigger: &str) {
    let statements = match db.get_database_backend() {
        DatabaseBackend::Postgres => vec![
            format!("DROP TRIGGER IF EXISTS {trigger} ON notification_deliveries"),
            format!("DROP FUNCTION IF EXISTS {trigger}_fn()"),
        ],
        _ => vec![format!("DROP TRIGGER IF EXISTS {trigger}")],
    };
    for statement in statements {
        db.execute_unprepared(&statement)
            .await
            .expect("drop the refusing trigger");
    }
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn audited_account_and_organization_policy_transitions_are_portable() {
    use rg_db::ops::{email_confirmation_ops as links, org_ops, user_ops};
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 5)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("policy-{}", &suffix[..10]);
    let user = user_ops::create_user(
        &db,
        &name,
        &format!("{name}@example.test"),
        "fixture-hash",
        "Policy",
    )
    .await
    .unwrap();
    let user = rg_db::entities::user::ActiveModel {
        id: Set(user.id),
        auth_provider: Set("local".into()),
        ..Default::default()
    }
    .update(&db)
    .await
    .unwrap();
    let link_hash = format!("pending-{suffix}");
    assert!(links::replace_pending_email_change(
        &db,
        &user,
        &format!("next-{name}@example.test"),
        &link_hash,
        chrono::Utc::now() + chrono::Duration::hours(1)
    )
    .await
    .unwrap());
    let disabled = user_ops::update_by_id(&db, user.id, None, None, None, Some(false))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(disabled.session_version, user.session_version + 1);
    let repeated = user_ops::update_by_id(&db, user.id, None, None, None, Some(false))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repeated.session_version, disabled.session_version);
    let enabled = user_ops::update_by_id(&db, user.id, None, None, None, Some(true))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(enabled.session_version, disabled.session_version);
    assert!(links::find_live(&db, &link_hash).await.unwrap().is_none());
    for (index, visibility) in ["Public", "private ", "", "legacy"].iter().enumerate() {
        let org = org_ops::create_org(
            &db,
            &format!("policy-org-{index}-{}", &suffix[..10]),
            None,
            None,
            user.id,
            visibility,
        )
        .await
        .unwrap();
        assert!(org_ops::invalid_visibility_sample(&db)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == org.id));
        assert!(rg_core::org::update_org(
            &db,
            None,
            org.id,
            Some("must not change"),
            None,
            Some(visibility),
            None,
        )
        .await
        .is_err());
        assert_eq!(
            org_ops::get_org_by_name(&db, &org.name)
                .await
                .unwrap()
                .unwrap(),
            org
        );
        rg_core::org::update_org(&db, None, org.id, None, None, Some("private"), None)
            .await
            .unwrap();
        assert!(!org_ops::invalid_visibility_sample(&db)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == org.id));
    }
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn mfa_lifecycle_account_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    exercise_mfa_account_delete_contract(&db, &suffix[..10]).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn admin_user_mutations_account_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    exercise_admin_user_mutation_contract(&db, &suffix[..10]).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn login_finalization_account_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    exercise_login_finalization_contract(&db, &suffix[..10]).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn standing_credential_finalization_account_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    exercise_standing_credential_finalization_contract(&db, &suffix[..10]).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn ci_job_token_finalization_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    exercise_ci_job_token_finalization_contract(&db, &suffix[..10]).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn ci_graph_transitions_are_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    exercise_ci_graph_transition_contract(&db, &suffix[..10]).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn password_reset_account_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    exercise_password_reset_account_delete_contract(&db, &suffix[..10]).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn ldap_identity_sync_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    exercise_ldap_identity_sync_contract(&db, &suffix[..10]).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn oauth_account_touch_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("oauthtouch{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "OAuth Touch Smoke",
    )
    .await
    .expect("create OAuth touch owner");

    exercise_oauth_account_touch_contract(&db, owner.id, suffix).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn notification_read_mutations_are_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("notificationread{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Notification Read Smoke",
    )
    .await
    .expect("create notification read owner");

    exercise_notification_read_contract(&db, owner.id).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn organization_patch_concurrent_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("orgpatch{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Organization Patch Smoke",
    )
    .await
    .expect("create organization update owner");
    let org = rg_db::ops::org_ops::create_org(
        &db,
        &format!("{username}org"),
        None,
        None,
        owner.id,
        "public",
    )
    .await
    .expect("create organization update fixture");

    exercise_organization_update_contract(&db, org, owner.id, suffix).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn package_version_yank_concurrent_delete_is_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("pkgyank{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Package Yank Smoke",
    )
    .await
    .expect("create package yank owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("pkgyankrepo{suffix}")),
    )
    .await
    .expect("create package yank repository");

    exercise_package_version_yank_contract(&db, repo.id, owner.id, suffix).await;
}

/// What npm changes about a package is one transaction that owns the package's
/// row, and so does everything else that changes what clients are told about it.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn npm_package_changes_are_serialized_and_whole() {
    use rg_core::package_registry::{
        change_npm_package, service, NpmDeprecation, NpmPackage, NpmPackageChanges,
        PackageArtifact, PackageStorage, PublishInfo,
    };

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 8)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let owner_name = format!("npmchange{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &owner_name,
        &format!("{owner_name}@example.invalid"),
        "unused",
        "Npm Change Smoke",
    )
    .await
    .expect("create the package owner");
    let repo_name = format!("npmchangerepo{suffix}");
    let repo = rg_db::ops::repo_ops::create(&db, namespace_repo(owner.id, None, &repo_name))
        .await
        .expect("create the package repository");

    let directory = tempfile::tempdir().expect("temp dir");
    let storage = PackageStorage::new(directory.path());
    let publish = |version: &str| {
        let info = PublishInfo {
            repo_id: repo.id,
            package_type: "npm".into(),
            name: "smoke".into(),
            version: version.into(),
            semver: Some(version.into()),
            metadata: None,
            description: None,
            homepage: None,
            repository_url: None,
            author_id: owner.id,
            npm_dist_tag: Some("latest".into()),
            files: vec![(
                format!("smoke-{version}.tgz"),
                PackageArtifact::from_bytes(version.as_bytes()),
            )],
        };
        let (db, storage, root) = (&db, &storage, directory.path());
        async move { service::publish(db, storage, root, info, &Default::default()).await }
    };
    for version in ["1.0.0", "2.0.0"] {
        publish(version).await.expect("publish a version");
    }

    let at = (owner_name.as_str(), repo_name.as_str(), "smoke");
    let read = || async {
        let package = NpmPackage::load(&db, repo.id, at.2)
            .await
            .expect("read the package");
        let revision = package.revision(at.0, at.1, at.2).expect("name its state");
        (package, revision)
    };
    let deprecate = |package: &NpmPackage, message: &str| {
        package
            .versions
            .iter()
            .map(|version| NpmDeprecation {
                version_id: version.id,
                version: version.version.clone(),
                message: message.into(),
                metadata: format!("{{\"deprecated\":\"{message}\"}}"),
            })
            .collect::<Vec<_>>()
    };

    // One revision, two changes: the second is told that the package is not as
    // it has read it.
    let (_, revision) = read().await;
    let change = |message: &'static str| {
        change_npm_package(&db, repo.id, at, Some(&revision), move |package| {
            Ok(NpmPackageChanges {
                deprecations: deprecate(package, message),
                ..Default::default()
            })
        })
    };
    let (one, other) = tokio::join!(change("one"), change("other"));
    let refused = match (one, other) {
        (Ok(_), Err(refused)) | (Err(refused), Ok(_)) => refused,
        (one, other) => panic!("{:?}, {:?}", one.err(), other.err()),
    };
    assert!(
        refused.downcast_ref::<rg_core::error::Conflict>().is_some(),
        "{refused:#}"
    );

    // The last step fails after the others were written.
    let (_, before) = read().await;
    let failed = change_npm_package(&db, repo.id, at, Some(&before), |package| {
        let mut gone = package.versions[0].clone();
        gone.id = i64::MAX;
        Ok(NpmPackageChanges {
            deprecations: deprecate(package, "never"),
            dist_tags: vec![("next".into(), "1.0.0".into())],
            withdrawn: vec![package.versions[0].clone(), gone],
        })
    })
    .await;
    assert!(failed.is_err());
    assert_eq!(read().await.1, before);

    // Whoever changes the package waits for the owner of its row.
    let package_id = {
        let registry = rg_db::ops::package_registry_ops::find_by_repo_and_type(&db, repo.id, "npm")
            .await
            .expect("look the registry up")
            .expect("the registry exists");
        rg_db::ops::package_ops::find_by_registry_and_name(&db, registry.id, "smoke")
            .await
            .expect("look the package up")
            .expect("the package exists")
            .id
    };
    let finished = std::sync::Mutex::new(Vec::new());
    let holder = async {
        let transaction = db.begin().await.expect("open the holding transaction");
        rg_db::ops::package_ops::lock(&transaction, package_id)
            .await
            .expect("take the package row");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let early = finished.lock().unwrap().clone();
        transaction.commit().await.expect("let the package go");
        assert!(early.is_empty(), "did not wait: {early:?}");
    };
    tokio::join!(
        holder,
        after_the_holder(&finished, "publish", async {
            publish("3.0.0").await.map(|_| ())
        }),
        after_the_holder(
            &finished,
            "yank",
            service::yank_version(&db, repo.id, "npm", at.2, "1.0.0".into(), true),
        ),
        after_the_holder(
            &finished,
            "tag",
            service::set_npm_dist_tag(&db, repo.id, at.2, "next", "2.0.0"),
        ),
    );
    let (package, _) = read().await;
    assert_eq!(package.dist_tags["latest"], "3.0.0");
    assert_eq!(package.dist_tags["next"], "2.0.0");
    assert!(package.version("1.0.0").is_none());
}

/// Start `work` once the holder has the package, and note when it is through.
async fn after_the_holder(
    finished: &std::sync::Mutex<Vec<&'static str>>,
    what: &'static str,
    work: impl std::future::Future<Output = anyhow::Result<()>>,
) {
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    work.await
        .unwrap_or_else(|error| panic!("{what}: {error:#}"));
    finished.lock().unwrap().push(what);
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn release_asset_mutations_are_portable() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("assetmutation{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Release Asset Mutation Smoke",
    )
    .await
    .expect("create release asset mutation owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("assetmutationrepo{suffix}")),
    )
    .await
    .expect("create release asset mutation repository");

    exercise_release_asset_mutation_contract(&db, repo.id, owner.id, suffix).await;
}

/// Two changes of the default branch are let past the lock on it one after the
/// other. A held row write parks the first of them between its `HEAD` and its row,
/// and the second may not touch `HEAD` meanwhile.
async fn prove_default_branch_changes_serialize(db: DatabaseConnection) {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user = rg_db::ops::user_ops::create_user(
        &db,
        &format!("branch{suffix}"),
        &format!("branch{suffix}@example.invalid"),
        "unused",
        "Branch Race",
    )
    .await
    .expect("create owner");
    let repo = rg_db::ops::repo_ops::create(&db, namespace_repo(user.id, None, "branches"))
        .await
        .expect("create repository row");

    let temp = tempfile::tempdir().expect("temporary repository");
    let source = temp.path().join("source");
    let bare = temp.path().join(format!("{}/branches.git", user.username));
    let git = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway");
    git.run_or_bail(
        &["init", "--initial-branch=main", source.to_str().unwrap()],
        None,
    )
    .expect("initialize source");
    git.run_with_env(
        &["commit", "--allow-empty", "-m", "seed"],
        Some(&source),
        &[
            ("GIT_AUTHOR_NAME", "test"),
            ("GIT_AUTHOR_EMAIL", "test@example.com"),
            ("GIT_COMMITTER_NAME", "test"),
            ("GIT_COMMITTER_EMAIL", "test@example.com"),
        ],
    )
    .expect("commit fixture")
    .ensure_success()
    .expect("commit succeeds");
    for branch in ["dev", "release"] {
        git.run_or_bail(&["branch", branch], Some(&source))
            .expect("create branch");
    }
    git.run_or_bail(
        &[
            "clone",
            "--bare",
            source.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
        None,
    )
    .expect("create bare repository");

    // Both have found the repository and wait for this lock.
    let lock_path = temp.path().join(format!(
        "{}/.branches.git.default-branch.lock",
        user.username
    ));
    let lock = std::fs::File::create(&lock_path).expect("create the lock file");
    lock.lock().expect("hold the default branch lock");
    let mut changes = Vec::new();
    for branch in ["dev", "release"] {
        let (db, root, repo) = (db.clone(), temp.path().to_path_buf(), repo.clone());
        changes.push(tokio::spawn(async move {
            rg_core::repo::service::update_repo_settings(
                &db,
                &root,
                &repo,
                rg_core::repo::service::RepoSettingsChange {
                    default_branch: Some(branch.into()),
                    ..Default::default()
                },
            )
            .await
        }));
    }
    wait_until_open(&lock_path, 1 + changes.len()).await;

    let held = db.begin().await.expect("begin competing row transaction");
    held.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        rg_db::prepare_sql(
            db.get_database_backend(),
            "UPDATE repositories SET updated_at = updated_at WHERE id = ?",
        ),
        [repo.id.into()],
    ))
    .await
    .expect("hold repository row write lock");
    let head = || {
        let head = std::fs::read_to_string(bare.join("HEAD")).expect("read bare HEAD");
        head.trim().to_string()
    };
    let before = head();
    drop(lock);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while head() == before {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("one of them moved HEAD before its blocked row write");
    let first = head();
    for change in &mut changes {
        assert_probe_stays_blocked(change, "a change of the default branch crossed the lock").await;
    }
    assert_eq!(head(), first, "the other one moved HEAD meanwhile");

    held.rollback().await.expect("release row write lock");
    for change in changes {
        change
            .await
            .expect("the task joins")
            .expect("the change succeeds");
    }
    assert_ne!(head(), first, "the second change came last");
    let row = rg_db::ops::repo_ops::find_by_id(&db, repo.id)
        .await
        .expect("read repository row")
        .expect("repository remains live");
    assert_eq!(head(), format!("ref: refs/heads/{}", row.default_branch));
}

#[tokio::test]
async fn default_branch_changes_serialize_on_sqlite() {
    let temp = tempfile::tempdir().expect("temporary SQLite directory");
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        temp.path().join("test.db").display()
    );
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 3)
        .await
        .expect("connect to SQLite database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    prove_default_branch_changes_serialize(db).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn default_branch_changes_serialize_on_server_database() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 3)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    prove_default_branch_changes_serialize(db).await;
}

/// An edit of a release with nobody asking whether it may be made.
#[allow(clippy::too_many_arguments)]
async fn update_release_guarded_unchecked(
    db: DatabaseConnection,
    repo_id: i64,
    id: i64,
    title: Option<String>,
    body: Option<String>,
    is_draft: Option<bool>,
    is_prerelease: Option<bool>,
    allow_publish: bool,
) -> anyhow::Result<rg_db::ops::release_ops::ReleaseUpdateOutcome> {
    rg_db::ops::release_ops::update_guarded_checked(
        &db,
        repo_id,
        id,
        title,
        body,
        is_draft,
        is_prerelease,
        chrono::Utc::now(),
        allow_publish,
        |_| Box::pin(std::future::ready(Ok(()))),
        |_, _, _| Box::pin(std::future::ready(Ok(()))),
    )
    .await
}

/// What of a release waits for what, on PostgreSQL, MySQL and MariaDB, without
/// sleeps. It has four connections of its own, so that the two sides, the look
/// at who waits and the `FOR UPDATE NOWAIT` probes each have one.
///
/// A task of its own: inside the test that calls it, the two together need more
/// stack than the thread of a test has.
fn release_locks_hold(
    database_url: String,
    repo_id: i64,
    user_id: i64,
    release_id: i64,
    suffix: String,
    board_now: chrono::DateTime<chrono::Utc>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let lock_db =
            rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
                .await
                .expect("connect dedicated pool for release lock-wait assertions");
        let backend = lock_db.get_database_backend();

        let assert_row_locked_nowait = |probe_db: DatabaseConnection,
                                        table: &'static str,
                                        row_id: i64| async move {
            let probe_tx = probe_db.begin().await.expect("begin NOWAIT probe");
            let sql = format!("SELECT id FROM {table} WHERE id = {row_id} FOR UPDATE NOWAIT");
            let probe = probe_tx
                .query_one_raw(Statement::from_string(backend, sql))
                .await;
            probe_tx.rollback().await.expect("roll back NOWAIT probe");
            assert!(
                probe.is_err(),
                "expected {table}#{row_id} to be exclusively locked (NOWAIT must fail), got {probe:?}"
            );
        };

        async fn wait_for_db_lock_wait<T>(
            probe_db: DatabaseConnection,
            backend: DatabaseBackend,
            table_hint: &'static str,
            task: &tokio::task::JoinHandle<T>,
        ) {
            let query = match backend {
                DatabaseBackend::Postgres => format!(
                    "SELECT 1 AS held FROM pg_stat_activity \
                     WHERE wait_event_type = 'Lock' \
                       AND datname = current_database() \
                       AND cardinality(pg_blocking_pids(pid)) > 0 \
                       AND query LIKE '%{table_hint}%'"
                ),
                DatabaseBackend::MySql => format!(
                    "SELECT 1 AS held FROM information_schema.processlist \
                     WHERE db = DATABASE() \
                       AND id <> CONNECTION_ID() \
                       AND command IN ('Execute', 'Query') \
                       AND info LIKE '%{table_hint}%'"
                ),
                _ => unreachable!("server database smoke only runs on Postgres or MySQL/MariaDB"),
            };
            let needed_observations = if backend == DatabaseBackend::Postgres {
                1usize
            } else {
                10usize
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            let mut seen = 0usize;
            loop {
                assert!(
                    !task.is_finished(),
                    "competitor finished without waiting on {table_hint} lock"
                );
                let waiting = probe_db
                    .query_one_raw(Statement::from_string(backend, query.clone()))
                    .await
                    .expect("query database lock wait state")
                    .is_some();
                if waiting {
                    seen += 1;
                    if seen >= needed_observations {
                        assert!(
                            !task.is_finished(),
                            "competitor finished while verifying {table_hint} lock wait"
                        );
                        break;
                    }
                } else {
                    seen = 0;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for database to report lock wait on {table_hint}"
                );
                tokio::task::yield_now().await;
            }
        }

        // Part 4A (Round 3 #2): an uncommitted repository-locked protected-tag
        // revocation blocks release publication until commit, preventing both
        // PostgreSQL READ COMMITTED split reads (`load_verified` 500) and
        // MySQL/MariaDB REPEATABLE READ stale snapshots.
        let draft_for_policy = match update_release_guarded_unchecked(
            lock_db.clone(),
            repo_id,
            release_id,
            None,
            None,
            Some(true),
            None,
            true,
        )
        .await
        .expect("unpublish for policy lock-wait test")
        {
            rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(rec) => *rec.release,
            other => panic!("smoke-test release still exists: {other:?}"),
        };
        assert!(draft_for_policy.is_draft);

        let rev_name = format!("relrev{suffix}");
        let revoked_actor = rg_db::ops::user_ops::create_user(
            &lock_db,
            &rev_name,
            &format!("{rev_name}@example.invalid"),
            "unused",
            "Release Lock Test Actor",
        )
        .await
        .expect("create actor for release policy lock test");
        rg_db::ops::repo_collaborator_ops::create(
            &lock_db,
            rg_db::entities::repo_collaborator::ActiveModel {
                repo_id: Set(repo_id),
                user_id: Set(revoked_actor.id),
                permission: Set("write".to_string()),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            },
        )
        .await
        .expect("grant collaborator write access");
        let tag_rule = rg_db::ops::protected_tag_ops::create_with_push_grants(
            &lock_db,
            Some(user_id),
            rg_db::entities::protected_tag::ActiveModel {
                id: NotSet,
                repo_id: Set(repo_id),
                pattern: Set("v*".to_string()),
                allowed_user_ids: Set(None),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
            },
            Some(vec![user_id, revoked_actor.id]),
        )
        .await
        .expect("create protected tag rule");

        let admin_tx = lock_db.begin().await.expect("begin admin revocation tx");
        rg_db::ops::administration_ops::lock_repository(&admin_tx, repo_id)
            .await
            .expect("admin locks repository");
        let held = rg_db::user_grants::lock_principals(&admin_tx, &[user_id])
            .await
            .expect("admin locks principals");
        rg_db::user_grants::replace(
            &admin_tx,
            &held,
            rg_db::user_grants::Target::ProtectedTag(tag_rule.id),
            Some(&[user_id]),
        )
        .await
        .expect("admin writes uncommitted revocation");

        let db_pub = lock_db.clone();
        let repo_id_pub = repo_id;
        let rel_id_pub = release_id;
        let actor_id_pub = revoked_actor.id;
        let pub_task = tokio::spawn(async move {
            rg_core::release::service::update_release_guarded(
                &db_pub,
                repo_id_pub,
                rel_id_pub,
                Some("Must see revocation"),
                None,
                Some(false),
                None,
                actor_id_pub,
                true,
            )
            .await
        });
        wait_for_db_lock_wait(lock_db.clone(), backend, "repositories", &pub_task).await;
        assert_row_locked_nowait(lock_db.clone(), "repositories", repo_id).await;

        admin_tx.commit().await.expect("commit admin revocation");
        let pub_err = pub_task
            .await
            .expect("join policy race publisher")
            .expect_err("publisher must observe committed revocation and refuse");
        assert!(
            pub_err.is::<rg_core::error::Conflict>(),
            "expected Conflict after waiting on repo lock, got: {pub_err:#}"
        );
        let still_draft_after_revoke = rg_db::ops::release_ops::find_by_id(&lock_db, release_id)
            .await
            .expect("re-read release after revocation")
            .expect("release still exists");
        assert!(still_draft_after_revoke.is_draft);

        // Clean up tag protection rule before Part 4B.
        assert!(
            rg_db::ops::protected_tag_ops::delete_by_id(&lock_db, Some(user_id), tag_rule.id)
                .await
                .expect("delete temporary tag rule")
        );

        // Part 4B (Round 3 #4): two concurrent publish attempts serialize
        // deterministically under repository + release locks. A stays held via
        // oneshot until the database confirms B is waiting on the lock and
        // NOWAIT confirms both the repository and release rows are held.
        let (a_locked_tx, a_locked_rx) = tokio::sync::oneshot::channel::<()>();
        let (a_release_tx, a_release_rx) = tokio::sync::oneshot::channel::<()>();
        let db_a = lock_db.clone();
        let db_b = lock_db.clone();
        let repo_id_race = repo_id;
        let rel_id = release_id;
        let owner_id_race = user_id;
        let task_a = tokio::spawn(async move {
            rg_db::ops::release_ops::update_guarded_checked(
                &db_a,
                repo_id_race,
                rel_id,
                Some("Race winner".to_string()),
                None,
                Some(false),
                None,
                chrono::Utc::now(),
                true,
                move |tx| {
                    Box::pin(async move {
                        let live = rg_db::entities::repository::Entity::find_by_id(repo_id_race)
                            .filter(rg_db::entities::repository::Column::DeletedAt.is_null())
                            .one(tx)
                            .await?;
                        assert!(live.is_some(), "repository must be live");
                        Ok(())
                    })
                },
                move |_tx, _current, _publishing| {
                    Box::pin(async move {
                        a_locked_tx.send(()).expect("notify A holds locks");
                        a_release_rx.await.expect("wait for release signal");
                        Ok(())
                    })
                },
            )
            .await
        });
        a_locked_rx.await.expect("task A acquired locks");
        assert_row_locked_nowait(lock_db.clone(), "repositories", repo_id).await;
        assert_row_locked_nowait(lock_db.clone(), "releases", release_id).await;

        let task_b = tokio::spawn(async move {
            rg_core::release::service::update_release_guarded(
                &db_b,
                repo_id_race,
                rel_id,
                Some("Race follower"),
                None,
                Some(false),
                None,
                owner_id_race,
                true,
            )
            .await
        });
        wait_for_db_lock_wait(lock_db.clone(), backend, "repositories", &task_b).await;
        a_release_tx.send(()).expect("release task A");

        let out_a = task_a.await.expect("join A").expect("guarded publish A");
        let out_b = task_b.await.expect("join B").expect("guarded publish B");
        match (out_a, out_b) {
            (
                rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(rec_a),
                rg_core::release::service::ReleaseUpdate::Updated(rec_b),
            ) => {
                assert!(
                    rec_a.published && rec_a.draft_changed == Some(false),
                    "holder of locks must claim the single publish: {rec_a:?}"
                );
                assert!(
                    !rec_b.published && rec_b.draft_changed.is_none(),
                    "second concurrent publisher must wait on lock and observe published=false: {rec_b:?}"
                );
            }
            other => panic!("expected two Updated outcomes, got {other:?}"),
        }

        // Part 4C (Round 4 #1): DELETE holds the release row lock (without
        // holding the repository lock, matching `delete_release_metadata`).
        // Both PATCH (`update_release_guarded`) and POST draft-resume
        // (`publish_release`) execute the real permission check (`verify_repo`),
        // wait on the release row lock BEFORE any plain SELECT, and once
        // DELETE commits MUST return 404 NotFound("release") without events.
        // Red before the lock-before-SELECT fix on MySQL/MariaDB REPEATABLE
        // READ, green on PostgreSQL.
        //
        // 4C-1: PATCH vs held DELETE
        let del_patch_draft = rg_db::ops::release_ops::create(
            &lock_db,
            rg_db::entities::release::ActiveModel {
                id: NotSet,
                repo_id: Set(repo_id),
                tag_name: Set(format!("v-del-patch-{suffix}")),
                target_commitish: Set("main".to_string()),
                title: Set("Patch vs delete".to_string()),
                body: Set(None),
                is_draft: Set(true),
                is_prerelease: Set(false),
                author_id: Set(Some(user_id)),
                created_at: Set(board_now),
                updated_at: Set(board_now),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
            },
        )
        .await
        .expect("create draft for PATCH vs DELETE race");
        let del_patch_tx = lock_db.begin().await.expect("begin PATCH DELETE tx");
        rg_db::ops::release_ops::lock(&del_patch_tx, del_patch_draft.id)
            .await
            .expect("DELETE locks release row");
        assert!(
            rg_db::ops::release_ops::delete_by_id(&del_patch_tx, del_patch_draft.id)
                .await
                .expect("DELETE removes release row in tx")
        );
        let db_patch = lock_db.clone();
        let repo_id_del = repo_id;
        let owner_id_del = user_id;
        let del_patch_id = del_patch_draft.id;
        let patch_vs_del = tokio::spawn(async move {
            rg_core::release::service::update_release_guarded(
                &db_patch,
                repo_id_del,
                del_patch_id,
                Some("Should 404"),
                None,
                Some(false),
                None,
                owner_id_del,
                true,
            )
            .await
        });
        wait_for_db_lock_wait(lock_db.clone(), backend, "releases", &patch_vs_del).await;
        assert_row_locked_nowait(lock_db.clone(), "releases", del_patch_draft.id).await;
        del_patch_tx.commit().await.expect("commit PATCH DELETE tx");
        let patch_err = patch_vs_del
            .await
            .expect("join PATCH vs DELETE")
            .expect_err("PATCH of deleted draft must refuse with 404, not publish");
        let patch_nf = patch_err
            .downcast_ref::<rg_core::error::NotFound>()
            .unwrap_or_else(|| panic!("expected NotFound(\"release\"), got: {patch_err:#}"));
        assert_eq!(patch_nf.resource, "release");

        // 4C-2: POST draft-resume vs held DELETE
        let post_git_dir = tempfile::tempdir().expect("tempdir for POST vs DELETE bare repo");
        let bare_path = post_git_dir.path().join("repo.git");
        let git = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway");
        assert!(git
            .run(&["init", "--bare", &bare_path.to_string_lossy()], None)
            .unwrap()
            .success());
        let work_path = post_git_dir.path().join("work");
        assert!(git
            .run(
                &[
                    "clone",
                    &bare_path.to_string_lossy(),
                    &work_path.to_string_lossy()
                ],
                None
            )
            .unwrap()
            .success());
        std::fs::write(work_path.join("README.md"), "hello\n").unwrap();
        let post_tag = format!("v-del-post-{suffix}");
        for args in [
            vec!["config", "user.name", "Smoke"],
            vec!["config", "user.email", "smoke@example.invalid"],
            vec!["add", "README.md"],
            vec!["commit", "-m", "init"],
            vec!["branch", "-M", "main"],
            vec!["push", "-u", "origin", "main"],
            vec!["tag", post_tag.as_str()],
            vec!["push", "origin", post_tag.as_str()],
        ] {
            let out = git.run(&args, Some(&work_path)).unwrap();
            assert!(out.success(), "git {args:?} failed: {}", out.stderr_str());
        }
        let del_post_draft = rg_db::ops::release_ops::create(
            &lock_db,
            rg_db::entities::release::ActiveModel {
                id: NotSet,
                repo_id: Set(repo_id),
                tag_name: Set(post_tag.clone()),
                target_commitish: Set("main".to_string()),
                title: Set("Post vs delete".to_string()),
                body: Set(None),
                is_draft: Set(true),
                is_prerelease: Set(false),
                author_id: Set(Some(user_id)),
                created_at: Set(board_now),
                updated_at: Set(board_now),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
            },
        )
        .await
        .expect("create draft for POST vs DELETE race");
        let del_post_tx = lock_db.begin().await.expect("begin POST DELETE tx");
        rg_db::ops::release_ops::lock(&del_post_tx, del_post_draft.id)
            .await
            .expect("DELETE locks POST draft row");
        assert!(
            rg_db::ops::release_ops::delete_by_id(&del_post_tx, del_post_draft.id)
                .await
                .expect("DELETE removes POST draft row in tx")
        );
        let db_post = lock_db.clone();
        let bare_for_post = bare_path.clone();
        let post_tag_clone = post_tag.clone();
        let post_vs_del = tokio::spawn(async move {
            rg_core::release::service::publish_release(
                &db_post,
                &bare_for_post,
                repo_id_del,
                owner_id_del,
                &post_tag_clone,
                "Post vs delete",
                None,
                "main",
                false,
                false,
                |_| {},
            )
            .await
        });
        wait_for_db_lock_wait(lock_db.clone(), backend, "releases", &post_vs_del).await;
        assert_row_locked_nowait(lock_db.clone(), "releases", del_post_draft.id).await;
        del_post_tx.commit().await.expect("commit POST DELETE tx");
        let post_err = post_vs_del
            .await
            .expect("join POST vs DELETE")
            .expect_err("POST resume of deleted draft must refuse with 404, not publish");
        let post_nf = post_err
            .downcast_ref::<rg_core::error::NotFound>()
            .unwrap_or_else(|| panic!("expected NotFound(\"release\"), got: {post_err:#}"));
        assert_eq!(post_nf.resource, "release");

        lock_db.close().await.expect("close lock test pool");
    })
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn migrations_crud_counters_and_fts_work_on_server_database() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("dbsmoke{suffix}");
    let repo_name = format!("crossbackendrepo{suffix}");
    let repo_update_term = format!("repoupdatedneedle{suffix}");
    let repo_restore_term = format!("reporestoredneedle{suffix}");
    let wiki_term = format!("crossbackendneedle{suffix}");
    let first_wiki_edit_term = format!("firstwikiedit{suffix}");
    let second_wiki_edit_term = format!("secondwikiedit{suffix}");
    let first_wiki_edit_content = format!("first concurrent server edit {first_wiki_edit_term}");
    let second_wiki_edit_content = format!("second concurrent server edit {second_wiki_edit_term}");

    let user = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Database Smoke",
    )
    .await
    .expect("create user");

    let (first, second, third, fourth, fifth) = tokio::join!(
        rg_db::ops::user_ops::record_failed_login(&db, user.id, 5),
        rg_db::ops::user_ops::record_failed_login(&db, user.id, 5),
        rg_db::ops::user_ops::record_failed_login(&db, user.id, 5),
        rg_db::ops::user_ops::record_failed_login(&db, user.id, 5),
        rg_db::ops::user_ops::record_failed_login(&db, user.id, 5),
    );
    for result in [first, second, third, fourth, fifth] {
        result.expect("atomically record concurrent failed login");
    }
    let locked_user = rg_db::ops::user_ops::find_by_id(&db, user.id)
        .await
        .expect("read locked user")
        .expect("locked user exists");
    use rg_db::entities::notification_delivery as delivery;
    use sea_orm::PaginatorTrait;
    let notices = || {
        delivery::Entity::find()
            .filter(delivery::Column::UserId.eq(user.id))
            .filter(delivery::Column::EventKey.eq("account_locked"))
            .filter(delivery::Column::Channel.eq("email"))
    };
    assert_eq!(notices().count(&db).await.unwrap(), 1);
    assert_eq!(locked_user.login_attempts, 5);
    assert!(locked_user.locked_until.is_some());
    // Shorten the lock so extending it is visible even on a seconds-only DB.
    let mut shortened: rg_db::entities::user::ActiveModel = locked_user.into();
    shortened.locked_until = Set(chrono::DateTime::from_timestamp(
        chrono::Utc::now().timestamp() + 60,
        0,
    ));
    let locked_user = shortened.update(&db).await.expect("shorten lock window");
    assert!(rg_db::ops::user_ops::record_failed_login(&db, user.id, 5)
        .await
        .expect("record failed login inside standing lock"));
    let still_locked = rg_db::ops::user_ops::find_by_id(&db, user.id)
        .await
        .expect("read still-locked user")
        .expect("still-locked user exists");
    assert_eq!(
        still_locked.locked_until, locked_user.locked_until,
        "a failure inside the lock moved its end"
    );
    assert_eq!(still_locked.login_attempts, 5);
    let mut expired: rg_db::entities::user::ActiveModel = still_locked.into();
    expired.locked_until = Set(Some(chrono::Utc::now() - chrono::Duration::minutes(1)));
    expired.update(&db).await.unwrap();
    assert!(rg_db::ops::user_ops::record_failed_login(&db, user.id, 1)
        .await
        .unwrap());
    assert_eq!(notices().count(&db).await.unwrap(), 1);
    let relocked = rg_db::ops::user_ops::find_by_id(&db, user.id)
        .await
        .expect("read relocked user")
        .expect("relocked user exists");
    assert!(
        rg_db::ops::user_ops::reset_login_failures_if_open(&db, &relocked)
            .await
            .expect("a standing lock is an outcome")
            .is_none(),
        "a password that was right lifted a standing lock"
    );
    let mut unlocked: rg_db::entities::user::ActiveModel = relocked.into();
    unlocked.locked_until = Set(None);
    unlocked.login_attempts = Set(0);
    unlocked.update(&db).await.expect("lift the lock");

    let now = chrono::Utc::now();
    let repo = rg_db::ops::repo_ops::create(
        &db,
        rg_db::entities::repository::ActiveModel {
            id: NotSet,
            owner_id: Set(user.id),
            name: Set(repo_name.clone()),
            description: Set(Some("cross backend repository search".to_string())),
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
    assert_eq!(
        repo_fts_snapshot(&db, repo.id).await,
        Some((
            repo_name.clone(),
            "cross backend repository search".to_string()
        )),
        "the repository INSERT trigger did not publish the source snapshot"
    );

    // card_61e4278d15e3: grouped CI publication is arbitrated by a durable
    // `(repo_id, group_name)` row. Prove the server backends lock that exact key
    // rather than the whole repository, the whole lock table, or this process.
    // SQLite has a single writer by design and is covered by rg-ci's full
    // concurrent trigger tests; PostgreSQL/MySQL are where row-level scope must
    // be demonstrated explicitly.
    let other_repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(user.id, None, &format!("lockscope{suffix}")),
    )
    .await
    .expect("create second repository for concurrency-lock scope");
    let held = db.begin().await.expect("begin held group transaction");
    rg_db::ops::pipeline_ops::acquire_pipeline_concurrency_lock(
        &held,
        repo.id,
        "deploy-production",
    )
    .await
    .expect("hold first CI concurrency group");

    let different_group_db = db.clone();
    let different_group_repo = repo.id;
    let different_group = tokio::spawn(async move {
        let tx = different_group_db
            .begin()
            .await
            .expect("begin different-group transaction");
        rg_db::ops::pipeline_ops::acquire_pipeline_concurrency_lock(
            &tx,
            different_group_repo,
            "nightly-audit",
        )
        .await
        .expect("different group must not wait for the held group");
        tx.rollback().await.expect("rollback different-group probe");
    });
    let different_repo_db = db.clone();
    let different_repo_id = other_repo.id;
    let different_repo = tokio::spawn(async move {
        let tx = different_repo_db
            .begin()
            .await
            .expect("begin different-repository transaction");
        rg_db::ops::pipeline_ops::acquire_pipeline_concurrency_lock(
            &tx,
            different_repo_id,
            "deploy-production",
        )
        .await
        .expect("same group name in another repository must not wait");
        tx.rollback()
            .await
            .expect("rollback different-repository probe");
    });
    let (different_group_result, different_repo_result) =
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(different_group, different_repo)
        })
        .await
        .expect("unrelated CI concurrency keys serialized globally");
    different_group_result.expect("different-group probe task panicked");
    different_repo_result.expect("different-repository probe task panicked");

    let same_group_db = db.clone();
    let same_group_repo = repo.id;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let mut same_group = tokio::spawn(async move {
        let tx = same_group_db
            .begin()
            .await
            .expect("begin same-group transaction");
        started_tx.send(()).expect("announce same-group attempt");
        rg_db::ops::pipeline_ops::acquire_pipeline_concurrency_lock(
            &tx,
            same_group_repo,
            "deploy-production",
        )
        .await
        .expect("same group acquires after its predecessor commits");
        tx.rollback().await.expect("rollback same-group probe");
    });
    started_rx.await.expect("same-group probe started");
    assert_probe_stays_blocked(
        &mut same_group,
        "the same repository/group key was not held until transaction commit",
    )
    .await;
    held.commit().await.expect("release held CI group");
    tokio::time::timeout(std::time::Duration::from_secs(3), same_group)
        .await
        .expect("same group did not resume after commit")
        .expect("same-group probe task panicked");

    // card_e7e839ab9027: the queue of a group is read from the rows alone, by a
    // correlated subquery and a locking read each server spells its own way.
    let mut queue = Vec::new();
    for commit in ["a", "b"] {
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline_row(
            &db,
            rg_db::ops::pipeline_ops::NewPipeline {
                repo_id: other_repo.id,
                commit_sha: &commit.repeat(40),
                ref_name: "refs/heads/main",
                trigger_type: "push",
                triggered_by: None,
                concurrency_group: Some("queue"),
                dispatch_inputs: None,
                base_branch: None,
                head_branch: None,
                previous_sha: None,
                schedule: None,
                run_name: None,
            },
        )
        .await
        .expect("queue a pipeline");
        let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "build", 0)
            .await
            .expect("queue a stage");
        let job = rg_db::ops::pipeline_ops::create_job(
            &db,
            stage.id,
            "build",
            "echo",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            Some("on_success"),
            None,
        )
        .await
        .expect("queue a job");
        queue.push((pipeline, job.id));
    }
    let offered = || async {
        rg_db::ops::pipeline_ops::find_pending_job_matching_labels(&db, other_repo.id, &[])
            .await
            .expect("poll for a job of the queue")
            .map(|job| job.id)
    };
    assert_eq!(
        offered().await,
        Some(queue[0].1),
        "the first holds the group"
    );
    let rows = [queue[0].0.clone(), queue[1].0.clone()];
    assert_eq!(
        rg_db::ops::pipeline_concurrency_ops::waits_for(&db, &rows)
            .await
            .expect("ask who waits"),
        std::collections::HashMap::from([(rows[1].id, rows[0].id)])
    );
    // The first is at work on a runner, which has to stop it before the second
    // begins (card_61894acf4908).
    let (runner, _token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        other_repo.id,
        "deploys",
        "[]",
        None,
        None,
        None,
    )
    .await
    .expect("register a runner");
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET status = 'running', runner_id = {} WHERE id = {}",
        runner.id, queue[0].1
    ))
    .await
    .expect("start the first job");
    rg_db::ops::pipeline_ops::cancel_pipeline_chain(&db, rows[0].id)
        .await
        .expect("cancel the first");
    assert_eq!(offered().await, None, "the first is still being stopped");
    assert_eq!(
        rg_db::ops::pipeline_concurrency_ops::waits_for(&db, &rows)
            .await
            .expect("ask who waits"),
        std::collections::HashMap::from([(rows[1].id, rows[0].id)])
    );
    let stopped = rg_db::ops::pipeline_ops::get_job(&db, queue[0].1)
        .await
        .expect("read the first job")
        .expect("the first job exists");
    rg_db::ops::pipeline_ops::finish_runner_job(
        &db,
        runner.id,
        &stopped,
        "failed",
        Some(-1),
        None,
        None,
    )
    .await
    .expect("report the end of the first job");
    assert_eq!(offered().await, Some(queue[1].1), "the second has its turn");
    let tx = db.begin().await.expect("begin a trigger");
    rg_db::ops::pipeline_ops::acquire_pipeline_concurrency_lock(&tx, other_repo.id, "queue")
        .await
        .expect("lock the queue");
    assert!(
        rg_db::ops::pipeline_concurrency_ops::make_room_for_a_pipeline(
            &tx,
            other_repo.id,
            rg_db::ops::pipeline_concurrency_ops::Joining {
                group: "queue",
                cancel_in_progress: false,
                roll_up: true,
            },
        )
        .await
        .expect("take a place")
        .is_empty(),
        "the one that holds the group was cancelled"
    );
    // While the place is taken the holder cannot finish, so nobody that waits
    // behind it can start and be cancelled in the middle.
    let finishing_db = db.clone();
    let holder = rows[1].id;
    let mut finishing = tokio::spawn(async move {
        rg_db::ops::pipeline_ops::cancel_pipeline_chain(&finishing_db, holder)
            .await
            .expect("the holder finishes afterwards")
    });
    assert_probe_stays_blocked(
        &mut finishing,
        "the pipeline that holds the group finished under a trigger taking its place",
    )
    .await;
    tx.commit().await.expect("take the place");
    assert!(finishing.await.expect("the finishing task panicked"));

    // card_3b276cf69985: what comes late is added and canceled in one transaction,
    // which asks its questions under the lock of the group.
    let tx = db.begin().await.expect("begin a late trigger");
    rg_db::ops::pipeline_ops::acquire_pipeline_concurrency_lock(&tx, other_repo.id, "queue")
        .await
        .expect("lock the queue");
    assert!(
        rg_db::ops::pull_request_ops::find_by_repo_and_number(&tx, other_repo.id, i64::MAX)
            .await
            .expect("look for the head of a pull request")
            .is_none()
    );
    assert!(rg_db::ops::pipeline_ops::find_merge_group_pipeline(
        &tx,
        other_repo.id,
        &"c".repeat(40)
    )
    .await
    .expect("look for the pipeline of a merge group")
    .is_none());
    let late = rg_db::ops::pipeline_ops::create_pipeline_row(
        &tx,
        rg_db::ops::pipeline_ops::NewPipeline {
            repo_id: other_repo.id,
            commit_sha: &"c".repeat(40),
            ref_name: "refs/heads/main",
            trigger_type: "push",
            triggered_by: None,
            concurrency_group: Some("queue"),
            dispatch_inputs: None,
            base_branch: None,
            head_branch: None,
            previous_sha: None,
            schedule: None,
            run_name: None,
        },
    )
    .await
    .expect("add a late pipeline");
    rg_db::ops::pipeline_concurrency_ops::give_way(&tx, late.id, "queue", "it is a test")
        .await
        .expect("give way");
    tx.commit().await.expect("write the late pipeline down");
    let late = rg_db::ops::pipeline_ops::get_pipeline(&db, late.id)
        .await
        .expect("read the late pipeline")
        .expect("the late pipeline is there");
    assert_eq!(late.status, "canceled");

    // card_04db226ae9b3: the same normalized grant writer and lock sequence must
    // behave identically on PostgreSQL and MySQL. CI invokes this ignored smoke
    // once per disposable server database; SQLite has a dedicated deterministic
    // integration test in rg-db.
    let branch = rg_db::ops::protected_branch_ops::create_with_push_grants(
        &db,
        None,
        rg_db::entities::protected_branch::ActiveModel {
            repo_id: Set(repo.id),
            branch_name: Set(format!("grant-{suffix}")),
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
            ..Default::default()
        },
        Some(vec![user.id]),
    )
    .await
    .expect("create cross-backend branch grant");
    let tag = rg_db::ops::protected_tag_ops::create_with_push_grants(
        &db,
        None,
        rg_db::entities::protected_tag::ActiveModel {
            repo_id: Set(repo.id),
            pattern: Set(format!("grant-{suffix}-*")),
            allowed_user_ids: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
        Some(vec![user.id]),
    )
    .await
    .expect("create cross-backend tag grant");

    let mut branch_update = branch.clone();
    branch_update.require_signed_commits = true;
    branch_update.updated_at = chrono::Utc::now();
    let branch = rg_db::ops::protected_branch_ops::update_with_push_grants(
        &db,
        None,
        branch_update,
        Some(vec![user.id]),
    )
    .await
    .expect("update cross-backend protected branch and grants")
    .expect("the cross-backend protected branch still exists");
    assert!(branch.require_signed_commits);

    let mut tag_update = tag.clone();
    tag_update.updated_at = chrono::Utc::now();
    let tag = rg_db::ops::protected_tag_ops::update_with_push_grants(
        &db,
        None,
        tag_update,
        vec![user.id],
    )
    .await
    .expect("update cross-backend protected tag and grants")
    .expect("the cross-backend protected tag still exists");

    let doomed_branch = rg_db::ops::protected_branch_ops::create_with_push_grants(
        &db,
        None,
        rg_db::entities::protected_branch::ActiveModel {
            repo_id: Set(repo.id),
            branch_name: Set(format!("doomed-{suffix}")),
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
            ..Default::default()
        },
        Some(vec![user.id]),
    )
    .await
    .expect("create doomed cross-backend branch grant");
    assert!(
        rg_db::ops::protected_branch_ops::delete_by_id(&db, None, doomed_branch.id)
            .await
            .expect("delete doomed cross-backend branch")
    );
    let mut deleted_branch_update = doomed_branch;
    deleted_branch_update.updated_at = chrono::Utc::now();
    assert!(
        rg_db::ops::protected_branch_ops::update_with_push_grants(
            &db,
            None,
            deleted_branch_update,
            Some(vec![user.id]),
        )
        .await
        .expect("classify absent cross-backend protected branch")
        .is_none(),
        "an absent protected branch must be an ordinary outcome on every backend"
    );

    let doomed_tag = rg_db::ops::protected_tag_ops::create_with_push_grants(
        &db,
        None,
        rg_db::entities::protected_tag::ActiveModel {
            repo_id: Set(repo.id),
            pattern: Set(format!("doomed-{suffix}-*")),
            allowed_user_ids: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
        Some(vec![user.id]),
    )
    .await
    .expect("create doomed cross-backend tag grant");
    assert!(
        rg_db::ops::protected_tag_ops::delete_by_id(&db, None, doomed_tag.id)
            .await
            .expect("delete doomed cross-backend tag")
    );
    let mut deleted_tag_update = doomed_tag;
    deleted_tag_update.updated_at = chrono::Utc::now();
    assert!(
        rg_db::ops::protected_tag_ops::update_with_push_grants(
            &db,
            None,
            deleted_tag_update,
            vec![user.id],
        )
        .await
        .expect("classify absent cross-backend protected tag")
        .is_none(),
        "an absent protected tag must be an ordinary outcome on every backend"
    );

    let environment = rg_db::ops::ci_environment_ops::create_with_approvers(
        &db,
        None,
        rg_db::entities::ci_environment::ActiveModel {
            repo_id: Set(repo.id),
            name: Set(format!("grant-{suffix}")),
            protected: Set(true),
            required_approvals: Set(1),
            allowed_approver_ids: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
        vec![user.id],
    )
    .await
    .expect("create cross-backend environment grant");
    let environment = rg_db::ops::ci_environment_ops::update_with_approvers(
        &db,
        None,
        environment.id,
        repo.id,
        format!("grant-{suffix}-updated"),
        true,
        1,
        chrono::Utc::now(),
        vec![user.id],
    )
    .await
    .expect("update cross-backend environment and grants")
    .expect("the cross-backend environment still exists");
    assert_eq!(environment.name, format!("grant-{suffix}-updated"));
    let grant_targets = [
        rg_db::user_grants::Target::ProtectedBranch(branch.id),
        rg_db::user_grants::Target::ProtectedTag(tag.id),
        rg_db::user_grants::Target::CiEnvironment(environment.id),
    ];

    let inactive = rg_db::ops::user_ops::create_user(
        &db,
        &format!("inactive{suffix}"),
        &format!("inactive{suffix}@example.invalid"),
        "unused",
        "Inactive Grant Principal",
    )
    .await
    .expect("create inactive grant principal");
    rg_db::ops::user_ops::update_by_id(&db, inactive.id, None, None, None, Some(false))
        .await
        .expect("deactivate grant principal")
        .expect("inactive grant principal exists");
    let retiring = rg_db::ops::user_ops::create_user(
        &db,
        &format!("retiring{suffix}"),
        &format!("retiring{suffix}@example.invalid"),
        "unused",
        "Retiring Grant Principal",
    )
    .await
    .expect("create retiring grant principal");
    assert!(rg_db::ops::user_ops::find_by_id(&db, retiring.id)
        .await
        .expect("preflight retiring principal")
        .is_some());
    assert!(
        rg_db::ops::user_ops::begin_user_retirement(&db, retiring.id)
            .await
            .expect("begin grant principal retirement")
    );

    for (invalid_id, expected) in [
        (i64::MAX, format!("grant user {} does not exist", i64::MAX)),
        (
            inactive.id,
            format!("grant user {} is inactive", inactive.id),
        ),
        (
            retiring.id,
            format!("grant user {} is being retired", retiring.id),
        ),
    ] {
        for target in grant_targets {
            let transaction = db.begin().await.expect("begin invalid grant write");
            let held = rg_db::user_grants::lock_principals(&transaction, &[invalid_id])
                .await
                .expect("lock the invalid principal");
            let error =
                rg_db::user_grants::replace(&transaction, &held, target, Some(&[invalid_id]))
                    .await
                    .expect_err("cross-backend invalid principal must be rejected");
            assert_eq!(
                rg_db::user_grants::invalid_principal_message(&error).as_deref(),
                Some(expected.as_str()),
                "different cross-backend semantic for {target:?}: {error:#}"
            );
            transaction
                .rollback()
                .await
                .expect("roll back invalid cross-backend grant write");
        }
    }
    assert_eq!(
        rg_db::user_grants::load_verified(
            &db,
            grant_targets[0],
            branch.allowed_push_user_ids.as_deref(),
        )
        .await
        .expect("load cross-backend branch grants"),
        vec![user.id]
    );
    assert_eq!(
        rg_db::user_grants::load_verified(&db, grant_targets[1], tag.allowed_user_ids.as_deref(),)
            .await
            .expect("load cross-backend tag grants"),
        vec![user.id]
    );
    assert_eq!(
        rg_db::user_grants::load_verified(
            &db,
            grant_targets[2],
            environment.allowed_approver_ids.as_deref(),
        )
        .await
        .expect("load cross-backend environment grants"),
        vec![user.id]
    );

    let mut updated_repo: rg_db::entities::repository::ActiveModel = repo.clone().into();
    updated_repo.description = Set(Some(repo_update_term.clone()));
    updated_repo.updated_at = Set(chrono::Utc::now());
    let repo = updated_repo
        .update(&db)
        .await
        .expect("update repository metadata through the source row");
    assert_eq!(
        repo_fts_snapshot(&db, repo.id).await,
        Some((repo_name.clone(), repo_update_term.clone())),
        "the repository UPDATE trigger did not replace the FTS snapshot"
    );

    // card_9d3b68368396: open-PR head refresh uses the same snapshot CAS on
    // SQLite, PostgreSQL and MySQL, including the nullable state of a deleted
    // branch. The deterministic overtaken-writer interleaving lives beside the
    // primitive in rg-db; this server smoke proves the generated predicates and
    // NULL transition have the same external result on both server dialects.
    let pr_now = chrono::Utc::now();
    let initial_pr_head = "1111111111111111111111111111111111111111";
    let refreshed_pr_head = "2222222222222222222222222222222222222222";
    let recreated_pr_head = "3333333333333333333333333333333333333333";
    let head_pr = rg_db::ops::pull_request_ops::create(
        &db,
        rg_db::entities::pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            number: Set(1),
            title: Set("cross-backend head refresh".to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(user.id),
            reviewer_id: Set(None),
            head_branch: Set("feature".to_string()),
            base_branch: Set("main".to_string()),
            head_sha: Set(Some(initial_pr_head.to_string())),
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
            created_at: Set(pr_now),
            updated_at: Set(pr_now),
            closed_at: Set(None),
            merged_at: Set(None),
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
            closing_issues: sea_orm::NotSet,
        },
    )
    .await
    .expect("create cross-backend PR head fixture");
    let refreshed = rg_core::pull_request::refresh_open_heads(
        &db,
        repo.id,
        "feature",
        Some(refreshed_pr_head),
        |_| std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands)),
    )
    .await
    .expect("CAS-refresh the PR head");
    assert_eq!(refreshed.stale_rows, 0);
    assert_eq!(
        refreshed.open_prs[0].head_sha.as_deref(),
        Some(refreshed_pr_head)
    );
    let stale_swap = rg_db::ops::pull_request_ops::compare_and_swap_open_head_sha(
        &db,
        head_pr.id,
        Some(initial_pr_head),
        Some(recreated_pr_head),
    )
    .await
    .expect("run a stale PR-head compare-and-swap");
    assert!(
        stale_swap.is_none(),
        "a stale expected head must lose on every database backend"
    );
    let after_stale_swap = rg_db::ops::pull_request_ops::find_by_id(&db, head_pr.id)
        .await
        .expect("reload PR after stale compare-and-swap")
        .expect("cross-backend PR still exists");
    assert_eq!(
        after_stale_swap.head_sha.as_deref(),
        Some(refreshed_pr_head),
        "the losing writer must not roll the PR head back"
    );
    let deleted = rg_core::pull_request::refresh_open_heads(&db, repo.id, "feature", None, |_| {
        std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands))
    })
    .await
    .expect("clear the PR head for a deleted branch");
    assert_eq!(deleted.stale_rows, 0);
    assert_eq!(deleted.open_prs[0].head_sha, None);
    let recreated = rg_core::pull_request::refresh_open_heads(
        &db,
        repo.id,
        "feature",
        Some(recreated_pr_head),
        |_| std::future::ready(Ok(rg_core::pull_request::HeadConsent::Stands)),
    )
    .await
    .expect("restore the PR head after branch recreation");
    assert_eq!(recreated.stale_rows, 0);
    assert_eq!(
        recreated.open_prs[0].head_sha.as_deref(),
        Some(recreated_pr_head)
    );
    assert_eq!(recreated.open_prs[0].id, head_pr.id);

    assert!(
        rg_db::ops::repo_star_ops::toggle_star(&db, user.id, repo.id)
            .await
            .expect("create star")
    );
    rg_db::ops::repo_ops::update_stars_count(&db, repo.id)
        .await
        .expect("update star counter with backend-specific placeholders");
    let counted_repo =
        rg_db::ops::repo_ops::find_personal_by_owner_and_name(&db, user.id, &repo_name)
            .await
            .expect("read repository")
            .expect("repository exists");
    assert_eq!(counted_repo.stars_count, 1);

    let mut live_fork = namespace_repo(user.id, None, &format!("forklive{suffix}"));
    live_fork.origin_repo_id = Set(Some(repo.id));
    let live_fork = rg_db::ops::repo_ops::create(&db, live_fork)
        .await
        .expect("create live fork row");

    let mut deleted_fork = namespace_repo(user.id, None, &format!("forkgone{suffix}"));
    deleted_fork.origin_repo_id = Set(Some(repo.id));
    let deleted_fork = rg_db::ops::repo_ops::create(&db, deleted_fork)
        .await
        .expect("create deleted fork row");
    rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
        &db,
        deleted_fork.id,
        chrono::Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
    )
    .await
    .expect("soft-delete one fork before refreshing the count");

    rg_db::ops::repo_ops::update_forks_count(&db, repo.id)
        .await
        .expect("refresh fork counter with backend-specific atomic SQL");
    let counted_repo = rg_db::ops::repo_ops::find_by_id(&db, repo.id)
        .await
        .expect("read source after fork count refresh")
        .expect("source repository exists");
    assert_eq!(
        counted_repo.forks_count, 1,
        "only the live fork row contributes to forks_count"
    );

    // card_957cc2683f70: deleting an account retracts its stars through
    // `repo_stars.user_id ON DELETE CASCADE`, and the repositories they sat on
    // belong to other people, so `user_ops::delete_by_id` refreshes a whole
    // inventory of counters at once. That statement carries a variadic `IN`
    // list and a correlated subquery over its own target table — MySQL rejects
    // a subquery that reads the target in its `FROM` (error 1093) — so the
    // multi-id form needs proving on every backend, not just the single-id one
    // above.
    rg_db::ops::repo_ops::refresh_stars_counts(&db, &[repo.id, live_fork.id])
        .await
        .expect("refresh several star counters in one statement on every backend");
    let counted_repo = rg_db::ops::repo_ops::find_by_id(&db, repo.id)
        .await
        .expect("read source after batched star count refresh")
        .expect("source repository exists");
    assert_eq!(
        counted_repo.stars_count, 1,
        "the batched refresh lost the star the single-id refresh had counted"
    );
    let counted_fork = rg_db::ops::repo_ops::find_by_id(&db, live_fork.id)
        .await
        .expect("read fork after batched star count refresh")
        .expect("fork repository exists");
    assert_eq!(
        counted_fork.stars_count, 0,
        "the batched refresh credited one repository's stars to another"
    );

    // card_615e00843297: `repositories` used to hold one name per *account*, so
    // a personal repository and one in an organization the same account owns
    // could not share a name. The replacement — a `namespace_key` generated
    // column plus `UNIQUE (namespace_key, name)` — is spelled differently on
    // each backend (`STORED` here, `VIRTUAL` on MySQL, a table rebuild on
    // SQLite), so "the migration applied" is not the same claim as "it
    // enforces the right thing". Assert the behaviour, on the real server.
    let org = rg_db::ops::org_ops::create_org(
        &db,
        &format!("{username}org"),
        None,
        None,
        user.id,
        "public",
    )
    .await
    .expect("create an organization owned by the same account");

    // card_5c878b2468a6: run the same successful-write, retirement-claim and
    // completed-delete assertions as the focused server-backend test above.
    let org = exercise_organization_update_contract(&db, org, user.id, suffix).await;

    let twin = format!("twin{suffix}");
    let personal_twin = rg_db::ops::repo_ops::create(&db, namespace_repo(user.id, None, &twin))
        .await
        .expect("create the personal repository");
    let org_twin = rg_db::ops::repo_ops::create(&db, namespace_repo(user.id, Some(org.id), &twin))
        .await
        .expect(
            "the two namespaces still cannot hold the same name — the account-wide \
             constraint is still on this backend",
        );
    assert!(
        rg_db::ops::repo_ops::create(&db, namespace_repo(user.id, None, &twin))
            .await
            .is_err(),
        "a duplicate name inside one namespace was accepted — uniqueness has to stay \
         enforced by the database, not only by the service layer"
    );

    rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
        &db,
        personal_twin.id,
        chrono::Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
    )
    .await
    .expect("soft-delete the personal repository");
    let recreated_twin = rg_db::ops::repo_ops::create(&db, namespace_repo(user.id, None, &twin))
        .await
        .expect(
            "a soft-deleted repository still reserves its name: every lookup filters \
             `deleted_at IS NULL`, so recreating it surfaced as an anonymous 5xx",
        );

    let initial_wiki_content = format!("This page contains {wiki_term} for full text search.");
    let page = rg_core::wiki::service::create_page(
        &db,
        repo.id,
        "Home",
        &initial_wiki_content,
        Some("initial page"),
        Some(user.id),
    )
    .await
    .expect("create wiki page and synchronize FTS");

    let (wiki_results, wiki_total) = rg_core::search::service::search(
        &db,
        &format!("{wiki_term} repo:{username}/{repo_name}"),
        "wiki",
        Some(user.id),
        1,
        20,
    )
    .await
    .expect("search wiki FTS with repository filter");
    assert_eq!(wiki_total, 1);
    assert_eq!(wiki_results.first().map(|result| result.id), Some(page.id));

    let (first_edit, second_edit) = tokio::join!(
        rg_core::wiki::service::update_page(
            &db,
            repo.id,
            "Home",
            &first_wiki_edit_content,
            None,
            Some(user.id),
            None,
        ),
        rg_core::wiki::service::update_page(
            &db,
            repo.id,
            "Home",
            &second_wiki_edit_content,
            None,
            Some(user.id),
            None,
        ),
    );
    first_edit.expect("store the first concurrent wiki edit");
    second_edit.expect("store the second concurrent wiki edit");

    let revisions = rg_core::wiki::service::list_revisions(&db, repo.id, "Home")
        .await
        .expect("read concurrent wiki revisions");
    assert_eq!(
        revisions
            .iter()
            .map(|revision| revision.version)
            .collect::<Vec<_>>(),
        vec![2, 1],
        "parallel edits must leave one uniquely numbered revision each"
    );
    let current = rg_core::wiki::service::get_page(&db, repo.id, "Home")
        .await
        .expect("read current wiki page after concurrent edits")
        .expect("wiki page still exists");
    let mut preserved_states = revisions
        .iter()
        .map(|revision| revision.content.as_str())
        .chain(std::iter::once(current.content.as_str()))
        .collect::<Vec<_>>();
    preserved_states.sort_unstable();
    let mut expected_states = vec![
        initial_wiki_content.as_str(),
        first_wiki_edit_content.as_str(),
        second_wiki_edit_content.as_str(),
    ];
    expected_states.sort_unstable();
    assert_eq!(
        preserved_states, expected_states,
        "both successful edit texts must survive in current state or history"
    );

    let (current_wiki_term, superseded_wiki_term) = if current.content == first_wiki_edit_content {
        (&first_wiki_edit_term, &second_wiki_edit_term)
    } else if current.content == second_wiki_edit_content {
        (&second_wiki_edit_term, &first_wiki_edit_term)
    } else {
        panic!("concurrent updates left an unexpected current wiki state")
    };
    let (current_wiki_results, current_wiki_total) = rg_core::search::service::search(
        &db,
        &format!("{current_wiki_term} repo:{username}/{repo_name}"),
        "wiki",
        Some(user.id),
        1,
        20,
    )
    .await
    .expect("search the current concurrent wiki edit");
    assert_eq!(current_wiki_total, 1);
    assert_eq!(
        current_wiki_results.first().map(|result| result.id),
        Some(page.id),
        "FTS does not reflect the current source row"
    );
    let (_, superseded_wiki_total) = rg_core::search::service::search(
        &db,
        &format!("{superseded_wiki_term} repo:{username}/{repo_name}"),
        "wiki",
        Some(user.id),
        1,
        20,
    )
    .await
    .expect("search the superseded concurrent wiki edit");
    assert_eq!(
        superseded_wiki_total, 0,
        "FTS retained the superseded concurrent wiki content"
    );

    // Repository-local issue numbers under the same treatment. On a server
    // backend the losing insert reaches the UNIQUE index and comes back as a
    // duplicate key — the primitive SQLite rarely produces here, because it
    // refuses the write on the snapshot first.
    let (first_issue, second_issue) = tokio::join!(
        rg_core::issue::service::create_issue(
            &db,
            repo.id,
            user.id,
            "first concurrent issue".to_string(),
            None,
            None,
            None,
            None,
            None,
        ),
        rg_core::issue::service::create_issue(
            &db,
            repo.id,
            user.id,
            "second concurrent issue".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
    );
    let first_issue = first_issue.expect("store the first concurrent issue");
    let second_issue = second_issue.expect("store the second concurrent issue");
    let mut issue_numbers = [first_issue.number, second_issue.number];
    issue_numbers.sort_unstable();
    assert_eq!(
        issue_numbers,
        [1, 2],
        "parallel issue creates must each keep a distinct consecutive number"
    );

    let (repo_results, repo_total) = rg_core::search::service::search(
        &db,
        &format!("{repo_name} author:{username}"),
        "repos",
        Some(user.id),
        1,
        20,
    )
    .await
    .expect("search repository FTS with owner filter");
    assert_eq!(repo_total, 1);
    assert_eq!(repo_results.first().map(|result| result.id), Some(repo.id));

    rg_core::wiki::service::delete_page(&db, repo.id, "Home")
        .await
        .expect("delete wiki page and FTS row");
    let (_, wiki_total_after_delete) = rg_core::search::service::search(
        &db,
        &format!("{current_wiki_term} repo:{username}/{repo_name}"),
        "wiki",
        Some(user.id),
        1,
        20,
    )
    .await
    .expect("verify wiki FTS deletion");
    assert_eq!(wiki_total_after_delete, 0);

    // card_04054a87159b: a board reorder is published as one serialized
    // transaction. The three backends refuse an overtaken writer in three
    // different ways — a lost WAL snapshot, a serialization failure, a deadlock
    // victim — so the external promise (both callers succeed, and the board
    // holds one submitted order in full) has to be checked on the server
    // databases too, not only on SQLite.
    let board_now = chrono::Utc::now();
    let board = rg_db::ops::board_ops::create_board(
        &db,
        rg_db::entities::board::ActiveModel {
            id: NotSet,
            repo_id: Set(Some(repo.id)),
            org_id: Set(None),
            name: Set("Smoke".to_string()),
            description: Set(None),
            created_by: Set(Some(user.id)),
            created_at: Set(board_now),
            updated_at: Set(board_now),
        },
    )
    .await
    .expect("create smoke-test board");
    let board_column = rg_db::ops::board_ops::create_column(
        &db,
        rg_db::entities::board_column::ActiveModel {
            id: NotSet,
            board_id: Set(board.id),
            name: Set("Todo".to_string()),
            color: Set(None),
            position: Set(0),
            created_at: Set(board_now),
        },
    )
    .await
    .expect("create smoke-test board column");

    // card_0ac3b290f3a9: single-row board/column updates use conditional
    // UPDATEs on every backend. A missing row is an ordinary typed outcome,
    // never SeaORM's backend-shaped RecordNotUpdated error.
    let board = rg_db::ops::board_ops::update_board(
        &db,
        board.id,
        Some("Smoke updated".to_string()),
        Some("cross-backend board update".to_string()),
        chrono::Utc::now(),
    )
    .await
    .expect("update smoke-test board")
    .expect("smoke-test board still exists");
    assert_eq!(board.name, "Smoke updated");
    assert_eq!(
        board.description.as_deref(),
        Some("cross-backend board update")
    );
    let board_column = rg_db::ops::board_ops::update_column(
        &db,
        board_column.id,
        Some("Ready".to_string()),
        Some("#123456".to_string()),
    )
    .await
    .expect("update smoke-test board column")
    .expect("smoke-test board column still exists");
    assert_eq!(board_column.name, "Ready");
    assert_eq!(board_column.color.as_deref(), Some("#123456"));

    // card_0a1f24172339: the three metadata/access PATCH helpers use the same
    // portable conditional-update contract as board/column. Exercise both the
    // successful write and the absent-row outcome on the server backends.
    let collaborator = rg_db::ops::repo_collaborator_ops::create(
        &db,
        rg_db::entities::repo_collaborator::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            user_id: Set(user.id),
            permission: Set("read".to_string()),
            created_at: Set(board_now),
        },
    )
    .await
    .expect("create smoke-test collaborator");
    let collaborator = rg_db::ops::repo_collaborator_ops::update_permission(
        &db,
        None,
        collaborator.id,
        "write".to_string(),
    )
    .await
    .expect("update smoke-test collaborator")
    .expect("smoke-test collaborator still exists");
    assert!(collaborator.changed);
    assert_eq!(collaborator.collaborator.permission, "write");
    assert!(rg_db::ops::repo_collaborator_ops::delete_by_repo_and_user(
        &db, None, repo.id, user.id
    )
    .await
    .expect("delete smoke-test collaborator"));
    assert!(rg_db::ops::repo_collaborator_ops::update_permission(
        &db,
        None,
        collaborator.collaborator.id,
        "admin".to_string(),
    )
    .await
    .expect("an absent collaborator update is an outcome, not a database error")
    .is_none());

    let label = rg_db::ops::label_ops::create(
        &db,
        rg_db::entities::label::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            name: Set(format!("smoke-label-{suffix}")),
            color: Set("#112233".to_string()),
            description: Set(None),
            created_at: Set(board_now),
            updated_at: Set(board_now),
        },
    )
    .await
    .expect("create smoke-test label");
    let label = rg_db::ops::label_ops::update(
        &db,
        label.id,
        Some(format!("smoke-label-updated-{suffix}")),
        Some("#445566".to_string()),
        Some(Some("cross-backend label update".to_string())),
        chrono::Utc::now(),
    )
    .await
    .expect("update smoke-test label")
    .expect("smoke-test label still exists");
    assert_eq!(label.color, "#445566");
    assert_eq!(
        label.description.as_deref(),
        Some("cross-backend label update")
    );
    assert!(
        rg_db::ops::label_ops::delete_by_id_in_repo(&db, repo.id, label.id)
            .await
            .expect("delete smoke-test label")
    );
    assert_eq!(
        rg_db::ops::label_ops::update(
            &db,
            label.id,
            Some("gone".to_string()),
            None,
            None,
            chrono::Utc::now(),
        )
        .await
        .expect("an absent label update is an outcome, not a database error"),
        None
    );

    let milestone = rg_db::ops::milestone_ops::create(
        &db,
        rg_db::entities::milestone::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            title: Set(format!("smoke milestone {suffix}")),
            description: Set(None),
            state: Set("open".to_string()),
            due_date: Set(None),
            created_at: Set(board_now),
            updated_at: Set(board_now),
        },
    )
    .await
    .expect("create smoke-test milestone");
    let milestone = rg_db::ops::milestone_ops::update(
        &db,
        milestone.id,
        Some(format!("smoke milestone updated {suffix}")),
        Some(Some("cross-backend milestone update".to_string())),
        Some("closed".to_string()),
        None,
        chrono::Utc::now(),
    )
    .await
    .expect("update smoke-test milestone")
    .expect("smoke-test milestone still exists");
    assert!(milestone.state_changed, "this update closed it");
    let milestone = rg_db::ops::milestone_ops::update(
        &db,
        milestone.milestone.id,
        None,
        None,
        Some("closed".to_string()),
        None,
        chrono::Utc::now(),
    )
    .await
    .expect("close the smoke-test milestone again")
    .expect("smoke-test milestone still exists");
    assert!(!milestone.state_changed, "it was closed already");
    let milestone = milestone.milestone;
    assert_eq!(milestone.state, "closed");
    assert_eq!(
        milestone.description.as_deref(),
        Some("cross-backend milestone update")
    );
    assert!(rg_db::ops::milestone_ops::delete_by_id(&db, milestone.id)
        .await
        .expect("delete smoke-test milestone"));
    assert_eq!(
        rg_db::ops::milestone_ops::update(
            &db,
            milestone.id,
            Some("gone".to_string()),
            None,
            None,
            None,
            chrono::Utc::now(),
        )
        .await
        .expect("an absent milestone update is an outcome, not a database error"),
        None
    );

    // card_e41569944751: release, mirror and webhook PATCH writes must expose a
    // row that disappeared as an ordinary absent outcome on every backend,
    // while preserving every field the successful path owns.
    let release = rg_db::ops::release_ops::create(
        &db,
        rg_db::entities::release::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            tag_name: Set(format!("v-smoke-{suffix}")),
            target_commitish: Set("main".to_string()),
            title: Set("Smoke release".to_string()),
            body: Set(None),
            is_draft: Set(false),
            is_prerelease: Set(false),
            author_id: Set(Some(user.id)),
            created_at: Set(board_now),
            updated_at: Set(board_now),
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
        },
    )
    .await
    .expect("create smoke-test release");
    let (release, published) = match update_release_guarded_unchecked(
        db.clone(),
        repo.id,
        release.id,
        Some("Smoke release updated".to_string()),
        Some("cross-backend release update".to_string()),
        Some(true),
        Some(true),
        true,
    )
    .await
    .expect("update smoke-test release")
    {
        rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(rec) => {
            (*rec.release, rec.published)
        }
        other => panic!("smoke-test release still exists: {other:?}"),
    };
    assert_eq!(release.title, "Smoke release updated");
    assert_eq!(
        release.body.as_deref(),
        Some("cross-backend release update")
    );
    assert!(release.is_draft);
    assert!(release.is_prerelease);
    assert!(!published);
    // card_dc822f3f0575: the call that makes the draft public knows it did.
    for made_public in [true, false] {
        let (release, published) = match update_release_guarded_unchecked(
            db.clone(),
            repo.id,
            release.id,
            None,
            None,
            Some(false),
            None,
            true,
        )
        .await
        .expect("publish smoke-test release")
        {
            rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(rec) => {
                (*rec.release, rec.published)
            }
            other => panic!("smoke-test release still exists: {other:?}"),
        };
        assert!(!release.is_draft);
        assert_eq!(published, made_public);
    }
    // Guarded update (H2): editing an already-published release with
    // `allow_publish = false` succeeds without flipping draft status.
    match update_release_guarded_unchecked(
        db.clone(),
        repo.id,
        release.id,
        Some("Published edit without tag check".to_string()),
        None,
        Some(false),
        None,
        false,
    )
    .await
    .expect("guarded edit of published release")
    {
        rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(record) => {
            assert_eq!(record.release.title, "Published edit without tag check");
            assert!(!record.release.is_draft);
            assert!(!record.published);
            assert_eq!(record.draft_changed, None);
            assert_eq!(record.prerelease_changed, None);
        }
        other => panic!("expected Updated(_, false), got {other:?}"),
    }
    // Unpublish back to draft, then attempt `is_draft = Some(false)` with
    // `allow_publish = false`: must abort with NeedsPublishCheck and keep the
    // row as a draft across SQLite, PostgreSQL, MySQL, and MariaDB.
    let draft_again = match update_release_guarded_unchecked(
        db.clone(),
        repo.id,
        release.id,
        None,
        None,
        Some(true),
        None,
        true,
    )
    .await
    .expect("unpublish smoke-test release")
    {
        rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(rec) => *rec.release,
        other => panic!("smoke-test release still exists: {other:?}"),
    };
    assert!(draft_again.is_draft);
    match update_release_guarded_unchecked(
        db.clone(),
        repo.id,
        release.id,
        Some("Should not commit".to_string()),
        None,
        Some(false),
        None,
        false,
    )
    .await
    .expect("guarded publish attempt on draft")
    {
        rg_db::ops::release_ops::ReleaseUpdateOutcome::NeedsPublishCheck => {}
        other => panic!("expected NeedsPublishCheck, got {other:?}"),
    }
    let still_draft = rg_db::ops::release_ops::find_by_id(&db, release.id)
        .await
        .expect("re-read smoke-test release")
        .expect("smoke-test release still exists");
    assert!(still_draft.is_draft);
    assert_eq!(still_draft.title, "Published edit without tag check");
    // Once tag checks have passed (`allow_publish = true`), publishing succeeds.
    match update_release_guarded_unchecked(
        db.clone(),
        repo.id,
        release.id,
        Some("Republished after check".to_string()),
        None,
        Some(false),
        None,
        true,
    )
    .await
    .expect("authorized publish after check")
    {
        rg_db::ops::release_ops::ReleaseUpdateOutcome::Updated(record) => {
            assert!(!record.release.is_draft);
            assert!(record.published);
            assert_eq!(record.draft_changed, Some(false));
            assert_eq!(record.prerelease_changed, None);
            assert_eq!(record.release.title, "Republished after check");
        }
        other => panic!("expected Updated(_, true), got {other:?}"),
    }
    release_locks_hold(
        database_url.clone(),
        repo.id,
        user.id,
        release.id,
        suffix.to_string(),
        board_now,
    )
    .await
    .expect("the locks of a release");
    assert!(rg_db::ops::release_ops::delete_by_id(&db, release.id)
        .await
        .expect("delete smoke-test release"));
    assert!(matches!(
        update_release_guarded_unchecked(
            db.clone(),
            repo.id,
            release.id,
            Some("gone".to_string()),
            None,
            None,
            None,
            true,
        )
        .await
        .expect("an absent release update is an outcome, not a database error"),
        rg_db::ops::release_ops::ReleaseUpdateOutcome::NotFound
    ));

    let mirror = rg_db::ops::mirror_ops::create(
        &db,
        rg_db::entities::mirror::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            url: Set("https://example.com/original.git".to_string()),
            username: Set(None),
            password_encrypted: Set(None),
            sync_interval_seconds: Set(3600),
            next_sync_at: Set(None),
            last_sync_at: Set(None),
            last_sync_error: Set(None),
            timed_out_passes: Set(0),
            status: Set(rg_db::entities::mirror::STATUS_ACTIVE.to_string()),
            created_by_id: Set(None),
            created_at: Set(board_now),
            updated_at: Set(board_now),
        },
    )
    .await
    .expect("create smoke-test mirror");
    let mirror = rg_db::ops::mirror_ops::update_settings(
        &db,
        None,
        mirror.id,
        Some("https://example.com/updated.git".to_string()),
        Some(Some("sync-bot".to_string())),
        Some(Some("sealed-placeholder".to_string())),
        Some(7200),
        Some(rg_db::entities::mirror::STATUS_INACTIVE.to_string()),
        chrono::Utc::now(),
    )
    .await
    .expect("update smoke-test mirror")
    .expect("smoke-test mirror still exists");
    assert_eq!(mirror.url, "https://example.com/updated.git");
    assert_eq!(mirror.username.as_deref(), Some("sync-bot"));
    assert_eq!(
        mirror.password_encrypted.as_deref(),
        Some("sealed-placeholder")
    );
    assert_eq!(mirror.sync_interval_seconds, 7200);
    assert_eq!(mirror.status, rg_db::entities::mirror::STATUS_INACTIVE);
    assert_eq!(
        rg_db::ops::mirror_ops::delete_by_id_unless_syncing(
            &db,
            None,
            mirror.id,
            repo.id,
            chrono::Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
        )
        .await
        .expect("delete smoke-test mirror"),
        rg_db::ops::mirror_ops::MirrorRetirement::Deleted
    );
    assert_eq!(
        rg_db::ops::mirror_ops::update_settings(
            &db,
            None,
            mirror.id,
            None,
            None,
            None,
            Some(3600),
            None,
            chrono::Utc::now(),
        )
        .await
        .expect("an absent mirror update is an outcome, not a database error"),
        None
    );

    let webhook = rg_db::ops::webhook_ops::create_webhook(
        &db,
        rg_db::entities::webhook::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            scope_kind: Set("repo".to_string()),
            scope_id: Set(repo.id),
            url: Set("https://example.com/original-hook".to_string()),
            content_type: Set("json".to_string()),
            secret_encrypted: Set(None),
            active: Set(true),
            events: Set("push".to_string()),
            created_by_id: Set(None),
            created_at: Set(board_now),
            updated_at: Set(board_now),
        },
    )
    .await
    .expect("create smoke-test webhook");
    let maximum_secret = "w".repeat(rg_core::webhook::service::MAX_WEBHOOK_SECRET_BYTES);
    let secret_key = rg_core::auth::encryption::derive_key("backend-smoke-webhook-key");
    let sealed_secret = rg_core::auth::encryption::encrypt(&maximum_secret, &secret_key)
        .expect("seal maximum webhook signing secret");
    assert!(sealed_secret.len() > 255);
    let webhook = rg_db::ops::webhook_ops::update_webhook(
        &db,
        None,
        webhook.id,
        "https://example.com/updated-hook".to_string(),
        "form".to_string(),
        Some(sealed_secret.clone()),
        false,
        "release.created".to_string(),
        chrono::Utc::now(),
    )
    .await
    .expect("update smoke-test webhook")
    .expect("smoke-test webhook still exists");
    assert_eq!(webhook.url, "https://example.com/updated-hook");
    assert_eq!(webhook.content_type, "form");
    assert_eq!(
        webhook.secret_encrypted.as_deref(),
        Some(sealed_secret.as_str())
    );
    assert_eq!(
        rg_core::auth::encryption::decrypt(
            webhook.secret_encrypted.as_deref().unwrap(),
            &secret_key
        )
        .expect("open maximum webhook signing secret"),
        maximum_secret
    );
    assert!(!webhook.active);
    assert_eq!(webhook.events, "release.created");
    assert!(
        rg_db::ops::webhook_ops::delete_webhook_by_id(&db, None, webhook.id)
            .await
            .expect("delete smoke-test webhook")
    );
    assert_eq!(
        rg_db::ops::webhook_ops::update_webhook(
            &db,
            None,
            webhook.id,
            "https://example.com/gone".to_string(),
            "json".to_string(),
            None,
            true,
            "push".to_string(),
            chrono::Utc::now(),
        )
        .await
        .expect("an absent webhook update is an outcome, not a database error"),
        None
    );

    let mut card_ids = Vec::with_capacity(3);
    for index in 0..3 {
        let card = rg_db::ops::board_ops::create_card(
            &db,
            rg_db::entities::board_card::ActiveModel {
                id: NotSet,
                column_id: Set(board_column.id),
                issue_id: Set(None),
                note: Set(Some(format!("smoke card {index}"))),
                position: Set(index),
                created_at: Set(board_now),
                updated_at: Set(board_now),
            },
        )
        .await
        .expect("create smoke-test board card");
        card_ids.push(card.id);
    }

    let reversed_order: Vec<(i64, i32)> =
        vec![(card_ids[0], 2), (card_ids[1], 1), (card_ids[2], 0)];
    let shifted_order: Vec<(i64, i32)> =
        vec![(card_ids[0], 10), (card_ids[1], 11), (card_ids[2], 12)];
    let (first_reorder, second_reorder) = tokio::join!(
        rg_db::ops::board_ops::update_card_positions(
            &db,
            board.id,
            Some(board_column.id),
            &reversed_order,
        ),
        rg_db::ops::board_ops::update_card_positions(
            &db,
            board.id,
            Some(board_column.id),
            &shifted_order,
        ),
    );
    assert_eq!(
        first_reorder.expect("store the first concurrent reorder"),
        rg_db::ops::board_ops::ReorderOutcome::Applied
    );
    assert_eq!(
        second_reorder.expect("store the second concurrent reorder"),
        rg_db::ops::board_ops::ReorderOutcome::Applied
    );

    let mut stored_positions = Vec::with_capacity(card_ids.len());
    for card_id in &card_ids {
        stored_positions.push(
            rg_db::ops::board_ops::find_card_by_id(&db, *card_id)
                .await
                .expect("read reordered board card")
                .expect("board card still exists")
                .position,
        );
    }
    assert!(
        stored_positions == vec![2, 1, 0] || stored_positions == vec![10, 11, 12],
        "concurrent reorders left a blended order: {stored_positions:?}"
    );

    let absent_card = card_ids.iter().copied().max().unwrap_or_default() + 10_000;
    let refused = rg_db::ops::board_ops::update_card_positions(
        &db,
        board.id,
        Some(board_column.id),
        &[(card_ids[0], 30), (absent_card, 31)],
    )
    .await
    .expect("a card this board does not own is an answer, not a failure");
    assert_eq!(
        refused,
        rg_db::ops::board_ops::ReorderOutcome::NotOnBoard(vec![absent_card])
    );
    let refused_positions = rg_db::ops::board_ops::find_card_by_id(&db, card_ids[0])
        .await
        .expect("read the in-scope card of a refused batch")
        .expect("board card still exists")
        .position;
    assert_eq!(
        refused_positions, stored_positions[0],
        "a refused batch wrote the card that was in scope"
    );

    assert!(
        rg_db::ops::board_ops::delete_board_by_id(&db, board.id)
            .await
            .expect("delete smoke-test board"),
        "deleting the smoke-test board removed no row"
    );
    assert_eq!(
        rg_db::ops::board_ops::update_board(
            &db,
            board.id,
            Some("gone".to_string()),
            None,
            chrono::Utc::now(),
        )
        .await
        .expect("an absent board update is an outcome, not a database error"),
        None
    );
    assert_eq!(
        rg_db::ops::board_ops::update_column(&db, board_column.id, Some("gone".to_string()), None,)
            .await
            .expect("an absent column update is an outcome, not a database error"),
        None
    );

    // ── MFA enrolment atomicity (card_3c33caaf7402) ──────────────────────────
    //
    // The precise halves of this live where a fault can be aimed at one row of
    // the set: `rg-db/tests/mfa_backup_code_set_atomicity` and `rg-http`'s
    // `mfa_enable_atomicity_tests`, both on a SQLite trigger. Neither seam is
    // portable, so what this backend has to answer for is the mechanism those
    // two rest on — the whole replacement joins the caller's unit of work (a
    // nested SAVEPOINT under an outer transaction), so a failure anywhere in that
    // unit takes the set with it instead of leaving the account with a second
    // factor and no codes.
    let first_codes = rg_db::ops::mfa_backup_code_ops::generate_codes(
        rg_db::ops::mfa_backup_code_ops::BACKUP_CODE_COUNT,
    );
    let enrolled = rg_db::ops::user_ops::enable_mfa_with_backup_codes(&db, user.id, &first_codes)
        .await
        .expect("enrol a second factor and its backup codes in one commit")
        .expect("the account remains open during MFA enrolment");
    assert!(
        enrolled.mfa_enabled,
        "the enrolment committed the codes without the flag"
    );
    assert_eq!(
        live_backup_hashes(&db, user.id).await,
        backup_hashes(&first_codes),
        "the codes handed to the owner are not the codes that were stored"
    );

    let second_codes = rg_db::ops::mfa_backup_code_ops::generate_codes(
        rg_db::ops::mfa_backup_code_ops::BACKUP_CODE_COUNT,
    );
    let doomed = db.begin().await.expect("begin a doomed re-issue");
    rg_db::ops::mfa_backup_code_ops::set_codes(&doomed, user.id, &second_codes)
        .await
        .expect("the replacement must nest inside the caller's transaction");
    assert_eq!(
        live_backup_hashes(&doomed, user.id).await,
        backup_hashes(&second_codes),
        "the nested replacement is not visible to the transaction that made it"
    );
    // A later step of the same enrolment failing is exactly the case the split
    // commits could not survive. `i64::MAX` is nobody's account.
    rg_db::ops::user_ops::enable_mfa(&doomed, i64::MAX)
        .await
        .expect_err("the doomed step must fail");
    doomed
        .rollback()
        .await
        .expect("roll the doomed re-issue back");
    assert_eq!(
        live_backup_hashes(&db, user.id).await,
        backup_hashes(&first_codes),
        "a re-issue that failed after writing its codes revoked the set the owner still holds"
    );

    // ── Repository transfer lease (card_507ff03ec043) ────────────────────────
    //
    // The lease is the boundary that keeps a transfer's storage move and the
    // deletion of the namespace it is moving out of from each other, and both of
    // its halves are backend-specific: the claim rides an upsert whose DO NOTHING
    // is a MySQL polyfill, and the source lifecycle is verified through
    // `lock_exclusive`, which only becomes `FOR UPDATE` on a server database. A
    // SQLite-only proof says nothing about either.
    let stale_before = || chrono::Utc::now() - rg_db::ops::repo_ops::TRANSFER_LEASE_STALE_AFTER;
    let first_holder = format!("holder-a-{suffix}");
    let second_holder = format!("holder-b-{suffix}");
    async fn lease_bid(
        db: &DatabaseConnection,
        repo_id: i64,
        owner_id: i64,
        source: &str,
        token: &str,
    ) -> rg_db::ops::repo_ops::TransferLeaseBid {
        rg_db::ops::repo_ops::bid_for_transfer_lease(
            db,
            repo_id,
            owner_id,
            None,
            source,
            "elsewhere",
            token,
            chrono::Utc::now() - rg_db::ops::repo_ops::TRANSFER_LEASE_STALE_AFTER,
        )
        .await
        .expect("bid for the repository transfer lease")
    }
    assert_eq!(
        lease_bid(&db, repo.id, user.id, &username, &first_holder).await,
        rg_db::ops::repo_ops::TransferLeaseBid::Granted,
        "the first bid on an untouched repository must win"
    );
    assert_eq!(
        lease_bid(&db, repo.id, user.id, &username, &second_holder).await,
        rg_db::ops::repo_ops::TransferLeaseBid::Busy,
        "two transfers hold the same repository at once on this backend"
    );
    assert!(
        rg_db::ops::repo_ops::transfer_lease_in_flight(&db, repo.id, stale_before())
            .await
            .expect("read the transfer lease")
            .is_some(),
        "the deletion path cannot see a lease this backend accepted"
    );
    // A losing bid must not release the winner's hold.
    assert!(
        !rg_db::ops::repo_ops::release_transfer_lease(&db, repo.id, &second_holder)
            .await
            .expect("attempt a release from the wrong holder"),
        "a token that never held the lease released it"
    );
    assert!(
        rg_db::ops::repo_ops::release_transfer_lease(&db, repo.id, &first_holder)
            .await
            .expect("release the transfer lease"),
        "the holder could not release its own lease"
    );
    assert!(
        rg_db::ops::repo_ops::transfer_lease_in_flight(&db, repo.id, stale_before())
            .await
            .expect("read the released transfer lease")
            .is_none(),
        "a released lease is still visible to the deletion path"
    );
    // And the source lifecycle half: a claimed namespace refuses the bid, under
    // the row lock a retirement claim contends for on this backend.
    assert!(rg_db::ops::user_ops::begin_user_retirement(&db, user.id)
        .await
        .expect("claim the source account"));
    assert_eq!(
        lease_bid(&db, repo.id, user.id, &username, &first_holder).await,
        rg_db::ops::repo_ops::TransferLeaseBid::SourceAccountClosed,
        "a transfer was admitted out of a namespace that is being retired"
    );
    assert!(
        rg_db::ops::repo_ops::transfer_lease_in_flight(&db, repo.id, stale_before())
            .await
            .expect("read the refused transfer lease")
            .is_none(),
        "a refused bid left its lease row behind"
    );
    rg_db::ops::user_ops::abort_user_retirement(&db, user.id)
        .await
        .expect("reopen the source account");

    // ── Mirror sync lease (card_a1f2a20281af) ────────────────────────────────
    //
    // Same protocol, same backend-specific halves — an upsert whose DO NOTHING is
    // a MySQL polyfill and a `lock_exclusive` that only becomes `FOR UPDATE` on a
    // server database — plus one this table has and the transfer lease does not:
    // the guarded soft-delete, whose whole correctness is that its UPDATE takes
    // the repository row *before* it reads this table, in one transaction.
    let mirror_now = chrono::Utc::now();
    let mirror = rg_db::ops::mirror_ops::create(
        &db,
        rg_db::entities::mirror::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            url: Set(format!("https://example.invalid/upstream-{suffix}.git")),
            username: Set(None),
            password_encrypted: Set(None),
            sync_interval_seconds: Set(3600),
            next_sync_at: Set(None),
            last_sync_at: Set(None),
            last_sync_error: Set(None),
            timed_out_passes: Set(0),
            status: Set(rg_db::entities::mirror::STATUS_ACTIVE.to_string()),
            created_by_id: Set(None),
            created_at: Set(mirror_now),
            updated_at: Set(mirror_now),
        },
    )
    .await
    .expect("create the mirror whose sync lease is under test");
    let sync_stale_before = || chrono::Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER;
    let sync_holder = format!("sync-a-{suffix}");
    let rival_holder = format!("sync-b-{suffix}");
    assert_eq!(
        rg_db::ops::mirror_ops::bid_for_sync_lease(&db, repo.id, &sync_holder, sync_stale_before())
            .await
            .expect("bid for the mirror sync lease"),
        rg_db::ops::mirror_ops::SyncLeaseBid::Granted,
        "the first bid on a configured mirror must win"
    );
    assert_eq!(
        rg_db::ops::mirror_ops::bid_for_sync_lease(
            &db,
            repo.id,
            &rival_holder,
            sync_stale_before()
        )
        .await
        .expect("bid for a mirror sync lease somebody else holds"),
        rg_db::ops::mirror_ops::SyncLeaseBid::Busy,
        "two passes write the same mirror clone at once on this backend"
    );
    assert!(
        rg_db::ops::mirror_ops::sync_lease_in_flight(&db, repo.id, sync_stale_before())
            .await
            .expect("read the mirror sync lease")
            .is_some(),
        "the deletion path cannot see a lease this backend accepted"
    );
    // The half that has to hold inside a transaction: the row must survive a
    // refused retirement, not be soft-deleted and then reported as refused.
    assert_eq!(
        rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(&db, repo.id, sync_stale_before())
            .await
            .expect("run the guarded soft-delete under a held mirror sync lease"),
        rg_db::ops::repo_ops::RepositoryRetirement::MirrorSyncInFlight,
        "the guarded soft-delete cannot see a lease this backend accepted"
    );
    assert!(
        rg_db::ops::repo_ops::find_by_id(&db, repo.id)
            .await
            .expect("re-read the repository after a refused retirement")
            .is_some(),
        "the refused retirement rolled forward instead of back on this backend"
    );
    assert_eq!(
        rg_db::ops::mirror_ops::delete_by_id_unless_syncing(
            &db,
            None,
            mirror.id,
            repo.id,
            sync_stale_before()
        )
        .await
        .expect("run the guarded mirror retirement under its held lease"),
        rg_db::ops::mirror_ops::MirrorRetirement::MirrorSyncInFlight,
        "the guarded mirror retirement cannot see a lease this backend accepted"
    );
    assert!(
        rg_db::ops::mirror_ops::find_by_repo_id(&db, repo.id)
            .await
            .expect("re-read the mirror after a refused retirement")
            .is_some(),
        "the refused mirror retirement rolled forward instead of back on this backend"
    );
    assert!(
        !rg_db::ops::mirror_ops::release_sync_lease(&db, repo.id, &rival_holder)
            .await
            .expect("attempt a release from the wrong holder"),
        "a token that never held the mirror sync lease released it"
    );
    assert!(
        rg_db::ops::mirror_ops::release_sync_lease(&db, repo.id, &sync_holder)
            .await
            .expect("release the mirror sync lease"),
        "the holder could not release its own lease"
    );
    assert!(
        rg_db::ops::mirror_ops::sync_lease_in_flight(&db, repo.id, sync_stale_before())
            .await
            .expect("read the released mirror sync lease")
            .is_none(),
        "a released lease is still visible to the deletion path"
    );
    assert_eq!(
        rg_db::ops::mirror_ops::delete_by_id_unless_syncing(
            &db,
            None,
            mirror.id,
            repo.id,
            sync_stale_before()
        )
        .await
        .expect("retire the mirror once no pass holds it"),
        rg_db::ops::mirror_ops::MirrorRetirement::Deleted,
        "the guarded mirror retirement kept refusing after the pass had finished"
    );
    assert!(
        rg_db::ops::mirror_ops::find_by_repo_id(&db, repo.id)
            .await
            .expect("verify the retired mirror cleanup")
            .is_none(),
        "the successful mirror retirement left its row behind"
    );
    assert_eq!(
        rg_db::ops::mirror_ops::bid_for_sync_lease(&db, repo.id, &sync_holder, sync_stale_before())
            .await
            .expect("bid for the lease of a retired mirror"),
        rg_db::ops::mirror_ops::SyncLeaseBid::MirrorGone,
        "a pass was admitted after the mirror row had been retired"
    );
    assert!(
        rg_db::ops::mirror_ops::sync_lease_in_flight(&db, repo.id, sync_stale_before())
            .await
            .expect("read the lease after the mirror was retired")
            .is_none(),
        "a refused bid for a retired mirror left its lease row behind"
    );
    assert_eq!(
        rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(&db, repo.id, sync_stale_before())
            .await
            .expect("retire the repository once no pass holds it"),
        rg_db::ops::repo_ops::RepositoryRetirement::Deleted,
        "the guarded soft-delete kept refusing after the pass had finished"
    );
    // …and the other direction: a bid against a repository that is already gone
    // must decline and leave no row behind to block anything.
    assert_eq!(
        rg_db::ops::mirror_ops::bid_for_sync_lease(&db, repo.id, &sync_holder, sync_stale_before())
            .await
            .expect("bid for the mirror sync lease of a deleted repository"),
        rg_db::ops::mirror_ops::SyncLeaseBid::RepositoryGone,
        "a pass was admitted against a repository this backend had already retired"
    );
    assert!(
        rg_db::ops::mirror_ops::sync_lease_in_flight(&db, repo.id, sync_stale_before())
            .await
            .expect("read the refused mirror sync lease")
            .is_none(),
        "a refused bid left its lease row behind"
    );

    rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
        &db,
        repo.id,
        chrono::Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
    )
    .await
    .expect("soft-delete the repository through the source row");
    assert_eq!(
        repo_fts_snapshot(&db, repo.id).await,
        None,
        "the repository UPDATE trigger left a soft-deleted row searchable"
    );

    let deleted_repo = rg_db::entities::repository::Entity::find_by_id(repo.id)
        .one(&db)
        .await
        .expect("read the raw soft-deleted repository")
        .expect("soft-deleted repository row still exists");
    let mut restored_repo: rg_db::entities::repository::ActiveModel = deleted_repo.into();
    restored_repo.deleted_at = Set(None);
    restored_repo.description = Set(Some(repo_restore_term.clone()));
    restored_repo.updated_at = Set(chrono::Utc::now());
    restored_repo
        .update(&db)
        .await
        .expect("restore repository through the source row");
    assert_eq!(
        repo_fts_snapshot(&db, repo.id).await,
        Some((repo_name.clone(), repo_restore_term.clone())),
        "restoring the repository did not recreate its current FTS snapshot"
    );
    let (restored_results, restored_total) = rg_core::search::service::search(
        &db,
        &format!("{repo_restore_term} author:{username}"),
        "repos",
        Some(user.id),
        1,
        20,
    )
    .await
    .expect("search the restored repository metadata");
    assert_eq!(restored_total, 1);
    assert_eq!(
        restored_results.first().map(|result| result.id),
        Some(repo.id)
    );

    assert!(
        !rg_db::ops::repo_star_ops::toggle_star(&db, user.id, repo.id)
            .await
            .expect("remove smoke-test star")
    );
    rg_db::ops::repo_ops::delete_by_id(&db, live_fork.id)
        .await
        .expect("delete live fork row");
    rg_db::ops::repo_ops::delete_by_id(&db, deleted_fork.id)
        .await
        .expect("delete soft-deleted fork row");
    rg_db::ops::repo_ops::delete_by_id(&db, repo.id)
        .await
        .expect("delete smoke-test repository");
    assert_eq!(repo_fts_snapshot(&db, repo.id).await, None);
    // An account that still owns repositories is not deleted.
    for left in [
        other_repo.id,
        personal_twin.id,
        org_twin.id,
        recreated_twin.id,
    ] {
        rg_db::ops::repo_ops::delete_by_id(&db, left)
            .await
            .expect("delete a repository of the smoke-test user");
    }
    // `organizations.owner_id` carries no foreign key, so deleting the user
    // below would leave this row behind.
    assert!(
        rg_db::ops::org_ops::delete_org(&db, org.id)
            .await
            .expect("delete smoke-test organization"),
        "deleting the smoke-test organization removed no row"
    );
    rg_db::ops::user_ops::delete_by_id(&db, user.id)
        .await
        .expect("delete smoke-test user");
    rg_db::ops::user_ops::delete_by_id(&db, inactive.id)
        .await
        .expect("delete inactive smoke-test user");
    rg_db::ops::user_ops::delete_by_id(&db, retiring.id)
        .await
        .expect("delete retiring smoke-test user");
    assert!(rg_db::ops::user_ops::find_by_id(&db, user.id)
        .await
        .expect("verify smoke-test user cleanup")
        .is_none());
}

/// card_a673a3823085: relabelling neighbouring issues at the same moment must
/// not fail.
///
/// `issue_label_ops::set_labels` is `DELETE … WHERE issue_id = ?` + `INSERT`
/// in one transaction — the next-key/insert-intention pattern that deadlocked
/// the MFA backup codes on InnoDB (card_d71c4875993c). Eight edits of eight
/// adjacent issues, twelve rounds each: every one lands, and every issue ends
/// up with exactly the labels its last edit set. On SQLite and PostgreSQL this
/// holds trivially; MySQL is the backend it is here for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn neighbouring_issue_relabels_all_land() {
    const EDITORS: usize = 8;
    const ROUNDS: usize = 12;
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 8)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("relabel{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Relabel Smoke",
    )
    .await
    .expect("create relabel owner");
    let repo_name = format!("relabelrepo{suffix}");
    let repo = rg_db::ops::repo_ops::create(&db, namespace_repo(owner.id, None, &repo_name))
        .await
        .expect("create relabel repository");
    for label in ["red", "green", "blue"] {
        rg_core::label::service::create_label(
            &db,
            repo.id,
            label.to_string(),
            "#000000".to_string(),
            None,
        )
        .await
        .expect("create label");
    }
    let mut numbers = Vec::new();
    for index in 0..EDITORS {
        let issue = rg_core::issue::service::create_issue(
            &db,
            repo.id,
            owner.id,
            format!("issue {index}"),
            None,
            Some(vec!["red".to_string()]),
            None,
            None,
            None,
        )
        .await
        .expect("create issue");
        numbers.push(issue.number);
    }

    let palettes: [&[&str]; 3] = [&["red"], &["green", "blue"], &["blue", "red", "green"]];
    let edits = numbers.iter().map(|&number| {
        let db = db.clone();
        let repo_id = repo.id;
        tokio::spawn(async move {
            for round in 0..ROUNDS {
                let labels = palettes[(round + number as usize) % palettes.len()]
                    .iter()
                    .map(|label| label.to_string())
                    .collect();
                rg_core::issue::service::update_issue(
                    &db,
                    repo_id,
                    number,
                    None,
                    None,
                    None,
                    Some(labels),
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .map_err(|error| format!("issue {number}, round {round}: {error:#}"))?;
            }
            Ok::<_, String>(number)
        })
    });
    let mut finished = Vec::new();
    for edit in edits.collect::<Vec<_>>() {
        finished.push(edit.await.expect("edit task panicked"));
    }

    for result in finished {
        let number = result.unwrap_or_else(|error| panic!("a relabel failed: {error}"));
        let issue = rg_core::issue::service::get_issue(&db, repo.id, number)
            .await
            .expect("reload issue");
        let mut held: Vec<String> =
            rg_db::ops::issue_label_ops::get_label_names_by_issue_ids(&db, &[issue.id])
                .await
                .expect("read issue labels")
                .remove(&issue.id)
                .unwrap_or_default();
        held.sort();
        let mut expected: Vec<String> = palettes[(ROUNDS - 1 + number as usize) % palettes.len()]
            .iter()
            .map(|label| label.to_string())
            .collect();
        expected.sort();
        assert_eq!(
            held, expected,
            "issue {number} holds the labels of its last edit"
        );
    }
}

/// card_372a240bf59d: the `on: schedule` tick ledger decides "is this tick
/// still due" and "it is mine now" in one statement. Its insert spells
/// `ON CONFLICT DO NOTHING` differently on every backend (MySQL has none and
/// gets a no-op update of the key), so the four answers are asked on the real
/// database rather than assumed from SQLite.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn ci_schedule_tick_claims_are_portable() {
    use rg_db::ops::ci_schedule_ops::{self, TickClaim};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("scheduletick{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Schedule Tick Smoke",
    )
    .await
    .expect("create schedule owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("scheduletickrepo{suffix}")),
    )
    .await
    .expect("create schedule repository");

    let claim =
        |tick: i64| ci_schedule_ops::claim_tick(&db, repo.id, "nightly.yml", "0 3 * * *", tick, 5);
    assert_eq!(claim(1_000).await.unwrap(), TickClaim::Recorded);
    assert_eq!(
        claim(1_000).await.unwrap(),
        TickClaim::NotDue,
        "a second first sight is a no-op, not an error and not a claim"
    );
    assert_eq!(
        claim(1_003).await.unwrap(),
        TickClaim::NotDue,
        "under the floor"
    );
    assert_eq!(claim(1_005).await.unwrap(), TickClaim::Claimed);
    assert_eq!(
        claim(1_005).await.unwrap(),
        TickClaim::NotDue,
        "the same tick is claimed once"
    );
    assert_eq!(
        claim(1_004).await.unwrap(),
        TickClaim::NotDue,
        "never backwards"
    );

    // Two claimants of one tick, at once: exactly one wins.
    let (left, right) = tokio::join!(claim(1_010), claim(1_010));
    let mut outcomes = [left.unwrap(), right.unwrap()];
    outcomes.sort_by_key(|claim| *claim == TickClaim::Claimed);
    assert_eq!(outcomes, [TickClaim::NotDue, TickClaim::Claimed]);

    assert_eq!(
        ci_schedule_ops::forget_undeclared(&db, repo.id, &[])
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        claim(1_020).await.unwrap(),
        TickClaim::Recorded,
        "a forgotten entry starts over"
    );
}

/// card_c8b3fa9f0ebc: a job's step rows are written with the graph, moved by a
/// runner only while the job runs, and listed without their logs. The guarded
/// UPDATE reads `pipeline_jobs` in a subquery and the listing decodes a
/// computed `has_log`, two shapes worth asking the real backend about.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn pipeline_job_steps_are_portable() {
    use rg_db::ops::pipeline_step_ops::{self, StepReport};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("jobsteps{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Job Steps Smoke",
    )
    .await
    .expect("create owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("jobstepsrepo{suffix}")),
    )
    .await
    .expect("create repository");
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo.id,
        "0123456789012345678901234567890123456789",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "build", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        &db,
        stage.id,
        "build",
        "echo flat",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let big_log = "x".repeat(200_000);
    pipeline_step_ops::create_job_steps(
        &db,
        job.id,
        r#"[{"name":"One","run":"echo one"},{"name":"Two","run":"echo two"}]"#,
        &["One".into(), "Two".into()],
    )
    .await
    .unwrap();
    let report = |number: i32, status: &'static str| StepReport {
        number,
        status,
        conclusion: (status != "running").then_some(status),
        exit_code: (status != "running").then_some(0),
        log: (status != "running").then_some(big_log.as_str()),
    };
    assert!(
        !pipeline_step_ops::report_job_step(&db, job.id, &report(1, "running"))
            .await
            .unwrap(),
        "a pending job takes no step report"
    );
    assert!(
        rg_db::ops::pipeline_ops::start_job_if_active(&db, job.id, None)
            .await
            .unwrap()
    );
    assert!(
        pipeline_step_ops::report_job_step(&db, job.id, &report(1, "running"))
            .await
            .unwrap()
    );
    assert!(
        pipeline_step_ops::report_job_step(&db, job.id, &report(1, "success"))
            .await
            .unwrap()
    );
    let summaries = pipeline_step_ops::list_step_summaries(&db, &[job.id])
        .await
        .unwrap();
    assert_eq!(
        summaries
            .iter()
            .map(|step| (step.number, step.status.as_str(), step.has_log))
            .collect::<Vec<_>>(),
        [(1, "success", true), (2, "pending", false)]
    );
    let one = pipeline_step_ops::find_job_step(&db, job.id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        one.log.as_deref().map(str::len),
        Some(big_log.len()),
        "a long step log fits"
    );
    assert!(one.started_at.is_some() && one.finished_at.is_some());

    // card_5013aa8fca9e: a job's context and outputs, past what `TEXT` holds
    // on MySQL, and how a job that needs it reads them.
    // A size is one in bytes on every database (W14G-N8).
    let wide = "ž".repeat(20_000);
    let context = serde_json::json!({ "outputs": { "big": big_log, "wide": wide } }).to_string();
    pipeline_step_ops::set_job_context(&db, job.id, &context)
        .await
        .unwrap();
    let outputs =
        serde_json::json!({ "big": big_log, "version": "1.2.3", "wide": wide }).to_string();
    assert!(
        pipeline_step_ops::record_job_outputs(&db, job.id, &outputs)
            .await
            .unwrap(),
        "a running job records its outputs"
    );
    let stored = rg_db::ops::pipeline_ops::get_job(&db, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.job_context.as_deref(), Some(context.as_str()));
    assert_eq!(stored.outputs.as_deref(), Some(outputs.as_str()));
    rg_db::ops::pipeline_ops::update_job_result(
        &db,
        job.id,
        "success",
        Some(0),
        None,
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap();
    let needs = pipeline_step_ops::needs_context(
        &db,
        pipeline.id,
        &std::collections::BTreeMap::from([("b".to_string(), "build".to_string())]),
    )
    .await
    .unwrap();
    assert_eq!(needs["b"].result, "success");
    assert_eq!(needs["b"].outputs["version"], "1.2.3");
    assert_eq!(needs["b"].outputs["big"].len(), big_log.len());
    assert!(
        !pipeline_step_ops::record_job_outputs(&db, job.id, "{}")
            .await
            .unwrap(),
        "a finished job's outputs are settled"
    );

    // card_1e91f4c5275c: what the jobs of a run left together, and the end of a
    // job no runner may be handed.
    let waiting = rg_db::ops::pipeline_ops::create_job(
        &db, stage.id, "waiting", "true", None, None, None, None, None, None, false, None, None,
        None,
    )
    .await
    .unwrap();
    let room = 50 * 1024 * 1024 - outputs.len();
    for (length, refused) in [(room, false), (room + 1, true)] {
        let reason = pipeline_step_ops::run_outputs_refusal(&db, &waiting, length)
            .await
            .unwrap();
        assert_eq!(reason.is_some(), refused, "{length}: {reason:?}");
    }
    // W14G-R2, N3: how large the pipeline is, without what its jobs left.
    let (jobs, bytes) = rg_db::ops::pipeline_ops::size_of_graph(&db, pipeline.id)
        .await
        .unwrap();
    let written = u64::try_from(context.len()).unwrap();
    assert_eq!(jobs, 2);
    assert!(
        (written..written + 10_000).contains(&bytes),
        "{bytes} of {written}"
    );
    let ended = rg_db::ops::pipeline_ops::fail_waiting_job(&db, &waiting, "reads too much\n")
        .await
        .unwrap()
        .expect("nobody had it");
    assert!(ended.job_completed_now);
    let ended = rg_db::ops::pipeline_ops::fail_waiting_job(&db, &waiting, "again\n")
        .await
        .unwrap();
    assert!(ended.is_none(), "it ended once");

    pipeline_step_ops::reset_job_steps(&db, job.id)
        .await
        .unwrap();
    let one = pipeline_step_ops::find_job_step(&db, job.id, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((one.status.as_str(), one.log), ("pending", None));
    let rerun = rg_db::ops::pipeline_ops::get_job(&db, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rerun.outputs, None,
        "the outputs of the previous run are not the next run's"
    );

    // card_b83c129ccf81: the end of a job ends its steps, and a report that
    // crosses it waits and then finds no running job to write under.
    let canceled = rg_db::ops::pipeline_ops::create_job(
        &db,
        stage.id,
        "canceled",
        "echo flat",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    pipeline_step_ops::create_job_steps(
        &db,
        canceled.id,
        r#"[{"name":"One","run":"echo one"},{"name":"Two","run":"echo two"}]"#,
        &["One".into(), "Two".into()],
    )
    .await
    .unwrap();
    assert!(
        rg_db::ops::pipeline_ops::start_job_if_active(&db, canceled.id, None)
            .await
            .unwrap()
    );
    assert!(
        pipeline_step_ops::report_job_step(&db, canceled.id, &report(1, "running"))
            .await
            .unwrap()
    );
    let ending = db.begin().await.unwrap();
    assert!(rg_db::ops::pipeline_ops::settle_job_if_active(
        &ending,
        canceled.id,
        "canceled",
        None,
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap());
    let mut late = {
        let (db, job_id) = (db.clone(), canceled.id);
        tokio::spawn(async move {
            let report = StepReport {
                number: 2,
                status: "running",
                conclusion: None,
                exit_code: None,
                log: None,
            };
            pipeline_step_ops::report_job_step(&db, job_id, &report)
                .await
                .unwrap()
        })
    };
    assert_probe_stays_blocked(&mut late, "a step was reported past the end of its job").await;
    ending.commit().await.unwrap();
    assert!(!late.await.unwrap(), "a canceled job took a step report");
    let steps = pipeline_step_ops::list_step_summaries(&db, &[canceled.id])
        .await
        .unwrap();
    assert_eq!(
        steps
            .iter()
            .map(|step| (step.status.as_str(), step.finished_at.is_some()))
            .collect::<Vec<_>>(),
        [("cancelled", true), ("skipped", false)]
    );
}

/// card_d97de416d0b0: the variants of a matrix job on a real backend — the
/// `max-parallel` claim under the graph lock, the `fail-fast` cancellation in
/// the failing finish, and the placeholder of a matrix decided at run time,
/// taken by a conditional DELETE and replaced inside one transaction.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn pipeline_matrix_variants_are_portable() {
    use rg_db::ops::{pipeline_matrix_ops, pipeline_ops};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("matrix{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Matrix Smoke",
    )
    .await
    .expect("create owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("matrixrepo{suffix}")),
    )
    .await
    .expect("create repository");
    let (runner, _) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo.id,
        &format!("matrix-runner-{suffix}"),
        "[]",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let pipeline = pipeline_ops::create_pipeline(
        &db,
        repo.id,
        "0123456789012345678901234567890123456789",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let first = pipeline_ops::create_stage(&db, pipeline.id, "first", 0)
        .await
        .unwrap();
    let job = |stage_id: i64, name: String| {
        let db = db.clone();
        async move {
            pipeline_ops::create_job(
                &db, stage_id, &name, "echo ok", None, None, None, None, None, None, false, None,
                None, None,
            )
            .await
            .unwrap()
            .id
        }
    };
    let mut variants = Vec::new();
    for n in 1..=3 {
        let id = job(first.id, format!("test [n={n}]")).await;
        pipeline_matrix_ops::set_matrix_membership(&db, id, "test", true, Some(1))
            .await
            .unwrap();
        variants.push(id);
    }

    assert!(pipeline_ops::assign_job(&db, variants[0], runner.id)
        .await
        .unwrap());
    assert!(
        !pipeline_ops::assign_job(&db, variants[1], runner.id)
            .await
            .unwrap(),
        "max-parallel 1 holds the second variant back"
    );
    assert!(pipeline_ops::start_job_if_active(&db, variants[0], None)
        .await
        .unwrap());
    let started = pipeline_ops::get_job(&db, variants[0])
        .await
        .unwrap()
        .unwrap();
    pipeline_ops::finish_runner_job(
        &db,
        runner.id,
        &started,
        "failed",
        Some(1),
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap();
    for id in &variants[1..] {
        let job = pipeline_ops::get_job(&db, *id).await.unwrap().unwrap();
        assert_eq!(job.status, "canceled", "fail-fast");
        assert!(job.log.unwrap_or_default().contains("strategy.fail-fast"));
    }

    // A second pipeline: its first stage succeeds, so the placeholder in the
    // second is ready.
    let pipeline = pipeline_ops::create_pipeline(
        &db,
        repo.id,
        "1123456789012345678901234567890123456789",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let first = pipeline_ops::create_stage(&db, pipeline.id, "first", 0)
        .await
        .unwrap();
    let second_stage = pipeline_ops::create_stage(&db, pipeline.id, "second", 1)
        .await
        .unwrap();
    let setup = job(first.id, "setup".into()).await;
    pipeline_ops::finish_embedded_job(
        &db,
        pipeline.id,
        first.id,
        setup,
        "success",
        Some(0),
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap();
    let big = format!("{{\"steps\":\"{}\"}}", "x".repeat(200_000));
    let placeholder = job(second_stage.id, "test".into()).await;
    let doomed = job(second_stage.id, "other".into()).await;
    for id in [placeholder, doomed] {
        pipeline_matrix_ops::set_deferred_matrix(&db, id, &big)
            .await
            .unwrap();
    }
    let ready = pipeline_matrix_ops::ready_deferred_jobs(&db, repo.id)
        .await
        .unwrap();
    let mut ready_ids = ready.iter().map(|job| job.id).collect::<Vec<_>>();
    ready_ids.sort_unstable();
    assert_eq!(ready_ids, [placeholder, doomed]);
    assert_eq!(
        ready[0].deferred_matrix.as_deref().map(str::len),
        Some(big.len()),
        "a stored matrix past what TEXT holds"
    );
    let taken = ready.iter().find(|job| job.id == placeholder).unwrap();
    let stage_id = second_stage.id;
    for expected in [true, false] {
        let expanded = pipeline_matrix_ops::expand_deferred_job(&db, taken, |tx| async move {
            let written = pipeline_ops::create_job(
                &tx,
                stage_id,
                "test [n=x]",
                "echo x",
                None,
                None,
                None,
                None,
                None,
                None,
                false,
                None,
                None,
                None,
            )
            .await
            .map(|_| ());
            (tx, written)
        })
        .await
        .unwrap();
        assert_eq!(
            (expanded.taken, expanded.finished),
            (expected, None),
            "one caller takes the placeholder, and its variant is still to run"
        );
    }
    assert!(pipeline_ops::get_job(&db, placeholder)
        .await
        .unwrap()
        .is_none());
    let doomed_job = ready.iter().find(|job| job.id == doomed).unwrap();
    pipeline_matrix_ops::fail_deferred_job(&db, doomed_job, "The matrix could not be expanded\n")
        .await
        .unwrap();
    let failed = pipeline_ops::get_job(&db, doomed).await.unwrap().unwrap();
    assert_eq!(
        (failed.status.as_str(), failed.deferred_matrix),
        ("failed", None)
    );
}

/// A job held until the jobs it needs have finished, on every backend: the
/// hold keeps it from the poll and from a claim by id, a hold past what MySQL's
/// `TEXT` holds survives, and of two releases exactly one takes it — the
/// conditional UPDATE inside the graph transaction.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn held_jobs_are_portable() {
    use rg_db::ops::{pipeline_condition_ops, pipeline_ops};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("held{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Held Smoke",
    )
    .await
    .expect("create owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("heldrepo{suffix}")),
    )
    .await
    .expect("create repository");
    let (runner, _) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo.id,
        &format!("held-runner-{suffix}"),
        "[]",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let pipeline = pipeline_ops::create_pipeline(
        &db,
        repo.id,
        "2123456789012345678901234567890123456789",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let first = pipeline_ops::create_stage(&db, pipeline.id, "first", 0)
        .await
        .unwrap();
    let second = pipeline_ops::create_stage(&db, pipeline.id, "second", 1)
        .await
        .unwrap();
    let job = |stage_id: i64, name: &'static str| {
        let db = db.clone();
        async move {
            pipeline_ops::create_job(
                &db, stage_id, name, "echo ok", None, None, None, None, None, None, false, None,
                None, None,
            )
            .await
            .unwrap()
            .id
        }
    };
    let setup = job(first.id, "setup").await;
    let released = job(second.id, "deploy").await;
    let skipped = job(second.id, "preview").await;
    let big = format!("{{\"context\":\"{}\"}}", "x".repeat(200_000));
    for id in [released, skipped] {
        pipeline_condition_ops::set_deferred_condition(&db, id, &big)
            .await
            .unwrap();
    }
    assert!(
        pipeline_condition_ops::ready_deferred_conditions(&db, repo.id)
            .await
            .unwrap()
            .is_empty(),
        "setup has not run"
    );
    assert_eq!(
        pipeline_condition_ops::repositories_with_deferred_jobs(&db)
            .await
            .unwrap()
            .into_iter()
            .filter(|id| *id == repo.id)
            .count(),
        1,
        "a repository is named once, however many jobs of it are held"
    );
    pipeline_ops::finish_embedded_job(
        &db,
        pipeline.id,
        first.id,
        setup,
        "success",
        Some(0),
        None,
        Some(chrono::Utc::now().naive_utc()),
    )
    .await
    .unwrap();

    assert!(matches!(
        pipeline_ops::find_pending_job_for_runner(&db, repo.id, &[], true)
            .await
            .unwrap(),
        pipeline_ops::PendingPick::Nothing
    ));
    assert!(!pipeline_ops::assign_job(&db, released, runner.id)
        .await
        .unwrap());
    let ready = pipeline_condition_ops::ready_deferred_conditions(&db, repo.id)
        .await
        .unwrap();
    let mut ready_ids = ready.iter().map(|job| job.id).collect::<Vec<_>>();
    ready_ids.sort_unstable();
    assert_eq!(ready_ids, [released, skipped]);
    assert_eq!(
        ready[0].deferred_condition.as_deref().map(str::len),
        Some(big.len()),
        "a hold past what TEXT holds"
    );

    let to_release = ready.iter().find(|job| job.id == released).unwrap();
    for expected in [true, false] {
        let taken =
            pipeline_condition_ops::release_deferred_job(&db, to_release, None, |tx| async move {
                (tx, Ok(()))
            })
            .await
            .unwrap();
        assert_eq!(
            matches!(taken, pipeline_condition_ops::Release::Released(_)),
            expected,
            "one caller releases the job"
        );
    }
    let to_skip = ready.iter().find(|job| job.id == skipped).unwrap();
    assert!(
        pipeline_condition_ops::settle_held_job(&db, to_skip, "skipped", "Skipped\n")
            .await
            .unwrap()
            .is_none(),
        "deploy still has to run"
    );
    let skipped_job = pipeline_ops::get_job(&db, skipped).await.unwrap().unwrap();
    assert_eq!(
        (skipped_job.status.as_str(), skipped_job.deferred_condition),
        ("skipped", None)
    );
    assert!(
        !pipeline_condition_ops::repositories_with_deferred_jobs(&db)
            .await
            .unwrap()
            .contains(&repo.id),
        "no job of it is held any more"
    );
    assert!(pipeline_ops::assign_job(&db, released, runner.id)
        .await
        .unwrap());

    // One that cannot be started fails its pipeline though its row was allowed
    // to fail, and cancels the other variants of its matrix.
    let pipeline = pipeline_ops::create_pipeline(
        &db,
        repo.id,
        "2123456789012345678901234567890123456789",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let stage = pipeline_ops::create_stage(&db, pipeline.id, "shards", 0)
        .await
        .unwrap();
    let mut shards = Vec::new();
    for name in ["shard [n=1]", "shard [n=2]"] {
        let shard = pipeline_ops::create_job(
            &db, stage.id, name, "echo ok", None, None, None, None, None, None, true, None, None,
            None,
        )
        .await
        .unwrap()
        .id;
        rg_db::ops::pipeline_matrix_ops::set_matrix_membership(&db, shard, "shard", true, None)
            .await
            .unwrap();
        shards.push(shard);
    }
    pipeline_condition_ops::set_deferred_condition(&db, shards[0], "{}")
        .await
        .unwrap();
    let broken = pipeline_ops::get_job(&db, shards[0])
        .await
        .unwrap()
        .unwrap();
    let finished = pipeline_condition_ops::settle_held_job(&db, &broken, "failed", "No answer\n")
        .await
        .unwrap();
    assert_eq!(
        finished.map(|pipeline| pipeline.status).as_deref(),
        Some("failed")
    );
    let mut ended = Vec::new();
    for shard in shards {
        let shard = pipeline_ops::get_job(&db, shard).await.unwrap().unwrap();
        ended.push((shard.status, shard.allow_failure));
    }
    assert_eq!(
        ended,
        [("failed".to_owned(), false), ("canceled".to_owned(), true)]
    );

    // An older runner passes over the jobs of agent runs, which their pipeline
    // tells and not their row: all that wait, and no other job.
    let mut waiting = Vec::new();
    for (trigger, stages) in [("push", 1), (pipeline_ops::AGENT_RUN_TRIGGER, 2)] {
        let pipeline = pipeline_ops::create_pipeline(
            &db,
            repo.id,
            "2123456789012345678901234567890123456789",
            "refs/heads/main",
            trigger,
            None,
        )
        .await
        .unwrap();
        for order in 0..stages {
            let stage = pipeline_ops::create_stage(&db, pipeline.id, "work", order)
                .await
                .unwrap();
            waiting.push(job(stage.id, "work").await);
        }
    }
    let mut agent_jobs = pipeline_ops::pending_agent_jobs(&db, repo.id)
        .await
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>();
    agent_jobs.sort_unstable();
    assert_eq!(agent_jobs, waiting[1..]);
}

/// Put `main` and `feature` into a bare repository at `repo_root/<owner>/<name>.git`
/// through the git gateway, so a pull request has a head to resolve.
fn bare_repository_with_a_feature_branch(repo_root: &std::path::Path, owner: &str, name: &str) {
    let bare = repo_root.join(owner).join(format!("{name}.git"));
    std::fs::create_dir_all(&bare).expect("create the repository directory");
    let work = tempfile::tempdir().expect("work tree");
    let git = |dir: &std::path::Path, args: &[&str]| {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(args, Some(dir))
            .expect("run git")
            .ensure_success()
            .unwrap_or_else(|error| panic!("git {args:?}: {error:#}"));
    };
    git(&bare, &["init", "--bare", "-q", "-b", "main"]);
    git(work.path(), &["init", "-q", "-b", "main"]);
    git(work.path(), &["config", "user.name", "Smoke"]);
    git(
        work.path(),
        &["config", "user.email", "smoke@example.invalid"],
    );
    std::fs::write(work.path().join("README.md"), "smoke\n").unwrap();
    git(work.path(), &["add", "README.md"]);
    git(work.path(), &["commit", "-q", "-m", "main"]);
    git(work.path(), &["checkout", "-q", "-b", "feature"]);
    std::fs::write(work.path().join("feature.txt"), "feature\n").unwrap();
    git(work.path(), &["add", "feature.txt"]);
    git(work.path(), &["commit", "-q", "-m", "feature"]);
    let bare_text = bare.to_string_lossy().into_owned();
    git(work.path(), &["push", "-q", &bare_text, "main", "feature"]);
}

/// card_105b91bd40c2: the fifth criterion of the local-numbers phase on the
/// server databases. Two halves of the same promise, run against the backend
/// the CI job points at:
///
/// - `db_retry` — eight issues and eight pull requests filed at once on one
///   repository take eight distinct, consecutive numbers each, and every
///   correct create succeeds; a lost `(repo_id, number)` race is re-read, not
///   answered 5xx;
/// - `repo_number_floors` — deleting the newest issue and the newest pull
///   request leaves their numbers spent: the next filing gets the number after
///   them, not theirs again.
///
/// The migration itself runs on this database by `rg_db::run_migrations` above
/// every smoke test; this one is the runtime behaviour the table exists for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn local_numbers_are_unique_under_concurrency_and_never_reused_after_delete() {
    const FILINGS: usize = 8;
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 8)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("numbers{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Numbers Smoke",
    )
    .await
    .expect("create the owner");
    let repo_name = format!("numbersrepo{suffix}");
    let repository = rg_db::ops::repo_ops::create(&db, namespace_repo(owner.id, None, &repo_name))
        .await
        .expect("create the repository");
    let repo_root = tempfile::tempdir().expect("repository root");
    bare_repository_with_a_feature_branch(repo_root.path(), &username, &repo_name);

    let (repo_id, owner_id) = (repository.id, owner.id);
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(FILINGS * 2));
    let mut issues = Vec::new();
    let mut pulls = Vec::new();
    for index in 0..FILINGS {
        let (db_issue, start_issue) = (db.clone(), start.clone());
        issues.push(tokio::spawn(async move {
            start_issue.wait().await;
            rg_core::issue::service::create_issue(
                &db_issue,
                repo_id,
                owner_id,
                format!("concurrent issue {index}"),
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .map(|issue| issue.number)
        }));
        let (db_pull, start_pull) = (db.clone(), start.clone());
        let root = repo_root.path().to_path_buf();
        pulls.push(tokio::spawn(async move {
            start_pull.wait().await;
            rg_core::pull_request::service::create_pr(
                &db_pull,
                &root,
                repo_id,
                owner_id,
                format!("concurrent pull request {index}"),
                None,
                "feature".to_string(),
                "main".to_string(),
                None,
                false,
                None,
                None,
                None,
            )
            .await
            .map(|pr| pr.number)
        }));
    }
    for (what, handles) in [("issue", issues), ("pull request", pulls)] {
        let mut numbers = Vec::new();
        for handle in handles {
            let number = handle
                .await
                .expect("the filing task joins")
                .unwrap_or_else(|error| panic!("a concurrent {what} filing failed: {error:#}"));
            numbers.push(number);
        }
        numbers.sort_unstable();
        assert_eq!(
            numbers,
            (1..=FILINGS as i64).collect::<Vec<_>>(),
            "concurrent {what} filings must take distinct consecutive numbers"
        );
    }

    let storage = rg_core::blob_storage::LocalBlobStorage::new(repo_root.path());
    let newest = FILINGS as i64;
    rg_core::issue::moderation::delete_issue(&db, &storage, repository.id, newest, owner.id)
        .await
        .expect("delete the newest issue");
    rg_core::issue::moderation::delete_pull_request(
        &db,
        &storage,
        repo_root.path(),
        &repository,
        newest,
        owner.id,
        None,
    )
    .await
    .expect("delete the newest pull request");

    let next_issue = rg_core::issue::service::create_issue(
        &db,
        repository.id,
        owner.id,
        "after the deletion".to_string(),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("file an issue after the deletion");
    assert_eq!(
        next_issue.number,
        newest + 1,
        "the deleted issue's number must stay spent"
    );
    let next_pull = rg_core::pull_request::service::create_pr(
        &db,
        repo_root.path(),
        repository.id,
        owner.id,
        "after the deletion".to_string(),
        None,
        "feature".to_string(),
        "main".to_string(),
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("open a pull request after the deletion");
    assert_eq!(
        next_pull.number,
        newest + 1,
        "the deleted pull request's number must stay spent"
    );
}

/// A pull request on its way into a milestone and the deletion of that
/// milestone wait for each other, whichever is ahead: none names a milestone
/// that is gone, and one that was refused leaves neither a row nor a held
/// commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn a_milestone_is_not_deleted_past_a_pull_request_on_its_way_in() {
    use rg_db::entities::{milestone, pull_request};
    use sea_orm::{ConnectionTrait, TransactionTrait};

    /// Long enough for a step that is not waiting to have finished.
    const SETTLED: std::time::Duration = std::time::Duration::from_millis(1500);

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 8)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let username = format!("planned{}", &suffix[..10]);
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Milestones Smoke",
    )
    .await
    .expect("create the owner")
    .id;
    let repo = rg_db::ops::repo_ops::create(&db, namespace_repo(owner, None, "planned"))
        .await
        .expect("create the repository")
        .id;
    let writer_name = format!("planwrt{}", &suffix[..10]);
    let writer = rg_db::ops::user_ops::create_user(
        &db,
        &writer_name,
        &format!("{writer_name}@example.invalid"),
        "unused",
        "Milestones Collaborator",
    )
    .await
    .expect("create direct write collaborator")
    .id;
    rg_db::ops::repo_collaborator_ops::create(
        &db,
        rg_db::entities::repo_collaborator::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo),
            user_id: Set(writer),
            permission: Set("write".to_string()),
            created_at: Set(chrono::Utc::now()),
        },
    )
    .await
    .expect("grant direct write permission");
    let dir = tempfile::tempdir().expect("repository root");
    bare_repository_with_a_feature_branch(dir.path(), &username, "planned");
    let root = dir.path().to_path_buf();
    let held = || {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(
                &["for-each-ref", "refs/plombir"],
                Some(&root.join(&username).join("planned.git")),
            )
            .expect("run git")
            .stdout_str()
            .to_string()
    };
    let new_milestone = || async {
        let now = chrono::Utc::now();
        rg_db::ops::milestone_ops::create(
            &db,
            milestone::ActiveModel {
                repo_id: Set(repo),
                title: Set("1.0".to_string()),
                state: Set("open".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("create a milestone")
        .id
    };
    let open = |milestone: Option<i64>| {
        let (db, root) = (db.clone(), root.clone());
        tokio::spawn(async move {
            rg_core::pull_request::create_pr(
                &db,
                &root,
                repo,
                writer,
                "Planned".to_string(),
                None,
                "feature".to_string(),
                "main".to_string(),
                None,
                false,
                milestone,
                None,
                None,
            )
            .await
        })
    };
    let put = |number: i64, milestone: i64| {
        let (db, root) = (db.clone(), root.clone());
        tokio::spawn(async move {
            rg_core::pull_request::update_pr(
                &db,
                &root,
                repo,
                number,
                None,
                None,
                None,
                None,
                Some(Some(milestone)),
                None,
                writer,
                None,
            )
            .await
            .map(|updated| updated.pull_request)
        })
    };
    let delete = |milestone: i64| {
        let db = db.clone();
        tokio::spawn(async move { rg_db::ops::milestone_ops::delete_by_id(&db, milestone).await })
    };
    let into = |number: i64| {
        let db = &db;
        async move {
            rg_db::ops::pull_request_ops::find_by_repo_and_number(db, repo, number)
                .await
                .expect("read the pull request")
                .map(|pr| pr.milestone_id)
        }
    };

    let first = open(None).await.unwrap().expect("open one outside").number;
    let kept = held();

    // The deletion is ahead: what it deletes is not there for either of them.
    let gone = new_milestone().await;
    let ahead = db.begin().await.expect("begin a deletion");
    milestone::Entity::delete_by_id(gone)
        .exec(&ahead)
        .await
        .expect("delete the milestone");
    let (opening, putting) = (open(Some(gone)), put(first, gone));
    tokio::time::sleep(SETTLED).await;
    assert!(!opening.is_finished() && !putting.is_finished());
    ahead.commit().await.expect("commit the deletion");
    for late in [opening, putting] {
        let refused = late.await.unwrap().expect_err("the milestone is gone");
        assert!(
            refused.is::<rg_core::error::NotFound>(),
            "expected a 404: {refused:#}"
        );
    }
    assert_eq!(into(first).await, Some(None));
    assert_eq!(into(first + 1).await, None, "a refused one left its row");
    assert_eq!(held(), kept, "a refused one left its commit held");

    // They are ahead: each has the milestone and waits for a row, and the
    // deletion that comes meanwhile takes them out of it when they are done.
    // SQLite has one writer, so there the deletion may come first after all.
    let taken = new_milestone().await;
    let ahead = db.begin().await.expect("begin");
    ahead
        .execute_unprepared(&format!(
            "UPDATE pull_requests SET title = 'Held' WHERE repo_id = {repo} AND number = {first}"
        ))
        .await
        .expect("hold the pull request");
    let putting = put(first, taken);
    tokio::time::sleep(SETTLED).await;
    let deleting = delete(taken);
    tokio::time::sleep(SETTLED).await;
    assert!(!putting.is_finished() && !deleting.is_finished());
    ahead.commit().await.expect("let the pull request go");
    let put_in = putting.await.unwrap();
    assert!(deleting.await.unwrap().expect("delete the milestone"));
    assert!(put_in.is_ok() || put_in.is_err_and(|error| error.is::<rg_core::error::NotFound>()));
    assert_eq!(into(first).await, Some(None));

    let taken = new_milestone().await;
    let ahead = db.begin().await.expect("begin");
    let same_number = pull_request::ActiveModel {
        id: sea_orm::NotSet,
        number: Set(first + 1),
        ..rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, repo, first)
            .await
            .expect("read the pull request")
            .expect("it is there")
            .into()
    };
    rg_db::ops::pull_request_ops::create(&ahead, same_number.reset_all())
        .await
        .expect("take the next number");
    let opening = open(Some(taken));
    tokio::time::sleep(SETTLED).await;
    let deleting = delete(taken);
    tokio::time::sleep(SETTLED).await;
    assert!(!opening.is_finished() && !deleting.is_finished());
    ahead.rollback().await.expect("give the number back");
    let opened = opening.await.unwrap();
    assert!(deleting.await.unwrap().expect("delete the milestone"));
    match opened {
        Ok(pr) => assert_eq!(into(pr.number).await, Some(None)),
        Err(error) => assert!(error.is::<rg_core::error::NotFound>(), "{error:#}"),
    }

    // ── Findings 2, 3, and 4 on PostgreSQL, MySQL, and MariaDB ─────────────
    // Finding 3: under InnoDB REPEATABLE READ, a concurrent PR update that sets
    // both `milestone_id` and `labels` must read prior labels by current state
    // after acquiring the PR row lock — not from the stale snapshot started by
    // earlier permission/milestone reads. Test both interleavings:
    //   (a) A adds `bug` while B sets milestone + `["bug"]` → added_label_ids is empty.
    //   (b) A removes `bug` while B sets milestone + `["bug"]` → added_label_ids == [bug_id].
    {
        use rg_db::entities::label;

        let now = chrono::Utc::now();
        let bug_id = rg_db::ops::label_ops::create(
            &db,
            label::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(repo),
                name: Set("bug".to_string()),
                color: Set("#d73a4a".to_string()),
                description: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("create bug label")
        .id;
        let docs_id = rg_db::ops::label_ops::create(
            &db,
            label::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(repo),
                name: Set("docs".to_string()),
                color: Set("#0075ca".to_string()),
                description: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("create docs label")
        .id;

        let pr_row = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, repo, first)
            .await
            .expect("find PR")
            .expect("PR exists");
        rg_db::ops::pr_label_ops::set_labels(&db, pr_row.id, vec![])
            .await
            .expect("clear PR labels");
        let ms_a = new_milestone().await;

        let wait_milestone_locked = |milestone_id: i64| {
            let db = db.clone();
            async move {
                use sea_orm::sea_query::{LockBehavior, LockType};
                use sea_orm::QuerySelect;

                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
                loop {
                    let probe = db.begin().await.expect("begin NOWAIT probe");
                    let locked = milestone::Entity::find_by_id(milestone_id)
                        .lock_with_behavior(LockType::Update, LockBehavior::Nowait)
                        .one(&probe)
                        .await;
                    if let Err(err) = probe.rollback().await {
                        let _ = err;
                    }
                    if locked.is_err() {
                        return;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "timed out waiting for collaborator to acquire milestone {milestone_id}"
                    );
                    tokio::task::yield_now().await;
                }
            }
        };

        // Interleaving (a): A holds PR row and inserts `bug` (uncommitted).
        // Collaborator B runs `can_write_repo_in` (plain SELECT opening
        // REPEATABLE READ snapshot) + `hold_milestone(ms_a)` (locks ms_a), then
        // blocks on PR row lock. Probing `ms_a` with NOWAIT proves both completed
        // before `tx_a.commit()` with zero `sleep`.
        let tx_a = db.begin().await.expect("begin tx_a");
        tx_a.execute_unprepared(&format!(
            "UPDATE pull_requests SET title = 'A adds bug' WHERE id = {}",
            pr_row.id
        ))
        .await
        .expect("lock PR row in tx_a");
        rg_db::ops::pr_label_ops::set_labels(&tx_a, pr_row.id, vec![bug_id])
            .await
            .expect("tx_a attaches bug");

        let (db_b, root_b) = (db.clone(), root.clone());
        let task_b = tokio::spawn(async move {
            rg_core::pull_request::update_pr(
                &db_b,
                &root_b,
                repo,
                first,
                None,
                None,
                None,
                None,
                Some(Some(ms_a)),
                Some(vec!["bug".to_string()]),
                writer,
                None,
            )
            .await
        });
        wait_milestone_locked(ms_a).await;
        assert!(
            !task_b.is_finished(),
            "B must block on PR row lock held by A"
        );
        tx_a.commit().await.expect("commit tx_a");
        let outcome_b = task_b.await.unwrap().expect("B succeeds");
        assert!(
            outcome_b.added_label_ids.is_empty(),
            "interleaving (a): B must see bug added by A and report no newly added labels, got {:?}",
            outcome_b.added_label_ids
        );

        // Interleaving (b): PR currently has `bug`. A holds PR row and removes `bug`
        // (uncommitted). Collaborator B sets milestone `ms_b` + `labels = ["bug"]`.
        let ms_b = new_milestone().await;
        let tx_a2 = db.begin().await.expect("begin tx_a2");
        tx_a2
            .execute_unprepared(&format!(
                "UPDATE pull_requests SET title = 'A removes bug' WHERE id = {}",
                pr_row.id
            ))
            .await
            .expect("lock PR row in tx_a2");
        rg_db::ops::pr_label_ops::set_labels(&tx_a2, pr_row.id, vec![])
            .await
            .expect("tx_a2 clears bug");

        let (db_b2, root_b2) = (db.clone(), root.clone());
        let task_b2 = tokio::spawn(async move {
            rg_core::pull_request::update_pr(
                &db_b2,
                &root_b2,
                repo,
                first,
                None,
                None,
                None,
                None,
                Some(Some(ms_b)),
                Some(vec!["bug".to_string()]),
                writer,
                None,
            )
            .await
        });
        wait_milestone_locked(ms_b).await;
        assert!(
            !task_b2.is_finished(),
            "B2 must block on PR row lock held by A2"
        );
        tx_a2.commit().await.expect("commit tx_a2");
        let outcome_b2 = task_b2.await.unwrap().expect("B2 succeeds");
        assert_eq!(
            outcome_b2.added_label_ids,
            vec![bug_id],
            "interleaving (b): B2 must see bug removed by A2 and report bug as newly added"
        );

        // Finding 4: concurrent label deletion vs PATCH and POST must return
        // `NotFound` (404, never a 500 FK violation), keeping prior labels on
        // PATCH and leaving no PR row or held ref on POST.
        let temp_label = rg_db::ops::label_ops::create(
            &db,
            label::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(repo),
                name: Set("ephemeral".to_string()),
                color: Set("#ffaa00".to_string()),
                description: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("create ephemeral label")
        .id;
        rg_db::ops::pr_label_ops::set_labels(&db, pr_row.id, vec![docs_id])
            .await
            .expect("set prior label docs");

        let del_tx = db.begin().await.expect("begin label delete tx");
        rg_db::ops::administration_ops::lock_repository(&del_tx, repo)
            .await
            .expect("lock repo in del_tx");
        assert!(
            rg_db::ops::label_ops::delete_by_id_in_repo(&del_tx, repo, temp_label)
                .await
                .expect("delete ephemeral label")
        );

        let refs_before_post = held();
        let (db_patch, root_patch) = (db.clone(), root.clone());
        let patch_race = tokio::spawn(async move {
            rg_core::pull_request::update_pr(
                &db_patch,
                &root_patch,
                repo,
                first,
                None,
                None,
                None,
                None,
                None,
                Some(vec!["ephemeral".to_string()]),
                owner,
                None,
            )
            .await
        });
        let (db_post, root_post) = (db.clone(), root.clone());
        let post_race = tokio::spawn(async move {
            rg_core::pull_request::create_pr(
                &db_post,
                &root_post,
                repo,
                owner,
                "Ephemeral labeled PR".to_string(),
                None,
                "feature".to_string(),
                "main".to_string(),
                None,
                false,
                None,
                Some(vec!["ephemeral".to_string()]),
                None,
            )
            .await
        });
        tokio::time::sleep(SETTLED).await;
        assert!(!patch_race.is_finished() && !post_race.is_finished());
        del_tx.commit().await.expect("commit label delete");

        let patch_err = patch_race
            .await
            .unwrap()
            .expect_err("PATCH with deleted label must fail");
        assert!(
            patch_err
                .downcast_ref::<rg_core::error::NotFound>()
                .is_some(),
            "PATCH expected NotFound (404), got {patch_err:#}"
        );
        assert_eq!(
            rg_db::ops::pr_label_ops::get_label_names_by_pr_ids(&db, &[pr_row.id])
                .await
                .unwrap()
                .remove(&pr_row.id)
                .unwrap_or_default(),
            vec!["docs".to_string()],
            "PATCH must preserve prior label set"
        );

        let post_err = post_race
            .await
            .unwrap()
            .expect_err("POST with deleted label must fail");
        assert!(
            post_err
                .downcast_ref::<rg_core::error::NotFound>()
                .is_some(),
            "POST expected NotFound (404), got {post_err:#}"
        );
        assert_eq!(
            held(),
            refs_before_post,
            "POST refused on deleted label must not leak a held ref"
        );

        // Finding 4: two concurrent updates requesting labels in opposite orders
        // (`["docs", "bug"]` vs `["bug", "docs"]`) must both succeed without deadlock.
        let (db_o1, root_o1) = (db.clone(), root.clone());
        let (db_o2, root_o2) = (db.clone(), root.clone());
        let (r1, r2) = tokio::join!(
            tokio::spawn(async move {
                rg_core::pull_request::update_pr(
                    &db_o1,
                    &root_o1,
                    repo,
                    first,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(vec!["docs".to_string(), "bug".to_string()]),
                    owner,
                    None,
                )
                .await
            }),
            tokio::spawn(async move {
                rg_core::pull_request::update_pr(
                    &db_o2,
                    &root_o2,
                    repo,
                    first,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(vec!["bug".to_string(), "docs".to_string()]),
                    owner,
                    None,
                )
                .await
            }),
        );
        r1.unwrap().expect("opposite-order update 1 succeeds");
        r2.unwrap().expect("opposite-order update 2 succeeds");

        // Finding 2: revoking write permission on a real server database blocks
        // an in-flight `PATCH {"labels": []}` and `POST` with labels under the
        // repository lock, returning `Forbidden` (403) and preserving labels.
        let collab_user = rg_db::ops::user_ops::create_user(
            &db,
            &format!("planwriter{}", &suffix[..8]),
            &format!("planwriter{}@example.invalid", &suffix[..8]),
            "unused",
            "Plan Writer",
        )
        .await
        .expect("create collaborator user");
        let collab = rg_db::ops::repo_collaborator_ops::create(
            &db,
            rg_db::entities::repo_collaborator::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(repo),
                user_id: Set(collab_user.id),
                permission: Set("write".to_string()),
                created_at: Set(now),
            },
        )
        .await
        .expect("grant write permission");
        rg_db::ops::pr_label_ops::set_labels(&db, pr_row.id, vec![bug_id])
            .await
            .expect("attach bug before revocation");

        // Hold the repository lock and downgrade collaborator to `read`
        // (matching `left_access::lower_permission`'s lock on `repositories`).
        let revoke_tx = db.begin().await.expect("begin revoke tx");
        rg_db::ops::administration_ops::lock_repository(&revoke_tx, repo)
            .await
            .expect("lock repo in revoke_tx");
        rg_db::ops::repo_collaborator_ops::update_permission_in(
            &revoke_tx,
            collab.id,
            "read".to_string(),
        )
        .await
        .expect("downgrade collaborator");

        let (db_rev, root_rev) = (db.clone(), root.clone());
        let collab_uid = collab_user.id;
        let clear_race = tokio::spawn(async move {
            rg_core::pull_request::update_pr(
                &db_rev,
                &root_rev,
                repo,
                first,
                None,
                None,
                None,
                None,
                None,
                Some(vec![]),
                collab_uid,
                None,
            )
            .await
        });
        tokio::time::sleep(SETTLED).await;
        assert!(
            !clear_race.is_finished(),
            "label clear must wait on repository lock held by permission revocation"
        );
        revoke_tx.commit().await.expect("commit revocation");
        let revoke_err = clear_race
            .await
            .unwrap()
            .expect_err("revoked collaborator must fail with Forbidden");
        assert!(
            revoke_err
                .downcast_ref::<rg_core::error::Forbidden>()
                .is_some(),
            "expected Forbidden (403), got {revoke_err:#}"
        );
        assert_eq!(
            rg_db::ops::pr_label_ops::get_label_names_by_pr_ids(&db, &[pr_row.id])
                .await
                .unwrap()
                .remove(&pr_row.id)
                .unwrap_or_default(),
            vec!["bug".to_string()],
            "label attached by owner must survive revoked collaborator's clear attempt"
        );
    }
}

/// Starting an agent run is decided by conditional writes, and they hold on
/// every backend with real concurrency (card_b391e92474a0):
///
/// - the day's last run is taken once: a second transaction asking for it
///   waits on the first one's row and then finds the day spent, instead of
///   passing a count both of them read;
/// - an attempt names one pipeline, whoever queues it;
/// - a run ends once, whoever ends it.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn agent_run_launch_writes_are_race_free() {
    use rg_db::entities::{agent_run, agent_run_attempt, agent_run_quota};

    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    // No foreign key on the allowance: any bot id will do, and a fresh one
    // keeps reruns apart.
    let bot_id = i64::from(uuid::Uuid::new_v4().as_fields().0 & 0x7fff_ffff) + 1_000_000;
    let day = "2026-11-28";
    assert!(
        rg_db::ops::agent_run_ops::reserve_daily_run(&db, bot_id, day, 2)
            .await
            .expect("open the day")
    );

    let first = db.begin().await.expect("begin the first launch");
    assert!(
        rg_db::ops::agent_run_ops::reserve_daily_run(&first, bot_id, day, 2)
            .await
            .expect("take the last run"),
        "the first transaction did not get the last run"
    );
    let mut second = {
        let db = db.clone();
        tokio::spawn(async move {
            let txn = db.begin().await.expect("begin the second launch");
            let taken = rg_db::ops::agent_run_ops::reserve_daily_run(&txn, bot_id, day, 2)
                .await
                .expect("ask for the last run");
            txn.commit().await.expect("commit the second launch");
            taken
        })
    };
    assert_probe_stays_blocked(
        &mut second,
        "the second launch read the allowance past an uncommitted reservation",
    )
    .await;
    first.commit().await.expect("commit the first launch");
    assert!(
        !second.await.expect("the second launch finished"),
        "the day's last run was taken twice"
    );
    let row = agent_run_quota::Entity::find()
        .filter(agent_run_quota::Column::BotId.eq(bot_id))
        .one(&db)
        .await
        .unwrap()
        .expect("the day's row");
    assert_eq!((row.day.as_str(), row.used), (day, 2));
    assert!(
        rg_db::ops::agent_run_ops::reserve_daily_run(&db, bot_id, "2026-11-29", 2)
            .await
            .unwrap(),
        "the next day starts fresh"
    );

    // One pipeline per attempt, one end per run.
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("launchowner{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Agent Launch Smoke",
    )
    .await
    .expect("create run owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("launchrepo{suffix}")),
    )
    .await
    .expect("create repository");
    let pipeline = |n: u8| {
        rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            "0000000000000000000000000000000000000000",
            "refs/heads/main",
            if n == 0 { "agent_run" } else { "push" },
            Some(owner.id),
        )
    };
    let (carrier, rival) = (
        pipeline(0).await.expect("the carrier"),
        pipeline(1).await.expect("the rival"),
    );
    let run = agent_run::ActiveModel {
        bot_id: Set(bot_id),
        repository_id: Set(repo.id),
        iteration: Set(1),
        triggered_by: Set(owner.id),
        trigger_key: Set(format!("launch:{suffix}")),
        status: Set("queued".to_string()),
        active: Set(Some(true)),
        commit_sha: Set(Some("0000000000000000000000000000000000000000".to_string())),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("the run");
    assert_eq!(
        run.commit_sha.as_deref(),
        Some("0000000000000000000000000000000000000000")
    );
    let attempt = agent_run_attempt::ActiveModel {
        run_id: Set(run.id),
        attempt: Set(1),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("the attempt");
    assert!(
        rg_db::ops::agent_run_ops::link_attempt_pipeline(&db, attempt.id, carrier.id)
            .await
            .unwrap()
    );
    assert!(
        !rg_db::ops::agent_run_ops::link_attempt_pipeline(&db, attempt.id, rival.id)
            .await
            .unwrap(),
        "a second pipeline took an attempt another one carries"
    );
    // An attempt that ended before it was queued takes no pipeline either
    // (card_6a3d63af7ea7).
    let ended_attempt = agent_run_attempt::ActiveModel {
        run_id: Set(run.id),
        attempt: Set(2),
        created_at: Set(chrono::Utc::now()),
        finished_at: Set(Some(chrono::Utc::now())),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("the ended attempt");
    assert!(
        !rg_db::ops::agent_run_ops::link_attempt_pipeline(&db, ended_attempt.id, rival.id)
            .await
            .unwrap(),
        "an attempt that ended was queued"
    );
    let now = chrono::Utc::now();
    assert!(rg_db::ops::agent_run_ops::finish_run(
        &db,
        run.id,
        "cancelled",
        Some("unassigned"),
        now
    )
    .await
    .unwrap());
    assert!(
        !rg_db::ops::agent_run_ops::finish_run(&db, run.id, "succeeded", None, now)
            .await
            .unwrap(),
        "a run ended twice"
    );
    let ended = agent_run::Entity::find_by_id(run.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((ended.status.as_str(), ended.active), ("cancelled", None));

    // The pipeline is queued while its run is being ended, after the ending
    // transaction took its snapshot. MySQL keeps showing that transaction the
    // rows as they were; the pipeline ends with the run all the same, and not
    // only once somebody comes back to it.
    let run = agent_run::ActiveModel {
        bot_id: Set(bot_id),
        repository_id: Set(repo.id),
        iteration: Set(1),
        triggered_by: Set(owner.id),
        trigger_key: Set(format!("ending:{suffix}")),
        status: Set("queued".to_string()),
        active: Set(Some(true)),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("the run that is ended");
    let attempt = agent_run_attempt::ActiveModel {
        run_id: Set(run.id),
        attempt: Set(1),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("its attempt");
    let ending = db.begin().await.expect("begin ending the run");
    assert!(agent_run::Entity::find_by_id(run.id)
        .one(&ending)
        .await
        .expect("read the run that is ended")
        .is_some());
    let queueing = db.begin().await.expect("begin queueing its pipeline");
    let late = rg_db::ops::pipeline_ops::create_pipeline(
        &queueing,
        repo.id,
        "0000000000000000000000000000000000000000",
        "refs/heads/main",
        "agent_run",
        Some(owner.id),
    )
    .await
    .expect("the late pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(&queueing, late.id, "agent", 0)
        .await
        .expect("its stage");
    let job = rg_db::ops::pipeline_ops::create_job(
        &queueing,
        stage.id,
        "agent",
        "echo",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        Some("on_success"),
        None,
    )
    .await
    .expect("its job");
    assert!(
        rg_db::ops::agent_run_ops::link_attempt_pipeline(&queueing, attempt.id, late.id)
            .await
            .expect("link the late pipeline")
    );
    queueing.commit().await.expect("queue the late pipeline");
    assert!(
        rg_core::agent::run::end_run_in(&ending, run.id, "cancelled", "unassigned")
            .await
            .expect("end the run")
            .is_some()
    );
    ending.commit().await.expect("commit the end of the run");
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(&db, late.id)
        .await
        .unwrap()
        .unwrap();
    let job = rg_db::ops::pipeline_ops::get_job(&db, job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (pipeline.status.as_str(), job.status.as_str()),
        ("canceled", "canceled"),
        "the run ended and its pipeline is still active"
    );

    // One approval lets a withheld push run. A second waits for the first to
    // publish its pipeline, and finds it taken.
    let (branch, commit) = ("refs/heads/agent/helper/1-fix", "1".repeat(40));
    let publishing = db.begin().await.expect("begin letting a push run");
    assert!(
        rg_db::ops::withheld_push_ops::claim(&publishing, repo.id, branch, &commit)
            .await
            .expect("claim the push")
    );
    let mut second = {
        let (db, commit, repo_id) = (db.clone(), commit.clone(), repo.id);
        tokio::spawn(async move {
            rg_db::ops::withheld_push_ops::claim(&db, repo_id, branch, &commit)
                .await
                .expect("ask for the push a second time")
        })
    };
    assert_probe_stays_blocked(
        &mut second,
        "the second approval did not wait for the first one's pipeline",
    )
    .await;
    rg_db::ops::withheld_push_ops::record_pipeline(
        &publishing,
        repo.id,
        branch,
        &commit,
        carrier.id,
    )
    .await
    .expect("name the pipeline");
    publishing.commit().await.expect("publish the pipeline");
    assert!(!second.await.expect("the second approval finished"));
    let answered = rg_db::ops::withheld_push_ops::find(&db, repo.id, branch, &commit)
        .await
        .unwrap()
        .expect("the push was let run");
    assert_eq!(answered.pipeline_id, Some(carrier.id));
    // Git tells these branches apart, whatever the database thinks.
    assert!(rg_db::ops::withheld_push_ops::claim(
        &db,
        repo.id,
        "refs/heads/agent/helper/1-Fix",
        &commit
    )
    .await
    .unwrap());
}

/// Handing an agent run's job out, taking it back from a runner and ending the
/// run lock the same rows: the run, then its pipeline, then the job
/// (card_056a2d510411). A transaction that held the job while it waited for the
/// run or for the pipeline met the end of the run coming the other way, and the
/// server could only kill one of the two.
///
/// Each crossing is held open on a second connection, and the job is asked for
/// on a third: whoever waits for what comes before the job does not hold it.
/// Whoever wins, a run that ended leaves no job to run and no token that works.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn an_agent_run_and_its_job_are_locked_in_one_order() {
    use rg_core::agent::{job::hand_out, profile, run::end_run_in};
    use rg_db::entities::{access_token, agent_run, agent_run_attempt, pipeline, pipeline_job};
    use rg_db::ops::{agent_run_ops, pipeline_ops, runner_ops};
    use std::sync::Arc;
    use std::time::Duration;

    const KEY: &str = "agent-lock-order-smoke";
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 6)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let username = format!("lockowner{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &username,
        &format!("{username}@example.invalid"),
        "unused",
        "Agent Lock Order Smoke",
    )
    .await
    .unwrap();
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("lockrepo{suffix}")),
    )
    .await
    .unwrap();
    let bot = rg_core::user::bots::create_bot(
        &db,
        rg_core::user::service::LdapDirectories {
            encryption_key: KEY,
            transport_policy: &Default::default(),
        },
        owner.id,
        &format!("lockbot{suffix}"),
        None,
    )
    .await
    .unwrap();
    profile::save(
        &db,
        &rg_core::auth::encryption::derive_key(KEY),
        &bot,
        profile::ProfileUpdate {
            enabled: true,
            preset: "custom".to_string(),
            image: Some("ghcr.io/acme/agent:1".to_string()),
            command: Some("run-agent".to_string()),
            runner_tags: None,
            model_key: profile::ModelKey::Set("sk-smoke-0123456789".to_string()),
            timeout_secs: None,
            max_runs_per_day: None,
            max_iterations: None,
            can_create_issues: false,
            max_issues_per_run: None,
            egress_allow: Vec::new(),
            repository_ids: vec![repo.id],
        },
    )
    .await
    .unwrap();
    // The hand-out checks the bot's write grant even on this synthetic run.
    rg_core::collaborator::service::add_collaborator(
        &db,
        repo.id,
        bot.id,
        "write".to_string(),
        Some(owner.id),
    )
    .await
    .unwrap();
    let (runner, _) =
        runner_ops::register_runner(&db, None, repo.id, "locks", "[]", None, None, None)
            .await
            .unwrap();

    // A run as `enqueue_agent_run` leaves it: queued, its job waiting for a
    // runner, and the runner asking for work.
    let queue_run = |name: &'static str| {
        let (db, runner_id) = (db.clone(), runner.id);
        let (repo_id, owner_id, bot_id) = (repo.id, owner.id, bot.id);
        let trigger_key = format!("{name}:{suffix}");
        async move {
            runner_ops::mark_polling_runner_online(&db, runner_id)
                .await
                .unwrap();
            let run = agent_run::ActiveModel {
                bot_id: Set(bot_id),
                repository_id: Set(repo_id),
                iteration: Set(1),
                triggered_by: Set(owner_id),
                trigger_key: Set(trigger_key),
                status: Set("queued".to_string()),
                active: Set(Some(true)),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
            let attempt = agent_run_attempt::ActiveModel {
                run_id: Set(run.id),
                attempt: Set(1),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
            let pipeline = pipeline_ops::create_pipeline(
                &db,
                repo_id,
                "0000000000000000000000000000000000000000",
                "refs/heads/main",
                "agent_run",
                Some(owner_id),
            )
            .await
            .unwrap();
            let stage = pipeline_ops::create_stage(&db, pipeline.id, "agent", 0)
                .await
                .unwrap();
            let job = pipeline_ops::create_job(
                &db, stage.id, "agent", "echo", None, None, None, None, None, None, false, None,
                None, None,
            )
            .await
            .unwrap();
            assert!(
                agent_run_ops::link_attempt_pipeline(&db, attempt.id, pipeline.id)
                    .await
                    .unwrap()
            );
            (run, attempt, pipeline, job)
        }
    };
    let token_of = |pipeline: pipeline::Model| {
        let db = db.clone();
        async move {
            rg_core::agent::job::job_credentials(
                &db,
                true,
                KEY,
                Some("https://forge.example"),
                &pipeline,
            )
            .await
            .unwrap()
            .expect("an agent run's pipeline")
            .expect("a run that is handed out")
            .token
        }
    };
    let ended_whole = |crossing: &'static str, run_id: i64, attempt_id: i64, job_id: i64| {
        let db = db.clone();
        async move {
            let run = agent_run::Entity::find_by_id(run_id)
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let job = pipeline_ops::get_job(&db, job_id).await.unwrap().unwrap();
            assert_eq!(
                (run.status.as_str(), run.active, job.status.as_str()),
                ("cancelled", None, "canceled"),
                "{crossing}"
            );
            let token = access_token::Entity::find()
                .filter(access_token::Column::AgentRunAttemptId.eq(attempt_id))
                .one(&db)
                .await
                .unwrap();
            assert!(token.is_none(), "{crossing}: a token outlived its run");
        }
    };

    // The end of the run is under way, and the job is wanted by another.
    for crossing in ["handed out", "handed back", "given up as lost"] {
        let (run, attempt, pipeline, job) = queue_run(crossing).await;
        let token = token_of(pipeline.clone()).await;
        let ending = db.begin().await.unwrap();
        if crossing == "handed out" {
            agent_run::Entity::find_by_id(run.id)
                .lock_exclusive()
                .one(&ending)
                .await
                .unwrap()
                .unwrap();
        } else {
            assert!(pipeline_ops::assign_job_with_mask_snapshot(
                &db,
                &job,
                runner.id,
                "mask",
                Some(&*hand_out(token.clone())),
            )
            .await
            .unwrap());
            let assigned = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
            assert!(
                pipeline_ops::start_runner_job(&db, &assigned, chrono::Utc::now().naive_utc())
                    .await
                    .unwrap()
            );
            pipeline::Entity::find_by_id(pipeline.id)
                .lock_exclusive()
                .one(&ending)
                .await
                .unwrap()
                .unwrap();
        }
        let mut wanted = {
            let (db, job, runner_id) = (db.clone(), job.clone(), runner.id);
            tokio::spawn(async move {
                match crossing {
                    "handed out" => {
                        pipeline_ops::assign_job_with_mask_snapshot(
                            &db,
                            &job,
                            runner_id,
                            "mask",
                            Some(&*hand_out(token)),
                        )
                        .await
                    }
                    "handed back" => pipeline_ops::hand_back_active_job(&db, job.id)
                        .await
                        .map(|handed_back| handed_back.is_queued()),
                    _ => retire_as_read(&db, runner_id)
                        .await
                        .map(|handed_back| handed_back > Some(0)),
                }
            })
        };
        assert_probe_stays_blocked(&mut wanted, crossing).await;
        let free = tokio::time::timeout(Duration::from_secs(5), async {
            let asking = db.begin().await.unwrap();
            pipeline_job::Entity::find_by_id(job.id)
                .lock_exclusive()
                .one(&asking)
                .await
                .unwrap()
                .unwrap();
            asking.rollback().await.unwrap();
        })
        .await;
        assert!(
            free.is_ok(),
            "{crossing}: the job is locked by a transaction that still waits for its run or pipeline"
        );
        assert!(end_run_in(&ending, run.id, "cancelled", "unassigned")
            .await
            .unwrap()
            .is_some());
        ending.commit().await.unwrap();
        assert!(
            !wanted.await.unwrap().unwrap(),
            "{crossing}: the job of a run that ended went out again"
        );
        ended_whole(crossing, run.id, attempt.id, job.id).await;
    }

    // The other way round: the hand-out is under way, and the end of the run
    // waits for it and takes back what it gave.
    let crossing = "ended while handed out";
    let (run, attempt, pipeline, job) = queue_run(crossing).await;
    let (stored, go_on) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let paused: Box<pipeline_ops::HandOutFn> = {
        let store = Arc::new(hand_out(token_of(pipeline).await));
        let (stored, go_on) = (stored.clone(), go_on.clone());
        Box::new(move |tx| {
            let (store, stored, go_on) = (store.clone(), stored.clone(), go_on.clone());
            Box::pin(async move {
                store(tx).await?;
                stored.notify_one();
                go_on.notified().await;
                Ok(())
            })
        })
    };
    let handing_out = {
        let (db, job, runner_id) = (db.clone(), job.clone(), runner.id);
        tokio::spawn(async move {
            pipeline_ops::assign_job_with_mask_snapshot(
                &db,
                &job,
                runner_id,
                "mask",
                Some(&*paused),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), stored.notified())
        .await
        .expect("the hand-out stored its token");
    let mut ending = {
        let (db, run_id) = (db.clone(), run.id);
        tokio::spawn(async move {
            let tx = db.begin().await.unwrap();
            let ended = end_run_in(&tx, run_id, "cancelled", "unassigned").await;
            tx.commit().await.unwrap();
            ended.map(|ended| ended.is_some())
        })
    };
    assert_probe_stays_blocked(&mut ending, crossing).await;
    go_on.notify_one();
    assert!(
        handing_out.await.unwrap().unwrap(),
        "the job was handed out"
    );
    assert!(ending.await.unwrap().unwrap(), "the run was ended");
    ended_whole(crossing, run.id, attempt.id, job.id).await;

    // Nobody is in the way: whoever hands the job back is told how its pipeline
    // ended, and only the first of them.
    let (run, _, pipeline, job) = queue_run("handed back alone").await;
    assert!(pipeline_ops::assign_job(&db, job.id, runner.id)
        .await
        .unwrap());
    let assigned = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
    let first = pipeline_ops::hand_back_unstarted_job(&db, &assigned)
        .await
        .unwrap();
    let pipeline_ops::HandBack::Ended(ended) = first else {
        panic!("an agent run's job was not ended: {first:?}");
    };
    assert!(ended.transition.pipeline_completed_now);
    let told = ended.transition.completed_pipeline.expect("its pipeline");
    assert_eq!((told.id, told.status.as_str()), (pipeline.id, "failed"));
    let again = pipeline_ops::hand_back_unstarted_job(&db, &assigned)
        .await
        .unwrap();
    assert!(
        matches!(again, pipeline_ops::HandBack::Left),
        "it ended twice: {again:?}"
    );
    // Whoever is told that the pipeline ended ends the run, and a bot has one run
    // at a time.
    assert!(end_run_in(&db, run.id, "failed", "its job was lost")
        .await
        .unwrap()
        .is_some());

    // A pipeline that somebody else ended was not ended by whoever finds a job of
    // it, and nothing is written about it.
    let (_, _, pipeline, job) = queue_run("over before its job").await;
    assert!(pipeline_ops::assign_job(&db, job.id, runner.id)
        .await
        .unwrap());
    rg_db::entities::pipeline::Entity::update_many()
        .col_expr(
            rg_db::entities::pipeline::Column::Status,
            sea_orm::sea_query::Expr::value("canceled"),
        )
        .filter(rg_db::entities::pipeline::Column::Id.eq(pipeline.id))
        .exec(&db)
        .await
        .unwrap();
    let assigned = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
    let left = pipeline_ops::hand_back_unstarted_job(&db, &assigned)
        .await
        .unwrap();
    assert!(
        matches!(left, pipeline_ops::HandBack::Left),
        "the end of somebody else's: {left:?}"
    );
    rg_db::entities::pipeline_job::Entity::update_many()
        .col_expr(
            rg_db::entities::pipeline_job::Column::Status,
            sea_orm::sea_query::Expr::value("running"),
        )
        .filter(rg_db::entities::pipeline_job::Column::Id.eq(job.id))
        .exec(&db)
        .await
        .unwrap();
    let running = pipeline_ops::get_job(&db, job.id).await.unwrap().unwrap();
    assert_eq!(running.log_length, assigned.log_length);
    assert!(pipeline_ops::fail_lost_job(&db, &running, "nobody answers")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        pipeline_ops::get_job(&db, job.id).await.unwrap(),
        Some(running)
    );

    a_runner_is_locked_after_its_jobs(&db, repo.id).await;
}

/// The other half of the order: the pipelines by id, the jobs by id, then the
/// runner. A heartbeat took the runner before its jobs, and taking the work of a
/// runner back took a second pipeline while it held the first one's job.
///
/// Whoever waits for a row holds none that comes after it, which a lock that
/// does not wait shows.
async fn a_runner_is_locked_after_its_jobs(db: &rg_db::DatabaseConnection, repo_id: i64) {
    use rg_db::entities::{pipeline, pipeline_job, runner};
    use rg_db::ops::{pipeline_ops, runner_ops};
    use sea_orm::sea_query::{LockBehavior, LockType};

    /// `row` can be locked right now.
    macro_rules! assert_free {
        ($entity:ident, $id:expr, $what:expr) => {{
            let asking = db.begin().await.unwrap();
            let locked = $entity::Entity::find_by_id($id)
                .lock_with_behavior(LockType::Update, LockBehavior::Nowait)
                .one(&asking)
                .await;
            asking.rollback().await.unwrap();
            assert!(matches!(locked, Ok(Some(_))), "{}: {locked:?}", $what);
        }};
    }
    /// Lock the row in a transaction of its own and keep it.
    macro_rules! hold {
        ($entity:ident, $id:expr) => {{
            let holding = db.begin().await.unwrap();
            $entity::Entity::find_by_id($id)
                .lock_exclusive()
                .one(&holding)
                .await
                .unwrap()
                .unwrap();
            holding
        }};
    }
    // Two jobs of a runner of their own, the first in the pipeline with the
    // higher id.
    let two_jobs = |name: String, first_trigger: &'static str| async move {
        let (runner, _) =
            runner_ops::register_runner(db, None, repo_id, &name, "[]", None, None, None)
                .await
                .unwrap();
        let mut stages = Vec::new();
        for trigger in ["agent_run", first_trigger] {
            let pipeline = pipeline_ops::create_pipeline(
                db,
                repo_id,
                "0000000000000000000000000000000000000000",
                "refs/heads/main",
                trigger,
                None,
            )
            .await
            .unwrap();
            stages.push(
                pipeline_ops::create_stage(db, pipeline.id, "work", 0)
                    .await
                    .unwrap(),
            );
        }
        let mut jobs = Vec::new();
        for stage in stages.iter().rev() {
            let job = pipeline_ops::create_job(
                db, stage.id, "work", "echo", None, None, None, None, None, None, false, None,
                None, None,
            )
            .await
            .unwrap();
            assert!(pipeline_ops::assign_job(db, job.id, runner.id)
                .await
                .unwrap());
            jobs.push(job.id);
        }
        // The jobs by id, and the pipeline of each.
        let pipelines = [stages[1].pipeline_id, stages[0].pipeline_id];
        (runner.id, [jobs[0], jobs[1]], pipelines)
    };
    let start = |job_id: i64| async move {
        let job = pipeline_ops::get_job(db, job_id).await.unwrap().unwrap();
        assert!(
            pipeline_ops::start_runner_job(db, &job, chrono::Utc::now().naive_utc())
                .await
                .unwrap()
        );
    };

    for says_what_it_holds in [true, false] {
        let crossing = format!("heartbeat, naming its jobs: {says_what_it_holds}");
        let name = format!("beats-{says_what_it_holds}");
        let (runner_id, jobs, _) = two_jobs(name, "push").await;
        for job_id in jobs {
            start(job_id).await;
        }
        // Without a list the heartbeat is about the job that was started last.
        let [waited_for, other] = if says_what_it_holds {
            jobs
        } else {
            [jobs[1], jobs[0]]
        };
        let holding = hold!(pipeline_job, waited_for);
        let mut beating = {
            let db = db.clone();
            tokio::spawn(async move {
                if says_what_it_holds {
                    let held = [(jobs[1], None), (jobs[0], None)];
                    runner_ops::update_heartbeat_of_held_jobs(&db, runner_id, &held).await
                } else {
                    runner_ops::update_heartbeat(&db, runner_id).await
                }
            })
        };
        assert_probe_stays_blocked(&mut beating, &crossing).await;
        assert_free!(runner, runner_id, format!("{crossing}: the runner"));
        assert_free!(pipeline_job, other, format!("{crossing}: the other job"));
        holding.rollback().await.unwrap();
        beating.await.unwrap().expect("the heartbeat landed");

        if !says_what_it_holds {
            // An earlier job is none of its business, so whoever ends that one
            // does not keep the runner from being heard of.
            let holding = hold!(pipeline_job, other);
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                runner_ops::update_heartbeat(db, runner_id),
            )
            .await
            .expect("the heartbeat waited for an earlier job")
            .expect("the heartbeat landed");
            holding.rollback().await.unwrap();
        }
    }

    for operation in ["stop", "deregister", "retire"] {
        for held in ["a pipeline", "a job"] {
            let crossing = format!("{operation} while {held} is held");
            // Agent runs both, or a job that goes back to the queue before one.
            let first_trigger = if held == "a pipeline" {
                "agent_run"
            } else {
                "push"
            };
            let name = format!("{operation}-{}", held.replace(' ', "-"));
            let (runner_id, jobs, pipelines) = two_jobs(name, first_trigger).await;
            start(jobs[1]).await;
            let holding = if held == "a pipeline" {
                hold!(pipeline, pipelines[1])
            } else {
                hold!(pipeline_job, jobs[0])
            };
            let mut taking_back = {
                let db = db.clone();
                tokio::spawn(async move {
                    match operation {
                        "stop" => runner_ops::stop_runner(&db, runner_id)
                            .await
                            .map(|ended| ended.is_some()),
                        "deregister" => runner_ops::deregister_runner(&db, None, runner_id)
                            .await
                            .map(|ended| ended.is_some()),
                        _ => retire_as_read(&db, runner_id)
                            .await
                            .map(|handed_back| handed_back.is_some()),
                    }
                })
            };
            assert_probe_stays_blocked(&mut taking_back, &crossing).await;
            assert_free!(runner, runner_id, format!("{crossing}: the runner"));
            assert_free!(pipeline_job, jobs[1], format!("{crossing}: the later job"));
            if held == "a pipeline" {
                assert_free!(
                    pipeline,
                    pipelines[0],
                    format!("{crossing}: the later pipeline")
                );
                assert_free!(pipeline_job, jobs[0], format!("{crossing}: the first job"));
            }
            holding.rollback().await.unwrap();
            assert!(taking_back.await.unwrap().unwrap(), "{crossing}");
            let first = pipeline_ops::get_job(db, jobs[0]).await.unwrap().unwrap();
            assert_eq!(
                first.status,
                if held == "a pipeline" {
                    "failed"
                } else {
                    "pending"
                },
                "{crossing}"
            );
            let agent = pipeline_ops::get_pipeline(db, pipelines[1])
                .await
                .unwrap()
                .unwrap();
            assert_eq!(agent.status, "failed", "{crossing}");
        }
    }
}

/// A free file lock says that the server which held it is gone, not that the
/// database is done with the last `COMMIT` it was sent. An ordinary read does
/// not wait for that on either server.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn recovery_waits_for_a_commit_under_way() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    commit_in_flight::a_rename_is_not_undone(&db).await;
    commit_in_flight::a_deletion_is_not_undone(&db).await;
    commit_in_flight::a_retirement_goes_on_from_the_outcome(&db).await;
    commit_in_flight::package_rows_wait_for_the_address(&db).await;
    commit_in_flight::images_wait_for_the_address(&db).await;
    commit_in_flight::a_publication_is_not_taken_back(&db).await;
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn a_merge_closes_its_issues() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    merge_closes_issues::a_merge_closes_its_issues(&db).await;
}

/// The repository, then the issue, then the pull request. Whoever deletes one of the
/// two has the repository by the time it comes for it, so whoever writes something that
/// names them must not hold one while it waits for the repository.
///
/// The repository is held here, and each writer in turn waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn the_repository_is_taken_before_its_issues_and_pull_requests() {
    use rg_core::review::service::{self as review, ReviewAction};
    use rg_db::entities::{attachment, issue, pull_request, repository};
    use rg_db::ops::{attachment_ops, issue_ops, pull_request_ops};
    use sea_orm::QuerySelect as _;
    use std::time::Duration;

    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    assert!(
        !url.starts_with("sqlite"),
        "SQLite has one writer and no order to keep"
    );
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple().to_string()[..10].to_string();
    let username = format!("orderowner{suffix}");
    let email = format!("{username}@example.invalid");
    let writer = rg_db::ops::user_ops::create_user(&db, &username, &email, "unused", "Order")
        .await
        .unwrap();
    let owner = writer.id;
    let repo = namespace_repo(owner, None, &format!("orderrepo{suffix}"));
    let repo = rg_db::ops::repo_ops::create(&db, repo).await.unwrap();

    let writers = [
        "queue a pull request",
        "ask for a review",
        "take back a request for a review",
        "review",
        "comment on the changes",
        "dismiss a review",
        "resolve a thread",
        "call off an auto-merge",
        "attach a file",
        "delete a pull request",
        "delete an issue",
    ];
    let mut out_of_order = Vec::new();
    for (number, what) in (1..).zip(writers) {
        let mut pull = portable_merge_queue_pr(&db, repo.id, owner, number).await;
        let now = chrono::Utc::now();
        let issue = issue::ActiveModel {
            repo_id: Set(repo.id),
            number: Set(number),
            title: Set("ordered".to_string()),
            state: Set("open".to_string()),
            author_id: Set(owner),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let issue = issue.insert(&db).await.unwrap().id;

        // What some of them need to be there.
        let comment = || {
            review::create_review_comment(
                &db,
                repo.id,
                number,
                None,
                owner,
                "README.md".to_string(),
                Some(1),
                None,
                None,
                None,
                "a remark".to_string(),
                None,
                None,
                None,
            )
        };
        let mut about = 0;
        match what {
            "take back a request for a review" => {
                let asked = review::request_review(&db, &pull, &writer, owner);
                asked.await.unwrap();
            }
            "dismiss a review" => {
                let (action, body) = (ReviewAction::RequestChanges, Some("no".to_string()));
                let given =
                    review::submit_review(&db, repo.id, number, owner, action, body, None).await;
                about = given.unwrap().id;
            }
            "resolve a thread" => about = comment().await.unwrap().id,
            "call off an auto-merge" => {
                let armed = pull_request::ActiveModel {
                    id: Set(pull.id),
                    auto_merge_enabled: Set(true),
                    auto_merge_strategy: Set(Some("merge".to_string())),
                    auto_merge_enabled_by_id: Set(Some(owner)),
                    auto_merge_enabled_at: Set(Some(now)),
                    ..Default::default()
                };
                armed.update(&db).await.unwrap();
                let stored = pull_request_ops::find_by_id(&db, pull.id).await;
                pull = stored.unwrap().expect("the pull request");
            }
            _ => {}
        }

        let holder = db.begin().await.unwrap();
        repository::Entity::find_by_id(repo.id)
            .lock_exclusive()
            .one(&holder)
            .await
            .unwrap();
        let mut writing = tokio::spawn({
            let (db, repo, pull) = (db.clone(), repo.clone(), pull.clone());
            let (writer, suffix) = (writer.clone(), suffix.clone());
            async move {
                match what {
                    "queue a pull request" => {
                        let strategy = rg_core::pull_request::service::MergeStrategy::Merge;
                        rg_core::pull_request::merge_queue::enqueue(
                            &db, &repo, &pull, owner, strategy, None,
                        )
                        .await
                        .unwrap();
                    }
                    "ask for a review" => {
                        let asked = review::request_review(&db, &pull, &writer, owner);
                        asked.await.unwrap();
                    }
                    "take back a request for a review" => {
                        let asked = review::withdraw_review_request(&db, &pull, &writer, owner);
                        assert!(asked.await.unwrap());
                    }
                    "review" => {
                        let (action, body) = (ReviewAction::RequestChanges, Some("no".to_string()));
                        review::submit_review(&db, repo.id, number, owner, action, body, None)
                            .await
                            .unwrap();
                    }
                    "comment on the changes" => {
                        review::create_review_comment(
                            &db,
                            repo.id,
                            number,
                            None,
                            owner,
                            "README.md".to_string(),
                            Some(1),
                            None,
                            None,
                            None,
                            "a remark".to_string(),
                            None,
                            None,
                            None,
                        )
                        .await
                        .unwrap();
                    }
                    "dismiss a review" => {
                        let why = "it was fixed".to_string();
                        review::dismiss_review(&db, about, owner, why)
                            .await
                            .unwrap();
                    }
                    "resolve a thread" => {
                        review::set_thread_resolved(&db, pull.id, about, owner, true)
                            .await
                            .unwrap();
                    }
                    "call off an auto-merge" => {
                        let changed = pull_request_ops::clear_auto_merge_attempt(&db, &pull);
                        assert!(changed.await.unwrap(), "it was armed");
                    }
                    "attach a file" => {
                        let file = attachment::ActiveModel {
                            uuid: Set(uuid::Uuid::new_v4().to_string()),
                            repo_id: Set(repo.id),
                            uploader_id: Set(Some(owner)),
                            issue_id: Set(Some(issue)),
                            filename: Set("notes.txt".to_string()),
                            blob_key: Set(format!("order/{suffix}")),
                            content_type: Set("text/plain".to_string()),
                            size: Set(5),
                            download_count: Set(0),
                            created_at: Set(now),
                            ..Default::default()
                        };
                        attachment_ops::create(&db, file).await.unwrap();
                    }
                    "delete a pull request" => {
                        let by = Some(owner);
                        pull_request_ops::delete_with_dependents(&db, by, repo.id, pull.id)
                            .await
                            .unwrap();
                    }
                    _ => {
                        issue_ops::delete_with_attachments(&db, Some(owner), repo.id, issue)
                            .await
                            .unwrap()
                            .expect("the issue was there");
                    }
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_probe_stays_blocked(&mut writing, &format!("to {what}")).await;

        let looking = db.begin().await.unwrap();
        let free = tokio::time::timeout(Duration::from_secs(5), async {
            issue::Entity::find_by_id(issue)
                .lock_exclusive()
                .one(&looking)
                .await
                .unwrap()
                .expect("the issue");
            pull_request::Entity::find_by_id(pull.id)
                .lock_exclusive()
                .one(&looking)
                .await
                .unwrap()
                .expect("the pull request");
        })
        .await;
        // The look may still be waiting for the writer, and the writer waits for this.
        holder.rollback().await.unwrap();
        looking.rollback().await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), writing)
            .await
            .expect("it ends")
            .unwrap();
        if free.is_err() {
            out_of_order.push(what);
        }
    }
    assert!(
        out_of_order.is_empty(),
        "these hold an issue or a pull request while they wait for the repository: \
         {out_of_order:?}"
    );
}

/// The same for real, where the order shows: MySQL locks what a new row names. A review
/// is under way when its pull request is deleted, and the two do not end up waiting for
/// each other, which the database would end with error 1213.
///
/// A trigger holds the review up before its entry in the timeline, so that the deletion
/// has begun by then.
///
/// Another test can make the database end one of the two as well, and one that reviews
/// something itself writes the same words into the log. That happens now and then, while
/// two that lock in different orders meet every time: one round without it is enough.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn a_review_and_the_deletion_of_its_pull_request_do_not_deadlock() {
    use rg_core::review::service::{submit_review, ReviewAction};
    use rg_db::ops::pull_request_ops::{delete_with_dependents, PrDeletion};
    use std::time::Duration;

    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .unwrap();
    if db.get_database_backend() != sea_orm::DatabaseBackend::MySql {
        return; // Nobody else locks the repository for a row that names it like that.
    }
    rg_db::run_migrations(&db).await.unwrap();
    let suffix = uuid::Uuid::new_v4().simple().to_string()[..10].to_string();
    // Two people, or the one would wait for the other's account and never get that far.
    let mut people = Vec::new();
    for name in ["deadowner", "deadreader"] {
        let username = format!("{name}{suffix}");
        let email = format!("{username}@example.invalid");
        let made = rg_db::ops::user_ops::create_user(&db, &username, &email, "unused", name);
        people.push(made.await.unwrap().id);
    }
    let (owner, reviewer) = (people[0], people[1]);
    let repo = namespace_repo(owner, None, &format!("deadrepo{suffix}"));
    let repo = rg_db::ops::repo_ops::create(&db, repo).await.unwrap().id;
    db.execute_unprepared(&format!(
        "CREATE TRIGGER slow_{suffix} BEFORE INSERT ON pr_events FOR EACH ROW \
         BEGIN DECLARE waited INT; \
         IF NEW.repo_id = {repo} THEN SET waited = SLEEP(3); END IF; END"
    ))
    .await
    .unwrap();

    // A transaction that the database ended is run again and leaves nothing but this.
    let retried = Retried::default();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("rg_db::contention=debug")
        .with_writer(retried.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("nobody else listens");

    let mut run_again = Vec::new();
    for round in 1..=3 {
        let pull = portable_merge_queue_pr(&db, repo, owner, round).await.id;
        retried.0.lock().unwrap().clear();
        let reviewing = tokio::spawn({
            let db = db.clone();
            async move {
                let (action, body) = (ReviewAction::RequestChanges, Some("no".to_string()));
                submit_review(&db, repo, round, reviewer, action, body, None).await
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!reviewing.is_finished(), "the review was not held up");
        let deleted = delete_with_dependents(&db, Some(owner), repo, pull).await;
        let reviewed = reviewing.await.unwrap();
        let deleted = deleted.unwrap_or_else(|error| panic!("the deletion: {error:#}"));
        assert!(matches!(deleted, PrDeletion::Deleted { .. }), "{deleted:?}");
        let log = String::from_utf8(retried.0.lock().unwrap().clone()).unwrap();
        let again = log.lines().find(|line| {
            line.contains("went through once the contending writer had committed")
                && ["submit a review", "delete pull request"]
                    .iter()
                    .any(|what| line.contains(what))
        });
        match (reviewed, again) {
            // Ended by the database, and then there was no pull request any more.
            (Err(error), _)
                if error
                    .downcast_ref::<rg_core::error::NotFound>()
                    .is_some_and(|missing| missing.resource == "pull request") =>
            {
                run_again.push(format!("{error:#}"));
            }
            (Err(error), _) => panic!("the review: {error:#}"),
            (Ok(_), Some(line)) => run_again.push(line.to_string()),
            (Ok(_), None) => break,
        }
    }
    db.execute_unprepared(&format!("DROP TRIGGER slow_{suffix}"))
        .await
        .unwrap();

    assert!(
        run_again.len() < 3,
        "one of the two had to be run again each time: {run_again:?}"
    );
}

/// The log of a process.
#[derive(Clone, Default)]
struct Retried(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Retried {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(line);
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for Retried {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn old_job_logs_are_deleted() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    old_job_logs::old_job_logs_are_deleted(&db).await;
}

/// card_8bd15249545e: one query, one answer, whichever database is underneath.
///
/// Words are joined by AND in any order, quotes ask for a phrase, and the case
/// of a letter means nothing in any alphabet. SQLite read the whole query as a
/// phrase, MySQL joined the words by OR and could not find `is` at all, and
/// `иван` did not find `Иван` among pull requests and users on SQLite.
async fn exercise_search_semantics(db: &DatabaseConnection) {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let owner_name = format!("search{suffix}");
    let owner = rg_db::ops::user_ops::create_user(
        db,
        &owner_name,
        &format!("{owner_name}@example.invalid"),
        "unused",
        &format!("Иван Петров{suffix}"),
    )
    .await
    .expect("create search owner");
    let repo_name = format!("searchrepo{suffix}");
    let repo = rg_db::ops::repo_ops::create(db, namespace_repo(owner.id, None, &repo_name))
        .await
        .expect("create search repository");
    for (title, body) in [
        ("Crash on login page", "It goes wrong after the password."),
        ("Login form is fine", "No crash here, жалоб на вход нет."),
        (
            "Иван не может войти",
            "See snake_case in the login-page helper.",
        ),
    ] {
        rg_core::issue::service::create_issue(
            db,
            repo.id,
            owner.id,
            title.to_string(),
            Some(body.to_string()),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("create issue");
    }
    let pull = portable_merge_queue_pr(db, repo.id, owner.id, 9).await;
    rg_db::entities::pull_request::ActiveModel {
        id: Set(pull.id),
        title: Set("Исправить Вход в форму".to_string()),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("title the pull request");
    let owner_id = owner.id;

    let found = |search_type: &'static str, query: String| async move {
        let (results, total) =
            rg_core::search::service::search(db, &query, search_type, Some(owner_id), 1, 50)
                .await
                .unwrap_or_else(|error| panic!("{search_type} {query:?}: {error:#}"));
        assert_eq!(total, results.len() as i64, "{search_type} {query:?}");
        let mut numbers: Vec<i64> = results.iter().filter_map(|result| result.number).collect();
        numbers.sort_unstable();
        (numbers, results.len())
    };
    let here = format!("repo:{owner_name}/{repo_name}");
    let mut wrong = Vec::new();
    for (query, expected) in [
        ("login crash", vec![1, 2]),
        ("LOGIN Crash", vec![1, 2]),
        ("absent login", vec![]),
        ("\"login page\"", vec![1, 3]),
        ("\"page login\"", vec![]),
        ("\"login page\" crash", vec![1]),
        ("login-page", vec![1, 3]),
        ("snake_case", vec![3]),
        ("иван", vec![3]),
        ("ВОЙТИ иВАН", vec![3]),
        // Too short, or too common, for MySQL to keep in its index.
        ("is login", vec![2]),
        ("не", vec![3]),
        ("\"login form is\"", vec![2]),
        // A word with no letter in it says nothing about the text.
        ("login ++", vec![1, 2, 3]),
        ("++", vec![]),
    ] {
        let (numbers, _) = found("issues", format!("{query} {here}")).await;
        if numbers != expected {
            wrong.push(format!("issues {query:?}: {numbers:?}, not {expected:?}"));
        }
    }
    for (query, expected) in [
        ("вход исправить", vec![9]),
        ("\"ИСПРАВИТЬ вход\"", vec![9]),
        ("\"вход исправить\"", vec![]),
        ("вход absent", vec![]),
        ("[и]", vec![]),
        ("*", vec![]),
    ] {
        let (numbers, _) = found("pulls", format!("{query} {here}")).await;
        if numbers != expected {
            wrong.push(format!("pulls {query:?}: {numbers:?}, not {expected:?}"));
        }
    }
    for (query, expected) in [
        (format!("иван ПЕТРОВ{suffix}"), 1),
        (format!("{} петров{suffix}", owner_name.to_uppercase()), 1),
        // A name nobody has. Not «пётр»: MySQL reads `ё` as `е` and finds that
        // in «Петров».
        (format!("павел петров{suffix}"), 0),
    ] {
        let (_, count) = found("users", query.clone()).await;
        if count != expected {
            wrong.push(format!("users {query:?}: {count}, not {expected}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // A file of code is found with the line to open and with its beginning, or
    // the words around the hit, and never as a whole.
    let backend = db.get_database_backend();
    let code = format!(
        "// first\nfn needle{suffix}() {{}}\n{}",
        "x".repeat(100_000)
    );
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        rg_db::prepare_sql(
            backend,
            "INSERT INTO code_fts(repo_id, file_path, file_name, content, language) \
             VALUES (?, 'src/needle.rs', 'needle.rs', ?, 'Rust')",
        ),
        [repo.id.into(), code.into()],
    ))
    .await
    .expect("index a file");
    for (query, line) in [
        (format!("needle{suffix} {here}"), Some(2)),
        (here.clone(), None),
    ] {
        let (results, total) =
            rg_core::search::service::search(db, &query, "code", Some(owner_id), 1, 50)
                .await
                .unwrap_or_else(|error| panic!("code {query:?}: {error:#}"));
        assert_eq!((total, results.len()), (1, 1), "code {query:?}");
        assert_eq!(results[0].file_path.as_deref(), Some("src/needle.rs"));
        assert_eq!(results[0].line, line, "code {query:?}");
        let excerpt = results[0].excerpt.as_deref().unwrap_or_default();
        assert!(
            excerpt.contains("first") && excerpt.len() <= 4_000,
            "code {query:?}: {} bytes",
            excerpt.len()
        );
    }

    let endless = (0..200).map(|n| format!("w{n} ")).collect::<String>();
    for search_type in ["issues", "users", "all"] {
        let error = rg_core::search::service::search(db, &endless, search_type, None, 1, 20)
            .await
            .expect_err("two hundred words are not a search");
        assert!(
            error
                .downcast_ref::<rg_core::error::InvalidRequest>()
                .is_some(),
            "{search_type}: {error:#}"
        );
    }
}

#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn search_reads_a_query_the_same_on_a_server_database() {
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    exercise_search_semantics(&db).await;
}

#[tokio::test]
async fn search_reads_a_query_the_same_on_sqlite() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("search.db").display()
    );
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to SQLite");
    rg_db::run_migrations(&db).await.expect("run migrations");
    exercise_search_semantics(&db).await;
}

/// card_6bb25e072b49: a job that waits for a person is released only while the
/// pipeline stands at its stage, and that is decided under the pipeline's lock.
/// Each backend has its own lock, and MySQL answers a plain read from a
/// snapshot taken before it.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
async fn a_gate_opens_only_where_the_pipeline_stands() {
    use rg_db::ops::pipeline_ops;

    const AT_ONCE: usize = 4;
    let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = rg_db::connect_with_pool(
        &database_url,
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        AT_ONCE as u32,
    )
    .await
    .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &format!("gateowner{suffix}"),
        &format!("gateowner{suffix}@example.invalid"),
        "unused",
        "Gate Owner",
    )
    .await
    .expect("create the owner");
    let repo = rg_db::ops::repo_ops::create(
        &db,
        namespace_repo(owner.id, None, &format!("gaterepo{suffix}")),
    )
    .await
    .expect("create the repository");

    // Two stages of `jobs` jobs, all of which wait for a person.
    let gated = |gate: &'static str, jobs: usize| {
        let (db, repo_id) = (db.clone(), repo.id);
        async move {
            let pipeline_id =
                pipeline_ops::create_pipeline(&db, repo_id, &"4".repeat(40), "main", "push", None)
                    .await
                    .expect("create a gated pipeline")
                    .id;
            let mut stages = Vec::new();
            for order in 0..2 {
                let stage_id = pipeline_ops::create_stage(&db, pipeline_id, "gated", order)
                    .await
                    .expect("create a gated stage")
                    .id;
                let mut of_stage = Vec::new();
                for _ in 0..jobs {
                    let job_id = pipeline_ops::create_job(
                        &db,
                        stage_id,
                        "gated",
                        "true",
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        false,
                        None,
                        (gate == "manual").then_some("manual"),
                        None,
                    )
                    .await
                    .expect("create a gated job")
                    .id;
                    pipeline_ops::update_job_result(&db, job_id, gate, None, None, None, None)
                        .await
                        .expect("park a gated job");
                    of_stage.push(job_id);
                }
                stages.push((stage_id, of_stage));
            }
            assert!(
                pipeline_ops::pause_initial_stage_at_manual(&db, pipeline_id, stages[0].0)
                    .await
                    .expect("pause at the first stage")
            );
            (pipeline_id, stages)
        }
    };
    let release = |gate: &'static str, pipeline_id: i64, stage_id: i64, job_id: i64| {
        let db = db.clone();
        async move {
            if gate == "manual" {
                pipeline_ops::play_manual_job_and_resume_pipeline_chain(
                    &db,
                    pipeline_id,
                    stage_id,
                    job_id,
                )
                .await
                .expect("play a gated job")
            } else {
                pipeline_ops::release_approved_job_and_resume_approval_chain(
                    &db,
                    pipeline_id,
                    stage_id,
                    job_id,
                )
                .await
                .expect("release an approved job")
                .released
            }
        }
    };
    let status = |job_id: i64| {
        let db = db.clone();
        async move {
            pipeline_ops::get_job(&db, job_id)
                .await
                .expect("read a gated job")
                .expect("the gated job exists")
                .status
        }
    };

    for gate in ["manual", "waiting_approval"] {
        let (pipeline_id, stages) = gated(gate, 1).await;
        let (second_stage, second_job) = (stages[1].0, stages[1].1[0]);
        assert!(
            !release(gate, pipeline_id, second_stage, second_job).await,
            "{gate}: a stage nobody has reached was released"
        );
        assert_eq!(status(second_job).await, gate);
        assert!(release(gate, pipeline_id, stages[0].0, stages[0].1[0]).await);
        assert!(
            !release(gate, pipeline_id, second_stage, second_job).await,
            "{gate}: the stage ahead has not run"
        );
        assert_eq!(status(second_job).await, gate);
    }

    // W14I-R1: v0.4.6 gave every stage of gates its status at once, ahead of the
    // stages before it. Such a pipeline goes on, one gate after another, and is
    // parked again at a stage that has the status already.
    let (pipeline_id, stages) = gated("manual", 1).await;
    let (first, second) = (&stages[0], &stages[1]);
    pipeline_ops::update_stage_status(&db, second.0, "manual", None, None)
        .await
        .expect("park the second stage early");
    pipeline_ops::update_pipeline_status(&db, pipeline_id, "waiting_approval", None, None)
        .await
        .expect("park the pipeline at a gate further on");
    assert!(!release("manual", pipeline_id, second.0, second.1[0]).await);
    assert!(release("manual", pipeline_id, first.0, first.1[0]).await);
    let (runner, _) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo.id,
        &format!("gaterunner{suffix}"),
        "[]",
        None,
        None,
        None,
    )
    .await
    .expect("register a runner");
    assert!(pipeline_ops::assign_job(&db, first.1[0], runner.id)
        .await
        .expect("assign the first job"));
    let assigned = pipeline_ops::get_job(&db, first.1[0])
        .await
        .expect("read the first job")
        .expect("the first job exists");
    let now = chrono::Utc::now().naive_utc();
    assert!(pipeline_ops::start_runner_job(&db, &assigned, now)
        .await
        .expect("start the first job"));
    pipeline_ops::finish_runner_job(
        &db,
        runner.id,
        &assigned,
        "success",
        Some(0),
        None,
        Some(now),
    )
    .await
    .expect("finish the first job");
    assert_eq!(
        pipeline_ops::get_pipeline(&db, pipeline_id)
            .await
            .expect("read the parked pipeline")
            .expect("the parked pipeline exists")
            .status,
        "manual",
        "nobody is asked about the second stage"
    );
    // One that an earlier version sent on past the gate does not say it waits.
    pipeline_ops::update_pipeline_status(&db, pipeline_id, "pending", None, None)
        .await
        .expect("send the pipeline on past its gate");
    assert!(release("manual", pipeline_id, second.0, second.1[0]).await);

    // At once, over connections of their own. A play leaves the stage to the
    // runner, so one goes through; an approval waits for no other job of its stage,
    // so all do.
    for (gate, through) in [("manual", 1), ("waiting_approval", AT_ONCE)] {
        for _ in 0..5 {
            let (pipeline_id, stages) = gated(gate, AT_ONCE).await;
            let (stage_id, jobs) = &stages[0];
            let released = futures::future::join_all(
                jobs.iter()
                    .map(|job_id| tokio::spawn(release(gate, pipeline_id, *stage_id, *job_id))),
            )
            .await
            .into_iter()
            .filter(|released| *released.as_ref().expect("a release panicked"))
            .count();
            assert_eq!(released, through, "{gate}");
            let pipeline = pipeline_ops::get_pipeline(&db, pipeline_id)
                .await
                .expect("read the gated pipeline")
                .expect("the gated pipeline exists");
            assert_eq!(pipeline.status, "pending", "{gate}");
        }
    }
}

/// card_ea30e1eef818: on PostgreSQL, MySQL and MariaDB, concurrent issue
/// creation from an agent run never exceeds `max_issues_per_run`, obeys the
/// global lock order against profile saves and run cancellation with zero
/// deadlocks, and refuses creates once cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL (PostgreSQL, MySQL, or MariaDB)"]
async fn agent_run_create_issue_limit_and_cancel_are_atomic_across_backends() {
    use rg_core::agent::profile;
    use rg_core::auth::credential_context::{self, CredentialContext};
    use sea_orm::{
        ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, QueryFilter as _, Set,
    };

    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL").expect("disposable database URL");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 8)
        .await
        .expect("connect server db");
    rg_db::run_migrations(&db).await.expect("run migrations");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = &suffix[..10];
    let dir = tempfile::tempdir().expect("tempdir");

    let owner = rg_db::ops::user_ops::create_user(
        &db,
        &format!("issowner{suffix}"),
        &format!("issowner{suffix}@example.com"),
        "unused",
        "Issue Create Owner",
    )
    .await
    .expect("create owner");
    let repo = rg_core::repo::service::create_repo(
        &db,
        owner.id,
        &format!("issrepo{suffix}"),
        None,
        true,
        dir.path(),
        None,
    )
    .await
    .expect("create repo");
    let bot = rg_core::user::bots::create_bot(
        &db,
        rg_core::user::service::LdapDirectories {
            encryption_key: "multi-backend-create-issue-key",
            transport_policy: &Default::default(),
        },
        owner.id,
        &format!("issbot{suffix}"),
        None,
    )
    .await
    .expect("create bot");
    rg_core::collaborator::service::add_collaborator(
        &db,
        repo.id,
        bot.id,
        "write".to_string(),
        Some(owner.id),
    )
    .await
    .expect("grant bot write");

    let key = rg_core::auth::encryption::derive_key("multi-backend-create-issue-key");
    let save_profile = |can_create: bool, limit: i64| {
        let db = db.clone();
        let bot = bot.clone();
        let repo_id = repo.id;
        async move {
            profile::save(
                &db,
                &key,
                &bot,
                profile::ProfileUpdate {
                    enabled: true,
                    preset: "custom".into(),
                    image: Some("ghcr.io/acme/agent:1".into()),
                    command: Some("run-agent".into()),
                    runner_tags: None,
                    model_key: profile::ModelKey::Keep,
                    timeout_secs: Some(600),
                    max_runs_per_day: None,
                    max_iterations: None,
                    can_create_issues: can_create,
                    max_issues_per_run: Some(limit),
                    egress_allow: Vec::new(),
                    repository_ids: vec![repo_id],
                },
            )
            .await
            .expect("save profile");
        }
    };
    save_profile(true, 2).await;

    let run = rg_db::entities::agent_run::ActiveModel {
        bot_id: Set(bot.id),
        repository_id: Set(repo.id),
        iteration: Set(1),
        triggered_by: Set(owner.id),
        trigger_key: Set(format!("multi-backend-create-issue-{suffix}")),
        status: Set("running".into()),
        active: Set(Some(true)),
        write_ref_prefix: Set(Some(format!("refs/heads/agent/{}/", bot.username))),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("insert run");
    let attempt = rg_db::entities::agent_run_attempt::ActiveModel {
        run_id: Set(run.id),
        attempt: Set(1),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("insert attempt");

    let cred = CredentialContext {
        user_id: bot.id,
        token_id: None,
        mcp_tool: Some("create_issue".into()),
        deny_protected_writes: true,
        write_ref_prefix: Some(format!("refs/heads/agent/{}/", bot.username)),
        agent_run_attempt_id: Some(attempt.id),
    };

    // 1. Six concurrent creates racing for max_issues_per_run = 2.
    let results = futures::future::join_all((0..6).map(|i| {
        let db = db.clone();
        let cred = cred.clone();
        let repo_id = repo.id;
        let bot_id = bot.id;
        tokio::spawn(async move {
            credential_context::scope(
                cred,
                rg_core::issue::service::create_issue(
                    &db,
                    repo_id,
                    bot_id,
                    format!("Race issue {i}"),
                    None,
                    None,
                    None,
                    None,
                    None,
                ),
            )
            .await
        })
    }))
    .await;

    let mut ok_count = 0usize;
    let mut forbidden_count = 0usize;
    for res in results {
        match res.expect("task panicked") {
            Ok(_) => ok_count += 1,
            Err(err) if err.downcast_ref::<rg_core::error::Forbidden>().is_some() => {
                forbidden_count += 1;
            }
            Err(err) => panic!("unexpected error in concurrent create race: {err:#}"),
        }
    }
    assert_eq!(ok_count, 2, "exactly 2 issues must be created");
    assert_eq!(forbidden_count, 4, "4 over-limit creates must be Forbidden");

    let created_rows = rg_db::ops::agent_run_created_issue_ops::by_runs(&db, &[run.id])
        .await
        .expect("read created rows");
    assert_eq!(created_rows.len(), 2);
    let stored_issues = rg_db::entities::issue::Entity::find()
        .filter(rg_db::entities::issue::Column::RepoId.eq(repo.id))
        .all(&db)
        .await
        .expect("read stored issues");
    assert_eq!(stored_issues.len(), 2);

    // 2. Raise limit to 10, then race concurrent creates against run cancellation:
    // zero deadlocks, and once ended no further create can succeed.
    save_profile(true, 10).await;
    let cancel_fut = {
        let db = db.clone();
        let run_id = run.id;
        let owner_id = owner.id;
        tokio::spawn(async move {
            rg_core::agent::run::cancel(&db, run_id, owner_id, true)
                .await
                .expect("cancel run")
        })
    };
    let race_creates = (0..4).map(|i| {
        let db = db.clone();
        let cred = cred.clone();
        let repo_id = repo.id;
        let bot_id = bot.id;
        tokio::spawn(async move {
            credential_context::scope(
                cred,
                rg_core::issue::service::create_issue(
                    &db,
                    repo_id,
                    bot_id,
                    format!("Cancel race {i}"),
                    None,
                    None,
                    None,
                    None,
                    None,
                ),
            )
            .await
        })
    });
    let (cancel_res, create_results) =
        tokio::join!(cancel_fut, futures::future::join_all(race_creates));
    cancel_res.expect("cancel task panicked");
    for res in create_results {
        match res.expect("create task panicked") {
            Ok(_) => {}
            Err(err) if err.downcast_ref::<rg_core::error::Conflict>().is_some() => {}
            Err(err) => panic!("unexpected error in cancel race: {err:#}"),
        }
    }

    // After cancel has committed, any create MUST fail with Conflict (409).
    let after_cancel = credential_context::scope(
        cred,
        rg_core::issue::service::create_issue(
            &db,
            repo.id,
            bot.id,
            "After cancel".into(),
            None,
            None,
            None,
            None,
            None,
        ),
    )
    .await
    .expect_err("create after cancel must be refused");
    assert!(
        after_cancel
            .downcast_ref::<rg_core::error::Conflict>()
            .is_some(),
        "expected Conflict after cancel, got {after_cancel:#}"
    );
}
