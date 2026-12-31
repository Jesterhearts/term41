//! Replicated read-only input-routing state pushed to frontends for zero-RTT
//! local input handling.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use config41::SgrPixelOrigin;

use crate::C1Mode;
use crate::ClientView;
use crate::DecModifierKey;
use crate::KeyboardModes;
use crate::LocalFunctionKeyControl;
use crate::ModifierKeyControl;
use crate::MouseEncoding;
use crate::MouseTracking;
use crate::PaneCore;
use crate::ShellHistoryFile;
use crate::ShellIntegrationPhase;
use crate::Terminal;
use crate::prompt::trust::FishAbbreviationHint;
use crate::screen;
use crate::view;

/// Replicated DEC user-defined keys and keyboard-control table for one pane.
///
/// When `enabled` is `false`, all lookup helpers behave as if DEC UDKs and
/// keyboard controls are inactive, matching [`PaneCore`].
#[derive(Debug, Clone)]
pub struct UdkMirror {
    pub enabled: bool,
    pub locked: bool,
    pub definitions: Arc<BTreeMap<u16, Vec<u8>>>,
    pub local_function_keys: [LocalFunctionKeyControl; 4],
    pub modifier_keys: [ModifierKeyControl; 8],
}

impl PartialEq for UdkMirror {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        self.enabled == other.enabled
            && self.locked == other.locked
            && self.local_function_keys == other.local_function_keys
            && self.modifier_keys == other.modifier_keys
            && (Arc::ptr_eq(&self.definitions, &other.definitions)
                || *self.definitions == *other.definitions)
    }
}

impl Eq for UdkMirror {}

impl Default for UdkMirror {
    fn default() -> Self {
        Self {
            enabled: false,
            locked: false,
            definitions: crate::dec::udk::empty_definitions(),
            local_function_keys: [LocalFunctionKeyControl::SendSequence; 4],
            modifier_keys: [ModifierKeyControl::Modifier; 8],
        }
    }
}

impl UdkMirror {
    pub(crate) fn capture(pane: &PaneCore) -> Self {
        if !pane.udk_feature_enabled() {
            return Self::default();
        }
        Self {
            enabled: true,
            locked: pane.protocol.udks.locked(),
            definitions: Arc::clone(pane.protocol.udks.definitions()),
            local_function_keys: pane.protocol.udks.local_function_keys(),
            modifier_keys: pane.protocol.udks.modifier_keys(),
        }
    }

    /// Look up the programmed byte sequence for a DEC UDK selector.
    pub fn user_defined_key(
        &self,
        selector: u16,
    ) -> Option<&[u8]> {
        self.enabled
            .then(|| self.definitions.get(&selector).map(Vec::as_slice))
            .flatten()
    }

    /// Return the configured local-function-key control for F1..=F4 (`1..=4`).
    pub fn local_function_key_control(
        &self,
        selector: u16,
    ) -> Option<LocalFunctionKeyControl> {
        self.enabled
            .then(|| {
                selector
                    .checked_sub(1)
                    .and_then(|idx| self.local_function_keys.get(idx as usize))
                    .copied()
            })
            .flatten()
    }

    /// Return the configured DEC modifier-key control for `key`.
    pub fn modifier_key_control(
        &self,
        key: DecModifierKey,
    ) -> ModifierKeyControl {
        if !self.enabled {
            return ModifierKeyControl::Modifier;
        }
        let idx = key.selector().saturating_sub(1) as usize;
        self.modifier_keys
            .get(idx)
            .copied()
            .unwrap_or(ModifierKeyControl::Modifier)
    }

    /// Encode a DEC modifier-key report when `key` is configured for reporting.
    pub fn dec_modifier_key_report(
        &self,
        c1_mode: C1Mode,
        key: DecModifierKey,
        pressed: bool,
    ) -> Option<Vec<u8>> {
        (self.modifier_key_control(key) == ModifierKeyControl::Report).then(|| {
            let mut out = Vec::new();
            crate::dec::udk::write_modifier_report(&mut out, c1_mode, key, pressed);
            out
        })
    }
}

/// Replicated command-editor and shell-integration prompt metadata.
#[derive(Clone, Default)]
pub struct PromptInputMirror {
    pub phase: ShellIntegrationPhase,
    pub trusted: bool,
    pub has_seen_authenticated_prompt: bool,
    pub prompt_id: Option<u64>,
    pub prompt_is_empty: bool,
    pub bash_multiline_replay: bool,
    pub fish_abbreviations: Option<Arc<FishAbbreviationHint>>,
    pub local_reported_directory: Option<Arc<Path>>,
    pub prompt_directory: Option<Arc<(PathBuf, PathBuf)>>,
    pub history_file: Option<Arc<ShellHistoryFile>>,
    pub last_executed_prompt: Option<u64>,
    pub executed_prompt_allows_history: bool,
    pub accepted_history_text: Option<Arc<str>>,
    pub fish_prompt_awaiting_history: Option<u64>,
    pub prompt_awaiting_execution: Option<u64>,
    pub command_cells_overwritten: bool,
    pub shell_revision: u64,
}

