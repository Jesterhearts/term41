use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use terminal41::HostCommand;
use terminal41::KittyFilePolicyHandle;
use terminal41::KittyFileRequest;
use terminal41::MAX_PENDING_KITTY_FILE_REPLIES;
use terminal41::PreparedKittyFile;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use super::PaneSession;
use super::PermissionDecision;
use super::TabMessage;
use super::ViewId;
use super::WindowHost;
#[cfg(test)]
use super::interaction::PtyWriteKind;
use crate::app_events::WindowProxy;
use crate::session::SessionRoute;

const WORKERS: usize = 2;
const QUEUE_CAPACITY: usize = 4;

struct KittyFileJob {
    tab_id: ViewId,
    request: KittyFileRequest,
    route: Weak<SessionRoute>,
    policy: KittyFilePolicyHandle,
    proxy: WindowProxy,
    #[cfg(test)]
    gate: Option<Arc<Mutex<()>>>,
}

#[derive(Default)]
pub(super) struct PendingKittyFileReplies {
    // Keep a slot from the first permission decision through delivery so
    // a rejection cannot pass a request that is still waiting for consent.
    replies: VecDeque<KittyFileReply>,
    // Track prepared files and denial replies currently queued or rendering on
    // the terminal worker so both queues stay within
    // MAX_PENDING_KITTY_FILE_REPLIES.
    in_flight_worker_replies: Arc<AtomicUsize>,
    warned_full: bool,
}

struct WorkerReplySlots {
    counter: Arc<AtomicUsize>,
    count: usize,
}

impl WorkerReplySlots {
    fn acquire(
        counter: &Arc<AtomicUsize>,
        count: usize,
    ) -> Self {
        counter.fetch_add(count, Ordering::AcqRel);
        Self {
            counter: Arc::clone(counter),
            count,
        }
    }
}

impl Drop for WorkerReplySlots {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.count, Ordering::Release);
    }
}

enum KittyFileReply {
    AwaitingPermission,
    AwaitingWorker,
    Denied(Vec<u8>),
}

impl PendingKittyFileReplies {
    fn has_room(
        &mut self,
        tab_id: ViewId,
    ) -> bool {
        let pending = self
            .replies
            .len()
            .saturating_add(self.in_flight_worker_replies.load(Ordering::Acquire));
        if pending < MAX_PENDING_KITTY_FILE_REPLIES {
            self.warned_full = false;
            return true;
        }
        if !self.warned_full {
            self.warned_full = true;
            warn!(
                "Dropping Kitty file replies for tab {} because its reply queue is full",
                tab_id.0
            );
        }
        false
    }

    pub(super) fn await_permission(&mut self) {
        self.replies.push_back(KittyFileReply::AwaitingPermission);
    }
}

pub(super) fn kitty_file_reply_queue_with_room(
    target: &mut PaneSession,
    tab_id: ViewId,
) -> Option<&mut PendingKittyFileReplies> {
    let pending = &mut target.pending_kitty_file_replies;
    (!target.route.exited.load(Ordering::Acquire) && pending.has_room(tab_id)).then_some(pending)
}

pub(super) fn queue_kitty_file_denial(
    host: &mut WindowHost,
    tab_id: ViewId,
    reply: Vec<u8>,
) {
    if reply.is_empty() {
        return;
    }
    let Some(pending) = host
        .input
        .endpoints
        .get_mut(&tab_id)
        .and_then(|target| kitty_file_reply_queue_with_room(target, tab_id))
    else {
        return;
    };
    pending.replies.push_back(KittyFileReply::Denied(reply));
    flush_kitty_file_denials(host, tab_id);
}

pub(super) fn resolve_kitty_file_request(
    host: &mut WindowHost,
    tab_id: ViewId,
    request: KittyFileRequest,
    decision: PermissionDecision,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    // Only requests admitted by the permission queue reserve a consent slot.
    let Some(reply) = target
        .pending_kitty_file_replies
        .replies
        .iter_mut()
        .find(|reply| matches!(reply, KittyFileReply::AwaitingPermission))
    else {
        return;
    };
    if decision == PermissionDecision::Allow
        && request.allowed_by_policy(
            &target.kitty_file_policy,
            &host.session.config.feature_permissions,
        )
    {
        let job = KittyFileJob {
            tab_id,
            request: request.clone(),
            route: Arc::downgrade(&target.route),
            policy: target.kitty_file_policy.clone(),
            proxy: host.render.event_proxy.clone(),
            #[cfg(test)]
            gate: None,
        };
        match kitty_file_queue().and_then(|queue| queue.submit(job)) {
            Ok(()) => {
                *reply = KittyFileReply::AwaitingWorker;
                return;
            }
            Err(error) => warn!("Could not queue Kitty file job: {error}"),
        }
    }

    *reply = KittyFileReply::Denied(request.denial_reply());
    flush_kitty_file_denials(host, tab_id);
}

