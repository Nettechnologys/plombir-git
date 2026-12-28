//! A walk of a tree has a directory open for each level it is down, and any job may
//! leave a tree of the deepest kind. Several at once must not take all the files a
//! server may have open. In a process of its own, whose limits it lowers.
#![cfg(unix)]

use std::path::Path;

use rg_process::workspace_archive::{unpack_into, Kept, WorkspaceArchive};

const DEPTH: usize = 200;
const JOBS: usize = 12;

fn leave_a_deep_tree(workspace: &Path) {
    let deep = workspace.join("out").join(["d"; DEPTH].join("/"));
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("file"), "built").unwrap();
}

#[test]
fn many_deep_trees_are_packed_and_restored_at_once() {
    // A tree of that depth takes 200 to pack and twice as many to restore.
    let limit = libc::rlimit {
        rlim_cur: 1024,
        rlim_max: 1024,
    };
    // SAFETY: `limit` lives as long as the call.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let temp = tempfile::tempdir().unwrap();
    let start = std::sync::Barrier::new(JOBS);
    std::thread::scope(|scope| {
        for job in 0..JOBS {
            let (root, start) = (temp.path().join(job.to_string()), &start);
            scope.spawn(move || {
                let workspace = root.join("workspace");
                leave_a_deep_tree(&workspace);
                start.wait();
                for _ in 0..20 {
                    let mut archive = WorkspaceArchive::new(&workspace, Vec::new()).unwrap();
                    assert_eq!(
                        archive.append_declared(&["out".to_owned()]).unwrap(),
                        Kept::Files
                    );
                    let packed = archive.finish().unwrap();
                    // Over what is there, so that it goes down level by level.
                    unpack_into(&packed[..], &workspace).unwrap();
                }
                let file = format!("out/{}/file", ["d"; DEPTH].join("/"));
                assert_eq!(std::fs::read(workspace.join(file)).unwrap(), b"built");
            });
        }
    });
}
