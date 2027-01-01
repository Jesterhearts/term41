//! User-configurable keybindings.
//!
//! A binding maps a `(modifiers, key)` pair to an [`Action`]. The default set
//! provides the built-in shortcuts (Shift+PageUp/Down for scrollback,
//! Ctrl+Shift+C/V for clipboard, and so on). By default, a `keybindings` array
//! in `config.toml` replaces the built-in shortcuts wholesale. Setting
//! `merge_keybindings = true` merges configured entries on top of the defaults,
//! and setting `action = "None"` (or `"Unbind"`) disables an individual
//! shortcut. Add new actions by extending [`Action`] and handling them in
//! `App::run_action`.

use std::str::FromStr;

use serde::Deserialize;
use strum::IntoEnumIterator;

/// Things a keybinding can do. Renamed only with care - the names appear
/// verbatim in `config.toml` (`action = "ScrollPageUp"`), so changing one
/// silently breaks user configs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, strum::EnumIter)]
pub enum Action {
    /// Scroll the viewport one screenful into history.
    ScrollPageUp,
    /// Scroll the viewport one screenful back toward live.
    ScrollPageDown,
    /// Copy the active selection to the system clipboard.
    Copy,
    /// Paste the system clipboard at the cursor.
    Paste,
    /// Open the search-in-scrollback bar. Subsequent keystrokes type into
    /// the search query until Escape closes it; Enter / Shift+Enter step
    /// through the match list. Ctrl+R toggles regex mode (Alt+R also toggles
    /// it on layouts where Alt+R does not produce text).
    OpenSearch,
    /// Open the search-in-scrollback bar in regular expression mode. Unbound
    /// by default.
    OpenRegexSearch,
    /// Scroll the viewport to the previous OSC 133 shell-integration prompt
    /// (the one above the current viewport top). Silent no-op when no
    /// earlier prompt exists, so the binding doesn't flash on sessions
    /// without shell integration.
    ScrollPrevPrompt,
    /// Scroll the viewport to the next OSC 133 prompt (below the current
    /// viewport top).
    ScrollNextPrompt,
    /// Jump to an iTerm2 bookmark above the viewport.
    ScrollPrevMark,
    /// Jump to an iTerm2 bookmark below the top of the viewport.
    ScrollNextMark,
    /// Jump to the previous completed shell-integration command whose exit
    /// status was non-zero. Unbound by default.
    JumpToPreviousFailed,
    /// Jump to the previous shell-integration command. Unbound by default.
    JumpToPreviousCommand,
    /// Jump to the previous completed shell-integration command whose exit
    /// status was zero. Unbound by default.
    JumpToPreviousSuccessful,
    /// Open a window in this process with a new shell in the current session's
    /// directory.
    #[serde(alias = "OpenNewWindow")]
    OpenWindow,
    /// Move the current session into a new window.
    MoveTabToNewWindow,
    /// Choose an existing window for the current session.
    MoveTabToWindow,
    /// Open a new tab in the current window. The new session inherits the
    /// active tab's working directory (via OSC 7) when available.
    NewTab,
    /// Split the active pane side by side, opening a new pane to the right.
    SplitRight,
    /// Split the active pane top to bottom, opening a new pane below.
    SplitDown,
    /// Close the active pane. If it is the only pane in its tab, close the tab.
    ClosePane,
    /// Move focus to the nearest split pane to the left.
    FocusPaneLeft,
    /// Move focus to the nearest split pane to the right.
    FocusPaneRight,
    /// Move focus to the nearest split pane above.
    FocusPaneUp,
    /// Move focus to the nearest split pane below.
    FocusPaneDown,
    /// Cycle focus to the next split pane in traversal order. Unbound by
    /// default.
    FocusNextPane,
    /// Cycle focus to the previous split pane in traversal order. Unbound by
    /// default.
    FocusPrevPane,
    /// Move the active pane's horizontal split boundary left.
    ResizePaneLeft,
    /// Move the active pane's horizontal split boundary right.
    ResizePaneRight,
    /// Move the active pane's vertical split boundary up.
    ResizePaneUp,
    /// Move the active pane's vertical split boundary down.
    ResizePaneDown,
    /// Temporarily expand the active split pane to fill the tab, or restore the
    /// split.
    TogglePaneZoom,
    /// Reset split ratios in the active tab to equal sizes. Unbound by default.
    EqualizePanes,
    /// Detach the active split pane into its own tab. Unbound by default.
    BreakPaneToTab,
    /// Close the active tab. If it's the last tab, close the window.
    CloseActiveTab,
    /// Close the current window and all its tabs.
    CloseWindow,
    /// Review and close all windows in this process.
    QuitApplication,
    /// Review and confirm deferred history limit reductions.
    ApplyHistoryLimits,
    /// Switch to the next tab (wraps around).
    NextTab,
    /// Switch to the previous tab (wraps around).
    PrevTab,
    /// Read an image from the system clipboard, persist it to the data
    /// directory, and apply it as the active background. Overrides any
    /// `background_image` from config until cleared. Bells if the
    /// clipboard doesn't hold image data so the user knows the action ran
    /// but had nothing to paste.
    PasteAsBackground,
    /// Delete the persisted pasted background and revert to the
    /// `background_image` from config (or none, if unset). Silent no-op
    /// when no pasted background exists.
    ClearPastedBackground,
    /// Start or stop recording PTY output to a temporary `.rec` file.
    ToggleOutputRecording,
    /// Cycle legacy emoji compatibility handling: auto -> off -> on -> auto.
    CycleEmojiCompatibility,
    /// Toggle the terminal-local command editor for the current runtime
    /// session. Does not rewrite config.
    ToggleCommandEditor,
    /// Open the command palette.
    OpenCommandPalette,
    /// Apply a process-wide filter without editing config.toml.
    #[strum(disabled)]
    SetLogLevel(log::LevelFilter),
    /// Clear the override and use RUST_LOG or the configured level.
    RestoreLogLevel,
    /// Clear all persistent command history. Unbound by default.
    ClearAllHistory,
    /// Clear persistent command history for the current directory. Unbound
    /// by default.
    ClearDirectoryHistory,
    /// Open a searchable persistent-history deletion view. Unbound by default.
    ClearHistoryEntries,
    /// Save the current workspace layout and working directories to the default
    /// slot. Unbound by default.
    SaveWorkspaceLayout,
    /// Save the current workspace layout and working directories to a named
    /// slot. Unbound by default.
    SaveWorkspaceLayoutAs,
    /// Restore the latest saved workspace layout. Unbound by default.
    RestoreWorkspaceLayout,
    /// Choose a saved workspace layout slot to restore. Unbound by default.
    RestoreWorkspaceLayoutFromSlot,
    /// Choose a saved workspace layout slot to delete. Unbound by default.
    DeleteWorkspaceLayout,
}

