#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod windows {
    use std::ffi::OsStr;
    use std::io;
    use std::io::PipeReader;
    use std::io::Read;
    use std::io::Write;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::process::ExitStatus;
    use std::ptr;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::FILE_TYPE_UNKNOWN;
    use windows_sys::Win32::Storage::FileSystem::GetFileType;
    use windows_sys::Win32::System::Console::GetConsoleCP;
    use windows_sys::Win32::System::Console::GetStdHandle;
    use windows_sys::Win32::System::Console::STD_ERROR_HANDLE;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    use windows_sys::Win32::System::Threading::DETACHED_PROCESS;
    use windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR;
    use windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW;

    const MAX_DIAGNOSTIC_BYTES: usize = 4096;

    fn has_stderr_destination() -> bool {
        let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        !stderr.is_null()
            && stderr != INVALID_HANDLE_VALUE
            && unsafe { GetFileType(stderr) } != FILE_TYPE_UNKNOWN
    }

    fn is_non_window_invocation(first_arg: Option<&OsStr>) -> bool {
        matches!(
            first_arg.and_then(OsStr::to_str),
            Some(
                "--help"
                    | "-h"
                    | "--version"
                    | "-V"
                    | "--internal-lua-worker"
                    | "--internal-clipboard-worker"
            )
        )
    }

    fn should_show_dialog(
        has_output: bool,
        first_arg: Option<&OsStr>,
    ) -> bool {
        !has_output && !is_non_window_invocation(first_arg)
    }

    fn child_creation_flags(first_arg: Option<&OsStr>) -> u32 {
        if is_non_window_invocation(first_arg) || first_arg == Some(OsStr::new("--cmd")) {
            CREATE_NO_WINDOW
        } else {
            DETACHED_PROCESS
        }
    }

    fn available_bytes(pipe: &PipeReader) -> usize {
        let mut available = 0;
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
        if ok == 0 { 0 } else { available as usize }
    }

    fn read_diagnostic(
        pipe: &mut PipeReader,
        tail: &mut Vec<u8>,
        mut available: usize,
    ) {
        let mut buffer = [0; MAX_DIAGNOSTIC_BYTES];
        while available > 0 {
            let limit = available.min(buffer.len());
            let Ok(read) = pipe.read(&mut buffer[..limit]) else {
                break;
            };
            if read == 0 {
                break;
            }
            let discard = (tail.len() + read).saturating_sub(MAX_DIAGNOSTIC_BYTES);
            tail.drain(..discard);
            tail.extend_from_slice(&buffer[..read]);
            available -= read;
        }
    }

    fn run_desktop(mut command: Command) -> io::Result<(ExitStatus, Vec<u8>)> {
        let (mut reader, writer) = io::pipe()?;
        let mut child = command.stderr(writer).spawn()?;
        drop(command);
        let mut tail = Vec::new();
        loop {
            let status = child.try_wait()?;
            let available = available_bytes(&reader);
            read_diagnostic(&mut reader, &mut tail, available);
            if let Some(status) = status {
                return Ok((status, tail));
            }
            if available == 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn child_failure_message(
        status: ExitStatus,
        stderr: &[u8],
    ) -> Option<String> {
        if status.success() {
            return None;
        }
        let detail: String = String::from_utf8_lossy(stderr)
            .chars()
            .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
            .collect();
        let detail = detail.trim();
        if detail.is_empty() {
            return None;
        }
        Some(format!(
            "term41.exe exited with an error.\n\n{detail}\n\nFor more information, run term41.exe \
             from a terminal."
        ))
    }

    fn report(
        message: &str,
        dialog: bool,
    ) {
        if !dialog {
            let _ = writeln!(io::stderr().lock(), "{message}");
            return;
        }
        let message: Vec<u16> = message.encode_utf16().chain([0]).collect();
        let title: Vec<u16> = "term41".encode_utf16().chain([0]).collect();
        unsafe {
            MessageBoxW(
                ptr::null_mut(),
                message.as_ptr(),
                title.as_ptr(),
                MB_ICONERROR,
            )
        };
    }

    pub(super) fn run() -> i32 {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        let has_output = has_stderr_destination() || unsafe { GetConsoleCP() } != 0;
        let first_arg = args.first().map(|arg| arg.as_os_str());
        let dialog = should_show_dialog(has_output, first_arg);
        let flags = child_creation_flags(first_arg);
        let result = std::env::current_exe().and_then(|launcher| {
            let mut command = Command::new(launcher.with_file_name("term41.exe"));
            command.args(args).creation_flags(flags);
            if dialog {
                run_desktop(command)
            } else {
                command.status().map(|status| (status, Vec::new()))
            }
        });
        match result {
            Ok((status, stderr)) => {
                if dialog && let Some(message) = child_failure_message(status, &stderr) {
                    report(&message, true);
                }
                status.code().unwrap_or(1)
            }
            Err(error) => {
                report(
                    &format!(
                        "Could not start term41.exe next to the desktop launcher: {error}\n\nKeep \
                         both executables in the same directory, or reinstall term41."
                    ),
                    dialog,
                );
                1
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::os::windows::process::ExitStatusExt;

        use super::*;

        #[test]
        fn dialogs_are_reserved_for_gui_launches_without_an_output_destination() {
            assert!(should_show_dialog(false, None));
            assert!(should_show_dialog(
                false,
                Some(OsStr::new("powershell.exe"))
            ));
            assert!(!should_show_dialog(true, None));
            assert!(should_show_dialog(false, Some(OsStr::new("--cmd"))));
            for arg in [
                "--help",
                "-h",
                "--version",
                "-V",
                "--internal-lua-worker",
                "--internal-clipboard-worker",
            ] {
                assert!(!should_show_dialog(false, Some(OsStr::new(arg))));
            }
        }

        #[test]
        fn only_broker_eligible_window_launches_are_detached() {
            assert_eq!(child_creation_flags(None), DETACHED_PROCESS);
            assert_eq!(
                child_creation_flags(Some(OsStr::new("--"))),
                DETACHED_PROCESS
            );
            for arg in [
                "--help",
                "-h",
                "--version",
                "-V",
                "--internal-lua-worker",
                "--internal-clipboard-worker",
                "--cmd",
            ] {
                assert_eq!(
                    child_creation_flags(Some(OsStr::new(arg))),
                    CREATE_NO_WINDOW
                );
            }
        }

        #[test]
        fn only_failed_children_with_diagnostics_get_a_message() {
            let failed = ExitStatus::from_raw(37);
            assert!(child_failure_message(ExitStatus::from_raw(0), b"a warning").is_none());
            assert!(child_failure_message(failed, b" \0\n").is_none());
            let message =
                child_failure_message(failed, b"Could not open PTY: access denied\0").unwrap();
            assert!(message.contains("Could not open PTY: access denied"));
            assert!(message.contains("run term41.exe from a terminal"));
            assert!(!message.contains('\0'));
        }

        #[test]
        fn a_failed_software_restore_has_a_dialog_but_a_plain_nonzero_exit_does_not() {
            let failed = ExitStatus::from_raw(1);
            assert!(child_failure_message(failed, b"").is_none());
            let message = child_failure_message(
                failed,
                b"term41: window failed: software: cannot restore a drawing surface\n",
            )
            .unwrap();
            assert!(message.contains("software: cannot restore a drawing surface"));
        }

        #[test]
        fn capture_drains_live_child_output_and_stops_after_exit() {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "windows::tests::noisy_child", "--nocapture"])
                .env("TERM41_TEST_LAUNCHER_CHILD", "1")
                .stdout(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let (status, tail) = run_desktop(command).unwrap();
            assert_eq!(status.code(), Some(37));
            assert_eq!(tail.len(), MAX_DIAGNOSTIC_BYTES);
            assert!(tail.ends_with(b"Could not open PTY\n"));
        }

        #[test]
        fn noisy_child() {
            if std::env::var_os("TERM41_TEST_LAUNCHER_CHILD").is_some() {
                io::stderr().write_all(&vec![b'x'; 1024 * 1024]).unwrap();
                io::stderr().write_all(b"Could not open PTY\n").unwrap();
                std::process::exit(37);
            }
        }

        #[test]
        fn diagnostic_read_does_not_wait_for_other_writers_to_close() {
            let (mut reader, mut writer) = io::pipe().unwrap();
            writer.write_all(b"startup diagnostic").unwrap();
            let available = available_bytes(&reader);
            let mut tail = Vec::new();
            read_diagnostic(&mut reader, &mut tail, available);
            assert_eq!(tail, b"startup diagnostic");
            assert_eq!(available_bytes(&reader), 0);
            drop(writer);
        }
    }
}

#[cfg(windows)]
fn main() {
    std::process::exit(windows::run());
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("term41-desktop is only available on Windows; use term41 instead.");
    std::process::ExitCode::FAILURE
}
