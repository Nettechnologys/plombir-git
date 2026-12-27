//! How many pipelines one push starts, and what becomes of the rest.
//!
//! A push moves any number of refs. Each of them may start a pipeline of its own, and
//! one for every open pull request from it. All of these count together.

use anyhow::Result;
use sea_orm::DatabaseConnection;

use super::{publish_failure, write_failure, ConfigurationFailureParams, FailedPipelineText};

/// The `commit_sha` of a pipeline that stands for no commit. Nothing that asks how the
/// CI of a commit went can find it.
pub const NO_COMMIT: &str = "0000000000000000000000000000000000000000";

/// The most pipelines that one push starts by itself.
pub const MAX_PIPELINES_PER_PUSH: usize = 100;

/// Past the limit, how often it is still looked up whether a ref without an open pull
/// request was to start a pipeline at all. That reads the configuration at its commit.
const MAX_LOOKUPS: usize = 200;

/// How many of those left out are named.
const NAMED: usize = 20;

const TITLE: &str = "Too many pipelines in one push";

/// The pipelines of one push: how many it has started, and who got none.
#[derive(Debug, Default)]
pub struct PushPipelines {
    started: usize,
    looked_up: usize,
    /// Those that were to start one, and the first of them.
    left_out: usize,
    names: Vec<String>,
    /// Those of which that is not known.
    unknown: usize,
    /// The first of the failed pipelines at a commit of the push.
    failed: Option<i64>,
}

impl PushPipelines {
    pub fn is_full(&self) -> bool {
        self.started >= MAX_PIPELINES_PER_PUSH
    }

    pub fn count_started(&mut self) {
        self.started += 1;
    }

    /// Whether it may be looked up once more what was to start.
    pub fn may_look_up(&mut self) -> bool {
        let may = self.looked_up < MAX_LOOKUPS;
        self.looked_up += usize::from(may);
        may
    }

    /// `ref_name` was to start a pipeline and does not.
    pub fn leave_out(&mut self, ref_name: &str) {
        self.left_out += 1;
        if self.names.len() < NAMED {
            self.names.push(ref_name.to_string());
        }
    }

    /// One more starts no pipeline, and it is not known if it was to.
    pub fn leave_out_unknown(&mut self) {
        self.unknown += 1;
    }

    /// The branch of an open pull request, or that itself, was to start a pipeline and
    /// does not. It gets a failed one of the same event, which can be retried. Without
    /// it the pull request would be judged by the pipeline of another ref at its commit.
    ///
    /// Nobody is told of each: see [`publish_left_out`].
    pub(crate) async fn fail(&mut self, params: ConfigurationFailureParams<'_>) -> Result<()> {
        self.leave_out(params.ref_name);
        let log = format!(
            "The push that brought this commit had started {MAX_PIPELINES_PER_PUSH} pipelines \
             already, and one push starts no more. The commit is not checked. Retry this \
             pipeline to check it.\n"
        );
        let pipeline_id = write_failure(params, text(log), false).await?;
        self.failed.get_or_insert(pipeline_id);
        Ok(())
    }

    fn log(&self) -> String {
        let mut log = format!(
            "One push starts at most {MAX_PIPELINES_PER_PUSH} pipelines. The default branch \
             comes first, then the branches that require status checks and the pull requests \
             into them, then the other protected branches, then the rest in the order they \
             were pushed.\n\n"
        );
        if self.left_out > 0 {
            log.push_str(&format!(
                "{} more were to start and did not:\n",
                self.left_out
            ));
            for name in &self.names {
                log.push_str(&format!("  {name}\n"));
            }
            if self.left_out > self.names.len() {
                let more = self.left_out - self.names.len();
                log.push_str(&format!("  and {more} more\n"));
            }
        }
        if self.unknown > 0 {
            log.push_str(&format!(
                "{} more branches and tags without an open pull request got none, and it was \
                 not looked up whether they were to.\n",
                self.unknown
            ));
        }
        log.push_str(
            "\nTheir commits are not checked. A pull request has a failed pipeline of its own \
             that can be retried. A later push to a branch starts its pipeline, and where the \
             configuration allows a manual run, the pipelines page does.\n",
        );
        log
    }
}

/// Record whom a push started no pipeline for, as one failed pipeline that belongs to
/// [no commit](NO_COMMIT). `None` when it left nothing out.
///
/// The authors of the first pull request left out are told of its failed pipeline, as
/// they are of any other. For one push that is enough.
pub async fn publish_left_out(
    db: &DatabaseConnection,
    write_pool: Option<&DatabaseConnection>,
    notifier: Option<&std::sync::Arc<dyn crate::push_hooks::PushNotifier>>,
    repo_id: i64,
    triggered_by: Option<i64>,
    pipelines: &PushPipelines,
) -> Result<Option<i64>> {
    if pipelines.left_out == 0 && pipelines.unknown == 0 {
        return Ok(None);
    }
    if let Some(pipeline_id) = pipelines.failed {
        let db = crate::db::Db::new(db.clone(), write_pool.unwrap_or(db).clone())
            .with_notifier(notifier.cloned());
        crate::notification::thread::notify_ci_failed(&db, pipeline_id);
    }
    let params = ConfigurationFailureParams {
        db,
        write_pool,
        notifier: None,
        repo_id,
        commit_sha: NO_COMMIT,
        ref_name: pipelines.names.first().map_or("", String::as_str),
        trigger_type: "push",
        triggered_by,
        base_branch: None,
        head_branch: None,
        previous_sha: None,
        schedule: None,
    };
    publish_failure(params, text(pipelines.log()), false)
        .await
        .map(Some)
}

fn text(log: String) -> FailedPipelineText {
    FailedPipelineText {
        // What the pipelines page lists where others have the subject of their commit.
        run_name: Some(TITLE),
        stage: "limit",
        job: TITLE,
        log,
    }
}
