use std::collections::VecDeque;
use std::io;
use std::panic;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use tokio::runtime::Runtime;

type Job = Box<dyn FnOnce() + Send>;

static BLOCKING: LazyLock<Arc<Pool>> =
    LazyLock::new(|| Arc::new(Pool::new(512, Duration::from_secs(10))));

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    workers: usize,
    idle: usize,
}

struct Pool {
    state: Mutex<State>,
    ready: Condvar,
    limit: usize,
    keep_alive: Duration,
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

impl Pool {
    fn new(
        limit: usize,
        keep_alive: Duration,
    ) -> Self {
        Self {
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
            limit,
            keep_alive,
        }
    }

    fn submit<T: Send + 'static>(
        self: &Arc<Self>,
        runtime: &'static Runtime,
        input: T,
        job: impl FnOnce(T) + Send + 'static,
    ) -> Result<(), (io::Error, T)> {
        let mut state = self.state.lock().unwrap();
        if state.workers < self.limit && state.jobs.len() >= state.idle {
            let pool = self.clone();
            // Start before queueing so an OS error cannot leave a rejected job
            // behind. The new worker takes this lock before checking the queue.
            if let Err(error) = thread::Builder::new()
                .name("term-io-blocking".into())
                .spawn(move || pool.run(runtime))
            {
                return Err((error, input));
            }
            state.workers += 1;
        }
        state.jobs.push_back(Box::new(move || job(input)));
        self.ready.notify_one();
        Ok(())
    }

    fn run(
        &self,
        runtime: &Runtime,
    ) {
        // Keep the Tokio context available to jobs that start session I/O.
        let _runtime = runtime.enter();
        while let Some(job) = self.next_job() {
            // The scheduling path does not unwind on a thread creation error.
            // Isolate job panics so this worker can keep draining the queue.
            if let Err(payload) = panic::catch_unwind(panic::AssertUnwindSafe(job))
                && let Err(payload) = panic::catch_unwind(panic::AssertUnwindSafe(|| drop(payload)))
            {
                // Even a panic payload can have a panicking destructor.
                std::mem::forget(payload);
            }
        }
    }

    fn next_job(&self) -> Option<Job> {
        let mut state = self.state.lock().unwrap();
        if let Some(job) = state.jobs.pop_front() {
            return Some(job);
        }

        state.idle += 1;
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, self.keep_alive, |state| state.jobs.is_empty())
            .unwrap();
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
        let pool = Arc::new(Pool::new(1, Duration::ZERO));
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
        let pool = Arc::new(Pool::new(1, Duration::ZERO));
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
}
