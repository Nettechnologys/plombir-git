//! Git LFS pointer files — what a commit holds in place of a large file.
//!
//! A tracked file is committed as a few lines of text naming the object by
//! hash; the bytes live in the LFS store, outside Git. Anything that moves
//! history between repositories therefore moves the pointers and nothing they
//! point at, and has to ask this module which objects the moved history needs.
//!
//! The format is git-lfs's own (`docs/spec.md` in the git-lfs repository):
//!
//! ```text
//! version https://git-lfs.github.com/spec/v1
//! oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393
//! size 12345
//! ```

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use gix::bstr::ByteSlice;

/// git-lfs reads a blob as a candidate pointer only below this size, so a
/// larger blob is file content even when it starts with a `version` line.
pub const POINTER_SIZE_LIMIT: u64 = 1024;

/// Which files [`parse`] takes for pointers, as a number. Whoever remembers that
/// a history was read for its objects remembers this with it, and reads that
/// history once more when the number has grown (card_9cf91536748a).
///
/// Raise it whenever [`parse`] begins to accept a file it refused before. The
/// first reading, which refused an empty line among other things, had no number.
pub(crate) const READING: u32 = 2;

/// The `version` values git-lfs accepts. The second and the third are the
/// pre-release and the alpha name of the same format, still recognised by every
/// client.
const POINTER_VERSIONS: &[&str] = &[
    "https://git-lfs.github.com/spec/v1",
    "https://hawser.github.com/spec/v1",
    "http://git-media.io/v/2",
];

/// The keys of a pointer in the one order git-lfs reads them in.
const POINTER_KEYS: [&str; 3] = ["version", "oid", "size"];

/// What git-lfs looks for before it reads a file as a pointer at all.
const POINTER_MARKS: [&[u8]; 3] = [b"git-lfs", b"hawser", b"git-media"];

/// Past this size a file is not opened to see whether it starts like a pointer
/// ([`oids_needed_by_refs`]). Git blobs are read whole, so without a bound one
/// video committed without LFS would be held in memory to look at 1 KiB of it.
const LOOKALIKE_SIZE_LIMIT: u64 = 1024 * 1024;

/// One parsed pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LfsPointer {
    /// The object's SHA-256, lowercase hex — the oid the batch API speaks.
    pub oid: String,
    pub size: u64,
}

/// Parse `data` as a pointer file, or `None` when it is ordinary content.
///
/// The answer is git-lfs's own (`lfs/pointer.go`), because the client is who
/// asks for the object: white space around the file and empty lines mean
/// nothing, the three keys come in order and once, extension lines may stand
/// anywhere before the last of them, and anything else is content.
///
/// The one reader of pointers in the server. What must not be lost to a file
/// that is only nearly a pointer asks [`oids_needed_by_refs`] instead.
pub fn parse(data: &[u8]) -> Option<LfsPointer> {
    if data.len() as u64 >= POINTER_SIZE_LIMIT {
        return None;
    }
    // Read as bytes, not as text: an extension's name need not be UTF-8, and
    // two names that differ only in such bytes are two extensions.
    let mut values = Vec::with_capacity(POINTER_KEYS.len());
    let mut extensions = BTreeMap::new();
    for line in data.trim_with(char::is_whitespace).lines() {
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once_str(" ")?;
        let expected = POINTER_KEYS.get(values.len())?;
        if key == expected.as_bytes() {
            values.push(value);
        } else {
            // A repeated key replaces the line before it, whatever that held.
            extensions.insert(key, (extension_priority(key)?, value));
        }
    }
    let [version, oid, size] = values[..] else {
        return None;
    };
    if !POINTER_VERSIONS
        .iter()
        .any(|known| known.as_bytes() == version)
    {
        return None;
    }

    let mut priorities = BTreeSet::new();
    for (priority, value) in extensions.into_values() {
        sha256_oid(value)?;
        if !priorities.insert(priority) {
            return None;
        }
    }
    let size = std::str::from_utf8(size).ok()?.parse::<i64>().ok()?;
    Some(LfsPointer {
        oid: sha256_oid(oid)?.to_string(),
        size: u64::try_from(size).ok()?,
    })
}

/// The priority in an extension's key (`ext-0-name`), if the key is one.
fn extension_priority(key: &[u8]) -> Option<u8> {
    match key.strip_prefix(b"ext-")? {
        [priority, b'-', name, ..]
            if priority.is_ascii_digit() && (name.is_ascii_alphanumeric() || *name == b'_') =>
        {
            Some(*priority)
        }
        _ => None,
    }
}

fn sha256_oid(value: &[u8]) -> Option<&str> {
    let oid = value.strip_prefix(b"sha256:")?;
    std::str::from_utf8(oid)
        .ok()
        .filter(|oid| crate::lfs::service::is_valid_oid(oid))
}

/// Every oid that the start of `data` spells out in a file that mentions
/// git-lfs — the one [`parse`] would return and any it would not.
///
/// Only the first [`POINTER_SIZE_LIMIT`] bytes count, because no part of
/// git-lfs decides by more. That is not the same as reading only files below
/// that size: `git lfs ls-files`, `push` and `pull` stop there, but the filter a
/// checkout runs reads the first 1024 bytes of a file of any size, and fills in
/// a pointer followed by enough white space.
fn oids_mentioned(data: &[u8]) -> Vec<String> {
    const OID_PREFIX: &[u8] = b"sha256:";
    const OID_LEN: usize = 64;

    let head = &data[..data.len().min(POINTER_SIZE_LIMIT as usize)];
    let mentions = |mark: &[u8]| head.windows(mark.len()).any(|window| window == mark);
    if !POINTER_MARKS.into_iter().any(mentions) {
        return Vec::new();
    }
    head.windows(OID_PREFIX.len() + OID_LEN)
        .filter_map(|window| window.strip_prefix(OID_PREFIX))
        .filter(|oid| oid.iter().all(u8::is_ascii_hexdigit))
        .map(|oid| String::from_utf8_lossy(oid).to_ascii_lowercase())
        .collect()
}

