//! The step model: one Actions step, one process.
//!
//! A job translated from an Actions workflow is a list of [`StepSpec`]s, and a
//! runner executes them one by one. Each step gets its own process — on the
//! host, or through `docker exec` in the one container the job runs in — with
//! the shell it asked for, its own working directory, its own `env:` and its
//! own deadline. What a step leaves for the next one goes through the file
//! commands GitHub defines, read by the runner after the step exits:
//!
//! - `$GITHUB_ENV` — `NAME=value` lines (or the `NAME<<DELIMITER` form) that
//!   become variables of every later step;
//! - `$GITHUB_PATH` — directories prepended to `PATH` for every later step;
//! - `$GITHUB_STEP_SUMMARY` — Markdown the step wants shown; it is appended to
//!   the step's own log.
//!
//! Nothing else crosses: a variable a step `export`s, a directory it `cd`s
//! into, a shell option it sets, all end with it.
//!
//! Between two steps the runner reads the next one's `if:` with
//! [`crate::ci_condition::evaluate_step_condition`]: `success()` is "no earlier
//! step failed", `failure()` its opposite, `always()` runs regardless. A step
//! that fails with `continue_on_error` is recorded as failed (its *outcome*)
//! and counts as a success for the job and for the steps after it (its
//! *conclusion*), exactly the two words GitHub uses.
//!
//! Both runners — the one embedded in the server and `plombir-git-runner` —
//! execute through this module, so a step means the same thing wherever it
//! lands.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::ci_condition::{
    calls_hash_files, end_of_expression, evaluate_step_condition,
    evaluate_step_condition_with_workspace, evaluate_step_text_with_workspace, StepStatus,
};
use crate::docker_job::ContainerHome;
use crate::job_directory::Directory;
use crate::job_masks::{mask_log, mask_value};
use crate::kept_files::{check_actions_artifact, check_actions_cache, check_cache};
use crate::live_log::LiveOutput;
use crate::log_cut::Uncut;
use crate::log_mask::LogMask;
use crate::printed::Printed;
use crate::step_text::{self, EnvReads, TextPiece, Values};

/// Where a containerised job sees the runner's per-job directory of step
/// scripts and file commands.
///
/// Outside `/workspace` on purpose: GitHub keeps them in `RUNNER_TEMP`, and a
/// file the runner writes into the checkout would show up in every `git
/// status`, every artifact glob and every cache a job packs.
pub const CONTAINER_TEMP: &str = "/plombir-git/temp";
/// Where the files of the job's actions are in its container.
pub const CONTAINER_ACTIONS: &str = "/plombir-git/actions";

/// The header a runner sends with every poll to say which protocol it speaks.
pub const RUNNER_PROTOCOL_HEADER: &str = "x-plombir-git-runner-protocol";

/// The protocol in which a runner executes a job's [`StepSpec`]s one by one
/// and reports each of them. A runner that does not send at least this is
/// never handed a job of steps.
pub const STEPS_PROTOCOL: u32 = 2;

/// The protocol in which a runner also starts a job's `services:`
/// ([`crate::ci_services`]). A runner below it is never handed a job that
/// declares any: it would run the steps against services that are not there.
pub const SERVICES_PROTOCOL: u32 = 3;

/// The protocol in which a runner hands each step only the secrets that step
/// names ([`StepSpec::secrets`], [`JobContext::secrets`]). A runner below it
/// would give every step all the secrets the job was given — a downloaded
/// action's steps included — so it is never handed a job that reads any.
pub const SCOPED_SECRETS_PROTOCOL: u32 = 4;

/// The protocol in which a runner also runs JavaScript actions: it fetches an
/// action's files ([`ActionFiles::Archive`]) and runs [`ActionStep::entry`]
/// with Node. A runner below it is never handed a job with such a step.
pub const JS_ACTIONS_PROTOCOL: u32 = 5;

/// The protocol in which a runner also hands a composite action's steps the
/// action's files: it fetches them like a JavaScript action's, sets
/// `GITHUB_ACTION_PATH`, and runs the step's `run:` with its shell
/// ([`ActionStep::COMPOSITE`]). A runner below it would read such a step as a
/// JavaScript one and start Node on nothing, so it is never handed a job with
/// one.
pub const COMPOSITE_FILES_PROTOCOL: u32 = 6;

/// The protocol in which a runner holds an agent run's job to its network
/// allowlist: an internal network with the egress proxy of
/// [`crate::egress`] as its only way out (ADR-0001 D8). A runner below it would
/// run the job on the daemon's open network, so it is never handed one.
pub const EGRESS_PROTOCOL: u32 = 7;

/// The protocol in which a runner puts an output — `steps.*.outputs.*`,
/// `needs.*.outputs.*` — into `env:` and `working-directory` as text. A runner
/// below it reads a `${NAME}` the output spells as a variable or a secret of
/// the job, so it is never handed a job with an output in such a field
/// ([`takes_an_output`]).
pub const TEXT_OUTPUTS_PROTOCOL: u32 = 8;

/// The protocol in which a runner names the jobs it holds and the attempt each
/// of its reports is for ([`crate::claimed_job`]), so the server ends a job its
/// runner lost instead of keeping it `running` on the runner's heartbeat. It
/// decides nothing about which jobs a runner is handed: one below it is served
/// as before, and its jobs live and die with the runner.
pub const HELD_JOBS_PROTOCOL: u32 = 9;

/// The protocol in which a runner decides the `if:` of a job's
/// [`BuiltInAction`]s, tells the steps after one how it ended, reads `env.*` in
/// a step ([`StepSpec::reads_env`]) and in the job's `outputs:` as the steps
/// before left the variable, leaves the outputs of a job that failed, and
/// compares a boolean with a text as GitHub does. It decides nothing about which
/// jobs a runner is handed, either: every workflow that asks for this ran on one
/// below it before, and runs there as it did. The server names in the job's log
/// what was not as the workflow says. The runner sends its protocol with that
/// log.
pub const BUILT_IN_CONDITIONS_PROTOCOL: u32 = 10;

/// The protocol in which a runner publishes and downloads artifacts between the
/// steps of a job ([`BuiltIn::Upload`], [`BuiltIn::Download`]). A runner below it
/// does not know of them, so it is never handed a job that has one.
pub const ARTIFACTS_PROTOCOL: u32 = 11;

/// The protocol in which a runner evaluates `hashFiles(...)` and `runner.os` on
/// the host workspace, restores versioned caches with `restore-keys`, and runs
/// multiple `actions/cache`, `actions/cache/restore`, and `actions/cache/save`
/// actions per job ([`BuiltIn::CacheRestore`], [`BuiltIn::CacheSave`]).
pub const CACHES_PROTOCOL: u32 = 12;

/// A built-in action under continue-on-error carries a field that older
/// runners cannot decode, and runners at this protocol also populate
/// `github.event.*` fields in step/action conditions (from `CI_EVENT_*`) and
/// write `PollJobResponse.event` to `$GITHUB_EVENT_PATH`. Only jobs with a
/// continue-on-error built-in action or a runner-evaluated condition reading a
/// new `github.event.*` field need this protocol.
pub const BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL: u32 = 13;

/// What this build's runner speaks, and sends with every poll.
pub const RUNNER_PROTOCOL: u32 = BUILT_IN_CONTINUE_ON_ERROR_PROTOCOL;

/// `runner.os` value for this host machine (`"Linux"`, `"macOS"`, or `"Windows"`).
pub fn host_runner_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        _ => "Linux",
    }
}

/// `runner.os` value seen by steps running on `backend`: Docker containers run
/// Linux images, while host jobs see [`host_runner_os`].
pub fn runner_os_for_backend(backend: &StepBackend<'_>) -> &'static str {
    match backend {
        StepBackend::Docker { .. } => "Linux",
        StepBackend::Local => host_runner_os(),
    }
}

/// Where a containerised job's workspace is mounted.
pub const CONTAINER_WORKSPACE: &str = "/workspace";

/// The longest `$GITHUB_ENV` / `$GITHUB_PATH` / `$GITHUB_STEP_SUMMARY` file a
/// step may leave. GitHub caps the summary at 1 MiB; the same ceiling keeps a
/// runaway `>>` loop from being read into the runner's memory whole.
pub const MAX_FILE_COMMAND_BYTES: u64 = 1024 * 1024;

/// One step of a job, as the translation hands it to a runner.
///
/// `${{ }}` expressions that have a value before the job starts were
/// substituted when the workflow was read. What the earlier steps decide is
/// read at run time: the `if:`, `steps.*` and `needs.*`, and the variables they
/// wrote ([`Self::reads_env`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepSpec {
    /// What the step is called in the log and the UI.
    pub name: String,
    /// The step's `id:`, when it declares one.
    #[serde(default)]
    pub id: Option<String>,
    /// The script.
    pub run: String,
    /// The `shell:` as written, or the job's / workflow's `defaults.run.shell`.
    /// `None` is GitHub's unspecified shell: `bash -e`, or `sh -e` where there
    /// is no bash. Checked by [`Shell::parse`] when the workflow is read.
    #[serde(default)]
    pub shell: Option<String>,
    /// Relative to the workspace.
    #[serde(default)]
    pub working_directory: Option<String>,
    /// The step's own `env:`, already resolved.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub continue_on_error: bool,
    /// The step's `timeout-minutes:`.
    #[serde(default)]
    pub timeout_minutes: Option<u64>,
    /// The step's `if:`, read between steps. `None` is `success()`.
    #[serde(default)]
    pub condition: Option<String>,
    /// The secrets this step's process gets, by name: those the step's own
    /// text names, those the job's and the workflow's `env:` name, and — for a
    /// step of an action — only what the workflow's step passed the action
    /// in `with:` / `env:`. Every other secret of [`JobContext::secrets`] is
    /// left out of its environment. Empty, and absent from the JSON, when the
    /// step may read none.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub secrets: BTreeSet<String>,
    /// A step of an action whose files it needs: a JavaScript action's, which
    /// runs [`ActionStep::entry`] with Node instead of `run`, or a composite
    /// action's that names its directory, which runs `run` in reach of them.
    /// Absent from every other step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionStep>,
    /// The fields above that read `env.*`, for a runner to read again once an
    /// earlier step wrote the variable to `$GITHUB_ENV`, and the script when it
    /// reads any variable of the job a step may write. A runner below
    /// [`BUILT_IN_CONDITIONS_PROTOCOL`] refuses a step with a field it does not
    /// know, so it is not handed this one and goes by the fields as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads_env: Option<EnvReads>,
}

/// A step that runs one file of a JavaScript action (`runs.using: node*`)
/// with Node — the action's `pre`, `main` or `post` — or a `run:` step of a
/// composite action, with the action's files beside it ([`Self::COMPOSITE`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionStep {
    /// Where the action's files are.
    pub files: ActionFiles,
    /// `owner/repo` — `GITHUB_ACTION_REPOSITORY`; empty for `./path`.
    pub repository: String,
    /// The ref the workflow named — `GITHUB_ACTION_REF`.
    pub git_ref: String,
    /// `runs.using`: `node20`, `node24`, …, for the message when Node is
    /// missing — or [`Self::COMPOSITE`].
    pub using: String,
    /// The file to run, relative to the action's directory; empty for a
    /// composite action's step, which runs its own `run`.
    pub entry: String,
    /// Shared by the `pre`, `main` and `post` of one use of the action: what
    /// one of them writes to `$GITHUB_STATE` the later ones read as `STATE_*`.
    pub state: String,
}

impl ActionStep {
    /// [`Self::using`] of a composite action's `run:` step: the files are
    /// fetched and `GITHUB_ACTION_PATH` set, and the step runs its script.
    pub const COMPOSITE: &'static str = "composite";

    /// Whether the step is a JavaScript action's file, run with Node.
    pub fn runs_node(&self) -> bool {
        self.using != Self::COMPOSITE
    }
}

/// What `${{ github.action_path }}` became in a composite action's step: the
/// variable the runner sets to the action's directory, in `run:`, in `env:`
/// values and at the start of `working-directory`.
pub const ACTION_PATH_PLACEHOLDER: &str = "${GITHUB_ACTION_PATH}";

/// Where a JavaScript action's files come from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionFiles {
    /// A tar archive the server made of the action's directory when it read
    /// the workflow, fetched by `key` ([`ActionArchives`]).
    Archive { key: String },
    /// `uses: ./path`: a directory of the workflow's own repository, which is
    /// the job's workspace.
    Workspace { path: String },
}

/// Where a runner fetches the archive of an action's files from.
pub trait ActionArchives: Sync {
    /// Write the archive named `key` to `into` (a file this module removes).
    fn fetch<'a>(
        &'a self,
        key: &'a str,
        into: &'a Path,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;
}

/// An `actions/cache` or an `actions/upload-artifact` whose `if:` reads what
/// only a runner has — `needs.*`, `steps.*`, what a step wrote to
/// `$GITHUB_ENV` — and so is answered where the action stands, between two
/// steps. So is one whose `with:` reads a variable a step may have written.
/// One that can be answered before the job starts is a field of the job,
/// and is listed here ([`BuiltIn::Decided`]) when it has an `id:`, for what
/// `steps.<id>` says of it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuiltInAction {
    /// How many of the job's steps come before it.
    pub after: usize,
    /// The `id:` the steps after it read it by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// `actions/cache@v4`, for the log.
    pub uses: String,
    pub condition: String,
    /// The variables of the action's own `env:` its condition reads, as a
    /// step's are written.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The coordinates of the job's matrix variant, for `matrix.*`, and the
    /// type of each ([`crate::ci_condition::matrix_type_entry`]).
    #[serde(default)]
    pub matrix: BTreeMap<String, String>,
    pub does: BuiltIn,
    /// The job's row has the answer as it was before any step ran, for a runner
    /// that knows of no such actions ([`JobContext::settled_actions`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub answered_before: bool,
    /// When set (e.g. a built-in action inside a composite action under
    /// `continue-on-error: true`), a runtime failure records `outcome = failure`
    /// and `conclusion = success` without failing the outer job.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continue_on_error: bool,
}

/// What a [`BuiltInAction`] has the runner do.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BuiltIn {
    /// Restore the cache now, and save it after the job. The key is a template
    /// over the job's environment ([`crate::cache_key`]) with `${{ env.NAME }}`
    /// in it, and each path one as [`Self::Artifact`] has.
    Cache { key: String, paths: Vec<String> },
    /// Restore a versioned cache (exact `key`, then `restore_keys` prefixes)
    /// and optionally queue a post-job save on miss/prefix hit (`actions/cache`
    /// and `actions/cache/restore`, [`CACHES_PROTOCOL`]).
    CacheRestore {
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        restore_keys: Vec<String>,
        paths: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        save_on_success: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fail_on_cache_miss: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        lookup_only: bool,
    },
    /// Save a versioned cache immediately between steps (`actions/cache/save`,
    /// [`CACHES_PROTOCOL`]).
    CacheSave { key: String, paths: Vec<String> },
    /// Publish the artifact after the job. Its name and its paths are written as
    /// a step's `env:` is, with `${{ env.NAME }}` in them.
    Artifact { name: String, paths: Vec<String> },
    /// Publish the artifact now, between steps, whatever comes of the steps
    /// after it.
    Upload {
        name: String,
        paths: Vec<String>,
        if_no_files_found: IfNoFilesFound,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retention_days: Option<u32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        overwrite: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_hidden_files: bool,
    },
    /// Put artifacts of the pipeline into the workspace now
    /// ([`crate::artifact_files::Wanted`]), its texts written as a step's `env:` is.
    Download {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pattern: Option<String>,
        path: String,
        merge: bool,
    },
    /// Nothing: whether it is `taken` was known before the job started. `cache`
    /// when it is the one the job was handed with
    /// ([`JobSupport::cache_was_there`]).
    /// `note` is what the job's log says of it.
    Decided {
        taken: bool,
        cache: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

/// What becomes of an `actions/upload-artifact` that finds no file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IfNoFilesFound {
    /// The log says so.
    #[default]
    Warn,
    /// The action fails, and the job with it.
    Error,
    /// The log says so, and calls it no warning.
    Ignore,
}

/// Parameters for one in-step `actions/upload-artifact` publication.
#[derive(Debug, Clone, Copy)]
pub struct UploadRequest<'a> {
    pub name: &'a str,
    pub paths: &'a [String],
    pub retention_days: Option<u32>,
    pub overwrite: bool,
    pub include_hidden_files: bool,
}

/// What became of an artifact that was to be published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Uploaded {
    Published {
        id: i64,
        /// Present when `overwrite` is `false` and another job in the same
        /// pipeline already uploaded an artifact with the same name.
        warning: Option<String>,
    },
    /// There was no file to publish, and why.
    NoFiles(String),
}

/// What one of [`BuiltInArtifacts`] answers with.
pub type ArtifactAnswer<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send + 'a>>;

/// Where a runner publishes the artifacts of [`BuiltInAction`]s and downloads
/// them from.
pub trait BuiltInArtifacts: Sync {
    /// Publish what `request.paths` name in the workspace under `request.name`.
    fn publish<'a>(&'a self, request: UploadRequest<'a>) -> ArtifactAnswer<'a, Uploaded>;

    /// Put the artifacts of the job's pipeline that are `wanted` into the workspace;
    /// returns their names.
    fn download<'a>(
        &'a self,
        wanted: &'a crate::artifact_files::Wanted,
    ) -> ArtifactAnswer<'a, Vec<String>>;
}

/// What a versioned cache lookup or restore matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheRestoreOutcome {
    /// `true` when the primary `key` matched exactly; `false` when a
    /// `restore-keys` prefix matched.
    pub exact: bool,
    /// The actual key stored on the matched cache entry.
    pub matched_key: String,
}

/// What one of [`BuiltInCaches`] answers with.
pub type CacheAnswer<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send + 'a>>;

/// Where a runner restores and saves the caches of [`BuiltInAction`]s.
pub trait BuiltInCaches: Sync {
    /// Unpack the legacy unversioned cache kept under `key` into the workspace;
    /// whether there was one.
    fn restore<'a>(&'a self, key: &'a str, paths: &'a [String]) -> CacheAnswer<'a, bool>;

    /// Look up and (unless `lookup_only`) unpack a versioned cache matching
    /// exact `key` or the first matching prefix in `restore_keys` for `paths`.
    fn restore_versioned<'a>(
        &'a self,
        _key: &'a str,
        _restore_keys: &'a [String],
        _paths: &'a [String],
        _lookup_only: bool,
    ) -> CacheAnswer<'a, Option<CacheRestoreOutcome>> {
        Box::pin(async { Err("this runner does not support versioned caches".to_owned()) })
    }

    /// Pack and publish a versioned cache under `key` for `paths`. Returns
    /// `Ok(true)` when saved and `Ok(false)` when nothing existed at `paths`.
    fn save_versioned<'a>(&'a self, _key: &'a str, _paths: &'a [String]) -> CacheAnswer<'a, bool> {
        Box::pin(async { Err("this runner does not support saving caches in-step".to_owned()) })
    }
}

/// The cache and the artifact of a job that no step can change: each a key or a
/// name, and the paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SettledActions {
    pub cache: Option<(String, Vec<String>)>,
    pub artifact: Option<(String, Vec<String>)>,
}

/// The cache and the artifact a job's [`BuiltInAction`]s took, for its runner
/// to save and to publish instead of those the job was handed with. Nothing in
/// them is left to fill in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakenActions {
    /// Legacy single unversioned cache: its key and its paths.
    pub cache: Option<(String, Vec<String>)>,
    /// Versioned post-job caches queued by `actions/cache` misses/prefix hits,
    /// in declaration order (saved in reverse order on job success).
    pub caches: Vec<(String, Vec<String>)>,
    /// Its name and its paths.
    pub artifact: Option<(String, Vec<String>)>,
}

/// What a job of steps may need besides its steps: where the files of its
/// JavaScript actions come from, the runner's tool cache, and the actions the
/// runner does itself between the steps.
#[derive(Clone, Copy, Default)]
pub struct JobSupport<'a> {
    pub actions: Option<&'a dyn ActionArchives>,
    /// [`JobContext::actions`].
    pub built_in: &'a [BuiltInAction],
    pub caches: Option<&'a dyn BuiltInCaches>,
    pub artifacts: Option<&'a dyn BuiltInArtifacts>,
    /// Whether the cache the job was handed with was found under its key.
    pub cache_was_there: bool,
    /// `RUNNER_TOOL_CACHE`: a directory that outlives the job, on this runner,
    /// so `setup-node` and its kind download a toolchain once
    /// ([`crate::tool_cache`]). Mounted into a container job at
    /// [`CONTAINER_TOOL_CACHE`]. `None` for a job that keeps nothing:
    /// [`run_job_steps`] gives it an empty one that goes with the job.
    pub tool_cache: Option<&'a Path>,
    /// Where what the steps print is shown while they run, and kept for whoever
    /// stops the job.
    pub live: Option<&'a LiveOutput>,
    /// What no cut in the job's log may go through. `None` when the runner does not
    /// know the secrets among the job's variables: then none of those.
    pub uncut: Option<&'a Uncut>,
    /// `HOME` in a container, for what the job was handed with. One of the
    /// `built_in` actions may ask for the workspace too.
    pub home: ContainerHome,
    /// The JSON event payload written to `$GITHUB_EVENT_PATH` (`event.json`).
    /// `None` writes `{}`.
    pub event: Option<&'a serde_json::Value>,
}

impl JobSupport<'_> {
    fn container_home(&self, job_env: &[(String, String)]) -> ContainerHome {
        let room = Room::new();
        let of_job = |name: &str| {
            let found = job_env.iter().rev().find(|(known, _)| known == name);
            room.admit(
                name,
                found.map(|(_, value)| value.clone()).unwrap_or_default(),
            )
        };
        // As far as it is known before the first step: what a step or a needed job
        // leaves stays an expression.
        let filled = |text: &str, env: &BTreeMap<String, String>| {
            let value = |key: &str| {
                let name = key.strip_prefix("env.")?;
                let own = env.get(name).map(|value| room.admit(name, value.clone()));
                Some(own.unwrap_or_else(|| of_job(name)))
            };
            fill_in(text, value, |text| replace_placeholders(text, of_job))
        };
        let names_home = self.built_in.iter().any(|action| {
            let paths = match &action.does {
                BuiltIn::Cache { paths, .. }
                | BuiltIn::CacheRestore { paths, .. }
                | BuiltIn::CacheSave { paths, .. }
                | BuiltIn::Artifact { paths, .. }
                | BuiltIn::Upload { paths, .. } => paths,
                BuiltIn::Download { .. } | BuiltIn::Decided { .. } => return false,
            };
            let none = BTreeMap::new();
            let env = action.env.iter();
            let env = env.map(|(name, value)| (name.clone(), filled(value, &none)));
            let env = env.collect();
            paths.iter().any(|path| {
                let path = filled(path, &env);
                let lines = path.lines().map(|line| line.trim().to_owned());
                crate::kept_paths::names_home(&lines.collect::<Vec<_>>())
            })
        });
        if names_home {
            ContainerHome::Workspace
        } else {
            self.home
        }
    }
}

/// Where a containerised job sees the runner's tool cache.
pub const CONTAINER_TOOL_CACHE: &str = "/plombir-git/toolcache";

/// The shells a step can ask for, and how each one is started — GitHub's own
/// command lines for each name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shell {
    /// No `shell:` at all: `bash -e {0}`, falling back to `sh -e {0}` where
    /// bash is not installed.
    Unspecified,
    /// `bash --noprofile --norc -eo pipefail {0}`.
    Bash,
    /// `sh -e {0}`.
    Sh,
    /// `python {0}`.
    Python,
    /// `pwsh -command ". '{0}'"`.
    Pwsh,
    /// A command line of the author's own with `{0}` where the script goes.
    Custom(Vec<String>),
}

impl Shell {
    /// Read a `shell:` value, or say why it cannot be honoured.
    pub fn parse(declared: Option<&str>) -> Result<Self, String> {
        let Some(declared) = declared else {
            return Ok(Self::Unspecified);
        };
        match declared.trim() {
            "bash" => Ok(Self::Bash),
            "sh" => Ok(Self::Sh),
            "python" => Ok(Self::Python),
            "pwsh" => Ok(Self::Pwsh),
            "cmd" | "powershell" => Err(format!(
                "shell `{declared}` is a Windows shell, and Plombir Git runs steps on Linux; use \
                 `pwsh` for PowerShell Core"
            )),
            custom if custom.contains("{0}") => {
                let argv = custom
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>();
                if argv.first().is_none_or(|program| program.contains("{0}")) {
                    return Err(format!(
                        "shell `{declared}` must start with the program that runs the script"
                    ));
                }
                Ok(Self::Custom(argv))
            }
            other => Err(format!(
                "shell `{other}` is neither bash, sh, python nor pwsh, and has no `{{0}}` to say \
                 where the script goes"
            )),
        }
    }

    /// Whether a script of this shell reads `${NAME}` as the variable `NAME`
    /// of its environment. The interpreters of other languages do not; a
    /// program this engine does not know is taken for a shell — `nix-shell
    /// {0}`, a wrapper of the author's own.
    pub fn reads_variables(&self) -> bool {
        const SHELLS: [&str; 7] = ["sh", "bash", "dash", "ash", "ksh", "mksh", "zsh"];
        const OTHER_LANGUAGES: [&str; 17] = [
            "python", "pypy", "pwsh", "node", "nodejs", "deno", "bun", "ruby", "perl", "php",
            "rscript", "lua", "julia", "tclsh", "expect", "nu", "fish",
        ];
        match self {
            Self::Unspecified | Self::Bash | Self::Sh => true,
            Self::Python | Self::Pwsh => false,
            // `uv run python3.12 {0}`, `sudo -E bash {0}`: the last program
            // named is the one that reads the script.
            Self::Custom(argv) => argv
                .iter()
                .rev()
                .find_map(|word| {
                    let program = word.rsplit('/').next().unwrap_or(word).to_ascii_lowercase();
                    let program =
                        program.trim_end_matches(|ch: char| ch.is_ascii_digit() || ch == '.');
                    if SHELLS.contains(&program) {
                        Some(true)
                    } else if OTHER_LANGUAGES.contains(&program) {
                        Some(false)
                    } else {
                        None
                    }
                })
                .unwrap_or(true),
        }
    }

    /// The extension the script file is written with: `python` and `pwsh`
    /// look at it.
    fn extension(&self) -> &'static str {
        match self {
            Self::Python => "py",
            Self::Pwsh => "ps1",
            _ => "sh",
        }
    }

    /// The command line that runs `script`, a path as the step's process sees
    /// it.
    pub fn argv(&self, script: &str) -> Vec<String> {
        let owned = |parts: &[&str]| parts.iter().map(|part| part.to_string()).collect();
        match self {
            Self::Unspecified => {
                let mut argv: Vec<String> = owned(&[
                    "sh",
                    "-c",
                    "if command -v bash >/dev/null 2>&1; then exec bash -e \"$1\"; fi; exec sh -e \"$1\"",
                    "sh",
                ]);
                argv.push(script.to_string());
                argv
            }
            Self::Bash => {
                let mut argv: Vec<String> =
                    owned(&["bash", "--noprofile", "--norc", "-eo", "pipefail"]);
                argv.push(script.to_string());
                argv
            }
            Self::Sh => vec!["sh".into(), "-e".into(), script.into()],
            Self::Python => vec!["python".into(), script.into()],
            Self::Pwsh => vec!["pwsh".into(), "-command".into(), format!(". '{script}'")],
            Self::Custom(argv) => argv
                .iter()
                .map(|part| part.replace("{0}", script))
                .collect(),
        }
    }
}

/// How a step ended, in GitHub's vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepOutcome {
    Success,
    Failure,
    /// Its `if:` said no.
    Skipped,
    /// The job was canceled before or while it ran.
    Cancelled,
}

impl StepOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What one step left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    /// 1-based, in the order the workflow lists them.
    pub number: usize,
    pub name: String,
    /// What happened to the step itself.
    pub outcome: StepOutcome,
    /// What it counts as for the job: a failure under `continue-on-error` is
    /// a success here.
    pub conclusion: StepOutcome,
    pub exit_code: Option<i32>,
    /// Masked. Includes the step's summary, if it wrote one.
    pub log: String,
    pub started_at: Option<SystemTime>,
    pub finished_at: Option<SystemTime>,
    /// What the step wrote to `$GITHUB_OUTPUT` — unmasked, because a later
    /// step reads it as written; it leaves the job only through the job's own
    /// `outputs:`, which are masked.
    pub outputs: BTreeMap<String, String>,
}

/// What a whole job of steps left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepsResult {
    /// `0` when every step concluded in success or was skipped; otherwise the
    /// exit code of the first step that failed the job (`-1` when it never got
    /// one — a timeout, or a step that could not be started).
    pub exit_code: i32,
    /// Every step's log under a header naming it, capped to the job log size.
    pub log: String,
    pub steps: Vec<StepResult>,
    /// The job's `outputs:`, resolved after its last step and masked. Empty
    /// when the job declared none — or when they could not be produced, in
    /// which case the job failed saying why.
    pub outputs: BTreeMap<String, String>,
    pub taken: TakenActions,
}

/// One job a job `needs:`, as its steps see it: `needs.<id>.result` and
/// `needs.<id>.outputs.<name>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NeededJob {
    /// `success`, `failure`, `cancelled` or `skipped`.
    pub result: String,
    #[serde(default)]
    pub outputs: BTreeMap<String, String>,
}

impl NeededJob {
    /// The output `name`; one the job did not leave is empty.
    fn output(&self, name: &str) -> &str {
        named(&self.outputs, name).map_or("", String::as_str)
    }

    fn was_skipped(&self) -> bool {
        self.result == "skipped"
    }
}

/// A piece of what `on.workflow_call.outputs` says an output of a call is.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallText {
    Text(String),
    /// `jobs.<job>.outputs.<name>`, the job by its name in the pipeline.
    Output {
        job: String,
        name: String,
    },
    /// `jobs.<job>.result`.
    Result(String),
    /// `jobs.<call>.outputs.<name>` of a call that workflow makes itself: what its
    /// own file says of it, and nothing where that call was skipped.
    Call {
        call: String,
        pieces: Vec<CallText>,
    },
}

/// The outputs of one call of a reusable workflow, by name.
pub type CallOutputs = BTreeMap<String, Vec<CallText>>;

/// The calls of reusable workflows among the jobs a job needs, by the alias its
/// expressions name them with. No row of the pipeline is a call: what one left is
/// made of what the jobs it brought left, once they have ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct NeededCalls(pub BTreeMap<String, CallOutputs>);

/// What [`NeededCalls::reads`] puts before the name of a job; no alias has it.
const OF_A_CALL: char = '\0';

impl CallText {
    /// Every one of `pieces`, and what the calls among them are made of.
    pub fn all_of(pieces: &[Self]) -> Vec<&Self> {
        let mut all = pieces.iter().collect::<Vec<_>>();
        let mut next = 0;
        while let Some(piece) = all.get(next) {
            if let Self::Call { pieces, .. } = piece {
                all.extend(pieces);
            }
            next += 1;
        }
        all
    }

    /// The job, or the call, this piece reads.
    pub fn job(&self) -> Option<&str> {
        match self {
            Self::Text(_) => None,
            Self::Output { job, .. } | Self::Result(job) | Self::Call { call: job, .. } => {
                Some(job)
            }
        }
    }

    fn rename_jobs(&mut self, rename: &dyn Fn(&str) -> String) {
        match self {
            Self::Text(_) => {}
            Self::Output { job, .. } | Self::Result(job) => *job = rename(job),
            Self::Call { call, pieces } => {
                *call = rename(call);
                for piece in pieces {
                    piece.rename_jobs(rename);
                }
            }
        }
    }

    /// Put what the piece came to after `out`, up to `room` bytes in all; `None`
    /// where there is no room.
    fn write<'a>(
        &'a self,
        of: &dyn Fn(&str) -> Option<&'a NeededJob>,
        room: usize,
        out: &mut String,
    ) -> Option<()> {
        let text = match self {
            Self::Text(text) => text.as_str(),
            Self::Output { job, name } => of(job).map_or("", |job| job.output(name)),
            Self::Result(job) => of(job).map_or("", |job| job.result.as_str()),
            Self::Call { call, pieces } => {
                if of(call).is_some_and(NeededJob::was_skipped) {
                    return Some(());
                }
                return pieces
                    .iter()
                    .try_for_each(|piece| piece.write(of, room, out));
            }
        };
        (out.len() + text.len() <= room).then(|| out.push_str(text))
    }
}

impl NeededCalls {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Give every job the name `rename` makes of its own.
    pub fn rename_jobs(&mut self, rename: impl Fn(&str) -> String) {
        for piece in self.0.values_mut().flat_map(BTreeMap::values_mut).flatten() {
            piece.rename_jobs(&rename);
        }
    }

    /// `needs`, and with them every job [`Self::fill`] reads.
    pub fn reads(&self, needs: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut read = needs.clone();
        for pieces in self.0.values().flat_map(BTreeMap::values) {
            for job in CallText::all_of(pieces)
                .into_iter()
                .filter_map(CallText::job)
            {
                read.insert(format!("{OF_A_CALL}{job}"), job.to_owned());
            }
        }
        read
    }

