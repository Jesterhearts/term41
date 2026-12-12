#![cfg(all(windows, feature = "windows-desktop-launcher"))]

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::process::Command;
use std::process::Stdio;

use windows_sys::Win32::System::Console::GetConsoleProcessList;
use windows_sys::Win32::System::Console::GetConsoleWindow;

const CLI: &str = env!("CARGO_BIN_EXE_term41");
const DESKTOP: &str = env!("CARGO_BIN_EXE_term41-desktop");
const PROBE: &str = "TERM41_DESKTOP_LAUNCH_PROBE";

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

    let mut child = Command::new(launcher)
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"redirected input")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(37), "{stdout}\n{stderr}");
    assert!(stdout.contains("desktop probe stdout"), "{stdout}");
    assert!(stderr.contains("desktop probe stderr"), "{stderr}");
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
