//! Organizations, then accounts, then the repository: every transaction takes
//! them in that order, a repository transfer included (W3D-RR1).
//!
//! The order only exists on a server, where rows are locked one by one, so the
//! test of it is `#[ignore]`d and runs in the PostgreSQL and MySQL smoke jobs.
//! What the locks are for — deciding on the rows as they are and not as the
//! caller read them — is checked on every backend.

use std::time::Duration;

use rg_db::entities::{
    attachment, ci_environment, deploy_key, issue, issue_comment, notification,
    notification_delivery, organization, protected_branch, protected_tag, repo_collaborator,
    repository, user,
};
use rg_db::ops::administration_ops::Asker;
use rg_db::ops::org_ops::{self, RemoveOrgMemberOutcome};
use rg_db::ops::repo_ops::{self, MovedKeyPrefix, TransferLeaseBid, TransferOwnerOutcome};
use rg_db::ops::user_ops;
use rg_db::ops::{attachment_ops, issue_ops, notification_ops};
use rg_db::sea_orm::sea_query::Expr;
use rg_db::sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, NotSet, PaginatorTrait, QueryFilter, QuerySelect, Set, Statement,
    TransactionTrait,
};

/// Long enough for a statement that is not waiting to have finished.
const SETTLED: Duration = Duration::from_millis(700);
/// How long a statement nobody blocks may take on a busy machine.
const PROMPT: Duration = Duration::from_secs(5);

/// A throwaway SQLite database file, removed with its WAL siblings on drop.
struct TempDb {
    path: std::path::PathBuf,
}

impl Drop for TempDb {
    #[allow(
        clippy::let_underscore_must_use,
        reason = "cleanup must not mask the assertion that failed the test"
    )]
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

async fn setup() -> (DatabaseConnection, Option<TempDb>, String) {
    let (url, temp) = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => (url, None),
        _ => {
            let temp = TempDb {
                path: std::env::temp_dir().join(format!(
                    "plombir-git-namespace-lock-order-{}.db",
                    uuid::Uuid::new_v4().simple()
                )),
            };
            (
                format!("sqlite://{}?mode=rwc", temp.path.display()),
                Some(temp),
            )
        }
    };
    // One connection for each side of a race, one for what holds it and one to
    // look from outside.
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 5)
        .await
        .expect("connect to throwaway database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    let suffix = uuid::Uuid::new_v4().simple().to_string()[..10].to_string();
    (db, temp, suffix)
}

async fn account(db: &DatabaseConnection, name: &str) -> i64 {
    user_ops::create_user(db, name, &format!("{name}@example.invalid"), "", name)
        .await
        .expect("create account")
        .id
}

async fn repo(db: &DatabaseConnection, owner_id: i64, org_id: Option<i64>, name: &str) -> i64 {
    let now = chrono::Utc::now();
    repo_ops::create(
        db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(owner_id),
            name: Set(name.to_string()),
            description: Set(None),
            is_private: Set(true),
            default_branch: Set("main".to_string()),
            fork_id: Set(None),
            stars_count: Set(0),
            forks_count: Set(0),
            org_id: Set(org_id),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            origin_repo_id: Set(None),
        },
    )
    .await
    .expect("create repository")
    .id
}

/// An organization with two owners and a member, one repository of its own and
/// an account outside it.
struct Fixture {
    /// An owner, and the account with the lowest id.
    older: i64,
    /// The owner the organization and its repository name.
    recorded: i64,
    member: i64,
    outsider: i64,
    org: i64,
    repo: i64,
    name: String,
}

impl Fixture {
    async fn create(db: &DatabaseConnection, prefix: &str, suffix: &str) -> Self {
        let older = account(db, &format!("{prefix}a{suffix}")).await;
        let recorded = account(db, &format!("{prefix}b{suffix}")).await;
        let member = account(db, &format!("{prefix}c{suffix}")).await;
        let outsider = account(db, &format!("{prefix}d{suffix}")).await;
        let name = format!("{prefix}org{suffix}");
        let org = org_ops::create_org(db, &name, None, None, recorded, "public")
            .await
            .expect("create organization")
            .id;
        for (id, role) in [(older, "owner"), (member, "member")] {
            org_ops::add_org_member(db, org, id, role).await.unwrap();
        }
        let repo = repo(db, recorded, Some(org), &name).await;
        Self {
            older,
            recorded,
            member,
            outsider,
            org,
            repo,
            name,
        }
    }
}

/// The two transactions of a transfer that lock the namespaces it moves
/// between.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// Before the first byte moves.
    Lease,
    /// After the last one.
    Ownership,
}

/// A transfer of one repository, as its caller read the two ends of it.
#[derive(Clone)]
struct Transfer {
    repo: i64,
    source_owner: i64,
    source_org: Option<i64>,
    owner: i64,
    org: Option<i64>,
    name: String,
    /// Who asks; `None` is the server itself.
    by: Option<i64>,
}

