//! Gitea-compatible Markdown issue and pull-request template discovery.

use crate::committed_blob::{blob_size, verified_branch_commit};
use anyhow::{Context, Result};
use rg_git::cli_gateway::GitCommandGateway;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MAX_TEMPLATE_SIZE: usize = 1024 * 1024;

/// Largest complete set of issue templates retained for one discovery.
///
/// [`MAX_TEMPLATE_SIZE`] bounds one template and nothing else, while every body
/// discovery finds stays in [`IssueTemplateDiscovery::templates`] until the
/// endpoint has answered. How many files live under the candidate
/// directories is chosen by whoever can push, so a thousand templates a byte
/// under the per-file ceiling cost a thousand times what that number promises.
/// The same reasoning, and the same figure, as `MAX_WORKFLOW_TOTAL_BYTES` in
/// `rg-ci`.
const MAX_TEMPLATE_TOTAL_BYTES: u64 = 16 * 1024 * 1024;

/// Independent backstop for repositories made of tiny or empty templates.
///
/// The byte budget above is no bound at all against a directory of empty files:
/// each costs nothing to hold and everything to walk, name and report. This is
/// what a set of them runs out of.
const MAX_TEMPLATE_FILE_COUNT: usize = 256;

/// Ceiling on the raw `git ls-tree -lz` listing of ONE candidate directory.
///
/// The set budget above is what bounds what discovery retains — but the
/// listing that answers it has to be held whole to be parsed, and its size
/// scales with what a repository happened to commit under the candidate
/// path, not with what discovery would keep. A `ls-tree -l` record is under
/// ~200 bytes; 8 MiB fits roughly 40 000 of them, orders above any
/// legitimate issue-template directory and still small enough that a
/// pathological repository with a million-file `.github/ISSUE_TEMPLATE/`
/// is refused before its listing enters heap.
const ISSUE_TEMPLATE_LISTING_LIMIT_BYTES: u64 = 8 * 1024 * 1024;

/// Forgejo's list, in its order, plus GitLab's directory.
///
/// `.gitlab/issue_templates` is where GitLab keeps them — plural, unlike the
/// two `.gitlab/` spellings above, which came over from Gitea's list and which
/// GitLab itself never reads. Without it a repository that moved here from
/// GitLab offered no templates at all (card_7c39212f8fff). The `.forgejo/` and
/// `docs/` directories are Forgejo's (`services/issue/template.go`); without
/// them a repository that moved here from Forgejo lost its templates just as
/// quietly (card_04b603522857).
pub(crate) const ISSUE_TEMPLATE_DIRS: &[&str] = &[
    "ISSUE_TEMPLATE",
    "issue_template",
    ".forgejo/ISSUE_TEMPLATE",
    ".forgejo/issue_template",
    ".gitea/ISSUE_TEMPLATE",
    ".gitea/issue_template",
    ".github/ISSUE_TEMPLATE",
    ".github/issue_template",
    ".gitlab/ISSUE_TEMPLATE",
    ".gitlab/issue_template",
    ".gitlab/issue_templates",
    "docs/ISSUE_TEMPLATE",
    "docs/issue_template",
];

/// The first that exists wins, in Forgejo's order — `.forgejo/` before
/// `.gitea/`, `docs/` last (card_04b603522857).
const ISSUE_CONFIGS: &[&str] = &[
    ".forgejo/ISSUE_TEMPLATE/config.yaml",
    ".forgejo/ISSUE_TEMPLATE/config.yml",
    ".forgejo/issue_template/config.yaml",
    ".forgejo/issue_template/config.yml",
    ".gitea/ISSUE_TEMPLATE/config.yaml",
    ".gitea/ISSUE_TEMPLATE/config.yml",
    ".gitea/issue_template/config.yaml",
    ".gitea/issue_template/config.yml",
    ".github/ISSUE_TEMPLATE/config.yaml",
    ".github/ISSUE_TEMPLATE/config.yml",
    ".github/issue_template/config.yaml",
    ".github/issue_template/config.yml",
    "docs/ISSUE_TEMPLATE/config.yaml",
    "docs/ISSUE_TEMPLATE/config.yml",
    "docs/issue_template/config.yaml",
    "docs/issue_template/config.yml",
];

/// The first that exists wins. The tail is where the other forges keep the
/// file (card_7c39212f8fff): GitHub also looks in `docs/`, and GitLab fills a
/// new merge request from `.gitlab/merge_request_templates/Default.md` — only
/// that one; the directory's other files are offered in a menu we do not have.
/// Forgejo looks in `.forgejo/` before `.gitea/` (card_04b603522857).
///
/// The root, `.github/` and `docs/` are where GitHub looks, and GitHub matches
/// the name there by a rule rather than by a path, so those three are
/// [`PullRequestTemplatePath::GitHub`] (card_0a9377f1e686).
const PULL_REQUEST_TEMPLATES: &[PullRequestTemplatePath] = &[
    PullRequestTemplatePath::GitHub(""),
    PullRequestTemplatePath::Exact(".forgejo/PULL_REQUEST_TEMPLATE.md"),
    PullRequestTemplatePath::Exact(".forgejo/pull_request_template.md"),
    PullRequestTemplatePath::Exact(".gitea/PULL_REQUEST_TEMPLATE.md"),
    PullRequestTemplatePath::Exact(".gitea/pull_request_template.md"),
    PullRequestTemplatePath::GitHub(".github"),
    PullRequestTemplatePath::GitHub("docs"),
    PullRequestTemplatePath::Exact(".gitlab/merge_request_templates/Default.md"),
    PullRequestTemplatePath::Exact(".gitlab/merge_request_templates/default.md"),
];

