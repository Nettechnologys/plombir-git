//! Cross-backend full-text-search (FTS) SQL dialect helpers.
//!
//! Plombir Git supports three database backends. Each expresses full-text search
//! very differently:
//!
//! | Backend    | FTS mechanism                                  |
//! |-----------|-------------------------------------------------|
//! | SQLite     | FTS5 virtual tables + `MATCH` + `rank` + `snippet()` |
//! | Postgres   | `tsvector` generated column + GIN index + `phraseto_tsquery` + `ts_rank_cd` |
//! | MySQL      | `FULLTEXT` index + `MATCH(... ) AGAINST (... IN BOOLEAN MODE)` |
//!
//! This module centralises the backend-specific SQL fragments so the search
//! service and code indexer stay backend-agnostic. The DDL that *creates* the
//! FTS tables lives in the rg-db migrations (one per backend), mirroring the
//! column layouts assumed here.

use sea_orm::DatabaseBackend;

/// Column sets per FTS table: what a user's query is matched against. MySQL's
/// `MATCH (...)` names them and SQLite's FTS5 column filter confines the query
/// to them; Postgres builds its `tsv` from the same columns.
pub const REPOS_FTS_COLS: &[&str] = &["name", "description"];
pub const ISSUES_FTS_COLS: &[&str] = &["title", "body"];
pub const WIKI_FTS_COLS: &[&str] = &["title", "content"];
pub const CODE_FTS_TABLE: &str = "code_fts";
/// code_fts indexes content + metadata so file/path/language are searchable too.
pub const CODE_FTS_COLS: &[&str] = &["content", "file_path", "file_name", "language"];

/// The most a query may ask for. Every word is one more condition on every row,
/// and nothing a person types into a search box comes near either number.
const MAX_QUERY_CHARS: usize = 1000;
const MAX_QUERY_TERMS: usize = 50;

/// What a query asks for: each word, and each phrase in double quotes, once.
///
/// All of them have to be found, in any order. A quote that is never closed
/// runs to the end, as it does for a qualifier's value.
pub fn search_terms(raw_query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut quoted = false;
    let mut term = String::new();
    let mut close = |term: &mut String| {
        let text = std::mem::take(term);
        let text = text.trim();
        if !text.is_empty() && !terms.iter().any(|known| known == text) {
            terms.push(text.to_string());
        }
    };
    for ch in raw_query.chars() {
        if ch == '"' {
            close(&mut term);
            quoted = !quoted;
        } else if ch.is_whitespace() && !quoted {
            close(&mut term);
        } else {
            term.push(ch);
        }
    }
    close(&mut term);
    terms
}

/// Refuse a query too long to run. For whoever takes one from a request.
pub fn check_query(raw_query: &str) -> anyhow::Result<()> {
    if raw_query.chars().count() > MAX_QUERY_CHARS
        || search_terms(raw_query).len() > MAX_QUERY_TERMS
    {
        return Err(crate::error::invalid_request(format!(
            "a search takes at most {MAX_QUERY_TERMS} words and {MAX_QUERY_CHARS} characters"
        )));
    }
    Ok(())
}

/// The words of a term as a full-text index knows them: `login-page` is two.
fn index_words(term: &str) -> impl Iterator<Item = &str> {
    // A combining mark belongs to the letter before it.
    term.split(|c: char| !(c.is_alphanumeric() || c == '_' || ('\u{300}'..='\u{36f}').contains(&c)))
        .filter(|word| word.chars().any(char::is_alphanumeric))
}

/// SQLite FTS5 phrase-escape: wrap in double quotes and double inner quotes.
pub fn fts_phrase_escape(query: &str) -> String {
    let escaped = query.replace('"', "\"\"");
    format!("\"{}\"", escaped)
}

/// A full-text condition and ranking, each with the values it binds, in the
/// order of its placeholders.
#[derive(Debug, Default, PartialEq)]
pub struct FtsMatch {
    /// Empty when nothing is asked for.
    pub predicate: String,
    pub values: Vec<String>,
    /// A whole `ORDER BY` clause, or empty.
    pub order: String,
    pub order_values: Vec<String>,
}

/// Words InnoDB leaves out of a `FULLTEXT` index: its built-in stopword list,
/// and every word shorter or longer than these many characters.
const MYSQL_STOPWORDS: &[&str] = &[
    "a", "about", "an", "are", "as", "at", "be", "by", "com", "de", "en", "for", "from", "how",
    "i", "in", "is", "it", "la", "of", "on", "or", "that", "the", "this", "to", "was", "what",
    "when", "where", "who", "will", "with", "und", "www",
];
const MYSQL_WORD_CHARS: std::ops::RangeInclusive<usize> = 3..=84;

fn mysql_indexes(word: &str) -> bool {
    MYSQL_WORD_CHARS.contains(&word.chars().count())
        && !MYSQL_STOPWORDS.contains(&word.to_lowercase().as_str())
}

