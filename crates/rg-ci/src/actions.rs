//! Actions from other repositories: `uses: owner/repo[/path]@ref` and
//! `uses: ./path`, run as composite actions.
//!
//! An action is loaded when the workflow is read, on the server, and its steps
//! are written into the job in place of the `uses:` step. Neither runner learns
//! anything new: what reaches them is the step model they already execute, so
//! an action means the same thing on the embedded runner and on
//! `plombir-git-runner`.
//!
//! Where an action may come from is the operator's decision, not the
//! workflow's ([`ActionsPolicy`], `[ci]` `actions_sources`): a repository of
//! this instance, an upstream forge (`https://github.com` unless configured
//! otherwise), or neither. A `uses:` the policy does not allow is refused by
//! the name of the source it would have come from.
//!
//! `runs.using: composite` and the JavaScript runtimes (`node12` … `node24`)
//! are executed. A JavaScript action's steps are its `pre`, `main` and `post`
//! files run with Node on the runner, from an archive of the action's
//! directory the server makes when it reads the workflow ([`ActionLoader::files`]);
//! its `post` runs after the job's last step, as on GitHub. A Docker action is
//! refused by name; extra top-level metadata and input metadata in `action.yml`
//! are ignored as on GitHub, while `outputs.<name>`, `runs:` and step blocks
//! stay strict so unknown execution settings are refused rather than silently
//! dropped.
//!
//! The three actions the engine implements natively — `actions/checkout`,
//! `actions/cache`, `actions/upload-artifact` — are never loaded: they keep
//! their own translation (`gitea_actions::SUPPORTED_ACTIONS`).

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use serde::Deserialize;

use crate::budget::Budget;
use crate::condition::end_of_expression;
use crate::gitea_actions::{GiteaStep, GiteaWorkflow};

/// The forge `uses: owner/repo@ref` is fetched from when the instance does not
/// hold the repository — Gitea's `DEFAULT_ACTIONS_URL`.
pub const DEFAULT_ACTIONS_UPSTREAM_URL: &str = "https://github.com";

/// The sources a workflow may load actions from unless the operator says
/// otherwise: this instance's own repositories, and no network.
pub const DEFAULT_ACTIONS_SOURCES: &[&str] = &["instance"];

/// Whether a `uses:` must pin a full commit SHA unless the operator says
/// otherwise.
pub const DEFAULT_ACTIONS_REQUIRE_FULL_SHA: bool = false;

/// The built-in ceiling, in MiB, on the cache of actions fetched from the
/// upstream: one fetch may not write more, and the cache evicts the actions
/// used least recently once it holds more.
pub const DEFAULT_ACTIONS_CACHE_MAX_MB: u64 = 1024;

/// How deep composite actions may call composite actions — GitHub's limit.
const MAX_ACTION_DEPTH: usize = 10;

/// How many steps one job may hold once its actions are written into it.
const MAX_EXPANDED_STEPS: usize = 1000;

/// The largest `action.yml` read, the same ceiling a workflow file has.
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Where `uses: owner/repo@ref` may be loaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActionSource {
    /// A repository of this instance: public, or the workflow's own.
    Instance,
    /// The configured upstream forge.
    Upstream,
}

impl ActionSource {
    /// The spelling `[ci]` `actions_sources` uses.
    pub fn name(self) -> &'static str {
        match self {
            Self::Instance => "instance",
            Self::Upstream => "upstream",
        }
    }

    /// Read one `[ci]` `actions_sources` entry.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "instance" => Ok(Self::Instance),
            "upstream" => Ok(Self::Upstream),
            other => Err(format!(
                "`{other}` is not an action source; write \"instance\" (this instance's \
                 repositories) or \"upstream\" (the forge at ci.actions_upstream_url)"
            )),
        }
    }
}

/// The operator's rules for loading actions — `[ci]` `actions_*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionsPolicy {
    sources: Vec<ActionSource>,
    upstream_url: String,
    require_full_sha: bool,
    cache_max_mb: u64,
}

impl Default for ActionsPolicy {
    fn default() -> Self {
        Self {
            sources: DEFAULT_ACTIONS_SOURCES
                .iter()
                .map(|source| ActionSource::parse(source).expect("built-in source"))
                .collect(),
            upstream_url: DEFAULT_ACTIONS_UPSTREAM_URL.to_string(),
            require_full_sha: DEFAULT_ACTIONS_REQUIRE_FULL_SHA,
            cache_max_mb: DEFAULT_ACTIONS_CACHE_MAX_MB,
        }
    }
}

impl ActionsPolicy {
    /// Replace the allowed sources; `setting` names the key in a refusal.
    pub fn with_sources(mut self, setting: &str, values: &[String]) -> Result<Self, String> {
        let mut sources = Vec::new();
        for value in values {
            let source = ActionSource::parse(value).map_err(|why| format!("{setting}: {why}"))?;
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        self.sources = sources;
        Ok(self)
    }

    /// Replace the upstream forge. `https://` for a forge, `file://` for a
    /// directory of mirrors on an air-gapped host; anything else sends the
    /// fetch in the clear or somewhere git would run a program.
    pub fn with_upstream_url(mut self, setting: &str, value: &str) -> Result<Self, String> {
        let trimmed = value.trim().trim_end_matches('/');
        let scheme_ok = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("file://"))
            .is_some_and(|rest| !rest.is_empty());
        if !scheme_ok
            || trimmed
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(format!(
                "{setting} = {value:?} is not an upstream forge: write an https:// URL such as \
                 \"{DEFAULT_ACTIONS_UPSTREAM_URL}\", or a file:// directory of mirrors"
            ));
        }
        self.upstream_url = trimmed.to_string();
        Ok(self)
    }

    /// Require every `uses: owner/repo@ref` to name a full commit SHA.
    pub fn with_require_full_sha(mut self, require: bool) -> Self {
        self.require_full_sha = require;
        self
    }

    /// Replace the upstream cache ceiling, in MiB; `0` removes it.
    pub fn with_cache_max_mb(mut self, cache_max_mb: u64) -> Self {
        self.cache_max_mb = cache_max_mb;
        self
    }

    pub fn allows(&self, source: ActionSource) -> bool {
        self.sources.contains(&source)
    }

    pub fn upstream_url(&self) -> &str {
        &self.upstream_url
    }

    pub fn require_full_sha(&self) -> bool {
        self.require_full_sha
    }

    pub fn cache_max_mb(&self) -> u64 {
        self.cache_max_mb
    }

    fn allowed_names(&self) -> String {
        if self.sources.is_empty() {
            "none".to_string()
        } else {
            self.sources
                .iter()
                .map(|source| source.name())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

/// A `uses:` value this module loads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ActionReference {
    /// `./path`: a directory of the workflow's own repository, at the commit
    /// being built.
    Local { path: String },
    /// `owner/repo[/path]@ref`.
    Remote {
        owner: String,
        repo: String,
        path: String,
        git_ref: String,
    },
}

impl ActionReference {
    /// `None` for a `uses:` this module leaves alone: one of the natively
    /// implemented actions, and `docker://` (refused by the workflow check).
    pub fn parse(uses: &str) -> Result<Option<Self>, String> {
        if crate::gitea_actions::is_native_action(uses) || uses.starts_with("docker://") {
            return Ok(None);
        }
        if let Some(path) = uses.strip_prefix("./") {
            let path = path.trim_end_matches('/');
            validate_path(path, uses)?;
            return Ok(Some(Self::Local {
                path: path.to_string(),
            }));
        }
        let Some((location, git_ref)) = uses.rsplit_once('@') else {
            return Err(format!(
                "uses: {uses} names no version; write owner/repo@<tag, branch or commit SHA>"
            ));
        };
        if git_ref.is_empty()
            || !git_ref.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/')
            })
            || git_ref.starts_with('-')
            || git_ref.contains("..")
        {
            return Err(format!(
                "uses: {uses} — `{git_ref}` is not a tag, branch or commit SHA this engine resolves"
            ));
        }
        let mut parts = location.splitn(3, '/');
        let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
            return Err(format!(
                "uses: {uses} is neither ./path nor owner/repo[/path]@ref"
            ));
        };
        let path = parts.next().unwrap_or("").trim_end_matches('/');
        for (what, name) in [("owner", owner), ("repository", repo)] {
            if name.is_empty()
                || name.starts_with('.')
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
            {
                return Err(format!(
                    "uses: {uses} — `{name}` is not a valid {what} name"
                ));
            }
        }
        if !path.is_empty() {
            validate_path(path, uses)?;
        }
        Ok(Some(Self::Remote {
            owner: owner.to_string(),
            repo: repo.to_string(),
            path: path.to_string(),
            git_ref: git_ref.to_string(),
        }))
    }

    /// The reference as a workflow spells it.
    pub fn label(&self) -> String {
        match self {
            Self::Local { path } => format!("./{path}"),
            Self::Remote {
                owner,
                repo,
                path,
                git_ref,
            } if path.is_empty() => format!("{owner}/{repo}@{git_ref}"),
            Self::Remote {
                owner,
                repo,
                path,
                git_ref,
            } => format!("{owner}/{repo}/{path}@{git_ref}"),
        }
    }
}

fn validate_path(path: &str, uses: &str) -> Result<(), String> {
    let sound = !path.is_empty()
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        });
    if sound {
        Ok(())
    } else {
        Err(format!(
            "uses: {uses} — `{path}` is not a directory path inside a repository"
        ))
    }
}

/// An `action.yml` and where it was found.
#[derive(Debug, Clone)]
pub(crate) struct LoadedAction {
    /// The commit the reference resolved to.
    pub sha: String,
    /// Where it came from, for the job log: `this repository`, `this
    /// instance`, or the upstream URL.
    pub origin: String,
    /// The `action.yml` text.
    pub manifest: String,
    /// The repository on this server the action was read from, which an
    /// archive of its files is made from. `None` for `./path`, whose files
    /// are the workspace, and for a loader with nothing on disk.
    pub source: Option<PathBuf>,
}

/// Why an action could not be loaded.
#[derive(Debug)]
pub(crate) enum ActionLoadError {
    /// The workflow's to fix: a policy refusal, a missing repository, ref or
    /// file, an upstream that answered no.
    Refused(String),
    /// The server's: storage that would not open, a cache that could not be
    /// written. Kept out of the message a workflow author sees.
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for ActionLoadError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

/// Where the workflow's actions are read from.
pub(crate) trait ActionLoader {
    fn load(&self, reference: &ActionReference) -> Result<LoadedAction, ActionLoadError>;

    /// Where a runner finds a JavaScript action's files: the workspace for
    /// `./path`, an archive the server keeps otherwise. This default names the
    /// archive without making it — for a reader that runs nothing.
    fn files(
        &self,
        reference: &ActionReference,
        loaded: &LoadedAction,
    ) -> Result<rg_process::ci_steps::ActionFiles, ActionLoadError> {
        Ok(match reference {
            ActionReference::Local { path } => {
                rg_process::ci_steps::ActionFiles::Workspace { path: path.clone() }
            }
            ActionReference::Remote { path, .. } => rg_process::ci_steps::ActionFiles::Archive {
                key: archive_key(&reference.label(), &loaded.sha, path),
            },
        })
    }
}

/// The name of the archive of one directory of one commit of one repository.
pub(crate) fn archive_key(source: &str, sha: &str, path: &str) -> String {
    use sha2::{Digest, Sha256};
    // The last part tells it from an archive made without the files that are
    // marked `export-ignore`, which may still be there.
    hex::encode(Sha256::digest(
        format!("{source}\0{sha}\0{path}\0whole").as_bytes(),
    ))
}

// ── action.yml ─────────────────────────────────────────────────────────

// Extra top-level metadata keys in `action.yml` (e.g. `env:` in
// `softprops/action-gh-release`) are ignored as GitHub ignores them; the
// execution blocks (`CompositeRuns`, `NodeRuns`) stay strict.
#[derive(Debug, Deserialize)]
struct ActionManifest {
    // What a person reads about the action; nothing to execute.
    #[allow(dead_code)]
    name: Option<String>,
    #[allow(dead_code)]
    description: Option<String>,
    #[allow(dead_code)]
    author: Option<String>,
    #[allow(dead_code)]
    branding: Option<serde_json::Value>,
    #[serde(default)]
    inputs: BTreeMap<String, ActionInput>,
    #[serde(default)]
    outputs: BTreeMap<String, ActionOutput>,
    runs: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ActionInput {
    #[allow(dead_code)]
    description: Option<String>,
    #[serde(default)]
    required: Option<serde_json::Value>,
    #[serde(default)]
    default: Option<serde_json::Value>,
    #[serde(rename = "deprecationMessage")]
    #[allow(dead_code)]
    deprecation_message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionOutput {
    #[allow(dead_code)]
    description: Option<String>,
    #[serde(default)]
    value: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompositeRuns {
    #[allow(dead_code)]
    using: String,
    steps: Vec<GiteaStep>,
}

/// A scalar as text: `true`, `3`, `x`. `None` for a mapping or a list.
fn scalar_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Bool(flag) => Some(flag.to_string()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Null => Some(String::new()),
        _ => None,
    }
}

struct ParsedAction {
    inputs: BTreeMap<String, ActionInput>,
    outputs: BTreeMap<String, ActionOutput>,
    runs: ParsedRuns,
}

enum ParsedRuns {
    Composite(Vec<GiteaStep>),
    Node(NodeRuns),
}

/// `runs:` of a JavaScript action.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeRuns {
    using: String,
    main: String,
    pre: Option<String>,
    #[serde(
        rename = "pre-if",
        default,
        deserialize_with = "crate::gitea_actions::deserialize_condition"
    )]
    pre_if: Option<String>,
    post: Option<String>,
    #[serde(
        rename = "post-if",
        default,
        deserialize_with = "crate::gitea_actions::deserialize_condition"
    )]
    post_if: Option<String>,
}

/// The Node runtimes `runs.using` may name.
const NODE_RUNTIMES: &[&str] = &["node12", "node16", "node20", "node24"];

fn parse_manifest(label: &str, manifest: &str) -> Result<ParsedAction, String> {
    let spell = crate::gitea_actions::with_names_spelled_one_way;
    let manifest: ActionManifest = rg_core::yaml::from_str_spelled(manifest, spell)
        .map_err(|error| format!("action {label}: action.yml: {error:#}"))?;
    let using = manifest
        .runs
        .get("using")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("action {label}: action.yml has no runs.using"))?;
    let runs = match using {
        "composite" => {
            let runs: CompositeRuns = serde_json::from_value(manifest.runs)
                .map_err(|error| format!("action {label}: action.yml runs: {error}"))?;
            ParsedRuns::Composite(runs.steps)
        }
        javascript if NODE_RUNTIMES.contains(&javascript) => {
            let runs: NodeRuns = serde_json::from_value(manifest.runs)
                .map_err(|error| format!("action {label}: action.yml runs: {error}"))?;
            for (key, entry) in [
                ("main", Some(&runs.main)),
                ("pre", runs.pre.as_ref()),
                ("post", runs.post.as_ref()),
            ] {
                if let Some(entry) = entry {
                    let sound = !entry.is_empty()
                        && !entry.starts_with('/')
                        && entry.split('/').all(|segment| {
                            !segment.is_empty() && segment != "." && segment != ".."
                        });
                    if !sound {
                        return Err(format!(
                            "action {label}: runs.{key} `{entry}` is not a file inside the action"
                        ));
                    }
                }
            }
            ParsedRuns::Node(runs)
        }
        javascript if javascript.starts_with("node") => {
            return Err(format!(
                "action {label}: runs.using: {javascript} is not a Node runtime this engine runs \
                 ({})",
                NODE_RUNTIMES.join(", ")
            ))
        }
        "docker" => {
            return Err(format!(
                "action {label} is a Docker action (runs.using: docker); only composite and \
                 JavaScript actions run here"
            ))
        }
        other => {
            return Err(format!(
                "action {label}: runs.using: {other} is not an action runtime this engine knows"
            ))
        }
    };
    for (name, input) in &manifest.inputs {
        // The steps of a composite action read it in an expression, a JavaScript
        // action from its environment.
        let is_valid = match &runs {
            ParsedRuns::Composite(_) => crate::gitea_actions::valid_input_name(name),
            ParsedRuns::Node(_) => rg_process::job_environment::names_a_variable(name),
        };
        if !is_valid {
            return Err(format!(
                "action {label}: input {name:?} is not a valid input name"
            ));
        }
        if let Some(default) = &input.default {
            if scalar_text(default).is_none() {
                return Err(format!(
                    "action {label}: input `{name}` has a default that is not a string"
                ));
            }
        }
        if let Some(required) = &input.required {
            if required_flag(required).is_none() {
                return Err(format!(
                    "action {label}: input `{name}` has required: that is neither true nor false"
                ));
            }
        }
    }
    for (name, output) in &manifest.outputs {
        if !rg_process::ci_steps::valid_runtime_name(name) {
            return Err(format!(
                "action {label}: output `{name}` is not a valid output name"
            ));
        }
        // A JavaScript action writes its outputs itself, to $GITHUB_OUTPUT.
        if matches!(runs, ParsedRuns::Composite(_)) && output.value.is_none() {
            return Err(format!(
                "action {label}: output `{name}` has no value — a composite action's output says \
                 which step it comes from"
            ));
        }
        if let Some(value) = &output.value {
            if scalar_text(value).is_none() {
                return Err(format!(
                    "action {label}: output `{name}` has a value that is not a string"
                ));
            }
        }
    }
    Ok(ParsedAction {
        inputs: manifest.inputs,
        outputs: manifest.outputs,
        runs,
    })
}

fn required_flag(value: &serde_json::Value) -> Option<bool> {
    match value {
        serde_json::Value::Bool(flag) => Some(*flag),
        serde_json::Value::String(text) => match text.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

// ── Expansion ──────────────────────────────────────────────────────────

/// Write every action a job of `workflow` uses into the job, in place of the
/// `uses:` step that named it.
///
/// `Err` is the workflow's to fix, and names the job and the action; the
/// server's own failures come back as [`ActionLoadError::Failed`] inside the
/// `Ok(Err)` half so the caller keeps them out of the author's message.
pub(crate) fn expand_actions(
    workflow: &mut GiteaWorkflow,
    loader: &dyn ActionLoader,
) -> Result<Result<(), String>, anyhow::Error> {
    let mut cache: HashMap<ActionReference, LoadedAction> = HashMap::new();
    let mut job_names = workflow.jobs.keys().cloned().collect::<Vec<_>>();
    job_names.sort();
    for job_name in job_names {
        let steps = std::mem::take(
            &mut workflow
                .jobs
                .get_mut(&job_name)
                .expect("listed above")
                .steps,
        );
        let used_ids = steps
            .iter()
            .filter_map(|step| step.id.as_deref().map(str::to_ascii_lowercase))
            .collect();
        let referenced_outputs = ReferencedOutputs::collect(
            &steps,
            &workflow.jobs[&job_name].outputs,
            workflow.jobs[&job_name]
                .environment_url()
                .map(String::as_str),
        );
        let mut expansion = Expansion {
            budget: workflow.budget.clone(),
            loader,
            cache: &mut cache,
            job_name: &job_name,
            anonymous: 0,
            internal: 0,
            used_ids,
            referenced_outputs,
            out: Vec::new(),
            posts: Vec::new(),
        };
        for step in steps {
            match expansion.step(step, 0, false, false, false, false) {
                Ok(_) => {}
                Err(StepError::Refused(reason)) => return Ok(Err(format!("{job_name}: {reason}"))),
                Err(StepError::Failed(error)) => return Err(error),
            }
        }
        while let Some(post) = expansion.posts.pop() {
            if let Err(StepError::Refused(reason)) = expansion.push(post) {
                return Ok(Err(format!("{job_name}: {reason}")));
            }
        }
        workflow
            .jobs
            .get_mut(&job_name)
            .expect("listed above")
            .steps = expansion.out;
    }
    Ok(Ok(()))
}

enum StepError {
    Refused(String),
    Failed(anyhow::Error),
}

impl From<String> for StepError {
    fn from(reason: String) -> Self {
        Self::Refused(reason)
    }
}

struct Expansion<'a> {
    budget: Budget,
    loader: &'a dyn ActionLoader,
    cache: &'a mut HashMap<ActionReference, LoadedAction>,
    job_name: &'a str,
    /// Ids handed to `uses:` steps that declared none, so their inner steps can
    /// still be told apart.
    anonymous: usize,
    /// Ids handed to internal scope/setup/inner steps without disturbing
    /// `anonymous` numbering.
    internal: usize,
    /// Every step id already claimed in this job (lowercased), so synthetic ids
    /// never collide under case-insensitive `steps.<id>` lookup.
    used_ids: std::collections::HashSet<String>,
    /// Output names the job reads via `steps.<id>.outputs.<name>` (or
    /// `steps.*.outputs.<name>`), so a JavaScript action with `pre` +
    /// `continue-on-error` forwards even undeclared outputs from its `main` step.
    referenced_outputs: ReferencedOutputs,
    out: Vec<GiteaStep>,
    /// The `post` steps of the JavaScript actions used so far, in the order
    /// the actions were; written after the job's last step, last first.
    posts: Vec<GiteaStep>,
}

/// One use of a JavaScript action, about to become steps.
struct NodeUse<'a> {
    runs: NodeRuns,
    files: rg_process::ci_steps::ActionFiles,
    reference: &'a ActionReference,
    inputs: &'a BTreeMap<String, String>,
    caller: &'a GiteaStep,
    caller_id: String,
    caller_name: String,
    granted: std::collections::BTreeSet<String>,
}

