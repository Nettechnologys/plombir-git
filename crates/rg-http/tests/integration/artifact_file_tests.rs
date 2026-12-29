use crate::common::answer::Answer;
use crate::common::fault::spawn_test_app_for_fault_sweep;
use crate::common::{
    register_full, spawn_test_app_with_db_and_repo_root, upload_artifact_metadata,
};
use sea_orm::{ActiveModelTrait, Set};
use sha2::{Digest, Sha256};

async fn create_private_repo(base: &str, token: &str, name: &str) -> i64 {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/api/v1/repos", base))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "name": name,
            "is_private": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "create private repo failed");
    resp.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap()
}

async fn create_assigned_job(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    runner_id: i64,
) -> (i64, i64) {
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        db,
        repo_id,
        "1234567890123456789012345678901234567890",
        "refs/heads/main",
        "manual",
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "test", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        db, stage.id, "unit", "echo ok", None, None, None, None, None, None, false, None, None,
        None,
    )
    .await
    .unwrap();
    rg_db::ops::pipeline_ops::assign_job(db, job.id, runner_id)
        .await
        .unwrap();
    assert!(
        rg_db::ops::pipeline_ops::start_job_if_active(db, job.id, None)
            .await
            .unwrap()
    );
    (pipeline.id, job.id)
}

// "Everything a caller learns from one refusal" used to be a third copy of the
// same normalizer here — the status beside the body, minus the `request_id` that
// is fresh on every response. `common::answer::Answer` is that one copy, and the
// reason it is one: this file's version normalized only `error.request_id` while
// the sweeps' versions had already learned to strip the envelope's top-level one
// too, so two answers that said the same thing could still differ by a uuid
// here.

