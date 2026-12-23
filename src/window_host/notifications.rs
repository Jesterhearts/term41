use std::sync::LazyLock;
use std::time::Instant;

use tokio::sync::mpsc;

use super::InputRuntime;
use super::TabId;
use super::WindowHost;

#[cfg(target_os = "linux")]
type Key = (TabId, String);

#[cfg(target_os = "linux")]
struct Recipient {
    // A desktop banner can outlive its tab. Never retain the PTY here.
    proxy: crate::app::WindowProxy,
    group: u32,
}

#[cfg(target_os = "linux")]
struct Active {
    key: Key,
    owner: String,
    id: u32,
    recipient: Option<Box<Recipient>>,
    options: terminal41::NotificationOptions,
}

#[cfg(target_os = "linux")]
struct Bus {
    connection: zbus::Connection,
    signals: zbus::MessageStream,
}

struct Banner {
    title: String,
    body: String,
    #[cfg(target_os = "linux")]
    urgency: u8,
    #[cfg(target_os = "linux")]
    options: terminal41::NotificationOptions,
    #[cfg(target_os = "linux")]
    recipient: Option<Box<Recipient>>,
}

enum Request {
    Show(#[cfg(target_os = "linux")] Option<Key>, Banner),
    #[cfg(target_os = "linux")]
    Close(Key),
}

// Desktop services can block. Bound the backlog if the service stops
// responding.
static NOTIFICATIONS: LazyLock<mpsc::Sender<Request>> = LazyLock::new(|| {
    let (sender, receiver) = mpsc::channel::<Request>(8);
    match runtime41::io_runtime() {
        Ok(runtime) => {
            runtime.spawn(deliver_notifications(receiver));
        }
        Err(error) => log::warn!("Could not start notification worker: {error}"),
    }
    sender
});

#[cfg(not(target_os = "linux"))]
async fn deliver_notifications(mut receiver: mpsc::Receiver<Request>) {
    while let Some(request) = receiver.recv().await {
        let Request::Show(message) = request;
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(error) = notify_rust::Notification::new()
                .appname("term41")
                .summary(&message.title)
                .body(&message.body)
                .show()
            {
                log::warn!("Could not show command notification: {error}");
            }
        })
        .await;
    }
}

#[cfg(target_os = "linux")]
async fn deliver_notifications(mut receiver: mpsc::Receiver<Request>) {
    // GNOME removes an application's notifications when the original D-Bus
    // sender disconnects. Keep one connection for the life of the worker.
    use futures_util::StreamExt;
    let mut connection: Option<Bus> = None;
    let mut ids = std::collections::VecDeque::new();
    loop {
        let message = if let Some(bus) = &mut connection {
            tokio::select! {
                message = receiver.recv() => message,
                signal = bus.signals.next() => {
                    if let Some(Ok(signal)) = signal {
                        handle_signal(&mut ids, signal);
                    } else {
                        ids.clear();
                        connection = None;
                    }
                    continue;
                }
            }
        } else {
            receiver.recv().await
        };
        let Some(message) = message else { break };
        if let Err(error) = show_notification(&mut connection, &mut ids, message).await {
            log::warn!("Could not show command notification: {error}");
        }
    }
}