fn same_arc_opt<T: ?Sized>(
    a: &Option<Arc<T>>,
    b: &Option<Arc<T>>,
    eq: impl FnOnce(&T, &T) -> bool,
) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

impl PartialEq for PromptInputMirror {
    fn eq(
        &self,
        other: &Self,
    ) -> bool {
        let Self {
            phase,
            trusted,
            has_seen_authenticated_prompt,
            prompt_id,
            prompt_is_empty,
            bash_multiline_replay,
            fish_abbreviations,
            local_reported_directory,
            prompt_directory,
            history_file,
            last_executed_prompt,
            executed_prompt_allows_history,
            accepted_history_text,
            fish_prompt_awaiting_history,
            prompt_awaiting_execution,
            command_cells_overwritten,
            shell_revision,
        } = self;
        *phase == other.phase
            && *trusted == other.trusted
            && *has_seen_authenticated_prompt == other.has_seen_authenticated_prompt
            && *prompt_id == other.prompt_id
            && *prompt_is_empty == other.prompt_is_empty
            && *bash_multiline_replay == other.bash_multiline_replay
            && same_arc_opt(fish_abbreviations, &other.fish_abbreviations, PartialEq::eq)
            && same_arc_opt(
                local_reported_directory,
                &other.local_reported_directory,
                |a, b| a.as_os_str() == b.as_os_str(),
            )
            && same_arc_opt(
                prompt_directory,
                &other.prompt_directory,
                crate::prompt::trust::same_directory_pair,
            )
            && same_arc_opt(
                history_file,
                &other.history_file,
                crate::prompt::trust::same_history_file,
            )
            && *last_executed_prompt == other.last_executed_prompt
            && *executed_prompt_allows_history == other.executed_prompt_allows_history
            && same_arc_opt(
                accepted_history_text,
                &other.accepted_history_text,
                PartialEq::eq,
            )
            && *fish_prompt_awaiting_history == other.fish_prompt_awaiting_history
            && *prompt_awaiting_execution == other.prompt_awaiting_execution
            && *command_cells_overwritten == other.command_cells_overwritten
            && *shell_revision == other.shell_revision
    }
}

impl Eq for PromptInputMirror {}

impl std::fmt::Debug for PromptInputMirror {
    fn fmt(
        &self,
        fmt: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        fmt.debug_struct("PromptInputMirror")
            .field("phase", &self.phase)
            .field("trusted", &self.trusted)
            .field(
                "has_seen_authenticated_prompt",
                &self.has_seen_authenticated_prompt,
            )
            .field("prompt_id", &self.prompt_id)
            .field("prompt_is_empty", &self.prompt_is_empty)
            .field("bash_multiline_replay", &self.bash_multiline_replay)
            .field("fish_abbreviations", &self.fish_abbreviations)
            .field("local_reported_directory", &self.local_reported_directory)
            .field("prompt_directory", &self.prompt_directory)
            .field("history_file", &self.history_file)
            .field("last_executed_prompt", &self.last_executed_prompt)
            .field(
                "executed_prompt_allows_history",
                &self.executed_prompt_allows_history,
            )
            .field(
                "has_accepted_history_text",
                &self.accepted_history_text.is_some(),
            )
            .field(
                "fish_prompt_awaiting_history",
                &self.fish_prompt_awaiting_history,
            )
            .field("prompt_awaiting_execution", &self.prompt_awaiting_execution)
            .field("command_cells_overwritten", &self.command_cells_overwritten)
            .field("shell_revision", &self.shell_revision)
            .finish()
    }
}

pub(crate) fn prompt_is_empty_for_mirror(pane: &PaneCore) -> bool {
    !pane.on_alt_screen()
        && pane.metadata.shell_integration_phase == ShellIntegrationPhase::Command
        && view::shell_prompt_is_empty_pane(pane)
}

