use std::ffi::OsString;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use config41::ScriptPermissions;
use mlua::chunk::ChunkMode;
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::process::ChildStdin;
use tokio::process::ChildStdout;
use tokio::sync::mpsc as pipe;
use tokio::time::Instant as AsyncInstant;

use super::ScriptFile;
use super::ScriptInput;
use super::ScriptOutput;
use crate::sandbox::INSTRUCTION_CHECKS_PER_CALL;
use crate::sandbox::install_instruction_limit;
use crate::sandbox::sandboxed_lua;
use crate::terminal_api::ScriptContext;
use crate::terminal_api::context_output;
use crate::terminal_api::install_terminal_module;
use crate::terminal_api::update_script_output;

#[cfg(windows)]
mod windows_job;
#[cfg(windows)]
const START_WORKER: u8 = b'\n';

const WORKER_ARG: &str = "--internal-lua-worker";
const WORKER_DEADLINE: Duration = Duration::from_secs(3);
const IDLE_UPDATE_INTERVAL: Duration = Duration::from_secs(1);
const MAX_MESSAGE_BYTES: usize = 128 * 1024;

type TimedReply = io::Result<(AsyncInstant, Option<ScriptOutput>)>;

struct InputFrame(Vec<u8>);

impl InputFrame {
    fn encode(input: &ScriptInput) -> serde_json::Result<Self> {
        let mut frame = Self(Vec::new());
        serde_json::to_writer(&mut frame, input)?;
        frame.0.push(b'\n');
        Ok(frame)
    }
}

impl Write for InputFrame {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        // The frame limit includes the newline. Limit the encoded bytes as
        // they are written, since JSON escaping can grow a short input.
        if bytes.len() + self.0.len() >= MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "Lua worker snapshot exceeds the 128 KiB frame limit",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) trait Updates {
    async fn recv(&mut self) -> Option<ScriptInput>;
    fn try_recv(&mut self) -> Result<ScriptInput, pipe::error::TryRecvError>;
}

impl Updates for pipe::Receiver<ScriptInput> {
    async fn recv(&mut self) -> Option<ScriptInput> {
        pipe::Receiver::recv(self).await
    }

    fn try_recv(&mut self) -> Result<ScriptInput, pipe::error::TryRecvError> {
        pipe::Receiver::try_recv(self)
    }
}

