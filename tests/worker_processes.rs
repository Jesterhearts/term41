use std::cell::RefCell;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use config41::ScriptPermissions;
use term41::scripting;
use tokio::sync::mpsc as script_channel;

const TERM41: &str = env!("CARGO_BIN_EXE_term41");

fn supervise(
    executable: &Path,
    script: &Path,
    permissions: ScriptPermissions,
    updates: script_channel::Receiver<scripting::ScriptInput>,
    report: &impl Fn(scripting::ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
    scripting::supervise_script_worker(
        executable,
        script,
        fs::read_to_string(script).unwrap_or_default(),
        permissions,
        updates,
        report,
        input_consumed,
    )
}

#[test]
fn lua_worker_handles_input_and_reports_output_over_its_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("test.lua");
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
    let (send, updates) = script_channel::channel(1);
    send.try_send(scripting::ScriptInput {
        tab_title: Some("pipe round trip".to_owned()),
        ..Default::default()
    })
    .unwrap();
    let (report, reports) = mpsc::channel();
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            supervise(
                Path::new(TERM41),
                &script,
                ScriptPermissions::default(),
                updates,
                &|output| {
                    let _ = report.send(output);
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
        let output = last.expect("Lua worker did not report an update");
        assert_eq!(output.error, None);
        assert_eq!(output.title.as_deref(), Some("pipe round trip"));
    });
}

#[cfg(windows)]
#[test]
fn lua_windows_shell_command_preserves_quoted_paths() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("test.lua");
    let input = dir.path().join("source file.txt");
    let output = dir.path().join("copied file.txt");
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
    let (send, updates) = script_channel::channel(1);
    send.try_send(scripting::ScriptInput::default()).unwrap();
    let send = RefCell::new(Some(send));
    supervise(
        Path::new(TERM41),
        &script,
        ScriptPermissions {
            shell: true,
            ..Default::default()
        },
        updates,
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
    use std::io::BufRead;
    use std::io::BufReader;
    use std::os::unix::process::CommandExt;
    use std::thread;
    use std::time::Instant;

    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(TERM41);
    utils41::scrub_allocator_env(&mut command);
    let mut worker = command
        .args(["--internal-lua-worker", "inline.lua", "0"])
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut input = worker.stdin.take().unwrap();

    let (send, ready) = mpsc::channel();
    let output = worker.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut output = BufReader::new(output);
        let mut first = String::new();
        let _ = send.send(output.read_line(&mut first).map(|_| first));
        let mut remaining = String::new();
        output.read_to_string(&mut remaining).map(|_| remaining)
    });

    let mut exercise = || -> Result<_, Box<dyn std::error::Error>> {
        let source =
            b"local t = require('terminal'); t.set_current_tab_title(t.current_tab_title())";
        input.write_all(&(source.len() as u32).to_le_bytes())?;
        input.write_all(source)?;
        serde_json::to_writer(
            &mut input,
            &scripting::ScriptInput {
                tab_title: Some("ready".to_owned()),
                ..Default::default()
            },
        )?;
        input.write_all(b"\n")?;
        let first = ready.recv_timeout(Duration::from_secs(5))??;
        let reply: scripting::ScriptOutput = serde_json::from_str(&first)?;
        if reply.title.as_deref() != Some("ready") || reply.error.is_some() {
            return Err(format!("unexpected Lua worker readiness reply: {reply:?}").into());
        }

        input.write_all(b"{broken}\n")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = worker.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err("Lua worker did not exit after receiving a malformed frame".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    };
    let status = exercise();
    if status.is_err() {
        let _ = worker.kill();
        let _ = worker.wait();
    }
    // Closing stdin before the exit would let the owner watcher kill the
    // worker.
    drop(input);
    let remaining = reader.join().unwrap().unwrap();
    assert_eq!(
        status.expect("Lua worker frame test failed").code(),
        Some(1),
        "{remaining:?}"
    );
    for line in remaining.lines() {
        // A periodic update may have already been written. No completion frame
        // is expected.
        let reply: scripting::ScriptOutput = serde_json::from_str(line).expect(line);
        assert_eq!(reply.title.as_deref(), Some("ready"), "{reply:?}");
        assert_eq!(reply.error, None);
    }
}

