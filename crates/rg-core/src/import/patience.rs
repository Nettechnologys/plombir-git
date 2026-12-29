//! Waiting for a source that refuses requests for a while (card_88c9369d31bd).
//!
//! A source limits how often it is asked, and a refusal for that reason names
//! the time from which it answers again. An import used to end there, and
//! somebody had to start it again. Now it waits, says so in its task, and goes
//! on with the request that was refused.
//!
//! The time is the word of a server that somebody other than the operator
//! chose. So one wait, all the waits of an import and the refusals of one
//! request each have a ceiling, and an import that would pass one ends as it
//! did before, with the time in its error. Its worker is dropped when the
//! import is cancelled or the server stops, and the wait with it.
//!
//! A waiting import has its repository to itself, which keeps everybody from
//! moving or deleting that. So it looks again and again whether it is still
//! wanted, and ends as soon as its importer is disabled or loses the repository.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rg_db::entities::import_task::Model as ImportTask;
use rg_db::ops::import_task_ops;
use sea_orm::DatabaseConnection;

use super::importer::Importer;

/// The longest wait: quotas are counted by the hour, and the clocks of two
/// servers differ.
const LONGEST: Duration = Duration::from_secs(65 * 60);

/// All the waits of one import together.
const ALTOGETHER: Duration = Duration::from_secs(12 * 60 * 60);

/// The wait after the first refusal of a request, however short the source says
/// it is. Each further refusal of the same request doubles it.
const SHORTEST: Duration = Duration::from_secs(2);

/// How many refusals of one request in a row are waited out.
const IN_A_ROW: u32 = 5;

/// The longest an import waits without a look at whether it is still wanted.
const LOOK_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(30)
};

/// How the `stage` of a waiting import goes on after what it was doing.
const WAITING: &str = "Waiting for the source's request limit until";

/// What an import still waits for its source. A clone is the same one's.
#[derive(Clone)]
pub(crate) struct Patience {
    db: DatabaseConnection,
    task_id: i64,
    importer: Importer,
    waited_ms: Arc<AtomicU64>,
}

impl Patience {
    pub(super) fn of_import(db: &DatabaseConnection, task_id: i64, importer: Importer) -> Self {
        Self {
            db: db.clone(),
            task_id,
            importer,
            waited_ms: Arc::default(),
        }
    }

    /// Whose import waits.
    pub(super) fn importer(&self) -> Importer {
        self.importer
    }

    /// Wait until `back`, the time the source named, after a request it had
    /// refused `refused` times before this one. `false`, and at once, when that
    /// is not to be waited for. An error, not much later than its cause, when the
    /// import is over or its importer may not go on.
    pub(crate) async fn wait_out(&self, back: Option<DateTime<Utc>>, refused: u32) -> Result<bool> {
        let now = Utc::now();
        let waited = Duration::from_millis(self.waited_ms.load(Ordering::Relaxed));
        let Some(pause) = back.and_then(|back| pause(back, now, refused, waited)) else {
            return Ok(false);
        };
        self.waited_ms
            .fetch_add(pause.as_millis() as u64, Ordering::Relaxed);

        let task = self
            .task()
            .await
            .context("failed to read the task of an import that is about to wait")?;
        // Shown to the minute, so rounded up to be true.
        let until = now + pause + Duration::from_secs(60);
        let waiting = format!("{WAITING} {} UTC", until.format("%Y-%m-%d %H:%M"));
        let waiting = match &task.stage {
            Some(stage) => format!("{stage} {waiting}"),
            None => waiting,
        };
        self.show(&task, Some(&waiting)).await?;
        tracing::info!(
            task_id = self.task_id,
            seconds = pause.as_secs(),
            "the source refuses requests for a while; the import waits for it"
        );
        let stopped = self.sleep(pause).await;
        let shown = self.show(&task, task.stage.as_deref()).await;
        match stopped {
            Some(refusal) => Err(refusal),
            None => shown.map(|()| true),
        }
    }