impl Transfer {
    /// Out of the organization of `fixture`, to the account outside it.
    fn out_of(fixture: &Fixture) -> Self {
        Self {
            repo: fixture.repo,
            source_owner: fixture.recorded,
            source_org: Some(fixture.org),
            owner: fixture.outsider,
            org: None,
            name: fixture.name.clone(),
            by: Some(fixture.recorded),
        }
    }

    async fn bid(&self, db: &DatabaseConnection) -> anyhow::Result<TransferLeaseBid> {
        repo_ops::bid_for_transfer_lease(
            db,
            self.repo,
            self.source_owner,
            self.source_org,
            "source",
            "destination",
            &format!("token-{}", self.name),
            chrono::Utc::now() - repo_ops::TRANSFER_LEASE_STALE_AFTER,
        )
        .await
    }

    async fn commit(&self, db: &DatabaseConnection) -> anyhow::Result<TransferOwnerOutcome> {
        repo_ops::transfer_owner(
            db,
            self.repo,
            self.owner,
            self.org,
            self.source_owner,
            self.source_org,
            "source",
            "destination",
            &self.name,
            &self.name,
            MovedKeyPrefix {
                source: "packages/source/",
                destination: "packages/destination/",
            },
            MovedKeyPrefix {
                source: "oci/source/",
                destination: "oci/destination/",
            },
            &repo_ops::SettingsUpdate {
                by: self.by.map(Asker::Owner),
                ..Default::default()
            },
            None,
            None,
        )
        .await
    }

    /// [`Self::commit`] as the server calls it: begun again when the database ends
    /// it in favour of another transaction, of whichever test that may be.
    async fn commit_as_served(
        &self,
        db: &DatabaseConnection,
    ) -> anyhow::Result<TransferOwnerOutcome> {
        rg_db::contention::retry_transaction("transfer a repository", || self.commit(db)).await
    }

    /// Whether `step` was admitted.
    async fn run(&self, db: &DatabaseConnection, step: Step) -> anyhow::Result<bool> {
        Ok(match step {
            Step::Lease => self.bid(db).await? == TransferLeaseBid::Granted,
            Step::Ownership => {
                matches!(self.commit(db).await?, TransferOwnerOutcome::Transferred(_))
            }
        })
    }
}

/// Whether nobody holds the row of account `id`.
async fn account_is_free(db: &DatabaseConnection, id: i64) -> bool {
    let touch = user::Entity::update_many()
        .col_expr(
            user::Column::SessionVersion,
            Expr::col(user::Column::SessionVersion).into(),
        )
        .filter(user::Column::Id.eq(id))
        .exec(db);
    match tokio::time::timeout(PROMPT, touch).await {
        Ok(touched) => {
            touched.expect("touch the account");
            true
        }
        Err(_) => false,
    }
}

/// W3D-RR1. A member leaves while a repository of the organization is
/// transferred, with either of them ahead.
///
/// The transfer took the accounts first, so it held one while it waited for
/// the organization, and the removal, holding the organization, went on to
/// wait for that account.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn a_member_leaving_and_a_transfer_wait_for_each_other_on_a_server() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    assert!(
        !url.starts_with("sqlite"),
        "SQLite has one writer and no order to keep"
    );
    let (db, _temp, suffix) = setup().await;

    for (step, removal_first, transfer_first) in
        [(Step::Lease, "nla", "nlb"), (Step::Ownership, "nlc", "nld")]
    {
        // The removal first. It is held between the organization, which it has,
        // and the recorded owner, which it wants next: it takes the accounts
        // that stay by id, and the lower one is taken.
        let fixture = Fixture::create(&db, removal_first, &suffix).await;
        let holder = db.begin().await.unwrap();
        user::Entity::find_by_id(fixture.older)
            .lock_exclusive()
            .one(&holder)
            .await
            .unwrap();
        let (leaving_db, org, member) = (db.clone(), fixture.org, fixture.member);
        let leaving = tokio::spawn(async move {
            org_ops::remove_org_member(&leaving_db, org, member, member).await
        });
        tokio::time::sleep(SETTLED).await;
        assert!(!leaving.is_finished(), "baseline: the removal is held");
        let (moving_db, transfer) = (db.clone(), Transfer::out_of(&fixture));
        let moving = tokio::spawn(async move { transfer.run(&moving_db, step).await });
        tokio::time::sleep(SETTLED).await;
        assert!(
            !moving.is_finished(),
            "{step:?}: a transfer did not wait for the organization"
        );
        for held in [fixture.recorded, fixture.outsider] {
            assert!(
                account_is_free(&db, held).await,
                "{step:?}: a transfer waiting for an organization already holds an account"
            );
        }
        holder.rollback().await.unwrap();
        assert_eq!(
            leaving.await.unwrap().unwrap(),
            RemoveOrgMemberOutcome::Removed
        );
        assert!(
            moving.await.unwrap().expect("the transfer after a removal"),
            "{step:?}: a member leaving refused a transfer"
        );

        // The transfer first, held at the repository with everything before it
        // taken.
        let fixture = Fixture::create(&db, transfer_first, &suffix).await;
        let holder = db.begin().await.unwrap();
        repository::Entity::find_by_id(fixture.repo)
            .lock_exclusive()
            .one(&holder)
            .await
            .unwrap();
        let (moving_db, transfer) = (db.clone(), Transfer::out_of(&fixture));
        let moving = tokio::spawn(async move { transfer.run(&moving_db, step).await });
        tokio::time::sleep(SETTLED).await;
        assert!(!moving.is_finished(), "baseline: the transfer is held");
        let (leaving_db, org, member) = (db.clone(), fixture.org, fixture.member);
        let leaving = tokio::spawn(async move {
            org_ops::remove_org_member(&leaving_db, org, member, member).await
        });
        tokio::time::sleep(SETTLED).await;
        assert!(
            !leaving.is_finished(),
            "{step:?}: a transfer reached the repository without the organization"
        );
        holder.rollback().await.unwrap();
        assert!(
            moving
                .await
                .unwrap()
                .expect("the transfer before a removal"),
            "{step:?}: a member leaving refused a transfer"
        );
        assert_eq!(
            leaving.await.unwrap().unwrap(),
            RemoveOrgMemberOutcome::Removed
        );
    }
}

