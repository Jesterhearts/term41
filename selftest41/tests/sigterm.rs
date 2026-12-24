#![cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "illumos",
))]

mod support;

use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use rustix::event::PollFd;
use rustix::event::PollFlags;
use rustix::event::Timespec;
use rustix::fs::OFlags;
use rustix::io::FdFlags;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::pty::OpenptFlags;
use rustix::termios::LocalModes;
use rustix::termios::Winsize;
use selftest41::DemoId;
use support::open_demo;

const TIMEOUT: Duration = Duration::from_secs(5);
// Scroll & Wrap has up to eight timed pauses before the stage under test.
const DEMO_READY_TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn repeated_library_sessions_leave_sigterm_with_the_host() {
    const CHILD: &str = "SELFTEST41_REPEATED_SESSIONS_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let host_signal = Arc::new(AtomicBool::new(false));
        let signal = signal_hook::consts::SIGTERM;
        signal_hook::flag::register(signal, Arc::clone(&host_signal)).unwrap();
        selftest41::run(false).unwrap();
        signal_hook::low_level::raise(signal).unwrap();
        assert!(host_signal.load(Ordering::Relaxed));
        selftest41::run(false).unwrap();
        return;
    }

    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "repeated_library_sessions_leave_sigterm_with_the_host",
            "--nocapture",
        ])
        .env(CHILD, "1");
    let (mut master, slave) = open_pty();
    let mut child = spawn_with_pty(&mut command, &slave);
    let mut output = Vec::new();
    wait_for_output(&mut master, &mut output, b"\x1b[c", TIMEOUT);
    output.clear();
    master.write_all(b"\x1b[?63;4;7cq").unwrap();
    wait_for_output(&mut master, &mut output, b"\x1b[c", TIMEOUT);
    assert!(has_bytes(&output, b"\x1b[?1049l"));
    output.clear();
    master.write_all(b"\x1b[?63;4;7cq").unwrap();
    wait_for_output(&mut master, &mut output, b"\x1b[?1049l", TIMEOUT);
    assert!(child.wait().success());
}

#[test]
fn normal_and_error_exits_restore_terminal_modes() {
    for (input, success) in [(b"\x1b[?63;4;7cq".as_slice(), true), (b"\x1bP1$s", false)] {
        let (mut master, slave) = open_pty();
        let original = rustix::termios::tcgetattr(&slave).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_selftest41"));
        let mut child = spawn_with_pty(&mut command, &slave);
        let mut output = Vec::new();
        wait_for_output(&mut master, &mut output, b"\x1b[c", TIMEOUT);
        let raw = rustix::termios::tcgetattr(&slave).unwrap();
        assert!(!raw.local_modes.contains(LocalModes::ICANON));

        // An unterminated DCS reply makes the input loop return an error.
        master.write_all(input).unwrap();
        output.clear();
        wait_for_output(&mut master, &mut output, b"\x1b[?1049l", TIMEOUT);
        assert!(has_bytes(&output, b"\x1b[?1000l"));
        assert!(has_bytes(&output, b"\x1b[?25h"));
        assert!(has_bytes(&output, b"\x1b[?2004l"));
        if !success {
            wait_for_output(
                &mut master,
                &mut output,
                b"DCS reply did not terminate",
                TIMEOUT,
            );
        }
        assert_eq!(child.wait().success(), success);
        let restored = rustix::termios::tcgetattr(&slave).unwrap();
        assert_eq!(restored.local_modes, original.local_modes);
        assert_eq!(restored.input_modes, original.input_modes);
        assert_eq!(restored.output_modes, original.output_modes);
        assert_eq!(restored.control_modes, original.control_modes);
    }
}

