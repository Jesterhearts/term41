//! Admit, order and coalesce requests independently of platform execution.

#[cfg(target_os = "linux")]
use std::sync::Arc;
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
}

struct WriteInfo {
    deadline: Instant,
    selections: [bool; 2],
}

struct DeferredRead {
    request: Request,
    deadline: Instant,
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
    Ready(Request, Option<WriteInfo>),
    Running(Option<WriteInfo>),
}

impl ActiveRequest {
    fn write(&self) -> Option<&WriteInfo> {
        match self {
            Self::Idle => None,
            Self::Ready(_, write) | Self::Running(write) => write.as_ref(),
        }
    }
}

pub(super) type ScheduledRequest = (Request, bool);

#[derive(Default)]
struct SchedulerState {
    active: ActiveRequest,
    closed: bool,
    // Automatic primary copies are coalesced until an ordered request
    // takes their slot. After that they must keep their place in the queue.
    selection_before_write: Option<(String, Instant)>,
    queued_write: Option<Request>,
    selection_before_read: Option<(String, Instant)>,
    read: Option<DeferredRead>,
    primary_selection: Option<(String, Instant)>,
    #[cfg(target_os = "linux")]
    raw_image: RawImageState,
}

impl SchedulerState {
    fn stopped() -> Self {
        Self {
            closed: true,
            ..Self::default()
        }
    }

    fn pending_write_deadline(&self) -> Option<Instant> {
        [
            self.active.write().map(|write| write.deadline),
            self.selection_before_write.as_ref().map(|(_, at)| *at),
            self.queued_write
                .as_ref()
                .and_then(Request::write_info)
                .map(|write| write.deadline),
            self.selection_before_read.as_ref().map(|(_, at)| *at),
            self.primary_selection.as_ref().map(|(_, at)| *at),
        ]
        .into_iter()
        .flatten()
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
        let write = request.write_info();
        let ordered_write = matches!(
            request,
            Request::SetSelections(..) | Request::Formats(_, Operation::Write(_), ..)
        );
        if ordered_write && write.as_ref().is_some_and(|info| now >= info.deadline) {
            return Err((WriteAdmissionError::Expired, request));
        }
        #[cfg(target_os = "linux")]
        if matches!(request, Request::BeginRawImage(..))
            && matches!(
                self.raw_image,
                RawImageState::Reading | RawImageState::Superseded
            )
        {
            return Err((WriteAdmissionError::Busy, request));
        }
        if matches!(self.active, ActiveRequest::Idle) {
            self.active = ActiveRequest::Ready(request, write);
            return Ok(());
        }
        if let Request::SetPrimarySelection(text, deadline) = request {
            self.primary_selection = Some((text, deadline));
            return Ok(());
        }
        if ordered_write
            && self
                .active
                .write()
                .is_some_and(|write| now < write.deadline)
            && self.queued_write.is_none()
            && self.read.is_none()
        {
            self.selection_before_write = self.primary_selection.take();
            self.queued_write = Some(request);
            return Ok(());
        }
        if read_after_write
            && self.read.is_none()
            && self
                .pending_write_deadline()
                .is_some_and(|deadline| now < deadline)
            && let Request::GetText(kind, _, _, deadline)
            | Request::ReadText(kind, _, deadline)
            | Request::Paste(kind, _, _, deadline)
            | Request::Formats(kind, Operation::Read(_) | Operation::List, _, deadline) =
                &request
        {
            let deadline = *deadline;
            let index = kind.index();
            // Waiting for unrelated writes must not carry over the outcome
            // of a copy that finished before this read was admitted.
            let ordered_after_copy = self
                .active
                .write()
                .is_some_and(|write| write.selections[index])
                || self
                    .queued_write
                    .as_ref()
                    .and_then(Request::write_info)
                    .is_some_and(|write| write.selections[index])
                || (*kind == ClipboardKind::Primary
                    && (self.selection_before_write.is_some() || self.primary_selection.is_some()));
            self.selection_before_read = self.primary_selection.take();
            self.read = Some(DeferredRead {
                request,
                deadline,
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
        let ActiveRequest::Ready(request, write) = std::mem::take(&mut self.active) else {
            unreachable!();
        };
        self.active = ActiveRequest::Running(write);
        Some(request)
    }

    fn finish_and_pop(
        &mut self,
        now: Instant,
    ) -> (Option<ScheduledRequest>, Option<Request>) {
        let primary_request = |(text, deadline)| Request::SetPrimarySelection(text, deadline);
        let next_write = self
            .selection_before_write
            .take()
            .map(primary_request)
            .or_else(|| self.queued_write.take())
            .or_else(|| self.selection_before_read.take().map(primary_request));
        if let Some(write) = next_write {
            self.active = ActiveRequest::Running(write.write_info());
            return (Some((write, false)), None);
        }
        let expired = match self.read.take() {
            Some(read) if now < read.deadline => {
                self.active = ActiveRequest::Running(None);
                return (Some((read.request, read.ordered_after_copy)), None);
            }
            Some(read) => Some(read.request),
            None => None,
        };
        let next = self.primary_selection.take().map(primary_request);
        self.active = match &next {
            Some(write) => ActiveRequest::Running(write.write_info()),
            None => ActiveRequest::Idle,
        };
        (next.map(|write| (write, false)), expired)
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

    #[cfg(target_os = "linux")]
    pub(super) fn take_image_observation(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if matches!(state.raw_image, RawImageState::Observed) {
            state.raw_image = RawImageState::Idle;
            return true;
        }
        false
    }

    #[cfg(target_os = "linux")]
    pub(super) fn note_copy(
        &self,
        kind: ClipboardKind,
    ) {
        if kind == ClipboardKind::Clipboard {
            // A read started before this copy cannot invalidate its text.
            let mut state = self.state.lock().unwrap();
            state.raw_image = match state.raw_image {
                RawImageState::Reading | RawImageState::Superseded => RawImageState::Superseded,
                RawImageState::Idle | RawImageState::Observed => RawImageState::Idle,
            };
        }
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

#[cfg(target_os = "linux")]
#[derive(Default)]
enum RawImageState {
    #[default]
    Idle,
    Reading,
    Superseded,
    Observed,
}

#[cfg(target_os = "linux")]
// The reservation stays with the helper until it stops, even if its caller
// times out.
pub(super) struct RawImageRead {
    scheduler: Arc<Scheduler>,
    pub(super) observed: bool,
}

#[cfg(target_os = "linux")]
impl RawImageRead {
    pub(super) fn begin(
        scheduler: &Arc<Scheduler>,
        deadline: Instant,
    ) -> Option<Self> {
        if Instant::now() >= deadline {
            return None;
        }
        scheduler.state.lock().unwrap().raw_image = RawImageState::Reading;
        Some(Self {
            scheduler: scheduler.clone(),
            observed: false,
        })
    }
}

#[cfg(target_os = "linux")]
impl Drop for RawImageRead {
    fn drop(&mut self) {
        let mut state = self.scheduler.state.lock().unwrap();
        state.raw_image = if self.observed && matches!(state.raw_image, RawImageState::Reading) {
            RawImageState::Observed
        } else {
            RawImageState::Idle
        };
    }
}
