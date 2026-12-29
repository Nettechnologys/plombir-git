//! Canonical mapping between `github.event.*` expressions, runner-owned
//! `CI_EVENT_*` environment variables, and the `$GITHUB_EVENT_PATH`
//! (`event.json`) payload.
//!
//! Kept in `rg-process` so the workflow validator/translator (`rg-ci`), the
//! server's external-runner poll handler (`rg-http`), and both runners
//! (embedded in `rg-ci` and standalone in `rg-runner`) share one authority.
//! Untrusted event strings (PR titles/bodies, commit messages, release names
//! and bodies, head refs) always travel as data in runner-owned variables and
//! JSON, never as raw text pasted into a shell script.

use std::collections::HashMap;

/// Maximum byte length of a long free-text event field (`pull_request.body`,
/// `release.body`, `head_commit.message`) stored in `JobContext.event` and
/// passed in runner environment variables. Keeps `JobContext` (stored in
/// `MEDIUMTEXT` on MySQL) and process environment sizes bounded well below
/// Linux `MAX_ARG_STRLEN`.
pub const MAX_EVENT_TEXT_BYTES: usize = 16_384;

/// Maximum byte length of short single-line event fields (`title`, `name`,
/// `tag_name`, `ref`, `login`, `full_name`).
pub const MAX_EVENT_SHORT_BYTES: usize = 1_024;

/// How an `if:` condition types a `github.event.*` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventFieldKind {
    String,
    Boolean,
    Number,
}

/// One supported `github.event.*` field (beyond `github.event.schedule` and
/// `github.event.inputs.<name>`).
#[derive(Clone, Copy, Debug)]
pub struct EventField {
    /// Expression spelling, e.g. `"github.event.pull_request.title"`.
    pub expression: &'static str,
    /// Runner-owned environment variable name, e.g. `"CI_EVENT_PR_TITLE"`.
    pub env_var: &'static str,
    /// Shell substitution in `run:` scripts, e.g. `"${CI_EVENT_PR_TITLE}"`.
    pub shell_ref: &'static str,
    /// Path into the `$GITHUB_EVENT_PATH` JSON object.
    pub json_path: &'static [&'static str],
    /// Evaluation type in `if:` conditions.
    pub kind: EventFieldKind,
}

