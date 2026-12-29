//! Build the `$GITHUB_EVENT_PATH` (`event.json`) payload for a CI pipeline run.
//!
//! All `github.event.*` expressions and `$GITHUB_EVENT_PATH` read from this
//! single JSON document, so conditions, step scripts (`CI_EVENT_*`), and
//! `event.json` always agree.
//!
//! Privacy invariant: for a pull request from a **private** (or deleted) fork,
//! `pull_request.head.repo` is `null` so the private fork's owner and name
//! never leak into the base repository's CI logs or artifacts.

use std::collections::HashMap;
use std::path::Path;

use rg_process::event_context::{
    primary_action, truncate_utf8, MAX_EVENT_SHORT_BYTES, MAX_EVENT_TEXT_BYTES,
};
use sea_orm::DatabaseConnection;

/// Parameters for building a pipeline's `$GITHUB_EVENT_PATH` payload.
pub struct EventPayloadParams<'a> {
    pub db: &'a DatabaseConnection,
    pub repo_path: &'a Path,
    pub repo_id: i64,
    pub repo_owner: &'a str,
    pub repo_name: &'a str,
    pub trigger_type: &'a str,
    pub event_action: Option<&'a str>,
    pub ref_name: &'a str,
    pub commit_sha: &'a str,
    pub previous_sha: Option<&'a str>,
    pub head_branch: Option<&'a str>,
    pub base_branch: Option<&'a str>,
    pub schedule_cron: Option<&'a str>,
    pub dispatch_inputs: Option<&'a HashMap<String, String>>,
}

/// Build the JSON event payload for one pipeline run.
///
/// Best-effort on supplementary DB/git lookups (a missing commit message or
/// deleted user degrades to `""` rather than failing the pipeline).
pub async fn build_event_payload(params: &EventPayloadParams<'_>) -> serde_json::Value {
    let full_name = truncate_utf8(
        &format!("{}/{}", params.repo_owner, params.repo_name),
        MAX_EVENT_SHORT_BYTES,
    );
    let mut root = serde_json::Map::new();
    root.insert(
        "repository".to_owned(),
        serde_json::json!({ "full_name": full_name }),
    );
    if let Some(action) = primary_action(params.event_action) {
        root.insert(
            "action".to_owned(),
            serde_json::Value::String(truncate_utf8(action, MAX_EVENT_SHORT_BYTES)),
        );
    }

    match params.trigger_type {
        "push" => {
            let before = params
                .previous_sha
                .unwrap_or(crate::repo::refs::NULL_SHA)
                .to_owned();
            let message = read_commit_message(params.repo_path, params.commit_sha).await;
            root.insert(
                "ref".to_owned(),
                serde_json::Value::String(truncate_utf8(params.ref_name, MAX_EVENT_SHORT_BYTES)),
            );
            root.insert("before".to_owned(), serde_json::Value::String(before));
            root.insert(
                "after".to_owned(),
                serde_json::Value::String(params.commit_sha.to_owned()),
            );
            root.insert(
                "head_commit".to_owned(),
                serde_json::json!({
                    "id": params.commit_sha,
                    "message": truncate_utf8(&message, MAX_EVENT_TEXT_BYTES),
                }),
            );
        }
        crate::pull_request::ci::PULL_REQUEST_EVENT => {
            if let Some(pr_value) = build_pull_request_object(params, &full_name).await {
                root.insert("pull_request".to_owned(), pr_value);
            }
        }
        super::RELEASE_EVENT => {
            let tag_name = params
                .ref_name
                .strip_prefix("refs/tags/")
                .unwrap_or(params.ref_name);
            let release_row =
                rg_db::ops::release_ops::find_by_repo_and_tag(params.db, params.repo_id, tag_name)
                    .await
                    .ok()
                    .flatten();
            let release_obj = match release_row {
                Some(rel) => serde_json::json!({
                    "tag_name": truncate_utf8(&rel.tag_name, MAX_EVENT_SHORT_BYTES),
                    "name": truncate_utf8(&rel.title, MAX_EVENT_SHORT_BYTES),
                    "body": truncate_utf8(rel.body.as_deref().unwrap_or(""), MAX_EVENT_TEXT_BYTES),
                    "draft": rel.is_draft,
                    "prerelease": rel.is_prerelease,
                }),
                None => serde_json::json!({
                    "tag_name": truncate_utf8(tag_name, MAX_EVENT_SHORT_BYTES),
                    "name": "",
                    "body": "",
                    "draft": false,
                    "prerelease": false,
                }),
            };
            if !root.contains_key("action") {
                root.insert(
                    "action".to_owned(),
                    serde_json::Value::String("published".to_owned()),
                );
            }
            root.insert("release".to_owned(), release_obj);
        }
        super::SCHEDULE_EVENT => {
            if let Some(cron) = params.schedule_cron {
                root.insert(
                    "schedule".to_owned(),
                    serde_json::Value::String(truncate_utf8(cron, MAX_EVENT_SHORT_BYTES)),
                );
            }
        }
        super::WORKFLOW_DISPATCH_EVENT => {
            root.insert(
                "ref".to_owned(),
                serde_json::Value::String(truncate_utf8(params.ref_name, MAX_EVENT_SHORT_BYTES)),
            );
            let inputs_obj: serde_json::Map<String, serde_json::Value> = params
                .dispatch_inputs
                .into_iter()
                .flatten()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        serde_json::Value::String(truncate_utf8(v, MAX_EVENT_SHORT_BYTES)),
                    )
                })
                .collect();
            root.insert("inputs".to_owned(), serde_json::Value::Object(inputs_obj));
        }
        _ => {
            root.insert(
                "ref".to_owned(),
                serde_json::Value::String(truncate_utf8(params.ref_name, MAX_EVENT_SHORT_BYTES)),
            );
        }
    }

    serde_json::Value::Object(root)
}

