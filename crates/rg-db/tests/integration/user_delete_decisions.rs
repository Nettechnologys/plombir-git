//! Every scalar column that names a user carries a decision, and it is written down.
//!
//! `DELETE FROM users` reaches whatever the schema says it reaches. Twice now a
//! column naming the account that *produced* a row turned out to cascade into a
//! namespace that account did not own: card_1cfc81035e92 for the three columns
//! that own bytes, card_a2123e31ee6e for the six that own a repository's
//! configuration and history. Both were found by sweeping the schema by hand.
//!
//! This test is that sweep, kept. It reads both every `REFERENCES users(id)` and
//! every conventionally named scalar user-reference column off the live
//! migrated database, then matches them against the decisions below. A new
//! `user_id`, `author_id`, `*_by_id`, or other name from the vocabulary fails it
//! even when its migration forgot the foreign key entirely.
//!
//! * **`CASCADE`** — the row is meaningless without the account *and* lives in
//!   the account's own namespace: its credentials, sessions, subscriptions, the
//!   repositories it owns.
//! * **`SET NULL`** — the row lives in somebody else's namespace and stays
//!   useful without its author, who becomes a ghost.
//!
//! `NO FOREIGN KEY` is not an accidental omission. It is an explicit,
//! searchable contract: `organizations.owner_id` is enforced by a service
//! refusal, while author/action ids are durable snapshots. Their rows outlive
//! the account, the id stays available for audit/history, and every reader must
//! treat a missing `users` row as a ghost (card_7e4a56345094). Deciding is the
//! point; what must not happen again is a column arriving with an accidental
//! cascade or no declared rule and escaping the inventory.

use rg_db::sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

