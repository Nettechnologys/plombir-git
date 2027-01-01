//! Subcommand handlers dispatched from `main`, one `cmd_*` per CLI subcommand
//! (excluding `serve` and `runner`, which live in their own modules).

use std::path::{Path, PathBuf};

use anyhow::Context;
use tracing_subscriber::EnvFilter;

use crate::admin;
use crate::cli::{Commands, PackageCmd, StateCreationContract};
use crate::config;
use crate::dbconn;
use crate::repo_root;

/// Basic stderr logging used by the one-shot subcommands (and by the deprecated
/// `runner` alias, whose delegate reports through `tracing`).
pub(crate) fn init_cli_logging() {
    if let Err(error) = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .try_init()
    {
        tracing::debug!(%error, "CLI logging subscriber is already initialized");
    }
}

/// Configuration loaded once at the process boundary for a one-shot command
/// that creates server-owned state.
pub(crate) struct StateWriterConfig(Option<config::ConfigFile>);

impl StateWriterConfig {
    pub(crate) fn as_ref(&self) -> Option<&config::ConfigFile> {
        self.0.as_ref()
    }
}

/// Install `[server].state_permissions` before a one-shot command performs its
/// first state-creating operation.
///
/// The command classification lives on [`Commands`] as an exhaustive match, so
/// a newly added subcommand cannot silently inherit ambient permissions. The
/// loaded config is returned and reused by the handler; policy and paths cannot
/// come from two different reads if the file changes during the invocation.
pub(crate) fn prepare_state_writer(
    command: &Commands,
) -> anyhow::Result<Option<StateWriterConfig>> {
    let StateCreationContract::ServerOwned {
        config: config_path,
    } = command.state_creation_contract()
    else {
        return Ok(None);
    };

    init_cli_logging();
    let cfg = config::load_optional_config_file(config_path)?;
    let permissions = config::resolve_state_permissions(cfg.as_ref());
    permissions.install();
    tracing::info!(
        state_permissions = %permissions,
        umask = %format!("{:04o}", permissions.umask()),
        regular_file_mode = %format!("{:04o}", permissions.regular_file_mode()),
        directory_mode = %format!("{:04o}", permissions.directory_mode()),
        "Installed the process-wide creation policy for one-shot server-owned state"
    );
    Ok(Some(StateWriterConfig(cfg)))
}

/// Resolve `--db-url` against `--config` for commands whose explicit output is
/// operator-owned and therefore must not install the server-state policy.
fn resolve_db_url(db_url: Option<String>, config: Option<String>) -> anyhow::Result<String> {
    let cfg = config::load_optional_config_file(config.as_deref())?;
    Ok(config::resolve_db_url(db_url, cfg.as_ref()))
}

/// `plombir-git migrate` — run pending database migrations and exit.
pub(crate) async fn cmd_migrate(
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
) -> anyhow::Result<()> {
    init_cli_logging();

    let db_url = config::resolve_db_url(db_url, cfg);
    tracing::info!(
        "Connecting to database: {}",
        rg_db::redact_database_url(&db_url)
    );
    // `migrate` takes no `--repo-root`; the root it checks is the one `serve`
    // given the same config file would serve from.
    let repo_root = std::path::PathBuf::from(config::resolve_repo_root(None, cfg));
    let db = dbconn::connect_offline_migration(
        &db_url,
        "plombir-git migrate",
        // The one command whose job includes standing an instance up. It still
        // says so out loud when it creates one, because "installed a second,
        // empty database" and "upgraded the real one" print the same success
        // line otherwise (card_8baddb74fa82).
        dbconn::MissingDatabase::CreateForANewInstance {
            repo_root: &repo_root,
        },
    )
    .await?;
    tracing::info!("Running database migrations...");
    rg_db::run_migrations(db.connection()).await?;
    db.close().await;
    tracing::info!("Migrations complete ✅");
    Ok(())
}

/// `plombir-git gen-secret` — print a fresh JWT secret to stdout.
pub(crate) fn cmd_gen_secret() {
    // Print only the secret to stdout so it can be captured directly,
    // e.g. PLOMBIR_GIT_JWT_SECRET="$(plombir-git gen-secret)".
    println!("{}", admin::generate_jwt_secret());
}

/// `plombir-git create-admin` — the host-side way to the first administrator.
///
/// Security audit finding #13: the first registration on an empty instance
/// becomes its administrator, so until the setup token existed the first start
/// was a race against whoever reached the port first. The token closes the
/// race over HTTP; this command is the other door, for the operator who has the
/// database in hand and no browser. It also promotes an existing account, which
/// is what an instance whose only administrator left needs.
///
/// The password is never an argument: `ps` shows argv to every account on the
/// host for as long as the process runs. It is read from the terminal with echo
/// off, or from stdin for scripts (`--password-stdin`).
///
/// The setup token file is not touched here: the running server owns it, and
/// retires it the next time it finds the user table no longer empty.
pub(crate) async fn cmd_create_admin(
    username: String,
    email: Option<String>,
    password_stdin: bool,
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
) -> anyhow::Result<()> {
    use rg_core::user::account::AdminBootstrap;

    init_cli_logging();
    let db_url = config::resolve_db_url(db_url, cfg);
    // An ordinary pool, on purpose: this writes one row through one statement
    // (an insert, or the admin flag on an existing row), and the usual moment
    // to run it is while the server is up and waiting for its first account.
    let db = dbconn::connect_online(
        &db_url,
        "plombir-git create-admin",
        dbconn::OnlineAccess::SingleRowWrite,
    )
    .await?;

    let outcome = create_admin_of(&db, &username, email.as_deref(), || {
        read_new_password(password_stdin)
    })
    .await?;
    match outcome {
        AdminBootstrap::Created => println!("created instance administrator '{username}'"),
        AdminBootstrap::Promoted => println!("promoted '{username}' to instance administrator"),
        AdminBootstrap::AlreadyAdmin => {
            println!("'{username}' is an instance administrator already; nothing changed")
        }
    }
    Ok(())
}

/// The work of [`cmd_create_admin`] on an open database. `password` is asked
/// only when an account is created: promoting one keeps its own.
pub(crate) async fn create_admin_of(
    db: &rg_db::DatabaseConnection,
    username: &str,
    email: Option<&str>,
    password: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<rg_core::user::account::AdminBootstrap> {
    use rg_core::user::account::{self, AdminBootstrap};

    let existing = rg_db::ops::user_ops::find_by_username(db, username)
        .await
        .context("look the account up")?;
    let (outcome, user_id, action) = match existing {
        Some(user) => {
            let user_id = user.id;
            let outcome = account::promote_to_admin(db, user, email).await?;
            (outcome, user_id, "admin.update_user")
        }
        None => {
            let email = email.ok_or_else(|| {
                anyhow::anyhow!(
                    "no account named `{username}`: pass --email to create it as a new administrator"
                )
            })?;
            let password = password()?;
            let user = account::create_admin_account(db, username, email, &password).await?;
            (AdminBootstrap::Created, user.id, "admin.create_user")
        }
    };
    if outcome != AdminBootstrap::AlreadyAdmin {
        // The same rows the HTTP doors write, with no actor — the honest
        // encoding for a shell — and `via: "cli"` so a review can tell them
        // apart.
        rg_core::audit::record(
            db,
            &rg_core::audit::AuditActor::none(),
            action,
            Some("user"),
            Some(user_id),
            Some(username),
            None,
            Some(serde_json::json!({ "is_admin": true, "via": "cli" })),
        )
        .await;
    }
    Ok(outcome)
}

/// The password for a new account: the first line of stdin, or two matching
/// entries typed at the terminal with echo off.
fn read_new_password(from_stdin: bool) -> anyhow::Result<String> {
    use std::io::{BufRead, Write};

    if from_stdin {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .context("read the password from stdin")?;
        let password = line.trim_end_matches(['\r', '\n']).to_owned();
        anyhow::ensure!(
            !password.is_empty(),
            "--password-stdin: standard input held no password"
        );
        return Ok(password);
    }

    let mut stderr = std::io::stderr();
    write!(stderr, "Password for the new administrator: ")?;
    stderr.flush()?;
    let first = read_line_without_echo()?;
    write!(stderr, "Repeat the password: ")?;
    stderr.flush()?;
    let second = read_line_without_echo()?;
    anyhow::ensure!(first == second, "the two passwords differ; nothing created");
    anyhow::ensure!(!first.is_empty(), "an empty password; nothing created");
    Ok(first)
}

/// One line from the terminal with echo switched off for its duration. Falls
/// back to a plain read when stdin is not a terminal, which is the
/// `--password-stdin` case spelled without the flag.
fn read_line_without_echo() -> anyhow::Result<String> {
    use std::io::BufRead;

    #[cfg(unix)]
    let restore = {
        use std::os::unix::io::AsRawFd;
        let fd = std::io::stdin().as_raw_fd();
        // SAFETY: `termios` is plain data; both calls take a valid fd and a
        // pointer to this stack value, and the result is checked.
        let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } == 0 {
            let original = unsafe { original.assume_init() };
            let mut quiet = original;
            quiet.c_lflag &= !libc::ECHO;
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) } == 0 {
                Some((fd, original))
            } else {
                None
            }
        } else {
            None
        }
    };

    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line);

    #[cfg(unix)]
    if let Some((fd, original)) = restore {
        // SAFETY: restoring the attributes read above on the same fd.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
        eprintln!();
    }

    read.context("read the password from the terminal")?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// What a command that opens stored secrets was told about the keys on its
/// command line. `encryption_key` is `--old` for `rotate-encryption-key`.
#[derive(Default)]
pub(crate) struct KeyArgs {
    pub(crate) jwt_secret: Option<String>,
    pub(crate) encryption_key: Option<String>,
    pub(crate) host_key: Option<String>,
}

impl KeyArgs {
    /// The key the server of this deployment opens the database with.
    fn resolve(
        self,
        cfg: Option<&config::ConfigFile>,
    ) -> anyhow::Result<crate::serve::AuthSecrets> {
        let key_file = config::resolve_encryption_key_file(cfg, self.host_key.as_deref());
        crate::serve::resolve_auth_secrets(cfg, self.jwt_secret, self.encryption_key, &key_file)
    }
}