/// W3D-RRR1. The recorded owner leaves an organization while the visibility of
/// its repository is changed.
///
/// The change has the repository when it tells the owners about it, and a
/// delivery names an account, so it goes back to a step the removal has already
/// taken. The database ends one of the two, and whichever that is has to come
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn an_owner_leaving_does_not_refuse_a_change_of_visibility_on_a_server() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    assert!(
        !url.starts_with("sqlite"),
        "SQLite has one writer and no order to keep"
    );
    let (db, _temp, suffix) = setup().await;
    // On the word of the server itself, and on that of the owner who stays, who has to
    // have the organization first.
    for (prefix, asks) in [("nlg", false), ("nlp", true)] {
        let fixture = Fixture::create(&db, prefix, &suffix).await;
        let by = asks.then_some(fixture.older);

        // Both want the account that stays: the removal first, so that it gets it
        // and goes on to the repository, which the change has by then.
        let holder = db.begin().await.unwrap();
        user::Entity::find_by_id(fixture.older)
            .lock_exclusive()
            .one(&holder)
            .await
            .unwrap();
        let (leaving_db, org, recorded) = (db.clone(), fixture.org, fixture.recorded);
        let leaving = tokio::spawn(async move {
            org_ops::remove_org_member(&leaving_db, org, recorded, recorded).await
        });
        tokio::time::sleep(SETTLED).await;
        assert!(!leaving.is_finished(), "baseline: the removal is held");
        let (settings_db, changed) = (db.clone(), fixture.repo);
        let changing = tokio::spawn(async move {
            let made_public = repo_ops::SettingsUpdate {
                by: by.map(Asker::Administrator),
                is_private: Some(false),
                ..Default::default()
            };
            repo_ops::update_settings(&settings_db, changed, &made_public).await
        });
        tokio::time::sleep(SETTLED).await;
        assert!(
            !changing.is_finished(),
            "baseline: the change waits to tell the owner who stays"
        );
        holder.rollback().await.unwrap();

        assert!(
            changing
                .await
                .unwrap()
                .expect("a member leaving refused a change of visibility"),
            "the repository was there to change"
        );
        assert_eq!(
            leaving.await.unwrap().unwrap(),
            RemoveOrgMemberOutcome::Removed
        );
        let stored = repository::Entity::find_by_id(fixture.repo)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (stored.is_private, stored.owner_id),
            (false, fixture.older),
            "one of the two changes was lost"
        );
        let told = notification_delivery::Entity::find()
            .filter(notification_delivery::Column::UserId.eq(fixture.older))
            .filter(notification_delivery::Column::RepoId.eq(fixture.repo))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(told, 1, "the owner who stays is told once");
    }
}

/// Whether nobody holds the row `query` finds.
async fn is_free<E: EntityTrait>(
    db: &DatabaseConnection,
    query: rg_db::sea_orm::Select<E>,
) -> bool {
    let looking = db.begin().await.unwrap();
    let found = tokio::time::timeout(PROMPT, query.lock_exclusive().one(&looking)).await;
    let free = match found {
        Ok(found) => {
            assert!(found.expect("lock the row").is_some(), "the row is there");
            true
        }
        Err(_) => false,
    };
    if free {
        looking.rollback().await.unwrap();
    } else {
        // A statement cut short leaves the connection in the middle of it.
        drop(looking);
    }
    free
}

