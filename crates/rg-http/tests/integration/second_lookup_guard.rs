//! Source guard: a request looks its repository up by name once.
//!
//! Access is decided about a row. A repository can be renamed right after that,
//! and its name taken by another one, so a handler that asks for the name again
//! may be given a repository nobody was asked about. The registry, the package
//! reads and both git transports did that (card_2ecf3c150b69). What a gate has
//! let in goes on by its id.
//!
//! A race cannot be driven through every handler, and the line this is about is
//! an ordinary one, so the guard reads the source: [`MAY_LOOK_UP`] names every
//! function that looks a repository up by name, with why it may and how many
//! times it does. A new one is either such a function, and goes on the list, or
//! runs after a gate and takes the repository from it.
//!
//! What it does not see: a path of a repository that is put together from the
//! `owner` and `name` of the request, or of a row read before.

use std::collections::BTreeMap;

use crate::common::source_scan::{
    crate_relative, is_ident_char, production_rust_code_only, rust_files, workspace_crates,
};

/// The functions that turn `owner` and `name` into a repository.
const LOOKUPS: &[&str] = &[
    "find_repo_by_owner_name",
    "find_repo_and_namespace_by_owner_name",
    "find_repo_and_namespace_for_registry",
    "find_personal_by_owner_and_name",
    "find_by_org_and_name",
    "find_decided_in_namespace",
    "find_in_namespace_by_name_key",
    "find_in_namespace_in_any_case",
];

const SCANNED: &[&str] = &["rg-http/src", "rg-ssh/src", "rg-core/src"];

/// The file, the function, how many lookups it has, and why.
const MAY_LOOK_UP: &[(&str, &str, usize, &str)] = &[
    (
        "rg-http/src/api/repo_access.rs",
        "resolve_repo",
        1,
        "the lookup of the REST and the LFS gates, for a request that has none yet",
    ),
    (
        "rg-http/src/api/repo_access.rs",
        "require_namespace_write",
        1,
        "the gate of a repository named in a body",
    ),
    (
        "rg-http/src/api/repo_access.rs",
        "from_request",
        1,
        "the head repository of a pull request, which this gate decides about",
    ),
    (
        "rg-http/src/agent_scope.rs",
        "enforce",
        1,
        "the allow-list of a token, which hands the repository to the gate",
    ),
    (
        "rg-http/src/git_http.rs",
        "check_git_access",
        1,
        "the gate of git over HTTP",
    ),
    (
        "rg-http/src/oci.rs",
        "check_access",
        1,
        "the gate of the image registry",
    ),
    (
        "rg-http/src/oci.rs",
        "grant_repository_scope",
        1,
        "what a registry token is issued for; the gate decides again when it is used",
    ),
    (
        "rg-http/src/handlers.rs",
        "public_repo_preview",
        1,
        "the page shell, which asks for itself what a visitor may read",
    ),
    (
        "rg-http/src/api/bots.rs",
        "resolve_repository_names",
        1,
        "repositories named in a body, each asked about there",
    ),
    (
        "rg-http/src/api/runners.rs",
        "register",
        1,
        "a repository named in a body, asked about there",
    ),
    (
        "rg-http/src/api/imports.rs",
        "import_task_to_cancel",
        1,
        "the target of an import that has no repository yet",
    ),
    (
        "rg-http/src/api/mcp.rs",
        "record_tool_call",
        1,
        "the journal of a call that is over",
    ),
    (
        "rg-ssh/src/lib.rs",
        "authorize_git_service",
        1,
        "the gate of git over SSH",
    ),
    (
        "rg-core/src/pull_request/service.rs",
        "resolve_head_ref",
        1,
        "the fork a head is named by, which has to be a fork of the repository it already has",
    ),
    (
        "rg-core/src/package_registry/oci/namespace.rs",
        "is_own_spelling",
        2,
        "looks for a twin of the repository it already has",
    ),
    (
        "rg-core/src/repo/service.rs",
        "find_repo_by_owner_name",
        1,
        "a lookup itself",
    ),
    (
        "rg-core/src/repo/service.rs",
        "find_repo_and_namespace_by_owner_name",
        2,
        "a lookup itself",
    ),
    (
        "rg-core/src/repo/service.rs",
        "find_repo_and_namespace_for_registry",
        2,
        "a lookup itself",
    ),
    (
        "rg-core/src/repo/service.rs",
        "find_renamed_repo",
        1,
        "whether somebody has the old address, which is not redirected then",
    ),
    (
        "rg-core/src/repo/service.rs",
        "ensure_repo_name_free",
        1,
        "whether a name is free",
    ),
    (
        "rg-core/src/repo/service.rs",
        "rebind_locked_repository",
        1,
        "whether the repository it already has is still where it was asked for",
    ),
    (
        "rg-core/src/repo/objects.rs",
        "discard_unfinished_in",
        1,
        "whose directory this is, which was found on the disk",
    ),
    (
        "rg-core/src/deletion_recovery.rs",
        "repository_creation_exists",
        1,
        "whether a creation that was cut short has its row",
    ),
    (
        "rg-core/src/deletion_recovery.rs",
        "live_repository_at",
        1,
        "whose directory this is, before it is deleted as nobody's",
    ),
    (
        "rg-core/src/import/service.rs",
        "named",
        1,
        "the target of an import from the command line, which has no gate; a request takes it from the gate",
    ),
    (
        "rg-core/src/import/service.rs",
        "resolve_or_create_target_repo",
        1,
        "the target of an import that had no repository when it was asked for",
    ),
    (
        "rg-core/src/import/service.rs",
        "take_turn",
        1,
        "whether the repository it already has is still the target",
    ),
];

