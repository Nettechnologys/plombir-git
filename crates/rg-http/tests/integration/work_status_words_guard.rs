//! card_c2076fd0dc4b: a status is compared with a word that its table can hold.
//!
//! A pipeline, a stage and a job are `canceled`; a step, a delivery and the run of an
//! agent are `cancelled`. Compared with the word of another table, a status is never
//! equal, and nothing says so: the notice that a pipeline has started went out for a
//! canceled one.
//!
//! Read here is what is compared where it is named: `job.status == "…"`, a `match` or
//! `matches!` of it, and a filter on `pipeline_job::Column::Status`. A status that was
//! put into a variable of another name first is not seen.

use std::ops::Range;

use rg_db::ops::{pipeline_ops::ACTIVE_WORK_STATUSES, pipeline_step_ops::STEP_STATUSES};

use crate::common::source_scan::{
    crate_relative, is_ident_char, production_rust_code_only, rust_files, workspace_crates,
};

/// How a pipeline, a stage or a job ends. `failure` is from servers before
/// `m20261226_000010`.
const ENDED: [&str; 6] = [
    "success", "failed", "failure", "error", "canceled", "skipped",
];

/// What becomes of a notice on its way out.
const DELIVERY: [&str; 6] = [
    "queued",
    "inflight",
    "sent",
    "failed",
    "cancelled",
    "unavailable",
];

/// The words the status of `of` can be, by the name of the variable or the entity.
fn words(of: &str) -> Option<Vec<&'static str>> {
    match of {
        "pipeline" | "stage" | "job" | "pipeline_stage" | "pipeline_job" => {
            Some([&ACTIVE_WORK_STATUSES[..], &ENDED].concat())
        }
        "step" | "pipeline_job_step" => Some(STEP_STATUSES.to_vec()),
        "delivery" => Some(DELIVERY.to_vec()),
        _ => None,
    }
}

/// The text between the bracket at `open` and the one that closes it.
fn inside(code: &str, open: usize) -> Range<usize> {
    let mut depth = 0;
    for (at, c) in code[open..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return open + 1..open + at;
        }
    }
    open..open
}

/// The patterns of the arms of a `match` whose block is `block`.
fn patterns(code: &str, block: Range<usize>) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut at = block.start;
    while let Some(arrow) = code[at..block.end].find("=>") {
        found.push(at..at + arrow);
        at += arrow + 2;
        let mut depth = 0;
        for (i, c) in code[at..block.end].char_indices() {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {}
            }
            let goes_on = |rest: &str| {
                let rest = rest.trim_start();
                rest.starts_with("else") || rest.starts_with('.') || rest.starts_with('?')
            };
            if depth == 0 && (c == ',' || c == '}' && !goes_on(&code[at + i + 1..])) {
                at += i + 1;
                break;
            }
        }
    }
    found
}

/// The literals in `part` of `source`; `code` is `source` without them.
fn literals(source: &str, part: Range<usize>) -> Vec<String> {
    let between = source[part].split('"').skip(1).step_by(2);
    between.map(str::to_string).collect()
}

fn skip_blank(code: &str, at: usize) -> usize {
    at + (code[at..].len() - code[at..].trim_start().len())
}

/// What each status in `source` is compared with: the line, whose it is and the words.
fn compared(source: &str) -> Vec<(usize, String, Vec<String>)> {
    let code = production_rust_code_only(source);
    assert_eq!(code.len(), source.len());
    let mut found = Vec::new();
    let mut add = |at: usize, of: &str, words: Vec<String>| {
        let line = source[..at].matches('\n').count() + 1;
        found.push((line, of.to_string(), words));
    };
    for (at, name) in code.match_indices(".status") {
        let end = at + name.len();
        if code[end..].starts_with(is_ident_char) {
            continue;
        }
        let start = code[..at]
            .rfind(|c: char| !is_ident_char(c) && c != '.')
            .map_or(0, |before| before + 1);
        let of = code[start..at].rsplit('.').next().unwrap();
        let before = code[..start].trim_end_matches(|c: char| c == '&' || c.is_whitespace());
        let mut next = skip_blank(&code, end);
        for call in [".as_str()", ".as_ref()"] {
            if code[next..].starts_with(call) {
                next = skip_blank(&code, next + call.len());
            }
        }
        if code[next..].starts_with("==") || code[next..].starts_with("!=") {
            let value = next + 2;
            let value = value + (source[value..].len() - source[value..].trim_start().len());
            if source[value..].starts_with('"') {
                let ends = source[value + 1..].find('"').unwrap();
                add(at, of, literals(source, value..value + ends + 2));
            }
        } else if code[next..].starts_with('{') && before.ends_with("match") {
            for pattern in patterns(&code, inside(&code, next)) {
                add(pattern.start, of, literals(source, pattern));
            }
        } else if code[next..].starts_with(',') && before.ends_with("matches!(") {
            let all = inside(&code, before.len() - 1);
            add(at, of, literals(source, next..all.end));
        }
    }
    for (at, name) in code.match_indices("::Column::Status") {
        let start = code[..at]
            .rfind(|c: char| !is_ident_char(c))
            .map_or(0, |before| before + 1);
        let next = skip_blank(&code, at + name.len());
        let filters = [".eq(", ".ne(", ".is_in(", ".is_not_in("];
        let filter = filters.iter().find(|it| code[next..].starts_with(**it));
        let value = filter.map(|it| next + it.len() - 1).or_else(|| {
            let value = skip_blank(&code, next + code[next..].starts_with(',') as usize);
            let set = "Expr::value(";
            code[value..]
                .starts_with(set)
                .then_some(value + set.len() - 1)
        });
        if let Some(open) = value {
            add(at, &code[start..at], literals(source, inside(&code, open)));
        }
    }
    found
}

