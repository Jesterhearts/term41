use std::sync::LazyLock;
use std::time::Instant;

use tokio::sync::mpsc;

use super::InputRuntime;
use super::TabId;
use super::WindowHost;

// Desktop services can block. Bound the backlog if the service stops
// responding.
static NOTIFICATIONS: LazyLock<mpsc::Sender<String>> = LazyLock::new(|| {
    let (sender, receiver) = mpsc::channel::<String>(8);
    match runtime41::io_runtime() {
        Ok(runtime) => {
            runtime.spawn(deliver_notifications(receiver));
        }
        Err(error) => log::warn!("Could not start notification worker: {error}"),
    }
    sender
});

#[cfg(not(target_os = "linux"))]
async fn deliver_notifications(mut receiver: mpsc::Receiver<String>) {
    while let Some(message) = receiver.recv().await {
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(error) = notify_rust::Notification::new()
                .appname("term41")
                .summary("term41")
                .body(&message)
                .show()
            {
                log::warn!("Could not show command notification: {error}");
            }
        })
        .await;
    }
}

#[cfg(target_os = "linux")]
async fn deliver_notifications(mut receiver: mpsc::Receiver<String>) {
    // GNOME removes an application's notifications when the original D-Bus
    // sender disconnects. Keep one connection for the life of the worker.
    let mut connection = None;
    while let Some(message) = receiver.recv().await {
        if let Err(error) = show_notification(&mut connection, &message).await {
            log::warn!("Could not show command notification: {error}");
        }
    }
}

#[cfg(target_os = "linux")]
async fn show_notification(
    connection: &mut Option<zbus::Connection>,
    message: &str,
) -> zbus::Result<()> {
    let bus = match connection {
        Some(bus) if !bus.is_closed() => bus,
        _ => connection.insert(zbus::Connection::session().await?),
    };
    let hints = std::collections::HashMap::from([(
        "desktop-entry",
        zbus::Variant::from(super::DESKTOP_APP_ID),
    )]);
    let actions: &[&str] = &[];
    // A zero replacement ID requests a fresh banner. Use the desktop's timeout.
    bus.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "term41", 0u32, "term41", "term41", message, actions, hints, -1i32,
        ),
    )
    .await?;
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
    // Desktop services may interpret markup in notification bodies.
    #[cfg(target_os = "linux")]
    let message = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    send(message);
}

fn send(message: String) {
    if let Err(error) = NOTIFICATIONS.try_send(message) {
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