struct ActionMeta {
    label: &'static str,
    repeats_on_hold: bool,
}

const fn meta(
    label: &'static str,
    repeats_on_hold: bool,
) -> ActionMeta {
    ActionMeta {
        label,
        repeats_on_hold,
    }
}

impl Action {
    pub fn repeats_on_hold(self) -> bool {
        self.meta().repeats_on_hold
    }

    /// Actions shown by the command palette. This intentionally excludes
    /// [`Action::OpenCommandPalette`] because opening the palette from inside
    /// itself is not a useful command.
    pub fn command_palette_actions() -> Vec<Action> {
        Self::iter()
            .filter(|action| *action != Action::OpenCommandPalette)
            .chain(log::LevelFilter::iter().map(Self::SetLogLevel))
            .collect()
    }

    pub fn palette_label(self) -> &'static str {
        self.meta().label
    }

    const fn meta(self) -> ActionMeta {
        match self {
            Self::ScrollPageUp => meta("Scroll page up", true),
            Self::ScrollPageDown => meta("Scroll page down", true),
            Self::Copy => meta("Copy", false),
            Self::Paste => meta("Paste", false),
            Self::OpenSearch => meta("Open search", false),
            Self::OpenRegexSearch => meta("Open regex search", false),
            Self::ScrollPrevPrompt => meta("Scroll to previous prompt", true),
            Self::ScrollNextPrompt => meta("Scroll to next prompt", true),
            Self::ScrollPrevMark => meta("Scroll to previous mark", true),
            Self::ScrollNextMark => meta("Scroll to next mark", true),
            Self::JumpToPreviousFailed => meta("Jump to previous failed", true),
            Self::JumpToPreviousCommand => meta("Jump to previous command", true),
            Self::JumpToPreviousSuccessful => meta("Jump to previous successful", true),
            Self::OpenWindow => meta("Open new window", false),
            Self::MoveTabToNewWindow => meta("Move Tab to New Window", false),
            Self::MoveTabToWindow => meta("Move Tab to Window", false),
            Self::NewTab => meta("New tab", false),
            Self::SplitRight => meta("Split pane right", false),
            Self::SplitDown => meta("Split pane down", false),
            Self::ClosePane => meta("Close pane", false),
            Self::FocusPaneLeft => meta("Focus pane left", true),
            Self::FocusPaneRight => meta("Focus pane right", true),
            Self::FocusPaneUp => meta("Focus pane up", true),
            Self::FocusPaneDown => meta("Focus pane down", true),
            Self::FocusNextPane => meta("Focus next pane", true),
            Self::FocusPrevPane => meta("Focus previous pane", true),
            Self::ResizePaneLeft => meta("Resize pane left", true),
            Self::ResizePaneRight => meta("Resize pane right", true),
            Self::ResizePaneUp => meta("Resize pane up", true),
            Self::ResizePaneDown => meta("Resize pane down", true),
            Self::TogglePaneZoom => meta("Toggle pane zoom", false),
            Self::EqualizePanes => meta("Equalize pane sizes", false),
            Self::BreakPaneToTab => meta("Move pane to new tab", false),
            Self::CloseActiveTab => meta("Close active tab", false),
            Self::CloseWindow => meta("Close window", false),
            Self::QuitApplication => meta("Quit application", false),
            Self::ApplyHistoryLimits => meta("Apply history limits", false),
            Self::NextTab => meta("Next tab", true),
            Self::PrevTab => meta("Previous tab", true),
            Self::PasteAsBackground => meta("Paste as background", false),
            Self::ClearPastedBackground => meta("Clear pasted background", false),
            Self::ToggleOutputRecording => meta("Toggle output recording", false),
            Self::CycleEmojiCompatibility => meta("Cycle emoji compatibility", false),
            Self::ToggleCommandEditor => meta("Toggle command editor", false),
            Self::OpenCommandPalette => meta("Open command palette", false),
            Self::SetLogLevel(level) => meta(
                match level {
                    log::LevelFilter::Off => "Set log level to off",
                    log::LevelFilter::Error => "Set log level to error",
                    log::LevelFilter::Warn => "Set log level to warn",
                    log::LevelFilter::Info => "Set log level to info",
                    log::LevelFilter::Debug => "Set log level to debug",
                    log::LevelFilter::Trace => "Set log level to trace",
                },
                false,
            ),
            Self::RestoreLogLevel => meta("Restore default log level", false),
            Self::ClearAllHistory => meta("Clear all history...", false),
            Self::ClearDirectoryHistory => meta("Clear directory history...", false),
            Self::ClearHistoryEntries => meta("Clear history entries...", false),
            Self::SaveWorkspaceLayout => meta("Save workspace layout", false),
            Self::SaveWorkspaceLayoutAs => meta("Save workspace layout as:", false),
            Self::RestoreWorkspaceLayout => meta("Restore workspace layout", false),
            Self::RestoreWorkspaceLayoutFromSlot => {
                meta("Restore workspace layout from slot...", false)
            }
            Self::DeleteWorkspaceLayout => meta("Delete saved workspace layout...", false),
        }
    }
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct KeyModifiers: u8 {
        const SHIFT = 1 << 0;
        const CONTROL = 1 << 1;
        const ALT = 1 << 2;
        const SUPER = 1 << 3;
    }
}

