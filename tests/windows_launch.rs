#![cfg(all(windows, feature = "windows-desktop-launcher"))]

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::PipeReader;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::process::Command;
use std::process::Output;
use std::ptr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Console::GetConsoleProcessList;
use windows_sys::Win32::System::Console::GetConsoleWindow;
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

const CLI: &str = env!("CARGO_BIN_EXE_term41");
const DESKTOP: &str = env!("CARGO_BIN_EXE_term41-desktop");
const PROBE: &str = "TERM41_DESKTOP_LAUNCH_PROBE";
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);

fn read_available(
    pipe: &mut PipeReader,
    bytes: &mut Vec<u8>,
) -> io::Result<()> {
    let mut available = 0;
    // The capture owns the sole reader, so another reader cannot consume the
    // bytes PeekNamedPipe reports before the bounded read.
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &mut available,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
            Ok(())
        } else {
            Err(error)
        };
    }
    pipe.take(u64::from(available)).read_to_end(bytes)?;
    Ok(())
}

fn capture_output(
    mut child: Child,
    mut stdout_pipe: PipeReader,
    mut stderr_pipe: PipeReader,
) -> Result<Output, String> {
    let deadline = Instant::now() + LAUNCH_TIMEOUT;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let result = (|| {
        loop {
            let status = child.try_wait()?;
            read_available(&mut stdout_pipe, &mut stdout)?;
            read_available(&mut stderr_pipe, &mut stderr)?;
            // Once the launcher exits, take the output already queued. A
            // descendant that inherited either writer need not close it.
            if let Some(status) = status {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "process still running",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    match result {
        Ok(status) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        Err(error) => {
            let cleanup = child.kill().and_then(|()| {
                // A process handle remains valid for this bounded wait.
                if unsafe { WaitForSingleObject(child.as_raw_handle(), 5000) } == WAIT_OBJECT_0 {
                    Ok(())
                } else {
                    Err(io::Error::other("could not confirm process termination"))
                }
            });
            Err(format!(
                "launch capture failed for PID {} (timeout {LAUNCH_TIMEOUT:?}): {error}; \
                 termination: {cleanup:?}\nstdout:\n{}\nstderr:\n{}",
                child.id(),
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr),
            ))
        }
    }
}

fn pe_subsystem(executable: &str) -> u16 {
    let image = fs::read(executable).unwrap();
    assert_eq!(&image[..2], b"MZ");
    let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&image[pe..pe + 4], b"PE\0\0");
    let field = pe + 24 + 68;
    u16::from_le_bytes(image[field..field + 2].try_into().unwrap())
}

#[test]
fn console_and_desktop_executables_have_distinct_pe_subsystems() {
    assert_eq!(pe_subsystem(CLI), 3);
    assert_eq!(pe_subsystem(DESKTOP), 2);
}

#[test]
fn cli_reports_help_version_and_errors_with_redirected_streams() {
    for (arg, expected) in [("--help", "Usage: term41"), ("--version", "term41 ")] {
        let output = Command::new(CLI).arg(arg).output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&output.stdout).starts_with(expected));
        assert!(output.stderr.is_empty());
    }

    let output = Command::new(CLI).arg("--cmd").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--cmd requires exactly one"));
}

#[test]
fn desktop_launch_passes_through_cli_help_version_and_usage_errors() {
    for arg in ["--help", "--version", "--cmd"] {
        let cli = Command::new(CLI).arg(arg).output().unwrap();
        let desktop = Command::new(DESKTOP).arg(arg).output().unwrap();
        assert_eq!(desktop.status.code(), cli.status.code());
        assert_eq!(desktop.stdout, cli.stdout);
        assert_eq!(desktop.stderr, cli.stderr);
    }
}