/// Every oid a file committed with `content` would name, read as
/// [`oids_needed_by_refs`] will read it.
///
/// `.gitattributes` may have git store the file with other line endings than
/// it was written with. That moves what the first [`POINTER_SIZE_LIMIT`] bytes
/// hold, so both readings count.
pub(crate) fn oids_named_by_written_file(content: &str) -> BTreeSet<String> {
    let mut named: BTreeSet<String> = oids_mentioned(content.as_bytes()).into_iter().collect();
    if content.contains("\r\n") {
        named.extend(oids_mentioned(content.replace("\r\n", "\n").as_bytes()));
    }
    named
}

/// Every LFS object that the history reachable from `head` and not from
/// `exclude` points at, sorted and without repeats.
///
/// That history is what a merge of `head` into `exclude` brings in, whichever
/// way it is merged: a squash or a rebase writes new commits and trees, but
/// the file contents are the same blobs. Only blobs small enough to be a
/// pointer are read, and git lists them, so a pull request of large binary
/// files costs no more than one of small text files.
pub fn objects_introduced(repo_path: &Path, head: &str, exclude: &str) -> Result<Vec<String>> {
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let size_filter = format!("--filter=blob:limit={POINTER_SIZE_LIMIT}");
    let output = rg_git::invocation::local(gateway).run(
        &[
            "rev-list",
            "--objects",
            "--no-object-names",
            "--filter=object:type=blob",
            &size_filter,
            // The filters apply to what the walk finds, not to the tips it
            // was given; without this the `head` commit is listed as well.
            "--filter-provided-objects",
            head,
            "--not",
            exclude,
        ],
        Some(repo_path),
    )?;
    output
        .ensure_success()
        .context("failed to list the blobs a merge would bring in")?;

    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let mut oids = BTreeSet::new();
    for line in output.stdout_str().lines() {
        let id = gix::ObjectId::from_hex(line.trim().as_bytes())
            .with_context(|| format!("git rev-list printed `{line}` as an object id"))?;
        let object = repo
            .find_object(id)
            .with_context(|| format!("failed to read blob {id}"))?;
        if object.kind != gix::object::Kind::Blob {
            continue;
        }
        if let Some(pointer) = parse(&object.data) {
            oids.insert(pointer.oid);
        }
    }
    Ok(oids.into_iter().collect())
}

/// A pointer found in a repository, with one path its blob is committed
/// under — what a person needs to recognise the file when its object is
/// missing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerInHistory {
    pub pointer: LfsPointer,
    /// Empty when no commit reachable from a ref holds the blob.
    pub path: String,
}

/// Every LFS object a repository that arrived whole — a fresh import clone —
/// points at, one entry per oid, sorted by oid.
///
/// Read from the object store rather than from a `git rev-list --objects`
/// listing. That listing names every small blob of the whole history, and the
/// git gateway caps what it captures at 16 MiB: a large upstream would fail
/// the import after its clone had succeeded. Here only the blob headers are
/// read, only blobs small enough to be a pointer are opened, and memory grows
/// with the number of pointers, not with the size of the history. A fresh
/// clone holds exactly what its refs reach, so the store *is* the history; a
/// repository with unreachable objects would list pointers no ref names,
/// which costs a fetch, never a missed object.
///
/// Paths come from a walk of the trees of every ref's history, newest first,
/// that stops as soon as every pointer blob has one. An oid behind several
/// blobs keeps the first path in path order.
pub fn objects_in_history(repo_path: &Path) -> Result<Vec<PointerInHistory>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;

    let mut pointers: BTreeMap<gix::ObjectId, LfsPointer> = BTreeMap::new();
    let objects = repo
        .objects
        .iter()
        .with_context(|| format!("failed to list the objects of {repo_path:?}"))?;
    for id in objects {
        let id = id.with_context(|| format!("failed to list the objects of {repo_path:?}"))?;
        // The listing may repeat an object that is in two packs.
        if pointers.contains_key(&id) {
            continue;
        }
        let header = repo
            .find_header(id)
            .with_context(|| format!("failed to read the header of object {id}"))?;
        if header.kind() != gix::object::Kind::Blob || header.size() >= POINTER_SIZE_LIMIT {
            continue;
        }
        let blob = repo
            .find_object(id)
            .with_context(|| format!("failed to read blob {id}"))?;
        if let Some(pointer) = parse(&blob.data) {
            pointers.insert(id, pointer);
        }
    }
    if pointers.is_empty() {
        return Ok(Vec::new());
    }

    let mut paths = blob_paths(&repo, repo_path, &pointers)?;
    let mut found: BTreeMap<String, PointerInHistory> = BTreeMap::new();
    for (blob, pointer) in pointers {
        let path = paths.remove(&blob).unwrap_or_default();
        match found.entry(pointer.oid.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(PointerInHistory { pointer, path });
            }
            Entry::Occupied(mut entry) => {
                let kept = &mut entry.get_mut().path;
                if kept.is_empty() || (!path.is_empty() && path < *kept) {
                    *kept = path;
                }
            }
        }
    }
    Ok(found.into_values().collect())
}

/// One path for each of `wanted`, from the trees of every ref's history.
///
/// Each tree is read once however many commits share it, and the walk ends
/// when every blob has a path — for the usual repository, whose pointers are
/// all in its branch tips, after the first few commits.
fn blob_paths(
    repo: &gix::Repository,
    repo_path: &Path,
    wanted: &BTreeMap<gix::ObjectId, LfsPointer>,
) -> Result<HashMap<gix::ObjectId, String>> {
    let tips = ref_commit_tips(repo, repo_path)?;

    let mut paths = HashMap::new();
    let mut visited = HashSet::new();
    let walk = repo
        .rev_walk(tips)
        .all()
        .with_context(|| format!("failed to walk the history of {repo_path:?}"))?;
    for commit in walk {
        let commit =
            commit.with_context(|| format!("failed to walk the history of {repo_path:?}"))?;
        let tree = repo
            .find_commit(commit.id)
            .with_context(|| format!("failed to read commit {}", commit.id))?
            .tree_id()
            .with_context(|| format!("failed to read the tree of commit {}", commit.id))?
            .detach();
        collect_blob_paths(repo, tree, wanted, &mut paths, &mut visited)?;
        if paths.len() == wanted.len() {
            break;
        }
    }
    Ok(paths)
}

