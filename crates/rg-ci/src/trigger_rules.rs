//! Validation and matching rules for event `types:` filters (`pull_request`
//! and `release`).
//!
//! Kept in its own module so workflow trigger evolution stays out of the large
//! `gitea_actions.rs` translation paths.

use crate::gitea_actions::EventFilter;

/// Default activity types for `on: pull_request` when `types:` is omitted —
/// GitHub's own default set (`ready_for_review` is opted into via `types:`).
pub(crate) const PULL_REQUEST_TYPES: [&str; 3] = [
    rg_core::pull_request::ci::PR_ACTION_OPENED,
    rg_core::pull_request::ci::PR_ACTION_SYNCHRONIZE,
    rg_core::pull_request::ci::PR_ACTION_REOPENED,
];

/// Every activity type accepted under `on.pull_request.types:`.
pub(crate) const PULL_REQUEST_SUPPORTED_TYPES: [&str; 4] = [
    rg_core::pull_request::ci::PR_ACTION_OPENED,
    rg_core::pull_request::ci::PR_ACTION_SYNCHRONIZE,
    rg_core::pull_request::ci::PR_ACTION_REOPENED,
    rg_core::pull_request::ci::PR_ACTION_READY_FOR_REVIEW,
];

/// Activity types emitted on release publication.
///
/// GitHub documents seven `release` types (`published`, `unpublished`,
/// `created`, `edited`, `deleted`, `prereleased`, `released`). ForgeKeep emits
/// `release` CI on publication (direct publish and draft -> published), which
/// satisfies `published`, `created` (direct publish only), `released`
/// (non-prerelease only), and `prereleased` (direct prerelease only). The other
/// three (`unpublished`, `edited`, `deleted`) are refused by name.
pub(crate) const RELEASE_TYPES: [&str; 4] = ["published", "created", "released", "prereleased"];

/// Whether `trigger_name` accepts a `types:` key under `on.<trigger>:`.
pub(crate) fn trigger_accepts_types_key(trigger_name: &str) -> bool {
    trigger_name == rg_core::pull_request::ci::PULL_REQUEST_EVENT
        || trigger_name == rg_core::ci::RELEASE_EVENT
}

/// Validate the `types:` value of one trigger, if present.
///
/// Returns `Ok(())` when `types:` is absent or valid, or a descriptive error
/// naming `<trigger_name>.types` and the offending value(s).
pub(crate) fn validate_trigger_types(
    trigger_name: &str,
    filter: &EventFilter,
) -> std::result::Result<(), String> {
    let Some(raw) = filter.other.get("types") else {
        return Ok(());
    };
    if !trigger_accepts_types_key(trigger_name) {
        return Err(format!("{trigger_name}.types"));
    }
    let allowed = supported_types_for(trigger_name);
    let declared = parse_types_value(trigger_name, raw)?;
    if declared.is_empty() {
        return Err(format!(
            "{trigger_name}.types declares no activity type (supported: {})",
            allowed.join(", ")
        ));
    }
    let mut unsupported: Vec<String> = declared
        .iter()
        .filter(|item| !allowed.contains(&item.as_str()))
        .cloned()
        .collect();
    unsupported.sort();
    unsupported.dedup();
    if !unsupported.is_empty() {
        return Err(format!(
            "{trigger_name}.types includes unsupported activity type(s): {} (supported: {})",
            unsupported.join(", "),
            allowed.join(", ")
        ));
    }
    Ok(())
}

/// Whether `action` satisfies the `types:` filter (or default types) of
/// `trigger_name`.
///
/// `action` may be a single activity type (`"opened"`) or a comma-separated set
/// of activity types satisfied simultaneously by one publication event (e.g.
/// `"published,created,released"` for a direct non-prerelease publication).
///
/// `action = None` means the caller has no specific activity type (e.g. a
/// pipeline retry of a pre-W28 run, fork CI approval, or `merge_group` alias)
/// and matches any valid trigger declaration.
pub(crate) fn action_matches_filter(
    trigger_name: &str,
    filter: Option<&EventFilter>,
    action: Option<&str>,
) -> bool {
    let Some(action) = action else {
        return true;
    };
    let mut actions = action.split(',').filter(|a| !a.is_empty());
    let Some(raw) = filter.and_then(|f| f.other.get("types")) else {
        let defaults = default_types_for(trigger_name);
        return defaults.is_empty() || actions.any(|candidate| defaults.contains(&candidate));
    };
    let Ok(declared) = parse_types_value(trigger_name, raw) else {
        return false;
    };
    actions.any(|candidate| declared.iter().any(|item| item == candidate))
}

