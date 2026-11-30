# Adding a database

Chuck keeps its data behind traits, so a new database is a new crate that implements them. Nothing else changes: the
services, the HTTP edge and the command-line tools only ever see `chuck_control::Store`. SQLite is one implementation
(`crates/chuck-store-sqlite`); the in-memory backend in `crates/chuck-testkit/src/mem.rs` is another, shares no code with it,
and is the shortest worked example (about 500 lines, no SQL).

## Built in

- `sqlite` (the default): one file, `CHUCK_DB`.
- `dynamodb`: one table, `CHUCK_DYNAMODB_TABLE`; see [specs/dynamodb.md](specs/dynamodb.md). It is also the worked example of a
  backend without queries of its own: it loads an owner's records into `chuck_data::working_set::WorkingSet`, which answers
  every `RecordTx` question, and writes back only what changed.

## What to implement

Six traits, all over plain records, and all async (`#[async_trait]`, so a backend can be held as `Arc<dyn Store>`). `Store` is implemented for you once a type has all six.

| Trait | Crate | What it is for |
| --- | --- | --- |
| `NoteRecords` (with `RecordTx`) | `chuck-data` | Cards, tags, rules and attachments. `begin()` starts one atomic unit of work, a `RecordTx` with async methods and `commit()`. About 25 small operations (insert, get, query, delete, positions, counts). No rules: ordering, update semantics, limits and search terms are decided by `NoteService`. |
| `TagSource` | `chuck-data` | The plain questions tag suggestions ask: card text, rules, feedback, a per-owner version that changes when card text changes. |
| `AccountRecords` | `chuck-control` | Account rows: get, insert-if-absent, update profile, set status, list, remove. |
| `OwnerRecords` | `chuck-data` (re-exported by `chuck-control`) | What the data plane tells the control plane: usage counts, the names of the owner's files, and purging an owner. |
| `NotifyRecords` | `chuck-data` | Where each person wants reminders sent (targets), which reminders are due for them, a compare-and-set to move one on, and server settings such as the push signing key. See `docs/REMINDERS.md`. |
| `LinkRecords` | `chuck-data` | Kept previews of linked pages, per owner and link. Their pictures are files: include them in `blob_keys` and `all_blob_keys`, and delete previews in `purge_rows`. |

Then the glue, which is a few lines: `HasRecords` and `HasTagModel` on your store type. Anything with both is a `NoteStore`
automatically (a blanket impl in `chuck-data`), so there is nothing else to write. See the end of `mem.rs`.

## Async

Every method is async and none may block the executor. How you do that is your choice:

- **A network database** (DynamoDB, Postgres, ...): call its async client directly. A `RecordTx` can buffer its writes and send
  them as one batch in `commit`, with reads inside it seeing its own writes.
- **An embedded database with a blocking API** (SQLite, as here): keep the connection on one dedicated thread and send it
  closures with a one-shot reply (`futures-channel`). A unit of work is a session on that thread: while it is open the thread
  serves only it, which is the same serialisation a mutex gave, without holding a lock across an `await`. See
  `chuck-store-sqlite`.
- **Anything else blocking**: `chuck_core::blocking::run(f)` runs a closure on a bounded shared pool of threads and returns a
  future. The pool's size is `CHUCK_BLOCKING_THREADS` (default 32); work beyond it waits its turn.

The lower crates have no async runtime (no tokio); `tests/workspace.rs` checks. The services never hold a unit of work open
while waiting on files or the network, because a backend may serve only one at a time.

## What the traits promise

These are written next to the methods (`records.rs`, `tagmodel.rs`, `chuck-control`). The ones that are easy to get wrong:

- **Owners are separate worlds.** Every method takes the owner. An id that belongs to someone else behaves exactly like an id
  that does not exist: not found, never "forbidden", never a different error.
- **A unit of work is atomic.** A `RecordTx` that is dropped without `commit` (an error returned early, a panic, or the task
  being cancelled) keeps nothing, and releases the backend for the next one. SQLite uses a transaction that rolls back on drop;
  the in-memory backend works on a copy and swaps it in on commit; a key-value store would batch its writes into one
  transactional write. `tests/concurrency.rs` and `tests/mem_conformance.rs` check these on both backends.
- **The service makes ids and timestamps.** A backend stores them as given and never makes ids of its own.
- **Positions are text and sort bytewise.** Cards are ordered by the `position` string, highest first, then by id. In
  databases with locale-aware collations, give the column the plain binary one (`"C"` in Postgres), or order will not match.
- **Search is the contract in `chuck_core::domain::search`:** every term matches the start of a word, case-insensitively,
  and every term must match. A database without full-text search can scan; the conformance suite pins the behaviour.
- **Collisions are conflicts.** When a write collides with what is stored now (a unique or foreign-key violation, a failed
  conditional write), return `StoreError::Conflict`; it becomes a 409. Anything that is the database's own fault (disk, lock,
  connection) is `StoreError::Other`, which is logged and shown only as "internal error". There is no blanket conversion from
  other error types: convert your database's errors yourself, from its error codes (see `db_error` in the SQLite crate).
- **Purging an owner is repeatable.** `purge_rows` may be called again after a failure and must finish the job.
- **Files are not yours.** Where file bytes live is a separate `BlobStore` (`Options::with_blobs`); your backend only stores
  the names (`BlobRef`) and reports which ones are in use so the sweeper can delete the rest.
- **Schema changes are yours too.** SQLite keeps numbered migration steps in `user_version`. Whatever your database offers
  should make an upgrade all-or-nothing and refuse a database written by a newer program.

## Proving it

1. **Conformance suite.** Copy `tests/store_conformance.rs`, make `make()` return your store, and run
   `chuck_testkit::conformance::run_all`. It covers cards, ordering, search, updates, ownership, limits, tag suggestions,
   ids and the account lifecycle through the services. It must pass unchanged.
2. **API suites.** The suites that go through HTTP (`isolation`, `media_api`, `audio_api`, `media_cache`, and parts of
   `accounts`) run once per backend through `tests/common/mod.rs`. Add your backend to `common::store` and every one of
   them runs against it. They are the proof that nothing above the traits depends on which database it is.
3. **The guard.** `tests/workspace.rs` fails if any crate other than the SQLite one names SQLite's library or store.

## Turning it on

```rust
// your own main.rs, depending on `chuck` and your crate
let opts = chuck::Options::from_env().with_backend("postgres", |opts| {
    let store = my_postgres::open(&opts.db)?;            // opts.db is the connection string or path, as you define it
    Ok(std::sync::Arc::new(store))                        // anything that is a `chuck::control::Store`
});
chuck::run(opts).await
```

Then start it with `CHUCK_STORE=postgres` (and `CHUCK_DB` set to whatever your opener reads). `chuck eval-tags` uses the same
setting, so it works on your database too. Without `CHUCK_STORE` the default is `sqlite`.