/// Open the database for an instance-key command and prove the configured
/// encryption key opens it.
///
/// An ordinary pool, unlike `rotate-encryption-key`: see
/// [`dbconn::OnlineAccess::ShortKeyTransaction`]. And it has to work against
/// a running server — that is where a compromised key is rotated. Only
/// `rotate-encryption-key` is kept out, for as long as the returned place is
/// held: a key sealed here in the meantime would open with neither secret.
async fn open_instance_key_db(
    command: &'static str,
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
    keys: KeyArgs,
) -> anyhow::Result<(
    rg_db::DatabaseConnection,
    String,
    Option<rg_db::server_presence::ServerPresence>,
)> {
    let db_url = config::resolve_db_url(db_url, cfg);
    let secrets = keys.resolve(cfg)?;
    let db =
        dbconn::connect_online(&db_url, command, dbconn::OnlineAccess::ShortKeyTransaction).await?;
    let place = rg_db::server_presence::announce(&db).await?;
    rg_core::auth::key_check::verify_encryption_key(&db, &secrets.encryption_key)
        .await
        .with_context(|| secrets.key_context())?;
    Ok((db, secrets.encryption_key, place))
}

fn describe_instance_key(key: &rg_core::auth::instance_key::PublicKey) -> String {
    let mut line = format!(
        "{}  {}  {}  created {}",
        key.kid,
        key.status.as_str(),
        key.origin.as_str(),
        key.created_at.to_rfc3339()
    );
    if let Some(at) = key.retired_at {
        line.push_str(&format!("  retired {}", at.to_rfc3339()));
    }
    if let Some(at) = key.revoked_at {
        line.push_str(&format!("  revoked {}", at.to_rfc3339()));
    }
    line
}

/// `plombir-git rotate-instance-key --reason routine|compromised --yes`.
///
/// Replaces the active signing key. A running server picks the new key up
/// within `instance_key::CACHE_TTL`; no restart.
pub(crate) async fn cmd_rotate_instance_key(
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
    keys: KeyArgs,
    reason: crate::cli::InstanceKeyRotationReason,
    yes: bool,
) -> anyhow::Result<()> {
    use rg_core::auth::instance_key::RotationReason;
    init_cli_logging();
    let (db, encryption_key, _place) =
        open_instance_key_db("plombir-git rotate-instance-key", db_url, cfg, keys).await?;
    let reason = match reason {
        crate::cli::InstanceKeyRotationReason::Routine => RotationReason::Routine,
        crate::cli::InstanceKeyRotationReason::Compromised => RotationReason::Compromised,
    };

    if !yes {
        let ring = rg_core::auth::instance_key::load(&db, &encryption_key).await?;
        let current = ring
            .find(ring.active().kid())
            .map(describe_instance_key)
            .unwrap_or_default();
        let effect = match reason {
            RotationReason::Routine => {
                "The current key is retired: what it signed keeps verifying on this server, and \
                 it stays in /api/v1/ci/oidc/jwks for 10 minutes so CI tokens it signed can \
                 still be checked."
            }
            RotationReason::Compromised => {
                "The current key is revoked: it leaves /api/v1/ci/oidc/jwks at once and every \
                 attestation it signed is reported as signed by a revoked key. Ask relying \
                 parties to refetch the JWKS."
            }
        };
        anyhow::bail!(
            "refusing to rotate the instance signing key without --yes.\n\
             \n\
             Current key: {current}\n\
             \n\
             {effect} A new random key signs from then on; a running server switches within \
             30 seconds."
        );
    }

    let rotation = rg_core::auth::instance_key::rotate(&db, &encryption_key, reason).await?;
    println!("{}", rotation.key.kid());
    tracing::warn!(
        previous_kid = %rotation.previous_kid,
        kid = %rotation.key.kid(),
        reason = ?reason,
        "instance signing key rotated; running servers switch within 30 seconds"
    );
    Ok(())
}

/// `plombir-git revoke-instance-key <kid> --yes` — revoke a retired key.
pub(crate) async fn cmd_revoke_instance_key(
    kid: String,
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
    keys: KeyArgs,
    yes: bool,
) -> anyhow::Result<()> {
    init_cli_logging();
    let (db, encryption_key, _place) =
        open_instance_key_db("plombir-git revoke-instance-key", db_url, cfg, keys).await?;
    if !yes {
        let ring = rg_core::auth::instance_key::load(&db, &encryption_key).await?;
        let key = ring
            .find(&kid.trim().to_ascii_lowercase())
            .map(describe_instance_key)
            .unwrap_or_else(|| format!("{kid} (not recorded on this instance)"));
        anyhow::bail!(
            "refusing to revoke an instance signing key without --yes.\n\
             \n\
             Key: {key}\n\
             \n\
             Revocation cannot be undone: the key leaves /api/v1/ci/oidc/jwks within 30 \
             seconds and every attestation it signed is reported as signed by a revoked key. \
             Re-sign the assets that still need an attestation."
        );
    }
    rg_core::auth::instance_key::revoke(&db, &encryption_key, &kid).await?;
    println!("{} revoked", kid.trim().to_ascii_lowercase());
    Ok(())
}

/// `plombir-git instance-key-status` — every key with its status and origin.
pub(crate) async fn cmd_instance_key_status(
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
    keys: KeyArgs,
) -> anyhow::Result<()> {
    init_cli_logging();
    let (db, encryption_key, _place) =
        open_instance_key_db("plombir-git instance-key-status", db_url, cfg, keys).await?;
    let ring = rg_core::auth::instance_key::load(&db, &encryption_key).await?;
    for key in ring.keys() {
        println!("{}", describe_instance_key(key));
    }
    Ok(())
}

/// `plombir-git reset-mfa <username>` — take every second factor off one
/// account, from the shell.
///
/// The operator's door for what `POST /admin/users/{id}/mfa/reset` cannot
/// reach: the instance whose only administrator is the account locked out.
/// Same `rg_core::user::account::reset_mfa`, same `admin.reset_mfa` journal
/// row — with no actor, the honest encoding for a shell, and `via: "cli"` so
/// a review can tell the two doors apart.
pub(crate) async fn cmd_reset_mfa(
    username: String,
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
) -> anyhow::Result<()> {
    init_cli_logging();
    let db_url = config::resolve_db_url(db_url, cfg);
    // On the ordinary pool: this is the live handler's work, a few short row
    // writes, and demanding a stopped server would keep the one administrator
    // who needs it waiting on an outage.
    let db = dbconn::connect_online(
        &db_url,
        "plombir-git reset-mfa",
        dbconn::OnlineAccess::SameWorkAsALiveHandler,
    )
    .await?;
    let reset = reset_mfa_of(&db, &username).await?;
    println!(
        "Second factors removed from `{}` (id {}): {}{} passkey(s). Every session is \
         signed out; the account signs in with its password, or its provider, until its \
         owner enrols again.",
        reset.user.username,
        reset.user.id,
        if reset.totp_removed {
            "the authenticator and its unused backup codes, "
        } else {
            ""
        },
        reset.passkeys_removed,
    );
    Ok(())
}

/// The work of [`cmd_reset_mfa`] on an open database.
pub(crate) async fn reset_mfa_of(
    db: &rg_db::DatabaseConnection,
    username: &str,
) -> anyhow::Result<rg_core::user::account::SecondFactorReset> {
    let user = rg_db::ops::user_ops::find_by_username(db, username)
        .await
        .context("look the account up")?
        .ok_or_else(|| anyhow::anyhow!("no account named `{username}`"))?;
    let reset = rg_core::user::account::reset_mfa(db, None, user.id)
        .await
        .with_context(|| format!("reset the second factors of `{username}`"))?;
    rg_core::audit::record(
        db,
        &rg_core::audit::AuditActor::none(),
        "admin.reset_mfa",
        Some("user"),
        Some(reset.user.id),
        Some(&reset.user.username),
        None,
        Some(serde_json::json!({
            "totp_removed": reset.totp_removed,
            "passkeys_removed": reset.passkeys_removed,
            "sessions_revoked": true,
            "via": "cli",
        })),
    )
    .await;
    Ok(reset)
}

/// `plombir-git set-org-owner <org> <username>` — give an organization a person
/// who can manage it.
///
/// Every change of a membership asks for an owner who is signed in, so one
/// whose owners are bots or blocked accounts could only be helped by editing
/// the database (card_2c68bc8dbffa).
pub(crate) async fn cmd_set_org_owner(
    org: String,
    username: String,
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
) -> anyhow::Result<()> {
    init_cli_logging();
    let db_url = config::resolve_db_url(db_url, cfg);
    let db = dbconn::connect_online(
        &db_url,
        "plombir-git set-org-owner",
        dbconn::OnlineAccess::SameWorkAsALiveHandler,
    )
    .await?;
    set_org_owner_of(&db, &org, &username).await?;
    println!("`{username}` is an owner of the organization `{org}`.");
    Ok(())
}

/// The work of [`cmd_set_org_owner`] on an open database.
pub(crate) async fn set_org_owner_of(
    db: &rg_db::DatabaseConnection,
    org: &str,
    username: &str,
) -> anyhow::Result<()> {
    use rg_db::ops::org_ops::AssignOrgOwnerOutcome;

    let user = rg_db::ops::user_ops::find_by_username(db, username)
        .await
        .context("look the account up")?
        .ok_or_else(|| anyhow::anyhow!("no account named `{username}`"))?;
    let organization = rg_db::ops::org_ops::find_active_org_by_name(db, org)
        .await
        .context("look the organization up")?
        .ok_or_else(|| anyhow::anyhow!("no organization named `{org}`"))?;
    let was = match rg_db::ops::org_ops::assign_org_owner(db, organization.id, user.id).await? {
        AssignOrgOwnerOutcome::Assigned { was } => was,
        AssignOrgOwnerOutcome::AlreadyOwner => {
            anyhow::bail!("`{username}` already is an owner of `{org}`")
        }
        AssignOrgOwnerOutcome::NoOrganization => anyhow::bail!("no organization named `{org}`"),
        AssignOrgOwnerOutcome::NoAccount => anyhow::bail!("no account named `{username}`"),
        AssignOrgOwnerOutcome::Bot => {
            anyhow::bail!("`{username}` is a bot; an organization is managed by a person")
        }
        AssignOrgOwnerOutcome::Inactive => {
            anyhow::bail!("`{username}` is blocked and could not sign in to manage `{org}`")
        }
    };
    rg_core::audit::record(
        db,
        &rg_core::audit::AuditActor::none(),
        "admin.set_org_owner",
        Some("org"),
        Some(organization.id),
        Some(&organization.name),
        None,
        Some(serde_json::json!({
            "user_id": user.id,
            "username": user.username,
            "previous_role": was,
            "via": "cli",
        })),
    )
    .await;
    Ok(())
}

