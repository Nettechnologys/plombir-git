//! Branches and tags created and deleted on a person's behalf — the branches
//! and tags API, a merge's "delete head branch", a release that needs its tag.
//!
//! Every one of these goes through [`rg_git::protocol::receive_pack::
//! apply_server_ref_updates`] under the policy a `git push` from the same
//! person meets ([`crate::branch_protection::push_rules::
//! load_receive_pack_policy`]). That is the whole point of the module: a ref
//! moved over HTTP, over SSH or through the API must be refused for the same
//! reasons, with the same words (card_2060696224ff).

use std::path::Path;

use anyhow::{Context, Result};
use rg_git::protocol::receive_pack::{apply_server_ref_updates, RefUpdate};
use sea_orm::DatabaseConnection;

/// The all-zero object id: "this ref had no value" / "remove this ref".
pub const NULL_SHA: &str = "0000000000000000000000000000000000000000";

/// The current value of `refname` — the object it names, unpeeled, so an
/// annotated tag answers with the tag object a deletion must name — or `None`
/// when there is no such ref.
pub fn ref_value(repo_path: &Path, refname: &str) -> Result<Option<String>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let Some(reference) = repo
        .try_find_reference(refname)
        .with_context(|| format!("failed to look up {refname}"))?
    else {
        return Ok(None);
    };
    Ok(reference.target().try_id().map(|id| id.to_string()))
}

/// The commit `revision` names, as [`resolve_client_ref`] reads it, or a typed
/// [`crate::error::InvalidRequest`] naming what did not resolve.
///
/// A ref created at the answer shows it to everybody, so it has to be a commit
/// that the repository shows its clients already, by the rule every read by id
/// follows. The heads of forks, merge groups and what a force push left behind
/// are in the object database as well; however one of them is spelled, it is
/// refused in the words of a commit that is not there.
pub fn resolve_commit(repo_path: &Path, revision: &str) -> Result<String> {
    let unresolved = || {
        crate::error::invalid_request(format!(
            "'{revision}' is not a branch, tag or commit in this repository"
        ))
    };
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let id = match resolve_client_ref(&repo, revision, repo_path) {
        Ok(id) => id,
        Err(error)
            if error.is::<crate::error::NotFound>()
                || error.is::<crate::error::InvalidRequest>() =>
        {
            return Err(unresolved())
        }
        Err(error) => return Err(error),
    };
    let object = id.object().context("failed to read the named object")?;
    let commit = object
        .peel_to_commit()
        .map_err(|_| unresolved())?
        .id
        .to_string();
    Ok(commit)
}