/// `(table, column, on_delete-or-absence, why)` for every scalar user reference.
const DECISIONS: &[(&str, &str, &str, &str)] = &[
    // ── The account's own namespace: it goes when the account goes ──────────
    (
        "access_tokens",
        "user_id",
        "CASCADE",
        "the account's own credential",
    ),
    (
        "agent_profiles",
        "bot_id",
        "CASCADE",
        "ADR-0001: the bot's own agent configuration and the model key its owner sealed into it",
    ),
    (
        "comment_reactions",
        "user_id",
        "CASCADE",
        "card_17593f7f902c: a reaction says that this person reacted, and nothing without them",
    ),
    (
        "commit_signing_keys",
        "user_id",
        "CASCADE",
        "the account's own public signing key and trust grant",
    ),
    (
        "ci_environment_approver_grants",
        "user_id",
        "CASCADE",
        "card_04db226ae9b3: the row is this account's authorization grant for one environment",
    ),
    (
        "import_tasks",
        "user_id",
        "CASCADE",
        "the account's own import job, targeted at a repository it is creating",
    ),
    (
        "lfs_locks",
        "owner_id",
        "CASCADE",
        "card_e8afcaf3edf6: the account's own claim on a file — it sits in somebody else's \
         repository, but a lock whose holder is gone could only ever block that repository's \
         pushes until an administrator forced it off, so it goes with the account",
    ),
    (
        "mfa_backup_codes",
        "user_id",
        "CASCADE",
        "the account's own second factor",
    ),
    (
        "notifications",
        "user_id",
        "CASCADE",
        "card_dd3f86fde48e: an inbox row is meaningless without its recipient",
    ),
    (
        "known_browsers",
        "user_id",
        "CASCADE",
        "the account's own browser evidence must disappear on deletion",
    ),
    (
        "notification_profiles",
        "user_id",
        "CASCADE",
        "personal delivery preferences and encrypted bot credential belong to the account",
    ),
    (
        "notification_deliveries",
        "user_id",
        "CASCADE",
        "recipient jobs cascade after eligible pending mandatory warnings are detached until delivery, terminal failure or expiry",
    ),
    (
        "notification_settings",
        "user_id",
        "CASCADE",
        "card_349c2b6a0d7c: the account's own mail choices",
    ),
    (
        "oauth_accounts",
        "user_id",
        "CASCADE",
        "the account's own external identity link",
    ),
    (
        "organization_members",
        "user_id",
        "CASCADE",
        "card_dd3f86fde48e: the membership is the account's grant into the organization",
    ),
    (
        "passkey_credentials",
        "user_id",
        "CASCADE",
        "the account's own credential",
    ),
    (
        "password_reset_tokens",
        "user_id",
        "CASCADE",
        "the account's own one-shot reset grant",
    ),
    (
        "email_confirmations",
        "user_id",
        "CASCADE",
        "card_ca894e30ac80: the account's own pending move to another address",
    ),
    (
        "user_avatars",
        "user_id",
        "CASCADE",
        "card_ca894e30ac80: the account's own picture",
    ),
    (
        "pr_reviewer_requests",
        "reviewer_id",
        "CASCADE",
        "the row asks this specific person for a review, and nothing can be asked of a ghost \
         (weighed with card_a2123e31ee6e and deliberately left cascading)",
    ),
    (
        "protected_branch_push_grants",
        "user_id",
        "CASCADE",
        "card_04db226ae9b3: the row is this account's direct-push grant for one branch rule",
    ),
    (
        "protected_tag_push_grants",
        "user_id",
        "CASCADE",
        "card_04db226ae9b3: the row is this account's push grant for one tag rule",
    ),
    (
        "repo_collaborators",
        "user_id",
        "CASCADE",
        "card_dd3f86fde48e: the collaborator row is the account's repository grant",
    ),
    ("repo_stars", "user_id", "CASCADE", "the account's own star"),
    (
        "repo_watches",
        "user_id",
        "CASCADE",
        "the account's own subscription",
    ),
    (
        "thread_subscriptions",
        "user_id",
        "CASCADE",
        "card_349c2b6a0d7c: the account's own subscription to an issue or pull request",
    ),
    (
        "repositories",
        "owner_id",
        "CASCADE",
        "the account owns the repository; `rg_core::user::service::delete_user` retires its \
         storage first, see user_delete_cascades_repositories.rs",
    ),
    ("ssh_keys", "user_id", "CASCADE", "the account's own key"),
    (
        "team_members",
        "user_id",
        "CASCADE",
        "card_dd3f86fde48e: the membership is the account's grant into the team",
    ),
    // ── Somebody else's namespace: the row outlives its author ─────────────
    (
        "attachments",
        "uploader_id",
        "SET NULL",
        "card_1cfc81035e92: the file lives in whichever repository it was uploaded into",
    ),
    (
        "release_assets",
        "uploader_id",
        "SET NULL",
        "card_1cfc81035e92: the asset belongs to its release, not to its uploader",
    ),
    (
        "releases",
        "author_id",
        "SET NULL",
        "card_1cfc81035e92: the release belongs to its repository, and took every asset with it",
    ),
    (
        "login_logs",
        "user_id",
        "SET NULL",
        "the instance's audit record of a sign-in attempt",
    ),
    (
        "pr_events",
        "actor_id",
        "SET NULL",
        "the pull request's timeline, in whichever repository it lives",
    ),
    (
        "ci_secrets",
        "created_by_id",
        "SET NULL",
        "card_a2123e31ee6e: the secret belongs to its repository; losing it breaks that \
         repository's pipelines",
    ),
    (
        "ci_variables",
        "created_by_id",
        "SET NULL",
        "card_a6f59b3d45f5: configuration of the repository every workflow of it reads, like \
         its secrets",
    ),
    (
        "org_ci_variables",
        "created_by_id",
        "SET NULL",
        "card_a6f59b3d45f5: configuration of the organization every repository of it reads",
    ),
    (
        "deploy_keys",
        "created_by_id",
        "SET NULL",
        "card_a2123e31ee6e: repository access the owner configured, not the departing person's \
         credential",
    ),
    (
        "webhooks",
        "created_by_id",
        "SET NULL",
        "card_1a06eda8bb7e: the repository's configuration, like a deploy key; the name is only \
         there to say what somebody leaves",
    ),
    (
        "mirrors",
        "created_by_id",
        "SET NULL",
        "card_1a06eda8bb7e: the repository's configuration, like a deploy key; the name is only \
         there to say what somebody leaves",
    ),
    (
        "push_mirrors",
        "created_by_id",
        "SET NULL",
        "card_1a06eda8bb7e: the repository's configuration, like a deploy key; the name is only \
         there to say what somebody leaves",
    ),
    (
        "commit_statuses",
        "creator_id",
        "SET NULL",
        "card_a2123e31ee6e: a check result is a fact about a commit, including on merged PRs",
    ),
    (
        "boards",
        "created_by",
        "SET NULL",
        "card_a2123e31ee6e: the board belongs to its repository or organization, together with \
         its columns and cards",
    ),
    (
        "ci_environment_approvals",
        "approved_by",
        "SET NULL",
        "card_a2123e31ee6e: the row is the audit record that an approval happened",
    ),
    (
        "time_entries",
        "user_id",
        "SET NULL",
        "card_a2123e31ee6e: the hours are summed into the issue's total by \
         time_entry_ops::total_minutes_by_issue",
    ),
    // ── User-like columns without a database reference ─────────────────────
    // `organizations.owner_id` has a complete service-level decision. The
    // remaining columns deliberately keep a durable numeric snapshot after the
    // user row is gone; routed account-deletion coverage proves their readers
    // expose a ghost instead of failing or filtering the authored row out.
    (
        "organizations",
        "owner_id",
        "NO FOREIGN KEY",
        "account deletion refuses while this account owns an organization; see \
         refuse_ownerships_this_deletion_may_not_cascade",
    ),
    (
        "owner_names",
        "owner_id",
        "NO FOREIGN KEY",
        "card_8f3f821705f2: the id of an account *or* an organization, told apart by `kind`, so no \
         single foreign key can name its parent; the row is removed by the `AFTER DELETE` trigger \
         on `users` (and on `organizations`) in the same statement as its holder",
    ),
    (
        "agent_runs",
        "bot_id",
        "NO FOREIGN KEY",
        "card_621be18a01e5: the run is the durable record that a pull request was written by an \
         agent, and the CI gate asks it for the bot's pull requests after the bot is gone; a \
         cascade would erase that answer, so a missing bot reads as a ghost",
    ),
    (
        "agent_runs",
        "triggered_by",
        "NO FOREIGN KEY",
        "card_621be18a01e5: who asked for the run, kept as a ghost snapshot beside the run",
    ),
    (
        "agent_run_quotas",
        "bot_id",
        "NO FOREIGN KEY",
        "card_b391e92474a0: a count of the runs a bot started on one UTC day, kept beside the \
         runs it counts, which outlive the bot the same way (agent_runs.bot_id); a few rows per \
         bot and day, which nothing reads once the day is over",
    ),
    (
        "branch_pushes",
        "pusher_id",
        "NO FOREIGN KEY",
        "card_1b189c69b5ec: who moved a branch of somebody's repository; the push stays theirs \
         after they leave, so nobody else's approval is mistaken for theirs or theirs for nobody's",
    ),
    (
        "branch_pushes",
        "pusher_owner_id",
        "NO FOREIGN KEY",
        "card_1b189c69b5ec: whose bot pushed, kept because a deleted bot no longer says it",
    ),
    (
        "audit_log",
        "user_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: append-only audit history keeps the actor id and denormalized username \
         as a durable ghost snapshot",
    ),
    (
        "issue_comments",
        "author_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the comment belongs to its issue; readers render a missing author as a \
         ghost",
    ),
    (
        "issues",
        "assignee_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the issue survives and its last assignment remains a ghost snapshot",
    ),
    (
        "issues",
        "author_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the issue belongs to its repository; readers render a missing author as \
         a ghost",
    ),
    (
        "merge_queue_entries",
        "enqueued_by_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the queue attempt belongs to its pull request and keeps its enqueuer as \
         a ghost",
    ),
    (
        "oci_repository",
        "owner_id",
        "NO FOREIGN KEY",
        "the value mirrors repositories.owner_id; repository deletion owns the OCI row, while \
         account deletion refuses foreign namespace ownership before the user row is removed",
    ),
    (
        "package_versions",
        "author_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: a published version belongs to its repository registry and keeps the \
         publisher as a ghost",
    ),
    (
        "packages",
        "owner_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: this is the first publisher, not namespace ownership; the package \
         belongs to its repository registry and outlives that publisher",
    ),
    (
        "pipelines",
        "triggered_by",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the run is repository history and keeps its trigger actor as a ghost",
    ),
    (
        "pipelines",
        "sender_id",
        "NO FOREIGN KEY",
        "card_788b6825b9c5: whom ci.status names; a webhook finds no such account and says null",
    ),
    (
        "pr_reviewer_requests",
        "requested_by_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the request belongs to the pull request and keeps its requester as a \
         ghost",
    ),
    (
        "pr_reviews",
        "reviewer_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the review is immutable pull-request history and keeps its reviewer as \
         a ghost",
    ),
    (
        "pull_requests",
        "author_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the pull request belongs to its repository and keeps its author as a \
         ghost",
    ),
    (
        "pull_requests",
        "auto_merge_enabled_by_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the pull request keeps who enabled auto-merge as a ghost audit \
         snapshot",
    ),
    (
        "pull_requests",
        "reviewer_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the last assigned reviewer remains visible as a ghost on the pull \
         request",
    ),
    (
        "review_comments",
        "author_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the inline comment belongs to its review and keeps its author as a \
         ghost",
    ),
    (
        "review_comments",
        "resolved_by_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: thread resolution is history and keeps its resolver as a ghost",
    ),
    (
        "review_comments",
        "suggestion_applied_by_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: applying a suggestion is history and keeps its actor as a ghost",
    ),
    (
        "wiki_pages",
        "author_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the page belongs to its repository and keeps its last editor as a \
         ghost",
    ),
    (
        "wiki_revisions",
        "author_id",
        "NO FOREIGN KEY",
        "card_7e4a56345094: the immutable revision keeps its author as a ghost",
    ),
];