/// card_3c856909f343. Whoever writes an allow-list waits for an account on it
/// with neither the repository nor the rule in hand.
///
/// A new rule names its repository and locked it that way before it came for
/// the accounts, while a transfer has the accounts when it comes for the
/// repository. A rule that is changed was locked itself, and the end of an
/// account deletion comes for the rules with the account in hand.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn an_allow_list_takes_its_accounts_before_the_repository_on_a_server() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    assert!(
        !url.starts_with("sqlite"),
        "SQLite has one writer and no order to keep"
    );
    let (db, _temp, suffix) = setup().await;

    for (kind, prefix) in [("branch", "nlk"), ("tag", "nll"), ("environment", "nlm")] {
        let fixture = Fixture::create(&db, prefix, &suffix).await;
        let (repo, listed) = (fixture.repo, fixture.older);
        let mut rule = None;
        for change in ["create", "update"] {
            let holder = db.begin().await.unwrap();
            user::Entity::find_by_id(listed)
                .lock_exclusive()
                .one(&holder)
                .await
                .unwrap();
            let (writing_db, known) = (db.clone(), rule);
            let by = Some(fixture.recorded);
            let writing = tokio::spawn(async move {
                write_rule(&writing_db, by, kind, known, repo, listed).await
            });
            tokio::time::sleep(SETTLED).await;
            assert!(
                !writing.is_finished(),
                "baseline: to {change} a {kind} rule waits for the account it lists"
            );
            assert!(
                is_free(&db, repository::Entity::find_by_id(repo)).await,
                "to {change} a {kind} rule holds the repository while it waits for an account"
            );
            if let Some(id) = rule {
                let free = match kind {
                    "branch" => is_free(&db, protected_branch::Entity::find_by_id(id)).await,
                    "tag" => is_free(&db, protected_tag::Entity::find_by_id(id)).await,
                    _ => is_free(&db, ci_environment::Entity::find_by_id(id)).await,
                };
                assert!(
                    free,
                    "to {change} a {kind} rule holds it while it waits for an account"
                );
            }
            holder.rollback().await.unwrap();
            rule = Some(writing.await.unwrap());
        }
    }
}