async fn get_answer(client: &reqwest::Client, url: &str, token: Option<&str>) -> (u16, String) {
    let mut request = client.get(url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    Answer::of(request.send().await.unwrap()).await.shape()
}

async fn delete_answer(client: &reqwest::Client, url: &str, token: Option<&str>) -> (u16, String) {
    let mut request = client.delete(url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    Answer::of(request.send().await.unwrap()).await.shape()
}

#[tokio::test]
async fn artifact_metadata_upload_crosses_two_mib_and_download_respects_repo_read() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let client = reqwest::Client::new();
    let (owner_token, _owner_id) =
        register_full(&base, "artifact_owner", "artifact_owner@example.com").await;
    let repo_id = create_private_repo(&base, &owner_token, "private-artifacts").await;
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo_id,
        "artifact-runner",
        "",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (pipeline_id, job_id) = create_assigned_job(&db, repo_id, runner.id).await;

    let policy_url =
        format!("{base}/api/v1/repos/artifact_owner/private-artifacts/actions/retention");
    let default_policy = client
        .get(&policy_url)
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(default_policy.status(), 200);
    assert_eq!(
        default_policy.json::<serde_json::Value>().await.unwrap()["artifact_retention_days"],
        30
    );
    assert_eq!(
        client
            .put(&policy_url)
            .bearer_auth(&owner_token)
            .json(&serde_json::json!({"artifact_retention_days": 1, "cache_retention_days": 2}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let artifact_bytes = vec![b'a'; 2 * 1024 * 1024 + 1];
    let upload_resp = upload_artifact_metadata(
        &base,
        &client,
        &repo_root,
        runner.id,
        job_id,
        &runner_token,
        "report.txt",
        &artifact_bytes,
    )
    .await;
    let upload_status = upload_resp.status();
    let upload_body = upload_resp.text().await.unwrap();
    assert_eq!(upload_status, 201, "upload failed: {upload_body}");
    let uploaded: serde_json::Value = serde_json::from_str(&upload_body).unwrap();
    let artifact_id = uploaded["id"].as_i64().unwrap();
    let stored = rg_db::ops::artifact_ops::get_by_id(&db, artifact_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.expires_at.is_some());
    assert!(stored.file_path.starts_with("artifacts/jobs/"));
    assert!(!std::path::Path::new(&stored.file_path).is_absolute());
    // Upload records a SHA-256 digest of the artifact bytes.
    assert_eq!(stored.size, artifact_bytes.len() as i64);
    let expected_sha = hex::encode(Sha256::digest(&artifact_bytes));
    assert_eq!(stored.sha256.as_deref(), Some(expected_sha.as_str()));
    assert_eq!(expected_sha.len(), 64);

    // Masked, not `401`: the read gate has nothing to authenticate before it
    // resolves the row, so a `401` here would arrive strictly after the lookup
    // and tell an anonymous caller that this id is real (card_1419723e0606).
    let anon_download = client
        .get(format!(
            "{}/api/v1/artifacts/{}/download",
            base, artifact_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(anon_download.status(), 404);

    let owner_download = client
        .get(format!(
            "{}/api/v1/artifacts/{}/download",
            base, artifact_id
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(owner_download.status(), 200);
    // Download echoes the digest so clients can verify the payload end-to-end.
    assert_eq!(
        owner_download
            .headers()
            .get("x-checksum-sha256")
            .and_then(|v| v.to_str().ok()),
        Some(expected_sha.as_str()),
    );
    assert_eq!(
        owner_download.bytes().await.unwrap().as_ref(),
        artifact_bytes.as_slice()
    );

    let list_resp = client
        .get(format!(
            "{}/api/v1/repos/artifact_owner/private-artifacts/pipelines/{}/artifacts",
            base, pipeline_id
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), 200);
    let listed: serde_json::Value = list_resp.json().await.unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);

    let mut expired: rg_db::entities::artifact::ActiveModel = stored.into();
    expired.expires_at = Set(Some(
        (chrono::Utc::now() - chrono::Duration::minutes(1)).into(),
    ));
    expired.update(&db).await.unwrap();
    crate::common::make_job_logs_unreadable(&db).await;
    let cleanup = client
        .delete(format!("{policy_url}/expired"))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(cleanup.status(), 200);
    assert_eq!(
        cleanup.json::<serde_json::Value>().await.unwrap()["artifacts_deleted"],
        1
    );
    assert!(rg_db::ops::artifact_ops::get_by_id(&db, artifact_id)
        .await
        .unwrap()
        .is_none());
}

/// The artifact route has one wire format: bounded JSON metadata. A valid
/// runner cannot fall through to an undocumented raw-body upload, and an
/// unauthenticated request is rejected before its oversized body is examined.
#[tokio::test]
async fn artifact_upload_rejects_raw_bodies_and_authenticates_before_the_metadata_ceiling() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let client = reqwest::Client::new();
    let (owner_token, _) =
        register_full(&base, "artifact_contract", "artifact_contract@example.com").await;
    let repo_id = create_private_repo(&base, &owner_token, "artifact-contract").await;
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo_id,
        "artifact-contract-runner",
        "",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (_, job_id) = create_assigned_job(&db, repo_id, runner.id).await;
    let upload_url = format!(
        "{base}/api/v1/runners/{}/jobs/{job_id}/artifacts",
        runner.id
    );

    let raw = client
        .post(&upload_url)
        .bearer_auth(&runner_token)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body("artifact bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(
        raw.status(),
        415,
        "raw artifact uploads are no longer a contract"
    );

    let job_root = repo_root
        .join("_artifacts")
        .join("jobs")
        .join(job_id.to_string());
    std::fs::create_dir_all(&job_root).unwrap();
    let staged = job_root.join("bounded.txt");
    std::fs::write(&staged, "artifact bytes").unwrap();
    let oversized_metadata = serde_json::json!({
        "name": "bounded.txt",
        "file_path": staged,
        "padding": "x".repeat(64 * 1024),
    });

    let unauthenticated = client
        .post(&upload_url)
        .json(&oversized_metadata)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unauthenticated.status(),
        401,
        "runner authentication must run before the body ceiling"
    );

    let oversized = client
        .post(&upload_url)
        .bearer_auth(&runner_token)
        .json(&oversized_metadata)
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), 413, "metadata ceiling is not enforced");
}

/// The runner's JSON upload points at a file the server already staged under
/// `_artifacts/jobs/<job_id>`. A missing file is still bad runner metadata, but
/// once that path exists an I/O failure belongs to the server and its absolute
/// storage path must stay in the operator log.
#[tokio::test]
async fn artifact_metadata_upload_separates_missing_files_from_storage_failures() {
    let app = spawn_test_app_for_fault_sweep().await;
    let client = reqwest::Client::new();
    let (owner_token, _owner_id) = register_full(
        &app.base,
        "artifact_metadata_owner",
        "artifact_metadata_owner@example.com",
    )
    .await;
    let repo_id = create_private_repo(&app.base, &owner_token, "artifact-metadata-errors").await;
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &app.db,
        None,
        repo_id,
        "artifact-metadata-runner",
        "",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (_pipeline_id, job_id) = create_assigned_job(&app.db, repo_id, runner.id).await;
    let job_root = app
        .repo_root
        .join("_artifacts")
        .join("jobs")
        .join(job_id.to_string());
    std::fs::create_dir_all(&job_root).unwrap();
    let upload_url = format!(
        "{}/api/v1/runners/{}/jobs/{}/artifacts",
        app.base, runner.id, job_id
    );

    let missing = job_root.join("missing.bin");
    let missing_response = client
        .post(&upload_url)
        .bearer_auth(&runner_token)
        .json(&serde_json::json!({
            "name": "missing",
            "file_path": missing,
        }))
        .send()
        .await
        .unwrap();
    let missing_status = missing_response.status();
    let missing_body = missing_response.text().await.unwrap();
    assert_eq!(missing_status, 400, "{missing_body}");
    assert!(
        !missing_body.contains(&job_root.display().to_string()),
        "the client saw the artifact storage path: {missing_body}"
    );

    // `metadata()` succeeds for a directory, but the streaming hash cannot read
    // its bytes. This is deterministic under root too, unlike chmod-based tests.
    let unreadable = job_root.join("directory-not-file");
    std::fs::create_dir(&unreadable).unwrap();
    assert!(tokio::fs::read(&unreadable).await.is_err());
    let failed_response = client
        .post(&upload_url)
        .bearer_auth(&runner_token)
        .json(&serde_json::json!({
            "name": "unreadable",
            "file_path": unreadable,
        }))
        .send()
        .await
        .unwrap();
    let failed_status = failed_response.status();
    let failed_body = failed_response.text().await.unwrap();
    assert_eq!(failed_status, 500, "{failed_body}");
    assert!(
        !failed_body.contains(&job_root.display().to_string()),
        "the client saw the artifact storage path: {failed_body}"
    );
    assert!(
        failed_body.contains("Internal server error"),
        "the 5xx body was not sanitized: {failed_body}"
    );
}

/// The four artifact routes take their access level as a *type* now —
/// `ArtifactRead` / `ArtifactWrite` resolve the repository from the artifact
/// and gate it before the handler is entered (card_1ec383429aea). This drives
/// the live routes, because the gate being in the signature is exactly what no
/// call to a helper can prove any more.
///
/// The baseline is in the same test and comes first: the owner reads, lists and
/// finally deletes the very artifact the outsider is refused, so a wall of
/// denials cannot be a dead fixture reported as a passing security test.
#[tokio::test]
async fn a_private_artifact_is_refused_to_an_outsider_and_kept_for_its_owner() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let client = reqwest::Client::new();
    let (owner_token, _owner_id) = register_full(
        &base,
        "artifact_gate_owner",
        "artifact_gate_owner@example.com",
    )
    .await;
    let (outsider_token, _outsider_id) = register_full(
        &base,
        "artifact_gate_outsider",
        "artifact_gate_outsider@example.com",
    )
    .await;

    let repo_id = create_private_repo(&base, &owner_token, "gated-artifacts").await;
    // A second repository of the *same* owner: reading it is the owner's right,
    // so a pipeline of this one listed through the other one's URL is refused
    // by the anchoring, not by the gate.
    let other_repo_id = create_private_repo(&base, &owner_token, "gated-artifacts-two").await;
    let (runner, runner_token) = rg_db::ops::runner_ops::register_runner(
        &db,
        None,
        repo_id,
        "artifact-gate-runner",
        "",
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let (pipeline_id, job_id) = create_assigned_job(&db, repo_id, runner.id).await;
    let (other_pipeline_id, _other_job_id) =
        create_assigned_job(&db, other_repo_id, runner.id).await;

    let upload = upload_artifact_metadata(
        &base,
        &client,
        &repo_root,
        runner.id,
        job_id,
        &runner_token,
        "report.txt",
        b"artifact bytes",
    )
    .await;
    assert_eq!(upload.status(), 201);
    let artifact_id = upload.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();

    let metadata = format!("{base}/api/v1/artifacts/{artifact_id}");
    let download = format!("{base}/api/v1/artifacts/{artifact_id}/download");
    let listing = format!(
        "{base}/api/v1/repos/artifact_gate_owner/gated-artifacts/pipelines/{pipeline_id}/artifacts"
    );

    // ── Baseline: the artifact is really there and really readable ──────────
    assert_eq!(
        client
            .get(&metadata)
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .status(),
        200,
        "the owner cannot read his own artifact — every refusal below would be meaningless"
    );
    assert_eq!(
        client
            .get(&download)
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .get(&listing)
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // ── The outsider holds a perfectly valid session, and no rights here ────
    //
    // Measured against the answer a *never-existing* id draws, not against a
    // constant. `403` for a real id and `404` for an absent one is exactly the
    // pair that makes `{id}` an enumeration oracle over every artifact on the
    // instance, and pinning the two codes separately is how it survived a green
    // run: each assertion was true, and the leak was in the difference between
    // them. Bodies are compared too — `404 artifact expired` against
    // `404 artifact not found` would put the same oracle one level lower, in a
    // place a status-only test cannot see (sol_c6cb909ed994).
    let absent = format!("{base}/api/v1/artifacts/{}", artifact_id + 10_000);
    let absent_download = format!("{absent}/download");

    for (label, real, unreal) in [
        ("metadata", &metadata, &absent),
        ("download", &download, &absent_download),
    ] {
        assert_eq!(
            get_answer(&client, real, Some(&outsider_token)).await,
            get_answer(&client, unreal, Some(&outsider_token)).await,
            "GET {label} tells an outsider a real artifact id apart from an absent one"
        );
    }
    assert_eq!(
        delete_answer(&client, &metadata, Some(&outsider_token)).await,
        delete_answer(&client, &absent, Some(&outsider_token)).await,
        "DELETE tells an outsider a real artifact id apart from an absent one"
    );
    // Asymmetry is the oracle, so the equality above is the load-bearing half —
    // but it also holds trivially if both sides answer `403`, which would be the
    // bug with the fixture merely made consistent. The code is pinned as well.
    assert_eq!(
        get_answer(&client, &metadata, Some(&outsider_token))
            .await
            .0,
        404,
        "an outsider was told the artifact exists"
    );
    assert_eq!(
        delete_answer(&client, &metadata, Some(&outsider_token))
            .await
            .0,
        404
    );

    // A guessed repository name, like a guessed row id, reveals nothing.
    // The list route must also conceal the private repository.
    assert_eq!(
        client
            .get(&listing)
            .bearer_auth(&outsider_token)
            .send()
            .await
            .unwrap()
            .status(),
        404,
        "the listing route was served to an outsider"
    );

    // ── Anonymous: masked on the read routes, `401` before the row on delete ─
    for (real, unreal) in [(&metadata, &absent), (&download, &absent_download)] {
        assert_eq!(
            get_answer(&client, real, None).await,
            get_answer(&client, unreal, None).await,
            "an anonymous caller can tell a real artifact id from an absent one"
        );
    }
    assert_eq!(get_answer(&client, &metadata, None).await.0, 404);
    // `ArtifactWrite` authenticates *before* it resolves anything, so the `401`
    // here is the gate's and not the row's — which is why it is the one answer
    // that may stay unmasked, and why it has to be the same for both ids.
    assert_eq!(
        delete_answer(&client, &metadata, None).await,
        delete_answer(&client, &absent, None).await
    );
    assert_eq!(delete_answer(&client, &metadata, None).await.0, 401);

    // ── Retention answers "expired", and only to someone allowed to hear it ─
    //
    // The distinction is worth keeping — an owner whose artifact vanished needs
    // to know it aged out rather than never existed — and it is exactly the kind
    // of second answer that reinstates the oracle one level below the status
    // code. So `admit` runs *after* the gate: the outsider is told what an
    // absent id is told, the owner is told why.
    let second_upload = upload_artifact_metadata(
        &base,
        &client,
        &repo_root,
        runner.id,
        job_id,
        &runner_token,
        "aged.txt",
        b"stale bytes",
    )
    .await;
    assert_eq!(second_upload.status(), 201);
    let aged_id = second_upload.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let aged_row = rg_db::ops::artifact_ops::get_by_id(&db, aged_id)
        .await
        .unwrap()
        .unwrap();
    let mut aged: rg_db::entities::artifact::ActiveModel = aged_row.into();
    aged.expires_at = Set(Some(
        (chrono::Utc::now() - chrono::Duration::minutes(1)).into(),
    ));
    aged.update(&db).await.unwrap();
    let aged_url = format!("{base}/api/v1/artifacts/{aged_id}");

    assert_eq!(
        get_answer(&client, &aged_url, Some(&outsider_token)).await,
        get_answer(&client, &absent, Some(&outsider_token)).await,
        "an expired artifact tells an outsider that this id was once real"
    );
    let owner_on_expired = get_answer(&client, &aged_url, Some(&owner_token)).await;
    assert_eq!(owner_on_expired.0, 404);
    assert!(
        owner_on_expired.1.contains("artifact expired"),
        "the owner lost the reason their artifact is gone: {}",
        owner_on_expired.1
    );

    // ── The pipeline id is instance-wide; the URL's repository is not ───────
    assert_eq!(
        client
            .get(format!(
                "{base}/api/v1/repos/artifact_gate_owner/gated-artifacts/pipelines/{other_pipeline_id}/artifacts"
            ))
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .status(),
        404,
        "a pipeline of another repository was listed through this repository's URL"
    );

    // ── Baseline for the write gate: the owner still owns the delete ────────
    assert_eq!(
        client
            .delete(&metadata)
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert!(rg_db::ops::artifact_ops::get_by_id(&db, artifact_id)
        .await
        .unwrap()
        .is_none());
}

/// The name of an artifact is the job's to choose, so two pipelines of one
/// repository may choose the same one. Each keeps its own bytes.
#[tokio::test]
async fn artifacts_of_one_name_do_not_replace_each_other() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let client = reqwest::Client::new();
    let (token, _) = register_full(&base, "artifact_twins", "artifact_twins@example.com").await;
    let repo_id = create_private_repo(&base, &token, "twins").await;
    let (runner, runner_token) =
        rg_db::ops::runner_ops::register_runner(&db, None, repo_id, "twins", "", None, None, None)
            .await
            .unwrap();
    let mut published = Vec::new();
    for bytes in [b"from the first".as_slice(), b"from the second"] {
        let (_, job_id) = create_assigned_job(&db, repo_id, runner.id).await;
        let uploaded = upload_artifact_metadata(
            &base,
            &client,
            &repo_root,
            runner.id,
            job_id,
            &runner_token,
            "report.txt",
            bytes,
        )
        .await;
        assert_eq!(uploaded.status(), 201);
        let id = uploaded.json::<serde_json::Value>().await.unwrap()["id"].clone();
        published.push((id, bytes));
    }
    for (id, bytes) in published {
        let download = client
            .get(format!("{base}/api/v1/artifacts/{id}/download"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(download.status(), 200);
        assert_eq!(download.bytes().await.unwrap().as_ref(), bytes);
    }
}

/// A log may be megabytes, and a pipeline has many. One that cannot be read as text
/// shows whether it was read.
#[tokio::test]
async fn the_artifacts_of_a_pipeline_are_listed_without_reading_its_logs() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let client = reqwest::Client::new();
    let (token, _) = register_full(&base, "lister", "lister@example.com").await;
    let repo = create_private_repo(&base, &token, "logs").await;
    let artifact =
        crate::common::seed_artifact(&base, &client, &db, &repo_root, repo, "lister-runner").await;
    crate::common::make_job_logs_unreadable(&db).await;

    let (pipelines, _) =
        rg_db::ops::pipeline_ops::list_pipelines_by_repo_paginated(&db, repo, 0, 1)
            .await
            .unwrap();
    let url = format!(
        "{base}/api/v1/repos/lister/logs/pipelines/{}/artifacts",
        pipelines[0].id
    );
    let (status, body) = get_answer(&client, &url, Some(&token)).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&format!("\"id\":{artifact}")), "{body}");

    let one = format!("{base}/api/v1/artifacts/{artifact}");
    for url in [one.clone(), format!("{one}/download")] {
        let (status, body) = get_answer(&client, &url, Some(&token)).await;
        assert_eq!(status, 200, "{url}: {body}");
    }
}
