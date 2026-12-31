//! How far a tree that somebody has pushed is gone through.
//!
//! A directory may be in a tree under many names, and in each of them again under
//! many: eight objects of two and a half kilobytes are ten million paths
//! (card_a0ecc78d44d1). No limit on what a push may bring sees that, so every
//! reader that goes by paths has to have an end of its own, and has to say when
//! it came to it.

use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gix::object::tree::diff::Change;

use crate::archive_text::{self, ArchiveText, Files};

/// Entries one walk looks at, directories included.
pub const MAX_TREE_ENTRIES: usize = 200_000;

/// The paths of one walk together: a name has no limit of its own.
const MAX_PATH_BYTES: usize = 32 * 1024 * 1024;

/// Files and directories of a commit that is given out as an archive. Git keeps
/// some hundred bytes and the path of each until the archive ends.
pub const MAX_ARCHIVE_ENTRIES: usize = 1_000_000;

/// The paths of one archive together.
const MAX_ARCHIVE_PATH_BYTES: usize = 128 * 1024 * 1024;

/// How long one walk takes at most.
const MAX_WALK_TIME: Duration = Duration::from_secs(30);

/// What is left of one walk.
#[derive(Debug)]
pub struct WalkBudget {
    entries: usize,
    path_bytes: usize,
    until: Instant,
}

impl WalkBudget {
    /// A walk of at most `entries` entries.
    pub fn new(entries: usize) -> Self {
        Self {
            entries,
            path_bytes: MAX_PATH_BYTES,
            until: Instant::now() + MAX_WALK_TIME,
        }
    }

    /// A walk of at most `entries` entries, whose paths together have
    /// `path_bytes`.
    pub(crate) fn with_path_bytes(entries: usize, path_bytes: usize) -> Self {
        Self {
            path_bytes,
            ..Self::new(entries)
        }
    }

    /// Take one entry at `path` from the budget. `false` ends the walk: there is
    /// more in the tree than it looks at.
    pub fn take(&mut self, path: &[u8]) -> bool {
        self.take_one_of(path.len())
    }

    /// [`Self::take`] for a path of `path_len` bytes.
    pub(crate) fn take_one_of(&mut self, path_len: usize) -> bool {
        let left = self
            .entries
            .checked_sub(1)
            .zip(self.path_bytes.checked_sub(path_len));
        let Some((entries, path_bytes)) = left.filter(|_| Instant::now() < self.until) else {
            return false;
        };
        self.entries = entries;
        self.path_bytes = path_bytes;
        true
    }
}

/// Why a commit is not given out as an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveRefusal {
    TooManyFiles,
    /// A path is longer than the format of the archive can say.
    NameTooLong,
    /// See [`crate::archive_text`].
    TooMuchText,
}

impl std::fmt::Display for ArchiveRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::TooManyFiles => {
                "this commit has too many files for an archive; clone the repository instead"
            }
            Self::NameTooLong => {
                "this commit has a path that is too long for a zip; download it as .tar.gz or \
                 clone the repository instead"
            }
            Self::TooMuchText => {
                "git would write too much text in place of the `$Format:…$` placeholders of the \
                 files that .gitattributes marks export-subst; clone the repository instead"
            }
        })
    }
}

/// What an archive of a commit takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveVerdict {
    /// Its files are written as they are.
    AsCommitted,
    /// Git fills some of them in, and may name refs there: see
    /// [`crate::archive_refs::ClientRefs`].
    FilledIn,
    Refused(ArchiveRefusal),
}

