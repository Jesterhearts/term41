use std::sync::Arc;

use commands41::CommandLineView;
use terminal41::TermSnapshot;

use crate::GutterPopup;
use crate::layout::visible_command_editor;

#[derive(Clone)]
pub struct RecordingPopup {
    lines: Arc<[String]>,
    detail: Option<Arc<str>>,
    presented: crate::card::ConsentPresentation<(crate::card::ConsentGeometry, f32)>,
}

impl RecordingPopup {
    pub fn new(lines: Vec<String>) -> Self {
        Self {
            lines: lines.into(),
            detail: None,
            presented: Default::default(),
        }
    }

    pub fn with_detail(
        mut self,
        detail: String,
    ) -> Self {
        self.detail = Some(detail.into());
        self.invalidate_presentation();
        self
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub(crate) fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    pub fn acknowledge_if_readable(
        &self,
        geometry: crate::card::ConsentGeometry,
        gutter: f32,
        now: utils41::Instant,
    ) {
        self.presented.acknowledge(
            (geometry, gutter),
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
                .visible_for((geometry, gutter), utils41::Instant::now())
                .is_some()
    }

    pub fn invalidate_presentation(&mut self) {
        self.presented.invalidate();
    }
}

#[derive(Clone)]
pub struct HistoryConfirmationModal {
    title: Arc<str>,
    message: Arc<str>,
    presented: crate::card::ConsentPresentation,
}

impl HistoryConfirmationModal {
    pub fn new(
        title: String,
        message: String,
    ) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            presented: crate::card::ConsentPresentation::default(),
        }
    }

    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn acknowledge_if_readable(
        &self,
        geometry: crate::card::ConsentGeometry,
        now: utils41::Instant,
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
            .visible_for(geometry, utils41::Instant::now())
            .is_some()
    }

    pub fn invalidate_presentation(&mut self) {
        self.presented.invalidate();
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

pub enum HistoryDeletionPan {
    Columns(isize),
    Page { forward: bool },
    Edge { forward: bool },
}

pub struct HistoryDeletionRow {
    pub(crate) command: crate::overlay::HistoryReviewText,
    pub(crate) cwd: crate::overlay::HistoryReviewText,
}

impl HistoryDeletionRow {
    pub fn new(
        command: &str,
        directory_label: &str,
    ) -> Self {
        Self {
            command: crate::overlay::HistoryReviewText::new(command, true),
            cwd: crate::overlay::HistoryReviewText::new(directory_label, false),
        }
    }
}

/// History deletion results in display order, shared between redraws.
#[derive(Clone)]
pub struct HistoryDeletionView {
    ready: bool,
    query: String,
    rows: Arc<[Arc<HistoryDeletionRow>]>,
    // Scrolling changes the visible slice of the same reviewed results.
    pub scroll: usize,
    pub(crate) text_scroll: usize,
    max_columns: (usize, usize),
    presented: crate::card::ConsentPresentation,
}

impl HistoryDeletionView {
    pub fn new(
        query: String,
        rows: Arc<[Arc<HistoryDeletionRow>]>,
    ) -> Self {
        let max_columns = rows.iter().fold((0, 0), |(command, cwd), row| {
            (command.max(row.command.width()), cwd.max(row.cwd.width()))
        });
        Self {
            ready: true,
            query,
            rows,
            scroll: 0,
            text_scroll: 0,
            max_columns,
            presented: Default::default(),
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn rows(&self) -> &[Arc<HistoryDeletionRow>] {
        &self.rows
    }

    pub fn mark_pending(&mut self) {
        if self.ready {
            self.ready = false;
            self.invalidate_presentation();
        }
    }

    /// Show the edited query while awaiting results. Only a new view can pair
    /// the query with reviewable rows and their measured widths.
    pub fn set_pending_query(
        &mut self,
        query: String,
    ) {
        self.query = query;
        self.ready = false;
        self.invalidate_presentation();
    }

    pub(crate) fn max_columns(&self) -> (usize, usize) {
        self.max_columns
    }

    pub fn acknowledge_if_reviewable(
        &self,
        geometry: crate::card::ConsentGeometry,
        now: utils41::Instant,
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
            .visible_for(geometry, utils41::Instant::now())
            .is_some()
    }

    pub fn invalidate_presentation(&mut self) {
        self.presented.invalidate();
    }
}

#[derive(Default)]
pub struct Overlays {
    /// The dialog selected by the caller for this frame.
    pub dialog: Option<Dialog>,
    pub toast: Option<Toast>,
    pub preedit: Option<PreeditState>,
    pub image_hover_pointer: Option<(f32, f32)>,
}

pub enum Dialog {
    Permission(crate::PermissionModal),
    Recording(RecordingPopup),
    Confirmation(HistoryConfirmationModal),
    Palette(CommandPaletteView),
    HistoryDeletion(HistoryDeletionView),
}

#[derive(Clone, Copy)]
pub enum DialogPresentation {
    /// The last successfully presented frame is still visible.
    Failed,
    /// The new frame is visible but some of the dialog did not paint.
    Incomplete,
    /// The new frame is visible and the normal geometry checks can run.
    Complete,
}

pub struct ResolvedOverlays<'a> {
    dialog: Option<&'a Dialog>,
    preedit: Option<&'a PreeditState>,
    pub toast: Option<&'a Toast>,
    image_hover_pointer: Option<(f32, f32)>,
}

pub struct ResolvedChrome<'a, TabMenu> {
    pub tab_menu: Option<TabMenu>,
    pub gutter_popup: Option<&'a GutterPopup>,
    pub command_editor: Option<&'a CommandLineView>,
    pub completion_editor: Option<&'a CommandLineView>,
    pub show_tab_tooltip: bool,
    pub image_tooltip_pointer: Option<(f32, f32)>,
}

impl Overlays {
    pub fn resolve(&self) -> ResolvedOverlays<'_> {
        let mut resolved = ResolvedOverlays {
            dialog: self.dialog.as_ref(),
            preedit: self.preedit.as_ref(),
            toast: self.toast.as_ref(),
            image_hover_pointer: self.image_hover_pointer,
        };
        if resolved.modal_open() {
            resolved.toast = None;
        }
        resolved
    }
}

impl ResolvedOverlays<'_> {
    fn modal_open(&self) -> bool {
        matches!(
            self.dialog,
            Some(Dialog::Permission(_) | Dialog::Recording(_) | Dialog::Confirmation(_))
        )
    }

