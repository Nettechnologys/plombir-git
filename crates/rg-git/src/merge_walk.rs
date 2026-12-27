//! How many paths a merge has to do with, asked before it is made.
//!
//! Git takes two kilobytes for every path that both sides change, and gix keeps a
//! list of all that either side does. A few objects are millions of paths
//! (card_827c94afd43c), so the trees are gone through first, holding none of them.
//! The `.gitattributes` the merge goes by are found on the same way.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use gix::objs::tree::EntryMode;
use gix::ObjectId;

use crate::attribute_files::{is_one, AttributeFiles};
use crate::tree_walk::WalkBudget;

/// Files and directories that one side or the other changes.
const MAX_CHANGED: usize = 500_000;

/// The paths of those together.
const MAX_CHANGED_PATH_BYTES: usize = 128 * 1024 * 1024;

/// Files and directories that both sides change, each in its own way.
const MAX_CONTESTED: usize = 100_000;

/// What one path is in each tree of a merge: ours, theirs, the one the attributes
/// are from, and the bases.
type Sides = Vec<Option<(EntryMode, ObjectId)>>;

/// Where the attributes are in [`Sides`].
const ATTRIBUTES: usize = 2;

/// The attributes for the merge of the commit `theirs` into `ours`, or `None` when
/// that merge is too large to be made here: it changes too many paths, or its
/// attributes are too much to be read. A merge that passed them over would be a
/// wrong one. They are those of `ours`, as for a merge in a clone. This blocks.
///
/// A commit that cannot be found is left to the merge itself, which says so.
pub fn attributes_within_limits(
    repo: &gix::Repository,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<Option<AttributeFiles>> {
    if !repo.has_object(ours) || !repo.has_object(theirs) {
        return Ok(Some(AttributeFiles::default()));
    }
    let mut walk = MergeWalk::new(repo);
    let tree_of = |commit: ObjectId| -> Result<ObjectId> {
        let commit = repo.find_object(commit)?.peel_to_commit()?;
        Ok(commit.tree_id()?.detach())
    };
    let attributes = tree_of(ours).context("failed to read a commit of a merge")?;
    // Several bases are merged with each other first, and theirs in turn.
    let mut pairs = vec![(ours, theirs)];
    let mut seen = HashSet::new();
    while let Some((one, other)) = pairs.pop() {
        if !seen.insert((one, other)) {
            continue;
        }
        let bases: Vec<_> = repo
            .merge_bases_many(one, &[other])
            .context("failed to look for the merge base")?
            .into_iter()
            .map(|id| id.detach())
            .collect();
        let trees = [one, other]
            .iter()
            .chain(&bases)
            .map(|commit| tree_of(*commit))
            .collect::<Result<Vec<_>>>()
            .context("failed to read a commit of a merge")?;
        if !walk.is_within(trees[0], trees[1], &trees[2..], attributes)? {
            return Ok(None);
        }
        if let Some((first, more)) = bases.split_first() {
            pairs.extend(more.iter().map(|base| (*first, *base)));
        }
    }
    Ok(Some(walk.found))
}

/// [`attributes_within_limits`] for a merge of trees, whose base is known: `None`
/// for one that is empty.
pub fn attributes_of_trees(
    repo: &gix::Repository,
    base: Option<ObjectId>,
    ours: ObjectId,
    theirs: ObjectId,
    attributes: ObjectId,
) -> Result<Option<AttributeFiles>> {
    let mut walk = MergeWalk::new(repo);
    let is_within = walk.is_within(ours, theirs, base.as_slice(), attributes)?;
    Ok(is_within.then_some(walk.found))
}

/// Whether a change of the tree `old`, or of none, into `new` is as few paths as
/// one side of a merge may change.
pub fn is_change_within_limits(
    repo: &gix::Repository,
    old: Option<ObjectId>,
    new: ObjectId,
) -> Result<bool> {
    let none = ObjectId::empty_tree(repo.object_hash());
    let old = old.unwrap_or(none);
    MergeWalk::new(repo).is_within(old, new, &[old], none)
}

struct MergeWalk<'a> {
    repo: &'a gix::Repository,
    changed: WalkBudget,
    contested: usize,
    found: AttributeFiles,
}

impl<'a> MergeWalk<'a> {
    fn new(repo: &'a gix::Repository) -> Self {
        Self {
            repo,
            changed: WalkBudget::with_path_bytes(MAX_CHANGED, MAX_CHANGED_PATH_BYTES),
            contested: MAX_CONTESTED,
            found: AttributeFiles::default(),
        }
    }