/// The commits the refs of a repository point at, each once, sorted.
///
/// A tag of a tree or a blob names no history and is left out.
fn ref_commit_tips(repo: &gix::Repository, repo_path: &Path) -> Result<Vec<gix::ObjectId>> {
    commit_tips_of(repo, repo_path, |_| true)
}

/// [`ref_commit_tips`] for the refs whose full name `wanted` accepts.
fn commit_tips_of(
    repo: &gix::Repository,
    repo_path: &Path,
    wanted: impl Fn(&str) -> bool,
) -> Result<Vec<gix::ObjectId>> {
    Ok(ref_targets(repo, repo_path, wanted)?
        .into_iter()
        .filter(|(_, kind)| *kind == gix::object::Kind::Commit)
        .map(|(id, _)| id)
        .collect())
}

/// What the refs whose full name `wanted` accepts point at, annotated tags
/// followed to the end: commits, and the trees and blobs a tag may name
/// directly.
fn ref_targets(
    repo: &gix::Repository,
    repo_path: &Path,
    wanted: impl Fn(&str) -> bool,
) -> Result<BTreeMap<gix::ObjectId, gix::object::Kind>> {
    let mut targets = BTreeMap::new();
    let references = repo
        .references()
        .with_context(|| format!("failed to open references in {repo_path:?}"))?;
    for reference in references
        .all()
        .with_context(|| format!("failed to list references in {repo_path:?}"))?
    {
        let mut reference = reference
            .map_err(anyhow::Error::from)
            .with_context(|| format!("failed to read a reference in {repo_path:?}"))?;
        if !wanted(&reference.name().as_bstr().to_string()) {
            continue;
        }
        let id = reference
            .peel_to_id()
            .with_context(|| format!("failed to resolve `{}`", reference.name().as_bstr()))?
            .detach();
        let kind = repo
            .find_header(id)
            .with_context(|| format!("failed to read the header of object {id}"))?
            .kind();
        targets.insert(id, kind);
    }
    Ok(targets)
}

/// The commits a repository's refs point at, as hex, sorted — what a later
/// [`pointers_added_since`] is told it has already seen.
pub fn commit_tips(repo_path: &Path) -> Result<Vec<String>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    Ok(ref_commit_tips(&repo, repo_path)?
        .into_iter()
        .map(|id| id.to_string())
        .collect())
}

/// The commits `refs/heads/*` and `refs/tags/*` point at, as hex, sorted —
/// the history a push mirror sends, without the server's own refs.
pub fn branch_and_tag_tips(repo_path: &Path) -> Result<Vec<String>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    Ok(commit_tips_of(&repo, repo_path, |name| {
        name.starts_with("refs/heads/") || name.starts_with("refs/tags/")
    })?
    .into_iter()
    .map(|id| id.to_string())
    .collect())
}

/// Every LFS object that the commits reachable from the refs of `repo_path`,
/// and from none of `known`, add — one entry per oid, sorted by oid.
///
/// What a repository that is refreshed rather than cloned needs: the history
/// behind `known` was read on an earlier pass, so only what came after it is
/// read now, and a pass that brought ten commits costs ten tree diffs however
/// long the history behind them is. Each new commit is compared with its first
/// parent; the blobs a merge takes from another parent are listed again, which
/// costs a lookup of an object that is already there and never misses one.
///
/// `None` when `known` names a commit the store no longer has — a force-push
/// upstream and a `gc` since — and the walk cannot be bounded by it. The caller
/// then reads the whole store with [`objects_in_history`], which never misses
/// an object.
pub fn pointers_added_since(
    repo_path: &Path,
    known: &[String],
) -> Result<Option<Vec<PointerInHistory>>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let mut hidden = Vec::with_capacity(known.len());
    for tip in known {
        let Ok(id) = gix::ObjectId::from_hex(tip.as_bytes()) else {
            return Ok(None);
        };
        match repo.try_find_header(id) {
            Ok(Some(header)) if header.kind() == gix::object::Kind::Commit => hidden.push(id),
            Ok(_) => return Ok(None),
            Err(error) => {
                return Err(anyhow::Error::from(error)
                    .context(format!("failed to read the header of object {id}")))
            }
        }
    }
    let tips = ref_commit_tips(&repo, repo_path)?;
    pointers_in_walk(&repo, repo_path, tips, hidden).map(Some)
}

/// Every LFS object that the history reachable from `tips`, and from none of
/// `known`, adds — one entry per oid, sorted by oid. An empty `known` reads
/// the whole history behind `tips`.
///
/// What a push mirror asks before it pushes: `tips` are the branches and tags
/// it sends, `known` what the remote's branches and tags already point at.
/// Unlike [`pointers_added_since`], a `known` commit this repository does not
/// have is skipped rather than fatal — it is the remote's history, which may
/// hold commits this one never had, and skipping it only widens the walk.
pub fn pointers_reachable(
    repo_path: &Path,
    tips: &[String],
    known: &[String],
) -> Result<Vec<PointerInHistory>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let commits = |names: &[String]| -> Result<Vec<gix::ObjectId>> {
        let mut commits = Vec::with_capacity(names.len());
        for name in names {
            let Ok(id) = gix::ObjectId::from_hex(name.as_bytes()) else {
                continue;
            };
            match repo.try_find_header(id) {
                Ok(Some(header)) if header.kind() == gix::object::Kind::Commit => commits.push(id),
                Ok(_) => {}
                Err(error) => {
                    return Err(anyhow::Error::from(error)
                        .context(format!("failed to read the header of object {id}")))
                }
            }
        }
        Ok(commits)
    };
    let tips = commits(tips)?;
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let hidden = commits(known)?;
    pointers_in_walk(&repo, repo_path, tips, hidden)
}

