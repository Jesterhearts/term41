//! Admit, order and coalesce requests independently of platform execution.

use std::collections::VecDeque;
use std::sync::Condvar;
use std::sync::Mutex;
use std::time::Instant;

use super::Request;
use crate::ClipboardKind;
use crate::WriteAdmissionError;
use crate::mime::Operation;

impl Request {
    fn write_info(&self) -> Option<WriteInfo> {
        let (kinds, deadline) = match self {
            Self::Formats(kind, Operation::Write(_), _, deadline) => {
                (std::slice::from_ref(kind), deadline)
            }
            Self::SetText(kind, _, _, deadline) => (std::slice::from_ref(kind), deadline),
            Self::SetSelections(write, deadline) => (write.kinds.as_slice(), deadline),
            Self::SetPrimarySelection(_, deadline) => (&[ClipboardKind::Primary][..], deadline),
            _ => return None,
        };
        Some(WriteInfo {
            deadline: *deadline,
            selections: [
                kinds.contains(&ClipboardKind::Clipboard),
                kinds.contains(&ClipboardKind::Primary),
            ],
        })
    }

    fn read_info(&self) -> Option<(ClipboardKind, Instant)> {
        match self {
            Self::GetText(kind, _, deadline)
            | Self::Paste(kind, _, _, deadline)
            | Self::Formats(kind, Operation::Read(_) | Operation::List, _, deadline) => {
                Some((*kind, *deadline))
            }
            _ => None,
        }
    }

    fn active_info(&self) -> ActiveInfo {
        if let Some(write) = self.write_info() {
            ActiveInfo::Write(write)
        } else if let Self::GetEncodedImage(_, deadline) | Self::GetImage(_, deadline) = self {
            ActiveInfo::Image(*deadline)
        } else {
            ActiveInfo::Other
        }
    }
}

#[derive(Clone, Copy)]
struct WriteInfo {
    deadline: Instant,
    selections: [bool; 2],
}

#[derive(Clone, Copy, Default)]
enum ActiveInfo {
    #[default]
    Other,
    Write(WriteInfo),
    Image(Instant),
}

impl ActiveInfo {
    fn write(self) -> Option<WriteInfo> {
        match self {
            Self::Write(write) => Some(write),
            Self::Other | Self::Image(_) => None,
        }
    }

    fn queueable_deadline(self) -> Option<Instant> {
        match self {
            Self::Write(write) => Some(write.deadline),
            Self::Image(deadline) => Some(deadline),
            Self::Other => None,
        }
    }
}

struct QueuedEntry {
    request: Request,
    ordered_after_copy: bool,
}

#[derive(Default)]
pub(super) struct Scheduler {
    state: Mutex<SchedulerState>,
    ready: Condvar,
}

#[derive(Default)]
enum ActiveRequest {
    #[default]
    Idle,
    Ready(Request),
    Running(ActiveInfo),
}

impl ActiveRequest {
    fn info(&self) -> ActiveInfo {
        match self {
            Self::Idle => ActiveInfo::Other,
            Self::Ready(request) => request.active_info(),
            Self::Running(info) => *info,
        }
    }
}

pub(super) type ScheduledRequest = (Request, bool);

#[derive(Default)]
struct SchedulerState {
    active: ActiveRequest,
    closed: bool,
    // Bounded FIFO holding at most one queued ordered write, one deferred
    // read, and trailing coalesced automatic primary-selection copies between
    // them (max length 5).
    queue: VecDeque<QueuedEntry>,
}

impl SchedulerState {
    fn stopped() -> Self {
        Self {
            closed: true,
            ..Self::default()
        }
    }

    fn pending_write_deadline(&self) -> Option<Instant> {
        self.active
            .info()
            .write()
            .into_iter()
            .chain(
                self.queue
                    .iter()
                    .filter_map(|entry| entry.request.write_info()),
            )
            .map(|write| write.deadline)
            .max()
    }

