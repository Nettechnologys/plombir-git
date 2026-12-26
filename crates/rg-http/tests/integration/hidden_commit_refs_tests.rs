//! card_51aa30330bda: a ref created through the API may not start at a commit
//! the repository shows no client.
//!
//! The object database holds more than the branches and tags: the head of a
//! fork's pull request, a merge group, what a force push left behind. Reading
//! one of them by its id is refused as an absent commit (card_7443e2b0ba2c). A
//! branch or a release's tag on it would hand it to everybody, so naming one
//! there is refused the same way, however it is spelled. So is an expression
//! that only starts from one: `<id>~1` answers for its parent, but a name that
//! resolves says that the commit is there.

use std::path::Path;

use crate::common::{create_initialised_repo, register_full, spawn_test_app_with_repo_root};

const ABSENT: &str = "1111111111111111111111111111111111111111";

fn git(repo: &Path, args: &[&str]) -> String {
    let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
    let output = gateway.run(args, Some(repo)).unwrap();
    output.ensure_success().unwrap();
    output.stdout_str().trim().to_string()
}

/// A commit on top of `main` that no ref reaches.
fn commit_out_of_sight(repo: &Path, message: &str) -> String {
    git(
        repo,
        &[
            "-c",
            "user.name=Hidden commit test",
            "-c",
            "user.email=hidden-commit@example.invalid",
            "commit-tree",
            "refs/heads/main^{tree}",
            "-p",
            "refs/heads/main",
            "-m",
            message,
        ],
    )
}

#[tokio::test]
async fn a_new_ref_does_not_start_at_a_commit_no_client_is_shown() {
    let (base, repo_root) = spawn_test_app_with_repo_root().await;
    let (token, _) = register_full(&base, "hiddenstart", "hiddenstart@example.test").await;
    create_initialised_repo(&base, &token, "shared").await;
    let repo = repo_root.join("hiddenstart/shared.git");
    let api = format!("{base}/api/v1/repos/hiddenstart/shared");

    let main = git(&repo, &["rev-parse", "refs/heads/main"]);
    let kept = commit_out_of_sight(&repo, "the head of a fork");
    git(&repo, &["update-ref", "refs/plombir/pr/1/head", &kept]);
    let left_behind = commit_out_of_sight(&repo, "left behind by a force push");
    let refs = || {
        git(
            &repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    };

    let client = reqwest::Client::new();
    let create = |door: &'static str, name: String, start: String| {
        let request = match door {
            "branches" => serde_json::json!({ "name": name, "from": start }),
            _ => serde_json::json!({
                "tag_name": name, "title": name, "target_commitish": start,
                "is_draft": door == "draft releases",
            }),
        };
        let path = if door == "branches" {
            "branches"
        } else {
            "releases"
        };
        let request = client
            .post(format!("{api}/{path}"))
            .bearer_auth(&token)
            .json(&request);
        async move {
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            (status, response.json::<serde_json::Value>().await.unwrap())
        }
    };

    for door in ["branches", "releases", "draft releases"] {
        let slug = door.replace(' ', "-");
        let shown = ["main", "refs/heads/main", "HEAD", &main, &main[..12]];
        for (n, start) in shown.into_iter().enumerate() {
            let (status, body) = create(door, format!("shown-{slug}-{n}"), start.into()).await;
            assert_eq!(status, 201, "baseline {door} at {start}: {body}");
        }
        let before = refs();
        let (status, absent) = create(door, format!("hidden-{slug}"), ABSENT.into()).await;
        assert_eq!(status, 400, "{door} at an absent commit: {absent}");
        let absent_message = absent["error"]["message"].as_str().unwrap();
        // The parent of each hidden commit is on `main`. An expression that
        // walks there would answer 201 for a commit that exists and 400 for one
        // that does not, and so tell them apart.
        let walks = ["~1", "^", "^{commit}~1", "^1~0"]
            .into_iter()
            .flat_map(|walk| {
                [
                    format!("{kept}{walk}"),
                    format!("{}{walk}", &kept[..12]),
                    format!("refs/plombir/pr/1/head{walk}"),
                    format!("plombir/pr/1/head{walk}"),
                    format!("{left_behind}{walk}"),
                ]
            })
            .chain([":/the head of a fork".into(), "main~0".into()]);
        let plain = [
            kept.as_str(),
            &kept[..12],
            "refs/plombir/pr/1/head",
            "plombir/pr/1/head",
            &left_behind,
        ];
        for start in plain.into_iter().map(String::from).chain(walks) {
            let start = start.as_str();
            let (status, body) = create(door, format!("hidden-{slug}"), start.into()).await;
            assert_eq!(status, 400, "{door} at the hidden commit {start}: {body}");
            assert_eq!(body["error"]["code"], absent["error"]["code"]);
            assert_eq!(
                body["error"]["message"].as_str().unwrap(),
                absent_message.replace(ABSENT, start),
                "{door}: the refusal of {start} says that the commit is there"
            );
        }
        assert_eq!(refs(), before, "{door}: a refused start changed the refs");
    }

    // A commit that was hidden may be named once a ref reaches it.
    git(&repo, &["update-ref", "refs/heads/shown-now", &left_behind]);
    let (status, body) = create("branches", "from-shown".into(), left_behind.clone()).await;
    assert_eq!(status, 201, "{body}");
}

/// Running CI by hand and asking for its form take a ref from a client too. A
/// ref in one of the server's own namespaces is answered as one that is not
/// there: running it would check out code nobody is shown, under the name and
/// in the concurrency group of the server's own runs.
#[tokio::test]
async fn a_manual_run_does_not_name_a_ref_of_the_server() {
    let (base, repo_root) = spawn_test_app_with_repo_root().await;
    let (token, _) = register_full(&base, "hiddenrun", "hiddenrun@example.test").await;
    create_initialised_repo(&base, &token, "shared").await;
    let repo = repo_root.join("hiddenrun/shared.git");
    let api = format!("{base}/api/v1/repos/hiddenrun/shared/pipelines");
    let kept = commit_out_of_sight(&repo, "the head of a fork");

    let client = reqwest::Client::new();
    for present in [
        "refs/plombir/pr/1/head",
        "refs/forks/scratch",
        "refs/merge-queue/7",
        "refs/imported-pulls/3/head",
        "refs/pull/1/head",
    ] {
        git(&repo, &["update-ref", present, &kept]);
        let absent = format!("{present}-absent");
        for door in ["the form", "the run"] {
            let ask = |name: String| {
                let request = if door == "the form" {
                    client
                        .get(format!("{api}/workflow-dispatch"))
                        .query(&[("ref", name)])
                } else {
                    client.post(&api).json(&serde_json::json!({ "ref": name }))
                }
                .bearer_auth(&token);
                async move {
                    let response = request.send().await.unwrap();
                    let status = response.status().as_u16();
                    (status, response.json::<serde_json::Value>().await.unwrap())
                }
            };
            let (status, missing) = ask(absent.clone()).await;
            assert_eq!(status, 400, "{door} at {absent}: {missing}");
            let (status, body) = ask(present.to_string()).await;
            assert_eq!(status, 400, "{door} at {present}: {body}");
            assert_eq!(body["error"]["code"], missing["error"]["code"]);
            assert_eq!(
                body["error"]["message"].as_str().unwrap(),
                missing["error"]["message"]
                    .as_str()
                    .unwrap()
                    .replace(&absent, present),
                "{door}: the refusal of {present} says that the ref is there"
            );
        }
    }
}