    fn is_within(
        &mut self,
        ours: ObjectId,
        theirs: ObjectId,
        bases: &[ObjectId],
        attributes: ObjectId,
    ) -> Result<bool> {
        let mut roots = vec![Some(ours), Some(theirs), Some(attributes)];
        roots.extend(bases.iter().copied().map(Some));
        if bases.is_empty() {
            // Nothing in common: all there is was added.
            roots.push(None);
        }
        // The directories left, with the length of the path of each and its slash,
        // and that path where there may be attributes.
        let mut left = vec![(roots, 0, Vec::new())];
        while let Some((trees, above, directory)) = left.pop() {
            for (name, sides) in self.entries(&trees)? {
                if let Some((mode, id)) = sides[ATTRIBUTES] {
                    if is_one(&name, mode) && !self.found.take(self.repo, &directory, id)? {
                        return Ok(false);
                    }
                }
                let (ours, theirs, bases) = (&sides[0], &sides[1], &sides[ATTRIBUTES + 1..]);
                let is_ours = bases.iter().all(|base| base == theirs);
                let is_theirs = bases.iter().all(|base| base == ours);
                if is_ours && is_theirs {
                    continue;
                }
                let path = above + name.len();
                if !self.changed.take_one_of(path) {
                    return Ok(false);
                }
                if ours != theirs && !is_ours && !is_theirs {
                    let Some(contested) = self.contested.checked_sub(1) else {
                        return Ok(false);
                    };
                    self.contested = contested;
                }
                let trees: Vec<_> = sides
                    .iter()
                    .map(|side| side.filter(|(mode, _)| mode.is_tree()).map(|(_, id)| id))
                    .collect();
                let has_attributes = trees[ATTRIBUTES].is_some();
                if trees.iter().flatten().count() > usize::from(has_attributes) {
                    let directory = if has_attributes {
                        [&directory[..], &name[..], b"/"].concat()
                    } else {
                        Vec::new()
                    };
                    left.push((trees, path + 1, directory));
                }
            }
        }
        Ok(true)
    }

    /// What is in any of `trees`: its name, and what it is in each.
    fn entries(&self, trees: &[Option<ObjectId>]) -> Result<HashMap<Vec<u8>, Sides>> {
        let mut entries: HashMap<Vec<u8>, Sides> = HashMap::new();
        for (side, id) in trees.iter().enumerate() {
            let Some(id) = id else {
                continue;
            };
            let tree = self
                .repo
                .find_tree(*id)
                .context("failed to read a directory")?;
            for entry in tree.iter() {
                let entry = entry.context("failed to decode a directory")?;
                let sides = entries
                    .entry(entry.filename().to_vec())
                    .or_insert_with(|| vec![None; trees.len()]);
                sides[side] = Some((entry.mode(), entry.oid().to_owned()));
            }
        }
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use gix::objs::tree::EntryKind;

    use super::*;

    #[allow(dead_code)]
    mod repeated_tree {
        // The fixture names this crate as its other users do.
        use crate as rg_git;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/repeated_tree.rs"
        ));
    }

    fn who() -> gix::actor::SignatureRef<'static> {
        gix::actor::SignatureRef {
            name: "Merge test".into(),
            email: "merge@example.invalid".into(),
            time: "1700000000 +0000",
        }
    }

    #[test]
    fn a_merge_is_counted_by_the_paths_it_has_to_do_with() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let id = |sha: String| ObjectId::from_hex(sha.as_bytes()).unwrap();
        let empty = repo
            .write_object(gix::objs::Tree::empty())
            .unwrap()
            .detach();
        let large = |text: &str| {
            let blob = repo.write_blob(text).unwrap().detach();
            repeated_tree::large_tree(&repo, blob)
        };
        let small = |text: &str| {
            let blob = repo.write_blob(text).unwrap().detach();
            repeated_tree::tree_of(&repo, EntryKind::Blob, blob, 3)
        };
        // A commit on `parents` of the directory `~more` alone.
        let on = |parents: &[ObjectId], more| {
            let made = id(repeated_tree::commit_with(&repo, empty, more, true));
            let tree = repo.find_commit(made).unwrap().tree_id().unwrap().detach();
            repo.new_commit_as(who(), who(), "side", tree, parents.to_vec())
                .unwrap()
                .id
        };
        let root = on(&[], small("root"));
        let within = |ours, theirs| {
            attributes_within_limits(&repo, ours, theirs)
                .unwrap()
                .is_some()
        };

        let (few, many) = (on(&[root], small("few")), on(&[root], large("many")));
        assert!(within(few, on(&[root], small("other"))));
        // One side alone changes them, or both do the same.
        assert!(within(root, many));
        assert!(within(many, many));
        assert!(!within(many, on(&[root], large("more"))), "both do");
        let ten = repeated_tree::tree_of(&repo, EntryKind::Tree, large("ten"), 10);
        assert!(!within(root, on(&[root], ten)), "a million on one side");
        // With nothing in common, and with a commit that is not there.
        let alone = on(&[], large("alone"));
        assert!(!within(many, alone));
        assert!(within(many, ObjectId::from_hex(&[b'1'; 40]).unwrap()));

        // Neither side has them any more, but the two bases do, and are merged.
        let more = on(&[root], large("more"));
        let ours = on(&[many, more], small("ours"));
        let theirs = on(&[more, many], small("theirs"));
        assert!(!within(ours, theirs));
    }
}
