use std::collections::VecDeque;
use std::path::PathBuf;

use terminal41::KittyFileRequest;
use terminal41::io::clipboard::ClipboardApproval;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

use super::ViewId;
use super::terminal_state::PasteId;
use super::terminal_state::PasteTerminalState;

const MAX_QUEUED_PERMISSIONS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PermissionDecision {
    Allow,
    Deny,
}

pub(crate) enum PermissionRequest {
    Clipboard(ClipboardApproval, Option<u32>),
    KittyFile(Box<KittyFileRequest>),
    ItermDownload(terminal41::ItermDownload),
    SaveDownloadCopy {
        path: PathBuf,
        bytes: Vec<u8>,
    },
    OpenLink(String),
    RawPaste {
        id: PasteId,
        target: PasteTerminalState,
        text: String,
    },
}

impl PermissionRequest {
    fn coalesces_with(
        &self,
        other: &Self,
    ) -> bool {
        match (self, other) {
            (Self::KittyFile(a), Self::KittyFile(b)) => a.coalesces_with(b),
            (Self::OpenLink(a), Self::OpenLink(b)) => a == b,
            _ => false,
        }
    }
}

pub(crate) struct PermissionModalState {
    pub(crate) tab_id: ViewId,
    pub(crate) request: PermissionRequest,
}

pub(super) enum QueueOutcome {
    Queued,
    Coalesced,
    UnverifiedClipboardRead,
    Inactive(SettledPermission),
    Full(SettledPermission),
}

pub(super) struct SettledPermission {
    pub(super) tab_id: ViewId,
    pub(super) request: PermissionRequest,
    pub(super) decision: PermissionDecision,
}

impl PermissionModalState {
    fn settle(
        self,
        decision: PermissionDecision,
    ) -> SettledPermission {
        SettledPermission {
            tab_id: self.tab_id,
            request: self.request,
            decision,
        }
    }
}

#[derive(Default)]
pub(crate) struct PermissionQueue {
    active: Option<PermissionModalState>,
    queued: VecDeque<PermissionModalState>,
}

impl PermissionQueue {
    pub(crate) fn active(&self) -> Option<&PermissionModalState> {
        self.active.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> &VecDeque<PermissionModalState> {
        &self.queued
    }

    pub(super) fn enqueue(
        &mut self,
        active_tab: Option<ViewId>,
        tab_id: ViewId,
        request: PermissionRequest,
    ) -> QueueOutcome {
        let pending = PermissionModalState { tab_id, request };
        if active_tab != Some(tab_id) {
            return QueueOutcome::Inactive(pending.settle(PermissionDecision::Deny));
        }
        if matches!(&pending.request, PermissionRequest::Clipboard(approval, None) if approval.is_read())
        {
            return QueueOutcome::UnverifiedClipboardRead;
        }
        if self.queued.iter().chain(self.active.iter()).any(|queued| {
            queued.tab_id == tab_id && queued.request.coalesces_with(&pending.request)
        }) {
            return QueueOutcome::Coalesced;
        }
        if self.queued.len() >= MAX_QUEUED_PERMISSIONS {
            return QueueOutcome::Full(pending.settle(PermissionDecision::Deny));
        }
        self.queued.push_back(pending);
        QueueOutcome::Queued
    }

    pub(super) fn show_next(&mut self) -> Option<&PermissionModalState> {
        if self.active.is_some() {
            return None;
        }
        self.active = self.queued.pop_front();
        self.active.as_ref()
    }

    pub(super) fn settle(
        &mut self,
        decision: PermissionDecision,
    ) -> Option<SettledPermission> {
        self.active.take().map(|modal| modal.settle(decision))
    }

    pub(super) fn discard_tab(
        &mut self,
        tab_id: ViewId,
    ) -> (Option<SettledPermission>, Vec<SettledPermission>) {
        let active = self
            .active
            .take_if(|modal| modal.tab_id == tab_id)
            .map(|modal| modal.settle(PermissionDecision::Deny));
        let mut denied = Vec::new();
        let mut queued = std::mem::take(&mut self.queued);
        while let Some(modal) = queued.pop_front() {
            if modal.tab_id == tab_id {
                denied.push(modal.settle(PermissionDecision::Deny));
            } else {
                self.queued.push_back(modal);
            }
        }
        (active, denied)
    }

    pub(super) fn raw_pastes(&self) -> impl Iterator<Item = (ViewId, PasteId)> + '_ {
        self.queued
            .iter()
            .chain(self.active.iter())
            .filter_map(|modal| match modal.request {
                PermissionRequest::RawPaste { id, .. } => Some((modal.tab_id, id)),
                _ => None,
            })
    }

    pub(super) fn discard_raw_paste(
        &mut self,
        tab_id: ViewId,
        id: PasteId,
    ) -> Option<SettledPermission> {
        let matches = |modal: &PermissionModalState| {
            modal.tab_id == tab_id
                && matches!(&modal.request, PermissionRequest::RawPaste { id: pending, .. } if *pending == id)
        };
        self.queued.retain(|modal| !matches(modal));
        self.active
            .take_if(|modal| matches(modal))
            .map(|modal| modal.settle(PermissionDecision::Deny))
    }
}

pub(super) fn escape_debug_inline(text: &str) -> String {
    text.chars().flat_map(char::escape_debug).collect()
}

pub(crate) fn permission_key_decision(
    key: &Key,
    modifiers: ModifiersState,
) -> Option<PermissionDecision> {
    let letter_allowed = !modifiers
        .intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER);
    match key {
        Key::Character(text) if letter_allowed && text.eq_ignore_ascii_case("y") => {
            Some(PermissionDecision::Allow)
        }
        Key::Character(text) if letter_allowed && text.eq_ignore_ascii_case("n") => {
            Some(PermissionDecision::Deny)
        }
        Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Escape) => {
            Some(PermissionDecision::Deny)
        }
        _ => None,
    }
}

#[cfg(test)]
mod permission_key_tests {
    use super::*;

    #[test]
    fn permission_keys_accept_y_in_either_case() {
        assert_eq!(
            permission_key_decision(&Key::Character("y".into()), ModifiersState::empty()),
            Some(PermissionDecision::Allow)
        );
        assert_eq!(
            permission_key_decision(&Key::Character("Y".into()), ModifiersState::SHIFT),
            Some(PermissionDecision::Allow)
        );
    }

    #[test]
    fn permission_keys_ignore_unrelated_letters() {
        assert_eq!(
            permission_key_decision(&Key::Character("x".into()), ModifiersState::empty()),
            None
        );
    }

    #[test]
    fn permission_keys_reject_shortcut_modifiers() {
        for modifier in [
            ModifiersState::CONTROL,
            ModifiersState::ALT,
            ModifiersState::SUPER,
        ] {
            for letter in ["Y", "N"] {
                assert_eq!(
                    permission_key_decision(
                        &Key::Character(letter.into()),
                        modifier | ModifiersState::SHIFT
                    ),
                    None
                );
            }
        }
    }

    #[test]
    fn permission_keys_default_to_no_for_n_enter_and_escape() {
        assert_eq!(
            permission_key_decision(&Key::Character("n".into()), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
        assert_eq!(
            permission_key_decision(&Key::Named(NamedKey::Enter), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
        assert_eq!(
            permission_key_decision(&Key::Named(NamedKey::Escape), ModifiersState::empty()),
            Some(PermissionDecision::Deny)
        );
    }
}
