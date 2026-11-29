//! Many requests at once. A unit of work holds the backend until it finishes (SQLite serves one at a time on its own thread;
//! the memory backend holds a lock), so this checks that they queue up and all complete: nothing deadlocks, nothing is lost,
//! and a task cancelled while it holds an open unit of work releases the backend and leaves nothing behind.

use chuck::records::NoteRecords;
use chuck::control::Store;
use chuck::store::NoteInput;
use std::sync::Arc;
use std::time::Duration;

#[macro_use]
mod common;

async fn a_crowd_of_requests_all_complete_and_nothing_is_lost(backend: &str) {
    let store: Arc<dyn Store> = common::store(backend);
    let work = async {
        let mut tasks = Vec::new();
        for i in 0..60 {
            let s = store.clone();
            tasks.push(tokio::spawn(async move {
                let owner = format!("user{}", i % 3);
                s.create(&owner, &NoteInput { body: format!("note {i} #tag{}", i % 4), ..Default::default() }).await.unwrap();
                // reads and other kinds of write in between, from the same task
                s.list_page(&owner, &Default::default()).await.unwrap();
                s.add_rule(&owner, &format!("kw{i}"), "t").await.unwrap();
                s.tags(&owner).await.unwrap();
                s.suggest_tags(&owner, "note").await.unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(30), work).await.expect("the requests did not all finish: a deadlock");
    for u in 0..3 {
        let owner = format!("user{u}");
        assert_eq!(store.list(&owner, &Default::default()).await.unwrap().len(), 20, "{owner}'s cards");
        assert_eq!(store.rules(&owner).await.unwrap().len(), 20, "{owner}'s rules");
    }
}

/// The real case: a task is cancelled while its transaction is open. Uses the record traits directly, since only they expose
/// an open transaction.
async fn cancelling_a_task_with_an_open_transaction_releases_the_backend(backend: &str) {
    use chuck::sqlite::SqliteStore;
    use chuck_testkit::mem::MemRecords;
    async fn scenario<R: NoteRecords>(r: Arc<R>) {
        let held = r.clone();
        let task = tokio::spawn(async move {
            let mut tx = held.begin().await.unwrap();
            tx.insert_rule("me", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "a", "b", 0).await.unwrap();
            futures_util::future::pending::<()>().await; // never commits, never returns
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        let _ = task.await;
        let next = tokio::time::timeout(Duration::from_secs(10), async {
            let mut tx = r.begin().await.unwrap();
            let rules = tx.rules("me").await.unwrap();
            tx.commit().await.unwrap();
            rules
        })
        .await
        .expect("the backend was released when the task was cancelled");
        assert!(next.is_empty(), "what the cancelled unit of work wrote was rolled back");
    }
    match backend {
        "sqlite" => scenario(Arc::new(SqliteStore::open(":memory:").unwrap())).await,
        _ => scenario(Arc::new(MemRecords::new())).await,
    }
}

on_every_backend!(
    a_crowd_of_requests_all_complete_and_nothing_is_lost,
    cancelling_a_task_with_an_open_transaction_releases_the_backend
);
