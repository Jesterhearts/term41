mod actions;
mod clipboard;
mod command_editor;
mod command_palette;
mod events;
mod history_deletion;
mod input;
mod mouse;
mod shell_edit;
mod shell_editing;
mod startup;
mod state;
mod tab_preview;
mod window_picker;

pub(crate) use actions::*;
pub(crate) use clipboard::resolve_immediate_requests;
pub(crate) use command_editor::*;
pub(crate) use command_palette::*;
pub(crate) use events::activate_input_tab;
pub(crate) use events::create_window;
pub(crate) use history_deletion::*;
use input::*;
pub(crate) use mouse::finish_tab_drag;
pub(crate) use mouse::tab_drop_before;
pub(crate) use mouse::tab_drop_in_bar;
use mouse::*;
use shell_editing::*;
use startup::*;
pub(crate) use state::*;
pub(crate) use tab_preview::*;
pub(crate) use window_picker::*;

#[cfg(test)]
mod tests;
