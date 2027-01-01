//! Terminal-emulation core for `term41`.
//!
//! This crate owns terminal state, parsing, screen buffers, host I/O protocol
//! helpers, selection/search state, inline image placement, and DEC/xterm
//! compatibility features. The application crate drives it by feeding PTY
//! bytes through [`TerminalProcessor`] and routing host-originated events
//! through [`HostInput`].

#[macro_use]
extern crate log;

mod activity;
mod apply;
mod charset;
mod client_view;
mod color;
mod conformance;
mod control;
mod cursor;
mod dcs;
mod dec;
mod dispatch;
mod drcs;
mod dynamic_color;
mod effects;
mod glyph;
mod graphics;
mod hex;
/// Host-bound reports and event encoders.
pub mod host;
#[cfg(feature = "native-session")]
mod host_command;
mod input_mirror;
/// Host clipboard helpers plus keyboard/mouse protocol state reexports.
pub mod io;
pub mod iterm_features;
mod locator;
mod metadata;
mod mode;
mod navigation;
mod offload;
mod osc;
mod pane;
mod pane_session;
mod parser;
mod processing;
/// Shell-integration prompt metadata helpers.
pub mod prompt;
mod protocol_state;
mod report;
#[cfg(feature = "native-session")]
mod runtime;
mod screen;
pub mod selection;
/// Runtime settings mutation helpers used by config reload and UI actions.
pub mod settings;
mod snapshot;
mod snapshot_dirty;
mod state;
#[doc(hidden)]
pub mod test_support;
#[cfg(feature = "native-session")]
mod thread;
/// Plain-text HTTP/HTTPS URL detection helpers.
pub mod url;
/// Read-only view/navigation helpers for renderer and UI code.
pub mod view;

use config41::ColorPalette;
use config41::CursorStyle;
use config41::EmojiCompatibilityMode;
use config41::FeaturePermissions;
use config41::TerminalLimits;
pub use vte_mode41::KeyboardModes;
pub use vte_mode41::KittyFlags;
pub use vte_mode41::KittyKeys;
pub use vte_mode41::LegacyKeys;
pub use vte_mode41::ModifyOtherKeys;
pub use vte_mode41::TextMode;

pub use crate::activity::ActivityState;
pub use crate::activity::TabActivity;
pub use crate::color::ColorSource;
pub use crate::conformance::C1Mode;
pub use crate::conformance::ConformanceLevel;
pub use crate::dec::color::ColorSpace as DecColorSpace;
pub use crate::dec::color::DecColorState;
pub use crate::dec::color::LookupTable as DecColorLookupTable;
pub use crate::dec::color::alternate_assignment_for_style as dec_alternate_assignment_for_style;
pub use crate::dec::color::assign_alternate_text_color as dec_assign_alternate_text_color;
pub(crate) use crate::dec::color::report_color_table;
pub use crate::dec::color::select_lookup_table as dec_select_lookup_table;
pub use crate::dec::color::state_from_palette as dec_color_state_from_palette;
pub use crate::dec::color::table_color as dec_table_color;
pub use crate::dec::udk::DecModifierKey;
pub use crate::dec::udk::LocalFunctionKeyControl;
pub use crate::dec::udk::ModifierKeyControl;
pub use crate::dynamic_color::BackgroundColor;
#[doc(hidden)]
pub use crate::dynamic_color::RuntimeColorOverrides;
pub use crate::effects::CommandFinished;
pub use crate::effects::ItermDownload;
pub use crate::effects::KittyFileDenials;
pub use crate::effects::MAX_PENDING_KITTY_FILE_REPLIES;
pub use crate::effects::MAX_PERMISSION_REQUESTS;
pub use crate::effects::TerminalEffects;
pub use crate::graphics::ItermCellFit;
pub use crate::graphics::KittyFilePolicyHandle;
pub use crate::graphics::KittyFileRequest;
pub use crate::graphics::PreparedKittyFile;
pub use crate::io::clipboard::ClipboardRequest;
pub use crate::io::keyboard::KittyKeyboardState;
pub use crate::io::mouse::MouseButton;
pub use crate::io::mouse::MouseEncoding;
pub use crate::io::mouse::MouseEventKind;
pub use crate::io::mouse::MouseModifiers;
pub use crate::io::mouse::MouseTracking;
pub use crate::metadata::CommandMeta;
pub use crate::metadata::CommandMetas;
pub use crate::metadata::ShellIntegrationPhase;
pub use crate::metadata::TerminalMetadata;
pub(crate) use crate::metadata::apply_status_display_mode;
pub use crate::metadata::single_line_display_text;
pub use crate::osc::notification::DesktopNotification;
pub use crate::osc::notification::NotificationBatch;
pub use crate::osc::notification::NotificationOptions;
pub use crate::osc::notification::NotificationSupport;
pub use crate::osc::notification::Occasion;
pub use crate::processing::HostInput;
pub use crate::processing::HostInputEffects;
pub use crate::processing::HostMouse;
pub use crate::processing::PasteMode;
pub use crate::processing::TerminalProcessor;
pub use crate::processing::apply_host_input;
pub use crate::processing::apply_host_input_to_pane;
pub use crate::processing::apply_host_input_to_session;
pub use crate::prompt::trust::ShellHistoryFile;
pub(crate) use crate::protocol_state::SYNCHRONIZED_UPDATE_TIMEOUT;
pub use crate::protocol_state::TerminalImageState;
pub use crate::protocol_state::TerminalModes;
pub use crate::protocol_state::TerminalProtocolState;
pub use crate::protocol_state::Vt52CursorAddr;
pub(crate) use crate::report::deccir_report;
pub(crate) use crate::report::dectabsr_report;
pub use crate::screen::Screen;
pub use crate::screen::StatusDisplayKind;
pub use crate::screen::grid::Viewport;
pub use crate::screen::hyperlink::HyperlinkRegistry;
pub use crate::screen::placement::ImageCellFit;
pub use crate::screen::placement::PlacedImage;
pub use crate::screen::placement::VisibleImage;
pub use crate::screen::placement::is_kitty_unicode_placeholder_cell;
pub use crate::screen::row::LineAttr;
pub use crate::text_size::AmbiguousWidth;
pub use crate::text_size::TextSize;
pub use crate::text_size::TextSlice;
pub use crate::text_size::chrome_grapheme_columns;
pub use crate::text_size::sized_grapheme_width;
pub use crate::text_size::terminal_grapheme_columns;
pub use crate::text_size::terminal_grapheme_columns_with_policy;
pub use crate::url::HoveredUrl;
pub use crate::url::HoveredUrlRow;
pub use crate::url::is_openable_url;