#[test]
fn sigterm_restores_the_terminal_during_menu_and_demo_input() {
    for (demo, ready, demo_reset, disposable) in [
        (None, b"Feature".as_slice(), None, true),
        (
            Some(DemoId::OscShell),
            b"\x1b]52;c;?\x07",
            Some(b"\x1bc".as_slice()),
            true,
        ),
        (
            Some(DemoId::OscShell),
            b"Run selftest41 --disposable-terminal",
            None,
            false,
        ),
        (
            Some(DemoId::PasteFocus),
            b"\x1b[?1004h\x1b[?2004h",
            Some(b"\x1b[?2004l\x1b[?1004l\x1b[?1004;2004r".as_slice()),
            true,
        ),
        (
            Some(DemoId::MouseReporting),
            b"\x1b[?1003h\x1b[?1006h\x1b[?2004h",
            Some(b"\x1b[?2004l\x1b[?1006l\x1b[?1003l\x1b[?1003;1006;2004r".as_slice()),
            false,
        ),
        (
            Some(DemoId::ScrollWrap),
            b"WRAP-OFF-ABCDE",
            Some(b"\x1b[?7r".as_slice()),
            false,
        ),
        (
            Some(DemoId::ScrollWrap),
            b"\x1b[21;1Hregion bot",
            Some(b"\x1b[r".as_slice()),
            false,
        ),
        (
            Some(DemoId::ScrollWrap),
            b"inside region via IND",
            Some(b"\x1b[r".as_slice()),
            true,
        ),
        (
            Some(DemoId::Rectangles),
            b"\x1b[2*x\x1b#8",
            Some(b"\x1b[1*x".as_slice()),
            false,
        ),
        (
            Some(DemoId::Vt52),
            b"\x1bHVT52 home",
            Some(b"\x1b<\x1bc".as_slice()),
            true,
        ),
    ] {
        let (mut master, slave) = open_pty();
        let original = rustix::termios::tcgetattr(&slave).unwrap();
        assert!(original.local_modes.contains(LocalModes::ICANON));
        let mut child = spawn_with_pty(
            Command::new(env!("CARGO_BIN_EXE_selftest41"))
                .args(disposable.then_some("--disposable-terminal")),
            &slave,
        );
        let mut output = Vec::new();
        wait_for_output(&mut master, &mut output, b"\x1b[c", TIMEOUT);
        assert!(has_bytes(&output, b"\x1b[?1049h"));
        master.write_all(b"\x1b[?63;4;7c").unwrap();
        if let Some(demo) = demo {
            master.write_all(&open_demo(demo)).unwrap();
        }
        wait_for_output(&mut master, &mut output, ready, DEMO_READY_TIMEOUT);
        let raw = rustix::termios::tcgetattr(&slave).unwrap();
        assert!(!raw.local_modes.contains(LocalModes::ICANON));

        output.clear();
        rustix::process::kill_process(Pid::from_child(&child.0), Signal::TERM).unwrap();
        wait_for_output(&mut master, &mut output, b"\x1b[?1049l", TIMEOUT);
        assert!(has_bytes(&output, b"\x1b[?25h"));
        assert!(has_bytes(&output, b"\x1b[?1000l"));
        let cleanup = output
            .windows(8)
            .position(|bytes| bytes == b"\x1b[?1049l")
            .unwrap();
        if let Some(reset) = demo_reset {
            assert!(has_bytes(&output[..cleanup], reset));
        }
        assert_eq!(
            has_bytes(&output, b"\x1bc"),
            demo_reset.is_some_and(|reset| has_bytes(reset, b"\x1bc"))
        );
        assert!(child.wait().success());
        let restored = rustix::termios::tcgetattr(&slave).unwrap();
        assert_eq!(restored.local_modes, original.local_modes);
        assert_eq!(restored.input_modes, original.input_modes);
        assert_eq!(restored.output_modes, original.output_modes);
        assert_eq!(restored.control_modes, original.control_modes);
    }
}

fn open_pty() -> (File, File) {
    let master = rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    rustix::io::fcntl_setfd(&master, FdFlags::CLOEXEC).unwrap();
    rustix::pty::grantpt(&master).unwrap();
    rustix::pty::unlockpt(&master).unwrap();
    let slave = File::from(
        rustix::fs::open(
            rustix::pty::ptsname(&master, Vec::new())
                .unwrap()
                .as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap(),
    );
    rustix::termios::tcsetwinsize(
        &slave,
        Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 640,
            ws_ypixel: 384,
        },
    )
    .unwrap();
    (File::from(master), slave)
}

fn spawn_with_pty(
    command: &mut Command,
    slave: &File,
) -> TestChild {
    TestChild(
        command
            .env("TERM", "xterm-256color")
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap())
            .spawn()
            .unwrap(),
    )
}

struct TestChild(Child);

impl TestChild {
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "selftest41 did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_output(
    master: &mut File,
    output: &mut Vec<u8>,
    expected: &[u8],
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    while !has_bytes(output, expected) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec::try_from(remaining).unwrap();
        let mut fds = [PollFd::new(master, PollFlags::IN)];
        let ready =
            rustix::io::retry_on_intr(|| rustix::event::poll(&mut fds, Some(&timeout))).unwrap();
        assert!(
            ready != 0 && !remaining.is_zero(),
            "missing PTY output: {expected:?}"
        );
        let mut bytes = [0; 1024];
        let count = master.read(&mut bytes).unwrap();
        assert_ne!(count, 0);
        output.extend_from_slice(&bytes[..count]);
    }
}

fn has_bytes(
    output: &[u8],
    expected: &[u8],
) -> bool {
    output
        .windows(expected.len())
        .any(|bytes| bytes == expected)
}
