mod actions;
mod command_editor;
mod command_palette;
mod command_runtime;
mod downloads;
mod editor_history;
mod events;
mod fuzzy;
mod history_actions;
mod history_deletion;
mod input;
mod interaction;
mod keyboard;
mod mouse;
mod notifications;
mod paste;
mod path_completion;
mod permissions;
mod recording;
mod selection;
mod shell_edit;
mod shell_editing;
mod startup;
mod state;
mod tab_preview;
mod window_picker;

#[cfg(target_os = "linux")]
const DESKTOP_APP_ID: &str = "com.jesterhearts.term41";

pub(crate) use actions::RenderAction;
#[cfg(test)]
pub(crate) use actions::launch_from_endpoint;
#[cfg(test)]
pub(crate) use actions::run_local_action;
use command_editor::CommandEditorContext;
use command_editor::command_editor_input;
use command_editor::command_editor_input_allowed;
use command_editor::command_editor_input_context;
use command_editor::command_editor_mouse_paste_kind;
use command_editor::command_editor_view;
use command_editor::command_editor_view_context;
pub(crate) use command_editor::command_editor_view_for_input_tab;
use command_editor::command_editor_view_open_for_input_tab;
use command_editor::ignored_command_editor_input_falls_through;
use command_editor::plain_control_character_key;
use command_palette::CommandPaletteArgument;
use command_palette::CommandPaletteInvocation;
#[cfg(test)]
pub(crate) use command_palette::set_command_palette_query;
#[cfg(test)]
pub(crate) use command_palette::update_command_palette_query;
use command_palette::*;
use command_runtime::*;
pub(crate) use downloads::downloads_in_progress;
use editor_history::command_editor_history_entries;
use editor_history::enqueue_persistent_command_history;
#[cfg(test)]
pub(crate) use events::activate_input_tab;
pub(crate) use events::create_window;
pub(crate) use events::initial_window_size;
use history_actions::*;
use history_deletion::HistoryDeletionState;
#[cfg(test)]
use history_deletion::history_deletion_view;
#[cfg(test)]
use history_deletion::scroll_history_deletion_view;
#[cfg(test)]
use history_deletion::set_history_deletion_query;
#[cfg(test)]
pub(crate) use input::apply_terminal_effects;
#[cfg(test)]
pub(crate) use input::handle_ime_commit;
use input::*;
#[cfg(all(test, unix, feature = "hardware-accelerated"))]
pub(crate) use interaction::confirm_dialog;
#[cfg(all(test, unix))]
pub(crate) use interaction::consent_geometry;
pub(crate) use interaction::send;
pub(crate) use interaction::window_is_expanded;
use interaction::*;
use keyboard::handle_key_release;
pub(crate) use mouse::finish_tab_drag;
pub(crate) use mouse::tab_drop_before;
pub(crate) use mouse::tab_drop_in_bar;
use mouse::*;
pub(crate) use notifications::shutdown_notifications;
use paste::*;
use path_completion::finish_path_completion;
use permissions::*;
#[cfg(test)]
pub(crate) use recording::RecordingModalState;
#[cfg(test)]
pub(crate) use recording::confirm_recording_close;
#[cfg(test)]
pub(crate) use recording::handle_recording_popup_key;
pub(crate) use recording::recording_result_message;
pub(crate) use recording::reset_quit_recording_review;
#[cfg(test)]
pub(crate) use recording::set_test_finishing_recordings;
pub(crate) use recording::settle_close_recording;
use recording::*;
use selection::*;
use shell_editing::*;
pub(crate) use startup::MAX_PRESENT_FAILURES;
pub(crate) use startup::present_startup_frame;
use startup::request_due_startup_redraw;
#[cfg(all(test, unix, feature = "hardware-accelerated"))]
pub(crate) use state::Confirmation;
pub(crate) use state::DetachedTab;
use state::ForwardedKey;
use state::ForwardedKeyEncoding;
use state::HistoryConfirmation;
use state::HistoryConfirmationView;
pub(crate) use state::ImeOwner;
pub(crate) use state::InputEndpoint;
use state::InputOverlay;
use state::InputRuntime;
pub(crate) use state::InputState;
use state::KeyboardRuntime;
use state::LayoutMetrics;
use state::LocalKeyOwner;
use state::ModalInput;
use state::ModifierPress;
use state::MouseDelivery;
use state::MouseReportPosition;
#[cfg(test)]
pub(crate) use state::MouseRuntime;
use state::NewTabEvent;
use state::NewTabInput;
use state::PermissionDecision;
use state::PermissionModalState;
use state::PermissionRequest;
use state::PhysicalModifierState;
use state::PopupRerunPasteTarget;
use state::RecentHistoryKey;
use state::RecentHistoryLoad;
#[cfg(test)]
pub(crate) use state::RecordingPopupSlot;
use state::RecordingPopupView;
use state::RecordingStart;
pub(crate) use state::RenderRuntime;
use state::ReportedMousePress;
use state::SelectionAutoscroll;
use state::SelectionCopySource;
pub(crate) use state::SessionLaunchData;
use state::SessionShellHistory;
use state::ShellHistoryProvider;
pub(crate) use state::StartupState;
pub(crate) use state::Tab;
pub(crate) use state::TabAttachment;
pub(crate) use state::TabDestination;
pub(crate) use state::TabDrag;
pub(crate) use state::TabId;
pub(crate) use state::TabMessage;
pub(crate) use state::TabRecordingClose;
pub(crate) use state::TabRestore;
pub(crate) use state::TabTransfer;
use state::ToastView;
use state::WindowButton;
pub(crate) use state::WindowHost;
pub(crate) use state::WindowHostInit;
pub(crate) use state::WindowMessage;
pub(crate) use state::WindowMetrics;
use state::input_overlay;
#[cfg(test)]
use state::modal_input_owner;
use state::permission_key_decision;
pub(crate) use tab_preview::TabDropSlot;
pub(crate) use tab_preview::tab_bar_entries;
use window_picker::WindowPicker;
use window_picker::handle_window_picker_key;
use window_picker::handle_window_picker_mouse;
pub(crate) use window_picker::open_window_picker;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
#[cfg(all(test, unix))]
pub(crate) use events::request_close_other_tabs;
#[cfg(all(test, unix))]
pub(crate) use events::select_input_tab;
#[cfg(test)]
pub(crate) use test_support::headless_host;
#[cfg(all(test, unix))]
pub(crate) use test_support::read_pty_until;
#[cfg(all(test, unix))]
pub(crate) use test_support::test_pty;
#[cfg(all(test, unix))]
pub(crate) use test_support::test_pty_with_wakeup;
#[cfg(all(test, unix))]
pub(crate) use test_support::test_running_pty;
