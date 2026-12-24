use std::sync::OnceLock;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;
use std::time::Instant;

use notify41::EventKind;
use notify41::Urgency;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use super::InputRuntime;
use super::TabId;
use super::WindowHost;

#[cfg(windows)]
const JOB_ENDED: &str = "Shell child processes finished";
#[cfg(not(windows))]
const JOB_ENDED: &str = "Shell regained the foreground";

type Key = (TabId, String);

struct Recipient {
    // A desktop banner can outlive its tab. Never retain the PTY here.
    proxy: crate::app_events::WindowProxy,
    group: u32,
}

struct Active {
    key: Key,
    id: notify41::Id,
    recipient: Option<Box<Recipient>>,
    options: terminal41::NotificationOptions,
}

struct Banner {
    title: String,
    body: String,
    urgency: Urgency,
    options: terminal41::NotificationOptions,
    recipient: Option<Box<Recipient>>,
}

enum Request {
    Show(Option<Key>, Banner),
    Close(Key),
}

struct NotificationWorker {
    sender: mpsc::Sender<Request>,
    shutdown: Mutex<Option<WorkerShutdown>>,
}

struct WorkerShutdown {
    stop: oneshot::Sender<()>,
    done: std_mpsc::Receiver<()>,
}

const NOTIFICATION_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

impl NotificationWorker {
    fn start() -> std::io::Result<Self> {
        let runtime = runtime41::io_runtime()?;
        // Bound the backlog if the desktop service stops responding.
        let (sender, receiver) = mpsc::channel(8);
        let (stop, stopping) = oneshot::channel();
        let (finished, done) = std_mpsc::channel();
        runtime.spawn(async move {
            let mut service = notify41::Service::default();
            tokio::select! {
                biased;
                _ = stopping => {}
                () = deliver_notifications(&mut service, receiver) => {}
            }
            if let Err(error) = service.shutdown().await {
                log::warn!("Could not shut down notifications: {error}");
            }
            let _ = finished.send(());
        });
        Ok(Self {
            sender,
            shutdown: Mutex::new(Some(WorkerShutdown { stop, done })),
        })
    }

    fn stop(&self) {
        if let Some(WorkerShutdown { stop, done }) = self.shutdown.lock().take() {
            let _ = stop.send(());
            // A filesystem stall must not keep the application from exiting.
            if let Err(error) = done.recv_timeout(NOTIFICATION_SHUTDOWN_GRACE) {
                log::warn!("Notification worker did not finish cleanup: {error}");
            }
        }
    }
}

static NOTIFICATIONS: OnceLock<Option<NotificationWorker>> = OnceLock::new();

pub(crate) fn shutdown_notifications() {
    if let Some(worker) = NOTIFICATIONS.get_or_init(|| None) {
        worker.stop();
    }
}

async fn deliver_notifications(
    service: &mut notify41::Service,
    mut receiver: mpsc::Receiver<Request>,
) {
    let mut ids = std::collections::VecDeque::new();
    loop {
        tokio::select! {
            request = receiver.recv() => {
                let Some(request) = request else { break };
                let result = show_notification(service, &mut ids, request).await;
                ids.retain(|item| service.is_current(&item.id));
                if let Err(error) = result {
                    log::warn!("Could not deliver desktop notification: {error}");
                }
            }
            signal = service.next_event() => {
                if let Some(event) = signal {
                    handle_signal(&mut ids, event);
                } else {
                    ids.clear();
                }
            }
        }
    }
}

fn handle_signal(
    ids: &mut std::collections::VecDeque<Active>,
    event: notify41::Event,
) {
    let notify41::Event { id, kind } = event;
    let button = match kind {
        EventKind::Closed => None,
        EventKind::Activated => Some(0),
        EventKind::Button(index) => Some(index.get()),
    };
    let Some(index) = ids.iter().position(|item| item.id == id) else {
        return;
    };
    let item = &mut ids[index];
    if let Some(target) = &item.recipient
        && let Some(reply) = item.options.response(&item.key.1, button)
    {
        item.options.report = false;
        target.proxy.send_tab_event(
            item.key.0,
            super::TabMessage::NotificationReply {
                group: target.group,
                bytes: reply,
            },
        );
    }
    if kind == EventKind::Closed {
        ids.remove(index);
    }
}