/// Whether the commit `id` is more than an archive may be, and what git does to its
/// files. A name in the archive has at most `longest_name` bytes, with the slash of a
/// directory.
///
/// Asked before the first byte of it: past that, the only way to refuse is to
/// break the archive off. What has no tree is left to git, which says so.
pub fn judge_archive(
    repo: &gix::Repository,
    id: gix::ObjectId,
    longest_name: usize,
) -> Result<ArchiveVerdict> {
    let object = repo
        .find_object(id)
        .context("failed to read the commit of an archive")?;
    let Ok(tree) = object.peel_to_tree() else {
        return Ok(ArchiveVerdict::AsCommitted);
    };
    let mut attributes = HashSet::new();
    let budget = WalkBudget::with_path_bytes(MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_PATH_BYTES);
    // All that follows has this one end.
    let until = budget.until;
    let mut names_fit = true;
    let is_whole = for_each_entry(repo, tree.id, budget, |path, entry| {
        // Git reads a link of that name as well: what it points to.
        let is_file = !entry.mode().is_tree() && !entry.mode().is_commit();
        names_fit &= path.len() + usize::from(!is_file) <= longest_name;
        if is_file && entry.filename() == ".gitattributes" {
            attributes.insert(entry.oid().to_owned());
        }
    })?;
    if !is_whole {
        return Ok(ArchiveVerdict::Refused(ArchiveRefusal::TooManyFiles));
    }
    if !names_fit {
        return Ok(ArchiveVerdict::Refused(ArchiveRefusal::NameTooLong));
    }
    let Some(mut text) = ArchiveText::of(repo, id)? else {
        return Ok(ArchiveVerdict::AsCommitted);
    };
    if !archive_text::may_mark(repo, &attributes)? {
        return Ok(ArchiveVerdict::AsCommitted);
    }
    let budget = WalkBudget {
        until,
        ..WalkBudget::with_path_bytes(MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_PATH_BYTES)
    };
    let Some(files) = files_of(repo, tree.id, budget)? else {
        return Ok(ArchiveVerdict::Refused(ArchiveRefusal::TooManyFiles));
    };
    for marked in archive_text::marked(repo, id, &files, until)? {
        text.count(&files, &marked)?;
        if !text.is_within() {
            return Ok(ArchiveVerdict::Refused(ArchiveRefusal::TooMuchText));
        }
    }
    Ok(ArchiveVerdict::FilledIn)
}

/// The files of an archive of `tree`, without links. `None` when it has too many.
pub(crate) fn files_of(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    budget: WalkBudget,
) -> Result<Option<Files>> {
    let mut files = Files::default();
    let is_whole = for_each_entry(repo, tree, budget, |path, entry| {
        if entry.mode().is_blob() {
            files.push(path, entry.oid().to_owned());
        }
    })?;
    Ok(is_whole.then_some(files))
}

/// Call `each` with every entry in `tree` and its path, directories included.
/// `false` when there is more than `budget` allows.
fn for_each_entry(
    repo: &gix::Repository,
    tree: gix::ObjectId,
    mut budget: WalkBudget,
    mut each: impl FnMut(&[u8], &gix::object::tree::EntryRef<'_, '_>),
) -> Result<bool> {
    // The directories left, with the path of each and its slash.
    let mut left = vec![(tree, Vec::new())];
    while let Some((id, mut path)) = left.pop() {
        let tree = repo.find_tree(id).context("failed to read a directory")?;
        let above = path.len();
        for entry in tree.iter() {
            let entry = entry.context("failed to decode a directory")?;
            path.truncate(above);
            path.extend_from_slice(entry.filename());
            if !budget.take(&path) {
                return Ok(false);
            }
            each(&path, &entry);
            if entry.mode().is_tree() {
                left.push((entry.oid().to_owned(), [&path, b"/".as_slice()].concat()));
            }
        }
    }
    Ok(true)
}

/// What a checkout of a tree puts on a disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeSize {
    /// Files, links, submodules and directories.
    pub entries: u64,
    /// The bytes of the files and links together. A submodule is an empty
    /// directory, and an LFS file the pointer git has of it.
    pub bytes: u64,
    /// The paths of all entries together, which git holds in memory.
    pub path_bytes: u64,
}

/// The size of the checkout of the tree `root`.
///
/// Every object is read once, however many paths it is at, so the numbers
/// are exact and what they cost goes by the objects somebody has pushed, not by
/// the paths they make. A number past `u64` stays at its end.
pub fn size_of_tree(repo: &gix::Repository, root: gix::ObjectId) -> Result<TreeSize> {
    let mut sizes: HashMap<gix::ObjectId, TreeSize> = HashMap::new();
    let mut files: HashMap<gix::ObjectId, u64> = HashMap::new();
    let mut left = vec![root];
    while let Some(&id) = left.last() {
        if sizes.contains_key(&id) {
            left.pop();
            continue;
        }
        let tree = repo.find_tree(id).context("failed to read a directory")?;
        let entries = tree
            .iter()
            .collect::<Result<Vec<_>, _>>()
            .context("failed to decode a directory")?;
        let waiting = left.len();
        left.extend(
            entries
                .iter()
                .filter(|entry| entry.mode().is_tree() && !sizes.contains_key(entry.oid()))
                .map(|entry| entry.oid().to_owned()),
        );
        if left.len() > waiting {
            // It is come back to once all that is in it is known.
            continue;
        }
        let mut size = TreeSize::default();
        for entry in entries {
            let name = entry.filename().len() as u64;
            let inner = if entry.mode().is_tree() {
                sizes[entry.oid()]
            } else if entry.mode().is_commit() {
                TreeSize::default()
            } else {
                let bytes = match files.entry(entry.oid().to_owned()) {
                    Entry::Occupied(known) => *known.get(),
                    Entry::Vacant(place) => *place.insert(
                        repo.find_header(entry.oid())
                            .context("failed to read the size of a file")?
                            .size(),
                    ),
                };
                TreeSize {
                    bytes,
                    ..TreeSize::default()
                }
            };
            let above = inner.entries.saturating_mul(name + 1);
            size = TreeSize {
                entries: size.entries.saturating_add(inner.entries).saturating_add(1),
                bytes: size.bytes.saturating_add(inner.bytes),
                path_bytes: size
                    .path_bytes
                    .saturating_add(name)
                    .saturating_add(inner.path_bytes)
                    .saturating_add(above),
            };
        }
        sizes.insert(id, size);
        left.pop();
    }
    Ok(sizes[&root])
}

