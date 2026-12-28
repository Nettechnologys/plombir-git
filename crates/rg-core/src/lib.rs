//! Plombir Git core business logic.
//!
//! Handles users, repositories, authentication, access control,
//! issues, pull requests, wiki, LFS, webhooks, code reviews,
//! branch protection, collaborators, organizations, and notifications.
//!
//! ## Module Groups (for future crate splits)
//!
//! - **Identity**: auth, user, org
//! - **Collaboration**: repo, issue, pull_request, wiki, review, collaborator,
//!   label, board, time_tracking, branch_protection, webhook, notification
//! - **Delivery & CI**: ci, release, package_registry, mirror, import
//! - **Infrastructure**: search, lfs, email, audit, platform

// ── Identity & Auth ─────────────────────────────────
pub mod agent;
pub mod attachment;
pub mod attestation;
pub mod auth;
pub mod org;
pub mod user;

// ── Collaboration ───────────────────────────────────
pub mod board;
pub mod branch_protection;
pub mod collaborator;
pub mod issue;
pub mod issue_template;
pub mod label;
pub mod left_access; // What somebody removed leaves working behind them
pub mod notification;
pub mod pull_request;
pub mod push_hooks; // Transport-neutral post-push hooks (HTTP + SSH both call these)
pub mod reaction; // Who reacted to a comment, and with what
pub mod repo;
pub mod review;
pub mod time_tracking;
pub mod webhook;
pub mod wiki;

// ── Delivery & CI ───────────────────────────────────
pub mod artifact;
pub mod check_name; // What a commit status and a protection rule may call a check
pub mod ci;
pub mod ci_cache;
pub mod import;
pub mod mirror;
pub mod package_registry;
pub use rg_process::tar_headers; // For the server, which reads what git archives
pub mod release;

// ── Infrastructure ──────────────────────────────────
pub mod audit;
pub mod backup; // Scheduled SQLite snapshots, so "are there backups?" is a config answer
pub mod blob_storage;
pub mod db;
pub mod deletion_inventory; // Tombstones older than the journal, reported for an operator to settle
pub mod deletion_recovery; // Deletions killed mid-flight, and the startup pass that finishes them
pub mod deletion_request; // Who asked for an account or organization deletion that outlives its process
pub mod email;
pub mod instance;
pub mod lease; // Leases in the database that end with the work they were taken for
pub mod lfs;
pub mod list_state; // The `?state=` filter every issue / PR / milestone listing parses
pub mod namespace; // Which first path segments the application already answers for
pub mod net; // SSRF-hardened outbound HTTP for user-supplied URLs
pub mod operation_lock; // Who may move the bytes of a repository, account or organization, or merge a pull request
pub mod platform;
pub mod retention; // Bounded windows for the tables every event appends to
pub mod search; // Cross-platform abstractions
pub mod ssh_state; // Whether Git over SSH is served, for /health and /metrics
pub mod staging; // The `.tmp/` spools of in-flight uploads, and the startup sweep that retires them
pub mod storage_quota; // Opt-in per-repository storage budget across every upload store
pub mod storage_work; // Which entries of the recovery journal this process is still at work on
pub mod task_tracker; // Drain-aware tracker for detached fire-and-forget delivery tasks
pub mod text_limits; // How long a title or a body a person writes may be
pub mod yaml; // The one parser entry point for untrusted YAML (budgets, alias limits)

pub mod blocking; // Keep synchronous Git/IO phases off Tokio's worker threads
pub mod clone_budget; // Bytes one outbound clone or mirror fetch may write
pub(crate) mod committed_blob; // Size a committed file before it is read whole into memory
pub(crate) mod db_retry; // One retry policy for the bounded database-write loops
pub mod error; // Domain error types (CoreError)
pub mod git_sessions;
pub mod metrics_hook; // Observer hooks so the HTTP layer can meter core-crate events

#[cfg(all(test, unix))]
mod operation_lock_fault_tests; // What happens where locking a file fails
#[cfg(test)]
pub(crate) mod test_support; // Fixtures shared by unit tests of several services

use anyhow::Result;

/// The rule for a name that addresses the `/{owner}/…` namespace.
///
/// Deliberately a re-export rather than a second implementation. Usernames and
/// organisation names are two holders of *one* namespace — `/{owner}/{repo}`
/// resolves either — and this used to be a separate, looser copy of the rule:
/// up to 39 characters against 30, `char::is_alphanumeric` (so Cyrillic passed)
/// against ASCII, and no requirement to start with an alphanumeric character.
/// An organisation could therefore take a name no person could register, which
/// is a homograph waiting to happen in a namespace shared with usernames.
///
/// Every failure carries [`error::InvalidRequest`]: a handler that funnels the
/// result through `AppError::from` answers `400` with the rule that was broken
/// instead of blaming itself with a `500`.
pub use user::service::validate_username;

