//! Streaming log storage and range reads over a large number of appends.

use rg_db::sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

/// Write the piece the live log of the job goes on with.
async fn stream_next(db: &rg_db::DatabaseConnection, id: i64, text: &str) -> anyhow::Result<()> {
    use rg_db::ops::pipeline_ops::{get_job, stream_job_log, LiveLogPiece};

    let job = get_job(db, id).await?.unwrap();
    let written = stream_job_log(db, id, job.attempt, job.live_log_next, text).await?;
    assert_eq!(written, LiveLogPiece::Written);
    Ok(())
}

async fn job() -> (rg_db::DatabaseConnection, tempfile::TempDir, i64) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("log.db").display());
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        1,
        "deadbeef",
        "refs/heads/main",
        "push",
        None,
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "build", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        &db,
        stage.id,
        "compile",
        "cargo build",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    (db, dir, job.id)
}

#[tokio::test]
async fn ten_thousand_chunks_do_not_rewrite_the_log_column() {
    let (db, _dir, id) = job().await;
    let chunk = "x".repeat(1024);
    for _ in 0..10_000 {
        rg_db::ops::pipeline_ops::append_job_log(&db, id, &chunk)
            .await
            .unwrap();
    }
    let row = rg_db::ops::pipeline_ops::get_job(&db, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.log, None, "streaming appends must not rewrite the base");
    assert_eq!(row.log_length, 10_000 * 1024 + 9_999);
    assert_eq!(
        rg_db::entities::job_log_chunk::Entity::find()
            .filter(rg_db::entities::job_log_chunk::Column::JobId.eq(id))
            .count(&db)
            .await
            .unwrap(),
        10_000
    );
    let tail = rg_db::ops::pipeline_ops::get_job_log_slice(&db, id, row.log_length - 1025, 1025)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tail.content.as_deref(), Some(format!("\n{chunk}").as_str()));

    // Full-log retries replace both the old base and all queued segments.
    rg_db::ops::pipeline_ops::update_job_log(&db, id, "done")
        .await
        .unwrap();
    let replaced = rg_db::ops::pipeline_ops::get_job_log_slice(&db, id, 0, 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replaced.content.as_deref(), Some("done"));
    assert_eq!(replaced.total_length, Some(4));
    assert_eq!(
        rg_db::entities::job_log_chunk::Entity::find()
            .filter(rg_db::entities::job_log_chunk::Column::JobId.eq(id))
            .count(&db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn chunk_ranges_count_unicode_characters_and_split_large_uploads() {
    let (db, _dir, id) = job().await;
    let long = "é".repeat(40_000);
    rg_db::ops::pipeline_ops::append_job_log(&db, id, &long)
        .await
        .unwrap();
    rg_db::ops::pipeline_ops::append_job_log(&db, id, "終")
        .await
        .unwrap();
    let slice = rg_db::ops::pipeline_ops::get_job_log_slice(&db, id, 39_997, 5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slice.content.as_deref(), Some("ééé\n終"));
    assert_eq!(slice.total_length, Some(40_002));
}

/// The whole log, read in small slices: a slice that depended on where the
/// parts of the log are stored would not add up.
async fn whole_log(db: &rg_db::DatabaseConnection, id: i64) -> String {
    log_in_slices(db, id, 37).await
}

async fn log_in_slices(db: &rg_db::DatabaseConnection, id: i64, characters: i64) -> String {
    let mut log = String::new();
    let mut offset = 0;
    loop {
        let slice = rg_db::ops::pipeline_ops::get_job_log_slice(db, id, offset, characters)
            .await
            .unwrap()
            .unwrap();
        let content = slice.content.unwrap_or_default();
        if content.is_empty() {
            assert_eq!(slice.total_length, Some(offset));
            return log;
        }
        offset += i64::try_from(content.chars().count()).unwrap();
        log.push_str(&content);
    }
}

/// card_787f94d4f679, W5B-R2: a job that is handed back runs again on the same
/// row. What the interrupted attempt had written, step by step and as a whole,
/// was wiped by the next one.
#[tokio::test]
async fn an_interrupted_attempt_keeps_its_log_when_the_job_runs_again() {
    use rg_db::ops::{pipeline_ops, pipeline_step_ops};

    let (db, _dir, id) = job().await;
    let job = pipeline_ops::get_job(&db, id).await.unwrap().unwrap();
    let pipeline_id = pipeline_ops::get_stage_by_id(&db, job.stage_id)
        .await
        .unwrap()
        .unwrap()
        .pipeline_id;
    pipeline_step_ops::create_job_steps(
        &db,
        id,
        r#"[{"name":"Build","run":"make"},{"name":"Tests","run":"make test"}]"#,
        &["Build".to_string(), "Tests".to_string()],
    )
    .await
    .unwrap();
    let written = |attempt: i64| {
        [
            format!("live output {attempt}"),
            format!("build log {attempt} été"),
            format!("test log {attempt}"),
        ]
    };

    let mut kept = String::new();
    for attempt in 1..=3 {
        assert!(pipeline_ops::start_job_if_active(&db, id, None)
            .await
            .unwrap());
        let [live, build, tests] = written(attempt);
        stream_next(&db, id, &format!("{live}\n")).await.unwrap();
        for (number, status, log) in [(1, "success", &build), (2, "failure", &tests)] {
            let recorded = pipeline_step_ops::report_job_step(
                &db,
                id,
                &pipeline_step_ops::StepReport {
                    number,
                    status,
                    conclusion: Some(status),
                    exit_code: Some(0),
                    log: Some(log),
                },
            )
            .await
            .unwrap();
            assert!(recorded);
        }
        let read_so_far = whole_log(&db, id).await;
        assert!(read_so_far.starts_with(&kept), "{read_so_far:?}");

        assert!(pipeline_ops::hand_back_active_job(&db, id)
            .await
            .unwrap()
            .is_queued());

        let log = whole_log(&db, id).await;
        assert!(
            log.starts_with(&read_so_far),
            "what a reader had read moved: {read_so_far:?} is not the start of {log:?}"
        );
        for earlier in 1..=attempt {
            for text in written(earlier) {
                assert_eq!(log.matches(&text).count(), 1, "{text:?} in {log:?}");
            }
            assert!(
                log.contains(&format!("ttempt {earlier} was interrupted")),
                "{log:?}"
            );
        }
        for step in pipeline_step_ops::list_step_summaries(&db, &[id])
            .await
            .unwrap()
        {
            assert_eq!((step.status.as_str(), step.has_log), ("pending", false));
        }
        kept = log;
    }

    // The attempt that ends replaces its own live log and nothing before it.
    assert!(pipeline_ops::start_job_if_active(&db, id, None)
        .await
        .unwrap());
    stream_next(&db, id, "live output 4\n").await.unwrap();
    assert!(whole_log(&db, id).await.ends_with("live output 4\n"));
    // As both runners do: the external one uploads its log whole, more than
    // once when an answer was lost; the embedded one settles the job with it.
    for _ in 0..2 {
        pipeline_ops::update_job_log(&db, id, "uploaded log 4")
            .await
            .unwrap();
        assert_eq!(whole_log(&db, id).await, format!("{kept}uploaded log 4"));
    }
    let settled = pipeline_ops::finish_embedded_job(
        &db,
        pipeline_id,
        job.stage_id,
        id,
        "success",
        Some(0),
        Some("final log 4"),
        None,
    )
    .await
    .unwrap();
    assert!(settled.job_settled);
    assert_eq!(whole_log(&db, id).await, format!("{kept}final log 4"));
}

/// card_55ccc94b2628: the live log shows what the steps print. A step it shows
/// whole is not written again when the attempt is interrupted; one it does not,
/// because the live view had ended, is.
#[tokio::test]
async fn a_step_the_live_log_shows_is_not_kept_twice() {
    use rg_db::ops::{pipeline_ops, pipeline_step_ops};

    let (db, _dir, id) = job().await;
    pipeline_step_ops::create_job_steps(
        &db,
        id,
        r#"[{"name":"Build","run":"make"},{"name":"Again","run":"make"},{"name":"Tests","run":"make test"}]"#,
        &["Build".to_string(), "Again".to_string(), "Tests".to_string()],
    )
    .await
    .unwrap();
    assert!(pipeline_ops::start_job_if_active(&db, id, None)
        .await
        .unwrap());
    // The streams of a step come as they were printed.
    stream_next(
        &db,
        id,
        "▶ step 1/3: Build\nwarning\nbuilt\n▶ step 2/3: Again\n",
    )
    .await
    .unwrap();
    for (number, log) in [(1, "built\nwarning\n"), (2, "built\n"), (3, "tested\n")] {
        let report = pipeline_step_ops::StepReport {
            number,
            status: "success",
            conclusion: Some("success"),
            exit_code: Some(0),
            log: Some(log),
        };
        assert!(pipeline_step_ops::report_job_step(&db, id, &report)
            .await
            .unwrap());
    }
    assert!(pipeline_ops::hand_back_active_job(&db, id)
        .await
        .unwrap()
        .is_queued());

    let log = whole_log(&db, id).await;
    assert_eq!(log.matches("warning").count(), 1, "{log:?}");
    assert!(!log.contains("step 1 (Build)"), "{log:?}");
    assert!(log.contains("step 2 (Again), success:\nbuilt\n"), "{log:?}");
    assert!(
        log.contains("step 3 (Tests), success:\ntested\n"),
        "{log:?}"
    );
}

/// A pipeline that could not go on is settled as a whole, with the reason in
/// the log of every job that was still waiting — beside what is there already.
#[tokio::test]
async fn a_pipeline_that_fails_later_keeps_the_log_of_an_interrupted_attempt() {
    use rg_db::ops::pipeline_ops;

    let (db, _dir, id) = job().await;
    let stage_id = pipeline_ops::get_job(&db, id)
        .await
        .unwrap()
        .unwrap()
        .stage_id;
    let pipeline_id = pipeline_ops::get_stage_by_id(&db, stage_id)
        .await
        .unwrap()
        .unwrap()
        .pipeline_id;
    assert!(pipeline_ops::start_job_if_active(&db, id, None)
        .await
        .unwrap());
    stream_next(&db, id, "first half of a deploy\n")
        .await
        .unwrap();
    assert!(pipeline_ops::hand_back_active_job(&db, id)
        .await
        .unwrap()
        .is_queued());
    assert!(
        pipeline_ops::fail_pipeline_chain(&db, pipeline_id, "no workspace")
            .await
            .unwrap()
    );

    let log = whole_log(&db, id).await;
    assert!(log.starts_with("first half of a deploy\n"), "{log:?}");
    assert!(log.ends_with("no workspace"), "{log:?}");
}

/// A server that crashes on every start must not fill the database with the
/// logs of a job it keeps starting over. The limit is one of bytes, and the
/// headings and the lines about the attempts are within it: they went on being
/// added to a full log, and three bytes of a character counted as one.
#[tokio::test]
async fn the_log_of_a_job_interrupted_over_and_over_stops_growing() {
    use rg_db::ops::{pipeline_ops, pipeline_step_ops};

    const LIMIT: usize = 8 * 1024 * 1024;
    const SLICE: i64 = 1024 * 1024;
    let (db, _dir, id) = job().await;
    pipeline_step_ops::create_job_steps(
        &db,
        id,
        r#"[{"name":"Build","run":"make"}]"#,
        &["Build".to_string()],
    )
    .await
    .unwrap();
    // 3 MiB in a third as many characters.
    let printed = "終".repeat(1024 * 1024);
    let mut kept = String::new();
    for attempt in 1..=7 {
        assert!(pipeline_ops::start_job_if_active(&db, id, None)
            .await
            .unwrap());
        stream_next(&db, id, &printed).await.unwrap();
        let recorded = pipeline_step_ops::report_job_step(
            &db,
            id,
            &pipeline_step_ops::StepReport {
                number: 1,
                status: "failure",
                conclusion: Some("failure"),
                exit_code: Some(1),
                log: Some("why the step failed"),
            },
        )
        .await
        .unwrap();
        assert!(recorded);
        assert!(pipeline_ops::hand_back_active_job(&db, id)
            .await
            .unwrap()
            .is_queued());

        let log = log_in_slices(&db, id, SLICE).await;
        assert!(
            log.len() <= LIMIT,
            "after attempt {attempt} the log takes {} bytes, more than {LIMIT}",
            log.len()
        );
        assert!(
            attempt > 3 || log.starts_with(&kept),
            "attempt {attempt} changed what was kept before it"
        );
        if attempt < 3 {
            assert!(log.contains(&format!("Attempt {attempt} was interrupted")));
            assert!(!log.contains("at its limit"));
        } else if attempt == 3 {
            // Filled up to the limit, and the last line says so.
            assert!(log.len() > LIMIT - 8, "{} bytes", log.len());
            let last = log.lines().last().unwrap();
            assert!(last.contains("at its limit"), "{last}");
            assert_eq!(log.matches("at its limit").count(), 1);
        } else {
            assert!(log == kept, "attempt {attempt} wrote into a full log");
        }
        kept = log;
    }

    // A full log takes nothing away from the attempt that runs now.
    assert!(pipeline_ops::start_job_if_active(&db, id, None)
        .await
        .unwrap());
    stream_next(&db, id, "live output 8\n").await.unwrap();
    pipeline_ops::update_job_log(&db, id, "uploaded log 8")
        .await
        .unwrap();
    assert!(log_in_slices(&db, id, SLICE).await == format!("{kept}uploaded log 8"));
}

/// The server stops between two portions of a long log. What is left is a log that
/// can be read, and the next pass deletes the rest.
#[tokio::test]
async fn a_deletion_cut_short_leaves_a_shorter_log_and_is_finished_later() {
    use rg_db::entities::job_log_chunk;
    use rg_db::ops::{ci_log_retention_ops as retention, pipeline_ops};
    use rg_db::sea_orm::{ActiveValue::Set, ConnectionTrait};

    let (db, _dir, id) = job().await;
    let pieces: i64 = 450;
    let rows = (0..pieces).map(|number| job_log_chunk::ActiveModel {
        job_id: Set(id),
        start_offset: Set(number),
        end_offset: Set(number + 1),
        content: Set("x".to_string()),
    });
    job_log_chunk::Entity::insert_many(rows)
        .exec_without_returning(&db)
        .await
        .unwrap();
    db.execute_unprepared(&format!(
        "UPDATE pipeline_jobs SET status = 'success', finished_at = '2020-01-01 00:00:00', \
         log_length = {pieces} WHERE id = {id}; \
         CREATE TRIGGER cut BEFORE UPDATE OF log_removed_at ON pipeline_jobs \
         WHEN new.log_removed_at IS NOT NULL BEGIN SELECT RAISE(ABORT, 'cut'); END"
    ))
    .await
    .unwrap();
    let now = chrono::Utc::now().naive_utc();
    let repo = pipeline_ops::get_job(&db, id).await.unwrap().unwrap();
    let repo = repo.repo_id.expect("a new job names its repository");

    assert!(retention::remove_log(&db, id, now, || false).await.is_err());

    let slice = pipeline_ops::get_job_log_slice(&db, id, 0, 1000)
        .await
        .unwrap()
        .unwrap();
    let content = slice.content.unwrap();
    assert!((1..450).contains(&content.len()), "{}", content.len());
    assert_eq!(slice.total_length, Some(content.len() as i64));
    assert_eq!(slice.log_removed_at, None);
    let due = retention::due_logs(&db, repo, now, None, 10).await.unwrap();
    assert_eq!(due.len(), 1, "it is still to be deleted");

    db.execute_unprepared("DROP TRIGGER cut").await.unwrap();
    assert!(retention::remove_log(&db, id, now, || false).await.unwrap());
    let left = job_log_chunk::Entity::find().count(&db).await.unwrap();
    assert_eq!(left, 0);
}
