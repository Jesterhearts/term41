use renderer41::PreeditField;
use renderer41::PreeditState;
use winit::event::Ime;

use crate::window_host::ImeOwner;
use crate::window_host::LocalKeyOwner;
use crate::window_host::ModalInput;
use crate::window_host::NewTabEvent;
use crate::window_host::WindowHost;
use crate::window_host::input::InputTarget;
use crate::window_host::input::handle_ime_commit_for_target;
use crate::window_host::input::resolve_input_target;
use crate::window_host::interaction::update_preedit;
use crate::window_host::state::PendingPreedit;

fn preedit_field(owner: ImeOwner) -> Option<PreeditField> {
    match owner {
        ImeOwner::Tab {
            owner: LocalKeyOwner::Find(_),
            ..
        } => Some(PreeditField::Find),
        ImeOwner::Tab {
            owner: LocalKeyOwner::Modal(ModalInput::CommandPalette),
            ..
        } => Some(PreeditField::CommandPalette),
        ImeOwner::Tab {
            owner: LocalKeyOwner::Modal(ModalInput::HistoryDeletion),
            ..
        } => Some(PreeditField::HistoryFilter),
        ImeOwner::Tab {
            owner: LocalKeyOwner::Terminal(_) | LocalKeyOwner::Editor(_),
            ..
        } => Some(PreeditField::Terminal),
        _ => None,
    }
}

impl WindowHost {
    pub(super) fn invalidate_ime_cursor_area(&mut self) {
        if let Some(presenter) = &mut self.startup.presenter {
            presenter.invalidate_ime_cursor_area();
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        #[cfg(feature = "hardware-accelerated")]
        if !self.startup.software_only {
            self.send_to_renderer(crate::renderer::RenderEvent::InvalidateImeCursorArea);
        }
    }

    pub(in crate::window_host) fn cancel_stale_ime_owner(
        &mut self,
        recipient: ImeOwner,
    ) {
        if let Some(owner @ (ImeOwner::Tab { .. } | ImeOwner::PendingTab)) = self.keyboard.ime_owner
            && owner != recipient
        {
            // Keep the canceled owner until the IME commits or begins a fresh
            // composition, even if the old UI is reopened in the meantime.
            self.keyboard.ime_owner = Some(ImeOwner::Canceled);
            self.update_ime_preedit(None);
        }
    }

    pub(super) fn update_ime_preedit(
        &mut self,
        mut preedit: Option<PendingPreedit>,
    ) {
        if let Some(input) = &mut self.input.new_tab_input {
            input.preedit = if self.keyboard.ime_owner == Some(ImeOwner::PendingTab) {
                preedit.take().filter(|_| !input.overflowed)
            } else {
                None
            };
        }
        let visible = preedit.and_then(|PendingPreedit { text, cursor }| {
            let field = preedit_field(self.keyboard.ime_owner?)?;
            Some(PreeditState {
                text,
                cursor,
                field,
            })
        });
        update_preedit(self, visible);
    }

    pub(super) fn handle_ime_event(
        &mut self,
        event: Ime,
    ) {
        let target = resolve_input_target(self);
        let recipient = target.ime_owner(&self.input);
        self.cancel_stale_ime_owner(recipient);

        match event {
            Ime::Enabled => self.invalidate_ime_cursor_area(),
            Ime::Disabled => {
                self.invalidate_ime_cursor_area();
                self.keyboard.ime_preedit_active = false;
                self.keyboard.ime_owner = None;
                self.update_ime_preedit(None);
            }
            Ime::Preedit(text, cursor) => {
                if !text.is_empty() && !self.keyboard.ime_preedit_active {
                    self.keyboard.ime_owner = Some(recipient);
                }
                self.keyboard.ime_preedit_active = !text.is_empty();
                let preedit = (self.keyboard.ime_preedit_active
                    && self.keyboard.ime_owner == Some(recipient))
                .then_some(PendingPreedit { text, cursor });
                self.update_ime_preedit(preedit);
            }
            Ime::Commit(text) => {
                let owner = self.keyboard.ime_owner.take();
                self.deliver_ime_commit(target, owner, text);
                self.keyboard.ime_preedit_active = false;
                self.update_ime_preedit(None);
            }
        }
    }

    pub(super) fn deliver_ime_commit(
        &mut self,
        target: InputTarget,
        owner: Option<ImeOwner>,
        text: String,
    ) {
        let recipient = target.ime_owner(&self.input);
        if recipient == ImeOwner::PendingTab
            && matches!(owner, None | Some(ImeOwner::PendingTab))
            && let Some(input) = &mut self.input.new_tab_input
        {
            input.push(NewTabEvent::ImeCommit(text));
        } else if owner.is_none()
            || (matches!(recipient, ImeOwner::Tab { .. }) && owner == Some(recipient))
        {
            handle_ime_commit_for_target(self, target, &text);
        }
    }
}
