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
    pub show_cursor: bool,
}

pub struct HistoryDeletionRow {
    pub command: String,
    pub cwd: String,
}

/// History deletion results in display order. Missing rows keep their slots.
pub struct HistoryDeletionView {
    pub ready: bool,
    pub query: String,
    pub rows: Vec<Option<HistoryDeletionRow>>,
    pub scroll: usize,
}

#[derive(Default)]
pub struct Overlays {
    pub recording_popup: Option<RecordingPopup>,
    pub permission_modal: Option<crate::PermissionModal>,
    pub command_palette: Option<CommandPaletteView>,
    pub history_confirmation: Option<HistoryConfirmationModal>,
    pub history_deletion: Option<HistoryDeletionView>,
    pub toast: Option<Toast>,
    pub preedit: Option<PreeditState>,
    pub image_hover_pointer: Option<(f32, f32)>,
}
