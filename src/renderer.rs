pub(crate) mod command_editor_config;
pub(crate) mod frame_prep;
pub(crate) mod grid;
#[cfg(feature = "hardware-accelerated")]
pub(crate) mod hardware;
pub(crate) mod pasted_background;
pub(crate) mod script_status;
pub(crate) mod startup_background;
#[cfg(test)]
mod sticky_prompt;
pub(crate) mod tab_presentation;
pub(crate) mod tab_ui;

use config41::Config;
use config41::PowerPreference;
use config41::VSync;

pub(crate) use self::tab_ui::move_tab;
use crate::window_host::TabId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabReorderDestination {
    Before(TabId),
    After(TabId),
    End,
}

pub(crate) fn reorder_tab<T>(
    tabs: &mut Vec<T>,
    id: impl Fn(&T) -> TabId,
    source: TabId,
    destination: TabReorderDestination,
) -> bool {
    let Some(from_idx) = tabs.iter().position(|tab| id(tab) == source) else {
        return false;
    };
    let insertion = match destination {
        TabReorderDestination::Before(anchor) | TabReorderDestination::After(anchor) => {
            let Some(anchor_idx) = tabs.iter().position(|tab| id(tab) == anchor) else {
                return false;
            };
            anchor_idx + usize::from(matches!(destination, TabReorderDestination::After(_)))
        }
        TabReorderDestination::End => tabs.len(),
    };
    // Removing the source shifts any later insertion point one slot left.
    move_tab(
        tabs,
        from_idx,
        insertion - usize::from(insertion > from_idx),
    )
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RenderRestartSettings {
    pub(crate) opacity: f32,
    pub(crate) power_preference: PowerPreference,
    pub(crate) vsync: VSync,
}

impl RenderRestartSettings {
    pub(crate) fn from_config(config: &Config) -> Self {
        Self {
            opacity: config.opacity,
            power_preference: config.power_preference,
            vsync: config.vsync,
        }
    }

    pub(crate) fn apply_to(
        &self,
        config: &mut Config,
    ) {
        config.opacity = self.opacity;
        config.power_preference = self.power_preference;
        config.vsync = self.vsync;
    }
}

#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    use crate::session::Tab;
    use crate::window_host::InputEndpoint;
    use crate::window_host::ViewId;

    pub(crate) fn tab_from_pty(
        id: ViewId,
        endpoint: &InputEndpoint,
        pty: pty_pipe41::Pty,
        terminal_thread: Arc<terminal41::TerminalThread>,
    ) -> Tab {
        Tab {
            id,
            terminal: endpoint.terminal.clone(),
            snapshot_output: endpoint.snapshot_output.clone(),
            route: endpoint.route.clone(),
            presentation_owner: crate::session::PresenterId::next(),
            pty,
            window_sync_epoch: None,
            synced_grid: None,
            terminal_thread,
        }
    }

    /// Spawn the child without a terminal worker so the test can read PTY
    /// output.
    pub(crate) fn test_tab_pty(
        id: ViewId,
        script: &str,
    ) -> (Tab, InputEndpoint, pty_pipe41::PtyReader) {
        let terminal = terminal41::test_support::TestTerm::new_80x24().inner;
        let (endpoint, pty, reader) = crate::window_host::test_pty(id, terminal, script);
        let tab = tab_from_pty(id, &endpoint, pty, Default::default());
        (tab, endpoint, reader)
    }

    pub(crate) fn fail_terminal_worker(
        worker: &Arc<terminal41::TerminalThread>,
        endpoint: &mut InputEndpoint,
        reader: pty_pipe41::PtyReader,
    ) {
        endpoint.terminal_worker = Arc::downgrade(worker);
        let (publisher, _) = terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
        let (finished, failure) = mpsc::channel();
        let publication_attempted = AtomicBool::new(false);
        worker
            .spawn(terminal41::TerminalTaskSpec {
                name: "failed-render-test-worker".into(),
                terminal: endpoint.terminal.clone(),
                pty_reader: reader,
                snapshot_publisher: publisher,
                snapshot_ready: Box::new(move || {
                    // The worker calls this again to report its failure.
                    assert!(
                        publication_attempted.swap(true, Ordering::Relaxed),
                        "first snapshot callback failed"
                    );
                }),
                tee_read: Box::new(|_| {}),
                deliver_effects: Box::new(|_| {}),
                output_drained: Box::new(move |end| finished.send(end).unwrap()),
            })
            .unwrap();
        assert_eq!(
            failure
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            terminal41::TerminalOutputEnd::WorkerFailed
        );
    }
}
