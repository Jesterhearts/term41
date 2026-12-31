use terminal41::OwnedSearchAction;
use terminal41::view::SearchAction;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;

use super::LocalPasteDestination;
use super::PendingLocalPaste;
use super::PendingPasteInput;
use crate::window_host::PaneSession;
use crate::window_host::input::search_query_key;

// The Find matcher compiles the query (prefix table or regex) on each edit.
pub(super) const MAX_FIND_PASTE_QUERY_BYTES: usize = 16 * 1024;

pub(in crate::window_host) fn queue_search_key_during_paste(
    endpoint: &mut PaneSession,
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
    replay_search_keys(endpoint, &keys);
    false
}

pub(in crate::window_host) fn discard_search_paste(endpoint: &mut PaneSession) {
    endpoint
        .pending_local_paste
        .take_if(|pending| pending.destination() == LocalPasteDestination::Search);
}

pub(super) fn apply_search_paste(
    endpoint: &mut PaneSession,
    text: &str,
    keys: &[(Key, ModifiersState)],
) -> Result<(), &'static str> {
    if !endpoint.input_mirror().search_active {
        return Ok(());
    }
    endpoint.paste_search(
        text.to_owned(),
        collect_search_actions(keys),
        MAX_FIND_PASTE_QUERY_BYTES,
    )
}

pub(super) fn replay_search_keys(
    endpoint: &mut PaneSession,
    keys: &[(Key, ModifiersState)],
) {
    if !endpoint.input_mirror().search_active {
        return;
    }
    endpoint.update_search_batch(collect_search_actions(keys));
}

fn collect_search_actions(keys: &[(Key, ModifiersState)]) -> Vec<OwnedSearchAction> {
    let mut actions = Vec::with_capacity(keys.len());
    for (key, modifiers) in keys {
        if let Some(action) = search_query_key(key, *modifiers) {
            let closes = matches!(action, SearchAction::Close);
            actions.push(OwnedSearchAction::from(action));
            if closes {
                break;
            }
        }
    }
    actions
}
