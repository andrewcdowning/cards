//! Running blocking work from async code without an async runtime.
//!
//! The lower crates must not depend on tokio (so a host can use any executor), but a few things block: reading a file, a
//! blocking HTTP client. `run` does the work on its own thread and returns a future for the result. A thread per call is
//! simple and fine for a local server; a busy one would want a bounded pool, which can replace this function without any
//! caller changing.

use futures_channel::oneshot;

/// Runs `f` on a new thread and resolves to its result. A panic in `f` resolves to `Err(Panicked)` instead of unwinding into
/// the caller.
pub async fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Panicked> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("chuck-blocking".into())
        .spawn(move || {
            let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|_| Panicked));
        })
        .map_err(|_| Panicked)?;
    rx.await.map_err(|_| Panicked)?
}

/// The blocking work panicked, or no thread could be started for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panicked;

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("blocking work failed")
    }
}

impl std::error::Error for Panicked {}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_executor::block_on;

    #[test]
    fn returns_the_result() {
        assert_eq!(block_on(run(|| 40 + 2)), Ok(42));
    }

    #[test]
    fn a_panic_is_an_error_not_an_unwind() {
        assert_eq!(block_on(run(|| -> u8 { panic!("boom") })), Err(Panicked));
    }

    #[test]
    fn many_at_once() {
        let all = block_on(async {
            let mut fs = Vec::new();
            for i in 0..50u32 {
                fs.push(run(move || i * 2));
            }
            let mut out = Vec::new();
            for f in fs {
                out.push(f.await.unwrap());
            }
            out
        });
        assert_eq!(all, (0..50).map(|i| i * 2).collect::<Vec<_>>());
    }
}
