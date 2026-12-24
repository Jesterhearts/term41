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

use super::ScriptFile;
use super::ScriptInput;
use super::ScriptOutput;
use crate::sandbox::INSTRUCTION_CHECKS_PER_CALL;
use crate::sandbox::install_instruction_limit;
use crate::sandbox::sandboxed_lua;
use crate::terminal_api::ScriptContext;
use crate::terminal_api::call_update;
use crate::terminal_api::context_output;
use crate::terminal_api::install_terminal_module;
use crate::terminal_api::set_latest_script_input;

#[cfg(windows)]
mod windows_job;
#[cfg(windows)]
const START_WORKER: u8 = b'\n';

const WORKER_ARG: &str = "--internal-lua-worker";
const WORKER_DEADLINE: Duration = Duration::from_secs(3);
const IDLE_UPDATE_INTERVAL: Duration = Duration::from_secs(1);
const CHECK_INTERVAL: Duration = Duration::from_millis(20);
const MAX_MESSAGE_BYTES: u64 = 128 * 1024;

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
        || updates.try_recv(),
        report,
        input_consumed,
    ))
}

pub(super) async fn supervise_async(
    executable: &Path,
    script_path: &Path,
    source: String,
    permissions: ScriptPermissions,
    updates: impl FnMut() -> Result<ScriptInput, mpsc::TryRecvError>,
    report: &impl Fn(ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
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
    updates: impl FnMut() -> Result<ScriptInput, mpsc::TryRecvError>,
    report: &impl Fn(ScriptOutput),
    input_consumed: &impl Fn(),
) -> io::Result<()> {
    let input = ChildStdin::from_std(child.child.stdin.take().expect("piped worker input"))?;
    let output = ChildStdout::from_std(child.child.stdout.take().expect("piped worker output"))?;
    let (input_tx, input_rx) = pipe::channel(1);
    let (output_tx, mut output_rx) = pipe::channel(1);
    let writer = tokio::spawn(write_inputs(input, source, input_rx));
    let reader = tokio::spawn(read_outputs(output, output_tx));
    let result = supervise_channels(
        updates,
        &input_tx,
        &mut output_rx,
        report,
        input_consumed,
        Instant::now,
    )
    .await;
    writer.abort();
    reader.abort();
    result
}

async fn write_inputs(
    mut input: ChildStdin,
    source: String,
    mut requests: pipe::Receiver<ScriptInput>,
) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let length = u32::try_from(source.len()).map_err(io::Error::other)?;
    input.write_u32_le(length).await?;
    input.write_all(source.as_bytes()).await?;
    while let Some(message) = requests.recv().await {
        let mut bytes = serde_json::to_vec(&message)?;
        bytes.push(b'\n');
        input.write_all(&bytes).await?;
    }
    Ok(())
}

async fn read_outputs(
    output: ChildStdout,
    replies: pipe::Sender<(Instant, Option<ScriptOutput>)>,
) -> io::Result<()> {
    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncReadExt;
    let mut output = tokio::io::BufReader::new(output);
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = (&mut output)
            .take(MAX_MESSAGE_BYTES + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if count == 0 {
            return Ok(());
        }
        validate_frame(&line)?;
        let received = Instant::now();
        if replies
            .send((received, serde_json::from_slice(&line)?))
            .await
            .is_err()
        {
            return Ok(());
        }
    }
}

