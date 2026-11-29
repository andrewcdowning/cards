# Async conversion

Status: built. Every storage trait is async, transactions are `begin()`/`commit()` objects, SQLite runs on a dedicated thread, and
the lower crates still have no async runtime. Tests assert the same behaviour as before, on both backends, plus
`tests/concurrency.rs` (a crowd of requests, and a cancelled task releasing the backend).

## Why

The store traits are synchronous. That is right for SQLite and the memory backend, and it is what the handlers wrap in
`spawn_blocking` today. It is wrong for a cloud database and for S3: their clients are async, and waiting on them from a blocked
thread wastes a Lambda's time and memory. `docs/specs/lambda-spike.md` found the same. The conversion makes every storage trait
async so a cloud backend is a plain implementation, and removes the blocking wrappers from the handlers.

Non-goals: new features, new endpoints, a change to any behaviour users can see. The conformance suite, the API tests and the
browser tests are the proof: they must pass unchanged in what they assert.

## Decisions

1. **`async_trait` for traits used as `dyn`.** `Arc<dyn Store>` is how every host holds a backend, and native `async fn` in traits
   is not object safe. `async_trait` is already in the lock file (axum uses it).
2. **A transaction is an object, not a closure.** Today: `records.transact(|tx| { ... })` with a synchronous closure. A closure
   cannot await. Instead:

   ```rust
   let mut tx = self.records.begin().await?;      // Box<dyn RecordTx>
   let cur = tx.get_note(owner, id).await?.ok_or(NotFound)?;
   tx.update_note(owner, &rec).await?;
   tx.commit().await?;                            // dropping without commit rolls back
   ```

   Early returns with `?` roll back by dropping. A backend without interactive transactions (DynamoDB) buffers writes in the
   object and applies them as one batch in `commit`. Reads inside a transaction see its own writes (the backend's job).
3. **No async runtime in the lower crates.** `chuck-data`, `chuck-control`, `chuck-mgmt`, `chuck-store-sqlite`, `chuck-testkit` and
   `chuck-webpush` stay free of tokio (the guards in `tests/workspace.rs` already say so). Two small tools replace it:
   `futures-channel` for one-shot replies, and `chuck_core::blocking::run`, which runs a blocking closure on its own thread and
   returns a future (used for file access and for the one blocking HTTP client).
4. **SQLite runs on one dedicated thread that owns the connection.** Each call is a closure sent to it with a one-shot reply. A
   transaction is a session: while one is open the thread serves only that session, so another request cannot slip a statement
   into it. This is the same serialisation the mutex gives today, without holding a lock across an `await`. A transaction
   dropped without commit is rolled back.
5. **The memory backend** holds its state behind `futures::lock::Mutex` and a transaction owns the guard and a working copy;
   commit swaps it in. Same atomicity as now.
6. **Channels stay a trait** (`notify::Channel`) and become async, so a delivery that is already async (an email API) needs no
   adapter. Browser push calls its blocking HTTP client through `blocking::run`.
7. **Keep service rules where they are.** `NoteService`, `MediaService`, `TagModelService` and the domain code change only by
   `async`/`.await` and the transaction shape; no rule moves.

## Order of work

Everything below the HTTP edge changes in one step, because a trait and its implementors must agree. Inside that step:

1. `chuck-core::blocking`, then the traits in `chuck-data` (`records`, `store`, `owner`, `tagmodel`, `notify`, `blob`), and
   `chuck-control`'s `AccountRecords`.
2. The services: `NoteService`, `MediaService`, `TagModelService`, `AccountService`, `AdminService`, `ReminderDispatcher`.
3. Backends: the SQLite thread and its implementations, the memory backend.
4. The conformance suite: every case becomes `async` and runs on a tokio test runtime.
5. `chuck-http` handlers (the `blocking(...)` wrappers go), `chuck-webpush`, `chuck-lambda`, and the binary.
6. The other tests under `tests/`.

## Done when

- Every storage trait is async and nothing outside a backend's own thread blocks.
- `cargo test` passes with the same assertions, including the conformance suite on both backends and the browser tests.
- No `spawn_blocking` remains in `chuck-http`.
- The workspace guards still say the lower crates have no async runtime.

## Risks

- **A transaction held across a slow await** blocks other requests behind it (as the mutex does today). Services must not wait on
  files or the network between `begin` and `commit`; the media service already stores files first and records them after.
- **Blocking calls** run on a bounded pool (`chuck_core::blocking`, `CHUCK_BLOCKING_THREADS`, default 32): threads start on
  demand, end after a minute idle, and work beyond the limit queues in order. It started as a thread per call.
- **Size.** About 100 trait methods, seven crates and 15 test files change together, so the branch is red until the last step.
  It is built on a branch and reviewed as one PR.
