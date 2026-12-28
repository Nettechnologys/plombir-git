//! Source guard: the timeline of a pull request is written in exactly one place.
//!
//! A row of `pr_events` names its repository, and MySQL locks what a new row names.
//! Written in a transaction that already holds the pull request or something of it,
//! it met the deletion of that pull request, which holds the repository and waits for
//! the pull request. Six transactions did (W24OR-R2).
//!
//! `pr_event_ops` takes either a connection or a `RepositoryTransaction`, which there
//! is no way to begin without the repository, so the next writer cannot get the order
//! wrong either. That holds as long as nobody goes round it, and this file is what
//! sees to that.

use std::fs;

use crate::common::source_scan::{
    crate_relative, production_rust_code_only, rust_files, test_item_ranges, workspace_crates,
};

/// The module that writes the table.
const WRITER: &str = "rg-db/src/ops/pr_event_ops.rs";

/// Whether `code`, without its white space, writes the timeline or prepares to under
/// another name.
fn writes_events(code: &str) -> bool {
    const ANY: [&str; 5] = [
        "Entity::insert",
        "Entity::update",
        "ActiveModel",
        "Entityas",
        "{",
    ];
    code.match_indices("pr_event::").any(|(at, name)| {
        let before = code[..at].chars().next_back();
        let whole = !before.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let after = &code[at + name.len()..];
        whole && ANY.iter().any(|write| after.starts_with(write))
    })
}

/// Whether a line of `source` that ships is an SQL statement that adds an event.
fn writes_events_in_sql(source: &str) -> bool {
    let tests = test_item_ranges(source);
    source.lines().enumerate().any(|(index, line)| {
        let line = line.trim_start().to_ascii_lowercase();
        !line.starts_with("//")
            && !tests.iter().any(|range| range.contains(&(index + 1)))
            && line.contains("insert into pr_events")
    })
}

fn squeezed(code: &str) -> String {
    code.split_whitespace().collect()
}

#[test]
fn only_pr_event_ops_writes_the_timeline() {
    let mut offenders = Vec::new();
    let mut seen = 0;
    for entry in fs::read_dir(workspace_crates()).expect("read crates/") {
        let src = entry.expect("dir entry").path().join("src");
        // A migration writes any table, and none of the application's runs beside it.
        if !src.is_dir() || src.to_string_lossy().contains("rg-db-migration") {
            continue;
        }
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        for file in files {
            let name = crate_relative(&file);
            let source = fs::read_to_string(&file).expect("read source");
            seen += 1;
            let code = squeezed(&production_rust_code_only(&source));
            if name != WRITER && (writes_events(&code) || writes_events_in_sql(&source)) {
                offenders.push(name);
            }
        }
    }
    assert!(seen > 200, "only {seen} files were read");
    assert!(
        offenders.is_empty(),
        "an event is written by `{WRITER}` alone, which holds the repository: {offenders:?}"
    );
}

/// The type is the guard, so what makes it one is said here.
#[test]
fn an_event_is_written_on_a_connection_or_with_the_repository() {
    let read = |file: &str| {
        let source = fs::read_to_string(workspace_crates().join(file)).expect("read source");
        squeezed(&production_rust_code_only(&source))
    };
    let writer = read(WRITER);
    for signature in [
        "pubasyncfnrecord(db:&DatabaseConnection,",
        "pubasyncfnrecord_in(transaction:&RepositoryTransaction,",
    ] {
        assert!(
            writer.contains(signature),
            "`{WRITER}` has no `{signature}`"
        );
    }
    assert!(writes_events(&writer), "the scan does not see the writer");

    // One way to make it, and it takes the repository.
    let locks = read("rg-db/src/namespace_locks.rs");
    let begin = locks
        .split_once("pubasyncfnbegin(")
        .and_then(|(_, rest)| rest.split_once("Ok(Self{"))
        .expect("`RepositoryTransaction::begin`")
        .0;
    assert!(begin.contains("administration_ops::lock_repository("));
    assert_eq!(locks.matches("Ok(Self{").count(), 1);
    for other in [
        "Ok(RepositoryTransaction{",
        "->RepositoryTransaction{",
        "DerefMut",
    ] {
        assert!(!locks.contains(other), "another way to make one: `{other}`");
    }
}

#[test]
fn the_scan_knows_a_write_from_a_read() {
    for write in [
        "pr_event::ActiveModel{",
        "entities::pr_event::Entity::insert(row)",
        "usecrate::entities::pr_event::{self,ActiveModel}",
    ] {
        assert!(writes_events(write), "{write}");
    }
    for read in [
        "pr_event::Entity::find()",
        "pr_event::Model",
        "agent_pr_event::ActiveModel{",
    ] {
        assert!(!writes_events(read), "{read}");
    }
    assert!(writes_events_in_sql("    \"INSERT INTO pr_events (id)\""));
}
