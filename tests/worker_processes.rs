use std::cell::RefCell;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use config41::ScriptPermissions;

// Exercise the same supervisor used by the application against the built
// binary.
#[allow(dead_code, unused_imports)]
#[path = "../src/scripting.rs"]
mod scripting;

const TERM41: &str = env!("CARGO_BIN_EXE_term41");

fn supervise(
    executable: &Path,
    script: &Path,
    permissions: ScriptPermissions,
    updates: &mpsc::Receiver<scripting::ScriptInput>,
    report: &impl Fn(scripting::ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
    scripting::worker::supervise(
        executable,
        script,
        fs::read_to_string(script).unwrap_or_default(),
        permissions,
        updates,
        report,
        input_consumed,
    )
}

struct WorkerDir(PathBuf);

impl WorkerDir {
    fn new() -> Self {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let path =
            std::env::temp_dir().join(format!("term41-worker-{:016x}", u64::from_ne_bytes(random)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for WorkerDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn lua_worker_handles_input_and_reports_output_over_its_pipes() {
    let dir = WorkerDir::new();
    let script = dir.0.join("test.lua");
    fs::write(
        &script,
        b"
        local terminal = require('terminal')
        function update()
            terminal.set_current_tab_title(terminal.current_tab_title())
        end
    ",
    )
    .unwrap();
    let (send, updates) = mpsc::channel();
    send.send(scripting::ScriptInput {
        tab_title: Some("pipe round trip".to_owned()),
        ..Default::default()
    })
    .unwrap();
    let (report, reports) = mpsc::sync_channel(1);
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            supervise(
                Path::new(TERM41),
                &script,
                ScriptPermissions::default(),
                &updates,
                &|output| {
                    let _ = report.try_send(output);
                },
                &|| {},
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut last = None;
        while std::time::Instant::now() < deadline
            && let Ok(output) =
                reports.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        {
            let done = output.title.as_deref() == Some("pipe round trip") || output.error.is_some();
            last = Some(output);
            if done {
                break;
            }
        }
        drop(send);
        worker.join().unwrap().unwrap();
        assert_eq!(
            last.as_ref().and_then(|output| output.title.as_deref()),
            Some("pipe round trip"),
            "{last:?}"
        );
    });
}

#[cfg(windows)]
#[test]
fn lua_windows_shell_command_preserves_quoted_paths() {
    let dir = WorkerDir::new();
    let script = dir.0.join("test.lua");
    let input = dir.0.join("source file.txt");
    let output = dir.0.join("copied file.txt");
    fs::write(&input, b"quoted path").unwrap();
    fs::write(
        &script,
        format!(
            "assert(os.execute([=[type \"{}\" > \"{}\"]=]))",
            input.display(),
            output.display()
        ),
    )
    .unwrap();
    let (send, updates) = mpsc::channel();
    send.send(scripting::ScriptInput::default()).unwrap();
    let send = RefCell::new(Some(send));
    supervise(
        Path::new(TERM41),
        &script,
        ScriptPermissions {
            shell: true,
            ..Default::default()
        },
        &updates,
        &|report| {
            assert_eq!(report.error, None);
            send.borrow_mut().take();
        },
        &|| {},
    )
    .unwrap();
    assert_eq!(fs::read(output).unwrap(), b"quoted path");
}

#[cfg(unix)]
#[test]
fn lua_worker_rejects_a_broken_input_frame() {
    use std::os::unix::process::CommandExt;

    let dir = WorkerDir::new();
    let mut worker = Command::new(TERM41)
        .args(["--internal-lua-worker", "inline.lua", "0"])
        .current_dir(&dir.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut input = worker.stdin.take().unwrap();
    input.write_all(&0_u32.to_le_bytes()).unwrap();
    input.write_all(b"{broken}\n").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while worker.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = worker.kill();
            let _ = worker.wait();
            panic!("Lua worker did not exit after receiving a malformed frame");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = worker.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn lua_top_level_sees_the_first_real_tab_snapshot() {
    let dir = WorkerDir::new();
    let script = dir.0.join("test.lua");
    for suffix in ["", "function update() end"] {
        fs::write(
            &script,
            format!(
                "local t = require('terminal'); \
                 t.set_current_tab_title(tostring(t.active_tab_index())); {suffix}"
            ),
        )
        .unwrap();
        let (send, updates) = mpsc::channel();
        send.send(scripting::ScriptInput {
            active_tab_index: 2,
            tab_count: 3,
            ..Default::default()
        })
        .unwrap();
        let send = RefCell::new(Some(send));
        supervise(
            Path::new(TERM41),
            &script,
            ScriptPermissions::default(),
            &updates,
            &|output| {
                assert_eq!(output.error, None);
                assert_eq!(output.title.as_deref(), Some("2"));
                send.borrow_mut().take();
            },
            &|| {},
        )
        .unwrap();
        assert!(send.into_inner().is_none());
    }
}

#[test]
fn lua_execution_budget_starts_with_the_first_snapshot() {
    let dir = WorkerDir::new();
    let script = dir.0.join("late.lua");
    fs::write(&script, b"require('terminal').set_status_text('ready')").unwrap();
    let (send, updates) = mpsc::channel();
    let (reported, result) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        supervise(
            Path::new(TERM41),
            &script,
            ScriptPermissions::default(),
            &updates,
            &|output| {
                if output.status_text == Some(scripting::StatusText::Replace("ready".into())) {
                    let _ = reported.send(());
                }
            },
            &|| {},
        )
    });
    std::thread::sleep(Duration::from_millis(3200));
    send.send(scripting::ScriptInput::default()).unwrap();
    result.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(send);
    worker.join().unwrap().unwrap();
}

#[cfg(unix)]
#[test]
fn lua_supervisor_reports_worker_exit_without_a_final_message() {
    let (_send, updates) = mpsc::channel();
    let error = supervise(
        Path::new("/bin/false"),
        Path::new("unused.lua"),
        ScriptPermissions::default(),
        &updates,
        &|_| panic!("unexpected reply"),
        &|| {},
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

#[test]
fn lua_worker_runs_the_discovered_source_even_if_the_file_changes() {
    let dir = WorkerDir::new();
    let script = dir.0.join("changed.lua");
    let source = "require('terminal').set_current_tab_title('discovered')".to_owned();
    fs::write(&script, "error('different source')").unwrap();
    let (send, updates) = mpsc::channel();
    send.send(scripting::ScriptInput::default()).unwrap();
    let send = RefCell::new(Some(send));
    scripting::worker::supervise(
        Path::new(TERM41),
        &script,
        source,
        ScriptPermissions::default(),
        &updates,
        &|output| {
            assert_eq!(output.title.as_deref(), Some("discovered"));
            send.borrow_mut().take();
        },
        &|| {},
    )
    .unwrap();
    assert!(send.into_inner().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn disconnected_lua_owner_stops_a_blocked_shell_command() {
    use std::os::unix::process::CommandExt;
    use std::time::Instant;

    let dir = WorkerDir::new();
    let pid_file = dir.0.join("command.pid");
    let source = format!(
        "os.execute([=[sleep 30 & echo $! > '{}'; wait]=])",
        pid_file.display()
    );
    let mut worker = Command::new(TERM41)
        .arg("--internal-lua-worker")
        .arg(dir.0.join("inline.lua"))
        .arg("2")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut input = worker.stdin.take().unwrap();
    input
        .write_all(&(source.len() as u32).to_le_bytes())
        .unwrap();
    input.write_all(source.as_bytes()).unwrap();
    serde_json::to_writer(&mut input, &scripting::ScriptInput::default()).unwrap();
    input.write_all(b"\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let shell = loop {
        if let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            break Some(pid);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(3);
    let disconnected = loop {
        if worker.try_wait().unwrap().is_some() {
            break true;
        }
        if Instant::now() >= deadline {
            let _ = rustix::process::kill_process_group(
                rustix::process::Pid::from_child(&worker),
                rustix::process::Signal::KILL,
            );
            worker.wait().unwrap();
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(disconnected, "worker did not stop after owner disconnect");
    assert_shell_stopped(shell.expect("shell command did not start"));
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn lua_timeout_terminates_the_workers_running_shell_command() {
    let dir = WorkerDir::new();
    let script = dir.0.join("test.lua");
    let pid_file = dir.0.join("command.pid");
    #[cfg(target_os = "linux")]
    let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
    #[cfg(windows)]
    let command = format!(
        "powershell.exe -NoProfile -Command \"[IO.File]::WriteAllText('{}',[string]$PID); \
         Start-Sleep -Seconds 30\"",
        pid_file.display().to_string().replace('\'', "''"),
    );
    fs::write(&script, format!("os.execute([=[{command}]=])")).unwrap();
    let (send, updates) = mpsc::channel();
    send.send(scripting::ScriptInput::default()).unwrap();
    let error = supervise(
        Path::new(TERM41),
        &script,
        ScriptPermissions {
            shell: true,
            ..Default::default()
        },
        &updates,
        &|output| panic!("shell exited early: {output:?}"),
        &|| {},
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    let pid = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_shell_stopped(pid);
}

#[cfg(target_os = "linux")]
fn assert_shell_stopped(pid: u32) {
    let stat_path = format!("/proc/{pid}/stat");
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        match fs::read_to_string(&stat_path) {
            Ok(stat)
                if stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, state)| state.starts_with('Z')) =>
            {
                return;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            result => assert!(
                std::time::Instant::now() < deadline,
                "shell command still running: {result:?}"
            ),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(windows)]
fn assert_shell_stopped(pid: u32) {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::io::OwnedHandle;

    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::OpenProcess;
    use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // SAFETY: Open a non-inheritable handle with only wait permission.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(ERROR_INVALID_PARAMETER as i32)
        );
        return;
    }
    // SAFETY: OpenProcess returned an owned handle that stays live for the
    // wait.
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    assert_eq!(
        unsafe { WaitForSingleObject(process.as_raw_handle(), 1000) },
        WAIT_OBJECT_0
    );
}

#[test]
#[ignore = "requires a system clipboard session"]
fn clipboard_worker_answers_ping_and_exits_on_input_close() {
    let mut worker = Command::new(TERM41)
        .arg("--internal-clipboard-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = worker.stdin.take().unwrap();
    let mut output = worker.stdout.take().unwrap();
    let (send, response) = mpsc::channel();
    let (release, keep_open) = mpsc::channel::<()>();
    let transport = std::thread::spawn(move || {
        let mut reply = [0; 5];
        let result = input
            .write_all(&[1, 0, 0, 0, 0])
            .and_then(|()| output.read_exact(&mut reply));
        let _ = send.send(result.map(|()| reply));
        let _ = keep_open.recv();
        drop(input);
    });
    let response = response.recv_timeout(Duration::from_secs(5));
    #[cfg(target_os = "linux")]
    let address_space_limit = fs::read_to_string(format!("/proc/{}/limits", worker.id()))
        .ok()
        .and_then(|limits| {
            limits.lines().find_map(|line| {
                line.strip_prefix("Max address space")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        });
    drop(release);
    if !matches!(&response, Ok(Ok(_))) {
        let _ = worker.kill();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = worker.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = worker.kill();
            let _ = worker.wait();
            panic!("clipboard worker did not exit after its input closed");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    transport.join().unwrap();
    assert_eq!(response.unwrap().unwrap(), [1, 0, 0, 0, 0]);
    assert!(status.success());
    #[cfg(target_os = "linux")]
    assert!(address_space_limit.is_some_and(|limit| limit <= 768 * 1024 * 1024));
}

#[cfg(target_os = "linux")]
#[test]
fn clipboard_worker_exits_when_the_system_clipboard_is_unavailable() {
    let mut worker = Command::new(TERM41)
        .arg("--internal-clipboard-worker")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while worker.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = worker.kill();
            let _ = worker.wait();
            panic!("clipboard backend did not report startup failure");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = worker.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty(), "expected a backend diagnostic");
}