/// Every `github.event.*` field answered by both expressions and
/// `$GITHUB_EVENT_PATH`.
pub const EVENT_FIELDS: [EventField; 24] = [
    EventField {
        expression: "github.event.action",
        env_var: "CI_EVENT_ACTION",
        shell_ref: "${CI_EVENT_ACTION}",
        json_path: &["action"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.repository.full_name",
        env_var: "CI_EVENT_REPO_FULL_NAME",
        shell_ref: "${CI_EVENT_REPO_FULL_NAME}",
        json_path: &["repository", "full_name"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.number",
        env_var: "CI_EVENT_PR_NUMBER",
        shell_ref: "${CI_EVENT_PR_NUMBER}",
        json_path: &["pull_request", "number"],
        kind: EventFieldKind::Number,
    },
    EventField {
        expression: "github.event.pull_request.title",
        env_var: "CI_EVENT_PR_TITLE",
        shell_ref: "${CI_EVENT_PR_TITLE}",
        json_path: &["pull_request", "title"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.body",
        env_var: "CI_EVENT_PR_BODY",
        shell_ref: "${CI_EVENT_PR_BODY}",
        json_path: &["pull_request", "body"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.draft",
        env_var: "CI_EVENT_PR_DRAFT",
        shell_ref: "${CI_EVENT_PR_DRAFT}",
        json_path: &["pull_request", "draft"],
        kind: EventFieldKind::Boolean,
    },
    EventField {
        expression: "github.event.pull_request.state",
        env_var: "CI_EVENT_PR_STATE",
        shell_ref: "${CI_EVENT_PR_STATE}",
        json_path: &["pull_request", "state"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.head.ref",
        env_var: "CI_EVENT_PR_HEAD_REF",
        shell_ref: "${CI_EVENT_PR_HEAD_REF}",
        json_path: &["pull_request", "head", "ref"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.head.sha",
        env_var: "CI_EVENT_PR_HEAD_SHA",
        shell_ref: "${CI_EVENT_PR_HEAD_SHA}",
        json_path: &["pull_request", "head", "sha"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.head.repo.full_name",
        env_var: "CI_EVENT_PR_HEAD_REPO_FULL_NAME",
        shell_ref: "${CI_EVENT_PR_HEAD_REPO_FULL_NAME}",
        json_path: &["pull_request", "head", "repo", "full_name"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.base.ref",
        env_var: "CI_EVENT_PR_BASE_REF",
        shell_ref: "${CI_EVENT_PR_BASE_REF}",
        json_path: &["pull_request", "base", "ref"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.base.sha",
        env_var: "CI_EVENT_PR_BASE_SHA",
        shell_ref: "${CI_EVENT_PR_BASE_SHA}",
        json_path: &["pull_request", "base", "sha"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.base.repo.full_name",
        env_var: "CI_EVENT_PR_BASE_REPO_FULL_NAME",
        shell_ref: "${CI_EVENT_PR_BASE_REPO_FULL_NAME}",
        json_path: &["pull_request", "base", "repo", "full_name"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.pull_request.user.login",
        env_var: "CI_EVENT_PR_USER_LOGIN",
        shell_ref: "${CI_EVENT_PR_USER_LOGIN}",
        json_path: &["pull_request", "user", "login"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.head_commit.id",
        env_var: "CI_EVENT_HEAD_COMMIT_ID",
        shell_ref: "${CI_EVENT_HEAD_COMMIT_ID}",
        json_path: &["head_commit", "id"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.head_commit.message",
        env_var: "CI_EVENT_HEAD_COMMIT_MESSAGE",
        shell_ref: "${CI_EVENT_HEAD_COMMIT_MESSAGE}",
        json_path: &["head_commit", "message"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.before",
        env_var: "CI_EVENT_BEFORE",
        shell_ref: "${CI_EVENT_BEFORE}",
        json_path: &["before"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.after",
        env_var: "CI_EVENT_AFTER",
        shell_ref: "${CI_EVENT_AFTER}",
        json_path: &["after"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.ref",
        env_var: "CI_EVENT_REF",
        shell_ref: "${CI_EVENT_REF}",
        json_path: &["ref"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.release.tag_name",
        env_var: "CI_EVENT_RELEASE_TAG_NAME",
        shell_ref: "${CI_EVENT_RELEASE_TAG_NAME}",
        json_path: &["release", "tag_name"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.release.name",
        env_var: "CI_EVENT_RELEASE_NAME",
        shell_ref: "${CI_EVENT_RELEASE_NAME}",
        json_path: &["release", "name"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.release.body",
        env_var: "CI_EVENT_RELEASE_BODY",
        shell_ref: "${CI_EVENT_RELEASE_BODY}",
        json_path: &["release", "body"],
        kind: EventFieldKind::String,
    },
    EventField {
        expression: "github.event.release.draft",
        env_var: "CI_EVENT_RELEASE_DRAFT",
        shell_ref: "${CI_EVENT_RELEASE_DRAFT}",
        json_path: &["release", "draft"],
        kind: EventFieldKind::Boolean,
    },
    EventField {
        expression: "github.event.release.prerelease",
        env_var: "CI_EVENT_RELEASE_PRERELEASE",
        shell_ref: "${CI_EVENT_RELEASE_PRERELEASE}",
        json_path: &["release", "prerelease"],
        kind: EventFieldKind::Boolean,
    },
];

/// Look up an event field by its `github.event.*` expression spelling.
pub fn field_by_expression(expression: &str) -> Option<&'static EventField> {
    EVENT_FIELDS
        .iter()
        .find(|field| field.expression == expression)
}

/// Whether `expression` evaluates as a JSON boolean (or null when empty) in
/// `if:` conditions.
pub fn is_boolean_key(expression: &str) -> bool {
    field_by_expression(expression).is_some_and(|field| field.kind == EventFieldKind::Boolean)
}

/// Whether `expression` evaluates as a JSON number (or null when empty) in
/// `if:` conditions.
pub fn is_number_key(expression: &str) -> bool {
    field_by_expression(expression).is_some_and(|field| field.kind == EventFieldKind::Number)
}

/// Strip NUL bytes (which cannot be passed to child process environments) and
/// truncate `text` to at most `max_bytes` bytes on a valid UTF-8 boundary.
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    let cleaned = if text.contains('\0') {
        std::borrow::Cow::Owned(text.replace('\0', ""))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    if cleaned.len() <= max_bytes {
        return cleaned.into_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

/// Extract a scalar string value at `json_path` from `event`, or `""` when
/// absent or `null`. Strips NUL bytes so event values are always safe for
/// child process environments.
pub fn extract_field(event: &serde_json::Value, json_path: &[&str]) -> String {
    let mut current = event;
    for segment in json_path {
        match current.get(*segment) {
            Some(next) => current = next,
            None => return String::new(),
        }
    }
    match current {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => {
            if s.contains('\0') {
                s.replace('\0', "")
            } else {
                s.clone()
            }
        }
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// Populate every `github.event.*` key in a condition context map from `event`
/// (or empty strings when `event` is `None`).
pub fn insert_condition_entries(
    context: &mut HashMap<String, String>,
    event: Option<&serde_json::Value>,
) {
    for field in &EVENT_FIELDS {
        let value = event
            .map(|payload| extract_field(payload, field.json_path))
            .unwrap_or_default();
        context.insert(field.expression.to_owned(), value);
    }
}

/// Produce the `(CI_EVENT_*, value)` pairs both runners inject into a job's
/// environment from `event` (empty string for absent fields so `${CI_EVENT_*}`
/// never evaluates to unset).
pub fn env_vars_from_event(event: Option<&serde_json::Value>) -> Vec<(&'static str, String)> {
    EVENT_FIELDS
        .iter()
        .map(|field| {
            let value = event
                .map(|payload| extract_field(payload, field.json_path))
                .unwrap_or_default();
            (field.env_var, value)
        })
        .collect()
}

/// Populate `github.event.*` condition entries from a runner environment slice
/// (`step_condition_context`).
pub fn insert_step_condition_entries(
    context: &mut HashMap<String, String>,
    env: &[(String, String)],
) {
    for field in &EVENT_FIELDS {
        let value = env
            .iter()
            .rev()
            .find(|(key, _)| key == field.env_var)
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        context.insert(field.expression.to_owned(), value);
    }
}

/// Primary `github.event.action` from a trigger's `event_action` string
/// (the first comma-separated token, e.g. `"published"` from
/// `"published,created,released"`).
pub fn primary_action(event_action: Option<&str>) -> Option<&str> {
    event_action
        .and_then(|raw| raw.split(',').next())
        .filter(|action| !action.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_fields_extract_scalars_and_handle_missing_or_null() {
        let payload = serde_json::json!({
            "action": "opened",
            "repository": { "full_name": "acme/app" },
            "pull_request": {
                "number": 42,
                "title": "Fix $(id)",
                "body": "Body text",
                "draft": false,
                "state": "open",
                "head": { "ref": "feat/x", "sha": "aaa", "repo": null },
                "base": { "ref": "main", "sha": "bbb", "repo": { "full_name": "acme/app" } },
                "user": { "login": "alice" }
            }
        });
        let vars: HashMap<&str, String> = env_vars_from_event(Some(&payload)).into_iter().collect();
        assert_eq!(vars["CI_EVENT_ACTION"], "opened");
        assert_eq!(vars["CI_EVENT_REPO_FULL_NAME"], "acme/app");
        assert_eq!(vars["CI_EVENT_PR_NUMBER"], "42");
        assert_eq!(vars["CI_EVENT_PR_TITLE"], "Fix $(id)");
        assert_eq!(vars["CI_EVENT_PR_DRAFT"], "false");
        assert_eq!(
            vars["CI_EVENT_PR_HEAD_REPO_FULL_NAME"], "",
            "private fork null head.repo must read empty"
        );
        assert_eq!(vars["CI_EVENT_PR_BASE_REPO_FULL_NAME"], "acme/app");
        assert_eq!(vars["CI_EVENT_PR_USER_LOGIN"], "alice");
        assert_eq!(vars["CI_EVENT_RELEASE_TAG_NAME"], "");
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        let s = "привет";
        assert_eq!(truncate_utf8(s, 5), "пр");
        assert_eq!(truncate_utf8(s, 100), "привет");
    }

    #[test]
    fn nul_bytes_are_stripped_from_event_text_and_env_vars() {
        assert_eq!(truncate_utf8("ab\0cd\0ef", 100), "abcdef");
        assert_eq!(truncate_utf8("ab\0cd\0ef", 4), "abcd");
        let payload = serde_json::json!({
            "head_commit": { "id": "abc\x00123", "message": "fix\0bug" }
        });
        let vars: HashMap<&str, String> = env_vars_from_event(Some(&payload)).into_iter().collect();
        assert_eq!(vars["CI_EVENT_HEAD_COMMIT_ID"], "abc123");
        assert_eq!(vars["CI_EVENT_HEAD_COMMIT_MESSAGE"], "fixbug");
    }
}
