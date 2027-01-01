//! One fail-closed view of the refs exposed by Git protocol advertisements.
//!
//! [`collect`] is the server's own view, every ref the repository holds.
//! [`collect_for_clients`] is what a protocol advertisement may show: the same
//! minus the namespaces the server writes for its own work. Those refs used to
//! go out to every `git ls-remote` and `git clone --mirror` — the branch names
//! of other people's forks among them — and a mirror client then kept their
//! objects alive as well (card_18044eadb6d6).

use std::path::Path;

use anyhow::{Context, Result};

/// Run a complete ref read away from Tokio's async workers. The closure owns
/// its path and returns only Send data; no gix repository crosses an await.
pub(crate) async fn run_blocking_ref_read<T, F>(operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .context("ref advertisement blocking task failed")?
}

pub async fn collect_for_clients_async(repo_path: &Path) -> Result<RefAdvertisement> {
    let repo_path = repo_path.to_path_buf();
    run_blocking_ref_read(move || collect_for_clients(&repo_path)).await
}

/// The repository state needed by v0/v1 advertisements and protocol v2
/// `ls-refs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefAdvertisement {
    /// All refs below `refs/`, with symbolic refs resolved to their object id.
    pub refs: Vec<(String, String)>,
    /// The peeled object id of `HEAD`, or `None` only for a legitimate unborn
    /// repository.
    pub head_oid: Option<String>,
    /// The symbolic target of `HEAD`, when it is not detached.
    pub head_target: Option<String>,
}

/// Ref namespaces the server writes for itself and shows no client.
///
/// * `refs/forks/` — the scratch copy of a fork pull request's head, fetched
///   into the base repository to diff or merge it. Removed when that operation
///   ends, or by the daily pass if its process died; older versions left one per
///   pull request behind.
/// * `refs/merge-queue/` — the merge-group commit of a queued pull request,
///   kept so the commit outlives the pass that built it. Runners receive the
///   workspace as an archive, not by fetching this ref.
/// * `refs/imported-pulls/` — the head of every pull request an import brought
///   from its source, so the commits of one whose branch was deleted stay in
///   the repository instead of being collected as unreachable.
/// * `refs/plombir/` — the commits a pull request needs whatever becomes of its
///   branches (`refs/plombir/pr/<id>/…`): its head, the base and the commit of
///   its merge, and the heads people reviewed. Written through [`crate::kept_refs`].
pub const SERVER_PRIVATE_NAMESPACES: &[&str] = &[
    "refs/forks/",
    "refs/merge-queue/",
    "refs/imported-pulls/",
    "refs/plombir/",
];

/// Every ref, on the command line of a git that walks a repository of this server.
///
/// By itself `--all` means the `HEAD` of every linked working tree as well. A job of
/// CI starts with a `git worktree add`, and for a moment that `HEAD` names no commit:
/// git then refuses to walk at all.
pub(crate) const EVERY_REF: [&str; 2] = ["--single-worktree", "--all"];

/// Before [`EVERY_REF`]: every ref but those in [`SERVER_PRIVATE_NAMESPACES`].
pub(crate) const EXCEPT_SERVER_PRIVATE: [&str; SERVER_PRIVATE_NAMESPACES.len()] = [
    "--exclude=refs/forks/*",
    "--exclude=refs/merge-queue/*",
    "--exclude=refs/imported-pulls/*",
    "--exclude=refs/plombir/*",
];

/// Whether `refname` lies in one of [`SERVER_PRIVATE_NAMESPACES`].
pub fn is_server_private(refname: &str) -> bool {
    SERVER_PRIVATE_NAMESPACES
        .iter()
        .any(|namespace| refname.starts_with(namespace))
}

/// Ref namespaces the server stores nothing in but gives a meaning of its own,
/// so a client may not create refs there either.
///
/// * `refs/pull/` — `refs/pull/<n>/head` is the ref name of a pull request's
///   pipelines: their concurrency group, and what closing or merging the pull
///   request cancels. A pushed `refs/pull/7/head` would run a `push` pipeline
///   under that name, in that group.
/// * `refs/replace/` — git substitutes the object a replace ref names for the
///   one it replaces on every read. A pushed one would change what the
///   server's own checks see: the signed-commit and LFS-lock checks would read
///   the replacement, not the commit the branch actually gets.
pub const SERVER_RESERVED_NAMESPACES: &[&str] = &["refs/pull/", "refs/replace/"];

