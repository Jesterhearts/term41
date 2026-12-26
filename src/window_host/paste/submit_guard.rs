use std::time::Duration;
use std::time::Instant;

use input_encoding41::ctrl_byte;
use input_encoding41::latin_shortcut_letter;
use winit::keyboard::Key;
use winit::keyboard::KeyCode;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::keyboard::PhysicalKey;

use super::LocalPasteDestination;
use super::show_paste_cancellation;
use crate::window_host::KeyboardRuntime;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::interaction::show_toast;

pub(crate) struct RejectedPasteSubmit {
    pub(super) tab_id: ViewId,
    pub(super) deadline: Instant,
}

impl RejectedPasteSubmit {
    pub(in crate::window_host) fn blocks(
        &self,
        command_tab: Option<ViewId>,
        now: Instant,
    ) -> bool {
        command_tab == Some(self.tab_id) && now < self.deadline
    }
}

const REJECTED_PASTE_SUBMIT_WINDOW: Duration = Duration::from_millis(250);

pub(super) fn arm_rejected_paste_submit(
    keyboard: &mut KeyboardRuntime,
    tab_id: ViewId,
    destination: LocalPasteDestination,
) {
    if destination != LocalPasteDestination::Search {
        keyboard.rejected_paste_submit = Some(RejectedPasteSubmit {
            tab_id,
            deadline: Instant::now() + REJECTED_PASTE_SUBMIT_WINDOW,
        });
    }
}

pub(super) fn reject_local_paste(
    host: &mut WindowHost,
    tab_id: ViewId,
    destination: LocalPasteDestination,
    reason: &str,
) {
    if host.input.active_tab == Some(tab_id) {
        arm_rejected_paste_submit(&mut host.keyboard, tab_id, destination);
    }
    show_paste_cancellation(host, reason, false);
}

pub(crate) fn note_input_after_paste(host: &mut WindowHost) {
    host.keyboard.rejected_paste_submit = None;
    if let Some(tab_id) = host.input.active_tab
        && let Some(endpoint) = host.input.endpoints.get_mut(&tab_id)
        && let Some(pending) = endpoint.pending_local_paste.as_mut()
    {
        pending.skip_submit_guard = true;
    }
}

pub(in crate::window_host) fn is_paste_submit_key(
    key: &Key,
    physical: PhysicalKey,
    modifiers: ModifiersState,
    editor: bool,
) -> bool {
    if modifiers.intersects(ModifiersState::ALT | ModifiersState::SUPER) {
        return false;
    }
    if matches!(key, Key::Named(NamedKey::Enter))
        || physical == PhysicalKey::Code(KeyCode::NumpadEnter)
    {
        return !(editor && modifiers.shift_key() && !modifiers.control_key());
    }
    modifiers.control_key()
        && match key {
            Key::Character(text) => {
                matches!(text.as_str(), "\r" | "\n")
                    || matches!(ctrl_byte(text), Some(b'\r' | b'\n'))
                    || matches!(
                        latin_shortcut_letter(key.into(), physical.into()),
                        Some('m' | 'j')
                    )
            }
            _ => false,
        }
}

pub(in crate::window_host) fn legacy_paste_submit_bytes(bytes: &[u8]) -> bool {
    matches!(bytes, b"\r" | b"\n" | b"\r\n")
}

pub(in crate::window_host) fn cancel_rejected_paste_submit(
    host: &mut WindowHost,
    physical: PhysicalKey,
) {
    note_input_after_paste(host);
    host.keyboard.local_keys.remove(&physical);
    show_toast(
        host,
        "Clipboard paste failed; submission canceled. Press Enter again to submit.",
    );
}
