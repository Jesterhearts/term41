use winit::event::MouseButton;
use winit::keyboard::Key;
use winit::keyboard::NamedKey;

use super::ModalInput;
use super::WindowHost;
use super::command_palette::PaletteClick;
use super::command_palette::PaletteOverlay;
use super::command_palette::palette_click;
use super::command_palette::wrap_index;
use super::state::PaletteModal;
use crate::app_events::WindowLifecycleEvent;
use crate::workspace::WorkspacePickerMode;
use crate::workspace::WorkspaceRestoreTarget;
use crate::workspace::WorkspaceSlotSummary;

pub(crate) struct WorkspacePicker {
    mode: WorkspacePickerMode,
    slots: Vec<WorkspaceSlotSummary>,
    selected: usize,
}

impl WorkspacePicker {
    pub(crate) fn render_view(&self) -> renderer41::CommandPaletteView {
        let title = match self.mode {
            WorkspacePickerMode::Restore => "Restore Workspace Layout",
            WorkspacePickerMode::Delete => "Delete Workspace Layout",
        };
        renderer41::CommandPaletteView {
            query: title.into(),
            labels: if self.slots.is_empty() {
                vec!["No saved workspace layouts".into()]
            } else {
                self.slots
                    .iter()
                    .map(WorkspaceSlotSummary::picker_label)
                    .collect()
            },
            selected: self.selected,
            show_cursor: false,
        }
    }
}

pub(crate) fn open_workspace_picker(
    host: &mut WindowHost,
    mode: WorkspacePickerMode,
    slots: Vec<WorkspaceSlotSummary>,
) {
    host.modals.palette = Some(PaletteModal::WorkspacePicker(WorkspacePicker {
        mode,
        slots,
        selected: 0,
    }));
    host.sync_palette_view();
}

pub(crate) fn handle_workspace_picker_key(
    host: &mut WindowHost,
    key: &Key,
) -> bool {
    let Some(picker) = host.modals.workspace_picker() else {
        return false;
    };
    match key {
        Key::Named(NamedKey::Escape) => finish_workspace_picker(host, None),
        Key::Named(NamedKey::Enter) => {
            let selected = picker.selected;
            if host.dialog_accept_ready(ModalInput::WorkspacePicker) {
                finish_workspace_picker(host, Some(selected));
            }
        }
        Key::Named(NamedKey::ArrowUp | NamedKey::ArrowDown | NamedKey::Tab)
            if let Some(picker) = host.modals.workspace_picker_mut()
                && picker.slots.len() > 1 =>
        {
            let delta = if *key == Key::Named(NamedKey::ArrowUp) {
                -1
            } else {
                1
            };
            picker.selected = wrap_index(picker.selected, picker.slots.len(), delta);
            host.sync_palette_view();
        }
        _ => {}
    }
    true
}

pub(crate) fn handle_workspace_picker_mouse(
    host: &mut WindowHost,
    pressed: bool,
    button: MouseButton,
) -> bool {
    let Some(picker) = host.modals.workspace_picker() else {
        return false;
    };
    let slot_count = picker.slots.len();
    if button == MouseButton::Left {
        match palette_click(host, PaletteOverlay::WorkspacePicker, pressed) {
            Some(PaletteClick::OutsidePress) => finish_workspace_picker(host, None),
            Some(PaletteClick::Row(row)) if row < slot_count => {
                finish_workspace_picker(host, Some(row));
            }
            _ => {}
        }
    }
    true
}