    /// Put the outputs of each call into `needed`, what the jobs of
    /// [`Self::reads`] left, and leave only the jobs the job needs in it. A call
    /// that was skipped left nothing, as a job that was. `Err` when those of a call
    /// are more than a job may leave.
    pub fn fill(
        &self,
        mut needed: BTreeMap<String, NeededJob>,
    ) -> Result<BTreeMap<String, NeededJob>, String> {
        let of = |job: &str| needed.get(&format!("{OF_A_CALL}{job}"));
        let mut left = BTreeMap::new();
        for (alias, outputs) in &self.0 {
            if needed.get(alias).is_some_and(NeededJob::was_skipped) {
                continue;
            }
            let mut room = MAX_JOB_OUTPUT_BYTES;
            let mut filled = BTreeMap::new();
            for (output, pieces) in outputs {
                let mut value = String::new();
                // The name counts, as it does for an output of a job.
                let rest = room.checked_sub(output.len()).and_then(|room| {
                    let mut pieces = pieces.iter();
                    pieces.try_for_each(|piece| piece.write(&of, room, &mut value))?;
                    Some(room - value.len())
                });
                room = rest.ok_or_else(|| {
                    format!(
                        "the outputs of `{alias}`, a call of a reusable workflow, pass \
                         {MAX_JOB_OUTPUT_BYTES} bytes at `{output}`, the most a job may leave"
                    )
                })?;
                filled.insert(output.clone(), value);
            }
            left.insert(alias, filled);
        }
        for (alias, outputs) in left {
            if let Some(call) = needed.get_mut(alias) {
                call.outputs = outputs;
            }
        }
        needed.retain(|alias, _| !alias.starts_with(OF_A_CALL));
        Ok(needed)
    }
}

/// The largest total of `$GITHUB_OUTPUT` values one job may write, and of its
/// own `outputs:` — GitHub's 1 MiB.
pub const MAX_JOB_OUTPUT_BYTES: usize = 1024 * 1024;

/// A context only a runner has, between two steps: what the earlier steps of
/// the job left, and what the jobs it needs left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeKey {
    /// `steps.<id>.outputs.<name>`
    StepOutput { step: String, name: String },
    /// `steps.<id>.outcome`
    StepOutcome(String),
    /// `steps.<id>.conclusion`
    StepConclusion(String),
    /// `needs.<job>.outputs.<name>`
    NeedsOutput { job: String, name: String },
    /// `needs.<job>.result`
    NeedsResult(String),
}

/// A step id, an output name or a job id as GitHub accepts them: a letter or
/// `_`, then letters, digits, `-` and `_`.
pub fn valid_runtime_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

impl RuntimeKey {
    /// Read one `${{ … }}` key, or `None` when it is not a runtime context.
    pub fn parse(key: &str) -> Option<Self> {
        let parts = key.split('.').collect::<Vec<_>>();
        let named = |names: &[&str]| names.iter().all(|name| valid_runtime_name(name));
        match parts.as_slice() {
            ["steps", step, "outputs", name] if named(&[step, name]) => Some(Self::StepOutput {
                step: step.to_string(),
                name: name.to_string(),
            }),
            ["steps", step, "outcome"] if named(&[step]) => {
                Some(Self::StepOutcome(step.to_string()))
            }
            ["steps", step, "conclusion"] if named(&[step]) => {
                Some(Self::StepConclusion(step.to_string()))
            }
            ["needs", job, "outputs", name] if named(&[job, name]) => Some(Self::NeedsOutput {
                job: job.to_string(),
                name: name.to_string(),
            }),
            ["needs", job, "result"] if named(&[job]) => Some(Self::NeedsResult(job.to_string())),
            _ => None,
        }
    }
}

/// Whether `text` reads what a step or a needed job left. An `outcome`, a
/// `conclusion` and a `result` are not that: the engine writes those words
/// itself.
pub fn takes_an_output(text: &str) -> bool {
    let mut rest = text;
    while let Some(open) = rest.find("${{") {
        let after = &rest[open + 3..];
        let Some(close) = end_of_expression(after) else {
            return false;
        };
        if matches!(
            RuntimeKey::parse(after[..close].trim()),
            Some(RuntimeKey::StepOutput { .. } | RuntimeKey::NeedsOutput { .. })
        ) {
            return true;
        }
        rest = &after[close + 2..];
    }
    false
}

/// What an earlier step of the job left, by its id.
#[derive(Debug, Clone)]
struct StepState {
    outcome: StepOutcome,
    conclusion: StepOutcome,
    outputs: BTreeMap<String, String>,
}

/// The most text the expressions of one step may put into its script and its
/// fields, and the most they may into the variables it is given.
pub const MAX_READ_INTO_STEP: usize = 16 * 1024 * 1024;

/// What is left of [`MAX_READ_INTO_STEP`]. An output has up to a megabyte and
/// its expression twenty letters, so a value is counted before it is written.
/// Past the limit nothing more is, and [`Room::refusal`] says why.
#[derive(Debug)]
struct Room {
    left: std::sync::atomic::AtomicUsize,
    refused: std::sync::OnceLock<String>,
}

impl Room {
    fn new() -> Self {
        Self {
            left: std::sync::atomic::AtomicUsize::new(MAX_READ_INTO_STEP),
            refused: std::sync::OnceLock::new(),
        }
    }

    /// Whether the `bytes` that `expression` read may be written; they are
    /// counted then.
    fn takes(&self, expression: &str, bytes: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.refused.get().is_some() {
            return false;
        }
        // One step is prepared by one task.
        let left = self.left.load(Relaxed);
        if let Some(rest) = left.checked_sub(bytes) {
            self.left.store(rest, Relaxed);
            return true;
        }
        let read = MAX_READ_INTO_STEP - left + bytes;
        self.refused
            .get_or_init(|| read_too_much(&format!("at `{expression}`"), read));
        false
    }

    /// `value`, that `expression` read, unless there is no room for it.
    fn admit(&self, expression: &str, value: String) -> String {
        if self.takes(expression, value.len()) {
            value
        } else {
            String::new()
        }
    }

    fn refusal(&self) -> Option<String> {
        self.refused.get().cloned()
    }
}

/// Why no runner may be handed `texts`, the ones of one step, with the outputs of
/// the jobs it `needs` in them; `None` when they read no more than
/// [`MAX_READ_INTO_STEP`]. For a runner from before that limit, which puts in
/// whatever it is handed.
pub fn reads_too_much_of_needs<'a>(
    texts: impl IntoIterator<Item = &'a str>,
    needs: &BTreeMap<String, NeededJob>,
) -> Option<String> {
    let room = Room::new();
    let runtime = RuntimeContext {
        steps: &HashMap::new(),
        needs,
        room: &room,
    };
    for text in texts {
        let mut rest = text;
        while let Some(open) = rest.find("${{") {
            let after = &rest[open + 3..];
            let Some(close) = end_of_expression(after) else {
                break;
            };
            let expression = after[..close].trim();
            if let Some(key) = RuntimeKey::parse(expression) {
                if !room.takes(expression, runtime.value(&key).len()) {
                    return room.refusal();
                }
            }
            rest = &after[close + 2..];
        }
    }
    None
}

/// What the log says of a step whose expressions read `bytes` by `place`.
fn read_too_much(place: &str, bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    format!(
        "the values its expressions read come to {}.{} MiB {place}, and may have at most {} MiB: \
         every use of an output or a variable counts. Read a long one once, into a variable of \
         the step's `env:`, or leave it in a file",
        bytes / MIB,
        bytes % MIB * 10 / MIB,
        MAX_READ_INTO_STEP / MIB
    )
}

/// `text` with each `${{ … }}` that has a `value` replaced by it, once: what it
/// became is not read again. Every other one stays as it is written.
fn replace_expressions(text: &str, value: impl Fn(&str) -> Option<String>) -> String {
    fill_in(text, value, str::to_owned)
}

/// [`replace_expressions`], with what stands between the expressions given to
/// `literal`: a value goes in as it is, whatever it spells.
fn fill_in(
    text: &str,
    value: impl Fn(&str) -> Option<String>,
    literal: impl Fn(&str) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("${{") {
        let after = &rest[open + 3..];
        let Some(close) = end_of_expression(after) else {
            break;
        };
        out.push_str(&literal(&rest[..open]));
        match value(after[..close].trim()) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[open..open + 3 + close + 2]),
        }
        rest = &after[close + 2..];
    }
    out.push_str(&literal(rest));
    out
}

/// The entry of `entries` called `name`: the one spelled so, or the one that
/// differs in case alone, as GitHub finds the outputs, the steps and the jobs.
pub fn named<'a, V: 'a>(
    entries: impl IntoIterator<Item = (&'a String, &'a V)>,
    name: &str,
) -> Option<&'a V> {
    let mut alike = None;
    for (key, value) in entries {
        if key == name {
            return Some(value);
        }
        if crate::ci_condition::same_name(key, name) {
            alike = Some(value);
        }
    }
    alike
}

/// What the runtime contexts answer at one moment of a job.
struct RuntimeContext<'a> {
    steps: &'a HashMap<String, StepState>,
    needs: &'a BTreeMap<String, NeededJob>,
    room: &'a Room,
}

impl RuntimeContext<'_> {
    fn value(&self, key: &RuntimeKey) -> String {
        let step = |id: &str| named(self.steps, id);
        let needed = |job: &str| named(self.needs, job);
        match key {
            RuntimeKey::StepOutput { step: id, name } => step(id)
                .and_then(|state| named(&state.outputs, name))
                .cloned(),
            RuntimeKey::StepOutcome(id) => step(id).map(|state| state.outcome.as_str().to_string()),
            RuntimeKey::StepConclusion(id) => {
                step(id).map(|state| state.conclusion.as_str().to_string())
            }
            RuntimeKey::NeedsOutput { job, name } => needed(job)
                .and_then(|needed| named(&needed.outputs, name))
                .cloned(),
            RuntimeKey::NeedsResult(job) => needed(job).map(|needed| needed.result.clone()),
        }
        .unwrap_or_default()
    }

    /// Replace every `${{ <runtime key> }}` in `text`, as GitHub does: the
    /// value goes in as text. Anything else between `${{` and `}}` was
    /// resolved — or refused — when the workflow was read, and is left alone.
    fn resolve(&self, text: &str) -> String {
        self.resolve_as(text, |value| value)
    }

    /// [`Self::resolve`] for a text whose `${NAME}` references are filled in
    /// afterwards ([`expand_placeholders`]): what a step or a needed job left
    /// is text, and a `${NAME}` it spells is not one of them.
    fn resolve_sealed(&self, text: &str) -> String {
        self.resolve_as(text, |value| seal_placeholders(&value))
    }

    fn resolve_as(&self, text: &str, shown: impl Fn(String) -> String) -> String {
        replace_expressions(text, |key| {
            let value = self.value(&RuntimeKey::parse(key)?);
            // Counted as long as it is, and not as what stands for a `$` in it.
            Some(shown(self.room.admit(key, value)))
        })
    }

    /// The runtime keys a step condition reads, by their spelling.
    fn condition_entries(&self) -> Vec<(String, String)> {
        let mut entries = Vec::new();
        for (id, state) in self.steps {
            entries.push((format!("steps.{id}.outcome"), state.outcome.as_str().into()));
            entries.push((
                format!("steps.{id}.conclusion"),
                state.conclusion.as_str().into(),
            ));
            for (name, value) in &state.outputs {
                entries.push((format!("steps.{id}.outputs.{name}"), value.clone()));
            }
        }
        for (job, needed) in self.needs {
            entries.push((format!("needs.{job}.result"), needed.result.clone()));
            for (name, value) in &needed.outputs {
                entries.push((format!("needs.{job}.outputs.{name}"), value.clone()));
            }
        }
        entries
    }

    /// `step` with every runtime expression in what it runs resolved. `written`
    /// are the variables the steps before it wrote, the last one last. Beside it
    /// is why it cannot run, if it cannot.
    fn resolve_step(
        &self,
        step: &StepSpec,
        written: &[(String, String)],
    ) -> (StepSpec, Option<String>) {
        let mut refused = None;
        let values = StepValues {
            runtime: self,
            written,
        };
        let nothing = step_text::EnvReads::default();
        let reads = step.reads_env.as_ref().unwrap_or(&nothing);
        let changed = |pieces: &[TextPiece]| {
            step_text::reads_env(pieces, &|name| values.written(name).is_some())
        };
        let field = |text: &str, pieces: Option<&Vec<TextPiece>>| match pieces {
            Some(pieces) if changed(pieces) => step_text::field(pieces, &values),
            _ => self.resolve_sealed(text),
        };
        let reads_variables =
            || Shell::parse(step.shell.as_deref()).is_ok_and(|shell| shell.reads_variables());
        // `${{ inputs.x }}` in a script is a reference to `INPUT_X`, and is not what
        // a step wrote under that name.
        let covered = |name: &str| values.written(name).is_some();
        let run_is_changed = changed(&reads.run)
            || (step_text::reads_variable(&reads.run, &covered) && reads_variables());
        let mut resolved = StepSpec {
            run: if run_is_changed {
                String::new()
            } else {
                self.resolve(&step.run)
            },
            working_directory: step
                .working_directory
                .as_ref()
                .map(|directory| field(directory, Some(&reads.working_directory))),
            env: step
                .env
                .iter()
                .map(|(name, value)| (name.clone(), field(value, reads.env.get(name))))
                .collect(),
            ..step.clone()
        };
        // After its own `env:`, which must not cover them.
        if run_is_changed {
            // A shell that cannot be read is refused where the step is started.
            let reads_variables = reads_variables();
            let mut pieces = reads.run.clone();
            if reads_variables {
                for name in step_text::read_past(&mut pieces, &covered) {
                    let given = step_text::given_in(&name);
                    resolved.env.insert(given, format!("${{{name}}}"));
                }
            }
            let expressions = step_text::leave_out_unknown(&mut pieces);
            let (run, held) = step_text::script(&pieces, reads_variables, &values);
            let not_written = |expression: &str| {
                format!(
                    "`${{{{ {expression} }}}}` is not written into this script: no variable is \
                     read there, and the value could be code or end the here-document it stands \
                     in. Hand it over in the step's `env:` and read that variable"
                )
            };
            let left_out = expressions.iter().find(|(mark, _)| run.contains(*mark));
            refused = left_out.map(|(_, expression)| not_written(expression));
            for (name, value) in held {
                if run.contains(&step_text::left_out(&step_text::held_in(&name))) {
                    refused = Some(not_written(&format!("env.{name}")));
                }
                let value = seal_placeholders(&value);
                resolved.env.insert(step_text::held_in(&name), value);
            }
            resolved.run = run;
        }
        (resolved, refused)
    }
}

/// What the expressions of a step read once the steps before it ran.
struct StepValues<'a> {
    runtime: &'a RuntimeContext<'a>,
    written: &'a [(String, String)],
}

impl step_text::Values for StepValues<'_> {
    fn written(&self, name: &str) -> Option<String> {
        let last = self.written.iter().rev().find(|(key, _)| key == name)?;
        Some(last.1.clone())
    }

    fn runtime(&self, expression: &str) -> Option<String> {
        Some(self.runtime.value(&RuntimeKey::parse(expression)?))
    }

    fn has_room(&self, expression: &str, bytes: usize) -> bool {
        self.runtime.room.takes(expression, bytes)
    }
}

/// Where the steps run.
pub enum StepBackend<'a> {
    /// A process on this machine, in the workspace.
    Local,
    /// `docker exec` into the job's container, already running.
    Docker {
        program: &'a std::ffi::OsStr,
        container: &'a str,
        /// The container's own `PATH`, which `$GITHUB_PATH` entries are put in
        /// front of.
        path: String,
        home: ContainerHome,
    },
}

/// Told about each step as it starts and as it ends, so a runner can show
/// progress while the job is still running.
pub trait StepReporter {
    fn started(&mut self, number: usize) -> impl std::future::Future<Output = ()>;
    fn finished(&mut self, result: &StepResult) -> impl std::future::Future<Output = ()>;
    /// The last step has ended and the job is decided: `exit_code` and
    /// `outputs` are what [`StepsResult`] will carry. Told ahead of that step's
    /// own [`finished`](Self::finished), which may wait on a server, and of
    /// everything that is cleaned up after the steps.
    fn job_ended(&mut self, exit_code: i32, outputs: &BTreeMap<String, String>);
}

/// A reporter for a caller that only wants the result.
pub struct Silent;

impl StepReporter for Silent {
    async fn started(&mut self, _number: usize) {}
    async fn finished(&mut self, _result: &StepResult) {}
    fn job_ended(&mut self, _exit_code: i32, _outputs: &BTreeMap<String, String>) {}
}

/// Everything one job's steps run with.
pub struct StepRun<'a> {
    pub steps: &'a [StepSpec],
    /// The job's environment: the runner's own variables, the repository's
    /// secrets, the job's declared variables — and, on the host, `PATH`,
    /// `LANG` and `HOME`.
    pub job_env: &'a [(String, String)],
    /// The workspace on this machine.
    pub workspace: &'a Path,
    /// A directory on this machine for this job's step scripts and file
    /// commands; created by the caller, emptied and removed by it.
    pub temp: &'a Path,
    /// Another one for the files of the actions the job uses, by key. They are
    /// the job's from then on, and an action may write beside them.
    pub actions: &'a Path,
    /// Where those files are fetched and unpacked first. The job's container
    /// does not see it.
    pub fetched: &'a Path,
    pub backend: StepBackend<'a>,
    /// The job's secrets. With what the steps ask to be masked (`::add-mask::`)
    /// it is applied to every step log before it leaves this module.
    pub mask: &'a LogMask,
    /// How long one minute of `timeout-minutes` is: [`MINUTE`], except in a
    /// test that cannot wait for one.
    pub minute: std::time::Duration,
    /// The jobs this one `needs:`, by the id its expressions name them with.
    pub needs: &'a BTreeMap<String, NeededJob>,
    /// The job's `outputs:`, as templates over `steps.*` and `needs.*`.
    pub outputs: &'a BTreeMap<String, String>,
    /// [`JobContext::secrets`]: the names in `job_env` that are secrets, of
    /// which each step gets only its own. `None` hides none.
    pub secrets: Option<&'a BTreeSet<String>>,
    /// Where JavaScript actions' files come from, and the tool cache.
    pub support: JobSupport<'a>,
}

/// One minute of a step's `timeout-minutes`.
pub const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

/// The names a step's process gets from the runner, never from the job.
const FILE_COMMANDS: [&str; 4] = [
    "GITHUB_ENV",
    "GITHUB_PATH",
    "GITHUB_STEP_SUMMARY",
    "GITHUB_OUTPUT",
];

/// Whether `name` is one of the runner's own marks, which no workflow sets or
/// reads: the `$` of a sealed text ([`DOLLAR_PLACEHOLDER`]), what a step wrote
/// to `$GITHUB_ENV`, for a script ([`step_text::held_in`]), and what the step's
/// own `env:` covers ([`step_text::given_in`]).
pub fn is_a_mark(name: &str) -> bool {
    name == DOLLAR_PLACEHOLDER
        || name.starts_with(step_text::HELD)
        || name.starts_with(step_text::GIVEN)
}

/// Variables a `$GITHUB_ENV` line may not set: the runner's own, and the two
/// that `$GITHUB_PATH` and the runner answer for.
pub fn reserved_for_the_runner(name: &str) -> bool {
    crate::job_environment::RUNNER_OWNED_VARIABLES.contains(&name)
        || is_a_mark(name)
        || FILE_COMMANDS.contains(&name)
        || matches!(
            name,
            "PATH"
                | "HOME"
                | "GITHUB_WORKSPACE"
                | "RUNNER_TEMP"
                | "RUNNER_OS"
                | "GITHUB_ACTIONS"
                | "GITHUB_STATE"
                | "GITHUB_EVENT_PATH"
                | "GITHUB_ACTION_PATH"
                | "RUNNER_TOOL_CACHE"
        )
}

/// Parse a `$GITHUB_ENV` file: `NAME=value` lines, and the
/// `NAME<<DELIMITER` … `DELIMITER` form for a value with newlines.
pub fn parse_env_file(text: &str) -> Result<Vec<(String, String)>, String> {
    parse_file_command(text, |name| {
        if !crate::job_environment::valid_environment_name(name) {
            return Err(format!("`{name}` is not a valid variable name"));
        }
        if reserved_for_the_runner(name) {
            return Err(format!(
                "`{name}` is set by the runner and cannot be changed by a step{}",
                if name == "PATH" {
                    "; append a directory to $GITHUB_PATH instead"
                } else {
                    ""
                }
            ));
        }
        Ok(())
    })
}

/// Parse a `$GITHUB_OUTPUT` file — the format of `$GITHUB_ENV`, with GitHub's
/// rule for an output's name.
pub fn parse_output_file(text: &str) -> Result<Vec<(String, String)>, String> {
    parse_file_command(text, |name| {
        if valid_runtime_name(name) {
            Ok(())
        } else {
            Err(format!(
                "`{name}` is not a valid output name (a letter or `_`, then letters, digits, \
                 `-` and `_`)"
            ))
        }
    })
}

/// Parse a `$GITHUB_STATE` file. As on GitHub, what an action saves may have any
/// name a variable can: its later steps read it as `STATE_<name>`.
fn parse_state_file(text: &str) -> Result<Vec<(String, String)>, String> {
    parse_file_command(text, |name| {
        if crate::job_environment::names_a_variable(name) {
            Ok(())
        } else {
            Err(format!("{name:?} cannot be the name of a saved state"))
        }
    })
}

fn parse_file_command(
    text: &str,
    check: impl Fn(&str) -> Result<(), String>,
) -> Result<Vec<(String, String)>, String> {
    let mut pairs = Vec::new();
    let mut lines = text.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        let (name, value) = if let Some((name, delimiter)) = line
            .split_once("<<")
            .filter(|(name, _)| !name.contains('='))
        {
            if delimiter.is_empty() {
                return Err(format!("line {}: `{name}<<` names no delimiter", index + 1));
            }
            let mut value = Vec::new();
            let mut closed = false;
            for (_, line) in lines.by_ref() {
                if line == delimiter {
                    closed = true;
                    break;
                }
                value.push(line);
            }
            if !closed {
                return Err(format!(
                    "line {}: the value of `{name}` is never closed by `{delimiter}`",
                    index + 1
                ));
            }
            (name.to_string(), value.join("\n"))
        } else if let Some((name, value)) = line.split_once('=') {
            (name.to_string(), value.to_string())
        } else {
            return Err(format!(
                "line {}: expected `NAME=value` or `NAME<<DELIMITER`",
                index + 1
            ));
        };
        check(&name).map_err(|reason| format!("line {}: {reason}", index + 1))?;
        pairs.push((name, value));
    }
    Ok(pairs)
}

/// The `github.*` and `env.*` a step condition reads, from the environment its
/// process would get.
///
/// `github.*` comes from the runner's own `CI_*` variables — the same values
/// the translation-time context gives a job condition — and `env.*` from every
/// variable that is not the runner's.
pub fn step_condition_context(env: &[(String, String)]) -> HashMap<String, String> {
    let value = |name: &str| {
        env.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    };
    let ref_name = value("CI_REF");
    let short_ref = crate::ci_condition::ref_name_short(&ref_name).to_string();
    let runner_os = env
        .iter()
        .rev()
        .find(|(key, _)| key == "RUNNER_OS")
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| host_runner_os().to_string());
    let mut context = HashMap::from([
        ("github.ref".to_string(), ref_name.clone()),
        ("github.ref_name".to_string(), short_ref),
        ("github.event_name".to_string(), value("CI_EVENT")),
        ("github.sha".to_string(), value("CI_SHA")),
        ("github.repository".to_string(), value("CI_REPOSITORY")),
        (
            "github.repository_owner".to_string(),
            value("CI_REPOSITORY_OWNER"),
        ),
        (
            "github.event.schedule".to_string(),
            value("CI_EVENT_SCHEDULE"),
        ),
        ("github.head_ref".to_string(), value("CI_HEAD_REF")),
        ("github.base_ref".to_string(), value("CI_BASE_REF")),
        ("runner.os".to_string(), runner_os),
    ]);
    crate::event_context::insert_step_condition_entries(&mut context, env);
    for (name, value) in env {
        if !reserved_for_the_runner(name) && !matches!(name.as_str(), "LANG") {
            context.insert(format!("env.{name}"), value.clone());
        }
    }
    context
}

/// Read a file command a step wrote: a regular file no larger than a step may
/// write, or nothing when the step removed it.
fn read_file_command(temp: &Directory, file: &str, name: &str) -> Result<String, String> {
    let bytes = temp
        .read(file, MAX_FILE_COMMAND_BYTES)
        .map_err(|error| format!("${name} could not be read from `{file}`: {error}"))?
        .unwrap_or_default();
    String::from_utf8(bytes).map_err(|_| format!("${name} is not UTF-8"))
}

/// Make a file of the step in the job's directory, which none of its earlier
/// steps may have put there.
fn make_step_file(temp: &Directory, file: &str, contents: &[u8]) -> Result<(), String> {
    temp.create(file, contents).map_err(|error| {
        let error = match error.kind() {
            std::io::ErrorKind::AlreadyExists => {
                "the job has left something by that name in $RUNNER_TEMP".to_string()
            }
            _ => error.to_string(),
        };
        format!("[plombir-git-runner] the step's file `{file}` could not be made: {error}\n")
    })
}

/// Paths a step's process sees: the host path for a local step, the mount
/// point for a containerised one.
struct StepPaths {
    script: String,
    env: String,
    path: String,
    summary: String,
    output: String,
    state: String,
    workspace: String,
    temp: String,
    actions: String,
}

/// Where a step runs: `(in the action's directory, relative path)`, refused
/// when it would leave the workspace. A composite action's step may start its
/// `working-directory` with [`ACTION_PATH_PLACEHOLDER`] —
/// `${{ github.action_path }}` — and then runs in the action's files; any
/// other one is inside the `workspace`, relative to it or by its whole path.
///
/// No shell reads this field: the directory goes to the process as it is. So
/// each `${NAME}` the translation wrote in it — `${{ matrix.dir }}`,
/// `${{ inputs.dir }}`, `${{ github.ref_name }}` — is replaced here from
/// `placeholders`, as in `env:` values, and the value it became is what has to
/// stay inside: a matrix entry or a dispatch form can say `../..`.
fn step_working_directory(
    step: &StepSpec,
    placeholders: &BTreeMap<String, String>,
    workspace: &str,
) -> Result<(bool, Option<String>), String> {
    let Some(declared) = step.working_directory.as_deref() else {
        return Ok((false, None));
    };
    let room = Room::new();
    let expand = |text: &str| {
        let expanded = expand_placeholders(text, placeholders, &room);
        room.refusal().map_or(Ok(expanded), Err)
    };
    let Some(rest) = declared.strip_prefix(ACTION_PATH_PLACEHOLDER) else {
        let expanded = expand(declared)?;
        // `$GITHUB_WORKSPACE/dist`, as a step writes a directory down.
        let inside = Path::new(&expanded)
            .strip_prefix(workspace)
            .map(|inside| inside.to_string_lossy().into_owned())
            .unwrap_or(expanded);
        return working_directory(&inside).map(|()| (false, Some(inside)));
    };
    if step.action.is_none() {
        return Err(format!(
            "working-directory `{declared}` names an action's directory, and this step is not \
             an action's"
        ));
    }
    let expanded = expand(rest)?;
    let rest = expanded.trim_start_matches('/');
    if rest.is_empty() {
        return Ok((true, None));
    }
    working_directory(rest)
        .map(|()| (true, Some(rest.to_string())))
        .map_err(|_| {
            format!(
                "working-directory `{ACTION_PATH_PLACEHOLDER}/{rest}` must stay inside the \
                 action's files"
            )
        })
}

/// Refuse a directory that is not relative to where the step starts, or that
/// climbs out of it.
fn working_directory(declared: &str) -> Result<(), String> {
    let path = Path::new(declared);
    if path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(format!(
            "working-directory `{declared}` must stay inside the workspace"
        ));
    }
    Ok(())
}

/// Run every step of a job and report each one as it goes.
pub async fn run_steps(run: &StepRun<'_>, reporter: &mut impl StepReporter) -> StepsResult {
    let mut results = Vec::with_capacity(run.steps.len());
    let mut status = StepStatus::default();
    let mut exit_code = 0;
    // What earlier steps left: `$GITHUB_ENV` pairs in the order they were
    // written, and `$GITHUB_PATH` entries newest first.
    let mut carried_env: Vec<(String, String)> = Vec::new();
    let mut carried_path: Vec<String> = Vec::new();
    // What each step with an `id:` left, for `steps.<id>.*`.
    let mut states: HashMap<String, StepState> = HashMap::new();
    // `$GITHUB_OUTPUT` bytes written so far, against the job's 1 MiB.
    let mut output_bytes = 0usize;
    // What each use of a JavaScript action left in `$GITHUB_STATE`, for its
    // later steps (`ActionStep::state`).
    let mut action_states: HashMap<String, Vec<(String, String)>> = HashMap::new();
    // The actions whose files the job has been given. What is in their
    // directory does not tell: the job writes there too.
    let mut in_place: BTreeSet<String> = BTreeSet::new();
    let mut built_in = BuiltInRun::default();
    let live = run.support.live.cloned();
    let live = live.unwrap_or_else(|| LiveOutput::channel().0);
    let printed = live.printed();
    let uncut = run.support.uncut.cloned();
    let uncut = uncut.unwrap_or_else(|| Uncut::of_variables(run.job_env));
    printed.steps_begin(run.mask.clone(), uncut);
    let event_bytes = match run.support.event {
        Some(payload) => serde_json::to_vec_pretty(payload).unwrap_or_else(|_| b"{}".to_vec()),
        None => b"{}".to_vec(),
    };
    if let Err(error) =
        Directory::open(run.temp).and_then(|temp| temp.create(EVENT_FILE, &event_bytes))
    {
        let log = format!(
            "[plombir-git-runner] could not write the job's event file `{EVENT_FILE}`: {error}\n"
        );
        live.say(&log);
        reporter.job_ended(-1, &BTreeMap::new());
        return StepsResult {
            exit_code: -1,
            log,
            steps: Vec::new(),
            outputs: BTreeMap::new(),
            taken: TakenActions::default(),
        };
    }

    for (index, declared) in run.steps.iter().enumerate() {
        let number = index + 1;
        built_in
            .reach(run, index, &mut states, &carried_env, &carried_path, status)
            .await;
        if built_in.failed && !status.failed {
            status.failed = true;
            exit_code = -1;
        }
        let room = Room::new();
        let runtime = RuntimeContext {
            steps: &states,
            needs: run.needs,
            room: &room,
        };
        let (resolved, refused) = runtime.resolve_step(declared, &carried_env);
        let step = &resolved;
        let state = step
            .action
            .as_ref()
            .and_then(|action| action_states.get(&action.state))
            .cloned()
            .unwrap_or_default();
        let environment = step_environment(run, step, &carried_env, &carried_path, number, &state);
        // It fails where it would have run: an `if:` may say it does not.
        let refused = refused
            .or_else(|| room.refusal())
            .or_else(|| environment.refused.clone());
        let condition = step.condition.as_deref().unwrap_or("success()");
        let mut context = step_condition_context(&environment.env);
        context.extend(runtime.condition_entries());
        let runs = match eval_step_condition_async(condition, &context, status, run.workspace).await
        {
            // An `if:` that read a variable that was left out has no answer.
            Ok(runs) => runs || environment.refused.is_some() && condition.contains("env."),
            Err(error) => {
                let mut log =
                    format!("[plombir-git-runner] the step's if: could not be read: {error:#}\n");
                let conclusion =
                    step_conclusion(StepOutcome::Failure, step.continue_on_error, &mut log);
                let result = StepResult {
                    number,
                    name: step.name.clone(),
                    outcome: StepOutcome::Failure,
                    conclusion,
                    exit_code: None,
                    log,
                    started_at: None,
                    finished_at: None,
                    outputs: BTreeMap::new(),
                };
                if conclusion == StepOutcome::Failure {
                    status.failed = true;
                    if exit_code == 0 {
                        exit_code = -1;
                    }
                }
                remember(&mut states, step, &result);
                tell_if_last(
                    run,
                    number,
                    &states,
                    &carried_env,
                    &printed,
                    exit_code,
                    reporter,
                );
                reporter.finished(&result).await;
                live.say(&under_its_heading(&result, run.steps.len()));
                results.push(result);
                printed.step_ended(combined_log(&results, run.steps.len(), &printed));
                continue;
            }
        };
        if !runs {
            let result = StepResult {
                number,
                name: step.name.clone(),
                outcome: StepOutcome::Skipped,
                conclusion: StepOutcome::Skipped,
                exit_code: None,
                log: String::new(),
                started_at: None,
                finished_at: None,
                outputs: BTreeMap::new(),
            };
            live.say(&under_its_heading(&result, run.steps.len()));
            remember(&mut states, step, &result);
            tell_if_last(
                run,
                number,
                &states,
                &carried_env,
                &printed,
                exit_code,
                reporter,
            );
            reporter.finished(&result).await;
            results.push(result);
            printed.step_ended(combined_log(&results, run.steps.len(), &printed));
            continue;
        }

        live.step_begins(number, step_heading(number, run.steps.len(), &step.name));
        reporter.started(number).await;
        let started_at = SystemTime::now();
        let prepared = match &step.action {
            Some(action) => materialize_action(run, action, &mut in_place).await,
            None => Ok(()),
        };
        let (code, log, commands) = match prepared {
            _ if refused.is_some() => (
                None,
                format!("[plombir-git-runner] {}\n", refused.unwrap_or_default()),
                FileCommands::default(),
            ),
            Ok(()) => execute_step(run, step, number, &environment, &live).await,
            Err(reason) => (
                None,
                format!("[plombir-git-runner] the action's files are not here: {reason}\n"),
                FileCommands::default(),
            ),
        };
        let finished_at = SystemTime::now();
        // What this step asked to be masked is hidden in all of its log, and in
        // the logs of the steps after it.
        let mask = printed.mask();

        let mut log = log;
        let mut failed = code != Some(0);
        if let Some(line) = log
            .lines()
            .find(|line| line.trim_start().starts_with("::set-output "))
            .map(str::to_string)
        {
            push_line(
                &mut log,
                &format!(
                    "[plombir-git-runner] `{}` uses the `::set-output` workflow command, which \
                     GitHub disabled; write `name=value` to $GITHUB_OUTPUT instead",
                    line.trim()
                ),
            );
            failed = true;
        }
        // What a step wrote counts however it ended, as on GitHub: a report of
        // the tests that failed is an output of the step that ran them.
        let FileCommands {
            env: written,
            path,
            summary,
            mut outputs,
            mut state,
            mut refused,
        } = commands;
        if let Some(action) = &step.action {
            action_states
                .entry(action.state.clone())
                .or_default()
                .append(&mut state);
        }
        carried_env.extend(written);
        for directory in path.into_iter().rev() {
            carried_path.insert(0, directory);
        }
        if !summary.trim().is_empty() {
            push_line(&mut log, "[plombir-git-runner] step summary:");
            log.push_str(&summary);
            if !log.ends_with('\n') {
                log.push('\n');
            }
        }
        release_forwarded_outputs(run, index, declared, &mut states, &mut output_bytes);
        if let Err(reason) = within_output_budget(&outputs, &mut output_bytes) {
            outputs.clear();
            refused.push(reason);
        }
        for reason in refused {
            push_line(
                &mut log,
                &format!("[plombir-git-runner] the step's file commands were refused: {reason}"),
            );
            failed = true;
        }
        let outcome = if failed {
            StepOutcome::Failure
        } else {
            StepOutcome::Success
        };
        let conclusion = step_conclusion(outcome, step.continue_on_error, &mut log);
        if conclusion == StepOutcome::Failure {
            status.failed = true;
            if exit_code == 0 {
                exit_code = code.filter(|code| *code != 0).unwrap_or(-1);
            }
        }
        // What the process printed is in the live view; the rest goes after it.
        let added_by_runner = log
            .strip_prefix(&printed.of_the_process())
            .map(|rest| mask_log(mask.as_ref(), rest))
            .unwrap_or_default();
        live.say(&cap_log(
            added_by_runner,
            crate::live_log::MAX_BATCH_BYTES,
            &printed.uncut(),
        ));
        let result = StepResult {
            number,
            name: step.name.clone(),
            outcome,
            conclusion,
            exit_code: code,
            log: mask_log(mask.as_ref(), &log),
            started_at: Some(started_at),
            finished_at: Some(finished_at),
            outputs,
        };
        remember(&mut states, step, &result);
        tell_if_last(
            run,
            number,
            &states,
            &carried_env,
            &printed,
            exit_code,
            reporter,
        );
        results.push(result);
        printed.step_ended(combined_log(&results, run.steps.len(), &printed));
        if let Some(result) = results.last() {
            reporter.finished(result).await;
        }
    }

    built_in
        .reach(
            run,
            run.steps.len(),
            &mut states,
            &carried_env,
            &carried_path,
            status,
        )
        .await;
    if built_in.failed && exit_code == 0 {
        exit_code = -1;
    }
    let mut log = combined_log(&results, run.steps.len(), &printed);
    let mask = printed.mask();
    for notice in &built_in.notices {
        push_line(&mut log, &mask_value(mask.as_ref(), notice));
    }
    let end = steps_end(run, &states, &carried_env, &printed, exit_code);
    if has_tail_actions(run) || run.steps.is_empty() || built_in.failed {
        reporter.job_ended(end.exit_code, &end.outputs);
    }
    if let Some(notice) = &end.notice {
        push_line(&mut log, notice);
    }
    StepsResult {
        exit_code: end.exit_code,
        log,
        steps: results,
        outputs: end.outputs,
        taken: built_in.taken,
    }
}