    /// Sleep for `pause`, or until the import has to stop, and then why.
    async fn sleep(&self, pause: Duration) -> Option<anyhow::Error> {
        let over = tokio::time::Instant::now() + pause;
        loop {
            let left = over.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            tokio::time::sleep(left.min(LOOK_EVERY)).await;
            match self.refusal().await {
                Ok(None) => {}
                Ok(refusal) => return refusal,
                // An import does not end because nobody answered this once.
                Err(error) => tracing::warn!(
                    task_id = self.task_id,
                    error = %format!("{error:#}"),
                    "could not tell whether an import that waits is still wanted; it is asked again"
                ),
            }
        }
    }

    /// Why the import has to stop, if it does.
    async fn refusal(&self) -> Result<Option<anyhow::Error>> {
        let task = import_task_ops::find_by_id(&self.db, self.task_id).await?;
        let running =
            task.filter(|task| import_task_ops::RUNNING_STATUSES.contains(&task.status.as_str()));
        let Some(task) = running else {
            return Ok(super::service::still_running(false).err());
        };
        self.importer.refusal(&self.db, task.repo_id).await
    }

    async fn task(&self) -> Result<ImportTask> {
        import_task_ops::find_by_id(&self.db, self.task_id)
            .await?
            .context("the task of an import was deleted while it was at work")
    }

    /// Put `stage` into the import's row, and leave the rest as `task` has it.
    async fn show(&self, task: &ImportTask, stage: Option<&str>) -> Result<()> {
        let written = import_task_ops::update_progress(
            &self.db,
            self.task_id,
            &task.status,
            task.progress,
            stage,
        )
        .await?;
        super::service::still_running(written)
    }
}

/// `stage` without the part that says that the import waits, for one that does
/// not any more.
pub(super) fn before_the_wait(stage: &str) -> Option<&str> {
    let doing = stage.split(WAITING).next().unwrap_or_default().trim_end();
    (!doing.is_empty()).then_some(doing)
}

