use winit::event::Ime;
use winit::event::WindowEvent;
use winit::window::WindowId;

use super::super::CapturedWindowEvent;
use super::super::WindowTable;

pub(super) fn can_replay_startup_input(event: &WindowEvent) -> bool {
    // The pending surface only paints a background. Replaying clicks or
    // scrolling would target controls or terminal content that was not visible.
    matches!(
        event,
        WindowEvent::Focused(_)
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::KeyboardInput { .. }
            | WindowEvent::Ime(_)
            | WindowEvent::Occluded(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::CursorLeft { .. }
    )
}

pub(super) const MAX_STARTUP_EVENTS: usize = 256;
pub(super) const MAX_STARTUP_TEXT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StartupStateEvent {
    Focus,
    Modifiers,
    ImeEnabled,
    Occlusion,
    Cursor,
    Resize,
    Scale,
}

pub(super) fn startup_state_event(event: &WindowEvent) -> Option<StartupStateEvent> {
    Some(match event {
        WindowEvent::Focused(_) => StartupStateEvent::Focus,
        WindowEvent::ModifiersChanged(_) => StartupStateEvent::Modifiers,
        WindowEvent::Ime(Ime::Enabled | Ime::Disabled) => StartupStateEvent::ImeEnabled,
        WindowEvent::Occluded(_) => StartupStateEvent::Occlusion,
        WindowEvent::CursorMoved { .. } | WindowEvent::CursorLeft { .. } => {
            StartupStateEvent::Cursor
        }
        WindowEvent::Resized(_) => StartupStateEvent::Resize,
        WindowEvent::ScaleFactorChanged { .. } => StartupStateEvent::Scale,
        _ => return None,
    })
}

fn startup_text_bytes(event: &WindowEvent) -> usize {
    match event {
        WindowEvent::Ime(Ime::Commit(text) | Ime::Preedit(text, _)) => text.capacity(),
        WindowEvent::KeyboardInput { event, .. } => {
            use winit::keyboard::Key;

            let key_bytes = |key: &Key| match key {
                Key::Character(text) => text.len(),
                _ => 0,
            };
            let bytes = key_bytes(&event.logical_key)
                .saturating_add(event.text.as_ref().map_or(0, |text| text.len()));
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            let bytes = {
                use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

                bytes
                    .saturating_add(key_bytes(&event.key_without_modifiers()))
                    .saturating_add(event.text_with_all_modifiers().map_or(0, str::len))
            };
            bytes
        }
        _ => 0,
    }
}

#[derive(Default)]
pub(in crate::app) struct StartupInput {
    pub(in crate::app) events: Vec<CapturedWindowEvent>,
    pub(super) text_bytes: usize,
    pub(super) last_was_cursor_move: bool,
    pub(super) received_focus: bool,
    pub(super) overflowed: bool,
    pub(in crate::app) canceled_input: bool,
    pub(in crate::app) canceled_preedit_active: Option<bool>,
}

impl StartupInput {
    pub(super) fn record(
        &mut self,
        event: CapturedWindowEvent,
        replay: bool,
    ) {
        if !replay {
            self.last_was_cursor_move = false;
            return;
        }
        self.received_focus |= matches!(event.event, WindowEvent::Focused(true));
        if self.overflowed {
            self.record_state(event);
            return;
        }
        let cursor_move = matches!(event.event, WindowEvent::CursorMoved { .. });
        if cursor_move && self.last_was_cursor_move {
            self.events.pop();
        }
        self.text_bytes = self
            .text_bytes
            .saturating_add(startup_text_bytes(&event.event));
        if self.events.len() == MAX_STARTUP_EVENTS || self.text_bytes > MAX_STARTUP_TEXT_BYTES {
            // Replaying a partial key or IME sequence can change its meaning.
            // Keep the latest window state in arrival order and cancel all
            // typing.
            self.overflowed = true;
            for queued in std::mem::take(&mut self.events) {
                self.record_state(queued);
            }
            self.record_state(event);
            return;
        }
        self.events.push(event);
        self.last_was_cursor_move = cursor_move;
    }

    pub(super) fn record_state(
        &mut self,
        event: CapturedWindowEvent,
    ) {
        match &event.event {
            WindowEvent::Ime(Ime::Preedit(text, _)) if !text.is_empty() => {
                self.canceled_preedit_active = Some(true);
            }
            WindowEvent::Ime(Ime::Preedit(_, _)) => {
                // The IME can clear preedit immediately before committing it.
                self.canceled_preedit_active = self.canceled_preedit_active.map(|_| false);
            }
            WindowEvent::Ime(Ime::Commit(_) | Ime::Disabled) => self.canceled_preedit_active = None,
            _ => {}
        }
        if let Some(kind) = startup_state_event(&event.event) {
            self.events
                .retain(|queued| startup_state_event(&queued.event) != Some(kind));
            self.events.push(event);
        } else {
            self.canceled_input = true;
        }
    }
}

impl WindowTable {
    pub(in crate::app) fn reconcile_startup_focus(
        &mut self,
        id: WindowId,
        focus_serial: u64,
        focused: bool,
        input: &StartupInput,
    ) -> bool {
        let synthesize_focus = focused
            && !input
                .events
                .iter()
                .any(|event| matches!(event.event, WindowEvent::Focused(_)));
        // Replay focus for the new host's input state, but keep app-wide focus
        // ordered by when the native events arrived.
        if focus_serial == self.focus_serial && (synthesize_focus || input.received_focus) {
            self.last_focused = Some(id);
        }
        synthesize_focus
    }
}
