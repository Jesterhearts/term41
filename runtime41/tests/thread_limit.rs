#![cfg(target_os = "linux")]

use std::io;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

const CHILD: &str = "TERM41_TEST_THREAD_LIMIT_CHILD";
const TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn failed_worker_start_discards_the_job() {
    if std::env::var_os(CHILD).is_some() {
        check_worker_start();
        return;
    }

    // RLIMIT_NPROC applies to the whole process, including other tests.
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "failed_worker_start_discards_the_job",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn check_worker_start() {
    runtime41::io_runtime().unwrap();
    let mut original = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes to the provided rlimit for RLIMIT_NPROC.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut original) },
        0
    );
    let blocked = libc::rlimit {
        rlim_cur: 0,
        rlim_max: original.rlim_max,
    };
    set_limit(&blocked);
    match thread::Builder::new().spawn(|| {}) {
        Ok(thread) => {
            thread.join().unwrap();
            eprintln!("Skipping: the OS does not enforce RLIMIT_NPROC for this process");
            return;
        }
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock),
    }

    let (sent, rejected) = mpsc::channel();
    let error = runtime41::spawn_blocking(move || sent.send(()).unwrap()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(rejected.try_recv(), Err(mpsc::TryRecvError::Disconnected));

    let (sent, pending) = mpsc::channel();
    let (error, sent) =
        runtime41::spawn_blocking_owned(sent, |sent| sent.send(thread::current().id()).unwrap())
            .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(pending.try_recv(), Err(mpsc::TryRecvError::Empty));

    set_limit(&original);
    runtime41::spawn_blocking_owned(sent, |sent| {
        assert!(tokio::runtime::Handle::try_current().is_ok());
        sent.send(thread::current().id()).unwrap();
    })
    .unwrap();
    let first_worker = pending.recv_timeout(TIMEOUT).unwrap();

    set_limit(&blocked);
    let deadline = Instant::now() + TIMEOUT;
    let (sent, completed) = mpsc::channel();
    loop {
        let sent = sent.clone();
        match runtime41::spawn_blocking(move || sent.send(thread::current().id()).unwrap()) {
            Ok(()) => break,
            Err(error) => assert!(
                error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline,
                "could not reuse idle worker: {error}"
            ),
        }
        thread::yield_now();
    }
    assert_eq!(completed.recv_timeout(TIMEOUT).unwrap(), first_worker);
}

fn set_limit(limit: &libc::rlimit) {
    // SAFETY: setrlimit reads the provided rlimit for RLIMIT_NPROC.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, limit) }, 0);
}
