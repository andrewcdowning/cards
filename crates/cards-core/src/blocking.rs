//! Running blocking work from async code without an async runtime.
//!
//! The lower crates must not depend on tokio (so a host can use any executor), but a few things block: reading a file, a DNS
//! lookup, a blocking HTTP client. `run` hands the work to a bounded pool of threads and returns a future for the result.
//!
//! The pool starts with no threads, starts one when work arrives and none is free (up to `max`), and lets a thread go after it
//! has been idle for a while. Work beyond `max` waits in a queue, in order, so a burst of slow calls (a file server that has
//! stalled, a push service that is timing out) uses at most `max` threads instead of one per call.

use futures_channel::oneshot;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Threads in the shared pool unless `configure` says otherwise (`CARDS_BLOCKING_THREADS` in the server).
pub const DEFAULT_THREADS: usize = 32;
/// How long an idle thread waits for more work before it ends.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// The blocking work panicked, or the pool could not run it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panicked;

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("blocking work failed")
    }
}

impl std::error::Error for Panicked {}

type Job = Box<dyn FnOnce() + Send>;

struct Shared {
    queue: Mutex<mpsc::Receiver<Job>>,
    max: usize,
    idle_timeout: Duration,
    /// Threads alive.
    threads: AtomicUsize,
    /// Threads waiting for work.
    idle: AtomicUsize,
    /// Jobs submitted and not yet picked up.
    waiting: AtomicUsize,
}

/// A bounded pool of threads for blocking work. Most code uses the shared one through `run`.
pub struct Pool {
    submit: Mutex<mpsc::Sender<Job>>,
    shared: Arc<Shared>,
}

impl Pool {
    pub fn new(max: usize, idle_timeout: Duration) -> Pool {
        let (tx, rx) = mpsc::channel::<Job>();
        Pool {
            submit: Mutex::new(tx),
            shared: Arc::new(Shared {
                queue: Mutex::new(rx),
                max: max.max(1),
                idle_timeout,
                threads: AtomicUsize::new(0),
                idle: AtomicUsize::new(0),
                waiting: AtomicUsize::new(0),
            }),
        }
    }

    /// Runs `f` on one of the pool's threads and resolves to its result. A panic in `f` resolves to `Err(Panicked)` and the
    /// thread carries on.
    pub async fn run<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static) -> Result<T, Panicked> {
        let (tx, rx) = oneshot::channel();
        let job: Job = Box::new(move || {
            let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|_| Panicked));
        });
        self.shared.waiting.fetch_add(1, Ordering::SeqCst);
        if crate::sync::lock(&self.submit).send(job).is_err() {
            self.shared.waiting.fetch_sub(1, Ordering::SeqCst);
            return Err(Panicked);
        }
        self.grow();
        rx.await.map_err(|_| Panicked)?
    }

    /// Starts a thread if there is queued work no idle thread will take and the pool is below its limit.
    fn grow(&self) {
        let s = &self.shared;
        loop {
            let threads = s.threads.load(Ordering::SeqCst);
            if threads >= s.max || s.waiting.load(Ordering::SeqCst) <= s.idle.load(Ordering::SeqCst) {
                return;
            }
            if s.threads.compare_exchange(threads, threads + 1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                break;
            }
        }
        let shared = s.clone();
        let started = std::thread::Builder::new().name("cards-blocking".into()).spawn(move || worker(shared));
        if started.is_err() {
            // No thread could be started; queued work waits for an existing thread, or for the next `run` to try again.
            s.threads.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Threads alive now. For tests and diagnostics.
    pub fn threads(&self) -> usize {
        self.shared.threads.load(Ordering::SeqCst)
    }

    pub fn max(&self) -> usize {
        self.shared.max
    }
}

fn worker(s: Arc<Shared>) {
    loop {
        s.idle.fetch_add(1, Ordering::SeqCst);
        // One thread at a time waits on the queue; the others wait for the lock, which is the same thing.
        let next = crate::sync::lock(&s.queue).recv_timeout(s.idle_timeout);
        s.idle.fetch_sub(1, Ordering::SeqCst);
        match next {
            Ok(job) => {
                s.waiting.fetch_sub(1, Ordering::SeqCst);
                job(); // panics are caught inside the job
            }
            Err(RecvTimeoutError::Timeout) => {
                if s.waiting.load(Ordering::SeqCst) > 0 {
                    continue; // work arrived meanwhile: take it
                }
                s.threads.fetch_sub(1, Ordering::SeqCst);
                // Work submitted between that check and leaving may have found the pool full and started nothing; if so,
                // come back (when there is room) rather than leave it queued with no thread.
                if s.waiting.load(Ordering::SeqCst) > s.idle.load(Ordering::SeqCst) && rejoin(&s) {
                    continue;
                }
                return;
            }
            Err(RecvTimeoutError::Disconnected) => {
                s.threads.fetch_sub(1, Ordering::SeqCst);
                return;
            }
        }
    }
}

/// Counts this thread back in, if the pool has room for it.
fn rejoin(s: &Shared) -> bool {
    let mut n = s.threads.load(Ordering::SeqCst);
    while n < s.max {
        match s.threads.compare_exchange(n, n + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => n = now,
        }
    }
    false
}

static SHARED: OnceLock<Pool> = OnceLock::new();

/// Sets the size of the shared pool. Only the first call before any use counts; returns false if the pool already exists.
pub fn configure(max: usize) -> bool {
    SHARED.set(Pool::new(max, IDLE_TIMEOUT)).is_ok()
}

/// The shared pool.
pub fn pool() -> &'static Pool {
    SHARED.get_or_init(|| Pool::new(DEFAULT_THREADS, IDLE_TIMEOUT))
}