mod text_size;
pub use crate::client_view::ClientView;
#[cfg(feature = "native-session")]
pub use crate::host_command::CommitPasteError;
#[cfg(feature = "native-session")]
pub use crate::host_command::CommitPasteRequest;
#[cfg(feature = "native-session")]
pub use crate::host_command::CommitPasteResult;
#[cfg(feature = "native-session")]
pub use crate::host_command::EditorModeCheck;
#[cfg(feature = "native-session")]
pub use crate::host_command::EditorPasteWrite;
#[cfg(feature = "native-session")]
pub use crate::host_command::ExtendDragOutcome;
#[cfg(feature = "native-session")]
pub use crate::host_command::ExtendDragRequest;
#[cfg(feature = "native-session")]
pub use crate::host_command::GutterCommandBlock;
#[cfg(feature = "native-session")]
pub use crate::host_command::HostCommand;
#[cfg(feature = "native-session")]
pub use crate::host_command::HostCommandSlot;
#[cfg(feature = "native-session")]
pub use crate::host_command::HostReply;
#[cfg(feature = "native-session")]
pub use crate::host_command::HostReplyReceiver;
#[cfg(feature = "native-session")]
pub use crate::host_command::LiveSelectionCopy;
#[cfg(feature = "native-session")]
pub use crate::host_command::LiveSelectionRead;
#[cfg(feature = "native-session")]
pub use crate::host_command::LocalEchoOutcome;
#[cfg(feature = "native-session")]
pub use crate::host_command::LocalEchoRequest;
#[cfg(feature = "native-session")]
pub use crate::host_command::LocalEchoResult;
#[cfg(feature = "native-session")]
pub use crate::host_command::LocalEchoWrite;
#[cfg(feature = "native-session")]
pub use crate::host_command::LocatorInput;
#[cfg(feature = "native-session")]
pub use crate::host_command::LocatorInputResult;
#[cfg(feature = "native-session")]
pub use crate::host_command::OpenGutterPopupOutcome;
#[cfg(feature = "native-session")]
pub use crate::host_command::OpenGutterPopupRequest;
#[cfg(feature = "native-session")]
pub use crate::host_command::OwnedSearchAction;
#[cfg(feature = "native-session")]
pub use crate::host_command::PasteCommitPayload;
#[cfg(feature = "native-session")]
pub use crate::host_command::PasteSearchRequest;
#[cfg(feature = "native-session")]
pub use crate::host_command::PasteTargetCheck;
#[cfg(feature = "native-session")]
pub use crate::host_command::SelectionAutoscrollOutcome;
#[cfg(feature = "native-session")]
pub use crate::host_command::SelectionAutoscrollRequest;
#[cfg(feature = "native-session")]
pub use crate::host_command::SelectionCommand;
#[cfg(feature = "native-session")]
pub use crate::host_command::StartSelectionOutcome;
#[cfg(feature = "native-session")]
pub use crate::host_command::StartSelectionRequest;
#[cfg(feature = "native-session")]
pub use crate::host_command::apply_host_command_sync;
#[cfg(feature = "native-session")]
pub use crate::host_command::host_reply_channel;
pub use crate::input_mirror::InputMirror;
pub use crate::input_mirror::InputMirrorPublisher;
pub use crate::input_mirror::InputMirrorReader;
pub use crate::input_mirror::LocatorFilterMirror;
pub use crate::input_mirror::LocatorMirror;
pub use crate::input_mirror::PromptInputMirror;
pub use crate::input_mirror::UdkMirror;
pub use crate::input_mirror::input_mirror_channel;
pub use crate::pane::GlyphCoverage;
pub use crate::pane::GridMetricsStamp;
pub use crate::pane::PaneCore;
pub use crate::pane::PaneMut;
pub use crate::pane_session::PaneSession;
pub use crate::pane_session::ViewId;
pub use crate::prompt::trust::FishAbbreviationHint;
pub use crate::screen::row::CellMeta;
pub use crate::screen::row::Row;
pub use crate::selection::SearchMode;
pub use crate::selection::SearchResults;
pub use crate::snapshot::HostMouseRowMap;
pub use crate::snapshot::RowSnapshot;
pub use crate::snapshot::SearchSnapshot;
pub use crate::snapshot::TermSnapshot;
pub use crate::snapshot::TermSnapshotInput;
pub use crate::snapshot::TermSnapshotOutput;
pub use crate::snapshot::TermSnapshotPublisher;
pub use crate::snapshot::publish_terminal_snapshot;
pub use crate::snapshot::snapshot_at;
pub use crate::snapshot::snapshot_sticky_prompt;
pub use crate::snapshot::snapshot_terminal;
pub use crate::snapshot::sticky_prompt_for_snapshot;
pub use crate::snapshot::sticky_prompt_for_view_snapshot;
pub use crate::snapshot::terminal_snapshot_buffer;
pub use crate::state::Terminal;
#[cfg(feature = "native-session")]
pub use crate::thread::TerminalOutputEnd;
#[cfg(feature = "native-session")]
pub use crate::thread::TerminalTaskSpec;
#[cfg(feature = "native-session")]
pub use crate::thread::TerminalThread;

#[cfg(test)]
mod terminal_effects_tests {
    use crate::CommandFinished;
    use crate::ShellIntegrationPhase;
    use crate::test_support::TestTerm;

    #[test]
    fn app_cursor_mode_marks_input_context_changed() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b[?1h");

        assert!(term.pane.active.app_cursor_keys);
        assert!(term.effects.input_context_changed);
    }

    #[test]
    fn alt_screen_mode_marks_input_context_changed() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b[?1049h");

        assert!(term.on_alt_screen());
        assert!(term.effects.input_context_changed);
    }

    #[test]
    fn shell_phase_marks_input_context_changed() {
        let mut term = TestTerm::new_80x24();

        term.process(b"\x1b]133;B\x07");

        assert_eq!(
            term.pane.metadata.shell_integration_phase,
            ShellIntegrationPhase::Command
        );
        assert!(term.effects.input_context_changed);
    }

    #[test]
    fn working_directory_marks_input_context_changed_without_a_new_prompt() {
        let mut term = TestTerm::new_80x24();
        #[cfg(unix)]
        let report = b"\x1b]1337;CurrentDir=/tmp/completion\x07";
        #[cfg(windows)]
        let report = b"\x1b]1337;CurrentDir=C:\\completion\x07";

        term.process(report);
        assert!(term.effects.input_context_changed);
        assert!(term.pane.metadata.current_directory.is_some());
        term.effects.input_context_changed = false;
        term.process(report);
        assert!(!term.effects.input_context_changed);
    }

