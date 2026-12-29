use std::io;
#[cfg(windows)]
use std::io::Write;
use std::path::Path;
#[cfg(all(test, unix))]
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::process::ChildStdin;
use tokio::process::ChildStdout;
use tokio::sync::mpsc as pipe;
use tokio::time::Instant as AsyncInstant;
use utils41::ScriptPermissions;

use super::protocol::InputFrame;
use super::protocol::MAX_MESSAGE_BYTES;
#[cfg(windows)]
use super::protocol::START_WORKER;
use super::protocol::WORKER_ARG;
use super::protocol::permission_bits;
use super::protocol::validate_frame;
use super::protocol::validate_source_length;
#[cfg(windows)]
use super::windows_job;
use crate::ScriptInput;
use crate::ScriptOutput;
use crate::WorkerInput;

const WORKER_DEADLINE: Duration = Duration::from_secs(3);
const IDLE_UPDATE_INTERVAL: Duration = Duration::from_secs(1);
type TimedReply = io::Result<(AsyncInstant, Option<ScriptOutput>)>;

pub(crate) enum UpdateReceiver {
    Snapshots {
        receiver: pipe::Receiver<ScriptInput>,
        next_generation: u64,
    },
    Tagged(pipe::Receiver<WorkerInput>),
}

impl UpdateReceiver {
    async fn recv(&mut self) -> Option<WorkerInput> {
        match self {
            Self::Snapshots {
                receiver,
                next_generation,
            } => receiver
                .recv()
                .await
                .map(|input| stamp(input, next_generation)),
            Self::Tagged(receiver) => receiver.recv().await,
        }
    }

    fn try_recv(&mut self) -> Result<WorkerInput, pipe::error::TryRecvError> {
        match self {
            Self::Snapshots {
                receiver,
                next_generation,
            } => receiver
                .try_recv()
                .map(|input| stamp(input, next_generation)),
            Self::Tagged(receiver) => receiver.try_recv(),
        }
    }
}

fn stamp(
    input: ScriptInput,
    next_generation: &mut u64,
) -> WorkerInput {
    let generation = *next_generation;
    *next_generation = generation.wrapping_add(1);
    WorkerInput { generation, input }
}