async fn supervise_channels(
    mut updates: impl FnMut() -> Result<ScriptInput, mpsc::TryRecvError>,
    input_tx: &pipe::Sender<ScriptInput>,
    output_rx: &mut pipe::Receiver<(Instant, Option<ScriptOutput>)>,
    report: &impl Fn(ScriptOutput),
    input_consumed: &impl Fn(),
    mut now: impl FnMut() -> Instant,
) -> io::Result<()> {
    let mut next = None;
    let mut last_input: Option<ScriptInput> = None;
    let mut next_periodic_update = None;
    let mut deadline = None;
    loop {
        let mut received = false;
        loop {
            match updates() {
                Ok(input) => {
                    next = Some(input);
                    received = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if received {
            input_consumed();
        }
        let now = now();
        // Send only one request at a time. The worker waits for the next
        // snapshot between calls, so idle time never uses its execution budget.
        if deadline.is_none() {
            if next.is_none() && next_periodic_update.is_some_and(|at| at <= now) {
                next.clone_from(&last_input);
            }
            if let Some(input) = next.take() {
                match input_tx.try_send(input.clone()) {
                    Ok(()) => {
                        // The first request loads the script. Run its first
                        // update immediately after it finishes loading.
                        next_periodic_update = Some(if last_input.is_none() {
                            now
                        } else {
                            now + IDLE_UPDATE_INTERVAL
                        });
                        last_input = Some(input);
                        deadline = Some(now + WORKER_DEADLINE);
                    }
                    Err(pipe::error::TrySendError::Full(_)) => next = Some(input),
                    Err(pipe::error::TrySendError::Closed(_)) => {}
                }
            }
        }
        match receive_worker_output(output_rx, deadline, now).await? {
            WorkerReply::Update(output) => {
                deadline = None;
                report(output);
            }
            WorkerReply::Finished => return Ok(()),
            WorkerReply::Pending => {}
        }
    }
}

#[derive(Debug)]
enum WorkerReply {
    Update(ScriptOutput),
    Finished,
    Pending,
}

async fn receive_worker_output(
    output: &mut pipe::Receiver<(Instant, Option<ScriptOutput>)>,
    deadline: Option<Instant>,
    now: Instant,
) -> io::Result<WorkerReply> {
    let remaining = deadline.map_or(CHECK_INTERVAL, |at| at.saturating_duration_since(now));
    // A zero-duration receive still checks for replies that arrived while
    // the supervisor was not scheduled.
    match tokio::time::timeout(remaining.min(CHECK_INTERVAL), output.recv()).await {
        Ok(Some((received_at, _))) if deadline.is_some_and(|at| received_at > at) => {
            Err(worker_timeout())
        }
        Ok(Some((_, Some(output)))) => Ok(WorkerReply::Update(output)),
        Ok(Some((_, None))) => Ok(WorkerReply::Finished),
        Err(_) if remaining.is_zero() => Err(worker_timeout()),
        Err(_) => Ok(WorkerReply::Pending),
        Ok(None) => Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "Lua worker stopped without reporting completion",
        )),
    }
}

fn worker_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Lua worker exceeded its time limit",
    )
}

#[cfg(test)]
#[test]
fn lua_execution_budget_starts_with_the_first_forwarded_snapshot() {
    let startup = Instant::now();
    let snapshot = startup + WORKER_DEADLINE * 2;
    let deadline = snapshot + WORKER_DEADLINE;
    for received_at in [deadline, deadline + Duration::from_nanos(1)] {
        let (send_update, updates) = mpsc::channel();
        let (input_tx, mut worker_inputs) = pipe::channel(1);
        let (send_reply, mut replies) = pipe::channel(1);
        let mut timestamps = [startup, snapshot, received_at].into_iter();
        let result = runtime41::io_runtime()
            .unwrap()
            .block_on(supervise_channels(
                || updates.try_recv(),
                &input_tx,
                &mut replies,
                &|_| panic!("unexpected script output"),
                &|| {},
                || {
                    let now = timestamps.next().expect("worker should have finished");
                    if now == startup {
                        // The first poll starts idle. The snapshot arrives
                        // during that poll.
                        send_update.send(ScriptInput::default()).unwrap();
                    }
                    if now == received_at {
                        worker_inputs.try_recv().unwrap();
                        send_reply.try_send((received_at, None)).unwrap();
                    }
                    now
                },
            ));
        if received_at == deadline {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        }
    }
}

