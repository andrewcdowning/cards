//! When tag models are rebuilt. One user's edits must not make anyone else's model retrain (they used to, through a
//! single global counter), and the cache must stay bounded however many users there are.

use cards_testkit::mem::MemStore;
use cards::service::HasRecords;
use cards::sqlite::SqliteStore;
use cards::store::{NoteInput, NoteStore};
use cards::tagmodel::{ModelCache, TagModelService, TagSource};

fn note(body: &str) -> NoteInput {
    NoteInput { body: body.into(), ..Default::default() }
}

/// The same story against any backend that is both a store and a tag source.
async fn story(store: &dyn NoteStore, source: &dyn TagSource, cache: &ModelCache) {
    for i in 0..4 {
        store.create("ann", &note(&format!("deploy the lambda stack {i} #aws"))).await.unwrap();
        store.create("bob", &note(&format!("buy milk and eggs {i} #home"))).await.unwrap();
    }
    let svc = || TagModelService::new(source, cache);
    svc().suggest("ann", "lambda").await.unwrap();
    svc().suggest("bob", "milk").await.unwrap();
    assert_eq!(cache.trained(), 2, "one model per user");

    svc().suggest("ann", "lambda again").await.unwrap();
    svc().suggest("bob", "milk again").await.unwrap();
    assert_eq!(cache.trained(), 2, "nothing changed, so nothing is retrained");

    store.create("bob", &note("another #home card")).await.unwrap();
    svc().suggest("ann", "lambda").await.unwrap();
    assert_eq!(cache.trained(), 2, "bob's new card does not touch ann's model");
    svc().suggest("bob", "milk").await.unwrap();
    assert_eq!(cache.trained(), 3, "bob's own model is rebuilt");

    // editing and deleting count as changes too, and only for the owner
    let ann_card = store.list("ann", &Default::default()).await.unwrap()[0].id.clone();
    store.update("ann", &ann_card, &note("now about gardening #garden")).await.unwrap();
    svc().suggest("bob", "milk").await.unwrap();
    assert_eq!(cache.trained(), 3);
    svc().suggest("ann", "lambda").await.unwrap();
    assert_eq!(cache.trained(), 4);
    store.delete("ann", &ann_card).await.unwrap();
    svc().suggest("ann", "lambda").await.unwrap();
    assert_eq!(cache.trained(), 5);

    // feedback and rules change suggestions but not what the model learned from
    store.record_suggestion_feedback("ann", "aws", true, 0.9).await.unwrap();
    store.add_rule("ann", "lambda", "aws").await.unwrap();
    svc().suggest("ann", "lambda").await.unwrap();
    assert_eq!(cache.trained(), 5);
}

#[tokio::test]
async fn sqlite_retrains_only_the_owner_who_changed() {
    let store = SqliteStore::open(":memory:").unwrap();
    story(&store, &store, &ModelCache::default()).await;
}

#[tokio::test]
async fn memory_backend_retrains_only_the_owner_who_changed() {
    let store = MemStore::new();
    story(&store, store.records(), &ModelCache::default()).await;
}

#[tokio::test]
async fn the_cache_is_bounded_and_keeps_recently_used_models() {
    let store = SqliteStore::open(":memory:").unwrap();
    let cache = ModelCache::new(3);
    let svc = || TagModelService::new(&store, &cache);
    for u in ["u1", "u2", "u3"] {
        store.create(u, &note(&format!("{u} writes about things #t"))).await.unwrap();
        svc().suggest(u, "things").await.unwrap();
    }
    assert_eq!(cache.len(), 3);
    svc().suggest("u1", "things").await.unwrap(); // u1 is now the most recently used; u2 is the oldest
    store.create("u4", &note("u4 writes about things #t")).await.unwrap();
    svc().suggest("u4", "things").await.unwrap();
    assert_eq!(cache.len(), 3, "never more than the capacity");
    let before = cache.trained();
    svc().suggest("u1", "things").await.unwrap();
    svc().suggest("u3", "things").await.unwrap();
    assert_eq!(cache.trained(), before, "u1 and u3 are still cached");
    svc().suggest("u2", "things").await.unwrap();
    assert_eq!(cache.trained(), before + 1, "u2 was the one dropped");
}

#[tokio::test]
async fn deleting_an_account_forgets_its_model() {
    use cards::auth::Identity;
    use cards::blob::MemBlobStore;
    use cards::control::{AccountRecords, AccountService, OwnerPurger, OwnerRecords};
    use std::sync::Arc;
    let store = Arc::new(SqliteStore::open(":memory:").unwrap());
    let records: Arc<dyn OwnerRecords> = store.clone();
    let accounts_store: Arc<dyn AccountRecords> = store.clone();
    let accounts = AccountService::new(accounts_store, Arc::new(OwnerPurger::new(records, Arc::new(MemBlobStore::new()))));
    accounts.resolve(&Identity { id: "gone".into(), name: None }).await.unwrap();
    store.create("gone", &note("secret plans #private")).await.unwrap();
    store.suggest_tags("gone", "plans").await.unwrap();
    accounts.delete("gone").await.unwrap();
    let set = store.suggest_tags("gone", "plans").await.unwrap();
    assert_eq!(set.tagged_notes, 0, "nothing of the old account is learned from or left in a cache");
}
