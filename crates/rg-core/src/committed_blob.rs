//! Reading a file that somebody committed, without letting its size choose how
//! much memory this server spends on it.
//!
//! Two steps, always in this order, shared by every reader that has to hold a
//! committed file whole in order to parse it: pin the branch to the commit that
//! answered, then ask for the blob's size. Nothing that reads a blob caps the
//! bytes it hands back, so a ceiling spent *after* the read costs exactly the
//! memory it was declared to save — and the size is chosen by whoever can push
//! to the repository.
//!
//! [`CommittedFiles`] is for a reader that looks in many places: it opens the
//! repository once and starts no process, where a listing per place and a
//! process per file came to 35 of them for one form (card_b66ea260e2d8).

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use gix::bstr::{BString, ByteSlice};
use rg_git::cli_gateway::GitCommandGateway;

/// Ceiling on the `git ls-tree -lz <ref> -- <path>` listing that answers a
/// single blob's size.
///
/// One record from `-l` mode fits in well under a kilobyte even for a
/// deeply-nested path — mode, type, oid, padded size, tab, and the path
/// itself. Anything larger means git handed back a whole tree, not one
/// entry: the exact case a size lookup exists to avoid measuring in memory.
const BLOB_SIZE_LISTING_LIMIT_BYTES: u64 = 64 * 1024;

/// Ceiling on one tree object read on the way to a file. A tree is held whole to
/// be searched, and how many entries it has is chosen by whoever can push; this
/// is more than a million of them.
const PATH_TREE_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

/// How much of what was read is kept for the next lookup. The candidates of one
/// reader share their directories.
const OBJECT_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// The files of one commit.
///
/// Of a commit rather than of a branch, because a reader looks more than once: a
/// ref that moved in between would answer from two different trees — including
/// the case that matters here, a size taken from one blob and the bytes then
/// read from another. A commit cannot move.
pub(crate) struct CommittedFiles {
    repository: gix::Repository,
    root: gix::ObjectId,
    /// The directories asked about so far, and which of them are none.
    directories: HashMap<String, Option<gix::ObjectId>>,
}

impl CommittedFiles {
    /// The files at the head of `branch`, or `None` when there is no such branch.
    pub(crate) fn of_branch(repository_path: &Path, branch: &str) -> Result<Option<Self>> {
        let mut repository = rg_git::repository::open(repository_path)
            .with_context(|| format!("failed to open {}", repository_path.display()))?;
        repository.object_cache_size_if_unset(OBJECT_CACHE_BYTES);

        let name = format!("refs/heads/{branch}");
        if gix::validate::reference::name(name.as_bytes().as_bstr()).is_err() {
            // No branch can be called that.
            return Ok(None);
        }
        let root = {
            let Some(mut reference) = repository
                .try_find_reference(name.as_str())
                .with_context(|| format!("failed to look up `{name}`"))?
                // Asked for a name that does not exist, gix goes on to look for a
                // tag or a remote branch that ends in it.
                .filter(|reference| reference.name().as_bstr() == name.as_str())
            else {
                return Ok(None);
            };
            reference
                .peel_to_commit()
                .with_context(|| format!("`{name}` names no commit"))?
                .tree_id()
                .with_context(|| format!("failed to read the commit of `{name}`"))?
                .detach()
        };
        Ok(Some(Self {
            repository,
            root,
            directories: HashMap::new(),
        }))
    }

    /// The files directly inside `directory` (`""` is the root), as names and
    /// blobs. Symbolic links are among them, as they are for git; directories and
    /// submodules are not. Empty when there is no such directory.
    ///
    /// The list is held whole, so a directory whose tree is larger than `limit`
    /// bytes is refused before it is read.
    pub(crate) fn list(
        &mut self,
        directory: &str,
        limit: u64,
    ) -> Result<Vec<(BString, gix::ObjectId)>> {
        let Some(id) = self.directory(directory)? else {
            return Ok(Vec::new());
        };
        let tree = self.tree(id, directory, limit)?;
        let mut files = Vec::new();
        for entry in tree.iter() {
            let entry = entry.with_context(|| format!("failed to read `{directory}`"))?;
            if entry.mode().is_blob_or_symlink() {
                files.push((entry.filename().to_owned(), entry.object_id()));
            }
        }
        Ok(files)
    }

