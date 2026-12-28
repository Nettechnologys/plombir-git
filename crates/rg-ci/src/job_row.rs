//! The one place a job of a pipeline is written to the database from.
//!
//! A workflow is small and its rows are not: a matrix writes everything a job
//! says once for each of its variants. So every text of a row is a [`Paid`] one,
//! which only the budget of the run hands out, and a column added here without
//! being counted does not compile (W14G-R3).

use anyhow::Result;
use rg_db::entities::ci_environment;
use rg_db::ops::{
    ci_environment_ops, pipeline_condition_ops, pipeline_matrix_ops, pipeline_ops,
    pipeline_step_ops,
};
use sea_orm::DatabaseTransaction;

use crate::budget::Paid;

/// One job as its row, and the rows that hang on it, say it.
pub(crate) struct JobRow {
    pub(crate) stage_id: i64,
    pub(crate) name: Paid,
    pub(crate) script: Paid,
    pub(crate) image: Option<Paid>,
    pub(crate) tags: Option<Paid>,
    pub(crate) variables: Option<Paid>,
    pub(crate) cache_key: Option<Paid>,
    pub(crate) cache_paths: Option<Paid>,
    pub(crate) artifacts: Option<Paid>,
    pub(crate) allow_failure: bool,
    pub(crate) timeout_seconds: Option<i64>,
    pub(crate) when: Option<Paid>,
    /// The `if:` the job page shows; what decides is in [`Self::start`].
    pub(crate) condition: Option<Paid>,
    pub(crate) display_name: Option<Paid>,
    /// The matrix job this is a variant of, and how its variants run.
    pub(crate) matrix: Option<(Paid, crate::matrix::MatrixStrategy)>,
    pub(crate) context: Option<Paid>,
    /// The steps as the runner takes them, and the name of each.
    pub(crate) steps: Option<(Paid, Vec<Paid>)>,
    pub(crate) start: Start,
    /// The placeholder this is made of, in whose place it stands among the jobs.
    pub(crate) in_place_of: Option<i64>,
}

/// What becomes of a job once its stage is reached.
pub(crate) enum Start {
    /// It is handed out, with the approval its environment asks for.
    Ready(Option<(Paid, ci_environment::Model)>),
    /// It is decided then, by this.
    Held(Paid),
    /// It never runs, for the reason its log gives.
    Skipped(Option<Paid>),
    /// It is no job yet: a matrix takes its place, made of this.
    Matrix(Paid),
}

impl JobRow {
    /// Write the job in the transaction of its graph: it is never published
    /// without its steps, its context or what holds it back.
    pub(crate) async fn write(self, tx: &DatabaseTransaction) -> Result<()> {
        let job = pipeline_ops::create_job(
            tx,
            self.stage_id,
            &self.name,
            &self.script,
            self.image.as_deref(),
            self.tags.as_deref(),
            self.variables.as_deref(),
            self.cache_key.as_deref(),
            self.cache_paths.as_deref(),
            self.artifacts.as_deref(),
            self.allow_failure,
            self.timeout_seconds,
            self.when.as_deref(),
            self.condition.as_deref(),
        )
        .await?;
        if let Some(name) = &self.display_name {
            pipeline_ops::set_job_display_name(tx, job.id, name).await?;
        }
        if let Some((group, strategy)) = &self.matrix {
            pipeline_matrix_ops::set_matrix_membership(
                tx,
                job.id,
                group,
                strategy.fail_fast,
                strategy.max_parallel,
            )
            .await?;
        }
        if let Some(placeholder) = self.in_place_of {
            pipeline_matrix_ops::put_in_place_of(tx, job.id, placeholder).await?;
        }
        if let Some(context) = &self.context {
            pipeline_step_ops::set_job_context(tx, job.id, context).await?;
        }
        if let Some((steps, names)) = self.steps {
            let names = names.into_iter().map(String::from).collect::<Vec<_>>();
            pipeline_step_ops::create_job_steps(tx, job.id, &steps, &names).await?;
        }
        match &self.start {
            Start::Ready(None) => {}
            Start::Ready(Some((name, environment))) => {
                ci_environment_ops::attach_job(tx, job.id, Some(environment), name).await?;
            }
            Start::Held(condition) => {
                pipeline_condition_ops::set_deferred_condition(tx, job.id, condition).await?;
            }
            Start::Skipped(log) => {
                pipeline_ops::update_job_result(
                    tx,
                    job.id,
                    "skipped",
                    None,
                    log.as_deref(),
                    None,
                    Some(chrono::Utc::now().naive_utc()),
                )
                .await?;
            }
            Start::Matrix(matrix) => {
                pipeline_matrix_ops::set_deferred_matrix(tx, job.id, matrix).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[allow(dead_code)]
    mod rust_source {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/support/rust_source.rs"
        ));
    }

    /// How often `source` calls `writer`.
    fn written_in(source: &str, writer: &str) -> usize {
        let code = rust_source::production_rust_code_only(source);
        code.matches(writer).count()
    }

    /// Every other way to a job's row would be one nobody counts.
    #[test]
    fn a_job_is_written_here_and_nowhere_else() {
        for writer in [
            "create_job(",
            "set_job_display_name(",
            "set_matrix_membership(",
            "create_job_steps(",
            "set_deferred_condition(",
            "set_deferred_matrix(",
            "put_in_place_of(",
        ] {
            assert_eq!(
                written_in(include_str!("job_row.rs"), writer),
                1,
                "{writer}"
            );
            assert_eq!(
                written_in(include_str!("lib.rs"), writer),
                0,
                "{writer} in lib.rs"
            );
            assert_eq!(
                written_in(include_str!("runner.rs"), writer),
                0,
                "{writer} in runner.rs"
            );
        }
    }
}
