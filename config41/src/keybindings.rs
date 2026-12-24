//! User-configurable keybindings.
//!
//! A binding maps a `(modifiers, key)` pair to an [`Action`]. The default set
//! reproduces the previously-hardcoded shortcuts (Shift+PageUp/Down for
//! scrollback, Ctrl+Shift+C/V for clipboard); a `keybindings` array in
//! `config.toml` replaces it wholesale, so the user always knows exactly
//! which bindings are active. Add new actions by extending [`Action`] and
//! handling them in `App::run_action`.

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
    /// through the match list.
    OpenSearch,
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
    /// Close the active tab. If it's the last tab, close the window.
    CloseActiveTab,
    /// Close the current window and all its tabs.
    CloseWindow,
    /// Review and close all windows in this process.
    QuitApplication,
    /// Review explicit history limits from an unconfirmed save.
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
}

impl Action {
    pub fn repeats_on_hold(self) -> bool {
        matches!(
            self,
            Self::ScrollPageUp
                | Self::ScrollPageDown
                | Self::ScrollPrevPrompt
                | Self::ScrollNextPrompt
                | Self::ScrollPrevMark
                | Self::ScrollNextMark
                | Self::JumpToPreviousFailed
                | Self::JumpToPreviousCommand
                | Self::JumpToPreviousSuccessful
                | Self::NextTab
                | Self::PrevTab
        )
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
        match self {
            Action::ScrollPageUp => "Scroll page up",
            Action::ScrollPageDown => "Scroll page down",
            Action::Copy => "Copy",
            Action::Paste => "Paste",
            Action::OpenSearch => "Open search",
            Action::ScrollPrevPrompt => "Scroll to previous prompt",
            Action::ScrollNextPrompt => "Scroll to next prompt",
            Action::ScrollPrevMark => "Scroll to previous mark",
            Action::ScrollNextMark => "Scroll to next mark",
            Action::JumpToPreviousFailed => "Jump to previous failed",
            Action::JumpToPreviousCommand => "Jump to previous command",
            Action::JumpToPreviousSuccessful => "Jump to previous successful",
            Action::OpenWindow => "Open new window",
            Action::MoveTabToNewWindow => "Move Tab to New Window",
            Action::MoveTabToWindow => "Move Tab to Window",
            Action::NewTab => "New tab",
            Action::CloseActiveTab => "Close active tab",
            Action::CloseWindow => "Close window",
            Action::QuitApplication => "Quit application",
            Action::ApplyHistoryLimits => "Apply history limits",
            Action::NextTab => "Next tab",
            Action::PrevTab => "Previous tab",
            Action::PasteAsBackground => "Paste as background",
            Action::ClearPastedBackground => "Clear pasted background",
            Action::ToggleOutputRecording => "Toggle output recording",
            Action::CycleEmojiCompatibility => "Cycle emoji compatibility",
            Action::ToggleCommandEditor => "Toggle command editor",
            Action::OpenCommandPalette => "Open command palette",
            Action::SetLogLevel(level) => match level {
                log::LevelFilter::Off => "Set log level to off",
                log::LevelFilter::Error => "Set log level to error",
                log::LevelFilter::Warn => "Set log level to warn",
                log::LevelFilter::Info => "Set log level to info",
                log::LevelFilter::Debug => "Set log level to debug",
                log::LevelFilter::Trace => "Set log level to trace",
            },
            Action::RestoreLogLevel => "Restore default log level",
            Action::ClearAllHistory => "Clear all history...",
            Action::ClearDirectoryHistory => "Clear directory history...",
            Action::ClearHistoryEntries => "Clear history entries...",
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

#[derive(Debug, Clone)]
pub struct Keybinding {
    pub key: KeySpec,
    pub mods: KeyModifiers,
    pub action: Action,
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
        let ctrl_shift = ctrl | shift;
        let alt_shift = KeyModifiers::ALT | shift;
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
        .map(|(mods, key, action)| Keybinding { key, mods, action })
        .collect();
        Self { bindings }
    }

    /// Use exactly the configured bindings. An empty list disables shortcuts.
    pub fn from_config(parsed: Vec<Keybinding>) -> Self {
        Self { bindings: parsed }
    }

    /// Return the first matching binding for a desktop key event.
    #[cfg(feature = "winit")]
    pub fn lookup(
        &self,
        key: &winit::keyboard::Key,
        mods: winit::keyboard::ModifiersState,
    ) -> Option<Action> {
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
        self.lookup_key(&key, mods.into())
    }

    /// Return the first matching binding for a key and modifier set.
    pub fn lookup_key(
        &self,
        key: &KeySpec,
        mods: KeyModifiers,
    ) -> Option<Action> {
        self.bindings
            .iter()
            .find(|binding| binding.mods == mods && keys_match(&binding.key, key))
            .map(|binding| binding.action)
    }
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
/// Parsed via [`Keybinding::from_config_entry`] so the toml side stays a
/// dumb string-bag and all the validation lives in one place.
#[derive(Deserialize)]
pub struct KeybindingConfig {
    pub keys: String,
    pub action: Action,
}

impl Keybinding {
    /// Convert a parsed config entry into a runtime [`Keybinding`]. Errors
    /// are descriptive so a typo in `config.toml` shows the offending token.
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
        Keybinding::from_config_entry(KeybindingConfig {
            keys: keys.to_owned(),
            action,
        })
        .expect("valid keybinding")
    }

    #[test]
    fn parse_ctrl_shift_v() {
        let b = cfg("Ctrl+Shift+V", Action::Paste);
        assert_eq!(b.mods, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        assert!(matches!(b.key, KeySpec::Char('V')));
    }

    #[test]
    fn parse_named_key() {
        let b = cfg("Shift+PageUp", Action::ScrollPageUp);
        assert_eq!(b.mods, KeyModifiers::SHIFT);
        assert!(matches!(b.key, KeySpec::Named(NamedKey::PageUp)));
    }

    #[test]
    fn parse_no_modifier() {
        let b = cfg("F1", Action::Copy);
        assert_eq!(b.mods, KeyModifiers::empty());
    }

    #[test]
    fn parse_modifier_aliases() {
        let b = cfg("Control+a", Action::Copy);
        assert!(b.mods.contains(KeyModifiers::CONTROL));
        let b = cfg("Cmd+a", Action::Copy);
        assert!(b.mods.contains(KeyModifiers::SUPER));
    }

    #[test]
    fn paste_as_background_default_binding() {
        let defaults = Keybindings::defaults();
        let key = KeySpec::Char('b');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            defaults.lookup_key(&key, mods),
            Some(Action::PasteAsBackground)
        );
    }

    #[test]
    fn clear_pasted_background_default_binding() {
        let defaults = Keybindings::defaults();
        let key = KeySpec::Named(NamedKey::Backspace);
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            defaults.lookup_key(&key, mods),
            Some(Action::ClearPastedBackground)
        );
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
    fn parse_rejects_empty_token() {
        let err = Keybinding::from_config_entry(KeybindingConfig {
            keys: "Ctrl++V".into(),
            action: Action::Paste,
        });
        assert!(err.is_err());
    }

    #[test]
    fn parse_rejects_unknown_modifier() {
        let err = Keybinding::from_config_entry(KeybindingConfig {
            keys: "Hyper+a".into(),
            action: Action::Paste,
        });
        assert!(err.is_err());
    }

    #[test]
    fn lookup_matches_case_insensitive_char() {
        let bindings = Keybindings::from_config(vec![cfg("Ctrl+Shift+V", Action::Paste)]);
        let key_lower = KeySpec::Char('v');
        let key_upper = KeySpec::Char('V');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(bindings.lookup_key(&key_lower, mods), Some(Action::Paste));
        assert_eq!(bindings.lookup_key(&key_upper, mods), Some(Action::Paste));
    }

    #[test]
    fn lookup_matches_shifted_unicode_letters() {
        for (configured, shifted) in [
            ('\u{e9}', '\u{c9}'),
            ('\u{3c2}', '\u{3a3}'),
            ('\u{df}', '\u{1e9e}'),
        ] {
            let bindings =
                Keybindings::from_config(vec![cfg(&format!("Shift+{configured}"), Action::Paste)]);
            let key = KeySpec::Char(shifted);
            assert_eq!(
                bindings.lookup_key(&key, KeyModifiers::SHIFT),
                Some(Action::Paste)
            );
        }
    }

    #[test]
    fn lookup_misses_when_modifiers_differ() {
        let bindings = Keybindings::from_config(vec![cfg("Ctrl+Shift+V", Action::Paste)]);
        let key = KeySpec::Char('v');
        // Plain Ctrl+V should still produce the legacy 0x16 byte.
        assert_eq!(bindings.lookup_key(&key, KeyModifiers::CONTROL), None);
    }

    #[test]
    fn lookup_first_match_wins() {
        let bindings = Keybindings::from_config(vec![
            cfg("Ctrl+Shift+V", Action::Copy),
            cfg("Ctrl+Shift+V", Action::Paste),
        ]);
        let key = KeySpec::Char('v');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(bindings.lookup_key(&key, mods), Some(Action::Copy));
    }

    #[test]
    fn defaults_cover_legacy_shortcuts() {
        let bindings = Keybindings::defaults();
        let key = KeySpec::Char('c');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(bindings.lookup_key(&key, mods), Some(Action::Copy));

        let pgup = KeySpec::Named(NamedKey::PageUp);
        assert_eq!(
            bindings.lookup_key(&pgup, KeyModifiers::SHIFT),
            Some(Action::ScrollPageUp)
        );
    }

    #[test]
    fn defaults_bind_ctrl_shift_n_to_open_new_window() {
        let bindings = Keybindings::defaults();
        let key = KeySpec::Char('n');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(bindings.lookup_key(&key, mods), Some(Action::OpenWindow));
    }

    #[test]
    fn open_window_accepts_legacy_config_action() {
        for name in ["OpenWindow", "OpenNewWindow"] {
            let binding: KeybindingConfig =
                toml::from_str(&format!("keys = 'F8'\naction = '{name}'")).unwrap();
            assert_eq!(binding.action, Action::OpenWindow);
        }
    }

    #[test]
    fn defaults_bind_alt_shift_l_to_emoji_compatibility_cycle() {
        let bindings = Keybindings::defaults();
        let key = KeySpec::Char('l');
        let mods = KeyModifiers::ALT | KeyModifiers::SHIFT;
        assert_eq!(
            bindings.lookup_key(&key, mods),
            Some(Action::CycleEmojiCompatibility)
        );
    }

    #[test]
    fn defaults_bind_ctrl_shift_d_to_command_editor_toggle() {
        let bindings = Keybindings::defaults();
        let key = KeySpec::Char('d');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            bindings.lookup_key(&key, mods),
            Some(Action::ToggleCommandEditor)
        );
    }

    #[test]
    fn defaults_bind_ctrl_shift_p_to_command_palette() {
        let bindings = Keybindings::defaults();
        let key = KeySpec::Char('p');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            bindings.lookup_key(&key, mods),
            Some(Action::OpenCommandPalette)
        );
    }