/// Write the `kind` of rule that lists one account: the one `known`, or a new
/// one. Returns its id.
async fn write_rule(
    db: &DatabaseConnection,
    by: Option<i64>,
    kind: &str,
    known: Option<i64>,
    repo_id: i64,
    listed: i64,
) -> i64 {
    use rg_db::ops::{ci_environment_ops, protected_branch_ops, protected_tag_ops};

    let now = chrono::Utc::now();
    match (kind, known) {
        ("branch", None) => {
            let rule = protected_branch::ActiveModel {
                repo_id: Set(repo_id),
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
                ..Default::default()
            };
            protected_branch_ops::create_with_push_grants(db, by, rule, Some(vec![listed]))
                .await
                .expect("create a branch rule")
                .id
        }
        ("branch", Some(id)) => {
            let rule = protected_branch::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            protected_branch_ops::update_with_push_grants(db, by, rule, Some(vec![listed]))
                .await
                .expect("update a branch rule")
                .expect("the rule is there")
                .id
        }
        ("tag", None) => {
            let rule = protected_tag::ActiveModel {
                repo_id: Set(repo_id),
                pattern: Set("v*".to_string()),
                allowed_user_ids: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            protected_tag_ops::create_with_push_grants(db, by, rule, Some(vec![listed]))
                .await
                .expect("create a tag rule")
                .id
        }
        ("tag", Some(id)) => {
            let rule = protected_tag::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            protected_tag_ops::update_with_push_grants(db, by, rule, vec![listed])
                .await
                .expect("update a tag rule")
                .expect("the rule is there")
                .id
        }
        (_, None) => {
            let environment = ci_environment::ActiveModel {
                repo_id: Set(repo_id),
                name: Set("production".to_string()),
                protected: Set(true),
                required_approvals: Set(1),
                allowed_approver_ids: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            ci_environment_ops::create_with_approvers(db, by, environment, vec![listed])
                .await
                .expect("create an environment")
                .id
        }
        (_, Some(id)) => {
            ci_environment_ops::update_with_approvers(
                db,
                by,
                id,
                repo_id,
                "production".to_string(),
                true,
                1,
                now,
                vec![listed],
            )
            .await
            .expect("update an environment")
            .expect("the environment is there")
            .id
        }
    }
}

/// A grant names whom it lets in, and a deploy key who has added it: whoever writes one
/// waits for that account without the repository in hand, for the same reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn a_grant_and_a_key_take_the_account_they_name_before_the_repository_on_a_server() {
    use rg_db::ops::{deploy_key_ops, repo_collaborator_ops};

    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    assert!(
        !url.starts_with("sqlite"),
        "SQLite has one writer and no order to keep"
    );
    let (db, _temp, suffix) = setup().await;

    for (kind, prefix) in [("grant", "nln"), ("key", "nlo")] {
        let fixture = Fixture::create(&db, prefix, &suffix).await;
        let (repo, admin, outsider) = (fixture.repo, fixture.recorded, fixture.outsider);
        let named = if kind == "grant" { outsider } else { admin };
        let holder = db.begin().await.unwrap();
        user::Entity::find_by_id(named)
            .lock_exclusive()
            .one(&holder)
            .await
            .unwrap();
        let (writing_db, fingerprint) = (db.clone(), format!("SHA256:{prefix}{suffix}"));
        let writing = tokio::spawn(async move {
            let now = chrono::Utc::now();
            if kind == "grant" {
                let grant = repo_collaborator::ActiveModel {
                    repo_id: Set(repo),
                    user_id: Set(outsider),
                    permission: Set("read".to_string()),
                    created_at: Set(now),
                    ..Default::default()
                };
                let created = repo_collaborator_ops::create_for(&writing_db, grant, Some(admin));
                created.await.expect("add a collaborator");
            } else {
                let key = deploy_key::ActiveModel {
                    repo_id: Set(repo),
                    title: Set("ci".to_string()),
                    public_key: Set("ssh-ed25519 AAAA".to_string()),
                    fingerprint: Set(fingerprint),
                    read_only: Set(true),
                    created_by_id: Set(Some(admin)),
                    created_at: Set(now),
                    ..Default::default()
                };
                let created = deploy_key_ops::create(&writing_db, key);
                created.await.expect("add a deploy key");
            }
        });
        tokio::time::sleep(SETTLED).await;
        assert!(
            !writing.is_finished(),
            "baseline: a {kind} waits for the account it names"
        );
        assert!(
            is_free(&db, repository::Entity::find_by_id(repo)).await,
            "a {kind} holds the repository while it waits for an account"
        );
        holder.rollback().await.unwrap();
        writing.await.unwrap();
    }
}

/// The owner a transfer read for the organization it goes to has left by the
/// time the transfer is recorded. The organization is there, and the row names
/// who answers for it now.
#[tokio::test]
async fn a_transfer_into_an_organization_names_its_current_owner() {
    let (db, _temp, suffix) = setup().await;
    let fixture = Fixture::create(&db, "nle", &suffix).await;
    let personal = repo(&db, fixture.outsider, None, &format!("nlemoving{suffix}")).await;
    let transfer = Transfer {
        repo: personal,
        source_owner: fixture.outsider,
        source_org: None,
        owner: fixture.recorded,
        org: Some(fixture.org),
        name: format!("nlemoving{suffix}"),
        by: None,
    };
    assert_eq!(
        org_ops::remove_org_member(&db, fixture.org, fixture.recorded, fixture.recorded)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );

    let outcome = transfer.commit_as_served(&db).await.unwrap();
    let TransferOwnerOutcome::Transferred(moved) = outcome else {
        panic!("a transfer into an open organization was refused: {outcome:?}");
    };
    assert_eq!(
        (moved.owner_id, moved.org_id),
        (fixture.older, Some(fixture.org))
    );
    let stored = repository::Entity::find_by_id(personal)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.owner_id, stored.org_id),
        (fixture.older, Some(fixture.org))
    );
    let org = organization::Entity::find_by_id(fixture.org)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(org.owner_id, fixture.older, "baseline: the handover");
}

/// The same, with the former owner's account deleted as well. Nothing may be
/// written under that account on the way, not even to be corrected later: the
/// database refuses a row that names nobody.
#[tokio::test]
async fn a_transfer_into_an_organization_outlives_its_former_owner() {
    let (db, _temp, suffix) = setup().await;
    let fixture = Fixture::create(&db, "nlh", &suffix).await;
    let personal = repo(&db, fixture.outsider, None, &format!("nlhmoving{suffix}")).await;
    let transfer = Transfer {
        repo: personal,
        source_owner: fixture.outsider,
        source_org: None,
        owner: fixture.recorded,
        org: Some(fixture.org),
        name: format!("nlhmoving{suffix}"),
        by: None,
    };
    assert_eq!(
        org_ops::remove_org_member(&db, fixture.org, fixture.recorded, fixture.recorded)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert!(user_ops::begin_user_retirement(&db, fixture.recorded)
        .await
        .unwrap());
    assert!(user_ops::delete_by_id(&db, fixture.recorded).await.unwrap());

    let outcome = transfer
        .commit_as_served(&db)
        .await
        .expect("the organization is open, whoever used to own it");
    assert!(
        matches!(&outcome, TransferOwnerOutcome::Transferred(moved)
            if (moved.owner_id, moved.org_id) == (fixture.older, Some(fixture.org))),
        "{outcome:?}"
    );
}

/// card_8f62efb07651: the same for a repository that is created. Its row was
/// put together before the recorded owner left the organization, and named that
/// account for good: the handover is over, and an account that a repository
/// names is not deleted.
#[tokio::test]
async fn a_repository_created_in_an_organization_names_its_current_owner() {
    let (db, _temp, suffix) = setup().await;
    for (prefix, deleted) in [("nli", false), ("nlj", true)] {
        let fixture = Fixture::create(&db, prefix, &suffix).await;
        assert_eq!(
            org_ops::remove_org_member(&db, fixture.org, fixture.recorded, fixture.recorded)
                .await
                .unwrap(),
            RemoveOrgMemberOutcome::Removed
        );
        let delete = || async {
            user_ops::begin_user_retirement(&db, fixture.recorded)
                .await
                .unwrap()
                && user_ops::delete_by_id(&db, fixture.recorded)
                    .await
                    .expect("nothing is the account's")
        };
        if deleted {
            assert!(delete().await);
        }

        let created = repo(
            &db,
            fixture.recorded,
            Some(fixture.org),
            &format!("{prefix}late{suffix}"),
        )
        .await;
        let stored = repository::Entity::find_by_id(created)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (stored.owner_id, stored.org_id),
            (fixture.older, Some(fixture.org))
        );
        if !deleted {
            assert!(delete().await);
        }
    }
}