#[cfg(test)]
#[test]
fn periodic_lua_calls_get_a_full_budget_after_idle() {
    let started = Instant::now();
    let first_update = started + Duration::from_millis(20);
    let periodic_update = first_update + IDLE_UPDATE_INTERVAL;
    for duration in [
        WORKER_DEADLINE - Duration::from_millis(500),
        WORKER_DEADLINE + Duration::from_nanos(1),
    ] {
        let (send_update, updates) = mpsc::channel();
        let (input_tx, mut worker_inputs) = pipe::channel(1);
        let (send_reply, mut replies) = pipe::channel(1);
        let initial = ScriptInput::default();
        let changed = ScriptInput {
            tab_id: 1,
            ..ScriptInput::default()
        };
        send_update.send(initial.clone()).unwrap();
        let report_count = std::cell::Cell::new(0);
        let mut poll = 0;
        let result = runtime41::io_runtime()
            .unwrap()
            .block_on(supervise_channels(
                || updates.try_recv(),
                &input_tx,
                &mut replies,
                &|_| report_count.set(report_count.get() + 1),
                &|| {},
                || {
                    poll += 1;
                    let reply = |at| {
                        send_reply
                            .try_send((at, Some(ScriptOutput::default())))
                            .unwrap();
                        at
                    };
                    match poll {
                        1 => started,
                        2 => {
                            assert_eq!(worker_inputs.try_recv().unwrap(), initial);
                            reply(started + Duration::from_millis(10))
                        }
                        3 => first_update,
                        4 => {
                            assert_eq!(worker_inputs.try_recv().unwrap(), initial);
                            reply(first_update + Duration::from_millis(10))
                        }
                        5 => periodic_update - Duration::from_millis(1),
                        6 => {
                            assert_eq!(
                                worker_inputs.try_recv(),
                                Err(pipe::error::TryRecvError::Empty)
                            );
                            periodic_update
                        }
                        7 => {
                            assert_eq!(worker_inputs.try_recv().unwrap(), initial);
                            send_update.send(changed.clone()).unwrap();
                            periodic_update + Duration::from_millis(10)
                        }
                        8 => periodic_update + Duration::from_millis(20),
                        9 => {
                            assert_eq!(
                                worker_inputs.try_recv(),
                                Err(pipe::error::TryRecvError::Empty)
                            );
                            reply(periodic_update + duration)
                        }
                        10 => periodic_update + duration,
                        11 => {
                            assert_eq!(worker_inputs.try_recv().unwrap(), changed);
                            let finished = periodic_update + duration + Duration::from_millis(10);
                            send_reply.try_send((finished, None)).unwrap();
                            finished
                        }
                        _ => panic!("worker should have finished"),
                    }
                },
            ));
        if duration <= WORKER_DEADLINE {
            result.unwrap();
            assert_eq!(report_count.get(), 3);
        } else {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert_eq!(report_count.get(), 2);
        }
    }
}

#[cfg(test)]
#[test]
fn a_late_supervisor_distinguishes_on_time_output_from_a_missed_deadline() {
    let (send, mut replies) = pipe::channel(1);
    let now = Instant::now();
    let deadline = now - Duration::from_millis(10);
    send.try_send((deadline, Some(ScriptOutput::default())))
        .unwrap();
    assert!(matches!(
        runtime41::io_runtime()
            .unwrap()
            .block_on(receive_worker_output(&mut replies, Some(deadline), now)),
        Ok(WorkerReply::Update(_))
    ));
    send.try_send((now, Some(ScriptOutput::default()))).unwrap();
    assert_eq!(
        runtime41::io_runtime()
            .unwrap()
            .block_on(receive_worker_output(&mut replies, Some(deadline), now))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(
        runtime41::io_runtime()
            .unwrap()
            .block_on(receive_worker_output(&mut replies, Some(deadline), now))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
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
    if length > super::MAX_SCRIPT_SOURCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "script exceeds the source size limit",
        ));
    }
    let mut source = vec![0; length];
    input.read_exact(&mut source)?;
    String::from_utf8(source).map_err(io::Error::other)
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
            .take(MAX_MESSAGE_BYTES + 1)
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
    if line.len() as u64 > MAX_MESSAGE_BYTES || line.last() != Some(&b'\n') {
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

    if !publish(context_output(&context, None)) {
        return;
    }
    while let Ok(input) = rx.recv() {
        set_latest_script_input(&context, input);
        budget.set(INSTRUCTION_CHECKS_PER_CALL);
        let result = call_update(&lua);
        let exhausted = budget.get() == 0;
        let error = result.err().map(|e| e.to_string());
        if !publish(context_output(&context, error)) || exhausted {
            break;
        }
    }
}