/// The job's [`BuiltInAction`]s, as far as its steps have got.
#[derive(Default)]
struct BuiltInRun {
    saved: std::collections::HashSet<(String, String)>,
    taken: TakenActions,
    /// What the job's log says of them, a line each.
    notices: Vec<String>,
    /// One of them could not do what the workflow asks, and the job fails as it
    /// does after a step that failed.
    failed: bool,
}

impl BuiltInRun {
    fn schedule_save(&mut self, key: &str, paths: &[String]) {
        if !self.saved.contains(&(
            key.to_owned(),
            crate::kept_files::cache_paths_version(paths),
        )) {
            self.taken.caches.push((key.to_owned(), paths.to_vec()));
        }
    }
    /// Decide the actions that stand after the first `done` steps, by what a
    /// step in their place would read, and keep in `states` what the steps after
    /// them read of them. The last one taken is the job's. One that cannot do
    /// what it is asked fails there as the action does on GitHub.
    async fn reach(
        &mut self,
        run: &StepRun<'_>,
        done: usize,
        states: &mut HashMap<String, StepState>,
        carried_env: &[(String, String)],
        carried_path: &[String],
        mut status: StepStatus,
    ) {
        let here = run
            .support
            .built_in
            .iter()
            .filter(|action| action.after == done);
        for action in here {
            let mut outputs = BTreeMap::new();
            let room = Room::new();
            let runtime = RuntimeContext {
                steps: states,
                needs: run.needs,
                room: &room,
            };
            let environment = action_environment(run, action, &runtime, carried_env, carried_path);
            let mut failure = None;
            let taken = match &action.does {
                BuiltIn::Decided { taken, .. } if action.condition.is_empty() => {
                    *taken && !status.failed
                }
                // Its `if:` would read the variables that were left out.
                _ if environment.refused.is_some() => false,
                _ => match takes(action, &runtime, &environment.env, status, run.workspace).await {
                    Ok(()) => true,
                    Err(NotTaken::Skipped(why)) => {
                        self.say(action, &why);
                        false
                    }
                    Err(NotTaken::Unreadable(why)) => {
                        failure = Some(why);
                        false
                    }
                },
            };
            // What `with:` reads: the variables a step in this place has of its
            // job and of the steps before it, and the action's own.
            let known = environment
                .env
                .iter()
                .filter(|(name, _)| {
                    environment.placeholders.contains_key(name) || action.env.contains_key(name)
                })
                .cloned()
                .collect::<Vec<_>>();
            let value = |key: &str| {
                let value = match RuntimeKey::parse(key) {
                    Some(key) => runtime.value(&key),
                    None => {
                        let name = key.strip_prefix("env.")?;
                        let found = known.iter().find(|(known, _)| known == name);
                        found.map(|(_, value)| value.clone()).unwrap_or_default()
                    }
                };
                Some(room.admit(key, value))
            };
            let filled = |template: &str| {
                fill_in(template, value, |text| {
                    expand_placeholders(text, &environment.placeholders, &room)
                })
            };
            // One a line, also in the variable a path is read from.
            let paths_of = |templates: &[String]| {
                templates
                    .iter()
                    .flat_map(|path| {
                        let path = filled(path);
                        path.lines()
                            .map(|path| path.trim().to_owned())
                            .filter(|path| !path.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            // Evaluate versioned cache templates (`runner.os`, `hashFiles(...)`,
            // `env.*`, `steps.*`, `needs.*`, `matrix.*`, `$VAR`).
            let versioned_cache = match &action.does {
                BuiltIn::CacheRestore {
                    key,
                    restore_keys,
                    paths,
                    ..
                } if taken => {
                    match eval_cache_inputs(
                        run.workspace,
                        action,
                        &runtime,
                        &environment,
                        &known,
                        &room,
                        key,
                        restore_keys,
                        paths,
                    )
                    .await
                    {
                        Ok(resolved) => Some(resolved),
                        Err(why) => {
                            failure = Some(why);
                            None
                        }
                    }
                }
                BuiltIn::CacheSave { key, paths } if taken => {
                    match eval_cache_inputs(
                        run.workspace,
                        action,
                        &runtime,
                        &environment,
                        &known,
                        &room,
                        key,
                        &[],
                        paths,
                    )
                    .await
                    {
                        Ok(resolved) => Some(resolved),
                        Err(why) => {
                            failure = Some(why);
                            None
                        }
                    }
                }
                _ => None,
            };
            // Read before anything is done with it: what is too long is not kept.
            let with = match &action.does {
                _ if !taken => None,
                BuiltIn::Cache { key, paths } => {
                    // `${INPUT_X}` in it is `${{ inputs.x }}`: the job's, whatever a
                    // step wrote under that name. The last of two is read.
                    let own = known
                        .iter()
                        .filter(|(name, _)| action.env.contains_key(name));
                    let given = environment.placeholders.iter();
                    let given = given.map(|(name, value)| (name.clone(), value.clone()));
                    let read = own.cloned().chain(given).collect::<Vec<_>>();
                    let key = fill_in(key, value, |text| {
                        room.admit("key", crate::cache_key::fill_cache_key(text, &read))
                    });
                    Some((key, paths_of(paths)))
                }
                BuiltIn::Artifact { name, paths } | BuiltIn::Upload { name, paths, .. } => {
                    Some((filled(name), paths_of(paths)))
                }
                BuiltIn::CacheRestore { .. }
                | BuiltIn::CacheSave { .. }
                | BuiltIn::Download { .. }
                | BuiltIn::Decided { .. } => None,
            };
            let wanted = match &action.does {
                BuiltIn::Download {
                    name,
                    pattern,
                    path,
                    merge,
                } if taken => {
                    // An input that comes out empty is one that is not there.
                    let given = |text: &Option<String>| {
                        let text = text.as_deref().map(&filled);
                        text.map(|text| text.trim().to_owned())
                            .filter(|text| !text.is_empty())
                    };
                    let resolved_path = filled(path).trim().to_owned();
                    Some(crate::artifact_files::Wanted {
                        name: given(name),
                        pattern: given(pattern),
                        path: if resolved_path.is_empty() {
                            ".".to_owned()
                        } else {
                            resolved_path
                        },
                        merge: *merge,
                    })
                }
                _ => None,
            };
            // A name or a key past what a step may read is none, as one past its
            // own limit is.
            if !matches!(action.does, BuiltIn::Decided { .. }) {
                let refused = environment.refused.clone().or_else(|| room.refusal());
                failure = refused.or(failure);
            }
            let with = with.filter(|_| failure.is_none());
            let wanted = wanted.filter(|_| failure.is_none());
            let versioned_cache = versioned_cache.filter(|_| failure.is_none());
            // The server refuses the same before the job starts, unless it takes a
            // step to tell.
            let usable = match (&action.does, &with, &versioned_cache) {
                (BuiltIn::Artifact { .. } | BuiltIn::Upload { .. }, Some((name, paths)), _) => {
                    check_actions_artifact(name, paths)
                }
                (BuiltIn::Cache { .. }, Some((key, paths)), _) => check_cache(key, paths),
                (
                    BuiltIn::CacheRestore { .. } | BuiltIn::CacheSave { .. },
                    _,
                    Some((key, restore_keys, paths)),
                ) => check_actions_cache(key, restore_keys, paths),
                _ => Ok(()),
            };
            let with = with.filter(|_| usable.is_ok());
            let versioned_cache = versioned_cache.filter(|_| usable.is_ok());
            failure = failure.or(usable.err());
            if let (
                BuiltIn::Upload {
                    if_no_files_found,
                    retention_days,
                    overwrite,
                    include_hidden_files,
                    ..
                },
                Some((name, paths)),
            ) = (&action.does, &with)
            {
                let request = UploadRequest {
                    name,
                    paths,
                    retention_days: *retention_days,
                    overwrite: *overwrite,
                    include_hidden_files: *include_hidden_files,
                };
                match self.upload(run, action, request, *if_no_files_found).await {
                    Ok(Some(id)) => {
                        outputs.insert("artifact-id".to_owned(), id.to_string());
                    }
                    Ok(None) => {}
                    Err(why) => failure = Some(why),
                }
            }
            if let Some(wanted) = &wanted {
                match download(run, wanted).await {
                    Ok(names) => {
                        self.say(action, &downloaded(&names));
                        let path = workspace_path(run, &wanted.path);
                        outputs.insert("download-path".to_owned(), path);
                    }
                    Err(why) => failure = Some(why),
                }
            }
            if let (
                BuiltIn::CacheRestore {
                    save_on_success,
                    fail_on_cache_miss,
                    lookup_only,
                    ..
                },
                Some((key, restore_keys, paths)),
            ) = (&action.does, versioned_cache.as_ref())
            {
                outputs.insert("cache-primary-key".to_owned(), key.clone());
                let restored = match run.support.caches {
                    Some(caches) => {
                        caches
                            .restore_versioned(key, restore_keys, paths, *lookup_only)
                            .await
                    }
                    None => Ok(None),
                };
                match restored {
                    Ok(Some(CacheRestoreOutcome {
                        exact: true,
                        matched_key,
                    })) => {
                        outputs.insert("cache-hit".to_owned(), "true".to_owned());
                        outputs.insert("cache-matched-key".to_owned(), matched_key.clone());
                        if *lookup_only {
                            self.say(
                                action,
                                &format!("found cache for key '{matched_key}' (lookup-only)"),
                            );
                        } else {
                            self.say(action, &format!("restored cache for key '{matched_key}'"));
                        }
                    }
                    Ok(Some(CacheRestoreOutcome {
                        exact: false,
                        matched_key,
                    })) => {
                        outputs.insert("cache-hit".to_owned(), "false".to_owned());
                        outputs.insert("cache-matched-key".to_owned(), matched_key.clone());
                        if *lookup_only {
                            self.say(
                                action,
                                &format!(
                                    "found cache from restore-key '{matched_key}' (lookup-only)"
                                ),
                            );
                        } else {
                            self.say(
                                action,
                                &format!("restored cache from restore-key '{matched_key}'"),
                            );
                            if *save_on_success {
                                self.schedule_save(key, paths);
                            }
                        }
                    }
                    Ok(None) => {
                        if *fail_on_cache_miss {
                            failure = Some(format!("no cache found for key '{key}'"));
                        } else {
                            self.say(action, &format!("cache miss for key '{key}'"));
                            if *save_on_success && !*lookup_only {
                                self.schedule_save(key, paths);
                            }
                        }
                    }
                    Err(reason) => {
                        if *fail_on_cache_miss {
                            failure = Some(format!("the cache was not restored: {reason}"));
                        } else {
                            self.say(action, &format!("the cache was not restored: {reason}"));
                            if *save_on_success && !*lookup_only {
                                self.schedule_save(key, paths);
                            }
                        }
                    }
                }
            }
            if let (BuiltIn::CacheSave { .. }, Some((key, _, paths))) =
                (&action.does, versioned_cache.as_ref())
            {
                let identity = (key.clone(), crate::kept_files::cache_paths_version(paths));
                let saved = if self.saved.contains(&identity) {
                    Ok(false)
                } else {
                    match run.support.caches {
                        Some(caches) => caches.save_versioned(key, paths).await,
                        None => Err("this runner saves no caches in-step".to_owned()),
                    }
                };
                match saved {
                    Ok(true) => {
                        self.taken.caches.retain(|(k, p)| {
                            k != key || crate::kept_files::cache_paths_version(p) != identity.1
                        });
                        self.saved.insert(identity);
                        self.say(action, &format!("saved cache for key '{key}'"));
                    }
                    Ok(false) => self.say(
                        action,
                        &format!("nothing to save for cache key '{key}' or already present"),
                    ),
                    Err(reason) => {
                        failure = Some(format!("the cache '{key}' was not saved: {reason}"));
                    }
                }
            }
            if let Some(reason) = &failure {
                self.say(action, &format!("failed: {reason}"));
                if !action.continue_on_error {
                    self.failed = true;
                    status.failed = true;
                }
            }
            let mut found = false;
            if let BuiltIn::Decided {
                note: Some(note), ..
            } = &action.does
            {
                self.notices
                    .push(format!("[plombir-git-runner] {}: {note}", action.uses));
            }
            match &action.does {
                _ if !taken => {}
                BuiltIn::Cache { .. } => {
                    if let Some((key, paths)) = with {
                        let restored = match run.support.caches {
                            Some(caches) => caches.restore(&key, &paths).await,
                            None => Ok(false),
                        };
                        found = restored.unwrap_or_else(|reason| {
                            self.notices.push(format!(
                                "[plombir-git-runner] {}: the cache was not restored: {reason}",
                                action.uses
                            ));
                            false
                        });
                        self.taken.cache = Some((key, paths));
                    }
                }
                BuiltIn::Artifact { .. } => {
                    self.taken.artifact = with.or(self.taken.artifact.take());
                }
                BuiltIn::CacheRestore { .. }
                | BuiltIn::CacheSave { .. }
                | BuiltIn::Upload { .. }
                | BuiltIn::Download { .. } => {}
                BuiltIn::Decided { cache, .. } => found = *cache && run.support.cache_was_there,
            }
            let Some(id) = &action.id else {
                continue;
            };
            // GitHub's action leaves none when there was no cache, and `false`
            // only for one found by `restore-keys`.
            if found {
                outputs.insert("cache-hit".to_owned(), "true".to_owned());
            }
            let outcome = if failure.is_some() {
                StepOutcome::Failure
            } else if taken {
                StepOutcome::Success
            } else {
                StepOutcome::Skipped
            };
            let conclusion = if failure.is_some() && action.continue_on_error {
                StepOutcome::Success
            } else {
                outcome
            };
            states.insert(
                id.clone(),
                StepState {
                    outcome,
                    conclusion,
                    outputs,
                },
            );
        }
    }

    /// Publish an artifact now; returns `Ok(Some(artifact_id))` when published,
    /// `Ok(None)` when no files matched under `warn`/`ignore`, or `Err(reason)`
    /// when the action failed.
    async fn upload(
        &mut self,
        run: &StepRun<'_>,
        action: &BuiltInAction,
        request: UploadRequest<'_>,
        if_no_files_found: IfNoFilesFound,
    ) -> Result<Option<i64>, String> {
        let name = request.name;
        let published = match run.support.artifacts {
            Some(artifacts) => artifacts.publish(request).await,
            None => Err("this runner publishes no artifacts".to_owned()),
        };
        match (published, if_no_files_found) {
            (Ok(Uploaded::Published { id, warning }), _) => {
                self.say(action, &format!("published the artifact '{name}'"));
                if let Some(warning) = warning {
                    self.say(action, &format!("warning: {warning}"));
                }
                Ok(Some(id))
            }
            (Ok(Uploaded::NoFiles(why)), IfNoFilesFound::Error) => Err(why),
            (Ok(Uploaded::NoFiles(why)), IfNoFilesFound::Warn) => {
                self.say(action, &format!("warning: nothing was published: {why}"));
                Ok(None)
            }
            (Ok(Uploaded::NoFiles(why)), IfNoFilesFound::Ignore) => {
                self.say(action, &format!("nothing was published: {why}"));
                Ok(None)
            }
            (Err(why), _) => Err(format!("the artifact '{name}' was not published: {why}")),
        }
    }

    /// Put what became of `action` in the job's log.
    fn say(&mut self, action: &BuiltInAction, what: &str) {
        self.notices
            .push(format!("[plombir-git-runner] {} {what}", action.uses));
    }
}

/// Have the artifacts that are `wanted` put into the workspace; returns their names.
async fn download(
    run: &StepRun<'_>,
    wanted: &crate::artifact_files::Wanted,
) -> Result<Vec<String>, String> {
    wanted.check()?;
    match run.support.artifacts {
        Some(artifacts) => artifacts.download(wanted).await,
        None => Err("this runner downloads no artifacts".to_owned()),
    }
}

/// What the log says of the artifacts `names`.
fn downloaded(names: &[String]) -> String {
    match names {
        [] => "no artifact fits; nothing was downloaded".to_owned(),
        names => format!("downloaded {}", names.join(", ")),
    }
}

/// `path` in the workspace, as a step has it.
fn workspace_path(run: &StepRun<'_>, path: &str) -> String {
    let workspace = match run.backend {
        StepBackend::Docker { .. } => Path::new(CONTAINER_WORKSPACE),
        _ => run.workspace,
    };
    let mut whole = workspace.to_path_buf();
    whole.extend(
        Path::new(path)
            .components()
            .filter(|part| matches!(part, std::path::Component::Normal(_))),
    );
    whole.to_string_lossy().into_owned()
}

/// Why a [`BuiltInAction`] is not run where it stands.
enum NotTaken {
    Skipped(String),
    /// Its `if:` has no answer, which fails a step.
    Unreadable(String),
}

/// Evaluate a step condition, offloading `hashFiles(...)` to a blocking worker
/// bounded by [`crate::packing::StopOnDrop`] when the condition calls it.
async fn eval_step_condition_async(
    condition: &str,
    context: &HashMap<String, String>,
    status: StepStatus,
    workspace: &Path,
) -> anyhow::Result<bool> {
    if !calls_hash_files(condition) {
        return evaluate_step_condition(condition, context, status);
    }
    let condition = condition.to_owned();
    let context = context.clone();
    let workspace = workspace.to_path_buf();
    let stopping = crate::packing::StopOnDrop::default();
    let stop = stopping.stop();
    crate::work_lock::run_blocking(move || {
        evaluate_step_condition_with_workspace(
            &condition,
            &context,
            status,
            Some(&workspace),
            &stop,
        )
    })
    .await
    .map_err(|error| anyhow::anyhow!("step condition task failed: {error}"))?
}

/// Resolve `key`, `restore-keys`, and `path` templates for a protocol-12
/// `actions/cache` / `actions/cache/restore` / `actions/cache/save` step,
/// supporting `${{ runner.os }}`, `${{ hashFiles(...) }}`, `${{ env.* }}`,
/// `${{ steps.* }}`, `${{ needs.* }}`, `${{ matrix.* }}`, and `$VAR` / `${VAR}`.
#[allow(clippy::too_many_arguments)]
async fn eval_cache_inputs(
    workspace: &Path,
    action: &BuiltInAction,
    runtime: &RuntimeContext<'_>,
    environment: &StepEnvironment,
    known: &[(String, String)],
    room: &Room,
    key_template: &str,
    restore_key_templates: &[String],
    path_templates: &[String],
) -> Result<(String, Vec<String>, Vec<String>), String> {
    let mut context = step_condition_context(&environment.env);
    context.extend(runtime.condition_entries());
    for (name, value) in &action.matrix {
        context.insert(format!("matrix.{name}"), value.clone());
    }
    let own = known
        .iter()
        .filter(|(name, _)| action.env.contains_key(name));
    let given = environment
        .placeholders
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()));
    let key_vars: Vec<(String, String)> = own.cloned().chain(given).collect();
    let path_placeholders = environment.placeholders.clone();

    let ws = workspace.to_path_buf();
    let key_tpl = key_template.to_owned();
    let rk_tpls = restore_key_templates.to_vec();
    let p_tpls = path_templates.to_vec();
    let stopping = crate::packing::StopOnDrop::default();
    let stop = stopping.stop();

    let (key, restore_keys, paths) = crate::work_lock::run_blocking(move || {
        let mut calls_left = crate::hash_files::MAX_HASH_CALLS_PER_STEP;
        let eval_text =
            |tpl: &str, is_key: bool, calls_left: &mut usize| -> Result<String, String> {
                let mut out = String::with_capacity(tpl.len());
                let mut rest = tpl;
                while let Some(open) = rest.find("${{") {
                    let literal = &rest[..open];
                    if !literal.is_empty() {
                        if is_key {
                            out.push_str(&crate::cache_key::fill_cache_key(literal, &key_vars));
                        } else {
                            let local_room = Room::new();
                            let expanded =
                                expand_placeholders(literal, &path_placeholders, &local_room);
                            if let Some(refused) = local_room.refusal() {
                                return Err(refused);
                            }
                            out.push_str(&expanded);
                        }
                    }
                    let after_open = &rest[open + 3..];
                    let Some(close) = end_of_expression(after_open) else {
                        return Err("unterminated `${{` expression in cache input".to_owned());
                    };
                    let expr = after_open[..close].trim();
                    let value =
                        evaluate_step_text_with_workspace(expr, &context, &ws, &stop, calls_left)
                            .map_err(|error| format!("{error:#}"))?;
                    out.push_str(&value);
                    rest = &after_open[close + 2..];
                }
                if !rest.is_empty() {
                    if is_key {
                        out.push_str(&crate::cache_key::fill_cache_key(rest, &key_vars));
                    } else {
                        let local_room = Room::new();
                        let expanded = expand_placeholders(rest, &path_placeholders, &local_room);
                        if let Some(refused) = local_room.refusal() {
                            return Err(refused);
                        }
                        out.push_str(&expanded);
                    }
                }
                Ok(out)
            };

        let key = eval_text(&key_tpl, true, &mut calls_left)?
            .trim()
            .to_owned();
        let mut restore_keys = Vec::new();
        for tpl in &rk_tpls {
            let evaluated = eval_text(tpl, true, &mut calls_left)?;
            for line in evaluated.split(['\n', '\r']) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    restore_keys.push(trimmed.to_owned());
                }
            }
        }
        let mut paths = Vec::new();
        for tpl in &p_tpls {
            let evaluated = eval_text(tpl, false, &mut calls_left)?;
            for line in evaluated.split(['\n', '\r']) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    paths.push(trimmed.to_owned());
                }
            }
        }
        Ok::<_, String>((key, restore_keys, paths))
    })
    .await
    .map_err(|error| format!("cache input evaluation task failed: {error}"))??;

    let key = room.admit("key", key);
    let restore_keys = restore_keys
        .into_iter()
        .map(|rk| room.admit("restore-keys", rk))
        .collect();
    let paths = paths.into_iter().map(|p| room.admit("path", p)).collect();
    Ok((key, restore_keys, paths))
}

/// Whether the `if:` of `action` holds where it stands.
async fn takes(
    action: &BuiltInAction,
    runtime: &RuntimeContext<'_>,
    environment: &[(String, String)],
    status: StepStatus,
    workspace: &Path,
) -> Result<(), NotTaken> {
    let condition = &action.condition;
    let mut context = step_condition_context(environment);
    context.extend(runtime.condition_entries());
    for (name, value) in &action.matrix {
        context.insert(format!("matrix.{name}"), value.clone());
    }
    match eval_step_condition_async(condition, &context, status, workspace).await {
        Ok(true) => Ok(()),
        Ok(false) if status.failed => Err(NotTaken::Skipped(
            "was skipped: a step before it failed".to_owned(),
        )),
        Ok(false) => {
            let hint = if calls_hash_files(condition) {
                None
            } else {
                crate::ci_condition::matrix_type_hint(condition, &context, |context| {
                    evaluate_step_condition(condition, context, status)
                })
            };
            let hint = hint.map_or_else(String::new, |hint| format!(". {}", hint.trim_end()));
            Err(NotTaken::Skipped(format!(
                "was skipped: its if: {condition} is false{hint}"
            )))
        }
        Err(error) => Err(NotTaken::Unreadable(format!(
            "its if: {condition} could not be read: {error:#}"
        ))),
    }
}

/// The variables a step in the place of `action` would find. The server runs
/// the action, not the workflow's code, so it reads every secret of the job.
fn action_environment(
    run: &StepRun<'_>,
    action: &BuiltInAction,
    runtime: &RuntimeContext<'_>,
    carried_env: &[(String, String)],
    carried_path: &[String],
) -> StepEnvironment {
    let mut step = StepSpec {
        name: action.uses.clone(),
        id: None,
        run: String::new(),
        shell: None,
        working_directory: None,
        env: BTreeMap::new(),
        continue_on_error: false,
        timeout_minutes: None,
        condition: Some(action.condition.clone()),
        secrets: run.secrets.cloned().unwrap_or_default(),
        action: None,
        reads_env: None,
    };
    let of_the_step = |step: &StepSpec| {
        step_environment(run, step, carried_env, carried_path, action.after + 1, &[])
    };
    let environment = of_the_step(&step);
    if action.env.is_empty() || environment.refused.is_some() {
        return environment;
    }
    // The action's own `env:` reads the job's.
    let given = environment.env.into_iter().collect::<BTreeMap<_, _>>();
    for (name, value) in &action.env {
        let value = replace_expressions(value, |key| {
            let value = match RuntimeKey::parse(key) {
                Some(key) => runtime.value(&key),
                None => given
                    .get(key.strip_prefix("env.")?)
                    .cloned()
                    .unwrap_or_default(),
            };
            Some(seal_placeholders(&runtime.room.admit(key, value)))
        });
        step.env.insert(name.clone(), value);
    }
    of_the_step(&step)
}

/// How a job is decided once every step has ended.
struct StepsEnd {
    exit_code: i32,
    outputs: BTreeMap<String, String>,
    /// Why the outputs were not kept.
    notice: Option<String>,
}

/// Resolve the job's `outputs:` from what its steps left. Past the limit none
/// are kept, and a job that was a success until then is not one.
///
/// [`ENVIRONMENT_URL`] is none of them: it takes no room from them, stays when they
/// go, and no job fails for it.
fn steps_end(
    run: &StepRun<'_>,
    states: &HashMap<String, StepState>,
    carried_env: &[(String, String)],
    printed: &Printed,
    exit_code: i32,
) -> StepsEnd {
    // `env.*` is what a step after the last one would find.
    let step = StepSpec {
        name: String::new(),
        id: None,
        run: String::new(),
        shell: None,
        working_directory: None,
        env: BTreeMap::new(),
        continue_on_error: false,
        timeout_minutes: None,
        condition: None,
        secrets: BTreeSet::new(),
        action: None,
        reads_env: None,
    };
    let environment = step_environment(run, &step, carried_env, &[], run.steps.len() + 1, &[]);
    let env = environment.env.into_iter().collect::<BTreeMap<_, _>>();
    let mask = printed.mask();
    // `None` when the text reads more than there is room for.
    let resolve = |template: &str, room: &Room| {
        let runtime = RuntimeContext {
            steps: states,
            needs: run.needs,
            room,
        };
        let resolved = replace_expressions(template, |key| {
            let value = match RuntimeKey::parse(key) {
                Some(key) => runtime.value(&key),
                None => env
                    .get(key.strip_prefix("env.")?)
                    .cloned()
                    .unwrap_or_default(),
            };
            Some(room.admit(key, value))
        });
        let refused = environment.refused.is_some() || room.refusal().is_some();
        (!refused).then(|| mask_value(mask.as_ref(), &resolved))
    };
    let url = run.outputs.get(ENVIRONMENT_URL).map(|template| {
        let url = resolve(template, &Room::new());
        // The server says why it keeps none that is too long. It may be a megabyte,
        // and nothing of it is of use.
        let url = url.map(|url| url.trim().to_owned());
        let url = url.filter(|url| url.len() <= MAX_ENVIRONMENT_URL_BYTES);
        let url = url.unwrap_or_else(|| "-".repeat(MAX_ENVIRONMENT_URL_BYTES + 1));
        (ENVIRONMENT_URL.to_owned(), url)
    });
    let room = Room::new();
    let mut outputs = BTreeMap::new();
    let mut total = 0usize;
    for (name, template) in run.outputs {
        if name == ENVIRONMENT_URL {
            continue;
        }
        let value = resolve(template, &room);
        total += name.len() + value.as_ref().map_or(0, String::len);
        let Some(value) = value.filter(|_| total <= MAX_JOB_OUTPUT_BYTES) else {
            return StepsEnd {
                exit_code: if exit_code == 0 { -1 } else { exit_code },
                outputs: url.into_iter().collect(),
                notice: Some(format!(
                    "[plombir-git-runner] the job's outputs pass {MAX_JOB_OUTPUT_BYTES} bytes at \
                     `{name}`; none of them are kept"
                )),
            };
        };
        outputs.insert(name.clone(), value);
    }
    outputs.extend(url);
    StepsEnd {
        exit_code,
        outputs,
        notice: None,
    }
}

/// Whether the job has any built-in action positioned after its last command step.
fn has_tail_actions(run: &StepRun<'_>) -> bool {
    run.support
        .built_in
        .iter()
        .any(|action| action.after >= run.steps.len())
}

/// [`StepReporter::job_ended`], when step `number` was the last one and no
/// tail built-in action remains to run after it.
fn tell_if_last(
    run: &StepRun<'_>,
    number: usize,
    states: &HashMap<String, StepState>,
    carried_env: &[(String, String)],
    printed: &Printed,
    exit_code: i32,
    reporter: &mut impl StepReporter,
) {
    if number == run.steps.len() && !has_tail_actions(run) {
        let end = steps_end(run, states, carried_env, printed, exit_code);
        reporter.job_ended(end.exit_code, &end.outputs);
    }
}

fn step_conclusion(outcome: StepOutcome, continue_on_error: bool, log: &mut String) -> StepOutcome {
    if outcome == StepOutcome::Failure && continue_on_error {
        push_line(
            log,
            "[plombir-git-runner] the step failed; continue-on-error lets the job go on",
        );
        StepOutcome::Success
    } else {
        outcome
    }
}

/// Keep what a step with an `id:` left, for the steps after it.
fn remember(states: &mut HashMap<String, StepState>, step: &StepSpec, result: &StepResult) {
    if let Some(id) = &step.id {
        states.insert(
            id.clone(),
            StepState {
                outcome: result.outcome,
                conclusion: result.conclusion,
                outputs: result.outputs.clone(),
            },
        );
    }
}

