use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PasteTerminalState {
    alternate: bool,
    pub(super) bracketed: bool,
    paste_events: bool,
    phase: terminal41::ShellIntegrationPhase,
    prompt: Option<u64>,
    // Job control can redirect input before new prompt metadata arrives.
    foreground: Option<u32>,
}

impl PasteTerminalState {
    pub(super) fn prompt(self) -> Option<u64> {
        self.prompt
    }

    pub(super) fn capture_from_mirror(
        mirror: &terminal41::InputMirror,
        foreground: Option<u32>,
    ) -> Self {
        Self {
            alternate: mirror.on_alt_screen,
            bracketed: mirror.bracketed_paste,
            paste_events: mirror.paste_events,
            phase: mirror.prompt.phase,
            prompt: mirror.prompt.prompt_id,
            foreground,
        }
    }

    pub(super) fn paste_events(self) -> bool {
        self.paste_events
    }

    pub(super) fn bracketed(self) -> bool {
        self.bracketed
    }

    pub(super) fn to_paste_target_check(
        self,
        expected_c1: Option<terminal41::C1Mode>,
    ) -> terminal41::PasteTargetCheck {
        terminal41::PasteTargetCheck {
            alternate: self.alternate,
            bracketed: self.bracketed,
            paste_events: self.paste_events,
            phase: self.phase,
            prompt: self.prompt,
            foreground: self.foreground,
            expected_c1,
        }
    }
}

pub(super) const PASTE_TARGET_CHANGED: &str = "Paste canceled because the terminal state changed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PasteId(u64);

impl PasteId {
    pub(super) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}