/// Pick the `github.event.action` value a matched workflow sees for `action`.
///
/// When `types:` is declared under `on.<trigger>:`, returns the first declared
/// type that matched `action` (so `release: { types: [created] }` sees
/// `"created"` rather than `"published"`). When `types:` is omitted (bare
/// `on: release` / `on: pull_request`), returns [`primary_action`] (e.g.
/// `"published"` for `release`, or the single PR action).
pub(crate) fn matched_event_action(
    trigger_name: &str,
    filter: Option<&EventFilter>,
    action: Option<&str>,
) -> Option<String> {
    let raw_action = action?;
    let candidates: Vec<&str> = raw_action.split(',').filter(|a| !a.is_empty()).collect();
    if candidates.is_empty() {
        return None;
    }
    if let Some(raw_types) = filter.and_then(|f| f.other.get("types")) {
        if let Ok(declared) = parse_types_value(trigger_name, raw_types) {
            if let Some(matched) = declared
                .into_iter()
                .find(|item| candidates.iter().any(|candidate| candidate == item))
            {
                return Some(matched);
            }
        }
    }
    rg_process::event_context::primary_action(Some(raw_action)).map(str::to_owned)
}

fn supported_types_for(trigger_name: &str) -> &'static [&'static str] {
    if trigger_name == rg_core::pull_request::ci::PULL_REQUEST_EVENT {
        &PULL_REQUEST_SUPPORTED_TYPES
    } else if trigger_name == rg_core::ci::RELEASE_EVENT {
        &RELEASE_TYPES
    } else {
        &[]
    }
}

fn default_types_for(trigger_name: &str) -> &'static [&'static str] {
    if trigger_name == rg_core::pull_request::ci::PULL_REQUEST_EVENT {
        &PULL_REQUEST_TYPES
    } else if trigger_name == rg_core::ci::RELEASE_EVENT {
        &RELEASE_TYPES
    } else {
        &[]
    }
}

fn parse_types_value(
    trigger_name: &str,
    raw: &serde_json::Value,
) -> std::result::Result<Vec<String>, String> {
    match raw {
        serde_json::Value::String(one) => Ok(vec![one.clone()]),
        serde_json::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(text) => out.push(text.to_owned()),
                    None => {
                        return Err(format!("{trigger_name}.types entries must be strings"));
                    }
                }
            }
            Ok(out)
        }
        serde_json::Value::Null => Ok(Vec::new()),
        _ => Err(format!(
            "{trigger_name}.types must be a string or a list of strings"
        )),
    }
}

#[cfg(test)]
mod tests {
    use crate::gitea_actions::{ChangedPaths, GiteaWorkflow};

    #[test]
    fn workflow_dispatch_input_without_type_defaults_to_string() {
        let yaml = r#"
on:
  workflow_dispatch:
    inputs:
      tag:
        description: Release tag
        default: v1.0.0
      note:
        required: false
jobs:
  run:
    steps:
      - run: echo "${{ inputs.tag }} ${{ inputs.note }}"
"#;
        let mut wf = GiteaWorkflow::parse(yaml).unwrap();
        wf.validate_supported_triggers().unwrap();
        let schema = wf.workflow_dispatch_input_schema().unwrap().unwrap();
        assert_eq!(schema.len(), 2);
        assert_eq!(schema[0].name, "note");
        assert_eq!(schema[0].input_type, "string");
        assert_eq!(schema[1].name, "tag");
        assert_eq!(schema[1].input_type, "string");
        assert_eq!(schema[1].default.as_deref(), Some("v1.0.0"));

        let mut provided = std::collections::HashMap::new();
        provided.insert("note".to_string(), "hello".to_string());
        wf.resolve_dispatch_inputs(&provided).unwrap();
    }

    #[test]
    fn workflow_call_input_without_type_is_still_refused() {
        let yaml = r#"
on:
  workflow_call:
    inputs:
      tag:
        default: v1.0.0
jobs:
  run:
    steps:
      - run: echo hi
"#;
        let wf = GiteaWorkflow::parse(yaml).unwrap();
        let err = wf.validate_supported_triggers().unwrap_err().to_string();
        assert!(err.contains("workflow_call.inputs.tag.type"), "{err}");
    }