/// The variable a JavaScript action reads its input `name` from, as GitHub's runner
/// spells it: every letter that has one capital is that, and a space is a `_`.
fn input_variable(name: &str) -> String {
    let capitals = name.chars().map(|letter| {
        let mut capital = letter.to_uppercase();
        match (letter, capital.next(), capital.next()) {
            (' ', ..) => '_',
            (_, Some(one), None) => one,
            _ => letter,
        }
    });
    format!("INPUT_{}", capitals.collect::<String>())
}

/// Whether `with:` names an input an action declares, in any case.
fn is_input(given: &str, declared: &str) -> bool {
    let same = |a: char, b: char| a == b || a.to_uppercase().eq(b.to_uppercase());
    let (mut given, mut declared) = (given.chars(), declared.chars());
    loop {
        match (given.next(), declared.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if same(a, b) => {}
            _ => return false,
        }
    }
}

/// A step that runs one file of a JavaScript action.
fn node_step(
    use_: &NodeUse<'_>,
    name: String,
    id: Option<String>,
    entry: &str,
    env: HashMap<String, String>,
    condition: Option<String>,
    continue_on_error: Option<serde_json::Value>,
) -> GiteaStep {
    let (repository, git_ref) = action_identity(use_.reference);
    GiteaStep {
        name: Some(name),
        uses: None,
        run: None,
        shell: None,
        working_directory: None,
        id,
        continue_on_error,
        timeout_minutes: None,
        env,
        condition,
        with: HashMap::new(),
        granted_secrets: Some(use_.granted.clone()),
        action: Some(rg_process::ci_steps::ActionStep {
            files: use_.files.clone(),
            repository,
            git_ref,
            using: use_.runs.using.clone(),
            entry: entry.to_string(),
            state: use_.caller_id.clone(),
        }),
        absorbed_error: false,
    }
}

/// `GITHUB_ACTION_REPOSITORY` and `GITHUB_ACTION_REF` of a use of an action:
/// `owner/repo` and the ref the workflow named, both empty for `./path`.
fn action_identity(reference: &ActionReference) -> (String, String) {
    match reference {
        ActionReference::Local { .. } => (String::new(), String::new()),
        ActionReference::Remote {
            owner,
            repo,
            git_ref,
            ..
        } => (format!("{owner}/{repo}"), git_ref.clone()),
    }
}

/// Whether a composite action's steps name its directory — `${{
/// github.action_path }}` or `$GITHUB_ACTION_PATH` — in what they run or set,
/// and so need its files.
fn names_its_directory(steps: &[GiteaStep]) -> bool {
    steps.iter().any(|step| {
        step.run
            .iter()
            .chain(step.working_directory.iter())
            .chain(step.env.values())
            .any(|text| text.contains("github.action_path") || text.contains("GITHUB_ACTION_PATH"))
    })
}

/// `a` and `b` as one condition; `None` when neither says anything.
fn both(a: Option<&str>, b: Option<&str>) -> Option<String> {
    match (a, b) {
        (None, None) => None,
        (Some(one), None) | (None, Some(one)) => Some(one.to_string()),
        (Some(a), Some(b)) => Some(format!(
            "({}) && ({})",
            unwrap_expression(a),
            unwrap_expression(b)
        )),
    }
}

/// Max uncompacted fatal step ids in one composite action's `action_status`
/// expression before collapsing into a single checkpoint id, keeping condition
/// size O(1) per step instead of O(N^2).
const MAX_TAIL_FATAL: usize = 16;

/// Tracks a composite action's own `action_status` without quadratic condition
/// growth: an optional `checkpoint` (an earlier unconditional fatal step or
/// synthetic `:` checkpoint whose `outcome == 'success'` iff the action had not
/// failed through it) plus at most `MAX_TAIL_FATAL - 1` later fatal step ids.
#[derive(Default)]
struct ActionStatusState {
    checkpoint: Option<String>,
    tail_fatal: Vec<String>,
}

impl ActionStatusState {
    fn succeeded_guard(&self) -> Option<String> {
        let mut parts =
            Vec::with_capacity(usize::from(self.checkpoint.is_some()) + self.tail_fatal.len());
        if let Some(cp) = &self.checkpoint {
            parts.push(format!("steps.{cp}.outcome == 'success'"));
        }
        for id in &self.tail_fatal {
            parts.push(format!("steps.{id}.outcome != 'failure'"));
        }
        (!parts.is_empty()).then(|| parts.join(" && "))
    }

    fn failed_guard(&self) -> Option<String> {
        let mut parts =
            Vec::with_capacity(usize::from(self.checkpoint.is_some()) + self.tail_fatal.len());
        if let Some(cp) = &self.checkpoint {
            parts.push(format!("steps.{cp}.outcome != 'success'"));
        }
        for id in &self.tail_fatal {
            parts.push(format!("steps.{id}.outcome == 'failure'"));
        }
        (!parts.is_empty()).then(|| parts.join(" || "))
    }

    /// Action-scoped `success()`: no earlier fatal step of this action failed,
    /// and the job was not cancelled (matches `actions/runner`
    /// `CompositeActionHandler.cs` + `SuccessFunction.cs`).
    fn action_succeeded_expr(&self) -> String {
        match self.succeeded_guard() {
            None => "!cancelled()".to_string(),
            Some(guard) => format!("{guard} && !cancelled()"),
        }
    }

    /// Action-scoped `failure()`: at least one earlier fatal step of this action
    /// failed, and the job was not cancelled (matches `actions/runner`
    /// `CompositeActionHandler.cs` + `FailureFunction.cs`).
    fn action_failed_expr(&self) -> String {
        match self.failed_guard() {
            None => "false".to_string(),
            Some(guard) => format!("({guard}) && !cancelled()"),
        }
    }

    /// Append outcome checks to `lines` and outcome env vars to `env` so the
    /// summary step exits 1 if the action failed.
    fn append_outcome_check(&self, lines: &mut Vec<String>, env: &mut HashMap<String, String>) {
        if let Some(cp) = &self.checkpoint {
            env.insert(
                "PLOMBIR_GIT_ACTION_CHECKPOINT".to_string(),
                format!("${{{{ steps.{cp}.outcome }}}}"),
            );
            lines.push(
                "if [ \"$PLOMBIR_GIT_ACTION_CHECKPOINT\" != success ]; then exit 1; fi".to_string(),
            );
        }
        if !self.tail_fatal.is_empty() {
            let mut parts = Vec::with_capacity(self.tail_fatal.len());
            for (index, fid) in self.tail_fatal.iter().enumerate() {
                let var = format!("PLOMBIR_GIT_ACTION_OUTCOME_{index}");
                env.insert(var.clone(), format!("${{{{ steps.{fid}.outcome }}}}"));
                parts.push(format!("${{{var}}}"));
            }
            lines.push(format!(
                "case \"{}\" in *failure*) exit 1 ;; esac",
                parts.join("|")
            ));
        }
    }
}

/// Fatal step ids returned by expanding one inner step of a composite action.
struct StepFatal {
    ids: Vec<String>,
    /// True when `ids.len() == 1` and that single step unconditionally runs iff
    /// the action was succeeding before it, so it can serve as a zero-overhead
    /// checkpoint.
    can_checkpoint: bool,
}

impl StepFatal {
    fn none() -> Self {
        Self {
            ids: Vec::new(),
            can_checkpoint: false,
        }
    }
}

/// Rewrite `success()` / `failure()` calls in `expr` (outside single- and
/// double-quoted string literals) against this composite action's own
/// `action_status`, leaving `always()` and `cancelled()` intact. Returns
/// `(rewritten, named_status)`.
fn rewrite_action_status(expr: &str, status: &ActionStatusState) -> (String, bool) {
    let mut out = String::with_capacity(expr.len());
    let bytes = expr.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    let mut called_status = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            if byte == open {
                out.push(open as char);
                index += 1;
                if bytes.get(index) == Some(&open) {
                    out.push(open as char);
                    index += 1;
                } else {
                    quote = None;
                }
            } else {
                let ch = expr[index..].chars().next().expect("non-empty");
                out.push(ch);
                index += ch.len_utf8();
            }
            continue;
        }
        if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
            out.push(byte as char);
            index += 1;
            continue;
        }
        let boundary =
            index == 0 || (!is_identifier_byte(bytes[index - 1]) && bytes[index - 1] != b'.');
        if boundary {
            let rest = &expr[index..];
            let matched = ["success", "failure", "always", "cancelled"]
                .into_iter()
                .find_map(|name| {
                    let prefix = rest.get(..name.len())?;
                    if !prefix.eq_ignore_ascii_case(name) {
                        return None;
                    }
                    let after_name = &rest[name.len()..];
                    let ws1 = after_name.len() - after_name.trim_start().len();
                    let after_ws1 = &after_name[ws1..];
                    let after_lparen = after_ws1.strip_prefix('(')?;
                    let ws2 = after_lparen.len() - after_lparen.trim_start().len();
                    let after_ws2 = &after_lparen[ws2..];
                    after_ws2.strip_prefix(')')?;
                    Some((name, name.len() + ws1 + 1 + ws2 + 1))
                });
            if let Some((name, consumed)) = matched {
                called_status = true;
                match name {
                    "success" => out.push_str(&format!("({})", status.action_succeeded_expr())),
                    "failure" => out.push_str(&format!("({})", status.action_failed_expr())),
                    "always" => out.push_str("always()"),
                    "cancelled" => out.push_str("cancelled()"),
                    _ => unreachable!(),
                }
                index += consumed;
                continue;
            }
        }
        let ch = expr[index..].chars().next().expect("non-empty");
        out.push(ch);
        index += ch.len_utf8();
    }
    (out, called_status)
}

/// Rewrite `success()` calls in `expr` (for a built-in action under
/// `continue-on-error: true` or inside a nested composite) without introducing
/// `always()` or `cancelled()`, which `unsupported_step_condition` refuses on
/// built-in actions. Returns `(rewritten, called_success)`.
fn rewrite_native_success(expr: &str, status: &ActionStatusState) -> (String, bool) {
    let replacement = status
        .succeeded_guard()
        .unwrap_or_else(|| "true".to_string());
    let mut out = String::with_capacity(expr.len());
    let bytes = expr.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    let mut called_success = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            if byte == open {
                out.push(open as char);
                index += 1;
                if bytes.get(index) == Some(&open) {
                    out.push(open as char);
                    index += 1;
                } else {
                    quote = None;
                }
            } else {
                let ch = expr[index..].chars().next().expect("non-empty");
                out.push(ch);
                index += ch.len_utf8();
            }
            continue;
        }
        if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
            out.push(byte as char);
            index += 1;
            continue;
        }
        let boundary =
            index == 0 || (!is_identifier_byte(bytes[index - 1]) && bytes[index - 1] != b'.');
        if boundary {
            let rest = &expr[index..];
            let matched = rest.get(.."success".len()).and_then(|prefix| {
                if !prefix.eq_ignore_ascii_case("success") {
                    return None;
                }
                let after_name = &rest["success".len()..];
                let ws1 = after_name.len() - after_name.trim_start().len();
                let after_lparen = after_name[ws1..].strip_prefix('(')?;
                let ws2 = after_lparen.len() - after_lparen.trim_start().len();
                after_lparen[ws2..].strip_prefix(')')?;
                Some("success".len() + ws1 + 1 + ws2 + 1)
            });
            if let Some(consumed) = matched {
                called_success = true;
                out.push_str(&format!("({replacement})"));
                index += consumed;
                continue;
            }
        }
        let ch = expr[index..].chars().next().expect("non-empty");
        out.push(ch);
        index += ch.len_utf8();
    }
    (out, called_success)
}

/// Condition for an inner step of a composite action.
///
/// The calling step's `if:` was evaluated once on the `Set up` step (`setup_id`).
/// Inside the action, status functions read the action's own `action_status`
/// rather than the outer job's status — matching `actions/runner`
/// `CompositeActionHandler.cs`, `SuccessFunction.cs`, `FailureFunction.cs`,
/// `AlwaysFunction.cs`, and `CancelledFunction.cs`.
/// Returns `(condition, synthesized)` where `synthesized` is true when the
/// condition was wrapped in `always() && steps.<setup_id>.outcome == 'success'`.
fn action_step_condition(
    setup_id: &str,
    caller_condition: Option<&str>,
    inner_condition: Option<&str>,
    status: &ActionStatusState,
    inner_absorb: bool,
) -> (Option<String>, bool) {
    let inner_unwrapped = inner_condition.map(unwrap_expression);
    let (rewritten, has_status) = match inner_unwrapped {
        Some(expr) => {
            let (rewritten, has_status) = rewrite_action_status(expr, status);
            (Some(rewritten), has_status)
        }
        None => (None, false),
    };
    if !inner_absorb && caller_condition.is_none() && !has_status {
        return (inner_condition.map(str::to_owned), false);
    }
    let entered = format!("steps.{setup_id}.outcome == 'success'");
    let cond = if has_status {
        let expr = rewritten.expect("has_status implies Some");
        format!("always() && {entered} && ({expr})")
    } else {
        let ok = status.action_succeeded_expr();
        match rewritten {
            Some(expr) => format!("always() && {entered} && ({ok}) && ({expr})"),
            None => format!("always() && {entered} && ({ok})"),
        }
    };
    (Some(cond), true)
}

/// Condition for a natively implemented action (`actions/checkout`,
/// `actions/cache`, `actions/upload-artifact`) inside a composite action.
///
/// Built-in actions cannot run after a job failure (`unsupported_step_condition`
/// refuses `always()`, `failure()`, and `cancelled()`). When neither the caller
/// nor the inner step asks to run after a failure:
/// - without `continue-on-error` (and outside a synthesized parent condition),
///   keep the original `both(caller_condition, inner_condition)` so existing
///   workflows and older runners behave identically;
/// - with `continue-on-error: true` (or inside a nested composite whose caller
///   condition was synthetically wrapped in `always()`), guard the built-in
///   action with `steps.<setup_id>.outcome == 'success'` and the composite's
///   prior fatal steps without introducing `always()` or `cancelled()`.
///
/// When the caller or inner step explicitly asks to run after a job failure,
/// fall through to `action_step_condition` so `unsupported_step_condition`
/// refuses it with a clear explanation.
fn native_action_step_condition(
    setup_id: &str,
    caller_condition: Option<&str>,
    inner_condition: Option<&str>,
    status: &ActionStatusState,
    inner_absorb: bool,
    caller_after_failure: bool,
    caller_synthesized: bool,
) -> Option<String> {
    let inner_after_failure = inner_condition.is_some_and(crate::condition::runs_after_failure);
    if caller_after_failure || inner_after_failure {
        return action_step_condition(
            setup_id,
            caller_condition,
            inner_condition,
            status,
            inner_absorb,
        )
        .0;
    }
    if !inner_absorb && !caller_synthesized {
        return both(caller_condition, inner_condition);
    }
    let mut parts = vec![format!("steps.{setup_id}.outcome == 'success'")];
    let mut called_success = false;
    let rewritten_inner = inner_condition.map(unwrap_expression).map(|inner| {
        let (rewritten, called) = rewrite_native_success(inner, status);
        called_success = called;
        rewritten
    });
    if !called_success {
        if let Some(guard) = status.succeeded_guard() {
            parts.push(guard);
        }
    }
    if let Some(rewritten) = rewritten_inner {
        parts.push(format!("({rewritten})"));
    }
    Some(parts.join(" && "))
}

/// Condition for a JavaScript action's `pre` step: runs only if the calling step
/// entered (`setup_id`) and `pre-if` holds. Status functions in `pre-if` are
/// rewritten against a fresh `ActionStatusState` so `pre-if: X` and
/// `pre-if: success() && X` behave identically even when the calling step
/// entered via `if: always()` / `if: failure()` after an earlier job failure.
fn pre_step_condition(setup_id: &str, pre_if: &str) -> String {
    let expr = unwrap_expression(pre_if);
    let empty = ActionStatusState::default();
    let (rewritten, named_status) = rewrite_action_status(expr, &empty);
    if named_status {
        format!("always() && steps.{setup_id}.outcome == 'success' && ({rewritten})")
    } else {
        format!(
            "always() && steps.{setup_id}.outcome == 'success' && ({rewritten}) && !cancelled()"
        )
    }
}

/// Output names referenced across the job (steps, `job.outputs`,
/// `job.environment.url`, and expanded composite steps/outputs) via
/// `steps.<id>.outputs.<name>` or `steps.*.outputs.<name>`.
#[derive(Default)]
struct ReferencedOutputs {
    by_step: HashMap<String, std::collections::BTreeSet<String>>,
    wildcard: std::collections::BTreeSet<String>,
}

impl ReferencedOutputs {
    fn collect(
        steps: &[GiteaStep],
        job_outputs: &HashMap<String, String>,
        environment_url: Option<&str>,
    ) -> Self {
        let mut found = Self::default();
        found.scan_steps(steps);
        for value in job_outputs.values() {
            found.scan_text(value);
        }
        if let Some(url) = environment_url {
            found.scan_text(url);
        }
        found
    }

    fn scan_steps(&mut self, steps: &[GiteaStep]) {
        for step in steps {
            for text in [
                &step.name,
                &step.run,
                &step.condition,
                &step.working_directory,
            ]
            .into_iter()
            .flatten()
            .chain(step.env.values())
            .chain(step.with.values())
            {
                self.scan_text(text);
            }
        }
    }

    fn scan_text(&mut self, text: &str) {
        let mut rest = text;
        while let Some(pos) = rest.find("steps.") {
            let after = &rest[pos + "steps.".len()..];
            if let Some(after_wild) = after.strip_prefix("*.outputs.") {
                let name_len = after_wild
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    .count();
                if name_len > 0 {
                    self.wildcard.insert(after_wild[..name_len].to_string());
                }
            } else {
                let id_len = after
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    .count();
                if id_len > 0 {
                    let id = &after[..id_len];
                    if let Some(after_outputs) = after[id_len..].strip_prefix(".outputs.") {
                        let name_len = after_outputs
                            .bytes()
                            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                            .count();
                        if name_len > 0 {
                            self.by_step
                                .entry(id.to_ascii_lowercase())
                                .or_default()
                                .insert(after_outputs[..name_len].to_string());
                        }
                    }
                }
            }
            rest = after;
        }
    }

