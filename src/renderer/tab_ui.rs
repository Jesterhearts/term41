use crate::window_host::TabId;
use crate::window_host::ViewId;

pub(crate) fn move_tab<T>(
    tabs: &mut Vec<T>,
    from_idx: usize,
    to_idx: usize,
) -> bool {
    let Some(last_idx) = tabs.len().checked_sub(1) else {
        return false;
    };
    let to_idx = to_idx.min(last_idx);
    if from_idx >= tabs.len() || from_idx == to_idx {
        return false;
    }

    let tab = tabs.remove(from_idx);
    tabs.insert(to_idx, tab);
    true
}

pub(super) fn other_tab_ids(
    tabs: impl Iterator<Item = TabId> + Clone,
    keep: TabId,
) -> Option<Vec<TabId>> {
    tabs.clone()
        .any(|tab| tab == keep)
        .then(|| tabs.filter(|&tab| tab != keep).collect())
}

pub(super) fn window_close_needs_confirmation(
    live: &[ViewId],
    confirmed: Option<&[ViewId]>,
) -> bool {
    if let Some(confirmed) = confirmed {
        live.iter().any(|id| !confirmed.contains(id))
    } else {
        live.len() > 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_tab_reorders_in_both_directions() {
        let mut tabs = vec!['a', 'b', 'c', 'd'];

        assert!(move_tab(&mut tabs, 0, 2));
        assert_eq!(tabs, ['b', 'c', 'a', 'd']);

        assert!(move_tab(&mut tabs, 3, 1));
        assert_eq!(tabs, ['b', 'd', 'c', 'a']);
    }

    #[test]
    fn move_tab_clamps_the_destination_and_rejects_invalid_sources() {
        let mut tabs = vec!['a', 'b', 'c'];

        assert!(move_tab(&mut tabs, 0, usize::MAX));
        assert_eq!(tabs, ['b', 'c', 'a']);
        assert!(!move_tab(&mut tabs, 3, 0));
        assert!(!move_tab(&mut tabs, 1, 1));
        assert_eq!(tabs, ['b', 'c', 'a']);
    }

    #[test]
    fn close_others_ignores_an_exited_target_and_follows_a_reordered_target() {
        let [left, target, right] = [TabId(1), TabId(2), TabId(3)];
        let remaining = [right, left];
        assert_eq!(other_tab_ids(remaining.into_iter(), target), None);
        let reordered = [right, left, target];
        assert_eq!(
            other_tab_ids(reordered.into_iter(), target),
            Some(vec![right, left])
        );
    }

    #[test]
    fn close_window_confirmation_applies_only_to_sessions_in_the_prompt() {
        let [a, b, new] = [ViewId(1), ViewId(2), ViewId(3)];
        assert!(!window_close_needs_confirmation(&[a], None));
        assert!(window_close_needs_confirmation(&[a, b], None));
        assert!(!window_close_needs_confirmation(&[b, a], Some(&[a, b])));
        assert!(!window_close_needs_confirmation(&[b], Some(&[a, b])));
        assert!(window_close_needs_confirmation(&[new], Some(&[a, b])));
        assert!(window_close_needs_confirmation(&[new], Some(&[])));
    }
}