/// The namespace an organization's repository leaves is the organization. The
/// account its row named when the transfer read it may be gone since.
#[tokio::test]
async fn an_organizations_repository_moves_though_its_former_owner_is_being_deleted() {
    let (db, _temp, suffix) = setup().await;
    let fixture = Fixture::create(&db, "nlf", &suffix).await;
    // Asked for by the owner who stays.
    let transfer = Transfer {
        by: Some(fixture.older),
        ..Transfer::out_of(&fixture)
    };
    assert_eq!(
        org_ops::remove_org_member(&db, fixture.org, fixture.recorded, fixture.recorded)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert!(user_ops::begin_user_retirement(&db, fixture.recorded)
        .await
        .unwrap());

    assert_eq!(
        transfer.bid(&db).await.unwrap(),
        TransferLeaseBid::Granted,
        "the organization is open, and the account no longer has anything to do with it"
    );
    let outcome = transfer.commit(&db).await.unwrap();
    assert!(
        matches!(&outcome, TransferOwnerOutcome::Transferred(moved)
            if (moved.owner_id, moved.org_id) == (fixture.outsider, None)),
        "{outcome:?}"
    );
}

/// card_cb5385aa9c29. Who may stop being an administrator holds the
/// administrators, and nobody else: a change of one account does not keep
/// everybody from signing in while it waits.
///
/// MySQL locks what it reads, not what it returns, and to find the
/// administrators by what they are it reads every account.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn a_change_of_one_account_leaves_the_others_alone_on_a_server() {
    let (db, _temp, suffix) = setup().await;
    let bystander = account(&db, &format!("nlq{suffix}")).await;
    for (prefix, retires) in [("nlr", false), ("nls", true)] {
        let leaving = account(&db, &format!("{prefix}{suffix}")).await;
        let holder = db.begin().await.unwrap();
        user::Entity::find_by_id(leaving)
            .lock_exclusive()
            .one(&holder)
            .await
            .unwrap();
        let changing_db = db.clone();
        let changing = tokio::spawn(async move {
            if retires {
                user_ops::begin_user_retirement(&changing_db, leaving).await
            } else {
                user_ops::update_by_id(&changing_db, leaving, None, None, None, Some(false))
                    .await
                    .map(|changed| changed.is_some())
            }
        });
        tokio::time::sleep(SETTLED).await;
        assert!(!changing.is_finished(), "baseline: the change is held");
        let free = account_is_free(&db, bystander).await;
        holder.rollback().await.unwrap();
        assert!(
            changing.await.unwrap().expect("change the account"),
            "retires: {retires}: the account was there to change"
        );
        assert!(free, "retires: {retires}: a stranger's account was held");
    }
}

/// Who makes an account an administrator tells the others, and a notice locks the
/// account it goes to. Whoever gives the right waits for them without the account
/// it is about: a demotion that has them may be on its way to it, and the database
/// ended one of the two again and again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn a_promotion_takes_the_administrators_before_the_account_on_a_server() {
    let (db, _temp, suffix) = setup().await;
    let administrator = account(&db, &format!("nlu{suffix}")).await;
    let set_right = |id: i64, is_admin: bool| {
        user::Entity::update_many()
            .col_expr(user::Column::IsAdmin, Expr::value(is_admin))
            .filter(user::Column::Id.eq(id))
            .exec(&db)
    };
    set_right(administrator, true).await.unwrap();
    let promoted = account(&db, &format!("nlv{suffix}")).await;
    let holder = db.begin().await.unwrap();
    user::Entity::find_by_id(administrator)
        .lock_exclusive()
        .one(&holder)
        .await
        .unwrap();
    let promoting_db = db.clone();
    let promoting = tokio::spawn(async move {
        user_ops::update_by_id(&promoting_db, promoted, None, None, Some(true), None).await
    });
    tokio::time::sleep(SETTLED).await;
    assert!(
        !promoting.is_finished(),
        "baseline: the promotion waits for the administrator"
    );
    let free = account_is_free(&db, promoted).await;
    holder.rollback().await.unwrap();
    let account = promoting.await.unwrap().expect("promote the account");
    assert!(account.is_some_and(|account| account.is_admin));
    for id in [administrator, promoted] {
        set_right(id, false).await.unwrap();
    }
    assert!(free, "the promotion holds the account while it waits");
}

