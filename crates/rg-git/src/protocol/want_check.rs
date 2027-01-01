//! What a fetch may ask for by id (card_ad83ad72d14a).
//!
//! A client asks for what an advertisement showed it. A want that is no
//! advertised tip is accepted only when it is a commit reachable from one: the
//! ref may have moved between the advertisement and the request, which is how
//! stateless HTTP behaves, and what git's own `upload-pack` accepts there.
//! Anything else is an object the client learnt some other way: the tip of a
//! server-private ref, or a commit a force push left behind. Packing it would
//! hand out exactly what [`collect_for_clients`] keeps out of the advertisement.
//!
//! A tag is as good as what it names, because that is packed with it: a tag of a
//! commit is held to the rule for that commit.
//!
//! A blob or tree is a partial clone fetching what its filter left out, and is
//! accepted unless only a server-private ref reaches it. Stock git (v2) serves
//! any object that exists; an object no ref reaches stays served here too, its
//! id cannot be learnt without its content.
//!
//! The client decides how many wants there are, so nothing here is done by a
//! process for each: git walks the history once for all commits, and once for
//! everything else. A check that takes too long is refused, and one whose client
//! has gone is stopped, the git it runs with it.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::pack_stream::drain_bounded;
use super::receive_pack::InterruptOnDrop;
use super::ClientRefusal;
use crate::ref_advertisement::{collect_for_clients, EVERY_REF, EXCEPT_SERVER_PRIVATE};

/// How long the wants of one request may take to check. A hundred thousand take
/// about a second in a repository of a million objects; this is for a disk that
/// does not keep up.
const MAX_CHECK_TIME: Duration = Duration::from_secs(60);

/// Refuse the request unless every one of `wants` may be asked for.
pub(super) async fn check_wants(repo_path: &Path, wants: &[String]) -> Result<()> {
    check_wants_within(repo_path, wants, MAX_CHECK_TIME).await
}

async fn check_wants_within(repo_path: &Path, wants: &[String], limit: Duration) -> Result<()> {
    let hidden = tokio::time::timeout(limit, hidden_want(repo_path, wants)).await;
    let Ok(hidden) = hidden else {
        tracing::warn!(
            repo = %repo_path.display(),
            wants = wants.len(),
            "checking the wants of a fetch took too long"
        );
        return Err(ClientRefusal::new(
            "checking the requested objects takes too long; fetch branches and tags by name, \
             or ask for fewer objects at once",
        )
        .into());
    };
    match hidden? {
        None => Ok(()),
        Some(want) => Err(ClientRefusal::new(format!("upload-pack: not our ref {want}")).into()),
    }
}

/// Objects by id, each with the want that leads to it.
type Asked = HashMap<String, String>;

/// What the wants that no advertisement shows lead to.
enum LookedUp {
    /// A want that names nothing here.
    Unknown(String),
    Known {
        commits: Asked,
        /// Blobs, trees, and the tags on the way to anything.
        others: Asked,
    },
}

/// One of `wants` a fetch may not ask for, or `None` when every one is fine.
async fn hidden_want(repo_path: &Path, wants: &[String]) -> Result<Option<String>> {
    let looked_up = {
        let (repo_path, wants) = (repo_path.to_path_buf(), wants.to_vec());
        let cancelled = Arc::new(AtomicBool::new(false));
        let _stop = InterruptOnDrop(cancelled.clone());
        tokio::task::spawn_blocking(move || look_up(&repo_path, &wants, &cancelled))
            .await
            .context("upload-pack want check did not complete")??
    };
    let (commits, others) = match looked_up {
        LookedUp::Unknown(want) => return Ok(Some(want)),
        LookedUp::Known { commits, others } => (commits, others),
    };

    // A blob or tree is what a partial clone asks for when it needs content its
    // filter left out: by id, never through an advertisement. Refusing every one
    // of them broke `--filter=blob:none` at its first checkout. What stays refused
    // is content only the server-private refs reach. That is everything [`EVERY_REF`]
    // reaches, less what the advertised refs do: as much as the private refs have
    // diverged from the public history, however large the repository is.
    if !others.is_empty() {
        let mut private = vec!["--objects", "--no-object-names"];
        private.extend(EVERY_REF);
        if let Some(want) = first_beyond_public(repo_path, &private, "", &others).await? {
            return Ok(Some(want));
        }
    }
    // Of the commits themselves, those are listed that no advertised ref reaches.
    if !commits.is_empty() {
        let revisions: String = commits.keys().flat_map(|id| [id, "\n"]).collect();
        return first_beyond_public(repo_path, &["--stdin"], &revisions, &commits).await;
    }
    Ok(None)
}

