//! What a job leaves in the directories it shares with its runner never takes
//! the runner to a file outside them. Every file here is of the test itself.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use crate::ci_steps::{
    run_job_steps, ActionArchives, ActionFiles, ActionStep, JobRun, JobSupport, Silent, StepSpec,
    StepsImage,
};
use crate::job_directory::system;
use crate::workspace_archive::{unpack_into, WorkspaceArchive};

const MARKER: &str = "MARKER=of-the-machine";

struct Machine {
    root: tempfile::TempDir,
    workspace: PathBuf,
    /// Not the job's: nothing in it may be read or change.
    outside: PathBuf,
    marker: PathBuf,
}

fn machine() -> Machine {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let marker = outside.join("marker");
    std::fs::write(&marker, format!("{MARKER}\n")).unwrap();
    Machine {
        root,
        workspace,
        outside,
        marker,
    }
}

impl Machine {
    fn assert_untouched(&self, what: &str) {
        let left: Vec<_> = std::fs::read_dir(&self.outside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["marker"], "{what}");
        let marker = std::fs::read_to_string(&self.marker).unwrap();
        assert_eq!(marker, format!("{MARKER}\n"), "{what}");
    }
}

fn step(name: &str, run: &str) -> StepSpec {
    StepSpec {
        name: name.into(),
        id: None,
        run: run.into(),
        shell: None,
        working_directory: None,
        env: BTreeMap::new(),
        continue_on_error: false,
        timeout_minutes: None,
        condition: None,
        secrets: BTreeSet::new(),
        action: None,
        reads_env: None,
    }
}

/// Run a job on a thread of its own: a runner that waits for a pipe nobody
/// writes to does not end, and neither would the test.
fn run(
    workspace: &Path,
    steps: Vec<StepSpec>,
    archive: Option<Vec<u8>>,
    container: Option<String>,
) -> JobRun {
    let workspace = workspace.to_path_buf();
    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let env = match std::env::var("PATH") {
            Ok(path) if container.is_none() => vec![("PATH".to_string(), path)],
            _ => Vec::new(),
        };
        let archives = archive.map(OneArchive);
        let limits = crate::docker_job::JobLimits::default();
        let result = runtime.block_on(run_job_steps(
            &steps,
            &env,
            &workspace,
            container.as_deref().map(|name| StepsImage {
                program: std::ffi::OsStr::new("docker"),
                name,
                image: "alpine:3.20",
                limits: &limits,
            }),
            None,
            &crate::log_mask::LogMask::new(&[]),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            JobSupport {
                actions: archives.as_ref().map(|one| one as &dyn ActionArchives),
                ..JobSupport::default()
            },
            &mut Silent,
        ));
        done.send(result).ok();
    });
    ended
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the runner waits for something the job left")
}

struct OneArchive(Vec<u8>);

impl ActionArchives for OneArchive {
    fn fetch<'a>(
        &'a self,
        _key: &'a str,
        into: &'a Path,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move { std::fs::write(into, &self.0).map_err(|error| error.to_string()) })
    }
}

fn archive_of(files: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, body) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, body.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap()
}

/// The files a step hands something on with, by the name the runner gives them.
const HANDED_ON: [&str; 5] = ["env", "path", "summary", "output", "state"];

/// A file command is read as the regular file the runner made. Anything else in
/// its place fails the step, which says what is there.
/// Where a directory was read to is of the handle, and two paths may lead back to
/// the one that is held.
#[test]
fn a_directory_is_read_from_its_beginning_each_time_it_is_found() {
    let machine = machine();
    std::fs::write(machine.workspace.join("file"), b"").unwrap();
    std::fs::create_dir(machine.workspace.join("sub")).unwrap();
    let held = system::Directory::open(&machine.workspace).unwrap();
    for path in [".", "sub/..", "."] {
        let Ok(system::Found::Directory(found)) = held.find(Path::new(path), &[]) else {
            panic!("`{path}` is a directory");
        };
        assert_eq!(found.names().unwrap().len(), 2, "{path}");
    }
}