/// Whoever deletes an issue removes the notifications about it, and holds no
/// others while it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn forgetting_one_subject_leaves_other_notifications_alone_on_a_server() {
    let (db, _temp, suffix) = setup().await;
    let reader = account(&db, &format!("nlt{suffix}")).await;
    let mut notes = Vec::new();
    // Subjects of no issue there is, so that no other test asks for them.
    for subject in [-reader, -reader - 1_000_000_000] {
        let note = notification::ActiveModel {
            user_id: Set(reader),
            event_type: Set("issue".to_string()),
            title: Set("Something happened".to_string()),
            is_read: Set(false),
            email_pending: Set(false),
            subject_type: Set(Some("issue".to_string())),
            subject_id: Set(Some(subject)),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("notify");
        notes.push((note.id, subject));
    }
    let [(other, _), (note, subject)] = notes[..] else {
        unreachable!("two were written");
    };
    let holder = db.begin().await.unwrap();
    notification::Entity::find_by_id(note)
        .lock_exclusive()
        .one(&holder)
        .await
        .unwrap();
    let forgetting_db = db.clone();
    let forgetting = tokio::spawn(async move {
        notification_ops::delete_for_subject(&forgetting_db, "issue", subject).await
    });
    tokio::time::sleep(SETTLED).await;
    assert!(!forgetting.is_finished(), "baseline: the deletion is held");
    let read = tokio::time::timeout(
        PROMPT,
        notification::Entity::update_many()
            .col_expr(notification::Column::IsRead, Expr::value(true))
            .filter(notification::Column::Id.eq(other))
            .exec(&db),
    )
    .await;
    holder.rollback().await.unwrap();
    assert_eq!(forgetting.await.unwrap().expect("forget the subject"), 1);
    assert_eq!(
        read.expect("a notification about something else was held")
            .expect("mark it read")
            .rows_affected,
        1
    );
}

/// An administrator who works on an account holds both at once, the lower id first,
/// as whoever takes the right from one of the two does: while they wait for the
/// account, their own is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn an_administrator_waits_for_an_older_account_without_their_own_on_a_server() {
    let (db, _temp, suffix) = setup().await;
    let target = account(&db, &format!("nlw{suffix}")).await;
    let by = account(&db, &format!("nlx{suffix}")).await;
    // A password is set for an account that has one here.
    user::Entity::update_many()
        .col_expr(user::Column::AuthProvider, Expr::value("local"))
        .filter(user::Column::Id.eq(target))
        .exec(&db)
        .await
        .unwrap();
    set_administrator(&db, by, true).await;
    let mut held = Vec::new();
    for what in ["profile", "unlock", "password", "factors"] {
        let holder = db.begin().await.unwrap();
        user::Entity::find_by_id(target)
            .lock_exclusive()
            .one(&holder)
            .await
            .unwrap();
        let working_db = db.clone();
        let working = tokio::spawn(async move {
            let db = &working_db;
            match what {
                "profile" => {
                    let name = Some(Some("Somebody".to_string()));
                    user_ops::update_by_administrator(db, by, target, name, None, None, None)
                        .await
                        .map(drop)
                }
                "unlock" => user_ops::admin_unlock(db, Some(by), target).await.map(drop),
                "password" => user_ops::set_password_by_administrator(db, Some(by), target, "hash")
                    .await
                    .map(|written| assert!(written.is_some(), "no password was set")),
                _ => user_ops::reset_factors_by_administrator(db, Some(by), target)
                    .await
                    .map(drop),
            }
        });
        tokio::time::sleep(SETTLED).await;
        assert!(!working.is_finished(), "baseline: {what} waits");
        if !account_is_free(&db, by).await {
            held.push(what);
        }
        holder.rollback().await.unwrap();
        working.await.unwrap().unwrap_or_else(|error| {
            panic!("{what}: {error:#}");
        });
    }
    set_administrator(&db, by, false).await;
    assert!(
        held.is_empty(),
        "held their own account while waiting: {held:?}"
    );
}