    #[test]
    fn command_hooks_keep_reporting_when_the_prompt_wrapper_is_missing() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        for exit in [0, 3, 7] {
            term.process(
                format!("\x1b]133;C;term41=local\x07out\x1b]133;D;{exit};term41=local\x07")
                    .as_bytes(),
            );
            assert_eq!(
                term.effects.command_finished.take(),
                Some(CommandFinished {
                    exit_status: exit,
                    command: None,
                })
            );
        }
    }

    #[test]
    fn only_a_hook_completion_during_output_reports_an_exit() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]133;D;0;term41=local\x07");
        assert_eq!(term.effects.command_finished, None);
        for end in [
            "133;D;0",
            "133;D;0;term41=other",
            "633;D;0;term41=local",
            "133;D;bad;term41=local",
        ] {
            term.process(format!("\x1b]133;C\x07\x1b]{end}\x07").as_bytes());
            assert_eq!(term.effects.command_finished, None);
        }
        term.process(
            b"\x1b]133;C;term41=local\x07output\x1b]133;D;7;term41=local\x07\x1b]133;A\x07",
        );
        assert_eq!(
            term.effects.command_finished.take(),
            Some(CommandFinished {
                exit_status: 7,
                command: None,
            })
        );
        term.process(b"\x1b]133;D;7;term41=local\x07");
        assert_eq!(term.effects.command_finished, None);
    }

    #[test]
    fn existing_prompt_markers_coexist_with_authenticated_hooks() {
        for start in [
            b"\x1b]133;A;term41=local;bash=1\x07".as_slice(),
            b"\x1b]133;A;term41=local;zsh=1\x07",
        ] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("local"));
            term.process(b"prior output\r\n\x1b]133;H;term41=local;disabled\x07");
            term.process(start);
            term.process(start);
            term.process(b"header\r\n\x1b]133;A\x07p> \x1b]133;B;aid=example\x1b\\");
            assert_eq!(
                term.pane.metadata.shell_integration_phase,
                ShellIntegrationPhase::Prompt
            );
            assert!(!term.trusted_shell_prompt());
            assert_eq!(term.pane.active.archive.blocks().len(), 1);
            assert!(
                term.pane.active.grid.rows[0]
                    .cells
                    .concat()
                    .starts_with("header")
            );

            term.process(b"\x1b]133;B;term41=local\x07");
            assert!(term.trusted_shell_prompt());
            assert!(crate::view::shell_prompt_is_empty(&term));
            assert_eq!(
                term.shell_prompt_history_file(),
                Some(&crate::ShellHistoryFile::Disabled)
            );
            assert_eq!(
                term.pane.active.grid.rows[1].marks.command_start_col,
                Some(3)
            );

            term.process(b"\x1b]133;C\x07\x1b]133;D;7\x07");
            assert!(!term.trusted_shell_prompt());
            assert_eq!(term.pane.active.grid.rows[0].marks.exit_status, Some(7));
        }
    }

    #[test]
    fn standard_prompt_markers_without_a_matching_token_stay_untrusted() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b]133;A;term41=wrong;zsh=1\x07p> \x1b]133;B\x07");
        assert_eq!(
            term.pane.metadata.shell_integration_phase,
            ShellIntegrationPhase::Command
        );
        assert_eq!(
            term.pane.active.grid.rows[0].marks.command_start_col,
            Some(3)
        );
        assert!(!term.trusted_shell_prompt());
        assert!(!term.has_seen_authenticated_shell_prompt());
    }

    #[test]
    fn redrawing_existing_markers_keeps_the_authenticated_prompt_id() {
        for shell in ["bash", "zsh"] {
            let mut term = TestTerm::new_80x24();
            term.set_shell_prompt_token(Some("local"));
            let prompt = format!(
                "\x1b]133;A;term41=local;{shell}=1\x07\x1b]133;A\x07p> \
                 \x1b]133;B\x07\x1b]133;B;term41=local\x07"
            );
            term.process(prompt.as_bytes());
            let id = term.shell_prompt_id().unwrap();
            term.process(b"\r\x1b[2K");
            term.process(prompt.as_bytes());
            assert_eq!(term.shell_prompt_id(), Some(id));
            assert!(crate::view::shell_prompt_is_empty(&term));
        }
    }

    #[test]
    fn powershell_clear_screen_requires_authentication_and_preserves_prompt_identity() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        let redraw = b"\x1b[2J\x1b[?25l\x1b[1;1H\x1b]133;H;term41=local;disabled\x07\
                       \x1b]133;A;term41=local;powershell=1\x07PS> ";
        let end = b"\x1b]133;B;term41=local\x07";
        term.process(redraw);
        term.process(end);
        let id = term.shell_prompt_id().unwrap();
        term.process(b"draft");

        term.process(redraw);
        assert_eq!(term.shell_prompt_id(), None);
        assert_eq!(term.shell_prompt_awaiting_execution(), Some(id));
        term.process(end);
        term.process(b"draft");
        assert_eq!(term.shell_prompt_id(), Some(id));
        assert!(!crate::view::shell_prompt_is_empty(&term));
        assert_eq!(
            term.shell_prompt_history_file(),
            Some(&crate::ShellHistoryFile::Disabled)
        );
        term.process(
            b"\r\n\x1b]133;C;term41=local;powershell-history-unknown\x07\x1b]133;D;23\x07",
        );
        assert_eq!(term.last_executed_shell_prompt(), Some(id));
        assert!(!term.shell_prompt_allows_history(id));
        assert!(
            term.pane
                .active
                .grid
                .rows
                .iter()
                .any(|row| row.marks.exit_status == Some(23))
        );

        let next = b"\x1b]133;A;term41=local;powershell=2\x07PS> ";
        term.process(next);
        term.process(end);
        assert!(term.shell_prompt_id().is_some_and(|next| next != id));

        term.process(b"\x1b[2J\x1b[1;1H");
        term.process(next);
        term.process(b"\x1b]133;B;term41=wrong\x07");
        assert_eq!(term.shell_prompt_id(), None);
        assert_eq!(term.shell_prompt_awaiting_execution(), None);
    }

    #[test]
    fn replacing_a_right_prompt_notifies_input_when_its_range_disappears() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(
            b"\x1b]133;A\x07p> \x1b]133;B;term41=local\x07\x1b[1;71H\
                       \x1b]133;R;start;term41=local\x07clock\x1b]133;R;end;term41=local\x07",
        );

        term.effects.input_context_changed = false;
        term.process(b"\x1b]133;R;start;term41=local\x07\r\n\x1b]133;R;end;term41=local\x07");
        assert!(term.effects.input_context_changed);
        assert!(term.trusted_shell_prompt());
        assert!(term.pane.metadata.right_prompt.bounds().is_none());
    }
}

#[cfg(test)]
mod command_block_tests {
    use crate::test_support::TestTerm;

    fn row_text(row: &crate::Row) -> String {
        row.cells.concat()
    }