#[test]
fn a_file_command_is_read_only_from_a_regular_file() {
    let machine = machine();
    let marker = machine.marker.display();
    for file in HANDED_ON {
        for (put, said) in [
            (format!("ln -s '{marker}'"), "is a link"),
            ("mkfifo".to_string(), "is not a regular file"),
            ("mkdir".to_string(), "is not a regular file"),
        ] {
            let log = run(
                &machine.workspace,
                vec![
                    step(
                        "Leave",
                        &format!("cd \"$RUNNER_TEMP\"; rm {file}-1; {put} {file}-1"),
                    ),
                    step("Next", "echo went on"),
                ],
                None,
                None,
            );
            assert_ne!(log.exit_code, 0, "{file}, {put}: {}", log.log);
            assert!(log.log.contains(said), "{file}, {put}: {}", log.log);
            assert!(!log.log.contains(MARKER), "{file}, {put}: {}", log.log);
            machine.assert_untouched(file);
        }
    }
}

/// The runner makes the files of a step anew and writes to nothing that stands
/// in their place: the step fails and names the file.
#[test]
fn the_files_of_a_step_are_made_anew() {
    let machine = machine();
    let marker = machine.marker.display();
    let outside = machine.outside.display();
    let mut names = vec!["step-2.sh".to_string()];
    names.extend(HANDED_ON.map(|file| format!("{file}-2")));
    for name in &names {
        for put in [
            format!("ln -s '{marker}'"),
            format!("ln -s '{outside}/new'"),
            "mkfifo".to_string(),
            "touch".to_string(),
        ] {
            let what = format!("{name}, {put}");
            let result = run(
                &machine.workspace,
                vec![
                    step("Leave", &format!("cd \"$RUNNER_TEMP\"; {put} {name}")),
                    step("Next", "echo went on"),
                ],
                None,
                None,
            );
            machine.assert_untouched(&what);
            assert_ne!(result.exit_code, 0, "{what}: {}", result.log);
            assert!(!result.log.contains("went on\n"), "{what}: {}", result.log);
            assert!(result.log.contains(name), "{what}: {}", result.log);
        }
    }
}

fn step_of_an_action(run: &str) -> StepSpec {
    let mut spec = step("Use", run);
    spec.action = Some(ActionStep {
        files: ActionFiles::Archive {
            key: "a".repeat(64),
        },
        repository: "acme/tool".into(),
        git_ref: "v1".into(),
        using: ActionStep::COMPOSITE.into(),
        entry: String::new(),
        state: "use-1".into(),
    });
    spec
}

/// The files of an action are fetched and unpacked where no step writes.
#[test]
fn the_files_of_an_action_are_not_among_those_of_the_steps() {
    let machine = machine();
    let outside = machine.outside.display();
    let result = run(
        &machine.workspace,
        vec![
            step(
                "Leave",
                &format!("ln -s '{outside}' \"$RUNNER_TEMP/_actions\""),
            ),
            step_of_an_action(
                "case \"$GITHUB_ACTION_PATH\" in \"$RUNNER_TEMP\"/*) exit 3;; esac; \
                 cat \"$GITHUB_ACTION_PATH/said.txt\"",
            ),
        ],
        Some(archive_of(&[("said.txt", "from the action\n")])),
        None,
    );
    machine.assert_untouched("the files of an action");
    assert_eq!(result.exit_code, 0, "{}", result.log);
    assert!(result.log.contains("from the action"), "{}", result.log);
}

/// The steps of an action write beside its files, as `npm ci` in
/// `$GITHUB_ACTION_PATH` does, and its later steps find what they wrote.
const WRITES_BESIDE_ITSELF: [&str; 2] = [
    "cd \"$GITHUB_ACTION_PATH\"; mkdir modules; cat said.txt > modules/copy; echo more >> said.txt",
    "cat \"$GITHUB_ACTION_PATH/modules/copy\" \"$GITHUB_ACTION_PATH/said.txt\"",
];

fn writes_beside_itself(workspace: &Path, container: Option<String>) {
    let result = run(
        workspace,
        WRITES_BESIDE_ITSELF.map(step_of_an_action).into(),
        Some(archive_of(&[("said.txt", "from the action\n")])),
        container,
    );
    assert_eq!(result.exit_code, 0, "{}", result.log);
    assert!(
        result
            .log
            .contains("from the action\nfrom the action\nmore\n"),
        "{}",
        result.log
    );
}

/// Every job has the files as the archive holds them, whatever the one before
/// wrote there.
#[test]
fn an_action_writes_beside_itself() {
    let machine = machine();
    writes_beside_itself(&machine.workspace, None);
    writes_beside_itself(&machine.workspace, None);
}