/// How many lookups each function of `text` has.
fn lookups(text: &str) -> BTreeMap<String, usize> {
    let code = production_rust_code_only(text);
    let mut found = BTreeMap::new();
    let mut within = String::new();
    let mut rest = code.as_str();
    let mut previous = "";
    while let Some(start) = rest.find(is_ident_char) {
        // `fn(Name)` is a type, and says nothing of where this is.
        let is_named = rest[..start].trim().is_empty();
        rest = &rest[start..];
        let end = rest.find(|c| !is_ident_char(c)).unwrap_or(rest.len());
        let word = &rest[..end];
        rest = &rest[end..];
        if previous == "fn" && is_named {
            within = word.to_string();
        } else if LOOKUPS.contains(&word) && !rest.starts_with([';', ',', '}']) {
            // Anything but an import.
            *found.entry(within.clone()).or_default() += 1;
        }
        previous = word;
    }
    found
}

#[test]
fn a_function_type_is_not_taken_for_the_function_a_lookup_is_in() {
    let text = "async fn outer(then: fn(Model) -> bool) {\n    \
                find_repo_by_owner_name(db, owner, name).await;\n}\n";
    assert_eq!(lookups(text), BTreeMap::from([("outer".to_string(), 1)]));
}

#[test]
fn a_repository_is_looked_up_by_name_only_where_access_is_decided() {
    let crates = workspace_crates();
    let mut found = BTreeMap::new();
    for scanned in SCANNED {
        let mut files = Vec::new();
        rust_files(&crates.join(scanned), &mut files);
        assert!(!files.is_empty(), "nothing to read under {scanned}");
        for file in files {
            let text = std::fs::read_to_string(&file).expect("read source file");
            for (function, times) in lookups(&text) {
                found.insert((crate_relative(&file), function), times);
            }
        }
    }
    let listed: BTreeMap<_, _> = MAY_LOOK_UP
        .iter()
        .map(|(file, function, times, _)| ((file.to_string(), function.to_string()), *times))
        .collect();

    let more: Vec<_> = found
        .iter()
        .filter(|(at, times)| **times > listed.get(at).copied().unwrap_or(0))
        .collect();
    assert!(
        more.is_empty(),
        "a repository is looked up by its name here, and is not on the list for it: {more:#?}\n\
         Take the repository from the gate that let the request in, and go on by its id"
    );
    let gone: Vec<_> = listed
        .iter()
        .filter(|(at, times)| **times > found.get(at).copied().unwrap_or(0))
        .collect();
    assert!(
        gone.is_empty(),
        "MAY_LOOK_UP lists lookups that are not there any more: {gone:#?}"
    );
}

#[test]
fn a_lookup_is_counted_where_it_is_made() {
    const SAMPLE: &str = r####"
use crate::repo::service::find_repo_by_owner_name;
// find_repo_by_owner_name(db, a, b)
pub async fn gate(db: &Db) {
    let said = "find_repo_by_owner_name(db, a, b)";
    find_repo_by_owner_name(db, "a", "b").await;
}
impl Handler {
    async fn twice(&self) {
        service::find_repo_by_owner_name(db, a, b).await;
        tokio::spawn(async move {
            rg_core::repo::service::find_repo_and_namespace_for_registry(db, a, b).await
        });
    }
}
fn find_repo_by_owner_name_of_somebody() {}
#[cfg(test)]
mod tests {
    fn fixture() { find_repo_by_owner_name(db, a, b); }
}
"####;
    let expected = [("gate".to_string(), 1), ("twice".to_string(), 2)];
    assert_eq!(lookups(SAMPLE), BTreeMap::from(expected));
}