impl PromptInputMirror {
    pub(crate) fn capture(pane: &PaneCore) -> Self {
        let trusted = pane.trusted_shell_prompt();
        let (last_executed_prompt, executed_prompt_allows_history) =
            match pane.shell_prompt_trust.history.executed_prompt {
                Some((prompt, allows_history)) => (Some(prompt), allows_history),
                None => (None, false),
            };
        Self {
            phase: pane.metadata.shell_integration_phase,
            trusted,
            has_seen_authenticated_prompt: pane.has_seen_authenticated_shell_prompt(),
            prompt_id: pane.shell_prompt_id(),
            prompt_is_empty: prompt_is_empty_for_mirror(pane),
            bash_multiline_replay: pane.bash_multiline_replay(),
            fish_abbreviations: trusted
                .then(|| pane.shell_prompt_trust.draft.fish_abbreviations.clone())
                .flatten(),
            local_reported_directory: pane.local_reported_directory_shared(),
            prompt_directory: trusted
                .then(|| pane.shell_prompt_trust.draft.directory.clone())
                .flatten(),
            history_file: trusted
                .then(|| pane.shell_prompt_trust.draft.history.clone())
                .flatten(),
            last_executed_prompt,
            executed_prompt_allows_history,
            accepted_history_text: executed_prompt_allows_history
                .then(|| {
                    pane.shell_prompt_trust
                        .history
                        .accepted_history_text
                        .clone()
                })
                .flatten(),
            fish_prompt_awaiting_history: pane.fish_prompt_awaiting_history(),
            prompt_awaiting_execution: pane.shell_prompt_awaiting_execution(),
            command_cells_overwritten: pane.command_cells_overwritten(),
            shell_revision: pane.metadata.shell_revision,
        }
    }

    /// Whether an abbreviation reported by an authenticated Fish prompt may
    /// match `draft`.
    pub fn fish_abbreviation_may_match(
        &self,
        draft: &str,
    ) -> bool {
        self.trusted
            && self
                .fish_abbreviations
                .as_ref()
                .is_some_and(|hint| hint.may_match(draft))
    }

    /// Whether `prompt` was executed and permitted history recording.
    pub fn shell_prompt_allows_history(
        &self,
        prompt: u64,
    ) -> bool {
        self.last_executed_prompt == Some(prompt) && self.executed_prompt_allows_history
    }

    /// Whether `prompt` allowed history recording and any shell-reported
    /// history text matches `command`.
    pub fn shell_prompt_history_matches(
        &self,
        prompt: u64,
        command: &str,
    ) -> bool {
        self.shell_prompt_allows_history(prompt)
            && self
                .accepted_history_text
                .as_deref()
                .is_none_or(|accepted| accepted == command)
    }

    /// The local file URI reported at an authenticated shell prompt.
    pub fn local_reported_directory(&self) -> Option<&Path> {
        self.trusted
            .then_some(self.local_reported_directory.as_deref())
            .flatten()
    }

    /// Logical and physical paths captured by the current authenticated prompt.
    pub fn shell_prompt_directory(&self) -> Option<(&Path, &Path)> {
        self.trusted
            .then_some(self.prompt_directory.as_deref())
            .flatten()
            .map(|(logical, physical)| (logical.as_path(), physical.as_path()))
    }

    /// Prefer the physical path captured by the hook for filesystem operations.
    pub fn shell_filesystem_directory(&self) -> Option<&Path> {
        self.shell_prompt_directory()
            .map(|(_, physical)| physical)
            .or_else(|| self.local_reported_directory())
    }

    /// Effective history file path reported by the local shell.
    pub fn shell_prompt_history_path(&self) -> Option<&Path> {
        self.shell_prompt_history_file()?.path()
    }

    /// Effective history file or disabled state reported by the local shell.
    pub fn shell_prompt_history_file(&self) -> Option<&ShellHistoryFile> {
        self.trusted
            .then_some(self.history_file.as_deref())
            .flatten()
    }
}

/// Replicated DEC locator filter rectangle configured by `DECEFR` (`CSI ... '
/// w`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocatorFilterMirror {
    OnEntry,
    Bounds {
        top: u32,
        left: u32,
        bottom: u32,
        right: u32,
    },
}

/// Replicated DEC locator event subscription and filter state (`DECSLE` /
/// `DECEFR`).
///
/// DEC locator events (`MouseTracking::Locator`) are stateful (tracking
/// last position, pressed button mask, one-shot disarm, and filter
/// consumption), so actual locator reports are applied on the canonical pane
/// via [`crate::apply_host_input`], which signals
/// [`crate::HostInputEffects::input_mirror_changed`] whenever host input
/// mutates replicated mode, pointer, or locator state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocatorMirror {
    pub report_press: bool,
    pub report_release: bool,
    pub filter: Option<LocatorFilterMirror>,
    /// Monotonic counter incremented when a recorded locator position is
    /// cleared (for example, by resize, pointer leave, or mode reset).
    pub reset_epoch: u64,
}

