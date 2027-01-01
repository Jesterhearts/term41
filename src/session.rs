//! Terminal session construction.
//!
//! A session has one PTY, one [`Terminal`](terminal41::Terminal), and one
//! terminal task. Its [`PaneSession`](crate::window_host::PaneSession) lives
//! on [`WindowHost`](crate::window_host::WindowHost) on the UI thread.
//! Both new windows and new tabs use this setup.

mod effects;
mod launch;
mod route;
mod tab;

pub(crate) use effects::PendingEffects;
pub(crate) use effects::WindowEffects;
pub(crate) use launch::*;
pub(crate) use route::*;
pub(crate) use tab::*;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::mpsc;

    use config41::Config;
    use parking_lot::Mutex;
    use pty_pipe41::LaunchCommand;
    use view41::ViewId;

    use super::effects::PendingPermissions;
    use super::effects::queue_permission_requests;
    use super::launch::CompletionState;
    use super::launch::LaunchCommandCompletion;
    use super::launch::display_launch_command;
    use super::launch::launch_command_line;
    use super::launch::notify_launch_command_exit;
    use super::launch::resolve_command_palette_working_directory;
    use crate::app_events::AppEvent;
    use crate::app_events::WindowEventSender;
    use crate::window_host::TabMessage;

    #[test]
    fn launch_command_precedes_the_first_prompt() {
        let mut term = terminal41::test_support::TestTerm::new_80x24();
        let command = LaunchCommand::Argv(vec!["sh".into(), "-c".into(), "sleep 3".into()]);
        display_launch_command(&mut term.inner, launch_command_line(&command));
        assert_eq!(term.row_text(0).trim_end(), r#"sh -c "sleep 3""#);
        assert_eq!(term.cursor(), (1, 0));
        term.process(b"$ ");
        assert_eq!(term.row_text(1).trim_end(), "$");
    }

    #[test]
    fn launch_arguments_cannot_send_terminal_controls() {
        let command = LaunchCommand::Argv(vec!["echo".into(), "".into(), "\x1b[2J\r\n".into()]);
        let line = launch_command_line(&command);
        assert!(line.starts_with("echo \"\" \""));
        assert!(line.contains("[2J"));
        assert!(!line.chars().any(char::is_control));
    }

    #[test]
    fn explicit_command_completion_reports_an_unknown_exit_status() {
        for endpoint_ready in [false, true] {
            let (send, events) = mpsc::channel();
            let id = ViewId(1);
            let completion = LaunchCommandCompletion {
                id,
                events: WindowEventSender::Headless(send),
                command: Some(Arc::from("sleep 1")),
                state: Arc::new(Mutex::new(CompletionState::WaitingForEndpoint)),
            };
            if endpoint_ready {
                completion.endpoint_ready();
            }
            notify_launch_command_exit(Some(&completion), None);
            if !endpoint_ready {
                assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
                completion.endpoint_ready();
            }
            assert!(matches!(
                events.try_recv(),
                Ok(AppEvent::Tab(
                    tab,
                    TabMessage::LaunchCommandFinished {
                        exit: None,
                        command: Some(command),
                    }
                )) if tab == id && command == "sleep 1"
            ));
            assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
    }

    #[test]
    fn identical_clipboard_reads_stay_separate_in_the_bounded_session_queue() {
        use config41::PermissionPolicy;
        use terminal41::test_support::TestTerm;

        let mut pending = PendingPermissions::default();
        for (index, group) in [3, 3, 9, 9, 3].into_iter().enumerate() {
            let mut term = TestTerm::new_80x24();
            let mut config = config41::Config::default();
            config.feature_permissions.clipboard.read = PermissionPolicy::Ask;
            term.apply_settings((&config).into());
            term.process(b"\x1b]52;c;?\x07");
            assert_eq!(
                pending.extend(term.effects, Some(group)),
                index >= terminal41::MAX_PERMISSION_REQUESTS
            );
        }
        assert_eq!(
            pending
                .clipboard
                .iter()
                .map(|(_, group)| *group)
                .collect::<Vec<_>>(),
            [Some(3), Some(3), Some(9), Some(9)]
        );
    }

    #[test]
    fn kitty_file_overflow_from_the_parser_and_session_waits_for_permission_dispatch() {
        use terminal41::TerminalProcessor;
        use terminal41::test_support::TestTerm;

        let mut terminal = TestTerm::new_80x24().inner;
        let mut config = Config::default();
        config.feature_permissions.clipboard.read = config41::PermissionPolicy::Ask;
        terminal.apply_settings((&config).into());
        terminal.defer_kitty_file_denials();
        let terminal = Mutex::new(terminal);
        let pending = Mutex::new(PendingPermissions::default());
        let mut processor = TerminalProcessor::new();

        // These encode absolute paths on their respective platforms. The
        // requests stay unapproved, so no file is opened.
        let encoded = if cfg!(windows) {
            "QzpcdG1wXGltYWdlLnJnYmE=" // C:\tmp\image.rgba
        } else {
            "L3RtcC9pbWFnZS5yZ2Jh" // /tmp/image.rgba
        };
        let file_query = |id| format!("\x1b_Ga=q,t=f,f=32,s=1,v=1,i={id};{encoded}\x1b\\");

        let mut first_batch = b"\x1b[5n\x1b]52;c;?\x07\x1b[6n".to_vec();
        for id in 1..=3 {
            first_batch.extend_from_slice(file_query(id).as_bytes());
        }
        let mut first = processor.process_bytes(&mut terminal.lock(), &first_batch);
        assert!(queue_permission_requests(&pending, &mut first, Some(3)));
        assert_eq!(first.host_bytes, b"\x1b[0n");

        let next_batch: String = (4..=9).map(file_query).collect();
        let mut second = processor.process_bytes(&mut terminal.lock(), next_batch.as_bytes());
        assert!(!queue_permission_requests(&pending, &mut second, None));
        assert!(second.is_empty());
        let mut pending = pending.into_inner();
        assert_eq!(
            pending.files.kitty_file_requests.len(),
            terminal41::MAX_PERMISSION_REQUESTS
        );
        let denials = pending
            .files
            .kitty_file_denials
            .take()
            .unwrap()
            .into_replies();
        assert_eq!(
            denials.concat(),
            (5..=9)
                .map(|id| format!("\x1b_Gi={id};EPERM\x1b\\"))
                .collect::<String>()
                .into_bytes()
        );

        // Drop the unapproved read as the permission UI would on denial.
        pending.clipboard.clear();
        let released = processor.process_bytes(&mut terminal.lock(), b"\x1b[5n");
        assert_eq!(released.host_bytes, b"\x1b[1;1R\x1b[0n");
    }

    #[test]
    fn palette_tilde_paths_keep_the_home_directory() {
        let home = std::path::Path::new(if cfg!(windows) {
            r"C:\Users\term41"
        } else {
            "/home/term41"
        });
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~//tmp"),
            Some(home.join("tmp"))
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~///"),
            Some(home.to_owned())
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~/tmp  "),
            Some(home.join("tmp  "))
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~ "),
            Some(PathBuf::from("~ "))
        );
        #[cfg(windows)]
        {
            assert_eq!(
                resolve_command_palette_working_directory(Some(home), r"~\/tmp"),
                Some(home.join("tmp"))
            );
            assert_eq!(
                resolve_command_palette_working_directory(Some(home), "~/D:/tmp"),
                None
            );
        }
    }
}