/// Scalar column names which mean "this row stores a users.id" in Plombir Git.
///
/// Serialized arrays are deliberately not pretended into this scalar guard;
/// card_ce8b75ca7ed2 tracks the three JSON allow-lists and their own source
/// belt.
const USER_REFERENCE_COLUMN_NAMES: &[&str] = &[
    "actor_id",
    "approved_by",
    "assignee_id",
    "author_id",
    "auto_merge_enabled_by_id",
    "bot_id",
    "created_by",
    "created_by_id",
    "creator_id",
    "enqueued_by_id",
    "owner_id",
    "push_by",
    "pusher_id",
    "pusher_owner_id",
    "requested_by_id",
    "resolved_by_id",
    "reviewer_id",
    "sender_id",
    "suggestion_applied_by_id",
    "triggered_by",
    "uploader_id",
    "user_id",
];

struct TempDb {
    path: std::path::PathBuf,
}

impl TempDb {
    fn new() -> Self {
        Self {
            path: std::env::temp_dir().join(format!(
                "plombir-git-user-fk-decisions-{}.db",
                uuid::Uuid::new_v4().simple()
            )),
        }
    }

    fn url(&self) -> String {
        format!("sqlite://{}?mode=rwc", self.path.display())
    }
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

/// Every scalar column that stores a `users.id` — by its name, or by a foreign
/// key to `users(id)` under any name — with its actual `ON DELETE` action or
/// the explicit `NO FOREIGN KEY` state.
///
/// The foreign-key half used to be missing: the query read the vocabulary
/// below and nothing else, so a `REFERENCES users(id) ON DELETE CASCADE` under
/// a name outside it (the first one was a bot's `bot_id`) was invisible to the
/// census its module docs describe.
async fn live_user_references(db: &DatabaseConnection) -> Vec<(String, String, String)> {
    let names = USER_REFERENCE_COLUMN_NAMES
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!(
                r#"
            SELECT m.name AS child,
                   p.name AS column_name,
                   COALESCE(f."on_delete", 'NO FOREIGN KEY') AS on_delete
            FROM sqlite_master m
            JOIN pragma_table_info(m.name) p
            LEFT JOIN pragma_foreign_key_list(m.name) f
              ON f."from" = p.name AND f."table" = 'users' AND f."to" = 'id'
            WHERE m.type = 'table'
              AND m.name <> 'users'
              AND m.name NOT LIKE 'sqlite_%'
              AND (p.name IN ({names}) OR f."table" IS NOT NULL)
            ORDER BY m.name, p.name
            "#
            ),
        ))
        .await
        .expect("read scalar columns that name users");

    rows.iter()
        .map(|row| {
            (
                row.try_get::<String>("", "child").expect("decode table"),
                row.try_get::<String>("", "column_name")
                    .expect("decode column"),
                row.try_get::<String>("", "on_delete")
                    .expect("decode on delete"),
            )
        })
        .collect()
}