/// Read-only snapshot of all terminal and view state needed for zero-RTT
/// frontend input routing.
///
/// Frontends consume `InputMirror` directly to decide keyboard encoding
/// (keyboard lock, auto-repeat, Kitty flags, `modifyOtherKeys`, DEC UDKs,
/// local function keys, DEC modifier reports), mouse/paste/focus routing,
/// DEC locator subscriptions, search/selection ownership, and command-editor
/// prompt integration without borrowing live VTE state.
///
/// Viewport-to-host mouse row mapping lives on [`crate::TermSnapshot`]
/// (`host_mouse_rows`) rather than here, because mouse clicks project against
/// the rendered frame layout that snapshot capture already computes. Capturing
/// `InputMirror` performs zero heap allocations (cloning shared `Arc` handles
/// for UDK tables and prompt metadata) and runs in O(1) time except when the
/// cursor sits at the command start of an active primary-screen `OSC 133`
/// prompt, where `prompt.prompt_is_empty` scans that single row
/// (`O(viewport_cols)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputMirror {
    pub keyboard_locked: bool,
    pub decarm: bool,
    pub local_echo: bool,
    pub keyboard_modes: KeyboardModes,
    pub udk: UdkMirror,
    pub mouse_tracking: MouseTracking,
    pub mouse_encoding: MouseEncoding,
    pub locator: LocatorMirror,
    pub reports_shift_mouse: bool,
    pub alternate_scroll: bool,
    pub sgr_pixel_origin: SgrPixelOrigin,
    pub focus_reporting: bool,
    pub pointer: cursor_icon::CursorIcon,
    pub bracketed_paste: bool,
    pub paste_events: bool,
    pub paste_scope: clip41::mime::PasteScope,
    pub on_alt_screen: bool,
    pub notifications_enabled: bool,
    pub search_active: bool,
    pub has_selection: bool,
    /// Whether any live selection exists (including an empty single-cell drag
    /// anchor before pointer motion expands it).
    pub has_selection_anchor: bool,
    pub viewport_offset: u32,
    pub host_resize_epoch: u64,
    /// Monotonic counter incremented on every host- or protocol-driven
    /// geometry change (grid resize, cell dimensions, DECCOLM, status line).
    pub geometry_generation: u64,
    pub viewport_cols: u32,
    pub viewport_rows: u32,
    pub total_rows: u32,
    pub status_line_row: Option<u32>,
    pub synchronized_update_since: Option<utils41::Instant>,
    pub prompt: PromptInputMirror,
}

impl InputMirror {
    /// Capture an [`InputMirror`] for one [`PaneCore`] and attached
    /// [`ClientView`]. Returns `None` if `view` does not belong to `pane`.
    pub fn capture(
        pane: &PaneCore,
        view: &ClientView,
    ) -> Option<Self> {
        if !view.belongs_to_pane(pane) {
            return None;
        }
        Some(Self::capture_unchecked(pane, view))
    }

    pub(crate) fn capture_pane(pane: &PaneCore) -> Self {
        Self {
            keyboard_locked: pane.modes.keyboard_locked,
            decarm: pane.modes.decarm,
            local_echo: pane.modes.local_echo,
            keyboard_modes: pane.keyboard_modes(),
            udk: UdkMirror::capture(pane),
            mouse_tracking: pane.modes.mouse_tracking,
            mouse_encoding: pane.modes.mouse_encoding,
            locator: pane.modes.locator.mirror(),
            reports_shift_mouse: pane.modes.reports_shift_mouse(),
            alternate_scroll: pane.modes.alternate_scroll,
            sgr_pixel_origin: pane.sgr_pixel_origin,
            focus_reporting: pane.modes.focus_reporting,
            pointer: pane.modes.pointer,
            bracketed_paste: pane.modes.bracketed_paste,
            paste_events: pane.paste_events_enabled(),
            paste_scope: pane.paste_scope(),
            on_alt_screen: pane.on_alt_screen(),
            notifications_enabled: pane.protocol.feature_permissions.notifications,
            search_active: false,
            has_selection: false,
            has_selection_anchor: false,
            viewport_offset: 0,
            host_resize_epoch: 0,
            geometry_generation: pane.geometry_generation,
            viewport_cols: pane.viewport.cols,
            viewport_rows: pane.viewport.rows,
            total_rows: screen::total_rows(&pane.active, &pane.viewport),
            status_line_row: screen::status_line_row(&pane.active).map(|_| pane.viewport.rows),
            synchronized_update_since: pane.modes.synchronized_update_since(),
            prompt: PromptInputMirror::capture(pane),
        }
    }