#[cfg(target_os = "linux")]
fn handle_signal(
    ids: &mut std::collections::VecDeque<Active>,
    signal: zbus::Message,
) {
    let header = signal.header();
    let Some(owner) = header.sender() else { return };
    let (id, button) = match header.member().map(|s| s.as_str()) {
        Some("ActionInvoked") => {
            let Ok((id, action)) = signal.body().deserialize::<(u32, String)>() else {
                return;
            };
            if action == "default" {
                (id, Some(0))
            } else if let Ok(n) = action.parse::<std::num::NonZeroUsize>() {
                (id, Some(n.get()))
            } else {
                return;
            }
        }
        Some("NotificationClosed") => {
            let Ok((id, _)) = signal.body().deserialize::<(u32, u32)>() else {
                return;
            };
            (id, None)
        }
        _ => return,
    };
    let Some(index) = ids
        .iter()
        .position(|item| item.id == id && item.owner == owner.as_str())
    else {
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
    if button.is_none() {
        ids.remove(index);
    }
}

#[cfg(target_os = "linux")]
async fn show_notification(
    connection: &mut Option<Bus>,
    ids: &mut std::collections::VecDeque<Active>,
    message: Request,
) -> zbus::Result<()> {
    const SERVICE: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";
    let bus = match connection {
        Some(bus) if !bus.connection.is_closed() => &bus.connection,
        _ => {
            ids.clear();
            let conn = zbus::Connection::session().await?;
            let rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(SERVICE)
                .interface(SERVICE)
                .path(PATH)
                .build()?;
            // A burst can contain both an action and a close for every
            // tracked banner before the outstanding method call returns.
            let signals =
                zbus::MessageStream::for_match_rule(rule, &conn, std::num::NonZeroUsize::new(512))
                    .await?;
            &connection
                .insert(Bus {
                    connection: conn,
                    signals,
                })
                .connection
        }
    };
    // A desktop service can restart and reuse numeric IDs. Only refer to
    // an existing banner on the bus owner that originally created it.
    let (key, banner) = match message {
        Request::Close(key) => {
            if let Some(index) = ids.iter().position(|item| item.key == key)
                && let Some(Active { owner, id, .. }) = ids.remove(index)
            {
                bus.call_method(
                    Some(owner.as_str()),
                    PATH,
                    Some(SERVICE),
                    "CloseNotification",
                    &(id,),
                )
                .await?;
            }
            return Ok(());
        }
        Request::Show(key, banner) => (key, banner),
    };
    let previous = key
        .as_ref()
        .filter(|key| !key.1.is_empty())
        .and_then(|key| ids.iter().position(|item| &item.key == key))
        .and_then(|index| ids.remove(index));
    let mut hints = std::collections::HashMap::from([
        ("desktop-entry", zbus::Variant::from(super::DESKTOP_APP_ID)),
        ("urgency", zbus::Variant::from(banner.urgency)),
    ]);
    let mut options = banner.options;
    let icon = std::mem::take(&mut options.icon);
    if options.icon_name.is_none()
        && (icon.starts_with(b"\x89PNG\r\n\x1a\n") || icon.starts_with(b"\xff\xd8\xff"))
        && let Some(image) = image41::decode_image_bounded(&icon, 1024 * 1024)
        && let Some(frame) = image.frames.first()
    {
        let w = image.width as i32;
        let data = (
            w,
            image.height as i32,
            w * 4,
            true,
            8i32,
            4i32,
            frame.pixels.clone(),
        );
        hints.insert("image-data", zbus::Variant::from(data));
    }
    let mut actions = Vec::<String>::new();
    if options.report && banner.recipient.is_some() {
        actions.extend(["default".into(), "Open".into()]);
        for (index, label) in options.buttons.iter().enumerate() {
            actions.extend([(index + 1).to_string(), label.clone()]);
        }
    }
    let notify = async |destination: &str, replace: u32| {
        bus.call_method(
            Some(destination),
            PATH,
            Some(SERVICE),
            "Notify",
            &(
                "term41",
                replace,
                options.icon_name.as_deref().unwrap_or("term41"),
                &banner.title,
                &banner.body,
                &actions,
                &hints,
                options.timeout_ms.unwrap_or(-1),
            ),
        )
        .await
    };
    let reply = match previous {
        Some(Active { owner, id, .. }) => match notify(&owner, id).await {
            Ok(reply) => reply,
            Err(_) => notify(SERVICE, 0).await?,
        },
        None => notify(SERVICE, 0).await?,
    };
    if let Some(key) = key
        && let Some(sender) = reply.header().sender()
    {
        let id: u32 = reply.body().deserialize()?;
        if ids.len() == 128 {
            ids.pop_front();
        }
        ids.push_back(Active {
            key,
            owner: sender.to_string(),
            id,
            recipient: banner.recipient,
            options,
        });
    }
    Ok(())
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
        config41::shell_integration().notify_on_finish,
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
    send(escape_body(message));
}

fn escape_body(message: String) -> String {
    // Desktop services may interpret markup in notification bodies.
    #[cfg(target_os = "linux")]
    let message = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    message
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
        #[cfg(target_os = "linux")]
        DesktopNotification::Close(id) => Request::Close((tab, id)),
        #[cfg(not(target_os = "linux"))]
        DesktopNotification::Close(_) => return,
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
            #[cfg(not(target_os = "linux"))]
            let _ = (id, urgency, options);
            #[cfg(target_os = "linux")]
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
                #[cfg(target_os = "linux")]
                (!id.is_empty() || recipient.is_some()).then_some((tab, id)),
                Banner {
                    title,
                    body: escape_body(body),
                    #[cfg(target_os = "linux")]
                    urgency,
                    #[cfg(target_os = "linux")]
                    options,
                    #[cfg(target_os = "linux")]
                    recipient,
                },
            )
        }
    };
    enqueue(request);
}