fn finish_workspace_picker(
    host: &mut WindowHost,
    selected: Option<usize>,
) {
    let geometry = host.consent_geometry();
    let Some(picker) = host.modals.take_workspace_picker() else {
        return;
    };
    let truncated = selected.is_some_and(|index| {
        let view = picker.render_view();
        renderer41::overlay::command_palette_row_truncated(
            &view,
            geometry.cell,
            geometry.surface,
            geometry.tab_bar_h,
            index,
        )
    });
    let chosen = selected
        .and_then(|index| picker.slots.get(index))
        .map(|entry| (picker.mode, entry.slot.clone(), entry.revision));
    host.dismiss_palette();
    if let Some((mode, slot, revision)) = chosen {
        match mode {
            WorkspacePickerMode::Restore => {
                if truncated {
                    super::modals::open_restore_workspace_confirmation(host, slot);
                } else {
                    host.render.event_proxy.send_lifecycle_event(
                        WindowLifecycleEvent::RestoreWorkspaceLayout(WorkspaceRestoreTarget::Slot(
                            slot,
                        )),
                    );
                }
            }
            WorkspacePickerMode::Delete => {
                super::modals::open_delete_workspace_confirmation(host, slot, revision);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn workspace_picker_selects_restore_or_delete_slot() {
    use crate::workspace::WorkspaceSlot;

    let (mut host, events) = super::test_support::headless_host();
    host.set_test_cell_metrics(8, 16, 0);
    host.metrics.window_size = (640, 320);
    let long_name = format!(
        "{}-middle-marker-{}",
        "prefix".repeat(8),
        "suffix".repeat(8)
    );
    let slots = vec![
        WorkspaceSlotSummary {
            slot: WorkspaceSlot::Named(long_name.clone()),
            is_latest: true,
            window_count: 1,
            tab_count: 2,
            pane_count: 3,
            revision: crate::workspace::WorkspaceSlotRevision {
                saved_at_unix_ms: 200,
                revision: 2,
            },
        },
        WorkspaceSlotSummary {
            slot: WorkspaceSlot::Named("work".into()),
            is_latest: false,
            window_count: 2,
            tab_count: 4,
            pane_count: 5,
            revision: crate::workspace::WorkspaceSlotRevision {
                saved_at_unix_ms: 100,
                revision: 1,
            },
        },
    ];

    open_workspace_picker(&mut host, WorkspacePickerMode::Restore, slots.clone());
    assert!(handle_workspace_picker_key(
        &mut host,
        &Key::Named(NamedKey::ArrowDown)
    ));
    assert!(handle_workspace_picker_key(
        &mut host,
        &Key::Named(NamedKey::Enter)
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(crate::app_events::AppEvent::WindowLifecycle(
            _,
            WindowLifecycleEvent::RestoreWorkspaceLayout(WorkspaceRestoreTarget::Slot(
                WorkspaceSlot::Named(ref name)
            ))
        )) if name == "work"
    ));

    // Restoring a long slot whose picker label is truncated opens a wrapped
    // confirmation card showing the full slot name first.
    open_workspace_picker(&mut host, WorkspacePickerMode::Restore, slots.clone());
    assert!(handle_workspace_picker_key(
        &mut host,
        &Key::Named(NamedKey::Enter)
    ));
    assert!(events.try_recv().is_err());
    {
        let state = host.render.input_state.lock();
        let confirmation = state.modals.confirmation.as_ref().unwrap();
        assert!(confirmation.message().contains(&long_name));
        let layout = host.layout_metrics();
        confirmation.acknowledge_if_readable(
            layout.consent_geometry(host.metrics.window_size),
            std::time::Instant::now(),
        );
    }
    super::modals::confirm_dialog(&mut host);
    assert!(matches!(
        events.try_recv(),
        Ok(crate::app_events::AppEvent::WindowLifecycle(
            _,
            WindowLifecycleEvent::RestoreWorkspaceLayout(WorkspaceRestoreTarget::Slot(
                WorkspaceSlot::Named(ref name)
            ))
        )) if name == &long_name
    ));

    // Delete mode requires a confirmation card showing the full slot name
    // before sending DeleteWorkspaceLayout.
    open_workspace_picker(&mut host, WorkspacePickerMode::Delete, slots);
    assert!(handle_workspace_picker_key(
        &mut host,
        &Key::Named(NamedKey::Enter)
    ));
    assert!(events.try_recv().is_err());
    {
        let state = host.render.input_state.lock();
        let confirmation = state.modals.confirmation.as_ref().unwrap();
        assert!(confirmation.message().contains(&long_name));
        let layout = host.layout_metrics();
        confirmation.acknowledge_if_readable(
            layout.consent_geometry(host.metrics.window_size),
            std::time::Instant::now(),
        );
    }
    super::modals::confirm_dialog(&mut host);
    assert!(matches!(
        events.try_recv(),
        Ok(crate::app_events::AppEvent::WindowLifecycle(
            _,
            WindowLifecycleEvent::DeleteWorkspaceLayout(
                WorkspaceSlot::Named(ref name),
                Some(crate::workspace::WorkspaceSlotRevision {
                    saved_at_unix_ms: 200,
                    revision: 2,
                })
            )
        )) if name == &long_name
    ));
}
