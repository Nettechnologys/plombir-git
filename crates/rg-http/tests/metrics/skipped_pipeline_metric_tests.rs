//! card_76d60cbcebca: a pipeline that ran nothing is counted once, as `skipped`,
//! whether it ends as it is published or when a registered runner asks for work.

use std::sync::Arc;

use serde_json::json;

use crate::common::{
    build_test_app_state, create_initialised_repo, register_full, setup_test_db, wait_for_listener,
};

#[tokio::test]
async fn a_skipped_pipeline_is_counted_once() {
    let _serial = crate::METRIC_SERIAL.lock().await;
    rg_http::metrics::init_registry().expect("the metrics registry could not be built");
    rg_core::metrics_hook::set_ci_pipeline_finished_observer(
        rg_http::metrics::recorder::ci_pipeline_finished,
    );
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = build_test_app_state(db.clone(), repo_root);
    state.ci_engine = Arc::new(rg_ci::CiEngine::new());
    state.external_runners = true;
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&address).await;
    let base = format!("http://{address}");

    let (token, _) = register_full(&base, "skips", "skips@example.invalid").await;
    let repo_id = create_initialised_repo(&base, &token, "app").await;
    let http = reqwest::Client::new();
    let post = |path: &str, body: serde_json::Value| {
        let request = http
            .post(format!("{base}/api/v1/repos/skips/app{path}"))
            .bearer_auth(&token)
            .json(&body);
        async move {
            let answer = request.send().await.unwrap();
            let status = answer.status();
            let body = answer.text().await.unwrap();
            assert!(status.is_success(), "{status} {body}");
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        }
    };
    let counted = || async {
        let text = reqwest::get(format!("{base}/metrics")).await.unwrap();
        let text = text.text().await.unwrap();
        let of = |status: &str| {
            let series = format!("ci_pipelines_total{{status=\"{status}\"}} ");
            text.lines()
                .find_map(|line| line.strip_prefix(series.as_str()))
                .map_or(0, |count| count.trim().parse::<f64>().unwrap() as u64)
        };
        [of("skipped"), of("success")]
    };
    let [before, passed] = counted().await;
    let settle = || tokio::time::sleep(std::time::Duration::from_millis(500));

    let job = "    runs-on: ubuntu-latest\n    steps:\n      - run: echo ran\n";
    let once = format!(
        "on: workflow_dispatch\njobs:\n  test:\n    if: github.event_name == 'push'\n{job}"
    );
    let later = format!("{once}  after:\n    needs: test\n{job}");
    for (branch, workflow) in [("once", &once), ("later", &later)] {
        let file = json!({
            "content": workflow, "message": branch, "branch": branch, "from": "main",
        });
        post("/contents/.gitea/workflows/ci.yml", file).await;
    }

    post("/pipelines", json!({ "ref": "once" })).await;
    settle().await;
    assert_eq!(counted().await, [before + 1, passed]);

    post("/pipelines", json!({ "ref": "later" })).await;
    settle().await;
    assert_eq!(counted().await, [before + 1, passed], "it has not ended");
    let (runner, secret) =
        rg_db::ops::runner_ops::register_runner(&db, None, repo_id, "asks", "[]", None, None, None)
            .await
            .unwrap();
    for _ in 0..2 {
        let polled = http
            .get(format!(
                "{base}/api/v1/runners/{}/jobs/poll?timeout=1",
                runner.id
            ))
            .bearer_auth(&secret)
            .header("x-plombir-git-runner-protocol", "9")
            .header("x-plombir-git-runner-jobs", "none")
            .send()
            .await
            .unwrap();
        assert_eq!(polled.status(), 204);
    }
    settle().await;
    assert_eq!(counted().await, [before + 2, passed]);
}
