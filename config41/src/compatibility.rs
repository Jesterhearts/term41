use serde::Deserialize;

use crate::deserialize::bool_default;
use crate::deserialize::bool_true_default;
use crate::deserialize::tolerant_default;
use crate::deserialize::tolerant_opt;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct CompatibilityConfig {
    #[serde(deserialize_with = "deserialize_cursor_icon")]
    pub default_pointer: cursor_icon::CursorIcon,
    #[serde(deserialize_with = "deserialize_cursor_icon")]
    pub grabbed_pointer: cursor_icon::CursorIcon,
    #[serde(deserialize_with = "tolerant_default")]
    pub kitty_cursor_movement: KittyCursorMovement,
    #[serde(deserialize_with = "tolerant_default")]
    pub sgr_pixel_origin: SgrPixelOrigin,
    /// Legacy shell emoji editing compatibility: `auto`, `off`, `on`, or
    /// `legacy`.
    #[serde(deserialize_with = "tolerant_default")]
    pub emoji: EmojiCompatibilityMode,
    #[serde(deserialize_with = "tolerant_default")]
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

fn deserialize_cursor_icon<'de, D>(deserializer: D) -> Result<cursor_icon::CursorIcon, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(tolerant_opt::<D, smol_str::SmolStr>(deserializer)?
        .and_then(|name| {
            name.parse()
                .map_err(|_| warn!("Unknown pointer shape: {name}"))
                .ok()
        })
        .unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ShellIntegrationConfig {
    /// Opt in to shell startup hooks that emit OSC 133 lifecycle markers.
    #[serde(deserialize_with = "bool_default")]
    pub hooks: bool,
    /// Notify the desktop when a command finishes in an unfocused window.
    #[serde(deserialize_with = "bool_true_default")]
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
