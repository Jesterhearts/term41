use std::io;
use std::io::Read;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use config41::Config;
use parking_lot::Condvar;
use parking_lot::Mutex;
use protocol41::ChildExit;
use protocol41::child_exit::Status;
use pty_pipe41::PollingPty;
use rustix::event::EventfdFlags;
use rustix::event::PollFd;
use rustix::event::PollFlags;
use rustix::event::Timespec;
use rustix::event::eventfd;
use rustix::event::poll;
use rustix::io::Errno;
use terminal41::Terminal;
use terminal41::TerminalProcessor;
use terminal41::pane::CellSize;
use terminal41::pane::PaneRequest;
use terminal41::pane::spawn_polling_pane;

const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const REPLY_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_REPLY_BYTES: usize = 64 * 1024;

pub(super) struct Pane(Arc<PaneShared>);

struct PaneShared {
    state: Mutex<PaneState>,
    finished: Condvar,
    reply_failed: AtomicBool,
}

struct PaneState {
    terminal: Terminal,
    exit: Option<ChildExit>,
    close_signal: Option<Arc<OwnedFd>>,
    close_error: Option<io::ErrorKind>,
}

impl Pane {
    pub(super) fn spawn(
        request: PaneRequest,
        config: &Config,
        cell_size: CellSize,
    ) -> io::Result<Self> {
        let close_signal = Arc::new(eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)?);
        let worker_signal = close_signal.clone();
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("pane-worker".into())
            .spawn(move || {
                if let Ok((shared, pty)) = start_rx.recv() {
                    run_pane(shared, pty, worker_signal);
                }
            })?;
        let (mut terminal, pty) = spawn_polling_pane(request, config, cell_size)?;
        terminal.set_view_hidden(true);
        let shared = Arc::new(PaneShared {
            state: Mutex::new(PaneState {
                terminal,
                exit: None,
                close_signal: Some(close_signal),
                close_error: None,
            }),
            finished: Condvar::new(),
            reply_failed: AtomicBool::new(false),
        });
        start_tx
            .send((shared.clone(), pty))
            .map_err(|_| io::Error::other("Pane worker did not start"))?;
        Ok(Self(shared))
    }

    pub(super) fn status(&self) -> (Option<String>, Option<ChildExit>, bool) {
        let state = self.0.state.lock();
        let title = state
            .terminal
            .metadata
            .current_title
            .as_ref()
            .map(|title| title.chars().take(256).collect());
        (
            title,
            state.exit.clone(),
            self.0.reply_failed.load(Ordering::Acquire),
        )
    }

    pub(super) fn is_finished(&self) -> bool {
        self.0
            .state
            .lock()
            .exit
            .as_ref()
            .is_some_and(child_was_reaped)
    }

    /// Finish cleanup before acknowledging an explicit close.
    pub(super) fn close(&self) -> io::Result<()> {
        let mut state = self.0.state.lock();
        if let Some(exit) = &state.exit {
            return close_result(exit);
        }
        state.close_error = None;
        let signal = state
            .close_signal
            .as_ref()
            .expect("unfinished pane has a close signal");
        loop {
            match rustix::io::write(signal.as_ref(), &1u64.to_ne_bytes()) {
                Ok(_) | Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        while state.exit.is_none() && state.close_error.is_none() {
            if self.0.finished.wait_until(&mut state, deadline).timed_out()
                && state.exit.is_none()
                && state.close_error.is_none()
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Child is still closing",
                ));
            }
        }
        if state.exit.is_none()
            && let Some(kind) = state.close_error
        {
            return Err(io::Error::new(kind, "Could not terminate the child"));
        }
        close_result(
            state
                .exit
                .as_ref()
                .expect("close completed with an exit status"),
        )
    }
}

fn child_was_reaped(exit: &ChildExit) -> bool {
    matches!(exit.status, Some(Status::ExitCode(_) | Status::Signal(_)))
}

fn close_result(exit: &ChildExit) -> io::Result<()> {
    if child_was_reaped(exit) {
        Ok(())
    } else {
        Err(io::Error::other("Could not confirm that the child exited"))
    }
}

fn exit_status(status: pty_pipe41::ExitStatus) -> Status {
    match status.signal() {
        Some(signal) => Status::Signal(signal.to_owned()),
        None => Status::ExitCode(status.exit_code()),
    }
}

fn run_pane(
    shared: Arc<PaneShared>,
    mut pty: PollingPty,
    close_signal: Arc<OwnedFd>,
) {
    let exit = match drive_pane(&shared, &mut pty, &close_signal) {
        Ok(exit) => exit,
        Err(error) => {
            eprintln!("term41d pane worker failed: {error}");
            let status = pty
                .terminate_and_wait()
                .map(exit_status)
                .unwrap_or(Status::WaitFailed(true));
            ChildExit {
                status: Some(status),
                output_incomplete: true,
            }
        }
    };
    drop(pty);
    drop(close_signal);
    // Publish status only after releasing the PTY, child handle and hooks.
    {
        let mut state = shared.state.lock();
        state.close_signal = None;
        state.exit = Some(exit);
    }
    shared.finished.notify_all();
}