/// Run one worker until its input closes or supervision fails.
/// This blocks the calling thread and must run outside a Tokio runtime.
pub fn supervise(
    executable: &Path,
    script_path: &Path,
    source: String,
    permissions: ScriptPermissions,
    updates: pipe::Receiver<ScriptInput>,
    report: &impl Fn(ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
    runtime41::io_runtime()?.block_on(supervise_async(
        executable,
        script_path,
        source,
        permissions,
        UpdateReceiver::Snapshots {
            receiver: updates,
            next_generation: 0,
        },
        report,
        input_consumed,
    ))
}

pub(crate) async fn supervise_async(
    executable: &Path,
    script_path: &Path,
    source: String,
    permissions: ScriptPermissions,
    updates: UpdateReceiver,
    report: &impl Fn(ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
    validate_source_length(source.len())?;
    let executable = executable.to_owned();
    let script_path = script_path.to_owned();
    let mut child =
        tokio::task::spawn_blocking(move || start_worker(&executable, &script_path, permissions))
            .await??;
    let result = supervise_pipes(&mut child, source, updates, report, input_consumed).await;
    // Killing the group and reaping the worker can block.
    tokio::task::spawn_blocking(move || drop(child)).await?;
    result
}

fn start_worker(
    executable: &Path,
    script_path: &Path,
    permissions: ScriptPermissions,
) -> io::Result<ScriptChild> {
    let mut command = Command::new(executable);
    utils41::scrub_allocator_env(&mut command);
    command
        .arg(WORKER_ARG)
        .arg(script_path)
        .arg(permission_bits(permissions).to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        command.creation_flags(CREATE_NO_WINDOW);
    }
    let child = ScriptChild {
        child: command.spawn()?,
        #[cfg(windows)]
        job: None,
    };
    #[cfg(windows)]
    let mut child = child;
    #[cfg(windows)]
    {
        child.job = Some(windows_job::kill_on_close_job(&child.child)?);
        // The worker waits before running Lua, so no shell command can start
        // before the worker joins the job.
        child
            .child
            .stdin
            .as_mut()
            .expect("piped worker input")
            .write_all(&[START_WORKER])?;
    }
    Ok(child)
}

async fn supervise_pipes(
    child: &mut ScriptChild,
    source: String,
    updates: UpdateReceiver,
    report: &impl Fn(ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
    let input = ChildStdin::from_std(child.child.stdin.take().expect("piped worker input"))?;
    let output = ChildStdout::from_std(child.child.stdout.take().expect("piped worker output"))?;
    let (input_tx, mut input_rx) = pipe::channel(1);
    // A worker can report its last update and completion before exiting.
    let (output_tx, mut output_rx) = pipe::channel(2);
    let reader = async move {
        if let Err(error) = read_outputs(output, &output_tx).await {
            let _ = output_tx.send(Err(error)).await;
        }
    };
    let supervisor = supervise_channels(updates, &input_tx, &mut output_rx, report, input_consumed);
    tokio::pin!(supervisor);
    tokio::select! {
        biased;
        // Read any final replies before reacting to a write against an exiting worker.
        () = reader => supervisor.await,
        result = &mut supervisor => result,
        result = write_inputs(input, source, &mut input_rx) => result.map_err(|error| {
            io::Error::new(error.kind(), format!("failed to write to Lua worker: {error}"))
        }),
    }
}

async fn write_inputs(
    mut input: ChildStdin,
    source: String,
    requests: &mut pipe::Receiver<Arc<InputFrame>>,
) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let length = u32::try_from(source.len()).map_err(io::Error::other)?;
    input.write_u32_le(length).await?;
    input.write_all(source.as_bytes()).await?;
    input.flush().await?;
    while let Some(frame) = requests.recv().await {
        input.write_all(&frame.0).await?;
        input.flush().await?;
    }
    Ok(())
}

async fn read_outputs(
    output: ChildStdout,
    replies: &pipe::Sender<TimedReply>,
) -> io::Result<()> {
    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncReadExt;
    let mut output = tokio::io::BufReader::new(output);
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = (&mut output)
            .take(MAX_MESSAGE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Lua worker stopped without reporting completion",
            ));
        }
        validate_frame(&line)?;
        let received = AsyncInstant::now();
        let output: Option<ScriptOutput> = serde_json::from_slice(&line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let finished = output.is_none();
        if replies.send(Ok((received, output))).await.is_err() || finished {
            return Ok(());
        }
    }
}

async fn supervise_channels(
    mut updates: UpdateReceiver,
    input_tx: &pipe::Sender<Arc<InputFrame>>,
    output_rx: &mut pipe::Receiver<TimedReply>,
    report: &impl Fn(ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
    let mut next = None;
    let mut last_frame: Option<Arc<InputFrame>> = None;
    let mut next_periodic_update = None;
    let mut deadline = None;
    loop {
        let periodic_due = next_periodic_update.is_some_and(|at| at <= AsyncInstant::now());
        let can_send = deadline.is_none() && (next.is_some() || periodic_due);
        let wake_at = deadline.or(next_periodic_update.filter(|_| !can_send));
        tokio::select! {
            biased;
            // A queued reply may have arrived on time even if the supervisor
            // was not scheduled until after the deadline.
            reply = output_rx.recv() => {
                let (received_at, output) = reply.ok_or_else(|| io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "Lua worker reply channel closed",
                ))??;
                if deadline.is_some_and(|at| received_at > at) {
                    return Err(worker_timeout());
                }
                let Some(output) = output else { return Ok(()) };
                deadline = None;
                report(output);
            }
            () = async {
                let at = wake_at.unwrap();
                if at > AsyncInstant::now() {
                    tokio::time::sleep_until(at).await;
                }
            }, if wake_at.is_some() => {
                if deadline.is_some() {
                    return Err(worker_timeout());
                }
            }
            permit = input_tx.reserve(), if can_send => {
                // Prefer the latest snapshot if it arrived while the worker
                // was busy or as the periodic timer fired.
                if !drain_updates(&mut updates, &mut next, false, input_consumed) {
                    return Ok(());
                }
                let permit = permit.map_err(|_| io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "Lua worker input channel closed",
                ))?;
                let frame = if let Some(input) = next.take() {
                    match InputFrame::encode(&input) {
                        Ok(frame) => Arc::new(frame),
                        Err(error) => {
                            // The previous frame describes an older snapshot.
                            // Wait for a new one rather than replaying stale input.
                            next_periodic_update = None;
                            report(ScriptOutput {
                                tab_id: input.input.tab_id,
                                generation: input.generation,
                                error: Some(error.to_string()),
                                ..ScriptOutput::default()
                            });
                            continue;
                        }
                    }
                } else {
                    Arc::clone(last_frame.as_ref().expect("periodic update has an input frame"))
                };
                let now = AsyncInstant::now();
                permit.send(Arc::clone(&frame));
                // The first request loads the script. Run its first update
                // immediately after it finishes loading.
                next_periodic_update = Some(if last_frame.is_none() {
                    now
                } else {
                    now + IDLE_UPDATE_INTERVAL
                });
                last_frame = Some(frame);
                deadline = Some(now + WORKER_DEADLINE);
            }
            input = updates.recv() => {
                let Some(input) = input else { return Ok(()) };
                next = Some(input);
                if !drain_updates(&mut updates, &mut next, true, input_consumed) {
                    return Ok(());
                }
            }
        }
    }
}