async fn show_notification(
    service: &mut notify41::Service,
    ids: &mut std::collections::VecDeque<Active>,
    message: Request,
) -> notify41::Result<()> {
    let (key, banner) = match message {
        Request::Close(key) => {
            if let Some(index) = ids.iter().position(|item| item.key == key) {
                service.close(ids[index].id.clone()).await?;
                ids.remove(index);
            }
            return Ok(());
        }
        Request::Show(key, banner) => (key, banner),
    };
    let previous = key
        .as_ref()
        .filter(|key| !key.1.is_empty())
        .and_then(|key| ids.iter().position(|item| &item.key == key));
    let mut options = banner.options;
    let icon = std::mem::take(&mut options.icon);
    let image = if options.icon_name.is_none() {
        decode_notification_icon(icon).await
    } else {
        None
    };
    let id = service
        .show(
            previous.map(|index| ids[index].id.clone()),
            notify41::Banner {
                title: banner.title,
                body: banner.body,
                urgency: banner.urgency,
                report: options.report && banner.recipient.is_some(),
                buttons: options.buttons.clone(),
                icon: image,
                icon_name: options.icon_name.take(),
                timeout_ms: options.timeout_ms,
            },
        )
        .await?;
    if let Some(key) = key {
        if let Some(index) = previous {
            ids.remove(index);
        }
        if ids.len() == 128 {
            ids.pop_front();
        }
        ids.push_back(Active {
            key,
            id,
            recipient: banner.recipient,
            options,
        });
    }
    Ok(())
}

async fn decode_notification_icon(icon: Vec<u8>) -> Option<notify41::Icon> {
    if !icon.starts_with(b"\x89PNG\r\n\x1a\n") && !icon.starts_with(b"\xff\xd8\xff") {
        return None;
    }
    match tokio::task::spawn_blocking(move || {
        let (width, height, rgba) = image41::decode_static_rgba(&icon, 1024 * 1024)?;
        Some(notify41::Icon {
            width,
            height,
            rgba,
        })
    })
    .await
    {
        Ok(icon) => icon,
        Err(error) => {
            log::warn!("Could not decode desktop notification icon: {error}");
            None
        }
    }
}

fn window_allows_notifications(
    input: &InputRuntime,
    focus: Option<bool>,
    enabled: bool,
) -> bool {
    enabled && !input.window_focused && focus == Some(false)
}

pub(super) fn command_finished(
    host: &WindowHost,
    id: TabId,
    exit: Option<i64>,
) {
    if let Some(message) = completion_message(
        &host.input,
        id,
        host.window.as_ref().map(|window| window.has_focus()),
        config41::config().shell_integration.notify_on_finish,
        exit,
    ) {
        send(message);
    }
}

fn completion_message(
    input: &InputRuntime,
    id: TabId,
    focus: Option<bool>,
    enabled: bool,
    exit: Option<i64>,
) -> Option<String> {
    if !window_allows_notifications(input, focus, enabled)
        || !input.endpoints.contains_key(&id)
        || input.closing_tabs.contains(&id)
    {
        return None;
    }
    Some(match exit {
        Some(0) => "Command finished successfully".into(),
        Some(code) => format!("Command exited with status {code}"),
        None => "Command finished".into(),
    })
}

pub(super) fn terminal_message(message: String) {
    send(message);
}

fn matches_occasion(
    input: &InputRuntime,
    tab: TabId,
    occasion: terminal41::Occasion,
) -> bool {
    use terminal41::Occasion;
    let hidden = input.active_tab != Some(tab) || input.window_hidden;
    match occasion {
        Occasion::Always => true,
        Occasion::Unfocused => hidden || !input.window_focused,
        Occasion::Invisible => hidden,
    }
}

