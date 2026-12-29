use serde::Deserialize;
use smol_str::SmolStr;

use crate::BackgroundBlur;
use crate::BellMode;
use crate::CursorShape;
use crate::MAX_BACKGROUND_BLUR_RADIUS;
use crate::PowerPreference;
use crate::StatusLineMode;
use crate::VSync;
use crate::compatibility::EmojiCompatibilityMode;
use crate::compatibility::S8C1T;
use crate::keybindings::KeybindingConfig;
use crate::security::PermissionPolicy;
use crate::security::ProgramAllowlist;

fn tolerant_option<'de, D, T>(
    deserializer: D,
    setting: &str,
) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    match Option::<T>::deserialize(deserializer) {
        Ok(value) => Ok(value),
        Err(e) => {
            warn!("failed to parse {setting} in config: {e}");
            Ok(None)
        }
    }
}

macro_rules! tolerant_options {
    ($($name:ident: $ty:ty => $setting:literal),+ $(,)?) => {
        $(
            pub(crate) fn $name<'de, D>(deserializer: D) -> Result<Option<$ty>, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                tolerant_option(deserializer, $setting)
            }
        )+
    };
}

tolerant_options! {
    kitty_cursor_opt: crate::KittyCursorMovement => "Kitty cursor movement",
    pixel_origin_opt: crate::SgrPixelOrigin => "SGR pixel origin",
    dimensions_opt: crate::WindowDimensions => "dimensions",
    fullscreen_opt: bool => "fullscreen",
    log_level_opt: log::LevelFilter => "log_level",
    smolstr_opt: SmolStr => "text",
    float_opt: f32 => "float",
    u32_opt: u32 => "integer",
    usize_opt: usize => "non-negative integer",
    cursor_shape_opt: CursorShape => "cursor shape",
    cursor_blink_opt: bool => "cursor blink",
    merge_keybindings_opt: bool => "merge_keybindings",
    bell_mode_opt: BellMode => "bell mode",
    gutter_opt: bool => "gutter setting",
    allow_shift_escape_opt: bool => "allow_shift_escape",
    detect_urls_opt: bool => "detect_urls",
    status_line_mode_opt: StatusLineMode => "status_line mode",
    program_allowlist_opt: ProgramAllowlist => "feature allowlist",
    clipboard_permission_opt: PermissionPolicy => "clipboard permission",
    permission_policy_opt: PermissionPolicy => "permission policy",
    power_preference_opt: PowerPreference => "power preference",
    vsync_opt: VSync => "vsync setting",
    emoji_compatibility_mode_opt: EmojiCompatibilityMode => "emoji compatibility mode",
    s8c1t_opt: S8C1T => "S8C1T policy",
    bool_opt: bool => "boolean",
}

#[derive(Default)]
pub(crate) enum HistoryLimit<T> {
    #[default]
    Missing,
    Valid(T),
    Invalid(String),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for HistoryLimit<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match T::deserialize(deserializer) {
            Ok(value) => Self::Valid(value),
            Err(error) => Self::Invalid(error.to_string()),
        })
    }
}

impl<T: Copy> HistoryLimit<T> {
    pub(crate) fn value(&self) -> Option<T> {
        match self {
            Self::Valid(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn take_error(&mut self) -> Option<String> {
        if let Self::Invalid(error) = self {
            let error = std::mem::take(error);
            *self = Self::Missing;
            Some(error)
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(crate) struct KeybindingEntries {
    pub(crate) bindings: Vec<KeybindingConfig>,
    pub(crate) ignored_keys: Vec<String>,
}

pub(crate) fn keybindings_opt<'de, D>(
    deserializer: D
) -> Result<Option<KeybindingEntries>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<Vec<toml::Value>>::deserialize(deserializer) {
        Ok(Some(entries)) => {
            let mut parsed = KeybindingEntries::default();
            for (index, entry) in entries.into_iter().enumerate() {
                let binding = serde_ignored::deserialize(entry, |path| {
                    parsed
                        .ignored_keys
                        .push(format!("keybindings.{index}.{path}"));
                });
                match binding {
                    Ok(binding) => parsed.bindings.push(binding),
                    Err(error) => {
                        warn!("ignoring keybinding {}: {error}", index + 1);
                    }
                }
            }
            Ok(Some(parsed))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            warn!("failed to parse keybindings in config: {e}");
            Ok(Some(KeybindingEntries::default()))
        }
    }
}

pub(crate) fn shaders_opt<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<toml::Value>::deserialize(deserializer) {
        Ok(Some(toml::Value::String(single))) => Ok(Some(vec![single])),
        Ok(Some(toml::Value::Array(items))) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.into_iter().enumerate() {
                match item {
                    toml::Value::String(text) => out.push(text),
                    other => {
                        warn!(
                            "ignoring shader entry {}: expected string, got {}",
                            index + 1,
                            other.type_str()
                        );
                    }
                }
            }
            Ok(Some(out))
        }
        Ok(Some(other)) => {
            warn!(
                "failed to parse shaders in config: expected string or list of strings, got {}",
                other.type_str()
            );
            Ok(None)
        }
        Ok(None) => Ok(None),
        Err(error) => {
            warn!("failed to parse shaders in config: {error}");
            Ok(None)
        }
    }
}

pub(crate) fn background_blur_opt<'de, D>(
    deserializer: D
) -> Result<Option<BackgroundBlur>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<toml::Value>::deserialize(deserializer) {
        Ok(Some(toml::Value::Boolean(enabled))) => Ok(Some(BackgroundBlur::from_bool(enabled))),
        Ok(Some(toml::Value::Integer(radius))) => {
            if !(0..=i64::from(MAX_BACKGROUND_BLUR_RADIUS)).contains(&radius) {
                warn!(
                    "background_blur value {radius} out of range [0, \
                     {MAX_BACKGROUND_BLUR_RADIUS}]; clamping"
                );
            }
            let clamped = radius.clamp(0, i64::from(MAX_BACKGROUND_BLUR_RADIUS)) as u32;
            Ok(Some(BackgroundBlur::from_radius(clamped)))
        }
        Ok(Some(other)) => {
            warn!(
                "failed to parse background_blur in config: expected boolean or integer, got {}",
                other.type_str()
            );
            Ok(None)
        }
        Ok(None) => Ok(None),
        Err(error) => {
            warn!("failed to parse background_blur in config: {error}");
            Ok(None)
        }
    }
}

pub(crate) fn bool_default<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bool_opt(deserializer).map(Option::unwrap_or_default)
}
