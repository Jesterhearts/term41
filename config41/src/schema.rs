use std::fmt::Display;
use std::path::PathBuf;

use serde::Deserialize;
use smol_str::SmolStr;
use smol_str::ToSmolStr;

use crate::BackgroundBlur;
use crate::BellMode;
use crate::BuiltinShader;
use crate::Config;
use crate::CursorShape;
use crate::CursorStyle;
use crate::DEFAULT_SCROLLBACK;
use crate::PowerPreference;
use crate::ShaderSource;
use crate::StatusLineMode;
use crate::VSync;
use crate::command_editor::CommandEditorSettings;
use crate::command_editor::KEEP_ALL_PERSISTENT_HISTORY;
#[cfg(feature = "file-config")]
use crate::command_editor::build_command_editor;
use crate::compatibility::CompatibilitySettings;
use crate::compatibility::ShellIntegrationSettings;
use crate::compatibility::build_compatibility;
use crate::compatibility::build_shell_integration;
use crate::deserialize::HistoryLimit;
use crate::deserialize::KeybindingEntries;
use crate::deserialize::allow_shift_escape_opt;
use crate::deserialize::background_blur_opt;
use crate::deserialize::bell_mode_opt;
use crate::deserialize::cursor_blink_opt;
use crate::deserialize::cursor_shape_opt;
use crate::deserialize::detect_urls_opt;
use crate::deserialize::dimensions_opt;
use crate::deserialize::float_opt;
use crate::deserialize::fullscreen_opt;
use crate::deserialize::gutter_opt;
use crate::deserialize::keybindings_opt;
use crate::deserialize::log_level_opt;
use crate::deserialize::merge_keybindings_opt;
use crate::deserialize::power_preference_opt;
use crate::deserialize::shaders_opt;
use crate::deserialize::smolstr_opt;
use crate::deserialize::status_line_mode_opt;
use crate::deserialize::u32_opt;
use crate::deserialize::vsync_opt;
use crate::keybindings::KeybindingConfig;
use crate::keybindings::KeybindingRule;
use crate::keybindings::Keybindings;
use crate::palette::ColorsConfig;
use crate::palette::build_palette;
use crate::panes::PanesSettings;
use crate::panes::build_panes;
#[cfg(feature = "file-config")]
use crate::runtime::expand_path;
use crate::security::SecuritySettings;
use crate::security::build_security;

