//! Safe, deliberately small evaluator for CI `if` expressions.
//!
//! Two scopes read the same grammar. A **job** condition is evaluated once:
//! against the event when the pipeline graph is written, or — for a job that
//! lists `needs:` — once its stage is reached, when it may also read what the
//! needed jobs left. The status functions answer for the jobs it needs and the
//! jobs those need ([`JobStatus`]), so `if: failure()` runs it after one of
//! them failed; for a job that needs none nobody failed
//! ([`JobStatus::NOTHING_NEEDED`]). A **step** condition is
//! evaluated by the runner between two steps, so the status functions answer
//! for the steps that ran before it — `success()`, `failure()`, `always()`,
//! `cancelled()`. In either scope a condition that names none of them means
//! `success() && <condition>`, as on GitHub. The runner is either this process
//! or an external one, which is why the evaluator lives below both.
//!
//! A string literal is single-quoted and a quote inside it is doubled
//! (`'it''s'`), as on GitHub; a backslash is an ordinary character.
//!
//! What a value is worth in a comparison, a cast or a function follows
//! "Evaluate expressions in workflows and actions" of GitHub's documentation.

use anyhow::{bail, Context, Result};
use std::cmp::Ordering;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    /// A matrix value of a job stored before its type was: `true` may be the
    /// boolean or the text, and is read as whichever the condition asks for.
    Untyped(String),
    /// What `fromJSON` gives.
    List(Vec<Value>),
    /// What a filter gives (`needs.*.result`): a list whose elements an index
    /// or a property behind it is asked of, each by itself.
    Filtered(Vec<Value>),
    Object(Vec<(String, Value)>),
    /// The value of a name while a condition is only checked, and whatever
    /// depends on it.
    Unknown,
}
impl Value {
    fn truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(value) => *value,
            Self::Number(value) => *value != 0.0 && !value.is_nan(),
            Self::String(value) => !value.is_empty(),
            Self::Untyped(value) => !value.is_empty() && value != "false",
            Self::List(_) | Self::Filtered(_) | Self::Object(_) | Self::Unknown => true,
        }
    }
    fn text(&self) -> String {
        match self {
            Self::Null | Self::Unknown => String::new(),
            Self::Bool(value) => value.to_string(),
            Self::Number(value) => number_text(*value),
            Self::String(value) | Self::Untyped(value) => value.clone(),
            // GitHub converts neither, and its runner says so with these words.
            Self::List(_) | Self::Filtered(_) => "Array".to_owned(),
            Self::Object(_) => "Object".to_owned(),
        }
    }
    fn is_collection(&self) -> bool {
        matches!(self, Self::List(_) | Self::Filtered(_) | Self::Object(_))
    }
    /// As GitHub casts it to compare it with a value of another type; `NaN`,
    /// which equals nothing, for a text that is no number.
    fn number(&self) -> f64 {
        match self {
            Self::Null => 0.0,
            Self::Bool(value) => f64::from(*value),
            Self::Number(value) => *value,
            Self::String(value) | Self::Untyped(value) => read_number(value),
            Self::List(_) | Self::Filtered(_) | Self::Object(_) | Self::Unknown => f64::NAN,
        }
    }
    /// `Some(true)` for one that counts as true, `None` for one nobody knows.
    fn known(&self) -> Option<bool> {
        (*self != Self::Unknown).then(|| self.truthy())
    }
    /// The property or the element `index` of a collection; anything else has
    /// none. What it is not is dropped, and nothing is copied.
    fn at(self, index: &Value) -> Option<Value> {
        match self {
            Self::Object(mut entries) if !index.is_collection() => {
                let name = index.text();
                let at = entries
                    .iter()
                    .position(|(key, _)| *key == name)
                    .or_else(|| entries.iter().position(|(key, _)| same_name(key, &name)))?;
                Some(entries.swap_remove(at).1)
            }
            Self::List(items) => {
                // Its whole part, as on GitHub.
                let at = index.number();
                (at >= 0.0)
                    .then(|| items.into_iter().nth(at as usize))
                    .flatten()
            }
            Self::Filtered(items) => Some(Self::Filtered(
                items
                    .into_iter()
                    .filter_map(|item| item.at(index))
                    .collect(),
            )),
            _ => None,
        }
    }
    /// What `.*` gives of a value: the elements of a list, the values of an
    /// object, nothing of anything else.
    fn members(self) -> Vec<Value> {
        match self {
            Self::List(items) => items,
            Self::Filtered(items) => items.into_iter().flat_map(Self::members).collect(),
            Self::Object(entries) => entries.into_iter().map(|(_, value)| value).collect(),
            _ => Vec::new(),
        }
    }
}

/// What `fromJSON` reads. An object keeps the order it is written in, which that of
/// a [`serde_json::Value`] does not; of a key that is there twice the last one
/// counts.
impl<'de> serde::Deserialize<'de> for Value {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Read;

        impl<'de> serde::de::Visitor<'de> for Read {
            type Value = Value;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON")
            }

            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
                Ok(Value::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
                Ok(Value::Number(value as f64))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
                Ok(Value::Number(value as f64))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
                Ok(Value::Number(value))
            }

            fn visit_str<E>(self, value: &str) -> Result<Value, E> {
                Ok(Value::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> Result<Value, E> {
                Ok(Value::String(value))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut items: A,
            ) -> Result<Value, A::Error> {
                let mut list = Vec::new();
                while let Some(item) = items.next_element()? {
                    list.push(item);
                }
                Ok(Value::List(list))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut entries: A,
            ) -> Result<Value, A::Error> {
                let mut object = indexmap::IndexMap::<String, Value>::new();
                while let Some((key, value)) = entries.next_entry()? {
                    object.insert(key, value);
                }
                Ok(Value::Object(object.into_iter().collect()))
            }
        }

        deserializer.deserialize_any(Read)
    }
}

impl From<Value> for serde_json::Value {
    fn from(value: Value) -> Self {
        /// Up to here every whole number is itself in 64 bits of floating point.
        const EXACT: f64 = 9_007_199_254_740_992.0;
        match value {
            Value::Null | Value::Unknown => Self::Null,
            Value::Bool(value) => Self::Bool(value),
            // `20`, not `20.0`: it becomes a text, and the text a name.
            Value::Number(value) if value.fract() == 0.0 && value.abs() <= EXACT => {
                Self::from(value as i64)
            }
            Value::Number(value) => Self::from(value),
            Value::String(value) | Value::Untyped(value) => Self::String(value),
            Value::List(items) | Value::Filtered(items) => {
                Self::Array(items.into_iter().map(Self::from).collect())
            }
            Value::Object(entries) => Self::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, Self::from(value)))
                    .collect(),
            ),
        }
    }
}

/// A text as a number: what a literal may spell, and what a text is cast to.
fn read_number(text: &str) -> f64 {
    let text = text.trim();
    // 32 bits, as GitHub reads them: `0xffffffff` is -1.
    let in_base = |digits: &str, base: u32| match digits.chars().all(|digit| digit.is_digit(base)) {
        true => u32::from_str_radix(digits, base).map_or(f64::NAN, |bits| f64::from(bits as i32)),
        false => f64::NAN,
    };
    match text {
        "" => 0.0,
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ => match (text.strip_prefix("0x"), text.strip_prefix("0o")) {
            (Some(digits), _) => in_base(digits, 16),
            (_, Some(digits)) => in_base(digits, 8),
            // `inf` and `nan` are numbers to Rust alone.
            _ if text.contains(|ch: char| ch.is_ascii_alphabetic() && !matches!(ch, 'e' | 'E')) => {
                f64::NAN
            }
            _ => text.parse().unwrap_or(f64::NAN),
        },
    }
}

/// A number as text: 15 significant digits, with an exponent for a very large
/// or a very small one.
fn number_text(value: f64) -> String {
    if !value.is_finite() {
        let spelled = if value.is_nan() { "NaN" } else { "Infinity" };
        return format!("{}{spelled}", if value < 0.0 { "-" } else { "" });
    }
    let rounded = format!("{value:.14e}");
    let (digits, exponent) = rounded.split_once('e').unwrap_or((&rounded, "0"));
    let exponent = exponent.parse::<i32>().unwrap_or_default();
    let trimmed = |digits: &str| match digits.contains('.') {
        true => digits
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned(),
        false => digits.to_owned(),
    };
    if (-4..15).contains(&exponent) {
        let decimals = usize::try_from(14 - exponent).unwrap_or_default();
        trimmed(&format!("{value:.decimals$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}E{sign}{:02}", trimmed(digits), exponent.abs())
    }
}

/// `text` as GitHub compares it: case is ignored in any alphabet, letter by
/// letter — a letter whose capital is several (`ß`) is only itself, and so is
/// one beyond ASCII whose capital is not (`ı`).
fn without_case(text: &str) -> String {
    text.chars().map(capital).collect()
}

fn capital(ch: char) -> char {
    let mut upper = ch.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(single), None) if ch.is_ascii() || !single.is_ascii() => single,
        _ => ch,
    }
}

/// Whether two texts are one [`without_case`], read no further than to where
/// they differ.
fn same_text(left: &str, right: &str) -> bool {
    left.chars().map(capital).eq(right.chars().map(capital))
}

/// `==` of two values: texts as texts, and two of different types as numbers,
/// so that `true == 'true'` is false.
fn same(left: &Value, right: &Value) -> bool {
    is_one_of(left, std::slice::from_ref(right))
}

/// Whether `wanted` is the [`same`] as one of `items`. It is cast to a number
/// once, however many items there are.
fn is_one_of(wanted: &Value, items: &[Value]) -> bool {
    let mut number = None;
    items.iter().any(|item| {
        same_as(wanted, item, || {
            *number.get_or_insert_with(|| wanted.number())
        })
    })
}

fn same_as(left: &Value, right: &Value, left_number: impl FnOnce() -> f64) -> bool {
    use Value::{Bool, Filtered, List, Null, Number, Object, String, Untyped};
    match (left, right) {
        // Only the same instance would do, and none is read twice.
        (List(_) | Filtered(_) | Object(_), _) | (_, List(_) | Filtered(_) | Object(_)) => false,
        (Bool(left), Bool(right)) => left == right,
        (Bool(bool), Untyped(text)) | (Untyped(text), Bool(bool)) => {
            same_text(text, if *bool { "true" } else { "false" })
        }
        (String(left) | Untyped(left), String(right) | Untyped(right)) => same_text(left, right),
        (Null | Bool(_) | Number(_) | String(_) | Untyped(_) | Value::Unknown, _) => {
            left_number() == right.number()
        }
    }
}

/// How two values are ordered by `<` and the rest; `None` for two of which
/// neither is less, not even equal: a text that is no number beside a number.
fn order(left: &Value, right: &Value) -> Option<Ordering> {
    let is_text = |value: &Value| matches!(value, Value::String(_) | Value::Untyped(_));
    if is_text(left) && is_text(right) {
        let (left, right) = (without_case(&left.text()), without_case(&right.text()));
        return Some(left.encode_utf16().cmp(right.encode_utf16()));
    }
    left.number().partial_cmp(&right.number())
}

/// Whether two names of a context are one: outputs, steps, jobs and matrix
/// keys are told apart without their case, as on GitHub.
pub fn same_name(left: &str, right: &str) -> bool {
    same_text(left, right)
}

/// The entry of a condition's context that says what the matrix value `key`
/// is — `boolean`, `number` or `string` — beside the `matrix.<key>` that holds
/// its text. No condition can spell it. A job stored before there were such
/// entries has none, and its values are read as [`Value::Untyped`].
pub fn matrix_type_entry(key: &str) -> String {
    format!("matrix.{key}:type")
}

/// Why a condition that is false would be true if a matrix value had no type,
/// as none had once; `None` when the types are not what makes it false.
///
/// `holds` evaluates the condition in a context. The answer is a line for the
/// log of what the condition kept from running: `matrix.on == 'true'` with
/// `on: [true]` is false on GitHub, and nothing else would say why.
pub fn matrix_type_hint(
    condition: &str,
    context: &HashMap<String, String>,
    holds: impl Fn(&HashMap<String, String>) -> Result<bool>,
) -> Option<String> {
    let is_type = |name: &str| name.starts_with("matrix.") && name.ends_with(":type");
    if !context.keys().any(|name| is_type(name)) {
        return None;
    }
    let mut untyped = context.clone();
    untyped.retain(|name, _| !is_type(name));
    if !holds(&untyped).ok()? {
        return None;
    }
    let mut read = std::collections::BTreeSet::new();
    for token in unwrap_expression(condition).and_then(tokenize).ok()? {
        let Token::Ident(name) = token else { continue };
        if !name.starts_with("matrix.") {
            continue;
        }
        read.insert(match lookup(context, &name)? {
            Value::Bool(true) => format!(
                "`{name}` is the boolean true and not the text 'true': write `{name}` or \
                 `{name} == true`"
            ),
            Value::Bool(false) => format!(
                "`{name}` is the boolean false and not the text 'false': write `!{name}` or \
                 `{name} == false`"
            ),
            Value::Number(value) => format!(
                "`{name}` is the number {}{}",
                number_text(value),
                if value == 0.0 {
                    ", which counts as false"
                } else {
                    ""
                }
            ),
            value => {
                let text = value.text();
                if !matches!(text.as_str(), "true" | "false") {
                    continue;
                }
                format!(
                    "`{name}` is the text '{text}' and not the boolean: write `{name} == '{text}'`"
                )
            }
        });
    }
    let read = read.into_iter().collect::<Vec<_>>();
    (!read.is_empty()).then(|| {
        format!(
            "A matrix value has the type the workflow gives it, as on GitHub: {}.\n",
            read.join("; ")
        )
    })
}

