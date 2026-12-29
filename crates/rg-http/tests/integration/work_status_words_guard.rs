//! card_c2076fd0dc4b: a status is compared with a word that its table can hold.
//!
//! A pipeline, a stage and a job are `canceled`; a step, a delivery and the run of an
//! agent are `cancelled`. Compared with the word of another table, a status is never
//! equal, and nothing says so: the notice that a pipeline has started went out for a
//! canceled one.
//!
//! Read here is what is compared where it is named: `job.status == "…"` either way round,
//! a `match` or `matches!` of it, a list that `contains` it, and a filter on
//! `pipeline_job::Column::Status`; and what is written to it, in an `ActiveModel` or a
//! column. Whose it is says the type a variable was declared with, and else its name. Not
//! seen is a status that was put into a variable of another name first, or handed to a
//! function.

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

/// What becomes of the run of an agent.
const RUN: [&str; 7] = [
    "queued",
    "running",
    "asked",
    "succeeded",
    "failed",
    "timed_out",
    "cancelled",
];

/// The words the status of `of` can be, by the name of the variable or the entity:
/// `job`, `next_job`, or the `j` of a closure.
fn words(of: &str) -> Option<Vec<&'static str>> {
    match of.rsplit('_').next().unwrap() {
        "pipeline" | "stage" | "job" | "p" | "s" | "j" => {
            Some([&ACTIVE_WORK_STATUSES[..], &ENDED].concat())
        }
        "step" => Some(STEP_STATUSES.to_vec()),
        "delivery" => Some(DELIVERY.to_vec()),
        "run" => Some(RUN.to_vec()),
        _ => None,
    }
}

/// The entity a variable `of` is a row of at `at`, if the function says so: with its type,
/// or by naming the rows of no other entity.
fn declared<'a>(code: &'a str, at: usize, of: &str) -> Option<&'a str> {
    // Not one that is written inside of it, before `at`.
    let function = code[..at]
        .rmatch_indices("fn ")
        .map(|(function, _)| function)
        .find(|function| {
            let body = code[*function..at].find('{');
            body.is_none_or(|body| inside(code, function + body).end >= at)
        })
        .unwrap_or(0);
    let mut named: Vec<&str> = ["::ActiveModel", "::Model"]
        .iter()
        .flat_map(|rows| code[function..at].match_indices(rows))
        .map(|(i, _)| path_before(code, function + i).rsplit("::").next().unwrap())
        .collect();
    named.sort_unstable();
    named.dedup();
    let only = (named.len() == 1 && words(of).is_none()).then(|| named[0]);
    let it = format!("{of}:");
    let declared = code[function..at].rmatch_indices(&it).find_map(|(i, _)| {
        let start = function + i;
        if code[..start].ends_with(is_ident_char) || code[start + it.len()..].starts_with(':') {
            return None;
        }
        let mut rest = code[start + it.len()..at].trim_start();
        for before in ["&", "mut "] {
            rest = rest.strip_prefix(before).unwrap_or(rest);
        }
        let end = rest.find(|c: char| !is_ident_char(c) && c != ':')?;
        Some(&rest[..end])
    });
    declared.and_then(entity).or(only)
}

/// `pipeline` for `entities::pipeline::Model`.
fn entity(path: &str) -> Option<&str> {
    let of = ["::ActiveModel", "::Model"]
        .iter()
        .find_map(|it| path.strip_suffix(it))?;
    of.rsplit("::").next()
}

/// The path that ends where `at` is.
fn path_before(code: &str, at: usize) -> &str {
    let code = code[..at].trim_end();
    let start = code.rfind(|c: char| !is_ident_char(c) && c != ':');
    &code[start.map_or(0, |before| before + 1)..]
}

/// The bracket that the one at `close` closes.
fn opening(code: &str, close: usize) -> Option<usize> {
    let mut depth = 0;
    for (at, c) in code[..=close].char_indices().rev() {
        match c {
            ')' | ']' | '}' => depth += 1,
            '(' | '[' | '{' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(at);
        }
    }
    None
}