    fn scan_composite_raw(
        &mut self,
        steps: &[GiteaStep],
        outputs: &BTreeMap<String, ActionOutput>,
        context: &ActionContext<'_>,
    ) {
        let mut scan_raw = |text: &str| {
            let mut rest = text;
            while let Some(pos) = rest.find("steps.") {
                let after = &rest[pos + "steps.".len()..];
                if let Some(after_wild) = after.strip_prefix("*.outputs.") {
                    let name_len = after_wild
                        .bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                        .count();
                    if name_len > 0 {
                        self.wildcard.insert(after_wild[..name_len].to_string());
                    }
                } else {
                    let id_len = after
                        .bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                        .count();
                    if id_len > 0 {
                        let id = &after[..id_len];
                        if let Some(after_outputs) = after[id_len..].strip_prefix(".outputs.") {
                            let name_len = after_outputs
                                .bytes()
                                .take_while(|b| {
                                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
                                })
                                .count();
                            if name_len > 0 {
                                let key = match context
                                    .inner_ids
                                    .iter()
                                    .find(|inner| inner.eq_ignore_ascii_case(id))
                                {
                                    Some(declared) => {
                                        context.prefixed(declared).to_ascii_lowercase()
                                    }
                                    None => id.to_ascii_lowercase(),
                                };
                                self.by_step
                                    .entry(key)
                                    .or_default()
                                    .insert(after_outputs[..name_len].to_string());
                            }
                        }
                    }
                }
                rest = after;
            }
        };
        for step in steps {
            for text in [
                &step.name,
                &step.run,
                &step.condition,
                &step.working_directory,
            ]
            .into_iter()
            .flatten()
            .chain(step.env.values())
            .chain(step.with.values())
            {
                scan_raw(text);
            }
        }
        for output in outputs.values() {
            if let Some(raw) = output.value.as_ref().and_then(scalar_text) {
                scan_raw(&raw);
            }
        }
    }

    fn for_step(&self, step_id: &str) -> std::collections::BTreeSet<String> {
        let mut names = self.wildcard.clone();
        if let Some(direct) = self.by_step.get(&step_id.to_ascii_lowercase()) {
            names.extend(direct.iter().cloned());
        }
        names
    }
}

impl Expansion<'_> {
    fn fresh_id(&mut self) -> String {
        loop {
            self.anonymous += 1;
            let candidate = format!("__action{}", self.anonymous);
            if self.used_ids.insert(candidate.to_ascii_lowercase()) {
                return candidate;
            }
        }
    }

    fn fresh_internal_id(&mut self) -> String {
        loop {
            self.internal += 1;
            let candidate = format!("__step{}", self.internal);
            if self.used_ids.insert(candidate.to_ascii_lowercase()) {
                return candidate;
            }
        }
    }

    /// Write a JavaScript action's `pre` and `main` into the job, and keep
    /// its `post` for after the job's last step — where GitHub runs it, in
    /// the reverse order of the actions that declared one.
    ///
    /// `pre` always gets an internal id so `main` skips when `pre` fails (even
    /// when the caller carries an `if:` without `continue-on-error`) and `post`
    /// runs whenever either `pre` or `main` ran (matching `ActionRunner.cs`).
    /// When `pre` is present under `continue-on-error: true`, `main` runs under
    /// a synthetic id and a final step under `caller_id` forwards outputs and
    /// exits 1 if either `pre` or `main` failed.
    fn node_steps(
        &mut self,
        use_: NodeUse<'_>,
        setup_id: Option<&str>,
        declared_outputs: &BTreeMap<String, ActionOutput>,
        track_fatal: bool,
        absorb_errors: bool,
    ) -> Result<StepFatal, StepError> {
        let mut env = use_.caller.env.clone();
        for (name, value) in use_.inputs {
            env.insert(input_variable(name), value.clone());
        }
        let continue_on_error = absorb_errors.then_some(serde_json::Value::Bool(true));

        if let Some(pre) = &use_.runs.pre {
            let setup_id = setup_id.expect("JS action with pre always latches setup_id");
            let pre_if = use_.runs.pre_if.as_deref().unwrap_or("always()");
            let pre_id = self.fresh_internal_id();
            self.push(node_step(
                &use_,
                format!("Pre {}", use_.caller_name),
                Some(pre_id.clone()),
                pre,
                env.clone(),
                Some(pre_step_condition(setup_id, pre_if)),
                continue_on_error.clone(),
            ))?;

            if absorb_errors {
                let main_id = self.fresh_internal_id();
                self.push(node_step(
                    &use_,
                    use_.caller_name.clone(),
                    Some(main_id.clone()),
                    &use_.runs.main,
                    env.clone(),
                    Some(format!(
                        "always() && steps.{setup_id}.outcome == 'success' && steps.{pre_id}.outcome != 'failure' && !cancelled()"
                    )),
                    continue_on_error.clone(),
                ))?;
                if let Some(post) = &use_.runs.post {
                    let post_if = use_.runs.post_if.as_deref().unwrap_or("always()");
                    let ran = format!(
                        "steps.{pre_id}.outcome != 'skipped' || steps.{main_id}.outcome != 'skipped'"
                    );
                    self.posts.push(node_step(
                        &use_,
                        format!("Post {}", use_.caller_name),
                        None,
                        post,
                        env,
                        both(Some(&ran), Some(post_if)),
                        continue_on_error.clone(),
                    ));
                }
                let fatal = vec![pre_id, main_id.clone()];
                if use_.caller.id.is_some() || !declared_outputs.is_empty() || track_fatal {
                    let mut output_names: std::collections::BTreeSet<String> =
                        declared_outputs.keys().cloned().collect();
                    output_names.extend(self.referenced_outputs.for_step(&use_.caller_id));
                    let mut out_env = HashMap::new();
                    let mut lines = Vec::new();
                    if !output_names.is_empty() {
                        out_env.insert(
                            "PLOMBIR_GIT_ACTION_MAIN_OUTCOME".to_string(),
                            format!("${{{{ steps.{main_id}.outcome }}}}"),
                        );
                        lines.push(
                            "if [ \"$PLOMBIR_GIT_ACTION_MAIN_OUTCOME\" != skipped ]; then"
                                .to_string(),
                        );
                        lines.push(
                            "  d=\"plombir-git-output-$(od -An -N16 -tx1 /dev/urandom 2>/dev/null | tr -d ' \\n')\""
                                .to_string(),
                        );
                        lines.push(
                            "  [ \"$d\" = plombir-git-output- ] && d=\"plombir-git-output-$$-$(date +%s)\""
                                .to_string(),
                        );
                        for (index, name) in output_names.iter().enumerate() {
                            let var = format!("PLOMBIR_GIT_ACTION_OUTPUT_{index}");
                            out_env.insert(
                                var.clone(),
                                format!("${{{{ steps.{main_id}.outputs.{name} }}}}"),
                            );
                            lines.push(format!(
                                "  printf '%s<<%s\\n%s\\n%s\\n' '{name}' \"$d\" \"${var}\" \"$d\" >> \"$GITHUB_OUTPUT\""
                            ));
                        }
                        lines.push("fi".to_string());
                    }
                    let summary_status = ActionStatusState {
                        checkpoint: None,
                        tail_fatal: fatal,
                    };
                    summary_status.append_outcome_check(&mut lines, &mut out_env);
                    self.push(GiteaStep {
                        name: Some(format!("Outputs of {}", use_.caller_name)),
                        uses: None,
                        run: Some(lines.join("\n")),
                        shell: Some("sh".to_string()),
                        working_directory: None,
                        id: Some(use_.caller_id.clone()),
                        continue_on_error,
                        timeout_minutes: None,
                        env: out_env,
                        condition: Some(format!(
                            "always() && steps.{setup_id}.outcome == 'success'"
                        )),
                        with: HashMap::new(),
                        granted_secrets: Some(use_.granted.clone()),
                        action: None,
                        absorbed_error: false,
                    })?;
                    return Ok(StepFatal {
                        ids: vec![use_.caller_id],
                        can_checkpoint: true,
                    });
                }
                return Ok(StepFatal {
                    ids: fatal,
                    can_checkpoint: false,
                });
            }

            self.push(node_step(
                &use_,
                use_.caller_name.clone(),
                Some(use_.caller_id.clone()),
                &use_.runs.main,
                env.clone(),
                Some(format!(
                    "always() && steps.{setup_id}.outcome == 'success' && steps.{pre_id}.outcome != 'failure' && !cancelled()"
                )),
                continue_on_error.clone(),
            ))?;
            if let Some(post) = &use_.runs.post {
                let post_if = use_.runs.post_if.as_deref().unwrap_or("always()");
                let ran = format!(
                    "steps.{pre_id}.outcome != 'skipped' || steps.{}.outcome != 'skipped'",
                    use_.caller_id
                );
                self.posts.push(node_step(
                    &use_,
                    format!("Post {}", use_.caller_name),
                    None,
                    post,
                    env,
                    both(Some(&ran), Some(post_if)),
                    continue_on_error,
                ));
            }
            let ids = if track_fatal {
                vec![pre_id, use_.caller_id]
            } else {
                Vec::new()
            };
            return Ok(StepFatal {
                ids,
                can_checkpoint: false,
            });
        }

        // Without `continue-on-error` (and without `pre`), match `6626b808c`
        // verbatim: `main` keeps `caller.condition` directly with no `setup_id`.
        let main_condition = if absorb_errors {
            let setup_id = setup_id.expect("continue-on-error latches setup_id");
            Some(format!(
                "always() && steps.{setup_id}.outcome == 'success' && !cancelled()"
            ))
        } else {
            use_.caller.condition.clone()
        };
        self.push(node_step(
            &use_,
            use_.caller_name.clone(),
            Some(use_.caller_id.clone()),
            &use_.runs.main,
            env.clone(),
            main_condition,
            continue_on_error.clone(),
        ))?;
        if let Some(post) = &use_.runs.post {
            let post_if = use_.runs.post_if.as_deref().unwrap_or("always()");
            // Only after a main that ran: a skipped action has nothing to
            // clean up.
            let ran = format!("steps.{}.outcome != 'skipped'", use_.caller_id);
            self.posts.push(node_step(
                &use_,
                format!("Post {}", use_.caller_name),
                None,
                post,
                env,
                both(Some(&ran), Some(post_if)),
                continue_on_error,
            ));
        }
        Ok(if track_fatal || absorb_errors {
            StepFatal {
                ids: vec![use_.caller_id],
                can_checkpoint: true,
            }
        } else {
            StepFatal::none()
        })
    }

    fn push(&mut self, step: GiteaStep) -> Result<(), StepError> {
        if self.out.len() >= MAX_EXPANDED_STEPS {
            return Err(StepError::Refused(format!(
                "more than {MAX_EXPANDED_STEPS} steps once its actions are written into it"
            )));
        }
        // A step of an action has the `env:`, the `if:` and the secrets of every
        // step that called it.
        let texts = [&step.name, &step.run, &step.condition];
        let texts = texts.into_iter().flatten().map(String::len);
        let entries = step.env.iter().chain(&step.with);
        let entries = entries.map(|(name, value)| crate::budget::entry(name, value));
        let secrets = crate::budget::names(step.granted_secrets.iter().flatten());
        self.budget
            .text(texts.chain(entries).sum::<usize>() + secrets)?;
        self.out.push(step);
        Ok(())
    }

    /// Write `step` into the job, expanding it first when it uses an action.
    ///
    /// When `track_fatal` is true, `step` is inside a composite action, so
    /// every fatal step emitted here gets an id returned to the enclosing
    /// composite action to track its action-scoped `action_status`. When
    /// `absorb_errors` is true, an enclosing `uses:` step declared
    /// `continue-on-error: true`, so emitted fatal steps also get
    /// `continue_on_error: true` to keep the outer job green.
    fn step(
        &mut self,
        mut step: GiteaStep,
        depth: usize,
        track_fatal: bool,
        absorb_errors: bool,
        caller_after_failure: bool,
        caller_synthesized: bool,
    ) -> Result<StepFatal, StepError> {
        let Some(uses) = step.uses.clone() else {
            if !track_fatal {
                self.push(step)?;
                return Ok(StepFatal::none());
            }
            let own_continue = crate::gitea_actions::step_continue_on_error(&step)
                .map_err(|reason| format!("continue-on-error: {reason}"))?;
            if own_continue {
                self.push(step)?;
                return Ok(StepFatal::none());
            }
            let id = match step.id.clone() {
                Some(id) => {
                    self.used_ids.insert(id.to_ascii_lowercase());
                    id
                }
                None => {
                    let id = self.fresh_internal_id();
                    step.id = Some(id.clone());
                    id
                }
            };
            if absorb_errors {
                step.continue_on_error = Some(serde_json::Value::Bool(true));
            }
            self.push(step)?;
            return Ok(StepFatal {
                ids: vec![id],
                can_checkpoint: true,
            });
        };
        let Some(reference) = ActionReference::parse(&uses)? else {
            if track_fatal
                && absorb_errors
                && (uses.starts_with("actions/cache@")
                    || uses.starts_with("actions/upload-artifact@"))
            {
                let id = match step.id.clone() {
                    Some(id) => {
                        self.used_ids.insert(id.to_ascii_lowercase());
                        id
                    }
                    None => {
                        let id = self.fresh_internal_id();
                        step.id = Some(id.clone());
                        id
                    }
                };
                step.absorbed_error = true;
                self.push(step)?;
                return Ok(StepFatal {
                    ids: vec![id],
                    can_checkpoint: false,
                });
            }
            self.push(step)?;
            return Ok(StepFatal::none());
        };
        if depth >= MAX_ACTION_DEPTH {
            return Err(StepError::Refused(format!(
                "uses: {uses} — composite actions nest deeper than {MAX_ACTION_DEPTH}"
            )));
        }
        let refused_keys = [
            ("run", step.run.is_some()),
            ("shell", step.shell.is_some()),
            ("working-directory", step.working_directory.is_some()),
            ("timeout-minutes", step.timeout_minutes.is_some()),
        ]
        .into_iter()
        .filter_map(|(key, present)| present.then_some(key))
        .collect::<Vec<_>>();
        if !refused_keys.is_empty() {
            return Err(StepError::Refused(format!(
                "uses: {uses} — {} on a step that runs a composite action is not supported",
                refused_keys.join(", ")
            )));
        }
        let own_continue = crate::gitea_actions::step_continue_on_error(&step)
            .map_err(|reason| format!("uses: {uses} — {reason}"))?;
        let inner_absorb = absorb_errors || own_continue;
        let step_after_failure = caller_after_failure
            || (!caller_synthesized
                && step
                    .condition
                    .as_deref()
                    .is_some_and(crate::condition::runs_after_failure));

        let loaded = match self.cache.get(&reference) {
            Some(loaded) => loaded.clone(),
            None => {
                let loaded = match self.loader.load(&reference) {
                    Ok(loaded) => loaded,
                    Err(ActionLoadError::Refused(reason)) => {
                        return Err(StepError::Refused(format!("uses: {uses} — {reason}")))
                    }
                    Err(ActionLoadError::Failed(error)) => {
                        return Err(StepError::Failed(error.context(format!(
                            "loading action {uses} for job {}",
                            self.job_name
                        ))))
                    }
                };
                self.cache.insert(reference.clone(), loaded.clone());
                loaded
            }
        };
        let label = reference.label();
        // Read again for every step that uses it.
        self.budget.text(loaded.manifest.len())?;
        let action = parse_manifest(&label, &loaded.manifest)?;
        let inputs = resolve_inputs(&label, &action.inputs, &step.with, &self.budget)?;

        let caller_id = match &step.id {
            Some(id) => {
                self.used_ids.insert(id.to_ascii_lowercase());
                id.clone()
            }
            None => self.fresh_id(),
        };
        let caller_name = step.name.clone().unwrap_or_else(|| label.clone());
        let inner_ids = match &action.runs {
            ParsedRuns::Composite(steps) => steps.as_slice(),
            ParsedRuns::Node(_) => &[],
        }
        .iter()
        .filter_map(|inner| inner.id.clone())
        .collect::<Vec<_>>();
        // All of the job's secrets the action's steps may read: what the
        // workflow's step hands it — or, for an action an action calls, what
        // the outermost one was handed. An action has no secrets context of
        // its own, so nothing it writes can ask for more (card_e42a6d0af271).
        let granted = step.granted_secrets.clone().unwrap_or_else(|| {
            let mut names = std::collections::BTreeSet::new();
            for value in step.with.values().chain(step.env.values()) {
                crate::gitea_actions::secrets_named(value, &mut names);
            }
            names
        });
        let context = ActionContext {
            label: &label,
            inputs: &inputs,
            inner_ids: &inner_ids,
            caller_id: &caller_id,
            reference: &reference,
            sha: &loaded.sha,
            granted: &granted,
            budget: self.budget.clone(),
        };

        // What `uses:` resolved to goes in the job log before anything of the
        // action runs: a tag can move, the SHA cannot. Assign a synthetic
        // `setup_id` only when needed (`continue-on-error` in the call chain,
        // or a JavaScript action with `pre:`) so ordinary workflows without
        // `continue-on-error` expand identically to `6626b808c`.
        let needs_setup_id =
            inner_absorb || matches!(&action.runs, ParsedRuns::Node(runs) if runs.pre.is_some());
        let setup_id = needs_setup_id.then(|| self.fresh_internal_id());
        self.push(GiteaStep {
            name: Some(format!("Set up {caller_name}")),
            uses: None,
            run: Some(format!(
                "echo 'Action {label} is commit {} from {}'",
                loaded.sha, loaded.origin
            )),
            shell: Some("sh".to_string()),
            working_directory: None,
            id: setup_id.clone(),
            continue_on_error: None,
            timeout_minutes: None,
            env: HashMap::new(),
            condition: step.condition.clone(),
            with: HashMap::new(),
            granted_secrets: Some(std::collections::BTreeSet::new()),
            action: None,
            absorbed_error: false,
        })?;

        let steps = match action.runs {
            ParsedRuns::Composite(steps) => steps,
            ParsedRuns::Node(runs) => {
                let files = match self.loader.files(&reference, &loaded) {
                    Ok(files) => files,
                    Err(ActionLoadError::Refused(reason)) => {
                        return Err(StepError::Refused(format!("uses: {uses} — {reason}")))
                    }
                    Err(ActionLoadError::Failed(error)) => {
                        return Err(StepError::Failed(error.context(format!(
                            "packing action {uses} for job {}",
                            self.job_name
                        ))))
                    }
                };
                let fatal = self.node_steps(
                    NodeUse {
                        runs,
                        files,
                        reference: &reference,
                        inputs: &inputs,
                        caller: &step,
                        caller_id,
                        caller_name,
                        granted,
                    },
                    setup_id.as_deref(),
                    &action.outputs,
                    track_fatal,
                    inner_absorb,
                )?;
                return Ok(if track_fatal && !own_continue {
                    fatal
                } else {
                    StepFatal::none()
                });
            }
        };
        // A composite action that names its own directory gets its files
        // beside every one of its `run:` steps, as on GitHub, where each of
        // them has `GITHUB_ACTION_PATH`. One that names it nowhere runs as it
        // always did — and a runner that cannot fetch an action's files can
        // still take its job.
        let files = if names_its_directory(&steps) {
            match self.loader.files(&reference, &loaded) {
                Ok(files) => Some(files),
                Err(ActionLoadError::Refused(reason)) => {
                    return Err(StepError::Refused(format!("uses: {uses} — {reason}")))
                }
                Err(ActionLoadError::Failed(error)) => {
                    return Err(StepError::Failed(error.context(format!(
                        "packing action {uses} for job {}",
                        self.job_name
                    ))))
                }
            }
        } else {
            None
        };

        // Without `continue-on-error` anywhere in the call chain, expand
        // identically to `6626b808c`: same steps, ids, conditions, and outputs.
        if !inner_absorb {
            for inner in steps {
                let mut inner = context.rewrite(inner, &step, &caller_name)?;
                inner.condition = both(step.condition.as_deref(), inner.condition.as_deref());
                if let (Some(files), Some(_)) = (&files, &inner.run) {
                    let (repository, git_ref) = action_identity(&reference);
                    inner.action = Some(rg_process::ci_steps::ActionStep {
                        files: files.clone(),
                        repository,
                        git_ref,
                        using: rg_process::ci_steps::ActionStep::COMPOSITE.to_string(),
                        entry: String::new(),
                        state: caller_id.clone(),
                    });
                }
                self.step(inner, depth + 1, false, false, false, false)?;
            }
            if step.id.is_some() || !action.outputs.is_empty() {
                let mut env = HashMap::new();
                let mut lines = vec![
                    "d=\"plombir-git-output-$(od -An -N16 -tx1 /dev/urandom 2>/dev/null | tr -d ' \\n')\""
                        .to_string(),
                    "[ \"$d\" = plombir-git-output- ] && d=\"plombir-git-output-$$-$(date +%s)\""
                        .to_string(),
                ];
                for (index, (name, output)) in action.outputs.iter().enumerate() {
                    let raw = output
                        .value
                        .as_ref()
                        .and_then(scalar_text)
                        .unwrap_or_default();
                    let value = context.text(&raw)?;
                    let variable = format!("PLOMBIR_GIT_ACTION_OUTPUT_{index}");
                    lines.push(format!(
                        "printf '%s<<%s\\n%s\\n%s\\n' '{name}' \"$d\" \"${variable}\" \"$d\" >> \"$GITHUB_OUTPUT\""
                    ));
                    env.insert(variable, value);
                }
                if action.outputs.is_empty() {
                    lines = vec![":".to_string()];
                }
                self.push(GiteaStep {
                    name: Some(format!("Outputs of {caller_name}")),
                    uses: None,
                    run: Some(lines.join("\n")),
                    shell: Some("sh".to_string()),
                    working_directory: None,
                    id: Some(caller_id),
                    continue_on_error: None,
                    timeout_minutes: None,
                    env,
                    condition: step.condition.clone(),
                    with: HashMap::new(),
                    granted_secrets: Some(granted.clone()),
                    action: None,
                    absorbed_error: false,
                })?;
            }
            return Ok(StepFatal::none());
        }

        let setup_id = setup_id.expect("continue-on-error composite latches setup_id");
        // Scan raw composite steps and action outputs without buffering copies
        // of `caller.env`, so nested JS actions with `pre` + `continue-on-error`
        // forward undeclared outputs while the step loop stays O(1) in memory
        // and stops at the text budget immediately.
        self.referenced_outputs
            .scan_composite_raw(&steps, &action.outputs, &context);

        let mut status = ActionStatusState::default();
        for inner in steps {
            // Lazy compaction: emit `Check status` only when a subsequent step
            // actually needs `status`, never as a dead trailing step at 16/32.
            if status.tail_fatal.len() >= MAX_TAIL_FATAL {
                let cp_id = self.fresh_internal_id();
                let ok = status.action_succeeded_expr();
                self.push(GiteaStep {
                    name: Some(format!("Check status of {caller_name}")),
                    uses: None,
                    run: Some(":".to_string()),
                    shell: Some("sh".to_string()),
                    working_directory: None,
                    id: Some(cp_id.clone()),
                    continue_on_error: None,
                    timeout_minutes: None,
                    env: HashMap::new(),
                    condition: Some(format!(
                        "always() && steps.{setup_id}.outcome == 'success' && ({ok})"
                    )),
                    with: HashMap::new(),
                    granted_secrets: Some(std::collections::BTreeSet::new()),
                    action: None,
                    absorbed_error: false,
                })?;
                status.checkpoint = Some(cp_id);
                status.tail_fatal.clear();
            }
            let mut inner = context.rewrite(inner, &step, &caller_name)?;
            let inner_had_no_condition = inner.condition.is_none();
            let inner_after_failure = step_after_failure
                || inner
                    .condition
                    .as_deref()
                    .is_some_and(crate::condition::runs_after_failure);
            let is_native = inner
                .uses
                .as_deref()
                .is_some_and(crate::gitea_actions::is_native_action);
            let inner_synthesized = if is_native {
                inner.condition = native_action_step_condition(
                    &setup_id,
                    step.condition.as_deref(),
                    inner.condition.as_deref(),
                    &status,
                    inner_absorb,
                    step_after_failure,
                    caller_synthesized,
                );
                false
            } else {
                let (cond, synthesized) = action_step_condition(
                    &setup_id,
                    step.condition.as_deref(),
                    inner.condition.as_deref(),
                    &status,
                    inner_absorb,
                );
                inner.condition = cond;
                synthesized
            };
            if let (Some(files), Some(_)) = (&files, &inner.run) {
                let (repository, git_ref) = action_identity(&reference);
                inner.action = Some(rg_process::ci_steps::ActionStep {
                    files: files.clone(),
                    repository,
                    git_ref,
                    using: rg_process::ci_steps::ActionStep::COMPOSITE.to_string(),
                    entry: String::new(),
                    state: caller_id.clone(),
                });
            }
            let child_fatal = self.step(
                inner,
                depth + 1,
                true,
                inner_absorb,
                inner_after_failure,
                inner_synthesized,
            )?;
            if child_fatal.ids.is_empty() {
                continue;
            }
            if status.tail_fatal.len() + child_fatal.ids.len() >= MAX_TAIL_FATAL
                && child_fatal.can_checkpoint
                && child_fatal.ids.len() == 1
                && inner_had_no_condition
            {
                status.checkpoint = Some(child_fatal.ids.into_iter().next().expect("len 1"));
                status.tail_fatal.clear();
            } else {
                status.tail_fatal.extend(child_fatal.ids);
            }
        }

        // The caller reads the action's outputs as `steps.<id>.outputs.<name>`
        // and its status as `steps.<id>.outcome` / `conclusion`: one more step
        // carries `caller_id`, runs whenever the action entered (even after an
        // inner failure, matching `CompositeActionHandler.ProcessOutputs()`),
        // writes each declared output to `$GITHUB_OUTPUT`, and exits 1 if any
        // fatal inner step failed (with `continue_on_error: true` when the
        // action absorbs errors). Also emitted when this nested composite
        // compacted into a `checkpoint`, so the parent only checks `caller_id`.
        let emitted_summary = step.id.is_some()
            || !action.outputs.is_empty()
            || (track_fatal
                && !own_continue
                && (status.checkpoint.is_some() || status.tail_fatal.len() >= MAX_TAIL_FATAL));
        if emitted_summary {
            let mut env = HashMap::new();
            let mut lines = Vec::new();
            if !action.outputs.is_empty() {
                lines.push(
                    "d=\"plombir-git-output-$(od -An -N16 -tx1 /dev/urandom 2>/dev/null | tr -d ' \\n')\""
                        .to_string(),
                );
                lines.push(
                    "[ \"$d\" = plombir-git-output- ] && d=\"plombir-git-output-$$-$(date +%s)\""
                        .to_string(),
                );
                for (index, (name, output)) in action.outputs.iter().enumerate() {
                    let raw = output
                        .value
                        .as_ref()
                        .and_then(scalar_text)
                        .unwrap_or_default();
                    let value = context.text(&raw)?;
                    let variable = format!("PLOMBIR_GIT_ACTION_OUTPUT_{index}");
                    lines.push(format!(
                        "printf '%s<<%s\\n%s\\n%s\\n' '{name}' \"$d\" \"${variable}\" \"$d\" >> \"$GITHUB_OUTPUT\""
                    ));
                    env.insert(variable, value);
                }
            }
            status.append_outcome_check(&mut lines, &mut env);
            if lines.is_empty() {
                lines.push(":".to_string());
            }
            self.push(GiteaStep {
                name: Some(format!("Outputs of {caller_name}")),
                uses: None,
                run: Some(lines.join("\n")),
                shell: Some("sh".to_string()),
                working_directory: None,
                id: Some(caller_id.clone()),
                continue_on_error: inner_absorb.then_some(serde_json::Value::Bool(true)),
                timeout_minutes: None,
                env,
                condition: Some(format!("always() && steps.{setup_id}.outcome == 'success'")),
                with: HashMap::new(),
                granted_secrets: Some(granted.clone()),
                action: None,
                absorbed_error: false,
            })?;
        }
        Ok(if track_fatal && !own_continue {
            if emitted_summary {
                StepFatal {
                    ids: vec![caller_id],
                    can_checkpoint: true,
                }
            } else {
                StepFatal {
                    ids: status.tail_fatal,
                    can_checkpoint: false,
                }
            }
        } else {
            StepFatal::none()
        })
    }
}