/// The matrix value `text` as the type a [`matrix_type_entry`] names.
fn matrix_value(text: &str, kind: Option<&str>) -> Value {
    match kind {
        Some("boolean") => Value::Bool(text == "true"),
        Some("number") => Value::Number(read_number(text)),
        Some(_) => Value::String(text.to_owned()),
        None => Value::Untyped(text.to_owned()),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Ident(String),
    String(String),
    Bool(bool),
    Number(f64),
    Null,
    /// `.name.*` after a `)` or a `]`, whole.
    Path(String),
    LBracket,
    RBracket,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Not,
    LParen,
    RParen,
    Comma,
    End,
}

/// The `github.*` names an `if:` condition may read.
///
/// The list is public and enumerable because it is one of *three* places that
/// have to agree: this validator decides whether a condition is accepted at all,
/// and two separate context builders decide what it evaluates to —
/// `gitea_actions::actions_condition_context` for step conditions at conversion
/// time and `job_condition_context` for job conditions at graph-write time. A
/// name present here and missing from a builder evaluates to the empty string,
/// which a comparison reports as a plain `false` — a silently wrong answer, not
/// an error. `every_condition_key_the_validator_accepts_is_answered_by_both_contexts`
/// holds the three together.
/// `github.ref_name` of a ref: a branch or tag by its short name, any other
/// ref — `refs/pull/<n>/head` — as it is.
///
/// One answer for every reader — the three condition contexts, both runners'
/// `CI_REF_NAME` and the `GITHUB_REF_NAME` a JavaScript action reads — so the
/// name cannot mean one thing in an `if:` and another in a `run:`.
pub fn ref_name_short(reference: &str) -> &str {
    reference
        .strip_prefix("refs/heads/")
        .or_else(|| reference.strip_prefix("refs/tags/"))
        .unwrap_or(reference)
}

pub const GITHUB_CONTEXT_KEYS: [&str; 33] = [
    "github.ref",
    "github.ref_name",
    "github.event_name",
    "github.sha",
    "github.repository",
    "github.repository_owner",
    // The `- cron:` entry of a `schedule` run; the empty string otherwise.
    "github.event.schedule",
    // The source and target branch of a `pull_request` run, by short name;
    // the empty string for every other event, as on GitHub.
    "github.head_ref",
    "github.base_ref",
    // `github.event.*` payload fields (see `crate::event_context::EVENT_FIELDS`).
    "github.event.action",
    "github.event.repository.full_name",
    "github.event.pull_request.number",
    "github.event.pull_request.title",
    "github.event.pull_request.body",
    "github.event.pull_request.draft",
    "github.event.pull_request.state",
    "github.event.pull_request.head.ref",
    "github.event.pull_request.head.sha",
    "github.event.pull_request.head.repo.full_name",
    "github.event.pull_request.base.ref",
    "github.event.pull_request.base.sha",
    "github.event.pull_request.base.repo.full_name",
    "github.event.pull_request.user.login",
    "github.event.head_commit.id",
    "github.event.head_commit.message",
    "github.event.before",
    "github.event.after",
    "github.event.ref",
    "github.event.release.tag_name",
    "github.event.release.name",
    "github.event.release.body",
    "github.event.release.draft",
    "github.event.release.prerelease",
];

/// What the status functions of a step condition answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepStatus {
    /// An earlier step failed and did not continue on error.
    pub failed: bool,
    /// The job was canceled while it ran.
    pub cancelled: bool,
}

/// What the status functions of a job's condition answer, once the jobs it
/// needs have finished.
///
/// They speak for every job it needs and every job those need in turn, as on
/// GitHub: `notify: needs: test, if: failure()` runs when `build`, which `test`
/// needs, failed — `test` itself was skipped, never run. `cancelled()` is
/// `false`: a job is decided only while its pipeline is live, and a canceled
/// one runs nothing more.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobStatus {
    /// One of those jobs failed.
    pub any_failed: bool,
    /// Every one of them succeeded — none failed, was canceled or skipped.
    pub all_succeeded: bool,
}

impl JobStatus {
    /// Of a job that needs no other: as on GitHub, `success()` and `always()`
    /// are true there, `failure()` and `cancelled()` false.
    pub const NOTHING_NEEDED: Self = Self {
        any_failed: false,
        all_succeeded: true,
    };
}

/// Whose status the status functions of a condition answer for.
#[derive(Clone, Copy, Debug)]
enum Status {
    Step(StepStatus),
    Job(JobStatus),
}

/// The status functions, lower-cased, as a condition names them.
const STATUS_FUNCTIONS: [&str; 4] = ["success", "failure", "always", "cancelled"];

/// The names a condition may read, whatever its scope.
fn known_context_name(name: &str) -> bool {
    GITHUB_CONTEXT_KEYS.contains(&name)
        || name.strip_prefix("env.").is_some_and(valid_context_key)
        || name.strip_prefix("matrix.").is_some_and(valid_matrix_key)
}

/// A matrix key may carry `-` as well — `node-version` is the common one —
/// since it is a label, and only its derived `MATRIX_*` has to be a variable
/// name.
fn valid_matrix_key(key: &str) -> bool {
    key.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

/// Accept the condition of a job that needs no other, or name what it cannot
/// read.
pub fn validate_condition(input: &str) -> Result<()> {
    validate_with(
        input,
        |name| known_context_name(name).then_some(Value::Unknown),
        Some(Status::Job(JobStatus::NOTHING_NEEDED)),
    )
}

/// [`validate_condition`] for a job that lists `needs:`: it may read what the
/// needed jobs left — `needs.<job>.outputs.<name>` and `needs.<job>.result` —
/// because such a job is decided only once they have finished. Not `steps.*`: a job's `if:` is
/// read before any of its steps run. Whether each one names a job this one
/// needs is the workflow reader's question.
///
/// `cancelled()` is refused unless it is negated: a canceled pipeline runs
/// nothing more, so a job asking to run after a cancellation would never run.
/// `!cancelled()` — GitHub's "after success or failure" — is honoured.
pub fn validate_job_condition(input: &str) -> Result<()> {
    validate_with(
        input,
        |name| (known_context_name(name) || needs_key(name)).then_some(Value::Unknown),
        Some(Status::Job(JobStatus::default())),
    )?;
    let tokens = tokenize(unwrap_expression(input)?)?;
    for (index, token) in tokens.iter().enumerate() {
        let calls_cancelled = matches!(token, Token::Ident(name) if name.eq_ignore_ascii_case("cancelled"))
            && tokens.get(index + 1) == Some(&Token::LParen);
        let negated = index > 0 && tokens[index - 1] == Token::Not;
        if calls_cancelled && !negated {
            bail!(
                "cancelled() asks for the job to run after its pipeline was canceled, and a \
                 canceled pipeline runs nothing more; `!cancelled()` is honoured"
            );
        }
    }
    Ok(())
}

/// The status functions a condition calls, lower-cased, outside its quoted
/// strings. Empty for one that does not parse; the validator is what refuses
/// that.
pub fn status_functions(input: &str) -> std::collections::BTreeSet<String> {
    let Ok(tokens) = unwrap_expression(input).and_then(tokenize) else {
        return Default::default();
    };
    tokens
        .windows(2)
        .filter_map(|pair| match pair {
            [Token::Ident(name), Token::LParen] => {
                let lower = name.to_ascii_lowercase();
                STATUS_FUNCTIONS.contains(&lower.as_str()).then_some(lower)
            }
            _ => None,
        })
        .collect()
}

/// Whether a job condition may be true after a job it needs failed — it calls
/// a status function other than `success()`. Such a job is still decided when
/// an earlier stage failed, rather than skipped with the rest.
pub fn runs_after_failure(input: &str) -> bool {
    status_functions(input)
        .iter()
        .any(|function| function != "success")
}

/// Why a runner below [`crate::ci_steps::BUILT_IN_CONDITIONS_PROTOCOL`] may
/// answer the `if:` of a step otherwise than [`evaluate_step_condition`] does.
///
/// Empty only for a condition both answer the same whatever its names hold: a
/// comparison this cannot tell the types of counts as one that differs. A line
/// too many costs a glance at the log, and one too few a deploy nobody expected.
pub fn answered_otherwise_before(input: &str) -> Vec<&'static str> {
    match differences(input) {
        Some(found) => found.into_iter().collect(),
        None => vec!["it may be read in another way"],
    }
}

/// Whether a runner below [`crate::ci_steps::BUILT_IN_CONDITIONS_PROTOCOL`] can
/// read the `if:` of a step at all: it knows no number, no `null`, no `<`, no
/// filter, no index and no function but `contains()`, `startsWith()`,
/// `endsWith()` and those of the status, and a step with another fails.
pub fn readable_before(input: &str) -> bool {
    differences(input).is_some()
}

/// The names a condition reads, outside its quoted strings.
pub fn names(input: &str) -> Vec<String> {
    let tokens = unwrap_expression(input)
        .and_then(tokenize)
        .unwrap_or_default();
    tokens
        .into_iter()
        .filter_map(|token| match token {
            Token::Ident(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// `None` for a condition in a language older runners do not know.
fn differences(input: &str) -> Option<std::collections::BTreeSet<&'static str>> {
    // Neither asks an absent one, and one that is no condition stops the job on
    // either.
    let tokens = unwrap_expression(input).and_then(tokenize);
    let Some(tokens) = tokens.ok().filter(|tokens| tokens[..] != [Token::End]) else {
        return Some(Default::default());
    };
    let mut reader = Differences {
        tokens: &tokens,
        position: 0,
        depth: 0,
        found: Default::default(),
    };
    reader.either()?;
    (reader.peek() == &Token::End).then_some(reader.found)
}

/// What a part of a condition may be, and what it says where that is known.
#[derive(Default)]
struct Kind<'a> {
    boolean: bool,
    text: bool,
    literal: Option<&'a str>,
}
impl Kind<'_> {
    fn boolean() -> Self {
        Self {
            boolean: true,
            ..Self::default()
        }
    }
    /// Whether it is a text none of whose characters is `is_a_letter`.
    fn is_without(&self, is_a_letter: fn(char) -> bool) -> bool {
        self.literal
            .is_some_and(|text| !text.chars().any(is_a_letter))
    }
}

/// Reads a condition for what its parts are, not for what they say, and keeps
/// where an older evaluator differs. `None` for what it does not know.
struct Differences<'a> {
    tokens: &'a [Token],
    position: usize,
    depth: usize,
    found: std::collections::BTreeSet<&'static str>,
}
impl<'a> Differences<'a> {
    fn peek(&self) -> &'a Token {
        self.tokens.get(self.position).unwrap_or(&Token::End)
    }
    fn take(&mut self) -> &'a Token {
        let token = self.peek();
        self.position += 1;
        token
    }
    /// `&&` and `||` alike give one of their operands.
    fn either(&mut self) -> Option<Kind<'a>> {
        let mut kind = self.comparison()?;
        while matches!(self.peek(), Token::And | Token::Or) {
            self.take();
            let other = self.comparison()?;
            kind = Kind {
                boolean: kind.boolean || other.boolean,
                text: kind.text || other.text,
                literal: None,
            };
        }
        Some(kind)
    }
    fn comparison(&mut self) -> Option<Kind<'a>> {
        let left = self.operand()?;
        if !matches!(self.peek(), Token::Eq | Token::Ne) {
            return Some(left);
        }
        self.take();
        let right = self.operand()?;
        if left.boolean && right.text || left.text && right.boolean {
            self.found.insert(
                "true and false are compared with a text by their spelling, so that true equals \
                 'true' and false does not equal ''",
            );
        }
        // Beside a text without such letters, one with them is never equal.
        let foreign = |ch: char| !ch.is_ascii() && ch.is_alphabetic();
        if left.text && right.text && !left.is_without(foreign) && !right.is_without(foreign) {
            self.found
                .insert("== and != tell a letter beyond a-z from its capital");
        }
        Some(Kind::boolean())
    }
    fn operand(&mut self) -> Option<Kind<'a>> {
        if self.depth >= MAX_NESTING {
            return None;
        }
        self.depth += 1;
        let kind = match self.take() {
            Token::Not => self.operand().map(|_| Kind::boolean()),
            Token::Bool(_) => Some(Kind::boolean()),
            Token::String(text) => Some(Kind {
                text: true,
                literal: Some(text),
                ..Kind::default()
            }),
            Token::LParen => self
                .either()
                .filter(|_| matches!(self.take(), Token::RParen)),
            Token::Ident(name) if self.peek() == &Token::LParen => self.function(name),
            Token::Ident(name) if is_filter(name) => None,
            Token::Ident(name) => {
                let of_the_matrix = name.starts_with("matrix.");
                if of_the_matrix {
                    self.found
                        .insert("a matrix value that is false counts as true");
                }
                Some(Kind {
                    boolean: of_the_matrix,
                    text: true,
                    literal: None,
                })
            }
            _ => None,
        };
        self.depth -= 1;
        kind
    }
    fn function(&mut self, name: &str) -> Option<Kind<'a>> {
        self.take();
        let name = name.to_ascii_lowercase();
        if matches!(name.as_str(), "startswith" | "endswith" | "contains") {
            let text = self.either()?;
            if !matches!(self.take(), Token::Comma) {
                return None;
            }
            let part = self.either()?;
            if !text.is_without(char::is_alphabetic) && !part.is_without(char::is_alphabetic) {
                self.found.insert(
                    "contains(), startsWith() and endsWith() tell upper case from lower case",
                );
            }
        } else if !STATUS_FUNCTIONS.contains(&name.as_str()) {
            return None;
        }
        matches!(self.take(), Token::RParen).then(Kind::boolean)
    }
}