#[cfg(feature = "winit")]
impl From<winit::keyboard::ModifiersState> for KeyModifiers {
    fn from(mods: winit::keyboard::ModifiersState) -> Self {
        let mut result = Self::empty();
        result.set(Self::SHIFT, mods.shift_key());
        result.set(Self::CONTROL, mods.control_key());
        result.set(Self::ALT, mods.alt_key());
        result.set(Self::SUPER, mods.super_key());
        result
    }
}

macro_rules! named_keys {
    ($($key:ident),+; $($function:ident),+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum NamedKey {
            $($key,)+
            $($function,)+
        }

        impl NamedKey {
            fn function(number: u32) -> Option<Self> {
                const KEYS: &[NamedKey] = &[$(NamedKey::$function),+];
                KEYS.get(number.checked_sub(1)? as usize).copied()
            }

            #[cfg(feature = "winit")]
            fn from_winit(key: winit::keyboard::NamedKey) -> Option<Self> {
                use winit::keyboard::NamedKey as WinitKey;

                match key {
                    $(WinitKey::$key => Some(Self::$key),)+
                    $(WinitKey::$function => Some(Self::$function),)+
                    _ => None,
                }
            }
        }
    };
}

named_keys!(
    PageUp, PageDown, Home, End, Enter, Tab, Escape, Backspace, Space,
    ArrowLeft, ArrowRight, ArrowUp, ArrowDown, Delete, Insert;
    F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12, F13, F14, F15, F16, F17,
    F18, F19, F20, F21, F22, F23, F24, F25, F26, F27, F28, F29, F30, F31, F32,
    F33, F34, F35
);

/// A named key or the single character it produces. Character matching
/// ignores case, so `Ctrl+V` and `Ctrl+v` resolve identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySpec {
    Named(NamedKey),
    Char(char),
}

/// One validated keybinding entry: maps a `(key, mods)` combination to an
/// [`Action`], or `None` to explicitly unbind the shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keybinding {
    pub key: KeySpec,
    pub mods: KeyModifiers,
    pub action: Option<Action>,
}

#[derive(Deserialize)]
enum UnbindMarker {
    #[serde(alias = "Unbind")]
    None,
}

fn deserialize_keybinding_action<'de, D>(deserializer: D) -> Result<Option<Action>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = toml::Value::deserialize(deserializer)?;
    if UnbindMarker::deserialize(value.clone()).is_ok() {
        return Ok(None);
    }
    Action::deserialize(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Default, Clone)]
pub struct Keybindings {
    bindings: Vec<Keybinding>,
}