/// `plombir-git disable-maintenance` — end maintenance mode without a session.
///
/// The mode is turned off by an administrator who is signed in. When none can
/// sign in — a lost second factor, a directory that is down — this is the way
/// out that does not edit the database by hand (card_87f5f7b8ea29).
pub(crate) async fn cmd_disable_maintenance(
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
) -> anyhow::Result<()> {
    init_cli_logging();
    let db_url = config::resolve_db_url(db_url, cfg);
    // On the ordinary pool: `PATCH /admin/settings` does the same, and the
    // server this is for is running.
    let db = dbconn::connect_online(
        &db_url,
        "plombir-git disable-maintenance",
        dbconn::OnlineAccess::SameWorkAsALiveHandler,
    )
    .await?;
    if disable_maintenance_of(&db).await? {
        println!("maintenance mode is off; a running server notices within 10 seconds");
    } else {
        println!("maintenance mode was off already; nothing changed");
    }
    Ok(())
}

/// The work of [`cmd_disable_maintenance`] on an open database: whether the
/// mode was on.
pub(crate) async fn disable_maintenance_of(db: &rg_db::DatabaseConnection) -> anyhow::Result<bool> {
    let change = rg_core::instance::InstanceSettingsCache::default()
        .update(db, |settings| settings.maintenance_mode = false)
        .await
        .context("turn maintenance mode off")?;
    if change.previous == change.current {
        return Ok(false);
    }
    rg_core::audit::record(
        db,
        &rg_core::audit::AuditActor::none(),
        "admin.update_settings",
        Some("instance_settings"),
        None,
        None,
        None,
        Some(serde_json::json!({
            "before": &change.previous,
            "after": &change.current,
            "via": "cli",
        })),
    )
    .await;
    Ok(true)
}

/// `plombir-git rotate-encryption-key` — move every at-rest secret onto a new
/// at-rest encryption key.
///
/// The missing half of card_d740512de0a8. Splitting `encryption_key` out of
/// `jwt_secret` made rotating the *signing* secret safe, and the startup
/// preflight made a wrong encryption key loud — but the encryption key itself
/// still had no way out: the README told operators to treat it as permanent for
/// the life of the database, which for a leaked key means wiping every
/// encrypted value and re-enrolling MFA for everyone by hand.
pub(crate) async fn cmd_rotate_encryption_key(
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
    keys: KeyArgs,
    new: String,
    dry_run: bool,
    yes: bool,
) -> anyhow::Result<()> {
    init_cli_logging();

    let db_url = config::resolve_db_url(db_url, cfg);

    // Without --old, "the key this database is encrypted with" is whatever this
    // deployment resolves today — the same chain `serve` uses, so the default is
    // right on every instance that has not already changed its config.
    let (old_key, taken_from) = match keys.encryption_key {
        Some(explicit) => (
            explicit,
            "the current key is the one given with --old".to_owned(),
        ),
        None => {
            let secrets = keys.resolve(cfg)?;
            let taken_from = secrets.key_context();
            (secrets.encryption_key, taken_from)
        }
    };
    admin::validate_signing_secret(&new, "--new")?;

    if !dry_run && !yes {
        anyhow::bail!(
            "refusing to re-encrypt the database without --yes.\n\
             \n\
             Run it with --dry-run first: that reports, per column, how many stored values \
             the old key opens and how many it does not, and writes nothing. Then re-run \
             with --yes — and keep the old key until the server has started under the new \
             one, because it is what opens any value this pass could not."
        );
    }

    // Same contract as `rebuild-fts` on SQLite, and reached the same way: `rekey` opens
    // one transaction and rewrites every encrypted value in the database inside
    // it, so on file-backed SQLite the write lock is held for the whole pass
    // (card_74c8b8754e97). The help text already told operators to stop the
    // server; now the command checks it instead of trusting it. A dry run takes
    // the lease too — it does the identical traversal and only rolls back at
    // the end, so it holds the lock for exactly as long as the real thing. On
    // PostgreSQL and MySQL `rekey` itself refuses beside a server
    // (card_b2924cff888d).
    let guarded =
        dbconn::connect_offline_maintenance(&db_url, "plombir-git rotate-encryption-key").await?;
    let outcome = rg_core::auth::rekey::rekey(guarded.connection(), &old_key, &new, dry_run).await;
    guarded.close().await;
    let report = outcome.context(taken_from)?;

    println!(
        "{:<38} {:>12} {:>12} {:>10} {:>11}",
        "column", "re-encrypted", "already new", "plaintext", "unreadable"
    );
    for column in &report.columns {
        println!(
            "{:<38} {:>12} {:>12} {:>10} {:>11}",
            column.column,
            column.rewritten,
            column.already_new,
            column.plaintext,
            column.unreadable
        );
    }

    if report.plaintext() > 0 {
        println!(
            "\n{} value(s) are not encrypted at all (columns that predate encryption) and were \
             left as they are.",
            report.plaintext()
        );
    }
    if report.unreadable() > 0 {
        println!(
            "\n{} value(s) in {} open with neither key. They were left untouched — re-enter \
             them by hand once the rotation is done.",
            report.unreadable(),
            report.unreadable_columns().join(", ")
        );
    }

    if dry_run {
        // The apply path refuses this outright; on a dry run it is the whole
        // point of the exercise, so report it and exit non-zero.
        if report.old_key_is_wrong() {
            anyhow::bail!(
                "the old key opens none of the {} encrypted value(s) in this database. \
                 Re-encrypting would seal them away for good, so this is what --dry-run is \
                 for: check --old before running for real. On an instance that rotated \
                 jwt_secret without setting [auth].encryption_key, the key that opens the \
                 data is the *previous* signing secret.",
                report.unreadable()
            );
        }
        println!(
            "\nDry run: nothing was changed. {} value(s) would be re-encrypted.",
            report.rewritten()
        );
        return Ok(());
    }

    println!(
        "\n{} value(s) re-encrypted. Now put the new key where the server reads it, before \
         starting it: into the key file, or into [auth].encryption_key, \
         PLOMBIR_GIT_ENCRYPTION_KEY or --encryption-key if you use one of those. \
         Starting it under the old key is refused by the startup key check.",
        report.rewritten()
    );
    Ok(())
}

/// `plombir-git rebuild-fts` — rebuild full-text search indexes.
///
/// Offline on file-backed SQLite, and for a duration reason rather than a
/// schema one. `rebuild_sqlite_fts_indexes` rebuilds all three FTS tables under
/// one write transaction — deliberately, so no source write slips past a
/// half-rebuilt index — which means SQLite's single write lock is held from the
/// first `DELETE` to the commit. A live writer that meets it is refused with
/// `database is locked`, immediately or after `busy_timeout`, and fewer than a
/// dozen write paths in this tree retry contention at all. So the honest
/// contract is the one `migrate` already has: refuse to start rather than turn
/// user writes into errors for the length of the rebuild (card_74c8b8754e97).
///
/// The alternative — keep it online and cut the rebuild into short steps — was
/// rejected because the single transaction *is* the correctness property here
/// (`sol_d07c4e6fff11`), and trading it away to avoid stopping a maintenance
/// window is the wrong side of that bargain.
///
/// PostgreSQL and MySQL are unaffected either way: the lease is a no-op for a
/// non-SQLite URL, and their branches run `ANALYZE` / `OPTIMIZE TABLE`, which
/// take no such lock.
pub(crate) async fn cmd_rebuild_fts(
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
) -> anyhow::Result<()> {
    init_cli_logging();

    let db_url = config::resolve_db_url(db_url, cfg);
    tracing::info!(
        "Connecting to database: {}",
        rg_db::redact_database_url(&db_url)
    );
    let guarded = dbconn::connect_offline_maintenance(&db_url, "plombir-git rebuild-fts").await?;
    rg_db::rebuild_fts_indexes(guarded.connection()).await?;
    guarded.close().await;

    tracing::info!("Full-text search indexes refreshed successfully ✅");
    Ok(())
}

/// `plombir-git backup-db` — create a consistent SQLite backup.
pub(crate) async fn cmd_backup_db(
    db_url: Option<String>,
    config: Option<String>,
    output: String,
    force: bool,
) -> anyhow::Result<()> {
    init_cli_logging();

    // Takes no lease, unlike the maintenance passes above, and not by
    // oversight — the reason travels with the call as
    // `OnlineAccess::NoWriteLockOnTheSource`, in `admin::backup_sqlite_db`.
    //
    // The worst case of the ignored-config class: with the old clap default, a
    // `backup-db` that forgot `--db-url` inside the container `VACUUM INTO`'d a
    // freshly-created empty database and reported success. Discovered only on
    // restore.
    let db_url = resolve_db_url(db_url, config)?;
    admin::backup_sqlite_db(&db_url, &PathBuf::from(output), force).await?;
    Ok(())
}

/// `plombir-git restore-db` — restore a SQLite database from a backup.
pub(crate) async fn cmd_restore_db(
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
    input: String,
    force: bool,
) -> anyhow::Result<()> {
    init_cli_logging();

    let db_url = config::resolve_db_url(db_url, cfg);
    admin::restore_sqlite_db(&db_url, &PathBuf::from(input), force).await?;
    Ok(())
}