/// One place [`read_pull_request_template`] looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PullRequestTemplatePath {
    /// Exactly this path, the way Gitea, Forgejo and GitLab look it up.
    Exact(&'static str),
    /// GitHub's rule, directly inside this directory (`""` is the root): a
    /// file named `pull_request_template` in any capitalization, ending in
    /// `.md` or `.txt`. A repository that kept `.github/Pull_Request_Template.md`
    /// or `docs/pull_request_template.txt` on GitHub used to start every new
    /// pull request here from an empty description.
    GitHub(&'static str),
}

/// The file names [`PullRequestTemplatePath::GitHub`] accepts, lowercased, in
/// the order two of them in one directory are preferred.
const GITHUB_PULL_REQUEST_TEMPLATE_NAMES: &[&str] =
    &["pull_request_template.md", "pull_request_template.txt"];

/// Where Gitea and Forgejo find a pull-request template written as a YAML
/// form, beside the Markdown ones above. The form format is not read here, so
/// these are not candidates: an import names the ones it brings, as a template
/// a new pull request will not start from (card_04b603522857).
pub(crate) const PULL_REQUEST_FORM_TEMPLATES: &[&str] = &[
    "PULL_REQUEST_TEMPLATE.yaml",
    "PULL_REQUEST_TEMPLATE.yml",
    "pull_request_template.yaml",
    "pull_request_template.yml",
    ".forgejo/PULL_REQUEST_TEMPLATE.yaml",
    ".forgejo/PULL_REQUEST_TEMPLATE.yml",
    ".forgejo/pull_request_template.yaml",
    ".forgejo/pull_request_template.yml",
    ".gitea/PULL_REQUEST_TEMPLATE.yaml",
    ".gitea/PULL_REQUEST_TEMPLATE.yml",
    ".gitea/pull_request_template.yaml",
    ".gitea/pull_request_template.yml",
    ".github/PULL_REQUEST_TEMPLATE.yaml",
    ".github/PULL_REQUEST_TEMPLATE.yml",
    ".github/pull_request_template.yaml",
    ".github/pull_request_template.yml",
    "docs/PULL_REQUEST_TEMPLATE.yaml",
    "docs/PULL_REQUEST_TEMPLATE.yml",
    "docs/pull_request_template.yaml",
    "docs/pull_request_template.yml",
];

/// Directories of several pull-request templates, offered as a menu by the
/// forge they came from: GitHub's `PULL_REQUEST_TEMPLATE/` in the root, `docs/`
/// or `.github/` (picked with the `template` query parameter; the name is
/// spelled exactly so, as GitHub's documentation spells it), and GitLab's
/// `.gitlab/merge_request_templates/`. There is no menu here: a new pull
/// request starts from the one template [`read_pull_request_template`] finds,
/// which for GitLab is that directory's `Default.md`. An import names every
/// other Markdown file in them (see [`is_pull_request_template_candidate`]), so a repository whose only templates are a
/// menu does not lose them without a word (card_d0cce77841fe).
pub(crate) const PULL_REQUEST_TEMPLATE_MENUS: &[&str] = &[
    "PULL_REQUEST_TEMPLATE",
    ".github/PULL_REQUEST_TEMPLATE",
    "docs/PULL_REQUEST_TEMPLATE",
    ".gitlab/merge_request_templates",
];

/// Whether `path` is one [`read_pull_request_template`] tries — by its exact
/// path, or by GitHub's rule in its directory. A candidate that loses to an
/// earlier one is still a candidate, not part of a menu: which file wins is
/// the documented order, not a choice the author lost.
pub(crate) fn is_pull_request_template_candidate(path: &str) -> bool {
    let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
    let name = name.to_ascii_lowercase();
    PULL_REQUEST_TEMPLATES
        .iter()
        .any(|candidate| match *candidate {
            PullRequestTemplatePath::Exact(exact) => exact == path,
            PullRequestTemplatePath::GitHub(github) => {
                github == directory && GITHUB_PULL_REQUEST_TEMPLATE_NAMES.contains(&name.as_str())
            }
        })
}

/// GitHub's single-file issue template from before the template directory:
/// one `ISSUE_TEMPLATE.md` in the root, `docs/` or `.github/`. Not read here —
/// a template is a file inside one of [`ISSUE_TEMPLATE_DIRS`] — so an import
/// names the one it brings (card_0ccf64d88692).
pub(crate) const LEGACY_ISSUE_TEMPLATES: &[&str] = &[
    "ISSUE_TEMPLATE.md",
    "issue_template.md",
    "docs/ISSUE_TEMPLATE.md",
    "docs/issue_template.md",
    ".github/ISSUE_TEMPLATE.md",
    ".github/issue_template.md",
];

/// Whether a file directly in one of [`ISSUE_TEMPLATE_DIRS`] is an issue form
/// — GitHub's and Gitea's YAML template format, which is not read here. The
/// chooser configuration shares the directory and the extension, and is not
/// one.
pub(crate) fn is_issue_form_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    (name.ends_with(".yml") || name.ends_with(".yaml"))
        && !matches!(name.as_str(), "config.yml" | "config.yaml")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IssueTemplate {
    pub name: String,
    pub title: String,
    pub about: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub content: String,
    pub file_name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IssueConfig {
    #[serde(default = "default_blank_issues_enabled")]
    pub blank_issues_enabled: bool,
    #[serde(default)]
    pub contact_links: Vec<IssueContactLink>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IssueContactLink {
    pub name: String,
    pub url: String,
    pub about: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PullRequestTemplate {
    pub content: String,
    pub file_name: String,
}

#[derive(Debug, Default)]
pub struct IssueTemplateDiscovery {
    pub templates: Vec<IssueTemplate>,
    pub errors: Vec<(String, String)>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontMatter {
    #[serde(default)]
    name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    about: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    labels: serde_json::Value,
    #[serde(default)]
    assignees: serde_json::Value,
    #[serde(default, rename = "ref")]
    git_ref: String,
}

pub fn discover_issue_templates(
    repository_path: &Path,
    default_branch: &str,
) -> Result<IssueTemplateDiscovery> {
    let git = GitCommandGateway::new()?;
    let Some(commit_ref) = verified_branch_commit(&git, repository_path, default_branch)? else {
        return Ok(IssueTemplateDiscovery::default());
    };
    let mut discovery = IssueTemplateDiscovery::default();
    // One budget for the whole discovery rather than one per directory: the
    // candidate directories are all searched and everything found in them
    // is held together, so bounding each of them separately would bound
    // nothing.
    let mut budget = TemplateSetBudget::new();

    for directory in ISSUE_TEMPLATE_DIRS {
        let listing = list_directory(&git, repository_path, &commit_ref, directory, &mut budget)?;
        // An entry we could not even name is a template we failed to read, not
        // one that is absent — it joins the same diagnostics as a template that
        // failed to parse instead of vanishing from a confident `200`.
        discovery.errors.extend(listing.errors);
        for filename in listing.names {
            let path = format!("{directory}/{filename}");
            match read_measured_template(&git, repository_path, &commit_ref, &path)
                .and_then(|content| parse_markdown_template(&path, &content))
            {
                Ok(template) => discovery.templates.push(template),
                // Travels on into both the log and the API response, so the
                // chain has to survive the trip to `String` (card_a997f30c142c).
                Err(error) => discovery.errors.push((path, format!("{error:#}"))),
            }
        }
    }

    Ok(discovery)
}

/// The one template `file_name` names, as [`discover_issue_templates`] would
/// list it, read from the default branch as it stands now.
///
/// The name comes from a request. Anything that is not a Markdown file directly
/// inside one of [`ISSUE_TEMPLATE_DIRS`] is not a template, so no other file of
/// the repository can be read as one.
pub fn read_issue_template(
    repository_path: &Path,
    default_branch: &str,
    file_name: &str,
) -> Result<IssueTemplate> {
    let unknown = || crate::error::invalid_request("the repository has no such issue template");
    let is_candidate = file_name.rsplit_once('/').is_some_and(|(directory, name)| {
        ISSUE_TEMPLATE_DIRS.contains(&directory) && name.to_ascii_lowercase().ends_with(".md")
    });
    if !is_candidate || file_name.contains('\0') {
        return Err(unknown());
    }
    let git = GitCommandGateway::new()?;
    let Some(commit_ref) = verified_branch_commit(&git, repository_path, default_branch)? else {
        return Err(unknown());
    };
    let Some(content) = try_read_text_blob(&git, repository_path, &commit_ref, file_name)? else {
        return Err(unknown());
    };
    parse_markdown_template(file_name, &content)
        .context(crate::error::InvalidRequest::new("invalid issue template"))
}

/// What one discovery may still spend on the set it is assembling.
///
/// Both halves are charged against the size in the tree listing, before any
/// blob is read — a budget charged after the allocation costs exactly the
/// memory it was declared to save, which is the same rule
/// [`try_read_text_blob`] follows for a single file.
///
/// Running out is fatal to the whole discovery, not a per-file diagnostic. A
/// set that outgrew its budget cannot be reported as a complete one, and a
/// confident `200` carrying the first 256 of a repository's templates is a
/// worse answer than a refusal naming the limit.
struct TemplateSetBudget {
    files_left: usize,
    bytes_left: u64,
}

impl TemplateSetBudget {
    fn new() -> Self {
        Self {
            files_left: MAX_TEMPLATE_FILE_COUNT,
            bytes_left: MAX_TEMPLATE_TOTAL_BYTES,
        }
    }

    /// Charge one candidate file, whether or not its body ends up retained.
    ///
    /// Every entry costs a path and a diagnostic even when it is never read, so
    /// the count is what bounds the error list as well as the template list.
    fn charge_file(&mut self, path: &str) -> Result<()> {
        self.files_left = self.files_left.checked_sub(1).ok_or_else(|| {
            crate::error::invalid_request(format!(
                "the repository holds more than {MAX_TEMPLATE_FILE_COUNT} issue templates; limit \
                 reached at {path}"
            ))
        })?;
        Ok(())
    }

    /// Charge the bytes of one template that is about to be held.
    fn charge_bytes(&mut self, path: &str, size: u64) -> Result<()> {
        self.bytes_left = self.bytes_left.checked_sub(size).ok_or_else(|| {
            crate::error::invalid_request(format!(
                "issue templates exceed the {MAX_TEMPLATE_TOTAL_BYTES}-byte total limit at {path}"
            ))
        })?;
        Ok(())
    }
}

pub fn read_issue_config(repository_path: &Path, default_branch: &str) -> Result<IssueConfig> {
    let git = GitCommandGateway::new()?;
    let Some(commit_ref) = verified_branch_commit(&git, repository_path, default_branch)? else {
        return Ok(IssueConfig::default());
    };
    for candidate in ISSUE_CONFIGS {
        let Some(content) = try_read_text_blob(&git, repository_path, &commit_ref, candidate)?
        else {
            continue;
        };
        let config: IssueConfig = crate::yaml::from_str(&content)
            .context(crate::error::InvalidRequest::new(
                "invalid issue template config",
            ))
            .context("invalid issue template config YAML")?;
        validate_config(&config)
            .context(crate::error::InvalidRequest::new(
                "invalid issue template config",
            ))
            .context("invalid issue template config contents")?;
        return Ok(config);
    }
    Ok(IssueConfig::default())
}

pub fn read_pull_request_template(
    repository_path: &Path,
    default_branch: &str,
) -> Result<Option<PullRequestTemplate>> {
    let git = GitCommandGateway::new()?;
    let Some(commit_ref) = verified_branch_commit(&git, repository_path, default_branch)? else {
        return Ok(None);
    };
    for candidate in PULL_REQUEST_TEMPLATES {
        let found = match *candidate {
            PullRequestTemplatePath::Exact(path) => {
                try_read_text_blob(&git, repository_path, &commit_ref, path)?
                    .map(|content| (path.to_string(), content))
            }
            PullRequestTemplatePath::GitHub(directory) => {
                read_github_pull_request_template(&git, repository_path, &commit_ref, directory)?
            }
        };
        if let Some((file_name, content)) = found {
            return Ok(Some(PullRequestTemplate { content, file_name }));
        }
    }
    Ok(None)
}

/// GitHub's pull-request template directly inside `directory` (`""` is the
/// root), as `(path, content)`.
///
/// The name is matched without regard to case, so it cannot be asked for by
/// path: one non-recursive `ls-tree -lz` names every entry of the directory
/// and carries each size, which spends [`MAX_TEMPLATE_SIZE`] before the blob
/// is read — the same order [`list_directory`] keeps. Two spellings in one
/// directory are ranked by [`GITHUB_PULL_REQUEST_TEMPLATE_NAMES`] and then by
/// byte order, so `PULL_REQUEST_TEMPLATE.md` still wins over
/// `pull_request_template.md`, as it did when both were exact candidates.
fn read_github_pull_request_template(
    git: &GitCommandGateway,
    repository_path: &Path,
    git_ref: &str,
    directory: &str,
) -> Result<Option<(String, String)>> {
    let prefix = if directory.is_empty() {
        String::new()
    } else {
        format!("{directory}/")
    };
    let mut arguments = vec!["ls-tree", "-lz", git_ref];
    if !prefix.is_empty() {
        arguments.extend(["--", prefix.as_str()]);
    }
    // The root is a directory of the repository's choosing as much as any
    // template directory is, so its listing is bounded the same way.
    let output = git.run_bounded(
        &arguments,
        Some(repository_path),
        ISSUE_TEMPLATE_LISTING_LIMIT_BYTES,
    )?;
    output.ensure_success()?;

    let mut best: Option<(usize, String, Option<u64>)> = None;
    for record in output.stdout.split(|byte| *byte == 0) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let Some(name) = record[tab + 1..].strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        let lowercase = name.to_ascii_lowercase();
        let Some(rank) = GITHUB_PULL_REQUEST_TEMPLATE_NAMES
            .iter()
            .position(|candidate| candidate.as_bytes() == lowercase.as_slice())
        else {
            continue;
        };
        let mut fields = record[..tab]
            .split(|byte| *byte == b' ')
            .filter(|field| !field.is_empty());
        let (Some(_mode), Some(kind), Some(_object), Some(size)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        // A directory named like the template is not one, exactly as for an
        // exact candidate in `blob_size`.
        if kind != b"blob" {
            continue;
        }
        // Every accepted name is ASCII, and ASCII case folding keeps every
        // other byte, so a name that matched is valid UTF-8.
        let name = String::from_utf8_lossy(name).into_owned();
        // A size we cannot read counts as over the ceiling, as in `blob_size`.
        let size = std::str::from_utf8(size)
            .ok()
            .and_then(|size| size.parse::<u64>().ok());
        if best
            .as_ref()
            .is_none_or(|(best_rank, best_name, _)| (rank, &name) < (*best_rank, best_name))
        {
            best = Some((rank, name, size));
        }
    }

    let Some((_, name, size)) = best else {
        return Ok(None);
    };
    let path = format!("{prefix}{name}");
    if size.is_none_or(|size| size > MAX_TEMPLATE_SIZE as u64) {
        anyhow::bail!("template is larger than {MAX_TEMPLATE_SIZE} bytes");
    }
    let content = read_measured_template(git, repository_path, git_ref, &path)?;
    Ok(Some((path, content)))
}

/// The Markdown templates directly inside one directory, plus the entries that
/// could not be named or could not be held.
///
/// Every name in here has already been measured against the per-file ceiling
/// and charged to the set budget, which is what makes reading them afterwards a
/// bounded thing to do.
#[derive(Debug, Default)]
struct DirectoryListing {
    names: Vec<String>,
    /// `(path, reason)`, ready to join `IssueTemplateDiscovery::errors`.
    errors: Vec<(String, String)>,
}

/// List the Markdown issue templates directly inside `directory`, with sizes.
///
/// Three things this deliberately does in one `ls-tree` rather than in the
/// caller's loop:
///
/// - **Not recursive.** Only this directory's own files are templates, and the
///   old `-r` had git walk every nested tree under it so this could discard
///   the results — a directory of a million files somewhere below cost a full
///   listing collected in memory and then thrown away. Git does that filtering
///   now.
/// - **`-l`, so the size arrives with the name.** It is what the per-file
///   ceiling and the set budget are both spent against, and spending them here
///   means every one of them is spent before the first `cat-file blob` runs.
///   It also replaces one `git ls-tree` per template with one for the whole
///   directory.
/// - **The type field is read**, so a *directory* named `bug.md` is not offered
///   as a template. Non-recursive listing is what makes that possible to see.
///
/// Git path bytes are not required to be UTF-8, and an entry we cannot decode
/// is not an entry that is not there: the previous `from_utf8(..).ok()` dropped
/// it, and the caller then reported the shortened list as the complete one. Such
/// an entry is reported instead, named with a lossy rendering — recognizable to
/// an operator without pretending the bytes were ever valid UTF-8.
fn list_directory(
    git: &GitCommandGateway,
    repository_path: &Path,
    git_ref: &str,
    directory: &str,
    budget: &mut TemplateSetBudget,
) -> Result<DirectoryListing> {
    let pathspec = format!("{directory}/");
    // The listing itself must not be buffered without a cap: the set budget
    // above bounds what discovery keeps, but not the raw output that answers
    // it, and the size of that output is a property of the repository's
    // committed shape — chosen by whoever can push. Refuse a listing bigger
    // than any legitimate issue-template directory produces, before it ever
    // enters heap.
    let output = git.run_bounded(
        &["ls-tree", "-lz", git_ref, "--", &pathspec],
        Some(repository_path),
        ISSUE_TEMPLATE_LISTING_LIMIT_BYTES,
    )?;
    output.ensure_success()?;
    let prefix = format!("{directory}/");
    let mut listing = DirectoryListing::default();
    for record in output.stdout.split(|byte| *byte == 0) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let Some(relative) = record[tab + 1..].strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        // The `.md` gate runs on the raw bytes so an undecodable name is still
        // classified before it is reported.
        if relative.is_empty()
            || relative.contains(&b'/')
            || !relative.to_ascii_lowercase().ends_with(b".md")
        {
            continue;
        }
        // The size field is right-aligned inside its column, so the separators
        // are runs of spaces rather than single ones — the same parse
        // `committed_blob::blob_size` makes of the same output.
        let mut fields = record[..tab]
            .split(|byte| *byte == b' ')
            .filter(|field| !field.is_empty());
        let (Some(_mode), Some(kind), Some(_object), Some(size)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        // A tree or submodule that happens to be named `bug.md` is not a
        // template. Skipped rather than reported: nothing about it says the
        // author meant it as one.
        if kind != b"blob" {
            continue;
        }

        let path = format!("{prefix}{}", String::from_utf8_lossy(relative));
        // Charged for every candidate, read or not: an entry that is never read
        // still costs a path and a diagnostic, so this is what bounds the error
        // list as well as the template list.
        budget.charge_file(&path)?;

        let name = match std::str::from_utf8(relative) {
            Ok(name) => name,
            Err(error) => {
                listing.errors.push((
                    path,
                    format!("template file name is not valid UTF-8: {error}"),
                ));
                continue;
            }
        };

        // A size we cannot read counts as over the ceiling rather than as a
        // template of unknown length, the same way `blob_size` treats it.
        let size = std::str::from_utf8(size)
            .ok()
            .and_then(|size| size.parse::<u64>().ok());
        let Some(size) = size.filter(|size| *size <= MAX_TEMPLATE_SIZE as u64) else {
            listing.errors.push((
                path,
                format!("template is larger than {MAX_TEMPLATE_SIZE} bytes"),
            ));
            continue;
        };
        // Only now, when this template is one the caller will actually hold.
        budget.charge_bytes(&path, size)?;

        listing.names.push(name.to_string());
    }
    listing.names.sort();
    Ok(listing)
}

fn try_read_text_blob(
    git: &GitCommandGateway,
    repository_path: &Path,
    git_ref: &str,
    path: &str,
) -> Result<Option<String>> {
    let Some(size) = blob_size(git, repository_path, git_ref, path)? else {
        return Ok(None);
    };
    // The ceiling has to be spent before the memory it bounds. `cat-file blob`
    // has no cap of its own, and neither has the gateway that collects its
    // output, so a template measured only once it is decoded is a ceiling that
    // costs exactly the memory it was declared to save — and the size is chosen
    // by whoever can push to the repository, over a handle every reader of it
    // can call. The blob API in `rg-http::api::repo_content` reads the object
    // header first for the same reason.
    if size > MAX_TEMPLATE_SIZE as u64 {
        anyhow::bail!("template is larger than {MAX_TEMPLATE_SIZE} bytes");
    }

    let object = format!("{git_ref}:{path}");
    let output = git.run(&["cat-file", "blob", &object], Some(repository_path))?;
    output.ensure_success()?;
    decode_template_content(path, output.stdout).map(Some)
}

/// Read a template [`list_directory`] has already measured and charged for.
///
/// No ceiling of its own, and that is the point: this path's ceiling is spent
/// in `list_directory`, against the size in the same tree listing that produced
/// the name, before any of these reads begin. `decode_template_content` is
/// still the backstop that keeps that invariant honest.
fn read_measured_template(
    git: &GitCommandGateway,
    repository_path: &Path,
    git_ref: &str,
    path: &str,
) -> Result<String> {
    let object = format!("{git_ref}:{path}");
    let output = git.run(&["cat-file", "blob", &object], Some(repository_path))?;
    output.ensure_success()?;
    decode_template_content(path, output.stdout)
}

/// The ceiling read a second time, over bytes that are already in hand.
///
/// Not the guard that bounds the memory: [`try_read_text_blob`] spends the
/// ceiling on the size before it reads anything, against a pinned commit, so the
/// object it measured and the object it reads are the same one. This is the
/// backstop that keeps that invariant honest — and the reason the number lives
/// in one constant instead of two.
fn decode_template_content(path: &str, data: Vec<u8>) -> Result<String> {
    if data.len() > MAX_TEMPLATE_SIZE {
        anyhow::bail!("template is larger than {MAX_TEMPLATE_SIZE} bytes");
    }
    String::from_utf8(data).with_context(|| format!("template is not UTF-8: {path}"))
}

fn parse_markdown_template(path: &str, source: &str) -> Result<IssueTemplate> {
    let (metadata, body) = split_front_matter(source);
    let filename = PathBuf::from(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_string();
    let fallback_about = ellipsis(body.trim(), 80);

    let front_matter = match metadata {
        Some(yaml) => crate::yaml::from_str::<FrontMatter>(yaml)
            .context("invalid issue template front matter")?,
        None => FrontMatter::default(),
    };
    let name = if front_matter.name.trim().is_empty() {
        filename.clone()
    } else {
        front_matter.name.trim().to_string()
    };
    let about = if !front_matter.about.trim().is_empty() {
        front_matter.about.trim().to_string()
    } else if !front_matter.description.trim().is_empty() {
        front_matter.description.trim().to_string()
    } else {
        fallback_about
    };

    Ok(IssueTemplate {
        name,
        title: front_matter.title,
        about,
        labels: yaml_string_list(&front_matter.labels)?,
        assignees: yaml_string_list(&front_matter.assignees)?,
        git_ref: front_matter.git_ref,
        content: body.to_string(),
        file_name: path.to_string(),
    })
}

fn split_front_matter(source: &str) -> (Option<&str>, &str) {
    let Some(first_newline) = source.find('\n') else {
        return (None, source);
    };
    let first = source[..first_newline].trim_end_matches('\r').trim();
    if first.len() < 3 || !first.bytes().all(|byte| byte == b'-') {
        return (None, source);
    }
    let remainder = &source[first_newline + 1..];
    let mut offset = 0;
    for line in remainder.split_inclusive('\n') {
        let candidate = line.trim_end_matches(['\r', '\n']).trim();
        if candidate.len() >= 3 && candidate.bytes().all(|byte| byte == b'-') {
            let metadata = &remainder[..offset];
            let body = &remainder[offset + line.len()..];
            return (Some(metadata), body);
        }
        offset += line.len();
    }
    (None, source)
}

fn yaml_string_list(value: &serde_json::Value) -> Result<Vec<String>> {
    match value {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::String(value) => Ok(value
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect()),
        serde_json::Value::Array(values) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| anyhow::anyhow!("labels/assignees entries must be strings"))
            })
            .collect(),
        _ => anyhow::bail!("labels/assignees must be a string or string list"),
    }
}

fn validate_config(config: &IssueConfig) -> Result<()> {
    for (index, link) in config.contact_links.iter().enumerate() {
        if link.name.trim().is_empty() || link.about.trim().is_empty() {
            anyhow::bail!("contact link {} requires name and about", index + 1);
        }
        let url = reqwest::Url::parse(&link.url)
            .with_context(|| format!("invalid contact link URL at position {}", index + 1))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            anyhow::bail!(
                "contact link {} must use an absolute HTTP(S) URL",
                index + 1
            );
        }
    }
    Ok(())
}

fn ellipsis(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// What a `config.yml` that says nothing about blank issues means: the chooser
/// still offers "open a blank issue".
///
/// `docs/issue-templates.md` states this value in the `Default` column of its
/// config table, and the value stood in the code twice — once in the serde
/// default and once in `Default::default` — with nothing but memory holding the
/// three copies equal.
const DEFAULT_BLANK_ISSUES_ENABLED: bool = true;

fn default_blank_issues_enabled() -> bool {
    DEFAULT_BLANK_ISSUES_ENABLED
}

impl Default for IssueConfig {
    fn default() -> Self {
        Self {
            blank_issues_enabled: DEFAULT_BLANK_ISSUES_ENABLED,
            contact_links: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        discover_issue_templates, is_issue_form_name, parse_markdown_template, read_issue_config,
        read_pull_request_template, split_front_matter, validate_config, IssueConfig,
        PullRequestTemplatePath, GITHUB_PULL_REQUEST_TEMPLATE_NAMES, ISSUE_CONFIGS,
        ISSUE_TEMPLATE_DIRS, LEGACY_ISSUE_TEMPLATES, MAX_TEMPLATE_FILE_COUNT, MAX_TEMPLATE_SIZE,
        MAX_TEMPLATE_TOTAL_BYTES, PULL_REQUEST_FORM_TEMPLATES, PULL_REQUEST_TEMPLATES,
        PULL_REQUEST_TEMPLATE_MENUS,
    };
    use std::collections::BTreeSet;

    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// The document an author of a *repository* — not an operator of this
    /// server — reads to learn this format. Resolved at compile time, so a
    /// moved or renamed document breaks the build instead of silently skipping
    /// the checks below, and editing it re-runs them.
    const TEMPLATE_DOCUMENTATION: (&str, &str) = (
        "docs/issue-templates.md",
        include_str!("../../../docs/issue-templates.md"),
    );

    /// The production view of this file. The inventory below is read off the
    /// declaration itself, with complete test items blanked so a key that exists
    /// only in a fixture cannot pass for a key of the model.
    fn production_source() -> String {
        rust_source::production_rust_source(include_str!("issue_template.rs"))
    }

    /// One field of a serde struct, as the reader of the YAML sees it.
    struct SerdeField {
        /// The Rust field name, for error messages.
        field: String,
        /// The key an author actually writes — `#[serde(rename = "…")]` wins.
        key: String,
        /// The type text, so the walk below can find the next model struct.
        type_text: String,
        /// `#[serde(flatten)]`: the field carries no key of its own.
        flattened: bool,
        /// `#[serde(skip)]`: the format cannot express it at all.
        skipped: bool,
    }

    /// Whether a serde attribute list carries a bare flag, as a whole token —
    /// so `skip_serializing_if` is never mistaken for `skip`.
    fn has_serde_flag(attributes: &str, flag: &str) -> bool {
        attributes
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|token| token == flag)
    }

    /// The name `#[serde(rename = "…")]` gives a field, when it renames one.
    fn serde_rename(attributes: &str) -> Option<&str> {
        attributes
            .split_once("rename = \"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(name, _)| name)
    }

    /// The body of a struct declared in `source`, found through a byte-aligned
    /// code-only view and returned from the original source.
    fn struct_body<'a>(source: &'a str, code: &str, type_name: &str) -> Option<&'a str> {
        let declaration = format!("struct {type_name} {{");
        let body_start = code.find(&declaration)? + declaration.len();
        let mut braces = 1usize;

        for (relative, byte) in code.as_bytes()[body_start..].iter().enumerate() {
            match byte {
                b'{' => braces += 1,
                b'}' => {
                    braces = braces.saturating_sub(1);
                    if braces == 0 {
                        return source.get(body_start..body_start + relative);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// The fields of a struct declared in `source`, in declaration order.
    ///
    /// Reading the declaration rather than keeping a list beside it is the
    /// whole point: a key added to the model joins the contract below by
    /// existing, not by someone remembering to register it.
    fn serde_fields(source: &str, type_name: &str) -> Vec<SerdeField> {
        let code = rust_source::production_rust_code_only(source);
        serde_fields_in_view(source, &code, type_name)
    }

    fn serde_fields_in_view(source: &str, code: &str, type_name: &str) -> Vec<SerdeField> {
        let body = struct_body(source, code, type_name).unwrap_or_else(|| {
            panic!("{type_name} declaration must be present in issue_template.rs")
        });

        let mut fields = Vec::new();
        let mut attributes = String::new();

        for line in body.lines() {
            let line = line.trim();
            if line.is_empty() {
                attributes.clear();
                continue;
            }
            if line.starts_with("//") {
                continue;
            }
            if line.starts_with("#[") {
                attributes.push_str(line);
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

    /// Every struct a repository's own files are parsed into: the front matter
    /// of a Markdown template and the chooser configuration, plus whatever they
    /// reach.
    ///
    /// Derived rather than hand-listed for the same reason as the fields: a new
    /// block hung off the configuration joins the documentation contract by
    /// being reachable, not by being remembered.
    fn template_model_types(source: &str) -> Vec<String> {
        let code = rust_source::production_rust_code_only(source);
        let mut reachable = vec!["FrontMatter".to_owned(), "IssueConfig".to_owned()];
        let mut visited = 0;

        while visited < reachable.len() {
            let type_name = reachable[visited].clone();
            visited += 1;

            for field in serde_fields_in_view(source, &code, &type_name) {
                if field.skipped {
                    continue;
                }
                for candidate in field
                    .type_text
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                {
                    if struct_body(source, &code, candidate).is_some()
                        && !reachable.iter().any(|known| known == candidate)
                    {
                        reachable.push(candidate.to_owned());
                    }
                }
            }
        }
        reachable
    }

    #[test]
    fn template_model_inventory_ignores_declaration_shaped_rust_data() {
        let source = r####"
// struct FrontMatter {
//     comment_only: bool,
// }
const NORMAL_DECOY: &str = "struct FrontMatter {
    normal_only: bool,
}
";
const RAW_DECOY: &str = r#"struct IssueConfig {
    raw_only: bool,
}"#;
const BYTE_DECOY: &[u8] = b"struct IssueContactLink {
    byte_only: bool,
}
";

struct FrontMatter {
    #[serde(rename = "display_name")]
    name: String,
    config: IssueConfig,
}

struct IssueConfig {
    contact_links: Vec<IssueContactLink>,
}

struct IssueContactLink {
    url: String,
}
"####;

        assert_eq!(
            serde_fields(source, "FrontMatter")
                .into_iter()
                .map(|field| field.key)
                .collect::<Vec<_>>(),
            ["display_name", "config"]
        );
        assert_eq!(
            template_model_types(source),
            ["FrontMatter", "IssueConfig", "IssueContactLink"]
        );
    }

    /// The fenced code blocks of a Markdown document, as `(info string, line
    /// number of the block's first content line, block body)`.
    fn code_blocks(name: &str, content: &str) -> Vec<(String, usize, String)> {
        let mut blocks = Vec::new();
        let mut body: Vec<&str> = Vec::new();
        let mut info = String::new();
        let mut start = 0usize;
        let mut inside = false;

        for (index, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if inside {
                if trimmed == "```" {
                    blocks.push((info.clone(), start, body.join("\n")));
                    body.clear();
                    inside = false;
                } else {
                    body.push(line);
                }
            } else if let Some(language) = trimmed.strip_prefix("```") {
                inside = true;
                info = language.to_owned();
                start = index + 2;
            }
        }

        assert!(
            !inside,
            "{name}:{start}: a ``` block is never closed — the extractor reads \
             the rest of the document as one example"
        );
        blocks
    }

    /// The lines of the fenced block that follows a marker comment.
    ///
    /// The marker, rather than the block's position, is what ties an inventory
    /// in the document to a list in this file: inserting a paragraph must not
    /// silently re-point a check at somebody else's example.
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
        let (_, _, body) = code_blocks(name, content)
            .into_iter()
            .find(|(_, start, _)| *start > marker_line + 1)
            .unwrap_or_else(|| panic!("{name}: no fenced block follows the marker `{marker}`"));
        body.lines()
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

    /// The keys the document actually shows an author writing.
    ///
    /// Only the metadata regions count: the front matter of a ```markdown
    /// example (split by the very function that splits the reader's own file)
    /// and the whole of a ```yaml one. Prose inside a template body is not
    /// documentation of a key — otherwise a line like `Version: 1.0` in an
    /// example would excuse a `version` key nobody ever described.
    fn documented_keys(name: &str, content: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        for (language, _, body) in code_blocks(name, content) {
            let metadata = match language.as_str() {
                "yaml" => body.clone(),
                "markdown" => split_front_matter(&body).0.unwrap_or("").to_owned(),
                _ => continue,
            };
            keys.extend(yaml_keys(&metadata).into_iter().map(str::to_owned));
        }
        keys
    }

    /// The examples an author copies have to be files this server accepts.
    ///
    /// `FrontMatter`, `IssueConfig` and `IssueContactLink` are all
    /// `deny_unknown_fields`, so a key that drifted in the documentation is not
    /// cosmetic: pasting it produces a template that never appears in the
    /// chooser, and the author has nowhere else to look the right name up.
    #[test]
    fn every_example_in_the_template_documentation_is_a_file_the_server_accepts() {
        let (name, content) = TEMPLATE_DOCUMENTATION;
        let mut templates = 0;
        let mut configs = 0;

        for (language, line, body) in code_blocks(name, content) {
            match language.as_str() {
                "markdown" => {
                    // A block that opens front matter and fails to close it
                    // parses perfectly well — as a template with no metadata at
                    // all. Left unchecked, an example could lose every key it
                    // claims to teach and still pass the parse below.
                    if body.starts_with("---") {
                        assert!(
                            split_front_matter(&body).0.is_some(),
                            "{name}:{line}: this ```markdown block opens a front-matter block and \
                             never closes it, so every key it shows is read as body text"
                        );
                    }
                    parse_markdown_template(".gitea/ISSUE_TEMPLATE/example.md", &body)
                        .unwrap_or_else(|error| {
                            panic!(
                                "{name}:{line}: this ```markdown block is what a reader commits to \
                                 their own repository, and this server refuses it: {error:#}"
                            )
                        });
                    templates += 1;
                }
                "yaml" => {
                    let config: IssueConfig =
                        crate::yaml::from_str(&body).unwrap_or_else(|error| {
                            panic!(
                                "{name}:{line}: this ```yaml block is not a valid issue chooser \
                                 `config.yml`: {error}"
                            )
                        });
                    // Parsing is only half the gate: a contact link with a
                    // relative URL or a blank name is refused after parsing, by
                    // the same function that judges the reader's own file.
                    validate_config(&config).unwrap_or_else(|error| {
                        panic!(
                            "{name}:{line}: this ```yaml block parses, but the server rejects its \
                             contents: {error:#}"
                        )
                    });
                    configs += 1;
                }
                _ => {}
            }
        }

        // Floors, not counts: they fail loudly if the fence scanner ever stops
        // matching and the test quietly checks nothing.
        assert!(
            templates >= 2,
            "only {templates} ```markdown examples found in {name} — the scanner has stopped \
             matching them"
        );
        assert!(
            configs >= 1,
            "no ```yaml example found in {name} — the scanner has stopped matching them"
        );
    }

    /// The mirror of the check above: that one asks that everything the
    /// document shows is real, this asks that everything real is shown.
    ///
    /// A key nobody can discover is worse here than in the server's own config.
    /// These files live in the *author's* repository, every block that takes
    /// them is `deny_unknown_fields`, and there is no half-working middle: the
    /// name is either found in this document or guessed, and a guess is a
    /// template that silently never appears.
    #[test]
    fn every_key_the_template_model_accepts_is_shown_in_the_documentation() {
        let (name, content) = TEMPLATE_DOCUMENTATION;
        let documented = documented_keys(name, content);
        let source = production_source();
        let model_types = template_model_types(&source);
        let mut checked = 0;

        assert!(
            model_types.len() >= 3,
            "only {} serde model types read out of issue_template.rs — the declaration scanner \
             has stopped following nested models",
            model_types.len()
        );

        for type_name in model_types {
            for field in serde_fields(&source, &type_name) {
                if field.skipped {
                    continue;
                }
                assert!(
                    !field.flattened,
                    "`{}` of {type_name} is flattened, so it has no key of its own — say in {name} \
                     what an author writes in its place before this check can pass",
                    field.field
                );
                assert!(
                    documented.contains(&field.key),
                    "no example in {name} shows `{}` of {type_name}, so the only way to learn the \
                     key exists is to read issue_template.rs — and `deny_unknown_fields` means an \
                     author who guesses the name gets a template that is dropped without a word",
                    field.key
                );
                checked += 1;
            }
        }

        // The floor guards the scanner, not the model: a declaration format it
        // stopped recognising would leave this test asserting nothing.
        assert!(
            checked >= 9,
            "only {checked} keys read off the model — the declaration scanner has stopped matching"
        );
    }

    /// The one value that document promises for a key an author leaves out.
    ///
    /// The two checks above read *names*: every key shown is real, every real
    /// key is shown. The `Default` column beside them was read by neither, and
    /// the value in it — whether the chooser still offers a blank issue — lived
    /// in the code twice over, as a bare `true` in the serde default and
    /// another in `Default::default`. Three copies, no name, and the only thing
    /// keeping them equal was that nobody had edited one.
    ///
    /// The same shape as the four defaults of `docs/ci.md`
    /// (`rg-ci/src/config.rs`), on a table one twentieth the size: a value in
    /// backticks has to be a named constant, prose has to be registered as
    /// prose, and the behaviour is asked of the model rather than read off its
    /// source.
    #[test]
    fn every_default_the_template_documentation_states_is_the_constant_that_produces_it() {
        /// The header of the one table of this document that has a `Default`
        /// column. The `contact_links` table below it has none.
        const DEFAULT_TABLE_HEADER: &str = "| Key | Type | Default | Meaning |";

        /// `Default` cells that describe a behaviour instead of naming a value,
        /// with the reason there is nothing to name. A phrase outside this list
        /// has to be added deliberately, which is what stops "none" quietly
        /// growing into a value nothing holds.
        const PROSE_DEFAULTS: [(&str, &str); 4] = [
            (
                "empty",
                "the absence of a string or a list is not a value standing in for one — there \
                 is no constant behind `String::new()` or `Vec::new()`",
            ),
            (
                "none",
                "the key is absent and nothing is applied in its place",
            ),
            (
                "the file name",
                "taken from the template's own path at parse time, so it differs per file and \
                 no constant could state it",
            ),
            (
                "see below",
                "`about` falls back to the body's excerpt, which is the template's own text — \
                 the paragraph under this table is the description, and there is no value to \
                 put here",
            ),
        ];

        /// The value a `Default` cell states, when it states one and nothing
        /// else. A sentence carrying an incidental code span is not one of
        /// these.
        fn stated_value(cell: &str) -> Option<&str> {
            cell.strip_prefix('`')
                .and_then(|rest| rest.strip_suffix('`'))
                .filter(|value| !value.contains('`'))
        }

        assert_eq!(
            stated_value("`true`"),
            Some("true"),
            "the cell reader does not recognise a value the way the table states one"
        );
        assert_eq!(
            stated_value("either `true` or `false`"),
            None,
            "the cell reader takes a code span out of a sentence for the whole default, so \
             prose would pass for a value"
        );

        let (name, content) = TEMPLATE_DOCUMENTATION;
        // The key spelling is written out — no rule derives
        // `DEFAULT_BLANK_ISSUES_ENABLED` from `blank_issues_enabled` — but the
        // value is read *from* the constant, so renaming it breaks the build
        // and changing it fails this check.
        let paired = [(
            "blank_issues_enabled",
            "DEFAULT_BLANK_ISSUES_ENABLED",
            super::DEFAULT_BLANK_ISSUES_ENABLED.to_string(),
        )];
        let mut seen = BTreeSet::new();
        let mut prose_used = BTreeSet::new();
        let mut inside = false;

        for (index, line) in content.lines().enumerate() {
            let line = line.trim();
            if line == DEFAULT_TABLE_HEADER {
                inside = true;
                continue;
            }
            if !inside {
                continue;
            }
            if !line.starts_with('|') {
                inside = false;
                continue;
            }
            let cells: Vec<&str> = line.split('|').collect();
            if cells.iter().all(|cell| {
                cell.trim()
                    .chars()
                    .all(|c| c == '-' || c == ':' || c.is_whitespace())
            }) {
                continue;
            }
            let key = cells[1].trim().trim_matches('`');
            let cell = cells[3].trim();

            match stated_value(cell) {
                Some(shown) => {
                    let (_, konst, value) = paired
                        .iter()
                        .find(|(paired_key, _, _)| *paired_key == key)
                        .unwrap_or_else(|| {
                            panic!(
                                "{name}:{}: the `{key}` row states `{shown}` as the value an \
                                 omitted key takes, and nothing binds that cell to the code \
                                 that produces it — give the fallback a `const DEFAULT_*` and \
                                 pair it here, or say in prose what the absence does",
                                index + 1
                            )
                        });
                    assert_eq!(
                        shown,
                        value,
                        "{name}:{}: the `{key}` row states `{shown}`, but `{konst}` — what the \
                         parser actually falls back to — is `{value}`. A maintainer who omits \
                         the key gets the second and reads the first",
                        index + 1
                    );
                    seen.insert(key.to_owned());
                }
                None => {
                    let (_, reason) = PROSE_DEFAULTS
                        .iter()
                        .find(|(phrase, _)| *phrase == cell)
                        .unwrap_or_else(|| {
                            panic!(
                                "{name}:{}: the `Default` cell of the `{key}` row reads \
                                 {cell:?}, which is neither a backticked value nor one of the \
                                 phrases this document uses for \"there is no value\" — state \
                                 the value and pair it with its constant, or add the phrase to \
                                 PROSE_DEFAULTS with the reason nothing produces one",
                                index + 1
                            )
                        });
                    assert!(
                        !reason.is_empty(),
                        "a prose default excused without a reason"
                    );
                    prose_used.insert(cell.to_owned());
                }
            }
        }

        for (key, konst, _) in &paired {
            assert!(
                seen.contains(*key),
                "`{konst}` is bound to the `{key}` row of {name}, and no row states a value for \
                 it any more — the constant is held to a page that stopped promising anything"
            );
        }
        for (phrase, _) in PROSE_DEFAULTS {
            assert!(
                prose_used.contains(phrase),
                "PROSE_DEFAULTS still excuses {phrase:?}, which no `Default` cell of {name} \
                 reads any more — drop the entry so the list keeps meaning something"
            );
        }

        // The census, so the next default cannot arrive unstated: every
        // `const DEFAULT_*` this format declares is one an author meets, and
        // has to be paired with the row that states it.
        //
        // Off the CODE view rather than off what `production_source()` hands
        // back. That view keeps comments and literals on purpose — a field's
        // type text is decoded from them after the code view has bounded it —
        // and a line-by-line census reading it counts a `const DEFAULT_…`
        // sitting inside a block comment as a declaration. Both directions are
        // live: red over a constant that does not exist, and green over a
        // pairing whose constant has actually left.
        let source = production_source();
        let code = rust_source::production_rust_code_only(&source);
        let declared: BTreeSet<&str> = code
            .lines()
            .map(str::trim_start)
            .map(|line| line.strip_prefix("pub(crate) ").unwrap_or(line))
            .map(|line| line.strip_prefix("pub ").unwrap_or(line))
            .filter_map(|line| line.strip_prefix("const "))
            .filter_map(|rest| rest.split_once(':'))
            .map(|(constant, _)| constant.trim())
            .filter(|constant| constant.starts_with("DEFAULT_"))
            .collect();
        for constant in &declared {
            assert!(
                paired.iter().any(|(_, name, _)| name == constant),
                "`{constant}` is a built-in default of this format that no row of {name} is \
                 paired with — state it in the `Default` cell of the key it produces, or say \
                 here why no author ever meets it"
            );
        }
        for (_, constant, _) in &paired {
            assert!(
                declared.contains(constant),
                "the pairing above binds `{constant}`, which issue_template.rs no longer \
                 declares — the page would then be held to a constant living somewhere this \
                 check cannot see"
            );
        }

        // The row promises a behaviour, so the behaviour is what is asked —
        // both ways in, since the two used to carry their own copy of the value.
        let omitted: IssueConfig =
            crate::yaml::from_str("contact_links: []").expect("a config with no blank-issue key");
        assert_eq!(
            omitted.blank_issues_enabled,
            super::DEFAULT_BLANK_ISSUES_ENABLED,
            "a `config.yml` that omits `blank_issues_enabled` does not load as \
             `DEFAULT_BLANK_ISSUES_ENABLED` — the serde default and the constant the page is \
             held to have come apart"
        );
        assert_eq!(
            IssueConfig::default().blank_issues_enabled,
            super::DEFAULT_BLANK_ISSUES_ENABLED,
            "`IssueConfig::default()` and the serde default disagree about blank issues — a \
             repository with no `config.yml` at all then gets the other answer, and the page \
             states only one"
        );
    }

    /// The paths are the other half of the contract, and the larger half: three
    /// lists of where to look and one of what is named and not read, none of
    /// them guessable and none of them visible anywhere in the product.
    /// Compared as sets in both directions —
    /// a path this server stopped opening must not stay in the document any
    /// more than a path it opens may be missing from it.
    #[test]
    fn every_path_a_template_may_live_at_is_listed_in_the_documentation() {
        let (name, content) = TEMPLATE_DOCUMENTATION;

        let owned = |paths: &[&str]| -> Vec<String> {
            paths.iter().map(|path| (*path).to_owned()).collect()
        };
        let pull_request_templates = documented_pull_request_templates();

        // The pull-request inventory promises an order as well — "the first of
        // these paths that exists wins" — so it is compared as a list too.
        let marker = "<!-- inventory: pull-request-templates -->";
        assert_eq!(
            inventory_after(name, content, marker),
            pull_request_templates,
            "{name}: the inventory under `{marker}` lists the pull-request template paths in an \
             order other than the one they are tried in"
        );

        for (marker, paths, what) in [
            (
                "<!-- inventory: issue-template-directories -->",
                owned(ISSUE_TEMPLATE_DIRS),
                "directory issue templates are read from",
            ),
            (
                "<!-- inventory: issue-config-paths -->",
                owned(ISSUE_CONFIGS),
                "path the issue chooser configuration is read from",
            ),
            (
                marker,
                pull_request_templates,
                "path the pull-request template is read from",
            ),
            (
                "<!-- inventory: legacy-issue-templates-not-read -->",
                owned(LEGACY_ISSUE_TEMPLATES),
                "path a single-file issue template is named at",
            ),
            (
                "<!-- inventory: pull-request-forms-not-read -->",
                owned(PULL_REQUEST_FORM_TEMPLATES),
                "path a YAML pull-request form is named at",
            ),
            (
                "<!-- inventory: pull-request-template-menus-not-read -->",
                owned(PULL_REQUEST_TEMPLATE_MENUS),
                "directory whose menu of pull-request templates is named",
            ),
        ] {
            let documented: BTreeSet<String> =
                inventory_after(name, content, marker).into_iter().collect();
            let opened: BTreeSet<String> = paths.into_iter().collect();

            let undocumented: Vec<&String> = opened.difference(&documented).collect();
            assert!(
                undocumented.is_empty(),
                "{name}: each of {undocumented:?} is a {what}, and the inventory under `{marker}` \
                 does not list it — an author has no way to learn the path exists"
            );

            let abandoned: Vec<&String> = documented.difference(&opened).collect();
            assert!(
                abandoned.is_empty(),
                "{name}: the inventory under `{marker}` offers each of {abandoned:?} as a {what}, \
                 but nothing opens it any more — a file committed there is read by nobody"
            );
        }

        // The ceiling on a template's size is a rule an author only meets by
        // hitting it, so the document states the number and this ties it to the
        // constant that enforces it.
        assert!(
            content.contains(&format!("{MAX_TEMPLATE_SIZE} bytes")),
            "{name} does not state the {MAX_TEMPLATE_SIZE}-byte ceiling that decides whether a \
             template is served or reported as broken"
        );
    }

    /// The pull-request template paths as the document spells them, in the
    /// order they are tried: an exact candidate is its path, and GitHub's rule
    /// is each name it accepts in that directory, lowercased — the document
    /// states in prose that the case does not matter.
    fn documented_pull_request_templates() -> Vec<String> {
        PULL_REQUEST_TEMPLATES
            .iter()
            .flat_map(|candidate| match *candidate {
                PullRequestTemplatePath::Exact(path) => vec![path.to_owned()],
                PullRequestTemplatePath::GitHub(directory) => GITHUB_PULL_REQUEST_TEMPLATE_NAMES
                    .iter()
                    .map(|name| {
                        if directory.is_empty() {
                            (*name).to_owned()
                        } else {
                            format!("{directory}/{name}")
                        }
                    })
                    .collect(),
            })
            .collect()
    }

    fn committed_repository(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().join("templates");
        let git = rg_git::cli_gateway::GitCommandGateway::new().unwrap();
        git.run_or_bail(
            &["init", "-q", "-b", "main", repository.to_str().unwrap()],
            None,
        )
        .unwrap();
        for arguments in [
            vec!["config", "user.email", "templates@example.com"],
            vec!["config", "user.name", "Templates"],
        ] {
            git.run_or_bail(&arguments, Some(&repository)).unwrap();
        }
        for (path, content) in files {
            let path = repository.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        if !files.is_empty() {
            for arguments in [vec!["add", "-A"], vec!["commit", "-qm", "templates"]] {
                git.run_or_bail(&arguments, Some(&repository)).unwrap();
            }
        }
        (directory, repository)
    }

    #[test]
    fn parses_gitea_markdown_front_matter() {
        let template = parse_markdown_template(
            ".gitea/ISSUE_TEMPLATE/bug.md",
            "----\nname: Bug report\ndescription: Something broke\ntitle: '[Bug] '\nlabels: bug, triage\nassignees: [alice, bob]\nref: release\n----\n## Steps\n",
        )
        .unwrap();
        assert_eq!(template.name, "Bug report");
        assert_eq!(template.about, "Something broke");
        assert_eq!(template.labels, ["bug", "triage"]);
        assert_eq!(template.assignees, ["alice", "bob"]);
        assert_eq!(template.git_ref, "release");
        assert_eq!(template.content, "## Steps\n");
    }

    #[test]
    fn markdown_without_metadata_uses_filename_and_excerpt() {
        let template =
            parse_markdown_template("ISSUE_TEMPLATE/question.md", "Tell us more").unwrap();
        assert_eq!(template.name, "question.md");
        assert_eq!(template.about, "Tell us more");
        assert_eq!(template.content, "Tell us more");
    }

    #[test]
    fn unterminated_front_matter_is_plain_markdown() {
        let source = "---\n# Heading\n";
        assert_eq!(split_front_matter(source), (None, source));
    }

    #[test]
    fn issue_config_defaults_to_blank_enabled() {
        let config: IssueConfig = crate::yaml::from_str("contact_links: []").unwrap();
        assert!(config.blank_issues_enabled);
    }

    #[test]
    fn issue_config_rejects_unknown_keys_instead_of_defaulting_them() {
        let (_directory, repository) = committed_repository(&[(
            ".gitea/ISSUE_TEMPLATE/config.yml",
            "blank_issue_enabled: false\n",
        )]);

        let error = read_issue_config(&repository, "main").unwrap_err();
        let reason = format!("{error:#}");
        assert!(reason.contains("blank_issue_enabled"), "{reason}");
        assert!(reason.contains("unknown field"), "{reason}");

        let config: IssueConfig = crate::yaml::from_str("blank_issues_enabled: false\n").unwrap();
        assert!(!config.blank_issues_enabled);

        let nested_error = crate::yaml::from_str::<IssueConfig>(
            "contact_links:\n  - name: Support\n    url: https://example.com/support\n    about: Ask here\n    icon: help\n",
        )
        .unwrap_err()
        .to_string();
        assert!(nested_error.contains("icon"), "{nested_error}");
    }

    #[test]
    fn malformed_and_unknown_front_matter_are_discovery_errors() {
        let (_directory, repository) = committed_repository(&[
            (
                ".gitea/ISSUE_TEMPLATE/malformed.md",
                "---\nname: [\n---\nBroken body\n",
            ),
            (
                ".gitea/ISSUE_TEMPLATE/typo.md",
                "---\nname: Typo\nabout: Misspelled labels\nlables: [bug]\n---\nTypo body\n",
            ),
            (
                ".gitea/ISSUE_TEMPLATE/valid.md",
                "---\nname: Valid\nabout: Supported metadata\nlabels: [bug]\n---\nValid body\n",
            ),
        ]);

        let discovery = discover_issue_templates(&repository, "main").unwrap();

        assert_eq!(discovery.templates.len(), 1);
        assert_eq!(discovery.templates[0].name, "Valid");
        assert_eq!(discovery.templates[0].labels, ["bug"]);
        assert_eq!(discovery.templates[0].content, "Valid body\n");
        for (file, key) in [("malformed.md", "invalid"), ("typo.md", "lables")] {
            let (path, reason) = discovery
                .errors
                .iter()
                .find(|(path, _)| path.ends_with(file))
                .unwrap_or_else(|| panic!("missing diagnostic for {file}: {:?}", discovery.errors));
            assert_eq!(path, &format!(".gitea/ISSUE_TEMPLATE/{file}"));
            assert!(
                reason.contains("invalid issue template front matter"),
                "{reason}"
            );
            assert!(reason.contains(key), "{reason}");
        }
    }

    /// Front matter is written by whoever can push to the repository, and
    /// every visitor of the "new issue" page makes the server read it. An
    /// alias bomb there must cost one bounded refusal, listed like any other
    /// broken template, and leave the healthy ones served.
    #[test]
    fn an_alias_bomb_in_front_matter_is_a_bounded_discovery_error() {
        // `labels` is the untyped field, so the bomb lives inside it: a key the
        // struct does not know would be refused before anything expands.
        let mut levels = vec!["&a0 [x, x, x, x, x, x, x, x, x, x]".to_string()];
        for level in 1..=9 {
            let items = vec![format!("*a{}", level - 1); 10].join(", ");
            levels.push(format!("&a{level} [{items}]"));
        }
        let bomb = format!(
            "---\nname: Bomb\nlabels: [{}]\n---\nBody\n",
            levels.join(", ")
        );
        let (_directory, repository) = committed_repository(&[
            (".gitea/ISSUE_TEMPLATE/bomb.md", bomb.as_str()),
            (
                ".gitea/ISSUE_TEMPLATE/valid.md",
                "---\nname: Valid\nabout: Supported metadata\n---\nValid body\n",
            ),
        ]);

        let started = std::time::Instant::now();
        let discovery = discover_issue_templates(&repository, "main").unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));

        assert_eq!(discovery.templates.len(), 1);
        assert_eq!(discovery.templates[0].name, "Valid");
        let (_, reason) = discovery
            .errors
            .iter()
            .find(|(path, _)| path.ends_with("bomb.md"))
            .unwrap_or_else(|| panic!("missing diagnostic: {:?}", discovery.errors));
        assert!(reason.contains("alias replay limit"), "{reason}");
    }

    /// Git accepts path bytes that are not UTF-8. Such a template cannot be
    /// served — but the listing must not answer "these are all of them" after
    /// quietly leaving one out. It joins `errors`, the same channel a template
    /// that fails to parse uses, while the healthy ones are unaffected.
    #[cfg(unix)]
    #[test]
    fn an_undecodable_template_name_is_reported_instead_of_dropped() {
        use std::os::unix::ffi::OsStrExt;

        let (_directory, repository) = committed_repository(&[]);
        let git = rg_git::cli_gateway::GitCommandGateway::new().unwrap();

        let template_directory = repository.join(".gitea/ISSUE_TEMPLATE");
        std::fs::create_dir_all(&template_directory).unwrap();
        std::fs::write(
            template_directory.join("bug.md"),
            "---\nname: Bug report\n---\n\n## Steps\n",
        )
        .unwrap();
        // 0xFF can never start a UTF-8 sequence, so this name is undecodable
        // while remaining a perfectly ordinary path to Git.
        let undecodable = std::ffi::OsStr::from_bytes(b"br\xffken.md");
        std::fs::write(template_directory.join(undecodable), "# Broken name\n").unwrap();

        for arguments in [vec!["add", "-A"], vec!["commit", "-qm", "templates"]] {
            git.run_or_bail(&arguments, Some(&repository)).unwrap();
        }

        let discovery = discover_issue_templates(&repository, "main").unwrap();

        assert_eq!(
            discovery
                .templates
                .iter()
                .map(|template| template.file_name.as_str())
                .collect::<Vec<_>>(),
            [".gitea/ISSUE_TEMPLATE/bug.md"],
            "a healthy template keeps its payload"
        );
        let (path, reason) = discovery
            .errors
            .iter()
            .find(|(path, _)| path.contains("ken.md"))
            .expect("the undecodable name must be reported, not dropped");
        assert!(path.starts_with(".gitea/ISSUE_TEMPLATE/"), "{path}");
        assert!(reason.contains("not valid UTF-8"), "{reason}");
    }

    /// A template past the ceiling is refused, and the refusal costs the same
    /// whether it is one byte over or three megabytes over — the size is chosen
    /// by whoever pushes to the repository, and this handle is readable by
    /// everyone who can read it.
    #[test]
    fn an_oversized_template_is_refused_by_its_declared_ceiling() {
        let just_over = "#".repeat(MAX_TEMPLATE_SIZE + 1);
        let far_over = "#".repeat(MAX_TEMPLATE_SIZE * 4);
        let (_directory, repository) = committed_repository(&[
            (
                ".gitea/ISSUE_TEMPLATE/valid.md",
                "---\nname: Valid\nabout: Small enough\n---\nValid body\n",
            ),
            (".gitea/ISSUE_TEMPLATE/just-over.md", &just_over),
            (".gitea/ISSUE_TEMPLATE/far-over.md", &far_over),
        ]);

        let discovery = discover_issue_templates(&repository, "main").unwrap();

        assert_eq!(
            discovery
                .templates
                .iter()
                .map(|template| template.name.as_str())
                .collect::<Vec<_>>(),
            ["Valid"],
            "an oversized neighbour must not cost the templates that fit their ceiling"
        );

        let expected = format!("template is larger than {MAX_TEMPLATE_SIZE} bytes");
        let refusals: Vec<&String> = ["just-over.md", "far-over.md"]
            .iter()
            .map(|file| {
                let (_, reason) = discovery
                    .errors
                    .iter()
                    .find(|(path, _)| path.ends_with(file))
                    .unwrap_or_else(|| panic!("no diagnostic for {file}: {:?}", discovery.errors));
                reason
            })
            .collect();
        for reason in &refusals {
            assert_eq!(
                *reason, &expected,
                "the refusal must name the ceiling and nothing else"
            );
        }
        assert_eq!(
            refusals[0], refusals[1],
            "a template three megabytes over the ceiling is refused in the same words as one a \
             single byte over — the answer does not grow with the excess"
        );
    }

    /// The ordering is the whole fix, and it is invisible to the test above: a
    /// ceiling spent after `git cat-file blob` has already collected the blob
    /// produces exactly the same message, having first paid the memory it was
    /// declared to save. `cat-file` has no cap of its own and neither has the
    /// gateway that collects its output, so the order is asserted where it
    /// lives.
    #[test]
    fn the_template_ceiling_is_spent_before_the_blob_is_read() {
        let code = rust_source::production_rust_code_only(include_str!("issue_template.rs"));
        let start = code
            .find("fn try_read_text_blob(")
            .expect("`try_read_text_blob` must still be the one reader of a template blob");
        let body = &code[start..];
        let end = body[1..]
            .find("\nfn ")
            .map(|offset| offset + 1)
            .unwrap_or(body.len());
        let body = &body[..end];

        let ceiling = body.find("MAX_TEMPLATE_SIZE").expect(
            "`try_read_text_blob` no longer names `MAX_TEMPLATE_SIZE`: nothing bounds the blob \
             it is about to read into memory",
        );
        let read = body.find("git.run(").expect(
            "`try_read_text_blob` no longer runs git — the anchor this ordering is asserted \
             against has moved, so the assertion below proves nothing",
        );
        assert!(
            ceiling < read,
            "`try_read_text_blob` compares against `MAX_TEMPLATE_SIZE` only after `git.run` has \
             collected the blob: a 5 GiB file committed at a template path is then materialised \
             in full and refused afterwards"
        );
    }

    /// card_56b074e9faab, file-count half: the per-file ceiling says nothing
    /// about how many files there are, and an empty template costs nothing to
    /// hold and everything to name, list and report. A repository of them is a
    /// refusal, not a `200` carrying the first few hundred.
    #[test]
    fn a_set_of_empty_templates_runs_out_of_the_file_count_budget() {
        let names: Vec<String> = (0..=MAX_TEMPLATE_FILE_COUNT)
            .map(|index| format!(".gitea/ISSUE_TEMPLATE/t{index:04}.md"))
            .collect();
        let files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "")).collect();
        let (_directory, repository) = committed_repository(&files);

        let error = discover_issue_templates(&repository, "main")
            .expect_err("a set past the file-count budget must be refused, not truncated");
        let rendered = format!("{error:#}");

        assert!(
            rendered.contains(&format!(
                "more than {MAX_TEMPLATE_FILE_COUNT} issue templates"
            )),
            "the refusal does not name the limit it is: {rendered}"
        );
        assert!(
            error
                .downcast_ref::<crate::error::InvalidRequest>()
                .is_some(),
            "the shape of the repository is the client's to fix, so this is not a 5xx: {rendered}"
        );
    }

    /// The aggregate-byte half: every template here is comfortably inside
    /// `MAX_TEMPLATE_SIZE`, and the set is not. The per-file number multiplied
    /// by the file count is the memory a repository could ask for before this
    /// budget existed.
    #[test]
    fn individually_acceptable_templates_run_out_of_the_aggregate_byte_budget() {
        // Well inside the per-file ceiling, and few enough to stay inside the
        // file count — so only the byte budget can refuse this set.
        let body = "#".repeat(MAX_TEMPLATE_SIZE - 1024);
        let count = (MAX_TEMPLATE_TOTAL_BYTES as usize / body.len()) + 2;
        assert!(
            count <= MAX_TEMPLATE_FILE_COUNT,
            "this fixture would trip the file-count budget instead of the byte budget"
        );
        let names: Vec<String> = (0..count)
            .map(|index| format!(".gitea/ISSUE_TEMPLATE/big{index:04}.md"))
            .collect();
        let files: Vec<(&str, &str)> = names
            .iter()
            .map(|name| (name.as_str(), body.as_str()))
            .collect();
        let (_directory, repository) = committed_repository(&files);

        let error = discover_issue_templates(&repository, "main")
            .expect_err("a set past the aggregate byte budget must be refused");
        let rendered = format!("{error:#}");

        assert!(
            rendered.contains(&format!("{MAX_TEMPLATE_TOTAL_BYTES}-byte total limit")),
            "the refusal does not name the limit it is: {rendered}"
        );
        assert!(
            error
                .downcast_ref::<crate::error::InvalidRequest>()
                .is_some(),
            "the shape of the repository is the client's to fix, so this is not a 5xx: {rendered}"
        );
    }

    /// The budget is spent against the tree listing, before a single
    /// `cat-file blob` runs — a budget charged after the allocation costs
    /// exactly the memory it was declared to save. Invisible to the two tests
    /// above: a set refused after being read is refused in the same words.
    #[test]
    fn the_set_budget_is_spent_before_any_template_is_read() {
        let code = rust_source::production_rust_code_only(include_str!("issue_template.rs"));
        let start = code
            .find("fn list_directory(")
            .expect("`list_directory` must still be where the set is measured");
        let body = &code[start..];
        let end = body[1..]
            .find("\nfn ")
            .map(|offset| offset + 1)
            .unwrap_or(body.len());
        let body = &body[..end];

        assert!(
            body.contains("charge_file(") && body.contains("charge_bytes("),
            "`list_directory` no longer charges the set budget, so nothing bounds the set the \
             caller is about to read"
        );
        assert!(
            !body.contains("cat-file"),
            "`list_directory` now reads blobs of its own: the budget it charges is no longer \
             spent strictly before every read it bounds"
        );

        let reader = code
            .find("fn read_measured_template(")
            .expect("the discovery reader must still be `read_measured_template`");
        let discovery = code
            .find("fn discover_issue_templates(")
            .expect("discovery must still be here");
        let loop_body = &code[discovery..];
        let listing = loop_body
            .find("list_directory(")
            .expect("discovery no longer lists through the measured path");
        let read = loop_body
            .find("read_measured_template(")
            .expect("discovery no longer reads through the measured path");
        assert!(
            listing < read,
            "discovery reads templates before it has listed and charged for them"
        );
        assert!(reader > 0, "anchor check");
    }

    /// The listing must not walk nested trees it then discards: `-r` had git
    /// collect every file under the template directory, at any depth, so this
    /// could throw all but the top level away. The size comes with it, which is
    /// what lets the budget be spent before any read.
    #[test]
    fn the_template_listing_is_neither_recursive_nor_nameless() {
        // The boundary comes from the code-only view, which blanks literals and
        // comments; the literal itself is decoded from the source at the same
        // offsets, because the two views are byte-aligned. Reading the flags
        // out of the code-only view would find nothing at all, and reading the
        // boundary out of the source would let a comment stand in for the call.
        let source = production_source();
        let code = rust_source::production_rust_code_only(include_str!("issue_template.rs"));
        let start = code
            .find("fn list_directory(")
            .expect("`list_directory` must still exist");
        let end = code[start + 1..]
            .find("\nfn ")
            .map(|offset| start + 1 + offset)
            .unwrap_or(code.len());
        // After `card_211609351853`, the listing is bounded through
        // `run_bounded`. Match either form so the guard survives a swap
        // between the two — what it asserts is the ls-tree flag shape.
        let run = code[start..end]
            .find("git.run_bounded(")
            .or_else(|| code[start..end].find("git.run("))
            .map(|offset| start + offset)
            .expect("`list_directory` no longer runs git");

        let arguments = &source[run..end.min(run + 200)];
        assert!(
            arguments.contains("\"-lz\""),
            "the listing no longer asks for sizes, so the budget has nothing to charge against \
             before the first read: {arguments}"
        );
        assert!(
            !arguments.contains("\"-rz\"") && !arguments.contains("\"-r\""),
            "the listing walks every nested tree under the template directory again and \
             discards the result: {arguments}"
        );
        assert!(
            !arguments.contains("--name-only"),
            "a name-only listing carries no size, so the ceiling would have to be re-asked per \
             file and spent after the listing rather than with it: {arguments}"
        );
    }

    /// A nested directory under the template directory is not a template, and
    /// neither is a directory *named* like one. The non-recursive listing is
    /// what makes the second case visible at all.
    #[test]
    fn nested_and_directory_shaped_entries_are_not_templates() {
        let (_directory, repository) = committed_repository(&[
            (
                ".gitea/ISSUE_TEMPLATE/bug.md",
                "---\nname: Bug\nabout: Real\n---\nBody\n",
            ),
            (".gitea/ISSUE_TEMPLATE/nested/deep.md", "Not a template\n"),
            (
                ".gitea/ISSUE_TEMPLATE/decoy.md/inside.md",
                "Not a template\n",
            ),
        ]);

        let discovery = discover_issue_templates(&repository, "main").unwrap();

        assert_eq!(
            discovery
                .templates
                .iter()
                .map(|template| template.file_name.as_str())
                .collect::<Vec<_>>(),
            [".gitea/ISSUE_TEMPLATE/bug.md"],
            "only the directory's own Markdown files are templates"
        );
        assert!(
            discovery.errors.is_empty(),
            "a nested tree is not a broken template, so it is not a diagnostic either: {:?}",
            discovery.errors
        );
    }

    /// A directory committed where a template belongs is not a template. It used
    /// to reach `cat-file blob`, which failed on a tree and turned the whole
    /// lookup into an error; the size lookup now sees the entry is not a blob
    /// and lets the remaining candidate paths be tried.
    #[test]
    fn a_directory_at_a_template_path_does_not_hide_the_real_template() {
        let (_directory, repository) = committed_repository(&[
            ("PULL_REQUEST_TEMPLATE.md/notes.md", "Not a template\n"),
            (".gitea/PULL_REQUEST_TEMPLATE.md", "## Checklist\n"),
        ]);

        let template = read_pull_request_template(&repository, "main")
            .unwrap()
            .expect("the candidate behind the directory must still be found");

        assert_eq!(template.file_name, ".gitea/PULL_REQUEST_TEMPLATE.md");
        assert_eq!(template.content, "## Checklist\n");
    }

    /// card_7c39212f8fff: a repository that moved here from GitLab keeps its
    /// issue templates in `.gitlab/issue_templates/` — plural — and that
    /// directory used to be read by nobody.
    #[test]
    fn gitlab_issue_templates_are_offered() {
        let (_directory, repository) =
            committed_repository(&[(".gitlab/issue_templates/bug.md", "## What happened\n")]);

        let discovery = discover_issue_templates(&repository, "main").unwrap();

        assert!(discovery.errors.is_empty(), "{:?}", discovery.errors);
        assert_eq!(
            discovery
                .templates
                .iter()
                .map(|template| (template.file_name.as_str(), template.name.as_str()))
                .collect::<Vec<_>>(),
            [(".gitlab/issue_templates/bug.md", "bug.md")]
        );
    }

    /// card_7c39212f8fff: GitLab fills a new merge request from `Default.md`
    /// in its template directory, GitHub also looks for the pull-request
    /// template under `docs/`. Each alone is found; the directory's other
    /// GitLab templates are a menu GitLab offers, not a default, and are left
    /// alone.
    #[test]
    fn gitlab_default_and_docs_pull_request_templates_are_found() {
        for (files, expected) in [
            (
                &[
                    (".gitlab/merge_request_templates/Default.md", "## MR\n"),
                    (".gitlab/merge_request_templates/Bug.md", "## Bug\n"),
                ][..],
                Some((".gitlab/merge_request_templates/Default.md", "## MR\n")),
            ),
            (
                &[(".gitlab/merge_request_templates/default.md", "## mr\n")][..],
                Some((".gitlab/merge_request_templates/default.md", "## mr\n")),
            ),
            (
                &[(".gitlab/merge_request_templates/Bug.md", "## Bug\n")][..],
                None,
            ),
            (
                &[("docs/pull_request_template.md", "## Docs\n")][..],
                Some(("docs/pull_request_template.md", "## Docs\n")),
            ),
        ] {
            let (_directory, repository) = committed_repository(files);
            let template = read_pull_request_template(&repository, "main").unwrap();
            assert_eq!(
                template
                    .as_ref()
                    .map(|template| (template.file_name.as_str(), template.content.as_str())),
                expected,
                "{files:?}"
            );
        }
    }

    /// card_0a9377f1e686: GitHub matches the pull-request template's name
    /// without regard to case and takes `.md` or `.txt`, in the root, `docs/`
    /// and `.github/`. Every spelling it accepts is found here, in its place in
    /// the candidate order, and nothing GitHub would not accept is.
    #[test]
    fn github_pull_request_template_is_found_by_its_rule_not_its_path() {
        for (files, expected) in [
            (
                &[(".github/Pull_Request_Template.txt", "## txt\n")][..],
                Some((".github/Pull_Request_Template.txt", "## txt\n")),
            ),
            (
                &[("docs/PULL_REQUEST_TEMPLATE.TXT", "## docs\n")][..],
                Some(("docs/PULL_REQUEST_TEMPLATE.TXT", "## docs\n")),
            ),
            (
                &[("Pull_Request_Template.md", "## root\n")][..],
                Some(("Pull_Request_Template.md", "## root\n")),
            ),
            // Two spellings in one directory: Markdown before text, and the
            // old exact order between the two Markdown spellings.
            (
                &[
                    (".github/pull_request_template.txt", "## txt\n"),
                    (".github/Pull_Request_Template.md", "## md\n"),
                ][..],
                Some((".github/Pull_Request_Template.md", "## md\n")),
            ),
            (
                &[
                    ("pull_request_template.md", "## lower\n"),
                    ("PULL_REQUEST_TEMPLATE.md", "## upper\n"),
                ][..],
                Some(("PULL_REQUEST_TEMPLATE.md", "## upper\n")),
            ),
            // The rule keeps its place in the order: the root before
            // `.forgejo/`, `.gitea/` before `.github/`.
            (
                &[
                    ("pull_request_template.TXT", "## root\n"),
                    (".forgejo/PULL_REQUEST_TEMPLATE.md", "## forgejo\n"),
                ][..],
                Some(("pull_request_template.TXT", "## root\n")),
            ),
            (
                &[
                    (".github/PULL_REQUEST_TEMPLATE.txt", "## github\n"),
                    (".gitea/PULL_REQUEST_TEMPLATE.md", "## gitea\n"),
                ][..],
                Some((".gitea/PULL_REQUEST_TEMPLATE.md", "## gitea\n")),
            ),
            // A directory named like the template is not one.
            (
                &[
                    (".github/pull_request_template.md/notes.md", "## no\n"),
                    ("docs/pull_request_template.md", "## docs\n"),
                ][..],
                Some(("docs/pull_request_template.md", "## docs\n")),
            ),
            // Not names GitHub reads: another extension, a nested file, and
            // GitHub's directory of templates picked by a query parameter.
            (
                &[
                    (".github/pull_request_template.rst", "## no\n"),
                    (".github/nested/pull_request_template.md", "## no\n"),
                    (".github/PULL_REQUEST_TEMPLATE/feature.md", "## no\n"),
                    ("Xpull_request_template.md", "## no\n"),
                ][..],
                None,
            ),
        ] {
            let (_directory, repository) = committed_repository(files);
            let template = read_pull_request_template(&repository, "main").unwrap();
            assert_eq!(
                template
                    .as_ref()
                    .map(|template| (template.file_name.as_str(), template.content.as_str())),
                expected,
                "{files:?}"
            );
        }
    }

    /// The size ceiling is spent on a template found by GitHub's rule as it is
    /// on an exact candidate: a refusal, not a template read whole and cut.
    #[test]
    fn github_pull_request_template_over_the_ceiling_is_refused() {
        let oversized = "a".repeat(MAX_TEMPLATE_SIZE + 1);
        let (_directory, repository) =
            committed_repository(&[(".github/Pull_Request_Template.md", oversized.as_str())]);

        let error = read_pull_request_template(&repository, "main").unwrap_err();

        assert!(
            format!("{error:#}").contains(&format!("larger than {MAX_TEMPLATE_SIZE} bytes")),
            "{error:#}"
        );
    }

    /// card_04b603522857: a repository that moved here from Forgejo keeps its
    /// templates under `.forgejo/` — and its pull-request template and chooser
    /// configuration there too — which Forgejo reads before `.gitea/`.
    #[test]
    fn forgejo_templates_are_offered() {
        let (_directory, repository) =
            committed_repository(&[(".forgejo/ISSUE_TEMPLATE/bug.md", "## What happened\n")]);
        let discovery = discover_issue_templates(&repository, "main").unwrap();
        assert!(discovery.errors.is_empty(), "{:?}", discovery.errors);
        assert_eq!(
            discovery
                .templates
                .iter()
                .map(|template| (template.file_name.as_str(), template.name.as_str()))
                .collect::<Vec<_>>(),
            [(".forgejo/ISSUE_TEMPLATE/bug.md", "bug.md")]
        );

        let (_directory, repository) = committed_repository(&[
            (".forgejo/PULL_REQUEST_TEMPLATE.md", "## Forgejo\n"),
            (".gitea/PULL_REQUEST_TEMPLATE.md", "## Gitea\n"),
            (
                ".forgejo/issue_template/config.yml",
                "blank_issues_enabled: false\n",
            ),
            (
                ".gitea/ISSUE_TEMPLATE/config.yml",
                "blank_issues_enabled: true\n",
            ),
        ]);
        let template = read_pull_request_template(&repository, "main")
            .unwrap()
            .expect("the Forgejo template is found");
        assert_eq!(
            (template.file_name.as_str(), template.content.as_str()),
            (".forgejo/PULL_REQUEST_TEMPLATE.md", "## Forgejo\n"),
            "Forgejo's own directory wins over `.gitea/`, as it does there"
        );
        assert!(
            !read_issue_config(&repository, "main")
                .unwrap()
                .blank_issues_enabled,
            "the `.forgejo/` configuration is the one read"
        );
    }

    /// Forgejo also keeps issue templates under `docs/`.
    #[test]
    fn forgejo_docs_issue_templates_are_offered() {
        let (_directory, repository) =
            committed_repository(&[("docs/issue_template/question.md", "## Ask\n")]);
        let discovery = discover_issue_templates(&repository, "main").unwrap();
        assert_eq!(
            discovery
                .templates
                .iter()
                .map(|template| template.file_name.as_str())
                .collect::<Vec<_>>(),
            ["docs/issue_template/question.md"]
        );
    }

    /// The YAML forms an import names are the files this module does not read:
    /// none of them is a Markdown candidate, and a configuration is not a form.
    #[test]
    fn a_yaml_form_is_never_a_template_this_server_reads() {
        let read = documented_pull_request_templates();
        for path in PULL_REQUEST_FORM_TEMPLATES {
            assert!(
                !read.iter().any(|read| read.eq_ignore_ascii_case(path)),
                "{path} is read now; drop it from PULL_REQUEST_FORM_TEMPLATES"
            );
            assert!(path.ends_with(".yaml") || path.ends_with(".yml"), "{path}");
        }
        for path in LEGACY_ISSUE_TEMPLATES {
            let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
            assert!(
                !ISSUE_TEMPLATE_DIRS.contains(&directory),
                "{path} sits in a template directory and is read as a template there"
            );
        }
        assert!(is_issue_form_name("bug.yml"));
        assert!(is_issue_form_name("Feature.YAML"));
        assert!(!is_issue_form_name("config.yml"));
        assert!(!is_issue_form_name("config.yaml"));
        assert!(!is_issue_form_name("bug.md"));
    }
}