#[derive(Default)]
struct KittyFileQueue {
    pending: Mutex<VecDeque<KittyFileJob>>,
    ready: Notify,
}

fn kitty_file_queue() -> std::io::Result<&'static KittyFileQueue> {
    static QUEUE: OnceLock<Arc<KittyFileQueue>> = OnceLock::new();
    // Cache the queue only after the runtime is available so setup can retry.
    let runtime = runtime41::io_runtime()?;
    let queue = QUEUE.get_or_init(|| {
        let queue = Arc::new(KittyFileQueue::default());
        runtime.spawn(run_kitty_file_jobs(queue.clone()));
        queue
    });
    Ok(queue)
}

impl KittyFileQueue {
    fn submit(
        &self,
        job: KittyFileJob,
    ) -> std::io::Result<()> {
        let mut pending = self.pending.lock();
        if pending.len() >= QUEUE_CAPACITY {
            return Err(std::io::Error::other("worker queue is full"));
        }
        pending.push_back(job);
        drop(pending);
        self.ready.notify_one();
        Ok(())
    }

    fn take_ready(
        &self,
        active: &[(tokio::task::Id, ViewId)],
    ) -> Option<KittyFileJob> {
        let mut pending = self.pending.lock();
        // A later job on another tab can run while this tab waits for its
        // reply.
        let index = pending
            .iter()
            .position(|job| !active.iter().any(|&(_, tab)| tab == job.tab_id))?;
        pending.remove(index)
    }
}

async fn run_kitty_file_jobs(queue: Arc<KittyFileQueue>) {
    let mut jobs = JoinSet::new();
    let mut active = Vec::with_capacity(WORKERS);
    loop {
        while active.len() < WORKERS
            && let Some(job) = queue.take_ready(&active)
        {
            let tab_id = job.tab_id;
            if let Some(id) = start_kitty_file_job(&mut jobs, job) {
                active.push((id, tab_id));
            }
        }
        tokio::select! {
            Some(result) = jobs.join_next_with_id(), if !active.is_empty() => {
                let id = match result {
                    Ok((id, ())) => id,
                    Err(error) => {
                        warn!("Kitty file job failed: {error}");
                        error.id()
                    }
                };
                active.retain(|&(job, _)| job != id);
            }
            () = queue.ready.notified(), if active.len() < WORKERS => {}
        }
    }
}

fn start_kitty_file_job(
    jobs: &mut JoinSet<()>,
    job: KittyFileJob,
) -> Option<tokio::task::Id> {
    let tab_id = job.tab_id;
    let proxy = job.proxy.clone();
    let fallback = job.request.clone();
    let (send, prepared) = oneshot::channel();
    if let Err((error, job)) = runtime41::spawn_blocking_owned(job, move |job| {
        let _ = send.send(prepare_kitty_file(job));
    }) {
        warn!("Could not start Kitty file job: {error}");
        send_kitty_file_reply(&proxy, tab_id, job.request.reject());
        return None;
    }

    let handle = jobs.spawn(async move {
        let file = prepared.await.unwrap_or_else(|error| {
            warn!("Kitty file worker stopped before replying: {error}");
            fallback.reject()
        });
        send_kitty_file_reply(&proxy, tab_id, file);
    });
    Some(handle.id())
}

fn prepare_kitty_file(job: KittyFileJob) -> PreparedKittyFile {
    #[cfg(test)]
    if let Some(gate) = &job.gate {
        let _guard = gate.lock();
    }
    if job
        .route
        .upgrade()
        .is_none_or(|route| route.exited.load(Ordering::Acquire))
    {
        return job.request.reject();
    }
    let config = config41::config();
    let permitted = job
        .request
        .allowed_by_policy(&job.policy, &config.feature_permissions);
    if permitted {
        job.request.prepare_with_limits(config.limits)
    } else {
        job.request.reject()
    }
}

