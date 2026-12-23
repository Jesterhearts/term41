use serde::Deserialize;

use crate::deserialize::emoji_compatibility_mode_opt;

/// Policy for eight-bit C1 controls at VT200 and higher conformance levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum S8C1T {
    /// Honor the application's control width selection.
    #[default]
    Auto,
    /// Require seven-bit escape sequences.
    Off,
    /// Require eight-bit C1 controls in terminal replies.
    On,
}

/// Vertical cursor movement after a Kitty placement without `C=1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KittyCursorMovement {
    /// Stay on the last row occupied by the image.
    #[default]
    Kitty,
    /// Move down by the entire height of the placement.
    Spec,
}

/// Coordinates sent for the top left pixel in SGR mouse mode 1016.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SgrPixelOrigin {
    #[default]
    OneBased,
    ZeroBased,
}

/// How term41 should handle legacy shell emoji editing compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EmojiCompatibilityMode {
    /// Enable only in a shell-integration command-editing phase.
    #[default]
    Auto,
    /// Always use normal terminal grapheme handling.
    Off,
    /// Always use legacy scalar emoji handling.
    On,
    /// Count each regional indicator as two cells, even outside shell editing.
    Legacy,
}

impl EmojiCompatibilityMode {
    /// Cycle through the modes in the order used by the UI hotkey.
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Off,
            Self::Off => Self::On,
            Self::On | Self::Legacy => Self::Auto,
        }
    }

    /// Human-readable lowercase label for logs/UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::On => "on",
            Self::Legacy => "legacy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompatibilityConfig {
    pub default_pointer: cursor_icon::CursorIcon,
    pub grabbed_pointer: cursor_icon::CursorIcon,
    pub kitty_cursor_movement: KittyCursorMovement,
    pub sgr_pixel_origin: SgrPixelOrigin,
    pub emoji: EmojiCompatibilityMode,
    pub s8c1t: S8C1T,
}

impl Default for CompatibilityConfig {
    fn default() -> Self {
        Self {
            default_pointer: Default::default(),
            grabbed_pointer: Default::default(),
            kitty_cursor_movement: KittyCursorMovement::default(),
            sgr_pixel_origin: SgrPixelOrigin::default(),
            emoji: EmojiCompatibilityMode::Auto,
            s8c1t: S8C1T::Auto,
        }
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct CompatibilitySettings {
    #[serde(default, deserialize_with = "crate::deserialize::smolstr_opt")]
    default_pointer: Option<smol_str::SmolStr>,
    #[serde(default, deserialize_with = "crate::deserialize::smolstr_opt")]
    grabbed_pointer: Option<smol_str::SmolStr>,
    #[serde(default, deserialize_with = "crate::deserialize::kitty_cursor_opt")]
    kitty_cursor_movement: Option<KittyCursorMovement>,
    #[serde(default, deserialize_with = "crate::deserialize::pixel_origin_opt")]
    sgr_pixel_origin: Option<SgrPixelOrigin>,
    #[serde(default, deserialize_with = "crate::deserialize::s8c1t_opt")]
    s8c1t: Option<S8C1T>,
    /// Legacy shell emoji editing compatibility: `auto`, `off`, `on`, or
    /// `legacy`.
    #[serde(deserialize_with = "emoji_compatibility_mode_opt")]
    #[serde(default)]
    emoji: Option<EmojiCompatibilityMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellIntegrationConfig {
    /// Opt in to shell startup hooks that emit OSC 133 lifecycle markers.
    pub hooks: bool,
    /// Notify the desktop when a command finishes in an unfocused window.
    pub notify_on_finish: bool,
}

impl Default for ShellIntegrationConfig {
    fn default() -> Self {
        Self {
            hooks: false,
            notify_on_finish: true,
        }
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct ShellIntegrationSettings {
    /// Install ephemeral shell hooks in spawned default shells.
    #[serde(deserialize_with = "crate::deserialize::bool_opt")]
    #[serde(default)]
    hooks: Option<bool>,
    #[serde(default, deserialize_with = "crate::deserialize::bool_opt")]
    notify_on_finish: Option<bool>,
}

pub(crate) fn build_compatibility(raw: Option<CompatibilitySettings>) -> CompatibilityConfig {
    let settings = raw.unwrap_or_default();
    let pointer = |name: Option<smol_str::SmolStr>| {
        name.and_then(|name| {
            name.parse()
                .map_err(|_| warn!("Unknown pointer shape: {name}"))
                .ok()
        })
        .unwrap_or_default()
    };
    CompatibilityConfig {
        default_pointer: pointer(settings.default_pointer),
        grabbed_pointer: pointer(settings.grabbed_pointer),
        kitty_cursor_movement: settings.kitty_cursor_movement.unwrap_or_default(),
        sgr_pixel_origin: settings.sgr_pixel_origin.unwrap_or_default(),
        s8c1t: settings.s8c1t.unwrap_or_default(),
        emoji: settings.emoji.unwrap_or_default(),
    }
}

pub(crate) fn build_shell_integration(
    raw: Option<ShellIntegrationSettings>
) -> ShellIntegrationConfig {
    let settings = raw.unwrap_or_default();
    let defaults = ShellIntegrationConfig::default();
    ShellIntegrationConfig {
        hooks: settings.hooks.unwrap_or(defaults.hooks),
        notify_on_finish: settings
            .notify_on_finish
            .unwrap_or(defaults.notify_on_finish),
    }
}