/// The pointers the commits reachable from `tips` and not from `hidden` add,
/// each commit compared with its first parent.
fn pointers_in_walk(
    repo: &gix::Repository,
    repo_path: &Path,
    tips: Vec<gix::ObjectId>,
    hidden: Vec<gix::ObjectId>,
) -> Result<Vec<PointerInHistory>> {
    let mut search = AddedPointers {
        repo,
        found: BTreeMap::new(),
        seen: HashSet::new(),
    };
    let walk = repo
        .rev_walk(tips)
        .with_hidden(hidden)
        .all()
        .with_context(|| format!("failed to walk the new history of {repo_path:?}"))?;
    let root_of = |commit: gix::ObjectId| -> Result<gix::ObjectId> {
        Ok(repo
            .find_commit(commit)
            .with_context(|| format!("failed to read commit {commit}"))?
            .tree_id()
            .with_context(|| format!("failed to read the tree of commit {commit}"))?
            .detach())
    };
    let mut newest_first = Vec::new();
    let mut first_parents = HashMap::new();
    for info in walk {
        let info = info.with_context(|| format!("failed to walk the history of {repo_path:?}"))?;
        newest_first.push(info.id);
        first_parents.insert(info.id, info.parent_ids.first().copied());
    }
    for commit in newest_first {
        // Every commit after its first parent, which [`AddedPointers`] relies on.
        let mut line = Vec::new();
        let mut next = Some(commit);
        while let Some(id) = next {
            let Some(parent) = first_parents.remove(&id) else {
                break;
            };
            line.push((parent, id));
            next = parent;
        }
        for (parent, id) in line.into_iter().rev() {
            search.tree(parent.map(root_of).transpose()?, root_of(id)?)?;
        }
    }
    Ok(search.found.into_values().collect())
}

/// The state of one [`pointers_in_walk`].
struct AddedPointers<'a> {
    repo: &'a gix::Repository,
    found: BTreeMap<String, PointerInHistory>,
    /// Trees and blobs already looked at. A few of them can be millions of paths
    /// (card_d1a85bde2528), so each is read once and not once for every path.
    ///
    /// What a tree has in common with the parent's is left out, and is not looked
    /// at when the tree turns up elsewhere either. That loses nothing only
    /// because the parent was read before, or is known already: read the other way
    /// round, a directory that goes back to what it was hides what it brought the
    /// first time.
    seen: HashSet<gix::ObjectId>,
}

impl AddedPointers<'_> {
    /// Read what the tree `new` of a commit has and `old`, its parent's, does not.
    fn tree(&mut self, old: Option<gix::ObjectId>, new: gix::ObjectId) -> Result<()> {
        let mut stack = vec![(old, new, String::new())];
        while let Some((old, new, prefix)) = stack.pop() {
            if old == Some(new) || !self.seen.insert(new) {
                continue;
            }
            let read = |id: gix::ObjectId| {
                self.repo
                    .find_tree(id)
                    .with_context(|| format!("failed to read tree {id}"))
            };
            let (old, new) = (old.map(read).transpose()?, read(new)?);
            // A link whose target reads like a pointer is no pointer, and the file
            // it becomes is one, though both are the same blob.
            let kind = |mode: gix::object::tree::EntryMode| (mode.is_tree(), mode.is_blob());
            let mut before = HashMap::new();
            for entry in old.iter().flat_map(|tree| tree.iter()) {
                let entry = entry.context("failed to read an entry of a parent's tree")?;
                let (name, id) = (entry.inner.filename, entry.inner.oid);
                before.insert(name, (kind(entry.mode()), id));
            }
            for entry in new.iter() {
                let entry =
                    entry.with_context(|| format!("failed to read an entry of tree {}", new.id))?;
                let old = before
                    .get(entry.filename())
                    .filter(|(old, _)| *old == kind(entry.mode()))
                    .map(|(_, id)| *id);
                if old == Some(entry.oid()) || self.seen.contains(entry.oid()) {
                    continue;
                }
                let id = entry.oid().to_owned();
                let path = || format!("{prefix}{}", String::from_utf8_lossy(entry.filename()));
                if entry.mode().is_tree() {
                    stack.push((old.map(ToOwned::to_owned), id, path() + "/"));
                } else if entry.mode().is_blob() {
                    self.blob(id, path)?;
                }
            }
        }
        Ok(())
    }

    fn blob(&mut self, id: gix::ObjectId, path: impl FnOnce() -> String) -> Result<()> {
        self.seen.insert(id);
        let header = self
            .repo
            .find_header(id)
            .with_context(|| format!("failed to read the header of object {id}"))?;
        if header.size() >= POINTER_SIZE_LIMIT {
            return Ok(());
        }
        let blob = self
            .repo
            .find_object(id)
            .with_context(|| format!("failed to read blob {id}"))?;
        let Some(pointer) = parse(&blob.data) else {
            return Ok(());
        };
        let path = path();
        match self.found.entry(pointer.oid.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(PointerInHistory { pointer, path });
            }
            Entry::Occupied(mut entry) => {
                let kept = &mut entry.get_mut().path;
                if path < *kept {
                    *kept = path;
                }
            }
        }
        Ok(())
    }
}

/// Which of `candidates` the refs of a repository may still need.
///
/// The answer a clean-up deletes by and a fork copies by, so it errs towards
/// keeping. An object is needed when a file of at most [`LOOKALIKE_SIZE_LIMIT`]
/// bytes, reachable from any ref, mentions it within its first
/// [`POINTER_SIZE_LIMIT`] bytes the way a pointer does ([`oids_mentioned`]): a
/// real pointer, one padded past the size git-lfs scans, one with its lines out
/// of order. A mention further in, or in a larger file, does not count: git-lfs
/// takes neither for a pointer. What cannot be read is an error, never an object
/// nobody needs.
///
/// Unlike [`objects_in_history`] this walks reachability rather than the
/// object store: after a force-push the commits that held a pointer stay in
/// the store until `git gc`, and an object only they name is exactly the one a
/// clean-up is allowed to drop.
///
/// Every tree of every commit is read once, so the cost grows with the size of
/// the history. The walk ends as soon as every candidate is found, and does not
/// start without one. Files too large to be a pointer are opened last, and only
/// when something is still missing by then.
pub fn oids_needed_by_refs(
    repo_path: &Path,
    candidates: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    oids_needed_by(repo_path, &Roots::of(repo_path)?, candidates)
}

/// What the refs of a repository led to at one moment, for a look at the history
/// behind them that says nothing of where they have moved since.
pub(crate) struct Roots(BTreeMap<gix::ObjectId, gix::object::Kind>);

impl Roots {
    pub(crate) fn of(repo_path: &Path) -> Result<Self> {
        let repo = rg_git::repository::open(repo_path)
            .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
        ref_targets(&repo, repo_path, |_| true).map(Self)
    }