fn send_kitty_file_reply(
    proxy: &WindowProxy,
    tab_id: ViewId,
    file: PreparedKittyFile,
) {
    proxy.send_tab_event(tab_id, TabMessage::KittyFileReady(Box::new(file)));
}

pub(super) fn finish_kitty_file_request(
    host: &mut WindowHost,
    tab_id: ViewId,
    file: PreparedKittyFile,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    if target
        .pending_kitty_file_replies
        .replies
        .pop_front_if(|reply| matches!(reply, KittyFileReply::AwaitingWorker))
        .is_none()
    {
        return;
    }
    apply_kitty_file_reply(host, tab_id, file);
    flush_kitty_file_denials(host, tab_id);
}

fn flush_kitty_file_denials(
    host: &mut WindowHost,
    tab_id: ViewId,
) {
    let Some(target) = host.input.endpoints.get_mut(&tab_id) else {
        return;
    };
    let pending = &mut target.pending_kitty_file_replies.replies;
    // The front may still be waiting for consent or for a file worker.
    if !matches!(pending.front(), Some(KittyFileReply::Denied(_)))
        || target.route.exited.load(Ordering::Acquire)
    {
        return;
    }
    let mut replies = Vec::new();
    while let Some(KittyFileReply::Denied(reply)) =
        pending.pop_front_if(|reply| matches!(reply, KittyFileReply::Denied(_)))
    {
        replies.push(reply);
    }
    let slot = target.terminal_worker.is_started().then(|| {
        Box::new(WorkerReplySlots::acquire(
            &target.pending_kitty_file_replies.in_flight_worker_replies,
            replies.len(),
        )) as terminal41::HostCommandSlot
    });
    let effects = target.run_host_command(HostCommand::KittyFileDenials { replies, slot });
    #[cfg(test)]
    if let Some(effects) = effects
        && !effects.host_bytes.is_empty()
    {
        let queued = target.terminal.lock().queue_host_reply(&effects.host_bytes);
        if let Err(error) = queued {
            host.show_pty_write_error(error, PtyWriteKind::Reply);
        }
    }
    #[cfg(not(test))]
    let _ = (host, effects);
}