/// The condition that a row holds every term of `raw_query` ([`search_terms`]),
/// and the ranking of those that do.
///
/// One meaning on three databases that each have their own for a bare query
/// string: FTS5 would take it for a phrase and MySQL for any of the words.
///
/// * `table`   — the FTS table name (e.g. `"repos_fts"`).
/// * `columns` — the text columns the query is matched against.
/// * `raw_query` — the user's search text (not yet escaped).
pub fn fts_match(
    backend: DatabaseBackend,
    table: &str,
    columns: &[&str],
    raw_query: &str,
) -> FtsMatch {
    let asked = search_terms(raw_query);
    if asked.is_empty() {
        return FtsMatch::default();
    }
    // `++` between two words says nothing a full-text index could answer.
    let terms: Vec<&str> = asked
        .iter()
        .map(String::as_str)
        .filter(|term| index_words(term).next().is_some())
        .collect();
    let nothing = || FtsMatch {
        predicate: "1 = 0".to_string(),
        ..Default::default()
    };
    if terms.is_empty() {
        return nothing();
    }
    match backend {
        // The query is confined to `columns`. An FTS5 table indexes every
        // column it declares, and `code_fts` declares `repo_id` among them:
        // an unfiltered `MATCH '"41"'` matched the key of every row of
        // repository 41, so a search for `41` inside it returned all of its
        // files (card_9ca44c148b8f).
        DatabaseBackend::Sqlite => {
            let phrases: Vec<String> = terms.iter().map(|term| fts_phrase_escape(term)).collect();
            FtsMatch {
                predicate: format!("{table} MATCH ?"),
                values: vec![format!(
                    "{{{}}} : ({})",
                    columns.join(" "),
                    phrases.join(" AND ")
                )],
                order: "ORDER BY rank".to_string(),
                order_values: Vec::new(),
            }
        }
        // The parser that filled `tsv` keeps `src/login.rs` or `v1.2` as one
        // word, and splits others. A term is looked for both ways: as written,
        // which finds the same thing written, and as its words in a row.
        DatabaseBackend::Postgres => {
            let mut values = Vec::new();
            let query = terms
                .iter()
                .map(|term| {
                    let words = index_words(term)
                        .flat_map(|word| word.split('_'))
                        .filter(|word| !word.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                    values.push(term.to_string());
                    if words == *term {
                        return "phraseto_tsquery('simple', ?)".to_string();
                    }
                    values.push(words);
                    "(phraseto_tsquery('simple', ?) || phraseto_tsquery('simple', ?))".to_string()
                })
                .collect::<Vec<_>>()
                .join(" && ");
            FtsMatch {
                predicate: format!("{table}.tsv @@ ({query})"),
                order: format!("ORDER BY ts_rank_cd({table}.tsv, ({query})) DESC"),
                order_values: values.clone(),
                values,
            }
        }
        // Asked for a word it does not index, MySQL finds nothing. Such a word
        // is looked for in the text itself, beside those the index knows.
        DatabaseBackend::MySql => {
            let cols = columns
                .iter()
                .map(|column| format!("{table}.{column}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut indexed = Vec::new();
            let mut patterns = Vec::new();
            for term in &terms {
                let words: Vec<&str> = index_words(term).collect();
                if words.iter().all(|word| mysql_indexes(word)) {
                    indexed.push(match words.as_slice() {
                        [word] => format!("+{word}"),
                        words => format!("+\"{}\"", words.join(" ")),
                    });
                    continue;
                }
                indexed.extend(
                    words
                        .iter()
                        .filter(|word| mysql_indexes(word))
                        .map(|word| format!("+{word}")),
                );
                // Letters, digits and `_` only, so nothing here to escape.
                patterns.push(format!(r"\b{}\b", words.join(r"\W+")));
            }
            if indexed.is_empty() {
                // The text of every file of every repository is too much to
                // read for the sake of `is`.
                if table == CODE_FTS_TABLE {
                    return nothing();
                }
                return FtsMatch {
                    predicate: vec![format!("CONCAT_WS(' ', {cols}) REGEXP ?"); patterns.len()]
                        .join(" AND "),
                    values: patterns,
                    ..Default::default()
                };
            }
            let mut predicate = format!("MATCH({cols}) AGAINST (? IN BOOLEAN MODE)");
            for _ in &patterns {
                predicate.push_str(&format!(" AND CONCAT_WS(' ', {cols}) REGEXP ?"));
            }
            let query = indexed.join(" ");
            FtsMatch {
                predicate,
                order: format!("ORDER BY MATCH({cols}) AGAINST (? IN BOOLEAN MODE) DESC"),
                order_values: vec![query.clone()],
                values: std::iter::once(query).chain(patterns).collect(),
            }
        }
        _ => unreachable!("no other database is supported"),
    }
}

/// The condition that `column` contains `text`, whatever the case of either,
/// and the value it binds. Every character of `text` stands for itself.
pub fn contains_text(backend: DatabaseBackend, column: &str, text: &str) -> (String, String) {
    match backend {
        // SQLite's own `LOWER` and `LIKE` know the case of ASCII letters alone.
        // `GLOB` compares characters, so each is offered in both of its cases.
        DatabaseBackend::Sqlite => (
            format!("{column} GLOB ?"),
            format!("*{}*", text.chars().map(glob_any_case).collect::<String>()),
        ),
        DatabaseBackend::Postgres => (
            format!("POSITION(LOWER(?) IN LOWER({column})) > 0"),
            text.to_string(),
        ),
        DatabaseBackend::MySql => (
            format!("LOCATE(LOWER(?), LOWER({column})) > 0"),
            text.to_string(),
        ),
        _ => unreachable!("no other database is supported"),
    }
}

/// A `GLOB` pattern for one character in either case.
fn glob_any_case(ch: char) -> String {
    let mut cases = vec![ch];
    // `ß` in capitals is two letters, which no single character matches.
    for other in [
        ch.to_lowercase().collect::<Vec<_>>(),
        ch.to_uppercase().collect::<Vec<_>>(),
    ] {
        if let [other] = other[..] {
            if !cases.contains(&other) {
                cases.push(other);
            }
        }
    }
    if cases.len() == 1 && !matches!(ch, '*' | '?' | '[') {
        return ch.to_string();
    }
    format!("[{}]", cases.iter().collect::<String>())
}

/// SELECT expression for a highlighted snippet of `content` in code search.
///
/// * SQLite uses FTS5 `snippet()` (HTML-bold markers): twenty words. A word has
///   no end of its own, and in a file made by a tool it may be the whole file,
///   so the snippet has one.
/// * Postgres / MySQL return a plain substring — no HTML highlight. The caller
///   stores the result in the `snippet` field. `has_query` should be `false`
///   when there is no FTS predicate (e.g. empty query): the snippet is then the
///   beginning of the file on SQLite too.
pub fn code_fts_snippet_expr(backend: DatabaseBackend, table: &str, has_query: bool) -> String {
    match backend {
        DatabaseBackend::Sqlite if has_query => {
            format!("SUBSTR(snippet({table}, 3, '<b>', '</b>', '...', 20), 1, 2000)")
        }
        DatabaseBackend::Sqlite => format!("SUBSTR({table}.content, 1, 200)"),
        DatabaseBackend::Postgres | DatabaseBackend::MySql => {
            format!("SUBSTRING({table}.content, 1, 200)")
        }
        _ => unreachable!("no other database is supported"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_fts_columns_are_qualified_to_avoid_join_ambiguity() {
        let found = fts_match(
            DatabaseBackend::MySql,
            "issues_fts",
            ISSUES_FTS_COLS,
            "needle",
        );
        assert!(found
            .predicate
            .contains("issues_fts.title, issues_fts.body"));
        assert!(found.order.contains("issues_fts.title, issues_fts.body"));
        assert!(found.predicate.ends_with("AGAINST (? IN BOOLEAN MODE)"));
        assert!(found.order.ends_with("AGAINST (? IN BOOLEAN MODE) DESC"));
        assert_eq!(found.values, ["+needle"]);
        assert_eq!(found.order_values, ["+needle"]);
    }

    #[test]
    fn a_query_is_its_words_and_its_quoted_phrases() {
        assert_eq!(search_terms("login  crash login"), ["login", "crash"]);
        assert_eq!(
            search_terms(r#"crash "login page" ab"c d"#),
            ["crash", "login page", "ab", "c d"]
        );
        assert!(search_terms(r#" "" " " "#).is_empty());
    }

    /// Every placeholder has its value, on every backend and in every branch.
    #[test]
    fn a_condition_binds_as_many_values_as_it_names() {
        for backend in [
            DatabaseBackend::Sqlite,
            DatabaseBackend::Postgres,
            DatabaseBackend::MySql,
        ] {
            for query in [
                "login crash",
                r#""login page" snake_case src/login.rs"#,
                "is login",
                r#"is "to be" go"#,
                "++",
                "",
            ] {
                for (table, columns) in
                    [("issues_fts", ISSUES_FTS_COLS), ("code_fts", CODE_FTS_COLS)]
                {
                    let found = fts_match(backend, table, columns, query);
                    assert_eq!(
                        found.predicate.matches('?').count(),
                        found.values.len(),
                        "{backend:?} {query:?}: {found:?}"
                    );
                    assert_eq!(
                        found.order.matches('?').count(),
                        found.order_values.len(),
                        "{backend:?} {query:?}: {found:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn mysql_reads_the_text_for_the_words_it_does_not_index() {
        let found = |table, query| fts_match(DatabaseBackend::MySql, table, &["body"], query);
        let short = found("issues_fts", r#"login "form is""#);
        assert_eq!(short.values, ["+login +form", r"\bform\W+is\b"]);
        let only_short = found("issues_fts", "is");
        assert_eq!(only_short.values, [r"\bis\b"]);
        assert!(only_short.order.is_empty());
        assert_eq!(found("code_fts", "is").predicate, "1 = 0");
        assert_eq!(found("code_fts", "login-page").values, ["+\"login page\""]);
    }

    #[test]
    fn a_glob_takes_both_cases_and_no_wildcard() {
        let (_, pattern) = contains_text(DatabaseBackend::Sqlite, "title", "Ив*[?]1");
        assert_eq!(pattern, "*[Ии][вВ][*][[][?]]1*");
    }
}