    #[test]
    fn osc_133_prompt_start_moves_previous_grid_into_own_block() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);

        term.process(b"old");
        term.process(b"\x1b]133;A\x07$ ");

        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert!(row_text(&term.pane.active.archive.blocks()[0].grid.rows[0]).starts_with("old"));
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("$ "));
    }

    #[test]
    fn primary_ed_2_clears_only_active_block_and_ed_3_drops_completed_blocks() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);

        term.process(b"old");
        term.process(b"\x1b]133;A\x07$ prompt");
        term.process(b"\x1b[2J");

        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert!(row_text(&term.pane.active.archive.blocks()[0].grid.rows[0]).starts_with("old"));
        assert!(row_text(&term.pane.active.grid.rows[0]).trim().is_empty());

        term.process(b"\x1b[3J");

        assert!(term.pane.active.archive.blocks().is_empty());
    }

    #[test]
    fn alt_screen_ignores_command_block_splitting() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);

        term.process(b"\x1b[?1049h");
        term.process(b"alt");
        term.process(b"\x1b]133;A\x07");

        assert!(term.pane.active.archive.blocks().is_empty());
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("alt"));
    }

    #[test]
    fn prompt_restart_reuses_prompt_only_block() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);

        term.process(b"\x1b]133;A\x07");
        term.process(b"\x1b]133;A\x07$ ");

        assert!(term.pane.active.archive.blocks().is_empty());
        assert!(term.pane.active.grid.rows[0].marks.prompt_start);
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("$ "));
    }

    #[test]
    fn prompt_start_drops_empty_block_without_prompt_metadata() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);

        term.process(b"old");
        term.process(b"\x1b]133;A\x07$ ");
        term.process(b"\x1b]133;A\x07");

        assert_eq!(term.pane.active.archive.blocks().len(), 2);
        assert!(row_text(&term.pane.active.archive.blocks()[0].grid.rows[0]).starts_with("old"));
        assert!(row_text(&term.pane.active.archive.blocks()[1].grid.rows[0]).starts_with("$ "));
        assert!(term.pane.active.grid.rows[0].marks.prompt_start);
    }

    #[test]
    fn prompt_redraw_drops_stale_wrapped_command_tail_after_line_clear() {
        let mut term = TestTerm::new(8, 6, 100, 16, 8);

        term.process(b"\x1b]133;A\x07$ old\x1b]133;B\x07");
        term.process(b"\r\n\x1b]133;C\x07out\x1b]133;D;0\x07");
        term.process(b"\r\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        term.process(b"\x1b[1;8H\x1b[1K");
        term.process(b"\r\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        term.process(b"\r\n\x1b]133;C\x07running");

        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert!(row_text(&term.pane.active.archive.blocks()[0].grid.rows[0]).starts_with("$ old"));
        assert!(
            row_text(&term.pane.active.grid.rows[0]).starts_with("$ abc"),
            "{}",
            row_text(&term.pane.active.grid.rows[0])
        );
        assert!(
            row_text(&term.pane.active.grid.rows[1]).starts_with("ghijk"),
            "{}",
            row_text(&term.pane.active.grid.rows[1])
        );
    }

    #[test]
    fn prompt_redraw_drops_unfinished_wrapped_command_block() {
        let mut term = TestTerm::new(8, 6, 100, 16, 8);

        term.process(b"\x1b]133;A\x07$ old\x1b]133;B\x07");
        term.process(b"\r\n\x1b]133;C\x07out\x1b]133;D;0\x07");
        term.process(b"\r\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        term.process(b"\r\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        term.process(b"\r\n\x1b]133;C\x07running");

        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert!(row_text(&term.pane.active.archive.blocks()[0].grid.rows[0]).starts_with("$ old"));
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("$ abc"));
        assert!(row_text(&term.pane.active.grid.rows[1]).starts_with("ghijk"));
    }

    #[test]
    fn prompt_only_redraw_preserves_echoed_command_cells() {
        let mut term = TestTerm::new(40, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07cd Documents/Projects");
        // Readline reprints PS1, then skips command cells it already painted.
        term.process(b"\r\x1b]133;A\x07$ \x1b]133;B\x07\x1b[21C");
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("$ cd Documents/Projects"));
        assert!(term.pane.active.archive.blocks().is_empty());

        term.process(b"\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        assert!(
            row_text(&term.pane.active.archive.blocks()[0].grid.rows[0])
                .starts_with("$ cd Documents/Projects")
        );
    }

    #[test]
    fn prompt_only_redraw_preserves_wrapped_command_cells() {
        let mut term = TestTerm::new(8, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07abcdefghijk");
        term.process(b"\r\x1b[A\x1b]133;A\x07$ \x1b]133;B\x07\x1b[B\r\x1b[5C");
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("$ abcdef"));
        assert!(row_text(&term.pane.active.grid.rows[1]).starts_with("ghijk"));
        assert_eq!(term.cursor(), (1, 5));
        assert!(term.pane.active.archive.blocks().is_empty());
    }

    #[test]
    fn multiline_prompt_redraw_preserves_command_cells() {
        let mut term = TestTerm::new(40, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x07header\r\n$ \x1b]133;B\x07cd /tmp");
        term.process(b"\r\x1b[A\x1b]133;A\x07header\r\n$ \x1b]133;B\x07\x1b[7C");
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("header"));
        assert!(row_text(&term.pane.active.grid.rows[1]).starts_with("$ cd /tmp"));
        assert_eq!(term.cursor(), (1, 9));
        assert!(term.pane.active.archive.blocks().is_empty());
    }

    #[test]
    fn prompt_restart_preserves_finished_empty_command_block() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);

        term.process(b"\x1b]133;A\x07");
        term.process(b"\x1b]133;B\x07");
        term.process(b"\x1b]133;C\x07");
        term.process(b"\x1b]133;D;130\x07");
        term.process(b"\x1b]133;A\x07$ ");

        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert_eq!(
            term.pane.active.archive.blocks()[0].grid.rows[0]
                .marks
                .exit_status,
            Some(130)
        );
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("$ "));
    }

    #[test]
    fn csi_edit_after_cursor_position_expands_active_block_grid() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);

        term.process(b"\x1b]133;A\x07");
        term.process(b"\x1b[4;1H\x1b[Kx");

        assert!(term.pane.active.grid.rows.len() >= 4);
        assert!(row_text(&term.pane.active.grid.rows[3]).starts_with("x"));
    }

    #[test]
    fn cpr_can_restore_the_cursor_in_a_bottom_aligned_active_block() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);

        term.process(b"old");
        term.process(b"\x1b]133;A\x07$ ");
        term.process(b"\x1b[6n");

        let mut reported = term.take_pending_output();
        assert_eq!(reported, b"\x1b[1;3R");
        *reported.last_mut().unwrap() = b'H';
        term.process(b"\x1b[4;1H");
        term.process(&reported);
        term.process(b"X");
        assert!(row_text(&term.pane.active.grid.rows[0]).starts_with("$ X"));
    }

    #[test]
    fn cpr_reports_unshifted_cursor_before_command_block_rendering() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);

        term.process(b"\x1b[2;3H");
        term.process(b"\x1b[6n");

        assert_eq!(term.take_pending_output(), b"\x1b[2;3R");
    }

    #[test]
    fn private_cpr_reports_active_block_grid_coordinates() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);

        term.process(b"old");
        term.process(b"\x1b]133;A\x07$ ");
        term.process(b"\x1b[?6n");

        assert_eq!(term.take_pending_output(), b"\x1b[?1;3;1R");
    }

    #[test]
    fn cpr_keeps_alt_screen_cursor_row_unshifted() {
        let mut term = TestTerm::new(10, 5, 100, 16, 8);

        term.process(b"\x1b[?1049h");
        term.process(b"\x1b[6n");

        assert_eq!(term.take_pending_output(), b"\x1b[1;1R");
    }

    #[test]
    fn resize_preserves_completed_command_blocks() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);

        term.process(b"\x1b]133;A\x07$ one\x1b]133;B\x07");
        term.process(b"\r\n\x1b]133;C\x07output");
        term.process(b"\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ two\x1b]133;B\x07");

        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        term.resize(6, 6);

        assert_eq!(term.pane.active.archive.blocks().len(), 1);
        assert!(row_text(&term.pane.active.archive.blocks()[0].grid.rows[0]).starts_with("$ one"));
    }

    #[test]
    fn resize_taller_keeps_completed_command_blocks_visible() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);

        term.process(b"\x1b]133;A\x07$ one\x1b]133;B\x07");
        term.process(b"\r\n\x1b]133;C\x07output");
        term.process(b"\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ two\x1b]133;B\x07");
        term.resize(10, 10);

        let (mut publisher, mut output) = crate::terminal_snapshot_buffer(&mut term.inner);
        crate::publish_terminal_snapshot(&mut term.inner, &mut publisher);
        output.update();
        let snap = output.read();
        let text = snap
            .rows
            .iter()
            .map(|row| row.cells.concat())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains("$ one"));
        assert!(text.contains("output"));
        assert!(text.contains("$ two"));
    }

    #[test]
    fn resize_wider_reflows_completed_command_block_wraps() {
        let mut term = TestTerm::new(6, 4, 100, 16, 8);

        term.process(b"\x1b]133;A\x07$ x\x1b]133;B\x07");
        term.process(b"\r\n\x1b]133;C\x07abcdefghi");
        term.process(b"\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ y\x1b]133;B\x07");
        term.resize(12, 4);

        let block = &term.pane.active.archive.blocks()[0];
        assert!(block.grid.rows.iter().all(|row| row.len() == 12));
        assert!(
            block
                .grid
                .rows
                .iter()
                .any(|row| row_text(row).starts_with("abcdefghi"))
        );
    }

    #[test]
    fn resize_narrower_reflows_completed_command_block_wraps() {
        let mut term = TestTerm::new(12, 4, 100, 16, 8);

        term.process(b"\x1b]133;A\x07$ x\x1b]133;B\x07");
        term.process(b"\r\n\x1b]133;C\x07abcdefghi");
        term.process(b"\x1b]133;D;0\x07");
        term.process(b"\x1b]133;A\x07$ y\x1b]133;B\x07");
        term.resize(6, 4);

        let block_text = term.pane.active.archive.blocks()[0]
            .grid
            .rows
            .iter()
            .map(row_text)
            .collect::<Vec<_>>();

        assert!(block_text.iter().any(|row| row.starts_with("abcdef")));
        assert!(block_text.iter().any(|row| row.starts_with("ghi")));
    }
}