    #[test]
    fn pull_request_types_accepts_defaults_and_subsets_and_filters_actions() {
        let yaml_all = r#"
on:
  pull_request:
    types: [opened, synchronize, reopened]
jobs:
  ci:
    steps:
      - run: echo ok
"#;
        let wf_all = GiteaWorkflow::parse(yaml_all).unwrap();
        wf_all.validate_supported_triggers().unwrap();
        for act in ["opened", "synchronize", "reopened"] {
            assert!(
                wf_all.matches_event_action(
                    "pull_request",
                    Some(act),
                    "refs/pull/1/head",
                    "main",
                    &ChangedPaths::unknown(),
                ),
                "expected {act} to match"
            );
        }

        // Narrow subset: only opened and reopened — synchronize must NOT match.
        let yaml_sub = r#"
on:
  pull_request:
    types: [opened, reopened]
jobs:
  ci:
    steps:
      - run: echo ok
"#;
        let wf_sub = GiteaWorkflow::parse(yaml_sub).unwrap();
        wf_sub.validate_supported_triggers().unwrap();
        assert!(wf_sub.matches_event_action(
            "pull_request",
            Some("opened"),
            "refs/pull/1/head",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(wf_sub.matches_event_action(
            "pull_request",
            Some("reopened"),
            "refs/pull/1/head",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(!wf_sub.matches_event_action(
            "pull_request",
            Some("synchronize"),
            "refs/pull/1/head",
            "main",
            &ChangedPaths::unknown(),
        ));
        // Single string form: `types: opened`
        let yaml_one = r#"
on:
  pull_request:
    types: opened
jobs:
  ci:
    steps:
      - run: echo ok
"#;
        let wf_one = GiteaWorkflow::parse(yaml_one).unwrap();
        wf_one.validate_supported_triggers().unwrap();
        assert!(wf_one.matches_event_action(
            "pull_request",
            Some("opened"),
            "refs/pull/1/head",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(!wf_one.matches_event_action(
            "pull_request",
            Some("reopened"),
            "refs/pull/1/head",
            "main",
            &ChangedPaths::unknown(),
        ));
    }

    #[test]
    fn pull_request_types_rejects_unsupported_types_empty_and_wrong_trigger() {
        for (yaml, must_contain) in [
            (
                "on:\n  pull_request:\n    types: [opened, labeled]\njobs:\n  a:\n    steps:\n      - run: echo 1\n",
                "labeled",
            ),
            (
                "on:\n  pull_request:\n    types: [closed]\njobs:\n  a:\n    steps:\n      - run: echo 1\n",
                "closed",
            ),
            (
                "on:\n  pull_request:\n    types: []\njobs:\n  a:\n    steps:\n      - run: echo 1\n",
                "pull_request.types",
            ),
            (
                "on:\n  push:\n    types: [opened]\njobs:\n  a:\n    steps:\n      - run: echo 1\n",
                "push.types",
            ),
        ] {
            let wf = GiteaWorkflow::parse(yaml).unwrap();
            let err = wf.validate_supported_triggers().unwrap_err().to_string();
            assert!(err.contains(must_contain), "{yaml} -> {err}");
        }
    }

    #[test]
    fn release_trigger_accepts_publication_types_and_refuses_unsupported_types_and_ref_filters() {
        use rg_core::ci::{
            RELEASE_ACTION_DIRECT, RELEASE_ACTION_DIRECT_PRERELEASE, RELEASE_ACTION_FROM_DRAFT,
            RELEASE_ACTION_FROM_DRAFT_PRERELEASE, RELEASE_EVENT,
        };

        let bare =
            GiteaWorkflow::parse("on: release\njobs:\n  p:\n    steps:\n      - run: echo ok\n")
                .unwrap();
        bare.validate_supported_triggers().unwrap();
        for action in [
            RELEASE_ACTION_DIRECT,
            RELEASE_ACTION_DIRECT_PRERELEASE,
            RELEASE_ACTION_FROM_DRAFT,
            RELEASE_ACTION_FROM_DRAFT_PRERELEASE,
        ] {
            assert!(bare.matches_event_action(
                RELEASE_EVENT,
                Some(action),
                "refs/tags/v1.0.0",
                "main",
                &ChangedPaths::unknown(),
            ));
        }

        // `types: [created]` (npm-publish.yml): direct publish only, NOT draft -> publish.
        let created = GiteaWorkflow::parse(
            "on:\n  release:\n    types: [created]\njobs:\n  p:\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        created.validate_supported_triggers().unwrap();
        assert!(created.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_DIRECT),
            "refs/tags/v1.0.0",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(created.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_DIRECT_PRERELEASE),
            "refs/tags/v1.0.0-rc1",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(!created.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_FROM_DRAFT),
            "refs/tags/v1.0.0",
            "main",
            &ChangedPaths::unknown(),
        ));

        // `types: [released]`: non-prerelease only.
        let released = GiteaWorkflow::parse(
            "on:\n  release:\n    types: [released]\njobs:\n  p:\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        released.validate_supported_triggers().unwrap();
        assert!(released.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_DIRECT),
            "refs/tags/v1.0.0",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(released.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_FROM_DRAFT),
            "refs/tags/v1.0.0",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(!released.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_DIRECT_PRERELEASE),
            "refs/tags/v1.0.0-rc1",
            "main",
            &ChangedPaths::unknown(),
        ));

        // `types: [prereleased]`: direct prerelease only, NOT draft -> prerelease.
        let prereleased = GiteaWorkflow::parse(
            "on:\n  release:\n    types: [prereleased]\njobs:\n  p:\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        prereleased.validate_supported_triggers().unwrap();
        assert!(prereleased.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_DIRECT_PRERELEASE),
            "refs/tags/v1.0.0-rc1",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(!prereleased.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_DIRECT),
            "refs/tags/v1.0.0",
            "main",
            &ChangedPaths::unknown(),
        ));
        assert!(!prereleased.matches_event_action(
            RELEASE_EVENT,
            Some(RELEASE_ACTION_FROM_DRAFT_PRERELEASE),
            "refs/tags/v1.0.0-rc1",
            "main",
            &ChangedPaths::unknown(),
        ));

        // Unsupported release types & ref filters refused by name.
        for (yaml, expected) in [
            (
                "on:\n  release:\n    types: [unpublished]\njobs:\n  p:\n    steps:\n      - run: echo 1\n",
                "unpublished",
            ),
            (
                "on:\n  release:\n    types: [edited]\njobs:\n  p:\n    steps:\n      - run: echo 1\n",
                "edited",
            ),
            (
                "on:\n  release:\n    types: [deleted]\njobs:\n  p:\n    steps:\n      - run: echo 1\n",
                "deleted",
            ),
            (
                "on:\n  release:\n    branches: [main]\njobs:\n  p:\n    steps:\n      - run: echo 1\n",
                "release.branches",
            ),
        ] {
            let wf = GiteaWorkflow::parse(yaml).unwrap();
            let err = wf.validate_supported_triggers().unwrap_err().to_string();
            assert!(err.contains(expected), "missing {expected:?} in: {err}");
        }
    }

    #[test]
    fn starter_workflows_pass_trigger_validation() {
        let npm_publish = r#"
name: Node.js Package
on:
  release:
    types: [created]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: npm ci && npm test
"#;
        let python_publish = r#"
name: Upload Python Package
on:
  release:
    types: [published]
jobs:
  release-build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: python -m build
"#;
        let docker_publish = r#"
name: Docker
on:
  schedule:
    - cron: '30 8 * * *'
  push:
    branches: [main]
    tags: ['v*.*.*']
  pull_request:
    branches: [main]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: echo build
"#;
        for (name, yaml) in [
            ("npm-publish.yml", npm_publish),
            ("python-publish.yml", python_publish),
            ("docker-publish.yml", docker_publish),
        ] {
            let wf = GiteaWorkflow::parse(yaml)
                .unwrap_or_else(|e| panic!("{name} failed to parse: {e}"));
            wf.validate_supported_triggers()
                .unwrap_or_else(|e| panic!("{name} failed trigger validation: {e}"));
        }
    }

    #[test]
    fn pull_request_ready_for_review_requires_explicit_types_opt_in() {
        let bare = GiteaWorkflow::parse(
            "on: pull_request\njobs:\n  b:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        bare.validate_supported_triggers().unwrap();
        let empty = crate::gitea_actions::ChangedPaths::default();
        assert!(bare.matches_event_action(
            "pull_request",
            Some("opened"),
            "refs/pull/1/head",
            "main",
            &empty
        ));
        assert!(
            !bare.matches_event_action(
                "pull_request",
                Some("ready_for_review"),
                "refs/pull/1/head",
                "main",
                &empty
            ),
            "bare `on: pull_request` must not trigger on `ready_for_review`"
        );

        let opted_in = GiteaWorkflow::parse(
            "on:\n  pull_request:\n    types: [opened, ready_for_review]\njobs:\n  b:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        opted_in.validate_supported_triggers().unwrap();
        assert!(opted_in.matches_event_action(
            "pull_request",
            Some("ready_for_review"),
            "refs/pull/1/head",
            "main",
            &empty
        ));
        assert!(!opted_in.matches_event_action(
            "pull_request",
            Some("synchronize"),
            "refs/pull/1/head",
            "main",
            &empty
        ));
    }

    #[test]
    fn release_matched_event_action_picks_first_matching_declared_type_or_published() {
        let bare = GiteaWorkflow::parse(
            "on: release\njobs:\n  b:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        assert_eq!(
            bare.matched_event_action("release", Some("published,created,released"))
                .as_deref(),
            Some("published")
        );

        let created_only = GiteaWorkflow::parse(
            "on:\n  release:\n    types: [created]\njobs:\n  b:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        assert_eq!(
            created_only
                .matched_event_action("release", Some("published,created,released"))
                .as_deref(),
            Some("created")
        );

        let ordered = GiteaWorkflow::parse(
            "on:\n  release:\n    types: [prereleased, released, published]\njobs:\n  b:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
        )
        .unwrap();
        assert_eq!(
            ordered
                .matched_event_action("release", Some("published,created,released"))
                .as_deref(),
            Some("released")
        );
        assert_eq!(
            ordered
                .matched_event_action("release", Some("published,created,prereleased"))
                .as_deref(),
            Some("prereleased")
        );
    }
}