/// Whether a condition reads `needs.*`, outside its quoted strings — whether it
/// has an answer only once the jobs it needs have finished. `false` for one
/// that does not parse; the validator is what refuses that.
pub fn reads_needs(input: &str) -> bool {
    unwrap_expression(input)
        .and_then(tokenize)
        .is_ok_and(|tokens| {
            tokens
                .iter()
                .any(|token| matches!(token, Token::Ident(name) if needs_key(name)))
        })
}

fn needs_key(name: &str) -> bool {
    matches!(
        crate::ci_steps::RuntimeKey::parse(name),
        Some(
            crate::ci_steps::RuntimeKey::NeedsOutput { .. }
                | crate::ci_steps::RuntimeKey::NeedsResult(_)
        )
    ) || (name.starts_with("needs.") && is_filter(name))
}

/// Whether `name` is a filter over what steps or jobs left: `needs.*.result`,
/// `steps.*.outcome`, `steps.a.outputs.*` — a [`crate::ci_steps::RuntimeKey`]
/// with a `*` for a name of it. It gives the list of what it matches.
pub fn is_filter(name: &str) -> bool {
    name.split('.').any(|part| part == "*")
        && crate::ci_steps::RuntimeKey::parse(&name.replace('*', "any")).is_some()
}

/// Whether a condition calls `hashFiles(...)`, outside its quoted strings.
pub fn calls_hash_files(input: &str) -> bool {
    unwrap_expression(input)
        .and_then(tokenize)
        .is_ok_and(|tokens| {
            tokens.windows(2).any(|pair| {
                matches!(
                    pair,
                    [Token::Ident(name), Token::LParen] if name.eq_ignore_ascii_case("hashfiles")
                )
            })
        })
}

/// Whether a condition or expression reads `runner.os`, outside its quoted strings.
pub fn reads_runner_os(input: &str) -> bool {
    unwrap_expression(input)
        .and_then(tokenize)
        .is_ok_and(|tokens| {
            tokens.iter().any(|token| {
                matches!(token, Token::Ident(name) if name.eq_ignore_ascii_case("runner.os"))
            })
        })
}

/// Whether a condition reads any protocol-13 `github.event.*` field (from
/// [`crate::event_context::EVENT_FIELDS`]), outside its quoted strings.
///
/// `github.event.schedule` is intentionally excluded: runners below
/// [`crate::ci_steps::BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL`] already populate it
/// from `CI_EVENT_SCHEDULE`.
pub fn reads_event_context(input: &str) -> bool {
    unwrap_expression(input)
        .and_then(tokenize)
        .is_ok_and(|tokens| {
            tokens.iter().any(|token| match token {
                Token::Ident(name) => crate::event_context::EVENT_FIELDS
                    .iter()
                    .any(|field| name.eq_ignore_ascii_case(field.expression)),
                _ => false,
            })
        })
}

/// [`validate_condition`] for a step: the status functions are accepted too,
/// and so are the contexts only a runner has between steps —
/// `steps.<id>.outputs.<name>`, `steps.<id>.outcome` / `.conclusion`,
/// `needs.<job>.outputs.<name>`, `needs.<job>.result`, `runner.os`, and
/// `hashFiles(...)`. Whether each step/job reference names one that exists is
/// the workflow reader's question.
pub fn validate_step_condition(input: &str) -> Result<()> {
    validate_with_options(
        input,
        |name| {
            (known_context_name(name)
                || name.eq_ignore_ascii_case("runner.os")
                || crate::ci_steps::RuntimeKey::parse(name).is_some()
                || is_filter(name))
            .then_some(Value::Unknown)
        },
        Some(Status::Step(StepStatus::default())),
        true,
    )
}

/// Validate a runner-evaluated expression (such as `actions/cache`'s `key:` or
/// `restore-keys:` `${{ ... }}` block) where `runner.os` and `hashFiles(...)`
/// are permitted alongside the names `known` accepts.
pub fn validate_step_text_expression(input: &str, known: impl Fn(&str) -> bool) -> Result<()> {
    validate_with_options(
        input,
        |name| (known(name) || name.eq_ignore_ascii_case("runner.os")).then_some(Value::Unknown),
        None,
        true,
    )
}

/// The `value` of `name`: a boolean or a number for a field an event has as one,
/// nothing where the event has no such field, and a text for any other name.
fn typed_as_event(name: &str, value: &str) -> Value {
    let is_boolean = crate::event_context::is_boolean_key(name);
    if !is_boolean && !crate::event_context::is_number_key(name) {
        Value::String(value.to_owned())
    } else if value.is_empty() {
        Value::Null
    } else if is_boolean {
        Value::Bool(value == "true")
    } else {
        Value::Number(read_number(value))
    }
}

/// `name` where only what `context` holds may be read.
fn held(context: &HashMap<String, String>, name: &str) -> Option<Value> {
    context.get(name).map(|value| typed_as_event(name, value))
}

fn lookup(context: &HashMap<String, String>, name: &str) -> Option<Value> {
    if is_filter(name) {
        return Some(filtered(context, name));
    }
    let of_a_matrix = name.strip_prefix("matrix.");
    let of_a_run = crate::ci_steps::RuntimeKey::parse(name).is_some();
    if name.eq_ignore_ascii_case("runner.os") {
        return context.get("runner.os").cloned().map(Value::String);
    }
    let found = context.get_key_value(name).or_else(|| {
        // Only these are told apart without their case; a variable is not.
        (of_a_matrix.is_some() || of_a_run)
            .then(|| context.iter().find(|(key, _)| same_name(key, name)))
            .flatten()
    });
    match (found, of_a_matrix) {
        (Some((key, value)), Some(_)) => {
            let kind = context.get(&matrix_type_entry(&key["matrix.".len()..]));
            Some(matrix_value(value, kind.map(String::as_str)))
        }
        (Some((name, value)), None) => Some(match name.as_str() {
            "strategy.fail-fast" => matrix_value(value, Some("boolean")),
            name if name.starts_with("strategy.") => matrix_value(value, Some("number")),
            name => typed_as_event(name, value),
        }),
        // An output nobody wrote, or the result of a step that never ran, is
        // the empty string on GitHub too.
        (None, _) => (name.starts_with("env.") || of_a_matrix.is_some() || of_a_run)
            .then(|| Value::String(String::new())),
    }
}

/// Expansion numbers its anonymous actions and internal steps from one.
/// Other double-underscore names can be ordinary workflow ids.
fn generated_step_id(id: &str) -> bool {
    id.strip_prefix("__step")
        .or_else(|| {
            // Unnamed composites prefix their internal steps with __actionN__.
            id.strip_prefix("__action")
                .map(|rest| rest.split_once("__").map_or(rest, |(number, _)| number))
        })
        .is_some_and(|n| {
            !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
        })
}

/// What the filter matches, in the order of the names. Generated ids remain
/// directly addressable even though the steps wildcard skips them.
fn filtered(context: &HashMap<String, String>, name: &str) -> Value {
    let is_steps = name
        .split('.')
        .next()
        .is_some_and(|head| head.eq_ignore_ascii_case("steps"));
    let matches = |key: &str| {
        let (mut parts, mut wanted) = (key.split('.'), name.split('.'));
        let mut idx = 0usize;
        loop {
            match (parts.next(), wanted.next()) {
                (None, None) => return true,
                (Some(part), Some("*")) => {
                    if is_steps && idx == 1 && generated_step_id(part) {
                        return false;
                    }
                }
                (Some(part), Some(wanted)) if same_name(part, wanted) => {}
                _ => return false,
            }
            idx += 1;
        }
    };
    let found = context
        .iter()
        .filter(|(key, _)| matches(key))
        .collect::<std::collections::BTreeMap<_, _>>();
    Value::Filtered(found.into_values().cloned().map(Value::String).collect())
}

/// The value an expression evaluates to, as text — `${{ a && b || '' }}`
/// is the empty string or `b`, not `false`. Only the names `context` holds
/// may be read; any other is an error, so a caller can tell an expression it
/// cannot answer from one whose answer is empty. A field of an event has its type,
/// as in an `if:`.
pub fn evaluate_text(input: &str, context: &HashMap<String, String>) -> Result<String> {
    let (value, _) = evaluate(input, &|name: &str| held(context, name), None, false)?;
    Ok(value.text())
}

/// [`evaluate_text`] for a field read as its job is about to start, by the names
/// of the job's `if:`: what a needed job left unsaid, or a matrix does not have, is
/// the empty string.
pub fn evaluate_job_text(input: &str, context: &HashMap<String, String>) -> Result<String> {
    let (value, _) = evaluate(input, &|name: &str| lookup(context, name), None, false)?;
    Ok(value.text())
}

/// The value an expression evaluates to, with its type: what `fromJSON()` gives
/// is a list or a mapping, and the keys of a mapping in the order they are written
/// in. Only the names `context` holds may be read, a field of an event in its type.
pub fn evaluate_value(
    input: &str,
    context: &HashMap<String, String>,
) -> Result<(serde_json::Value, Vec<String>)> {
    let (value, _) = evaluate(input, &|name: &str| held(context, name), None, false)?;
    let order = match &value {
        Value::Object(entries) => entries.iter().map(|(key, _)| key.clone()).collect(),
        _ => Vec::new(),
    };
    Ok((value.into(), order))
}

/// Whether `input` hands on what `context` holds under a name, as `a` and
/// `a || 'none'` do: it comes to a text when every name is read as one. What a
/// comparison or a `fromJSON()` gives does not.
pub fn hands_on_a_name(input: &str, context: &HashMap<String, String>) -> bool {
    let as_text = |name: &str| context.get(name).cloned().map(Value::String);
    matches!(
        evaluate(input, &as_text, None, false),
        Ok((Value::String(_), _))
    )
}

/// Accept an expression [`evaluate_value`] can be asked for once the names
/// `known` admits have a value, or say what is wrong with it.
pub fn validate_value(input: &str, known: impl Fn(&str) -> bool) -> Result<()> {
    validate_with(input, |name| known(name).then_some(Value::Unknown), None)
}

/// Evaluate a condition that waits for no job: that of a job that needs none,
/// or one that calls no status function.
pub fn evaluate_condition(input: &str, context: &HashMap<String, String>) -> Result<bool> {
    evaluate_job_condition(input, context, JobStatus::NOTHING_NEEDED)
}

/// Evaluate a step condition between two steps.
///
/// One that names no status function is read as `success() && <condition>`:
/// written as `if: github.ref == 'refs/heads/main'`, it does not run after a
/// failed step, which is what GitHub does and what an author who never wrote
/// `always()` expects.
pub fn evaluate_step_condition(
    input: &str,
    context: &HashMap<String, String>,
    status: StepStatus,
) -> Result<bool> {
    let stop = crate::packing::Stop::default();
    evaluate_step_condition_with_workspace(input, context, status, None, &stop)
}

/// [`evaluate_step_condition`] with a runner workspace and job stop token for
/// `hashFiles(...)`.
pub fn evaluate_step_condition_with_workspace(
    input: &str,
    context: &HashMap<String, String>,
    status: StepStatus,
    workspace: Option<&std::path::Path>,
    stop: &crate::packing::Stop,
) -> Result<bool> {
    let mut hash_eval = workspace.map(|workspace| HashFilesEval {
        workspace,
        stop,
        calls_left: crate::hash_files::MAX_HASH_CALLS_PER_STEP,
    });
    let (value, named_status) = evaluate_with_hash_files(
        input,
        &|name| lookup(context, name),
        Some(Status::Step(status)),
        false,
        true,
        hash_eval.as_mut(),
    )?;
    let truthy = value.truthy();
    Ok(if named_status {
        truthy
    } else {
        truthy && !status.failed && !status.cancelled
    })
}

/// Evaluate a runner-side text expression (`${{ ... }}`) with workspace access
/// for `hashFiles(...)` and `runner.os`.
pub fn evaluate_step_text_with_workspace(
    input: &str,
    context: &HashMap<String, String>,
    workspace: &std::path::Path,
    stop: &crate::packing::Stop,
    calls_left: &mut usize,
) -> Result<String> {
    let mut hash_eval = HashFilesEval {
        workspace,
        stop,
        calls_left: *calls_left,
    };
    let (value, _) = evaluate_with_hash_files(
        input,
        &|name| lookup(context, name),
        None,
        false,
        true,
        Some(&mut hash_eval),
    )?;
    *calls_left = hash_eval.calls_left;
    Ok(value.text())
}