/// The object a client's name for a commit stands for: `HEAD`, a branch, a tag,
/// a full ref name outside the server's own namespaces, or the id of a commit,
/// full or abbreviated, that the repository shows its clients.
///
/// The one reading of such a name: the content endpoints take it, and so does
/// whatever starts a ref ([`resolve_commit`]). Git's own reading takes
/// expressions as well — `<id>~1`, `:/text`, `ref@{1}` — which start from any
/// object there is and so say of a hidden one that it exists; and it has one
/// error for an absent name and a broken store.
pub fn resolve_client_ref<'repo>(
    repo: &'repo gix::Repository,
    git_ref: &str,
    repo_path: &Path,
) -> Result<gix::Id<'repo>> {
    use gix::prelude::ObjectIdExt as _;

    if git_ref == "HEAD" {
        let head = repo.head().with_context(|| {
            format!(
                "reading HEAD before resolving ref in {}",
                repo_path.display()
            )
        })?;

        return head
            .try_into_peeled_id()
            .with_context(|| format!("resolving HEAD in {}", repo_path.display()))?
            .ok_or_else(|| anyhow::Error::new(crate::error::NotFound::new("ref")));
    }

    // A spelling Git's own ref grammar rejects is a deterministic client
    // mistake, not a storage failure. `try_find_reference` refuses `main^`,
    // `@{-1}`, `refs/heads/-x` and `a..b` too, but only as an anonymous gix
    // validation error, which `AppError::from` could report to the caller as
    // nothing but a 500 — the one answer that invites a retry of a request that
    // can never succeed.
    //
    // A commit SHA, full or abbreviated, needs no exception here: hex digits
    // spell a legal branch name, so a SHA passes this gate and is resolved
    // against the object database further down.
    let malformed = if git_ref.starts_with("refs/") {
        rg_git::refname::validate_refname(git_ref).is_err()
    } else {
        rg_git::refname::validate_branch_name(git_ref).is_err()
    };
    if malformed {
        // Fixed text: the rejected ref is caller-chosen and reaches the client
        // verbatim in the response body, the same reason
        // `validate_repo_file_path` does not echo its input.
        return Err(crate::error::invalid_request("invalid ref name"));
    }

    // The namespaces the server writes for itself — a fork pull request's
    // scratch head, the merge queue's groups, an import's pull request heads —
    // are no ref a client is shown, and fetch refuses them; read here by full
    // name they were the same objects through a second door
    // (card_7443e2b0ba2c). Answered as an absent ref, so the refusal does not
    // say that one exists.
    if rg_git::ref_advertisement::is_server_owned(git_ref) {
        return Err(anyhow::Error::new(crate::error::NotFound::new("ref")));
    }

    // A full commit id is the commit, whatever a branch is called: permanent
    // links are made of it (card_843fb75f436b).
    if let Ok(id) = gix::ObjectId::from_hex(git_ref.as_bytes()) {
        if repo.has_object(id) {
            match visible_commit_by_id(id.attach(repo), git_ref, repo_path) {
                Err(error) if error.is::<crate::error::NotFound>() => {}
                commit => return commit,
            }
        }
    }

    // The API documents branch, tag, and fully qualified ref names. The
    // `Option` from this lookup is the one honest "the client named no such
    // ref" outcome; malformed ref data and I/O errors remain server failures.
    let ref_names = if git_ref.starts_with("refs/") {
        vec![git_ref.to_owned()]
    } else {
        vec![
            format!("refs/heads/{git_ref}"),
            format!("refs/tags/{git_ref}"),
        ]
    };
    for ref_name in ref_names {
        let Some(mut reference) = repo
            .try_find_reference(ref_name.as_str())
            .with_context(|| format!("looking up ref '{}' in {}", ref_name, repo_path.display()))?
        else {
            continue;
        };

        return reference
            .peel_to_id()
            .with_context(|| format!("resolving ref '{}' in {}", ref_name, repo_path.display()));
    }

    // A commit SHA — full or abbreviated — is also a documented ref form. It
    // has no reference namespace to look up, so it is resolved against the
    // object database, and an abbreviation only after the named-ref branch
    // above has ruled out a real reference of the same spelling. `lookup_prefix` is what keeps the
    // boundary honest here too: its `None` is "no object has this id", while an
    // object database that cannot be scanned is an `Err`. Routed through
    // `rev_parse_single` both came back as `404 ref not found`.
    if let Ok(prefix) = gix::hash::Prefix::from_hex(git_ref) {
        let resolution = repo.objects.lookup_prefix(prefix, None).with_context(|| {
            format!(
                "looking up ref '{}' in the object database of {}",
                git_ref,
                repo_path.display()
            )
        })?;
        let id = match resolution {
            None => return Err(anyhow::Error::new(crate::error::NotFound::new("ref"))),
            Some(Ok(id)) => id.attach(repo),
            // An ambiguous SHA prefix is a malformed request, not an absent ref
            // and not a storage failure.
            Some(Err(())) => return Err(crate::error::invalid_request("ref SHA is ambiguous")),
        };
        return visible_commit_by_id(id, git_ref, repo_path);
    }

    Err(anyhow::Error::new(crate::error::NotFound::new("ref")))
}