fn send(message: String) {
    enqueue(Request::Show(
        #[cfg(target_os = "linux")]
        None,
        Banner {
            title: "term41".into(),
            body: message,
            #[cfg(target_os = "linux")]
            urgency: 1,
            #[cfg(target_os = "linux")]
            options: Default::default(),
            #[cfg(target_os = "linux")]
            recipient: None,
        },
    ));
}

fn enqueue(request: Request) {
    if let Err(error) = NOTIFICATIONS.try_send(request) {
        log::debug!("Dropped command notification: {error}");
    }
}

#[cfg(unix)]
#[derive(Default)]
pub(crate) struct JobWatch {
    next: Option<Instant>,
    running: bool,
}

#[cfg(unix)]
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
        let shell_regained_foreground = self.running && !running;
        self.running = running;
        // A job can stop or move to the background without exiting.
        shell_regained_foreground.then_some("Shell regained the foreground")
    }
}

#[cfg(unix)]
pub(super) fn tick(host: &mut WindowHost) -> Option<Instant> {
    let enabled = window_allows_notifications(
        &host.input,
        host.window.as_ref().map(|window| window.has_focus()),
        config41::shell_integration().notify_on_finish,
    );
    let now = Instant::now();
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
        if let Some(message) = watch.poll(now, live, || endpoint.foreground.foreground_job_active())
        {
            send(message.into());
        }
        deadline = deadline.into_iter().chain(watch.next).min();
    }
    deadline
}

#[cfg(not(unix))]
pub(super) fn tick(_: &mut WindowHost) -> Option<Instant> {
    None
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
        use futures_util::StreamExt;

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
            let mut bus = None;
            let mut ids = std::collections::VecDeque::new();
            let key = |tab| (TabId(tab), "build".to_owned());
            for tab in [1, 2, 1] {
                let request = Request::Show(
                    Some(key(tab)),
                    Banner {
                        title: "term41: Build".into(),
                        body: escape_body("A < B & C".into()),
                        urgency: 2,
                        options: Default::default(),
                        recipient: None,
                    },
                );
                show_notification(&mut bus, &mut ids, request)
                    .await
                    .unwrap();
            }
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
                    body: escape_body("A < B & C".into()),
                    urgency: 2,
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
            let mut bus = bus.unwrap();
            for _ in 0..2 {
                let signal = tokio::time::timeout(Duration::from_secs(5), bus.signals.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                handle_signal(&mut ids, signal);
            }
            assert!(ids.is_empty());
        });
        for _ in 0..2 {
            let crate::app::AppEvent::Tab(id, message) =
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
        let output = read_pty_until(&mut bash.reader, ready.as_bytes(), timeout);
        let effects = processor.process_bytes(&mut bash.endpoint.terminal.lock(), &output);
        assert_eq!(effects.command_finished, None);
        assert_eq!(
            bash.endpoint.foreground.foreground_job_active(),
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
        assert_eq!(bash.endpoint.foreground.foreground_job_active(), Some(true));

        bash.endpoint.writer.write(b"done\r").unwrap();
        let output = read_pty_until(&mut bash.reader, ready.as_bytes(), timeout);
        assert!(output.ends_with(ready.as_bytes()));
        let effects = processor.process_bytes(&mut bash.endpoint.terminal.lock(), &output);
        assert_eq!(effects.command_finished, Some(23));
        assert_eq!(
            bash.endpoint.foreground.foreground_job_active(),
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
        let now = Instant::now();
        assert_eq!(
            watch.poll(now, true, || endpoint.foreground.foreground_job_active()),
            None
        );

        endpoint.writer.write(b"stop\r").unwrap();
        let stopped = read_pty_until(&mut reader, BASH_PTY_PROMPT.as_bytes(), timeout);
        assert!(stopped.ends_with(BASH_PTY_PROMPT.as_bytes()));
        assert_eq!(
            watch.poll(now + Duration::from_secs(1), true, || {
                endpoint.foreground.foreground_job_active()
            }),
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

    #[test]
    fn notify_once_when_the_shell_regains_the_foreground_while_away() {
        let mut watch = JobWatch::default();
        let mut now = Instant::now();
        let mut poll = |away, running| {
            now += Duration::from_secs(1);
            watch.poll(now, away, || running)
        };
        assert_eq!(poll(true, Some(false)), None);
        assert_eq!(poll(true, Some(true)), None);
        assert_eq!(poll(true, None), None);
        assert_eq!(
            poll(true, Some(false)),
            Some("Shell regained the foreground")
        );
        assert_eq!(poll(true, Some(false)), None);
        assert_eq!(poll(true, Some(true)), None);
        assert_eq!(poll(false, Some(false)), None);
        assert_eq!(poll(true, Some(false)), None);
    }
}
