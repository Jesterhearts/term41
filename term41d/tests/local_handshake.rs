#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::fs::Permissions;
use std::io;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use protocol41::Attach;
use protocol41::Attached;
use protocol41::Capability;
use protocol41::CellMetrics;
use protocol41::Close;
use protocol41::Create;
use protocol41::Detach;
use protocol41::Envelope;
use protocol41::EnvironmentVariable;
use protocol41::ErrorCode;
use protocol41::Hello;
use protocol41::List;
use protocol41::LocalStream;
use protocol41::LocalStreamExt as _;
use protocol41::SessionId;
use protocol41::SessionSummary;
use protocol41::envelope::Body;
use protocol41::local::connect;
use protocol41::read_frame;
use protocol41::write_frame;

struct Daemon(Child);

impl Daemon {
    fn spawn(runtime_directory: &Path) -> Self {
        Self(
            Command::new("/bin/sh")
                .args(["-c", "umask 0777; exec \"$1\"", "term41d-test"])
                .arg(env!("CARGO_BIN_EXE_term41d"))
                .env("XDG_RUNTIME_DIR", runtime_directory)
                .env("XDG_CONFIG_HOME", runtime_directory)
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn connect(
        &mut self,
        runtime_directory: &Path,
    ) -> LocalStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let result = connect(runtime_directory);
            match result {
                Ok(stream) => {
                    stream
                        .set_recv_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return stream;
                }
                Err(error) => {
                    assert!(
                        self.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
                        "Could not connect to term41d: {error}"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hello(
    mut stream: LocalStream,
    request_id: u64,
) -> Vec<u8> {
    write_frame(
        &mut stream,
        &Envelope {
            request_id,
            body: Some(Body::Hello(Hello::default())),
        },
    )
    .unwrap();
    let reply = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(reply.request_id, request_id);
    let Some(Body::Welcome(welcome)) = reply.body else {
        panic!("Expected Welcome");
    };
    assert_eq!(welcome.daemon_instance_id.len(), 16);
    welcome.daemon_instance_id
}

#[test]
fn foreground_daemon_accepts_hello_and_recovers_after_restart() {
    let runtime = tempfile::Builder::new()
        .prefix("term41d-runtime-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let mut daemon = Daemon::spawn(runtime.path());
    let instance = hello(daemon.connect(runtime.path()), 1);
    assert_eq!(hello(daemon.connect(runtime.path()), 2), instance);

    let mut incomplete = daemon.connect(runtime.path());
    incomplete.write_all(&[0]).unwrap();
    let concurrent = daemon.connect(runtime.path());
    concurrent
        .set_recv_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    assert_eq!(hello(concurrent, 3), instance);
    let result = read_frame(&mut incomplete);
    assert!(
        matches!(result, Ok(None))
            || matches!(&result, Err(error) if error.kind() == io::ErrorKind::ConnectionReset),
        "Expected the daemon to close the stalled connection: {result:?}"
    );
    assert_eq!(hello(daemon.connect(runtime.path()), 4), instance);

    let mut oversized = daemon.connect(runtime.path());
    oversized.write_all(&4097u32.to_be_bytes()).unwrap();
    assert!(read_frame(&mut oversized).unwrap().is_none());

    drop(daemon);
    let mut restarted = Daemon::spawn(runtime.path());
    assert_ne!(hello(restarted.connect(runtime.path()), 5), instance);
}

fn control(
    daemon: &mut Daemon,
    runtime_directory: &Path,
    request: Body,
) -> Body {
    let mut stream = negotiated_peer(daemon, runtime_directory, Capability::SessionControl);
    exchange(&mut stream, 2, request)
}

#[test]
fn created_pane_runs_and_answers_the_child_after_the_client_disconnects() {
    let runtime = tempfile::Builder::new()
        .prefix("term41d-sessions-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let mut daemon = Daemon::spawn(runtime.path());
    let command = r#"
        printf '\033]0;running\007'
        while [ ! -e continue ]; do sleep 0.02; done
        stty raw -echo || exit 40
        printf '\033[6n'
        reply=$(dd bs=1 count=6 2>/dev/null)
        [ "$reply" = "$(printf '\033[1;1R')" ] || exit 41
        printf '\033[16t'
        reply=$(dd bs=1 count=10 2>/dev/null)
        [ "$reply" = "$(printf '\033[6;29;11t')" ] || exit 42
        printf '\033]0;%s\007' "$TEST_TITLE"
        exit 23
    "#;
    let request = Create {
        create_id: vec![17; 16],
        cwd: runtime.path().as_os_str().as_encoded_bytes().to_vec(),
        argv: vec!["/bin/sh".into(), "-c".into(), command.into()],
        environment: [
            (b"PATH".as_slice(), b"/usr/bin:/bin".as_slice()),
            (b"TEST_TITLE".as_slice(), b"detached".as_slice()),
        ]
        .into_iter()
        .map(|(name, value)| EnvironmentVariable {
            name: name.to_vec(),
            value: value.to_vec(),
        })
        .collect(),
        cell_metrics: Some(CellMetrics {
            width_px: 11,
            height_px: 29,
        }),
    };
    for metrics in [
        CellMetrics {
            width_px: 0,
            height_px: 29,
        },
        CellMetrics {
            width_px: 820,
            height_px: 29,
        },
        CellMetrics {
            width_px: 11,
            height_px: 0,
        },
        CellMetrics {
            width_px: 11,
            height_px: 2731,
        },
    ] {
        let invalid = Create {
            cell_metrics: Some(metrics),
            ..request.clone()
        };
        let Body::Error(error) = control(&mut daemon, runtime.path(), Body::Create(invalid)) else {
            panic!("Expected an invalid cell metrics error");
        };
        assert_eq!(error.code(), ErrorCode::InvalidRequest);
    }
    let Body::Created(created) =
        control(&mut daemon, runtime.path(), Body::Create(request.clone()))
    else {
        panic!("Expected Created");
    };
    let Body::Error(error) = control(&mut daemon, runtime.path(), Body::Create(request.clone()))
    else {
        panic!("Expected a duplicate-create error");
    };
    assert_eq!(error.code(), ErrorCode::DuplicateCreate);

    let Body::SessionList(list) = control(&mut daemon, runtime.path(), Body::List(List {})) else {
        panic!("Expected SessionList");
    };
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].session_id, created.session_id);
    assert!(list.sessions[0].exit.is_none());
    std::fs::write(runtime.path().join("continue"), b"").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let Body::SessionList(list) = control(&mut daemon, runtime.path(), Body::List(List {}))
        else {
            panic!("Expected SessionList");
        };
        let session = &list.sessions[0];
        assert_eq!(session.create_id, request.create_id);
        if let Some(exit) = &session.exit {
            assert_eq!(session.title.as_deref(), Some("detached"));
            assert_eq!(
                exit.status,
                Some(protocol41::child_exit::Status::ExitCode(23))
            );
            assert!(!exit.output_incomplete);
            assert!(!session.reply_delivery_failed);
            break;
        }
        assert!(Instant::now() < deadline, "Detached child did not finish");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn child_exit_is_reported_when_a_descendant_keeps_the_slave_open() {
    let runtime = tempfile::Builder::new()
        .prefix("term41d-drain-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let mut daemon = Daemon::spawn(runtime.path());
    let request = Create {
        create_id: vec![43; 16],
        cwd: runtime.path().as_os_str().as_encoded_bytes().to_vec(),
        argv: [
            "/bin/sh",
            "-c",
            r#"
                stty raw -echo || exit 40
                printf '\033[16t'
                reply=$(dd bs=1 count=9 2>/dev/null)
                [ "$reply" = "$(printf '\033[6;16;8t')" ] || exit 41
                trap '' HUP
                /bin/sleep 3 &
                exit 7
            "#,
        ]
        .map(String::from)
        .into(),
        environment: vec![EnvironmentVariable {
            name: b"PATH".to_vec(),
            value: b"/usr/bin:/bin".to_vec(),
        }],
        cell_metrics: None,
    };
    assert!(matches!(
        control(&mut daemon, runtime.path(), Body::Create(request)),
        Body::Created(_)
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let Body::SessionList(list) = control(&mut daemon, runtime.path(), Body::List(List {}))
        else {
            panic!("Expected SessionList");
        };
        if let Some(exit) = &list.sessions[0].exit {
            assert_eq!(
                exit.status,
                Some(protocol41::child_exit::Status::ExitCode(7))
            );
            assert!(exit.output_incomplete);
            assert_eq!(pty_master_count(&daemon), 0);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Drain deadline did not finish the pane"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn pty_master_count(daemon: &Daemon) -> usize {
    std::fs::read_dir(format!("/proc/{}/fd", daemon.0.id()))
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
        .filter(|target| target.file_name().is_some_and(|name| name == "ptmx"))
        .count()
}

fn shell_request(
    dir: &Path,
    serial: u8,
    script: &str,
) -> Create {
    Create {
        create_id: vec![serial; 16],
        cwd: dir.as_os_str().as_encoded_bytes().to_vec(),
        argv: ["/bin/sh", "-c", script].map(String::from).into(),
        environment: vec![EnvironmentVariable {
            name: b"PATH".to_vec(),
            value: b"/usr/bin:/bin".to_vec(),
        }],
        cell_metrics: None,
    }
}

fn create_shell(
    daemon: &mut Daemon,
    dir: &Path,
    serial: u8,
    script: &str,
) -> SessionId {
    let Body::Created(created) = control(
        daemon,
        dir,
        Body::Create(shell_request(dir, serial, script)),
    ) else {
        panic!("Expected Created");
    };
    created.session_id.unwrap()
}

fn sessions(
    daemon: &mut Daemon,
    dir: &Path,
) -> Vec<SessionSummary> {
    let Body::SessionList(list) = control(daemon, dir, Body::List(List {})) else {
        panic!("Expected SessionList");
    };
    list.sessions
}

fn wait_for_session(
    daemon: &mut Daemon,
    dir: &Path,
    id: &SessionId,
    ready: impl Fn(&SessionSummary) -> bool,
) -> SessionSummary {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let session = sessions(daemon, dir)
            .into_iter()
            .find(|session| session.session_id.as_ref() == Some(id))
            .expect("Session remained listed");
        if ready(&session) {
            return session;
        }
        assert!(
            Instant::now() < deadline,
            "Session did not reach the expected state"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn negotiated_peer(
    daemon: &mut Daemon,
    dir: &Path,
    capability: Capability,
) -> LocalStream {
    let mut stream = daemon.connect(dir);
    let capabilities = vec![capability.into()];
    let Body::Welcome(welcome) = exchange(
        &mut stream,
        1,
        Body::Hello(Hello {
            capabilities: capabilities.clone(),
        }),
    ) else {
        panic!("Expected Welcome");
    };
    assert_eq!(welcome.capabilities, capabilities);
    stream
}

fn exchange(
    stream: &mut LocalStream,
    request_id: u64,
    body: Body,
) -> Body {
    write_frame(
        stream,
        &Envelope {
            request_id,
            body: Some(body),
        },
    )
    .unwrap();
    let reply = read_frame(stream).unwrap().expect("Expected response");
    assert_eq!(reply.request_id, request_id);
    reply.body.unwrap()
}

fn attach(
    stream: &mut LocalStream,
    id: &SessionId,
) -> Attached {
    let Body::Attached(attached) = exchange(
        stream,
        2,
        Body::Attach(Attach {
            session_id: Some(id.clone()),
        }),
    ) else {
        panic!("Expected Attached");
    };
    assert_ne!(attached.attachment_id, 0);
    let summary = attached.session.as_ref().unwrap();
    assert_eq!(summary.session_id.as_ref(), Some(id));
    assert!(summary.attached);
    attached
}

#[test]
fn close_reaps_a_live_child_with_stalled_replies_and_releases_its_pty() {
    let runtime = tempfile::Builder::new()
        .prefix("term41d-close-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let dir = runtime.path();
    let mut daemon = Daemon::spawn(dir);
    let id = create_shell(
        &mut daemon,
        dir,
        1,
        r#"
            trap '' HUP
            printf '\033]0;%s\007' "$$"
            stty raw -echo || exit 40
            while printf '\033[6n'; do :; done
        "#,
    );
    let session = wait_for_session(&mut daemon, dir, &id, |session| {
        session.reply_delivery_failed
    });
    assert!(session.exit.is_none());
    let pid: u32 = session.title.unwrap().parse().unwrap();
    assert!(Path::new(&format!("/proc/{pid}")).exists());
    assert_eq!(pty_master_count(&daemon), 1);

    let request = Close {
        session_id: Some(id.clone()),
    };
    let Body::Closed(closed) = control(&mut daemon, dir, Body::Close(request.clone())) else {
        panic!("Expected Closed");
    };
    assert_eq!(closed.session_id, Some(id));
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
    assert_eq!(pty_master_count(&daemon), 0);
    assert!(sessions(&mut daemon, dir).is_empty());
    let Body::Error(error) = control(&mut daemon, dir, Body::Close(request)) else {
        panic!("Expected NotFound for the closed session");
    };
    assert_eq!(error.code(), ErrorCode::NotFound);
}

#[test]
fn session_capacity_reclaims_the_oldest_exit_but_never_a_live_session() {
    let runtime = tempfile::Builder::new()
        .prefix("term41d-capacity-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let dir = runtime.path();
    let mut daemon = Daemon::spawn(dir);
    let live = create_shell(&mut daemon, dir, 1, "exec /bin/sleep 10");
    let mut retained_peer = negotiated_peer(&mut daemon, dir, Capability::SessionAttachment);
    for number in 2..=16 {
        let id = create_shell(&mut daemon, dir, number, "exit 0");
        assert_eq!(id.number, u64::from(number));
        wait_for_session(&mut daemon, dir, &id, |session| session.exit.is_some());
        if number == 2 {
            let attached = attach(&mut retained_peer, &id);
            assert!(attached.session.unwrap().exit.is_some());
        }
    }
    let mut request = shell_request(dir, 17, "exit 0");
    request.cwd = dir.join("missing").as_os_str().as_encoded_bytes().to_vec();
    let Body::Error(error) = control(&mut daemon, dir, Body::Create(request)) else {
        panic!("Expected SpawnFailed");
    };
    assert_eq!(error.code(), ErrorCode::SpawnFailed);
    assert_eq!(sessions(&mut daemon, dir).len(), 16);
    let replacement = create_shell(&mut daemon, dir, 17, "exit 0");
    assert_eq!(replacement.number, 17);
    let list = sessions(&mut daemon, dir);
    let numbers: Vec<_> = list
        .iter()
        .map(|session| session.session_id.as_ref().unwrap().number)
        .collect();
    let expected: Vec<_> = [1, 2].into_iter().chain(4..=17).collect();
    assert_eq!(numbers, expected);
    assert!(list[0].exit.is_none());
    let Body::Error(error) = exchange(
        &mut retained_peer,
        3,
        Body::Close(Close {
            session_id: Some(live.clone()),
        }),
    ) else {
        panic!("Expected the controller to be denied close of a different session");
    };
    assert_eq!(error.code(), ErrorCode::StaleAttachment);
    assert!(matches!(
        control(
            &mut daemon,
            dir,
            Body::Close(Close {
                session_id: Some(live)
            })
        ),
        Body::Closed(_)
    ));
    let new = create_shell(&mut daemon, dir, 18, "exit 0");
    assert_eq!(new.number, 18);
}

#[test]
fn attachment_owns_control_until_detach_or_socket_loss() {
    let runtime = tempfile::Builder::new()
        .prefix("term41d-attach-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let dir = runtime.path();
    let mut daemon = Daemon::spawn(dir);
    let id = create_shell(
        &mut daemon,
        dir,
        1,
        r#"
            printf '\033]0;before:%s\007' "$$"
            while [ ! -f resume ]; do /bin/sleep .02; done
            printf '\033]0;after:%s\007' "$$"
            exec /bin/sleep 30
        "#,
    );
    let initial = wait_for_session(&mut daemon, dir, &id, |session| session.title.is_some());
    let title = initial.title.unwrap();
    let pid = title.strip_prefix("before:").unwrap();
    let Body::Error(error) = control(
        &mut daemon,
        dir,
        Body::Attach(Attach {
            session_id: Some(id.clone()),
        }),
    ) else {
        panic!("Expected Attach to require the attachment capability");
    };
    assert_eq!(error.code(), ErrorCode::InvalidRequest);
    let mut first = negotiated_peer(&mut daemon, dir, Capability::SessionAttachment);
    let mut second = negotiated_peer(&mut daemon, dir, Capability::SessionAttachment);
    let request = Body::Attach(Attach {
        session_id: Some(id.clone()),
    });
    let start = std::sync::Barrier::new(2);
    let (first_reply, second_reply) = thread::scope(|scope| {
        let first_reply = scope.spawn(|| {
            start.wait();
            exchange(&mut first, 2, request.clone())
        });
        start.wait();
        let second_reply = exchange(&mut second, 2, request.clone());
        (first_reply.join().unwrap(), second_reply)
    });
    let (mut owner, original, error) = match (first_reply, second_reply) {
        (Body::Attached(attached), Body::Error(error)) => (first, attached, error),
        (Body::Error(error), Body::Attached(attached)) => (second, attached, error),
        replies => panic!("Expected one controller and one Busy reply, got {replies:?}"),
    };
    assert_eq!(error.code(), ErrorCode::Busy);
    assert_ne!(original.attachment_id, 0);
    assert!(original.session.as_ref().unwrap().attached);
    let close = Close {
        session_id: Some(id.clone()),
    };

    let Body::Error(error) = control(&mut daemon, dir, Body::Close(close.clone())) else {
        panic!("Expected Busy for management close");
    };
    assert_eq!(error.code(), ErrorCode::Busy);
    assert!(sessions(&mut daemon, dir)[0].attached);

    let detach = Detach {
        attachment_id: original.attachment_id,
    };
    let Body::Detached(detached) = exchange(&mut owner, 3, Body::Detach(detach)) else {
        panic!("Expected Detached");
    };
    assert_eq!(detached.attachment_id, original.attachment_id);
    assert!(read_frame(&mut owner).unwrap().is_none());
    assert!(!sessions(&mut daemon, dir)[0].attached);
    std::fs::write(dir.join("resume"), []).unwrap();
    let expected_title = format!("after:{pid}");
    wait_for_session(&mut daemon, dir, &id, |session| {
        session.title.as_deref() == Some(&expected_title)
    });

    let mut replacement = negotiated_peer(&mut daemon, dir, Capability::SessionAttachment);
    let attached = attach(&mut replacement, &id);
    assert_ne!(attached.attachment_id, original.attachment_id);
    assert_eq!(
        attached.session.unwrap().title.as_deref(),
        Some(expected_title.as_str())
    );
    let Body::Error(error) = exchange(&mut replacement, 3, Body::Detach(detach)) else {
        panic!("Expected StaleAttachment");
    };
    assert_eq!(error.code(), ErrorCode::StaleAttachment);
    drop(replacement);
    let detached = wait_for_session(&mut daemon, dir, &id, |session| !session.attached);
    assert!(detached.exit.is_none());

    let mut stalled = negotiated_peer(&mut daemon, dir, Capability::SessionAttachment);
    attach(&mut stalled, &id);
    stalled.write_all(&[0]).unwrap();
    assert!(sessions(&mut daemon, dir)[0].attached);
    assert!(read_frame(&mut stalled).unwrap().is_none());
    wait_for_session(&mut daemon, dir, &id, |session| !session.attached);

    let mut final_owner = negotiated_peer(&mut daemon, dir, Capability::SessionAttachment);
    attach(&mut final_owner, &id);
    let Body::Closed(closed) = exchange(&mut final_owner, 3, Body::Close(close)) else {
        panic!("Expected the controller to close its own session");
    };
    assert_eq!(closed.session_id, Some(id));
    assert!(sessions(&mut daemon, dir).is_empty());
}

#[test]
fn cli_manages_sessions_without_a_display() {
    let runtime = tempfile::Builder::new()
        .prefix("term41ctl-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let dir = runtime.path();
    let mut daemon = Daemon::spawn(dir);
    drop(daemon.connect(dir));
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_term41ctl"))
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("XDG_RUNTIME_DIR", dir)
            .env("SHELL", "/bin/sh")
            .env(
                "TERM41_TEST_VALUE",
                OsString::from_vec(b"value-\xff".to_vec()),
            )
            .output()
            .unwrap()
    };

    let created = cli(&[
        "create",
        "--",
        "/bin/sh",
        "-c",
        "umask 077; printf '%s:%s' \"$TERM41_TEST_VALUE\" \"$1\" > proof; printf '\\033]0;CLI \
         test\\007'; exit 17",
        "cli-test",
        "two words",
    ]);
    assert!(created.status.success(), "{:?}", created.stderr);
    let stdout = String::from_utf8(created.stdout).unwrap();
    let id = stdout.trim();
    assert_eq!(id.split_once(':').unwrap().1, "1");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let output = cli(&["list", "--json"]);
        assert!(output.status.success(), "{:?}", output.stderr);
        let list: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["id"], id);
        if !list[0]["exit"].is_null() {
            assert_eq!(list[0]["exit"]["exit_code"], 17);
            assert_eq!(list[0]["exit"]["output_incomplete"], false);
            assert_eq!(list[0]["title"], "CLI test");
            assert_eq!(list[0]["reply_delivery_failed"], false);
            break;
        }
        assert!(Instant::now() < deadline, "Child did not exit");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        std::fs::read(dir.join("proof")).unwrap(),
        b"value-\xff:two words"
    );
    let output = cli(&["list"]);
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        format!("{id}\texit 17\tdetached\tCLI test\n").as_bytes()
    );

    assert!(cli(&["close", id]).status.success());
    let output = cli(&["list", "--json"]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"[]\n");

    let missing = cli(&["close", id]);
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Session not found"));

    let created = cli(&["create"]);
    assert!(created.status.success(), "{:?}", created.stderr);
    let stdout = String::from_utf8(created.stdout).unwrap();
    let id = stdout.trim();
    let output = cli(&["list", "--json"]);
    assert!(output.status.success());
    let list: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(list[0]["id"], id);
    assert!(list[0]["exit"].is_null());
    assert!(cli(&["close", id]).status.success());
}