    pub(crate) fn capture_unchecked(
        pane: &PaneCore,
        view: &ClientView,
    ) -> Self {
        debug_assert!(view.belongs_to_pane(pane));
        Self {
            search_active: view.search().is_active(),
            has_selection: view.has_selection(),
            has_selection_anchor: view.selection().is_some(),
            viewport_offset: view.viewport_offset(pane),
            host_resize_epoch: view.host_resize_epoch,
            ..Self::capture_pane(pane)
        }
    }

    /// Look up the programmed byte sequence for a DEC UDK selector.
    pub fn user_defined_key(
        &self,
        selector: u16,
    ) -> Option<&[u8]> {
        self.udk.user_defined_key(selector)
    }

    /// Return the configured local-function-key control for F1..=F4 (`1..=4`).
    pub fn local_function_key_control(
        &self,
        selector: u16,
    ) -> Option<LocalFunctionKeyControl> {
        self.udk.local_function_key_control(selector)
    }

    /// Return the configured DEC modifier-key control for `key`.
    pub fn modifier_key_control(
        &self,
        key: DecModifierKey,
    ) -> ModifierKeyControl {
        self.udk.modifier_key_control(key)
    }

    /// Encode a DEC modifier-key report using this mirror's C1 control mode.
    pub fn dec_modifier_key_report(
        &self,
        key: DecModifierKey,
        pressed: bool,
    ) -> Option<Vec<u8>> {
        self.udk
            .dec_modifier_key_report(self.keyboard_modes.c1, key, pressed)
    }
}

/// Lock-free publisher for [`InputMirror`] updates from the terminal owner.
///
/// `Clone` is transitional while host-side mutations still share `Terminal`
/// behind a mutex; taking `&Terminal` in [`Self::publish`] requires callers to
/// hold the terminal lock across capture and store so updates remain strictly
/// ordered.
#[derive(Clone, Debug)]
pub struct InputMirrorPublisher {
    shared: Arc<ArcSwap<InputMirror>>,
}

impl InputMirrorPublisher {
    /// Capture and publish the latest [`InputMirror`] if it changed since the
    /// last published value. Returns `true` when a new mirror was stored.
    pub fn publish(
        &self,
        terminal: &Terminal,
    ) -> bool {
        let next = terminal.input_mirror();
        if next == **self.shared.load() {
            return false;
        }
        self.shared.store(Arc::new(next));
        true
    }

    /// Create a wait-free reader for this publisher's latest [`InputMirror`].
    pub fn reader(&self) -> InputMirrorReader {
        InputMirrorReader {
            shared: Arc::clone(&self.shared),
        }
    }
}

/// Wait-free frontend handle for reading the latest published [`InputMirror`].
///
/// The parser worker publishes updates after every completed parse slice and
/// before delivering host effects. Frontends intentionally route input against
/// the latest published mirror without blocking on an in-flight parse slice,
/// because unrendered PTY output is already asynchronous with respect to user
/// input.
#[derive(Clone, Debug)]
pub struct InputMirrorReader {
    shared: Arc<ArcSwap<InputMirror>>,
}

impl InputMirrorReader {
    /// Load the latest published [`InputMirror`] without blocking or taking a
    /// terminal lock.
    pub fn load(&self) -> Arc<InputMirror> {
        self.shared.load_full()
    }
}

/// Create a paired lock-free publisher and reader seeded from `terminal`.
pub fn input_mirror_channel(terminal: &Terminal) -> (InputMirrorPublisher, InputMirrorReader) {
    let shared = Arc::new(ArcSwap::from_pointee(terminal.input_mirror()));
    let reader = InputMirrorReader {
        shared: Arc::clone(&shared),
    };
    (InputMirrorPublisher { shared }, reader)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    fn channel_seeds_deduplicates_and_publishes_changes() {
        let mut term = TestTerm::new_80x24();
        let (publisher, reader) = input_mirror_channel(&term.inner);

        let initial = reader.load();
        assert!(!initial.bracketed_paste);
        assert!(!publisher.publish(&term.inner));
        assert!(Arc::ptr_eq(&initial, &reader.load()));

        term.process(b"\x1b[?2004h");
        assert!(publisher.publish(&term.inner));
        let updated = reader.load();
        assert!(updated.bracketed_paste);
        assert!(!Arc::ptr_eq(&initial, &updated));

        assert!(!publisher.publish(&term.inner));
        assert!(Arc::ptr_eq(&updated, &reader.load()));
    }
}
