//! Source guard: a runner's row goes in exactly one place.
//!
//! A runner may take a job until the moment its row is deleted or marked
//! `offline`, so whoever does that has to look at its jobs once more in the same
//! transaction. The removal and the stop learned it (W14H-R1); the deletion of a
//! repository, which deletes its runners too, did not (W14H-R3), and the start of
//! a job wrote the status without a condition and brought a stopped runner back
//! (W14H-R2). `runner_ops::runners_go` is the one place now, and this file is what
//! sends the next one there.
//!
//! The entity is `pub`, so there is nothing to make private. What the guard cannot
//! see is a write that does not name the table: `delete` of a loaded row, or a
//! foreign key that cascades.

use std::fs;

use crate::common::source_scan::{
    crate_relative, functions, production_rust_code_only, rust_files, test_item_ranges,
    workspace_crates,
};

/// The module that writes the table.
const WRITER: &str = "rg-db/src/ops/runner_ops.rs";

/// The one function that deletes a runner or marks it `offline`.
const GOES: &str = "runners_go";

/// The functions that write a status, and the condition each of them has to name.
const STATUS_WRITERS: [(&str, &str); 4] = [
    ("mark_busy_runner_online", "Column::Status.eq(\"busy\")"),
    (
        "mark_polling_runner_online",
        "Column::Status.eq(\"offline\")",
    ),
    (
        "mark_starting_runner_busy",
        "Column::Status.ne(\"offline\")",
    ),
    (GOES, "took_no_more("),
];

/// Code without its white space, so a line break in a call hides nothing.
fn squeezed(code: &str) -> String {
    code.split_whitespace().collect()
}

/// Whether `code`, squeezed, writes the table of runners or prepares to under
/// another name.
fn writes_runners(code: &str) -> bool {
    const ANY: [&str; 6] = [
        "Entity::delete",
        "Entity::update",
        "Entity::insert",
        "ActiveModel",
        "Entityas",
        "{",
    ];
    code.match_indices("runner::").any(|(at, name)| {
        let before = code[..at].chars().next_back();
        let whole = !before.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let after = &code[at + name.len()..];
        whole && ANY.iter().any(|write| after.starts_with(write))
    })
}

/// Whether a line of `source` that ships is an SQL statement that writes the table.
fn writes_runners_in_sql(source: &str) -> bool {
    let tests = test_item_ranges(source);
    source.lines().enumerate().any(|(index, line)| {
        let line = line.trim_start().to_ascii_lowercase();
        !line.starts_with("//")
            && !tests.iter().any(|range| range.contains(&(index + 1)))
            && [
                "update runners",
                "delete from runners",
                "insert into runners",
            ]
            .iter()
            .any(|statement| line.contains(statement))
    })
}

#[test]
fn only_runner_ops_writes_the_table_of_runners() {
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
            if name != WRITER && (writes_runners(&code) || writes_runners_in_sql(&source)) {
                offenders.push(name);
            }
        }
    }
    assert!(seen > 200, "only {seen} files were read");
    assert!(
        offenders.is_empty(),
        "a runner's row is written in `{WRITER}` alone; one that goes, by `{GOES}`: {offenders:?}"
    );
}

#[test]
fn a_runner_goes_in_one_function_that_looks_at_its_jobs_again() {
    let source = fs::read_to_string(workspace_crates().join(WRITER)).expect("read the writer");
    let mut deletes = Vec::new();
    let mut statuses = Vec::new();
    for function in functions(&source) {
        let code = squeezed(&production_rust_code_only(&function.body));
        if code.contains("RunnerEntity::delete") {
            deletes.push(function.name.clone());
        }
        if code.contains(".col_expr(Column::Status,") {
            statuses.push((function.name.clone(), squeezed(&function.body)));
        }
    }
    assert_eq!(deletes, [GOES]);
    statuses.sort();
    let names: Vec<&str> = statuses.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, STATUS_WRITERS.map(|(name, _)| name));
    for ((name, body), (_, condition)) in statuses.iter().zip(STATUS_WRITERS) {
        assert!(
            body.contains(condition),
            "`{name}` does not ask `{condition}`"
        );
    }
}

#[test]
fn the_guard_sees_a_write_however_it_is_spelled() {
    for write in [
        "runner::Entity::delete_many().exec(tx)",
        "crate::entities::runner::Entity\n    ::update_many()",
        "runner::ActiveModel { id: Set(1) }",
        "use rg_db::entities::runner::Entity as Machines;",
        "use rg_db::entities::runner::{Column, Entity};",
    ] {
        assert!(writes_runners(&squeezed(write)), "{write}");
    }
    for read in [
        "runner::Entity::find_by_id(1)",
        "runner::Column::RepoId.eq(id)",
        "embedded_runner::ActiveModel { }",
        "use rg_db::entities::runner;",
    ] {
        assert!(!writes_runners(&squeezed(read)), "{read}");
    }
    assert!(writes_runners_in_sql("db.execute(\"DELETE FROM runners\")"));
    assert!(!writes_runners_in_sql("// DELETE FROM runners"));
}