    pub fn terminal_preedit(&self) -> Option<&PreeditState> {
        self.preedit.filter(|_| self.dialog.is_none())
    }

    /// Resolve which chrome can be drawn. Each backend owns its paint order.
    pub fn resolve_chrome<'a, TabMenu>(
        &self,
        snap: &TermSnapshot,
        terminal_frozen: bool,
        tab_menu: Option<TabMenu>,
        gutter_popup: Option<&'a GutterPopup>,
        command_editor: Option<&'a CommandLineView>,
    ) -> ResolvedChrome<'a, TabMenu> {
        let modal_open = self.modal_open();
        let menu_open = tab_menu.is_some() || gutter_popup.is_some();
        let command_editor = visible_command_editor(command_editor, snap);
        let composing = self
            .preedit
            .is_some_and(|state| state.field == PreeditField::Terminal && !state.text.is_empty());
        let completion_editor =
            command_editor.filter(|_| !menu_open && self.dialog.is_none() && !composing);

        // Preedit can hide completion paint while it still blocks image hover.
        let completion_pending = command_editor
            .is_some_and(|editor| editor.completion.is_some() || !editor.candidates.is_empty());
        let tooltips_allowed = !menu_open && !modal_open;
        let image_tooltip_pointer = self.image_hover_pointer.filter(|_| {
            tooltips_allowed && !terminal_frozen && !snap.search_active && !completion_pending
        });
        ResolvedChrome {
            tab_menu: tab_menu.filter(|_| !modal_open),
            gutter_popup: gutter_popup.filter(|_| !modal_open),
            command_editor,
            completion_editor,
            show_tab_tooltip: tooltips_allowed,
            image_tooltip_pointer,
        }
    }

    /// Use consent colors where the user needs to read a prompt before acting.
    pub fn dialog_overlay(
        &self,
        layout: &crate::layout::FrameLayout,
        style: &crate::card::CardStyle,
        size: (f32, f32),
        fonts: &mut font41::FontSystem,
    ) -> Option<crate::overlay::Overlay> {
        use crate::overlay;
        Some(match self.dialog? {
            Dialog::Permission(modal) => overlay::permission_modal(modal, layout, size, fonts),
            Dialog::Recording(popup) => {
                let consent = crate::card::CardStyle::consent(layout.cell_h);
                overlay::recording_popup(popup, layout, &consent, size, fonts)
            }
            Dialog::Confirmation(modal) => {
                overlay::history_confirmation_modal(modal, layout, size, fonts)
            }
            Dialog::Palette(palette) => {
                overlay::command_palette(palette, layout, style, size, self.preedit, fonts)
            }
            Dialog::HistoryDeletion(history) => {
                let consent = crate::card::CardStyle::consent(layout.cell_h);
                overlay::history_deletion(history, layout, &consent, size, self.preedit, fonts)
            }
        })
    }

    pub fn ime_anchor(
        &self,
        dialog_anchor: Option<crate::overlay::ImeAnchor>,
        terminal_anchor: Option<crate::overlay::ImeAnchor>,
    ) -> Option<crate::overlay::ImeAnchor> {
        if self.dialog.is_some() {
            dialog_anchor
        } else {
            terminal_anchor
        }
    }

    pub fn acknowledge_presentation(
        &self,
        presented: bool,
        geometry: crate::card::ConsentGeometry,
        gutter: f32,
        now: utils41::Instant,
    ) {
        self.record_dialog_presentation(
            if presented {
                DialogPresentation::Complete
            } else {
                DialogPresentation::Failed
            },
            geometry,
            gutter,
            now,
        );
    }

    pub fn record_dialog_presentation(
        &self,
        outcome: DialogPresentation,
        geometry: crate::card::ConsentGeometry,
        gutter: f32,
        now: utils41::Instant,
    ) {
        match outcome {
            DialogPresentation::Failed => return,
            // An incomplete frame has replaced the last readable frame.
            DialogPresentation::Incomplete => {
                match self.dialog {
                    Some(Dialog::Permission(modal)) => modal.clear_presentation(),
                    Some(Dialog::Recording(modal)) => modal.presented.clear(),
                    Some(Dialog::Confirmation(modal)) => modal.presented.clear(),
                    Some(Dialog::HistoryDeletion(view)) => view.presented.clear(),
                    Some(Dialog::Palette(_)) | None => {}
                }
                return;
            }
            DialogPresentation::Complete => {}
        }
        match self.dialog {
            Some(Dialog::Permission(modal)) => modal.acknowledge_if_readable(geometry, now),
            Some(Dialog::Recording(modal)) => modal.acknowledge_if_readable(geometry, gutter, now),
            Some(Dialog::Confirmation(modal)) => modal.acknowledge_if_readable(geometry, now),
            Some(Dialog::HistoryDeletion(view)) => view.acknowledge_if_reviewable(geometry, now),
            Some(Dialog::Palette(_)) | None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use commands41::CommandEditorCursorStyle;
    use terminal41::terminal_snapshot_buffer;
    use terminal41::test_support::TestTerm;
    use utils41::Instant;

    use super::*;

    #[test]
    fn recording_and_history_review_use_readable_colors_with_a_monochrome_theme() {
        let layout = crate::layout::FrameLayout {
            cell_w: 8.0,
            cell_h: 16.0,
            baseline: 12.0,
            gutter_px: 0.0,
            tab_bar_h: 24.0,
            block_y_offset: 0.0,
            sticky_prompt_at_top: false,
        };
        let gray = palette::Srgb::new(100, 100, 100);
        let palette = config41::ColorPalette {
            fg: gray,
            bg: gray,
            ..Default::default()
        };
        let style = crate::card::CardStyle::new(&palette, layout.cell_h);
        let consent = crate::card::CardStyle::consent(layout.cell_h);
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        let dialogs = [
            (
                Dialog::Recording(RecordingPopup::new(vec!["Save recording?".into()])),
                "Save recording?",
                consent.text,
            ),
            (
                Dialog::HistoryDeletion(HistoryDeletionView::new(
                    "find".into(),
                    [HistoryDeletionRow::new("find .", "/tmp").into()].into(),
                )),
                "/tmp",
                consent.muted,
            ),
        ];
        for (dialog, text, color) in dialogs {
            let overlays = Overlays {
                dialog: Some(dialog),
                ..Overlays::default()
            };
            let overlay = overlays
                .resolve()
                .dialog_overlay(&layout, &style, (800.0, 600.0), &mut fonts)
                .unwrap();
            assert!(
                overlay
                    .rects
                    .iter()
                    .any(|paint| paint.color == consent.surface)
            );
            let label = overlay
                .labels
                .iter()
                .find(|label| label.cells.concat() == text)
                .unwrap();
            assert_eq!(label.color, color);
        }
    }

    #[test]
    fn dialogs_and_menus_resolve_completion_and_tooltips_together() {
        let mut term = TestTerm::new_80x24();
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let pointer = Some((32.0, 74.0));
        let mut overlays = Overlays {
            image_hover_pointer: pointer,
            dialog: Some(Dialog::Recording(RecordingPopup::new(vec![
                "Save recording?".into(),
            ]))),
            ..Overlays::default()
        };
        let gutter = GutterPopup {
            tab_id: crate::TabId(1),
            text: Default::default(),
            anchor_x: 0.0,
            anchor_y: 24.0,
            duration_text: None,
            hovered_item: None,
        };
        let editor = CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: Some("preview".into()),
            candidates: Vec::new(),
            candidate_index: 0,
        };
        let chrome =
            overlays
                .resolve()
                .resolve_chrome(snap, false, Some(1), Some(&gutter), Some(&editor));
        assert_eq!(chrome.tab_menu, None);
        assert!(chrome.gutter_popup.is_none());
        assert!(chrome.completion_editor.is_none());
        assert!(chrome.image_tooltip_pointer.is_none());
        assert!(!chrome.show_tab_tooltip);

        overlays.dialog = Some(Dialog::HistoryDeletion(HistoryDeletionView::new(
            "find".into(),
            [].into(),
        )));
        for (tab_menu, gutter_popup) in [(Some(1), None), (None, Some(&gutter))] {
            let chrome = overlays.resolve().resolve_chrome(
                snap,
                false,
                tab_menu,
                gutter_popup,
                Some(&editor),
            );
            assert_eq!(chrome.tab_menu, tab_menu);
            assert_eq!(chrome.gutter_popup.is_some(), gutter_popup.is_some());
            assert!(chrome.completion_editor.is_none());
            assert!(chrome.image_tooltip_pointer.is_none());
            assert!(!chrome.show_tab_tooltip);
        }

        let resolved = overlays.resolve();
        let chrome = resolved.resolve_chrome(snap, false, None::<()>, None, Some(&editor));
        assert!(chrome.completion_editor.is_none());
        assert!(chrome.image_tooltip_pointer.is_none());
        assert!(chrome.show_tab_tooltip);
        let chrome = resolved.resolve_chrome(snap, false, None::<()>, None, None);
        assert_eq!(chrome.image_tooltip_pointer, pointer);
    }

    #[test]
    fn frozen_terminal_search_and_preedit_keep_their_distinct_suppression_rules() {
        let mut term = TestTerm::new_80x24();
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let mut snap = (**snapshots.read()).clone();
        let pointer = Some((32.0, 74.0));
        let mut overlays = Overlays {
            image_hover_pointer: pointer,
            ..Overlays::default()
        };
        let mut editor = CommandLineView {
            text: String::new(),
            cursor: 0,
            cursor_style: CommandEditorCursorStyle::Beam,
            spans: Vec::new(),
            selection: None,
            completion: None,
            candidates: Vec::new(),
            candidate_index: 0,
        };
        let resolved = overlays.resolve();
        let chrome = resolved.resolve_chrome(&snap, false, None::<()>, None, Some(&editor));
        assert_eq!(chrome.image_tooltip_pointer, pointer);
        let chrome = resolved.resolve_chrome(&snap, true, None::<()>, None, Some(&editor));
        assert!(chrome.image_tooltip_pointer.is_none());
        assert!(chrome.completion_editor.is_some());
        assert!(chrome.show_tab_tooltip);

        snap.search_active = true;
        let chrome = resolved.resolve_chrome(&snap, false, None::<()>, None, Some(&editor));
        assert!(chrome.command_editor.is_none());
        assert!(chrome.completion_editor.is_none());
        assert!(chrome.image_tooltip_pointer.is_none());
        assert!(chrome.show_tab_tooltip);
        snap.search_active = false;

        overlays.preedit = Some(PreeditState {
            text: "composing".into(),
            ..PreeditState::default()
        });
        let resolved = overlays.resolve();
        let chrome = resolved.resolve_chrome(&snap, false, None::<()>, None, Some(&editor));
        assert!(chrome.command_editor.is_some());
        assert!(chrome.completion_editor.is_none());
        assert_eq!(chrome.image_tooltip_pointer, pointer);

        editor.candidates.push("candidate".into());
        let chrome = resolved.resolve_chrome(&snap, false, None::<()>, None, Some(&editor));
        assert!(chrome.completion_editor.is_none());
        assert!(chrome.image_tooltip_pointer.is_none());
        assert!(chrome.show_tab_tooltip);
    }

    #[test]
    fn failed_presentation_does_not_acknowledge_the_active_dialog() {
        let permission = crate::PermissionModal::new("Access clipboard?".into());
        let mut overlays = Overlays {
            dialog: Some(Dialog::Permission(permission.clone())),
            toast: Some(Toast {
                text: "Toast".into(),
            }),
            image_hover_pointer: Some((30.0, 30.0)),
            preedit: Some(PreeditState {
                text: "composition".into(),
                ..PreeditState::default()
            }),
        };
        let geometry = crate::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (800.0, 600.0),
            tab_bar_h: 16.0,
        };
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let resolved = overlays.resolve();
        assert!(resolved.toast.is_none());
        assert!(resolved.terminal_preedit().is_none());
        assert_eq!(resolved.ime_anchor(None, Some((0.0, 0.0, 8.0, 16.0))), None);
        resolved.acknowledge_presentation(false, geometry, 0.0, now);
        assert!(!permission.approval_ready(geometry, later));
        resolved.acknowledge_presentation(true, geometry, 0.0, now);
        assert!(permission.approval_ready(geometry, later));

        let recording = RecordingPopup::new(vec!["Save recording?".into()]);
        overlays.dialog = Some(Dialog::Recording(recording.clone()));
        let resolved = overlays.resolve();
        resolved.acknowledge_presentation(false, geometry, 0.0, now);
        assert!(!recording.was_presented_at(geometry, 0.0));
        resolved.acknowledge_presentation(true, geometry, 0.0, now);
        assert!(recording.was_presented_at(geometry, 0.0));
    }

    #[test]
    fn changing_recording_detail_requires_presenting_the_new_prompt() {
        let old = RecordingPopup::new(vec!["Save recording?".into()]);
        let geometry = crate::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (800.0, 600.0),
            tab_bar_h: 16.0,
        };
        let now = Instant::now();
        old.acknowledge_if_readable(geometry, 0.0, now);
        let updated = old.clone().with_detail("New recording path".into());
        assert!(!updated.was_presented_at(geometry, 0.0));
        old.acknowledge_if_readable(geometry, 0.0, now);
        assert!(!updated.was_presented_at(geometry, 0.0));
        updated.clone().acknowledge_if_readable(geometry, 0.0, now);
        assert!(updated.was_presented_at(geometry, 0.0));
    }

    #[test]
    fn changed_history_review_ignores_frames_for_older_results() {
        let geometry = crate::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (800.0, 130.0),
            tab_bar_h: 16.0,
        };
        let now = Instant::now();
        let rows = [
            HistoryDeletionRow::new("find .", "/tmp").into(),
            HistoryDeletionRow::new("find /", "/tmp").into(),
            HistoryDeletionRow::new("find /home -print", "/tmp").into(),
        ];
        let mut review = HistoryDeletionView::new("find".into(), rows.into());
        let initial = review.clone();
        initial.acknowledge_if_reviewable(geometry, now);
        assert!(review.was_presented_at(geometry));

        review.set_pending_query("find /home".into());
        initial.acknowledge_if_reviewable(geometry, now);
        assert!(!review.was_presented_at(geometry));
        let replacement = HistoryDeletionView::new(
            review.query().to_owned(),
            [HistoryDeletionRow::new("find /home", "/tmp").into()].into(),
        );
        assert_eq!(replacement.max_columns(), (10, 4));
        assert!(replacement.max_columns().0 < review.max_columns().0);
        assert!(!replacement.was_presented_at(geometry));
        replacement.clone().acknowledge_if_reviewable(geometry, now);
        assert!(replacement.was_presented_at(geometry));
    }

    #[test]
    fn a_presented_incomplete_dialog_revokes_the_previous_review() {
        let permission = crate::PermissionModal::new("Access clipboard?".into());
        let recording = RecordingPopup::new(vec!["Save recording?".into()]);
        let confirmation = HistoryConfirmationModal::new(
            "Close this window?".into(),
            "Output may be lost.".into(),
        );
        let history = HistoryDeletionView::new(
            "find".into(),
            [HistoryDeletionRow::new("find .", "/tmp").into()].into(),
        );
        let geometry = crate::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (800.0, 600.0),
            tab_bar_h: 16.0,
        };
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let dialogs: [(Dialog, &dyn Fn() -> bool); 4] = [
            (Dialog::Permission(permission.clone()), &|| {
                permission.approval_ready(geometry, later)
            }),
            (Dialog::Recording(recording.clone()), &|| {
                recording.was_presented_at(geometry, 0.0)
            }),
            (Dialog::Confirmation(confirmation.clone()), &|| {
                confirmation.was_presented_at(geometry)
            }),
            (Dialog::HistoryDeletion(history.clone()), &|| {
                history.was_presented_at(geometry)
            }),
        ];
        for (dialog, actionable) in dialogs {
            let overlays = Overlays {
                dialog: Some(dialog),
                ..Overlays::default()
            };
            let resolved = overlays.resolve();
            let record = |outcome| resolved.record_dialog_presentation(outcome, geometry, 0.0, now);
            record(DialogPresentation::Complete);
            assert!(actionable());
            record(DialogPresentation::Failed);
            assert!(actionable());
            record(DialogPresentation::Incomplete);
            assert!(!actionable());
            record(DialogPresentation::Complete);
            assert!(actionable());
        }
    }

    #[test]
    fn palette_uses_its_own_ime_anchor_and_keeps_the_toast() {
        let overlays = Overlays {
            dialog: Some(Dialog::Palette(CommandPaletteView {
                query: "Find".into(),
                labels: Vec::new(),
                selected: 0,
                show_cursor: true,
            })),
            toast: Some(Toast {
                text: "Toast".into(),
            }),
            ..Overlays::default()
        };
        let resolved = overlays.resolve();
        assert!(resolved.toast.is_some());
        let palette_anchor = Some((30.0, 20.0, 8.0, 16.0));
        let terminal_anchor = Some((0.0, 0.0, 8.0, 16.0));
        assert_eq!(
            resolved.ime_anchor(palette_anchor, terminal_anchor),
            palette_anchor
        );
    }

    #[test]
    fn only_reviewable_history_is_acknowledged() {
        let history = HistoryDeletionView::new(
            "find".into(),
            [HistoryDeletionRow::new("find .", "/tmp").into()].into(),
        );
        let mut pending = history.clone();
        pending.mark_pending();
        let mut overlays = Overlays {
            dialog: Some(Dialog::HistoryDeletion(pending)),
            ..Overlays::default()
        };
        let geometry = crate::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (800.0, 600.0),
            tab_bar_h: 16.0,
        };
        let now = Instant::now();
        overlays
            .resolve()
            .acknowledge_presentation(true, geometry, 0.0, now);
        assert!(!history.was_presented_at(geometry));

        let pending = overlays
            .dialog
            .replace(Dialog::HistoryDeletion(history.clone()));
        overlays
            .resolve()
            .acknowledge_presentation(true, geometry, 0.0, now);
        assert!(history.was_presented_at(geometry));

        overlays.dialog = pending;
        overlays
            .resolve()
            .acknowledge_presentation(true, geometry, 0.0, now);
        assert!(history.was_presented_at(geometry));
    }
}
