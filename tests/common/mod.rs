//! Shared by the tests that go through the HTTP API: the storage backends to run them against.
//!
//! Everything above the storage traits must behave the same on any backend, so these suites run once per backend: SQLite, and
//! the in-memory reference backend, which shares no code with it. A difference between them is either a bug in one backend or
//! an assumption about SQLite hiding in the services or the API.

#![allow(dead_code)]

use chuck::control::Store;
use chuck::sqlite::SqliteStore;
use chuck_testkit::mem::MemStore;
use std::sync::Arc;

/// A new, empty backend by name: `sqlite` or `memory`.
pub fn store(backend: &str) -> Arc<dyn Store> {
    match backend {
        "sqlite" => Arc::new(SqliteStore::open(":memory:").unwrap()),
        "memory" => Arc::new(MemStore::new()),
        other => panic!("no backend called {other}"),
    }
}

/// Runs each listed `async fn name(backend: &str)` as a test on every backend: `on_sqlite::name`, `on_memory::name`.
#[macro_export]
macro_rules! on_every_backend {
    ($($test:ident),* $(,)?) => {
        mod on_sqlite {
            $( #[tokio::test] async fn $test() { super::$test("sqlite").await } )*
        }
        mod on_memory {
            $( #[tokio::test] async fn $test() { super::$test("memory").await } )*
        }
    };
}
