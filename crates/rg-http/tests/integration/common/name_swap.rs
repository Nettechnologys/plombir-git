//! Requests to a repository whose name passes to another one all the time.
//!
//! Access is decided about a row, and whoever looks the name up again after that
//! can get another row. Between two lookups nothing can be stopped, so `app` and
//! `other` change names over and over, and every request is repeated until some
//! of them must have met a change.

use rg_db::entities::repository;
use sea_orm::{ActiveModelTrait as _, Set, TransactionTrait as _};

/// What the answers from the repository of the request have in them.
pub const OURS: &str = "for-this-token";
/// What the answers from the one that takes its name have in them.
pub const THEIRS: &str = "not-for-this-token";

/// How often each request is made, at least.
const TIMES: usize = 40;

/// How long a request is repeated until the name has moved. A machine at work can have
/// made it [`TIMES`] times before the names change once.
pub const PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);

/// The repositories `a` and `b` change names, over and over.
pub async fn swap_names(db: rg_db::DatabaseConnection, mut a: i64, mut b: i64) {
    let rename = |id: i64, name: &str| repository::ActiveModel {
        id: Set(id),
        name: Set(name.to_string()),
        ..Default::default()
    };
    loop {
        let swap = db.begin().await.unwrap();
        for (id, name) in [(a, "between"), (b, "app"), (a, "other")] {
            rename(id, name).update(&swap).await.unwrap();
        }
        swap.commit().await.unwrap();
        std::mem::swap(&mut a, &mut b);
        tokio::task::yield_now().await;
    }
}

/// Make each request of `own` and `foreign` while the repositories `app` and
/// `other`, called so when this begins, change names.
///
/// The requests come with a token for `app` alone. It answers those of `own` with
/// [`OURS`]. Those of `foreign` name something of `other`, by its id, and are never
/// answered. The rest of the time the name is `other`'s, and nothing is found.
pub async fn assert_never_theirs(
    db: &rg_db::DatabaseConnection,
    [app, other]: [i64; 2],
    own: Vec<(&str, reqwest::RequestBuilder)>,
    foreign: Vec<(&str, reqwest::RequestBuilder)>,
) {
    let swapping = tokio::spawn(swap_names(db.clone(), app, other));
    let own = own.into_iter().map(|request| (request, true));
    let foreign = foreign.into_iter().map(|request| (request, false));
    let mut wrong = Vec::new();
    for ((what, request), answers) in own.chain(foreign) {
        let (mut ours, mut refused, mut theirs) = (0, 0, 0);
        let mut made = 0;
        let until = std::time::Instant::now() + PATIENCE;
        while made < TIMES
            || (refused == 0 || answers && ours == 0) && std::time::Instant::now() < until
        {
            made += 1;
            let answer = request.try_clone().unwrap().send().await.unwrap();
            let said = answer.text().await.unwrap();
            if said.contains(THEIRS) {
                theirs += 1;
            } else if said.contains(OURS) {
                ours += 1;
            } else {
                assert!(said.contains("not found"), "{what}: {said}");
                refused += 1;
            }
        }
        eprintln!("{what}: {ours} answered, {refused} refused, {theirs} wrong");
        assert!(refused > 0, "{what}: the name never moved");
        assert_eq!(ours > 0, answers, "{what}: {ours} answered");
        if theirs > 0 {
            wrong.push((what.to_string(), theirs));
        }
    }
    assert!(!swapping.is_finished(), "the names stopped moving");
    swapping.abort();
    assert!(
        wrong.is_empty(),
        "answered from the repository the token was not issued for: {wrong:?}"
    );
}