/// Whether a client's push may not write `refname`: one of the server's own
/// namespaces, written or reserved.
pub fn is_server_owned(refname: &str) -> bool {
    is_server_private(refname)
        || SERVER_RESERVED_NAMESPACES
            .iter()
            .any(|namespace| refname.starts_with(namespace))
}

/// The refs a protocol advertisement shows a client: [`collect`] without the
/// server's private namespaces.
pub fn collect_for_clients(repo_path: &Path) -> Result<RefAdvertisement> {
    collect_for_clients_from(&open(repo_path)?, repo_path)
}

/// [`collect_for_clients`] for a caller that has more to read from `repo`, which
/// is the one at `repo_path`.
pub(crate) fn collect_for_clients_from(
    repo: &gix::Repository,
    repo_path: &Path,
) -> Result<RefAdvertisement> {
    let mut advertisement = collect_from(repo, repo_path)?;
    advertisement
        .refs
        .retain(|(_, refname)| !is_server_private(refname));
    Ok(advertisement)
}

/// Whether a client may read commit `commit` (a full hex id) by its id: it is
/// the tip of a ref [`collect_for_clients`] shows, or reachable from one.
///
/// The same rule `protocol::want_check` holds a fetch to, for every other door
/// that takes an object id from a client — the Content API's `ref`, a commit's
/// diff or signature, a comparison, an archive (card_7443e2b0ba2c). The object
/// database holds more than the refs show: a fork pull request's head is
/// fetched into the base repository to diff or merge it, under a scratch
/// `refs/forks/` ref that is gone afterwards, and the merge queue's and the
/// importer's commits sit under their own private namespaces. Reading those by
/// id is reading another repository's code with this one's permission.
pub fn commit_visible_to_clients(repo_path: &Path, commit: &str) -> Result<bool> {
    let advertisement = collect_for_clients(repo_path)?;
    if advertisement.head_oid.as_deref() == Some(commit)
        || advertisement.refs.iter().any(|(oid, _)| oid == commit)
    {
        return Ok(true);
    }
    reachable_from_advertised_refs(repo_path, commit)
}

/// Whether `commit` is reachable from a ref [`collect_for_clients`] shows:
/// `rev-list` names nothing reachable from it once everything reachable from
/// those refs is taken away.
fn reachable_from_advertised_refs(repo_path: &Path, commit: &str) -> Result<bool> {
    let mut args = vec!["rev-list", "-n1", commit, "--not"];
    args.extend(EXCEPT_SERVER_PRIVATE);
    args.extend(EVERY_REF);
    let output = crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run_with_env(&args, Some(repo_path), &[crate::kept_refs::SKIP_GONE_REFS])?;
    output.ensure_success()?;
    Ok(output.stdout_str().trim().is_empty())
}

/// Read every ref required to build a repository advertisement.
///
/// An advertisement is a snapshot clients cache and act on. Returning a
/// partial snapshot is therefore worse than failing the operation: a corrupt
/// ref must not look like a branch or tag was deleted. The only empty state
/// accepted here is the explicit `gix::head::Kind::Unborn` state represented by
/// `Head::try_into_peeled_id()` as `Ok(None)`.
pub fn collect(repo_path: &Path) -> Result<RefAdvertisement> {
    collect_from(&open(repo_path)?, repo_path)
}

pub(crate) fn open(repo_path: &Path) -> Result<gix::Repository> {
    crate::repository::open(repo_path).with_context(|| {
        format!(
            "failed to open repository for ref advertisement: {}",
            repo_path.display()
        )
    })
}

fn collect_from(repo: &gix::Repository, repo_path: &Path) -> Result<RefAdvertisement> {
    let head = repo
        .head()
        .with_context(|| format!("failed to read HEAD in {}", repo_path.display()))?;
    let head_target = head.referent_name().map(|name| name.as_bstr().to_string());
    let head_oid = head
        .try_into_peeled_id()
        .with_context(|| format!("failed to resolve HEAD in {}", repo_path.display()))?
        .map(|id| id.to_string());

    let references = repo
        .references()
        .with_context(|| format!("failed to open references in {}", repo_path.display()))?;
    let all_refs = references
        .all()
        .with_context(|| format!("failed to list references in {}", repo_path.display()))?;
    let mut refs = Vec::new();

    for reference in all_refs {
        let mut reference = reference
            .map_err(anyhow::Error::from)
            .with_context(|| format!("failed to read a reference in {}", repo_path.display()))?;
        let refname = reference.name().as_bstr().to_string();

        // HEAD is read above so its unborn state and symbolic target remain
        // explicit. `references().all()` normally enumerates only `refs/`, but
        // keep the invariant if a backend ever includes pseudo-refs too.
        if refname == "HEAD" {
            continue;
        }

        let oid = match reference.try_id().map(|id| id.to_string()) {
            Some(oid) => oid,
            None => reference
                .peel_to_id()
                .with_context(|| {
                    format!(
                        "failed to resolve symbolic reference `{refname}` in {}",
                        repo_path.display()
                    )
                })?
                .to_string(),
        };
        refs.push((oid, refname));
    }

    Ok(RefAdvertisement {
        refs,
        head_oid,
        head_target,
    })
}