    /// Whether the history behind these holds all that is behind `others`. That
    /// is only known of the very same commits.
    pub(crate) fn include(&self, others: &Self) -> bool {
        others.0.keys().all(|id| self.0.contains_key(id))
    }
}

/// [`oids_needed_by_refs`] for the refs as they were when `roots` were read.
pub(crate) fn oids_needed_by(
    repo_path: &Path,
    roots: &Roots,
    candidates: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let mut search = NeededOids {
        repo: &repo,
        candidates,
        needed: BTreeSet::new(),
        seen: HashSet::new(),
        large: Vec::new(),
    };

    let mut commits = Vec::new();
    for (&id, kind) in &roots.0 {
        match kind {
            gix::object::Kind::Commit => commits.push(id),
            gix::object::Kind::Tree => search.tree(id)?,
            gix::object::Kind::Blob => search.blob(id)?,
            gix::object::Kind::Tag => {
                anyhow::bail!("a ref of {repo_path:?} resolved to the tag object {id}")
            }
        }
    }
    if !commits.is_empty() {
        let walk = repo
            .rev_walk(commits)
            .all()
            .with_context(|| format!("failed to walk the history of {repo_path:?}"))?;
        for info in walk {
            if search.is_done() {
                break;
            }
            let info =
                info.with_context(|| format!("failed to walk the history of {repo_path:?}"))?;
            let root = repo
                .find_commit(info.id)
                .with_context(|| format!("failed to read commit {}", info.id))?
                .tree_id()
                .with_context(|| format!("failed to read the tree of commit {}", info.id))?
                .detach();
            search.tree(root)?;
        }
    }
    for id in std::mem::take(&mut search.large) {
        if search.is_done() {
            break;
        }
        search.read(id)?;
    }
    Ok(search.needed)
}

/// The state of one [`oids_needed_by`].
struct NeededOids<'a> {
    repo: &'a gix::Repository,
    candidates: &'a BTreeSet<String>,
    needed: BTreeSet<String>,
    /// Trees and blobs already looked at: commits share most of theirs.
    seen: HashSet<gix::ObjectId>,
    /// Blobs that only a checkout could take for a pointer, not read yet.
    large: Vec<gix::ObjectId>,
}

impl NeededOids<'_> {
    fn is_done(&self) -> bool {
        self.needed.len() == self.candidates.len()
    }

    fn tree(&mut self, root: gix::ObjectId) -> Result<()> {
        if !self.seen.insert(root) {
            return Ok(());
        }
        let mut stack = vec![root];
        while let Some(tree_id) = stack.pop() {
            let tree = self
                .repo
                .find_tree(tree_id)
                .with_context(|| format!("failed to read tree {tree_id}"))?;
            for entry in tree.iter() {
                let entry =
                    entry.with_context(|| format!("failed to read an entry of tree {tree_id}"))?;
                let id = entry.oid().to_owned();
                if entry.mode().is_tree() {
                    if self.seen.insert(id) {
                        stack.push(id);
                    }
                } else if !entry.mode().is_commit() {
                    // Everything but a submodule, whose commit is elsewhere.
                    self.blob(id)?;
                }
            }
        }
        Ok(())
    }

    fn blob(&mut self, id: gix::ObjectId) -> Result<()> {
        if !self.seen.insert(id) {
            return Ok(());
        }
        let size = self
            .repo
            .find_header(id)
            .with_context(|| format!("failed to read the header of object {id}"))?
            .size();
        if size < POINTER_SIZE_LIMIT {
            self.read(id)?;
        } else if size <= LOOKALIKE_SIZE_LIMIT {
            self.large.push(id);
        }
        Ok(())
    }

    fn read(&mut self, id: gix::ObjectId) -> Result<()> {
        let blob = self
            .repo
            .find_object(id)
            .with_context(|| format!("failed to read blob {id}"))?;
        self.needed.extend(
            oids_mentioned(&blob.data)
                .into_iter()
                .filter(|oid| self.candidates.contains(oid)),
        );
        Ok(())
    }
}