#[derive(Deserialize)]
pub(crate) struct ConfigFile {
    #[serde(default, deserialize_with = "log_level_opt")]
    log_level: Option<log::LevelFilter>,
    #[serde(default, deserialize_with = "fullscreen_opt")]
    fullscreen: Option<bool>,
    #[serde(default, deserialize_with = "dimensions_opt")]
    dimensions: Option<crate::WindowDimensions>,
    #[serde(deserialize_with = "float_opt")]
    #[serde(default)]
    opacity: Option<f32>,
    #[serde(deserialize_with = "background_blur_opt")]
    #[serde(default)]
    background_blur: Option<BackgroundBlur>,
    #[serde(default)]
    fonts: Option<String>,
    #[serde(deserialize_with = "float_opt")]
    #[serde(default)]
    font_size: Option<f32>,
    #[serde(default)]
    scrollback_lines: HistoryLimit<u32>,
    /// Default DEC status-line mode on startup and after hard reset.
    /// `off` hides it; `indicator` shows the emulator-owned indicator line.
    #[serde(deserialize_with = "status_line_mode_opt")]
    #[serde(default)]
    status_line: Option<StatusLineMode>,
    /// Cursor shape: `block`, `underline`, or `beam`.
    #[serde(deserialize_with = "cursor_shape_opt")]
    #[serde(default)]
    cursor_shape: Option<CursorShape>,
    /// Whether the cursor blinks. Defaults to true.
    #[serde(deserialize_with = "cursor_blink_opt")]
    #[serde(default)]
    cursor_blink: Option<bool>,
    /// When true, `keybindings` merges with the built-in defaults instead of
    /// replacing them. Defaults to false.
    #[serde(deserialize_with = "merge_keybindings_opt")]
    #[serde(default)]
    merge_keybindings: Option<bool>,
    /// Keybinding definitions. By default, setting this replaces the default
    /// keybindings entirely (an empty array disables all bindings). When
    /// `merge_keybindings = true`, entries override or unbind defaults while
    /// keeping all other defaults active.
    #[serde(deserialize_with = "keybindings_opt")]
    #[serde(default)]
    keybindings: Option<KeybindingEntries>,
    /// Bell behaviour: `off`, `visual`, or `urgent`.
    #[serde(deserialize_with = "bell_mode_opt")]
    #[serde(default)]
    bell: Option<BellMode>,
    /// Show the shell-integration gutter on the left edge - a thin strip
    /// where OSC 133 prompt rows get a coloured dot marking the last
    /// command's exit status. Defaults to on; disable for a pure
    /// terminal-text view or when the shell doesn't emit OSC 133 at all.
    #[serde(deserialize_with = "gutter_opt")]
    #[serde(default)]
    gutter: Option<bool>,
    #[serde(default, deserialize_with = "allow_shift_escape_opt")]
    allow_shift_escape: Option<bool>,
    /// Detect plain-text http:// and https:// URLs in terminal output.
    #[serde(default, deserialize_with = "detect_urls_opt")]
    detect_urls: Option<bool>,
    /// Preferred power mode for the GPU. See wgpu::PowerPreference docs for
    /// details.
    #[serde(deserialize_with = "power_preference_opt")]
    #[serde(default)]
    power_preference: Option<PowerPreference>,
    /// Whether to enable vsync.
    #[serde(deserialize_with = "vsync_opt")]
    #[serde(default)]
    vsync: Option<VSync>,
    /// Override the monitor's DPI scale factor. When absent, the system
    /// scale factor is used automatically. Set to `1.0` to disable DPI
    /// scaling entirely.
    #[serde(deserialize_with = "float_opt")]
    #[serde(default)]
    dpi_scale: Option<f32>,
    /// Path to an image file to draw behind the terminal cells. PNG is
    /// always supported; GIF (including animated) requires the `oxideav`
    /// cargo feature. Cells with the default background colour become
    /// transparent over the image so it shows through; cells with an
    /// explicit SGR background still paint over the image.
    #[serde(default)]
    background_image: Option<PathBuf>,
    /// Multiplier applied to the background image's RGB. `1.0` paints the
    /// image at full brightness; `0.0` makes it invisible. Useful for
    /// dimming a busy wallpaper enough that text remains readable. The
    /// image's own alpha channel is preserved either way.
    #[serde(deserialize_with = "float_opt")]
    #[serde(default)]
    background_opacity: Option<f32>,
    /// Ordered list of terminal-only post-processing shaders (built-in names
    /// such as `"crt"` or paths to Shadertoy-compatible GLSL files).
    #[serde(deserialize_with = "shaders_opt")]
    #[serde(default)]
    shaders: Option<Vec<String>>,

    #[serde(deserialize_with = "smolstr_opt")]
    #[serde(default)]
    new_tab_text: Option<SmolStr>,

    /// Supersampling factor for font rasterization. Higher values produce
    /// smoother results at the cost of increased CPU usage and memory
    /// consumption. Default is 4.
    #[serde(deserialize_with = "u32_opt")]
    #[serde(default)]
    font_supersampling: Option<u32>,

    /// Color palette in Rio format.
    #[serde(default)]
    colors: Option<ColorsConfig>,
    /// Security-sensitive settings.
    #[serde(default)]
    security: Option<SecuritySettings>,
    #[serde(default)]
    compatibility: Option<CompatibilitySettings>,
    #[serde(default)]
    shell_integration: Option<ShellIntegrationSettings>,
    #[serde(default)]
    command_editor: Option<CommandEditorSettings>,
    #[serde(default)]
    panes: Option<PanesSettings>,
}

fn bounded_setting(
    value: Option<f32>,
    name: &str,
    default: f32,
    min: f32,
    max: f32,
) -> f32 {
    bounded_optional_setting(value, name, min, max).unwrap_or(default)
}

fn bounded_optional_setting(
    value: Option<f32>,
    name: &str,
    min: f32,
    max: f32,
) -> Option<f32> {
    let value = value?;
    if !value.is_finite() {
        warn!("invalid {name}: {value}; ignoring setting");
        return None;
    }
    if !(min..=max).contains(&value) {
        warn!("{name} value {value} out of range [{min}, {max}]; clamping");
    }
    Some(value.clamp(min, max))
}

fn bounded_integer(
    value: Option<u32>,
    name: &str,
    default: u32,
    min: u32,
    max: u32,
) -> u32 {
    let Some(value) = value else {
        return default;
    };
    if !(min..=max).contains(&value) {
        warn!("{name} value {value} out of range [{min}, {max}]; clamping");
    }
    value.clamp(min, max)
}

#[derive(Debug)]
pub(crate) struct ParsedConfig {
    pub(crate) config: Config,
    #[cfg(feature = "file-config")]
    pub(crate) configured_limits: crate::HistoryLimits,
    invalid_history: InvalidHistoryLimits,
}