impl Keybindings {
    /// The default shortcuts listed in CONFIGURATION.md.
    pub fn defaults() -> Self {
        use KeySpec::Char;
        use KeySpec::Named;

        let shift = KeyModifiers::SHIFT;
        let ctrl = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;
        let ctrl_shift = ctrl | shift;
        let ctrl_alt = ctrl | alt;
        let ctrl_alt_shift = ctrl | alt | shift;
        let alt_shift = alt | shift;
        let bindings = [
            (shift, Named(NamedKey::PageUp), Action::ScrollPageUp),
            (shift, Named(NamedKey::PageDown), Action::ScrollPageDown),
            (ctrl_shift, Char('c'), Action::Copy),
            (ctrl_shift, Char('v'), Action::Paste),
            (ctrl_shift, Char('f'), Action::OpenSearch),
            (
                ctrl_shift,
                Named(NamedKey::ArrowUp),
                Action::ScrollPrevPrompt,
            ),
            (
                ctrl_shift,
                Named(NamedKey::ArrowDown),
                Action::ScrollNextPrompt,
            ),
            (ctrl_shift, Char('n'), Action::OpenWindow),
            (ctrl_shift, Char('t'), Action::NewTab),
            (ctrl_shift, Char('o'), Action::SplitRight),
            (ctrl_shift, Char('e'), Action::SplitDown),
            (alt_shift, Char('w'), Action::ClosePane),
            (ctrl_alt, Named(NamedKey::ArrowLeft), Action::FocusPaneLeft),
            (
                ctrl_alt,
                Named(NamedKey::ArrowRight),
                Action::FocusPaneRight,
            ),
            (ctrl_alt, Named(NamedKey::ArrowUp), Action::FocusPaneUp),
            (ctrl_alt, Named(NamedKey::ArrowDown), Action::FocusPaneDown),
            (
                ctrl_alt_shift,
                Named(NamedKey::ArrowLeft),
                Action::ResizePaneLeft,
            ),
            (
                ctrl_alt_shift,
                Named(NamedKey::ArrowRight),
                Action::ResizePaneRight,
            ),
            (
                ctrl_alt_shift,
                Named(NamedKey::ArrowUp),
                Action::ResizePaneUp,
            ),
            (
                ctrl_alt_shift,
                Named(NamedKey::ArrowDown),
                Action::ResizePaneDown,
            ),
            (ctrl_shift, Char('z'), Action::TogglePaneZoom),
            (ctrl_shift, Char('w'), Action::CloseActiveTab),
            (ctrl, Named(NamedKey::PageDown), Action::NextTab),
            (ctrl, Named(NamedKey::PageUp), Action::PrevTab),
            (ctrl_shift, Char('b'), Action::PasteAsBackground),
            // Backspace clears the background without taking another letter
            // shortcut.
            (
                ctrl_shift,
                Named(NamedKey::Backspace),
                Action::ClearPastedBackground,
            ),
            (alt_shift, Char('r'), Action::ToggleOutputRecording),
            (alt_shift, Char('l'), Action::CycleEmojiCompatibility),
            (ctrl_shift, Char('d'), Action::ToggleCommandEditor),
            (ctrl_shift, Char('p'), Action::OpenCommandPalette),
        ]
        .into_iter()
        .map(|(mods, key, action)| Keybinding {
            key,
            mods,
            action: Some(action),
        })
        .collect();
        Self { bindings }
    }

    /// Use exactly the configured bindings without built-in defaults.
    ///
    /// Entries are evaluated in order and the first match wins, including
    /// explicit unbinds (`action: None`). An empty list disables shortcuts.
    pub fn from_config(bindings: Vec<Keybinding>) -> Self {
        Self { bindings }
    }

    /// Merge configured bindings on top of [`Keybindings::defaults`].
    ///
    /// Configured entries are evaluated ahead of the defaults so they override
    /// or unbind matching defaults.
    pub fn merged_with_defaults(mut bindings: Vec<Keybinding>) -> Self {
        bindings.extend(Self::defaults().bindings);
        Self { bindings }
    }

    /// Return the first matching entry's action for a desktop key event:
    /// `None` when no entry matched, `Some(None)` when an explicit unbind
    /// matched, and `Some(Some(action))` when a bound action matched.
    #[cfg(feature = "winit")]
    pub fn lookup_match(
        &self,
        key: &winit::keyboard::Key,
        mods: winit::keyboard::ModifiersState,
    ) -> Option<Option<Action>> {
        use winit::keyboard::Key;

        let key = match key {
            Key::Named(key) => KeySpec::Named(NamedKey::from_winit(*key)?),
            Key::Character(text) => {
                let mut chars = text.chars();
                let first = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                KeySpec::Char(first)
            }
            _ => return None,
        };
        self.lookup_key_match(&key, mods.into())
    }

    /// Return the first matching binding for a desktop key event.
    #[cfg(feature = "winit")]
    pub fn lookup(
        &self,
        key: &winit::keyboard::Key,
        mods: winit::keyboard::ModifiersState,
    ) -> Option<Action> {
        self.lookup_match(key, mods).flatten()
    }

