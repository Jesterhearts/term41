#[derive(Clone)]
pub struct RecordingPopup {
    pub lines: Vec<String>,
    pub(crate) detail: Option<String>,
    presented: crate::card::ConsentPresentation,
}

impl RecordingPopup {
    pub fn new(lines: Vec<String>) -> Self {
        Self {
            lines,
            detail: None,
            presented: Default::default(),
        }
    }

    pub fn with_detail(
        mut self,
        detail: String,
    ) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn acknowledge_if_readable(
        &self,
        geometry: crate::card::ConsentGeometry,
        gutter: f32,
        now: std::time::Instant,
    ) {
        self.presented.acknowledge(
            geometry,
            crate::overlay::recording_popup_fits(self, geometry, gutter),
            now,
        );
    }

    pub fn was_presented_at(
        &self,
        geometry: crate::card::ConsentGeometry,
        gutter: f32,
    ) -> bool {
        crate::overlay::recording_popup_fits(self, geometry, gutter)
            && self
                .presented
                .visible_for(geometry, std::time::Instant::now())
                .is_some()
    }

    pub fn invalidate_presentation(&mut self) {
        self.presented = Default::default();
    }
}

#[derive(Clone)]
pub struct HistoryConfirmationModal {
    pub title: String,
    pub message: String,
    presented: crate::card::ConsentPresentation,
}

impl HistoryConfirmationModal {
    pub fn new(
        title: String,
        message: String,
    ) -> Self {
        Self {
            title,
            message,
            presented: crate::card::ConsentPresentation::default(),
        }
    }

    pub fn acknowledge_if_readable(
        &self,
        geometry: crate::card::ConsentGeometry,
        now: std::time::Instant,
    ) {
        let fits = crate::overlay::history_confirmation_fits(
            &self.title,
            &self.message,
            geometry.cell,
            geometry.surface,
            geometry.tab_bar_h,
        );
        self.presented.acknowledge(geometry, fits, now);
    }

    pub fn was_presented_at(
        &self,
        geometry: crate::card::ConsentGeometry,
    ) -> bool {
        self.presented
            .visible_for(geometry, std::time::Instant::now())
            .is_some()
    }

    pub fn invalidate_presentation(&mut self) {
        self.presented = Default::default();
    }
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
    pub field: PreeditField,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PreeditField {
    #[default]
    Terminal,
    Find,
    CommandPalette,
    HistoryFilter,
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

/// History deletion results in display order, shared between redraws.
#[derive(Clone)]
pub struct HistoryDeletionView {
    pub ready: bool,
    pub query: String,
    pub rows: std::sync::Arc<[HistoryDeletionRow]>,
    pub scroll: usize,
    presented: crate::card::ConsentPresentation,
}

impl HistoryDeletionView {
    pub fn new(
        query: String,
        rows: std::sync::Arc<[HistoryDeletionRow]>,
    ) -> Self {
        Self {
            ready: true,
            query,
            rows,
            scroll: 0,
            presented: Default::default(),
        }
    }

    pub fn acknowledge_if_reviewable(
        &self,
        geometry: crate::card::ConsentGeometry,
        now: std::time::Instant,
    ) {
        let visible = self.ready
            && !self.query.trim().is_empty()
            && !self.rows.is_empty()
            && crate::overlay::history_deletion_visible_rows(geometry) > 0;
        self.presented.acknowledge(geometry, visible, now);
    }

    pub fn was_presented_at(
        &self,
        geometry: crate::card::ConsentGeometry,
    ) -> bool {
        self.presented
            .visible_for(geometry, std::time::Instant::now())
            .is_some()
    }

    pub fn invalidate_presentation(&mut self) {
        self.presented = Default::default();
    }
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
