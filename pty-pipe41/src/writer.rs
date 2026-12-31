use std::borrow::Cow;
use std::collections::VecDeque;
use std::io;
use std::io::Write;
#[cfg(any(test, feature = "test-support"))]
use std::num::NonZeroUsize;
use std::ops::Range;
#[cfg(all(unix, test))]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
#[cfg(any(windows, test))]
use std::thread;

#[cfg(unix)]
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;

use super::MAX_READ_CHUNK;
use super::PtyForeground;
use super::paste::EditKeyRun;
use super::paste::PastePlan;

// A 64 MiB clipboard read expands to about 86 MiB in an OSC 52 reply.
// Allocate this space only when there is input to queue.
const MAX_QUEUED_INPUT: usize = 128 * 1024 * 1024;
// Bound the per-reply bookkeeping independently of the byte budget.
const MAX_QUEUED_REPLIES: usize = 4096;
const INTERRUPT_HEADROOM: usize = 128;

/// Producer for the bounded PTY input queue.
pub struct PtyWriter {
    queue: Arc<parking_lot::Mutex<WriterQueue>>,
    pump: Arc<Notify>,
    #[cfg(all(test, windows))]
    pub(super) worker: Option<thread::JoinHandle<()>>,
}

/// Non-owning handle to a [`PtyWriter`]'s bounded input queue for rare
/// worker-serialized input transactions (such as ANSI local echo and paste
/// commits). Dropping this handle does not close input; only dropping the
/// owning [`PtyWriter`] shuts down the queue.
#[derive(Clone)]
pub struct PtyInputHandle {
    queue: Arc<parking_lot::Mutex<WriterQueue>>,
    pump: Arc<Notify>,
}

impl PtyInputHandle {
    pub fn write(
        &self,
        data: &[u8],
    ) -> io::Result<()> {
        self.write_tracked(data).map(|_| ())
    }

    pub fn write_tracked(
        &self,
        data: &[u8],
    ) -> io::Result<InputDelivery> {
        enqueue_input(
            &self.queue,
            &self.pump,
            Cow::Borrowed(data),
            InputKind::Interactive,
            None,
            None,
        )
    }

    pub fn write_followup(
        &self,
        delivery: &InputDelivery,
        data: &[u8],
        bypass_deferred: bool,
    ) -> io::Result<()> {
        enqueue_input(
            &self.queue,
            &self.pump,
            Cow::Borrowed(data),
            InputKind::interactive(bypass_deferred),
            Some(delivery),
            None,
        )
        .map(|_| ())
    }

    pub fn write_interrupt(
        &self,
        data: &[u8],
        release_bytes: usize,
    ) -> io::Result<Option<WriteReservation>> {
        enqueue_interrupt(&self.queue, &self.pump, data, release_bytes)
    }

    pub fn finish_deferred_paste_owned(
        &self,
        data: Vec<u8>,
        bracketed: bool,
    ) -> io::Result<()> {
        enqueue_deferred_paste(&self.queue, &self.pump, Cow::Owned(data), bracketed)
    }

    pub fn write_edit_paste(
        &self,
        data: Vec<u8>,
        span: Range<usize>,
        bracketed: bool,
    ) -> io::Result<InputDelivery> {
        self.write_encoded_edit_with_pastes(
            data,
            std::iter::once(span),
            bracketed,
            Vec::new(),
            None,
        )
    }

    pub fn write_encoded_edit_with_pastes(
        &self,
        data: Vec<u8>,
        spans: impl IntoIterator<Item = Range<usize>>,
        bracketed: bool,
        key_runs: Vec<EditKeyRun>,
        predecessor: Option<&InputDelivery>,
    ) -> io::Result<InputDelivery> {
        enqueue_encoded_edit_with_pastes(
            &self.queue,
            &self.pump,
            data,
            spans,
            bracketed,
            key_runs,
            predecessor,
        )
    }
}

/// A producer for terminal replies. Dropping the owning [`PtyWriter`] still
/// shuts down input even when the terminal task holds this handle.
pub struct PtyReplyWriter {
    queue: Arc<parking_lot::Mutex<WriterQueue>>,
    pump: Arc<Notify>,
}

impl PtyReplyWriter {
    /// Queue a complete reply, checking any foreground restriction before
    /// each native write. A full or closed queue rejects the entire reply.
    /// Owned buffer capacity counts against the byte limit.
    /// The foreground check and the following OS write are not atomic.
    pub fn write(
        &self,
        bytes: Vec<u8>,
        recipient: Option<(PtyForeground, u32)>,
    ) -> io::Result<()> {
        enqueue_reply(&self.queue, &self.pump, Cow::Owned(bytes), recipient)
    }
}

fn enqueue_reply(
    queue: &parking_lot::Mutex<WriterQueue>,
    pump: &Notify,
    mut data: Cow<'_, [u8]>,
    mut recipient: Option<(PtyForeground, u32)>,
) -> io::Result<()> {
    if data.is_empty() && recipient.is_none() {
        return Ok(());
    }
    queue
        .lock()
        .enqueue(&mut data, InputKind::Reply, &mut recipient, None, None)?;
    pump.notify_one();
    Ok(())
}

/// Close the PTY writer queue without owning the writer.
#[derive(Clone)]
pub struct InputShutdown {
    queue: Arc<parking_lot::Mutex<WriterQueue>>,
    pump: Arc<Notify>,
}

impl InputShutdown {
    pub fn stop(&self) {
        shutdown_input(&self.queue, &self.pump);
    }
}

/// Space owned by a follow-up input message until it is sent or dropped.
pub struct WriteReservation {
    queue: Arc<parking_lot::Mutex<WriterQueue>>,
    bytes: usize,
}

impl Drop for WriteReservation {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.queue.lock().release_reservation(self.bytes);
        }
    }
}

#[repr(u8)]
enum DeliveryState {
    Held,
    Released,
    Discarded,
}

#[derive(Clone, Default)]
pub struct InputDelivery(Option<Arc<TrackedDelivery>>);

struct TrackedDelivery {
    state: AtomicU8,
    queue: Weak<parking_lot::Mutex<WriterQueue>>,
}

impl InputDelivery {
    fn held(queue: &Arc<parking_lot::Mutex<WriterQueue>>) -> Self {
        Self(Some(Arc::new(TrackedDelivery {
            state: AtomicU8::new(DeliveryState::Held as u8),
            queue: Arc::downgrade(queue),
        })))
    }

    fn belongs_to(
        &self,
        queue: &Arc<parking_lot::Mutex<WriterQueue>>,
    ) -> bool {
        self.0
            .as_ref()
            .is_none_or(|delivery| delivery.queue.as_ptr() == Arc::as_ptr(queue))
    }

    fn pending(&self) -> bool {
        self.is(DeliveryState::Held)
    }

    fn is(
        &self,
        state: DeliveryState,
    ) -> bool {
        self.0
            .as_ref()
            .is_some_and(|delivery| delivery.state.load(Ordering::Acquire) == state as u8)
    }

    fn set(
        &self,
        state: DeliveryState,
    ) {
        if let Some(delivery) = &self.0 {
            delivery.state.store(state as u8, Ordering::Release);
        }
    }

    pub fn discarded(&self) -> bool {
        self.is(DeliveryState::Discarded)
    }

    fn matches(
        &self,
        other: &Self,
    ) -> bool {
        self.0
            .as_ref()
            .zip(other.0.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
    }
}

#[derive(Default)]
struct HeldInput {
    bytes: Vec<u8>,
    delivery: InputDelivery,
}

impl HeldInput {
    fn release(mut self) -> Vec<u8> {
        std::mem::take(&mut self.delivery).set(DeliveryState::Released);
        std::mem::take(&mut self.bytes)
    }
}

impl Drop for HeldInput {
    fn drop(&mut self) {
        self.delivery.set(DeliveryState::Discarded);
    }
}

#[derive(Default)]
struct WriterQueue {
    chunks: VecDeque<WriterChunk>,
    capacity: usize,
    // Includes the in-flight chunk until the pump finishes it.
    bytes: usize,
    replies: usize,
    reserved: usize,
    deferred: Option<HeldInput>,
    active_paste: Option<ActivePaste>,
    cancel_unwritten_reply: bool,
    closed: bool,
    failure: Option<String>,
    on_failure: Option<Box<dyn FnOnce(String) + Send>>,
}

enum EnqueueOutcome {
    Deferred(InputDelivery),
    Discarded,
    Queued,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Interactive,
    Immediate,
    Focus,
    Reply,
}

impl InputKind {
    fn interactive(bypass_deferred: bool) -> Self {
        if bypass_deferred {
            Self::Immediate
        } else {
            Self::Interactive
        }
    }
}

impl WriterQueue {
    fn close(&mut self) {
        self.closed = true;
        self.chunks.clear();
        self.bytes = 0;
        self.replies = 0;
        self.deferred = None;
        self.active_paste = None;
        // Outstanding reservations still return their bytes when consumed or
        // dropped.
    }

    fn check_open(&self) -> io::Result<()> {
        if self.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }

    fn available(&self) -> usize {
        self.available_without_deferred().saturating_sub(
            self.deferred
                .as_ref()
                .map_or(0, |input| input.bytes.capacity()),
        )
    }

    fn available_without_deferred(&self) -> usize {
        self.capacity.saturating_sub(self.bytes + self.reserved)
    }

    fn shared_available(&self) -> usize {
        // Leave room for keys and releases even after a run of tiny replies.
        self.available()
            .saturating_sub(PtyWriter::INTERACTIVE_HEADROOM.min(self.capacity / 4))
    }

    fn reserve(
        &mut self,
        bytes: usize,
    ) -> io::Result<()> {
        self.check_open()?;
        if bytes > self.available() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.reserved += bytes;
        Ok(())
    }

    fn release_reservation(
        &mut self,
        bytes: usize,
    ) {
        self.reserved -= bytes;
    }