/// The suffix the git transport treats as decoration rather than as part of the
/// name.
///
/// Both transports strip exactly one of these off the last path segment —
/// `rg_http::git_http::strip_git_suffix` and `rg_ssh::parse_repo_owner_name` —
/// so that `owner/repo.git` and `owner/repo` reach the same bare repository,
/// which is what every git client expects.
const GIT_SUFFIX: &str = ".git";

/// Check if a repository name is valid.
///
/// Typed like [`validate_username`] — the request is what is wrong, and no
/// retry of it can succeed.
pub fn validate_repo_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(error::invalid_request("repository name cannot be empty"));
    }
    if name.len() > 100 {
        return Err(error::invalid_request(
            "repository name too long (max 100 characters)",
        ));
    }
    // ASCII, not `char::is_alphanumeric`. The unicode predicate accepts
    // Cyrillic `р` and `а`, so `раyment` and `payment` are two different
    // repositories in one namespace that render identically: a link to one in
    // an issue or a README is a link to the other as far as any reader can
    // tell, and in an organisation the author of the lookalike is any member
    // allowed to create a repository — not necessarily the owner.
    //
    // The segment above this one was tightened for exactly this reason and says
    // so in its own documentation (see [`validate_username`]: "a homograph
    // waiting to happen in a namespace shared with usernames"). This is the
    // other half of that decision.
    //
    // Only new names, as with the `.git` rule below: an existing repository
    // keeps working, and
    // `namespace::report_repositories_with_names_that_are_not_ascii` names the
    // ones that predate the rule at boot.
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != '.' {
            return Err(error::invalid_request(format!(
                "repository name contains invalid character: {c} — a name is ASCII letters, \
                 digits, '-', '_' and '.', because two names that differ only by script are one \
                 name to everybody reading them"
            )));
        }
    }
    // `.` and `..` are path segments with a meaning of their own. A repository
    // called either is addressed at `/{owner}/.`, which a browser and a git
    // client both resolve away before the request is sent — the row exists and
    // nothing can reach it. The dot itself stays legal: `my.project` is a name,
    // these two are not.
    if name == "." || name == ".." {
        return Err(error::invalid_request(
            "repository name cannot be '.' or '..' — a path segment of that name addresses a \
             directory rather than a repository",
        ));
    }
    // A name ending in `.git` is one the transport cannot address. Both git
    // transports strip the suffix, so `foo.git` is asked for as `foo`: with no
    // neighbour of that name the clone fails on a repository whose page opens
    // perfectly well, and *with* one it silently hands over the neighbour's
    // code. The second is the reason this is refused rather than documented —
    // a wrong result with nothing in the answer saying so.
    //
    // Refused whatever the case, because the rule an operator can hold in their
    // head is "a repository name may not end in `.git`". Keying it to the
    // lowercase spelling the strippers happen to use would make the answer
    // depend on knowing that `strip_suffix` is case-sensitive, which is not a
    // rule anybody can state.
    //
    // Only new names: `fork_repo` and `transfer_repo` carry an existing one, so
    // a repository created before this rule keeps working — with the ambiguity
    // it already had. `namespace::report_repositories_the_transport_cannot_address`
    // names those at boot instead of leaving them to be discovered by a bad
    // clone.
    if name.to_ascii_lowercase().ends_with(GIT_SUFFIX) {
        return Err(error::invalid_request(format!(
            "repository name cannot end in '{GIT_SUFFIX}': the git transport strips that suffix, \
             so '{name}' would be requested as '{}' and clone the wrong repository",
            &name[..name.len() - GIT_SUFFIX.len()]
        )));
    }
    Ok(())
}

/// The one shape a label or board-column colour may have.
///
/// Labels accepted any string that started with `#` and was seven characters
/// long, so `#0;x:1;` was a colour; board columns stored whatever arrived with
/// no check at all. Those values are not decoration: the web client writes them
/// into a `style` attribute (`background-color: {color}`), and the app's CSP
/// carries `style-src 'unsafe-inline'`, so the string the caller sent becomes
/// CSS in someone else's page.
///
/// One rule for every writer, stated where both services can reach it. The
/// normalised lowercase form is returned rather than `()` so the stored value
/// is always exactly `#rrggbb` — no second copy of the case-folding rule in a
/// caller that forgets it.
///
/// Typed like the validators above: the request is what is wrong, and the HTTP
/// layer answers `400` with the rule that was broken, never a `500`.
pub fn validate_hex_color(color: &str) -> Result<String> {
    let bytes = color.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        return Err(error::invalid_request(
            "color must be a hex string like #ff0000",
        ));
    }
    Ok(color.to_ascii_lowercase())
}

#[cfg(test)]
mod color_tests {
    use super::validate_hex_color;