/// The value of each input the action declares: the caller's `with:`, else
/// the declared default, else empty — and a refusal for a required input the
/// caller left out or a `with:` key the action does not declare.
fn resolve_inputs(
    label: &str,
    declared: &BTreeMap<String, ActionInput>,
    with: &HashMap<String, String>,
    budget: &Budget,
) -> Result<BTreeMap<String, String>, String> {
    let mut unknown = with
        .keys()
        .filter(|key| !declared.keys().any(|name| is_input(key, name)))
        .cloned()
        .collect::<Vec<_>>();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(format!(
            "action {label} declares no input {} (it declares: {})",
            unknown.join(", "),
            if declared.is_empty() {
                "none".to_string()
            } else {
                declared.keys().cloned().collect::<Vec<_>>().join(", ")
            }
        ));
    }
    let mut inputs = BTreeMap::new();
    for (name, input) in declared {
        let given = with
            .iter()
            .find(|(key, _)| is_input(key, name))
            .map(|(_, value)| value.clone());
        let value = match given {
            Some(value) => value,
            None => match input.default.as_ref().and_then(scalar_text) {
                Some(default) => input_default(&default, budget)?,
                None if input.required.as_ref().and_then(required_flag) == Some(true) => {
                    return Err(format!(
                        "action {label} requires input `{name}`, and the step gives it no value"
                    ))
                }
                None => String::new(),
            },
        };
        inputs.insert(name.to_ascii_lowercase(), value);
    }
    Ok(inputs)
}

/// An input's default with the expressions this engine answers when it reads
/// the workflow filled in — the shape `actions/setup-node`'s `token:` has,
/// `${{ github.server_url == 'https://github.com' && github.token || '' }}`.
///
/// `github.token` is empty: GitHub's token does not exist here, and the job's
/// own `CI_JOB_TOKEN` is never handed to an action under its name — it would
/// travel to whatever API the action calls with it. `github.server_url` is
/// empty too, so a default that compares it with GitHub's address says no. An
/// expression that reads anything else is left as written, for the workflow
/// check to judge.
fn input_default(text: &str, budget: &Budget) -> Result<String, String> {
    if !text.contains("${{") {
        return Ok(text.to_string());
    }
    let context: HashMap<String, String> = ["github.token", "github.server_url"]
        .into_iter()
        .map(|name| (name.to_string(), String::new()))
        .collect();
    map_groups(text, |body| {
        Ok(
            match rg_process::ci_condition::evaluate_text(body, &context) {
                Ok(value) => {
                    budget.text(value.len())?;
                    value
                }
                Err(_) => format!("${{{{ {body} }}}}"),
            },
        )
    })
}

/// What one use of an action resolves its steps' text against.
struct ActionContext<'a> {
    label: &'a str,
    /// Lowercased input name → value.
    inputs: &'a BTreeMap<String, String>,
    /// The ids the action's own steps declare.
    inner_ids: &'a [String],
    /// The id the caller's step runs under; inner ids are prefixed with it.
    caller_id: &'a str,
    reference: &'a ActionReference,
    sha: &'a str,
    /// The secrets every step of this use may read.
    granted: &'a std::collections::BTreeSet<String>,
    budget: Budget,
}

impl ActionContext<'_> {
    /// One of the action's steps, as the job will run it.
    fn rewrite(
        &self,
        inner: GiteaStep,
        caller: &GiteaStep,
        caller_name: &str,
    ) -> Result<GiteaStep, String> {
        let label = self.label;
        if inner.timeout_minutes.is_some() {
            return Err(format!(
                "action {label}: timeout-minutes on a composite action's step is not supported"
            ));
        }
        if inner.run.is_some() && inner.shell.is_none() {
            return Err(format!(
                "action {label}: a composite action's run: step must name its shell:"
            ));
        }
        if inner.run.is_none() && inner.uses.is_none() {
            return Err(format!(
                "action {label}: a composite action's step needs run: or uses:"
            ));
        }
        let inner_label = inner.name.clone().unwrap_or_else(|| match &inner.run {
            Some(run) => format!("Run {}", run.lines().next().unwrap_or_default().trim()),
            None => inner.uses.clone().unwrap_or_default(),
        });
        let mut env = HashMap::new();
        for (name, value) in &caller.env {
            env.insert(name.clone(), value.clone());
        }
        for (name, value) in &inner.env {
            env.insert(name.clone(), self.path_text(value)?);
        }
        let mut with = HashMap::new();
        for (name, value) in &inner.with {
            with.insert(name.clone(), self.text(value)?);
        }
        let condition = inner
            .condition
            .as_deref()
            .map(|condition| self.expression(condition))
            .transpose()?;
        Ok(GiteaStep {
            // An unnamed step is labelled with the first line of its `run:`,
            // which may read the action's directory.
            name: Some(format!("{caller_name} / {}", self.path_text(&inner_label)?)),
            uses: inner
                .uses
                .as_deref()
                .map(|uses| self.text(uses))
                .transpose()?,
            run: inner
                .run
                .as_deref()
                .map(|run| self.path_text(run))
                .transpose()?,
            shell: inner.shell.clone(),
            working_directory: inner
                .working_directory
                .as_deref()
                .map(|directory| self.path_text(directory))
                .transpose()?,
            id: inner.id.as_deref().map(|id| self.prefixed(id)),
            continue_on_error: inner.continue_on_error.clone(),
            timeout_minutes: None,
            env,
            condition,
            with,
            granted_secrets: Some(self.granted.clone()),
            action: None,
            absorbed_error: false,
        })
    }

    fn prefixed(&self, id: &str) -> String {
        format!("{}__{id}", self.caller_id)
    }

    /// A text field: every `${{ inputs.<name> }}` becomes the input's value
    /// as written, every other expression has its `inputs.*` and the
    /// action's own `steps.*` rewritten in place.
    ///
    /// The result holds no `${{` but the ones written here: the caller's input
    /// values and the expressions rewritten in place. Text that would become
    /// an expression only once its own pieces are read — `$${{ '{' }}{
    /// secrets.X }}` — is refused, or an action could name a secret its
    /// expressions are not allowed to.
    fn text(&self, text: &str) -> Result<String, String> {
        self.text_in(text, false)
    }

    /// [`Self::text`] for a step's `run:`, an `env:` value or its
    /// `working-directory`, where `${{ github.action_path }}` — read whole —
    /// is the action's directory: [`ACTION_PATH_PLACEHOLDER`], which the
    /// runner sets for a step that has the action's files beside it.
    ///
    /// [`ACTION_PATH_PLACEHOLDER`]: rg_process::ci_steps::ACTION_PATH_PLACEHOLDER
    fn path_text(&self, text: &str) -> Result<String, String> {
        self.text_in(text, true)
    }

    fn text_in(&self, text: &str, action_path: bool) -> Result<String, String> {
        let mut written = 0;
        let out = map_groups(text, |expression| {
            if action_path && expression == "github.action_path" {
                return Ok(rg_process::ci_steps::ACTION_PATH_PLACEHOLDER.to_string());
            }
            if let Some(name) = whole_input(expression) {
                let value = self.input(name)?;
                self.budget.text(value.len())?;
                let value = value.to_string();
                written += value.matches("${{").count();
                return Ok(value);
            }
            let body = self.expression_body(expression)?;
            // `${{ github.action_ref }}` became one string literal: in text it
            // is that text, not an expression the job would have to evaluate.
            Ok(match single_literal(&body) {
                Some(literal) => literal,
                None => {
                    written += 1;
                    format!("${{{{ {body} }}}}")
                }
            })
        })?;
        if out.matches("${{").count() != written {
            return Err(format!(
                "action {} writes `${{{{` that is not an expression of its own — text that turns \
                 into an expression only after its pieces are read is not supported",
                self.label
            ));
        }
        Ok(out)
    }

    /// An `if:`, with or without its `${{ }}`. An input is always a string
    /// literal here — even read whole — so its value cannot become operators
    /// of the condition.
    fn expression(&self, condition: &str) -> Result<String, String> {
        if condition.contains("${{") {
            map_groups(condition, |expression| {
                Ok(format!("${{{{ {} }}}}", self.expression_body(expression)?))
            })
        } else {
            self.expression_body(condition)
        }
    }

    fn input(&self, name: &str) -> Result<&str, String> {
        self.inputs
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
            .ok_or_else(|| {
                format!(
                    "action {} reads input `{name}`, which it does not declare",
                    self.label
                )
            })
    }

    /// The inside of one expression: `inputs.<name>` becomes a string
    /// literal, the action's own `steps.<id>` its prefixed id, and
    /// `github.action_repository` / `github.action_ref` what the reference
    /// names. `github.action_path` is not an expression of its own: it is
    /// read whole in a step's `run:`, `env:` and `working-directory`
    /// ([`Self::path_text`]), and refused anywhere else.
    fn expression_body(&self, expression: &str) -> Result<String, String> {
        if expression.contains("github.action_path") {
            return Err(format!(
                "action {} reads github.action_path in `${{{{ {expression} }}}}`; it is read \
                 whole — `${{{{ github.action_path }}}}` — in a step's run:, env: and \
                 working-directory:, and nowhere else",
                self.label
            ));
        }
        let (repository, git_ref) = match self.reference {
            ActionReference::Local { .. } => (String::new(), self.sha.to_string()),
            ActionReference::Remote {
                owner,
                repo,
                git_ref,
                ..
            } => (format!("{owner}/{repo}"), git_ref.clone()),
        };
        let mut out = String::with_capacity(expression.len());
        let bytes = expression.as_bytes();
        let mut index = 0;
        let mut quote: Option<u8> = None;
        'scan: while index < bytes.len() {
            let byte = bytes[index];
            if let Some(open) = quote {
                if byte == open {
                    out.push(open as char);
                    index += 1;
                    if bytes.get(index) == Some(&open) {
                        out.push(open as char);
                        index += 1;
                    } else {
                        quote = None;
                    }
                } else {
                    let ch = expression[index..].chars().next().expect("in bounds");
                    out.push(ch);
                    index += ch.len_utf8();
                }
                continue;
            }
            if matches!(byte, b'\'' | b'"') {
                quote = Some(byte);
                out.push(byte as char);
                index += 1;
                continue;
            }
            let boundary =
                index == 0 || (!is_identifier_byte(bytes[index - 1]) && bytes[index - 1] != b'.');
            if boundary {
                let rest = &expression[index..];
                if let Some(name) = identifier_after(rest, "inputs.") {
                    let value = self.input(name)?;
                    if value.contains("${{") {
                        return Err(format!(
                            "action {} reads input `{name}` inside an expression, and the step \
                             gives it an expression of its own; pass it a plain value, or read \
                             it as a whole `${{{{ inputs.{name} }}}}`",
                            self.label
                        ));
                    }
                    self.budget.text(value.len())?;
                    out.push('\'');
                    out.push_str(&value.replace('\'', "''"));
                    out.push('\'');
                    index += "inputs.".len() + name.len();
                    continue;
                }
                if let Some(name) = identifier_after(rest, "secrets.") {
                    return Err(format!(
                        "action {} reads secrets.{name}; an action has no secrets context, as \
                         on GitHub — the workflow passes what it needs as an input",
                        self.label
                    ));
                }
                if let Some(id) = identifier_after(rest, "steps.") {
                    if let Some(declared) = self
                        .inner_ids
                        .iter()
                        .find(|inner| inner.eq_ignore_ascii_case(id))
                    {
                        out.push_str("steps.");
                        out.push_str(&self.prefixed(declared));
                        index += "steps.".len() + id.len();
                        continue;
                    }
                }
                for (key, value) in [
                    ("github.action_repository", repository.as_str()),
                    ("github.action_ref", git_ref.as_str()),
                ] {
                    if rest.starts_with(key)
                        && rest[key.len()..]
                            .bytes()
                            .next()
                            .is_none_or(|next| !is_identifier_byte(next) && next != b'.')
                    {
                        out.push('\'');
                        out.push_str(&value.replace('\'', "''"));
                        out.push('\'');
                        index += key.len();
                        continue 'scan;
                    }
                }
            }
            let ch = expression[index..].chars().next().expect("in bounds");
            out.push(ch);
            index += ch.len_utf8();
        }
        Ok(out)
    }
}