/// The comparisons in `source` that can never hold, or whose table is not known.
fn wrong(source: &str) -> Vec<String> {
    let mut wrong = Vec::new();
    for (line, of, with) in compared(source) {
        let known = words(&of);
        for word in with {
            match &known {
                Some(known) if !known.contains(&word.as_str()) => {
                    wrong.push(format!("{line}: `{of}` is never \"{word}\""));
                }
                None if matches!(word.as_str(), "canceled" | "cancelled") => wrong.push(format!(
                    "{line}: whose status is `{of}.status`, compared with \"{word}\"?"
                )),
                _ => {}
            }
        }
    }
    wrong
}

#[test]
fn a_status_is_compared_with_a_word_that_it_can_be() {
    let mut files = Vec::new();
    rust_files(&workspace_crates(), &mut files);
    let (mut seen, mut all) = (0, Vec::new());
    for file in files {
        let name = crate_relative(&file);
        // A file of tests, and what a migration found once.
        if !name.contains("/src/") || name.ends_with("_tests.rs") || name.contains("/migrations/") {
            continue;
        }
        let source = std::fs::read_to_string(&file).unwrap();
        let known = compared(&source);
        seen += known.iter().filter(|it| words(&it.1).is_some()).count();
        all.extend(wrong(&source).into_iter().map(|it| format!("{name}:{it}")));
    }
    assert!(
        all.is_empty(),
        "a pipeline, a stage and a job are `canceled`; a step, a delivery and the run of \
         an agent are `cancelled`:\n{}",
        all.join("\n")
    );
    assert!(
        seen > 60,
        "only {seen} comparisons found: the scan is broken"
    );
}

#[test]
fn a_word_of_another_table_is_seen_in_each_form() {
    let wrong_of = |code: &str| wrong(&format!("fn f() {{\n    {code}\n}}\n")).len();
    for code in [
        r#"if pipeline.status != "cancelled" {}"#,
        r#"if held.job.status.as_str() == "cancelled" {}"#,
        r#"if step.status == "canceled" {}"#,
        r#"q.filter(delivery::Column::Status.eq("canceled"))"#,
        "if stage\n        .status\n        == \"cancelled\" {}",
        r#"match job.status.as_str() { "success" => {} "failed" | "cancelled" => {} _ => {} }"#,
        r#"matches!(job.status.as_str(), "failed" | "cancelled")"#,
        r#"q.filter(pipeline_job::Column::Status.is_in(["running", "cancelled"]))"#,
        r#"q.filter(pipeline::Column::Status.ne("cancelled"))"#,
        r#"q.col_expr(pipeline_stage::Column::Status, Expr::value("cancelled"))"#,
        // Whose it is has to be known for these two words.
        r#"if row.status == "canceled" {}"#,
    ] {
        assert_eq!(wrong_of(code), 1, "{code}");
    }
    for code in [
        r#"if pipeline.status == "canceled" || step.status == "cancelled" {}"#,
        r#"match job.status.as_str() { "canceled" => say("cancelled"), _ => {} }"#,
        r#"// job.status == "cancelled""#,
        r#"let said = "job.status == cancelled";"#,
        r#"if delivery.status == "queued" {}"#,
        r#"match job.status.as_str() { "failed" => if x { 1 } else { say("no") }, _ => 2 }"#,
    ] {
        assert_eq!(wrong_of(code), 0, "{code}: {:?}", wrong(code));
    }
}