fn drain_updates(
    updates: &mut UpdateReceiver,
    next: &mut Option<WorkerInput>,
    mut received: bool,
    input_consumed: &impl Fn(),
) -> bool {
    loop {
        match updates.try_recv() {
            Ok(input) => {
                *next = Some(input);
                received = true;
            }
            Err(pipe::error::TryRecvError::Empty) => break,
            Err(pipe::error::TryRecvError::Disconnected) => return false,
        }
    }
    if received {
        input_consumed();
    }
    true
}

fn worker_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Lua worker exceeded its time limit",
    )
}

struct ScriptChild {
    child: Child,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl Drop for ScriptChild {
    fn drop(&mut self) {
        // Stop shell commands launched by a permitted script as well as the
        // evaluator. The group belongs to this unreaped child.
        #[cfg(unix)]
        let _ = rustix::process::kill_process_group(
            rustix::process::Pid::from_child(&self.child),
            rustix::process::Signal::KILL,
        );
        #[cfg(windows)]
        drop(self.job.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
fn decode_input_frame(frame: &InputFrame) -> WorkerInput {
    use super::protocol::read_messages;

    let mut input = None;
    read_messages(frame.0.as_slice(), |snapshot| {
        input = Some(snapshot);
        false
    })
    .unwrap();
    input.unwrap()
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn lua_execution_budget_starts_with_the_first_forwarded_snapshot() {
    let (send_update, updates) = pipe::channel(1);
    let (input_tx, mut worker_inputs) = pipe::channel(1);
    let (send_reply, mut replies) = pipe::channel(1);
    let consumed = std::cell::Cell::new(false);
    let input_consumed = || consumed.set(true);
    let supervisor = supervise_channels(
        UpdateReceiver::Tagged(updates),
        &input_tx,
        &mut replies,
        &|_| panic!("unexpected script output"),
        &input_consumed,
    );
    let worker = async {
        tokio::time::sleep(WORKER_DEADLINE * 2).await;
        assert!(!consumed.get());
        assert!(worker_inputs.is_empty());
        send_update.send(WorkerInput::default()).await.unwrap();
        let frame = worker_inputs.recv().await.unwrap();
        assert_eq!(decode_input_frame(&frame), WorkerInput::default());
        assert!(consumed.get());
        send_reply
            .try_send(Ok((AsyncInstant::now(), None)))
            .unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(supervisor, worker)
    })
    .await
    .unwrap();
    result.unwrap();
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn periodic_lua_calls_get_a_full_budget_after_idle() {
    let (send_update, updates) = pipe::channel(1);
    let (input_tx, mut worker_inputs) = pipe::channel(1);
    let (send_reply, mut replies) = pipe::channel(1);
    let initial = WorkerInput::default();
    let changed = WorkerInput {
        input: ScriptInput {
            tab_id: 1,
            ..ScriptInput::default()
        },
        ..WorkerInput::default()
    };
    send_update.try_send(initial.clone()).unwrap();
    let report_count = std::cell::Cell::new(0);
    let report = |_| report_count.set(report_count.get() + 1);
    let supervisor = supervise_channels(
        UpdateReceiver::Tagged(updates),
        &input_tx,
        &mut replies,
        &report,
        &|| {},
    );
    let worker = async {
        let reply = || {
            send_reply
                .try_send(Ok((AsyncInstant::now(), Some(ScriptOutput::default()))))
                .unwrap();
        };
        let frame = worker_inputs.recv().await.unwrap();
        assert_eq!(decode_input_frame(&frame), initial);
        reply();
        let after_load = AsyncInstant::now();
        assert!(Arc::ptr_eq(&worker_inputs.recv().await.unwrap(), &frame));
        assert_eq!(AsyncInstant::now(), after_load);
        reply();
        assert!(Arc::ptr_eq(&worker_inputs.recv().await.unwrap(), &frame));
        assert!(AsyncInstant::now() >= after_load + IDLE_UPDATE_INTERVAL);

        send_update.try_send(changed.clone()).unwrap();
        tokio::time::sleep(WORKER_DEADLINE - Duration::from_millis(500)).await;
        assert!(worker_inputs.is_empty());
        reply();
        assert_eq!(
            decode_input_frame(&worker_inputs.recv().await.unwrap()),
            changed
        );
        send_reply
            .try_send(Ok((AsyncInstant::now(), None)))
            .unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(supervisor, worker)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(report_count.get(), 3);
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn an_oversized_snapshot_does_not_stop_the_worker_or_replay_stale_input() {
    use std::cell::RefCell;

    let (send_update, updates) = pipe::channel(1);
    let (input_tx, mut worker_inputs) = pipe::channel(1);
    let (send_reply, mut replies) = pipe::channel(1);
    let reported = RefCell::new(Vec::new());
    let report = |output| reported.borrow_mut().push(output);
    let supervisor = supervise_channels(
        UpdateReceiver::Tagged(updates),
        &input_tx,
        &mut replies,
        &report,
        &|| {},
    );

    let worker = async {
        let initial = WorkerInput::default();
        send_update.try_send(initial.clone()).unwrap();
        let frame = worker_inputs.recv().await.unwrap();
        assert_eq!(decode_input_frame(&frame), initial);
        let reply = || {
            send_reply
                .try_send(Ok((AsyncInstant::now(), Some(ScriptOutput::default()))))
                .unwrap();
        };
        reply();
        assert!(Arc::ptr_eq(&worker_inputs.recv().await.unwrap(), &frame));
        reply();

        let mut rejected = WorkerInput {
            generation: 1,
            input: ScriptInput {
                tab_title: Some(String::new()),
                ..initial.input
            },
        };
        let overhead = InputFrame::encode(&rejected).unwrap().0.len();
        let text = rejected.input.tab_title.as_mut().unwrap();
        text.push_str(&"\0".repeat((MAX_MESSAGE_BYTES - overhead) / 6));
        text.push_str(&"a".repeat((MAX_MESSAGE_BYTES - overhead) % 6));
        let mut valid = rejected.clone();
        valid.generation = 2;
        rejected.input.tab_title.as_mut().unwrap().push('a');
        send_update.try_send(rejected).unwrap();
        tokio::time::sleep(WORKER_DEADLINE * 2).await;
        assert!(worker_inputs.is_empty());
        assert!(reported.borrow().iter().any(|output: &ScriptOutput| {
            output.generation == 1
                && output
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("frame limit"))
        }));

        send_update.try_send(valid.clone()).unwrap();
        let frame = worker_inputs.recv().await.unwrap();
        assert_eq!(frame.0.len(), MAX_MESSAGE_BYTES);
        assert_eq!(decode_input_frame(&frame), valid);
        send_reply
            .try_send(Ok((AsyncInstant::now(), None)))
            .unwrap();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(supervisor, worker)
    })
    .await
    .unwrap();
    result.unwrap();
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn a_late_supervisor_distinguishes_on_time_output_from_a_missed_deadline() {
    for reply_offset in [Some(Duration::ZERO), Some(Duration::from_nanos(1)), None] {
        let (send_update, updates) = pipe::channel(1);
        let (input_tx, mut worker_inputs) = pipe::channel(1);
        let (send_reply, mut replies) = pipe::channel(1);
        send_update.try_send(WorkerInput::default()).unwrap();
        let deadline = AsyncInstant::now() + WORKER_DEADLINE;
        let supervisor = supervise_channels(
            UpdateReceiver::Tagged(updates),
            &input_tx,
            &mut replies,
            &|_| panic!("unexpected script output"),
            &|| {},
        );
        tokio::pin!(supervisor);
        // Forward the snapshot, then hold the supervisor until after the
        // deadline.
        std::future::poll_fn(|cx| {
            assert!(supervisor.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        worker_inputs.try_recv().unwrap();
        if let Some(offset) = reply_offset {
            send_reply.try_send(Ok((deadline + offset, None))).unwrap();
        }
        tokio::time::advance(WORKER_DEADLINE + Duration::from_millis(10)).await;
        let result = supervisor.await;
        if reply_offset == Some(Duration::ZERO) {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        }
    }
}

#[cfg(test)]
#[test]
fn a_closed_worker_input_channel_fails_supervision() {
    let (input_tx, worker_inputs) = pipe::channel(1);
    drop(worker_inputs);
    let (_send_reply, mut replies) = pipe::channel(1);
    let (send_update, updates) = pipe::channel(1);
    send_update.try_send(WorkerInput::default()).unwrap();
    let error = runtime41::io_runtime()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(1),
                supervise_channels(
                    UpdateReceiver::Tagged(updates),
                    &input_tx,
                    &mut replies,
                    &|_| panic!("unexpected script output"),
                    &|| {},
                ),
            )
            .await
        })
        .expect("supervision stalled after the worker input channel closed")
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

#[cfg(all(test, unix))]
mod pipe_tests {
    use std::cell::RefCell;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn test_worker(
        directory: &Path,
        body: &str,
    ) -> PathBuf {
        let executable = directory.join("worker");
        fs::write(&executable, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        executable
    }

    #[test]
    fn supervision_rejects_oversized_source_before_starting_the_worker() {
        let directory = tempfile::tempdir().unwrap();
        let (_send, updates) = pipe::channel(1);
        let error = supervise(
            &directory.path().join("missing-worker"),
            Path::new("test.lua"),
            " ".repeat(crate::MAX_SCRIPT_SOURCE_BYTES + 1),
            ScriptPermissions::default(),
            updates,
            &|_| panic!("unexpected script output"),
            &|| {},
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("script exceeds the source size limit")
        );
    }

    #[test]
    fn supervision_reports_invalid_replies_and_unexpected_eof() {
        for (command, kind, message) in [
            (
                "printf '{bad}\\n'",
                io::ErrorKind::InvalidData,
                "key must be a string",
            ),
            (
                "printf 'null'",
                io::ErrorKind::InvalidData,
                "invalid Lua worker frame length",
            ),
            (
                ":",
                io::ErrorKind::BrokenPipe,
                "stopped without reporting completion",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let executable = test_worker(
                directory.path(),
                &format!("{command}\nexec 1>&-\ncat >/dev/null"),
            );
            let (_send, updates) = pipe::channel(1);
            let error = supervise(
                &executable,
                Path::new("test.lua"),
                String::new(),
                ScriptPermissions::default(),
                updates,
                &|_| panic!("unexpected script output"),
                &|| {},
            )
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn supervision_reports_a_failed_write_while_worker_stdout_is_open() {
        let directory = tempfile::tempdir().unwrap();
        let executable = test_worker(directory.path(), "exec 0<&-\nsleep 1");
        let (_send, updates) = pipe::channel(1);
        let error = supervise(
            &executable,
            Path::new("test.lua"),
            " ".repeat(crate::MAX_SCRIPT_SOURCE_BYTES),
            ScriptPermissions::default(),
            updates,
            &|_| panic!("unexpected script output"),
            &|| {},
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            error.to_string().contains("failed to write to Lua worker"),
            "{error}"
        );
    }

    #[test]
    fn supervision_enforces_the_deadline_while_a_write_is_blocked() {
        let directory = tempfile::tempdir().unwrap();
        let executable = test_worker(directory.path(), "sleep 10");
        let (send, updates) = pipe::channel(1);
        send.try_send(ScriptInput::default()).unwrap();
        let error = supervise(
            &executable,
            Path::new("test.lua"),
            " ".repeat(crate::MAX_SCRIPT_SOURCE_BYTES),
            ScriptPermissions::default(),
            updates,
            &|_| panic!("unexpected script output"),
            &|| {},
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn supervision_reports_the_last_update_before_explicit_completion() {
        let directory = tempfile::tempdir().unwrap();
        let executable = test_worker(
            directory.path(),
            "dd bs=4 count=1 >/dev/null 2>&1\nread -r update\nprintf \
             '{\"tab_id\":1,\"generation\":0,\"title\":\"last\"}\\nnull\\n'",
        );
        let (send, updates) = pipe::channel(1);
        send.try_send(ScriptInput::default()).unwrap();
        let titles = RefCell::new(Vec::new());
        supervise(
            &executable,
            Path::new("test.lua"),
            String::new(),
            ScriptPermissions::default(),
            updates,
            &|output| titles.borrow_mut().push(output.title.unwrap()),
            &|| {},
        )
        .unwrap();
        assert_eq!(titles.into_inner(), ["last"]);
    }

    #[test]
    fn start_worker_strips_inherited_mimalloc_overrides() {
        use std::io::Read;

        const ROLE: &str = "TERM41_TEST_LUA_MIMALLOC_ENV_ROLE";
        const WORKER_ENV: &str = "TERM41_TEST_LUA_MIMALLOC_ENV_EXE";
        const TEST_ARGS: [&str; 2] = [
            "--exact",
            "worker::supervisor::pipe_tests::start_worker_strips_inherited_mimalloc_overrides",
        ];
        match std::env::var(ROLE).as_deref() {
            Ok("broker") => {
                assert_eq!(
                    std::env::var_os("MIMALLOC_ARENA_RESERVE").as_deref(),
                    Some(std::ffi::OsStr::new("2G"))
                );
                assert_eq!(
                    std::env::var_os("mimalloc_reserve_os_memory").as_deref(),
                    Some(std::ffi::OsStr::new("1G"))
                );
                let worker_exe = PathBuf::from(std::env::var_os(WORKER_ENV).unwrap());
                let mut child = start_worker(
                    &worker_exe,
                    Path::new("test.lua"),
                    ScriptPermissions::default(),
                )
                .unwrap();
                let mut stdout = String::new();
                child
                    .child
                    .stdout
                    .take()
                    .unwrap()
                    .read_to_string(&mut stdout)
                    .unwrap();
                let status = child.child.wait().unwrap();
                assert!(status.success(), "{status}");
                assert_eq!(stdout.trim(), "||yes");
            }
            Err(_) => {
                let directory = tempfile::tempdir().unwrap();
                let executable = test_worker(
                    directory.path(),
                    "printf '%s|%s|%s\\n' \"${MIMALLOC_ARENA_RESERVE-}\" \
                     \"${mimalloc_reserve_os_memory-}\" \"${TERM41_KEEP_LUA_ENV-}\"",
                );
                let output = Command::new(std::env::current_exe().unwrap())
                    .args(TEST_ARGS)
                    .env(ROLE, "broker")
                    .env(WORKER_ENV, &executable)
                    .env("MIMALLOC_ARENA_RESERVE", "2G")
                    .env("mimalloc_reserve_os_memory", "1G")
                    .env("TERM41_KEEP_LUA_ENV", "yes")
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success() && stdout.contains("1 passed;"),
                    "{stdout}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Ok(role) => panic!("unexpected test role: {role}"),
        }
    }
}
