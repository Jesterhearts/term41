#[derive(Clone)]
pub struct RecordingPopup {
    pub lines: Vec<String>,
}

#[derive(Clone)]
pub struct HistoryConfirmationModal {
    pub title: String,
    pub message: String,
}

#[derive(Clone)]
pub struct Toast {
    pub text: String,
}

/// Snapshot of the IME's current composition.
#[derive(Debug, Clone, Default)]
pub struct PreeditState {
    pub text: String,
    pub cursor: Option<(usize, usize)>,
}

/// Text and selection for the command palette in display order.
pub struct CommandPaletteView {
    pub query: String,
    pub labels: Vec<String>,
    pub selected: usize,
}

pub struct HistoryDeletionRow {
    pub command: String,
    pub cwd: String,
}

/// History deletion results in display order. Missing rows keep their slots.
pub struct HistoryDeletionView {
    pub query: String,
    pub rows: Vec<Option<HistoryDeletionRow>>,
    pub scroll: usize,
}