/// The brace that `at` is in.
fn around(code: &str, at: usize) -> Option<usize> {
    let mut depth = 0;
    for (at, c) in code[..at].char_indices().rev() {
        match c {
            ')' | ']' | '}' => depth += 1,
            '(' | '[' | '{' if depth == 0 => return (c == '{').then_some(at),
            '(' | '[' | '{' => depth -= 1,
            _ => {}
        }
    }
    None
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
    let (mut found, mut open, mut escaped) = (Vec::new(), None::<String>, false);
    for c in source[part].chars() {
        match &mut open {
            None if c == '"' => open = Some(String::new()),
            None => {}
            Some(_) if c == '"' && !escaped => found.extend(open.take()),
            Some(word) => {
                word.push(c);
                escaped = c == '\\' && !escaped;
            }
        }
    }
    found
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
        let of = declared(&code, at, of).unwrap_or(of);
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
                if let Some(ends) = source[value + 1..].find('"') {
                    add(at, of, literals(source, value..value + ends + 2));
                }
            }
        } else if code[next..].starts_with("= Set(") {
            let open = next + "= Set".len();
            add(at, of, literals(source, inside(&code, open)));
        } else if before.ends_with("==") || before.ends_with("!=") {
            let value = source[..before.len() - 2].trim_end();
            let word = value.strip_suffix('"');
            if let Some((_, word)) = word.and_then(|word| word.rsplit_once('"')) {
                add(at, of, vec![word.to_string()]);
            }
        } else if let Some(list) = before.strip_suffix(".contains(") {
            let list = list.trim_end();
            let open = list.ends_with(']').then(|| opening(&code, list.len() - 1));
            if let Some(open) = open.flatten() {
                add(at, of, literals(source, open..list.len()));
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
    // `pipeline::ActiveModel { status: Set("…".into()), .. }`
    for (at, name) in code.match_indices("status: Set(") {
        let of = around(&code, at).and_then(|brace| entity(path_before(&code, brace)));
        if let Some(of) = of.filter(|_| !code[..at].ends_with(is_ident_char)) {
            add(at, of, literals(source, inside(&code, at + name.len() - 1)));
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
        r#"if "cancelled" == pipeline.status {}"#,
        r#"if ["failed", "cancelled"].contains(&pipeline.status.as_str()) {}"#,
        r#"if current_pipeline.status == "cancelled" {}"#,
        r#"rows.iter().any(|p| p.status == "cancelled")"#,
        r#"if run.status == "canceled" {}"#,
        r#"q.filter(agent_run::Column::Status.eq("canceled"))"#,
        r#"q.filter(notification_delivery::Column::Status.eq("canceled"))"#,
        r#"pipeline::ActiveModel { id: Set(1), status: Set("cancelled".into()) }"#,
        r#"let mut row: delivery::ActiveModel = it.into(); row.status = Set("canceled".into());"#,
        r#"let row: &entities::pipeline_job::Model = it; if row.status == "cancelled" {}"#,
        r#"let job: &pipeline_job_step::Model = it; if job.status == "canceled" {}"#,
        r#"let rows: Vec<delivery::ActiveModel> = it; for mut row in rows { row.status = Set("canceled".into()); }"#,
        r#"let row: &pipeline_job::Model = it; fn inner() {} if row.status == "succeeded" {}"#,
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
        r#"if run.status == "cancelled" || "timed_out" == agent_run.status {}"#,
        r#"let row: agent_run::ActiveModel = it; row.status = Set("cancelled".into());"#,
        r#"if ["canceled", "skipped"].contains(&next_pipeline.status.as_str()) {}"#,
        r#"notification_delivery::ActiveModel { status: Set("cancelled".into()) }"#,
        r#"match job.status.as_str() { "failed" => if x { 1 } else { say("no") }, _ => 2 }"#,
    ] {
        assert_eq!(wrong_of(code), 0, "{code}: {:?}", wrong(code));
    }
    let list = r#""a \" b" | "c""#;
    assert_eq!(literals(list, 0..list.len()), [r#"a \" b"#, "c"]);
}