/// `leave` is what a step does in the directory of the actions, before one is
/// used or after it. The runner puts the files of an action only where there is
/// nothing, once, and goes through no link.
fn the_place_of_an_action_is_taken(machine: &Machine, container: impl Fn(usize) -> Option<String>) {
    let key = "a".repeat(64);
    let outside = machine.outside.display();
    // Beside `$RUNNER_TEMP` on the host, and at its own mount in a container.
    let enter = "cd \"$RUNNER_TEMP/../actions\"";
    let puts = [
        format!("ln -s '{outside}' {key}"),
        format!("ln -s '{outside}/new' {key}"),
        format!("mkdir {key}"),
        format!("touch {key}"),
        format!("mkfifo {key}"),
    ];
    for (number, put) in puts.iter().enumerate() {
        let result = run(
            &machine.workspace,
            vec![
                step("Leave", &format!("{enter}; {put}")),
                step_of_an_action("echo went on"),
            ],
            Some(archive_of(&[("said.txt", "from the action\n")])),
            container(number),
        );
        machine.assert_untouched(put);
        assert_ne!(result.exit_code, 0, "{put}: {}", result.log);
        assert!(!result.log.contains("went on\n"), "{put}: {}", result.log);
        assert!(result.log.contains(&key), "{put}: {}", result.log);
    }

    let result = run(
        &machine.workspace,
        vec![
            step_of_an_action("cat \"$GITHUB_ACTION_PATH/said.txt\""),
            step(
                "Leave",
                &format!("{enter}; rm -r {key}; ln -s '{outside}' {key}"),
            ),
            step_of_an_action("echo again"),
        ],
        Some(archive_of(&[("said.txt", "from the action\n")])),
        container(puts.len()),
    );
    machine.assert_untouched("a link in the place of a used action");
    assert!(result.log.contains("from the action"), "{}", result.log);
}

#[test]
fn an_action_is_put_only_where_there_is_nothing() {
    the_place_of_an_action_is_taken(&machine(), |_| None);
}

/// What an earlier runner left of the job's directory is not the next one's, and
/// nothing of the job's own is left either, whatever the job took away from it.
#[test]
fn the_directory_of_a_job_is_empty_at_its_start_and_gone_at_its_end() {
    let machine = machine();
    let own = machine.root.path().join("workspace.steps");
    std::fs::create_dir_all(own.join("temp/closed")).unwrap();
    std::fs::write(own.join("temp/closed/file"), "left").unwrap();
    symlink(&machine.outside, own.join("temp/link")).unwrap();
    let closed = std::os::unix::fs::PermissionsExt::from_mode(0o500);
    std::fs::set_permissions(own.join("temp/closed"), closed).unwrap();

    let result = run(
        &machine.workspace,
        vec![step(
            "Look",
            "cd \"$RUNNER_TEMP\"; ls -d closed link 2>/dev/null || true; \
             mkdir -p mine/deep; touch mine/deep/file; chmod -R a-w mine",
        )],
        None,
        None,
    );
    assert_eq!(result.exit_code, 0, "{}", result.log);
    assert!(!result.log.contains("closed"), "{}", result.log);
    assert!(!own.exists(), "the directory of the job was left behind");
    machine.assert_untouched("the directory of a job");
}

/// Work that is done again and again for as long as the guard lives, as by a
/// process of the job beside the runner.
struct Repeating {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
fn repeating(mut work: impl FnMut() + Send + 'static) -> Repeating {
    use std::sync::atomic::{AtomicBool, Ordering};

    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            work();
        }
    });
    Repeating {
        stop,
        thread: Some(thread),
    }
}

/// Exchange two names.
#[cfg(target_os = "linux")]
fn exchanging(one: &Path, other: &Path) -> Repeating {
    use std::os::unix::ffi::OsStrExt as _;

    let name = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let (one, other) = (name(one), name(other));
    repeating(move || {
        // SAFETY: both are NUL-terminated and live as long as the call.
        unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                one.as_ptr(),
                libc::AT_FDCWD,
                other.as_ptr(),
                libc::RENAME_EXCHANGE,
            );
        }
    })
}

