//! card_8f3f821705f2: an owner name has one holder, an account or an
//! organization, and the database — not a pre-read — is what makes it so.
//!
//! `rg_core::namespace::owner_name_is_taken` reads `users` and then
//! `organizations`, and no unique key spanned the two: two creates of one name
//! in the two tables could both read "free" and both insert. These tests skip
//! the pre-read entirely and race the inserts themselves, which is the only way
//! to see what the schema enforces. `PLOMBIR_GIT_TEST_DATABASE_URL` points the
//! file at PostgreSQL or MySQL instead of a throwaway SQLite database.

use std::future::Future;
use std::pin::Pin;

use rg_db::entities::{
    commit_signing_key, label, oauth_account, oci_blob, oci_manifest, oci_repository, organization,
    organization_member, passkey_credential, release, repository, ssh_key, sso_provider, team,
    team_member, user,
};
use rg_db::ops::sso_provider_ops::SsoProviderInput;
use rg_db::ops::{
    commit_signing_key_ops, label_ops, oauth_account_ops, oci_ops, org_ops, passkey_credential_ops,
    release_ops, repo_ops, ssh_key_ops, sso_provider_ops,
};
use rg_db::sea_orm::{
    ActiveModelBehavior, ActiveModelTrait, ActiveValue::NotSet, DatabaseConnection,
    DatabaseTransaction, EntityTrait, IntoActiveModel, Set, TransactionTrait,
};

struct TempDb(Option<std::path::PathBuf>);

impl Drop for TempDb {
    #[allow(
        clippy::let_underscore_must_use,
        reason = "cleanup must not mask the assertion that failed the test"
    )]
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
        }
    }
}

async fn setup() -> (DatabaseConnection, TempDb, String) {
    let suffix = uuid::Uuid::new_v4().simple().to_string()[..10].to_string();
    let (url, temp) = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => (url, TempDb(None)),
        _ => {
            let path = std::env::temp_dir().join(format!("plombir-git-owner-names-{suffix}.db"));
            (
                format!("sqlite://{}?mode=rwc", path.display()),
                TempDb(Some(path)),
            )
        }
    };
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 10)
        .await
        .expect("connect to throwaway database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    (db, temp, suffix)
}

