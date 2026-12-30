use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::thread;
use std::time::Duration;

use tokio::runtime::Runtime;
use tokio::sync::oneshot;

type Job = Box<dyn FnOnce() + Send>;

static BLOCKING: LazyLock<Arc<Pool>> = LazyLock::new(|| {
    Arc::new(Pool::new(
        512,
        Duration::from_secs(10),
        Some(invoke_retire_hook),
    ))
});
static WORKER_RETIRE_HOOK: OnceLock<fn()> = OnceLock::new();

/// Register a callback invoked on a blocking or I/O runtime worker thread just
/// before it retires.
pub fn set_worker_retire_hook(hook: fn()) {
    let _ = WORKER_RETIRE_HOOK.set(hook);
}

pub(crate) fn invoke_retire_hook() {
    if let Some(hook) = WORKER_RETIRE_HOOK.get() {
        utils41::run_isolated(hook);
    }
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    workers: usize,
    starting: usize,
    submitting: usize,
    idle: usize,
}

struct Pool {
    state: Mutex<State>,
    ready: Condvar,
    limit: usize,
    keep_alive: Duration,
    on_retire: Option<fn()>,
}

/// Run a finite blocking operation on a shared worker with access to the I/O
/// runtime. Returns an error if a required worker cannot start.
pub fn spawn_blocking(job: impl FnOnce() + Send + 'static) -> io::Result<()> {
    spawn_blocking_owned(job, |job| job()).map_err(|(error, _)| error)
}

/// Run a blocking operation, returning its input if submission fails.
pub fn spawn_blocking_owned<T: Send + 'static>(
    input: T,
    job: impl FnOnce(T) + Send + 'static,
) -> Result<(), (io::Error, T)> {
    let runtime = match super::io_runtime() {
        Ok(runtime) => runtime,
        Err(error) => return Err((error, input)),
    };
    BLOCKING.submit(runtime, input, job)
}

/// Submit a job to the shared blocking pool and receive its result
/// asynchronously. A panicking job closes the channel. Dropping the receiver
/// leaves the job running.
pub fn spawn_blocking_join<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static
) -> io::Result<oneshot::Receiver<T>> {
    let (send, receive) = oneshot::channel();
    spawn_blocking_owned(job, move |job| {
        let _ = send.send(job());
    })
    .map_err(|(error, _)| error)?;
    Ok(receive)
}

impl Pool {
    fn new(
        limit: usize,
        keep_alive: Duration,
        on_retire: Option<fn()>,
    ) -> Self {
        Self {
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
            limit,
            keep_alive,
            on_retire,
        }
    }