/// Find out what `wants` name. Blocking; ends with an error once `cancelled` is
/// set.
fn look_up(repo_path: &Path, wants: &[String], cancelled: &AtomicBool) -> Result<LookedUp> {
    let advertisement = collect_for_clients(repo_path)?;
    let advertised: HashSet<&str> = advertisement
        .refs
        .iter()
        .map(|(oid, _)| oid.as_str())
        .chain(advertisement.head_oid.as_deref())
        .collect();
    let mut commits = Asked::new();
    let mut others = Asked::new();
    let mut seen = HashSet::new();
    let candidates: Vec<&String> = wants
        .iter()
        .filter(|want| !advertised.contains(want.as_str()) && seen.insert(want.as_str()))
        .collect();
    if candidates.is_empty() {
        return Ok(LookedUp::Known { commits, others });
    }

    let repo = crate::repository::open(repo_path).with_context(|| {
        format!(
            "failed to open repository to check fetch wants: {}",
            repo_path.display()
        )
    })?;
    for want in candidates {
        let mut id = gix::ObjectId::from_hex(want.as_bytes())
            .with_context(|| format!("fetch want {want} is not an object id"))?;
        loop {
            anyhow::ensure!(
                !cancelled.load(Ordering::Relaxed),
                "the request ended while its wants were checked"
            );
            // An object store that cannot answer is a failure of the check, not a
            // want that names nothing.
            let header = repo
                .try_find_header(id)
                .with_context(|| format!("failed to look up fetch want {want}"))?;
            let Some(header) = header else {
                return Ok(LookedUp::Unknown(want.clone()));
            };
            let kind = header.kind();
            let asked = match kind {
                gix::object::Kind::Commit => &mut commits,
                _ => &mut others,
            };
            // What two wants lead to is followed once.
            let is_new = asked.insert(id.to_string(), want.clone()).is_none();
            if kind != gix::object::Kind::Tag || !is_new {
                break;
            }
            id = target_of_tag(&repo, id)
                .with_context(|| format!("failed to follow fetch want {want}"))?;
        }
    }
    Ok(LookedUp::Known { commits, others })
}

/// What the tag object `id` names.
fn target_of_tag(repo: &gix::Repository, id: gix::ObjectId) -> Result<gix::ObjectId> {
    let tag = repo.find_object(id)?.try_into_tag()?;
    Ok(tag.target_id()?.detach())
}