/// `text` with every `${{ … }}` group replaced by what `map` makes of its
/// trimmed inside.
fn map_groups(
    text: &str,
    mut map: impl FnMut(&str) -> Result<String, String>,
) -> Result<String, String> {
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

/// The text of `body` when it is exactly one `'…'` string literal.
pub(crate) fn single_literal(body: &str) -> Option<String> {
    let inner = body.strip_prefix('\'')?.strip_suffix('\'')?;
    (!inner.replace("''", "").contains('\'')).then(|| inner.replace("''", "'"))
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// `name` when `text` starts with `prefix` followed by an identifier.
fn identifier_after<'t>(text: &'t str, prefix: &str) -> Option<&'t str> {
    let rest = text.strip_prefix(prefix)?;
    let end = rest
        .bytes()
        .position(|byte| !is_identifier_byte(byte))
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// `name` when the whole expression is `inputs.<name>`.
fn whole_input(expression: &str) -> Option<&str> {
    identifier_after(expression, "inputs.").filter(|name| expression == format!("inputs.{name}"))
}

fn unwrap_expression(condition: &str) -> &str {
    let trimmed = condition.trim();
    trimmed
        .strip_prefix("${{")
        .and_then(|inner| inner.strip_suffix("}}"))
        .map(str::trim)
        .unwrap_or(trimmed)
}

// ── Loading ────────────────────────────────────────────────────────────

/// A repository of this instance an action may come from, as the database
/// answers for it.
#[derive(Debug, Clone)]
pub(crate) struct InstanceRepository {
    /// Its directory under the repository root, `<namespace>/<name>.git`.
    pub path: PathBuf,
    pub is_private: bool,
    pub id: i64,
}

/// Looks a repository of this instance up by `owner/repo`.
pub(crate) type InstanceLookup<'a> =
    dyn Fn(&str, &str) -> anyhow::Result<Option<InstanceRepository>> + Send + Sync + 'a;

/// Loads actions for one trigger of one workflow repository.
pub(crate) struct RepositoryActionLoader<'a> {
    pub policy: &'a ActionsPolicy,
    /// The repository the workflow lives in, and the commit being built:
    /// `./path` actions are read from there.
    pub workflow_repo: &'a Path,
    pub workflow_repo_id: i64,
    pub commit_sha: &'a str,
    /// Where the instance keeps repositories; the upstream cache lives under
    /// it in [`ACTIONS_CACHE_DIR`].
    pub repo_root: &'a Path,
    pub lookup: &'a InstanceLookup<'a>,
}

/// The directory under the repository root that holds the upstream cache.
/// Underscore-led like `_ci_cache`, so no owner name can collide with it.
pub(crate) const ACTIONS_CACHE_DIR: &str = "_ci_actions";

/// See [`rg_core::ci::ACTION_ARCHIVES_DIR`]; archives are named by
/// [`archive_key`].
pub(crate) const ACTION_ARCHIVES_DIR: &str = rg_core::ci::ACTION_ARCHIVES_DIR;

/// Make the archive of `path` at `sha` of `repository` under `archives`,
/// unless it is already there — `git archive`, so what a runner unpacks is
/// exactly the committed tree, with what a release leaves out
/// ([`rg_git::whole_tree`]). Bounded by `max_mb` (`0`: no bound) like the
/// upstream cache, and the archives used least recently go once they hold
/// more.
pub(crate) fn pack_action(
    archives: &Path,
    repository: &Path,
    sha: &str,
    path: &str,
    key: &str,
    max_mb: u64,
) -> Result<PathBuf, ActionLoadError> {
    let target = archives.join(format!("{key}.tar"));
    if target.is_file() {
        touch_file(&target);
        return Ok(target);
    }
    std::fs::create_dir_all(archives).map_err(|error| {
        ActionLoadError::Failed(anyhow::anyhow!(
            "failed to create {}: {error}",
            archives.display()
        ))
    })?;
    let partial = archives.join(rg_core::staging::action_archive_spool_name(
        key,
        uuid::Uuid::new_v4(),
    ));
    let git = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?;
    // Never the commit itself: for one, git fills in the files that are marked
    // `export-subst`, each of them in memory (card_74f1177fd892).
    let tree = if path.is_empty() {
        format!("{sha}^{{tree}}")
    } else {
        format!("{sha}:{path}")
    };
    let whole = rg_git::whole_tree::WholeTree::of(repository).map_err(ActionLoadError::Failed)?;
    // Counted while it is written: one file under many names is an archive of
    // any size (card_a4db13fd644c).
    let limit = match max_mb {
        0 => u64::MAX,
        max_mb => max_mb.saturating_mul(1024 * 1024),
    };
    let mut file = std::fs::File::create(&partial).map_err(|error| {
        ActionLoadError::Failed(anyhow::anyhow!(
            "failed to create {}: {error}",
            partial.display()
        ))
    })?;
    let written = Arc::new(Mutex::new(Ok(0)));
    let sink = Arc::clone(&written);
    let packed = rg_git::invocation::local(git)
        .run_into(
            &["archive", "--format=tar", &tree],
            Some(whole.path()),
            Box::new(move |bytes| {
                let mut written = sink.lock().unwrap_or_else(|error| error.into_inner());
                let Ok(before) = *written else {
                    return ControlFlow::Break(());
                };
                let now = before + bytes.len() as u64;
                *written = if now > limit {
                    Ok(now)
                } else {
                    file.write_all(bytes).map(|()| now)
                };
                match *written {
                    Ok(now) if now <= limit => ControlFlow::Continue(()),
                    _ => ControlFlow::Break(()),
                }
            }),
        )
        .and_then(|output| output.map_or(Ok(()), |output| output.ensure_success()));
    let written = std::mem::replace(
        &mut *written.lock().unwrap_or_else(|error| error.into_inner()),
        Ok(0),
    );
    let written = packed
        .and_then(|()| written.context("write the archive"))
        .map_err(|error| {
            discard_file(&partial);
            ActionLoadError::Failed(error.context("pack an action's files"))
        })?;
    if written > limit {
        discard_file(&partial);
        return Err(ActionLoadError::Refused(format!(
            "the action's files are more than ci.actions_cache_max_mb = {max_mb} MiB"
        )));
    }
    std::fs::rename(&partial, &target).map_err(|error| {
        discard_file(&partial);
        ActionLoadError::Failed(anyhow::anyhow!("failed to keep an action archive: {error}"))
    })?;
    evict_archives(archives, &target, max_mb);
    Ok(target)
}

fn discard_file(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), %error, "failed to remove a partial action archive");
        }
    }
}

/// Mark an archive used, for the eviction below.
fn touch_file(path: &Path) {
    if let Ok(file) = std::fs::File::options().append(true).open(path) {
        let _touched = file.set_modified(std::time::SystemTime::now());
    }
}

/// Remove the archives used least recently once they hold more than `max_mb`,
/// never `keep`.
fn evict_archives(archives: &Path, keep: &Path, max_mb: u64) {
    if max_mb == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(archives) else {
        return;
    };
    let mut found: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "tar"))
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .collect();
    let mut total: u64 = found.iter().map(|(_, bytes, _)| *bytes).sum();
    found.sort_by_key(|(used, _, _)| *used);
    for (_, bytes, path) in found {
        if total <= max_mb.saturating_mul(1024 * 1024) {
            break;
        }
        if path == keep {
            continue;
        }
        discard_file(&path);
        total = total.saturating_sub(bytes);
    }
}

/// Serialises every fetch into the upstream cache in this process: two
/// triggers fetching into one cached repository, or an eviction under a fetch,
/// would otherwise race on the same directory.
static UPSTREAM_CACHE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl ActionLoader for RepositoryActionLoader<'_> {
    fn files(
        &self,
        reference: &ActionReference,
        loaded: &LoadedAction,
    ) -> Result<rg_process::ci_steps::ActionFiles, ActionLoadError> {
        let (ActionReference::Remote { path, .. }, Some(source)) = (reference, &loaded.source)
        else {
            return Ok(match reference {
                ActionReference::Local { path } => {
                    rg_process::ci_steps::ActionFiles::Workspace { path: path.clone() }
                }
                ActionReference::Remote { .. } => {
                    return Err(ActionLoadError::Failed(anyhow::anyhow!(
                        "action {} was loaded from no repository on this server",
                        reference.label()
                    )))
                }
            });
        };
        let key = archive_key(&source.to_string_lossy(), &loaded.sha, path);
        pack_action(
            &self.repo_root.join(ACTION_ARCHIVES_DIR),
            source,
            &loaded.sha,
            path,
            &key,
            self.policy.cache_max_mb(),
        )?;
        Ok(rg_process::ci_steps::ActionFiles::Archive { key })
    }

    fn load(&self, reference: &ActionReference) -> Result<LoadedAction, ActionLoadError> {
        match reference {
            ActionReference::Local { path } => {
                let repo = rg_git::repository::open(self.workflow_repo).map_err(|error| {
                    ActionLoadError::Failed(anyhow::anyhow!(
                        "failed to open the workflow repository: {error}"
                    ))
                })?;
                let manifest = read_manifest(&repo, self.commit_sha, path)?;
                Ok(LoadedAction {
                    sha: self.commit_sha.to_string(),
                    origin: "this repository".to_string(),
                    manifest,
                    source: None,
                })
            }
            ActionReference::Remote {
                owner,
                repo,
                path,
                git_ref,
            } => {
                let full_sha = is_full_sha(git_ref);
                if self.policy.require_full_sha() && !full_sha {
                    return Err(ActionLoadError::Refused(format!(
                        "`{git_ref}` is not a full commit SHA, and this instance loads actions \
                         only by one (ci.actions_require_full_sha)"
                    )));
                }
                let instance = (self.lookup)(owner, repo)?;
                if let Some(instance) = instance {
                    return self.load_from_instance(owner, repo, path, git_ref, &instance);
                }
                if !self.policy.allows(ActionSource::Upstream) {
                    let mut reason = format!(
                        "no repository {owner}/{repo} on this instance, and source \"upstream\" \
                         ({}) is not allowed (ci.actions_sources = {})",
                        self.policy.upstream_url(),
                        self.policy.allowed_names()
                    );
                    if !self.policy.allows(ActionSource::Instance) {
                        reason = format!(
                            "source \"upstream\" ({}) is not allowed, and neither is \
                             \"instance\" (ci.actions_sources = {})",
                            self.policy.upstream_url(),
                            self.policy.allowed_names()
                        );
                    }
                    return Err(ActionLoadError::Refused(reason));
                }
                self.load_from_upstream(owner, repo, path, git_ref)
            }
        }
    }
}

impl RepositoryActionLoader<'_> {
    fn load_from_instance(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        git_ref: &str,
        instance: &InstanceRepository,
    ) -> Result<LoadedAction, ActionLoadError> {
        if !self.policy.allows(ActionSource::Instance) {
            return Err(ActionLoadError::Refused(format!(
                "source \"instance\" ({owner}/{repo} on this instance) is not allowed \
                 (ci.actions_sources = {})",
                self.policy.allowed_names()
            )));
        }
        // A private repository's actions are its owner's to share, and nothing
        // records that it was shared: another repository's workflow would
        // otherwise run — and print — whatever it holds.
        if instance.is_private && instance.id != self.workflow_repo_id {
            return Err(ActionLoadError::Refused(format!(
                "{owner}/{repo} is a private repository of this instance; actions load from its \
                 public repositories and from the workflow's own"
            )));
        }
        let repository = rg_git::repository::open(&instance.path).map_err(|error| {
            ActionLoadError::Failed(anyhow::anyhow!(
                "failed to open the action repository {owner}/{repo}: {error}"
            ))
        })?;
        let absent = || {
            ActionLoadError::Refused(format!(
                "{owner}/{repo} on this instance has no tag, branch or commit `{git_ref}`"
            ))
        };
        let sha = resolve_local_ref(&repository, git_ref)?.ok_or_else(absent)?;
        // The object database holds more than the repository's readers are
        // shown: the head of a private fork's pull request, what a force push
        // took off a branch. An id that names such a commit is refused as every
        // read by id refuses it, in the words of a commit that is not there.
        if is_full_sha(git_ref)
            && !rg_git::ref_advertisement::commit_visible_to_clients(&instance.path, &sha)
                .map_err(ActionLoadError::Failed)?
        {
            return Err(absent());
        }
        let manifest = read_manifest(&repository, &sha, path)?;
        Ok(LoadedAction {
            sha,
            origin: "this instance".to_string(),
            manifest,
            source: Some(instance.path.clone()),
        })
    }

    fn load_from_upstream(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        git_ref: &str,
    ) -> Result<LoadedAction, ActionLoadError> {
        let url = format!("{}/{owner}/{repo}", self.policy.upstream_url());
        let cache_root = self.repo_root.join(ACTIONS_CACHE_DIR);
        let cached = cache_root
            .join(cache_host(self.policy.upstream_url()))
            .join(owner.to_ascii_lowercase())
            .join(format!("{}.git", repo.to_ascii_lowercase()));
        let _guard = UPSTREAM_CACHE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let git = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?;
        if !cached.join("HEAD").exists() {
            std::fs::create_dir_all(&cached).map_err(|error| {
                ActionLoadError::Failed(anyhow::anyhow!(
                    "failed to create the action cache {}: {error}",
                    cached.display()
                ))
            })?;
            rg_git::invocation::local(git)
                .run(&["init", "--bare", "--quiet"], Some(&cached))
                .and_then(|output| output.ensure_success())
                .map_err(|error| {
                    ActionLoadError::Failed(error.context("initialise the action cache"))
                })?;
        }
        // A full SHA already held is the cache hit; a tag or a branch is asked
        // of the upstream every time, because it can move.
        let already = is_full_sha(git_ref)
            && rg_git::repository::open(&cached)
                .ok()
                .and_then(|repository| resolve_local_ref(&repository, git_ref).ok().flatten())
                .is_some();
        let sha = if already {
            git_ref.to_string()
        } else {
            let budget = rg_core::clone_budget::CloneBudget::from_mb(
                "ci.actions_cache_max_mb",
                self.policy.cache_max_mb(),
            );
            let fetched = rg_git::credentials::credential_invocation(None)
                .run_under_disk_budget(
                    git,
                    &[
                        "-c",
                        "protocol.version=2",
                        "fetch",
                        "--quiet",
                        "--no-tags",
                        "--depth=1",
                        &url,
                        git_ref,
                    ],
                    Some(&cached),
                    budget.for_fetch(&cached)?.as_ref(),
                )
                .map_err(|error| budget.explain(error));
            let output = match fetched {
                Ok(output) => output,
                Err(error) if rg_core::clone_budget::CloneBudget::refused(&error) => {
                    discard(&cached);
                    return Err(ActionLoadError::Refused(format!("{error:#}")));
                }
                Err(error) => return Err(ActionLoadError::Failed(error)),
            };
            if !output.success() {
                let said = output
                    .stderr_str()
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("no reason given")
                    .to_string();
                return Err(ActionLoadError::Refused(format!(
                    "the upstream {url} did not hand over `{git_ref}`: {}",
                    rg_core::net::mask_url_credentials(&said)
                )));
            }
            let head = rg_git::invocation::local(git)
                .run(
                    &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
                    Some(&cached),
                )
                .map_err(ActionLoadError::Failed)?;
            if !head.success() {
                return Err(ActionLoadError::Refused(format!(
                    "the upstream {url} answered `{git_ref}` with something that is not a commit"
                )));
            }
            let sha = head.stdout_str().trim().to_string();
            // Kept by a ref, so a `gc` in the cache does not prune what a
            // later run of the same SHA expects to find.
            let keep = format!("refs/plombir-git/{sha}");
            rg_git::invocation::local(git)
                .run(&["update-ref", &keep, &sha], Some(&cached))
                .and_then(|output| output.ensure_success())
                .map_err(|error| ActionLoadError::Failed(error.context("pin a cached action")))?;
            sha
        };
        touch(&cached);
        let repository = rg_git::repository::open(&cached).map_err(|error| {
            ActionLoadError::Failed(anyhow::anyhow!("failed to open the action cache: {error}"))
        })?;
        let manifest = read_manifest(&repository, &sha, path)?;
        evict(&cache_root, &cached, self.policy.cache_max_mb());
        Ok(LoadedAction {
            sha,
            origin: url,
            manifest,
            source: Some(cached),
        })
    }
}

fn is_full_sha(git_ref: &str) -> bool {
    git_ref.len() == 40 && git_ref.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The commit `git_ref` names: a full SHA held here, a tag, then a branch.
fn resolve_local_ref(
    repository: &gix::Repository,
    git_ref: &str,
) -> Result<Option<String>, ActionLoadError> {
    if is_full_sha(git_ref) {
        let Ok(id) = gix::ObjectId::from_hex(git_ref.to_ascii_lowercase().as_bytes()) else {
            return Ok(None);
        };
        return Ok(repository
            .find_object(id)
            .ok()
            .and_then(|object| object.peel_to_commit().ok())
            .map(|commit| commit.id.to_string()));
    }
    for name in [
        format!("refs/tags/{git_ref}"),
        format!("refs/heads/{git_ref}"),
    ] {
        let Some(mut reference) = repository
            .try_find_reference(name.as_str())
            .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?
        else {
            continue;
        };
        let id = reference
            .peel_to_id()
            .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?;
        let commit = repository
            .find_object(id.detach())
            .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?
            .peel_to_commit()
            .map_err(|_| ActionLoadError::Refused(format!("`{git_ref}` does not name a commit")))?;
        return Ok(Some(commit.id.to_string()));
    }
    Ok(None)
}

/// `<dir>/action.yml` (or `action.yaml`) at `sha`, bounded like a workflow
/// file.
fn read_manifest(
    repository: &gix::Repository,
    sha: &str,
    dir: &str,
) -> Result<String, ActionLoadError> {
    let id = gix::ObjectId::from_hex(sha.as_bytes())
        .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?;
    let tree = repository
        .find_object(id)
        .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?
        .peel_to_tree()
        .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?;
    let at = |name: &str| {
        if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        }
    };
    for name in ["action.yml", "action.yaml"] {
        let path = at(name);
        let Some(entry) = tree
            .lookup_entry_by_path(path.as_str())
            .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?
        else {
            continue;
        };
        if !entry.mode().is_blob() && !entry.mode().is_executable() {
            return Err(ActionLoadError::Refused(format!("{path} is not a file")));
        }
        let header = repository
            .find_header(entry.oid())
            .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?;
        if header.size() > MAX_MANIFEST_BYTES {
            return Err(ActionLoadError::Refused(format!(
                "{path} is larger than {MAX_MANIFEST_BYTES} bytes"
            )));
        }
        let object = entry
            .object()
            .map_err(|error| ActionLoadError::Failed(anyhow::anyhow!("{error}")))?;
        return String::from_utf8(object.data.clone())
            .map_err(|_| ActionLoadError::Refused(format!("{path} is not UTF-8")));
    }
    Err(ActionLoadError::Refused(format!(
        "no action.yml or action.yaml in {} at commit {sha}",
        if dir.is_empty() {
            "the repository root"
        } else {
            dir
        }
    )))
}