    #[test]
    fn a_six_digit_hex_colour_is_accepted_and_normalised() {
        for (input, expected) in [("#ff0000", "#ff0000"), ("#ABCDEF", "#abcdef")] {
            assert_eq!(
                validate_hex_color(input).expect("a #rrggbb colour must pass"),
                expected
            );
        }
    }

    /// `#0;x:1;` is exactly the payload the old length check let through: it
    /// starts with `#` and is seven characters long, and it closes the CSS
    /// declaration it was interpolated into.
    #[test]
    fn a_colour_that_escapes_its_style_declaration_is_refused() {
        for input in [
            "#0;x:1;", "#12345", "#1234567", "#123456 ", "123456", "red", "", "#gggggg", "#12 456",
            "#-23456",
        ] {
            let error =
                validate_hex_color(input).expect_err("this value must be refused as a colour");
            assert!(
                format!("{error:#}").contains("hex string"),
                "the refusal must state the rule for `{input}`: {error:#}"
            );
        }
    }

    #[test]
    fn a_colour_longer_than_seven_bytes_is_refused_without_slicing_it() {
        // Non-ASCII bytes must fail the byte-length check, not a char-index
        // slice somewhere after it.
        for input in ["#1234567é", "#ééééééé"] {
            assert!(validate_hex_color(input).is_err());
        }
    }
}

#[cfg(test)]
mod repo_name_tests {
    use super::validate_repo_name;

    fn refusal(name: &str) -> String {
        format!(
            "{:#}",
            validate_repo_name(name).expect_err("this name must be refused")
        )
    }

    /// The defect: both git transports strip one `.git` off the last path
    /// segment, so a repository called `foo.git` is asked for as `foo`. With no
    /// `foo` next to it the clone fails on a repository whose page opens
    /// perfectly well; **with** one it hands over the neighbour's code and says
    /// nothing. `foo.git` is not a contrived name either — it is what
    /// `git clone --bare` produces, so a mirror or an import is the likely way
    /// it reaches the database.
    #[test]
    fn a_name_the_git_transport_would_strip_is_refused_by_name() {
        for name in ["foo.git", "foo.GIT", "foo.Git", ".git"] {
            let refusal = refusal(name);
            assert!(
                refusal.contains(".git") && refusal.contains(name),
                "the refusal must name the rule and what was typed: {refusal}"
            );
        }
    }

    /// The rule is the suffix, not the four letters anywhere in the name — a
    /// rule that took `git` away from everybody would be a worse trade than the
    /// ambiguity it prevents.
    #[test]
    fn a_name_that_merely_contains_git_is_still_a_name() {
        for name in ["git", "gitea", "foo.git.example", "my.git.hub", "dotgit"] {
            validate_repo_name(name)
                .unwrap_or_else(|error| panic!("`{name}` must stay valid: {error:#}"));
        }
    }

    /// `.` and `..` are path segments with a meaning of their own: a browser and
    /// a git client both resolve `/{owner}/..` away before the request is sent,
    /// so the row exists and nothing can reach it. The dot itself stays legal.
    #[test]
    fn the_two_names_that_are_directory_traversal_are_refused() {
        for name in [".", ".."] {
            assert!(
                refusal(name).contains("path segment"),
                "the refusal must say why a bare dot is not a name: {}",
                refusal(name)
            );
            assert!(!refusal(name).contains("  "), "a gap in the refusal");
        }
        for name in ["...", "a.b", ".hidden"] {
            validate_repo_name(name)
                .unwrap_or_else(|error| panic!("`{name}` must stay valid: {error:#}"));
        }
    }

    /// The homograph the owner segment was tightened against, one segment down.
    ///
    /// `payment` and `раyment` — the second with a Cyrillic `р` and `а` — are
    /// two repositories that render identically, so a link to either reads as a
    /// link to the other. `char::is_alphanumeric` accepted both.
    #[test]
    fn a_name_that_only_looks_like_another_name_is_refused() {
        for name in [
            "\u{0440}\u{0430}yment", // Cyrillic er + a, then ASCII "yment"
            "café",
            "\u{4ed3}\u{5e93}", // 仓库
            "pay\u{200b}ment",  // a zero-width space, which renders as nothing at all
        ] {
            let refusal = refusal(name);
            assert!(
                refusal.contains("invalid character"),
                "`{name}` must be refused as a character the rule does not allow: {refusal}"
            );
        }
    }

    /// The rule is the alphabet, not a ban on everything unfamiliar: the ASCII
    /// names people actually use have to keep working, or the trade is a bad
    /// one.
    #[test]
    fn the_ascii_names_people_use_are_untouched() {
        for name in ["payment", "my-repo", "my_repo", "my.project", "v2", "R2D2"] {
            validate_repo_name(name)
                .unwrap_or_else(|error| panic!("`{name}` must stay valid: {error:#}"));
        }
    }
}