fn apply_kitty_file_reply(
    host: &mut WindowHost,
    tab_id: ViewId,
    file: PreparedKittyFile,
) {
    let Some(target) = host.input.endpoints.get(&tab_id) else {
        return;
    };
    if target.route.exited.load(Ordering::Acquire) {
        return;
    }
    let slot = target.terminal_worker.is_started().then(|| {
        Box::new(WorkerReplySlots::acquire(
            &target.pending_kitty_file_replies.in_flight_worker_replies,
            1,
        )) as terminal41::HostCommandSlot
    });
    let effects = target.run_host_command(HostCommand::ApplyKittyFile {
        file: Box::new(file),
        slot,
    });
    #[cfg(test)]
    if let Some(effects) = effects
        && !effects.host_bytes.is_empty()
    {
        let queued = target.terminal.lock().queue_host_reply(&effects.host_bytes);
        if let Err(error) = queued {
            host.show_pty_write_error(error, PtyWriteKind::Reply);
        }
    }
    #[cfg(not(test))]
    let _ = (host, effects);
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc::Receiver;
    use std::time::Duration;

    use terminal41::TerminalProcessor;
    use terminal41::test_support::TestTerm;

    use super::*;
    use crate::app_events::AppEvent;
    use crate::window_host::PermissionRequest;
    use crate::window_host::permission_dispatch::request_permission;
    use crate::window_host::permission_dispatch::settle_permission_modal;
    use crate::window_host::test_support::headless_host;
    use crate::window_host::test_support::test_pty;

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn file_query(
        terminal: &mut TestTerm,
        image_id: u32,
    ) -> KittyFileRequest {
        // /dev/null is not a regular file, so an approval replies with EINVAL.
        terminal.process(
            format!("\x1b_Ga=q,t=f,f=32,s=1,v=1,i={image_id};L2Rldi9udWxs\x1b\\").as_bytes(),
        );
        terminal.effects.kitty_file_requests.pop().unwrap()
    }

    fn receive_file_reply(
        events: &Receiver<AppEvent>,
        tab: ViewId,
    ) -> TabMessage {
        match events.recv_timeout(TIMEOUT).unwrap() {
            AppEvent::Tab(id, message @ TabMessage::KittyFileReady(_)) if id == tab => message,
            _ => panic!("expected a Kitty file reply for tab {tab:?}"),
        }
    }

    fn take_replies(
        host: &WindowHost,
        tab: ViewId,
    ) -> Vec<u8> {
        TerminalProcessor::new()
            .process_bytes(&mut host.input.endpoints[&tab].terminal.lock(), b"")
            .host_bytes
    }

    fn request_file_permission(
        host: &mut WindowHost,
        tab: ViewId,
        request: KittyFileRequest,
    ) {
        request_permission(host, tab, PermissionRequest::KittyFile(Box::new(request)));
    }

    #[test]
    fn kitty_file_denial_waits_for_a_stalled_approval() {
        let (mut host, events) = headless_host();
        let mut terminal = TestTerm::new_80x24();
        let approved = file_query(&mut terminal, 7);
        let denied = file_query(&mut terminal, 8);
        let tab = ViewId(1);
        let (endpoint, _reader) = test_pty(tab, terminal.inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        request_file_permission(&mut host, tab, approved);
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        // Hold the posted worker result while the window resolves the denial.
        let approval_reply = receive_file_reply(&events, tab);
        request_file_permission(&mut host, tab, denied);
        settle_permission_modal(&mut host, PermissionDecision::Deny);
        assert!(take_replies(&host, tab).is_empty());

        host.handle_tab_message(tab, approval_reply);
        assert_eq!(
            take_replies(&host, tab),
            b"\x1b_Gi=7;EINVAL: invalid data\x1b\\\x1b_Gi=8;EPERM\x1b\\",
        );
    }

    #[test]
    fn kitty_file_replies_stay_bounded_behind_a_stalled_approval() {
        const CHILD: &str = "TERM41_TEST_KITTY_FILE_REPLY_LIMIT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            check_reply_limit();
        } else {
            run_in_test_subprocess(
                "kitty_file_replies_stay_bounded_behind_a_stalled_approval",
                CHILD,
            );
        }
    }

    fn check_reply_limit() {
        let (mut host, events) = headless_host();
        let tab = ViewId(1);
        let (endpoint, _reader) = test_pty(tab, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let mut terminal = TestTerm::new_80x24();
        let (blocker_host, _blocker_events) = headless_host();
        let blockers = worker_blockers();
        let stalls = stall_workers(&blockers, &blocker_host, file_query(&mut terminal, 1));

        request_file_permission(&mut host, tab, file_query(&mut terminal, 1));
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        host.input.active_tab = None;
        for id in 2..=4097 {
            request_file_permission(&mut host, tab, file_query(&mut terminal, id));
        }
        assert_eq!(
            host.input.endpoints[&tab]
                .pending_kitty_file_replies
                .replies
                .len(),
            MAX_PENDING_KITTY_FILE_REPLIES,
        );
        assert!(take_replies(&host, tab).is_empty());
        assert_eq!(kitty_file_queue().unwrap().pending.lock().len(), 1);

        drop(stalls);
        host.handle_tab_message(tab, receive_file_reply(&events, tab));
        let mut expected = b"\x1b_Gi=1;EINVAL: invalid data\x1b\\".to_vec();
        for id in 2..=MAX_PENDING_KITTY_FILE_REPLIES {
            expected.extend_from_slice(format!("\x1b_Gi={id};EPERM\x1b\\").as_bytes());
        }
        assert_eq!(take_replies(&host, tab), expected);
        assert!(
            host.input.endpoints[&tab]
                .pending_kitty_file_replies
                .replies
                .is_empty()
        );

        request_file_permission(&mut host, tab, file_query(&mut terminal, 4098));
        assert_eq!(take_replies(&host, tab), b"\x1b_Gi=4098;EPERM\x1b\\");
    }

    #[test]
    fn kitty_file_replies_follow_request_order_across_both_overflows() {
        const CHILD: &str = "TERM41_TEST_KITTY_FILE_OVERFLOW_CHILD";
        if std::env::var_os(CHILD).is_some() {
            check_fifo_across_overflows();
        } else {
            // Saturate the real worker queue without interfering with other
            // tests.
            run_in_test_subprocess(
                "kitty_file_replies_follow_request_order_across_both_overflows",
                CHILD,
            );
        }
    }

    fn check_fifo_across_overflows() {
        let (mut host, events) = headless_host();
        let tab = ViewId(1);
        let (endpoint, _reader) = test_pty(tab, TestTerm::new_80x24().inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let mut terminal = TestTerm::new_80x24();

        request_file_permission(&mut host, tab, file_query(&mut terminal, 1));
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        let first_reply = receive_file_reply(&events, tab);

        let (blocker_host, _blocker_events) = headless_host();
        let blockers = worker_blockers();
        let stalls = stall_workers(&blockers, &blocker_host, file_query(&mut terminal, 1));
        let queue = kitty_file_queue().unwrap();

        for id in 2..=6 {
            request_file_permission(&mut host, tab, file_query(&mut terminal, id));
        }
        assert!(host.modals.permissions.active().is_some());
        assert_eq!(host.modals.permissions.queued().len(), 3);
        assert!(take_replies(&host, tab).is_empty());

        for _ in 2..=5 {
            settle_permission_modal(&mut host, PermissionDecision::Allow);
        }
        assert!(host.modals.permissions.active().is_none());
        assert_eq!(queue.pending.lock().len(), QUEUE_CAPACITY);
        request_file_permission(&mut host, tab, file_query(&mut terminal, 7));
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        assert!(take_replies(&host, tab).is_empty());

        host.handle_tab_message(tab, first_reply);
        assert_eq!(
            take_replies(&host, tab),
            b"\x1b_Gi=1;EINVAL: invalid data\x1b\\"
        );
        drop(stalls);
        for _ in 2..=5 {
            host.handle_tab_message(tab, receive_file_reply(&events, tab));
        }
        let mut expected = Vec::new();
        for id in 2..=5 {
            expected
                .extend_from_slice(format!("\x1b_Gi={id};EINVAL: invalid data\x1b\\").as_bytes());
        }
        expected.extend_from_slice(b"\x1b_Gi=6;EPERM\x1b\\\x1b_Gi=7;EPERM\x1b\\");
        assert_eq!(take_replies(&host, tab), expected);
    }

    struct WorkerBlocker {
        id: ViewId,
        policy: KittyFilePolicyHandle,
        gate: Arc<Mutex<()>>,
        route: Arc<SessionRoute>,
    }

    fn worker_blockers() -> [WorkerBlocker; WORKERS] {
        std::array::from_fn(|index| {
            let terminal = TestTerm::new_80x24().inner;
            WorkerBlocker {
                id: ViewId(2 + index as u64),
                policy: terminal.kitty_file_policy_handle(),
                gate: Arc::new(Mutex::new(())),
                route: Arc::new(SessionRoute::new(Default::default(), false)),
            }
        })
    }

    fn stall_workers<'a>(
        blockers: &'a [WorkerBlocker; WORKERS],
        host: &WindowHost,
        request: KittyFileRequest,
    ) -> Vec<parking_lot::MutexGuard<'a, ()>> {
        let queue = kitty_file_queue().unwrap();
        let mut stalls = Vec::new();
        for blocker in blockers {
            stalls.push(blocker.gate.lock());
            queue
                .submit(KittyFileJob {
                    tab_id: blocker.id,
                    request: request.clone(),
                    route: Arc::downgrade(&blocker.route),
                    policy: blocker.policy.clone(),
                    proxy: host.event_proxy().clone(),
                    gate: Some(Arc::clone(&blocker.gate)),
                })
                .unwrap();
        }
        let deadline = std::time::Instant::now() + TIMEOUT;
        while !queue.pending.lock().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "workers did not start"
            );
            std::thread::park_timeout(Duration::from_millis(1));
        }
        stalls
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kitty_file_queue_recovers_from_worker_spawn_failure() {
        const CHILD: &str = "TERM41_TEST_KITTY_FILE_SPAWN_FAILURE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            check_worker_spawn_recovery();
            return;
        }

        // The thread limit must apply only to this test's process.
        run_in_test_subprocess("kitty_file_queue_recovers_from_worker_spawn_failure", CHILD);
    }

    fn run_in_test_subprocess(
        test: &str,
        child: &str,
    ) {
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::{test}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(child, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}{stderr}"
        );
        if !stderr.is_empty() {
            eprint!("{stderr}");
        }
    }

    #[cfg(target_os = "linux")]
    fn check_worker_spawn_recovery() {
        use rustix::process::Resource;
        use rustix::process::Rlimit;
        use rustix::process::getrlimit;
        use rustix::process::setrlimit;

        runtime41::io_runtime().unwrap();
        let (mut host, events) = headless_host();
        let mut terminal = TestTerm::new_80x24();
        let first = file_query(&mut terminal, 7);
        let second = file_query(&mut terminal, 8);
        let tab = ViewId(1);
        let (endpoint, _reader) = test_pty(tab, terminal.inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);

        let original = getrlimit(Resource::Nproc);
        setrlimit(
            Resource::Nproc,
            Rlimit {
                current: Some(0),
                ..original
            },
        )
        .unwrap();
        match std::thread::Builder::new().spawn(|| {}) {
            Ok(thread) => {
                thread.join().unwrap();
                eprintln!("Skipping: the OS does not enforce RLIMIT_NPROC for this process");
                return;
            }
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock),
        }

        request_file_permission(&mut host, tab, first);
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        let reply = receive_file_reply(&events, tab);
        setrlimit(Resource::Nproc, original).unwrap();
        host.handle_tab_message(tab, reply);
        assert_eq!(take_replies(&host, tab), b"\x1b_Gi=7;EPERM\x1b\\");

        request_file_permission(&mut host, tab, second);
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        host.handle_tab_message(tab, receive_file_reply(&events, tab));
        assert_eq!(
            take_replies(&host, tab),
            b"\x1b_Gi=8;EINVAL: invalid data\x1b\\"
        );
    }

    fn file_job(
        host: &WindowHost,
        endpoint: &PaneSession,
        tab_id: ViewId,
        request: KittyFileRequest,
        gate: Option<Arc<Mutex<()>>>,
    ) -> KittyFileJob {
        KittyFileJob {
            tab_id,
            request,
            route: Arc::downgrade(&endpoint.route),
            policy: endpoint.kitty_file_policy.clone(),
            proxy: host.event_proxy().clone(),
            gate,
        }
    }

    #[test]
    fn a_busy_tab_does_not_hold_up_a_file_job_on_another_tab() {
        let queue = Arc::new(KittyFileQueue::default());
        let worker = runtime41::io_runtime()
            .unwrap()
            .spawn(run_kitty_file_jobs(queue.clone()));
        let (first_window, first_events) = headless_host();
        let (second_window, second_events) = headless_host();
        let mut first_terminal = TestTerm::new_80x24();
        let mut second_terminal = TestTerm::new_80x24();
        let query = b"\x1b_Ga=q,t=f,f=32,s=1,v=1,i=7;L3RtcC9pbWFnZS5yZ2Jh\x1b\\";
        first_terminal.process(query);
        second_terminal.process(query);
        let first_request = first_terminal.effects.kitty_file_requests.pop().unwrap();
        let second_request = second_terminal.effects.kitty_file_requests.pop().unwrap();
        let first = ViewId(1);
        let second = ViewId(2);
        let (first_endpoint, _first_reader) = test_pty(first, first_terminal.inner, "exec cat");
        let (second_endpoint, _second_reader) = test_pty(second, second_terminal.inner, "exec cat");
        let gate = Arc::new(Mutex::new(()));
        let stall = gate.lock();
        queue
            .submit(file_job(
                &first_window,
                &first_endpoint,
                first,
                first_request.clone(),
                Some(Arc::clone(&gate)),
            ))
            .unwrap();
        queue
            .submit(file_job(
                &first_window,
                &first_endpoint,
                first,
                first_request,
                None,
            ))
            .unwrap();
        queue
            .submit(file_job(
                &second_window,
                &second_endpoint,
                second,
                second_request,
                None,
            ))
            .unwrap();

        receive_file_reply(&second_events, second);
        drop(stall);
        for _ in 0..2 {
            receive_file_reply(&first_events, first);
        }
        worker.abort();
    }
}
