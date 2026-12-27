//! The `.gitattributes` files that a diff or a merge goes by.
//!
//! Attributes say which driver merges a file and whether it has lines at all.
//! They are read from a tree, and that tree may name any number of paths with a
//! few objects. So it is only looked into where something changed, and never
//! laid out as a whole (card_519ef64ed404).

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result};
use gix::bstr::BString;
use gix::objs::tree::{EntryKind, EntryMode};
use gix::ObjectId;

/// The name of such a file.
const NAME: &[u8] = b".gitattributes";

/// The files together, with their paths. A line of a few bytes takes some hundred
/// where it is matched.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Directories that one diff looks for them in.
const MAX_DIRECTORIES: usize = 100_000;

/// The files, by path.
#[derive(Clone, Debug, Default)]
pub struct AttributeFiles {
    files: BTreeMap<BString, ObjectId>,
    bytes: u64,
}

impl AttributeFiles {
    /// The files that `tree` has for `paths`: at its top, and in each directory
    /// above one of them. `None` when they are too much to be read. This blocks.
    pub fn of_paths(
        repo: &gix::Repository,
        tree: ObjectId,
        paths: &[&[u8]],
    ) -> Result<Option<Self>> {
        let mut found = Self::default();
        let mut directories = 0;
        // The directories left: the tree of each, the length of its path with the
        // slash, and the paths below it.
        let mut left = vec![(tree, 0, paths.to_vec())];
        while let Some((tree, above, paths)) = left.pop() {
            directories += 1;
            if directories > MAX_DIRECTORIES {
                return Ok(None);
            }
            let mut below: HashMap<&[u8], Vec<&[u8]>> = HashMap::new();
            for &path in &paths {
                let rest = &path[above..];
                if let Some(slash) = rest.iter().position(|byte| *byte == b'/') {
                    below.entry(&rest[..slash]).or_default().push(path);
                }
            }
            let tree = repo
                .find_tree(tree)
                .context("failed to read a directory of attributes")?;
            for entry in tree.iter() {
                let entry = entry.context("failed to decode a directory of attributes")?;
                let name: &[u8] = entry.filename();
                if is_one(name, entry.mode()) {
                    let directory = paths.first().map_or(b"".as_slice(), |path| &path[..above]);
                    if !found.take(repo, directory, entry.oid().to_owned())? {
                        return Ok(None);
                    }
                } else if entry.mode().is_tree() {
                    if let Some(paths) = below.remove(name) {
                        left.push((entry.oid().to_owned(), above + name.len() + 1, paths));
                    }
                }
            }
        }
        Ok(Some(found))
    }

    /// Add the file `id` of `directory`, whose path ends with a slash unless it is
    /// the top. `false` when that is too much.
    pub(crate) fn take(
        &mut self,
        repo: &gix::Repository,
        directory: &[u8],
        id: ObjectId,
    ) -> Result<bool> {
        let path = BString::from([directory, NAME].concat());
        if self.files.contains_key(&path) {
            return Ok(true);
        }
        let size = repo
            .find_header(id)
            .context("failed to read the size of a .gitattributes")?
            .size();
        self.bytes = self
            .bytes
            .saturating_add(size)
            .saturating_add(path.len() as u64);
        self.files.insert(path, id);
        Ok(self.bytes <= MAX_BYTES)
    }

    /// Each file with its path, in the order of the paths.
    pub fn into_files(self) -> Vec<(BString, ObjectId)> {
        self.files.into_iter().collect()
    }
}

/// Whether an entry of a directory is such a file. Git does not follow a symbolic
/// link of that name.
pub(crate) fn is_one(name: &[u8], mode: EntryMode) -> bool {
    name == NAME && matches!(mode.kind(), EntryKind::Blob | EntryKind::BlobExecutable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix::objs::tree::Entry;
    use gix::objs::Tree;

    fn tree(repo: &gix::Repository, entries: &[(&str, EntryKind, ObjectId)]) -> ObjectId {
        let mut entries: Vec<_> = entries
            .iter()
            .map(|(name, kind, oid)| Entry {
                mode: (*kind).into(),
                filename: (*name).into(),
                oid: *oid,
            })
            .collect();
        entries.sort();
        repo.write_object(Tree { entries }).unwrap().detach()
    }

    #[test]
    fn the_files_above_a_path_are_found_and_no_others() {
        use EntryKind::{Blob, BlobExecutable, Link};
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let blob = |text: &str| repo.write_blob(text).unwrap().detach();
        let gone = ObjectId::from_hex(&[b'1'; 40]).unwrap();
        let deep = tree(&repo, &[(".gitattributes", BlobExecutable, blob("deep"))]);
        let linked = tree(&repo, &[(".gitattributes", Link, blob("/etc/passwd"))]);
        let a = tree(
            &repo,
            &[
                ("deep", EntryKind::Tree, deep),
                ("linked", EntryKind::Tree, linked),
                // Nothing changed there: it is not opened.
                ("other", EntryKind::Tree, gone),
            ],
        );
        let root = tree(
            &repo,
            &[
                (".gitattributes", Blob, blob("top")),
                ("a", EntryKind::Tree, a),
                ("other", EntryKind::Tree, gone),
            ],
        );
        let of = |paths: &[&str]| {
            let paths: Vec<_> = paths.iter().map(|path| path.as_bytes()).collect();
            AttributeFiles::of_paths(&repo, root, &paths)
                .unwrap()
                .map(|found| {
                    let files = found.into_files().into_iter();
                    files.map(|(path, _)| path.to_string()).collect::<Vec<_>>()
                })
        };
        let top = ".gitattributes".to_string();
        assert_eq!(of(&["new/file", "other"]), Some(vec![top.clone()]));
        assert_eq!(
            of(&["a/deep/x", "a/linked/y", "a/deep/new/z", "top"]),
            Some(vec![top, "a/deep/.gitattributes".into()])
        );
    }

    #[test]
    fn too_many_bytes_and_too_many_directories_end_the_search() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let half = "x".repeat(MAX_BYTES as usize / 2 + 1);
        let half = repo.write_blob(half).unwrap().detach();
        let below = tree(&repo, &[(".gitattributes", EntryKind::Blob, half)]);
        let root = tree(
            &repo,
            &[("a", EntryKind::Tree, below), ("b", EntryKind::Tree, below)],
        );
        let is_found = |tree, paths: &[&[u8]]| {
            AttributeFiles::of_paths(&repo, tree, paths)
                .unwrap()
                .is_some()
        };
        assert!(is_found(root, &[b"a/x", b"a/y"]));
        assert!(!is_found(root, &[b"a/x", b"b/x"]));

        // Seventeen levels of two names each are more directories than that.
        let mut top = repo.empty_tree().id;
        for _ in 0..17 {
            top = tree(
                &repo,
                &[("a", EntryKind::Tree, top), ("b", EntryKind::Tree, top)],
            );
        }
        let paths: Vec<Vec<u8>> = (0..1_u32 << 17)
            .map(|n| {
                let names = (0..17).map(|bit| if n >> bit & 1 == 0 { "a/" } else { "b/" });
                (names.collect::<String>() + "x").into_bytes()
            })
            .collect();
        let paths: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
        assert!(is_found(top, &paths[..100]));
        assert!(!is_found(top, &paths));
    }
}