    fn submit<T: Send + 'static>(
        self: &Arc<Self>,
        runtime: &'static Runtime,
        input: T,
        job: impl FnOnce(T) + Send + 'static,
    ) -> Result<(), (io::Error, T)> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Do not accept work based solely on a worker that may fail to start.
        while state.workers == 0 && state.starting == self.limit {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let start = state.workers + state.starting < self.limit
            && (state.workers == 0
                || state.jobs.len() + state.submitting >= state.idle + state.starting);
        state.starting += usize::from(start);
        state.submitting += 1;
        drop(state);

        if start {
            let pool = self.clone();
            if let Err(error) = thread::Builder::new()
                .name("term-io-blocking".into())
                .spawn(move || pool.run(runtime))
            {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.starting -= 1;
                state.submitting -= 1;
                self.ready.notify_all();
                return Err((error, input));
            }
        }
        let job: Job = Box::new(move || job(input));
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.submitting -= 1;
        state.jobs.push_back(job);
        self.ready.notify_one();
        Ok(())
    }

    fn run(
        &self,
        runtime: &Runtime,
    ) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.starting -= 1;
            state.workers += 1;
            self.ready.notify_all();
        }
        // Keep the Tokio context available to jobs that start session I/O.
        let runtime_guard = runtime.enter();
        while let Some(job) = self.next_job() {
            // The scheduling path does not unwind on a thread creation error.
            // Isolate job panics so this worker can keep draining the queue.
            utils41::run_isolated(job);
        }
        drop(runtime_guard);
        if let Some(on_retire) = self.on_retire {
            utils41::run_isolated(on_retire);
        }
    }

    fn next_job(&self) -> Option<Job> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(job) = state.jobs.pop_front() {
            return Some(job);
        }

        state.idle += 1;
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, self.keep_alive, |state| state.jobs.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        // Keep one worker available until submissions outside the lock have
        // either queued their jobs or reported a spawn failure.
        while state.jobs.is_empty() && state.workers == 1 && state.submitting != 0 {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.idle -= 1;
        let job = state.jobs.pop_front();
        if job.is_none() {
            // Update the worker count before unlocking so a concurrent
            // submission can replace the retiring worker if needed.
            state.workers -= 1;
        }
        job
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn queue_at_capacity_survives_a_job_panic() {
        let runtime = crate::io_runtime().unwrap();
        let pool = Arc::new(Pool::new(1, Duration::ZERO, None));
        let (started, running) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        pool.submit(runtime, (), move |()| {
            started.send(thread::current().id()).unwrap();
            waiting.recv_timeout(TIMEOUT).unwrap();
            panic!("blocking job failed");
        })
        .unwrap();
        let worker = running.recv_timeout(TIMEOUT).unwrap();

        let (finished, result) = mpsc::channel();
        for order in [1, 2] {
            let finished = finished.clone();
            pool.submit(runtime, (), move |()| {
                finished.send((order, thread::current().id())).unwrap()
            })
            .unwrap();
        }
        assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Empty));
        release.send(()).unwrap();
        assert_eq!(result.recv_timeout(TIMEOUT).unwrap(), (1, worker));
        assert_eq!(result.recv_timeout(TIMEOUT).unwrap(), (2, worker));
    }

    #[test]
    fn a_submission_can_replace_a_retired_worker() {
        let runtime = crate::io_runtime().unwrap();
        let pool = Arc::new(Pool::new(1, Duration::ZERO, None));
        let (finished, result) = mpsc::channel();
        let first = finished.clone();
        pool.submit(runtime, (), move |()| {
            first.send(thread::current().id()).unwrap()
        })
        .unwrap();
        let worker = result.recv_timeout(TIMEOUT).unwrap();

        let deadline = Instant::now() + TIMEOUT;
        while pool.state.lock().unwrap().workers != 0 {
            assert!(Instant::now() < deadline, "worker did not retire");
            thread::yield_now();
        }

        pool.submit(runtime, (), move |()| {
            finished.send(thread::current().id()).unwrap()
        })
        .unwrap();
        assert_ne!(result.recv_timeout(TIMEOUT).unwrap(), worker);
    }

    #[test]
    fn concurrent_submissions_reach_a_single_worker_with_no_keep_alive() {
        let runtime = crate::io_runtime().unwrap();
        let pool = Arc::new(Pool::new(1, Duration::ZERO, None));
        let ready = std::sync::Barrier::new(8);
        let (finished, results) = mpsc::channel();
        thread::scope(|scope| {
            for lane in 0..8 {
                let pool = &pool;
                let ready = &ready;
                let finished = &finished;
                scope.spawn(move || {
                    ready.wait();
                    for job in 0..32 {
                        let finished = finished.clone();
                        pool.submit(runtime, (lane, job), move |job| finished.send(job).unwrap())
                            .unwrap();
                    }
                });
            }
        });
        let mut completed: Vec<_> = (0..256)
            .map(|_| results.recv_timeout(TIMEOUT).unwrap())
            .collect();
        completed.sort_unstable();
        assert_eq!(
            completed,
            (0..8)
                .flat_map(|lane| (0..32).map(move |job| (lane, job)))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn retiring_worker_runs_its_retire_hook() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        static RETIRED: AtomicUsize = AtomicUsize::new(0);

        let runtime = crate::io_runtime().unwrap();
        let pool = Arc::new(Pool::new(
            1,
            Duration::ZERO,
            Some(|| {
                RETIRED.fetch_add(1, Ordering::Release);
            }),
        ));
        let (done_tx, done_rx) = mpsc::channel();
        pool.submit(runtime, (), move |()| done_tx.send(()).unwrap())
            .unwrap();
        done_rx.recv_timeout(TIMEOUT).unwrap();

        let deadline = Instant::now() + TIMEOUT;
        while RETIRED.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline, "retire hook did not run");
            thread::yield_now();
        }
    }
}