    fn begin_deferred(
        &mut self,
        delivery: InputDelivery,
    ) -> io::Result<()> {
        self.check_open()?;
        if self.deferred.is_some() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.deferred = Some(HeldInput {
            bytes: Vec::new(),
            delivery,
        });
        Ok(())
    }

    fn cancel_deferred(&mut self) -> bool {
        self.deferred
            .take()
            .is_some_and(|input| !input.bytes.is_empty())
    }

    fn enqueue(
        &mut self,
        data: &mut Cow<'_, [u8]>,
        kind: InputKind,
        recipient: &mut Option<(PtyForeground, u32)>,
        delivery: Option<&InputDelivery>,
        reserved_bytes: Option<usize>,
    ) -> io::Result<EnqueueOutcome> {
        if let Some(bytes) = reserved_bytes {
            self.release_reservation(bytes);
        }
        if delivery.is_some_and(InputDelivery::discarded) {
            return Ok(EnqueueOutcome::Discarded);
        }
        if self.closed {
            debug!("Discarding PTY input: writer is closed");
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let available = match kind {
            InputKind::Reply | InputKind::Focus => self.shared_available(),
            InputKind::Interactive | InputKind::Immediate => self.available(),
        };
        let required = retained_bytes(data);
        if (reserved_bytes.is_none() && required > available)
            || (kind == InputKind::Reply && !data.is_empty() && self.replies == MAX_QUEUED_REPLIES)
        {
            debug!(
                "Discarding {} bytes of PTY input: queue is full",
                data.len()
            );
            return Err(io::ErrorKind::WouldBlock.into());
        }
        // An interrupt release can spend its reservation above ordinary
        // capacity.
        let available = available.max(required);
        let held_delivery = delivery.filter(|delivery| delivery.pending());
        if let Some(deferred) = &mut self.deferred
            && held_delivery.map_or(kind == InputKind::Interactive, |delivery| {
                delivery.matches(&deferred.delivery)
            })
        {
            extend_with_budget(&mut deferred.bytes, data, available);
            return Ok(EnqueueOutcome::Deferred(deferred.delivery.clone()));
        }
        // Keep unused owned data and recipients with the caller so they drop
        // after unlocking.
        self.push(
            data,
            kind,
            recipient,
            held_delivery.cloned().unwrap_or_default(),
            available,
        );
        Ok(EnqueueOutcome::Queued)
    }

    fn check_paste_edit(
        &self,
        bytes: usize,
        predecessor: Option<&InputDelivery>,
    ) -> io::Result<()> {
        self.check_open()?;
        if predecessor.is_some_and(InputDelivery::discarded) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if self.deferred.is_some() || bytes > self.shared_available() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    }

    fn enqueue_interrupt(
        &mut self,
        data: &[u8],
        release_bytes: usize,
    ) -> io::Result<()> {
        self.check_open()?;
        let required = data.len().saturating_add(release_bytes);
        // Count outstanding interrupt presses and releases against the same
        // fixed allowance. A successful interrupt discards deferred input.
        let limit = if required <= INTERRUPT_HEADROOM {
            (self.capacity + INTERRUPT_HEADROOM).saturating_sub(self.bytes + self.reserved)
        } else {
            self.available()
        };
        if required > limit {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.cancel_deferred();
        self.cancel_unwritten_reply = true;
        if let Some(position) = self.cancel_pastes_and_replies() {
            self.bytes += data.len();
            self.chunks.insert(
                position,
                WriterChunk {
                    bytes: data.to_vec(),
                    reply: false,
                    recipient: None,
                    paste: None,
                    delivery: InputDelivery::default(),
                },
            );
        } else {
            self.push(
                &mut Cow::Borrowed(data),
                InputKind::Immediate,
                &mut None,
                InputDelivery::default(),
                data.len(),
            );
        }
        self.reserved += release_bytes;
        Ok(())
    }

    fn has_pending_paste(&self) -> bool {
        self.active_paste
            .as_ref()
            .is_some_and(|paste| !paste.canceled)
            || self.chunks.iter().any(|chunk| chunk.paste.is_some())
    }

    fn start_chunk(&mut self) -> NextChunk {
        let Some(mut chunk) = self.chunks.pop_front() else {
            return if self.closed {
                NextChunk::Closed
            } else {
                NextChunk::Empty
            };
        };
        self.cancel_unwritten_reply = false;
        self.active_paste = chunk.paste.as_mut().map(|paste| ActivePaste {
            canceled: false,
            held: std::mem::take(&mut paste.held),
        });
        NextChunk::Ready(chunk)
    }

    fn active_paste_canceled(&self) -> bool {
        self.active_paste
            .as_ref()
            .is_some_and(|paste| paste.canceled)
    }

    fn finish_chunk(
        &mut self,
        bytes: usize,
        reply: bool,
    ) {
        if !self.closed {
            self.bytes -= bytes;
            self.replies -= usize::from(reply);
            if let Some(ActivePaste { held, .. }) = self.active_paste.take() {
                let bytes = held.release();
                if !bytes.is_empty() {
                    self.chunks.push_front(WriterChunk {
                        bytes,
                        reply: false,
                        recipient: None,
                        paste: None,
                        delivery: InputDelivery::default(),
                    });
                }
            }
        }
    }

    fn cancel_pastes_and_replies(&mut self) -> Option<usize> {
        let mut first = if let Some(active) = &mut self.active_paste
            && !active.canceled
        {
            active.canceled = true;
            self.bytes -= active.held.bytes.capacity();
            active.held = HeldInput::default();
            Some(0)
        } else {
            None
        };
        let mut index = 0;
        self.chunks.retain(|chunk| {
            if let Some(paste) = &chunk.paste {
                paste.held.delivery.set(DeliveryState::Discarded);
                self.bytes -= chunk.queue_bytes() + paste.held.bytes.capacity();
                first.get_or_insert(index);
                false
            } else if chunk.reply || chunk.delivery.discarded() {
                self.bytes -= chunk.queue_bytes();
                self.replies -= usize::from(chunk.reply);
                false
            } else {
                index += 1;
                true
            }
        });
        first
    }

    fn push_paste(
        &mut self,
        bytes: Vec<u8>,
        paste: WriterPaste,
    ) {
        let (bytes, paste, held_bytes) = if bytes.is_empty() {
            (paste.held.release(), None, 0)
        } else {
            let held_bytes = paste.held.bytes.capacity();
            (bytes, Some(paste), held_bytes)
        };
        if !bytes.is_empty() {
            let chunk = WriterChunk {
                bytes,
                reply: false,
                recipient: None,
                paste,
                delivery: InputDelivery::default(),
            };
            self.bytes += chunk.queue_bytes() + held_bytes;
            self.chunks.push_back(chunk);
        }
    }

    fn push(
        &mut self,
        bytes: &mut Cow<'_, [u8]>,
        kind: InputKind,
        recipient: &mut Option<(PtyForeground, u32)>,
        delivery: InputDelivery,
        available: usize,
    ) {
        if bytes.is_empty() {
            return;
        }
        let reply = kind == InputKind::Reply;
        // Focus reports are owned but usually only three bytes. Batch them
        // with adjacent input so a blocked child does not queue one chunk per
        // transition.
        if (kind == InputKind::Focus || matches!(bytes, Cow::Borrowed(_)))
            && let Some(last) = self.chunks.back_mut()
            && last.reply == reply
            && recipient.is_none()
            && last.recipient.is_none()
            && last.paste.is_none()
            && ((delivery.0.is_none() && last.delivery.0.is_none())
                || delivery.matches(&last.delivery))
            && last.bytes.len() + bytes.len() <= MAX_READ_CHUNK
        {
            let previous = last.queue_bytes();
            let growth = available.min(MAX_READ_CHUNK.saturating_sub(last.bytes.capacity()));
            extend_with_budget(&mut last.bytes, bytes, growth);
            self.bytes += last.queue_bytes() - previous;
        } else {
            let chunk = WriterChunk {
                bytes: std::mem::take(bytes).into_owned(),
                reply,
                recipient: recipient.take(),
                paste: None,
                delivery,
            };
            self.bytes += chunk.queue_bytes();
            self.replies += usize::from(reply);
            self.chunks.push_back(chunk);
        }
    }
}

enum NextChunk {
    Ready(WriterChunk),
    Empty,
    Closed,
}

struct WriterChunk {
    bytes: Vec<u8>,
    reply: bool,
    recipient: Option<(PtyForeground, u32)>,
    paste: Option<WriterPaste>,
    delivery: InputDelivery,
}

impl WriterChunk {
    fn matches_recipient(&self) -> bool {
        self.recipient
            .as_ref()
            .is_none_or(|(foreground, group)| foreground.process_group() == Some(*group))
    }

    fn paste_bytes(
        capacity: usize,
        plan: &PastePlan,
    ) -> usize {
        capacity + size_of::<Self>() + plan.heap_bytes()
    }

    // Held input is charged separately because it can outlive this chunk.
    fn queue_bytes(&self) -> usize {
        let capacity = self.bytes.capacity();
        self.paste
            .as_ref()
            .map_or(capacity, |paste| Self::paste_bytes(capacity, &paste.plan))
    }
}

#[expect(
    clippy::ptr_arg,
    reason = "Queue admission needs the owned buffer's capacity, which a slice cannot expose."
)]
fn retained_bytes(data: &Cow<'_, [u8]>) -> usize {
    match data {
        Cow::Owned(bytes) if !bytes.is_empty() => bytes.capacity(),
        _ => data.len(),
    }
}

fn extend_with_budget(
    buffer: &mut Vec<u8>,
    bytes: &[u8],
    available: usize,
) {
    let len = buffer.len() + bytes.len();
    let capacity = buffer.capacity();
    if len > capacity {
        // Vec's default growth could use space reserved for other inputs.
        let target = capacity
            .saturating_mul(2)
            .clamp(len, capacity.saturating_add(available));
        buffer.reserve_exact(target - buffer.len());
    }
    buffer.extend_from_slice(bytes);
}

struct ActivePaste {
    canceled: bool,
    held: HeldInput,
}

struct WriterPaste {
    plan: PastePlan,
    held: HeldInput,
}

impl PtyWriter {
    /// Bytes reserved for interactive input in each PTY's input queue.
    pub const INTERACTIVE_HEADROOM: usize = 64 * 1024;