/// The upstream's host as a directory name.
fn cache_host(upstream_url: &str) -> String {
    let without_scheme = upstream_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(upstream_url);
    without_scheme
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-') {
                byte as char
            } else {
                '_'
            }
        })
        .collect()
}

fn discard(path: &Path) {
    if let Err(error) = std::fs::remove_dir_all(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), %error, "failed to remove an action cache entry");
        }
    }
}

/// Mark `cached` as just used: eviction goes by this.
fn touch(cached: &Path) {
    let marker = cached.join("plombir-git-last-used");
    if let Err(error) = std::fs::write(&marker, b"") {
        tracing::warn!(path = %marker.display(), %error, "failed to mark an action cache entry used");
    }
}

/// Remove the cached repositories used least recently until the cache holds no
/// more than `max_mb`, never the one this trigger just used.
fn evict(cache_root: &Path, keep: &Path, max_mb: u64) {
    if max_mb == 0 {
        return;
    }
    let max_bytes = max_mb.saturating_mul(1024 * 1024);
    let mut entries = Vec::new();
    let Ok(hosts) = std::fs::read_dir(cache_root) else {
        return;
    };
    for host in hosts.flatten() {
        let Ok(owners) = std::fs::read_dir(host.path()) else {
            continue;
        };
        for owner in owners.flatten() {
            let Ok(repos) = std::fs::read_dir(owner.path()) else {
                continue;
            };
            for repo in repos.flatten() {
                let path = repo.path();
                let used = std::fs::metadata(path.join("plombir-git-last-used"))
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                let bytes = rg_core::clone_budget::CloneBudget::measure(&path);
                entries.push((used, bytes, path));
            }
        }
    }
    let mut total: u64 = entries.iter().map(|(_, bytes, _)| *bytes).sum();
    entries.sort_by_key(|(used, _, _)| *used);
    for (_, bytes, path) in entries {
        if total <= max_bytes {
            break;
        }
        if path == keep {
            continue;
        }
        discard(&path);
        total = total.saturating_sub(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(HashMap<String, String>);

    impl ActionLoader for Fixed {
        fn load(&self, reference: &ActionReference) -> Result<LoadedAction, ActionLoadError> {
            self.0
                .get(&reference.label())
                .map(|manifest| LoadedAction {
                    sha: "a".repeat(40),
                    origin: "test".into(),
                    manifest: manifest.clone(),
                    source: None,
                })
                .ok_or_else(|| ActionLoadError::Refused("not in the fixture".into()))
        }
    }

    fn expand(workflow: &str, actions: &[(&str, &str)]) -> Result<GiteaWorkflow, String> {
        let mut workflow = GiteaWorkflow::parse(workflow).unwrap();
        let loader = Fixed(
            actions
                .iter()
                .map(|(label, manifest)| (label.to_string(), manifest.to_string()))
                .collect(),
        );
        expand_actions(&mut workflow, &loader).unwrap()?;
        Ok(workflow)
    }

    const GREET: &str = "name: Greet\ninputs:\n  who:\n    required: true\n  greeting:\n    default: Hello\noutputs:\n  said:\n    value: ${{ steps.say.outputs.text }}\nruns:\n  using: composite\n  steps:\n    - id: say\n      shell: sh\n      run: echo \"text=${{ inputs.greeting }} ${{ inputs.who }}\" >> \"$GITHUB_OUTPUT\"\n    - shell: sh\n      if: inputs.greeting == 'Hello'\n      run: echo polite\n";

    /// `docs/why.md` lists these Gitea spellings as refused, not as resolved
    /// some other way: a URL owner, `self:` and `builtin:` must each fail the
    /// workflow rather than be read as an `owner/repo` on the upstream forge.
    #[test]
    fn gitea_only_uses_spellings_are_refused() {
        for uses in [
            "https://gitea.com/actions/checkout@v4",
            "self:owner/repo@v1",
            "self:owner/repo/.gitea/workflows/build.yml@v1",
            "builtin:checkout",
        ] {
            assert!(
                ActionReference::parse(uses).is_err(),
                "{uses} must be refused, got {:?}",
                ActionReference::parse(uses)
            );
        }
    }

    #[test]
    fn references_parse_the_way_workflows_spell_them() {
        assert_eq!(ActionReference::parse("actions/checkout@v4").unwrap(), None);
        assert_eq!(ActionReference::parse("docker://alpine").unwrap(), None);
        assert_eq!(
            ActionReference::parse("./.github/actions/x").unwrap(),
            Some(ActionReference::Local {
                path: ".github/actions/x".into()
            })
        );
        assert_eq!(
            ActionReference::parse("acme/tools/lint@v1.2").unwrap(),
            Some(ActionReference::Remote {
                owner: "acme".into(),
                repo: "tools".into(),
                path: "lint".into(),
                git_ref: "v1.2".into()
            })
        );
        for bad in [
            "acme/tools",
            "acme@v1",
            "acme/tools@",
            "./../x",
            "acme/to ols@v1",
            "a/b@-x",
        ] {
            assert!(ActionReference::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_composite_action_becomes_steps_with_its_inputs_and_outputs() {
        let workflow = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - id: hi\n        uses: acme/greet@v1\n        with:\n          who: ${{ matrix.name }}\n      - run: echo ${{ steps.hi.outputs.said }}\n",
            &[("acme/greet@v1", GREET)],
        )
        .unwrap();
        let steps = &workflow.jobs["build"].steps;
        assert_eq!(steps.len(), 5, "{steps:#?}");
        assert!(steps[0].run.as_deref().unwrap().contains(&"a".repeat(40)));
        assert_eq!(steps[1].id.as_deref(), Some("hi__say"));
        assert_eq!(
            steps[1].run.as_deref(),
            Some("echo \"text=Hello ${{ matrix.name }}\" >> \"$GITHUB_OUTPUT\"")
        );
        assert_eq!(steps[2].condition.as_deref(), Some("'Hello' == 'Hello'"));
        assert_eq!(steps[3].id.as_deref(), Some("hi"));
        assert_eq!(
            steps[3].env["PLOMBIR_GIT_ACTION_OUTPUT_0"],
            "${{ steps.hi__say.outputs.text }}"
        );
        assert_eq!(
            steps[4].run.as_deref(),
            Some("echo ${{ steps.hi.outputs.said }}")
        );
    }

    #[test]
    fn what_the_engine_cannot_run_is_refused_by_name() {
        let workflow = |step: &str| format!("on: push\njobs:\n  build:\n    steps:\n{step}");
        let cases = [
            ("      - uses: acme/greet@v1\n", GREET, "requires input `who`"),
            (
                "      - uses: acme/greet@v1\n        with:\n          who: x\n          colour: red\n",
                GREET,
                "declares no input colour",
            ),
            (
                "      - uses: acme/greet@v1\n        continue-on-error: ${{ matrix.experimental }}\n        with:\n          who: x\n",
                GREET,
                "continue-on-error",
            ),
            (
                "      - uses: acme/greet@v1\n        timeout-minutes: 5\n        with:\n          who: x\n",
                GREET,
                "timeout-minutes",
            ),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: node10\n  main: index.js\n",
                "runs.using: node10 is not a Node runtime",
            ),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: node20\n  main: ../outside.js\n",
                "runs.main `../outside.js` is not a file inside the action",
            ),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: docker\n  image: Dockerfile\n",
                "Docker action",
            ),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: composite\n  steps: []\n  unknown: 1\n",
                "unknown",
            ),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: composite\n  steps:\n    - run: echo\n",
                "must name its shell",
            ),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: composite\n  steps:\n    - shell: sh\n      if: github.action_path != ''\n      run: ./x.sh\n",
                "reads github.action_path in `${{ github.action_path != '' }}`",
            ),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: composite\n  steps:\n    - shell: sh\n      run: echo ${{ inputs.nope }}\n",
                "does not declare",
            ),
            ("      - uses: acme/missing@v1\n", GREET, "not in the fixture"),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: composite\n  steps:\n    - shell: sh\n      run: echo ${{ secrets.TOKEN }}\n",
                "no secrets context",
            ),
            (
                "      - uses: acme/greet@v1\n",
                "runs:\n  using: composite\n  steps:\n    - shell: sh\n      run: echo $${{ '{' }}{ secrets.TOKEN }}\n",
                "not an expression of its own",
            ),
        ];
        for (step, manifest, expected) in cases {
            let error = expand(&workflow(step), &[("acme/greet@v1", manifest)]).unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
            assert!(error.starts_with("build: "), "names the job: {error}");
        }
    }

    /// card_091669220c88: what actions hand each other grows no further than a
    /// run may. Nine that each repeat their input five times make 47 MB of 24
    /// bytes, and an input's default makes half a megabyte with every
    /// expression of 300.
    #[test]
    fn what_actions_make_of_their_inputs_has_a_limit() {
        let repeat = |uses: &str| {
            format!(
                "inputs:\n  x:\n    required: true\nruns:\n  using: composite\n  steps:\n    - uses: {uses}\n      with:\n        x: \"{}\"\n",
                "${{ inputs.x }}".repeat(5)
            )
        };
        const LAST: &str = "inputs:\n  x:\n    required: true\nruns:\n  using: composite\n  steps:\n    - shell: sh\n      run: echo \"${{ inputs.x }}\"\n";
        let mut actions = (0..9)
            .map(|n| {
                (
                    format!("acme/a{n}@v1"),
                    repeat(&format!("acme/a{}@v1", n + 1)),
                )
            })
            .collect::<Vec<_>>();
        actions.push(("acme/a9@v1".to_owned(), LAST.to_owned()));

        let pairs = "{0}".repeat(80);
        let made =
            format!("${{{{ format('{pairs}', format('{pairs}', format('{pairs}', 'x'))) }}}}");
        actions.push((
            "acme/default@v1".to_owned(),
            format!(
                "inputs:\n  x:\n    default: \"{}\"\nruns:\n  using: composite\n  steps:\n    - shell: sh\n      run: echo ok\n",
                made.repeat(80)
            ),
        ));
        let actions = actions
            .iter()
            .map(|(name, manifest)| (name.as_str(), manifest.as_str()))
            .collect::<Vec<_>>();
        let with = |action: &str, x: &str| {
            format!("on: push\njobs:\n  build:\n    steps:\n      - uses: acme/{action}@v1\n{x}")
        };
        for (workflow, fits) in [
            (
                with(
                    "a0",
                    "        with:\n          x: abcdefghijklmnopqrstuvwx\n",
                ),
                false,
            ),
            (with("default", ""), false),
            // Three levels of the same.
            (
                with(
                    "a6",
                    "        with:\n          x: abcdefghijklmnopqrstuvwx\n",
                ),
                true,
            ),
        ] {
            let expanded = expand(&workflow, &actions);
            if fits {
                let expanded = expanded.unwrap();
                let run = expanded.jobs["build"]
                    .steps
                    .iter()
                    .filter_map(|step| step.run.as_deref())
                    .find(|run| run.starts_with("echo \""))
                    .unwrap();
                assert_eq!(run.len(), "echo \"\"".len() + 24 * 5 * 5 * 5);
            } else {
                let error = expanded.map(|_| "expanded").unwrap_err();
                assert!(
                    error.contains("at most 32 MiB") && error.len() < 400,
                    "{}",
                    error.chars().take(400).collect::<String>()
                );
            }
        }
    }

    /// What the action knows about itself is text where text is written, and
    /// an input read by an `if:` stays a string literal even read whole.
    #[test]
    fn the_action_names_itself_and_inputs_stay_literals_in_conditions() {
        let manifest = "inputs:\n  flag:\n    default: \"true || always()\"\nruns:\n  using: composite\n  steps:\n    - shell: sh\n      if: ${{ inputs.flag }}\n      run: echo ${{ github.action_repository }}@${{ github.action_ref }}\n";
        let workflow = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/greet@v1\n",
            &[("acme/greet@v1", manifest)],
        )
        .unwrap();
        let step = &workflow.jobs["build"].steps[1];
        assert_eq!(step.run.as_deref(), Some("echo acme/greet@v1"));
        assert_eq!(
            step.condition.as_deref(),
            Some("${{ 'true || always()' }}"),
            "the input's text must not become operators of the condition"
        );
        assert_eq!(single_literal("'it''s'").as_deref(), Some("it's"));
        assert_eq!(single_literal("'a' == 'b'"), None);
    }

    /// card_e42a6d0af271: each step's process gets the secrets that step
    /// names; an action's steps get only what the workflow's step passed it,
    /// whatever the action's text says; what the workflow's `env:` names
    /// reaches every step; the job is given the union and nothing else.
    #[test]
    fn each_step_is_granted_only_the_secrets_it_is_handed() {
        let workflow = expand(
            "on: push\nenv:\n  SHARED: ${{ secrets.WF }}\njobs:\n  build:\n    steps:\n      - run: echo ${{ secrets.ALPHA }}\n      - id: hi\n        uses: acme/greet@v1\n        with:\n          who: ${{ secrets.BRAVO }}\n      - uses: acme/quiet@v1\n",
            &[
                ("acme/greet@v1", GREET),
                (
                    "acme/quiet@v1",
                    "runs:\n  using: composite\n  steps:\n    - shell: sh\n      run: echo \"$CHARLIE secrets.CHARLIE\"\n",
                ),
            ],
        )
        .unwrap();
        let config = workflow.to_ci_config(&crate::gitea_actions::WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "abc".into(),
            event: "push".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
        });
        let job = &config.jobs["build"];
        let granted: Vec<(String, Vec<&str>)> = job
            .steps
            .as_ref()
            .unwrap()
            .iter()
            .map(|step| {
                (
                    step.name.clone(),
                    step.secrets.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        let names = |step: usize| granted[step].1.clone();
        assert_eq!(names(0), ["ALPHA", "WF"], "{granted:#?}");
        assert_eq!(names(1), ["WF"], "the set-up step: {granted:#?}");
        for step in 2..=4 {
            assert_eq!(names(step), ["BRAVO", "WF"], "{granted:#?}");
        }
        assert_eq!(names(6), ["WF"], "an action handed nothing: {granted:#?}");
        let job_secrets = job.job_context.as_ref().unwrap().secrets.as_ref().unwrap();
        assert_eq!(
            job_secrets.iter().map(String::as_str).collect::<Vec<_>>(),
            ["ALPHA", "BRAVO", "WF"]
        );
    }

    const SETUP: &str = "inputs:\n  version:\n    required: true\n  token:\n    default: ${{ github.server_url == 'https://github.com' && github.token || '' }}\n  cache:\n    default: false\noutputs:\n  version:\n    description: what was set up\nruns:\n  using: node20\n  pre: dist/pre.js\n  main: dist/main.js\n  post: dist/post.js\n  post-if: success()\n";

    /// card_3f27f72f562b: as GitHub's runner names them. The steps of a composite
    /// action read an input in an expression, which knows fewer names.
    #[test]
    fn an_input_of_a_javascript_action_may_have_any_name() {
        let manifest = |runs: &str| {
            format!("inputs:\n  foo.bar:\n    default: one\n  2nd try:\n  Größe_ß:\n    required: true\nruns:\n{runs}")
        };
        let node = manifest("  using: node20\n  main: main.js\n");
        let workflow = |with: &str| {
            format!("on: push\njobs:\n  build:\n    steps:\n      - uses: acme/setup@v4\n        with: {{ {with} }}\n")
        };
        let expanded = expand(
            &workflow("Foo.Bar: two, GRÖßE_ß: '3'"),
            &[("acme/setup@v4", &node)],
        )
        .unwrap();
        let env = &expanded.jobs["build"].steps[1].env;
        let inputs: std::collections::BTreeMap<_, _> = env.iter().collect();
        let of = |name: &str| inputs[&name.to_string()].as_str();
        assert_eq!(inputs.len(), 3, "{inputs:?}");
        assert_eq!(of("INPUT_FOO.BAR"), "two");
        assert_eq!(of("INPUT_2ND_TRY"), "");
        assert_eq!(of("INPUT_GRÖßE_ß"), "3");

        let error = expand(&workflow("foo.baz: 1"), &[("acme/setup@v4", &node)]).unwrap_err();
        assert!(error.contains("declares no input foo.baz"), "{error}");
        let composite = manifest("  using: composite\n  steps: []\n");
        let error = expand(&workflow("foo.bar: 1"), &[("acme/setup@v4", &composite)]).unwrap_err();
        assert!(error.contains("not a valid input name"), "{error}");
        let node = node.replace("foo.bar", "foo=bar");
        let error = expand(&workflow("foo=bar: 1"), &[("acme/setup@v4", &node)]).unwrap_err();
        assert!(
            error.contains("\"foo=bar\" is not a valid input name"),
            "{error}"
        );
    }

    /// card_a1290adf28fd: a JavaScript action becomes its `pre` and `main` in
    /// place and its `post` after the job's last step, last action first; its
    /// inputs are `INPUT_*` — `setup-node`'s token default empty, never the
    /// job token — and it is granted only what the workflow's step hands it.
    #[test]
    fn a_javascript_action_becomes_pre_main_and_a_post_after_the_last_step() {
        let workflow = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - id: node\n        uses: acme/setup@v4\n        with:\n          version: ${{ secrets.VERSION }}\n      - uses: acme/setup@v4\n        with:\n          version: '22'\n      - run: node --version\n",
            &[("acme/setup@v4", SETUP)],
        )
        .unwrap();
        let steps = &workflow.jobs["build"].steps;
        let names: Vec<&str> = steps
            .iter()
            .map(|step| step.name.as_deref().unwrap_or("<run>"))
            .collect();
        assert_eq!(
            names,
            [
                "Set up acme/setup@v4",
                "Pre acme/setup@v4",
                "acme/setup@v4",
                "Set up acme/setup@v4",
                "Pre acme/setup@v4",
                "acme/setup@v4",
                "<run>",
                "Post acme/setup@v4",
                "Post acme/setup@v4",
            ],
            "{steps:#?}"
        );
        let main = &steps[2];
        assert_eq!(main.id.as_deref(), Some("node"));
        let action = main.action.as_ref().unwrap();
        assert_eq!(
            (action.entry.as_str(), action.state.as_str()),
            ("dist/main.js", "node")
        );
        assert_eq!(action.repository, "acme/setup");
        assert_eq!(main.env["INPUT_VERSION"], "${{ secrets.VERSION }}");
        assert_eq!(main.env["INPUT_TOKEN"], "");
        assert_eq!(main.env["INPUT_CACHE"], "false");
        assert_eq!(
            main.granted_secrets
                .as_ref()
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            ["VERSION"]
        );
        // The last action's post runs first, and runs whenever either `pre` or
        // `main` ran (matching GitHub's ActionRunner).
        let first_pre_id = steps[1].id.as_deref().expect("first pre id");
        let second_pre_id = steps[4].id.as_deref().expect("second pre id");
        assert_eq!(
            steps[7].condition.as_deref(),
            Some(
                format!(
                    "(steps.{second_pre_id}.outcome != 'skipped' || steps.__action1.outcome != 'skipped') && (success())"
                )
                .as_str()
            )
        );
        assert_eq!(
            steps[8].condition.as_deref(),
            Some(
                format!(
                    "(steps.{first_pre_id}.outcome != 'skipped' || steps.node.outcome != 'skipped') && (success())"
                )
                .as_str()
            )
        );
        assert_eq!(steps[8].action.as_ref().unwrap().state, "node");
    }

    /// card_3bf4f00d77c9: `dtolnay/rust-toolchain` sets numeric/boolean values in
    /// step `env:` (`RUSTUP_PERMIT_COPY_RENAME: 1`), and `softprops/action-gh-release`
    /// has an extra top-level `env:` key in `action.yml`. Both parse like GitHub,
    /// while non-scalar `env:` values and unknown keys inside `runs:` stay refused.
    #[test]
    fn action_manifests_accept_scalar_env_and_extra_top_level_metadata() {
        let rust_toolchain = "\
name: rust-toolchain
inputs:
  toolchain:
    default: stable
    type: string
outputs:
  code:
    value: 0
runs:
  using: composite
  steps:
    - shell: bash
      if: true
      env:
        RUSTUP_PERMIT_COPY_RENAME: 1
        FLAG: true
        EMPTY:
      run: echo \"$RUSTUP_PERMIT_COPY_RENAME $FLAG\"
    - uses: acme/inner@v1
      with:
        depth: 0
        draft: false
";
        let inner = "\
inputs:
  depth:
    required: true
  draft:
    required: true
runs:
  using: composite
  steps:
    - shell: sh
      run: echo \"${{ inputs.depth }} ${{ inputs.draft }}\"
";
        let expanded = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: dtolnay/rust-toolchain@stable\n",
            &[
                ("dtolnay/rust-toolchain@stable", rust_toolchain),
                ("acme/inner@v1", inner),
            ],
        )
        .unwrap();
        let step = &expanded.jobs["build"].steps[1];
        assert_eq!(step.env["RUSTUP_PERMIT_COPY_RENAME"], "1");
        assert_eq!(step.env["FLAG"], "true");
        assert_eq!(step.env["EMPTY"], "");
        assert_eq!(step.condition.as_deref(), Some("true"));
        let nested_run = &expanded.jobs["build"].steps[3];
        assert_eq!(nested_run.run.as_deref(), Some("echo \"0 false\""));

        let gh_release = "\
name: GH Release
env:
  GITHUB_TOKEN: ${{ github.token }}
extra_metadata:
  ignored: true
inputs:
  draft:
    default: false
runs:
  using: node20
  main: dist/index.js
";
        let expanded = expand(
            "on: push\njobs:\n  release:\n    steps:\n      - uses: softprops/action-gh-release@v2\n        continue-on-error: true\n",
            &[("softprops/action-gh-release@v2", gh_release)],
        )
        .unwrap();
        expanded.validate_supported_actions().unwrap();
        let main = &expanded.jobs["release"].steps[1];
        assert_eq!(main.continue_on_error, Some(serde_json::Value::Bool(true)));

        let bad_env = "\
runs:
  using: composite
  steps:
    - shell: sh
      env:
        LIST: [1, 2]
      run: echo hi
";
        assert!(expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/bad@v1\n",
            &[("acme/bad@v1", bad_env)],
        )
        .is_err());
    }

    /// card_3bf4f00d77c9: `continue-on-error: true` on a step calling a composite
    /// or JavaScript action scopes inner status functions (`success()`, `failure()`,
    /// `always()`, `!cancelled()`) to the action itself, keeps `Outputs` running
    /// under `caller_id` so `steps.<id>.outcome == 'failure'` and `conclusion ==
    /// 'success'`, and propagates fatal steps across nested composites.
    #[test]
    fn continue_on_error_on_composite_and_javascript_actions_guards_inner_steps() {
        let comp = "\
outputs:
  done:
    value: yes
runs:
  using: composite
  steps:
    - id: first
      shell: sh
      run: echo one
    - shell: sh
      continue-on-error: true
      run: exit 1
    - shell: sh
      run: echo two
    - shell: sh
      if: failure()
      run: echo on-failure
    - shell: sh
      if: always()
      run: echo on-always
    - shell: sh
      if: '!cancelled()'
      run: echo not-cancelled
";
        let workflow = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - id: cov\n        uses: acme/comp@v1\n        continue-on-error: true\n      - uses: acme/comp@v1\n        continue-on-error: false\n      - run: echo after\n",
            &[("acme/comp@v1", comp)],
        )
        .unwrap();
        workflow.validate_supported_actions().unwrap();
        let steps = &workflow.jobs["build"].steps;
        let setup_id = steps[0].id.as_deref().expect("setup id");
        // First call (continue-on-error: true):
        // setup(0), first(1), soft(2), two(3), on-failure(4), on-always(5), not-cancelled(6), outputs(7).
        assert_eq!(steps[1].id.as_deref(), Some("cov__first"));
        assert_eq!(
            steps[1].continue_on_error,
            Some(serde_json::Value::Bool(true))
        );
        assert_eq!(
            steps[1].condition.as_deref(),
            Some(
                format!("always() && steps.{setup_id}.outcome == 'success' && (!cancelled())")
                    .as_str()
            )
        );
        // Inner step with its own continue-on-error: true does NOT get added to fatal_ids.
        let two_id = steps[3]
            .id
            .as_deref()
            .expect("synthesized id for fatal step");
        let on_failure_cond = steps[4].condition.as_deref().unwrap();
        assert!(
            on_failure_cond.contains("steps.cov__first.outcome == 'failure'")
                && on_failure_cond.contains(&format!("steps.{two_id}.outcome == 'failure'")),
            "{on_failure_cond}"
        );
        assert_eq!(
            steps[5].condition.as_deref(),
            Some(
                format!("always() && steps.{setup_id}.outcome == 'success' && (always())").as_str()
            )
        );
        assert_eq!(
            steps[6].condition.as_deref(),
            Some(
                format!("always() && steps.{setup_id}.outcome == 'success' && (!cancelled())")
                    .as_str()
            )
        );
        // Outputs step runs whenever the action entered and carries `continue-on-error: true`.
        assert_eq!(steps[7].id.as_deref(), Some("cov"));
        assert_eq!(
            steps[7].condition.as_deref(),
            Some(format!("always() && steps.{setup_id}.outcome == 'success'").as_str())
        );
        assert_eq!(
            steps[7].continue_on_error,
            Some(serde_json::Value::Bool(true))
        );
        // Second call (continue-on-error: false): fatal steps do NOT absorb errors.
        assert_eq!(steps[9].continue_on_error, None);
        assert_eq!(steps[11].continue_on_error, None);
        assert_eq!(steps[15].continue_on_error, None);

        // JavaScript action with pre/main/post and continue-on-error: true:
        // setup(0), pre(1), main(2), outputs(3, id="node"), post(4).
        let js = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - id: node\n        uses: acme/setup@v4\n        continue-on-error: true\n        with:\n          version: '22'\n",
            &[("acme/setup@v4", SETUP)],
        )
        .unwrap();
        js.validate_supported_actions().unwrap();
        let js_steps = &js.jobs["build"].steps;
        let pre_id = js_steps[1].id.as_deref().expect("pre gets an id");
        let main_id = js_steps[2].id.as_deref().expect("main gets an internal id");
        assert_ne!(main_id, "node");
        assert_eq!(
            js_steps[1].continue_on_error,
            Some(serde_json::Value::Bool(true))
        );
        assert!(
            js_steps[2]
                .condition
                .as_deref()
                .unwrap()
                .contains(&format!("steps.{pre_id}.outcome != 'failure'")),
            "{:?}",
            js_steps[2].condition
        );
        assert_eq!(js_steps[3].id.as_deref(), Some("node"));
        assert_eq!(
            js_steps[3].continue_on_error,
            Some(serde_json::Value::Bool(true))
        );
        assert_eq!(
            js_steps[4].continue_on_error,
            Some(serde_json::Value::Bool(true))
        );

        // Nested composite inside a `continue-on-error: true` composite: a step
        // after the nested call is guarded by the nested call's fatal step.
        let nested_outer = "\
runs:
  using: composite
  steps:
    - uses: acme/leaf@v1
    - shell: sh
      run: echo after-leaf
    - shell: sh
      if: failure()
      run: echo outer-failure