/// List what `included` and `revisions` reach and no advertised ref does, and
/// answer with the want behind the first object of it that was `asked` for.
async fn first_beyond_public(
    repo_path: &Path,
    included: &[&str],
    revisions: &str,
    asked: &Asked,
) -> Result<Option<String>> {
    let mut args = vec!["rev-list"];
    args.extend(included);
    args.push("--not");
    args.extend(EXCEPT_SERVER_PRIVATE);
    args.extend(EVERY_REF);
    // Killed when it is dropped, here and by whoever gives up on the answer.
    let mut git = crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .spawn_async(&args, Some(repo_path))
        .await
        .context("failed to spawn git rev-list")?;
    let mut stdin = git.stdin.take().context("no stdin to rev-list")?;
    let stdout = git.stdout.take().context("no stdout from rev-list")?;
    let complaint = tokio::spawn(drain_bounded(git.stderr.take()));

    // It lists nothing before it has read everything. If it gives up earlier, it
    // says why itself.
    if let Err(error) = stdin.write_all(revisions.as_bytes()).await {
        tracing::debug!(%error, "git rev-list did not read all revisions");
    }
    drop(stdin);
    let mut listed = BufReader::new(stdout).lines();
    while let Some(line) = listed
        .next_line()
        .await
        .context("failed to read the answer of git rev-list")?
    {
        if let Some(want) = asked.get(line.trim()) {
            return Ok(Some(want.clone()));
        }
    }
    let status = git.wait().await.context("git rev-list wait failed")?;
    if !status.success() {
        let complaint = complaint.await.unwrap_or_default();
        anyhow::bail!(
            "git rev-list could not check the wants of a fetch ({status}): {}",
            String::from_utf8_lossy(&complaint).trim()
        );
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answer cannot be there first, however short the limit is: the only
    /// thread the check could look the wants up on is taken until it has refused.
    #[test]
    fn a_check_that_takes_too_long_is_a_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());
        let wants = ["a".repeat(40)];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, released) = std::sync::mpsc::channel::<()>();
        // Ends when `release` is dropped, by a panic too.
        runtime.spawn_blocking(move || released.recv());
        let refused = runtime
            .block_on(check_wants_within(&repo_path, &wants, Duration::ZERO))
            .unwrap_err();
        drop(release);
        let refusal = super::super::client_refusal(&refused).unwrap();
        assert!(
            refusal.reason().contains("takes too long"),
            "{}",
            refusal.reason()
        );
    }

    #[test]
    fn a_check_nobody_waits_for_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());
        let wants = ["a".repeat(40)];
        let running = AtomicBool::new(false);
        assert!(matches!(
            look_up(&repo_path, &wants, &running),
            Ok(LookedUp::Unknown(_))
        ));
        assert!(look_up(&repo_path, &wants, &AtomicBool::new(true)).is_err());
    }

    #[tokio::test]
    async fn a_want_is_checked_while_a_job_of_ci_starts() {
        wants_are_checked_beside(|bare, dir, _| {
            crate::test_support::starting_working_tree(bare, dir);
        })
        .await;
    }

    #[tokio::test]
    async fn a_want_is_checked_while_a_job_of_ci_runs() {
        wants_are_checked_beside(|bare, dir, queued| {
            crate::test_support::working_tree(bare, dir, "running", queued);
        })
        .await;
    }

    /// The working tree that `start` makes for a job, of the commit of a merge group or
    /// of `main`, changes nothing about the answers.
    async fn wants_are_checked_beside(start: impl FnOnce(&Path, &Path, &str)) {
        use crate::ref_advertisement::commit_visible_to_clients;

        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("repo.git");
        let git = |args: &[&str]| {
            let gateway = crate::cli_gateway::global_gateway().as_ref().unwrap();
            let output = gateway.run(args, bare.exists().then_some(&*bare)).unwrap();
            output.ensure_success().unwrap();
            output.stdout_str().trim().to_string()
        };
        git(&["init", "-q", "--bare", bare.to_str().unwrap()]);
        let content = dir.path().join("content");
        let commit = |text: &str, parents: &[&str]| {
            std::fs::write(&content, text).unwrap();
            let blob = git(&["hash-object", "-w", content.to_str().unwrap()]);
            git(&["read-tree", "--empty"]);
            let entry = format!("100644,{blob},file");
            git(&["update-index", "--add", "--cacheinfo", &entry]);
            let tree = git(&["write-tree"]);
            let mut args = vec!["-c", "user.name=test", "-c", "user.email=test@example.com"];
            args.extend(["commit-tree", &tree, "-m", text]);
            args.extend(parents.iter().flat_map(|parent| ["-p", *parent]));
            (git(&args), tree, blob)
        };
        let first = commit("first", &[]);
        let main = commit("second", &[&first.0]);
        let queued = commit("queued", &[&main.0]);
        git(&["update-ref", "refs/heads/main", &main.0]);
        git(&["update-ref", "refs/merge-queue/1", &queued.0]);

        let check = async |when: &str| {
            for want in [&first.0, &first.1, &first.2] {
                let checked = check_wants(&bare, std::slice::from_ref(want)).await;
                assert!(checked.is_ok(), "{when}: {checked:?}");
            }
            for want in [&queued.0, &queued.1, &queued.2] {
                let refused = check_wants(&bare, std::slice::from_ref(want))
                    .await
                    .unwrap_err();
                let refusal = super::super::client_refusal(&refused)
                    .unwrap_or_else(|| panic!("{when}: {refused:#}"));
                assert!(refusal.reason().contains("not our ref"), "{when}");
            }
            let visible = |commit: &str| commit_visible_to_clients(&bare, commit).unwrap();
            assert!(visible(&first.0), "{when}");
            assert!(!visible(&queued.0), "{when}");
        };
        check("without a job").await;
        start(&bare, dir.path(), &queued.0);
        check("beside a job").await;
    }

    /// A git that fails has not found every want in order.
    #[tokio::test]
    async fn a_walk_that_fails_is_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());
        let absent = "a".repeat(40);
        let asked = Asked::from([(absent.clone(), absent.clone())]);
        let answer = first_beyond_public(&repo_path, &["--stdin"], &absent, &asked).await;
        assert!(answer.is_err());
    }
}
