use std::time::Duration;
use std::time::Instant;

use notify41::Urgency;
use unicode_segmentation::UnicodeSegmentation;

use super::InputRuntime;
use super::ViewId;
use super::WindowHost;
use crate::notifications::Banner;
use crate::notifications::Recipient;
use crate::notifications::Request;
use crate::notifications::enqueue;
use crate::notifications::send;

#[cfg(windows)]
const JOB_ENDED: &str = "Shell child processes finished";
#[cfg(not(windows))]
const JOB_ENDED: &str = "Shell regained the foreground";

fn window_allows_notifications(
    input: &InputRuntime,
    focus: Option<bool>,
    enabled: bool,
) -> bool {
    enabled && !input.window_focused && focus == Some(false)
}

const MAX_NOTIFICATION_COMMAND_GRAPHEMES: usize = 120;

fn format_notification_command(command: &str) -> Option<String> {
    let sanitized = terminal41::single_line_display_text(command, Some(' '));
    let flattened = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    if flattened.is_empty() {
        return None;
    }
    if flattened
        .grapheme_indices(true)
        .nth(MAX_NOTIFICATION_COMMAND_GRAPHEMES)
        .is_none()
    {
        return Some(flattened);
    }
    let (cut, _) = flattened
        .grapheme_indices(true)
        .nth(MAX_NOTIFICATION_COMMAND_GRAPHEMES - 3)
        .expect("flattened command exceeds the notification grapheme limit");
    let prefix = flattened[..cut].trim_end();
    Some(format!("{prefix}..."))
}

#[derive(Clone, Copy)]
struct CompletionNotificationPolicy {
    enabled: bool,
    display_command_text: bool,
}

pub(super) fn command_finished(
    host: &WindowHost,
    id: ViewId,
    exit: Option<i64>,
    command: Option<&str>,
) {
    if host.input.window_focused {
        return;
    }
    let config = config41::config();
    let policy = CompletionNotificationPolicy {
        enabled: config.shell_integration.notify_on_finish,
        display_command_text: config.notification_security.display_command_text,
    };
    if let Some(message) = completion_message(
        &host.input,
        id,
        host.window.as_ref().map(|window| window.has_focus()),
        policy,
        exit,
        command,
    ) {
        send(message);
    }
}

fn completion_message(
    input: &InputRuntime,
    id: ViewId,
    focus: Option<bool>,
    policy: CompletionNotificationPolicy,
    exit: Option<i64>,
    command: Option<&str>,
) -> Option<String> {
    if !window_allows_notifications(input, focus, policy.enabled)
        || !input.endpoints.contains_key(&id)
        || input.closing_tabs.contains(&id)
    {
        return None;
    }
    let command = policy
        .display_command_text
        .then_some(command)
        .flatten()
        .and_then(format_notification_command);
    Some(match (exit, command) {
        (Some(0), Some(command)) => format!("Command finished successfully: {command}"),
        (Some(0), None) => "Command finished successfully".into(),
        (Some(code), Some(command)) => format!("Command exited with status {code}: {command}"),
        (Some(code), None) => format!("Command exited with status {code}"),
        (None, Some(command)) => format!("Command finished: {command}"),
        (None, None) => "Command finished".into(),
    })
}