#[cfg(test)]
mod emoji_compatibility_tests {
    use super::*;
    use crate::test_support::TestTerm;

    const BASH_ZWJ_EMOJI: &str = "👩🏼\u{200D}❤\u{FE0F}\u{200D}💋\u{200D}👩🏽";

    #[test]
    fn grapheme_negotiation_overrides_legacy_emoji_until_reset() {
        let mut term = TestTerm::new_80x24();
        term.pane.emoji_compatibility_mode = EmojiCompatibilityMode::On;
        term.process(b"\x1b[?2027$p\x1b[?2027h\x1b[?2027$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?2027;2$y\x1b[?2027;1$y");

        for byte in BASH_ZWJ_EMOJI.bytes() {
            term.process(&[byte]);
        }
        term.process(b"\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[1;3R");
        assert_eq!(term.visible_row(0).cells[0], BASH_ZWJ_EMOJI);
        assert!(term.visible_row(0).cells[1].is_empty());

        term.process(b"\r\x1b[?2027l\x1b[?2027$p");
        term.process(BASH_ZWJ_EMOJI.as_bytes());
        term.process(b"\x1b[6n");
        assert_eq!(term.take_pending_output(), b"\x1b[?2027;2$y\x1b[1;12R");

        term.process(b"\x1b[?2027h");
        for (reset, expect) in [
            (b"\x1b[!p".as_slice(), b"\x1b[?2027;1$y"),
            (b"\x1bc".as_slice(), b"\x1b[?2027;2$y"),
        ] {
            term.process(reset);
            term.process(b"\x1b[?2027$p");
            assert_eq!(term.take_pending_output(), expect);
        }
    }

    #[test]
    fn grapheme_overwrites_use_the_existing_column_span_after_mode_changes() {
        let mut term = TestTerm::new_80x24();
        term.process("·X\x1b[?2027hＭY".as_bytes());
        assert_eq!(term.cursor_col(), 5);
        assert!(term.visible_row(0).cells[3].is_empty());

        term.process(b"\rZ\x1b[?2027l\x1b[4GQ");
        assert_eq!(term.row_text(0).trim_end(), "ZX QY");
        assert_eq!(term.visible_row(0).cells[2], " ");
    }

    #[test]
    fn insert_mode_wrap_preserves_the_preceding_row() {
        let mut term = TestTerm::new(4, 2, 100, 16, 8);
        term.process(b"\x1b[4hABCDWXYZ!");
        assert_eq!(term.row_text(0), "WXYZ");
        assert_eq!(term.row_text(1), "!   ");
    }