impl Updates for &mpsc::Receiver<ScriptInput> {
    async fn recv(&mut self) -> Option<ScriptInput> {
        loop {
            match mpsc::Receiver::try_recv(self) {
                Ok(input) => return Some(input),
                Err(mpsc::TryRecvError::Disconnected) => return None,
                Err(mpsc::TryRecvError::Empty) => {
                    // The public blocking API borrows a std receiver, which
                    // cannot wake an async task or move to a bridge thread.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }

    fn try_recv(&mut self) -> Result<ScriptInput, pipe::error::TryRecvError> {
        mpsc::Receiver::try_recv(self).map_err(|error| match error {
            mpsc::TryRecvError::Empty => pipe::error::TryRecvError::Empty,
            mpsc::TryRecvError::Disconnected => pipe::error::TryRecvError::Disconnected,
        })
    }
}

/// Run one worker until its input closes or supervision fails.
/// This blocks the calling thread and must run outside a Tokio runtime.
pub fn supervise(
    executable: &Path,
    script_path: &Path,
    source: String,
    permissions: ScriptPermissions,
    updates: &mpsc::Receiver<ScriptInput>,
    report: &impl Fn(ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
    runtime41::io_runtime()?.block_on(supervise_async(
        executable,
        script_path,
        source,
        permissions,
        updates,
        report,
        input_consumed,
    ))
}

pub(super) async fn supervise_async(
    executable: &Path,
    script_path: &Path,
    source: String,
    permissions: ScriptPermissions,
    updates: impl Updates,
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
    updates: impl Updates,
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
    mut updates: impl Updates,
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
                                tab_id: input.tab_id,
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
    updates: &mut impl Updates,
    next: &mut Option<ScriptInput>,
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

#[cfg(test)]
fn decode_input_frame(frame: &InputFrame) -> ScriptInput {
    let mut input = None;
    read_messages(frame.0.as_slice(), |_, snapshot| {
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
        updates,
        &input_tx,
        &mut replies,
        &|_| panic!("unexpected script output"),
        &input_consumed,
    );
    let worker = async {
        tokio::time::sleep(WORKER_DEADLINE * 2).await;
        assert!(!consumed.get());
        assert!(worker_inputs.is_empty());
        send_update.send(ScriptInput::default()).await.unwrap();
        let frame = worker_inputs.recv().await.unwrap();
        assert_eq!(decode_input_frame(&frame), ScriptInput::default());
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
    let initial = ScriptInput::default();
    let changed = ScriptInput {
        tab_id: 1,
        ..ScriptInput::default()
    };
    send_update.try_send(initial.clone()).unwrap();
    let report_count = std::cell::Cell::new(0);
    let report = |_| report_count.set(report_count.get() + 1);
    let supervisor = supervise_channels(updates, &input_tx, &mut replies, &report, &|| {});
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
    let supervisor = supervise_channels(updates, &input_tx, &mut replies, &report, &|| {});

    let worker = async {
        let initial = ScriptInput::default();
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

        let mut rejected = ScriptInput {
            generation: 1,
            tab_title: Some(String::new()),
            ..initial
        };
        let overhead = InputFrame::encode(&rejected).unwrap().0.len();
        let text = rejected.tab_title.as_mut().unwrap();
        text.push_str(&"\0".repeat((MAX_MESSAGE_BYTES - overhead) / 6));
        text.push_str(&"a".repeat((MAX_MESSAGE_BYTES - overhead) % 6));
        let mut valid = rejected.clone();
        valid.generation = 2;
        rejected.tab_title.as_mut().unwrap().push('a');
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
        send_update.try_send(ScriptInput::default()).unwrap();
        let deadline = AsyncInstant::now() + WORKER_DEADLINE;
        let supervisor = supervise_channels(
            updates,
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
    send_update.try_send(ScriptInput::default()).unwrap();
    let error = runtime41::io_runtime()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(1),
                supervise_channels(
                    updates,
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
        let (_send, updates) = mpsc::channel();
        let error = supervise(
            &directory.path().join("missing-worker"),
            Path::new("test.lua"),
            " ".repeat(super::super::MAX_SCRIPT_SOURCE_BYTES + 1),
            ScriptPermissions::default(),
            &updates,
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
        let directory = tempfile::tempdir().unwrap();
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
            let executable = test_worker(
                directory.path(),
                &format!("{command}\nexec 1>&-\ncat >/dev/null"),
            );
            let (_send, updates) = mpsc::channel();
            let error = supervise(
                &executable,
                Path::new("test.lua"),
                String::new(),
                ScriptPermissions::default(),
                &updates,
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
        let (_send, updates) = mpsc::channel();
        let error = supervise(
            &executable,
            Path::new("test.lua"),
            " ".repeat(super::super::MAX_SCRIPT_SOURCE_BYTES),
            ScriptPermissions::default(),
            &updates,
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
        let (send, updates) = mpsc::channel();
        send.send(ScriptInput::default()).unwrap();
        let error = supervise(
            &executable,
            Path::new("test.lua"),
            " ".repeat(super::super::MAX_SCRIPT_SOURCE_BYTES),
            ScriptPermissions::default(),
            &updates,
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
        let (send, updates) = mpsc::channel();
        send.send(ScriptInput::default()).unwrap();
        let titles = RefCell::new(Vec::new());
        supervise(
            &executable,
            Path::new("test.lua"),
            String::new(),
            ScriptPermissions::default(),
            &updates,
            &|output| titles.borrow_mut().push(output.title.unwrap()),
            &|| {},
        )
        .unwrap();
        assert_eq!(titles.into_inner(), ["last"]);
    }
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

/// Handle a worker invocation using arguments after the executable name.
/// Return `None` for ordinary launches. Otherwise the host should exit with
/// the returned status, including on malformed worker arguments.
pub fn run_script_worker(args: &[OsString]) -> Option<std::process::ExitCode> {
    if args.first().is_none_or(|arg| arg != WORKER_ARG) {
        return None;
    }
    let [_, path, mask] = args else {
        return Some(std::process::ExitCode::FAILURE);
    };
    let Some(mask) = mask
        .to_str()
        .and_then(|value| value.parse::<u8>().ok())
        .filter(|&mask| mask <= 15)
    else {
        return Some(std::process::ExitCode::FAILURE);
    };
    let path = PathBuf::from(path);
    let script = ScriptFile {
        name: path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        path,
    };
    #[cfg(windows)]
    {
        let mut signal = [0];
        if io::stdin().read_exact(&mut signal).is_err() || signal[0] != START_WORKER {
            return Some(std::process::ExitCode::FAILURE);
        }
    }
    #[cfg(unix)]
    if watch_owner().is_err() {
        return Some(std::process::ExitCode::FAILURE);
    }
    let source = match read_source(io::stdin().lock()) {
        Ok(source) => source,
        Err(_) => return Some(std::process::ExitCode::FAILURE),
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    let input_failed = Arc::new(AtomicBool::new(false));
    let reader_failed = input_failed.clone();
    if thread::Builder::new()
        .spawn(move || {
            if read_messages(io::stdin(), |_, input| sender.send(input).is_ok()).is_err() {
                reader_failed.store(true, Ordering::Release);
            }
        })
        .is_err()
    {
        return Some(std::process::ExitCode::FAILURE);
    }
    let mut stdout = io::stdout().lock();
    run_script(
        script,
        source,
        permissions_from_bits(mask),
        receiver,
        |mut output| {
            if let Some(error) = &mut output.error {
                error.truncate(error.floor_char_boundary(super::MAX_SCRIPT_TEXT_BYTES));
            }
            write_message(&mut stdout, &output).is_ok()
        },
    );
    if input_failed.load(Ordering::Acquire) {
        return Some(std::process::ExitCode::FAILURE);
    }
    // An explicit final message distinguishes script completion from a child
    // that was killed or lost its connection.
    Some(
        if write_message(&mut stdout, &None::<ScriptOutput>).is_ok() {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::FAILURE
        },
    )
}

fn read_source(mut input: impl Read) -> io::Result<String> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    validate_source_length(length)?;
    let mut source = vec![0; length];
    input.read_exact(&mut source)?;
    String::from_utf8(source).map_err(io::Error::other)
}

fn validate_source_length(length: usize) -> io::Result<()> {
    if length > super::MAX_SCRIPT_SOURCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "script exceeds the source size limit",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn watch_owner() -> io::Result<()> {
    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::process::Signal;
    use rustix::process::getpgrp;
    use rustix::process::getpid;
    use rustix::process::kill_process_group;

    let group = getpgrp();
    if group != getpid() {
        return Err(io::Error::other("Lua worker must lead its process group"));
    }
    // Looking for HUP separately from the message reader works even when
    // Lua is blocked and the input channel is full.
    thread::Builder::new()
        .name("script-owner".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut fds = [PollFd::new(&stdin, PollFlags::empty())];
            loop {
                match rustix::event::poll(&mut fds, None) {
                    Err(rustix::io::Errno::INTR) => continue,
                    Ok(_)
                        if !fds[0]
                            .revents()
                            .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) =>
                    {
                        continue;
                    }
                    _ => break,
                }
            }
            let _ = kill_process_group(group, Signal::KILL);
        })?;
    Ok(())
}

fn read_messages<T: DeserializeOwned>(
    reader: impl Read,
    mut receive: impl FnMut(Instant, T) -> bool,
) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = (&mut reader)
            .take(MAX_MESSAGE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        validate_frame(&line)?;
        let received_at = Instant::now();
        let message = serde_json::from_slice(&line)?;
        if !receive(received_at, message) {
            return Ok(());
        }
    }
}

fn validate_frame(line: &[u8]) -> io::Result<()> {
    if line.len() > MAX_MESSAGE_BYTES || line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Lua worker frame length",
        ));
    }
    Ok(())
}

fn write_message(
    mut writer: impl Write,
    message: &impl Serialize,
) -> io::Result<()> {
    serde_json::to_writer(&mut writer, message)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn permission_bits(permissions: ScriptPermissions) -> u8 {
    u8::from(permissions.filesystem)
        | u8::from(permissions.shell) << 1
        | u8::from(permissions.process_info) << 2
        | u8::from(permissions.resource_usage) << 3
}

fn permissions_from_bits(mask: u8) -> ScriptPermissions {
    ScriptPermissions {
        filesystem: mask & 1 != 0,
        shell: mask & 2 != 0,
        process_info: mask & 4 != 0,
        resource_usage: mask & 8 != 0,
    }
}

fn run_script(
    script: ScriptFile,
    source: String,
    permissions: ScriptPermissions,
    rx: mpsc::Receiver<ScriptInput>,
    mut publish: impl FnMut(ScriptOutput) -> bool,
) {
    let lua = match sandboxed_lua(permissions) {
        Ok(lua) => lua,
        Err(e) => {
            publish(ScriptOutput {
                error: Some(format!("failed to create Lua state: {e}")),
                ..ScriptOutput::default()
            });
            return;
        }
    };
    let Ok(input) = rx.recv() else {
        return;
    };
    let context = Arc::new(Mutex::new(ScriptContext::new(input)));
    if let Err(e) = install_terminal_module(&lua, context.clone(), permissions) {
        publish(ScriptOutput {
            error: Some(format!("failed to install terminal module: {e}")),
            ..ScriptOutput::default()
        });
        return;
    }
    let budget = match install_instruction_limit(&lua) {
        Ok(budget) => budget,
        Err(e) => {
            publish(context_output(&context, Some(e.to_string())));
            return;
        }
    };
    if let Err(e) = lua
        .load(&source)
        .set_mode(ChunkMode::Text)
        .set_name(&script.name)
        .exec()
    {
        publish(ScriptOutput {
            error: Some(format!("failed to load script: {e}")),
            ..ScriptOutput::default()
        });
        return;
    }

    let mut committed = context_output(&context, None);
    if !publish(committed.clone()) {
        return;
    }
    while let Ok(input) = rx.recv() {
        budget.set(INSTRUCTION_CHECKS_PER_CALL);
        let reply = match update_script_output(&lua, &context, input) {
            Ok(output) => {
                committed = output;
                committed.clone()
            }
            // Report the failure without making the previous display output
            // look current for the failed input.
            Err(error) => ScriptOutput {
                error: Some(error.to_string()),
                ..committed.clone()
            },
        };
        if !publish(reply) || budget.get() == 0 {
            break;
        }
    }
}

#[cfg(test)]
#[test]
fn a_failed_update_preserves_the_last_successful_output_and_generation() {
    use crate::StatusText;

    let (tx, rx) = mpsc::channel();
    for (generation, title) in ["startup", "good", "fail", "recover"]
        .into_iter()
        .enumerate()
    {
        tx.send(ScriptInput {
            tab_id: 1,
            generation: generation as u64,
            tab_title: Some(title.to_owned()),
            ..ScriptInput::default()
        })
        .unwrap();
    }
    drop(tx);

    let mut replies = Vec::new();
    run_script(
        ScriptFile::default(),
        r#"
        local terminal = require("terminal")
        function update()
            local title = terminal.current_tab_title()
            if title == "good" then
                terminal.set_current_tab_title("good title")
                terminal.set_status_text("good status")
            elseif title == "fail" then
                terminal.set_current_tab_title("partial title")
                error("update failed")
            end
        end
        "#
        .to_owned(),
        ScriptPermissions::default(),
        rx,
        |output| {
            replies.push(output);
            true
        },
    );
    let [_, good, failed, recovered] = replies.as_slice() else {
        panic!("expected one reply per input: {replies:?}");
    };
    assert_eq!(good.generation, 1);
    assert_eq!(good.title.as_deref(), Some("good title"));
    assert_eq!(
        good.status_text,
        Some(StatusText::Replace("good status".into()))
    );
    assert!(failed.error.as_deref().unwrap().contains("update failed"));
    assert_eq!(
        failed,
        &ScriptOutput {
            error: failed.error.clone(),
            ..good.clone()
        }
    );
    assert_eq!(
        recovered,
        &ScriptOutput {
            generation: 3,
            ..good.clone()
        }
    );
}