async fn build_pull_request_object(
    params: &EventPayloadParams<'_>,
    base_full_name: &str,
) -> Option<serde_json::Value> {
    let number = crate::pull_request::pull_request_number_of_ref(params.ref_name);
    let pr = match number {
        Some(n) => {
            rg_db::ops::pull_request_ops::find_by_repo_and_number(params.db, params.repo_id, n)
                .await
                .ok()
                .flatten()
        }
        None => None,
    };

    let Some(pr) = pr else {
        // Fallback when no PR row is found (e.g. unit tests calling trigger_pipeline directly).
        let head_ref = params.head_branch.unwrap_or("");
        let base_ref = params.base_branch.unwrap_or("");
        return Some(serde_json::json!({
            "number": number.unwrap_or(0),
            "title": "",
            "body": "",
            "draft": false,
            "state": "open",
            "head": {
                "ref": truncate_utf8(head_ref, MAX_EVENT_SHORT_BYTES),
                "sha": params.commit_sha,
                "repo": { "full_name": base_full_name },
            },
            "base": {
                "ref": truncate_utf8(base_ref, MAX_EVENT_SHORT_BYTES),
                "sha": "",
                "repo": { "full_name": base_full_name },
            },
            "user": { "login": "" },
        }));
    };

    // Private fork privacy: expose `head.repo.full_name` ONLY for a same-repo
    // PR or a public, non-deleted fork. For a private or deleted fork, leave
    // `head.repo` as `null` so no private fork identity leaks.
    let head_repo_json = match pr.head_repo_id {
        None => serde_json::json!({ "full_name": base_full_name }),
        Some(fork_id) if fork_id == params.repo_id => {
            serde_json::json!({ "full_name": base_full_name })
        }
        Some(fork_id) => {
            let fork = rg_db::ops::repo_ops::find_by_id(params.db, fork_id)
                .await
                .ok()
                .flatten();
            match fork {
                Some(fork) if !fork.is_private && fork.deleted_at.is_none() => {
                    match crate::repo::service::repository_identity(params.db, fork_id).await {
                        Ok((owner, name)) => serde_json::json!({
                            "full_name": truncate_utf8(
                                &format!("{owner}/{name}"),
                                MAX_EVENT_SHORT_BYTES,
                            )
                        }),
                        Err(_) => serde_json::Value::Null,
                    }
                }
                _ => serde_json::Value::Null,
            }
        }
    };

    let author_login = rg_db::ops::user_ops::find_by_id(params.db, pr.author_id)
        .await
        .ok()
        .flatten()
        .map(|user| truncate_utf8(&user.username, MAX_EVENT_SHORT_BYTES))
        .unwrap_or_default();

    let base_sha = read_branch_sha(params.repo_path, &pr.base_branch).await;
    // Always bind `pull_request.head.sha` to the pipeline's commit SHA so
    // retries of an older commit do not disagree with `github.sha`.
    let head_sha = if !params.commit_sha.is_empty() {
        params.commit_sha
    } else {
        pr.head_sha.as_deref().unwrap_or("")
    };

    Some(serde_json::json!({
        "number": pr.number,
        "title": truncate_utf8(&pr.title, MAX_EVENT_SHORT_BYTES),
        "body": truncate_utf8(pr.body.as_deref().unwrap_or(""), MAX_EVENT_TEXT_BYTES),
        "draft": pr.is_draft,
        "state": truncate_utf8(&pr.state, MAX_EVENT_SHORT_BYTES),
        "head": {
            "ref": truncate_utf8(&pr.head_branch, MAX_EVENT_SHORT_BYTES),
            "sha": head_sha,
            "repo": head_repo_json,
        },
        "base": {
            "ref": truncate_utf8(&pr.base_branch, MAX_EVENT_SHORT_BYTES),
            "sha": base_sha,
            "repo": { "full_name": base_full_name },
        },
        "user": { "login": author_login },
    }))
}

async fn read_commit_message(repo_path: &Path, commit_sha: &str) -> String {
    let sha = commit_sha.to_owned();
    crate::repo::refs::run_ref_read(
        repo_path,
        "read head commit message for CI event",
        move |path| {
            let Ok(repo) = rg_git::repository::open(path) else {
                return Ok(String::new());
            };
            let Ok(id) = gix::ObjectId::from_hex(sha.as_bytes()) else {
                return Ok(String::new());
            };
            let Ok(obj) = repo.find_object(id) else {
                return Ok(String::new());
            };
            let Ok(commit) = obj.peel_to_commit() else {
                return Ok(String::new());
            };
            let Ok(decoded) = commit.decode() else {
                return Ok(String::new());
            };
            Ok(String::from_utf8_lossy(decoded.message.as_ref())
                .trim_end_matches('\n')
                .to_owned())
        },
    )
    .await
    .unwrap_or_default()
}

async fn read_branch_sha(repo_path: &Path, branch: &str) -> String {
    let refname = format!("refs/heads/{branch}");
    crate::repo::refs::run_ref_read(
        repo_path,
        "read base branch sha for CI event",
        move |path| Ok(crate::repo::refs::ref_value(path, &refname)?.unwrap_or_default()),
    )
    .await
    .unwrap_or_default()
}