    /// Return the first matching entry's action for a key and modifier set:
    /// `None` when no entry matched, `Some(None)` when an explicit unbind
    /// matched, and `Some(Some(action))` when a bound action matched.
    pub fn lookup_key_match(
        &self,
        key: &KeySpec,
        mods: KeyModifiers,
    ) -> Option<Option<Action>> {
        self.bindings
            .iter()
            .find(|binding| combo_matches(binding.mods, &binding.key, mods, key))
            .map(|binding| binding.action)
    }

    /// Return the first matching binding for a key and modifier set.
    pub fn lookup_key(
        &self,
        key: &KeySpec,
        mods: KeyModifiers,
    ) -> Option<Action> {
        self.lookup_key_match(key, mods).flatten()
    }
}

fn combo_matches(
    left_mods: KeyModifiers,
    left_key: &KeySpec,
    right_mods: KeyModifiers,
    right_key: &KeySpec,
) -> bool {
    left_mods == right_mods && keys_match(left_key, right_key)
}

fn keys_match(
    want: &KeySpec,
    got: &KeySpec,
) -> bool {
    match (want, got) {
        (KeySpec::Char(want), KeySpec::Char(got)) => {
            got.to_lowercase().eq(want.to_lowercase()) || got.to_uppercase().eq(want.to_uppercase())
        }
        _ => want == got,
    }
}

/// Wire format for a single keybinding entry: `keys = "Ctrl+Shift+V"`.
/// Parsed via [`Keybinding::from_config_entry`] so the TOML side stays a
/// plain string-bag and all validation lives in one place.
#[derive(Deserialize)]
pub struct KeybindingConfig {
    pub keys: String,
    #[serde(deserialize_with = "deserialize_keybinding_action")]
    pub action: Option<Action>,
}

impl Keybinding {
    /// Parse a shortcut string such as `"Ctrl+Shift+V"` and bind it to an
    /// [`Action`].
    pub fn parse(
        keys: &str,
        action: Action,
    ) -> Result<Self, String> {
        let (key, mods) = parse_key_combo(keys)?;
        Ok(Self {
            key,
            mods,
            action: Some(action),
        })
    }

    /// Parse a shortcut string and mark it as explicitly unbound.
    pub fn unbind(keys: &str) -> Result<Self, String> {
        let (key, mods) = parse_key_combo(keys)?;
        Ok(Self {
            key,
            mods,
            action: None,
        })
    }

    /// Convert a parsed config entry into a validated [`Keybinding`].
    /// Errors are descriptive so a typo in `config.toml` shows the offending
    /// token.
    pub fn from_config_entry(entry: KeybindingConfig) -> Result<Self, String> {
        let (key, mods) = parse_key_combo(&entry.keys)?;
        Ok(Self {
            key,
            mods,
            action: entry.action,
        })
    }
}

/// Parse `Ctrl+Shift+V`-style strings into a `(key, mods)` pair. Modifier
/// names are case-insensitive; the trailing token is the key. Use `+` or
/// `Ctrl++` for a literal plus as the key. Empty input and unknown tokens
/// return `Err`.
fn parse_key_combo(s: &str) -> Result<(KeySpec, KeyModifiers), String> {
    let parts: Vec<&str> = s.split('+').map(str::trim).collect();
    let (key_part, mod_parts) = match parts.as_slice() {
        [mod_parts @ .., "", ""] => ("+", mod_parts),
        _ => {
            let (key_part, mod_parts) = parts.split_last().expect("split always yields a token");
            (*key_part, mod_parts)
        }
    };
    if key_part.is_empty() || mod_parts.iter().any(|part| part.is_empty()) {
        return Err(format!("empty token in keybinding {s:?}"));
    }
    let mut mods = KeyModifiers::empty();
    for part in mod_parts {
        mods |= parse_modifier(part)?;
    }
    let key = KeySpec::from_str(key_part)?;
    Ok((key, mods))
}

fn parse_modifier(s: &str) -> Result<KeyModifiers, String> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => KeyModifiers::CONTROL,
        "shift" => KeyModifiers::SHIFT,
        "alt" | "option" => KeyModifiers::ALT,
        "super" | "cmd" | "command" | "meta" | "win" => KeyModifiers::SUPER,
        other => return Err(format!("unknown modifier {other:?}")),
    })
}