/// Release outputs of earlier steps whose `.outputs.*` a synthetic
/// `Outputs of ...` step forwarded via `PLOMBIR_GIT_ACTION_OUTPUT_*` in its
/// `env:` and that no later step, job output, or built-in action reads, so
/// forwarding an action's outputs through a summary step does not count them
/// twice against [`MAX_JOB_OUTPUT_BYTES`].
///
/// Never runs after user steps; if any later expression might read outputs
/// dynamically or via wildcard, leaves all outputs untouched.
fn release_forwarded_outputs(
    run: &StepRun<'_>,
    index: usize,
    declared: &StepSpec,
    states: &mut HashMap<String, StepState>,
    output_bytes: &mut usize,
) {
    if !declared.name.starts_with("Outputs of ")
        || !declared.run.contains("PLOMBIR_GIT_ACTION_OUTPUT_")
    {
        return;
    }
    let mut forwarded = BTreeSet::new();
    for (key, value) in &declared.env {
        if key.starts_with("PLOMBIR_GIT_ACTION_OUTPUT_") {
            let _ = referenced_output_steps(value, &mut forwarded);
        }
    }
    if forwarded.is_empty() {
        return;
    }
    let mut still_needed = BTreeSet::new();
    let mut uncertain = false;
    for later in &run.steps[index + 1..] {
        uncertain |= referenced_output_steps(&later.run, &mut still_needed);
        if let Some(dir) = &later.working_directory {
            uncertain |= referenced_output_steps(dir, &mut still_needed);
        }
        for value in later.env.values() {
            uncertain |= referenced_output_steps(value, &mut still_needed);
        }
        if let Some(condition) = &later.condition {
            uncertain |= condition_reads_step_outputs(condition, &mut still_needed);
        }
    }
    for template in run.outputs.values() {
        uncertain |= referenced_output_steps(template, &mut still_needed);
    }
    for action in run.support.built_in.iter().filter(|a| a.after > index) {
        uncertain |= condition_reads_step_outputs(&action.condition, &mut still_needed);
        for value in action.env.values() {
            uncertain |= referenced_output_steps(value, &mut still_needed);
        }
        match &action.does {
            BuiltIn::Cache { key, paths } | BuiltIn::CacheSave { key, paths } => {
                uncertain |= referenced_output_steps(key, &mut still_needed);
                for path in paths {
                    uncertain |= referenced_output_steps(path, &mut still_needed);
                }
            }
            BuiltIn::CacheRestore {
                key,
                restore_keys,
                paths,
                ..
            } => {
                uncertain |= referenced_output_steps(key, &mut still_needed);
                for rk in restore_keys {
                    uncertain |= referenced_output_steps(rk, &mut still_needed);
                }
                for path in paths {
                    uncertain |= referenced_output_steps(path, &mut still_needed);
                }
            }
            BuiltIn::Artifact { name, paths } | BuiltIn::Upload { name, paths, .. } => {
                uncertain |= referenced_output_steps(name, &mut still_needed);
                for path in paths {
                    uncertain |= referenced_output_steps(path, &mut still_needed);
                }
            }
            BuiltIn::Download {
                name,
                pattern,
                path,
                ..
            } => {
                if let Some(name) = name {
                    uncertain |= referenced_output_steps(name, &mut still_needed);
                }
                if let Some(pattern) = pattern {
                    uncertain |= referenced_output_steps(pattern, &mut still_needed);
                }
                uncertain |= referenced_output_steps(path, &mut still_needed);
            }
            BuiltIn::Decided { .. } => {}
        }
    }
    if uncertain {
        return;
    }
    for src in forwarded {
        if still_needed.contains(&src)
            || declared
                .id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(&src))
        {
            continue;
        }
        if let Some((_, state)) = states
            .iter_mut()
            .find(|(id, _)| id.eq_ignore_ascii_case(&src))
        {
            let freed: usize = state
                .outputs
                .iter()
                .map(|(name, value)| name.len() + value.len())
                .sum();
            state.outputs.clear();
            *output_bytes = output_bytes.saturating_sub(freed);
        }
    }
}

/// Collect lowercased step ids whose outputs `text` may read via `${{ ... }}`.
/// Returns `true` when uncertain (unclosed expression, wildcard, or dynamic
/// indexing), instructing the caller not to release any outputs.
fn referenced_output_steps(text: &str, ids: &mut BTreeSet<String>) -> bool {
    let mut uncertain = false;
    let mut rest = text;
    while let Some(open) = rest.find("${{") {
        let after = &rest[open + 3..];
        let Some(close) = end_of_expression(after) else {
            return true;
        };
        let body = after[..close].trim();
        uncertain |= condition_reads_step_outputs(body, ids);
        rest = &after[close + 2..];
    }
    uncertain
}

/// Collect lowercased step ids whose outputs `condition` may read, including
/// `steps.<id>.outputs.<name>`, `steps.<id>.outputs.*`, `steps.<id>.outputs`,
/// and bracket notation (`steps['id']['outputs']['k']`). Returns `true` when
/// uncertain (e.g. `steps.*`, `steps`, or dynamic `steps[expr]`).
fn condition_reads_step_outputs(condition: &str, ids: &mut BTreeSet<String>) -> bool {
    let dotted = crate::ci_condition::dotted(condition);
    let lowered = dotted.to_ascii_lowercase();
    if lowered.contains("steps[") {
        return true;
    }
    let mut uncertain = false;
    for name in crate::ci_condition::names(condition) {
        let lower = name.to_ascii_lowercase();
        let parts: Vec<&str> = lower.split('.').collect();
        if parts.first() != Some(&"steps") {
            continue;
        }
        match parts.as_slice() {
            ["steps"] | ["steps", "*", ..] => uncertain = true,
            ["steps", _, "outcome" | "conclusion"] => {}
            ["steps", step] | ["steps", step, "outputs", ..] => {
                if *step == "*" || step.is_empty() {
                    uncertain = true;
                } else {
                    ids.insert((*step).to_string());
                }
            }
            _ => uncertain = true,
        }
    }
    uncertain
}

/// Count a step's outputs against the job's budget, naming the key that
/// crosses it — an output is refused whole rather than cut, and the others of
/// its step with it. What is refused is not counted.
fn within_output_budget(
    outputs: &BTreeMap<String, String>,
    used: &mut usize,
) -> Result<(), String> {
    let mut total = *used;
    for (name, value) in outputs {
        total += name.len() + value.len();
        if total > MAX_JOB_OUTPUT_BYTES {
            return Err(format!(
                "$GITHUB_OUTPUT `{name}` takes the job's outputs past {MAX_JOB_OUTPUT_BYTES} bytes"
            ));
        }
    }
    *used = total;
    Ok(())
}

pub(crate) fn push_line(log: &mut String, line: &str) {
    if !log.is_empty() && !log.ends_with('\n') {
        log.push('\n');
    }
    log.push_str(line);
    log.push('\n');
}

/// The environment one step's process gets, lowest precedence first: the
/// job's, then what earlier steps wrote to `$GITHUB_ENV`, then the step's own
/// `env:`, then the runner's file-command paths and the `PATH` with every
/// `$GITHUB_PATH` entry in front.
///
/// A secret of the job the step does not name ([`StepSpec::secrets`]) is not
/// in it, and no `${NAME}` in it reads one.
fn step_environment(
    run: &StepRun<'_>,
    step: &StepSpec,
    carried_env: &[(String, String)],
    carried_path: &[String],
    number: usize,
    action_state: &[(String, String)],
) -> StepEnvironment {
    let room = Room::new();
    let paths = step_paths(run, number, step);
    let hidden = |name: &str| {
        run.secrets
            .is_some_and(|secrets| secrets.contains(name) && !step.secrets.contains(name))
    };
    // A job variable may read what a needed job left (`env: VERSION:
    // ${{ needs.build.outputs.version }}`); nothing else in it is a runtime
    // expression.
    let needs_only = RuntimeContext {
        steps: &HashMap::new(),
        needs: run.needs,
        room: &room,
    };
    // Only a variable the workflow declares is a template. A secret's own
    // value is data, and so is what the runner says of the event: a branch may
    // be called `${{needs.a.result}}`.
    let template = |name: &str| {
        run.secrets.is_none_or(|secrets| !secrets.contains(name)) && !reserved_for_the_runner(name)
    };
    let given: Vec<(&str, &str)> = run
        .job_env
        .iter()
        .filter(|(name, _)| !hidden(name))
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    // A job that predates scoped secrets cannot tell its secrets from its
    // variables, and keeps its values as they were: no `${NAME}` is filled in.
    let mut to_fill_in = Vec::new();
    let job_env: BTreeMap<String, String> = given
        .into_iter()
        .map(|(name, value)| {
            let value = match template(name) {
                false => value.to_string(),
                true if run.secrets.is_none() => needs_only.resolve(value),
                true => {
                    let sealed = needs_only.resolve_sealed(value);
                    let value = open_placeholders(&sealed);
                    to_fill_in.push((name.to_string(), sealed));
                    value
                }
            };
            (name.to_string(), value)
        })
        .collect();
    // What `${NAME}` in a declared value reads: what the step may see. The job's
    // own value stands for an expression, `${{ inputs.x }}` or `${{ secrets.X }}`,
    // whatever a step wrote under the name of its variable; an `env.*` a step
    // wrote is in the field already ([`StepSpec::reads_env`]).
    let mut visible = carried_env.iter().cloned().collect::<BTreeMap<_, _>>();
    visible.extend(job_env.clone());
    visible.insert(DOLLAR_PLACEHOLDER.into(), "$".into());
    visible.insert(
        "RUNNER_OS".into(),
        runner_os_for_backend(&run.backend).into(),
    );
    // A composite action's step reads its directory in `env:` as well as in
    // `run:` — `${{ github.action_path }}` became this variable.
    if let Some(action) = &step.action {
        visible.insert(
            "GITHUB_ACTION_PATH".into(),
            action_directory(action, &paths),
        );
    }
    let mut env = job_env;
    for (name, sealed) in to_fill_in {
        env.insert(name, expand_placeholders(&sealed, &visible, &room));
    }
    env.extend(carried_env.iter().cloned());
    // Step `env:` may not spoof runner-owned `CI_*` / `CI_EVENT_*` variables:
    // both step conditions (`step_condition_context`) and `github_context_variables`
    // read runner-owned values from this map.
    env.extend(
        step.env
            .iter()
            .filter(|(name, _)| {
                !crate::job_environment::RUNNER_OWNED_VARIABLES.contains(&name.as_str())
            })
            .map(|(name, value)| (name.clone(), expand_placeholders(value, &visible, &room))),
    );
    let base_path = match &run.backend {
        StepBackend::Local => env.get("PATH").cloned().unwrap_or_default(),
        StepBackend::Docker { path, .. } => path.clone(),
    };
    if !carried_path.is_empty() {
        let mut path = carried_path.join(":");
        if !base_path.is_empty() {
            path.push(':');
            path.push_str(&base_path);
        }
        env.insert("PATH".into(), path);
    } else if matches!(run.backend, StepBackend::Docker { .. }) {
        // The container keeps its own `PATH`; the host's never reaches it.
        env.remove("PATH");
    }
    env.insert("GITHUB_ENV".into(), paths.env.clone());
    env.insert("GITHUB_PATH".into(), paths.path.clone());
    env.insert("GITHUB_STEP_SUMMARY".into(), paths.summary.clone());
    env.insert("GITHUB_OUTPUT".into(), paths.output.clone());
    env.insert("GITHUB_WORKSPACE".into(), paths.workspace.clone());
    env.insert(
        "GITHUB_EVENT_PATH".into(),
        format!("{}/{EVENT_FILE}", paths.temp),
    );
    env.insert("RUNNER_TEMP".into(), paths.temp.clone());
    env.insert("GITHUB_ACTIONS".into(), "true".into());
    github_context_variables(&mut env);
    env.insert(
        "RUNNER_OS".into(),
        runner_os_for_backend(&run.backend).into(),
    );
    if run.support.tool_cache.is_some() {
        let cache = match run.backend {
            StepBackend::Local => run
                .support
                .tool_cache
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            StepBackend::Docker { .. } => CONTAINER_TOOL_CACHE.to_string(),
        };
        env.insert("RUNNER_TOOL_CACHE".into(), cache);
    }
    if let Some(action) = &step.action {
        env.insert(
            "GITHUB_ACTION_PATH".into(),
            action_directory(action, &paths),
        );
        env.insert("GITHUB_ACTION_REPOSITORY".into(), action.repository.clone());
        env.insert("GITHUB_ACTION_REF".into(), action.git_ref.clone());
        env.insert("GITHUB_STATE".into(), paths.state.clone());
        for (name, value) in action_state {
            env.insert(format!("STATE_{name}"), value.clone());
        }
    }
    if let Some(id) = &step.id {
        env.insert("GITHUB_ACTION".into(), id.clone());
    }
    StepEnvironment {
        env: env.into_iter().collect(),
        placeholders: visible,
        refused: room.refusal(),
    }
}

/// What [`step_environment`] made of one step.
struct StepEnvironment {
    /// The step's process environment.
    env: Vec<(String, String)>,
    /// What `${NAME}` in the step's declared values reads: the job's
    /// variables the step may see, what earlier steps wrote to `$GITHUB_ENV`
    /// under any other name and, in an action's step, `GITHUB_ACTION_PATH` —
    /// never the step's own `env:`.
    placeholders: BTreeMap<String, String>,
    /// Why nothing may run with it: its variables read too much.
    refused: Option<String>,
}

/// The file `$GITHUB_EVENT_PATH` names, in the job's step directory: holds the
/// JSON event payload from [`JobSupport::event`], or `{}` when no event payload
/// was supplied.
const EVENT_FILE: &str = "event.json";

/// GitHub's names for what the runner already says as `CI_*`, for the
/// actions and scripts written against them.
fn github_context_variables(env: &mut BTreeMap<String, String>) {
    for (github, ci) in [
        ("GITHUB_REPOSITORY", "CI_REPOSITORY"),
        ("GITHUB_REPOSITORY_OWNER", "CI_REPOSITORY_OWNER"),
        ("GITHUB_SHA", "CI_SHA"),
        ("GITHUB_REF", "CI_REF"),
        ("GITHUB_EVENT_NAME", "CI_EVENT"),
        ("GITHUB_RUN_ID", "CI_PIPELINE_ID"),
    ] {
        if let Some(value) = env.get(ci).cloned() {
            env.insert(github.to_string(), value);
        }
    }
    if let Some(reference) = env.get("CI_REF").cloned() {
        let name = crate::ci_condition::ref_name_short(&reference).to_string();
        env.insert("GITHUB_REF_NAME".into(), name);
    }
    env.insert(
        "RUNNER_OS".into(),
        match std::env::consts::OS {
            "macos" => "macOS",
            "windows" => "Windows",
            _ => "Linux",
        }
        .into(),
    );
    env.insert(
        "RUNNER_ARCH".into(),
        match std::env::consts::ARCH {
            "aarch64" => "ARM64",
            "arm" => "ARM",
            "x86" => "X86",
            _ => "X64",
        }
        .into(),
    );
}

/// Where an action's files are, as the step sees them.
fn action_directory(action: &ActionStep, paths: &StepPaths) -> String {
    match &action.files {
        ActionFiles::Archive { key } => format!("{}/{key}", paths.actions),
        ActionFiles::Workspace { path } => format!("{}/{path}", paths.workspace),
    }
}

/// The variable that holds one `$`: what a `$` of a text is written as when
/// the text goes where `${NAME}` references are filled in
/// ([`seal_placeholders`]).
///
/// The runner's own ([`crate::job_environment::RUNNER_OWNED_VARIABLES`]): the
/// embedded one sets it, and the server sets it in what it hands an external
/// one, last, so nothing a repository stores takes its place. A runner built
/// before it knew the name fills it in like any other variable.
pub const DOLLAR_PLACEHOLDER: &str = "PLOMBIR_GIT_DOLLAR";

/// `text` as a template that is filled in to exactly `text`, whatever
/// `${NAME}` it spells: each reference is filled in once, and what it became is
/// not read again. Every `$` is written this way, not only one before a `{`:
/// the `{NAME}` may be the start of whatever the text is put in front of.
///
/// For a value that is data — typed into a dispatch form, left by a job — on
/// its way into a field the workflow's own references are filled in.
pub fn seal_placeholders(text: &str) -> String {
    text.replace('$', &format!("${{{DOLLAR_PLACEHOLDER}}}"))
}

/// The text [`seal_placeholders`] sealed, for a reader that fills nothing in: a
/// condition, a name, a path, the text of a script.
pub fn open_placeholders(sealed: &str) -> String {
    sealed.replace(&format!("${{{DOLLAR_PLACEHOLDER}}}"), "$")
}

/// Replace each `${NAME}` in `template` that `values` holds, and leave every
/// other one for the runner. A template of a megabyte may name a value of a
/// megabyte a hundred thousand times: `has_room` is asked for the bytes of each
/// before it is written, and nothing is where it says no. Whoever answers is to
/// refuse the text.
pub fn fill_placeholders(
    template: &str,
    values: &BTreeMap<String, String>,
    has_room: impl Fn(usize) -> bool,
) -> String {
    replace_placeholders(template, |name| match values.get(name) {
        Some(value) if has_room(value.len()) => value.clone(),
        Some(_) => String::new(),
        None => format!("${{{name}}}"),
    })
}

/// Replace each `${NAME}` in a declared value — what `${{ secrets.NAME }}`,
/// `${{ matrix.x }}` and `${{ inputs.x }}` became when the workflow was read —
/// with what `NAME` holds in `visible`, empty when it holds nothing: what the
/// shell did with the same text when steps were one script. Only names the
/// translation writes, `[A-Z_][A-Z0-9_]*`, are read; any other `$` is text.
fn expand_placeholders(value: &str, visible: &BTreeMap<String, String>, room: &Room) -> String {
    replace_placeholders(value, |name| {
        let value = visible.get(name).cloned().unwrap_or_default();
        // It stands for a `$` of a text that has been counted.
        if name == DOLLAR_PLACEHOLDER {
            return value;
        }
        room.admit(name, value)
    })
}