/// Evaluate the condition of a job once the jobs it needs have finished.
///
/// One that names no status function is read as `success() && <condition>`,
/// as a step condition is.
pub fn evaluate_job_condition(
    input: &str,
    context: &HashMap<String, String>,
    status: JobStatus,
) -> Result<bool> {
    let outcome = evaluate_with(
        input,
        |name| lookup(context, name),
        Some(Status::Job(status)),
    )?;
    Ok(if outcome.named_status {
        outcome.value
    } else {
        outcome.value && status.all_succeeded
    })
}

fn valid_context_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

struct Outcome {
    value: bool,
    /// Whether the condition called a status function itself.
    named_status: bool,
}

fn evaluate_with(
    input: &str,
    resolver: impl Fn(&str) -> Option<Value>,
    status: Option<Status>,
) -> Result<Outcome> {
    let (value, named_status) = evaluate(input, &resolver, status, false)?;
    Ok(Outcome {
        value: value.truthy(),
        named_status,
    })
}

struct HashFilesEval<'a> {
    workspace: &'a std::path::Path,
    stop: &'a crate::packing::Stop,
    calls_left: usize,
}

/// [`evaluate_with`] for a condition nobody asks yet. A value it holds already,
/// an input written into it, is not judged: the job or the step that asks fails
/// for it, not the workflow.
fn validate_with(
    input: &str,
    resolver: impl Fn(&str) -> Option<Value>,
    status: Option<Status>,
) -> Result<()> {
    validate_with_options(input, resolver, status, false)
}

fn validate_with_options(
    input: &str,
    resolver: impl Fn(&str) -> Option<Value>,
    status: Option<Status>,
    allow_hash_files: bool,
) -> Result<()> {
    evaluate_with_hash_files(input, &resolver, status, true, allow_hash_files, None).map(|_| ())
}

/// The value of an expression, and whether it called a status function.
fn evaluate(
    input: &str,
    resolver: &impl Fn(&str) -> Option<Value>,
    status: Option<Status>,
    validating: bool,
) -> Result<(Value, bool)> {
    evaluate_with_hash_files(input, resolver, status, validating, false, None)
}

fn evaluate_with_hash_files<'a, 'w>(
    input: &str,
    resolver: &'a impl Fn(&str) -> Option<Value>,
    status: Option<Status>,
    validating: bool,
    allow_hash_files: bool,
    hash_files: Option<&mut HashFilesEval<'w>>,
) -> Result<(Value, bool)> {
    let mut parser = Parser {
        tokens: tokenize(unwrap_expression(input)?)?,
        position: 0,
        resolver,
        depth: 0,
        skipping: false,
        validating,
        allow_hash_files,
        hash_files,
        status,
        named_status: false,
        may_make: MAX_MADE_BYTES,
        may_read: MAX_READ_BYTES,
        may_parse: MAX_PARSED_BYTES,
    };
    let value = parser.parse_or()?;
    if parser.peek() != &Token::End {
        bail!("unexpected token after condition expression");
    }
    Ok((value, parser.named_status))
}

fn unwrap_expression(input: &str) -> Result<&str> {
    let value = input.trim();
    if let Some(inner) = value.strip_prefix("${{") {
        return inner
            .strip_suffix("}}")
            .map(str::trim)
            .context("condition is missing closing '}}'");
    }
    Ok(value)
}