async fn account(db: &DatabaseConnection, name: &str) -> anyhow::Result<i64> {
    rg_db::ops::user_ops::create_user(db, name, &format!("{name}@example.invalid"), "", name)
        .await
        .map(|user| user.id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_account_and_an_organization_cannot_both_take_one_name() {
    let (db, _temp, suffix) = setup().await;
    let founder = account(&db, &format!("founder{suffix}"))
        .await
        .expect("the organization founder");

    for round in 0..10 {
        let name = format!("acme{suffix}r{round}");
        let user = {
            let db = db.clone();
            let name = name.clone();
            tokio::spawn(async move { account(&db, &name).await })
        };
        let org = {
            let db = db.clone();
            let name = name.clone();
            tokio::spawn(async move {
                rg_db::ops::org_ops::create_org(&db, &name, None, None, founder, "public")
                    .await
                    .map(|org| org.id)
            })
        };
        let user = user.await.expect("user task");
        let org = org.await.expect("org task");

        assert!(
            user.is_ok() != org.is_ok(),
            "round {round}: exactly one of the two creates of '{name}' must land \
             (account: {user:?}, organization: {org:?})"
        );
        let refused = user.err().or(org.err()).expect("one was refused");
        assert!(
            rg_db::is_unique_violation_anyhow(&refused),
            "round {round}: the loser must read as a name already taken, not a failure: \
             {refused:#}"
        );
    }
}

/// The name follows its holder: renaming nothing, deleting the account frees
/// it, and a free name can be taken by the other kind.
#[tokio::test]
async fn a_deleted_holder_releases_its_name() {
    let (db, _temp, suffix) = setup().await;
    let founder = account(&db, &format!("founder{suffix}"))
        .await
        .expect("the organization founder");
    let name = format!("shared{suffix}");
    let user = account(&db, &name).await.expect("the first holder");

    let refused = rg_db::ops::org_ops::create_org(&db, &name, None, None, founder, "public")
        .await
        .expect_err("an account holds the name");
    assert!(rg_db::is_unique_violation_anyhow(&refused), "{refused:#}");

    rg_db::entities::user::Entity::delete_by_id(user)
        .exec(&db)
        .await
        .expect("delete the account");
    rg_db::ops::org_ops::create_org(&db, &name, None, None, founder, "public")
        .await
        .expect("the released name is free again");
    let taken = account(&db, &name)
        .await
        .expect_err("now the organization holds it");
    assert!(rg_db::is_unique_violation_anyhow(&taken), "{taken:#}");
}

/// card_2095e88c98f1: one holder per name in any case, on every backend — not
/// only under MySQL's case-insensitive collation. The holder itself may still
/// change the case of its own name, and an update that is not a rename never
/// touches the key.
#[tokio::test]
async fn a_name_has_one_holder_in_any_case() {
    let (db, _temp, suffix) = setup().await;
    let founder = account(&db, &format!("founder{suffix}"))
        .await
        .expect("the organization founder");
    let name = format!("Twin{suffix}");
    let user = account(&db, &name).await.expect("the first holder");

    let lower = account(&db, &name.to_lowercase())
        .await
        .expect_err("an account in another case");
    assert!(rg_db::is_unique_violation_anyhow(&lower), "{lower:#}");
    let upper =
        rg_db::ops::org_ops::create_org(&db, &name.to_uppercase(), None, None, founder, "public")
            .await
            .expect_err("an organization in another case");
    assert!(rg_db::is_unique_violation_anyhow(&upper), "{upper:#}");
    assert!(
        rg_db::ops::owner_name_ops::is_held_in_any_case(&db, &name.to_uppercase())
            .await
            .expect("look the name up")
    );

    use rg_db::sea_orm::ConnectionTrait;
    db.execute_unprepared(&format!(
        "UPDATE users SET display_name = 'Renamed display' WHERE id = {user}"
    ))
    .await
    .expect("an update that is not a rename");
    let recased = name.to_lowercase();
    db.execute_unprepared(&format!(
        "UPDATE users SET username = '{recased}' WHERE id = {user}"
    ))
    .await
    .expect("the holder changes only the case of its own name");
    assert!(rg_db::ops::owner_name_ops::is_held_in_any_case(&db, &name)
        .await
        .expect("look the name up"));
    assert!(
        rg_db::ops::owner_name_ops::list_names_held_only_in_another_case(&db)
            .await
            .expect("list case twins")
            .is_empty(),
        "a fresh database has no keyless names"
    );
}

type Attempt = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>;

/// A transaction that has created `row` and has not committed it.
async fn held<A>(db: &DatabaseConnection, row: A) -> DatabaseTransaction
where
    A: ActiveModelTrait + ActiveModelBehavior + Send,
    <A::Entity as EntityTrait>::Model: IntoActiveModel<A>,
{
    let transaction = db.begin().await.expect("begin");
    row.insert(&transaction).await.expect("take it first");
    transaction
}

/// `what` two or three requests do at once, behind a `holder` that gives up:
/// one of them does it, and each other one hears either that it is taken or,
/// where that is as good, that it is done.
async fn race(
    what: &str,
    wrong: &mut Vec<String>,
    holder: DatabaseTransaction,
    attempts: Vec<Attempt>,
) {
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(attempts.len()));
    let attempts: Vec<_> = attempts
        .into_iter()
        .map(|attempt| {
            let start = start.clone();
            tokio::spawn(async move {
                start.wait().await;
                attempt.await
            })
        })
        .collect();
    // Long enough for each to reach the row and wait for it.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    holder.rollback().await.expect("give it up");
    let mut done = 0;
    for attempt in attempts {
        match attempt.await.expect("the attempt") {
            Ok(()) => done += 1,
            Err(error) if rg_db::is_unique_violation_anyhow(&error) => {}
            Err(error) => wrong.push(format!("{what}: {error:#}")),
        }
    }
    if done == 0 {
        wrong.push(format!("{what}: nobody did it"));
    }
}

/// An attempt of a connection of its own.
fn attempt<F, Fut>(db: &DatabaseConnection, run: F) -> Attempt
where
    F: FnOnce(DatabaseConnection) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let db = db.clone();
    Box::pin(async move { run(db).await })
}