pub(super) fn kitty_message(
    host: &WindowHost,
    tab: TabId,
    message: terminal41::DesktopNotification,
) {
    use terminal41::DesktopNotification;
    let request = match message {
        DesktopNotification::Close(id) => Request::Close((tab, id)),
        DesktopNotification::Show {
            id,
            title,
            body,
            urgency,
            occasion,
            options,
        } => {
            if !matches_occasion(&host.input, tab, occasion) {
                return;
            }
            let title = if title.is_empty() {
                "term41".to_owned()
            } else {
                format!("term41: {title}")
            };
            let recipient = host.input.endpoints.get(&tab).and_then(|endpoint| {
                if !options.report && !options.close_report {
                    return None;
                }
                Some(Box::new(Recipient {
                    proxy: host.render.event_proxy.clone(),
                    group: endpoint.foreground.process_group()?,
                }))
            });
            Request::Show(
                (!id.is_empty() || recipient.is_some()).then_some((tab, id)),
                Banner {
                    title,
                    body,
                    urgency: match urgency {
                        0 => Urgency::Low,
                        2 => Urgency::Critical,
                        _ => Urgency::Normal,
                    },
                    options,
                    recipient,
                },
            )
        }
    };
    enqueue(request);
}

fn send(message: String) {
    enqueue(Request::Show(
        None,
        Banner {
            title: "term41".into(),
            body: message,
            urgency: Urgency::Normal,
            options: Default::default(),
            recipient: None,
        },
    ));
}

fn enqueue(request: Request) {
    let worker = NOTIFICATIONS.get_or_init(|| match NotificationWorker::start() {
        Ok(worker) => Some(worker),
        Err(error) => {
            log::warn!("Could not start notification worker: {error}");
            None
        }
    });
    if let Some(worker) = worker
        && let Err(error) = worker.sender.try_send(request)
    {
        log::debug!("Dropped command notification: {error}");
    }
}

#[test]
fn notification_icons_decode_only_supported_images_within_the_budget() {
    fn rgba_png(size: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, size, size);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[13, 42, 77, 120].repeat(size as usize * size as usize))
            .unwrap();
        writer.finish().unwrap();
        bytes
    }

    runtime41::io_runtime().unwrap().block_on(async {
        let icon = decode_notification_icon(rgba_png(1)).await.unwrap();
        assert_eq!((icon.width, icon.height), (1, 1));
        assert_eq!(icon.rgba, [13, 42, 77, 120]);
        assert!(decode_notification_icon(rgba_png(513)).await.is_none());
        assert!(
            decode_notification_icon(b"\x89PNG\r\n\x1a\n".to_vec())
                .await
                .is_none()
        );
        assert!(decode_notification_icon(b"GIF89a".to_vec()).await.is_none());
    });
}

#[test]
fn stopping_notifications_closes_the_request_channel() {
    let worker = NotificationWorker::start().unwrap();
    worker.stop();
    assert!(worker.sender.is_closed());
    worker.stop();
}

#[derive(Default)]
pub(crate) struct JobWatch {
    next: Option<Instant>,
    running: bool,
}

impl JobWatch {
    fn poll(
        &mut self,
        now: Instant,
        enabled: bool,
        sample: impl FnOnce() -> Option<bool>,
    ) -> Option<&'static str> {
        if !enabled {
            *self = Self::default();
            return None;
        }
        if self.next.is_some_and(|next| now < next) {
            return None;
        }
        self.next = Some(now + std::time::Duration::from_millis(500));
        let running = sample()?;
        let became_idle = self.running && !running;
        self.running = running;
        // A job can stop or move to the background without exiting.
        became_idle.then_some(JOB_ENDED)
    }
}