#[derive(Debug)]
struct InvalidHistoryLimits {
    scrollback_lines: Option<String>,
    max_history: Option<String>,
    max_persistent_history_per_dir: Option<String>,
}

impl ParsedConfig {
    #[cfg(feature = "file-config")]
    pub(crate) fn valid_persistent_history_limit(&self) -> Option<usize> {
        self.invalid_history
            .max_persistent_history_per_dir
            .is_none()
            .then_some(self.config.command_editor.max_persistent_history_per_dir)
    }

    pub(crate) fn resolve(
        mut self,
        previous: Option<&Config>,
    ) -> Config {
        macro_rules! keep_previous {
            ($error:ident; $field:ident $(.$nested:ident)*) => {
                if let Some(error) = self.invalid_history.$error {
                    let key = concat!(stringify!($field) $(, ".", stringify!($nested))*);
                    let limit = &mut self.config.$field$(.$nested)*;
                    if let Some(previous) = previous {
                        *limit = previous.$field$(.$nested)*;
                        warn!("invalid {key} in config: {error}; keeping previous value {limit}");
                    } else {
                        warn!("invalid {key} in config: {error}; using default {limit}");
                    }
                }
            };
        }
        keep_previous!(scrollback_lines; scrollback_lines);
        keep_previous!(max_history; command_editor.max_history);
        if let Some(error) = self.invalid_history.max_persistent_history_per_dir {
            let key = "command_editor.max_persistent_history_per_dir";
            let limit = &mut self.config.command_editor.max_persistent_history_per_dir;
            if let Some(previous) = previous {
                *limit = previous.command_editor.max_persistent_history_per_dir;
                warn!("invalid {key} in config: {error}; keeping previous value {limit}");
            } else {
                *limit = KEEP_ALL_PERSISTENT_HISTORY;
                warn!("invalid {key} in config: {error}; keeping all persistent history");
            }
        }
        self.config
    }
}

impl Config {
    /// Parse without discovery, file reads or expansion. Explicit directories
    /// replace supplied defaults unless `merge_extra_dirs` is explicitly true.
    pub fn parse_embedded(
        contents: &str,
        dirs: Vec<std::path::PathBuf>,
    ) -> Result<Self, toml::de::Error> {
        parse_settings(
            contents,
            &"embedded",
            |raw| {
                crate::command_editor::resolve_editor(
                    raw,
                    dirs,
                    crate::command_editor::BinaryDirsMode::Embedded,
                )
            },
            std::convert::identity,
        )
        .map(|parsed| parsed.resolve(None))
    }
}
#[cfg(feature = "file-config")]
pub(crate) fn parse_config(
    contents: &str,
    source: &dyn Display,
) -> Result<ParsedConfig, toml::de::Error> {
    parse_settings(contents, source, build_command_editor, expand_path)
}
fn parse_settings(
    contents: &str,
    source: &dyn Display,
    build_command_editor: impl FnOnce(Option<CommandEditorSettings>) -> crate::CommandEditorConfig,
    expand_path: fn(std::path::PathBuf) -> std::path::PathBuf,
) -> Result<ParsedConfig, toml::de::Error> {
    let (mut file, ignored_keys) = parse_config_file(contents)?;
    for key in ignored_keys {
        warn!("ignored unknown config key: {key}");
    }

    let cursor_style = build_cursor_style(file.cursor_shape, file.cursor_blink);
    let merge_keybindings = file.merge_keybindings.unwrap_or(false);
    let keybindings = build_keybindings(
        file.keybindings.map(|entries| entries.bindings),
        merge_keybindings,
        source,
    );
    let palette = build_palette(file.colors);
    let security = build_security(file.security);
    let compatibility = build_compatibility(file.compatibility);
    let shell_integration = build_shell_integration(file.shell_integration);
    let panes = build_panes(file.panes);
    let invalid_history = InvalidHistoryLimits {
        scrollback_lines: file.scrollback_lines.take_error(),
        max_history: file
            .command_editor
            .as_mut()
            .and_then(|editor| editor.max_history.take_error()),
        max_persistent_history_per_dir: file
            .command_editor
            .as_mut()
            .and_then(|editor| editor.max_persistent_history_per_dir.take_error()),
    };
    #[cfg(feature = "file-config")]
    let has_persistent_history_limit = file
        .command_editor
        .as_ref()
        .and_then(|editor| editor.max_persistent_history_per_dir.value())
        .is_some();
    #[cfg(feature = "file-config")]
    let has_commands = file
        .command_editor
        .as_ref()
        .and_then(|editor| editor.max_history.value())
        .is_some();
    let command_editor = build_command_editor(file.command_editor);
    let new_tab_text = file.new_tab_text.unwrap_or('⮒'.to_smolstr());

    let scrollback_lines = bounded_integer(
        file.scrollback_lines.value(),
        "scrollback_lines",
        DEFAULT_SCROLLBACK,
        0,
        1_000_000,
    );
    #[cfg(feature = "file-config")]
    let configured_limits = crate::HistoryLimits {
        scrollback: file.scrollback_lines.value().map(|_| scrollback_lines),
        commands: has_commands.then_some(command_editor.max_history),
        per_directory: has_persistent_history_limit
            .then_some(command_editor.max_persistent_history_per_dir),
    };
    let config = Config {
        log_level: file.log_level.unwrap_or(log::LevelFilter::Warn),
        fullscreen: file.fullscreen.unwrap_or_default(),
        dimensions: file.dimensions.unwrap_or_default(),
        opacity: bounded_setting(file.opacity, "opacity", 1.0, 0.0, 1.0),
        background_blur: file.background_blur.unwrap_or_default(),
        fonts: file.fonts,
        font_size: bounded_setting(file.font_size, "font_size", 24.0, 1.0, 256.0),
        scrollback_lines,
        status_line: file.status_line.unwrap_or_default(),
        cursor_style,
        keybindings,
        bell: file.bell.unwrap_or_default(),
        gutter: file.gutter.unwrap_or(true),
        allow_shift_escape: file.allow_shift_escape.unwrap_or(true),
        detect_urls: file.detect_urls.unwrap_or(true),
        power_preference: file.power_preference.unwrap_or_default(),
        vsync: file.vsync.unwrap_or(VSync::Auto),
        dpi_scale: bounded_optional_setting(file.dpi_scale, "dpi_scale", 0.25, 4.0),
        background_image: file.background_image.map(expand_path),
        background_opacity: bounded_setting(
            file.background_opacity,
            "background_opacity",
            1.0,
            0.0,
            1.0,
        ),
        shaders: build_shaders(file.shaders, expand_path),
        font_supersampling: bounded_integer(file.font_supersampling, "font_supersampling", 4, 1, 8),
        palette,
        feature_permissions: security.feature_permissions,
        limits: security.limits,
        script_permissions: security.script_permissions,
        compatibility,
        shell_integration,
        command_editor,
        panes,
        new_tab_text,
    };
    Ok(ParsedConfig {
        config,
        #[cfg(feature = "file-config")]
        configured_limits,
        invalid_history,
    })
}

