//! Import pipeline service — orchestrates full repository migration.
//!
//! Supports importing from GitHub, GitLab, Gitea and Forgejo, including:
//! - Repository cloning (git clone --bare) + Plombir Git DB registration
//! - Labels and milestones
//! - Issues with comments
//! - Pull/Merge requests with reviews/comments
//! - Releases
//! - Wiki pages, cloned from the source's `<repo>.wiki.git`
//!
//! Gitea and Forgejo are imported through the same steps as GitHub, whose API
//! they answer under `/api/v1`. A generic Git import clones the repository only.
//!
//! The import runs asynchronously and updates progress in the
//! import_tasks database table.
//!
//! ## Imported content belongs to the account that imported it
//!
//! Every issue, comment, review, merge request and release this module writes is
//! attributed to `task.user_id`. There is no mapping from a source-platform
//! login to a local account, and the code no longer pretends otherwise: it used
//! to walk the source's issues and PRs to collect logins, hand them to a
//! `map_users` whose whole body was `mapping.entry(login).or_insert(task.user_id)`,
//! and then look each author up in the constant map it had just built
//! (card_dd6ae4f40206). The lookups that missed fell through to a hardcoded
//! user id `1`, which is not "the admin" on any instance where account 1 was
//! renamed, deleted, or never an admin to begin with.
//!
//! Attributing by name match is not the obvious fix it looks like. The source
//! platform's `alice` and this instance's `alice` are unrelated accounts, so a
//! name match would let anyone who can import a repository publish issues and
//! reviews under a colleague's name. A real mapping needs the importer to state
//! it — there is no API or UI to state one, so there is no mapping to store,
//! and `import_tasks.user_mapping` is gone rather than left NULL forever.
//!
//! ## The source platform's access token
//!
//! The PAT the user hands us for the source platform lives in memory only, for
//! exactly as long as the import runs: [`start_import`] passes it straight to
//! the worker it spawns and never writes it to the task row. It is not stored
//! because nothing would ever read it back — an interrupted import is failed
//! ([`crate::import::abandoned`]), never resumed — and a stored copy is a copy
//! that outlives its purpose, in the DB and in every polled status response. See
//! the note on `rg_db::entities::import_task`.
//!
//! For the same reason a failure reason goes through
//! [`mask_source_credentials`] before it is persisted or logged: the token
//! reaches `git`/the platform API, so it can come back inside their error text.
//!
//! On the way to `git` the token travels through the **environment**, read back
//! by an inline credential helper — never through argv and never through the
//! clone URL, which git copies verbatim into the new repository's
//! `remote.origin.url`. See [`rg_git::credentials::credential_invocation`],
//! which mirror sync shares: both hand a secret to a user-supplied remote.
//!
//! ## A token typed into the source URL
//!
//! `https://user:token@host/repo.git` would put that same token in
//! `import_tasks.source_url`, which *is* stored and *is* returned by every
//! status poll. So [`start_import`] takes it back out
//! ([`crate::net::split_url_credentials`]) and treats it as the token it is —
//! in memory, for the life of the import. The login half stays in the URL: it
//! is not a secret, this table has no column for it, and `git` needs it to
//! authenticate. Rows written before that are stripped at startup by
//! [`strip_legacy_source_url_credentials`].

use anyhow::{Context, Result};
use chrono::Utc;
use rg_git::cli_gateway::global_gateway;
use rg_git::credentials::{credential_invocation, GitCredentials};
use sea_orm::{ActiveValue::Set, DatabaseConnection};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

use rg_db::entities::import_task::{self, Model as ImportTask};
use rg_db::entities::{issue, issue_comment, label, milestone, pr_review, review_comment};
use rg_db::ops::imported_object_ops::{self, ObjectKind, SourceRepository};
use rg_db::ops::{import_task_ops, label_ops, milestone_ops, org_ops, user_ops};

use crate::db::DbPools as _;
use crate::import::github_client::{
    ApiDialect, GitHubClient, GitHubComment, GitHubIssue, GitHubLabel, GitHubMilestone, GitHubPR,
    GitHubRef, GitHubRelease, GitHubReview, GitHubReviewComment,
};
use crate::import::gitlab_client::{
    GitLabApproval, GitLabClient, GitLabDiscussion, GitLabIssue, GitLabLabel, GitLabMR,
    GitLabMilestone, GitLabNote, GitLabNotePosition, GitLabRelease,
};
pub use crate::import::importer::Importer;
use crate::import::names::{self, Titled};
use crate::import::objects::{
    self, Brought, NewIssue, NewLineComment, NewPullRequest, NewRelease, PartRefused,
};
use crate::import::patience::Patience;
use crate::import::pull_heads::{Heads, KeptHeads, SourceHead};
use crate::import::source_refs::{self, SourceRefs};
use crate::operation_lock::{self, OperationLock};
use crate::platform::fs::{path_error, REPO_ROOT_HINT};
use crate::pull_request::held_commits::ImportedCommits;

/// Statistics collected during import.
#[derive(Debug, Default, serde::Serialize)]
pub struct ImportStats {
    pub repo_cloned: bool,
    pub labels_imported: usize,
    /// Labels the source listed, the target did not already have, and the
    /// target could not create.
    pub labels_failed: Vec<ImportedObjectFailure>,
    pub milestones_imported: usize,
    /// Milestones the target could not create. Issues and pull requests that
    /// point at one of these are imported without their milestone.
    pub milestones_failed: Vec<ImportedObjectFailure>,
    pub issues_imported: usize,
    /// Issues an earlier import of the same source had already brought.
    pub issues_already_here: usize,
    /// Issues the target could not write. An issue keeps the number it had at
    /// its source, so one whose number the target already holds lands here
    /// rather than under another number.
    pub issues_failed: Vec<ImportedObjectFailure>,
    /// Issue comments (GitHub) and issue notes (GitLab) actually written.
    pub issue_comments_imported: usize,
    /// Pull-request conversation comments (GitHub) and merge-request notes
    /// (GitLab) actually written. ForgeKeep keeps a pull request's
    /// conversation as comment-only reviews, so that is where they land.
    pub pr_comments_imported: usize,
    /// Comments and notes of either kind the target could not write.
    pub comments_failed: Vec<ImportedObjectFailure>,
    /// GitLab system notes ("added label", "mentioned in"), left out on
    /// purpose: they describe GitLab's own events, not something a person
    /// wrote. Counted so the source's note total still adds up.
    pub system_notes_skipped: usize,
    pub prs_imported: usize,
    /// Pull and merge requests an earlier import had already brought.
    pub prs_already_here: usize,
    /// Pull request heads kept under `refs/imported-pulls/`, so the commits of
    /// pull requests whose branch is gone stay in the repository.
    pub pull_request_heads_imported: usize,
    /// Why the pull request heads could not be fetched, when they could not.
    /// The branches and tags are cloned either way.
    pub pull_request_heads_failed: Option<&'static str>,
    /// Pull and merge requests the target could not write, for the same
    /// reason as [`Self::issues_failed`].
    pub prs_failed: Vec<ImportedObjectFailure>,
    /// Pull and merge requests that are open at the source and closed here,
    /// because their head commit did not come over (card_e0da85bcaa76).
    pub prs_without_head: Vec<ImportedObjectFailure>,
    pub pr_reviews_imported: usize,
    /// Comments on lines of a pull request's diff, written under the review
    /// they belong to (card_f6c67a05c6b0). Their failures are counted with the
    /// other comments in [`Self::comments_failed`].
    pub pr_review_comments_imported: usize,
    /// Reviews the target could not write, or that carry no time they were
    /// submitted at. Unsubmitted (`PENDING`) GitHub drafts are not reviews
    /// yet and appear in neither list.
    pub pr_reviews_failed: Vec<ImportedObjectFailure>,
    pub releases_imported: usize,
    /// Releases an earlier import had already brought. The files it did not
    /// get to are brought now.
    pub releases_already_here: usize,
    /// Releases the source listed but the target could not create.
    pub releases_failed: Vec<ReleaseImportFailure>,
    /// Files of imported releases, downloaded from the source and stored
    /// (card_e5197b84a524).
    pub release_assets_imported: usize,
    /// Files an imported release lists and the import did not store, each
    /// with the release's tag and the reason.
    pub release_assets_failed: Vec<crate::import::release_assets::ReleaseAssetImportFailure>,
    /// Links of imported GitLab releases that lead somewhere other than a file
    /// the source stores, kept as links in the release's notes rather than
    /// fetched (card_aafa0452e8fd).
    pub release_links_kept: Vec<crate::import::release_assets::ReleaseLinkKept>,
    pub wiki_pages_imported: usize,
    /// LFS objects downloaded from the source and stored for the target.
    pub lfs_objects_imported: usize,
    /// LFS objects the cloned history points at and the source did not give,
    /// each with a path it is committed under and the reason. The clone holds
    /// their pointers, so these are the files `git lfs pull` will fail on.
    pub lfs_objects_failed: Vec<crate::lfs::fetch::LfsFetchFailure>,
    /// The source's listing beside what the target holds, built once the
    /// import is done ([`crate::import::receipt`], card_29def7a1e172).
    pub receipt: Option<crate::import::receipt::ImportReceipt>,
    /// What was imported under a shorter name than the source gives it, or with
    /// a shorter description, because the column holds 255 characters.
    pub shortened: Vec<ImportedObjectFailure>,
    /// Milestones imported without their due date, because it lies in no year
    /// a database keeps.
    pub due_dates_left_out: Vec<ImportedObjectFailure>,
    /// What the source listed, gathered for the receipt as it is read.
    #[serde(skip)]
    pub inventory: crate::import::receipt::SourceInventory,
}

/// The source platform's record of who wrote an imported object, kept as a
/// byline beside the importer's `author_id` (card_04088376105b).
///
/// Never a local account: the source's `alice` and this instance's `alice` are
/// unrelated, which is why `author_id` stays the importer (see the module
/// docs). An object the source names no author for — a deleted account, a
/// ghost — keeps no byline rather than an invented one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct OriginalAuthor {
    pub(super) login: Option<String>,
    pub(super) id: Option<i64>,
    pub(super) service: Option<String>,
}

impl OriginalAuthor {
    /// The most a byline column holds (`varchar(255)` on MySQL). Both
    /// platforms cap logins far below it; a longer one is not a login.
    const MAX_LOGIN_CHARS: usize = 255;

    fn github(
        origin: &SourceOrigin,
        user: Option<&crate::import::github_client::GitHubUser>,
    ) -> Self {
        user.map_or_else(Self::default, |user| {
            Self::named(origin, &user.login, user.id)
        })
    }

    fn gitlab(
        origin: &SourceOrigin,
        user: Option<&crate::import::gitlab_client::GitLabUser>,
    ) -> Self {
        user.map_or_else(Self::default, |user| {
            Self::named(origin, &user.username, user.id)
        })
    }

    fn named(origin: &SourceOrigin, login: &str, id: i64) -> Self {
        if login.is_empty() || login.chars().count() > Self::MAX_LOGIN_CHARS {
            return Self::default();
        }
        Self {
            login: Some(login.to_string()),
            id: Some(id),
            service: Some(origin.service.clone()),
        }
    }
}

/// Which platform an import's source is, and which instance of it — what an
/// imported byline's `original_service` records.
///
/// An account id means something only on the instance that issued it: user 42
/// on github.com and user 42 on a GitHub Enterprise server are two people. Sign-
/// in through GitHub and GitLab is github.com and gitlab.com only, so those two
/// get the bare `github` / `gitlab`, and every other host is spelled out —
/// `github:ghe.example.com` — so a later re-attribution by account id
/// (card_2a006cf365f6) can never hand somebody the history of a namesake on
/// another server. The host comes from the address the importer chose, not
/// from anything the source says about its users.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceOrigin {
    service: String,
    /// The server down to the path its API is under, because the ids of the
    /// objects an import brings are that server's
    /// ([`rg_db::entities::imported_object`]).
    server: String,
    /// The id the server gives the repository that is imported.
    repository: i64,
}

impl SourceOrigin {
    const MAX_SERVICE_BYTES: usize = 255;

    /// From the GitHub API base [`parse_github_url`] derived: `api.github.com`
    /// is github.com.
    fn github(api_base_url: &str) -> Result<Self> {
        Self::from_api(api_base_url, "github", "api.github.com")
    }

    /// From the GitLab API base [`parse_gitlab_url`] derived.
    fn gitlab(api_base_url: &str) -> Result<Self> {
        Self::from_api(api_base_url, "gitlab", "gitlab.com")
    }

    /// From the Gitea / Forgejo API base [`parse_gitea_url`] derived. There is
    /// no public instance whose sign-in this server can vouch for, so the host
    /// is always spelled out — `gitea:codeberg.org` — and no byline from one is
    /// ever re-attributed.
    fn gitea(api_base_url: &str) -> Result<Self> {
        Self::from_api(api_base_url, "gitea", "")
    }

    fn from_api(api_base_url: &str, platform: &str, public_host: &str) -> Result<Self> {
        let url = reqwest::Url::parse(api_base_url)
            .with_context(|| format!("the {platform} API address {api_base_url} does not parse"))?;
        let host = url
            .host_str()
            .with_context(|| format!("the {platform} API address {api_base_url} names no host"))?
            .to_ascii_lowercase();
        let service = match url.port() {
            None if host == public_host => platform.to_string(),
            None => format!("{platform}:{host}"),
            Some(port) => format!("{platform}:{host}:{port}"),
        };
        // The scheme and the port are both in it, and the port even where the
        // scheme implies it: nothing says that `http` and `https` of one host
        // are one server, and `:443` spelled out is not another one.
        let port = url
            .port_or_known_default()
            .with_context(|| format!("the {platform} API address {api_base_url} has no port"))?;
        let path = url.path().trim_end_matches('/');
        let server = format!("{platform}:{}://{host}:{port}{path}", url.scheme());
        // Both columns are `varchar(255)` on MySQL and a DNS name may be 253
        // characters before its port. For a byline such a host is named no more
        // precisely, which costs nothing: only the bare forms are ever
        // re-attributed. Two servers must never pass for one, though.
        Ok(Self {
            service: if service.len() > Self::MAX_SERVICE_BYTES {
                format!("{platform}:other")
            } else {
                service
            },
            server: if server.len() > Self::MAX_SERVICE_BYTES {
                format!("{platform}#{}", hex::encode(Sha256::digest(&server)))
            } else {
                server
            },
            repository: 0,
        })
    }

    fn of_repository(self, repository: i64) -> Self {
        Self { repository, ..self }
    }

    /// The repository this import reads, as the records of what it brought into
    /// `repo_id` name it.
    fn source(&self, repo_id: i64) -> SourceRepository<'_> {
        SourceRepository {
            repo_id,
            origin: &self.server,
            source_repo_id: self.repository,
        }
    }

    #[cfg(test)]
    fn github_com() -> Self {
        Self::github("https://api.github.com").expect("github.com parses")
    }

    #[cfg(test)]
    fn gitlab_com() -> Self {
        Self::gitlab("https://gitlab.com/api/v4").expect("gitlab.com parses")
    }
}

/// A safe, actionable summary for the task owner. Raw database errors and
/// source-supplied response text stay in the server log.
#[derive(Debug, serde::Serialize)]
pub struct ReleaseImportFailure {
    pub tag_name: String,
    pub reason: &'static str,
}

/// One source object the import did not write, named the way the source names
/// it (a label's name, a milestone's title, `issue #12 comment 3456`) with a
/// reason the task owner can act on. Like [`ReleaseImportFailure`], the raw
/// database error stays in the server log.
#[derive(Debug, serde::Serialize)]
pub struct ImportedObjectFailure {
    pub source: String,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy)]
enum ImportedObject {
    Label,
    Milestone,
    Issue,
    PullRequest,
}

impl ImportedObjectFailure {
    /// The insert of `source` was refused. Logs the full error and keeps only
    /// its class.
    fn insert_failed(source: String, object: ImportedObject, error: &anyhow::Error) -> Self {
        tracing::warn!(
            object = ?object,
            source = %source,
            error = %format!("{error:#}"),
            "failed to import object"
        );
        let reason = match (object, rg_db::is_unique_violation_anyhow(error)) {
            // The object's own number is free: something written on it was
            // refused, and it is not left here without that.
            (ImportedObject::Issue | ImportedObject::PullRequest, _)
                if error.downcast_ref::<PartRefused>().is_some() =>
            {
                "a part of it could not be saved, so none of it was; import again to retry, and \
                 ask the instance operator to check the server log if it stays"
            }
            (ImportedObject::Label, true) => "a label with this name already exists",
            (ImportedObject::Milestone, true) => "a milestone with this title already exists",
            (ImportedObject::Issue, true) => {
                "the target repository already has an issue with this number"
            }
            (ImportedObject::PullRequest, true) => {
                "the target repository already has a pull request with this number"
            }
            (ImportedObject::Label, false) => {
                "label creation failed; ask the instance operator to check the server log"
            }
            (ImportedObject::Milestone, false) => {
                "milestone creation failed; ask the instance operator to check the server log"
            }
            (ImportedObject::Issue, false) => {
                "issue creation failed; ask the instance operator to check the server log"
            }
            (ImportedObject::PullRequest, false) => {
                "pull request creation failed; ask the instance operator to check the server log"
            }
        };
        Self { source, reason }
    }
}

fn release_failure_reason(tag_name: &str, error: &anyhow::Error) -> &'static str {
    if error.downcast_ref::<crate::error::Conflict>().is_some() {
        "a release with this tag already exists"
    } else if error
        .downcast_ref::<crate::error::InvalidRequest>()
        .is_some()
    {
        if tag_name.is_empty() {
            "the release has an empty tag or title"
        } else if tag_name.chars().count() > crate::text_limits::MAX_LINE_CHARS {
            "its tag is longer than the 255 characters a tag of a release may have here"
        } else {
            "its notes are longer than 65,536 characters"
        }
    } else {
        "release creation failed; ask the instance operator to check the server log"
    }
}

#[cfg(test)]
mod source_origin_tests {
    use super::*;

    /// Issue 1 of one server is not issue 1 of another, and neither is that of
    /// two servers kept under two paths of one host.
    #[test]
    fn two_servers_are_never_taken_for_one() {
        let long = format!("https://{}.example", "a".repeat(250));
        let servers = [
            SourceOrigin::gitea("https://git.example/api/v1"),
            SourceOrigin::gitea("https://git.example/other/api/v1"),
            SourceOrigin::gitea("https://git.example:8443/api/v1"),
            SourceOrigin::gitea("http://git.example/api/v1"),
            SourceOrigin::gitea("http://git.example:443/api/v1"),
            SourceOrigin::github("https://git.example/api/v1"),
            SourceOrigin::gitea(&format!("{long}/api/v1")),
            SourceOrigin::gitea(&format!("{long}/other/api/v1")),
        ]
        .map(|origin| origin.unwrap().server);
        for (index, server) in servers.iter().enumerate() {
            assert!(server.len() <= SourceOrigin::MAX_SERVICE_BYTES, "{server}");
            assert!(!servers[..index].contains(server), "{server}");
        }
    }

    /// Spelled with its port or without, it is one server, and a second import
    /// from it has to find what the first one brought.
    #[test]
    fn one_server_is_not_taken_for_two() {
        let server = |url: &str| SourceOrigin::gitea(url).unwrap().server;
        assert_eq!(
            server("https://git.example/api/v1"),
            server("https://GIT.example:443/api/v1/")
        );
        assert_eq!(
            server("http://git.example/api/v1"),
            server("http://git.example:80/api/v1")
        );
    }
}

#[cfg(test)]
mod release_import_tests {
    use super::*;
    use crate::import::gitlab_client::GitLabReleaseAssets;
    use sea_orm::{ConnectionTrait, Database, Statement};

    async fn test_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        for (id, username) in [(1, "someone_else"), (2, "importer")] {
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!(
                    "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
                     VALUES({id}, '{username}', '{username}@example.invalid', 'x', 0, 1, '2024-01-01T00:00:00Z', '2024-01-01T00:00:00Z')"
                ),
            ))
            .await
            .unwrap();
        }
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(1, 2, 'imported', 0, 'main', 0, 0, '2024-01-01', '2024-01-01')"
                .to_string(),
        ))
        .await
        .unwrap();
        db
    }

    fn github_release(tag: &str) -> GitHubRelease {
        GitHubRelease {
            id: 10,
            tag_name: tag.to_string(),
            name: None,
            body: None,
            prerelease: false,
            draft: false,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            published_at: None,
            assets: Vec::new(),
            author: None,
        }
    }

    fn gitlab_release(tag: &str) -> GitLabRelease {
        GitLabRelease {
            tag_name: tag.to_string(),
            name: None,
            description: None,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            released_at: None,
            assets: GitLabReleaseAssets {
                count: 0,
                sources: Vec::new(),
                links: Vec::new(),
            },
            author: None,
        }
    }

    #[tokio::test]
    async fn github_releases_belong_to_importer_and_name_failed_tags() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let root = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::instance_blob_storage(root.path());
        let guard = crate::import::trust::TrustedImportOrigins::default();
        let mut assets = crate::import::release_assets::ReleaseAssetFetcher::new(
            &db,
            &storage,
            root.path(),
            crate::import::release_assets::AssetDestination {
                repo_id: 1,
                owner: "importer",
                name: "imported",
                importer_id: 2,
            },
            crate::import::release_assets::AssetSource {
                dialect: crate::import::release_assets::AssetApi::GitHub,
                api_base_url: "https://api.github.com",
                owner: "octo",
                repo: "widgets",
                token: "",
            },
            &guard,
            crate::storage_quota::StorageLimits::default(),
            crate::clone_budget::PassAllowance::unlimited(),
        )
        .unwrap();
        let count = import_github_releases(
            &db,
            1,
            Importer::for_operator(2),
            &SourceOrigin::github_com(),
            // Newest first, as the source lists them: the release with the
            // byline is the oldest, so it is the one created.
            &[
                github_release(""),
                github_release("v1"),
                GitHubRelease {
                    author: Some(crate::import::github_client::GitHubUser {
                        id: 51,
                        login: "release-author".to_string(),
                        email: None,
                        avatar_url: None,
                        user_type: None,
                    }),
                    ..github_release("v1")
                },
            ],
            &mut assets,
            &mut stats,
        )
        .await
        .unwrap();

        assert_eq!(count, 1);
        let saved = rg_db::ops::release_ops::find_by_repo_and_tag(&db, 1, "v1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.author_id, Some(2));
        assert_eq!(
            (
                saved.original_author.as_deref(),
                saved.original_author_id,
                saved.original_service.as_deref()
            ),
            (Some("release-author"), Some(51), Some("github")),
            "the release keeps who published it on GitHub as a byline"
        );
        assert_eq!(stats.releases_failed.len(), 2);
        assert_eq!(stats.releases_failed[0].tag_name, "v1");
        assert_eq!(
            stats.releases_failed[0].reason,
            "a release with this tag already exists"
        );
        assert_eq!(stats.releases_failed[1].tag_name, "");
        assert_eq!(
            stats.releases_failed[1].reason,
            "the release has an empty tag or title"
        );
        assert!(stats.completion_stage().contains("2 release(s)"));
        assert!(serde_json::to_value(&stats).unwrap()["releases_failed"].is_array());
    }

    /// card_e5197b84a524: a created release hands its listed files to the
    /// asset fetcher. The address here is one this server may not reach, so the
    /// file is refused without a connection — and named under its release's
    /// tag, which only the release step knows.
    #[tokio::test]
    async fn a_github_releases_files_go_through_the_asset_fetcher() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let root = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::instance_blob_storage(root.path());
        let guard = crate::import::trust::TrustedImportOrigins::default();
        let mut assets = crate::import::release_assets::ReleaseAssetFetcher::new(
            &db,
            &storage,
            root.path(),
            crate::import::release_assets::AssetDestination {
                repo_id: 1,
                owner: "importer",
                name: "imported",
                importer_id: 2,
            },
            crate::import::release_assets::AssetSource {
                dialect: crate::import::release_assets::AssetApi::GitHub,
                api_base_url: "http://127.0.0.1:9",
                owner: "octo",
                repo: "widgets",
                token: "",
            },
            &guard,
            crate::storage_quota::StorageLimits::default(),
            crate::clone_budget::PassAllowance::unlimited(),
        )
        .unwrap();
        let release = GitHubRelease {
            assets: vec![crate::import::github_client::GitHubAsset {
                id: 1,
                name: "widgets.tgz".to_string(),
                content_type: String::new(),
                size: 3,
                download_count: 0,
                browser_download_url: String::new(),
                created_at: "2024-01-01T00:00:00Z".to_string(),
                digest: None,
            }],
            ..github_release("v3")
        };

        import_github_releases(
            &db,
            1,
            Importer::for_operator(2),
            &SourceOrigin::github_com(),
            &[release],
            &mut assets,
            &mut stats,
        )
        .await
        .unwrap();

        let failed: Vec<(&str, &str)> = stats
            .release_assets_failed
            .iter()
            .map(|failure| (failure.tag_name.as_str(), failure.filename.as_str()))
            .collect();
        assert_eq!(failed, [("v3", "widgets.tgz")]);
        assert!(stats.completion_stage().contains("1 release asset(s)"));
        assert!(serde_json::to_value(&stats).unwrap()["release_assets_failed"].is_array());
    }

    /// A fetcher for the test repository whose source is `api_base_url`; the
    /// default guard refuses every address, so nothing is downloaded.
    fn asset_fetcher<'a>(
        db: &'a DatabaseConnection,
        storage: &'a dyn crate::blob_storage::BlobStorage,
        root: &'a Path,
        guard: &'a crate::import::trust::TrustedImportOrigins,
        dialect: crate::import::release_assets::AssetApi,
        api_base_url: &'a str,
    ) -> crate::import::release_assets::ReleaseAssetFetcher<'a> {
        crate::import::release_assets::ReleaseAssetFetcher::new(
            db,
            storage,
            root,
            crate::import::release_assets::AssetDestination {
                repo_id: 1,
                owner: "importer",
                name: "imported",
                importer_id: 2,
            },
            crate::import::release_assets::AssetSource {
                dialect,
                api_base_url,
                owner: "octo",
                repo: "widgets",
                token: "",
            },
            guard,
            crate::storage_quota::StorageLimits::default(),
            crate::clone_budget::PassAllowance::unlimited(),
        )
        .unwrap()
    }

    /// `(tag, created_at)` of the test repository's releases, in the order
    /// the release list serves them.
    async fn listed(db: &DatabaseConnection) -> Vec<(String, String)> {
        let (releases, _) = rg_db::ops::release_ops::list_by_repo(db, 1, true, 0, 50)
            .await
            .unwrap();
        releases
            .into_iter()
            .map(|release| (release.tag_name, release.created_at.to_rfc3339()))
            .collect()
    }

    /// card_68e006f5a39c: imported releases keep the dates their source
    /// published them on, and the release list shows the newest first — the
    /// source lists them newest first, and created in that order and dated by
    /// the import, the newest came out at the bottom. A draft has no
    /// publication date yet and keeps its creation date; two releases of one
    /// second keep the source's order.
    #[tokio::test]
    async fn imported_releases_keep_their_dates_and_list_newest_first() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let root = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::instance_blob_storage(root.path());
        let guard = crate::import::trust::TrustedImportOrigins::default();
        let mut assets = asset_fetcher(
            &db,
            &storage,
            root.path(),
            &guard,
            crate::import::release_assets::AssetApi::GitHub,
            "https://api.github.com",
        );
        let published = |tag: &str, at: &str| GitHubRelease {
            published_at: Some(at.to_string()),
            ..github_release(tag)
        };

        import_github_releases(
            &db,
            1,
            Importer::for_operator(2),
            &SourceOrigin::github_com(),
            &[
                GitHubRelease {
                    draft: true,
                    created_at: "2024-05-01T08:00:00Z".to_string(),
                    ..github_release("v4-draft")
                },
                published("v3", "2024-03-01T10:00:00+02:00"),
                published("v2", "2024-02-01T10:00:00Z"),
                published("v1.1", "2024-01-01T10:00:00Z"),
                published("v1", "2024-01-01T10:00:00Z"),
            ],
            &mut assets,
            &mut stats,
        )
        .await
        .unwrap();

        assert!(
            stats.releases_failed.is_empty(),
            "{:?}",
            stats.releases_failed
        );
        assert_eq!(
            listed(&db).await,
            [
                ("v4-draft", "2024-05-01T08:00:00+00:00"),
                ("v3", "2024-03-01T08:00:00+00:00"),
                ("v2", "2024-02-01T10:00:00+00:00"),
                ("v1.1", "2024-01-01T10:00:00+00:00"),
                ("v1", "2024-01-01T10:00:00+00:00"),
            ]
            .map(|(tag, at)| (tag.to_string(), at.to_string()))
        );
    }

    /// A release whose date does not parse is named, not created at a date
    /// made up by the import; the others still arrive.
    #[tokio::test]
    async fn a_release_with_an_unreadable_date_is_named() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let root = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::instance_blob_storage(root.path());
        let guard = crate::import::trust::TrustedImportOrigins::default();
        let mut assets = asset_fetcher(
            &db,
            &storage,
            root.path(),
            &guard,
            crate::import::release_assets::AssetApi::GitLab,
            "https://gitlab.com/api/v4",
        );

        let count = import_gitlab_releases(
            &db,
            1,
            Importer::for_operator(2),
            &SourceOrigin::gitlab_com(),
            &[
                GitLabRelease {
                    released_at: Some("yesterday".to_string()),
                    ..gitlab_release("v2")
                },
                gitlab_release("v1"),
            ],
            &mut assets,
            &mut stats,
        )
        .await
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(
            listed(&db).await,
            [("v1".to_string(), "2024-01-01T00:00:00+00:00".to_string())]
        );
        let failed: Vec<(&str, &str)> = stats
            .releases_failed
            .iter()
            .map(|failure| (failure.tag_name.as_str(), failure.reason))
            .collect();
        assert_eq!(
            failed,
            [(
                "v2",
                "the source gave the release a date that is not a valid timestamp"
            )]
        );
    }

    /// card_aafa0452e8fd: a GitLab release's link to a file the source stores
    /// goes to the asset fetcher — refused here, as this server may not reach
    /// the address, and named under its tag — while a link anywhere else is
    /// kept as a link: in the release's notes and in the stats.
    #[tokio::test]
    async fn a_gitlab_releases_links_are_fetched_or_kept() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let root = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::instance_blob_storage(root.path());
        let guard = crate::import::trust::TrustedImportOrigins::default();
        let mut assets = asset_fetcher(
            &db,
            &storage,
            root.path(),
            &guard,
            crate::import::release_assets::AssetApi::GitLab,
            "http://127.0.0.1:9/api/v4",
        );
        let link =
            |id: i64, name: &str, url: &str| crate::import::gitlab_client::GitLabReleaseLink {
                id,
                name: name.to_string(),
                url: url.to_string(),
                link_type: "other".to_string(),
            };
        let mut release = GitLabRelease {
            description: Some("Notes.".to_string()),
            released_at: Some("2024-06-01T12:00:00Z".to_string()),
            ..gitlab_release("v5")
        };
        release.assets.links = vec![
            link(
                1,
                "Linux build",
                "http://127.0.0.1:9/octo/widgets/uploads/0123456789abcdef0123456789abcdef/widgets.tgz",
            ),
            link(2, "Docs [site]", "https://docs.example.com/widgets/v5"),
            link(3, "Pipeline", "http://127.0.0.1:9/octo/widgets/-/pipelines/7"),
        ];

        import_gitlab_releases(
            &db,
            1,
            Importer::for_operator(2),
            &SourceOrigin::gitlab_com(),
            &[release],
            &mut assets,
            &mut stats,
        )
        .await
        .unwrap();

        let failed: Vec<(&str, &str)> = stats
            .release_assets_failed
            .iter()
            .map(|failure| (failure.tag_name.as_str(), failure.filename.as_str()))
            .collect();
        assert_eq!(failed, [("v5", "widgets.tgz")]);
        let kept: Vec<(&str, &str, &str)> = stats
            .release_links_kept
            .iter()
            .map(|kept| {
                (
                    kept.tag_name.as_str(),
                    kept.name.as_str(),
                    kept.url.as_str(),
                )
            })
            .collect();
        assert_eq!(
            kept,
            [
                ("v5", "Docs [site]", "https://docs.example.com/widgets/v5"),
                (
                    "v5",
                    "Pipeline",
                    "http://127.0.0.1:9/octo/widgets/-/pipelines/7"
                ),
            ]
        );
        let saved = rg_db::ops::release_ops::find_by_repo_and_tag(&db, 1, "v5")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.body.as_deref(),
            Some(
                "Notes.\n\n**Links on GitLab:**\n\n\
                 - [Docs \\[site\\]](<https://docs.example.com/widgets/v5>)\n\
                 - [Pipeline](<http://127.0.0.1:9/octo/widgets/-/pipelines/7>)"
            )
        );
        assert_eq!(saved.created_at.to_rfc3339(), "2024-06-01T12:00:00+00:00");
        assert!(serde_json::to_value(&stats).unwrap()["release_links_kept"].is_array());
    }

    #[tokio::test]
    async fn gitlab_releases_belong_to_importer_and_name_failed_tags() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let root = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::instance_blob_storage(root.path());
        let guard = crate::import::trust::TrustedImportOrigins::default();
        let mut assets = asset_fetcher(
            &db,
            &storage,
            root.path(),
            &guard,
            crate::import::release_assets::AssetApi::GitLab,
            "https://gitlab.com/api/v4",
        );
        let count = import_gitlab_releases(
            &db,
            1,
            Importer::for_operator(2),
            &SourceOrigin::gitlab_com(),
            &[gitlab_release("v2"), gitlab_release("v2")],
            &mut assets,
            &mut stats,
        )
        .await
        .unwrap();

        assert_eq!(count, 1);
        let saved = rg_db::ops::release_ops::find_by_repo_and_tag(&db, 1, "v2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.author_id, Some(2));
        assert_eq!(stats.releases_failed.len(), 1);
        assert_eq!(stats.releases_failed[0].tag_name, "v2");
        assert_eq!(
            stats.releases_failed[0].reason,
            "a release with this tag already exists"
        );
        assert!(stats.completion_stage().contains("1 release(s)"));
    }

    fn lfs_failure(index: usize, path_len: usize) -> crate::lfs::fetch::LfsFetchFailure {
        crate::lfs::fetch::LfsFetchFailure {
            oid: format!("{index:064x}"),
            path: format!("{index}/{}", "d".repeat(path_len)),
            reason: "the source did not offer this object".to_string(),
        }
    }

    #[test]
    fn stored_stats_without_long_lists_are_the_stats_as_they_are() {
        let mut stats = ImportStats {
            repo_cloned: true,
            lfs_objects_imported: 3,
            ..Default::default()
        };
        stats.lfs_objects_failed.push(lfs_failure(1, 10));

        let stored: serde_json::Value = serde_json::from_str(&stats.stored_json()).unwrap();
        assert_eq!(stored, serde_json::to_value(&stats).unwrap());
    }

    /// A thousand missing LFS objects under long paths, plus a list of another
    /// kind: the stored stats fit the column, stay JSON, keep entries of both
    /// lists and count what they left out.
    #[test]
    fn stored_stats_fit_the_column_and_count_what_they_leave_out() {
        let stats = ImportStats {
            lfs_objects_failed: (0..1000).map(|index| lfs_failure(index, 900)).collect(),
            comments_failed: (0..400)
                .map(|index| ImportedObjectFailure {
                    source: format!("issue #{index} comment {index}"),
                    reason: "comment creation failed",
                })
                .collect(),
            ..Default::default()
        };

        let stored = stats.stored_json();
        assert!(
            stored.len() <= MAX_STORED_STATS_BYTES,
            "{} bytes",
            stored.len()
        );
        let value: serde_json::Value = serde_json::from_str(&stored).unwrap();
        let lfs = value["lfs_objects_failed"].as_array().unwrap();
        let comments = value["comments_failed"].as_array().unwrap();
        assert!(!lfs.is_empty() && !comments.is_empty(), "{value}");
        assert_eq!(
            lfs.len() as u64 + value["lfs_objects_failed_omitted"].as_u64().unwrap(),
            1000
        );
        assert_eq!(
            comments.len() as u64 + value["comments_failed_omitted"].as_u64().unwrap(),
            400
        );
        assert!(value.get("labels_failed_omitted").is_none());
        // The kept entries are the first ones, and a long path is cut.
        assert_eq!(lfs[0]["oid"], format!("{:064x}", 0));
        let path = lfs[0]["path"].as_str().unwrap();
        assert!(path.ends_with('…'));
        assert_eq!(path.chars().count(), MAX_STORED_FAILURE_FIELD_CHARS + 1);
        // The stage line still counts every failure.
        assert!(stats.completion_stage().contains("1000 LFS object(s)"));
    }
}

impl ImportStats {
    /// The `stage` a finished import leaves on its task — the line the import
    /// page shows. The detail lives in `stats`; this line only has to make
    /// sure nobody reads an import with missing content as a clean one.
    pub fn completion_stage(&self) -> String {
        let mut missing = Vec::new();
        if !self.lfs_objects_failed.is_empty() {
            missing.push(format!(
                "{} LFS object(s) could not be fetched from the source",
                self.lfs_objects_failed.len()
            ));
        }
        if self.pull_request_heads_failed.is_some() {
            missing.push(
                "the commits of pull requests whose branch is gone could not be fetched"
                    .to_string(),
            );
        }
        if !self.prs_without_head.is_empty() {
            missing.push(format!(
                "{} open pull request(s) are closed here, because their commits did not come \
                 over",
                self.prs_without_head.len()
            ));
        }
        if !self.shortened.is_empty() {
            missing.push(format!(
                "{} name(s) or description(s) longer than 255 characters were shortened",
                self.shortened.len()
            ));
        }
        if !self.due_dates_left_out.is_empty() {
            missing.push(format!(
                "{} due date(s) outside the years 1000 to 9999 were left out",
                self.due_dates_left_out.len()
            ));
        }
        let not_imported: Vec<String> = [
            (self.labels_failed.len(), "label"),
            (self.milestones_failed.len(), "milestone"),
            (self.issues_failed.len(), "issue"),
            (self.prs_failed.len(), "pull request"),
            (self.comments_failed.len(), "comment"),
            (self.pr_reviews_failed.len(), "review"),
            (self.releases_failed.len(), "release"),
            (self.release_assets_failed.len(), "release asset"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, object)| format!("{count} {object}(s)"))
        .collect();
        if !not_imported.is_empty() {
            missing.push(format!("{} could not be imported", not_imported.join(", ")));
        }
        if missing.is_empty() {
            return "Import completed".to_string();
        }
        format!(
            "Import completed, but {}; the task's stats name each one",
            missing.join(" and ")
        )
    }

    /// The JSON written to `import_tasks.stats`, never longer than
    /// [`MAX_STORED_STATS_BYTES`].
    ///
    /// The failure lists are as long as the source makes them — a history
    /// with a few hundred missing LFS objects under long paths is enough —
    /// and the column is `TEXT`, 65 535 bytes on MySQL. Writing them whole
    /// failed the `UPDATE`, so a finished import stayed `running` until the
    /// stale sweep marked it failed. The lists are shortened here instead,
    /// entry by entry and taking from each list in turn, and every list that
    /// lost entries gets a `<list>_omitted` count next to it. Cutting the JSON
    /// by bytes would leave the import page a document it cannot parse. The
    /// counts in [`Self::completion_stage`] are computed from the full lists.
    pub fn stored_json(&self) -> String {
        let mut value = match serde_json::to_value(self) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(error = %error, "import stats could not be serialized");
                return String::new();
            }
        };
        let Some(object) = value.as_object_mut() else {
            return String::new();
        };
        let mut lists: Vec<(&str, Vec<serde_json::Value>)> = STORED_FAILURE_LISTS
            .iter()
            .map(|key| {
                let entries = match object.remove(*key) {
                    Some(serde_json::Value::Array(entries)) => entries,
                    _ => Vec::new(),
                };
                (*key, entries.into_iter().map(shorten_strings).collect())
            })
            .collect();
        // Measure the document with every list empty and every omitted count
        // at its largest, so that what is added below can only fit.
        for (key, entries) in &lists {
            object.insert((*key).to_string(), serde_json::Value::Array(Vec::new()));
            object.insert(format!("{key}_omitted"), entries.len().into());
        }
        let mut used = serde_json::to_string(&value).map_or(0, |json| json.len());
        let mut kept: Vec<Vec<serde_json::Value>> = vec![Vec::new(); lists.len()];
        let mut open = vec![true; lists.len()];
        for index in 0.. {
            let mut took_any = false;
            for (list, (_, entries)) in lists.iter_mut().enumerate() {
                if !open[list] {
                    continue;
                }
                let Some(entry) = entries.get_mut(index) else {
                    open[list] = false;
                    continue;
                };
                // One byte for the comma or the bracket the entry adds.
                let size = serde_json::to_string(entry).map_or(usize::MAX, |json| json.len() + 1);
                if used.saturating_add(size) > MAX_STORED_STATS_BYTES {
                    open[list] = false;
                    continue;
                }
                used += size;
                kept[list].push(std::mem::take(entry));
                took_any = true;
            }
            if !took_any {
                break;
            }
        }
        let Some(object) = value.as_object_mut() else {
            return String::new();
        };
        for ((key, entries), kept) in lists.into_iter().zip(kept) {
            let omitted = entries.len() - kept.len();
            object.insert(key.to_string(), serde_json::Value::Array(kept));
            if omitted == 0 {
                object.remove(&format!("{key}_omitted"));
            } else {
                object.insert(format!("{key}_omitted"), omitted.into());
            }
        }
        serde_json::to_string(&value).unwrap_or_default()
    }
}

/// Room `import_tasks.stats` gives [`ImportStats::stored_json`]: under the
/// 65 535 bytes of a MySQL `TEXT`, with margin for the rest of the row.
pub const MAX_STORED_STATS_BYTES: usize = 48 * 1024;

/// Characters a single text field of a stored failure keeps — a path or a
/// source name longer than this would otherwise crowd out the entries after
/// it.
const MAX_STORED_FAILURE_FIELD_CHARS: usize = 512;

/// The [`ImportStats`] fields whose length the source decides.
const STORED_FAILURE_LISTS: [&str; 13] = [
    "labels_failed",
    "milestones_failed",
    "issues_failed",
    "prs_failed",
    "prs_without_head",
    "comments_failed",
    "pr_reviews_failed",
    "releases_failed",
    "release_assets_failed",
    "lfs_objects_failed",
    "release_links_kept",
    "shortened",
    "due_dates_left_out",
];

/// `value` with every string longer than [`MAX_STORED_FAILURE_FIELD_CHARS`]
/// cut on a character boundary and marked with `…`.
fn shorten_strings(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(text)
            if text.chars().count() > MAX_STORED_FAILURE_FIELD_CHARS =>
        {
            let mut short: String = text.chars().take(MAX_STORED_FAILURE_FIELD_CHARS).collect();
            short.push('…');
            serde_json::Value::String(short)
        }
        serde_json::Value::Object(fields) => serde_json::Value::Object(
            fields
                .into_iter()
                .map(|(key, field)| (key, shorten_strings(field)))
                .collect(),
        ),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(shorten_strings).collect())
        }
        other => other,
    }
}

/// Live import workers owned by one server instance.
///
/// The database row describes progress, but it cannot cancel the future that
/// owns the work. Keeping the cancellation edge in application state lets the
/// DELETE route stop that future and wait until it can no longer publish repo
/// bytes or metadata before deleting the row the worker reports through.
#[derive(Clone, Default)]
pub struct ImportWorkerRegistry {
    workers: Arc<Mutex<HashMap<i64, WorkerControl>>>,
    /// Cancelled for good once the server stops.
    stopped: CancellationToken,
}

#[derive(Clone)]
struct WorkerControl {
    cancellation: CancellationToken,
    finished: CancellationToken,
}

struct WorkerGuard {
    registry: ImportWorkerRegistry,
    task_id: i64,
    finished: CancellationToken,
    /// Says to every server that the import is being worked on, until it is over.
    at_work: Option<OperationLock>,
}

impl WorkerGuard {
    fn new(
        registry: &ImportWorkerRegistry,
        task_id: i64,
        finished: CancellationToken,
        at_work: OperationLock,
    ) -> Self {
        Self {
            registry: registry.clone(),
            task_id,
            finished,
            at_work: Some(at_work),
        }
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        // First: whoever waited for the end finds the lock free.
        drop(self.at_work.take());

        // Unlike a one-shot notification, a cancelled token remembers the
        // signal, so DELETE cannot miss a worker that finished just before it
        // began waiting.
        self.finished.cancel();

        // A panic in the worker must still release a DELETE waiting on it.
        // Recovering the map after poison is safe here: this drop path removes
        // one entry and never relies on an invariant guarded by the mutex.
        let mut workers = self
            .registry
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        workers.remove(&self.task_id);
    }
}

impl ImportWorkerRegistry {
    fn spawn<F>(&self, task_id: i64, at_work: OperationLock, worker: F) -> Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let cancellation = CancellationToken::new();
        let finished = CancellationToken::new();
        let control = WorkerControl {
            cancellation: cancellation.clone(),
            finished: finished.clone(),
        };

        {
            let mut workers = self
                .workers
                .lock()
                .map_err(|_| anyhow::anyhow!("import worker registry lock poisoned"))?;
            if self.stopped.is_cancelled() {
                return Err(crate::blocking::stopping());
            }
            if workers.contains_key(&task_id) {
                anyhow::bail!("import worker already registered: {task_id}");
            }
            workers.insert(task_id, control);
        }

        let guard = Arc::new(WorkerGuard::new(self, task_id, finished, at_work));
        // A change git is making to the repository outlives the worker, and
        // keeps the guard until it is made.
        tokio::spawn(crate::blocking::witnessed(guard, async move {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    tracing::info!(task_id, "import worker canceled");
                }
                _ = worker => {}
            }
        }));

        Ok(())
    }

    /// Cancel a live worker, if this process owns one, and wait for it to stop.
    ///
    /// `Ok(false)` means the worker already finished (or belonged to a previous
    /// process and was declared over since). In either case nothing in
    /// this process, a change already handed to a blocking thread included,
    /// writes to the repository after this method returns.
    pub async fn cancel_and_wait(&self, task_id: i64) -> Result<bool> {
        let control = self
            .workers
            .lock()
            .map_err(|_| anyhow::anyhow!("import worker registry lock poisoned"))?
            .get(&task_id)
            .cloned();
        let Some(control) = control else {
            return Ok(false);
        };

        control.cancellation.cancel();
        control.finished.cancelled().await;
        Ok(true)
    }

    /// Cancel every import for the server to stop, and wait until the last of
    /// them is over, its git included. No other one begins from here on.
    ///
    /// Their rows stay in progress. Nobody holds the locks of these imports any
    /// more, so the next start declares them interrupted
    /// ([`crate::import::abandoned`]).
    pub async fn stop(&self) {
        let running: Vec<_> = {
            // As in `WorkerGuard`: poison breaks no invariant of this map.
            let workers = self
                .workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.stopped.cancel();
            workers.values().cloned().collect()
        };
        for control in &running {
            control.cancellation.cancel();
        }
        for control in &running {
            control.finished.cancelled().await;
        }
    }
}

/// Who may see a repository the import has to create.
///
/// Private unless the person asked otherwise: the importer cannot always tell
/// whether the source is private — a plain git remote does not say — and
/// content published by mistake cannot be taken back, while a private
/// repository is one setting away from public. A target that already exists
/// keeps the visibility its owner gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NewTargetVisibility {
    #[default]
    Private,
    Public,
}

/// Run a full import pipeline and update the import task as it progresses.
///
/// `importer` is the account `task` names, with what it was admitted by.
///
/// `auth_token` is the source platform's credential as the user supplied it.
/// It is a parameter rather than a column of `task` on purpose — see the module
/// note. `new_target_visibility` reaches the worker the same way: it is read
/// once, when the repository is created.
#[allow(clippy::too_many_arguments)]
pub async fn run_import(
    db: &DatabaseConnection,
    task: &ImportTask,
    importer: Importer,
    repo_root: &Path,
    auth_token: Option<&str>,
    new_target_visibility: NewTargetVisibility,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    transport_policy: &crate::import::trust::ImportTransportPolicy,
    storage_limits: crate::storage_quota::StorageLimits,
) -> Result<ImportStats> {
    let mut stats = ImportStats::default();

    // Defense at the final shared boundary: no API client or git subprocess may
    // receive content or a credential until transport confidentiality has been
    // decided.
    // Admission checks repeat this for fast feedback, but detached workers and
    // future direct callers must remain fail-closed on their own.
    transport_policy.require_confidential_credentials(&task.source_url, auth_token)?;

    // Keep worker admission DNS-free. API destinations resolve inside their
    // reqwest connector, while every repository/wiki clone resolves and binds
    // its own URL immediately before the git subprocess. An early lookup here
    // would only recreate the check/use gap while metadata import runs.
    trusted_origins.check_url_static(&task.source_url)?;

    let auth_token = auth_token.unwrap_or("");
    importer_stands(db, importer, task.repo_id).await?;

    match task.platform.as_str() {
        "github" => {
            run_github_import(
                db,
                task,
                importer,
                repo_root,
                auth_token,
                new_target_visibility,
                &mut stats,
                trusted_origins,
                storage_limits,
                ApiDialect::GitHub,
            )
            .await?
        }
        // Gitea and Forgejo answer GitHub's calls in GitHub's shapes under
        // `/api/v1`, so they take the same steps (card_64ae115d5bd6).
        "gitea" => {
            run_github_import(
                db,
                task,
                importer,
                repo_root,
                auth_token,
                new_target_visibility,
                &mut stats,
                trusted_origins,
                storage_limits,
                ApiDialect::Gitea,
            )
            .await?
        }
        "gitlab" => {
            run_gitlab_import(
                db,
                task,
                importer,
                repo_root,
                auth_token,
                new_target_visibility,
                &mut stats,
                trusted_origins,
                storage_limits,
            )
            .await?
        }
        "git" => {
            run_git_import(
                db,
                task,
                importer,
                repo_root,
                auth_token,
                new_target_visibility,
                &mut stats,
                trusted_origins,
                storage_limits,
            )
            .await?
        }
        other => anyhow::bail!("unsupported platform: {other}"),
    }

    // A receipt that cannot be built costs the receipt, not an import that
    // has already written everything it could.
    let receipt = async {
        // The import has the repository to itself no more: it may have another name.
        let repo_id = stats
            .inventory
            .repo_id
            .context("nothing was imported into")?;
        let held = crate::repo::reading::hold_directory_of(db, repo_root, repo_id).await?;
        let receipt = crate::import::receipt::build(db, held.path(), &task.platform, &stats).await;
        if !crate::repo::reading::is_still_its_own(db, repo_root, &held, repo_id).await? {
            return Err(crate::repo::reading::is_moving());
        }
        receipt
    };
    match receipt.await {
        Ok(receipt) => stats.receipt = Some(receipt),
        Err(error) => tracing::warn!(
            task_id = task.id,
            error = %format!("{error:#}"),
            "the import finished but its receipt could not be built"
        ),
    }

    Ok(stats)
}

// ═══════════════════════════════════════════════════════════════════════
// Generic Git / Gitea import
// ═══════════════════════════════════════════════════════════════════════

/// The clone step of an import pass, shared by every platform runner.
///
/// Shared rather than repeated so the lifecycle recheck below cannot be added
/// to one runner and forgotten on the other two: the three had carried three
/// copies of this block, and a guard that has to be remembered three times is
/// a guard that will be added twice.
///
/// The recheck sits as close to the subprocess as the code allows.
/// [`resolve_or_create_target_repo`] runs once, at the top of the pass, and
/// `clone_repo` then decides what to do from what is on disk alone: a
/// repository deleted in between has had `<owner>/<name>.git` retired, so the
/// missing directory reads as "nothing here yet" and the whole upstream is
/// written back under the canonical name (card_a3ce6a2363a7). The deletion
/// quiescence gate refuses while an import is in a running status; this closes
/// the window *between* that query and this `git`, which no single query can.
#[allow(clippy::too_many_arguments)]
async fn clone_into_target(
    db: &DatabaseConnection,
    task: &ImportTask,
    patience: &Patience,
    repo_id: i64,
    clone_url: &str,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    repo_root: &Path,
    token: &str,
    progress_when_done: i32,
    stats: &mut ImportStats,
    storage_limits: crate::storage_quota::StorageLimits,
) -> Result<()> {
    let outcome = clone_into_target_with_destination(
        db,
        task,
        patience.importer(),
        repo_id,
        trusted_origins.git_destination(clone_url),
        repo_root,
        token,
        progress_when_done,
        stats,
    )
    .await?;

    let repo_path = repo_root.join(format!("{}/{}.git", task.target_owner, task.target_name));
    // A clone that was skipped left the target's own history in place. What its
    // LFS objects lack is the source's to give if that is where git cloned it
    // from: an import before this one did not get them (card_5f2b3cbff5f9).
    // Anybody else is not told what the repository lacks.
    let cloned = outcome == CloneOutcome::Cloned;
    let of_source = cloned || {
        let (repo_path, clone_url) = (repo_path.clone(), clone_url.to_owned());
        crate::blocking::run_blocking_git("import source of the repository", move || {
            was_cloned_from(&repo_path, &clone_url)
        })
        .await
        .context("failed to read where the repository was cloned from")?
    };
    if of_source {
        // A clone is this import's alone, so all of it is what the git half of
        // the pass wrote: the LFS objects get what that left of the same budget
        // (card_798531f99932).
        let (pointers, git_written) =
            crate::blocking::run_blocking_git("import LFS pointer scan", move || {
                let pointers = crate::lfs::pointer::objects_in_history(&repo_path)?;
                let written = match cloned {
                    true => crate::clone_budget::CloneBudget::measure(&repo_path),
                    false => 0,
                };
                Ok((pointers, written))
            })
            .await
            .context("failed to read the LFS pointers of the imported repository")?;
        fetch_lfs_objects(
            db,
            task,
            patience,
            repo_id,
            clone_url,
            trusted_origins,
            repo_root,
            token,
            progress_when_done,
            stats,
            storage_limits,
            (pointers, git_written),
        )
        .await?;
    }
    Ok(())
}

/// Whether `git clone` made the repository at `repo_path` from `clone_url`, as
/// it noted there itself.
fn was_cloned_from(repo_path: &Path, clone_url: &str) -> Result<bool> {
    let git = global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let noted = git.run(
        &["config", "--local", "--get", "remote.origin.url"],
        Some(repo_path),
    )?;
    // What git answers when there is no such note.
    if noted.status.code() == Some(1) {
        return Ok(false);
    }
    noted.ensure_success()?;
    Ok(source_address(&noted.stdout_str()) == source_address(clone_url))
}

/// `url` as every spelling of it comes out: without a login, a default port, a
/// `.git` at the end, or capitals in the name of the host.
fn source_address(url: &str) -> String {
    let url = url.trim();
    let mut address = url.to_owned();
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        if parsed.set_username("").is_ok() && parsed.set_password(None).is_ok() {
            address = parsed.to_string();
        }
    }
    let address = address.trim_end_matches('/');
    address.strip_suffix(".git").unwrap_or(address).to_owned()
}

#[cfg(test)]
mod cloned_from_tests {
    use super::was_cloned_from;

    /// One source has several spellings, and a note that cannot be read is no
    /// note of another source (card_5f2b3cbff5f9, review W16I-N6).
    #[test]
    fn a_source_is_known_again_by_its_address_and_not_by_its_spelling() {
        let directory = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            let output = gateway.run(args, Some(directory.path())).unwrap();
            output.ensure_success().unwrap();
        };
        git(&["init", "-q", "--bare"]);
        let asked = "https://git.example/Team/widgets";
        assert!(!was_cloned_from(directory.path(), asked).unwrap());
        for (noted, same) in [
            ("https://git.example/Team/widgets", true),
            ("https://git.example/Team/widgets.git/", true),
            ("https://alice@git.example/Team/widgets.git", true),
            ("HTTPS://Git.Example:443/Team/widgets", true),
            ("http://git.example/Team/widgets", false),
            ("https://git.example:8443/Team/widgets", false),
            ("https://git.example/team/widgets", false),
            ("https://other.example/Team/widgets", false),
            ("/srv/git/widgets", false),
        ] {
            git(&["config", "remote.origin.url", noted]);
            let known = was_cloned_from(directory.path(), asked).unwrap();
            assert_eq!(known, same, "{noted}");
        }
        std::fs::write(directory.path().join("config"), "[remote \"origin\"\n").unwrap();
        was_cloned_from(directory.path(), asked).expect_err("the note cannot be read");
    }
}

/// Give the repository the LFS objects that the history this import brought
/// points at: `pointers`, paid for out of what `git_written` bytes left of the
/// import's budget.
///
/// `git clone --bare` brought the pointer files and none of the content: an
/// imported repository with LFS used to look complete while every tracked
/// file in it answered `404` to `git lfs pull`, and nothing said so
/// (card_bc7c8ddbf9b7). An object the source does not give is recorded in
/// `stats` by oid and path, and the rest of the import carries on — the
/// history, issues and pull requests are no less worth having for one missing
/// binary.
#[allow(clippy::too_many_arguments)]
async fn fetch_lfs_objects(
    db: &DatabaseConnection,
    task: &ImportTask,
    patience: &Patience,
    repo_id: i64,
    clone_url: &str,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    repo_root: &Path,
    token: &str,
    progress: i32,
    stats: &mut ImportStats,
    storage_limits: crate::storage_quota::StorageLimits,
    (pointers, git_written): (Vec<crate::lfs::pointer::PointerInHistory>, u64),
) -> Result<()> {
    if pointers.is_empty() {
        return Ok(());
    }

    let total = pointers.len();
    update_stage(
        db,
        task.id,
        "importing",
        progress,
        &format!("Fetching LFS objects (0/{total})"),
    )
    .await?;

    let storage = crate::blob_storage::instance_blob_storage(repo_root);
    let mut fetcher = crate::lfs::fetch::LfsFetcher::new(
        db,
        &storage,
        repo_root,
        crate::lfs::service::LfsRepository {
            id: repo_id,
            owner: &task.target_owner,
            name: &task.target_name,
        },
        clone_url,
        source_credentials(&task.platform, &task.source_url, token),
        trusted_origins,
        storage_limits,
    )?
    .with_pass_allowance(trusted_origins.clone_budget().remaining_after(git_written))
    .waiting(patience);
    let mut outcome = crate::lfs::fetch::LfsFetchOutcome::default();
    let mut done = 0;
    for chunk in pointers.chunks(crate::lfs::fetch::BATCH_SIZE) {
        importer_stands(db, patience.importer(), Some(repo_id)).await?;
        outcome.absorb(fetcher.fetch(chunk).await?);
        done += chunk.len();
        update_stage(
            db,
            task.id,
            "importing",
            progress,
            &format!("Fetching LFS objects ({done}/{total})"),
        )
        .await?;
    }

    stats.lfs_objects_imported += outcome.fetched;
    stats.lfs_objects_failed.extend(outcome.failed);
    let summary = match stats.lfs_objects_failed.len() {
        0 => format!("Fetched {} LFS objects", stats.lfs_objects_imported),
        missing => format!(
            "Fetched {} LFS objects; {missing} could not be fetched from the source",
            stats.lfs_objects_imported
        ),
    };
    update_stage(db, task.id, "importing", progress, &summary).await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn clone_into_target_for_test(
    db: &DatabaseConnection,
    task: &ImportTask,
    repo_id: i64,
    clone_url: &str,
    repo_root: &Path,
    token: &str,
    progress_when_done: i32,
    stats: &mut ImportStats,
) -> Result<()> {
    clone_into_target_with_destination(
        db,
        task,
        Importer::from(task.user_id),
        repo_id,
        std::future::ready(Ok(crate::net::GuardedGitRemote::unbound_for_test(
            clone_url,
        ))),
        repo_root,
        token,
        progress_when_done,
        stats,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn clone_into_target_with_destination(
    db: &DatabaseConnection,
    task: &ImportTask,
    importer: Importer,
    repo_id: i64,
    destination: impl Future<Output = Result<crate::net::GuardedGitRemote>>,
    repo_root: &Path,
    token: &str,
    progress_when_done: i32,
    stats: &mut ImportStats,
) -> Result<CloneOutcome> {
    update_stage(db, task.id, "cloning", 0, "Cloning repository...").await?;

    let Some(target_row) = rg_db::ops::repo_ops::find_by_id(db, repo_id)
        .await
        .context("failed to re-read the import target repository before cloning")?
    else {
        anyhow::bail!(
            "the target repository '{}/{}' was deleted while this import was running; nothing \
             was cloned",
            task.target_owner,
            task.target_name
        );
    };

    // Awaited only after the lifecycle recheck, then consumed by the very next
    // network-capable step. Metadata/API work cannot age this DNS decision.
    let destination = destination.await?;
    let ClonedRepository {
        outcome,
        pull_heads,
        source_refs,
    } = crate::storage_work::recorded(clone_repo_with_pull_heads(
        destination,
        repo_root,
        &task.target_owner,
        &task.target_name,
        source_credentials(&task.platform, &task.source_url, token),
        SourcePullHeads::for_task(task),
        importer_stands(db, importer, Some(repo_id)),
    ))
    .await?;
    stats.inventory.refs = source_refs;
    match pull_heads {
        Some(PullHeadsFetch::Fetched(count)) => stats.pull_request_heads_imported = count,
        Some(PullHeadsFetch::Failed(reason)) => stats.pull_request_heads_failed = Some(reason),
        None => {}
    }
    // The fact, not the intention. Set unconditionally, this reported the one
    // case where the clone deliberately does nothing exactly like a clone that
    // transferred the whole upstream — and the status response is all a user
    // has to tell an imported repository from an empty one.
    stats.repo_cloned = outcome == CloneOutcome::Cloned;

    // Only a clone that ran replaced `HEAD`. A skipped one left the target's own
    // history — and its own default branch — in place, and the column already
    // describes it.
    if outcome == CloneOutcome::Cloned {
        adopt_cloned_default_branch(
            db,
            repo_id,
            &repo_root.join(format!("{}/{}.git", task.target_owner, task.target_name)),
            &target_row.default_branch,
        )
        .await;
    }

    update_stage(
        db,
        task.id,
        "importing",
        progress_when_done,
        match outcome {
            CloneOutcome::Cloned => "Repository cloned",
            CloneOutcome::Skipped => "Target already holds a repository — clone skipped",
        },
    )
    .await?;

    Ok(outcome)
}

/// How many branch names the unborn-HEAD warning is willing to spell out. The
/// list is a diagnosis, not a listing — the same cap the read side puts on the
/// `409` it answers for this repository (`DESYNC_BRANCH_SAMPLE`).
const UNBORN_BRANCH_SAMPLE: usize = 10;

/// Make `repositories.default_branch` name the branch the freshly cloned
/// repository's `HEAD` actually points at.
///
/// `create_repo` writes that column from what the *request* asked for — `main`
/// unless told otherwise — and sets the bare repository's `HEAD` to match. An
/// import then replaces the repository wholesale, and `git clone --bare` brings
/// the upstream's `HEAD` with it. For an upstream on `master` (or `trunk`, or
/// `devel`) the two disagree from that moment on, and nothing else ever writes
/// the column: `resolve_client_ref` is handed `main`, finds neither
/// `refs/heads/main` nor `refs/tags/main`, and the repository page of a
/// repository holding the entire upstream history answers `404` — while
/// `classify_repo_emptiness` says `NotEmpty`, so not even the empty-repository view renders
/// (card_0e4d6e7fcdb2).
///
/// Deliberately not fatal. The bytes are in place and the import succeeded; a
/// `HEAD` that cannot be read afterwards leaves the column exactly as stale as
/// it was before this function existed, which is worth a warning naming the
/// repository, not an import reported as failed after it transferred everything.
///
/// An unborn clone is skipped rather than adopted. With no refs at all there is
/// no branch to describe, and the `HEAD` git wrote in that case can come from
/// *this host's* `init.defaultBranch` rather than from the upstream — adopting
/// it would replace a correct column with the server's local git config.
///
/// An unborn `HEAD` over branches that *do* exist is a different repository
/// altogether. `git clone --bare` copies a symbolic `HEAD` verbatim, so an
/// upstream whose own `HEAD` names a branch nobody created arrives here with a
/// full history behind an unresolvable `HEAD`. Adopting is still wrong — there
/// is no branch to adopt, only a guess between the ones that exist — but the
/// silence was: the column keeps the created-with name, and every read of the
/// repository afterwards answers `409` from `classify_repo_emptiness`
/// (card_9e11f76dddd1) with nothing in the import log to explain why.
async fn adopt_cloned_default_branch(
    db: &DatabaseConnection,
    repo_id: i64,
    repo_path: &Path,
    recorded_branch: &str,
) {
    let db = db.clone();
    let repo_path = repo_path.to_path_buf();
    let recorded_branch = recorded_branch.to_string();
    // Keep the lock and row publication alive if the import request disappears.
    // Settings changes and first-push adoption use this same cross-process lock.
    if let Err(error) = tokio::spawn(async move {
        let _lock = match crate::repo::service::lock_default_branch(&repo_path).await {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(repo_id, error = %format!("{error:#}"),
                    "could not lock imported repository default branch");
                return;
            }
        };
        adopt_cloned_default_branch_locked(&db, repo_id, &repo_path, &recorded_branch).await;
    })
    .await
    {
        tracing::warn!(repo_id, %error, "imported default branch adoption task failed");
    }
}

async fn adopt_cloned_default_branch_locked(
    db: &DatabaseConnection,
    repo_id: i64,
    repo_path: &Path,
    recorded_branch: &str,
) {
    let repo_path_for_read = repo_path.to_path_buf();
    let advertisement = match crate::blocking::run_blocking_git(
        "reading the cloned repository's HEAD and refs",
        move || rg_git::ref_advertisement::collect(&repo_path_for_read),
    )
    .await
    {
        Ok(advertisement) => advertisement,
        Err(error) => {
            tracing::warn!(
                repo_id,
                path = %repo_path.display(),
                error = %format!("{error:#}"),
                recorded_branch,
                "could not read HEAD of the imported repository — its default branch column still \
                 names the branch the repository was created with, which the upstream need not have"
            );
            return;
        }
    };

    if advertisement.head_oid.is_none() {
        let mut branches = advertisement
            .refs
            .iter()
            .filter_map(|(_, refname)| refname.strip_prefix("refs/heads/"))
            .collect::<Vec<_>>();
        // No branches either: the clone really does carry no history, which is
        // the one unborn state that leaves without a word.
        if branches.is_empty() {
            return;
        }
        branches.sort_unstable();
        let branch_count = branches.len();
        let overflow = branch_count.saturating_sub(UNBORN_BRANCH_SAMPLE);
        let mut sample = branches
            .into_iter()
            .take(UNBORN_BRANCH_SAMPLE)
            .collect::<Vec<_>>()
            .join(", ");
        if overflow > 0 {
            sample.push_str(&format!(" and {overflow} more"));
        }
        tracing::warn!(
            repo_id,
            path = %repo_path.display(),
            head_target = advertisement.head_target.as_deref().unwrap_or("HEAD"),
            branch_count,
            branches = %sample,
            recorded_branch,
            "the imported repository's HEAD names a branch the upstream never created — its \
             default branch column still names the branch the repository was created with, and \
             every read of the repository answers 409 until HEAD points at a branch that exists"
        );
        return;
    }

    let Some(branch) = advertisement
        .head_target
        .as_deref()
        .and_then(|target| target.strip_prefix("refs/heads/"))
    else {
        // Detached, or a symbolic HEAD pointing outside `refs/heads/`. Neither
        // is a branch name the column can carry.
        tracing::warn!(
            repo_id,
            path = %repo_path.display(),
            head_target = ?advertisement.head_target,
            "the imported repository's HEAD names no branch — leaving the default branch column"
        );
        return;
    };

    if branch == recorded_branch {
        return;
    }

    match rg_db::ops::repo_ops::set_default_branch(db, repo_id, branch).await {
        Ok(true) => tracing::info!(
            repo_id,
            from = recorded_branch,
            to = branch,
            "adopted the imported repository's default branch"
        ),
        // The repository was deleted while the clone ran. `clone_into_target`'s
        // own recheck reports that case; there is nothing to correct here.
        Ok(false) => {}
        Err(error) => tracing::warn!(
            repo_id,
            from = recorded_branch,
            to = branch,
            error = %format!("{error:#}"),
            "could not record the imported repository's default branch — its page will resolve a \
             branch the repository does not have"
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_git_import(
    db: &DatabaseConnection,
    task: &ImportTask,
    importer: Importer,
    repo_root: &Path,
    auth_token: &str,
    new_target_visibility: NewTargetVisibility,
    stats: &mut ImportStats,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    storage_limits: crate::storage_quota::StorageLimits,
) -> Result<()> {
    let (repo_id, importer) =
        target_of_import(db, task, importer, repo_root, new_target_visibility).await?;
    let patience = Patience::of_import(db, task.id, importer);
    link_to_target(db, task.id, repo_id).await?;
    stats.inventory.repo_id = Some(repo_id);

    let turn = take_turn(db, task, repo_root, repo_id).await?;

    if task.import_repo {
        let cloning = clone_into_target(
            db,
            task,
            &patience,
            repo_id,
            &task.source_url,
            trusted_origins,
            repo_root,
            auth_token,
            90,
            stats,
            storage_limits,
        );
        turn.scope(cloning).await?;
    }

    Ok(())
}

async fn load_milestone_map(db: &DatabaseConnection, repo_id: i64) -> Result<HashMap<String, i64>> {
    let existing = milestone_ops::list_by_repo(db, repo_id, None).await?;
    let mut map = HashMap::with_capacity(existing.len());
    for ms in existing {
        map.insert(ms.title.clone(), ms.id);
    }
    Ok(map)
}

async fn load_label_map(db: &DatabaseConnection, repo_id: i64) -> Result<HashMap<String, i64>> {
    let existing = label_ops::list_by_repo(db, repo_id).await?;
    Ok(existing
        .into_iter()
        .map(|label| (label.name, label.id))
        .collect())
}

/// The ids of the labels an issue carries. One the import has said it could not
/// create is left out; the issue comes without it.
fn resolve_imported_label_ids(
    label_map: Option<&HashMap<String, i64>>,
    names: &[String],
    stats: &ImportStats,
) -> Result<Vec<i64>> {
    // `import_labels = false` means exactly that: issue import must not smuggle
    // label metadata back in through a denormalized field.
    let Some(label_map) = label_map else {
        return Ok(Vec::new());
    };

    let mut seen = HashSet::new();
    names
        .iter()
        .filter(|name| seen.insert((*name).clone()))
        .filter_map(|name| {
            let failed = || {
                stats
                    .labels_failed
                    .iter()
                    .any(|failure| failure.source == *name)
            };
            match names::id_of(label_map, name, stats.inventory.listed_labels()) {
                Some(id) => Some(Ok(id)),
                None if failed() => None,
                None => Some(Err(anyhow::anyhow!(
                    "source object references label {name:?}, but that label was not imported"
                ))),
            }
        })
        .collect()
}

/// Whether `names` contains any label absent from both `label_map` and
/// `stats.labels_failed` (meaning the source's label catalog may have gained
/// it after Step 2, or the name does not exist in the catalog).
fn has_unknown_imported_label(
    label_map: &HashMap<String, i64>,
    names: &[String],
    stats: &ImportStats,
) -> bool {
    names.iter().any(|name| {
        names::id_of(label_map, name, stats.inventory.listed_labels()).is_none()
            && !stats
                .labels_failed
                .iter()
                .any(|failure| failure.source == *name)
    })
}

/// Re-read GitLab's label catalog at most once when an issue or merge request
/// references a label name absent from the initial Step 2 snapshot.
#[allow(clippy::too_many_arguments)]
async fn refresh_gitlab_labels_once(
    db: &DatabaseConnection,
    repo_id: i64,
    client: &GitLabClient,
    project_path: &str,
    importer: Importer,
    label_map: &mut HashMap<String, i64>,
    catalog_refreshed: &mut bool,
    stats: &mut ImportStats,
) -> Result<()> {
    if *catalog_refreshed {
        return Ok(());
    }
    *catalog_refreshed = true;
    let fresh_labels = client.list_labels(project_path).await?;
    importer_stands(db, importer, Some(repo_id)).await?;
    let listed = stats.inventory.labels.get_or_insert_default();
    let mut newly_listed: Vec<GitLabLabel> = Vec::new();
    for label in fresh_labels {
        if !listed.contains(&label.name) {
            listed.push(label.name.clone());
            newly_listed.push(label);
        }
    }
    if !newly_listed.is_empty() {
        let imported = import_gitlab_labels(db, repo_id, &newly_listed, stats).await?;
        stats.labels_imported += imported;
        *label_map = load_label_map(db, repo_id).await?;
    }
    Ok(())
}

const UNKNOWN_IMPORTED_LABEL: &str =
    "references a label that is absent from the source label catalog";

fn refuse_unknown_label_issue(iid: i64, error: &anyhow::Error, stats: &mut ImportStats) {
    tracing::warn!(
        issue_iid = iid,
        error = %format!("{error:#}"),
        "GitLab issue references a label absent from the source label catalog"
    );
    stats.issues_failed.push(ImportedObjectFailure {
        source: format!("issue #{iid}"),
        reason: UNKNOWN_IMPORTED_LABEL,
    });
    stats.inventory.refused_issues.push(iid);
}

fn refuse_unknown_label_mr(iid: i64, error: &anyhow::Error, stats: &mut ImportStats) {
    tracing::warn!(
        mr_iid = iid,
        error = %format!("{error:#}"),
        "GitLab merge request references a label absent from the source label catalog"
    );
    stats.prs_failed.push(ImportedObjectFailure {
        source: format!("merge request !{iid}"),
        reason: UNKNOWN_IMPORTED_LABEL,
    });
    stats.inventory.refused_pull_requests.push(iid);
}

/// The outcome of writing one imported issue or pull request.
///
/// A number the target already holds — an import into a repository that has
/// issues of its own, or of one imported before imports kept a record — is that
/// one object's failure, and so is a part of it the target refused: it is named
/// in `failed` and the import goes on without it, instead of writing it under
/// another number or without that part. Every other refusal stops the import.
fn named_if_refused<T>(
    written: Result<T>,
    source: String,
    object: ImportedObject,
    failed: &mut Vec<ImportedObjectFailure>,
) -> Result<Option<T>> {
    match written {
        Ok(row) => Ok(Some(row)),
        Err(error)
            if error.downcast_ref::<PartRefused>().is_some()
                || rg_db::is_unique_violation_anyhow(&error) =>
        {
            failed.push(ImportedObjectFailure::insert_failed(source, object, &error));
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Say that `source` was written with a shorter title than it has there.
fn note_shortened(stats: &mut ImportStats, source: String, how: Option<&'static str>) {
    if let Some(reason) = how {
        stats
            .shortened
            .push(ImportedObjectFailure { source, reason });
    }
}

/// The numbers one list of the source has named so far.
///
/// A list is read while its objects are written, which can take hours, and the
/// source goes on meanwhile. Where it lists the newest first, what is opened
/// there pushes the rest down, and the next page begins with what the last one
/// ended with.
#[derive(Default)]
struct Listed {
    numbers: HashSet<i64>,
    done: usize,
}

impl Listed {
    fn is_new(&mut self, number: i64) -> bool {
        self.numbers.insert(number)
    }

    /// How far the import is, `span` percent from `from` being this list, and
    /// how to say it. `at_most` is what the source says the list can have; on
    /// GitHub that counts pull requests as issues.
    fn progress(&self, from: i32, span: i32, at_most: Option<usize>) -> (i32, String) {
        match at_most.filter(|at_most| *at_most >= self.done.max(1)) {
            Some(at_most) => (
                from + (self.done as f64 / at_most as f64 * f64::from(span)) as i32,
                format!("{} of at most {at_most}", self.done),
            ),
            None => (from, self.done.to_string()),
        }
    }
}

/// Whether an earlier import brought the issue or pull request `number`, so
/// that nothing on it is asked of the source again: an import cut off by the
/// source's request quota would otherwise spend every next quota on what it
/// already has.
///
/// One that had to leave out what the source gave in a form nothing can store
/// is not asked for again either, but is not passed over in silence.
fn is_here_already(
    here: &Brought,
    number: i64,
    called: impl FnOnce() -> String,
    counted: &mut usize,
    parts_failed: &mut Vec<ImportedObjectFailure>,
) -> bool {
    let Some(record) = here.get(&number.to_string()) else {
        return false;
    };
    *counted += 1;
    if !record.complete {
        parts_failed.push(ImportedObjectFailure {
            source: called(),
            reason: "an earlier import brought it without the comments and reviews its source \
                     gave in a form that cannot be stored",
        });
    }
    true
}

/// Wait until this import is the only one writing to `repo_id`, and the
/// repository is not being moved or deleted, and make sure that it is still the
/// one at the address the import writes to.
///
/// Two imports side by side would each take the branch the other just made for
/// a pull request for somebody else's, or write one source's issue under a
/// number the other is about to use.
async fn take_turn(
    db: &DatabaseConnection,
    task: &ImportTask,
    repo_root: &Path,
    repo_id: i64,
) -> Result<OperationLock> {
    const ASK_AGAIN: std::time::Duration = std::time::Duration::from_millis(500);
    /// A waiting task says so again this often, so that it is not taken for one
    /// whose worker died.
    const SAY_SO_EVERY: u32 = 60;

    for asked in 0_u32.. {
        let subject = operation_lock::Subject::Repository(repo_id);
        match operation_lock::take(repo_root, subject).await {
            Err(error) if operation_lock::is_busy(&error) => {}
            Ok(turn) => {
                // Only now does it stay where it is: it may have moved since
                // the import found it, or since the import was asked for.
                let (owner, name) = (&task.target_owner, &task.target_name);
                let here = crate::repo::service::find_repo_by_owner_name(db, owner, name).await?;
                anyhow::ensure!(
                    here.is_some_and(|repo| repo.id == repo_id),
                    "the target repository '{owner}/{name}' was moved or deleted before this \
                     import could begin; nothing was imported"
                );
                return Ok(turn);
            }
            Err(error) => return Err(error),
        }
        if asked % SAY_SO_EVERY == 0 {
            update_stage(
                db,
                task.id,
                "importing",
                0,
                "Waiting for another import into this repository to finish...",
            )
            .await?;
        }
        tokio::time::sleep(ASK_AGAIN).await;
    }
    anyhow::bail!("the repository stayed busy")
}

// ═══════════════════════════════════════════════════════════════════════
// GitHub import
// ═══════════════════════════════════════════════════════════════════════

/// A feature a repository can have turned off at its source.
#[derive(Debug, Clone, Copy)]
enum SourceFeature {
    Issues,
    PullRequests,
    Releases,
    /// Shared by issues and pull requests, and gone when neither is there.
    LabelsAndMilestones,
}

/// The repository a GitHub, Gitea or Forgejo import reads.
struct GitHubSource<'a> {
    client: &'a GitHubClient,
    owner: &'a str,
    repo: &'a str,
}

impl GitHubSource<'_> {
    /// `listing`, a whole list or its next page, or nothing when it was refused
    /// because the repository has `feature` turned off: GitHub answers `410`
    /// then and Gitea `404`, which is also how they refuse a token. The
    /// repository itself says which one it was, and the receipt then names what
    /// was not listed.
    async fn listed<T: Default>(
        &self,
        feature: SourceFeature,
        listing: Result<T>,
        stats: &mut ImportStats,
    ) -> Result<T> {
        let refusal = match listing {
            Ok(listing) => return Ok(listing),
            Err(refusal) => refusal,
        };
        let Ok(repo) = self.client.get_repo(self.owner, self.repo).await else {
            return Err(refusal);
        };
        let off = |feature: Option<bool>| feature == Some(false);
        let (turned_off, notice) = match feature {
            SourceFeature::Issues => (off(repo.has_issues), Some("Issues")),
            SourceFeature::PullRequests => (off(repo.has_pull_requests), Some("Pull requests")),
            SourceFeature::Releases => (off(repo.has_releases), Some("Releases")),
            SourceFeature::LabelsAndMilestones => {
                (off(repo.has_issues) && off(repo.has_pull_requests), None)
            }
        };
        if !turned_off {
            return Err(refusal);
        }
        stats.inventory.turned_off.extend(notice);
        Ok(T::default())
    }
}

/// Import from GitHub, or — with [`ApiDialect::Gitea`] — from a Gitea or
/// Forgejo server, whose API is GitHub's under `/api/v1`.
#[allow(clippy::too_many_arguments)]
async fn run_github_import(
    db: &DatabaseConnection,
    task: &ImportTask,
    importer: Importer,
    repo_root: &Path,
    token: &str,
    new_target_visibility: NewTargetVisibility,
    stats: &mut ImportStats,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    storage_limits: crate::storage_quota::StorageLimits,
    dialect: ApiDialect,
) -> Result<()> {
    // Parse the repository identity and its API host together. Computing only
    // owner/repo here used to leave the client's optional base URL at `None`,
    // which sent a GHES token and every metadata request to api.github.com.
    let GitHubImportSource {
        owner: gh_owner,
        repo: gh_repo,
        api_base_url,
    } = match dialect {
        ApiDialect::GitHub => parse_github_url(&task.source_url)?,
        ApiDialect::Gitea => parse_gitea_url(&task.source_url)?,
    };
    let origin = match dialect {
        ApiDialect::GitHub => SourceOrigin::github(&api_base_url)?,
        ApiDialect::Gitea => SourceOrigin::gitea(&api_base_url)?,
    };
    let api_destination = trusted_origins.api_destination(&api_base_url)?;
    let client = match dialect {
        ApiDialect::GitHub => GitHubClient::new(token.to_string(), api_destination)?,
        ApiDialect::Gitea => GitHubClient::new_gitea(token.to_string(), api_destination)?,
    };
    let repo_path = repo_root.join(format!("{}/{}.git", task.target_owner, task.target_name));

    // Resolve (or create) the target repo in Plombir Git DB
    let (repo_id, importer) =
        target_of_import(db, task, importer, repo_root, new_target_visibility).await?;
    let patience = Patience::of_import(db, task.id, importer);
    let client = client.waiting(patience.clone());
    let source = GitHubSource {
        client: &client,
        owner: &gh_owner,
        repo: &gh_repo,
    };

    // Update task with repo_id
    link_to_target(db, task.id, repo_id).await?;
    stats.inventory.repo_id = Some(repo_id);

    let turn = take_turn(db, task, repo_root, repo_id).await?;

    // Step 1: Clone repository
    if task.import_repo {
        let cloning = clone_into_target(
            db,
            task,
            &patience,
            repo_id,
            &task.source_url,
            trusted_origins,
            repo_root,
            token,
            10,
            stats,
            storage_limits,
        );
        turn.scope(cloning).await?;
    }

    // Build milestone cache (existing in target repo + newly imported ones when enabled)
    let mut milestone_map = load_milestone_map(db, repo_id).await?;

    // Step 2: Labels

    if task.import_labels {
        update_stage(db, task.id, "importing", 15, "Importing labels...").await?;
        let labels = client.list_labels(&gh_owner, &gh_repo).await;
        let labels = source
            .listed(SourceFeature::LabelsAndMilestones, labels, stats)
            .await?;
        stats.inventory.labels = Some(labels.iter().map(|label| label.name.clone()).collect());
        importer_stands(db, importer, Some(repo_id)).await?;
        stats.labels_imported = import_github_labels(db, repo_id, &labels, stats).await?;
        update_stage(
            db,
            task.id,
            "importing",
            20,
            &format!("Imported {} labels", stats.labels_imported),
        )
        .await?;
    }

    let mut label_map = if task.import_labels {
        Some(load_label_map(db, repo_id).await?)
    } else {
        None
    };

    // Step 3: Milestones
    if task.import_milestones {
        update_stage(db, task.id, "importing", 25, "Importing milestones...").await?;
        let milestones = client.list_milestones(&gh_owner, &gh_repo).await;
        let milestones = source
            .listed(SourceFeature::LabelsAndMilestones, milestones, stats)
            .await?;
        stats.inventory.milestones = Some(
            milestones
                .iter()
                .map(|milestone| milestone.title.clone())
                .collect(),
        );
        importer_stands(db, importer, Some(repo_id)).await?;
        stats.milestones_imported =
            import_github_milestones(db, repo_id, &milestones, &mut milestone_map, stats).await?;
        update_stage(
            db,
            task.id,
            "importing",
            30,
            &format!("Imported {} milestones", stats.milestones_imported),
        )
        .await?;
    }

    // What earlier imports brought is recorded under the repository's id at the
    // source: its address can be given to another repository there.
    let origin = if task.import_issues || task.import_pull_requests || task.import_releases {
        origin.of_repository(client.get_repo(&gh_owner, &gh_repo).await?.id)
    } else {
        origin
    };

    // Step 4: Issues
    if task.import_issues {
        update_stage(db, task.id, "importing", 35, "Importing issues...").await?;
        let here = Brought::read(db, &origin.source(repo_id), ObjectKind::Issue).await?;
        let mut pages = client.list_issues(&gh_owner, &gh_repo);
        let mut listed = Listed::default();
        stats.inventory.issues = Some(Vec::new());
        loop {
            let page = pages.read_next().await;
            let page = source.listed(SourceFeature::Issues, page, stats).await?;
            let Some(mut page) = page else { break };
            // GitHub lists pull requests as issues too; they are read as what
            // they are.
            page.retain(|issue| issue.pull_request.is_none() && listed.is_new(issue.number));
            importer_stands(db, importer, Some(repo_id)).await?;
            if let Some(label_map) = &mut label_map {
                let carried = page.iter().flat_map(|issue| &issue.labels).collect();
                import_unlisted_labels(db, repo_id, carried, label_map, stats).await?;
            }
            let numbers = page.iter().map(|issue| issue.number);
            stats
                .inventory
                .issues
                .get_or_insert_default()
                .extend(numbers);

            for issue in &page {
                listed.done += 1;
                if is_here_already(
                    &here,
                    issue.number,
                    || format!("issue #{}", issue.number),
                    &mut stats.issues_already_here,
                    &mut stats.comments_failed,
                ) {
                    continue;
                }
                let comments = client
                    .list_issue_comments(&gh_owner, &gh_repo, issue.number)
                    .await?;
                *stats.inventory.comments.get_or_insert(0) += comments.len();
                importer_stands(db, importer, Some(repo_id)).await?;
                import_github_issue(
                    db,
                    repo_id,
                    &task.target_owner,
                    &task.target_name,
                    issue,
                    &comments,
                    task.user_id,
                    &origin,
                    &milestone_map,
                    label_map.as_ref(),
                    stats,
                )
                .await?;

                let (progress, count) = listed.progress(35, 20, pages.at_most());
                let stage = format!("Importing issues ({count})");
                update_stage(db, task.id, "importing", progress, &stage).await?;
            }
        }
    }

    // Step 5: Pull Requests
    if task.import_pull_requests {
        update_stage(db, task.id, "importing", 60, "Importing pull requests...").await?;
        let here = Brought::read(db, &origin.source(repo_id), ObjectKind::PullRequest).await?;
        let mut heads = Heads {
            db,
            repo_path: &repo_path,
            turn: &turn,
            source: origin.source(repo_id),
            kept: KeptHeads::after_clone(stats),
        };
        let mut pages = client.list_pull_requests(&gh_owner, &gh_repo);
        let mut listed = Listed::default();
        stats.inventory.pull_requests = Some(Vec::new());
        loop {
            let page = pages.read_next().await;
            let page = source
                .listed(SourceFeature::PullRequests, page, stats)
                .await?;
            let Some(mut page) = page else { break };
            page.retain(|pr| listed.is_new(pr.number));
            importer_stands(db, importer, Some(repo_id)).await?;
            if let Some(label_map) = &mut label_map {
                let carried = page.iter().flat_map(|pr| &pr.labels).collect();
                import_unlisted_labels(db, repo_id, carried, label_map, stats).await?;
            }
            let numbers = page.iter().map(|pr| pr.number);
            stats
                .inventory
                .pull_requests
                .get_or_insert_default()
                .extend(numbers);
            bring_new_pull_heads(
                task,
                &patience,
                task.source_url.as_str(),
                page.iter()
                    .filter(|pr| here.get(&pr.number.to_string()).is_none())
                    .map(SourceHead::from)
                    .collect(),
                &mut heads,
                trusted_origins,
                repo_root,
                token,
                stats,
                storage_limits,
            )
            .await?;

            for pr in &page {
                listed.done += 1;
                if is_here_already(
                    &here,
                    pr.number,
                    || format!("pull request #{}", pr.number),
                    &mut stats.prs_already_here,
                    &mut stats.comments_failed,
                ) {
                    continue;
                }
                let comments = client
                    .list_issue_comments(&gh_owner, &gh_repo, pr.number)
                    .await?;
                let reviews = client
                    .list_pr_reviews(&gh_owner, &gh_repo, pr.number)
                    .await?;
                let mut review_comments = client
                    .list_pr_review_comments(&gh_owner, &gh_repo, pr.number, &reviews)
                    .await?;
                *stats.inventory.comments.get_or_insert(0) += comments.len();
                // An unsubmitted draft is not a review yet, here or at the source.
                let submitted = |review: &&GitHubReview| {
                    !matches!(review.state.as_str(), "PENDING" | "REQUEST_REVIEW")
                };
                *stats.inventory.reviews.get_or_insert(0) +=
                    reviews.iter().filter(submitted).count();
                let drafts = reviews
                    .iter()
                    .filter(|review| review.state == "PENDING")
                    .map(|review| review.id)
                    .collect::<HashSet<_>>();
                *stats.inventory.review_comments.get_or_insert(0) += review_comments
                    .iter()
                    .filter(|comment| {
                        !comment
                            .pull_request_review_id
                            .is_some_and(|review| drafts.contains(&review))
                    })
                    .count();
                importer_stands(db, importer, Some(repo_id)).await?;
                // Last before the row: the head as it is here, not as the source
                // names it.
                let head = heads.place(SourceHead::from(pr)).await?;
                let pr = GitHubPR {
                    state: if head.lost {
                        "closed"
                    } else {
                        pr.state.as_str()
                    }
                    .to_string(),
                    closed_at: pr
                        .closed_at
                        .clone()
                        .or_else(|| head.lost.then(|| pr.updated_at.clone())),
                    head: GitHubRef {
                        ref_name: head.branch.clone(),
                        sha: head.sha.clone().unwrap_or_else(|| pr.head.sha.clone()),
                        ..pr.head.clone()
                    },
                    ..pr.clone()
                };
                // Held as the row is about to name them: from here on neither a push
                // nor a deleted branch takes them away.
                let commits = turn
                    .scope(ImportedCommits::hold(
                        &repo_path,
                        Some(&pr.head.sha),
                        pr.merge_base
                            .as_deref()
                            .filter(|sha| !sha.is_empty())
                            .or(Some(&pr.base.sha)),
                        pr.merge_commit_sha.as_deref(),
                        review_comments
                            .iter()
                            .flat_map(|comment| [&comment.commit_id, &comment.original_commit_id])
                            .flatten()
                            .cloned()
                            .collect(),
                    ))
                    .await;
                for comment in &mut review_comments {
                    comment.commit_id = commits.own(comment.commit_id.take());
                    comment.original_commit_id = commits.own(comment.original_commit_id.take());
                }
                let written = stats.prs_imported;
                import_github_pr_with_review_comments(
                    db,
                    repo_id,
                    &pr,
                    PullRequestThread {
                        comments: &comments,
                        reviews: &reviews,
                        review_comments: &review_comments,
                        dialect,
                    },
                    task.user_id,
                    &origin,
                    &milestone_map,
                    label_map.as_ref(),
                    stats,
                )
                .await?;
                turn.scope(commits.settle(db, repo_id, pr.number)).await;
                heads
                    .settle(head, stats.prs_imported > written, stats)
                    .await?;

                let (progress, count) = listed.progress(60, 15, pages.at_most());
                let stage = format!("Importing PRs ({count})");
                update_stage(db, task.id, "importing", progress, &stage).await?;
            }
        }
        turn.scope(keep_imported_commits(db, repo_root, repo_id))
            .await;
    }

    // Step 6: Releases
    if task.import_releases {
        update_stage(db, task.id, "importing", 80, "Importing releases...").await?;
        let releases = client.list_releases(&gh_owner, &gh_repo).await;
        let releases = source
            .listed(SourceFeature::Releases, releases, stats)
            .await?;
        stats.inventory.releases = Some(
            releases
                .iter()
                .map(|release| release.tag_name.clone())
                .collect(),
        );
        // The release files are paid for out of what the clone left of the
        // import's budget, as the LFS objects are.
        let git_written = crate::blocking::run_blocking_git("import release asset budget", {
            let repo_path = repo_path.clone();
            move || Ok(crate::clone_budget::CloneBudget::measure(&repo_path))
        })
        .await?;
        let storage = crate::blob_storage::instance_blob_storage(repo_root);
        let mut assets = crate::import::release_assets::ReleaseAssetFetcher::new(
            db,
            &storage,
            repo_root,
            crate::import::release_assets::AssetDestination {
                repo_id,
                owner: &task.target_owner,
                name: &task.target_name,
                importer_id: task.user_id,
            },
            crate::import::release_assets::AssetSource {
                dialect: dialect.into(),
                api_base_url: &api_base_url,
                owner: &gh_owner,
                repo: &gh_repo,
                token,
            },
            trusted_origins,
            storage_limits,
            trusted_origins.clone_budget().remaining_after(git_written),
        )?
        .waiting(client.patience());
        let imported = import_github_releases(
            db,
            repo_id,
            importer,
            &origin,
            &releases,
            &mut assets,
            stats,
        );
        stats.releases_imported = turn.scope(imported).await?;
        update_stage(
            db,
            task.id,
            "importing",
            90,
            &format!("Imported {} releases", stats.releases_imported),
        )
        .await?;
    }

    // Step 7: Wiki
    if task.import_wiki {
        update_stage(db, task.id, "importing", 92, "Importing wiki...").await?;
        let wiki = import_wiki_pages(
            db,
            repo_id,
            wiki_clone_url(&task.source_url),
            trusted_origins,
            wiki_staging_dir(repo_root, &task.target_owner, &task.target_name),
            source_credentials(&task.platform, &task.source_url, token),
            Some(importer),
        );
        stats.wiki_pages_imported = turn.scope(wiki).await?;
        update_stage(
            db,
            task.id,
            "importing",
            95,
            &format!("Imported {} wiki pages", stats.wiki_pages_imported),
        )
        .await?;
    }

    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════
// GitLab import
// ═══════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
async fn run_gitlab_import(
    db: &DatabaseConnection,
    task: &ImportTask,
    importer: Importer,
    repo_root: &Path,
    token: &str,
    new_target_visibility: NewTargetVisibility,
    stats: &mut ImportStats,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    storage_limits: crate::storage_quota::StorageLimits,
) -> Result<()> {
    // Parse the project identity and its API host together. Computing only the
    // path here used to leave the client's optional base URL at `None`, which
    // sent a self-hosted token and every metadata request to gitlab.com.
    let GitLabImportSource {
        project_path,
        api_base_url,
    } = parse_gitlab_url(&task.source_url)?;
    let origin = SourceOrigin::gitlab(&api_base_url)?;
    let api_destination = trusted_origins.api_destination(&api_base_url)?;
    let client = GitLabClient::new(token.to_string(), api_destination)?;
    let repo_path = repo_root.join(format!("{}/{}.git", task.target_owner, task.target_name));

    // Resolve (or create) the target repo in Plombir Git DB
    let (repo_id, importer) =
        target_of_import(db, task, importer, repo_root, new_target_visibility).await?;
    let patience = Patience::of_import(db, task.id, importer);
    let client = client.waiting(patience.clone());

    link_to_target(db, task.id, repo_id).await?;
    stats.inventory.repo_id = Some(repo_id);

    let turn = take_turn(db, task, repo_root, repo_id).await?;

    // Step 1: Clone repository
    let mut clone_url = None;
    if task.import_repo {
        // The API round-trip below belongs to the cloning stage: without this
        // the task would sit in `pending` for its duration, which is a status
        // the UI renders as "not started yet".
        update_stage(db, task.id, "cloning", 0, "Resolving source project...").await?;
        let project = client.get_project(&project_path).await?;
        // The clone URL comes from the GitLab API response and receives the
        // user's credential. It must remain on the source's exact origin; a
        // second allowlisted origin is not authority to move this PAT there.
        crate::import::trust::require_same_origin(&task.source_url, &project.http_url_to_repo)?;
        let clone_url = clone_url.insert(project.http_url_to_repo);
        let cloning = clone_into_target(
            db,
            task,
            &patience,
            repo_id,
            clone_url,
            trusted_origins,
            repo_root,
            token,
            10,
            stats,
            storage_limits,
        );
        turn.scope(cloning).await?;
    }

    // Build milestone cache (existing in target repo + newly imported ones when enabled)
    let mut milestone_map = load_milestone_map(db, repo_id).await?;

    // Step 2: Labels

    if task.import_labels {
        update_stage(db, task.id, "importing", 15, "Importing labels...").await?;
        let labels = client.list_labels(&project_path).await?;
        stats.inventory.labels = Some(labels.iter().map(|label| label.name.clone()).collect());
        importer_stands(db, importer, Some(repo_id)).await?;
        stats.labels_imported = import_gitlab_labels(db, repo_id, &labels, stats).await?;
        update_stage(
            db,
            task.id,
            "importing",
            20,
            &format!("Imported {} labels", stats.labels_imported),
        )
        .await?;
    }

    let mut label_map = if task.import_labels {
        Some(load_label_map(db, repo_id).await?)
    } else {
        None
    };

    // Step 3: Milestones
    if task.import_milestones {
        update_stage(db, task.id, "importing", 25, "Importing milestones...").await?;
        let milestones = client.list_milestones(&project_path).await?;
        stats.inventory.milestones = Some(
            milestones
                .iter()
                .map(|milestone| milestone.title.clone())
                .collect(),
        );
        importer_stands(db, importer, Some(repo_id)).await?;
        stats.milestones_imported =
            import_gitlab_milestones(db, repo_id, &milestones, &mut milestone_map, stats).await?;
        update_stage(
            db,
            task.id,
            "importing",
            30,
            &format!("Imported {} milestones", stats.milestones_imported),
        )
        .await?;
    }

    // What earlier imports brought is recorded under the repository's id at the
    // source: its address can be given to another repository there.
    let origin = if task.import_issues || task.import_pull_requests || task.import_releases {
        origin.of_repository(client.get_project(&project_path).await?.id)
    } else {
        origin
    };

    // Step 4: Issues
    if task.import_issues {
        update_stage(db, task.id, "importing", 35, "Importing issues...").await?;
        let here = Brought::read(db, &origin.source(repo_id), ObjectKind::Issue).await?;
        let mut pages = client.list_issues(&project_path);
        let mut listed = Listed::default();
        let mut issues_catalog_refreshed = false;
        stats.inventory.issues = Some(Vec::new());
        while let Some(mut page) = pages.read_next().await? {
            page.retain(|issue| listed.is_new(issue.iid));
            let numbers = page.iter().map(|issue| issue.iid);
            stats
                .inventory
                .issues
                .get_or_insert_default()
                .extend(numbers);

            if let Some(map) = label_map.as_mut() {
                let any_unknown = page.iter().any(|issue| {
                    here.get(&issue.iid.to_string()).is_none()
                        && has_unknown_imported_label(map, &issue.labels, stats)
                });
                if any_unknown {
                    refresh_gitlab_labels_once(
                        db,
                        repo_id,
                        &client,
                        &project_path,
                        importer,
                        map,
                        &mut issues_catalog_refreshed,
                        stats,
                    )
                    .await?;
                }
            }

            for issue in &page {
                listed.done += 1;
                if is_here_already(
                    &here,
                    issue.iid,
                    || format!("issue #{}", issue.iid),
                    &mut stats.issues_already_here,
                    &mut stats.comments_failed,
                ) {
                    continue;
                }
                if let Some(map) = label_map.as_ref() {
                    if let Err(error) = resolve_imported_label_ids(Some(map), &issue.labels, stats)
                    {
                        refuse_unknown_label_issue(issue.iid, &error, stats);
                        continue;
                    }
                }
                let notes = client.list_issue_notes(&project_path, issue.iid).await?;
                *stats.inventory.comments.get_or_insert(0) += notes.len();
                importer_stands(db, importer, Some(repo_id)).await?;
                import_gitlab_issue(
                    db,
                    repo_id,
                    &task.target_owner,
                    &task.target_name,
                    issue,
                    &notes,
                    task.user_id,
                    &origin,
                    &milestone_map,
                    label_map.as_ref(),
                    stats,
                )
                .await?;

                let (progress, count) = listed.progress(35, 20, pages.at_most());
                let stage = format!("Importing issues ({count})");
                update_stage(db, task.id, "importing", progress, &stage).await?;
            }
        }
    }

    // Step 5: Merge Requests
    if task.import_pull_requests {
        update_stage(db, task.id, "importing", 60, "Importing merge requests...").await?;
        let here = Brought::read(db, &origin.source(repo_id), ObjectKind::PullRequest).await?;
        let mut heads = Heads {
            db,
            repo_path: &repo_path,
            turn: &turn,
            source: origin.source(repo_id),
            kept: KeptHeads::after_clone(stats),
        };
        let mut pages = client.list_merge_requests(&project_path);
        let mut listed = Listed::default();
        let mut mrs_catalog_refreshed = false;
        stats.inventory.pull_requests = Some(Vec::new());
        while let Some(mut page) = pages.read_next().await? {
            page.retain(|mr| listed.is_new(mr.iid));
            let numbers = page.iter().map(|mr| mr.iid);
            stats
                .inventory
                .pull_requests
                .get_or_insert_default()
                .extend(numbers);
            if let Some(map) = label_map.as_mut() {
                let any_unknown = page.iter().any(|mr| {
                    here.get(&mr.iid.to_string()).is_none()
                        && has_unknown_imported_label(map, &mr.labels, stats)
                });
                if any_unknown {
                    refresh_gitlab_labels_once(
                        db,
                        repo_id,
                        &client,
                        &project_path,
                        importer,
                        map,
                        &mut mrs_catalog_refreshed,
                        stats,
                    )
                    .await?;
                }
            }
            if let Some(clone_url) = &clone_url {
                bring_new_pull_heads(
                    task,
                    &patience,
                    clone_url,
                    page.iter()
                        .filter(|mr| {
                            here.get(&mr.iid.to_string()).is_none()
                                && label_map.as_ref().is_none_or(|map| {
                                    resolve_imported_label_ids(Some(map), &mr.labels, stats).is_ok()
                                })
                        })
                        .map(SourceHead::from)
                        .collect(),
                    &mut heads,
                    trusted_origins,
                    repo_root,
                    token,
                    stats,
                    storage_limits,
                )
                .await?;
            }

            for mr in &page {
                listed.done += 1;
                if is_here_already(
                    &here,
                    mr.iid,
                    || format!("merge request !{}", mr.iid),
                    &mut stats.prs_already_here,
                    &mut stats.comments_failed,
                ) {
                    continue;
                }
                if let Some(map) = label_map.as_ref() {
                    if let Err(error) = resolve_imported_label_ids(Some(map), &mr.labels, stats) {
                        refuse_unknown_label_mr(mr.iid, &error, stats);
                        continue;
                    }
                }
                let mut discussions = client.list_mr_discussions(&project_path, mr.iid).await?;
                count_gitlab_mr_threads(&mut stats.inventory, &discussions);
                let approvals = client
                    .get_mr_approvals(&project_path, mr.iid)
                    .await?
                    .approved_by;
                *stats.inventory.reviews.get_or_insert(0) += approvals.len();
                importer_stands(db, importer, Some(repo_id)).await?;
                // Last before the row: the head as it is here, not as the source
                // names it.
                let head = heads.place(SourceHead::from(mr)).await?;
                let mr = GitLabMR {
                    state: if head.lost {
                        "closed"
                    } else {
                        mr.state.as_str()
                    }
                    .to_string(),
                    closed_at: mr
                        .closed_at
                        .clone()
                        .or_else(|| head.lost.then(|| mr.updated_at.clone())),
                    source_branch: head.branch.clone(),
                    sha: head.sha.clone(),
                    ..mr.clone()
                };
                // Held as the row is about to name them: from here on neither a push
                // nor a deleted branch takes them away.
                let commits = turn
                    .scope(ImportedCommits::hold(
                        &repo_path,
                        mr.sha.as_deref(),
                        None,
                        mr.merge_commit_sha
                            .as_deref()
                            .or(mr.squash_commit_sha.as_deref()),
                        positions(&mut discussions)
                            .filter_map(|position| position.head_sha.clone())
                            .collect(),
                    ))
                    .await;
                for position in positions(&mut discussions) {
                    position.head_sha = commits.own(position.head_sha.take());
                }
                let written = stats.prs_imported;
                import_gitlab_mr(
                    db,
                    repo_id,
                    &mr,
                    &discussions,
                    &approvals,
                    task.user_id,
                    &origin,
                    &milestone_map,
                    label_map.as_ref(),
                    stats,
                )
                .await?;
                turn.scope(commits.settle(db, repo_id, mr.iid)).await;
                heads
                    .settle(head, stats.prs_imported > written, stats)
                    .await?;

                let (progress, count) = listed.progress(60, 15, pages.at_most());
                let stage = format!("Importing MRs ({count})");
                update_stage(db, task.id, "importing", progress, &stage).await?;
            }
        }
        turn.scope(keep_imported_commits(db, repo_root, repo_id))
            .await;
    }

    // Step 6: Releases
    if task.import_releases {
        update_stage(db, task.id, "importing", 80, "Importing releases...").await?;
        let releases = client.list_releases(&project_path).await?;
        stats.inventory.releases = Some(
            releases
                .iter()
                .map(|release| release.tag_name.clone())
                .collect(),
        );
        // The linked files are paid for out of what the clone left of the
        // import's budget, as GitHub's release files are.
        let git_written = crate::blocking::run_blocking_git("import release asset budget", {
            let repo_path = repo_path.clone();
            move || Ok(crate::clone_budget::CloneBudget::measure(&repo_path))
        })
        .await?;
        let storage = crate::blob_storage::instance_blob_storage(repo_root);
        let mut assets = crate::import::release_assets::ReleaseAssetFetcher::new(
            db,
            &storage,
            repo_root,
            crate::import::release_assets::AssetDestination {
                repo_id,
                owner: &task.target_owner,
                name: &task.target_name,
                importer_id: task.user_id,
            },
            crate::import::release_assets::AssetSource {
                dialect: crate::import::release_assets::AssetApi::GitLab,
                api_base_url: &api_base_url,
                owner: &project_path,
                repo: &project_path,
                token,
            },
            trusted_origins,
            storage_limits,
            trusted_origins.clone_budget().remaining_after(git_written),
        )?
        .waiting(client.patience());
        let imported = import_gitlab_releases(
            db,
            repo_id,
            importer,
            &origin,
            &releases,
            &mut assets,
            stats,
        );
        stats.releases_imported = turn.scope(imported).await?;
        update_stage(
            db,
            task.id,
            "importing",
            90,
            &format!("Imported {} releases", stats.releases_imported),
        )
        .await?;
    }

    // Step 7: Wiki
    //
    // Derived from `task.source_url`, not from the project the API described:
    // GitLab's `http_url_to_repo` is only read on the cloning path, and the
    // wiki lives at the same address the user typed with one suffix added.
    if task.import_wiki {
        update_stage(db, task.id, "importing", 92, "Importing wiki...").await?;
        let wiki = import_wiki_pages(
            db,
            repo_id,
            wiki_clone_url(&task.source_url),
            trusted_origins,
            wiki_staging_dir(repo_root, &task.target_owner, &task.target_name),
            source_credentials(&task.platform, &task.source_url, token),
            Some(importer),
        );
        stats.wiki_pages_imported = turn.scope(wiki).await?;
        update_stage(
            db,
            task.id,
            "importing",
            95,
            &format!("Imported {} wiki pages", stats.wiki_pages_imported),
        )
        .await?;
    }

    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════
// Target repo resolution
// ═══════════════════════════════════════════════════════════════════════

/// Find the target repo in Plombir Git DB, or create it if it doesn't exist.
/// Returns the repo_id for use in all subsequent import operations, and whether
/// the repository was created here.
///
/// `anchored_repo_id` is the repository the import was accepted for, recorded
/// by [`start_import`] when it already existed. It makes "the target is gone"
/// distinguishable from "the target was never there": without it a repository
/// deleted after the import started simply falls out of the lookup below, the
/// create branch runs, and the import quietly rebuilds the namespace the
/// deletion retired — under the canonical `<owner>/<name>` the next repository
/// of that name will claim (card_a3ce6a2363a7). An import that was accepted
/// for a *new* name still creates it; only an anchored one refuses.
///
/// `by` is who asks for a new one, see [`crate::repo::service::CreateRepoOptions::by`].
async fn resolve_or_create_target_repo(
    db: &DatabaseConnection,
    by: Option<i64>,
    anchored_repo_id: Option<i64>,
    target_owner: &str,
    target_name: &str,
    repo_root: &Path,
    new_target_visibility: NewTargetVisibility,
) -> Result<(i64, bool)> {
    if let Some(repo_id) = anchored_repo_id {
        return match rg_db::ops::repo_ops::find_by_id(db, repo_id)
            .await
            .context("failed to re-read the target repository this import was accepted for")?
        {
            Some(repo) => Ok((repo.id, false)),
            None => anyhow::bail!(
                "the target repository '{target_owner}/{target_name}' was deleted after this \
                 import started; nothing was cloned"
            ),
        };
    }

    // Try to find existing repo via the repo service (handles user+org lookup)
    if let Some(repo) = crate::repo::service::find_repo_by_owner_name(db, target_owner, target_name)
        .await
        .context("failed to look up existing target repository")?
    {
        tracing::info!(repo_id = repo.id, "Found existing target repo");
        return Ok((repo.id, false));
    }

    // Resolve owner: try user first, then org
    let (owner_id, org_id) =
        if let Some(user) = user_ops::find_active_by_username(db, target_owner).await? {
            (user.id, None)
        } else if let Some(org) = org_ops::find_active_org_by_name(db, target_owner).await? {
            (org.owner_id, Some(org.id))
        } else {
            anyhow::bail!(
            "target owner '{}' not found (must be an existing Plombir Git user or organization)",
            target_owner
        );
        };

    // Create the repo via the repo service
    let repo = crate::repo::service::create_repo_with_opts(
        db,
        crate::repo::service::CreateRepoOptions {
            by,
            owner_id,
            name: target_name.to_string(),
            description: None,
            is_private: new_target_visibility == NewTargetVisibility::Private,
            org_id,
            default_branch: Some("main".to_string()),
            auto_init: false,
            gitignores: None,
            license: None,
            readme: None,
            issue_labels: None,
            owner_display_name: String::new(),
            git_author_name: None,
            git_author_email: None,
        },
        repo_root,
    )
    .await?;

    tracing::info!(repo_id = repo.id, "Created target repo for import");
    Ok((repo.id, true))
}

/// The repository `task` is imported into, and its importer with the right that
/// admits them there: that to create one, if it was created for this import, and
/// otherwise that to write to it, whenever it appeared.
async fn target_of_import(
    db: &DatabaseConnection,
    task: &ImportTask,
    importer: Importer,
    repo_root: &Path,
    new_target_visibility: NewTargetVisibility,
) -> Result<(i64, Importer)> {
    let (repo_id, created) = resolve_or_create_target_repo(
        db,
        importer.asks_as(),
        task.repo_id,
        &task.target_owner,
        &task.target_name,
        repo_root,
        new_target_visibility,
    )
    .await?;
    let importer = importer.into_a_new_repository(created);
    importer_stands(db, importer, Some(repo_id)).await?;
    Ok((repo_id, importer))
}

// ═══════════════════════════════════════════════════════════════════════
// Git helpers
// ═══════════════════════════════════════════════════════════════════════

/// How a source platform expects a personal access token to arrive.
///
/// The token always travels as the HTTP Basic *password*; the username is the
/// fixed placeholder the platform documents — `x-access-token` for GitHub,
/// `oauth2` for GitLab — because Basic auth has nowhere to put a lone token.
/// Gitea (and a plain git remote fronted by it) checks the password against its
/// access tokens and ignores the username, so the GitLab placeholder serves
/// those too.
///
/// An empty token means the user described a public source: the clone stays
/// anonymous rather than offering an empty password.
///
/// `source_url` is read for one thing only: the login the operator left in it
/// (`https://user@host/repo.git`, what remains after [`start_import`] lifted the
/// token out of `user:token@`). A self-hosted remote that checks the username
/// gets the one that was typed instead of a placeholder that would not match;
/// a URL without one falls back to the platform's.
fn source_credentials(platform: &str, source_url: &str, token: &str) -> Option<GitCredentials> {
    if token.is_empty() {
        return None;
    }
    let from_url = crate::net::strip_url_credentials(source_url).username;
    let username = match from_url {
        Some(username) => username,
        None => match platform {
            "github" => "x-access-token".to_string(),
            _ => "oauth2".to_string(),
        },
    };
    Some(GitCredentials::token(&username, token))
}

/// Where a source platform keeps the head of every pull request it has, merged,
/// closed and from forks included — the commits a `git clone --bare` does not
/// bring, because they are on no branch once a merged branch is deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourcePullHeads {
    /// `refs/pull/<n>/head`.
    GitHub,
    /// `refs/merge-requests/<iid>/head`.
    GitLab,
}

impl SourcePullHeads {
    /// The heads worth fetching for `task`: only when its pull requests are
    /// imported, and only from a platform whose pull requests the import
    /// writes.
    fn for_task(task: &ImportTask) -> Option<Self> {
        if !task.import_pull_requests {
            return None;
        }
        match task.platform.as_str() {
            // Gitea and Forgejo keep GitHub's `refs/pull/<n>/head`.
            "github" | "gitea" => Some(Self::GitHub),
            "gitlab" => Some(Self::GitLab),
            _ => None,
        }
    }
}

/// What fetching the source's pull request heads into a fresh clone came to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PullHeadsFetch {
    /// This many heads are kept under `refs/imported-pulls/`.
    Fetched(usize),
    /// The fetch was refused. The clone is kept — its branches and tags are
    /// whole — and the reason is the one the task owner is shown.
    Failed(&'static str),
}

/// A clone step's outcome, with what became of the pull request heads when the
/// step was asked to bring them.
struct ClonedRepository {
    outcome: CloneOutcome,
    pull_heads: Option<PullHeadsFetch>,
    /// What `ls-remote` advertised right after the clone, for the receipt;
    /// `None` when nothing was cloned.
    source_refs: Option<std::result::Result<String, String>>,
}

/// What the clone step did with `<owner>/<name>.git`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloneOutcome {
    /// The upstream was transferred and is installed at the target path.
    Cloned,
    /// The target already held a repository with refs of its own. Nothing was
    /// cloned, and nothing was overwritten.
    Skipped,
}

/// Whether `<owner>/<name>.git` already holds a repository of its own.
///
/// Fail-closed on purpose: a target that cannot be opened or whose refs cannot
/// be read counts as holding history, so a repository the import cannot
/// understand is never cloned over. Only the two states an import may write
/// into answer `false` — nothing on disk at all, and the ref-less bare skeleton
/// [`crate::repo::service::create_repo`] leaves behind.
fn target_holds_history(target_dir: &Path) -> bool {
    if !target_dir.exists() {
        return false;
    }
    match rg_git::ref_advertisement::collect(target_dir) {
        Ok(advertisement) => !advertisement.refs.is_empty(),
        Err(error) => {
            tracing::warn!(
                path = %target_dir.display(),
                error = %format!("{error:#}"),
                "the import target could not be read — treating it as an existing repository \
                 rather than cloning over it"
            );
            true
        }
    }
}

/// Remove a clone that never made it onto the target path.
fn discard_partial_clone(staging: &Path) {
    if !staging.exists() {
        return;
    }
    if let Err(error) = std::fs::remove_dir_all(staging) {
        tracing::warn!(
            path = %staging.display(),
            error = %error,
            "a partial import clone could not be removed and is now unreferenced bytes under \
             the repository root"
        );
    }
}

/// Keep cleanup attached to a detached blocking clone. Dropping the async join
/// future does not cancel `spawn_blocking`; if the subprocess then succeeds,
/// its return value is dropped and this guard retires the otherwise orphaned
/// staging repository.
#[derive(Debug)]
struct StagedImportClone {
    path: PathBuf,
    armed: bool,
}

impl StagedImportClone {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedImportClone {
    fn drop(&mut self) {
        if self.armed {
            discard_partial_clone(&self.path);
        }
    }
}

/// Remove the skeleton a finished install replaced.
///
/// Only ever called once the clone holds the target path, which is what makes
/// this a tombstone rather than a rollback point: nothing names these bytes any
/// more.
fn discard_retired_skeleton(retired: &Path) {
    if let Err(error) = std::fs::remove_dir_all(retired) {
        tracing::warn!(
            path = %retired.display(),
            error = %error,
            "the empty repository the import replaced could not be removed and is now \
             unreferenced bytes under the repository root"
        );
    }
}

/// An install that did not happen, and whether it left the target path whole.
///
/// The second half is what the caller needs and an `anyhow::Error` cannot
/// carry: a rollback that itself failed is the one outcome where the skeleton
/// is still parked under `retired` and the repository's row names a path with
/// nothing on it — exactly the state the recovery journal exists to finish.
struct FailedInstall {
    error: anyhow::Error,
    skeleton_restored: bool,
}

/// Move a finished clone onto the target path, retiring the skeleton the
/// repository's creation left there.
///
/// Two renames inside one directory rather than "remove the skeleton, then
/// rename": the skeleton is discarded only once the clone is in its place, so a
/// failure in between is undone instead of leaving the repository's row
/// pointing at a path with nothing on it. Both renames stay within `parent`, so
/// neither can fail for crossing a filesystem boundary.
///
/// `occupied` is decided by the caller rather than re-asked here, so the
/// journal entry that declares this move and the move itself cannot disagree
/// about whether there is a skeleton to put back. Discarding the retired
/// skeleton is the caller's too — that step is what the commit marker
/// authorizes, and it must not run before the marker is written.
fn install_clone(
    staging: &Path,
    retired: &Path,
    target_dir: &Path,
    occupied: bool,
) -> std::result::Result<(), FailedInstall> {
    if occupied {
        if let Err(error) = std::fs::rename(target_dir, retired) {
            return Err(FailedInstall {
                error: path_error(
                    "the empty repository the import replaces",
                    target_dir,
                    &error,
                    REPO_ROOT_HINT,
                ),
                // Nothing moved, so nothing needs putting back.
                skeleton_restored: true,
            });
        }
    }

    if let Err(error) = std::fs::rename(staging, target_dir) {
        let failure = path_error(
            "the imported repository",
            target_dir,
            &error,
            REPO_ROOT_HINT,
        );
        let mut skeleton_restored = true;
        if occupied {
            if let Err(restore) = std::fs::rename(retired, target_dir) {
                skeleton_restored = false;
                tracing::error!(
                    path = %target_dir.display(),
                    retired = %retired.display(),
                    error = %restore,
                    "the import could not install its clone and could not put the repository \
                     it moved aside back — the target path is empty and the row still names it; \
                     the startup recovery pass will put it back"
                );
            }
        }
        return Err(FailedInstall {
            error: failure,
            skeleton_restored,
        });
    }

    Ok(())
}

/// Clone a repository (bare) into the Plombir Git repo root.
///
/// ## Why this does not simply clone into the target path
///
/// By the time an import reaches `git`, `<owner>/<name>.git` usually already
/// exists: on the main path the import creates its own target, and
/// [`crate::repo::service::create_repo`] writes a bare skeleton — `HEAD`,
/// `refs/`, `objects/` — before returning. `git clone --bare` refuses a
/// destination that exists, so "does the path exist" cannot be the question.
/// Asking it (as a `HEAD`-file check) made the clone a no-op for precisely the
/// scenario the feature exists for: the import returned success having never
/// spawned `git`, and the user was handed the empty skeleton back.
///
/// So the question is whether the target holds any *history*, and the clone
/// lands beside it and is moved into place. A clone that dies half-way leaves
/// the skeleton — and the repository the row points at — untouched.
///
/// ## The token
///
/// The source's token never enters `source_url` and never enters argv — it is
/// handed to the subprocess through the environment by
/// [`credential_invocation`]. A URL with the token in it would be copied
/// verbatim by git into the new repository's `remote.origin.url`, leaving a
/// plaintext PAT on disk long after the import finished, and would show up in
/// `ps`, in the gateway's error text, and in its trace span.
#[cfg(test)]
async fn clone_repo(
    remote: crate::net::GuardedGitRemote,
    repo_root: &Path,
    owner: &str,
    name: &str,
    credentials: Option<GitCredentials>,
) -> Result<CloneOutcome> {
    let may_install = std::future::ready(Ok(()));
    clone_repo_with_pull_heads(
        remote,
        repo_root,
        owner,
        name,
        credentials,
        None,
        may_install,
    )
    .await
    .map(|cloned| cloned.outcome)
}

/// Clone the source into `<owner>/<name>.git`, and — with `pull_heads` — keep
/// every pull request head the source has under `refs/imported-pulls/`.
///
/// The heads are fetched into the staging clone, before it is installed, by
/// the same pinned invocation and under the same disk budget as the clone: the
/// checked destination is good for one consumer, and one pass's git half is
/// what the budget bounds.
///
/// `may_install` is asked once the clone is there and before it takes the place
/// of the repository: the clone is the longest step of an import, and a refusal
/// leaves the repository as it was.
async fn clone_repo_with_pull_heads(
    remote: crate::net::GuardedGitRemote,
    repo_root: &Path,
    owner: &str,
    name: &str,
    credentials: Option<GitCredentials>,
    pull_heads: Option<SourcePullHeads>,
    may_install: impl Future<Output = Result<()>>,
) -> Result<ClonedRepository> {
    // Admission guard before any filesystem touch. The blocking closure repeats
    // it at the final sink so a future direct caller or derived clone URL cannot
    // reintroduce native plaintext Git.
    crate::import::trust::ImportTransportPolicy::require_confidential_transport(remote.url())?;

    let target_dir = repo_root.join(format!("{}/{}.git", owner, name));
    let parent = target_dir
        .parent()
        .context("import target path has no parent directory")?
        .to_path_buf();

    // A per-pass token, so neither working path can collide with the target,
    // with a repository sitting next to it, or with another pass importing the
    // same name. The leading dot only keeps them out of the way visually.
    //
    // The staging name is spelled by `rg_core::staging` rather than here: the
    // clone below is the longest step this import has, and a stop during it
    // leaves a bare repository the size of the upstream that only the startup
    // sweep will ever look at again — and that sweep finds it by recognising
    // this name. The retired skeleton is deliberately not named there: it is
    // declared in the deletion-recovery journal, and that pass owns it.
    let pass = uuid::Uuid::new_v4();
    let token = pass.simple().to_string();
    let staging = parent.join(crate::staging::import_clone_staging_name(name, pass));
    let retired = parent.join(format!(".{name}.git.replaced-{token}"));

    let target_for_clone = target_dir.clone();
    let parent_for_clone = parent.clone();
    let staging_for_clone = staging.clone();
    let prepared = crate::blocking::change_repository("import repository clone", move || {
        std::fs::create_dir_all(&parent_for_clone).map_err(|error| {
            path_error(
                "import target directory",
                &parent_for_clone,
                &error,
                REPO_ROOT_HINT,
            )
        })?;
        if target_holds_history(&target_for_clone) {
            return Ok(None);
        }

        let staged_clone = StagedImportClone::new(staging_for_clone);
        // Repeat the policy at the actual sink. The check above preserves the
        // existing fail-before-filesystem contract; this one keeps the owned
        // guarded remote coupled to the subprocess that consumes it.
        crate::import::trust::ImportTransportPolicy::require_confidential_transport(remote.url())?;
        let git = global_gateway()
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        let invocation = remote.bind_invocation(credential_invocation(credentials.as_ref()))?;
        let destination = staged_clone.path.to_string_lossy();
        // Measured on the staging directory this clone fills — never on the
        // owner directory, where other repositories live. A refused clone is
        // removed with the rest of the staging on the way out.
        let budget = remote.clone_budget();
        invocation
            .transfer(
                git,
                &["clone", "--bare", "--progress", remote.url(), &destination],
                None,
                budget
                    .and_then(|budget| budget.for_clone(&staged_clone.path))
                    .as_ref(),
            )
            .and_then(|output| output.ensure_success().context("git clone --bare"))
            .map_err(|error| match budget {
                Some(budget) => budget.explain(error),
                None => error,
            })?;
        // What the source advertises, for the receipt to compare the clone
        // with by name and SHA. Asked right after the clone, by the same pinned
        // invocation; a refusal costs the comparison, never the import.
        let source_refs = invocation
            .run(git, &["ls-remote", "--heads", "--tags", remote.url()], None)
            .and_then(|output| {
                output
                    .ensure_success()
                    .context("git ls-remote --heads --tags")?;
                Ok(output.stdout_str().to_string())
            })
            .map_err(|error| {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "the import could not list the source's refs; its receipt will not compare them"
                );
                "the source's branches and tags could not be listed to compare with the clone; \
                 ask the instance operator to check the server log"
                    .to_owned()
            });
        let pull_heads = pull_heads.map(|source| {
            fetch_source_pull_heads(
                git,
                &invocation,
                remote.url(),
                &staged_clone.path,
                // The same ceiling as the clone, measured over the same
                // directory: what the clone wrote counts against it.
                budget.and_then(|budget| budget.for_clone(&staged_clone.path)),
                source,
                None,
            )
        });
        Ok(Some((staged_clone, pull_heads, source_refs)))
    })
    .await?;
    let skipped = || {
        tracing::info!(
            path = %target_dir.display(),
            "Import target already holds a repository, skipping clone"
        );
        Ok(ClonedRepository {
            outcome: CloneOutcome::Skipped,
            pull_heads: None,
            source_refs: None,
        })
    };
    let Some((mut staged_clone, pull_heads, source_refs)) = prepared else {
        return skipped();
    };

    // A refusal drops `staged_clone`, and the clone with it.
    may_install.await?;

    let Some(_import_lock) = lock_vacant_target(parent, target_dir.clone()).await? else {
        return skipped();
    };

    // The skeleton is about to leave its live name by rename, and a rename is
    // only reversible by the process that made it. Declared one statement
    // before the move so the *next* process can reverse it instead: killed
    // between the two renames below, the repository's row is live, names
    // `<owner>/<name>.git`, and there is nothing on that path — every Git
    // operation fails while the owner sees an ordinary repository in the list.
    // `import::abandoned` does not close this: it fails the import task row
    // and touches neither the directory nor the repository.
    let journal = crate::deletion_recovery::journal_at(repo_root);
    let occupied = target_dir.exists();
    if occupied {
        let declared = match crate::deletion_recovery::StagedBytes::path(&target_dir, &retired) {
            Ok(staged) => {
                crate::deletion_recovery::open(
                    &journal,
                    &token,
                    "the repository skeleton an import replaced",
                    vec![staged],
                )
                .await
            }
            Err(error) => Err(error),
        };
        // A move we cannot record is a move we do not make — the same rule the
        // journal states for a deletion. The clone goes with it rather than
        // being left as bytes no row names and no sweep retires.
        if let Err(error) = declared {
            discard_partial_clone(&staging);
            return Err(error);
        }
    }

    if let Err(failed) = install_clone(&staging, &retired, &target_dir, occupied) {
        discard_partial_clone(&staging);
        // Closed only when the skeleton is actually back on the target path. A
        // rollback that failed is precisely the state the entry is for, so
        // dropping it here would throw away the only record of it.
        if occupied && failed.skeleton_restored {
            crate::deletion_recovery::close(&journal, &token).await;
        }
        return Err(failed.error);
    }
    staged_clone.disarm();

    if occupied {
        // The clone holds the target path now, so the skeleton beside it is a
        // tombstone nothing names. Without the marker a startup pass would read
        // this entry as an install that never happened and try to put the
        // skeleton back on top of the import — it would refuse, correctly, and
        // leave both for an operator. Reported rather than fatal for the same
        // reason as everywhere else this marker is written.
        if let Err(error) = crate::deletion_recovery::mark_committed(&journal, &token).await {
            tracing::warn!(
                path = %retired.display(),
                error = %format!("{error:#}"),
                "the import installed its clone but could not mark the skeleton it replaced \
                 retired; the startup pass will report the entry rather than guess about it"
            );
            discard_retired_skeleton(&retired);
        } else {
            discard_retired_skeleton(&retired);
            crate::deletion_recovery::close(&journal, &token).await;
        }
    }

    tracing::info!(path = %target_dir.display(), "Repository cloned");
    Ok(ClonedRepository {
        outcome: CloneOutcome::Cloned,
        pull_heads,
        source_refs: Some(source_refs),
    })
}

/// Take the lock an import installs its clone under, unless `target` holds a
/// repository by now.
///
/// Two imports of the same target must not both see the empty skeleton and
/// install over one another. The lock is on `parent`, the directory of the owner,
/// whose other imports take it too, so it is not held during the clone, which can
/// take hours.
async fn lock_vacant_target(parent: PathBuf, target: PathBuf) -> Result<Option<std::fs::File>> {
    crate::blocking::change_repository("import target lock", move || {
        let import_lock = std::fs::File::open(&parent).map_err(|error| {
            path_error("import target directory", &parent, &error, REPO_ROOT_HINT)
        })?;
        import_lock
            .lock()
            .context("failed to lock import target directory")?;
        Ok((!target_holds_history(&target)).then_some(import_lock))
    })
    .await
}

/// Put what the imported pull requests are shown from — the merges among it —
/// on the refs that keep it. The daily pass makes up for a failure.
async fn keep_imported_commits(db: &DatabaseConnection, repo_root: &Path, repo_id: i64) {
    let kept = async {
        let repository = rg_db::ops::repo_ops::find_by_id(db, repo_id)
            .await?
            .context("the repository an import writes to is gone")?;
        crate::pull_request::held_commits::reconcile(db, repo_root, &repository).await
    };
    if let Err(error) = kept.await {
        tracing::warn!(
            repo_id,
            error = %format!("{error:#}"),
            "could not keep the commits of the imported pull requests"
        );
    }
}

/// Where the notes of a merge request's discussions sit in its diff.
fn positions(
    discussions: &mut [GitLabDiscussion],
) -> impl Iterator<Item = &mut GitLabNotePosition> {
    discussions
        .iter_mut()
        .flat_map(|discussion| &mut discussion.notes)
        .filter_map(|note| note.position.as_mut())
}

/// The private namespace imported pull request heads are kept under, one
/// `refs/imported-pulls/<n>/head` per pull request, `<n>` its source number, and
/// `refs/imported-pulls/by-<source>/<n>/head` for those a later import fetched.
///
/// Not `refs/pull/`: that name is the server's for a pull request's pipelines
/// and holds no refs ([`rg_git::ref_advertisement::SERVER_RESERVED_NAMESPACES`]).
/// The heads are there so the commits stay in the repository — a merged pull
/// request whose branch was deleted has no other ref to them, and `gc` would
/// take them — not for clients to fetch, so the namespace is server-private:
/// not advertised, not pushable, and left out of push mirrors and forks, which
/// copy branches and tags only.
pub(crate) const IMPORTED_PULL_HEADS_PREFIX: &str = "refs/imported-pulls/";

/// Bring the heads of `new`, pull requests about to be written, that the clone
/// did not, with the LFS objects they point at.
///
/// The clone brings the heads that are there when it runs, and an import that
/// is started again does not repeat it. A pull request opened or pushed to
/// since would then have no commit here and be imported closed
/// (card_e6384d980656). All of the source's heads are asked for at once, so
/// this fetches when one is missing and rarely again.
///
/// What it brings is paid for out of the budget of the import's clone, however
/// often it fetches.
#[allow(clippy::too_many_arguments)]
async fn bring_new_pull_heads(
    task: &ImportTask,
    patience: &Patience,
    clone_url: &str,
    new: Vec<SourceHead>,
    heads: &mut Heads<'_>,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    repo_root: &Path,
    token: &str,
    stats: &mut ImportStats,
    storage_limits: crate::storage_quota::StorageLimits,
) -> Result<()> {
    const PROGRESS: i32 = 60;

    let Some(kind) = SourcePullHeads::for_task(task).filter(|_| task.import_repo) else {
        return Ok(());
    };
    let lacking = heads.lacking(&new).await?;
    if lacking.is_empty() {
        return Ok(());
    }
    let (db, repo_id) = (heads.db, heads.source.repo_id);
    let stage = "Fetching the commits of new pull requests...";
    update_stage(db, task.id, "importing", PROGRESS, stage).await?;

    let repo_path = heads.repo_path.to_path_buf();
    let name = heads.name_of_source();
    let held_before = heads.kept.held_before;
    let credentials = source_credentials(&task.platform, &task.source_url, token);
    let remote = trusted_origins.git_destination(clone_url).await?;
    importer_stands(db, patience.importer(), Some(repo_id)).await?;
    let fetch = crate::blocking::change_repository("import pull request heads", move || {
        crate::import::trust::ImportTransportPolicy::require_confidential_transport(remote.url())?;
        let git = global_gateway()
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let invocation = remote.bind_invocation(credential_invocation(credentials.as_ref()))?;
        let seen = crate::lfs::pointer::commit_tips(&repo_path)?;
        let measure = || crate::clone_budget::CloneBudget::measure(&repo_path);
        let held_before = held_before.unwrap_or_else(measure);
        let budget = remote
            .clone_budget()
            .and_then(|budget| budget.max_bytes())
            .map(|max| rg_process::DiskBudget::new(&repo_path, held_before.saturating_add(max)));
        let fetched = fetch_source_pull_heads(
            git,
            &invocation,
            remote.url(),
            &repo_path,
            budget,
            kind,
            Some(&name),
        );
        let pointers = match &fetched {
            PullHeadsFetch::Failed(_) => Vec::new(),
            PullHeadsFetch::Fetched(_) => {
                match crate::lfs::pointer::pointers_added_since(&repo_path, &seen)? {
                    Some(pointers) => pointers,
                    None => crate::lfs::pointer::objects_in_history(&repo_path)?,
                }
            }
        };
        let written = measure().saturating_sub(held_before);
        Ok((fetched, pointers, held_before, written))
    });
    let (fetched, pointers, held_before, written) = heads.turn.scope(fetch).await?;
    heads.kept.held_before = Some(held_before);
    match fetched {
        PullHeadsFetch::Fetched(count) => {
            stats.pull_request_heads_imported = stats.pull_request_heads_imported.max(count);
            heads.fetched_for(&lacking).await?;
        }
        PullHeadsFetch::Failed(reason) => {
            stats.pull_request_heads_failed = Some(reason);
            heads.kept.refused = true;
        }
    }
    let spent = written.saturating_add(heads.kept.lfs_bytes);
    heads.kept.lfs_bytes = pointers.iter().fold(heads.kept.lfs_bytes, |bytes, entry| {
        bytes.saturating_add(entry.pointer.size)
    });
    let fetch = fetch_lfs_objects(
        db,
        task,
        patience,
        repo_id,
        clone_url,
        trusted_origins,
        repo_root,
        token,
        PROGRESS,
        stats,
        storage_limits,
        (pointers, spent),
    );
    heads.turn.scope(fetch).await
}

/// Fetch every pull request head `source` has into `repository`: the staging
/// clone, or — under `name` — a repository that was cloned before
/// ([`Heads::name_of_source`]).
///
/// Not fatal. A clone whose branches and tags arrived is the repository; the
/// heads only add the commits of pull requests no branch reaches any more, so
/// a refusal is named in the task's stats and the import goes on.
fn fetch_source_pull_heads(
    git: &rg_git::cli_gateway::GitCommandGateway,
    invocation: &rg_git::credentials::OutboundGitInvocation,
    remote_url: &str,
    repository: &Path,
    budget: Option<rg_process::DiskBudget>,
    source: SourcePullHeads,
    name: Option<&str>,
) -> PullHeadsFetch {
    let refspec = match (source, name) {
        (SourcePullHeads::GitHub, None) => {
            "+refs/pull/*/head:refs/imported-pulls/*/head".to_string()
        }
        (SourcePullHeads::GitLab, None) => {
            "+refs/merge-requests/*/head:refs/imported-pulls/*/head".to_string()
        }
        (SourcePullHeads::GitHub, Some(name)) => {
            format!("+refs/pull/*/head:refs/imported-pulls/{name}/*/head")
        }
        (SourcePullHeads::GitLab, Some(name)) => {
            format!("+refs/merge-requests/*/head:refs/imported-pulls/{name}/*/head")
        }
    };
    let fetched = invocation
        .transfer(
            git,
            &[
                "fetch",
                "--progress",
                "--no-tags",
                "--no-write-fetch-head",
                remote_url,
                &refspec,
            ],
            Some(repository),
            budget.as_ref(),
        )
        .and_then(|output| {
            output
                .ensure_success()
                .context("git fetch pull request heads")
        });
    if let Err(error) = fetched {
        let budget_refused = crate::clone_budget::CloneBudget::refused(&error);
        tracing::warn!(
            repository = %repository.display(),
            error = %format!("{error:#}"),
            "the import could not fetch the source's pull request heads; it goes on without them"
        );
        return PullHeadsFetch::Failed(if budget_refused {
            "the clone size limit was reached before the pull request heads arrived"
        } else {
            "the source refused to send its pull request heads; ask the instance operator \
             to check the server log"
        });
    }
    match count_imported_pull_heads(repository, name) {
        Ok(count) => PullHeadsFetch::Fetched(count),
        Err(error) => {
            tracing::warn!(
                repository = %repository.display(),
                error = %format!("{error:#}"),
                "the pull request heads were fetched but could not be counted"
            );
            PullHeadsFetch::Failed(
                "the pull request heads were fetched but could not be read back; ask the \
                 instance operator to check the server log",
            )
        }
    }
}

/// How many refs `repository` holds under [`IMPORTED_PULL_HEADS_PREFIX`], or
/// under `name` below it.
fn count_imported_pull_heads(repository: &Path, name: Option<&str>) -> Result<usize> {
    let prefix = match name {
        Some(name) => format!("{IMPORTED_PULL_HEADS_PREFIX}{name}/"),
        None => IMPORTED_PULL_HEADS_PREFIX.to_string(),
    };
    let repo = rg_git::repository::open(repository)
        .with_context(|| format!("failed to open {}", repository.display()))?;
    let references = repo
        .references()
        .context("failed to list the clone's references")?;
    let mut count = 0;
    for reference in references
        .prefixed(prefix.as_str())
        .context("failed to list the imported pull request heads")?
    {
        reference.map_err(|error| anyhow::anyhow!("failed to read a reference: {error}"))?;
        count += 1;
    }
    Ok(count)
}

// ═══════════════════════════════════════════════════════════════════════
// Wiki import
// ═══════════════════════════════════════════════════════════════════════

/// The file extensions an imported wiki page may carry.
///
/// Both platforms keep a wiki as a gollum repository, and gollum renders
/// textile, rdoc, org, creole and rst besides Markdown. A Plombir Git wiki page
/// is Markdown — that is what `wiki_pages.content` holds and what the page view
/// renders — so a page written in one of the others would be stored as text
/// this wiki then renders as something it is not. Those are counted and named
/// in a warning rather than carried in under a format they are not written in.
const WIKI_PAGE_EXTENSIONS: [&str; 2] = ["md", "markdown"];

/// Page formats gollum renders and a Plombir Git wiki page cannot hold.
///
/// Only used to tell "this repository holds pages we left behind" from "this
/// repository holds the images its pages link to", which is the ordinary case
/// and not worth a word.
const FOREIGN_WIKI_PAGE_EXTENSIONS: [&str; 9] = [
    "adoc",
    "asciidoc",
    "creole",
    "mediawiki",
    "org",
    "pod",
    "rdoc",
    "rst",
    "textile",
];

/// The largest wiki page this import reads into memory and into a row.
///
/// A wiki repository also holds whatever its authors attached to the pages, and
/// `ls-tree -l` reports each object's size before anything is read — so an
/// oversized page is named in a warning instead of travelling through the
/// import process's heap.
const MAX_WIKI_PAGE_BYTES: u64 = 1024 * 1024;

/// Largest complete set of wiki pages retained for one import.
///
/// [`MAX_WIKI_PAGE_BYTES`] bounds one page and nothing else, while every page
/// [`collect_wiki_pages`] returns stays in the `Vec<SourceWikiPage>` it hands
/// back until the caller has written each one to the database. How many pages
/// a source wiki holds is chosen by whoever pushed to it, so a thousand pages
/// a byte under the per-file ceiling would cost a thousand times what that
/// number promises. The same reasoning, and the same figure, as
/// `MAX_WORKFLOW_TOTAL_BYTES` in `rg-ci` and `MAX_TEMPLATE_TOTAL_BYTES` in
/// `crate::issue_template`.
const MAX_WIKI_TOTAL_BYTES: u64 = 16 * 1024 * 1024;

/// Independent backstop for source wikis made of tiny or empty pages.
///
/// [`MAX_WIKI_TOTAL_BYTES`] is no bound at all against a directory of empty
/// pages: each costs nothing to hold and everything to walk, name and report.
/// This is what a set of them runs out of.
const MAX_WIKI_PAGE_COUNT: usize = 4096;

/// Ceiling on the raw `git ls-tree -r -l -z HEAD` listing that answers the
/// wiki's page discovery.
///
/// The set budget above bounds the page bodies discovery keeps, but the
/// listing itself is the input the budget is charged from — and a `-r`
/// listing includes every attachment and asset a wiki carries alongside its
/// pages, not just Markdown files. Size scales with what the source wiki
/// committed, chosen by whoever pushed to it. 16 MiB accommodates ~130 000
/// `-l` records — orders above `MAX_WIKI_PAGE_COUNT` plus any realistic
/// asset directory, and small enough that a wiki with millions of tiny
/// attachments is refused before its listing lands in heap.
const WIKI_LISTING_LIMIT_BYTES: u64 = 16 * 1024 * 1024;

/// What one import may still spend on the set of pages it is assembling.
///
/// Both halves are charged against the size in the `ls-tree -l` listing,
/// BEFORE any `cat-file blob` runs — a budget charged after the allocation
/// costs exactly the memory it was declared to save, which is the same rule
/// the neighbouring readers of a committed blob follow
/// (`crate::issue_template::TemplateSetBudget`,
/// `crate::review::codeowners::load_codeowners`).
///
/// Running out is fatal to the whole import: a set that outgrew its budget
/// cannot be reported as a complete one, and a partial `Ok(_)` carrying the
/// first N pages of a source wiki is a worse answer than a refusal naming the
/// limit — the acceptance the ticket for this bound spells out.
struct WikiPageBudget {
    pages_left: usize,
    bytes_left: u64,
}

impl WikiPageBudget {
    fn new() -> Self {
        Self {
            pages_left: MAX_WIKI_PAGE_COUNT,
            bytes_left: MAX_WIKI_TOTAL_BYTES,
        }
    }

    /// Charge one candidate page against the count backstop.
    fn charge_page(&mut self, path: &str) -> Result<()> {
        self.pages_left = self.pages_left.checked_sub(1).ok_or_else(|| {
            crate::error::invalid_request(format!(
                "the source wiki holds more than {MAX_WIKI_PAGE_COUNT} pages; limit reached at \
                 {path}"
            ))
        })?;
        Ok(())
    }

    /// Charge one candidate page's bytes against the aggregate budget.
    ///
    /// Spent BEFORE `cat-file blob` reads the object, so the read that this
    /// budget is here to bound never begins after it has been refused.
    fn charge_bytes(&mut self, path: &str, size: u64) -> Result<()> {
        self.bytes_left = self.bytes_left.checked_sub(size).ok_or_else(|| {
            crate::error::invalid_request(format!(
                "wiki pages exceed the {MAX_WIKI_TOTAL_BYTES}-byte total limit at {path}"
            ))
        })?;
        Ok(())
    }
}

/// The wiki repository that sits beside a source repository.
///
/// GitHub and GitLab both publish a repository's wiki as a *second* git
/// repository one path suffix away — `<repo>.wiki.git`, same host, same
/// credential — and neither serves page content through its REST API. So a wiki
/// is imported the way a repository is: by cloning it.
///
/// Derived from the source URL the import was accepted for, which [`run_import`]
/// has already put through [`crate::net::guard_git_url`]. Only the path changes
/// here, so the host that guard approved is the host this clone reaches.
fn wiki_clone_url(source_url: &str) -> String {
    let base = source_url.trim_end_matches('/').trim_end_matches(".git");
    format!("{base}.wiki.git")
}

/// Where a wiki clone is staged: beside the repository it belongs to, under a
/// per-pass name, so two passes over one repository cannot share it and neither
/// can collide with `<name>.git` itself. Mirrors [`clone_repo`]'s staging,
/// including where the name comes from — a clone interrupted by a stop that
/// runs no destructors is retired by `rg_core::staging`'s startup sweep, which
/// recognises it by that name and by nothing else.
fn wiki_staging_dir(repo_root: &Path, owner: &str, name: &str) -> PathBuf {
    repo_root
        .join(owner)
        .join(crate::staging::import_wiki_clone_staging_name(
            name,
            uuid::Uuid::new_v4(),
        ))
}

/// A page as the source wiki holds it.
struct SourceWikiPage {
    title: String,
    content: String,
}

/// The title a wiki file is served under, or `None` when the file is not a page.
///
/// A page named `Foo Bar` is stored by both platforms as `Foo-Bar.md` and
/// served at `/wiki/Foo-Bar`; `wiki_pages.title` is that same slug — it is what
/// `/{owner}/{repo}/wiki/{title}` matches on. So the file's stem is kept
/// verbatim rather than un-hyphenated into a display title: every `[[Foo-Bar]]`
/// already written inside the imported pages keeps naming a page that exists.
///
/// A page in a subdirectory keeps its stem alone. The title is one URL segment
/// and the unique key of a page within a repository, with nowhere to put the
/// directory — so two pages that flatten onto one title are reported by the
/// caller, never merged.
fn wiki_page_title(path: &str) -> Option<&str> {
    let file_name = path.rsplit('/').next()?;
    let (stem, extension) = file_name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    WIKI_PAGE_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        .then_some(stem)
}

/// Whether a file is a wiki page this import cannot carry, as opposed to an
/// image or attachment the pages link to.
fn is_foreign_wiki_page(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .and_then(|file_name| file_name.rsplit_once('.'))
        .is_some_and(|(stem, extension)| {
            !stem.is_empty()
                && FOREIGN_WIKI_PAGE_EXTENSIONS
                    .iter()
                    .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

/// What a clone of a source wiki turned out to hold.
enum SourceWikiClone {
    /// `HEAD` resolved, and these are the Markdown pages under it.
    Pages(Vec<SourceWikiPage>),
    /// Nothing to read: `HEAD` does not resolve, so there is no tree to list.
    /// *Why* it does not resolve cannot be answered from the clone — see
    /// [`report_wiki_without_pages`], which is the reason this is a variant of
    /// its own rather than an empty `Vec` indistinguishable from a wiki that
    /// genuinely holds no page.
    Nothing,
}

/// Read the Markdown pages a cloned wiki repository holds at `HEAD`.
///
/// A wiki that exists but was never written to is not an error: the platform
/// hands out a repository with no commit in it, and an unborn `HEAD` has no
/// tree to list.
fn collect_wiki_pages(staging: &Path) -> Result<SourceWikiClone> {
    let git = global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?;

    if rg_git::ref_advertisement::collect(staging)
        .context("read the cloned source wiki")?
        .head_oid
        .is_none()
    {
        return Ok(SourceWikiClone::Nothing);
    }

    // The set budget below bounds what we keep across the discovery; this
    // ceiling bounds the RAW listing that answers it. A wiki committed with a
    // million-file `assets/` directory otherwise buffers hundreds of MiB in
    // this process before the budget ever sees the first size — the class the
    // whole `Committed Files Are Not a Memory Budget` phase exists to remove.
    let listing = git.run_bounded(
        &["ls-tree", "-r", "-l", "-z", "HEAD"],
        Some(staging),
        WIKI_LISTING_LIMIT_BYTES,
    )?;
    listing
        .ensure_success()
        .context("list the source wiki's pages")?;

    let mut pages = Vec::new();
    let mut foreign = Vec::new();
    // One budget for the whole listing: every page collect_wiki_pages returns
    // is held in the same `Vec<SourceWikiPage>` until the caller has written
    // it to the database, so bounding each page separately would bound
    // nothing (card_5e0f9bd8877c).
    let mut budget = WikiPageBudget::new();
    for record in listing.stdout.split(|byte| *byte == 0) {
        // `<mode> SP <type> SP <oid> SP <size> TAB <path>`: `-z` turns off the
        // quoting that would otherwise mangle a path, and `-l` reports the size
        // before the blob is read.
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let (meta, path) = record.split_at(tab);
        let meta = String::from_utf8_lossy(meta);
        let mut fields = meta.split_whitespace();
        let (Some(_mode), Some(kind), Some(_oid), Some(size)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if kind != "blob" {
            continue;
        }

        let Ok(path) = std::str::from_utf8(&path[1..]) else {
            tracing::warn!(
                "a file of the source wiki has a path that is not UTF-8 and was not imported"
            );
            continue;
        };
        let Some(title) = wiki_page_title(path) else {
            if is_foreign_wiki_page(path) {
                foreign.push(path.to_string());
            }
            continue;
        };

        // An unparseable size is treated as too large: the guard exists so that
        // nothing unbounded is read, and a field we cannot read is not a reason
        // to read one.
        let page_size = size.parse::<u64>().unwrap_or(u64::MAX);
        if page_size > MAX_WIKI_PAGE_BYTES {
            tracing::warn!(
                path,
                size,
                limit = MAX_WIKI_PAGE_BYTES,
                "a source wiki page is larger than an import carries and was not imported"
            );
            continue;
        }

        // Charge every candidate this pass will hand back BEFORE the read that
        // holds it. Aggregate overflow is fatal to the whole import — see
        // [`WikiPageBudget`] — so `?` lets it out of the collector without
        // dropping the pages that came before it as a silent partial import.
        budget.charge_page(path)?;
        budget.charge_bytes(path, page_size)?;

        // `cat-file blob` rather than `show`: the bytes as committed, with no
        // filter of the host's able to rewrite them on the way out.
        let blob = git.run(
            &["cat-file", "blob", &format!("HEAD:{path}")],
            Some(staging),
        )?;
        blob.ensure_success()
            .with_context(|| format!("read the source wiki page {path}"))?;
        let Ok(content) = String::from_utf8(blob.stdout) else {
            tracing::warn!(
                path,
                "a source wiki page is not UTF-8 text and was not imported"
            );
            continue;
        };

        pages.push(SourceWikiPage {
            title: title.to_string(),
            content,
        });
    }

    if !foreign.is_empty() {
        tracing::warn!(
            count = foreign.len(),
            pages = %foreign.join(", "),
            "the source wiki holds pages written in a markup a Plombir Git wiki page does not \
             render — they were not imported"
        );
    }

    Ok(SourceWikiClone::Pages(pages))
}

/// Render a wiki clone failure for the log with the source token taken back out
/// of it — the same last-resort net [`mask_source_credentials`] is, for the same
/// reason: the token reaches `git` and the remote, so it can come back inside
/// their error text.
///
/// This one is a *log* line and keeps the whole chain: the split
/// [`failure_reason`] makes is for the task row the importer reads, and nothing
/// here is persisted.
fn wiki_failure_reason(error: &anyhow::Error, credentials: Option<&GitCredentials>) -> String {
    let reason = crate::net::mask_url_credentials(&format!("{error:#}"));
    match credentials.map(|credentials| credentials.password().to_string()) {
        Some(token) => crate::auth::encryption::mask_values(&reason, &[token]),
        None => reason,
    }
}

/// Say why a wiki that cloned cleanly carried no page at all.
///
/// `git clone --bare --depth 1` of a wiki whose `HEAD` names a branch nobody
/// created reports success and copies *nothing* — not even the branches that do
/// exist. On disk that is byte for byte a wiki nobody has ever written a page
/// into, so the clone cannot be asked which of the two happened; and one of the
/// two is every page the source had, dropped without a word. (The neighbouring
/// [`adopt_cloned_default_branch`] can tell them apart because its clone is not
/// shallow and keeps the branches behind the broken `HEAD`.)
///
/// The remote can be asked. `ls-remote` advertises the branches that are there:
/// branches on the remote against no page here is the broken `HEAD`, and no
/// branch at all is a wiki that is genuinely empty — the one shape of "no pages"
/// that is not a loss, and the one that stays silent.
fn report_wiki_without_pages(
    advertised: Result<String>,
    repo_id: i64,
    wiki_url: &str,
    credentials: Option<&GitCredentials>,
) {
    let advertised = match advertised {
        Ok(advertised) => advertised,
        Err(error) => {
            tracing::warn!(
                repo_id,
                wiki_url = %crate::net::mask_url_credentials(wiki_url),
                reason = %wiki_failure_reason(&error, credentials),
                "the source wiki cloned without a single page and the remote could not be asked \
                 whether it holds any — the import carried no wiki pages"
            );
            return;
        }
    };

    // `<oid> TAB <refname>`, one branch per line.
    let mut branches = advertised
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(_, refname)| refname.trim().strip_prefix("refs/heads/"))
        .collect::<Vec<_>>();
    // No branch on the remote either: the wiki was created and never written
    // to, which is the one unborn state that leaves without a word.
    if branches.is_empty() {
        return;
    }
    branches.sort_unstable();
    let branch_count = branches.len();
    let overflow = branch_count.saturating_sub(UNBORN_BRANCH_SAMPLE);
    let mut sample = branches
        .into_iter()
        .take(UNBORN_BRANCH_SAMPLE)
        .collect::<Vec<_>>()
        .join(", ");
    if overflow > 0 {
        sample.push_str(&format!(" and {overflow} more"));
    }
    tracing::warn!(
        repo_id,
        wiki_url = %crate::net::mask_url_credentials(wiki_url),
        branch_count,
        branches = %sample,
        "the source wiki has branches but its HEAD resolves to none of them — not one of its \
         pages was imported, and none will be until the source's wiki HEAD names a branch that \
         exists"
    );
}

/// Clone a source wiki and create its pages in `repo_id`'s Plombir Git wiki.
/// Returns the number of pages created.
///
/// `staging` is a directory that does not exist yet: the wiki is cloned into it
/// and it is removed again before this returns, on every path. It is the
/// caller's to choose because the only place an import may write is the
/// repository root it was handed.
///
/// ## A source that has no wiki
///
/// This is the one step of an import whose failure is not fatal. Both platforms
/// answer a wiki that was never written with a plain clone failure, and there is
/// no field to ask beforehand: GitHub's `has_wiki` is true for every repository
/// whose wiki feature is merely *enabled*, which is the default, so it says
/// nothing about whether `<repo>.wiki.git` exists. Failing the pass over that
/// would mean ticking the box breaks the import of every repository that never
/// wrote a wiki page — including the repository itself, which by then is already
/// on disk. So a clone that does not come back is a warning naming the reason,
/// and the import finishes reporting zero wiki pages.
///
/// A clone that *does* come back and still holds no page gets the same
/// treatment for the same reason, and takes one extra question to explain
/// itself: see [`report_wiki_without_pages`].
///
/// Everything after the clone stays fatal: a wiki we did clone and then could
/// not read, or could not write into the database, is our failure and is
/// reported as one.
async fn import_wiki_pages(
    db: &DatabaseConnection,
    repo_id: i64,
    wiki_url: String,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    staging: PathBuf,
    credentials: Option<GitCredentials>,
    importer: Option<Importer>,
) -> Result<usize> {
    // A missing wiki is normally a non-fatal clone failure. Transport policy is
    // different: it must fail closed, before that compatibility path can turn a
    // refused plaintext transport into a successful zero-page import.
    crate::import::trust::ImportTransportPolicy::require_confidential_transport(&wiki_url)?;
    let remote = trusted_origins.git_destination(&wiki_url).await?;
    import_wiki_pages_from_destination(db, repo_id, remote, staging, credentials, importer).await
}

/// Import a wiki from an explicit local path for the filesystem integration
/// contract. Remote production imports cannot enter through this API: a URL is
/// not an absolute filesystem path and is refused by the destination type.
pub async fn import_wiki_pages_from_local_path(
    db: &DatabaseConnection,
    repo_id: i64,
    wiki_path: &Path,
    staging: PathBuf,
    credentials: Option<GitCredentials>,
    author_id: Option<i64>,
) -> Result<usize> {
    let remote = crate::net::GuardedGitRemote::local_path(wiki_path)?;
    let importer = author_id.map(Importer::from);
    import_wiki_pages_from_destination(db, repo_id, remote, staging, credentials, importer).await
}

async fn import_wiki_pages_from_destination(
    db: &DatabaseConnection,
    repo_id: i64,
    remote: crate::net::GuardedGitRemote,
    staging: PathBuf,
    credentials: Option<GitCredentials>,
    importer: Option<Importer>,
) -> Result<usize> {
    enum WikiCloneOutcome {
        CloneFailed(anyhow::Error),
        Pages(Vec<SourceWikiPage>),
        Nothing(Result<String>),
    }

    let staged_clone = StagedImportClone::new(staging);
    let (remote, credentials, outcome) =
        crate::blocking::change_repository("wiki import Git phase", move || {
            let parent = staged_clone
                .path
                .parent()
                .context("wiki staging path has no parent directory")?;
            std::fs::create_dir_all(parent).map_err(|error| {
                path_error("wiki import directory", parent, &error, REPO_ROOT_HINT)
            })?;

            let git = global_gateway()
                .as_ref()
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            let invocation = remote.bind_invocation(credential_invocation(credentials.as_ref()))?;
            let destination = staged_clone.path.to_string_lossy();
            // `--depth 1`: only the pages as they stand are imported. A Plombir Git wiki
            // keeps its own revision history from the first edit onwards, and there is
            // nowhere to put the source's.
            let budget = remote.clone_budget();
            let cloned = invocation
                .transfer(
                    git,
                    &[
                        "clone",
                        "--bare",
                        "--progress",
                        "--depth",
                        "1",
                        remote.url(),
                        &destination,
                    ],
                    None,
                    budget
                        .and_then(|budget| budget.for_clone(&staged_clone.path))
                        .as_ref(),
                )
                .and_then(|output| output.ensure_success().context("git clone --bare (wiki)"))
                .map_err(|error| match budget {
                    Some(budget) => budget.explain(error),
                    None => error,
                });
            let outcome = match cloned {
                Err(error) => WikiCloneOutcome::CloneFailed(error),
                Ok(()) => match collect_wiki_pages(&staged_clone.path)? {
                    SourceWikiClone::Pages(pages) => WikiCloneOutcome::Pages(pages),
                    SourceWikiClone::Nothing => {
                        let advertised = invocation
                            .run(git, &["ls-remote", "--heads", remote.url()], None)
                            .and_then(|output| {
                                output
                                    .ensure_success()
                                    .context("git ls-remote --heads (wiki)")?;
                                Ok(output.stdout_str())
                            });
                        WikiCloneOutcome::Nothing(advertised)
                    }
                },
            };
            // The armed guard removes both failed and successful wiki staging
            // while this closure still owns a blocking-pool thread. If the
            // async waiter is cancelled, the detached closure reaches the same
            // drop (or unwinding does) without orphaning the clone.
            drop(staged_clone);
            Ok((remote, credentials, outcome))
        })
        .await?;

    let pages = match outcome {
        WikiCloneOutcome::CloneFailed(error) => {
            tracing::warn!(
                repo_id,
                    reason = %wiki_failure_reason(&error, credentials.as_ref()),
                "the source wiki could not be cloned — the import carried no wiki pages"
            );
            return Ok(0);
        }
        WikiCloneOutcome::Pages(pages) => pages,
        // A clone that came back with nothing to read is the one answer this
        // step cannot interpret on its own, and the one it used to report as a
        // plain zero.
        WikiCloneOutcome::Nothing(advertised) => {
            report_wiki_without_pages(advertised, repo_id, remote.url(), credentials.as_ref());
            return Ok(0);
        }
    };

    let mut imported = 0usize;
    for page in &pages {
        if let Err(error) = crate::wiki::service::check_title(&page.title) {
            tracing::warn!(
                repo_id,
                title = %page.title.escape_debug(),
                "a source wiki page has a name a page here cannot have and was not imported: \
                 {error}"
            );
            continue;
        }
        if let Some(importer) = importer {
            importer_stands(db, importer, Some(repo_id)).await?;
        }
        match crate::wiki::service::create_page(
            db,
            repo_id,
            &page.title,
            &page.content,
            Some("Imported from the source wiki"),
            importer.map(Importer::account_id),
        )
        .await
        {
            Ok(_) => imported += 1,
            // The target already holds a page under that title — either one of
            // its own, or a second source file that flattens onto the same
            // title. Neither is a reason to overwrite what is there, and both
            // are worth naming.
            Err(error) if error.downcast_ref::<crate::error::Conflict>().is_some() => {
                tracing::warn!(
                    repo_id,
                    title = %page.title,
                    "the target repository already holds a wiki page under this title — the \
                     source page was not imported over it"
                );
            }
            Err(error) => {
                return Err(error).with_context(|| format!("import the wiki page '{}'", page.title))
            }
        }
    }

    Ok(imported)
}

// ═══════════════════════════════════════════════════════════════════════
// URL parsing
// ═══════════════════════════════════════════════════════════════════════

struct GitHubImportSource {
    owner: String,
    repo: String,
    api_base_url: String,
}

struct GitLabImportSource {
    project_path: String,
    api_base_url: String,
}

fn parse_github_url(raw: &str) -> Result<GitHubImportSource> {
    let source = parse_api_source_url(raw, "GitHub")?;
    let (owner, repo) = {
        let mut segments = source
            .path_segments()
            .ok_or_else(|| anyhow::anyhow!("invalid GitHub URL: repository path is missing"))?
            .filter(|segment| !segment.is_empty());
        let repo = segments
            .next_back()
            .map(|segment| segment.strip_suffix(".git").unwrap_or(segment))
            .filter(|segment| !segment.is_empty())
            .ok_or_else(|| anyhow::anyhow!("invalid GitHub URL: repository name is missing"))?;
        let owner = segments
            .next_back()
            .filter(|segment| !segment.is_empty())
            .ok_or_else(|| anyhow::anyhow!("invalid GitHub URL: repository owner is missing"))?;
        (owner.to_string(), repo.to_string())
    };

    let api_base_url = if source.host_str().is_some_and(|host| {
        host.trim_end_matches('.')
            .eq_ignore_ascii_case("github.com")
    }) {
        "https://api.github.com".to_string()
    } else {
        api_base_url(source, "/api/v3", "GitHub")?
    };

    Ok(GitHubImportSource {
        owner,
        repo,
        api_base_url,
    })
}

/// A Gitea or Forgejo repository URL — `https://host/owner/repo`, or under a
/// path prefix when the server is installed in one (`https://host/git/owner/repo`)
/// — and the `/api/v1` it answers under, which keeps that prefix.
fn parse_gitea_url(raw: &str) -> Result<GitHubImportSource> {
    let source = parse_api_source_url(raw, "Gitea")?;
    let mut segments: Vec<String> = source
        .path_segments()
        .ok_or_else(|| anyhow::anyhow!("invalid Gitea URL: repository path is missing"))?
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect();
    let repo = segments
        .pop()
        .map(|segment| segment.strip_suffix(".git").unwrap_or(&segment).to_string())
        .filter(|segment| !segment.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid Gitea URL: repository name is missing"))?;
    let owner = segments
        .pop()
        .ok_or_else(|| anyhow::anyhow!("invalid Gitea URL: repository owner is missing"))?;
    let prefix: String = segments
        .iter()
        .map(|segment| format!("/{segment}"))
        .collect();
    let api_base_url = api_base_url(source, &format!("{prefix}/api/v1"), "Gitea")?;
    Ok(GitHubImportSource {
        owner,
        repo,
        api_base_url,
    })
}

fn parse_gitlab_url(raw: &str) -> Result<GitLabImportSource> {
    let source = parse_api_source_url(raw, "GitLab")?;
    let project_path = {
        let mut segments = source
            .path_segments()
            .ok_or_else(|| anyhow::anyhow!("invalid GitLab URL: project path is missing"))?
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();
        let last = segments
            .pop()
            .map(|segment| segment.strip_suffix(".git").unwrap_or(segment))
            .filter(|segment| !segment.is_empty())
            .ok_or_else(|| anyhow::anyhow!("invalid GitLab URL: project path is missing"))?;
        segments.push(last);
        segments.join("/")
    };
    let api_base_url = api_base_url(source, "/api/v4", "GitLab")?;

    Ok(GitLabImportSource {
        project_path,
        api_base_url,
    })
}

fn parse_api_source_url(raw: &str, platform: &str) -> Result<reqwest::Url> {
    let source = reqwest::Url::parse(raw).with_context(|| format!("invalid {platform} URL"))?;
    if !matches!(source.scheme(), "http" | "https") {
        anyhow::bail!(
            "invalid {platform} URL: scheme '{}' cannot identify an HTTP API host",
            source.scheme()
        );
    }
    if source.host_str().is_none() {
        anyhow::bail!("invalid {platform} URL: host is missing");
    }
    Ok(source)
}

fn api_base_url(mut source: reqwest::Url, path: &str, platform: &str) -> Result<String> {
    source.set_username("").map_err(|()| {
        anyhow::anyhow!("invalid {platform} URL: user information cannot be removed")
    })?;
    source.set_password(None).map_err(|()| {
        anyhow::anyhow!("invalid {platform} URL: user information cannot be removed")
    })?;
    source.set_path(path);
    source.set_query(None);
    source.set_fragment(None);
    Ok(source.to_string().trim_end_matches('/').to_string())
}

#[cfg(test)]
mod import_source_url_tests {
    use super::*;

    /// card_64ae115d5bd6: a Gitea or Forgejo repository URL names its
    /// `/api/v1`, keeping the path prefix of a server installed under one.
    #[test]
    fn a_gitea_url_names_the_api_it_answers_under() {
        let plain = parse_gitea_url("https://gitea.example.com/team/widgets.git").unwrap();
        assert_eq!(
            (plain.owner.as_str(), plain.repo.as_str()),
            ("team", "widgets")
        );
        assert_eq!(plain.api_base_url, "https://gitea.example.com/api/v1");

        let prefixed = parse_gitea_url("https://example.com/git/team/widgets/").unwrap();
        assert_eq!(
            (prefixed.owner.as_str(), prefixed.repo.as_str()),
            ("team", "widgets")
        );
        assert_eq!(prefixed.api_base_url, "https://example.com/git/api/v1");

        let port = parse_gitea_url("https://codeberg.org:8443/team/widgets").unwrap();
        assert_eq!(port.api_base_url, "https://codeberg.org:8443/api/v1");
        assert!(parse_gitea_url("https://gitea.example.com/widgets").is_err());

        // No Gitea instance's sign-in can vouch for its ids: always the host.
        assert_eq!(
            SourceOrigin::gitea(&plain.api_base_url).unwrap().service,
            "gitea:gitea.example.com"
        );
        assert_eq!(
            SourceOrigin::gitea("https://codeberg.org/api/v1")
                .unwrap()
                .service,
            "gitea:codeberg.org"
        );
    }

    /// An account id names a person only on the instance that issued it, so
    /// the byline's service says which instance: the bare platform for
    /// github.com and gitlab.com — the two that sign-in can vouch for — and the
    /// host for every other (card_2a006cf365f6).
    #[test]
    fn a_source_origin_names_the_instance_its_ids_belong_to() {
        let service = |source: &str, github: bool| {
            if github {
                let api = parse_github_url(source).unwrap().api_base_url;
                SourceOrigin::github(&api).unwrap().service
            } else {
                let api = parse_gitlab_url(source).unwrap().api_base_url;
                SourceOrigin::gitlab(&api).unwrap().service
            }
        };
        assert_eq!(service("https://github.com/acme/widgets", true), "github");
        assert_eq!(
            service("https://GHE.Example.com/acme/widgets", true),
            "github:ghe.example.com"
        );
        assert_eq!(service("https://gitlab.com/acme/widgets", false), "gitlab");
        assert_eq!(
            service("https://git.example.com:8443/acme/widgets", false),
            "gitlab:git.example.com:8443"
        );
    }

    #[test]
    fn github_com_uses_the_public_api_host() {
        let source = parse_github_url("https://github.com/acme/widgets.git/")
            .expect("a GitHub repository URL");

        assert_eq!(source.owner, "acme");
        assert_eq!(source.repo, "widgets");
        assert_eq!(source.api_base_url, "https://api.github.com");
    }

    #[test]
    fn ghes_uses_the_source_origin_and_never_its_userinfo() {
        let source = parse_github_url(
            "http://git@github.acme.example:8443/acme/widgets.git?view=source#readme",
        )
        .expect("a GHES repository URL");

        assert_eq!(source.owner, "acme");
        assert_eq!(source.repo, "widgets");
        assert_eq!(
            source.api_base_url,
            "http://github.acme.example:8443/api/v3"
        );
    }

    #[test]
    fn self_hosted_gitlab_uses_the_source_origin_and_nested_project_path() {
        let source = parse_gitlab_url(
            "https://git@gitlab.acme.example:9443/teams/platform/widgets.git?ref=main#readme",
        )
        .expect("a self-hosted GitLab repository URL");

        assert_eq!(source.project_path, "teams/platform/widgets");
        assert_eq!(
            source.api_base_url,
            "https://gitlab.acme.example:9443/api/v4"
        );
    }

    #[test]
    fn gitlab_com_uses_its_v4_api() {
        let source = parse_gitlab_url("https://gitlab.com/acme/widgets")
            .expect("a GitLab.com repository URL");

        assert_eq!(source.project_path, "acme/widgets");
        assert_eq!(source.api_base_url, "https://gitlab.com/api/v4");
    }

    #[test]
    fn api_backed_imports_reject_a_non_http_source() {
        let error = parse_github_url("git://github.example/acme/widgets.git")
            .err()
            .expect("a git transport cannot identify an HTTP API endpoint");

        assert!(format!("{error:#}").contains("cannot identify an HTTP API host"));
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Date/time helpers
// ═══════════════════════════════════════════════════════════════════════

fn parse_import_datetime(
    provider: &str,
    object: &str,
    external_id: i64,
    field: &str,
    value: &str,
) -> Result<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .with_context(|| {
            format!("{provider} {object} {external_id} has invalid RFC3339 timestamp in `{field}`")
        })
}

fn parse_optional_import_datetime(
    provider: &str,
    object: &str,
    external_id: i64,
    field: &str,
    value: Option<&str>,
) -> Result<Option<chrono::DateTime<Utc>>> {
    value
        .map(|value| parse_import_datetime(provider, object, external_id, field, value))
        .transpose()
}

fn parse_required_import_datetime(
    provider: &str,
    object: &str,
    external_id: i64,
    field: &str,
    value: Option<&str>,
) -> Result<chrono::DateTime<Utc>> {
    let value = value.with_context(|| {
        format!("{provider} {object} {external_id} is missing required `{field}` timestamp")
    })?;
    parse_import_datetime(provider, object, external_id, field, value)
}

fn parse_optional_import_date(
    provider: &str,
    object: &str,
    external_id: i64,
    field: &str,
    value: Option<&str>,
) -> Result<Option<chrono::DateTime<Utc>>> {
    value
        .map(|value| {
            chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .map(|date| {
                    date.and_hms_opt(0, 0, 0)
                        .expect("midnight is a valid time")
                        .and_utc()
                })
                .with_context(|| {
                    format!(
                        "{provider} {object} {external_id} has invalid YYYY-MM-DD date in `{field}`"
                    )
                })
        })
        .transpose()
}

/// `due` when a database can keep it. Otherwise the milestone is imported
/// without it, and `stats` say so.
fn kept_due_date(
    due: Option<chrono::DateTime<Utc>>,
    milestone: &str,
    stats: &mut ImportStats,
) -> Option<chrono::DateTime<Utc>> {
    use chrono::Datelike as _;

    let due = due?;
    if (1000..=9999).contains(&due.year()) {
        return Some(due);
    }
    stats.due_dates_left_out.push(ImportedObjectFailure {
        source: milestone.to_string(),
        reason: "its due date is outside the years 1000 to 9999 and was left out",
    });
    None
}

// ═══════════════════════════════════════════════════════════════════════
// Import helpers — GitHub
// ═══════════════════════════════════════════════════════════════════════

/// The colour an imported label is stored with, or `None` once the label is
/// recorded in `labels_failed`.
///
/// GitHub sends `ff0000`, GitLab `#FF0000` (and accepts the `#f00` shorthand).
/// Whatever the source sent ends up in a `style` attribute in the browser, so it
/// goes through the same [`crate::validate_hex_color`] rule as a label created
/// through the API — a source that hands over `#0;x:1;` does not get to write
/// CSS into the target's pages. The rest of the labels still import.
fn imported_label_color(name: &str, color: &str, stats: &mut ImportStats) -> Option<String> {
    let hex = color.strip_prefix('#').unwrap_or(color);
    let hex = if hex.len() == 3 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        hex.chars().flat_map(|digit| [digit, digit]).collect()
    } else {
        hex.to_string()
    };
    match crate::validate_hex_color(&format!("#{hex}")) {
        Ok(color) => Some(color),
        Err(_) => {
            tracing::warn!(
                source = %name,
                color = ?color,
                "refused imported label colour"
            );
            stats.labels_failed.push(ImportedObjectFailure {
                source: name.to_string(),
                reason: "the label colour is not a #rrggbb hex string",
            });
            None
        }
    }
}

/// What the label or milestone `name` is to be created as, or `None` when there
/// is nothing to create: it is here already, or it is named in `failed`, because
/// cut to what the column holds it would be another one of the `listed`.
fn name_to_create<'a>(
    name: &'a str,
    listed: &[String],
    mut here: impl Iterator<Item = &'a str>,
    failed: &mut Vec<ImportedObjectFailure>,
) -> Option<Cow<'a, str>> {
    let Some(kept) = names::kept(name, listed) else {
        failed.push(ImportedObjectFailure {
            source: name.to_string(),
            reason: names::NAME_TAKEN,
        });
        return None;
    };
    (!here.any(|other| other == name || other == kept)).then_some(kept)
}

async fn import_github_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    labels: &[GitHubLabel],
    stats: &mut ImportStats,
) -> Result<usize> {
    let existing = label_ops::list_by_repo(db, repo_id).await?;
    let now = Utc::now();
    let mut count = 0;

    for gl in labels {
        let Some(name) = name_to_create(
            &gl.name,
            stats.inventory.listed_labels(),
            existing.iter().map(|label| label.name.as_str()),
            &mut stats.labels_failed,
        ) else {
            continue;
        };
        let Some(color) = imported_label_color(&gl.name, &gl.color, stats) else {
            continue;
        };
        let description = gl.description.as_deref().map(names::cut);
        let cut = [
            (matches!(name, Cow::Owned(_)), names::NAME_CUT),
            (
                matches!(description, Some(Cow::Owned(_))),
                names::DESCRIPTION_CUT,
            ),
        ];

        let model = label::ActiveModel {
            id: sea_orm::NotSet, // sea_orm NotSet via Default
            repo_id: Set(repo_id),
            name: Set(name.to_string()),
            color: Set(color),
            description: Set(description.map(Cow::into_owned)),
            created_at: Set(now),
            updated_at: Set(now),
        };

        match label_ops::create(db, model).await {
            Ok(_) => {
                count += 1;
                for (_, reason) in cut.into_iter().filter(|(was_cut, _)| *was_cut) {
                    stats.shortened.push(ImportedObjectFailure {
                        source: gl.name.clone(),
                        reason,
                    });
                }
            }
            Err(e) => stats
                .labels_failed
                .push(ImportedObjectFailure::insert_failed(
                    gl.name.clone(),
                    ImportedObject::Label,
                    &e,
                )),
        }
    }

    Ok(count)
}

/// Create the labels that `carried` have and the source's own list left out.
///
/// Gitea lets an issue carry a label of its organization, and lists only the
/// repository's. The issue names the label whole, so it is taken from there.
async fn import_unlisted_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    carried: Vec<&GitHubLabel>,
    label_map: &mut HashMap<String, i64>,
    stats: &mut ImportStats,
) -> Result<()> {
    let listed = stats.inventory.labels.get_or_insert_default();
    let mut unlisted: Vec<GitHubLabel> = Vec::new();
    for label in carried {
        if !listed.contains(&label.name) {
            listed.push(label.name.clone());
            unlisted.push(label.clone());
        }
    }
    if !unlisted.is_empty() {
        let imported = import_github_labels(db, repo_id, &unlisted, stats).await?;
        stats.labels_imported += imported;
        *label_map = load_label_map(db, repo_id).await?;
    }
    Ok(())
}

async fn import_github_milestones(
    db: &DatabaseConnection,
    repo_id: i64,
    milestones: &[GitHubMilestone],
    milestone_map: &mut HashMap<String, i64>,
    stats: &mut ImportStats,
) -> Result<usize> {
    let existing = milestone_ops::list_by_repo(db, repo_id, None).await?;
    let mut count = 0;

    for gm in milestones {
        let Some(title) = name_to_create(
            &gm.title,
            stats.inventory.listed_milestones(),
            existing.iter().map(|milestone| milestone.title.as_str()),
            &mut stats.milestones_failed,
        ) else {
            continue;
        };

        // A foreign vocabulary, so an unknown word falls back rather than
        // failing the import — but what lands in the column is named by the
        // type that owns it, not by a literal (card_09b2665584ed).
        let state = match gm.state.as_str() {
            "closed" => crate::issue::MilestoneState::Closed,
            _ => crate::issue::MilestoneState::Open,
        };

        let due_date = parse_optional_import_datetime(
            "GitHub",
            "milestone",
            gm.number,
            "due_on",
            gm.due_on.as_deref(),
        )?;
        let created_at = parse_import_datetime(
            "GitHub",
            "milestone",
            gm.number,
            "created_at",
            &gm.created_at,
        )?;
        // A Gitea milestone nobody edited has no `updated_at`; it was last
        // updated when it was created.
        let updated_at = parse_import_datetime(
            "GitHub",
            "milestone",
            gm.number,
            "updated_at",
            gm.updated_at.as_deref().unwrap_or(&gm.created_at),
        )?;

        let model = milestone::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo_id),
            title: Set(title.to_string()),
            description: Set(gm.description.clone()),
            state: Set(state.as_str().to_string()),
            due_date: Set(kept_due_date(due_date, &gm.title, stats).map(Into::into)),
            created_at: Set(created_at),
            updated_at: Set(updated_at),
        };

        match milestone_ops::create(db, model).await {
            Ok(ms) => {
                milestone_map.insert(ms.title, ms.id);
                count += 1;
                if matches!(title, Cow::Owned(_)) {
                    stats.shortened.push(ImportedObjectFailure {
                        source: gm.title.clone(),
                        reason: names::NAME_CUT,
                    });
                }
            }
            Err(e) => stats
                .milestones_failed
                .push(ImportedObjectFailure::insert_failed(
                    gm.title.clone(),
                    ImportedObject::Milestone,
                    &e,
                )),
        }
    }

    Ok(count)
}

#[allow(clippy::too_many_arguments)]
async fn import_github_issue(
    db: &DatabaseConnection,
    repo_id: i64,
    _target_owner: &str,
    _target_name: &str,
    issue: &GitHubIssue,
    comments: &[GitHubComment],
    author_id: i64,
    origin: &SourceOrigin,
    milestone_map: &HashMap<String, i64>,
    label_map: Option<&HashMap<String, i64>>,
    stats: &mut ImportStats,
) -> Result<()> {
    // Collect label names
    let label_names: Vec<String> = issue.labels.iter().map(|l| l.name.clone()).collect();
    let label_ids = resolve_imported_label_ids(label_map, &label_names, stats)?;

    // Resolve milestone
    let milestone_id = issue
        .milestone
        .as_ref()
        .and_then(|m| names::id_of(milestone_map, &m.title, stats.inventory.listed_milestones()));

    let created_at = parse_import_datetime(
        "GitHub",
        "issue",
        issue.number,
        "created_at",
        &issue.created_at,
    )?;
    let updated_at = parse_import_datetime(
        "GitHub",
        "issue",
        issue.number,
        "updated_at",
        &issue.updated_at,
    )?;
    let closed_at = parse_optional_import_datetime(
        "GitHub",
        "issue",
        issue.number,
        "closed_at",
        issue.closed_at.as_deref(),
    )?;
    let comment_timestamps = comments
        .iter()
        .map(|comment| {
            Ok((
                parse_import_datetime(
                    "GitHub",
                    "issue comment",
                    comment.id,
                    "created_at",
                    &comment.created_at,
                )?,
                parse_import_datetime(
                    "GitHub",
                    "issue comment",
                    comment.id,
                    "updated_at",
                    &comment.updated_at,
                )?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let state = if issue.state == "closed" {
        "closed"
    } else {
        "open"
    };

    let byline = OriginalAuthor::github(origin, issue.user.as_ref());
    let titled = Titled::new(&issue.title, issue.body.as_deref());
    let model = issue::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        // Filled in by the insert, which keeps the number of the source.
        number: sea_orm::NotSet,
        title: Set(titled.title),
        body: Set(titled.text),
        state: Set(state.to_string()),
        author_id: Set(author_id),
        assignee_id: Set(None),
        milestone_id: Set(milestone_id),
        created_at: Set(created_at),
        updated_at: Set(updated_at),
        closed_at: Set(closed_at),
        deleted_at: Set(None),
        original_author: Set(byline.login.clone()),
        original_author_id: Set(byline.id),
        original_service: Set(byline.service.clone()),
        closed_by_pull_id: sea_orm::NotSet,
    };

    let rows: Vec<_> = comments
        .iter()
        .zip(comment_timestamps)
        .map(|(comment, (created_at, updated_at))| {
            let byline = OriginalAuthor::github(origin, comment.user.as_ref());
            issue_comment::ActiveModel {
                id: sea_orm::NotSet,
                issue_id: sea_orm::NotSet,
                author_id: Set(author_id),
                body: Set(comment.body.clone().unwrap_or_default()),
                created_at: Set(created_at),
                updated_at: Set(updated_at),
                original_author: Set(byline.login),
                original_author_id: Set(byline.id),
                original_service: Set(byline.service),
            }
        })
        .collect();
    let written_on_it = rows.len();
    let written = objects::write_issue(
        db,
        &origin.source(repo_id),
        &NewIssue {
            number: issue.number,
            row: model,
            label_ids,
            people: vec![(
                ASSIGNEE_ROLE,
                issue
                    .assignees
                    .iter()
                    .map(|user| OriginalAuthor::github(origin, Some(user)))
                    .collect(),
            )],
            comments: rows,
        },
    )
    .await;
    let written = named_if_refused(
        written,
        format!("issue #{}", issue.number),
        ImportedObject::Issue,
        &mut stats.issues_failed,
    )?;
    if written.is_none() {
        stats.inventory.refused_issues.push(issue.number);
        return Ok(());
    }
    note_shortened(stats, format!("issue #{}", issue.number), titled.shortened);
    stats.issues_imported += 1;
    stats.issue_comments_imported += written_on_it;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
/// Everything the source says was written on one pull request: its
/// conversation, its reviews, and the comments on lines of its diff.
#[derive(Clone, Copy)]
struct PullRequestThread<'a> {
    comments: &'a [GitHubComment],
    reviews: &'a [GitHubReview],
    review_comments: &'a [GitHubReviewComment],
    /// Which spelling `review_comments` place themselves in.
    dialect: ApiDialect,
}

/// [`import_github_pr_with_review_comments`] for a pull request without
/// comments on its diff lines.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn import_github_pr(
    db: &DatabaseConnection,
    repo_id: i64,
    pr: &GitHubPR,
    comments: &[GitHubComment],
    reviews: &[GitHubReview],
    author_id: i64,
    origin: &SourceOrigin,
    milestone_map: &HashMap<String, i64>,
    stats: &mut ImportStats,
) -> Result<()> {
    import_github_pr_with_review_comments(
        db,
        repo_id,
        pr,
        PullRequestThread {
            comments,
            reviews,
            review_comments: &[],
            dialect: ApiDialect::GitHub,
        },
        author_id,
        origin,
        milestone_map,
        None,
        stats,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn import_github_pr_with_review_comments(
    db: &DatabaseConnection,
    repo_id: i64,
    pr: &GitHubPR,
    thread: PullRequestThread<'_>,
    author_id: i64,
    origin: &SourceOrigin,
    milestone_map: &HashMap<String, i64>,
    label_map: Option<&HashMap<String, i64>>,
    stats: &mut ImportStats,
) -> Result<()> {
    let PullRequestThread {
        comments, reviews, ..
    } = thread;
    let called = format!("pull request #{}", pr.number);
    let Some(refs) = SourceRefs::of_github(pr) else {
        refuse_unreadable(called, pr.number, stats);
        return Ok(());
    };
    let label_names: Vec<String> = pr.labels.iter().map(|l| l.name.clone()).collect();
    let label_ids = resolve_imported_label_ids(label_map, &label_names, stats)?;

    let milestone_id = pr
        .milestone
        .as_ref()
        .and_then(|m| names::id_of(milestone_map, &m.title, stats.inventory.listed_milestones()));

    let state = if pr.is_merged() {
        "merged"
    } else if pr.state == "closed" {
        "closed"
    } else {
        "open"
    };

    let created_at = parse_import_datetime(
        "GitHub",
        "pull request",
        pr.number,
        "created_at",
        &pr.created_at,
    )?;
    let updated_at = parse_import_datetime(
        "GitHub",
        "pull request",
        pr.number,
        "updated_at",
        &pr.updated_at,
    )?;
    let closed_at = parse_optional_import_datetime(
        "GitHub",
        "pull request",
        pr.number,
        "closed_at",
        pr.closed_at.as_deref(),
    )?;
    let merged_at = parse_optional_import_datetime(
        "GitHub",
        "pull request",
        pr.number,
        "merged_at",
        pr.merged_at.as_deref(),
    )?;
    let comment_timestamps = comments
        .iter()
        .map(|comment| {
            Ok((
                parse_import_datetime(
                    "GitHub",
                    "pull request comment",
                    comment.id,
                    "created_at",
                    &comment.created_at,
                )?,
                parse_import_datetime(
                    "GitHub",
                    "pull request comment",
                    comment.id,
                    "updated_at",
                    &comment.updated_at,
                )?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    // What the source gives in a form nothing can be stored from.
    let mut reviews_left_out = Vec::new();
    let mut comments_left_out = Vec::new();
    let review_timestamps: Vec<Option<chrono::DateTime<Utc>>> = reviews
        .iter()
        .map(|review| {
            // An unsubmitted draft belongs to whoever is writing it and is not
            // a review yet; GitHub only shows it to the token's own account.
            // Gitea's `REQUEST_REVIEW` is a request for a review, not one.
            if review.state == "PENDING" || review.state == "REQUEST_REVIEW" {
                return None;
            }
            match parse_required_import_datetime(
                "GitHub",
                "pull request review",
                review.id,
                "submitted_at",
                review.submitted_at.as_deref(),
            ) {
                Ok(timestamp) => Some(timestamp),
                Err(error) => {
                    tracing::warn!(
                        provider = "GitHub",
                        object = "pull request review",
                        external_id = review.id,
                        field = "submitted_at",
                        error = %format!("{error:#}"),
                        "skipping imported object with invalid required timestamp"
                    );
                    reviews_left_out.push(ImportedObjectFailure {
                        source: format!("pull request #{} review {}", pr.number, review.id),
                        reason: "the review has no valid submission time",
                    });
                    None
                }
            }
        })
        .collect();

    let byline = OriginalAuthor::github(origin, pr.user.as_ref());
    let titled = Titled::new(&pr.title, pr.body.as_deref());
    let model = rg_db::entities::pull_request::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        // Filled in by the insert, which keeps the number of the source.
        number: sea_orm::NotSet,
        title: Set(titled.title),
        body: Set(titled.text),
        state: Set(state.to_string()),
        is_draft: Set(pr.draft),
        auto_merge_enabled: Set(false),
        auto_merge_strategy: Set(None),
        auto_merge_enabled_by_id: Set(None),
        auto_merge_enabled_at: Set(None),
        author_id: Set(author_id),
        reviewer_id: sea_orm::NotSet,
        head_branch: Set(pr.head.ref_name.clone()),
        base_branch: Set(refs.base_branch),
        head_sha: Set(refs.head_sha),
        merge_strategy: Set(None),
        // What a pull request that is no longer open is diffed between: the
        // base it was measured against on GitHub, and for a merged one the
        // commit it became (card_95b947a371fc). An open one reads its branches.
        merge_commit_sha: Set(refs.merge_commit_sha),
        base_sha: Set(refs.base_sha.filter(|_| state != "open")),
        head_repo_id: Set(None),
        head_is_external: Set(SourceHead::from(pr).external),
        ci_approved_sha: Set(None),
        ci_approved_by: Set(None),
        ci_approved_at: Set(None),
        milestone_id: Set(milestone_id),
        labels: sea_orm::NotSet,
        created_at: Set(created_at),
        updated_at: Set(updated_at),
        closed_at: Set(closed_at),
        merged_at: Set(merged_at),
        original_author: Set(byline.login.clone()),
        original_author_id: Set(byline.id),
        original_service: Set(byline.service.clone()),
        closing_issues: sea_orm::NotSet,
    };

    // The pull request's conversation. ForgeKeep has no comment table for
    // pull requests; a comment-only review is how its own UI and API record
    // one. These used to go into `issue_comments` with the pull request's id
    // as `issue_id`, which is an id from a different table: they showed up
    // under whichever issue, in whichever repository, happened to share it.
    let mut rows: Vec<_> = comments
        .iter()
        .zip(comment_timestamps)
        .map(|(comment, (created_at, _updated_at))| {
            comment_review(
                repo_id,
                author_id,
                OriginalAuthor::github(origin, comment.user.as_ref()),
                Some(comment.body.clone().unwrap_or_default()),
                created_at,
            )
        })
        .collect();
    let conversation = rows.len();

    // The reviews, keeping which row each source one is: the comments on diff
    // lines are written under them.
    let mut review_rows: HashMap<i64, usize> = HashMap::new();
    for (review, submitted_at) in reviews.iter().zip(review_timestamps) {
        let Some(submitted_at) = submitted_at else {
            continue;
        };
        let action = match review.state.as_str() {
            "APPROVED" => "approve",
            // GitHub's spelling, then Gitea's.
            "CHANGES_REQUESTED" | "REQUEST_CHANGES" => "request_changes",
            "COMMENTED" | "COMMENT" => "comment",
            "DISMISSED" => "dismiss",
            _ => "comment",
        };

        // GitHub reports a withdrawn review as `DISMISSED` and does not say
        // which verdict it used to be, so the imported row keeps `"dismiss"`
        // as its action and carries the stamp as well. Both halves say the
        // same thing to `current_approvers` — this authorizes nothing —
        // which is the only safe reading of a verdict we cannot reconstruct
        // (card_dc0f5d58e5f4).
        let dismissed_at = (action == "dismiss").then_some(submitted_at);

        review_rows.insert(review.id, rows.len());
        rows.push(pr_review::ActiveModel {
            action: Set(action.to_string()),
            dismissed_at: Set(dismissed_at),
            ..comment_review(
                repo_id,
                author_id,
                OriginalAuthor::github(origin, review.user.as_ref()),
                review.body.clone(),
                submitted_at,
            )
        });
    }
    let verdicts = rows.len() - conversation;

    let line_comments = github_line_comments(
        repo_id,
        pr.number,
        thread,
        &review_rows,
        author_id,
        origin,
        &mut rows,
        &mut comments_left_out,
    );
    let on_lines = line_comments.len();

    let people = |users: &[crate::import::github_client::GitHubUser]| {
        users
            .iter()
            .map(|user| OriginalAuthor::github(origin, Some(user)))
            .collect::<Vec<_>>()
    };
    let written = objects::write_pull_request(
        db,
        &origin.source(repo_id),
        &NewPullRequest {
            number: pr.number,
            row: model,
            label_ids,
            people: vec![
                (ASSIGNEE_ROLE, people(&pr.assignees)),
                (REQUESTED_REVIEWER_ROLE, people(&pr.requested_reviewers)),
            ],
            reviews: rows,
            line_comments,
            complete: reviews_left_out.is_empty() && comments_left_out.is_empty(),
        },
    )
    .await;
    let written = named_if_refused(
        written,
        called.clone(),
        ImportedObject::PullRequest,
        &mut stats.prs_failed,
    )?;
    if written.is_none() {
        stats.inventory.refused_pull_requests.push(pr.number);
        return Ok(());
    }
    note_shortened(stats, called, titled.shortened);
    stats.prs_imported += 1;
    stats.pr_comments_imported += conversation;
    stats.pr_reviews_imported += verdicts;
    stats.pr_review_comments_imported += on_lines;
    stats.pr_reviews_failed.extend(reviews_left_out);
    stats.comments_failed.extend(comments_left_out);

    Ok(())
}

/// Name a pull request whose branches or commits are not what their names say.
fn refuse_unreadable(called: String, number: i64, stats: &mut ImportStats) {
    tracing::warn!(source = %called, "its source names a branch or a commit git could not have");
    stats.prs_failed.push(ImportedObjectFailure {
        source: called,
        reason: source_refs::UNREADABLE,
    });
    stats.inventory.refused_pull_requests.push(number);
}

/// The comments on lines of a pull request's diff, each under the review it was
/// written in, placed by path, line and side on the commit the line is counted
/// in (card_f6c67a05c6b0).
///
/// They are where most of a code review is: the reviews alone carry a verdict
/// and a summary, and a pull request moved without these reads as approved
/// without a word on the code. A comment whose review is not among
/// `review_rows` — its submission time was unreadable — gets a comment-only
/// review of its own, added to `reviews`, rather than being dropped; one in an
/// unsubmitted draft is not written, as the draft is not. A reply keeps its
/// thread: the source lists comments oldest first, so the comment it answers
/// is already written when it is. Gitea names no comment a reply answers; it
/// shows the comments on one line of one side as one conversation, so that is
/// how its replies are threaded here (card_9b59c352384c).
#[allow(clippy::too_many_arguments)]
fn github_line_comments(
    repo_id: i64,
    pr_number: i64,
    thread: PullRequestThread<'_>,
    review_rows: &HashMap<i64, usize>,
    author_id: i64,
    origin: &SourceOrigin,
    reviews: &mut Vec<pr_review::ActiveModel>,
    left_out: &mut Vec<ImportedObjectFailure>,
) -> Vec<NewLineComment> {
    let drafts = thread
        .reviews
        .iter()
        .filter(|review| review.state == "PENDING")
        .map(|review| review.id)
        .collect::<HashSet<_>>();
    let mut ordered = thread.review_comments.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|comment| comment.id);
    let mut rows: Vec<NewLineComment> = Vec::new();
    let mut written: HashMap<i64, usize> = HashMap::new();
    // Gitea's conversations: the first comment written on a line of a side.
    let mut conversations: HashMap<(String, i64, &'static str), usize> = HashMap::new();
    for comment in ordered {
        if comment
            .pull_request_review_id
            .is_some_and(|review| drafts.contains(&review))
        {
            continue;
        }
        let mut refuse = |reason: &'static str| {
            left_out.push(ImportedObjectFailure {
                source: format!("pull request #{pr_number} review comment {}", comment.id),
                reason,
            })
        };
        let parsed = parse_import_datetime(
            "GitHub",
            "pull request review comment",
            comment.id,
            "created_at",
            &comment.created_at,
        )
        .and_then(|created| {
            Ok((
                created,
                parse_import_datetime(
                    "GitHub",
                    "pull request review comment",
                    comment.id,
                    "updated_at",
                    &comment.updated_at,
                )?,
            ))
        });
        let Ok((created_at, updated_at)) = parsed else {
            refuse("the comment has no valid time it was written at");
            continue;
        };
        if comment.path.is_empty() {
            refuse("the comment names no file of the diff");
            continue;
        }
        let review = match comment
            .pull_request_review_id
            .and_then(|review| review_rows.get(&review))
        {
            Some(review) => *review,
            None => {
                reviews.push(comment_review(
                    repo_id,
                    author_id,
                    OriginalAuthor::github(origin, comment.user.as_ref()),
                    None,
                    created_at,
                ));
                reviews.len() - 1
            }
        };
        let placement = comment.placement(thread.dialect);
        let conversation = placement
            .line
            .map(|line| (comment.path.clone(), line, placement.side));
        let reply_to = match thread.dialect {
            ApiDialect::GitHub => comment
                .in_reply_to_id
                .and_then(|answered| written.get(&answered).copied()),
            ApiDialect::Gitea => conversation
                .as_ref()
                .and_then(|key| conversations.get(key).copied()),
        };
        written.insert(comment.id, rows.len());
        if let Some(key) = conversation {
            conversations.entry(key).or_insert(rows.len());
        }
        rows.push(NewLineComment {
            review,
            reply_to,
            row: review_comment::ActiveModel {
                id: sea_orm::NotSet,
                review_id: sea_orm::NotSet,
                pr_id: sea_orm::NotSet,
                author_id: Set(author_id),
                path: Set(comment.path.clone()),
                // GitHub's own, deprecated diff offset; Gitea's `position` is a
                // line number and is already in `line`.
                position: Set(match thread.dialect {
                    ApiDialect::GitHub => comment.position,
                    ApiDialect::Gitea => None,
                }),
                line: Set(placement.line),
                start_line: Set(placement.start_line),
                side: Set(Some(placement.side.to_string())),
                start_side: Set(placement.start_side.map(str::to_string)),
                body: Set(comment.body.clone().unwrap_or_default()),
                suggestion: Set(None),
                suggestion_applied_at: Set(None),
                suggestion_applied_by_id: Set(None),
                suggestion_commit_sha: Set(None),
                commit_id: Set(source_refs::readable_commit(placement.commit_id.as_deref())),
                commit_named: Set(false),
                reply_to_id: sea_orm::NotSet,
                resolved_at: Set(None),
                resolved_by_id: Set(None),
                created_at: Set(created_at),
                updated_at: Set(updated_at),
            },
        });
    }
    rows
}

/// Count a GitLab merge request's notes into the source's listing: a thread on
/// the diff is comments on lines, every other note a comment of the
/// conversation. System notes are counted with the comments, as skipped.
fn count_gitlab_mr_threads(
    inventory: &mut crate::import::receipt::SourceInventory,
    discussions: &[GitLabDiscussion],
) {
    for discussion in discussions {
        let system = discussion.notes.iter().filter(|note| note.system).count();
        let written = discussion.notes.len() - system;
        *inventory.comments.get_or_insert(0) += system;
        if gitlab_thread_position(discussion).is_some() {
            *inventory.review_comments.get_or_insert(0) += written;
        } else {
            *inventory.comments.get_or_insert(0) += written;
        }
    }
}

/// The thread a GitLab merge request note belongs to is on the diff when one
/// of its notes says where: the place of the comment that opened it.
fn gitlab_thread_position(
    discussion: &GitLabDiscussion,
) -> Option<&crate::import::gitlab_client::GitLabNotePosition> {
    discussion
        .notes
        .iter()
        .find_map(|note| note.position.as_ref())
}

/// The row of a comment-only review — no verdict, no commit — under `original`'s
/// byline. It gets its `pr_id` when the pull request it is on is written.
fn comment_review(
    repo_id: i64,
    author_id: i64,
    original: OriginalAuthor,
    body: Option<String>,
    created_at: chrono::DateTime<Utc>,
) -> pr_review::ActiveModel {
    pr_review::ActiveModel {
        id: sea_orm::NotSet,
        pr_id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        reviewer_id: Set(author_id),
        action: Set("comment".to_string()),
        body: Set(body),
        commit_id: Set(None),
        created_at: Set(created_at),
        dismissed_at: Set(None),
        dismissed_by: Set(None),
        original_author: Set(original.login),
        original_author_id: Set(original.id),
        original_service: Set(original.service),
    }
}

/// The role of a person an imported issue or pull request was assigned to.
const ASSIGNEE_ROLE: &str = "assignee";
/// The role of a person whose review an imported pull request asked for.
const REQUESTED_REVIEWER_ROLE: &str = "requested_reviewer";

/// The source's releases, each with the date its source published it on, in
/// the order the import creates them: oldest first (card_68e006f5a39c).
///
/// Every source lists releases newest first. Created in that order and dated
/// by the import, the newest release got the earliest `created_at` and the
/// lowest id, and the release list — newest `created_at` first, then highest
/// id — showed the oldest release on top. The source's dates order the list
/// by themselves; creating oldest first keeps the id tie-break agreeing with
/// them when two releases share a second.
///
/// `dates` names a release's provider, tag, publication date and creation
/// date; the publication date wins when there is one. A release whose date
/// does not parse is not created at a date made up here — it is named in
/// `stats.releases_failed`.
fn oldest_first<'r, R>(
    releases: &'r [R],
    stats: &mut ImportStats,
    dates: impl Fn(&'r R) -> (&'static str, &'r str, Option<&'r str>, &'r str),
) -> Vec<(chrono::DateTime<Utc>, &'r R)> {
    let mut dated = Vec::with_capacity(releases.len());
    for release in releases.iter().rev() {
        let (provider, tag, published_at, created_at) = dates(release);
        let (field, value) = match published_at {
            Some(published_at) => ("published_at", published_at),
            None => ("created_at", created_at),
        };
        match chrono::DateTime::parse_from_rfc3339(value) {
            Ok(date) => dated.push((date.with_timezone(&Utc), release)),
            Err(error) => {
                tracing::warn!(
                    provider,
                    tag,
                    field,
                    value,
                    %error,
                    "an imported release has a date that does not parse"
                );
                stats.releases_failed.push(ReleaseImportFailure {
                    tag_name: tag.to_string(),
                    reason: "the source gave the release a date that is not a valid timestamp",
                });
            }
        }
    }
    // Stable: releases of one second keep the reversed source order.
    dated.sort_by_key(|(date, _)| *date);
    dated
}

/// A GitLab release's notes with the links it keeps as links listed under
/// them, so the release still offers what its author attached
/// (card_aafa0452e8fd). Notes that would grow past what a release body holds
/// stay as they were; the links are named in the import's stats either way.
fn with_kept_links(
    description: Option<&str>,
    kept: &[&crate::import::gitlab_client::GitLabReleaseLink],
) -> Option<String> {
    let lines: Vec<String> = kept
        .iter()
        .filter_map(|link| {
            // The serialized URL has its spaces and angle brackets escaped,
            // so it cannot close the `<…>` it is written in.
            let url = reqwest::Url::parse(&link.url)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))?;
            let text: String = link
                .name
                .chars()
                .flat_map(|c| match c {
                    '\\' | '[' | ']' => vec!['\\', c],
                    '\r' | '\n' => vec![' '],
                    _ => vec![c],
                })
                .collect();
            Some(format!("- [{text}](<{url}>)"))
        })
        .collect();
    if lines.is_empty() {
        return description.map(str::to_owned);
    }
    let section = format!("**Links on GitLab:**\n\n{}", lines.join("\n"));
    let body = match description.filter(|notes| !notes.trim().is_empty()) {
        Some(notes) => format!("{notes}\n\n{section}"),
        None => section,
    };
    if body.chars().count() > crate::text_limits::MAX_BODY_CHARS {
        return description.map(str::to_owned);
    }
    Some(body)
}

/// What an import has yet to do about one release of its source.
enum ReleaseStep {
    /// An earlier import brought it, files and all.
    Done,
    /// It is here as the release `local_id`, without the files of it that are
    /// not in `stored`.
    Files {
        record: i64,
        local_id: i64,
        stored: HashSet<String>,
    },
    Write,
}

impl ReleaseStep {
    async fn of(db: &DatabaseConnection, here: &Brought, source_id: &str) -> Result<Self> {
        let Some(record) = here.get(source_id) else {
            return Ok(Self::Write);
        };
        let (false, Some(local_id)) = (record.complete, record.local_id) else {
            return Ok(Self::Done);
        };
        let stored = rg_db::ops::release_ops::list_assets(db, local_id)
            .await?
            .into_iter()
            .map(|asset| asset.filename)
            .collect();
        Ok(Self::Files {
            record: record.id,
            local_id,
            stored,
        })
    }
}

/// What a release is called: by its tag when nobody named it.
fn release_title<'r>(name: Option<&'r str>, tag_name: &'r str) -> &'r str {
    name.filter(|name| !name.trim().is_empty())
        .unwrap_or(tag_name)
}

/// Write one release and tell the repository's webhooks. `None` when it was
/// refused, which is named in `stats`.
async fn write_release(
    db: &DatabaseConnection,
    source: &SourceRepository<'_>,
    source_id: &str,
    row: Result<rg_db::entities::release::ActiveModel>,
    (tag_name, has_files): (&str, bool),
    original: OriginalAuthor,
    stats: &mut ImportStats,
) -> Option<(i64, i64)> {
    let written = match row {
        Ok(mut row) => {
            row.original_author = Set(original.login);
            row.original_author_id = Set(original.id);
            row.original_service = Set(original.service);
            let new = NewRelease {
                source_id,
                row,
                complete: !has_files,
            };
            objects::write_release(db, source, &new).await
        }
        Err(refused) => Err(refused),
    };
    match written {
        Ok((record, created)) => {
            crate::release::service::announce_created(&db.owned(), &created, created.author_id)
                .await;
            Some((record, created.id))
        }
        Err(error) => {
            tracing::warn!(tag = %tag_name, error = %format!("{error:#}"), "failed to import release");
            let error = if rg_db::is_unique_violation_anyhow(&error) {
                crate::release::service::tag_already_released(tag_name)
            } else {
                error
            };
            stats.releases_failed.push(ReleaseImportFailure {
                tag_name: tag_name.to_string(),
                reason: release_failure_reason(tag_name, &error),
            });
            stats.inventory.refused_releases.push(tag_name.to_string());
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn import_github_releases(
    db: &DatabaseConnection,
    repo_id: i64,
    importer: Importer,
    origin: &SourceOrigin,
    releases: &[GitHubRelease],
    assets: &mut crate::import::release_assets::ReleaseAssetFetcher<'_>,
    stats: &mut ImportStats,
) -> Result<usize> {
    let mut count = 0;
    let source = origin.source(repo_id);
    let here = Brought::read(db, &source, ObjectKind::Release).await?;

    // GitHub dates `created_at` by the commit the tag points at, not by the
    // release; a draft has no `published_at` yet.
    let releases = oldest_first(releases, stats, |release| {
        (
            "GitHub",
            release.tag_name.as_str(),
            release.published_at.as_deref(),
            release.created_at.as_str(),
        )
    });
    for (published_at, release) in releases {
        importer_stands(db, importer, Some(repo_id)).await?;
        let title = release_title(release.name.as_deref(), &release.tag_name);
        let is_draft = release.draft;
        let is_prerelease = release.prerelease;

        let source_id = release.id.to_string();
        let (record, release_id, files) = match ReleaseStep::of(db, &here, &source_id).await? {
            ReleaseStep::Done => {
                stats.releases_already_here += 1;
                continue;
            }
            ReleaseStep::Files {
                record,
                local_id,
                stored,
            } => {
                stats.releases_already_here += 1;
                let missing: Vec<_> = release
                    .assets
                    .iter()
                    .filter(|asset| !stored.contains(&asset.name))
                    .cloned()
                    .collect();
                (record, local_id, missing)
            }
            ReleaseStep::Write => {
                let titled = Titled::release(title, release.body.as_deref());
                let row = crate::release::service::release_row(
                    repo_id,
                    importer.account_id(),
                    &release.tag_name,
                    &titled.title,
                    titled.text.as_deref(),
                    &release.tag_name, // target_commitish defaults to tag
                    is_draft,
                    is_prerelease,
                    published_at,
                );
                let Some((record, release_id)) = write_release(
                    db,
                    &source,
                    &source_id,
                    row,
                    (&release.tag_name, !release.assets.is_empty()),
                    OriginalAuthor::github(origin, release.author.as_ref()),
                    stats,
                )
                .await
                else {
                    continue;
                };
                count += 1;
                let called = format!("release {}", release.tag_name);
                note_shortened(stats, called, titled.shortened);
                (record, release_id, release.assets.clone())
            }
        };
        let failed = stats.release_assets_failed.len();
        assets
            .import(release_id, &release.tag_name, &files, stats)
            .await?;
        if stats.release_assets_failed.len() == failed {
            imported_object_ops::finish(db, record, release_id, true).await?;
        }
    }

    Ok(count)
}

// ═══════════════════════════════════════════════════════════════════════
// Import helpers — GitLab
// ═══════════════════════════════════════════════════════════════════════

async fn import_gitlab_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    labels: &[GitLabLabel],
    stats: &mut ImportStats,
) -> Result<usize> {
    let existing = label_ops::list_by_repo(db, repo_id).await?;
    let now = Utc::now();
    let mut count = 0;

    for gl in labels {
        let Some(name) = name_to_create(
            &gl.name,
            stats.inventory.listed_labels(),
            existing.iter().map(|label| label.name.as_str()),
            &mut stats.labels_failed,
        ) else {
            continue;
        };
        let Some(color) = imported_label_color(&gl.name, &gl.color, stats) else {
            continue;
        };
        let description = gl.description.as_deref().map(names::cut);
        let cut = [
            (matches!(name, Cow::Owned(_)), names::NAME_CUT),
            (
                matches!(description, Some(Cow::Owned(_))),
                names::DESCRIPTION_CUT,
            ),
        ];

        let model = label::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo_id),
            name: Set(name.to_string()),
            color: Set(color),
            description: Set(description.map(Cow::into_owned)),
            created_at: Set(now),
            updated_at: Set(now),
        };

        match label_ops::create(db, model).await {
            Ok(_) => {
                count += 1;
                for (_, reason) in cut.into_iter().filter(|(was_cut, _)| *was_cut) {
                    stats.shortened.push(ImportedObjectFailure {
                        source: gl.name.clone(),
                        reason,
                    });
                }
            }
            Err(e) => stats
                .labels_failed
                .push(ImportedObjectFailure::insert_failed(
                    gl.name.clone(),
                    ImportedObject::Label,
                    &e,
                )),
        }
    }

    Ok(count)
}

async fn import_gitlab_milestones(
    db: &DatabaseConnection,
    repo_id: i64,
    milestones: &[GitLabMilestone],
    milestone_map: &mut HashMap<String, i64>,
    stats: &mut ImportStats,
) -> Result<usize> {
    let existing = milestone_ops::list_by_repo(db, repo_id, None).await?;
    let mut count = 0;

    for gm in milestones {
        let Some(title) = name_to_create(
            &gm.title,
            stats.inventory.listed_milestones(),
            existing.iter().map(|milestone| milestone.title.as_str()),
            &mut stats.milestones_failed,
        ) else {
            continue;
        };

        // GitLab uses "active" instead of "open"; same fallback rule as the
        // GitHub importer above.
        let state = match gm.state.as_str() {
            "closed" => crate::issue::MilestoneState::Closed,
            _ => crate::issue::MilestoneState::Open,
        };

        let due_date = parse_optional_import_date(
            "GitLab",
            "milestone",
            gm.id,
            "due_date",
            gm.due_date.as_deref(),
        )?;
        let created_at =
            parse_import_datetime("GitLab", "milestone", gm.id, "created_at", &gm.created_at)?;
        let updated_at =
            parse_import_datetime("GitLab", "milestone", gm.id, "updated_at", &gm.updated_at)?;

        let model = milestone::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo_id),
            title: Set(title.to_string()),
            description: Set(gm.description.clone()),
            state: Set(state.as_str().to_string()),
            due_date: Set(kept_due_date(due_date, &gm.title, stats).map(Into::into)),
            created_at: Set(created_at),
            updated_at: Set(updated_at),
        };

        match milestone_ops::create(db, model).await {
            Ok(ms) => {
                milestone_map.insert(ms.title, ms.id);
                count += 1;
                if matches!(title, Cow::Owned(_)) {
                    stats.shortened.push(ImportedObjectFailure {
                        source: gm.title.clone(),
                        reason: names::NAME_CUT,
                    });
                }
            }
            Err(e) => stats
                .milestones_failed
                .push(ImportedObjectFailure::insert_failed(
                    gm.title.clone(),
                    ImportedObject::Milestone,
                    &e,
                )),
        }
    }

    Ok(count)
}

#[allow(clippy::too_many_arguments)]
async fn import_gitlab_issue(
    db: &DatabaseConnection,
    repo_id: i64,
    _target_owner: &str,
    _target_name: &str,
    issue: &GitLabIssue,
    notes: &[GitLabNote],
    author_id: i64,
    origin: &SourceOrigin,
    milestone_map: &HashMap<String, i64>,
    label_map: Option<&HashMap<String, i64>>,
    stats: &mut ImportStats,
) -> Result<()> {
    // GitLab labels are plain strings.
    let label_ids = resolve_imported_label_ids(label_map, &issue.labels, stats)?;

    let milestone_id = issue
        .milestone
        .as_ref()
        .and_then(|m| names::id_of(milestone_map, &m.title, stats.inventory.listed_milestones()));

    let state = if issue.state == "closed" {
        "closed"
    } else {
        "open"
    };

    let created_at =
        parse_import_datetime("GitLab", "issue", issue.id, "created_at", &issue.created_at)?;
    let updated_at =
        parse_import_datetime("GitLab", "issue", issue.id, "updated_at", &issue.updated_at)?;
    let closed_at = parse_optional_import_datetime(
        "GitLab",
        "issue",
        issue.id,
        "closed_at",
        issue.closed_at.as_deref(),
    )?;
    let note_timestamps = notes
        .iter()
        .filter(|note| !note.system)
        .map(|note| {
            Ok((
                parse_import_datetime(
                    "GitLab",
                    "issue note",
                    note.id,
                    "created_at",
                    &note.created_at,
                )?,
                parse_import_datetime(
                    "GitLab",
                    "issue note",
                    note.id,
                    "updated_at",
                    &note.updated_at,
                )?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;

    let byline = OriginalAuthor::gitlab(origin, issue.author.as_ref());
    let titled = Titled::new(&issue.title, issue.description.as_deref());
    let model = issue::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        // Filled in by the insert, which keeps the number of the source.
        number: sea_orm::NotSet,
        title: Set(titled.title),
        body: Set(titled.text),
        state: Set(state.to_string()),
        author_id: Set(author_id),
        assignee_id: Set(None),
        milestone_id: Set(milestone_id),
        created_at: Set(created_at),
        updated_at: Set(updated_at),
        closed_at: Set(closed_at),
        deleted_at: Set(None),
        original_author: Set(byline.login.clone()),
        original_author_id: Set(byline.id),
        original_service: Set(byline.service.clone()),
        closed_by_pull_id: sea_orm::NotSet,
    };

    // Notes, without the system ones.
    let rows: Vec<_> = notes
        .iter()
        .filter(|note| !note.system)
        .zip(note_timestamps)
        .map(|(note, (created_at, updated_at))| {
            let byline = OriginalAuthor::gitlab(origin, note.author.as_ref());
            issue_comment::ActiveModel {
                id: sea_orm::NotSet,
                issue_id: sea_orm::NotSet,
                author_id: Set(author_id),
                body: Set(note.body.clone().unwrap_or_default()),
                created_at: Set(created_at),
                updated_at: Set(updated_at),
                original_author: Set(byline.login),
                original_author_id: Set(byline.id),
                original_service: Set(byline.service),
            }
        })
        .collect();
    let written_on_it = rows.len();
    let written = objects::write_issue(
        db,
        &origin.source(repo_id),
        &NewIssue {
            number: issue.iid,
            row: model,
            label_ids,
            people: vec![(
                ASSIGNEE_ROLE,
                issue
                    .assignees
                    .iter()
                    .map(|user| OriginalAuthor::gitlab(origin, Some(user)))
                    .collect(),
            )],
            comments: rows,
        },
    )
    .await;
    let written = named_if_refused(
        written,
        format!("issue #{}", issue.iid),
        ImportedObject::Issue,
        &mut stats.issues_failed,
    )?;
    if written.is_none() {
        stats.inventory.refused_issues.push(issue.iid);
        return Ok(());
    }
    note_shortened(stats, format!("issue #{}", issue.iid), titled.shortened);
    stats.issues_imported += 1;
    stats.issue_comments_imported += written_on_it;
    stats.system_notes_skipped += notes.iter().filter(|note| note.system).count();

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn import_gitlab_mr(
    db: &DatabaseConnection,
    repo_id: i64,
    mr: &GitLabMR,
    discussions: &[GitLabDiscussion],
    approvals: &[GitLabApproval],
    author_id: i64,
    origin: &SourceOrigin,
    milestone_map: &HashMap<String, i64>,
    label_map: Option<&HashMap<String, i64>>,
    stats: &mut ImportStats,
) -> Result<()> {
    let called = format!("merge request !{}", mr.iid);
    let Some(refs) = SourceRefs::of_gitlab(mr) else {
        refuse_unreadable(called, mr.iid, stats);
        return Ok(());
    };
    let label_ids = resolve_imported_label_ids(label_map, &mr.labels, stats)?;

    let milestone_id = mr
        .milestone
        .as_ref()
        .and_then(|m| names::id_of(milestone_map, &m.title, stats.inventory.listed_milestones()));

    let state = if mr.merged_at.is_some() {
        "merged"
    } else if mr.state == "closed" {
        "closed"
    } else {
        "open"
    };

    let created_at = parse_import_datetime(
        "GitLab",
        "merge request",
        mr.id,
        "created_at",
        &mr.created_at,
    )?;
    let updated_at = parse_import_datetime(
        "GitLab",
        "merge request",
        mr.id,
        "updated_at",
        &mr.updated_at,
    )?;
    let closed_at = parse_optional_import_datetime(
        "GitLab",
        "merge request",
        mr.id,
        "closed_at",
        mr.closed_at.as_deref(),
    )?;
    let merged_at = parse_optional_import_datetime(
        "GitLab",
        "merge request",
        mr.id,
        "merged_at",
        mr.merged_at.as_deref(),
    )?;
    // Every note of every thread, oldest first: the threads endpoint takes no
    // order, and notes of one second are shown in the order they are written
    // (card_ba4dab292b1c). The thread rides along by its index.
    let mut notes = discussions
        .iter()
        .enumerate()
        .flat_map(|(thread, discussion)| discussion.notes.iter().map(move |note| (thread, note)))
        .filter(|(_, note)| !note.system)
        .map(|(thread, note)| {
            Ok((
                thread,
                note,
                parse_import_datetime(
                    "GitLab",
                    "merge request note",
                    note.id,
                    "created_at",
                    &note.created_at,
                )?,
                parse_import_datetime(
                    "GitLab",
                    "merge request note",
                    note.id,
                    "updated_at",
                    &note.updated_at,
                )?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    notes.sort_by_key(|(_, note, created_at, _)| (*created_at, note.id));
    // An approval without a time is placed at the merge request's last
    // update: the latest it can have been given.
    let approval_times = approvals
        .iter()
        .map(|approval| match approval.approved_at.as_deref() {
            Some(at) => {
                parse_import_datetime("GitLab", "merge request approval", mr.id, "approved_at", at)
            }
            None => Ok(updated_at),
        })
        .collect::<Result<Vec<_>>>()?;

    let byline = OriginalAuthor::gitlab(origin, mr.author.as_ref());
    let titled = Titled::new(&mr.title, mr.description.as_deref());
    let model = rg_db::entities::pull_request::ActiveModel {
        id: sea_orm::NotSet,
        repo_id: Set(repo_id),
        // Filled in by the insert, which keeps the number of the source.
        number: sea_orm::NotSet,
        title: Set(titled.title),
        body: Set(titled.text),
        state: Set(state.to_string()),
        is_draft: Set(mr.draft),
        auto_merge_enabled: Set(false),
        auto_merge_strategy: Set(None),
        auto_merge_enabled_by_id: Set(None),
        auto_merge_enabled_at: Set(None),
        author_id: Set(author_id),
        reviewer_id: sea_orm::NotSet,
        head_branch: Set(mr.source_branch.clone()),
        base_branch: Set(refs.base_branch),
        head_sha: Set(refs.head_sha),
        merge_strategy: Set(None),
        merge_commit_sha: Set(refs.merge_commit_sha),
        base_sha: Set(refs.base_sha),
        // `head_repo_id` names a row of *this* instance's `repositories`. GitLab's
        // `source_project_id` is a project id on the source instance, and
        // writing it here made every imported merge request a fork pull
        // request from whatever local repository happened to carry that
        // primary key — its CI, head refresh and branch deletion then read
        // somebody else's repository (card_2f18e715892e sweep). The head of an
        // imported merge request is the target repository's branch, as the
        // GitHub importer already records it, and `head_is_external` says that
        // its code is somebody else's.
        head_repo_id: Set(None),
        head_is_external: Set(SourceHead::from(mr).external),
        ci_approved_sha: Set(None),
        ci_approved_by: Set(None),
        ci_approved_at: Set(None),
        milestone_id: Set(milestone_id),
        labels: sea_orm::NotSet,
        created_at: Set(created_at),
        updated_at: Set(updated_at),
        closed_at: Set(closed_at),
        merged_at: Set(merged_at),
        original_author: Set(byline.login.clone()),
        original_author_id: Set(byline.id),
        original_service: Set(byline.service.clone()),
        closing_issues: sea_orm::NotSet,
    };

    // Who approved, as approvals under their bylines (card_9e786df82fd9). Like
    // every imported verdict they are history: `current_approvers` skips a
    // review with an `original_service`, so none of them authorizes a merge.
    let mut rows: Vec<_> = approvals
        .iter()
        .zip(approval_times)
        .map(|(approval, approved_at)| pr_review::ActiveModel {
            action: Set("approve".to_string()),
            ..comment_review(
                repo_id,
                author_id,
                OriginalAuthor::gitlab(origin, Some(&approval.user)),
                None,
                approved_at,
            )
        })
        .collect();
    let verdicts = rows.len();

    // A thread on the diff comes over as comments on its lines, each under a
    // comment-only review carrying its author, replies under the comment that
    // opened the thread (card_1630e0eb32e9). Every other note goes into the
    // merge request's conversation — see `import_github_pr` for why not
    // `issue_comments`.
    let positions = discussions
        .iter()
        .map(gitlab_thread_position)
        .collect::<Vec<_>>();
    let mut opened: HashMap<usize, usize> = HashMap::new();
    let mut line_comments: Vec<NewLineComment> = Vec::new();
    let mut comments_left_out = Vec::new();
    let mut conversation = 0;
    for (thread, note, created_at, updated_at) in notes {
        let byline = OriginalAuthor::gitlab(origin, note.author.as_ref());
        let body = note.body.clone().unwrap_or_default();
        let Some(position) = positions[thread] else {
            rows.push(comment_review(
                repo_id,
                author_id,
                byline,
                Some(body),
                created_at,
            ));
            conversation += 1;
            continue;
        };
        let placement = note.position.as_ref().unwrap_or(position).placement();
        if placement.path.is_empty() {
            comments_left_out.push(ImportedObjectFailure {
                source: format!("merge request !{} review comment {}", mr.iid, note.id),
                reason: "the comment names no file of the diff",
            });
            continue;
        }
        rows.push(comment_review(repo_id, author_id, byline, None, created_at));
        let reply_to = opened.get(&thread).copied();
        opened.entry(thread).or_insert(line_comments.len());
        line_comments.push(NewLineComment {
            review: rows.len() - 1,
            reply_to,
            row: review_comment::ActiveModel {
                id: sea_orm::NotSet,
                review_id: sea_orm::NotSet,
                pr_id: sea_orm::NotSet,
                author_id: Set(author_id),
                path: Set(placement.path),
                position: Set(None),
                line: Set(placement.line),
                start_line: Set(placement.start_line),
                side: Set(Some(placement.side.to_string())),
                start_side: Set(placement.start_side.map(str::to_string)),
                body: Set(body),
                suggestion: Set(None),
                suggestion_applied_at: Set(None),
                suggestion_applied_by_id: Set(None),
                suggestion_commit_sha: Set(None),
                commit_id: Set(source_refs::readable_commit(placement.commit_id.as_deref())),
                commit_named: Set(false),
                reply_to_id: sea_orm::NotSet,
                resolved_at: Set(None),
                resolved_by_id: Set(None),
                created_at: Set(created_at),
                updated_at: Set(updated_at),
            },
        });
    }
    let on_lines = line_comments.len();

    let people = |users: &[crate::import::gitlab_client::GitLabUser]| {
        users
            .iter()
            .map(|user| OriginalAuthor::gitlab(origin, Some(user)))
            .collect::<Vec<_>>()
    };
    let written = objects::write_pull_request(
        db,
        &origin.source(repo_id),
        &NewPullRequest {
            number: mr.iid,
            row: model,
            label_ids,
            people: vec![
                (ASSIGNEE_ROLE, people(&mr.assignees)),
                (REQUESTED_REVIEWER_ROLE, people(&mr.reviewers)),
            ],
            reviews: rows,
            line_comments,
            complete: comments_left_out.is_empty(),
        },
    )
    .await;
    let written = named_if_refused(
        written,
        called.clone(),
        ImportedObject::PullRequest,
        &mut stats.prs_failed,
    )?;
    if written.is_none() {
        stats.inventory.refused_pull_requests.push(mr.iid);
        return Ok(());
    }
    note_shortened(stats, called, titled.shortened);
    stats.prs_imported += 1;
    stats.pr_reviews_imported += verdicts;
    stats.pr_comments_imported += conversation;
    stats.pr_review_comments_imported += on_lines;
    stats.comments_failed.extend(comments_left_out);
    stats.system_notes_skipped += discussions
        .iter()
        .flat_map(|discussion| &discussion.notes)
        .filter(|note| note.system)
        .count();

    Ok(())
}

async fn import_gitlab_releases(
    db: &DatabaseConnection,
    repo_id: i64,
    importer: Importer,
    origin: &SourceOrigin,
    releases: &[GitLabRelease],
    assets: &mut crate::import::release_assets::ReleaseAssetFetcher<'_>,
    stats: &mut ImportStats,
) -> Result<usize> {
    let mut count = 0;
    let source = origin.source(repo_id);
    let here = Brought::read(db, &source, ObjectKind::Release).await?;

    // `released_at` is when the release went out; GitLab sets it to the
    // creation time unless its author chose another.
    let releases = oldest_first(releases, stats, |release| {
        (
            "GitLab",
            release.tag_name.as_str(),
            release.released_at.as_deref(),
            release.created_at.as_str(),
        )
    });
    for (published_at, release) in releases {
        importer_stands(db, importer, Some(repo_id)).await?;
        let title = release_title(release.name.as_deref(), &release.tag_name);
        // `assets.sources` are the archives GitLab builds from the tag; this
        // server builds its own. `assets.links` are what the author attached.
        let (files, kept): (Vec<_>, Vec<_>) = release
            .assets
            .links
            .iter()
            .partition(|link| assets.is_source_file(link));
        let body = with_kept_links(release.description.as_deref(), &kept);

        // GitLab gives a release no id of its own; its tag cannot be changed.
        let source_id = release.tag_name.as_str();
        let (record, release_id, files) = match ReleaseStep::of(db, &here, source_id).await? {
            ReleaseStep::Done => {
                stats.releases_already_here += 1;
                continue;
            }
            ReleaseStep::Files {
                record,
                local_id,
                stored,
            } => {
                stats.releases_already_here += 1;
                let missing: Vec<_> = files
                    .into_iter()
                    .filter(|link| {
                        !stored.contains(&crate::import::release_assets::link_filename(link))
                    })
                    .collect();
                (record, local_id, missing)
            }
            ReleaseStep::Write => {
                let titled = Titled::release(title, body.as_deref());
                let row = crate::release::service::release_row(
                    repo_id,
                    importer.account_id(),
                    &release.tag_name,
                    &titled.title,
                    titled.text.as_deref(),
                    &release.tag_name,
                    false, // is_draft — GitLab doesn't have drafts
                    false, // is_prerelease — could parse from tag name, simplified
                    published_at,
                );
                let Some((record, release_id)) = write_release(
                    db,
                    &source,
                    source_id,
                    row,
                    (&release.tag_name, !files.is_empty()),
                    OriginalAuthor::gitlab(origin, release.author.as_ref()),
                    stats,
                )
                .await
                else {
                    continue;
                };
                count += 1;
                let called = format!("release {}", release.tag_name);
                note_shortened(stats, called, titled.shortened);
                stats.release_links_kept.extend(kept.iter().map(|link| {
                    crate::import::release_assets::ReleaseLinkKept {
                        tag_name: release.tag_name.clone(),
                        name: link.name.clone(),
                        url: link.url.clone(),
                    }
                }));
                (record, release_id, files)
            }
        };
        let failed = stats.release_assets_failed.len();
        assets
            .import_links(release_id, &release.tag_name, &files, stats)
            .await?;
        if stats.release_assets_failed.len() == failed {
            imported_object_ops::finish(db, record, release_id, true).await?;
        }
    }

    Ok(count)
}

// ═══════════════════════════════════════════════════════════════════════
// Progress helpers
// ═══════════════════════════════════════════════════════════════════════

async fn update_stage(
    db: &DatabaseConnection,
    task_id: i64,
    status: &str,
    progress: i32,
    stage: &str,
) -> Result<()> {
    let written =
        import_task_ops::update_progress(db, task_id, status, progress, Some(stage)).await?;
    still_running(written)
}

/// Name the repository the import goes into in its row.
async fn link_to_target(db: &DatabaseConnection, task_id: i64, repo_id: i64) -> Result<()> {
    let written = import_task_ops::set_repo_id(db, task_id, repo_id)
        .await
        .context("failed to link the import task to its target repository")?;
    still_running(written)
}

/// Stop an import whose importer can no longer act, or not in the repository
/// `repo_id` it writes to ([`Importer::refusal`]).
///
/// An import reads for minutes and writes in the importer's name, so this is
/// asked right before each thing it writes, after the source has answered. What
/// is there already stays; started again, the import goes on from it.
async fn importer_stands(
    db: &DatabaseConnection,
    importer: Importer,
    repo_id: Option<i64>,
) -> Result<()> {
    importer.refusal(db, repo_id).await?.map_or(Ok(()), Err)
}

/// Stop an import whose row says that it is over: its repository may be deleted
/// from that moment on.
pub(super) fn still_running(written: bool) -> Result<()> {
    anyhow::ensure!(
        written,
        "this import was declared over, or its record deleted, while it was at work"
    );
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════
// Public API: start import task
// ═══════════════════════════════════════════════════════════════════════

/// What a failed import is allowed to say in its `error` column.
///
/// That column is not operator-only. `GET /api/v1/imports/{id}` serialises the
/// task row as it stands and the progress page renders it, so whatever lands
/// here is read by the person who started the import — and anyone registered on
/// the instance can start one. The flattened chain is not fit for that: a failed
/// clone comes back through `GitOutput::ensure_success` as the whole command
/// line, `-C <server-side repository path>` included, with git's own stderr
/// after it, and the platform clients quote the source's response bodies
/// (card_4ec796295ae8, H-05).
///
/// So the same split the merge queue makes for the pull request timeline
/// (`merge_queue::merge_failure_reason`): a typed state of [`crate::error`]
/// carries a message written for the person who asked — a source that has no
/// such repository, a token the source refused, a rate limit — and each of
/// those types documents that its message reaches a client verbatim. Everything
/// else is ours, settles as [`UNSPECIFIED_IMPORT_FAILURE`], and stays whole in
/// the log beside the task id. The `stage` column, written all the way to the
/// failure, is what still says *where* it stopped.
///
/// Masking stays over the typed half. It closes a different vector and neither
/// subsumes the other: the token is handed to `git` and to the platform's HTTP
/// API, so it can come back inside a message this function is about to persist —
/// and a typed message quoting the source URL is exactly such a message, since a
/// task row written before the create-time split still carries `user:token@` in
/// it. It is the same last-resort net `mirror::service` puts in front of
/// `last_sync_error`.
fn failure_reason(error: &anyhow::Error, auth_token: Option<&str>) -> String {
    match crate::error::client_facing_message(error) {
        Some(message) => mask_source_credentials(&message, auth_token),
        None => UNSPECIFIED_IMPORT_FAILURE.to_string(),
    }
}

/// The `error` column of an import that failed for a reason of ours.
///
/// Fixed text on purpose — the detail it replaces is in the log, and the row's
/// own `stage` says how far the import got before it stopped.
const UNSPECIFIED_IMPORT_FAILURE: &str =
    "the import could not be completed; ask the instance operator to check the server log";

/// Take the source credential back out of a message about to be persisted or
/// logged, from either of the two places it can be written into one.
fn mask_source_credentials(message: &str, auth_token: Option<&str>) -> String {
    let message = crate::net::mask_url_credentials(message);
    match auth_token.filter(|token| !token.is_empty()) {
        Some(token) => crate::auth::encryption::mask_values(&message, &[token.to_string()]),
        None => message,
    }
}

/// Where an import goes: a name, and the repository that has it.
///
/// Found together with the right of the importer, and by nobody after that: the name
/// may be another repository's a moment later.
#[derive(Debug, Clone)]
pub struct ImportTarget {
    pub owner: String,
    pub name: String,
    /// `None` when the import has to create it.
    pub repository: Option<rg_db::entities::repository::Model>,
}

impl ImportTarget {
    /// The target that `owner/name` is now.
    pub async fn named(db: &DatabaseConnection, owner: &str, name: &str) -> Result<Self> {
        let repository = crate::repo::service::find_repo_by_owner_name(db, owner, name)
            .await
            .context("failed to look up the import target repository")?;
        Ok(Self {
            owner: owner.to_string(),
            name: name.to_string(),
            repository,
        })
    }
}

/// Create a new import task and start the background import process.
///
/// `auth_token` is handed to the spawned worker and to nothing else: it is not
/// written to the task row, so it cannot outlive the import nor come back out
/// of a status response. See the module note.
#[allow(clippy::too_many_arguments)]
pub async fn start_import(
    db: &DatabaseConnection,
    workers: &ImportWorkerRegistry,
    importer: impl Into<Importer>,
    platform: String,
    source_url: String,
    target: ImportTarget,
    auth_token: Option<String>,
    new_target_visibility: NewTargetVisibility,
    import_repo: bool,
    import_issues: bool,
    import_pull_requests: bool,
    import_wiki: bool,
    import_releases: bool,
    import_labels: bool,
    import_milestones: bool,
    trusted_origins: &crate::import::trust::TrustedImportOrigins,
    transport_policy: &crate::import::trust::ImportTransportPolicy,
    repo_root: &Path,
    storage_limits: crate::storage_quota::StorageLimits,
) -> Result<ImportTask> {
    // The target name is the client's, whether they typed it or let it be
    // derived from the source URL, so it is refused here rather than inside the
    // worker. `create_repo` asks the same question later, but by then the
    // request has been answered `201` and the only place the refusal appears is
    // a failed task nobody is watching — and a name ending in `.git` is exactly
    // what a mirror URL suggests (card_a9a991c507e4).
    crate::validate_repo_name(&target.name).map_err(|error| {
        crate::error::invalid_request(format!(
            "invalid target repository name: {} ({error})",
            target.name
        ))
    })?;

    let importer = importer.into();
    let now = Utc::now();
    // Everything but a plain Git source answers an API (card_e0da85bcaa76).
    let supports_metadata = matches!(platform.as_str(), "github" | "gitlab" | "gitea");

    // A token pasted into the URL is a token, not part of the address: take it
    // out before the row is written, and run the import with it. The login half
    // stays in the URL — `import_tasks` has no column for it, and it is what
    // `git` pairs the token with (see the module note).
    let source = crate::net::split_url_credentials(&source_url).context("invalid source URL")?;
    let source_url = source.url_without_secret;
    crate::net::check_remote_url_length(&source_url)?;
    // The worker refuses a transport it cannot reach, but by then the row is
    // written, and the import history serves it to the browser as the link to
    // the source. A `javascript:` address that only fails later is still a
    // stored link. The HTTP handler checks this too for fast feedback; this is
    // the check every caller of `start_import` gets, the CLI included
    // (card_2d0bf653507d).
    trusted_origins.check_url_static(&source_url)?;
    let auth_token = auth_token
        .filter(|token| !token.is_empty())
        .or(source.password);

    // This happens after URL-embedded credentials have joined the explicit
    // token, but before the first DB write or detached worker. Private-origin
    // trust is intentionally not consulted: reachability and confidentiality
    // are separate operator decisions.
    transport_policy.require_confidential_credentials(&source_url, auth_token.as_deref())?;

    // Anchor the task to the repository it was accepted for, when that
    // repository already exists. Two things follow from writing it here rather
    // than after the worker's own lookup: the deletion quiescence gate can see
    // the import before it has resolved anything, and the worker knows it is
    // continuing an import into an *existing* repository, so a target that
    // disappears mid-flight stops the pass instead of being re-created under
    // the name the deletion just freed (card_a3ce6a2363a7).
    //
    // The worker has the repository to itself before it writes, and looks at its
    // address again then ([`take_turn`]). Here it is asked so that whoever wants the
    // import hears of it at once.
    if let Some(repository) = &target.repository {
        if !rg_db::ops::repo_ops::is_where_it_was(db, repository).await? {
            return Err(crate::error::try_again(
                "the target repository was renamed, transferred or deleted meanwhile, and \
                 nothing was imported; try again",
            ));
        }
    }

    let model = import_task::ActiveModel {
        user_id: Set(importer.account_id()),
        repo_id: Set(target.repository.map(|repository| repository.id)),
        platform: Set(platform),
        source_url: Set(source_url),
        target_owner: Set(target.owner),
        target_name: Set(target.name),
        status: Set("pending".to_string()),
        progress: Set(0),
        stage: Set(None),
        error: Set(None),
        import_repo: Set(import_repo),
        import_issues: Set(supports_metadata && import_issues),
        import_pull_requests: Set(supports_metadata && import_pull_requests),
        import_wiki: Set(supports_metadata && import_wiki),
        import_releases: Set(supports_metadata && import_releases),
        import_labels: Set(supports_metadata && import_labels),
        import_milestones: Set(supports_metadata && import_milestones),
        stats: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    let task = import_task_ops::create(db, model).await?;
    let task_clone = task.clone();

    // Spawn the background task behind the lifecycle registry. The worker owns
    // its terminal writes too: cancellation drops the whole future, so DELETE
    // never removes the row underneath a late `mark_completed`/`mark_failed`.
    let db_clone = db.clone();
    let repo_root_clone = repo_root.to_path_buf();
    let trusted_origins = trusted_origins.clone();
    let transport_policy = transport_policy.clone();
    let worker = async move {
        // These two are the last writes of the worker, and there is no caller
        // left to notice a failure. An import whose end could not be written
        // stays in progress until the pass over the abandoned ones declares it
        // failed ([`crate::import::abandoned`]).
        match run_import(
            &db_clone,
            &task_clone,
            importer,
            &repo_root_clone,
            auth_token.as_deref(),
            new_target_visibility,
            &trusted_origins,
            &transport_policy,
            storage_limits,
        )
        .await
        {
            Ok(stats) => {
                let stats_json = stats.stored_json();
                match import_task_ops::mark_completed(
                    &db_clone,
                    task_clone.id,
                    &stats_json,
                    &stats.completion_stage(),
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => tracing::warn!(
                        task_id = task_clone.id,
                        "import finished after it had been declared over; its record stays as it is"
                    ),
                    Err(error) => tracing::error!(
                        task_id = task_clone.id,
                        error = %format!("{error:#}"),
                        "import finished but could not be marked completed"
                    ),
                }
            }
            Err(e) => {
                let reason = failure_reason(&e, auth_token.as_deref());
                // The chain, not the reason: `failure_reason` keeps the command
                // line and the source's own text out of the row that the task's
                // owner reads, so this is the only place either survives.
                tracing::error!(
                    task_id = task_clone.id,
                    reason,
                    detail = %mask_source_credentials(&format!("{e:#}"), auth_token.as_deref()),
                    "import failed"
                );
                if let Err(error) =
                    import_task_ops::mark_failed(&db_clone, task_clone.id, &reason).await
                {
                    tracing::error!(
                        task_id = task_clone.id,
                        error = %format!("{error:#}"),
                        "import failed and could not be marked failed either; its reason is lost"
                    );
                }
            }
        }
    };
    let at_work = crate::import::abandoned::take_to_work(repo_root, task.id).await;
    let started = at_work.and_then(|at_work| workers.spawn(task.id, at_work, worker));
    if let Err(error) = started {
        if let Err(cleanup_error) = import_task_ops::delete_by_id(db, task.id).await {
            tracing::error!(
                task_id = task.id,
                error = %format!("{cleanup_error:#}"),
                "an import could not begin and its task row could not be removed"
            );
        }
        return Err(error.context("failed to start the import worker"));
    }

    // Re-fetch to get the persisted record
    import_task_ops::find_by_id(db, task.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("import task not found after creation"))
}

/// Take a token back out of every `import_tasks.source_url` that still has one.
///
/// The twin of `mirror::service::lift_legacy_url_credentials`, run from the
/// same point in the boot — but there is nowhere here to *lift* the secret to:
/// this table deliberately has no credential column (see the module note), and
/// an import is one-shot, so a token in a finished task's URL is a copy that
/// has already outlived its purpose. It is dropped, and the login half of the
/// userinfo stays. Returns how many rows it rewrote.
///
/// Idempotent: a URL with no password in it is left alone.
pub async fn strip_legacy_source_url_credentials(db: &DatabaseConnection) -> Result<usize> {
    use sea_orm::{
        ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    };

    let mut pages = import_task::Entity::find()
        .filter(import_task::Column::SourceUrl.contains("@"))
        .order_by_asc(import_task::Column::Id)
        .paginate(db, 500);

    let mut stripped = 0_usize;
    while let Some(tasks) = pages
        .fetch_and_next()
        .await
        .context("read import source URLs")?
    {
        for task in tasks {
            let lifted = crate::net::strip_url_credentials(&task.source_url);
            if lifted.password.is_none() {
                // An `@` in the path, an scp-like remote, or a bare login — no
                // secret to take out.
                continue;
            }
            let id = task.id;
            let mut model: import_task::ActiveModel = task.into();
            model.source_url = Set(lifted.url_without_secret);
            model
                .update(db)
                .await
                .with_context(|| format!("rewrite the source URL of import task {id}"))?;
            tracing::warn!(
                task_id = id,
                "import task {id} carried a token in its source URL; it was removed — re-run \
                 the import with the token in its own field if it is still needed"
            );
            stripped += 1;
        }
    }

    if stripped > 0 {
        tracing::info!(count = stripped, "removed tokens from import source URLs");
    }
    Ok(stripped)
}

#[cfg(test)]
mod imported_issue_label_tests {
    use super::*;
    use crate::test_support::CapturedLogs;
    use rg_db::ops::{issue_label_ops, issue_ops};
    use sea_orm::{ConnectionTrait, Database, EntityTrait, Statement};

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// The account these fixtures import as. Imported content is attributed to
    /// the importer and to nobody else — see the module docs.
    const IMPORTER_ID: i64 = 1;

    async fn test_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES(1, 'importer', 'importer@example.com', 'x', 1, 1, '2024-01-01', '2024-01-01')"
                .to_string(),
        ))
        .await
        .unwrap();
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(1, 1, 'imported', 0, 'main', 0, 0, '2024-01-01', '2024-01-01')"
                .to_string(),
        ))
        .await
        .unwrap();
        db
    }

    async fn create_label(db: &DatabaseConnection, id: i64, name: &str) -> label::Model {
        label_ops::create(
            db,
            label::ActiveModel {
                id: Set(id),
                repo_id: Set(1),
                name: Set(name.to_string()),
                color: Set("#ee0701".to_string()),
                description: Set(None),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
            },
        )
        .await
        .unwrap()
    }

    fn gitlab_user(id: i64, username: &str) -> crate::import::gitlab_client::GitLabUser {
        crate::import::gitlab_client::GitLabUser {
            id,
            username: username.to_string(),
            name: username.to_string(),
            email: None,
            avatar_url: None,
        }
    }

    fn github_user(id: i64, login: &str) -> crate::import::github_client::GitHubUser {
        crate::import::github_client::GitHubUser {
            id,
            login: login.to_string(),
            email: None,
            avatar_url: None,
            user_type: None,
        }
    }

    fn github_issue(label: GitHubLabel) -> GitHubIssue {
        GitHubIssue {
            number: 41,
            title: "GitHub labelled issue".to_string(),
            body: None,
            state: "open".to_string(),
            labels: vec![label],
            milestone: None,
            user: None,
            assignees: Vec::new(),
            comments: 0,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            updated_at: "2024-01-01T00:00:00Z".to_string(),
            closed_at: None,
            pull_request: None,
        }
    }

    fn gitlab_issue(label: &str) -> GitLabIssue {
        GitLabIssue {
            id: 52,
            iid: 52,
            title: "GitLab labelled issue".to_string(),
            description: None,
            state: "opened".to_string(),
            labels: vec![label.to_string()],
            milestone: None,
            author: None,
            assignees: Vec::new(),
            user_notes_count: 0,
            created_at: "2024-01-02T00:00:00Z".to_string(),
            updated_at: "2024-01-02T00:00:00Z".to_string(),
            closed_at: None,
            merge_request_count: None,
            has_tasks: None,
        }
    }

    fn github_pr() -> GitHubPR {
        let git_ref = |name: &str, sha: &str| crate::import::github_client::GitHubRef {
            ref_name: name.to_string(),
            sha: sha.to_string(),
            label: None,
            repo: None,
        };
        GitHubPR {
            number: 61,
            title: "GitHub pull request".to_string(),
            body: None,
            state: "open".to_string(),
            merged: Some(false),
            merged_at: None,
            draft: false,
            user: None,
            head: git_ref("feature", "1111111111111111111111111111111111111111"),
            base: git_ref("main", "2222222222222222222222222222222222222222"),
            labels: Vec::new(),
            milestone: None,
            assignees: Vec::new(),
            requested_reviewers: Vec::new(),
            created_at: "2024-01-03T00:00:00Z".to_string(),
            updated_at: "2024-01-03T01:00:00Z".to_string(),
            closed_at: None,
            merge_commit_sha: None,
            merge_base: None,
        }
    }

    fn gitlab_mr() -> GitLabMR {
        GitLabMR {
            id: 71,
            iid: 17,
            title: "GitLab merge request".to_string(),
            description: None,
            state: "opened".to_string(),
            merged_at: None,
            draft: false,
            author: None,
            source_branch: "feature".to_string(),
            target_branch: "main".to_string(),
            source_project_id: None,
            target_project_id: 1,
            labels: Vec::new(),
            milestone: None,
            assignees: Vec::new(),
            reviewers: Vec::new(),
            created_at: "2024-01-04T00:00:00Z".to_string(),
            updated_at: "2024-01-04T01:00:00Z".to_string(),
            closed_at: None,
            sha: None,
            merge_commit_sha: None,
            squash_commit_sha: None,
        }
    }

    fn github_comment(id: i64) -> GitHubComment {
        GitHubComment {
            id,
            body: Some("comment".to_string()),
            user: None,
            created_at: "2024-01-05T00:00:00Z".to_string(),
            updated_at: "2024-01-05T01:00:00Z".to_string(),
        }
    }

    fn gitlab_note(id: i64) -> GitLabNote {
        GitLabNote {
            id,
            note_type: None,
            body: Some("note".to_string()),
            author: None,
            system: false,
            created_at: "2024-01-06T00:00:00Z".to_string(),
            updated_at: "2024-01-06T01:00:00Z".to_string(),
            position: None,
        }
    }

    /// Each note a thread of its own, the way GitLab lists a plain note.
    fn gitlab_threads(notes: impl IntoIterator<Item = GitLabNote>) -> Vec<GitLabDiscussion> {
        notes
            .into_iter()
            .map(|note| GitLabDiscussion {
                id: format!("thread-{}", note.id),
                notes: vec![note],
            })
            .collect()
    }

    #[tokio::test]
    async fn github_issue_and_comment_reject_bad_timestamps_before_writing_the_issue() {
        let db = test_db().await;
        let mut issue = github_issue(GitHubLabel {
            id: 10,
            name: "bug".to_string(),
            color: "ee0701".to_string(),
            description: None,
        });
        issue.created_at = "not-a-timestamp".to_string();

        let error = import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut ImportStats::default(),
        )
        .await
        .expect_err("a GitHub issue with a malformed created_at must fail");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("GitHub issue 41"), "{rendered}");
        assert!(rendered.contains("`created_at`"), "{rendered}");
        assert!(
            issue::Entity::find().all(&db).await.unwrap().is_empty(),
            "the malformed issue must not be stored with an invented timestamp"
        );

        issue.created_at = "2024-01-01T00:00:00Z".to_string();
        let mut comment = github_comment(501);
        comment.updated_at = "still-not-a-timestamp".to_string();
        let error = import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[comment],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut ImportStats::default(),
        )
        .await
        .expect_err("a GitHub comment with a malformed updated_at must fail its issue item");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("GitHub issue comment 501"), "{rendered}");
        assert!(rendered.contains("`updated_at`"), "{rendered}");
        assert!(
            issue::Entity::find().all(&db).await.unwrap().is_empty(),
            "child timestamps are validated before the parent issue is written"
        );
    }

    /// GitHub lists issues and pull requests newest first, and the import used
    /// to number them `MAX + 1` in that order: the newest issue became `#1`
    /// and every `Fixes #N` in the history pointed at somebody else's issue.
    /// Each now keeps its source number — gaps included, since issues and pull
    /// requests share one sequence on GitHub — and native creates continue
    /// after them.
    #[tokio::test]
    async fn github_issues_and_pull_requests_keep_their_source_numbers() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let label = GitHubLabel {
            id: 10,
            name: "bug".to_string(),
            color: "ee0701".to_string(),
            description: None,
        };

        // Newest first, the way GitHub answers by default.
        for number in [3, 1] {
            let mut issue = github_issue(label.clone());
            issue.number = number;
            issue.labels.clear();
            import_github_issue(
                &db,
                1,
                "owner",
                "imported",
                &issue,
                &[],
                IMPORTER_ID,
                &SourceOrigin::github_com(),
                &HashMap::new(),
                None,
                &mut stats,
            )
            .await
            .unwrap();
        }
        let mut pr = github_pr();
        pr.number = 2;
        import_github_pr(
            &db,
            1,
            &pr,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            &mut stats,
        )
        .await
        .unwrap();

        let mut issue_numbers: Vec<i64> = issue::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|issue| issue.number)
            .collect();
        issue_numbers.sort_unstable();
        assert_eq!(issue_numbers, [1, 3]);
        let pr_numbers: Vec<i64> = rg_db::entities::pull_request::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|pr| pr.number)
            .collect();
        assert_eq!(pr_numbers, [2]);
        assert_eq!((stats.issues_imported, stats.prs_imported), (2, 1));
        assert!(stats.issues_failed.is_empty() && stats.prs_failed.is_empty());

        assert_eq!(
            issue_ops::next_number(&db, 1).await.unwrap(),
            4,
            "a native issue created after the import continues the sequence"
        );
    }

    /// card_0c40fd9712de: imported GitHub PRs and GitLab MRs store labels in
    /// `pr_labels` (never in legacy `pull_requests.labels`), respect
    /// `import_labels = false` (`label_map = None`), and re-importing skips
    /// already-imported PRs without duplicating label links.
    #[tokio::test]
    async fn imported_pull_requests_store_labels_in_pr_labels_and_reimport_is_idempotent() {
        let db = test_db().await;
        let bug = crate::label::service::create_label(
            &db,
            1,
            "bug".to_string(),
            "#d73a4a".to_string(),
            None,
        )
        .await
        .unwrap();
        let urgent = crate::label::service::create_label(
            &db,
            1,
            "urgent".to_string(),
            "#e99695".to_string(),
            None,
        )
        .await
        .unwrap();
        let label_map = HashMap::from([
            ("bug".to_string(), bug.id),
            ("urgent".to_string(), urgent.id),
        ]);
        let mut stats = ImportStats::default();

        // 1) GitHub PR with labels -> written to `pr_labels`, legacy column stays NULL.
        let mut gh = github_pr();
        gh.number = 10;
        gh.labels = vec![
            GitHubLabel {
                id: 1,
                name: "bug".to_string(),
                color: "d73a4a".to_string(),
                description: None,
            },
            GitHubLabel {
                id: 2,
                name: "urgent".to_string(),
                color: "e99695".to_string(),
                description: None,
            },
        ];
        import_github_pr_with_review_comments(
            &db,
            1,
            &gh,
            PullRequestThread {
                comments: &[],
                reviews: &[],
                review_comments: &[],
                dialect: ApiDialect::GitHub,
            },
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            Some(&label_map),
            &mut stats,
        )
        .await
        .unwrap();

        // 2) GitLab MR with labels -> written to `pr_labels`, legacy column stays NULL.
        let mut gl = gitlab_mr();
        gl.iid = 11;
        gl.labels = vec!["bug".to_string()];
        import_gitlab_mr(
            &db,
            1,
            &gl,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            Some(&label_map),
            &mut stats,
        )
        .await
        .unwrap();

        // 3) `import_labels = false` (`label_map = None`) writes no labels even if PR carries them.
        let mut gh_no_labels = github_pr();
        gh_no_labels.number = 12;
        gh_no_labels.labels = vec![GitHubLabel {
            id: 1,
            name: "bug".to_string(),
            color: "d73a4a".to_string(),
            description: None,
        }];
        import_github_pr_with_review_comments(
            &db,
            1,
            &gh_no_labels,
            PullRequestThread {
                comments: &[],
                reviews: &[],
                review_comments: &[],
                dialect: ApiDialect::GitHub,
            },
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();

        let prs = rg_db::entities::pull_request::Entity::find()
            .all(&db)
            .await
            .unwrap();
        assert_eq!(prs.len(), 3);
        for pr in &prs {
            assert_eq!(
                pr.labels, None,
                "legacy pull_requests.labels must stay NULL"
            );
            assert_eq!(pr.reviewer_id, None, "legacy reviewer_id must stay NULL");
        }
        let ids: Vec<i64> = prs.iter().map(|p| p.id).collect();
        let names = rg_db::ops::pr_label_ops::get_label_names_by_pr_ids(&db, &ids)
            .await
            .unwrap();
        let by_num = |num: i64| -> Vec<String> {
            let id = prs.iter().find(|p| p.number == num).unwrap().id;
            let mut v = names.get(&id).cloned().unwrap_or_default();
            v.sort();
            v
        };
        assert_eq!(by_num(10), vec!["bug".to_string(), "urgent".to_string()]);
        assert_eq!(by_num(11), vec!["bug".to_string()]);
        assert!(by_num(12).is_empty());

        // 4) Re-import recognises the brought PR via `imported_objects` and skips it
        //    without duplicating PR rows or `pr_labels` rows.
        let brought = Brought::read(
            &db,
            &SourceOrigin::github_com().source(1),
            rg_db::ops::imported_object_ops::ObjectKind::PullRequest,
        )
        .await
        .unwrap();
        assert!(is_here_already(
            &brought,
            10,
            || "pull request #10".to_string(),
            &mut stats.prs_already_here,
            &mut stats.comments_failed,
        ));
        assert_eq!(stats.prs_already_here, 1);
        assert_eq!(
            rg_db::entities::pr_label::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .len(),
            3
        );
        assert!(stats.prs_failed.is_empty());
    }

    /// A clone whose pull request heads were refused is still the repository,
    /// but the finished task must not read as a clean import.
    #[test]
    fn refused_pull_request_heads_are_named_in_the_completion_stage() {
        let stats = ImportStats {
            pull_request_heads_failed: Some("the source refused"),
            ..ImportStats::default()
        };
        let stage = stats.completion_stage();
        assert!(
            stage
                .contains("the commits of pull requests whose branch is gone could not be fetched"),
            "{stage}"
        );
        assert_eq!(
            ImportStats::default().completion_stage(),
            "Import completed"
        );
    }

    /// A number the target already holds — the same source imported twice, or
    /// an import into a repository with issues of its own — is that object's
    /// named failure, never a write under another number, and the import goes
    /// on with the rest.
    #[tokio::test]
    async fn a_source_number_the_target_holds_is_named_not_renumbered() {
        let db = test_db().await;
        let label = GitHubLabel {
            id: 10,
            name: "bug".to_string(),
            color: "ee0701".to_string(),
            description: None,
        };
        let mut issue = github_issue(label);
        issue.labels.clear();
        async fn import_issue(
            db: &DatabaseConnection,
            issue: &GitHubIssue,
            stats: &mut ImportStats,
        ) -> Result<()> {
            import_github_issue(
                db,
                1,
                "owner",
                "imported",
                issue,
                &[github_comment(901)],
                IMPORTER_ID,
                &SourceOrigin::github_com(),
                &HashMap::new(),
                None,
                stats,
            )
            .await
        }

        let mut first = ImportStats::default();
        import_issue(&db, &issue, &mut first).await.unwrap();
        let mut again = ImportStats::default();
        import_issue(&db, &issue, &mut again)
            .await
            .expect("a taken number does not stop the import");

        let issues = issue::Entity::find().all(&db).await.unwrap();
        assert_eq!(issues.len(), 1, "the second import wrote no second row");
        assert_eq!(issues[0].number, 41);
        assert_eq!(again.issues_imported, 0);
        assert_eq!(
            again.issue_comments_imported, 0,
            "the comments of an issue that was not written are not written either"
        );
        let named: Vec<(&str, &str)> = again
            .issues_failed
            .iter()
            .map(|failure| (failure.source.as_str(), failure.reason))
            .collect();
        assert_eq!(
            named,
            [(
                "issue #41",
                "the target repository already has an issue with this number"
            )]
        );
        assert!(
            again
                .completion_stage()
                .contains("1 issue(s) could not be imported"),
            "{}",
            again.completion_stage()
        );

        let mut pr_stats = ImportStats::default();
        for _ in 0..2 {
            import_github_pr(
                &db,
                1,
                &github_pr(),
                &[],
                &[],
                IMPORTER_ID,
                &SourceOrigin::github_com(),
                &HashMap::new(),
                &mut pr_stats,
            )
            .await
            .unwrap();
        }
        assert_eq!(pr_stats.prs_imported, 1);
        assert_eq!(pr_stats.prs_failed.len(), 1);
        assert_eq!(pr_stats.prs_failed[0].source, "pull request #61");
    }

    /// A pull request that is no longer open is diffed between commits rather
    /// than branches, so the import writes the ones its source names: the base
    /// it was measured against, and for a merged one the commit it became. An
    /// open one reads its branches, and GitHub's `merge_commit_sha` on it is a
    /// test merge nobody made.
    #[tokio::test]
    async fn github_pull_requests_carry_the_commits_their_diff_is_read_between() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let base_sha = "2222222222222222222222222222222222222222";
        let merge_sha = "3333333333333333333333333333333333333333";
        for (number, state, merged) in [
            (1, "open", false),
            (2, "closed", true),
            (3, "closed", false),
        ] {
            let mut pr = github_pr();
            pr.number = number;
            pr.state = state.to_string();
            pr.merged = Some(merged);
            pr.merge_commit_sha = Some(merge_sha.to_string());
            import_github_pr(
                &db,
                1,
                &pr,
                &[],
                &[],
                IMPORTER_ID,
                &SourceOrigin::github_com(),
                &HashMap::new(),
                &mut stats,
            )
            .await
            .unwrap();
        }

        let mut rows: Vec<(i64, String, Option<String>, Option<String>)> =
            rg_db::entities::pull_request::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .into_iter()
                .map(|pr| (pr.number, pr.state, pr.base_sha, pr.merge_commit_sha))
                .collect();
        rows.sort();
        assert_eq!(
            rows,
            [
                (1, "open".to_string(), None, None),
                (
                    2,
                    "merged".to_string(),
                    Some(base_sha.to_string()),
                    Some(merge_sha.to_string())
                ),
                (3, "closed".to_string(), Some(base_sha.to_string()), None),
            ]
        );
    }

    /// The list GitHub answers says when a pull request was merged and leaves
    /// out `merged`, which only the read of a single one carries. A merged one
    /// was imported as closed, without the commit it became
    /// (card_60559aae16ba). A real list item, with the people renamed and the
    /// `*_url` keys left out.
    #[tokio::test]
    async fn a_pull_request_merged_on_github_is_imported_as_merged() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let listed: Vec<GitHubPR> = serde_json::from_str(
            r#"[{"url":"https://api.github.com/repos/octo/widgets/pulls/1","id":13451850,
                "node_id":"MDExOlB1bGxSZXF1ZXN0MTM0NTE4NTA=","number":1,"state":"closed",
                "locked":false,"title":"Private fields by default","user":null,"body":"",
                "labels":[{"id":1136713214,"node_id":"MDU6TGFiZWwxMTM2NzEzMjE0",
                  "name":"A-typesystem","description":"Type system related proposals & ideas",
                  "color":"f7e101","default":false,"archived_at":null,"archived_by":null}],
                "milestone":null,"active_lock_reason":null,
                "created_at":"2014-03-12T01:15:27Z","updated_at":"2025-04-07T06:08:42Z",
                "closed_at":"2014-03-25T22:14:15Z","merged_at":"2014-03-25T22:14:15Z",
                "merge_commit_sha":"2bc2910bc6bcac97ef1d11dbcd705129c7c992f3",
                "assignee":null,"assignees":[],"requested_reviewers":[],"requested_teams":[],
                "head":{"label":"octo:private-fields","ref":"private-fields","repo":null,
                  "sha":"98565f71cf2b8a0ef23f7c942f5e03e5e7d8fb1a","user":null},
                "base":{"label":"octo:master","ref":"master","repo":null,
                  "sha":"14ca6f655066058b886eac1dcc4017af0d22c2f5","user":null},
                "author_association":"MEMBER","auto_merge":null,"draft":false}]"#,
        )
        .expect("GitHub's list item is readable");
        assert_eq!(listed[0].merged, None, "the list says no such thing");

        import_github_pr(
            &db,
            1,
            &listed[0],
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            &mut stats,
        )
        .await
        .unwrap();

        let imported = rg_db::entities::pull_request::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .expect("the pull request was written");
        assert_eq!(imported.state, "merged");
        assert!(imported.merged_at.is_some());
        assert_eq!(
            imported.merge_commit_sha.as_deref(),
            Some("2bc2910bc6bcac97ef1d11dbcd705129c7c992f3")
        );
    }

    /// Gitea spells review verdicts its own way: `REQUEST_CHANGES` and
    /// `COMMENT` are verdicts, `REQUEST_REVIEW` is a request for one and no
    /// review at all (card_64ae115d5bd6).
    #[tokio::test]
    async fn gitea_review_states_import_as_their_verdicts() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let review = |id: i64, state: &str| GitHubReview {
            id,
            user: Some(github_user(40 + id, "gitea-reviewer")),
            state: state.to_string(),
            body: Some(state.to_lowercase()),
            submitted_at: Some("2024-01-05T00:00:00Z".to_string()),
        };
        let origin = SourceOrigin::gitea("https://gitea.example.com/api/v1").unwrap();
        import_github_pr(
            &db,
            1,
            &github_pr(),
            &[],
            &[
                review(1, "REQUEST_CHANGES"),
                review(2, "COMMENT"),
                review(3, "APPROVED"),
                review(4, "REQUEST_REVIEW"),
            ],
            IMPORTER_ID,
            &origin,
            &HashMap::new(),
            &mut stats,
        )
        .await
        .unwrap();

        let mut actions: Vec<(String, Option<String>)> = rg_db::entities::pr_review::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|review| (review.action, review.original_service))
            .collect();
        actions.sort();
        let service = Some("gitea:gitea.example.com".to_string());
        assert_eq!(
            actions,
            [
                ("approve".to_string(), service.clone()),
                ("comment".to_string(), service.clone()),
                ("request_changes".to_string(), service.clone()),
            ],
            "the review request is not a review"
        );
        assert!(stats.pr_reviews_failed.is_empty());
    }

    #[tokio::test]
    async fn github_pr_rejects_bad_timestamps_before_writing_the_pr() {
        let db = test_db().await;
        let mut pr = github_pr();
        pr.updated_at = "not-a-timestamp".to_string();

        let error = import_github_pr(
            &db,
            1,
            &pr,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            &mut ImportStats::default(),
        )
        .await
        .expect_err("a GitHub PR with a malformed updated_at must fail");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("GitHub pull request 61"), "{rendered}");
        assert!(rendered.contains("`updated_at`"), "{rendered}");
        assert!(
            rg_db::entities::pull_request::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty(),
            "the malformed PR must not be stored with an invented timestamp"
        );
    }

    #[tokio::test]
    async fn github_reviews_without_a_valid_submitted_at_are_skipped_and_reported() {
        let db = test_db().await;
        let (logs, _guard) = CapturedLogs::capture();
        let reviews = [
            GitHubReview {
                id: 801,
                user: None,
                state: "APPROVED".to_string(),
                body: None,
                submitted_at: None,
            },
            GitHubReview {
                id: 802,
                user: None,
                state: "COMMENTED".to_string(),
                body: Some("looks good".to_string()),
                submitted_at: Some("not-a-timestamp".to_string()),
            },
        ];

        let mut stats = ImportStats::default();
        import_github_pr(
            &db,
            1,
            &github_pr(),
            &[],
            &reviews,
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            &mut stats,
        )
        .await
        .unwrap();

        assert_eq!(
            stats.pr_reviews_imported, 0,
            "skipped reviews must not inflate import stats"
        );
        let named: Vec<&str> = stats
            .pr_reviews_failed
            .iter()
            .map(|failure| failure.source.as_str())
            .collect();
        assert_eq!(
            named,
            ["pull request #61 review 801", "pull request #61 review 802"],
            "a review the import left out is named in the task's stats"
        );
        assert!(
            rg_db::entities::pr_review::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty(),
            "neither absent nor malformed submitted_at may become the current time"
        );
        let rendered = logs.rendered();
        for expected in [
            "GitHub",
            "pull request review",
            "submitted_at",
            "801",
            "802",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn gitlab_issue_and_note_reject_bad_timestamps_before_writing_the_issue() {
        let db = test_db().await;
        let mut issue = gitlab_issue("bug");
        issue.updated_at = "not-a-timestamp".to_string();

        let error = import_gitlab_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut ImportStats::default(),
        )
        .await
        .expect_err("a GitLab issue with a malformed updated_at must fail");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("GitLab issue 52"), "{rendered}");
        assert!(rendered.contains("`updated_at`"), "{rendered}");
        assert!(issue::Entity::find().all(&db).await.unwrap().is_empty());

        issue.updated_at = "2024-01-02T00:00:00Z".to_string();
        let mut note = gitlab_note(901);
        note.created_at = "still-not-a-timestamp".to_string();
        let error = import_gitlab_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[note],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut ImportStats::default(),
        )
        .await
        .expect_err("a GitLab note with a malformed created_at must fail its issue item");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("GitLab issue note 901"), "{rendered}");
        assert!(rendered.contains("`created_at`"), "{rendered}");
        assert!(
            issue::Entity::find().all(&db).await.unwrap().is_empty(),
            "child timestamps are validated before the parent issue is written"
        );
    }

    #[tokio::test]
    async fn gitlab_mr_rejects_bad_timestamps_before_writing_the_mr() {
        let db = test_db().await;
        let mut mr = gitlab_mr();
        mr.created_at = "not-a-timestamp".to_string();

        let error = import_gitlab_mr(
            &db,
            1,
            &mr,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut ImportStats::default(),
        )
        .await
        .expect_err("a GitLab MR with a malformed created_at must fail");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("GitLab merge request 71"), "{rendered}");
        assert!(rendered.contains("`created_at`"), "{rendered}");
        assert!(
            rg_db::entities::pull_request::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty(),
            "the malformed MR must not be stored with an invented timestamp"
        );
    }

    #[tokio::test]
    async fn imported_milestones_keep_source_timestamps_and_gitlab_date_only_due_dates() {
        let db = test_db().await;
        let mut milestone_map = HashMap::new();
        let github = GitHubMilestone {
            number: 31,
            title: "GitHub milestone".to_string(),
            description: None,
            state: "open".to_string(),
            due_on: Some("2024-06-30T12:34:56Z".to_string()),
            created_at: "2024-02-01T02:03:04Z".to_string(),
            updated_at: Some("2024-02-02T03:04:05Z".to_string()),
            closed_at: None,
        };
        let gitlab = GitLabMilestone {
            id: 32,
            iid: 32,
            title: "GitLab milestone".to_string(),
            description: None,
            state: "active".to_string(),
            due_date: Some("2024-07-31".to_string()),
            start_date: None,
            created_at: "2024-03-01T02:03:04Z".to_string(),
            updated_at: "2024-03-02T03:04:05Z".to_string(),
        };

        assert_eq!(
            import_github_milestones(
                &db,
                1,
                &[github],
                &mut milestone_map,
                &mut ImportStats::default()
            )
            .await
            .unwrap(),
            1
        );
        assert_eq!(
            import_gitlab_milestones(
                &db,
                1,
                &[gitlab],
                &mut milestone_map,
                &mut ImportStats::default()
            )
            .await
            .unwrap(),
            1
        );

        let stored = milestone_ops::list_by_repo(&db, 1, None).await.unwrap();
        let github = stored
            .iter()
            .find(|milestone| milestone.title == "GitHub milestone")
            .unwrap();
        assert_eq!(github.created_at.to_rfc3339(), "2024-02-01T02:03:04+00:00");
        assert_eq!(github.updated_at.to_rfc3339(), "2024-02-02T03:04:05+00:00");
        let gitlab = stored
            .iter()
            .find(|milestone| milestone.title == "GitLab milestone")
            .unwrap();
        assert_eq!(
            gitlab.due_date.unwrap().to_rfc3339(),
            "2024-07-31T00:00:00+00:00"
        );
        assert_eq!(gitlab.created_at.to_rfc3339(), "2024-03-01T02:03:04+00:00");
        assert_eq!(gitlab.updated_at.to_rfc3339(), "2024-03-02T03:04:05+00:00");
    }

    /// card_dd6ae4f40206: imported content belongs to the account that
    /// imported it, and to that account only.
    ///
    /// What this replaces was worse than a missing feature. The author was
    /// looked up in a "user map" built by `map_users`, whose entire body was
    /// `mapping.entry(login).or_insert(task.user_id)` — so every login resolved
    /// to the importer anyway — and a login the walk had not collected fell
    /// through to a hardcoded `1`. On an instance where account 1 is not an
    /// admin, or not the importer, or has been deleted, that is an issue filed
    /// under a name that never wrote it.
    #[tokio::test]
    async fn imported_issues_and_their_comments_belong_to_the_importer() {
        let db = test_db().await;
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES(7, 'second', 'second@example.com', 'x', 0, 1, '2024-01-01', '2024-01-01')"
                .to_string(),
        ))
        .await
        .unwrap();

        // The payload names a source-platform author, and it is *not* the
        // importer — even though its login spells the importer's name. That
        // login reaches the byline and nothing else: never `author_id`.
        let mut issue = github_issue(GitHubLabel {
            id: 10,
            name: "bug".to_string(),
            color: "ee0701".to_string(),
            description: None,
        });
        issue.user = Some(github_user(999, "importer"));

        let comments = vec![GitHubComment {
            id: 1,
            body: Some("from somebody else entirely".to_string()),
            user: Some(github_user(1000, "stranger")),
            created_at: "2024-01-01T00:00:00Z".to_string(),
            updated_at: "2024-01-01T00:00:00Z".to_string(),
        }];

        import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &comments,
            7,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut ImportStats::default(),
        )
        .await
        .unwrap();

        let imported = issue_ops::find_by_repo_and_number(&db, 1, 41)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            imported.author_id, 7,
            "the issue belongs to the account that ran the import, not to a \
             login that merely matches one"
        );

        let stored_comments = rg_db::ops::issue_comment_ops::list_by_issue(&db, imported.id)
            .await
            .unwrap();
        assert_eq!(stored_comments.len(), 1);
        assert_eq!(
            stored_comments[0].author_id, 7,
            "a comment must not fall through to user id 1 either"
        );

        // card_04088376105b: who wrote them on the source is kept as a byline,
        // keyed by the source's account id so a rename cannot move it.
        assert_eq!(
            (
                imported.original_author.as_deref(),
                imported.original_author_id,
                imported.original_service.as_deref()
            ),
            (Some("importer"), Some(999), Some("github"))
        );
        assert_eq!(
            (
                stored_comments[0].original_author.as_deref(),
                stored_comments[0].original_author_id,
                stored_comments[0].original_service.as_deref()
            ),
            (Some("stranger"), Some(1000), Some("github"))
        );
    }

    /// The bylines of the rest of an import: a pull request, its conversation,
    /// a review, and on GitLab an issue, a note and a merge request. A source
    /// object with no author — a deleted account — keeps no byline rather than
    /// an invented one.
    #[tokio::test]
    async fn every_imported_object_carries_its_source_author() {
        use rg_db::entities::{issue_comment, pr_review, pull_request};

        let db = test_db().await;
        let mut stats = ImportStats::default();
        let mut pr = github_pr();
        pr.user = Some(github_user(31, "octo-author"));
        let comment = GitHubComment {
            user: Some(github_user(32, "octo-commenter")),
            ..github_comment(901)
        };
        let review = GitHubReview {
            id: 801,
            user: Some(github_user(33, "octo-reviewer")),
            state: "APPROVED".to_string(),
            body: None,
            submitted_at: Some("2024-01-05T00:00:00Z".to_string()),
        };
        import_github_pr(
            &db,
            1,
            &pr,
            &[comment],
            &[review],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            &mut stats,
        )
        .await
        .unwrap();

        let mut issue = gitlab_issue("bug");
        issue.labels.clear();
        issue.author = Some(gitlab_user(41, "lab-author"));
        let note = GitLabNote {
            author: Some(gitlab_user(42, "lab-noter")),
            ..gitlab_note(902)
        };
        import_gitlab_issue(
            &db,
            1,
            "owner",
            "imported",
            &issue,
            &[note],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();
        let mut mr = gitlab_mr();
        mr.author = None;
        import_gitlab_mr(
            &db,
            1,
            &mr,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();

        let bylines = |rows: Vec<(Option<String>, Option<i64>, Option<String>)>| {
            let mut rows: Vec<(Option<String>, Option<i64>, Option<String>)> = rows;
            rows.sort();
            rows
        };
        let prs = pull_request::Entity::find().all(&db).await.unwrap();
        assert_eq!(
            bylines(
                prs.into_iter()
                    .map(|pr| (
                        pr.original_author,
                        pr.original_author_id,
                        pr.original_service
                    ))
                    .collect()
            ),
            [
                (None, None, None),
                (
                    Some("octo-author".to_string()),
                    Some(31),
                    Some("github".to_string())
                ),
            ],
            "the GitLab merge request had no author, and keeps no byline"
        );
        let reviews = pr_review::Entity::find().all(&db).await.unwrap();
        assert_eq!(
            bylines(
                reviews
                    .into_iter()
                    .map(|review| (
                        review.original_author,
                        review.original_author_id,
                        review.original_service
                    ))
                    .collect()
            ),
            [
                (
                    Some("octo-commenter".to_string()),
                    Some(32),
                    Some("github".to_string())
                ),
                (
                    Some("octo-reviewer".to_string()),
                    Some(33),
                    Some("github".to_string())
                ),
            ]
        );
        let gitlab_issue_row = issue::Entity::find().one(&db).await.unwrap().unwrap();
        assert_eq!(
            (
                gitlab_issue_row.original_author.as_deref(),
                gitlab_issue_row.original_author_id,
                gitlab_issue_row.original_service.as_deref()
            ),
            (Some("lab-author"), Some(41), Some("gitlab"))
        );
        let notes = issue_comment::Entity::find().all(&db).await.unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].original_author.as_deref(), Some("lab-noter"));
        assert_eq!(notes[0].original_service.as_deref(), Some("gitlab"));
    }

    /// The source's issues and merge requests are listed **once**, by the step
    /// that imports them.
    ///
    /// A second listing call is exactly how this went wrong: `build_github_user_map`
    /// and `build_gitlab_user_map` walked those lists before the import steps to
    /// collect logins for a map that was a constant. The GitLab one did it with
    /// no flag at all, so importing nothing but labels paginated the whole
    /// issue list of the source project and spent its rate limit on it.
    ///
    /// A count rather than a block-structure check on purpose: the defect's
    /// shape is an *extra* call site, and a count says so without pretending to
    /// parse Rust with a line scanner.
    fn source_list_call_count(source: &str, method: &str) -> usize {
        let name = format!("client.{method}");
        rust_source::production_call_sites(source, &[&name]).len()
    }

    fn source_list_contract(source: &str) -> Result<(), String> {
        for (method, expected, step) in [
            ("list_issues", 2, "one GitHub step and one GitLab step"),
            ("list_pull_requests", 1, "the GitHub step"),
            ("list_merge_requests", 1, "the GitLab step"),
        ] {
            let name = format!("client.{method}");
            let calls = source_list_call_count(source, method);
            if calls != expected {
                return Err(format!(
                    "{name}( appears {calls} times in production; it belongs to {step} and \
                     nowhere else. Listing the source's issues or merge requests outside the \
                     step that imports them is how a label-only import came to paginate the \
                     entire issue list of the source project."
                ));
            }
        }
        Ok(())
    }

    fn without_one_production_list_call(source: &str, method: &str) -> String {
        let name = format!("client.{method}");
        let call = rust_source::production_call_sites(source, &[&name])
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("mutation target `{name}` must exist"));
        let name_at = source[..call.open_paren]
            .rfind(&name)
            .expect("call name must precede its opening parenthesis");
        let mut mutated = source.to_owned();
        mutated.replace_range(name_at..name_at + name.len(), &" ".repeat(name.len()));
        mutated
    }

    /// card_2f18e715892e: a merge request's `source_project_id` is GitLab's
    /// project id, not a local repository's. Importing one must not turn it
    /// into a fork pull request from the local repository that shares the
    /// number.
    #[tokio::test]
    async fn a_gitlab_source_project_id_is_not_written_as_a_local_head_repository() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let mut mr = gitlab_mr();
        mr.source_project_id = Some(4242);
        import_gitlab_mr(
            &db,
            1,
            &mr,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();
        let prs = rg_db::entities::pull_request::Entity::find()
            .all(&db)
            .await
            .unwrap();
        assert_eq!(prs.len(), 1, "{stats:?}");
        assert_eq!(
            prs[0].head_repo_id, None,
            "GitLab's project id landed in pull_requests.head_repo_id"
        );
    }

    #[test]
    fn the_source_issue_and_merge_request_lists_are_fetched_once() {
        let source = include_str!("service.rs");
        source_list_contract(source).unwrap_or_else(|error| panic!("{error}"));

        for method in ["list_issues", "list_pull_requests", "list_merge_requests"] {
            let mutated = without_one_production_list_call(source, method);
            assert!(
                source_list_contract(&mutated).is_err(),
                "removing one production `client.{method}` call must fail the census"
            );
        }
    }

    #[test]
    fn source_list_census_ignores_non_code_and_test_only_decoys() {
        const SOURCE: &str = r####"
fn import() {
    // client.list_issues();
    /* client.list_issues(); */
    let normal = "client.list_issues()";
    let raw = r#"client.list_issues()"#;
    let bytes = b"client.list_issues()";
    let raw_bytes = br##"client.list_issues()"##;
    client.list_issues();
}

#[cfg(test)]
mod tests {
    fn decoy() {
        client.list_issues();
    }
}
"####;

        assert_eq!(source_list_call_count(SOURCE, "list_issues"), 1);
    }

    /// Both platform paths must populate the store read by label filtering and
    /// by `GET /issues/{number}/labels`, not a response-only copy.
    #[tokio::test]
    async fn github_and_gitlab_imports_write_the_canonical_label_junction() {
        let db = test_db().await;
        let bug = create_label(&db, 10, "bug").await;
        let triage = create_label(&db, 11, "triage").await;
        let label_map = load_label_map(&db, 1).await.unwrap();
        let empty_milestones = HashMap::new();

        import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &github_issue(GitHubLabel {
                id: 10,
                name: bug.name.clone(),
                color: "ee0701".to_string(),
                description: None,
            }),
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &empty_milestones,
            Some(&label_map),
            &mut ImportStats::default(),
        )
        .await
        .unwrap();
        import_gitlab_issue(
            &db,
            1,
            "importer",
            "imported",
            &gitlab_issue(&triage.name),
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &empty_milestones,
            Some(&label_map),
            &mut ImportStats::default(),
        )
        .await
        .unwrap();

        for label in [&bug, &triage] {
            let (issue_ids, total) = issue_label_ops::find_issues_with_all_labels(
                &db,
                1,
                &[label.id],
                None,
                None,
                0,
                10,
            )
            .await
            .unwrap();
            assert_eq!(
                total, 1,
                "filter did not find imported label {}",
                label.name
            );
            assert_eq!(issue_ids.len(), 1);

            let labels = crate::label::service::get_issue_labels(&db, issue_ids[0])
                .await
                .unwrap();
            assert_eq!(labels.len(), 1);
            assert_eq!(labels[0].name, label.name);
        }
    }

    /// card_29def7a1e172: the receipt compares the source's listing with what
    /// the target *holds*, read back from the tables — a label the target had
    /// before the import counts as there, and what neither the import nor the
    /// target has is named.
    #[tokio::test]
    async fn the_receipt_names_what_the_source_has_and_the_target_does_not() {
        let db = test_db().await;
        let bug = create_label(&db, 10, "bug").await;
        let label_map = load_label_map(&db, 1).await.unwrap();
        import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &github_issue(GitHubLabel {
                id: 10,
                name: bug.name.clone(),
                color: "ee0701".to_string(),
                description: None,
            }),
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            Some(&label_map),
            &mut ImportStats::default(),
        )
        .await
        .unwrap();

        let mut stats = ImportStats {
            // Comments are compared by count: the source listed three.
            issue_comments_imported: 2,
            ..ImportStats::default()
        };
        stats.inventory = crate::import::receipt::SourceInventory {
            repo_id: Some(1),
            labels: Some(vec!["bug".into(), "wontfix".into()]),
            issues: Some(vec![41, 42]),
            comments: Some(3),
            ..Default::default()
        };
        let root = tempfile::tempdir().unwrap();
        let receipt =
            crate::import::receipt::build(&db, &root.path().join("o/r.git"), "github", &stats)
                .await
                .unwrap();
        let row = |kind: &str| {
            receipt
                .objects
                .iter()
                .find(|row| row.kind == kind)
                .unwrap_or_else(|| panic!("no {kind} row: {receipt:?}"))
        };
        assert_eq!((row("labels").source, row("labels").imported), (Some(2), 1));
        assert_eq!(row("labels").missing, ["wontfix"]);
        assert_eq!((row("issues").source, row("issues").imported), (Some(2), 1));
        assert_eq!(row("issues").missing, ["#42"]);
        assert_eq!(row("comments").not_imported, 1, "three listed, two written");
        assert!(
            receipt
                .objects
                .iter()
                .all(|row| row.kind != "pull_requests"),
            "a kind the import was not asked for has no row"
        );
        assert!(
            receipt.refs.unavailable.is_some(),
            "nothing was cloned, so no refs were compared: {receipt:?}"
        );
        assert!(receipt
            .not_transferable
            .iter()
            .any(|item| item.starts_with("CI secret values")));
    }

    /// card_5e13b87a247f, end to end through the receipt an import answers
    /// with: a cloned GitLab project whose only CI is `.gitlab-ci.yml` gets it
    /// named, and nothing is said for a clone with no CI at all.
    #[tokio::test]
    async fn the_receipt_names_a_gitlab_ci_file_that_will_not_run_here() {
        async fn receipt_for(files: &[(&str, &str)]) -> crate::import::receipt::ImportReceipt {
            let db = test_db().await;
            let root = tempfile::tempdir().unwrap();
            let work = root.path().join("work");
            let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            git.run_or_bail(&["init", "-q", "-b", "main", work.to_str().unwrap()], None)
                .unwrap();
            for (path, contents) in files {
                let file = work.join(path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, contents).unwrap();
            }
            git.run_or_bail(&["add", "."], Some(&work)).unwrap();
            git.run_or_bail(
                &[
                    "-c",
                    "user.name=receipt test",
                    "-c",
                    "user.email=receipt@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "fixture",
                ],
                Some(&work),
            )
            .unwrap();
            let bare = root.path().join("o/r.git");
            git.run_or_bail(
                &[
                    "clone",
                    "--bare",
                    "-q",
                    work.to_str().unwrap(),
                    bare.to_str().unwrap(),
                ],
                None,
            )
            .unwrap();
            let stats = ImportStats {
                repo_cloned: true,
                ..ImportStats::default()
            };
            crate::import::receipt::build(&db, &root.path().join("o/r.git"), "gitlab", &stats)
                .await
                .unwrap()
        }

        let receipt = receipt_for(&[(".gitlab-ci.yml", "test:\n  script: [make test]\n")]).await;
        let ci = receipt
            .ci
            .expect("a cloned repository has its CI looked at");
        assert!(ci.unavailable.is_none(), "{ci:?}");
        assert_eq!(
            ci.not_run.iter().map(|item| item.path).collect::<Vec<_>>(),
            [".gitlab-ci.yml"]
        );

        let receipt = receipt_for(&[("README.md", "hello\n")]).await;
        let ci = receipt
            .ci
            .expect("a cloned repository has its CI looked at");
        assert!(ci.unavailable.is_none() && ci.not_run.is_empty(), "{ci:?}");
    }

    fn review_comment(
        id: i64,
        review: Option<i64>,
        body: &str,
    ) -> crate::import::github_client::GitHubReviewComment {
        crate::import::github_client::GitHubReviewComment {
            id,
            pull_request_review_id: review,
            user: Some(github_user(77, "reviewer")),
            body: Some(body.to_string()),
            path: "src/lib.rs".to_string(),
            line: Some(12),
            original_line: Some(12),
            start_line: None,
            original_start_line: None,
            side: Some("RIGHT".to_string()),
            start_side: None,
            commit_id: Some("1111111111111111111111111111111111111111".to_string()),
            original_commit_id: Some("1111111111111111111111111111111111111111".to_string()),
            position: Some(4),
            original_position: Some(4),
            in_reply_to_id: None,
            created_at: "2024-01-03T02:00:00Z".to_string(),
            updated_at: "2024-01-03T02:00:00Z".to_string(),
        }
    }

    /// card_f6c67a05c6b0: the comments on lines of the diff come over under
    /// the review they were written in, on the line, side and commit the
    /// source places them on, with replies kept in their thread. One in an
    /// unsubmitted draft is not written; one whose review did not come over
    /// gets a comment-only review of its own instead of being dropped.
    #[tokio::test]
    async fn the_comments_on_diff_lines_come_over_under_their_reviews() {
        use rg_db::entities::{pr_review, review_comment};

        let db = test_db().await;
        let mut stats = ImportStats::default();
        let review = |id: i64, state: &str| GitHubReview {
            id,
            user: Some(github_user(77, "reviewer")),
            state: state.to_string(),
            body: Some(format!("review {id}")),
            submitted_at: (state != "PENDING").then(|| "2024-01-03T02:00:00Z".to_string()),
        };
        let reviews = [review(900, "COMMENTED"), review(901, "PENDING")];
        let mut outdated = review_comment(11, Some(900), "this line moved since");
        outdated.line = None;
        outdated.original_line = Some(7);
        outdated.side = Some("LEFT".to_string());
        outdated.original_commit_id = Some("3333333333333333333333333333333333333333".into());
        let mut reply = review_comment(12, Some(900), "agreed");
        reply.in_reply_to_id = Some(10);
        let review_comments = [
            reply,
            review_comment(10, Some(900), "rename this"),
            outdated,
            review_comment(13, Some(901), "a draft nobody submitted"),
            review_comment(14, Some(999), "its review never came over"),
        ];
        import_github_pr_with_review_comments(
            &db,
            1,
            &github_pr(),
            PullRequestThread {
                comments: &[],
                reviews: &reviews,
                review_comments: &review_comments,
                dialect: ApiDialect::GitHub,
            },
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();

        assert_eq!(stats.pr_review_comments_imported, 4, "{stats:?}");
        assert!(stats.comments_failed.is_empty(), "{stats:?}");
        let reviews = pr_review::Entity::find().all(&db).await.unwrap();
        let rows = review_comment::Entity::find().all(&db).await.unwrap();
        let by_body = |body: &str| {
            rows.iter()
                .find(|row| row.body == body)
                .unwrap_or_else(|| panic!("no comment {body:?}: {rows:?}"))
        };
        let parent = by_body("rename this");
        let submitted = reviews
            .iter()
            .find(|row| row.body.as_deref() == Some("review 900"))
            .expect("the submitted review");
        assert_eq!(parent.review_id, submitted.id);
        assert_eq!(
            (parent.path.as_str(), parent.line, parent.side.as_deref()),
            ("src/lib.rs", Some(12), Some("RIGHT"))
        );
        assert_eq!(
            parent.commit_id.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(by_body("agreed").reply_to_id, Some(parent.id));

        let moved = by_body("this line moved since");
        assert_eq!((moved.line, moved.side.as_deref()), (Some(7), Some("LEFT")));
        assert_eq!(
            moved.commit_id.as_deref(),
            Some("3333333333333333333333333333333333333333"),
            "an outdated comment is placed on the commit it was written on"
        );

        assert!(rows
            .iter()
            .all(|row| row.body != "a draft nobody submitted"));
        let orphan = by_body("its review never came over");
        let host = reviews
            .iter()
            .find(|row| row.id == orphan.review_id)
            .expect("the comment's own review");
        assert_eq!(host.action, "comment");
        assert_eq!(host.original_author.as_deref(), Some("reviewer"));
    }

    /// card_1630e0eb32e9: a GitLab merge request's comments on lines of the
    /// diff come over on those lines — an added line on the new side, a
    /// removed one on the old side of the old file — each under a comment-only
    /// review with its author's byline, and a reply in the thread it answers.
    /// A plain note stays in the conversation; a system note is skipped. The
    /// receipt counts the comments on lines as `review_comments`.
    #[tokio::test]
    async fn gitlab_comments_on_diff_lines_come_over_on_their_lines() {
        use crate::import::gitlab_client::{GitLabLineRange, GitLabNotePosition, GitLabRangeLine};
        use rg_db::entities::{pr_review, review_comment};

        const HEAD: &str = "2be7ddb704c7b6b83732fdd5b9f09d5a397b5f8f";
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let diff_note =
            |id: i64, who: &str, body: &str, at: &str, position: GitLabNotePosition| GitLabNote {
                note_type: Some("DiffNote".to_string()),
                author: Some(gitlab_user(id, who)),
                body: Some(body.to_string()),
                created_at: at.to_string(),
                updated_at: at.to_string(),
                position: Some(position),
                ..gitlab_note(id)
            };
        let added = GitLabNotePosition {
            head_sha: Some(HEAD.to_string()),
            old_path: Some("src/lib.rs".to_string()),
            new_path: Some("src/lib.rs".to_string()),
            new_line: Some(12),
            line_range: Some(GitLabLineRange {
                start: GitLabRangeLine {
                    old_line: None,
                    new_line: Some(10),
                },
                end: GitLabRangeLine {
                    old_line: None,
                    new_line: Some(12),
                },
            }),
            ..GitLabNotePosition::default()
        };
        let removed = GitLabNotePosition {
            head_sha: Some(HEAD.to_string()),
            old_path: Some("src/gone.rs".to_string()),
            new_path: Some("src/gone.rs".to_string()),
            old_line: Some(7),
            ..GitLabNotePosition::default()
        };
        let mut system = gitlab_note(805);
        system.system = true;
        let mut plain = gitlab_note(804);
        plain.body = Some("looks good".to_string());
        plain.created_at = "2024-01-06T00:00:03Z".to_string();
        let discussions = [
            GitLabDiscussion {
                id: "on-an-added-line".to_string(),
                // Listed out of order on purpose: the reply sorts after it.
                notes: vec![
                    diff_note(802, "dev", "done", "2024-01-06T00:00:04Z", added.clone()),
                    diff_note(801, "rev", "rename this", "2024-01-06T00:00:01Z", added),
                ],
            },
            GitLabDiscussion {
                id: "on-a-removed-line".to_string(),
                notes: vec![diff_note(
                    803,
                    "rev",
                    "why remove this?",
                    "2024-01-06T00:00:02Z",
                    removed,
                )],
            },
            GitLabDiscussion {
                id: "plain".to_string(),
                notes: vec![plain],
            },
            GitLabDiscussion {
                id: "system".to_string(),
                notes: vec![system],
            },
        ];
        import_gitlab_mr(
            &db,
            1,
            &gitlab_mr(),
            &discussions,
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();

        assert!(stats.comments_failed.is_empty(), "{stats:?}");
        assert_eq!(stats.pr_review_comments_imported, 3, "{stats:?}");
        assert_eq!(stats.pr_comments_imported, 1, "{stats:?}");
        assert_eq!(stats.system_notes_skipped, 1, "{stats:?}");

        let reviews = pr_review::Entity::find().all(&db).await.unwrap();
        let rows = review_comment::Entity::find().all(&db).await.unwrap();
        let by_body = |body: &str| {
            rows.iter()
                .find(|row| row.body == body)
                .unwrap_or_else(|| panic!("no comment {body:?}: {rows:?}"))
        };
        let review_of = |row: &review_comment::Model| {
            reviews
                .iter()
                .find(|review| review.id == row.review_id)
                .expect("the comment's review")
                .clone()
        };

        let opened = by_body("rename this");
        assert_eq!(
            (
                opened.path.as_str(),
                opened.line,
                opened.side.as_deref(),
                opened.start_line,
                opened.start_side.as_deref(),
                opened.commit_id.as_deref(),
                opened.reply_to_id,
            ),
            (
                "src/lib.rs",
                Some(12),
                Some("RIGHT"),
                Some(10),
                Some("RIGHT"),
                Some(HEAD),
                None
            )
        );
        let answer = by_body("done");
        assert_eq!(
            answer.reply_to_id,
            Some(opened.id),
            "the reply stays in its thread"
        );
        assert_eq!(
            (answer.line, answer.side.as_deref()),
            (Some(12), Some("RIGHT"))
        );

        let gone = by_body("why remove this?");
        assert_eq!(
            (
                gone.path.as_str(),
                gone.line,
                gone.side.as_deref(),
                gone.reply_to_id
            ),
            ("src/gone.rs", Some(7), Some("LEFT"), None)
        );

        for (row, who) in [(opened, "rev"), (answer, "dev"), (gone, "rev")] {
            let review = review_of(row);
            assert_eq!(
                (
                    review.action.as_str(),
                    review.body.as_deref(),
                    review.original_author.as_deref(),
                    review.original_service.as_deref(),
                ),
                ("comment", None, Some(who), Some("gitlab")),
                "{}",
                row.body
            );
        }
        let conversation = reviews
            .iter()
            .filter_map(|review| review.body.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            conversation,
            ["looks good"],
            "only the plain note is conversation"
        );

        count_gitlab_mr_threads(&mut stats.inventory, &discussions);
        stats.inventory.repo_id = Some(1);
        let root = tempfile::tempdir().unwrap();
        let receipt =
            crate::import::receipt::build(&db, &root.path().join("o/r.git"), "gitlab", &stats)
                .await
                .unwrap();
        let row = |kind: &str| {
            receipt
                .objects
                .iter()
                .find(|row| row.kind == kind)
                .unwrap_or_else(|| panic!("no {kind} row: {receipt:?}"))
                .clone()
        };
        let lines = row("review_comments");
        assert_eq!(
            (lines.source, lines.imported, lines.not_imported),
            (Some(3), 3, 0)
        );
        let comments = row("comments");
        assert_eq!(
            (
                comments.source,
                comments.imported,
                comments.skipped,
                comments.not_imported
            ),
            (Some(2), 1, 1, 0)
        );
    }

    /// card_9b59c352384c: Gitea names no comment a reply answers. It shows the
    /// comments on one line of one side as one conversation, and so do we:
    /// each later comment there answers the first. Another line, the other
    /// side of the same line, or another file is a conversation of its own.
    #[tokio::test]
    async fn gitea_comments_on_one_line_come_over_as_one_thread() {
        use rg_db::entities::review_comment;

        let db = test_db().await;
        let mut stats = ImportStats::default();
        let reviews = [GitHubReview {
            id: 900,
            user: Some(github_user(77, "reviewer")),
            state: "COMMENT".to_string(),
            body: Some("review 900".to_string()),
            submitted_at: Some("2024-01-03T02:00:00Z".to_string()),
        }];
        // Gitea's spelling: `position` is the new side's line, `original_position`
        // the old side's, the other of the pair `0`.
        let at = |id: i64, body: &str, path: &str, new_line: i64, old_line: i64| {
            let mut comment = review_comment(id, Some(900), body);
            comment.path = path.to_string();
            comment.position = Some(new_line);
            comment.original_position = Some(old_line);
            comment.line = None;
            comment.side = None;
            comment
        };
        let review_comments = [
            at(21, "answer", "src/lib.rs", 4, 0),
            at(20, "question", "src/lib.rs", 4, 0),
            at(22, "old side", "src/lib.rs", 0, 4),
            at(23, "other line", "src/lib.rs", 9, 0),
            at(24, "other file", "src/main.rs", 4, 0),
            at(25, "on the old side too", "src/lib.rs", 0, 4),
        ];
        import_github_pr_with_review_comments(
            &db,
            1,
            &github_pr(),
            PullRequestThread {
                comments: &[],
                reviews: &reviews,
                review_comments: &review_comments,
                dialect: ApiDialect::Gitea,
            },
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();

        assert_eq!(stats.pr_review_comments_imported, 6, "{stats:?}");
        let rows = review_comment::Entity::find().all(&db).await.unwrap();
        let id_of = |body: &str| {
            rows.iter()
                .find(|row| row.body == body)
                .unwrap_or_else(|| panic!("no comment {body:?}: {rows:?}"))
        };
        let threads = rows
            .iter()
            .map(|row| {
                (
                    row.body.as_str(),
                    row.reply_to_id
                        .map(|parent| rows.iter().find(|r| r.id == parent).unwrap().body.as_str()),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            threads,
            [
                ("answer", Some("question")),
                ("question", None),
                ("old side", None),
                ("other line", None),
                ("other file", None),
                ("on the old side too", Some("old side")),
            ]
            .into_iter()
            .collect()
        );
        assert_eq!(id_of("old side").side.as_deref(), Some("LEFT"));
    }

    /// card_9e786df82fd9: who approved a GitLab merge request comes over as
    /// approvals under their bylines, at the time each was given — or at the
    /// merge request's last update when the source does not say. Like every
    /// imported verdict, none of them is a current approval here.
    #[tokio::test]
    async fn gitlab_approvals_come_over_as_approvals_under_their_bylines() {
        use crate::import::gitlab_client::GitLabApproval;
        use rg_db::entities::pr_review;

        let db = test_db().await;
        let mut stats = ImportStats::default();
        let approvals = [
            GitLabApproval {
                user: gitlab_user(51, "alice"),
                approved_at: Some("2024-01-04T10:00:00Z".to_string()),
            },
            GitLabApproval {
                user: gitlab_user(52, "bob"),
                approved_at: None,
            },
        ];
        let mr = gitlab_mr();
        import_gitlab_mr(
            &db,
            1,
            &mr,
            &[],
            &approvals,
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();

        assert_eq!(stats.pr_reviews_imported, 2, "{stats:?}");
        assert!(stats.pr_reviews_failed.is_empty(), "{stats:?}");
        let mut reviews = pr_review::Entity::find().all(&db).await.unwrap();
        reviews.sort_by_key(|review| review.id);
        let mr_updated =
            parse_import_datetime("GitLab", "mr", 0, "updated_at", &mr.updated_at).unwrap();
        assert_eq!(
            reviews
                .iter()
                .map(|review| (
                    review.action.as_str(),
                    review.original_author.as_deref(),
                    review.original_author_id,
                    review.original_service.as_deref(),
                    review.created_at,
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "approve",
                    Some("alice"),
                    Some(51),
                    Some("gitlab"),
                    parse_import_datetime("GitLab", "t", 0, "t", "2024-01-04T10:00:00Z").unwrap(),
                ),
                ("approve", Some("bob"), Some(52), Some("gitlab"), mr_updated),
            ]
        );
        assert!(
            rg_db::ops::pr_review_ops::current_approvers(&db, reviews[0].pr_id, None)
                .await
                .unwrap()
                .is_empty(),
            "an approval given on GitLab authorizes nothing here"
        );

        stats.inventory.repo_id = Some(1);
        stats.inventory.reviews = Some(approvals.len());
        let root = tempfile::tempdir().unwrap();
        let receipt =
            crate::import::receipt::build(&db, &root.path().join("o/r.git"), "gitlab", &stats)
                .await
                .unwrap();
        let row = receipt
            .objects
            .iter()
            .find(|row| row.kind == "reviews")
            .unwrap_or_else(|| panic!("no reviews row: {receipt:?}"));
        assert_eq!(
            (row.source, row.imported, row.not_imported),
            (Some(2), 2, 0)
        );
    }

    /// card_f6c67a05c6b0: who an issue and a pull request were on at the
    /// source comes over as bylines, by role — never as a local assignment.
    #[tokio::test]
    async fn assignees_and_requested_reviewers_come_over_as_bylines() {
        use rg_db::ops::imported_assignment_ops::{list_for, AssignedObject};

        let db = test_db().await;
        let mut stats = ImportStats::default();
        let mut issue = github_issue(GitHubLabel {
            id: 10,
            name: "bug".to_string(),
            color: "ee0701".to_string(),
            description: None,
        });
        issue.labels.clear();
        issue.assignees = vec![github_user(31, "alice"), github_user(32, "bob")];
        import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();
        let mut pr = github_pr();
        pr.assignees = vec![github_user(33, "carol")];
        pr.requested_reviewers = vec![github_user(34, "dave")];
        import_github_pr(
            &db,
            1,
            &pr,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            &mut stats,
        )
        .await
        .unwrap();

        let saved_issue = rg_db::ops::issue_ops::find_by_repo_and_number(&db, 1, issue.number)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved_issue.assignee_id, None,
            "no local account is assigned"
        );
        let people = |rows: Vec<rg_db::entities::imported_assignment::Model>| {
            rows.into_iter()
                .map(|row| (row.role, row.login, row.source_user_id, row.service))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            people(
                list_for(&db, AssignedObject::Issue(saved_issue.id))
                    .await
                    .unwrap()
            ),
            [
                ("assignee".into(), "alice".into(), Some(31), "github".into()),
                ("assignee".into(), "bob".into(), Some(32), "github".into()),
            ]
        );
        let saved_pr = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, 1, pr.number)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            people(
                list_for(&db, AssignedObject::PullRequest(saved_pr.id))
                    .await
                    .unwrap()
            ),
            [
                ("assignee".into(), "carol".into(), Some(33), "github".into()),
                (
                    "requested_reviewer".into(),
                    "dave".into(),
                    Some(34),
                    "github".into()
                ),
            ]
        );
    }

    /// Gitea's shape, as a live Gitea 1.22.6 answered
    /// `/pulls/{n}/reviews/{id}/comments` for one comment on each side of a
    /// hunk: the new-file line in `position`, the old-file one in
    /// `original_position`, the other `0`, and an empty `original_commit_id`.
    #[test]
    fn a_gitea_review_comment_is_placed_by_its_position_pair() {
        let comments: Vec<crate::import::github_client::GitHubReviewComment> =
            serde_json::from_str(
                r#"[
                {"id": 11, "body": "on old line 1", "user": {"id": 1, "login": "importer"},
                 "resolver": null, "pull_request_review_id": 2,
                 "created_at": "2026-10-22T04:48:00Z", "updated_at": "2026-10-22T04:48:00Z",
                 "path": "README.md", "commit_id": "ae1e6919be38b7c845fee9e00c5071637aef85df",
                 "original_commit_id": "", "diff_hunk": "@@ -1,2 +1,3 @@\n-# moved",
                 "position": 0, "original_position": 1},
                {"id": 10, "body": "on new line 2", "user": {"id": 1, "login": "importer"},
                 "resolver": null, "pull_request_review_id": 2,
                 "created_at": "2026-10-22T04:48:00Z", "updated_at": "2026-10-22T04:48:00Z",
                 "path": "README.md", "commit_id": "ae1e6919be38b7c845fee9e00c5071637aef85df",
                 "original_commit_id": "", "diff_hunk": "@@ -1,2 +1,3 @@",
                 "position": 2, "original_position": 0}
            ]"#,
            )
            .expect("Gitea's review comments deserialize");
        let commit = Some("ae1e6919be38b7c845fee9e00c5071637aef85df".to_string());
        assert_eq!(
            comments[0].placement(ApiDialect::Gitea),
            crate::import::github_client::InlinePlacement {
                line: Some(1),
                side: "LEFT",
                start_line: None,
                start_side: None,
                commit_id: commit.clone(),
            }
        );
        assert_eq!(
            comments[1].placement(ApiDialect::Gitea),
            crate::import::github_client::InlinePlacement {
                line: Some(2),
                side: "RIGHT",
                start_line: None,
                start_side: None,
                commit_id: commit,
            }
        );
    }

    /// Make the target refuse one insert, the way a constraint or a full disk
    /// would: a trigger that aborts on exactly the row a test names.
    async fn refuse_insert(db: &DatabaseConnection, table: &str, condition: &str) {
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            format!(
                "CREATE TRIGGER refuse_{table} BEFORE INSERT ON {table} WHEN {condition} \
                 BEGIN SELECT RAISE(ABORT, 'injected insert failure'); END"
            ),
        ))
        .await
        .unwrap();
    }

    fn named(failures: &[ImportedObjectFailure]) -> Vec<&str> {
        failures
            .iter()
            .map(|failure| failure.source.as_str())
            .collect()
    }

    /// What the import page is told about names that were cut, by source.
    fn shortened(stats: &ImportStats) -> Vec<String> {
        let stats = serde_json::to_value(stats).unwrap();
        let entries = stats["shortened"].as_array().cloned().unwrap_or_default();
        entries
            .iter()
            .map(|entry| {
                assert!(entry["reason"].as_str().unwrap().contains("255"), "{entry}");
                entry["source"].as_str().unwrap().to_string()
            })
            .collect()
    }

    /// card_440a268a8a55: a title is a `VARCHAR(255)` on MySQL, and a longer one
    /// of the source stopped the whole import there.
    #[tokio::test]
    async fn a_title_too_long_is_shortened_and_kept_whole_in_the_text() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let long = "\u{17e}".repeat(300);
        let cut = format!("{}…", "\u{17e}".repeat(254));
        let fits = "\u{17e}".repeat(255);
        let none = HashMap::new();

        let label = |name: &str| GitHubLabel {
            id: 1,
            name: name.to_string(),
            color: "ee0701".to_string(),
            description: None,
        };
        let mut issue = github_issue(label("bug"));
        for (number, title, body) in [
            (41, &long, Some("what happened".to_string())),
            (42, &long, None),
            (43, &fits, None),
        ] {
            (issue.number, issue.title, issue.body) = (number, title.clone(), body);
            import_github_issue(
                &db,
                1,
                "importer",
                "imported",
                &issue,
                &[],
                IMPORTER_ID,
                &SourceOrigin::github_com(),
                &none,
                None,
                &mut stats,
            )
            .await
            .unwrap();
        }
        let mut issue = gitlab_issue("bug");
        issue.title = long.clone();
        issue.description = Some("what happened".to_string());
        import_gitlab_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &none,
            None,
            &mut stats,
        )
        .await
        .unwrap();
        let mut pull = github_pr();
        pull.title = long.clone();
        pull.body = Some("what happened".to_string());
        import_github_pr(
            &db,
            1,
            &pull,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &none,
            &mut stats,
        )
        .await
        .unwrap();
        let mut merge = gitlab_mr();
        merge.title = long.clone();
        merge.description = Some("what happened".to_string());
        import_gitlab_mr(
            &db,
            1,
            &merge,
            &[],
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &none,
            None,
            &mut stats,
        )
        .await
        .unwrap();

        let whole = format!("{long}\n\nwhat happened");
        for (number, title, body) in [
            (41, &cut, Some(&whole)),
            (42, &cut, Some(&long)),
            (43, &fits, None),
            (52, &cut, Some(&whole)),
        ] {
            let issue = issue_ops::find_by_repo_and_number(&db, 1, number)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (&issue.title, issue.body.as_ref()),
                (title, body),
                "issue #{number}"
            );
        }
        for number in [61, 17] {
            let pull = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, 1, number)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (&pull.title, pull.body.as_ref()),
                (&cut, Some(&whole)),
                "pull request #{number}"
            );
        }
        assert_eq!(
            shortened(&stats),
            [
                "issue #41",
                "issue #42",
                "issue #52",
                "pull request #61",
                "merge request !17"
            ]
        );
        assert!(
            stats.completion_stage().contains("5 name(s)"),
            "{}",
            stats.completion_stage()
        );
    }

    /// Go writes "no date" as the year 1, and an offset can carry the last day of
    /// 9999 into the next year. Neither costs a project its milestone.
    #[tokio::test]
    async fn a_milestone_due_in_no_year_a_database_keeps_is_imported_without_it() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let due = [
            ("zero", "0001-01-01T00:00:00Z"),
            ("beyond", "9999-12-31T23:59:59-01:00"),
            ("kept", "9999-12-31T00:00:00Z"),
        ];
        let milestones = due.map(|(title, due_on)| GitHubMilestone {
            number: 31,
            title: title.to_string(),
            description: None,
            state: "open".to_string(),
            due_on: Some(due_on.to_string()),
            created_at: "2024-02-01T02:03:04Z".to_string(),
            updated_at: None,
            closed_at: None,
        });
        let count = import_github_milestones(&db, 1, &milestones, &mut HashMap::new(), &mut stats)
            .await
            .unwrap();
        assert_eq!(count, 3);
        let gitlab = [crate::import::gitlab_client::GitLabMilestone {
            id: 7,
            iid: 1,
            title: "day zero".to_string(),
            description: None,
            state: "active".to_string(),
            due_date: Some("0001-01-01".to_string()),
            start_date: None,
            created_at: "2024-02-01T02:03:04Z".to_string(),
            updated_at: "2024-02-01T02:03:04Z".to_string(),
        }];
        let count = import_gitlab_milestones(&db, 1, &gitlab, &mut HashMap::new(), &mut stats)
            .await
            .unwrap();
        assert_eq!(count, 1);

        let mut dated: Vec<_> = milestone_ops::list_by_repo(&db, 1, None)
            .await
            .unwrap()
            .into_iter()
            .filter(|milestone| milestone.due_date.is_some())
            .map(|milestone| milestone.title)
            .collect();
        dated.sort();
        assert_eq!(dated, ["kept"]);
        let stored: serde_json::Value = serde_json::from_str(&stats.stored_json()).unwrap();
        let left_out: Vec<_> = stored["due_dates_left_out"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|entry| entry["source"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(left_out, ["zero", "beyond", "day zero"]);
        assert!(
            stats.completion_stage().contains("3 due date(s)"),
            "{}",
            stats.completion_stage()
        );
    }

    /// A label or a milestone is told by its name, so one that would become the
    /// name of another is left out, and what had it comes without it.
    #[tokio::test]
    async fn a_label_or_milestone_too_long_is_shortened_unless_two_become_one() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let long = "a".repeat(300);
        let cut = format!("{}…", "a".repeat(254));
        let twins = ["1", "2"].map(|end| format!("{}{end}", "b".repeat(260)));
        let names = [long.as_str(), &twins[0], &twins[1], "bug"];
        let label = |name: &str| GitHubLabel {
            id: 1,
            name: name.to_string(),
            color: "ee0701".to_string(),
            description: None,
        };
        let milestone = |title: &str| GitHubMilestone {
            number: 31,
            title: title.to_string(),
            description: None,
            state: "open".to_string(),
            due_on: None,
            created_at: "2024-02-01T02:03:04Z".to_string(),
            updated_at: None,
            closed_at: None,
        };
        let labels = names.map(label);
        let milestones = names.map(milestone);
        stats.inventory.repo_id = Some(1);
        stats.inventory.labels = Some(names.map(str::to_string).to_vec());
        stats.inventory.milestones = Some(names.map(str::to_string).to_vec());

        // The second time everything that can be here is here.
        let mut milestone_map = HashMap::new();
        for written in [2, 0] {
            let count = import_github_labels(&db, 1, &labels, &mut stats)
                .await
                .unwrap();
            assert_eq!(count, written);
            let count =
                import_github_milestones(&db, 1, &milestones, &mut milestone_map, &mut stats)
                    .await
                    .unwrap();
            assert_eq!(count, written);
        }
        let mut here: Vec<_> = label_ops::list_by_repo(&db, 1)
            .await
            .unwrap()
            .into_iter()
            .map(|label| label.name)
            .collect();
        here.sort();
        assert_eq!(here, [cut.as_str(), "bug"]);
        let mut here: Vec<_> = milestone_ops::list_by_repo(&db, 1, None)
            .await
            .unwrap()
            .into_iter()
            .map(|milestone| milestone.title)
            .collect();
        here.sort();
        assert_eq!(here, [cut.as_str(), "bug"]);
        assert_eq!(named(&stats.labels_failed)[..2], twins);
        assert_eq!(named(&stats.milestones_failed)[..2], twins);
        assert!(
            stats.labels_failed[0].reason.contains("255"),
            "{:?}",
            stats.labels_failed[0]
        );

        // An issue and a pull request find both by the names the source uses.
        let label_map = load_label_map(&db, 1).await.unwrap();
        let milestone_map = load_milestone_map(&db, 1).await.unwrap();
        let mut issue = github_issue(label(&long));
        issue.labels.push(label(&twins[0]));
        issue.milestone = Some(milestone(&long));
        import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &milestone_map,
            Some(&label_map),
            &mut stats,
        )
        .await
        .unwrap();
        let issue = issue_ops::find_by_repo_and_number(&db, 1, 41)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(issue.milestone_id, milestone_map.get(&cut).copied());
        let carried = crate::label::service::get_issue_labels(&db, issue.id)
            .await
            .unwrap();
        let carried: Vec<_> = carried.iter().map(|label| label.name.as_str()).collect();
        assert_eq!(carried, [cut.as_str()]);
        let mut pull = github_pr();
        pull.labels = issue_labels(&[&long, &twins[0], "bug"]);
        pull.milestone = Some(milestone(&twins[1]));
        import_github_pr_with_review_comments(
            &db,
            1,
            &pull,
            PullRequestThread {
                comments: &[],
                reviews: &[],
                review_comments: &[],
                dialect: ApiDialect::GitHub,
            },
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &milestone_map,
            Some(&label_map),
            &mut stats,
        )
        .await
        .unwrap();
        let pull = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, 1, 61)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pull.milestone_id, None);
        assert_eq!(
            pull.labels, None,
            "retired pull_requests.labels column must stay unwritten"
        );
        let carried_pr = rg_db::ops::pr_label_ops::get_label_names_by_pr_ids(&db, &[pull.id])
            .await
            .unwrap()
            .remove(&pull.id)
            .unwrap_or_default();
        assert_eq!(carried_pr, vec![cut.clone(), "bug".to_string()]);

        assert_eq!(shortened(&stats), [long.as_str(), long.as_str()]);
        let root = tempfile::tempdir().unwrap();
        let receipt =
            crate::import::receipt::build(&db, &root.path().join("o/r.git"), "github", &stats)
                .await
                .unwrap();
        for row in &receipt.objects[..2] {
            assert_eq!((row.imported, row.not_imported), (2, 2), "{row:?}");
        }
    }

    /// card_b4d057ac5a87: an import reads the milestones once and writes for as
    /// long as it takes. What it brought after somebody had deleted one of them
    /// named a milestone that was gone.
    #[tokio::test]
    async fn a_milestone_deleted_while_the_import_runs_is_named_by_nothing() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let milestone = |number: i64, title: &str| GitHubMilestone {
            number,
            title: title.to_string(),
            description: None,
            state: "open".to_string(),
            due_on: None,
            created_at: "2024-02-01T02:03:04Z".to_string(),
            updated_at: None,
            closed_at: None,
        };
        let milestones = [milestone(1, "kept"), milestone(2, "deleted")];
        stats.inventory.repo_id = Some(1);
        stats.inventory.milestones = Some(vec!["kept".to_string(), "deleted".to_string()]);
        let mut milestone_map = HashMap::new();
        import_github_milestones(&db, 1, &milestones, &mut milestone_map, &mut stats)
            .await
            .unwrap();
        milestone_ops::delete_by_id(&db, milestone_map["deleted"])
            .await
            .unwrap();

        for (nth, milestone) in milestones.into_iter().enumerate() {
            let expected = (milestone.title == "kept").then(|| milestone_map["kept"]);
            let mut issue = github_issue(issue_labels(&["bug"]).remove(0));
            issue.number += nth as i64;
            issue.labels.clear();
            issue.milestone = Some(milestone.clone());
            import_github_issue(
                &db,
                1,
                "importer",
                "imported",
                &issue,
                &[],
                IMPORTER_ID,
                &SourceOrigin::github_com(),
                &milestone_map,
                None,
                &mut stats,
            )
            .await
            .unwrap();
            let issue = issue_ops::find_by_repo_and_number(&db, 1, issue.number)
                .await
                .unwrap()
                .expect("the issue comes over either way");
            assert_eq!(issue.milestone_id, expected);

            let mut pull = github_pr();
            pull.number += nth as i64;
            pull.milestone = Some(milestone);
            import_github_pr(
                &db,
                1,
                &pull,
                &[],
                &[],
                IMPORTER_ID,
                &SourceOrigin::github_com(),
                &milestone_map,
                &mut stats,
            )
            .await
            .unwrap();
            let pull = rg_db::ops::pull_request_ops::find_by_repo_and_number(&db, 1, pull.number)
                .await
                .unwrap()
                .expect("the pull request comes over either way");
            assert_eq!(pull.milestone_id, expected);
        }
    }

    /// What the import writes names the repository, and that comes before the milestone,
    /// as in every other write that takes both. SQLite locks no rows, but the order of
    /// the writes is the same.
    #[tokio::test]
    async fn an_import_takes_the_repository_before_the_milestone() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let milestone = GitHubMilestone {
            number: 1,
            title: "planned".to_string(),
            description: None,
            state: "open".to_string(),
            due_on: None,
            created_at: "2024-02-01T02:03:04Z".to_string(),
            updated_at: None,
            closed_at: None,
        };
        let mut milestone_map = HashMap::new();
        let milestones = [milestone.clone()];
        import_github_milestones(&db, 1, &milestones, &mut milestone_map, &mut stats)
            .await
            .unwrap();
        db.execute_unprepared(
            "CREATE TABLE taken (id INTEGER PRIMARY KEY, what TEXT NOT NULL); \
             CREATE TRIGGER takes_repository AFTER UPDATE ON repositories \
             BEGIN INSERT INTO taken (what) VALUES ('repository'); END; \
             CREATE TRIGGER takes_milestone AFTER UPDATE ON milestones \
             BEGIN INSERT INTO taken (what) VALUES ('milestone'); END; \
             CREATE TRIGGER takes_object AFTER INSERT ON imported_objects \
             BEGIN INSERT INTO taken (what) VALUES ('object'); END;",
        )
        .await
        .unwrap();
        let taken = async || {
            let rows = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT what FROM taken ORDER BY id",
                ))
                .await
                .unwrap();
            db.execute_unprepared("DELETE FROM taken").await.unwrap();
            rows.iter()
                .map(|row| row.try_get::<String>("", "what").unwrap())
                .collect::<Vec<_>>()
        };
        let source = SourceOrigin::github_com();

        let mut issue = github_issue(issue_labels(&["bug"]).remove(0));
        issue.labels.clear();
        issue.milestone = Some(milestone.clone());
        import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[],
            IMPORTER_ID,
            &source,
            &milestone_map,
            None,
            &mut stats,
        )
        .await
        .unwrap();
        assert_eq!(taken().await[..3], ["repository", "milestone", "object"]);

        let mut pull = github_pr();
        pull.milestone = Some(milestone);
        import_github_pr(
            &db,
            1,
            &pull,
            &[],
            &[],
            IMPORTER_ID,
            &source,
            &milestone_map,
            &mut stats,
        )
        .await
        .unwrap();
        assert_eq!(taken().await[..3], ["repository", "milestone", "object"]);
    }

    fn issue_labels(names: &[&str]) -> Vec<GitHubLabel> {
        names
            .iter()
            .map(|name| GitHubLabel {
                id: 1,
                name: name.to_string(),
                color: "ee0701".to_string(),
                description: None,
            })
            .collect()
    }

    /// card_29b766cae56b: a label or milestone the target refused used to be a
    /// `warn!` and a smaller count under a plain "Import completed".
    #[tokio::test]
    async fn refused_labels_and_milestones_are_named_in_stats_and_stage() {
        let db = test_db().await;
        create_label(&db, 10, "already-here").await;
        refuse_insert(&db, "labels", "NEW.name LIKE 'refused%'").await;
        refuse_insert(&db, "milestones", "NEW.title LIKE 'Refused%'").await;
        let mut stats = ImportStats::default();

        let github_label = |name: &str| GitHubLabel {
            id: 1,
            name: name.to_string(),
            color: "ee0701".to_string(),
            description: None,
        };
        let gitlab_label = |name: &str| GitLabLabel {
            id: 2,
            name: name.to_string(),
            color: "#ee0701".to_string(),
            description: None,
            text_color: None,
        };
        let github_count = import_github_labels(
            &db,
            1,
            &[
                github_label("already-here"),
                github_label("bug"),
                github_label("refused-gh"),
            ],
            &mut stats,
        )
        .await
        .unwrap();
        let gitlab_count = import_gitlab_labels(
            &db,
            1,
            &[gitlab_label("triage"), gitlab_label("refused-gl")],
            &mut stats,
        )
        .await
        .unwrap();
        assert_eq!((github_count, gitlab_count), (1, 1));
        assert_eq!(
            named(&stats.labels_failed),
            ["refused-gh", "refused-gl"],
            "an existing label is skipped on purpose and is not a failure"
        );
        assert_eq!(
            stats.labels_failed[0].reason,
            "label creation failed; ask the instance operator to check the server log"
        );

        let github_milestone = |title: &str| GitHubMilestone {
            number: 31,
            title: title.to_string(),
            description: None,
            state: "open".to_string(),
            due_on: None,
            created_at: "2024-02-01T02:03:04Z".to_string(),
            updated_at: Some("2024-02-02T03:04:05Z".to_string()),
            closed_at: None,
        };
        let gitlab_milestone = |title: &str| GitLabMilestone {
            id: 32,
            iid: 32,
            title: title.to_string(),
            description: None,
            state: "active".to_string(),
            due_date: None,
            start_date: None,
            created_at: "2024-03-01T02:03:04Z".to_string(),
            updated_at: "2024-03-02T03:04:05Z".to_string(),
        };
        let mut milestone_map = HashMap::new();
        let github_count = import_github_milestones(
            &db,
            1,
            &[github_milestone("v1"), github_milestone("Refused GH")],
            &mut milestone_map,
            &mut stats,
        )
        .await
        .unwrap();
        let gitlab_count = import_gitlab_milestones(
            &db,
            1,
            &[gitlab_milestone("Refused GL"), gitlab_milestone("v2")],
            &mut milestone_map,
            &mut stats,
        )
        .await
        .unwrap();
        assert_eq!((github_count, gitlab_count), (1, 1));
        assert_eq!(
            named(&stats.milestones_failed),
            ["Refused GH", "Refused GL"]
        );
        assert!(milestone_map.contains_key("v1") && milestone_map.contains_key("v2"));
        assert!(!milestone_map.contains_key("Refused GH"));

        let stage = stats.completion_stage();
        assert!(
            stage.contains("2 label(s), 2 milestone(s) could not be imported"),
            "{stage}"
        );
        assert_ne!(stage, "Import completed");
        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["labels_failed"][0]["source"], "refused-gh");
        assert_eq!(json["milestones_failed"][1]["source"], "Refused GL");
        assert!(
            !json.to_string().contains("injected insert failure"),
            "the raw database error stays in the server log"
        );
    }

    /// card_1f7878b5a282: both providers wrote the source colour straight into
    /// the label row, so `#0;x:1;` from a hostile source became CSS in the
    /// target's pages.
    #[tokio::test]
    async fn imported_label_colours_pass_the_api_colour_rule() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let github_label = |name: &str, color: &str| GitHubLabel {
            id: 1,
            name: name.to_string(),
            color: color.to_string(),
            description: None,
        };
        let gitlab_label = |name: &str, color: &str| GitLabLabel {
            id: 2,
            name: name.to_string(),
            color: color.to_string(),
            description: None,
            text_color: None,
        };

        let github_count = import_github_labels(
            &db,
            1,
            &[
                github_label("gh-css", "0;x:1"),
                github_label("gh-upper", "ABCDEF"),
                github_label("gh-prefixed-css", "#0;x:1;"),
            ],
            &mut stats,
        )
        .await
        .unwrap();
        let gitlab_count = import_gitlab_labels(
            &db,
            1,
            &[
                gitlab_label("gl-css", "#0;x:1;"),
                gitlab_label("gl-short", "#F0a"),
                gitlab_label("gl-name", "red"),
            ],
            &mut stats,
        )
        .await
        .unwrap();

        assert_eq!((github_count, gitlab_count), (1, 1));
        assert_eq!(
            named(&stats.labels_failed),
            ["gh-css", "gh-prefixed-css", "gl-css", "gl-name"]
        );
        assert!(stats
            .labels_failed
            .iter()
            .all(|failure| failure.reason == "the label colour is not a #rrggbb hex string"));
        let mut stored: Vec<_> = label_ops::list_by_repo(&db, 1)
            .await
            .unwrap()
            .into_iter()
            .map(|label| (label.name, label.color))
            .collect();
        stored.sort();
        assert_eq!(
            stored,
            [
                ("gh-upper".to_string(), "#abcdef".to_string()),
                ("gl-short".to_string(), "#ff00aa".to_string()),
            ],
            "only normalised #rrggbb colours reach the label table"
        );
    }

    /// An issue without one of its comments is not the issue the source has, and
    /// nothing would bring the comment later. So a comment that cannot be saved
    /// takes its issue back, and the import names it (card_ec3b6261d072).
    #[tokio::test]
    async fn an_issue_is_written_with_all_its_comments_or_not_at_all() {
        let db = test_db().await;
        refuse_insert(&db, "issue_comments", "NEW.body = 'refused'").await;
        let mut stats = ImportStats::default();
        let issue = github_issue(GitHubLabel {
            id: 10,
            name: "bug".to_string(),
            color: "ee0701".to_string(),
            description: None,
        });
        let mut refused = github_comment(502);
        refused.body = Some("refused".to_string());
        import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &issue,
            &[github_comment(501), refused],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();
        assert_eq!(
            (stats.issues_imported, stats.issue_comments_imported),
            (0, 0)
        );
        assert_eq!(named(&stats.issues_failed), ["issue #41"]);
        assert!(stats.issues_failed[0].reason.contains("import again"));

        let mut system = gitlab_note(902);
        system.system = true;
        let mut refused = gitlab_note(903);
        refused.body = Some("refused".to_string());
        import_gitlab_issue(
            &db,
            1,
            "importer",
            "imported",
            &gitlab_issue("bug"),
            &[gitlab_note(901), system.clone(), refused],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();
        assert_eq!(named(&stats.issues_failed), ["issue #41", "issue #52"]);
        assert!(issue::Entity::find().all(&db).await.unwrap().is_empty());
        assert!(
            issue_comment::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty(),
            "a comment is left without its issue"
        );
        let records = rg_db::entities::imported_object::Entity::find();
        assert!(records.all(&db).await.unwrap().is_empty());
        let stage = stats.completion_stage();
        assert!(stage.contains("2 issue(s)"), "{stage}");

        let mut stats = ImportStats::default();
        import_gitlab_issue(
            &db,
            1,
            "importer",
            "imported",
            &gitlab_issue("bug"),
            &[gitlab_note(901), system],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();
        assert_eq!(
            (
                stats.issues_imported,
                stats.issue_comments_imported,
                stats.system_notes_skipped
            ),
            (1, 1, 1)
        );
    }

    /// A pull request's conversation lands on the pull request. It used to be
    /// written to `issue_comments` under the pull request's id — an id from a
    /// different table — and so showed up under an unrelated issue.
    #[tokio::test]
    async fn pull_request_conversation_lands_on_the_pull_request_not_on_an_issue() {
        let db = test_db().await;
        // An issue in another repository holding the id the pull request will
        // get. Before the fix the comments surfaced under it.
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(2, 1, 'elsewhere', 0, 'main', 0, 0, '2024-01-01', '2024-01-01')"
                .to_string(),
        ))
        .await
        .unwrap();
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO issues(id, repo_id, number, title, state, author_id, created_at, updated_at) \
             VALUES(1, 2, 1, 'unrelated', 'open', 1, '2024-01-01', '2024-01-01')"
                .to_string(),
        ))
        .await
        .unwrap();
        let mut stats = ImportStats::default();

        let review = |id: i64, state: &str, submitted_at: Option<&str>| GitHubReview {
            id,
            user: None,
            state: state.to_string(),
            body: Some(format!("review {id}")),
            submitted_at: submitted_at.map(str::to_string),
        };
        import_github_pr(
            &db,
            1,
            &github_pr(),
            &[github_comment(601)],
            &[
                review(701, "APPROVED", Some("2024-01-05T00:00:00Z")),
                review(702, "CHANGES_REQUESTED", Some("2024-01-05T00:00:00Z")),
                review(703, "PENDING", None),
            ],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            &mut stats,
        )
        .await
        .unwrap();

        let mut system = gitlab_note(912);
        system.system = true;
        import_gitlab_mr(
            &db,
            1,
            &gitlab_mr(),
            &gitlab_threads([gitlab_note(911), system]),
            &[],
            IMPORTER_ID,
            &SourceOrigin::gitlab_com(),
            &HashMap::new(),
            None,
            &mut stats,
        )
        .await
        .unwrap();

        assert!(
            rg_db::ops::issue_comment_ops::list_by_issue(&db, 1)
                .await
                .unwrap()
                .is_empty(),
            "no pull-request comment may surface under an issue"
        );
        let prs = rg_db::entities::pull_request::Entity::find()
            .all(&db)
            .await
            .unwrap();
        assert_eq!(prs.len(), 2);
        let reviews = rg_db::entities::pr_review::Entity::find()
            .all(&db)
            .await
            .unwrap();
        let conversation: Vec<(i64, &str, Option<&str>)> = reviews
            .iter()
            .filter(|review| review.action == "comment")
            .map(|review| (review.pr_id, review.action.as_str(), review.body.as_deref()))
            .collect();
        assert_eq!(
            conversation,
            [
                (prs[0].id, "comment", Some("comment")),
                (prs[1].id, "comment", Some("note")),
            ]
        );
        assert_eq!(stats.pr_comments_imported, 2);
        assert_eq!(stats.issue_comments_imported, 0);
        assert_eq!(stats.pr_reviews_imported, 2);
        assert_eq!(stats.system_notes_skipped, 1);
        assert!(stats.comments_failed.is_empty());
        assert!(
            stats.pr_reviews_failed.is_empty(),
            "an unsubmitted PENDING draft is not a lost review"
        );
    }

    /// As with an issue's comments: a review that cannot be saved takes its
    /// pull request back.
    #[tokio::test]
    async fn a_pull_request_is_written_with_all_that_is_on_it_or_not_at_all() {
        let db = test_db().await;
        refuse_insert(&db, "pr_reviews", "NEW.action = 'request_changes'").await;
        let mut stats = ImportStats::default();
        let review = |id: i64, state: &str| GitHubReview {
            id,
            user: None,
            state: state.to_string(),
            body: None,
            submitted_at: Some("2024-01-05T00:00:00Z".to_string()),
        };
        import_github_pr(
            &db,
            1,
            &github_pr(),
            &[github_comment(601)],
            &[review(701, "APPROVED"), review(702, "CHANGES_REQUESTED")],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            &mut stats,
        )
        .await
        .unwrap();
        assert_eq!(named(&stats.prs_failed), ["pull request #61"]);
        assert_eq!(
            (
                stats.prs_imported,
                stats.pr_comments_imported,
                stats.pr_reviews_imported
            ),
            (0, 0, 0)
        );
        let pull_requests = rg_db::entities::pull_request::Entity::find();
        assert!(pull_requests.all(&db).await.unwrap().is_empty());
        assert!(pr_review::Entity::find().all(&db).await.unwrap().is_empty());
    }

    /// The names and commits of a pull request go to git later, so what is not
    /// one is not stored as one.
    #[tokio::test]
    async fn a_pull_request_between_things_git_could_not_have_is_named() {
        let db = test_db().await;
        let mut stats = ImportStats::default();
        let mut no_branch = github_pr();
        no_branch.number = 1;
        no_branch.base.ref_name = "main..other".to_string();
        let mut no_commit = github_pr();
        no_commit.number = 2;
        no_commit.head.sha = "--upload-pack=/bin/true".to_string();
        for pr in [no_branch, no_commit] {
            import_github_pr(
                &db,
                1,
                &pr,
                &[],
                &[],
                IMPORTER_ID,
                &SourceOrigin::github_com(),
                &HashMap::new(),
                &mut stats,
            )
            .await
            .unwrap();
        }
        assert_eq!(
            named(&stats.prs_failed),
            ["pull request #1", "pull request #2"]
        );
        let pull_requests = rg_db::entities::pull_request::Entity::find();
        assert!(pull_requests.all(&db).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn disabling_label_import_does_not_smuggle_labels_in_through_issues() {
        let db = test_db().await;
        let bug = create_label(&db, 10, "bug").await;

        import_github_issue(
            &db,
            1,
            "importer",
            "imported",
            &github_issue(GitHubLabel {
                id: 10,
                name: bug.name,
                color: "ee0701".to_string(),
                description: None,
            }),
            &[],
            IMPORTER_ID,
            &SourceOrigin::github_com(),
            &HashMap::new(),
            None,
            &mut ImportStats::default(),
        )
        .await
        .unwrap();

        let imported = issue_ops::find_by_repo_and_number(&db, 1, 41)
            .await
            .unwrap()
            .unwrap();
        assert!(crate::label::service::get_issue_labels(&db, imported.id)
            .await
            .unwrap()
            .is_empty());
    }
}

#[cfg(test)]
mod target_repo_resolution_tests {
    use super::*;

    /// The first lookup is the branch decision: its failure must not be
    /// rewritten as `None` and followed by the owner-resolution/create path.
    ///
    /// A closed real SQLite pool exercises the production query stack. The
    /// first-lookup context is the distinguishing assertion: the old
    /// `.unwrap_or(None)` implementation swallowed it, retried the owner query,
    /// and returned that later error instead.
    #[tokio::test]
    async fn a_failed_existing_repo_lookup_does_not_enter_the_create_branch() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("open SQLite pool");
        let closed_db = db.clone();
        db.close().await.expect("close SQLite pool");
        let repo_root = tempfile::tempdir().expect("temporary repository root");

        let error = resolve_or_create_target_repo(
            &closed_db,
            None,
            None,
            "alice",
            "widgets",
            repo_root.path(),
            Default::default(),
        )
        .await
        .expect_err("the failed existence check must abort target resolution");

        assert_eq!(
            error.to_string(),
            "failed to look up existing target repository"
        );
        assert!(
            !repo_root.path().join("alice/widgets.git").exists(),
            "a failed existence check entered the repository creation branch"
        );
    }
}

/// card_a3ce6a2363a7: an import is a detached worker that resolves its target
/// once and reaches `git` later. Deleting the repository underneath it must not
/// leave the upstream cloned back under `<owner>/<name>.git` — the canonical
/// name the next repository of that name will claim.
///
/// The two guards are asserted separately because they close different windows:
/// the anchor stops the pass from resolving a *second* time and re-creating the
/// target, and the pre-`git` recheck stops the clone when the repository goes
/// away after resolution. The third test is the one that keeps the pair honest
/// — an import accepted for a name that never existed still creates it.
#[cfg(test)]
mod import_target_lifecycle_tests {
    use super::*;
    use sea_orm::{ConnectionTrait, Database, Statement};

    /// One user, `importer`, owning one repository, `importer/imported`.
    async fn lifecycle_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("open SQLite pool");
        rg_db::run_migrations(&db).await.expect("run migrations");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES(1, 'importer', 'importer@example.com', 'x', 0, 1, '2024-01-01 00:00:00', '2024-01-01 00:00:00')"
                .to_string(),
        ))
        .await
        .expect("seed the importing user");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(1, 1, 'imported', 0, 'main', 0, 0, '2024-01-01 00:00:00', '2024-01-01 00:00:00')"
                .to_string(),
        ))
        .await
        .expect("seed the target repository");
        db
    }

    async fn stored_task(
        db: &DatabaseConnection,
        repo_id: Option<i64>,
        platform: &str,
        source_url: &str,
        status: &str,
        import_repo: bool,
        import_wiki: bool,
    ) -> ImportTask {
        let now = Utc::now();
        import_task_ops::create(
            db,
            import_task::ActiveModel {
                user_id: Set(1),
                repo_id: Set(repo_id),
                platform: Set(platform.to_string()),
                source_url: Set(source_url.to_string()),
                target_owner: Set("importer".to_string()),
                target_name: Set("imported".to_string()),
                status: Set(status.to_string()),
                progress: Set(0),
                stage: Set(None),
                error: Set(None),
                import_repo: Set(import_repo),
                import_issues: Set(false),
                import_pull_requests: Set(false),
                import_wiki: Set(import_wiki),
                import_releases: Set(false),
                import_labels: Set(false),
                import_milestones: Set(false),
                stats: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("seed the import task")
    }

    async fn running_task(db: &DatabaseConnection, repo_id: Option<i64>) -> ImportTask {
        stored_task(
            db,
            repo_id,
            "git",
            "https://example.invalid/importer/imported.git",
            "cloning",
            true,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn a_stored_native_git_wiki_task_fails_at_the_worker_boundary() {
        let db = lifecycle_db().await;
        let task = stored_task(
            &db,
            Some(1),
            "github",
            "git://does-not-resolve.invalid/importer/imported.git",
            "pending",
            false,
            true,
        )
        .await;
        let directory = tempfile::tempdir().expect("temporary repository root");
        let repo_root = directory.path().join("repos");
        let http_origin = "http://does-not-resolve.invalid".to_string();
        let trusted_origins =
            crate::import::trust::TrustedImportOrigins::parse(std::slice::from_ref(&http_origin))
                .expect("HTTP reachability exception");
        let transport_policy =
            crate::import::trust::ImportTransportPolicy::parse(std::slice::from_ref(&http_origin))
                .expect("HTTP confidentiality exception");

        let error = run_import(
            &db,
            &task,
            Importer::from(1),
            &repo_root,
            None,
            Default::default(),
            &trusted_origins,
            &transport_policy,
            Default::default(),
        )
        .await
        .expect_err("a legacy native-Git task must fail before its wiki path");

        let typed = error
            .downcast_ref::<crate::error::InvalidRequest>()
            .expect("the worker reported transport policy, not a later API or git failure");
        assert!(typed.message.contains("git://"));
        assert!(typed.message.contains("HTTP-only"));
        let stored = import_task_ops::find_by_id(&db, task.id)
            .await
            .expect("re-read stored import task")
            .expect("stored import task still exists");
        assert_eq!(stored.status, "pending");
        assert_eq!(stored.progress, 0);
        assert_eq!(stored.stage, None);
        assert!(
            !repo_root.exists(),
            "the rejected legacy task reached repository or wiki staging"
        );
    }

    #[tokio::test]
    async fn an_anchored_import_does_not_recreate_a_target_deleted_after_it_started() {
        let db = lifecycle_db().await;
        let repo_root = tempfile::tempdir().expect("temporary repository root");
        rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
            &db,
            1,
            Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
        )
        .await
        .expect("delete the target repository");

        let error = resolve_or_create_target_repo(
            &db,
            None,
            Some(1),
            "importer",
            "imported",
            repo_root.path(),
            Default::default(),
        )
        .await
        .expect_err("an anchored import must not resolve its target a second time");

        assert!(
            error
                .to_string()
                .contains("was deleted after this import started"),
            "the pass failed for some other reason: {error:#}"
        );
        assert!(
            !repo_root.path().join("importer").exists(),
            "the import rebuilt the namespace the deletion retired"
        );
    }

    #[tokio::test]
    async fn the_clone_step_refuses_a_target_deleted_between_resolution_and_git() {
        let db = lifecycle_db().await;
        let repo_root = tempfile::tempdir().expect("temporary repository root");
        let task = running_task(&db, Some(1)).await;
        rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
            &db,
            1,
            Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
        )
        .await
        .expect("delete the target repository mid-pass");

        let mut stats = ImportStats::default();
        let trusted_origins = crate::import::trust::TrustedImportOrigins::default();
        let error = clone_into_target(
            &db,
            &task,
            &Patience::of_import(&db, task.id, Importer::from(1)),
            1,
            "https://example.invalid/importer/imported.git",
            &trusted_origins,
            repo_root.path(),
            "",
            90,
            &mut stats,
            Default::default(),
        )
        .await
        .expect_err("the clone must not run for a repository that no longer exists");

        assert!(
            error
                .to_string()
                .contains("was deleted while this import was running"),
            "the clone step failed for some other reason: {error:#}"
        );
        assert!(
            !stats.repo_cloned,
            "the pass reported a clone it never made"
        );
        // `clone_repo` creates the namespace directory before it spawns `git`,
        // so an untouched repository root is the evidence that the recheck ran
        // *before* the subprocess and not merely that the bogus URL failed.
        assert!(
            !repo_root.path().join("importer").exists(),
            "the clone reached `git` for a repository that no longer exists"
        );
    }

    /// The anchor only closes the window if it is written when the import is
    /// accepted: a task that first learns its `repo_id` from its own worker has
    /// nothing to compare against by the time the target could be gone.
    ///
    /// The source is a `.invalid` host and nothing is selected for import, so
    /// the detached pass never reaches the network.
    #[tokio::test]
    async fn start_import_anchors_the_task_to_a_target_that_already_exists() {
        let db = lifecycle_db().await;
        let repo_root = tempfile::tempdir().expect("temporary repository root");

        let existing = start_import(
            &db,
            &Default::default(),
            1,
            "git".to_string(),
            "https://source.invalid/upstream.git".to_string(),
            ImportTarget::named(&db, "importer", "imported")
                .await
                .unwrap(),
            None,
            Default::default(),
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            &Default::default(),
            &Default::default(),
            repo_root.path(),
            Default::default(),
        )
        .await
        .expect("start an import into an existing repository");
        assert_eq!(
            existing.repo_id,
            Some(1),
            "the import was accepted unanchored, so no later check can tell \
             'the target is gone' from 'it was never there'"
        );

        let fresh = start_import(
            &db,
            &Default::default(),
            1,
            "git".to_string(),
            "https://source.invalid/upstream.git".to_string(),
            ImportTarget::named(&db, "importer", "brand-new")
                .await
                .unwrap(),
            None,
            Default::default(),
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            &Default::default(),
            &Default::default(),
            repo_root.path(),
            Default::default(),
        )
        .await
        .expect("start an import into a name that does not exist yet");
        assert_eq!(
            fresh.repo_id, None,
            "an import accepted for a name that does not exist yet must stay \
             free to create it"
        );
    }

    /// The repository that was found and asked for has given its name to another one
    /// since: nothing is started, neither for the one nor for the other.
    #[tokio::test]
    async fn start_import_is_for_the_repository_that_was_found() {
        use rg_db::entities::repository;
        use sea_orm::ActiveModelTrait as _;

        let db = lifecycle_db().await;
        let repo_root = tempfile::tempdir().unwrap();
        let target = ImportTarget::named(&db, "importer", "imported");
        let target = target.await.unwrap();
        let found = target.repository.clone().expect("it is there");
        let mut renamed: repository::ActiveModel = found.clone().into();
        renamed.name = Set("gone".to_string());
        renamed.update(&db).await.unwrap();
        let mut taken: repository::ActiveModel = found.into();
        taken.id = sea_orm::NotSet;
        rg_db::ops::repo_ops::create(&db, taken).await.unwrap();

        let refused = start_import(
            &db,
            &Default::default(),
            1,
            "git".to_string(),
            "https://source.invalid/upstream.git".to_string(),
            target,
            None,
            Default::default(),
            true,
            false,
            false,
            false,
            false,
            false,
            false,
            &Default::default(),
            &Default::default(),
            repo_root.path(),
            Default::default(),
        )
        .await
        .unwrap_err();
        assert!(refused.is::<crate::error::TryAgain>(), "{refused:#}");
        let tasks = import_task_ops::find_by_user(&db, 1, 100).await.unwrap();
        assert!(tasks.is_empty(), "an import was started");
    }

    /// card_2d0bf653507d: the import history renders `source_url` as the link
    /// to the source, so a scheme the worker would refuse later must not get a
    /// row in the first place — whoever called `start_import`.
    #[tokio::test]
    async fn start_import_refuses_a_non_git_scheme_before_writing_the_task() {
        let db = lifecycle_db().await;
        let repo_root = tempfile::tempdir().expect("temporary repository root");

        for source_url in [
            "javascript:alert(document.cookie)",
            "JavaScript://example.com/%0aalert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///srv/upstream.git",
        ] {
            let error = start_import(
                &db,
                &Default::default(),
                1,
                "git".to_string(),
                source_url.to_string(),
                ImportTarget::named(&db, "importer", "imported")
                    .await
                    .unwrap(),
                None,
                Default::default(),
                true,
                false,
                false,
                false,
                false,
                false,
                false,
                &Default::default(),
                &Default::default(),
                repo_root.path(),
                Default::default(),
            )
            .await
            .expect_err("a non-git scheme must be refused at admission");
            assert!(
                error
                    .downcast_ref::<crate::error::InvalidRequest>()
                    .is_some(),
                "`{source_url}` must be the caller's error, not ours: {error:#}"
            );
        }
        assert!(
            import_task_ops::find_by_user(&db, 1, 100)
                .await
                .expect("list import tasks")
                .is_empty(),
            "a refused source still left a task row for the history to link"
        );
    }

    #[tokio::test]
    async fn an_unanchored_import_still_creates_the_target_it_was_accepted_for() {
        let db = lifecycle_db().await;
        let repo_root = tempfile::tempdir().expect("temporary repository root");

        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "fresh",
            repo_root.path(),
            Default::default(),
        )
        .await
        .expect("an import accepted for a name that does not exist yet creates it");

        assert_ne!(
            repo_id, 1,
            "a new name must not resolve to the existing repo"
        );
        assert!(
            repo_root.path().join("importer/fresh.git/HEAD").exists(),
            "the create branch no longer initialises the target repository"
        );
    }

    /// The import begins some time after it was asked for, and the right to create a
    /// repository in the organization may be gone by then.
    #[tokio::test]
    async fn an_import_creates_nothing_in_an_organization_on_a_right_that_is_gone() {
        let db = lifecycle_db().await;
        db.execute_unprepared(
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, \
             created_at, updated_at) VALUES(2, 'boss', 'boss@example.com', 'x', 0, 1, \
             '2024-01-01 00:00:00', '2024-01-01 00:00:00')",
        )
        .await
        .expect("seed the owner");
        let org = org_ops::create_org(&db, "team", None, None, 2, "public")
            .await
            .expect("an organization");
        org_ops::add_org_member(&db, org.id, 1, "member")
            .await
            .expect("a member");
        let repo_root = tempfile::tempdir().expect("temporary repository root");
        let resolve = async |by: Option<i64>, name: &str| {
            resolve_or_create_target_repo(
                &db,
                by,
                None,
                "team",
                name,
                repo_root.path(),
                Default::default(),
            )
            .await
        };

        let refusal = resolve(Some(1), "fresh").await.expect_err("a member");
        assert!(
            refusal.is::<rg_db::ops::administration_ops::NotAdministrator>(),
            "{refusal:#}"
        );
        assert!(!repo_root.path().join("team/fresh.git").exists());
        let row = crate::repo::service::find_repo_by_owner_name(&db, "team", "fresh").await;
        assert!(row.expect("look for the row").is_none());

        resolve(None, "by-the-operator")
            .await
            .expect("nobody asks here");
        db.execute_unprepared("UPDATE organizations SET members_can_create_repos = 1")
            .await
            .expect("let the members create");
        resolve(Some(1), "fresh").await.expect("with the right");
    }
}

/// card_309ae53b1f5a: the import's whole reason for existing is that the
/// upstream's objects end up in the target repository. Every test above this
/// one asserts that a clone *did not* run; these assert that it did, against a
/// real local bare source rather than a mock, because the defect was that no
/// `git` ever ran and a mock would have hidden exactly that.
#[cfg(test)]
mod clone_effect_tests {
    use super::*;
    use crate::test_support::CapturedLogs;
    use sea_orm::{ConnectionTrait, Database, Statement};

    fn git(args: &[&str], cwd: Option<&Path>) {
        global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(args, cwd)
            .expect("run git")
            .ensure_success()
            .expect("git command succeeds");
    }

    /// A bare repository holding one commit on `main`, standing in for the
    /// upstream an import is pointed at.
    fn upstream_with_a_commit(bare_path: &Path) -> String {
        upstream_with_a_commit_on(bare_path, "main")
    }

    /// The same fixture on a named default branch. Most upstreams are on
    /// `main`, which is also what `create_repo` writes into the row — so a
    /// fixture that only ever uses `main` cannot tell a column that tracks the
    /// clone from one that never moved.
    fn upstream_with_a_commit_on(bare_path: &Path, branch: &str) -> String {
        let bare_arg = bare_path.to_str().expect("UTF-8 bare path");
        git(&["init", "-q", "--bare", "-b", branch, bare_arg], None);

        let worktree = tempfile::tempdir().expect("upstream worktree");
        let path = worktree.path();
        let path_arg = path.to_str().expect("UTF-8 worktree path");
        git(&["init", "-q", "-b", branch, path_arg], None);
        git(&["config", "user.name", "Import fixture"], Some(path));
        git(
            &["config", "user.email", "import-fixture@example.invalid"],
            Some(path),
        );
        std::fs::write(path.join("README.md"), "upstream\n").expect("write upstream file");
        git(&["add", "."], Some(path));
        git(&["commit", "-qm", "upstream commit"], Some(path));
        git(&["remote", "add", "origin", bare_arg], Some(path));
        git(&["push", "-q", "origin", branch], Some(path));

        let head = global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(&["rev-parse", "HEAD"], Some(path))
            .expect("read the upstream commit");
        head.ensure_success().expect("rev-parse succeeds");
        head.stdout_str().trim().to_string()
    }

    /// Push a commit that no branch holds to `refname` in the upstream at
    /// `bare_path` — the head of a pull request whose branch was deleted after
    /// it merged — and return its id.
    fn upstream_pull_head(bare_path: &Path, refname: &str) -> String {
        let worktree = tempfile::tempdir().expect("pull request worktree");
        let path = worktree.path();
        let bare_arg = bare_path.to_str().expect("UTF-8 bare path");
        git(&["clone", "-q", bare_arg, path.to_str().unwrap()], None);
        git(&["config", "user.name", "Import fixture"], Some(path));
        git(
            &["config", "user.email", "import-fixture@example.invalid"],
            Some(path),
        );
        git(&["checkout", "-q", "-b", "feature"], Some(path));
        std::fs::write(path.join("feature.txt"), "only in the pull request\n").unwrap();
        git(&["add", "."], Some(path));
        git(&["commit", "-qm", "pull request commit"], Some(path));
        git(
            &["push", "-q", "origin", &format!("HEAD:{refname}")],
            Some(path),
        );
        let head = global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(&["rev-parse", "HEAD"], Some(path))
            .expect("read the pull request commit");
        head.ensure_success().expect("rev-parse succeeds");
        head.stdout_str().trim().to_string()
    }

    fn holds_commit(repository: &Path, commit: &str) -> bool {
        global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(
                &["cat-file", "-e", &format!("{commit}^{{commit}}")],
                Some(repository),
            )
            .expect("run git cat-file")
            .success()
    }

    fn refs_under(repository: &Path, prefix: &str) -> String {
        let output = global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(
                &["for-each-ref", "--format=%(refname) %(objectname)", prefix],
                Some(repository),
            )
            .expect("run git for-each-ref");
        output.ensure_success().expect("for-each-ref succeeds");
        output.stdout_str().trim().to_string()
    }

    /// `git clone --bare` brings branches and tags only, so the commits of a
    /// pull request whose branch was deleted after it merged never reached the
    /// imported repository: the pull request row named a head the repository
    /// did not hold (card_e67736328cfd). The import now keeps every source
    /// head under the server-private `refs/imported-pulls/`, and never under
    /// `refs/pull/`, the name the server gives pipelines.
    #[tokio::test]
    async fn an_import_keeps_the_heads_of_pull_requests_no_branch_holds() {
        for (source, source_ref, kept_ref) in [
            (
                SourcePullHeads::GitHub,
                "refs/pull/7/head",
                "refs/imported-pulls/7/head",
            ),
            (
                SourcePullHeads::GitLab,
                "refs/merge-requests/3/head",
                "refs/imported-pulls/3/head",
            ),
        ] {
            let directory = tempfile::tempdir().expect("tempdir");
            let upstream = directory.path().join("upstream.git");
            upstream_with_a_commit(&upstream);
            let pull_head = upstream_pull_head(&upstream, source_ref);
            let repo_root = directory.path().join("repos");

            let cloned = clone_repo_with_pull_heads(
                // `file://`, not the path: a clone from a local path copies the
                // whole object directory, unreachable commits included, and would
                // hold the pull request's commit whatever the fetch did.
                crate::net::GuardedGitRemote::unbound_for_test(&format!(
                    "file://{}",
                    upstream.display()
                )),
                &repo_root,
                "importer",
                "site",
                None,
                Some(source),
                std::future::ready(Ok(())),
            )
            .await
            .expect("the import clones");

            assert_eq!(cloned.outcome, CloneOutcome::Cloned);
            assert_eq!(
                cloned.pull_heads,
                Some(PullHeadsFetch::Fetched(1)),
                "{source:?}"
            );
            let target = repo_root.join("importer/site.git");
            assert!(
                holds_commit(&target, &pull_head),
                "{source:?}: the pull request's head commit is not in the imported repository"
            );
            assert_eq!(
                refs_under(&target, IMPORTED_PULL_HEADS_PREFIX),
                format!("{kept_ref} {pull_head}")
            );
            assert_eq!(
                refs_under(&target, "refs/pull/"),
                "",
                "the pipelines' namespace holds no refs"
            );
            assert_eq!(refs_under(&target, "refs/merge-requests/"), "");
            assert!(
                rg_git::ref_advertisement::is_server_private(kept_ref),
                "the kept heads are not advertised to clients"
            );
        }
    }

    /// A source with a lot to send and a pull request, at `directory`.
    fn big_upstream(directory: &Path) -> std::path::PathBuf {
        let upstream = directory.join("upstream.git");
        upstream_with_a_commit(&upstream);
        upstream_pull_head(&upstream, "refs/pull/7/head");
        let worktree = directory.join("work");
        let path = Some(worktree.as_path());
        let upstream_arg = upstream.to_str().unwrap();
        git(
            &["clone", "-q", upstream_arg, worktree.to_str().unwrap()],
            None,
        );
        crate::test_support::write_a_lot(&worktree);
        git(&["config", "user.name", "Import fixture"], path);
        git(
            &["config", "user.email", "import-fixture@example.invalid"],
            path,
        );
        git(&["add", "."], path);
        git(&["commit", "-qm", "a lot"], path);
        git(&["push", "-q", "origin", "main"], path);
        upstream
    }

    async fn clone_without_hurry(
        upstream: &Path,
        repo_root: &Path,
        silent_after: Option<usize>,
    ) -> Result<ClonedRepository> {
        clone_repo_with_pull_heads(
            crate::net::GuardedGitRemote::unbound_for_test(
                &crate::test_support::spawn_unhurried_git_remote(upstream, silent_after),
            ),
            repo_root,
            "importer",
            "site",
            None,
            Some(SourcePullHeads::GitHub),
            std::future::ready(Ok(())),
        )
        .await
    }

    /// card_4daf63cdfe5d: a big source could never be imported, because its
    /// clone got the time of any git command.
    #[tokio::test]
    async fn an_import_may_take_longer_than_a_command_as_long_as_it_moves() {
        crate::test_support::hurry_git();
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = big_upstream(directory.path());
        let started = std::time::Instant::now();
        let cloned = clone_without_hurry(&upstream, &directory.path().join("repos"), None)
            .await
            .expect("the source was sending all the time");
        assert_eq!(cloned.outcome, CloneOutcome::Cloned);
        assert_eq!(cloned.pull_heads, Some(PullHeadsFetch::Fetched(1)));
        assert!(started.elapsed() > std::time::Duration::from_secs(4));
    }

    #[tokio::test]
    async fn an_import_whose_source_fell_silent_is_stopped() {
        crate::test_support::hurry_git();
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = big_upstream(directory.path());
        let started = std::time::Instant::now();
        let error =
            clone_without_hurry(&upstream, &directory.path().join("repos"), Some(64 * 1024))
                .await
                .err()
                .expect("the source never sent the rest");
        assert!(
            format!("{error:#}").contains("sent and took nothing for 3s"),
            "{error:#}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    /// Whoever cancels an import, or stops the server, does not wait for the
    /// source to finish.
    #[tokio::test]
    async fn a_clone_nobody_waits_for_any_more_is_stopped() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = big_upstream(directory.path());
        let repo_root = directory.path().join("repos");
        let staged = || {
            std::fs::read_dir(repo_root.join("importer"))
                .map(|entries| entries.count())
                .unwrap_or_default()
        };
        let import = tokio::spawn({
            let repo_root = repo_root.clone();
            async move { clone_without_hurry(&upstream, &repo_root, Some(64 * 1024)).await }
        });
        let wait_for = |count: usize| async move {
            for _ in 0..200 {
                if staged() == count {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            false
        };
        assert!(wait_for(1).await, "the clone never began");
        import.abort();
        assert!(wait_for(0).await, "git is still at it");
    }

    /// The next start takes an import whose lock is free for interrupted, so
    /// its git has to be over by then.
    #[tokio::test]
    async fn an_import_is_stopped_with_its_server() {
        use crate::operation_lock::{attempt, Subject};

        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = big_upstream(directory.path());
        let repo_root = directory.path().join("repos");
        let staged = || {
            std::fs::read_dir(repo_root.join("importer"))
                .map(|entries| entries.count())
                .unwrap_or_default()
        };
        let workers = ImportWorkerRegistry::default();
        let at_work = |id| crate::import::abandoned::take_to_work(&repo_root, id);
        let import = {
            let repo_root = repo_root.clone();
            async move {
                clone_without_hurry(&upstream, &repo_root, Some(64 * 1024))
                    .await
                    .map(drop)
                    .expect("nobody is to hear how it went");
            }
        };
        workers
            .spawn(1, at_work(1).await.expect("lock"), import)
            .expect("begin");
        for _ in 0..200 {
            if staged() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(staged(), 1, "the clone never began");

        tokio::time::timeout(std::time::Duration::from_secs(20), workers.stop())
            .await
            .expect("the server waits for the source");
        assert_eq!(staged(), 0, "git was still at it");
        let free = attempt(&repo_root, Subject::Import(1)).await.expect("ask");
        assert!(free.is_some(), "the next start would wait for it");
        let late = workers.spawn(2, at_work(2).await.expect("lock"), async {});
        assert!(late.is_err(), "it would run without the database");
    }

    /// The word that an import is over comes from a thread of its own as a rule, and
    /// whoever waits for it goes on beside that thread. Here it stops in between.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_import_that_is_over_has_let_go_of_its_lock() {
        use crate::operation_lock::{attempt, Subject};

        let directory = tempfile::tempdir().expect("tempdir");
        let registry = ImportWorkerRegistry::default();
        let at_work = crate::import::abandoned::take_to_work(directory.path(), 1).await;
        let finished = CancellationToken::new();
        let guard = WorkerGuard::new(&registry, 1, finished.clone(), at_work.expect("lock"));

        let workers = registry.workers.lock().expect("workers");
        let ending = std::thread::spawn(move || drop(guard));
        finished.cancelled().await;
        let free = attempt(directory.path(), Subject::Import(1)).await;
        drop(workers);
        ending.join().expect("the import ends");
        assert!(free.expect("ask").is_some(), "it still holds the lock");
    }

    /// One import can take hours now, and the next one into the same account
    /// neither waits for it nor is refused its cancelling meanwhile.
    #[tokio::test]
    async fn a_long_import_does_not_hold_up_another_one_of_its_owner() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = big_upstream(directory.path());
        let repo_root = directory.path().join("repos");
        let long = tokio::spawn({
            let (upstream, repo_root) = (upstream.clone(), repo_root.clone());
            async move { clone_without_hurry(&upstream, &repo_root, Some(64 * 1024)).await }
        });
        for _ in 0..200 {
            let begun = std::fs::read_dir(repo_root.join("importer"))
                .is_ok_and(|mut entries| entries.next().is_some());
            if begun {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let other = clone_repo(
            crate::net::GuardedGitRemote::unbound_for_test(upstream.to_str().unwrap()),
            &repo_root,
            "importer",
            "other",
            None,
        );
        let other = tokio::time::timeout(std::time::Duration::from_secs(20), other).await;
        assert!(!long.is_finished(), "the long one was to be under way");
        long.abort();
        let other = other.expect("the other import waits for the long one");
        assert_eq!(other.expect("clone"), CloneOutcome::Cloned);
    }

    /// Without pull requests to import there is nothing for a head to belong
    /// to, and the clone stays what `git clone --bare` makes.
    #[tokio::test]
    async fn an_import_without_pull_requests_fetches_no_heads() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        upstream_with_a_commit(&upstream);
        let pull_head = upstream_pull_head(&upstream, "refs/pull/7/head");
        let repo_root = directory.path().join("repos");

        let cloned = clone_repo_with_pull_heads(
            // `file://`, not the path: a clone from a local path copies the
            // whole object directory, unreachable commits included, and would
            // hold the pull request's commit whatever the fetch did.
            crate::net::GuardedGitRemote::unbound_for_test(&format!(
                "file://{}",
                upstream.display()
            )),
            &repo_root,
            "importer",
            "site",
            None,
            None,
            std::future::ready(Ok(())),
        )
        .await
        .expect("the import clones");

        assert_eq!(cloned.pull_heads, None);
        let target = repo_root.join("importer/site.git");
        assert_eq!(refs_under(&target, IMPORTED_PULL_HEADS_PREFIX), "");
        assert!(!holds_commit(&target, &pull_head));
    }

    /// A clone past `[imports].max_clone_size_mb` is refused naming that key,
    /// and neither its staging nor a target is left in the owner directory —
    /// the staging guard removes what the killed clone wrote.
    #[tokio::test]
    async fn a_clone_past_the_import_budget_is_refused_and_leaves_nothing() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        let upstream_arg = upstream.to_str().expect("UTF-8 path");
        git(&["init", "-q", "--bare", "-b", "main", upstream_arg], None);
        let worktree = tempfile::tempdir().expect("upstream worktree");
        let path = worktree.path();
        git(&["init", "-q", "-b", "main", path.to_str().unwrap()], None);
        git(&["config", "user.name", "Import fixture"], Some(path));
        git(
            &["config", "user.email", "import-fixture@example.invalid"],
            Some(path),
        );
        // Incompressible, so the pack is as large as the file.
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let payload: Vec<u8> = (0..3 * 1024 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        std::fs::write(path.join("payload.bin"), payload).expect("write payload");
        git(&["add", "."], Some(path));
        git(&["commit", "-qm", "payload"], Some(path));
        git(&["push", "-q", upstream_arg, "main"], Some(path));

        let repo_root = directory.path().join("repo_root");
        let remote = crate::net::GuardedGitRemote::unbound_for_test(upstream_arg)
            .with_clone_budget(crate::clone_budget::CloneBudget::from_mb(
                crate::import::trust::MAX_CLONE_SIZE_KEY,
                1,
            ));

        let error = match clone_repo(remote, &repo_root, "alice", "site", None).await {
            Ok(_) => panic!("a clone past the budget must be refused"),
            Err(error) => error,
        };

        assert!(
            format!("{error:#}").contains("`[imports].max_clone_size_mb`"),
            "{error:#}"
        );
        let left: Vec<_> = std::fs::read_dir(repo_root.join("alice"))
            .expect("the owner directory was created")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert!(left.is_empty(), "the refused clone left {left:?}");
    }

    pub(super) async fn importing_user() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("open SQLite pool");
        rg_db::run_migrations(&db).await.expect("run migrations");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES(1, 'importer', 'importer@example.com', 'x', 0, 1, '2024-01-01 00:00:00', '2024-01-01 00:00:00')"
                .to_string(),
        ))
        .await
        .expect("seed the importing user");
        db
    }

    pub(super) async fn task_for(
        db: &DatabaseConnection,
        source_url: &str,
        target_name: &str,
    ) -> ImportTask {
        let now = Utc::now();
        import_task_ops::create(
            db,
            import_task::ActiveModel {
                user_id: Set(1),
                repo_id: Set(None),
                platform: Set("git".to_string()),
                source_url: Set(source_url.to_string()),
                target_owner: Set("importer".to_string()),
                target_name: Set(target_name.to_string()),
                status: Set("cloning".to_string()),
                progress: Set(0),
                stage: Set(None),
                error: Set(None),
                import_repo: Set(true),
                import_issues: Set(false),
                import_pull_requests: Set(false),
                import_wiki: Set(false),
                import_releases: Set(false),
                import_labels: Set(false),
                import_milestones: Set(false),
                stats: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("seed the import task")
    }

    /// The main import path end to end: a target name that does not exist yet,
    /// which the pass creates itself and then has to clone into. This is the
    /// scenario the `HEAD`-file check turned into a no-op — the pass returned
    /// success, `repo_cloned: true`, and an empty bare skeleton.
    #[tokio::test]
    async fn an_import_that_creates_its_own_target_still_transfers_the_upstream() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        let expected_commit = upstream_with_a_commit(&upstream);
        let source_url = upstream.to_string_lossy().to_string();

        let db = importing_user().await;
        let repo_root = directory.path().join("repo_root");
        let task = task_for(&db, &source_url, "fresh").await;

        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "fresh",
            &repo_root,
            Default::default(),
        )
        .await
        .expect("the import creates the target it was accepted for");

        let mut stats = ImportStats::default();
        clone_into_target_for_test(
            &db,
            &task,
            repo_id,
            &source_url,
            &repo_root,
            "",
            90,
            &mut stats,
        )
        .await
        .expect("the clone runs");

        assert!(
            stats.repo_cloned,
            "the pass cloned the upstream but reported that it had not"
        );

        let target = repo_root.join("importer/fresh.git");
        let advertisement =
            rg_git::ref_advertisement::collect(&target).expect("read the imported repository");
        assert_eq!(
            advertisement.head_oid.as_deref(),
            Some(expected_commit.as_str()),
            "the import left a repository without the upstream's commit — refs: {:?}",
            advertisement.refs
        );

        // The staging and retired working paths are internal; leaving either
        // behind would be unreferenced bytes under the repository root.
        let leftovers: Vec<_> = std::fs::read_dir(repo_root.join("importer"))
            .expect("read the namespace directory")
            .map(|entry| entry.expect("read a directory entry").file_name())
            // The sibling lock must survive a clone replacing `fresh.git`.
            .filter(|name| name != "fresh.git" && name != ".fresh.git.default-branch.lock")
            .collect();
        assert!(
            leftovers.is_empty(),
            "the import left working directories behind: {leftovers:?}"
        );
    }

    /// The other half of the honesty requirement: a target that already holds a
    /// repository is left alone, and the pass says so instead of claiming a
    /// clone. Nothing above this test would notice `repo_cloned` being wired to
    /// a constant `true` again.
    #[tokio::test]
    async fn a_target_that_already_holds_a_repository_is_not_cloned_over() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        upstream_with_a_commit(&upstream);
        let source_url = upstream.to_string_lossy().to_string();

        let db = importing_user().await;
        let repo_root = directory.path().join("repo_root");
        let task = task_for(&db, &source_url, "occupied").await;

        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "occupied",
            &repo_root,
            Default::default(),
        )
        .await
        .expect("create the target");

        // Give the target a history of its own, so it is no longer the empty
        // skeleton the creation left.
        let target = repo_root.join("importer/occupied.git");
        let existing = upstream_with_a_commit(&directory.path().join("existing.git"));
        git(
            &[
                "fetch",
                "-q",
                &directory.path().join("existing.git").to_string_lossy(),
                "main:refs/heads/main",
            ],
            Some(&target),
        );

        let mut stats = ImportStats::default();
        clone_into_target_for_test(
            &db,
            &task,
            repo_id,
            &source_url,
            &repo_root,
            "",
            90,
            &mut stats,
        )
        .await
        .expect("the pass completes");

        assert!(
            !stats.repo_cloned,
            "the pass skipped the clone but reported one"
        );
        let advertisement =
            rg_git::ref_advertisement::collect(&target).expect("read the target repository");
        assert_eq!(
            advertisement.refs,
            vec![(existing, "refs/heads/main".to_string())],
            "the import overwrote a repository that already had a history"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_delayed_target_ref_read_leaves_the_async_worker_free() {
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repos");
        let parent = repo_root.join("importer");
        std::fs::create_dir_all(&parent).expect("owner directory");
        let target = parent.join("occupied.git");
        upstream_with_a_commit(&target);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let parent_for_lock = parent.clone();
        let lock_holder = std::thread::spawn(move || {
            let guard = std::fs::File::open(parent_for_lock).expect("open owner directory");
            guard.lock().expect("lock owner directory");
            entered_tx.send(()).expect("signal held lock");
            std::thread::sleep(Duration::from_secs(1));
        });
        entered_rx.await.expect("target lock is held");

        let clone = tokio::spawn(async move {
            clone_repo(
                crate::net::GuardedGitRemote::unbound_for_test(
                    "https://example.invalid/unused.git",
                ),
                &repo_root,
                "importer",
                "occupied",
                None,
            )
            .await
        });
        tokio::task::yield_now().await;
        let started = Instant::now();
        tokio::time::timeout(Duration::from_millis(500), tokio::spawn(async {}))
            .await
            .expect("target ref read blocked the only async worker")
            .expect("cheap task joins");
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(clone.await.unwrap().unwrap(), CloneOutcome::Skipped);
        lock_holder.join().expect("lock holder joins");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parallel_imports_install_only_one_clone() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        let expected = upstream_with_a_commit(&upstream);
        let source_url = upstream.to_string_lossy().to_string();
        let repo_root = directory.path().join("repos");
        let parent = repo_root.join("importer");
        std::fs::create_dir_all(&parent).expect("owner directory");
        let target = parent.join("shared.git");
        git(
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                &target.to_string_lossy(),
            ],
            None,
        );

        let (first, second) = tokio::join!(
            clone_repo(
                crate::net::GuardedGitRemote::unbound_for_test(&source_url),
                &repo_root,
                "importer",
                "shared",
                None,
            ),
            clone_repo(
                crate::net::GuardedGitRemote::unbound_for_test(&source_url),
                &repo_root,
                "importer",
                "shared",
                None,
            )
        );
        assert!(
            matches!(
                (first.unwrap(), second.unwrap()),
                (CloneOutcome::Cloned, CloneOutcome::Skipped)
                    | (CloneOutcome::Skipped, CloneOutcome::Cloned)
            ),
            "only the first importer may replace the empty skeleton"
        );
        let refs = rg_git::ref_advertisement::collect(&target).expect("read installed clone");
        assert_eq!(refs.head_oid.as_deref(), Some(expected.as_str()));
        let leftovers: Vec<_> = std::fs::read_dir(&parent)
            .expect("read owner directory")
            .map(|entry| entry.expect("read entry").file_name())
            .filter(|name| name != "shared.git")
            .collect();
        assert!(
            leftovers.is_empty(),
            "staging or skeleton leaked: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn an_unreadable_target_is_not_cloned_over() {
        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repos");
        let parent = repo_root.join("importer");
        std::fs::create_dir_all(&parent).expect("owner directory");
        let target = parent.join("broken.git");
        std::fs::write(&target, b"not a Git repository").expect("unreadable target");

        let outcome = clone_repo(
            crate::net::GuardedGitRemote::unbound_for_test("https://example.invalid/unused.git"),
            &repo_root,
            "importer",
            "broken",
            None,
        )
        .await
        .expect("an unreadable target is preserved");
        assert_eq!(outcome, CloneOutcome::Skipped);
        assert_eq!(std::fs::read(&target).unwrap(), b"not a Git repository");
    }

    /// card_0e4d6e7fcdb2: the clone replaces `HEAD` along with everything else,
    /// so the column that names the default branch has to follow it. Left
    /// behind, it says `main` for a repository whose only branch is `master`,
    /// and the repository's own page resolves that name and answers `404`.
    #[tokio::test]
    async fn an_import_adopts_the_upstreams_default_branch() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        upstream_with_a_commit_on(&upstream, "master");
        let source_url = upstream.to_string_lossy().to_string();

        let db = importing_user().await;
        let repo_root = directory.path().join("repo_root");
        let task = task_for(&db, &source_url, "legacy").await;

        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "legacy",
            &repo_root,
            Default::default(),
        )
        .await
        .expect("the import creates the target it was accepted for");
        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo_id)
                .await
                .expect("read the fresh row")
                .expect("the target exists")
                .default_branch,
            "main",
            "the fixture no longer starts from the mismatch this test is about"
        );

        let mut stats = ImportStats::default();
        clone_into_target_for_test(
            &db,
            &task,
            repo_id,
            &source_url,
            &repo_root,
            "",
            90,
            &mut stats,
        )
        .await
        .expect("the clone runs");

        let target = repo_root.join("importer/legacy.git");
        let advertisement =
            rg_git::ref_advertisement::collect(&target).expect("read the imported repository");
        assert_eq!(
            advertisement.head_target.as_deref(),
            Some("refs/heads/master"),
            "the clone did not bring the upstream's HEAD, so this test proves nothing"
        );
        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo_id)
                .await
                .expect("read the imported row")
                .expect("the target still exists")
                .default_branch,
            "master",
            "the row still names the branch the target was created with — the repository page \
             will resolve a ref that does not exist"
        );
    }

    async fn prove_import_adoption_waits_for_settings(db: DatabaseConnection, owner: String) {
        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repo_root");
        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            &owner,
            "settings-race",
            &repo_root,
            Default::default(),
        )
        .await
        .unwrap();
        // What an import does: the clone takes the place of the new repository.
        let upstream = repo_root.join(format!("{owner}/settings-race.git"));
        std::fs::remove_dir_all(&upstream).unwrap();
        let sha = upstream_with_a_commit_on(&upstream, "master");
        git(&["update-ref", "refs/heads/dev", &sha], Some(&upstream));

        let lock = crate::repo::service::lock_default_branch(&upstream)
            .await
            .unwrap();
        let task_db = db.clone();
        let task_path = upstream.clone();
        let mut adoption = tokio::spawn(async move {
            adopt_cloned_default_branch(&task_db, repo_id, &task_path, "main").await;
        });
        crate::test_support::assert_task_stays_blocked(
            &mut adoption,
            "import adoption read HEAD before taking the settings lock",
        )
        .await;
        let settings_db = db.clone();
        let settings_repo = rg_db::ops::repo_ops::find_by_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let settings = tokio::spawn(async move {
            crate::repo::service::update_repo_settings(
                &settings_db,
                &repo_root,
                &settings_repo,
                crate::repo::service::RepoSettingsChange {
                    default_branch: Some("dev".into()),
                    ..Default::default()
                },
            )
            .await
        });
        drop(lock);
        adoption.await.unwrap();
        settings.await.unwrap().unwrap();
        assert_eq!(
            rg_git::ref_advertisement::collect(&upstream)
                .unwrap()
                .head_target
                .as_deref(),
            Some("refs/heads/dev")
        );
        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo_id)
                .await
                .unwrap()
                .unwrap()
                .default_branch,
            "dev"
        );
    }

    #[tokio::test]
    async fn import_adoption_waits_for_settings_and_reads_head_inside_the_shared_lock() {
        prove_import_adoption_waits_for_settings(importing_user().await, "importer".into()).await;
    }

    #[tokio::test]
    #[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
    async fn import_adoption_and_settings_serialize_on_server_database() {
        let database_url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
            .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
        let db = rg_db::connect_with_pool(&database_url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 3)
            .await
            .expect("connect to test database");
        rg_db::run_migrations(&db).await.expect("run migrations");
        let owner = format!("importer{}", uuid::Uuid::new_v4().simple());
        rg_db::ops::user_ops::create_user(
            &db,
            &owner,
            &format!("{owner}@example.invalid"),
            "unused",
            "Import Race",
        )
        .await
        .expect("create import target owner");
        prove_import_adoption_waits_for_settings(db, owner).await;
    }

    #[tokio::test]
    async fn a_detached_cloned_head_keeps_the_recorded_default_branch() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        let sha = upstream_with_a_commit_on(&upstream, "master");
        std::fs::write(upstream.join("HEAD"), format!("{sha}\n")).expect("detach HEAD");
        let db = importing_user().await;
        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "detached",
            &directory.path().join("repo_root"),
            Default::default(),
        )
        .await
        .unwrap();

        let (logs, guard) = CapturedLogs::capture();
        adopt_cloned_default_branch(&db, repo_id, &upstream, "main").await;
        drop(guard);

        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo_id)
                .await
                .unwrap()
                .unwrap()
                .default_branch,
            "main"
        );
        assert!(
            logs.rendered().contains("HEAD names no branch"),
            "{}",
            logs.rendered()
        );
    }

    #[tokio::test]
    async fn an_unreadable_cloned_head_keeps_the_recorded_branch_and_warning() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        upstream_with_a_commit_on(&upstream, "master");
        std::fs::write(upstream.join("HEAD"), "not a ref at all\n").expect("corrupt HEAD");
        let db = importing_user().await;
        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "unreadable",
            &directory.path().join("repo_root"),
            Default::default(),
        )
        .await
        .unwrap();

        let (logs, guard) = CapturedLogs::capture();
        adopt_cloned_default_branch(&db, repo_id, &upstream, "main").await;
        drop(guard);

        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo_id)
                .await
                .unwrap()
                .unwrap()
                .default_branch,
            "main"
        );
        let rendered = logs.rendered();
        assert!(
            rendered.contains("could not read HEAD of the imported repository")
                && rendered.contains("failed to read HEAD"),
            "{rendered}"
        );
    }

    /// card_48a0f3d7b1f6: `git clone --bare` copies a symbolic `HEAD`
    /// verbatim, so an upstream whose `HEAD` names a branch nobody created
    /// arrives with a full history behind an unresolvable `HEAD`. There is no
    /// branch to adopt — but leaving without a word is what made the resulting
    /// `409` on every read of the repository unattributable to the import.
    #[tokio::test]
    async fn an_unborn_head_over_existing_branches_is_reported_not_passed_over() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        upstream_with_a_commit_on(&upstream, "master");
        // The desync itself: HEAD names `main`, the history is on `master`.
        git(
            &["symbolic-ref", "HEAD", "refs/heads/main"],
            Some(&upstream),
        );
        let source_url = upstream.to_string_lossy().to_string();

        let db = importing_user().await;
        let repo_root = directory.path().join("repo_root");
        let task = task_for(&db, &source_url, "desynced").await;

        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "desynced",
            &repo_root,
            Default::default(),
        )
        .await
        .expect("the import creates the target it was accepted for");

        let mut stats = ImportStats::default();
        let (logs, guard) = CapturedLogs::capture();
        clone_into_target_for_test(
            &db,
            &task,
            repo_id,
            &source_url,
            &repo_root,
            "",
            90,
            &mut stats,
        )
        .await
        .expect("the clone runs — the bytes arrived, only HEAD is unusable");
        drop(guard);

        let target = repo_root.join("importer/desynced.git");
        let advertisement =
            rg_git::ref_advertisement::collect(&target).expect("read the imported repository");
        assert!(
            advertisement.head_oid.is_none(),
            "the clone resolved HEAD after all, so this test no longer covers the unborn case"
        );
        assert_eq!(
            advertisement.head_target.as_deref(),
            Some("refs/heads/main"),
            "the clone did not bring the upstream's broken HEAD, so this test proves nothing"
        );

        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo_id)
                .await
                .expect("read the imported row")
                .expect("the target still exists")
                .default_branch,
            "main",
            "an unborn HEAD is no branch to adopt — the column must keep what creation wrote"
        );

        let rendered = logs.rendered();
        assert!(
            rendered.contains("refs/heads/main") && rendered.contains("master"),
            "the import passed over a repository it left unreadable without naming either \
             side of the desync: {rendered}"
        );
    }

    /// The upstream this branch exists for: nothing was ever pushed to it, so
    /// an unborn `HEAD` is the honest state and there is nothing to report.
    #[tokio::test]
    async fn an_upstream_with_no_refs_at_all_is_still_imported_in_silence() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        let upstream_arg = upstream.to_str().expect("UTF-8 bare path");
        git(&["init", "-q", "--bare", "-b", "main", upstream_arg], None);
        let source_url = upstream.to_string_lossy().to_string();

        let db = importing_user().await;
        let repo_root = directory.path().join("repo_root");
        let task = task_for(&db, &source_url, "pristine").await;

        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "pristine",
            &repo_root,
            Default::default(),
        )
        .await
        .expect("the import creates the target it was accepted for");

        let mut stats = ImportStats::default();
        let (logs, guard) = CapturedLogs::capture();
        clone_into_target_for_test(
            &db,
            &task,
            repo_id,
            &source_url,
            &repo_root,
            "",
            90,
            &mut stats,
        )
        .await
        .expect("cloning an empty upstream is not a failure");
        drop(guard);

        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo_id)
                .await
                .expect("read the imported row")
                .expect("the target still exists")
                .default_branch,
            "main"
        );
        let rendered = logs.rendered();
        assert!(
            rendered.is_empty(),
            "an upstream with no history at all was reported as a broken one: {rendered}"
        );
    }

    /// The other edge: a clone that was skipped changed nothing on disk, so the
    /// column must keep describing the history the target already had. Adopting
    /// unconditionally would rewrite it from an upstream that was never pulled.
    #[tokio::test]
    async fn a_skipped_clone_leaves_the_default_branch_alone() {
        let directory = tempfile::tempdir().expect("tempdir");
        let upstream = directory.path().join("upstream.git");
        upstream_with_a_commit_on(&upstream, "master");
        let source_url = upstream.to_string_lossy().to_string();

        let db = importing_user().await;
        let repo_root = directory.path().join("repo_root");
        let task = task_for(&db, &source_url, "occupied").await;

        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "occupied",
            &repo_root,
            Default::default(),
        )
        .await
        .expect("create the target");

        // A history of its own on `main`, which is what the row already says.
        let target = repo_root.join("importer/occupied.git");
        let existing_source = directory.path().join("existing.git");
        upstream_with_a_commit(&existing_source);
        git(
            &[
                "fetch",
                "-q",
                &existing_source.to_string_lossy(),
                "main:refs/heads/main",
            ],
            Some(&target),
        );

        let mut stats = ImportStats::default();
        clone_into_target_for_test(
            &db,
            &task,
            repo_id,
            &source_url,
            &repo_root,
            "",
            90,
            &mut stats,
        )
        .await
        .expect("the pass completes");

        assert!(!stats.repo_cloned, "the fixture stopped skipping the clone");
        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo_id)
                .await
                .expect("read the row")
                .expect("the target exists")
                .default_branch,
            "main",
            "a skipped clone rewrote the default branch from an upstream it never pulled"
        );
    }
}

#[cfg(test)]
mod clone_path_tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_a_clone_keeps_staging_cleanup_attached_to_the_work() {
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        let directory = tempfile::tempdir().expect("tempdir");
        let staging = directory.path().join("cancelled-import-clone.git");
        std::fs::create_dir(&staging).expect("staging clone");
        let staged_clone = StagedImportClone::new(staging.clone());

        let release = Arc::new(Barrier::new(2));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let operation_release = Arc::clone(&release);
        let operation = tokio::spawn(async move {
            crate::blocking::run_blocking_git("test import clone", move || {
                entered_tx.send(()).expect("test still awaits clone start");
                operation_release.wait();
                Ok(staged_clone)
            })
            .await
        });

        entered_rx.await.expect("clone starts");
        operation.abort();
        assert!(
            operation
                .await
                .expect_err("the import task was aborted")
                .is_cancelled(),
            "the request must be cancelled while blocking work owns the staging clone"
        );
        release.wait();

        for _ in 0..100 {
            if !staging.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "cancelled import clone leaked staging at {}",
            staging.display()
        );
    }

    /// Dropping an import does not stop the git that clones for it. Until that git
    /// is done, nobody may move or delete the repository it is for.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_clone_keeps_its_repository_where_it_is() {
        use crate::operation_lock::{take, Subject};
        use std::time::Duration;

        for what in ["the repository", "its wiki"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("repos");
            std::fs::create_dir(&root).unwrap();
            // Whoever reads this source waits for the test to be done with it.
            let source = directory.path().join("source.git");
            let made = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run(&["init", "-q", "--bare", source.to_str().unwrap()], None);
            assert!(made.unwrap().success());
            let head = source.join("HEAD");
            std::fs::remove_file(&head).unwrap();
            let made = std::process::Command::new("mkfifo").arg(&head).status();
            assert!(made.expect("run mkfifo").success());

            let repository = Subject::Repository(1);
            let turn = take(&root, repository).await.unwrap();
            let import = tokio::spawn({
                let root = root.clone();
                async move {
                    let clone = async {
                        if what == "its wiki" {
                            let db = sea_orm::DatabaseConnection::default();
                            let staging = root.join("wiki-staging.git");
                            import_wiki_pages_from_local_path(&db, 1, &source, staging, None, None)
                                .await
                                .map(drop)
                        } else {
                            let remote = crate::net::GuardedGitRemote::local_path(&source)?;
                            clone_repo(remote, &root, "alice", "site", None)
                                .await
                                .map(drop)
                        }
                    };
                    turn.scope(clone).await
                }
            });
            let cloning = tokio::task::spawn_blocking(move || {
                std::fs::File::options().write(true).open(&head)
            });
            let mut cloning = tokio::time::timeout(Duration::from_secs(60), cloning)
                .await
                .unwrap_or_else(|_| panic!("nobody clones {what}"))
                .unwrap()
                .unwrap();
            import.abort();
            assert!(import.await.unwrap_err().is_cancelled());

            // Git is stopped once nobody waits for the clone, which may be any moment now.
            // Whoever has the repository next finds it gone.
            tokio::time::timeout(Duration::from_secs(60), async {
                while take(&root, repository).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("nobody clones {what} any more"));
            let heard = std::io::Write::write_all(&mut cloning, b"\n").map_err(|e| e.kind());
            assert_eq!(
                heard,
                Err(std::io::ErrorKind::BrokenPipe),
                "the repository was given away while {what} was still being cloned"
            );
        }
    }

    /// An import into an unusable `repo_root` is the failure an operator meets
    /// first, and until this test it reported the errno alone — the directory
    /// the clone tried to create was computed here and never left the function.
    #[tokio::test]
    async fn clone_repo_names_the_directory_it_could_not_create() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file cannot host `<owner>/`, so `create_dir_all` fails
        // before any git subprocess is spawned.
        let repo_root = dir.path().join("repo_root");
        std::fs::write(&repo_root, b"not a directory").unwrap();
        let remote = crate::net::GuardedGitRemote::unbound_for_test(
            "https://example.invalid/alice/site.git",
        );

        let error = clone_repo(remote, &repo_root, "alice", "site", None)
            .await
            .expect_err("repo_root is a file");
        let rendered = format!("{error:#}");

        assert!(
            rendered.contains(&repo_root.join("alice").display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("[server].repo_root"), "{rendered}");
    }

    /// card_970b360d707d: an import installs its clone with two renames inside
    /// one directory, and rolls the first back if the second fails. The
    /// rollback runs only in a process that lives to run it — killed in
    /// between, the `repos` row is live, names `<owner>/<name>.git`, and there
    /// is nothing on that path. `import::abandoned` fails the import task
    /// row and touches neither the directory nor the repository, so the broken
    /// repository and the failed import are two independent facts and the owner
    /// sees only the second.
    #[tokio::test]
    async fn an_import_killed_between_its_two_renames_gets_the_repository_back() {
        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repo_root");
        let target_dir = repo_root.join("alice/site.git");
        let retired = repo_root.join("alice/.site.git.replaced-aaaaaaaaaaaa");
        std::fs::create_dir_all(&target_dir).expect("the skeleton the creation left");
        std::fs::write(target_dir.join("HEAD"), b"ref: refs/heads/main").expect("skeleton HEAD");

        // The state the kill leaves: the entry the import wrote before it moved
        // anything, and the first of its two renames.
        let token = "0123456789abcdef0123456789abcdef";
        let journal = crate::deletion_recovery::journal_at(&repo_root);
        crate::deletion_recovery::open(
            &journal,
            token,
            "the repository skeleton an import replaced",
            vec![
                crate::deletion_recovery::StagedBytes::path(&target_dir, &retired)
                    .expect("declare the skeleton"),
            ],
        )
        .await
        .expect("open the journal entry");
        std::fs::rename(&target_dir, &retired).expect("move the skeleton aside");
        assert!(
            !target_dir.exists(),
            "the fixture did not reproduce the state it is testing"
        );

        let report = crate::deletion_recovery::recover_interrupted_deletions_at(
            &repo_root,
            std::time::Duration::ZERO,
        )
        .await;

        assert_eq!(
            std::fs::read_to_string(target_dir.join("HEAD")).expect("the repository is back"),
            "ref: refs/heads/main",
            "the live row still names a path with nothing on it"
        );
        assert!(
            !retired.exists(),
            "the recovered skeleton was copied rather than moved back"
        );
        assert_eq!(report.restored, 1, "{report:?}");
    }

    /// The wiring, not the pass: an import that cannot record what it is about
    /// to move must refuse before the first rename and leave the repository
    /// exactly as it found it — otherwise the entry the test above acts on is
    /// one only a fixture ever writes.
    ///
    /// The fault is a file where the journal prefix has to be a directory, the
    /// one way to make the local backend refuse a write without reaching into
    /// production code.
    #[tokio::test]
    async fn an_import_that_cannot_be_recorded_leaves_the_repository_alone() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("source.git");
        let git = global_gateway().as_ref().expect("git");
        git.run_or_bail(&["init", "--bare", &source.to_string_lossy()], None)
            .expect("source repo");

        let repo_root = directory.path().join("repo_root");
        // A real ref-less bare skeleton, the shape `create_repo` leaves and the
        // only one `target_holds_history` lets an import clone over.
        let target_dir = repo_root.join("alice/site.git");
        git.run_or_bail(&["init", "--bare", &target_dir.to_string_lossy()], None)
            .expect("the skeleton the creation left");
        std::fs::write(target_dir.join("plombir-git-skeleton"), b"the skeleton")
            .expect("mark the skeleton");
        std::fs::create_dir_all(repo_root.join("_deleted")).expect("journal parent");
        std::fs::write(repo_root.join("_deleted/journal"), b"not a directory")
            .expect("block the journal prefix");

        let remote = crate::net::GuardedGitRemote::unbound_for_test(&source.to_string_lossy());
        let error = clone_repo(remote, &repo_root, "alice", "site", None)
            .await
            .expect_err("an import that cannot record its move must not make it");

        assert_eq!(
            std::fs::read_to_string(target_dir.join("plombir-git-skeleton"))
                .expect("the skeleton is untouched"),
            "the skeleton",
            "the refused import moved the repository it had not recorded: {error:#}"
        );
        let leftovers: Vec<_> = std::fs::read_dir(repo_root.join("alice"))
            .expect("the owner directory")
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .filter(|name| name != "site.git")
            .collect();
        assert!(
            leftovers.is_empty(),
            "the refused import left its clone behind as bytes nothing names: {leftovers:?}"
        );
    }

    /// An import that installs its clone marks the skeleton it replaced retired
    /// *before* dropping the entry, and keeps the entry when it cannot.
    ///
    /// Without the marker, a restart between the second rename and the entry
    /// being cleared would have the startup pass read this as an install that
    /// never happened. It would refuse to overwrite the installed clone — which
    /// is the safe answer, not a correct one — and leave both for an operator.
    /// The marker write is faulted here rather than observed, because a
    /// successful import clears both halves and leaves nothing to look at.
    #[tokio::test]
    async fn an_import_marks_the_skeleton_retired_before_forgetting_it() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("source.git");
        let git = global_gateway().as_ref().expect("git");
        git.run_or_bail(&["init", "--bare", &source.to_string_lossy()], None)
            .expect("source repo");

        let repo_root = directory.path().join("repo_root");
        let target_dir = repo_root.join("alice/site.git");
        git.run_or_bail(&["init", "--bare", &target_dir.to_string_lossy()], None)
            .expect("the skeleton the creation left");
        std::fs::create_dir_all(repo_root.join("_deleted")).expect("journal parent");
        std::fs::write(repo_root.join("_deleted/committed"), b"not a directory")
            .expect("block the commit-marker prefix");

        let remote = crate::net::GuardedGitRemote::unbound_for_test(&source.to_string_lossy());
        let outcome = clone_repo(remote, &repo_root, "alice", "site", None)
            .await
            .expect("a marker that cannot be written is reported, not fatal");
        assert_eq!(outcome, CloneOutcome::Cloned);

        // The clone is installed, and the entry is deliberately still open: an
        // import that could not say "the skeleton is retired" must not be the
        // one to say "there is nothing to look at either".
        let entries = std::fs::read_dir(repo_root.join("_deleted/journal"))
            .expect("the journal entry outlives an import that could not mark itself")
            .count();
        assert_eq!(
            entries, 1,
            "the import dropped the only record of a skeleton it could not mark retired"
        );
        assert!(
            std::fs::read_to_string(target_dir.join("config"))
                .expect("the clone is installed")
                .contains(&source.to_string_lossy().to_string()),
            "the clone did not reach the target path"
        );
    }

    #[tokio::test]
    async fn native_git_is_refused_before_the_clone_touches_its_destination() {
        let dir = tempfile::tempdir().expect("temporary repository root");
        let repo_root = dir.path().join("repo_root");
        let remote = crate::net::GuardedGitRemote::unbound_for_test(
            "git://does-not-resolve.invalid/alice/site.git",
        );

        let error = clone_repo(remote, &repo_root, "alice", "site", None)
            .await
            .expect_err("the final clone sink must refuse native Git");

        assert!(
            error
                .downcast_ref::<crate::error::InvalidRequest>()
                .is_some(),
            "the sink failed for some reason other than transport policy: {error:#}"
        );
        assert!(
            !repo_root.exists(),
            "the rejected clone reached destination setup before transport policy"
        );
    }
}

#[cfg(test)]
mod clone_credential_tests {
    use super::*;
    use crate::test_support::{spawn_authenticating_remote, spawn_rebinding_git_remotes};
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    const TOKEN: &str = "ghp-SECRET-TOKEN";

    /// A source with no token is public: offering git an empty password would
    /// turn an anonymous clone into a refused authenticated one.
    #[test]
    fn a_public_source_is_cloned_anonymously() {
        assert!(source_credentials("github", "https://github.com/o/r.git", "").is_none());
        assert!(source_credentials("gitlab", "https://gitlab.com/o/r.git", "").is_none());
    }

    /// Basic auth has nowhere to put a lone token, so each platform's
    /// placeholder username has to be the one that platform actually accepts.
    #[test]
    fn each_platform_gets_the_username_it_documents() {
        let github = source_credentials("github", "https://github.com/o/r.git", TOKEN)
            .expect("a token is a credential");
        assert_eq!(github.password(), TOKEN);
        assert_eq!(github.username(), Some("x-access-token"));

        let gitlab = source_credentials("gitlab", "https://gitlab.com/o/r.git", TOKEN)
            .expect("a token is a credential");
        assert_eq!(gitlab.username(), Some("oauth2"));
    }

    /// The acceptance check of card_64918e1184ff, on-disk half: git copies the
    /// URL it was handed verbatim into the clone's `remote.origin.url`. When the
    /// token rode inside that URL, the import left a plaintext PAT in
    /// `<repo>.git/config` — readable long after the import finished.
    #[tokio::test]
    async fn the_token_is_absent_from_the_cloned_repository_config() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("source.git");
        let git = global_gateway().as_ref().expect("git");
        git.run_or_bail(&["init", "--bare", &source.to_string_lossy()], None)
            .expect("source repo");

        let repo_root = directory.path().join("repo_root");
        let credentials =
            source_credentials("github", "https://github.com/o/r.git", TOKEN).expect("a token");
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&source.to_string_lossy());
        clone_repo(remote, &repo_root, "alice", "site", Some(credentials))
            .await
            .expect("clone of a local source");

        let config = std::fs::read_to_string(repo_root.join("alice/site.git/config"))
            .expect("the clone has a config");
        assert!(
            !config.contains(TOKEN),
            "the token was written to the cloned repository's config:\n{config}"
        );
        assert!(
            config.contains(&source.to_string_lossy().to_string()),
            "the remote URL is missing entirely, so this test proves nothing:\n{config}"
        );
    }

    /// The acceptance check of card_64918e1184ff, authentication half: a private
    /// GitHub source must actually get as far as authenticating. The token used
    /// to be accepted by `clone_repo` as `_token` and ignored, so every private
    /// GitHub import answered 401 — the same "stored but unused" half the
    /// mirrors had.
    #[tokio::test]
    async fn a_private_source_receives_the_supplied_token() {
        let (address, _requests, seen) = spawn_authenticating_remote();
        let directory = tempfile::tempdir().expect("tempdir");
        let credentials =
            source_credentials("github", "https://github.com/o/r.git", TOKEN).expect("a token");
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&format!(
            "http://{address}/upstream.git"
        ));

        let outcome =
            clone_repo(remote, directory.path(), "alice", "site", Some(credentials)).await;
        assert!(
            outcome.is_err(),
            "the stub remote refuses everyone — the clone cannot succeed"
        );

        let seen = seen.lock().expect("lock");
        let expected = format!(
            "Basic {}",
            STANDARD.encode(format!("x-access-token:{TOKEN}"))
        );
        assert!(
            seen.contains(&expected),
            "the remote never received the supplied token; it saw {seen:?}"
        );
    }

    /// An import runs with no terminal behind it: a source that asks for a login
    /// has to end the clone, not park it until the gateway's 120-second timeout
    /// while the user watches "Cloning…".
    ///
    /// Honest about its own reach: a test binary has no tty either, so this
    /// stays green even without `GIT_TERMINAL_PROMPT=0` — it guards the path,
    /// not the flag. The flag itself is pinned in
    /// `rg_git::credentials`, where removing it turns two tests red.
    #[tokio::test]
    async fn an_authenticating_source_fails_fast_instead_of_waiting_for_a_login() {
        let (address, _requests, _seen) = spawn_authenticating_remote();
        let directory = tempfile::tempdir().expect("tempdir");
        let remote = crate::net::GuardedGitRemote::unbound_for_test(&format!(
            "http://{address}/upstream.git"
        ));

        let started = std::time::Instant::now();
        let outcome = clone_repo(remote, directory.path(), "alice", "site", None).await;
        let elapsed = started.elapsed();

        assert!(outcome.is_err(), "the stub remote demands authentication");
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "the clone waited {elapsed:?} — that is a prompt, not a refusal"
        );
    }

    #[tokio::test]
    async fn import_clone_connects_only_to_the_checked_dns_answer() {
        use std::sync::atomic::Ordering;

        let sinks = spawn_rebinding_git_remotes();
        let remote =
            crate::net::guard_git_url_with_addresses(&sinks.url, vec![sinks.checked_ip], |ip| {
                ip == "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
            })
            .expect("the public-answer stand-in is allowed");
        let directory = tempfile::tempdir().expect("tempdir");

        let outcome = clone_repo(remote, directory.path(), "alice", "site", None).await;
        assert!(
            outcome.is_err(),
            "the checked sink deliberately returns 403"
        );
        assert!(
            sinks.checked_requests.load(Ordering::SeqCst) > 0,
            "git ignored the checked DNS answer"
        );
        assert_eq!(
            sinks.rebound_requests.load(Ordering::SeqCst),
            0,
            "git resolved localhost again and reached the rebound sink"
        );
    }
}

#[cfg(test)]
mod failure_reason_tests {
    use super::*;

    /// The half that must not survive: an import that failed for a reason of
    /// ours settles as fixed text.
    ///
    /// The error here is the real thing rather than a hand-written string — a
    /// `git clone` of a source that is not there, run through the same
    /// `ensure_success` the import path uses — so the first assertion is what
    /// gives this test its teeth: the chain really does carry `git -C` and the
    /// server-side path, and it is the split that keeps them out of the row the
    /// task's owner reads.
    #[tokio::test]
    async fn a_failed_clone_does_not_hand_its_command_line_to_the_task_owner() {
        let directory = tempfile::tempdir().expect("tempdir");
        let repo_root = directory.path().join("repo_root");
        let absent = directory.path().join("no-such-upstream.git");
        let source_url = absent.to_string_lossy().to_string();

        let db = super::clone_effect_tests::importing_user().await;
        let task = super::clone_effect_tests::task_for(&db, &source_url, "target").await;
        let (repo_id, _) = resolve_or_create_target_repo(
            &db,
            None,
            None,
            "importer",
            "target",
            &repo_root,
            Default::default(),
        )
        .await
        .expect("the import creates the target it was accepted for");

        let mut stats = ImportStats::default();
        let error = clone_into_target_for_test(
            &db,
            &task,
            repo_id,
            &source_url,
            &repo_root,
            "",
            90,
            &mut stats,
        )
        .await
        .expect_err("cloning a source that does not exist fails");

        // All three of these are what the chain must keep and the column must
        // not: the invocation `build_command_line` assembled, the server-side
        // destination path, and git's own stderr.
        let chain = format!("{error:#}");
        let server_path = repo_root.to_string_lossy().to_string();
        for kept in ["clone --bare", server_path.as_str(), "fatal:"] {
            assert!(
                chain.contains(kept),
                "the chain no longer carries {kept:?}, so this test proves nothing: {chain}"
            );
        }

        let reason = failure_reason(&error, None);
        assert_eq!(reason, UNSPECIFIED_IMPORT_FAILURE);
        for leaked in ["clone --bare", server_path.as_str(), "fatal:", &source_url] {
            assert!(
                !reason.contains(leaked),
                "the persisted reason handed {leaked:?} to the task owner: {reason}"
            );
        }
    }

    /// The half that must survive: a source that refused for a reason the
    /// importer can act on keeps its own words, or the progress page becomes a
    /// spinner that ends in "ask the operator" for every wrong URL.
    #[test]
    fn a_typed_refusal_still_reaches_the_task_owner() {
        let refusal = crate::import::source_api_refusal(
            "GitHub",
            reqwest::StatusCode::NOT_FOUND,
            r#"{"message":"Not Found","documentation_url":"https://docs.github.com/rest"}"#,
        );
        let reason = failure_reason(&refusal, None);

        assert!(
            reason.contains("no repository at that address"),
            "the source's refusal did not reach the task owner: {reason}"
        );
        // Ours, not the source's: the response body stays in the chain.
        assert!(!reason.contains("documentation_url"), "{reason}");
        assert!(
            format!("{refusal:#}").contains("documentation_url"),
            "the operator lost the source's own answer"
        );

        let refused_token = crate::import::source_api_refusal(
            "GitLab",
            reqwest::StatusCode::UNAUTHORIZED,
            "401 Unauthorized",
        );
        assert!(
            failure_reason(&refused_token, None).contains("refused the import token"),
            "a rejected token did not reach the task owner"
        );

        // A status with no class of its own is ours, like any other failure.
        let unclassified = crate::import::source_api_refusal(
            "GitHub",
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "upstream exploded",
        );
        assert_eq!(
            failure_reason(&unclassified, None),
            UNSPECIFIED_IMPORT_FAILURE
        );
    }

    /// The token no longer rides in the clone URL, but it still reaches the
    /// platform's API and `git`, and both quote what they were given back into
    /// their error text. Whatever it rode in on, it must not reach the `error`
    /// column — that column is served to the browser on every status poll.
    ///
    /// The split above is not this guarantee: it is the typed half that carries
    /// a message the source influenced, and that half is exactly where masking
    /// is the last net left.
    #[test]
    fn the_token_is_taken_back_out_of_a_failure() {
        let error = crate::error::invalid_request(
            "the source refused https://oauth2:glpat-SECRET-TOKEN@gitlab.com/a/b.git",
        );
        let reason = failure_reason(&error, Some("glpat-SECRET-TOKEN"));

        assert!(
            !reason.contains("glpat-SECRET-TOKEN"),
            "the source token survived into the persisted reason: {reason}"
        );
        // Masking, not swallowing: the rest of the message comes through.
        assert!(reason.contains("the source refused"), "{reason}");
        assert!(reason.contains("gitlab.com/a/b.git"), "{reason}");
    }

    /// An anonymous import has nothing to mask, and its reason must come
    /// through untouched — a `***` there would be a mystery, not a redaction.
    #[test]
    fn an_anonymous_import_keeps_its_reason_verbatim() {
        let error = crate::error::not_found("repository");
        assert_eq!(failure_reason(&error, None), "repository not found");
        assert_eq!(failure_reason(&error, Some("")), "repository not found");
    }
}

/// card_ea33f26fe2f6: a wiki clone that comes back holding nothing has two very
/// different causes, and only one of them is harmless. The clone alone cannot
/// tell them apart, so the two tests here are the pair that matters: the loss is
/// named, and the wiki that never had a page stays silent.
#[cfg(test)]
mod wiki_clone_emptiness_tests {
    use super::*;
    use crate::test_support::{spawn_rebinding_git_remotes, CapturedLogs};

    fn git(args: &[&str], cwd: Option<&Path>) {
        global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(args, cwd)
            .expect("run git")
            .ensure_success()
            .expect("git command succeeds");
    }

    /// A bare wiki carrying a page on `master` whose `HEAD` names `main` — the
    /// branch nobody created. This is an upstream whose wiki default branch was
    /// renamed on the platform while `HEAD` was left behind, and the state the
    /// import used to report as "this wiki has no pages".
    fn wiki_with_a_page_behind_a_broken_head(bare: &Path) -> String {
        let bare_arg = bare.to_str().expect("UTF-8 wiki path");
        git(&["init", "-q", "--bare", "-b", "master", bare_arg], None);

        let worktree = tempfile::tempdir().expect("wiki worktree");
        let path = worktree.path();
        let path_arg = path.to_str().expect("UTF-8 worktree path");
        git(&["init", "-q", "-b", "master", path_arg], None);
        git(&["config", "user.name", "Wiki fixture"], Some(path));
        git(
            &["config", "user.email", "wiki-fixture@example.invalid"],
            Some(path),
        );
        std::fs::write(path.join("Home.md"), "the page that must not vanish\n")
            .expect("write the wiki page");
        git(&["add", "."], Some(path));
        git(&["commit", "-qm", "wiki page"], Some(path));
        git(&["remote", "add", "origin", bare_arg], Some(path));
        git(&["push", "-q", "origin", "master"], Some(path));

        // The break itself: HEAD names `main`, the page is on `master`.
        git(&["symbolic-ref", "HEAD", "refs/heads/main"], Some(bare));

        bare_arg.to_string()
    }

    #[tokio::test]
    async fn wiki_clone_connects_only_to_the_checked_dns_answer() {
        use std::sync::atomic::Ordering;

        let sinks = spawn_rebinding_git_remotes();
        let remote =
            crate::net::guard_git_url_with_addresses(&sinks.url, vec![sinks.checked_ip], |ip| {
                ip == "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
            })
            .expect("the public-answer stand-in is allowed");
        let directory = tempfile::tempdir().expect("tempdir");
        let staging = directory.path().join("wiki.git.importing");
        let db = crate::test_support::migrated_memory_database().await;

        let imported =
            import_wiki_pages_from_destination(&db, 7, remote, staging.clone(), None, None)
                .await
                .expect("a missing wiki remains non-fatal");
        assert_eq!(imported, 0);
        assert!(
            sinks.checked_requests.load(Ordering::SeqCst) > 0,
            "git ignored the checked DNS answer"
        );
        assert_eq!(
            sinks.rebound_requests.load(Ordering::SeqCst),
            0,
            "the wiki clone resolved localhost again and reached the rebound sink"
        );
    }

    #[tokio::test]
    async fn native_git_is_a_fatal_policy_refusal_before_wiki_staging() {
        let directory = tempfile::tempdir().expect("tempdir");
        let staging = directory
            .path()
            .join("repo_root/importer/target.git.wiki.importing");
        let db = crate::test_support::migrated_memory_database().await;
        let trusted_origins = crate::import::trust::TrustedImportOrigins::default();

        let error = import_wiki_pages(
            &db,
            7,
            "git://does-not-resolve.invalid/importer/target.wiki.git".to_string(),
            &trusted_origins,
            staging.clone(),
            None,
            None,
        )
        .await
        .expect_err("transport policy is not an optional missing-wiki outcome");

        assert!(
            error
                .downcast_ref::<crate::error::InvalidRequest>()
                .is_some(),
            "the wiki sink failed for some reason other than transport policy: {error:#}"
        );
        assert!(
            !staging.parent().expect("wiki staging parent").exists(),
            "the rejected wiki clone created its staging namespace"
        );
    }

    #[tokio::test]
    async fn a_wiki_whose_head_names_no_branch_does_not_lose_its_pages_in_silence() {
        let directory = tempfile::tempdir().expect("tempdir");
        let wiki_url = wiki_with_a_page_behind_a_broken_head(&directory.path().join("source.wiki"));
        let db = crate::test_support::migrated_memory_database().await;
        let staging = directory
            .path()
            .join("repo_root/importer/target.git.wiki.importing");

        let (logs, guard) = CapturedLogs::capture();
        let imported = import_wiki_pages_from_local_path(
            &db,
            7,
            Path::new(&wiki_url),
            staging.clone(),
            None,
            None,
        )
        .await
        .expect("a wiki that hands over no page must not fail the import");
        drop(guard);

        assert_eq!(imported, 0, "there was no page to import from that HEAD");
        let rendered = logs.rendered();
        assert!(
            rendered.contains("master"),
            "the branch the pages are actually on was not named: {rendered}"
        );
        assert!(
            rendered.contains("HEAD"),
            "the warning does not say what is wrong with the source: {rendered}"
        );
        assert!(
            !staging.exists(),
            "the wiki clone was left behind: {}",
            staging.display()
        );
    }

    /// The other half of the pair: a wiki the platform created and nobody ever
    /// wrote to is not a loss and must not spend an operator's attention.
    #[tokio::test]
    async fn a_wiki_that_was_never_written_to_reports_nothing_at_all() {
        let directory = tempfile::tempdir().expect("tempdir");
        let wiki = directory.path().join("empty.wiki");
        let wiki_url = wiki.to_str().expect("UTF-8 wiki path").to_string();
        git(&["init", "-q", "--bare", "-b", "main", &wiki_url], None);
        let db = crate::test_support::migrated_memory_database().await;
        let staging = directory
            .path()
            .join("repo_root/importer/empty.git.wiki.importing");

        let (logs, guard) = CapturedLogs::capture();
        let imported = import_wiki_pages_from_local_path(
            &db,
            8,
            Path::new(&wiki_url),
            staging.clone(),
            None,
            None,
        )
        .await
        .expect("an empty wiki must not fail the import");
        drop(guard);

        assert_eq!(imported, 0);
        assert_eq!(
            logs.rendered(),
            "",
            "a wiki that never had a page was reported as a problem"
        );
    }
}

/// card_5e0f9bd8877c: `collect_wiki_pages` used to bound each page against
/// [`MAX_WIKI_PAGE_BYTES`] and then push every page it read into one
/// `Vec<SourceWikiPage>` with no ceiling of its own. A thousand pages a byte
/// under the per-file cap cost a thousand times what that cap promised. Both
/// halves are asserted here: the budget refuses on aggregate and on count
/// with named messages, and the production loop still charges each candidate
/// against it BEFORE the `cat-file blob` that reads the object it bounds.
#[cfg(test)]
mod wiki_page_budget_tests {
    use super::*;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    #[test]
    fn the_aggregate_byte_budget_refuses_a_set_that_outgrows_it_with_a_named_limit() {
        let mut budget = WikiPageBudget::new();
        // Two pages that fit individually but cross the aggregate together.
        // Charging the whole aggregate on the first entry lets the second one
        // be the drop and lets the assertion be about the aggregate rather
        // than about how big one page is.
        budget
            .charge_bytes("Home.md", MAX_WIKI_TOTAL_BYTES)
            .expect("the first page must fit while the budget is untouched");
        let error = budget
            .charge_bytes("Getting-Started.md", 1)
            .expect_err("the second page crosses the aggregate byte budget");
        assert!(
            error
                .downcast_ref::<crate::error::InvalidRequest>()
                .is_some(),
            "the source wiki's shape is the client's to fix, so this is not a 5xx: {error:#}"
        );
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(&format!("{MAX_WIKI_TOTAL_BYTES}-byte total limit")),
            "the refusal does not name the aggregate limit: {rendered}"
        );
        assert!(
            rendered.contains("Getting-Started.md"),
            "the refusal does not name the page that crossed the budget: {rendered}"
        );
    }

    #[test]
    fn the_page_count_backstop_refuses_a_set_of_empty_pages_with_a_named_limit() {
        // Empty pages cost nothing against the byte budget and everything
        // against the count backstop. Draining the whole count and one more
        // is what the file-count backstop is for.
        let mut budget = WikiPageBudget::new();
        for index in 0..MAX_WIKI_PAGE_COUNT {
            budget
                .charge_page(&format!("Page{index:04}.md"))
                .expect("every page inside the count backstop must fit");
        }
        let error = budget
            .charge_page("Overflow.md")
            .expect_err("the page after the count backstop must be refused");
        assert!(
            error
                .downcast_ref::<crate::error::InvalidRequest>()
                .is_some(),
            "the source wiki's shape is the client's to fix, so this is not a 5xx: {error:#}"
        );
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(&format!("more than {MAX_WIKI_PAGE_COUNT} pages")),
            "the refusal does not name the count limit: {rendered}"
        );
        assert!(
            rendered.contains("Overflow.md"),
            "the refusal does not name the page that crossed the backstop: {rendered}"
        );
    }

    /// The ordering is the whole fix, and it is invisible to the two tests
    /// above: an aggregate refused after `cat-file blob` has already collected
    /// the blob costs exactly the memory the ceiling was declared to save.
    /// `cat-file` has no cap of its own, and neither has the gateway that
    /// collects its output, so the order is asserted where it lives.
    #[test]
    fn the_wiki_budget_is_spent_before_each_cat_file_blob() {
        let code = rust_source::production_rust_code_only(include_str!("service.rs"));
        let start = code
            .find("fn collect_wiki_pages(")
            .expect("`collect_wiki_pages` must still be the wiki reader");
        let body = &code[start..];
        let end = body[1..]
            .find("\nfn ")
            .or_else(|| body[1..].find("\nasync fn "))
            .or_else(|| body[1..].find("\npub "))
            .map(|offset| offset + 1)
            .unwrap_or(body.len());
        let body = &body[..end];

        let charge_page = body.find("charge_page(").expect(
            "`collect_wiki_pages` no longer charges the page-count backstop: nothing bounds \
             the number of pages held in memory at once",
        );
        let charge_bytes = body.find("charge_bytes(").expect(
            "`collect_wiki_pages` no longer charges the aggregate byte budget: nothing bounds \
             the total memory the returned `Vec<SourceWikiPage>` holds",
        );
        // String literals are blanked in the code-only view, so `"cat-file"`
        // cannot be found; the anchor is the `blob.ensure_success(` chain, an
        // identifier sequence that sits right after — and only after — the
        // `git.run(&["cat-file", "blob", …])` read this budget must precede.
        // The first `git.run(` in this function is the `ls-tree` listing that
        // FEEDS the budget, so it cannot serve as the anchor here.
        let cat_file_read = body.find("blob.ensure_success(").expect(
            "`collect_wiki_pages` no longer post-checks its `cat-file blob` read — the anchor \
             this ordering is asserted against has moved, so the assertion below proves nothing",
        );
        assert!(
            charge_page < cat_file_read && charge_bytes < cat_file_read,
            "`collect_wiki_pages` charges the wiki budget only after `git cat-file blob` has \
             collected the page: a set of pages 16 MiB over the aggregate is then materialised \
             in full and refused afterwards"
        );
    }
}
