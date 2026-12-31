//! card_ae9e3de4fe5b: a published release has its tag, whoever else publishes
//! the same one and wherever the server stops.

use std::path::PathBuf;
use std::time::Duration;

use rg_core::error::Conflict;
use rg_core::release::service::publish_release;
use rg_core::repo::refs;
use rg_db::entities::release;
use sea_orm::{ActiveModelTrait as _, DatabaseConnection, EntityTrait as _, Set, TransactionTrait};

const OWNER: &str = "releaser";
const REPO: &str = "tool";
const TAG: &str = "v1";

struct Fixture {
    db: DatabaseConnection,
    repo_path: PathBuf,
    owner_id: i64,
    repo_id: i64,
    /// The one commit of the repository.
    commit: String,
    _directory: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let db = crate::common::migrated_sqlite(&directory.path().join("releases.db"), 4).await;
        let root = directory.path().join("repos");
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            OWNER,
            "releaser@example.invalid",
            "",
            "Releaser",
        )
        .await
        .expect("create the owner");
        let repo =
            rg_core::repo::service::create_repo(&db, owner.id, REPO, None, false, &root, None)
                .await
                .expect("create the repository");
        let commit = rg_core::repo::service::create_or_update_file(
            &db,
            repo.id,
            owner.id,
            OWNER,
            REPO,
            "README.md",
            "to be released",
            "add README.md",
            "main",
            None,
            None,
            OWNER,
            "releaser@example.invalid",
            &root,
        )
        .await
        .expect("commit a file")
        .commit_sha;
        Self {
            repo_path: root.join(format!("{OWNER}/{REPO}.git")),
            db,
            owner_id: owner.id,
            repo_id: repo.id,
            commit,
            _directory: directory,
        }
    }

    fn row(&self, title: &str, is_draft: bool) -> release::ActiveModel {
        let now = chrono::Utc::now();
        release::ActiveModel {
            repo_id: Set(self.repo_id),
            author_id: Set(Some(self.owner_id)),
            tag_name: Set(TAG.to_string()),
            title: Set(title.to_string()),
            body: Set(None),
            target_commitish: Set("main".to_string()),
            is_draft: Set(is_draft),
            is_prerelease: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
    }

    async fn publish(&self, title: &str) -> anyhow::Result<()> {
        publish_release(
            &self.db,
            &self.repo_path,
            self.repo_id,
            self.owner_id,
            TAG,
            title,
            None,
            "main",
            false,
            false,
            |_| {},
        )
        .await
        .map(|_| ())
    }

    fn tag(&self) -> Option<String> {
        refs::ref_value(&self.repo_path, &format!("refs/tags/{TAG}")).expect("read the tag")
    }

    async fn releases(&self) -> Vec<release::Model> {
        release::Entity::find()
            .all(&self.db)
            .await
            .expect("read the releases")
    }
}

/// Two people publish the tag at once. The one whose row comes second had
/// created the tag before that, and took it away when the row was refused, from
/// under the release that had won.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publication_that_lost_leaves_the_tag_to_the_one_that_won() {
    let fixture = Fixture::new().await;
    // Holds the database's one writer, so the loser stands before its own row
    // until this one is committed.
    let winning = fixture.db.begin().await.expect("begin");
    fixture
        .row("Winner", false)
        .insert(&winning)
        .await
        .expect("the winner's row");

    let (lost, ()) = tokio::join!(fixture.publish("Loser"), async {
        for _ in 0..40 {
            if fixture.tag().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if fixture.tag().is_none() {
            // By git itself: the server's own way waits for the writer held here.
            let tagged = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .expect("git gateway")
                .run(
                    &["update-ref", &format!("refs/tags/{TAG}"), &fixture.commit],
                    Some(&fixture.repo_path),
                )
                .expect("run git");
            assert!(tagged.success(), "{}", tagged.stderr_str());
        }
        winning.commit().await.expect("commit the winner");
    });

    let error = lost.expect_err("the tag is released already");
    assert!(error.is::<Conflict>(), "{error:#}");
    let releases = fixture.releases().await;
    assert_eq!(releases.len(), 1, "{releases:?}");
    assert_eq!(releases[0].title, "Winner");
    assert_eq!(
        fixture.tag().as_ref(),
        Some(&fixture.commit),
        "the loser took the tag of the published release away"
    );
}

/// What a server that stopped halfway leaves is a draft. The request that is
/// sent again asks for the very release that draft is, and gets it.
#[tokio::test]
async fn a_publication_that_was_cut_short_is_finished_by_its_repetition() {
    let fixture = Fixture::new().await;
    let begun = fixture
        .row("First", true)
        .insert(&fixture.db)
        .await
        .expect("the row of the interrupted publication");

    fixture
        .publish("First")
        .await
        .expect("a repeated publication was refused because of its own remains");

    let releases = fixture.releases().await;
    assert_eq!(releases.len(), 1, "{releases:?}");
    assert_eq!(releases[0].id, begun.id);
    assert!(!releases[0].is_draft, "the release is still a draft");
    assert_eq!(fixture.tag().as_ref(), Some(&fixture.commit));

    let error = fixture
        .publish("First")
        .await
        .expect_err("it is published now");
    assert!(error.is::<Conflict>(), "{error:#}");
}

/// A draft that says something else is somebody's work, not remains.
#[tokio::test]
async fn a_publication_does_not_publish_a_draft_that_differs() {
    let fixture = Fixture::new().await;
    fixture
        .row("Still being written", true)
        .insert(&fixture.db)
        .await
        .expect("a draft");

    let error = fixture
        .publish("First")
        .await
        .expect_err("there is a draft");

    assert!(error.is::<Conflict>(), "{error:#}");
    let releases = fixture.releases().await;
    assert_eq!(releases.len(), 1, "{releases:?}");
    assert!(releases[0].is_draft);
    assert_eq!(fixture.tag(), None);
}

/// A tag git does not take leaves no release either: `v1` cannot be created
/// beside `v1/a`.
#[tokio::test]
async fn a_release_whose_tag_is_refused_is_not_left_behind() {
    let fixture = Fixture::new().await;
    refs::create_tag(
        &fixture.db,
        &fixture.repo_path,
        fixture.repo_id,
        Some(fixture.owner_id),
        "v1/a",
        "main",
    )
    .await
    .expect("the tag in the way");

    fixture
        .publish("First")
        .await
        .expect_err("the tag cannot be created");

    let releases = fixture.releases().await;
    assert!(releases.is_empty(), "{releases:?}");
}