fn collect_blob_paths(
    repo: &gix::Repository,
    root: gix::ObjectId,
    wanted: &BTreeMap<gix::ObjectId, LfsPointer>,
    paths: &mut HashMap<gix::ObjectId, String>,
    visited: &mut HashSet<gix::ObjectId>,
) -> Result<()> {
    if !visited.insert(root) {
        return Ok(());
    }
    let mut stack = vec![(root, String::new())];
    while let Some((tree_id, prefix)) = stack.pop() {
        let tree = repo
            .find_tree(tree_id)
            .with_context(|| format!("failed to read tree {tree_id}"))?;
        for entry in tree.iter() {
            let entry =
                entry.with_context(|| format!("failed to read an entry of tree {tree_id}"))?;
            let name = String::from_utf8_lossy(entry.filename());
            let path = if prefix.is_empty() {
                name.into_owned()
            } else {
                format!("{prefix}/{name}")
            };
            let id = entry.oid().to_owned();
            if entry.mode().is_tree() {
                if visited.insert(id) {
                    stack.push((id, path));
                }
            } else if wanted.contains_key(&id) {
                paths.entry(id).or_insert(path);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";

    fn pointer_text(oid: &str, size: u64) -> String {
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
    }

    #[test]
    fn a_pointer_file_names_its_object() {
        assert_eq!(
            parse(pointer_text(OID, 12345).as_bytes()),
            Some(LfsPointer {
                oid: OID.to_string(),
                size: 12345,
            })
        );
    }

    #[test]
    fn the_pre_release_version_and_extension_lines_are_still_pointers() {
        let text = format!(
            "version https://hawser.github.com/spec/v1\next-0-foo sha256:{OID}\noid sha256:{OID}\nsize 7\n"
        );
        assert_eq!(parse(text.as_bytes()).map(|p| p.oid), Some(OID.to_string()));
    }

    #[test]
    fn ordinary_content_is_not_a_pointer() {
        for text in [
            String::new(),
            "hello\n".to_string(),
            // `version` has to come first.
            format!("oid sha256:{OID}\nversion https://git-lfs.github.com/spec/v1\nsize 1\n"),
            // An unknown format version.
            pointer_text(OID, 1).replace("spec/v1", "spec/v2"),
            // Not a SHA-256, or not one in the form the batch API speaks.
            pointer_text("abc", 1),
            pointer_text(&OID.to_uppercase(), 1),
            pointer_text(OID, 1).replace("sha256:", "sha1:"),
            // A pointer with a part missing.
            pointer_text(OID, 1).replace("size 1\n", ""),
            pointer_text(OID, 1).replace("size 1", "size many"),
        ] {
            assert_eq!(parse(text.as_bytes()), None, "{text:?} parsed as a pointer");
        }
    }

    /// Every shape here was committed and shown to git-lfs 3.4.1: `git lfs
    /// ls-files` and `git lfs pointer --check` gave the answer the list says.
    /// A server that disagrees shows a pointer where the client shows a file,
    /// or takes away an object the client is about to ask for.
    #[test]
    fn a_pointer_is_what_git_lfs_reads_as_one() {
        let canonical = pointer_text(OID, 5);
        let extension = format!("ext-0-a sha256:{}", "1".repeat(64));
        let mid = |line: &str| canonical.replace("\noid", &format!("\n{line}\noid"));

        for (shape, text) in [
            ("a blank line at the end", format!("{canonical}\n\n")),
            ("a blank line at the start", format!("\n{canonical}")),
            ("a blank line between the keys", mid("")),
            ("spaces and a tab in front", format!("  \t{canonical}")),
            (
                "Unicode white space around",
                format!("\u{a0}{canonical}\u{85}"),
            ),
            ("CRLF line ends", canonical.replace('\n', "\r\n")),
            (
                "blank lines that are CRLF",
                canonical.replace('\n', "\r\n\r\n"),
            ),
            ("no final newline", canonical.trim_end().to_string()),
            (
                "the alpha version name",
                canonical.replace(
                    "https://git-lfs.github.com/spec/v1",
                    "http://git-media.io/v/2",
                ),
            ),
            (
                "an extension before the version",
                format!("{extension}\n{canonical}"),
            ),
            ("an extension before the oid", mid(&extension)),
            (
                "an extension before the size",
                canonical.replace("\nsize", &format!("\n{extension}\nsize")),
            ),
            (
                "an extension given twice, the last one valid",
                mid(&format!("ext-0-a junk\n{extension}")),
            ),
            ("a signed size", canonical.replace("size 5", "size +5")),
            (
                "a size with leading zeros",
                canonical.replace("size 5", "size 005"),
            ),
        ] {
            assert_eq!(
                parse(text.as_bytes()),
                Some(LfsPointer {
                    oid: OID.to_string(),
                    size: 5,
                }),
                "git-lfs reads a pointer with {shape}"
            );
        }

        let mut not_utf8 = mid("ext-0-aXX sha256:").into_bytes();
        let at = not_utf8.windows(2).position(|pair| pair == b"XX").unwrap();
        not_utf8[at..at + 2].copy_from_slice(b"\xff\xfe");
        let value = at + 2 + " sha256:".len();
        not_utf8.splice(value..value, "1".repeat(64).into_bytes());
        assert!(
            parse(&not_utf8).is_some(),
            "git-lfs reads a pointer whose extension name is not UTF-8"
        );

        // Two names that are not UTF-8 are still two names, and git-lfs refuses
        // two extensions of one priority.
        let mut two_names = mid(&format!(
            "{}\n{}",
            extension.replace("-a", "-aX"),
            extension.replace("-a", "-aY")
        ))
        .into_bytes();
        for (mark, byte) in [(b"-aX", 0xff), (b"-aY", 0xfe)] {
            let at = two_names
                .windows(mark.len())
                .position(|part| part == mark)
                .unwrap();
            two_names[at + 2] = byte;
        }
        assert_eq!(
            parse(&two_names),
            None,
            "git-lfs reads a file with two extensions of one priority as content"
        );

        for (shape, text) in [
            ("a line of one space", mid(" ")),
            ("a byte order mark", format!("\u{feff}{canonical}")),
            ("an unknown key", mid("foo bar")),
            ("a line after the size", format!("{canonical}foo bar\n")),
            (
                "an extension after the size",
                format!("{canonical}{extension}\n"),
            ),
            (
                "the size before the oid",
                format!("version https://git-lfs.github.com/spec/v1\nsize 5\noid sha256:{OID}\n"),
            ),
            (
                "two oids",
                canonical.replace("\nsize", &format!("\noid sha256:{OID}\nsize")),
            ),
            ("an extension without an oid", mid("ext-0-a junk")),
            (
                "an extension without a name",
                mid(&extension.replace("ext-0-a", "ext-0-")),
            ),
            (
                "an extension of a two-digit priority",
                mid(&extension.replace("ext-0", "ext-10")),
            ),
            (
                "two extensions of one priority",
                mid(&format!("{extension}\n{}", extension.replace("-a", "-b"))),
            ),
            ("a negative size", canonical.replace("size 5", "size -5")),
            (
                "a size past 63 bits",
                canonical.replace("size 5", "size 9223372036854775808"),
            ),
            (
                "a space after the oid",
                canonical.replace("\nsize", " \nsize"),
            ),
            ("a zero byte at the end", format!("{canonical}\0")),
        ] {
            assert_eq!(
                parse(text.as_bytes()),
                None,
                "git-lfs reads a file with {shape} as content"
            );
        }
    }

    #[test]
    fn a_blob_at_the_size_limit_is_content_even_if_it_starts_like_a_pointer() {
        let mut text = pointer_text(OID, 1);
        text.push_str(&" ".repeat(POINTER_SIZE_LIMIT as usize - text.len()));
        assert_eq!(text.len() as u64, POINTER_SIZE_LIMIT);
        assert_eq!(parse(text.as_bytes()), None);
    }

    #[test]
    fn a_file_that_is_only_nearly_a_pointer_still_mentions_its_object() {
        let canonical = pointer_text(OID, 5);
        for text in [
            canonical.clone(),
            canonical.replace(
                "https://git-lfs.github.com/spec/v1",
                "http://git-media.io/v/2",
            ),
            canonical.replace("https://git-lfs", "https://hawser"),
            canonical.replace("spec/v1", "spec/v2"),
            canonical.replace("\noid", "\n \noid"),
            canonical.replace("size 5", "size many"),
            canonical.replace(OID, &OID.to_uppercase()),
            format!("{canonical:<5000}"),
            format!("{canonical:<1024}and then anything at all"),
        ] {
            assert_eq!(oids_mentioned(text.as_bytes()), vec![OID], "{text:?}");
        }
        for text in [
            String::new(),
            // A checksum list, not a file about LFS.
            format!("sha256:{OID}\n"),
            canonical.replace(OID, "abc"),
            // Past what any part of git-lfs reads.
            format!("{:<1024}{canonical}", ""),
        ] {
            assert_eq!(
                oids_mentioned(text.as_bytes()),
                Vec::<String>::new(),
                "{text:?}"
            );
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run(args, Some(dir))
            .expect("run git");
        output.ensure_success().expect("git command succeeds");
        output.stdout_str().trim().to_string()
    }

    #[test]
    fn only_the_pointers_the_new_history_adds_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "pointer test"]);
        git(path, &["config", "user.email", "pointer@example.invalid"]);

        let on_base = "1".repeat(64);
        std::fs::write(path.join("old.bin"), pointer_text(&on_base, 3)).unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "base"]);

        git(path, &["checkout", "-qb", "feature"]);
        let added = "2".repeat(64);
        let added_later = "3".repeat(64);
        std::fs::write(path.join("new.bin"), pointer_text(&added, 3)).unwrap();
        // The same pointer under a second name is one object, not two.
        std::fs::write(path.join("copy.bin"), pointer_text(&added, 3)).unwrap();
        std::fs::write(path.join("notes.txt"), "not a pointer\n").unwrap();
        // Large content that starts like a pointer is still content.
        let mut padded = pointer_text(&"4".repeat(64), 3);
        padded.push_str(&"x".repeat(2 * POINTER_SIZE_LIMIT as usize));
        std::fs::write(path.join("big.bin"), padded).unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "first"]);
        std::fs::create_dir(path.join("nested")).unwrap();
        std::fs::write(path.join("nested/later.bin"), pointer_text(&added_later, 3)).unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "second"]);
        let head = git(path, &["rev-parse", "HEAD"]);

        let introduced = objects_introduced(path, &head, "refs/heads/main").unwrap();
        assert_eq!(introduced, vec![added, added_later]);

        // Nothing is new relative to the head itself.
        assert!(objects_introduced(path, &head, &head).unwrap().is_empty());
    }

    /// What a clean-up may not delete and a fork has to copy: an object any ref
    /// reaches, through whichever kind of object the ref names.
    #[test]
    fn an_object_is_needed_when_any_ref_reaches_a_file_that_mentions_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "pointer test"]);
        git(path, &["config", "user.email", "pointer@example.invalid"]);
        let oid = |digit: &str| digit.repeat(64);
        let commit = |name: &str, content: String| {
            std::fs::create_dir_all(path.join("nested")).unwrap();
            std::fs::write(path.join("nested").join(name), content).unwrap();
            git(path, &["add", "."]);
            git(path, &["commit", "-qm", name]);
        };

        commit("replaced.bin", pointer_text(&oid("1"), 3));
        commit("replaced.bin", format!("\n{}", pointer_text(&oid("2"), 3)));
        commit(
            "padded.bin",
            format!("{:<3000}", pointer_text(&oid("3"), 3)),
        );
        let tip = git(path, &["rev-parse", "HEAD"]);
        for (digit, tag) in [
            ("4", Some(vec!["tag", "tree", "HEAD^{tree}"])),
            (
                "5",
                Some(vec!["tag", "-a", "-m", "x", "blob", "HEAD:nested/5"]),
            ),
            ("6", Some(vec!["update-ref", "refs/pull/1/head", "HEAD"])),
            ("7", None),
        ] {
            commit(digit, pointer_text(&oid(digit), 3));
            if let Some(tag) = tag {
                git(path, &tag);
            }
            git(path, &["reset", "-q", "--hard", &tip]);
        }

        let every: BTreeSet<String> = (1..=8).map(|n| oid(&n.to_string())).collect();
        let reached: BTreeSet<String> = (1..=6).map(|n| oid(&n.to_string())).collect();
        assert_eq!(oids_needed_by_refs(path, &every).unwrap(), reached);
        // Only what was asked about is reported.
        let one = BTreeSet::from([oid("3")]);
        assert_eq!(oids_needed_by_refs(path, &one).unwrap(), one);

        // As the refs were, whatever has become of them since.
        let before = Roots::of(path).unwrap();
        git(path, &["update-ref", "-d", "refs/pull/1/head"]);
        assert_eq!(oids_needed_by(path, &before, &every).unwrap(), reached);
        let after = Roots::of(path).unwrap();
        assert!(before.include(&after));
        assert!(!after.include(&before));

        // Damage is an error, not a repository that needs nothing.
        let blob = git(path, &["rev-parse", "HEAD:nested/replaced.bin"]);
        let object = path.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        std::fs::remove_file(object).unwrap();
        oids_needed_by_refs(path, &every).expect_err("a blob of the history is missing");
        assert!(oids_needed_by_refs(path, &BTreeSet::new())
            .unwrap()
            .is_empty());
    }

    /// What an import asks the source for: every pointer the store holds —
    /// in the tip, only in older history, under two names — each once, with a
    /// path a person can recognise.
    #[test]
    fn every_pointer_in_the_store_is_listed_once_with_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "pointer test"]);
        git(path, &["config", "user.email", "pointer@example.invalid"]);

        // Replaced by a later commit: only older history holds this pointer.
        let replaced = "5".repeat(64);
        std::fs::create_dir(path.join("art")).unwrap();
        std::fs::write(path.join("art/hero.png"), pointer_text(&replaced, 9)).unwrap();
        std::fs::write(path.join("notes.txt"), "not a pointer\n").unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "first"]);

        let current = "6".repeat(64);
        let shared = "7".repeat(64);
        std::fs::write(path.join("art/hero.png"), pointer_text(&current, 9)).unwrap();
        std::fs::write(path.join("z-copy.bin"), pointer_text(&shared, 4)).unwrap();
        std::fs::write(path.join("a-original.bin"), pointer_text(&shared, 4)).unwrap();
        let mut padded = pointer_text(&"8".repeat(64), 3);
        padded.push_str(&"x".repeat(2 * POINTER_SIZE_LIMIT as usize));
        std::fs::write(path.join("big.bin"), padded).unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "second"]);

        // A side branch holds a pointer no `main` commit has.
        git(path, &["checkout", "-qb", "side"]);
        let side = "9".repeat(64);
        std::fs::write(path.join("side.bin"), pointer_text(&side, 2)).unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "side"]);
        git(path, &["checkout", "-q", "main"]);

        // A tag naming a blob directly, and a pointer no commit holds.
        let notes = git(path, &["rev-parse", "HEAD:notes.txt"]);
        git(path, &["tag", "blob-tag", &notes]);
        let loose = "a".repeat(64);
        let loose_file = path.join("loose-pointer");
        std::fs::write(&loose_file, pointer_text(&loose, 1)).unwrap();
        git(path, &["hash-object", "-w", loose_file.to_str().unwrap()]);
        std::fs::remove_file(&loose_file).unwrap();

        let listed = objects_in_history(path)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.pointer.oid, entry.path))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            vec![
                (replaced, "art/hero.png".to_string()),
                (current, "art/hero.png".to_string()),
                (shared, "a-original.bin".to_string()),
                (side, "side.bin".to_string()),
                (loose, String::new()),
            ]
        );
    }

    #[allow(dead_code)]
    mod repeated_tree {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/repeated_tree.rs"
        ));
    }

    /// Three hundred thousand paths are a few objects (card_d1a85bde2528). A
    /// mirror reads what its source sends, so the paths are not to be held.
    #[cfg_attr(not(target_os = "linux"), ignore = "reads /proc/self/status")]
    #[test]
    fn the_paths_of_new_commits_are_not_held_in_memory() {
        fn peak() -> u64 {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
            let kib = line.split_whitespace().nth(1).unwrap();
            kib.parse::<u64>().unwrap() * 1024
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "pointer test"]);
        git(path, &["config", "user.email", "pointer@example.invalid"]);
        std::fs::write(path.join("notes.txt"), "not a pointer\n").unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "base"]);
        let base = git(path, &["rev-parse", "HEAD"]);

        let repo = rg_git::repository::open(path).unwrap();
        let oid = "b".repeat(64);
        let blob = repo.write_blob(pointer_text(&oid, 7)).unwrap().detach();
        let many = repeated_tree::repeated_tree(&repo, gix::objs::tree::EntryKind::Blob, blob);
        let id = gix::ObjectId::from_hex(base.as_bytes()).unwrap();
        let commit = repeated_tree::commit_with(&repo, id, many, false);
        git(path, &["update-ref", "refs/heads/main", &commit]);

        let known = [base];
        let before = peak();
        let added = pointers_added_since(path, &known).unwrap().unwrap();
        let reachable = pointers_reachable(path, &[commit], &known).unwrap();
        let grew = peak() - before;
        for found in [added, reachable] {
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].pointer.oid, oid);
            assert!(found[0].path.starts_with("~more/"), "{}", found[0].path);
        }
        assert!(grew < 16 * 1024 * 1024, "the paths took {grew} bytes");
    }

    /// Every pointer that new commits add is found, whatever the commit did to
    /// the directory it is in, and one that was there before is not.
    #[test]
    fn new_commits_are_read_for_what_their_parents_do_not_have() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "pointer test"]);
        git(path, &["config", "user.email", "pointer@example.invalid"]);
        let oid = |digit: &str| digit.repeat(64);
        let write = |file: &str, digit: &str| {
            let file = path.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, pointer_text(&oid(digit), 3)).unwrap();
        };
        let commit = |message: &str| {
            git(path, &["add", "-A"]);
            git(path, &["commit", "-qm", message]);
            git(path, &["rev-parse", "HEAD"])
        };
        write("art/kept.bin", "1");
        write("becomes-a-directory", "2");
        write("becomes-a-file/old.bin", "3");
        // As a link this is the same blob, and no pointer.
        std::os::unix::fs::symlink(pointer_text(&oid("d"), 3), path.join("link")).unwrap();
        let base = commit("base");

        std::fs::remove_file(path.join("link")).unwrap();
        write("link", "d");
        write("art/new.bin", "4");
        let first = commit("beside one that was there");
        // The same directory once more: what is in it was found above.
        write("copy/kept.bin", "1");
        write("copy/new.bin", "4");
        write("copy/only.bin", "5");
        std::fs::remove_file(path.join("becomes-a-directory")).unwrap();
        write("becomes-a-directory/in.bin", "6");
        std::fs::remove_dir_all(path.join("becomes-a-file")).unwrap();
        write("becomes-a-file", "7");
        commit("shapes change");
        // Added and taken away again: a clone still has the commit.
        write("gone.bin", "8");
        commit("added");
        std::fs::remove_file(path.join("gone.bin")).unwrap();
        commit("taken away");
        git(path, &["checkout", "-qb", "side", &first]);
        write("side/deep/er.bin", "9");
        commit("side");
        git(path, &["checkout", "-q", "main"]);
        git(path, &["merge", "-q", "--no-commit", "side"]);
        write("made-in-the-merge.bin", "a");
        commit("merge");
        // A directory that is again what it was has nothing its parent lacks, but
        // the commit that made it first does.
        write("flip/stays.bin", "c");
        for text in ["one", "two", "one"] {
            std::fs::write(path.join("flip/notes.txt"), text).unwrap();
            commit(text);
        }

        let found = pointers_added_since(path, std::slice::from_ref(&base))
            .unwrap()
            .unwrap();
        let found: Vec<_> = found
            .into_iter()
            .map(|entry| (entry.pointer.oid[..1].to_string(), entry.path))
            .filter(|(digit, _)| digit != "1")
            .collect();
        let expected = [
            ("4", "art/new.bin"),
            ("5", "copy/only.bin"),
            ("6", "becomes-a-directory/in.bin"),
            ("7", "becomes-a-file"),
            ("8", "gone.bin"),
            ("9", "side/deep/er.bin"),
            ("a", "made-in-the-merge.bin"),
            ("c", "flip/stays.bin"),
            ("d", "link"),
        ]
        .map(|(digit, path)| (digit.to_string(), path.to_string()));
        assert_eq!(found, expected);
    }
}
