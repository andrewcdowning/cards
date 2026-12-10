//! Choosing a storage backend, and the promise that nothing above the storage traits knows which one it is.

use cards::control::Store;
use cards::store::NoteInput;
use cards::Options;
use cards_testkit::mem::MemStore;
use std::sync::Arc;

fn memory(_: &Options) -> Result<Arc<dyn Store>, String> {
    Ok(Arc::new(MemStore::new()))
}

#[tokio::test]
async fn sqlite_is_the_default_and_unknown_names_say_what_is_available() {
    let mut opts = Options::from_env();
    if std::env::var("CARDS_STORE").is_err() {
        assert_eq!(opts.backend, cards::DEFAULT_BACKEND);
    }
    opts.backend = "postgres".into();
    let err = opts.open_store().err().expect("no such backend");
    assert!(err.contains("postgres") && err.contains("sqlite"), "{err}");
}

#[tokio::test]
async fn a_backend_added_by_name_is_opened_by_name() {
    let mut opts = Options::from_env().with_backend("memory", memory);
    opts.backend = "memory".into();
    let store = opts.open_store().unwrap();
    store.create("me", &NoteInput { body: "kept #tag".into(), ..Default::default() }).await.unwrap();
    assert_eq!(store.list("me", &Default::default()).await.unwrap().len(), 1);
    assert!(opts.backends.contains_key("sqlite"), "the built-in one is still there");
}

#[tokio::test]
async fn an_explicit_store_wins_over_the_name() {
    let mut opts = Options::from_env().with_store(Arc::new(MemStore::new()));
    opts.backend = "does-not-exist".into();
    assert!(opts.open_store().is_ok());
}

/// The command-line tools work on any backend, not on SQLite files: they ask the opened store through `TagSource`.
#[tokio::test]
async fn the_tag_tools_use_whatever_backend_is_configured() {
    let mut opts = Options::from_env().with_backend("memory", memory);
    opts.backend = "memory".into();
    let store = opts.open_store().unwrap();
    for i in 0..6 {
        store.create("me", &NoteInput { body: format!("deploy the lambda stack {i} #aws"), ..Default::default() }).await.unwrap();
    }
    assert_eq!(store.owners().await.unwrap(), vec![("me".to_string(), 6)]);
    let docs = cards::tagmodel::training_docs(&*store, "me").await.unwrap();
    assert_eq!(docs.len(), 6);
    assert!(cards::tagging::evaluate(&docs).to_string().contains("tagged notes: 6"));
}