fn drive_pane(
    shared: &PaneShared,
    pty: &mut PollingPty,
    close_signal: &OwnedFd,
) -> io::Result<ChildExit> {
    let mut parser = TerminalProcessor::new();
    let mut buffer = [0; pty_pipe41::MAX_READ_CHUNK];
    let mut replies = PendingReplies::default();
    let mut drain_deadline = None;
    let mut output_finished = None;
    let mut child_status = None;
    let mut closing = false;

    loop {
        if take_close_signal(close_signal)? && !closing {
            match pty.terminate() {
                Ok(()) => closing = true,
                Err(error) => {
                    shared.state.lock().close_error = Some(error.kind());
                    shared.finished.notify_all();
                }
            }
        }
        if child_status.is_none()
            && let Some(status) = pty.try_wait()?
        {
            child_status = Some(exit_status(status));
            drain_deadline = Some(Instant::now() + DRAIN_TIMEOUT);
        }
        if (closing || child_status.is_some()) && replies.deadline.is_some() {
            replies.clear();
            if !closing {
                shared.reply_failed.store(true, Ordering::Release);
            }
        }
        if child_status.is_some()
            && (closing
                || output_finished.is_some()
                || drain_deadline.is_some_and(|end| Instant::now() >= end))
        {
            return Ok(ChildExit {
                status: child_status,
                output_incomplete: output_finished != Some(true),
            });
        }

        let mut made_progress = false;
        if !closing && output_finished.is_none() {
            match pty.read(&mut buffer) {
                Ok(0) => output_finished = Some(true),
                Ok(n) => {
                    let effects =
                        parser.process_bytes(&mut shared.state.lock().terminal, &buffer[..n]);
                    // After a failed delivery the child may have received only
                    // part of a reply. Do not append more replies to that
                    // stream.
                    if child_status.is_none()
                        && !shared.reply_failed.load(Ordering::Acquire)
                        && !replies.push(&effects.host_bytes)
                    {
                        replies.clear();
                        shared.reply_failed.store(true, Ordering::Release);
                    }
                    made_progress = true;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => output_finished = Some(false),
            }
        }

        if !closing && child_status.is_none() {
            match replies.write_to(pty) {
                Ok(progress) => made_progress |= progress,
                Err(_) => {
                    replies.clear();
                    shared.reply_failed.store(true, Ordering::Release);
                }
            }
        }
        if made_progress || (output_finished.is_some() && child_status.is_some()) {
            continue;
        }

        let mut interest = PollFlags::empty();
        if !closing && output_finished.is_none() {
            interest |= PollFlags::IN;
        }
        if replies.deadline.is_some() {
            interest |= PollFlags::OUT;
        }
        wait_for_pane(
            pty,
            close_signal,
            interest,
            child_status.is_none(),
            [drain_deadline, replies.deadline]
                .into_iter()
                .flatten()
                .min(),
        )?;
    }
}

fn take_close_signal(fd: &OwnedFd) -> io::Result<bool> {
    loop {
        match rustix::io::read(fd, &mut [0; 8]) {
            Ok(_) => return Ok(true),
            Err(Errno::AGAIN) => return Ok(false),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

fn wait_for_pane(
    pty: &PollingPty,
    close_signal: &OwnedFd,
    interest: PollFlags,
    child_running: bool,
    deadline: Option<Instant>,
) -> io::Result<()> {
    let mut fds: [PollFd<'_>; 3] =
        std::array::from_fn(|_| PollFd::new(close_signal, PollFlags::IN));
    let mut count = 1;
    if !interest.is_empty() {
        fds[count] = PollFd::new(pty, interest);
        count += 1;
    }
    if child_running {
        fds[count] = PollFd::from_borrowed_fd(pty.child_fd(), PollFlags::IN);
        count += 1;
    }
    let timeout = deadline
        .map(|end| Timespec::try_from(end.saturating_duration_since(Instant::now())))
        .transpose()
        .map_err(io::Error::other)?;
    match poll(&mut fds[..count], timeout.as_ref()) {
        Ok(_) | Err(Errno::INTR) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[derive(Default)]
struct PendingReplies {
    bytes: Vec<u8>,
    sent: usize,
    deadline: Option<Instant>,
}

impl PendingReplies {
    fn push(
        &mut self,
        bytes: &[u8],
    ) -> bool {
        if bytes.is_empty() {
            return true;
        }
        if self.bytes.len() - self.sent + bytes.len() > MAX_REPLY_BYTES {
            return false;
        }
        if self.bytes.len() + bytes.len() > MAX_REPLY_BYTES {
            drop(self.bytes.drain(..self.sent));
            self.sent = 0;
        }
        self.deadline
            .get_or_insert_with(|| Instant::now() + REPLY_TIMEOUT);
        self.bytes.extend_from_slice(bytes);
        true
    }

    fn write_to(
        &mut self,
        pty: &mut impl Write,
    ) -> io::Result<bool> {
        let Some(deadline) = self.deadline else {
            return Ok(false);
        };
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match pty.write(&self.bytes[self.sent..]) {
            Ok(0) => Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                self.sent += n;
                if self.sent == self.bytes.len() {
                    self.clear();
                }
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.sent = 0;
        self.deadline = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_reply_expires_without_replaying_written_bytes() {
        let mut replies = PendingReplies::default();
        assert!(replies.push(b"first reply"));
        let mut prefix = [0; 5];
        assert!(replies.write_to(&mut prefix.as_mut_slice()).unwrap());
        assert_eq!(&prefix, b"first");
        replies.deadline = Some(Instant::now());

        let mut output = Vec::new();
        assert_eq!(
            replies.write_to(&mut output).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(output.is_empty());
        assert_eq!(&replies.bytes[replies.sent..], b" reply");
    }
}