    fn admit(
        &mut self,
        request: Request,
        read_after_write: bool,
        now: Instant,
    ) -> Result<(), (WriteAdmissionError, Request)> {
        if self.closed {
            return Err((WriteAdmissionError::Stopped, request));
        }
        let ordered_write = matches!(
            request,
            Request::SetSelections(..) | Request::Formats(_, Operation::Write(_), ..)
        );
        if ordered_write
            && request
                .write_info()
                .is_some_and(|info| now >= info.deadline)
        {
            return Err((WriteAdmissionError::Expired, request));
        }
        if matches!(self.active, ActiveRequest::Idle) {
            self.active = ActiveRequest::Ready(request);
            return Ok(());
        }
        if matches!(request, Request::SetPrimarySelection(..)) {
            if let Some(back) = self.queue.back_mut()
                && matches!(back.request, Request::SetPrimarySelection(..))
            {
                back.request = request;
            } else {
                self.queue.push_back(QueuedEntry {
                    request,
                    ordered_after_copy: false,
                });
            }
            return Ok(());
        }
        if ordered_write
            && self
                .active
                .info()
                .queueable_deadline()
                .is_some_and(|deadline| now < deadline)
            && !self
                .queue
                .iter()
                .any(|entry| !matches!(entry.request, Request::SetPrimarySelection(..)))
        {
            self.queue.push_back(QueuedEntry {
                request,
                ordered_after_copy: false,
            });
            return Ok(());
        }
        let read_queueable_deadline = self
            .pending_write_deadline()
            .into_iter()
            .chain(self.active.info().queueable_deadline())
            .max();
        if read_after_write
            && let Some((kind, _)) = request.read_info()
            && !self
                .queue
                .iter()
                .any(|entry| entry.request.read_info().is_some())
            && read_queueable_deadline.is_some_and(|deadline| now < deadline)
        {
            let index = kind.index();
            // Waiting for unrelated writes must not carry over the outcome
            // of a copy that finished before this read was admitted.
            let ordered_after_copy = self
                .active
                .info()
                .write()
                .into_iter()
                .chain(
                    self.queue
                        .iter()
                        .filter_map(|entry| entry.request.write_info()),
                )
                .any(|write| write.selections[index]);
            self.queue.push_back(QueuedEntry {
                request,
                ordered_after_copy,
            });
            return Ok(());
        }
        Err((WriteAdmissionError::Busy, request))
    }

    fn take_ready(&mut self) -> Option<Request> {
        if !matches!(self.active, ActiveRequest::Ready(..)) {
            return None;
        }
        let ActiveRequest::Ready(request) = std::mem::take(&mut self.active) else {
            unreachable!();
        };
        self.active = ActiveRequest::Running(request.active_info());
        Some(request)
    }

    fn finish_and_pop(
        &mut self,
        now: Instant,
    ) -> (Option<ScheduledRequest>, Option<Request>) {
        let mut expired = None;
        while let Some(entry) = self.queue.pop_front() {
            if let Some((_, deadline)) = entry.request.read_info()
                && now >= deadline
            {
                expired = Some(entry.request);
                continue;
            }
            self.active = ActiveRequest::Running(entry.request.active_info());
            return (Some((entry.request, entry.ordered_after_copy)), expired);
        }
        self.active = ActiveRequest::Idle;
        (None, expired)
    }
}

impl Scheduler {
    pub(super) fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_one();
    }

    pub(super) fn abandon(&self) {
        let abandoned = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *state, SchedulerState::stopped())
        };
        // Dropping a request can also drop user data. Release the lock first.
        drop(abandoned);
    }

    pub(super) fn pending_write_deadline(&self) -> Option<Instant> {
        self.state.lock().unwrap().pending_write_deadline()
    }

    pub(super) fn admit(
        &self,
        request: Request,
        read_after_write: bool,
    ) -> Result<(), (WriteAdmissionError, Request)> {
        let mut state = self.state.lock().unwrap();
        state.admit(request, read_after_write, Instant::now())?;
        if matches!(state.active, ActiveRequest::Ready(..)) {
            self.ready.notify_one();
        }
        Ok(())
    }

    pub(super) fn finish_and_pop(&self) -> (Option<ScheduledRequest>, Option<Request>) {
        self.state.lock().unwrap().finish_and_pop(Instant::now())
    }

    #[cfg(test)]
    pub(super) fn take_ready(&self) -> Option<Request> {
        self.state.lock().unwrap().take_ready()
    }

    pub(super) fn wait_for_request(&self) -> Option<Request> {
        let mut state = self
            .ready
            .wait_while(self.state.lock().unwrap(), |state| {
                !state.closed && !matches!(state.active, ActiveRequest::Ready(..))
            })
            .unwrap();
        state.take_ready()
    }
}