    #[test]
    fn command_palette_actions_exclude_palette_open_action() {
        assert!(!Action::command_palette_actions().contains(&Action::OpenCommandPalette));
        assert!(Action::command_palette_actions().contains(&Action::ToggleCommandEditor));
    }

    #[test]
    fn command_palette_actions_include_unbound_jump_actions() {
        let actions = Action::command_palette_actions();
        assert!(actions.contains(&Action::JumpToPreviousFailed));
        assert!(actions.contains(&Action::JumpToPreviousCommand));
        assert!(actions.contains(&Action::JumpToPreviousSuccessful));
    }

    #[test]
    fn command_palette_actions_include_unbound_history_actions() {
        let actions = Action::command_palette_actions();
        assert!(actions.contains(&Action::ClearAllHistory));
        assert!(actions.contains(&Action::ClearDirectoryHistory));
        assert!(actions.contains(&Action::ClearHistoryEntries));
    }

    #[test]
    fn unbound_jump_actions_can_be_configured() {
        let b = cfg("Ctrl+Alt+F", Action::JumpToPreviousFailed);
        assert_eq!(b.mods, KeyModifiers::CONTROL | KeyModifiers::ALT);
        assert!(matches!(b.key, KeySpec::Char('F')));
        assert_eq!(b.action, Action::JumpToPreviousFailed);
    }
}