/// `id`, a commit (or a tag of one) the client named by its id, when the
/// client may read it: when it is reachable from a ref the repository shows
/// clients, as a fetch requires (card_7443e2b0ba2c). The object database holds
/// more than that — a fork pull request's head is fetched into the base
/// repository to diff or merge it — and a token confined to this repository
/// must not read another one's code through it.
///
/// A tree or blob is no documented ref form and is refused outright: what
/// carries one is the commit a client should name instead. Every refusal is
/// the absent ref's `404`, so it does not tell that the object exists.
fn visible_commit_by_id<'repo>(
    id: gix::Id<'repo>,
    git_ref: &str,
    repo_path: &Path,
) -> Result<gix::Id<'repo>> {
    let not_found = || anyhow::Error::new(crate::error::NotFound::new("ref"));
    let object = id.object().with_context(|| {
        format!(
            "reading ref '{git_ref}' from the object database of {}",
            repo_path.display()
        )
    })?;
    let commit = match object.kind {
        gix::object::Kind::Commit => id.detach(),
        gix::object::Kind::Tag => match object.peel_to_kind(gix::object::Kind::Commit) {
            Ok(commit) => commit.id,
            Err(_) => return Err(not_found()),
        },
        gix::object::Kind::Tree | gix::object::Kind::Blob => return Err(not_found()),
    };
    let visible =
        rg_git::ref_advertisement::commit_visible_to_clients(repo_path, &commit.to_string())
            .with_context(|| {
                format!(
                    "checking that ref '{git_ref}' is reachable in {}",
                    repo_path.display()
                )
            })?;
    if visible {
        Ok(id)
    } else {
        Err(not_found())
    }
}