/// Whoever asks is looked at once the accounts are held, also when they became an
/// administrator after it was read who is one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn an_administrator_since_a_moment_ago_may_take_a_right_on_a_server() {
    let (db, _temp, suffix) = setup().await;
    let target = account(&db, &format!("nly{suffix}")).await;
    let by = account(&db, &format!("nlz{suffix}")).await;
    let holder = db.begin().await.unwrap();
    user::Entity::find_by_id(target)
        .lock_exclusive()
        .one(&holder)
        .await
        .unwrap();
    let changing_db = db.clone();
    let changing = tokio::spawn(async move {
        user_ops::update_by_administrator(&changing_db, by, target, None, None, None, Some(false))
            .await
    });
    tokio::time::sleep(SETTLED).await;
    assert!(!changing.is_finished(), "baseline: the change waits");
    set_administrator(&db, by, true).await;
    holder.rollback().await.unwrap();
    let changed = changing.await.unwrap();
    set_administrator(&db, by, false).await;
    let changed = changed.expect("an administrator changes an account");
    assert!(changed.is_some_and(|account| !account.is_active));
}

async fn set_administrator(db: &DatabaseConnection, id: i64, is_admin: bool) {
    user::Entity::update_many()
        .col_expr(user::Column::IsAdmin, Expr::value(is_admin))
        .filter(user::Column::Id.eq(id))
        .exec(db)
        .await
        .expect("set the right");
}

/// Whoever deletes an issue removes its attachments and those of its comments, and
/// holds no others while it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn deleting_an_issue_leaves_the_attachments_of_others_alone_on_a_server() {
    let (db, _temp, suffix) = setup().await;
    let writer = account(&db, &format!("nma{suffix}")).await;
    let repo_id = repo(&db, writer, None, &format!("nma{suffix}")).await;
    let now = chrono::Utc::now();
    let mut issues = Vec::new();
    for number in [1, 2] {
        let opened = issue::ActiveModel {
            repo_id: Set(repo_id),
            number: Set(number),
            title: Set("Something".to_string()),
            state: Set("open".to_string()),
            author_id: Set(writer),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("open an issue");
        issues.push(opened.id);
    }
    let comment = issue_comment::ActiveModel {
        issue_id: Set(issues[0]),
        author_id: Set(writer),
        body: Set("Look".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("comment")
    .id;
    // Enough of them that nobody reads them all to find two.
    let mut kept = 0;
    for index in 0..60 {
        let (issue_id, issue_comment_id) = match index {
            0 => (Some(issues[0]), None),
            1 => (None, Some(comment)),
            _ => (Some(issues[1]), None),
        };
        kept = attachment::ActiveModel {
            uuid: Set(format!("nma{suffix}-{index}")),
            repo_id: Set(repo_id),
            uploader_id: Set(Some(writer)),
            issue_id: Set(issue_id),
            issue_comment_id: Set(issue_comment_id),
            filename: Set("note.txt".to_string()),
            blob_key: Set(format!("nma{suffix}/{index}")),
            content_type: Set("text/plain".to_string()),
            size: Set(1),
            download_count: Set(0),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("attach")
        .id;
    }
    let whole = vec![format!("nma{suffix}/0"), format!("nma{suffix}/1")];
    // One connection, as the server counts what each of them has read.
    let reader = db.begin().await.unwrap();
    let before = rows_read(&reader).await;
    let counting = rows_read(&reader).await - before;
    let before = rows_read(&reader).await;
    let listed = attachment_ops::blob_keys(&reader, attachment_ops::in_issue(issues[0]))
        .await
        .expect("list the files");
    let read = rows_read(&reader).await - before - counting;
    reader.rollback().await.unwrap();
    assert_eq!(listed, whole);
    assert!(read < 30, "{read} rows were read to find two attachments");

    let holder = db.begin().await.unwrap();
    attachment::Entity::find_by_id(kept)
        .lock_exclusive()
        .one(&holder)
        .await
        .unwrap();
    let deleted = tokio::time::timeout(
        PROMPT,
        issue_ops::delete_with_attachments(&db, None, repo_id, issues[0]),
    )
    .await;
    holder.rollback().await.unwrap();
    let keys = deleted
        .expect("the deletion waited for an attachment of another issue")
        .expect("delete the issue");
    assert_eq!(keys, Some(whole));
    let left = attachment::Entity::find()
        .filter(attachment::Column::RepoId.eq(repo_id))
        .count(&db)
        .await
        .unwrap();
    assert_eq!(left, 58);
}

/// How many rows this connection has read so far. MySQL and MariaDB only: it stays
/// at none elsewhere.
async fn rows_read(connection: &impl ConnectionTrait) -> i64 {
    if connection.get_database_backend() != DatabaseBackend::MySql {
        return 0;
    }
    let status = connection
        .query_all(Statement::from_string(
            DatabaseBackend::MySql,
            "SHOW SESSION STATUS LIKE 'Handler_read%'",
        ))
        .await
        .expect("ask the server what it has read");
    status
        .iter()
        .map(|row| {
            let value: String = row.try_get_by_index(1).expect("a counter");
            value.parse::<i64>().expect("a number")
        })
        .sum()
}