    /// Report permanent native write failures, including one before
    /// registration.
    pub fn notify_write_failure(
        &self,
        notify: impl FnOnce(String) + Send + 'static,
    ) {
        let mut queue = self.queue.lock();
        if let Some(failure) = queue.failure.take() {
            drop(queue);
            notify(failure);
        } else {
            queue.on_failure = Some(Box::new(notify));
        }
    }

    /// Reject new input and stop the writer pump.
    pub fn shutdown(&self) {
        shutdown_input(&self.queue, &self.pump);
    }

    /// Share control of writer shutdown with the terminal worker.
    pub fn input_shutdown_handle(&self) -> InputShutdown {
        InputShutdown {
            queue: self.queue.clone(),
            pump: self.pump.clone(),
        }
    }

    /// Clone a non-owning input handle for rare worker-serialized transactions.
    pub fn input_handle(&self) -> PtyInputHandle {
        PtyInputHandle {
            queue: self.queue.clone(),
            pump: self.pump.clone(),
        }
    }

    #[cfg(unix)]
    pub(super) fn spawn_unix(writer: std::fs::File) -> io::Result<Self> {
        let runtime = super::runtime::io_runtime()?;
        let _guard = runtime.enter();
        // SAFETY: The writer owns the file and never replaces its descriptor.
        let writer =
            unsafe { AsyncFd::register_with_interest(writer, tokio::io::Interest::WRITABLE) }?;
        Self::spawn_registered(writer)
    }

