//! Command-line interface definitions (clap).
//!
//! Every doc comment below is *help text*: clap's derive prints it verbatim
//! under `--help`, so `[server]` and `[database]` here name TOML sections of
//! `plombir-git.toml`, not markdown links. rustdoc reads them as shortcut
//! reference links and cannot resolve them; escaping them the way rustdoc
//! suggests would put literal backslashes in front of an operator reading
//! `plombir-git serve --help`. The workspace denies
//! `rustdoc::broken_intra_doc_links` for prose that is really documentation —
//! this file is a user interface that happens to be spelled in doc comments.
#![allow(rustdoc::broken_intra_doc_links)]

use clap::{Parser, Subcommand, ValueEnum};

use crate::runner::DEFAULT_RUNNER_CONFIG;

#[derive(Subcommand)]
pub(crate) enum PackageCmd {
    /// Publish a package file
    Publish {
        /// Package type: cargo, npm, generic, etc.
        pkg_type: String,

        /// Package name
        name: String,

        /// Version string
        version: String,

        /// Path to the package file to upload
        file: String,

        /// Owner of the target repository
        #[arg(long)]
        owner: String,

        /// Repository name
        #[arg(long)]
        repo: String,

        /// Access token for authentication (skips JWT auth)
        #[arg(long)]
        token: Option<String>,

        /// Plombir Git server URL (for token-based auth)
        #[arg(long, default_value = "http://localhost:8080")]
        server_url: String,

        /// Allow the publish token on a non-loopback plaintext HTTP server
        #[arg(long)]
        allow_insecure_http: bool,
    },

    /// List packages in a repository registry
    ///
    /// File-backed SQLite applies pending migrations before listing and requires
    /// every Plombir Git server using that database to be stopped.
    List {
        /// Owner of the repository
        owner: String,

        /// Repository name
        repo: String,

        /// Package type to list
        pkg_type: String,

        /// Database URL for direct DB access (SQLite, PostgreSQL, or MySQL)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// Find npm and Composer versions whose metadata is not their archive's
    ///
    /// Reads every stored archive again and names the versions whose
    /// dependencies, autoloading or other metadata was recorded wrongly when
    /// they were published. Reports only: nothing is changed, and the server
    /// may be running.
    Check {
        /// Root directory for git repositories
        /// [config: [server].repo_root] [default: ./repos]
        #[arg(long)]
        repo_root: Option<String>,

        /// Database URL for direct DB access (SQLite, PostgreSQL, or MySQL)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },
}

#[derive(Parser)]
#[command(name = "plombir-git", about = "A Git hosting platform written in Rust", version = env!("PLOMBIR_GIT_VERSION"))]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Commands,
}

/// Every subcommand that reads `[database].url` or `[server].repo_root` takes
/// its own `--config`, and none of the flags those keys feed carries a clap
/// `default_value` — see the note on [`Commands::Serve`]. Without that, a
/// deployment whose config file points at Postgres (or at `/data`) had
/// `plombir-git migrate` quietly create and migrate a *second*, empty
/// `./plombir-git.db`, and `plombir-git backup-db` "successfully" back up nothing.
#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Commands {
    /// Start the Plombir Git server
    ///
    /// Settings that also exist as a `--config` key resolve in the order
    /// CLI arg > config file > built-in default.
    // Hence every such flag is an `Option` with no clap `default_value`: a clap
    // default is indistinguishable from a value the operator typed, so with one
    // the config file could never win over "the flag was not passed". The
    // defaults live in `config::DEFAULT_*` and are named in each flag's help.
    Serve {
        /// Root directory for git repositories [config: [server].repo_root]
        /// [default: ./repos]
        #[arg(long)]
        repo_root: Option<String>,

        /// HTTP listen address [config: [server].http_addr]
        /// [default: 0.0.0.0:8080]
        #[arg(long)]
        http_addr: Option<String>,

        /// SSH listen address [config: [server].ssh_addr]
        /// [default: 0.0.0.0:2222]
        #[arg(long)]
        ssh_addr: Option<String>,

        /// Path to SSH host key [config: [server].host_key]
        #[arg(long)]
        host_key: Option<String>,

        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// JWT secret key (use a long random string in production)
        #[arg(long)]
        jwt_secret: Option<String>,

        /// Secret encrypting data at rest — TOTP secrets, CI secrets, mirror
        /// and LDAP passwords, SSO client secrets, OAuth tokens
        /// [config: [auth].encryption_key] [default: [auth].key_file]
        ///
        /// With no explicit source the server creates and reuses a durable key
        /// file, independent of `--jwt-secret`.
        #[arg(long)]
        encryption_key: Option<String>,

        /// Enable Docker runner for CI jobs with `image` field
        #[arg(long, default_value_t = false)]
        docker: bool,

        /// Use external runners instead of embedded runner for CI jobs
        #[arg(long, default_value_t = false)]
        external_runners: bool,

        /// Allow imageless CI jobs to run as a shell directly on the host.
        /// Off by default: on shared/public instances every job must use a
        /// Docker sandbox (`image:`) or a dedicated runner. Enable only on a
        /// trusted single-tenant server.
        #[arg(long, default_value_t = false)]
        allow_host_runner: bool,

        /// Rate limit: max requests per window per IP (0 = disabled)
        /// [config: [rate_limit].max] [default: 0]
        #[arg(long)]
        rate_limit_max: Option<u32>,

        /// Rate limit: window duration in seconds
        /// [config: [rate_limit].window_secs] [default: 60]
        #[arg(long)]
        rate_limit_window: Option<u64>,

        /// Comma-separated proxies — IP addresses or CIDR networks — whose
        /// X-Forwarded-For / X-Real-IP headers are trusted
        #[arg(long, value_delimiter = ',')]
        rate_limit_trusted_proxies: Vec<String>,

        /// SMTP server host (enables email notifications)
        #[arg(long)]
        smtp_host: Option<String>,

        /// SMTP server port [config: [smtp].port] [default: 587]
        #[arg(long)]
        smtp_port: Option<u16>,

        /// SMTP username
        #[arg(long)]
        smtp_user: Option<String>,

        /// SMTP password
        #[arg(long)]
        smtp_pass: Option<String>,

        /// SMTP from email address
        #[arg(long)]
        smtp_from: Option<String>,

        /// Path to TLS certificate file (PEM format, enables HTTPS)
        #[arg(long)]
        tls_cert: Option<String>,

        /// Path to TLS private key file (PEM format)
        #[arg(long)]
        tls_key: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// Log file path (enables file logging with rotation). If not set, logs to stderr only.
        #[arg(long)]
        log_file: Option<String>,

        /// Log line format: `text` for people, `json` for a log shipper
        /// [config: [logging].format] [default: text]
        #[arg(long, value_enum)]
        log_format: Option<crate::config::LogFormat>,

        /// Log rotation: rotate the log file once it reaches this many MB
        /// (keeping `max_files` older ones as app.log.1, app.log.2, …). Left
        /// unset the file appender rotates daily instead.
        /// [config: [logging].max_size_mb] [example: 10]
        #[arg(long)]
        log_max_size_mb: Option<u64>,

        /// Log rotation: max number of old log files to keep
        /// [config: [logging].max_files] [default: 5]
        #[arg(long)]
        log_max_files: Option<usize>,

        /// Atomically publish the actual bound HTTP and SSH addresses.
        /// Useful with `--http-addr 127.0.0.1:0 --ssh-addr 127.0.0.1:0`.
        /// The file contains `http=<addr>` and `ssh=<addr>` lines.
        #[arg(long)]
        listen_address_file: Option<String>,
    },

    /// Try Plombir Git out: a throwaway instance with nothing to prepare.
    ///
    /// NOT for production. Everything the server needs is created in the data
    /// directory on the first start — a `plombir-git.toml` holding a generated
    /// JWT secret, the SSH host key, the at-rest encryption key and a SQLite
    /// database — and reused on the next. Registration stays closed: the first
    /// account is the administrator and is created through the one-time setup
    /// link printed in the log. Every page carries a trial banner.
    ///
    /// Inside the container image the data directory defaults to the container
    /// layer, so `docker run --rm` takes the data with it. Keep it with a
    /// volume and `--data-dir /data`. For a real deployment use `serve` and
    /// deploy/README.md.
    Trial {
        /// Directory that holds the whole trial instance (created 0700)
        #[arg(long, default_value = "./plombir-git-trial")]
        data_dir: String,

        /// HTTP listen address
        #[arg(long, default_value = "0.0.0.0:8080")]
        http_addr: String,

        /// SSH listen address
        #[arg(long, default_value = "0.0.0.0:2222")]
        ssh_addr: String,

        /// The address a browser reaches this instance at, used only to print
        /// the setup link. Change it when the HTTP port is published under a
        /// different number or name.
        #[arg(long, default_value = "http://localhost:8080")]
        public_url: String,

        /// Atomically publish the actual bound HTTP and SSH addresses, as
        /// `serve --listen-address-file` does — for scripts that start a trial
        /// on port 0.
        #[arg(long)]
        listen_address_file: Option<String>,
    },