pub(super) fn tick(
    host: &mut WindowHost,
    now: Instant,
) -> Option<Instant> {
    let enabled = window_allows_notifications(
        &host.input,
        host.window.as_ref().map(|window| window.has_focus()),
        config41::config().shell_integration.notify_on_finish,
    );
    let mut deadline = None;
    for (id, endpoint) in &mut host.input.endpoints {
        let Some(watch) = &mut endpoint.job_watch else {
            continue;
        };
        let live = enabled
            && !host.input.closing_tabs.contains(id)
            && !endpoint
                .route
                .exited
                .load(std::sync::atomic::Ordering::Acquire);
        if let Some(message) = watch.poll(now, live, || {
            endpoint
                .foreground
                .job_active(&mut host.input.job_monitor, now)
        }) {
            send(message.into());
        }
        deadline = deadline.into_iter().chain(watch.next).min();
    }
    deadline
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    use super::super::test_support::read_pty_until;
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run with python3 scripts/test_notifications.py"]
    fn named_notifications_are_scoped_to_the_tab() {
        use super::super::test_support::capture_pty_input;
        use super::super::test_support::echo_editor_pty;
        assert!(std::env::var_os("TERM41_MOCK_NOTIFICATIONS").is_some());
        let tab = TabId(1);
        let (mut host, events, _pty, mut reader) = echo_editor_pty(tab);
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        endpoint
            .terminal
            .lock()
            .protocol
            .feature_permissions
            .notifications = true;
        runtime41::io_runtime().unwrap().block_on(async {
            let mut bus = notify41::Service::default();
            let mut ids = std::collections::VecDeque::new();
            let key = |tab| (TabId(tab), "build".to_owned());
            for (tab, rejected) in [(1, false), (2, false), (1, false), (1, true)] {
                let request = Request::Show(
                    Some(key(tab)),
                    Banner {
                        title: "term41: Build".into(),
                        body: "A < B & C".into(),
                        urgency: Urgency::Critical,
                        options: terminal41::NotificationOptions {
                            timeout_ms: rejected.then_some(123),
                            ..Default::default()
                        },
                        recipient: None,
                    },
                );
                let result = show_notification(&mut bus, &mut ids, request).await;
                if rejected {
                    let error = result.unwrap_err();
                    assert!(
                        error.to_string().contains("mock replacement rejected"),
                        "{error}"
                    );
                } else {
                    result.unwrap();
                }
            }
            assert_eq!(ids.len(), 2);
            let error = show_notification(&mut bus, &mut ids, Request::Close(key(1)))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("mock close rejected"), "{error}");
            assert_eq!(ids.len(), 2);
            for tab in [1, 1, 2] {
                show_notification(&mut bus, &mut ids, Request::Close(key(tab)))
                    .await
                    .unwrap();
            }
            assert!(ids.is_empty());
            let request = Request::Show(
                Some(key(1)),
                Banner {
                    title: "term41: Build".into(),
                    body: "A < B & C".into(),
                    urgency: Urgency::Critical,
                    options: terminal41::NotificationOptions {
                        report: true,
                        close_report: true,
                        icon_name: Some("dialog-information".into()),
                        buttons: vec!["Details".into()],
                        mode: Some(terminal41::C1Mode::SevenBit),
                        ..Default::default()
                    },
                    recipient: Some(Box::new(Recipient {
                        proxy: host.render.event_proxy.clone(),
                        group: endpoint.foreground.process_group().unwrap(),
                    })),
                },
            );
            show_notification(&mut bus, &mut ids, request)
                .await
                .unwrap();
            for _ in 0..2 {
                let signal = tokio::time::timeout(Duration::from_secs(5), bus.next_event())
                    .await
                    .unwrap()
                    .unwrap();
                handle_signal(&mut ids, signal);
            }
            assert!(ids.is_empty());

            let request = |timeout_ms| {
                Request::Show(
                    Some(key(1)),
                    Banner {
                        title: "term41: Build".into(),
                        body: "A < B & C".into(),
                        urgency: Urgency::Critical,
                        options: terminal41::NotificationOptions {
                            timeout_ms,
                            ..Default::default()
                        },
                        recipient: None,
                    },
                )
            };
            show_notification(&mut bus, &mut ids, request(None))
                .await
                .unwrap();
            let old_id = ids[0].id.clone();
            let error = tokio::time::timeout(
                Duration::from_secs(5),
                show_notification(&mut bus, &mut ids, request(Some(124))),
            )
            .await
            .expect("notification delivery must have its own deadline")
            .unwrap_err();
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::TimedOut
            );
            assert!(!bus.is_current(&old_id));
            // Pass the old ID back in to exercise the replacement path after
            // reconnecting.
            show_notification(&mut bus, &mut ids, request(None))
                .await
                .unwrap();
            assert!(bus.is_current(&ids[0].id));
        });
        for _ in 0..2 {
            let crate::app_events::AppEvent::Tab(id, message) =
                events.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected tab reply")
            };
            assert_eq!(id, tab);
            host.handle_tab_message(id, message);
        }
        let endpoint = host.input.endpoints.get_mut(&tab).unwrap();
        assert_eq!(
            capture_pty_input(&mut endpoint.writer, &mut reader, Duration::from_secs(5)),
            b"\x1b]99;i=build;1\x1b\\\x1b]99;i=build:p=close;\x1b\\|"
        );
    }

    #[test]
    fn hidden_tabs_are_unfocused_even_before_the_focus_event() {
        use terminal41::Occasion;
        let tab = TabId(1);
        let (mut host, _events, _pty, _reader) = super::super::test_support::echo_editor_pty(tab);
        let input = &mut host.input;
        input.active_tab = Some(tab);
        input.window_hidden = false;
        input.window_focused = true;
        assert!(matches_occasion(input, tab, Occasion::Always));
        assert!(!matches_occasion(input, tab, Occasion::Unfocused));
        assert!(matches_occasion(input, TabId(2), Occasion::Invisible));
        input.window_hidden = true;
        assert!(matches_occasion(input, tab, Occasion::Invisible));
        assert!(matches_occasion(input, tab, Occasion::Unfocused));
        input.window_hidden = false;
        input.window_focused = false;
        assert!(matches_occasion(input, tab, Occasion::Unfocused));
        assert!(!matches_occasion(input, tab, Occasion::Invisible));
    }

    #[test]
    fn inactive_tabs_only_notify_in_an_unfocused_window() {
        let tab = TabId(1);
        let (mut host, _events, _pty, _reader) = super::super::test_support::echo_editor_pty(tab);
        let input = &mut host.input;
        input.active_tab = Some(TabId(2));
        let message = |input: &InputRuntime, focus, enabled| {
            completion_message(input, tab, focus, enabled, Some(23))
        };
        input.window_focused = true;
        assert_eq!(message(input, Some(true), true), None);
        assert_eq!(message(input, Some(false), true), None);
        input.window_focused = false;
        assert_eq!(message(input, Some(true), true), None);
        assert_eq!(message(input, None, true), None);
        assert_eq!(message(input, Some(false), false), None);
        assert_eq!(
            message(input, Some(false), true).as_deref(),
            Some("Command exited with status 23")
        );
        input.closing_tabs.insert(tab);
        assert_eq!(message(input, Some(false), true), None);
        input.closing_tabs.remove(&tab);
        input.endpoints.remove(&tab);
        assert_eq!(message(input, Some(false), true), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_job_returns_control_and_reports_its_exit_at_the_next_prompt() {
        use super::super::test_support::hooked_bash_pty;

        let root = tempfile::tempdir().unwrap();
        let mut bash = hooked_bash_pty(TabId(1), root.path(), "PS1='test> '");
        let ready = format!(
            "test> \x1b]133;B;term41={}\x07",
            bash.hooks.prompt_token().unwrap()
        );
        let timeout = Duration::from_secs(5);
        let mut processor = terminal41::TerminalProcessor::new();
        let mut monitor = pty_pipe41::JobMonitor::default();
        let output = read_pty_until(&mut bash.reader, ready.as_bytes(), timeout);
        let effects = processor.process_bytes(&mut bash.endpoint.terminal.lock(), &output);
        assert_eq!(effects.command_finished, None);
        assert_eq!(
            bash.endpoint
                .foreground
                .job_active(&mut monitor, Instant::now()),
            Some(false)
        );

        // Hold the foreground until we have sampled it, even on a slow test
        // runner.
        bash.endpoint
            .writer
            .write(b"sh -c 'printf job%s ready; read answer; exit 23'\r")
            .unwrap();
        let output = read_pty_until(&mut bash.reader, b"jobready", timeout);
        assert!(output.ends_with(b"jobready"));
        let effects = processor.process_bytes(&mut bash.endpoint.terminal.lock(), &output);
        assert_eq!(effects.command_finished, None);
        assert_eq!(
            bash.endpoint
                .foreground
                .job_active(&mut monitor, Instant::now()),
            Some(true)
        );

        bash.endpoint.writer.write(b"done\r").unwrap();
        let output = read_pty_until(&mut bash.reader, ready.as_bytes(), timeout);
        assert!(output.ends_with(ready.as_bytes()));
        let effects = processor.process_bytes(&mut bash.endpoint.terminal.lock(), &output);
        assert_eq!(effects.command_finished, Some(23));
        assert_eq!(
            bash.endpoint
                .foreground
                .job_active(&mut monitor, Instant::now()),
            Some(false)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn suspended_job_only_reports_that_the_shell_regained_the_foreground() {
        use terminal41::test_support::TestTerm;

        use super::super::test_support::BASH_PTY_PROMPT;
        use super::super::test_support::ready_bash_pty;

        let root = tempfile::tempdir().unwrap();
        let (mut endpoint, _pty, mut reader) =
            ready_bash_pty(TabId(1), TestTerm::new_80x24().inner, root.path(), "C");
        let timeout = Duration::from_secs(5);
        endpoint
            .writer
            .write(
                b"sh -c 'printf job%s ready; read answer; kill -STOP $$; printf job%s resumed'\r",
            )
            .unwrap();
        assert!(read_pty_until(&mut reader, b"jobready", timeout).ends_with(b"jobready"));

        let mut watch = JobWatch::default();
        let mut monitor = pty_pipe41::JobMonitor::default();
        let now = Instant::now();
        assert_eq!(
            watch.poll(now, true, || endpoint
                .foreground
                .job_active(&mut monitor, now)),
            None
        );

        endpoint.writer.write(b"stop\r").unwrap();
        let stopped = read_pty_until(&mut reader, BASH_PTY_PROMPT.as_bytes(), timeout);
        assert!(stopped.ends_with(BASH_PTY_PROMPT.as_bytes()));
        let later = now + Duration::from_secs(1);
        assert_eq!(
            watch.poll(later, true, || endpoint
                .foreground
                .job_active(&mut monitor, later)),
            Some("Shell regained the foreground")
        );

        endpoint.writer.write(b"fg\r").unwrap();
        let resumed = read_pty_until(&mut reader, BASH_PTY_PROMPT.as_bytes(), timeout);
        assert!(
            resumed
                .windows(b"jobresumed".len())
                .any(|w| w == b"jobresumed")
        );
    }
}

#[test]
fn notify_once_when_the_shell_becomes_idle_while_away() {
    use std::time::Duration;
    let mut watch = JobWatch::default();
    let mut now = Instant::now();
    let mut poll = |away, running| {
        now += Duration::from_secs(1);
        watch.poll(now, away, || running)
    };
    assert_eq!(poll(true, Some(false)), None);
    assert_eq!(poll(true, Some(true)), None);
    assert_eq!(poll(true, None), None);
    assert_eq!(poll(true, Some(false)), Some(JOB_ENDED));
    assert_eq!(poll(true, Some(false)), None);
    assert_eq!(poll(true, Some(true)), None);
    assert_eq!(poll(false, Some(false)), None);
    assert_eq!(poll(true, Some(false)), None);
}