/// `plombir-git create-repo` — create a bare repository with no DB record.
pub(crate) fn cmd_create_repo(
    owner: String,
    name: String,
    repo_root: Option<String>,
    cfg: Option<&config::ConfigFile>,
) -> anyhow::Result<()> {
    // Simple logging for create-repo command
    init_cli_logging();

    // Both become directories below the root, so they obey the rules the server
    // has for them: `../elsewhere` is not a name.
    rg_core::user::service::validate_username_shape(&owner)
        .with_context(|| format!("cannot create a repository for owner {owner:?}"))?;
    rg_core::validate_repo_name(&name)
        .with_context(|| format!("cannot create a repository named {name:?}"))?;

    let repo_root = PathBuf::from(config::resolve_repo_root(repo_root, cfg));
    let repo_dir = repo_root.join(format!("{}/{}.git", owner, name));
    // This command opens no database — it deliberately creates a bare
    // repository with no row — so it has nothing to ask the question its
    // neighbours ask: "does this instance already keep repositories somewhere
    // else". What it can do is stop reporting the relative spelling back,
    // which reads the same whether the root is the server's or one about to be
    // created beside the current directory (card_cc8259eba428).
    let announced_root = config::absolute_path(&repo_root);
    if !repo_root.try_exists().unwrap_or(false) {
        repo_root::announce_a_new_repo_root(&announced_root);
    }
    // `--repo-root` is optional here: without it the root comes from the config
    // file or the built-in default, so the directory that failed is not
    // necessarily one the operator just typed.
    // The root first and on its own: reachability is decided once, at the root,
    // and that is the level `serve` also narrows. The `<owner>/` and
    // `<name>.git` levels below it keep the ambient mode the server's own
    // repository-creation path gives them — narrowing them here would be the
    // one difference between a repository made by this command and the same
    // repository made by the server.
    rg_core::platform::fs::create_dir_all_owner_only(&repo_root).map_err(|error| {
        rg_core::platform::fs::path_error(
            "repository storage root",
            &repo_root,
            &error,
            rg_core::platform::fs::REPO_ROOT_HINT,
        )
    })?;
    std::fs::create_dir_all(&repo_dir).map_err(|error| {
        rg_core::platform::fs::path_error(
            "repository directory",
            &repo_dir,
            &error,
            rg_core::platform::fs::REPO_ROOT_HINT,
        )
    })?;

    // Replace git init --bare with gix API
    gix::create::into(
        &repo_dir,
        gix::create::Kind::Bare,
        gix::create::Options::default(),
    )
    .with_context(|| "failed to create bare repository")?;

    // The absolute path, for the same reason the announcement above carries
    // one: `Created repository: alice/site.git` is true of the server's root
    // and of a root that has just appeared next to the operator's shell, and
    // the line was the only place either could have been noticed.
    println!(
        "Created repository: {}/{}.git under {}",
        owner,
        name,
        announced_root.display()
    );
    Ok(())
}

/// `plombir-git import` — import a repository from GitHub or GitLab.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn cmd_import(
    platform: String,
    source_url: String,
    target_owner: String,
    target_name: Option<String>,
    token: Option<String>,
    public: bool,
    repo_root: Option<String>,
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
    skip_repo: bool,
    skip_issues: bool,
    skip_prs: bool,
    skip_labels: bool,
    skip_milestones: bool,
    skip_releases: bool,
    import_wiki: bool,
) -> anyhow::Result<()> {
    init_cli_logging();

    let db_url = config::resolve_db_url(db_url, cfg);
    let repo_root = config::resolve_repo_root(repo_root, cfg);
    let trusted_import_origins = config::resolve_trusted_import_origins(cfg)?;
    let import_transport_policy = config::resolve_import_transport_policy(cfg)?;
    // The LFS objects an import fetches are held to `[limits]` like an upload
    // through the server would be.
    let storage_limits = config::resolve_storage_limits(cfg)?;

    // SSRF guard (fast, DNS-free): reject an internal/loopback/metadata host or a
    // non-git transport (file://, ext::) before doing any work. The background
    // clone path re-checks with a full DNS-resolving guard.
    trusted_import_origins
        .check_url_static(&source_url)
        .context("invalid source URL")?;
    import_transport_policy
        .require_confidential_credentials(&source_url, token.as_deref())
        .context("invalid source URL")?;

    // Resolve target name from source URL if not provided
    let target_repo_name = match target_name {
        Some(n) => n,
        None => {
            let url = source_url.trim_end_matches('/').trim_end_matches(".git");
            url.split('/')
                .next_back()
                .unwrap_or("imported-repo")
                .to_string()
        }
    };

    println!("╔══════════════════════════════════════════════════╗");
    println!(
        "║  Plombir Git Import — {} → Plombir Git",
        platform.to_uppercase()
    );
    println!("╠══════════════════════════════════════════════════╣");
    println!("║  Source:     {}", source_url);
    println!("║  Target:     {}/{}", target_owner, target_repo_name);
    println!(
        "║  If created: {}",
        if public { "public" } else { "private" }
    );
    println!(
        "║  Token:      {}",
        if token.is_some() {
            "provided"
        } else {
            "not provided"
        }
    );
    println!(
        "║  Import:     {} {} {} {} {} {}",
        if !skip_repo { "📦repo" } else { "" },
        if !skip_labels { "🏷️labels" } else { "" },
        if !skip_milestones {
            "🎯milestones"
        } else {
            ""
        },
        if !skip_issues { "📝issues" } else { "" },
        if !skip_prs { "🔄PRs" } else { "" },
        if !skip_releases { "🚀releases" } else { "" },
    );
    if import_wiki {
        println!("║             📚wiki");
    }
    println!("╚══════════════════════════════════════════════════╝");

    tracing::info!(
        "Connecting to database: {}",
        rg_db::redact_database_url(&db_url)
    );
    let db = dbconn::connect_offline_migration(
        &db_url,
        "plombir-git import",
        dbconn::MissingDatabase::Refuse,
    )
    .await?;
    rg_db::run_migrations(db.connection()).await?;

    // Verify platform is valid
    if platform != "github" && platform != "gitlab" {
        anyhow::bail!(
            "unsupported platform: {}. Use 'github' or 'gitlab'.",
            platform
        );
    }

    let repo_root = PathBuf::from(&repo_root);
    // Before the `create_dir_all` below, not after: on this path the database
    // row and the git directory part company, and `create_dir_all` is what
    // makes the parting look like success. The row lands in the real database
    // — `--db-url` / `--config` were right — while the clone lands in a root
    // built beside whatever directory the command was started from
    // (card_cc8259eba428).
    repo_root::check_repo_root_presence(
        db.connection(),
        &repo_root,
        "plombir-git import",
        repo_root::MissingRepoRoot::CreateOnACleanInstance,
    )
    .await?;
    // The same root `serve` creates, so it has to be created the same way —
    // otherwise its mode would depend on which of the two got there first.
    rg_core::platform::fs::create_dir_all_owner_only(&repo_root).map_err(|error| {
        rg_core::platform::fs::path_error(
            "repository storage root",
            &repo_root,
            &error,
            rg_core::platform::fs::REPO_ROOT_HINT,
        )
    })?;

    // Start import
    println!("\n⏳ Starting import...");
    let import_workers = rg_core::import::service::ImportWorkerRegistry::default();
    let task = rg_core::import::service::start_import(
        db.connection(),
        &import_workers,
        // In CLI mode the import is the first account's, by default an administrator.
        rg_core::import::service::Importer::for_operator(1),
        platform,
        source_url,
        rg_core::import::service::ImportTarget::named(
            db.connection(),
            &target_owner,
            &target_repo_name,
        )
        .await?,
        token,
        if public {
            rg_core::import::service::NewTargetVisibility::Public
        } else {
            rg_core::import::service::NewTargetVisibility::Private
        },
        !skip_repo,
        !skip_issues,
        !skip_prs,
        import_wiki,
        !skip_releases,
        !skip_labels,
        !skip_milestones,
        &trusted_import_origins,
        &import_transport_policy,
        &repo_root,
        storage_limits,
    )
    .await?;

    println!("Import task created: id={}", task.id);
    println!("Polling for completion...");

    // Poll until complete
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let current = rg_db::ops::import_task_ops::find_by_id(db.connection(), task.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("import task disappeared"))?;

        match current.status.as_str() {
            "pending" | "cloning" | "importing" => {
                let stage = current.stage.as_deref().unwrap_or("...");
                println!("  [{}%] {}", current.progress, stage);
            }
            "completed" => {
                println!("\n✅ Import completed successfully!");
                if let Some(ref stats) = current.stats {
                    if let Ok(s) = serde_json::from_str::<serde_json::Value>(stats) {
                        println!(
                            "   Stats: {}",
                            serde_json::to_string_pretty(&s).unwrap_or_default()
                        );
                    }
                }
                break;
            }
            "failed" => {
                let err = current.error.as_deref().unwrap_or("unknown error");
                anyhow::bail!("Import failed: {err}");
            }
            _ => {
                tracing::warn!("Unknown import status: {}", current.status);
            }
        }
    }
    db.close().await;
    Ok(())
}

fn build_package_publish_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .redirect(rg_core::net::same_origin_redirect_policy())
        .build()
        .context("failed to build package-publish HTTP client")
}