/// Where the `}}` stands that ends an expression, in the text `after` its `${{`: the
/// first that is not inside `'…'` or `"…"` (with doubled quote escapes).
pub fn end_of_expression(after: &str) -> Option<usize> {
    let bytes = after.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(open) = quote {
            if b == open {
                if bytes.get(i + 1) == Some(&open) {
                    i += 2;
                    continue;
                }
                quote = None;
            }
            i += 1;
            continue;
        }
        if matches!(b, b'\'' | b'"') {
            quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'}' && bytes.get(i + 1) == Some(&b'}') {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The inside of the expression `text` is, when there is nothing beside it.
pub fn whole_expression(text: &str) -> Option<&str> {
    let after = text.trim().strip_prefix("${{")?;
    let end = end_of_expression(after)?;
    (end + 2 == after.len()).then(|| after[..end].trim())
}

/// `expression` with every index that spells a name — `github['sha']`,
/// `needs[*].result` — written with a dot, the way everything that looks for
/// the names of a condition reads them. Text in quotes is left alone, and so is
/// an index that is no name.
pub fn dotted(expression: &str) -> std::borrow::Cow<'_, str> {
    if !expression.contains('[') {
        return expression.into();
    }
    let mut out = String::with_capacity(expression.len());
    let mut rest = expression;
    let mut quote = None;
    while let Some(ch) = rest.chars().next() {
        if ch == '[' && quote.is_none() {
            // No further than to the next `[`: no name has one.
            let end = rest[1..].find(['[', ']']).map(|end| end + 1);
            let end = end.filter(|end| rest[*end..].starts_with(']'));
            let spelled = end.and_then(|end| {
                let (inside, after) = (rest[1..end].trim(), &rest[end + 1..]);
                let name = inside
                    .strip_prefix('\'')
                    .and_then(|inside| inside.strip_suffix('\''))
                    .filter(|name| crate::ci_steps::valid_runtime_name(name));
                Some((name.or((inside == "*").then_some("*"))?, after))
            });
            if let Some((name, after)) = spelled {
                out.truncate(out.trim_end().len());
                out.push('.');
                out.push_str(name);
                rest = after;
                continue;
            }
        }
        match quote {
            Some(open) if open == ch => quote = None,
            None if matches!(ch, '\'' | '"') => quote = Some(ch),
            _ => {}
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out.into()
}

/// The contexts of Actions.
const CONTEXTS: [&str; 12] = [
    "github", "env", "vars", "job", "jobs", "steps", "runner", "secrets", "strategy", "matrix",
    "needs", "inputs",
];

/// `expression` with the names that are not the author's in lower case, as
/// everything that looks for them spells them: a context, the keys of `github`,
/// and what a step or a needed job is asked for. GitHub finds each in any case.
/// Text in quotes is left alone, and so is what the author named. As long as
/// `expression`.
pub fn with_contexts_in_lower_case(expression: &str) -> String {
    let is_path = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '*');
    let mut out = String::with_capacity(expression.len());
    let mut rest = expression;
    let mut quote = None;
    while let Some(ch) = rest.chars().next() {
        if quote.is_none() && is_path(ch) {
            let (path, after) = rest.split_at(rest.find(|ch| !is_path(ch)).unwrap_or(rest.len()));
            let indexed = after.trim_start().starts_with('[');
            out.push_str(&path_in_lower_case(path, indexed));
            rest = after;
            continue;
        }
        match quote {
            Some(open) if open == ch => quote = None,
            None if matches!(ch, '\'' | '"') => quote = Some(ch),
            _ => {}
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// One `a.b.c` of [`with_contexts_in_lower_case`]; `indexed` when a `[` follows it.
fn path_in_lower_case(path: &str, indexed: bool) -> String {
    let mut parts = path.split('.').map(str::to_owned).collect::<Vec<_>>();
    let context = parts[0].to_ascii_lowercase();
    if !CONTEXTS.contains(&context.as_str()) || (parts.len() == 1 && !indexed) {
        return path.to_owned();
    }
    let ours = |index: usize, part: &str| match context.as_str() {
        // `github.event.inputs.NAME` ends in a name of the author's.
        "github" => index < 3,
        "runner" => index == 1,
        "steps" | "needs" => {
            index == 2 && ["outputs", "outcome", "conclusion", "result"].contains(&part)
        }
        _ => false,
    };
    for (index, part) in parts.iter_mut().enumerate() {
        let lower = part.to_ascii_lowercase();
        if index == 0 || ours(index, &lower) {
            *part = lower;
        }
    }
    parts.join(".")
}

/// Where a number or a name ends.
fn is_boundary(ch: char) -> bool {
    ch.is_whitespace() || "()[],!=<>&|".contains(ch)
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = dotted(input).chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            ch if ch.is_whitespace() => i += 1,
            '(' => {
                out.push(Token::LParen);
                i += 1;
            }
            ')' => {
                out.push(Token::RParen);
                i += 1;
            }
            ',' => {
                out.push(Token::Comma);
                i += 1;
            }
            '[' => {
                out.push(Token::LBracket);
                i += 1;
            }
            ']' => {
                out.push(Token::RBracket);
                i += 1;
            }
            '<' | '>' => {
                let or_equal = chars.get(i + 1) == Some(&'=');
                out.push(match (chars[i], or_equal) {
                    ('<', false) => Token::Lt,
                    ('<', true) => Token::Le,
                    (_, false) => Token::Gt,
                    (_, true) => Token::Ge,
                });
                i += if or_equal { 2 } else { 1 };
            }
            '!' if chars.get(i + 1) == Some(&'=') => {
                out.push(Token::Ne);
                i += 2;
            }
            '!' => {
                out.push(Token::Not);
                i += 1;
            }
            '=' if chars.get(i + 1) == Some(&'=') => {
                out.push(Token::Eq);
                i += 2;
            }
            '&' if chars.get(i + 1) == Some(&'&') => {
                out.push(Token::And);
                i += 2;
            }
            '|' if chars.get(i + 1) == Some(&'|') => {
                out.push(Token::Or);
                i += 2;
            }
            quote @ ('\'' | '"') => {
                i += 1;
                let mut value = String::new();
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == quote {
                        // A doubled quote is one quote of the text, as on
                        // GitHub — and as every substitution here writes a
                        // value into a literal (`vars.*`, an action's
                        // `inputs.*`). A backslash escaped it once, which
                        // read `'it''s'` as two strings and `'C:\'` as one
                        // that never closes.
                        if chars.get(i + 1) == Some(&quote) {
                            value.push(quote);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    value.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    bail!("unterminated condition string");
                }
                out.push(Token::String(value));
            }
            // A property of what a function or an index gave.
            '.' if matches!(out.last(), Some(Token::RParen | Token::RBracket)) => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric()
                        || matches!(chars[i], '_' | '.' | '-' | '*'))
                {
                    i += 1;
                }
                out.push(Token::Path(chars[start..i].iter().collect()));
            }
            ch if ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.') => {
                let start = i;
                while i < chars.len() && !is_boundary(chars[i]) {
                    i += 1;
                }
                let spelled: String = chars[start..i].iter().collect();
                let number = read_number(&spelled);
                if number.is_nan() {
                    bail!("'{spelled}' in a condition is no number");
                }
                out.push(Token::Number(number));
            }
            ch if ch.is_ascii_alphabetic() || ch == '_' => {
                let start = i;
                i += 1;
                // `-` belongs to a name after its first character:
                // `steps.my-step.outputs.my-value` is one property path, and
                // this language has no subtraction for it to be mistaken for.
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric()
                        || matches!(chars[i], '_' | '.' | '-')
                        || (chars[i] == '*' && chars[i - 1] == '.'))
                {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                match ident.as_str() {
                    "true" => out.push(Token::Bool(true)),
                    "false" => out.push(Token::Bool(false)),
                    "null" => out.push(Token::Null),
                    "NaN" => out.push(Token::Number(f64::NAN)),
                    "Infinity" => out.push(Token::Number(f64::INFINITY)),
                    _ => out.push(Token::Ident(ident)),
                }
            }
            ch => bail!("unsupported character '{ch}' in condition"),
        }
    }
    out.push(Token::End);
    Ok(out)
}

/// How deeply a condition may nest `(`, function arguments and `!`.
///
/// The parser is a recursive descent, and a stack overflow in Rust is not an
/// error the caller can catch: it aborts the whole server, HTTP and SSH alike.
/// The condition comes from a workflow file anyone with push access writes, and
/// it is parsed synchronously on the post-push path, so `"!".repeat(1 << 20)`
/// in an `if:` was a one-push crash. Real conditions nest a handful of levels.
const MAX_NESTING: usize = 64;

/// How many words and signs a condition may have. GitHub takes 21000
/// characters; what is in quotes does not count here, for the value of a
/// `vars.*` may be written in there.
const MAX_TOKENS: usize = 21_000;

/// How much text the `format()` and `join()` of one expression may make
/// together, which is what GitHub gives an expression. `format('{0}{0}', …)` in
/// itself doubles with every level, and [`MAX_NESTING`] of them are more than
/// there is memory.
const MAX_MADE_BYTES: usize = 1024 * 1024;

/// How much the names of one expression may read together: an output may be a
/// megabyte, and be read by every word of a long condition.
const MAX_READ_BYTES: usize = 16 * 1024 * 1024;

/// How much JSON `fromJSON()` may read in one expression: a list of numbers takes
/// tens of times its text.
const MAX_PARSED_BYTES: usize = 4 * 1024 * 1024;

/// Takes `bytes` off what is `left` of a limit before they are written.
fn spend(left: &mut usize, bytes: usize, what: &str) -> Result<()> {
    match left.checked_sub(bytes) {
        Some(rest) => *left = rest,
        None => bail!("one expression may {what}"),
    }
    Ok(())
}

fn spend_made(left: &mut usize, bytes: usize) -> Result<()> {
    spend(
        left,
        bytes,
        "make at most 1 MiB of text with format() and join()",
    )
}

/// The start of a text, for a message: the whole may be a megabyte.
fn shown(text: &str) -> String {
    let mut start: String = text.chars().take(100).collect();
    if start.len() < text.len() {
        start.push('…');
    }
    start
}

struct Parser<'a, 'h, 'w, F> {
    tokens: Vec<Token>,
    position: usize,
    resolver: &'a F,
    depth: usize,
    /// The part being read has no say — what is behind a true `||`, say — and
    /// what is wrong with its values is nobody's mistake.
    skipping: bool,
    /// Nobody asks yet ([`validate_with`]).
    validating: bool,
    /// Whether `hashFiles(...)` is permitted in this expression scope.
    allow_hash_files: bool,
    /// Runner workspace and stop token when actually evaluating `hashFiles(...)`.
    hash_files: Option<&'h mut HashFilesEval<'w>>,
    /// `Some` for a step condition and for that of a job that lists `needs:`,
    /// whose status functions have an answer.
    status: Option<Status>,
    named_status: bool,
    /// What is left of [`MAX_MADE_BYTES`], [`MAX_READ_BYTES`] and
    /// [`MAX_PARSED_BYTES`].
    may_make: usize,
    may_read: usize,
    may_parse: usize,
}
impl<'a, 'h, 'w, F: Fn(&str) -> Option<Value>> Parser<'a, 'h, 'w, F> {
    /// Run `step` one nesting level deeper, refusing past [`MAX_NESTING`].
    fn nested(&mut self, step: impl FnOnce(&mut Self) -> Result<Value>) -> Result<Value> {
        if self.depth >= MAX_NESTING {
            bail!("condition nests deeper than {MAX_NESTING} levels");
        }
        self.depth += 1;
        let value = step(self);
        self.depth -= 1;
        value
    }
    fn peek(&self) -> &Token {
        self.tokens.get(self.position).unwrap_or(&Token::End)
    }
    fn take(&mut self) -> Token {
        let token = self.peek().clone();
        self.position += 1;
        token
    }
    /// Read `step` for its grammar alone when `skip` says its value has no say.
    fn unless(
        &mut self,
        skip: bool,
        step: impl FnOnce(&mut Self) -> Result<Value>,
    ) -> Result<Value> {
        let outer = self.skipping;
        self.skipping |= skip;
        let value = step(self);
        self.skipping = outer;
        value
    }
    fn parse_or(&mut self) -> Result<Value> {
        let mut left = self.parse_and()?;
        while self.peek() == &Token::Or {
            self.take();
            let known = left.known();
            let right = self.unless(known == Some(true), Self::parse_and)?;
            // The operand, not a boolean, as on GitHub: `a || 'default'`
            // is a value. Truthiness — all a condition reads — is the same.
            left = match known {
                Some(true) => left,
                Some(false) => right,
                None => Value::Unknown,
            };
        }
        Ok(left)
    }
    fn parse_and(&mut self) -> Result<Value> {
        let mut left = self.parse_equality()?;
        while self.peek() == &Token::And {
            self.take();
            let known = left.known();
            let right = self.unless(known == Some(false), Self::parse_equality)?;
            left = match known {
                Some(true) => right,
                Some(false) => left,
                None => Value::Unknown,
            };
        }
        Ok(left)
    }
    fn parse_equality(&mut self) -> Result<Value> {
        let mut left = self.parse_order()?;
        while matches!(self.peek(), Token::Eq | Token::Ne) {
            let equal = self.take() == Token::Eq;
            let right = self.parse_order()?;
            left = compared(&left, &right, |left, right| same(left, right) == equal);
        }
        Ok(left)
    }
    /// `<` and the rest bind closer than `==`, as on GitHub.
    fn parse_order(&mut self) -> Result<Value> {
        let mut left = self.parse_unary()?;
        while matches!(self.peek(), Token::Lt | Token::Le | Token::Gt | Token::Ge) {
            let operator = self.take();
            let right = self.parse_unary()?;
            left = compared(&left, &right, |left, right| {
                order(left, right).is_some_and(|order| match operator {
                    Token::Lt => order.is_lt(),
                    Token::Le => order.is_le(),
                    Token::Gt => order.is_gt(),
                    _ => order.is_ge(),
                })
            });
        }
        Ok(left)
    }
    fn parse_unary(&mut self) -> Result<Value> {
        if self.position >= MAX_TOKENS {
            bail!("a condition may have at most {MAX_TOKENS} words and signs");
        }
        if self.peek() == &Token::Not {
            self.take();
            let operand = self.nested(Self::parse_unary)?;
            return Ok(operand
                .known()
                .map_or(Value::Unknown, |value| Value::Bool(!value)));
        }
        let value = self.parse_primary()?;
        self.parse_members(value)
    }
    /// What follows a value: `[0]`, `.name`, `.*`. Behind a `*` each of them is
    /// asked of every element, and an element without it is left out
    /// ([`Value::Filtered`]).
    fn parse_members(&mut self, mut value: Value) -> Result<Value> {
        loop {
            let indexes = match self.peek().clone() {
                Token::LBracket => {
                    self.take();
                    let index = self.nested(Self::parse_or)?;
                    if self.take() != Token::RBracket {
                        bail!("condition is missing ']'");
                    }
                    vec![Some(index)]
                }
                Token::Path(path) => {
                    self.take();
                    path.split('.')
                        .skip(1)
                        .map(|part| match part {
                            "*" => Ok(None),
                            name if crate::ci_steps::valid_runtime_name(name) => {
                                Ok(Some(Value::String(name.to_owned())))
                            }
                            _ => bail!("'{path}' in a condition is no property"),
                        })
                        .collect::<Result<Vec<_>>>()?
                }
                _ => return Ok(value),
            };
            for index in indexes {
                let unknown = value == Value::Unknown || index == Some(Value::Unknown);
                let before = std::mem::replace(&mut value, Value::Unknown);
                value = match &index {
                    _ if unknown => Value::Unknown,
                    None => Value::Filtered(before.members()),
                    Some(index) => before.at(index).unwrap_or(Value::Null),
                };
            }
        }
    }
    fn parse_primary(&mut self) -> Result<Value> {
        match self.take() {
            Token::Bool(value) => Ok(Value::Bool(value)),
            Token::String(value) => Ok(Value::String(value)),
            Token::Number(value) => Ok(Value::Number(value)),
            Token::Null => Ok(Value::Null),
            Token::LParen => {
                let value = self.nested(Self::parse_or)?;
                if self.take() != Token::RParen {
                    bail!("condition is missing ')'");
                }
                Ok(value)
            }
            Token::Ident(name) if self.peek() == &Token::LParen => self.parse_function(&name),
            Token::Ident(name) => {
                let value = (self.resolver)(&name).with_context(|| {
                    format!("unsupported or unavailable condition context '{name}'")
                })?;
                let bytes = match &value {
                    Value::String(text) | Value::Untyped(text) => text.len(),
                    Value::Filtered(items) => items.iter().map(|item| item.text().len()).sum(),
                    _ => 0,
                };
                spend(&mut self.may_read, bytes, "read at most 16 MiB")?;
                Ok(value)
            }
            token => bail!("unexpected token in condition: {token:?}"),
        }
    }
    fn parse_function(&mut self, name: &str) -> Result<Value> {
        self.take();
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "success" | "failure" | "always" | "cancelled"
        ) {
            if self.take() != Token::RParen {
                bail!("{name}() does not accept arguments");
            }
            let Some(status) = self.status else {
                // An expression that is no condition: it has nobody's status.
                if lower == "success" {
                    return Ok(Value::Bool(true));
                }
                bail!("{name}() has a meaning only in an `if:`");
            };
            self.named_status = true;
            return Ok(Value::Bool(match (lower.as_str(), status) {
                ("success", Status::Step(step)) => !step.failed && !step.cancelled,
                ("failure", Status::Step(step)) => step.failed,
                ("cancelled", Status::Step(step)) => step.cancelled,
                ("success", Status::Job(job)) => job.all_succeeded,
                ("failure", Status::Job(job)) => job.any_failed,
                ("cancelled", Status::Job(_)) => false,
                _ => true,
            }));
        }
        if lower == "case" {
            return self.parse_case();
        }
        // At least and at most how many arguments it takes.
        let (least, most) = match lower.as_str() {
            "startswith" | "endswith" | "contains" => (2, 2),
            "format" => (1, usize::MAX),
            "join" => (1, 2),
            "fromjson" => (1, 1),
            "hashfiles" => {
                if !self.allow_hash_files {
                    bail!(
                        "hashFiles() is available only in step conditions and action inputs on a \
                         runner, not before a job starts"
                    );
                }
                (1, crate::hash_files::MAX_HASH_PATTERNS)
            }
            _ => bail!("unsupported condition function '{name}'"),
        };
        let mut arguments = Vec::new();
        if self.peek() != &Token::RParen {
            loop {
                arguments.push(self.nested(Self::parse_or)?);
                if self.peek() != &Token::Comma {
                    break;
                }
                self.take();
            }
        }
        if self.take() != Token::RParen || !(least..=most).contains(&arguments.len()) {
            let takes = match (least, most) {
                (2, _) => "two arguments",
                (_, 1) => "one argument",
                (_, 2) => "one or two arguments",
                _ => "at least one argument",
            };
            bail!("{name}() requires {takes}");
        }
        if self.skipping {
            return Ok(Value::Unknown);
        }
        if lower == "format" {
            return format_text(&arguments, &mut self.may_make);
        }
        if arguments.contains(&Value::Unknown) {
            return Ok(Value::Unknown);
        }
        if lower == "hashfiles" {
            if self.validating {
                return Ok(Value::Unknown);
            }
            let Some(eval) = self.hash_files.as_mut() else {
                bail!("hashFiles() requires a runner workspace");
            };
            if eval.calls_left == 0 {
                bail!(
                    "a step may call hashFiles() at most {} times",
                    crate::hash_files::MAX_HASH_CALLS_PER_STEP
                );
            }
            eval.calls_left -= 1;
            let patterns: Vec<String> = arguments.iter().map(Value::text).collect();
            let digest = crate::hash_files::hash_files(eval.workspace, &patterns, eval.stop)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            return Ok(Value::String(digest));
        }
        let within = |left: &Value, right: &Value, holds: fn(&str, &str) -> bool| {
            !left.is_collection()
                && !right.is_collection()
                && holds(&without_case(&left.text()), &without_case(&right.text()))
        };
        Ok(match (lower.as_str(), arguments.as_slice()) {
            ("startswith", [text, start]) => {
                Value::Bool(within(text, start, |text, start| text.starts_with(start)))
            }
            ("endswith", [text, end]) => {
                Value::Bool(within(text, end, |text, end| text.ends_with(end)))
            }
            ("contains", [Value::List(items) | Value::Filtered(items), wanted]) => {
                Value::Bool(is_one_of(wanted, items))
            }
            ("contains", [text, wanted]) => {
                Value::Bool(within(text, wanted, |text, wanted| text.contains(wanted)))
            }
            ("join", [Value::List(items) | Value::Filtered(items), rest @ ..]) => {
                let separator = match rest {
                    [separator] if !separator.is_collection() => separator.text(),
                    _ => ",".to_owned(),
                };
                let mut joined = String::new();
                for (index, item) in items.iter().enumerate() {
                    let item = item.text();
                    let between = if index == 0 { "" } else { &separator };
                    spend_made(&mut self.may_make, between.len() + item.len())?;
                    joined.push_str(between);
                    joined.push_str(&item);
                }
                Value::String(joined)
            }
            ("join", [Value::Object(_), ..]) => Value::String(String::new()),
            ("join", [value, ..]) => Value::String(value.text()),
            (_, [json, ..]) => {
                let json = json.text();
                if json.trim().is_empty() {
                    if self.validating {
                        return Ok(Value::Unknown);
                    }
                    bail!("fromJSON() was given an empty text");
                }
                let limit = "read at most 4 MiB of JSON with fromJSON()";
                spend(&mut self.may_parse, json.len(), limit)?;
                serde_json::from_str::<Value>(&json)
                    .context("fromJSON() was given a text that is not JSON")?
            }
            _ => bail!("unsupported condition function '{name}'"),
        })
    }
    /// `case(condition, value, …, otherwise)`: the value behind the first
    /// condition that is true. A condition has to be a boolean, and what is
    /// not chosen is not evaluated.
    fn parse_case(&mut self) -> Result<Value> {
        let mut chosen = None;
        let mut pairs = 0;
        loop {
            let settled = chosen
                .as_ref()
                .is_some_and(|value| *value != Value::Unknown);
            let argument = self.nested(|parser| parser.unless(settled, Self::parse_or))?;
            match self.take() {
                Token::RParen if pairs > 0 => return Ok(chosen.unwrap_or(argument)),
                Token::Comma => {}
                _ => bail!("case() requires pairs of a condition and a value, then a last value"),
            }
            pairs += 1;
            let holds = match argument {
                _ if self.skipping || settled => Some(false),
                Value::Unknown => None,
                Value::Bool(holds) => Some(holds),
                _ => bail!("a condition of case() must be true or false"),
            };
            let skip = holds == Some(false);
            let value = self.nested(|parser| parser.unless(skip, Self::parse_or))?;
            if self.take() != Token::Comma {
                bail!("case() requires pairs of a condition and a value, then a last value");
            }
            if !skip && chosen.is_none() {
                chosen = Some(match holds {
                    Some(_) => value,
                    None => Value::Unknown,
                });
            }
        }
    }
}

