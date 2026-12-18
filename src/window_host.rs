mod actions;
mod command_editor;
mod command_palette;
mod command_runtime;
mod downloads;
mod events;
mod history_actions;
mod history_deletion;
pub(crate) mod input;
mod interaction;
mod keyboard;
mod mouse;
mod notifications;
mod paste;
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

pub(crate) use actions::*;
pub(crate) use command_editor::*;
pub(crate) use command_palette::*;
use command_runtime::*;
pub(crate) use downloads::download_cleanup_pending;
#[cfg(target_os = "linux")]
pub(crate) use downloads::enable_download_picker_diagnostics;
#[cfg(test)]
pub(crate) use events::activate_input_tab;
pub(crate) use events::create_window;
pub(crate) use events::initial_window_size;
use history_actions::*;
pub(crate) use history_deletion::*;
use input::*;
#[cfg(all(test, unix, feature = "hardware-accelerated"))]
pub(crate) use interaction::confirm_dialog;
#[cfg(all(test, unix, feature = "hardware-accelerated"))]
pub(crate) use interaction::consent_geometry;
pub(crate) use interaction::send;
pub(crate) use interaction::window_is_expanded;
use interaction::*;
use keyboard::handle_key_release;
pub(crate) use mouse::finish_tab_drag;
pub(crate) use mouse::tab_drop_before;
pub(crate) use mouse::tab_drop_in_bar;
use mouse::*;
use paste::*;
use permissions::*;
#[cfg(test)]
pub(crate) use recording::confirm_recording_close;
pub(crate) use recording::recording_result_message;
pub(crate) use recording::settle_close_recording;
use recording::*;
use selection::*;
use shell_editing::*;
pub(crate) use startup::*;
pub(crate) use state::*;
pub(crate) use tab_preview::*;
pub(crate) use window_picker::*;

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