#[test]
fn lua_top_level_sees_the_first_real_tab_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("test.lua");
    for suffix in ["", "function update() end"] {
        fs::write(
            &script,
            format!(
                "local t = require('terminal'); \
                 t.set_current_tab_title(tostring(t.active_tab_index())); {suffix}"
            ),
        )
        .unwrap();
        let (send, updates) = script_channel::channel(1);
        send.try_send(scripting::ScriptInput {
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
            updates,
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

#[cfg(unix)]
#[test]
fn lua_supervisor_reports_worker_exit_without_a_final_message() {
    let (_send, updates) = script_channel::channel(1);
    let error = supervise(
        Path::new("/bin/false"),
        Path::new("unused.lua"),
        ScriptPermissions::default(),
        updates,
        &|_| panic!("unexpected reply"),
        &|| {},
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

#[test]
fn lua_worker_runs_the_discovered_source_even_if_the_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("changed.lua");
    let source = "require('terminal').set_current_tab_title('discovered')".to_owned();
    fs::write(&script, "error('different source')").unwrap();
    let (send, updates) = script_channel::channel(1);
    send.try_send(scripting::ScriptInput::default()).unwrap();
    let send = RefCell::new(Some(send));
    scripting::supervise_script_worker(
        Path::new(TERM41),
        &script,
        source,
        ScriptPermissions::default(),
        updates,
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

    let dir = tempfile::Builder::new()
        .prefix("lua's worker ")
        .tempdir()
        .unwrap();
    let pid_file = dir.path().join("command.pid");
    let source = blocked_linux_shell_script(&pid_file);
    let mut command = Command::new(TERM41);
    utils41::scrub_allocator_env(&mut command);
    let mut worker = command
        .arg("--internal-lua-worker")
        .arg(dir.path().join("inline.lua"))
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
    #[cfg(target_os = "linux")]
    let dir = tempfile::Builder::new()
        .prefix("lua's worker ")
        .tempdir()
        .unwrap();
    #[cfg(windows)]
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("test.lua");
    let pid_file = dir.path().join("command.pid");
    #[cfg(target_os = "linux")]
    let source = blocked_linux_shell_script(&pid_file);
    #[cfg(windows)]
    let source = format!(
        "os.execute([=[powershell.exe -NoProfile -Command \
         \"[IO.File]::WriteAllText('{}',[string]$PID); Start-Sleep -Seconds 30\"]=])",
        pid_file.display().to_string().replace('\'', "''"),
    );
    fs::write(&script, source).unwrap();
    let (send, updates) = script_channel::channel(1);
    send.try_send(scripting::ScriptInput::default()).unwrap();
    let error = supervise(
        Path::new(TERM41),
        &script,
        ScriptPermissions {
            shell: true,
            ..Default::default()
        },
        updates,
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
fn blocked_linux_shell_script(pid_file: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;

    let mut command = b"sleep 30 & echo $! > '".to_vec();
    let path = pid_file.as_os_str().as_bytes();
    for (index, part) in path.split(|&byte| byte == b'\'').enumerate() {
        if index != 0 {
            command.extend_from_slice(b"'\\''");
        }
        command.extend_from_slice(part);
    }
    command.extend_from_slice(b"'; wait");
    // Lua needs its own quoting after the shell path is quoted.
    let literal: String = command
        .into_iter()
        .flat_map(std::ascii::escape_default)
        .map(char::from)
        .collect();
    format!("os.execute(\"{literal}\")")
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
    let mut worker = spawn_clipboard_worker().unwrap();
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

fn spawn_clipboard_worker() -> io::Result<std::process::Child> {
    let mut command = Command::new(TERM41);
    command.arg("--internal-clipboard-worker");
    clip41::prepare_platform_worker_environment(&mut command);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "writes to the native clipboard; requires an isolated Xvfb session"]
fn clipboard_shutdown_releases_x11_backend_before_acknowledgement() {
    assert_x11_clipboard_shutdown(None);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "writes to the native clipboard; requires an isolated Xvfb session"]
fn clipboard_shutdown_releases_mixed_x11_backend_before_acknowledgement() {
    assert_x11_clipboard_shutdown(Some(&[0, 10, 255]));
}

#[cfg(target_os = "linux")]
fn assert_x11_clipboard_shutdown(custom_bytes: Option<&[u8]>) {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::time::Instant;

    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::*;

    assert_eq!(
        std::env::var("TERM41_TEST_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1"),
        "use the isolated Xvfb CI session for this test"
    );
    let (x11, screen) = x11rb::connect(None).unwrap();
    let atom = |name| x11.intern_atom(false, name).unwrap().reply().unwrap().atom;
    let clipboard = atom(b"CLIPBOARD");
    let clipboard_manager = atom(b"CLIPBOARD_MANAGER");
    let save_targets = atom(b"SAVE_TARGETS");
    let utf8 = atom(b"UTF8_STRING");
    let custom_mime = "application/term41-test";
    let custom = atom(custom_mime.as_bytes());
    let saved_data = atom(b"TERM41_TEST_SAVED_DATA");
    let manager = x11.generate_id().unwrap();
    x11.create_window(
        0,
        manager,
        x11.setup().roots[screen].root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap()
    .check()
    .unwrap();
    x11.set_selection_owner(manager, clipboard_manager, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();

    let (output, mut worker_output) = UnixStream::pair().unwrap();
    output
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut worker_command = Command::new(TERM41);
    worker_command.arg("--internal-clipboard-worker");
    clip41::prepare_platform_worker_environment(&mut worker_command);
    let mut worker = worker_command
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(worker_output.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let mut pipes = (worker.stdin.take().unwrap(), output);
    let mut exercise = || -> Result<(), Box<dyn std::error::Error>> {
        const SHUTDOWN: u8 = 4;
        const ACK: [u8; 5] = [1, 0, 0, 0, 0];
        let text = b"save this text before acknowledging shutdown";
        let write = if let Some(bytes) = custom_bytes {
            // FORMATS, CLIPBOARD, WRITE followed by MIME parts.
            let mut write = vec![5, 0, 2];
            for (name, bytes) in [("text/plain", text.as_slice()), (custom_mime, bytes)] {
                write.extend_from_slice(name.as_bytes());
                write.push(0);
                write.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                write.extend_from_slice(bytes);
            }
            write
        } else {
            let mut write = vec![2, 0];
            write.extend_from_slice(text);
            write
        };
        if clipboard_exchange(&mut pipes, &write)? != [0] {
            return Err("worker did not write to the X11 clipboard".into());
        }
        let owner = x11.get_selection_owner(clipboard)?.reply()?.owner;
        // Block the worker's acknowledgement until we can check ownership.
        // Otherwise process exit could release the selection and hide a bug.
        let fill = fill_clipboard_output(&mut worker_output)?;
        let (input, output) = &mut pipes;
        input.write_all(&[1, 0, 0, 0, SHUTDOWN])?;

        let Event::SelectionRequest(save) = next_clipboard_event(&x11)? else {
            return Err("clipboard manager did not receive a handoff request".into());
        };
        if (save.selection, save.target, save.requestor) != (clipboard_manager, save_targets, owner)
        {
            return Err("unexpected X11 clipboard handoff request".into());
        }

        let targets = [(utf8, text.as_slice())]
            .into_iter()
            .chain(custom_bytes.map(|bytes| (custom, bytes)));
        for (target, expected) in targets {
            x11.convert_selection(manager, clipboard, target, saved_data, save.time)?;
            x11.flush()?;
            let Event::SelectionNotify(saved) = next_clipboard_event(&x11)? else {
                return Err("worker did not answer the clipboard manager's read".into());
            };
            if saved.target != target
                || saved.property != saved_data
                || x11
                    .get_property(true, manager, saved_data, target, 0, 64)?
                    .reply()?
                    .value
                    != expected
            {
                return Err("clipboard handoff did not transfer the written data".into());
            }
        }
        x11.send_event(
            false,
            save.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: save.time,
                requestor: save.requestor,
                selection: save.selection,
                target: save.target,
                property: save.property,
            },
        )?;
        x11.flush()?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while x11.get_selection_owner(clipboard)?.reply()?.owner == owner {
            if Instant::now() >= deadline {
                return Err("worker still owns the clipboard while acknowledging shutdown".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if worker.try_wait()?.is_some() {
            return Err("worker exited with its acknowledgement blocked".into());
        }
        let mut filler = vec![0; fill];
        output.read_exact(&mut filler)?;
        if filler.iter().any(|&byte| byte != b'x') {
            return Err("shutdown acknowledgement arrived inside the test's output filler".into());
        }
        let mut reply = [0; ACK.len()];
        output.read_exact(&mut reply)?;
        if reply != ACK || x11.get_selection_owner(clipboard)?.reply()?.owner != x11rb::NONE {
            return Err("shutdown acknowledgement did not follow clipboard release".into());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if worker.try_wait()?.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("clipboard worker did not exit after shutdown".into())
    };
    let result = exercise();
    if result.is_err() {
        let _ = worker.kill();
    }
    let status = worker.wait().unwrap();
    result.unwrap();
    assert!(status.success());
}

#[cfg(target_os = "linux")]
fn fill_clipboard_output(stream: &mut std::os::unix::net::UnixStream) -> io::Result<usize> {
    stream.set_nonblocking(true)?;
    let mut count = 0;
    loop {
        match stream.write(b"x") {
            Ok(1) => count += 1,
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    stream.set_nonblocking(false)?;
    Ok(count)
}

#[cfg(target_os = "linux")]
fn next_clipboard_event(
    x11: &impl x11rb::connection::Connection
) -> Result<x11rb::protocol::Event, Box<dyn std::error::Error>> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Some(event) = x11.poll_for_event()? {
            return Ok(event);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Err("no X11 clipboard event arrived".into())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "writes to the native clipboard; requires an isolated Xvfb or Sway session"]
fn clipboard_worker_transfers_text_between_native_clients() {
    assert_eq!(
        std::env::var("TERM41_TEST_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1"),
        "use the isolated Xvfb or Sway CI session for this test"
    );

    let mut first = spawn_clipboard_worker().unwrap();
    let mut second = spawn_clipboard_worker()
        .inspect_err(|_| {
            let _ = first.kill();
            let _ = first.wait();
        })
        .unwrap();
    let mut first_pipes = (first.stdin.take().unwrap(), first.stdout.take().unwrap());
    let mut second_pipes = (second.stdin.take().unwrap(), second.stdout.take().unwrap());
    let (send, done) = mpsc::channel();
    let transport = std::thread::spawn(move || {
        assert_clipboard_transfer(&mut first_pipes, &mut second_pipes, "first: caf\u{e9}\n");
        assert_clipboard_transfer(&mut second_pipes, &mut first_pipes, "second: \u{2713}\n");
        let _ = send.send(());
    });
    let result = done.recv_timeout(Duration::from_secs(10));
    for worker in [&mut first, &mut second] {
        let _ = worker.kill();
        worker.wait().unwrap();
    }
    transport.join().unwrap();
    result.expect("native clipboard transfer did not complete");
}

#[cfg(target_os = "linux")]
fn assert_clipboard_transfer(
    writer: &mut (impl Write, impl Read),
    reader: &mut (impl Write, impl Read),
    text: &str,
) {
    const READ_TEXT: u8 = 1;
    const WRITE_TEXT: u8 = 2;
    const CLIPBOARD: u8 = 0;
    const OK: u8 = 0;
    const UNAVAILABLE: u8 = 1;

    let mut request = vec![WRITE_TEXT, CLIPBOARD];
    request.extend_from_slice(text.as_bytes());
    let written = clipboard_exchange(writer, &request).expect("write native clipboard text");
    assert_eq!(written, [OK], "write reply: {written:?}");

    // The Wayland source may still be publishing the selection when the
    // writer acknowledges the request.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let read = clipboard_exchange(reader, &[READ_TEXT, CLIPBOARD])
            .expect("read native clipboard text in the other process");
        match read.as_slice() {
            [OK, bytes @ ..] if bytes == text.as_bytes() => return,
            [OK, ..] | [UNAVAILABLE] if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => panic!("expected native clipboard text {text:?}, got reply {read:?}"),
        }
    }
}

#[cfg(target_os = "linux")]
fn clipboard_exchange(
    (input, output): &mut (impl Write, impl Read),
    request: &[u8],
) -> io::Result<Vec<u8>> {
    input.write_all(&u32::try_from(request.len()).unwrap().to_le_bytes())?;
    input.write_all(request)?;
    input.flush()?;
    let mut length = [0; 4];
    output.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length);
    if length > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpectedly large clipboard reply",
        ));
    }
    let mut reply = vec![0; length as usize];
    output.read_exact(&mut reply)?;
    Ok(reply)
}

#[cfg(target_os = "linux")]
#[test]
fn clipboard_worker_exits_when_the_system_clipboard_is_unavailable() {
    let mut worker_command = Command::new(TERM41);
    worker_command.arg("--internal-clipboard-worker");
    clip41::prepare_platform_worker_environment(&mut worker_command);
    let mut worker = worker_command
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("could not initialize the clipboard backend: ")),
        "expected a clipboard backend initialization diagnostic, got {stderr:?}"
    );
}