/// One side of a changed path: what it is, and the object it is.
pub type ChangedEntry = (gix::object::tree::EntryMode, gix::ObjectId);

/// Both sides of `change`, the old one only where the path was there before.
pub fn changed_entries(change: &Change<'_, '_, '_>) -> (Option<ChangedEntry>, ChangedEntry) {
    match change {
        Change::Addition { entry_mode, id, .. } => (None, (*entry_mode, id.detach())),
        Change::Deletion { entry_mode, id, .. } => (None, (*entry_mode, id.detach())),
        Change::Modification {
            previous_entry_mode,
            previous_id,
            entry_mode,
            id,
            ..
        } => (
            Some((*previous_entry_mode, previous_id.detach())),
            (*entry_mode, id.detach()),
        ),
        Change::Rewrite {
            source_entry_mode,
            source_id,
            entry_mode,
            id,
            ..
        } => (
            Some((*source_entry_mode, source_id.detach())),
            (*entry_mode, id.detach()),
        ),
    }
}

/// Whether `change` is one of a submodule.
///
/// `Change::diff` handles blobs and symlinks only. Two other shapes come out of a
/// tree diff and gix rejects both with the same "Can only diff blobs and links" —
/// but they need opposite handling.
///
/// A directory is dropped by [`for_each_changed_file`]: it has no blob
/// representation, and the leaf children that follow it are the file-level changes
/// we expose to callers.
///
/// A submodule is recorded as a gitlink (mode `160000`) and has no children — it
/// IS the leaf. git reports it as a changed path spelled `Subproject commit <sha>`,
/// so it is kept, and counted without a blob diff.
///
/// Both sides are inspected, so a path that changes shape — `file -> submodule`
/// and back — is classified by the side that cannot be diffed rather than by the
/// other one.
pub fn is_submodule_change(change: &Change<'_, '_, '_>) -> bool {
    let (old, new) = changed_entries(change);
    std::iter::once(new)
        .chain(old)
        .any(|(mode, _)| mode.is_commit())
}

/// What gix compares files with when it looks for renamed ones, for a walk that
/// looks for none. Left to itself gix makes one all the same, with an index of the
/// whole tree of `HEAD` in memory for the attributes (card_519ef64ed404).
fn cache_without_attributes(repo: &gix::Repository) -> gix::diff::blob::Platform {
    let filter = gix::diff::blob::Pipeline::new(
        Default::default(),
        gix::filter::plumbing::Pipeline::new(
            Default::default(),
            repo.object_hash(),
            Default::default(),
        ),
        Vec::new(),
        Default::default(),
    );
    let attributes = gix::worktree::Stack::new(
        repo.git_dir(),
        gix::worktree::stack::State::AttributesStack(Default::default()),
        gix::glob::pattern::Case::Sensitive,
        Vec::new(),
        Vec::new(),
    );
    gix::diff::blob::Platform::new(
        Default::default(),
        filter,
        gix::diff::blob::pipeline::Mode::ToGit,
        attributes,
    )
}