fn label_row(repo: i64, name: &str) -> label::ActiveModel {
    let now = chrono::Utc::now();
    label::ActiveModel {
        repo_id: Set(repo),
        name: Set(name.to_string()),
        color: Set("ee0701".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
}

/// Whoever links an identity that somebody else holds is told whose it is, and
/// leaves no trace on it.
#[tokio::test]
async fn an_identity_of_somebody_else_is_not_touched() {
    let (db, _temp, suffix) = setup().await;
    let holder = account(&db, &format!("holder{suffix}")).await.unwrap();
    let other = account(&db, &format!("other{suffix}")).await.unwrap();
    let long_ago = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let held = oauth_account::ActiveModel {
        user_id: Set(holder),
        provider: Set("corp".to_string()),
        provider_user_id: Set(suffix.clone()),
        provider_username: Set("h".to_string()),
        email: Set("h@example.invalid".to_string()),
        created_at: Set(long_ago),
        updated_at: Set(long_ago),
        ..Default::default()
    };
    held.insert(&db).await.expect("the link of the holder");

    let link = |user| {
        let (db, identity) = (&db, &suffix);
        async move {
            oauth_account_ops::link(db, user, "corp", identity, "x", "x@example.invalid")
                .await
                .expect("link the identity")
                .expect("the link that is there")
        }
    };
    let answered = link(other).await;
    assert_eq!((answered.user_id, answered.updated_at), (holder, long_ago));
    let answered = link(holder).await;
    assert_eq!(answered.user_id, holder);
    assert!(answered.updated_at > long_ago, "a sign-in of the holder");
}

fn account_row(name: &str) -> user::ActiveModel {
    let now = chrono::Utc::now();
    user::ActiveModel {
        username: Set(name.to_string()),
        email: Set(format!("{name}@example.invalid")),
        password_hash: Set(String::new()),
        is_admin: Set(false),
        is_active: Set(true),
        auth_provider: Set("local".to_string()),
        mfa_enabled: Set(false),
        login_attempts: Set(0),
        session_version: Set(0),
        password_change_required: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
}

/// Whoever waits for a name is behind somebody who may yet give it up. When that
/// one rolls back, MySQL hands the key to all who wait, each stands in the way of
/// the others' insert, and it ends all but one with a deadlock. PostgreSQL and
/// SQLite let them go one after another. Nobody who creates something is
/// answered with that (card_fbe18cb6878a).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_comes_second_is_told_it_is_taken() {
    let (db, _temp, suffix) = setup().await;
    let founder = account(&db, &format!("founder{suffix}"))
        .await
        .expect("the founder");
    let other = account(&db, &format!("other{suffix}"))
        .await
        .expect("somebody else");
    let now = chrono::Utc::now();
    let repo = repo_ops::create(
        &db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(founder),
            name: Set("races".to_string()),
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
    .expect("a repository")
    .id;

    let images = oci_repository::ActiveModel {
        repo_id: Set(repo),
        namespace: Set(format!("founder{suffix}/races")),
        owner_id: Set(founder),
        is_public: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("a registry of images")
    .id;

    let mut wrong = Vec::new();
    for round in 0..2 {
        let word = format!("{suffix}r{round}");

        let name = format!("person{word}");
        let accounts = (0..3).map(|_| {
            let name = name.clone();
            attempt(&db, |db| async move { account(&db, &name).await.map(drop) })
        });
        race(
            "an account",
            &mut wrong,
            held(&db, account_row(&name)).await,
            accounts.collect(),
        )
        .await;

        let name = format!("group{word}");
        let organizations = (0..3).map(|_| {
            let name = name.clone();
            attempt(&db, move |db| async move {
                org_ops::create_org(&db, &name, None, None, founder, "public")
                    .await
                    .map(drop)
            })
        });
        race(
            "an organization",
            &mut wrong,
            held(
                &db,
                organization::ActiveModel {
                    name: Set(name.clone()),
                    owner_id: Set(founder),
                    visibility: Set("public".to_string()),
                    members_can_create_repos: Set(true),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            organizations.collect(),
        )
        .await;
        let org = org_ops::get_org_by_name(&db, &name)
            .await
            .expect("look the organization up")
            .unwrap_or_else(|| panic!("the organization: {}", wrong.join("\n")))
            .id;

        let name = format!("visitor{word}");
        let mut arrivals: Vec<Attempt> = (0..2)
            .map(|_| {
                let name = name.clone();
                attempt(&db, |db| async move {
                    let email = format!("{name}@example.invalid");
                    oauth_account_ops::link_with_new_user(
                        &db, &name, &email, &name, "corp", &name, &name,
                    )
                    .await?;
                    Ok(())
                })
            })
            .collect();
        arrivals.push(attempt(&db, move |db| async move {
            org_ops::create_org(&db, &name, None, None, founder, "public")
                .await
                .map(drop)
        }));
        race(
            "a first sign-in",
            &mut wrong,
            held(&db, account_row(&format!("visitor{word}"))).await,
            arrivals,
        )
        .await;

        let identity = format!("identity{word}");
        let links = (0..3).map(|_| {
            let identity = identity.clone();
            attempt(&db, move |db| async move {
                oauth_account_ops::link(&db, founder, "corp", &identity, "f", "f@example.invalid")
                    .await?;
                Ok(())
            })
        });
        race(
            "a link to a provider",
            &mut wrong,
            held(
                &db,
                oauth_account::ActiveModel {
                    user_id: Set(founder),
                    provider: Set("corp".to_string()),
                    provider_user_id: Set(identity.clone()),
                    provider_username: Set("f".to_string()),
                    email: Set("f@example.invalid".to_string()),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            links.collect(),
        )
        .await;

        let slug = format!("corp{word}");
        let providers = (0..3).map(|_| {
            let slug = slug.clone();
            attempt(&db, |db| async move {
                let input = SsoProviderInput {
                    name: &slug,
                    slug: &slug,
                    provider_type: "oidc",
                    ..Default::default()
                };
                sso_provider_ops::create(&db, None, input).await?;
                Ok(())
            })
        });
        race(
            "a sign-in provider",
            &mut wrong,
            held(
                &db,
                sso_provider::ActiveModel {
                    name: Set(slug.clone()),
                    slug: Set(slug.clone()),
                    provider_type: Set("oidc".to_string()),
                    enabled: Set(false),
                    auto_provision: Set(false),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            providers.collect(),
        )
        .await;

        let renamed = format!("renamed{word}");
        let mut renames = Vec::new();
        for index in 0..3 {
            let slug = format!("before{word}{index}");
            let input = SsoProviderInput {
                name: &slug,
                slug: &slug,
                provider_type: "oidc",
                ..Default::default()
            };
            let provider = sso_provider_ops::create(&db, None, input)
                .await
                .expect("a provider to rename")
                .id;
            let renamed = renamed.clone();
            renames.push(attempt(&db, move |db| async move {
                let input = SsoProviderInput {
                    name: &renamed,
                    slug: &renamed,
                    provider_type: "oidc",
                    ..Default::default()
                };
                sso_provider_ops::update_settings(&db, None, provider, input).await?;
                Ok(())
            }));
        }
        let holder = sso_provider::ActiveModel {
            name: Set(renamed.clone()),
            slug: Set(renamed),
            provider_type: Set("oidc".to_string()),
            enabled: Set(false),
            auto_provision: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        race(
            "a new name of a provider",
            &mut wrong,
            held(&db, holder).await,
            renames,
        )
        .await;

        let digest = format!("sha256:{word}");
        let blobs = (0..3).map(|_| {
            let digest = digest.clone();
            attempt(&db, move |db| async move {
                oci_ops::insert_blob(&db, images, &digest, "layer", 1, "oci/layer").await
            })
        });
        let holder = oci_blob::ActiveModel {
            oci_repository_id: Set(images),
            digest: Set(digest.clone()),
            media_type: Set("layer".to_string()),
            size: Set(1),
            storage_path: Set("oci/layer".to_string()),
            created_at: Set(now),
            ..Default::default()
        };
        race(
            "an image layer",
            &mut wrong,
            held(&db, holder).await,
            blobs.collect(),
        )
        .await;
        let manifests = (0..3).map(|_| {
            let digest = digest.clone();
            attempt(&db, move |db| async move {
                oci_ops::insert_digest_manifest(&db, images, &digest, "manifest", 2, "{}", 2, &[])
                    .await
                    .map(drop)
            })
        });
        let holder = oci_manifest::ActiveModel {
            oci_repository_id: Set(images),
            digest: Set(digest.clone()),
            media_type: Set("manifest".to_string()),
            size: Set(2),
            manifest_json: Set("{}".to_string()),
            schema_version: Set(2),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        race(
            "an image manifest",
            &mut wrong,
            held(&db, holder).await,
            manifests.collect(),
        )
        .await;

        let name = format!("label{word}");
        let labels = (0..3).map(|_| {
            let name = name.clone();
            attempt(&db, move |db| async move {
                label_ops::create(&db, label_row(repo, &name))
                    .await
                    .map(drop)
            })
        });
        race(
            "a label",
            &mut wrong,
            held(&db, label_row(repo, &name)).await,
            labels.collect(),
        )
        .await;

        let teams = (0..3).map(|_| {
            attempt(&db, move |db| async move {
                org_ops::create_team(&db, org, "builders", None, "read")
                    .await
                    .map(drop)
            })
        });
        race(
            "a team",
            &mut wrong,
            held(
                &db,
                team::ActiveModel {
                    org_id: Set(org),
                    name: Set("builders".to_string()),
                    permission: Set("read".to_string()),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            teams.collect(),
        )
        .await;
        let team = org_ops::find_team_by_name(&db, org, "builders")
            .await
            .expect("look the team up")
            .unwrap_or_else(|| panic!("the team: {}", wrong.join("\n")))
            .id;

        let members = (0..3).map(|_| {
            attempt(&db, move |db| async move {
                org_ops::add_org_member(&db, org, other, "member")
                    .await
                    .map(drop)
            })
        });
        race(
            "a member",
            &mut wrong,
            held(
                &db,
                organization_member::ActiveModel {
                    org_id: Set(org),
                    user_id: Set(other),
                    role: Set("member".to_string()),
                    created_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            members.collect(),
        )
        .await;
        let members = (0..3).map(|_| {
            attempt(&db, move |db| async move {
                org_ops::add_team_member(&db, team, other, "member", None)
                    .await
                    .map(drop)
            })
        });
        race(
            "a member of a team",
            &mut wrong,
            held(
                &db,
                team_member::ActiveModel {
                    team_id: Set(team),
                    user_id: Set(other),
                    role: Set("member".to_string()),
                    created_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            members.collect(),
        )
        .await;

        for (what, one_key) in [("an SSH key", true), ("SSH keys of one account", false)] {
            let keys = (0..3).map(|index| {
                let index = if one_key { 0 } else { index };
                let fingerprint = format!("SHA256:{one_key}{word}{index}");
                attempt(&db, move |db| async move {
                    let key = ssh_key::ActiveModel {
                        user_id: Set(founder),
                        title: Set("laptop".to_string()),
                        public_key: Set(format!("ssh-ed25519 {fingerprint}")),
                        fingerprint: Set(fingerprint),
                        created_at: Set(now),
                        ..Default::default()
                    };
                    ssh_key_ops::create(&db, key).await.map(drop)
                })
            });
            race(
                what,
                &mut wrong,
                held(
                    &db,
                    ssh_key::ActiveModel {
                        user_id: Set(founder),
                        title: Set("laptop".to_string()),
                        public_key: Set("ssh-ed25519 held".to_string()),
                        fingerprint: Set(format!("SHA256:{one_key}{word}0")),
                        created_at: Set(now),
                        ..Default::default()
                    },
                )
                .await,
                keys.collect(),
            )
            .await;
        }

        let fingerprint = format!("SHA256:signing{word}");
        let keys = (0..3).map(|_| {
            let fingerprint = fingerprint.clone();
            attempt(&db, move |db| async move {
                let key = commit_signing_key::ActiveModel {
                    user_id: Set(founder),
                    title: Set("laptop".to_string()),
                    kind: Set("ssh".to_string()),
                    public_key: Set(format!("ssh-ed25519 {fingerprint}")),
                    fingerprint: Set(fingerprint),
                    created_at: Set(now),
                    ..Default::default()
                };
                commit_signing_key_ops::create(&db, key).await.map(drop)
            })
        });
        race(
            "a signing key",
            &mut wrong,
            held(
                &db,
                commit_signing_key::ActiveModel {
                    user_id: Set(founder),
                    title: Set("laptop".to_string()),
                    kind: Set("ssh".to_string()),
                    public_key: Set("ssh-ed25519 held".to_string()),
                    fingerprint: Set(fingerprint.clone()),
                    created_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            keys.collect(),
        )
        .await;

        let credential = format!("credential{word}");
        let passkeys = (0..3).map(|_| {
            let credential = credential.clone();
            attempt(&db, move |db| async move {
                passkey_credential_ops::create(&db, founder, &credential, "{}", "key", "localhost")
                    .await?;
                Ok(())
            })
        });
        race(
            "a passkey",
            &mut wrong,
            held(
                &db,
                passkey_credential::ActiveModel {
                    user_id: Set(founder),
                    credential_id: Set(credential.clone()),
                    passkey: Set("{}".to_string()),
                    name: Set("key".to_string()),
                    rp_id: Set(Some("localhost".to_string())),
                    created_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            passkeys.collect(),
        )
        .await;

        let tag = format!("v{round}");
        let releases = (0..3).map(|_| {
            let tag = tag.clone();
            attempt(&db, move |db| async move {
                let row = release::ActiveModel {
                    repo_id: Set(repo),
                    tag_name: Set(tag.clone()),
                    target_commitish: Set("main".to_string()),
                    title: Set(tag),
                    is_draft: Set(false),
                    is_prerelease: Set(false),
                    author_id: Set(Some(founder)),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                };
                release_ops::create(&db, row).await.map(drop)
            })
        });
        race(
            "a release",
            &mut wrong,
            held(
                &db,
                release::ActiveModel {
                    repo_id: Set(repo),
                    tag_name: Set(tag.clone()),
                    target_commitish: Set("main".to_string()),
                    title: Set(tag.clone()),
                    is_draft: Set(false),
                    is_prerelease: Set(false),
                    author_id: Set(Some(founder)),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                },
            )
            .await,
            releases.collect(),
        )
        .await;
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
