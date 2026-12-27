use crate::tab_transfer::TabDestination;

mod actions;
mod backdrop;
mod command_editor;
mod command_palette;
mod command_runtime;
mod downloads;
mod editor_history;
mod events;
mod fuzzy;
mod geometry;
mod history_actions;
mod history_deletion;
mod input;
mod interaction;
mod keyboard;
mod kitty_files;
mod lifecycle;
mod modals;
mod mouse;
mod notifications;
mod paste;
mod path_completion;
mod permission_dispatch;
mod permissions;
mod recording;
mod selection;
mod shell_edit;
mod shell_editing;
mod startup;
mod state;
mod tab_preview;
mod terminal_state;
mod window_picker;

#[cfg(target_os = "linux")]
const DESKTOP_APP_ID: &str = "com.jesterhearts.term41";

pub(crate) use actions::RenderAction;
#[cfg(test)]
pub(crate) use actions::launch_from_endpoint;
#[cfg(test)]
pub(crate) use actions::run_local_action;
pub(crate) use backdrop::BackdropHost;
pub(crate) use backdrop::WindowBackdrop;
use command_editor::CommandEditorContext;
use command_editor::command_editor_input;
use command_editor::command_editor_input_allowed;
use command_editor::command_editor_view;
pub(crate) use command_editor::command_editor_view_for_input_tab;
use command_editor::command_editor_view_open_for_input_tab;
use command_editor::ignored_command_editor_input_falls_through;
use command_editor::plain_control_character_key;
#[cfg(test)]
pub(crate) use command_palette::update_command_palette_query;
pub(crate) use downloads::downloads_in_progress;
use editor_history::command_editor_history_entries;
use editor_history::enqueue_persistent_command_history;
#[cfg(test)]
pub(crate) use events::activate_input_tab;
pub(crate) use events::create_window;
pub(crate) use events::initial_window_size;
#[cfg(test)]
pub(crate) use events::request_window_grid_size;
pub(crate) use events::sizing::window_is_expanded;
pub(crate) use geometry::consent_geometry;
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
use keyboard::handle_key_release;
#[cfg(all(test, unix, feature = "hardware-accelerated"))]
pub(crate) use modals::confirm_dialog;
pub(crate) use mouse::finish_tab_drag;
pub(crate) use mouse::tab_drop_before;
pub(crate) use mouse::tab_drop_in_bar;
use permissions::PermissionDecision;
use permissions::PermissionRequest;
#[cfg(test)]
pub(crate) use recording::RecordingModalState;
#[cfg(test)]
pub(crate) use recording::confirm_recording_close;
#[cfg(test)]
pub(crate) use recording::handle_recording_popup_key;
pub(crate) use recording::reset_quit_recording_review;
#[cfg(test)]
pub(crate) use recording::set_test_finishing_recordings;
pub(crate) use recording::settle_close_recording;
pub(crate) use startup::MAX_PRESENT_FAILURES;
pub(crate) use startup::present_startup_frame;
use startup::request_due_startup_redraw;
pub(crate) use state::CloseMessage;
pub(crate) use state::CommandMessage;
#[cfg(all(test, unix, feature = "hardware-accelerated"))]
pub(crate) use state::Confirmation;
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
use state::LocalKeyOwner;
use state::ModalInput;
use state::ModifierPress;
use state::MouseDelivery;
use state::MouseReportPosition;
#[cfg(test)]
pub(crate) use state::MouseRuntime;
use state::NewTabEvent;
use state::NewTabInput;
use state::PhysicalModifierState;
use state::PopupRerunPasteTarget;
#[cfg(test)]
pub(crate) use state::RecordingPopupSlot;
use state::RecordingPopupView;
#[cfg(test)]
use state::RecordingStart;
pub(crate) use state::RenderRuntime;
use state::ReportedMousePress;
use state::SelectionAutoscroll;
use state::SelectionCopySource;
pub(crate) use state::SessionLaunchData;
pub(crate) use state::SoftwareRendererUpdate;
pub(crate) use state::StartupState;
#[cfg(feature = "hardware-accelerated")]
pub(crate) use state::SurfaceMessage;
pub(crate) use state::TabDrag;
pub(crate) use state::TabId;
pub(crate) use state::TabLifecycleMessage;
pub(crate) use state::TabMessage;
pub(crate) use state::TabRecordingClose;
use state::ToastView;
pub(crate) use state::UrlHoverModifiers;
pub(crate) use state::ViewId;
use state::WindowButton;
pub(crate) use state::WindowHost;
pub(crate) use state::WindowHostInit;
pub(crate) use state::WindowMessage;
pub(crate) use state::WindowMetrics;
use state::input_overlay;
#[cfg(test)]
use state::modal_input_owner;
pub(crate) use tab_preview::TabDropSlot;
pub(crate) use tab_preview::tab_bar_entries;
use window_picker::handle_window_picker_key;
use window_picker::handle_window_picker_mouse;
pub(crate) use window_picker::open_window_picker;

#[cfg(test)]
pub(crate) mod test_support;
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
