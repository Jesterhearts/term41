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
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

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
            Action::JumpToPreviousFailed => "Jump to previous failed",
            Action::JumpToPreviousCommand => "Jump to previous command",
            Action::JumpToPreviousSuccessful => "Jump to previous successful",
            Action::OpenWindow => "Open new window",
            Action::MoveTabToNewWindow => "Move Tab to New Window",
            Action::MoveTabToWindow => "Move Tab to Window",
            Action::NewTab => "New tab",
            Action::CloseActiveTab => "Close active tab",
            Action::CloseWindow => "Close window",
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

/// One key, identified either by its winit `NamedKey` (Enter, F1, ...) or by
/// the printable character it produces. Character matching is
/// case-insensitive so `Ctrl+V` and `Ctrl+v` resolve identically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySpec {
    Named(NamedKey),
    Char(char),
}

#[derive(Debug, Clone)]
pub struct Keybinding {
    pub key: KeySpec,
    pub mods: ModifiersState,
    pub action: Action,
}

#[derive(Debug, Default, Clone)]
pub struct Keybindings {
    bindings: Vec<Keybinding>,
}

impl Keybindings {
    /// The shortcuts the terminal ships with - kept in sync with the README
    /// and the previously-hardcoded match arms in `App::keyboard_input`.
    pub fn defaults() -> Self {
        Self {
            bindings: vec![
                Keybinding {
                    key: KeySpec::Named(NamedKey::PageUp),
                    mods: ModifiersState::SHIFT,
                    action: Action::ScrollPageUp,
                },
                Keybinding {
                    key: KeySpec::Named(NamedKey::PageDown),
                    mods: ModifiersState::SHIFT,
                    action: Action::ScrollPageDown,
                },
                Keybinding {
                    key: KeySpec::Char('c'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::Copy,
                },
                Keybinding {
                    key: KeySpec::Char('v'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::Paste,
                },
                Keybinding {
                    key: KeySpec::Char('f'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::OpenSearch,
                },
                // Ctrl+Shift+Up/Down walk through shell-integration
                // prompts. They share a modifier family with the other
                // scroll shortcuts (Shift+PageUp/PageDown) so the mental
                // model stays "Shift family moves the viewport".
                Keybinding {
                    key: KeySpec::Named(NamedKey::ArrowUp),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::ScrollPrevPrompt,
                },
                Keybinding {
                    key: KeySpec::Named(NamedKey::ArrowDown),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::ScrollNextPrompt,
                },
                Keybinding {
                    key: KeySpec::Char('n'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::OpenWindow,
                },
                Keybinding {
                    key: KeySpec::Char('t'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::NewTab,
                },
                Keybinding {
                    key: KeySpec::Char('w'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::CloseActiveTab,
                },
                Keybinding {
                    key: KeySpec::Named(NamedKey::PageDown),
                    mods: ModifiersState::CONTROL,
                    action: Action::NextTab,
                },
                Keybinding {
                    key: KeySpec::Named(NamedKey::PageUp),
                    mods: ModifiersState::CONTROL,
                    action: Action::PrevTab,
                },
                Keybinding {
                    key: KeySpec::Char('b'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::PasteAsBackground,
                },
                // Backspace as the universal "remove" gesture - pairs with
                // PasteAsBackground above. Avoids needing a second
                // letter-mnemonic and won't collide with any default
                // shell binding (Ctrl+Shift+Backspace isn't bound by
                // bash/zsh/fish out of the box).
                Keybinding {
                    key: KeySpec::Named(NamedKey::Backspace),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::ClearPastedBackground,
                },
                Keybinding {
                    key: KeySpec::Char('r'),
                    mods: ModifiersState::ALT | ModifiersState::SHIFT,
                    action: Action::ToggleOutputRecording,
                },
                Keybinding {
                    key: KeySpec::Char('l'),
                    mods: ModifiersState::ALT | ModifiersState::SHIFT,
                    action: Action::CycleEmojiCompatibility,
                },
                Keybinding {
                    key: KeySpec::Char('d'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::ToggleCommandEditor,
                },
                Keybinding {
                    key: KeySpec::Char('p'),
                    mods: ModifiersState::CONTROL | ModifiersState::SHIFT,
                    action: Action::OpenCommandPalette,
                },
            ],
        }
    }

    /// Use exactly the configured bindings. An empty list disables shortcuts.
    pub fn from_config(parsed: Vec<Keybinding>) -> Self {
        Self { bindings: parsed }
    }

    /// Resolve a key event to the first matching binding in the configured
    /// list.
    pub fn lookup(
        &self,
        key: &Key,
        mods: ModifiersState,
    ) -> Option<Action> {
        self.bindings
            .iter()
            .find(|b| b.matches(key, mods))
            .map(|b| b.action)
    }
}

impl Keybinding {
    fn matches(
        &self,
        key: &Key,
        mods: ModifiersState,
    ) -> bool {
        if self.mods != mods {
            return false;
        }
        match (&self.key, key) {
            (KeySpec::Named(want), Key::Named(got)) => want == got,
            (KeySpec::Char(want), Key::Character(got)) => {
                // Case-insensitive single-char compare - Shift is encoded in
                // the modifier set, not in the character casing.
                let mut chars = got.chars();
                let Some(first) = chars.next() else {
                    return false;
                };
                if chars.next().is_some() {
                    return false;
                }
                first.to_lowercase().eq(want.to_lowercase())
                    || first.to_uppercase().eq(want.to_uppercase())
            }
            _ => false,
        }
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
fn parse_key_combo(s: &str) -> Result<(KeySpec, ModifiersState), String> {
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
    let mut mods = ModifiersState::empty();
    for part in mod_parts {
        mods |= parse_modifier(part)?;
    }
    let key = KeySpec::from_str(key_part)?;
    Ok((key, mods))
}

fn parse_modifier(s: &str) -> Result<ModifiersState, String> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => ModifiersState::CONTROL,
        "shift" => ModifiersState::SHIFT,
        "alt" | "option" => ModifiersState::ALT,
        "super" | "cmd" | "command" | "meta" | "win" => ModifiersState::SUPER,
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
            // Function keys: F1..F35 (winit's full range). We accept any
            // F<n> token and rely on `f_named` to map it; out-of-range or
            // malformed tokens fall through to the unknown-key error.
            f if f.starts_with('f')
                && f[1..].chars().all(|c| c.is_ascii_digit())
                && !f[1..].is_empty() =>
            {
                let n: u32 = f[1..]
                    .parse()
                    .map_err(|e| format!("invalid F-key number in {s:?}: {e}"))?;
                KeySpec::Named(f_named(n).ok_or_else(|| format!("unsupported function key {s:?}"))?)
            }
            other if other.chars().count() == 1 => {
                // Retain the configured character. Case is handled at lookup.
                KeySpec::Char(s.chars().next().expect("single char by guard"))
            }
            other => return Err(format!("unknown key {other:?}")),
        })
    }
}

/// Map an `F<n>` integer onto its `NamedKey`. `winit`'s `NamedKey` doesn't
/// expose a uniform `Fn(u8)` constructor so we spell out the supported
/// range explicitly. Returns `None` for values outside 1..=35 (the spec
/// cap) so callers can surface a useful error.
fn f_named(n: u32) -> Option<NamedKey> {
    Some(match n {
        1 => NamedKey::F1,
        2 => NamedKey::F2,
        3 => NamedKey::F3,
        4 => NamedKey::F4,
        5 => NamedKey::F5,
        6 => NamedKey::F6,
        7 => NamedKey::F7,
        8 => NamedKey::F8,
        9 => NamedKey::F9,
        10 => NamedKey::F10,
        11 => NamedKey::F11,
        12 => NamedKey::F12,
        13 => NamedKey::F13,
        14 => NamedKey::F14,
        15 => NamedKey::F15,
        16 => NamedKey::F16,
        17 => NamedKey::F17,
        18 => NamedKey::F18,
        19 => NamedKey::F19,
        20 => NamedKey::F20,
        21 => NamedKey::F21,
        22 => NamedKey::F22,
        23 => NamedKey::F23,
        24 => NamedKey::F24,
        25 => NamedKey::F25,
        26 => NamedKey::F26,
        27 => NamedKey::F27,
        28 => NamedKey::F28,
        29 => NamedKey::F29,
        30 => NamedKey::F30,
        31 => NamedKey::F31,
        32 => NamedKey::F32,
        33 => NamedKey::F33,
        34 => NamedKey::F34,
        35 => NamedKey::F35,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use winit::keyboard::Key;
    use winit::keyboard::SmolStr;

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
        assert_eq!(b.mods, ModifiersState::CONTROL | ModifiersState::SHIFT);
        assert!(matches!(b.key, KeySpec::Char('V')));
    }

    #[test]
    fn parse_named_key() {
        let b = cfg("Shift+PageUp", Action::ScrollPageUp);
        assert_eq!(b.mods, ModifiersState::SHIFT);
        assert!(matches!(b.key, KeySpec::Named(NamedKey::PageUp)));
    }

    #[test]
    fn parse_no_modifier() {
        let b = cfg("F1", Action::Copy);
        assert_eq!(b.mods, ModifiersState::empty());
    }

    #[test]
    fn parse_modifier_aliases() {
        let b = cfg("Control+a", Action::Copy);
        assert!(b.mods.contains(ModifiersState::CONTROL));
        let b = cfg("Cmd+a", Action::Copy);
        assert!(b.mods.contains(ModifiersState::SUPER));
    }

    #[test]
    fn paste_as_background_default_binding() {
        let defaults = Keybindings::defaults();
        let key = Key::Character(SmolStr::new_inline("b"));
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(defaults.lookup(&key, mods), Some(Action::PasteAsBackground));
    }

    #[test]
    fn clear_pasted_background_default_binding() {
        let defaults = Keybindings::defaults();
        let key = Key::Named(NamedKey::Backspace);
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(
            defaults.lookup(&key, mods),
            Some(Action::ClearPastedBackground)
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
        let key_lower = Key::Character(SmolStr::new_inline("v"));
        let key_upper = Key::Character(SmolStr::new_inline("V"));
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(bindings.lookup(&key_lower, mods), Some(Action::Paste));
        assert_eq!(bindings.lookup(&key_upper, mods), Some(Action::Paste));
    }

    #[test]
    fn lookup_matches_shifted_unicode_letters() {
        for (configured, shifted) in [
            ('\u{e9}', "\u{c9}"),
            ('\u{3c2}', "\u{3a3}"),
            ('\u{df}', "\u{1e9e}"),
        ] {
            let bindings =
                Keybindings::from_config(vec![cfg(&format!("Shift+{configured}"), Action::Paste)]);
            let key = Key::Character(shifted.into());
            assert_eq!(
                bindings.lookup(&key, ModifiersState::SHIFT),
                Some(Action::Paste)
            );
        }
    }

    #[test]
    fn lookup_misses_when_modifiers_differ() {
        let bindings = Keybindings::from_config(vec![cfg("Ctrl+Shift+V", Action::Paste)]);
        let key = Key::Character(SmolStr::new_inline("v"));
        // Plain Ctrl+V should still produce the legacy 0x16 byte.
        assert_eq!(bindings.lookup(&key, ModifiersState::CONTROL), None);
    }

    #[test]
    fn lookup_first_match_wins() {
        let bindings = Keybindings::from_config(vec![
            cfg("Ctrl+Shift+V", Action::Copy),
            cfg("Ctrl+Shift+V", Action::Paste),
        ]);
        let key = Key::Character(SmolStr::new_inline("v"));
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(bindings.lookup(&key, mods), Some(Action::Copy));
    }

    #[test]
    fn defaults_cover_legacy_shortcuts() {
        let bindings = Keybindings::defaults();
        let key = Key::Character(SmolStr::new_inline("c"));
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(bindings.lookup(&key, mods), Some(Action::Copy));

        let pgup = Key::Named(NamedKey::PageUp);
        assert_eq!(
            bindings.lookup(&pgup, ModifiersState::SHIFT),
            Some(Action::ScrollPageUp)
        );
    }

    #[test]
    fn defaults_bind_ctrl_shift_n_to_open_new_window() {
        let bindings = Keybindings::defaults();
        let key = Key::Character(SmolStr::new_inline("n"));
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(bindings.lookup(&key, mods), Some(Action::OpenWindow));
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
        let key = Key::Character(SmolStr::new_inline("l"));
        let mods = ModifiersState::ALT | ModifiersState::SHIFT;
        assert_eq!(
            bindings.lookup(&key, mods),
            Some(Action::CycleEmojiCompatibility)
        );
    }

    #[test]
    fn defaults_bind_ctrl_shift_d_to_command_editor_toggle() {
        let bindings = Keybindings::defaults();
        let key = Key::Character(SmolStr::new_inline("d"));
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(
            bindings.lookup(&key, mods),
            Some(Action::ToggleCommandEditor)
        );
    }

    #[test]
    fn defaults_bind_ctrl_shift_p_to_command_palette() {
        let bindings = Keybindings::defaults();
        let key = Key::Character(SmolStr::new_inline("p"));
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(
            bindings.lookup(&key, mods),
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
        assert_eq!(b.mods, ModifiersState::CONTROL | ModifiersState::ALT);
        assert!(matches!(b.key, KeySpec::Char('F')));
        assert_eq!(b.action, Action::JumpToPreviousFailed);
    }
}
