#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn reactor_retries_after_descriptor_limit_is_restored() {
    const CHILD: &str = "TERM41_TEST_REACTOR_LIMIT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Keep the descriptor limit local to the test subprocess.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "reactor_retries_after_descriptor_limit_is_restored",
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
        return;
    }

    let mut original = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes to the provided rlimit.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
        0
    );
    set_limit(&libc::rlimit {
        rlim_cur: 0,
        rlim_max: original.rlim_max,
    });
    let failed = runtime41::io_runtime();
    set_limit(&original);

    assert_eq!(failed.unwrap_err().raw_os_error(), Some(libc::EMFILE));
    let runtime = runtime41::io_runtime().unwrap();
    assert_eq!(runtime.block_on(runtime.spawn(async { 41 })).unwrap(), 41);
    assert!(std::ptr::eq(runtime, runtime41::io_runtime().unwrap()));
}

fn set_limit(limit: &libc::rlimit) {
    // SAFETY: setrlimit reads the provided rlimit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, limit) }, 0);
}
