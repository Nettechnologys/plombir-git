// Trees of many paths, made of a few objects.
//
// A directory may be in a tree under many names, so a repository of a few
// kilobytes can name millions of files. This file is `include!`d by the tests of
// everything that goes through a tree somebody has pushed.

use gix::objs::tree::{Entry, EntryKind};
use gix::objs::Tree;

/// A tree in which `width` names all are the object `id`.
pub(crate) fn tree_of(
    repo: &gix::Repository,
    kind: EntryKind,
    id: gix::ObjectId,
    width: usize,
) -> gix::ObjectId {
    let entries = (0..width)
        .map(|n| Entry {
            mode: kind.into(),
            filename: format!("{n:04}").into(),
            oid: id,
        })
        .collect();
    repo.write_object(Tree { entries }).unwrap().detach()
}

/// 300 000 times the object `id`, in six levels of directories.
pub(crate) fn repeated_tree(
    repo: &gix::Repository,
    kind: EntryKind,
    id: gix::ObjectId,
) -> gix::ObjectId {
    let files = tree_of(repo, kind, id, 10);
    [10, 10, 10, 10, 3].into_iter().fold(files, |tree, width| {
        tree_of(repo, EntryKind::Tree, tree, width)
    })
}

/// 100 000 files, in a hundred directories.
pub(crate) fn large_tree(repo: &gix::Repository, blob: gix::ObjectId) -> gix::ObjectId {
    let files = tree_of(repo, EntryKind::Blob, blob, 1_000);
    tree_of(repo, EntryKind::Tree, files, 100)
}

/// A commit of the files of commit `keep` and of the directory `~more`: on top of
/// `keep`, or with no parent at all.
pub(crate) fn commit_with(
    repo: &gix::Repository,
    keep: gix::ObjectId,
    more: gix::ObjectId,
    is_root: bool,
) -> String {
    let kept = repo.find_object(keep).unwrap().peel_to_tree().unwrap();
    let mut tree = Tree::from(kept.decode().unwrap());
    tree.entries.push(Entry {
        mode: EntryKind::Tree.into(),
        filename: "~more".into(),
        oid: more,
    });
    let tree = repo.write_object(tree).unwrap().to_string();
    let parent = keep.to_string();
    let mut args = vec![
        "-c",
        "user.name=Tree test",
        "-c",
        "user.email=tree@example.invalid",
        "commit-tree",
        "-m",
        "many paths",
    ];
    if !is_root {
        args.extend(["-p", &parent]);
    }
    args.push(&tree);
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&args, Some(repo.git_dir()))
        .unwrap();
    output.ensure_success().unwrap();
    output.stdout_str().trim().to_string()
}