    #[cfg(unix)]
    fn spawn_registered<W: Write + std::os::fd::AsRawFd + Send + 'static>(
        writer: AsyncFd<W>
    ) -> io::Result<Self> {
        let runtime = super::runtime::io_runtime()?;
        let queue = Arc::new(parking_lot::Mutex::new(WriterQueue {
            capacity: MAX_QUEUED_INPUT,
            ..WriterQueue::default()
        }));
        let pump = Arc::new(Notify::new());
        runtime.spawn(pump_writer(
            writer,
            WriterQueueReader(queue.clone()),
            pump.clone(),
            false,
        ));
        Ok(Self { queue, pump })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn spawn_memory(capacity: usize) -> io::Result<(Self, MemoryPtySink)> {
        if capacity > usize::MAX - INTERRUPT_HEADROOM {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let runtime = super::runtime::io_runtime()?;
        let queue = Arc::new(parking_lot::Mutex::new(WriterQueue {
            capacity,
            ..WriterQueue::default()
        }));
        let pump = Arc::new(Notify::new());
        let state = Arc::new(MemorySinkState::default());
        let output = MemoryOutput {
            state: Arc::clone(&state),
        };
        runtime.spawn(pump_writer(
            output,
            WriterQueueReader(Arc::clone(&queue)),
            Arc::clone(&pump),
            true,
        ));
        Ok((
            Self {
                queue,
                pump,
                #[cfg(all(test, windows))]
                worker: None,
            },
            MemoryPtySink { state },
        ))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn default_capacity() -> usize {
        MAX_QUEUED_INPUT
    }

    #[cfg(test)]
    pub(super) fn spawn(writer: impl Write + Send + 'static) -> io::Result<Self> {
        Self::spawn_with_capacity(writer, MAX_QUEUED_INPUT)
    }

    #[cfg(windows)]
    pub(super) fn spawn_serialized(writer: impl Write + Send + 'static) -> io::Result<Self> {
        Self::spawn_with_timeout(writer, MAX_QUEUED_INPUT, true)
    }

    #[cfg(test)]
    fn spawn_with_capacity(
        writer: impl Write + Send + 'static,
        capacity: usize,
    ) -> io::Result<Self> {
        Self::spawn_with_timeout(writer, capacity, false)
    }

    #[cfg(any(windows, test))]
    fn spawn_with_timeout(
        writer: impl Write + Send + 'static,
        capacity: usize,
        serialize_write: bool,
    ) -> io::Result<Self> {
        let queue = WriterQueue {
            capacity,
            ..WriterQueue::default()
        };
        let queue = Arc::new(parking_lot::Mutex::new(queue));
        let reader = WriterQueueReader(queue.clone());
        let pump = Arc::new(Notify::new());
        let wake = pump.clone();
        let runtime = super::runtime::io_runtime()?;
        let worker = thread::Builder::new()
            .name("pty-writer".into())
            .spawn(move || {
                runtime.block_on(pump_writer(Blocking(writer), reader, wake, serialize_write))
            })?;
        #[cfg(not(all(test, windows)))]
        drop(worker);
        Ok(Self {
            queue,
            pump,
            #[cfg(all(test, windows))]
            worker: Some(worker),
        })
    }

    /// Reserve the next position among user inputs. Protocol replies can
    /// still reach the child while the paste is pending.
    pub fn begin_deferred_write(&mut self) -> io::Result<()> {
        self.queue
            .lock()
            .begin_deferred(InputDelivery::held(&self.queue))
    }

    /// Queue one complete input message without waiting for the child to read.
    pub fn write(
        &mut self,
        data: &[u8],
    ) -> io::Result<()> {
        self.write_tracked(data).map(|_| ())
    }

    pub fn write_tracked(
        &mut self,
        data: &[u8],
    ) -> io::Result<InputDelivery> {
        self.enqueue(Cow::Borrowed(data), InputKind::Interactive, None, None)
    }

    pub fn write_followup(
        &mut self,
        delivery: &InputDelivery,
        data: &[u8],
        bypass_deferred: bool,
    ) -> io::Result<()> {
        self.enqueue(
            Cow::Borrowed(data),
            InputKind::interactive(bypass_deferred),
            Some(delivery),
            None,
        )
        .map(|_| ())
    }

    pub fn reserve_write(
        &mut self,
        bytes: usize,
    ) -> io::Result<WriteReservation> {
        let mut queue = self.queue.lock();
        queue.reserve(bytes)?;
        Ok(WriteReservation {
            queue: self.queue.clone(),
            bytes,
        })
    }

    pub fn write_reserved(
        &mut self,
        reservation: WriteReservation,
        data: &[u8],
        bypass_deferred: bool,
    ) -> io::Result<()> {
        self.enqueue(
            Cow::Borrowed(data),
            InputKind::interactive(bypass_deferred),
            None,
            Some(reservation),
        )
        .map(|_| ())
    }

    pub fn write_reserved_followup(
        &mut self,
        delivery: &InputDelivery,
        reservation: WriteReservation,
        data: &[u8],
    ) -> io::Result<()> {
        self.enqueue(
            Cow::Borrowed(data),
            InputKind::Immediate,
            Some(delivery),
            Some(reservation),
        )
        .map(|_| ())
    }

    /// Focus transitions bypass pending pastes and survive interrupts.
    pub fn write_focus_report(
        &mut self,
        data: Vec<u8>,
    ) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.enqueue(Cow::Owned(data), InputKind::Focus, None, None)
            .map(|_| ())
    }

    /// Share the bounded reply queue with the terminal task.
    pub fn reply_writer(&self) -> PtyReplyWriter {
        PtyReplyWriter {
            queue: self.queue.clone(),
            pump: self.pump.clone(),
        }
    }

    /// Queue a complete terminal reply without waiting for a pending paste.
    /// An interrupt can discard the reply before its first successful write.
    pub fn write_reply(
        &mut self,
        data: &[u8],
    ) -> io::Result<()> {
        enqueue_reply(&self.queue, &self.pump, Cow::Borrowed(data), None)
    }

    /// Queue a terminal-generated reply by transferring its buffer.
    pub fn write_owned_reply(
        &mut self,
        data: Vec<u8>,
    ) -> io::Result<()> {
        enqueue_reply(&self.queue, &self.pump, Cow::Owned(data), None)
    }

    #[cfg(all(test, windows))]
    pub(super) fn input_in_flight(&self) -> bool {
        let queue = self.queue.lock();
        queue.chunks.is_empty() && queue.bytes != 0
    }

    fn enqueue(
        &mut self,
        data: Cow<'_, [u8]>,
        kind: InputKind,
        delivery: Option<&InputDelivery>,
        reservation: Option<WriteReservation>,
    ) -> io::Result<InputDelivery> {
        enqueue_input(&self.queue, &self.pump, data, kind, delivery, reservation)
    }

    /// Discard held user input without affecting queued protocol replies.
    pub fn cancel_deferred_write(&mut self) -> bool {
        self.queue.lock().cancel_deferred()
    }

    pub fn write_edit_paste(
        &mut self,
        data: Vec<u8>,
        span: Range<usize>,
        bracketed: bool,
    ) -> io::Result<InputDelivery> {
        self.write_encoded_edit_with_pastes(
            data,
            std::iter::once(span),
            bracketed,
            Vec::new(),
            None,
        )
    }

    /// Queue an interruptible edit whose encoder supplies the editing key
    /// boundaries.
    ///
    /// Runs must be ordered, nonempty, and disjoint from each other and from
    /// paste spans. Each run must contain a whole number of keys of the given
    /// nonzero width. Outside those runs and spans, each byte is a complete
    /// key.
    pub fn write_encoded_edit_with_pastes(
        &mut self,
        data: Vec<u8>,
        spans: impl IntoIterator<Item = Range<usize>>,
        bracketed: bool,
        key_runs: Vec<EditKeyRun>,
        predecessor: Option<&InputDelivery>,
    ) -> io::Result<InputDelivery> {
        enqueue_encoded_edit_with_pastes(
            &self.queue,
            &self.pump,
            data,
            spans,
            bracketed,
            key_runs,
            predecessor,
        )
    }

    pub fn has_pending_paste(&self) -> bool {
        self.queue.lock().has_pending_paste()
    }

    /// Send the paste followed by held user input, or discard both if
    /// the transaction no longer fits.
    pub fn finish_deferred_paste(
        &mut self,
        data: &[u8],
        bracketed: bool,
    ) -> io::Result<()> {
        enqueue_deferred_paste(&self.queue, &self.pump, Cow::Borrowed(data), bracketed)
    }

    /// Like [`Self::finish_deferred_paste`], but move the prepared buffer
    /// into the queue without copying it under the queue lock.
    pub fn finish_deferred_paste_owned(
        &mut self,
        data: Vec<u8>,
        bracketed: bool,
    ) -> io::Result<()> {
        enqueue_deferred_paste(&self.queue, &self.pump, Cow::Owned(data), bracketed)
    }

    /// Cancel pending pastes and discard unsent replies. A reply batch that
    /// has started writing must finish because it may contain a partial frame.
    /// Up to 128 bytes beyond ordinary capacity cover the press and release.
    pub fn write_interrupt(
        &mut self,
        data: &[u8],
        release_bytes: usize,
    ) -> io::Result<Option<WriteReservation>> {
        enqueue_interrupt(&self.queue, &self.pump, data, release_bytes)
    }
}

fn enqueue_input(
    queue: &Arc<parking_lot::Mutex<WriterQueue>>,
    pump: &Notify,
    mut data: Cow<'_, [u8]>,
    kind: InputKind,
    delivery: Option<&InputDelivery>,
    mut reservation: Option<WriteReservation>,
) -> io::Result<InputDelivery> {
    if delivery.is_some_and(|delivery| !delivery.belongs_to(queue))
        || reservation.as_ref().is_some_and(|reservation| {
            !Arc::ptr_eq(queue, &reservation.queue) || data.len() > reservation.bytes
        })
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let outcome = {
        let mut guard = queue.lock();
        let reserved_bytes = reservation
            .as_mut()
            .map(|reservation| std::mem::take(&mut reservation.bytes));
        guard.enqueue(&mut data, kind, &mut None, delivery, reserved_bytes)
    };
    match outcome? {
        EnqueueOutcome::Deferred(delivery) => Ok(delivery),
        EnqueueOutcome::Discarded => Ok(InputDelivery::default()),
        EnqueueOutcome::Queued => {
            pump.notify_one();
            Ok(InputDelivery::default())
        }
    }
}

fn enqueue_encoded_edit_with_pastes(
    queue: &Arc<parking_lot::Mutex<WriterQueue>>,
    pump: &Notify,
    data: Vec<u8>,
    spans: impl IntoIterator<Item = Range<usize>>,
    bracketed: bool,
    key_runs: Vec<EditKeyRun>,
    predecessor: Option<&InputDelivery>,
) -> io::Result<InputDelivery> {
    if predecessor.is_some_and(|delivery| !delivery.belongs_to(queue)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let plan = PastePlan::new(&data, spans, bracketed, key_runs)?;
    let required = if data.is_empty() {
        0
    } else {
        WriterChunk::paste_bytes(data.capacity(), &plan)
    };
    let delivery = InputDelivery::held(queue);
    let paste = WriterPaste {
        plan,
        held: HeldInput {
            bytes: Vec::new(),
            delivery: delivery.clone(),
        },
    };
    {
        // On rejection, release the lock before freeing the edit and its
        // potentially large arrays of paste spans and encoded key runs.
        let mut guard = queue.lock();
        guard.check_paste_edit(required, predecessor)?;
        guard.push_paste(data, paste);
    }
    pump.notify_one();
    Ok(delivery)
}

fn enqueue_deferred_paste(
    queue: &Arc<parking_lot::Mutex<WriterQueue>>,
    pump: &Notify,
    mut data: Cow<'_, [u8]>,
    bracketed: bool,
) -> io::Result<()> {
    let plan = PastePlan::new(&data, std::iter::once(0..data.len()), bracketed, Vec::new());
    let held;
    {
        // The transaction ends on rejection too. Keep its buffers out of
        // the lock's scope so they are released after unlocking.
        let mut guard = queue.lock();
        guard.check_open()?;
        held = guard.deferred.take().unwrap_or_default();
        let plan = plan?;
        let required = WriterChunk::paste_bytes(retained_bytes(&data), &plan);
        if !data.is_empty()
            && required
                > guard
                    .shared_available()
                    .saturating_sub(held.bytes.capacity())
        {
            drop(guard);
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if data.is_empty() {
            let mut released = Cow::Owned(held.release());
            let available = retained_bytes(&released);
            guard.push(
                &mut released,
                InputKind::Immediate,
                &mut None,
                InputDelivery::default(),
                available,
            );
            drop(guard);
        } else {
            guard.push_paste(
                std::mem::take(&mut data).into_owned(),
                WriterPaste { plan, held },
            );
        }
    }
    pump.notify_one();
    Ok(())
}

fn enqueue_interrupt(
    queue: &Arc<parking_lot::Mutex<WriterQueue>>,
    pump: &Notify,
    data: &[u8],
    release_bytes: usize,
) -> io::Result<Option<WriteReservation>> {
    queue.lock().enqueue_interrupt(data, release_bytes)?;
    pump.notify_one();
    Ok((release_bytes != 0).then(|| WriteReservation {
        queue: queue.clone(),
        bytes: release_bytes,
    }))
}

fn shutdown_input(
    queue: &parking_lot::Mutex<WriterQueue>,
    pump: &Notify,
) {
    queue.lock().close();
    pump.notify_one();
}

impl Drop for PtyWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct WriterQueueReader(Arc<parking_lot::Mutex<WriterQueue>>);

impl Drop for WriterQueueReader {
    fn drop(&mut self) {
        self.0.lock().close();
    }
}

trait Output {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize>;
    async fn wait_writable(&mut self) -> io::Result<()>;
}

#[cfg(unix)]
impl<W: Write + std::os::fd::AsRawFd> Output for AsyncFd<W> {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        self.get_mut().write(bytes)
    }

    async fn wait_writable(&mut self) -> io::Result<()> {
        // We reach this only after WouldBlock. Retry the syscall immediately
        // after consuming readiness, including any stale notification.
        self.writable_mut().await?.clear_ready();
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct MemorySinkInner {
    bytes: Vec<u8>,
    version: u64,
    blocked: bool,
    max_write_chunk: Option<NonZeroUsize>,
    next_error: Option<io::ErrorKind>,
    closed: bool,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct MemorySinkState {
    inner: parking_lot::Mutex<MemorySinkInner>,
    changed: parking_lot::Condvar,
    writable: Notify,
}

/// In-memory output sink paired with a [`PtyWriter`] for tests that do not
/// need a real OS PTY or shell process.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct MemoryPtySink {
    state: Arc<MemorySinkState>,
}

#[cfg(any(test, feature = "test-support"))]
impl MemoryPtySink {
    /// Snapshot all bytes delivered to the sink so far.
    pub fn bytes(&self) -> Vec<u8> {
        self.state.inner.lock().bytes.clone()
    }

    /// Drain and return all bytes delivered to the sink so far.
    pub fn take_bytes(&self) -> Vec<u8> {
        let drained = {
            let mut inner = self.state.inner.lock();
            let drained = std::mem::take(&mut inner.bytes);
            if !drained.is_empty() {
                inner.version = inner.version.wrapping_add(1);
            }
            drained
        };
        if !drained.is_empty() {
            self.state.changed.notify_all();
        }
        drained
    }

    /// Wait until `predicate` matches the collected bytes, the writer pump
    /// closes, or `timeout` expires, then return a snapshot of the collected
    /// bytes.
    pub fn wait_until(
        &self,
        timeout: std::time::Duration,
        mut predicate: impl FnMut(&[u8]) -> bool,
    ) -> Vec<u8> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let (snapshot, version, closed) = {
                let inner = self.state.inner.lock();
                (inner.bytes.clone(), inner.version, inner.closed)
            };
            // Evaluate caller code outside the sink lock so predicates cannot
            // deadlock by calling sink methods or acquiring the writer queue.
            if predicate(&snapshot) || closed || std::time::Instant::now() >= deadline {
                return snapshot;
            }
            let mut inner = self.state.inner.lock();
            while inner.version == version && !inner.closed {
                if self
                    .state
                    .changed
                    .wait_until(&mut inner, deadline)
                    .timed_out()
                {
                    return inner.bytes.clone();
                }
            }
        }
    }

    /// Wait until at least `min_len` bytes have been written, the writer pump
    /// closes, or `timeout` expires.
    pub fn wait_for_len(
        &self,
        min_len: usize,
        timeout: std::time::Duration,
    ) -> Vec<u8> {
        self.wait_until(timeout, |bytes| bytes.len() >= min_len)
    }

    /// Wait until `expected` appears as a subslice in the collected bytes,
    /// the writer pump closes, or `timeout` expires.
    pub fn wait_for_bytes(
        &self,
        expected: &[u8],
        timeout: std::time::Duration,
    ) -> Vec<u8> {
        self.wait_until(timeout, |bytes| {
            expected.is_empty()
                || bytes
                    .windows(expected.len())
                    .any(|window| window == expected)
        })
    }

    /// Wait until the writer pump exits, returning `true` if it closed before
    /// `timeout`.
    pub fn wait_closed(
        &self,
        timeout: std::time::Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self.state.inner.lock();
        while !inner.closed {
            if self
                .state
                .changed
                .wait_until(&mut inner, deadline)
                .timed_out()
            {
                return false;
            }
        }
        true
    }

    /// Pause acceptance of writes so subsequent pump attempts receive
    /// `WouldBlock`, simulating a backpressured child process.
    pub fn pause(&self) {
        self.state.inner.lock().blocked = true;
    }

    /// Resume accepting writes after [`Self::pause`].
    pub fn resume(&self) {
        self.state.inner.lock().blocked = false;
        self.state.writable.notify_one();
    }

    /// Limit each individual write call to at most `limit` bytes.
    pub fn set_max_write_chunk(
        &self,
        limit: Option<NonZeroUsize>,
    ) {
        self.state.inner.lock().max_write_chunk = limit;
    }

    /// Inject a write error on the next pump write attempt.
    pub fn fail_next_write(
        &self,
        kind: io::ErrorKind,
    ) {
        self.state.inner.lock().next_error = Some(kind);
        self.state.writable.notify_one();
    }
}

#[cfg(any(test, feature = "test-support"))]
struct MemoryOutput {
    state: Arc<MemorySinkState>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for MemoryOutput {
    fn drop(&mut self) {
        let mut inner = self.state.inner.lock();
        inner.closed = true;
        inner.version = inner.version.wrapping_add(1);
        drop(inner);
        self.state.changed.notify_all();
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Output for MemoryOutput {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        let mut inner = self.state.inner.lock();
        if let Some(kind) = inner.next_error.take() {
            return Err(kind.into());
        }
        if inner.blocked {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let len = inner
            .max_write_chunk
            .map_or(bytes.len(), |limit| limit.get().min(bytes.len()));
        inner.bytes.extend_from_slice(&bytes[..len]);
        inner.version = inner.version.wrapping_add(1);
        drop(inner);
        self.state.changed.notify_all();
        Ok(len)
    }

    async fn wait_writable(&mut self) -> io::Result<()> {
        let notified = self.state.writable.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let inner = self.state.inner.lock();
            if !inner.blocked || inner.next_error.is_some() {
                return Ok(());
            }
        }
        notified.await;
        Ok(())
    }
}

#[cfg(any(windows, test))]
struct Blocking<W>(W);

#[cfg(any(windows, test))]
impl<W: Write> Output for Blocking<W> {
    fn write(
        &mut self,
        bytes: &[u8],
    ) -> io::Result<usize> {
        self.0.write(bytes)
    }

    async fn wait_writable(&mut self) -> io::Result<()> {
        tokio::time::sleep(super::IO_RETRY_INTERVAL).await;
        Ok(())
    }
}

async fn pump_writer<W: Output>(
    mut writer: W,
    reader: WriterQueueReader,
    wake: Arc<Notify>,
    serialize_write: bool,
) {
    'pump: loop {
        wake.notified().await;
        loop {
            let chunk = match reader.0.lock().start_chunk() {
                NextChunk::Ready(chunk) => chunk,
                NextChunk::Empty => break,
                NextChunk::Closed => return,
            };
            tokio::task::consume_budget().await;

            let mut offset = 0;
            let mut paste_cursor = chunk.paste.as_ref().map(|paste| paste.plan.cursor());
            while offset < chunk.bytes.len() {
                tokio::task::consume_budget().await;
                if !chunk.matches_recipient() {
                    break;
                }
                let result = {
                    let queue = reader.0.lock();
                    if queue.closed {
                        break 'pump;
                    }
                    if chunk.reply && offset == 0 && queue.cancel_unwritten_reply {
                        break;
                    }
                    let range = match &mut paste_cursor {
                        Some(cursor) => {
                            let canceled = queue.active_paste_canceled();
                            let Some(range) = cursor.next_range(&chunk.bytes, offset, canceled)
                            else {
                                break;
                            };
                            range
                        }
                        None => offset..(offset + MAX_READ_CHUNK).min(chunk.bytes.len()),
                    };
                    offset = range.start;
                    if serialize_write {
                        let result = writer.write(&chunk.bytes[range]);
                        drop(queue);
                        result
                    } else {
                        drop(queue);
                        writer.write(&chunk.bytes[range])
                    }
                };
                match result {
                    Ok(0) => {
                        fail_writer(&reader, io::ErrorKind::WriteZero.into());
                        break 'pump;
                    }
                    Ok(written) => offset += written,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        let result = tokio::select! {
                            ready = writer.wait_writable() => ready,
                            _ = wake.notified() => Ok(()),
                        };
                        if let Err(error) = result
                            && error.kind() != io::ErrorKind::Interrupted
                        {
                            fail_writer(&reader, error);
                            break 'pump;
                        }
                    }
                    Err(error) => {
                        fail_writer(&reader, error);
                        break 'pump;
                    }
                }
            }
            let bytes = chunk.queue_bytes();
            let reply = chunk.reply;
            drop(chunk);
            reader.0.lock().finish_chunk(bytes, reply);
        }
    }
}

fn fail_writer(
    reader: &WriterQueueReader,
    error: io::Error,
) {
    let message = error.to_string();
    let mut queue = reader.0.lock();
    if queue.closed {
        return;
    }
    queue.close();
    if let Some(notify) = queue.on_failure.take() {
        drop(queue);
        notify(message);
    } else {
        debug!("PTY write failed: {message}");
        queue.failure = Some(message);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::TEST_TIMEOUT;
    use crate::paste::MAX_PASTE_WRITE;

    #[cfg(unix)]
    mod unix {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        use super::*;

        struct ObservedSocket {
            socket: UnixStream,
            blocked: mpsc::Sender<u8>,
        }

        impl AsRawFd for ObservedSocket {
            fn as_raw_fd(&self) -> std::os::fd::RawFd {
                self.socket.as_raw_fd()
            }
        }

        impl Write for ObservedSocket {
            fn write(
                &mut self,
                bytes: &[u8],
            ) -> io::Result<usize> {
                let result = self.socket.write(bytes);
                if let Err(error) = &result
                    && error.kind() == io::ErrorKind::WouldBlock
                {
                    self.blocked.send(bytes[0]).unwrap();
                }
                result
            }

            fn flush(&mut self) -> io::Result<()> {
                self.socket.flush()
            }
        }

        fn socket_writer(prefill: bool) -> (PtyWriter, UnixStream, mpsc::Receiver<u8>) {
            let (mut socket, peer) = UnixStream::pair().unwrap();
            socket.set_nonblocking(true).unwrap();
            peer.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
            if prefill {
                loop {
                    match socket.write(&[0; 4096]) {
                        Ok(1..) => continue,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        result => panic!("unexpected socket write: {result:?}"),
                    }
                }
            }
            let (blocked, attempts) = mpsc::channel();
            let _guard = crate::runtime::io_runtime().unwrap().enter();
            // SAFETY: ObservedSocket owns the socket for the registration
            // lifetime.
            let fd = unsafe {
                AsyncFd::register_with_interest(
                    ObservedSocket { socket, blocked },
                    tokio::io::Interest::WRITABLE,
                )
            }
            .unwrap();
            let writer = PtyWriter::spawn_registered(fd).unwrap();
            (writer, peer, attempts)
        }

        #[test]
        fn resumes_at_the_unwritten_byte_when_peer_drains() {
            let (mut writer, mut peer, attempts) = socket_writer(false);
            let data: Vec<_> = (0..2 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
            writer.write(&data).unwrap();
            attempts.recv_timeout(TEST_TIMEOUT).unwrap();
            let mut received = vec![0; data.len()];
            peer.read_exact(&mut received).unwrap();
            assert!(received == data);
        }

        #[test]
        fn interrupt_and_shutdown_wake_writer_without_peer_draining() {
            let (mut writer, _peer, attempts) = socket_writer(true);
            writer.finish_deferred_paste(b"paste", false).unwrap();
            assert_eq!(attempts.recv_timeout(TEST_TIMEOUT).unwrap(), b'p');
            writer.write_interrupt(b"\x03", 0).unwrap();
            assert_eq!(attempts.recv_timeout(TEST_TIMEOUT).unwrap(), 3);
            writer.shutdown();
            assert_eq!(
                attempts.recv_timeout(TEST_TIMEOUT),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
        }
    }

    #[test]
    fn writer_keeps_messages_in_order_across_partial_writes() {
        struct PartialWriter(mpsc::Sender<u8>);
        impl Write for PartialWriter {
            fn write(
                &mut self,
                data: &[u8],
            ) -> io::Result<usize> {
                self.0.send(data[0]).unwrap();
                Ok(1)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (send, received) = mpsc::channel();
        let mut writer = PtyWriter::spawn(PartialWriter(send)).unwrap();
        writer.write(b"abc").unwrap();
        writer.begin_deferred_write().unwrap();
        writer.write(b"def").unwrap();
        writer.write_owned_reply(b"reply".to_vec()).unwrap();
        for expected in b"abcreply" {
            assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), *expected);
        }
        writer.finish_deferred_paste(b"paste", false).unwrap();
        writer.write(b"ghi").unwrap();
        for expected in b"pastedefghi" {
            assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), *expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foreground_change_discards_unsent_reply_bytes() {
        struct PartialWriter {
            sent: mpsc::Sender<u8>,
            child: Option<std::process::Child>,
        }
        impl Write for PartialWriter {
            fn write(
                &mut self,
                bytes: &[u8],
            ) -> io::Result<usize> {
                self.sent.send(bytes[0]).unwrap();
                if let Some(mut child) = self.child.take() {
                    child.kill().unwrap();
                    child.wait().unwrap();
                }
                Ok(1)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (sent, received) = mpsc::channel();
        let (master, slave) =
            crate::unix::open(crate::pty_size(crate::test_support::TEST_GEOMETRY)).unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "read -r line"]);
        let child = crate::unix::spawn(command, slave, None).unwrap();
        let group = child.id();
        let foreground = PtyForeground {
            child_pid: group,
            executable: Arc::from(std::ffi::OsStr::new("/bin/sh")),
            master: Arc::new(parking_lot::Mutex::new(master)),
        };
        assert_eq!(foreground.process_group(), Some(group));
        let mut writer = PtyWriter::spawn(PartialWriter {
            sent,
            child: Some(child),
        })
        .unwrap();
        let replies = writer.reply_writer();
        replies
            .write(b"drop".to_vec(), Some((foreground.clone(), 0)))
            .unwrap();
        replies
            .write(b"private text".to_vec(), Some((foreground, group)))
            .unwrap();
        writer.write_reply(b"!").unwrap();
        assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), b'p');
        assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), b'!');
    }

    fn writer_with_capacity(capacity: usize) -> PtyWriter {
        PtyWriter {
            queue: Arc::new(parking_lot::Mutex::new(WriterQueue {
                capacity,
                ..WriterQueue::default()
            })),
            pump: Arc::new(Notify::new()),
            #[cfg(windows)]
            worker: None,
        }
    }

    fn expect_attempts(
        attempted: &mpsc::Receiver<Vec<u8>>,
        respond: &mpsc::Sender<io::Result<usize>>,
        chunks: &[&[u8]],
    ) {
        for &expected in chunks {
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            respond.send(Ok(expected.len())).unwrap();
        }
    }

    #[test]
    fn owned_replies_keep_their_allocations_and_count_toward_capacity() {
        let bytes_per_reply = MAX_READ_CHUNK + 1;
        let mut writer =
            writer_with_capacity(2 * bytes_per_reply + 1 + PtyWriter::INTERACTIVE_HEADROOM);
        let extra = writer.queue.lock().shared_available() - (2 * bytes_per_reply + 1);
        let _reservation = writer.reserve_write(extra).unwrap();
        writer.begin_deferred_write().unwrap();
        writer.write(b"x").unwrap();
        let ordinary = vec![b'a'; bytes_per_reply];
        let guarded = vec![b'b'; bytes_per_reply];
        let ordinary_ptr = ordinary.as_ptr();
        let guarded_ptr = guarded.as_ptr();
        writer.write_owned_reply(ordinary).unwrap();
        writer
            .reply_writer()
            .write(guarded, Some((test_foreground(), 0)))
            .unwrap();
        assert_eq!(
            writer.write_owned_reply(vec![b'c']).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(writer.cancel_deferred_write());
        writer.write_owned_reply(vec![b'c']).unwrap();

        let queue = writer.queue.lock();
        assert_eq!(queue.chunks[0].bytes.as_ptr(), ordinary_ptr);
        assert!(queue.chunks[0].recipient.is_none());
        assert_eq!(queue.chunks[1].bytes.as_ptr(), guarded_ptr);
        assert!(!queue.chunks[1].matches_recipient());
        assert_eq!(queue.chunks[2].bytes, b"c");
    }

    fn test_foreground() -> PtyForeground {
        PtyForeground {
            child_pid: 0,
            executable: Arc::from(std::ffi::OsStr::new("test")),
            #[cfg(unix)]
            master: Arc::new(parking_lot::Mutex::new(
                crate::unix::open(crate::pty_size(crate::test_support::TEST_GEOMETRY))
                    .unwrap()
                    .0,
            )),
        }
    }

    #[test]
    fn rejected_owned_paste_discards_held_input() {
        let mut writer = writer_with_capacity(4096);
        writer.begin_deferred_write().unwrap();
        let held = writer.write_tracked(b"held").unwrap();
        let result = writer.finish_deferred_paste_owned(vec![b'x'; 8192], false);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert!(held.discarded());
        assert!(writer.queue.lock().chunks.is_empty());
    }

    #[test]
    fn owned_paste_keeps_its_allocation_and_releases_held_input_after_delivery() {
        let mut writer = writer_with_capacity(MAX_QUEUED_INPUT);
        let paste = vec![b'x'; MAX_PASTE_WRITE + 1];
        let allocation = paste.as_ptr();
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.write(b"abc").unwrap();
        writer.write(b"x").unwrap();
        writer.finish_deferred_paste_owned(paste, false).unwrap();

        let mut queue = writer.queue.lock();
        let NextChunk::Ready(chunk) = queue.start_chunk() else {
            panic!("expected a paste chunk")
        };
        assert_eq!(chunk.bytes.as_ptr(), allocation);
        let held_capacity = queue.active_paste.as_ref().unwrap().held.bytes.capacity();
        assert!(held_capacity > b"\rabcx".len());
        assert_eq!(queue.bytes, chunk.queue_bytes() + held_capacity);
        queue.finish_chunk(chunk.queue_bytes(), chunk.reply);
        let NextChunk::Ready(held) = queue.start_chunk() else {
            panic!("expected queued input")
        };
        assert_eq!(held.bytes, b"\rabcx");
        assert_eq!(queue.bytes, held_capacity);
        queue.finish_chunk(held.queue_bytes(), held.reply);
        assert_eq!(queue.bytes, 0);
    }

    #[test]
    fn rejected_or_canceled_deferred_write_discards_later_input() {
        const CAPACITY: usize = 4096;

        let (send, received) = mpsc::channel();
        let mut writer = PtyWriter::spawn_with_capacity(SendBytes(send), CAPACITY).unwrap();
        let too_large_with_held_input = vec![0; CAPACITY];

        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        assert_eq!(
            writer
                .finish_deferred_paste(&too_large_with_held_input, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.write_reply(b"reply").unwrap();
        assert!(writer.cancel_deferred_write());
        assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), b"reply");
        writer.write(b"next").unwrap();
        assert_eq!(received.recv_timeout(TEST_TIMEOUT).unwrap(), b"next");
    }

    #[test]
    fn large_replies_and_deferred_pastes_keep_their_order() {
        let (send, received) = mpsc::channel();
        let mut writer = PtyWriter::spawn(SendBytes(send)).unwrap();
        let reply = vec![b'r'; 1024 * 1024 + 1];
        let paste = vec![b'p'; 1024 * 1024 + 2];

        writer.begin_deferred_write().unwrap();
        writer.write(b"next").unwrap();
        writer.write_reply(&reply).unwrap();
        writer.finish_deferred_paste(&paste, false).unwrap();

        let mut bytes = Vec::new();
        while bytes.len() < reply.len() + paste.len() + 4 {
            bytes.extend(received.recv_timeout(TEST_TIMEOUT).unwrap());
        }
        let (actual_reply, rest) = bytes.split_at(reply.len());
        let (actual_paste, next) = rest.split_at(paste.len());
        assert_eq!(actual_reply, reply);
        assert_eq!(actual_paste, paste);
        assert_eq!(next, b"next");
    }

    struct SteppedWriter {
        attempted: mpsc::Sender<Vec<u8>>,
        result: mpsc::Receiver<io::Result<usize>>,
    }

    impl Write for SteppedWriter {
        fn write(
            &mut self,
            data: &[u8],
        ) -> io::Result<usize> {
            self.attempted.send(data.to_vec()).unwrap();
            self.result.recv_timeout(TEST_TIMEOUT).unwrap()
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn stepped_writer(
        capacity: usize
    ) -> (
        PtyWriter,
        mpsc::Receiver<Vec<u8>>,
        mpsc::Sender<io::Result<usize>>,
    ) {
        let (attempted, attempts) = mpsc::channel();
        let (respond, result) = mpsc::channel();
        let writer =
            PtyWriter::spawn_with_capacity(SteppedWriter { attempted, result }, capacity).unwrap();
        (writer, attempts, respond)
    }

    #[test]
    fn interrupt_replaces_queued_paste_without_reordering_other_input() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer.write(b"before").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"before");
        writer.write_reply(b"reply").unwrap();
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer
            .finish_deferred_paste(b"\x1b[200~paste\x1b[201~", true)
            .unwrap();
        writer.write(b"\r").unwrap();
        writer.begin_deferred_write().unwrap();
        writer.write(b"held").unwrap();
        writer.finish_deferred_paste(b"second", false).unwrap();
        writer.write(b"after").unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        assert_eq!(writer.queue.lock().bytes, b"before\x03\rafter".len());
        respond.send(Ok(6)).unwrap();
        expect_attempts(&attempted, &respond, &[b"\x03", b"\r", b"after"]);
    }

    #[test]
    fn interrupt_skips_a_backpressured_raw_paste_and_preserves_release_reservation() {
        let paste = vec![b'p'; MAX_PASTE_WRITE * 2];
        let (mut writer, attempted, respond) =
            stepped_writer(paste.len() + 1 + PtyWriter::INTERACTIVE_HEADROOM);
        writer.begin_deferred_write().unwrap();
        let submit = writer.reserve_write(1).unwrap();
        writer.write_reserved(submit, b"\r", false).unwrap();
        writer.finish_deferred_paste(&paste, false).unwrap();
        let remaining = writer.queue.lock().available();
        let keys = writer.reserve_write(remaining).unwrap();
        assert_eq!(writer.queue.lock().available(), 0);
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
            paste[..MAX_PASTE_WRITE]
        );
        respond.send(Ok(7)).unwrap();
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
            paste[..MAX_PASTE_WRITE]
        );
        let press = b"\x1b[99;5:1u";
        let release = b"\x1b[99;5:3u";
        let paste_charge = writer.queue.lock().bytes - 1;
        let reservation = writer.write_interrupt(press, 64).unwrap().unwrap();
        assert_eq!(writer.queue.lock().bytes, paste_charge + press.len());
        drop(keys);
        writer.write_reserved(reservation, release, true).unwrap();
        assert_eq!(writer.queue.lock().reserved, 0);
        respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
        let expected = [press.as_slice(), release].concat();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
        respond.send(Ok(expected.len())).unwrap();
    }

    #[test]
    fn reply_flood_leaves_room_for_keys_and_a_bounded_interrupt_with_release() {
        let (mut writer, attempted, respond) = stepped_writer(MAX_QUEUED_INPUT);
        let cpr = b"\x1b[1;1R";
        let shared = MAX_QUEUED_INPUT - PtyWriter::INTERACTIVE_HEADROOM;
        let _occupied = writer
            .reserve_write(shared - MAX_READ_CHUNK - cpr.len())
            .unwrap();
        let batch = vec![b'r'; MAX_READ_CHUNK];
        writer.write_owned_reply(batch.clone()).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), batch);
        writer.write_reply(cpr).unwrap();
        assert_eq!(
            writer.write_reply(cpr).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            writer.write_owned_reply(vec![b'r']).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            writer
                .finish_deferred_paste(b"x", false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            writer
                .write_edit_paste(b"x".to_vec(), 0..1, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let _held = writer
            .reserve_write(PtyWriter::INTERACTIVE_HEADROOM - 1)
            .unwrap();
        writer.write(b"k").unwrap();
        assert_eq!(
            writer.write(b"x").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let press = b"\x1b[99;5:1u";
        let release = b"\x1b[99;5:3u";
        let reserved = writer.write_interrupt(press, 64).unwrap().unwrap();
        assert_eq!(
            writer.write_interrupt(press, 64).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.write_reserved(reserved, release, true).unwrap();
        respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
        let expected = [b"k".as_slice(), press, release].concat();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
        respond.send(Ok(expected.len())).unwrap();
    }

    #[test]
    fn tiny_owned_replies_hit_the_chunk_limit_including_the_in_flight_reply() {
        let (mut writer, attempted, respond) = stepped_writer(MAX_QUEUED_INPUT);
        writer.write_owned_reply(vec![b'r']).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"r");
        for _ in 1..MAX_QUEUED_REPLIES {
            writer.write_owned_reply(vec![b'r']).unwrap();
        }
        assert_eq!(
            writer.write_owned_reply(vec![b'r']).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.write(b"k").unwrap();
        respond.send(Ok(1)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"r");
        writer.write_owned_reply(vec![b'r']).unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        writer.write_owned_reply(vec![b'n']).unwrap();

        respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
        expect_attempts(&attempted, &respond, &[b"k\x03", b"n"]);
    }

    #[test]
    fn overallocated_replies_charge_capacity_until_they_finish_or_are_canceled() {
        let (mut writer, attempted, respond) = stepped_writer(1024);
        let mut oversized = Vec::with_capacity(769);
        oversized.push(b'x');
        assert_eq!(
            writer.write_owned_reply(oversized).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let mut first = Vec::with_capacity(512);
        first.push(b'a');
        writer.write_owned_reply(first).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"a");
        let mut second = Vec::with_capacity(256);
        second.push(b'b');
        writer.write_owned_reply(second).unwrap();
        assert_eq!(
            writer.write_owned_reply(vec![b'c']).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        respond.send(Ok(1)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"b");

        let mut third = Vec::with_capacity(512);
        third.push(b'c');
        writer.write_owned_reply(third).unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        let mut last = Vec::with_capacity(511);
        last.push(b'd');
        writer.write_owned_reply(last).unwrap();
        respond.send(Ok(1)).unwrap();
        expect_attempts(&attempted, &respond, &[b"\x03", b"d"]);
    }

    #[test]
    fn tiny_pastes_charge_capacity_before_and_during_delivery() {
        let (mut writer, attempted, respond) = stepped_writer(4096);
        let tiny = |byte, capacity| {
            let mut data = Vec::with_capacity(capacity);
            data.push(byte);
            data
        };

        writer.begin_deferred_write().unwrap();
        let held = writer.write_tracked(b"discarded").unwrap();
        assert_eq!(
            writer
                .finish_deferred_paste_owned(tiny(b'x', 4096), false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(held.discarded());
        assert_eq!(
            writer
                .write_edit_paste(tiny(b'x', 4096), 0..1, false)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );

        writer
            .finish_deferred_paste_owned(tiny(b'a', 1536), false)
            .unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"a");
        writer
            .write_edit_paste(tiny(b'b', 768), 0..1, false)
            .unwrap();
        assert_eq!(
            writer
                .finish_deferred_paste_owned(tiny(b'c', 1536), false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );

        respond.send(Ok(1)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"b");
        let canceled = writer
            .write_edit_paste(tiny(b'c', 1536), 0..1, false)
            .unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        assert!(canceled.discarded());
        writer
            .finish_deferred_paste_owned(tiny(b'd', 1536), false)
            .unwrap();
        assert_eq!(
            writer
                .finish_deferred_paste_owned(tiny(b'e', 960), false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );

        respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\x03");
        writer
            .finish_deferred_paste_owned(tiny(b'e', 960), false)
            .unwrap();
        for expected in [b"d", b"e"] {
            respond.send(Ok(1)).unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
        }
        respond.send(Ok(1)).unwrap();
    }

    #[test]
    fn paste_spans_and_encoded_run_capacity_count_against_the_budget() {
        let (mut writer, attempted, respond) = stepped_writer(4096);
        writer.write(b"blocked").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"blocked");

        let too_many_spans = writer.write_encoded_edit_with_pastes(
            b"x".to_vec(),
            std::iter::repeat_n(0..0, 256),
            false,
            Vec::new(),
            None,
        );
        assert_eq!(
            too_many_spans.err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );

        let mut runs = Vec::with_capacity(256);
        runs.push(EditKeyRun {
            range: 0..1,
            key_len: 1,
        });
        let encoded = writer.write_encoded_edit_with_pastes(
            b"xp".to_vec(),
            std::iter::once(1..2),
            false,
            runs,
            None,
        );
        assert_eq!(encoded.err().unwrap().kind(), io::ErrorKind::WouldBlock);
        assert!(!writer.has_pending_paste());
        respond.send(Ok(7)).unwrap();
    }

    #[test]
    fn growing_a_reply_batch_preserves_interactive_headroom() {
        let (mut writer, attempted, respond) = stepped_writer(16);
        writer.write(b"x").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"x");
        writer.write_owned_reply(b"12345678".to_vec()).unwrap();
        writer.write_reply(b"abc").unwrap();
        let _headroom = writer.reserve_write(4).unwrap();

        respond.send(Ok(1)).unwrap();
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
            b"12345678abc"
        );
        respond.send(Ok(11)).unwrap();
    }

    #[test]
    fn owned_focus_reports_batch_in_order_while_output_is_blocked() {
        let (mut writer, attempted, respond) = stepped_writer(MAX_READ_CHUNK);
        writer.write(b"before").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"before");
        writer.begin_deferred_write().unwrap();
        writer.write(b"held").unwrap();
        let mut expected = Vec::new();
        for _ in 0..4096 {
            writer.write_focus_report(b"\x1b[I".to_vec()).unwrap();
            writer.write_focus_report(b"\x1b[O".to_vec()).unwrap();
            expected.extend_from_slice(b"\x1b[I\x1b[O");
        }
        assert_eq!(writer.queue.lock().chunks.len(), 1);

        writer.write_reply(b"reply").unwrap();
        writer.write_focus_report(b"\x1b[I".to_vec()).unwrap();
        writer.finish_deferred_paste(b"paste", false).unwrap();
        respond.send(Ok(6)).unwrap();
        expect_attempts(
            &attempted,
            &respond,
            &[expected.as_slice(), b"reply", b"\x1b[I", b"paste", b"held"],
        );
    }

    #[test]
    fn growing_a_focus_batch_preserves_interactive_headroom_and_reservations() {
        let (mut writer, attempted, respond) = stepped_writer(32);
        writer.write(b"x").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"x");
        let release = writer.reserve_write(8).unwrap();
        writer.write_focus_report(b"\x1b[I\x1b[O".to_vec()).unwrap();
        writer.write_focus_report(b"\x1b[I\x1b[O".to_vec()).unwrap();
        writer.write_focus_report(b"\x1b[I".to_vec()).unwrap();
        assert_eq!(
            writer
                .write_focus_report(b"\x1b[O".to_vec())
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        writer.write(b"keypress").unwrap();
        writer.write_reserved(release, b"released", true).unwrap();

        respond.send(Ok(1)).unwrap();
        let bytes = b"\x1b[I\x1b[O\x1b[I\x1b[O\x1b[Ikeypressreleased";
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), bytes);
        respond.send(Ok(bytes.len())).unwrap();
    }

    #[test]
    fn interrupt_finishes_started_reply_and_preserves_focus_keys_and_new_replies() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        let reply = b"\x1bP2$sdata\x1b\\";
        writer.write_reply(reply).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), reply);
        writer.write_reply(b"old").unwrap();
        writer.write(b"a").unwrap();
        writer.write_reply(b"old").unwrap();
        writer.write_focus_report(b"\x1b[I".to_vec()).unwrap();
        writer
            .reply_writer()
            .write(b"guarded".to_vec(), Some((test_foreground(), 0)))
            .unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        writer.write_reply(b"new").unwrap();
        respond.send(Ok(3)).unwrap();
        let expected = [&reply[3..], b"a", b"\x1b[I\x03", b"new"].concat();
        let mut output = Vec::new();
        while output.len() < expected.len() {
            let bytes = attempted.recv_timeout(TEST_TIMEOUT).unwrap();
            output.extend_from_slice(&bytes);
            respond.send(Ok(bytes.len())).unwrap();
        }
        assert_eq!(output, expected);
    }