/// Runs `f` on the shared pool and resolves to its result. A panic in `f` resolves to `Err(Panicked)` instead of unwinding
/// into the caller.
pub async fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Panicked> {
    pool().run(f).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_executor::block_on;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    #[test]
    fn returns_the_result() {
        assert_eq!(block_on(run(|| 40 + 2)), Ok(42));
    }

    #[test]
    fn a_panic_is_an_error_and_the_thread_keeps_working() {
        let p = Pool::new(1, Duration::from_secs(5));
        assert_eq!(block_on(p.run(|| -> u8 { panic!("boom") })), Err(Panicked));
        assert_eq!(block_on(p.run(|| 7)), Ok(7), "the one thread survived the panic");
        assert_eq!(p.threads(), 1);
    }

    /// Runs `n` jobs at once that each hold a thread for `hold`, and reports the most that ever ran together.
    fn burst(p: &Arc<Pool>, n: usize, hold: Duration) -> (usize, Vec<usize>) {
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (p, running, peak) = (p.clone(), running.clone(), peak.clone());
                std::thread::spawn(move || {
                    block_on(p.run(move || {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(hold);
                        running.fetch_sub(1, Ordering::SeqCst);
                        i
                    }))
                    .unwrap()
                })
            })
            .collect();
        let mut done: Vec<usize> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        done.sort();
        (peak.load(Ordering::SeqCst), done)
    }

    #[test]
    fn never_more_than_max_threads_and_every_job_finishes() {
        let p = Arc::new(Pool::new(4, Duration::from_secs(5)));
        let (peak, done) = burst(&p, 40, Duration::from_millis(20));
        assert_eq!(done, (0..40).collect::<Vec<_>>(), "all 40 ran, none lost");
        assert!(peak <= 4, "at most 4 at once, saw {peak}");
        assert!(peak >= 2, "the work did run in parallel, saw {peak}");
        assert!(p.threads() <= 4);
    }

    #[test]
    fn queued_work_waits_rather_than_starting_threads() {
        let p = Arc::new(Pool::new(2, Duration::from_secs(5)));
        let t = Instant::now();
        let (peak, _) = burst(&p, 6, Duration::from_millis(100));
        // 6 jobs of 100 ms on 2 threads take about 300 ms; one thread each would take about 100 ms
        assert!(t.elapsed() >= Duration::from_millis(280), "{:?}", t.elapsed());
        assert!(peak <= 2);
    }

    #[test]
    fn idle_threads_go_away() {
        let p = Arc::new(Pool::new(4, Duration::from_millis(100)));
        burst(&p, 8, Duration::from_millis(10));
        assert!(p.threads() >= 1);
        let t = Instant::now();
        while p.threads() > 0 && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(p.threads(), 0, "idle threads ended");
        assert_eq!(block_on(p.run(|| 1)), Ok(1), "and the pool starts again on demand");
    }

    #[test]
    fn work_arriving_as_the_last_thread_leaves_still_runs() {
        // one thread with a very short idle time, so it is often leaving just as work comes in
        let p = Pool::new(1, Duration::from_millis(1));
        for i in 0..300u32 {
            if i % 7 == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
            let r = block_on(async { futures_timeout(p.run(move || i), Duration::from_secs(5)).await });
            assert_eq!(r, Some(Ok(i)), "job {i} was left with no thread");
        }
    }

    /// Polls `f` until it is ready or `limit` passes, without an async runtime.
    async fn futures_timeout<F: std::future::Future>(f: F, limit: Duration) -> Option<F::Output> {
        let deadline = Instant::now() + limit;
        let mut f = std::pin::pin!(f);
        std::future::poll_fn(|cx| match f.as_mut().poll(cx) {
            std::task::Poll::Ready(v) => std::task::Poll::Ready(Some(v)),
            std::task::Poll::Pending if Instant::now() > deadline => std::task::Poll::Ready(None),
            std::task::Poll::Pending => {
                let w = cx.waker().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(5));
                    w.wake();
                });
                std::task::Poll::Pending
            }
        })
        .await
    }

    #[test]
    fn many_at_once_from_one_task() {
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