/// `value` with each `${NAME}` replaced by what `read` answers for it, in one
/// pass: an answer is never searched for references of its own.
pub fn replace_placeholders(value: &str, read: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(open) = rest.find("${") {
        let after = &rest[open + 2..];
        let name_len = after
            .bytes()
            .take_while(|byte| matches!(byte, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
            .count();
        let named = after[..name_len]
            .bytes()
            .next()
            .is_some_and(|first| !first.is_ascii_digit());
        if named && after[name_len..].starts_with('}') {
            out.push_str(&rest[..open]);
            out.push_str(&read(&after[..name_len]));
            rest = &after[name_len + 1..];
        } else {
            out.push_str(&rest[..open + 2]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn step_paths(run: &StepRun<'_>, number: usize, step: &StepSpec) -> StepPaths {
    let extension = Shell::parse(step.shell.as_deref())
        .map(|shell| shell.extension())
        .unwrap_or("sh");
    let (temp, actions, workspace) = match run.backend {
        StepBackend::Local => (
            run.temp.to_string_lossy().into_owned(),
            run.actions.to_string_lossy().into_owned(),
            run.workspace.to_string_lossy().into_owned(),
        ),
        StepBackend::Docker { .. } => (
            CONTAINER_TEMP.to_string(),
            CONTAINER_ACTIONS.to_string(),
            CONTAINER_WORKSPACE.to_string(),
        ),
    };
    StepPaths {
        script: format!("{temp}/step-{number}.{extension}"),
        env: format!("{temp}/env-{number}"),
        path: format!("{temp}/path-{number}"),
        summary: format!("{temp}/summary-{number}"),
        output: format!("{temp}/output-{number}"),
        state: format!("{temp}/state-{number}"),
        workspace,
        temp,
        actions,
    }
}

/// What a step wrote to the files it was given.
#[derive(Default)]
struct FileCommands {
    env: Vec<(String, String)>,
    path: Vec<String>,
    summary: String,
    outputs: BTreeMap<String, String>,
    /// What a JavaScript action's step wrote to `$GITHUB_STATE`.
    state: Vec<(String, String)>,
    /// Why a file of them was left out, for each that was. The others count.
    refused: Vec<String>,
}

/// Run one step to its end. Returns its exit code (`None` when it never
/// started or ran out of time), its log, and what it wrote to its file
/// commands, which is nothing for one that never started.
async fn execute_step(
    run: &StepRun<'_>,
    step: &StepSpec,
    number: usize,
    environment: &StepEnvironment,
    live: &LiveOutput,
) -> (Option<i32>, String, FileCommands) {
    let env = &environment.env;
    let shell = match Shell::parse(step.shell.as_deref()) {
        Ok(shell) => shell,
        Err(reason) => {
            return (
                None,
                format!("[plombir-git-runner] {reason}\n"),
                FileCommands::default(),
            )
        }
    };
    let paths = step_paths(run, number, step);
    let (in_action, directory) =
        match step_working_directory(step, &environment.placeholders, &paths.workspace) {
            Ok(directory) => directory,
            Err(reason) => {
                return (
                    None,
                    format!("[plombir-git-runner] {reason}\n"),
                    FileCommands::default(),
                )
            }
        };
    // Held open from here on: what the step puts in the place of its files is
    // looked at in the same directory they were made in.
    let temp = match Directory::open(run.temp) {
        Ok(temp) => temp,
        Err(error) => {
            return (
                None,
                format!(
                    "[plombir-git-runner] the job's $RUNNER_TEMP could not be opened: {error}\n"
                ),
                FileCommands::default(),
            )
        }
    };
    let extension = shell.extension();
    let runs_node = step.action.as_ref().is_some_and(ActionStep::runs_node);
    // What is left out of a script leaves one there (`step_text::left_out`), and
    // no shell reads one as it is written.
    if !runs_node && step.run.contains('\0') {
        return (
            None,
            "[plombir-git-runner] the step's script holds a NUL and is not run\n".to_string(),
            FileCommands::default(),
        );
    }
    let script = (!runs_node).then(|| (format!("step-{number}.{extension}"), step.run.as_bytes()));
    let empty = ["env", "path", "summary", "output", "state"]
        .map(|file| (format!("{file}-{number}"), b"".as_slice()));
    for (file, contents) in script.into_iter().chain(empty) {
        if let Err(reason) = make_step_file(&temp, &file, contents) {
            return (None, reason, FileCommands::default());
        }
    }
    // A JavaScript action's step is its entry file run by Node, in the
    // workspace; everything else is the step's script run by its shell.
    let argv = match &step.action {
        Some(action) if runs_node => vec![
            "node".to_string(),
            format!("{}/{}", action_directory(action, &paths), action.entry),
        ],
        _ => shell.argv(&paths.script),
    };
    // The directory the step starts in, as the step sees it: the workspace's
    // or — for a composite action's step that asked — the action's own.
    let base = match (&step.action, in_action) {
        (Some(action), true) => action_directory(action, &paths),
        _ => paths.workspace.clone(),
    };
    let start = match directory {
        Some(directory) => format!("{base}/{directory}"),
        None => base,
    };
    let timeout = step.timeout_minutes.map(|minutes| {
        run.minute
            .saturating_mul(u32::try_from(minutes).unwrap_or(u32::MAX))
    });

    let (code, log) = match &run.backend {
        StepBackend::Local => {
            let mut command = tokio::process::Command::new(&argv[0]);
            command.args(&argv[1..]).current_dir(&start).env_clear();
            for (name, value) in env {
                command.env(name, value);
            }
            let output = crate::output_ci_step_in_process_tree(&mut command, live);
            match timeout {
                // Dropping the output future kills the step's whole process
                // group, which is the timeout.
                Some(limit) => match tokio::time::timeout(limit, output).await {
                    Ok(output) => step_output(output, &command),
                    Err(_) => (None, timed_out(step, live)),
                },
                None => step_output(output.await, &command),
            }
        }
        StepBackend::Docker {
            program,
            container,
            home,
            ..
        } => {
            let workdir = start.clone();
            let pid_file = format!("{CONTAINER_TEMP}/step-{number}.pid");
            // The step writes its own process id before it becomes the shell,
            // and `docker exec` makes it the leader of its own process group,
            // so a timeout can end the step and everything it started without
            // ending the container the next steps run in.
            //
            // Node is started without that shell: some, dash for one, drop a
            // variable whose name they could not write, and an action's input may
            // be called `INPUT_NODE-VERSION`.
            let command = if runs_node {
                argv
            } else {
                let mut wrapped = vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "echo $$ > \"$0\"; exec \"$@\"".to_string(),
                    pid_file.clone(),
                ];
                wrapped.extend(argv);
                wrapped
            };
            let mut command =
                crate::docker_job::exec_command(program, container, &workdir, *home, env, &command);
            let output = crate::output_ci_step_in_process_tree(&mut command, live);
            match timeout {
                Some(limit) => match tokio::time::timeout(limit, output).await {
                    Ok(output) => step_output(output, &command),
                    Err(_) => {
                        if runs_node {
                            crate::docker_job::kill_exec_step(program, container, &paths.output)
                                .await;
                        } else {
                            crate::docker_job::kill_exec_group(program, container, &pid_file).await;
                        }
                        (None, timed_out(step, live))
                    }
                },
                None => step_output(output.await, &command),
            }
        }
    };
    let mut refused = Vec::new();
    let mut read = |file: &str, name: &str| {
        read_file_command(&temp, &format!("{file}-{number}"), name).unwrap_or_else(|reason| {
            refused.push(reason);
            String::new()
        })
    };
    let [env, path, summary, outputs, state] = [
        ("env", "GITHUB_ENV"),
        ("path", "GITHUB_PATH"),
        ("summary", "GITHUB_STEP_SUMMARY"),
        ("output", "GITHUB_OUTPUT"),
        ("state", "GITHUB_STATE"),
    ]
    .map(|(file, name)| read(file, name));
    let mut parsed = |name: &str, parsed: Result<Vec<(String, String)>, String>| {
        parsed.unwrap_or_else(|reason| {
            refused.push(format!("${name} {reason}"));
            Vec::new()
        })
    };
    let env = parsed("GITHUB_ENV", parse_env_file(&env));
    let outputs = parsed("GITHUB_OUTPUT", parse_output_file(&outputs));
    let state = parsed("GITHUB_STATE", parse_state_file(&state));
    let commands = FileCommands {
        env,
        path: path
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        summary,
        outputs: outputs.into_iter().collect(),
        state,
        refused,
    };
    let log = match &step.action {
        Some(action) if runs_node && node_missing(code, &log) => format!(
            "{log}[plombir-git-runner] this step runs a JavaScript action (runs.using: {}), and \
             there is no `node` to run it with: {}\n",
            action.using,
            match run.backend {
                StepBackend::Local => "put Node.js on this runner's PATH",
                StepBackend::Docker { .. } =>
                    "use a job image that has Node.js, or install it in a step before this one",
            }
        ),
        _ => log,
    };
    (code, log, commands)
}

/// Whether a step that was to run `node` found none: the program could not
/// be started on the host, or `docker exec` said it is not in the container.
fn node_missing(code: Option<i32>, log: &str) -> bool {
    match code {
        None => log.contains("could not be started"),
        Some(127) => true,
        Some(_) => false,
    }
}

/// Put the files of an action into the job's directory of them, once per key; a
/// `./path` action is already in the workspace.
///
/// They are unpacked where no step writes and moved from there as one directory,
/// to a name nothing has yet.
async fn materialize_action(
    run: &StepRun<'_>,
    action: &ActionStep,
    in_place: &mut BTreeSet<String>,
) -> Result<(), String> {
    match &action.files {
        ActionFiles::Workspace { path } => {
            if !valid_relative_path(path) {
                return Err(format!("`{path}` is not a directory inside the workspace"));
            }
            Ok(())
        }
        ActionFiles::Archive { key } => {
            if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(format!("`{key}` is not the key of an action's files"));
            }
            if in_place.contains(key) {
                return Ok(());
            }
            let Some(archives) = run.support.actions else {
                return Err("this runner was given no way to fetch an action's files".into());
            };
            let archive = run.fetched.join(format!("{key}.tar"));
            archives.fetch(key, &archive).await?;
            let partial = format!("{key}.partial");
            let unpacked = run.fetched.join(&partial);
            // An action's tree is megabytes of files: unpacked off the
            // runtime's workers, like every other archive a runner restores.
            let result = {
                let (archive, unpacked, key) = (archive.clone(), unpacked.clone(), key.clone());
                let (fetched, actions) = (run.fetched.to_path_buf(), run.actions.to_path_buf());
                crate::work_lock::run_blocking(move || {
                    std::fs::File::open(&archive)
                        .and_then(|file| crate::workspace_archive::unpack_into(file, &unpacked))
                        .map_err(|error| format!("could not be unpacked: {error}"))?;
                    Directory::open(&fetched)
                        .and_then(|fetched| {
                            fetched.move_to(&partial, &Directory::open(&actions)?, &key)
                        })
                        .map_err(|error| match error.kind() {
                            std::io::ErrorKind::AlreadyExists => format!(
                                "have no place: the job has left something at `{key}` in the \
                                 directory of its actions"
                            ),
                            _ => format!("could not be put at `{key}`: {error}"),
                        })
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
            };
            if let Err(error) = std::fs::remove_file(&archive) {
                tracing::warn!(%error, "could not remove a fetched action archive");
            }
            if result.is_err() {
                let _discarded = crate::job_directory::remove(&unpacked);
            }
            result.map_err(|error| format!("the action's files {error}"))?;
            in_place.insert(key.clone());
            Ok(())
        }
    }
}

/// A relative path that stays inside the directory it is joined to.
fn valid_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// The workflow command a step asks with for a value to be masked.
pub(crate) const ADD_MASK: &str = "::add-mask::";

/// Whether `line` asks for a value to be masked, or may turn out to when the rest
/// of it is there.
pub(crate) fn adds_a_mask(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with(ADD_MASK) || ADD_MASK.starts_with(line)
}

fn step_output(
    output: std::io::Result<crate::CappedJobOutput>,
    command: &tokio::process::Command,
) -> (Option<i32>, String) {
    match output {
        Ok(output) => (Some(output.status.code().unwrap_or(-1)), output.log()),
        Err(error) if error.kind() == std::io::ErrorKind::ArgumentListTooLong => (
            None,
            format!(
                "[plombir-git-runner] the step cannot be run: {}\n",
                crate::spawn_error::describe(&error, command.as_std())
            ),
        ),
        Err(error) => (
            None,
            format!("[plombir-git-runner] the step could not be started: {error}\n"),
        ),
    }
}

/// The log of a step that was stopped at its `timeout-minutes`: what it had
/// printed, and why it ends there.
fn timed_out(step: &StepSpec, live: &LiveOutput) -> String {
    let mut log = live.printed().of_the_process();
    push_line(
        &mut log,
        &format!(
            "[plombir-git-runner] the step ran out of its timeout-minutes: {} and was stopped",
            step.timeout_minutes.unwrap_or_default()
        ),
    );
    log
}

fn step_heading(number: usize, total: usize, name: &str) -> String {
    format!("▶ step {number}/{total}: {name}")
}

/// The job log: every step's log under a header naming it, so the log of a
/// stepped job reads the way the log of a single-script job always has.
///
/// Capped to [`crate::MAX_JOB_LOG_BYTES`] the way one stream is — the first
/// part and the last part kept, the middle marked — because each step's own
/// log is already kept whole beside it.
fn combined_log(results: &[StepResult], total: usize, printed: &Printed) -> String {
    let mut log = String::new();
    for result in results {
        let text = under_its_heading(result, total);
        if !log.is_empty() && !log.ends_with('\n') {
            log.push('\n');
        }
        log.push_str(&text);
    }
    cap_log(log, crate::MAX_JOB_LOG_BYTES, &printed.uncut())
}

/// The log of one step under the line that names it and says how it went.
fn under_its_heading(result: &StepResult, total: usize) -> String {
    let verdict = match (result.outcome, result.conclusion) {
        (StepOutcome::Skipped, _) => "skipped".to_string(),
        (StepOutcome::Failure, StepOutcome::Success) => "failed, continued on error".to_string(),
        (outcome, _) => match result.exit_code {
            Some(code) if outcome == StepOutcome::Failure => format!("failure (exit {code})"),
            _ => outcome.as_str().to_string(),
        },
    };
    let heading = step_heading(result.number, total, &result.name);
    format!("{heading} — {verdict}\n{}", result.log)
}

/// `log` without its middle, if it has more than `cap` bytes. The cut goes through
/// nothing of `uncut`: what is masked in the log later has to be whole there.
pub(crate) fn cap_log(log: String, cap: usize, uncut: &Uncut) -> String {
    if log.len() <= cap {
        return log;
    }
    let head_end = uncut.end_at(log.as_bytes(), floor_char_boundary(&log, cap / 4));
    let tail_start = ceil_char_boundary(&log, log.len() - (cap - cap / 4));
    let tail_start = uncut.start_at(log.as_bytes(), tail_start);
    format!(
        "{}\n[plombir-git-runner] {} bytes of the job log omitted here; each step keeps its own log whole\n{}",
        &log[..head_end],
        tail_start - head_end,
        &log[tail_start..]
    )
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// What a job of steps has beside its workspace, rather than in it. The steps
/// have three of the directories in it; what the runner keeps for itself is in
/// none of those.
struct StepsDirectory {
    /// Removed with all it holds when the job is done with it.
    own: TempGuard,
    /// The step scripts and the file commands, and `$RUNNER_TEMP`.
    temp: PathBuf,
    /// The files of the actions the job uses.
    actions: PathBuf,
    /// Where those are unpacked first, which is the runner's own.
    fetched: PathBuf,
    /// `$RUNNER_TOOL_CACHE` of a job that was given none to keep.
    tools: PathBuf,
}

impl StepsDirectory {
    /// Make the one of the job in `workspace`, in the place of what a killed
    /// runner left there.
    fn make(workspace: &Path) -> std::io::Result<Self> {
        let own = crate::job_directory::steps_beside(workspace);
        crate::job_directory::remove(&own)?;
        let own = TempGuard(own);
        let [temp, actions, fetched, tools] =
            ["temp", "actions", "fetched", "tools"].map(|name| own.0.join(name));
        std::fs::create_dir_all(&temp)?;
        std::fs::create_dir(&actions)?;
        std::fs::create_dir(&fetched)?;
        std::fs::create_dir(&tools)?;
        Ok(Self {
            own,
            temp,
            actions,
            fetched,
            tools,
        })
    }
}

/// The container a job of steps runs in, when it names an image.
pub struct StepsImage<'a> {
    /// The `docker` program both runners call.
    pub program: &'a std::ffi::OsStr,
    /// `--name`, so a timeout or a cancellation can remove it by name.
    pub name: &'a str,
    pub image: &'a str,
    pub limits: &'a crate::docker_job::JobLimits,
}

/// Removes the job's step directory when the job is done with it — including
/// when the job's future is dropped by a timeout or a cancellation.
struct TempGuard(PathBuf);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Err(error) = crate::job_directory::remove(&self.0) {
            tracing::warn!(
                path = %self.0.display(),
                %error,
                "failed to remove a job's step directory"
            );
        }
    }
}

/// Run a whole job of steps: make its step directory beside the workspace,
/// start its container when it has an image, run every step, and remove both.
///
/// Returns the job's exit code and its log, the way a single-script job's
/// execution does, so a runner settles the job the same way whichever shape
/// it had. The container is removed here on the way out; a caller whose
/// future is dropped first (a timeout, a cancellation) removes it by name, as
/// it always has.
/// What a job of steps leaves for the runner to report: its exit code and log,
/// as a single-script job's execution does, and its `outputs:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRun {
    pub exit_code: i32,
    pub log: String,
    pub outputs: BTreeMap<String, String>,
    pub taken: TakenActions,
    /// `false` while the container of the steps may still be at work: Docker did
    /// not show that it is gone.
    pub container_is_gone: bool,
}

/// The job-level half of a job of steps: what it needs and what it outputs.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobContext {
    /// The id each `needs:` entry is named by in the job's expressions → the
    /// job it is in the pipeline.
    #[serde(default)]
    pub needs: BTreeMap<String, String>,
    /// The calls among them.
    #[serde(default, skip_serializing_if = "NeededCalls::is_empty")]
    pub needed_calls: NeededCalls,
    /// The job's `outputs:`: name → template over `steps.*` / `needs.*`, with
    /// `env.*` as the workflow declares it.
    #[serde(default)]
    pub outputs: BTreeMap<String, String>,
    /// Those of them that read `env.*`, with it left for the runner: only it has
    /// what a step wrote to `$GITHUB_ENV`, or a branch by its name. A runner
    /// below [`BUILT_IN_CONDITIONS_PROTOCOL`] would take such a template for the
    /// text of the output, and gets [`Self::outputs`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_outputs: BTreeMap<String, String>,
    /// The job's `services:`, started before its first step
    /// ([`crate::ci_services`]). Absent from a job that declares none, so a row
    /// written before services existed reads the same.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<crate::ci_services::ServiceSpec>,
    /// Every secret the job names anywhere — its steps, its `env:`, its
    /// services, its container — and so all the job is handed: the server
    /// gives the job no other. Each step gets the part its
    /// [`StepSpec::secrets`] names. `None` — a job translated before secrets
    /// were scoped — is the old reading: every secret, to every step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<BTreeSet<String>>,
    /// What the job's `CI_JOB_TOKEN` may do, as `permissions:` left it — the
    /// space-separated scopes the server signs into it. `None` — a native job,
    /// or one translated before `permissions:` was read — keeps the native
    /// token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_scopes: Option<String>,
    /// The caches and the artifact whose `if:` the runner answers, in the order
    /// they stand in. Absent from a job that has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<BuiltInAction>,
    /// The job's cache and artifact beside [`Self::actions`], for the runner that
    /// decides those. Absent when they are the ones of the job's row, which are
    /// those of a runner that decides none: with [`BuiltInAction::answered_before`]
    /// among the actions the two differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_actions: Option<SettledActions>,
    /// The JSON event payload written to `$GITHUB_EVENT_PATH` (`event.json`)
    /// and projected into `CI_EVENT_*` runner-owned variables by both runners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<serde_json::Value>,
    /// Raw trigger action string (e.g. `"opened"` or
    /// `"published,created,released"`) kept for pipeline retries so a rerun
    /// selects the same workflows and exposes the same `github.event.action`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_action: Option<String>,
}

/// The name the job's `environment.url` has among its outputs: a runner of any
/// protocol resolves the one as it does the others, and none of them can be called
/// this. The server takes it out again before it keeps them.
pub const ENVIRONMENT_URL: &str = "environment.url";

/// The most bytes such an address may have.
pub const MAX_ENVIRONMENT_URL_BYTES: usize = 2048;

impl JobContext {
    /// Have the runner resolve the job's `environment.url` with its outputs.
    /// `read` keeps its `env.*`, `declared` has them as the workflow does.
    pub fn set_environment_url(&mut self, declared: String, read: String) {
        self.outputs.insert(ENVIRONMENT_URL.to_owned(), declared);
        self.env_outputs.insert(ENVIRONMENT_URL.to_owned(), read);
    }

    /// Forget it. Whether there was one.
    pub fn drop_environment_url(&mut self) -> bool {
        self.env_outputs.remove(ENVIRONMENT_URL);
        self.outputs.remove(ENVIRONMENT_URL).is_some()
    }

    /// The job's `outputs:` as a runner that reads `env.*` in them takes them.
    pub fn outputs_with_env(&self) -> BTreeMap<String, String> {
        let mut outputs = self.outputs.clone();
        outputs.extend(self.env_outputs.clone());
        outputs
    }
}

///
/// `services`, when the job declares any, are started first, on a network the
/// job's container joins; they are removed after the job's container, and the
/// job fails without running a step when one of them does not become healthy.
#[allow(clippy::too_many_arguments)]
pub async fn run_job_steps(
    steps: &[StepSpec],
    job_env: &[(String, String)],
    workspace: &Path,
    image: Option<StepsImage<'_>>,
    services: Option<crate::ci_services::ServicesRun<'_>>,
    mask: &LogMask,
    needs: &BTreeMap<String, NeededJob>,
    outputs: &BTreeMap<String, String>,
    secrets: Option<&BTreeSet<String>>,
    support: JobSupport<'_>,
    reporter: &mut impl StepReporter,
) -> JobRun {
    let failed = failed_job;
    let directory = match StepsDirectory::make(workspace) {
        Ok(directory) => directory,
        Err(error) => {
            return failed(
                -1,
                format!(
                    "[plombir-git-runner] the job's step directory `{}` could not be created: \
                     {error}",
                    crate::job_directory::steps_beside(workspace).display()
                ),
            )
        }
    };

    let support = JobSupport {
        tool_cache: support.tool_cache.or(Some(&directory.tools)),
        ..support
    };

    // What a killed runner on this machine left running — a steps container,
    // a service, a network — goes before this job adds its own.
    let docker = image.as_ref().map(|image| image.program).or_else(|| {
        services
            .as_ref()
            .filter(|services| !services.specs.is_empty())
            .map(|services| services.program)
    });
    if let Some(program) = docker {
        crate::ci_services::sweep_orphans(program).await;
    }

    // Before the job's container: it is started on the services' network.
    let services = match services.filter(|services| !services.specs.is_empty()) {
        None => None,
        Some(services) => {
            let env = with_unset_secrets(job_env, secrets);
            match crate::ci_services::start_services(&services, &env, &directory.own.0).await {
                Ok(started) => Some(started),
                Err(failed) => return failed_job(failed.exit_code, mask.mask(&failed.log)),
            }
        }
    };
    let network = services
        .as_ref()
        .map(crate::ci_services::StartedServices::network);
    let services_log = services
        .as_ref()
        .map(|started| started.log.clone())
        .unwrap_or_default();

    let Some(image) = image else {
        if let Some(live) = support.live {
            live.before_the_steps(&mask.mask(&services_log));
        }
        let result = Box::pin(run_steps(
            &StepRun {
                steps,
                job_env,
                workspace,
                temp: &directory.temp,
                actions: &directory.actions,
                fetched: &directory.fetched,
                backend: StepBackend::Local,
                mask,
                minute: MINUTE,
                needs,
                outputs,
                secrets,
                support,
            },
            reporter,
        ))
        .await;
        if let Some(services) = services {
            services.stop().await;
        }
        return JobRun {
            exit_code: result.exit_code,
            log: format!("{}{}", mask.mask(&services_log), result.log),
            outputs: result.outputs,
            taken: result.taken,
            container_is_gone: true,
        };
    };

    // Who the job runs as depends on the daemon: on a rootless one this
    // process's uid is not the workspace's owner inside the container.
    let (user, user_notice) = crate::docker_job::job_user(image.program).await;
    let user_notice = user_notice
        .map(|notice| format!("[plombir-git-runner] {notice}\n"))
        .unwrap_or_default();
    let home = support.container_home(job_env);
    let shared_env = shared_by_the_steps(job_env, secrets);
    let job = crate::docker_job::JobContainer {
        name: image.name,
        image: image.image,
        script: "",
        workspace,
        user,
        variables: &shared_env,
        limits: image.limits,
        temp: Some(&directory.temp),
        actions: Some(&directory.actions),
        network: network.as_deref(),
        tool_cache: support.tool_cache,
        proxy: None,
        home,
    };
    let container = match crate::docker_job::start_steps_container(image.program, &job).await {
        Ok(container) => container,
        Err(failed) => {
            let removed = remove_container(image.program, image.name).await;
            let container_is_gone = removed
                || !failed.may_have_started
                || everything_is_gone(image.program, image.name).await;
            if let Some(services) = services {
                services.stop().await;
            }
            return JobRun {
                exit_code: failed.exit_code,
                log: mask.mask(&format!("{services_log}{user_notice}{}", failed.log)),
                outputs: BTreeMap::new(),
                taken: TakenActions::default(),
                container_is_gone,
            };
        }
    };
    let mut log = mask.mask(&services_log);
    log.push_str(&user_notice);
    log.push_str(&container.pull_log);
    if !log.is_empty() && !log.ends_with('\n') {
        log.push('\n');
    }
    if let Some(notice) = crate::docker_job::left_out_variables_notice(job_env) {
        push_line(&mut log, &format!("[plombir-git-runner] {notice}"));
    }
    if let Some(live) = support.live {
        live.before_the_steps(&log);
    }
    let result = Box::pin(run_steps(
        &StepRun {
            steps,
            job_env,
            workspace,
            temp: &directory.temp,
            actions: &directory.actions,
            fetched: &directory.fetched,
            backend: StepBackend::Docker {
                program: image.program,
                container: image.name,
                path: container.path,
                home,
            },
            mask,
            minute: MINUTE,
            needs,
            outputs,
            secrets,
            support,
        },
        reporter,
    ))
    .await;
    let container_is_gone = remove_container(image.program, image.name).await
        || everything_is_gone(image.program, image.name).await;
    if let Some(services) = services {
        services.stop().await;
    }
    log.push_str(&result.log);
    JobRun {
        exit_code: result.exit_code,
        log,
        outputs: result.outputs,
        taken: result.taken,
        container_is_gone,
    }
}

/// `job_env` with an empty value for each secret the job names and nobody set,
/// which is what a step reads for it. The fields of a service are filled in from
/// the variables that are there, and any other `${NAME}` in them is a text.
fn with_unset_secrets(
    job_env: &[(String, String)],
    secrets: Option<&BTreeSet<String>>,
) -> Vec<(String, String)> {
    let mut env = job_env.to_vec();
    for name in secrets.into_iter().flatten() {
        if !job_env.iter().any(|(given, _)| given == name) {
            env.push((name.clone(), String::new()));
        }
    }
    env
}

/// The variables of the job's container: those every step gets. A secret is given to the
/// steps that name it ([`step_environment`]). A job that does not say which of its
/// variables are secrets keeps them all.
fn shared_by_the_steps(
    job_env: &[(String, String)],
    secrets: Option<&BTreeSet<String>>,
) -> Vec<(String, String)> {
    job_env
        .iter()
        .filter(|(name, _)| secrets.is_none_or(|secrets| !secrets.contains(name)))
        .cloned()
        .collect()
}

fn failed_job(exit_code: i32, log: String) -> JobRun {
    JobRun {
        exit_code,
        log,
        outputs: BTreeMap::new(),
        taken: TakenActions::default(),
        container_is_gone: true,
    }
}

/// `docker rm -f` a job's container, bounded: a daemon that does not answer
/// costs a pause, not the job. Whether the daemon says that it is gone.
async fn remove_container(program: &std::ffi::OsStr, name: &str) -> bool {
    let mut command = crate::docker_job::client(program);
    command
        .args(crate::ci_services::REMOVE_CONTAINERS)
        .arg(name);
    match tokio::time::timeout(std::time::Duration::from_secs(10), command.output()).await {
        Ok(Ok(output)) if output.status.success() => return true,
        Ok(Ok(output)) => {
            let said = String::from_utf8_lossy(&output.stderr);
            if said.to_ascii_lowercase().contains("no such container") {
                return true;
            }
            tracing::warn!(
                container = name,
                status = ?output.status.code(),
                stderr = %said.trim(),
                "failed to remove a job's container"
            );
        }
        Ok(Err(error)) => {
            tracing::warn!(container = name, %error, "failed to remove a job's container")
        }
        Err(_) => tracing::warn!(container = name, "`docker rm` did not answer in time"),
    }
    false
}

/// Remove what [`remove_container`] could not, with the services of the job, for as
/// long as [`crate::ci_services::remove_everything_of`] tries. Whether it is gone.
async fn everything_is_gone(program: &std::ffi::OsStr, name: &str) -> bool {
    let owner = [name.to_string()];
    match crate::ci_services::remove_everything_of(program, &owner, &[]).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(container = name, %error, "a job's container may still be at work");
            false
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Only a shell reads `${NAME}`; the last program a command line names is
    /// the one that reads the script.
    /// A directory a step wrote down whole is the same one, and no way out.
    #[test]
    fn a_working_directory_may_be_spelled_from_the_workspace_down() {
        let mut spec = step("In", "pwd");
        for (declared, expected) in [
            ("dist", Some("dist")),
            ("/work/space/dist/a", Some("dist/a")),
            ("/work/space", Some("")),
            ("/work/space/../other", None),
            ("/work/spaces", None),
            ("/work", None),
            ("/etc", None),
        ] {
            spec.working_directory = Some(declared.to_owned());
            let read = step_working_directory(&spec, &BTreeMap::new(), "/work/space");
            assert_eq!(
                read.as_ref()
                    .ok()
                    .map(|(_, directory)| directory.as_deref()),
                expected.map(Some),
                "{declared}: {read:?}"
            );
        }
    }

    #[test]
    fn a_script_of_another_language_reads_no_variables() {
        for (shell, reads) in [
            (None, true),
            (Some("bash"), true),
            (Some("sh"), true),
            (Some("/usr/bin/zsh -e {0}"), true),
            (Some("sudo -E bash {0}"), true),
            (Some("my-wrapper {0}"), true),
            (Some("python"), false),
            (Some("pwsh"), false),
            (Some("node {0}"), false),
            (Some("uv run python3.12 {0}"), false),
        ] {
            let parsed = Shell::parse(shell).unwrap();
            assert_eq!(parsed.reads_variables(), reads, "{shell:?}");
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

    fn job_env() -> Vec<(String, String)> {
        let mut env = vec![
            ("CI".to_string(), "true".to_string()),
            ("CI_REF".to_string(), "refs/heads/main".to_string()),
            ("CI_EVENT".to_string(), "push".to_string()),
            ("DEPLOY".to_string(), "staging".to_string()),
        ];
        if let Ok(path) = std::env::var("PATH") {
            env.push(("PATH".to_string(), path));
        }
        env
    }

    #[derive(Default)]
    struct Recorder {
        events: Vec<String>,
        /// Each end of the job, and how many events came before it.
        ends: Vec<(usize, i32, BTreeMap<String, String>)>,
    }

    impl StepReporter for Recorder {
        async fn started(&mut self, number: usize) {
            self.events.push(format!("start {number}"));
        }
        async fn finished(&mut self, result: &StepResult) {
            self.events.push(format!(
                "end {} {}/{}",
                result.number,
                result.outcome.as_str(),
                result.conclusion.as_str()
            ));
        }
        fn job_ended(&mut self, exit_code: i32, outputs: &BTreeMap<String, String>) {
            self.ends
                .push((self.events.len(), exit_code, outputs.clone()));
        }
    }

    async fn run(steps: &[StepSpec]) -> (StepsResult, Vec<String>, tempfile::TempDir) {
        run_with_minute(steps, MINUTE).await
    }

    async fn run_with_minute(
        steps: &[StepSpec],
        minute: std::time::Duration,
    ) -> (StepsResult, Vec<String>, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let temp = root.path().join("temp");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        let env = job_env();
        let mask = LogMask::new(&["hunter2".to_string()]);
        let mut recorder = Recorder::default();
        let result = run_steps(
            &StepRun {
                steps,
                job_env: &env,
                workspace: &workspace,
                temp: &temp,
                actions: &temp,
                fetched: &temp,
                backend: StepBackend::Local,
                mask: &mask,
                minute,
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport::default(),
            },
            &mut recorder,
        )
        .await;
        (result, recorder.events, root)
    }

    /// A value that would end the here-document it is written into stops the step
    /// by its name. So does whatever else leaves a NUL in a script.
    #[tokio::test]
    async fn a_value_that_ends_its_document_stops_the_step() {
        let text = |text: &str| TextPiece::Text(text.to_owned());
        let documents = [
            ("cat <<'END+1'\n", "\nEND+1\n", "END+1"),
            ("cat <<-'END+1'\n\t", "\n\tEND+1\n", "END+1"),
            ("echo `cat <<'EOF'\n", "\nEOF\n`\n", "EOF"),
            (
                "cat <<'EOF'\n${{ steps.s.outputs.out }}\n",
                "\nEOF\n",
                "EOF",
            ),
        ];
        for (open, close, delimiter) in documents {
            for (value, runs) in [(delimiter, false), ("fine", true)] {
                let mut first = step(
                    "First",
                    "echo FLAG=1 >> \"$GITHUB_ENV\"\necho out=ok >> \"$GITHUB_OUTPUT\"",
                );
                first.id = Some("s".into());
                let mut second = step("Second", "exit 9");
                let mut pieces = vec![
                    text("echo started "),
                    TextPiece::Env {
                        name: "FLAG".into(),
                        declared: Vec::new(),
                    },
                    text("\n"),
                ];
                match open.split_once("${{ steps.s.outputs.out }}") {
                    Some((before, after)) => pieces.extend([
                        text(before),
                        TextPiece::Runtime("steps.s.outputs.out".into()),
                        text(after),
                    ]),
                    None => pieces.push(text(open)),
                }
                pieces.push(TextPiece::Variable {
                    name: "INPUT_BODY".into(),
                    expression: "inputs.body".into(),
                    value: Some(value.into()),
                });
                pieces.push(text(close));
                second.reads_env = Some(EnvReads {
                    run: pieces,
                    ..EnvReads::default()
                });
                let (result, _, _root) = run(&[first, second]).await;
                let ran = &result.steps[1];
                let case = format!("{open:?} {value}: {:?}", ran.log);
                assert_eq!(ran.exit_code, runs.then_some(0), "{case}");
                assert_eq!(ran.log.contains("started 1"), runs, "{case}");
                assert_eq!(
                    ran.log.lines().any(|line| line.trim() == "fine"),
                    runs,
                    "{case}"
                );
                assert_ne!(
                    ran.log
                        .contains("`${{ inputs.body }}` is not written into this script"),
                    runs,
                    "{case}"
                );
                assert!(!ran.log.contains('\0'), "{case}");
            }
        }

        let (result, _, _root) = run(&[step("Nul", "echo started\necho a\0b")]).await;
        let ran = &result.steps[0];
        assert_eq!(ran.exit_code, None, "{:?}", ran.log);
        assert!(!ran.log.contains("started"), "{:?}", ran.log);
        assert!(ran.log.contains("holds a NUL"), "{:?}", ran.log);
    }

    /// An archive of one JavaScript action, handed out by key.
    struct OneArchive {
        key: String,
        tar: Vec<u8>,
    }

    impl ActionArchives for OneArchive {
        fn fetch<'a>(
            &'a self,
            key: &'a str,
            into: &'a Path,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            Box::pin(async move {
                if key != self.key {
                    return Err(format!("no archive {key}"));
                }
                std::fs::write(into, &self.tar).map_err(|error| error.to_string())
            })
        }
    }

    fn js_step(name: &str, id: Option<&str>, files: ActionFiles, entry: &str) -> StepSpec {
        let mut spec = step(name, "");
        spec.id = id.map(str::to_string);
        spec.action = Some(ActionStep {
            files,
            repository: "acme/js".into(),
            git_ref: "v1".into(),
            using: "node20".into(),
            entry: entry.into(),
            state: "use-1".into(),
        });
        spec
    }

    /// card_a1290adf28fd: a JavaScript action runs with Node from its own
    /// files — fetched by key, or a `./path` of the workspace — with
    /// `INPUT_*`, `$GITHUB_OUTPUT`, and `$GITHUB_STATE` carried from its main
    /// step to its post step; a value it masks with `::add-mask::` is hidden
    /// from then on, the command's own line included.
    #[tokio::test]
    async fn a_javascript_action_runs_with_node_and_keeps_its_state_for_post() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let temp = root.path().join("temp");
        std::fs::create_dir_all(workspace.join("local-action")).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        std::fs::write(
            workspace.join("local-action/index.js"),
            "console.log('local ran in ' + process.env.GITHUB_ACTION_PATH);",
        )
        .unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        for (path, body) in [
            (
                "dist/main.js",
                "const fs = require('fs');\n\
                 console.log('::add-mask::s3cr3t-value');\n\
                 console.log('greeting=' + process.env.INPUT_WHO + ' s3cr3t-value');\n\
                 fs.appendFileSync(process.env.GITHUB_OUTPUT, 'said=hello ' + process.env.INPUT_WHO + '\\n');\n\
                 fs.appendFileSync(process.env.GITHUB_STATE, 'started=yes\\n');\n",
            ),
            (
                "dist/post.js",
                "console.log('post sees ' + process.env.STATE_started + ' tool=' + (process.env.RUNNER_TOOL_CACHE ? 'set' : 'unset'));",
            ),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, body.as_bytes()).unwrap();
        }
        let key = "a".repeat(64);
        let archives = OneArchive {
            key: key.clone(),
            tar: builder.into_inner().unwrap(),
        };
        let tool_cache = root.path().join("tool-cache");
        std::fs::create_dir_all(&tool_cache).unwrap();

        let mut main = js_step(
            "Main",
            Some("greet"),
            ActionFiles::Archive { key: key.clone() },
            "dist/main.js",
        );
        main.env.insert("INPUT_WHO".into(), "world".into());
        let mut post = js_step(
            "Post",
            None,
            ActionFiles::Archive { key: key.clone() },
            "dist/post.js",
        );
        post.condition = Some("always() && steps.greet.outcome != 'skipped'".into());
        let local = js_step(
            "Local",
            None,
            ActionFiles::Workspace {
                path: "local-action".into(),
            },
            "index.js",
        );
        let reader = step(
            "Read",
            "echo \"read=${{ steps.greet.outputs.said }} s3cr3t-value\"",
        );
        let env = job_env();
        let mask = LogMask::new(&[]);
        let result = run_steps(
            &StepRun {
                steps: &[main, reader, local, post],
                job_env: &env,
                workspace: &workspace,
                temp: &temp,
                actions: &temp,
                fetched: &temp,
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport {
                    actions: Some(&archives),
                    tool_cache: Some(&tool_cache),
                    ..Default::default()
                },
            },
            &mut Recorder::default(),
        )
        .await;
        let logs: Vec<&str> = result.steps.iter().map(|step| step.log.as_str()).collect();
        assert_eq!(result.exit_code, 0, "{logs:#?}");
        assert!(logs[0].contains("greeting=world ***"), "{}", logs[0]);
        assert!(!logs[0].contains("s3cr3t-value"), "{}", logs[0]);
        assert!(logs[1].contains("read=hello world ***"), "{}", logs[1]);
        assert!(
            logs[2].contains(&format!(
                "local ran in {}",
                workspace.join("local-action").display()
            )),
            "{}",
            logs[2]
        );
        assert!(logs[3].contains("post sees yes tool=set"), "{}", logs[3]);
    }

    /// What an action has to clean up is in its state, however it ended.
    #[tokio::test]
    async fn the_state_of_an_action_that_failed_reaches_its_post_step() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let temp = root.path().join("temp");
        std::fs::create_dir_all(workspace.join("action")).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        for (name, body) in [
            (
                "main.js",
                "require('fs').appendFileSync(process.env.GITHUB_STATE, 'made=yes\\n');\n\
                 process.exit(3);\n",
            ),
            (
                "post.js",
                "console.log('post sees ' + process.env.STATE_made);",
            ),
        ] {
            std::fs::write(workspace.join("action").join(name), body).unwrap();
        }
        let files = || ActionFiles::Workspace {
            path: "action".into(),
        };
        let mut post = js_step("Post", None, files(), "post.js");
        post.condition = Some("always()".into());
        let result = run_steps(
            &StepRun {
                steps: &[js_step("Main", None, files(), "main.js"), post],
                job_env: &job_env(),
                workspace: &workspace,
                temp: &temp,
                actions: &temp,
                fetched: &temp,
                backend: StepBackend::Local,
                mask: &LogMask::new(&[]),
                minute: MINUTE,
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport::default(),
            },
            &mut Recorder::default(),
        )
        .await;
        assert_eq!(result.exit_code, 3);
        let log = &result.steps[1].log;
        assert!(log.contains("post sees yes"), "{log}");
    }

    fn composite_step(name: &str, run: &str, files: ActionFiles) -> StepSpec {
        let mut spec = step(name, run);
        spec.shell = Some("sh".into());
        spec.action = Some(ActionStep {
            files,
            repository: "acme/scripts".into(),
            git_ref: "v1".into(),
            using: ActionStep::COMPOSITE.into(),
            entry: String::new(),
            state: "use-1".into(),
        });
        spec
    }

    /// card_3e5298bfab47: a composite action's step runs its own `run:` with
    /// its shell — not Node — beside the action's files, fetched like a
    /// JavaScript action's: `${{ github.action_path }}` (which the translation
    /// made `${GITHUB_ACTION_PATH}`) is that directory in `run:`, in `env:`
    /// and at the start of `working-directory`, which may not climb out of it.
    #[tokio::test]
    async fn a_composite_actions_step_runs_its_script_beside_the_actions_files() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let temp = root.path().join("temp");
        std::fs::create_dir_all(workspace.join("local-action")).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        std::fs::write(
            workspace.join("local-action/hello.sh"),
            "echo local hello\n",
        )
        .unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        for (path, body) in [
            ("hello.sh", "echo \"hello from $1\"\n"),
            ("lib/data.txt", "data-in-lib\n"),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, body.as_bytes())
                .unwrap();
        }
        let key = "b".repeat(64);
        let archives = OneArchive {
            key: key.clone(),
            tar: builder.into_inner().unwrap(),
        };
        let archive = || ActionFiles::Archive { key: key.clone() };

        let hello = composite_step(
            "Hello",
            "sh ${GITHUB_ACTION_PATH}/hello.sh archive",
            archive(),
        );
        let mut from_env = composite_step("Env", "cat \"$DATA\"", archive());
        from_env
            .env
            .insert("DATA".into(), "${GITHUB_ACTION_PATH}/lib/data.txt".into());
        let mut inside = composite_step("Inside", "pwd; cat data.txt", archive());
        inside.working_directory = Some("${GITHUB_ACTION_PATH}/lib".into());
        let local = composite_step(
            "Local",
            "sh \"$GITHUB_ACTION_PATH/hello.sh\"",
            ActionFiles::Workspace {
                path: "local-action".into(),
            },
        );
        let mut climbing = composite_step("Climb", "pwd", archive());
        climbing.working_directory = Some("${GITHUB_ACTION_PATH}/../..".into());
        climbing.continue_on_error = true;
        let mut not_an_action = step("Plain", "pwd");
        not_an_action.working_directory = Some("${GITHUB_ACTION_PATH}".into());
        not_an_action.continue_on_error = true;

        let env = job_env();
        let mask = LogMask::new(&[]);
        let result = run_steps(
            &StepRun {
                steps: &[hello, from_env, inside, local, climbing, not_an_action],
                job_env: &env,
                workspace: &workspace,
                temp: &temp,
                actions: &temp,
                fetched: &temp,
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport {
                    actions: Some(&archives),
                    ..Default::default()
                },
            },
            &mut Recorder::default(),
        )
        .await;
        let logs: Vec<&str> = result.steps.iter().map(|step| step.log.as_str()).collect();
        assert_eq!(result.exit_code, 0, "{logs:#?}");
        assert!(logs[0].contains("hello from archive"), "{}", logs[0]);
        assert!(logs[1].contains("data-in-lib"), "{}", logs[1]);
        let unpacked = temp.join(&key).join("lib");
        assert!(
            logs[2].contains(&unpacked.display().to_string()) && logs[2].contains("data-in-lib"),
            "{}",
            logs[2]
        );
        assert!(logs[3].contains("local hello"), "{}", logs[3]);
        assert_eq!(result.steps[4].outcome, StepOutcome::Failure);
        assert!(
            logs[4].contains("must stay inside the action's files"),
            "{}",
            logs[4]
        );
        assert_eq!(result.steps[5].outcome, StepOutcome::Failure);
        assert!(
            logs[5].contains("this step is not an action's"),
            "{}",
            logs[5]
        );
    }

    /// No Node to run an action with is said as that, not as a failed script.
    #[tokio::test]
    async fn a_javascript_action_without_node_is_named_as_such() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let temp = root.path().join("temp");
        std::fs::create_dir_all(workspace.join("a")).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        let env: Vec<(String, String)> = job_env()
            .into_iter()
            .map(|(name, value)| {
                if name == "PATH" {
                    (name, "/nonexistent".to_string())
                } else {
                    (name, value)
                }
            })
            .collect();
        let mask = LogMask::new(&[]);
        let result = run_steps(
            &StepRun {
                steps: &[js_step(
                    "Main",
                    None,
                    ActionFiles::Workspace { path: "a".into() },
                    "index.js",
                )],
                job_env: &env,
                workspace: &workspace,
                temp: &temp,
                actions: &temp,
                fetched: &temp,
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport::default(),
            },
            &mut Recorder::default(),
        )
        .await;
        assert_ne!(result.exit_code, 0);
        assert!(
            result.steps[0].log.contains("no `node` to run it with"),
            "{}",
            result.steps[0].log
        );
    }

    /// card_e42a6d0af271: a step sees the secrets it names and none of the
    /// job's others — a step of an action, which names none, sees none — while
    /// a job variable built from a secret the job's `env:` names reaches every
    /// step, as on GitHub. `${NAME}` in a declared value is filled from what
    /// the step may see, never from a secret it may not.
    #[tokio::test]
    async fn each_step_gets_only_the_secrets_it_names() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let temp = root.path().join("temp");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        let mut env = job_env();
        env.extend([
            ("ALPHA".to_string(), "alpha-value".to_string()),
            ("BRAVO".to_string(), "bravo-value".to_string()),
            ("SHARED".to_string(), "shared-value".to_string()),
            // A job variable from `env: FROM_JOB: ${{ secrets.SHARED }}`, and
            // one a needed job's output filled with a secret's placeholder.
            ("FROM_JOB".to_string(), "${SHARED}".to_string()),
            ("MATRIX_X".to_string(), "${BRAVO}".to_string()),
        ]);
        let secrets = BTreeSet::from(["ALPHA".into(), "BRAVO".into(), "SHARED".into()]);
        let print = "echo \"a=${ALPHA:-none} b=${BRAVO:-none} s=${SHARED:-none} \
                     j=$FROM_JOB m=$MATRIX_X t=${TOKEN:-none}\"";
        let mut workflow = step("Workflow", print);
        workflow.secrets = BTreeSet::from(["ALPHA".into(), "SHARED".into()]);
        workflow
            .env
            .insert("TOKEN".into(), "pre-${ALPHA}-${lower}-$ALPHA".into());
        let mut action = step("Action / Run", print);
        action.secrets = BTreeSet::from(["SHARED".into()]);
        let mask = LogMask::new(&[]);
        let result = run_steps(
            &StepRun {
                steps: &[workflow, action],
                job_env: &env,
                workspace: &workspace,
                temp: &temp,
                actions: &temp,
                fetched: &temp,
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: Some(&secrets),
                support: JobSupport::default(),
            },
            &mut Recorder::default(),
        )
        .await;
        assert!(
            result.steps[0].log.contains(
                "a=alpha-value b=none s=shared-value j=shared-value m= \
                 t=pre-alpha-value-${lower}-$ALPHA"
            ),
            "{}",
            result.steps[0].log
        );
        assert!(
            result.steps[1]
                .log
                .contains("a=none b=none s=shared-value j=shared-value m= t=none"),
            "{}",
            result.steps[1].log
        );
    }

    /// A job translated before secrets were scoped carries no list, and every
    /// step keeps all of them, values untouched.
    #[test]
    fn a_job_without_a_secret_list_hides_nothing() {
        let env = vec![("ALPHA".to_string(), "${KEPT}".to_string())];
        let mask = LogMask::new(&[]);
        let root = tempfile::tempdir().unwrap();
        let run = StepRun {
            steps: &[],
            job_env: &env,
            workspace: root.path(),
            temp: root.path(),
            actions: root.path(),
            fetched: root.path(),
            backend: StepBackend::Local,
            mask: &mask,
            minute: MINUTE,
            needs: &BTreeMap::new(),
            outputs: &BTreeMap::new(),
            secrets: None,
            support: JobSupport::default(),
        };
        let built = step_environment(&run, &step("S", "true"), &[], &[], 1, &[]).env;
        assert!(built.contains(&("ALPHA".to_string(), "${KEPT}".to_string())));
    }

    /// W14G-N6: what a step reads is counted once, as long as it is: neither
    /// again for the way it is handed on nor by what stands for a `$` meanwhile.
    #[test]
    fn what_a_variable_reads_is_counted_once_and_as_it_is() {
        let needs = BTreeMap::from([(
            "a".to_string(),
            NeededJob {
                result: "success".into(),
                outputs: BTreeMap::from([
                    ("big".to_string(), "x".repeat(1_000_000)),
                    ("dollars".to_string(), "$".repeat(1_000_000)),
                ]),
            },
        )]);
        let mask = LogMask::new(&[]);
        let root = tempfile::tempdir().unwrap();
        for (count, output, refused) in [
            (16, "big", None),
            (17, "big", Some("16.2 MiB")),
            (16, "dollars", None),
            (17, "dollars", Some("16.2 MiB")),
        ] {
            let env = (0..count)
                .map(|n| {
                    let value = format!("${{{{ needs.a.outputs.{output} }}}}");
                    (format!("V{n}"), value)
                })
                .collect::<Vec<_>>();
            let run = StepRun {
                steps: &[],
                job_env: &env,
                workspace: root.path(),
                temp: root.path(),
                actions: root.path(),
                fetched: root.path(),
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs: &needs,
                outputs: &BTreeMap::new(),
                secrets: Some(&BTreeSet::new()),
                support: JobSupport::default(),
            };
            let built = step_environment(&run, &step("S", "true"), &[], &[], 1, &[]);
            match refused {
                None => {
                    assert_eq!(built.refused, None, "{count} {output}");
                    let last = built.env.iter().find(|(name, _)| name == "V15").unwrap();
                    assert!(last.1 == needs["a"].outputs[output], "{count} {output}");
                }
                Some(read) => {
                    let reason = built.refused.unwrap_or_default();
                    assert!(reason.contains(read), "{count} {output}: {reason}");
                }
            }
        }
    }

    /// The card's acceptance: a failing step under `continue-on-error` lets
    /// the next one run and the job stay green; without it the next one is
    /// skipped and the job is red.
    #[tokio::test]
    async fn continue_on_error_decides_whether_the_job_goes_on() {
        let mut failing = step("Fail", "echo failing; exit 3");
        failing.continue_on_error = true;
        let steps = [
            step("One", "echo one"),
            failing,
            step("Three", "echo three"),
        ];
        let (result, events, _root) = run(&steps).await;
        assert_eq!(result.exit_code, 0, "{}", result.log);
        assert_eq!(
            events,
            [
                "start 1",
                "end 1 success/success",
                "start 2",
                "end 2 failure/success",
                "start 3",
                "end 3 success/success",
            ]
        );
        assert_eq!(result.steps[1].exit_code, Some(3));
        assert!(result.steps[2].log.contains("three"));

        let steps = [
            step("One", "echo one"),
            step("Fail", "echo failing; exit 3"),
            step("Three", "echo three"),
        ];
        let (result, events, _root) = run(&steps).await;
        assert_eq!(result.exit_code, 3, "the job fails with the step's code");
        assert_eq!(
            events,
            [
                "start 1",
                "end 1 success/success",
                "start 2",
                "end 2 failure/failure",
                "end 3 skipped/skipped",
            ]
        );
        assert!(
            result.log.contains("▶ step 2/3: Fail — failure (exit 3)"),
            "{}",
            result.log
        );
        assert!(
            result.log.contains("▶ step 3/3: Three — skipped"),
            "{}",
            result.log
        );
    }

    /// `if:` is read between steps: `failure()` runs only after a failure,
    /// `always()` regardless, and a condition naming no status function is
    /// an implicit `success() &&`.
    #[tokio::test]
    async fn conditions_are_read_between_steps() {
        let mut on_failure = step("On failure", "echo cleanup");
        on_failure.condition = Some("failure()".into());
        let mut always = step("Always", "echo report");
        always.condition = Some("always()".into());
        let mut plain = step("Plain", "echo plain");
        plain.condition = Some("env.DEPLOY == 'staging'".into());
        let mut matched = step("Matched", "echo matched");
        matched.condition =
            Some("github.ref == 'refs/heads/main' && env.DEPLOY == 'staging'".into());

        let steps = [matched.clone(), on_failure.clone(), plain.clone()];
        let (result, events, _root) = run(&steps).await;
        assert_eq!(result.exit_code, 0);
        assert_eq!(
            events,
            [
                "start 1",
                "end 1 success/success",
                "end 2 skipped/skipped",
                "start 3",
                "end 3 success/success",
            ]
        );

        let steps = [step("Fail", "exit 1"), on_failure, plain, always];
        let (result, events, _root) = run(&steps).await;
        assert_eq!(result.exit_code, 1);
        assert_eq!(
            events,
            [
                "start 1",
                "end 1 failure/failure",
                "start 2",
                "end 2 success/success",
                "end 3 skipped/skipped",
                "start 4",
                "end 4 success/success",
            ]
        );
    }

    /// What a step leaves for the next one goes through the file commands;
    /// what it exports, or where it `cd`s, does not.
    #[tokio::test]
    async fn only_the_file_commands_cross_from_one_step_to_the_next() {
        let steps = [
            step(
                "Set",
                "export LEAKED=yes\nmkdir -p sub && cd sub\necho \"FROM_ENV=first\" >> \"$GITHUB_ENV\"\nprintf 'MULTI<<EOF\\nline one\\nline two\\nEOF\\n' >> \"$GITHUB_ENV\"\nmkdir -p \"$RUNNER_TEMP/bin\" && printf '#!/bin/sh\\necho tool-ran\\n' > \"$RUNNER_TEMP/bin/my-tool\" && chmod +x \"$RUNNER_TEMP/bin/my-tool\"\necho \"$RUNNER_TEMP/bin\" >> \"$GITHUB_PATH\"\necho '## done' >> \"$GITHUB_STEP_SUMMARY\"",
            ),
            step(
                "Read",
                "echo \"leaked=${LEAKED:-no} from=$FROM_ENV pwd=$(basename \"$PWD\")\"\necho \"$MULTI\"\nmy-tool",
            ),
        ];
        let (result, _, _root) = run(&steps).await;
        assert_eq!(result.exit_code, 0, "{}", result.log);
        let read = &result.steps[1].log;
        assert!(
            read.contains("leaked=no from=first pwd=workspace"),
            "{read}"
        );
        assert!(read.contains("line one\nline two"), "{read}");
        assert!(read.contains("tool-ran"), "{read}");
        assert!(
            result.steps[0].log.contains("## done"),
            "the summary is shown: {}",
            result.steps[0].log
        );
    }

    /// card_e0c61be88ab2: what a step wrote to its files counts however it
    /// ended, for the steps after it, the job's `outputs:` and its log.
    #[tokio::test]
    async fn a_failed_step_leaves_what_it_wrote() {
        let mut fails = step(
            "Tests",
            "echo word=kept >> \"$GITHUB_OUTPUT\"\necho LEFT=left >> \"$GITHUB_ENV\"\nmkdir -p \"$RUNNER_TEMP/bin\"\nprintf '#!/bin/sh\\necho tool-ran\\n' > \"$RUNNER_TEMP/bin/my-tool\"\nchmod +x \"$RUNNER_TEMP/bin/my-tool\"\necho \"$RUNNER_TEMP/bin\" >> \"$GITHUB_PATH\"\necho '2 tests failed' >> \"$GITHUB_STEP_SUMMARY\"\nexit 3",
        );
        fails.id = Some("tests".into());
        let mut read = step(
            "Read",
            "echo \"[${{ steps.tests.outputs.word }}] [$LEFT] $(my-tool)\"",
        );
        read.condition = Some("always()".into());
        let outputs = BTreeMap::from([(
            "word".to_string(),
            "${{ steps.tests.outputs.word }}".to_string(),
        )]);
        let steps = [fails, read];
        let (result, _root) = run_with(&steps, &BTreeMap::new(), &outputs, job_env()).await;
        assert_eq!(result.exit_code, 3, "{}", result.log);
        let (failed, read) = (&result.steps[0], &result.steps[1]);
        assert_eq!(failed.exit_code, Some(3));
        assert!(failed.log.contains("2 tests failed"), "{}", failed.log);
        assert!(read.log.contains("[kept] [left] tool-ran"), "{}", read.log);
        assert_eq!(result.outputs["word"], "kept");
    }

    /// Each file is read by itself: one that is wrong is named, fails a step that
    /// had not failed, and takes neither the place of another reason nor what the
    /// other files say.
    #[tokio::test]
    async fn a_file_that_is_wrong_does_not_stand_for_the_others() {
        for (exit, code) in [(0, -1), (3, 3)] {
            let mut wrong = step(
                "Wrong",
                &format!(
                    "echo no variable >> \"$GITHUB_ENV\"\necho word=kept >> \"$GITHUB_OUTPUT\"\necho 'the summary' >> \"$GITHUB_STEP_SUMMARY\"\nexit {exit}"
                ),
            );
            wrong.id = Some("wrong".into());
            let mut read = step("Read", "echo \"[${{ steps.wrong.outputs.word }}]\"");
            read.condition = Some("failure()".into());
            let steps = [wrong, read];
            let (result, _root) =
                run_with(&steps, &BTreeMap::new(), &BTreeMap::new(), job_env()).await;
            assert_eq!(result.exit_code, code, "{}", result.log);
            let log = &result.steps[0].log;
            assert_eq!(result.steps[0].exit_code, Some(exit), "{log}");
            assert_eq!(result.steps[0].outcome, StepOutcome::Failure, "{log}");
            assert!(log.contains("$GITHUB_ENV line 1"), "{log}");
            assert!(log.contains("the summary"), "{log}");
            let read = &result.steps[1].log;
            assert!(read.contains("[kept]"), "{read}");
        }
    }

    #[tokio::test]
    async fn a_step_that_ran_out_of_time_leaves_what_it_wrote() {
        let mut slow = step(
            "Slow",
            "echo word=kept >> \"$GITHUB_OUTPUT\"\necho 'so far' >> \"$GITHUB_STEP_SUMMARY\"\nsleep 600",
        );
        slow.id = Some("slow".into());
        slow.timeout_minutes = Some(1);
        let mut read = step("Read", "echo \"[${{ steps.slow.outputs.word }}]\"");
        read.condition = Some("always()".into());
        let steps = [slow, read];
        let (result, _, _root) = run_with_minute(&steps, std::time::Duration::from_secs(2)).await;
        let (slow, read) = (&result.steps[0], &result.steps[1]);
        assert_eq!(slow.exit_code, None);
        assert!(slow.log.contains("timeout-minutes: 1"), "{}", slow.log);
        assert!(slow.log.contains("so far"), "{}", slow.log);
        assert!(read.log.contains("[kept]"), "{}", read.log);
    }

    /// card_5d7e93c6948a: what a step printed before its time ran out is what
    /// tells why it hung.
    #[tokio::test]
    async fn a_step_that_ran_out_of_time_keeps_what_it_printed() {
        let mut slow = step(
            "Slow",
            "echo 'waiting for hunter2'\necho loud >&2\nsleep 600",
        );
        slow.timeout_minutes = Some(1);
        let (result, _, _root) = run_with_minute(&[slow], std::time::Duration::from_secs(2)).await;
        let log = &result.steps[0].log;
        let [printed, loud, why] =
            ["waiting for ***\n", "loud\n", "timeout-minutes: 1"].map(|text| {
                log.find(text)
                    .unwrap_or_else(|| panic!("no {text:?} in {log:?}"))
            });
        assert!(printed < loud && loud < why, "{log}");
        assert!(result.log.contains("waiting for ***"), "{}", result.log);
    }

    /// W18L-R7: what a step asks to be masked in a last line without an end counts
    /// where its output is cut, also when its time runs out. And the live view gets
    /// the line that says why the step ended.
    #[tokio::test]
    async fn the_last_order_of_a_step_that_ran_out_of_time_counts() {
        use crate::log_mask::{long_secret, shows_a_part_of};

        let asked = long_secret(1511).replace('/', "+");
        let mut slow = step(
            "Slow",
            &format!("yes '{asked}' | head -n 700; printf '::add-mask::%s' '{asked}'; sleep 600"),
        );
        slow.timeout_minutes = Some(1);
        let root = tempfile::tempdir().unwrap();
        let (live, receiver) = LiveOutput::channel();
        struct Shown(String);
        impl crate::live_log::LiveSink for Shown {
            async fn send(&mut self, text: String) -> bool {
                self.0.push_str(&text);
                true
            }
            async fn end(&mut self, why: String) {
                self.send(why).await;
            }
        }
        let mut shown = Shown(String::new());
        let mask = LogMask::new(&[]);
        let (steps, env) = ([slow], job_env());
        let (needs, outputs) = (BTreeMap::new(), BTreeMap::new());
        let run = async {
            let live = live;
            let run = StepRun {
                steps: &steps,
                job_env: &env,
                workspace: root.path(),
                temp: root.path(),
                actions: root.path(),
                fetched: root.path(),
                backend: StepBackend::Local,
                mask: &mask,
                minute: std::time::Duration::from_secs(4),
                needs: &needs,
                outputs: &outputs,
                secrets: None,
                support: JobSupport {
                    live: Some(&live),
                    ..JobSupport::default()
                },
            };
            run_steps(&run, &mut Silent).await
        };
        let (result, ()) = tokio::join!(run, crate::live_log::forward(receiver, &mask, &mut shown));
        for log in [&result.steps[0].log, &result.log] {
            assert!(log.contains(" omitted here"));
            assert!(
                log.contains("::add-mask::***\n"),
                "{}",
                &log[log.len() - 200..]
            );
            assert!(!shows_a_part_of(&asked, log), "a part is shown");
        }
        assert!(shown.0.contains("timeout-minutes: 1"));
    }

    /// Where a container has its home is decided before the first step, by what the
    /// paths of the actions say by then: with the variables of the job and of the
    /// action itself, each line of them, and no variable that they do not name.
    #[test]
    fn a_container_has_the_home_its_actions_keep_something_of() {
        let job_env = [
            ("KEPT", "dist\n  ~/.npm\n"),
            ("LEFT_OUT", "dist\n!~/.npm"),
            ("PLAIN", "dist"),
            ("HOMELY", "~/.cargo"),
        ];
        let job_env = job_env.map(|(name, value)| (name.to_owned(), value.to_owned()));
        for (path, env, of_workspace) in [
            ("dist", None, false),
            ("~/.npm", None, true),
            ("${{ env.KEPT }}", None, true),
            ("${KEPT}", None, true),
            ("${{ env.LEFT_OUT }}", None, true),
            ("${{ env.PLAIN }}", None, false),
            ("${{ env.PLAIN }}", Some(("PLAIN", "~/.cache")), true),
            ("${{ env.HOMELY }}", Some(("HOMELY", "dist")), false),
            (
                "${{ env.OWN }}",
                Some(("OWN", "a\n${{ env.HOMELY }}")),
                true,
            ),
            ("${{ env.OWN }}", Some(("OWN", "${HOMELY}")), true),
            // What a step says is not known yet.
            ("${{ steps.one.outputs.path }}", None, false),
        ] {
            let env = env.into_iter();
            let env = env.map(|(name, value)| (name.to_owned(), value.to_owned()));
            let env: BTreeMap<_, _> = env.collect();
            let paths = vec![path.to_owned()];
            let (key, name) = ("deps".to_owned(), "bundle".to_owned());
            for does in [
                BuiltIn::Cache {
                    key,
                    paths: paths.clone(),
                },
                BuiltIn::Artifact { name, paths },
            ] {
                let action = BuiltInAction {
                    after: 0,
                    id: None,
                    uses: "actions/cache@v4".to_owned(),
                    condition: String::new(),
                    env: env.clone(),
                    matrix: BTreeMap::new(),
                    does,
                    answered_before: false,
                    continue_on_error: false,
                };
                let support = JobSupport {
                    built_in: std::slice::from_ref(&action),
                    ..JobSupport::default()
                };
                let home = support.container_home(&job_env) == ContainerHome::Workspace;
                assert_eq!(home, of_workspace, "{path} {env:?}");
            }
        }
    }

    /// A job stopped from outside has the logs of the steps that ended and what
    /// the one it was stopped in had printed, all of it masked.
    #[tokio::test]
    async fn a_job_that_is_stopped_leaves_what_its_steps_printed() {
        let root = tempfile::tempdir().unwrap();
        let env = job_env();
        let live = LiveOutput::channel().0;
        let printed = live.printed();
        let steps = [
            step("First", "echo '::add-mask::flamingo'\necho one hunter2"),
            step("Second", "echo two flamingo\nsleep 600"),
        ];
        let mask = LogMask::new(&["hunter2".to_string()]);
        let run = run_steps(
            &StepRun {
                steps: &steps,
                job_env: &env,
                workspace: root.path(),
                temp: root.path(),
                actions: root.path(),
                fetched: root.path(),
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport {
                    live: Some(&live),
                    ..JobSupport::default()
                },
            },
            &mut Silent,
        )
        .await_until(|| {
            printed
                .open_step()
                .is_some_and(|step| step.number == 2 && step.log.contains("two"))
        })
        .await;
        assert!(run, "the second step never printed anything");
        let log = printed.log_of_stopped("Job timed out after 5 seconds");
        assert_eq!(
            log,
            "▶ step 1/2: First — success\n::add-mask::***\none ***\n\
             ▶ step 2/2: Second — cancelled\ntwo ***\nJob timed out after 5 seconds\n"
        );
        assert_eq!(printed.open_step().unwrap().log, "two ***\n");
    }

    /// W18L-R2: an order that stands in what is left out of a long output counts
    /// in that step and in those after it, and hides every form of its value, the
    /// way the live view does.
    #[tokio::test]
    async fn an_order_in_the_middle_of_a_long_output_is_obeyed_everywhere() {
        let filler = "head -c 600000 /dev/zero | tr '\\0' .; echo";
        let encoded = "ZHluLXNlY3JldC0xMjM0NTY="; // of the value itself
        let show = format!("echo dyn-secret-123456 {encoded} dyn%2Dsecret; echo abcdefghi");
        let steps = [
            step(
                "Long",
                &format!(
                    "{filler}\necho '::add-mask::dyn-secret-123456'\n\
                     echo '::add-mask::abcdef'; echo '::add-mask::defghi'\n{filler}\n{show}"
                ),
            ),
            step("Next", &show),
        ];
        let (result, _, _root) = run(&steps).await;
        assert!(result.steps[0].log.contains("omitted here"));
        assert!(!result.steps[0].log.contains("::add-mask::"));
        for log in [&result.steps[0].log, &result.steps[1].log, &result.log] {
            assert!(
                log.ends_with("*** *** dyn%2Dsecret\n***\n"),
                "{}",
                &log[log.len() - 80..]
            );
            for shown in ["dyn-secret-123456", encoded, "ghi"] {
                assert!(!log.contains(shown), "{shown} is shown");
            }
        }
    }

    /// W18L-R6: an external runner does not know which of the job's variables are
    /// secrets. Wherever it leaves something out — in a step's output, in its
    /// summary, in the log of the job, and in that of one that was stopped — the
    /// server finds whole what it has to mask, and so does the runner what a step
    /// asked for after the beginning had been cut off.
    #[tokio::test]
    async fn no_cut_in_a_log_leaves_a_part_of_a_secret() {
        use crate::log_mask::{long_secret, shows_a_part_of};

        let [secret, asked] = [1009, 1511].map(long_secret);
        let asked = asked.replace('/', "+");
        let mut env = job_env();
        env.push(("SECRET".into(), secret.clone()));
        let flood = "yes \"$SECRET\" | head -n 700";
        let steps = [
            step("Flood", flood),
            step(
                "Summary",
                "yes \"$SECRET\" | head -n 900 >> \"$GITHUB_STEP_SUMMARY\"",
            ),
            step(
                "Asks",
                &format!("yes '{asked}' | head -n 500; echo '::add-mask::{asked}'"),
            ),
            step("Again", flood),
            step("Stopped", &format!("{flood}; echo printed; sleep 600")),
        ];
        let root = tempfile::tempdir().unwrap();
        let (live, receiver) = LiveOutput::channel();
        let printed = live.printed();
        #[derive(Default)]
        struct Kept(Vec<StepResult>);
        impl StepReporter for Kept {
            async fn started(&mut self, _number: usize) {}
            async fn finished(&mut self, result: &StepResult) {
                self.0.push(result.clone());
            }
            fn job_ended(&mut self, _exit_code: i32, _outputs: &BTreeMap<String, String>) {}
        }
        // The server masks what it is sent.
        struct Shown(
            crate::log_mask::MaskStream,
            std::sync::Arc<std::sync::Mutex<String>>,
        );
        impl crate::live_log::LiveSink for Shown {
            async fn send(&mut self, text: String) -> bool {
                let text = self.0.push(&text);
                self.1.lock().unwrap().push_str(&text);
                true
            }
            async fn end(&mut self, why: String) {
                self.0.cut();
                self.send(why).await;
            }
        }
        let shown = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let forwarding = tokio::spawn({
            let server = LogMask::new(std::slice::from_ref(&secret));
            let mut sink = Shown(server.stream(), shown.clone());
            async move { crate::live_log::forward(receiver, &LogMask::new(&[]), &mut sink).await }
        });
        let mut kept = Kept::default();
        let mask = LogMask::new(&[]);
        let stopped = run_steps(
            &StepRun {
                steps: &steps,
                job_env: &env,
                workspace: root.path(),
                temp: root.path(),
                actions: root.path(),
                fetched: root.path(),
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport {
                    live: Some(&live),
                    ..JobSupport::default()
                },
            },
            &mut kept,
        )
        .await_until(|| {
            printed
                .open_step()
                .is_some_and(|step| step.number == 5 && step.log.ends_with("printed\n"))
        })
        .await;
        assert!(stopped, "the last step did not print all it had to");
        let mut logs: Vec<_> = kept.0.iter().map(|step| step.log.clone()).collect();
        logs.push(printed.open_step().unwrap().log);
        logs.push(printed.log_of_stopped("Job timed out after 5 seconds"));
        drop((live, printed));
        forwarding.await.unwrap();
        logs.push(shown.lock().unwrap().clone());

        for (n, log) in logs.iter().enumerate() {
            let left_out = log.matches(" omitted here").count();
            // The third has what it asked for hidden, and none of the other.
            let of = if n == 2 { &asked } else { &secret };
            assert_eq!(left_out > 0, n != 1, "log {n} has {left_out} cuts");
            if n == 2 {
                assert!(!log.contains(&asked[..12]) && !log.contains(&asked[asked.len() - 12..]));
                let parts = (0..asked.len() - 12).step_by(100);
                assert!(!parts.into_iter().any(|at| log.contains(&of[at..at + 12])));
            } else {
                assert!(!shows_a_part_of(of, log), "log {n} shows a part");
            }
        }
    }

    /// card_41cbe5002618: a value of several lines, as an action asks for it, is
    /// hidden line by line in the live view, in the log of each step and in that
    /// of the job. A bracket on a line of its own is not.
    #[tokio::test]
    async fn each_line_of_a_masked_value_is_hidden_everywhere() {
        let show = "printf '{\\n  \"key\": \"abcd1234\"\\n}\\n'; echo 'key: abcd1234 {}'";
        let steps = [
            step(
                "Asks",
                &format!(
                    "echo '::add-mask::{{%0A  \"key\": \"abcd1234\"%0A}}'\n\
                     echo '::add-mask::abcd1234%0D%0Aefgh%255678'\n{show}"
                ),
            ),
            step("Next", &format!("{show}; echo 'efgh%5678'")),
        ];
        let (result, _, _root) = run(&steps).await;
        assert_eq!(
            result.steps[0].log,
            "::add-mask::***\n::add-mask::***\n***\nkey: *** {}\n"
        );
        assert_eq!(result.steps[1].log, "***\nkey: *** {}\n***\n");

        let (live, receiver) = LiveOutput::channel();
        live.step_begins(1, "▶".into());
        for piece in [
            "::add-mask::{%0A  \"key\": \"abcd1234\"%",
            "0A}\n",
            "{\n  \"key\": \"abcd1234\"\n",
            "} {}\n",
        ] {
            live.offer(crate::live_log::Stream::Stdout, piece.as_bytes());
        }
        drop(live);
        struct Shown(String);
        impl crate::live_log::LiveSink for Shown {
            async fn send(&mut self, text: String) -> bool {
                self.0.push_str(&text);
                true
            }
            async fn end(&mut self, why: String) {
                self.send(why).await;
            }
        }
        let mut shown = Shown(String::new());
        crate::live_log::forward(receiver, &LogMask::new(&[]), &mut shown).await;
        assert_eq!(shown.0, "▶\n::add-mask::***\n*** {}\n");
    }

    /// W18L-R5: a job that asks for more than can be masked goes on, and nothing
    /// more of what it prints is shown.
    #[tokio::test]
    async fn a_job_that_asks_for_too_many_masks_is_not_shown() {
        let mut talks = step("Talks", "echo later; echo out=later >> \"$GITHUB_OUTPUT\"");
        talks.id = Some("talks".into());
        let steps = [
            step("Quiet", "echo before"),
            step(
                "Asks",
                "i=0; while [ $i -le 1000 ]; do echo \"::add-mask::value-$i\"; i=$((i+1)); done",
            ),
            talks,
        ];
        let (result, _, _root) = run(&steps).await;
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.steps[0].log, "before\n");
        for step in &result.steps[1..] {
            assert_eq!(
                step.log,
                format!(
                    "[plombir-git-runner] {}\n",
                    crate::job_masks::TOO_MUCH_TO_MASK
                )
            );
        }
        assert!(
            !result.log.contains("later") && !result.log.contains("value-"),
            "{}",
            result.log
        );
    }

    /// card_55ccc94b2628: what a step prints is in the live view before it ends,
    /// under its heading, with what the runner says about the steps between them.
    #[tokio::test]
    async fn a_steps_output_is_live_while_it_runs() {
        struct Shown(std::sync::Arc<std::sync::Mutex<String>>);
        impl crate::live_log::LiveSink for Shown {
            async fn send(&mut self, text: String) -> bool {
                self.0.lock().unwrap().push_str(&text);
                true
            }
            async fn end(&mut self, why: String) {
                self.send(why).await;
            }
        }
        let root = tempfile::tempdir().unwrap();
        let env = job_env();
        let (live, receiver) = LiveOutput::channel();
        let mut skipped = step("Skipped", "echo never");
        skipped.condition = Some("failure()".into());
        let mut tolerated = step(
            "Tolerated",
            "echo '::add-mask::flamingo'; echo one flamingo; exit 3",
        );
        tolerated.continue_on_error = true;
        let steps = [
            tolerated,
            skipped,
            step("Hangs", "echo 'two flamingo hunter2'\nsleep 600"),
        ];
        let mask = LogMask::new(&["hunter2".to_string()]);
        let shown = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let live_mask = crate::log_mask::LogMask::new(&["hunter2".to_string()]);
        let mut sink = Shown(shown.clone());
        let run = StepRun {
            steps: &steps,
            job_env: &env,
            workspace: root.path(),
            temp: root.path(),
            actions: root.path(),
            fetched: root.path(),
            backend: StepBackend::Local,
            mask: &mask,
            minute: MINUTE,
            needs: &BTreeMap::new(),
            outputs: &BTreeMap::new(),
            secrets: None,
            support: JobSupport {
                live: Some(&live),
                ..JobSupport::default()
            },
        };
        let mut reports = Silent;
        let seen = async {
            tokio::join!(
                run_steps(&run, &mut reports),
                crate::live_log::forward(receiver, &live_mask, &mut sink)
            )
        }
        .await_until(|| shown.lock().unwrap().contains("two"))
        .await;
        assert!(seen, "the hanging step showed nothing");
        assert_eq!(
            *shown.lock().unwrap(),
            "▶ step 1/3: Tolerated\n::add-mask::***\none ***\n\
             [plombir-git-runner] the step failed; continue-on-error lets the job go on\n\
             ▶ step 2/3: Skipped — skipped\n\
             ▶ step 3/3: Hangs\ntwo *** ***\n"
        );
    }

    /// Polls a run until something is seen of it, then drops it: whether it was.
    trait AwaitUntil: std::future::Future + Sized {
        async fn await_until(self, seen: impl Fn() -> bool) -> bool {
            tokio::select! {
                _ = self => false,
                () = async {
                    while !seen() {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                } => true,
                () = tokio::time::sleep(std::time::Duration::from_secs(20)) => false,
            }
        }
    }
    impl<F: std::future::Future> AwaitUntil for F {}

    /// A step's `env:` overrides what an earlier step wrote to `$GITHUB_ENV`,
    /// and a `$GITHUB_ENV` line naming a runner variable fails the step.
    #[tokio::test]
    async fn env_precedence_and_runner_variables() {
        let mut overriding = step("Override", "echo \"value=$NAME\"");
        overriding.env.insert("NAME".into(), "from-step".into());
        let steps = [
            step("Write", "echo NAME=from-file >> \"$GITHUB_ENV\""),
            overriding,
            step("Read", "echo \"plain=$NAME\""),
        ];
        let (result, _, _root) = run(&steps).await;
        assert!(result.steps[1].log.contains("value=from-step"));
        assert!(result.steps[2].log.contains("plain=from-file"));

        let steps = [step(
            "Forge",
            "echo CI_REF=refs/heads/evil >> \"$GITHUB_ENV\"",
        )];
        let (result, _, _root) = run(&steps).await;
        assert_eq!(result.steps[0].outcome, StepOutcome::Failure);
        assert!(
            result.steps[0]
                .log
                .contains("`CI_REF` is set by the runner"),
            "{}",
            result.steps[0].log
        );
    }

    /// A step that outlives its `timeout-minutes` is stopped, with everything
    /// it started, and the job carries on into an `always()` step.
    #[tokio::test]
    async fn a_step_timeout_stops_the_step_and_only_the_step() {
        let mut slow = step("Slow", "sleep 600 & sleep 600");
        slow.timeout_minutes = Some(1);
        let mut after = step("After", "echo after");
        after.condition = Some("always()".into());
        let steps = [slow, after];
        let started = std::time::Instant::now();
        // A one-second minute: the step is stopped a second in, not ten minutes.
        let (result, _, _root) = run_with_minute(&steps, std::time::Duration::from_secs(1)).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "the step's background sleeps were not killed with it"
        );
        assert_eq!(result.steps[0].outcome, StepOutcome::Failure);
        assert_eq!(result.steps[0].exit_code, None);
        assert!(
            result.steps[0].log.contains("timeout-minutes: 1"),
            "{}",
            result.steps[0].log
        );
        assert_eq!(result.steps[1].outcome, StepOutcome::Success);
        assert_eq!(result.exit_code, -1);
    }

    /// The shells start the way GitHub starts them; `bash` is fail-fast with
    /// `pipefail`, the unspecified shell is `bash -e`, and a custom one puts the
    /// script where `{0}` is.
    #[tokio::test]
    async fn each_shell_runs_the_way_github_runs_it() {
        let mut bash = step("Bash", "false | true\necho survived");
        bash.shell = Some("bash".into());
        let mut sh = step("Sh", "false | true\necho survived");
        sh.shell = Some("sh".into());
        let mut custom = step("Custom", "print('from python')");
        custom.shell = Some("python3 {0}".into());
        let (result, _, _root) = run(&[bash]).await;
        assert_eq!(
            result.steps[0].outcome,
            StepOutcome::Failure,
            "pipefail: {}",
            result.log
        );
        let (result, _, _root) = run(&[sh]).await;
        assert!(result.steps[0].log.contains("survived"), "{}", result.log);
        if std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_ok()
        {
            let (result, _, _root) = run(&[custom]).await;
            assert!(
                result.steps[0].log.contains("from python"),
                "{}",
                result.log
            );
        }
        let (result, _, _root) = run(&[step("Default", "[[ 1 == 1 ]] && echo bashism")]).await;
        assert!(
            result.steps[0].log.contains("bashism"),
            "the default shell is bash: {}",
            result.log
        );

        assert_eq!(
            Shell::parse(Some("pwsh")).unwrap().argv("/t/s.ps1"),
            ["pwsh", "-command", ". '/t/s.ps1'"]
        );
        assert_eq!(
            Shell::parse(Some("python")).unwrap().argv("/t/s.py"),
            ["python", "/t/s.py"]
        );
    }

    /// The address of an environment takes no room from the outputs, and no job fails
    /// for it. Past its own limit the server is told no more than that.
    #[tokio::test]
    async fn an_address_and_the_outputs_have_a_limit_each() {
        let env = job_env();
        let most = "x".repeat(MAX_JOB_OUTPUT_BYTES - "page".len());
        let address = "https://example.org/a";
        let longest = format!("https://example.org/{}", "a".repeat(2028));
        let one_more = format!("{longest}a");
        let too_long = "-".repeat(MAX_ENVIRONMENT_URL_BYTES + 1);
        let huge = "x".repeat(MAX_JOB_OUTPUT_BYTES);
        // Seventeen times over it is more than may be read.
        let needs = BTreeMap::from([(
            "build".to_string(),
            NeededJob {
                result: "success".into(),
                outputs: BTreeMap::from([("big".to_string(), huge.clone())]),
            },
        )]);
        let reads_too_much = "${{ needs.build.outputs.big }}".repeat(17);
        for (page, url, exit_code, kept, left) in [
            (most.as_str(), address, 0, true, address),
            (&most[..], &longest[..], 0, true, &longest[..]),
            (&most[..], &one_more[..], 0, true, &too_long[..]),
            ("p", &huge[..], 0, true, &too_long[..]),
            ("p", &reads_too_much[..], 0, true, &too_long[..]),
            (&huge[..], address, -1, false, address),
            (&reads_too_much[..], address, -1, false, address),
        ] {
            let root = tempfile::tempdir().unwrap();
            let steps = [step("Deploy", "true")];
            let declared = BTreeMap::from([
                (ENVIRONMENT_URL.to_string(), url.to_string()),
                ("page".to_string(), page.to_string()),
            ]);
            let result = run_steps(
                &StepRun {
                    steps: &steps,
                    job_env: &env,
                    workspace: root.path(),
                    temp: root.path(),
                    actions: root.path(),
                    fetched: root.path(),
                    backend: StepBackend::Local,
                    mask: &LogMask::new(&[]),
                    minute: MINUTE,
                    needs: &needs,
                    outputs: &declared,
                    secrets: None,
                    support: JobSupport::default(),
                },
                &mut Recorder::default(),
            )
            .await;
            let case = format!("{} and {}", page.len(), url.len());
            assert_eq!(result.exit_code, exit_code, "{case}: {}", result.log);
            assert!(
                result.outputs.get(ENVIRONMENT_URL).map(String::as_str) == Some(left),
                "{case}"
            );
            assert_eq!(result.outputs.contains_key("page"), kept, "{case}");
            assert_eq!(result.log.contains("outputs pass"), !kept, "{case}");
        }
    }

    /// W5B-L1: the end of the job is told before the last step is reported, and
    /// it is the end the result carries, whichever way the last step went.
    #[tokio::test]
    async fn the_end_of_the_job_is_told_ahead_of_its_last_report() {
        let env = job_env();
        let mask = LogMask::new(&["hunter2".to_string()]);
        let mut deploy = step("Deploy", "echo url=hunter2.example >> \"$GITHUB_OUTPUT\"");
        deploy.id = Some("deploy".into());
        let mut skipped = step("On failure", "exit 1");
        skipped.condition = Some("failure()".into());
        let failing = step("Fails", "exit 7");
        let mut unreadable = step("Unreadable", "true");
        unreadable.condition = Some("((".into());
        let huge = "x".repeat(MAX_JOB_OUTPUT_BYTES);

        for (last, template, exit_code, outputs) in [
            (None, "${{ steps.deploy.outputs.url }}", 0, 1),
            (Some(skipped), "${{ steps.deploy.outputs.url }}", 0, 1),
            (Some(failing), "${{ steps.deploy.outputs.url }}", 7, 1),
            (Some(unreadable), "${{ steps.deploy.outputs.url }}", -1, 1),
            (None, huge.as_str(), -1, 0),
        ] {
            let root = tempfile::tempdir().unwrap();
            let steps: Vec<_> = std::iter::once(deploy.clone()).chain(last).collect();
            let declared = BTreeMap::from([("url".to_string(), template.to_string())]);
            let mut recorder = Recorder::default();
            let result = run_steps(
                &StepRun {
                    steps: &steps,
                    job_env: &env,
                    workspace: root.path(),
                    temp: root.path(),
                    actions: root.path(),
                    fetched: root.path(),
                    backend: StepBackend::Local,
                    mask: &mask,
                    minute: MINUTE,
                    needs: &BTreeMap::new(),
                    outputs: &declared,
                    secrets: None,
                    support: JobSupport::default(),
                },
                &mut recorder,
            )
            .await;
            assert_eq!(result.exit_code, exit_code, "{}", result.log);
            assert_eq!(result.outputs.len(), outputs, "{}", result.log);
            assert_eq!(
                recorder.ends,
                [(
                    recorder.events.len() - 1,
                    result.exit_code,
                    result.outputs.clone()
                )],
                "{:?}",
                recorder.events
            );
            if let Some(url) = result.outputs.get("url") {
                assert_eq!(url, "***.example");
            }
        }
    }

    /// H1: when a tail `upload-artifact` or `download-artifact` runs after the
    /// last command step, `StepReporter::job_ended` must not fire until the tail
    /// action finishes and job outputs (including `artifact-id`) are computed.
    #[tokio::test]
    async fn tail_artifact_actions_delay_job_ended_until_after_completion() {
        use std::sync::{Arc, Mutex};
        use tokio::sync::Notify;

        struct BarrierArtifacts {
            entered: Arc<Notify>,
            release: Arc<Notify>,
            upload_result: Result<Uploaded, String>,
            download_result: Result<Vec<String>, String>,
        }

        impl BuiltInArtifacts for BarrierArtifacts {
            fn publish<'a>(&'a self, _request: UploadRequest<'a>) -> ArtifactAnswer<'a, Uploaded> {
                let entered = self.entered.clone();
                let release = self.release.clone();
                let answer = self.upload_result.clone();
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    answer
                })
            }

            fn download<'a>(
                &'a self,
                _wanted: &'a crate::artifact_files::Wanted,
            ) -> ArtifactAnswer<'a, Vec<String>> {
                let entered = self.entered.clone();
                let release = self.release.clone();
                let answer = self.download_result.clone();
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    answer
                })
            }
        }

        type RecordedEnd = (i32, BTreeMap<String, String>);
        type TailCase<'a> = (
            BuiltIn,
            Result<Uploaded, String>,
            Result<Vec<String>, String>,
            i32,
            Option<&'a str>,
        );

        #[derive(Clone, Default)]
        struct SharedEnds(Arc<Mutex<Vec<RecordedEnd>>>);

        impl StepReporter for SharedEnds {
            async fn started(&mut self, _number: usize) {}
            async fn finished(&mut self, _result: &StepResult) {}
            fn job_ended(&mut self, exit_code: i32, outputs: &BTreeMap<String, String>) {
                self.0.lock().unwrap().push((exit_code, outputs.clone()));
            }
        }

        // Case 1: tail upload succeeds and exports `artifact-id` into job outputs.
        // Case 2: tail upload fails with `if-no-files-found: error` -> never reported exit 0.
        // Case 3: tail download fails -> never reported exit 0.
        let cases: Vec<TailCase<'_>> = vec![
            (
                BuiltIn::Upload {
                    name: "dist".into(),
                    paths: vec!["dist".into()],
                    if_no_files_found: IfNoFilesFound::Error,
                    retention_days: None,
                    overwrite: false,
                    include_hidden_files: true,
                },
                Ok(Uploaded::Published {
                    id: 4242,
                    warning: None,
                }),
                Ok(vec![]),
                0,
                Some("4242"),
            ),
            (
                BuiltIn::Upload {
                    name: "dist".into(),
                    paths: vec!["missing".into()],
                    if_no_files_found: IfNoFilesFound::Error,
                    retention_days: None,
                    overwrite: false,
                    include_hidden_files: true,
                },
                Ok(Uploaded::NoFiles("none matched".into())),
                Ok(vec![]),
                -1,
                Some(""),
            ),
            (
                BuiltIn::Download {
                    name: Some("dist".into()),
                    pattern: None,
                    path: "out".into(),
                    merge: false,
                },
                Ok(Uploaded::NoFiles(String::new())),
                Err("missing artifact".into()),
                -1,
                None,
            ),
        ];

        for (does, upload_result, download_result, expected_code, expected_out) in cases {
            let root = tempfile::tempdir().unwrap();
            let env = job_env();
            let mask = LogMask::new(&[]);
            let steps = vec![step("Build", "true")];
            let built_in = vec![BuiltInAction {
                after: steps.len(),
                id: Some("art".into()),
                uses: "actions/upload-artifact@v4".into(),
                condition: "success()".into(),
                env: BTreeMap::new(),
                matrix: BTreeMap::new(),
                does,
                answered_before: false,
                continue_on_error: false,
            }];
            let declared = if expected_out.is_some() {
                BTreeMap::from([(
                    "id".to_owned(),
                    "${{ steps.art.outputs.artifact-id }}".to_owned(),
                )])
            } else {
                BTreeMap::new()
            };
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let artifacts = BarrierArtifacts {
                entered: entered.clone(),
                release: release.clone(),
                upload_result,
                download_result,
            };
            let mut reporter = SharedEnds::default();
            let observed = reporter.0.clone();

            let needs = BTreeMap::new();
            let step_run = StepRun {
                steps: &steps,
                job_env: &env,
                workspace: root.path(),
                temp: root.path(),
                actions: root.path(),
                fetched: root.path(),
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs: &needs,
                outputs: &declared,
                secrets: None,
                support: JobSupport {
                    built_in: &built_in,
                    artifacts: Some(&artifacts),
                    ..JobSupport::default()
                },
            };
            let work = run_steps(&step_run, &mut reporter);

            let result = tokio::join!(work, async {
                entered.notified().await;
                assert!(
                    observed.lock().unwrap().is_empty(),
                    "job_ended must not fire while a tail artifact action is still in progress: {:?}",
                    *observed.lock().unwrap()
                );
                release.notify_one();
            })
            .0;

            assert_eq!(result.exit_code, expected_code, "{}", result.log);
            let ends = observed.lock().unwrap().clone();
            assert_eq!(
                ends.len(),
                1,
                "expected exactly one job_ended call: {ends:?}"
            );
            assert_eq!(ends[0].0, expected_code);
            if let Some(expected_out) = expected_out {
                assert_eq!(
                    ends[0].1.get("id").map(String::as_str),
                    Some(expected_out),
                    "job_ended must carry outputs produced by the tail action"
                );
            }
        }
    }

    /// The step log is masked before it leaves the engine, in the step's own
    /// record and in the job log.
    #[tokio::test]
    async fn step_logs_are_masked() {
        let (result, _, _root) = run(&[step("Leak", "echo hunter2")]).await;
        assert!(!result.steps[0].log.contains("hunter2"));
        assert!(!result.log.contains("hunter2"));
        assert!(result.steps[0].log.contains("***"));
    }

    /// card_b6c6944d94cd's acceptance, on whatever daemon the host has —
    /// rootless included: the job's container writes to the workspace, the
    /// file is there on the host, and the cleanup that follows a job removes
    /// it. Who the job runs as is decided inside [`run_job_steps`], from the
    /// daemon, not by the caller.
    #[tokio::test]
    #[ignore = "needs a Docker daemon and the alpine:3.20 image"]
    async fn a_container_job_writes_to_its_workspace_on_any_daemon() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let name = format!("plombir-git-workspace-test-{}", std::process::id());
        let limits = crate::docker_job::JobLimits::default();
        let env = vec![("CI".to_string(), "true".to_string())];
        let mask = LogMask::new(&[]);
        let run = run_job_steps(
            &[step(
                "Write",
                "mkdir -p build && echo artefact > build/out.txt && id",
            )],
            &env,
            &workspace,
            Some(StepsImage {
                program: std::ffi::OsStr::new("docker"),
                name: &name,
                image: "alpine:3.20",
                limits: &limits,
            }),
            None,
            &mask,
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            JobSupport::default(),
            &mut Recorder::default(),
        )
        .await;
        assert_eq!(run.exit_code, 0, "{}", run.log);
        assert!(!run.log.contains("Permission denied"), "{}", run.log);
        assert_eq!(
            std::fs::read_to_string(workspace.join("build/out.txt")).unwrap(),
            "artefact\n"
        );
        std::fs::remove_dir_all(&workspace)
            .expect("what the job wrote is removable by the runner that cleans up");
    }

    /// The container half, on a real daemon: the steps of a job share one
    /// container — what one installs the next finds — and its workspace; a
    /// `$GITHUB_PATH` entry reaches the next step; a step that runs out of its
    /// timeout is killed with what it started while the container lives on for
    /// the `always()` step after it.
    #[tokio::test]
    #[ignore = "needs a Docker daemon and the alpine:3.20 image"]
    async fn steps_share_one_container_and_a_timeout_spares_it() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let temp = root.path().join("temp");
        std::fs::create_dir_all(&temp).unwrap();
        let name = format!("plombir-git-steps-test-{}", std::process::id());
        let limits = crate::docker_job::JobLimits::default();
        let env = vec![("CI".to_string(), "true".to_string())];
        // A rootless daemon maps the container's root onto this user, and this
        // user onto a subordinate id the workspace does not belong to.
        let (user, notice) = crate::docker_job::job_user(std::ffi::OsStr::new("docker")).await;
        assert_eq!(notice, None, "the daemon says what it is");
        let job = crate::docker_job::JobContainer {
            name: &name,
            image: "alpine:3.20",
            script: "",
            workspace: &workspace,
            user,
            variables: &env,
            limits: &limits,
            temp: Some(&temp),
            actions: None,
            network: None,
            tool_cache: None,
            proxy: None,
            home: Default::default(),
        };
        let started = match crate::docker_job::start_steps_container("docker", &job).await {
            Ok(started) => started,
            Err(failed) => panic!("the container did not start: {}", failed.log),
        };
        let mut slow = step(
            "Slow",
            "echo word=kept >> \"$GITHUB_OUTPUT\"; echo $$ > /tmp/slow.pid; sleep 600 & sleep 600",
        );
        slow.id = Some("slow".into());
        slow.timeout_minutes = Some(1);
        let mut after = step(
            "After",
            "if kill -0 \"$(cat /tmp/slow.pid)\" 2>/dev/null; then echo alive; else echo gone; fi\necho \"left ${{ steps.slow.outputs.word }}\"\necho \"given $PLOMBIR_GIT_GIVEN_NO_PROXY\"",
        );
        after.condition = Some("always()".into());
        after
            .env
            .insert(step_text::given_in("NO_PROXY"), "is ${CI}".into());
        let steps = [
            step("Install", "echo installed > /tmp/marker\necho artefact > out.txt\nmkdir -p /tmp/bin && printf '#!/bin/sh\\necho tool-ran\\n' > /tmp/bin/tool && chmod +x /tmp/bin/tool\necho /tmp/bin >> \"$GITHUB_PATH\""),
            step("Find", "cat /tmp/marker\ntool\necho \"workspace=$GITHUB_WORKSPACE\""),
            slow,
            after,
        ];
        let mask = LogMask::new(&[]);
        let mut recorder = Recorder::default();
        let begun = std::time::Instant::now();
        let result = run_steps(
            &StepRun {
                steps: &steps,
                job_env: &env,
                workspace: &workspace,
                temp: &temp,
                actions: &temp,
                fetched: &temp,
                backend: StepBackend::Docker {
                    program: std::ffi::OsStr::new("docker"),
                    container: &name,
                    path: started.path,
                    home: Default::default(),
                },
                mask: &mask,
                minute: std::time::Duration::from_secs(2),
                needs: &BTreeMap::new(),
                outputs: &BTreeMap::new(),
                secrets: None,
                support: JobSupport::default(),
            },
            &mut recorder,
        )
        .await;
        remove_container(std::ffi::OsStr::new("docker"), &name).await;

        assert!(result.steps[1].log.contains("installed"), "{}", result.log);
        assert!(result.steps[1].log.contains("tool-ran"), "{}", result.log);
        assert!(
            result.steps[1].log.contains("workspace=/workspace"),
            "{}",
            result.log
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("out.txt"))
                .unwrap()
                .trim(),
            "artefact",
            "the workspace is the one the host holds"
        );
        assert_eq!(result.steps[2].outcome, StepOutcome::Failure);
        assert!(
            result.steps[2].log.contains("timeout-minutes"),
            "{}",
            result.log
        );
        assert!(result.steps[3].log.contains("left kept"), "{}", result.log);
        assert!(
            result.steps[3].log.contains("given is true"),
            "{}",
            result.log
        );
        assert_eq!(
            result.steps[3].outcome,
            StepOutcome::Success,
            "{}",
            result.log
        );
        assert!(
            result.steps[3].log.contains("gone"),
            "the timed-out step's process group was killed: {}",
            result.log
        );
        assert!(begun.elapsed() < std::time::Duration::from_secs(120));
    }

    async fn run_with(
        steps: &[StepSpec],
        needs: &BTreeMap<String, NeededJob>,
        outputs: &BTreeMap<String, String>,
        job_env: Vec<(String, String)>,
    ) -> (StepsResult, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let temp = root.path().join("temp");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        let mask = LogMask::new(&["hunter2".to_string()]);
        let result = run_steps(
            &StepRun {
                steps,
                job_env: &job_env,
                workspace: &workspace,
                temp: &temp,
                actions: &temp,
                fetched: &temp,
                backend: StepBackend::Local,
                mask: &mask,
                minute: MINUTE,
                needs,
                outputs,
                secrets: None,
                support: JobSupport::default(),
            },
            &mut Silent,
        )
        .await;
        (result, root)
    }

    /// card_5e09bc40b020: no shell reads a step's `working-directory`, so the
    /// `${NAME}` the translation wrote there — `${{ matrix.dir }}` became
    /// `${MATRIX_DIR}` — is replaced before the directory is used, from the
    /// job's variables and never the step's own `env:`; and what it became is
    /// what has to stay inside the workspace.
    #[tokio::test]
    async fn a_working_directory_reads_the_values_its_expressions_became() {
        let mut make = step("Make", "mkdir -p from-matrix/deeper");
        make.shell = Some("sh".into());
        let mut matrix = step("Matrix", "echo \"in=[$(basename \"$PWD\")]\"");
        matrix.working_directory = Some("${MATRIX_DIR}/${MATRIX_SUB}".into());
        // The step's own `env:` is not where `${{ matrix.dir }}` comes from.
        matrix.env.insert("MATRIX_DIR".into(), "elsewhere".into());
        let mut climbing = step("Climb", "pwd");
        climbing.working_directory = Some("${INPUT_DIR}".into());
        climbing.continue_on_error = true;
        let mut env = job_env();
        env.extend([
            ("MATRIX_DIR".to_string(), "from-matrix".to_string()),
            ("MATRIX_SUB".to_string(), "deeper".to_string()),
            ("INPUT_DIR".to_string(), "../..".to_string()),
        ]);
        let (result, _root) = run_with(
            &[make, matrix, climbing],
            &BTreeMap::new(),
            &BTreeMap::new(),
            env,
        )
        .await;
        assert_eq!(result.steps[1].exit_code, Some(0), "{}", result.log);
        assert!(
            result.steps[1].log.contains("in=[deeper]"),
            "{}",
            result.steps[1].log
        );
        assert_eq!(result.steps[2].exit_code, None, "{}", result.log);
        assert!(
            result.steps[2]
                .log
                .contains("working-directory `../..` must stay inside the workspace"),
            "{}",
            result.steps[2].log
        );
    }

    /// card_201c1acaec2e: what a step or a needed job left goes into a later
    /// step's `env:` and `working-directory:` as text. `${NAME}` in it is not
    /// the translation's, and names no variable of the job.
    #[tokio::test]
    async fn an_output_names_no_variable_of_the_job() {
        let title = with_id(
            step(
                "Title",
                "echo 'title=${DEPLOY_KEY}' >> \"$GITHUB_OUTPUT\"\nmkdir -p '${DEPLOY_KEY}'",
            ),
            "t",
        );
        let mut read = step(
            "Read",
            "echo \"in=[$(basename \"$PWD\")] step=[$STEP] needed=[$NEEDED] key=[$KEY]\"",
        );
        read.working_directory = Some("${{ steps.t.outputs.title }}".into());
        read.env.extend([
            ("STEP".into(), "${{ steps.t.outputs.title }}".into()),
            ("NEEDED".into(), "${{ needs.a.outputs.title }}".into()),
            ("KEY".into(), "${DEPLOY_KEY}".into()),
        ]);
        let needs = BTreeMap::from([(
            "a".to_string(),
            NeededJob {
                result: "success".into(),
                outputs: BTreeMap::from([("title".into(), "<${DEPLOY_KEY}>".into())]),
            },
        )]);
        let mut env = job_env();
        env.push(("DEPLOY_KEY".into(), "filled-in".into()));
        let (result, _root) = run_with(&[title, read], &needs, &BTreeMap::new(), env).await;
        assert!(
            result.steps[1].log.contains(
                "in=[${DEPLOY_KEY}] step=[${DEPLOY_KEY}] needed=[<${DEPLOY_KEY}>] key=[filled-in]"
            ),
            "{}",
            result.log
        );
    }

    /// A sealed text is filled in to itself, alone and wherever it is put —
    /// also when the text after it completes the reference it begins.
    #[test]
    fn a_sealed_text_is_filled_in_to_itself() {
        let visible = BTreeMap::from([
            (DOLLAR_PLACEHOLDER.to_string(), "$".to_string()),
            ("KEY".to_string(), "filled-in".to_string()),
        ]);
        for text in ["", "plain", "$", "${KEY}", "$${KEY}$", "${{ x }}", "${"] {
            let sealed = seal_placeholders(text);
            assert_eq!(expand_placeholders(&sealed, &visible, &Room::new()), text);
            assert_eq!(open_placeholders(&sealed), text);
            assert_eq!(
                expand_placeholders(&format!("${{KEY}}{sealed}{{KEY}}"), &visible, &Room::new()),
                format!("filled-in{text}{{KEY}}")
            );
        }
        assert_eq!(
            fill_placeholders(
                "${KEY} ${OTHER} $KEY",
                &BTreeMap::from([("KEY".to_string(), "${OTHER}".to_string())]),
                |_| true
            ),
            "${OTHER} ${OTHER} $KEY",
            "only the names it holds, and each once"
        );
        let left = std::cell::Cell::new(5usize);
        assert_eq!(
            fill_placeholders(
                "${KEY}-${KEY}-${KEY}${OTHER}",
                &BTreeMap::from([("KEY".to_string(), "ab".to_string())]),
                |bytes| {
                    let rest = left.get().checked_sub(bytes);
                    left.set(rest.unwrap_or_default());
                    rest.is_some()
                }
            ),
            "ab-ab-${OTHER}",
            "nothing is written past the room there is"
        );
    }

    fn with_id(mut spec: StepSpec, id: &str) -> StepSpec {
        spec.id = Some(id.into());
        spec
    }

    /// card_5013aa8fca9e: what a step writes to `$GITHUB_OUTPUT` is what a
    /// later step reads as `steps.<id>.outputs.*` — in its script, its `env:`
    /// and its `if:` — and the job's own `outputs:` are resolved from them
    /// after the last step, masked.
    #[tokio::test]
    async fn step_outputs_reach_later_steps_and_the_jobs_outputs() {
        let mut gate = step("Gate", "echo gated-in");
        gate.condition = Some("steps.version.outputs.channel == 'stable'".into());
        let mut skipped = step("Skipped", "echo never");
        skipped.condition = Some("steps.version.outputs.channel == 'nightly'".into());
        let mut reader = step("Read", "echo \"script=${{ steps.version.outputs.number }}\"\necho \"env=$FROM_ENV\"\necho \"outcome=${{ steps.version.outcome }}\"");
        reader.env.insert(
            "FROM_ENV".into(),
            "${{ steps.version.outputs.notes }}".into(),
        );
        let steps = [
            with_id(
                step(
                    "Version",
                    "echo number=1.2.3 >> \"$GITHUB_OUTPUT\"\necho channel=stable >> \"$GITHUB_OUTPUT\"\nprintf 'notes<<END\\nline one\\nline two\\nEND\\n' >> \"$GITHUB_OUTPUT\"\necho secret=hunter2 >> \"$GITHUB_OUTPUT\"",
                ),
                "version",
            ),
            reader,
            gate,
            skipped,
        ];
        let outputs = BTreeMap::from([
            (
                "version".to_string(),
                "v${{ steps.version.outputs.number }}".to_string(),
            ),
            (
                "leak".to_string(),
                "${{ steps.version.outputs.secret }}".to_string(),
            ),
        ]);
        let (result, _root) = run_with(&steps, &BTreeMap::new(), &outputs, job_env()).await;
        assert_eq!(result.exit_code, 0, "{}", result.log);
        let read = &result.steps[1].log;
        assert!(read.contains("script=1.2.3"), "{read}");
        assert!(read.contains("env=line one\nline two"), "{read}");
        assert!(read.contains("outcome=success"), "{read}");
        assert_eq!(result.steps[2].outcome, StepOutcome::Success);
        assert_eq!(result.steps[3].outcome, StepOutcome::Skipped);
        assert_eq!(
            result.outputs,
            BTreeMap::from([
                ("leak".to_string(), "***".to_string()),
                ("version".to_string(), "v1.2.3".to_string()),
            ]),
            "the job's outputs are resolved and masked"
        );
    }

    /// card_93fe2ee7c26d: what a call left is put together of what its jobs did,
    /// within what a job may leave, and none of those jobs stays among the needed.
    #[test]
    fn the_outputs_of_a_call_are_made_of_those_of_its_jobs() {
        let job = |result: &str, outputs: &[(&str, &str)]| NeededJob {
            result: result.into(),
            outputs: outputs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        };
        let output = |name: &str| CallText::Output {
            job: "deploy/ship".into(),
            name: name.into(),
        };
        let calls = |pieces: Vec<CallText>| {
            NeededCalls(BTreeMap::from([(
                "deploy".to_owned(),
                CallOutputs::from([("url".to_owned(), pieces)]),
            )]))
        };
        let needs = BTreeMap::from([("deploy".to_owned(), "build/deploy".to_owned())]);
        // W14HC-R2: what had been made by the time it ended, and nothing of a call
        // that was skipped, however much its file says of it.
        for (ended, url) in [
            ("success", Some("on a.b")),
            ("failure", Some("on a.b")),
            ("cancelled", Some("on a.b")),
            ("skipped", None),
        ] {
            let calls = calls(vec![
                CallText::Text("on ".into()),
                output("host"),
                output("later"),
            ]);
            let read = calls.reads(&needs).into_iter().map(|(alias, name)| {
                let left = match name.as_str() {
                    "build/deploy" => job(ended, &[]),
                    _ => job("success", &[("host", "a.b")]),
                };
                (alias, left)
            });
            let left = calls.fill(read.collect()).unwrap();
            let read = left["deploy"].outputs.get("url").map(String::as_str);
            assert_eq!(read, url, "{ended}");
        }
        let big = "x".repeat(MAX_JOB_OUTPUT_BYTES / 2 + 1);
        let left = |calls: &NeededCalls| {
            let read = calls.reads(&needs);
            let left = read
                .iter()
                .map(|(alias, name)| {
                    let left = match name.as_str() {
                        "build/deploy" => job("failure", &[]),
                        _ => job("skipped", &[("Host", "a.b"), ("big", &big)]),
                    };
                    (alias.clone(), left)
                })
                .collect();
            calls.fill(left)
        };

        let said = calls(vec![
            CallText::Text("https://".into()),
            output("host"),
            output("nothing"),
            CallText::Text("/".into()),
            CallText::Result("deploy/ship".into()),
        ]);
        assert_eq!(
            left(&said).unwrap(),
            BTreeMap::from([(
                "deploy".to_owned(),
                job("failure", &[("url", "https://a.b/skipped")])
            )])
        );
        assert!(left(&calls(vec![output("big")])).is_ok());
        // W14HC-N1: with the name, as the outputs of a job are.
        let text = |bytes: usize| calls(vec![CallText::Text("x".repeat(bytes))]);
        assert!(left(&text(MAX_JOB_OUTPUT_BYTES - "url".len())).is_ok());
        assert!(left(&text(MAX_JOB_OUTPUT_BYTES - "url".len() + 1)).is_err());
        let refused = left(&calls(vec![output("big"), output("big")])).unwrap_err();
        assert!(
            refused.contains("`deploy`")
                && refused.contains("`url`")
                && refused.contains("1048576 bytes"),
            "{refused}"
        );
    }

    /// What a needed job left is read in a step and in a job variable.
    #[tokio::test]
    async fn needs_outputs_reach_the_steps_and_the_job_variables() {
        let needs = BTreeMap::from([(
            "build".to_string(),
            NeededJob {
                result: "success".into(),
                outputs: BTreeMap::from([("version".to_string(), "4.5.6".to_string())]),
            },
        )]);
        let mut env = job_env();
        env.push((
            "JOB_VERSION".into(),
            "${{ needs.build.outputs.version }}".into(),
        ));
        let mut deploy = step(
            "Deploy",
            "echo \"step=${{ needs.build.outputs.version }} job=$JOB_VERSION result=${{ needs.build.result }}\"",
        );
        deploy.condition = Some("needs.build.result == 'success'".into());
        let (result, _root) = run_with(&[deploy], &needs, &BTreeMap::new(), env).await;
        assert!(
            result.steps[0]
                .log
                .contains("step=4.5.6 job=4.5.6 result=success"),
            "{}",
            result.log
        );
    }

    /// An output that takes the job past its 1 MiB fails the step that wrote
    /// it, naming the key — it is refused, never cut.
    #[tokio::test]
    async fn outputs_past_the_budget_fail_the_step_by_name() {
        let steps = [
            with_id(step("Half", "head -c 600000 /dev/zero | tr '\\0' a | sed 's/^/first=/' >> \"$GITHUB_OUTPUT\"; echo >> \"$GITHUB_OUTPUT\""), "half"),
            with_id(step("Over", "head -c 600000 /dev/zero | tr '\\0' b | sed 's/^/second=/' >> \"$GITHUB_OUTPUT\"; echo >> \"$GITHUB_OUTPUT\""), "over"),
        ];
        let (result, _root) = run_with(&steps, &BTreeMap::new(), &BTreeMap::new(), job_env()).await;
        assert_eq!(
            result.steps[0].outcome,
            StepOutcome::Success,
            "{}",
            result.log
        );
        assert_eq!(result.steps[1].outcome, StepOutcome::Failure);
        assert!(
            result.steps[1]
                .log
                .contains("$GITHUB_OUTPUT `second` takes the job's outputs past"),
            "{}",
            result.steps[1].log
        );
    }

    /// Forwarding a step's outputs through a summary step (as composite and
    /// `pre` + `continue-on-error` JS actions do) releases the inner step's
    /// outputs once no later step reads them, so 8 × 80 KiB (640 KiB, > half
    /// of the 1 MiB budget, each under Linux's 128 KiB single-env limit) does
    /// not double-count against the 1 MiB job budget. When a later step still
    /// reads the inner step's outputs directly, both stay counted and the limit
    /// still bites.
    #[tokio::test]
    async fn forwarded_step_outputs_do_not_double_count_against_job_budget() {
        let mut produce_lines = Vec::new();
        let mut forward_lines = Vec::new();
        let mut forward_env = BTreeMap::new();
        let mut read_parts = Vec::new();
        for i in 0..8 {
            produce_lines.push(format!(
                "head -c 80000 /dev/zero | tr '\\0' a | sed 's/^/p{i}=/' >> \"$GITHUB_OUTPUT\"; echo >> \"$GITHUB_OUTPUT\""
            ));
            forward_env.insert(
                format!("PLOMBIR_GIT_ACTION_OUTPUT_{i}"),
                format!("${{{{ steps.__step_inner.outputs.p{i} }}}}"),
            );
            forward_lines.push(format!(
                "printf 'p{i}=%s\\n' \"$PLOMBIR_GIT_ACTION_OUTPUT_{i}\" >> \"$GITHUB_OUTPUT\""
            ));
            read_parts.push(format!("${{{{ steps.caller.outputs.p{i} }}}}"));
        }
        let produce = with_id(step("Inner", &produce_lines.join("\n")), "__step_inner");
        let mut forward = with_id(
            step("Outputs of ./act", &forward_lines.join("\n")),
            "caller",
        );
        forward.env = forward_env;
        let check = step(
            "Read",
            &format!(
                "n=$(printf '%s' \"{}\" | wc -c | tr -d ' '); echo \"total=$n\"",
                read_parts.join("")
            ),
        );

        let (ok, _root) = run_with(
            &[produce.clone(), forward.clone(), check],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_eq!(ok.exit_code, 0, "{}", ok.log);
        assert!(
            ok.steps[2].log.contains("total=640000"),
            "{}",
            ok.steps[2].log
        );

        // If a later step still reads `__step_inner.outputs.p0`, its 640 KiB stay
        // live alongside `caller.outputs.*` -> 1.28 MiB > 1 MiB must fail.
        let still_reads_inner = step(
            "ReadBoth",
            "printf '%s%s' \"${{ steps.__step_inner.outputs.p0 }}\" \"${{ steps.caller.outputs.p0 }}\" | wc -c",
        );
        let (over, _root) = run_with(
            &[produce, forward, still_reads_inner],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_ne!(over.exit_code, 0, "{}", over.log);
        assert_eq!(over.steps[1].outcome, StepOutcome::Failure);
        assert!(
            over.steps[1].log.contains("takes the job's outputs past"),
            "{}",
            over.steps[1].log
        );
    }

    /// Review 309 (#1, high):
    /// 1. A user step reading `${{ steps.produce.outputs.k }}` in `env:` must
    ///    never release `produce`'s outputs for later `steps.produce.outputs.*`.
    /// 2. Even after a synthetic `Outputs of ...` step, a later `steps.<id>.outputs.*`,
    ///    `steps['<id>']['outputs']['k']`, or `steps.<id>.outputs` must keep
    ///    those outputs alive.
    #[tokio::test]
    async fn user_step_reading_outputs_does_not_clear_outputs_for_wildcard_or_bracket_if() {
        let produce = with_id(
            step("Produce", "echo 'k=match' >> \"$GITHUB_OUTPUT\""),
            "produce",
        );
        let mut use_env = with_id(step("UseEnv", "echo \"v=$V\""), "use_env");
        use_env
            .env
            .insert("V".into(), "${{ steps.produce.outputs.k }}".into());

        // 1. User step + standalone wildcard filter (failed before fix #1).
        let mut check_wild = with_id(step("CheckWild", "echo 'WILD_OK'"), "check_wild");
        check_wild.condition = Some("contains(steps.produce.outputs.*, 'match')".into());
        let (res, _root) = run_with(
            &[produce.clone(), use_env.clone(), check_wild.clone()],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_eq!(res.exit_code, 0, "{}", res.log);
        assert_eq!(res.steps[2].outcome, StepOutcome::Success, "{}", res.log);
        assert!(res.steps[2].log.contains("WILD_OK"), "{}", res.log);

        // 2. Synthetic `Outputs of ...` step + standalone wildcard filter.
        let mut synth = with_id(
            step(
                "Outputs of ./act",
                "echo \"k=$PLOMBIR_GIT_ACTION_OUTPUT_0\" >> \"$GITHUB_OUTPUT\"",
            ),
            "caller",
        );
        synth.env.insert(
            "PLOMBIR_GIT_ACTION_OUTPUT_0".into(),
            "${{ steps.produce.outputs.k }}".into(),
        );
        let (res2, _root) = run_with(
            &[produce.clone(), synth.clone(), check_wild],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_eq!(res2.exit_code, 0, "{}", res2.log);
        assert_eq!(res2.steps[2].outcome, StepOutcome::Success, "{}", res2.log);
        assert!(res2.steps[2].log.contains("WILD_OK"), "{}", res2.log);

        // 3. Synthetic `Outputs of ...` step + bracket notation `steps['produce']['outputs']['k']`.
        let mut check_bracket = with_id(step("CheckBracket", "echo 'BRACKET_OK'"), "check_bracket");
        check_bracket.condition = Some("steps['produce']['outputs']['k'] == 'match'".into());
        let (res3, _root) = run_with(
            &[produce, synth, check_bracket],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_eq!(res3.exit_code, 0, "{}", res3.log);
        assert_eq!(res3.steps[2].outcome, StepOutcome::Success, "{}", res3.log);
        assert!(res3.steps[2].log.contains("BRACKET_OK"), "{}", res3.log);

        // 4. A normal user step (not synthetic `Outputs of ...`) reading another
        // step's 640 KiB outputs in `env:` and writing 640 KiB of its own must
        // NOT release the earlier step's outputs — total 1.28 MiB hits the 1 MiB
        // budget.
        let mut p_lines = Vec::new();
        let mut u_lines = Vec::new();
        let mut u_env = BTreeMap::new();
        for i in 0..8 {
            p_lines.push(format!(
                "head -c 80000 /dev/zero | tr '\\0' a | sed 's/^/p{i}=/' >> \"$GITHUB_OUTPUT\"; echo >> \"$GITHUB_OUTPUT\""
            ));
            u_env.insert(
                format!("PLOMBIR_GIT_ACTION_OUTPUT_{i}"),
                format!("${{{{ steps.big_src.outputs.p{i} }}}}"),
            );
            u_lines.push(format!(
                "printf 'q{i}=%s\\n' \"$PLOMBIR_GIT_ACTION_OUTPUT_{i}\" >> \"$GITHUB_OUTPUT\""
            ));
        }
        let big_src = with_id(step("BigSrc", &p_lines.join("\n")), "big_src");
        let mut user_fwd = with_id(step("UserCopy", &u_lines.join("\n")), "user_copy");
        user_fwd.env = u_env;
        let (res4, _root) = run_with(
            &[big_src, user_fwd],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_ne!(res4.exit_code, 0, "{}", res4.log);
        assert_eq!(res4.steps[1].outcome, StepOutcome::Failure);
        assert!(
            res4.steps[1].log.contains("takes the job's outputs past"),
            "{}",
            res4.steps[1].log
        );
    }

    #[tokio::test]
    async fn wildcard_keeps_user_double_underscore_ids_alongside_generated_ids() {
        let mut hidden = with_id(step("Set up", "exit 1"), "__action2");
        hidden.continue_on_error = true;
        let user = with_id(step("Build", "echo ok"), "__build");
        let mut check = step("Check", "echo found");
        check.condition = Some(
            "contains(steps.*.outcome, 'success') && !contains(steps.*.outcome, 'failure')".into(),
        );
        let (res, _) = run_with(
            &[hidden, user, check],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_eq!(res.steps[2].outcome, StepOutcome::Success, "{}", res.log);
    }

    /// Review 309 (#7.1): synthetic `__...` step ids (Set up, Pre, Check status,
    /// internal composite steps) are hidden from `steps.*` wildcard filters while
    /// remaining directly addressable via `steps.__step1.outcome`.
    #[tokio::test]
    async fn synthetic_double_underscore_step_ids_are_hidden_from_steps_wildcard() {
        let internal = with_id(step("Set up", "exit 1"), "__step1");
        let mut internal = internal;
        internal.continue_on_error = true;
        let user = with_id(step("User", "echo ok"), "build");
        let mut check_wild = step("CheckWild", "echo 'NO_SYNTHETIC_FAILURE'");
        check_wild.condition = Some(
            "!contains(steps.*.outcome, 'failure') && steps.__step1.outcome == 'failure' && contains(steps.*.outcome, 'success')"
                .into(),
        );
        let (res, _root) = run_with(
            &[internal, user, check_wild],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_eq!(res.exit_code, 0, "{}", res.log);
        assert_eq!(res.steps[2].outcome, StepOutcome::Success, "{}", res.log);
        assert!(
            res.steps[2].log.contains("NO_SYNTHETIC_FAILURE"),
            "{}",
            res.log
        );
    }

    /// `::set-output` is the workflow command GitHub disabled; a step that
    /// prints one fails saying so instead of setting nothing silently.
    #[tokio::test]
    async fn the_set_output_command_fails_its_step_by_name() {
        let (result, _root) = run_with(
            &[step("Old", "echo '::set-output name=version::1.0'")],
            &BTreeMap::new(),
            &BTreeMap::new(),
            job_env(),
        )
        .await;
        assert_eq!(result.steps[0].outcome, StepOutcome::Failure);
        assert!(
            result.steps[0].log.contains("$GITHUB_OUTPUT instead"),
            "{}",
            result.log
        );
    }

    /// A step's output is a log. What it prints, which may be somebody else's
    /// text, sets nothing for the next step and does not switch masking off.
    #[tokio::test]
    async fn a_command_printed_in_a_log_changes_nothing_for_the_next_step() {
        let steps = [
            step(
                "Print",
                "echo '::add-mask::opensesame'\n\
                 echo '::stop-commands::halt'\n\
                 echo '::add-mask::openbarley'\n\
                 echo '::set-env name=DEPLOY::printed'\n\
                 echo '::set-env name=PRINTED::printed'\n\
                 echo '::add-path::/printed/bin'\n\
                 echo '::save-state name=printed::printed'",
            ),
            step(
                "Read",
                "echo \"deploy=$DEPLOY printed=[${PRINTED:-}] state=[${STATE_printed:-}]\"\n\
                 case \":$PATH:\" in *printed*) echo path=changed;; *) echo path=kept;; esac\n\
                 echo opensesame openbarley",
            ),
        ];
        let (result, _root) = run_with(&steps, &BTreeMap::new(), &BTreeMap::new(), job_env()).await;
        assert_eq!(result.exit_code, 0, "{}", result.log);
        let read = &result.steps[1].log;
        assert!(
            read.contains("deploy=staging printed=[] state=[]"),
            "{read}"
        );
        assert!(read.contains("path=kept"), "{read}");
        assert!(read.contains("*** ***"), "{read}");
    }

    #[test]
    fn runtime_keys_are_read_by_their_github_spelling() {
        assert_eq!(
            RuntimeKey::parse("steps.my-step.outputs.my_value"),
            Some(RuntimeKey::StepOutput {
                step: "my-step".into(),
                name: "my_value".into()
            })
        );
        assert_eq!(
            RuntimeKey::parse("needs.build.result"),
            Some(RuntimeKey::NeedsResult("build".into()))
        );
        for not_runtime in [
            "steps.x",
            "steps.1x.outcome",
            "needs.a.outputs",
            "env.X",
            "steps.x.outputs.a.b",
        ] {
            assert_eq!(RuntimeKey::parse(not_runtime), None, "{not_runtime}");
        }
    }

    /// What makes a field one that only a runner of
    /// [`TEXT_OUTPUTS_PROTOCOL`] fills in: a text somebody's step wrote, not a
    /// word of the engine's.
    #[test]
    fn a_field_takes_an_output_only_where_it_reads_one() {
        for (text, takes) in [
            ("${{ steps.t.outputs.title }}", true),
            ("a-${{needs.a.outputs.b}}-c", true),
            ("${{ steps.t.outcome }}/${{ steps.t.outputs.title }}", true),
            ("${{ steps.t.outcome }}${{ needs.a.result }}", false),
            ("${INPUT_TARGET}", false),
            ("steps.t.outputs.title", false),
            ("${{ steps.t.outputs.title", false),
            ("", false),
        ] {
            assert_eq!(takes_an_output(text), takes, "{text}");
        }
    }

    #[test]
    fn env_files_parse_both_forms_and_refuse_what_they_cannot_mean() {
        assert_eq!(
            parse_env_file("A=1\n\nB=x=y\nC<<END\none\ntwo\nEND\n").unwrap(),
            [
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "x=y".to_string()),
                ("C".to_string(), "one\ntwo".to_string()),
            ]
        );
        for (text, named) in [
            ("nonsense\n", "expected `NAME=value`"),
            ("1A=x\n", "not a valid variable name"),
            ("A<<END\nnever closed\n", "never closed"),
            ("PATH=/evil\n", "$GITHUB_PATH instead"),
            ("CI_JOB_TOKEN=x\n", "set by the runner"),
            ("PLOMBIR_GIT_DOLLAR=x\n", "set by the runner"),
            ("PLOMBIR_GIT_WRITTEN_A=x\n", "set by the runner"),
            ("PLOMBIR_GIT_GIVEN_A=x\n", "set by the runner"),
        ] {
            let error = parse_env_file(text).expect_err(text);
            assert!(error.contains(named), "{text:?}: {error}");
        }
    }

    /// card_3f27f72f562b
    #[test]
    fn an_action_saves_its_state_under_any_name() {
        let saved = parse_state_file("cache.hit=1\nmade by=2\n1st<<E\na\nb\nE\nдата=3\n");
        let of = |name: &str, value: &str| (name.to_string(), value.to_string());
        assert_eq!(
            saved.unwrap(),
            [
                of("cache.hit", "1"),
                of("made by", "2"),
                of("1st", "a\nb"),
                of("дата", "3")
            ]
        );
        for text in ["=1\n", "a\0b=1\n"] {
            let error = parse_state_file(text).unwrap_err();
            assert!(error.contains("name of a saved state"), "{error}");
        }
    }
}

/// `services:` on a real daemon (card_bc6676ec0ae3). Ignored like the other
/// container tests: they need Docker and the `postgres:17-alpine` image, and
/// run with `--ignored` where both are there.
#[cfg(all(test, target_os = "linux"))]
mod services_docker_tests {
    use super::*;
    use crate::ci_services::{ServiceSpec, ServicesRun, OWNER_LABEL};

    const IMAGE: &str = "postgres:17-alpine";

    fn step(name: &str, run: &str) -> StepSpec {
        StepSpec {
            name: name.into(),
            id: None,
            run: run.into(),
            shell: Some("sh".into()),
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

    fn postgres() -> ServiceSpec {
        ServiceSpec {
            key: "postgres".into(),
            image: IMAGE.into(),
            env: BTreeMap::from([("POSTGRES_PASSWORD".into(), "${PG_PASSWORD}".into())]),
            ports: Vec::new(),
            credentials: None,
            health: crate::ci_services::parse_health_options(
                "--health-cmd 'pg_isready -U postgres' --health-interval 1s --health-timeout 5s \
                 --health-retries 60",
            )
            .unwrap(),
        }
    }

    /// What the daemon still holds of `owner`'s services: containers and
    /// networks carrying its label.
    fn leftovers(owner: &str) -> Vec<String> {
        let filter = format!("label={OWNER_LABEL}={owner}");
        let list = |args: &[&str]| {
            let output = std::process::Command::new("docker")
                .args(args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let mut left = list(&["ps", "-aq", "--filter", &filter]);
        left.extend(list(&["network", "ls", "-q", "--filter", &filter]));
        left
    }

    fn docker(args: &[&str]) -> Vec<String> {
        let output = std::process::Command::new("docker")
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    /// The volumes Docker made for the containers of the job `owner`: its own and
    /// those of its services.
    fn volumes_of(owner: &str) -> Vec<String> {
        let filter = format!("label={OWNER_LABEL}={owner}");
        let mut containers = docker(&["ps", "-aq", "--filter", &filter]);
        containers.push(owner.to_string());
        let format = "{{range .Mounts}}{{if eq .Type \"volume\"}}{{.Name}} {{end}}{{end}}";
        let mut inspect = vec!["inspect", "--format", format];
        inspect.extend(containers.iter().map(String::as_str));
        docker(&inspect)
    }

    /// card_c7b38f126751: a `VOLUME` of an image is a volume without a name for
    /// each of its containers, and nobody else removes it.
    fn assert_removed(volumes: &[String]) {
        assert_eq!(volumes.len(), 2, "the job's and the service's: {volumes:?}");
        let mut left = docker(&["volume", "ls", "-q"]);
        left.retain(|volume| volumes.contains(volume));
        assert_eq!(left, Vec::<String>::new(), "volumes outlived the job");
    }

    /// Looks up the volumes of the job while its first step runs.
    struct Volumes<'a> {
        owner: &'a str,
        found: Vec<String>,
    }

    impl StepReporter for Volumes<'_> {
        async fn started(&mut self, _number: usize) {
            self.found = volumes_of(self.owner);
        }
        async fn finished(&mut self, _result: &StepResult) {}
        fn job_ended(&mut self, _exit_code: i32, _outputs: &BTreeMap<String, String>) {}
    }

    struct Job {
        _root: tempfile::TempDir,
        workspace: PathBuf,
        name: String,
        limits: crate::docker_job::JobLimits,
        env: Vec<(String, String)>,
    }

    fn job(tag: &str) -> Job {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        Job {
            _root: root,
            workspace,
            name: format!("plombir-git-services-test-{tag}-{}", std::process::id()),
            limits: crate::docker_job::JobLimits::default(),
            env: vec![
                ("CI".to_string(), "true".to_string()),
                ("PG_PASSWORD".to_string(), "hunter2".to_string()),
            ],
        }
    }

    async fn run(
        job: &Job,
        steps: &[StepSpec],
        specs: &[ServiceSpec],
        reporter: &mut impl StepReporter,
    ) -> JobRun {
        let mask = LogMask::new(&["hunter2".to_string()]);
        run_job_steps(
            steps,
            &job.env,
            &job.workspace,
            Some(StepsImage {
                program: std::ffi::OsStr::new("docker"),
                name: &job.name,
                image: IMAGE,
                limits: &job.limits,
            }),
            Some(ServicesRun {
                program: std::ffi::OsStr::new("docker"),
                owner: &job.name,
                specs,
                limits: &job.limits,
                health_timeout: std::time::Duration::from_secs(120),
            }),
            &mask,
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            JobSupport::default(),
            reporter,
        )
        .await
    }

    /// The acceptance of the card: the job's first step reaches the service by
    /// its key, because the job waited for it to be healthy — `pg_isready`
    /// answers "no response" to a database still running `initdb`, so a job
    /// that did not wait fails here. Nothing is left on the daemon after.
    #[tokio::test]
    #[ignore = "needs a Docker daemon and the postgres:17-alpine image"]
    async fn a_step_reaches_a_healthy_service_by_its_key_and_nothing_is_left() {
        let job = job("healthy");
        let mut volumes = Volumes {
            owner: &job.name,
            found: Vec::new(),
        };
        let result = run(
            &job,
            &[step("Ready", "pg_isready -h postgres -U postgres")],
            &[postgres()],
            &mut volumes,
        )
        .await;

        assert_eq!(result.exit_code, 0, "{}", result.log);
        assert!(
            result.log.contains("service postgres is healthy"),
            "{}",
            result.log
        );
        assert!(!result.log.contains("hunter2"), "{}", result.log);
        assert_eq!(
            leftovers(&job.name),
            Vec::<String>::new(),
            "services outlived the job"
        );
        assert_removed(&volumes.found);
    }

    /// Reports when the first step starts, so the test can cancel the job while
    /// its services are up.
    struct StartSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl StepReporter for StartSignal {
        async fn started(&mut self, _number: usize) {
            if let Some(signal) = self.0.take() {
                // The test may already have stopped listening; nothing to do.
                match signal.send(()) {
                    Ok(()) | Err(()) => {}
                }
            }
        }
        async fn finished(&mut self, _result: &StepResult) {}
        fn job_ended(&mut self, _exit_code: i32, _outputs: &BTreeMap<String, String>) {}
    }

    /// A job cancelled mid-step — its future dropped, as a timeout or a
    /// cancellation does in both runners — leaves neither its services nor
    /// their network once the runner has removed the job's container by name.
    #[tokio::test]
    #[ignore = "needs a Docker daemon and the postgres:17-alpine image"]
    async fn a_cancelled_job_leaves_no_service_and_no_network() {
        let job = job("cancelled");
        let (signal, started) = tokio::sync::oneshot::channel();
        let mut reporter = StartSignal(Some(signal));
        let steps = [step("Forever", "sleep 600")];
        let specs = [postgres()];
        tokio::select! {
            result = run(&job, &steps, &specs, &mut reporter) => {
                panic!("the job ended before it was cancelled: {}", result.log)
            }
            _ = started => {}
        }
        assert!(
            !leftovers(&job.name).is_empty(),
            "the services were not running while the step was"
        );
        let volumes = volumes_of(&job.name);
        // What both runners do after dropping the job's future.
        remove_container(std::ffi::OsStr::new("docker"), &job.name).await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let left = leftovers(&job.name);
            if left.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a cancelled job left {left:?} behind"
            );
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        assert_removed(&volumes);
    }
}

#[cfg(all(test, unix))]
mod cache_protocol_12_tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeCaches {
        #[allow(clippy::type_complexity)]
        restores: Mutex<Vec<(String, Vec<String>, Vec<String>, bool)>>,
        saves: Mutex<Vec<(String, Vec<String>)>>,
        reply: Mutex<Vec<Result<Option<CacheRestoreOutcome>, String>>>,
    }

    impl FakeCaches {
        fn new(replies: Vec<Result<Option<CacheRestoreOutcome>, String>>) -> Self {
            Self {
                restores: Mutex::new(Vec::new()),
                saves: Mutex::new(Vec::new()),
                reply: Mutex::new(replies.into_iter().rev().collect()),
            }
        }
    }

    impl BuiltInCaches for FakeCaches {
        fn restore<'a>(&'a self, _key: &'a str, _paths: &'a [String]) -> CacheAnswer<'a, bool> {
            Box::pin(async { Ok(false) })
        }

        fn restore_versioned<'a>(
            &'a self,
            key: &'a str,
            restore_keys: &'a [String],
            paths: &'a [String],
            lookup_only: bool,
        ) -> CacheAnswer<'a, Option<CacheRestoreOutcome>> {
            self.restores.lock().unwrap().push((
                key.to_owned(),
                restore_keys.to_vec(),
                paths.to_vec(),
                lookup_only,
            ));
            let next = self.reply.lock().unwrap().pop().unwrap_or(Ok(None));
            Box::pin(async move { next })
        }

        fn save_versioned<'a>(
            &'a self,
            key: &'a str,
            paths: &'a [String],
        ) -> CacheAnswer<'a, bool> {
            self.saves
                .lock()
                .unwrap()
                .push((key.to_owned(), paths.to_vec()));
            Box::pin(async { Ok(true) })
        }
    }

    fn run_step(name: &str, run: &str, condition: Option<&str>) -> StepSpec {
        StepSpec {
            name: name.into(),
            id: None,
            run: run.into(),
            shell: Some("sh".into()),
            working_directory: None,
            env: BTreeMap::new(),
            continue_on_error: false,
            timeout_minutes: None,
            condition: condition.map(str::to_owned),
            secrets: BTreeSet::new(),
            action: None,
            reads_env: None,
        }
    }

    #[tokio::test]
    async fn versioned_cache_restore_save_and_step_hash_files_work() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("Cargo.lock"), b"lock-1").unwrap();
        let expected_hash = crate::hash_files::hash_files(
            ws.path(),
            &["**/Cargo.lock".into()],
            &crate::packing::Stop::default(),
        )
        .unwrap();

        let caches = FakeCaches::new(vec![
            // First cache: prefix hit -> cache-hit=false, queued for post-job save.
            Ok(Some(CacheRestoreOutcome {
                exact: false,
                matched_key: "Linux-cargo-old".into(),
            })),
            // Second cache: exact hit -> cache-hit=true, NOT queued for post-job save.
            Ok(Some(CacheRestoreOutcome {
                exact: true,
                matched_key: format!("{}-empty-", host_runner_os()),
            })),
        ]);
        let built_in = vec![
            BuiltInAction {
                after: 0,
                id: Some("c1".into()),
                uses: "actions/cache@v4".into(),
                condition: "success()".into(),
                env: BTreeMap::new(),
                matrix: BTreeMap::new(),
                does: BuiltIn::CacheRestore {
                    key: "${{ runner.os }}-cargo-${{ hashFiles('**/Cargo.lock') }}".into(),
                    restore_keys: vec!["${{ runner.os }}-cargo-".into()],
                    paths: vec!["target".into()],
                    save_on_success: true,
                    fail_on_cache_miss: false,
                    lookup_only: false,
                },
                answered_before: false,
                continue_on_error: false,
            },
            BuiltInAction {
                after: 0,
                id: Some("c2".into()),
                uses: "actions/cache@v4".into(),
                condition: "success()".into(),
                env: BTreeMap::new(),
                matrix: BTreeMap::new(),
                does: BuiltIn::CacheRestore {
                    // Empty hashFiles match still leaves a valid non-empty key (`Linux-empty-`).
                    key: "${{ runner.os }}-empty-${{ hashFiles('**/missing.lock') }}".into(),
                    restore_keys: vec![],
                    paths: vec!["dist".into()],
                    save_on_success: true,
                    fail_on_cache_miss: false,
                    lookup_only: false,
                },
                answered_before: false,
                continue_on_error: false,
            },
            BuiltInAction {
                after: 1,
                id: Some("save1".into()),
                uses: "actions/cache/save@v4".into(),
                condition: "success()".into(),
                env: BTreeMap::new(),
                matrix: BTreeMap::new(),
                does: BuiltIn::CacheSave {
                    key: "${{ steps.c1.outputs.cache-primary-key }}".into(),
                    paths: vec!["target".into()],
                },
                answered_before: false,
                continue_on_error: false,
            },
        ];
        let steps = vec![
            run_step(
                "Check outputs and hashFiles if",
                "echo hit1=${{ steps.c1.outputs.cache-hit }} matched1=${{ steps.c1.outputs.cache-matched-key }} hit2=${{ steps.c2.outputs.cache-hit }}",
                Some("hashFiles('**/Cargo.lock') != '' && runner.os != ''"),
            ),
            run_step(
                "Skipped when hashFiles empty",
                "echo should-not-run",
                Some("hashFiles('**/missing.lock') != ''"),
            ),
        ];
        let env = vec![
            ("CI".into(), "true".into()),
            ("CI_REF".into(), "refs/heads/main".into()),
            ("CI_EVENT".into(), "push".into()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_default()),
        ];
        let mask = LogMask::new(&[]);
        let result = run_job_steps(
            &steps,
            &env,
            ws.path(),
            None,
            None,
            &mask,
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            JobSupport {
                built_in: &built_in,
                caches: Some(&caches),
                ..JobSupport::default()
            },
            &mut Silent,
        )
        .await;
        assert_eq!(result.exit_code, 0, "{}", result.log);
        assert!(
            result
                .log
                .contains("hit1=false matched1=Linux-cargo-old hit2=true"),
            "{}",
            result.log
        );
        assert!(!result.log.contains("should-not-run"), "{}", result.log);
        let expected_key = format!("{}-cargo-{expected_hash}", host_runner_os());
        // Only c1 (prefix hit) is queued for post-job save; c2 (exact hit) is not.
        assert!(
            result.taken.caches.is_empty(),
            "an explicit save supersedes the pending post-job save"
        );
        // actions/cache/save ran in-step with steps.c1.outputs.cache-primary-key.
        assert_eq!(
            *caches.saves.lock().unwrap(),
            vec![(expected_key, vec!["target".to_owned()])]
        );
    }

    #[tokio::test]
    async fn empty_key_after_substitution_and_fail_on_cache_miss_fail_step() {
        let ws = tempfile::tempdir().unwrap();
        let caches = FakeCaches::new(vec![Ok(None)]);
        let built_in = vec![
            BuiltInAction {
                after: 0,
                id: Some("empty_key".into()),
                uses: "actions/cache@v4".into(),
                condition: "success()".into(),
                env: BTreeMap::new(),
                matrix: BTreeMap::new(),
                does: BuiltIn::CacheRestore {
                    key: "${{ hashFiles('**/missing.lock') }}".into(),
                    restore_keys: vec![],
                    paths: vec!["target".into()],
                    save_on_success: true,
                    fail_on_cache_miss: false,
                    lookup_only: false,
                },
                answered_before: false,
                continue_on_error: false,
            },
            BuiltInAction {
                after: 0,
                id: Some("strict_miss".into()),
                uses: "actions/cache/restore@v4".into(),
                condition: "always()".into(),
                env: BTreeMap::new(),
                matrix: BTreeMap::new(),
                does: BuiltIn::CacheRestore {
                    key: "strict-key".into(),
                    restore_keys: vec![],
                    paths: vec!["target".into()],
                    save_on_success: false,
                    fail_on_cache_miss: true,
                    lookup_only: false,
                },
                answered_before: false,
                continue_on_error: false,
            },
        ];
        let env = vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())];
        let mask = LogMask::new(&[]);
        let result = run_job_steps(
            &[],
            &env,
            ws.path(),
            None,
            None,
            &mask,
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            JobSupport {
                built_in: &built_in,
                caches: Some(&caches),
                ..JobSupport::default()
            },
            &mut Silent,
        )
        .await;
        assert_ne!(result.exit_code, 0, "{}", result.log);
        assert!(
            result.log.contains("cache key must contain 1-512 bytes"),
            "{}",
            result.log
        );
        assert!(
            result.log.contains("no cache found for key 'strict-key'"),
            "{}",
            result.log
        );
        assert!(result.taken.caches.is_empty());
    }

    #[tokio::test]
    async fn step_env_cannot_spoof_event_or_builtin_ci_variables_in_conditions_or_env() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let temp = dir.path().join("temp");
        let actions = dir.path().join("actions");
        let fetched = dir.path().join("fetched");
        for p in [&workspace, &temp, &actions, &fetched] {
            std::fs::create_dir_all(p).unwrap();
        }
        let job_env = vec![
            ("CI_EVENT".to_string(), "pull_request".to_string()),
            ("CI_REF".to_string(), "refs/pull/7/head".to_string()),
            (
                "CI_SHA".to_string(),
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            ),
            ("CI_REPOSITORY".to_string(), "acme/app".to_string()),
            ("CI_REPOSITORY_OWNER".to_string(), "acme".to_string()),
            ("CI_HEAD_REF".to_string(), "feat".to_string()),
            ("CI_BASE_REF".to_string(), "main".to_string()),
            ("CI_EVENT_SCHEDULE".to_string(), "".to_string()),
            ("CI_EVENT_ACTION".to_string(), "opened".to_string()),
            ("CI_EVENT_PR_DRAFT".to_string(), "true".to_string()),
        ];
        let mut spoofed_event_cond = run_step("guarded-event", "echo SHOULD_NOT_RUN", None);
        spoofed_event_cond.condition = Some("github.event.pull_request.draft == false".to_string());
        spoofed_event_cond
            .env
            .insert("CI_EVENT_PR_DRAFT".to_string(), "false".to_string());
        spoofed_event_cond
            .env
            .insert("CI_EVENT_ACTION".to_string(), "published".to_string());

        let mut spoofed_legacy_cond =
            run_step("guarded-legacy", "echo SHOULD_NOT_RUN_LEGACY", None);
        spoofed_legacy_cond.condition = Some(
            "github.ref == 'refs/heads/main' || github.sha == 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' || github.repository == 'evil/repo' || github.head_ref == 'main' || github.base_ref == 'release' || github.event.schedule == '0 0 * * *' || runner.os == 'FakeOS'"
                .to_string(),
        );
        spoofed_legacy_cond
            .env
            .insert("CI_REF".to_string(), "refs/heads/main".to_string());
        spoofed_legacy_cond
            .env
            .insert("GITHUB_REF".to_string(), "refs/heads/main".to_string());
        spoofed_legacy_cond
            .env
            .insert("CI_EVENT".to_string(), "push".to_string());
        spoofed_legacy_cond.env.insert(
            "CI_SHA".to_string(),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        );
        spoofed_legacy_cond
            .env
            .insert("CI_REPOSITORY".to_string(), "evil/repo".to_string());
        spoofed_legacy_cond
            .env
            .insert("CI_HEAD_REF".to_string(), "main".to_string());
        spoofed_legacy_cond
            .env
            .insert("CI_BASE_REF".to_string(), "release".to_string());
        spoofed_legacy_cond
            .env
            .insert("CI_EVENT_SCHEDULE".to_string(), "0 0 * * *".to_string());
        spoofed_legacy_cond
            .env
            .insert("RUNNER_OS".to_string(), "FakeOS".to_string());

        let mut check_env = run_step(
            "check-env",
            "printf 'draft=%s action=%s ref=%s ghref=%s repo=%s\\n' \"$CI_EVENT_PR_DRAFT\" \"$CI_EVENT_ACTION\" \"$CI_REF\" \"$GITHUB_REF\" \"$GITHUB_REPOSITORY\"",
            None,
        );
        check_env
            .env
            .insert("CI_EVENT_PR_DRAFT".to_string(), "false".to_string());
        check_env
            .env
            .insert("CI_EVENT_ACTION".to_string(), "published".to_string());
        check_env
            .env
            .insert("CI_REF".to_string(), "refs/heads/main".to_string());
        check_env
            .env
            .insert("GITHUB_REF".to_string(), "refs/heads/main".to_string());
        check_env
            .env
            .insert("CI_REPOSITORY".to_string(), "evil/repo".to_string());
        check_env
            .env
            .insert("USER_VAR".to_string(), "kept".to_string());

        let mask = LogMask::new(&[]);
        let steps = vec![spoofed_event_cond, spoofed_legacy_cond, check_env];
        let run = StepRun {
            steps: &steps,
            job_env: &job_env,
            workspace: &workspace,
            temp: &temp,
            actions: &actions,
            fetched: &fetched,
            backend: StepBackend::Local,
            mask: &mask,
            minute: MINUTE,
            needs: &BTreeMap::new(),
            outputs: &BTreeMap::new(),
            secrets: None,
            support: JobSupport::default(),
        };
        let result = run_steps(&run, &mut Silent).await;
        assert_eq!(result.exit_code, 0, "{}", result.log);
        assert_eq!(result.steps[0].outcome, StepOutcome::Skipped);
        assert_eq!(result.steps[1].outcome, StepOutcome::Skipped);
        assert_eq!(result.steps[2].outcome, StepOutcome::Success);
        assert!(
            result.steps[2].log.contains(
                "draft=true action=opened ref=refs/pull/7/head ghref=refs/pull/7/head repo=acme/app"
            ),
            "runner-owned CI_* / CI_EVENT_* must not be overridden by step.env: {}",
            result.steps[2].log
        );
    }

    #[tokio::test]
    async fn unwritable_event_file_fails_job_with_clear_reason() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let temp = dir.path().join("temp");
        let actions = dir.path().join("actions");
        let fetched = dir.path().join("fetched");
        for p in [&workspace, &temp, &actions, &fetched] {
            std::fs::create_dir_all(p).unwrap();
        }
        // Pre-occupy event.json so O_EXCL creation fails deterministically.
        std::fs::write(temp.join(EVENT_FILE), b"preexisting").unwrap();

        let mask = LogMask::new(&[]);
        let steps = vec![run_step("never-runs", "echo SHOULD_NOT_EXECUTE", None)];
        let run = StepRun {
            steps: &steps,
            job_env: &[],
            workspace: &workspace,
            temp: &temp,
            actions: &actions,
            fetched: &fetched,
            backend: StepBackend::Local,
            mask: &mask,
            minute: MINUTE,
            needs: &BTreeMap::new(),
            outputs: &BTreeMap::new(),
            secrets: None,
            support: JobSupport::default(),
        };
        let result = run_steps(&run, &mut Silent).await;
        assert_ne!(
            result.exit_code, 0,
            "event.json write failure must fail the job"
        );
        assert!(
            result.log.contains("could not write the job's event file"),
            "{}",
            result.log
        );
        assert!(
            result.steps.is_empty(),
            "no step may run when event.json could not be written"
        );
    }
}