/// `compare` of two values, or a value nobody knows of one nobody knows.
fn compared(left: &Value, right: &Value, compare: impl Fn(&Value, &Value) -> bool) -> Value {
    if *left == Value::Unknown || *right == Value::Unknown {
        Value::Unknown
    } else {
        Value::Bool(compare(left, right))
    }
}

/// `format('{0} of {1}', …)`: `{N}` is an argument, `{{` and `}}` are braces.
///
/// `left` is how much text it may still make: each part is taken off it before
/// it is written.
fn format_text(arguments: &[Value], left: &mut usize) -> Result<Value> {
    let Some((template, arguments)) = arguments.split_first() else {
        bail!("format() requires at least one argument");
    };
    if *template == Value::Unknown {
        return Ok(Value::Unknown);
    }
    let template = template.text();
    let mut out = String::new();
    let mut write = |part: &str| -> Result<()> {
        spend_made(left, part.len())?;
        out.push_str(part);
        Ok(())
    };
    let mut rest = template.as_str();
    while let Some(at) = rest.find(['{', '}']) {
        write(&rest[..at])?;
        let brace = &rest[at..=at];
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix(brace) {
            write(brace)?;
            rest = after;
            continue;
        }
        let named = rest.split_once('}').filter(|(index, _)| {
            brace == "{" && !index.is_empty() && index.bytes().all(|digit| digit.is_ascii_digit())
        });
        let Some((index, after)) = named else {
            bail!(
                "format() cannot read '{}': a brace of the text is written twice",
                shown(&template)
            );
        };
        let argument = index
            .parse()
            .ok()
            .and_then(|index: usize| arguments.get(index));
        let Some(argument) = argument else {
            bail!(
                "format() was given no argument for {{{}}} of '{}'",
                shown(index),
                shown(&template)
            );
        };
        write(&argument.text())?;
        rest = after;
    }
    write(rest)?;
    if arguments.contains(&Value::Unknown) {
        return Ok(Value::Unknown);
    }
    Ok(Value::String(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// card_1a3fbdea6541.
    #[test]
    fn a_context_is_written_in_lower_case_and_nothing_of_the_authors_is() {
        for (written, expected) in [
            ("Matrix.OS == 'Matrix.OS'", "matrix.OS == 'Matrix.OS'"),
            (
                "GitHub.Event.Inputs.Note || GITHUB.Ref_Name",
                "github.event.inputs.Note || github.ref_name",
            ),
            (
                "Steps.Build.Outputs.Name && Needs.*.Result",
                "steps.Build.outputs.Name && needs.*.result",
            ),
            ("Inputs['X'] != Env.Path", "inputs['X'] != env.Path"),
            (
                "Matrix == Foo.Env.X && !Vars.A",
                "Matrix == Foo.Env.X && !vars.A",
            ),
            ("'it''s Env.A' == Env.A", "'it''s Env.A' == env.A"),
        ] {
            assert_eq!(with_contexts_in_lower_case(written), expected);
        }
    }

    /// W20CI-R3: an expression ends where GitHub ends it.
    #[test]
    fn an_expression_ends_outside_its_quotes() {
        assert_eq!(whole_expression(" ${{ '}}' }} "), Some("'}}'"));
        assert_eq!(whole_expression("${{ a }}-${{ b }}"), None);
        assert_eq!(whole_expression("${{ a }} b }}"), None);
    }

    /// W20CI-N3: what `fromJSON()` makes of a text takes many times the text.
    #[test]
    fn one_expression_reads_so_much_json() {
        let big = format!("[1{}]", " ".repeat(MAX_PARSED_BYTES / 2 - 3));
        let context = HashMap::from([("env.BIG".to_string(), big)]);
        let read = "fromJSON(env.BIG)[0]";
        let twice = format!("{read} == {read}");
        assert_eq!(evaluate_text(&twice, &context).unwrap(), "true");
        let error = evaluate_text(&format!("{twice} && {read}"), &context).unwrap_err();
        assert!(format!("{error:#}").contains("4 MiB of JSON"), "{error:#}");
    }

    /// `&&` and `||` give back an operand, as on GitHub — the default of
    /// `actions/setup-node`'s `token:` is `''` here, not `false` — while a
    /// condition, which reads only truthiness, answers as before.
    #[test]
    fn and_and_or_give_back_an_operand() {
        let context = HashMap::from([
            ("github.server_url".to_string(), String::new()),
            ("github.token".to_string(), String::new()),
            ("env.NAME".to_string(), "x".to_string()),
        ]);
        let text = |input: &str| evaluate_text(input, &context).unwrap();
        assert_eq!(
            text("${{ github.server_url == 'https://github.com' && github.token || '' }}"),
            ""
        );
        assert_eq!(text("env.NAME || 'fallback'"), "x");
        assert_eq!(text("'' || 'fallback'"), "fallback");
        assert_eq!(text("env.NAME && 'both'"), "both");
        assert!(evaluate_text("github.unknown || ''", &context).is_err());
        assert!(evaluate_condition("env.NAME && 'both'", &context).unwrap());
        assert!(!evaluate_condition("'' || ''", &context).unwrap());
    }

    /// Parse `input` on a thread with a small stack, the way a hostile `if:`
    /// would meet the parser: without the nesting limit these inputs overflow
    /// it, which aborts the whole test binary rather than failing one test.
    fn validate_on_a_small_stack(input: String) -> Result<()> {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || validate_condition(&input))
            .expect("spawn the parser thread")
            .join()
            .expect("the parser thread panicked")
    }

    #[test]
    fn a_condition_nested_past_the_limit_is_refused_not_a_stack_overflow() {
        for hostile in [
            format!("{}true", "!".repeat(1_000_000)),
            format!("{}true{}", "(".repeat(1_000_000), ")".repeat(1_000_000)),
            format!(
                "{}'a', 'b'{}",
                "contains(".repeat(200_000),
                ")".repeat(200_000)
            ),
        ] {
            let error = validate_on_a_small_stack(hostile)
                .expect_err("a condition nested a million levels deep must be refused");
            assert!(
                error.to_string().contains("nests deeper than"),
                "the refusal must say why: {error}"
            );
        }
    }

    #[test]
    fn a_condition_nested_up_to_the_limit_still_parses() {
        let depth = MAX_NESTING - 1;
        let parens = format!("{}true{}", "(".repeat(depth), ")".repeat(depth));
        validate_on_a_small_stack(parens)
            .expect("nesting below the limit is an ordinary condition");
        let negations = format!("{}true", "!".repeat(depth));
        validate_on_a_small_stack(negations).expect("negation below the limit is ordinary");
    }
    #[test]
    fn evaluates_boolean_context_and_string_functions() {
        let context = HashMap::from([
            ("github.ref".into(), "refs/heads/main".into()),
            ("env.DEPLOY".into(), "yes".into()),
        ]);
        assert!(evaluate_condition(
            "github.ref == 'refs/heads/main' && env.DEPLOY == 'yes'",
            &context
        )
        .unwrap());
        assert!(evaluate_condition(
            "${{ startsWith(github.ref, 'refs/heads/') && !false }}",
            &context
        )
        .unwrap());
        assert!(!evaluate_condition("contains(github.ref, 'tags') || false", &context).unwrap());
    }
    #[test]
    fn string_comparisons_ignore_ascii_case() {
        let context = HashMap::from([("github.ref_name".into(), "Release".into())]);
        assert!(evaluate_condition("github.ref_name == 'release'", &context).unwrap());
        assert!(!evaluate_condition("github.ref_name != 'RELEASE'", &context).unwrap());
    }
    /// card_9430b5af79cd: GitHub's `contains`, `startsWith` and `endsWith` are
    /// "not case sensitive", and it "ignores case when comparing strings" — in
    /// any alphabet.
    /// W10E-N3: two values of one type are compared as they are, two of
    /// different types as numbers — GitHub's rule. `true == 'true'` is `1 == NaN`.
    #[test]
    fn values_of_different_types_are_compared_as_numbers() {
        let context = HashMap::from([
            ("env.EMPTY".to_owned(), String::new()),
            ("env.OFF".to_owned(), "false".to_owned()),
            ("steps.s.outputs.on".to_owned(), "true".to_owned()),
            ("matrix.on".to_owned(), "true".to_owned()),
            ("matrix.off".to_owned(), "false".to_owned()),
            ("matrix.os".to_owned(), "linux".to_owned()),
        ]);
        for (condition, expected) in [
            ("true == 'true'", false),
            ("'true' == true", false),
            ("true != 'true'", true),
            ("steps.s.outputs.on == true", false),
            ("steps.s.outputs.on == 'TRUE'", true),
            ("true == '1'", true),
            ("true == ' 1.0 '", true),
            ("true == '1e0'", true),
            ("true == '0x1'", true),
            ("true == '0o1'", true),
            ("true == 'inf'", false),
            ("false == ''", true),
            ("false == '0'", true),
            ("false == 'false'", false),
            ("env.EMPTY == false", true),
            ("env.OFF == false", false),
            ("env.OFF", true),
            ("contains('abc', 'b') == 'true'", false),
            ("contains('abc', 'b') == true", true),
            // A matrix keeps no type here: `[true, false]` reads as it does on
            // GitHub, and so does `['true', 'false']` where it is compared.
            ("matrix.on == true", true),
            ("matrix.on == 'true'", true),
            ("matrix.off == false", true),
            ("matrix.off != true", true),
            ("matrix.on", true),
            ("matrix.off", false),
            ("!matrix.off", true),
            ("matrix.os", true),
        ] {
            assert_eq!(
                evaluate_condition(condition, &context).unwrap(),
                expected,
                "{condition}"
            );
        }
    }

    #[test]
    fn string_functions_ignore_case_as_comparisons_do() {
        let context = HashMap::from([
            ("github.ref".into(), "refs/heads/Main".into()),
            ("github.ref_name".into(), "Релиз".into()),
        ]);
        for condition in [
            "contains(github.ref, 'mAIN')",
            "startsWith(github.ref, 'REFS/heads/')",
            "endsWith(github.ref, '/main')",
            "contains(github.ref_name, 'РЕЛ')",
            "github.ref_name == 'релиз'",
        ] {
            assert!(
                evaluate_condition(condition, &context).unwrap(),
                "{condition}"
            );
            assert!(
                !evaluate_condition(&format!("!({condition})"), &context).unwrap(),
                "!({condition})"
            );
        }
        assert!(!evaluate_condition("contains(github.ref, 'dev')", &context).unwrap());
        assert!(!evaluate_condition("github.ref_name != 'РЕЛИЗ'", &context).unwrap());
    }
    #[test]
    fn step_status_functions_answer_for_the_steps_before() {
        let context = HashMap::from([("github.ref".into(), "refs/heads/main".into())]);
        let healthy = StepStatus::default();
        let failed = StepStatus {
            failed: true,
            cancelled: false,
        };
        let cancelled = StepStatus {
            failed: false,
            cancelled: true,
        };
        for (condition, after_success, after_failure, after_cancel) in [
            ("success()", true, false, false),
            ("failure()", false, true, false),
            ("always()", true, true, true),
            ("cancelled()", false, false, true),
            // No status function: an implicit `success() &&`.
            ("github.ref == 'refs/heads/main'", true, false, false),
            (
                "failure() && github.ref == 'refs/heads/main'",
                false,
                true,
                false,
            ),
            ("${{ always() }}", true, true, true),
        ] {
            for (status, expected) in [
                (healthy, after_success),
                (failed, after_failure),
                (cancelled, after_cancel),
            ] {
                assert_eq!(
                    evaluate_step_condition(condition, &context, status).unwrap(),
                    expected,
                    "`{condition}` with {status:?}"
                );
            }
            validate_step_condition(condition).unwrap();
        }
        assert!(validate_step_condition("always(1)").is_err());
    }

    #[test]
    fn rejects_unknown_context_functions_and_syntax() {
        assert!(validate_condition("secrets.TOKEN == 'x'").is_err());
        assert!(validate_condition("hashFiles('**')").is_err());
        assert!(validate_condition("always(1)").is_err());
        assert!(validate_condition("github.ref ==").is_err());
        assert!(evaluate_text("always()", &HashMap::new()).is_err());
    }

    /// A job that lists `needs:` may read what they left, and nothing a step
    /// would: its `if:` is read before its first step runs.
    #[test]
    fn a_job_condition_reads_needs_but_not_steps() {
        for accepted in [
            "needs.changes.outputs.backend == 'true'",
            "${{ needs.build.result == 'success' && github.ref == 'refs/heads/main' }}",
            "contains(needs.my-job.outputs.list, 'x')",
        ] {
            validate_job_condition(accepted).unwrap_or_else(|error| panic!("{accepted}: {error}"));
            assert!(reads_needs(accepted), "{accepted}");
            assert!(validate_condition(accepted).is_err(), "{accepted}");
        }
        for refused in [
            "steps.a.outputs.b == 'x'",
            "needs.build.outputs == 'x'",
            "cancelled() || needs.build.result == 'failure'",
            "secrets.TOKEN == 'x'",
        ] {
            assert!(validate_job_condition(refused).is_err(), "{refused}");
        }
        assert!(!reads_needs("github.ref == 'needs.build.result'"));
        assert!(!reads_needs("env.needs == 'x'"));

        let context = HashMap::from([
            (
                "needs.changes.outputs.backend".to_string(),
                "true".to_string(),
            ),
            ("needs.changes.result".to_string(), "success".to_string()),
        ]);
        assert!(evaluate_condition("needs.changes.outputs.backend == 'true'", &context).unwrap());
        assert!(!evaluate_condition("needs.changes.outputs.frontend == 'true'", &context).unwrap());
    }

    /// card_29fa305fba93: the status functions of a job that lists `needs:`
    /// answer for those jobs, and a condition naming none of them is
    /// `success() && <condition>`.
    #[test]
    fn job_status_functions_answer_for_the_jobs_it_needs() {
        let context = HashMap::from([("github.ref".into(), "refs/heads/main".into())]);
        let succeeded = JobStatus {
            any_failed: false,
            all_succeeded: true,
        };
        let failed = JobStatus {
            any_failed: true,
            all_succeeded: false,
        };
        let skipped = JobStatus {
            any_failed: false,
            all_succeeded: false,
        };
        for (condition, after_success, after_failure, after_skip) in [
            ("success()", true, false, false),
            ("failure()", false, true, false),
            ("always()", true, true, true),
            ("!cancelled()", true, true, true),
            ("github.ref == 'refs/heads/main'", true, false, false),
            (
                "${{ failure() && github.ref == 'refs/heads/main' }}",
                false,
                true,
                false,
            ),
        ] {
            validate_job_condition(condition)
                .unwrap_or_else(|error| panic!("{condition}: {error}"));
            for (status, expected) in [
                (succeeded, after_success),
                (failed, after_failure),
                (skipped, after_skip),
            ] {
                assert_eq!(
                    evaluate_job_condition(condition, &context, status).unwrap(),
                    expected,
                    "`{condition}` with {status:?}"
                );
            }
        }
        for refused in [
            "cancelled()",
            "${{ cancelled() || failure() }}",
            "always(1)",
        ] {
            assert!(validate_job_condition(refused).is_err(), "{refused}");
        }
    }

    /// card_93a30b544980: nobody ran before a job that needs no other, so
    /// nobody failed — and `needs.*` names nobody.
    #[test]
    fn job_status_functions_have_an_answer_where_nothing_is_needed() {
        let context = HashMap::from([("github.ref".into(), "refs/heads/main".into())]);
        for (condition, expected) in [
            ("success()", true),
            ("always()", true),
            ("!cancelled()", true),
            ("${{ always() && github.ref == 'refs/heads/main' }}", true),
            ("always() && github.ref == 'refs/heads/dev'", false),
            ("failure()", false),
            ("cancelled()", false),
            ("failure() || github.ref == 'refs/heads/main'", true),
        ] {
            validate_condition(condition).unwrap_or_else(|error| panic!("{condition}: {error}"));
            assert_eq!(
                evaluate_condition(condition, &context).unwrap(),
                expected,
                "{condition}"
            );
        }
        assert!(validate_condition("always() && needs.a.result == ''").is_err());
    }

    #[test]
    fn what_an_older_runner_may_answer_otherwise_is_named() {
        const FUNCTIONS: &str = "contains(), startsWith() and endsWith()";
        const BOOLEANS: &str = "true and false are compared with a text";
        const LETTERS: &str = "== and != tell a letter beyond a-z";
        const MATRIX: &str = "a matrix value that is false counts as true";
        const UNREAD: &str = "it may be read in another way";
        let deep = format!("{}true", "!".repeat(1 << 20));
        for (condition, expected) in [
            ("env.DEPLOY == true", &[BOOLEANS][..]),
            ("(env.DEPLOY) == true", &[BOOLEANS]),
            ("false != env.DEPLOY", &[BOOLEANS]),
            ("!env.SKIP == 'true'", &[BOOLEANS]),
            ("!!env.SKIP != ('false')", &[BOOLEANS]),
            ("always() == 'true'", &[BOOLEANS]),
            ("'true' == (env.A == 'x')", &[BOOLEANS]),
            ("(env.A && always()) == 'true'", &[BOOLEANS]),
            ("(env.A && always()) == true", &[BOOLEANS]),
            (
                "env.A == 'x' && (env.B == 'y' || env.C == true)",
                &[BOOLEANS],
            ),
            ("matrix.on == 'true'", &[MATRIX, BOOLEANS]),
            ("matrix.on", &[MATRIX]),
            ("!matrix.on && success()", &[MATRIX]),
            ("env.DEPLOY == 'true'", &[]),
            ("${{ env.DEPLOY == 'x == true' }}", &[]),
            ("(env.A == 'x') == true", &[]),
            ("!(env.A == 'x') != !env.B", &[]),
            ("success() || env.DEPLOY != ''", &[]),
            ("env.CITY == 'évry'", &[LETTERS]),
            ("env.ARROW == '→'", &[]),
            ("env.A == env.B", &[LETTERS]),
            ("(env.A || 'x') == env.B", &[LETTERS]),
            ("startsWith(github.ref, 'refs/tags/v')", &[FUNCTIONS]),
            ("!ENDSWITH('Release', env.A)", &[FUNCTIONS]),
            ("contains(env.A, always())", &[FUNCTIONS]),
            ("contains(env.A == 'x', '1.')", &[]),
            ("contains(github.ref_name, '.') && failure()", &[]),
            (
                "contains(github.ref, 'v') == 'true'",
                &[FUNCTIONS, BOOLEANS],
            ),
            ("format('x') == ''", &[UNREAD]),
            ("env.COUNT == 5", &[UNREAD]),
            ("env.COUNT < 'x'", &[UNREAD]),
            ("env.A != null", &[UNREAD]),
            ("NaN", &[UNREAD]),
            ("contains(needs.*.result, 'failure')", &[UNREAD]),
            ("needs.*.result", &[UNREAD]),
            ("env.A == 'x' == true", &[UNREAD]),
            ("contains(env.A)", &[UNREAD]),
            ("(env.A", &[UNREAD]),
            ("== true", &[UNREAD]),
            (deep.as_str(), &[UNREAD]),
            ("'never closed", &[]),
            ("", &[]),
        ] {
            let found = answered_otherwise_before(condition);
            assert!(
                found.len() == expected.len()
                    && found
                        .iter()
                        .zip(expected)
                        .all(|(found, start)| found.starts_with(start)),
                "{}: {found:?}",
                &condition[..condition.len().min(60)]
            );
            assert_eq!(readable_before(condition), expected != [UNREAD]);
        }
    }

    /// `ı` has a capital of ASCII, and no text of ASCII equals one with it.
    #[test]
    fn a_text_of_ascii_equals_no_other_letters() {
        for (left, right, equal) in [("maın", "MAIN", false), ("évry", "ÉVRY", true)] {
            let text = |text: &str| Value::String(text.to_owned());
            assert_eq!(same(&text(left), &text(right)), equal, "{left}");
        }
    }

    #[test]
    fn status_functions_are_read_outside_strings() {
        assert_eq!(
            status_functions("${{ failure() && github.ref == 'always()' }}"),
            ["failure".to_string()].into()
        );
        assert!(status_functions("github.ref == 'failure()'").is_empty());
        assert!(runs_after_failure("Always()"));
        assert!(runs_after_failure("!cancelled()"));
        assert!(!runs_after_failure(
            "success() && needs.a.result == 'success'"
        ));
        assert!(!runs_after_failure("needs.a.result == 'failure'"));
    }

    /// A quote inside a literal is doubled, as on GitHub and as the `vars.*`
    /// and action-input substitutions write it; a backslash is text.
    #[test]
    fn a_doubled_quote_is_one_quote_of_the_literal() {
        let context = HashMap::from([("github.ref_name".into(), "it's".into())]);
        assert!(evaluate_condition("github.ref_name == 'it''s'", &context).unwrap());
        assert_eq!(
            evaluate_text("'C:\\' || 'x'", &context).unwrap(),
            "C:\\",
            "a backslash does not escape the closing quote"
        );
        assert_eq!(evaluate_text("''''", &context).unwrap(), "'");
        assert!(validate_condition("'it's'").is_err());
    }

    /// An expression of a few hundred bytes cannot ask for more memory or time
    /// than the server has: whoever pushes a workflow has it evaluated there.
    #[test]
    fn what_an_expression_makes_and_reads_has_a_limit() {
        let ten = "{0}".repeat(10);
        let nested = |levels: usize| {
            (0..levels).fold("'0123456789'".to_owned(), |inner, _| {
                format!("format('{ten}', {inner})")
            })
        };
        let long = "x".repeat(4096);
        let items = vec!["1"; 600].join(",");
        let half = format!("format('{}', '{long}')", "{0}".repeat(150));
        let refused = [
            nested(6),
            format!("join(fromJSON('[{items}]'), '{long}')"),
            format!("{half} == 'a' || {half} == 'a'"),
            format!("true{}", " && true".repeat(11_000)),
        ];
        for condition in &refused {
            for checked in [
                validate_condition(condition),
                validate_step_condition(condition),
                evaluate_text(condition, &HashMap::new()).map(|_| ()),
            ] {
                let error = checked.expect_err(&condition[..40]);
                let error = format!("{error:#}");
                assert!(error.contains("at most"), "{error}");
                assert!(error.len() < 400, "{}", error.len());
            }
        }
        for condition in [
            format!("{} != ''", nested(4)),
            half.clone(),
            format!("true || {}", nested(6)),
            format!("true{}", " && true".repeat(1000)),
        ] {
            validate_condition(&condition).unwrap();
        }

        let big = "steps.a.outputs.big".to_owned();
        let context = HashMap::from([(big.clone(), "y".repeat(1024 * 1024))]);
        let read = |times: usize| {
            let condition = vec![format!("{big} == 'x'"); times].join(" || ");
            evaluate_step_condition(&condition, &context, StepStatus::default())
        };
        assert!(!read(10).unwrap());
        assert!(format!("{:#}", read(20).unwrap_err()).contains("at most"));
    }

    /// card_f0006aad6f01: the values, the operators and the functions of
    /// GitHub's expressions, each case checked against its documentation or the
    /// runner's own evaluator.
    #[test]
    fn an_expression_reads_as_on_github() {
        let context = HashMap::from(
            [
                ("github.ref_name", "main"),
                ("github.sha", "abc"),
                ("env.COUNT", "18"),
                ("steps.build.outcome", "success"),
                ("steps.test.outcome", "failure"),
                ("steps.build.outputs.version", "18"),
                ("steps.build.outputs.list", r#"["a", "B", 3]"#),
                (
                    "steps.build.outputs.tree",
                    r#"{"a": {"b": [1, 2]}, "c": {"b": [3]}}"#,
                ),
                ("needs.a.result", "success"),
                ("needs.b.result", "skipped"),
                ("needs.a.outputs.version", "1"),
                ("needs.b.outputs.version", "2"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        let mut wrong = Vec::new();
        for (condition, expected) in [
            // Numbers, and what is cast to one.
            ("1 < 2", true),
            ("2 < 1", false),
            ("2 <= 2 && 2 >= 2", true),
            ("env.COUNT > 9", true),
            ("steps.build.outputs.version == 18", true),
            ("-1 < 0", true),
            ("+1.5 == 1.50", true),
            (".5 == 0.5", true),
            ("1e3 == 1000", true),
            ("0xff == 255 && 0o17 == 15", true),
            ("0", false),
            ("-0", false),
            ("3", true),
            ("true > false", true),
            // A text is ordered as text, without its case.
            ("'18' < '9'", true),
            ("'a' < 'B'", true),
            ("'b' >= 'B'", true),
            // No order, and no equality, with what is no number.
            ("'x' < 1", false),
            ("'x' >= 1", false),
            ("'x' == 1", false),
            ("'x' != 1", true),
            ("null == ''", true),
            ("null == 0", true),
            ("null == false", true),
            ("null == 'null'", false),
            ("null", false),
            ("!null", true),
            ("null == null && null < 1 && null > -1 && null <= 0", true),
            ("null < null", false),
            (
                "'' == 0 && '' == false && '' < 1 && '' > -1 && '' <= 0",
                true,
            ),
            ("' 42 ' == 42 && '0x10' == 16", true),
            ("1e400 == Infinity && -Infinity < 0", true),
            ("NaN == NaN || NaN < 1 || NaN > 1", false),
            ("NaN != NaN && !NaN", true),
            // `&&` before `||`, and either gives back an operand.
            ("true || false && false", true),
            ("('a' || 'b') == 'a' && ('' || 'b') == 'b'", true),
            ("('a' && 'b') == 'b' && ('' && 'b') == ''", true),
            ("(0 || 5) == 5 && (NaN || 'a') == 'a'", true),
            // The left pair first, and an order before an equality.
            ("1 == 1 == true", true),
            ("3 == 3 == 3", false),
            ("1 < 2 == true", true),
            ("true == 1 < 2", true),
            ("3 > 2 > 1", false),
            // An index is a name.
            ("github['ref_name'] == 'main'", true),
            (
                "github[ 'ref_name' ] == \"it's [\" || github['sha'] == 'abc'",
                true,
            ),
            ("steps['build'].outputs['version'] == '18'", true),
            ("'github[''sha'']' == 'github.sha'", false),
            // An output and a step have one name in any case.
            ("steps.build.outputs.VERSION == '18'", true),
            ("steps.Build.outcome == 'success'", true),
            // A filter is a list.
            ("contains(needs.*.result, 'skipped')", true),
            ("contains(needs.*.result, 'failure')", false),
            ("contains(steps.*.outcome, 'failure')", true),
            ("contains(steps[*].outcome, 'FAILURE')", true),
            ("contains(needs.*.outputs.version, 2)", true),
            ("contains(steps.build.outputs.*, '18')", true),
            ("join(needs.*.result, '-') == 'success-skipped'", true),
            ("join(needs.*.result) == 'success,skipped'", true),
            ("needs.*.result", true),
            ("needs.*.result == needs.*.result", false),
            // Functions.
            ("format('{0}-{1}', github.ref_name, 5) == 'main-5'", true),
            ("format('{{{0}}}', 'x') == '{x}'", true),
            ("format('{0}{0}', true) == 'truetrue'", true),
            ("format('{0}', null) == ''", true),
            ("format('{0}', 0.1) == '0.1'", true),
            ("format('{0}', 1e20) == '1E+20'", true),
            ("format('{0}', 0.00001) == '1E-05'", true),
            ("format('{0}', 100000000000000) == '100000000000000'", true),
            ("join('one', '-') == 'one'", true),
            ("fromJSON('true') == true", true),
            ("fromJSON('\"18\"') == '18'", true),
            ("fromJSON(steps.build.outputs.version) > 9", true),
            (
                "contains(fromJSON('[\"push\", \"main\"]'), github.ref_name)",
                true,
            ),
            ("contains(fromJSON(steps.build.outputs.list), 'b')", true),
            ("contains(fromJSON(steps.build.outputs.list), '3')", true),
            ("fromJSON(steps.build.outputs.list)[1] == 'b'", true),
            ("fromJSON(steps.build.outputs.list)[9] == null", true),
            ("fromJSON(steps.build.outputs.tree).A.b[1] == 2", true),
            ("fromJSON(steps.build.outputs.tree)['a']['b'][0] == 1", true),
            (
                "join(fromJSON(steps.build.outputs.tree).*.b[0]) == '1,3'",
                true,
            ),
            // An index behind a filter is asked of every element, and
            // parentheses change nothing.
            (
                "join((fromJSON(steps.build.outputs.tree).*.b)[0]) == '1,3'",
                true,
            ),
            ("join(needs.*.result[0]) == ''", true),
            ("join((needs.*.result)[0]) == ''", true),
            // The whole part of a number, and what is cast to one.
            ("fromJSON(steps.build.outputs.list)[1.5] == 'b'", true),
            ("fromJSON(steps.build.outputs.list)[''] == 'a'", true),
            ("fromJSON(steps.build.outputs.list)[-1] == null", true),
            (
                "join(fromJSON(steps.build.outputs.tree).*.b.*) == '1,2,3'",
                true,
            ),
            (
                "fromJSON(steps.build.outputs.tree).nobody.nothing == ''",
                true,
            ),
            (
                "case(github.ref_name == 'dev', 1, github.ref_name == 'main', 2, 3) == 2",
                true,
            ),
            ("case(false, 1, 3) == 3", true),
            ("CASE(true, 'x', 3) == 'X'", true),
            // What has no say is not evaluated.
            ("true || fromJSON('') == 1", true),
            ("false && fromJSON('')", false),
            ("case(true, 1, fromJSON('')) == 1", true),
            ("case(false, fromJSON(''), true, 2, 'x') == 2", true),
        ] {
            if let Err(error) = validate_step_condition(condition) {
                wrong.push(format!("{condition}: {error:#}"));
                continue;
            }
            match evaluate_condition(condition, &context) {
                Ok(value) if value == expected => {}
                other => wrong.push(format!("{condition}: {other:?}")),
            }
        }
        // Never an answer: neither when the workflow is read, nor later.
        for refused in [
            "toJSON(github.ref)",
            "hashFiles()",
            "1x == 1",
            "secrets.TOKEN == ''",
            "-0x1 == -1",
            "1 <",
            "< 1",
            "github[0]",
            "github.*",
            "matrix[env.COUNT] == 1",
            "steps.*.nothing",
            "needs['a b'].result == ''",
            "fromJSON('x')",
            "fromJSON()",
            "format()",
            "format('{1}', 'a')",
            "format('{0', 'a')",
            "format('0}', 'a')",
            "format('{0:x}', 'a')",
            "join()",
            "join('a', 'b', 'c')",
            "case(true, 1)",
            "case(true, 1, false, 2)",
            "case('x', 1, 2)",
            "fromJSON('[1]')[0",
        ] {
            if validate_step_condition(refused).is_ok() {
                wrong.push(format!("{refused} is accepted"));
            }
        }
        // What only its value can spoil is found when there is one.
        for spoiled in [
            "fromJSON(env.NOBODY)",
            // An input this run does not have, as it is written in.
            "fromJSON('')",
            "fromJSON(github.ref_name)",
            "case(github.ref_name, 1, 2)",
        ] {
            if let Err(error) = validate_step_condition(spoiled) {
                wrong.push(format!("{spoiled}: {error:#}"));
            }
            if let Ok(value) = evaluate_condition(spoiled, &context) {
                wrong.push(format!("{spoiled} is {value}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn hash_files_and_runner_os_work_in_step_expressions_and_are_refused_in_jobs() {
        // Refused at job level (no workspace or runner OS yet).
        assert!(validate_condition("hashFiles('**/Cargo.lock') != ''").is_err());
        assert!(validate_job_condition("hashFiles('**/Cargo.lock') != ''").is_err());
        assert!(validate_condition("runner.os == 'Linux'").is_err());
        assert!(validate_job_condition("runner.os == 'Linux'").is_err());

        // Accepted in step conditions and step text expressions.
        validate_step_condition("hashFiles('**/Cargo.lock') != '' && runner.os == 'Linux'")
            .unwrap();
        validate_step_text_expression("hashFiles('**/Cargo.lock')", |_| false).unwrap();
        validate_step_text_expression("runner.os", |_| false).unwrap();
        assert!(calls_hash_files("hashFiles('**/Cargo.lock') != ''"));
        assert!(!calls_hash_files("'hashFiles()' == 'x'"));
        assert!(reads_runner_os("runner.os == 'Linux'"));
        assert!(reads_runner_os("RUNNER.OS"));

        // Evaluated against a real workspace.
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("Cargo.lock"), b"lock-v1").unwrap();
        let mut ctx = HashMap::new();
        ctx.insert("runner.os".to_owned(), "Linux".to_owned());
        let stop = crate::packing::Stop::default();
        assert!(evaluate_step_condition_with_workspace(
            "runner.os == 'Linux' && hashFiles('**/Cargo.lock') != ''",
            &ctx,
            StepStatus::default(),
            Some(ws.path()),
            &stop,
        )
        .unwrap());
        assert!(!evaluate_step_condition_with_workspace(
            "hashFiles('**/missing.lock') != ''",
            &ctx,
            StepStatus::default(),
            Some(ws.path()),
            &stop,
        )
        .unwrap());
        let mut calls = 4;
        let digest = evaluate_step_text_with_workspace(
            "hashFiles('**/Cargo.lock')",
            &ctx,
            ws.path(),
            &stop,
            &mut calls,
        )
        .unwrap();
        assert_eq!(digest.len(), 64);
        assert_eq!(calls, 3);
    }

    #[test]
    fn event_fields_stay_in_sync_with_context_keys_and_runner_owned_vars() {
        for field in &crate::event_context::EVENT_FIELDS {
            assert!(
                GITHUB_CONTEXT_KEYS.contains(&field.expression),
                "missing {} in GITHUB_CONTEXT_KEYS",
                field.expression
            );
            assert!(
                crate::job_environment::RUNNER_OWNED_VARIABLES.contains(&field.env_var),
                "missing {} in RUNNER_OWNED_VARIABLES",
                field.env_var
            );
        }
    }

    /// The value of an expression reads the fields of an event as its condition
    /// does.
    #[test]
    fn a_value_reads_the_fields_of_an_event_in_their_types() {
        let mut ctx = HashMap::from([
            (
                "github.event.pull_request.number".to_string(),
                "42".to_string(),
            ),
            ("github.event.action".to_string(), "42".to_string()),
        ]);
        for name in [
            "github.event.pull_request.draft",
            "github.event.release.draft",
            "github.event.release.prerelease",
        ] {
            for (held, expression, text) in [
                ("false", "NAME && 'a' || 'b'", "b"),
                ("true", "NAME && 'a' || 'b'", "a"),
                ("false", "NAME != true", "true"),
                ("true", "NAME != true", "false"),
                ("false", "!NAME", "true"),
                ("true", "NAME == 'true'", "false"),
                ("true", "NAME", "true"),
                ("", "NAME", ""),
                ("", "NAME && 'a' || 'b'", "b"),
            ] {
                ctx.insert(name.to_string(), held.to_string());
                let expression = expression.replace("NAME", name);
                assert_eq!(
                    evaluate_text(&expression, &ctx).unwrap(),
                    text,
                    "{expression} with {held:?}"
                );
            }
            ctx.insert(name.to_string(), "false".to_string());
            assert_eq!(
                evaluate_value(name, &ctx).unwrap().0,
                serde_json::json!(false)
            );
        }
        let value = |input: &str| evaluate_value(input, &ctx).unwrap().0;
        let number = "github.event.pull_request.number";
        assert_eq!(value(number), serde_json::json!(42));
        assert_eq!(value(&format!("{number} > 9")), serde_json::json!(true));
        assert_eq!(value("github.event.action"), serde_json::json!("42"));
        assert!(evaluate_text("github.event.bogus", &ctx).is_err());
        assert!(evaluate_value("env.UNSET", &ctx).is_err());

        for (input, hands_on) in [
            (number.to_string(), true),
            (format!("{number} || 'none'"), true),
            (format!("{number} == 42"), false),
            ("fromJSON('5')".to_string(), false),
            ("github.event.bogus".to_string(), false),
        ] {
            assert_eq!(hands_on_a_name(&input, &ctx), hands_on, "{input}");
        }
    }

    #[test]
    fn event_boolean_and_number_fields_evaluate_with_typed_semantics_and_unknown_fields_fail() {
        let mut ctx = HashMap::new();
        ctx.insert("github.event.pull_request.draft".into(), "false".into());
        ctx.insert("github.event.pull_request.number".into(), "42".into());
        ctx.insert("github.event.release.prerelease".into(), "true".into());
        ctx.insert("github.event.release.draft".into(), String::new());

        assert!(evaluate_condition("!github.event.pull_request.draft", &ctx).unwrap());
        assert!(evaluate_condition("github.event.pull_request.draft == false", &ctx).unwrap());
        assert!(!evaluate_condition("github.event.pull_request.draft", &ctx).unwrap());
        assert!(evaluate_condition("github.event.pull_request.number == 42", &ctx).unwrap());
        assert!(evaluate_condition("github.event.pull_request.number > 10", &ctx).unwrap());
        assert!(evaluate_condition("github.event.release.prerelease", &ctx).unwrap());
        assert!(!evaluate_condition("!github.event.release.prerelease", &ctx).unwrap());
        // Absent boolean evaluates as null (falsy).
        assert!(evaluate_condition("!github.event.release.draft", &ctx).unwrap());
        assert!(evaluate_condition("github.event.release.draft == null", &ctx).unwrap());

        // Unknown github.event.* fields remain refused by name.
        for unknown in [
            "github.event.pull_request.unknown_field == 'x'",
            "github.event.bogus == 'y'",
            "github.event.release.author.login == 'z'",
        ] {
            assert!(
                validate_condition(unknown).is_err(),
                "unknown event expression must be refused: {unknown}"
            );
        }
    }

    #[test]
    fn reads_event_context_detects_new_event_fields_and_ignores_schedule_and_literals() {
        assert!(reads_event_context("!github.event.pull_request.draft"));
        assert!(reads_event_context("github.event.action == 'opened'"));
        assert!(reads_event_context(
            "GITHUB.EVENT.RELEASE.PRERELEASE == false"
        ));
        assert!(reads_event_context(
            "${{ github.event.pull_request.number > 0 }}"
        ));
        // Pre-existing protocol <= 10 fields and quoted literals do not require protocol 13.
        assert!(!reads_event_context("github.event.schedule == '0 0 * * *'"));
        assert!(!reads_event_context("github.ref == 'refs/heads/main'"));
        assert!(!reads_event_context(
            "env.X == 'github.event.pull_request.draft'"
        ));
        assert!(!reads_event_context("success()"));
    }

    /// Review 309 (#6.2): `end_of_expression` must treat double-quoted strings
    /// (including apostrophes and `}}` inside them, and doubled `""`) as quoted
    /// literals, matching `rewrite_action_status` and `expression_body`.
    #[test]
    fn end_of_expression_respects_double_quotes() {
        let s1 = " env.A == \"don't\" }} tail";
        assert_eq!(end_of_expression(s1), Some(s1.find("}}").unwrap()));
        let s2 = " env.A == \"}}\" }} tail";
        assert_eq!(end_of_expression(s2), Some(s2.rfind("}}").unwrap()));
        let s3 = " env.A == \"a\"\"}}b\" }} tail";
        assert_eq!(end_of_expression(s3), Some(s3.rfind("}}").unwrap()));
    }
}