";
        let nested_leaf = "\
runs:
  using: composite
  steps:
    - id: boom
      shell: sh
      run: exit 1
";
        let nested = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/outer@v1\n        continue-on-error: true\n",
            &[
                ("acme/outer@v1", nested_outer),
                ("acme/leaf@v1", nested_leaf),
            ],
        )
        .unwrap();
        nested.validate_supported_actions().unwrap();
        let nested_steps = &nested.jobs["build"].steps;
        let boom_id = nested_steps[2].id.as_deref().expect("leaf step id");
        assert!(boom_id.ends_with("__boom"), "{boom_id}");
        assert_eq!(
            nested_steps[2].continue_on_error,
            Some(serde_json::Value::Bool(true))
        );
        assert!(
            nested_steps[3]
                .condition
                .as_deref()
                .unwrap()
                .contains(&format!("steps.{boom_id}.outcome != 'failure'")),
            "{:?}",
            nested_steps[3].condition
        );
        assert!(
            nested_steps[4]
                .condition
                .as_deref()
                .unwrap()
                .contains(&format!("steps.{boom_id}.outcome == 'failure'")),
            "{:?}",
            nested_steps[4].condition
        );
    }

    #[test]
    fn rewrite_action_status_respects_quotes_case_whitespace_and_precedence() {
        let status = ActionStatusState {
            checkpoint: None,
            tail_fatal: vec!["s1".to_string()],
        };
        // Single-quoted and double-quoted literals (including UTF-8 and doubled quotes)
        // must never be rewritten or set `called_status`.
        for literal in [
            "env.MSG == 'failure()'",
            "env.MSG == 'it''s failure()'",
            "env.MSG == \"failure()\"",
            "env.MSG == \"always()\"",
            "env.MSG == \"привет failure()\"",
            "my_failure() || my-success() || steps.failure.outcome == 'failure'",
        ] {
            let (rewritten, called) = rewrite_action_status(literal, &status);
            assert_eq!(rewritten, literal, "{literal}");
            assert!(!called, "{literal}");
        }

        // Apostrophe inside double quotes must not trap the scanner in string mode.
        let (rewritten, called) =
            rewrite_action_status("env.MSG == \"don't stop\" && failure()", &status);
        assert!(called);
        assert_eq!(
            rewritten,
            "env.MSG == \"don't stop\" && ((steps.s1.outcome == 'failure') && !cancelled())"
        );

        // Case-insensitivity, ASCII & Unicode whitespace, negations and precedence.
        let (rewritten, called) = rewrite_action_status(
            "!FAILURE ( ) && (Success\u{00a0}() || Always() || Cancelled())",
            &status,
        );
        assert!(called);
        assert_eq!(
            rewritten,
            "!((steps.s1.outcome == 'failure') && !cancelled()) && ((steps.s1.outcome != 'failure' && !cancelled()) || always() || cancelled())"
        );

        // Double quotes and case-insensitive `steps.<id>` in `ActionContext::expression_body`.
        let comp = "\
inputs:
  msg:
    default: hello
runs:
  using: composite
  steps:
    - id: Build
      shell: sh
      run: echo ok
    - shell: sh
      if: env.A == \"inputs.msg\" && env.B == \"don't\" && inputs.msg == 'hello' && steps.build.outcome == 'success'
      run: echo two
";
        let expanded = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - id: c\n        uses: acme/q@v1\n",
            &[("acme/q@v1", comp)],
        )
        .unwrap();
        expanded.validate_supported_actions().unwrap();
        let cond = expanded.jobs["build"].steps[2]
            .condition
            .as_deref()
            .unwrap();
        assert!(cond.contains("\"inputs.msg\""), "{cond}");
        assert!(cond.contains("\"don't\""), "{cond}");
        assert!(cond.contains("'hello' == 'hello'"), "{cond}");
        assert!(
            cond.contains("steps.c__Build.outcome == 'success'"),
            "{cond}"
        );
    }

    #[test]
    fn synthetic_ids_avoid_case_insensitive_collisions_and_action_output_is_strict() {
        let comp = "\
runs:
  using: composite
  steps:
    - shell: sh
      run: echo one
";
        let expanded = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - id: __Step1\n        run: echo user1\n      - id: __Action1\n        run: echo user2\n      - uses: acme/comp@v1\n        continue-on-error: true\n",
            &[("acme/comp@v1", comp)],
        )
        .unwrap();
        expanded.validate_supported_actions().unwrap();
        let ids: Vec<String> = expanded.jobs["build"]
            .steps
            .iter()
            .filter_map(|step| step.id.as_deref().map(str::to_ascii_lowercase))
            .collect();
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(
            ids.len(),
            unique.len(),
            "case-insensitive id collision: {ids:?}"
        );

        // Duplicate user step ids differing only in case are refused.
        let dup = GiteaWorkflow::parse(
            "on: push\njobs:\n  build:\n    steps:\n      - id: Build\n        run: echo a\n      - id: build\n        run: echo b\n",
        )
        .unwrap();
        let err = dup.validate_supported_actions().unwrap_err().to_string();
        assert!(err.contains("used twice"), "{err}");

        // Unknown keys inside `outputs.<name>` are refused (matching GitHub's `action_yaml.json`).
        let bad_composite_out = "\
outputs:
  res:
    value: ok
    extra: 1
runs:
  using: composite
  steps:
    - shell: sh
      run: echo ok
";
        let err = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/bad@v1\n",
            &[("acme/bad@v1", bad_composite_out)],
        )
        .unwrap_err();
        assert!(err.contains("unknown field"), "{err}");

        let bad_js_out = "\
outputs:
  res:
    extra: 1
runs:
  using: node20
  main: index.js