impl Drop for Repeating {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

#[cfg(target_os = "linux")]
const FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// A cache is put into the workspace between two steps, with the job at work in
/// it: a directory that becomes a link meanwhile leads nowhere else.
#[cfg(target_os = "linux")]
#[test]
fn a_cache_stays_in_a_workspace_that_changes_under_it() {
    let machine = machine();
    let cache = archive_of(&[("out/first", "1"), ("out/second", "2"), ("out/third", "3")]);
    let (out, link) = (
        machine.workspace.join("out"),
        machine.workspace.join("link"),
    );
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("kept"), "").unwrap();
    symlink(&machine.outside, &link).unwrap();
    let _changing = exchanging(&out, &link);
    let begun = std::time::Instant::now();
    while begun.elapsed() < FOR {
        // It may well be refused; it must not land elsewhere.
        unpack_into(cache.as_slice(), &machine.workspace).ok();
        machine.assert_untouched("a cache");
    }
}

/// A directory goes at once, also when what is in it becomes something else
/// meanwhile, or gets something new.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_is_deleted_while_it_changes() {
    /// How many files are made in a directory that is being deleted. Somebody who
    /// never stops is `a_directory_that_never_gets_empty_is_given_up`: here every
    /// one could cost the deletion one of its `MOST_TRIES`, and far more are left.
    const NEW_FILES: usize = 20;

    let machine = machine();
    let own = machine.root.path().join("own");
    let begun = std::time::Instant::now();
    let mut round = 0;
    while begun.elapsed() < FOR {
        round += 1;
        for directory in ["directory/deep", "other", "in/directory/deep", "filled"] {
            std::fs::create_dir_all(own.join(directory)).unwrap();
        }
        for file in [
            "file",
            "directory/deep/file",
            "in/file",
            "in/directory/file",
        ] {
            std::fs::write(own.join(file), "").unwrap();
        }
        symlink(&machine.outside, own.join("link")).unwrap();
        let filled = std::fs::File::open(own.join("filled")).unwrap();
        let mut left = NEW_FILES;
        let _changing = [
            exchanging(&own.join("directory"), &own.join("file")),
            exchanging(&own.join("other"), &own.join("link")),
            exchanging(&own.join("in/directory"), &own.join("in/file")),
            // By what is held: it ends when the directory is gone.
            repeating(move || {
                let held = std::os::fd::AsRawFd::as_raw_fd(&filled);
                if left > 0 {
                    // Only what was not there, or was deleted, counts.
                    let new = std::fs::File::create_new(format!("/proc/self/fd/{held}/new"));
                    left -= usize::from(new.is_ok());
                }
            }),
        ];
        let removed = crate::job_directory::remove(&own);
        assert!(removed.is_ok(), "round {round}: {removed:?}");
        assert!(!own.exists(), "round {round}");
        machine.assert_untouched("a directory that changes");
    }
}

/// Two names that are exchanged all the time do not hold a deletion up: it takes
/// both of them away, and needs none of its many tries for that.
#[cfg(target_os = "linux")]
#[test]
fn exchanged_names_cost_a_deletion_no_tries() {
    const TRIES: usize = 3;

    let machine = machine();
    let own = machine.root.path().join("own");
    let begun = std::time::Instant::now();
    let mut round = 0;
    while begun.elapsed() < FOR {
        round += 1;
        std::fs::create_dir_all(own.join("directory/deep")).unwrap();
        std::fs::create_dir_all(own.join("in/directory")).unwrap();
        for file in ["file", "directory/deep/file", "in/file"] {
            std::fs::write(own.join(file), "").unwrap();
        }
        let _changing = [
            exchanging(&own.join("directory"), &own.join("file")),
            exchanging(&own.join("in/directory"), &own.join("in/file")),
        ];
        let removed = system::remove_tree_within(&own, TRIES, system::is_mount_point);
        assert!(removed.is_ok(), "round {round}: {removed:?}");
    }
}

