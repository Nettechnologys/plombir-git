//! How many pipelines one push starts, and what becomes of the rest.
//!
//! A push moves any number of refs. Each of them may start a pipeline of its own, and
//! one for every open pull request from it. All of these count together.

use anyhow::Result;
use sea_orm::DatabaseConnection;

use super::{
    publish_failure, write_failure, ConfigurationFailureParams, FailedPipelineText,
    HasPushPipeline, WrittenIf,
};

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
        let pipeline_id = write_failure(params, text(log), WrittenIf::Always).await?;
        self.failed.get_or_insert(pipeline_id);
        Ok(())
    }

    /// Whether [`publish_left_out`] has something to record.
    fn is_complete(&self) -> bool {
        self.left_out == 0 && self.unknown == 0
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
    if pipelines.is_complete() {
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
    publish_failure(params, text(pipelines.log()), WrittenIf::Always)
        .await
        .map(Some)
}

/// How long after it a push may still be at starting its pipelines.
const LONGEST_RUN: chrono::Duration = chrono::Duration::hours(1);

/// The times of a push and of a pipeline are from two servers perhaps, and some
/// databases round them to a second.
const CLOCKS: chrono::Duration = chrono::Duration::seconds(5);

/// Whether `ref_name` came to `commit_sha` by a push that left out pipelines, and has
/// none there. If it was to have one is for the caller to look up.
///
/// The record of a push does not name everything it left out, so this goes by when
/// both were made and by whom.
pub(crate) async fn may_be_left_out(
    db: &DatabaseConnection,
    repo_id: i64,
    ref_name: &str,
    commit_sha: &str,
) -> Result<bool> {
    use rg_db::ops::{branch_push_ops, pipeline_ops};

    if pipeline_ops::push_pipeline_exists(db, repo_id, ref_name, commit_sha).await? {
        return Ok(false);
    }
    let push = branch_push_ops::latest_of_branch_at(db, repo_id, ref_name, commit_sha).await?;
    let Some(push) = push else {
        return Ok(false);
    };
    let (since, until) = (push.created_at - CLOCKS, push.created_at + LONGEST_RUN);
    pipeline_ops::push_pipeline_was_made(db, repo_id, NO_COMMIT, push.pusher_id, since, until).await
}

/// Record that a branch [was left out](may_be_left_out) of its push, once a pull
/// request is open from it. It stands for the pipeline the push was to start, and a
/// retry starts that one.
///
/// `None` when the branch has got one since. Two pull requests may be opened from it at
/// once, or one while the push looks for those opened meanwhile. A second failed
/// pipeline could come after the retry of the first, and undo what that one found.
pub(crate) async fn fail_left_out(params: ConfigurationFailureParams<'_>) -> Result<Option<i64>> {
    let log = format!(
        "The push that brought this commit was to start more than {MAX_PIPELINES_PER_PUSH} \
         pipelines, and one push starts no more. This branch got none, and the commit is not \
         checked. Retry this pipeline to check it.\n"
    );
    match publish_failure(params, text(log), WrittenIf::NoPushPipeline).await {
        Err(error) if error.is::<HasPushPipeline>() => Ok(None),
        written => written.map(Some),
    }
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
