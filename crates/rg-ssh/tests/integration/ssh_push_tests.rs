//! Live OpenSSH/Git regression coverage for authenticated SSH push.

use std::path::Path;
use std::process::Command;

use sea_orm::Set;

use crate::common;

fn git(args: &[&str], cwd: Option<&Path>) -> String {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let output = gateway.run(args, cwd).unwrap();
    output.ensure_success().unwrap();
    output.stdout_str().trim().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_key_can_push_and_clone_over_live_ssh() {
    let app_dir = tempfile::tempdir().unwrap();
    let db_path = app_dir.path().join("test.db");
    // Production connect path (WAL + synchronous=NORMAL + busy_timeout), not a
    // bare `Database::connect` on sqlx's DELETE/FULL defaults — same
    // configuration as the server, and ~6x less time in the migration run.
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", db_path.display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();

    let user = rg_db::ops::user_ops::create_user(
        &db,
        "ssh-owner",
        "ssh-owner@example.com",
        "",
        "SSH Owner",
    )
    .await
    .unwrap();
    let repo_root = app_dir.path().join("repos");
    let repo =
        rg_core::repo::service::create_repo(&db, user.id, "ssh-repo", None, true, &repo_root, None)
            .await
            .unwrap();
    let bare_path = repo_root.join("ssh-owner/ssh-repo.git");

    let client_key = app_dir.path().join("client_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&client_key)
        .status()
        .expect("ssh-keygen must be installed for SSH integration tests");
    assert!(keygen.success());
    let public_key = std::fs::read_to_string(client_key.with_extension("pub")).unwrap();
    let public_key = public_key.trim();
    let fingerprint = rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap();
    let ssh_key = rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(user.id),
            title: Set("integration test".to_string()),
            public_key: Set(public_key.to_string()),
            fingerprint: Set(fingerprint),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    let server_config = rg_ssh::SshServerConfig {
        host_key_path: app_dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root: repo_root.clone(),
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    };
    let server = common::spawn_ssh_server(server_config).await;
    let listen_addr = server.addr().to_string();

    let worktree = tempfile::tempdir().unwrap();
    let worktree_arg = worktree.path().to_string_lossy();
    git(&["init", "--initial-branch=main", &worktree_arg], None);
    git(
        &["config", "user.name", "SSH Integration"],
        Some(worktree.path()),
    );
    git(
        &["config", "user.email", "ssh-integration@example.com"],
        Some(worktree.path()),
    );
    std::fs::write(worktree.path().join("README.md"), "pushed over SSH\n").unwrap();
    git(&["add", "."], Some(worktree.path()));
    git(&["commit", "-m", "initial SSH push"], Some(worktree.path()));
    let expected_sha = git(&["rev-parse", "HEAD"], Some(worktree.path()));

    let remote = format!("ssh://git@{}/ssh-owner/ssh-repo.git", listen_addr);
    git(&["remote", "add", "origin", &remote], Some(worktree.path()));
    let ssh_command = format!(
        "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
        client_key.display()
    );
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let pushed = gateway
        .run_with_env(
            &["push", "origin", "main"],
            Some(worktree.path()),
            &[("GIT_SSH_COMMAND", ssh_command.as_str())],
        )
        .unwrap();
    assert!(pushed.success(), "SSH push failed: {}", pushed.stderr_str());
    assert_eq!(
        git(&["rev-parse", "refs/heads/main"], Some(&bare_path)),
        expected_sha
    );

    let clone_parent = tempfile::tempdir().unwrap();
    let clone_path = clone_parent.path().join("clone");
    let clone_arg = clone_path.to_string_lossy();
    let cloned = gateway
        .run_with_env(
            &["clone", &remote, &clone_arg],
            None,
            &[("GIT_SSH_COMMAND", ssh_command.as_str())],
        )
        .unwrap();
    assert!(
        cloned.success(),
        "SSH clone failed: {}",
        cloned.stderr_str()
    );
    assert_eq!(
        std::fs::read_to_string(clone_path.join("README.md")).unwrap(),
        "pushed over SSH\n"
    );

    let used_key = rg_db::ops::ssh_key_ops::find_by_id(&db, ssh_key.id)
        .await
        .unwrap()
        .unwrap();
    assert!(used_key.last_used_at.is_some());
    assert_eq!(repo.owner_id, user.id);

    server.abort();
}

/// A key the instance never registered opens nothing — and the registered key
/// in the same test proves the refusal is a refusal and not a broken fixture.
///
/// This is the branch `auth_publickey` used to be able to skip entirely: while
/// the database handle was an `Option`, its `None` arm answered `Auth::Accept`
/// to any key at all (card_6cb7471a52b2). Nothing constructed that arm, so the
/// hole was never live — but nothing tested the door either, which is how a
/// hole stays invisible. The handle is mandatory now; this asserts what the
/// door actually does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unregistered_key_is_refused_while_the_registered_one_still_works() {
    let app_dir = tempfile::tempdir().unwrap();
    let db_path = app_dir.path().join("test.db");
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", db_path.display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();

    let user = rg_db::ops::user_ops::create_user(
        &db,
        "ssh-owner",
        "ssh-owner@example.com",
        "",
        "SSH Owner",
    )
    .await
    .unwrap();
    let repo_root = app_dir.path().join("repos");
    rg_core::repo::service::create_repo(&db, user.id, "ssh-repo", None, true, &repo_root, None)
        .await
        .unwrap();

    let keygen = |path: &Path| {
        let status = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(path)
            .status()
            .expect("ssh-keygen must be installed for SSH integration tests");
        assert!(status.success());
    };

    let owner_key = app_dir.path().join("owner_ed25519");
    keygen(&owner_key);
    let public_key = std::fs::read_to_string(owner_key.with_extension("pub")).unwrap();
    let public_key = public_key.trim();
    rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(user.id),
            title: Set("integration test".to_string()),
            public_key: Set(public_key.to_string()),
            fingerprint: Set(rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap()),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    // Generated the same way, registered nowhere — the whole difference between
    // the two halves of this test is the missing `ssh_keys` row.
    let stranger_key = app_dir.path().join("stranger_ed25519");
    keygen(&stranger_key);

    let server_config = rg_ssh::SshServerConfig {
        host_key_path: app_dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root: repo_root.clone(),
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    };
    let server = common::spawn_ssh_server(server_config).await;
    let listen_addr = server.addr().to_string();

    // Seed one commit so a successful clone has something to show for itself.
    let worktree = tempfile::tempdir().unwrap();
    let worktree_arg = worktree.path().to_string_lossy();
    git(&["init", "--initial-branch=main", &worktree_arg], None);
    git(
        &["config", "user.name", "SSH Integration"],
        Some(worktree.path()),
    );
    git(
        &["config", "user.email", "ssh-integration@example.com"],
        Some(worktree.path()),
    );
    std::fs::write(worktree.path().join("README.md"), "pushed over SSH\n").unwrap();
    git(&["add", "."], Some(worktree.path()));
    git(&["commit", "-m", "initial SSH push"], Some(worktree.path()));

    let remote = format!("ssh://git@{}/ssh-owner/ssh-repo.git", listen_addr);
    git(&["remote", "add", "origin", &remote], Some(worktree.path()));
    let ssh_command = |key: &Path| {
        format!(
            "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
            key.display()
        )
    };
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let pushed = gateway
        .run_with_env(
            &["push", "origin", "main"],
            Some(worktree.path()),
            &[("GIT_SSH_COMMAND", ssh_command(&owner_key).as_str())],
        )
        .unwrap();
    assert!(pushed.success(), "SSH push failed: {}", pushed.stderr_str());

    // Baseline: the registered key gets in.
    let clone_parent = tempfile::tempdir().unwrap();
    let owner_clone = clone_parent.path().join("owner-clone");
    let owner_clone_arg = owner_clone.to_string_lossy();
    let cloned = gateway
        .run_with_env(
            &["clone", &remote, &owner_clone_arg],
            None,
            &[("GIT_SSH_COMMAND", ssh_command(&owner_key).as_str())],
        )
        .unwrap();
    assert!(
        cloned.success(),
        "the registered key must still clone: {}",
        cloned.stderr_str()
    );
    assert_eq!(
        std::fs::read_to_string(owner_clone.join("README.md")).unwrap(),
        "pushed over SSH\n"
    );

    // The refusal: same repository, same server, an unknown key.
    let stranger_clone = clone_parent.path().join("stranger-clone");
    let stranger_clone_arg = stranger_clone.to_string_lossy();
    let refused = gateway
        .run_with_env(
            &["clone", &remote, &stranger_clone_arg],
            None,
            &[("GIT_SSH_COMMAND", ssh_command(&stranger_key).as_str())],
        )
        .unwrap();
    assert!(
        !refused.success(),
        "an unregistered key must not clone a private repository"
    );
    let stderr = refused.stderr_str().to_lowercase();
    assert!(
        stderr.contains("permission denied") || stderr.contains("publickey"),
        "the refusal must come from SSH authentication, not from something else: {stderr}"
    );
    assert!(
        !stranger_clone.join("README.md").exists(),
        "the refused clone must not have produced a working tree"
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maintenance_mode_rejects_push_but_allows_clone_and_fetch_over_ssh() {
    let app_dir = tempfile::tempdir().unwrap();
    let db_path = app_dir.path().join("test.db");
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", db_path.display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();

    let user = rg_db::ops::user_ops::create_user(
        &db,
        "ssh-maint-owner",
        "ssh-maint-owner@example.com",
        "",
        "SSH Maintenance Owner",
    )
    .await
    .unwrap();
    let repo_root = app_dir.path().join("repos");
    rg_core::repo::service::create_repo(
        &db,
        user.id,
        "ssh-maint-repo",
        None,
        true,
        &repo_root,
        None,
    )
    .await
    .unwrap();
    let bare_path = repo_root.join("ssh-maint-owner/ssh-maint-repo.git");

    let client_key = app_dir.path().join("client_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&client_key)
        .status()
        .expect("ssh-keygen must be installed for SSH integration tests");
    assert!(keygen.success());
    let public_key = std::fs::read_to_string(client_key.with_extension("pub")).unwrap();
    let public_key = public_key.trim();
    let fingerprint = rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap();
    rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(user.id),
            title: Set("maintenance integration test".to_string()),
            public_key: Set(public_key.to_string()),
            fingerprint: Set(fingerprint),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    rg_db::ops::instance_settings_ops::ensure_exists(&db)
        .await
        .unwrap();
    let settings = rg_db::ops::instance_settings_ops::find(&db)
        .await
        .unwrap()
        .expect("the settings row exists");
    rg_db::ops::instance_settings_ops::apply_settings(
        &db,
        settings,
        true,
        None,
        "warning",
        chrono::Utc::now(),
    )
    .await
    .unwrap();

    let server_config = rg_ssh::SshServerConfig {
        host_key_path: app_dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root: repo_root.clone(),
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    };
    let server = common::spawn_ssh_server(server_config).await;
    let listen_addr = server.addr().to_string();

    let remote = format!(
        "ssh://git@{}/ssh-maint-owner/ssh-maint-repo.git",
        listen_addr
    );
    let ssh_command = format!(
        "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
        client_key.display()
    );
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();

    let clone_parent = tempfile::tempdir().unwrap();
    let clone_path = clone_parent.path().join("clone");
    let clone_arg = clone_path.to_string_lossy();
    let cloned = gateway
        .run_with_env(
            &["clone", &remote, &clone_arg],
            None,
            &[("GIT_SSH_COMMAND", ssh_command.as_str())],
        )
        .unwrap();
    assert!(
        cloned.success(),
        "SSH clone must remain available in maintenance mode: {}",
        cloned.stderr_str()
    );
    let fetched = gateway
        .run_with_env(
            &["fetch", "origin"],
            Some(&clone_path),
            &[("GIT_SSH_COMMAND", ssh_command.as_str())],
        )
        .unwrap();
    assert!(
        fetched.success(),
        "SSH fetch must remain available in maintenance mode: {}",
        fetched.stderr_str()
    );

    let worktree = tempfile::tempdir().unwrap();
    let worktree_arg = worktree.path().to_string_lossy();
    git(&["init", "--initial-branch=main", &worktree_arg], None);
    git(
        &["config", "user.name", "SSH Maintenance"],
        Some(worktree.path()),
    );
    git(
        &["config", "user.email", "ssh-maintenance@example.com"],
        Some(worktree.path()),
    );
    std::fs::write(worktree.path().join("README.md"), "should not land\n").unwrap();
    git(&["add", "."], Some(worktree.path()));
    git(
        &["commit", "-m", "push blocked by maintenance"],
        Some(worktree.path()),
    );
    git(&["remote", "add", "origin", &remote], Some(worktree.path()));

    let pushed = gateway
        .run_with_env(
            &["push", "origin", "main"],
            Some(worktree.path()),
            &[("GIT_SSH_COMMAND", ssh_command.as_str())],
        )
        .unwrap();
    assert!(
        !pushed.success(),
        "SSH push succeeded while maintenance mode was enabled"
    );
    let stderr = pushed.stderr_str();
    assert!(
        stderr.contains("maintenance") || stderr.contains("read-only"),
        "SSH push rejection should explain maintenance mode; stderr was: {stderr}"
    );
    assert!(
        !bare_path.join("refs/heads/main").exists(),
        "maintenance-mode SSH push created refs/heads/main"
    );

    server.abort();
}

/// card_3741851bba0b over SSH: a shallow clone writes `shallow <oid>` lines
/// ahead of its commands. The server read the capabilities off that first
/// line — no report-status — and took the boundary commit for a value being
/// written, so a deletion, which sends no pack, left the server waiting for
/// one while git waited for its report.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shallow_clone_pushes_and_deletes_a_branch_over_ssh() {
    let app_dir = tempfile::tempdir().unwrap();
    let db_path = app_dir.path().join("test.db");
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", db_path.display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();

    let user = rg_db::ops::user_ops::create_user(
        &db,
        "ssh-owner",
        "ssh-owner@example.com",
        "",
        "SSH Owner",
    )
    .await
    .unwrap();
    let repo_root = app_dir.path().join("repos");
    rg_core::repo::service::create_repo(&db, user.id, "ssh-repo", None, true, &repo_root, None)
        .await
        .unwrap();
    let bare_path = repo_root.join("ssh-owner/ssh-repo.git");

    let client_key = app_dir.path().join("client_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&client_key)
        .status()
        .expect("ssh-keygen must be installed for SSH integration tests");
    assert!(keygen.success());
    let public_key = std::fs::read_to_string(client_key.with_extension("pub")).unwrap();
    let public_key = public_key.trim();
    rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(user.id),
            title: Set("integration test".to_string()),
            public_key: Set(public_key.to_string()),
            fingerprint: Set(rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap()),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    let server_config = rg_ssh::SshServerConfig {
        host_key_path: app_dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root: repo_root.clone(),
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    };
    let server = common::spawn_ssh_server(server_config).await;
    let listen_addr = server.addr().to_string();

    // Three commits straight into the bare repository, so a depth-1 clone of
    // it is cut short.
    let seed = tempfile::tempdir().unwrap();
    let seed_arg = seed.path().to_string_lossy();
    git(&["init", "--initial-branch=main", &seed_arg], None);
    git(
        &["config", "user.name", "SSH Integration"],
        Some(seed.path()),
    );
    git(
        &["config", "user.email", "ssh-integration@example.com"],
        Some(seed.path()),
    );
    for index in 0..3 {
        std::fs::write(seed.path().join("history.txt"), format!("{index}\n")).unwrap();
        git(&["add", "."], Some(seed.path()));
        git(&["commit", "-q", "-m", "history"], Some(seed.path()));
    }
    let bare_arg = bare_path.to_string_lossy();
    git(&["push", "-q", &bare_arg, "main"], Some(seed.path()));

    let clone_parent = tempfile::tempdir().unwrap();
    let shallow = clone_parent.path().join("shallow");
    let shallow_arg = shallow.to_string_lossy();
    git(
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &format!("file://{bare_arg}"),
            &shallow_arg,
        ],
        None,
    );
    assert!(shallow.join(".git/shallow").is_file());
    let remote = format!("ssh://git@{}/ssh-owner/ssh-repo.git", listen_addr);
    git(&["remote", "set-url", "origin", &remote], Some(&shallow));
    git(&["config", "user.name", "SSH Integration"], Some(&shallow));
    git(
        &["config", "user.email", "ssh-integration@example.com"],
        Some(&shallow),
    );
    std::fs::write(shallow.join("probe.txt"), "probe\n").unwrap();
    git(&["add", "."], Some(&shallow));
    git(&["commit", "-q", "-m", "probe"], Some(&shallow));
    let pushed = git(&["rev-parse", "HEAD"], Some(&shallow));

    let ssh_command = format!(
        "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
        client_key.display()
    );
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let push = |args: &[&str]| {
        gateway
            .run_with_env(
                args,
                Some(&shallow),
                &[("GIT_SSH_COMMAND", ssh_command.as_str())],
            )
            .unwrap()
    };

    let created = push(&["push", "origin", "HEAD:refs/heads/probe"]);
    assert!(
        created.success() && created.stderr_str().contains("[new branch]"),
        "push from a shallow clone: {}",
        created.stderr_str()
    );
    assert_eq!(
        git(&["rev-parse", "refs/heads/probe"], Some(&bare_path)),
        pushed
    );

    let started = std::time::Instant::now();
    let deleted = push(&["push", "origin", "--delete", "probe"]);
    assert!(
        deleted.success() && deleted.stderr_str().contains("[deleted]"),
        "deletion from a shallow clone: {}",
        deleted.stderr_str()
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the deletion waited {:?} for a pack that never comes",
        started.elapsed()
    );
    let probe = gateway
        .run(
            &["rev-parse", "--verify", "-q", "refs/heads/probe"],
            Some(&bare_path),
        )
        .unwrap();
    assert!(!probe.success(), "the deleted branch is still there");

    server.abort();
}

/// card_28f9a52fcd9a, the SSH half: stock git pinned to protocol v0 clones
/// with `--depth` over a live SSH stream and deepens the clone. This is the
/// stateful transport — the shallow update and the negotiation share one
/// conversation, unlike HTTP's request per round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protocol_v0_client_clones_shallow_and_deepens_over_ssh() {
    let app_dir = tempfile::tempdir().unwrap();
    let db = rg_db::connect_with_pool(
        &format!(
            "sqlite://{}?mode=rwc",
            app_dir.path().join("test.db").display()
        ),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let user = rg_db::ops::user_ops::create_user(&db, "v0-ssh", "v0-ssh@example.com", "", "V0")
        .await
        .unwrap();
    let repo_root = app_dir.path().join("repos");
    rg_core::repo::service::create_repo(&db, user.id, "deep", None, true, &repo_root, None)
        .await
        .unwrap();
    let bare_path = repo_root.join("v0-ssh/deep.git");

    let client_key = app_dir.path().join("client_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&client_key)
        .status()
        .expect("ssh-keygen must be installed for SSH integration tests");
    assert!(keygen.success());
    let public_key = std::fs::read_to_string(client_key.with_extension("pub")).unwrap();
    let public_key = public_key.trim();
    rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(user.id),
            title: Set("v0 shallow".to_string()),
            public_key: Set(public_key.to_string()),
            fingerprint: Set(rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap()),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    let server = common::spawn_ssh_server(rg_ssh::SshServerConfig {
        host_key_path: app_dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root: repo_root.clone(),
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    })
    .await;

    let seed = tempfile::tempdir().unwrap();
    let seed_arg = seed.path().to_string_lossy();
    git(&["init", "--initial-branch=main", &seed_arg], None);
    git(&["config", "user.name", "V0 SSH"], Some(seed.path()));
    git(
        &["config", "user.email", "v0-ssh@example.com"],
        Some(seed.path()),
    );
    for index in 0..5 {
        std::fs::write(seed.path().join("history.txt"), format!("{index}\n")).unwrap();
        git(&["add", "."], Some(seed.path()));
        git(&["commit", "-q", "-m", "history"], Some(seed.path()));
    }
    let bare_arg = bare_path.to_string_lossy();
    git(&["push", "-q", &bare_arg, "main"], Some(seed.path()));
    git(
        &[
            "--git-dir",
            &bare_arg,
            "symbolic-ref",
            "HEAD",
            "refs/heads/main",
        ],
        None,
    );

    let ssh_command = format!(
        "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
        client_key.display()
    );
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let v0 = |args: &[&str], cwd: Option<&Path>| {
        let mut full = vec!["-c", "protocol.version=0"];
        full.extend_from_slice(args);
        let output = gateway
            .run_with_env(&full, cwd, &[("GIT_SSH_COMMAND", ssh_command.as_str())])
            .unwrap();
        assert!(
            output.success(),
            "git {full:?} over SSH: {}",
            output.stderr_str()
        );
    };

    let parent = tempfile::tempdir().unwrap();
    let clone = parent.path().join("clone");
    let remote = format!("ssh://git@{}/v0-ssh/deep.git", server.addr());
    v0(
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &remote,
            &clone.to_string_lossy(),
        ],
        None,
    );
    assert!(
        clone.join(".git/shallow").is_file(),
        "the clone is not shallow"
    );
    assert_eq!(git(&["rev-list", "--count", "HEAD"], Some(&clone)), "1");

    v0(&["fetch", "-q", "--deepen", "2"], Some(&clone));
    assert_eq!(git(&["rev-list", "--count", "HEAD"], Some(&clone)), "3");

    v0(&["fetch", "-q", "--unshallow"], Some(&clone));
    assert!(!clone.join(".git/shallow").exists());
    assert_eq!(git(&["rev-list", "--count", "HEAD"], Some(&clone)), "5");

    server.abort();
}

/// A stock client's `pre-push` hook runs after the ref advertisement and before
/// the first command, with the receive-pack channel open and silent — Git LFS
/// uploads every new object from that hook. The idle watchdog used to count
/// that silence as a slow drip: on one instance 14 of 20 LFS pushes died
/// exactly `git_idle_timeout_secs` after they started, objects already uploaded
/// (card_627912af0312). Here the hook outlasts a 2 s idle window by 3 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pre_push_hook_longer_than_the_idle_window_does_not_kill_the_push() {
    let app_dir = tempfile::tempdir().unwrap();
    let db_path = app_dir.path().join("test.db");
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", db_path.display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();

    let user =
        rg_db::ops::user_ops::create_user(&db, "hook-owner", "hook-owner@example.com", "", "Hook")
            .await
            .unwrap();
    let repo_root = app_dir.path().join("repos");
    rg_core::repo::service::create_repo(&db, user.id, "hook-repo", None, true, &repo_root, None)
        .await
        .unwrap();
    let bare_path = repo_root.join("hook-owner/hook-repo.git");

    let client_key = app_dir.path().join("client_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&client_key)
        .status()
        .expect("ssh-keygen must be installed for SSH integration tests");
    assert!(keygen.success());
    let public_key = std::fs::read_to_string(client_key.with_extension("pub")).unwrap();
    let public_key = public_key.trim();
    rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(user.id),
            title: Set("pre-push hook test".to_string()),
            public_key: Set(public_key.to_string()),
            fingerprint: Set(rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap()),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    let server = common::spawn_ssh_server(rg_ssh::SshServerConfig {
        host_key_path: app_dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root: repo_root.clone(),
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 2,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    })
    .await;

    let worktree = tempfile::tempdir().unwrap();
    git(
        &[
            "init",
            "--initial-branch=main",
            &worktree.path().to_string_lossy(),
        ],
        None,
    );
    git(&["config", "user.name", "Hook"], Some(worktree.path()));
    git(
        &["config", "user.email", "hook@example.com"],
        Some(worktree.path()),
    );
    std::fs::write(worktree.path().join("README.md"), "slow hook\n").unwrap();
    git(&["add", "."], Some(worktree.path()));
    git(
        &["commit", "-m", "pushed past a slow hook"],
        Some(worktree.path()),
    );
    let expected_sha = git(&["rev-parse", "HEAD"], Some(worktree.path()));

    // What `git lfs pre-push` looks like from the server: nothing, for longer
    // than the idle window.
    let hook = worktree.path().join(".git/hooks/pre-push");
    std::fs::write(&hook, "#!/bin/sh\nsleep 5\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let remote = format!("ssh://git@{}/hook-owner/hook-repo.git", server.addr());
    git(&["remote", "add", "origin", &remote], Some(worktree.path()));
    let ssh_command = format!(
        "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
        client_key.display()
    );
    // The plain gateway disarms the host's configuration but leaves the
    // repository's own hooks alone (only `invocation::local` pins
    // `core.hooksPath`), so this hook runs. The elapsed-time check proves it did.
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let started = std::time::Instant::now();
    let pushed = gateway
        .run_with_env(
            &["push", "origin", "main"],
            Some(worktree.path()),
            &[("GIT_SSH_COMMAND", ssh_command.as_str())],
        )
        .unwrap();
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(5),
        "the hook must actually have held the channel silent past the idle window"
    );
    assert!(
        pushed.success(),
        "SSH push behind a slow pre-push hook failed: {}",
        pushed.stderr_str()
    );
    assert_eq!(
        git(&["rev-parse", "refs/heads/main"], Some(&bare_path)),
        expected_sha
    );

    server.abort();
}

/// One private repository served over SSH to the holder of `key`, and the
/// working tree its history comes from.
struct ServedRepository {
    server: common::TestSshServer,
    remote_path: String,
    bare: std::path::PathBuf,
    key: std::path::PathBuf,
    seed: tempfile::TempDir,
    _app_dir: tempfile::TempDir,
}

impl ServedRepository {
    async fn start(owner: &str, git_idle_timeout_secs: u64) -> Self {
        let app_dir = tempfile::tempdir().unwrap();
        let db = rg_db::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                app_dir.path().join("test.db").display()
            ),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            2,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let email = format!("{owner}@example.com");
        let user = rg_db::ops::user_ops::create_user(&db, owner, &email, "", "SSH")
            .await
            .unwrap();
        let repo_root = app_dir.path().join("repos");
        rg_core::repo::service::create_repo(&db, user.id, "deep", None, true, &repo_root, None)
            .await
            .unwrap();
        let bare = repo_root.join(owner).join("deep.git");
        git(&["symbolic-ref", "HEAD", "refs/heads/main"], Some(&bare));

        let key = app_dir.path().join("client_ed25519");
        let keygen = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .status()
            .expect("ssh-keygen must be installed for SSH integration tests");
        assert!(keygen.success());
        let public_key = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        let public_key = public_key.trim();
        rg_db::ops::ssh_key_ops::create(
            &db,
            rg_db::entities::ssh_key::ActiveModel {
                id: sea_orm::NotSet,
                user_id: Set(user.id),
                title: Set("client".to_string()),
                public_key: Set(public_key.to_string()),
                fingerprint: Set(
                    rg_core::auth::ssh_key::fingerprint_from_openssh(public_key).unwrap()
                ),
                created_at: Set(chrono::Utc::now()),
                last_used_at: Set(None),
            },
        )
        .await
        .unwrap();

        let server = common::spawn_ssh_server(rg_ssh::SshServerConfig {
            host_key_path: app_dir.path().join("host_ed25519"),
            listen_addr: "127.0.0.1:0".to_string(),
            repo_root,
            db: db.clone(),
            db_write: db,
            instance_settings: Default::default(),
            git_stream_timeout_secs: 300,
            git_idle_timeout_secs,
            post_push: None,
            lfs: None,
            storage_limits: Default::default(),
            shutdown: None,
            shutdown_grace_secs: 5,
        })
        .await;

        let seed = tempfile::tempdir().unwrap();
        git(&["init", "-q", "--initial-branch=main"], Some(seed.path()));
        git(&["config", "user.name", "SSH"], Some(seed.path()));
        git(&["config", "user.email", &email], Some(seed.path()));
        Self {
            server,
            remote_path: format!("/{owner}/deep.git"),
            bare,
            key,
            seed,
            _app_dir: app_dir,
        }
    }

    fn commit_all(&self, message: &str) -> String {
        git(&["add", "-A"], Some(self.seed.path()));
        git(&["commit", "-q", "-m", message], Some(self.seed.path()));
        git(&["rev-parse", "HEAD"], Some(self.seed.path()))
    }

    /// Straight into the bare repository: the server is not what is under test.
    fn seed_server(&self) {
        let bare = self.bare.to_string_lossy();
        git(&["push", "-q", &bare, "main"], Some(self.seed.path()));
    }

    fn ssh_options(&self) -> Vec<String> {
        let key = self.key.to_string_lossy();
        [
            "-i",
            key.as_ref(),
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "BatchMode=yes",
        ]
        .map(str::to_string)
        .to_vec()
    }

    /// Stock git over SSH, pinned to one protocol version.
    fn client(&self, version: &str, args: &[&str], cwd: Option<&Path>) {
        let protocol = format!("protocol.version={version}");
        let mut full = vec!["-c", protocol.as_str()];
        full.extend_from_slice(args);
        let command = format!("ssh {}", self.ssh_options().join(" "));
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run_with_env(&full, cwd, &[("GIT_SSH_COMMAND", command.as_str())])
            .unwrap();
        assert!(
            output.success(),
            "git {full:?} over SSH: {}",
            output.stderr_str()
        );
    }
}

/// card_80b5f1376c21, the SSH half: a shallow clone goes on pulling after the
/// server packed its repository with a bitmap — see
/// `a_shallow_clone_pulls_after_the_server_repacks` over HTTP.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shallow_clone_pulls_over_ssh_after_the_server_repacks() {
    let served = ServedRepository::start("ssh-shallow-gc", 30).await;
    let old = (0..2000).map(|n| format!("{n}\n")).collect::<String>();
    let old_file = served.seed.path().join("old.txt");
    std::fs::write(&old_file, &old).unwrap();
    served.commit_all("add the file");
    std::fs::remove_file(&old_file).unwrap();
    std::fs::write(served.seed.path().join("kept.txt"), "one\n").unwrap();
    served.commit_all("remove the file");
    std::fs::write(served.seed.path().join("kept.txt"), "two\n").unwrap();
    served.commit_all("go on");
    served.seed_server();

    let parent = tempfile::tempdir().unwrap();
    let remote = format!("ssh://git@{}{}", served.server.addr(), served.remote_path);
    let clones = ["0", "2"].map(|version| {
        let clone = parent.path().join(format!("clone-v{version}"));
        let target = clone.to_string_lossy();
        served.client(
            version,
            &["clone", "-q", "--depth", "1", &remote, &target],
            None,
        );
        assert!(clone.join(".git/shallow").is_file(), "not a shallow clone");
        (version, clone)
    });

    std::fs::write(&old_file, &old).unwrap();
    let tip = served.commit_all("bring the file back");
    served.seed_server();
    git(&["gc", "-q"], Some(&served.bare));

    for (version, clone) in &clones {
        served.client(version, &["pull", "-q", "--ff-only"], Some(clone));
        assert_eq!(git(&["rev-parse", "HEAD"], Some(clone)), tip, "v{version}");
        assert_eq!(
            std::fs::read_to_string(clone.join("old.txt")).unwrap(),
            old,
            "v{version}"
        );
        git(&["fsck"], Some(clone));
    }

    served.server.abort();
}

/// card_dde22bd0ba2f: a client that sends its pack and waits for the report
/// with its side of the channel still open — JGit does — used to get nothing:
/// the server waited for the end of the stream until the idle watchdog killed
/// the push. The `ssh` here keeps its input open until the answer is in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_is_answered_while_the_client_keeps_the_channel_open() {
    use std::io::{Read, Write};

    let served = ServedRepository::start("ssh-held-open", 30).await;
    std::fs::write(served.seed.path().join("file.txt"), "content\n").unwrap();
    let tip = served.commit_all("first");
    let pack = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(
            &["pack-objects", "--all", "--stdout"],
            Some(served.seed.path()),
        )
        .unwrap();
    pack.ensure_success().unwrap();

    let command = format!("{} {tip} refs/heads/main\0report-status\n", "0".repeat(40));
    let mut request = format!("{:04x}{command}0000", command.len() + 4).into_bytes();
    request.extend_from_slice(&pack.stdout);

    let (host, port) = served.server.addr().rsplit_once(':').unwrap();
    let mut ssh = Command::new("ssh")
        .args(served.ssh_options())
        .args(["-p", port, &format!("git@{host}")])
        .arg(format!("git-receive-pack '{}'", served.remote_path))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("ssh must be installed for SSH integration tests");
    let mut input = ssh.stdin.take().unwrap();
    let mut output = ssh.stdout.take().unwrap();
    input.write_all(&request).unwrap();
    input.flush().unwrap();

    let (answered, answer) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).unwrap();
        // The test may have given up already.
        answered.send(bytes).ok();
    });
    // Well under the 30 s idle window that used to end such a push.
    let answer = answer.recv_timeout(std::time::Duration::from_secs(15));
    drop(input);
    if answer.is_err() {
        ssh.kill().unwrap();
    }
    ssh.wait().unwrap();
    reader.join().unwrap();

    let answer = answer.expect("the push must be answered while the channel is open");
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.contains("unpack ok"), "{answer}");
    assert!(answer.contains("ok refs/heads/main"), "{answer}");
    assert_eq!(
        git(&["rev-parse", "refs/heads/main"], Some(&served.bare)),
        tip
    );

    served.server.abort();
}