    #[test]
    fn canceled_paste_discards_followups_but_not_independent_input() {
        for active in [false, true] {
            let (mut writer, attempted, respond) = stepped_writer(8192);
            let independent = writer.write_tracked(b"before").unwrap();
            assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"before");
            writer.begin_deferred_write().unwrap();
            let held = writer.write_tracked(b"held press").unwrap();
            let release = writer.reserve_write(16).unwrap();
            writer.finish_deferred_paste(b"paste", false).unwrap();
            let in_flight = if active {
                respond.send(Ok(6)).unwrap();
                assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"paste");
                let queue = writer.queue.lock();
                queue.bytes - queue.active_paste.as_ref().unwrap().held.bytes.capacity()
            } else {
                b"before".len()
            };
            assert!(!held.discarded());
            writer.write_followup(&held, b"held repeat", true).unwrap();
            writer.write(b"ordinary").unwrap();
            writer
                .write_reserved_followup(&held, release, b"held release")
                .unwrap();
            writer.write_interrupt(b"interrupt", 0).unwrap();
            assert!(held.discarded());
            assert!(!independent.discarded());
            assert_eq!(
                writer.queue.lock().bytes,
                in_flight + b"interruptordinary".len()
            );
            let release = writer.reserve_write(16).unwrap();
            writer
                .write_reserved_followup(&held, release, b"late release")
                .unwrap();
            let release = writer.reserve_write(16).unwrap();
            writer
                .write_reserved_followup(&independent, release, b"owed release")
                .unwrap();
            assert_eq!(writer.queue.lock().reserved, 0);
            respond
                .send(if active {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    Ok(6)
                })
                .unwrap();
            writer.write(b"|").unwrap();
            let mut output = Vec::new();
            while !output.ends_with(b"|") {
                let bytes = attempted.recv_timeout(TEST_TIMEOUT).unwrap();
                output.extend_from_slice(&bytes);
                respond.send(Ok(bytes.len())).unwrap();
            }
            assert_eq!(output, b"interruptordinaryowed release|");
        }
    }

    #[test]
    fn released_held_input_keeps_its_followup_through_a_later_paste() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer.begin_deferred_write().unwrap();
        let held = writer.write_tracked(b"press").unwrap();
        let release = writer.reserve_write(16).unwrap();
        writer.finish_deferred_paste(b"first", false).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"first");
        respond.send(Ok(5)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"press");
        respond.send(Ok(1)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"ress");
        writer.begin_deferred_write().unwrap();
        writer.write(b"discard").unwrap();
        writer
            .write_reserved_followup(&held, release, b"release")
            .unwrap();
        writer.finish_deferred_paste(b"second", false).unwrap();
        writer.write_interrupt(b"interrupt", 0).unwrap();
        assert!(!held.discarded());
        respond.send(Ok(4)).unwrap();
        expect_attempts(&attempted, &respond, &[b"release", b"interrupt"]);
    }

    #[test]
    fn interrupt_drops_only_held_input_of_pastes_not_yet_delivered() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.finish_deferred_paste(b"first", false).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"first");
        respond.send(Ok(5)).unwrap();

        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\r");
        assert!(!writer.has_pending_paste());
        writer.begin_deferred_write().unwrap();
        writer.write(b"\r").unwrap();
        writer.finish_deferred_paste(b"second", false).unwrap();
        writer.write_reply(b"reply").unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        respond.send(Err(io::ErrorKind::WouldBlock.into())).unwrap();
        expect_attempts(&attempted, &respond, &[b"\r", b"\x03"]);
    }

    #[test]
    fn canceled_edit_closes_only_the_paste_in_progress() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        let prefix = b"\x01\x0b";
        let first = b"\x1b[200~first\x1b[201~";
        let second = b"\x1b[200~\xc3\xa9\nthird\x1b[201~";
        let boundary = prefix.len() + first.len();
        let delivery = writer
            .write_encoded_edit_with_pastes(
                [prefix.as_slice(), first, second, b"\x18\x18"].concat(),
                [prefix.len()..boundary, boundary..boundary + second.len()],
                true,
                vec![EditKeyRun {
                    range: boundary + second.len()..boundary + second.len() + 2,
                    key_len: 2,
                }],
                None,
            )
            .unwrap();
        writer.write_followup(&delivery, b"\r", true).unwrap();
        expect_attempts(&attempted, &respond, &[prefix.as_slice(), first]);
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), second);
        writer.write_interrupt(b"\x03", 0).unwrap();
        respond.send(Ok(7)).unwrap();
        expect_attempts(&attempted, &respond, &[b"\xa9", b"\x1b[201~", b"\x03"]);
        assert!(delivery.discarded());
    }

    #[test]
    fn rejected_interrupt_preserves_deferred_input() {
        let (mut writer, attempted, respond) = stepped_writer(16);
        let blocked = b"123456789012345";
        writer.write(blocked).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), blocked);
        writer.begin_deferred_write().unwrap();
        let held = writer.write_tracked(b"q").unwrap();

        let result = writer.write_interrupt(b"\x03", INTERRUPT_HEADROOM);
        let still_pending = held.pending();
        writer.finish_deferred_paste(b"", false).unwrap();
        respond.send(Ok(blocked.len())).unwrap();

        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::WouldBlock);
        assert!(still_pending);
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"q");
        respond.send(Ok(1)).unwrap();
    }

    #[test]
    fn rejected_interrupt_preserves_the_editor_paste_and_its_followups() {
        let (mut writer, attempted, respond) = stepped_writer(1024);
        let delivery = writer
            .write_edit_paste(b"paste".to_vec(), 0..5, false)
            .unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"paste");
        writer.write_followup(&delivery, b"\r", true).unwrap();
        let remaining = writer.queue.lock().available();
        let _reservation = writer.reserve_write(remaining).unwrap();
        assert_eq!(
            writer
                .write_interrupt(b"\x03", INTERRUPT_HEADROOM)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock,
        );
        assert!(delivery.pending());
        respond.send(Ok(5)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"\r");
        respond.send(Ok(1)).unwrap();
    }

    #[test]
    fn editor_paste_delivery_is_released_on_success_and_scoped_to_its_writer() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        let (mut other_writer, _, _) = stepped_writer(8192);
        let delivery = writer
            .write_edit_paste(b"paste".to_vec(), 0..5, false)
            .unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"paste");
        assert!(delivery.pending());
        assert_eq!(
            other_writer
                .write_followup(&delivery, b"never written", true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput,
        );
        writer.write_reply(b"reply").unwrap();
        respond.send(Ok(5)).unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"reply");
        assert!(!delivery.pending());
        assert!(!delivery.discarded());

        writer.write_followup(&delivery, b"edit", true).unwrap();
        let later = writer
            .write_edit_paste(b"another".to_vec(), 0..7, false)
            .unwrap();
        writer.write_followup(&later, b"\r", true).unwrap();
        writer.write_interrupt(b"\x03", 0).unwrap();
        assert!(later.discarded());
        assert!(!delivery.discarded());
        respond.send(Ok(5)).unwrap();
        expect_attempts(&attempted, &respond, &[b"edit", b"\x03"]);
    }

    #[test]
    fn editor_paste_is_queued_as_one_interruptible_edit() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer.write(b"before").unwrap();
        assert_eq!(attempted.recv_timeout(TEST_TIMEOUT).unwrap(), b"before");
        let edit = b"\x1b[C\x7f\x1b[200~paste\x1b[201~\x1b[D";
        writer
            .write_edit_paste(edit.to_vec(), 4..edit.len() - 3, true)
            .unwrap();
        writer.write(b"after").unwrap();
        assert!(writer.has_pending_paste());
        writer.write_interrupt(b"\x03", 0).unwrap();
        assert!(!writer.has_pending_paste());
        respond.send(Ok(6)).unwrap();
        expect_attempts(&attempted, &respond, &[b"\x03", b"after"]);
    }

    #[test]
    fn shutdown_discards_a_canceled_paste_and_its_interrupt() {
        let (mut writer, attempted, respond) = stepped_writer(8192);
        writer
            .finish_deferred_paste(b"\x1b[200~paste\x1b[201~", true)
            .unwrap();
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT).unwrap(),
            b"\x1b[200~paste\x1b[201~"
        );
        let reservation = writer.write_interrupt(b"\x03", 1).unwrap().unwrap();
        writer.shutdown();
        assert_eq!(
            writer.write_interrupt(b"\x03", 0).err().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            writer
                .write_reserved(reservation, b"!", false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe,
        );
        {
            let queue = writer.queue.lock();
            assert!(queue.chunks.is_empty());
            assert!(queue.active_paste.is_none());
            assert_eq!(queue.bytes, 0);
            assert_eq!(queue.reserved, 0);
        }
        respond.send(Ok(1)).unwrap();
        assert_eq!(
            attempted.recv_timeout(TEST_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    pub(crate) struct SendBytes(pub(crate) mpsc::Sender<Vec<u8>>);

    impl Write for SendBytes {
        fn write(
            &mut self,
            data: &[u8],
        ) -> io::Result<usize> {
            self.0.send(data.to_vec()).unwrap();
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_permanent_write_failure_discards_the_remainder_and_closes_input() {
        struct FailingWriter(mpsc::Sender<Vec<u8>>, bool);
        impl Write for FailingWriter {
            fn write(
                &mut self,
                data: &[u8],
            ) -> io::Result<usize> {
                if std::mem::replace(&mut self.1, true) {
                    return Err(io::Error::other("injected write failure"));
                }
                self.0.send(data[..2].to_vec()).unwrap();
                Ok(2)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (sent, bytes) = mpsc::channel();
        let (notify, failed) = mpsc::channel();
        let mut writer = PtyWriter::spawn(FailingWriter(sent, false)).unwrap();
        writer.notify_write_failure(move |error| notify.send(error).unwrap());
        writer.write(b"prefix").unwrap();
        assert_eq!(
            failed.recv_timeout(Duration::from_secs(5)).unwrap(),
            "injected write failure"
        );
        assert_eq!(bytes.recv_timeout(Duration::from_secs(5)).unwrap(), b"pr");
        assert_eq!(
            writer.write(b"later").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(bytes.try_recv().is_err());
    }

    #[test]
    fn full_writer_queue_rejects_whole_messages() {
        struct BackpressuredWriter;
        impl Write for BackpressuredWriter {
            fn write(
                &mut self,
                _: &[u8],
            ) -> io::Result<usize> {
                Err(io::ErrorKind::WouldBlock.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        const CAPACITY: usize = 1024 * 1024 * 2;
        let mut writer = PtyWriter::spawn_with_capacity(BackpressuredWriter, CAPACITY).unwrap();
        let release = writer.reserve_write(1).unwrap();
        writer.write(&vec![0; CAPACITY - 2]).unwrap();
        assert_eq!(
            writer.write(b"ab").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.write(b"c").unwrap();
        writer.write_reserved(release, b"r", true).unwrap();
        writer.begin_deferred_write().unwrap();
        assert_eq!(
            writer.write(b"d").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.cancel_deferred_write();
    }
}