/// Keep a complete ref read on the blocking pool, including repository open
/// and object lookup. The closure owns any names it needs across the await.
pub(crate) async fn run_ref_read<T, F>(repo_path: &Path, what: &'static str, read: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Path) -> Result<T> + Send + 'static,
{
    let repo_path = repo_path.to_path_buf();
    crate::blocking::run_blocking_git(what, move || read(&repo_path)).await
}

/// Check whether `actor_id` (under the current request's credential) is
/// permitted to push `refname`, applying the same token-scope, pull-mirror,
/// and branch/tag protection rules as [`change_ref`].
pub async fn check_ref_push_allowed(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: Option<i64>,
    refname: &str,
) -> Result<()> {
    crate::auth::credential_context::refuse_ref_outside_write_scope(db, repo_id, refname, false)
        .await?;
    let credential = crate::auth::credential_context::current().unwrap_or_default();
    let policy = crate::branch_protection::push_rules::load_receive_pack_policy(
        db,
        repo_id,
        actor_id,
        None,
        credential.deny_protected_writes,
        None,
        credential.agent_run_attempt_id,
    )
    .await
    .context("load push policy")?;
    if let Some(reason) = policy.rejection_reason(refname) {
        return Err(crate::error::conflict(reason.to_string()));
    }
    Ok(())
}

/// Apply one ref change under the caller's push policy.
///
/// `actor_id` is the account the change is made for — the one whose
/// protection exemptions apply. A token kept off protected branches is held to
/// that here too, through the request's published credential.
///
/// A refusal is a typed [`crate::error::Conflict`] carrying the reason a
/// pusher would read in its `ng` line. The landed [`RefUpdate`] comes back for
/// the caller to hand to the post-push hooks — webhooks, CI cancellation, the
/// open-PR head refresh — exactly as a push does.
pub async fn change_ref(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    actor_id: Option<i64>,
    refname: &str,
    old_sha: &str,
    new_sha: &str,
) -> Result<RefUpdate> {
    // A token confined to some refs is refused any other here, as a 403 the
    // audit log records — every ref this module moves passes through this
    // function. It is the server's own door, so the scope is checked by the
    // door rather than handed to the policy below as a push's would be.
    crate::auth::credential_context::refuse_ref_outside_write_scope(
        db,
        repo_id,
        refname,
        new_sha == NULL_SHA,
    )
    .await?;
    let credential = crate::auth::credential_context::current().unwrap_or_default();
    let policy = crate::branch_protection::push_rules::load_receive_pack_policy(
        db,
        repo_id,
        actor_id,
        None,
        credential.deny_protected_writes,
        None,
        credential.agent_run_attempt_id,
    )
    .await
    .context("load push policy")?;
    let mut updates = apply_server_ref_updates(
        repo_path,
        vec![(
            old_sha.to_string(),
            new_sha.to_string(),
            refname.to_string(),
        )],
        &policy,
    )
    .await?;
    let update = updates.pop().context("ref change produced no outcome")?;
    if update.status != "ok" {
        return Err(crate::error::conflict(update.message));
    }
    Ok(update)
}

/// Refuse a ref no pipeline, pull request or release could record.
fn check_new_ref_length(refname: &str) -> Result<()> {
    rg_git::refname::check_new_refname_length(refname)
        .map_err(|error| crate::error::invalid_request(error.to_string()))
}

/// Create `refname` at the commit `start` names, or refuse it because the `kind`
/// `name` is there already.
///
/// The objects of the repository are kept from the moment `start` is read: what
/// only a ref needed that goes meanwhile is deleted with it.
#[allow(clippy::too_many_arguments)]
async fn create_ref(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    actor_id: Option<i64>,
    refname: &str,
    kind: &'static str,
    name: &str,
    start: &str,
) -> Result<RefUpdate> {
    check_new_ref_length(refname)?;
    let read = {
        let (refname, name, start) = (refname.to_owned(), name.to_owned(), start.to_owned());
        move |path: &Path| {
            if ref_value(path, &refname)?.is_some() {
                return Err(crate::error::conflict(format!(
                    "{kind} '{name}' already exists"
                )));
            }
            resolve_commit(path, &start)
        }
    };
    let create = async {
        let commit = run_ref_read(repo_path, "resolve ref creation", read).await?;
        change_ref(db, repo_path, repo_id, actor_id, refname, NULL_SHA, &commit).await
    };
    let repo_root = super::objects::root_of(repo_path)?;
    let create = super::objects::while_kept(repo_root, repo_id, create);
    super::service::while_in_place(db, repo_path, repo_id, create).await
}

/// Create `refs/heads/<branch>` at the commit `from` names.
pub async fn create_branch(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    actor_id: Option<i64>,
    branch: &str,
    from: &str,
) -> Result<RefUpdate> {
    crate::auth::credential_context::refuse_protected_write(db, repo_id, branch).await?;
    let refname = format!("refs/heads/{branch}");
    create_ref(
        db, repo_path, repo_id, actor_id, &refname, "branch", branch, from,
    )
    .await
}

/// Create the lightweight tag `refs/tags/<tag>` at the commit `target` names.
pub async fn create_tag(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    actor_id: Option<i64>,
    tag: &str,
    target: &str,
) -> Result<RefUpdate> {
    let refname = format!("refs/tags/{tag}");
    create_ref(
        db, repo_path, repo_id, actor_id, &refname, "tag", tag, target,
    )
    .await
}

/// Delete `refs/heads/<branch>`, as `git push origin :<branch>` would.
pub async fn delete_branch(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    actor_id: Option<i64>,
    branch: &str,
) -> Result<RefUpdate> {
    crate::auth::credential_context::refuse_protected_write(db, repo_id, branch).await?;
    delete_named_ref(
        db,
        repo_path,
        repo_id,
        actor_id,
        &format!("refs/heads/{branch}"),
        "branch",
    )
    .await
}

/// Delete `refs/tags/<tag>`, as `git push origin :refs/tags/<tag>` would.
pub async fn delete_tag(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    actor_id: Option<i64>,
    tag: &str,
) -> Result<RefUpdate> {
    delete_named_ref(
        db,
        repo_path,
        repo_id,
        actor_id,
        &format!("refs/tags/{tag}"),
        "tag",
    )
    .await
}

async fn delete_named_ref(
    db: &DatabaseConnection,
    repo_path: &Path,
    repo_id: i64,
    actor_id: Option<i64>,
    refname: &str,
    kind: &'static str,
) -> Result<RefUpdate> {
    if rg_git::refname::validate_refname(refname).is_err() {
        return Err(crate::error::invalid_request(format!(
            "'{refname}' is not a valid {kind} name"
        )));
    }
    let delete = async {
        let current = run_ref_read(repo_path, "resolve ref deletion", {
            let refname = refname.to_owned();
            move |path| ref_value(path, &refname)?.ok_or_else(|| crate::error::not_found(kind))
        })
        .await?;
        change_ref(
            db, repo_path, repo_id, actor_id, refname, &current, NULL_SHA,
        )
        .await
    };
    super::service::while_in_place(db, repo_path, repo_id, delete).await
}

/// The head branch a merge just consumed, deleted — the "delete head branch
/// after merge" a person ticks on the merge form (card_2060696224ff).
///
/// Removed only while it still names `merged_sha`, the commit the merge took:
/// a push that landed on the branch after the merge must not be thrown away
/// with it. Kept, with the reason as a [`crate::error::Conflict`], when another
/// open pull request still reads the branch or goes into it, when the person may not write to
/// the repository it lives in (a fork they do not own), or when a push rule
/// refuses the deletion — the same rules as `git push origin :<branch>`.
///
/// Returns the id of the head repository with the deletion, for the caller's
/// post-push hooks.
pub async fn delete_merged_head_branch(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &rg_db::entities::pull_request::Model,
    actor_id: i64,
) -> Result<(i64, RefUpdate)> {
    let head_repo_id = pr.head_repo_id.unwrap_or(pr.repo_id);
    let head_repo = rg_db::ops::repo_ops::find_by_id(db, head_repo_id)
        .await?
        .ok_or_else(|| crate::error::conflict("the head repository no longer exists"))?;
    if !crate::repo::service::can_write_repo(db, &head_repo, Some(actor_id)).await? {
        return Err(crate::error::conflict(
            "you may not delete branches in the head repository",
        ));
    }
    let Some(merged_sha) = pr.head_sha.as_deref() else {
        return Err(crate::error::conflict(
            "the merged head commit is not recorded",
        ));
    };
    let still_open =
        rg_db::ops::pull_request_ops::count_open_with_head(db, head_repo.id, &pr.head_branch)
            .await?;
    if still_open > 0 {
        return Err(crate::error::conflict(format!(
            "branch '{}' is the head of {still_open} other open pull request(s)",
            pr.head_branch
        )));
    }
    let owner =
        crate::repo::service::repository_namespace_name(db, head_repo.owner_id, head_repo.org_id)
            .await?;
    let path = repo_root.join(format!("{owner}/{}.git", head_repo.name));
    crate::auth::credential_context::refuse_protected_write(db, head_repo.id, &pr.head_branch)
        .await?;
    let refname = format!("refs/heads/{}", pr.head_branch);
    let delete = change_ref(
        db,
        &path,
        head_repo.id,
        Some(actor_id),
        &refname,
        merged_sha,
        NULL_SHA,
    );
    let update = super::service::while_in_place(db, &path, head_repo.id, delete).await?;
    Ok((head_repo.id, update))
}

#[cfg(test)]
mod tests {
    use super::{ref_value, run_ref_read};

    #[tokio::test(flavor = "current_thread")]
    async fn a_delayed_ref_read_does_not_block_the_async_worker() {
        use std::time::{Duration, Instant};

        let repo = tempfile::tempdir().expect("temporary repository");
        gix::create::into(
            repo.path(),
            gix::create::Kind::Bare,
            gix::create::Options::default(),
        )
        .expect("create bare repository");
        let path = repo.path().to_path_buf();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            release_tx.send(()).expect("release delayed ref read");
        });

        let started = Instant::now();
        let read = tokio::spawn(async move {
            run_ref_read(&path, "test delayed ref read", move |path| {
                entered_tx.send(()).expect("signal ref read start");
                release_rx.recv().expect("wait for ref read release");
                ref_value(path, "refs/heads/missing")
            })
            .await
        });
        entered_rx.await.expect("ref read must start");
        tokio::time::timeout(Duration::from_millis(500), tokio::spawn(async {}))
            .await
            .expect("a cheap async task was blocked by the Git read")
            .expect("cheap task joins");
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(
            read.await.expect("read task joins").expect("read succeeds"),
            None
        );
        release.join().expect("release thread joins");
    }
}