/// What is mounted in a directory is not the job's: a deletion leaves all of it,
/// deletes what is beside it, and says where it is.
#[test]
fn a_deletion_leaves_what_is_mounted_in_a_directory() {
    let machine = machine();
    for place in ["mounted", "in/mounted", "in/deep/mounted"] {
        let own = machine.root.path().join("own");
        std::fs::create_dir_all(own.join(place).join("deep")).unwrap();
        for file in ["file", "deep/file"] {
            std::fs::write(own.join(place).join(file), "").unwrap();
        }
        // On either side of it, in whatever order they are listed.
        let around = own.join(place).parent().unwrap().to_path_buf();
        for beside in ["a", "b", "y", "z"] {
            std::fs::create_dir_all(around.join(beside).join("deep/deeper")).unwrap();
            std::fs::write(around.join(beside).join("deep/file"), "").unwrap();
            std::fs::write(around.join(format!("{beside}.txt")), "").unwrap();
        }
        let removed = system::remove_tree_within(&own, 3, |_, name, _| Ok(name == "mounted"));
        let error = removed.expect_err(place);
        let left = files_under(&own);
        // What it is in may have been moved up.
        let stays_at = left.last().unwrap().strip_suffix("/file").unwrap();
        assert!(stays_at.ends_with("mounted"), "{left:?}");
        assert_eq!(
            left,
            ["deep/file", "file"].map(|file| format!("{stays_at}/{file}"))
        );
        assert_eq!(error.kind(), std::io::ErrorKind::CrossesDevices);
        let error = error.to_string();
        assert!(error.contains(&format!("`{stays_at}`")), "{error}");
        assert!(error.contains("mount point"), "{error}");
        crate::job_directory::remove(&own).unwrap();
        assert!(!own.exists());
    }
}

/// The files under `directory`, sorted.
fn files_under(directory: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut left = vec![directory.to_path_buf()];
    while let Some(next) = left.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                left.push(entry.path());
            } else {
                let path = entry.path();
                let path = path.strip_prefix(directory).unwrap();
                files.push(path.to_str().unwrap().to_string());
            }
        }
    }
    files.sort();
    files
}

/// Something is mounted between the look at a directory and its opening: what was
/// opened is looked at again, before it is changed in any way.
#[test]
fn a_deletion_leaves_what_is_mounted_while_it_looks() {
    use std::os::unix::fs::PermissionsExt;

    let machine = machine();
    // One that is opened, one that is not without its mode being changed.
    for mode in [0o500, 0o000] {
        let own = machine.root.path().join("own");
        let mounted = own.join("mounted");
        std::fs::create_dir_all(&mounted).unwrap();
        std::fs::write(mounted.join("file"), "").unwrap();
        std::fs::set_permissions(&mounted, PermissionsExt::from_mode(mode)).unwrap();
        let removed = system::remove_tree_within(&own, 3, |_, name, opened| {
            Ok(name == "mounted" && opened.is_some())
        });
        let now = mounted
            .metadata()
            .map(|there| there.permissions().mode() & 0o777);
        assert_eq!(now.ok(), Some(mode), "{removed:?}");
        std::fs::set_permissions(&mounted, PermissionsExt::from_mode(0o700)).unwrap();
        assert!(mounted.join("file").exists());
        assert!(removed.unwrap_err().to_string().contains("`mounted`"));
        crate::job_directory::remove(&own).unwrap();
    }
}

/// `/proc` is mounted on every Linux; a directory somebody makes is not. What was
/// opened is what counts, whatever has the name.
#[cfg(target_os = "linux")]
#[test]
fn a_mount_point_is_told_from_a_directory() {
    use std::ffi::OsStr;
    use std::os::fd::AsFd as _;

    let machine = machine();
    let made = machine.root.path().join("made");
    std::fs::create_dir(&made).unwrap();
    let root = system::Directory::open(Path::new("/")).unwrap();
    let own = system::Directory::open(machine.root.path()).unwrap();
    let (mounted, made) = [Path::new("/proc"), made.as_path()]
        .map(|path| std::fs::File::open(path).unwrap())
        .into();
    for told in [system::is_mount_point, system::is_on_another_device] {
        assert!(told(&root, OsStr::new("proc"), None).unwrap());
        assert!(!told(&own, OsStr::new("made"), None).unwrap());
        assert!(!told(&own, OsStr::new("gone"), None).unwrap());
        assert!(told(&own, OsStr::new("made"), Some(mounted.as_fd())).unwrap());
        assert!(!told(&own, OsStr::new("made"), Some(made.as_fd())).unwrap());
    }
}