fn decision_drift(live: &[(String, String, String)]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut undeclared = Vec::new();
    let mut disagreeing = Vec::new();
    for (table, column, on_delete) in live {
        match DECISIONS
            .iter()
            .find(|(t, c, _, _)| t == table && c == column)
        {
            None => undeclared.push(format!("{table}.{column} -> {on_delete}")),
            Some((_, _, decided, _)) if decided != on_delete => disagreeing.push(format!(
                "{table}.{column}: the schema says {on_delete}, the decision says {decided}"
            )),
            Some(_) => {}
        }
    }

    let stale = DECISIONS
        .iter()
        .filter(|(table, column, _, _)| !live.iter().any(|(t, c, _)| t == table && c == column))
        .map(|(table, column, _, _)| format!("{table}.{column}"))
        .collect();
    (undeclared, disagreeing, stale)
}

#[tokio::test]
async fn every_scalar_user_reference_carries_a_written_down_decision() {
    let temp = TempDb::new();
    let db = rg_db::connect_with_pool(&temp.url(), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to throwaway database");
    rg_db::run_migrations(&db).await.expect("run migrations");

    let live = live_user_references(&db).await;
    let (undeclared, disagreeing, stale) = decision_drift(&live);

    assert!(
        undeclared.is_empty(),
        "a scalar user-reference column arrived with no decision recorded in this test. Deciding \
         is the point — write down whether the row belongs to the account (CASCADE), lives in \
         somebody else's namespace (SET NULL), or temporarily has no FK and which card owns that \
         debt: {undeclared:?}"
    );
    assert!(
        disagreeing.is_empty(),
        "the schema no longer matches the decision recorded for it: {disagreeing:?}"
    );

    assert!(
        stale.is_empty(),
        "a decision is recorded for a user-like column the schema no longer has — drop it so this \
         list stays readable: {stale:?}"
    );
}

#[tokio::test]
async fn a_new_user_like_column_without_a_foreign_key_is_not_invisible() {
    let temp = TempDb::new();
    let db = rg_db::connect_with_pool(&temp.url(), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to throwaway database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    db.execute_unprepared(
        "CREATE TABLE accidental_grants (
             id integer NOT NULL PRIMARY KEY AUTOINCREMENT,
             user_id bigint NOT NULL
         )",
    )
    .await
    .expect("mutate the live schema with an undecided user-like column");

    let live = live_user_references(&db).await;
    let (undeclared, _, _) = decision_drift(&live);
    assert!(
        undeclared
            .iter()
            .any(|entry| entry == "accidental_grants.user_id -> NO FOREIGN KEY"),
        "the guard failed to discover the undecided no-FK column: {undeclared:?}"
    );
}