#[cfg(test)]
mod tests {
    use super::{collect, collect_for_clients, collect_for_clients_async, run_blocking_ref_read};

    #[tokio::test(flavor = "current_thread")]
    async fn a_delayed_ref_collection_leaves_the_async_worker_free() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            release_tx.send(()).expect("release ref read");
        });
        let read = tokio::spawn(async move {
            run_blocking_ref_read(move || {
                entered_tx.send(()).expect("signal ref read");
                release_rx.recv().expect("wait for delayed ref read");
                collect_for_clients(&repo_path)
            })
            .await
        });
        entered_rx.await.expect("blocking ref read starts");
        tokio::time::timeout(std::time::Duration::from_millis(500), async {
            tokio::spawn(async {}).await.expect("cheap task joins");
        })
        .await
        .expect("delayed ref collection held the only async worker");
        assert_eq!(read.await.unwrap().unwrap().refs.len(), 2);
        release.join().expect("release thread joins");
    }

    #[tokio::test]
    async fn async_client_advertisement_keeps_the_sync_visibility_contract() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());
        assert_eq!(
            collect_for_clients_async(&repo_path).await.unwrap(),
            collect_for_clients(&repo_path).unwrap()
        );
    }

    #[test]
    fn clients_are_not_shown_the_server_private_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());
        // A name that merely starts like a private namespace is an ordinary ref.
        let main = repo_path.join("refs/heads/main");
        std::fs::create_dir_all(repo_path.join("refs/forksmith")).unwrap();
        std::fs::copy(&main, repo_path.join("refs/forksmith/kept")).unwrap();

        let names = |refs: Vec<(String, String)>| {
            let mut names: Vec<String> = refs.into_iter().map(|(_, name)| name).collect();
            names.sort();
            names
        };
        assert_eq!(
            names(collect_for_clients(&repo_path).unwrap().refs),
            ["refs/forksmith/kept", "refs/heads/main", "refs/tags/v1"]
        );
        assert_eq!(
            collect(&repo_path).unwrap().refs.len(),
            7,
            "the server's own view keeps every ref"
        );
    }

    #[test]
    fn every_private_namespace_is_left_out_of_a_walk_too() {
        let spelled = super::SERVER_PRIVATE_NAMESPACES
            .iter()
            .map(|namespace| format!("--exclude={namespace}*"))
            .collect::<Vec<_>>();
        assert_eq!(super::EXCEPT_SERVER_PRIVATE.to_vec(), spelled);
    }

    #[test]
    fn unborn_repository_is_the_only_successful_empty_head() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("unborn.git");
        gix::init_bare(&repo_path).unwrap();

        let advertisement = collect(&repo_path).unwrap();

        assert!(advertisement.refs.is_empty());
        assert!(advertisement.head_oid.is_none());
        assert!(advertisement.head_target.is_some());
    }

    #[test]
    fn malformed_head_is_not_reported_as_unborn() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("broken-head.git");
        gix::init_bare(&repo_path).unwrap();
        std::fs::write(repo_path.join("HEAD"), "not a ref at all\n").unwrap();

        let error = collect(&repo_path).unwrap_err();

        assert!(format!("{error:#}").contains("failed to read HEAD"));
    }

    #[test]
    fn malformed_ref_cannot_disappear_from_a_partial_advertisement() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("broken-ref.git");
        gix::init_bare(&repo_path).unwrap();
        std::fs::create_dir_all(repo_path.join("refs/heads")).unwrap();
        std::fs::write(repo_path.join("refs/heads/broken"), "not-an-object-id\n").unwrap();

        let error = collect(&repo_path).unwrap_err();

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("failed to read a reference"),
            "{rendered}"
        );
        assert!(rendered.contains("broken"), "{rendered}");
    }
}