    /// The blob at `path` and its size, or `None` when no file is there. A
    /// directory or a submodule at `path` is not the file being looked for, and
    /// lets the reader go on to the next place.
    pub(crate) fn find(&mut self, path: &str) -> Result<Option<(gix::ObjectId, u64)>> {
        let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
        let Some(directory_id) = self.directory(directory)? else {
            return Ok(None);
        };
        match self.entry(directory_id, directory, name)? {
            Some((mode, id)) if mode.is_blob_or_symlink() => Ok(Some((id, self.size(id)?))),
            _ => Ok(None),
        }
    }

    /// The size of a blob, from its header: to be held against a ceiling before
    /// [`Self::read`].
    pub(crate) fn size(&self, blob: gix::ObjectId) -> Result<u64> {
        Ok(self
            .repository
            .find_header(blob)
            .with_context(|| format!("failed to look up blob {blob}"))?
            .size())
    }

    pub(crate) fn read(&self, blob: gix::ObjectId) -> Result<Vec<u8>> {
        Ok(self
            .repository
            .find_blob(blob)
            .with_context(|| format!("failed to read blob {blob}"))?
            .take_data())
    }

    fn directory(&mut self, path: &str) -> Result<Option<gix::ObjectId>> {
        if path.is_empty() {
            return Ok(Some(self.root));
        }
        if let Some(known) = self.directories.get(path) {
            return Ok(*known);
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let found = match self.directory(parent)? {
            Some(parent_id) => self
                .entry(parent_id, parent, name)?
                .filter(|(mode, _)| mode.is_tree())
                .map(|(_, id)| id),
            None => None,
        };
        self.directories.insert(path.to_string(), found);
        Ok(found)
    }

    fn entry(
        &self,
        directory: gix::ObjectId,
        path: &str,
        name: &str,
    ) -> Result<Option<(gix::objs::tree::EntryMode, gix::ObjectId)>> {
        let tree = self.tree(directory, path, PATH_TREE_LIMIT_BYTES)?;
        for entry in tree.iter() {
            let entry = entry.with_context(|| format!("failed to read `{path}`"))?;
            if entry.filename() == name {
                return Ok(Some((entry.mode(), entry.object_id())));
            }
        }
        Ok(None)
    }

    fn tree(&self, id: gix::ObjectId, path: &str, limit: u64) -> Result<gix::Tree<'_>> {
        let size = self
            .repository
            .find_header(id)
            .with_context(|| format!("failed to look up the directory `{path}`"))?
            .size();
        if size > limit {
            return Err(crate::error::invalid_request(format!(
                "the directory `{path}` has too many entries to be read"
            )));
        }
        self.repository
            .find_tree(id)
            .with_context(|| format!("failed to read the directory `{path}`"))
    }
}

/// The size git records for the blob at `path`, or `None` when `git_ref` holds
/// no blob there.
///
/// `-l` replaces the `--name-only` of the listing that had to run anyway to tell
/// an absent file from a present one, so the size arrives without a second
/// process. A long record reads
/// `<mode> SP <type> SP <object> SP <padded size> TAB <path>`, and `-z`
/// terminates it with NUL rather than quoting a path that needs escaping.
pub(crate) fn blob_size(
    git: &GitCommandGateway,
    repository_path: &Path,
    git_ref: &str,
    path: &str,
) -> Result<Option<u64>> {
    let listing = git.run_bounded(
        &["ls-tree", "-lz", git_ref, "--", path],
        Some(repository_path),
        BLOB_SIZE_LISTING_LIMIT_BYTES,
    )?;
    listing.ensure_success()?;
    for record in listing.stdout.split(|byte| *byte == 0) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        if &record[tab + 1..] != path.as_bytes() {
            continue;
        }
        // The size field is right-aligned inside its column, so the separators
        // are runs of spaces rather than single ones.
        let mut fields = record[..tab]
            .split(|byte| *byte == b' ')
            .filter(|field| !field.is_empty());
        let (Some(_mode), Some(kind), Some(_object), Some(size)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if kind != b"blob" {
            // A tree or a submodule committed at one of the candidate paths is
            // not the file being looked for. Reporting it as absent lets the
            // next candidate be tried, which is what a repository owner meant
            // by putting a file at one of the other ones.
            return Ok(None);
        }
        // A size we cannot read counts as over the ceiling rather than as a
        // reason to read the blob and measure it — that read is the one thing
        // this lookup exists to avoid. `import::service::collect_wiki_pages`
        // reads an `ls-tree -l` size under the same rule.
        return Ok(Some(
            std::str::from_utf8(size)
                .ok()
                .and_then(|size| size.parse::<u64>().ok())
                .unwrap_or(u64::MAX),
        ));
    }
    Ok(None)
}