/// Somebody takes the owner's right to write away while a name is moved: it is
/// given back, and what has the name need not be a directory.
#[test]
fn a_file_or_a_link_is_moved_out_of_a_directory_that_was_closed() {
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;

    let machine = machine();
    let own = machine.root.path().join("own");
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join("file"), "").unwrap();
    symlink(&machine.outside, own.join("link")).unwrap();
    let top = system::Directory::open(&own).unwrap();
    let mut moved = 0;
    for name in ["file", "link"] {
        std::fs::set_permissions(&own, PermissionsExt::from_mode(0o500)).unwrap();
        let new = system::move_up(
            &top,
            OsStr::new(name),
            &top,
            &mut moved,
            system::is_mount_point,
        );
        let new = new
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .unwrap();
        assert!(own.join(new).symlink_metadata().is_ok(), "{name}");
        assert!(own.join(name).symlink_metadata().is_err(), "{name}");
    }
    machine.assert_untouched("a link that is moved");
}

/// A name is taken away from those who exchange it, so the new one is another,
/// also when the job has given it one of the runner's.
#[test]
fn a_name_is_not_moved_to_itself() {
    use std::ffi::OsStr;

    let machine = machine();
    let own = machine.root.path().join("own");
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join(".1"), "").unwrap();
    let top = system::Directory::open(&own).unwrap();
    let new =
        system::move_up(&top, OsStr::new(".1"), &top, &mut 0, system::is_mount_point).unwrap();
    assert_eq!(new.as_deref(), Some(OsStr::new(".2")));
    assert!(!own.join(".1").exists());
}

/// One that somebody keeps filling is left to them in the end, and goes when they
/// have stopped.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_that_never_gets_empty_is_given_up() {
    use rustix::fs::{mkdirat, openat, Mode, OFlags};
    use std::os::unix::fs::MetadataExt as _;

    /// How many levels there are more than were deleted.
    const AHEAD: usize = 500;

    let machine = machine();
    let own = machine.root.path().join("own");
    std::fs::create_dir(&own).unwrap();
    // A level in a level, each made in the one that is held.
    let mut levels = std::collections::VecDeque::from([std::fs::File::open(&own).unwrap()]);
    let mut deeper = move || {
        if levels.len() > AHEAD {
            // The first is the directory itself, the next is the oldest level.
            if levels[1].metadata().unwrap().nlink() > 0 {
                return;
            }
            levels.remove(1);
        }
        let last = levels.back().unwrap();
        if mkdirat(last, "level", Mode::RWXU).is_ok() {
            let level = openat(last, "level", OFlags::DIRECTORY, Mode::empty());
            levels.extend(level.map(std::fs::File::from));
        }
    };
    for _ in 0..AHEAD {
        deeper();
    }
    let filling = repeating(deeper);

    let (sender, answer) = std::sync::mpsc::channel();
    let path = own.clone();
    std::thread::spawn(move || sender.send(crate::job_directory::remove(&path)));
    let answer = answer
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("it is being deleted still");
    if let Err(error) = answer {
        assert_eq!(error.kind(), std::io::ErrorKind::DirectoryNotEmpty);
    }
    drop(filling);
    crate::job_directory::remove(&own).unwrap();
    assert!(!own.exists());
    machine.assert_untouched("a directory that is filled");
}

/// What is packed out of a workspace that changes is of the workspace too.
#[cfg(target_os = "linux")]
#[test]
fn an_archive_holds_only_the_workspace_while_that_changes() {
    let machine = machine();
    let out = machine.workspace.join("out");
    std::fs::create_dir_all(out.join("deep")).unwrap();
    std::fs::write(out.join("deep/marker"), "of the job").unwrap();
    let link = machine.workspace.join("link");
    symlink(&machine.outside, &link).unwrap();
    let _changing = exchanging(&out.join("deep"), &link);
    let begun = std::time::Instant::now();
    while begun.elapsed() < FOR {
        for declared in ["out", "out/deep", "out/deep/marker"] {
            let mut archive = WorkspaceArchive::new(&machine.workspace, Vec::new()).unwrap();
            archive.append_declared(&[declared.to_owned()]).ok();
            let bytes = archive.finish().unwrap();
            assert!(
                !bytes
                    .windows(MARKER.len())
                    .any(|window| window == MARKER.as_bytes()),
                "{declared}: the archive holds a file from outside the workspace"
            );
        }
    }
}

