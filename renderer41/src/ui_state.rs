use commands41::CommandLineView;
use terminal41::TermSnapshot;

use crate::GutterPopup;
use crate::layout::visible_command_editor;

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
    pub ready: bool,
    pub query: String,
    pub rows: std::sync::Arc<[std::sync::Arc<HistoryDeletionRow>]>,
    pub scroll: usize,
    pub(crate) text_scroll: usize,
    pub(crate) max_columns: (usize, usize),
    presented: crate::card::ConsentPresentation,
}

impl HistoryDeletionView {
    pub fn new(
        query: String,
        rows: std::sync::Arc<[std::sync::Arc<HistoryDeletionRow>]>,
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

#[derive(Clone, Copy)]
enum Dialog<'a> {
    Permission(&'a crate::PermissionModal),
    Recording(&'a RecordingPopup),
    Confirmation(&'a HistoryConfirmationModal),
    Palette(&'a CommandPaletteView),
    History(&'a HistoryDeletionView),
}

pub struct ResolvedOverlays<'a> {
    dialog: Option<Dialog<'a>>,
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
        let dialog = self
            .permission_modal
            .as_ref()
            .map(Dialog::Permission)
            .or_else(|| self.recording_popup.as_ref().map(Dialog::Recording))
            .or_else(|| self.history_confirmation.as_ref().map(Dialog::Confirmation))
            .or_else(|| self.command_palette.as_ref().map(Dialog::Palette))
            .or_else(|| self.history_deletion.as_ref().map(Dialog::History));
        let mut resolved = ResolvedOverlays {
            dialog,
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

    pub fn dialog_overlay(
        &self,
        layout: &crate::layout::FrameLayout,
        style: &crate::card::CardStyle,
        size: (f32, f32),
    ) -> Option<crate::overlay::Overlay> {
        use crate::overlay;
        Some(match self.dialog? {
            Dialog::Permission(modal) => overlay::permission_modal(modal, layout, size),
            Dialog::Recording(popup) => overlay::recording_popup(popup, layout, style, size),
            Dialog::Confirmation(modal) => overlay::history_confirmation_modal(modal, layout, size),
            Dialog::Palette(palette) => {
                overlay::command_palette(palette, layout, style, size, self.preedit)
            }
            Dialog::History(history) => {
                overlay::history_deletion(history, layout, style, size, self.preedit)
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
        now: std::time::Instant,
    ) {
        if !presented {
            return;
        }
        match self.dialog {
            Some(Dialog::Permission(modal)) => modal.acknowledge_if_readable(geometry, now),
            Some(Dialog::Recording(modal)) => modal.acknowledge_if_readable(geometry, gutter, now),
            Some(Dialog::Confirmation(modal)) => modal.acknowledge_if_readable(geometry, now),
            Some(Dialog::History(view)) => view.acknowledge_if_reviewable(geometry, now),
            Some(Dialog::Palette(_)) | None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use commands41::CommandEditorCursorStyle;
    use terminal41::terminal_snapshot_buffer;
    use terminal41::test_support::TestTerm;

    use super::*;

    #[test]
    fn dialogs_and_menus_resolve_completion_and_tooltips_together() {
        let mut term = TestTerm::new_80x24();
        let (_, mut snapshots) = terminal_snapshot_buffer(&mut term.inner);
        let snap = snapshots.read();
        let pointer = Some((32.0, 74.0));
        let mut overlays = Overlays {
            image_hover_pointer: pointer,
            history_deletion: Some(HistoryDeletionView::new("find".into(), [].into())),
            recording_popup: Some(RecordingPopup::new(vec!["Save recording?".into()])),
            ..Overlays::default()
        };
        let gutter = GutterPopup {
            tab_id: crate::TabId(1),
            prompt: terminal41::prompt::PromptRef {
                rendered_row: 0,
                active_abs_row: Some(0),
            },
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

        overlays.recording_popup = None;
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
    fn failed_presentation_does_not_acknowledge_the_winning_modal() {
        let mut overlays = Overlays {
            permission_modal: Some(crate::PermissionModal::new("Access clipboard?".into())),
            recording_popup: Some(RecordingPopup::new(vec!["Save recording?".into()])),
            history_confirmation: Some(HistoryConfirmationModal::new(
                "Close?".into(),
                "Close the session".into(),
            )),
            toast: Some(Toast {
                text: "Toast".into(),
            }),
            image_hover_pointer: Some((30.0, 30.0)),
            preedit: Some(PreeditState {
                text: "composition".into(),
                ..PreeditState::default()
            }),
            ..Overlays::default()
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
        assert!(
            !overlays
                .permission_modal
                .as_ref()
                .unwrap()
                .approval_ready(geometry, later)
        );
        resolved.acknowledge_presentation(true, geometry, 0.0, now);
        assert!(
            overlays
                .permission_modal
                .as_ref()
                .unwrap()
                .approval_ready(geometry, later)
        );
        assert!(
            !overlays
                .recording_popup
                .as_ref()
                .unwrap()
                .was_presented_at(geometry, 0.0)
        );
        assert!(
            !overlays
                .history_confirmation
                .as_ref()
                .unwrap()
                .was_presented_at(geometry)
        );

        overlays.permission_modal = None;
        overlays
            .resolve()
            .acknowledge_presentation(true, geometry, 0.0, now);
        assert!(
            overlays
                .recording_popup
                .as_ref()
                .unwrap()
                .was_presented_at(geometry, 0.0)
        );
        assert!(
            !overlays
                .history_confirmation
                .as_ref()
                .unwrap()
                .was_presented_at(geometry)
        );
    }

    #[test]
    fn palette_takes_the_ime_anchor_while_history_review_waits() {
        let mut overlays = Overlays {
            command_palette: Some(CommandPaletteView {
                query: "Find".into(),
                labels: Vec::new(),
                selected: 0,
                show_cursor: true,
            }),
            history_deletion: Some(HistoryDeletionView::new(
                "find".into(),
                [HistoryDeletionRow::new("find .", "/tmp").into()].into(),
            )),
            toast: Some(Toast {
                text: "Toast".into(),
            }),
            ..Overlays::default()
        };
        let geometry = crate::card::ConsentGeometry {
            cell: (8.0, 16.0),
            surface: (800.0, 600.0),
            tab_bar_h: 16.0,
        };
        let now = Instant::now();
        let resolved = overlays.resolve();
        assert!(resolved.toast.is_some());
        let palette_anchor = Some((30.0, 20.0, 8.0, 16.0));
        let terminal_anchor = Some((0.0, 0.0, 8.0, 16.0));
        assert_eq!(
            resolved.ime_anchor(palette_anchor, terminal_anchor),
            palette_anchor
        );
        resolved.acknowledge_presentation(true, geometry, 0.0, now);
        assert!(
            !overlays
                .history_deletion
                .as_ref()
                .unwrap()
                .was_presented_at(geometry)
        );

        overlays.command_palette = None;
        overlays
            .resolve()
            .acknowledge_presentation(true, geometry, 0.0, now);
        assert!(
            overlays
                .history_deletion
                .as_ref()
                .unwrap()
                .was_presented_at(geometry)
        );
    }
}