fn matches_occasion(
    input: &InputRuntime,
    tab: ViewId,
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
    tab: ViewId,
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

#[derive(Default)]
pub(crate) struct JobWatch {
    next: Option<Instant>,
    running: bool,
}

impl JobWatch {
    fn sample_due(
        &mut self,
        now: Instant,
    ) -> bool {
        if self.next.is_some_and(|next| now < next) {
            return false;
        }
        self.next = Some(now + Duration::from_millis(500));
        true
    }

    fn observe(
        &mut self,
        running: Option<bool>,
    ) -> Option<&'static str> {
        let running = running?;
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
    if host.input.window_focused
        || !config41::config().shell_integration.notify_on_finish
        || host.window.as_ref().is_none_or(|window| window.has_focus())
    {
        host.input.reset_job_watches = true;
        return None;
    }
    let reset = std::mem::take(&mut host.input.reset_job_watches);
    let mut deadline = None;
    for (id, endpoint) in &mut host.input.endpoints {
        let Some(watch) = &mut endpoint.job_watch else {
            continue;
        };
        let live = !host.input.closing_tabs.contains(id)
            && !endpoint
                .route
                .exited
                .load(std::sync::atomic::Ordering::Acquire);
        if reset || !live {
            *watch = JobWatch::default();
        }
        if live
            && watch.sample_due(now)
            && let Some(message) = watch.observe(
                endpoint
                    .foreground
                    .job_active(&mut host.input.job_monitor, now),
            )
        {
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

    #[test]
    fn hidden_tabs_are_unfocused_even_before_the_focus_event() {
        use terminal41::Occasion;
        let tab = ViewId(1);
        let (mut host, _events, _reader) = super::super::test_support::echo_editor_pty(tab);
        let input = &mut host.input;
        input.active_tab = Some(tab);
        input.window_hidden = false;
        input.window_focused = true;
        assert!(matches_occasion(input, tab, Occasion::Always));
        assert!(!matches_occasion(input, tab, Occasion::Unfocused));
        assert!(matches_occasion(input, ViewId(2), Occasion::Invisible));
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
        let tab = ViewId(1);
        let (mut host, _events, _reader) = super::super::test_support::echo_editor_pty(tab);
        let input = &mut host.input;
        input.active_tab = Some(ViewId(2));
        let message = |input: &InputRuntime, focus, enabled| {
            completion_message(
                input,
                tab,
                focus,
                CompletionNotificationPolicy {
                    enabled,
                    display_command_text: false,
                },
                Some(23),
                Some("cargo test"),
            )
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

    #[test]
    fn completion_message_includes_formatted_verified_command() {
        let tab = ViewId(1);
        let (mut host, _events, _reader) = super::super::test_support::echo_editor_pty(tab);
        let input = &mut host.input;
        input.window_focused = false;
        let msg = |display_command_text, exit, command| {
            completion_message(
                input,
                tab,
                Some(false),
                CompletionNotificationPolicy {
                    enabled: true,
                    display_command_text,
                },
                exit,
                command,
            )
        };

        assert_eq!(
            msg(false, Some(0), Some("cargo test")).as_deref(),
            Some("Command finished successfully")
        );
        assert_eq!(
            msg(false, Some(23), Some("cargo test")).as_deref(),
            Some("Command exited with status 23")
        );
        assert_eq!(
            msg(false, None, Some("cargo test")).as_deref(),
            Some("Command finished")
        );
        assert_eq!(
            msg(true, Some(0), Some("cargo test")).as_deref(),
            Some("Command finished successfully: cargo test")
        );
        assert_eq!(
            msg(true, Some(0), None).as_deref(),
            Some("Command finished successfully")
        );
        assert_eq!(
            msg(true, Some(23), Some("  ls\r\n\t -la  ")).as_deref(),
            Some("Command exited with status 23: ls -la")
        );
        assert_eq!(
            msg(true, Some(23), None).as_deref(),
            Some("Command exited with status 23")
        );
        assert_eq!(
            msg(true, None, Some("echo\u{2028}a\u{2029}b\u{202e}c")).as_deref(),
            Some("Command finished: echo a b c")
        );
        assert_eq!(msg(true, None, None).as_deref(), Some("Command finished"));
        assert_eq!(
            msg(true, Some(0), Some("   \u{202e}\n\t  ")).as_deref(),
            Some("Command finished successfully")
        );

        let exact = "a".repeat(MAX_NOTIFICATION_COMMAND_GRAPHEMES);
        assert_eq!(
            msg(true, Some(0), Some(&exact)).as_deref(),
            Some(format!("Command finished successfully: {exact}").as_str())
        );

        let emoji = "👩🏽\u{200d}💻";
        let long_emoji = emoji.repeat(MAX_NOTIFICATION_COMMAND_GRAPHEMES + 1);
        let expected_emoji = format!(
            "Command finished successfully: {}...",
            emoji.repeat(MAX_NOTIFICATION_COMMAND_GRAPHEMES - 3)
        );
        assert_eq!(
            msg(true, Some(0), Some(&long_emoji)).as_deref(),
            Some(expected_emoji.as_str())
        );

        let space_at_cut = format!(
            "{} trailing",
            "x".repeat(MAX_NOTIFICATION_COMMAND_GRAPHEMES - 4)
        );
        let expected_trimmed = format!(
            "Command finished successfully: {}...",
            "x".repeat(MAX_NOTIFICATION_COMMAND_GRAPHEMES - 4)
        );
        assert_eq!(
            msg(true, Some(0), Some(&space_at_cut)).as_deref(),
            Some(expected_trimmed.as_str())
        );
    }

    #[test]
    fn detaching_a_tab_applies_the_source_windows_deferred_job_watch_reset() {
        use winit::event::WindowEvent;

        let tab = ViewId(1);
        let (mut host, _events, _reader) = super::super::test_support::echo_editor_pty(tab);
        let now = Instant::now();
        let mut watch = JobWatch::default();
        assert!(watch.sample_due(now));
        assert_eq!(watch.observe(Some(true)), None);
        host.input.endpoints.get_mut(&tab).unwrap().job_watch = Some(watch);

        host.handle_window_event(WindowEvent::Focused(true), false);
        host.handle_window_event(WindowEvent::Focused(false), false);
        assert!(host.input.reset_job_watches);

        let mut endpoint = host.take_input_endpoint(tab, None).unwrap();
        assert!(host.input.reset_job_watches);
        let mut watch = endpoint.job_watch.take().unwrap();
        assert!(watch.sample_due(now));
        assert_eq!(watch.observe(Some(false)), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_job_returns_control_and_reports_its_exit_at_the_next_prompt() {
        use super::super::test_support::hooked_bash_pty;

        let root = tempfile::tempdir().unwrap();
        let mut bash = hooked_bash_pty(ViewId(1), root.path(), "PS1='test> '");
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
        assert_eq!(
            effects.command_finished,
            Some(terminal41::CommandFinished {
                exit_status: 23,
                command: Some("sh -c 'printf job%s ready; read answer; exit 23'".into()),
            })
        );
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
        let (mut endpoint, mut reader) =
            ready_bash_pty(ViewId(1), TestTerm::new_80x24().inner, root.path(), "C");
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
        assert!(watch.sample_due(now));
        assert_eq!(
            watch.observe(endpoint.foreground.job_active(&mut monitor, now)),
            None
        );

        endpoint.writer.write(b"stop\r").unwrap();
        let stopped = read_pty_until(&mut reader, BASH_PTY_PROMPT.as_bytes(), timeout);
        assert!(stopped.ends_with(BASH_PTY_PROMPT.as_bytes()));
        let later = now + Duration::from_secs(1);
        assert!(watch.sample_due(later));
        assert_eq!(
            watch.observe(endpoint.foreground.job_active(&mut monitor, later)),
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
    let mut watch = JobWatch::default();
    let mut now = Instant::now();
    let mut poll = |away: bool, running| {
        now += Duration::from_secs(1);
        if !away {
            watch = JobWatch::default();
            return None;
        }
        assert!(watch.sample_due(now));
        watch.observe(running)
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