/// What a cache may do in a workspace: replace files and links, follow a link
/// that stays inside, and bring directories nobody may write to.
#[test]
fn a_cache_is_laid_over_what_the_workspace_holds() {
    use std::os::unix::fs::PermissionsExt;

    let machine = machine();
    let at = |path: &str| machine.workspace.join(path);
    std::fs::create_dir_all(at("real/sub")).unwrap();
    std::fs::write(at("real/sub/old"), "old").unwrap();
    std::fs::write(at("real/sub/same"), "before").unwrap();
    symlink("real", at("linked")).unwrap();
    symlink(&machine.marker, at("real/taken")).unwrap();

    let mut builder = tar::Builder::new(Vec::new());
    let mut add = |path: &str, mode: u32, kind: tar::EntryType, body: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(body.len() as u64);
        header.set_mode(mode);
        header.set_mtime(1_000_000_000);
        builder.append_data(&mut header, path, body).unwrap();
    };
    add("linked/sub", 0o755, tar::EntryType::Directory, b"");
    add("linked/sub/same", 0o640, tar::EntryType::Regular, b"after");
    add("linked/taken", 0o644, tar::EntryType::Regular, b"mine");
    add("modules", 0o555, tar::EntryType::Directory, b"");
    add("modules/a", 0o555, tar::EntryType::Directory, b"");
    add(
        "modules/a/file",
        0o444,
        tar::EntryType::Regular,
        b"read only",
    );
    let cache = builder.into_inner().unwrap();

    unpack_into(cache.as_slice(), &machine.workspace).unwrap();
    let read = |path: &str| std::fs::read_to_string(at(path)).unwrap();
    let mode = |path: &str| std::fs::metadata(at(path)).unwrap().permissions().mode() & 0o777;
    assert_eq!(read("real/sub/old"), "old");
    assert_eq!(read("real/sub/same"), "after");
    assert_eq!(mode("real/sub/same"), 0o640);
    assert_eq!(read("real/taken"), "mine");
    assert!(at("linked").is_symlink());
    assert_eq!(read("modules/a/file"), "read only");
    assert_eq!(
        [mode("modules"), mode("modules/a"), mode("modules/a/file")],
        [0o555, 0o555, 0o444]
    );
    let modified = std::fs::metadata(at("modules/a/file")).unwrap();
    assert_eq!(
        std::os::unix::fs::MetadataExt::mtime(&modified),
        1_000_000_000
    );
    machine.assert_untouched("a cache");
    assert_eq!(
        std::fs::read_dir(machine.root.path()).unwrap().count(),
        2,
        "something was left beside the workspace"
    );
    for path in ["modules", "modules/a"] {
        std::fs::set_permissions(at(path), PermissionsExt::from_mode(0o755)).unwrap();
    }
}

/// In a real container: the steps work as they did, an action writes beside its
/// files, and a link from inside leads nowhere on the machine.
#[test]
#[ignore = "needs a Docker daemon and the alpine:3.20 image"]
fn a_container_shares_only_the_files_of_its_steps() {
    let machine = machine();
    let marker = machine.marker.display();
    let name = |number: usize| {
        Some(format!(
            "plombir-git-directory-test-{}-{number}",
            std::process::id()
        ))
    };
    let result = run(
        &machine.workspace,
        vec![
            step("Say", "echo SAID=hello >> \"$GITHUB_ENV\""),
            step_of_an_action("echo \"$SAID\"; cat \"$GITHUB_ACTION_PATH/said.txt\""),
        ],
        Some(archive_of(&[("said.txt", "from the action\n")])),
        name(1),
    );
    assert_eq!(result.exit_code, 0, "{}", result.log);
    assert!(
        result.log.contains("hello\nfrom the action"),
        "{}",
        result.log
    );
    writes_beside_itself(&machine.workspace, name(2));
    the_place_of_an_action_is_taken(&machine, |number| name(number + 10));

    for (number, leave) in [
        format!("rm summary-1; ln -s '{marker}' summary-1"),
        "rm output-1; mkfifo output-1".to_string(),
        format!("ln -s '{marker}' step-2.sh"),
        format!("ln -s '{marker}' env-2"),
    ]
    .iter()
    .enumerate()
    {
        let result = run(
            &machine.workspace,
            vec![
                step("Leave", &format!("cd \"$RUNNER_TEMP\"; {leave}")),
                step("Next", "echo went on"),
            ],
            None,
            name(number + 20),
        );
        assert_ne!(result.exit_code, 0, "{leave}: {}", result.log);
        assert!(!result.log.contains(MARKER), "{leave}: {}", result.log);
        machine.assert_untouched(leave);
    }
}