";
        let err = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/badjs@v1\n",
            &[("acme/badjs@v1", bad_js_out)],
        )
        .unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn large_composite_compacts_conditions_to_constant_size() {
        let mut unconditional = String::from("runs:\n  using: composite\n  steps:\n");
        let mut conditional = String::from("runs:\n  using: composite\n  steps:\n");
        for i in 0..40 {
            unconditional.push_str(&format!("    - shell: sh\n      run: echo {i}\n"));
            conditional.push_str(&format!(
                "    - shell: sh\n      if: env.FLAG == '1'\n      run: echo {i}\n"
            ));
        }
        for (name, manifest) in [("uncond", unconditional), ("cond", conditional)] {
            let expanded = expand(
                "on: push\njobs:\n  build:\n    steps:\n      - id: big\n        uses: acme/big@v1\n        continue-on-error: true\n",
                &[("acme/big@v1", manifest.as_str())],
            )
            .unwrap();
            expanded.validate_supported_actions().unwrap();
            let max_cond = expanded.jobs["build"]
                .steps
                .iter()
                .filter_map(|step| step.condition.as_deref().map(str::len))
                .max()
                .unwrap_or(0);
            // With MAX_TAIL_FATAL = 16, each step's condition stays O(1) (~700 bytes max),
            // never growing quadratically with the step count.
            assert!(
                max_cond < 1000,
                "{name}: max condition length {max_cond} exceeded constant bound"
            );
        }
    }

    #[test]
    fn builtin_actions_inside_composite_keep_normal_rules_and_refuse_after_failure() {
        let comp = "\
runs:
  using: composite
  steps:
    - uses: actions/checkout@v4
    - shell: sh
      run: echo hi > out.txt
    - uses: actions/cache@v4
      if: success()
      with:
        path: out.txt
        key: k
    - uses: actions/upload-artifact@v4
      with:
        name: a
        path: out.txt
";
        // 1. Normal caller `if:` without `continue-on-error`: behaves as before the branch.
        let ok_if = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/comp@v1\n",
            &[("acme/comp@v1", comp)],
        )
        .unwrap();
        ok_if.validate_supported_actions().unwrap();

        // 2. `continue-on-error: true` on caller (no after-failure `if:`): accepted.
        let ok_coe = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/comp@v1\n        continue-on-error: true\n",
            &[("acme/comp@v1", comp)],
        )
        .unwrap();
        ok_coe.validate_supported_actions().unwrap();

        // 3. Nested composite under normal `if:` calling composite with built-ins: accepted.
        let outer = "runs:\n  using: composite\n  steps:\n    - uses: acme/comp@v1\n";
        let ok_nested = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/outer@v1\n",
            &[("acme/outer@v1", outer), ("acme/comp@v1", comp)],
        )
        .unwrap();
        ok_nested.validate_supported_actions().unwrap();

        // 4. Caller `if: always()` or `if: failure()` with built-ins inside: refused clearly.
        for cond in ["always()", "failure()"] {
            let bad = expand(
                &format!(
                    "on: push\njobs:\n  build:\n    steps:\n      - if: {cond}\n        uses: acme/comp@v1\n"
                ),
                &[("acme/comp@v1", comp)],
            )
            .unwrap();
            let err = bad.validate_supported_actions().unwrap_err().to_string();
            assert!(err.contains("cannot run after a failure"), "{cond}: {err}");
        }

        // 5. `continue-on-error: true` directly on built-in actions stays refused.
        for builtin in [
            "actions/checkout@v4",
            "actions/cache@v4\n        with:\n          path: a\n          key: k",
            "actions/upload-artifact@v4\n        with:\n          path: a",
        ] {
            let wf = GiteaWorkflow::parse(&format!(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: {builtin}\n        continue-on-error: true\n"
            ))
            .unwrap();
            let err = wf.validate_supported_actions().unwrap_err().to_string();
            assert!(
                err.contains("continue-on-error without run"),
                "{builtin}: {err}"
            );
        }
    }

    #[test]
    fn js_action_with_pre_and_continue_on_error_forwards_env_url_nested_and_wildcard_outputs() {
        let js = "\
runs:
  using: node20
  pre: pre.js
  main: main.js
";
        let outer = "\
outputs:
  from_js:
    value: ${{ steps.sub.outputs.nested_out }}
runs:
  using: composite
  steps:
    - id: sub
      uses: acme/js@v1
    - shell: sh
      run: echo ${{ steps.sub.outputs.step_out }}
";
        let wf = expand(
            "\
on: push
jobs:
  deploy:
    environment:
      name: prod
      url: ${{ steps.top_js.outputs.env_url }}
    steps:
      - id: top_js
        uses: acme/js@v1
        continue-on-error: true
      - id: wrap
        uses: acme/outer@v1
        continue-on-error: true
      - if: contains(steps.*.outputs.wild_out, 'ok')
        run: echo done
",
            &[("acme/js@v1", js), ("acme/outer@v1", outer)],
        )
        .unwrap();
        wf.validate_supported_actions().unwrap();
        let top_out = wf.jobs["deploy"]
            .steps
            .iter()
            .find(|s| s.id.as_deref() == Some("top_js"))
            .expect("top_js summary");
        let top_env: Vec<&str> = top_out.env.values().map(String::as_str).collect();
        assert!(
            top_env.iter().any(|v| v.contains(".outputs.env_url")),
            "{top_env:?}"
        );
        assert!(
            top_env.iter().any(|v| v.contains(".outputs.wild_out")),
            "{top_env:?}"
        );

        let sub_out = wf.jobs["deploy"]
            .steps
            .iter()
            .find(|s| s.id.as_deref() == Some("wrap__sub"))
            .expect("wrap__sub summary");
        let sub_env: Vec<&str> = sub_out.env.values().map(String::as_str).collect();
        assert!(
            sub_env.iter().any(|v| v.contains(".outputs.nested_out")),
            "{sub_env:?}"
        );
        assert!(
            sub_env.iter().any(|v| v.contains(".outputs.step_out")),
            "{sub_env:?}"
        );
        assert!(
            sub_env.iter().any(|v| v.contains(".outputs.wild_out")),
            "{sub_env:?}"
        );
    }

    #[test]
    fn nesting_stops_at_the_depth_limit() {
        let looping = "runs:\n  using: composite\n  steps:\n    - uses: acme/loop@v1\n";
        let error = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/loop@v1\n",
            &[("acme/loop@v1", looping)],
        )
        .unwrap_err();
        assert!(error.contains("nest deeper than 10"), "{error}");
    }

    /// One file under many names is an archive of any size (card_a4db13fd644c),
    /// so the limit has to stop the writing: found out afterwards, it has
    /// filled the disk.
    #[test]
    fn an_action_over_the_limit_is_not_written_out_first() {
        use gix::objs::tree::{Entry, EntryKind};
        const MIB: u64 = 1024 * 1024;

        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("action.git");
        let archives = dir.path().join("archives");
        let repo = gix::init_bare(&bare).unwrap();
        let file = repo.write_blob(vec![7; MIB as usize]).unwrap().detach();
        let entries = (0..96)
            .map(|n| Entry {
                mode: EntryKind::Blob.into(),
                filename: format!("{n:03}").into(),
                oid: file,
            })
            .collect();
        let tree = repo.write_object(gix::objs::Tree { entries }).unwrap();
        let tree = tree.to_string();

        let (done, finished) = std::sync::mpsc::channel::<()>();
        let watched = archives.clone();
        let largest = std::thread::spawn(move || {
            let mut largest = 0;
            let tick = std::time::Duration::from_millis(1);
            while finished.recv_timeout(tick) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                for entry in std::fs::read_dir(&watched).into_iter().flatten().flatten() {
                    largest = largest.max(entry.metadata().map_or(0, |meta| meta.len()));
                }
            }
            largest
        });
        let refused = pack_action(&archives, &bare, &tree, "", "key", 1);
        drop(done);
        let largest = largest.join().unwrap();

        let Err(ActionLoadError::Refused(reason)) = refused else {
            panic!("an action over the limit was packed");
        };
        assert!(reason.contains("ci.actions_cache_max_mb = 1"), "{reason}");
        assert!(largest <= MIB, "{largest} bytes were on the disk");
        assert_eq!(std::fs::read_dir(&archives).unwrap().count(), 0);

        let packed = pack_action(&archives, &bare, &tree, "", "key", 128);
        let Ok(packed) = packed else {
            panic!("an action within the limit was not packed");
        };
        let mut archive = tar::Archive::new(std::fs::File::open(packed).unwrap());
        assert_eq!(archive.entries().unwrap().map(Result::unwrap).count(), 96);
    }

    /// An action is packed as it is committed: git fills a file marked
    /// `export-subst` in only for a whole commit, and there out of proportion to
    /// what is in it (card_74f1177fd892). One marked `export-ignore` is among its
    /// files, as in a checkout (card_34b64025151b).
    #[test]
    fn an_action_is_packed_as_it_is_committed() {
        use std::io::Read as _;

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("action");
        std::fs::create_dir_all(work.join("sub")).unwrap();
        let content = "$Format:%H$ $Format:%B$\n";
        let attributes = "version export-subst\ntests export-ignore\n*.md export-ignore\n";
        std::fs::create_dir_all(work.join("tests")).unwrap();
        std::fs::create_dir_all(work.join("sub/tests")).unwrap();
        for directory in ["", "sub/"] {
            for (file, content) in [
                (".gitattributes", attributes),
                ("version", content),
                ("tests/data", "data"),
                ("notes.md", "notes"),
            ] {
                std::fs::write(work.join(format!("{directory}{file}")), content).unwrap();
            }
        }
        let git = |args: &[&str]| {
            let identity = ["-c", "user.name=A", "-c", "user.email=a@example.invalid"];
            let output = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run(&[&identity, args].concat(), Some(&work))
                .unwrap();
            output.ensure_success().unwrap();
            output.stdout_str().trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "a message"]);
        let sha = git(&["rev-parse", "HEAD"]);

        for path in ["", "sub"] {
            let archives = dir.path().join(format!("archives{path}"));
            let Ok(packed) = pack_action(&archives, &work, &sha, path, "key", 1) else {
                panic!("the action was not packed");
            };
            let names = tar::Archive::new(std::fs::File::open(&packed).unwrap())
                .entries()
                .unwrap()
                .map(|entry| entry.unwrap().path().unwrap().display().to_string())
                .collect::<Vec<_>>();
            for file in ["tests/data", "notes.md"] {
                assert!(names.iter().any(|name| name == file), "`{path}`: {names:?}");
            }
            let mut archive = tar::Archive::new(std::fs::File::open(packed).unwrap());
            let mut entry = archive
                .entries()
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| entry.path().unwrap().to_str() == Some("version"))
                .unwrap();
            let mut packed = String::new();
            entry.read_to_string(&mut packed).unwrap();
            assert_eq!(packed, content, "the directory `{path}`");
        }
    }

    #[test]
    fn the_policy_reads_its_settings_and_refuses_what_it_cannot_honour() {
        let policy = ActionsPolicy::default();
        assert!(policy.allows(ActionSource::Instance));
        assert!(!policy.allows(ActionSource::Upstream));
        assert!(ActionsPolicy::default()
            .with_sources("ci.actions_sources", &["github".into()])
            .unwrap_err()
            .contains("ci.actions_sources"));
        assert!(ActionsPolicy::default()
            .with_upstream_url("ci.actions_upstream_url", "http://example.com")
            .is_err());
        assert_eq!(
            ActionsPolicy::default()
                .with_upstream_url("k", "https://gitea.example/")
                .unwrap()
                .upstream_url(),
            "https://gitea.example"
        );
    }

    fn canonical_json(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let mut sorted = std::collections::BTreeMap::new();
                for (k, v) in map {
                    sorted.insert(k, canonical_json(v));
                }
                serde_json::Value::Object(sorted.into_iter().collect())
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(canonical_json).collect())
            }
            other => other,
        }
    }

    fn min_runner_protocol(job: &crate::config::JobConfig) -> u32 {
        let mut proto = 2u32;
        if let Some(steps) = &job.steps {
            for step in steps {
                if let Some(action) = &step.action {
                    if action.using == rg_process::ci_steps::ActionStep::COMPOSITE {
                        proto = proto.max(rg_core::ci::COMPOSITE_FILES_PROTOCOL);
                    } else {
                        proto = proto.max(rg_core::ci::JS_ACTIONS_PROTOCOL);
                    }
                }
                let has_text_output = step
                    .env
                    .values()
                    .chain(std::iter::once(&step.run))
                    .any(|text| text.contains(".outputs."));
                if has_text_output {
                    proto = proto.max(rg_core::ci::TEXT_OUTPUTS_PROTOCOL);
                }
            }
        }
        if let Some(templates) = &job.action_templates {
            if templates.variant_actions.iter().any(|action| {
                action
                    .at_run_time
                    .as_ref()
                    .is_some_and(|rt| !rt.answered_before)
            }) {
                proto = proto.max(rg_core::ci::BUILT_IN_CONDITIONS_PROTOCOL);
            }
        }
        proto
    }

    fn snapshot_workflow(workflow: &str, actions: &[(&str, &str)]) -> serde_json::Value {
        let expanded = expand(workflow, actions).expect("baseline workflow expands");
        let ctx = crate::gitea_actions::WorkflowContext {
            ref_name: "refs/heads/main".into(),
            sha: "a".repeat(40),
            event: "push".into(),
            repo_owner: "acme".into(),
            repo_name: "app".into(),
            event_schedule: None,
            head_ref: String::new(),
            base_ref: String::new(),
        };
        let ci = expanded.to_ci_config(&ctx);

        let mut expanded_jobs = serde_json::Map::new();
        let mut job_names: Vec<&String> = expanded.jobs.keys().collect();
        job_names.sort();
        for name in job_names {
            let job = &expanded.jobs[name];
            let steps: Vec<serde_json::Value> = job
                .steps
                .iter()
                .map(|s| {
                    let env: BTreeMap<&String, &String> = s.env.iter().collect();
                    let with: BTreeMap<&String, &String> = s.with.iter().collect();
                    serde_json::json!({
                        "name": s.name,
                        "id": s.id,
                        "uses": s.uses,
                        "run": s.run,
                        "shell": s.shell,
                        "condition": s.condition,
                        "continue_on_error": s.continue_on_error,
                        "env": env,
                        "with": with,
                        "action": s.action,
                    })
                })
                .collect();
            expanded_jobs.insert(name.clone(), serde_json::Value::Array(steps));
        }

        let mut ci_jobs = serde_json::Map::new();
        let mut ci_names: Vec<&String> = ci.jobs.keys().collect();
        ci_names.sort();
        for name in ci_names {
            let job = &ci.jobs[name];
            let variant_actions: Vec<serde_json::Value> = job
                .action_templates
                .as_ref()
                .map(|t| {
                    t.variant_actions
                        .iter()
                        .map(|a| {
                            serde_json::json!({
                                "after": a.place.after,
                                "id": a.place.id,
                                "uses": a.place.uses,
                                "condition": a.condition,
                                "has_cache": a.cache.is_some(),
                                "has_artifacts": a.artifacts.is_some(),
                                "at_run_time": a.at_run_time.as_ref().map(|rt| serde_json::json!({
                                    "answered_before": rt.answered_before,
                                    "name": rt.name,
                                    "paths": rt.paths,
                                })),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let decided_actions: Vec<serde_json::Value> = job
                .action_templates
                .as_ref()
                .map(|t| {
                    t.decided_actions
                        .iter()
                        .map(|a| {
                            serde_json::json!({
                                "after": a.place.after,
                                "id": a.place.id,
                                "uses": a.place.uses,
                                "taken": a.taken,
                                "cache": a.cache,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            ci_jobs.insert(
                name.clone(),
                serde_json::json!({
                    "min_protocol": min_runner_protocol(job),
                    "cache": job.cache,
                    "artifacts": job.artifacts,
                    "steps": job.steps,
                    "variant_actions": variant_actions,
                    "decided_actions": decided_actions,
                }),
            );
        }

        canonical_json(serde_json::json!({
            "expanded": expanded_jobs,
            "ci": ci_jobs,
        }))
    }

    fn build_baseline_6626b808c_snapshots() -> serde_json::Value {
        let make_n_steps = |n: usize, conditional_every: usize| {
            let mut s = String::from("runs:\n  using: composite\n  steps:\n");
            for i in 1..=n {
                s.push_str(&format!("    - name: S{i}\n      shell: sh\n"));
                if conditional_every > 0 && i % conditional_every == 0 {
                    s.push_str("      if: env.FLAG == '1'\n");
                }
                s.push_str(&format!("      run: echo {i}\n"));
            }
            s
        };

        let plain_comp = "runs:\n  using: composite\n  steps:\n    - shell: sh\n      run: echo one\n    - shell: sh\n      run: echo two\n";
        let nested_outer = "runs:\n  using: composite\n  steps:\n    - uses: acme/plain@v1\n    - shell: sh\n      run: echo outer-after\n";
        let builtin_inner = "runs:\n  using: composite\n  steps:\n    - uses: actions/checkout@v4\n    - uses: actions/cache@v4\n      with:\n        path: target\n        key: k-1\n    - shell: sh\n      run: echo build > out.txt\n    - uses: actions/upload-artifact@v4\n      with:\n        name: pkg\n        path: out.txt\n";
        let builtin_outer =
            "runs:\n  using: composite\n  steps:\n    - uses: acme/builtin-inner@v1\n";
        let js_main_post = "runs:\n  using: node20\n  main: dist/index.js\n  post: dist/post.js\n";
        let outputs_and_status = "outputs:\n  res:\n    value: ${{ steps.a.outputs.v }}\nruns:\n  using: composite\n  steps:\n    - id: a\n      shell: sh\n      run: echo v=1 >> \"$GITHUB_OUTPUT\"\n    - shell: sh\n      if: failure()\n      run: echo on-fail\n    - shell: sh\n      if: always()\n      run: echo on-always\n";

        let s15 = make_n_steps(15, 3);
        let s16 = make_n_steps(16, 16);
        let s17 = make_n_steps(17, 1);
        let s32 = make_n_steps(32, 1);
        let s40 = make_n_steps(40, 2);

        let mut cases = serde_json::Map::new();
        cases.insert(
            "composite_plain".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/plain@v1\n",
                &[("acme/plain@v1", plain_comp)],
            ),
        );
        cases.insert(
            "composite_with_if".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/plain@v1\n",
                &[("acme/plain@v1", plain_comp)],
            ),
        );
        cases.insert(
            "composite_nested".into(),
            snapshot_workflow(
                "on: push\njobs:\n  plain:\n    steps:\n      - uses: acme/outer@v1\n  guarded:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/outer@v1\n",
                &[("acme/plain@v1", plain_comp), ("acme/outer@v1", nested_outer)],
            ),
        );
        cases.insert(
            "composite_with_builtins".into(),
            snapshot_workflow(
                "on: push\njobs:\n  direct:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/builtin-inner@v1\n  nested:\n    steps:\n      - if: github.ref == 'refs/heads/main'\n        uses: acme/builtin-outer@v1\n",
                &[
                    ("acme/builtin-inner@v1", builtin_inner),
                    ("acme/builtin-outer@v1", builtin_outer),
                ],
            ),
        );
        cases.insert(
            "composite_15_steps".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s15@v1\n",
                &[("acme/s15@v1", &s15)],
            ),
        );
        cases.insert(
            "composite_16_steps".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s16@v1\n",
                &[("acme/s16@v1", &s16)],
            ),
        );
        cases.insert(
            "composite_17_steps".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s17@v1\n",
                &[("acme/s17@v1", &s17)],
            ),
        );
        cases.insert(
            "composite_32_steps".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s32@v1\n",
                &[("acme/s32@v1", &s32)],
            ),
        );
        cases.insert(
            "composite_40_steps".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/s40@v1\n",
                &[("acme/s40@v1", &s40)],
            ),
        );
        cases.insert(
            "js_main_post".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/js@v1\n      - id: g\n        if: github.ref == 'refs/heads/main'\n        uses: acme/js@v1\n",
                &[("acme/js@v1", js_main_post)],
            ),
        );
        cases.insert(
            "composite_outputs_failure_always_matrix".into(),
            snapshot_workflow(
                "on: push\njobs:\n  build:\n    strategy:\n      matrix:\n        os: [a, b]\n    steps:\n      - id: out\n        uses: acme/out@v1\n      - uses: acme/js@v1\n      - run: echo ${{ steps.out.outputs.res }} ${{ matrix.os }}\n",
                &[
                    ("acme/out@v1", outputs_and_status),
                    ("acme/js@v1", js_main_post),
                ],
            ),
        );

        canonical_json(serde_json::Value::Object(cases))
    }

    /// Round 2 invariant: when no action in the call chain sets
    /// `continue-on-error: true`, expansion and `to_ci_config` match the exact
    /// snapshots captured on `6626b808c` (same steps, names, ids, conditions,
    /// job fields, and minimum runner protocol).
    ///
    /// Intentional differences from `6626b808c` (outside these baseline cases):
    /// - JavaScript actions with `pre:` (latched `setup_id`, `pre_id`,
    ///   `pre_step_condition`, `Main` skipping on `pre` failure, `Post` running
    ///   after failed `Pre`);
    /// - `action.yml` scalar tolerance (numbers/bools in env/with/if/outputs)
    ///   and ignored extra top-level / input metadata keys;
    /// - case-insensitive collision avoidance for synthetic step ids;
    /// - `expression_body` respecting double quotes and dot-preceded properties.
    #[test]
    fn expansion_without_continue_on_error_matches_6626b808c_baseline() {
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("actions_baseline_6626b808c.json"))
                .expect("valid baseline JSON");
        let actual = build_baseline_6626b808c_snapshots();
        let expected_map = expected.as_object().unwrap();
        let actual_map = actual.as_object().unwrap();
        assert_eq!(
            expected_map.keys().collect::<Vec<_>>(),
            actual_map.keys().collect::<Vec<_>>()
        );
        for (name, exp) in expected_map {
            assert_eq!(
                actual_map[name], *exp,
                "baseline mismatch for case `{name}`"
            );
        }
    }

    /// Review 309 (#4, #5, #6.1, #6.3):
    /// - lazy `Check status` compaction under `continue-on-error: true` emits
    ///   no trailing checkpoint at 15/16/32 steps, only when needed at 17+;
    /// - `expression_body` does not rewrite `.inputs.*` / `.steps.*` properties;
    /// - `native_action_step_condition` preserves `success() || env.FORCE == '1'`
    ///   under `continue-on-error: true` without wrapping an outer `&&`;
    /// - `pre_step_condition` rewrites `pre-if: success() && X` so it does not
    ///   depend on an earlier job failure.
    #[test]
    fn round2_check_status_boundaries_and_expression_edge_cases() {
        // #5: lazy Check status counts at 15, 16, 17, 32 conditional steps under continue-on-error.
        for (n, expected_checks) in [(15usize, 0usize), (16, 0), (17, 1), (32, 1), (33, 2)] {
            let mut action = String::from("runs:\n  using: composite\n  steps:\n");
            for i in 1..=n {
                action.push_str(&format!(
                    "    - name: S{i}\n      shell: sh\n      if: env.FLAG == '1'\n      run: echo {i}\n"
                ));
            }
            let wf = expand(
                "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/big@v1\n        continue-on-error: true\n",
                &[("acme/big@v1", &action)],
            )
            .unwrap();
            let checks = wf.jobs["build"]
                .steps
                .iter()
                .filter(|s| {
                    s.name
                        .as_deref()
                        .is_some_and(|name| name.starts_with("Check status of "))
                })
                .count();
            assert_eq!(
                checks, expected_checks,
                "n={n}: expected {expected_checks} Check status steps, got {checks}"
            );
        }

        // #6.1: dot-preceded `.inputs.x` and `.steps.build` in `expression_body`.
        let prop_action = "\
inputs:
  x:
    default: val
runs:
  using: composite
  steps:
    - id: build
      shell: sh
      if: fromJSON(env.OBJ).inputs.x == '1' && fromJSON(env.OBJ).steps.build == 'ok'
      run: echo ok
";
        let prop_wf = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - id: p\n        uses: acme/prop@v1\n",
            &[("acme/prop@v1", prop_action)],
        )
        .unwrap();
        let cond = prop_wf.jobs["build"].steps[1].condition.as_deref().unwrap();
        assert_eq!(
            cond,
            "fromJSON(env.OBJ).inputs.x == '1' && fromJSON(env.OBJ).steps.build == 'ok'"
        );

        // #6.3 (second): `success() || env.FORCE == '1'` on built-in action under continue-on-error
        // must evaluate true when an earlier step failed and FORCE == '1'.
        let builtin_or = "\
runs:
  using: composite
  steps:
    - shell: sh
      run: exit 1
    - uses: actions/upload-artifact@v4
      if: success() || env.FORCE == \"1\" || env.QUOTE == \"a\"\"success()\"\"\"
      with:
        name: pkg
        path: out.txt
";
        let or_wf = expand(
            "on: push\njobs:\n  build:\n    steps:\n      - uses: acme/or@v1\n        continue-on-error: true\n",
            &[("acme/or@v1", builtin_or)],
        )
        .unwrap();
        let upload_step = or_wf.jobs["build"]
            .steps
            .iter()
            .find(|s| s.uses.as_deref() == Some("actions/upload-artifact@v4"))
            .unwrap();
        let upload_cond = upload_step.condition.as_deref().unwrap();
        let mut ctx = HashMap::new();
        ctx.insert("steps.__step1.outcome".into(), "success".into());
        ctx.insert("steps.__step2.outcome".into(), "failure".into());
        ctx.insert("env.FORCE".into(), "1".into());
        ctx.insert("env.QUOTE".into(), "nope".into());
        let ok = rg_process::ci_condition::evaluate_step_condition(
            upload_cond,
            &ctx,
            rg_process::ci_condition::StepStatus::default(),
        )
        .unwrap();
        assert!(
            ok,
            "success() || env.FORCE == \"1\" must stay true after inner failure: {upload_cond}"
        );
        assert!(
            upload_cond.contains("\"a\"\"success()\"\"\""),
            "doubled double-quotes must protect literal success(): {upload_cond}"
        );

        // #4: `pre-if: success() && X` must not depend on outer job failure.
        let pre_cond = pre_step_condition("__step1", "success() && github.event_name == 'push'");
        let mut pre_ctx = HashMap::new();
        pre_ctx.insert("steps.__step1.outcome".into(), "success".into());
        pre_ctx.insert("github.event_name".into(), "push".into());
        let pre_ok = rg_process::ci_condition::evaluate_step_condition(
            &pre_cond,
            &pre_ctx,
            rg_process::ci_condition::StepStatus {
                failed: true,
                cancelled: false,
            },
        )
        .unwrap();
        assert!(
            pre_ok,
            "pre-if: success() && X must still run Pre when caller entered after an earlier job failure: {pre_cond}"
        );
    }
}