/// Call `each` with every file and submodule that differs between two trees, in no
/// particular order. Reads trees only, and only as many of their entries as
/// [`WalkBudget`] allows: `false` says that there is more.
pub fn for_each_changed_file(
    old_tree: &gix::Tree<'_>,
    new_tree: &gix::Tree<'_>,
    mut each: impl FnMut(Change<'_, '_, '_>),
) -> Result<bool> {
    let mut budget = WalkBudget::new(MAX_TREE_ENTRIES);
    let mut is_whole = true;
    let mut platform = old_tree.changes()?;
    platform.options(|opts| {
        opts.track_rewrites(None);
    });
    let mut unused = cache_without_attributes(old_tree.repo);
    let walked = platform.for_each_to_obtain_tree_with_cache(
        new_tree,
        &mut unused,
        |change| -> gix::Result<ControlFlow<()>> {
            if !budget.take(change.location()) {
                is_whole = false;
                return Ok(ControlFlow::Break(()));
            }
            let (old, new) = changed_entries(&change);
            // The gitlink is asked about first: a `directory -> submodule`
            // change carries both shapes at once, and dropping it as a
            // directory would lose the only event that path ever gets.
            let is_directory = !is_submodule_change(&change)
                && std::iter::once(new)
                    .chain(old)
                    .any(|(mode, _)| mode.is_tree());
            if !is_directory {
                each(change);
            }
            Ok(ControlFlow::Continue(()))
        },
    );
    // gix calls a walk that was told to end a failed one.
    if is_whole {
        walked
            .map_err(anyhow::Error::from)
            .context("tree-diff failed")?;
    }
    Ok(is_whole)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix::objs::tree::{Entry, EntryKind};
    use gix::objs::Tree;

    #[test]
    fn a_tree_is_counted_by_paths_and_not_by_objects() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let blob = repo.write_blob("x").unwrap().detach();
        let tree_of = |kind: EntryKind, oid| {
            let entries = ["a", "bc"]
                .map(|name| Entry {
                    mode: kind.into(),
                    filename: name.into(),
                    oid,
                })
                .to_vec();
            repo.write_object(Tree { entries }).unwrap().detach()
        };
        let tree = tree_of(EntryKind::Tree, tree_of(EntryKind::Blob, blob));
        // a, a/a, a/bc, bc, bc/a, bc/bc
        for (entries, path_bytes, fits) in [(6, 19, true), (5, 19, false), (6, 18, false)] {
            let budget = WalkBudget {
                entries,
                path_bytes,
                until: Instant::now() + MAX_WALK_TIME,
            };
            assert_eq!(
                for_each_entry(&repo, tree, budget, |_, _| {}).unwrap(),
                fits,
                "{entries} entries, {path_bytes} bytes"
            );
        }
        let size = size_of_tree(&repo, tree).unwrap();
        // Four files of one byte.
        let expected = TreeSize {
            entries: 6,
            bytes: 4,
            path_bytes: 19,
        };
        assert_eq!(size, expected);

        // More paths than a number can hold are still a few objects.
        let endless = (0..80).fold(tree, |tree, _| tree_of(EntryKind::Tree, tree));
        assert_eq!(size_of_tree(&repo, endless).unwrap().entries, u64::MAX);
        let submodule = gix::ObjectId::from_hex(&[b'1'; 40]).unwrap();
        let submodules = tree_of(EntryKind::Commit, submodule);
        let expected = TreeSize {
            entries: 2,
            bytes: 0,
            path_bytes: 3,
        };
        assert_eq!(size_of_tree(&repo, submodules).unwrap(), expected);
    }

    /// The length of a name has two bytes in a zip. A directory is there with its slash.
    #[test]
    fn a_name_is_as_long_as_the_archive_can_say() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let blob = repo.write_blob("x").unwrap().detach();
        let of_one = |kind: EntryKind, name: &str, oid| {
            let entries = vec![Entry {
                mode: kind.into(),
                filename: name.into(),
                oid,
            }];
            repo.write_object(Tree { entries }).unwrap().detach()
        };
        let longest = usize::from(u16::MAX);
        let judged = |tree, longest| judge_archive(&repo, tree, longest).unwrap();
        let refused = ArchiveVerdict::Refused(ArchiveRefusal::NameTooLong);

        let file = |length: usize| of_one(EntryKind::Blob, &"n".repeat(length), blob);
        assert_eq!(judged(file(longest), longest), ArchiveVerdict::AsCommitted);
        assert_eq!(judged(file(longest + 1), longest), refused);
        let unbounded = judged(file(longest + 1), usize::MAX);
        assert_eq!(unbounded, ArchiveVerdict::AsCommitted);

        let inner = of_one(EntryKind::Blob, "f", blob);
        // `n…/f` is as long as `n…/` and one more.
        for (length, verdict) in [
            (longest - 2, ArchiveVerdict::AsCommitted),
            (longest - 1, refused),
        ] {
            let directory = of_one(EntryKind::Tree, &"n".repeat(length), inner);
            assert_eq!(judged(directory, longest), verdict, "{length}");
        }
        let submodule = gix::ObjectId::from_hex(&[b'1'; 40]).unwrap();
        for (length, verdict) in [
            (longest - 1, ArchiveVerdict::AsCommitted),
            (longest, refused),
        ] {
            let directory = of_one(EntryKind::Commit, &"n".repeat(length), submodule);
            assert_eq!(judged(directory, longest), verdict, "{length}");
        }
    }
}