    #[test]
    fn flag_graphemes_reserve_two_cells_in_whole_or_split_input() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            for chunk_size in [1, 4, usize::MAX] {
                let mut term = TestTerm::new_80x24();
                term.process(mode);
                for chunk in "🇺🇸\u{0301}🇯🇵🇨X".as_bytes().chunks(chunk_size) {
                    term.process(chunk);
                }

                let cells = &term.visible_row(0).cells;
                assert_eq!(cells[0], "🇺🇸\u{0301}");
                assert!(cells[1].is_empty());
                assert_eq!(cells[2], "🇯🇵");
                assert!(cells[3].is_empty());
                assert_eq!(cells[4], "🇨");
                assert_eq!(cells[5], "X");
                term.process(b"\x1b[6n");
                assert_eq!(term.take_pending_output(), b"\x1b[1;7R");

                term.process(b"\x1b[2GQ");
                assert_eq!(term.visible_row(0).cells[0], " ");
                assert_eq!(term.visible_row(0).cells[1], "Q");
                assert_eq!(term.visible_row(0).cells[2], "🇯🇵");
            }
        }
    }

    #[test]
    fn default_emoji_presentation_reserves_a_continuation_across_chunks() {
        use unicode_width::UnicodeWidthStr;

        for (base, suffix, width) in [
            ("❤", "\u{FE0F}", 2),
            ("1", "\u{FE0F}", 2),
            ("1", "\u{FE0F}\u{20E3}", 2),
            ("1", "\u{20E3}", 1),
            ("A", "\u{FE0F}", 1),
            ("❤", "\u{FE0E}", 1),
        ] {
            let cluster = format!("{base}{suffix}");
            assert_eq!(base.width(), 1);
            assert_eq!(cluster.width(), width);
            let text = format!("{cluster}X");
            for split in 0..=text.len() {
                let mut term = TestTerm::new_80x24();
                term.process(&text.as_bytes()[..split]);
                term.process(&text.as_bytes()[split..]);

                let cells = &term.visible_row(0).cells;
                assert_eq!(cells[0], cluster);
                if width == 2 {
                    assert!(cells[1].is_empty());
                }
                assert_eq!(cells[width], "X");
                term.process(b"\x1b[6n");
                assert_eq!(
                    term.take_pending_output(),
                    format!("\x1b[1;{}R", width + 2).as_bytes()
                );
            }
        }
    }

    #[test]
    fn legacy_emoji_presentation_keeps_a_narrow_base_narrow() {
        for (mode, prefix) in [
            (EmojiCompatibilityMode::On, b"".as_slice()),
            (
                EmojiCompatibilityMode::Auto,
                b"\x1b]133;A\x07\x1b]133;B\x07",
            ),
        ] {
            let mut term = TestTerm::new_80x24();
            term.pane.emoji_compatibility_mode = mode;
            term.process(prefix);
            term.process("❤\u{FE0F}1\u{FE0F}\u{20E3}X".as_bytes());

            let cells = &term.visible_row(0).cells;
            assert_eq!(cells[0], "❤");
            assert_eq!(cells[1], "1\u{20E3}");
            assert_eq!(cells[2], "X");
            assert_eq!(term.cursor_col(), 3);
        }
    }

    #[test]
    fn default_emoji_presentation_wraps_as_a_unit_and_defers_wrap_when_it_fits() {
        let text = "abc❤\u{FE0F}1\u{FE0F}\u{20E3}";
        for chunk_size in [1, "abc❤".len(), usize::MAX] {
            let mut term = TestTerm::new(4, 3, 100, 16, 8);
            for chunk in text.as_bytes().chunks(chunk_size) {
                term.process(chunk);
            }
            assert_eq!(term.row_text(0), "abc ");
            assert_eq!(term.visible_row(0).wrap_end, Some(3));
            assert_eq!(term.cursor(), (1, 4));
            let cells = &term.visible_row(1).cells;
            assert_eq!(cells[0], "❤\u{FE0F}");
            assert!(cells[1].is_empty());
            assert_eq!(cells[2], "1\u{FE0F}\u{20E3}");
            assert!(cells[3].is_empty());

            term.process(b"X");
            assert_eq!(term.cursor(), (2, 1));
            assert_eq!(term.visible_row(2).cells[0], "X");
        }
    }

    #[test]
    fn default_emoji_presentation_at_a_nonwrapping_edge_keeps_its_cell() {
        let mut term = TestTerm::new(4, 3, 100, 16, 8);
        term.process("\x1b[?7labc❤\u{FE0F}".as_bytes());
        assert_eq!(term.cursor(), (0, 4));
        assert_eq!(term.visible_row(0).cells[3], "❤\u{FE0F}");
        assert!(!term.visible_row(0).wrapped);
        term.process(b"X");
        assert_eq!(term.row_text(0), "abcX");
    }

    #[test]
    fn default_emoji_presentation_expands_after_a_one_column_resize() {
        let mut term = TestTerm::new(1, 3, 100, 16, 8);
        term.process("❤\u{FE0F}".as_bytes());
        assert_eq!(term.cursor(), (0, 1));
        assert_eq!(term.visible_row(0).cells[0], "❤\u{FE0F}");
        term.resize(4, 3);
        assert_eq!(term.cursor(), (0, 2));
        assert_eq!(term.visible_row(0).cells[0], "❤\u{FE0F}");
        assert!(term.visible_row(0).cells[1].is_empty());
    }

    #[test]
    fn default_emoji_presentation_uses_wide_overwrite_boundaries() {
        let mut term = TestTerm::new_80x24();
        term.process("A好B\r\x1b[31m❤\x1b[32m\u{FE0F}".as_bytes());
        let row = term.visible_row(0);
        assert_eq!(row.cells[0], "❤\u{FE0F}");
        assert!(row.cells[1].is_empty());
        assert_eq!(row.cells[2], " ");
        assert_eq!(row.cells[3], "B");
        assert_eq!(row.meta[0].fg, row.meta[1].fg);
        assert_ne!(row.meta[0].fg, term.pane.active.pen.fg);
        assert_eq!(term.cursor_col(), 2);

        term.process(b"\x1b[2GQ");
        assert_eq!(term.row_text(0).trim_end(), " Q B");
    }

    #[test]
    fn default_emoji_presentation_inserts_only_the_extra_column() {
        let mut term = TestTerm::new_80x24();
        term.process("ABC\r\x1b[4h❤\u{FE0F}X".as_bytes());
        let cells = &term.visible_row(0).cells;
        assert_eq!(cells[0], "❤\u{FE0F}");
        assert!(cells[1].is_empty());
        assert_eq!(cells[2], "X");
        assert_eq!(term.row_text(0).trim_end(), "❤\u{FE0F}XABC");
        assert_eq!(term.cursor_col(), 3);
    }

    #[test]
    fn default_emoji_presentation_keeps_the_status_line_continuation() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b[2$~\x1b[1$}1\u{FE0F}\u{20E3}X".as_bytes());
        let status = term.pane.active.status_line.as_ref().unwrap();
        assert_eq!(status.row.cells[0], "1\u{FE0F}\u{20E3}");
        assert!(status.row.cells[1].is_empty());
        assert_eq!(status.row.cells[2], "X");
        assert_eq!(status.cursor.col, 3);
    }

    #[test]
    fn legacy_status_line_repeats_the_printed_span() {
        let mut term = TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.compatibility.emoji = EmojiCompatibilityMode::Legacy;
        term.apply_settings((&config).into());
        term.process("\x1b[2$~\x1b[1$}\u{2764}\u{FE0F}\x1b[b\u{1F1FA}\x1b[b".as_bytes());
        let status = term.pane.active.status_line.as_ref().unwrap();
        assert_eq!(status.cursor.col, 6);
        assert_eq!(status.row.cells[1], "\u{2764}\u{FE0F}");
        assert_eq!(status.row.cells[4], "\u{1F1FA}");
        assert_eq!(
            term.cycle_emoji_compatibility_mode(),
            EmojiCompatibilityMode::Auto
        );
    }

    #[test]
    fn legacy_scalar_widths_yield_to_negotiated_graphemes() {
        for (emoji, column) in [
            ("\u{1f1fa}\u{1f1f8}", 7),
            ("\u{1f469}\u{200d}\u{1f4bb}", 7),
            ("\u{1f44d}\u{1f3fd}", 7),
            ("\u{2764}\u{fe0f}", 4),
        ] {
            let mut term = TestTerm::new_80x24();
            term.pane.emoji_compatibility_mode = EmojiCompatibilityMode::Legacy;
            for byte in format!("a{emoji}z\x1b[6n\r\n\x1b[?2027ha{emoji}z\x1b[6n").bytes() {
                term.process(&[byte]);
            }
            assert_eq!(term.row_text(0).trim_end(), format!("a{emoji}z"));
            assert_eq!(
                term.take_pending_output(),
                format!("\x1b[1;{column}R\x1b[2;5R").as_bytes()
            );
        }
    }

    #[test]
    fn legacy_emoji_compatibility_keeps_regional_indicators_separate() {
        let mut term = TestTerm::new_80x24();
        term.pane.emoji_compatibility_mode = EmojiCompatibilityMode::On;
        term.process("🇺🇸X".as_bytes());

        let cells = &term.visible_row(0).cells;
        assert_eq!(cells[0], "🇺");
        assert_eq!(cells[1], "🇸");
        assert_eq!(cells[2], "X");
        assert_eq!(term.cursor(), (0, 3));
    }

    #[test]
    fn flag_grapheme_wraps_as_a_unit_and_defers_wrap_when_it_fits() {
        for mode in [b"".as_slice(), b"\x1b[?2027h"] {
            let mut term = TestTerm::new(4, 3, 100, 16, 8);
            term.process(mode);
            term.process("abc🇺".as_bytes());
            assert_eq!(term.cursor(), (0, 4));
            term.process("🇸".as_bytes());
            assert_eq!(term.cursor(), (1, 2));
            assert_eq!(term.row_text(0), "abc ");
            assert_eq!(term.visible_row(0).wrap_end, Some(3));
            assert_eq!(term.visible_row(1).cells[0], "🇺🇸");
            assert!(term.visible_row(1).cells[1].is_empty());

            term.process("🇯🇵".as_bytes());
            assert_eq!(term.cursor(), (1, 4));
            assert_eq!(term.visible_row(1).cells[2], "🇯🇵");
            assert!(term.visible_row(1).cells[3].is_empty());
            term.process(b"X");
            assert_eq!(term.cursor(), (2, 1));
            assert_eq!(term.visible_row(2).cells[0], "X");
        }
    }

    #[test]
    fn grapheme_width_growth_wraps_the_complete_cluster() {
        let mut term = TestTerm::new(4, 3, 100, 16, 8);
        term.process(b"\x1b[?2027habc1");
        term.process("\u{FE0F}\u{20E3}".as_bytes());
        assert_eq!(term.cursor(), (1, 2));
        assert_eq!(term.row_text(0), "abc ");
        assert_eq!(term.visible_row(1).cells[0], "1\u{FE0F}\u{20E3}");
        assert!(term.visible_row(1).cells[1].is_empty());
        term.resize(8, 3);
        assert_eq!(term.row_text(0).trim_end(), "abc1\u{FE0F}\u{20E3}");
    }

    #[test]
    fn grapheme_mode_applies_to_printing_and_repeat_on_the_status_line() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b[2$~\x1b[1$}\x1b[?2027hＭ\x1b[b".as_bytes());

        let status = term.pane.active.status_line.as_ref().unwrap();
        assert_eq!(status.cursor.col, 4);
        assert_eq!(status.row.cells[0], "Ｍ");
        assert!(status.row.cells[1].is_empty());
        assert_eq!(status.row.cells[2], "Ｍ");
        assert!(status.row.cells[3].is_empty());
        assert_eq!(term.cursor(), (0, 0));
    }

    #[test]
    fn grapheme_repeat_does_not_reuse_text_after_carriage_return() {
        let mut term = TestTerm::new(4, 3, 100, 16, 8);
        term.process(b"\x1b[?2027h\x1b[?7labc1");
        term.process("\u{FE0F}\u{20E3}\r\x1b[b".as_bytes());

        assert_eq!(term.cursor_col(), 0);
        assert_eq!(term.visible_row(0).cells[0], "a");
        assert_eq!(term.visible_row(0).cells[1], "b");
    }

    #[test]
    fn grapheme_mode_keeps_kitty_placeholders_one_column_wide() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b[?2027h\u{10EEEE}\u{0305}\u{0305}X".as_bytes());

        assert_eq!(term.cursor_col(), 2);
        assert_eq!(term.visible_row(0).cells[0], "\u{10EEEE}\u{0305}\u{0305}");
        assert_eq!(term.visible_row(0).cells[1], "X");
    }

    #[test]
    fn grapheme_mode_keeps_block_art_and_box_drawing_in_adjacent_cells() {
        let mut term = TestTerm::new_80x24();
        let drawing = "▀▄█▌▐░▒▓─│╭┳";
        let farmer = "🧑\u{200D}🌾";
        term.process(format!("\x1b[?2027h{drawing}{farmer}·X\x1b[6n").as_bytes());

        let cells = &term.visible_row(0).cells;
        for (col, ch) in drawing.chars().enumerate() {
            assert_eq!(cells[col], ch.to_string());
        }
        let col = drawing.chars().count();
        assert_eq!(cells[col], farmer);
        assert!(cells[col + 1].is_empty());
        assert_eq!(cells[col + 2], "·");
        assert_eq!(cells[col + 3], "X");
        assert_eq!(term.take_pending_output(), b"\x1b[1;17R");
    }

    #[test]
    fn grapheme_mode_keeps_ambiguous_symbols_one_column_wide_despite_wide_font_advances() {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        fonts
            .set_cell_dimensions(4, fonts.cell_height())
            .expect("narrow test cell width");
        let mut widths = fonts.grapheme_widths();
        let ambiguous = [
            "\u{2193}", // DOWNWARDS ARROW
            "\u{25CF}", // BLACK CIRCLE
            "\u{00B7}", // MIDDLE DOT
            "\u{25CB}", // WHITE CIRCLE
            "\u{2026}", // HORIZONTAL ELLIPSIS
            "\u{2022}", // BULLET
            "\u{00D7}", // MULTIPLICATION SIGN
            "\u{E5E4}", // PUA with 2-cell advance in embedded Fairfax HD
        ];
        for sym in ambiguous {
            assert_eq!(
                widths.columns(sym, font41::attrs::CellAttrs::empty()),
                2,
                "fixture font must measure {sym:?} as 2 cells"
            );
        }

        let mut term = TestTerm::new_80x24();
        term.set_glyph_coverage(Some(std::sync::Arc::new(fonts.glyph_coverage())));
        term.process(b"\x1b[?2027h");
        for sym in ambiguous {
            term.process(sym.as_bytes());
        }
        // Combining marks attached to an ambiguous symbol must also keep width
        // 1.
        term.process("\u{2193}\u{0301}X\x1b[6n".as_bytes());

        let cells = &term.visible_row(0).cells;
        for (col, sym) in ambiguous.iter().enumerate() {
            assert_eq!(cells[col], *sym, "ambiguous symbol at col {col}");
        }
        let next = ambiguous.len();
        assert_eq!(cells[next], "\u{2193}\u{0301}");
        assert_eq!(cells[next + 1], "X");
        assert_eq!(
            term.take_pending_output(),
            format!("\x1b[1;{}R", next + 3).as_bytes()
        );

        // Fullwide / East Asian Wide characters and emoji clusters still take 2
        // columns.
        term.process(b"\r\n");
        let wide_clusters = [
            "\u{597D}",                   // CJK ideograph (East Asian Wide)
            "\u{FF2D}",                   // Fullwidth Latin capital letter M
            "\u{1F9D1}\u{200D}\u{1F33E}", // ZWJ emoji cluster
            "\u{1F1FA}\u{1F1F8}",         // Regional indicator flag
            "\u{2764}\u{FE0F}",           // Emoji presentation selector
            "\u{1F44D}\u{1F3FD}",         // Emoji with skin tone modifier
        ];
        for cluster in wide_clusters {
            term.process(cluster.as_bytes());
        }
        term.process(b"Z");
        let row1 = &term.visible_row(1).cells;
        for (idx, cluster) in wide_clusters.iter().enumerate() {
            let col = idx * 2;
            assert_eq!(row1[col], *cluster);
            assert!(row1[col + 1].is_empty());
        }
        assert_eq!(row1[wide_clusters.len() * 2], "Z");
        assert_eq!(term.cursor(), (1, (wide_clusters.len() * 2 + 1) as u32));
    }

    #[test]
    fn grapheme_mode_exact_width_ambiguous_line_defers_wrap_and_keeps_cursor_row() {
        let mut fonts = font41::FontSystem::embedded(16.0, 1);
        fonts
            .set_cell_dimensions(4, fonts.cell_height())
            .expect("narrow test cell width");
        let mut term = TestTerm::new(173, 45, 100, 16, 4);
        term.set_glyph_coverage(Some(std::sync::Arc::new(fonts.glyph_coverage())));
        term.process(b"\x1b[?2027h");

        // Populate row 42 (1-indexed) with a prompt border to verify it stays
        // intact.
        let border = "-".repeat(173);
        term.process(format!("\x1b[42;1H{border}").as_bytes());

        // Write an exact 173-column line on row 41 containing U+2193 and
        // U+00B7.
        let suffix = "\u{2193} 9 lines \u{00B7} 1 turn";
        let pad = 173 - suffix.chars().count();
        let line = format!("{}{suffix}", " ".repeat(pad));
        term.process(format!("\x1b[41;1H{line}").as_bytes());

        // Must end in pending-wrap on row 41 (0-indexed 40), without wrapping
        // onto row 42.
        assert_eq!(term.cursor(), (40, 173));
        assert_eq!(term.row_text(41), border);

        // Next frame moves down two rows to row 43 col 3, then back up two rows
        // to row 41 col 1.
        term.process(b"\r\n\n\x1b[3G");
        assert_eq!(term.cursor(), (42, 2));
        term.process(b"\r\x1b[2ASPINNER");
        assert_eq!(term.cursor(), (40, 7));
        assert!(term.row_text(40).starts_with("SPINNER"));
        assert_eq!(term.row_text(41), border);
    }

    #[test]
    fn grapheme_mode_respects_wide_ambiguous_width_policy_without_widening_box_drawing() {
        let mut term = TestTerm::new_80x24();
        term.set_ambiguous_width(AmbiguousWidth::Wide);
        term.process("\x1b[?2027h─\u{2193}\u{0301}▀\u{00B7}X\x1b[6n".as_bytes());

        let cells = &term.visible_row(0).cells;
        assert_eq!(cells[0], "─");
        assert_eq!(cells[1], "\u{2193}\u{0301}");
        assert!(cells[2].is_empty());
        assert_eq!(cells[3], "▀");
        assert_eq!(cells[4], "\u{00B7}");
        assert!(cells[5].is_empty());
        assert_eq!(cells[6], "X");
        assert_eq!(term.take_pending_output(), b"\x1b[1;8R");

        // DEC Special Graphics, East Asian Neutral characters, and tiled
        // symbols preceded by multiple prepend marks stay 1 column under the
        // Wide policy.
        term.process(
            concat!(
                "\r\n\x1b(0~\u{0301}\x1b(B",
                "\u{2155}\u{24EA}\u{0605}\u{2500}\u{0600}\u{0600}\u{2500}Y\x1b[6n"
            )
            .as_bytes(),
        );
        let row1 = &term.visible_row(1).cells;
        assert_eq!(row1[0], "\u{00B7}\u{0301}");
        assert_eq!(row1[1], "\u{2155}");
        assert_eq!(row1[2], "\u{24EA}");
        assert_eq!(row1[3], "\u{0605}\u{2500}");
        assert_eq!(row1[4], "\u{0600}\u{0600}\u{2500}");
        assert_eq!(row1[5], "Y");
        assert_eq!(term.take_pending_output(), b"\x1b[2;7R");
    }

    #[test]
    fn grapheme_mode_does_not_carry_a_single_shift_past_utf8_text() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2027h\x1b*0\x1bN");
        term.process("éx".as_bytes());

        assert_eq!(term.row_text(0).trim_end(), "éx");
    }

    #[test]
    fn grapheme_segmentation_includes_spacing_marks_and_stops_at_cursor_motion() {
        let mut term = TestTerm::new_80x24();
        term.process("\x1b[?2027hका".as_bytes());
        assert_eq!(term.visible_row(0).cells[0], "का");
        term.process(b"\x1b[2G");
        term.process("\u{0301}".as_bytes());
        assert_eq!(term.visible_row(0).cells[0], "का");
    }

    #[test]
    fn auto_uses_legacy_width_inside_osc_133_command_phase() {
        let mut term = TestTerm::new(40, 3, 100, 16, 8);

        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        term.process(BASH_ZWJ_EMOJI.as_bytes());

        assert_eq!(term.cursor(), (0, 13));
        term.process(&[0x08; 11]);
        assert_eq!(term.cursor(), (0, 2));
    }

    #[test]
    fn off_keeps_normal_cluster_width_even_inside_command_phase() {
        let mut term = TestTerm::new(40, 3, 100, 16, 8);
        term.pane.emoji_compatibility_mode = EmojiCompatibilityMode::Off;

        term.process(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        term.process(BASH_ZWJ_EMOJI.as_bytes());

        assert_eq!(term.cursor(), (0, 4));
    }

    #[test]
    fn on_uses_legacy_width_without_shell_integration() {
        let mut term = TestTerm::new(40, 3, 100, 16, 8);
        term.pane.emoji_compatibility_mode = EmojiCompatibilityMode::On;

        term.process(BASH_ZWJ_EMOJI.as_bytes());

        assert_eq!(term.cursor(), (0, 11));
    }

    #[test]
    fn mode_cycles_in_requested_order() {
        let mut term = TestTerm::new(40, 3, 100, 16, 8);

        assert_eq!(
            term.pane.emoji_compatibility_mode,
            EmojiCompatibilityMode::Auto
        );
        assert_eq!(
            term.cycle_emoji_compatibility_mode(),
            EmojiCompatibilityMode::Off
        );
        assert_eq!(
            term.cycle_emoji_compatibility_mode(),
            EmojiCompatibilityMode::On
        );
        assert_eq!(
            term.cycle_emoji_compatibility_mode(),
            EmojiCompatibilityMode::Auto
        );
    }
}