pub(crate) fn parse_config_file(
    contents: &str
) -> Result<(ConfigFile, Vec<String>), toml::de::Error> {
    let mut ignored = vec![];
    let deserializer = toml::Deserializer::parse(contents)?;
    let mut file: ConfigFile = serde_ignored::deserialize(deserializer, |path| {
        ignored.push(normalize_ignored_path(&path.to_string()));
    })?;
    if let Some(entries) = &mut file.keybindings {
        ignored.extend(
            entries
                .ignored_keys
                .drain(..)
                .map(|path| normalize_ignored_path(&path)),
        );
    }
    Ok((file, ignored))
}

fn normalize_ignored_path(path: &str) -> String {
    path.split('.')
        .filter(|segment| *segment != "?")
        .collect::<Vec<_>>()
        .join(".")
}

/// Map the optional `keybindings = [...]` and `merge_keybindings` TOML fields
/// onto a [`Keybindings`]. Returns [`Keybindings::defaults`] when
/// `keybindings` is absent. When `merge_keybindings` is false (the default), a
/// supplied list replaces the defaults, even if it contains no valid entries.
/// When `merge_keybindings` is true, valid entries override or unbind matching
/// defaults while keeping all other defaults active.
fn build_keybindings(
    raw: Option<Vec<KeybindingConfig>>,
    merge_keybindings: bool,
    path: &dyn Display,
) -> Keybindings {
    let Some(entries) = raw else {
        return Keybindings::defaults();
    };
    let mut rules = Vec::with_capacity(entries.len());
    for entry in entries {
        match KeybindingRule::from_config_entry(entry) {
            Ok(rule) => rules.push(rule),
            Err(e) => warn!("invalid keybinding in {path}: {e}"),
        }
    }
    if merge_keybindings {
        Keybindings::merged_with_defaults(rules)
    } else {
        Keybindings::from_rules(rules)
    }
}