    /// Run database migrations and exit.
    ///
    /// File-backed SQLite migrations are offline-only: stop every Plombir Git
    /// server using this database first. The command checks that contract
    /// before opening its pool. PostgreSQL and MySQL are unaffected.
    Migrate {
        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// Generate a cryptographically strong JWT secret and print it to stdout.
    ///
    /// Use it to seed `[auth].jwt_secret`, `PLOMBIR_GIT_JWT_SECRET`, or
    /// `--jwt-secret` instead of copying a shared default:
    ///     plombir-git gen-secret
    ///     PLOMBIR_GIT_JWT_SECRET="$(plombir-git gen-secret)"
    GenSecret,

    /// Replace this instance's active Ed25519 signing key.
    ///
    /// The key signs release attestations and CI OIDC tokens and is published
    /// at `/api/v1/ci/oidc/jwks`. A running server switches to the new key
    /// within 30 seconds, without a restart.
    RotateInstanceKey {
        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// JWT signing secret [config: [auth].jwt_secret]
        /// [env: PLOMBIR_GIT_JWT_SECRET]
        #[arg(long)]
        jwt_secret: Option<String>,

        /// At-rest encryption key, which is what the stored key material is
        /// sealed with [config: [auth].encryption_key]
        /// [env: PLOMBIR_GIT_ENCRYPTION_KEY]
        #[arg(long)]
        encryption_key: Option<String>,

        /// The server's SSH host key: without `[auth].key_file` its encryption
        /// key is the file `encryption_key` beside it. Pass what `serve` is
        /// started with [config: [server].host_key]
        #[arg(long)]
        host_key: Option<String>,

        /// `routine`: the old key keeps verifying what it signed and stays in
        /// the JWKS for 10 minutes. `compromised`: the old key is revoked — it
        /// leaves the JWKS at once and its attestations are refused.
        #[arg(long, value_enum)]
        reason: InstanceKeyRotationReason,

        /// Confirm the rotation. Without it the command refuses and explains
        /// what would change.
        #[arg(long)]
        yes: bool,
    },

    /// Revoke a retired instance signing key by its kid.
    ///
    /// For a key already taken out of service — e.g. the key derived from
    /// `jwt_secret` that 0.4.3 retires on upgrade — when it turns out to be
    /// compromised. The active key cannot be revoked this way; rotate it with
    /// `--reason compromised`.
    RevokeInstanceKey {
        /// The key's `kid`, as `instance-key-status` prints it.
        kid: String,

        /// Confirm the revocation. It cannot be undone: every attestation the
        /// key signed is reported as signed by a revoked key from then on.
        #[arg(long)]
        yes: bool,

        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// JWT signing secret [config: [auth].jwt_secret]
        /// [env: PLOMBIR_GIT_JWT_SECRET]
        #[arg(long)]
        jwt_secret: Option<String>,

        /// At-rest encryption key, which is what the stored key material is
        /// sealed with [config: [auth].encryption_key]
        /// [env: PLOMBIR_GIT_ENCRYPTION_KEY]
        #[arg(long)]
        encryption_key: Option<String>,

        /// The server's SSH host key: without `[auth].key_file` its encryption
        /// key is the file `encryption_key` beside it. Pass what `serve` is
        /// started with [config: [server].host_key]
        #[arg(long)]
        host_key: Option<String>,
    },

    /// Print every instance signing key: kid, origin, status and dates.
    ///
    /// Read-only apart from recording the kid of a key carried over by the
    /// 0.4.3 migration, which needs the encryption key to compute.
    InstanceKeyStatus {
        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// JWT signing secret [config: [auth].jwt_secret]
        /// [env: PLOMBIR_GIT_JWT_SECRET]
        #[arg(long)]
        jwt_secret: Option<String>,

        /// At-rest encryption key, which is what the stored key material is
        /// sealed with [config: [auth].encryption_key]
        /// [env: PLOMBIR_GIT_ENCRYPTION_KEY]
        #[arg(long)]
        encryption_key: Option<String>,

        /// The server's SSH host key: without `[auth].key_file` its encryption
        /// key is the file `encryption_key` beside it. Pass what `serve` is
        /// started with [config: [server].host_key]
        #[arg(long)]
        host_key: Option<String>,
    },

    /// Re-encrypt every at-rest secret under a new encryption key.
    ///
    /// TOTP secrets, CI secrets, mirror and LDAP passwords, SSO client secrets
    /// and the instance signing key are opened with the old key and sealed with
    /// the new one, in a single transaction.
    ///
    /// Requires every Plombir Git server using this database to be stopped,
    /// `--dry-run` included, and refuses while one runs: a server keeps sealing
    /// new secrets with the old key, and nothing would open them afterwards.
    /// File-backed SQLite also holds its single write lock for the whole
    /// transaction, so ordinary user writes would fail with `database is
    /// locked`. On PostgreSQL and MySQL a server of an older version does not
    /// announce itself; make sure none runs.
    ///
    /// Start `--dry-run` first: it reports what every column would do and
    /// changes nothing. Afterwards, replace the configured key source or its
    /// `[auth].key_file` with the new secret.
    RotateEncryptionKey {
        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// JWT signing secret, used only to work out the current encryption key
        /// when `--old` is omitted [config: [auth].jwt_secret]
        /// [env: PLOMBIR_GIT_JWT_SECRET]
        #[arg(long)]
        jwt_secret: Option<String>,

        /// The key the database is encrypted with today. Defaults to the key
        /// this deployment resolves normally (PLOMBIR_GIT_ENCRYPTION_KEY ›
        /// [auth].encryption_key › [auth].key_file)
        #[arg(long)]
        old: Option<String>,

        /// The server's SSH host key: without `[auth].key_file` its encryption
        /// key is the file `encryption_key` beside it. Pass what `serve` is
        /// started with [config: [server].host_key]
        #[arg(long)]
        host_key: Option<String>,

        /// The key to re-encrypt onto. Generate one with `plombir-git gen-secret`
        #[arg(long)]
        new: String,

        /// Report what each column would do and change nothing
        #[arg(long)]
        dry_run: bool,

        /// Confirm the rewrite. Not needed with --dry-run
        #[arg(long)]
        yes: bool,
    },

    /// Rebuild or refresh full-text search indexes from main tables
    ///
    /// File-backed SQLite rebuilds all three indexes in one write transaction
    /// and holds the single write lock for the whole pass, which turns ordinary
    /// user writes into `database is locked` while it runs, so it requires
    /// every Plombir Git server using this database to be stopped. The command
    /// checks that contract before opening its pool. PostgreSQL and MySQL are
    /// unaffected.
    RebuildFts {
        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// Create a consistent SQLite database backup.
    BackupDb {
        /// SQLite database URL (e.g. sqlite://./plombir-git.db?mode=rwc)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// Output backup file path.
        output: String,

        /// Overwrite output if it already exists.
        #[arg(long, default_value_t = false)]
        force: bool,
    },

    /// Restore a SQLite database file from a backup.
    RestoreDb {
        /// SQLite database URL to restore into.
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// Backup file path to restore from.
        input: String,

        /// Replace an existing target database. It is kept beside the restored one
        /// as `<database>.before-restore-<UTC time>`.
        #[arg(long, default_value_t = false)]
        force: bool,
    },

    /// Create the first instance administrator, or promote an existing account
    ///
    /// The host-side alternative to the one-time setup token: on an empty
    /// instance this creates the account that the web form would otherwise
    /// need the token for, and the running server stops accepting the token.
    /// On an instance with accounts it either creates a new administrator or —
    /// when the username already exists — promotes that account. The password
    /// is read from the terminal, or from stdin with `--password-stdin`; it is
    /// never an argument, which `ps` would show to every account on the host.
    CreateAdmin {
        /// Username of the administrator to create or promote
        #[arg(long)]
        username: String,

        /// Email address of the new account. Required to create one; when the
        /// account exists, it must be that account's address, if given
        #[arg(long)]
        email: Option<String>,

        /// Read the password from standard input (first line) instead of prompting
        #[arg(long, default_value_t = false)]
        password_stdin: bool,

        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// Create a new bare repository (no DB record — for quick testing)
    CreateRepo {
        /// Owner username
        owner: String,

        /// Repository name (without .git suffix)
        name: String,

        /// Root directory for repositories
        /// [config: [server].repo_root] [default: ./repos]
        #[arg(long)]
        repo_root: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// [DEPRECATED] Run as a CI runner — use `plombir-git-runner run` instead
    ///
    /// Kept as an alias so existing invocations keep working: it now delegates to
    /// the very same implementation `plombir-git-runner run` uses, flag for flag.
    /// It used to be a second, much older copy of the runner that never read
    /// `runner.toml` (so every start registered a new runner) and had no
    /// heartbeat, workspace snapshot, job timeout or cache.
    ///
    /// Settings that also exist as a `--config` key resolve in the order
    /// CLI arg > config file > built-in default. The defaults are the runner's
    /// own and are stated by `plombir-git-runner run --help`; this alias does not
    /// restate them, so there is one page to keep true instead of two.
    // Hence `--server` is an `Option` with no clap `default_value`: a clap
    // default is indistinguishable from a value the operator typed, so with one
    // the config file's `server` could never win over "the flag was not passed".
    //
    // The `[default: …]` note this help used to carry was a third copy of
    // `rg_runner`'s `config::DEFAULT_SERVER`, in a crate that constant is not
    // visible from — nothing could have bound it, so it could only drift. What
    // keeps a re-added one honest is a check in the crate that owns the value:
    // `rg-runner/src/config.rs::the_deprecated_alias_promises_no_runner_default_of_its_own`.
    Runner {
        /// Plombir Git server URL [config: server]
        #[arg(long)]
        server: Option<String>,

        /// Allow admin/runner tokens on a non-loopback plaintext HTTP server
        /// [config: allow_insecure_http]
        #[arg(long)]
        allow_insecure_http: bool,

        /// Repository used when this alias needs to register [config: repository]
        #[arg(long)]
        repository: Option<String>,

        /// Runner name [config: name] [default: system hostname]
        #[arg(long)]
        name: Option<String>,

        /// Legacy comma-separated runner labels [config: labels]
        #[arg(long)]
        labels: Option<String>,

        /// One runner label, repeatable; preserves commas verbatim [config: labels]
        #[arg(long = "label", conflicts_with = "labels")]
        label: Vec<String>,

        /// Existing runner ID (used with --token) [config: runner_id]
        #[arg(long)]
        runner_id: Option<i64>,

        /// Existing runner token (skip registration) [config: token]
        #[arg(long)]
        token: Option<String>,

        /// Admin user JWT used only when this command needs to register a runner
        #[arg(long)]
        auth_token: Option<String>,

        /// Path to the runner config file, written by
        /// `plombir-git-runner register --save`
        #[arg(long, default_value = DEFAULT_RUNNER_CONFIG)]
        config: String,
    },

    /// Import a repository from GitHub or GitLab
    ///
    /// File-backed SQLite applies pending migrations before importing and
    /// requires every Plombir Git server using that database to be stopped.
    Import {
        /// Source platform: "github" or "gitlab"
        #[arg(value_parser = ["github", "gitlab"])]
        platform: String,

        /// Source repository URL (e.g., <https://github.com/user/repo>)
        source_url: String,

        /// Target owner in Plombir Git
        #[arg(long)]
        target_owner: String,

        /// Target repository name (defaults to source repo name)
        #[arg(long)]
        target_name: Option<String>,

        /// API access token for the source platform
        #[arg(long)]
        token: Option<String>,

        /// Make the repository this import creates public; it is private
        /// otherwise. An existing target keeps its visibility
        #[arg(long)]
        public: bool,

        /// Root directory for repositories
        /// [config: [server].repo_root] [default: ./repos]
        #[arg(long)]
        repo_root: Option<String>,

        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// Skip importing the repository itself
        #[arg(long)]
        skip_repo: bool,

        /// Skip importing issues
        #[arg(long)]
        skip_issues: bool,

        /// Skip importing pull/merge requests
        #[arg(long)]
        skip_prs: bool,

        /// Skip importing labels
        #[arg(long)]
        skip_labels: bool,

        /// Skip importing milestones
        #[arg(long)]
        skip_milestones: bool,

        /// Skip importing releases
        #[arg(long)]
        skip_releases: bool,

        /// Also import wiki pages
        #[arg(long)]
        import_wiki: bool,
    },

    /// Index a repository for code search
    IndexRepo {
        /// Repository to index, in the format "owner/name"
        repo_slug: String,

        /// Root directory for repositories
        /// [config: [server].repo_root] [default: ./repos]
        #[arg(long)]
        repo_root: Option<String>,

        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,

        /// Git ref to index (default: repository's default branch)
        #[arg(long)]
        ref_name: Option<String>,
    },

    /// List the tombstones interrupted deletions left in the storage root
    ///
    /// Reports and decides nothing: nothing is moved, removed or created. A
    /// deletion moves live bytes aside before it deletes the metadata, and one
    /// killed mid-flight leaves them there. `serve` finishes the ones its
    /// journal recorded; this lists the ones from before that journal existed,
    /// which only a person with the database open can settle.
    ListTombstones {
        /// Root directory for git repositories
        /// [config: [server].repo_root] [default: ./repos]
        #[arg(long)]
        repo_root: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// Take every second factor off an account whose owner can no longer pass it
    ///
    /// For an authenticator that is gone, or one a stolen session armed and
    /// the owner never held: a password reset ends at the second factor, so
    /// this is the way back in. Every session is signed out, the TOTP factor
    /// with its unused backup codes and every passkey are removed, and the
    /// action is journalled. The same work as `POST /admin/users/{id}/mfa/reset`,
    /// for the instance whose only administrator is the one locked out.
    ResetMfa {
        /// The account's username
        username: String,

        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// Give an organization a person for an owner
    ///
    /// For an organization nobody can manage any more, because its owners are
    /// bots or blocked accounts: only an owner who is signed in can appoint
    /// another. The account becomes an owner, as a new member if it was none;
    /// whoever held the role keeps it, and the new owner can take it away. The
    /// owners are told and the action is journalled. The server keeps running.
    SetOrgOwner {
        /// The organization's name
        org: String,

        /// The username of the person who becomes its owner
        username: String,

        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// Turn maintenance mode off from the host
    ///
    /// For an instance nobody can sign in to: the same change an administrator
    /// makes under Admin → Settings, recorded in the audit log and announced to
    /// every administrator. A running server notices it within ten seconds; it
    /// does not have to be stopped or restarted.
    DisableMaintenance {
        /// Database URL (sqlite://, postgres://, or mysql://)
        /// [config: [database].url] [default: sqlite://./plombir-git.db?mode=rwc]
        #[arg(long)]
        db_url: Option<String>,

        /// Path to TOML configuration file; a flag passed on the command line
        /// wins over the corresponding config key
        #[arg(long)]
        config: Option<String>,
    },

    /// Manage package registry
    Package {
        #[command(subcommand)]
        cmd: PackageCmd,
    },
}

/// Why the active instance signing key is being replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum InstanceKeyRotationReason {
    Routine,
    Compromised,
}

/// Ownership boundary for files a top-level CLI command may create.
///
/// This match is deliberately exhaustive. Adding a subcommand now requires an
/// explicit decision: inherit `[server].state_permissions`, preserve an
/// operator-selected output path, create no local state, or delegate to an
/// entrypoint that installs its own policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StateCreationContract<'a> {
    ServerOwned { config: Option<&'a str> },
    OperatorOwnedOutput,
    NoLocalState,
    EntrypointOwned,
}

impl Commands {
    pub(crate) fn state_creation_contract(&self) -> StateCreationContract<'_> {
        match self {
            Self::Migrate { config, .. }
            | Self::RotateInstanceKey { config, .. }
            | Self::RevokeInstanceKey { config, .. }
            | Self::InstanceKeyStatus { config, .. }
            | Self::RotateEncryptionKey { config, .. }
            | Self::RebuildFts { config, .. }
            | Self::RestoreDb { config, .. }
            | Self::CreateRepo { config, .. }
            | Self::CreateAdmin { config, .. }
            | Self::Import { config, .. }
            | Self::IndexRepo { config, .. }
            | Self::ResetMfa { config, .. }
            | Self::SetOrgOwner { config, .. }
            | Self::DisableMaintenance { config, .. } => StateCreationContract::ServerOwned {
                config: config.as_deref(),
            },
            Self::Package {
                cmd: PackageCmd::List { config, .. } | PackageCmd::Check { config, .. },
            } => StateCreationContract::ServerOwned {
                config: config.as_deref(),
            },
            // The destination is a positional path chosen by the operator. It
            // is not server-owned state merely because its bytes came from the
            // server database.
            Self::BackupDb { .. } => StateCreationContract::OperatorOwnedOutput,
            Self::GenSecret
            | Self::ListTombstones { .. }
            | Self::Package {
                cmd: PackageCmd::Publish { .. },
            } => StateCreationContract::NoLocalState,
            // The long-running entrypoints resolve and install their own
            // policy after loading their richer configuration. `trial` creates
            // its data directory and config owner-only by hand before handing
            // over to `serve`, which installs the policy as usual.
            Self::Serve { .. } | Self::Trial { .. } | Self::Runner { .. } => {
                StateCreationContract::EntrypointOwned
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    use super::{Cli, Commands, PackageCmd, DEFAULT_RUNNER_CONFIG};
    use clap::{CommandFactory, Parser};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    #[test]
    fn production_source_views_are_literal_aware_and_range_based() {
        const SAMPLE: &str = r#####"
const BEFORE: &str = "before";
const NORMAL: &str = "normal
#[cfg(test)]
literal";
const RAW: &str = r#"raw
#[cfg(test)]
literal"#;
const BYTE: &[u8] = b"byte
#[cfg(test)]
literal";
const DOC_DECOY: &str = "/// [config: literal]";
// [config: ordinary-comment]
#[cfg(test)]
mod early_tests {
    /// [config: test-doc]
    const TEST_ONLY: &str = "fixture";
}
/// [config: production-doc]
const AFTER: &str = "after";
"#####;

        let production = rust_source::production_rust_source(SAMPLE);
        assert_eq!(production.len(), SAMPLE.len());
        assert_eq!(
            production.match_indices('\n').collect::<Vec<_>>(),
            SAMPLE.match_indices('\n').collect::<Vec<_>>(),
            "a production view must preserve every original line and byte offset"
        );
        for declaration in ["const NORMAL", "const RAW", "const BYTE", "const AFTER"] {
            assert!(
                production.contains(declaration),
                "the production view lost `{declaration}` after a delimiter-shaped literal or \
                 an earlier test item"
            );
        }
        assert!(
            !production.contains("TEST_ONLY"),
            "a complete #[cfg(test)] item remained visible in the production view"
        );

        let code = rust_source::production_rust_code_only(SAMPLE);
        assert!(code.contains("const AFTER"));
        assert!(!code.contains("TEST_ONLY"));
        assert!(!code.contains("[config: literal]"));

        let code_and_docs = rust_source::production_rust_code_with_doc_comments(SAMPLE);
        assert!(code_and_docs.contains("[config: production-doc]"));
        for decoy in [
            "[config: literal]",
            "[config: ordinary-comment]",
            "[config: test-doc]",
        ] {
            assert!(
                !code_and_docs.contains(decoy),
                "non-production doc fact `{decoy}` remained visible"
            );
        }
        assert!(code_and_docs.contains("const AFTER"));
    }

    /// A production view has to read the `cfg` predicate, not the attribute
    /// line.
    ///
    /// `#[cfg(all(test, unix))]` gates an item to test builds exactly as
    /// `#[cfg(test)]` does, and a view that compared the line to that literal
    /// let such a module enter every workspace census as production code — a
    /// false red where the census forbids something and a false green where it
    /// demands it (card_38d725506ec6). The other direction has to keep holding:
    /// `any(test, …)` and `not(test)` items DO compile without `cfg(test)`, so
    /// blanking them would hide production code from the same censuses.
    #[test]
    fn production_source_views_read_the_cfg_predicate_not_the_attribute_line() {
        const SAMPLE: &str = r#####"
#[cfg(all(test, unix))]
mod folded_tests {
    const FOLDED_TEST_ONLY: &str = "fixture";
}
#[cfg(all(
    test,
    windows
))]
mod wrapped_tests {
    const WRAPPED_TEST_ONLY: &str = "fixture";
}
#[cfg(all(feature = "extra", unix))]
mod feature_gated {
    const FEATURE_GATED: &str = "production";
}
#[cfg(any(test, unix))]
mod either_way {
    const ANY_TEST: &str = "production";
}
#[cfg(not(test))]
mod production_half {
    const NOT_TEST: &str = "production";
}
#[cfg(test)]
#[cfg(unix)]
mod split_tests {
    const SPLIT_TEST_ONLY: &str = "fixture";
}
const AFTER: &str = "after";
"#####;

        let code = rust_source::production_rust_code_only(SAMPLE);
        assert_eq!(
            code.len(),
            SAMPLE.len(),
            "blanking a test item must keep the view byte-aligned with the source"
        );
        for hidden in ["FOLDED_TEST_ONLY", "WRAPPED_TEST_ONLY", "SPLIT_TEST_ONLY"] {
            assert!(
                !code.contains(hidden),
                "`{hidden}` sits in a test-only item and stayed visible to production censuses"
            );
        }
        for visible in ["FEATURE_GATED", "ANY_TEST", "NOT_TEST", "const AFTER"] {
            assert!(
                code.contains(visible),
                "`{visible}` is compiled into a non-test build and was blanked from the \
                 production view"
            );
        }

        let production = rust_source::production_rust_source(SAMPLE);
        assert!(!production.contains("FOLDED_TEST_ONLY"));
        assert!(production.contains("NOT_TEST"));
    }

    /// The `(verdict, attribute)` rows of the shared parity table.
    ///
    /// Records are separated by a blank line; the first non-comment line of a
    /// record is the verdict, and every line under it is the attribute,
    /// verbatim, so a rustfmt-wrapped predicate survives the round trip.
    /// `scripts/cfg-test-reader-contract-check.mjs` parses the same bytes the
    /// same way — the format is line-oriented precisely so that the parsers
    /// cannot become the place where the two halves disagree.
    fn parity_rows(table: &str) -> Vec<(String, String)> {
        let normalised = table.replace("\r\n", "\n");
        let mut rows = Vec::new();
        for block in normalised.split("\n\n") {
            let mut lines = block
                .lines()
                .filter(|line| !line.trim_start().starts_with("//") && !line.trim().is_empty());
            let Some(verdict) = lines.next() else {
                continue;
            };
            rows.push((
                verdict.trim().to_owned(),
                lines.collect::<Vec<_>>().join("\n"),
            ));
        }
        rows
    }

    /// The Rust and JavaScript views must answer ONE fixture table the same
    /// way.
    ///
    /// The two halves decide the same question for the same censuses, and they
    /// have already drifted apart in opposite directions at the same moment:
    /// the JavaScript one matched the bare `test` atom and blanked `not(test)`
    /// production code (card_fc3daaf07a4c), while this one compared the line to
    /// the literal `#[cfg(test)]` and let a folded predicate through
    /// (card_38d725506ec6). Neither test could see the other, because each half
    /// carried its own fixtures.
    ///
    /// So the fixtures live in one file now.
    /// `scripts/cfg-test-reader-contract-check.mjs` runs these very rows
    /// through `cfgTestItemRanges`, and a row the two answer differently is red
    /// on one side or the other by construction.
    #[test]
    fn the_shared_parity_table_reads_the_same_here_as_in_the_javascript_half() {
        const TABLE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/cfg-test-attribute-parity.txt"
        ));
        // The same floor the JavaScript half holds: a table emptied or
        // truncated agrees about less and less while both halves stay green.
        const MIN_ROWS: usize = 16;
        const PROBE: &str = "probe_item_marker";

        let rows = parity_rows(TABLE);
        assert!(
            rows.len() >= MIN_ROWS,
            "the shared parity table holds {} row(s), fewer than the {MIN_ROWS} both halves are \
             held to",
            rows.len()
        );

        for (index, (verdict, attribute)) in rows.iter().enumerate() {
            let row = index + 1;
            assert!(
                verdict == "test-only" || verdict == "production",
                "parity table row {row} states the verdict `{verdict}`, which is neither \
                 `test-only` nor `production`"
            );
            assert!(
                !attribute.trim().is_empty(),
                "parity table row {row} states a verdict with no attribute under it"
            );

            let probe = format!("{attribute}\nmod {PROBE} {{}}\n");
            let answered = if rust_source::production_rust_code_only(&probe).contains(PROBE) {
                "production"
            } else {
                "test-only"
            };
            assert_eq!(
                answered,
                verdict.as_str(),
                "parity table row {row}: this view reads `{attribute}` as {answered}, the shared \
                 table says {verdict}. The JavaScript twin in \
                 scripts/lib/rust-consumer-contract.mjs answers the same rows, so the two views no \
                 longer agree about what a production build compiles"
            );
        }
    }

    /// `(db_url, repo_root, config)` as parsed, for the subcommands that carry
    /// any of the three.
    fn knobs(cmd: &Commands) -> (Option<&str>, Option<&str>, Option<&str>) {
        match cmd {
            Commands::Serve {
                db_url,
                repo_root,
                config,
                ..
            } => (db_url.as_deref(), repo_root.as_deref(), config.as_deref()),
            Commands::Migrate { db_url, config }
            | Commands::RebuildFts { db_url, config }
            | Commands::CreateAdmin { db_url, config, .. }
            | Commands::BackupDb { db_url, config, .. }
            | Commands::RestoreDb { db_url, config, .. }
            | Commands::RotateInstanceKey { db_url, config, .. }
            | Commands::RevokeInstanceKey { db_url, config, .. }
            | Commands::InstanceKeyStatus { db_url, config, .. }
            | Commands::RotateEncryptionKey { db_url, config, .. }
            | Commands::ResetMfa { db_url, config, .. }
            | Commands::SetOrgOwner { db_url, config, .. }
            | Commands::DisableMaintenance { db_url, config } => {
                (db_url.as_deref(), None, config.as_deref())
            }
            Commands::CreateRepo {
                repo_root, config, ..
            }
            | Commands::ListTombstones { repo_root, config } => {
                (None, repo_root.as_deref(), config.as_deref())
            }
            Commands::Import {
                db_url,
                repo_root,
                config,
                ..
            }
            | Commands::IndexRepo {
                db_url,
                repo_root,
                config,
                ..
            } => (db_url.as_deref(), repo_root.as_deref(), config.as_deref()),
            Commands::Package {
                cmd: PackageCmd::List { db_url, config, .. },
            } => (db_url.as_deref(), None, config.as_deref()),
            Commands::Package {
                cmd:
                    PackageCmd::Check {
                        db_url,
                        repo_root,
                        config,
                    },
            } => (db_url.as_deref(), repo_root.as_deref(), config.as_deref()),
            _ => panic!("subcommand under test carries no db_url/repo_root/config"),
        }
    }

    /// Every one-shot invocation that has to be able to read the config file,
    /// carrying nothing beyond what clap requires of it — never `--db-url`,
    /// `--repo-root` or `--config`, which is what the two tests below assert
    /// about.
    ///
    /// Kept in step with the declaration by
    /// [`flagless_invocations_lists_every_config_backed_subcommand`]: the list
    /// has to be written out (only a person knows a runnable positional), but
    /// which subcommands belong on it is clap's to say.
    const FLAGLESS_INVOCATIONS: &[&[&str]] = &[
        &["plombir-git", "serve"],
        &["plombir-git", "migrate"],
        &["plombir-git", "rebuild-fts"],
        &["plombir-git", "backup-db", "out.db"],
        &["plombir-git", "restore-db", "in.db"],
        &["plombir-git", "create-repo", "alice", "site"],
        &[
            "plombir-git",
            "create-admin",
            "--username",
            "alice",
            "--email",
            "alice@example.com",
        ],
        &["plombir-git", "rotate-instance-key", "--reason", "routine"],
        &["plombir-git", "revoke-instance-key", "0123456789abcdef"],
        &["plombir-git", "instance-key-status"],
        &[
            "plombir-git",
            "rotate-encryption-key",
            "--new",
            "replacement",
        ],
        &[
            "plombir-git",
            "import",
            "github",
            "https://github.com/alice/site",
            "--target-owner",
            "alice",
        ],
        &["plombir-git", "index-repo", "alice/site"],
        &["plombir-git", "list-tombstones"],
        &["plombir-git", "reset-mfa", "alice"],
        &["plombir-git", "set-org-owner", "team", "alice"],
        &["plombir-git", "disable-maintenance"],
        &["plombir-git", "package", "list", "alice", "site", "cargo"],
        &["plombir-git", "package", "check"],
    ];

    /// `create-admin` takes the account as flags and its password never: a
    /// password on argv is readable in `ps` by every account on the host
    /// (security audit finding #13).
    #[test]
    fn create_admin_takes_a_username_and_email_and_never_a_password_flag() {
        let cli = Cli::try_parse_from([
            "plombir-git",
            "create-admin",
            "--username",
            "root",
            "--email",
            "root@example.com",
        ])
        .expect("the two identity flags are enough");
        let Commands::CreateAdmin {
            username,
            email,
            password_stdin,
            db_url,
            config,
        } = cli.command
        else {
            panic!("parsed into another subcommand");
        };
        assert_eq!(username, "root");
        assert_eq!(email.as_deref(), Some("root@example.com"));
        assert!(!password_stdin, "the terminal prompt is the default");
        assert_eq!(db_url, None);
        assert_eq!(config, None);

        let cli = Cli::try_parse_from([
            "plombir-git",
            "create-admin",
            "--username",
            "root",
            "--email",
            "root@example.com",
            "--password-stdin",
            "--db-url",
            "sqlite:///tmp/x.db",
        ])
        .expect("--password-stdin and --db-url are accepted");
        let Commands::CreateAdmin {
            password_stdin,
            db_url,
            ..
        } = cli.command
        else {
            panic!("parsed into another subcommand");
        };
        assert!(password_stdin);
        assert_eq!(db_url.as_deref(), Some("sqlite:///tmp/x.db"));

        assert!(
            Cli::try_parse_from(["plombir-git", "create-admin", "--email", "root@example.com"])
                .is_err(),
            "--username is required"
        );
        let Commands::CreateAdmin { email, .. } =
            Cli::try_parse_from(["plombir-git", "create-admin", "--username", "root"])
                .expect("promoting an existing account needs no address")
                .command
        else {
            panic!("parsed into another subcommand");
        };
        assert_eq!(email, None);
        assert!(
            Cli::try_parse_from([
                "plombir-git",
                "create-admin",
                "--username",
                "root",
                "--email",
                "root@example.com",
                "--password",
                "hunter2",
            ])
            .is_err(),
            "a --password flag must not exist"
        );
    }

    /// The root cause of the ignored-config bug: a clap `default_value` on
    /// `--db-url` / `--repo-root` makes "flag not passed" indistinguishable from
    /// a value the operator typed, so the config file can never win. Every knob
    /// with a config-file equivalent must therefore parse to `None`, and the
    /// built-in default must live in `crate::config::DEFAULT_*` instead.
    #[test]
    fn config_backed_flags_have_no_clap_default() {
        for argv in FLAGLESS_INVOCATIONS {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let (db_url, repo_root, config) = knobs(&cli.command);
            assert_eq!(
                db_url, None,
                "{argv:?} db_url must not carry a clap default"
            );
            assert_eq!(
                repo_root, None,
                "{argv:?} repo_root must not carry a clap default"
            );
            assert_eq!(config, None, "{argv:?} must not invent a config path");
        }
    }

    #[test]
    fn serve_accepts_a_file_for_publishing_ephemeral_listen_addresses() {
        let cli = Cli::try_parse_from([
            "plombir-git",
            "serve",
            "--http-addr",
            "127.0.0.1:0",
            "--ssh-addr",
            "127.0.0.1:0",
            "--listen-address-file",
            "/tmp/plombir-git-listen-addresses",
        ])
        .unwrap();

        let Commands::Serve {
            http_addr,
            ssh_addr,
            listen_address_file,
            ..
        } = cli.command
        else {
            panic!("serve arguments parsed as another subcommand");
        };
        assert_eq!(http_addr.as_deref(), Some("127.0.0.1:0"));
        assert_eq!(ssh_addr.as_deref(), Some("127.0.0.1:0"));
        assert_eq!(
            listen_address_file.as_deref(),
            Some("/tmp/plombir-git-listen-addresses")
        );
    }

    /// The other half of the contract: every one of those subcommands accepts
    /// `--config`, so a config-only deployment can run them without repeating
    /// the database URL (and getting it wrong).
    #[test]
    fn every_config_backed_subcommand_accepts_a_config_flag() {
        for argv in FLAGLESS_INVOCATIONS {
            let mut argv: Vec<&str> = argv.to_vec();
            argv.extend(["--config", "/etc/plombir-git/plombir-git.toml"]);
            let cli = Cli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let (_, _, config) = knobs(&cli.command);
            assert_eq!(
                config,
                Some("/etc/plombir-git/plombir-git.toml"),
                "{argv:?}"
            );
        }
    }

    /// The deprecated `runner` alias must be able to reach `runner.toml` at all:
    /// it used to have no `--config` whatsoever, so the file written by
    /// `plombir-git-runner register --save` was unreachable and every start
    /// registered a brand-new runner. Its `--server` must also parse to `None`,
    /// for the same reason `--db-url` does — a clap default would shadow the
    /// file's `server` key forever.
    #[test]
    fn the_runner_alias_reads_the_same_config_file_as_plombir_git_runner() {
        let cli = Cli::try_parse_from(["plombir-git", "runner"]).unwrap();
        let Commands::Runner {
            server,
            runner_id,
            token,
            config,
            ..
        } = cli.command
        else {
            panic!("expected runner");
        };
        assert_eq!(
            config, DEFAULT_RUNNER_CONFIG,
            "the alias must default to the path `plombir-git-runner register --save` writes"
        );
        assert_eq!(server, None, "--server must not carry a clap default");
        assert_eq!(runner_id, None);
        assert_eq!(token, None);

        let cli = Cli::try_parse_from(["plombir-git", "runner", "--config", "/data/runner.toml"])
            .expect("the alias must accept --config");
        let Commands::Runner { config, .. } = cli.command else {
            panic!("expected runner");
        };
        assert_eq!(config, "/data/runner.toml");
    }

    /// The alias exists to keep old invocations working, so every flag the
    /// pre-deprecation command accepted must still parse — plus `--labels`,
    /// which it lacked and `plombir-git-runner run` has.
    #[test]
    fn the_runner_alias_still_accepts_every_flag_it_used_to() {
        let cli = Cli::try_parse_from([
            "plombir-git",
            "runner",
            "--server",
            "https://ci.example.com",
            "--name",
            "builder-1",
            "--labels",
            "docker,linux",
            "--runner-id",
            "7",
            "--token",
            "tok",
            "--auth-token",
            "jwt",
        ])
        .expect("the documented pre-deprecation flags must keep parsing");
        let Commands::Runner {
            server,
            name,
            labels,
            runner_id,
            token,
            auth_token,
            ..
        } = cli.command
        else {
            panic!("expected runner");
        };
        assert_eq!(server.as_deref(), Some("https://ci.example.com"));
        assert_eq!(name.as_deref(), Some("builder-1"));
        assert_eq!(labels.as_deref(), Some("docker,linux"));
        assert_eq!(runner_id, Some(7));
        assert_eq!(token.as_deref(), Some("tok"));
        assert_eq!(auth_token.as_deref(), Some("jwt"));
    }

    #[test]
    fn the_runner_alias_preserves_repeated_structural_labels() {
        let cli = Cli::try_parse_from([
            "plombir-git",
            "runner",
            "--label",
            "gpu,a100",
            "--label",
            " linux ",
        ])
        .expect("the alias must expose the lossless runner-label input");
        let Commands::Runner { label, .. } = cli.command else {
            panic!("expected runner");
        };

        assert_eq!(label, ["gpu,a100", " linux "]);
    }

    /// The card's acceptance check, end to end through clap, the real config
    /// loader and the real resolver: `plombir-git migrate --config <file>` with no
    /// `--db-url` must reach the Postgres URL from the file, not the built-in
    /// SQLite default — and an explicit `--db-url` must still win.
    #[test]
    fn migrate_resolves_the_database_url_from_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plombir-git.toml");
        crate::config::write_test_config(
            &path,
            "[database]\nurl = \"postgres://forge:pw@db.internal/plombir_git\"\n",
        )
        .unwrap();
        let path = path.to_str().unwrap();

        let cli = Cli::try_parse_from(["plombir-git", "migrate", "--config", path]).unwrap();
        let Commands::Migrate { db_url, config } = cli.command else {
            panic!("expected migrate");
        };
        let cfg = crate::config::load_optional_config_file(config.as_deref()).unwrap();
        assert_eq!(
            crate::config::resolve_db_url(db_url, cfg.as_ref()),
            "postgres://forge:pw@db.internal/plombir_git"
        );

        let cli = Cli::try_parse_from([
            "plombir-git",
            "migrate",
            "--config",
            path,
            "--db-url",
            "sqlite://./explicit.db?mode=rwc",
        ])
        .unwrap();
        let Commands::Migrate { db_url, config } = cli.command else {
            panic!("expected migrate");
        };
        let cfg = crate::config::load_optional_config_file(config.as_deref()).unwrap();
        assert_eq!(
            crate::config::resolve_db_url(db_url, cfg.as_ref()),
            "sqlite://./explicit.db?mode=rwc"
        );
    }

    // ---------------------------------------------------------------------
    // The operator-facing surface: the flags a page invites you to copy, the
    // config keys `--help` names as their equivalent, and the environment
    // variables the deploy guide tells you to set.
    //
    // `config.rs` already holds the config-file half of this contract (the
    // shipped template against the model, `ARCHITECTURE.md`'s section list
    // against the model). What is checked below is the other three surfaces an
    // operator reads before ever opening `plombir-git.toml` — none of which any
    // compiler sees. Renaming a flag turns a documented quick-start into
    // `error: unexpected argument`, and renaming a config key turns the help
    // text that names its equivalent into a quiet lie.
    // ---------------------------------------------------------------------

    /// The production code and doc comments of `cli.rs`. The `--help` an
    /// operator reads is generated from the doc comments in it, so the marker
    /// scan below reads the declaration itself rather than a list kept beside it.
    fn production_cli_source() -> String {
        rust_source::production_rust_code_with_doc_comments(include_str!("cli.rs"))
    }

    /// `include_str!` rather than a runtime read: the paths resolve at compile
    /// time (a moved or renamed page breaks the build instead of silently
    /// skipping the check) and editing either page rebuilds — and therefore
    /// re-runs — the tests below.
    const README_MD: &str = include_str!("../../../README.md");
    const DEPLOY_README_MD: &str = include_str!("../../../deploy/README.md");
    /// Where the README's from-source quick start and its `serve` flag table
    /// went when the README became a one-screen front page (card_fbe97fcbad2a).
    const INSTALL_MD: &str = include_str!("../../../docs/install.md");
    /// Where the README's subcommand inventory went, for the same reason.
    const CLI_MD: &str = include_str!("../../../docs/cli.md");
    /// The runner and MCP pages, which carry the variables those binaries read.
    const RUNNER_MD: &str = include_str!("../../../docs/runner.md");
    const MCP_MD: &str = include_str!("../../../docs/mcp.md");

    /// Every `--long-flag` token in `text` — the spelling both the runnable
    /// quick-start block and the flag table use.
    ///
    /// A match has to start at a word boundary and continue into a letter, so
    /// that neither a hyphenated word in prose nor a markdown table's
    /// `|------|` separator row can be read as a flag.
    fn long_flags(text: &str) -> BTreeSet<&str> {
        let mut flags = BTreeSet::new();

        for (index, _) in text.match_indices("--") {
            let preceded_by_word = text[..index]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '-');
            if preceded_by_word {
                continue;
            }

            let tail = &text[index + 2..];
            if !tail.starts_with(|c: char| c.is_ascii_alphanumeric()) {
                continue;
            }
            let len = tail
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .unwrap_or(tail.len());
            flags.insert(&text[index..index + 2 + len]);
        }

        flags
    }

    /// The rows of the first markdown table that follows `lead`, split into
    /// trimmed cells.
    fn first_table_rows<'a>(page: &'a str, lead: &str) -> Vec<Vec<&'a str>> {
        let table = page
            .split_once(lead)
            .map(|(_, rest)| rest)
            .unwrap_or_else(|| panic!("the page must keep the `{lead}` table this test checks"));