#[test]
fn desktop_launch_reports_a_missing_sibling_to_redirected_stderr() {
    let installation = tempfile::tempdir().unwrap();
    let launcher = installation.path().join("term41-desktop.exe");
    fs::copy(DESKTOP, &launcher).unwrap();
    let error_log = tempfile::tempfile().unwrap();
    let status = Command::new(launcher)
        .stderr(error_log.try_clone().unwrap())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    let mut error_log = error_log;
    error_log.rewind().unwrap();
    let mut error = String::new();
    error_log.read_to_string(&mut error).unwrap();
    assert!(error.contains("Could not start term41.exe next to the desktop launcher"));
    assert!(error.contains("Keep both executables in the same directory"));
}

#[test]
fn desktop_launch_preserves_arguments_directory_and_redirected_streams_without_a_console_window() {
    let installation = tempfile::Builder::new()
        .prefix("term41 test ")
        .tempdir()
        .unwrap();
    let working_dir = installation.path().join("working dir");
    fs::create_dir(&working_dir).unwrap();
    fs::write(working_dir.join("launch-marker"), b"desktop cwd").unwrap();
    let launcher = installation.path().join("term41-desktop.exe");
    fs::copy(DESKTOP, &launcher).unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        installation.path().join("term41.exe"),
    )
    .unwrap();

    let (stdin, mut input) = io::pipe().unwrap();
    input.write_all(b"redirected input").unwrap();
    drop(input);
    let (stdout, stdout_writer) = io::pipe().unwrap();
    let (stderr, stderr_writer) = io::pipe().unwrap();
    let child = Command::new(launcher)
        .args([
            "--exact",
            "desktop_probe",
            "--nocapture",
            "--",
            "",
            "two words",
            "a\"b",
            "& echo literal | %PATH%",
        ])
        .env(PROBE, "1")
        .current_dir(working_dir)
        .stdin(stdin)
        .stdout(stdout_writer)
        .stderr(stderr_writer)
        .spawn()
        .unwrap();
    let output = capture_output(child, stdout, stderr).unwrap_or_else(|error| panic!("{error}"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(37), "{stdout}\n{stderr}");
    assert!(stdout.contains("desktop probe stdout"), "{stdout}");
    assert!(stderr.contains("desktop probe stderr"), "{stderr}");
}

#[test]
fn capture_finishes_while_another_writer_holds_stdout_open() {
    let (stdout, writer) = io::pipe().unwrap();
    let (stderr, stderr_writer) = io::pipe().unwrap();
    let child = Command::new(DESKTOP)
        .arg("--version")
        .stdout(writer.try_clone().unwrap())
        .stderr(stderr_writer)
        .spawn()
        .unwrap();
    let (finished, waiting) = mpsc::channel();
    let holder = thread::spawn(move || {
        // Release the writer even if capture regresses to waiting for EOF.
        let captured_before_eof = waiting.recv_timeout(LAUNCH_TIMEOUT).is_ok();
        drop(writer);
        captured_before_eof
    });
    let output = capture_output(child, stdout, stderr);
    let _ = finished.send(());
    let captured_before_eof = holder.join().unwrap();
    let output = output.unwrap_or_else(|error| panic!("{error}"));
    assert!(captured_before_eof, "capture waited for stdout EOF");
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("term41 "));
    assert!(output.stderr.is_empty());
}

#[test]
fn desktop_probe() {
    if std::env::var_os(PROBE).is_none() {
        return;
    }
    assert!(unsafe { GetConsoleWindow() }.is_null());
    let mut pid = 0;
    assert_eq!(unsafe { GetConsoleProcessList(&mut pid, 1) }, 0);
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    assert_eq!(
        args[4..],
        ["", "two words", "a\"b", "& echo literal | %PATH%"].map(OsStr::new)
    );
    assert_eq!(fs::read("launch-marker").unwrap(), b"desktop cwd");
    let mut stdin = Vec::new();
    std::io::stdin().read_to_end(&mut stdin).unwrap();
    assert_eq!(stdin, b"redirected input");
    writeln!(std::io::stdout(), "desktop probe stdout").unwrap();
    writeln!(std::io::stderr(), "desktop probe stderr").unwrap();
    std::process::exit(37);
}
