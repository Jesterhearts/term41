use winit::event::Ime;
use winit::event::WindowEvent;
use winit::window::WindowId;

use super::super::CapturedWindowEvent;
use super::super::WindowTable;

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

/// Latest window-manager state observed while a window is still configuring or
/// spawning its initial session.
///
/// Intentional policy: user input (`KeyboardInput`, `MouseInput`, `MouseWheel`,
/// and `Ime::Preedit`/`Ime::Commit`) is dropped until the window presents its
/// first frame, so only the latest window state per category is retained.
#[derive(Default)]
pub(in crate::app) struct StartupInput {
    pub(in crate::app) events: Vec<CapturedWindowEvent>,
    pub(super) received_focus: bool,
    pub(in crate::app) canceled_preedit_active: Option<bool>,
}

impl StartupInput {
    pub(super) fn record(
        &mut self,
        event: CapturedWindowEvent,
        track_layout: bool,
    ) {
        self.received_focus |= matches!(event.event, WindowEvent::Focused(true));
        match &event.event {
            WindowEvent::Ime(Ime::Preedit(text, _)) if !text.is_empty() => {
                self.canceled_preedit_active = Some(true);
            }
            WindowEvent::Ime(Ime::Preedit(_, _)) => {
                // The IME can clear preedit immediately before committing it.
                self.canceled_preedit_active = self.canceled_preedit_active.map(|_| false);
            }
            WindowEvent::Ime(Ime::Commit(_) | Ime::Disabled) => {
                self.canceled_preedit_active = None;
            }
            _ => {}
        }
        let Some(kind) = startup_state_event(&event.event) else {
            return;
        };
        if !track_layout && matches!(kind, StartupStateEvent::Resize | StartupStateEvent::Scale) {
            return;
        }
        if matches!(event.event, WindowEvent::Focused(false)) {
            // Focus loss clears held modifiers; drop any cached modifier state
            // so a later Focused(true) coalescing away Focused(false) cannot
            // resurrect stale modifiers.
            self.events.retain(|queued| {
                startup_state_event(&queued.event) != Some(StartupStateEvent::Modifiers)
            });
        }
        self.events
            .retain(|queued| startup_state_event(&queued.event) != Some(kind));
        self.events.push(event);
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