fn build_shaders(
    raw: Option<Vec<String>>,
    expand_path: fn(PathBuf) -> PathBuf,
) -> Vec<ShaderSource> {
    let Some(entries) = raw else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.trim().is_empty() {
            warn!("ignoring empty shader entry in config");
            continue;
        }
        if entry.eq_ignore_ascii_case("crt") {
            out.push(ShaderSource::Builtin(BuiltinShader::Crt));
        } else {
            out.push(ShaderSource::Path(expand_path(PathBuf::from(entry))));
        }
    }
    out
}

/// Map the optional shape + blink toml fields onto a [`CursorStyle`]. Falls
/// back to [`CursorStyle::default`] when both are absent. Unknown shape names
/// log a warning and default to block.
fn build_cursor_style(
    shape: Option<CursorShape>,
    blink: Option<bool>,
) -> CursorStyle {
    let mut style = CursorStyle::default();
    if let Some(s) = shape {
        style.shape = s;
    }
    if let Some(b) = blink {
        style.blink = b;
    }
    style
}

#[cfg(test)]
mod numeric_tests {
    use super::Config;

    #[test]
    fn non_finite_visual_settings_use_defaults() {
        for value in ["-inf", "nan"] {
            let text =
                format!("opacity = {value}\nbackground_opacity = {value}\ndpi_scale = {value}");
            let config = Config::parse_embedded(&text, Vec::new()).unwrap();
            assert_eq!(config.opacity, 1.0);
            assert_eq!(config.background_opacity, 1.0);
            assert_eq!(config.dpi_scale, None);
        }
    }

    #[test]
    fn finite_visual_settings_clamp_to_supported_ranges() {
        for (value, opacity, dpi) in [(-2, 0.0, 0.25), (5, 1.0, 4.0)] {
            let text = format!(
                "opacity = {value}.0\nbackground_opacity = {value}.0\ndpi_scale = {value}.0"
            );
            let config = Config::parse_embedded(&text, Vec::new()).unwrap();
            assert_eq!(config.opacity, opacity);
            assert_eq!(config.background_opacity, opacity);
            assert_eq!(config.dpi_scale, Some(dpi));
        }
    }

    #[test]
    fn embedded_limits_apply_to_settings() {
        let config = Config::parse_embedded(
            "scrollback_lines = 1\n[command_editor]\nmax_history = \
             2\nmax_persistent_history_per_dir = 3",
            Vec::new(),
        )
        .unwrap();
        assert_eq!(config.scrollback_lines, 1);
        assert_eq!(config.command_editor.max_history, 2);
        assert_eq!(config.command_editor.max_persistent_history_per_dir, 3);
    }

    #[test]
    fn shaders_accepts_builtins_paths_single_string_and_ignores_invalid_entries() {
        use std::path::PathBuf;

        use crate::BuiltinShader;
        use crate::ShaderSource;

        let defaults = Config::parse_embedded("", Vec::new()).unwrap();
        assert!(defaults.shaders.is_empty());

        let single = Config::parse_embedded("shaders = \"CRT\"", Vec::new()).unwrap();
        assert_eq!(
            single.shaders,
            vec![ShaderSource::Builtin(BuiltinShader::Crt)]
        );

        let chain = Config::parse_embedded(
            "shaders = [\"/tmp/bloom.glsl\", \"crt\", \"\", 42, \"./crt\"]",
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            chain.shaders,
            vec![
                ShaderSource::Path(PathBuf::from("/tmp/bloom.glsl")),
                ShaderSource::Builtin(BuiltinShader::Crt),
                ShaderSource::Path(PathBuf::from("./crt")),
            ]
        );

        let wrong_type = Config::parse_embedded("shaders = 123", Vec::new()).unwrap();
        assert!(wrong_type.shaders.is_empty());
    }

    #[test]
    fn embedded_merge_keybindings_supports_merge_override_and_unbind() {
        use crate::keybindings::Action;
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;

        let merged = Config::parse_embedded(
            r#"
merge_keybindings = true
keybindings = [
    { keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" },
    { keys = "Ctrl+Shift+W", action = "None" },
]
"#,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            merged.keybindings.lookup_key(&KeySpec::Char('f'), ctrl_alt),
            Some(Action::JumpToPreviousFailed)
        );
        assert_eq!(
            merged
                .keybindings
                .lookup_key(&KeySpec::Char('w'), ctrl_shift),
            None
        );
        assert_eq!(
            merged
                .keybindings
                .lookup_key(&KeySpec::Char('c'), ctrl_shift),
            Some(Action::Copy)
        );

        let replaced = Config::parse_embedded(
            r#"
merge_keybindings = false
keybindings = [{ keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" }]
"#,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            replaced
                .keybindings
                .lookup_key(&KeySpec::Char('c'), ctrl_shift),
            None
        );
    }
}