impl FromStr for KeySpec {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let lower = s.to_ascii_lowercase();
        Ok(match lower.as_str() {
            "pageup" | "page_up" => KeySpec::Named(NamedKey::PageUp),
            "pagedown" | "page_down" => KeySpec::Named(NamedKey::PageDown),
            "home" => KeySpec::Named(NamedKey::Home),
            "end" => KeySpec::Named(NamedKey::End),
            "enter" | "return" => KeySpec::Named(NamedKey::Enter),
            "tab" => KeySpec::Named(NamedKey::Tab),
            "escape" | "esc" => KeySpec::Named(NamedKey::Escape),
            "backspace" => KeySpec::Named(NamedKey::Backspace),
            "space" => KeySpec::Named(NamedKey::Space),
            "left" | "arrowleft" => KeySpec::Named(NamedKey::ArrowLeft),
            "right" | "arrowright" => KeySpec::Named(NamedKey::ArrowRight),
            "up" | "arrowup" => KeySpec::Named(NamedKey::ArrowUp),
            "down" | "arrowdown" => KeySpec::Named(NamedKey::ArrowDown),
            "delete" | "del" => KeySpec::Named(NamedKey::Delete),
            "insert" | "ins" => KeySpec::Named(NamedKey::Insert),
            f if f.starts_with('f')
                && f[1..].chars().all(|c| c.is_ascii_digit())
                && !f[1..].is_empty() =>
            {
                let n: u32 = f[1..]
                    .parse()
                    .map_err(|e| format!("invalid F-key number in {s:?}: {e}"))?;
                KeySpec::Named(
                    NamedKey::function(n)
                        .ok_or_else(|| format!("unsupported function key {s:?}"))?,
                )
            }
            other if other.chars().count() == 1 => {
                // Retain the configured character. Case is handled at lookup.
                KeySpec::Char(s.chars().next().expect("single char by guard"))
            }
            other => return Err(format!("unknown key {other:?}")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(
        keys: &str,
        action: Action,
    ) -> Keybinding {
        Keybinding::parse(keys, action).expect("valid keybinding")
    }

    fn unbind(keys: &str) -> Keybinding {
        Keybinding::unbind(keys).expect("valid unbind")
    }

    #[test]
    fn parse_keybindings_valid_and_invalid() {
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;

        for (spec, action, expected_mods, expected_key) in [
            (
                "Ctrl+Shift+V",
                Action::Paste,
                ctrl_shift,
                KeySpec::Char('V'),
            ),
            (
                "Shift+PageUp",
                Action::ScrollPageUp,
                KeyModifiers::SHIFT,
                KeySpec::Named(NamedKey::PageUp),
            ),
            (
                "F1",
                Action::Copy,
                KeyModifiers::empty(),
                KeySpec::Named(NamedKey::F1),
            ),
            (
                "Control+a",
                Action::Copy,
                KeyModifiers::CONTROL,
                KeySpec::Char('a'),
            ),
            (
                "Cmd+a",
                Action::Copy,
                KeyModifiers::SUPER,
                KeySpec::Char('a'),
            ),
            (
                "Ctrl+Alt+F",
                Action::JumpToPreviousFailed,
                ctrl_alt,
                KeySpec::Char('F'),
            ),
            (
                "Ctrl+Shift+R",
                Action::OpenRegexSearch,
                ctrl_shift,
                KeySpec::Char('R'),
            ),
        ] {
            let binding = cfg(spec, action);
            assert_eq!(binding.mods, expected_mods, "{spec}");
            assert_eq!(binding.key, expected_key, "{spec}");
            assert_eq!(binding.action, Some(action), "{spec}");
        }

        for invalid in ["Ctrl++V", "Hyper+a"] {
            assert!(
                Keybinding::from_config_entry(KeybindingConfig {
                    keys: invalid.into(),
                    action: Some(Action::Paste),
                })
                .is_err(),
                "{invalid}"
            );
        }
    }

    #[cfg(feature = "winit")]
    #[test]
    fn desktop_lookup_converts_supported_keys_and_modifiers() {
        use winit::keyboard::Key;
        use winit::keyboard::ModifiersState;
        use winit::keyboard::NamedKey as WinitKey;

        let bindings = Keybindings::from_config(vec![
            cfg("Ctrl+Alt+Shift+Super+F35", Action::Copy),
            cfg("Shift+V", Action::Paste),
        ]);
        let mods = ModifiersState::CONTROL
            | ModifiersState::ALT
            | ModifiersState::SHIFT
            | ModifiersState::SUPER;
        assert_eq!(
            bindings.lookup(&Key::Named(WinitKey::F35), mods),
            Some(Action::Copy)
        );
        assert_eq!(bindings.lookup(&Key::Named(WinitKey::F34), mods), None);
        assert_eq!(bindings.lookup(&Key::Named(WinitKey::CapsLock), mods), None);
        assert_eq!(
            bindings.lookup(&Key::Character("V".into()), ModifiersState::SHIFT),
            Some(Action::Paste)
        );
        assert_eq!(
            bindings.lookup(&Key::Character("vv".into()), ModifiersState::SHIFT),
            None
        );
    }

    #[test]
    fn lookup_case_modifiers_and_precedence() {
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;

        let single = Keybindings::from_config(vec![cfg("Ctrl+Shift+V", Action::Paste)]);
        assert_eq!(
            single.lookup_key(&KeySpec::Char('v'), ctrl_shift),
            Some(Action::Paste)
        );
        assert_eq!(
            single.lookup_key(&KeySpec::Char('V'), ctrl_shift),
            Some(Action::Paste)
        );
        // Plain Ctrl+V should still produce the legacy 0x16 byte.
        assert_eq!(
            single.lookup_key(&KeySpec::Char('v'), KeyModifiers::CONTROL),
            None
        );

        let first_wins = Keybindings::from_config(vec![
            cfg("Ctrl+Shift+V", Action::Copy),
            cfg("Ctrl+Shift+V", Action::Paste),
        ]);
        assert_eq!(
            first_wins.lookup_key(&KeySpec::Char('v'), ctrl_shift),
            Some(Action::Copy)
        );

        for (configured, shifted) in [
            ('\u{e9}', '\u{c9}'),
            ('\u{3c2}', '\u{3a3}'),
            ('\u{df}', '\u{1e9e}'),
        ] {
            let bindings =
                Keybindings::from_config(vec![cfg(&format!("Shift+{configured}"), Action::Paste)]);
            assert_eq!(
                bindings.lookup_key(&KeySpec::Char(shifted), KeyModifiers::SHIFT),
                Some(Action::Paste)
            );
        }
    }

    #[test]
    fn keybinding_action_deserializes_aliases_unbind_and_parameterized_actions() {
        for (expr, expected) in [
            ("'OpenWindow'", Some(Action::OpenWindow)),
            ("'OpenNewWindow'", Some(Action::OpenWindow)),
            ("'None'", None),
            ("'Unbind'", None),
            ("{ None = {} }", None),
            ("{ Unbind = [] }", None),
            ("{ Copy = {} }", Some(Action::Copy)),
            ("{ Copy = [] }", Some(Action::Copy)),
            (
                "{ SetLogLevel = 'Debug' }",
                Some(Action::SetLogLevel(log::LevelFilter::Debug)),
            ),
        ] {
            let binding: KeybindingConfig =
                toml::from_str(&format!("keys = 'F9'\naction = {expr}")).unwrap();
            assert_eq!(binding.action, expected, "{expr}");
        }
        for invalid in [
            "123",
            "'Unknown'",
            "{ Copy = { extra = 1 } }",
            "{ None = 'extra' }",
        ] {
            assert!(
                toml::from_str::<KeybindingConfig>(&format!("keys = 'F9'\naction = {invalid}"))
                    .is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn merged_with_defaults_adds_overrides_and_unbinds_without_dropping_other_defaults() {
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;

        let merged = Keybindings::merged_with_defaults(vec![
            cfg("Ctrl+Alt+F", Action::JumpToPreviousFailed),
            cfg("Ctrl+Shift+C", Action::OpenRegexSearch),
            unbind("Ctrl+Shift+W"),
        ]);

        assert_eq!(
            merged.lookup_key(&KeySpec::Char('f'), ctrl_alt),
            Some(Action::JumpToPreviousFailed)
        );
        assert_eq!(
            merged.lookup_key(&KeySpec::Char('c'), ctrl_shift),
            Some(Action::OpenRegexSearch)
        );
        assert_eq!(merged.lookup_key(&KeySpec::Char('w'), ctrl_shift), None);
        assert_eq!(
            merged.lookup_key_match(&KeySpec::Char('w'), ctrl_shift),
            Some(None)
        );
        assert_eq!(
            merged.lookup_key_match(&KeySpec::Char('q'), ctrl_shift),
            None
        );
        assert_eq!(
            merged.lookup_key(&KeySpec::Char('v'), ctrl_shift),
            Some(Action::Paste)
        );
        assert_eq!(
            merged.lookup_key(&KeySpec::Char('p'), ctrl_shift),
            Some(Action::OpenCommandPalette)
        );
    }

    #[test]
    fn rules_honor_first_match_wins_including_unbind() {
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;

        let unbind_first = Keybindings::merged_with_defaults(vec![
            unbind("Ctrl+Shift+W"),
            cfg("Ctrl+Shift+w", Action::Copy),
        ]);
        assert_eq!(
            unbind_first.lookup_key(&KeySpec::Char('w'), ctrl_shift),
            None
        );

        let bind_first = Keybindings::merged_with_defaults(vec![
            cfg("Ctrl+Shift+W", Action::Copy),
            unbind("Ctrl+Shift+w"),
        ]);
        assert_eq!(
            bind_first.lookup_key(&KeySpec::Char('w'), ctrl_shift),
            Some(Action::Copy)
        );

        let replace_unbind_first = Keybindings::from_config(vec![
            unbind("Ctrl+Shift+W"),
            cfg("Ctrl+Shift+W", Action::Paste),
        ]);
        assert_eq!(
            replace_unbind_first.lookup_key(&KeySpec::Char('w'), ctrl_shift),
            None
        );
    }

    #[test]
    fn rules_preserve_overlapping_unicode_case_mappings() {
        // U+03F4 and U+03B8 share lowercase U+03B8, while U+03B8 and U+03D1
        // share uppercase U+0398; U+03F4 does not match U+03D1.
        let bindings = Keybindings::from_config(vec![
            cfg("Shift+\u{03f4}", Action::Copy),
            cfg("Shift+\u{03b8}", Action::Paste),
        ]);
        assert_eq!(
            bindings.lookup_key(&KeySpec::Char('\u{03f4}'), KeyModifiers::SHIFT),
            Some(Action::Copy)
        );
        assert_eq!(
            bindings.lookup_key(&KeySpec::Char('\u{03b8}'), KeyModifiers::SHIFT),
            Some(Action::Copy)
        );
        assert_eq!(
            bindings.lookup_key(&KeySpec::Char('\u{03d1}'), KeyModifiers::SHIFT),
            Some(Action::Paste)
        );

        let unbound = Keybindings::merged_with_defaults(vec![
            unbind("Shift+\u{03f4}"),
            cfg("Shift+\u{03b8}", Action::Paste),
        ]);
        assert_eq!(
            unbound.lookup_key(&KeySpec::Char('\u{03f4}'), KeyModifiers::SHIFT),
            None
        );
        assert_eq!(
            unbound.lookup_key(&KeySpec::Char('\u{03b8}'), KeyModifiers::SHIFT),
            None
        );
        assert_eq!(
            unbound.lookup_key(&KeySpec::Char('\u{03d1}'), KeyModifiers::SHIFT),
            Some(Action::Paste)
        );
    }

    #[test]
    fn default_keybindings_and_uniqueness() {
        let bindings = Keybindings::defaults();
        let shift = KeyModifiers::SHIFT;
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let ctrl_alt_shift = ctrl_alt | KeyModifiers::SHIFT;

        for (key, mods, expected) in [
            (KeySpec::Char('c'), ctrl_shift, Action::Copy),
            (
                KeySpec::Named(NamedKey::PageUp),
                shift,
                Action::ScrollPageUp,
            ),
            (KeySpec::Char('n'), ctrl_shift, Action::OpenWindow),
            (KeySpec::Char('b'), ctrl_shift, Action::PasteAsBackground),
            (
                KeySpec::Named(NamedKey::Backspace),
                ctrl_shift,
                Action::ClearPastedBackground,
            ),
            (
                KeySpec::Char('l'),
                alt_shift,
                Action::CycleEmojiCompatibility,
            ),
            (KeySpec::Char('d'), ctrl_shift, Action::ToggleCommandEditor),
            (KeySpec::Char('p'), ctrl_shift, Action::OpenCommandPalette),
            (KeySpec::Char('o'), ctrl_shift, Action::SplitRight),
            (KeySpec::Char('e'), ctrl_shift, Action::SplitDown),
            (KeySpec::Char('w'), alt_shift, Action::ClosePane),
            (KeySpec::Char('z'), ctrl_shift, Action::TogglePaneZoom),
            (
                KeySpec::Named(NamedKey::ArrowLeft),
                ctrl_alt,
                Action::FocusPaneLeft,
            ),
            (
                KeySpec::Named(NamedKey::ArrowRight),
                ctrl_alt,
                Action::FocusPaneRight,
            ),
            (
                KeySpec::Named(NamedKey::ArrowUp),
                ctrl_alt,
                Action::FocusPaneUp,
            ),
            (
                KeySpec::Named(NamedKey::ArrowDown),
                ctrl_alt,
                Action::FocusPaneDown,
            ),
            (
                KeySpec::Named(NamedKey::ArrowLeft),
                ctrl_alt_shift,
                Action::ResizePaneLeft,
            ),
            (
                KeySpec::Named(NamedKey::ArrowRight),
                ctrl_alt_shift,
                Action::ResizePaneRight,
            ),
            (
                KeySpec::Named(NamedKey::ArrowUp),
                ctrl_alt_shift,
                Action::ResizePaneUp,
            ),
            (
                KeySpec::Named(NamedKey::ArrowDown),
                ctrl_alt_shift,
                Action::ResizePaneDown,
            ),
        ] {
            assert_eq!(bindings.lookup_key(&key, mods), Some(expected));
        }

        for (i, left) in bindings.bindings.iter().enumerate() {
            for right in &bindings.bindings[i + 1..] {
                assert!(
                    !combo_matches(left.mods, &left.key, right.mods, &right.key),
                    "duplicate default binding for {:?} + {:?}: {:?} vs {:?}",
                    left.mods,
                    left.key,
                    left.action,
                    right.action
                );
            }
        }
    }

    #[test]
    fn command_palette_actions_and_labels() {
        let palette = Action::command_palette_actions();
        assert!(!palette.contains(&Action::OpenCommandPalette));
        assert_eq!(Action::OpenRegexSearch.palette_label(), "Open regex search");
        for action in [
            Action::ToggleCommandEditor,
            Action::OpenRegexSearch,
            Action::JumpToPreviousFailed,
            Action::JumpToPreviousCommand,
            Action::JumpToPreviousSuccessful,
            Action::ClearAllHistory,
            Action::ClearDirectoryHistory,
            Action::ClearHistoryEntries,
            Action::SplitRight,
            Action::SplitDown,
            Action::ClosePane,
            Action::FocusNextPane,
            Action::FocusPrevPane,
            Action::TogglePaneZoom,
            Action::EqualizePanes,
            Action::BreakPaneToTab,
        ] {
            assert!(palette.contains(&action), "{action:?}");
        }
    }
}