        table
            .lines()
            .skip_while(|line| !line.starts_with('|'))
            .take_while(|line| line.starts_with('|'))
            .map(|line| line.trim_matches('|').split('|').map(str::trim).collect())
            .collect()
    }

    /// The rows of that table as their leading cell — which is where every
    /// documented table puts the name.
    fn first_table_cells<'a>(page: &'a str, lead: &str) -> Vec<&'a str> {
        first_table_rows(page, lead)
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .collect()
    }

    /// The line that introduces the README's table of `serve` flags.
    const SERVE_FLAG_TABLE_LEAD: &str = "Common `serve` flags:";

    /// The start of the runnable `serve` invocation the README offers to copy.
    const SERVE_QUICKSTART_LEAD: &str = "./target/release/plombir-git serve";

    /// Every `serve` flag the README shows an operator, from both places it
    /// shows them: the command it invites you to paste into a shell, and the
    /// table below it.
    fn readme_serve_flags() -> BTreeSet<&'static str> {
        let quickstart = INSTALL_MD
            .split_once(SERVE_QUICKSTART_LEAD)
            .and_then(|(_, rest)| rest.split_once("```"))
            .map(|(block, _)| block)
            .unwrap_or_else(|| {
                panic!(
                    "docs/install.md must keep the fenced `{SERVE_QUICKSTART_LEAD}` example — \
                     it is the first command an operator installing from source runs"
                )
            });

        let mut flags = long_flags(quickstart);
        let mut rows_with_a_flag = 0;

        for cell in first_table_cells(INSTALL_MD, SERVE_FLAG_TABLE_LEAD) {
            let named = long_flags(cell);
            if !named.is_empty() {
                rows_with_a_flag += 1;
            }
            flags.extend(named);
        }

        // A floor, not a count: it fails loudly if the table parser stops
        // matching rows and the test quietly checks the quick-start alone.
        assert!(
            rows_with_a_flag >= 10,
            "only {rows_with_a_flag} rows of the README's `serve` flag table named a flag — \
             the table scanner has stopped matching them"
        );

        flags
    }

    /// The README hands a new operator a `serve` command to paste and a table of
    /// the flags it considers common. Neither is checked by anything today, so a
    /// renamed flag stays on the page and is discovered by a person, as
    /// `error: unexpected argument`, on their first install.
    ///
    /// Only this direction is checked: the table says *common* flags, so `serve`
    /// having knobs the README leaves out is the intent, not drift.
    #[test]
    fn every_serve_flag_the_readme_advertises_exists() {
        let command = Cli::command();
        let serve = command
            .get_subcommands()
            .find(|sub| sub.get_name() == "serve")
            .expect("`serve` must remain a subcommand of `plombir-git`");
        let accepted: BTreeSet<String> = serve
            .get_arguments()
            .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
            .collect();

        let advertised = readme_serve_flags();
        assert!(
            advertised.len() >= 15,
            "only {} flags found across the README's `serve` example and table — \
             the flag scanner has stopped matching them",
            advertised.len()
        );

        for flag in &advertised {
            assert!(
                accepted.contains(*flag),
                "docs/install.md offers `plombir-git serve {flag}`, which clap does not accept — \
                 an operator following the page gets `error: unexpected argument`. \
                 Rename it on the page too, or restore the flag."
            );
        }
    }

    /// The command the deployment files spell out for this binary.
    const SERVE_INVOCATION: &str = "plombir-git serve";

    /// The files an operator copies a command out of: the shipped compose files,
    /// the image's own default command, and the two guides that quote them.
    ///
    /// Walked at run time rather than pinned with `include_str!` so that a
    /// compose file added to `deploy/` joins the contract by existing. The
    /// floors below are what keep a walk that stopped matching from passing for
    /// agreement.
    fn repository_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("the repository root must be reachable from the crate directory")
    }

    fn deployment_files() -> Vec<(String, String)> {
        fn read(path: &Path) -> String {
            std::fs::read_to_string(path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        }

        let root = repository_root();

        let deploy = root.join("deploy");
        let mut files = Vec::new();

        for entry in std::fs::read_dir(&deploy)
            .unwrap_or_else(|error| panic!("{}: {error}", deploy.display()))
        {
            let path = entry.expect("a readable directory entry").path();
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            if name.starts_with("docker-compose") && name.ends_with(".yml") {
                files.push((format!("deploy/{name}"), read(&path)));
            }
        }

        // Directory order is not stable across machines; which failure is
        // reported first should not depend on the filesystem.
        files.sort_by(|(left, _), (right, _)| left.cmp(right));

        for extra in [
            "Dockerfile",
            "deploy/README.md",
            "README.md",
            "docs/install.md",
            "docs/cli.md",
        ] {
            files.push((extra.to_string(), read(&root.join(extra))));
        }

        files
    }

    /// A deployment file reduced to one command line per line: the `#` of a
    /// commented-out block dropped, the punctuation that only holds a command
    /// together turned into whitespace, and runs of whitespace collapsed.
    ///
    /// Three spellings have to survive it — a folded `command: >` block with one
    /// flag per line, an exec-form `command: ["plombir-git", "serve", …]` on a
    /// single line, and the Dockerfile's backslash-continued `CMD` — plus the
    /// backticks a markdown guide wraps the same command in.
    fn command_lines(text: &str) -> Vec<String> {
        text.lines()
            .map(|line| {
                let line = line.trim();
                let line = line.strip_prefix('#').unwrap_or(line);
                let line = line.replace(['[', ']', '"', ',', '\\', '`'], " ");
                line.split_whitespace().collect::<Vec<_>>().join(" ")
            })
            .collect()
    }

    /// Every invocation of `leader` in `lines`, as the command text following it.
    ///
    /// An invocation is the rest of the line the leader starts on plus every
    /// line after it that starts with a flag — the one rule that collapses all
    /// three spellings above, since only a folded block puts its flags on lines
    /// of their own, and the first line that is not a flag is the next YAML key.
    fn invocations(lines: &[String], leader: &str) -> Vec<String> {
        let mut found = Vec::new();

        for (index, line) in lines.iter().enumerate() {
            let Some((before, rest)) = line.split_once(leader) else {
                continue;
            };

            // A whole word on both sides: neither a longer binary name nor a
            // longer subcommand is this invocation. A path separator ends the
            // word too — `./target/release/plombir-git serve` is the command the
            // README hands a new operator, not a different binary.
            if before
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace() && c != '/')
                || rest.starts_with(|c: char| !c.is_whitespace())
            {
                continue;
            }

            let mut parts = Vec::new();
            let rest = rest.trim();
            if !rest.is_empty() {
                parts.push(rest);
            }
            for next in &lines[index + 1..] {
                if !next.starts_with("--") {
                    break;
                }
                parts.push(next);
            }

            found.push(parts.join(" "));
        }

        found
    }

    /// Every leaf subcommand of this binary, keyed by the invocation an operator
    /// types, paired with the long flags clap accepts for it.
    ///
    /// Leaves only — `plombir-git package list`, never `plombir-git package`: a
    /// group matched as a leader would read its child's flags as its own and
    /// fail on every one of them.
    fn subcommand_flags() -> BTreeMap<String, BTreeSet<String>> {
        fn walk(
            command: &clap::Command,
            path: &str,
            into: &mut BTreeMap<String, BTreeSet<String>>,
        ) {
            for sub in command.get_subcommands() {
                let path = format!("{path} {}", sub.get_name());
                if sub.get_subcommands().next().is_some() {
                    walk(sub, &path, into);
                    continue;
                }

                let mut accepted: BTreeSet<String> = sub
                    .get_arguments()
                    .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
                    .collect();
                // clap generates `--help` in a build step this walk does not
                // run, so the declaration it reads never carries it — and it is
                // the one flag the pages tell an operator to reach for first.
                accepted.insert("--help".to_string());
                into.insert(path, accepted);
            }
        }

        let command = Cli::command();
        let mut flags = BTreeMap::new();
        walk(&command, command.get_name(), &mut flags);
        flags
    }

    /// The subcommands the two guides spell out with at least one flag. Listed
    /// rather than derived: what a page hands an operator is an editorial fact
    /// about the page, and a derived list would agree with whatever the page
    /// happens to say — including saying nothing.
    const SUBCOMMANDS_THE_PAGES_HAND_AN_OPERATOR: [&str; 8] = [
        "serve",
        "migrate",
        "rotate-instance-key",
        "rotate-encryption-key",
        "backup-db",
        "restore-db",
        "create-repo",
        "create-admin",
    ];

    /// The image's default command, the compose files' `command:` blocks and the
    /// lines of the two guides that quote them are the invocations an operator
    /// runs without ever having typed them. Nothing checks any of them: the
    /// gate that validates those files is `docker compose config`, which parses
    /// the YAML and therefore never looks inside the commented-out block, never
    /// at the Dockerfile, and never at a flag's spelling.
    ///
    /// Every leaf subcommand is a leader here, not just `serve`. `serve` is the
    /// command whose failure is loudest — the container dies on boot — but it is
    /// the least dangerous one to get wrong: the pages also hand an operator
    /// `rotate-encryption-key`, `restore-db` and `migrate`, each of which is run
    /// exactly once, against a stopped server, by someone who is already having
    /// a bad day.
    ///
    /// Only this direction is checked: a flag no page mentions is the intent,
    /// not drift.
    #[test]
    fn every_subcommand_flag_the_operator_pages_offer_exists() {
        // Every shape the shipped files use, each followed by the line that ends
        // it. A scanner that swallowed the next key, or stopped matching a
        // shape, is how this test would go quietly green.
        let fixture = command_lines(concat!(
            "    # command: >\n",
            "    #   plombir-git serve\n",
            "    #   --config /app/plombir-git.toml\n",
            "    networks:\n",
            "      - plombir-git-net\n",
            "    command: [\"plombir-git\", \"serve\", \"--http-addr\", \"0.0.0.0:8080\"]\n",
            "CMD [\"plombir-git\", \"serve\", \\\n",
            "     \"--repo-root\", \"/data/repos\", \\\n",
            "     \"--log-file\", \"/data/logs/plombir-git.log\"]\n",
            "The image runs `plombir-git serve --db-url sqlite:///data/plombir-git.db`.\n",
        ));
        assert_eq!(
            invocations(&fixture, SERVE_INVOCATION),
            vec![
                "--config /app/plombir-git.toml".to_string(),
                "--http-addr 0.0.0.0:8080".to_string(),
                "--repo-root /data/repos --log-file /data/logs/plombir-git.log".to_string(),
                "--db-url sqlite:///data/plombir-git.db .".to_string(),
            ],
            "the invocation scanner no longer reads the deployment files the way they spell \
             the command"
        );
        assert!(
            invocations(
                &command_lines("plombir-git serve-forever --nope\n"),
                SERVE_INVOCATION
            )
            .is_empty(),
            "the invocation scanner reads a longer subcommand as `{SERVE_INVOCATION}`"
        );

        let by_subcommand = subcommand_flags();
        assert!(
            by_subcommand.contains_key(SERVE_INVOCATION)
                && by_subcommand.contains_key("plombir-git package list"),
            "the subcommand walk no longer reaches a top-level command and a nested one — \
             it has stopped describing this binary"
        );

        let mut documented = BTreeSet::new();
        let mut offered = 0;
        let mut checked = 0;

        for (name, text) in deployment_files() {
            let lines = command_lines(&text);
            for (invocation, accepted) in &by_subcommand {
                for command in invocations(&lines, invocation) {
                    offered += 1;
                    for flag in long_flags(&command) {
                        assert!(
                            accepted.contains(flag),
                            "{name} runs `{invocation} {flag}`, which clap does not accept — \
                             an operator pasting that line gets `error: unexpected argument`, \
                             and for every command here but `serve` that happens with the \
                             server already stopped. Rename it on the page too, or restore \
                             the flag."
                        );
                        checked += 1;
                        documented.insert(invocation.clone());
                    }
                }
            }
        }

        // Floors, not counts: 16 invocations carrying 32 flags at the time of
        // writing. `serve` alone would satisfy both, which is why the check that
        // matters is the named one below.
        assert!(
            offered >= 12,
            "only {offered} subcommand invocations found across the operator pages — \
             the scanner has stopped matching them"
        );
        assert!(
            checked >= 24,
            "only {checked} flags found across those invocations — the flag scanner has \
             stopped matching them"
        );

        // A floor would let a renamed subcommand pass: the leader stops matching
        // the page, the page keeps a command that no longer exists, and the
        // count merely drops. Naming them is what makes the rename red — from
        // either side, since renaming it in clap moves the leader and renaming
        // it on the page moves the text.
        let expected: BTreeSet<String> = SUBCOMMANDS_THE_PAGES_HAND_AN_OPERATOR
            .iter()
            .map(|name| format!("plombir-git {name}"))
            .collect();
        let missing: Vec<&String> = expected.difference(&documented).collect();
        assert!(
            missing.is_empty(),
            "{missing:?} no longer appears with a flag on any operator page — either the \
             subcommand was renamed and the pages still spell the old name, or the page \
             stopped handing an operator the command. Fix the page, or drop the name from \
             `SUBCOMMANDS_THE_PAGES_HAND_AN_OPERATOR`."
        );
    }

    /// The sentence in `deploy/README.md` that makes `--config` enough for the
    /// admin commands, up to the parenthesis in which it names the set that
    /// promise covers.
    const DB_TOUCHING_CLAIM_LEAD: &str = "every DB-touching subcommand (";

    /// Every leaf subcommand clap gives a `--db-url`, spelled the way an
    /// operator types it — `package list`, not `plombir-git package list`.
    ///
    /// This is the definition of "DB-touching": a subcommand addresses a
    /// database exactly when it accepts the flag that names one.
    fn db_touching_subcommands() -> BTreeSet<String> {
        subcommand_flags()
            .into_iter()
            .filter(|(_, accepted)| accepted.contains("--db-url"))
            .filter_map(|(path, _)| path.strip_prefix("plombir-git ").map(str::to_string))
            .collect()
    }

    /// The names a page lists between `lead` and `close`.
    ///
    /// The span, not the line: every sentence read this way wraps across source
    /// lines, and which name lands on which line is a detail of the page's fill
    /// width. Inside the span, an inline `` `code` `` is a name.
    fn names_listed_between(page: &str, lead: &str, close: &str) -> BTreeSet<String> {
        let listed = page
            .split_once(lead)
            .and_then(|(_, rest)| rest.split_once(close))
            .map(|(listed, _)| listed)
            .unwrap_or_else(|| {
                panic!(
                    "the page must keep the `{lead}…{close}` sentence — it is where it \
                     promises something about a set and then names the set"
                )
            });

        listed
            .split('`')
            .skip(1)
            .step_by(2)
            .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    /// `deploy/README.md` promises that `--config` is enough for "every
    /// DB-touching subcommand" and then names them. That set is not editorial:
    /// a subcommand is DB-touching exactly when clap gives it `--db-url`, so the
    /// sentence is a mechanically checkable claim about a declaration in the
    /// same repository — checked, until now, by a person.
    ///
    /// Both directions, because both failures land on an operator. A subcommand
    /// clap has and the sentence omits is still covered by the blanket promise:
    /// whoever passes it `--config /app/plombir-git.toml` on the strength of that
    /// promise gets whatever the omitted command actually does with the flag.
    /// A name the sentence has and clap does not is the reverse — the recipe
    /// that spells it fails with `error: unexpected argument`.
    #[test]
    fn the_deploy_guide_names_exactly_the_db_touching_subcommands() {
        let with_db_url = db_touching_subcommands();

        // The one name the sentence leaves out, and the exclusion has to stay
        // deliberate: `serve` is the other side of the promise — the admin
        // command and the server pointed at one database — not an omission.
        assert!(
            with_db_url.contains("serve"),
            "`serve` no longer takes `--db-url`, so subtracting it below has quietly \
             stopped meaning anything — re-read the sentence in deploy/README.md before \
             changing this"
        );
        let expected: BTreeSet<String> = with_db_url
            .into_iter()
            .filter(|name| name != "serve")
            .collect();

        let documented = names_listed_between(DEPLOY_README_MD, DB_TOUCHING_CLAIM_LEAD, ")");

        // A floor, not a count: a span parser that stopped matching would
        // otherwise read as the page agreeing with clap about nothing.
        assert!(
            documented.len() >= 7,
            "only {} names parsed out of the `{DB_TOUCHING_CLAIM_LEAD}…)` sentence \
             ({documented:?}) — the scanner has stopped reading the list it makes",
            documented.len()
        );

        assert_eq!(
            documented, expected,
            "deploy/README.md promises `--config` reaches `[database].url` for every \
             DB-touching subcommand and then lists them, and the list no longer matches the \
             subcommands clap gives a `--db-url`. Fix the sentence, or the declaration."
        );
    }

    /// The same set, used the other way round: every invocation of one of those
    /// subcommands that an operator page hands over has to name the database it
    /// addresses.
    ///
    /// Passing neither `--config` nor `--db-url` is not a shorter spelling of
    /// the same command — it falls back to `sqlite://./plombir-git.db?mode=rwc`
    /// relative to the image's `WORKDIR /app`, an empty database that nothing
    /// else ever opens. Every command in this set is run once, against a stopped
    /// server, by someone already having a bad day, and each one of them
    /// "succeeds" against that file: `backup-db` writes a snapshot of nothing,
    /// `rotate-encryption-key` re-encrypts nothing.
    ///
    /// `serve` is excluded for the same reason it is excluded above — the image
    /// gives it the URL in its own `CMD`, and its `PLOMBIR_GIT_*` environment is a
    /// third way to configure it that these commands do not have.
    #[test]
    fn every_admin_invocation_on_an_operator_page_names_its_database() {
        let by_subcommand = subcommand_flags();
        let admin: BTreeSet<String> = db_touching_subcommands()
            .into_iter()
            .filter(|name| name != "serve")
            .map(|name| format!("plombir-git {name}"))
            .collect();
        assert!(
            admin
                .iter()
                .all(|leader| by_subcommand.contains_key(leader)),
            "the subcommand walk and the DB-touching set disagree about this binary"
        );

        let mut checked = 0;

        for (name, text) in deployment_files() {
            let lines = command_lines(&text);
            for leader in &admin {
                for command in invocations(&lines, leader) {
                    let named = long_flags(&command);
                    assert!(
                        named.contains("--config") || named.contains("--db-url"),
                        "{name} runs `{leader} {command}`, which names no database — it \
                         falls back to `sqlite://./plombir-git.db?mode=rwc` under the image's \
                         `WORKDIR /app` and reports success against an empty file. Add \
                         `--config /app/plombir-git.toml` or the deployment's `--db-url`."
                    );
                    checked += 1;
                }
            }
        }

        // A floor, not a count: 7 such invocations at the time of writing. With
        // none of them matched, the assertion above never runs and the pages
        // pass for checked.
        assert!(
            checked >= 5,
            "only {checked} admin invocations found across the operator pages — the \
             scanner has stopped matching them"
        );
    }

    /// The line that introduces the deploy guide's table of shipped binaries.
    const RUNTIME_BINARY_TABLE_LEAD: &str = "The Docker image includes all runtime binaries:";

    /// Every binary the workspace declares.
    ///
    /// The image's payload is not a list either: the Dockerfile asks
    /// `cargo metadata` which bin targets exist and copies all of them, so a
    /// binary joins the image by being declared. This walk therefore reads the
    /// manifests — and asserts away the one shape it could not see, a crate that
    /// lets cargo discover an undeclared `src/main.rs` or `src/bin/`.
    fn workspace_binaries() -> BTreeSet<String> {
        let crates = repository_root().join("crates");
        let mut names = BTreeSet::new();

        for entry in std::fs::read_dir(&crates)
            .unwrap_or_else(|error| panic!("{}: {error}", crates.display()))
        {
            let dir = entry.expect("a readable directory entry").path();
            let manifest = dir.join("Cargo.toml");
            if !manifest.is_file() {
                continue;
            }

            let parsed: toml::Value = std::fs::read_to_string(&manifest)
                .unwrap_or_else(|error| panic!("{}: {error}", manifest.display()))
                .parse()
                .unwrap_or_else(|error| panic!("{}: {error}", manifest.display()));
            let declared: Vec<String> = parsed
                .get("bin")
                .and_then(toml::Value::as_array)
                .map(|bins| {
                    bins.iter()
                        .filter_map(|bin| Some(bin.get("name")?.as_str()?.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            assert!(
                !dir.join("src/bin").is_dir(),
                "{}/src/bin holds binaries cargo discovers without a [[bin]] name, so this \
                 walk cannot see them and the image ships them undocumented",
                dir.display()
            );
            assert!(
                !declared.is_empty() || !dir.join("src/main.rs").is_file(),
                "{} has a src/main.rs and declares no [[bin]], so cargo discovers a binary \
                 under the package name that this walk cannot see — declare it",
                dir.display()
            );

            names.extend(declared);
        }

        names
    }

    /// `deploy/README.md` tells an operator which binaries are in the image, and
    /// the image's own answer is `cargo metadata`'s: the Dockerfile copies every
    /// bin target the workspace declares, deliberately, so that a new binary is
    /// opt-out rather than opt-in. The table is the only thing that stayed
    /// opt-in — a binary added to the workspace ships undocumented, and a
    /// renamed one leaves the table naming something the image does not have.
    #[test]
    fn the_deploy_guide_lists_every_binary_the_image_ships() {
        let documented: BTreeSet<String> =
            first_table_cells(DEPLOY_README_MD, RUNTIME_BINARY_TABLE_LEAD)
                .into_iter()
                .filter_map(|cell| Some(cell.strip_prefix('`')?.strip_suffix('`')?.to_string()))
                .collect();

        // A floor, not a count: the header and separator rows carry no
        // backticks, so a table scanner that matched nothing else looks exactly
        // like a table with no binaries in it.
        assert!(
            documented.len() >= 3,
            "only {} binaries parsed out of the `{RUNTIME_BINARY_TABLE_LEAD}` table \
             ({documented:?}) — the table scanner has stopped reading its rows",
            documented.len()
        );

        assert_eq!(
            documented,
            workspace_binaries(),
            "the `{RUNTIME_BINARY_TABLE_LEAD}` table and the workspace's [[bin]] targets \
             disagree, and the Dockerfile ships the [[bin]] targets. Fix the table."
        );
    }

    /// Every leaf subcommand `plombir-git.toml` reaches: one that takes
    /// `--config` together with a knob that file feeds (`--db-url` or
    /// `--repo-root`).
    ///
    /// The second half is what keeps the deprecated `runner` alias out — its
    /// `--config` is `runner.toml`, a different file with a different model.
    fn config_backed_subcommands() -> BTreeSet<String> {
        subcommand_flags()
            .into_iter()
            .filter(|(_, accepted)| {
                accepted.contains("--config")
                    && (accepted.contains("--db-url") || accepted.contains("--repo-root"))
            })
            .filter_map(|(path, _)| path.strip_prefix("plombir-git ").map(str::to_string))
            .collect()
    }

    const ARCHITECTURE_MD: &str = include_str!("../../../ARCHITECTURE.md");

    /// Every page that promises the `CLI arg > config file > built-in default`
    /// order to a set of subcommands and then names the set, as
    /// `(page, text, lead, close)`.
    ///
    /// Two pages, one sentence each, saying the same thing about the same nine
    /// subcommands — the README for the operator, `ARCHITECTURE.md` for whoever
    /// adds the tenth. That is the shape of the drift: the knowledge is
    /// mechanical, the copies are prose, and nothing joined them to the
    /// declaration they describe.
    const CONFIG_BACKED_CLAIMS: [(&str, &str, &str, &str); 2] = [
        (
            "docs/cli.md",
            CLI_MD,
            "Every subcommand that touches the database or the repository directory",
            ")",
        ),
        (
            "ARCHITECTURE.md",
            ARCHITECTURE_MD,
            "shared by **every** subcommand, not just `serve`:",
            " all take",
        ),
    ];

    /// The wider version of the deploy guide's promise — not just
    /// `[database].url` but `--db-url` / `--repo-root` resolving as
    /// `CLI arg > config file > built-in default`. Same class as the deploy
    /// guide's list, same mechanical set: a subcommand belongs exactly when clap
    /// gives it `--config` plus one of the two knobs that file feeds.
    #[test]
    fn every_page_that_lists_the_config_backed_subcommands_lists_all_of_them() {
        let expected: BTreeSet<String> = config_backed_subcommands()
            .into_iter()
            // Named by both sentences in their own right — "the same `--config`
            // as `serve`", "not just `serve`" — and so not one of the
            // subcommands either of them goes on to list.
            .filter(|name| name != "serve")
            .collect();

        for (page, text, lead, close) in CONFIG_BACKED_CLAIMS {
            let documented = names_listed_between(text, lead, close);
            assert!(
                documented.len() >= 8,
                "only {} names parsed out of `{page}`'s `{lead}` sentence ({documented:?}) — \
                 the scanner has stopped reading the list it makes",
                documented.len()
            );

            assert_eq!(
                documented, expected,
                "{page} promises the `CLI arg > config file > built-in default` order to \
                 every subcommand it lists here, and the list no longer matches the \
                 subcommands clap backs with a `plombir-git.toml` knob. Fix the sentence, or \
                 the declaration."
            );
        }
    }

    /// The line that introduces the README's inventory of subcommands.
    const CLI_TABLE_LEAD: &str = "Beyond `serve`, the `plombir-git` binary offers:";

    /// The README's CLI table claims to be an inventory — "the `plombir-git`
    /// binary offers" — so a subcommand missing from it is a feature an operator
    /// has no way to learn about, and a row clap no longer has is a command that
    /// fails on the first try.
    ///
    /// Top-level names only: the table's rows are what an operator scans for,
    /// and `package`'s children are described in its own row's prose.
    #[test]
    fn the_readme_table_lists_every_subcommand_the_binary_offers() {
        // Rows name more than one command (`backup-db` / `restore-db`) and carry
        // their arguments (`index-repo <owner/name>`), so a row contributes the
        // first word of each of its first cell's code spans.
        let documented: BTreeSet<String> = first_table_cells(CLI_MD, CLI_TABLE_LEAD)
            .into_iter()
            .flat_map(|cell| {
                cell.split('`')
                    .skip(1)
                    .step_by(2)
                    .filter_map(|span| span.split_whitespace().next())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect();

        let offered: BTreeSet<String> = Cli::command()
            .get_subcommands()
            .map(|sub| sub.get_name().to_string())
            .collect();

        assert!(
            documented.len() >= 10,
            "only {} commands parsed out of the `{CLI_TABLE_LEAD}` table ({documented:?}) — \
             the table scanner has stopped reading its rows",
            documented.len()
        );

        assert_eq!(
            documented, offered,
            "docs/cli.md's CLI table says it is what the binary offers, and it no longer is. \
             A subcommand missing from it is one an operator cannot discover; a row clap \
             does not have is `error: unrecognized subcommand` on the first try."
        );
    }

    /// `FLAGLESS_INVOCATIONS` is another hand-written copy of the same
    /// knowledge. The two tests that iterate it are only as complete as it is,
    /// so a config-backed subcommand nobody adds to it gets neither — and what
    /// those tests catch is the clap `default_value` that made the config file
    /// unreachable in the first place.
    #[test]
    fn flagless_invocations_lists_every_config_backed_subcommand() {
        let by_subcommand = subcommand_flags();

        let expected: BTreeSet<String> = config_backed_subcommands()
            .into_iter()
            .map(|name| format!("plombir-git {name}"))
            .collect();

        let listed: BTreeSet<String> = FLAGLESS_INVOCATIONS
            .iter()
            .map(|argv| {
                let typed = argv.join(" ");
                by_subcommand
                    .keys()
                    .filter(|leaf| {
                        typed
                            .strip_prefix(leaf.as_str())
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
                    })
                    // Longest wins: `plombir-git package list …` starts with no
                    // other leaf, but a future `plombir-git package` leaf would.
                    .max_by_key(|leaf| leaf.len())
                    .unwrap_or_else(|| {
                        panic!("`{typed}` invokes no leaf subcommand of this binary")
                    })
                    .clone()
            })
            .collect();
        assert_eq!(
            listed.len(),
            FLAGLESS_INVOCATIONS.len(),
            "two entries of FLAGLESS_INVOCATIONS invoke the same subcommand, so one of them \
             is standing in for a subcommand nothing checks"
        );

        assert_eq!(
            listed, expected,
            "FLAGLESS_INVOCATIONS is what `config_backed_flags_have_no_clap_default` and \
             `every_config_backed_subcommand_accepts_a_config_flag` iterate, and it no \
             longer matches the subcommands clap backs with a `plombir-git.toml` knob. One \
             missing here is a subcommand whose `--config` nothing checks; one listed here \
             that clap no longer backs is a stale row."
        );
    }

    /// `[config: key]` markers that name a key of `runner.toml` rather than of
    /// `plombir-git.toml`: the deprecated `plombir-git runner` alias reads the
    /// runner's own config file. `RunnerConfig` is private to `rg-runner`, so
    /// these are listed rather than parsed — the point of the list is that a
    /// *new* unbracketed marker fails the test instead of quietly escaping the
    /// check that the bracketed ones get.
    const RUNNER_CONFIG_MARKERS: [&str; 7] = [
        "server",
        "allow_insecure_http",
        "repository",
        "name",
        "labels",
        "runner_id",
        "token",
    ];

    /// Every `[config: …]` marker in the help text, split by which file it
    /// points at: `(line, section, key)` for the `[section].key` form that names
    /// a `plombir-git.toml` key, and the bare names that mean `runner.toml`.
    #[allow(clippy::type_complexity)]
    fn help_config_markers(source: &str) -> (Vec<(usize, &str, &str)>, BTreeSet<&str>) {
        const MARKER: &str = "[config: ";

        let mut config_file_keys = Vec::new();
        let mut runner_keys = BTreeSet::new();

        for (index, line) in source.lines().enumerate() {
            let line_no = index + 1;
            let Some((_, rest)) = line.split_once(MARKER) else {
                continue;
            };

            // `[config: [server].http_addr]` — the section is itself bracketed,
            // so the closing bracket of the marker is the *second* one.
            if let Some(bracketed) = rest.strip_prefix('[') {
                let (section, tail) = bracketed.split_once(']').unwrap_or_else(|| {
                    panic!("cli.rs:{line_no}: `{MARKER}[` marker never closes its section")
                });
                let key = tail
                    .strip_prefix('.')
                    .and_then(|tail| tail.split_once(']'))
                    .map(|(key, _)| key)
                    .unwrap_or_else(|| {
                        panic!(
                            "cli.rs:{line_no}: `{MARKER}[{section}]` must be followed by \
                             `.key]` — that is the spelling `--help` shows"
                        )
                    });
                config_file_keys.push((line_no, section, key));
            } else {
                let (key, _) = rest
                    .split_once(']')
                    .unwrap_or_else(|| panic!("cli.rs:{line_no}: `{MARKER}` marker never closes"));
                runner_keys.insert(key);
            }
        }

        (config_file_keys, runner_keys)
    }

    /// `ARCHITECTURE.md` declares `--help` the canonical place where a flag's
    /// config-file equivalent is named, and the README sends operators there
    /// instead of repeating the mapping. Nothing checks it: renaming a key in
    /// `ConfigFile` leaves 26 `[config: …]` markers in the help text pointing at
    /// keys the model no longer has, and the operator who follows one gets
    /// `unknown field` on the next start.
    ///
    /// Only the key's *existence* is asserted, not its type — the probe value is
    /// arbitrary, so a type mismatch is this test's noise while `unknown field`
    /// is exactly its signal.
    #[test]
    fn every_config_key_named_in_help_is_a_real_key() {
        fn unknown_field_error(document: &str) -> Option<String> {
            let error = toml::from_str::<crate::config::ConfigFile>(document).err()?;
            let error = error.to_string();
            error.contains("unknown field").then_some(error)
        }

        // The detector has to bite before its silence means anything.
        assert!(
            unknown_field_error("[server]\nnot_a_real_key = \"probe\"\n").is_some(),
            "ConfigFile no longer rejects unknown keys, so this test cannot tell a real \
             config key from an invented one"
        );
        assert!(
            unknown_field_error("[not_a_real_section]\nkey = \"probe\"\n").is_some(),
            "ConfigFile no longer rejects unknown sections"
        );

        let source = production_cli_source();
        let (documented, runner_markers) = help_config_markers(&source);

        for (line_no, section, key) in &documented {
            let document = format!("[{section}]\n{key} = \"probe\"\n");
            if let Some(error) = unknown_field_error(&document) {
                panic!(
                    "cli.rs:{line_no}: `--help` tells the operator that this flag's \
                     config-file equivalent is `[{section}].{key}`, and the model has no \
                     such key — following the help text yields `unknown field` on the next \
                     start. ({error})"
                );
            }
        }

        assert!(
            documented.len() >= 20,
            "only {} `[config: [section].key]` markers found in cli.rs — \
             the help-text scanner has stopped matching them",
            documented.len()
        );

        let expected: BTreeSet<&str> = RUNNER_CONFIG_MARKERS.into_iter().collect();
        let unexpected: Vec<&&str> = runner_markers.difference(&expected).collect();
        assert!(
            unexpected.is_empty(),
            "cli.rs names {unexpected:?} as `[config: <key>]` without a `[section]`, so the \
             check above skipped them. A `plombir-git.toml` key must be written \
             `[config: [section].key]`; if these really are `runner.toml` keys, add them to \
             RUNNER_CONFIG_MARKERS."
        );
    }

    // ---------------------------------------------------------------------
    // The next rung of the same contract. The checks above pin the *names* an
    // operator reads — flags, config keys, environment variables. What none of
    // them looks at is the *values* those same lines promise: the 21 `[default:
    // …]` notes in the help text and the README table's `Default` column.
    //
    // A flag with a config-file equivalent deliberately carries no clap
    // `default_value` (with one, the config file could never win over "the flag
    // was not passed"), so clap cannot print the default itself. Every
    // `[default: 5]` is therefore a number a person typed beside
    // `DEFAULT_LOG_MAX_FILES`, joined to it by nothing but memory. Changing the
    // constant leaves the old number on both pages, and the operator sizes a
    // deployment — or a threat model, for `[rate_limit].max` — around a value
    // the server will not use.
    // ---------------------------------------------------------------------

    /// The production code of `config.rs`, where the built-in defaults live.
    fn production_config_source() -> String {
        rust_source::production_rust_code_only(include_str!("config.rs"))
    }

    /// A built-in default that `--help` and the README both state, bound to the
    /// constant that actually produces it.
    struct DocumentedDefault {
        /// The `plombir-git.toml` section named by the flag's `[config: …]` marker,
        section: &'static str,
        /// …and the key inside it. Together they locate the help lines to check.
        key: &'static str,
        /// The flag as `README.md`'s `serve` table spells it.
        flag: &'static str,
        /// The `config::DEFAULT_*` this row pairs, for the census below.
        constant: &'static str,
        /// Its value, read from the constant rather than copied beside it.
        value: String,
    }

    /// The pairing table. The section/key/flag spellings have to be written out
    /// — no rule derives `DEFAULT_DB_URL` from `[database].url` — but the
    /// *values* never are: each row reads its constant, so renaming one breaks
    /// the build and changing one fails the test.
    fn documented_defaults() -> Vec<DocumentedDefault> {
        macro_rules! defaults {
            ($(($section:literal, $key:literal, $flag:literal, $konst:ident)),+ $(,)?) => {
                vec![$(DocumentedDefault {
                    section: $section,
                    key: $key,
                    flag: $flag,
                    constant: stringify!($konst),
                    value: crate::config::$konst.to_string(),
                }),+]
            };
        }

        defaults![
            ("server", "repo_root", "--repo-root", DEFAULT_REPO_ROOT),
            ("server", "http_addr", "--http-addr", DEFAULT_HTTP_ADDR),
            ("server", "ssh_addr", "--ssh-addr", DEFAULT_SSH_ADDR),
            ("database", "url", "--db-url", DEFAULT_DB_URL),
            ("smtp", "port", "--smtp-port", DEFAULT_SMTP_PORT),
            (
                "rate_limit",
                "max",
                "--rate-limit-max",
                DEFAULT_RATE_LIMIT_MAX
            ),
            (
                "rate_limit",
                "window_secs",
                "--rate-limit-window",
                DEFAULT_RATE_LIMIT_WINDOW
            ),
            (
                "logging",
                "max_files",
                "--log-max-files",
                DEFAULT_LOG_MAX_FILES
            ),
        ]
    }

    /// Built-in defaults with no operator-facing spelling, each with the reason.
    /// The list exists so that a new `DEFAULT_*` nobody documented is a decision
    /// someone made, rather than something that quietly escaped both pages.
    const NOT_NAMED_IN_HELP: [(&str, &str); 39] = [
        (
            "DEFAULT_LOG_MAX_SIZE_MB",
            "the size cap is inactive until explicitly set; presenting 10 MB as an active default would mislead operators",
        ),
        (
            "DEFAULT_SOURCE_URL",
            "config-file-only: `[server].source_url` has no CLI flag, so no help text names it",
        ),
        (
            "DEFAULT_PACKAGE_UPLOAD_MAX_MB",
            "config-file-only: `[server].package_upload_max_mb` has no CLI flag, so no help \
             text names it, and its value is derived from \
             `rg_http::DEFAULT_PACKAGE_UPLOAD_MAX_BYTES` rather than written out",
        ),
        // The `serve` knobs that exist only in the config file. Every one of
        // them IS held to an operator-facing document — the shipped templates
        // and their prose, by `config.rs` — just not to a `--help` paragraph,
        // because there is no flag to hang one on.
        (
            "DEFAULT_CI_DOCKER",
            "config-file-only: `[ci].docker` has a `--docker` flag, but the flag is a bare \
             switch whose absence *is* the default, so its help states no value",
        ),
        (
            "DEFAULT_CI_EXTERNAL_RUNNERS",
            "config-file-only: `--external-runners` is a bare switch, as above",
        ),
        (
            "DEFAULT_CI_ALLOW_HOST_RUNNER",
            "config-file-only: `--allow-host-runner` is a bare switch, as above",
        ),
        (
            "DEFAULT_CI_LOG_RETENTION_DAYS",
            "config-file-only: `[ci].log_retention_days` has no CLI flag",
        ),
        (
            "DEFAULT_ATTESTATION_ENABLED",
            "config-file-only: `[releases].attestation_enabled` has no CLI flag (it is \
             settable as PLOMBIR_GIT_ATTESTATION_ENABLED instead)",
        ),
        (
            "DEFAULT_AGENTS_ENABLED",
            "config-file-only: `[agents].enabled` has no CLI flag",
        ),
        (
            "DEFAULT_AGENTS_MAX_RUNS_PER_DAY",
            "config-file-only: `[agents].max_runs_per_day` has no CLI flag",
        ),
        (
            "DEFAULT_AGENTS_MAX_TIMEOUT_SECS",
            "config-file-only: `[agents].max_timeout_secs` has no CLI flag",
        ),
        (
            "DEFAULT_HSTS_PRELOAD",
            "config-file-only: `[server].hsts_preload` has no CLI flag",
        ),
        (
            "DEFAULT_REPO_QUOTA_MB",
            "config-file-only: `[limits].repo_quota_mb` has no CLI flag, and 0 means no ceiling",
        ),
        (
            "DEFAULT_OCI_BLOB_MAX_MB",
            "config-file-only: `[limits].oci_blob_max_mb` has no CLI flag, and 0 means no ceiling",
        ),
        (
            "DEFAULT_CI_CACHE_MAX_ENTRIES_PER_REPO",
            "config-file-only: `[limits].ci_cache_max_entries_per_repo` has no CLI flag, and 0 \
             means no ceiling",
        ),
        (
            "DEFAULT_RELEASE_ASSETS_MAX_PER_RELEASE",
            "config-file-only: `[limits].release_assets_max_per_release` has no CLI flag, and 0 \
             means no ceiling",
        ),
        (
            "DEFAULT_CI_WORKSPACE_MAX_FILES",
            "config-file-only: `[ci].workspace_max_files` has no CLI flag, and 0 means no ceiling",
        ),
        (
            "DEFAULT_CI_WORKSPACE_MAX_MB",
            "config-file-only: `[ci].workspace_max_mb` has no CLI flag, and 0 means no ceiling",
        ),
        (
            "DEFAULT_CI_ARCHIVE_MAX_MB",
            "config-file-only: `[ci].archive_max_mb` has no CLI flag, and 0 means no ceiling",
        ),
        (
            "DEFAULT_RATE_LIMIT_MAX_KEYS",
            "config-file-only: `[rate_limit].max_keys` has no CLI flag, and 0 is a sentinel \
             meaning `rg_http::rate_limit::DEFAULT_MAX_KEYS` rather than a cap",
        ),
        (
            "DEFAULT_AUTH_RATE_LIMIT_MAX",
            "config-file-only: `[rate_limit].auth_max` has no CLI flag",
        ),
        (
            "DEFAULT_AUTH_RATE_LIMIT_WINDOW",
            "config-file-only: `[rate_limit].auth_window_secs` has no CLI flag",
        ),
        (
            "DEFAULT_AGENT_RATE_LIMIT_MAX",
            "config-file-only: `[rate_limit].agent_max` has no CLI flag",
        ),
        (
            "DEFAULT_AGENT_RATE_LIMIT_WINDOW",
            "config-file-only: `[rate_limit].agent_window_secs` has no CLI flag",
        ),
        (
            "DEFAULT_SEARCH_RATE_LIMIT_MAX",
            "config-file-only: `[rate_limit].search_max` has no CLI flag",
        ),
        (
            "DEFAULT_SEARCH_RATE_LIMIT_WINDOW",
            "config-file-only: `[rate_limit].search_window_secs` has no CLI flag",
        ),
        (
            "DEFAULT_REGISTRY_TOKEN_RATE_LIMIT_MAX",
            "config-file-only: `[rate_limit].registry_token_max` has no CLI flag",
        ),
        (
            "DEFAULT_REGISTRY_TOKEN_RATE_LIMIT_WINDOW",
            "config-file-only: `[rate_limit].registry_token_window_secs` has no CLI flag",
        ),
        (
            "DEFAULT_AUDIT_ENABLED",
            "config-file-only: `[audit].enabled` has no CLI flag",
        ),
        (
            "DEFAULT_METRICS_ENABLED",
            "config-file-only: `[observability].metrics_enabled` has no CLI flag",
        ),
        (
            "DEFAULT_AUDIT_ARCHIVE_DIR",
            "config-file-only: `[audit].archive_dir` has no CLI flag, and this constant is \
             only the fallback for a relative repo_root — an absolute one puts the archive \
             beside it instead",
        ),
        (
            "DEFAULT_RETENTION_ENABLED",
            "config-file-only: `[retention].enabled` has no CLI flag",
        ),
        (
            "DEFAULT_BACKUP_ENABLED",
            "config-file-only: `[backup].enabled` has no CLI flag",
        ),
        (
            "DEFAULT_DB_BACKUP_DIR",
            "config-file-only: `[backup].dir` has no CLI flag, and this constant is only \
             the fallback for a relative repo_root",
        ),
        (
            "DEFAULT_MIRROR_ENABLED",
            "config-file-only: `[mirror].enabled` has no CLI flag",
        ),
        (
            "DEFAULT_MIRROR_ALLOW_INSECURE_HTTP",
            "config-file-only: `[mirror].allow_insecure_http` has no CLI flag",
        ),
        (
            "DEFAULT_MIRROR_MAX_CLONE_SIZE_MB",
            "config-file-only: `[mirror].max_clone_size_mb` has no CLI flag",
        ),
        (
            "DEFAULT_IMPORTS_MAX_CLONE_SIZE_MB",
            "config-file-only: `[imports].max_clone_size_mb` has no CLI flag",
        ),
        (
            "DEFAULT_WEBHOOKS_ALLOW_INSECURE_HTTP",
            "config-file-only: `[webhooks].allow_insecure_http` has no CLI flag",
        ),
    ];

    /// The `pub(crate) const DEFAULT_*` names `source` declares. Reading the
    /// declarations rather than keeping a list beside them is the whole point:
    /// a constant added to the model joins the census by existing.
    fn declared_default_constants(source: &str) -> BTreeSet<&str> {
        source
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("pub(crate) const "))
            .filter_map(|rest| rest.split_once(':'))
            .map(|(name, _)| name.trim())
            .filter(|name| name.starts_with("DEFAULT_"))
            .collect()
    }

    /// Does the help paragraph that starts at `line_no` promise `[default:
    /// <value>]`? The note sits either on the marker's own line or wraps onto
    /// the next one — both spellings occur in `cli.rs`, and clap joins them into
    /// one paragraph either way.
    fn help_promises_default(lines: &[&str], line_no: usize, value: &str) -> bool {
        let start = line_no - 1;
        lines[start..lines.len().min(start + 2)]
            .join(" ")
            .contains(&format!("[default: {value}]"))
    }

    /// Every flag whose `--help` names a config-file equivalent also states the
    /// built-in default that applies when neither is set. Nothing checks that
    /// number against the constant that produces it.
    #[test]
    fn every_default_the_help_text_promises_is_the_constant_that_produces_it() {
        // The reader has to be able to answer "no" before its "yes" is worth
        // anything, and it has to see the wrapped spelling as well as the inline
        // one — `cli.rs` uses both.
        let sample = [
            "/// HTTP listen address [config: [server].http_addr]",
            "/// [default: 0.0.0.0:8080]",
            "/// Database URL [config: [database].url] [default: sqlite://probe]",
        ];
        assert!(
            help_promises_default(&sample, 1, "0.0.0.0:8080"),
            "the reader misses a `[default: …]` note wrapped onto the next line"
        );
        assert!(
            help_promises_default(&sample, 3, "sqlite://probe"),
            "the reader misses a `[default: …]` note on the marker's own line"
        );
        assert!(
            !help_promises_default(&sample, 3, "0.0.0.0:8080"),
            "the reader accepts a default the paragraph does not state, so its \
             agreement means nothing"
        );

        let source = production_cli_source();
        let lines: Vec<&str> = source.lines().collect();
        let (markers, _) = help_config_markers(&source);
        let documented = documented_defaults();
        let mut checked = 0;

        for entry in &documented {
            let mut seen = 0;
            for &(line_no, section, key) in &markers {
                if section != entry.section || key != entry.key {
                    continue;
                }
                seen += 1;
                assert!(
                    help_promises_default(&lines, line_no, &entry.value),
                    "cli.rs:{line_no}: `--help` points this flag at `[{section}].{key}` \
                     but does not promise `[default: {}]` — `config::{}` is what the \
                     server actually falls back to, so the help text states a value it \
                     will not use",
                    entry.value,
                    entry.constant
                );
            }
            assert!(
                seen > 0,
                "no `[config: [{}].{}]` marker is left in cli.rs, so nothing pins \
                 `config::{}` to the help text — drop the row or restore the marker",
                entry.section,
                entry.key,
                entry.constant
            );
            checked += seen;
        }

        // A floor, not a count: it fails loudly if the marker scan or the
        // pairing table stops matching and the test quietly checks a handful.
        assert!(
            checked >= 20,
            "only {checked} help markers were matched against a `config::DEFAULT_*` — \
             the pairing table has drifted away from the help text"
        );
    }

    /// The mirror of the check above: that one asks that every documented
    /// default is right, this asks that every default is documented — or is
    /// excused on purpose. Without it the pairing table rots the moment a knob
    /// is added, and the drift the tests exist to catch walks straight past
    /// them.
    #[test]
    fn every_default_constant_is_either_named_in_help_or_excused() {
        assert_eq!(
            declared_default_constants(
                "pub(crate) const DEFAULT_X: u8 = 1;\npub(crate) const OTHER: u8 = 2;\n"
            ),
            BTreeSet::from(["DEFAULT_X"]),
            "the declaration scan does not read `pub(crate) const DEFAULT_*` the way \
             config.rs writes it"
        );

        let source = production_config_source();
        let declared = declared_default_constants(&source);
        assert!(
            declared.len() >= 9,
            "only {} `DEFAULT_*` constants found in config.rs — the declaration scan \
             has stopped matching them",
            declared.len()
        );

        let paired: BTreeSet<&str> = documented_defaults()
            .iter()
            .map(|entry| entry.constant)
            .collect();

        for name in &declared {
            let excused = NOT_NAMED_IN_HELP
                .iter()
                .any(|&(excused, _)| excused == *name);
            assert!(
                paired.contains(name) || excused,
                "`config::{name}` is a built-in default that no row of \
                 documented_defaults() pins to a `[config: …]` marker — pair it with the \
                 flag whose `--help` promises it, or name it in NOT_NAMED_IN_HELP with \
                 the reason it has no operator-facing spelling"
            );
        }

        for (name, _) in NOT_NAMED_IN_HELP {
            assert!(
                declared.contains(name),
                "NOT_NAMED_IN_HELP still excuses `{name}`, which config.rs no longer \
                 declares — drop the entry so the list keeps meaning something"
            );
        }

        // Renaming a paired constant breaks the build, but *moving* one out of
        // config.rs would not: it would simply leave the census, taking its row
        // with it.
        for name in paired {
            assert!(
                declared.contains(name),
                "documented_defaults() pairs `config::{name}`, which config.rs no longer \
                 declares — the census reads that one file, so a constant that moved \
                 elsewhere escapes it"
            );
        }
    }

    /// The backtick-quoted tokens of a markdown cell — how the README's
    /// `Default` column spells every value it states. Tokens rather than a
    /// substring search: `0` is a substring of `10`, and a column reading
    /// `— / \`5\`` states one default and withholds another.
    fn quoted_tokens(cell: &str) -> BTreeSet<&str> {
        cell.split('`').skip(1).step_by(2).collect()
    }

    /// The README repeats the same defaults a third time, in a column an
    /// operator reads *before* running anything — and, unlike the help text,
    /// without the flag beside it to make a stale number look suspicious.
    #[test]
    fn every_default_the_readme_table_states_is_the_constant_that_produces_it() {
        assert_eq!(
            quoted_tokens("`0` / `60`"),
            BTreeSet::from(["0", "60"]),
            "the cell reader does not split the README's multi-value `Default` column"
        );
        assert!(
            !quoted_tokens("`10`").contains("0"),
            "the cell reader matches a substring of a stated default, so `0` would be \
             satisfied by `10`"
        );

        let documented = documented_defaults();
        let mut checked = 0;

        for row in first_table_rows(INSTALL_MD, SERVE_FLAG_TABLE_LEAD) {
            let (Some(flags), Some(stated)) = (row.first(), row.get(2)) else {
                continue;
            };
            let named = long_flags(flags);
            let stated = quoted_tokens(stated);

            for entry in &documented {
                if !named.contains(entry.flag) {
                    continue;
                }
                assert!(
                    stated.contains(entry.value.as_str()),
                    "docs/install.md's `serve` table gives `{}` the default {stated:?}, and \
                     `config::{}` is `{}` — an operator plans a deployment around the \
                     number on the page, and for a limit like `[rate_limit].max` that \
                     number is a threat model",
                    entry.flag,
                    entry.constant,
                    entry.value
                );
                checked += 1;
            }
        }

        // A floor, not a count: the table names fewer flags than `serve` has, so
        // a silent drop to zero matches would otherwise read as agreement.
        assert!(
            checked >= 7,
            "only {checked} rows of the README's `serve` table were matched against a \
             `config::DEFAULT_*` — the table scanner or the flag spellings have drifted"
        );
    }

    /// The heading that introduces `deploy/README.md`'s environment table.
    const ENV_TABLE_LEAD: &str = "### Environment variables";

    /// The `PLOMBIR_GIT_*` variables the deploy guide tells an operator to set.
    fn documented_env_vars() -> BTreeSet<&'static str> {
        let mut names = BTreeSet::new();

        for cell in first_table_cells(DEPLOY_README_MD, ENV_TABLE_LEAD) {
            names.extend(cell.split('`').filter(|token| {
                token.starts_with("PLOMBIR_GIT_")
                    && token.chars().all(|c| c.is_ascii_uppercase() || c == '_')
            }));
        }

        names
    }

    /// Every Rust source file in the workspace. `include_tests = false` removes
    /// integration-test trees, conventional `*_tests.rs` modules and inline
    /// `#[cfg(test)]` tails for production-only source censuses.
    fn workspace_rust_sources(include_tests: bool) -> Vec<(PathBuf, String)> {
        let crates = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .canonicalize()
            .expect("the workspace `crates/` directory must be reachable");

        let mut sources = Vec::new();
        let mut pending = vec![crates];

        while let Some(dir) = pending.pop() {
            let entries = std::fs::read_dir(&dir)
                .unwrap_or_else(|error| panic!("{}: {error}", dir.display()));

            for entry in entries {
                let path = entry.expect("a readable directory entry").path();
                let name = path.file_name().unwrap_or_default().to_string_lossy();

                if path.is_dir() {
                    // `tests/` is integration tests, `target/` is build output.
                    if name != "target" && (include_tests || name != "tests") {
                        pending.push(path);
                    }
                    continue;
                }
                if !name.ends_with(".rs") || (!include_tests && name.ends_with("_tests.rs")) {
                    continue;
                }

                let text = std::fs::read_to_string(&path)
                    .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
                let source = if include_tests {
                    text
                } else {
                    rust_source::production_rust_source(&text)
                };
                sources.push((path, source));
            }
        }

        sources
    }

    /// Every production `.rs` file of the workspace, with complete
    /// `#[cfg(test)]` items blanked.
    ///
    /// A directory walk rather than a list of `include_str!`s: the question is
    /// whether *anything* still reads a variable, and a fixed list would have to
    /// be edited whenever the read moves — which is the maintenance these drift
    /// tests exist to remove. Blanking `#[cfg(test)]` items is what keeps the
    /// census honest: a variable named only by an assertion about an old error
    /// message is not a variable anything reads.
    fn production_workspace_sources() -> Vec<(PathBuf, String)> {
        workspace_rust_sources(false)
    }

    /// The file that passes `variable` to a supported environment reader, if
    /// any. Call boundaries come from a string/comment-free view; the argument
    /// is then decoded from the original source at that byte-aligned offset.
    fn source_reading_env_var(sources: &[(PathBuf, String)], variable: &str) -> Option<PathBuf> {
        sources
            .iter()
            .find(|(_, text)| {
                rust_source::call_sites(
                    text,
                    &["env::var", "env::var_os", "env_secret", "env_flag"],
                )
                .into_iter()
                .any(|call| {
                    rust_source::first_string_argument(text, call).as_deref() == Some(variable)
                })
            })
            .map(|(path, _)| path.clone())
    }

    fn process_env_mutation_lines(source: &str) -> Vec<(usize, &'static str)> {
        let mut lines: Vec<_> = ["set_var", "remove_var"]
            .into_iter()
            .flat_map(|function| {
                rust_source::call_sites(source, &[function])
                    .into_iter()
                    .map(move |call| (call.line, function))
            })
            .collect();
        lines.sort_unstable_by_key(|(line, _)| *line);
        lines
    }

    #[test]
    fn env_read_scan_ignores_rust_data_and_requires_a_real_consumer() {
        let decoys = r####"
// std::env::var("PLOMBIR_GIT_DECOY");
/* env_secret("PLOMBIR_GIT_DECOY"); */
let normal = "env::var(\"PLOMBIR_GIT_DECOY\")";
let raw = r#"std::env::var_os("PLOMBIR_GIT_DECOY")"#;
let bytes = b"env_secret(\"PLOMBIR_GIT_DECOY\")";
"####;
        let decoy_sources = vec![(PathBuf::from("decoys.rs"), decoys.to_owned())];
        assert_eq!(
            source_reading_env_var(&decoy_sources, "PLOMBIR_GIT_DECOY"),
            None,
            "a variable named only by Rust data kept the consumer census green"
        );

        let live = format!(
            "{decoys}\nlet direct = std::env::var(r#\"PLOMBIR_GIT_DIRECT\"#);\n\
             let secret = env_secret(\"PLOMBIR_GIT_SECRET\");\n\
             let typed = std::env::var::<&str>(\"PLOMBIR_GIT_TYPED\");\n"
        );
        let live_sources = vec![(PathBuf::from("live.rs"), live)];
        assert_eq!(
            source_reading_env_var(&live_sources, "PLOMBIR_GIT_DIRECT"),
            Some(PathBuf::from("live.rs"))
        );
        assert_eq!(
            source_reading_env_var(&live_sources, "PLOMBIR_GIT_SECRET"),
            Some(PathBuf::from("live.rs"))
        );
        assert_eq!(
            source_reading_env_var(&live_sources, "PLOMBIR_GIT_TYPED"),
            Some(PathBuf::from("live.rs"))
        );
    }

    #[test]
    fn env_mutation_scan_ignores_call_shaped_rust_data() {
        let source = r####"
// std::env::set_var("A", "1");
/* env::remove_var("A"); */
let normal = "set_var(\"A\", \"1\")";
let raw = r#"std::env::remove_var("A")"#;
let bytes = b"env::set_var(\"A\", \"1\")";
std::env::set_var("LIVE", "1");
remove_var("LIVE");
std::env::set_var::<&str, &str>("TYPED", "1");
"####;

        assert_eq!(
            process_env_mutation_lines(source),
            vec![(7, "set_var"), (8, "remove_var"), (9, "set_var")]
        );
    }

    /// Environment mutation is process-wide, while libtest runs neighbouring
    /// tests on a shared thread pool. A private variable name and a restore tail
    /// do not isolate the mutation, and a panic can skip the restore entirely.
    #[test]
    fn rust_sources_do_not_mutate_process_environment() {
        let mut offenders = Vec::new();

        for (path, source) in workspace_rust_sources(true) {
            for (line, function) in process_env_mutation_lines(&source) {
                offenders.push(format!("{}:{line} calls {function}", path.display()));
            }
        }

        assert!(
            offenders.is_empty(),
            "Rust code must inject configuration/state instead of mutating the process environment:\n{}",
            offenders.join("\n")
        );
    }

    /// `deploy/README.md` lists the environment variables the container is
    /// driven by, and a container is exactly where a mistyped or retired
    /// variable is invisible: setting one that nothing reads looks identical to
    /// setting one that works, right up to the point where an instance meant to
    /// be closed to registration is open.
    #[test]
    fn every_environment_variable_the_deploy_readme_documents_is_read_by_the_code() {
        let documented = documented_env_vars();
        assert!(
            documented.len() >= 5,
            "only {} variables found in deploy/README.md's environment table — \
             the table scanner has stopped matching them",
            documented.len()
        );

        let sources = production_workspace_sources();
        assert!(
            sources.len() >= 50,
            "the workspace walk found only {} production sources — it is looking in the \
             wrong place",
            sources.len()
        );

        for variable in &documented {
            assert!(
                source_reading_env_var(&sources, variable).is_some(),
                "deploy/README.md tells the operator to set `{variable}`, and no production \
                 source under crates/ names it — the variable was renamed or retired, and \
                 setting it now silently does nothing"
            );
        }

        // The census has to be able to answer "no" before its "yes" is worth
        // anything (a substring scan that matches everything is vacuously green).
        assert_eq!(
            source_reading_env_var(&sources, "PLOMBIR_GIT_NOT_A_REAL_VARIABLE"),
            None,
            "the source census matches a variable that does not exist, so it cannot \
             detect one that stopped existing"
        );
    }

    // ---------------------------------------------------------------------
    // The mirror of the check above. That one asks that every documented
    // variable is real; this one asks that every real variable is documented.
    //
    // Only one of the two directions was ever checked, and it is the cheaper
    // one: a documented variable that stopped existing wastes an afternoon,
    // while an *undocumented* one cannot be found at all. Two of the three
    // shipped binaries were configured entirely by variables in this state —
    // `plombir-git-runner` will not register without `PLOMBIR_GIT_AUTH_TOKEN`, and
    // `plombir-git-mcp` has no configuration besides `PLOMBIR_GIT_URL` /
    // `PLOMBIR_GIT_PAT` — and the only place either was written down was the
    // source, or a `//!` comment aimed at whoever edits it.
    // ---------------------------------------------------------------------

    /// The pages an operator reads *before* setting anything. `include_str!`
    /// rather than a runtime read: a renamed or moved document breaks the build
    /// instead of quietly leaving the census with nothing to match against.
    const OPERATOR_DOCUMENTS: [(&str, &str); 8] = [
        ("README.md", README_MD),
        ("docs/install.md", INSTALL_MD),
        ("docs/cli.md", CLI_MD),
        ("docs/runner.md", RUNNER_MD),
        ("docs/mcp.md", MCP_MD),
        ("deploy/README.md", DEPLOY_README_MD),
        (
            "plombir-git.example.toml",
            include_str!("../../../plombir-git.example.toml"),
        ),
        ("deploy/.env.example", ENV_EXAMPLE),
    ];

    /// The file an operator copies to `deploy/.env` before the first `up`.
    const ENV_EXAMPLE: &str = include_str!("../../../deploy/.env.example");

    /// A character that can appear inside an environment-variable name, used to
    /// keep both scans below off the substrings of longer names.
    fn is_name_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_'
    }

    /// The variable name that starts at the front of `text`, if there is one.
    fn env_var_at(text: &str) -> Option<&str> {
        let end = text
            .char_indices()
            .find(|(_, c)| !is_name_char(*c))
            .map_or(text.len(), |(offset, _)| offset);
        (end > 0).then(|| &text[..end])
    }

    /// Does `text` name `variable` as a whole word? A document answers "where
    /// do I read about this" in any spelling — a table cell, a `.env` line, a
    /// sentence — but `PLOMBIR_GIT_URL` must not be answered by a page that only
    /// mentions `PLOMBIR_GIT_URLS`.
    fn names_the_variable(text: &str, variable: &str) -> bool {
        text.match_indices(variable).any(|(index, _)| {
            let before = text[..index].chars().next_back();
            let after = text[index + variable.len()..].chars().next();
            !before.is_some_and(is_name_char) && !after.is_some_and(is_name_char)
        })
    }

    /// Every environment variable production code reads, with the file that
    /// reads it.
    ///
    /// Structural call boundaries come from the byte-aligned code-only view;
    /// literal values come from the original source at those offsets. Direct
    /// Rust readers and the `env_secret` and `env_flag` wrappers accept literals. One
    /// same-file string constant is also supported, but only as the argument of
    /// a reader: a bare `const NAME = "PLOMBIR_GIT_..."` is data, not provenance.
    ///
    /// `credential_helper_env_read` is the one cross-process exception. It
    /// renders `$PLOMBIR_GIT_GIT_*` for the inline shell helper, which really does
    /// read the explicit child environment even though Rust itself only writes
    /// it. Naming that boundary keeps the exception auditable instead of
    /// treating every product-prefixed literal as a read.
    fn env_vars_read_by_the_code(sources: &[(PathBuf, String)]) -> BTreeMap<String, PathBuf> {
        const READERS: [&str; 5] = [
            "env::var",
            "env::var_os",
            "env_secret",
            "env_flag",
            "credential_helper_env_read",
        ];

        let mut read = BTreeMap::new();

        for (path, text) in sources {
            for call in rust_source::call_sites(text, &READERS) {
                let Some(argument) = rust_source::first_string_or_const_argument(text, call) else {
                    continue;
                };
                let Some(name) = env_var_at(&argument) else {
                    continue;
                };
                if name.len() == argument.len() {
                    read.entry(name.to_owned()).or_insert_with(|| path.clone());
                }
            }
        }
        read
    }

    #[test]
    fn env_read_census_is_call_aware_and_resolves_supported_indirection() {
        let source = r####"
const INDIRECT: &str = r#"PLOMBIR_GIT_INDIRECT"#;
const PAYLOAD_ONLY: &str = "PLOMBIR_GIT_PAYLOAD_ONLY";

// std::env::var("PLOMBIR_GIT_LINE_COMMENT");
/* env_secret("PLOMBIR_GIT_BLOCK_COMMENT"); */
let normal = "std::env::var(\"PLOMBIR_GIT_NORMAL_LITERAL\")";
let raw = r#"env::var_os("PLOMBIR_GIT_RAW_LITERAL")"#;
let bytes = b"env_secret(\"PLOMBIR_GIT_BYTE_LITERAL\")";
tracing::info!("PLOMBIR_GIT_LOG_ONLY");
parse_payload("PLOMBIR_GIT_PARSER_FIXTURE");

let direct = std::env::var("PLOMBIR_GIT_DIRECT");
let os = env::var_os(r#"PLOMBIR_GIT_OS"#);
let secret = env_secret("PLOMBIR_GIT_SECRET");
let typed = std::env::var::<&str>("PLOMBIR_GIT_TYPED");
let child = credential_helper_env_read(INDIRECT);
"####;
        let sources = vec![(PathBuf::from("fixture.rs"), source.to_owned())];

        assert_eq!(
            env_vars_read_by_the_code(&sources)
                .into_keys()
                .collect::<Vec<_>>(),
            [
                "PLOMBIR_GIT_DIRECT",
                "PLOMBIR_GIT_INDIRECT",
                "PLOMBIR_GIT_OS",
                "PLOMBIR_GIT_SECRET",
                "PLOMBIR_GIT_TYPED",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
            "comments, data literals, logs and parser payloads must not manufacture env reads"
        );
    }

    #[test]
    fn env_read_census_mutation_loses_the_last_real_production_reader() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rg-runner/src/config.rs");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let variable = "PLOMBIR_GIT_AUTH_TOKEN";
        let original_sources = vec![(path.clone(), rust_source::production_rust_source(&source))];
        assert!(
            env_vars_read_by_the_code(&original_sources).contains_key(variable),
            "the production fixture no longer contains the reader this mutation exercises"
        );

        let live_read = "std::env::var(\"PLOMBIR_GIT_AUTH_TOKEN\")";
        let mut mutated = source.replacen(
            live_read,
            "retired_env_reader(\"PLOMBIR_GIT_AUTH_TOKEN\")",
            1,
        );
        assert_ne!(mutated, source, "the production mutation changed nothing");
        mutated.push_str(
            r####"
const AUTH_TOKEN_DECOY: &str = "PLOMBIR_GIT_AUTH_TOKEN";
let normal = "std::env::var(\"PLOMBIR_GIT_AUTH_TOKEN\")";
let raw = r#"env_secret("PLOMBIR_GIT_AUTH_TOKEN")"#;
let bytes = b"env::var_os(\"PLOMBIR_GIT_AUTH_TOKEN\")";
"####,
        );
        let mutated_sources = vec![(path, rust_source::production_rust_source(&mutated))];

        assert!(
            !env_vars_read_by_the_code(&mutated_sources).contains_key(variable),
            "a bare constant or call-shaped Rust literal rescued the removed production reader"
        );
    }

    /// Variables the code reads that no operator is meant to set, each with the
    /// reason. The list exists so that the next undocumented variable is a
    /// decision someone made, rather than one that quietly escaped every page.
    const NOT_OPERATOR_FACING: [(&str, &str); 9] = [
        (
            "WRITE_ACTION_BASELINE",
            "test only: regenerate the Actions translation baseline from a historical revision",
        ),
        (
            "DOCKER_HOST",
            "inherited: the `docker` CLI's own setting, read only to tell one daemon from \
             another when the daemon gives no ID",
        ),
        (
            "PLOMBIR_GIT_GIT_USERNAME",
            "internal: the server exports it into the `git` subprocess it spawns and reads it \
             back through the credential helper — an operator never sets it, and setting it \
             would only be overwritten",
        ),
        (
            "PLOMBIR_GIT_GIT_PASSWORD",
            "internal: the other half of the same credential handoff to the `git` subprocess",
        ),
        (
            "PLOMBIR_GIT_NATIVE_INDEX_PACK",
            "developer toggle: an opt-in, default-off PoC of native pack indexing, described \
             in `docs/git-protocol.md` beside the code it switches — not a supported \
             deployment knob",
        ),
        (
            "PLOMBIR_GIT_TEST_PROXY_TARGET",
            "tests only: a test names a port with it to the copy of itself that it starts behind \
             a proxy",
        ),
        (
            "HOME",
            "inherited: read to expand a leading `~` in a path the operator gave, not a knob \
             Plombir Git asks anyone to set",
        ),
        (
            "PATH",
            "inherited: forwarded into CI job processes so the tools on the machine stay \
             reachable — the value is the machine's, not a Plombir Git setting",
        ),
        (
            "LANG",
            "inherited: forwarded into CI job processes alongside `PATH`, for the same reason",
        ),
    ];

    /// A variable that configures a shipped binary and is named on no page an
    /// operator reads can only be found by reading the source — which is not
    /// something the person wiring `plombir-git-mcp` into an agent, or registering
    /// a runner on a build machine, has open.
    #[test]
    fn every_environment_variable_the_code_reads_is_named_in_an_operator_document() {
        // Both scanners have to be able to answer "no" before their "yes" means
        // anything: one that matches everything is vacuously green.
        assert!(
            names_the_variable(
                "set `PLOMBIR_GIT_PAT` in the agent's env",
                "PLOMBIR_GIT_PAT"
            ),
            "the document scanner does not see a variable the pages name in backticks"
        );
        assert!(
            !names_the_variable("set PLOMBIR_GIT_PAT_FILE instead", "PLOMBIR_GIT_PAT"),
            "the document scanner accepts a longer name as a mention of a shorter one, so a \
             page that documents neither can still pass for one that documents both"
        );

        let probe = env_vars_read_by_the_code(&[(
            PathBuf::from("probe.rs"),
            "let a = env_secret(\"PLOMBIR_GIT_REAL\");\n\
             let b = std::env::var(\"OTEL_REAL\").ok();\n\
             // \"PLOMBIR_GIT_COMMENTED\"\n\
             let prose = \"see $PLOMBIR_GIT_SHELL\";\n\
             let map = json!({ \"PATH\": 1 });\n"
                .to_owned(),
        )]);
        assert_eq!(
            probe.into_keys().collect::<Vec<_>>(),
            vec!["OTEL_REAL".to_string(), "PLOMBIR_GIT_REAL".to_string()],
            "the source census counts prose, comments and plain string keys as reads, so it \
             cannot tell a variable the code uses from one it merely mentions"
        );

        let sources = production_workspace_sources();
        let read = env_vars_read_by_the_code(&sources);
        assert!(
            read.len() >= 15,
            "only {} environment variables found in the workspace sources — the census has \
             stopped matching them",
            read.len()
        );

        let mut documented = 0;
        for (variable, path) in &read {
            if let Some((_, reason)) = NOT_OPERATOR_FACING
                .iter()
                .find(|(excused, _)| excused == variable)
            {
                assert!(!reason.is_empty(), "{variable} is excused without a reason");
                continue;
            }
            assert!(
                OPERATOR_DOCUMENTS
                    .iter()
                    .any(|(_, content)| names_the_variable(content, variable)),
                "{} reads `{variable}`, and none of the {} operator documents names it — the \
                 only way to learn the variable exists is to read that file. Document it, or \
                 name it in NOT_OPERATOR_FACING with the reason nobody outside the code is \
                 meant to set it.",
                path.display(),
                OPERATOR_DOCUMENTS.len()
            );
            documented += 1;
        }

        // A floor, not a count: it fails loudly if the document scan starts
        // matching nothing and the loop above quietly agrees with itself.
        assert!(
            documented >= 8,
            "only {documented} variables were matched against an operator document — the \
             scan has drifted away from how the pages spell them"
        );

        // An excuse that outlives the read it excuses is how this list rots into
        // a place to hide the next undocumented variable.
        for (variable, _) in NOT_OPERATOR_FACING {
            assert!(
                read.contains_key(variable),
                "NOT_OPERATOR_FACING still excuses `{variable}`, which no production source \
                 reads any more — drop the entry so the list keeps meaning something"
            );
        }
    }

    // ---------------------------------------------------------------------
    // The third env surface, and the one neither check above can see.
    //
    // Both censuses above run between a document and the *Rust* sources, and
    // four of the variables `deploy/.env.example` offers — `PLOMBIR_GIT_UID`,
    // `PLOMBIR_GIT_GID`, `PLOMBIR_GIT_HTTP_PORT`, `PLOMBIR_GIT_SSH_PORT` — are never
    // read by any Rust source at all. Their only consumer is a `${NAME}`
    // substitution inside a compose file, and nothing tied the two files
    // together: renaming `${PLOMBIR_GIT_HTTP_PORT}` in the compose file leaves
    // the `.env.example` line looking alive and doing nothing. The symptom is
    // milder than the rest of this phase's — not a refused start but a setting
    // silently ignored — and it shows up only as a port that will not change.
    // ---------------------------------------------------------------------

    /// The shipped compose files, taken out of [`deployment_files`] — the same
    /// run-time walk of `deploy/`, so a compose file added tomorrow joins this
    /// contract by existing too.
    ///
    /// Narrowed to compose because a compose file is the only member of that
    /// set that *expands* a variable: the `Dockerfile` declares build args of
    /// its own, and `deploy/README.md` quotes both in prose. Counting a page
    /// that merely writes a variable down as its consumer is exactly the
    /// mistake this pair of checks exists to catch.
    fn deploy_compose_files() -> Vec<(String, String)> {
        deployment_files()
            .into_iter()
            .filter(|(name, _)| name.starts_with("deploy/docker-compose"))
            .collect()
    }

    /// Remove the one comment marker that turns the shipped optional service
    /// blocks into live YAML, while preserving their indentation. A real prose
    /// comment remains harmless because the scanners below only accept
    /// Docker/YAML identifiers in the positions they own.
    fn uncomment_yaml_line(line: &str) -> String {
        let content = line.trim_start();
        let indent = &line[..line.len() - content.len()];

        let Some(commented) = content.strip_prefix('#') else {
            return line.to_owned();
        };
        let commented = commented.strip_prefix(' ').unwrap_or(commented);
        format!("{indent}{commented}")
    }

    /// Every build argument a compose `args:` block passes, with the first file
    /// that passes it. Both Compose spellings are accepted: a mapping
    /// (`NAME: value`) and a list (`- NAME=value`).
    ///
    /// Commented service blocks count deliberately. They are shipped operator
    /// configuration, not examples: uncommenting the block is the documented
    /// way to start the optional runner, and Docker only warns when its build
    /// arguments have drifted away from the Dockerfile.
    fn build_args_passed_by_compose(files: &[(String, String)]) -> BTreeMap<String, String> {
        let mut build_args = BTreeMap::new();

        for (file, text) in files {
            let lines: Vec<String> = text.lines().map(uncomment_yaml_line).collect();
            let mut index = 0;

            while index < lines.len() {
                let line = &lines[index];
                let trimmed = line.trim();
                if trimmed.starts_with("args:") && trimmed != "args:" {
                    panic!(
                        "{file}: inline compose `args:` cannot be checked for Dockerfile drift; \
                         use the block mapping or list form"
                    );
                }
                if trimmed != "args:" {
                    index += 1;
                    continue;
                }

                let args_indent = line.len() - line.trim_start().len();
                let mut args_in_block = 0;
                index += 1;

                while index < lines.len() {
                    let candidate = &lines[index];
                    let candidate_trimmed = candidate.trim();
                    if candidate_trimmed.is_empty() {
                        index += 1;
                        continue;
                    }

                    let indent = candidate.len() - candidate.trim_start().len();
                    if indent <= args_indent {
                        break;
                    }

                    let candidate_trimmed = candidate_trimmed
                        .strip_prefix("- ")
                        .unwrap_or(candidate_trimmed);
                    let name = candidate_trimmed
                        .split_once(':')
                        .or_else(|| candidate_trimmed.split_once('='))
                        .map_or(candidate_trimmed, |(name, _)| name)
                        .trim();

                    if is_env_var_name(name) {
                        build_args
                            .entry(name.to_owned())
                            .or_insert_with(|| file.clone());
                        args_in_block += 1;
                    }
                    index += 1;
                }

                assert!(
                    args_in_block > 0,
                    "{file}: found an `args:` block but no build-argument names below it — \
                     the compose scanner no longer understands this block"
                );
            }
        }

        build_args
    }

    /// Build-argument names declared by real `ARG` instructions. Mentions in
    /// comments or later shell commands do not count as declarations.
    fn build_args_declared_by_dockerfile(text: &str) -> BTreeSet<String> {
        text.lines()
            .filter_map(|line| {
                let line = line.trim_start();
                if line.starts_with('#') {
                    return None;
                }

                let mut words = line.split_whitespace();
                let instruction = words.next()?;
                if !instruction.eq_ignore_ascii_case("ARG") {
                    return None;
                }

                let declaration = words.next()?;
                let name = declaration
                    .split_once('=')
                    .map_or(declaration, |(name, _)| name);
                is_env_var_name(name).then(|| name.to_owned())
            })
            .collect()
    }

    /// A compose build arg Dockerfile does not declare is not a hard Docker
    /// error. Docker emits a warning into the build log, ignores the value and
    /// builds the image with whatever default remains — exactly the wrong
    /// failure mode for the uid/gid knobs that make a host bind mount writable.
    #[test]
    fn every_compose_build_arg_is_declared_by_the_dockerfile() {
        let probe_compose = build_args_passed_by_compose(&[(
            "probe.yml".to_string(),
            r#"services:
  live:
    build:
      args:
        LIVE_ARG: 1
  list-form:
    build:
      args:
        - LIST_ARG=2
  # optional:
  #   build:
  #     args:
  #       COMMENTED_ARG: 3
"#
            .to_owned(),
        )]);
        assert_eq!(
            probe_compose.into_keys().collect::<Vec<_>>(),
            vec![
                "COMMENTED_ARG".to_string(),
                "LIST_ARG".to_string(),
                "LIVE_ARG".to_string(),
            ],
            "the compose scanner misses a supported `args:` spelling or the commented runner block"
        );

        let probe_dockerfile = build_args_declared_by_dockerfile(
            "# ARG COMMENT_ONLY=0\n\
             ARG FIRST=1\n\
             arg SECOND\n\
             RUN echo ARG SHELL_MENTION\n",
        );
        assert_eq!(
            probe_dockerfile.into_iter().collect::<Vec<_>>(),
            vec!["FIRST".to_string(), "SECOND".to_string()],
            "the Dockerfile scanner counts prose as a declaration or misses a real `ARG`"
        );

        let files = deployment_files();
        let compose: Vec<(String, String)> = files
            .iter()
            .filter(|(name, _)| name.starts_with("deploy/docker-compose"))
            .cloned()
            .collect();
        assert!(
            compose.len() >= 3,
            "the deploy/ walk found only {} compose files — it is looking in the wrong place",
            compose.len()
        );

        let passed = build_args_passed_by_compose(&compose);
        assert!(
            passed.len() >= 2,
            "only {} build args found across the deploy compose files — the scanner has stopped \
             matching them",
            passed.len()
        );

        let dockerfile = files
            .iter()
            .find_map(|(name, text)| (name == "Dockerfile").then_some(text))
            .expect("deployment_files() must include the root Dockerfile");
        let declared = build_args_declared_by_dockerfile(dockerfile);
        assert!(
            declared.len() >= 2,
            "only {} build args found in Dockerfile — the scanner has stopped matching `ARG` \
             instructions",
            declared.len()
        );

        for (build_arg, file) in passed {
            assert!(
                declared.contains(&build_arg),
                "{file} passes build arg `{build_arg}`, but Dockerfile declares no `ARG \
                 {build_arg}`. Docker ignores the value with only a build-log warning; declare the \
                 arg or remove it from compose"
            );
        }
    }

    /// Is `name` spelled the way an environment variable is? Uppercase is what
    /// separates an offer from a sentence: a `.env` template is half prose, and
    /// the prose contains `=` too.
    fn is_env_var_name(name: &str) -> bool {
        name.starts_with(|c: char| c.is_ascii_uppercase())
            && name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    }

    /// The variables `text` *offers*, in either of the two spellings a `.env`
    /// template uses: `NAME=value` for the ones an operator must fill in, and
    /// `# NAME=value` for the optional ones shipped commented out. Both are
    /// offers, so both need a consumer — a commented line is how this file
    /// says "set this if you need it", not how it says "this is dead".
    ///
    /// The name has to open the line. The file also *talks about* variables —
    /// `echo "PLOMBIR_GIT_UID=$(id -u)" >> .env` sits in a comment two lines
    /// above the offer itself — and a snippet showing how to append one is not
    /// a second offer of it.
    fn env_vars_offered_in(text: &str) -> BTreeSet<String> {
        let mut offered = BTreeSet::new();

        for line in text.lines() {
            let line = line.trim_start();
            let line = line.strip_prefix('#').map_or(line, str::trim_start);
            let Some((name, _)) = line.split_once('=') else {
                continue;
            };
            if is_env_var_name(name) {
                offered.insert(name.to_owned());
            }
        }

        offered
    }

    /// Every variable a compose file expands, with the file that expands it.
    ///
    /// Commented lines count, deliberately. The `runner` service in both
    /// compose files ships commented out and `deploy/.env.example` offers its
    /// credentials under "the commented `runner` service" — uncommenting is
    /// the documented way to turn it on, so a `${PLOMBIR_GIT_RUNNER_TOKEN}` that
    /// only exists behind a `#` is still the consumer of that offer.
    fn env_vars_substituted_by_compose(files: &[(String, String)]) -> BTreeMap<String, String> {
        let mut substituted = BTreeMap::new();

        for (name, text) in files {
            for (index, _) in text.match_indices("${") {
                let Some(variable) = env_var_at(&text[index + 2..]) else {
                    continue;
                };
                substituted
                    .entry(variable.to_owned())
                    .or_insert_with(|| name.clone());
            }
        }

        substituted
    }

    /// Compose substitutions that exist only to let repository tooling control
    /// Compose itself, rather than to configure a shipped Plombir Git process.
    ///
    /// Each exception carries its reason, and the contract below rejects stale
    /// entries. That keeps this a narrow classification rather than a prefix or
    /// naming loophole that could hide the next operator-facing variable.
    const COMPOSE_SUBSTITUTIONS_NOT_OPERATOR_FACING: [(&str, &str); 1] = [(
        "PLOMBIR_GIT_DEPLOY_ENV_FILE",
        "internal: runDeployConfig injects its private temporary env-file path through this \
         Compose override; normal deployments use the `.env` default instead",
    )];

    fn compose_substitution_is_operator_facing(variable: &str) -> bool {
        !COMPOSE_SUBSTITUTIONS_NOT_OPERATOR_FACING
            .iter()
            .any(|(internal, _)| internal == &variable)
    }

    /// A variable offered by `deploy/.env.example` that nothing consumes is the
    /// quietest kind of wrong: the operator sets it, the deploy comes up, and
    /// the setting is simply not there. Nothing about the file distinguishes
    /// the four variables that only a compose substitution reads from the six
    /// the server reads itself, so nothing about it survives renaming one.
    #[test]
    fn every_variable_deploy_env_example_offers_has_a_consumer() {
        // The scanner has to be able to answer "no" before its "yes" is worth
        // anything: one that matches every line is vacuously green.
        let probe = env_vars_offered_in(
            "PLOMBIR_GIT_REAL=1\n\
             # PLOMBIR_GIT_OPTIONAL=2\n\
             #   echo \"PLOMBIR_GIT_APPENDED=$(id -u)\" >> .env\n\
             # Empty = the JWT secret is used.\n\
             # PLOMBIR_GIT_PROSE is named here but never offered.\n",
        );
        assert_eq!(
            probe.into_iter().collect::<Vec<_>>(),
            vec![
                "PLOMBIR_GIT_OPTIONAL".to_string(),
                "PLOMBIR_GIT_REAL".to_string()
            ],
            "the `.env` scanner counts prose and shell snippets as offers, so it cannot tell \
             a variable the file offers from one it merely mentions"
        );

        let offered = env_vars_offered_in(ENV_EXAMPLE);
        assert!(
            offered.len() >= 10,
            "only {} variables found in deploy/.env.example — the scanner has stopped \
             matching the way the file spells them",
            offered.len()
        );

        let compose = deploy_compose_files();
        assert!(
            compose.len() >= 3,
            "the deploy/ walk found only {} compose files — it is looking in the wrong place",
            compose.len()
        );

        let sources = production_workspace_sources();
        let substituted = env_vars_substituted_by_compose(&compose);

        for variable in &offered {
            assert!(
                source_reading_env_var(&sources, variable).is_some()
                    || substituted.contains_key(variable),
                "deploy/.env.example offers `{variable}`, and nothing consumes it: no \
                 production source under crates/ names it, and no deploy/docker-compose*.yml \
                 expands `${{{variable}}}`. The variable was renamed on the consuming side, \
                 and setting it now silently does nothing — give it a consumer or drop the \
                 line"
            );
        }
    }

    /// The mirror. An operator-facing `${NAME}` a compose file expands and
    /// `.env.example` never offers is the same drift read from the other end:
    /// compose expands an unset variable to the empty string without a word,
    /// so the operator's copied `.env` has no line to fill in and no way to
    /// learn one was wanted. Repository-tooling overrides are classified
    /// separately and must remain live, reasoned exceptions.
    #[test]
    fn every_variable_the_deploy_compose_files_substitute_is_offered_in_env_example() {
        let probe = env_vars_substituted_by_compose(&[(
            "probe.yml".to_string(),
            "      - \"127.0.0.1:${PLOMBIR_GIT_PORT:-8080}:8080\"\n\
             #     --runner-id ${PLOMBIR_GIT_COMMENTED}\n\
             env_file: ${PLOMBIR_GIT_DEPLOY_ENV_FILE:-.env}\n\
             # prose about $PLOMBIR_GIT_BARE and PLOMBIR_GIT_NAKED\n\
             - '--collector.filesystem.mount-points-exclude=^/(sys|proc)($$|/)'\n"
                .to_owned(),
        )]);
        assert_eq!(
            probe.into_keys().collect::<Vec<_>>(),
            vec![
                "PLOMBIR_GIT_COMMENTED".to_string(),
                "PLOMBIR_GIT_DEPLOY_ENV_FILE".to_string(),
                "PLOMBIR_GIT_PORT".to_string()
            ],
            "the compose scanner does not read `${{NAME}}` the way compose does — it either \
             misses a substitution or counts a bare `$NAME` mention as one"
        );
        assert!(!compose_substitution_is_operator_facing(
            "PLOMBIR_GIT_DEPLOY_ENV_FILE"
        ));
        assert!(compose_substitution_is_operator_facing(
            "PLOMBIR_GIT_OPERATOR_SETTING"
        ));

        let compose = deploy_compose_files();
        assert!(
            compose.len() >= 3,
            "the deploy/ walk found only {} compose files — it is looking in the wrong place",
            compose.len()
        );

        let substituted = env_vars_substituted_by_compose(&compose);
        assert!(
            substituted.len() >= 6,
            "only {} substitutions found across the deploy compose files — the scanner has \
             stopped matching them",
            substituted.len()
        );

        let offered = env_vars_offered_in(ENV_EXAMPLE);
        for (variable, file) in &substituted {
            if !compose_substitution_is_operator_facing(variable) {
                continue;
            }
            assert!(
                offered.contains(variable),
                "{file} expands `${{{variable}}}`, and deploy/.env.example never offers it — \
                 the operator copies a `.env` with no line for it, and compose substitutes \
                 the empty string without saying so"
            );
        }

        for (variable, reason) in COMPOSE_SUBSTITUTIONS_NOT_OPERATOR_FACING {
            assert!(
                !reason.is_empty(),
                "`{variable}` is excused from the operator-facing compose contract without a \
                 reason"
            );
            assert!(
                substituted.contains_key(variable),
                "COMPOSE_SUBSTITUTIONS_NOT_OPERATOR_FACING still excuses `{variable}`, which \
                 no deploy compose file expands any more — drop the entry so the list keeps \
                 meaning something"
            );
        }
    }
}