/// How long to wait at `now` for a source that is `back` later, or `None` when
/// that is too long.
fn pause(
    back: DateTime<Utc>,
    now: DateTime<Utc>,
    refused: u32,
    waited: Duration,
) -> Option<Duration> {
    if refused >= IN_A_ROW {
        return None;
    }
    // The source counts in whole seconds.
    let named = (back - now).to_std().unwrap_or_default() + Duration::from_secs(1);
    let pause = named.max(SHORTEST * 2_u32.pow(refused));
    (pause <= LONGEST && waited + pause <= ALTOGETHER).then_some(pause)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, Set};

    /// A database with an import at work: the import and its importer.
    async fn at_work() -> (DatabaseConnection, ImportTask, rg_db::entities::user::Model) {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await.unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let importer = rg_db::ops::user_ops::create_user(
            &db,
            "importer",
            "importer@example.invalid",
            "",
            "Importer",
        )
        .await
        .unwrap();
        let now = Utc::now();
        let task = import_task_ops::create(
            &db,
            rg_db::entities::import_task::ActiveModel {
                user_id: Set(importer.id),
                platform: Set("github".to_string()),
                source_url: Set("https://source.example.invalid/team/widgets".to_string()),
                target_owner: Set("importer".to_string()),
                target_name: Set("widgets".to_string()),
                status: Set("importing".to_string()),
                progress: Set(35),
                stage: Set(Some("Importing issues...".to_string())),
                import_repo: Set(true),
                import_issues: Set(true),
                import_pull_requests: Set(true),
                import_wiki: Set(false),
                import_releases: Set(true),
                import_labels: Set(true),
                import_milestones: Set(true),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (db, task, importer)
    }

    /// Whoever looks at the import sees that it waits only while it does.
    #[tokio::test]
    async fn an_import_says_that_it_waits_only_while_it_does() {
        let (db, task, importer) = at_work().await;
        let now = Utc::now();
        let shown = || async {
            let task = import_task_ops::find_by_id(&db, task.id).await.unwrap();
            let task = task.expect("the import task");
            (task.status, task.progress, task.stage.unwrap_or_default())
        };
        let before = shown().await;

        let patience = Patience::of_import(&db, task.id, importer.id.into());
        let mut waiting = Box::pin(patience.wait_out(Some(now), 0));
        // Driven while the task is read: left alone, it may keep the connection.
        let said = async {
            loop {
                let shown = shown().await;
                if shown.2.contains("request limit until") {
                    break shown;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let (status, progress, stage) = tokio::select! {
            _ = &mut waiting => panic!("nobody was told that it waits"),
            shown = said => shown,
        };
        assert_eq!((&status, progress), (&before.0, before.1));
        assert!(stage.contains("request limit until"), "{stage:?}");

        assert!(waiting.await.unwrap(), "it was waited for");
        assert_eq!(shown().await, before);

        // Somebody else declared the import over: it does not go on.
        import_task_ops::mark_failed(&db, task.id, "over")
            .await
            .unwrap();
        patience
            .wait_out(Some(now), 0)
            .await
            .expect_err("an import that is over waits for nothing");
    }

    /// An import that waits has its repository to itself, so it does not wait on
    /// for somebody who may not import any more, or once it is over
    /// (card_88c9369d31bd).
    #[tokio::test]
    async fn an_import_stops_waiting_once_it_may_not_go_on() {
        for (change, why) in [
            (
                "UPDATE users SET is_active = 0 WHERE username = 'importer'",
                "no longer active",
            ),
            ("UPDATE repositories SET owner_id = 9001", "no longer write"),
            ("UPDATE import_tasks SET status = 'failed'", "declared over"),
            ("DELETE FROM import_tasks", "declared over"),
        ] {
            let (db, task, importer) = at_work().await;
            db.execute_unprepared(&format!(
                "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, \
                 created_at, updated_at) VALUES(9001, 'other', 'other@example.invalid', 'x', 0, 1, \
                 '2024-01-01 00:00:00', '2024-01-01 00:00:00'); \
                 INSERT INTO repositories(id, owner_id, name, is_private, default_branch, \
                 stars_count, forks_count, created_at, updated_at) VALUES(1, {}, 'widgets', 0, \
                 'main', 0, 0, '2024-01-01 00:00:00', '2024-01-01 00:00:00'); \
                 UPDATE import_tasks SET repo_id = 1",
                importer.id
            ))
            .await
            .unwrap();
            let patience = Patience::of_import(&db, task.id, importer.id.into());
            let hour = Some(Utc::now() + chrono::Duration::hours(1));
            let change = async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                db.execute_unprepared(change).await.unwrap();
            };
            let waiting = tokio::time::timeout(Duration::from_secs(20), patience.wait_out(hour, 0));
            let (waited, ()) = tokio::join!(waiting, change);
            let error = waited
                .unwrap_or_else(|_| panic!("{why}: the import waited on"))
                .expect_err(why);
            assert!(format!("{error:#}").contains(why), "{error:#}");
            let row = import_task_ops::find_by_id(&db, task.id).await.unwrap();
            if let Some(row) = row.filter(|row| row.status == "importing") {
                assert_eq!(row.stage, task.stage, "it does not wait any more");
            }
        }
    }

    #[test]
    fn what_the_source_says_is_waited_for_within_limits() {
        let now = Utc::now();
        let after = |seconds| now + chrono::Duration::seconds(seconds);
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
        let first = |seconds| pause(after(seconds), now, 0, Duration::ZERO);

        assert_eq!(first(60), Some(Duration::from_secs(61)));
        assert_eq!(first(3600), Some(Duration::from_secs(3601)));
        assert_eq!(first(2 * 3600), None, "too long for one wait");
        assert_eq!(
            pause(DateTime::<Utc>::MAX_UTC, now, 0, Duration::ZERO),
            None
        );

        // A time that has passed is not asked again without a pause, nor
        // for ever.
        for past in [after(0), after(-3600), DateTime::<Utc>::MIN_UTC] {
            let pauses: Vec<_> = (0..)
                .map_while(|refused| pause(past, now, refused, Duration::ZERO))
                .map(|pause| pause.as_secs())
                .collect();
            assert_eq!(pauses, [2, 4, 8, 16, 32]);
        }

        // The waits of an import add up.
        assert_eq!(
            pause(after(1799), now, 0, ALTOGETHER - minutes(30)),
            Some(minutes(30))
        );
        assert_eq!(pause(after(1800), now, 0, ALTOGETHER - minutes(30)), None);
    }
}
