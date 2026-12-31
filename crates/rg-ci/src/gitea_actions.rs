//! Gitea Actions / GitHub Actions workflow compatibility layer.
//!
//! Parses `.gitea/workflows/*.yml` or `.github/workflows/*.yml` (GitHub
//! Actions-compatible format) and
//! translates them into Plombir Git's internal `CiConfig` model.
//!
//! Supported features:
//! - `on: push`, `on: pull_request` triggers with branch filtering
//! - `on: schedule` cron entries, run from the default branch by
//!   `rg_core::ci::schedule`
//! - `jobs.<id>.runs-on` → runner tags
//! - `jobs.<id>.steps[].run` → script commands
//! - workflow/job `defaults.run.working-directory` and per-step
//!   `working-directory` → isolated step directories
//! - `jobs.<id>.steps[].uses` → `actions/checkout` is implicit, `actions/cache` and
//!   `actions/upload-artifact` are native; composite actions are written into the job
//!   as steps by `crate::actions` before the workflow is checked
//! - `jobs.<id>.container.image`, or `jobs.<id>.container` alone → Docker image
//! - `jobs.<id>.env` → environment variables
//! - `jobs.<id>.needs` → stage ordering (implicit via dependency graph)
//! - Repository-local reusable workflows with `on: workflow_call`, inputs, inherited secrets, and dependency rewriting
//! - Basic `${{ }}` expression substitution

use crate::budget::Budget;
use anyhow::{Context, Result};
use rg_process::ci_condition::{end_of_expression, whole_expression};
use rg_process::ci_steps::{is_a_mark, named};
use rg_process::step_text::{given_in, GIVEN};
use rg_process::step_text::{EnvReads, TextPiece};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use indexmap::IndexMap;

use crate::config::{
    ActionExpression, ActionJobTemplates, ActionPlace, ActionTemplate, ActionTemplatePart,
    ArtifactsConfig, AtRunTime, CacheActionSpec, CacheConfig, CiConfig, ConcurrencyConfig,
    DecidedAction, DownloadActionSpec, JobConfig, UploadActionOptions, VariantAction,
};

/// A parsed Gitea Actions workflow file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaWorkflow {
    /// Workflow name (optional, defaults to filename).
    pub name: Option<String>,

    /// `run-name:`, what a run of this workflow is shown under in the pipeline
    /// list instead of the workflow's name — `Deploy ${{ inputs.target }}`.
    /// Reads `github.*`, `inputs.*` and `github.event.inputs.*`, rendered once
    /// per run by [`GiteaWorkflow::render_run_name`] (card_9f345eccf1e3).
    #[serde(rename = "run-name")]
    pub run_name: Option<String>,

    /// Event triggers.
    pub on: WorkflowTriggers,

    /// Job definitions, in the order of the file.
    pub jobs: IndexMap<String, GiteaJob>,

    /// Concurrency control (optional): a mapping, or its group alone.
    #[serde(default, deserialize_with = "deserialize_concurrency")]
    pub concurrency: Option<GiteaConcurrency>,

    /// Workflow-level environment variables.
    #[serde(default, deserialize_with = "deserialize_scalar_string_map")]
    pub env: HashMap<String, String>,

    /// Defaults inherited by every `run:` step unless a job or step overrides
    /// them.
    pub defaults: Option<GiteaDefaults>,

    /// What every job's `CI_JOB_TOKEN` may do unless the job says otherwise
    /// ([`crate::permissions`]).
    pub permissions: Option<serde_json::Value>,

    /// Values of the `inputs` context after the declaring trigger schema has
    /// supplied defaults and checked the caller. They are kept typed while a
    /// reusable workflow is expanded, then exposed to executable jobs through
    /// the runner's existing `INPUT_*` vocabulary.
    #[serde(skip)]
    resolved_inputs: HashMap<String, GiteaInputValue>,

    /// Those of `resolved_inputs` a dispatch gave that it declares a `number`:
    /// texts, as on GitHub, that a call may still take for a number. An input of
    /// the same name a call gave is what the call says it is.
    #[serde(skip)]
    dispatched_numbers: BTreeSet<String>,

    /// What this file may still grow by; every file of a run has the same one.
    #[serde(skip)]
    pub(crate) budget: Budget,
}

/// Workflow trigger definitions.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum WorkflowTriggers {
    /// Simple trigger: `on: push`
    Simple(String),
    /// Single event with config: `on: { push: { branches: [main] } }`
    Single(Box<WorkflowTriggerSingle>),
    /// Array of event names: `on: [push, pull_request]`
    Array(Vec<String>),
}

impl WorkflowTriggers {
    /// The trigger names this workflow declares, whichever shape `on:` took.
    ///
    /// The `Single` arm destructures exhaustively on purpose: a trigger field
    /// added to [`WorkflowTriggerSingle`] without a line here stops compiling,
    /// which is the whole mechanism that keeps a parsed-but-unrunnable trigger
    /// from going unnoticed a fourth time.
    fn declared(&self) -> Vec<String> {
        match self {
            Self::Simple(name) => vec![name.clone()],
            Self::Array(names) => names.clone(),
            Self::Single(trigger) => {
                let WorkflowTriggerSingle {
                    push,
                    pull_request,
                    pull_request_target,
                    merge_group,
                    release,
                    schedule,
                    workflow_dispatch,
                    workflow_call,
                    other,
                } = trigger.as_ref();
                [
                    push.is_some().then_some("push"),
                    pull_request.is_some().then_some(PULL_REQUEST_TRIGGER),
                    pull_request_target
                        .is_some()
                        .then_some(PULL_REQUEST_TARGET_TRIGGER),
                    merge_group.is_some().then_some(MERGE_GROUP_TRIGGER),
                    release.is_some().then_some(RELEASE_TRIGGER),
                    schedule.is_some().then_some(SCHEDULE_TRIGGER),
                    workflow_dispatch
                        .is_some()
                        .then_some(rg_core::ci::WORKFLOW_DISPATCH_EVENT),
                    workflow_call.is_some().then_some(WORKFLOW_CALL_TRIGGER),
                ]
                .into_iter()
                .flatten()
                .map(str::to_string)
                // Sorted so the refusal below reads the same on every run —
                // `HashMap` iteration order is not stable across processes.
                .chain({
                    let mut rest = other.keys().cloned().collect::<Vec<_>>();
                    rest.sort();
                    rest
                })
                .collect()
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowTriggerSingle {
    /// `on:\n  push:` — a trigger with no filters — is the same declaration as
    /// `on: push`, and a plain `Option<EventFilter>` reads its empty value as
    /// *absent*. The matcher then answered "this workflow is not triggered by
    /// push" for a file that plainly asks for it. Same defect, same line shape,
    /// as the manual trigger in card_e87a1b6f9633; found by the round-trip test
    /// that asks the matcher about every event the canon names.
    #[serde(default, deserialize_with = "deserialize_present_filter")]
    pub push: Option<EventFilter>,
    #[serde(default, deserialize_with = "deserialize_present_filter")]
    pub pull_request: Option<EventFilter>,
    #[serde(
        rename = "pull_request_target",
        default,
        deserialize_with = "deserialize_present_filter"
    )]
    pub pull_request_target: Option<EventFilter>,
    /// The merge queue's speculative-merge event.
    ///
    /// The queue runs a trial merge of the pull request, so it takes the
    /// workflows the PR itself declares — `on: pull_request` has always matched
    /// it. What did not work was the spelling GitHub's own documentation uses:
    /// `on:\n  merge_group:` had no field to land in, so it fell into `other`,
    /// passed validation (`merge_group` *is* an event a producer emits), and
    /// then matched nothing — a repository whose CI is written that way got no
    /// merge-queue checks at all, with no error anywhere (card_69d4f18b0b23).
    #[serde(default, deserialize_with = "deserialize_present_filter")]
    pub merge_group: Option<EventFilter>,
    /// Release publication trigger (`on: release` / `on: { release: { types: [...] } }`).
    #[serde(default, deserialize_with = "deserialize_present_filter")]
    pub release: Option<EventFilter>,
    /// `on: schedule`, kept as the YAML the author wrote.
    ///
    /// Not deserialized into a typed list: [`WorkflowTriggers`] is untagged, so
    /// a wrongly shaped entry would collapse into serde's context-free "did not
    /// match any variant", and an empty `schedule:` would read as absent.
    /// [`schedule_entries`] judges the value instead, naming the entry and the
    /// field it cannot honour.
    #[serde(default, deserialize_with = "deserialize_present_value")]
    pub schedule: Option<serde_json::Value>,
    /// Manual runs. Read with the same "present, even if empty" deserializer as
    /// `workflow_call`: the usual spelling is a bare `workflow_dispatch:` with
    /// nothing under it, which plain `Option` turns into `None` — and a trigger
    /// that reads as absent is a Run button that answers "no workflow is
    /// triggered by this event" for a perfectly valid file (card_e87a1b6f9633).
    #[serde(default, deserialize_with = "deserialize_present_trigger")]
    pub workflow_dispatch: Option<GiteaTriggerDeclaration>,
    #[serde(default, deserialize_with = "deserialize_present_trigger")]
    pub workflow_call: Option<GiteaTriggerDeclaration>,
    /// Every other key under `on:`.
    ///
    /// Serde drops unknown fields by default, which for an `on:` clause means
    /// `on:\n  release:\n    types: [published]` deserialized into a trigger set
    /// that declares *nothing* — indistinguishable from an empty `on:`. Keeping
    /// the keys is what lets `validate_supported_triggers` refuse the workflow
    /// by the name its author actually wrote (card_c8f24edaee89).
    #[serde(flatten)]
    pub other: HashMap<String, serde_json::Value>,
}

/// The schema-bearing body shared by `workflow_dispatch` and `workflow_call`.
///
/// The two triggers allow different input types, which is checked below. A
/// flattened remainder is deliberate: [`WorkflowTriggers`] is untagged, so a
/// nested `deny_unknown_fields` error would otherwise collapse into serde's
/// context-free "did not match any variant" instead of naming the author's
/// qualified key.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GiteaTriggerDeclaration {
    #[serde(default)]
    inputs: HashMap<String, GiteaInputDefinition>,
    /// What a call leaves ([`declared_call_outputs`]). Kept as it is written, so
    /// that a wrong entry is named and not taken for another shape of `on:`.
    outputs: Option<serde_json::Value>,
    #[serde(flatten)]
    other: HashMap<String, serde_json::Value>,
}

/// The `on.workflow_call.outputs` of a workflow: name → value, as written. `Err`
/// is every key of it that is wrong.
fn declared_call_outputs(
    outputs: Option<&serde_json::Value>,
) -> std::result::Result<BTreeMap<String, String>, Vec<String>> {
    let at = |key: &str| format!("{WORKFLOW_CALL_TRIGGER}.outputs{key}");
    let entries = match outputs {
        None | Some(serde_json::Value::Null) => return Ok(BTreeMap::new()),
        Some(serde_json::Value::Object(entries)) => entries,
        Some(_) => return Err(vec![format!("{} (expected a mapping)", at(""))]),
    };
    let mut declared = BTreeMap::new();
    let mut issues = Vec::new();
    for (name, definition) in entries {
        if !rg_process::ci_steps::valid_runtime_name(name) {
            issues.push(format!(
                "{}: an output name is a letter or `_`, then letters, digits, `-` and `_`",
                at(&format!(".{name}"))
            ));
        }
        let Some(definition) = definition.as_object() else {
            issues.push(format!("{} (expected a mapping)", at(&format!(".{name}"))));
            continue;
        };
        issues.extend(
            definition
                .keys()
                .filter(|key| !matches!(key.as_str(), "description" | "value"))
                .map(|key| at(&format!(".{name}.{key}"))),
        );
        match definition.get("value") {
            Some(serde_json::Value::String(value)) => {
                declared.insert(name.clone(), value.clone());
            }
            Some(value @ (serde_json::Value::Number(_) | serde_json::Value::Bool(_))) => {
                declared.insert(name.clone(), value.to_string());
            }
            _ => issues.push(format!("{} (required)", at(&format!(".{name}.value")))),
        }
    }
    if issues.is_empty() {
        Ok(declared)
    } else {
        Err(issues)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GiteaInputDefinition {
    /// Metadata is preserved and used in a missing-required diagnostic. It does
    /// not change the value delivered to a job.
    description: Option<String>,
    #[serde(default)]
    required: bool,
    #[serde(rename = "type")]
    input_type: Option<GiteaInputType>,
    default: Option<GiteaInputValue>,
    options: Option<Vec<String>>,
    #[serde(flatten)]
    other: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GiteaInputType {
    Boolean,
    Choice,
    Number,
    Environment,
    String,
    Unknown(String),
}

impl GiteaInputType {
    fn as_str(&self) -> &str {
        match self {
            Self::Boolean => "boolean",
            Self::Choice => "choice",
            Self::Number => "number",
            Self::Environment => "environment",
            Self::String => "string",
            Self::Unknown(value) => value,
        }
    }

    fn implicit_default(&self, options: Option<&[String]>) -> GiteaInputValue {
        match self {
            Self::Boolean => GiteaInputValue::Boolean(false),
            Self::Number => GiteaInputValue::Number(serde_json::Number::from(0)),
            Self::Choice => GiteaInputValue::String(
                options
                    .and_then(|values| values.first())
                    .cloned()
                    .unwrap_or_default(),
            ),
            Self::Environment | Self::String | Self::Unknown(_) => {
                GiteaInputValue::String(String::new())
            }
        }
    }

    fn parses_manual_value(&self, value: &str) -> Option<GiteaInputValue> {
        match self {
            Self::Boolean => match value {
                "true" => Some(GiteaInputValue::Boolean(true)),
                "false" => Some(GiteaInputValue::Boolean(false)),
                _ => None,
            },
            Self::Number => value
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .and_then(|_| rg_core::yaml::from_str::<serde_json::Number>(value).ok())
                .map(GiteaInputValue::Number),
            Self::Choice | Self::Environment | Self::String => {
                Some(GiteaInputValue::String(value.to_owned()))
            }
            Self::Unknown(_) => None,
        }
    }
}

impl<'de> Deserialize<'de> for GiteaInputType {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "boolean" => Self::Boolean,
            "choice" => Self::Choice,
            "number" => Self::Number,
            "environment" => Self::Environment,
            "string" => Self::String,
            _ => Self::Unknown(value),
        })
    }
}

/// Scalar input values retain their YAML type until the called schema has
/// checked it. Conversion to strings happens only at the runner environment
/// boundary, where every job variable is a string by contract.
#[derive(Debug, Clone, PartialEq)]
pub enum GiteaInputValue {
    String(String),
    Boolean(bool),
    Number(serde_json::Number),
}

impl GiteaInputValue {
    fn from_yaml(value: serde_json::Value) -> std::result::Result<Self, String> {
        match value {
            serde_json::Value::String(value) => Ok(Self::String(value)),
            serde_json::Value::Bool(value) => Ok(Self::Boolean(value)),
            serde_json::Value::Number(value) => Ok(Self::Number(value)),
            _ => Err("must be a string, number, or boolean".into()),
        }
    }

    fn as_string(&self) -> String {
        match self {
            Self::String(value) => value.clone(),
            Self::Boolean(value) => value.to_string(),
            Self::Number(value) => value.to_string(),
        }
    }
}

impl<'de> Deserialize<'de> for GiteaInputValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::from_yaml(value).map_err(serde::de::Error::custom)
    }
}

/// Event filter with optional branch/tag/path filtering, each a list of patterns
/// or a single one.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EventFilter {
    #[serde(default, deserialize_with = "deserialize_optional_string_or_vec")]
    pub branches: Option<Vec<String>>,
    #[serde(
        rename = "branches-ignore",
        default,
        deserialize_with = "deserialize_optional_string_or_vec"
    )]
    pub branches_ignore: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_string_or_vec")]
    pub tags: Option<Vec<String>>,
    #[serde(
        rename = "tags-ignore",
        default,
        deserialize_with = "deserialize_optional_string_or_vec"
    )]
    pub tags_ignore: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_string_or_vec")]
    pub paths: Option<Vec<String>>,
    #[serde(
        rename = "paths-ignore",
        default,
        deserialize_with = "deserialize_optional_string_or_vec"
    )]
    pub paths_ignore: Option<Vec<String>>,
    /// Keys the compatibility layer cannot honour.
    ///
    /// This cannot be `deny_unknown_fields`: [`WorkflowTriggers`] is untagged,
    /// so serde can collapse the useful nested error into "did not match any
    /// variant". Keeping the spelling lets `validate_supported_triggers` name
    /// the exact declaration the author must fix (card_444a8741da37).
    #[serde(flatten)]
    pub other: HashMap<String, serde_json::Value>,
}

const SUPPORTED_EVENT_FILTERS: &[&str] = &[
    "branches",
    "branches-ignore",
    "tags",
    "tags-ignore",
    "paths",
    "paths-ignore",
];

/// The longest `- cron:` value a workflow may declare.
///
/// The value is the key of the tick ledger (`ci_schedule_ticks`) and of a
/// scheduled pipeline's provenance, both `VARCHAR(255)`. A five-field cron
/// longer than that is a list nobody can read anyway.
const MAX_CRON_BYTES: usize = 255;

/// The `- cron:` entries of an `on: schedule` declaration, or the reason it
/// cannot be run, naming the entry.
///
/// GitHub gives an entry two keys, `cron` and `timezone`. Anything else under it —
/// and any value GitHub would not accept there — is refused here, where the file is
/// read, rather than parsed and never fired, or fired at another hour.
fn schedule_entries(
    value: &serde_json::Value,
) -> std::result::Result<Vec<rg_core::ci::ScheduleEntry>, String> {
    // `schedule:` with nothing under it is an empty list, not an absent key.
    let entries = match value {
        serde_json::Value::Null => &[][..],
        value => value
            .as_array()
            .ok_or("schedule must be a list of `- cron: '<five fields>'` entries")?,
    };
    if entries.is_empty() {
        return Err(
            "schedule declares no `- cron:` entry, so nothing would ever run the workflow".into(),
        );
    }
    let mut read = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let Some(entry) = entry.as_object() else {
            return Err(format!(
                "schedule[{index}] must be a mapping with a `cron:` key"
            ));
        };
        let mut unknown = entry
            .keys()
            .filter(|key| !["cron", "timezone"].contains(&key.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        unknown.sort();
        if !unknown.is_empty() {
            return Err(format!(
                "schedule[{index}] has unsupported key(s) {}; an entry has only `cron` and `timezone`",
                unknown.join(", ")
            ));
        }
        let Some(cron) = entry.get("cron").and_then(serde_json::Value::as_str) else {
            return Err(format!(
                "schedule[{index}].cron is required and must be a string"
            ));
        };
        if cron.len() > MAX_CRON_BYTES {
            return Err(format!(
                "schedule[{index}].cron is {} bytes long; it may be at most {MAX_CRON_BYTES}",
                cron.len()
            ));
        }
        rg_core::ci::cron::CronSchedule::parse(cron)
            .map_err(|reason| format!("schedule[{index}].cron `{cron}`: {reason}"))?;
        let timezone = match entry.get("timezone") {
            None => None,
            Some(value) => {
                let name = value
                    .as_str()
                    .ok_or_else(|| format!("schedule[{index}].timezone must be a string"))?;
                let zone = rg_core::ci::cron::TimeZone::named(name)
                    .map_err(|reason| format!("schedule[{index}].timezone `{name}`: {reason}"))?;
                Some(zone.name().to_string())
            }
        };
        let entry = rg_core::ci::ScheduleEntry {
            cron: cron.to_string(),
            timezone,
        };
        if entry.key().len() > MAX_CRON_BYTES {
            return Err(format!(
                "schedule[{index}]: `cron` and `timezone` may be at most {MAX_CRON_BYTES} bytes \
                 long together"
            ));
        }
        read.push(entry);
    }
    Ok(read)
}

/// `on:` names that are not events a producer emits.
///
/// `workflow_call` is the odd one out and the only one that is *allowed*: it
/// declares the file reusable rather than asking for a run, so a workflow that
/// names only it is correct even though nothing will ever trigger it directly.
const WORKFLOW_CALL_TRIGGER: &str = "workflow_call";

/// Longest `run-name:` a run is shown under, after rendering — the length of a
/// job's `name:`, which is shown the same way.
const RUN_NAME_MAX: usize = 255;
/// The `on:` spelling of [`rg_core::ci::pull_request::PULL_REQUEST_EVENT`].
const PULL_REQUEST_TRIGGER: &str = "pull_request";
/// The `on:` spelling of the merge queue's speculative-merge event.
const MERGE_GROUP_TRIGGER: &str = "merge_group";
/// The `on:` spelling of [`rg_core::ci::RELEASE_EVENT`].
const RELEASE_TRIGGER: &str = rg_core::ci::RELEASE_EVENT;
/// Parsed, matched by nothing: the workflow would be taken from the base branch
/// rather than from the PR's head, which no producer here does (card_c8f24edaee89).
const PULL_REQUEST_TARGET_TRIGGER: &str = "pull_request_target";
/// Emitted by `rg_core::ci::schedule`, one run per tick of one `- cron:` entry.
const SCHEDULE_TRIGGER: &str = rg_core::ci::SCHEDULE_EVENT;

/// Whether an `on:` name is something this engine can actually run.
fn is_runnable_trigger(name: &str) -> bool {
    rg_core::ci::PIPELINE_EVENTS.contains(&name) || name == WORKFLOW_CALL_TRIGGER
}

/// The events that GitHub starts a workflow for and nothing emits here: the
/// `on-mapping-strict` of its own workflow schema (`actions/languageservices`,
/// `workflow-v1.0.json`) without those of [`is_runnable_trigger`]. A repository
/// brought over from there has files for them. Any other name is a mistake.
const EVENTS_WITHOUT_A_SOURCE: [&str; 30] = [
    "branch_protection_rule",
    "check_run",
    "check_suite",
    "create",
    "delete",
    "deployment",
    "deployment_status",
    "discussion",
    "discussion_comment",
    "fork",
    "gollum",
    "image_version",
    "issue_comment",
    "issues",
    "label",
    "milestone",
    "page_build",
    "project",
    "project_card",
    "project_column",
    "public",
    "pull_request_comment",
    "pull_request_review",
    "pull_request_review_comment",
    PULL_REQUEST_TARGET_TRIGGER,
    "registry_package",
    "repository_dispatch",
    "status",
    "watch",
    "workflow_run",
];

pub(crate) fn is_without_a_source(name: &str) -> bool {
    EVENTS_WITHOUT_A_SOURCE.contains(&name)
}

/// The supported `on:` names, for an error message that tells the author what
/// to write instead.
pub(crate) fn supported_trigger_list() -> String {
    rg_core::ci::PIPELINE_EVENTS
        .iter()
        .copied()
        .chain(std::iter::once(WORKFLOW_CALL_TRIGGER))
        .collect::<Vec<_>>()
        .join(", ")
}

fn input_environment_name(name: &str) -> String {
    format!("INPUT_{}", name.to_ascii_uppercase().replace('-', "_"))
}

pub(crate) fn valid_input_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(byte) if byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn input_value_matches_type(value: &GiteaInputValue, input_type: &GiteaInputType) -> bool {
    matches!(
        (value, input_type),
        (GiteaInputValue::Boolean(_), GiteaInputType::Boolean)
            | (GiteaInputValue::Number(_), GiteaInputType::Number)
            | (
                GiteaInputValue::String(_),
                GiteaInputType::Choice | GiteaInputType::Environment | GiteaInputType::String
            )
    )
}

fn collect_trigger_input_schema_issues(
    trigger_name: &str,
    declaration: &GiteaTriggerDeclaration,
    is_dispatch: bool,
    issues: &mut Vec<String>,
) {
    issues.extend(
        declaration
            .other
            .keys()
            .map(|key| format!("{trigger_name}.{key}")),
    );
    if is_dispatch {
        // A run started by hand leaves nothing to anybody.
        issues.extend(
            declaration
                .outputs
                .as_ref()
                .map(|_| format!("{trigger_name}.outputs")),
        );
    } else if let Err(wrong) = declared_call_outputs(declaration.outputs.as_ref()) {
        issues.extend(wrong);
    }
    if is_dispatch && declaration.inputs.len() > 25 {
        issues.push(format!(
            "{trigger_name}.inputs declares {} entries (maximum: 25)",
            declaration.inputs.len()
        ));
    }

    let mut environment_names: HashMap<String, String> = HashMap::new();
    let mut names = declaration.inputs.keys().collect::<Vec<_>>();
    names.sort();
    for name in names {
        let definition = &declaration.inputs[name];
        let prefix = format!("{trigger_name}.inputs.{name}");
        if !valid_input_name(name) {
            issues.push(format!(
                "{prefix} has an invalid input name (expected letter/_ followed by letters, numbers, _ or -)"
            ));
        }
        let environment_name = input_environment_name(name);
        if let Some(previous) = environment_names.insert(environment_name.clone(), name.clone()) {
            issues.push(format!(
                "{prefix} collides with {trigger_name}.inputs.{previous} as {environment_name}"
            ));
        }
        issues.extend(definition.other.keys().map(|key| format!("{prefix}.{key}")));

        let input_type = match &definition.input_type {
            Some(input_type) => input_type,
            // GitHub defaults `workflow_dispatch` inputs without `type:` to `string`.
            // `workflow_call` inputs still require an explicit `type:`.
            None if is_dispatch => &GiteaInputType::String,
            None => {
                issues.push(format!("{prefix}.type (required)"));
                continue;
            }
        };
        let allowed = match input_type {
            GiteaInputType::Boolean | GiteaInputType::Number | GiteaInputType::String => true,
            GiteaInputType::Choice | GiteaInputType::Environment => is_dispatch,
            GiteaInputType::Unknown(_) => false,
        };
        if !allowed {
            let supported = if is_dispatch {
                "boolean, choice, number, environment, string"
            } else {
                "boolean, number, string"
            };
            issues.push(format!(
                "{prefix}.type={} (supported: {supported})",
                input_type.as_str()
            ));
            continue;
        }

        match (input_type, definition.options.as_deref()) {
            (GiteaInputType::Choice, Some([])) => {
                issues.push(format!(
                    "{prefix}.options (choice requires a non-empty list)"
                ));
            }
            (GiteaInputType::Choice, None) => {
                issues.push(format!("{prefix}.options (required for choice)"));
            }
            (GiteaInputType::Choice, Some(options)) => {
                let unique = options.iter().collect::<std::collections::HashSet<_>>();
                if unique.len() != options.len() {
                    issues.push(format!("{prefix}.options contains duplicate values"));
                }
            }
            (_, Some(_)) => issues.push(format!(
                "{prefix}.options (supported only when type is choice)"
            )),
            (_, None) => {}
        }

        if let Some(default) = &definition.default {
            if !input_value_matches_type(default, input_type) {
                issues.push(format!(
                    "{prefix}.default must have type {}",
                    input_type.as_str()
                ));
            } else if let (GiteaInputType::Choice, GiteaInputValue::String(value), Some(options)) =
                (input_type, default, definition.options.as_ref())
            {
                if !options.contains(value) {
                    issues.push(format!("{prefix}.default must be one of its options"));
                }
            }
        }
    }
}

fn undeclared_input_names<'a>(
    definitions: Option<&HashMap<String, GiteaInputDefinition>>,
    provided: impl Iterator<Item = &'a String>,
) -> Vec<String> {
    let mut unknown = provided
        .filter(|name| definitions.is_none_or(|definitions| !definitions.contains_key(*name)))
        .cloned()
        .collect::<Vec<_>>();
    unknown.sort();
    unknown
}

fn resolve_declared_inputs(
    trigger_name: &str,
    definitions: Option<&HashMap<String, GiteaInputDefinition>>,
    provided: &HashMap<String, GiteaInputValue>,
    implicit_defaults: bool,
) -> Result<HashMap<String, GiteaInputValue>> {
    let Some(definitions) = definitions else {
        return Ok(HashMap::new());
    };
    let mut names = definitions.keys().collect::<Vec<_>>();
    names.sort();
    let mut resolved = HashMap::new();
    for name in names {
        let definition = &definitions[name];
        let input_type = match &definition.input_type {
            Some(input_type) => input_type,
            None if trigger_name == rg_core::ci::WORKFLOW_DISPATCH_EVENT => &GiteaInputType::String,
            None => {
                anyhow::bail!("{trigger_name}.inputs.{name}.type is required");
            }
        };
        let value = if let Some(value) = provided.get(name) {
            value.clone()
        } else if let Some(default) = &definition.default {
            default.clone()
        } else if definition.required {
            let description = definition
                .description
                .as_deref()
                .map(|description| format!(" ({description})"))
                .unwrap_or_default();
            anyhow::bail!("{trigger_name} required input '{name}'{description} was not provided");
        } else if implicit_defaults {
            input_type.implicit_default(definition.options.as_deref())
        } else {
            continue;
        };

        if !input_value_matches_type(&value, input_type) {
            anyhow::bail!(
                "{trigger_name} input '{name}' must have type {}",
                input_type.as_str()
            );
        }
        if let (GiteaInputType::Choice, GiteaInputValue::String(value), Some(options)) =
            (input_type, &value, definition.options.as_ref())
        {
            if !options.contains(value) {
                anyhow::bail!(
                    "{trigger_name} input '{name}' must be one of: {}",
                    options.join(", ")
                );
            }
        }
        resolved.insert(name.clone(), value);
    }
    Ok(resolved)
}

/// What a `with:` hands on.
enum HandedOn {
    Value(GiteaInputValue),
    /// This input of the caller, which has no value in this run: a `push` of a
    /// workflow that declares it for `workflow_dispatch`.
    Nothing(String),
    /// Something this run's values make of the expression that the input cannot
    /// be given, in words that go on from its name.
    Unusable(String),
}

/// What the expressions of a `with:` read beside the inputs of its file.
#[derive(Debug, Default)]
pub(crate) struct RunValues<'a> {
    /// `None` where there is no repository behind the reader.
    pub(crate) vars: Option<&'a BTreeMap<String, String>>,
    /// `github.*`, by [`actions_condition_context`].
    pub(crate) github: HashMap<String, String>,
}

/// Accept an expression the server evaluates as it reads a workflow: one over
/// `inputs.*`, `github.event.inputs.*`, `vars.*` and `github.*`. `Err` says what
/// else it reads, or what is wrong with it.
pub(crate) fn validate_run_expression(expression: &str) -> std::result::Result<(), String> {
    let known = |name: &str| {
        crate::condition::GITHUB_CONTEXT_KEYS.contains(&name)
            || ["inputs", "github.event.inputs", "vars"]
                .iter()
                .any(|context| context_member(name, context).is_some())
    };
    rg_process::ci_condition::validate_value(expression, known)
        .map_err(|error| format!("{error:#}"))
}

/// The value of an expression [`validate_run_expression`] accepts, as a `with:` of
/// `caller` reads it, and whether that is a value `github.*` holds and not one the
/// expression made. The outer `Err` refuses the file, the inner one is what the
/// values of this run make of it.
fn evaluate_run_expression(
    expression: &str,
    caller: &GiteaWorkflow,
    root: &GiteaWorkflow,
    run: &RunValues<'_>,
) -> std::result::Result<std::result::Result<(serde_json::Value, bool), String>, String> {
    let expression = crate::condition::dotted(expression);
    validate_run_expression(&expression)?;
    let budget = &caller.budget;
    let read = context_in_expression(&expression, "github.event.inputs.", &mut |name| {
        let value = root
            .handed_on(name, &["workflow_dispatch"])?
            .map(|(_, value)| value.as_string());
        let literal = condition_literal(&value.unwrap_or_default());
        budget.text(literal.len())?;
        Ok(literal)
    })?;
    let read = context_in_expression(&read, "inputs.", &mut |name| {
        let value = caller.handed_on(name, &["workflow_dispatch", WORKFLOW_CALL_TRIGGER])?;
        let literal = input_literal(value.map(|(_, value)| value));
        budget.text(literal.len())?;
        Ok(literal)
    })?;
    let read = match run.vars {
        Some(vars) => vars_in_expression(&read, vars, budget)?,
        None => read,
    };
    Ok(rg_process::ci_condition::evaluate_value(&read, &run.github)
        .map(|(value, _)| {
            let is_held = rg_process::ci_condition::hands_on_a_name(&read, &run.github);
            (value, is_held)
        })
        .map_err(|error| format!("{error:#}")))
}

/// `value` of a `with:` of `caller`, for an input the called workflow declares
/// `declared`. `github.event.inputs.*` are those of the event, which `root`, the
/// workflow the event started, declares.
///
/// A `number` typed into the form is a text in the caller's `inputs`. GitHub
/// refuses to pass that to a `number`; here it is read as the number it spells.
/// Any other text stays one, which `resolve_declared_inputs` refuses.
///
/// Anything but one input and nothing around it is evaluated
/// ([`evaluated_input`]).
fn resolve_reusable_input_expression(
    value: &GiteaInputValue,
    caller: &GiteaWorkflow,
    root: &GiteaWorkflow,
    declared: Option<&GiteaInputType>,
    run: &RunValues<'_>,
) -> std::result::Result<HandedOn, String> {
    let GiteaInputValue::String(value) = value else {
        return Ok(HandedOn::Value(value.clone()));
    };
    if !value.contains("${{") {
        return Ok(HandedOn::Value(GiteaInputValue::String(value.clone())));
    }
    let key = whole_expression(value).unwrap_or_default();
    let of_the_event = context_member(key, "github.event.inputs");
    let Some(name) = of_the_event.or_else(|| context_member(key, "inputs")) else {
        return evaluated_input(value, caller, root, declared, run);
    };
    let (declares, triggers) = match of_the_event {
        Some(_) => (root, &["workflow_dispatch"][..]),
        None => (caller, &["workflow_dispatch", WORKFLOW_CALL_TRIGGER][..]),
    };
    let Some((given, value)) = declares.handed_on(name, triggers)? else {
        return Ok(HandedOn::Nothing(key.to_owned()));
    };
    let text;
    let value = if of_the_event.is_some() {
        text = GiteaInputValue::String(value.as_string());
        &text
    } else {
        value
    };
    let typed_as_number = declares.dispatched_numbers.contains(given);
    if let (true, GiteaInputValue::String(text), Some(GiteaInputType::Number)) =
        (typed_as_number, value, declared)
    {
        if text.is_empty() {
            return Ok(HandedOn::Unusable(format!(
                "is a `number`, and `{key}` is empty in this run"
            )));
        }
    }
    let number = match (value, declared) {
        (GiteaInputValue::String(text), Some(number @ GiteaInputType::Number))
            if typed_as_number =>
        {
            number.parses_manual_value(text)
        }
        _ => None,
    };
    Ok(HandedOn::Value(number.unwrap_or_else(|| value.clone())))
}

/// `text` of a `with:`, its expressions evaluated: one with nothing around it
/// keeps the type of its value, and one inside a text is written into it.
///
/// What a variable, the name of a branch or a `fromJSON()` comes to is this
/// run's. When the input cannot be given it, only the call is refused. An input
/// that takes a text takes the number or the boolean an event says as one.
fn evaluated_input(
    text: &str,
    caller: &GiteaWorkflow,
    root: &GiteaWorkflow,
    declared: Option<&GiteaInputType>,
    run: &RunValues<'_>,
) -> std::result::Result<HandedOn, String> {
    use serde_json::Value;
    let at = |expression: &str, reason: String| {
        format!(
            "`{expression}`: {reason}. The `with:` of a call reads `inputs.*`, \
             `github.event.inputs.*`, `vars.*` and `github.*`"
        )
    };
    let evaluate = |expression: &str| {
        evaluate_run_expression(expression, caller, root, run)
            .map_err(|reason| at(expression, reason))
    };
    let unreadable = |expression: &str, reason: String| {
        HandedOn::Unusable(format!("cannot be read from `{expression}`: {reason}"))
    };
    let wanted = declared.map_or("string", GiteaInputType::as_str);
    let is_a = |expression: &str, what: &str| {
        HandedOn::Unusable(format!("is a `{wanted}`, and `{expression}` is {what}"))
    };
    let mut is_held = false;
    let (shown, value) = match whole_expression(text) {
        Some(expression) => match evaluate(expression)? {
            Ok((value, held)) => {
                is_held = held;
                (expression, value)
            }
            Err(reason) => return Ok(unreadable(expression, reason)),
        },
        None => {
            let mut out = String::with_capacity(text.len());
            let mut rest = text;
            while let Some(open) = rest.find("${{") {
                let after = &rest[open + 3..];
                let Some(close) = end_of_expression(after) else {
                    return Err("`${{` has no `}}`".into());
                };
                let expression = after[..close].trim();
                out.push_str(&rest[..open]);
                match evaluate(expression)?.map(|(value, _)| value) {
                    Ok(Value::Null) => {}
                    Ok(Value::String(value)) => out.push_str(&value),
                    Ok(value @ (Value::Bool(_) | Value::Number(_))) => {
                        out.push_str(&value.to_string());
                    }
                    Ok(Value::Array(_) | Value::Object(_)) => {
                        return Ok(is_a(expression, "a list or a mapping"));
                    }
                    Err(reason) => return Ok(unreadable(expression, reason)),
                }
                rest = &after[close + 2..];
            }
            out.push_str(rest);
            (text, Value::String(out))
        }
    };
    let value = match value {
        Value::Null => GiteaInputValue::String(String::new()),
        Value::String(value) => GiteaInputValue::String(value),
        Value::Bool(value) => GiteaInputValue::Boolean(value),
        Value::Number(value) => GiteaInputValue::Number(value),
        Value::Array(_) | Value::Object(_) => return Ok(is_a(shown, "a list or a mapping")),
    };
    if let GiteaInputValue::String(text) = &value {
        // The called file would read it as an expression of its own: the name
        // of a branch may spell one.
        if text.contains("${{") {
            return Ok(HandedOn::Unusable(format!(
                "cannot be given what `{shown}` holds: `${{{{` in it would be read as an \
                 expression and not as text"
            )));
        }
    }
    if declared.is_none_or(|declared| input_value_matches_type(&value, declared)) {
        return Ok(HandedOn::Value(value));
    }
    let as_text = GiteaInputValue::String(value.as_string());
    if is_held && declared.is_some_and(|declared| input_value_matches_type(&as_text, declared)) {
        return Ok(HandedOn::Value(as_text));
    }
    let what = match &value {
        GiteaInputValue::String(text) if text.is_empty() => "empty in this run",
        GiteaInputValue::String(_) => "a text: `fromJSON()` reads the value out of one",
        GiteaInputValue::Boolean(_) => "true or false",
        GiteaInputValue::Number(_) => "a number",
    };
    Ok(is_a(shown, what))
}

/// A Gitea Actions job definition.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaJob {
    /// The name the job is shown under, beside its id — which still addresses
    /// it in `needs:` and everywhere else. May read `matrix.*`, `github.*` and
    /// `inputs.*`, rendered for each matrix variant.
    pub name: Option<String>,

    /// Reusable workflow invocation. Repository-local workflow files are
    /// expanded before conversion; remote targets remain unsupported.
    pub uses: Option<String>,

    /// Inputs passed to a local reusable workflow.
    #[serde(default)]
    pub with: HashMap<String, GiteaInputValue>,

    /// Reusable-workflow secret declaration (`inherit` is accepted implicitly
    /// because repository secrets are already scoped to every job).
    pub secrets: Option<serde_json::Value>,
    /// Runner label (e.g., `ubuntu-latest`, `self-hosted`).
    #[serde(rename = "runs-on")]
    pub runs_on: Option<GiteaRunsOn>,

    /// Job steps.
    #[serde(default)]
    pub steps: Vec<GiteaStep>,

    /// Defaults applied to `run:` steps.
    pub defaults: Option<GiteaDefaults>,

    /// Container specification: a mapping, or its image alone.
    #[serde(default, deserialize_with = "deserialize_container")]
    pub container: Option<GiteaContainer>,

    /// Containers the job's steps talk to — `services.<key>` — started before
    /// the first step on a network of the job's own. Docker only; see
    /// `rg_process::ci_services`. Each is a mapping, or its image alone.
    #[serde(default, deserialize_with = "deserialize_services")]
    pub services: std::collections::BTreeMap<String, GiteaService>,

    /// Job-level environment variables.
    #[serde(default, deserialize_with = "deserialize_scalar_string_map")]
    pub env: HashMap<String, String>,

    /// Dependencies (job names that must complete before this job).
    #[serde(default, deserialize_with = "deserialize_optional_string_or_vec")]
    pub needs: Option<Vec<String>>,

    /// Job condition (if expression).
    #[serde(rename = "if", default, deserialize_with = "deserialize_condition")]
    pub condition: Option<String>,

    /// Job timeout in minutes.
    #[serde(rename = "timeout-minutes")]
    pub timeout_minutes: Option<u64>,

    /// `true`, `false`, or an expression rendered for each matrix variant —
    /// `${{ matrix.experimental }}` — that has to come out `true` or `false`
    /// ([`job_continue_on_error`]).
    #[serde(rename = "continue-on-error", default)]
    pub continue_on_error: Option<serde_json::Value>,

    /// Deployment environment, either a scalar name or `{ name: ... }`.
    pub environment: Option<GiteaEnvironment>,

    /// Matrix expansion compatible with `strategy.matrix`.
    pub strategy: Option<GiteaStrategy>,

    /// What the job leaves for the jobs that `needs:` it: name → an
    /// expression over its steps' outputs, read after its last step.
    #[serde(default)]
    pub outputs: HashMap<String, String>,

    /// What the job's `CI_JOB_TOKEN` may do; the workflow's when absent.
    pub permissions: Option<serde_json::Value>,

    /// The group this job joins, whatever that of its workflow: a mapping, or the
    /// name of the group alone. Each matrix variant joins one by itself.
    #[serde(default, deserialize_with = "deserialize_concurrency")]
    pub concurrency: Option<GiteaConcurrency>,

    /// Never in a workflow: what the job's token may do once its own, its
    /// workflow's and — for a job a reusable workflow brought — its caller's
    /// `permissions:` are read together (`expand_reusable_jobs`). `None` for
    /// a job nobody read that way: its own and its workflow's decide.
    #[serde(skip)]
    pub(crate) token_permissions: Option<crate::permissions::Permissions>,

    /// Never in a workflow: the calls a job came through, outermost first —
    /// for a job a reusable workflow brought (`expand_reusable_jobs`). It runs
    /// only when every one of them would.
    #[serde(skip)]
    pub(crate) calls: Vec<ReusableCall>,

    /// Never in a workflow: the calls the job's `needs:` name, which
    /// `expand_reusable_jobs` replaces there by the jobs they bring.
    #[serde(skip)]
    pub(crate) needed_calls: NeededCalls,

    /// Never in a workflow: `needs` are those of the job that calls the
    /// workflow this one is a root of, not its own.
    #[serde(skip)]
    pub(crate) needs_of_caller: bool,

    /// Never in a workflow: the `vars.*` with no value that a field of the job
    /// reads, by the field: their text is gone once they are filled in.
    #[serde(skip)]
    pub(crate) empty_vars: BTreeMap<String, Vec<String>>,

    /// Never in a workflow: the variables of `env` that hold an input
    /// (`INPUT_*`, `EVENT_INPUT_*`). Their values are text somebody typed or
    /// passed on, not the workflow's own: no reference in one is filled in.
    #[serde(skip)]
    pub(crate) input_variables: BTreeSet<String>,

    /// Never in a workflow: every variable of `env` that is an input, those a
    /// call passed on as an expression included.
    #[serde(skip)]
    pub(crate) installed_inputs: BTreeSet<String>,
}

/// What a job that calls a reusable workflow says about whether the call is
/// made: its `if:` and the jobs it waits for. Kept beside each job the call
/// brings rather than written into that job's own `if:`, because the two are
/// read in different files: `needs.*` and the status functions of the caller's
/// condition speak of the caller's `needs:`.
#[derive(Debug, Clone)]
pub(crate) struct ReusableCall {
    /// The calling job, by its name in the flattened workflow.
    pub(crate) job: String,
    pub(crate) condition: Option<String>,
    pub(crate) needs: Vec<String>,
    /// As [`GiteaJob::needed_calls`].
    pub(crate) needed_calls: NeededCalls,
    /// Why the call cannot be made in this run.
    pub(crate) refused: Option<String>,
}

/// The calls among some `needs:`, by the name of the calling job in the flattened
/// workflow, each with what it leaves.
type NeededCalls = BTreeMap<String, rg_process::ci_steps::CallOutputs>;

/// `calls` one level further in, where every name begins with that of `caller`.
fn calls_nested_in(calls: NeededCalls, caller: &str) -> NeededCalls {
    let mut nested = rg_process::ci_steps::NeededCalls(
        calls
            .into_iter()
            .map(|(call, outputs)| (format!("{caller}/{call}"), outputs))
            .collect(),
    );
    nested.rename_jobs(|job| format!("{caller}/{job}"));
    nested.0
}

/// How many bytes a copy of the `outputs` of a call takes.
fn size_of_call(outputs: &rg_process::ci_steps::CallOutputs) -> usize {
    use crate::budget::entry;
    use rg_process::ci_steps::CallText;
    let size = |piece: &CallText| match piece {
        CallText::Text(text) | CallText::Result(text) => entry(text, ""),
        CallText::Output { job, name } => entry(job, name),
        // What it is made of is among the pieces too.
        CallText::Call { call, pieces: _ } => entry(call, ""),
    };
    let of = outputs.iter().map(|(name, pieces)| {
        let pieces = CallText::all_of(pieces)
            .into_iter()
            .map(size)
            .sum::<usize>();
        entry(name, "") + pieces
    });
    of.sum()
}

impl GiteaJob {
    /// Give the job a variable that holds an input, as the text it is. A
    /// default the workflow wrote as an expression is still its own text; one
    /// typed into the form holds no `${{` (`resolve_dispatch_inputs`).
    fn install_input(
        &mut self,
        budget: &Budget,
        name: &str,
        value: &str,
    ) -> std::result::Result<(), String> {
        self.set_variable(budget, name, value)?;
        self.installed_inputs.insert(name.to_owned());
        if value.contains("${{") {
            self.input_variables.remove(name);
        } else {
            self.input_variables.insert(name.to_owned());
        }
        Ok(())
    }

    /// The one way into the `env:` of a job that has been read. Every job has a
    /// copy of its own, so there is none without a `budget` it is taken off.
    fn set_variable(
        &mut self,
        budget: &Budget,
        name: &str,
        value: &str,
    ) -> std::result::Result<(), String> {
        budget.text(crate::budget::entry(name, value))?;
        self.env.insert(name.to_owned(), value.to_owned());
        Ok(())
    }
}

impl ReusableCall {
    /// The call one level further in: every job of the called workflow is
    /// named `<caller>/<job>` once it is flattened into the caller's.
    fn nested_in(mut self, caller: &str) -> Self {
        self.job = format!("{caller}/{}", self.job);
        for needed in &mut self.needs {
            *needed = format!("{caller}/{needed}");
        }
        self.needed_calls = calls_nested_in(self.needed_calls, caller);
        self
    }
}

/// The keys of a job that calls a reusable workflow which the call has no way
/// to honour, in the order a workflow lists them. Each is refused by name:
/// the call is flattened into the called workflow's jobs, so one left unread
/// would vanish — an `environment:` with the approval it asks for, a
/// `strategy:` with every run but one.
///
/// Destructured exhaustively, so a key added to [`GiteaJob`] does not compile
/// until it is either carried by `expand_reusable_jobs` or refused here.
fn keys_a_call_cannot_carry(job: &GiteaJob) -> Vec<&'static str> {
    let GiteaJob {
        // Carried: read by `expand_reusable_jobs`.
        name: _,
        uses: _,
        with: _,
        secrets: _,
        needs: _,
        condition: _,
        permissions: _,
        // Never in a workflow.
        token_permissions: _,
        calls: _,
        needed_calls: _,
        needs_of_caller: _,
        empty_vars: _,
        input_variables: _,
        installed_inputs: _,
        runs_on,
        steps,
        defaults,
        container,
        services,
        env,
        timeout_minutes,
        continue_on_error,
        environment,
        strategy,
        outputs,
        concurrency,
    } = job;
    [
        ("runs-on", runs_on.is_some()),
        ("environment", environment.is_some()),
        ("strategy", strategy.is_some()),
        ("env", !env.is_empty()),
        ("timeout-minutes", timeout_minutes.is_some()),
        ("continue-on-error", continue_on_error.is_some()),
        ("container", container.is_some()),
        ("services", !services.is_empty()),
        ("defaults", defaults.is_some()),
        ("outputs", !outputs.is_empty()),
        ("steps", !steps.is_empty()),
        ("concurrency", concurrency.is_some()),
    ]
    .into_iter()
    .filter_map(|(key, written)| written.then_some(key))
    .collect()
}

/// The `runs-on` forms Plombir Git can preserve without weakening runner
/// selection: one label, or a non-empty list in which every entry is a label.
/// Either may stand under `labels:`, as on GitHub, without the `group:` GitHub
/// takes beside it: there are no groups of runners here.
#[derive(Debug, Clone)]
pub enum GiteaRunsOn {
    Label(String),
    Labels(Vec<String>),
}

impl GiteaRunsOn {
    fn from_yaml(value: serde_json::Value) -> std::result::Result<Self, String> {
        match value {
            serde_json::Value::Object(mut block) => {
                let labels = block.remove("labels");
                if let Some(key) = block.keys().next() {
                    return Err(format!(
                        "runs-on.{key} is not supported: a runner is chosen by its labels alone"
                    ));
                }
                match labels {
                    Some(labels) => Self::from_labels(labels, "runs-on.labels"),
                    None => Err(Self::no_labels("runs-on.labels")),
                }
            }
            labels => Self::from_labels(labels, "runs-on"),
        }
    }

    fn no_labels(field: &str) -> String {
        format!("{field} must be a string or a non-empty list of strings")
    }

    /// `field` is where the labels stand in the file, for a message.
    fn from_labels(labels: serde_json::Value, field: &str) -> std::result::Result<Self, String> {
        match labels {
            serde_json::Value::String(label) => Ok(Self::Label(label)),
            serde_json::Value::Array(labels) if labels.is_empty() => Err(Self::no_labels(field)),
            serde_json::Value::Array(labels) => {
                let labels = labels
                    .into_iter()
                    .enumerate()
                    .map(|(index, label)| match label {
                        serde_json::Value::String(label) => Ok(label),
                        _ => Err(format!("{field}[{index}] must be a string")),
                    })
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(Self::Labels(labels))
            }
            _ => Err(Self::no_labels(field)),
        }
    }

    fn tags(&self) -> Vec<String> {
        match self {
            Self::Label(label) => vec![label.clone()],
            Self::Labels(labels) => labels.clone(),
        }
    }
}

impl<'de> Deserialize<'de> for GiteaRunsOn {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::from_yaml(value).map_err(serde::de::Error::custom)
    }
}

/// The two forms of `jobs.<id>.environment`. [`GiteaWorkflow::parse`] validates
/// the raw mapping first so a refusal can name the job and qualified key instead
/// of serde's context-free "untagged enum" error.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum GiteaEnvironment {
    Name(String),
    Details(GiteaEnvironmentDetails),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaEnvironmentDetails {
    pub name: String,
    /// Where the job deployed to, read once its last step has ended
    /// ([`rg_process::ci_steps::ENVIRONMENT_URL`]).
    #[serde(default)]
    pub url: Option<String>,
    /// `true`, `false` or an expression that has to come out one of them: whether
    /// the job is a deployment at all. `true` when absent.
    #[serde(default, deserialize_with = "deserialize_deployment")]
    pub deployment: Option<String>,
}

/// `environment.deployment` as [`validate_job_environments`] let it through.
fn deserialize_deployment<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(Some(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(text) => text,
        other => other.to_string(),
    }))
}

impl GiteaEnvironment {
    fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Details(details) => &details.name,
        }
    }

    fn url(&self) -> Option<&String> {
        match self {
            Self::Name(_) => None,
            Self::Details(details) => details.url.as_ref(),
        }
    }

    fn deployment(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Details(details) => details.deployment.as_deref(),
        }
    }
}

impl GiteaJob {
    /// `environment.url`, if the job has one.
    pub(crate) fn environment_url(&self) -> Option<&String> {
        self.environment.as_ref().and_then(GiteaEnvironment::url)
    }

    /// Hand each expression that is evaluated whole when the job's turn comes to
    /// `rewrite`: those of its `concurrency:` and of `environment.deployment`.
    fn rewrite_for_its_turn(
        &mut self,
        mut rewrite: impl FnMut(&str) -> std::result::Result<String, String>,
    ) -> std::result::Result<(), String> {
        if let Some(concurrency) = &mut self.concurrency {
            concurrency.rewrite(&mut rewrite)?;
        }
        if let Some(GiteaEnvironment::Details(details)) = &mut self.environment {
            if let Some(deployment) = &mut details.deployment {
                *deployment = rewrite_expressions(deployment, &mut rewrite)
                    .map_err(|error| format!("environment.deployment: {error}"))?;
            }
        }
        Ok(())
    }
}

/// `text` with each of its expressions handed to `rewrite`. It stays an
/// expression, and a value in it a literal: a job evaluates the whole once
/// ([`expand_for_job`]), and no value is read for an expression.
fn rewrite_expressions(
    text: &str,
    mut rewrite: impl FnMut(&str) -> std::result::Result<String, String>,
) -> std::result::Result<String, String> {
    map_expression_groups(text, |body| Ok(format!("${{{{ {} }}}}", rewrite(body)?)))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaStrategy {
    /// A mapping of dimensions with `include` / `exclude`, any part of which
    /// — or all of it — may read a needed job's outputs through `fromJSON`.
    #[serde(default, deserialize_with = "deserialize_matrix")]
    pub(crate) matrix: Option<crate::matrix::MatrixSpec>,
    /// A failed variant cancels the variants that have not finished; `true`
    /// unless the workflow says otherwise, as on GitHub.
    #[serde(default, rename = "fail-fast")]
    pub fail_fast: Option<bool>,
    /// At most this many variants run at once.
    #[serde(default, rename = "max-parallel")]
    pub max_parallel: Option<u64>,
}

impl GiteaStrategy {
    pub(crate) fn matrix_strategy(&self) -> crate::matrix::MatrixStrategy {
        crate::matrix::MatrixStrategy {
            fail_fast: self.fail_fast.unwrap_or(true),
            // No matrix has more variants, so a higher limit is that one.
            max_parallel: self
                .max_parallel
                .map(|limit| limit.min(crate::matrix::MAX_MATRIX_VARIANTS as u64) as u32),
        }
    }
}

fn deserialize_matrix<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<crate::matrix::MatrixSpec>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    crate::matrix::Written::deserialize(deserializer)?
        .spec()
        .map(Some)
        .map_err(|(at, reason)| serde::de::Error::custom(format!("strategy.matrix{at} {reason}")))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaDefaults {
    pub run: Option<GiteaRunDefaults>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaRunDefaults {
    #[serde(rename = "working-directory")]
    pub working_directory: Option<String>,
    pub shell: Option<String>,
}

/// A step within a Gitea Actions job.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaStep {
    /// Step name (optional).
    pub name: Option<String>,

    /// The action to use (e.g., `actions/checkout@v4`).
    #[serde(rename = "uses")]
    pub uses: Option<String>,

    /// Shell command to run.
    pub run: Option<String>,

    /// Shell to use (default: bash).
    pub shell: Option<String>,

    /// Directory for this `run:` step, relative to the workspace.
    #[serde(rename = "working-directory")]
    pub working_directory: Option<String>,

    /// Step identifiers and execution policies are parsed so unsupported
    /// semantics fail loudly in `validate_supported_actions`.
    pub id: Option<String>,
    #[serde(rename = "continue-on-error")]
    pub continue_on_error: Option<serde_json::Value>,
    #[serde(rename = "timeout-minutes")]
    pub timeout_minutes: Option<serde_json::Value>,

    /// Step-level environment variables.
    #[serde(default, deserialize_with = "deserialize_scalar_string_map")]
    pub env: HashMap<String, String>,

    /// Step condition.
    #[serde(rename = "if", default, deserialize_with = "deserialize_condition")]
    pub condition: Option<String>,

    /// Input parameters for the action.
    #[serde(default, deserialize_with = "deserialize_scalar_string_map")]
    pub with: HashMap<String, String>,

    /// Never in a workflow: set on each step an action's `uses:` was
    /// replaced by ([`crate::actions`]) to the secrets the workflow's own step
    /// passed it in `with:` and `env:` — all such a step may read, whatever
    /// its text names (card_e42a6d0af271). `None` on a step the workflow
    /// wrote, which may read what it names.
    #[serde(skip)]
    pub(crate) granted_secrets: Option<BTreeSet<String>>,

    /// Never in a workflow: set on a step a JavaScript action's `uses:` was
    /// replaced by ([`crate::actions`]) — the file of the action it runs with
    /// Node, in place of `run:`.
    #[serde(skip)]
    pub(crate) action: Option<rg_process::ci_steps::ActionStep>,

    /// Never in a workflow: set on a built-in action step inside a composite
    /// action whose caller set `continue-on-error: true`.
    #[serde(skip)]
    pub(crate) absorbed_error: bool,
}

/// The secrets `text` names: every `secrets.<name>` in it, read the way
/// `JobEnv::substitute` reads one. Text outside `${{ }}` counts too — an `if:`
/// may omit the braces — which can only add a name the workflow itself wrote.
pub(crate) fn secrets_named(text: &str, names: &mut BTreeSet<String>) {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(found) = text[from..].find("secrets.") {
        let start = from + found;
        from = start + "secrets.".len();
        let boundary = start == 0 || {
            let before = bytes[start - 1];
            !(before.is_ascii_alphanumeric() || matches!(before, b'_' | b'-' | b'.'))
        };
        let name_len = text[from..]
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            .count();
        if boundary && name_len > 0 {
            names.insert(text[from..from + name_len].to_string());
        }
    }
}

/// [`secrets_named`] over every text field of a step.
pub(crate) fn secrets_named_by_step(step: &GiteaStep, names: &mut BTreeSet<String>) {
    let GiteaStep {
        name,
        uses,
        run,
        shell,
        working_directory,
        id: _,
        continue_on_error: _,
        timeout_minutes: _,
        env,
        condition,
        with,
        granted_secrets: _,
        action: _,
        absorbed_error: _,
    } = step;
    for text in [name, uses, run, shell, working_directory, condition]
        .into_iter()
        .flatten()
        .chain(env.values())
        .chain(with.values())
    {
        secrets_named(text, names);
    }
}

/// A block GitHub also takes as a text, which is the one key it cannot do without.
trait ShortForm: From<String> {
    /// The two forms, for whoever wrote neither.
    const EXPECTED: &'static str;
}

impl ShortForm for GiteaContainer {
    const EXPECTED: &'static str = "an image, or a mapping with `image`";
}

impl ShortForm for GiteaService {
    const EXPECTED: &'static str = "an image, or a mapping with `image`";
}

impl ShortForm for GiteaConcurrency {
    const EXPECTED: &'static str = "the name of a group, or a mapping with `group`";
}

/// A block of the workflow as a mapping or in its [`ShortForm`]: `container: node:20`,
/// `concurrency: deploy`.
///
/// Told apart by hand and not by `#[serde(untagged)]`, which would answer a key
/// it does not know with neither the key nor the ones it does.
struct TextOrMapping<T>(T);

impl<'de, T: Deserialize<'de> + ShortForm> Deserialize<'de> for TextOrMapping<T> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de> + ShortForm> serde::de::Visitor<'de> for Visitor<T> {
            type Value = T;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(T::EXPECTED)
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> std::result::Result<T, E> {
                Ok(T::from(text.to_owned()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<T, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }

        deserializer
            .deserialize_any(Visitor(std::marker::PhantomData))
            .map(Self)
    }
}

fn deserialize_container<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<GiteaContainer>, D::Error> {
    let container = Option::<TextOrMapping<GiteaContainer>>::deserialize(deserializer)?;
    Ok(container.map(|container| container.0))
}

fn deserialize_services<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, GiteaService>, D::Error> {
    let services = BTreeMap::<String, TextOrMapping<GiteaService>>::deserialize(deserializer)?;
    let services = services.into_iter();
    Ok(services.map(|(key, service)| (key, service.0)).collect())
}

fn deserialize_concurrency<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<GiteaConcurrency>, D::Error> {
    let concurrency = Option::<TextOrMapping<GiteaConcurrency>>::deserialize(deserializer)?;
    Ok(concurrency.map(|concurrency| concurrency.0))
}

/// Container specification for a job.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaContainer {
    /// Docker image.
    pub image: String,

    /// Container options.
    pub options: Option<String>,

    /// Environment variables for the container.
    #[serde(default, deserialize_with = "deserialize_scalar_string_map")]
    pub env: HashMap<String, String>,
}

impl From<String> for GiteaContainer {
    fn from(image: String) -> Self {
        Self {
            image,
            options: None,
            env: HashMap::new(),
        }
    }
}

/// One `jobs.<id>.services.<key>` entry.
///
/// `volumes` is not here, and therefore refused by name: a bind mount is a way
/// into the runner's filesystem, and a named volume outlives the job.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaService {
    pub image: String,
    #[serde(default, deserialize_with = "deserialize_scalar_string_map")]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub ports: Vec<GiteaServicePort>,
    pub credentials: Option<GiteaServiceCredentials>,
    /// Health-check flags only; anything else is refused by name
    /// ([`rg_process::ci_services::parse_health_options`]).
    pub options: Option<String>,
}

impl From<String> for GiteaService {
    fn from(image: String) -> Self {
        Self {
            image,
            env: HashMap::new(),
            ports: Vec::new(),
            credentials: None,
            options: None,
        }
    }
}

/// A `ports:` entry, which YAML may hand over as a number.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum GiteaServicePort {
    Number(u64),
    Text(String),
}

impl GiteaServicePort {
    fn text(&self) -> String {
        match self {
            Self::Number(port) => port.to_string(),
            Self::Text(text) => text.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaServiceCredentials {
    pub username: String,
    pub password: String,
}

/// What is wrong with each job's `services:`, by the job and the qualified key.
///
/// Read here, when the workflow is, so a typo in a port or a flag that would
/// open the sandbox fails the trigger instead of a job after its runner has
/// pulled the images. The runner checks again — a stored row is data — but a
/// workflow it would refuse never gets that far.
fn unsupported_service_declarations(workflow: &GiteaWorkflow) -> Vec<String> {
    let mut problems = Vec::new();
    for (job_name, job) in &workflow.jobs {
        for (key, service) in &job.services {
            let site = format!("{job_name}: services.{key}");
            if !rg_process::ci_services::valid_service_key(key) {
                problems.push(format!(
                    "{site}: a service key is a letter or digit, then letters, digits, `-` and \
                     `_`, at most 63 — it is the service's name on the job's network"
                ));
            }
            // What a variable nobody set left is no mistake of the file: the job
            // does without the service, or fails for what remains of a field.
            let unset = |field: &str| {
                job.empty_vars
                    .contains_key(&format!("services.{key}.{field}"))
            };
            let image = (!unset("image")).then_some(&service.image);
            if image.is_some_and(|image| image.trim().is_empty()) {
                problems.push(format!("{site}.image is empty"));
            } else if let Some(image) = image.filter(|image| !image.contains("${{")) {
                if let Err(rule) = rg_process::image_reference::validate_image_reference(image) {
                    problems.push(format!("{site}.image: {rule}"));
                }
            }
            for port in &service.ports {
                if let Err(reason) = rg_process::ci_services::parse_port(&port.text()) {
                    problems.push(format!("{site}.ports {reason}"));
                }
            }
            if let Some(options) = &service.options {
                if let Err(reason) = rg_process::ci_services::parse_health_options(options) {
                    problems.push(format!("{site}.options {reason}"));
                }
            }
            if let Some(credentials) = &service.credentials {
                let missing = |field: &str, value: &str| {
                    value.trim().is_empty() && !unset(&format!("credentials.{field}"))
                };
                if missing("username", &credentials.username)
                    || missing("password", &credentials.password)
                {
                    problems.push(format!(
                        "{site}.credentials needs both a username and a password"
                    ));
                }
            }
            // A service starts before the job's first step, and the runner
            // fills `steps.*` and `needs.*` in between steps — into a step,
            // never into a container that is already running. Left in place,
            // the expression would reach the service as its own text.
            let mut fields = vec![(format!("{site}.image"), &service.image)];
            fields.extend(
                service
                    .env
                    .iter()
                    .map(|(name, value)| (format!("{site}.env.{name}"), value)),
            );
            if let Some(credentials) = &service.credentials {
                fields.push((
                    format!("{site}.credentials.username"),
                    &credentials.username,
                ));
                fields.push((
                    format!("{site}.credentials.password"),
                    &credentials.password,
                ));
            }
            for (field, value) in fields {
                for key in expression_keys(value) {
                    if rg_process::ci_steps::RuntimeKey::parse(&key).is_some() {
                        problems.push(format!(
                            "{field} expression `{key}`: a service starts before the job's first \
                             step, so what steps and needed jobs leave cannot reach it"
                        ));
                    }
                }
            }
            for name in service.env.keys() {
                if !rg_process::job_environment::reaches_container(name) {
                    problems.push(format!(
                        "{site}.env.{name} is not a variable a container can be given"
                    ));
                }
            }
        }
    }
    problems
}

/// The trimmed key of every `${{ … }}` group in `text`.
fn expression_keys(text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find("${{") {
        let after = &rest[open + 3..];
        let Some(close) = end_of_expression(after) else {
            break;
        };
        keys.push(after[..close].trim().to_string());
        rest = &after[close + 2..];
    }
    keys
}

/// Concurrency configuration (Gitea Actions format).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GiteaConcurrency {
    pub group: String,
    #[serde(rename = "cancel-in-progress")]
    pub cancel_in_progress: Option<CancelInProgress>,
}

/// `concurrency.cancel-in-progress`: the value, or the expression that gives it
/// once the run is known ([`GiteaWorkflow::resolve_cancel_in_progress`]).
#[derive(Debug, Clone)]
pub enum CancelInProgress {
    Is(bool),
    Reads {
        /// As the file has it, for the refusal.
        written: String,
        /// `written` with its inputs and variables replaced by their values.
        expression: String,
    },
}

impl<'de> Deserialize<'de> for CancelInProgress {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let text = match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Bool(value) => return Ok(Self::Is(value)),
            serde_json::Value::String(text) => text,
            other => other.to_string(),
        };
        if let Some(value) = boolean(&text) {
            return Ok(Self::Is(value));
        }
        if crate::condition::whole_expression(&text).is_some() {
            return Ok(Self::Reads {
                expression: text.clone(),
                written: text,
            });
        }
        Err(serde::de::Error::custom(format!(
            "concurrency.cancel-in-progress must be true, false or an expression, got `{text}`"
        )))
    }
}

/// The boolean a text is, whether the file has it or an expression gives it. The
/// spellings are those YAML has for one, which are all that GitHub takes; there a text
/// is no boolean, but `vars.*` and `github.event.inputs.*` hold nothing else.
pub(crate) fn boolean(text: &str) -> Option<bool> {
    match text.trim() {
        "true" | "True" | "TRUE" => Some(true),
        "false" | "False" | "FALSE" => Some(false),
        _ => None,
    }
}

/// Refuse `expression` if it asks how jobs have ended. That is for an `if:` alone, as on
/// GitHub: nobody whose end it could be is there when a group is joined.
fn refuse_status_functions(expression: &str) -> std::result::Result<(), String> {
    match crate::condition::status_functions(expression).first() {
        Some(name) => Err(format!("{name}() has a meaning only in an `if:`")),
        None => Ok(()),
    }
}

impl GiteaConcurrency {
    /// What `cancel-in-progress` says, where the file has it. `Err` for an expression
    /// before [`GiteaWorkflow::resolve_cancel_in_progress`].
    fn cancels(&self) -> std::result::Result<Option<bool>, String> {
        match &self.cancel_in_progress {
            Some(CancelInProgress::Is(cancels)) => Ok(Some(*cancels)),
            Some(CancelInProgress::Reads { written, .. }) => Err(format!(
                "concurrency.cancel-in-progress `{written}` has no value yet"
            )),
            None => Ok(None),
        }
    }

    /// Hand each expression of the group and of `cancel-in-progress` to `rewrite`
    /// ([`rewrite_expressions`]).
    fn rewrite(
        &mut self,
        mut rewrite: impl FnMut(&str) -> std::result::Result<String, String>,
    ) -> std::result::Result<(), String> {
        let mut each = |text: &str| rewrite_expressions(text, &mut rewrite);
        self.group = each(&self.group).map_err(|error| format!("concurrency.group: {error}"))?;
        if let Some(expression) = self.cancel_expression() {
            *expression = each(expression)
                .map_err(|error| format!("concurrency.cancel-in-progress: {error}"))?;
        }
        Ok(())
    }

    /// The group as a job keeps it until it joins.
    fn of_job(&self) -> crate::config::JobGroup {
        crate::config::JobGroup {
            group: self.group.clone(),
            cancel_in_progress: match &self.cancel_in_progress {
                Some(CancelInProgress::Reads { expression, .. }) => expression.clone(),
                Some(CancelInProgress::Is(cancels)) => cancels.to_string(),
                None => crate::config::DEFAULT_CANCEL_IN_PROGRESS.to_string(),
            },
            // Known where the file is.
            workflow: String::new(),
            // Known where the run is.
            by_hand: false,
        }
    }

    /// The expression of `cancel-in-progress`, while it is one.
    fn cancel_expression(&mut self) -> Option<&mut String> {
        match &mut self.cancel_in_progress {
            Some(CancelInProgress::Reads { expression, .. }) => Some(expression),
            Some(CancelInProgress::Is(_)) | None => None,
        }
    }
}

impl From<String> for GiteaConcurrency {
    fn from(group: String) -> Self {
        Self {
            group,
            cancel_in_progress: None,
        }
    }
}

/// The `with:` inputs `actions/checkout` has an honest answer for.
///
/// Plombir Git does not run the action; the pipeline workspace is a
/// `git worktree add --detach <pipeline sha>` of the repository the workflow
/// lives in. That satisfies exactly one of the action's inputs and no others:
/// `fetch-depth` asks for *at least* that much history, and the worktree always
/// carries all of it, so any value is met — including the `0` that workflows
/// spell to ask for a full clone.
///
/// Everything else the action accepts changes what ends up in the workspace —
/// `ref`, `repository`, `path`, `submodules`, `lfs`, `sparse-checkout`,
/// `clean`, `persist-credentials` — and the workspace answers to none of them.
/// Accepting those keys silently is how a job that asked to check out a
/// different branch ran green against the pipeline's commit.
const CHECKOUT_INPUTS: &[&str] = &["fetch-depth"];

/// The `with:` inputs `actions/cache` and `actions/cache/restore` are translated from.
const CACHE_INPUTS: &[&str] = &[
    "path",
    "key",
    "restore-keys",
    "fail-on-cache-miss",
    "lookup-only",
];

/// The `with:` inputs `actions/cache/save` is translated from.
const CACHE_SAVE_INPUTS: &[&str] = &["path", "key"];

/// The `with:` inputs `actions/upload-artifact` is translated from.
const UPLOAD_ARTIFACT_INPUTS: &[&str] = &[
    "name",
    "path",
    "if-no-files-found",
    "retention-days",
    "overwrite",
    "include-hidden-files",
    "compression-level",
];

/// The `with:` inputs `actions/download-artifact` is translated from.
///
/// Cross-run and GitHub-API inputs (`run-id`, `github-token`, `repository`,
/// `artifact-ids`) are deliberately refused by name: downloads stay strictly
/// inside the current pipeline without a GitHub token.
const DOWNLOAD_ARTIFACT_INPUTS: &[&str] = &["name", "pattern", "path", "merge-multiple"];

/// The name `actions/upload-artifact` publishes under without a `name:`, as on
/// GitHub.
const DEFAULT_ARTIFACT_NAME: &str = "artifact";

/// The `uses:` values this engine implements natively.
///
/// A constant rather than literals inside the filter below, because the
/// list is half of what `docs/gitea-actions.md` promises an author: the page is
/// held to it by `every_boundary_the_engine_enforces_is_named_in_the_documentation`,
/// so an action gained or lost cannot leave the page behind.
const SUPPORTED_ACTIONS: &[&str] = &[
    "actions/checkout@",
    "actions/cache@",
    "actions/cache/restore@",
    "actions/cache/save@",
    "actions/upload-artifact@",
    "actions/download-artifact@",
];

/// Whether `uses` is one of the [`SUPPORTED_ACTIONS`] this engine implements
/// itself — never loaded from a repository (`crate::actions`).
pub(crate) fn is_native_action(uses: &str) -> bool {
    SUPPORTED_ACTIONS
        .iter()
        .any(|action| uses.starts_with(action))
}

/// `with:` keys on a natively-implemented action that nothing consumes.
///
/// Returns them sorted so the same workflow always produces the same message;
/// `with` is a `HashMap` and its iteration order is not stable.
fn unsupported_action_inputs(job_name: &str, index: usize, step: &GiteaStep) -> Vec<String> {
    let Some(uses) = step.uses.as_deref() else {
        return Vec::new();
    };
    let supported = if uses.starts_with("actions/checkout") {
        CHECKOUT_INPUTS
    } else if is_cache_combined(uses) || is_cache_restore(uses) {
        CACHE_INPUTS
    } else if is_cache_save(uses) {
        CACHE_SAVE_INPUTS
    } else if is_upload(uses) {
        UPLOAD_ARTIFACT_INPUTS
    } else if is_download(uses) {
        DOWNLOAD_ARTIFACT_INPUTS
    } else {
        // Any other action is already refused whole, inputs and all.
        return Vec::new();
    };

    let mut unknown = step
        .with
        .keys()
        .filter(|key| !supported.contains(&key.as_str()))
        .map(|key| {
            format!(
                "{job_name}: step {} {uses} input '{key}' (supported: {})",
                index + 1,
                supported.join(", ")
            )
        })
        .collect::<Vec<_>>();
    unknown.sort();
    unknown
}

/// Strip a leading `${{ github.workspace }}` (or `${{ github['workspace'] }}`)
/// from a `path:` line of `actions/upload-artifact` or `actions/download-artifact`.
/// Preserves a leading `!` negation marker.
fn strip_github_workspace_prefix(line: &str) -> String {
    let trimmed = line.trim();
    let (negated, body) = match trimmed.strip_prefix('!') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, trimmed),
    };
    let Some(after_open) = body.strip_prefix("${{") else {
        return trimmed.to_owned();
    };
    let Some(close) = end_of_expression(after_open) else {
        return trimmed.to_owned();
    };
    let expr = after_open[..close].trim();
    let is_workspace = expr.eq_ignore_ascii_case("github.workspace")
        || expr.eq_ignore_ascii_case("github['workspace']")
        || expr.eq_ignore_ascii_case("github[\"workspace\"]");
    if !is_workspace {
        return trimmed.to_owned();
    }
    let rest = &after_open[close + 2..];
    let normalized: std::borrow::Cow<'_, str> = if rest.is_empty() {
        std::borrow::Cow::Borrowed(".")
    } else if let Some(after_slash) = rest.strip_prefix('/') {
        let after_slashes = after_slash.trim_start_matches('/');
        if after_slashes.is_empty() {
            std::borrow::Cow::Borrowed(".")
        } else {
            std::borrow::Cow::Borrowed(after_slashes)
        }
    } else if let Some(after_backslash) = rest.strip_prefix('\\') {
        let after_seps = after_backslash.trim_start_matches(['\\', '/']);
        if after_seps.is_empty() {
            std::borrow::Cow::Borrowed(".")
        } else {
            std::borrow::Cow::Owned(after_seps.replace('\\', "/"))
        }
    } else {
        return trimmed.to_owned();
    };
    if negated {
        format!("!{normalized}")
    } else {
        normalized.into_owned()
    }
}

fn parse_if_no_files_found(
    value: &str,
) -> std::result::Result<rg_process::ci_steps::IfNoFilesFound, String> {
    match value.trim() {
        "warn" => Ok(rg_process::ci_steps::IfNoFilesFound::Warn),
        "error" => Ok(rg_process::ci_steps::IfNoFilesFound::Error),
        "ignore" => Ok(rg_process::ci_steps::IfNoFilesFound::Ignore),
        other => Err(format!(
            "input 'if-no-files-found' must be 'warn', 'error' or 'ignore', got `{other}`"
        )),
    }
}

fn parse_retention_days(value: &str) -> std::result::Result<Option<u32>, String> {
    match value.trim().parse::<u32>() {
        Ok(0) => Ok(None),
        Ok(days) if (1..=90).contains(&days) => Ok(Some(days)),
        _ => Err(format!(
            "input 'retention-days' must be a whole number from 0 to 90, got `{}`",
            value.trim()
        )),
    }
}

fn parse_bool_action_input(input: &str, value: &str) -> std::result::Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!(
            "input '{input}' must be 'true' or 'false', got `{other}`"
        )),
    }
}

fn parse_compression_level(value: &str) -> std::result::Result<u8, String> {
    match value.trim().parse::<u8>() {
        Ok(level) if level <= 9 => Ok(level),
        _ => Err(format!(
            "input 'compression-level' must be a whole number from 0 to 9, got `{}`",
            value.trim()
        )),
    }
}

fn validate_artifact_action_inputs(job_name: &str, index: usize, step: &GiteaStep) -> Vec<String> {
    let Some(uses) = step.uses.as_deref() else {
        return Vec::new();
    };
    let prefix = format!("{job_name}: step {} {uses}", index + 1);
    let mut errors = Vec::new();
    if is_upload(uses) {
        if !step.with.contains_key("path") {
            errors.push(format!("{prefix} requires input 'path'"));
        }
        if let Some(value) = step.with.get("if-no-files-found") {
            if let Err(err) = parse_if_no_files_found(value) {
                errors.push(format!("{prefix} {err}"));
            }
        }
        if let Some(value) = step.with.get("retention-days") {
            if let Err(err) = parse_retention_days(value) {
                errors.push(format!("{prefix} {err}"));
            }
        }
        if let Some(value) = step.with.get("overwrite") {
            if let Err(err) = parse_bool_action_input("overwrite", value) {
                errors.push(format!("{prefix} {err}"));
            }
        }
        if let Some(value) = step.with.get("include-hidden-files") {
            if let Err(err) = parse_bool_action_input("include-hidden-files", value) {
                errors.push(format!("{prefix} {err}"));
            }
        }
        if let Some(value) = step.with.get("compression-level") {
            if let Err(err) = parse_compression_level(value) {
                errors.push(format!("{prefix} {err}"));
            }
        }
    } else if is_download(uses) {
        if let Some(value) = step.with.get("merge-multiple") {
            if let Err(err) = parse_bool_action_input("merge-multiple", value) {
                errors.push(format!("{prefix} {err}"));
            }
        }
        let name = step
            .with
            .get("name")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty());
        let pattern = step
            .with
            .get("pattern")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty());
        if name.is_some() && pattern.is_some() {
            errors.push(format!(
                "{prefix} inputs 'name' and 'pattern' cannot be used together"
            ));
        }
        if let Some(name) = name.filter(|v| !v.contains("${{")) {
            if let Err(err) = rg_process::kept_files::check_actions_artifact_name(name) {
                errors.push(format!("{prefix} input 'name': {err}"));
            }
        }
        if let Some(pattern) = pattern.filter(|v| !v.contains("${{")) {
            if let Err(err) = rg_process::kept_paths::check_artifact_pattern(pattern) {
                errors.push(format!("{prefix} input 'pattern': {err}"));
            }
        }
        if let Some(path) = step.with.get("path") {
            let normalized = strip_github_workspace_prefix(path);
            if !normalized.contains("${{") {
                let wanted = rg_process::artifact_files::Wanted {
                    name: None,
                    pattern: None,
                    path: normalized,
                    merge: false,
                };
                if let Err(err) = wanted.check() {
                    errors.push(format!("{prefix} input 'path': {err}"));
                }
            }
        }
    }
    errors
}

fn validate_cache_action_inputs(
    job_name: &str,
    index: usize,
    step: &GiteaStep,
    matrix: bool,
) -> Vec<String> {
    let Some(uses) = step.uses.as_deref().filter(|uses| is_cache(uses)) else {
        return Vec::new();
    };
    let prefix = format!("{job_name}: step {} {uses}", index + 1);
    let mut errors = Vec::new();
    if is_cache_combined(uses) || is_cache_restore(uses) {
        if let Some(value) = step.with.get("fail-on-cache-miss") {
            if let Err(err) = parse_bool_action_input("fail-on-cache-miss", value) {
                errors.push(format!("{prefix} {err}"));
            }
        }
        if let Some(value) = step.with.get("lookup-only") {
            if let Err(err) = parse_bool_action_input("lookup-only", value) {
                errors.push(format!("{prefix} {err}"));
            }
        }
        if let Some(restore_keys) = step.with.get("restore-keys") {
            let lines: Vec<&str> = restore_keys
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            if lines.len() > rg_process::kept_files::MAX_RESTORE_KEYS {
                errors.push(format!(
                    "{prefix} input 'restore-keys': accepts at most {} prefixes, got {}",
                    rg_process::kept_files::MAX_RESTORE_KEYS,
                    lines.len()
                ));
            }
            for line in lines {
                if !line.contains("${{") && !line.contains('$') {
                    if let Err(err) = rg_process::kept_files::check_actions_cache_key(line) {
                        errors.push(format!("{prefix} input 'restore-keys': {err}"));
                    }
                }
            }
        }
    }
    if let Some(key) = step.with.get("key") {
        let trimmed = key.trim();
        // For a matrix, charge the expansion budget before checking the resolved key.
        if !matrix && !trimmed.contains("${{") && !trimmed.contains('$') {
            if let Err(err) = rg_process::kept_files::check_actions_cache_key(trimmed) {
                errors.push(format!("{prefix} input 'key': {err}"));
            }
        }
    }
    errors
}

const GITHUB_RUN_EXPRESSIONS: [(&str, &str); 34] = [
    ("github.ref", "${CI_REF}"),
    ("github.ref_name", "${CI_REF_NAME}"),
    ("github.sha", "${CI_SHA}"),
    ("github.event_name", "${CI_EVENT}"),
    ("github.repository", "${CI_REPOSITORY}"),
    ("github.repository_owner", "${CI_REPOSITORY_OWNER}"),
    // Set by both runners for a `schedule` run only; empty otherwise, which is
    // what GitHub's `null` reads as in a string.
    ("github.event.schedule", "${CI_EVENT_SCHEDULE}"),
    // Set by both runners for every run: the pull request's branches for a
    // `pull_request` run, `''` for any other (`rg_core::ci::pull_request_refs`).
    ("github.head_ref", "${CI_HEAD_REF}"),
    ("github.base_ref", "${CI_BASE_REF}"),
    // Runner OS (`Linux`, `macOS`, or `Windows`), set by both runners.
    ("runner.os", "${RUNNER_OS}"),
    // `github.event.*` data variables (see `rg_process::event_context::EVENT_FIELDS`).
    ("github.event.action", "${CI_EVENT_ACTION}"),
    (
        "github.event.repository.full_name",
        "${CI_EVENT_REPO_FULL_NAME}",
    ),
    ("github.event.pull_request.number", "${CI_EVENT_PR_NUMBER}"),
    ("github.event.pull_request.title", "${CI_EVENT_PR_TITLE}"),
    ("github.event.pull_request.body", "${CI_EVENT_PR_BODY}"),
    ("github.event.pull_request.draft", "${CI_EVENT_PR_DRAFT}"),
    ("github.event.pull_request.state", "${CI_EVENT_PR_STATE}"),
    (
        "github.event.pull_request.head.ref",
        "${CI_EVENT_PR_HEAD_REF}",
    ),
    (
        "github.event.pull_request.head.sha",
        "${CI_EVENT_PR_HEAD_SHA}",
    ),
    (
        "github.event.pull_request.head.repo.full_name",
        "${CI_EVENT_PR_HEAD_REPO_FULL_NAME}",
    ),
    (
        "github.event.pull_request.base.ref",
        "${CI_EVENT_PR_BASE_REF}",
    ),
    (
        "github.event.pull_request.base.sha",
        "${CI_EVENT_PR_BASE_SHA}",
    ),
    (
        "github.event.pull_request.base.repo.full_name",
        "${CI_EVENT_PR_BASE_REPO_FULL_NAME}",
    ),
    (
        "github.event.pull_request.user.login",
        "${CI_EVENT_PR_USER_LOGIN}",
    ),
    ("github.event.head_commit.id", "${CI_EVENT_HEAD_COMMIT_ID}"),
    (
        "github.event.head_commit.message",
        "${CI_EVENT_HEAD_COMMIT_MESSAGE}",
    ),
    ("github.event.before", "${CI_EVENT_BEFORE}"),
    ("github.event.after", "${CI_EVENT_AFTER}"),
    ("github.event.ref", "${CI_EVENT_REF}"),
    (
        "github.event.release.tag_name",
        "${CI_EVENT_RELEASE_TAG_NAME}",
    ),
    ("github.event.release.name", "${CI_EVENT_RELEASE_NAME}"),
    ("github.event.release.body", "${CI_EVENT_RELEASE_BODY}"),
    ("github.event.release.draft", "${CI_EVENT_RELEASE_DRAFT}"),
    (
        "github.event.release.prerelease",
        "${CI_EVENT_RELEASE_PRERELEASE}",
    ),
];

/// The job variable `${{ github.event.inputs.<name> }}` reads in a text field:
/// the `workflow_dispatch` input of that name as text, installed on every job
/// by [`GiteaWorkflow::resolve_event_inputs`].
///
/// Not `INPUT_<NAME>`, which is what `inputs.<name>` reads: in a job a reusable
/// workflow brings, that is the called workflow's own `with:`, while
/// `github.event` is still the event of the run — the dispatch of the file
/// that called it.
pub(crate) fn event_input_environment_name(name: &str) -> String {
    format!("EVENT_{}", input_environment_name(name))
}

fn context_member<'a>(key: &'a str, context: &str) -> Option<&'a str> {
    key.strip_prefix(context)
        .and_then(|rest| rest.strip_prefix('.'))
        .filter(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

fn supported_run_expression(key: &str) -> bool {
    // `steps.*` / `needs.*` have a value only between two steps; they are
    // carried to the runner verbatim, and whether each names a step or a job
    // that exists where it is used is `unresolvable_runtime_references`'s
    // question.
    rg_process::ci_steps::RuntimeKey::parse(key).is_some()
        || GITHUB_RUN_EXPRESSIONS
        .iter()
        .any(|(supported, _)| key == *supported)
        // `vars.*` is absent on purpose: `resolve_vars` has already written
        // every one as its value before this check runs, so one still standing
        // is a variable the run had no source for. An `env.*` value with the
        // same name is a different Actions context.
        || ["env", "secrets", "matrix", "inputs", "github.event.inputs"]
            .iter()
            .any(|context| context_member(key, context).is_some())
}

fn workflow_expressions(input: &str) -> Vec<String> {
    let mut expressions = Vec::new();
    let mut rest = input;
    while let Some(open) = rest.find("${{") {
        let after_open = &rest[open + 3..];
        let Some(close) = end_of_expression(after_open) else {
            expressions.push("<missing closing `}}`>".into());
            break;
        };
        let key = after_open[..close].trim();
        expressions.push(if key.is_empty() {
            "<empty expression>".into()
        } else {
            key.to_owned()
        });
        rest = &after_open[close + 2..];
    }
    expressions
}

fn unsupported_run_expressions(input: &str) -> Vec<String> {
    workflow_expressions(input)
        .into_iter()
        .filter(|expression| !supported_run_expression(expression))
        .collect()
}

/// Whether `expression` is supported inside an `actions/cache*` input (`key`,
/// `restore-keys`, `path`): everything [`supported_run_expression`] accepts
/// plus runner-evaluated expressions such as `hashFiles(...)`, `runner.os`,
/// `format(...)`, etc.
fn supported_cache_expression(expression: &str) -> bool {
    supported_run_expression(expression)
        || rg_process::ci_condition::validate_step_text_expression(expression, |name| {
            supported_run_expression(name)
        })
        .is_ok()
}

fn unsupported_cache_expressions(input: &str) -> Vec<String> {
    workflow_expressions(input)
        .into_iter()
        .filter(|expression| !supported_cache_expression(expression))
        .collect()
}

fn text_needs_runner_cache_eval(input: &str) -> bool {
    workflow_expressions(input).iter().any(|expr| {
        rg_process::ci_condition::calls_hash_files(expr)
            || rg_process::ci_condition::reads_runner_os(expr)
            || !supported_run_expression(expr)
    })
}

fn job_field_expression(key: &str) -> Option<ActionExpression> {
    match key {
        "github.ref" => Some(ActionExpression::GithubRef),
        "github.ref_name" => Some(ActionExpression::GithubRefName),
        "github.sha" => Some(ActionExpression::GithubSha),
        "github.event_name" => Some(ActionExpression::GithubEventName),
        "github.repository" => Some(ActionExpression::GithubRepository),
        "github.repository_owner" => Some(ActionExpression::GithubRepositoryOwner),
        _ => context_member(key, "matrix")
            .map(|name| ActionExpression::Matrix(name.to_owned()))
            .or_else(|| {
                context_member(key, "inputs").map(|name| ActionExpression::Input(name.to_owned()))
            })
            .or_else(|| {
                context_member(key, "github.event.inputs")
                    .map(|name| ActionExpression::EventInput(name.to_owned()))
            })
            .or_else(|| {
                rg_process::event_context::field_by_expression(key)
                    .map(|field| ActionExpression::EventField(field.expression.to_owned()))
            }),
    }
}

pub(crate) fn compile_action_template(input: &str) -> Option<ActionTemplate> {
    let mut parts = Vec::new();
    let mut rest = input;
    let mut found = false;
    while let Some(open) = rest.find("${{") {
        found = true;
        if open > 0 {
            parts.push(ActionTemplatePart::Literal(rest[..open].to_owned()));
        }
        let after_open = &rest[open + 3..];
        let Some(close) = end_of_expression(after_open) else {
            parts.push(ActionTemplatePart::Expression(
                ActionExpression::Unsupported("<missing closing `}}`>".into()),
            ));
            rest = "";
            break;
        };
        let key = after_open[..close].trim();
        let expression = job_field_expression(key).unwrap_or_else(|| {
            ActionExpression::Unsupported(if key.is_empty() {
                "<empty expression>".into()
            } else {
                key.to_owned()
            })
        });
        parts.push(ActionTemplatePart::Expression(expression));
        rest = &after_open[close + 2..];
    }
    if !found {
        return None;
    }
    if !rest.is_empty() {
        parts.push(ActionTemplatePart::Literal(rest.to_owned()));
    }
    Some(ActionTemplate::new(parts))
}

fn split_action_template(value: Option<String>) -> (Option<String>, Option<ActionTemplate>) {
    match value {
        Some(value) => match compile_action_template(&value) {
            Some(template) => (None, Some(template)),
            None => (Some(value), None),
        },
        None => (None, None),
    }
}

/// A cache with its paths compiled, when one of them reads an expression: it
/// has none of its own then.
fn split_cache(mut cache: CacheConfig) -> (CacheConfig, Option<Vec<ActionTemplate>>) {
    let (paths, templates) = split_action_template_list(Some(std::mem::take(&mut cache.paths)));
    cache.paths = paths.unwrap_or_default();
    (cache, templates)
}

/// [`split_cache`] of an artifact: its name and its paths.
fn split_artifacts(
    mut artifacts: ArtifactsConfig,
) -> (
    ArtifactsConfig,
    Option<ActionTemplate>,
    Option<Vec<ActionTemplate>>,
) {
    let (name, name_template) = split_action_template(artifacts.name.take());
    artifacts.name = name;
    let (paths, templates) = split_action_template_list(Some(std::mem::take(&mut artifacts.paths)));
    artifacts.paths = paths.unwrap_or_default();
    (artifacts, name_template, templates)
}

fn split_action_template_list(
    values: Option<Vec<String>>,
) -> (Option<Vec<String>>, Option<Vec<ActionTemplate>>) {
    let Some(values) = values else {
        return (None, None);
    };
    let compiled = values
        .iter()
        .map(|value| compile_action_template(value))
        .collect::<Vec<_>>();
    if compiled.iter().all(Option::is_none) {
        return (Some(values), None);
    }
    let templates = values
        .into_iter()
        .zip(compiled)
        .map(|(value, template)| template.unwrap_or_else(|| ActionTemplate::literal(value)))
        .collect();
    (None, Some(templates))
}

/// Every user-authored string passed through [`JobEnv::substitute`].
///
/// An expression that survives that function lands either in `sh -c` (where
/// `${{` is a `bad substitution`) or in a runner environment as a convincing
/// but false literal. Reject it while reading the workflow and name the exact
/// site instead.
fn unsupported_run_expression_sites(workflow: &GiteaWorkflow) -> Vec<String> {
    let mut unsupported = Vec::new();
    let mut cache_unsupported = Vec::new();
    let mut inspect = |site: String, value: &str| {
        unsupported.extend(
            unsupported_run_expressions(value)
                .into_iter()
                .map(|expression| format!("{site} expression `{expression}`")),
        );
    };

    for (name, value) in &workflow.env {
        inspect(format!("env.{name}"), value);
    }
    if let Some(directory) = workflow
        .defaults
        .as_ref()
        .and_then(|defaults| defaults.run.as_ref())
        .and_then(|run| run.working_directory.as_deref())
    {
        inspect("defaults.run.working-directory".into(), directory);
    }

    for (job_name, job) in &workflow.jobs {
        for (name, value) in &job.env {
            inspect(format!("{job_name}: env.{name}"), value);
        }
        if let Some(container) = &job.container {
            for (name, value) in &container.env {
                inspect(format!("{job_name}: container.env.{name}"), value);
            }
        }
        for (key, service) in &job.services {
            inspect(format!("{job_name}: services.{key}.image"), &service.image);
            for (name, value) in &service.env {
                inspect(format!("{job_name}: services.{key}.env.{name}"), value);
            }
            if let Some(credentials) = &service.credentials {
                inspect(
                    format!("{job_name}: services.{key}.credentials.username"),
                    &credentials.username,
                );
                inspect(
                    format!("{job_name}: services.{key}.credentials.password"),
                    &credentials.password,
                );
            }
        }
        if let Some(directory) = job
            .defaults
            .as_ref()
            .and_then(|defaults| defaults.run.as_ref())
            .and_then(|run| run.working_directory.as_deref())
        {
            inspect(
                format!("{job_name}: defaults.run.working-directory"),
                directory,
            );
        }
        for (index, step) in job.steps.iter().enumerate() {
            let site = format!("{job_name}: step {}", index + 1);
            for (name, value) in &step.env {
                inspect(format!("{site} env.{name}"), value);
            }
            if let Some(run) = &step.run {
                inspect(format!("{site} run"), run);
            }
            if let Some(directory) = &step.working_directory {
                inspect(format!("{site} working-directory"), directory);
            }
            let is_cache_step = step.uses.as_deref().is_some_and(is_cache);
            if let Some(key) = step.with.get("key") {
                if is_cache_step {
                    cache_unsupported.extend(
                        unsupported_cache_expressions(key)
                            .into_iter()
                            .map(|expression| format!("{site} with.key expression `{expression}`")),
                    );
                } else {
                    inspect(format!("{site} with.key"), key);
                }
            }
            if is_cache_step {
                if let Some(restore_keys) = step.with.get("restore-keys") {
                    cache_unsupported.extend(
                        unsupported_cache_expressions(restore_keys)
                            .into_iter()
                            .map(|expression| {
                                format!("{site} with.restore-keys expression `{expression}`")
                            }),
                    );
                }
            }
        }
    }

    drop(inspect);
    unsupported.extend(cache_unsupported);
    unsupported
}

/// Expressions that are supported where they stand and still have no value
/// there: the one a variable takes is not known yet, or the program that reads
/// the script would see a `${NAME}` as text.
fn expressions_without_a_value(workflow: &GiteaWorkflow) -> Vec<String> {
    let listed = |keys: &BTreeSet<String>| {
        keys.iter()
            .map(|key| format!("`{key}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut problems = BTreeSet::new();
    for (job_name, job) in &workflow.jobs {
        // The workflow is refused already; reading on would be for nothing.
        if workflow.budget.check().is_err() {
            break;
        }
        workflow.budget.enter(format!("jobs.{job_name}"));
        let env = match JobEnv::of(workflow, job) {
            Ok(env) => env,
            Err(reason) => {
                problems.insert(format!("{job_name}: {reason}"));
                continue;
            }
        };
        // A matrix variant has its row, and its `if:` answered, before any
        // runner sees it.
        for (name, mut unknown) in job
            .condition
            .iter()
            .flat_map(|condition| env.unknown_in_condition(condition, None))
        {
            unknown.retain(|key| context_member(key, "matrix").is_none());
            if !unknown.is_empty() {
                problems.insert(format!(
                    "{job_name}: the job's if: reads `{name}`, which takes {} and has no value \
                     before the job starts",
                    listed(&unknown)
                ));
            }
        }
        let matrix = job
            .strategy
            .as_ref()
            .and_then(|strategy| strategy.matrix.as_ref());
        for text in matrix.into_iter().flat_map(|matrix| matrix.texts()) {
            // GitHub reads no `env.*` in a `strategy:` either.
            let mut unknown = workflow_expressions(text)
                .into_iter()
                .filter(|key| context_member(key, "env").is_some())
                .collect::<BTreeSet<_>>();
            if let Err(keys) = env.known_text(text, None, Known::AnyRun) {
                unknown.extend(keys);
            }
            if !unknown.is_empty() {
                problems.insert(format!(
                    "{job_name}: strategy.matrix reads {}, which has no value when the variants \
                     are made",
                    listed(&unknown)
                ));
            }
        }
        for expression in matrix.into_iter().flat_map(|matrix| matrix.expressions()) {
            // Filled in by now, if there is a repository to have them.
            let left = names_in_condition(&expression.reading)
                .into_iter()
                .filter(|name| context_member(name, "vars").is_some())
                .collect::<BTreeSet<_>>();
            if !left.is_empty() {
                problems.insert(format!(
                    "{job_name}: strategy.matrix reads {}, which has no value here",
                    listed(&left)
                ));
            }
        }
        let default_shell = workflow.default_shell(job);
        for (index, step) in job.steps.iter().enumerate() {
            let site = format!("{job_name}: step {}", index + 1);
            // A checkout is done for every job, whatever its `if:` says.
            let uses = step
                .uses
                .as_ref()
                .filter(|uses| !uses.starts_with("actions/checkout"));
            if let (Some(uses), Some(condition)) = (uses, &step.condition) {
                for (name, mut unknown) in env.unknown_in_condition(condition, Some(&step.env)) {
                    // Each variant answers for itself, and the runner for what
                    // it alone has (`VariantAction`).
                    unknown.retain(|key| {
                        context_member(key, "matrix").is_none() && !is_runtime_name(key)
                    });
                    if !unknown.is_empty() {
                        problems.insert(format!(
                            "{site} {uses} if: reads `{name}`, which takes {} — the engine runs \
                             this action itself, and its if: has no such value",
                            listed(&unknown)
                        ));
                    }
                }
            }
            if let Some(run) = &step.run {
                let shell = step.shell.as_deref().or(default_shell.as_deref());
                if let Err(reason) = script_for(
                    &env.parts(run, Some(&step.env), true),
                    &step.env,
                    &env.secrets,
                    shell,
                ) {
                    problems.insert(format!("{site} run {reason}"));
                }
            }
        }
    }
    problems.into_iter().collect()
}

/// Every place a workflow sets or reads a variable that is a mark of the runner
/// ([`is_a_mark`]).
///
/// One is what a `$` of somebody's text is written with. A workflow's
/// variable of that name would stand in every such place, and reading it would
/// be reading the mark. A matrix key is a variable as well; it is refused with
/// the variant it names (`create_variant_jobs`), for a job may have left it.
fn uses_of_a_reserved_mark(workflow: &GiteaWorkflow) -> Vec<String> {
    fn read_in(expression: &str) -> impl Iterator<Item = String> {
        names_in_condition(expression).into_iter().filter(|name| {
            ["env", "secrets"]
                .iter()
                .any(|context| context_member(name, context).is_some_and(is_a_mark))
        })
    }

    let mut found = BTreeSet::new();
    let mut env = |site: String, values: &HashMap<String, String>| {
        for name in values.keys().filter(|name| is_a_mark(name)) {
            found.insert(format!("{site}env.{name}"));
        }
        for (name, value) in values {
            for expression in workflow_expressions(value) {
                found.extend(read_in(&expression).map(|read| format!("{site}env.{name} `{read}`")));
            }
        }
    };
    env(String::new(), &workflow.env);
    for (job_name, job) in &workflow.jobs {
        env(format!("{job_name}: "), &job.env);
        if let Some(container) = &job.container {
            env(format!("{job_name}: container."), &container.env);
        }
        for (key, service) in &job.services {
            env(format!("{job_name}: services.{key}."), &service.env);
        }
        for (index, step) in job.steps.iter().enumerate() {
            env(format!("{job_name}: step {} ", index + 1), &step.env);
        }
    }

    let mut text = |site: String, value: &str| {
        for expression in workflow_expressions(value) {
            found.extend(read_in(&expression).map(|read| format!("{site} `{read}`")));
        }
    };
    let directory = |defaults: &Option<GiteaDefaults>| {
        defaults
            .as_ref()
            .and_then(|defaults| defaults.run.as_ref())
            .and_then(|run| run.working_directory.clone())
            .unwrap_or_default()
    };
    text(
        "defaults.run.working-directory".into(),
        &directory(&workflow.defaults),
    );
    for (job_name, job) in &workflow.jobs {
        text(
            format!("{job_name}: defaults.run.working-directory"),
            &directory(&job.defaults),
        );
        for (name, value) in &job.outputs {
            text(format!("{job_name}: outputs.{name}"), value);
        }
        if let Some(url) = job.environment_url() {
            text(format!("{job_name}: environment.url"), url);
        }
        for (key, service) in &job.services {
            let site = format!("{job_name}: services.{key}");
            text(format!("{site}.image"), &service.image);
            if let Some(credentials) = &service.credentials {
                text(format!("{site}.credentials"), &credentials.username);
                text(format!("{site}.credentials"), &credentials.password);
            }
        }
        for (index, step) in job.steps.iter().enumerate() {
            let site = format!("{job_name}: step {}", index + 1);
            for (field, value) in [
                ("name", &step.name),
                ("run", &step.run),
                ("working-directory", &step.working_directory),
            ] {
                text(
                    format!("{site} {field}"),
                    value.as_deref().unwrap_or_default(),
                );
            }
            for (input, value) in &step.with {
                text(format!("{site} with.{input}"), value);
            }
        }
    }

    for (job_name, job) in &workflow.jobs {
        let of_the_job = job.condition.iter().map(|condition| ("", condition));
        let of_its_steps = job
            .steps
            .iter()
            .filter_map(|step| Some(("a step's ", step.condition.as_ref()?)));
        for (whose, condition) in of_the_job.chain(of_its_steps) {
            found.extend(read_in(condition).map(|read| format!("{job_name}: {whose}if: `{read}`")));
        }
    }

    found
        .into_iter()
        .map(|site| format!("{site}: {}", crate::RESERVED_MARK))
        .collect()
}

/// The names a condition reads, outside its quoted strings. A condition is an
/// expression of its own rather than text with `${{ }}` in it, so the names
/// are read off its identifiers.
fn names_in_condition(condition: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for ch in condition.chars() {
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            continue;
        }
        if ch.is_ascii_alphanumeric()
            || matches!(ch, '_' | '.' | '-')
            || (ch == '*' && current.ends_with('.'))
        {
            current.push(ch);
        } else if !current.is_empty() {
            names.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        names.push(current);
    }
    names
}

/// Whether the event alone keeps a step with this condition from running,
/// however the steps before it end. One that reads anything only the runner
/// has — `env.*` too, which a step may write — may run.
pub(crate) fn never_runs(condition: &str, event: &HashMap<String, String>) -> bool {
    names_in_condition(condition)
        .iter()
        .all(|name| !name.contains('.') || name.starts_with("github."))
        && [false, true].into_iter().all(|failed| {
            let status = crate::condition::StepStatus {
                failed,
                ..Default::default()
            };
            crate::condition::evaluate_step_condition(condition, event, status)
                .is_ok_and(|runs| !runs)
        })
}

/// Whether a condition reads a coordinate of the matrix.
pub(crate) fn reads_matrix(condition: &str) -> bool {
    names_in_condition(condition)
        .iter()
        .any(|name| context_member(name, "matrix").is_some())
}

/// Whether a condition's name is one only the runner has a value for: what a
/// step or a needed job left, or a filter over those.
fn is_runtime_name(name: &str) -> bool {
    rg_process::ci_steps::RuntimeKey::parse(name).is_some() || crate::condition::is_filter(name)
}

/// The `steps.*` / `needs.*` names among [`names_in_condition`].
fn runtime_names_in_condition(condition: &str) -> Vec<String> {
    names_in_condition(condition)
        .into_iter()
        .filter(|name| rg_process::ci_steps::RuntimeKey::parse(name).is_some())
        .collect()
}

/// What is wrong with the `if:` of the jobs that call a reusable workflow, once
/// each is flattened into the jobs it brings.
///
/// It is judged as the condition of any other job is, against the caller's own
/// `needs:`. Only `env.*` and `matrix.*` are refused besides: a call has
/// neither, as on GitHub, and here they would be read off the called job.
fn unsupported_call_conditions(workflow: &GiteaWorkflow) -> Vec<String> {
    let mut problems = BTreeSet::new();
    for call in workflow.jobs.values().flat_map(|job| &job.calls) {
        let Some(condition) = call.condition.as_deref() else {
            continue;
        };
        let job_name = &call.job;
        if let Err(error) = validate_condition_of_job(condition, !call.needs.is_empty()) {
            problems.insert(format!(
                "{job_name}: unsupported job condition {condition}: {error:#}"
            ));
            continue;
        }
        let needs = aliased_needs(job_name, &call.needs, &call.needed_calls);
        for name in names_in_condition(condition) {
            if name.starts_with("env.") || name.starts_with("matrix.") {
                problems.insert(format!(
                    "{job_name}: unsupported job condition {condition}: `{name}` has no value in \
                     the condition of a job that calls a reusable workflow"
                ));
            } else if let Some(
                rg_process::ci_steps::RuntimeKey::NeedsOutput { job, .. }
                | rg_process::ci_steps::RuntimeKey::NeedsResult(job),
            ) = rg_process::ci_steps::RuntimeKey::parse(&name)
            {
                if named(&needs, &job).is_none() {
                    problems.insert(format!(
                        "{job_name}: if expression `{name}`: `{job}` is not a job this job needs"
                    ));
                }
            }
        }
    }
    problems.into_iter().collect()
}

/// The names `strategy.*` has.
pub(crate) const STRATEGY_KEYS: [&str; 4] = [
    "strategy.fail-fast",
    "strategy.job-index",
    "strategy.job-total",
    "strategy.max-parallel",
];

/// What is wrong with the expressions a job is evaluated once its turn comes: those
/// of its `concurrency:` and of `environment.deployment`, whose inputs and variables
/// are literals by now. On GitHub neither reads `env.*` either.
fn unsupported_expressions_of_a_turn(workflow: &GiteaWorkflow) -> Vec<String> {
    use rg_process::ci_steps::RuntimeKey;
    let mut problems = Vec::new();
    for (job_name, job) in &workflow.jobs {
        let mut fields = Vec::new();
        if let Some(concurrency) = &job.concurrency {
            if concurrency.group.trim().is_empty() {
                problems.push(format!("{job_name}: concurrency.group is empty"));
            }
            fields.push(("concurrency.group", concurrency.group.as_str()));
            if let Some(CancelInProgress::Reads { expression, .. }) =
                &concurrency.cancel_in_progress
            {
                fields.push(("concurrency.cancel-in-progress", expression));
            }
        }
        let environment = job.environment.as_ref();
        if let Some(deployment) = environment.and_then(GiteaEnvironment::deployment) {
            fields.push(("environment.deployment", deployment));
        }
        if fields.is_empty() {
            continue;
        }
        // A root of a called workflow needs nothing in the file it is written in.
        let needs = if job.needs_of_caller {
            BTreeMap::new()
        } else {
            needs_aliases(job_name, job)
        };
        let known = |name: &str| {
            crate::condition::GITHUB_CONTEXT_KEYS.contains(&name)
                || STRATEGY_KEYS.contains(&name)
                || context_member(name, "matrix").is_some()
                || match RuntimeKey::parse(name) {
                    Some(RuntimeKey::NeedsOutput { job, .. } | RuntimeKey::NeedsResult(job)) => {
                        named(&needs, &job).is_some()
                    }
                    Some(_) => false,
                    None => name.starts_with("needs.") && crate::condition::is_filter(name),
                }
        };
        for (key, text) in fields {
            for expression in workflow_expressions(text) {
                if let Err(reason) = refuse_status_functions(&expression) {
                    problems.push(format!("{job_name}: {key} `{expression}`: {reason}"));
                    continue;
                }
                let known = |name: &str| {
                    known(name) || (name == "github.workflow" && key.starts_with("concurrency."))
                };
                if let Err(error) = rg_process::ci_condition::validate_value(&expression, known) {
                    problems.push(format!(
                        "{job_name}: {key} `{expression}`: {error:#}. It may read `github.*`, \
                         `inputs.NAME`, `vars.NAME`, `matrix.*`, `strategy.*` and the `needs.*` \
                         of the jobs this job needs"
                    ));
                }
            }
        }
    }
    problems.sort();
    problems
}

/// Judge the `if:` of a job: one that lists `needs:` is decided once they have
/// finished and may read what they left, any other when the graph is written.
fn validate_condition_of_job(condition: &str, has_needs: bool) -> Result<()> {
    if has_needs {
        crate::condition::validate_job_condition(condition)
    } else {
        crate::condition::validate_condition(condition)
    }
}

/// The id each `needs:` entry of `job` is named by in its own expressions →
/// the job's name in `workflow.jobs`.
///
/// A job of an expanded reusable workflow is named `caller/child`, and its
/// `needs:` were rewritten to `caller/sibling` — but the file it came from
/// spells the sibling `needs.sibling`. The prefix is the caller's, so it is
/// taken off again for the alias.
fn needs_aliases(job_name: &str, job: &GiteaJob) -> std::collections::BTreeMap<String, String> {
    aliased_needs(
        job_name,
        job.needs.as_deref().unwrap_or_default(),
        &job.needed_calls,
    )
}

/// What the calls a job or a call needs leave, by the alias of [`aliased_needs`],
/// for the runner and the conditions that read it.
fn aliased_calls(job_name: &str, calls: &NeededCalls) -> rg_process::ci_steps::NeededCalls {
    let names = aliased_needs(job_name, &[], calls);
    rg_process::ci_steps::NeededCalls(
        names
            .into_iter()
            .filter_map(|(alias, name)| Some((alias, calls.get(&name)?.clone())))
            .collect(),
    )
}

/// [`needs_aliases`] for a `needs:` list on its own — a job's or a call's. A call
/// among them is one job to whoever needs it: it stands here in the place of the
/// jobs it brought, which `needs.*.result` would count one by one.
fn aliased_needs(
    job_name: &str,
    needs: &[String],
    calls: &NeededCalls,
) -> std::collections::BTreeMap<String, String> {
    let prefix = job_name
        .rsplit_once('/')
        .map(|(prefix, _)| format!("{prefix}/"));
    // The calls a name may be of: what stands before each `/` in it.
    let of_a_call = |job: &str| {
        job.match_indices('/')
            .any(|(at, _)| calls.contains_key(&job[..at]))
    };
    needs
        .iter()
        .filter(|job| !of_a_call(job))
        .chain(calls.keys())
        .map(|dependency| {
            let alias = prefix
                .as_deref()
                .and_then(|prefix| dependency.strip_prefix(prefix))
                .unwrap_or(dependency);
            (alias.to_string(), dependency.clone())
        })
        .collect()
}

/// `steps.*` and `needs.*` name a step or a job, and the name has to exist
/// where it is read — a reference to one that does not is refused by its
/// name here, rather than read as the empty string at run time (which is what
/// GitHub's own runner would hand the step, silently).
///
/// - `steps.<id>` reads a step of the same job that ran before this one; a
///   job's `outputs:` may read any of its steps.
/// - `needs.<id>` reads a job this one lists under `needs:`.
/// - Neither has a value in a workflow or job variable, a working-directory
///   default, or the inputs of a natively implemented action, which are all
///   decided before any step runs — except that a job variable may read what
///   a needed job left.
fn unresolvable_runtime_references(workflow: &GiteaWorkflow) -> Vec<String> {
    use rg_process::ci_steps::RuntimeKey;
    let keys = |text: &str| {
        workflow_expressions(text)
            .into_iter()
            .filter_map(|key| RuntimeKey::parse(&key).map(|parsed| (key, parsed)))
            .collect::<Vec<_>>()
    };
    let mut problems = Vec::new();
    let nowhere = |site: String, text: &str, problems: &mut Vec<String>| {
        for (key, _) in keys(text) {
            problems.push(format!(
                "{site} expression `{key}`: nothing has run when this is read, so no step or \
                 needed job has a value for it"
            ));
        }
    };
    for (name, value) in &workflow.env {
        nowhere(format!("env.{name}"), value, &mut problems);
    }
    if let Some(directory) = workflow
        .defaults
        .as_ref()
        .and_then(|defaults| defaults.run.as_ref())
        .and_then(|run| run.working_directory.as_deref())
    {
        nowhere(
            "defaults.run.working-directory".into(),
            directory,
            &mut problems,
        );
    }

    for (job_name, job) in &workflow.jobs {
        let needs = needs_aliases(job_name, job);
        let declared_ids = job
            .steps
            .iter()
            .filter_map(|step| step.id.as_deref())
            .collect::<std::collections::HashSet<_>>();
        let needed = |site: &str, key: &str, parsed: &RuntimeKey| -> Option<String> {
            let (RuntimeKey::NeedsOutput { job: needed, .. } | RuntimeKey::NeedsResult(needed)) =
                parsed
            else {
                return None;
            };
            named(&needs, needed).is_none().then(|| {
                let listed = if needs.is_empty() {
                    "it needs no job".to_string()
                } else {
                    format!(
                        "it needs {}",
                        needs.keys().cloned().collect::<Vec<_>>().join(", ")
                    )
                };
                format!(
                    "{site} expression `{key}`: `{needed}` is not a job this job needs — {listed}"
                )
            })
        };
        let has = |ids: &std::collections::HashSet<&str>, id: &str| {
            ids.iter()
                .any(|known| crate::condition::same_name(known, id))
        };
        let step_ref = |parsed: &RuntimeKey| match parsed {
            RuntimeKey::StepOutput { step, .. }
            | RuntimeKey::StepOutcome(step)
            | RuntimeKey::StepConclusion(step) => Some(step.clone()),
            _ => None,
        };

        if let Some(spec) = job
            .strategy
            .as_ref()
            .and_then(|strategy| strategy.matrix.as_ref())
        {
            for reference in spec.needs_outputs() {
                let parsed = RuntimeKey::NeedsOutput {
                    job: reference.job.clone(),
                    name: reference.output.clone(),
                };
                if let Some(problem) = needed(
                    &format!("{job_name}: strategy.matrix"),
                    &reference.to_string(),
                    &parsed,
                ) {
                    problems.push(problem);
                }
            }
        }

        if let Some(condition) = &job.condition {
            for key in runtime_names_in_condition(condition) {
                if let Some(parsed) = RuntimeKey::parse(&key) {
                    if let Some(problem) = needed(&format!("{job_name}: if"), &key, &parsed) {
                        problems.push(problem);
                    }
                }
            }
        }

        let job_level = |site: String, text: &str, problems: &mut Vec<String>| {
            for (key, parsed) in keys(text) {
                if step_ref(&parsed).is_some() {
                    problems.push(format!(
                        "{site} expression `{key}`: a job variable is set before the job's first \
                         step runs"
                    ));
                } else if let Some(problem) = needed(&site, &key, &parsed) {
                    problems.push(problem);
                }
            }
        };
        for (name, value) in &job.env {
            job_level(format!("{job_name}: env.{name}"), value, &mut problems);
        }
        if let Some(container) = &job.container {
            for (name, value) in &container.env {
                job_level(
                    format!("{job_name}: container.env.{name}"),
                    value,
                    &mut problems,
                );
            }
        }
        if let Some(directory) = job
            .defaults
            .as_ref()
            .and_then(|defaults| defaults.run.as_ref())
            .and_then(|run| run.working_directory.as_deref())
        {
            nowhere(
                format!("{job_name}: defaults.run.working-directory"),
                directory,
                &mut problems,
            );
        }

        let mut earlier = std::collections::HashSet::new();
        for (index, step) in job.steps.iter().enumerate() {
            let site = format!("{job_name}: step {}", index + 1);
            if step
                .run
                .as_deref()
                .is_some_and(|run| run.contains("::set-output"))
            {
                problems.push(format!(
                    "{site} run uses the `::set-output` workflow command, which GitHub disabled; \
                     write `name=value` to $GITHUB_OUTPUT instead"
                ));
            }
            let is_cache_step = step.uses.as_deref().is_some_and(is_cache);
            if step.uses.is_some() {
                for (input, value) in &step.with {
                    if is_cache_step && matches!(input.as_str(), "key" | "restore-keys" | "path") {
                        continue;
                    }
                    nowhere(format!("{site} with.{input}"), value, &mut problems);
                }
            }
            let mut texts = Vec::new();
            if is_cache_step {
                for input in ["key", "restore-keys", "path"] {
                    if let Some(value) = step.with.get(input) {
                        let refs = workflow_expressions(value)
                            .into_iter()
                            .flat_map(|expr| rg_process::ci_condition::names(&expr))
                            .filter_map(|key| RuntimeKey::parse(&key).map(|parsed| (key, parsed)))
                            .collect();
                        texts.push((format!("with.{input}"), refs));
                    }
                }
            }
            if let Some(run) = &step.run {
                texts.push(("run".to_string(), keys(run)));
            }
            for (name, value) in &step.env {
                texts.push((format!("env.{name}"), keys(value)));
            }
            if let Some(directory) = &step.working_directory {
                texts.push(("working-directory".to_string(), keys(directory)));
            }
            if let Some(condition) = &step.condition {
                texts.push((
                    "if".to_string(),
                    runtime_names_in_condition(condition)
                        .into_iter()
                        .filter_map(|key| RuntimeKey::parse(&key).map(|parsed| (key, parsed)))
                        .collect(),
                ));
            }
            for (field, found) in texts {
                for (key, parsed) in found {
                    let at = format!("{site} {field}");
                    if let Some(id) = step_ref(&parsed) {
                        if !has(&earlier, &id) {
                            let why = if has(&declared_ids, &id) {
                                "only a step that ran before this one has a value"
                            } else {
                                "no step of this job has that id"
                            };
                            problems.push(format!("{at} expression `{key}`: `{id}` — {why}"));
                        }
                    } else if let Some(problem) = needed(&at, &key, &parsed) {
                        problems.push(problem);
                    }
                }
            }
            if let Some(id) = step.id.as_deref() {
                earlier.insert(id);
            }
        }

        // Read where the outputs are, by the same names and by those of the run.
        if let Some(url) = job.environment_url() {
            let site = format!("{job_name}: environment.url");
            for key in workflow_expressions(url) {
                let problem = match RuntimeKey::parse(&key) {
                    Some(parsed) => match step_ref(&parsed) {
                        Some(id) if !has(&declared_ids, &id) => Some(format!(
                            "{site} expression `{key}`: no step of this job has the id `{id}`"
                        )),
                        Some(_) => None,
                        None => needed(&site, &key, &parsed),
                    },
                    None if read_in_a_url(&key) => None,
                    None => Some(format!(
                        "{site} expression `{key}`: it reads one name of `steps.*`, `needs.*`, \
                         `env.*`, `vars.*`, `inputs.*`, `matrix.*` or `github.*`, and no secret"
                    )),
                };
                problems.extend(problem);
            }
        }

        let mut names = job.outputs.keys().collect::<Vec<_>>();
        names.sort();
        for name in names {
            let site = format!("{job_name}: outputs.{name}");
            if !rg_process::ci_steps::valid_runtime_name(name) {
                problems.push(format!(
                    "{site}: an output name is a letter or `_`, then letters, digits, `-` and `_`"
                ));
            }
            let value = &job.outputs[name];
            for key in workflow_expressions(value) {
                match RuntimeKey::parse(&key) {
                    Some(parsed) => {
                        if let Some(id) = step_ref(&parsed) {
                            if !has(&declared_ids, &id) {
                                problems.push(format!(
                                    "{site} expression `{key}`: no step of this job has the id `{id}`"
                                ));
                            }
                        } else if let Some(problem) = needed(&site, &key, &parsed) {
                            problems.push(problem);
                        }
                    }
                    None if context_member(&key, "env").is_some() => {}
                    None => problems.push(format!(
                        "{site} expression `{key}`: a job output reads `steps.*`, `needs.*` and \
                         `env.*`"
                    )),
                }
            }
        }
    }
    problems.sort();
    problems
}

/// Whether an expression of `environment.url` is known here: what the run and the
/// variant have, and `env.*`. What a step or a needed job left is judged by itself.
fn read_in_a_url(key: &str) -> bool {
    GITHUB_RUN_EXPRESSIONS
        .iter()
        .any(|(supported, _)| key == *supported && *supported != "runner.os")
        || ["env", "matrix", "inputs", "github.event.inputs"]
            .iter()
            .any(|context| context_member(key, context).is_some())
}

/// Expressions in job fields resolved before a runner starts.
///
/// Supported GitHub and matrix members are compiled into typed templates and
/// rendered for each matrix variant while the pipeline graph is written. Any
/// other context has no value at that boundary, so refuse it by field and
/// expression instead of leaving `${{ ... }}` in `CiConfig`.
fn unsupported_job_field_expression_sites(workflow: &GiteaWorkflow) -> Vec<String> {
    let mut unsupported = Vec::new();
    let mut inspect = |site: String, value: &str| {
        if let Some(template) = compile_action_template(value) {
            unsupported.extend(
                template
                    .unsupported_expressions()
                    .into_iter()
                    .map(|expression| format!("{site} expression `{expression}`")),
            );
        }
    };

    // A run has no matrix variant: `matrix.*` is a job's context, and the
    // run's name is rendered once, before any job exists.
    let mut step_fields = workflow
        .run_name
        .as_deref()
        .and_then(compile_action_template)
        .map(|template| {
            template
                .run_name_unsupported_expressions()
                .into_iter()
                .map(|expression| format!("run-name expression `{expression}`"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for (job_name, job) in &workflow.jobs {
        if let Some(name) = &job.name {
            inspect(format!("{job_name}: name"), name);
        }
        match job_continue_on_error(job) {
            Ok((_, Some(template))) => {
                step_fields.extend(template.unsupported_expressions().into_iter().map(
                    |expression| format!("{job_name}: continue-on-error expression `{expression}`"),
                ))
            }
            Ok((_, None)) => {}
            Err(reason) => step_fields.push(format!("{job_name}: {reason}")),
        }
        match &job.runs_on {
            Some(GiteaRunsOn::Label(value)) => {
                inspect(format!("{job_name}: runs-on"), value);
            }
            Some(GiteaRunsOn::Labels(values)) => {
                for value in values {
                    inspect(format!("{job_name}: runs-on"), value);
                }
            }
            _ => {}
        }
        if let Some(container) = &job.container {
            inspect(format!("{job_name}: container.image"), &container.image);
        }
        if let Some(environment) = job.environment.as_ref().map(GiteaEnvironment::name) {
            inspect(format!("{job_name}: environment.name"), environment);
        }
        for (index, step) in job.steps.iter().enumerate() {
            let uses = step.uses.as_deref().unwrap_or_default();
            // The `with:` inputs that are job fields rather than shell text:
            // an artifact's name/pattern/paths, and a cache's paths (its key is
            // expanded by the runners and checked with the `run:` text).
            let inputs: &[&str] = if is_upload(uses) {
                &["name", "path"]
            } else if is_download(uses) {
                &["name", "pattern", "path"]
            } else if is_cache(uses) {
                &["path"]
            } else {
                &[]
            };
            let allows_workspace = is_upload(uses) || is_download(uses) || is_cache(uses);
            for input in inputs {
                let Some(value) = step.with.get(*input) else {
                    continue;
                };
                // `env.*` is read as text when the job is translated
                // (`JobEnv::in_text`); every other name is the template's.
                let site = format!("{job_name}: step {} with.{input}", index + 1);
                for line in value.lines() {
                    let normalized = if allows_workspace && *input == "path" {
                        strip_github_workspace_prefix(line)
                    } else {
                        line.to_owned()
                    };
                    if is_cache(uses) {
                        step_fields.extend(
                            unsupported_cache_expressions(&normalized)
                                .into_iter()
                                .map(|expression| format!("{site} expression `{expression}`")),
                        );
                    } else if let Some(template) = compile_action_template(&normalized) {
                        step_fields.extend(
                            template
                                .unsupported_expressions()
                                .into_iter()
                                .filter(|expression| context_member(expression, "env").is_none())
                                .map(|expression| format!("{site} expression `{expression}`")),
                        );
                    }
                }
            }
        }
    }

    unsupported.extend(step_fields);
    unsupported
}

/// Context for workflow expression evaluation.
///
/// `repo_owner` / `repo_name` are the `<owner>/<name>` the pipeline is running
/// for. They were declared here and filled with `String::new() // filled later`
/// by the only producer, and nothing read them either — so `${{ github.repository }}`
/// and `${{ github.repository_owner }}` in an `if:` condition resolved to the
/// empty string, which an expression like `github.repository == 'acme/api'`
/// reports as a plain false (card_054e997a46e6).
#[derive(Clone)]
pub struct WorkflowContext {
    pub ref_name: String,
    pub sha: String,
    pub event: String,
    pub repo_owner: String,
    pub repo_name: String,
    /// The `- cron:` entry a `schedule` run fired for — `github.event.schedule`.
    /// `None` for every other event.
    pub event_schedule: Option<String>,
    /// `github.head_ref` / `github.base_ref`: the branches of a pull request,
    /// `''` for every other event (`rg_core::ci::pull_request_refs`).
    pub head_ref: String,
    pub base_ref: String,
    /// The JSON event payload written to `$GITHUB_EVENT_PATH` and projected
    /// into `github.event.*` expressions (`CI_EVENT_*`).
    pub event_payload: Option<serde_json::Value>,
}

impl WorkflowContext {
    /// `<owner>/<name>` — the value GitHub calls `github.repository`.
    pub fn repository(&self) -> String {
        format!("{}/{}", self.repo_owner, self.repo_name)
    }

    /// Clone this context with `event_payload["action"]` set to `action` (when
    /// both `action` and an object `event_payload` are present), so each
    /// matched workflow observes the `github.event.action` that matched its
    /// own `types:` filter.
    pub fn with_event_action(&self, action: Option<&str>) -> Self {
        let mut next = self.clone();
        if let (Some(action), Some(serde_json::Value::Object(map))) =
            (action, next.event_payload.as_mut())
        {
            map.insert(
                "action".to_owned(),
                serde_json::Value::String(rg_process::event_context::truncate_utf8(
                    action,
                    rg_process::event_context::MAX_EVENT_SHORT_BYTES,
                )),
            );
        }
        next
    }
}

/// Validate `jobs.<name>.environment` while the job-map key is still visible.
///
/// Deserializing the final untagged type alone is fail-closed, but serde then
/// reports only that no enum variant matched. That loses the job and author key
/// which a committed workflow must name in its client-facing refusal.
fn validate_job_environments(raw: &serde_json::Value) -> Result<()> {
    const SUPPORTED: &str =
        "Supported fields: environment.name, environment.url, environment.deployment";
    let Some(jobs) = raw
        .as_object()
        .and_then(|root| root.get("jobs"))
        .and_then(serde_json::Value::as_object)
    else {
        return Ok(());
    };

    for (job_name, job) in jobs {
        let Some(environment) = job.as_object().and_then(|job| job.get("environment")) else {
            continue;
        };

        match environment {
            serde_json::Value::String(_) => {}
            serde_json::Value::Object(mapping) => {
                let mut unsupported = mapping
                    .keys()
                    .filter(|key| !["name", "url", "deployment"].contains(&key.as_str()))
                    .map(|key| format!("environment.{key}"))
                    .collect::<Vec<_>>();
                unsupported.sort();
                if !unsupported.is_empty() {
                    anyhow::bail!(
                        "job '{job_name}' uses unsupported environment key(s): {}. {SUPPORTED}",
                        unsupported.join(", ")
                    );
                }
                let Some(name) = mapping.get("name") else {
                    anyhow::bail!(
                        "job '{job_name}' is missing required environment.name. {SUPPORTED}"
                    );
                };
                if name.as_str().is_none() {
                    anyhow::bail!(
                        "job '{job_name}' environment.name must be a string. {SUPPORTED}"
                    );
                }
                if mapping.get("url").is_some_and(|url| !url.is_string()) {
                    anyhow::bail!("job '{job_name}' environment.url must be a string");
                }
                let is_a_choice = |value: &serde_json::Value| match value {
                    serde_json::Value::Bool(_) => true,
                    serde_json::Value::String(text) => {
                        boolean(text).is_some()
                            || crate::condition::whole_expression(text).is_some()
                    }
                    _ => false,
                };
                if let Some(value) = mapping.get("deployment").filter(|value| !is_a_choice(value))
                {
                    anyhow::bail!(
                        "job '{job_name}' environment.deployment must be true, false or an \
                         expression, got `{value}`"
                    );
                }
            }
            _ => anyhow::bail!(
                "job '{job_name}' environment must be a string or a mapping with string environment.name"
            ),
        }
    }

    Ok(())
}

/// Validate `jobs.<name>.strategy` while the job and author-written path are
/// still available for the client-facing refusal: every matrix value becomes
/// one concrete variant or the file is refused, and `fail-fast` /
/// `max-parallel` are the literal values they have to be when the graph is
/// written.
fn validate_job_strategies(raw: &serde_json::Value) -> Result<()> {
    let Some(jobs) = raw
        .as_object()
        .and_then(|root| root.get("jobs"))
        .and_then(serde_json::Value::as_object)
    else {
        return Ok(());
    };

    for (job_name, job) in jobs {
        let Some(strategy) = job
            .as_object()
            .and_then(|job| job.get("strategy"))
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        if let Some(matrix) = strategy.get("matrix") {
            crate::matrix::MatrixSpec::parse(matrix).map_err(|(at, reason)| {
                anyhow::anyhow!("job '{job_name}' strategy.matrix{at} {reason}")
            })?;
        }
        if let Some(fail_fast) = strategy.get("fail-fast") {
            if !fail_fast.is_boolean() {
                anyhow::bail!(
                    "job '{job_name}' strategy.fail-fast must be true or false; an expression \
                     has no value when the graph is written"
                );
            }
        }
        if let Some(max_parallel) = strategy.get("max-parallel") {
            if !max_parallel.as_u64().is_some_and(|value| value >= 1) {
                anyhow::bail!(
                    "job '{job_name}' strategy.max-parallel must be a whole number of at least 1"
                );
            }
        }
    }

    Ok(())
}

/// Validate `jobs.<name>.runs-on` while both the job name and the author's key
/// are still available for the client-facing refusal.
fn validate_job_runs_on(raw: &serde_json::Value) -> Result<()> {
    let Some(jobs) = raw
        .as_object()
        .and_then(|root| root.get("jobs"))
        .and_then(serde_json::Value::as_object)
    else {
        return Ok(());
    };

    for (job_name, job) in jobs {
        let Some(runs_on) = job.as_object().and_then(|job| job.get("runs-on")) else {
            continue;
        };

        GiteaRunsOn::from_yaml(runs_on.clone())
            .map_err(|reason| anyhow::anyhow!("job '{job_name}' {reason}"))?;
    }

    Ok(())
}

/// `text` with the names in its expressions spelled one way: `${{ GitHub['Ref_Name'] }}`
/// is `${{ github.ref_name }}` to everything that looks for what a text reads. What
/// stands beside the expressions is left alone.
pub(crate) fn with_names_spelled_one_way(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("${{") {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("${{") {
        let (before, after) = rest.split_at(open + 3);
        let Some(end) = end_of_expression(after) else {
            break;
        };
        out.push_str(before);
        out.push_str(&crate::condition::with_contexts_in_lower_case(
            &crate::condition::dotted(&after[..end]),
        ));
        out.push_str("}}");
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out.into()
}

impl GiteaWorkflow {
    /// Parse a Gitea Actions workflow YAML string.
    pub fn parse(yaml: &str) -> Result<Self> {
        let spell = with_names_spelled_one_way;
        let raw: serde_json::Value = rg_core::yaml::from_str_spelled(yaml, spell)?;
        validate_job_runs_on(&raw)?;
        validate_job_environments(&raw)?;
        validate_job_strategies(&raw)?;
        let wf: GiteaWorkflow = rg_core::yaml::from_str_spelled(yaml, spell)?;
        Ok(wf)
    }

    fn trigger_input_definitions(
        &self,
        trigger_name: &str,
    ) -> Option<&HashMap<String, GiteaInputDefinition>> {
        let WorkflowTriggers::Single(trigger) = &self.on else {
            return None;
        };
        match trigger_name {
            "workflow_dispatch" => trigger
                .workflow_dispatch
                .as_ref()
                .map(|declaration| &declaration.inputs),
            WORKFLOW_CALL_TRIGGER => trigger
                .workflow_call
                .as_ref()
                .map(|declaration| &declaration.inputs),
            _ => None,
        }
    }

    fn validate_trigger_input_schemas(&self) -> Result<()> {
        let WorkflowTriggers::Single(trigger) = &self.on else {
            return Ok(());
        };
        let mut issues = Vec::new();
        if let Some(declaration) = &trigger.workflow_dispatch {
            collect_trigger_input_schema_issues(
                "workflow_dispatch",
                declaration,
                true,
                &mut issues,
            );
        }
        if let Some(declaration) = &trigger.workflow_call {
            collect_trigger_input_schema_issues(
                WORKFLOW_CALL_TRIGGER,
                declaration,
                false,
                &mut issues,
            );
        }
        issues.sort();
        if issues.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("invalid trigger input schema: {}", issues.join(", "))
        }
    }

    /// The manual-run form declared by this workflow, if it is dispatchable.
    ///
    /// Simple/array spellings can only declare a bare trigger and therefore
    /// produce an empty form. Mapping declarations retain the validated schema
    /// that [`resolve_dispatch_inputs`](Self::resolve_dispatch_inputs) consumes,
    /// so the web form and the runner do not grow separate type vocabularies.
    pub(crate) fn workflow_dispatch_input_schema(
        &self,
    ) -> Result<Option<Vec<rg_core::ci::WorkflowDispatchInput>>> {
        let definitions = match &self.on {
            WorkflowTriggers::Simple(name) if name == rg_core::ci::WORKFLOW_DISPATCH_EVENT => {
                return Ok(Some(Vec::new()));
            }
            WorkflowTriggers::Array(names)
                if names
                    .iter()
                    .any(|name| name == rg_core::ci::WORKFLOW_DISPATCH_EVENT) =>
            {
                return Ok(Some(Vec::new()));
            }
            WorkflowTriggers::Single(trigger) => trigger
                .workflow_dispatch
                .as_ref()
                .map(|declaration| &declaration.inputs),
            _ => None,
        };
        let Some(definitions) = definitions else {
            return Ok(None);
        };

        let mut names = definitions.keys().collect::<Vec<_>>();
        names.sort();
        let mut inputs = Vec::with_capacity(names.len());
        for name in names {
            let definition = &definitions[name];
            let input_type = definition
                .input_type
                .as_ref()
                .unwrap_or(&GiteaInputType::String);
            inputs.push(rg_core::ci::WorkflowDispatchInput {
                name: name.clone(),
                description: definition.description.clone(),
                required: definition.required,
                input_type: input_type.as_str().to_owned(),
                default: definition.default.as_ref().map(GiteaInputValue::as_string),
                options: definition.options.clone().unwrap_or_default(),
            });
        }
        Ok(Some(inputs))
    }

    pub(crate) fn resolve_dispatch_inputs(
        &mut self,
        provided: &HashMap<String, String>,
    ) -> Result<()> {
        let definitions = self.trigger_input_definitions("workflow_dispatch");
        let unknown = undeclared_input_names(definitions, provided.keys());
        if !unknown.is_empty() {
            anyhow::bail!(
                "workflow_dispatch received undeclared input(s): {}",
                unknown.join(", ")
            );
        }

        let mut typed = HashMap::new();
        if let Some(definitions) = definitions {
            for (name, value) in provided {
                // A value is the text typed into the form. Every job variable
                // is expanded as the workflow's own text is, so one holding
                // `${{` would be read as an expression: `${{ secrets.DEPLOY_KEY }}`
                // in a field a `run:` echoes hands that step the secret, past
                // the scope the workflow gave it.
                if value.contains("${{") {
                    anyhow::bail!(
                        "workflow_dispatch input '{name}' holds `${{{{`, which this engine would \
                         read as an expression rather than as the input's text"
                    );
                }
                let definition = &definitions[name];
                let input_type = definition
                    .input_type
                    .as_ref()
                    .unwrap_or(&GiteaInputType::String);
                // A field left blank is one nobody filled in: it has the `default`
                // of the input, as on GitHub, and is empty without one.
                if value.is_empty() && *input_type == GiteaInputType::Number {
                    continue;
                }
                let value = input_type.parses_manual_value(value).ok_or_else(|| {
                    anyhow::anyhow!(
                        "workflow_dispatch input '{name}' must have type {}",
                        input_type.as_str()
                    )
                })?;
                typed.insert(name.clone(), value);
            }
        }
        let mut resolved = resolve_declared_inputs("workflow_dispatch", definitions, &typed, true)?;
        // GitHub: "Inputs declared as `number` for `workflow_dispatch` are
        // strings in this context" — the text as it was typed, and the empty one
        // when nobody typed any. The 0 its documentation gives a `number` is that
        // of `workflow_call`.
        let mut numbers = BTreeSet::new();
        for (name, value) in &mut resolved {
            if let GiteaInputValue::Number(number) = value {
                let default = definitions.and_then(|inputs| inputs[name].default.as_ref());
                let default = default.map(|_| number.to_string());
                let typed = provided.get(name).filter(|text| !text.is_empty());
                let typed = typed.cloned().or(default);
                *value = GiteaInputValue::String(typed.unwrap_or_default());
                numbers.insert(name.clone());
            }
        }
        self.dispatched_numbers = numbers;
        self.install_inputs(resolved).map_err(anyhow::Error::msg)
    }

    /// Read the inputs of this workflow from the `with:` of `job_name`, a job of
    /// `caller`.
    ///
    /// An input the caller has no value for in this run is empty, as GitHub reads
    /// a property a context does not have, and that is a text: a `number` and a
    /// `boolean` cannot be given it. Those are answered with, each in words, and so
    /// is any other value of the run an input cannot be given. The call cannot be
    /// made then, and what stands in for them is only there for the rest of the
    /// file to be read.
    fn resolve_reusable_inputs(
        &mut self,
        job_name: &str,
        provided: &HashMap<String, GiteaInputValue>,
        caller: &GiteaWorkflow,
        root: &GiteaWorkflow,
        run: &RunValues<'_>,
    ) -> Result<UngivenInputs> {
        let definitions = self.trigger_input_definitions(WORKFLOW_CALL_TRIGGER);
        let unknown = undeclared_input_names(definitions, provided.keys());
        if !unknown.is_empty() {
            anyhow::bail!(
                "reusable workflow job '{job_name}' passes undeclared input(s): {}",
                unknown.join(", ")
            );
        }

        let declared = |name: &str| definitions?.get(name)?.input_type.as_ref();
        let mut ungiven = UngivenInputs::default();
        let mut given = HashMap::new();
        for (name, value) in provided {
            let declared = declared(name);
            let value = match resolve_reusable_input_expression(value, caller, root, declared, run)
            {
                Ok(HandedOn::Value(value)) => value,
                Ok(HandedOn::Unusable(reason)) => {
                    ungiven.reasons.push(format!("its input `{name}` {reason}"));
                    declared.map_or(GiteaInputValue::String(String::new()), |declared| {
                        declared.implicit_default(None)
                    })
                }
                Ok(HandedOn::Nothing(empty)) => match declared {
                    Some(typed @ (GiteaInputType::Number | GiteaInputType::Boolean)) => {
                        ungiven.not_dispatched = true;
                        ungiven.reasons.push(format!(
                            "its input `{name}` is a `{}`, and `{empty}` is empty in this run",
                            typed.as_str()
                        ));
                        typed.implicit_default(None)
                    }
                    _ => GiteaInputValue::String(String::new()),
                },
                Err(error) => anyhow::bail!("jobs.{job_name}.with.{name}: {error}"),
            };
            given.insert(name.clone(), value);
        }
        ungiven.reasons.sort();
        let resolved = resolve_declared_inputs(WORKFLOW_CALL_TRIGGER, definitions, &given, true)?;
        self.install_inputs(resolved).map_err(anyhow::Error::msg)?;
        Ok(ungiven)
    }

    fn install_inputs(
        &mut self,
        inputs: HashMap<String, GiteaInputValue>,
    ) -> std::result::Result<(), String> {
        // A job that calls a reusable workflow has no process to give them to:
        // its `with:` reads them typed, from `resolved_inputs`. An `env:` found
        // on one is its author's, and refused (`keys_a_call_cannot_carry`).
        let installed = inputs
            .iter()
            .map(|(name, value)| (input_environment_name(name), value.as_string()))
            .collect::<Vec<_>>();
        let jobs = self.jobs.iter_mut().filter(|(_, job)| job.uses.is_none());
        for (job_name, job) in jobs {
            for (name, value) in &installed {
                job.install_input(&self.budget, name, value)
                    .map_err(|reason| format!("jobs.{job_name}: {reason}"))?;
            }
        }
        self.resolved_inputs = inputs;
        Ok(())
    }

    /// Inline every `uses: ./<workflow_dir>/<file>` job from `sources`, the
    /// files of `workflow_dir` at the same commit.
    ///
    /// `workflow_dir` is the directory this commit's workflows were read from,
    /// and the only one a local call may name: the other directory is not
    /// loaded, so a call into it is refused by name rather than reported as a
    /// missing file.
    pub(crate) fn expand_local_reusable_workflows(
        &self,
        workflow_dir: &str,
        sources: &HashMap<String, String>,
        run: &RunValues<'_>,
    ) -> Result<Self> {
        let mut stack = Vec::new();
        let mut expanded = self.clone();
        (expanded.jobs, _) =
            expand_reusable_jobs(self, self, workflow_dir, sources, run, 0, &mut stack)?;
        // Every executable job now carries the working-directory default of
        // the workflow file that declared it. Leaving the caller's fallback on
        // the flattened workflow would make jobs from a nested workflow with
        // no default inherit the caller's directory.
        if let Some(run) = expanded
            .defaults
            .as_mut()
            .and_then(|defaults| defaults.run.as_mut())
        {
            run.working_directory = None;
        }
        Ok(expanded)
    }

    fn is_reusable(&self) -> bool {
        match &self.on {
            WorkflowTriggers::Simple(name) => name == WORKFLOW_CALL_TRIGGER,
            WorkflowTriggers::Array(names) => {
                names.iter().any(|name| name == WORKFLOW_CALL_TRIGGER)
            }
            WorkflowTriggers::Single(trigger) => trigger.workflow_call.is_some(),
        }
    }

    /// Its events that GitHub has and nothing emits here, as they are written.
    pub(crate) fn events_without_a_source(&self) -> Vec<String> {
        let mut events = self.on.declared();
        events.retain(|event| is_without_a_source(event));
        events
    }

    /// The events of a workflow file that has none but those without a source.
    ///
    /// Whatever else is in the file, right or wrong: GitHub would not run it for
    /// anything that happens here, so it is no mistake.
    pub(crate) fn never_started(yaml: &str) -> Option<Vec<String>> {
        let file: serde_json::Value =
            rg_core::yaml::from_str_spelled(yaml, with_names_spelled_one_way).ok()?;
        let on: WorkflowTriggers = serde_json::from_value(file.get("on")?.clone()).ok()?;
        let events = on.declared();
        let is_idle = !events.is_empty() && events.iter().all(|event| is_without_a_source(event));
        is_idle.then_some(events)
    }

    /// The `(trigger, filter)` pairs this workflow declares.
    ///
    /// The destructuring is exhaustive for the reason [`WorkflowTriggers::declared`]
    /// gives: a filter-carrying trigger added to [`WorkflowTriggerSingle`]
    /// without a line here would be validated by nobody.
    fn event_filters(&self) -> Vec<(&'static str, &EventFilter)> {
        let WorkflowTriggers::Single(trigger) = &self.on else {
            return Vec::new();
        };
        let WorkflowTriggerSingle {
            push,
            pull_request,
            // Nothing emits it, so its filters select nothing.
            pull_request_target: _,
            merge_group,
            release,
            schedule: _,
            workflow_dispatch: _,
            workflow_call: _,
            other: _,
        } = trigger.as_ref();

        [
            ("push", push.as_ref()),
            (PULL_REQUEST_TRIGGER, pull_request.as_ref()),
            (MERGE_GROUP_TRIGGER, merge_group.as_ref()),
            (RELEASE_TRIGGER, release.as_ref()),
        ]
        .into_iter()
        .filter_map(|(trigger_name, filter)| filter.map(|filter| (trigger_name, filter)))
        .collect()
    }

    /// Event-filter declarations that parsed but have no consumer.
    fn unsupported_event_filter_keys(&self) -> Vec<String> {
        let mut unsupported = self
            .event_filters()
            .into_iter()
            .flat_map(|(trigger_name, filter)| {
                let mut keys: Vec<String> = filter
                    .other
                    .keys()
                    .filter(|key| {
                        !(key.as_str() == "types"
                            && crate::trigger_rules::trigger_accepts_types_key(trigger_name))
                    })
                    .map(|key| format!("{trigger_name}.{key}"))
                    .collect();
                // GitHub's `on: release` only accepts `types:`; ref/path
                // filters are not valid keys under `release:`.
                if trigger_name == RELEASE_TRIGGER {
                    for (key, present) in [
                        ("branches", filter.branches.is_some()),
                        ("branches-ignore", filter.branches_ignore.is_some()),
                        ("tags", filter.tags.is_some()),
                        ("tags-ignore", filter.tags_ignore.is_some()),
                        ("paths", filter.paths.is_some()),
                        ("paths-ignore", filter.paths_ignore.is_some()),
                    ] {
                        if present {
                            keys.push(format!("{trigger_name}.{key}"));
                        }
                    }
                }
                keys
            })
            .collect::<Vec<_>>();
        unsupported.sort();
        unsupported
    }

    /// Invalid `types:` declarations on triggers that accept `types:`.
    fn invalid_event_types(&self) -> Vec<String> {
        let mut issues = self
            .event_filters()
            .into_iter()
            .filter_map(|(trigger_name, filter)| {
                crate::trigger_rules::validate_trigger_types(trigger_name, filter).err()
            })
            .collect::<Vec<_>>();
        issues.sort();
        issues
    }

    /// Filter patterns whose spelling this engine cannot honour as written.
    ///
    /// `!` is the one filter metacharacter with a *list*-level meaning: it
    /// excludes what an earlier pattern of the same list selected, so two
    /// shapes of it cannot mean anything, and GitHub's own documentation
    /// refuses both. A list of nothing but negations has nothing to subtract
    /// from — `branches: ['!main']` selects no branch and the workflow runs
    /// nowhere — and a negation inside a `-ignore` list is a second negative on
    /// a key that is already an exclusion. The third shape is local to this
    /// matcher: a pattern ending in a lone `\` escapes nothing and can match
    /// no ref or path at all.
    ///
    /// The fourth shape is not about `!` at all: `+` and `[…]` are
    /// metacharacters of the dialect this file's documentation points at, and
    /// [`glob_segments`] implements neither — see
    /// [`unimplemented_metacharacters`]. Refusing them by name costs the
    /// patterns that use one as an ordinary character today, which is why the
    /// message names `\+` / `\[` as the spelling that keeps working.
    ///
    /// The fifth is size: a pattern longer than [`MAX_FILTER_PATTERN_BYTES`]
    /// is refused before it reaches the matcher, whose cost grows with it. So is a
    /// list of more than [`MAX_FILTER_PATTERNS`].
    ///
    /// Naming them here is the answer [`Self::unsupported_event_filter_keys`]
    /// already gives an unknown key. The alternative is what this tree did
    /// before: the pattern parsed, matched nothing anybody meant, and the
    /// author's only evidence was a job running on the wrong pushes — or on
    /// none (card_8dc2adb75578).
    fn unhonourable_filter_patterns(&self) -> Vec<String> {
        let mut defects = Vec::new();
        for (trigger_name, filter) in self.event_filters() {
            // The third element names the exclusion key to point the author at,
            // and its absence marks the exclusion lists themselves.
            for (key, patterns, ignore_alternative) in [
                (
                    "branches",
                    filter.branches.as_ref(),
                    Some("branches-ignore"),
                ),
                ("tags", filter.tags.as_ref(), Some("tags-ignore")),
                ("paths", filter.paths.as_ref(), Some("paths-ignore")),
                ("branches-ignore", filter.branches_ignore.as_ref(), None),
                ("tags-ignore", filter.tags_ignore.as_ref(), None),
                ("paths-ignore", filter.paths_ignore.as_ref(), None),
            ] {
                let Some(patterns) = patterns else { continue };
                if patterns.len() > MAX_FILTER_PATTERNS {
                    defects.push(format!(
                        "{trigger_name}.{key}: {} patterns are more than the \
                         {MAX_FILTER_PATTERNS} a filter may have",
                        patterns.len()
                    ));
                    continue;
                }
                for pattern in patterns {
                    if pattern.len() > MAX_FILTER_PATTERN_BYTES {
                        defects.push(format!(
                            "{trigger_name}.{key}: a pattern of {} bytes is longer than the \
                             {MAX_FILTER_PATTERN_BYTES} a filter pattern may be",
                            pattern.len()
                        ));
                        // The rest of the checks would quote the pattern back in
                        // full; the length is the whole answer.
                        continue;
                    }
                    if ignore_alternative.is_none() && negated_pattern(pattern).is_some() {
                        defects.push(format!(
                            "{trigger_name}.{key}: `{pattern}` negates a pattern inside an \
                             exclusion list, which has nothing to exclude it from"
                        ));
                    }
                    let body = negated_pattern(pattern).unwrap_or(pattern);
                    if let Err(reason) = crate::filter_pattern::validate_pattern(body) {
                        defects.push(format!("{trigger_name}.{key}: {reason}"));
                    }
                }
                if let Some(ignore_alternative) = ignore_alternative {
                    if !patterns.is_empty()
                        && patterns
                            .iter()
                            .all(|pattern| negated_pattern(pattern).is_some())
                    {
                        defects.push(format!(
                            "{trigger_name}.{key}: every pattern is negated, so nothing is ever \
                             selected for `!` to exclude and the workflow would run nowhere. Add \
                             one pattern without `!`, or use `{trigger_name}.{ignore_alternative}`"
                        ));
                    }
                }
            }
        }
        defects.sort();
        defects
    }

    /// Reject a workflow whose `on:` clause names no event, or cannot be honoured.
    ///
    /// `on: pusj` parses, and nothing would ever run it: the author's only evidence
    /// would be that nothing happened (card_c8f24edaee89). So the declaration is
    /// refused where the file is read. That is the same answer this module already
    /// gives to a step it cannot run (see [`validate_supported_actions`]) and to a
    /// workflow that does not parse. An event that GitHub has and nothing emits here
    /// is no mistake, and is only told of ([`Self::events_without_a_source`]).
    ///
    /// The supported set is [`rg_core::ci::PIPELINE_EVENTS`] — the events
    /// producers actually create pipelines under — plus `workflow_call`, which
    /// is not an event at all but the declaration that a file is reusable. That
    /// makes this check self-maintaining in the other direction too: a producer
    /// inventing an event name of its own is already caught by
    /// `every_event_a_pipeline_is_created_under_is_one_a_workflow_can_declare`.
    ///
    /// [`validate_supported_actions`]: GiteaWorkflow::validate_supported_actions
    pub fn validate_supported_triggers(&self) -> Result<()> {
        self.validate_trigger_input_schemas()?;
        self.validate_schedule()?;
        let unsupported_filters = self.unsupported_event_filter_keys();
        if !unsupported_filters.is_empty() {
            anyhow::bail!(
                "unsupported event filter key(s): {}. Supported event filters: {}",
                unsupported_filters.join(", "),
                SUPPORTED_EVENT_FILTERS.join(", ")
            );
        }
        let invalid_types = self.invalid_event_types();
        if !invalid_types.is_empty() {
            anyhow::bail!(
                "unsupported event filter types: {}",
                invalid_types.join("; ")
            );
        }
        let unhonourable_patterns = self.unhonourable_filter_patterns();
        if !unhonourable_patterns.is_empty() {
            anyhow::bail!(
                "event filter pattern(s) this engine cannot honour: {}",
                unhonourable_patterns.join("; ")
            );
        }

        let declared = self.on.declared();
        if declared.is_empty() {
            anyhow::bail!(
                "its `on:` clause declares no trigger at all, so nothing can ever run it. \
                 Declare one of: {}",
                supported_trigger_list()
            );
        }
        let unrunnable = declared
            .iter()
            .filter(|name| !is_runnable_trigger(name) && !is_without_a_source(name))
            .cloned()
            .collect::<Vec<_>>();
        if unrunnable.is_empty() {
            return Ok(());
        }
        anyhow::bail!(
            "unknown trigger(s): {}. A workflow declaring one would never run. Supported: {}",
            unrunnable.join(", "),
            supported_trigger_list()
        )
    }

    /// Refuse an `on: schedule` that cannot fire as written.
    ///
    /// The bare spellings — `on: schedule`, `on: [push, schedule]` — name the
    /// event and carry no `- cron:` entry, so nothing could ever say when to
    /// run them. The mapped one is judged entry by entry by [`schedule_entries`].
    fn validate_schedule(&self) -> Result<()> {
        let bare = match &self.on {
            WorkflowTriggers::Simple(name) => name == SCHEDULE_TRIGGER,
            WorkflowTriggers::Array(names) => names.iter().any(|name| name == SCHEDULE_TRIGGER),
            WorkflowTriggers::Single(trigger) => {
                if let Some(value) = &trigger.schedule {
                    schedule_entries(value)
                        .map_err(|reason| anyhow::anyhow!("invalid `on: schedule`: {reason}"))?;
                }
                false
            }
        };
        if bare {
            anyhow::bail!(
                "`schedule` needs its `- cron:` entries, which the bare event name cannot carry; \
                 write it as a mapping: `on:` / `  schedule:` / `    - cron: '0 3 * * *'`"
            );
        }
        Ok(())
    }

    /// The entries of `on: schedule` this workflow declares, as written. Empty for a
    /// workflow without `on: schedule`, and for one whose declaration
    /// [`Self::validate_supported_triggers`] refuses.
    pub fn schedules(&self) -> Vec<rg_core::ci::ScheduleEntry> {
        match &self.on {
            WorkflowTriggers::Single(trigger) => trigger
                .schedule
                .as_ref()
                .and_then(|value| schedule_entries(value).ok())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Whether one tick of `cron` runs this workflow.
    ///
    /// The schedule event is the one [`Self::matches_event`] cannot answer on
    /// its own: a tick belongs to one entry, and the event name says nothing
    /// about which. A workflow is selected by an entry it declares, spelled
    /// exactly as it declares it — two files that both say `0 3 * * *` each get
    /// their own tick, and their own run.
    pub fn matches_schedule(&self, cron: &str) -> bool {
        self.schedules().iter().any(|entry| entry.cron == cron)
    }

    /// Reject workflows that would otherwise appear successful after silently
    /// dropping an action step. Plombir Git's native `.plombir-git-ci.yml` format
    /// is the supported escape hatch for commands that do not have an Actions
    /// runtime.
    pub fn validate_supported_actions(&self) -> Result<()> {
        let mut unsupported = self
            .jobs
            .iter()
            .flat_map(|(job_name, job)| {
                job.steps.iter().filter_map(move |step| {
                    step.uses
                        .as_deref()
                        .filter(|uses| {
                            !SUPPORTED_ACTIONS
                                .iter()
                                .any(|action| uses.starts_with(action))
                        })
                        .map(|uses| format!("{job_name}: {uses}"))
                })
            })
            .collect::<Vec<_>>();
        if let Some(shell) = self
            .defaults
            .as_ref()
            .and_then(|defaults| defaults.run.as_ref())
            .and_then(|run| run.shell.as_deref())
        {
            if let Err(reason) = rg_process::ci_steps::Shell::parse(Some(shell)) {
                unsupported.push(format!("defaults.run.shell: {reason}"));
            }
        }
        if let Some(declared) = &self.permissions {
            if let Err(reason) = crate::permissions::Permissions::parse(declared, "permissions") {
                unsupported.push(reason);
            }
        }
        for (job_name, job) in &self.jobs {
            if let Some(declared) = &job.permissions {
                if let Err(reason) = crate::permissions::Permissions::parse(declared, "permissions")
                {
                    unsupported.push(format!("{job_name}: {reason}"));
                }
            }
        }
        unsupported.extend(self.jobs.iter().filter_map(|(job_name, job)| {
            job.uses
                .as_ref()
                .map(|uses| format!("{job_name}: reusable workflow {uses}"))
        }));
        unsupported.extend(
            self.jobs
                .iter()
                .filter(|(_, job)| job.uses.is_none() && !job.with.is_empty())
                .map(|(job_name, _)| format!("{job_name}: with without a reusable workflow uses")),
        );
        unsupported.extend(self.jobs.iter().flat_map(|(job_name, job)| {
            // A job that lists `needs:` is decided once they have finished,
            // so its condition may read what they left; whether it names one
            // of them is `unresolvable_runtime_references`' question.
            let job_condition = job
                .condition
                .as_deref()
                .filter(|condition| {
                    // A root of a called workflow needs nothing in the file
                    // its condition is written in, whatever its call waits for.
                    let has_needs =
                        !job.needs_of_caller && job.needs.iter().flatten().next().is_some();
                    validate_condition_of_job(condition, has_needs).is_err()
                })
                .map(|condition| {
                    let why = if job.needs_of_caller {
                        " (it has no `needs:` of its own; how the jobs its caller needs ended is \
                         for the `if:` of the job that calls the workflow)"
                    } else {
                        ""
                    };
                    format!("{job_name}: unsupported job condition {condition}{why}")
                });
            let step_conditions = job.steps.iter().filter_map(move |step| {
                step.condition
                    .as_deref()
                    .and_then(|condition| unsupported_step_condition(step, condition))
                    .map(|reason| format!("{job_name}: {reason}"))
            });
            job_condition.into_iter().chain(step_conditions)
        }));
        unsupported.extend(self.jobs.iter().flat_map(|(job_name, job)| {
            let default_shell = job
                .defaults
                .as_ref()
                .and_then(|defaults| defaults.run.as_ref())
                .and_then(|run| run.shell.as_deref())
                .and_then(|shell| rg_process::ci_steps::Shell::parse(Some(shell)).err())
                .map(|reason| format!("{job_name}: defaults.run.shell: {reason}"));
            let mut ids = std::collections::HashSet::new();
            let duplicate_ids = job
                .steps
                .iter()
                .filter_map(|step| step.id.as_deref())
                .filter(|id| !ids.insert(id.to_ascii_lowercase()))
                .map(|id| format!("{job_name}: step id `{id}` is used twice"))
                .collect::<Vec<_>>();
            let step_features = job.steps.iter().enumerate().flat_map(move |(index, step)| {
                let prefix = format!("{job_name}: step {}", index + 1);
                let run_only = |key: &str| {
                    step.run
                        .is_none()
                        .then(|| format!("{prefix} {key} without run"))
                };
                [
                    step.shell
                        .as_ref()
                        .and_then(|_| run_only("shell"))
                        .or_else(|| {
                            step.shell.as_deref().and_then(|shell| {
                                rg_process::ci_steps::Shell::parse(Some(shell))
                                    .err()
                                    .map(|reason| format!("{prefix} shell: {reason}"))
                            })
                        }),
                    step.id
                        .as_deref()
                        .filter(|id| !valid_step_id(id))
                        .map(|id| {
                            format!(
                            "{prefix} id `{id}` must start with a letter or `_` and contain only \
                             letters, digits, `-` and `_`"
                        )
                        }),
                    step.continue_on_error
                        .as_ref()
                        .and_then(|_| {
                            (step.run.is_none() && step.action.is_none())
                                .then(|| format!("{prefix} continue-on-error without run"))
                        })
                        .or_else(|| {
                            step_continue_on_error(step)
                                .err()
                                .map(|reason| format!("{prefix} {reason}"))
                        }),
                    step.timeout_minutes
                        .as_ref()
                        .and_then(|_| run_only("timeout-minutes"))
                        .or_else(|| {
                            step_timeout_minutes(step)
                                .err()
                                .map(|reason| format!("{prefix} {reason}"))
                        }),
                    (step.working_directory.is_some() && step.run.is_none())
                        .then(|| format!("{prefix} working-directory without run")),
                ]
                .into_iter()
                .flatten()
            });
            default_shell
                .into_iter()
                .chain(duplicate_ids)
                .chain(step_features)
        }));
        // `container.options` is raw `docker run` flags. Passing them through
        // would hand a committed workflow the ability to undo the sandbox the
        // runner builds around every containerised job — `--cap-drop=ALL`,
        // `--security-opt=no-new-privileges`, the pids/memory/cpu limits, and
        // the deliberate absence of `--privileged` and the Docker socket. There
        // is no honest partial support here, so the key is refused by name
        // rather than parsed and dropped (card_e949057aaa0d).
        //
        // `container.env` is not in this list: it is honoured, as the job's
        // variables, which is what the runner turns into the container's
        // environment.
        unsupported.extend(self.jobs.iter().filter_map(|(job_name, job)| {
            job.container
                .as_ref()
                .and_then(|container| container.options.as_ref())
                .map(|_| format!("{job_name}: container.options"))
        }));

        // An action Plombir Git implements natively still has to be honest about
        // *which* of its inputs it implements. `actions/checkout` was skipped
        // whole — `has_checkout = true; continue` — so every `with:` key on it
        // was accepted and ignored, and a job asking for `ref:` or `submodules:`
        // ran green against a tree that had neither. Same for `actions/cache`,
        // where only `path` and `key` are read.
        unsupported.extend(self.jobs.iter().flat_map(|(job_name, job)| {
            let cache_count = job
                .steps
                .iter()
                .filter(|step| step.uses.as_deref().is_some_and(is_cache))
                .count();
            let too_many_caches = (cache_count > rg_process::kept_files::MAX_CACHE_ACTIONS_PER_JOB)
                .then(|| {
                    format!(
                        "{job_name}: at most {} cache actions are allowed per job, got {cache_count}",
                        rg_process::kept_files::MAX_CACHE_ACTIONS_PER_JOB
                    )
                });
            too_many_caches.into_iter().chain(
                job.steps.iter().enumerate().flat_map(move |(index, step)| {
                    unsupported_action_inputs(job_name, index, step)
                        .into_iter()
                        .chain(validate_artifact_action_inputs(job_name, index, step))
                        .chain(validate_cache_action_inputs(job_name, index, step, job.strategy.is_some()))
                }),
            )
        }));
        unsupported.extend(unsupported_service_declarations(self));
        unsupported.extend(uses_of_a_reserved_mark(self));
        unsupported.extend(expressions_without_a_value(self));
        unsupported.extend(unsupported_run_expression_sites(self));
        unsupported.extend(unsupported_job_field_expression_sites(self));
        unsupported.extend(unresolvable_runtime_references(self));
        unsupported.extend(unsupported_call_conditions(self));
        unsupported.extend(unsupported_expressions_of_a_turn(self));

        if unsupported.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(
                "unsupported workflow feature(s): {}. Convert them to run: commands or use .plombir-git-ci.yml",
                unsupported.join(", ")
            )
        }
    }

    /// Reject a `needs:` that names a job this workflow does not declare, and a
    /// `needs:` graph that closes on itself.
    ///
    /// [`Self::compute_job_stages`] gives a job the stage
    /// `max(stage of its needs) + 1` and hands whatever it could not resolve to
    /// `job_stage.entry(name).or_insert(0)`. That fallback reads both mistakes
    /// as the same thing — *no dependency at all*. `needs: [buidl]` under a job
    /// spelled `build` did not fail the workflow, it removed the constraint: the
    /// job landed in stage 0 and ran alongside the one it was written to wait
    /// for, so a `deploy` whose `needs: [test]` carried a typo deployed while
    /// the tests were still running. A cycle came out the same way, one stage
    /// holding jobs that each declared they were waiting on the other
    /// (card_85ba100789a8).
    ///
    /// Called after [`Self::expand_local_reusable_workflows`], so the names
    /// judged here are the prefixed, flattened ones the stage pass will see —
    /// `expand_reusable_jobs` rewrites `needs:` entries it recognises and passes
    /// the rest through untouched, which is what makes a typo indistinguishable
    /// from a valid name by the time stages are assigned.
    pub fn validate_job_dependencies(&self) -> Result<()> {
        let mut missing = self
            .jobs
            .iter()
            .flat_map(|(job_name, job)| {
                job.needs
                    .iter()
                    .flatten()
                    .filter(|dependency| !self.jobs.contains_key(*dependency))
                    .map(move |dependency| format!("{job_name}: needs '{dependency}'"))
            })
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            let mut declared = self.jobs.keys().cloned().collect::<Vec<_>>();
            declared.sort();
            missing.sort();
            anyhow::bail!(
                "needs: names job(s) this workflow does not declare: {}. Declared jobs: {}",
                missing.join(", "),
                declared.join(", ")
            )
        }
        let unresolvable = self.jobs_no_stage_pass_can_place();
        if !unresolvable.is_empty() {
            anyhow::bail!(
                "needs: forms a dependency cycle involving job(s): {}. Each one waits, directly or \
                 through another job, on itself, so none of them can ever start",
                unresolvable.join(", ")
            )
        }
        Ok(())
    }

    /// The jobs the stage fixpoint can never place, in name order.
    ///
    /// Deliberately the same fixpoint [`Self::compute_job_stages`] runs: place
    /// every job all of whose dependencies are already placed, until a pass
    /// places nothing. With each `needs:` target known to exist, the leftovers
    /// are exactly the jobs sitting in a `needs:` cycle or downstream of one —
    /// the set the stage pass would otherwise sweep into stage 0.
    fn jobs_no_stage_pass_can_place(&self) -> Vec<String> {
        let mut remaining = self.jobs.keys().map(String::as_str).collect::<Vec<_>>();
        remaining.sort_unstable();
        let mut placed: std::collections::HashSet<&str> = std::collections::HashSet::new();
        loop {
            let mut progressed = false;
            let mut next = Vec::new();
            for name in std::mem::take(&mut remaining) {
                let placeable = self.jobs[name]
                    .needs
                    .iter()
                    .flatten()
                    .all(|dependency| placed.contains(dependency.as_str()));
                if placeable {
                    placed.insert(name);
                    progressed = true;
                } else {
                    next.push(name);
                }
            }
            remaining = next;
            if !progressed || remaining.is_empty() {
                break;
            }
        }
        remaining.into_iter().map(str::to_owned).collect()
    }

    /// Whether the file names `event` at all, whatever filters it puts on it.
    pub(crate) fn names(&self, event: &str) -> bool {
        // The merge queue's alias, as below.
        let is_named = |name: &String| {
            name == event || (event == MERGE_GROUP_TRIGGER && name == PULL_REQUEST_TRIGGER)
        };
        self.on.declared().iter().any(is_named)
    }

    /// Check if this workflow should be triggered for the given event and ref.
    ///
    /// `base_branch` is the branch the event targets: the PR's base for
    /// `pull_request` / `merge_group`, and the repository's default branch as
    /// the fallback for a caller that has no better answer. It is deliberately
    /// *not* the head ref — a `branches:` filter under `on: pull_request` is
    /// matched against the target of the PR, which is why `ref_name` is unused
    /// on that arm.
    pub fn matches_event(
        &self,
        event: &str,
        ref_name: &str,
        base_branch: &str,
        changed: &ChangedPaths<'_>,
    ) -> bool {
        self.matches_event_action(event, None, ref_name, base_branch, changed)
    }

    /// Check if this workflow should be triggered for the given event, activity
    /// type (`action`, e.g. `opened` / `synchronize` / `reopened`), and ref.
    /// The `github.event.action` value this workflow observes for `event` and
    /// `action`: the first declared entry in `on.<event>.types` that matched,
    /// or [`rg_process::event_context::primary_action`] when `types:` is
    /// omitted (so bare `on: release` sees `"published"`).
    pub fn matched_event_action(&self, event: &str, action: Option<&str>) -> Option<String> {
        let filter = match &self.on {
            WorkflowTriggers::Single(trigger) => {
                if event == PULL_REQUEST_TRIGGER {
                    trigger.pull_request.as_ref()
                } else if event == RELEASE_TRIGGER {
                    trigger.release.as_ref()
                } else {
                    None
                }
            }
            WorkflowTriggers::Simple(_) | WorkflowTriggers::Array(_) => None,
        };
        crate::trigger_rules::matched_event_action(event, filter, action)
    }

    pub fn matches_event_action(
        &self,
        event: &str,
        action: Option<&str>,
        ref_name: &str,
        base_branch: &str,
        changed: &ChangedPaths<'_>,
    ) -> bool {
        // The merge queue's alias, in the two shapes that carry no filters. It
        // lived only in the mapped arm below, so a one-line `on: pull_request`
        // — or the same name inside `on: [push, pull_request]` — matched
        // nothing for `merge_group` and the queue merged with no checks of the
        // speculative commit at all, while the very same declaration written as
        // `on:\n  pull_request:` did run them (card_69d4f18b0b23).
        let declares = |name: &str| {
            (name == event && crate::trigger_rules::action_matches_filter(event, None, action))
                || (event == MERGE_GROUP_TRIGGER && name == PULL_REQUEST_TRIGGER)
        };
        match &self.on {
            WorkflowTriggers::Simple(name) => declares(name),
            WorkflowTriggers::Array(names) => names.iter().any(|name| declares(name)),
            WorkflowTriggers::Single(trigger) => {
                // `pull_request_target` has no producer.
                // `workflow_call` marks a reusable file that is expanded into
                // its caller rather than triggered on its own. `schedule` does
                // have a producer, but a tick belongs to one `- cron:` entry
                // and only `matches_schedule` is told which.
                let WorkflowTriggerSingle {
                    push,
                    pull_request,
                    pull_request_target: _,
                    merge_group,
                    release,
                    schedule: _,
                    workflow_dispatch,
                    workflow_call: _,
                    other: _,
                } = trigger.as_ref();
                // For PR-shaped events, GitHub/Gitea `branches` filters apply to
                // the PR's base (target) branch, not the head ref.
                let base_branch_matches = |filter: Option<&EventFilter>| {
                    filter.is_some_and(|filter| {
                        let base_ref = format!("refs/heads/{base_branch}");
                        ref_matches_filter(&base_ref, filter) && paths_match_filter(filter, changed)
                    })
                };
                match event {
                    "push" => {
                        if let Some(filter) = push {
                            ref_matches_filter(ref_name, filter)
                                // GitHub/Gitea do not evaluate path filters for
                                // tag pushes: once the tag half selects the ref,
                                // `paths` / `paths-ignore` are satisfied without
                                // asking for a diff. Branch pushes still take the
                                // ordinary path-filter path below
                                // (card_105181820c3b).
                                && (ref_name.starts_with("refs/tags/")
                                    || paths_match_filter(filter, changed))
                        } else {
                            false
                        }
                    }
                    PULL_REQUEST_TRIGGER => {
                        base_branch_matches(pull_request.as_ref())
                            && crate::trigger_rules::action_matches_filter(
                                PULL_REQUEST_TRIGGER,
                                pull_request.as_ref(),
                                action,
                            )
                    }
                    // Two spellings, one event. The queue merges the PR
                    // speculatively, so the workflows the PR declares are the
                    // ones it has to run — that alias stays. But `merge_group`
                    // also has to be declarable by its own name, which is what
                    // GitHub's documentation tells an author to write and what
                    // used to match nothing at all (card_69d4f18b0b23).
                    MERGE_GROUP_TRIGGER => {
                        base_branch_matches(merge_group.as_ref().or(pull_request.as_ref()))
                    }
                    RELEASE_TRIGGER => {
                        release.is_some()
                            && crate::trigger_rules::action_matches_filter(
                                RELEASE_TRIGGER,
                                release.as_ref(),
                                action,
                            )
                    }
                    // A manual run carries no ref filter of its own — GitHub's
                    // `workflow_dispatch` takes `inputs`, not `branches` — so
                    // declaring the trigger *is* the match.
                    rg_core::ci::WORKFLOW_DISPATCH_EVENT => workflow_dispatch.is_some(),
                    // Selected through `matches_schedule`, never by name alone.
                    SCHEDULE_TRIGGER => false,
                    _ => false,
                }
            }
        }
    }

    /// Convert this workflow into a Plombir Git `CiConfig`.
    ///
    /// The conversion:
    /// - Groups jobs by their dependency order (needs) into stages
    /// - Extracts `run` commands from steps into `script`
    /// - Maps `runs-on` labels to `tags`
    /// - Translates `container.image` to `image`
    ///
    /// `Err` for a `cancel-in-progress` that is still an expression
    /// ([`Self::resolve_cancel_in_progress`]): whether others are canceled is not guessed.
    pub(crate) fn ci_config(&self, ctx: &WorkflowContext) -> std::result::Result<CiConfig, String> {
        let (job_stage, max_stage) = self.compute_job_stages();

        // Generate stage names
        let stages: Vec<String> = (0..=max_stage).map(|i| format!("stage-{}", i)).collect();

        // If any job in this workflow downloads artifacts, every job that
        // uploads artifacts requires runner protocol 11 so its archive carries
        // the common-directory PAX header (H4).
        let workflow_has_download = self.jobs.values().any(|job| {
            job.steps
                .iter()
                .any(|step| step.uses.as_deref().is_some_and(is_download))
        });

        // Convert each job
        let mut job_configs: IndexMap<String, JobConfig> = IndexMap::new();
        for (name, job) in &self.jobs {
            // The caller refuses the workflow for it.
            if self.budget.check().is_err() {
                break;
            }
            self.budget.enter(format!("jobs.{name}"));
            let env = JobEnv::of_checked(self, job);
            let JobTranslation {
                script,
                variables: job_vars,
                cache,
                artifacts,
                artifact_upload,
                variant_actions,
                decided_actions,
                steps,
            } = self.build_job_script(job, &env, ctx, workflow_has_download);
            // What the job's steps read of the jobs it needs, and what it
            // leaves for the jobs that need it.
            let reads_env = |value: &str| {
                workflow_expressions(value)
                    .iter()
                    .any(|key| context_member(key, "env").is_some())
            };
            let mut job_context = rg_process::ci_steps::JobContext {
                needs: needs_aliases(name, job),
                needed_calls: aliased_calls(name, &job.needed_calls),
                outputs: job
                    .outputs
                    .iter()
                    .map(|(output, value)| {
                        let read = if reads_env(value) {
                            env.substitute_in_text(value)
                        } else {
                            env.substitute(value, None, false)
                        };
                        (output.clone(), read)
                    })
                    .collect(),
                env_outputs: job
                    .outputs
                    .iter()
                    .filter(|(_, value)| reads_env(value))
                    .map(|(output, value)| (output.clone(), value.clone()))
                    .collect(),
                services: job
                    .services
                    .iter()
                    .map(|(key, service)| {
                        let substitute = |value: &str| env.substitute(value, None, false);
                        rg_process::ci_services::ServiceSpec {
                            key: key.clone(),
                            image: substitute(&service.image),
                            env: service
                                .env
                                .iter()
                                .map(|(name, value)| (name.clone(), substitute(value)))
                                .collect(),
                            // Checked by `unsupported_service_declarations`
                            // before any workflow is converted.
                            ports: service
                                .ports
                                .iter()
                                .filter_map(|port| {
                                    rg_process::ci_services::parse_port(&port.text()).ok()
                                })
                                .collect(),
                            credentials: service.credentials.as_ref().map(|credentials| {
                                rg_process::ci_services::ServiceCredentials {
                                    username: substitute(&credentials.username),
                                    password: substitute(&credentials.password),
                                }
                            }),
                            health: service
                                .options
                                .as_deref()
                                .and_then(|options| {
                                    rg_process::ci_services::parse_health_options(options).ok()
                                })
                                .unwrap_or_default(),
                        }
                    })
                    .collect(),
                secrets: Some(env.secrets.clone()),
                // Refused by `validate_supported_actions` before any workflow
                // is converted, so the fallback is never the answer to a
                // declaration that could not be read.
                token_scopes: Some(
                    job.token_permissions
                        .clone()
                        .or_else(|| {
                            effective_permissions(
                                job.permissions.as_ref(),
                                self.permissions.as_ref(),
                            )
                            .ok()
                        })
                        .unwrap_or_default()
                        .token_scopes(),
                ),
                // Written for each variant (`create_variant_jobs`).
                actions: Vec::new(),
                settled_actions: None,
                event: ctx.event_payload.clone(),
                event_action: None,
            };
            // Both forms are filled in for each variant (`fill_outputs`).
            if let Some(url) = job.environment_url() {
                job_context.set_environment_url(env.substitute_in_text(url), url.clone());
            }
            let (image, image_template) = split_action_template(
                job.container
                    .as_ref()
                    .map(|container| container.image.clone()),
            );
            let (environment, environment_template) = split_action_template(
                job.environment
                    .as_ref()
                    .map(GiteaEnvironment::name)
                    .map(str::to_owned),
            );
            // An empty one is none, as on GitHub. An empty image is left for the
            // job to fail for (`resolve_action_job_fields`).
            let environment = environment.filter(|environment| !environment.is_empty());
            let (tags, tag_templates) = split_action_template_list(runs_on_tags(&job.runs_on));
            let (artifacts, artifact_name_template, artifact_path_templates) = match artifacts {
                Some(artifacts) => {
                    let (artifacts, name, paths) = split_artifacts(artifacts);
                    (Some(artifacts), name, paths)
                }
                None => (None, None, None),
            };
            let (cache, cache_path_templates) = match cache {
                Some(cache) => {
                    let (cache, paths) = split_cache(cache);
                    (Some(cache), paths)
                }
                None => (None, None),
            };
            // Refused by `validate_supported_actions` before a workflow is
            // translated, so an unreadable value cannot reach this point.
            let (continue_on_error, continue_on_error_template) =
                job_continue_on_error(job).unwrap_or_default();
            let action_templates = ActionJobTemplates {
                image: image_template,
                tags: tag_templates,
                environment: environment_template,
                artifact_name: artifact_name_template,
                artifact_paths: artifact_path_templates,
                cache_paths: cache_path_templates,
                display_name: job.name.as_ref().map(|name| {
                    compile_action_template(name)
                        .unwrap_or_else(|| ActionTemplate::literal(name.clone()))
                }),
                allow_failure: continue_on_error_template,
                artifact_upload,
                empty_vars: job.empty_vars.clone(),
                variant_actions,
                decided_actions,
                deployment: job
                    .environment
                    .as_ref()
                    .and_then(GiteaEnvironment::deployment)
                    .map(str::to_owned),
            };
            let action_templates = (!action_templates.is_empty()).then_some(action_templates);

            let s = job_stage.get(name).copied().unwrap_or(0);
            let stage_name = format!("stage-{}", s);

            job_configs.insert(
                name.clone(),
                JobConfig {
                    stage: Some(stage_name),
                    script,
                    image,
                    only: None, // filtering is done at trigger time
                    variables: if job_vars.is_empty() {
                        None
                    } else {
                        Some(job_vars)
                    },
                    when: None,
                    condition: job.condition.clone(),
                    environment,
                    allow_failure: Some(continue_on_error),
                    // Saturating on both hops on purpose: an absurd
                    // `timeout-minutes` has to arrive at the validator as an
                    // absurd number of seconds and be refused by name. A
                    // wrapping `as i64` would have turned it negative, i.e.
                    // into a value the validator used to wave through.
                    timeout_seconds: job.timeout_minutes.map(|minutes| {
                        i64::try_from(minutes.saturating_mul(60)).unwrap_or(i64::MAX)
                    }),
                    tags,
                    matrix: None,
                    cache,
                    artifacts,
                    action_templates,
                    steps: Some(steps),
                    job_context: Some(job_context),
                    calls: job
                        .calls
                        .iter()
                        .map(|call| crate::config::CallGate {
                            job: call.job.clone(),
                            condition: call.condition.clone(),
                            needs: aliased_needs(&call.job, &call.needs, &call.needed_calls),
                            needed_calls: aliased_calls(&call.job, &call.needed_calls),
                            refused: call.refused.clone(),
                        })
                        .collect(),
                    needs_of_caller: job.needs_of_caller,
                    // Known where the files of one event are put together.
                    after_other_workflows: false,
                    input_variables: job
                        .input_variables
                        .iter()
                        .map(|name| env.variable_of_input(job, name))
                        .collect(),
                    actions_matrix: job
                        .strategy
                        .as_ref()
                        .and_then(|strategy| strategy.matrix.clone())
                        .map(|mut matrix| {
                            for text in matrix.texts_mut() {
                                let parts = env.value_parts(text, true);
                                if let Ok(value) = env.known_parts(parts, Known::Run(ctx), 0) {
                                    *text = value;
                                }
                            }
                            for expression in matrix.expressions_mut() {
                                expression.settle(
                                    &actions_condition_context(ctx, &HashMap::new()),
                                    &self.budget,
                                );
                            }
                            matrix
                        }),
                    matrix_strategy: job
                        .strategy
                        .as_ref()
                        .filter(|strategy| strategy.matrix.is_some())
                        .map(GiteaStrategy::matrix_strategy),
                    concurrency: job.concurrency.as_ref().map(GiteaConcurrency::of_job),
                    // Known where the files of one event are put together.
                    workflow_file: None,
                    refused: None,
                    not_started: None,
                },
            );
        }

        let concurrency = match &self.concurrency {
            Some(declared) => {
                let cancel_in_progress = declared.cancels()?;
                Some(ConcurrencyConfig {
                    group: declared.group.clone(),
                    cancel_in_progress: cancel_in_progress
                        .unwrap_or(crate::config::DEFAULT_CANCEL_IN_PROGRESS),
                })
            }
            None => None,
        };
        Ok(CiConfig {
            stages: Some(stages),
            concurrency,
            jobs: job_configs,
            actions_workflow: true,
            run_name: None,
            workflows: Vec::new(),
        })
    }

    /// [`Self::ci_config`] of a workflow whose every value is known.
    #[cfg(test)]
    pub(crate) fn to_ci_config(&self, ctx: &WorkflowContext) -> CiConfig {
        self.ci_config(ctx).expect("a workflow with its values")
    }

    /// Assign each job to a stage index via a simple BFS topological pass:
    /// a job's stage is `max(stage of its `needs`) + 1`, or 0 when it has no
    /// dependencies. Jobs caught in a dependency cycle fall back to stage 0.
    /// Returns the per-job stage map and the highest stage index used.
    fn compute_job_stages(&self) -> (HashMap<String, usize>, usize) {
        // Build dependency graph to determine stage ordering
        let mut job_deps: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut job_order: Vec<&str> = Vec::new();

        for (name, job) in &self.jobs {
            job_order.push(name.as_str());
            if let Some(ref needs) = job.needs {
                job_deps.insert(name.as_str(), needs.iter().map(|s| s.as_str()).collect());
            } else {
                job_deps.insert(name.as_str(), vec![]);
            }
        }

        let mut job_stage: HashMap<String, usize> = HashMap::new();
        let mut max_stage = 0usize;

        // Iterate until all jobs have a stage assigned
        let mut remaining = job_order.clone();
        let mut changed = true;
        while changed && !remaining.is_empty() {
            changed = false;
            let mut next_remaining: Vec<&str> = Vec::new();
            for &name in &remaining {
                let deps = job_deps.get(name).map(|v| v.as_slice()).unwrap_or(&[]);
                if deps.is_empty() || deps.iter().all(|d| job_stage.contains_key(*d)) {
                    let s = if deps.is_empty() {
                        0
                    } else {
                        deps.iter()
                            .map(|d| job_stage.get(*d).copied().unwrap_or(0))
                            .max()
                            .unwrap_or(0)
                            + 1
                    };
                    job_stage.insert(name.to_string(), s);
                    max_stage = max_stage.max(s);
                    changed = true;
                } else {
                    next_remaining.push(name);
                }
            }
            remaining = next_remaining;
        }

        // Assign any remaining jobs to stage 0 (circular deps or self-references)
        for name in remaining {
            job_stage.entry(name.to_string()).or_insert(0);
        }

        (job_stage, max_stage)
    }

    /// The shell of a step that names none: the job's `defaults.run.shell`,
    /// else the workflow's.
    fn default_shell(&self, job: &GiteaJob) -> Option<String> {
        [&job.defaults, &self.defaults]
            .into_iter()
            .find_map(|defaults| defaults.as_ref()?.run.as_ref()?.shell.clone())
    }

    /// Build the shell `script`, resolved job variables, and the optional cache
    /// and artifact configs for a single job: expands workflow/job env, then
    /// translates each step (`uses: checkout` → implicit, `uses: cache` →
    /// `CacheConfig`, `uses: upload-artifact` → `ArtifactsConfig`, other
    /// `uses:` → hard failure, `run:` → exported env + command).
    fn build_job_script(
        &self,
        job: &GiteaJob,
        env: &JobEnv<'_>,
        ctx: &WorkflowContext,
        workflow_has_download: bool,
    ) -> JobTranslation {
        // GitHub's default bash invocation is fail-fast; preserving this
        // prevents a later successful step from masking an earlier failure.
        let mut script: Vec<String> = vec!["set -e".into()];
        let mut job_vars: HashMap<String, String> = HashMap::new();
        let mut cache = None;
        let mut artifacts = None;
        let mut artifact_upload = None;
        let mut variant_actions = Vec::<VariantAction>::new();
        let mut decided_actions = Vec::<DecidedAction>::new();
        let mut steps = Vec::new();
        let default_shell = self.default_shell(job);

        for (name, value) in &env.values {
            job_vars.insert(
                env.variable_of_input(job, name),
                references(&env.value_parts(value, false), &env.secrets),
            );
        }

        if let Some(uses) = &job.uses {
            script.push(format!(
                "echo \"Plombir Git does not support reusable workflow '{}'; use explicit jobs or .plombir-git-ci.yml\" >&2; exit 78",
                uses
            ));
        }

        // A secret the workflow's or the job's `env:` names is in a variable
        // every step gets, so every step may read it by name too.
        let mut job_level_secrets = BTreeSet::new();
        for value in self.env.values().chain(job.env.values()).chain(
            job.container
                .iter()
                .flat_map(|container| container.env.values()),
        ) {
            secrets_named(value, &mut job_level_secrets);
        }
        // Every step has a list of its own. Where there is no room for one,
        // `Budget::check` refuses the workflow.
        let secrets_of_a_step = || {
            let taken = self.budget.text(crate::budget::names(&job_level_secrets));
            taken.map_or_else(|_| BTreeSet::new(), |()| job_level_secrets.clone())
        };

        // Whether this job needs runner protocol 11 (`BuiltIn::Upload` / `BuiltIn::Download`)
        // instead of the legacy single post-job `pipeline_jobs.artifacts` / `BuiltIn::Artifact`.
        let upload_count = job
            .steps
            .iter()
            .filter(|step| step.uses.as_deref().is_some_and(is_upload))
            .count();
        let has_download = job
            .steps
            .iter()
            .any(|step| step.uses.as_deref().is_some_and(is_download));
        let upload_id_is_read = |id: &str| {
            let needle = format!("steps.{id}.outputs.artifact-id");
            let matches_text = |text: &str| {
                text.to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase())
            };
            job.outputs.values().any(|v| matches_text(v))
                || job.environment_url().is_some_and(|v| matches_text(v))
                || job.steps.iter().any(|s| {
                    s.run.as_deref().is_some_and(matches_text)
                        || s.condition.as_deref().is_some_and(matches_text)
                        || s.env.values().any(|v| matches_text(v))
                        || s.working_directory.as_deref().is_some_and(matches_text)
                        || s.with.values().any(|v| matches_text(v))
                })
        };
        let upload_name_is_runtime = |idx: usize, step: &GiteaStep| {
            let Some(raw) = step.with.get("name") else {
                return false;
            };
            let earlier_has_step = job.steps[..idx]
                .iter()
                .any(|s| s.run.is_some() || s.action.is_some());
            let waits = |text: &str| {
                workflow_expressions(text)
                    .iter()
                    .any(|key| rg_process::ci_steps::RuntimeKey::parse(key).is_some())
            };
            let is_open = |expression: &String| {
                rg_process::ci_steps::RuntimeKey::parse(expression).is_some()
                    || context_member(expression, "env").is_some_and(|name| {
                        earlier_has_step || env.values.get(name).is_some_and(|value| waits(value))
                    })
            };
            workflow_expressions(raw).into_iter().any(|expr| {
                match context_member(&expr, "env").and_then(|name| step.env.get(name)) {
                    Some(value) => waits(value) || workflow_expressions(value).iter().any(is_open),
                    None => is_open(&expr),
                }
            })
        };
        // H3 / M3: an upload that still has executable steps after it (including
        // expanded JS actions) must run in place so later edits, deletions or
        // failures cannot change what it captures. A simple trailing upload
        // stays on protocol 10.
        let has_step_after_upload = job
            .steps
            .iter()
            .rposition(|step| step.uses.as_deref().is_some_and(is_upload))
            .is_some_and(|idx| {
                job.steps[idx + 1..].iter().any(|later| {
                    later.run.is_some()
                        || later.action.is_some()
                        || later
                            .uses
                            .as_deref()
                            .is_some_and(|u| !u.starts_with("actions/checkout"))
                })
            });
        let upload_needs_protocol_11 = |(idx, step): (usize, &GiteaStep)| {
            let if_no_files = step
                .with
                .get("if-no-files-found")
                .and_then(|v| parse_if_no_files_found(v).ok())
                .unwrap_or_default();
            let retention = step
                .with
                .get("retention-days")
                .and_then(|v| parse_retention_days(v).ok().flatten());
            let overwrite = step
                .with
                .get("overwrite")
                .and_then(|v| parse_bool_action_input("overwrite", v).ok())
                .unwrap_or(false);
            // Round 3 H3: explicit `include-hidden-files: false` OR `true`
            // requires protocol 11 so an older runner never silently disobeys
            // the explicit input. When omitted, a simple trailing upload may
            // still go to protocol-10 runners (with a log notice).
            let explicit_include_hidden = step.with.contains_key("include-hidden-files");
            let runs_after_fail = step
                .condition
                .as_deref()
                .is_some_and(crate::condition::runs_after_failure);
            let reads_artifact_id = step.id.as_deref().is_some_and(&upload_id_is_read);
            let non_legacy_name = step.with.get("name").is_some_and(|raw| {
                let text = env.in_text(raw, &step.env);
                !text.contains("${{")
                    && rg_process::kept_files::check_actions_artifact_name(&text).is_ok()
                    && !rg_process::kept_files::is_legacy_artifact_name(&text)
            });
            let runtime_name = upload_name_is_runtime(idx, step);
            if_no_files != rg_process::ci_steps::IfNoFilesFound::Warn
                || retention.is_some()
                || overwrite
                || explicit_include_hidden
                || runs_after_fail
                || reads_artifact_id
                || non_legacy_name
                || runtime_name
        };
        let use_protocol_11_artifacts = has_download
            || (workflow_has_download && upload_count > 0)
            || upload_count > 1
            || has_step_after_upload
            || job
                .steps
                .iter()
                .enumerate()
                .filter(|(_, step)| step.uses.as_deref().is_some_and(is_upload))
                .any(upload_needs_protocol_11);

        // Whether this job needs runner protocol 12 (`BuiltIn::CacheRestore` /
        // `BuiltIn::CacheSave`) instead of the legacy single `pipeline_jobs.cache`
        // / `BuiltIn::Cache` that pre-12 runners still execute.
        let cache_count = job
            .steps
            .iter()
            .filter(|step| step.uses.as_deref().is_some_and(is_cache))
            .count();
        let cache_output_is_read = |id: &str, output: &str| {
            let needle = format!("steps.{id}.outputs.{output}").to_ascii_lowercase();
            let matches_text = |text: &str| {
                text.to_ascii_lowercase().contains(&needle)
                    || (text.contains('[')
                        && (rg_process::ci_condition::names(text)
                            .iter()
                            .any(|name| name.eq_ignore_ascii_case(&needle))
                            || workflow_expressions(text)
                                .iter()
                                .flat_map(|expr| rg_process::ci_condition::names(expr))
                                .any(|name| name.eq_ignore_ascii_case(&needle))))
            };
            job.outputs.values().any(|v| matches_text(v))
                || job.steps.iter().any(|s| {
                    s.run.as_deref().is_some_and(matches_text)
                        || s.condition.as_deref().is_some_and(matches_text)
                        || s.env.values().any(|v| matches_text(v))
                        || s.working_directory.as_deref().is_some_and(matches_text)
                        || s.with.values().any(|v| matches_text(v))
                })
        };
        let cache_needs_protocol_12 = |step: &GiteaStep| {
            let uses = step.uses.as_deref().unwrap_or_default();
            if is_cache_restore(uses) || is_cache_save(uses) {
                return true;
            }
            let has_restore_keys = step
                .with
                .get("restore-keys")
                .is_some_and(|v| !v.trim().is_empty());
            let fail_on_miss = step
                .with
                .get("fail-on-cache-miss")
                .and_then(|v| parse_bool_action_input("fail-on-cache-miss", v).ok())
                .unwrap_or(false);
            let lookup_only = step
                .with
                .get("lookup-only")
                .and_then(|v| parse_bool_action_input("lookup-only", v).ok())
                .unwrap_or(false);
            let uses_runner_eval = ["key", "restore-keys", "path"].iter().any(|field| {
                step.with
                    .get(*field)
                    .is_some_and(|v| text_needs_runner_cache_eval(v))
            });
            let reads_new_outputs = step.id.as_deref().is_some_and(|id| {
                cache_output_is_read(id, "cache-matched-key")
                    || cache_output_is_read(id, "cache-primary-key")
            });
            has_restore_keys || fail_on_miss || lookup_only || uses_runner_eval || reads_new_outputs
        };
        let use_protocol_12_caches = cache_count > 1
            || job
                .steps
                .iter()
                .filter(|step| step.uses.as_deref().is_some_and(is_cache))
                .any(cache_needs_protocol_12);

        // Process steps
        let mut has_checkout = false;
        let default_working_directory = job
            .defaults
            .as_ref()
            .and_then(|defaults| defaults.run.as_ref())
            .and_then(|run| run.working_directory.as_deref())
            .or_else(|| {
                self.defaults
                    .as_ref()
                    .and_then(|defaults| defaults.run.as_ref())
                    .and_then(|run| run.working_directory.as_deref())
            });
        for step in &job.steps {
            // A step's label reads `env.*` as text here; its other expressions
            // are rendered per matrix variant when the graph is written
            // (`create_variant_jobs`).
            let step_label = |label: String| env.in_text(&label, &step.env);
            // Resolve a step's env against the enclosing scopes first, then
            // expose the resolved values to every expression surface in this
            // step. Entries in one `env:` map do not depend on HashMap order or
            // see their siblings while they are being resolved.
            let resolved_step_env = step
                .env
                .iter()
                .map(|(name, value)| (name.clone(), env.substitute(value, None, false)))
                .collect::<HashMap<_, _>>();
            // The flat `script` rendering — what the job page shows, and what
            // a pre-steps runner is told it cannot run — reads every condition
            // as if the steps before it succeeded. The steps themselves carry
            // their `if:` to the runner, which reads it between steps.
            // One that asks for the matrix is another in each variant.
            let prediction = step.condition.as_deref().map_or(Ok(true), |condition| {
                if step.uses.is_none() && reads_the_matrix(condition) {
                    return Ok(true);
                }
                let variables = names_in_condition(condition)
                    .into_iter()
                    .filter_map(|name| {
                        let variable = context_member(&name, "env")?.to_owned();
                        let text = format!("${{{{ {name} }}}}");
                        // What only the runner has is what it will be read
                        // with there; `actions/*` asking for it is refused.
                        let value = env
                            .known_text(&text, Some(&step.env), Known::Run(ctx))
                            .unwrap_or_else(|_| env.substitute(&text, Some(&step.env), true));
                        Some((variable, value))
                    })
                    .collect();
                let context = actions_condition_context(ctx, &variables);
                crate::condition::evaluate_step_condition(
                    condition,
                    &context,
                    crate::condition::StepStatus::default(),
                )
            });
            // An indeterminate action stays in the runtime plan even when we
            // cannot give an older runner a precomputed answer.
            let statically_runs = matches!(prediction, Ok(true));
            // A built-in action that the runner decides, or fills in, or each
            // variant.
            let is_p11_artifact = step.uses.as_deref().is_some_and(|uses| {
                is_download(uses) || (use_protocol_11_artifacts && is_upload(uses))
            });
            let is_p12_cache = step.uses.as_deref().is_some_and(|uses| {
                is_cache_restore(uses)
                    || is_cache_save(uses)
                    || (use_protocol_12_caches && is_cache_combined(uses))
            });
            let runner_condition = step.uses.is_some()
                && (prediction.is_err()
                    || env.waits_for_the_steps(step, &steps)
                    || step.condition.as_deref().is_some_and(|expr| {
                        rg_process::ci_condition::calls_hash_files(expr)
                            || rg_process::ci_condition::reads_runner_os(expr)
                    }));
            // Keep the legacy pre-step projection of simple caches, including
            // the last enabled one in each matrix row. The runner executes the list.
            let project_cache = is_p12_cache && !runner_condition && !cache_needs_protocol_12(step);
            let waits = is_p11_artifact || (is_p12_cache && !project_cache) || runner_condition;
            let at_run_time =
                waits || project_cache || env.reads_what_a_step_may_write(step, &steps);
            let place = ActionPlace {
                after: steps.len(),
                id: step.id.clone(),
                uses: step.uses.clone().unwrap_or_default(),
                continue_on_error: step.absorbed_error,
            };
            let of_a_variant = step
                .condition
                .as_deref()
                .or_else(|| at_run_time.then_some("success()"))
                .filter(|_| step.uses.is_some())
                .filter(|condition| {
                    at_run_time
                        || reads_the_matrix(condition)
                        || !env
                            .unknown_in_condition(condition, Some(&step.env))
                            .is_empty()
                })
                .map(|condition| VariantAction {
                    condition: condition.to_owned(),
                    env: names_in_condition(condition)
                        .into_iter()
                        .filter_map(|name| {
                            let variable = context_member(&name, "env")?.to_owned();
                            let text = format!("${{{{ {name} }}}}");
                            Some((variable, env.substitute(&text, Some(&step.env), false)))
                        })
                        .collect(),
                    place: place.clone(),
                    at_run_time: at_run_time.then(|| env.at_run_time(step, !waits)),
                    ..Default::default()
                });
            if of_a_variant.is_none() && step.uses.is_some() {
                decided_actions.push(DecidedAction {
                    cache: is_cache(&place.uses),
                    place,
                    taken: statically_runs,
                    note: None,
                });
                if !statically_runs {
                    continue;
                }
            }
            // Handle `uses: actions/checkout@vX` — implicit in Plombir Git, skip
            if let Some(ref uses) = step.uses {
                if uses.starts_with("actions/checkout") {
                    has_checkout = true;
                    if let Some(action) = of_a_variant {
                        variant_actions.push(action);
                    }
                    continue;
                }
                if is_cache(uses) {
                    if let (Some(path), Some(key)) = (step.with.get("path"), step.with.get("key")) {
                        if use_protocol_12_caches {
                            if let Some(mut action) = of_a_variant {
                                if project_cache {
                                    let (cache, paths) = split_cache(CacheConfig {
                                        key: env.substitute(key, Some(&step.env), false),
                                        paths: action_field_lines(path, env, &step.env),
                                    });
                                    action.cache = Some(cache);
                                    action.cache_paths = paths;
                                }
                                let spec = env.cache_action_spec(step, uses);
                                variant_actions.push(VariantAction {
                                    cache_action: Some(spec),
                                    ..action
                                });
                            }
                        } else {
                            // The key reaches both runners' `cache_spec`, which
                            // expands it against the job's variables; the paths
                            // reach no shell, so they are rendered per matrix
                            // variant (`ActionJobTemplates::cache_paths`).
                            let paths = action_field_lines(path, env, &step.env);
                            let taken = CacheConfig {
                                key: env.substitute(key, Some(&step.env), false),
                                paths,
                            };
                            if let Some(action) = of_a_variant {
                                let (taken, cache_paths) = split_cache(taken);
                                variant_actions.push(VariantAction {
                                    cache: Some(taken),
                                    cache_paths,
                                    ..action
                                });
                            } else {
                                // The job's last cache is the one it has.
                                variant_actions.retain(|action| action.cache.is_none());
                                cache = Some(taken);
                            }
                        }
                    } else {
                        script.push(format!(
                            "echo \"{uses} requires both 'path' and 'key'\" >&2; exit 78"
                        ));
                    }
                    continue;
                }
                if is_upload(uses) {
                    if let Some(path) = step.with.get("path") {
                        let paths = artifact_path_lines(path, env, &step.env);
                        let name = step.with.get("name").map_or_else(
                            || DEFAULT_ARTIFACT_NAME.to_owned(),
                            |name| env.in_text(name, &step.env),
                        );
                        let published = ArtifactsConfig {
                            name: Some(name),
                            paths,
                        };
                        let upload_opts = UploadActionOptions {
                            if_no_files_found: step
                                .with
                                .get("if-no-files-found")
                                .and_then(|v| parse_if_no_files_found(v).ok())
                                .unwrap_or_default(),
                            retention_days: step
                                .with
                                .get("retention-days")
                                .and_then(|v| parse_retention_days(v).ok().flatten()),
                            overwrite: step
                                .with
                                .get("overwrite")
                                .and_then(|v| parse_bool_action_input("overwrite", v).ok())
                                .unwrap_or(false),
                            include_hidden_files: step
                                .with
                                .get("include-hidden-files")
                                .and_then(|v| {
                                    parse_bool_action_input("include-hidden-files", v).ok()
                                })
                                .unwrap_or(false),
                        };
                        if use_protocol_11_artifacts {
                            if let Some(action) = of_a_variant {
                                let (published, artifact_name, artifact_paths) =
                                    split_artifacts(published);
                                variant_actions.push(VariantAction {
                                    artifacts: Some(published),
                                    artifact_name,
                                    artifact_paths,
                                    upload: Some(upload_opts),
                                    ..action
                                });
                            }
                        } else if let Some(action) = of_a_variant {
                            let (published, artifact_name, artifact_paths) =
                                split_artifacts(published);
                            artifact_upload = Some(upload_opts);
                            variant_actions.push(VariantAction {
                                artifacts: Some(published),
                                artifact_name,
                                artifact_paths,
                                ..action
                            });
                        } else {
                            artifact_upload = Some(upload_opts);
                            artifacts = Some(published);
                        }
                    } else {
                        script.push(
                            "echo \"actions/upload-artifact requires 'path'\" >&2; exit 78".into(),
                        );
                    }
                    continue;
                }
                if is_download(uses) {
                    if let Some(action) = of_a_variant {
                        let download = env.download_action_spec(step);
                        variant_actions.push(VariantAction {
                            download: Some(download),
                            ..action
                        });
                    }
                    continue;
                }
                // Direct callers should still fail visibly even if they
                // skipped `validate_supported_actions`.
                script.push(format!(
                    "echo \"Plombir Git does not support action '{}'; use run: or .plombir-git-ci.yml\" >&2; exit 78",
                    uses
                ));
                continue;
            }

            // A step of a JavaScript action: its file, run with Node by the
            // runner. The flat script cannot run one, and says so.
            if let Some(action) = step.action.as_ref().filter(|action| action.runs_node()) {
                let name = step_label(step.name.clone().unwrap_or_default());
                if statically_runs {
                    script.push(format!(
                        "echo \"Step '{}' runs a JavaScript action, which only a runner that \
                         runs steps one by one can run\" >&2; exit 78",
                        name.replace(['"', '\\', '$', '`'], "")
                    ));
                }
                steps.push(rg_process::ci_steps::StepSpec {
                    name,
                    id: step.id.clone(),
                    run: String::new(),
                    shell: None,
                    working_directory: None,
                    env: resolved_step_env.clone().into_iter().collect(),
                    continue_on_error: step_continue_on_error(step).unwrap_or(false),
                    timeout_minutes: step_timeout_minutes(step).unwrap_or(None),
                    condition: step.condition.clone(),
                    secrets: {
                        let mut secrets = secrets_of_a_step();
                        if let Some(granted) = &step.granted_secrets {
                            secrets.extend(granted.iter().cloned());
                        }
                        secrets
                    },
                    action: Some(action.clone()),
                    reads_env: env
                        .reads_env(step, None, None, None)
                        .filter(|_| !steps.is_empty()),
                });
                continue;
            }

            // Handle `run:` commands
            if let Some(ref run_cmd) = step.run {
                // Refused by `validate_supported_actions` when there is no
                // script the shell reads the values in.
                let shell = step.shell.clone().or_else(|| default_shell.clone());
                let parts = env.parts(run_cmd, Some(&step.env), true);
                let run = script_for(&parts, &step.env, &env.secrets, shell.as_deref())
                    .unwrap_or_else(|_| references(&parts, &env.secrets));
                let mut given = BTreeMap::new();
                if reads_variables(shell.as_deref()) {
                    let parts = env.parts_to_read_again(run_cmd, Some(&step.env), true);
                    given_variables(&parts, &step.env, &env.secrets, &mut given);
                }
                let mut resolved_step_env = resolved_step_env;
                for (name, read) in given {
                    resolved_step_env.insert(name, format!("${{{read}}}"));
                }
                let directory = step
                    .working_directory
                    .as_deref()
                    .or(default_working_directory);
                // Before the first step nobody wrote anything.
                let reads_env = env
                    .reads_env(step, Some(run_cmd), shell.as_deref(), directory)
                    .filter(|_| !steps.is_empty());
                let working_directory =
                    directory.map(|directory| env.substitute(directory, Some(&step.env), false));
                if statically_runs {
                    // The page shows a job once for all its variants, so what
                    // is written into the script per variant is named here.
                    let shown = if awaits_values(&run) {
                        references(&parts, &env.secrets)
                    } else {
                        run.clone()
                    };
                    script.push(step_command(
                        &shown,
                        &resolved_step_env,
                        working_directory.as_deref(),
                    ));
                }
                steps.push(rg_process::ci_steps::StepSpec {
                    name: step_label(step.name.clone().unwrap_or_else(|| {
                        // GitHub's own label for an unnamed step: the first
                        // line of what it runs.
                        unnamed_step(run_cmd)
                    })),
                    id: step.id.clone(),
                    run,
                    shell,
                    working_directory,
                    env: resolved_step_env.clone().into_iter().collect(),
                    continue_on_error: step_continue_on_error(step).unwrap_or(false),
                    timeout_minutes: step_timeout_minutes(step).unwrap_or(None),
                    condition: step.condition.clone(),
                    secrets: {
                        let mut secrets = secrets_of_a_step();
                        match &step.granted_secrets {
                            Some(granted) => secrets.extend(granted.iter().cloned()),
                            None => secrets_named_by_step(step, &mut secrets),
                        }
                        secrets
                    },
                    // A composite action's step that has the action's files
                    // beside it (`github.action_path`).
                    action: step.action.clone(),
                    reads_env,
                });
            }
        }

        // If no checkout step was found, add a comment
        if !has_checkout && !script.is_empty() {
            script.insert(
                0,
                "# [Plombir Git] Repository is already checked out at /workspace".to_string(),
            );
        }

        // Only shown: the steps are what runs. No name of the engine's own
        // stands in it.
        let shown = |line: String| crate::open_text(&line).replace(&beside_a_secret(""), "");

        JobTranslation {
            script: script.into_iter().map(shown).collect(),
            variables: job_vars,
            cache,
            artifacts,
            artifact_upload,
            variant_actions,
            // A cache without an `id:` counts too: it may be the job's.
            decided_actions: if job.steps.iter().any(|step| step.id.is_some()) {
                decided_actions
            } else {
                Vec::new()
            },
            steps,
        }
    }
}

impl GiteaWorkflow {
    /// Every secret `job` names, and so all the server gives it
    /// ([`rg_process::ci_steps::JobContext::secrets`]): what its steps may
    /// read, plus what its services, its container, its outputs and the steps
    /// the engine runs itself (`actions/cache`, `actions/upload-artifact`)
    /// name. A step written from an action counts only for what it was
    /// granted — its own text is the action's, not the workflow's.
    fn job_secrets(&self, job: &GiteaJob) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for step in &job.steps {
            match &step.granted_secrets {
                Some(granted) => names.extend(granted.iter().cloned()),
                None => secrets_named_by_step(step, &mut names),
            }
        }
        let mut texts: Vec<&str> = self.env.values().map(String::as_str).collect();
        texts.extend(job.env.values().map(String::as_str));
        texts.extend(job.outputs.values().map(String::as_str));
        if let Some(container) = &job.container {
            texts.push(&container.image);
            texts.extend(container.env.values().map(String::as_str));
        }
        for service in job.services.values() {
            texts.push(&service.image);
            texts.extend(service.env.values().map(String::as_str));
            if let Some(credentials) = &service.credentials {
                texts.push(&credentials.username);
                texts.push(&credentials.password);
            }
        }
        if let Some(environment) = &job.environment {
            texts.push(environment.name());
        }
        let tags = runs_on_tags(&job.runs_on).unwrap_or_default();
        texts.extend(tags.iter().map(String::as_str));
        for text in texts {
            secrets_named(text, &mut names);
        }
        names
    }
}

/// One Actions job, translated: the flat script the job page shows, the
/// variables every step inherits, the job-level cache and artifact, and the
/// steps a runner executes one by one.
struct JobTranslation {
    script: Vec<String>,
    variables: HashMap<String, String>,
    cache: Option<CacheConfig>,
    artifacts: Option<ArtifactsConfig>,
    artifact_upload: Option<UploadActionOptions>,
    /// The caches and the artifact only some of the job's variants take.
    variant_actions: Vec<VariantAction>,
    /// The rest of its built-in actions.
    decided_actions: Vec<DecidedAction>,
    steps: Vec<rg_process::ci_steps::StepSpec>,
}

/// What a job's token may do: its own `permissions:`, else its workflow's,
/// else GitHub's restricted default.
fn effective_permissions(
    job: Option<&serde_json::Value>,
    workflow: Option<&serde_json::Value>,
) -> std::result::Result<crate::permissions::Permissions, String> {
    match job.or(workflow) {
        Some(declared) => crate::permissions::Permissions::parse(declared, "permissions"),
        None => Ok(crate::permissions::Permissions::default()),
    }
}

fn pin_workflow_working_directory(job: &mut GiteaJob, defaults: &Option<GiteaDefaults>) {
    let Some(working_directory) = defaults
        .as_ref()
        .and_then(|defaults| defaults.run.as_ref())
        .and_then(|run| run.working_directory.as_ref())
    else {
        return;
    };
    let run = job
        .defaults
        .get_or_insert(GiteaDefaults { run: None })
        .run
        .get_or_insert(GiteaRunDefaults {
            working_directory: None,
            shell: None,
        });
    run.working_directory
        .get_or_insert_with(|| working_directory.clone());
}

/// Emit one Actions step as a single subshell, so nothing the step sets up for
/// itself can reach the step after it.
///
/// Actions gives every step its own shell process: a step's `env:`, its
/// working directory, and anything its own script exports or `cd`s into all
/// end with the step. Appending the pieces to one flat job script broke that
/// boundary in the direction nobody declares — the *next* step inherited an
/// `export` the workflow only asked for on the previous one, and it had no way
/// to say otherwise.
///
/// Values are quoted the same way the directory is: expected runtime
/// placeholders such as `${MATRIX_OS}` stay expandable, while a space or a
/// shell metacharacter inside a declared value stays part of the value instead
/// of splitting into a second word (`env: MSG: hello world` used to export
/// `MSG=hello`).
fn step_command(
    command: &str,
    env: &HashMap<String, String>,
    working_directory: Option<&str>,
) -> String {
    let mut prologue = String::new();
    // Sorted, so the same workflow always renders the same script text —
    // `HashMap` order would otherwise churn the stored script between runs.
    // What the step covers is read before it is covered.
    // A value of the variant has no reference that reads it here.
    let mut names = env
        .iter()
        .filter(|(name, value)| **value != format!("${{{name}}}"))
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    names.sort_by_key(|name| (!name.starts_with(GIVEN), *name));
    for name in names {
        prologue.push_str(&format!(
            "export {}={}\n",
            name,
            shell_double_quote(&env[name])
        ));
    }
    if let Some(directory) = working_directory {
        prologue.push_str(&format!("cd -- {}\n", shell_double_quote(directory)));
    }
    format!("(\n{}{}\n)", prologue, command)
}

fn shell_double_quote(value: &str) -> String {
    let chars = value.chars().collect::<Vec<_>>();
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '$' if index + 3 < chars.len() && chars[index + 1] == '{' => {
                let Some(relative_end) = chars[index + 2..].iter().position(|c| *c == '}') else {
                    quoted.push_str("\\$");
                    index += 1;
                    continue;
                };
                let end = index + 2 + relative_end;
                let name = &chars[index + 2..end];
                let valid_name = name
                    .first()
                    .is_some_and(|c| c.is_ascii_uppercase() || *c == '_')
                    && name
                        .iter()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_');
                if valid_name {
                    quoted.extend(&chars[index..=end]);
                    index = end + 1;
                } else {
                    quoted.push_str("\\$");
                    index += 1;
                }
            }
            '\\' => {
                quoted.push_str("\\\\");
                index += 1;
            }
            '"' => {
                quoted.push_str("\\\"");
                index += 1;
            }
            '`' => {
                quoted.push_str("\\`");
                index += 1;
            }
            '$' => {
                quoted.push_str("\\$");
                index += 1;
            }
            character => {
                quoted.push(character);
                index += 1;
            }
        }
    }
    quoted.push('"');
    quoted
}

/// Map a validated `runs-on` declaration to the runner tags persisted on the
/// job. Invalid or empty declarations cannot inhabit [`GiteaRunsOn`].
fn runs_on_tags(runs_on: &Option<GiteaRunsOn>) -> Option<Vec<String>> {
    runs_on.as_ref().map(GiteaRunsOn::tags)
}

/// The inputs a call cannot give in this run.
#[derive(Debug, Default)]
struct UngivenInputs {
    /// Each in words.
    reasons: Vec<String>,
    /// One of them is an input nobody typed, for nobody started the run by hand.
    not_dispatched: bool,
}

/// What a call takes off the [`Budget`] beside the file it reads: a file with no
/// jobs is read again for every call of it, too.
const CALL_COST: usize = 4096;

/// The jobs of `workflow` with those of every call in the place of the calling
/// job, in the order of the called file, and what each of its calls leaves.
fn expand_reusable_jobs(
    workflow: &GiteaWorkflow,
    root: &GiteaWorkflow,
    workflow_dir: &str,
    sources: &HashMap<String, String>,
    run: &RunValues<'_>,
    depth: usize,
    stack: &mut Vec<String>,
) -> Result<(IndexMap<String, GiteaJob>, NeededCalls)> {
    if depth > 4 {
        anyhow::bail!("reusable workflow nesting exceeds the maximum depth of 4");
    }
    let mut jobs = IndexMap::new();
    let mut expansion: HashMap<String, Vec<String>> = HashMap::new();
    let mut left_by_calls = NeededCalls::new();
    let budget = &workflow.budget;
    let file = stack.last().map(|file| format!("{file}: "));
    let file = file.unwrap_or_default();
    let at = |job: &str, reason: String| anyhow::anyhow!("{file}jobs.{job}: {reason}");

    for (name, original) in &workflow.jobs {
        let Some(uses) = original.uses.as_deref() else {
            budget.jobs(1).map_err(|reason| at(name, reason))?;
            let mut job = original.clone();
            for (key, value) in &workflow.env {
                if !job.env.contains_key(key) {
                    job.set_variable(budget, key, value)
                        .map_err(|reason| at(name, reason))?;
                }
            }
            pin_workflow_working_directory(&mut job, &workflow.defaults);
            job.token_permissions = Some(
                effective_permissions(job.permissions.as_ref(), workflow.permissions.as_ref())
                    .map_err(|error| anyhow::anyhow!("jobs.{name}.{error}"))?,
            );
            jobs.insert(name.clone(), job);
            expansion.insert(name.clone(), vec![name.clone()]);
            continue;
        };

        let target = uses
            .strip_prefix("./")
            .and_then(|path| path.strip_prefix(workflow_dir))
            .and_then(|path| path.strip_prefix('/'))
            .ok_or_else(|| anyhow::anyhow!("only repository-local reusable workflows under {workflow_dir}/, the directory this commit's workflows are read from, are supported: {uses}"))?;
        if target.is_empty() || target.contains('/') || target.contains("..") {
            anyhow::bail!("invalid local reusable workflow path: {uses}");
        }
        if stack.iter().any(|entry| entry == target) {
            anyhow::bail!(
                "reusable workflow cycle detected: {} -> {target}",
                stack.join(" -> ")
            );
        }
        if let Some(secrets) = &original.secrets {
            if secrets.as_str() != Some("inherit") {
                anyhow::bail!("reusable workflow '{name}' supports only `secrets: inherit`; named secret remapping is not supported");
            }
        }
        let refused = keys_a_call_cannot_carry(original);
        if !refused.is_empty() {
            // GitHub runs the call once per variant; the other keys it refuses
            // on a calling job as well.
            let not_supported = refused.contains(&"strategy").then(|| {
                format!(
                    "jobs.{name}.strategy: Plombir Git does not support a matrix on a job that \
                     calls a reusable workflow; write one calling job per variant"
                )
            });
            let not_supported =
                not_supported
                    .into_iter()
                    .chain(refused.contains(&"concurrency").then(|| {
                        format!(
                        "jobs.{name}.concurrency: Plombir Git does not support a group on a job \
                         that calls a reusable workflow; set it on the jobs of the called \
                         workflow, or on this whole workflow"
                    )
                    }));
            let misplaced = refused
                .iter()
                .filter(|key| !["strategy", "concurrency"].contains(*key))
                .map(|key| format!("jobs.{name}.{key}:"))
                .collect::<Vec<_>>();
            let misplaced = (!misplaced.is_empty()).then(|| {
                format!(
                    "{} a job that calls a reusable workflow has no steps or runner of its own \
                     to apply this to; set it on the called workflow's jobs",
                    misplaced.join(" ")
                )
            });
            anyhow::bail!(
                "{}",
                misplaced
                    .into_iter()
                    .chain(not_supported)
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        }
        let source = sources
            .get(target)
            .ok_or_else(|| anyhow::anyhow!("local reusable workflow not found: {uses}"))?;
        budget
            .text(CALL_COST + source.len())
            .map_err(|reason| at(name, reason))?;
        let mut called = GiteaWorkflow::parse(source).map_err(|error| {
            anyhow::anyhow!("failed to parse reusable workflow {target}: {error}")
        })?;
        called.budget = budget.clone();
        called.validate_supported_triggers().map_err(|error| {
            anyhow::anyhow!("unsupported trigger in reusable workflow {target}: {error:#}")
        })?;
        if !called.is_reusable() {
            anyhow::bail!("workflow {target} is not reusable; declare `on: workflow_call`");
        }
        let ungiven = called.resolve_reusable_inputs(name, &original.with, workflow, root, run)?;
        let refused = (!ungiven.reasons.is_empty()).then(|| {
            let advice = if ungiven.not_dispatched {
                format!(
                    " Leave it out of such a run with an `if:` on `{name}`, \
                     `github.event_name == 'workflow_dispatch'`, or declare the input a `string`."
                )
            } else {
                String::new()
            };
            format!(
                "`{name}` cannot call {target}: {}. GitHub refuses such a call too.{advice}\n",
                ungiven.reasons.join("; ")
            )
        });
        called
            .resolve_condition_inputs()
            .map_err(|error| anyhow::anyhow!("reusable workflow {target}: {error}"))?;
        // This boundary flattens one workflow into another, so every new
        // workflow-level field must make an explicit survive-or-refuse choice.
        // `on` is checked above, `jobs`, `env`, and working-directory defaults
        // are consumed by the recursion, and `concurrency` is refused below.
        // `run-name` names a run, and a called workflow is not one: GitHub
        // ignores it there, and so does this.
        let GiteaWorkflow {
            name: _,
            run_name: _,
            on: _,
            jobs: _,
            concurrency,
            env: _,
            defaults: _,
            permissions: _,
            resolved_inputs: _,
            dispatched_numbers: _,
            budget: _,
        } = &called;
        if concurrency.is_some() {
            anyhow::bail!(
                "reusable workflow '{target}' declares `concurrency`; declare `concurrency` in the calling workflow instead"
            );
        }
        stack.push(target.to_owned());
        let (called_jobs, inner_calls) =
            expand_reusable_jobs(&called, root, workflow_dir, sources, run, depth + 1, stack)?;
        stack.pop();
        let outputs = call_outputs(&called, &inner_calls)
            .map_err(|reason| at(name, format!("{target}: {reason}")))?;
        let outputs = calls_nested_in(NeededCalls::from([(String::new(), outputs)]), name);
        left_by_calls.extend(outputs.into_values().map(|outputs| (name.clone(), outputs)));

        let depended_on = called_jobs
            .values()
            .flat_map(|job| job.needs.clone().unwrap_or_default())
            .collect::<std::collections::HashSet<_>>();
        let leaves = called_jobs
            .keys()
            .filter(|job_name| !depended_on.contains(*job_name))
            .cloned()
            .collect::<Vec<_>>();
        let roots = called_jobs
            .iter()
            .filter(|(_, job)| job.needs.as_ref().is_none_or(Vec::is_empty))
            .map(|(job_name, _)| job_name.clone())
            .collect::<std::collections::HashSet<_>>();

        // The calling job's `name:` heads each job it brings, as GitHub shows
        // `<caller> / <job>`. Only as a literal: an expression in it would be
        // rendered in the called jobs, where `inputs.*` are the called
        // workflow's own and no longer the ones the caller read.
        if let Some(caller_name) = original.name.as_deref() {
            if caller_name.contains("${{") {
                anyhow::bail!(
                    "jobs.{name}.name: a job that calls a reusable workflow takes a literal name; \
                     put the expression in the name of the called workflow's jobs"
                );
            }
        }
        // A called workflow's jobs never get more than the job that calls it
        // declares, as on GitHub; its own `permissions:` can only narrow.
        let caller = match original
            .permissions
            .as_ref()
            .or(workflow.permissions.as_ref())
        {
            Some(declared) => Some(
                crate::permissions::Permissions::parse(declared, "permissions")
                    .map_err(|error| anyhow::anyhow!("jobs.{name}.{error}"))?,
            ),
            None => None,
        };
        // What the calling job says, and its own name, go into each of them.
        let of_the_caller = 4 * name.len()
            + original.name.as_deref().map_or(0, str::len)
            + original.condition.as_deref().map_or(0, str::len)
            + refused.as_deref().map_or(0, str::len)
            + 2 * crate::budget::names(original.needs.iter().flatten());
        for (child_name, mut child) in called_jobs {
            let needs = child.needs.iter().flatten();
            let needs = needs.chain(child.calls.iter().flat_map(|call| &call.needs));
            let prefixes = name.len() * (needs.count() + child.calls.len());
            let calls = child.calls.iter().flat_map(|call| &call.needed_calls);
            let calls = calls.chain(&child.needed_calls);
            let of_calls = calls
                .map(|(call, outputs)| {
                    let pieces = outputs.values();
                    let pieces = pieces
                        .map(|pieces| rg_process::ci_steps::CallText::all_of(pieces).len())
                        .sum::<usize>();
                    crate::budget::entry(call, name) + name.len() * pieces + size_of_call(outputs)
                })
                .sum::<usize>();
            budget
                .text(of_the_caller + prefixes + of_calls)
                .map_err(|reason| at(name, reason))?;
            if let Some(caller) = &caller {
                child.token_permissions = Some(
                    child
                        .token_permissions
                        .unwrap_or_default()
                        .intersect(caller),
                );
            }
            child.needs = child.needs.map(|needs| {
                needs
                    .into_iter()
                    .map(|dependency| format!("{name}/{dependency}"))
                    .collect()
            });
            child.needed_calls = calls_nested_in(child.needed_calls, name);
            if roots.contains(&child_name) {
                child.needs = original.needs.clone();
                child.needs_of_caller = original.needs.iter().flatten().next().is_some();
            }
            child.calls = std::iter::once(ReusableCall {
                job: name.clone(),
                condition: original.condition.clone(),
                needs: original.needs.clone().unwrap_or_default(),
                needed_calls: NeededCalls::new(),
                refused: refused.clone(),
            })
            .chain(child.calls.into_iter().map(|call| call.nested_in(name)))
            .collect();
            if let Some(caller_name) = &original.name {
                let shown = child.name.take().unwrap_or_else(|| child_name.clone());
                child.name = Some(format!("{caller_name} / {shown}"));
            }
            jobs.insert(format!("{name}/{child_name}"), child);
        }
        expansion.insert(
            name.clone(),
            leaves
                .into_iter()
                .map(|leaf| format!("{name}/{leaf}"))
                .collect(),
        );
    }

    // A `needs:` on a calling job waits for the last jobs its call brings.
    let rewrite = |needs: Vec<String>, calls: &mut NeededCalls| {
        let mut rewritten = Vec::new();
        for dependency in needs {
            if let Some(leaves) = expansion.get(&dependency) {
                budget.text(crate::budget::names(leaves))?;
                rewritten.extend(leaves.clone());
                if let Some(outputs) = left_by_calls.get(&dependency) {
                    budget.text(crate::budget::entry(&dependency, "") + size_of_call(outputs))?;
                    calls.insert(dependency, outputs.clone());
                }
            } else {
                rewritten.push(dependency);
            }
        }
        rewritten.sort();
        rewritten.dedup();
        Ok::<_, String>(rewritten)
    };
    for (name, job) in &mut jobs {
        if let Some(needs) = job.needs.take() {
            let mut calls = NeededCalls::new();
            let needs = rewrite(needs, &mut calls).map_err(|reason| at(name, reason))?;
            // A root of a called workflow waits for them, and reads none.
            if !job.needs_of_caller {
                job.needed_calls.extend(calls);
            }
            job.needs = Some(needs).filter(|needs| !needs.is_empty());
        }
        for call in &mut job.calls {
            let needs = std::mem::take(&mut call.needs);
            call.needs =
                rewrite(needs, &mut call.needed_calls).map_err(|reason| at(name, reason))?;
        }
    }
    Ok((jobs, left_by_calls))
}

/// What a call of `called` leaves, by the names its file gives its jobs; `calls`
/// are the calls that file makes itself. `Err` names an output that reads
/// anything but `jobs.<job>.outputs.<name>` and `jobs.<job>.result`.
fn call_outputs(
    called: &GiteaWorkflow,
    calls: &NeededCalls,
) -> std::result::Result<rg_process::ci_steps::CallOutputs, String> {
    use rg_process::ci_steps::CallText;
    let WorkflowTriggers::Single(trigger) = &called.on else {
        return Ok(Default::default());
    };
    let declared = trigger
        .workflow_call
        .as_ref()
        .and_then(|declaration| declaration.outputs.as_ref());
    let declared = declared_call_outputs(declared).map_err(|issues| issues.join(", "))?;
    let mut outputs = rg_process::ci_steps::CallOutputs::new();
    for (output, value) in declared {
        let at = format!("on.{WORKFLOW_CALL_TRIGGER}.outputs.{output}.value");
        let mut pieces = Vec::new();
        let mut rest = value.as_str();
        while let Some(open) = rest.find("${{") {
            let after = &rest[open + 3..];
            let Some(close) = end_of_expression(after) else {
                return Err(format!("{at}: `${{{{` has no `}}}}`"));
            };
            let expression = after[..close].trim();
            if open > 0 {
                pieces.push(CallText::Text(rest[..open].to_owned()));
            }
            rest = &after[close + 2..];
            // Spelled as `needs.*`, and of the same shape.
            let key = expression
                .strip_prefix("jobs.")
                .and_then(|key| rg_process::ci_steps::RuntimeKey::parse(&format!("needs.{key}")));
            let (job, name) = match key {
                Some(rg_process::ci_steps::RuntimeKey::NeedsOutput { job, name }) => {
                    (job, Some(name))
                }
                Some(rg_process::ci_steps::RuntimeKey::NeedsResult(job)) => (job, None),
                _ => {
                    return Err(format!(
                        "{at} expression `{expression}`: an output of a called workflow reads \
                         `jobs.<job>.outputs.<name>` or `jobs.<job>.result`, and nothing else"
                    ))
                }
            };
            let Some(job) = called.jobs.keys().find(|known| **known == job).or_else(|| {
                called
                    .jobs
                    .keys()
                    .find(|known| rg_process::ci_condition::same_name(known, &job))
            }) else {
                return Err(format!(
                    "{at} expression `{expression}`: this workflow has no job `{job}`"
                ));
            };
            match (name, calls.get(job)) {
                (None, _) => pieces.push(CallText::Result(job.clone())),
                (Some(name), None) => pieces.push(CallText::Output {
                    job: job.clone(),
                    name,
                }),
                // An output that call does not have is empty, as a job's is.
                (Some(name), Some(inner)) => {
                    let Some(inner) = named(inner, &name) else {
                        continue;
                    };
                    let copy = CallText::Call {
                        call: job.clone(),
                        pieces: inner.clone(),
                    };
                    let copy = rg_process::ci_steps::CallOutputs::from([(name, vec![copy])]);
                    called.budget.text(size_of_call(&copy))?;
                    pieces.extend(copy.into_values().flatten());
                }
            }
        }
        if !rest.is_empty() {
            pieces.push(CallText::Text(rest.to_owned()));
        }
        outputs.insert(output, pieces);
    }
    Ok(outputs)
}

/// A YAML/JSON scalar read as text — strings as written, numbers and booleans
/// formatted as GitHub formats them, null as empty. Mappings and lists fail.
struct ScalarString(String);

impl<'de> serde::Deserialize<'de> for ScalarString {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ScalarString;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string, number or boolean")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(ScalarString(value.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(
                self,
                value: String,
            ) -> std::result::Result<Self::Value, E> {
                Ok(ScalarString(value))
            }

            fn visit_bool<E: serde::de::Error>(
                self,
                value: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(ScalarString(value.to_string()))
            }

            fn visit_i64<E: serde::de::Error>(
                self,
                value: i64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(ScalarString(value.to_string()))
            }

            fn visit_u64<E: serde::de::Error>(
                self,
                value: u64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(ScalarString(value.to_string()))
            }

            fn visit_f64<E: serde::de::Error>(
                self,
                value: f64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(ScalarString(value.to_string()))
            }

            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(ScalarString(String::new()))
            }

            fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(ScalarString(String::new()))
            }

            fn visit_some<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> std::result::Result<Self::Value, D::Error> {
                ScalarString::deserialize(deserializer)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// A string-to-scalar mapping (`env:`, `with:`): numbers and booleans become
/// text as on GitHub, whether read directly from YAML or through `serde_json::Value`
/// (`action.yml` `runs.steps`).
pub(crate) fn deserialize_scalar_string_map<'de, D>(
    deserializer: D,
) -> std::result::Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = HashMap::<String, ScalarString>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|(key, ScalarString(value))| (key, value))
        .collect())
}

/// An `if:` with the names in it spelled one way: `github['sha']` and `GitHub.sha`
/// are `github.sha` to everything that looks for what a condition reads.
pub(crate) fn deserialize_condition<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let condition = Option::<ScalarString>::deserialize(deserializer)?;
    Ok(condition.map(|ScalarString(condition)| {
        crate::condition::with_contexts_in_lower_case(&crate::condition::dotted(&condition))
    }))
}

fn deserialize_optional_string_or_vec<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        String(String),
        Vec(Vec<String>),
    }
    Ok(match Option::<StringOrVec>::deserialize(deserializer)? {
        Some(StringOrVec::String(value)) => Some(vec![value]),
        Some(StringOrVec::Vec(values)) => Some(values),
        None => None,
    })
}

/// Read a trigger key that may carry no filters at all.
///
/// `on:\n  push:` is a *present* trigger with an empty body; the default
/// `Option<EventFilter>` deserializer turns that into `None`, which the matcher
/// cannot tell from "this workflow does not ask for push".
fn deserialize_present_filter<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<EventFilter>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(
        Option::<EventFilter>::deserialize(deserializer)?.unwrap_or_default(),
    ))
}

/// `on:\n  schedule:` with nothing under it is a declaration, not an absence:
/// read as `None` it would vanish from the trigger set instead of being refused
/// for carrying no `- cron:` entry.
fn deserialize_present_value<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

fn deserialize_present_trigger<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<GiteaTriggerDeclaration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(Some(GiteaTriggerDeclaration::default()));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// Check if a ref matches an event filter.
///
/// The filter has two halves and each one is scoped to a *kind* of ref:
/// `branches:` / `branches-ignore:` speak about `refs/heads/…` and nothing
/// else, `tags:` / `tags-ignore:` about `refs/tags/…`. Three consequences, and
/// they are the whole rule — GitHub states it as "if you define only `tags` /
/// `tags-ignore` or only `branches` / `branches-ignore`, the workflow won't run
/// for events affecting the undefined Git ref", and Gitea's `matchPushEvent`
/// (`modules/actions/workflows.go`) implements the same one:
/// - neither half declared → every push matches, branch or tag alike;
/// - one half declared → the workflow is about that kind of ref only, and a
///   push of the other kind does not select it at all;
/// - both halves declared → one of them matching is enough.
///
/// This used to be a flat chain of four `if let`s over a single name computed
/// as `strip_prefix("refs/heads/").unwrap_or(ref_name)`, so for a tag push the
/// *whole ref* was handed to the `branches:` patterns: `refs/tags/v1` matched
/// `branches: ['**']` while the `tags:` half — `None`, since the author never
/// wrote it — was asked nothing. The sign of that error is the bad half of this
/// class: a workflow its author restricted to branches ran on a tag, so a
/// deploy job hanging off `branches: ['**']` or `['*', '!wip/*']` shipped on an
/// event that was never invited into the file (card_13c2d6a55c3c). Narrow
/// patterns (`main`, `release/*`) do not match `refs/tags/…`, which is why the
/// defect slept until the first wide one.
///
/// The mirror image was there as well, and it was not one bug but two: a
/// `tags-ignore:`-only workflow ran on every branch push, and a workflow that
/// declared `branches:` *and* `tags:` ran on nothing at all — the two halves
/// were `&&`-ed, so a branch push failed the tag half and a tag push the branch
/// half.
fn ref_matches_filter(ref_name: &str, filter: &EventFilter) -> bool {
    let branch_declared = filter.branches.is_some() || filter.branches_ignore.is_some();
    let tag_declared = filter.tags.is_some() || filter.tags_ignore.is_some();
    if !branch_declared && !tag_declared {
        return true;
    }

    match ref_name.strip_prefix("refs/tags/") {
        Some(tag) => tag_declared && tag_filter_selects(filter, tag),
        // Everything that is not a tag is read as a branch: the canonical
        // `refs/heads/<name>` every producer of a push event sends, and the bare
        // short name a pipeline row written before those producers canonicalised
        // their input can still carry into a retry. Only `refs/tags/` is treated
        // as the other kind — pinned by
        // `a_ref_outside_both_namespaces_is_read_as_a_branch`.
        None => {
            let branch = ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name);
            branch_declared && branch_filter_selects(filter, branch)
        }
    }
}

/// The branch half of an event filter, asked only about a branch ref.
fn branch_filter_selects(filter: &EventFilter, branch: &str) -> bool {
    if let Some(ref branches) = filter.branches {
        if !list_selects(branches, |pattern| match_glob(branch, pattern)) {
            return false;
        }
    }

    // A plain `any` rather than an ordered selection: `!` inside an `-ignore`
    // list carries no meaning and is refused where the file is read, so there is
    // no exclusion here for a later pattern to take back.
    if let Some(ref ignored) = filter.branches_ignore {
        if ignored.iter().any(|pattern| match_glob(branch, pattern)) {
            return false;
        }
    }

    true
}

/// The tag half, asked only about a `refs/tags/…` ref.
///
/// `tags-ignore:` was declared and read by nobody: a workflow that asked to skip
/// release candidates ran on every one of them (card_e1e76c3ede65).
fn tag_filter_selects(filter: &EventFilter, tag: &str) -> bool {
    if let Some(ref tags) = filter.tags {
        if !list_selects(tags, |pattern| match_glob(tag, pattern)) {
            return false;
        }
    }

    if let Some(ref ignored) = filter.tags_ignore {
        if ignored.iter().any(|pattern| match_glob(tag, pattern)) {
            return false;
        }
    }

    true
}

/// Apply the `paths` / `paths-ignore` filters of one trigger.
///
/// Both were parsed and dropped on the floor, and this half of the defect has
/// the opposite sign from a filter that fails to *widen*: `paths:` is how a
/// workflow says "only when this part of the tree changes", so ignoring it does
/// not skip work the author asked for — it runs work the author asked to skip.
/// On a monorepo with a heavy `paths: [backend/**]` workflow, every README
/// commit paid for a full run (card_e1e76c3ede65).
///
/// This helper is called for branch pushes and PR-shaped events. Tag pushes
/// bypass path filters in [`GiteaWorkflow::matches_event`], matching the
/// upstream Actions dialect without computing a meaningless tag diff.
///
/// A trigger that declares neither filter matches, without ever asking what
/// changed — the diff is computed lazily, so unfiltered workflows cost nothing.
fn paths_match_filter(filter: &EventFilter, changed: &ChangedPaths<'_>) -> bool {
    if filter.paths.is_none() && filter.paths_ignore.is_none() {
        return true;
    }

    let Some(changed) = changed.get() else {
        // The filter cannot be evaluated (no repository to diff, or the diff
        // failed). Running is what this server did before the filters were read
        // at all, and it is the safe direction: a skipped pipeline is a missing
        // required check, while an extra one only costs time.
        tracing::warn!(
            "a path filter could not be evaluated for this commit; running the workflow rather \
             than skipping it"
        );
        return true;
    };

    if let Some(patterns) = &filter.paths {
        if !changed
            .iter()
            .any(|path| list_selects(patterns, |p| match_path_pattern(path, p)))
        {
            return false;
        }
    }

    if let Some(patterns) = &filter.paths_ignore {
        // GitHub's rule: the workflow runs when *at least one* changed file is
        // outside the ignore list. A commit that only touches ignored paths is
        // the one that gets skipped.
        if !changed
            .iter()
            .any(|path| !patterns.iter().any(|p| match_path_pattern(path, p)))
        {
            return false;
        }
    }

    true
}

/// Does an ordered `branches:` / `tags:` / `paths:` list select this candidate?
///
/// Not `any()`, because GitHub reads such a list in order: a plain pattern that
/// matches selects the ref or path, a `!` pattern that matches deselects it
/// again, and a later plain pattern can select it back. `paths: ['**',
/// '!docs/**']` — the canonical spelling of "everything except the docs" — is
/// exactly the shape `any()` gets wrong: the leading `**` answers first and the
/// exclusion never gets a say, so a commit touching one README paid for the
/// full run. Nor was the `!` pattern inert on its own; it was a literal, and
/// matched only a path physically starting with an exclamation mark
/// (card_8dc2adb75578).
///
/// A list is refused before it reaches here when its negation cannot mean
/// anything — see [`GiteaWorkflow::unhonourable_filter_patterns`].
fn list_selects(patterns: &[String], mut matches: impl FnMut(&str) -> bool) -> bool {
    let mut selected = false;
    for pattern in patterns {
        match negated_pattern(pattern) {
            Some(excluded) => {
                if matches(excluded) {
                    selected = false;
                }
            }
            None => {
                if matches(pattern) {
                    selected = true;
                }
            }
        }
    }
    selected
}

/// The body of a `!` pattern, or `None` when the pattern is a plain one.
///
/// `\!x` is a plain pattern for a name that opens with an exclamation mark —
/// the escape is left in place for the matcher, which is what consumes it.
fn negated_pattern(pattern: &str) -> Option<&str> {
    pattern.strip_prefix('!')
}

/// The longest `branches:` / `tags:` / `paths:` pattern (and `-ignore` twin) a
/// workflow may declare.
///
/// [`glob_segments`] costs at most `input length × pattern length` per match,
/// and a push asks it once per changed path and pattern. The input side is the
/// pushed tree; this is the cap on the other factor, which the workflow author
/// alone chooses. A real filter is a few dozen bytes — a deep monorepo path
/// with a `**` in it is still well under a hundred.
const MAX_FILTER_PATTERN_BYTES: usize = 256;

/// The most patterns one such list may have: the other factor its author chooses.
const MAX_FILTER_PATTERNS: usize = 200;

/// The files an event changed, computed on demand.
///
/// Lazy because most workflows declare no path filter at all, and a tree diff
/// per push for a question nobody asked would be pure cost. Once computed it is
/// shared by every workflow file in the same run.
///
/// `None` from [`ChangedPaths::get`] means "cannot be determined" — no
/// repository to diff against, the diff itself failed, or more paths changed than
/// [`rg_git::tree_walk`] looks at — and the filter falls
/// back to running, which is what this server did before the filters were read
/// at all.
pub struct ChangedPaths<'a> {
    source: Option<ChangedPathsSource<'a>>,
    resolved: std::cell::OnceCell<Option<Vec<String>>>,
}

struct ChangedPathsSource<'a> {
    repo: &'a gix::Repository,
    range: ChangedPathsRange<'a>,
    commit_sha: &'a str,
}

enum ChangedPathsRange<'a> {
    /// Where the ref stood before the event. `None` falls back to the commit's
    /// first parent, which is the same answer for a merge commit or a
    /// single-commit push and an under-approximation for a fast-forward of
    /// several commits — the honest limit of what the caller handed over.
    PreviousRevision(Option<&'a str>),
    /// A ref that did not exist before: its contribution since it left the default
    /// branch, however many commits that is.
    NewRef { default_branch: &'a str },
    /// A pull request is the head's contribution since it diverged from the
    /// target branch, not merely the head commit's own diff.
    PullRequest { base_branch: &'a str },
}

impl<'a> ChangedPaths<'a> {
    /// For a caller with no repository — a parser test, or a matcher question
    /// asked outside a commit. Path filters fall back to running.
    pub fn unknown() -> Self {
        Self {
            source: None,
            resolved: std::cell::OnceCell::new(),
        }
    }

    pub fn of_event(
        repo: &'a gix::Repository,
        event: &str,
        base_branch: &'a str,
        previous_sha: Option<&'a str>,
        commit_sha: &'a str,
    ) -> Self {
        let range = if event == PULL_REQUEST_TRIGGER {
            ChangedPathsRange::PullRequest { base_branch }
        } else if previous_sha.is_some_and(|sha| sha.chars().all(|c| c == '0')) {
            // The zero sha is how the git protocol spells "this ref did not exist".
            ChangedPathsRange::NewRef {
                default_branch: base_branch,
            }
        } else {
            ChangedPathsRange::PreviousRevision(previous_sha)
        };
        Self {
            source: Some(ChangedPathsSource {
                repo,
                range,
                commit_sha,
            }),
            resolved: std::cell::OnceCell::new(),
        }
    }

    fn get(&self) -> Option<&[String]> {
        self.resolved
            .get_or_init(|| {
                let source = self.source.as_ref()?;
                match changed_paths_between(source) {
                    Ok(paths) => Some(paths),
                    Err(error) => {
                        tracing::warn!(
                            commit = source.commit_sha,
                            "cannot list the paths this event changed, so its workflows' path \
                             filters are not applied: {error:#}"
                        );
                        None
                    }
                }
            })
            .as_deref()
    }
}

/// Where `commit` left the default branch. `None` when that branch is not there, has
/// nothing in common with it, or has the commit itself, which is so when the default
/// branch is what was created.
fn fork_point(
    repo: &gix::Repository,
    default_branch: &str,
    commit: gix::ObjectId,
) -> Result<Option<gix::ObjectId>> {
    let default_ref = format!("refs/heads/{default_branch}");
    let Some(mut default) = repo.try_find_reference(&default_ref)? else {
        return Ok(None);
    };
    let default = default.peel_to_id()?.detach();
    let base = repo
        .merge_base(default, commit)
        .with_context(|| format!("failed to compare {default_ref} with {commit}"))?;
    Ok(base
        .map(|base| base.detach())
        .filter(|base| *base != commit))
}

fn changed_paths_between(source: &ChangedPathsSource<'_>) -> Result<Vec<String>> {
    use gix::bstr::ByteSlice;

    let repo = source.repo;
    let commit = repo
        .rev_parse_single(source.commit_sha)
        .with_context(|| format!("commit not found: {}", source.commit_sha))?
        .object()?
        .peel_to_commit()
        .with_context(|| format!("{} is not a commit", source.commit_sha))?;
    let new_tree = commit.tree()?;

    let tree_of_parent = || {
        commit
            .parent_ids()
            .next()
            .and_then(|id| id.object().ok()?.peel_to_commit().ok()?.tree().ok())
    };
    let previous = match source.range {
        ChangedPathsRange::PreviousRevision(previous_sha) => previous_sha
            .map(|sha| {
                repo.rev_parse_single(sha)
                    .with_context(|| format!("previous commit not found: {sha}"))
                    .and_then(|id| Ok(id.object()?.peel_to_commit()?.tree()?))
            })
            .transpose()?
            .or_else(tree_of_parent),
        ChangedPathsRange::NewRef { default_branch } => {
            match fork_point(repo, default_branch, commit.id)? {
                Some(base) => Some(repo.find_commit(base)?.tree()?),
                None => tree_of_parent(),
            }
        }
        ChangedPathsRange::PullRequest { base_branch } => {
            let base_ref = format!("refs/heads/{base_branch}");
            let base_id = repo
                .rev_parse_single(base_ref.as_str())
                .with_context(|| format!("pull request base ref not found: {base_ref}"))?
                .object()?
                .peel_to_commit()
                .with_context(|| format!("pull request base is not a commit: {base_ref}"))?
                .id;
            let merge_base = repo
                .merge_base(base_id, commit.id)
                .with_context(|| {
                    format!(
                        "failed to compare pull request base {base_ref} with {}",
                        source.commit_sha
                    )
                })?
                .with_context(|| {
                    format!(
                        "no merge base between pull request base {base_ref} and {}",
                        source.commit_sha
                    )
                })?;
            Some(merge_base.object()?.peel_to_commit()?.tree()?)
        }
    };

    // A root commit changed every file it contains.
    let old_tree = previous.unwrap_or_else(|| repo.empty_tree());
    let mut paths = Vec::new();
    let is_whole = rg_git::tree_walk::for_each_changed_file(&old_tree, &new_tree, |change| {
        paths.push(change.location().to_str_lossy().to_string());
    })?;
    // Any other path may be among those that were not looked at.
    anyhow::ensure!(is_whole, "it changed more of them than are looked at");
    Ok(paths)
}

/// Match one repository-relative path against one filter pattern.
///
/// Delegates to [`crate::filter_pattern::match_path_pattern`] (linear Thompson
/// NFA supporting `*`, `**`, `?`, `+`, `[…]`, and `\` escapes).
fn match_path_pattern(path: &str, pattern: &str) -> bool {
    crate::filter_pattern::match_path_pattern(path, pattern)
}

#[cfg(test)]
fn glob_segments(path: &[u8], pattern: &[u8]) -> bool {
    let (Ok(path), Ok(pattern)) = (std::str::from_utf8(path), std::str::from_utf8(pattern)) else {
        return false;
    };
    crate::filter_pattern::matches(path, pattern)
}

/// Match a branch or tag name against a `branches:` / `tags:` pattern.
///
/// Uses the same linear Thompson NFA matcher as path filters
/// ([`crate::filter_pattern::matches`]).
fn match_glob(s: &str, pattern: &str) -> bool {
    crate::filter_pattern::matches(s, pattern)
}

/// A step `id:` as GitHub accepts it.
fn valid_step_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

/// The longest `timeout-minutes` a step may ask for: the longest a job may run.
const MAX_STEP_TIMEOUT_MINUTES: u64 = rg_core::ci::JOB_TIMEOUT_MAX_SECS as u64 / 60;

/// A job's `continue-on-error:`: the value, or the template a matrix variant
/// renders it from (card_1aab0da14713).
///
/// A step's cannot be a template ([`step_continue_on_error`]); a job's can,
/// because its fields are rendered per variant when the graph is written —
/// GitHub's own example is `continue-on-error: ${{ matrix.experimental }}`.
/// What the template renders to is judged there: anything but `true` or
/// `false` refuses the job by name.
fn job_continue_on_error(
    job: &GiteaJob,
) -> std::result::Result<(bool, Option<ActionTemplate>), String> {
    match &job.continue_on_error {
        None => Ok((false, None)),
        Some(serde_json::Value::Bool(value)) => Ok((*value, None)),
        Some(serde_json::Value::String(value)) if value == "true" => Ok((true, None)),
        Some(serde_json::Value::String(value)) if value == "false" => Ok((false, None)),
        Some(serde_json::Value::String(value)) => match compile_action_template(value) {
            Some(template) => Ok((false, Some(template))),
            None => Err(format!(
                "continue-on-error must be true, false or an expression, got `{value}`"
            )),
        },
        Some(other) => Err(format!(
            "continue-on-error must be true, false or an expression, got `{other}`"
        )),
    }
}

/// A step's `continue-on-error:`, which has to be a boolean here: an
/// expression would need a value the workflow does not have when it is read.
pub(crate) fn step_continue_on_error(step: &GiteaStep) -> std::result::Result<bool, String> {
    match &step.continue_on_error {
        None => Ok(false),
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        Some(serde_json::Value::String(value)) if value == "true" => Ok(true),
        Some(serde_json::Value::String(value)) if value == "false" => Ok(false),
        Some(other) => Err(format!(
            "continue-on-error must be true or false, got `{other}` (an expression is not \
             supported here)"
        )),
    }
}

/// A step's `timeout-minutes:`: a whole number of minutes, at least one and at
/// most the longest a job may run.
fn step_timeout_minutes(step: &GiteaStep) -> std::result::Result<Option<u64>, String> {
    let Some(value) = &step.timeout_minutes else {
        return Ok(None);
    };
    match value.as_u64() {
        Some(minutes) if (1..=MAX_STEP_TIMEOUT_MINUTES).contains(&minutes) => Ok(Some(minutes)),
        _ => Err(format!(
            "timeout-minutes must be a whole number from 1 to {MAX_STEP_TIMEOUT_MINUTES}, got \
             `{value}`"
        )),
    }
}

/// Whether a condition reads one of the matrix's coordinates.
fn reads_the_matrix(condition: &str) -> bool {
    names_in_condition(condition)
        .iter()
        .any(|name| context_member(name, "matrix").is_some())
}

/// Whether `step` is an action the engine runs itself and gives to each
/// variant of a matrix by its own answer ([`VariantAction`]).
fn answered_for_each_variant(step: &GiteaStep) -> bool {
    step.uses
        .as_deref()
        .is_some_and(|uses| is_cache(uses) || is_upload(uses) || is_download(uses))
}

/// The `if:` of a step with every `matrix.<name>` in it written as the value
/// `variant` has, of the type it has. One the variant does not have is empty.
pub(crate) fn matrix_in_condition(condition: &str, variant: &crate::MatrixVariant) -> String {
    let literal = |name: &str| {
        let coordinates = &variant.coordinates;
        let found = coordinates.get_key_value(name).or_else(|| {
            coordinates
                .iter()
                .find(|(key, _)| crate::condition::same_name(key, name))
        });
        let Some((key, value)) = found else {
            return Ok(condition_literal(""));
        };
        Ok(match variant.types.get(key) {
            // Both are spelled there as the matrix has them, and are no text.
            Some(&("boolean" | "number")) => value.clone(),
            _ => condition_literal(value),
        })
    };
    // A literal is never refused.
    context_in_condition(condition, "matrix.", literal).unwrap_or_else(|_| condition.to_owned())
}

/// Why a step's `if:` cannot be honoured, or `None` when it can.
///
/// A `run:` step's condition is read by the runner between steps, so the
/// status functions have an answer there. An action this engine implements
/// natively (`actions/cache`, `actions/upload-artifact`) is not a step that
/// runs in that sequence — the cache is saved and the artifact published once,
/// after a job that succeeded — so a condition asking for it to run after a
/// failure (`always()`, `failure()`) would be honoured by nothing.
fn unsupported_step_condition(step: &GiteaStep, condition: &str) -> Option<String> {
    if let Err(error) = crate::condition::validate_step_condition(condition) {
        return Some(format!("unsupported step condition {condition}: {error:#}"));
    }
    // The runner's steps have the values of their variant written into them
    // (`matrix_in_condition`). What is left is `actions/checkout`, which is no
    // step of its own.
    if step.uses.is_some() && reads_the_matrix(condition) && !answered_for_each_variant(step) {
        return Some(format!(
            "unsupported step condition {condition}: `matrix.` is not available to the condition of \
             {}, which is the same for every variant",
            step.uses.as_deref().unwrap_or_default()
        ));
    }
    let after_a_failure = crate::condition::runs_after_failure(condition);
    let runs_in_sequence = step.uses.as_deref().is_some_and(|uses| {
        is_upload(uses) || is_download(uses) || is_cache_restore(uses) || is_cache_save(uses)
    });
    (step.uses.is_some() && !runs_in_sequence && after_a_failure).then(|| {
        format!(
            "step {} if: {condition} — a natively implemented action runs once, after a job that \
             succeeded, so it cannot run after a failure",
            step.uses.as_deref().unwrap_or_default()
        )
    })
}

pub(crate) fn actions_condition_context(
    ctx: &WorkflowContext,
    variables: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut context = HashMap::from([
        ("github.ref".into(), ctx.ref_name.clone()),
        (
            "github.ref_name".into(),
            crate::condition::ref_name_short(&ctx.ref_name).to_string(),
        ),
        ("github.event_name".into(), ctx.event.clone()),
        ("github.sha".into(), ctx.sha.clone()),
        ("github.repository".into(), ctx.repository()),
        ("github.repository_owner".into(), ctx.repo_owner.clone()),
        (
            "github.event.schedule".into(),
            ctx.event_schedule.clone().unwrap_or_default(),
        ),
        ("github.head_ref".into(), ctx.head_ref.clone()),
        ("github.base_ref".into(), ctx.base_ref.clone()),
    ]);
    rg_process::event_context::insert_condition_entries(&mut context, ctx.event_payload.as_ref());
    for (name, value) in variables {
        context.insert(format!("env.{name}"), value.clone());
    }
    context
}

/// The names a workflow's `concurrency:` reads, once its inputs and variables are
/// literals: those of an `if:`, and `github.workflow`, which exists only at this
/// level.
fn concurrency_context(ctx: &WorkflowContext, workflow_label: &str) -> HashMap<String, String> {
    let mut context = actions_condition_context(ctx, &HashMap::new());
    context.insert("github.workflow".into(), workflow_label.to_string());
    context
}

/// Expand the `${{ … }}` expressions a `concurrency.group` may be built from.
///
/// The group is not a shell string — it is a database key that decides which
/// pipelines wait for or cancel each other — so it is expanded *here*, against
/// the same context the `if:` evaluator uses, rather than deferred to the job
/// environment the way `JobEnv::substitute` defers `${{ github.ref }}` to
/// `${CI_REF}`.
///
/// A group that is more than one name — `${{ inputs.environment || 'staging' }}`,
/// once the inputs are literals — is evaluated as an expression over the same
/// context, the way GitHub evaluates it.
///
/// Anything that reads a name not in the context is left **verbatim**,
/// expression braces and all. That is the signal the caller refuses on: a group
/// that still carries an expression is a literal shared by every ref of the
/// repository, which turns `cancel-in-progress` into "cancel whatever else is
/// running".
pub(crate) fn expand_concurrency_group(
    template: &str,
    ctx: &WorkflowContext,
    workflow_label: &str,
    budget: &Budget,
) -> String {
    let context = concurrency_context(ctx, workflow_label);
    budget.enter("concurrency.group");
    expand_expressions(template, |key| {
        budget.check().ok()?;
        refuse_status_functions(key).ok()?;
        let value = context
            .get(key)
            .cloned()
            .or_else(|| rg_process::ci_condition::evaluate_text(key, &context).ok());
        budget.fits(value?)
    })
}

/// Every expression of a job's field with its value, now that the job is about to
/// start and `context` holds all it may read. `Err` names the one with none.
pub(crate) fn expand_for_job(
    text: &str,
    context: &HashMap<String, String>,
) -> std::result::Result<String, String> {
    map_expression_groups(text, |body| {
        crate::condition::evaluate_job_text(body, context)
            .map_err(|error| format!("`{body}`: {error:#}"))
    })
}

/// The value of a `key` of a job that is `true` or `false`, or an expression that has
/// to come out one of them ([`expand_for_job`]).
pub(crate) fn choice_of_job(
    key: &str,
    written: &str,
    context: &HashMap<String, String>,
) -> std::result::Result<bool, String> {
    let value = expand_for_job(written, context).map_err(|reason| format!("{key} {reason}"))?;
    boolean(&value).ok_or_else(|| {
        if value.trim().is_empty() {
            format!("{key} `{written}` is empty in this run, and must be true or false")
        } else {
            format!(
                "{key} must be true or false, and `{written}` gives `{}`",
                value.trim()
            )
        }
    })
}

/// Whether an expression of `text` reads what a needed job left.
pub(crate) fn reads_needs(text: &str) -> bool {
    workflow_expressions(text)
        .iter()
        .flat_map(|expression| names_in_condition(expression))
        .any(|name| name.starts_with("needs."))
}

/// Replace every `${{ key }}` the lookup answers for, leaving the rest as-is.
///
/// Written as a scan rather than a list of `replace("${{ github.ref }}", …)`
/// calls so that the un-spaced `${{github.ref}}` — which Actions accepts and a
/// fixed-string replace misses — expands too. A missed expansion here is not a
/// cosmetic difference; it is the difference between a per-ref group and one
/// global one.
fn expand_expressions(template: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("${{") {
        let after_open = &rest[open + 3..];
        let Some(close) = end_of_expression(after_open) else {
            break;
        };
        let key = after_open[..close].trim();
        match lookup(key) {
            Some(value) => {
                out.push_str(&rest[..open]);
                out.push_str(&value);
            }
            // Kept verbatim, braces included, so the caller can tell that this
            // group was not fully resolved.
            None => out.push_str(&rest[..open + 3 + close + 2]),
        }
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    out
}

// ── vars.* ─────────────────────────────────────────────────────────────

/// `expression` with every `vars.<NAME>` outside a string literal replaced by
/// that variable's value as a string literal — `''` for a name nobody set, as
/// on GitHub. Names match without regard to case, as GitHub matches them; the
/// store keeps them upper-case. A value holding `${{` is refused: inserted
/// here it would become an expression of its own, where GitHub inserts text.
fn vars_in_expression(
    expression: &str,
    vars: &BTreeMap<String, String>,
    budget: &Budget,
) -> std::result::Result<String, String> {
    let bytes = expression.as_bytes();
    let mut out = String::with_capacity(expression.len());
    let mut index = 0;
    let mut in_string = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if matches!(byte, b'\'' | b'"') && in_string.is_none_or(|quote| quote == byte) {
            in_string = in_string.xor(Some(byte));
            out.push(char::from(byte));
            index += 1;
            continue;
        }
        let boundary = index == 0 || {
            let before = bytes[index - 1];
            !(before.is_ascii_alphanumeric() || matches!(before, b'_' | b'-' | b'.'))
        };
        if in_string.is_none() && boundary && expression[index..].starts_with("vars.") {
            let start = index + "vars.".len();
            let len = expression[start..]
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                .count();
            if len > 0 {
                let name = &expression[start..start + len];
                let value = vars
                    .get(&name.to_ascii_uppercase())
                    .map(String::as_str)
                    .unwrap_or_default();
                if value.contains("${{") {
                    return Err(format!(
                        "vars.{name} holds `${{{{`, which this engine would read as an \
                         expression rather than as the variable's text"
                    ));
                }
                budget.text(value.len())?;
                out.push('\'');
                out.push_str(&value.replace('\'', "''"));
                out.push('\'');
                index = start + len;
                continue;
            }
        }
        let ch = expression[index..].chars().next().expect("in bounds");
        out.push(ch);
        index += ch.len_utf8();
    }
    Ok(out)
}

/// Every `${{ … }}` group of `text`, each one's inside handed to `map`.
fn map_expression_groups(
    text: &str,
    mut map: impl FnMut(&str) -> std::result::Result<String, String>,
) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("${{") {
        let after = &rest[open + 3..];
        let Some(close) = end_of_expression(after) else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push_str(&map(after[..close].trim())?);
        rest = &after[close + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A text field: `${{ vars.NAME }}` becomes the value as `spelt` writes it for
/// the field, and every other group has its `vars.*` turned into literals — a
/// group left holding a single literal becomes that literal's text.
///
/// `spelt` is where a value parts from the workflow's own text. A field whose
/// `${NAME}` references a runner fills in takes it sealed ([`crate::seal_text`]):
/// one the value spells is no reference of the workflow's (card_201c1acaec2e).
fn vars_in_text(
    text: &str,
    vars: &BTreeMap<String, String>,
    spelt: fn(&str) -> String,
    budget: &Budget,
) -> std::result::Result<String, String> {
    if !text.contains("vars.") {
        return Ok(text.to_string());
    }
    map_expression_groups(text, |body| {
        let read = vars_in_expression(body, vars, budget)?;
        Ok(match crate::actions::single_literal(&read) {
            Some(value) if read != body => spelt(&value),
            Some(literal) => literal,
            None => format!("${{{{ {read} }}}}"),
        })
    })
}

/// An `if:`, with or without its `${{ }}`: every `vars.*` becomes a literal,
/// so a value can never turn into operators of the condition.
fn vars_in_condition(
    condition: &str,
    vars: &BTreeMap<String, String>,
    budget: &Budget,
) -> std::result::Result<String, String> {
    if !condition.contains("vars.") {
        return Ok(condition.to_string());
    }
    if !condition.contains("${{") {
        return vars_in_expression(condition, vars, budget);
    }
    map_expression_groups(condition, |body| {
        Ok(format!(
            "${{{{ {} }}}}",
            vars_in_expression(body, vars, budget)?
        ))
    })
}

impl GiteaWorkflow {
    /// Fill in `vars.*` — the repository's and its organization's
    /// configuration variables (`rg_db::ops::ci_variable_ops::for_repo`) —
    /// everywhere a workflow reads them, before anything else reads the file.
    /// What is left is the workflow as if its author had written the values —
    /// but for a `$` in one, which is the value's and starts no reference: a
    /// field a runner fills in holds it sealed.
    ///
    /// Run after the actions are written into the jobs, so a step an action
    /// brings reads them too.
    pub(crate) fn resolve_vars(
        &mut self,
        vars: &BTreeMap<String, String>,
    ) -> std::result::Result<(), String> {
        let budget = &self.budget;
        let text = |value: &mut String| -> std::result::Result<(), String> {
            *value = vars_in_text(value, vars, str::to_owned, budget)?;
            Ok(())
        };
        let filled_in = |value: &mut String| -> std::result::Result<(), String> {
            *value = vars_in_text(value, vars, crate::seal_text, budget)?;
            Ok(())
        };
        let cache_key = |value: &mut String| -> std::result::Result<(), String> {
            *value = vars_in_text(value, vars, crate::cache_key_text, budget)?;
            Ok(())
        };
        let condition = |value: &mut String| -> std::result::Result<(), String> {
            *value = vars_in_condition(value, vars, budget)?;
            Ok(())
        };
        for value in self.env.values_mut() {
            filled_in(value)?;
        }
        if let Some(concurrency) = &mut self.concurrency {
            text(&mut concurrency.group)?;
            if let Some(expression) = concurrency.cancel_expression() {
                condition(expression)
                    .map_err(|error| format!("concurrency.cancel-in-progress: {error}"))?;
            }
        }
        for (job_name, job) in &mut self.jobs {
            let at = |error: String| format!("jobs.{job_name}: {error}");
            for value in job.env.values_mut() {
                filled_in(value).map_err(at)?;
            }
            for value in job.outputs.values_mut() {
                text(value).map_err(at)?;
            }
            if let Some(job_condition) = &mut job.condition {
                condition(job_condition).map_err(at)?;
            }
            for call in &mut job.calls {
                if let Some(call_condition) = &mut call.condition {
                    condition(call_condition).map_err(at)?;
                }
            }
            if let Some(name) = &mut job.name {
                text(name).map_err(at)?;
            }
            job.rewrite_for_its_turn(|body| vars_in_expression(body, vars, budget))
                .map_err(at)?;
            for expression in matrix_expressions(job) {
                *expression = vars_in_expression(expression, vars, budget).map_err(at)?;
            }
            for value in job
                .strategy
                .iter_mut()
                .filter_map(|strategy| strategy.matrix.as_mut())
                .flat_map(|matrix| matrix.texts_mut())
            {
                // Opened in `to_ci_config`, once the expressions of the matrix
                // are read: a `${{` in the value is none of them.
                filled_in(value).map_err(at)?;
            }
            let mut empty = BTreeMap::<String, Vec<String>>::new();
            let mut note = |field: &str, value: &str| {
                let names = context_references(value, "vars")
                    .into_iter()
                    .filter(|name| {
                        vars.get(&name.to_ascii_uppercase())
                            .is_none_or(String::is_empty)
                    });
                for name in names {
                    let names = empty.entry(field.to_owned()).or_default();
                    names.push(format!("vars.{name}"));
                }
            };
            for label in runs_on_tags(&job.runs_on).unwrap_or_default() {
                note("runs-on", &label);
            }
            if let Some(environment) = &job.environment {
                note("environment", environment.name());
            }
            if let Some(container) = &job.container {
                note("container.image", &container.image);
            }
            for (key, service) in &job.services {
                note(&format!("services.{key}.image"), &service.image);
                if let Some(credentials) = &service.credentials {
                    let field = format!("services.{key}.credentials");
                    note(&format!("{field}.username"), &credentials.username);
                    note(&format!("{field}.password"), &credentials.password);
                }
            }
            for step in &job.steps {
                if step.uses.as_deref().is_some_and(is_upload) {
                    for field in ["name", "path"] {
                        note(field, step.with.get(field).map_or("", String::as_str));
                    }
                } else if step.uses.as_deref().is_some_and(is_download) {
                    for field in ["name", "pattern", "path"] {
                        note(field, step.with.get(field).map_or("", String::as_str));
                    }
                }
            }
            job.empty_vars = empty;
            match &mut job.runs_on {
                Some(GiteaRunsOn::Label(label)) => text(label).map_err(at)?,
                Some(GiteaRunsOn::Labels(labels)) => {
                    for label in labels {
                        text(label).map_err(at)?;
                    }
                }
                None => {}
            }
            match &mut job.environment {
                Some(GiteaEnvironment::Name(name)) => text(name).map_err(at)?,
                Some(GiteaEnvironment::Details(details)) => {
                    text(&mut details.name).map_err(at)?;
                    // Its own expressions are read once more, by the runner.
                    if let Some(url) = &mut details.url {
                        *url = vars_in_text(url, vars, crate::url_text, budget).map_err(at)?;
                    }
                }
                None => {}
            }
            if let Some(container) = &mut job.container {
                text(&mut container.image).map_err(at)?;
                for value in container.env.values_mut() {
                    filled_in(value).map_err(at)?;
                }
            }
            for service in job.services.values_mut() {
                filled_in(&mut service.image).map_err(at)?;
                for value in service.env.values_mut() {
                    filled_in(value).map_err(at)?;
                }
                if let Some(credentials) = &mut service.credentials {
                    filled_in(&mut credentials.username).map_err(at)?;
                    filled_in(&mut credentials.password).map_err(at)?;
                }
            }
            for step in &mut job.steps {
                for value in [&mut step.name, &mut step.run].into_iter().flatten() {
                    text(value).map_err(at)?;
                }
                for value in step
                    .working_directory
                    .iter_mut()
                    .chain(step.env.values_mut())
                {
                    filled_in(value).map_err(at)?;
                }
                // Read by the engine itself, but for the key / restore-keys of a
                // cache, which both runners fill in.
                let caches = step.uses.as_deref().is_some_and(is_cache);
                for (name, value) in &mut step.with {
                    if caches && matches!(name.as_str(), "key" | "restore-keys") {
                        cache_key(value).map_err(at)?;
                    } else {
                        text(value).map_err(at)?;
                    }
                }
                if let Some(step_condition) = &mut step.condition {
                    condition(step_condition).map_err(at)?;
                }
            }
        }
        Ok(())
    }
}

// ── inputs.* in conditions ─────────────────────────────────────────────

/// `value` as a string literal of a condition: quoted, a quote doubled.
fn condition_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// An input as a literal of an expression, with the type it has: `''` for one the
/// run was not given.
fn input_literal(value: Option<&GiteaInputValue>) -> String {
    match value {
        Some(GiteaInputValue::String(value)) => condition_literal(value),
        Some(value @ (GiteaInputValue::Boolean(_) | GiteaInputValue::Number(_))) => {
            value.as_string()
        }
        None => condition_literal(""),
    }
}

/// `expression` with every `<prefix><name>` outside a string literal replaced
/// by what `literal` makes of the name — a literal, so a value can never turn
/// into operators of the condition. A name is what an input may be called:
/// letters, digits, `_` and `-`.
fn context_in_expression(
    expression: &str,
    prefix: &str,
    literal: &mut impl FnMut(&str) -> std::result::Result<String, String>,
) -> std::result::Result<String, String> {
    let bytes = expression.as_bytes();
    let mut out = String::with_capacity(expression.len());
    let mut index = 0;
    let mut in_string = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if matches!(byte, b'\'' | b'"') && in_string.is_none_or(|quote| quote == byte) {
            in_string = in_string.xor(Some(byte));
            out.push(char::from(byte));
            index += 1;
            continue;
        }
        let boundary = index == 0 || {
            let before = bytes[index - 1];
            !(before.is_ascii_alphanumeric() || matches!(before, b'_' | b'-' | b'.'))
        };
        if in_string.is_none() && boundary && expression[index..].starts_with(prefix) {
            let start = index + prefix.len();
            let len = expression[start..]
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                .count();
            if len > 0 {
                out.push_str(&literal(&expression[start..start + len])?);
                index = start + len;
                continue;
            }
        }
        let ch = expression[index..].chars().next().expect("in bounds");
        out.push(ch);
        index += ch.len_utf8();
    }
    Ok(out)
}

/// An `if:`, with or without its `${{ }}`, with [`context_in_expression`]
/// applied to every expression in it.
fn context_in_condition(
    condition: &str,
    prefix: &str,
    mut literal: impl FnMut(&str) -> std::result::Result<String, String>,
) -> std::result::Result<String, String> {
    if !condition.contains(prefix) {
        return Ok(condition.to_string());
    }
    if !condition.contains("${{") {
        return context_in_expression(condition, prefix, &mut literal);
    }
    map_expression_groups(condition, |body| {
        Ok(format!(
            "${{{{ {} }}}}",
            context_in_expression(body, prefix, &mut literal)?
        ))
    })
}

/// A text field read when the workflow is, not by a job — `concurrency.group`:
/// [`context_in_expression`] applied to every `${{ … }}` group, and a group
/// left holding a single string literal becomes that literal's text, so
/// `deploy-${{ inputs.environment }}` is `deploy-staging`. A group that still
/// computes something — `${{ inputs.environment || 'staging' }}` — keeps its
/// braces for [`expand_concurrency_group`] to evaluate.
///
/// A value holding `${{` is refused: inserted here it would become an
/// expression of its own, where GitHub inserts text.
fn context_in_text(
    text: &str,
    prefix: &str,
    mut literal: impl FnMut(&str) -> std::result::Result<String, String>,
) -> std::result::Result<String, String> {
    if !text.contains(prefix) {
        return Ok(text.to_string());
    }
    let mut literal = |name: &str| {
        let value = literal(name)?;
        if value.contains("${{") {
            return Err(format!(
                "{prefix}{name} holds `${{{{`, which this engine would read as an expression \
                 rather than as the input's text"
            ));
        }
        Ok(value)
    };
    map_expression_groups(text, |body| {
        let body = context_in_expression(body, prefix, &mut literal)?;
        Ok(match crate::actions::single_literal(&body) {
            Some(text) => text,
            None => format!("${{{{ {body} }}}}"),
        })
    })
}

/// Every `${{ inputs.<name> }}` of a text field, by name.
fn input_references(text: &str) -> Vec<String> {
    context_references(text, "inputs")
}

/// Every `${{ <context>.<name> }}` of a text field, by name.
fn context_references(text: &str, context: &str) -> Vec<String> {
    workflow_expressions(text)
        .iter()
        .filter_map(|expression| context_member(expression, context).map(str::to_owned))
        .collect()
}

/// The text fields of a job that [`JobEnv::substitute`] expands: its `env:`,
/// `outputs:`, `environment.url`, `container.env`, `services:` and `defaults.run`,
/// and each step's `name:`, `run:`, `working-directory:`, `env:` and `with:`. And the strings of
/// its `strategy.matrix`, which read an input the same way.
fn job_texts(job: &GiteaJob) -> Vec<&String> {
    let matrix = job
        .strategy
        .iter()
        .filter_map(|strategy| strategy.matrix.as_ref())
        .flat_map(|matrix| matrix.texts());
    let mut texts = job
        .env
        .values()
        .chain(job.outputs.values())
        .chain(job.environment_url())
        .chain(
            job.container
                .iter()
                .flat_map(|container| container.env.values()),
        )
        .chain(matrix)
        .collect::<Vec<_>>();
    for service in job.services.values() {
        texts.push(&service.image);
        texts.extend(service.env.values());
        if let Some(credentials) = &service.credentials {
            texts.extend([&credentials.username, &credentials.password]);
        }
    }
    texts.extend(
        job.defaults
            .as_ref()
            .and_then(|defaults| defaults.run.as_ref())
            .and_then(|run| run.working_directory.as_ref()),
    );
    for step in &job.steps {
        texts.extend(
            [&step.name, &step.run, &step.working_directory]
                .into_iter()
                .flatten(),
        );
        texts.extend(step.env.values().chain(step.with.values()));
    }
    texts
}

/// The expressions a matrix of the job is made of, as far as they are read
/// ([`crate::matrix::MatrixExpression`]).
fn matrix_expressions(job: &mut GiteaJob) -> impl Iterator<Item = &mut String> {
    job.strategy
        .iter_mut()
        .filter_map(|strategy| strategy.matrix.as_mut())
        .flat_map(|matrix| matrix.expressions_mut())
        .map(|expression| &mut expression.reading)
}

/// What a step without a `name:` is shown under.
pub(crate) fn unnamed_step(run: &str) -> String {
    format!("Run {}", run.lines().next().unwrap_or_default().trim())
}

/// The fields of a job that a variant renders by itself
/// ([`job_field_expression`]), beside its [`job_texts`].
fn job_fields(job: &GiteaJob) -> Vec<&str> {
    let mut fields = Vec::new();
    fields.extend(job.name.as_deref());
    fields.extend(
        job.container
            .as_ref()
            .map(|container| container.image.as_str()),
    );
    fields.extend(job.environment.as_ref().map(GiteaEnvironment::name));
    fields.extend(
        job.continue_on_error
            .as_ref()
            .and_then(serde_json::Value::as_str),
    );
    match &job.runs_on {
        Some(GiteaRunsOn::Label(label)) => fields.push(label),
        Some(GiteaRunsOn::Labels(labels)) => fields.extend(labels.iter().map(String::as_str)),
        None => {}
    }
    fields
}

/// The input of `values` called `name`, in any case, with the name it has there:
/// two triggers may spell one input in two ways.
fn input_given<'a>(
    values: &'a HashMap<String, GiteaInputValue>,
    name: &str,
) -> Option<(&'a String, &'a GiteaInputValue)> {
    let spelled = values.get_key_value(name);
    spelled.or_else(|| {
        let mut same = values
            .iter()
            .filter(|(given, _)| given.eq_ignore_ascii_case(name))
            .collect::<Vec<_>>();
        same.sort_by_key(|(given, _)| *given);
        same.first().copied()
    })
}

impl GiteaWorkflow {
    fn given_input(&self, name: &str) -> Option<(&String, &GiteaInputValue)> {
        input_given(&self.resolved_inputs, name)
    }

    /// The value of an input a `with:` hands on, `None` when this run has none.
    /// `Err` for one that none of `triggers` declares.
    fn handed_on(
        &self,
        name: &str,
        triggers: &[&str],
    ) -> std::result::Result<Option<(&String, &GiteaInputValue)>, String> {
        let declared = self.declared_input_names(triggers);
        let declared = declared
            .iter()
            .find(|declared| declared.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("references undeclared caller input '{name}'"))?;
        Ok(self.given_input(declared))
    }

    /// The inputs this workflow declares, under any trigger that has them.
    fn declared_input_names(&self, triggers: &[&str]) -> Vec<String> {
        let mut names = triggers
            .iter()
            .filter_map(|trigger| self.trigger_input_definitions(trigger))
            .flat_map(|definitions| definitions.keys().cloned())
            .collect::<Vec<_>>();
        names.sort();
        names.dedup();
        names
    }

    /// The name this run is shown under, from `run-name:` — `None` without one,
    /// or when it renders empty, and the run is shown under its workflow's name
    /// as before (card_9f345eccf1e3).
    ///
    /// Rendered once, after the dispatch inputs are resolved: `github.*` from
    /// the run, `inputs.*` from this workflow's resolved inputs and
    /// `github.event.inputs.*` from the dispatch, both `''` on a run that was
    /// not started by hand, as on GitHub. An input neither `workflow_dispatch`
    /// nor `workflow_call` declares is refused by name, as it is in an `if:`.
    /// Anything else — `matrix.*`, `github.actor`, `secrets.*` — never reaches
    /// here: [`Self::validate_supported_actions`] refused it when the file was
    /// read.
    pub(crate) fn render_run_name(
        &self,
        ctx: &WorkflowContext,
    ) -> std::result::Result<Option<String>, String> {
        let Some(text) = self.run_name.as_deref() else {
            return Ok(None);
        };
        let declared = self.declared_input_names(&["workflow_dispatch", WORKFLOW_CALL_TRIGGER]);
        let dispatch_declared = self.declared_input_names(&["workflow_dispatch"]);
        let find = |declared: &[String], name: &str| {
            declared
                .iter()
                .find(|candidate| candidate.eq_ignore_ascii_case(name))
                .cloned()
        };
        for (context, names) in [
            ("inputs", &declared),
            ("github.event.inputs", &dispatch_declared),
        ] {
            for name in context_references(text, context) {
                if find(names, &name).is_none() {
                    return Err(format!(
                        "run-name reads {context}.{name}, which the workflow does not declare"
                    ));
                }
            }
        }
        let dispatched = ctx.event == rg_core::ci::WORKFLOW_DISPATCH_EVENT;
        let input = |names: &[String], name: &str, event: bool| {
            find(names, name)
                .and_then(|declared| self.given_input(&declared))
                .filter(|_| dispatched || !event)
                .map(|(_, value)| value.as_string())
                .unwrap_or_default()
        };
        self.budget.enter("run-name");
        let rendered = match compile_action_template(text) {
            None => text.to_owned(),
            Some(template) => template
                .render(|expression| {
                    let value = match expression {
                        ActionExpression::GithubRef => Some(ctx.ref_name.clone()),
                        ActionExpression::GithubRefName => {
                            Some(crate::condition::ref_name_short(&ctx.ref_name).to_owned())
                        }
                        ActionExpression::GithubSha => Some(ctx.sha.clone()),
                        ActionExpression::GithubEventName => Some(ctx.event.clone()),
                        ActionExpression::GithubRepository => Some(ctx.repository()),
                        ActionExpression::GithubRepositoryOwner => Some(ctx.repo_owner.clone()),
                        ActionExpression::Input(name) => Some(input(&declared, name, false)),
                        ActionExpression::EventInput(name) => {
                            Some(input(&dispatch_declared, name, true))
                        }
                        ActionExpression::EventField(name) => Some(
                            rg_process::event_context::field_by_expression(name)
                                .and_then(|field| {
                                    ctx.event_payload.as_ref().map(|payload| {
                                        rg_process::event_context::extract_field(
                                            payload,
                                            field.json_path,
                                        )
                                    })
                                })
                                .unwrap_or_default(),
                        ),
                        ActionExpression::Matrix(_) | ActionExpression::Unsupported(_) => None,
                    };
                    self.budget.fits(value?)
                })
                .map_err(|expression| {
                    self.budget.check().err().unwrap_or_else(|| {
                        format!("run-name expression `{expression}` has no value for a run")
                    })
                })?,
        };
        let rendered = rendered.trim();
        if rendered.is_empty() {
            return Ok(None);
        }
        if rendered.chars().count() > RUN_NAME_MAX || rendered.chars().any(char::is_control) {
            return Err(format!(
                "run-name renders to an unusable name: it must be at most {RUN_NAME_MAX} \
                 characters, without control characters"
            ));
        }
        Ok(Some(rendered.to_owned()))
    }

    /// Give `concurrency.cancel-in-progress` its value for this run. It decides
    /// whether another run is canceled, so an expression that gives anything but
    /// `true` or `false` is refused rather than read as one of them.
    ///
    /// Run after the inputs and the variables are filled in.
    pub(crate) fn resolve_cancel_in_progress(
        &mut self,
        ctx: &WorkflowContext,
        workflow_label: &str,
    ) -> std::result::Result<(), String> {
        let Some(concurrency) = &mut self.concurrency else {
            return Ok(());
        };
        let Some(CancelInProgress::Reads {
            written,
            expression,
        }) = &concurrency.cancel_in_progress
        else {
            return Ok(());
        };
        let context = concurrency_context(ctx, workflow_label);
        refuse_status_functions(expression)
            .map_err(|reason| format!("concurrency.cancel-in-progress `{written}`: {reason}"))?;
        let value = crate::condition::evaluate_text(expression, &context).map_err(|error| {
            format!(
                "concurrency.cancel-in-progress `{written}`: {error:#}. It may read `github.*`, \
                 `inputs.NAME`, `github.event.inputs.NAME` and `vars.NAME`"
            )
        })?;
        let cancels = match boolean(&value) {
            Some(cancels) => cancels,
            None if value.trim().is_empty() => {
                return Err(format!(
                    "concurrency.cancel-in-progress `{written}` is empty in this run, and must be \
                     true or false. Give the expression another value for such a run, as in \
                     `${{{{ inputs.NAME || false }}}}`"
                ))
            }
            None => {
                return Err(format!(
                    "concurrency.cancel-in-progress must be true or false, and `{written}` gives \
                     `{}`",
                    value.trim()
                ))
            }
        };
        concurrency.cancel_in_progress = Some(CancelInProgress::Is(cancels));
        Ok(())
    }

    /// Read `inputs.*` in every job's and step's `if:` (card_28ac32f9c069) and
    /// in `concurrency:` (card_b06309f3cefb):
    /// each becomes the input's value as a literal — `true` / `false` for a
    /// boolean input and a number for a `number` of `workflow_call`, as on
    /// GitHub, so `if: inputs.deploy` is false for an unticked box and `if:
    /// inputs.count` for a `0` the caller passed; text otherwise, and that is
    /// what a `number` of `workflow_dispatch` is (`resolve_dispatch_inputs`).
    /// An input this run was not given — the workflow ran on `push`, not by
    /// hand — is `''`.
    ///
    /// A name the workflow declares under neither `workflow_dispatch` nor
    /// `workflow_call` is refused, there and in every `${{ inputs.<name> }}` of
    /// its text fields: on GitHub it reads as empty, and a typo in a deploy
    /// gate would quietly never deploy. Names match without regard to case, as
    /// on GitHub.
    ///
    /// Run once per workflow file, before its reusable workflows are expanded
    /// into it: each one is read against its own inputs as it is expanded, and
    /// what it brings in carries no `inputs.*` of its caller's.
    pub(crate) fn resolve_condition_inputs(&mut self) -> std::result::Result<(), String> {
        let declared = self.declared_input_names(&["workflow_dispatch", WORKFLOW_CALL_TRIGGER]);
        let find = |name: &str| {
            declared
                .iter()
                .find(|declared| declared.eq_ignore_ascii_case(name))
                .cloned()
        };
        let undeclared = |name: &str| {
            let mut known = declared.join(", ");
            if known.is_empty() {
                known = "none".into();
            }
            format!(
                "reads inputs.{name}, which this workflow does not declare (declared inputs: \
                 {known})"
            )
        };
        let values = &self.resolved_inputs;
        let budget = &self.budget;
        let literal = |name: &str| -> std::result::Result<String, String> {
            let declared = find(name).ok_or_else(|| undeclared(name))?;
            let value = input_literal(input_given(values, &declared).map(|(_, value)| value));
            budget.text(value.len())?;
            Ok(value)
        };
        if let Some(name) = self
            .env
            .values()
            .flat_map(|text| input_references(text))
            .find(|name| find(name).is_none())
        {
            return Err(format!("env: {}", undeclared(&name)));
        }
        // `deploy-${{ inputs.environment }}`: one deploy per environment
        // (card_b06309f3cefb). Read here, as text, because the group is a key
        // the pipeline is serialized on, not a string a job expands.
        if let Some(concurrency) = &mut self.concurrency {
            concurrency.group = context_in_text(&concurrency.group, "inputs.", literal)
                .map_err(|error| format!("concurrency.group: {error}"))?;
            if let Some(expression) = concurrency.cancel_expression() {
                *expression = context_in_condition(expression, "inputs.", literal)
                    .map_err(|error| format!("concurrency.cancel-in-progress: {error}"))?;
            }
        }
        let mut jobs = self.jobs.iter_mut().collect::<Vec<_>>();
        jobs.sort_by_key(|(name, _)| *name);
        for (job_name, job) in jobs {
            let at = |error: String| format!("jobs.{job_name}: {error}");
            if let Some(condition) = &mut job.condition {
                *condition = context_in_condition(condition, "inputs.", literal).map_err(at)?;
            }
            job.rewrite_for_its_turn(|body| {
                context_in_expression(body, "inputs.", &mut { literal })
            })
            .map_err(at)?;
            // A number or a boolean of the call is one in the matrix too, where a
            // variable of the job would make it a text.
            for matrix in job
                .strategy
                .iter_mut()
                .filter_map(|strategy| strategy.matrix.as_mut())
            {
                matrix.type_values(|text| {
                    let name = context_member(whole_expression(text)?, "inputs")?;
                    match input_given(values, &find(name)?)?.1 {
                        GiteaInputValue::Boolean(value) => Some((*value).into()),
                        GiteaInputValue::Number(value) => Some(value.clone().into()),
                        GiteaInputValue::String(_) => None,
                    }
                });
            }
            for expression in matrix_expressions(job) {
                *expression = context_in_expression(expression, "inputs.", &mut { literal })
                    .map_err(|error| at(format!("strategy.matrix {error}")))?;
            }
            for step in &mut job.steps {
                if let Some(condition) = &mut step.condition {
                    *condition = context_in_condition(condition, "inputs.", literal).map_err(at)?;
                }
            }
            for step in &mut job.steps {
                if step.uses.as_deref().is_some_and(is_cache) {
                    for text in step.with.values_mut() {
                        if workflow_expressions(text)
                            .iter()
                            .any(|expr| expr.contains("inputs.") && !supported_run_expression(expr))
                        {
                            *text = context_in_text(text, "inputs.", literal).map_err(at)?;
                        }
                    }
                }
            }
            if let Some(name) = job_texts(job)
                .into_iter()
                .map(String::as_str)
                .chain(job_fields(job))
                .flat_map(input_references)
                .find(|name| find(name).is_none())
            {
                return Err(at(undeclared(&name)));
            }
        }
        Ok(())
    }

    /// Read `github.event.inputs.*` — the `workflow_dispatch` inputs of the
    /// run, as text: `'true'`, not `true`, as GitHub's event payload carries
    /// them, and `''` for a run that was not dispatched. A name
    /// `workflow_dispatch` does not declare is refused, wherever it is read.
    ///
    /// In every job's and step's `if:` and in `concurrency:` the value is
    /// written in as a literal. A text field a job expands — `run:`, `env:`,
    /// `with:` and the rest of [`job_texts`] — reads it the way it reads
    /// `inputs.*`, from a job variable ([`event_input_environment_name`]) that
    /// is installed here on every job of a workflow reading one
    /// (card_71a3e7424faa). The variable is marked as an input
    /// ([`GiteaJob::input_variables`]), so a `${NAME}` in its value stays text;
    /// a value holding `${{` never gets here (`resolve_dispatch_inputs`).
    ///
    /// Run after the reusable workflows and actions are expanded: a job they
    /// bring reads the event of the run it is part of, which is this file's.
    pub(crate) fn resolve_event_inputs(&mut self, event: &str) -> std::result::Result<(), String> {
        let declared = self.declared_input_names(&["workflow_dispatch"]);
        let dispatched = event == rg_core::ci::WORKFLOW_DISPATCH_EVENT;
        let values = &self.resolved_inputs;
        let find = |name: &str| {
            declared
                .iter()
                .find(|declared| declared.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    format!(
                        "reads github.event.inputs.{name}, which workflow_dispatch does not \
                         declare"
                    )
                })
        };
        let text = |declared: &str| {
            input_given(values, declared)
                .filter(|_| dispatched)
                .map(|(_, value)| value.as_string())
                .unwrap_or_default()
        };
        let budget = &self.budget;
        let literal = |name: &str| -> std::result::Result<String, String> {
            let value = condition_literal(&text(find(name)?));
            budget.text(value.len())?;
            Ok(value)
        };
        if let Some(concurrency) = &mut self.concurrency {
            concurrency.group =
                context_in_text(&concurrency.group, "github.event.inputs.", literal)
                    .map_err(|error| format!("concurrency.group: {error}"))?;
            if let Some(expression) = concurrency.cancel_expression() {
                *expression = context_in_condition(expression, "github.event.inputs.", literal)
                    .map_err(|error| format!("concurrency.cancel-in-progress: {error}"))?;
            }
        }
        let mut read_in_text = false;
        for name in self
            .env
            .values()
            .flat_map(|text| context_references(text, "github.event.inputs"))
        {
            find(&name).map_err(|error| format!("env: {error}"))?;
            read_in_text = true;
        }
        let mut jobs = self.jobs.iter_mut().collect::<Vec<_>>();
        jobs.sort_by_key(|(name, _)| *name);
        for (job_name, job) in jobs {
            let at = |error: String| format!("jobs.{job_name}: {error}");
            let conditions = job
                .condition
                .iter_mut()
                .chain(
                    job.steps
                        .iter_mut()
                        .filter_map(|step| step.condition.as_mut()),
                )
                .chain(
                    job.calls
                        .iter_mut()
                        .filter_map(|call| call.condition.as_mut()),
                );
            for condition in conditions {
                *condition =
                    context_in_condition(condition, "github.event.inputs.", literal).map_err(at)?;
            }
            job.rewrite_for_its_turn(|body| {
                context_in_expression(body, "github.event.inputs.", &mut { literal })
            })
            .map_err(at)?;
            for expression in matrix_expressions(job) {
                *expression =
                    context_in_expression(expression, "github.event.inputs.", &mut { literal })
                        .map_err(|error| at(format!("strategy.matrix {error}")))?;
            }
            for step in &mut job.steps {
                if step.uses.as_deref().is_some_and(is_cache) {
                    for text in step.with.values_mut() {
                        if workflow_expressions(text).iter().any(|expr| {
                            expr.contains("github.event.inputs.") && !supported_run_expression(expr)
                        }) {
                            *text = context_in_text(text, "github.event.inputs.", literal)
                                .map_err(at)?;
                        }
                    }
                }
            }
            for name in job_texts(job)
                .into_iter()
                .map(String::as_str)
                .chain(job_fields(job))
                .flat_map(|text| context_references(text, "github.event.inputs"))
            {
                find(&name).map_err(at)?;
                read_in_text = true;
            }
        }
        if !read_in_text {
            return Ok(());
        }
        let installed = declared
            .iter()
            .map(|name| (event_input_environment_name(name), text(name)))
            .collect::<Vec<_>>();
        for (job_name, job) in &mut self.jobs {
            for (name, value) in &installed {
                job.install_input(&self.budget, name, value)
                    .map_err(|reason| format!("jobs.{job_name}: {reason}"))?;
            }
        }
        Ok(())
    }
}

/// A text of the workflow, in the pieces its expressions cut it into. Every
/// `env.*` is already what the variable holds, but for one that holds an input
/// ([`JobEnv::inputs`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum TextPart {
    Text(String),
    /// What stood between `${{` and `}}`.
    Expression(String),
    /// An `env.*` that a step may have written by the time it is read, and what
    /// it is otherwise. Only [`JobEnv::parts_to_read_again`] has one.
    Env {
        name: String,
        declared: Vec<TextPart>,
    },
}

/// `parts` with the workflow's word for every `env.*`.
fn as_declared(parts: Vec<TextPart>) -> Vec<TextPart> {
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            TextPart::Env { declared, .. } => out.extend(as_declared(declared)),
            part => out.push(part),
        }
    }
    out
}

/// Whether the `env:` of a step covers the variable `name` of its job, for a
/// `${NAME}` the runner fills in: no other name can be read past it.
fn covered(name: &str, step_env: Option<&HashMap<String, String>>) -> bool {
    step_env.is_some_and(|env| env.contains_key(name))
        && !name.starts_with(|ch: char| ch.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| matches!(byte, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
}

/// The variables a step has only for its script, each with the one it is given
/// from: for a variable of the job that `parts` read and the step's own `env:`
/// covers, and for a value of the run that has the name of a secret.
fn given_variables(
    parts: &[TextPart],
    step_env: &HashMap<String, String>,
    secrets: &BTreeSet<String>,
    found: &mut BTreeMap<String, String>,
) {
    for part in parts {
        match part {
            TextPart::Text(_) => {}
            TextPart::Expression(key) => {
                let Some(name) = variable_beside(key, secrets) else {
                    continue;
                };
                if read_beside(&name).is_some() {
                    found.insert(name.clone(), name);
                } else if covered(&name, Some(step_env)) {
                    found.insert(given_in(&name), name);
                }
            }
            TextPart::Env { declared, .. } => given_variables(declared, step_env, secrets, found),
        }
    }
}

/// `parts` as the runner is handed them, and as [`script_for`] writes them. In a
/// script, `step_env` is what its shell reads before the job's variables.
fn text_pieces(
    parts: &[TextPart],
    step_env: Option<&HashMap<String, String>>,
    secrets: &BTreeSet<String>,
) -> Vec<TextPiece> {
    parts
        .iter()
        .map(|part| match part {
            TextPart::Text(text) => TextPiece::Text(text.clone()),
            TextPart::Expression(key) => match variable_beside(key, secrets) {
                Some(name) => TextPiece::Variable {
                    name: if covered(&name, step_env) {
                        given_in(&name)
                    } else {
                        name
                    },
                    expression: key.clone(),
                    value: None,
                },
                None => TextPiece::Runtime(key.clone()),
            },
            TextPart::Env { name, declared } => TextPiece::Env {
                name: name.clone(),
                declared: text_pieces(declared, step_env, secrets),
            },
        })
        .collect()
}

/// Where a text being cut into parts was written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextFrom {
    Field,
    StepEnv,
    JobEnv,
}

/// What `${{ env.* }}` of one job reads: its `env:` over the workflow's over
/// its container's, as they are written, each `env.*` among them resolved.
struct JobEnv<'a> {
    /// The variables that hold an input ([`GiteaJob::input_variables`]).
    /// `env.*` of one reads the variable, as `inputs.*` does, and never writes
    /// its text in among the workflow's own, where a `${NAME}` in it would be
    /// a reference.
    inputs: &'a BTreeSet<String>,
    values: HashMap<String, String>,
    /// The secrets the job names ([`GiteaWorkflow::job_secrets`]).
    secrets: BTreeSet<String>,
    /// The workflow's. A text it has no room for is left out: whoever hands the
    /// workflow on asks [`Budget::check`].
    budget: Budget,
}

/// Where an expression's value comes from when a workflow is read, for one
/// decided before any job has started.
#[derive(Clone, Copy)]
enum Known<'a> {
    Run(&'a WorkflowContext),
    /// Only whether there is a value at all: what a workflow is checked with.
    AnyRun,
}

/// How many `env:` entries may stand between a variable and the text it reads,
/// and how much text they may make. GitHub has no `env.*` in the `env:` of a
/// workflow or a job at all.
const MAX_ENV_DEPTH: usize = 16;
const MAX_ENV_TEXT: usize = 1024 * 1024;

/// What a value read by a text takes off the [`Budget`] beside its bytes: two
/// maps that read an empty variable a thousand times each make a million parts.
const PART_COST: usize = 128;

impl<'a> JobEnv<'a> {
    fn of(workflow: &GiteaWorkflow, job: &'a GiteaJob) -> std::result::Result<Self, String> {
        let nothing = HashMap::new();
        let layers = [
            &job.env,
            &workflow.env,
            job.container.as_ref().map_or(&nothing, |container| {
                // Destructured exhaustively on purpose, the same device the
                // trigger match uses: a field added to `GiteaContainer` stops
                // compiling here until somebody decides whether it is honoured
                // or refused by name. That decision not being forced is how
                // `options` and `env` came to be deserialized and read by
                // nothing (card_e949057aaa0d).
                //
                // `image` is read in `to_ci_config`; `options` cannot be
                // honoured and is refused in `validate_supported_actions`. The
                // runner turns a job's variables into the container's
                // environment (`docker run -e KEY`), which is what
                // `container.env` means.
                let GiteaContainer {
                    image: _,
                    options: _,
                    env,
                } = container;
                env
            }),
        ];
        let mut resolver = EnvResolver {
            layers,
            inputs: &job.input_variables,
            resolved: HashMap::new(),
            left: MAX_ENV_TEXT,
        };
        let mut values = HashMap::new();
        // In order, so that a map at fault is refused for the same name each
        // time.
        let names = layers
            .iter()
            .flat_map(|layer| layer.keys())
            .collect::<BTreeSet<_>>();
        for name in names {
            let (value, _) = resolver.read(name, 0, 0)?;
            values.insert(name.clone(), value);
        }
        Ok(Self {
            inputs: &job.input_variables,
            values,
            secrets: workflow.job_secrets(job),
            budget: workflow.budget.clone(),
        })
    }

    /// [`Self::of`] a workflow that passed [`expressions_without_a_value`], which is
    /// every one that is translated; the maps as they are written otherwise.
    fn of_checked(workflow: &GiteaWorkflow, job: &'a GiteaJob) -> Self {
        Self::of(workflow, job).unwrap_or_else(|_| {
            let container = job.container.iter().flat_map(|container| &container.env);
            Self {
                inputs: &job.input_variables,
                values: container
                    .chain(&workflow.env)
                    .chain(&job.env)
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
                secrets: workflow.job_secrets(job),
                budget: workflow.budget.clone(),
            }
        })
    }

    /// The name the variable `name` of `job` is stored under: an input with the
    /// name of a secret has another ([`variable_beside`]).
    fn variable_of_input(&self, job: &GiteaJob, name: &str) -> String {
        if job.installed_inputs.contains(name) && self.secrets.contains(name) {
            beside_a_secret(name)
        } else {
            name.to_owned()
        }
    }

    /// `text` in parts. `step_env` is the `env:` of the step it belongs to;
    /// the values of that map itself are read with `None`.
    ///
    /// `opened` gives what an `env:` holds as the text it is, for a reader that
    /// fills no reference in: a script, a name, a condition.
    fn parts(
        &self,
        text: &str,
        step_env: Option<&HashMap<String, String>>,
        opened: bool,
    ) -> Vec<TextPart> {
        as_declared(self.parts_to_read_again(text, step_env, opened))
    }

    /// [`Self::parts`] with every `env.*` of the job marked as one.
    fn parts_to_read_again(
        &self,
        text: &str,
        step_env: Option<&HashMap<String, String>>,
        opened: bool,
    ) -> Vec<TextPart> {
        let mut parts = Vec::new();
        self.read_parts(text, step_env, TextFrom::Field, opened, &mut parts);
        parts
    }

    /// The fields of `step` that read a variable of the job, for the runner to
    /// read again after the steps before it. `None` when no field does. An
    /// expression of another context is a variable too in a script a shell reads,
    /// and the runner reads it past what a step wrote under that name; any other
    /// field has it filled in by the runner, which knows both.
    fn reads_env(
        &self,
        step: &GiteaStep,
        run: Option<&str>,
        shell: Option<&str>,
        working_directory: Option<&str>,
    ) -> Option<EnvReads> {
        // Only a script is read by a process that has the step's `env:`.
        let pieces = |text: &str, step_env: Option<&HashMap<String, String>>| {
            let parts = self.parts_to_read_again(text, step_env, false);
            let pieces = text_pieces(&parts, None, &self.secrets);
            Some(pieces).filter(|pieces| rg_process::step_text::reads_env(pieces, &|_| true))
        };
        let script = |run: &str| {
            let parts = self.parts_to_read_again(run, Some(&step.env), true);
            text_pieces(&parts, Some(&step.env), &self.secrets)
        };
        let may_be_written = |name: &str| !rg_process::ci_steps::reserved_for_the_runner(name);
        let reads = EnvReads {
            run: run
                .map(script)
                .filter(|pieces| {
                    rg_process::step_text::reads_env(pieces, &|_| true)
                        || (reads_variables(shell)
                            && rg_process::step_text::reads_variable(pieces, &may_be_written))
                })
                .unwrap_or_default(),
            env: step
                .env
                .iter()
                .filter_map(|(name, value)| Some((name.clone(), pieces(value, None)?)))
                .collect(),
            working_directory: working_directory
                .and_then(|directory| pieces(directory, Some(&step.env)))
                .unwrap_or_default(),
        };
        (!reads.is_empty()).then_some(reads)
    }

    /// The value of a variable of [`Self::values`] in parts.
    fn value_parts(&self, value: &str, opened: bool) -> Vec<TextPart> {
        let mut parts = Vec::new();
        self.read_parts(value, None, TextFrom::JobEnv, opened, &mut parts);
        parts
    }

    fn read_parts(
        &self,
        text: &str,
        step_env: Option<&HashMap<String, String>>,
        from: TextFrom,
        opened: bool,
        parts: &mut Vec<TextPart>,
    ) {
        // The value of a variable is written here once more, and what it reads
        // in turn is taken off as it is read.
        if from != TextFrom::Field && self.budget.text(PART_COST + text.len()).is_err() {
            return;
        }
        // Only what an `env:` holds is sealed.
        let literal = |text: &str| {
            TextPart::Text(if opened && from != TextFrom::Field {
                crate::open_text(text)
            } else {
                text.to_owned()
            })
        };
        let mut rest = text;
        while let Some(open) = rest.find("${{") {
            let after = &rest[open + 3..];
            let Some(close) = end_of_expression(after) else {
                break;
            };
            if open > 0 {
                parts.push(literal(&rest[..open]));
            }
            let key = after[..close].trim();
            rest = &after[close + 2..];
            let of_the_step = context_member(key, "env").and_then(|name| step_env?.get(name));
            if let Some(value) = of_the_step {
                self.read_parts(value, None, TextFrom::StepEnv, opened, parts);
                continue;
            }
            // `values` has every `env.*` of its own resolved but an input's.
            let Some(name) = context_member(key, "env").filter(|_| from != TextFrom::JobEnv) else {
                parts.push(TextPart::Expression(key.to_owned()));
                continue;
            };
            let mut declared = Vec::new();
            if self.inputs.contains(name) {
                declared.push(TextPart::Expression(key.to_owned()));
            } else if let Some(value) = self.values.get(name) {
                self.read_parts(value, None, TextFrom::JobEnv, opened, &mut declared);
            }
            parts.push(TextPart::Env {
                name: name.to_owned(),
                declared,
            });
        }
        if !rest.is_empty() {
            parts.push(literal(rest));
        }
    }

    /// `text` with each expression written as the reference its reader fills
    /// in ([`variable_read_by`]); `steps.*` and `needs.*` stay as they are, for
    /// the runner to fill in between steps.
    fn substitute(
        &self,
        text: &str,
        step_env: Option<&HashMap<String, String>>,
        opened: bool,
    ) -> String {
        references(&self.parts(text, step_env, opened), &self.secrets)
    }

    /// [`Self::substitute`] of a field in which no `${NAME}` is a reference but
    /// those its `env.*` hold: its own text, a `vars.*` written into it included,
    /// is sealed.
    fn substitute_in_text(&self, text: &str) -> String {
        let mut parts = self.parts_to_read_again(text, None, false);
        for part in &mut parts {
            if let TextPart::Text(text) = part {
                *text = rg_process::ci_steps::seal_placeholders(text);
            }
        }
        references(&parts, &self.secrets)
    }

    /// `text` with its `env.*` alone replaced, by the text the variables hold,
    /// every other expression left in place — for a field compiled into an
    /// [`ActionTemplate`] afterwards, whose other expressions have a value only
    /// per matrix variant. The `${MATRIX_OS}` a reader of variables gets would
    /// stay in such a field: no shell ever reads it.
    fn in_text(&self, text: &str, step_env: &HashMap<String, String>) -> String {
        self.parts(text, Some(step_env), true)
            .into_iter()
            .map(|part| match part {
                TextPart::Text(text) => text,
                TextPart::Expression(key) => match context_member(&key, "env") {
                    Some(name) => {
                        let value = self.values.get(name).cloned();
                        value
                            .and_then(|value| self.budget.fits(value))
                            .unwrap_or_default()
                    }
                    None => format!("${{{{ {key} }}}}"),
                },
                part => references(&[part], &self.secrets),
            })
            .collect()
    }

    /// The value `text` has before any job starts, or the expressions in it
    /// that have none by then.
    fn known_text(
        &self,
        text: &str,
        step_env: Option<&HashMap<String, String>>,
        known: Known<'_>,
    ) -> std::result::Result<String, BTreeSet<String>> {
        self.known_parts(self.parts(text, step_env, true), known, 0)
    }

    fn known_parts(
        &self,
        parts: Vec<TextPart>,
        known: Known<'_>,
        depth: usize,
    ) -> std::result::Result<String, BTreeSet<String>> {
        let mut out = String::new();
        let mut unknown = BTreeSet::new();
        for part in parts {
            match part {
                TextPart::Text(text) => out.push_str(&text),
                TextPart::Expression(key) => match self.known_value(&key, known, depth) {
                    Ok(value) => out.push_str(&self.budget.fits(value).unwrap_or_default()),
                    Err(keys) => unknown.extend(keys),
                },
                TextPart::Env { declared, .. } => match self.known_parts(declared, known, depth) {
                    Ok(value) => out.push_str(&value),
                    Err(keys) => unknown.extend(keys),
                },
            }
        }
        if unknown.is_empty() {
            Ok(out)
        } else {
            Err(unknown)
        }
    }

    fn known_value(
        &self,
        key: &str,
        known: Known<'_>,
        depth: usize,
    ) -> std::result::Result<String, BTreeSet<String>> {
        if GITHUB_RUN_EXPRESSIONS
            .iter()
            .any(|(supported, _)| key == *supported)
        {
            return Ok(match known {
                Known::Run(ctx) => actions_condition_context(ctx, &HashMap::new())
                    .remove(key)
                    .unwrap_or_default(),
                Known::AnyRun => String::new(),
            });
        }
        let reads_an_input = ["env", "inputs", "github.event.inputs"]
            .iter()
            .any(|context| context_member(key, context).is_some());
        let variable = variable_read_by(key).filter(|_| reads_an_input && depth < MAX_ENV_DEPTH);
        let Some(variable) = variable else {
            return Err(BTreeSet::from([key.to_owned()]));
        };
        let value = self
            .values
            .get(&variable)
            .map(String::as_str)
            .unwrap_or_default();
        if self.inputs.contains(&variable) {
            return Ok(value.to_owned());
        }
        // An input a call passed on as an expression of its own.
        self.known_parts(self.value_parts(value, true), known, depth + 1)
    }

    /// Whether the `if:` of a built-in action reads what only the runner has:
    /// what a needed job or an earlier step left — a variable a step may have
    /// written to `$GITHUB_ENV` included. `earlier` are the steps before it.
    fn waits_for_the_steps(
        &self,
        step: &GiteaStep,
        earlier: &[rg_process::ci_steps::StepSpec],
    ) -> bool {
        let is_runtime = |key: &String| is_runtime_name(key);
        let condition = step.condition.as_deref().unwrap_or_default();
        let mut names = names_in_condition(condition);
        if names.iter().any(is_runtime)
            || self
                .unknown_in_condition(condition, Some(&step.env))
                .iter()
                .any(|(_, unknown)| unknown.iter().any(is_runtime))
        {
            return true;
        }
        // What the action's own `env:` says is what it is; what that reads of
        // the job's variables may be a step's.
        for name in std::mem::take(&mut names) {
            match context_member(&name, "env").and_then(|name| step.env.get(name)) {
                Some(value) => names.extend(workflow_expressions(value)),
                None => names.push(name),
            }
        }
        let writes_variables = earlier
            .iter()
            .any(|step| step.action.is_some() || step.run.contains("GITHUB_ENV"));
        !earlier.is_empty()
            && names
                .iter()
                .filter_map(|name| context_member(name, "env"))
                .any(|name| writes_variables || !self.values.contains_key(name))
    }

    /// Whether a cache or an artifact reads, in its `if:` or its `with:`, what the
    /// variant cannot be sure of: a variable of the job, which any of the
    /// `earlier` steps may have written — a script it runs may, and the workflow
    /// says nothing of it — or one that takes what a step or a needed job left.
    fn reads_what_a_step_may_write(
        &self,
        step: &GiteaStep,
        earlier: &[rg_process::ci_steps::StepSpec],
    ) -> bool {
        if !answered_for_each_variant(step) {
            return false;
        }
        let waits = |text: &str| {
            workflow_expressions(text)
                .iter()
                .any(|key| rg_process::ci_steps::RuntimeKey::parse(key).is_some())
        };
        let is_open = |expression: &String| {
            context_member(expression, "env").is_some_and(|name| {
                !earlier.is_empty() || self.values.get(name).is_some_and(|value| waits(value))
            })
        };
        let condition = step.condition.as_deref().unwrap_or_default();
        let fields = ["key", "restore-keys", "name", "pattern", "path"]
            .into_iter()
            .filter_map(|field| step.with.get(field));
        let reads_one = names_in_condition(condition)
            .into_iter()
            .chain(fields.flat_map(|field| workflow_expressions(field)))
            .any(|name| {
                // What the action's own `env:` says is what it is.
                match context_member(&name, "env").and_then(|name| step.env.get(name)) {
                    Some(value) => waits(value) || workflow_expressions(value).iter().any(is_open),
                    None => is_open(&name),
                }
            });
        let shell_variable = !earlier.is_empty()
            && is_cache(step.uses.as_deref().unwrap_or_default())
            && step
                .with
                .get("key")
                .is_some_and(|key| self.reads_a_shell_variable(key));
        reads_one || shell_variable
    }

    /// Whether a cache key spells a variable as a shell does, `$NAME`.
    fn reads_a_shell_variable(&self, key: &str) -> bool {
        self.parts(key, None, false).iter().any(|part| match part {
            TextPart::Text(text) => text.contains('$'),
            _ => false,
        })
    }

    /// `step`, a cache or an artifact, as the runner fills it in where it
    /// stands. Unlike in a script, every `env.*` of the job stays an expression.
    fn at_run_time(&self, step: &GiteaStep, answered_before: bool) -> AtRunTime {
        let written = |text: &str, step_env: Option<&HashMap<String, String>>, opened: bool| {
            let read = step_env
                .into_iter()
                .flat_map(HashMap::values)
                .map(String::as_str)
                .chain([text])
                .flat_map(workflow_expressions)
                .filter_map(|name| Some(context_member(&name, "env")?.to_owned()))
                .collect();
            let unread = JobEnv {
                inputs: &read,
                values: HashMap::new(),
                secrets: Default::default(),
                budget: self.budget.clone(),
            };
            unread
                .parts(text, step_env, opened)
                .into_iter()
                .map(|part| match part {
                    // A key is filled in as a shell's text would be.
                    TextPart::Text(text) if opened => {
                        rg_process::ci_steps::seal_placeholders(&text)
                    }
                    TextPart::Text(text) => text,
                    TextPart::Expression(key) if context_member(&key, "env").is_some() => {
                        format!("${{{{ {key} }}}}")
                    }
                    expression => references(&[expression], &self.secrets),
                })
                .collect::<String>()
        };
        let field = |name: &str, opened: bool| {
            let text = step.with.get(name)?;
            Some(written(text, Some(&step.env), opened))
        };
        let cache = step.uses.as_deref().is_some_and(is_cache);
        let upload = step.uses.as_deref().is_some_and(is_upload);
        let download = step.uses.as_deref().is_some_and(is_download);
        let paths = if download {
            Vec::new()
        } else {
            let raw_path = step
                .with
                .get("path")
                .map(String::as_str)
                .unwrap_or_default();
            raw_path
                .lines()
                .map(|line| {
                    let line = if upload || cache {
                        strip_github_workspace_prefix(line)
                    } else {
                        line.trim().to_owned()
                    };
                    written(&line, Some(&step.env), true)
                })
                .filter(|path| !path.is_empty())
                .collect()
        };
        AtRunTime {
            env: step
                .env
                .iter()
                .map(|(name, value)| (name.clone(), written(value, None, false)))
                .collect(),
            name: if cache {
                field("key", false).unwrap_or_default()
            } else if download {
                String::new()
            } else {
                field("name", true).unwrap_or_else(|| DEFAULT_ARTIFACT_NAME.to_owned())
            },
            paths,
            answered_before,
        }
    }

    /// Encode `actions/download-artifact` inputs for the runner, preserving
    /// `${{ env.* }}` and converting matrix/github/inputs into placeholders.
    fn download_action_spec(&self, step: &GiteaStep) -> DownloadActionSpec {
        let written = |text: &str| {
            let read = step
                .env
                .values()
                .map(String::as_str)
                .chain([text])
                .flat_map(workflow_expressions)
                .filter_map(|name| Some(context_member(&name, "env")?.to_owned()))
                .collect();
            let unread = JobEnv {
                inputs: &read,
                values: HashMap::new(),
                secrets: Default::default(),
                budget: self.budget.clone(),
            };
            unread
                .parts(text, Some(&step.env), true)
                .into_iter()
                .map(|part| match part {
                    TextPart::Text(text) => rg_process::ci_steps::seal_placeholders(&text),
                    TextPart::Expression(key) if context_member(&key, "env").is_some() => {
                        format!("${{{{ {key} }}}}")
                    }
                    expression => references(&[expression], &self.secrets),
                })
                .collect::<String>()
        };
        let name = step
            .with
            .get("name")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(written);
        let pattern = step
            .with
            .get("pattern")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(written);
        let path = step
            .with
            .get("path")
            .map(|v| strip_github_workspace_prefix(v))
            .map(|v| written(&v))
            .unwrap_or_else(|| ".".to_owned());
        let merge = step
            .with
            .get("merge-multiple")
            .and_then(|v| parse_bool_action_input("merge-multiple", v).ok())
            .unwrap_or(false);
        DownloadActionSpec {
            name,
            pattern,
            path,
            merge,
        }
    }

    /// Encode `actions/cache`, `actions/cache/restore`, or `actions/cache/save`
    /// inputs for runner protocol 12, preserving `${{ env.* }}`, `${{ steps.* }}`,
    /// `${{ needs.* }}`, `${{ runner.os }}`, and `${{ hashFiles(...) }}`.
    fn cache_action_spec(&self, step: &GiteaStep, uses: &str) -> CacheActionSpec {
        let written = |text: &str, opened: bool| {
            let read = step
                .env
                .values()
                .map(String::as_str)
                .chain([text])
                .flat_map(workflow_expressions)
                .filter_map(|name| Some(context_member(&name, "env")?.to_owned()))
                .collect();
            let unread = JobEnv {
                inputs: &read,
                values: HashMap::new(),
                secrets: Default::default(),
                budget: self.budget.clone(),
            };
            unread
                .parts(text, Some(&step.env), opened)
                .into_iter()
                .map(|part| match part {
                    TextPart::Text(text) if opened => {
                        rg_process::ci_steps::seal_placeholders(&text)
                    }
                    TextPart::Text(text) => text,
                    TextPart::Expression(key)
                        if context_member(&key, "env").is_some()
                            || key.eq_ignore_ascii_case("runner.os")
                            || !supported_run_expression(&key) =>
                    {
                        format!("${{{{ {key} }}}}")
                    }
                    expression => references(&[expression], &self.secrets),
                })
                .collect::<String>()
        };
        let key = step
            .with
            .get("key")
            .map(|v| written(v.trim(), false))
            .unwrap_or_default();
        let paths: Vec<String> = step
            .with
            .get("path")
            .map(String::as_str)
            .unwrap_or_default()
            .lines()
            .map(strip_github_workspace_prefix)
            .filter(|line| !line.is_empty())
            .map(|line| written(&line, true))
            .collect();
        if is_cache_save(uses) {
            return CacheActionSpec::Save { key, paths };
        }
        let restore_keys: Vec<String> = step
            .with
            .get("restore-keys")
            .map(String::as_str)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| written(line, false))
            .collect();
        let fail_on_cache_miss = step
            .with
            .get("fail-on-cache-miss")
            .and_then(|v| parse_bool_action_input("fail-on-cache-miss", v).ok())
            .unwrap_or(false);
        let lookup_only = step
            .with
            .get("lookup-only")
            .and_then(|v| parse_bool_action_input("lookup-only", v).ok())
            .unwrap_or(false);
        CacheActionSpec::Restore {
            key,
            restore_keys,
            paths,
            save_on_success: is_cache_combined(uses),
            fail_on_cache_miss,
            lookup_only,
        }
    }

    /// The variables a condition reads that have no value before the job
    /// starts, each with the expressions its value waits for.
    fn unknown_in_condition(
        &self,
        condition: &str,
        step_env: Option<&HashMap<String, String>>,
    ) -> Vec<(String, BTreeSet<String>)> {
        names_in_condition(condition)
            .into_iter()
            .filter(|name| context_member(name, "env").is_some())
            .filter_map(|name| {
                let text = format!("${{{{ {name} }}}}");
                let unknown = self.known_text(&text, step_env, Known::AnyRun).err()?;
                Some((name, unknown))
            })
            .collect()
    }
}

/// Resolves the `env.*` in the `env:` maps around one job.
struct EnvResolver<'a> {
    /// The nearest first. A variable that names itself reads the one it
    /// covers: `PATH: /opt:${{ env.PATH }}`.
    layers: [&'a HashMap<String, String>; 3],
    inputs: &'a BTreeSet<String>,
    /// Each with how many variables stand between it and the text it reads.
    resolved: HashMap<(usize, String), (String, usize)>,
    left: usize,
}

impl EnvResolver<'_> {
    /// What `name` holds, looked for from layer `from` on — nothing when no map
    /// there sets it — and how many variables it is read through.
    fn read(
        &mut self,
        name: &str,
        from: usize,
        depth: usize,
    ) -> std::result::Result<(String, usize), String> {
        let layers = self.layers;
        let found = layers
            .iter()
            .enumerate()
            .skip(from)
            .find_map(|(layer, values)| Some((layer, values.get(name)?.as_str())));
        let Some((layer, value)) = found else {
            return Ok(Default::default());
        };
        if !value.contains("env.") || self.inputs.contains(name) {
            return Ok((value.to_owned(), 0));
        }
        let at = (layer, name.to_owned());
        if let Some(resolved) = self.resolved.get(&at) {
            return Ok(resolved.clone());
        }
        let too_deep = || {
            format!(
                "env.{name} reads itself through other variables, or through more than \
                 {MAX_ENV_DEPTH} of them"
            )
        };
        if depth > MAX_ENV_DEPTH {
            return Err(too_deep());
        }
        let mut through = 0;
        let resolved = map_expression_groups(value, |body| {
            let read = context_member(body, "env").filter(|read| !self.inputs.contains(*read));
            let Some(read) = read else {
                return Ok(format!("${{{{ {body} }}}}"));
            };
            let from = if read == name { layer + 1 } else { 0 };
            let (text, further) = self.read(read, from, depth + 1)?;
            through = through.max(further + 1);
            self.left = self.left.checked_sub(text.len()).ok_or_else(|| {
                format!("env.{name} is longer than {MAX_ENV_TEXT} bytes once its `env.*` is read")
            })?;
            Ok(text)
        })?;
        // A variable already resolved ends the walk above short of the limit.
        if through > MAX_ENV_DEPTH {
            return Err(too_deep());
        }
        self.resolved.insert(at, (resolved.clone(), through));
        Ok((resolved, through))
    }
}

/// The variable of a job that holds what an expression reads; `None` for one
/// no variable holds: `steps.*`, `needs.*`, and any this engine has no value
/// for.
pub(crate) fn variable_read_by(key: &str) -> Option<String> {
    if rg_process::ci_steps::RuntimeKey::parse(key).is_some() {
        return None;
    }
    if let Some(variable) = github_variable(key) {
        return Some(variable.to_owned());
    }
    context_member(key, "env")
        .or_else(|| context_member(key, "secrets"))
        .map(str::to_owned)
        .or_else(|| {
            context_member(key, "matrix")
                .map(|name| format!("MATRIX_{}", name.to_ascii_uppercase().replace('-', "_")))
        })
        .or_else(|| context_member(key, "github.event.inputs").map(event_input_environment_name))
        .or_else(|| {
            context_member(key, "inputs")
                .map(|name| format!("INPUT_{}", name.to_ascii_uppercase().replace('-', "_")))
        })
}

/// What stands before the name of a variable in [`beside_a_secret`]. No variable
/// a step covers begins with a digit ([`covered`]), so none is given as one.
const BESIDE: &str = "0_";

/// The variable that holds a value of the run — an input, a value of the matrix —
/// in a job that names a secret called `name`, which is the variable the value is
/// read from otherwise. No runner is handed it as a variable of the job: the
/// server fills its value in wherever the job reads it (`crate::JobData`).
pub(crate) fn beside_a_secret(name: &str) -> String {
    given_in(&format!("{BESIDE}{name}"))
}

/// The `name` of a variable that is [`beside_a_secret`].
pub(crate) fn read_beside(variable: &str) -> Option<&str> {
    variable.strip_prefix(GIVEN)?.strip_prefix(BESIDE)
}

/// [`variable_read_by`] in a job that names `secrets`: `matrix.db` and
/// `secrets.MATRIX_DB` are two values there.
fn variable_beside(key: &str, secrets: &BTreeSet<String>) -> Option<String> {
    let name = variable_read_by(key)?;
    let is_a_value = context_member(key, "secrets").is_none() && github_variable(key).is_none();
    Some(if is_a_value && secrets.contains(&name) {
        beside_a_secret(&name)
    } else {
        name
    })
}

/// The runner's variable a `github.*` expression reads.
pub(crate) fn github_variable(key: &str) -> Option<&'static str> {
    GITHUB_RUN_EXPRESSIONS
        .iter()
        .find(|(supported, _)| key == *supported)
        .and_then(|(_, reference)| reference.strip_prefix("${")?.strip_suffix('}'))
}

/// [`JobEnv::substitute`] of a text already in parts.
fn references(parts: &[TextPart], secrets: &BTreeSet<String>) -> String {
    let mut out = String::new();
    for part in parts {
        match part {
            TextPart::Text(text) => out.push_str(text),
            TextPart::Expression(key) => match variable_beside(key, secrets) {
                Some(variable) => {
                    out.push_str("${");
                    out.push_str(&variable);
                    out.push('}');
                }
                None => {
                    out.push_str("${{ ");
                    out.push_str(key);
                    out.push_str(" }}");
                }
            },
            TextPart::Env { declared, .. } => out.push_str(&references(declared, secrets)),
        }
    }
    out
}

/// A step's `run:` as it is stored: for a shell, with the references where that
/// shell reads them ([`rg_process::step_text::script`]); for any other program, and where a
/// shell reads none, with the expressions still in it, for
/// `create_variant_jobs` to write their values in — a Python script reads no
/// `${CI_REF_NAME}`.
///
/// `Err` is why there is no such script: a secret would be stored with it, or it
/// is too long.
///
/// `step_env` is the step's own `env:`: a variable of the job that it covers is
/// read from another ([`given_in`]).
fn script_for(
    parts: &[TextPart],
    step_env: &HashMap<String, String>,
    secrets: &BTreeSet<String>,
    shell: Option<&str>,
) -> std::result::Result<String, String> {
    use rg_process::step_text::{script, NothingRan};

    crate::budget::script(
        parts
            .iter()
            .map(|part| match part {
                TextPart::Text(text) | TextPart::Expression(text) => text.len(),
                TextPart::Env { .. } => 0,
            })
            .sum(),
    )?;
    let (script, _) = script(
        &text_pieces(parts, Some(step_env), secrets),
        reads_variables(shell),
        &NothingRan,
    );
    let secret = workflow_expressions(&script)
        .into_iter()
        .find(|key| context_member(key, "secrets").is_some());
    match secret {
        None => Ok(script),
        Some(secret) => Err(format!(
            "reads `{secret}` where {} reads no `${{NAME}}`, so the secret would be stored with \
             the script; hand it over in the step's `env:`",
            match shell {
                Some(shell) if !reads_variables(Some(shell)) => format!("`{shell}`"),
                _ => "a shell (a here-document with a quoted delimiter)".to_owned(),
            }
        )),
    }
}

/// Whether a stored `run:` still has an expression no runner fills in, for
/// `create_variant_jobs` to write its value in ([`script_for`]).
pub(crate) fn awaits_values(run: &str) -> bool {
    run.contains("${{")
        && workflow_expressions(run)
            .iter()
            .any(|key| rg_process::ci_steps::RuntimeKey::parse(key).is_none())
}

/// Whether a script of `shell` reads `${NAME}` as a variable. One that cannot
/// be parsed is refused elsewhere.
pub(crate) fn reads_variables(shell: Option<&str>) -> bool {
    !matches!(rg_process::ci_steps::Shell::parse(shell), Ok(shell) if !shell.reads_variables())
}

fn is_cache_combined(uses: &str) -> bool {
    uses.starts_with("actions/cache@")
}

fn is_cache_restore(uses: &str) -> bool {
    uses.starts_with("actions/cache/restore@")
}

fn is_cache_save(uses: &str) -> bool {
    uses.starts_with("actions/cache/save@")
}

fn is_cache(uses: &str) -> bool {
    is_cache_combined(uses) || is_cache_restore(uses) || is_cache_save(uses)
}

fn is_upload(uses: &str) -> bool {
    uses.starts_with("actions/upload-artifact@")
}

fn is_download(uses: &str) -> bool {
    uses.starts_with("actions/download-artifact@")
}

/// The `path:` lines of `actions/upload-artifact`, normalizing any leading
/// `${{ github.workspace }}` prefix and reading `env.*` as text.
fn artifact_path_lines(
    input: &str,
    env: &JobEnv<'_>,
    step_env: &HashMap<String, String>,
) -> Vec<String> {
    input
        .lines()
        .map(strip_github_workspace_prefix)
        .filter(|path| !path.is_empty())
        .map(|path| env.in_text(&path, step_env))
        .collect()
}

/// The `path:` lines of `actions/cache` / `actions/upload-artifact`, one path
/// per line, with `env.*` read as text ([`JobEnv::in_text`]); any other
/// expression is left for the per-variant rendering.
fn action_field_lines(
    input: &str,
    env: &JobEnv<'_>,
    step_env: &HashMap<String, String>,
) -> Vec<String> {
    input
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(|path| env.in_text(path, step_env))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// W20CI-R3: only what is in an expression is spelled another way, and all of it.
    #[test]
    fn the_names_in_the_expressions_of_a_text_are_spelled_one_way() {
        for (written, expected) in [
            (
                "a ${{ GitHub['Ref_Name'] }} b ${{Steps.Build['Outputs'].Ver}} Matrix.OS",
                "a ${{ github.ref_name }} b ${{steps.Build.outputs.Ver}} Matrix.OS",
            ),
            (
                "${{ Inputs.a == '}}' && Inputs.b }} {{ Matrix.OS }}",
                "${{ inputs.a == '}}' && inputs.b }} {{ Matrix.OS }}",
            ),
            (
                "${{ 'it''s }} Env.A' }}${{ Env.A }}",
                "${{ 'it''s }} Env.A' }}${{ env.A }}",
            ),
            ("echo ${{ Env.A } }", "echo ${{ Env.A } }"),
            ("no Env.A here }}", "no Env.A here }}"),
        ] {
            assert_eq!(with_names_spelled_one_way(written), expected);
        }
    }

    /// W10E-N5: a status function is one a condition calls, not one it quotes.
    #[test]
    fn a_built_in_action_is_refused_for_a_status_function_it_calls() {
        let workflow = |condition: &str| {
            format!(
                "on: push\njobs:\n  a:\n    steps:\n      - id: s\n        run: echo ok\n      - uses: actions/cache@v4\n        if: \"{condition}\"\n        with: {{ path: out, key: k }}\n"
            )
        };
        for (condition, refused) in [
            ("always()", true),
            ("Failure ( )", true),
            ("cancelled(\\t)", true),
            ("!cancelled()", true),
            ("success()", false),
            ("steps.s.outputs.mode == 'always()'", false),
            ("steps.s.outputs.mode != 'failure()' && success()", false),
        ] {
            let parsed = GiteaWorkflow::parse(&workflow(condition)).unwrap();
            let step = &parsed.jobs["a"].steps[1];
            let reason = unsupported_step_condition(step, step.condition.as_deref().unwrap());
            assert_eq!(reason.is_some(), refused, "{condition}: {reason:?}");
        }
    }

    /// card_14a03ae43d35: an expression in a script is its own value, also where
    /// the step's `env:` has a variable of the name it is read from. The
    /// step is given the value under another name, by reference: a secret is not
    /// stored with it.
    #[test]
    fn an_expression_is_not_read_from_the_variable_a_step_covers() {
        let config = GiteaWorkflow::parse(
            "on: push\njobs:\n  a:\n    steps:\n      - env:\n          TOKEN: Bearer ${{ secrets.TOKEN }}\n        run: echo \"${{ secrets.TOKEN }} ${{ secrets.OTHER }} ${{ env.TOKEN }} $TOKEN\"\n      - run: echo \"${{ secrets.TOKEN }}\"\n",
        )
        .unwrap()
        .to_ci_config(&test_context());
        let steps = config.jobs["a"].steps.as_ref().unwrap();
        assert_eq!(
            steps[0].run,
            "echo \"${PLOMBIR_GIT_GIVEN_TOKEN} ${OTHER} Bearer ${PLOMBIR_GIT_GIVEN_TOKEN} $TOKEN\""
        );
        let env = steps[0].env.clone().into_iter().collect::<Vec<_>>();
        assert_eq!(
            env,
            [
                ("PLOMBIR_GIT_GIVEN_TOKEN".into(), "${TOKEN}".into()),
                ("TOKEN".into(), "Bearer ${TOKEN}".into()),
            ]
        );
        assert_eq!(steps[1].run, "echo \"${TOKEN}\"");
        assert!(steps[1].env.is_empty());
    }

    /// What a committed workflow's scalars mean must not move with the parser:
    /// `on:` is the trigger key (not `true`), a leading-zero mode is the text
    /// the author wrote (`chmod 0755`, not `chmod 755.0`), and a matrix keeps
    /// the scalar type the expression engine compares by.
    #[test]
    fn workflow_scalars_keep_the_meaning_their_author_wrote() {
        let wf = GiteaWorkflow::parse(
            "on: push\nenv:\n  MODE: 0755\n  FLAG: yes\njobs:\n  build:\n    runs-on: ubuntu-latest\n    \
             strategy:\n      matrix:\n        mode: [0755, 1, 1.10, true, on]\n    steps:\n      - run: chmod ${{ matrix.mode }} f\n",
        )
        .unwrap();
        assert!(
            matches!(&wf.on, WorkflowTriggers::Simple(event) if event == "push"),
            "`on: push` must declare the push trigger: {:?}",
            wf.on
        );
        assert_eq!(wf.env["MODE"], "0755");
        assert_eq!(wf.env["FLAG"], "yes");
        let matrix = wf.jobs["build"]
            .strategy
            .as_ref()
            .unwrap()
            .matrix
            .as_ref()
            .unwrap()
            .resolve(|_| None)
            .unwrap();
        let values = matrix["mode"].as_array().unwrap();
        let rendered: Vec<String> = values.iter().map(crate::matrix::value_string).collect();
        assert_eq!(rendered, ["0755", "1", "1.1", "true", "on"]);
        assert!(values[0].is_string());
        assert!(values[1].is_number());
        assert_eq!(values[3], serde_json::Value::Bool(true));
        assert!(values[4].is_string());
    }

    /// card_a6f59b3d45f5: `permissions:` is what the job token is minted with
    /// — a job's own over its workflow's, GitHub's restricted default when
    /// nothing is declared, a called workflow's job never above its caller —
    /// and a write the token cannot do is refused when the file is read.
    #[test]
    fn permissions_become_the_job_tokens_scopes() {
        let scopes = |workflow: &GiteaWorkflow, job: &str| {
            workflow.to_ci_config(&test_context()).jobs[job]
                .job_context
                .as_ref()
                .unwrap()
                .token_scopes
                .clone()
                .unwrap()
        };
        let workflow = GiteaWorkflow::parse(
            "on: push\npermissions:\n  contents: read\njobs:\n  plain:\n    steps:\n      - run: echo\n  oidc:\n    permissions:\n      contents: read\n      id-token: write\n    steps:\n      - run: echo\n  call:\n    permissions:\n      contents: read\n    uses: ./.gitea/workflows/called.yml\n",
        )
        .unwrap();
        let sources = HashMap::from([(
            "called.yml".to_string(),
            "on: workflow_call\npermissions:\n  contents: read\n  packages: read\n  id-token: write\njobs:\n  inner:\n    steps:\n      - run: echo\n".to_string(),
        )]);
        let expanded = workflow
            .expand_local_reusable_workflows(".gitea/workflows", &sources, &RunValues::default())
            .unwrap();
        expanded.validate_supported_actions().unwrap();
        assert_eq!(scopes(&expanded, "plain"), "repo:read");
        assert_eq!(scopes(&expanded, "oidc"), "repo:read id-token:write");
        assert_eq!(scopes(&expanded, "call/inner"), "repo:read");

        let undeclared =
            GiteaWorkflow::parse("on: push\njobs:\n  a:\n    steps:\n      - run: echo\n").unwrap();
        assert_eq!(
            scopes(&undeclared, "a"),
            rg_core::ci::DEFAULT_ACTIONS_JOB_TOKEN_SCOPES
        );

        let pushing = GiteaWorkflow::parse(
            "on: push\njobs:\n  release:\n    permissions:\n      contents: write\n    steps:\n      - run: git push\n",
        )
        .unwrap();
        let error = format!("{:#}", pushing.validate_supported_actions().unwrap_err());
        assert!(
            error.contains("release") && error.contains("contents: write"),
            "{error}"
        );
    }

    /// card_a6f59b3d45f5: `vars.*` is read as text where text is written and
    /// as a literal inside an expression — never as operators — with an unset
    /// name empty and a value that would become an expression refused.
    #[test]
    fn vars_are_filled_in_as_text_and_literals() {
        let mut workflow = GiteaWorkflow::parse(
            "on: push\nenv:\n  WHERE: ${{ vars.region }}\njobs:\n  deploy:\n    runs-on: ${{ vars.RUNNER }}\n    if: vars.TIER == 'prod'\n    steps:\n      - if: ${{ vars.QUOTED != '' }}\n        run: echo \"${{ vars.QUOTED }} [${{ vars.MISSING }}]\"\n",
        )
        .unwrap();
        let vars = BTreeMap::from([
            ("REGION".to_string(), "eu-west".to_string()),
            ("RUNNER".to_string(), "linux".to_string()),
            ("TIER".to_string(), "prod".to_string()),
            ("QUOTED".to_string(), "it's || true".to_string()),
        ]);
        workflow.resolve_vars(&vars).unwrap();
        assert_eq!(workflow.env["WHERE"], "eu-west");
        let job = &workflow.jobs["deploy"];
        assert!(matches!(&job.runs_on, Some(GiteaRunsOn::Label(label)) if label == "linux"));
        assert_eq!(job.condition.as_deref(), Some("'prod' == 'prod'"));
        assert_eq!(
            job.steps[0].condition.as_deref(),
            Some("${{ 'it''s || true' != '' }}")
        );
        assert_eq!(
            job.steps[0].run.as_deref(),
            Some("echo \"it's || true []\"")
        );

        let mut workflow =
            GiteaWorkflow::parse("on: push\njobs:\n  a:\n    steps:\n      - run: ${{ vars.X }}\n")
                .unwrap();
        let error = workflow
            .resolve_vars(&BTreeMap::from([(
                "X".to_string(),
                "${{ secrets.DEPLOY }}".to_string(),
            )]))
            .unwrap_err();
        assert!(
            error.contains("jobs.a") && error.contains("vars.X"),
            "{error}"
        );
    }

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// W14G-R6: `GiteaJob::set_variable` is where a variable of a job is counted,
    /// and a second way into its `env:` would be one nobody counts.
    #[test]
    fn a_job_is_given_its_variables_in_one_place() {
        let source = include_str!("gitea_actions.rs");
        let code = rust_source::production_rust_code_only(source);
        // Its `environment:` is another key.
        let code = code.replace(".environment", "");
        for (writer, times) in [
            ("self.env.insert(", 1),
            (".env.insert(", 1),
            (".env.extend(", 0),
            (".env.entry(", 0),
            (".env.append(", 0),
            (".env.iter_mut(", 0),
            (".env.clone(", 0),
            (".env = ", 0),
            ("&mut job.env", 0),
            ("&mut self.env", 0),
        ] {
            assert_eq!(code.matches(writer).count(), times, "{writer}");
        }
    }

    pub(super) fn test_context() -> WorkflowContext {
        WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc123".into(),
            event: "push".into(),
            repo_owner: "owner".into(),
            repo_name: "repo".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        }
    }

    /// The page a repository author reads to learn which half of Actions this
    /// engine implements.
    ///
    /// `docs/ci.md` used to send them to the Gitea and GitHub projects instead.
    /// That is not a shortcut but a wrong signpost: those documents describe a
    /// surface an order of magnitude wider than this one, every block here is
    /// `deny_unknown_fields`, and a file valid by them is refused whole by this.
    /// Resolved at compile time, so a moved document breaks the build rather
    /// than silently skipping the checks below.
    const ACTIONS_DOCUMENTATION: (&str, &str) = (
        "docs/gitea-actions.md",
        include_str!("../../../docs/gitea-actions.md"),
    );

    /// The production view of this file, with complete test items blanked so a
    /// key that exists only in a fixture cannot pass for a key of the model.
    fn production_source() -> String {
        rust_source::production_rust_source(include_str!("gitea_actions.rs"))
    }

    /// A fenced example, with the `<!-- example: … -->` marker that introduced
    /// it — the marker is what says whether the document claims this file is
    /// accepted or refused, so both claims are checked rather than one.
    struct DocExample {
        marker: Option<String>,
        language: String,
        line: usize,
        body: String,
    }

    fn doc_examples(name: &str, content: &str) -> Vec<DocExample> {
        let mut blocks = Vec::new();
        let mut body: Vec<&str> = Vec::new();
        let mut pending: Option<String> = None;
        let mut marker = None;
        let mut language = String::new();
        let mut start = 0usize;
        let mut inside = false;

        for (index, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if inside {
                if trimmed == "```" {
                    blocks.push(DocExample {
                        marker: marker.take(),
                        language: language.clone(),
                        line: start,
                        body: body.join("\n"),
                    });
                    body.clear();
                    inside = false;
                } else {
                    body.push(line);
                }
            } else if let Some(fence) = trimmed.strip_prefix("```") {
                inside = true;
                marker = pending.take();
                language = fence.to_owned();
                start = index + 2;
            } else if let Some(rest) = trimmed
                .strip_prefix("<!-- example:")
                .and_then(|rest| rest.strip_suffix("-->"))
            {
                pending = Some(rest.trim().to_owned());
            } else if !trimmed.is_empty() {
                pending = None;
            }
        }

        assert!(
            !inside,
            "{name}:{start}: a ``` block is never closed — the extractor reads the rest of the \
             document as one example"
        );
        blocks
    }

    /// The lines of the fenced block that follows a marker comment.
    ///
    /// The marker, rather than the block's position, ties an inventory in the
    /// document to a list in this file: inserting a paragraph must not silently
    /// re-point a check at somebody else's example.
    fn inventory_after(name: &str, content: &str, marker: &str) -> Vec<String> {
        let marker_line = content
            .lines()
            .position(|line| line.trim() == marker)
            .unwrap_or_else(|| {
                panic!(
                    "{name}: the marker `{marker}` is gone, so the inventory it introduced can no \
                     longer be checked against this file — restore it above the list"
                )
            });
        let example = doc_examples(name, content)
            .into_iter()
            .find(|example| example.line > marker_line + 1)
            .unwrap_or_else(|| panic!("{name}: no fenced block follows the marker `{marker}`"));
        example
            .body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Every mapping key a YAML document shows, at any depth.
    fn yaml_keys(body: &str) -> BTreeSet<&str> {
        body.lines()
            .filter_map(|line| {
                let line = line.trim();
                let line = line.strip_prefix("- ").unwrap_or(line);
                let (key, rest) = line.split_once(':')?;
                (!key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    && (rest.is_empty() || rest.starts_with(' ')))
                .then_some(key)
            })
            .collect()
    }

    fn documented_keys(name: &str, content: &str) -> BTreeSet<String> {
        doc_examples(name, content)
            .iter()
            .filter(|example| example.language == "yaml")
            .flat_map(|example| {
                yaml_keys(&example.body)
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// One field of a serde struct, as the reader of the YAML sees it.
    struct SerdeField {
        field: String,
        key: String,
        type_text: String,
        flattened: bool,
        skipped: bool,
    }

    fn has_serde_flag(attributes: &str, flag: &str) -> bool {
        attributes
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|token| token == flag)
    }

    fn serde_rename(attributes: &str) -> Option<&str> {
        attributes
            .split_once("rename = \"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(name, _)| name)
    }

    /// The body of a `struct` or `enum` declared in `source`, delimited on a
    /// byte-aligned code-only view and returned from both views at once.
    ///
    /// The boundaries have to come from the code-only view. [`production_source`]
    /// deliberately keeps production comments and literals, so a
    /// declaration-shaped comment or string could otherwise open a body, and a
    /// `\n}` inside a literal could close one early — either way the census
    /// silently reads a type the parser never builds. The source half is
    /// returned alongside because a serde attribute spells its key in a string
    /// literal, which is exactly what the code-only view has blanked.
    fn type_body<'a, 'c>(
        source: &'a str,
        code: &'c str,
        type_name: &str,
    ) -> Option<(&'static str, &'a str, &'c str)> {
        for keyword in ["struct", "enum"] {
            let declaration = format!("{keyword} {type_name} {{");
            let Some(open) = code.find(&declaration) else {
                continue;
            };
            let start = open + declaration.len();
            let mut braces = 1usize;

            for (relative, byte) in code.as_bytes()[start..].iter().enumerate() {
                match byte {
                    b'{' => braces += 1,
                    b'}' => {
                        braces = braces.saturating_sub(1);
                        if braces == 0 {
                            let end = start + relative;
                            return Some((keyword, source.get(start..end)?, code.get(start..end)?));
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }

    /// The fields of a struct declared in `source`, in declaration order.
    ///
    /// Reading the declaration rather than keeping a list beside it is the
    /// whole point: a key added to the model joins the contract below by
    /// existing, not by someone remembering to register it. Multi-line
    /// `#[serde(…)]` attributes are accumulated until their brackets balance —
    /// `pull_request_target` spells its `rename` three lines below the `#[`.
    fn serde_fields(source: &str, type_name: &str) -> Vec<SerdeField> {
        let code = rust_source::production_rust_code_only(source);
        serde_fields_in_view(source, &code, type_name)
    }

    fn serde_fields_in_view(source: &str, code: &str, type_name: &str) -> Vec<SerdeField> {
        let (keyword, body, code_body) = type_body(source, code, type_name)
            .unwrap_or_else(|| panic!("{type_name} must be declared in gitea_actions.rs"));
        assert_eq!(keyword, "struct", "{type_name} is not a struct");

        let mut fields = Vec::new();
        let mut attributes = String::new();
        let mut open = 0i32;

        for (line, code_line) in body.lines().zip(code_body.lines()) {
            let line = line.trim();
            let code_line = code_line.trim();
            if line.is_empty() {
                if open == 0 {
                    attributes.clear();
                }
                continue;
            }
            if code_line.is_empty() {
                // A comment, or a line inside a literal: the two views are
                // byte-aligned, so a line the code view blanked declares
                // nothing here whatever the source spells on it.
                continue;
            }
            if open > 0 || code_line.starts_with("#[") {
                attributes.push_str(line);
                open += i32::try_from(code_line.matches('[').count()).unwrap_or(0)
                    - i32::try_from(code_line.matches(']').count()).unwrap_or(0);
                continue;
            }
            let declaration = line
                .strip_prefix("pub(crate) ")
                .or_else(|| line.strip_prefix("pub "))
                .unwrap_or(line);
            let Some((field, type_text)) = declaration.split_once(':') else {
                continue;
            };
            fields.push(SerdeField {
                field: field.trim().to_owned(),
                key: serde_rename(&attributes)
                    .unwrap_or_else(|| field.trim())
                    .to_owned(),
                type_text: type_text.trim().trim_end_matches(',').to_owned(),
                flattened: has_serde_flag(&attributes, "flatten"),
                skipped: has_serde_flag(&attributes, "skip"),
            });
            attributes.clear();
        }
        fields
    }

    /// Every type a committed workflow file is parsed into, walked from
    /// [`GiteaWorkflow`].
    ///
    /// Enums are followed as well as structs: `on:` reaches
    /// `WorkflowTriggerSingle` only through the untagged [`WorkflowTriggers`],
    /// and a struct-only walk would leave every trigger key out of the
    /// contract. Returned as `(name, is_struct)` — only structs carry keys.
    fn workflow_model_types(source: &str) -> Vec<(String, bool)> {
        let code = rust_source::production_rust_code_only(source);
        let mut reachable = vec!["GiteaWorkflow".to_owned()];
        let mut kinds = vec![true];
        let mut visited = 0;

        while visited < reachable.len() {
            let type_name = reachable[visited].clone();
            let is_struct = kinds[visited];
            visited += 1;

            // A struct contributes only its field types; an enum has no keys,
            // so every identifier in its body is a candidate payload type.
            let candidates: Vec<String> = if is_struct {
                serde_fields_in_view(source, &code, &type_name)
                    .into_iter()
                    .filter(|field| !field.skipped)
                    .map(|field| field.type_text)
                    .collect()
            } else {
                type_body(source, &code, &type_name)
                    .map(|(_, _, code_body)| {
                        code_body
                            .lines()
                            .map(str::trim)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            };

            for text in candidates {
                for candidate in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                    if candidate.is_empty() || reachable.iter().any(|known| known == candidate) {
                        continue;
                    }
                    match type_body(source, &code, candidate) {
                        Some((keyword, _, _)) => {
                            reachable.push(candidate.to_owned());
                            kinds.push(keyword == "struct");
                        }
                        None => continue,
                    }
                }
            }
        }
        reachable.into_iter().zip(kinds).collect()
    }

    /// Fields that carry no key of their own, each with the reason. The list
    /// exists so that a new flattened field is a decision someone made, rather
    /// than a key that quietly stopped needing documentation.
    const NAMED_BY_THE_READER: [(&str, &str, &str); 4] = [
        (
            "WorkflowTriggerSingle",
            "other",
            "flattened: every `on:` key that is not one of the named triggers, kept only so the \
             refusal can name what the author wrote",
        ),
        (
            "EventFilter",
            "other",
            "flattened: every filter key outside SUPPORTED_EVENT_FILTERS, kept only to be refused \
             by name",
        ),
        (
            "GiteaTriggerDeclaration",
            "other",
            "flattened: every key under `workflow_dispatch:` / `workflow_call:` that is not \
             `inputs`, kept only to be refused by name",
        ),
        (
            "GiteaInputDefinition",
            "other",
            "flattened: every input attribute outside the documented five, kept only to be \
             refused by name",
        ),
    ];

    /// Run a documented example through exactly the chain `try_read_gitea_workflows`
    /// puts a committed file through, minus the event match.
    /// The `action.yml` blocks of the page, served to its workflows by label.
    struct DocumentedActions<'a>(&'a HashMap<String, String>);

    impl crate::actions::ActionLoader for DocumentedActions<'_> {
        fn load(
            &self,
            reference: &crate::actions::ActionReference,
        ) -> std::result::Result<crate::actions::LoadedAction, crate::actions::ActionLoadError>
        {
            self.0
                .get(&reference.label())
                .map(|manifest| crate::actions::LoadedAction {
                    sha: "0".repeat(40),
                    origin: "the documentation".into(),
                    manifest: manifest.clone(),
                    source: None,
                })
                .ok_or_else(|| {
                    crate::actions::ActionLoadError::Refused(
                        "no `<!-- example: action … -->` block on the page defines it".into(),
                    )
                })
        }
    }

    fn judge_example(
        body: &str,
        sources: &HashMap<String, String>,
        actions: &HashMap<String, String>,
    ) -> Result<()> {
        let mut workflow = GiteaWorkflow::parse(body)?;
        workflow.validate_supported_triggers()?;
        // As a run that was not dispatched reads it: every input `''`.
        workflow
            .resolve_condition_inputs()
            .map_err(anyhow::Error::msg)?;
        let mut workflow = workflow.expand_local_reusable_workflows(
            ".gitea/workflows",
            sources,
            &RunValues::default(),
        )?;
        crate::actions::expand_actions(&mut workflow, &DocumentedActions(actions))?
            .map_err(anyhow::Error::msg)?;
        workflow
            .resolve_event_inputs("push")
            .map_err(anyhow::Error::msg)?;
        // As a trigger reads it: a repository with no variables set.
        workflow
            .resolve_vars(&BTreeMap::new())
            .map_err(anyhow::Error::msg)?;
        workflow.validate_supported_actions()?;
        workflow.validate_job_dependencies()
    }

    /// Both halves of every claim the document makes about an example.
    ///
    /// An accepted example has to be a file this engine runs; a block the page
    /// introduces with `<!-- example: refused -->` has to actually be refused —
    /// otherwise the page teaches an author to avoid something that works, or,
    /// worse, keeps calling something unsupported after it was implemented.
    #[test]
    fn every_example_in_the_actions_documentation_is_judged_as_the_document_says() {
        let (name, content) = ACTIONS_DOCUMENTATION;
        let examples = doc_examples(name, content);

        // A called workflow is a file of its own; the marker carries the name
        // the caller's `uses:` must point at, so renaming it in the document
        // moves both halves together.
        let sources: HashMap<String, String> = examples
            .iter()
            .filter_map(|example| {
                example
                    .marker
                    .as_deref()
                    .and_then(|marker| marker.strip_prefix("reusable-callee "))
                    .map(|file| (file.trim().to_owned(), example.body.clone()))
            })
            .collect();
        // An action is a file of its own too, named by the `uses:` that loads it.
        let actions: HashMap<String, String> = examples
            .iter()
            .filter_map(|example| {
                example
                    .marker
                    .as_deref()
                    .and_then(|marker| marker.strip_prefix("action "))
                    .map(|label| (label.trim().to_owned(), example.body.clone()))
            })
            .collect();

        let (mut accepted, mut refused, mut callers) = (0, 0, 0);
        for example in examples.iter().filter(|example| example.language == "yaml") {
            let DocExample { line, body, .. } = example;
            match example.marker.as_deref() {
                Some(marker) if marker.starts_with("action ") => {}
                Some("refused") => {
                    let error = judge_example(body, &sources, &actions)
                        .err()
                        .unwrap_or_else(|| {
                            panic!(
                            "{name}:{line}: this block is presented as refused, but the engine \
                             accepts it — the page is teaching an author to avoid something that \
                             works"
                        )
                        });
                    assert!(
                        !format!("{error:#}").is_empty(),
                        "{name}:{line}: refused with an empty message"
                    );
                    refused += 1;
                }
                Some("reusable-caller") => {
                    judge_example(body, &sources, &actions).unwrap_or_else(|error| {
                        panic!("{name}:{line}: this caller does not expand: {error:#}")
                    });
                    callers += 1;
                }
                _ => {
                    judge_example(body, &sources, &actions).unwrap_or_else(|error| {
                        panic!(
                            "{name}:{line}: this ```yaml block is what a reader commits to their \
                             own repository, and this engine refuses it: {error:#}"
                        )
                    });
                    accepted += 1;
                }
            }
        }

        // Floors, not counts: they fail loudly if the fence or marker scanner
        // ever stops matching and the test quietly checks nothing.
        assert!(
            accepted >= 6,
            "only {accepted} accepted examples found in {name} — the scanner has stopped matching"
        );
        assert!(
            refused >= 2,
            "only {refused} refused examples found in {name} — the page has stopped showing what \
             the boundary looks like from the outside"
        );
        assert_eq!(
            callers, 1,
            "expected exactly one reusable-workflow caller example in {name}"
        );
        assert!(
            !actions.is_empty(),
            "no `<!-- example: action … -->` block in {name} — the composite action example is \
             no longer judged"
        );
    }

    /// Rust *data* shaped like a declaration must decide nothing about the
    /// model.
    ///
    /// Each decoy below is a shape this file really contains — a commented-out
    /// declaration, and normal / raw / byte string literals that spell one.
    /// Read off the raw source they redirect the census three ways: they open a
    /// body before the real declaration does, they close one early through a
    /// `\n}` inside a literal, and they keep a model that no longer exists
    /// looking reachable. Each of those leaves the documentation contract green
    /// over keys it can no longer see.
    #[test]
    fn workflow_model_inventory_ignores_declaration_shaped_rust_data() {
        let source = r####"
// pub struct GiteaWorkflow {
//     pub comment_only: bool,
// }
const NORMAL_DECOY: &str = "pub struct GiteaWorkflow {
    pub normal_only: bool,
}
";
const RAW_DECOY: &str = r#"pub struct GiteaJob {
    pub raw_only: bool,
}"#;
const BYTE_DECOY: &[u8] = b"pub struct RemovedInputModel {
    pub byte_only: bool,
}
";

pub struct GiteaWorkflow {
    #[serde(rename = "on")]
    pub triggers: WorkflowTriggers,
    pub jobs: BTreeMap<String, GiteaJob>,
}

pub enum WorkflowTriggers {
    List(Vec<String>),
    Single(GiteaTrigger),
}

pub struct GiteaTrigger {
    pub branches: Vec<String>,
}

pub struct GiteaJob {
    #[doc = "a note whose second line is not the end of this struct
}
and whose third line resumes the attribute"]
    pub steps: Vec<GiteaStep>,
    pub needs: Vec<String>,
}

pub struct GiteaStep {
    #[serde(rename = "run")]
    pub script: Option<String>,
    pub with: RemovedInputModel,
}
"####;

        let keys = |type_name| {
            serde_fields(source, type_name)
                .into_iter()
                .map(|field| field.key)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            keys("GiteaWorkflow"),
            ["on", "jobs"],
            "a declaration-shaped comment or literal ahead of the real struct moved the body"
        );
        assert_eq!(
            keys("GiteaJob"),
            ["steps", "needs"],
            "a `\n}}` inside an attribute literal ended the body early, and every field below \
             left the contract"
        );
        assert_eq!(
            workflow_model_types(source),
            [
                ("GiteaWorkflow".to_owned(), true),
                ("WorkflowTriggers".to_owned(), false),
                ("GiteaJob".to_owned(), true),
                ("GiteaTrigger".to_owned(), true),
                ("GiteaStep".to_owned(), true),
            ],
            "`RemovedInputModel` exists only inside a byte-string literal, so nothing the parser \
             builds is reachable through it"
        );
    }

    /// The mirror: everything the model accepts has to be shown.
    ///
    /// A key nobody can discover is worse here than in the server's own config.
    /// This file lives in the *author's* repository, every block that takes it
    /// is `deny_unknown_fields`, and the surrounding documentation an author
    /// would reach for describes a different, larger format.
    #[test]
    fn every_key_the_workflow_model_accepts_is_shown_in_the_documentation() {
        let (name, content) = ACTIONS_DOCUMENTATION;
        let documented = documented_keys(name, content);
        let source = production_source();
        let mut excused = BTreeSet::new();
        let mut checked = 0;
        let mut models = 0;

        for (type_name, is_struct) in workflow_model_types(&source) {
            if !is_struct {
                continue;
            }
            models += 1;
            for field in serde_fields(&source, &type_name) {
                if field.skipped {
                    continue;
                }
                if field.flattened {
                    let reason =
                        NAMED_BY_THE_READER
                            .iter()
                            .find(|&&(excused_type, excused_field, _)| {
                                excused_type == type_name && excused_field == field.field
                            });
                    assert!(
                        reason.is_some(),
                        "`{}` of {type_name} is flattened into the document and named in no \
                         `NAMED_BY_THE_READER` entry — say in {name} what an author writes there, \
                         then record the reason it has no key of its own",
                        field.field
                    );
                    excused.insert((type_name.clone(), field.field.clone()));
                    continue;
                }
                assert!(
                    documented.contains(&field.key),
                    "no example in {name} shows `{}` of {type_name}, so the only way to learn the \
                     key exists is to read gitea_actions.rs — and `deny_unknown_fields` means an \
                     author who guesses gets the whole workflow refused",
                    field.key
                );
                checked += 1;
            }
        }

        for (type_name, field, reason) in NAMED_BY_THE_READER {
            assert!(
                excused.contains(&(type_name.to_owned(), field.to_owned())),
                "`{field}` of {type_name} is excused from the documentation as {reason:?}, but it \
                 is no longer a flattened field of the model — drop the excuse or restore it"
            );
        }

        assert!(
            checked >= 45,
            "only {checked} keys read off the model — the declaration scanner has stopped matching"
        );
        // A model that stops being reachable takes its keys out of `checked`
        // along with itself, so the key floor alone cannot tell "documented"
        // from "no longer looked at". Thirteen since `on: schedule` stopped
        // being a struct: its keys, `cron` and `timezone`, are judged by `schedule_entries`
        // and pinned by `a_schedule_that_cannot_fire_as_written_is_refused_by_name`.
        assert!(
            models >= 13,
            "only {models} struct models reached from GiteaWorkflow — a block of the workflow \
             format has dropped out of this check rather than out of the format"
        );
    }

    /// The keys are only half the boundary. The other half is the closed lists:
    /// which events run, which filters exist, which two actions are
    /// implemented, which of their inputs are honoured, and which expressions
    /// resolve. Each is read off the constant that enforces it, so a list that
    /// grows or shrinks cannot leave the page behind.
    #[test]
    fn every_boundary_the_engine_enforces_is_named_in_the_documentation() {
        let (name, content) = ACTIONS_DOCUMENTATION;
        let documented = documented_keys(name, content);

        for event in rg_core::ci::PIPELINE_EVENTS
            .iter()
            .copied()
            .chain(std::iter::once(WORKFLOW_CALL_TRIGGER))
        {
            assert!(
                documented.contains(event),
                "no example in {name} declares `on: {event}`, which is a trigger this engine runs"
            );
        }

        for filter in SUPPORTED_EVENT_FILTERS {
            assert!(
                documented.contains(*filter),
                "no example in {name} shows the event filter `{filter}` this engine honours"
            );
        }

        // Set equality against a marker-anchored inventory, not "the name
        // occurs somewhere": this page names the *refused* inputs too, so a
        // substring check would be satisfied by the sentence explaining why an
        // input is NOT read — and would stay green for an input that has since
        // been implemented.
        for (marker, inputs, action) in [
            (
                "<!-- inventory: checkout-inputs -->",
                CHECKOUT_INPUTS,
                "actions/checkout",
            ),
            (
                "<!-- inventory: cache-inputs -->",
                CACHE_INPUTS,
                "actions/cache",
            ),
            (
                "<!-- inventory: upload-artifact-inputs -->",
                UPLOAD_ARTIFACT_INPUTS,
                "actions/upload-artifact",
            ),
            (
                "<!-- inventory: download-artifact-inputs -->",
                DOWNLOAD_ARTIFACT_INPUTS,
                "actions/download-artifact",
            ),
        ] {
            let documented_inputs: BTreeSet<String> =
                inventory_after(name, content, marker).into_iter().collect();
            let read: BTreeSet<String> = inputs.iter().map(|input| (*input).to_owned()).collect();

            let undocumented: Vec<&String> = read.difference(&documented_inputs).collect();
            assert!(
                undocumented.is_empty(),
                "{name}: {action} now reads each of {undocumented:?}, and the inventory under \
                 `{marker}` does not list it — the page still tells an author the input is ignored"
            );

            let imagined: Vec<&String> = documented_inputs.difference(&read).collect();
            assert!(
                imagined.is_empty(),
                "{name}: the inventory under `{marker}` promises {action} honours each of \
                 {imagined:?}, and nothing reads it — a workflow setting it is refused"
            );
        }

        for action in SUPPORTED_ACTIONS {
            assert!(
                content.contains(action),
                "{name} does not mention `{action}`, one of the only actions implemented — \
                 every other `uses:` fails the workflow"
            );
        }

        for (expression, substitution) in GITHUB_RUN_EXPRESSIONS {
            assert!(
                content.contains(expression) && content.contains(substitution),
                "{name} does not show that `${{{{ {expression} }}}}` becomes `{substitution}`"
            );
        }

        // The engine's own upper bound on reusable-workflow nesting: a number
        // an author meets only by hitting it.
        assert!(
            content.contains("four levels"),
            "{name} does not state the depth at which reusable-workflow nesting is refused"
        );
    }

    #[test]
    fn test_parse_simple_workflow() {
        let yml = r#"
name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    environment:
      name: production
    steps:
      - uses: actions/checkout@v4
      - name: Build
        run: cargo build --release
      - name: Test
        run: cargo test
"#;
        let wf = GiteaWorkflow::parse(yml).unwrap();
        wf.validate_supported_actions().unwrap();
        assert_eq!(wf.name.as_deref(), Some("CI"));
        assert!(wf.matches_event("push", "refs/heads/main", "main", &ChangedPaths::unknown()));

        let ctx = WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc123".into(),
            event: "push".into(),
            repo_owner: "owner".into(),
            repo_name: "repo".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        };
        let ci_config = wf.to_ci_config(&ctx);
        assert_eq!(ci_config.jobs.len(), 1);

        let build = ci_config.jobs.get("build").unwrap();
        assert_eq!(build.image, None);
        assert_eq!(build.environment.as_deref(), Some("production"));
        assert!(build.script.len() > 1);
        // checkout should be skipped, build and test run commands present
        let script_str = build.script.join("\n");
        assert!(script_str.contains("cargo build --release"));
        assert!(script_str.contains("cargo test"));
    }

    #[test]
    fn run_repository_expressions_use_runner_variables_and_unknown_ones_are_rejected() {
        let workflow = GiteaWorkflow::parse(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo "${{ github.repository }} ${{github.repository_owner}}"
"#,
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let script = workflow.to_ci_config(&test_context()).jobs["build"]
            .script
            .join("\n");
        assert!(
            script.contains("${CI_REPOSITORY} ${CI_REPOSITORY_OWNER}"),
            "repository expressions did not reach the runner vocabulary: {script}"
        );

        let unknown = GiteaWorkflow::parse(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo ${{ foo.bar }}
"#,
        )
        .unwrap();
        let error = unknown
            .validate_supported_actions()
            .expect_err("an unknown run expression must not reach the shell")
            .to_string();
        assert!(error.contains("build: step 1 run"), "{error}");
        assert!(error.contains("foo.bar"), "{error}");
    }

    #[test]
    fn unknown_event_filter_keys_are_rejected_by_name() {
        for (event, filter, expected) in [
            ("push", "types: [labeled]", "push.types"),
            ("push", "branch: [main]", "push.branch"),
        ] {
            let yaml = format!(
                "on:\n  {event}:\n    {filter}\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
            );
            let workflow = GiteaWorkflow::parse(&yaml).expect("the validator names the bad key");
            let error = workflow
                .validate_supported_triggers()
                .expect_err("an unknown event filter must not become an absent filter")
                .to_string();
            assert!(error.contains(expected), "missing {expected:?}: {error}");
            for &supported in SUPPORTED_EVENT_FILTERS {
                assert!(
                    error.contains(supported),
                    "the refusal must list supported filter {supported:?}: {error}"
                );
            }
        }
    }

    /// The recursive backtracker [`glob_segments`] is checked against,
    /// including segment-bounded `**/` (zero or more whole directory segments).
    /// Exponential in the number of stars — only ever fed the short inputs below.
    fn backtracking_glob_segments(path: &[u8], pattern: &[u8]) -> bool {
        backtracking_glob_segments_inner(path, pattern, true)
    }

    fn backtracking_glob_segments_inner(path: &[u8], pattern: &[u8], starts_segment: bool) -> bool {
        match pattern.first() {
            None => path.is_empty(),
            Some(b'*') => {
                if pattern.get(1) == Some(&b'*') {
                    let mut end = 2;
                    while pattern.get(end) == Some(&b'*') {
                        end += 1;
                    }
                    if starts_segment && pattern.get(end) == Some(&b'/') {
                        let rest = &pattern[end + 1..];
                        backtracking_glob_segments_inner(path, rest, true)
                            || (1..=path.len())
                                .filter(|&skip| path[skip - 1] == b'/')
                                .any(|skip| {
                                    backtracking_glob_segments_inner(&path[skip..], rest, true)
                                })
                    } else {
                        let rest = &pattern[end..];
                        (0..=path.len()).any(|skip| {
                            backtracking_glob_segments_inner(&path[skip..], rest, false)
                        })
                    }
                } else {
                    let rest = &pattern[1..];
                    let bound = path.iter().position(|b| *b == b'/').unwrap_or(path.len());
                    (0..=bound)
                        .any(|skip| backtracking_glob_segments_inner(&path[skip..], rest, false))
                }
            }
            Some(b'\\') => match pattern.get(1) {
                Some(literal) => {
                    !path.is_empty()
                        && path[0] == *literal
                        && backtracking_glob_segments_inner(
                            &path[1..],
                            &pattern[2..],
                            *literal == b'/',
                        )
                }
                None => false,
            },
            Some(expected) => {
                !path.is_empty()
                    && path[0] == *expected
                    && backtracking_glob_segments_inner(
                        &path[1..],
                        &pattern[1..],
                        *expected == b'/',
                    )
            }
        }
    }

    /// Every word over `alphabet` of length `0..=max_len`.
    fn words(alphabet: &[u8], max_len: usize) -> Vec<Vec<u8>> {
        let mut all = vec![Vec::new()];
        let mut frontier = vec![Vec::new()];
        for _ in 0..max_len {
            frontier = frontier
                .iter()
                .flat_map(|word: &Vec<u8>| {
                    alphabet.iter().map(move |byte| {
                        let mut longer = word.clone();
                        longer.push(*byte);
                        longer
                    })
                })
                .collect();
            all.extend(frontier.iter().cloned());
        }
        all
    }

    /// The linear matcher answers exactly what the backtracker answered.
    ///
    /// Exhaustive rather than sampled: every pattern and every input up to
    /// four bytes over the bytes the pattern language gives a meaning to —
    /// `*`, `**`, the optional `/` after `**`, the `\` escape and a dangling
    /// one — plus longer star-and-separator shapes, where `**/`, `*/**` and
    /// `***` live. A rewrite that drifted on any of the rules the earlier cards
    /// pinned one example at a time (card_8dc2adb75578, card_eeffc067afdd)
    /// disagrees here.
    #[test]
    fn the_linear_glob_matcher_answers_what_the_backtracker_answered() {
        let mut checked = 0usize;
        for (pattern_alphabet, pattern_len, input_alphabet, input_len) in [
            (&b"ab/*\\"[..], 4, &b"ab/*\\"[..], 4),
            (&b"a/*"[..], 6, &b"a/"[..], 6),
        ] {
            let inputs = words(input_alphabet, input_len);
            for pattern in words(pattern_alphabet, pattern_len) {
                for input in &inputs {
                    assert_eq!(
                        glob_segments(input, &pattern),
                        backtracking_glob_segments(input, &pattern),
                        "input {:?} against pattern {:?}",
                        String::from_utf8_lossy(input),
                        String::from_utf8_lossy(&pattern),
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 700_000, "the sweep shrank to {checked} pairs");
    }

    /// A pattern built to make a backtracker try every way of placing its
    /// stars is answered at once (card_7b3ccbd2a12c).
    ///
    /// `*a*a*a*a*a*a*a*a*a*b` against a branch of 250 `a`s used to never
    /// return, on the async worker that handled the push. The matcher runs on a
    /// thread of its own here and is waited for with a deadline, so a
    /// regression fails this test in two seconds instead of hanging the run —
    /// the stray thread spins until the test process exits.
    #[test]
    fn a_pathological_filter_pattern_is_answered_in_bounded_time() {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let branch = "a".repeat(250);
            let nested = format!("{}a", "a/".repeat(125));
            let started = std::time::Instant::now();
            let answers = [
                match_glob(&branch, &format!("{}b", "*a".repeat(9))),
                match_glob(&branch, &format!("{}b", "**a".repeat(10))),
                match_path_pattern(&nested, &format!("{}b", "**a".repeat(10))),
                match_path_pattern(&branch, &format!("{}b", "*a".repeat(9))),
                // And the same shapes where the answer is yes, so a matcher
                // that simply gave up on long input would not pass either.
                match_glob(&branch, &format!("{}*", "*a".repeat(9))),
                match_path_pattern(&nested, &format!("{}*", "**a".repeat(10))),
            ];
            // The receiver is gone only when the deadline already failed the test.
            send.send((answers, started.elapsed()))
                .expect("the test is still waiting for the answers");
        });
        let (answers, elapsed) = receive
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("a star-heavy filter pattern kept the matcher busy past the deadline");
        assert_eq!(answers, [false, false, false, false, true, true]);
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "six pathological matches took {elapsed:?}"
        );
    }

    /// The matcher's cost grows with the pattern, so the pattern is capped where
    /// the file is read — and the cap is a refusal naming the key, not a
    /// pattern quietly matched as something shorter.
    #[test]
    fn a_filter_pattern_over_the_length_cap_is_refused_by_name() {
        let workflow = |pattern: &str| {
            GiteaWorkflow::parse(&format!(
                "on:\n  push:\n    branches:\n      - '{pattern}'\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
            ))
            .expect("the pattern parses; the validator judges it")
        };
        workflow(&"a".repeat(MAX_FILTER_PATTERN_BYTES))
            .validate_supported_triggers()
            .expect("a pattern exactly at the cap is accepted");
        let error = workflow(&"*a".repeat(MAX_FILTER_PATTERN_BYTES / 2 + 1))
            .validate_supported_triggers()
            .expect_err("a pattern past the cap must not reach the matcher")
            .to_string();
        let length = MAX_FILTER_PATTERN_BYTES + 2;
        for needle in [
            "push.branches".to_string(),
            format!("{length} bytes"),
            format!("{MAX_FILTER_PATTERN_BYTES}"),
        ] {
            assert!(error.contains(&needle), "missing {needle:?}: {error}");
        }
    }

    /// So does it with the number of patterns.
    #[test]
    fn a_filter_of_too_many_patterns_is_refused_by_name() {
        for key in ["branches", "tags-ignore", "paths", "paths-ignore"] {
            let workflow = |count: usize| {
                let patterns = "      - 'docs/**'\n".repeat(count);
                GiteaWorkflow::parse(&format!(
                    "on:\n  push:\n    {key}:\n{patterns}jobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
                ))
                .expect("the filter parses; the validator judges it")
            };
            workflow(MAX_FILTER_PATTERNS)
                .validate_supported_triggers()
                .expect("a filter exactly at the limit is accepted");
            let error = workflow(MAX_FILTER_PATTERNS + 1)
                .validate_supported_triggers()
                .expect_err("a filter past the limit is refused")
                .to_string();
            let said = format!(
                "push.{key}: {} patterns are more than the {MAX_FILTER_PATTERNS}",
                MAX_FILTER_PATTERNS + 1
            );
            assert!(error.contains(&said), "missing {said:?}: {error}");
        }
    }

    /// `!` only means something a list can give it: it excludes what an
    /// earlier pattern of the same list selected. The three shapes below cannot
    /// carry that meaning, and a pattern that cannot mean anything is refused
    /// by name rather than run as a literal — which is what it used to be,
    /// matching only a ref or path that physically opened with an exclamation
    /// mark (card_8dc2adb75578).
    #[test]
    fn filter_patterns_that_cannot_be_honoured_are_refused_by_name() {
        for (filter, expected) in [
            (
                "branches:\n      - '!main'",
                ["push.branches", "push.branches-ignore"],
            ),
            (
                "paths-ignore:\n      - '!docs/**'",
                ["push.paths-ignore", "!docs/**"],
            ),
            ("paths:\n      - 'docs\\'", ["push.paths", "escapes"]),
        ] {
            let yaml = format!(
                "on:\n  push:\n    {filter}\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
            );
            let workflow =
                GiteaWorkflow::parse(&yaml).expect("the pattern parses; the validator judges it");
            let error = workflow
                .validate_supported_triggers()
                .expect_err("a pattern that cannot mean anything must not be run as a literal")
                .to_string();
            for needle in expected {
                assert!(error.contains(needle), "missing {needle:?}: {error}");
            }
        }
    }

    /// The other side of the same gate: the shape `!` *is* for stays accepted.
    /// A refusal that also swallowed `['**', '!docs/**']` would trade a silent
    /// wrong run for a loud wrong rejection.
    #[test]
    fn a_negation_with_something_to_exclude_from_is_accepted() {
        let workflow = GiteaWorkflow::parse(
            "on:\n  push:\n    paths:\n      - '**'\n      - '!docs/**'\n    branches:\n      - 'release/**'\n      - '!release/wip'\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .expect("parse");
        workflow
            .validate_supported_triggers()
            .expect("an exclusion with a preceding selection is honoured, not refused");
    }

    /// `+`, `?` and `[…]` now implement GitHub's filter dialect linearly
    /// (card_6192557f2471), while malformed spellings of them are refused by
    /// name.
    #[test]
    fn filter_metacharacters_are_accepted_when_well_formed_and_refused_when_malformed() {
        for filter in [
            "tags:\n      - 'v[0-9]+.[0-9]+.[0-9]+'",
            "branches:\n      - 'release+'",
            "branches:\n      - 'releases?/**'",
            "tags-ignore:\n      - 'v1.?'",
        ] {
            let yaml = format!(
                "on:\n  push:\n    {filter}\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
            );
            GiteaWorkflow::parse(&yaml)
                .expect("parse")
                .validate_supported_triggers()
                .expect("well-formed GitHub filter metacharacters must be accepted");
        }

        for (filter, expected) in [
            (
                "tags:\n      - 'v1.[0-9'",
                vec!["push.tags", "v1.[0-9", "unclosed `[`"],
            ),
            (
                "branches:\n      - '+release'",
                vec!["push.branches", "+release", "without a preceding"],
            ),
            (
                "paths-ignore:\n      - 'c++/[a-z]*'",
                vec!["push.paths-ignore", "c++/[a-z]*", "without a preceding"],
            ),
            (
                "tags:\n      - 'v1.[9-0]'",
                vec!["push.tags", "v1.[9-0]", "reversed character range"],
            ),
            (
                "tags-ignore:\n      - '?v1'",
                vec!["push.tags-ignore", "?v1", "without a preceding"],
            ),
        ] {
            let yaml = format!(
                "on:\n  push:\n    {filter}\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
            );
            let workflow =
                GiteaWorkflow::parse(&yaml).expect("the pattern parses; the validator judges it");
            let error = workflow
                .validate_supported_triggers()
                .expect_err("a malformed filter pattern must be refused by name")
                .to_string();
            for needle in expected {
                assert!(error.contains(needle), "missing {needle:?}: {error}");
            }
        }
    }

    /// The escaped spelling `\+`, `\[` and `\?` stays accepted, and matches the
    /// character itself and nothing else.
    #[test]
    fn the_escaped_spelling_of_those_metacharacters_stays_accepted_and_matches() {
        let workflow = GiteaWorkflow::parse(
            "on:\n  push:\n    paths:\n      - 'c\\+\\+/**'\n      - 'src/\\[gen]/**'\n      - 'docs/faq\\?.md'\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .expect("parse");
        workflow
            .validate_supported_triggers()
            .expect("an escaped metacharacter is a literal");

        assert!(match_path_pattern("c++/main.cc", "c\\+\\+/**"));
        assert!(!match_path_pattern("cc/main.cc", "c\\+\\+/**"));
        assert!(match_path_pattern("src/[gen]/a.rs", "src/\\[gen]/**"));
        assert!(!match_path_pattern("src/g/a.rs", "src/\\[gen]/**"));
        assert!(match_path_pattern("docs/faq?.md", "docs/faq\\?.md"));
        assert!(!match_path_pattern("docs/faqx.md", "docs/faq\\?.md"));
    }

    /// `?` implements GitHub's filter dialect ("zero or one of the preceding
    /// character") and never the shell-glob meaning ("any one character").
    #[test]
    fn question_mark_follows_github_dialect_and_not_shell_glob() {
        let workflow = GiteaWorkflow::parse(
            "on:\n  push:\n    branches:\n      - 'v1.?'\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .expect("parse");
        workflow
            .validate_supported_triggers()
            .expect("`v1.?` is valid in GitHub's filter dialect");

        assert!(match_glob("v1", "v1.?"), "`?` makes `.` optional");
        assert!(match_glob("v1.", "v1.?"), "`?` matches one `.`");
        assert!(
            !match_glob("v1.0", "v1.?"),
            "`?` does not stand for any one character"
        );
        assert!(
            !match_glob("v1.?", "v1.?"),
            "unescaped `?` is a quantifier, not a literal"
        );
        assert!(
            !match_path_pattern("releaseX/deploy.sh", "release?/**"),
            "`release?/**` must never match `releaseX/deploy.sh`"
        );
    }

    #[test]
    fn trigger_input_schema_types_defaults_and_options_fail_by_qualified_key() {
        for (trigger, schema, expected) in [
            (
                "workflow_dispatch",
                "target:\n        type: boolean\n        default: staging",
                "workflow_dispatch.inputs.target.default must have type boolean",
            ),
            (
                "workflow_dispatch",
                "target:\n        type: choice",
                "workflow_dispatch.inputs.target.options",
            ),
            (
                "workflow_call",
                "target:\n        required: true",
                "workflow_call.inputs.target.type",
            ),
            (
                "workflow_call",
                "target:\n        type: choice\n        options: [one]",
                "workflow_call.inputs.target.type=choice",
            ),
        ] {
            let workflow = GiteaWorkflow::parse(&format!(
                "on:\n  {trigger}:\n    inputs:\n      {schema}\njobs:\n  build:\n    steps:\n      - run: echo ok\n"
            ))
            .expect("the semantic validator must retain the qualified input path");
            let error = workflow
                .validate_supported_triggers()
                .expect_err("an invalid trigger input schema must be refused")
                .to_string();
            assert!(error.contains(expected), "missing {expected:?}: {error}");
        }
    }

    #[test]
    fn every_supported_event_filter_key_stays_accepted() {
        let workflow = GiteaWorkflow::parse(
            r#"
on:
  push:
    branches: [main]
    branches-ignore: [legacy]
    tags: ['v*']
    tags-ignore: ['v0.*']
    paths: ['src/**']
    paths-ignore: ['docs/**']
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
"#,
        )
        .expect("all supported event filters parse");

        workflow
            .validate_supported_triggers()
            .expect("all supported event filters validate");
        let WorkflowTriggers::Single(trigger) = workflow.on else {
            panic!("the mapped `on:` form must stay mapped");
        };
        let filter = trigger.push.expect("push filter");
        assert!(
            [
                filter.branches,
                filter.branches_ignore,
                filter.tags,
                filter.tags_ignore,
                filter.paths,
                filter.paths_ignore,
            ]
            .into_iter()
            .all(|value| value.is_some()),
            "all six supported filters must survive deserialization"
        );
        assert!(filter.other.is_empty());
    }

    /// card_e949057aaa0d: a natively-implemented action must be honest about
    /// which of its inputs it implements.
    ///
    /// `actions/checkout` was skipped whole, so every `with:` key on it was
    /// accepted and dropped — a job asking to check out a different ref ran
    /// green against the pipeline's commit and reported nothing.
    #[test]
    fn checkout_inputs_the_workspace_cannot_honour_are_rejected_by_name() {
        let yml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          ref: release
          submodules: true
      - run: cargo build
"#;
        let workflow = GiteaWorkflow::parse(yml).unwrap();
        let error = workflow
            .validate_supported_actions()
            .unwrap_err()
            .to_string();
        assert!(error.contains("input 'ref'"), "{error}");
        assert!(error.contains("input 'submodules'"), "{error}");
        assert!(
            error.contains("supported: fetch-depth"),
            "the message must say what IS honoured: {error}"
        );
    }

    /// The one checkout input the workspace does satisfy: the worktree carries
    /// the repository's full history at the pipeline commit, so any requested
    /// depth is already met.
    #[test]
    fn checkout_fetch_depth_is_accepted() {
        let yml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - run: cargo build
"#;
        GiteaWorkflow::parse(yml)
            .unwrap()
            .validate_supported_actions()
            .expect("fetch-depth is met by the pipeline worktree");
    }

    /// `actions/cache` reads `path`, `key`, `restore-keys`, `fail-on-cache-miss`,
    /// and `lookup-only`; unsupported inputs such as `enableCrossOsArchive` and
    /// `save-always` are rejected by name.
    #[test]
    fn cache_inputs_beyond_path_and_key_are_rejected_by_name() {
        let yml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/cache@v4
        with:
          path: target
          key: build-${{ github.sha }}
          enableCrossOsArchive: true
          save-always: true
      - run: cargo build
"#;
        let workflow = GiteaWorkflow::parse(yml).unwrap();
        let error = workflow
            .validate_supported_actions()
            .unwrap_err()
            .to_string();
        assert!(error.contains("input 'enableCrossOsArchive'"), "{error}");
        assert!(error.contains("input 'save-always'"), "{error}");
        assert!(
            error.contains("supported: path, key, restore-keys, fail-on-cache-miss, lookup-only"),
            "{error}"
        );

        // GitHub docs Cargo, Node, Python, Go cache patterns + restore/save are accepted.
        let supported = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - id: cargo
        uses: actions/cache@v4
        with:
          path: |
            ~/.cargo/bin/
            target/
          key: ${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}
          restore-keys: |
            ${{ runner.os }}-cargo-
      - id: node
        uses: actions/cache/restore@v4
        with:
          path: ~/.npm
          key: ${{ runner.os }}-node-${{ hashFiles('**/package-lock.json') }}
          restore-keys: ${{ runner.os }}-node-
          fail-on-cache-miss: false
          lookup-only: false
      - uses: actions/cache/save@v4
        if: always() && steps.node.outputs.cache-hit != 'true'
        with:
          path: ~/.npm
          key: ${{ steps.node.outputs.cache-primary-key }}
      - run: cargo build
        if: hashFiles('**/Cargo.lock') != '' && runner.os == 'Linux'
"#;
        GiteaWorkflow::parse(supported)
            .unwrap()
            .validate_supported_actions()
            .expect("actions/cache with runner.os, hashFiles, restore-keys, /restore, /save must be accepted");

        // Job-level if: still refuses hashFiles() and runner.os.
        let bad_job_if = r#"
on: push
jobs:
  build:
    if: hashFiles('**/Cargo.lock') != ''
    steps:
      - run: echo hi
"#;
        assert!(GiteaWorkflow::parse(bad_job_if)
            .unwrap()
            .validate_supported_actions()
            .is_err());
    }

    /// `container.options` is raw `docker run` flags, and the runner's sandbox
    /// is built out of exactly those. There is no partial support to offer.
    #[test]
    fn container_options_are_rejected_rather_than_dropped() {
        let yml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: rust:1.75
      options: --privileged -v /var/run/docker.sock:/var/run/docker.sock
    steps:
      - run: cargo build
"#;
        let workflow = GiteaWorkflow::parse(yml).unwrap();
        let error = workflow
            .validate_supported_actions()
            .unwrap_err()
            .to_string();
        assert!(error.contains("container.options"), "{error}");
    }

    /// `container.env` is honoured instead: the runner turns a job's variables
    /// into the container's environment, which is what the key means.
    #[test]
    fn container_env_reaches_the_job_variables() {
        let yml = r#"
on: push
env:
  SHARED: workflow
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: rust:1.75
      env:
        RUSTFLAGS: "-D warnings"
        SHARED: container
    steps:
      - run: cargo build
"#;
        let workflow = GiteaWorkflow::parse(yml).unwrap();
        workflow
            .validate_supported_actions()
            .expect("container.env is supported, not refused");
        let ctx = WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        };
        let job = workflow
            .to_ci_config(&ctx)
            .jobs
            .swap_remove("build")
            .unwrap();
        let variables = job.variables.expect("container env must become variables");
        assert_eq!(
            variables.get("RUSTFLAGS").map(String::as_str),
            Some("-D warnings")
        );
        assert_eq!(
            variables.get("SHARED").map(String::as_str),
            Some("workflow"),
            "workflow-level env wins over the container's"
        );
    }

    #[test]
    fn env_expressions_use_the_narrowest_declared_scope() {
        let yml = r#"
on: push
env:
  MODE: workflow
jobs:
  job-override:
    runs-on: ubuntu-latest
    env:
      MODE: job
    steps:
      - run: echo "job=${{ env.MODE }}"
  step-override:
    runs-on: ubuntu-latest
    env:
      MODE: job
    steps:
      - env:
          MODE: step
        run: echo "step=${{ env.MODE }}"
"#;
        let workflow = GiteaWorkflow::parse(yml).unwrap();
        workflow
            .validate_supported_actions()
            .expect("workflow, job, and step env expressions are supported");
        let config = workflow.to_ci_config(&test_context());

        let job_script = config.jobs["job-override"].script.join("\n");
        assert!(job_script.contains("echo \"job=job\""), "{job_script}");

        let step_script = config.jobs["step-override"].script.join("\n");
        assert!(
            step_script.contains("export MODE=\"step\""),
            "{step_script}"
        );
        assert!(step_script.contains("echo \"step=step\""), "{step_script}");
    }

    /// A step's `env:` is a declaration about *that* step. The flat job script
    /// used to append its `export`s and leave them standing, so the next step
    /// ran with variables no workflow line ever gave it — and the only way the
    /// author could find out was a command behaving differently than written.
    #[cfg(unix)]
    #[test]
    fn step_env_ends_with_the_step_that_declared_it() {
        let workflow = GiteaWorkflow::parse(
            r#"
on: push
env:
  MODE: workflow
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      MODE: job
    steps:
      - env:
          MODE: step
          MESSAGE: hello world
        run: |
          test "$MODE" = step
          test "$MESSAGE" = "hello world"
          export ESCAPEE=leaked
          cd /
      - run: |
          test "$MODE" = job
          test -z "${MESSAGE-}"
          test -z "${ESCAPEE-}"
          test -f workspace-marker
"#,
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let config = workflow.to_ci_config(&test_context());
        let job = &config.jobs["build"];

        // What the runner hands the shell as the process environment: the job
        // scope lives here, so a leaking step scope is the only way step two
        // could see anything else.
        let variables = job
            .variables
            .clone()
            .expect("job-level env becomes job variables");
        assert_eq!(variables.get("MODE").map(String::as_str), Some("job"));

        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("workspace-marker"), "ok").unwrap();
        let script = job.script.join("\n");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .current_dir(workspace.path())
            .env_clear()
            .envs(&variables)
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "script leaked step state into the following step:\n{script}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn unsupported_actions_are_rejected_instead_of_silently_skipped() {
        let yml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
"#;
        let workflow = GiteaWorkflow::parse(yml).unwrap();
        let error = workflow.validate_supported_actions().unwrap_err();
        assert!(error.to_string().contains("actions/setup-node@v4"));
        assert!(error.to_string().contains(".plombir-git-ci.yml"));
    }

    #[cfg(unix)]
    #[test]
    fn working_directories_execute_in_isolated_step_subshells() {
        let workspace = tempfile::tempdir().unwrap();
        for directory in ["step dir", "default dir", "override dir"] {
            std::fs::create_dir(workspace.path().join(directory)).unwrap();
        }
        std::fs::write(workspace.path().join("workspace-marker"), "ok").unwrap();
        std::fs::write(workspace.path().join("step dir/local-marker"), "ok").unwrap();
        std::fs::write(workspace.path().join("default dir/default-marker"), "ok").unwrap();
        std::fs::write(workspace.path().join("override dir/override-marker"), "ok").unwrap();

        let workflow = GiteaWorkflow::parse(
            r#"
on: push
jobs:
  isolated:
    steps:
      - run: test -f local-marker
        working-directory: step dir
      - run: test -f workspace-marker
  defaults:
    defaults:
      run:
        working-directory: default dir
    steps:
      - run: test -f default-marker
      - run: test -f override-marker
        working-directory: override dir
"#,
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let config = workflow.to_ci_config(&test_context());

        for job_name in ["isolated", "defaults"] {
            let script = config.jobs[job_name].script.join("\n");
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script)
                .current_dir(workspace.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{job_name} script failed:\n{script}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn working_directory_precedence_is_step_then_job_then_workflow() {
        let workspace = tempfile::tempdir().unwrap();
        for directory in ["workflow dir", "job dir", "step dir"] {
            std::fs::create_dir(workspace.path().join(directory)).unwrap();
            std::fs::write(workspace.path().join(directory).join("marker"), "ok").unwrap();
        }

        let workflow = GiteaWorkflow::parse(
            r#"
on: push
defaults:
  run:
    working-directory: workflow dir
jobs:
  inherited:
    steps:
      - run: test -f marker
  overridden:
    defaults:
      run:
        working-directory: job dir
    steps:
      - run: test -f marker
      - run: test -f marker
        working-directory: step dir
"#,
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let config = workflow.to_ci_config(&test_context());

        for job_name in ["inherited", "overridden"] {
            let script = config.jobs[job_name].script.join("\n");
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script)
                .current_dir(workspace.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{job_name} script failed:\n{script}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn reusable_workflow_defaults_stay_scoped_to_their_declaring_file() {
        let workspace = tempfile::tempdir().unwrap();
        for (directory, marker) in [
            ("caller dir", "caller-marker"),
            ("called dir", "called-marker"),
            ("job dir", "job-marker"),
            ("nested dir", "nested-marker"),
        ] {
            let directory = workspace.path().join(directory);
            std::fs::create_dir(&directory).unwrap();
            std::fs::write(directory.join(marker), "ok").unwrap();
        }
        std::fs::write(workspace.path().join("workspace-marker"), "ok").unwrap();

        let caller = GiteaWorkflow::parse(
            r#"
on: push
defaults:
  run:
    working-directory: caller dir
jobs:
  local:
    steps:
      - run: test -f caller-marker
  shared:
    uses: ./.gitea/workflows/shared.yml
"#,
        )
        .unwrap();
        let sources = HashMap::from([
            (
                "shared.yml".into(),
                r#"
on: workflow_call
defaults:
  run:
    working-directory: called dir
jobs:
  inherited:
    steps:
      - run: test -f called-marker
  overridden:
    defaults:
      run:
        working-directory: job dir
    steps:
      - run: test -f job-marker
  nested-own:
    uses: ./.gitea/workflows/nested-own.yml
  nested-root:
    uses: ./.gitea/workflows/nested-root.yml
"#
                .into(),
            ),
            (
                "nested-own.yml".into(),
                r#"
on: workflow_call
defaults:
  run:
    working-directory: nested dir
jobs:
  check:
    steps:
      - run: test -f nested-marker
"#
                .into(),
            ),
            (
                "nested-root.yml".into(),
                r#"
on: workflow_call
jobs:
  check:
    steps:
      - run: test -f workspace-marker
"#
                .into(),
            ),
        ]);
        let expanded = caller
            .expand_local_reusable_workflows(".gitea/workflows", &sources, &RunValues::default())
            .unwrap();
        let config = expanded.to_ci_config(&test_context());

        for job_name in [
            "local",
            "shared/inherited",
            "shared/overridden",
            "shared/nested-own/check",
            "shared/nested-root/check",
        ] {
            let script = config.jobs[job_name].script.join("\n");
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script)
                .current_dir(workspace.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{job_name} used defaults from another workflow:\n{script}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// card_c8b3fa9f0ebc: a step's own policy keys are honoured now that a step
    /// is its own process — and a value nothing can honour is still refused by
    /// the key it was written under, never dropped.
    #[test]
    fn step_policies_are_honoured_or_refused_by_name() {
        for (key, value) in [
            ("shell", "python"),
            ("shell", "bash"),
            ("shell", "sh"),
            ("shell", "pwsh"),
            ("shell", "'python3 {0}'"),
            ("id", "compile"),
            ("id", "_build-2"),
            ("continue-on-error", "true"),
            ("continue-on-error", "false"),
            ("timeout-minutes", "5"),
            ("if", "always()"),
            ("if", "failure() && github.ref == 'refs/heads/main'"),
        ] {
            let yaml = format!(
                "on: push\njobs:\n  build:\n    steps:\n      - run: echo ok\n        {key}: {value}\n"
            );
            let workflow = GiteaWorkflow::parse(&yaml).unwrap();
            workflow
                .validate_supported_actions()
                .unwrap_or_else(|error| panic!("`{key}: {value}` must be honoured: {error:#}"));
        }
        for at in ["job", "workflow"] {
            let yaml = if at == "job" {
                "on: push\njobs:\n  build:\n    defaults:\n      run:\n        shell: bash\n    steps:\n      - run: echo ok\n"
            } else {
                "on: push\ndefaults:\n  run:\n    shell: bash\njobs:\n  build:\n    steps:\n      - run: echo ok\n"
            };
            GiteaWorkflow::parse(yaml)
                .unwrap()
                .validate_supported_actions()
                .unwrap_or_else(|error| {
                    panic!("{at} defaults.run.shell must be honoured: {error:#}")
                });
        }

        for (step, named) in [
            ("      - run: echo ok\n        shell: cmd\n", "Windows shell"),
            ("      - run: echo ok\n        shell: zsh\n", "has no `{0}`"),
            ("      - run: echo ok\n        shell: '{0} python'\n", "must start with the program"),
            ("      - run: echo ok\n        id: 1st\n", "id `1st` must start with a letter"),
            (
                "      - run: echo one\n        id: same\n      - run: echo two\n        id: same\n",
                "step id `same` is used twice",
            ),
            (
                "      - run: echo ok\n        continue-on-error: ${{ matrix.experimental }}\n",
                "continue-on-error must be true or false",
            ),
            ("      - run: echo ok\n        timeout-minutes: 0\n", "timeout-minutes must be a whole number"),
            ("      - run: echo ok\n        timeout-minutes: 2.5\n", "timeout-minutes must be a whole number"),
            ("      - run: echo ok\n        timeout-minutes: 1441\n", "from 1 to 1440"),
            ("      - uses: actions/checkout@v4\n        shell: bash\n", "shell without run"),
            (
                "      - uses: actions/checkout@v4\n        timeout-minutes: 5\n",
                "timeout-minutes without run",
            ),
            (
                "      - uses: actions/cache@v4\n        if: always()\n        with:\n          key: deps\n          path: out\n",
                "cannot run after a failure",
            ),
            ("      - run: echo ok\n        if: unknownFunc('x')\n", "unsupported step condition"),
        ] {
            let yaml = format!("on: push\njobs:\n  build:\n    steps:\n{step}");
            let error = format!(
                "{:#}",
                GiteaWorkflow::parse(&yaml)
                    .unwrap()
                    .validate_supported_actions()
                    .expect_err(&format!("`{step}` must be refused"))
            );
            assert!(error.contains(named), "`{step}`: expected `{named}` in: {error}");
        }
        let error = format!(
            "{:#}",
            GiteaWorkflow::parse(
                "on: push\ndefaults:\n  run:\n    shell: powershell\njobs:\n  build:\n    steps:\n      - run: echo ok\n",
            )
            .unwrap()
            .validate_supported_actions()
            .expect_err("a Windows default shell is refused")
        );
        assert!(error.contains("defaults.run.shell"), "{error}");
    }

    /// Each `run:` step becomes a step a runner executes on its own, carrying
    /// exactly what the workflow said about it — and the default shell, which
    /// the step inherits from the closest `defaults.run.shell`.
    #[test]
    fn each_run_step_becomes_a_step_of_its_own() {
        let workflow = GiteaWorkflow::parse(
            "on: push\ndefaults:\n  run:\n    shell: sh\njobs:\n  build:\n    defaults:\n      run:\n        shell: bash\n        working-directory: app\n    env:\n      JOB: job\n    steps:\n      - uses: actions/checkout@v4\n      - name: Compile\n        id: compile\n        run: make\n        env:\n          MODE: ${{ github.ref }}\n        timeout-minutes: 7\n      - run: |\n          make test\n          make lint\n        shell: python\n        continue-on-error: true\n        if: failure()\n        working-directory: tests\n",
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let config = workflow.to_ci_config(&test_context());
        let steps = config.jobs["build"]
            .steps
            .as_ref()
            .expect("an Actions job has steps");
        assert_eq!(
            steps.len(),
            2,
            "checkout is the workspace, not a step: {steps:?}"
        );

        assert_eq!(steps[0].name, "Compile");
        assert_eq!(steps[0].id.as_deref(), Some("compile"));
        assert_eq!(steps[0].run, "make");
        assert_eq!(
            steps[0].shell.as_deref(),
            Some("bash"),
            "the job's default wins"
        );
        assert_eq!(steps[0].working_directory.as_deref(), Some("app"));
        assert_eq!(
            steps[0].env.get("MODE").map(String::as_str),
            Some("${CI_REF}")
        );
        assert!(
            !steps[0].env.contains_key("JOB"),
            "job env travels on the job"
        );
        assert_eq!(steps[0].timeout_minutes, Some(7));
        assert!(!steps[0].continue_on_error);
        assert_eq!(steps[0].condition, None);

        assert_eq!(
            steps[1].name, "Run make test",
            "GitHub's label for an unnamed step"
        );
        assert_eq!(steps[1].shell.as_deref(), Some("python"));
        assert_eq!(steps[1].working_directory.as_deref(), Some("tests"));
        assert!(steps[1].continue_on_error);
        assert_eq!(steps[1].condition.as_deref(), Some("failure()"));
        assert_eq!(steps[1].timeout_minutes, None);

        let native: CiConfig = rg_core::yaml::from_str("build:\n  script:\n    - make\n").unwrap();
        assert!(
            native.jobs["build"].steps.is_none(),
            "a native job runs its script as one program"
        );
    }

    /// card_1896cfed00da: what `environment:` cannot mean is refused by its key.
    #[test]
    fn an_environment_is_refused_by_its_key() {
        let refusal = |environment: &str| {
            let yaml = format!(
                "on: push\njobs:\n  lint:\n    steps:\n      - run: echo ok\n  build:\n    environment:\n{environment}    steps:\n      - id: ship\n        run: echo ok\n"
            );
            GiteaWorkflow::parse(&yaml)
                .and_then(|workflow| workflow.validate_supported_actions())
                .err()
                .map(|error| format!("{error:#}"))
        };
        for (environment, named) in [
            ("      url: https://a.example\n", "environment.name"),
            (
                "      name: a\n      reviewers: b\n",
                "environment.reviewers. Supported fields",
            ),
            ("      name: a\n      url: 1\n", "environment.url must be a string"),
            ("      name: a\n      url:\n", "environment.url must be a string"),
            (
                "      name: a\n      deployment: maybe\n",
                "environment.deployment must be true, false or an expression, got `\"maybe\"`",
            ),
            (
                "      name: a\n      deployment: 0\n",
                "environment.deployment must be true, false or an expression, got `0`",
            ),
            (
                "      name: a\n      url: https://${{ secrets.HOST }}\n",
                "build: environment.url expression `secrets.HOST`",
            ),
            (
                "      name: a\n      url: https://${{ job.status }}\n",
                "build: environment.url expression `job.status`",
            ),
            (
                "      name: a\n      url: https://${{ github.ref_name || 'x' }}\n",
                "it reads one name of",
            ),
            (
                "      name: a\n      url: https://${{ steps.nope.outputs.x }}\n",
                "build: environment.url expression `steps.nope.outputs.x`: no step of this job has the id `nope`",
            ),
            (
                "      name: a\n      url: https://${{ needs.lint.outputs.x }}\n",
                "`lint` is not a job this job needs",
            ),
            (
                "      name: a\n      deployment: ${{ steps.ship.outcome == 'success' }}\n",
                "build: environment.deployment `steps.ship.outcome == 'success'`",
            ),
            (
                "      name: a\n      deployment: ${{ env.RECORD }}\n",
                "build: environment.deployment `env.RECORD`",
            ),
            (
                "      name: a\n      deployment: ${{ success() }}\n",
                "success() has a meaning only in an `if:`",
            ),
            (
                "      name: a\n      deployment: ${{ needs.lint.result == 'success' }}\n",
                "build: environment.deployment `needs.lint.result",
            ),
        ] {
            let error = refusal(environment).unwrap_or_else(|| panic!("{environment} was taken"));
            assert!(error.contains(named), "{environment}: {error}");
        }
        for environment in [
            "      name: a\n      deployment: false\n",
            "      name: a\n      deployment: 'False'\n",
            "      name: a\n      url: ''\n",
            "      name: a\n      url: https://${{ steps.ship.outputs.x }}/${{ env.X }}/${{ matrix.y }}/${{ github.sha }}\n      deployment: ${{ github.ref_name == 'main' && strategy.job-index == 0 }}\n",
        ] {
            assert_eq!(refusal(environment), None, "{environment}");
        }
    }

    /// card_5013aa8fca9e: a `steps.*` / `needs.*` reference names a step or a
    /// job, and one that names nothing is refused by that name at parse time —
    /// GitHub would hand the step an empty string instead.
    #[test]
    fn cache_runtime_references_inside_functions_and_bracket_outputs() {
        for expr in [
            "format('{0}', steps.later.outputs.key)",
            "format('{0}', needs.missing.outputs.key)",
        ] {
            let yaml="on: push\njobs:\n  build:\n    steps:\n      - uses: actions/cache@v4\n        with:\n          key: ${{ EXPR }}\n          path: out\n      - id: later\n        run: echo ok\n".replace("EXPR",expr);
            let error = GiteaWorkflow::parse(&yaml)
                .unwrap()
                .validate_supported_actions()
                .unwrap_err()
                .to_string();
            assert!(error.contains("with.key"), "{error}");
        }
        for reference in [
            "steps['c'].outputs.cache-matched-key",
            "steps.c.outputs['cache-primary-key']",
        ] {
            let yaml="on: push\njobs:\n  build:\n    steps:\n      - id: c\n        uses: actions/cache@v4\n        with: {path: out, key: test}\n      - if: REF != ''\n        run: echo ok\n".replace("REF",reference);
            let wf = GiteaWorkflow::parse(&yaml).unwrap();
            wf.validate_supported_actions().unwrap();
            let config = wf.to_ci_config(&test_context());
            assert!(config.jobs["build"]
                .action_templates
                .as_ref()
                .unwrap()
                .variant_actions
                .iter()
                .any(|a| a.cache_action.is_some()));
        }
    }

    #[test]
    fn runtime_references_must_name_a_step_or_job_that_has_a_value() {
        for (jobs, named) in [
            (
                "  build:\n    steps:\n      - run: echo ${{ steps.versoin.outputs.number }}\n      - id: version\n        run: echo number=1 >> $GITHUB_OUTPUT\n",
                "build: step 1 run expression `steps.versoin.outputs.number`: `versoin` — no step of this job has that id",
            ),
            (
                "  build:\n    steps:\n      - run: echo ${{ steps.version.outputs.number }}\n      - id: version\n        run: echo number=1 >> $GITHUB_OUTPUT\n",
                "`version` — only a step that ran before this one has a value",
            ),
            (
                "  build:\n    steps:\n      - run: echo ok\n        if: steps.gone.outcome == 'success'\n",
                "build: step 1 if expression `steps.gone.outcome`",
            ),
            (
                "  build:\n    steps:\n      - run: echo ${{ needs.lint.outputs.ok }}\n",
                "`lint` is not a job this job needs — it needs no job",
            ),
            (
                "  lint:\n    steps:\n      - run: echo ok\n  build:\n    needs: lint\n    steps:\n      - run: echo ${{ needs.test.result }}\n",
                "`test` is not a job this job needs — it needs lint",
            ),
            (
                "  build:\n    env:\n      V: ${{ steps.version.outputs.number }}\n    steps:\n      - id: version\n        run: echo number=1 >> $GITHUB_OUTPUT\n",
                "build: env.V expression `steps.version.outputs.number`: a job variable is set before the job's first step runs",
            ),
            (
                "  build:\n    outputs:\n      version: ${{ steps.nope.outputs.number }}\n    steps:\n      - run: echo ok\n",
                "build: outputs.version expression `steps.nope.outputs.number`: no step of this job has the id `nope`",
            ),
            (
                "  build:\n    outputs:\n      version: ${{ github.sha }}\n    steps:\n      - run: echo ok\n",
                "a job output reads `steps.*`, `needs.*` and `env.*`",
            ),
            (
                "  lint:\n    steps:\n      - run: echo ok\n  build:\n    needs: lint\n    if: needs.test.result == 'success'\n    steps:\n      - run: echo ok\n",
                "build: if expression `needs.test.result`: `test` is not a job this job needs — it needs lint",
            ),
            (
                "  lint:\n    steps:\n      - run: echo ok\n  build:\n    needs: lint\n    if: steps.a.outputs.b == 'x'\n    steps:\n      - run: echo ok\n",
                "build: unsupported job condition steps.a.outputs.b == 'x'",
            ),
            (
                "  build:\n    if: needs.lint.result == 'success'\n    steps:\n      - run: echo ok\n",
                "build: unsupported job condition needs.lint.result == 'success'",
            ),
            (
                "  lint:\n    steps:\n      - run: echo ok\n  build:\n    needs: lint\n    runs-on: ${{ needs.lint.outputs.os }}\n    steps:\n      - run: echo ok\n",
                "runs-on expression `needs.lint.outputs.os`",
            ),
            (
                "  build:\n    steps:\n      - run: echo \"::set-output name=v::1\"\n",
                "build: step 1 run uses the `::set-output` workflow command",
            ),
        ] {
            let yaml = format!("on: push\njobs:\n{jobs}");
            let error = format!(
                "{:#}",
                GiteaWorkflow::parse(&yaml)
                    .unwrap()
                    .validate_supported_actions()
                    .expect_err(&format!("`{jobs}` must be refused"))
            );
            assert!(error.contains(named), "`{jobs}`: expected `{named}` in: {error}");
        }
        let error = format!(
            "{:#}",
            GiteaWorkflow::parse("on: push\nenv:\n  V: ${{ needs.a.result }}\njobs:\n  a:\n    steps:\n      - run: echo ok\n")
                .unwrap()
                .validate_supported_actions()
                .expect_err("a workflow variable is set before anything ran")
        );
        assert!(
            error.contains("env.V expression `needs.a.result`: nothing has run"),
            "{error}"
        );
        // card_8a48a54066a7: a job's `if:` reads what the jobs it needs left.
        GiteaWorkflow::parse(
            "on: push\njobs:\n  changes:\n    outputs:\n      backend: ${{ steps.f.outputs.backend }}\n    steps:\n      - id: f\n        run: echo backend=true >> $GITHUB_OUTPUT\n  backend:\n    needs: changes\n    if: needs.changes.outputs.backend == 'true' && needs.changes.result == 'success'\n    steps:\n      - run: echo ok\n",
        )
        .unwrap()
        .validate_supported_actions()
        .expect("a job condition over what a needed job left is honoured");
    }

    /// card_d97de416d0b0: `strategy` takes `matrix`, `fail-fast` and
    /// `max-parallel`, and each one it cannot honour is refused by job and key.
    #[test]
    fn strategy_keys_are_honoured_or_refused_by_name() {
        let workflow = GiteaWorkflow::parse(
            "on: push\njobs:\n  setup:\n    steps:\n      - run: echo ok\n  test:\n    needs: setup\n    strategy:\n      fail-fast: false\n      max-parallel: 2\n      matrix:\n        os: ${{ fromJSON(needs.setup.outputs.os) }}\n        include: [{os: linux, big: true}]\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let config = workflow.to_ci_config(&test_context());
        let test = &config.jobs["test"];
        assert_eq!(
            test.matrix_strategy,
            Some(crate::matrix::MatrixStrategy {
                fail_fast: false,
                max_parallel: Some(2)
            })
        );
        assert_eq!(
            test.actions_matrix
                .as_ref()
                .unwrap()
                .needs_outputs()
                .iter()
                .map(|reference| reference.to_string())
                .collect::<Vec<_>>(),
            ["needs.setup.outputs.os"]
        );
        assert_eq!(
            config.jobs["setup"].matrix_strategy, None,
            "a job without a matrix has no strategy to keep"
        );

        for (strategy, named) in [
            (
                "      fail-fast: ${{ github.ref == 'refs/heads/main' }}\n      matrix:\n        os: [linux]\n",
                "job 'test' strategy.fail-fast must be true or false",
            ),
            (
                "      max-parallel: 0\n      matrix:\n        os: [linux]\n",
                "job 'test' strategy.max-parallel must be a whole number of at least 1",
            ),
            (
                "      matrix: ${{ fromJSON(secrets.MATRIX) }}\n",
                "job 'test' strategy.matrix `${{ fromJSON(secrets.MATRIX) }}` is not a matrix this engine can read",
            ),
            (
                "      matrix:\n        os: ${{ matrix.other }}\n",
                "job 'test' strategy.matrix.os `${{ matrix.other }}` is not a matrix this engine can read",
            ),
            (
                "      matrix:\n        include: [linux]\n",
                "job 'test' strategy.matrix.include[0] must be a mapping",
            ),
            (
                "      matrix:\n        os: [linux]\n      parallelism: 3\n",
                "parallelism",
            ),
        ] {
            let yaml = format!(
                "on: push\njobs:\n  test:\n    strategy:\n{strategy}    steps:\n      - run: echo ok\n"
            );
            let error = format!(
                "{:#}",
                GiteaWorkflow::parse(&yaml).expect_err(&format!("`{strategy}` must be refused"))
            );
            assert!(error.contains(named), "`{strategy}`: expected `{named}` in: {error}");
        }

        let error = format!(
            "{:#}",
            GiteaWorkflow::parse(
                "on: push\njobs:\n  setup:\n    steps:\n      - run: echo ok\n  test:\n    strategy:\n      matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}\n    steps:\n      - run: echo ok\n",
            )
            .unwrap()
            .validate_supported_actions()
            .expect_err("a matrix can only read a job this one needs")
        );
        assert!(
            error.contains(
                "test: strategy.matrix expression `needs.setup.outputs.matrix`: `setup` is not a job this job needs — it needs no job"
            ),
            "{error}"
        );
    }

    /// card_bc6676ec0ae3: `services:` reaches the runner as data on the job's
    /// context — the secret and the matrix value as `${NAME}` the runner fills
    /// from the job's own variables, the health check as checked flags.
    #[test]
    fn services_travel_to_the_runner_on_the_jobs_context() {
        let workflow = GiteaWorkflow::parse(
            "on: push\njobs:\n  test:\n    strategy:\n      matrix:\n        pg: ['16']\n    container:\n      image: postgres:16\n    services:\n      postgres:\n        image: postgres:${{ matrix.pg }}\n        env:\n          POSTGRES_PASSWORD: ${{ secrets.PG_PASSWORD }}\n        ports:\n          - 5432\n          - '6543:5432'\n        options: >-\n          --health-cmd pg_isready\n          --health-interval 10s\n        credentials:\n          username: bot\n          password: ${{ secrets.REGISTRY_TOKEN }}\n    steps:\n      - run: pg_isready -h postgres\n",
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let config = workflow.to_ci_config(&test_context());

        let services = &config.jobs["test"].job_context.as_ref().unwrap().services;
        assert_eq!(services.len(), 1);
        let postgres = &services[0];
        assert_eq!(postgres.key, "postgres");
        assert_eq!(postgres.image, "postgres:${MATRIX_PG}");
        assert_eq!(postgres.env["POSTGRES_PASSWORD"], "${PG_PASSWORD}");
        assert_eq!(
            postgres.ports,
            [
                rg_process::ci_services::parse_port("5432").unwrap(),
                rg_process::ci_services::parse_port("6543:5432").unwrap()
            ]
        );
        assert_eq!(
            postgres.health,
            ["--health-cmd=pg_isready", "--health-interval=10s"]
        );
        let credentials = postgres.credentials.as_ref().unwrap();
        assert_eq!(credentials.username, "bot");
        assert_eq!(credentials.password, "${REGISTRY_TOKEN}");
    }

    /// What `services:` cannot honour is refused by its qualified key, before
    /// a runner pulls anything.
    #[test]
    fn a_service_that_would_open_the_sandbox_or_cannot_run_is_refused_by_name() {
        let refusal = |service: &str| {
            let yaml = format!(
                "on: push\njobs:\n  test:\n    services:\n{service}    steps:\n      - run: true\n"
            );
            match GiteaWorkflow::parse(&yaml) {
                Err(error) => format!("{error:#}"),
                Ok(workflow) => format!(
                    "{:#}",
                    workflow
                        .validate_supported_actions()
                        .expect_err("the service must be refused")
                ),
            }
        };
        for (service, named) in [
            (
                "      db:\n        image: postgres\n        options: --privileged\n",
                "test: services.db.options `--privileged`",
            ),
            (
                "      db:\n        image: postgres\n        options: --health-cmd true --network host\n",
                "`--network`",
            ),
            (
                "      db:\n        image: postgres\n        ports: ['0.0.0.0:5432:5432']\n",
                "test: services.db.ports",
            ),
            (
                "      db:\n        image: postgres\n        volumes: ['/:/host']\n",
                "volumes",
            ),
            ("      db.primary:\n        image: postgres\n", "test: services.db.primary"),
            (
                "      db:\n        image: '--privileged'\n",
                "test: services.db.image",
            ),
            (
                "      db:\n        image: postgres\n        env:\n          X: ${{ steps.a.outputs.b }}\n",
                "test: services.db.env.X",
            ),
            (
                "      db:\n        image: postgres\n        env:\n          Y: ${{ needs.build.outputs.v }}\n",
                "test: services.db.env.Y expression `needs.build.outputs.v`",
            ),
            (
                "      db:\n        image: postgres\n        env:\n          LD_PRELOAD: x\n",
                "test: services.db.env.LD_PRELOAD",
            ),
            (
                "      db:\n        image: postgres\n        credentials:\n          username: u\n          password: ''\n",
                "test: services.db.credentials",
            ),
        ] {
            let error = refusal(service);
            assert!(error.contains(named), "{named:?} not named in: {error}");
        }
    }

    /// What a job's steps and its `outputs:` read stays a `${{ }}` the runner
    /// fills in, and the job carries the map from the ids it reads `needs.*`
    /// by to the jobs those name.
    #[test]
    fn outputs_and_needs_travel_to_the_runner_unresolved() {
        let workflow = GiteaWorkflow::parse(
            "on: push\nenv:\n  PREFIX: v\njobs:\n  build:\n    outputs:\n      version: ${{ env.PREFIX }}${{ steps.version.outputs.number }}\n    steps:\n      - id: version\n        run: echo number=1.2.3 >> \"$GITHUB_OUTPUT\"\n      - run: echo ${{ steps.version.outputs.number }}\n        if: steps.version.outputs.number != ''\n  deploy:\n    needs: build\n    env:\n      VERSION: ${{ needs.build.outputs.version }}\n    steps:\n      - run: echo ${{ needs.build.outputs.version }} ${{ needs.build.result }}\n",
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let config = workflow.to_ci_config(&test_context());

        let build = &config.jobs["build"];
        let steps = build.steps.as_ref().unwrap();
        assert_eq!(steps[1].run, "echo ${{ steps.version.outputs.number }}");
        assert_eq!(
            steps[1].condition.as_deref(),
            Some("steps.version.outputs.number != ''")
        );
        let context = build
            .job_context
            .as_ref()
            .expect("an Actions job has a context");
        assert_eq!(
            context.outputs.get("version").map(String::as_str),
            Some("v${{ steps.version.outputs.number }}"),
            "env is the workflow's, the step output the runner's"
        );
        assert!(context.needs.is_empty());

        let deploy = &config.jobs["deploy"];
        let context = deploy.job_context.as_ref().unwrap();
        assert_eq!(
            context.needs,
            std::collections::BTreeMap::from([("build".to_string(), "build".to_string())])
        );
        assert_eq!(
            deploy.steps.as_ref().unwrap()[0].run,
            "echo ${{ needs.build.outputs.version }} ${{ needs.build.result }}"
        );
        assert_eq!(
            deploy
                .variables
                .as_ref()
                .and_then(|v| v.get("VERSION"))
                .map(String::as_str),
            Some("${{ needs.build.outputs.version }}"),
            "a job variable reads a needed job's outputs when the job starts"
        );
    }

    #[test]
    fn unknown_step_keys_fail_parsing_instead_of_becoming_noops() {
        let error = GiteaWorkflow::parse(
            "on: push\njobs:\n  build:\n    steps:\n      - run: echo ok\n        typo-key: ignored-before\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("typo-key"),
            "parse error must name the key: {error}"
        );
    }

    #[test]
    fn working_directory_quoting_preserves_runtime_vars_and_blocks_substitution() {
        assert_eq!(
            shell_double_quote("build/${MATRIX_OS}/$(touch escaped)"),
            r#""build/${MATRIX_OS}/\$(touch escaped)""#
        );
    }

    #[test]
    fn reusable_workflow_jobs_are_rejected_instead_of_becoming_empty_successes() {
        let wf = GiteaWorkflow::parse(
            r#"
on: push
jobs:
  delegated:
    uses: ./.gitea/workflows/reusable.yml
"#,
        )
        .unwrap();
        let error = wf.validate_supported_actions().unwrap_err().to_string();
        assert!(error.contains("reusable workflow"));
        assert!(error.contains("delegated"));
    }

    #[test]
    fn actions_cache_maps_to_native_cache_without_executing_an_unknown_action() {
        let wf = GiteaWorkflow::parse(
            r#"
on: push
jobs:
  test:
    steps:
      - uses: actions/cache@v4
        with:
          path: |
            target
            .cargo/registry
          key: build-${{ github.sha }}
      - run: cargo test
"#,
        )
        .unwrap();
        wf.validate_supported_actions().unwrap();
        let ci = wf.to_ci_config(&WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        });
        let cache = ci.jobs["test"].cache.as_ref().unwrap();
        assert_eq!(cache.key, "build-${CI_SHA}");
        assert_eq!(cache.paths, vec!["target", ".cargo/registry"]);
    }

    #[test]
    fn expands_local_reusable_workflow_jobs_inputs_and_dependencies() {
        let caller = GiteaWorkflow::parse(
            r#"
on: push
jobs:
  shared:
    uses: ./.gitea/workflows/shared.yml
    with:
      target: production
    secrets: inherit
  publish:
    needs: shared
    steps:
      - run: echo publish
"#,
        )
        .unwrap();
        let sources = HashMap::from([(
            "shared.yml".into(),
            r#"
on:
  workflow_call:
    inputs:
      target:
        required: true
        type: string
      dry-run:
        type: boolean
env:
  SHARED: yes
jobs:
  build:
    steps:
      - run: echo "${{ inputs.target }} $SHARED"
  verify:
    needs: build
    steps:
      - run: echo verify
"#
            .into(),
        )]);
        let expanded = caller
            .expand_local_reusable_workflows(".gitea/workflows", &sources, &RunValues::default())
            .unwrap();
        assert!(expanded.jobs.contains_key("shared/build"));
        assert_eq!(
            expanded.jobs["shared/verify"].needs.as_ref().unwrap(),
            &vec!["shared/build"]
        );
        assert_eq!(
            expanded.jobs["publish"].needs.as_ref().unwrap(),
            &vec!["shared/verify"]
        );
        assert_eq!(
            expanded.jobs["shared/build"].env["INPUT_TARGET"],
            "production"
        );
        assert_eq!(expanded.jobs["shared/build"].env["INPUT_DRY_RUN"], "false");
        let ci = expanded.to_ci_config(&WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        });
        assert!(ci.jobs["shared/build"]
            .script
            .iter()
            .any(|line| line.contains("${INPUT_TARGET} $SHARED")));
        assert_eq!(ci.jobs["shared/build"].stage.as_deref(), Some("stage-0"));
        assert_eq!(ci.jobs["shared/verify"].stage.as_deref(), Some("stage-1"));
        assert_eq!(ci.jobs["publish"].stage.as_deref(), Some("stage-2"));
    }

    #[test]
    fn reusable_workflow_inputs_reject_missing_unknown_and_wrong_typed_values() {
        let source = r#"
on:
  workflow_call:
    inputs:
      target:
        description: Deployment target
        required: true
        type: string
      dry-run:
        type: boolean
jobs:
  build:
    steps:
      - run: echo "${{ inputs.target }} ${{ inputs.dry-run }}"
"#;
        let sources = HashMap::from([("shared.yml".into(), source.into())]);
        for (with, expected) in [
            ("", "required input 'target'"),
            (
                "    with:\n      typo: value\n",
                "undeclared input(s): typo",
            ),
            (
                "    with:\n      target: true\n",
                "input 'target' must have type string",
            ),
        ] {
            let caller = GiteaWorkflow::parse(&format!(
                "on: push\njobs:\n  shared:\n    uses: ./.gitea/workflows/shared.yml\n{with}"
            ))
            .unwrap();
            let error = caller
                .expand_local_reusable_workflows(
                    ".gitea/workflows",
                    &sources,
                    &RunValues::default(),
                )
                .expect_err("the called workflow schema must judge jobs.<id>.with");
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
    }

    #[test]
    fn reusable_workflow_cycles_and_remote_targets_fail_closed() {
        let remote = GiteaWorkflow::parse(
            "on: push\njobs:\n  call:\n    uses: owner/repo/.gitea/workflows/x.yml@main\n",
        )
        .unwrap();
        assert!(remote
            .expand_local_reusable_workflows(
                ".gitea/workflows",
                &HashMap::new(),
                &RunValues::default()
            )
            .is_err());
        let caller =
            GiteaWorkflow::parse("on: push\njobs:\n  call:\n    uses: ./.gitea/workflows/a.yml\n")
                .unwrap();
        let sources = HashMap::from([(
            "a.yml".into(),
            "on: workflow_call\njobs:\n  again:\n    uses: ./.gitea/workflows/a.yml\n".into(),
        )]);
        assert!(caller
            .expand_local_reusable_workflows(".gitea/workflows", &sources, &RunValues::default())
            .is_err());
    }

    #[test]
    fn maps_execution_policy_and_evaluates_static_conditions() {
        let workflow = GiteaWorkflow::parse(
            "on: push\njobs:\n  test:\n    continue-on-error: true\n    timeout-minutes: 3\n    steps:\n      - run: exit 1\n",
        ).unwrap();
        workflow.validate_supported_actions().unwrap();
        let ci = workflow.to_ci_config(&WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            base_ref: String::new(),
            head_ref: String::new(),
            event_payload: None,
        });
        assert_eq!(ci.jobs["test"].allow_failure, Some(true));
        assert_eq!(ci.jobs["test"].timeout_seconds, Some(180));

        let conditional = GiteaWorkflow::parse(
            "on: push\njobs:\n  test:\n    if: github.ref == 'refs/heads/main'\n    steps:\n      - if: startsWith(github.ref, 'refs/heads/')\n        run: echo yes\n      - if: github.event_name == 'schedule'\n        run: echo no\n",
        ).unwrap();
        conditional.validate_supported_actions().unwrap();
        let ci = conditional.to_ci_config(&WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        });
        assert_eq!(
            ci.jobs["test"].condition.as_deref(),
            Some("github.ref == 'refs/heads/main'")
        );
        // Each step is emitted as its own subshell, so the command is a line
        // inside a script entry rather than the whole entry.
        let script = ci.jobs["test"].script.join("\n");
        assert!(script.contains("\necho yes\n"), "{script}");
        assert!(!script.contains("echo no"), "{script}");

        let unsupported = GiteaWorkflow::parse(
            "on: push\njobs:\n  test:\n    if: secrets.TOKEN == 'x'\n    steps:\n      - run: echo no\n",
        ).unwrap();
        assert!(unsupported
            .validate_supported_actions()
            .unwrap_err()
            .to_string()
            .contains("unsupported job condition"));
    }

    #[test]
    fn test_parse_push_with_branches() {
        let yml = r#"
on:
  push:
    branches: [main, develop]
  pull_request:
    branches: [main]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo test
"#;
        let wf = GiteaWorkflow::parse(yml).unwrap();
        assert!(wf.matches_event("push", "refs/heads/main", "main", &ChangedPaths::unknown()));
        assert!(wf.matches_event(
            "push",
            "refs/heads/develop",
            "main",
            &ChangedPaths::unknown()
        ));
        assert!(!wf.matches_event(
            "push",
            "refs/heads/feature",
            "main",
            &ChangedPaths::unknown()
        ));
        assert!(wf.matches_event(
            "pull_request",
            "refs/heads/feature",
            "main",
            &ChangedPaths::unknown()
        ));
    }

    #[test]
    fn test_parse_on_array() {
        let yml = r#"
on: [push, pull_request]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo hi
"#;
        let wf = GiteaWorkflow::parse(yml).unwrap();
        assert!(wf.matches_event("push", "refs/heads/main", "main", &ChangedPaths::unknown()));
        assert!(wf.matches_event(
            "pull_request",
            "refs/heads/main",
            "main",
            &ChangedPaths::unknown()
        ));
        assert!(!wf.matches_event("schedule", "", "main", &ChangedPaths::unknown()));
        wf.validate_supported_triggers()
            .expect("push and pull_request both have producers");
    }

    /// card_c8f24edaee89 — a trigger that parses and never runs.
    ///
    /// Asserting the refusal *and* the message: "this workflow never fires" is
    /// exactly the state the author could already observe, so a bare `is_err()`
    /// would be satisfied by a refusal that says nothing about which trigger is
    /// the problem or what to write instead.
    #[test]
    fn a_trigger_that_is_no_event_is_refused_by_name() {
        for on in [
            "on: pusj\n",
            "on: [push, pusj]\n",
            "on: [release, pusj]\n",
            // Serde drops unknown fields, so before `other` this shape declared
            // *nothing* and the refusal could not have named it.
            "on:\n  pusj:\n    types: [published]\n",
        ] {
            let yml = format!("{on}jobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n");
            assert_eq!(GiteaWorkflow::never_started(&yml), None, "{on}");
            let workflow = GiteaWorkflow::parse(&yml).unwrap_or_else(|e| panic!("{on}: {e}"));
            let error = workflow
                .validate_supported_triggers()
                .expect_err(on)
                .to_string();
            assert!(error.contains("unknown trigger(s): pusj."), "{on}: {error}");
            assert!(
                error.contains("workflow_dispatch"),
                "{on}: the refusal must list what IS supported, got: {error}"
            );
        }
    }

    /// An event that GitHub has and nothing emits here is no mistake of the file.
    #[test]
    fn an_event_without_a_source_is_told_of_and_not_refused() {
        let body =
            "jobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n";
        for event in EVENTS_WITHOUT_A_SOURCE {
            assert!(!is_runnable_trigger(event), "{event} has a source");
            for on in [
                format!("on: {event}\n"),
                format!("on: [{event}]\n"),
                format!("on:\n  {event}:\n    types: [published]\n"),
            ] {
                // Whatever else is wrong with it.
                for body in [body, "jobs: {}\nsome-key: 1\n"] {
                    let events = GiteaWorkflow::never_started(&format!("{on}{body}"));
                    assert_eq!(events, Some(vec![event.to_owned()]), "{on}{body}");
                }
            }
            let mixed = format!("on:\n  push:\n  {event}:\n    types: [published]\n{body}");
            assert_eq!(GiteaWorkflow::never_started(&mixed), None, "{event}");
            let workflow = GiteaWorkflow::parse(&mixed).unwrap();
            workflow.validate_supported_triggers().unwrap();
            assert_eq!(workflow.events_without_a_source(), [event]);
        }
        for on in ["on: workflow_call\n", "on: push\n", "on: []\n", ""] {
            assert_eq!(GiteaWorkflow::never_started(&format!("{on}{body}")), None);
        }
    }

    /// The other half: everything with a producer still loads, and so does a
    /// reusable file, whose `workflow_call` is a declaration rather than an
    /// event and must not be mistaken for an unrunnable trigger.
    ///
    /// `schedule` is the one event whose declaration cannot be empty: its body
    /// is the `- cron:` list that says when to run. It is asked here in the only
    /// shape that can run; the other shapes are
    /// `a_schedule_that_cannot_fire_as_written_is_refused_by_name`.
    #[test]
    fn every_trigger_with_a_producer_is_accepted() {
        let body =
            "jobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n";
        for event in rg_core::ci::PIPELINE_EVENTS {
            if event == SCHEDULE_TRIGGER {
                let scheduled = format!("on:\n  schedule:\n    - cron: '0 3 * * *'\n{body}");
                GiteaWorkflow::parse(&scheduled)
                    .unwrap()
                    .validate_supported_triggers()
                    .unwrap_or_else(|e| {
                        panic!("a cron-carrying `on: schedule` must be accepted: {e}")
                    });
                continue;
            }
            let mapped = format!("on:\n  {event}:\n{body}");
            GiteaWorkflow::parse(&mapped)
                .unwrap()
                .validate_supported_triggers()
                .unwrap_or_else(|e| panic!("mapped `on: {event}` must be accepted: {e}"));
            let bare = format!("on: {event}\n{body}");
            GiteaWorkflow::parse(&bare)
                .unwrap()
                .validate_supported_triggers()
                .unwrap_or_else(|e| panic!("bare `on: {event}` must be accepted: {e}"));
        }
        let reusable = format!("on:\n  workflow_call:\n{body}");
        GiteaWorkflow::parse(&reusable)
            .unwrap()
            .validate_supported_triggers()
            .expect("a reusable workflow declares no event and is still valid");
    }

    #[test]
    fn test_parse_with_container() {
        let yml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: rust:1.75
    steps:
      - run: cargo build
"#;
        let wf = GiteaWorkflow::parse(yml).unwrap();
        let ctx = WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        };
        let ci = wf.to_ci_config(&ctx);
        let job = ci.jobs.get("build").unwrap();
        assert_eq!(job.image.as_deref(), Some("rust:1.75"));
    }

    #[test]
    fn test_parse_with_env() {
        let yml = r#"
on: push
env:
  GLOBAL_VAR: global
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      JOB_VAR: job-level
    steps:
      - run: echo $GLOBAL_VAR
      - run: echo $JOB_VAR
"#;
        let wf = GiteaWorkflow::parse(yml).unwrap();
        let ctx = WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        };
        let ci = wf.to_ci_config(&ctx);
        let job = ci.jobs.get("build").unwrap();
        let vars = job.variables.as_ref().unwrap();
        assert_eq!(vars.get("GLOBAL_VAR").unwrap(), "global");
        assert_eq!(vars.get("JOB_VAR").unwrap(), "job-level");
    }

    #[test]
    fn test_parse_with_needs() {
        let yml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: cargo build
  test:
    runs-on: ubuntu-latest
    needs: [build]
    steps:
      - run: cargo test
  deploy:
    runs-on: ubuntu-latest
    needs: [build, test]
    steps:
      - run: deploy.sh
"#;
        let wf = GiteaWorkflow::parse(yml).unwrap();
        let ctx = WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        };
        let ci = wf.to_ci_config(&ctx);
        assert_eq!(ci.jobs.len(), 3);

        // build should be stage-0, test stage-1, deploy stage-2
        let build_stage = ci.jobs.get("build").unwrap().stage.as_deref();
        let test_stage = ci.jobs.get("test").unwrap().stage.as_deref();
        let deploy_stage = ci.jobs.get("deploy").unwrap().stage.as_deref();
        assert_eq!(build_stage, Some("stage-0"));
        assert_eq!(test_stage, Some("stage-1"));
        assert_eq!(deploy_stage, Some("stage-2"));
        wf.validate_job_dependencies()
            .expect("every needs: names a declared job");
    }

    #[test]
    fn needs_naming_a_job_that_does_not_exist_is_rejected_by_name() {
        let workflow = |dependency: &str| {
            GiteaWorkflow::parse(&format!(
                r#"
on: push
jobs:
  build:
    steps:
      - run: cargo build
  deploy:
    needs: [{dependency}]
    steps:
      - run: deploy.sh
"#
            ))
            .unwrap()
        };

        let error = format!(
            "{:#}",
            workflow("buidl")
                .validate_job_dependencies()
                .expect_err("a needs: target that does not exist must be refused")
        );
        // The typo, the job that made it, and the list to compare against —
        // the author's only other evidence is a deploy that ran too early.
        assert!(error.contains("deploy: needs 'buidl'"), "{error}");
        assert!(error.contains("Declared jobs: build, deploy"), "{error}");

        // Without the gate the typo is not an error but the *removal* of the
        // dependency: `compute_job_stages` cannot resolve `buidl`, so `deploy`
        // falls out of the fixpoint and is swept into stage 0 next to `build`.
        let ctx = WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            base_ref: String::new(),
            head_ref: String::new(),
            event_payload: None,
        };
        let unguarded = workflow("buidl").to_ci_config(&ctx);
        assert_eq!(unguarded.jobs["build"].stage.as_deref(), Some("stage-0"));
        assert_eq!(unguarded.jobs["deploy"].stage.as_deref(), Some("stage-0"));

        // Spelled correctly, the same file passes the gate and keeps its order.
        let correct = workflow("build");
        correct
            .validate_job_dependencies()
            .expect("needs: [build] names a declared job");
        let ci = correct.to_ci_config(&ctx);
        assert_eq!(ci.jobs["build"].stage.as_deref(), Some("stage-0"));
        assert_eq!(ci.jobs["deploy"].stage.as_deref(), Some("stage-1"));
    }

    #[test]
    fn needs_cycles_are_rejected_instead_of_collapsing_into_one_stage() {
        let cyclic = GiteaWorkflow::parse(
            r#"
on: push
jobs:
  a:
    needs: [c]
    steps:
      - run: echo a
  b:
    needs: [a]
    steps:
      - run: echo b
  c:
    needs: [b]
    steps:
      - run: echo c
  standalone:
    steps:
      - run: echo standalone
"#,
        )
        .unwrap();
        let error = format!(
            "{:#}",
            cyclic
                .validate_job_dependencies()
                .expect_err("a needs: cycle must be refused, not flattened into stage 0")
        );
        assert!(error.contains("dependency cycle"), "{error}");
        assert!(error.contains("a, b, c"), "{error}");
        // The job outside the cycle is not accused of being in it.
        assert!(!error.contains("standalone"), "{error}");

        // Self-reference is the one-job spelling of the same graph.
        let self_referential = GiteaWorkflow::parse(
            r#"
on: push
jobs:
  loop:
    needs: [loop]
    steps:
      - run: echo loop
"#,
        )
        .unwrap();
        let error = format!(
            "{:#}",
            self_referential
                .validate_job_dependencies()
                .expect_err("a job that needs itself must be refused")
        );
        assert!(error.contains("dependency cycle"), "{error}");
        assert!(error.contains("loop"), "{error}");
    }

    #[test]
    fn needs_is_validated_against_the_flattened_reusable_job_names() {
        let sources = HashMap::from([(
            "shared.yml".into(),
            r#"
on: workflow_call
jobs:
  build:
    steps:
      - run: echo build
"#
            .into(),
        )]);
        let caller = |dependency: &str| {
            GiteaWorkflow::parse(&format!(
                r#"
on: push
jobs:
  shared:
    uses: ./.gitea/workflows/shared.yml
    secrets: inherit
  publish:
    needs: [{dependency}]
    steps:
      - run: echo publish
"#
            ))
            .unwrap()
            .expand_local_reusable_workflows(".gitea/workflows", &sources, &RunValues::default())
            .unwrap()
        };

        // `shared` is rewritten to the called workflow's leaves, so `publish`
        // ends up needing `shared/build` — a name the caller never typed.
        let expanded = caller("shared");
        assert_eq!(
            expanded.jobs["publish"].needs.as_ref().unwrap(),
            &vec!["shared/build".to_string()]
        );
        expanded
            .validate_job_dependencies()
            .expect("the rewritten dependency names a job of the flattened workflow");

        // A name the expansion cannot rewrite is passed through as-is, which is
        // precisely where it stops being distinguishable from a valid one.
        let error = format!(
            "{:#}",
            caller("shard")
                .validate_job_dependencies()
                .expect_err("an unrewritable needs: target must be refused after expansion")
        );
        assert!(error.contains("publish: needs 'shard'"), "{error}");
        assert!(error.contains("shared/build"), "{error}");
    }

    #[test]
    fn test_parse_concurrency() {
        let yml = r#"
on: push
concurrency:
  group: deploy-group
  cancel-in-progress: true
jobs:
  deploy:
    runs-on: ubuntu-latest
    steps:
      - run: deploy.sh
"#;
        let wf = GiteaWorkflow::parse(yml).unwrap();
        let ctx = WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        };
        let ci = wf.to_ci_config(&ctx);
        let cc = ci.concurrency.as_ref().unwrap();
        assert_eq!(cc.group, "deploy-group");
        assert!(cc.cancel_in_progress);
    }

    /// W24CI-N3: whoever forgets to give the expression its value is told so, and no run
    /// waits where it was to cancel.
    #[test]
    fn a_cancel_in_progress_without_its_value_makes_no_config() {
        let mut workflow = GiteaWorkflow::parse(
            "on: push\nconcurrency:\n  group: deploy\n  cancel-in-progress: ${{ github.ref_name == 'main' }}\njobs:\n  ship:\n    steps:\n      - run: echo ship\n",
        )
        .unwrap();
        let context = test_context();
        let refused = workflow.ci_config(&context).unwrap_err();
        assert!(refused.contains("has no value yet"), "{refused}");

        workflow
            .resolve_cancel_in_progress(&context, "Ship")
            .unwrap();
        let config = workflow.ci_config(&context).unwrap();
        assert!(config.concurrency.is_some());
    }

    fn event_context(draft: bool) -> WorkflowContext {
        WorkflowContext {
            event: "pull_request".into(),
            event_payload: Some(serde_json::json!({
                "action": "opened",
                "pull_request": { "number": 42, "draft": draft },
            })),
            ..test_context()
        }
    }

    /// `concurrency:` reads the fields of an event in the types an `if:` does.
    #[test]
    fn a_concurrency_reads_the_draft_of_a_pull_request_as_a_boolean() {
        for (draft, group, cancels) in [(true, "pr-42-draft", false), (false, "pr-42-ready", true)]
        {
            let context = event_context(draft);
            assert_eq!(
                expand_concurrency_group(
                    "pr-${{ github.event.pull_request.number }}-${{ github.event.pull_request.draft && 'draft' || 'ready' }}",
                    &context,
                    "CI",
                    &Budget::default(),
                ),
                group
            );
            for (written, expected) in [
                ("!github.event.pull_request.draft", cancels),
                ("github.event.pull_request.draft", draft),
                ("github.event.pull_request.draft == 'true'", false),
            ] {
                let mut workflow = GiteaWorkflow::parse(&format!(
                    "on: pull_request\nconcurrency:\n  group: ci\n  cancel-in-progress: ${{{{ {written} }}}}\njobs:\n  test:\n    steps:\n      - run: echo test\n"
                ))
                .unwrap();
                workflow.resolve_cancel_in_progress(&context, "CI").unwrap();
                assert!(
                    matches!(
                        workflow.concurrency.as_ref().unwrap().cancel_in_progress,
                        Some(CancelInProgress::Is(cancels)) if cancels == expected
                    ),
                    "{written} of draft={draft}"
                );
            }
        }
    }

    /// The `with:` of a call hands a field of the event on in its type, and as text
    /// to an input that takes one. What an expression makes itself stays what it is.
    #[test]
    fn a_call_hands_on_the_fields_of_an_event() {
        let workflow = GiteaWorkflow::parse(
            "on: pull_request\njobs:\n  test:\n    steps:\n      - run: echo test\n",
        )
        .unwrap();
        let text = |value: &str| Ok(GiteaInputValue::String(value.into()));
        let number = |value: i64| Ok(GiteaInputValue::Number(value.into()));
        let number_of = "github.event.pull_request.number";
        let draft_of = "github.event.pull_request.draft";
        for (written, declared, expected) in [
            (
                format!("${{{{ {number_of} }}}}"),
                GiteaInputType::Number,
                number(42),
            ),
            (
                format!("${{{{ {number_of} }}}}"),
                GiteaInputType::String,
                text("42"),
            ),
            (
                format!("${{{{ {number_of} }}}}"),
                GiteaInputType::Choice,
                text("42"),
            ),
            (
                format!("${{{{ {number_of} }}}}"),
                GiteaInputType::Environment,
                text("42"),
            ),
            (
                format!("${{{{ {number_of} || 'none' }}}}"),
                GiteaInputType::String,
                text("42"),
            ),
            (
                format!("PR-${{{{ {number_of} }}}}"),
                GiteaInputType::String,
                text("PR-42"),
            ),
            (
                format!("${{{{ {draft_of} }}}}"),
                GiteaInputType::Boolean,
                Ok(GiteaInputValue::Boolean(false)),
            ),
            (
                format!("${{{{ {draft_of} }}}}"),
                GiteaInputType::String,
                text("false"),
            ),
            (
                format!("${{{{ {draft_of} && 'a' || 'b' }}}}"),
                GiteaInputType::String,
                text("b"),
            ),
            (
                format!("${{{{ {number_of} == 42 }}}}"),
                GiteaInputType::String,
                Err("true or false"),
            ),
            (
                "${{ fromJSON('5') }}".to_string(),
                GiteaInputType::String,
                Err("a number"),
            ),
            (
                format!("${{{{ {draft_of} }}}}"),
                GiteaInputType::Number,
                Err("true or false"),
            ),
            (
                "${{ github.event.release.prerelease }}".to_string(),
                GiteaInputType::Boolean,
                Err("empty in this run"),
            ),
        ] {
            let run = RunValues {
                vars: None,
                github: actions_condition_context(&event_context(false), &HashMap::new()),
            };
            let handed_on = resolve_reusable_input_expression(
                &GiteaInputValue::String(written.clone()),
                &workflow,
                &workflow,
                Some(&declared),
                &run,
            )
            .unwrap();
            match (handed_on, expected) {
                (HandedOn::Value(value), Ok(expected)) => {
                    assert_eq!(value, expected, "{written} for {declared:?}");
                }
                (HandedOn::Unusable(reason), Err(expected)) => {
                    assert!(reason.contains(expected), "{written}: {reason}");
                }
                (HandedOn::Value(value), Err(_)) => {
                    panic!("{written} for {declared:?} gave {value:?}")
                }
                (HandedOn::Nothing(reason) | HandedOn::Unusable(reason), _) => {
                    panic!("{written} for {declared:?}: {reason}")
                }
            }
        }
    }

    #[test]
    fn converts_actions_matrix_and_secret_expressions() {
        let yml = r#"
on: push
jobs:
  test:
    strategy:
      matrix:
        os: [linux, macos]
        version: [1, 2]
    steps:
      - run: echo "${{ matrix.os }} ${{ secrets.DEPLOY_TOKEN }}"
"#;
        let wf = GiteaWorkflow::parse(yml).unwrap();
        let ci = wf.to_ci_config(&WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            base_ref: String::new(),
            head_ref: String::new(),
            event_payload: None,
        });
        let job = ci.jobs.get("test").unwrap();
        let names = crate::expand_matrix("test", job, &Budget::default())
            .unwrap()
            .into_iter()
            .map(|variant| variant.name)
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "test [os=linux, version=1]",
                "test [os=linux, version=2]",
                "test [os=macos, version=1]",
                "test [os=macos, version=2]",
            ]
        );
        assert!(job
            .script
            .iter()
            .any(|line| line.contains("${MATRIX_OS} ${DEPLOY_TOKEN}")));
    }
}

/// The producer side of the event vocabulary (card_e87a1b6f9633,
/// card_074d93bfe327): a pipeline may only be created under a name a workflow
/// can declare.
#[cfg(test)]
mod trigger_event_vocabulary_tests {
    use super::*;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    fn produced_pipeline_events(name: &str, source: &str) -> Vec<(String, String)> {
        rust_source::string_field_literals(source, "trigger_type")
            .into_iter()
            .map(|field| (format!("{name}:{}", field.line), field.value))
            .collect()
    }

    fn assert_pipeline_events_are_canonical(produced: &[(String, String)]) {
        let unknown: Vec<_> = produced
            .iter()
            .filter(|(_, event)| !rg_core::ci::PIPELINE_EVENTS.contains(&event.as_str()))
            .collect();
        assert!(
            unknown.is_empty(),
            "these pipelines are created under an event no `on:` clause can name, so they match \
             no workflow and produce nothing: {unknown:?}"
        );
    }

    #[test]
    fn producer_event_census_reads_only_production_string_fields() {
        const SAMPLE: &str = r####"
// trigger_type: "line_comment",
/* trigger_type: "block_comment", */
let normal = "trigger_type: \"normal_string\",";
let raw = r#"trigger_type: "raw_string","#;
let bytes = b"trigger_type: \"byte_string\",";

let first = Pipeline {
    trigger_type:
        /* the value may be on another line */ "push",
};

#[cfg(test)]
mod early_tests {
    const DECOY: Pipeline = Pipeline { trigger_type: "early_test" };
    const BRACE_DECOY: &str = "}";
}

let second = Pipeline {
    trigger_type: r#"merge_group"#,
};

#[cfg(test)]
mod tail_tests {
    const DECOY: Pipeline = Pipeline { trigger_type: "test_tail" };
}
"####;
        let line_of = |needle: &str| {
            SAMPLE
                .lines()
                .position(|line| line.contains(needle))
                .map(|line| line + 1)
                .unwrap_or_else(|| panic!("sample has no line containing `{needle}`"))
        };

        assert_eq!(
            produced_pipeline_events("fixture.rs", SAMPLE),
            vec![
                (
                    format!("fixture.rs:{}", line_of("let first") + 1),
                    "push".into()
                ),
                (
                    format!("fixture.rs:{}", line_of("merge_group")),
                    "merge_group".into(),
                ),
            ]
        );
    }

    #[test]
    #[should_panic(expected = "invented_event")]
    fn an_unknown_production_event_makes_the_guard_fail() {
        let produced = produced_pipeline_events(
            "fixture.rs",
            "let pipeline = Pipeline { trigger_type: \"invented_event\" };",
        );
        assert_pipeline_events_are_canonical(&produced);
    }

    /// Reads the source of the crates that *create* pipelines. A producer that
    /// invents an event name compiles, runs, answers `201`, and matches no
    /// workflow — there is no failure to observe at runtime, which is why this
    /// is checked by reading rather than by driving.
    #[test]
    fn every_event_a_pipeline_is_created_under_is_one_a_workflow_can_declare() {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/ directory");
        let mut produced: Vec<(String, String)> = Vec::new();

        for crate_name in ["rg-core", "rg-http"] {
            let mut files = vec![workspace.join(crate_name).join("src")];
            while let Some(path) = files.pop() {
                if path.is_dir() {
                    files.extend(
                        std::fs::read_dir(&path)
                            .expect("read source directory")
                            .map(|entry| entry.expect("read source entry").path()),
                    );
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).expect("read source file");
                produced.extend(produced_pipeline_events(
                    &path.display().to_string(),
                    &source,
                ));
            }
        }

        assert_pipeline_events_are_canonical(&produced);
    }

    /// The one pipeline event that is deliberately outside the canon above:
    /// an agent run's (ADR-0001 D1). It is created by
    /// `CiTrigger::enqueue_agent_run` from the bot's profile and never asks a
    /// workflow anything, so it has no business in `PIPELINE_EVENTS` — and it
    /// must stay out, because a workflow that could declare `on: agent_run`
    /// would run the repository's own jobs, with its secrets, beside an
    /// agent's run. Its producer lives in `rg-ci`, which the census above does
    /// not read, so the exclusion is stated here rather than left to that.
    #[test]
    fn an_agent_run_is_an_event_no_workflow_can_declare() {
        assert!(
            !rg_core::ci::PIPELINE_EVENTS.contains(&rg_core::ci::AGENT_RUN_EVENT),
            "`agent_run` is in the canon a workflow may declare"
        );
        let yaml = format!(
            "name: W\non:\n  {}:\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
            rg_core::ci::AGENT_RUN_EVENT
        );
        let workflow: GiteaWorkflow = rg_core::yaml::from_str(&yaml).unwrap();
        let refusal = workflow
            .validate_supported_triggers()
            .expect_err("`on: agent_run` must be refused as a trigger nothing can raise");
        assert!(
            format!("{refusal:#}").contains(rg_core::ci::AGENT_RUN_EVENT),
            "the refusal does not name the trigger: {refusal:#}"
        );
        assert!(!workflow.matches_event(
            rg_core::ci::AGENT_RUN_EVENT,
            "refs/heads/main",
            "main",
            &ChangedPaths::unknown()
        ));
    }

    /// …and the matcher answers every one of them, each under **its own name**.
    /// A name in the canon that the matcher does not handle is the same dead end
    /// from the other side, and it does not stop being one because some *other*
    /// key happens to cover the event: `merge_group` was reachable only by
    /// declaring `pull_request`, so the alias branch this loop used to carry was
    /// the bug, written down as if it were the rule (card_69d4f18b0b23).
    ///
    /// Every event is spelled here as it is raised — including the empty-bodied
    /// `on:\n  <event>:` form, which read as "not declared" until this test
    /// asked.
    ///
    /// `schedule` is answered by `matches_schedule`, which is told the entry a
    /// tick fired for; the event name alone is deliberately not enough.
    #[test]
    fn the_matcher_answers_yes_to_a_workflow_that_declares_any_canonical_event() {
        for event in rg_core::ci::PIPELINE_EVENTS {
            if event == SCHEDULE_TRIGGER {
                let workflow = GiteaWorkflow::parse(
                    "name: W\non:\n  schedule:\n    - cron: '0 3 * * *'\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
                )
                .unwrap();
                workflow.validate_supported_triggers().unwrap();
                assert!(workflow.matches_schedule("0 3 * * *"));
                assert!(
                    !workflow.matches_event(
                        event,
                        "refs/heads/main",
                        "main",
                        &ChangedPaths::unknown()
                    ),
                    "a tick must name its cron entry; the event name alone selects nothing"
                );
                continue;
            }
            let yaml = format!(
                "name: W\non:\n  {event}:\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
            );
            let workflow: GiteaWorkflow =
                rg_core::yaml::from_str(&yaml).unwrap_or_else(|e| panic!("parse {event}: {e}"));
            workflow
                .validate_supported_triggers()
                .unwrap_or_else(|e| panic!("`on: {event}:` refused by validation: {e:#}"));
            assert!(
                workflow.matches_event(event, "refs/heads/main", "main", &ChangedPaths::unknown()),
                "a workflow declaring `on: {event}:` is not matched by {event}"
            );
        }
    }

    /// `${{ github.repository }}` names the repository the run belongs to, and
    /// for a long while it named nothing: the two fields behind it were declared
    /// on `WorkflowContext`, filled with `String::new() // filled later` by the
    /// only producer, and read by nobody (card_054e997a46e6). A step condition
    /// comparing against them was therefore *always false*, which is
    /// indistinguishable from a condition that correctly did not match.
    #[test]
    fn a_step_condition_can_name_the_repository_the_run_belongs_to() {
        let workflow = GiteaWorkflow::parse(
            "name: W
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - if: github.repository == 'owner/repo'
        run: echo mine
      - if: github.repository_owner == 'owner'
        run: echo my-owner
      - if: github.repository == 'someone/else'
        run: echo theirs
",
        )
        .expect("parse");
        let ci = workflow.to_ci_config(&WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc123".into(),
            event: "push".into(),
            repo_owner: "owner".into(),
            repo_name: "repo".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        });
        let script = ci.jobs["build"].script.join("\n");

        assert!(script.contains("echo mine"), "{script}");
        assert!(script.contains("echo my-owner"), "{script}");
        assert!(
            !script.contains("echo theirs"),
            "a condition naming another repository must not run here: {script}"
        );
    }

    /// The alias is intentional and stays: the queue builds a speculative merge
    /// of the pull request, so a workflow that only ever mentions
    /// `pull_request` is still the workflow that has to gate the merge.
    #[test]
    fn a_pull_request_workflow_still_gates_the_merge_queue() {
        // …in every shape `on:` can take. The filterless spellings are the
        // common ones and were the ones the alias never reached.
        for on in [
            "on: pull_request\n",
            "on: [push, pull_request]\n",
            "on:\n  pull_request:\n",
        ] {
            let workflow = GiteaWorkflow::parse(&format!(
                "name: W\n{on}jobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
            ))
            .unwrap_or_else(|e| panic!("parse {on:?}: {e}"));
            assert!(
                workflow.matches_event(
                    "merge_group",
                    "refs/heads/gh-readonly-queue/main/pr-1",
                    "main",
                    &ChangedPaths::unknown()
                ),
                "`{on}` leaves the merge queue with nothing to run"
            );
        }

        let workflow = GiteaWorkflow::parse(
            "name: W\non:\n  pull_request:\n    branches: [main]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .expect("parse");
        assert!(workflow.matches_event(
            "merge_group",
            "refs/heads/gh-readonly-queue/main/pr-1",
            "main",
            &ChangedPaths::unknown()
        ));
        assert!(
            !workflow.matches_event(
                "merge_group",
                "refs/heads/gh-readonly-queue/release/pr-1",
                "release",
                &ChangedPaths::unknown()
            ),
            "the `branches:` filter is about the branch the queue merges into"
        );
    }

    /// And a `merge_group:` of its own answers only for the merge queue — the
    /// fix must not turn it into a second way of declaring `pull_request`.
    #[test]
    fn a_merge_group_declaration_does_not_also_match_pull_request() {
        let workflow = GiteaWorkflow::parse(
            "name: W\non:\n  merge_group:\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .expect("parse");
        assert!(workflow.matches_event(
            "merge_group",
            "refs/heads/main",
            "main",
            &ChangedPaths::unknown()
        ));
        assert!(!workflow.matches_event(
            "pull_request",
            "refs/heads/feature",
            "main",
            &ChangedPaths::unknown()
        ));
        assert!(!workflow.matches_event(
            "push",
            "refs/heads/main",
            "main",
            &ChangedPaths::unknown()
        ));
    }
}

/// Test-only re-export: the pattern rules are exercised from `lib.rs`'s
/// filter tests, next to the filters that use them.
#[cfg(test)]
mod schedule_tests {
    use super::*;

    const BODY: &str =
        "jobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n";

    fn refusal(on: &str) -> String {
        let yaml = format!("{on}{BODY}");
        let workflow =
            GiteaWorkflow::parse(&yaml).unwrap_or_else(|e| panic!("`{on}` must parse: {e}"));
        format!(
            "{:#}",
            workflow
                .validate_supported_triggers()
                .expect_err(&format!("`{on}` must be refused"))
        )
    }

    /// The ledger of ticks knows an entry by its zone: spelled in other letters it is
    /// the same one, and has fired already.
    #[test]
    fn a_time_zone_is_known_by_one_name() {
        let entries = |zones: [&str; 2]| {
            let each =
                zones.map(|zone| format!("    - cron: '0 3 * * *'\n      timezone: {zone}\n"));
            let yaml = format!("on:\n  schedule:\n{}{BODY}", each.concat());
            let entries = GiteaWorkflow::parse(&yaml).unwrap().schedules();
            entries.iter().map(|entry| entry.key()).collect::<Vec<_>>()
        };
        assert_eq!(
            entries(["europe/prague", "Europe/Prague"]),
            ["0 3 * * * Europe/Prague"; 2]
        );
        assert_eq!(
            entries(["utc", "EST5EDT"]),
            ["0 3 * * * UTC", "0 3 * * * EST5EDT"]
        );
    }

    /// Every shape that parses and could never fire is refused where the file
    /// is read, naming the entry and what is wrong with it — the silence of a
    /// nightly that never runs is what `on:` validation is for.
    #[test]
    fn a_schedule_that_cannot_fire_as_written_is_refused_by_name() {
        for (on, named) in [
            ("on: schedule\n", "bare event name"),
            ("on: [push, schedule]\n", "bare event name"),
            ("on:\n  schedule:\n", "no `- cron:` entry"),
            ("on:\n  schedule: []\n", "no `- cron:` entry"),
            ("on:\n  schedule: '0 3 * * *'\n", "must be a list"),
            (
                "on:\n  schedule:\n    - '0 3 * * *'\n",
                "schedule[0] must be a mapping",
            ),
            (
                "on:\n  schedule:\n    - cron: 3\n",
                "schedule[0].cron is required",
            ),
            (
                "on:\n  schedule:\n    - cron: '0 3 * * *'\n      branch: main\n",
                "schedule[0] has unsupported key(s) branch",
            ),
            (
                "on:\n  schedule:\n    - cron: '0 3 * * *'\n    - cron: '0 3 * * *'\n      timezone: Europe/Prag\n",
                "schedule[1].timezone `Europe/Prag`: it is no name of the IANA",
            ),
            (
                "on:\n  schedule:\n    - cron: '0 3 * * *'\n      timezone: ''\n",
                "schedule[0].timezone ``",
            ),
            (
                "on:\n  schedule:\n    - cron: '0 3 * * *'\n      timezone:\n",
                "schedule[0].timezone must be a string",
            ),
            (
                "on:\n  schedule:\n    - cron: '0 3 * * *'\n      timezone: 2\n",
                "schedule[0].timezone must be a string",
            ),
            (
                "on:\n  schedule:\n    - cron: '0 3 * * *'\n    - cron: '@daily'\n",
                "schedule[1].cron `@daily`",
            ),
            (
                "on:\n  schedule:\n    - cron: '0 25 * * *'\n",
                "outside 0-23",
            ),
            (
                "on:\n  schedule:\n    - cron: '0 0 30 2 *'\n",
                "never fires",
            ),
        ] {
            let error = refusal(on);
            assert!(
                error.contains(named),
                "`{on}`: the refusal must say `{named}`, got: {error}"
            );
        }
        let long = format!(
            "on:\n  schedule:\n    - cron: '{} * * * *'\n",
            (0..59)
                .map(|minute| minute.to_string())
                .collect::<Vec<_>>()
                .join(",")
                .repeat(2)
        );
        assert!(refusal(&long).contains("may be at most 255"));
    }

    /// A tick selects the workflow by the entry it fired for, spelled exactly
    /// as the file spells it; a workflow with two entries is selected by each.
    #[test]
    fn a_tick_selects_its_workflow_by_the_entry_it_fired_for() {
        let workflow = GiteaWorkflow::parse(&format!(
            "on:\n  push:\n  schedule:\n    - cron: '0 3 * * *'\n    - cron: '*/30 * * * MON-FRI'\n{BODY}"
        ))
        .unwrap();
        workflow.validate_supported_triggers().unwrap();
        let crons = workflow.schedules().into_iter().map(|entry| entry.cron);
        assert_eq!(
            crons.collect::<Vec<_>>(),
            ["0 3 * * *", "*/30 * * * MON-FRI"],
            "the entries are listed as written, in order"
        );
        assert!(workflow.matches_schedule("0 3 * * *"));
        assert!(workflow.matches_schedule("*/30 * * * MON-FRI"));
        assert!(
            !workflow.matches_schedule("0 3 * * * "),
            "the ledger keys on the spelling; a different spelling is a different entry"
        );
        assert!(!workflow.matches_schedule("0 4 * * *"));
        // The push half of the same file is untouched.
        assert!(workflow.matches_event(
            "push",
            "refs/heads/main",
            "main",
            &ChangedPaths::unknown()
        ));
    }

    /// `github.event.schedule` is the entry that fired: a variable both runners
    /// set for a scheduled run, and a condition key both contexts answer.
    #[test]
    fn the_entry_that_fired_is_github_event_schedule() {
        let workflow = GiteaWorkflow::parse(
            "on:\n  schedule:\n    - cron: '0 3 * * *'\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - if: github.event.schedule == '0 3 * * *'\n        run: echo \"fired by ${{ github.event.schedule }}\"\n      - if: github.event.schedule == '0 4 * * *'\n        run: echo never\n",
        )
        .unwrap();
        workflow.validate_supported_triggers().unwrap();
        workflow.validate_supported_actions().unwrap();
        let config = workflow.to_ci_config(&WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "schedule".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: Some("0 3 * * *".into()),
            base_ref: String::new(),
            head_ref: String::new(),
            event_payload: None,
        });
        let script = config.jobs["build"].script.join("\n");
        assert!(
            script.contains("echo \"fired by ${CI_EVENT_SCHEDULE}\""),
            "the run expression must become the runner variable: {script}"
        );
        assert!(
            !script.contains("echo never"),
            "the step whose condition names another entry must not run: {script}"
        );
    }

    #[test]
    fn download_artifact_and_multiple_uploads_validate_and_reject_unsupported_inputs() {
        // Starter-style python-publish workflow with push trigger, multiple uploads,
        // github.workspace prefix, retention-days, overwrite, include-hidden-files,
        // compression-level, and if: always() on upload.
        let valid = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: mkdir -p dist target && echo whl > dist/pkg.whl && echo jar > target/app.jar
      - uses: actions/upload-artifact@v4
        with:
          name: python-package-distributions
          path: dist/
          retention-days: 5
          compression-level: 6
          overwrite: true
          include-hidden-files: false
      - uses: actions/upload-artifact@v4
        if: always()
        with:
          name: SARIF file
          path: ${{ github.workspace }}/target/*.jar
          if-no-files-found: ignore
  publish:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: python-package-distributions
          path: ${{ github.workspace }}/dist
      - run: ls -la dist
  collect:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          pattern: "*"
          path: all
          merge-multiple: true
"#;
        let wf = GiteaWorkflow::parse(valid).unwrap();
        wf.validate_supported_actions().unwrap();
        let cfg = wf.to_ci_config(&WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc123".into(),
            event: "push".into(),
            repo_owner: "owner".into(),
            repo_name: "repo".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
            event_payload: None,
        });
        let build_actions = &cfg.jobs["build"]
            .action_templates
            .as_ref()
            .unwrap()
            .variant_actions;
        assert_eq!(build_actions.len(), 2);
        assert!(build_actions[0].upload.is_some());
        assert_eq!(build_actions[0].upload.unwrap().retention_days, Some(5));
        assert!(build_actions[0].upload.unwrap().overwrite);
        assert!(!build_actions[0].upload.unwrap().include_hidden_files);
        assert_eq!(
            build_actions[1].at_run_time.as_ref().unwrap().paths,
            vec!["target/*.jar".to_owned()]
        );
        let pub_actions = &cfg.jobs["publish"]
            .action_templates
            .as_ref()
            .unwrap()
            .variant_actions;
        assert_eq!(pub_actions.len(), 1);
        let dl = pub_actions[0].download.as_ref().unwrap();
        assert_eq!(dl.name.as_deref(), Some("python-package-distributions"));
        assert_eq!(dl.path, "dist");

        // Refused inputs on download-artifact must name the input.
        for (input, value) in [
            ("run-id", "12345"),
            ("github-token", "tok"),
            ("repository", "other/repo"),
            ("artifact-ids", "1,2"),
        ] {
            let yml = format!(
                "on: push\njobs:\n  a:\n    steps:\n      - uses: actions/download-artifact@v4\n        with:\n          {input}: {value}\n"
            );
            let err = GiteaWorkflow::parse(&yml)
                .unwrap()
                .validate_supported_actions()
                .unwrap_err()
                .to_string();
            assert!(err.contains(input), "{input}: {err}");
        }

        // name + pattern together refused.
        let both = "on: push\njobs:\n  a:\n    steps:\n      - uses: actions/download-artifact@v4\n        with:\n          name: a\n          pattern: 'a*'\n";
        let err = GiteaWorkflow::parse(both)
            .unwrap()
            .validate_supported_actions()
            .unwrap_err()
            .to_string();
        assert!(err.contains("name") && err.contains("pattern"), "{err}");

        // retention-days: 0 is accepted as "use repository default retention" (GitHub contract).
        let zero_retention = "on: push\njobs:\n  a:\n    steps:\n      - uses: actions/upload-artifact@v4\n        with:\n          path: dist\n          retention-days: 0\n";
        GiteaWorkflow::parse(zero_retention)
            .unwrap()
            .validate_supported_actions()
            .unwrap();

        // Missing `path` on upload-artifact is refused naming job and step (M4).
        let missing_path = "on: push\njobs:\n  build:\n    steps:\n      - run: echo ok\n      - uses: actions/upload-artifact@v4\n        with:\n          name: report\n          if-no-files-found: error\n";
        let err = GiteaWorkflow::parse(missing_path)
            .unwrap()
            .validate_supported_actions()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("build") && err.contains("step 2") && err.contains("path"),
            "missing path error must name job, step and path: {err}"
        );

        // Out-of-range retention-days / compression-level / bad if-no-files-found / bad overwrite.
        for (input, value) in [
            ("retention-days", "91"),
            ("retention-days", "-1"),
            ("if-no-files-found", "abort"),
            ("overwrite", "maybe"),
            ("include-hidden-files", "yes"),
            ("compression-level", "10"),
        ] {
            let yml = format!(
                "on: push\njobs:\n  a:\n    steps:\n      - uses: actions/upload-artifact@v4\n        with:\n          path: dist\n          {input}: {value}\n"
            );
            let err = GiteaWorkflow::parse(&yml)
                .unwrap()
                .validate_supported_actions()
                .unwrap_err()
                .to_string();
            assert!(err.contains(input), "{input}={value}: {err}");
        }

        // github.workspace without slash prefix is refused.
        let bad_ws = "on: push\njobs:\n  a:\n    steps:\n      - uses: actions/upload-artifact@v4\n        with:\n          path: ${{ github.workspace }}extra\n";
        let err = GiteaWorkflow::parse(bad_ws)
            .unwrap()
            .validate_supported_actions()
            .unwrap_err()
            .to_string();
        assert!(err.contains("github.workspace"), "{err}");

        // Round 2 6d: backslash separator and whitespace after `!` are stripped cleanly.
        assert_eq!(
            strip_github_workspace_prefix(r"${{ github.workspace }}\target\*.jar"),
            "target/*.jar"
        );
        assert_eq!(
            strip_github_workspace_prefix("! ${{ github.workspace }}/dist"),
            "!dist"
        );
        assert_eq!(
            strip_github_workspace_prefix(r"! ${{ github.workspace }}\dist\tmp"),
            "!dist/tmp"
        );
        assert_eq!(
            strip_github_workspace_prefix(r"${{ github.workspace }}\"),
            "."
        );
        assert_eq!(
            strip_github_workspace_prefix(r"${{ github.workspace }}/a\ b"),
            r"a\ b"
        );

        // Round 3 M3: a single upload-artifact followed by an expanded JS action
        // step (`run: None, uses: None, action: Some(...)`) promotes to protocol 11.
        let mut wf = GiteaWorkflow::parse(
            "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: mkdir -p dist && echo ok > dist/a.txt\n      - uses: actions/upload-artifact@v4\n        with:\n          name: dist\n          path: dist/\n",
        )
        .unwrap();
        wf.jobs.get_mut("build").unwrap().steps.push(GiteaStep {
            name: Some("Post JS action".to_owned()),
            absorbed_error: false,
            id: None,
            uses: None,
            with: HashMap::new(),
            run: None,
            shell: None,
            env: HashMap::new(),
            working_directory: None,
            condition: None,
            continue_on_error: None,
            timeout_minutes: None,
            action: Some(rg_process::ci_steps::ActionStep {
                files: rg_process::ci_steps::ActionFiles::Workspace {
                    path: ".github/actions/post".to_owned(),
                },
                repository: String::new(),
                git_ref: String::new(),
                using: "node20".to_owned(),
                entry: "post.js".to_owned(),
                state: "s1".to_owned(),
            }),
            granted_secrets: None,
        });
        let ci = wf.ci_config(&tests::test_context()).unwrap();
        let build_job = ci.jobs.get("build").unwrap();
        assert!(
            build_job.artifacts.is_none(),
            "M3: upload before expanded JS action must not stay as end-of-job row artifact"
        );
        let actions = &build_job.action_templates.as_ref().unwrap().variant_actions;
        assert!(
            actions.iter().any(|a| a.upload.is_some()),
            "M3: upload before expanded JS action must promote to protocol-11 BuiltIn::Upload"
        );
    }
}

#[cfg(test)]
pub(crate) fn match_path_pattern_for_test(path: &str, pattern: &str) -> bool {
    match_path_pattern(path, pattern)
}

#[cfg(test)]
pub(crate) fn match_glob_for_test(name: &str, pattern: &str) -> bool {
    match_glob(name, pattern)
}
