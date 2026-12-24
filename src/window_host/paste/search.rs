use terminal41::Terminal;
use terminal41::view::SearchAction;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;

use super::LocalPasteDestination;
use super::PendingLocalPaste;
use super::PendingPasteInput;
use crate::window_host::InputEndpoint;
use crate::window_host::input::handle_search_key;

// The Find matcher builds a prefix table for the entire query on each edit.
pub(super) const MAX_FIND_PASTE_QUERY_BYTES: usize = 16 * 1024;

pub(in crate::window_host) fn queue_search_key_during_paste(
    endpoint: &mut InputEndpoint,
    key: &Key,
    modifiers: ModifiersState,
    closes_search: bool,
) -> bool {
    let Some(PendingLocalPaste {
        input: PendingPasteInput::Search(keys),
        ..
    }) = &mut endpoint.pending_local_paste
    else {
        return false;
    };
    if !closes_search {
        keys.push((key.clone(), modifiers));
        return true;
    }
    let keys = std::mem::take(keys);
    endpoint.pending_local_paste = None;
    replay_search_keys(&mut endpoint.terminal.lock(), &keys);
    false
}

pub(in crate::window_host) fn discard_search_paste(endpoint: &mut InputEndpoint) {
    endpoint
        .pending_local_paste
        .take_if(|pending| pending.destination() == LocalPasteDestination::Search);
}

pub(super) fn apply_search_paste(
    endpoint: &InputEndpoint,
    text: &str,
    keys: &[(Key, ModifiersState)],
) -> Result<(), &'static str> {
    let mut terminal = endpoint.terminal.lock();
    if !terminal.search().is_active() {
        return Ok(());
    }
    let remaining = MAX_FIND_PASTE_QUERY_BYTES.saturating_sub(terminal.search().query().len());
    if text.len() > remaining {
        return Err("Clipboard text would make the Find query too long");
    }
    terminal.update_search(SearchAction::Append(text));
    replay_search_keys(&mut terminal, keys);
    Ok(())
}

pub(super) fn replay_search_keys(
    terminal: &mut Terminal,
    keys: &[(Key, ModifiersState)],
) {
    if !terminal.search().is_active() {
        return;
    }
    for (key, modifiers) in keys {
        handle_search_key(terminal, key, *modifiers);
    }
}