fn require_confidential_package_server(
    server_url: &str,
    allow_insecure_http: bool,
) -> anyhow::Result<()> {
    use rg_process::client_policy::{
        credential_server_transport, CredentialServerRefusal as Refusal, CredentialTransport,
    };

    match credential_server_transport(server_url, true, allow_insecure_http) {
        Ok(CredentialTransport::InsecureHttpAllowed) => {
            tracing::warn!(
                "--allow-insecure-http is enabled: the package token may cross plaintext HTTP"
            );
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(Refusal::NotAUrl(error)) => Err(anyhow::Error::msg(error)
            .context("--server-url must be an absolute http(s) URL")),
        Err(Refusal::NoHost) => anyhow::bail!("--server-url must name a host"),
        Err(Refusal::UserInfo) => anyhow::bail!("--server-url must not contain user information"),
        Err(Refusal::PlaintextRemote) => anyhow::bail!(
            "--server-url uses plaintext HTTP on a non-loopback host; use HTTPS, keep local development on localhost/loopback, or explicitly pass --allow-insecure-http"
        ),
        Err(Refusal::UnsupportedScheme(scheme)) => {
            anyhow::bail!("--server-url must use http or https, not {scheme}")
        }
    }
}

/// The upload URL `package publish` sends the file to.
///
/// Every value here comes from the command line, and none of them is a safe
/// URL component as typed: an owner `a/b` adds a path segment, a repository
/// `x?y` ends the path early, and a package name `n&version=9` rewrote the
/// version the server saw (card_e22ad980605f). Each path value is encoded into
/// exactly one segment — and an empty, `.` or `..` value is refused, because
/// a client normalising the path would resolve it to a different resource —
/// while name and version travel as properly encoded query pairs.
fn package_publish_url(
    server_url: &str,
    owner: &str,
    repo: &str,
    pkg_type: &str,
    name: &str,
    version: &str,
) -> anyhow::Result<reqwest::Url> {
    fn segment(label: &str, value: &str) -> anyhow::Result<String> {
        if value.is_empty() || value == "." || value == ".." {
            anyhow::bail!("{label} must not be empty, `.` or `..` (got `{value}`)");
        }
        Ok(rg_core::package_registry::encode_path_segment(value))
    }
    let raw = format!(
        "{}/api/v1/repos/{}/{}/packages/{}/publish",
        server_url.trim_end_matches('/'),
        segment("--owner", owner)?,
        segment("--repo", repo)?,
        segment("package type", pkg_type)?,
    );
    let mut url =
        reqwest::Url::parse(&raw).context("--server-url does not form a valid upload URL")?;
    url.query_pairs_mut()
        .append_pair("name", name)
        .append_pair("version", version);
    Ok(url)
}

/// `plombir-git package` — package registry management (publish / list).
pub(crate) async fn cmd_package(
    cmd: PackageCmd,
    state_cfg: Option<&config::ConfigFile>,
) -> anyhow::Result<()> {
    init_cli_logging();

    match cmd {
        PackageCmd::Publish {
            pkg_type,
            name,
            version,
            file,
            owner,
            repo,
            token,
            server_url,
            allow_insecure_http,
        } => {
            if !rg_core::package_registry::package_types::is_valid(&pkg_type) {
                anyhow::bail!(
                    "Unsupported package type: {}. Supported: {}",
                    pkg_type,
                    rg_core::package_registry::package_types::ALL.join(", ")
                );
            }

            let file_data = tokio::fs::read(&file)
                .await
                .context(format!("Failed to read file: {}", file))?;
            let filename = std::path::Path::new(&file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("package")
                .to_string();

            // Use HTTP API via token if provided, otherwise direct DB
            if let Some(bearer) = token {
                require_confidential_package_server(&server_url, allow_insecure_http)?;
                // Bound only the TCP + TLS handshake: a package upload streams a
                // potentially large file body, so a global request `.timeout(...)`
                // could abort a legitimate slow upload. `connect_timeout` alone
                // still stops a dead/hung `--server-url` from hanging the CLI on
                // connect forever.
                let client = build_package_publish_client()?;
                let url =
                    package_publish_url(&server_url, &owner, &repo, &pkg_type, &name, &version)?;
                let resp = client
                    .post(url)
                    .header("Authorization", format!("Bearer {}", bearer))
                    .header(
                        "Content-Disposition",
                        format!("attachment; filename=\"{}\"", filename),
                    )
                    .body(file_data)
                    .send()
                    .await?;

                let status = resp.status();
                let body = resp.text().await?;
                if status.is_success() {
                    println!("✅ Package published to {owner}/{repo}: {name}@{version}");
                    println!("   {}", body);
                } else {
                    anyhow::bail!("Publish failed ({}): {}", status, body);
                }
            } else {
                // Direct DB access (requires --db-url)
                // For direct DB: need DB access — but this command doesn't have db_url
                anyhow::bail!(
                    "Direct DB publish requires a running server. Please use --token to authenticate via HTTP API."
                );
            }
        }

        PackageCmd::List {
            owner,
            repo,
            pkg_type,
            db_url,
            config: _,
        } => {
            if !rg_core::package_registry::package_types::is_valid(&pkg_type) {
                anyhow::bail!(
                    "Unsupported package type: {}. Supported: {}",
                    pkg_type,
                    rg_core::package_registry::package_types::ALL.join(", ")
                );
            }

            let db_url = config::resolve_db_url(db_url, state_cfg);
            tracing::info!(
                "Connecting to database: {}",
                rg_db::redact_database_url(&db_url)
            );
            let db = dbconn::connect_offline_migration(
                &db_url,
                "plombir-git package list",
                dbconn::MissingDatabase::Refuse,
            )
            .await?;
            rg_db::run_migrations(db.connection()).await?;

            let repository =
                rg_core::repo::service::find_repo_by_owner_name(db.connection(), &owner, &repo)
                    .await?
                    .ok_or_else(|| rg_core::error::not_found("repository"))?;
            match rg_core::package_registry::service::list_packages(
                db.connection(),
                repository.id,
                &pkg_type,
            )
            .await
            {
                Ok(packages) => {
                    println!("Packages ({}) in {}/{}:", pkg_type, owner, repo);
                    for pkg in &packages {
                        println!(
                            "  {} ({} versions, {} downloads)",
                            pkg.name, pkg.version_count, pkg.download_count
                        );
                        if let Some(ref desc) = pkg.description {
                            println!("    {}", desc);
                        }
                        if let Some(ref ver) = pkg.latest_version {
                            println!("    latest: {}", ver);
                        }
                    }
                    if packages.is_empty() {
                        println!("  (none)");
                    }
                }
                Err(e) => anyhow::bail!("Failed to list packages: {e:#}"),
            }
            db.close().await;
        }

        PackageCmd::Check {
            repo_root,
            db_url,
            config: _,
        } => {
            let db_url = config::resolve_db_url(db_url, state_cfg);
            let repo_root = PathBuf::from(config::resolve_repo_root(repo_root, state_cfg));
            let db = dbconn::connect_online(
                &db_url,
                "plombir-git package check",
                dbconn::OnlineAccess::NoWriteLockOnTheSource,
            )
            .await?;
            repo_root::check_repo_root_presence(
                &db,
                &repo_root,
                "plombir-git package check",
                repo_root::MissingRepoRoot::Refuse,
            )
            .await?;
            let storage = rg_core::package_registry::PackageStorage::from_backend(
                std::sync::Arc::new(rg_core::blob_storage::instance_blob_storage(&repo_root)),
            );
            let found =
                rg_core::package_registry::manifest_check::check_manifests(&db, &storage).await?;
            for version in &found.mismatched {
                println!(
                    "{} {} {}@{}: {}",
                    version.repository,
                    version.package_type,
                    version.package,
                    version.version,
                    version.problem
                );
            }
            println!(
                "{} npm and Composer version(s) checked, {} not as in the archive. Nothing was \
                 changed.",
                found.checked,
                found.mismatched.len()
            );
            if !found.mismatched.is_empty() {
                println!(
                    "To repair one, delete the version and publish the same archive again, or \
                     publish a new version. An ambiguous archive is refused now and has to be \
                     built again."
                );
            }
        }
    }
    Ok(())
}

/// `plombir-git index-repo` — index a repository for code search.
pub(crate) async fn cmd_index_repo(
    repo_slug: String,
    repo_root: Option<String>,
    db_url: Option<String>,
    cfg: Option<&config::ConfigFile>,
    ref_name: Option<String>,
) -> anyhow::Result<()> {
    // Simple logging for index-repo command
    init_cli_logging();

    let db_url = config::resolve_db_url(db_url, cfg);
    let repo_root = config::resolve_repo_root(repo_root, cfg);

    // Parse owner/name from repo_slug
    let parts: Vec<&str> = repo_slug.splitn(2, '/').collect();
    if parts.len() != 2 {
        anyhow::bail!("Invalid repo slug format. Expected: owner/name");
    }
    let owner_name = parts[0];
    let repo_name = parts[1];

    tracing::info!(
        "Connecting to database: {}",
        rg_db::redact_database_url(&db_url)
    );
    // Deliberately online. This command runs exactly what
    // `POST /repos/{owner}/{repo}/ai/index` runs, on one repository, so a
    // contract that required the server to be stopped would forbid from the CLI
    // what the server itself does on request — and would say nothing about the
    // hazard, since the endpoint would still be there. The write lock this does
    // hold for the length of one snapshot is real and is tracked where it
    // belongs, on the holder rather than on this caller
    // (card_d5612b049af6, card_74c8b8754e97).
    let db = dbconn::connect_online(
        &db_url,
        "plombir-git index-repo",
        dbconn::OnlineAccess::SameWorkAsALiveHandler,
    )
    .await?;

    // Asked before the repository is looked up, because a root that is not
    // there answers a different question than "no such repository": the row can
    // be present and correct while the command is simply reading the wrong
    // directory. `Refuse` rather than `CreateOnACleanInstance` — this command
    // only reads out of the root, so creating one would produce an empty
    // directory and the same failure one step later (card_cc8259eba428).
    repo_root::check_repo_root_presence(
        &db,
        std::path::Path::new(&repo_root),
        "plombir-git index-repo",
        repo_root::MissingRepoRoot::Refuse,
    )
    .await?;

    // The slug's owner half is a namespace, and the server's canonical resolver
    // is the one that knows both kinds: a username reaches that account's own
    // repositories, an organization name reaches the organization's. Resolving
    // it here as a username and then filtering on `owner_id` alone meant
    // `org/name` never worked while `org-owner/name` reached the
    // organization's repository under the wrong path (card_92019cc97dcd).
    let repo = rg_core::repo::service::find_repo_by_owner_name(&db, owner_name, repo_name)
        .await
        .context("Failed to find repository")?
        .ok_or_else(|| anyhow::anyhow!("Repository not found: {}/{}", owner_name, repo_name))?;

    tracing::info!(
        repo_id = repo.id,
        repo_name = %repo.name,
        default_branch = %repo.default_branch,
        "Found repository"
    );

    // Determine ref to index
    let ref_to_index = ref_name.as_deref().unwrap_or(&repo.default_branch);

    // Construct repo path
    let repo_path =
        std::path::Path::new(&repo_root).join(format!("{}/{}.git", owner_name, repo_name));

    if !repo_path.exists() {
        anyhow::bail!("Repository path does not exist: {}", repo_path.display());
    }

    tracing::info!(
        repo_path = %repo_path.display(),
        ref_name = %ref_to_index,
        "Indexing repository"
    );

    let root = std::path::Path::new(&repo_root);
    let directory = rg_core::repo::reading::hold_directory_of(&db, root, repo.id)
        .await
        .context("Failed to open repository")?;

    // Create indexer and index repository
    let indexer = rg_core::search::code_indexer::CodeIndexer::new(db.clone());
    let start_time = std::time::Instant::now();
    let indexed_count = indexer
        .index_repository(
            repo.id,
            rg_core::search::code_indexer::CodeSource::of_repository(root, &directory),
            ref_to_index,
        )
        .await
        .context("Failed to index repository")?;
    let elapsed = start_time.elapsed();

    println!(
        "✅ Indexed {} files in {:.2}s",
        indexed_count,
        elapsed.as_secs_f64()
    );
    tracing::info!(
        indexed_count = indexed_count,
        elapsed_ms = elapsed.as_millis(),
        "Repository indexing complete"
    );
    Ok(())
}

/// `plombir-git list-tombstones` — report what interrupted deletions left behind.
///
/// Every cross-store deletion moves the live bytes aside with a rename before
/// it touches the metadata, so a process that dies in between leaves them under
/// a private name. `rg_core::deletion_recovery` finishes the ones whose journal
/// entry it can read, and every one of those entries was written by a build
/// that has the journal — so the tombstones an instance accumulated *before*
/// that build are invisible to it, permanently.
///
/// They cannot be finished automatically either: with no entry, "put these
/// bytes back or destroy them" would have to be guessed at from the database
/// one family at a time, and a wrong guess destroys production bytes. So this
/// command decides nothing and changes nothing. It says what is there, how big
/// it is and what its name claims it was; the operator has the database open
/// and can tell whether the row it belonged to is still alive.
pub(crate) async fn cmd_list_tombstones(
    repo_root: Option<String>,
    config: Option<String>,
) -> anyhow::Result<()> {
    init_cli_logging();

    let cfg = config::load_optional_config_file(config.as_deref())?;
    let repo_root = PathBuf::from(config::resolve_repo_root(repo_root, cfg.as_ref()));
    // Absolute, for the same reason `create-repo` announces one: a relative
    // root reads identically whether it is the instance's or one beside the
    // operator's shell, and this report is about the instance's.
    let resolved = config::absolute_path(&repo_root);
    let found = rg_core::deletion_inventory::inventory(&repo_root).await?;

    println!("Deletion tombstones under {}", resolved.display());
    println!();

    let mut total = 0_u64;
    for tombstone in &found.tombstones {
        total += tombstone.bytes;
        println!("  {}", relative_to(&repo_root, &tombstone.staged_at));
        println!(
            "      {}  staged {}  deletion {}",
            human_bytes(tombstone.bytes),
            tombstone
                .modified
                .map_or_else(|| "at an unknown time".to_string(), |at| at.to_rfc3339()),
            tombstone.deletion_id
        );
        match &tombstone.name {
            rg_core::deletion_inventory::TombstoneName::Sibling {
                belongs_at,
                repo_id,
            } => {
                println!("      belongs at {}", relative_to(&repo_root, belongs_at));
                if let Some(repo_id) = repo_id {
                    println!("      left by the deletion of repository row {repo_id}");
                }
            }
            rg_core::deletion_inventory::TombstoneName::Staged { describes } => {
                println!("      staging key {describes}");
                println!(
                    "      the key says what these bytes were, not where they lived — the row \
                     does"
                );
            }
        }
    }

    if found.tombstones.is_empty() {
        println!("  none");
    }
    println!();
    println!(
        "{} tombstone(s), {} in total. Nothing was moved, removed or created by this command.",
        found.tombstones.len(),
        human_bytes(total)
    );
    if found.journalled > 0 {
        println!(
            "{} staged name(s) belong to deletions the journal still records; `plombir-git serve` \
             finishes those on its own and they are not listed here.",
            found.journalled
        );
    }
    for path in &found.unrecognised {
        println!(
            "  unrecognised: {} — under the deletion staging area, but its key names no \
             deletion, so this build will not call it a tombstone",
            relative_to(&repo_root, path)
        );
    }
    for unreadable in &found.unreadable {
        println!(
            "  unreadable: {} — {}; the list above is incomplete",
            relative_to(&repo_root, &unreadable.path),
            unreadable.error
        );
    }
    Ok(())
}

/// Paths under the root are shown relative to it — the root is on the first
/// line, and repeating it on every row buries the part that differs.
fn relative_to(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Sizes an operator compares at a glance. Binary units, because that is what
/// `df` on the volume this is about will say.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut scaled = bytes as f64;
    let mut unit = 0;
    while scaled >= 1024.0 && unit + 1 < UNITS.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{scaled:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_package_publish_client, cmd_list_tombstones, cmd_migrate, cmd_package,
        cmd_revoke_instance_key, cmd_rotate_encryption_key, cmd_rotate_instance_key, human_bytes,
        package_publish_url, require_confidential_package_server, KeyArgs,
    };
    use crate::cli::PackageCmd;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// `reset-mfa` does the work, not only the parsing: on a real database
    /// the account loses its authenticator, its unused backup codes and its
    /// passkeys, every session is revoked, and the journal says the shell did
    /// it. An account with nothing to reset is refused and keeps its sessions.
    #[tokio::test]
    async fn reset_mfa_removes_every_second_factor_and_journals_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("reset.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user =
            rg_db::ops::user_ops::create_user(&db, "locked", "locked@example.com", "x", "Locked")
                .await
                .unwrap();
        rg_db::ops::user_ops::stage_pending_totp_secret(&db, user.id, "sealed")
            .await
            .unwrap()
            .unwrap();
        rg_db::ops::user_ops::enable_mfa_with_backup_codes(
            &db,
            user.id,
            &["AAAA-BBBB".to_string()],
        )
        .await
        .unwrap()
        .unwrap();
        rg_db::ops::passkey_credential_ops::create(
            &db,
            user.id,
            "cred",
            "{}",
            "thief",
            "localhost",
        )
        .await
        .unwrap();
        let before = rg_db::ops::user_ops::find_by_id(&db, user.id)
            .await
            .unwrap()
            .unwrap();

        let reset = super::reset_mfa_of(&db, "locked").await.unwrap();
        assert!(reset.totp_removed);
        assert_eq!(reset.passkeys_removed, 1);
        let after = rg_db::ops::user_ops::find_by_id(&db, user.id)
            .await
            .unwrap()
            .unwrap();
        assert!(!after.mfa_enabled && after.totp_secret.is_none());
        assert!(
            after.session_version > before.session_version,
            "sessions were not revoked"
        );
        assert!(
            rg_db::ops::passkey_credential_ops::list_by_user(&db, user.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !rg_db::ops::mfa_backup_code_ops::verify_and_consume(&db, user.id, "AAAA-BBBB")
                .await
                .unwrap()
        );
        let (rows, _) =
            rg_db::ops::audit_log_ops::list_paginated(&db, 0, 10, None, None, None, None, None)
                .await
                .unwrap();
        let entry = rows
            .iter()
            .find(|row| row.action == "admin.reset_mfa")
            .expect("the reset is journalled");
        assert_eq!(entry.user_id, None, "a shell has no account to name");
        assert!(entry
            .details
            .as_deref()
            .unwrap_or_default()
            .contains("\"via\":\"cli\""));

        let error = super::reset_mfa_of(&db, "locked").await.unwrap_err();
        assert!(
            format!("{error:#}").contains("no second factor"),
            "{error:#}"
        );
        let untouched = rg_db::ops::user_ops::find_by_id(&db, user.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(untouched.session_version, after.session_version);
        assert!(super::reset_mfa_of(&db, "nobody").await.is_err());
    }

    /// card_2c68bc8dbffa: an organization only a bot owned gets a person, who
    /// can then do what an owner does, taking the bot's role away included. The
    /// journal says the shell did it.
    #[tokio::test]
    async fn set_org_owner_gives_an_organization_a_person_to_manage_it() {
        use rg_db::ops::{org_ops, user_ops};

        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("owner.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let mut people = Vec::new();
        for name in ["alice", "blocked"] {
            people.push(
                user_ops::create_user(&db, name, &format!("{name}@example.com"), "x", name)
                    .await
                    .unwrap()
                    .id,
            );
        }
        let (alice, blocked) = (people[0], people[1]);
        user_ops::update_by_id(&db, blocked, None, None, None, Some(false))
            .await
            .unwrap()
            .unwrap();
        let bot = user_ops::create_bot(&db, alice, "team-bot", "team-bot@example.com", None)
            .await
            .unwrap()
            .id;
        let org = org_ops::create_org(&db, "team", None, None, bot, "public")
            .await
            .unwrap()
            .id;

        for (org, username, why) in [
            ("team", "team-bot", "is a bot"),
            ("team", "blocked", "is blocked"),
            ("team", "nobody", "no account named"),
            ("nowhere", "alice", "no organization named"),
        ] {
            let error = super::set_org_owner_of(&db, org, username)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(why), "{error:#}");
        }
        assert!(org_ops::with_person_owner(&db, &[org])
            .await
            .unwrap()
            .is_empty());

        super::set_org_owner_of(&db, "team", "alice").await.unwrap();
        assert!(org_ops::with_person_owner(&db, &[org])
            .await
            .unwrap()
            .contains(&org));
        let error = super::set_org_owner_of(&db, "team", "alice")
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("already"), "{error:#}");
        let (rows, _) =
            rg_db::ops::audit_log_ops::list_paginated(&db, 0, 10, None, None, None, None, None)
                .await
                .unwrap();
        let entries: Vec<_> = rows
            .iter()
            .filter(|row| row.action == "admin.set_org_owner")
            .collect();
        assert_eq!(entries.len(), 1, "one appointment, and no refusal");
        assert_eq!(entries[0].user_id, None, "a shell has no account to name");
        let details = entries[0].details.as_deref().unwrap_or_default();
        assert!(
            details.contains("\"username\":\"alice\"") && details.contains("\"via\":\"cli\""),
            "{details}"
        );

        assert_eq!(
            org_ops::remove_org_member(&db, org, bot, alice)
                .await
                .unwrap(),
            org_ops::RemoveOrgMemberOutcome::Removed
        );
        let row = org_ops::get_org_by_name(&db, "team")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.owner_id, alice,
            "the organization names who answers for it"
        );
    }

    /// card_87f5f7b8ea29: the host-side switch does what the settings page does
    /// — one change, seen by a running server, with the banner left alone and the
    /// journal saying a shell made it — and nothing at all when the mode is off.
    #[tokio::test]
    async fn disable_maintenance_ends_the_mode_keeps_the_banner_and_is_journalled() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("maintenance.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        // The running server's own view of the settings.
        let server = rg_core::instance::InstanceSettingsCache::with_ttl(std::time::Duration::ZERO);
        let journal = || {
            let db = db.clone();
            async move {
                rg_db::ops::audit_log_ops::list_paginated(&db, 0, 50, None, None, None, None, None)
                    .await
                    .unwrap()
                    .0
            }
        };

        assert!(!super::disable_maintenance_of(&db).await.unwrap());
        assert!(
            journal().await.is_empty(),
            "nothing changed, nothing to record"
        );

        server
            .update(&db, |settings| {
                settings.maintenance_mode = true;
                settings.banner_message = Some("back at noon".to_string());
            })
            .await
            .unwrap();
        assert!(super::disable_maintenance_of(&db).await.unwrap());
        let settings = server.get(&db).await;
        assert!(!settings.maintenance_mode);
        assert_eq!(settings.banner_message.as_deref(), Some("back at noon"));
        let rows = journal().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "admin.update_settings");
        assert_eq!(rows[0].user_id, None, "a shell has no account to name");
        assert!(rows[0]
            .details
            .as_deref()
            .unwrap_or_default()
            .contains("\"via\":\"cli\""));
    }

    /// `create-admin` on a real database: it creates an administrator with the
    /// rules every account follows, promotes only an account a person signs in
    /// with, checks `--email` against the account it promotes, asks for a
    /// password only when it creates one, and journals what the shell did.
    #[tokio::test]
    async fn create_admin_creates_or_promotes_only_a_live_human_account() {
        use rg_core::user::account::AdminBootstrap;
        use rg_db::sea_orm::{ActiveModelTrait, Set};

        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("admin.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let no_password = || -> anyhow::Result<String> { panic!("promotion must not ask") };
        let user_of = |name: &'static str| {
            let db = db.clone();
            async move {
                rg_db::ops::user_ops::find_by_username(&db, name)
                    .await
                    .unwrap()
                    .expect("the account exists")
            }
        };
        let journal = || {
            let db = db.clone();
            async move {
                rg_db::ops::audit_log_ops::list_paginated(&db, 0, 50, None, None, None, None, None)
                    .await
                    .unwrap()
                    .0
            }
        };

        // A name nobody holds needs an address, and nothing is asked before.
        let error = super::create_admin_of(&db, "root", None, no_password)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("--email"), "{error:#}");
        // The password rule every account follows.
        let error = super::create_admin_of(&db, "root", Some("root@example.com"), || {
            Ok("short".to_string())
        })
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("password"), "{error:#}");
        assert!(rg_db::ops::user_ops::find_by_username(&db, "root")
            .await
            .unwrap()
            .is_none());

        assert_eq!(
            super::create_admin_of(&db, "root", Some("root@example.com"), || {
                Ok("Qz7$wRtm-Hx4p".to_string())
            })
            .await
            .unwrap(),
            AdminBootstrap::Created
        );
        let root = user_of("root").await;
        assert!(root.is_admin && root.is_active);
        let created = journal()
            .await
            .into_iter()
            .find(|row| row.action == "admin.create_user")
            .expect("the creation is journalled");
        assert_eq!(created.user_id, None, "a shell has no account to name");
        assert_eq!(created.resource_id, Some(root.id));
        assert!(created
            .details
            .as_deref()
            .unwrap_or_default()
            .contains("\"via\":\"cli\""));
        assert_eq!(
            super::create_admin_of(&db, "root", None, no_password)
                .await
                .unwrap(),
            AdminBootstrap::AlreadyAdmin
        );

        rg_db::ops::user_ops::create_user(&db, "member", "member@example.com", "x", "Member")
            .await
            .unwrap();
        let error = super::create_admin_of(&db, "member", Some("other@example.com"), no_password)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("different email"),
            "{error:#}"
        );
        assert!(!user_of("member").await.is_admin);
        assert_eq!(
            super::create_admin_of(&db, "member", Some("MEMBER@example.com"), no_password)
                .await
                .unwrap(),
            AdminBootstrap::Promoted
        );
        let member = user_of("member").await;
        assert!(member.is_admin);
        assert!(journal()
            .await
            .iter()
            .any(|row| row.action == "admin.update_user" && row.resource_id == Some(member.id)));

        // Accounts no person signs in with stay as they are.
        let owner = user_of("member").await;
        for (name, change) in [
            ("ghost", "deleted"),
            ("dormant", "deactivated"),
            ("helper", "bot"),
        ] {
            let user = rg_db::ops::user_ops::create_user(
                &db,
                name,
                &format!("{name}@example.com"),
                "x",
                name,
            )
            .await
            .unwrap();
            let when = user.created_at;
            let mut active: rg_db::entities::user::ActiveModel = user.into();
            match change {
                "deleted" => active.deleted_at = Set(Some(when)),
                "deactivated" => active.is_active = Set(false),
                _ => active.bot_owner_id = Set(Some(owner.id)),
            }
            active.update(&db).await.unwrap();

            let error = super::create_admin_of(&db, name, None, no_password)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(change), "{name}: {error:#}");
            assert!(!user_of(name).await.is_admin, "{name} was promoted");
        }
    }

    async fn read_headers(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn write_response(stream: &mut TcpStream, status: &str, headers: &str) {
        let response =
            format!("HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n");
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum OriginChange {
        Scheme,
        Host,
        Port,
    }

    async fn assert_origin_change_is_stopped(
        client: &reqwest::Client,
        expected_authorization: &str,
        change: OriginChange,
    ) {
        let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_address = source.local_addr().unwrap();
        let sink = if matches!(change, OriginChange::Port) {
            Some(TcpListener::bind("127.0.0.1:0").await.unwrap())
        } else {
            None
        };
        let sink_address = sink.as_ref().map(|listener| listener.local_addr().unwrap());
        let location = match change {
            OriginChange::Scheme => {
                format!("https://127.0.0.1:{}/changed-scheme", source_address.port())
            }
            OriginChange::Host => {
                format!("http://127.0.0.1:{}/changed-host", source_address.port())
            }
            OriginChange::Port => format!("http://{}/changed-port", sink_address.unwrap()),
        };
        let initial_host = if matches!(change, OriginChange::Host) {
            "localhost"
        } else {
            "127.0.0.1"
        };
        let initial_url = format!("http://{initial_host}:{}/start", source_address.port());

        let sink_task = sink.map(|sink| {
            tokio::spawn(async move {
                matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(1), sink.accept()).await,
                    Ok(Ok(_))
                )
            })
        });
        let source_task = tokio::spawn(async move {
            let (mut first, _) = source.accept().await.unwrap();
            let first_request = read_headers(&mut first).await;
            write_response(
                &mut first,
                "302 Found",
                &format!("Location: {location}\r\n"),
            )
            .await;
            let same_listener_followed = if matches!(change, OriginChange::Port) {
                false
            } else {
                matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(1), source.accept()).await,
                    Ok(Ok(_))
                )
            };
            (first_request, same_listener_followed)
        });

        let response = client
            .get(initial_url)
            .header("Authorization", "Bearer package-token")
            .send()
            .await
            .expect("the cross-origin redirect must be returned, not followed");
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);

        let (first_request, same_listener_followed) = source_task.await.unwrap();
        assert!(
            first_request
                .to_ascii_lowercase()
                .contains(expected_authorization),
            "baseline request did not carry its credential: {first_request}"
        );
        let separate_sink_followed = match sink_task {
            Some(task) => task.await.unwrap(),
            None => false,
        };
        assert!(
            !same_listener_followed && !separate_sink_followed,
            "{change:?}-changing destination was contacted"
        );
    }

    #[tokio::test]
    async fn package_publish_client_stops_every_origin_change_before_sending_the_token() {
        let client = build_package_publish_client().unwrap();
        for change in [OriginChange::Scheme, OriginChange::Host, OriginChange::Port] {
            assert_origin_change_is_stopped(&client, "authorization: bearer package-token", change)
                .await;
        }
    }

    #[tokio::test]
    async fn package_publish_client_keeps_same_origin_redirects_and_the_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let first_request = read_headers(&mut first).await;
            write_response(
                &mut first,
                "302 Found",
                &format!("Location: http://{address}/renamed\r\n"),
            )
            .await;
            let (mut second, _) = listener.accept().await.unwrap();
            let second_request = read_headers(&mut second).await;
            write_response(&mut second, "204 No Content", "").await;
            (first_request, second_request)
        });

        let response = build_package_publish_client()
            .unwrap()
            .get(format!("http://{address}/start"))
            .header("Authorization", "Bearer package-token")
            .send()
            .await
            .expect("same-origin redirect");
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);

        let (first, second) = server.await.unwrap();
        for request in [first, second] {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer package-token"),
                "same-origin request lost the package token: {request}"
            );
        }
    }

    fn local_non_loopback_ipv4() -> std::net::Ipv4Addr {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        probe.connect("192.0.2.1:9").unwrap();
        let std::net::IpAddr::V4(ip) = probe.local_addr().unwrap().ip() else {
            panic!("the test host has no routable IPv4 address");
        };
        assert!(!ip.is_loopback(), "test address must exercise remote HTTP");
        ip
    }

    #[test]
    fn package_transport_policy_keeps_loopback_http_and_remote_https() {
        for base in [
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "https://forge.example.com",
        ] {
            require_confidential_package_server(base, false)
                .unwrap_or_else(|error| panic!("{base} should be accepted: {error:#}"));
        }
    }

    fn publish_command(file: String, server_url: String, allow_insecure_http: bool) -> PackageCmd {
        PackageCmd::Publish {
            pkg_type: "generic".to_string(),
            name: "artifact".to_string(),
            version: "1.0.0".to_string(),
            file,
            owner: "alice".to_string(),
            repo: "project".to_string(),
            token: Some("package-token".to_string()),
            server_url,
            allow_insecure_http,
        }
    }

    #[tokio::test]
    async fn remote_plaintext_is_refused_before_package_publish_reaches_a_live_sink() {
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let server_url = format!(
            "http://{}:{}",
            local_non_loopback_ipv4(),
            listener.local_addr().unwrap().port()
        );
        let sink = tokio::spawn(async move {
            let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(std::time::Duration::from_millis(500), listener.accept())
                    .await
            else {
                return None;
            };
            let request = read_headers(&mut stream).await;
            write_response(&mut stream, "201 Created", "").await;
            Some(request)
        });
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("artifact.bin");
        std::fs::write(&file, b"package").unwrap();

        let error = cmd_package(
            publish_command(file.to_string_lossy().into_owned(), server_url, false),
            None,
        )
        .await
        .expect_err("remote HTTP package publish must fail closed");
        assert!(format!("{error:#}").contains("--allow-insecure-http"));
        assert!(
            sink.await.unwrap().is_none(),
            "the refused package origin received a request"
        );
    }

    #[tokio::test]
    async fn explicit_package_plaintext_opt_in_sends_the_token_to_its_origin() {
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let server_url = format!(
            "http://{}:{}",
            local_non_loopback_ipv4(),
            listener.local_addr().unwrap().port()
        );
        let sink = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_headers(&mut stream).await;
            write_response(&mut stream, "201 Created", "").await;
            request
        });
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("artifact.bin");
        std::fs::write(&file, b"package").unwrap();

        cmd_package(
            publish_command(file.to_string_lossy().into_owned(), server_url, true),
            None,
        )
        .await
        .unwrap();
        let request = sink.await.unwrap().to_ascii_lowercase();
        assert!(request.contains("authorization: bearer package-token"));
        assert!(
            request.starts_with(
                "post /api/v1/repos/alice/project/packages/generic/publish?name=artifact&version=1.0.0 "
            ),
            "the upload must reach the route the arguments name: {request}"
        );
    }

    /// card_e22ad980605f: a value the caller typed stays in its own segment.
    /// Without the encoding `a/b` became two path segments, `x?y` cut the path
    /// short, and `n&version=9` overrode the version the server saw.
    #[test]
    fn package_publish_keeps_every_caller_value_in_its_own_segment() {
        let url = package_publish_url(
            "https://forge.example/prefix/",
            "own/er",
            "re?po#x",
            "generic",
            "n&version=9",
            "1.0.0",
        )
        .unwrap();
        assert_eq!(
            url.path(),
            "/prefix/api/v1/repos/own%2Fer/re%3Fpo%23x/packages/generic/publish"
        );
        assert_eq!(url.fragment(), None);
        let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        assert_eq!(
            pairs,
            vec![
                ("name".to_string(), "n&version=9".to_string()),
                ("version".to_string(), "1.0.0".to_string()),
            ]
        );

        for (owner, repo) in [("", "r"), (".", "r"), ("o", ".."), ("o", "")] {
            let error =
                package_publish_url("https://forge.example", owner, repo, "generic", "n", "1")
                    .expect_err("an empty or dot segment must be refused");
            assert!(
                format!("{error:#}").contains("must not be empty"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn migrate_refuses_a_file_backed_sqlite_database_held_by_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = format!("sqlite://{}/test.db?mode=rwc", dir.path().display());
        let _server = rg_db::sqlite_process_guard::acquire_server(&db_url)
            .unwrap()
            .unwrap();

        let error = cmd_migrate(Some(db_url), None)
            .await
            .expect_err("migrate must prove the SQLite server is stopped");
        let message = format!("{error:#}");
        assert!(message.contains("server to be stopped"), "{message}");
    }

    /// A dry run of the rotation: the whole pass, and nothing is kept.
    async fn try_rotation(db_url: &str) -> anyhow::Result<()> {
        cmd_rotate_encryption_key(
            Some(db_url.to_string()),
            None,
            KeyArgs {
                encryption_key: Some("the-key-this-database-was-built-with".to_string()),
                ..KeyArgs::default()
            },
            "the-key-it-is-to-be-moved-to".to_string(),
            true,
            false,
        )
        .await
    }

    /// card_b2924cff888d: a running server goes on sealing secrets with the old
    /// key, and what it stores during the rotation opens with neither afterwards.
    /// A file-backed SQLite server always kept the command out; the server smoke
    /// jobs run this against PostgreSQL and MySQL.
    #[tokio::test]
    async fn rotate_encryption_key_refuses_a_database_a_server_runs_on() {
        const REFUSAL: &str = "server to be stopped";
        let dir = tempfile::tempdir().unwrap();
        let db_url = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
            Ok(url) if !url.is_empty() => url,
            _ => format!("sqlite://{}/test.db?mode=rwc", dir.path().display()),
        };
        let server = crate::dbconn::connect_server_with_timeouts(
            &db_url,
            dir.path(),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            2,
        )
        .await
        .expect("open the database the way `serve` does");
        rg_db::run_migrations(server.connection()).await.unwrap();

        let answer = try_rotation(&db_url)
            .await
            .map_err(|error| format!("{error:#}"));
        assert!(
            answer
                .as_ref()
                .is_err_and(|message| message.contains(REFUSAL)),
            "the rotation ran beside a live server: {answer:?}"
        );

        // A database notices that a session is gone, but not on the instant.
        // Whether the made-up key opens a database others use is not the point.
        drop(server);
        for attempt in 1.. {
            let Err(error) = try_rotation(&db_url).await else {
                break;
            };
            let message = format!("{error:#}");
            if !message.contains(REFUSAL) {
                break;
            }
            assert!(
                attempt < 50,
                "the rotation still waits for a server that is gone: {message}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    #[tokio::test]
    async fn rotate_instance_key_refuses_a_key_that_does_not_open_the_database() {
        let dir = tempfile::tempdir().unwrap();
        // The command deliberately opens its own pool, so the fixture must be
        // visible through two connections. A named shared-memory database keeps
        // that production topology without making a unit assertion compete with
        // every migration-heavy test process for the same disk.
        let db_url =
            "sqlite://file:rotate-instance-key-refusal?mode=memory&cache=shared".to_string();
        let db = rg_db::connect_with_pool(
            &db_url,
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        rg_core::auth::key_check::ensure_encryption_key_check(&db, "the-real-at-rest-key")
            .await
            .unwrap();

        let config_path = dir.path().join("plombir-git.toml");
        crate::config::write_test_config(
            &config_path,
            format!(
                "[database]\nurl = \"{db_url}\"\n\n[auth]\njwt_secret = \"a-sufficiently-long-jwt-secret\"\nencryption_key = \"a-wrong-at-rest-key\"\n"
            ),
        )
        .unwrap();

        let cfg = crate::config::load_optional_config_file(config_path.to_str()).unwrap();
        let error = cmd_rotate_instance_key(
            None,
            cfg.as_ref(),
            KeyArgs::default(),
            crate::cli::InstanceKeyRotationReason::Compromised,
            true,
        )
        .await
        .expect_err("the command must preflight the configured encryption key");
        let message = format!("{error:#}");
        assert!(message.contains("check marker"), "{message}");
        assert!(
            rg_db::ops::instance_signing_key_ops::all(&db)
                .await
                .unwrap()
                .is_empty(),
            "the command must not write a new signing key after a failed preflight"
        );
    }

    /// Without `--yes` the refusal names the key that would go and what
    /// happens to it, which differs between the two reasons.
    #[tokio::test]
    async fn refusing_to_rotate_names_the_current_key_and_the_effect() {
        let dir = tempfile::tempdir().unwrap();
        let db_url =
            "sqlite://file:rotate-instance-key-history?mode=memory&cache=shared".to_string();
        let db = rg_db::connect_with_pool(
            &db_url,
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let key = "the-real-at-rest-key";
        rg_core::auth::key_check::ensure_encryption_key_check(&db, key)
            .await
            .unwrap();

        let config_path = dir.path().join("plombir-git.toml");
        crate::config::write_test_config(
            &config_path,
            format!(
                "[database]\nurl = \"{db_url}\"\n\n[auth]\njwt_secret = \"a-sufficiently-long-jwt-secret\"\nencryption_key = \"{key}\"\n"
            ),
        )
        .unwrap();
        let config = crate::config::load_optional_config_file(config_path.to_str()).unwrap();
        let ring =
            rg_core::auth::instance_key::establish(&db, "a-sufficiently-long-jwt-secret", key)
                .await
                .unwrap();
        let active = ring.active().kid().to_owned();

        use crate::cli::InstanceKeyRotationReason::{Compromised, Routine};
        for (reason, effect) in [(Routine, "retired"), (Compromised, "revoked")] {
            let message = format!(
                "{:#}",
                cmd_rotate_instance_key(None, config.as_ref(), KeyArgs::default(), reason, false)
                    .await
                    .expect_err("rotating without --yes must refuse")
            );
            assert!(message.contains(&active), "{message}");
            assert!(message.contains(effect), "{message}");
        }

        cmd_rotate_instance_key(None, config.as_ref(), KeyArgs::default(), Routine, true)
            .await
            .unwrap();
        let after = rg_core::auth::instance_key::load(&db, key).await.unwrap();
        assert_ne!(after.active().kid(), active);

        // The new active key cannot be revoked in place; the old one can.
        let refusal = format!(
            "{:#}",
            cmd_revoke_instance_key(
                after.active().kid().to_owned(),
                None,
                config.as_ref(),
                KeyArgs::default(),
                true
            )
            .await
            .expect_err("the active key must not be revoked without a replacement")
        );
        assert!(refusal.contains("--reason compromised"), "{refusal}");
        // Without --yes it names the key and refuses; the key stays retired.
        let refusal = format!(
            "{:#}",
            cmd_revoke_instance_key(
                active.to_uppercase(),
                None,
                config.as_ref(),
                KeyArgs::default(),
                false
            )
            .await
            .expect_err("revoking without --yes must refuse")
        );
        assert!(refusal.contains(&active), "{refusal}");
        assert!(refusal.contains("cannot be undone"), "{refusal}");
        // An upper-case kid is the same kid on every database.
        cmd_revoke_instance_key(
            active.to_uppercase(),
            None,
            config.as_ref(),
            KeyArgs::default(),
            true,
        )
        .await
        .unwrap();
        let after = rg_core::auth::instance_key::load(&db, key).await.unwrap();
        assert_eq!(
            after.find(&active).unwrap().status,
            rg_core::auth::instance_key::KeyStatus::Revoked
        );
    }

    #[test]
    fn sizes_are_reported_in_the_units_the_volume_uses() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1024 * 1024 * 3 / 2), "1.5 MiB");
    }

    /// The wiring, end to end: the subcommand resolves the root out of the
    /// config file the operator passed, reads the tree, and leaves it exactly
    /// as it found it. The report itself is asserted in
    /// `rg_core::deletion_inventory`; what can only break here is the path
    /// between a `--config` and that pass.
    #[tokio::test]
    async fn listing_tombstones_reads_the_configured_root_and_changes_nothing() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let repo_root = directory.path().join("data");
        let staged =
            repo_root.join("alice/site.git.deleted-7-0123456789abcdef0123456789abcdef/HEAD");
        std::fs::create_dir_all(staged.parent().expect("a parent")).expect("a staged tombstone");
        std::fs::write(&staged, b"ref: refs/heads/main").expect("write the staged file");
        // The other reported shape, so the printer's second arm runs here too.
        let staged_package = repo_root
            .join("_deleted/package-deletions/alice/demo/npm/foo/1.0.0")
            .join("fedcba9876543210fedcba9876543210")
            .join("foo-1.0.0.tgz");
        std::fs::create_dir_all(staged_package.parent().expect("a parent"))
            .expect("a staged package version");
        std::fs::write(&staged_package, b"package bytes").expect("write the staged package");

        let config_path = directory.path().join("plombir-git.toml");
        std::fs::write(
            &config_path,
            format!(
                "[server]\nrepo_root = \"{}\"\n",
                repo_root.display().to_string().replace('\\', "\\\\")
            ),
        )
        .expect("write the config file");
        // The config loader refuses a world-readable config file, the same way
        // it does in production.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600))
                .expect("narrow the config file");
        }

        let before = std::fs::read(&staged).expect("read the staged file");
        cmd_list_tombstones(None, Some(config_path.display().to_string()))
            .await
            .expect("listing tombstones must succeed against a real root");

        assert!(
            staged.exists() && staged_package.exists(),
            "an inventory reports; it does not finish the deletion it found"
        );
        assert_eq!(
            std::fs::read(&staged).expect("read the staged file again"),
            before
        );
    }
}
