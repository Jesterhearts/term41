#![deny(unsafe_code)]

#[macro_use]
extern crate log;
extern crate palette as palette_crate;

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::num::NonZeroU32;
use std::path::PathBuf;

use serde::Deserialize;
use smol_str::SmolStr;
use smol_str::ToSmolStr;

mod command_editor;
mod compatibility;
mod deserialize;
pub mod keybindings;
mod palette;
mod panes;
#[cfg(feature = "file-config")]
mod runtime;
mod schema;
mod security;

pub use command_editor::CommandCompletionConfig;
pub use command_editor::CommandEditorConfig;
pub use command_editor::SubcommandCompletionConfig;
pub use compatibility::CompatibilityConfig;
pub use compatibility::EmojiCompatibilityMode;
pub use compatibility::KittyCursorMovement;
pub use compatibility::S8C1T;
pub use compatibility::SgrPixelOrigin;
pub use compatibility::ShellIntegrationConfig;
pub use palette::ColorPalette;
pub use palette::default_bg;
pub use palette::default_fg;
pub use panes::DEFAULT_INACTIVE_PANE_DIM;
pub use panes::DEFAULT_PANE_DIVIDER_WIDTH;
pub use panes::MAX_INACTIVE_PANE_DIM;
pub use panes::MAX_PANE_DIVIDER_WIDTH;
pub use panes::MIN_PANE_DIVIDER_WIDTH;
pub use panes::PanesConfig;
#[cfg(feature = "file-config")]
pub use runtime::ConfigChange;
#[cfg(feature = "file-config")]
pub use runtime::ConfigReload;
#[cfg(feature = "file-config")]
pub use runtime::ConfigSnapshot;
#[cfg(feature = "file-config")]
pub use runtime::HistoryLimits;
#[cfg(feature = "file-config")]
pub use runtime::apply_history_limits;
#[cfg(feature = "file-config")]
pub use runtime::cache_dir_path;
#[cfg(feature = "file-config")]
pub use runtime::config;
#[cfg(feature = "file-config")]
pub use runtime::config_snapshot;
#[cfg(feature = "file-config")]
pub use runtime::data_dir_path;
#[cfg(feature = "file-config")]
pub(crate) use runtime::expand_path;
#[cfg(feature = "file-config")]
pub use runtime::history_db_path;
#[cfg(feature = "file-config")]
pub use runtime::init_config;
#[cfg(feature = "file-config")]
pub use runtime::logs_dir_path;
#[cfg(feature = "file-config")]
pub use runtime::profile_dir;
#[cfg(feature = "file-config")]
pub use runtime::recordings_dir_path;
#[cfg(feature = "file-config")]
pub use runtime::scripts_dir_path;
#[cfg(feature = "file-config")]
pub use runtime::workspaces_file_path;
pub use security::ClipboardPermissions;
pub use security::FeaturePermissions;
pub use security::NotificationSecurityConfig;
pub use security::PermissionPolicy;
pub use security::ProgramAllowlist;
pub use security::TerminalLimits;
pub use utils41::ScriptPermissions;

pub(crate) fn dedupe_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in paths {
        if !path.as_os_str().is_empty() && seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

pub const DEFAULT_SCROLLBACK: u32 = 10_000;
pub const DEFAULT_BACKGROUND_BLUR_RADIUS: u32 = 20;
pub const MAX_BACKGROUND_BLUR_RADIUS: u32 = 100;
pub const MAX_MACRO_BYTES: usize = 6 * 1024;
pub const MAX_MACRO_INVOCATION_DEPTH: usize = 32;
pub const MAX_UDK_BYTES: usize = 256;
pub const MAX_DECUDK_PAYLOAD_BYTES: usize = 2048;
pub const MAX_DRCS_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_DRCS_TOTAL_STORAGE_BYTES: usize = 256 * 1024;

#[derive(Debug, Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PowerPreference {
    #[default]
    #[serde(alias = "none")]
    Auto,
    LowPower,
    HighPerformance,
}

/// Geometry of the cursor overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CursorShape {
    /// Full-cell block. The glyph beneath inverts so the character stays
    /// readable.
    #[default]
    Block,
    /// Thin horizontal bar at the bottom of the cell.
    #[serde(alias = "underscore")]
    Underline,
    /// Thin vertical bar at the left edge of the cell.
    #[serde(alias = "bar")]
    #[serde(alias = "ibeam")]
    Beam,
}

/// Combined shape + blink state. `Default` matches the long-standing xterm
/// default of a blinking block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorStyle {
    /// Cursor overlay geometry.
    pub shape: CursorShape,
    /// Whether the renderer should blink the cursor.
    pub blink: bool,
}

impl Default for CursorStyle {
    fn default() -> Self {
        Self {
            shape: CursorShape::Block,
            blink: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StatusLineMode {
    #[default]
    Off,
    Indicator,
}

/// VSync mode for frame presentation. See the `vsync` config key and the
/// `Config::vsync` field for details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VSync {
    /// Let the OS decide when to present frames. This is the default and
    /// usually means "sync to the display's refresh rate", but some
    /// platforms may choose a different strategy.
    #[default]
    Auto,
    /// Try using fast-vsync or similar techniques to present frames immediately
    /// when they're ready, without screen tearing.
    Fast,
    /// Present frames as soon as they're ready, even if that means tearing.
    Off,
    /// Wait for the next vertical blanking interval before presenting each
    /// frame. Eliminates tearing at the cost of increased latency and
    /// potential stuttering if the render time exceeds the display's refresh
    /// period.
    On,
}

/// What to do when the foreground app rings the bell (BEL / `\x07`).
///
/// Default is [`BellMode::Off`] because shells like bash ring the bell on
/// completion-ambiguity by default; most users find that surprising rather
/// than useful out of the box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BellMode {
    /// Ignore the bell entirely.
    #[default]
    #[serde(alias = "none", alias = "false")]
    Off,
    /// Briefly flash the screen.
    #[serde(alias = "flash")]
    Visual,
    /// Ask the compositor to mark the window as needing attention
    /// (taskbar bobbing on macOS, urgency hint on X11/Wayland). Quiet
    /// when the window is focused; eye-catching when it isn't.
    #[serde(alias = "attention")]
    Urgent,
}

/// Requested size of a new window in terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct WindowDimensions {
    columns: u32,
    rows: u32,
}

impl Default for WindowDimensions {
    fn default() -> Self {
        Self {
            columns: 80,
            rows: 24,
        }
    }
}

impl WindowDimensions {
    /// Maximum supported extent in terminal cells for either columns or rows.
    pub const MAX_EXTENT: u32 = 512;

    /// Construct validated window dimensions within the supported `1..=512`
    /// range for both columns and rows.
    pub fn new(
        columns: u32,
        rows: u32,
    ) -> Option<Self> {
        ((1..=Self::MAX_EXTENT).contains(&columns) && (1..=Self::MAX_EXTENT).contains(&rows))
            .then_some(Self { columns, rows })
    }

    /// Construct window dimensions by clamping positive column and row counts
    /// to `1..=512`. Returns `None` if either dimension is zero.
    pub fn clamped(
        columns: u32,
        rows: u32,
    ) -> Option<Self> {
        (columns > 0 && rows > 0).then_some(Self {
            columns: columns.min(Self::MAX_EXTENT),
            rows: rows.min(Self::MAX_EXTENT),
        })
    }

    pub fn grid(self) -> (u32, u32) {
        (self.columns, self.rows)
    }
}

impl TryFrom<String> for WindowDimensions {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        // The shell can allocate its grid before the window manager limits the
        // size.
        let extent = |text: &str| {
            text.trim()
                .parse::<u32>()
                .ok()
                .filter(|n| (1..=512).contains(n))
                .ok_or("columns and rows must each be between 1 and 512")
        };
        let (columns, rows) = value
            .split_once(['x', 'X'])
            .ok_or("expected columns x rows, such as 80x24")?;
        Ok(Self {
            columns: extent(columns)?,
            rows: extent(rows)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinShader {
    Crt,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ShaderSource {
    Builtin(BuiltinShader),
    Path(PathBuf),
}

/// Validated backdrop blur radius in `[1, MAX_BACKGROUND_BLUR_RADIUS]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundBlurRadius(NonZeroU32);

impl BackgroundBlurRadius {
    pub const DEFAULT: Self = Self(NonZeroU32::new(DEFAULT_BACKGROUND_BLUR_RADIUS).unwrap());

    pub fn new(radius: u32) -> Option<Self> {
        let clamped = radius.min(MAX_BACKGROUND_BLUR_RADIUS);
        NonZeroU32::new(clamped).map(Self)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}

/// Window backdrop blur requested from the OS compositor when the window is
/// translucent (`opacity < 1.0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackgroundBlur {
    #[default]
    Disabled,
    Enabled(BackgroundBlurRadius),
}

impl BackgroundBlur {
    pub fn from_bool(enabled: bool) -> Self {
        if enabled {
            Self::Enabled(BackgroundBlurRadius::DEFAULT)
        } else {
            Self::Disabled
        }
    }

    pub fn from_radius(radius: u32) -> Self {
        match BackgroundBlurRadius::new(radius) {
            Some(radius) => Self::Enabled(radius),
            None => Self::Disabled,
        }
    }

    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled(_))
    }

    pub fn radius(self) -> Option<u32> {
        match self {
            Self::Disabled => None,
            Self::Enabled(radius) => Some(radius.get()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub log_level: log::LevelFilter,
    /// Start maximized. Keep the `fullscreen` key for compatibility.
    pub fullscreen: bool,
    /// Restore the latest saved workspace layout on normal startup.
    pub restore_workspace_on_startup: bool,
    pub dimensions: WindowDimensions,
    pub opacity: f32,
    pub background_blur: BackgroundBlur,
    pub fonts: Option<String>,
    pub font_size: f32,
    pub scrollback_lines: u32,
    pub status_line: StatusLineMode,
    pub cursor_style: CursorStyle,
    pub keybindings: keybindings::Keybindings,
    pub bell: BellMode,
    pub gutter: bool,
    /// Allow applications to request Shift-modified mouse events with
    /// XTSHIFTESCAPE.
    pub allow_shift_escape: bool,
    /// Detect plain-text http:// and https:// URLs in terminal output.
    pub detect_urls: bool,
    pub power_preference: PowerPreference,
    pub vsync: VSync,
    /// Override the monitor's DPI scale factor. `None` = automatic (use the
    /// system scale factor). `Some(x)` = use `x` regardless of monitor.
    pub dpi_scale: Option<f32>,
    /// Optional wallpaper image painted behind terminal cells.
    pub background_image: Option<PathBuf>,
    /// RGB multiplier applied to the background image. Always in `[0.0, 1.0]`.
    pub background_opacity: f32,
    /// Ordered list of terminal-only post-processing shaders (hardware renderer
    /// only).
    pub shaders: Vec<ShaderSource>,
    /// Supersampling factor for font rasterization. Higher values produce
    /// smoother results at the cost of increased CPU usage and memory
    /// consumption. Default is 4.
    pub font_supersampling: u32,
    pub new_tab_text: SmolStr,
    /// Color palette (ANSI 16 colors, default fg/bg, cursor, selection).
    pub palette: ColorPalette,
    pub feature_permissions: FeaturePermissions,
    pub notification_security: NotificationSecurityConfig,
    pub limits: TerminalLimits,
    pub script_permissions: BTreeMap<String, ScriptPermissions>,
    pub compatibility: CompatibilityConfig,
    pub shell_integration: ShellIntegrationConfig,
    pub command_editor: CommandEditorConfig,
    pub panes: PanesConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            log_level: log::LevelFilter::Warn,
            fullscreen: false,
            restore_workspace_on_startup: false,
            dimensions: WindowDimensions::default(),
            opacity: 1.0,
            background_blur: BackgroundBlur::Disabled,
            fonts: None,
            font_size: 24.0,
            scrollback_lines: DEFAULT_SCROLLBACK,
            status_line: StatusLineMode::Off,
            cursor_style: CursorStyle::default(),
            keybindings: keybindings::Keybindings::defaults(),
            bell: BellMode::default(),
            gutter: true,
            allow_shift_escape: true,
            detect_urls: true,
            power_preference: PowerPreference::default(),
            vsync: VSync::Auto,
            dpi_scale: None,
            background_image: None,
            background_opacity: 1.0,
            shaders: Vec::new(),
            font_supersampling: 4,
            palette: ColorPalette::default(),
            feature_permissions: FeaturePermissions::default(),
            notification_security: NotificationSecurityConfig::default(),
            new_tab_text: '⮒'.to_smolstr(),
            limits: TerminalLimits::default(),
            script_permissions: BTreeMap::new(),
            compatibility: CompatibilityConfig::default(),
            shell_integration: ShellIntegrationConfig::default(),
            command_editor: CommandEditorConfig::default(),
            panes: PanesConfig::default(),
        }
    }
}

#[cfg(feature = "file-config")]
#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::palette_crate::Srgb;

    #[test]
    fn dedupe_paths_preserves_the_first_occurrence_and_omits_empty_paths() {
        let paths: Vec<_> = (0..4096)
            .rev()
            .map(|index| PathBuf::from(format!("catalogs/{index}.json")))
            .collect();
        let input = paths
            .iter()
            .chain(paths.iter().rev())
            .cloned()
            .chain([PathBuf::new()]);
        assert_eq!(dedupe_paths(input), paths);
    }

    fn parse(s: &str) -> Config {
        crate::schema::parse_config(s, &"<test>")
            .expect("valid test configuration")
            .resolve(None)
    }

    #[test]
    fn new_window_settings_use_independent_defaults() {
        let defaults = parse("");
        assert!(!defaults.fullscreen);
        assert_eq!(defaults.dimensions.grid(), (80, 24));
        let configured = parse("fullscreen = true\ndimensions = '120x40'");
        assert!(configured.fullscreen);
        assert_eq!(configured.dimensions.grid(), (120, 40));
        for value in ["'0x24'", "'80x0'", "'513x24'", "'80x24x2'", "'bad'", "42"] {
            let config = parse(&format!("fullscreen = true\ndimensions = {value}"));
            assert!(config.fullscreen);
            assert_eq!(config.dimensions.grid(), (80, 24));
        }
        let config = parse("fullscreen = 'yes'\ndimensions = '512x1'");
        assert!(!config.fullscreen);
        assert_eq!(config.dimensions.grid(), (512, 1));
    }

    #[test]
    fn log_level_accepts_named_levels_and_defaults_to_warn() {
        for level in log::LevelFilter::iter() {
            let name = level.as_str().to_ascii_lowercase();
            assert_eq!(parse(&format!("log_level = '{name}'")).log_level, level);
        }
        for input in ["", "log_level = 'verbose'", "log_level = 42"] {
            let config = parse(&format!("{input}\ngutter = false"));
            assert_eq!(config.log_level, log::LevelFilter::Warn);
            assert!(!config.gutter);
        }
    }

    #[test]
    fn keybinding_lists_distinguish_empty_invalid_and_mixed_entries() {
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let key = KeySpec::Char('w');
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            parse("").keybindings.lookup_key(&key, mods),
            Some(keybindings::Action::CloseActiveTab)
        );
        assert_eq!(
            parse("keybindings = []").keybindings.lookup_key(&key, mods),
            None
        );
        assert_eq!(
            parse(r#"keybindings = [{ keys = "Ctrl+Shift+W", action = "unknown" }]"#)
                .keybindings
                .lookup_key(&key, mods),
            None
        );
        assert_eq!(
            parse("keybindings = false")
                .keybindings
                .lookup_key(&key, mods),
            None
        );
        assert_eq!(
            parse(
                r#"keybindings = [
                    { keys = "Ctrl+Shift+W", action = "Copy" },
                    { keys = "Ctrl+Shift+W", action = "unknown" },
                    { keys = "Ctrl+Shift+W", action = "Paste" },
                ]"#
            )
            .keybindings
            .lookup_key(&key, mods),
            Some(keybindings::Action::Copy)
        );
    }

    #[test]
    fn keybindings_accept_a_literal_plus_as_the_key() {
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let config = parse(
            r#"keybindings = [
                { keys = "+", action = "Copy" },
                { keys = "Ctrl++", action = "Paste" },
                { keys = "Ctrl + Shift + +", action = "ScrollPageUp" },
            ]"#,
        );
        let plus = KeySpec::Char('+');
        assert_eq!(
            config.keybindings.lookup_key(&plus, KeyModifiers::empty()),
            Some(keybindings::Action::Copy)
        );
        assert_eq!(
            config.keybindings.lookup_key(&plus, KeyModifiers::CONTROL),
            Some(keybindings::Action::Paste)
        );
        assert_eq!(
            config
                .keybindings
                .lookup_key(&plus, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            Some(keybindings::Action::ScrollPageUp)
        );
    }

    fn configuration_examples() -> impl Iterator<Item = &'static str> {
        include_str!("../../CONFIGURATION.md")
            .split("```toml\n")
            .skip(1)
            .map(|block| block.split_once("```").expect("closed TOML example").0)
    }

    #[test]
    fn configuration_examples_use_known_settings() {
        for example in configuration_examples() {
            assert_eq!(ignored_keys(example), Vec::<String>::new(), "{example}");
        }
    }

    #[test]
    fn documented_security_limits_match_defaults() {
        let example = configuration_examples()
            .find(|example| example.contains("[security.limits]"))
            .expect("security limits example");
        assert_eq!(parse(example).limits, TerminalLimits::default());
    }

    #[test]
    fn configuration_example_applies_the_keybindings_at_the_root() {
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let example = configuration_examples()
            .find(|example| example.contains("keybindings ="))
            .expect("keybindings example");
        let config = parse(example);
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            config.keybindings.lookup_key(
                &KeySpec::Char('f'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
            Some(keybindings::Action::JumpToPreviousFailed)
        );
        assert_eq!(
            config
                .keybindings
                .lookup_key(&KeySpec::Char('p'), ctrl_shift),
            Some(keybindings::Action::OpenCommandPalette)
        );
        let close_tab = KeySpec::Char('w');
        assert_eq!(config.keybindings.lookup_key(&close_tab, ctrl_shift), None);
        assert_eq!(
            Config::default()
                .keybindings
                .lookup_key(&close_tab, ctrl_shift),
            Some(keybindings::Action::CloseActiveTab)
        );
    }

    #[test]
    fn configuration_example_merges_keybindings_when_enabled() {
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let example = configuration_examples()
            .find(|example| example.contains("merge_keybindings = true"))
            .expect("merged keybindings example");
        let config = parse(example);
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;

        assert_eq!(
            config.keybindings.lookup_key(&KeySpec::Char('f'), ctrl_alt),
            Some(keybindings::Action::JumpToPreviousFailed)
        );
        assert_eq!(
            config
                .keybindings
                .lookup_key(&KeySpec::Char('w'), ctrl_shift),
            None
        );
        assert_eq!(
            config
                .keybindings
                .lookup_key(&KeySpec::Char('c'), ctrl_shift),
            Some(keybindings::Action::Copy)
        );
        assert_eq!(
            config
                .keybindings
                .lookup_key(&KeySpec::Char('p'), ctrl_shift),
            Some(keybindings::Action::OpenCommandPalette)
        );
    }

    #[test]
    fn merge_keybindings_merges_overrides_and_unbinds_defaults() {
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;

        let merged = parse(
            r#"
merge_keybindings = true
keybindings = [
    { keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" },
    { keys = "Ctrl+Shift+C", action = "OpenRegexSearch" },
    { keys = "Ctrl+Shift+W", action = "None" },
    { keys = "Ctrl+Shift+N", action = "Unbind" },
]
"#,
        );
        assert_eq!(
            merged.keybindings.lookup_key(&KeySpec::Char('f'), ctrl_alt),
            Some(keybindings::Action::JumpToPreviousFailed)
        );
        assert_eq!(
            merged
                .keybindings
                .lookup_key(&KeySpec::Char('c'), ctrl_shift),
            Some(keybindings::Action::OpenRegexSearch)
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
                .lookup_key(&KeySpec::Char('n'), ctrl_shift),
            None
        );
        assert_eq!(
            merged
                .keybindings
                .lookup_key(&KeySpec::Char('v'), ctrl_shift),
            Some(keybindings::Action::Paste)
        );
    }

    #[test]
    fn merge_keybindings_handles_empty_missing_invalid_and_array_tables() {
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;

        for source in [
            "merge_keybindings = true",
            "merge_keybindings = true\nkeybindings = []",
            "merge_keybindings = true\nkeybindings = false",
            r#"merge_keybindings = true
keybindings = [{ keys = "Ctrl+Shift+W", action = "unknown" }]"#,
        ] {
            assert_eq!(
                parse(source)
                    .keybindings
                    .lookup_key(&KeySpec::Char('w'), ctrl_shift),
                Some(keybindings::Action::CloseActiveTab),
                "{source}"
            );
        }

        let array_tables = parse(
            r#"
merge_keybindings = true

[[keybindings]]
keys = "Ctrl+Alt+F"
action = "JumpToPreviousFailed"

[[keybindings]]
keys = "Ctrl+Shift+W"
action = "None"
"#,
        );
        assert_eq!(
            array_tables
                .keybindings
                .lookup_key(&KeySpec::Char('f'), ctrl_alt),
            Some(keybindings::Action::JumpToPreviousFailed)
        );
        assert_eq!(
            array_tables
                .keybindings
                .lookup_key(&KeySpec::Char('w'), ctrl_shift),
            None
        );
        assert_eq!(
            array_tables
                .keybindings
                .lookup_key(&KeySpec::Char('c'), ctrl_shift),
            Some(keybindings::Action::Copy)
        );

        let invalid_merge = parse(
            r#"
merge_keybindings = "yes"
keybindings = [{ keys = "Ctrl+Alt+F", action = "JumpToPreviousFailed" }]
"#,
        );
        assert_eq!(
            invalid_merge
                .keybindings
                .lookup_key(&KeySpec::Char('f'), ctrl_alt),
            Some(keybindings::Action::JumpToPreviousFailed)
        );
        assert_eq!(
            invalid_merge
                .keybindings
                .lookup_key(&KeySpec::Char('c'), ctrl_shift),
            None
        );

        let extra_field = r#"
merge_keybindings = true
keybindings = [{ keys = "Ctrl+Shift+W", action = "None", note = "disable" }]
"#;
        assert_eq!(ignored_keys(extra_field), ["keybindings.0.note"]);
        assert_eq!(
            parse(extra_field)
                .keybindings
                .lookup_key(&KeySpec::Char('w'), ctrl_shift),
            None
        );
    }

    fn ignored_keys(s: &str) -> Vec<String> {
        crate::schema::parse_config_file(s)
            .expect("config parses")
            .1
    }

    #[test]
    fn boolean_and_enum_top_level_settings_default_and_parse() {
        for (key, get) in [
            ("gutter", (|c: &Config| c.gutter) as fn(&Config) -> bool),
            ("allow_shift_escape", |c| c.allow_shift_escape),
            ("detect_urls", |c| c.detect_urls),
        ] {
            assert!(get(&parse("")), "{key} default");
            assert!(get(&parse(&format!("{key} = true"))), "{key} true");
            assert!(!get(&parse(&format!("{key} = false"))), "{key} false");
            assert!(
                get(&parse(&format!("{key} = \"invalid\""))),
                "{key} invalid"
            );
        }

        assert_eq!(parse("").status_line, StatusLineMode::Off);
        assert_eq!(
            parse("status_line = \"indicator\"").status_line,
            StatusLineMode::Indicator
        );
        assert_eq!(
            parse(r#"power_preference = "low-power""#).power_preference,
            PowerPreference::LowPower
        );
        assert!(!parse("").restore_workspace_on_startup);
        assert!(parse("restore_workspace_on_startup = true").restore_workspace_on_startup);
        assert!(!parse("restore_workspace_on_startup = false").restore_workspace_on_startup);
        assert!(!parse("restore_workspace_on_startup = 'yes'").restore_workspace_on_startup);
        assert_eq!(WindowDimensions::new(0, 24), None);
        assert_eq!(WindowDimensions::new(513, 24), None);
        assert_eq!(
            WindowDimensions::new(120, 40).map(WindowDimensions::grid),
            Some((120, 40))
        );
    }

    #[test]
    fn security_feature_allowlists_and_permissions() {
        let defaults = parse("").feature_permissions;
        assert!(!defaults.notifications && !defaults.screen_checksums && !defaults.host_resize);
        assert_eq!(defaults.macros, ProgramAllowlist::DenyAll);
        assert_eq!(defaults.udks, ProgramAllowlist::DenyAll);
        assert_eq!(defaults.clipboard.read, PermissionPolicy::Ask);
        assert_eq!(defaults.clipboard.write, PermissionPolicy::Ask);
        assert_eq!(defaults.kitty_graphics_files, PermissionPolicy::Ask);
        assert!(!defaults.kitty_graphics_temporary_media);

        let allowed = parse("[security.features]\nnotifications = true\nscreen_checksums = true\n")
            .feature_permissions;
        assert!(allowed.notifications && allowed.screen_checksums && !allowed.host_resize);
        let resize = parse("[security.features]\nhost_resize = true\n").feature_permissions;
        assert!(resize.host_resize && !resize.notifications && !resize.screen_checksums);

        for (src, expected_macros, expected_udks) in [
            (
                "[security.features]\nmacros = \"all\"\n",
                ProgramAllowlist::AllowAll,
                ProgramAllowlist::DenyAll,
            ),
            (
                "[security.features]\nmacros = \"*\"\nudks = \"all\"\n",
                ProgramAllowlist::AllowAll,
                ProgramAllowlist::AllowAll,
            ),
        ] {
            let perms = parse(src).feature_permissions;
            assert_eq!(perms.macros, expected_macros);
            assert_eq!(perms.udks, expected_udks);
        }

        for (src, read, write) in [
            (
                "[security.clipboard]\nread = \"all\"\nwrite = \"allow\"\n",
                PermissionPolicy::Allow,
                PermissionPolicy::Allow,
            ),
            (
                "[security.clipboard]\nread = \"*\"\n",
                PermissionPolicy::Allow,
                PermissionPolicy::Ask,
            ),
            (
                "[security.clipboard]\nread = \"deny\"\nwrite = \"no\"\n",
                PermissionPolicy::Deny,
                PermissionPolicy::Deny,
            ),
            (
                "[security.clipboard]\nread = \"none\"\n",
                PermissionPolicy::Deny,
                PermissionPolicy::Ask,
            ),
            (
                "[security.clipboard]\nread = \"sometimes\"\n",
                PermissionPolicy::Ask,
                PermissionPolicy::Ask,
            ),
        ] {
            let clipboard = parse(src).feature_permissions.clipboard;
            assert_eq!((clipboard.read, clipboard.write), (read, write), "{src}");
        }

        for (src, files, temp_media) in [
            (
                "[security.kitty_graphics]\nfiles = \"allow\"\n",
                PermissionPolicy::Allow,
                false,
            ),
            (
                "[security.kitty_graphics]\nfiles = \"*\"\ntemporary_media = true\n",
                PermissionPolicy::Allow,
                true,
            ),
            (
                "[security.kitty_graphics]\nfiles = \"deny\"\n",
                PermissionPolicy::Deny,
                false,
            ),
        ] {
            let perms = parse(src).feature_permissions;
            assert_eq!(perms.kitty_graphics_files, files, "{src}");
            assert_eq!(perms.kitty_graphics_temporary_media, temp_media, "{src}");
        }
    }

    #[test]
    fn security_notification_command_text_is_opt_in() {
        assert!(!parse("").notification_security.display_command_text);
        let (_, ignored) = crate::schema::parse_config_file(
            "[security.notifications]\ndisplay_command_text = true\n",
        )
        .unwrap();
        assert!(ignored.is_empty(), "{ignored:?}");
        assert!(
            parse("[security.notifications]\ndisplay_command_text = true\n")
                .notification_security
                .display_command_text
        );
        assert!(
            !parse("[security.notifications]\ndisplay_command_text = \"yes\"\n")
                .notification_security
                .display_command_text
        );
    }

    #[test]
    fn security_limits_and_script_permissions() {
        assert_eq!(parse("").limits, TerminalLimits::default());
        assert!(parse("").script_permissions.is_empty());

        let cfg = parse(
            r#"
[security.limits]
macro_storage_bytes = 8192
macro_invocation_depth = 12
udk_storage_bytes = 1024
decudk_payload_bytes = 4096
drcs_payload_bytes = 131072
xtgettcap_payload_bytes = 2048
drcs_storage_bytes = 524288
glyph_storage_bytes = 32768
kitty_graphics_payload_bytes = 65536
kitty_graphics_storage_bytes = 1048576
inline_graphics_payload_bytes = 32768
inline_graphics_decoded_bytes = 65536

[security.scripts.status]
filesystem = true
resource_usage = true

[security.scripts.title]
shell = true
process_info = true
"#,
        );
        assert_eq!(
            cfg.limits,
            TerminalLimits {
                macro_storage_bytes: 8192,
                macro_invocation_depth: 12,
                udk_storage_bytes: 1024,
                decudk_payload_bytes: 4096,
                drcs_payload_bytes: 131072,
                xtgettcap_payload_bytes: 2048,
                drcs_storage_bytes: 524288,
                glyph_storage_bytes: 32768,
                kitty_graphics_payload_bytes: 65536,
                kitty_graphics_storage_bytes: 1048576,
                inline_graphics_payload_bytes: 32768,
                inline_graphics_decoded_bytes: 65536,
            }
        );
        assert_eq!(
            cfg.script_permissions.get("status"),
            Some(&ScriptPermissions {
                filesystem: true,
                resource_usage: true,
                ..ScriptPermissions::default()
            })
        );
        assert_eq!(
            cfg.script_permissions.get("title"),
            Some(&ScriptPermissions {
                shell: true,
                process_info: true,
                ..ScriptPermissions::default()
            })
        );

        // Invalid limit values fall back to each field's default rather than 0.
        let invalid = parse("[security.limits]\nmacro_storage_bytes = 'bad'\n");
        assert_eq!(invalid.limits, TerminalLimits::default());
    }

    #[test]
    fn compatibility_and_shell_integration_policies() {
        let pointers =
            parse("[compatibility]\ndefault_pointer='text'\ngrabbed_pointer='crosshair'")
                .compatibility;
        assert_eq!(pointers.default_pointer, cursor_icon::CursorIcon::Text);
        assert_eq!(pointers.grabbed_pointer, cursor_icon::CursorIcon::Crosshair);

        let defaults = parse("").compatibility;
        assert_eq!(defaults.kitty_cursor_movement, KittyCursorMovement::Kitty);
        assert_eq!(defaults.sgr_pixel_origin, SgrPixelOrigin::OneBased);
        assert_eq!(defaults.emoji, EmojiCompatibilityMode::Auto);
        assert_eq!(defaults.s8c1t, S8C1T::Auto);

        let settings = parse(
            "[compatibility]\nkitty_cursor_movement='spec'\nsgr_pixel_origin='zero-based'\nemoji='\
             legacy'",
        )
        .compatibility;
        assert_eq!(settings.kitty_cursor_movement, KittyCursorMovement::Spec);
        assert_eq!(settings.sgr_pixel_origin, SgrPixelOrigin::ZeroBased);
        assert_eq!(settings.emoji, EmojiCompatibilityMode::Legacy);

        for (value, expected) in [
            ("auto", S8C1T::Auto),
            ("off", S8C1T::Off),
            ("on", S8C1T::On),
            ("invalid", S8C1T::Auto),
        ] {
            assert_eq!(
                parse(&format!("[compatibility]\ns8c1t = \"{value}\""))
                    .compatibility
                    .s8c1t,
                expected
            );
        }

        for (value, expected) in [
            ("auto", EmojiCompatibilityMode::Auto),
            ("off", EmojiCompatibilityMode::Off),
            ("on", EmojiCompatibilityMode::On),
            ("sometimes", EmojiCompatibilityMode::Auto),
        ] {
            assert_eq!(
                parse(&format!("[compatibility]\nemoji = \"{value}\""))
                    .compatibility
                    .emoji,
                expected
            );
        }

        let shell_defaults = parse("").shell_integration;
        assert!(!shell_defaults.hooks);
        assert!(shell_defaults.notify_on_finish);
        let shell_custom = parse("[shell_integration]\nhooks = true\nnotify_on_finish = false\n")
            .shell_integration;
        assert!(shell_custom.hooks);
        assert!(!shell_custom.notify_on_finish);
        let shell_invalid =
            parse("[shell_integration]\nnotify_on_finish = 'bad'\n").shell_integration;
        assert!(shell_invalid.notify_on_finish);
    }

    #[test]
    fn command_editor_defaults_disabled() {
        let cfg = parse("");
        assert!(!cfg.command_editor.enabled);
        assert!(!cfg.command_editor.vim_mode);
        assert!(cfg.command_editor.completions.is_empty());
        assert!(cfg.command_editor.completion_files.is_empty());
        assert!(cfg.command_editor.command_completions.is_empty());
        assert_eq!(
            cfg.command_editor.binary_dirs,
            CommandEditorConfig::default().binary_dirs
        );
        assert!(cfg.command_editor.merge_extra_dirs);
        assert!(!cfg.command_editor.deep_history_integration);
        assert_eq!(cfg.command_editor.max_history, 200);
        assert_eq!(cfg.command_editor.max_persistent_history_per_dir, 200);
    }

    #[test]
    fn command_editor_parses_settings() {
        let cfg = parse(
            r#"
[command_editor]
enabled = true
vim_mode = true
completions = ["cargo", "git"]
completion_files = ["~/completions/cargo.json"]
binary_dirs = ["~/custom-bin"]
merge_extra_dirs = false
deep_history_integration = true
max_history = 25
max_persistent_history_per_dir = 75
"#,
        );
        assert!(cfg.command_editor.enabled);
        assert!(cfg.command_editor.vim_mode);
        assert_eq!(cfg.command_editor.completions.as_ref(), ["cargo", "git"]);
        assert_eq!(
            cfg.command_editor.completion_files,
            [expand_path(PathBuf::from("~/completions/cargo.json"))]
        );
        assert_eq!(
            cfg.command_editor.binary_dirs,
            [expand_path(PathBuf::from("~/custom-bin"))]
        );
        assert!(!cfg.command_editor.merge_extra_dirs);
        assert!(cfg.command_editor.deep_history_integration);
        assert_eq!(cfg.command_editor.max_history, 25);
        assert_eq!(cfg.command_editor.max_persistent_history_per_dir, 75);
    }

    #[test]
    fn malformed_toml_and_unknown_keys_are_reported() {
        let error = crate::schema::parse_config("gutter = [", &"<test>").unwrap_err();
        assert!(error.to_string().contains("gutter"));
        assert_eq!(
            ignored_keys("allow_feature = true\n"),
            vec!["allow_feature"]
        );
        assert_eq!(
            ignored_keys("[features]\nmacros = \"all\"\n"),
            vec!["features"]
        );
        assert_eq!(
            ignored_keys("[compatibility]\nunknown_opt = true\n[panes]\nextra = 1\n"),
            vec!["compatibility.unknown_opt", "panes.extra"]
        );
    }

    #[test]
    fn keybindings_report_unknown_fields_and_keep_valid_entries() {
        use crate::keybindings::KeyModifiers;
        use crate::keybindings::KeySpec;

        let source = r#"keybindings = [
            { keys = "Ctrl+X", action = "unknown" },
            { keys = "Ctrl+W", action = "Copy", description = "close tab" },
        ]"#;
        assert_eq!(ignored_keys(source), ["keybindings.1.description"]);
        assert_eq!(
            parse(source)
                .keybindings
                .lookup_key(&KeySpec::Char('w'), KeyModifiers::CONTROL),
            Some(keybindings::Action::Copy)
        );
    }

    #[test]
    fn background_image_and_opacity_settings() {
        let defaults = parse("");
        assert!(defaults.background_image.is_none());
        assert_eq!(defaults.background_opacity, 1.0);

        let custom = parse("background_image = \"/tmp/wallpaper.png\"\nbackground_opacity = 0.6\n");
        assert_eq!(
            custom.background_image.as_deref(),
            Some(Path::new("/tmp/wallpaper.png"))
        );
        assert_eq!(custom.background_opacity, 0.6);

        assert_eq!(parse("background_opacity = 1.7").background_opacity, 1.0);
        assert_eq!(parse("background_opacity = -0.3").background_opacity, 0.0);

        let abs = parse("background_image = \"/srv/share/wall.png\"");
        assert_eq!(
            abs.background_image.as_deref(),
            Some(Path::new("/srv/share/wall.png"))
        );
    }

    #[test]
    fn background_blur_defaults_to_disabled_and_accepts_booleans_or_radii() {
        assert_eq!(parse("").background_blur, BackgroundBlur::Disabled);
        assert!(!parse("").background_blur.is_enabled());
        assert_eq!(parse("").background_blur.radius(), None);

        assert_eq!(
            parse("background_blur = false").background_blur,
            BackgroundBlur::Disabled
        );
        assert_eq!(
            parse("background_blur = true").background_blur,
            BackgroundBlur::Enabled(BackgroundBlurRadius::DEFAULT)
        );
        assert_eq!(
            parse("background_blur = true").background_blur.radius(),
            Some(DEFAULT_BACKGROUND_BLUR_RADIUS)
        );
        assert_eq!(
            parse("background_blur = 0").background_blur,
            BackgroundBlur::Disabled
        );
        assert_eq!(
            parse("background_blur = 32").background_blur.radius(),
            Some(32)
        );
        assert_eq!(
            parse("background_blur = 250").background_blur.radius(),
            Some(MAX_BACKGROUND_BLUR_RADIUS)
        );
        assert_eq!(
            parse("background_blur = -5").background_blur,
            BackgroundBlur::Disabled
        );
        for invalid in ["'heavy'", "12.5", "[]"] {
            let cfg = parse(&format!("background_blur = {invalid}\ngutter = false"));
            assert_eq!(cfg.background_blur, BackgroundBlur::Disabled);
            assert!(!cfg.gutter);
        }
    }

    #[test]
    fn background_image_path_expands_tilde() {
        let cfg = parse("background_image = \"~/wallpapers/forest.png\"");
        let bg = cfg.background_image.expect("path parsed");
        // dirs::home_dir() can return None in some sandboxed test envs;
        // when it does, shellexpand leaves `~` literal and we just check
        // the path round-tripped untouched.
        if let Some(home) = dirs::home_dir() {
            assert_eq!(bg, home.join("wallpapers/forest.png"));
        } else {
            assert_eq!(bg, Path::new("~/wallpapers/forest.png"));
        }
    }

    #[test]
    fn background_image_path_expands_env_var() {
        const WALLPAPER_DIR: &str = "term41-test-wallpapers";

        // Set the fixture in a child process so parallel tests keep their
        // environment.
        if std::env::var("TERM41_TEST_WALLPAPER_DIR").as_deref() != Ok(WALLPAPER_DIR) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::background_image_path_expands_env_var"])
                .env("TERM41_TEST_WALLPAPER_DIR", WALLPAPER_DIR)
                .env_remove("HOME")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed;"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let cfg = parse("background_image = \"$TERM41_TEST_WALLPAPER_DIR/term41-wallpaper.png\"");
        let expected = Path::new(WALLPAPER_DIR).join("term41-wallpaper.png");
        assert_eq!(cfg.background_image.as_deref(), Some(expected.as_path()));
    }

    #[test]
    fn empty_config_uses_default_palette() {
        let cfg = parse("");
        assert_eq!(cfg.palette.fg, Srgb::new(204, 204, 204));
        assert_eq!(cfg.palette.bg, Srgb::new(0, 0, 0));
        assert_eq!(cfg.palette.status_line_fg(), cfg.palette.fg);
        assert_eq!(cfg.palette.status_line_bg(), Srgb::new(51, 51, 51));
        assert!(cfg.palette.cursor.is_none());
        assert!(cfg.palette.cursor_text.is_none());
        assert!(cfg.palette.selection_bg.is_none());
        assert_eq!(cfg.palette.ansi[1], Srgb::new(205, 0, 0));
    }

    #[test]
    fn status_line_palette_defaults_to_blended_background() {
        let cfg = parse(
            r##"
[colors.primary]
foreground = "#f1f2f3"
background = "#101820"
"##,
        );
        assert_eq!(cfg.palette.status_line_fg(), cfg.palette.fg);
        assert_eq!(cfg.palette.status_line_bg(), Srgb::new(72, 79, 85));
    }

    #[test]
    fn status_line_overrides_can_pin_either_initial_default() {
        let mut palette = parse("[colors.status_line]\nforeground = '#cccccc'").palette;
        palette.fg = Srgb::new(0, 0, 0);
        palette.bg = Srgb::new(100, 0, 0);
        assert_eq!(palette.status_line_fg(), Srgb::new(204, 204, 204));
        assert_eq!(palette.status_line_bg(), Srgb::new(126, 51, 51));

        let mut palette = parse("[colors.status_line]\nbackground = '#333333'").palette;
        palette.fg = Srgb::new(100, 0, 0);
        assert_eq!(palette.status_line_fg(), palette.fg);
        assert_eq!(palette.status_line_bg(), Srgb::new(51, 51, 51));
    }

    #[test]
    fn status_line_palette_overrides_parse() {
        let cfg = parse(
            r##"
[colors.status_line]
foreground = "#123456"
background = "#654321"
"##,
        );
        assert_eq!(cfg.palette.status_line_fg(), Srgb::new(0x12, 0x34, 0x56));
        assert_eq!(cfg.palette.status_line_bg(), Srgb::new(0x65, 0x43, 0x21));
    }

    #[test]
    fn full_rio_palette_parses() {
        let cfg = parse(
            r##"
[colors]
cursor = "#009fff"

[colors.primary]
foreground = "#fbfbfb"
background = "#070707"

[colors.selection]
background = "#fbfbfb"
text = "#070707"

[colors.normal]
black = "#141415"
red = "#ff2e3f"
green = "#0dbe4e"
yellow = "#ffca00"
blue = "#009fff"
magenta = "#c635e4"
cyan = "#08c0ef"
white = "#c6c6c8"

[colors.bright]
black = "#6c6c71"
red = "#ff6762"
green = "#5ecc71"
yellow = "#ffd452"
blue = "#69b1ff"
magenta = "#d568ea"
cyan = "#68cdf2"
white = "#fbfbfb"
"##,
        );
        assert_eq!(cfg.palette.fg, Srgb::new(0xfb, 0xfb, 0xfb));
        assert_eq!(cfg.palette.bg, Srgb::new(0x07, 0x07, 0x07));
        assert_eq!(cfg.palette.cursor, Some(Srgb::new(0x00, 0x9f, 0xff)));
        assert!(cfg.palette.cursor_text.is_none());
        assert_eq!(cfg.palette.selection_bg, Some(Srgb::new(0xfb, 0xfb, 0xfb)));
        assert_eq!(cfg.palette.selection_fg, Some(Srgb::new(0x07, 0x07, 0x07)));
        assert_eq!(cfg.palette.ansi[0], Srgb::new(0x14, 0x14, 0x15));
        assert_eq!(cfg.palette.ansi[1], Srgb::new(0xff, 0x2e, 0x3f));
        assert_eq!(cfg.palette.ansi[8], Srgb::new(0x6c, 0x6c, 0x71));
        assert_eq!(cfg.palette.ansi[15], Srgb::new(0xfb, 0xfb, 0xfb));
    }

    #[test]
    fn cursor_table_palette_parses_cursor_and_text_colors() {
        let cfg = parse(
            r##"
[colors.cursor]
cursor = "#009fff"
text = "#070707"
"##,
        );
        assert_eq!(cfg.palette.cursor, Some(Srgb::new(0x00, 0x9f, 0xff)));
        assert_eq!(cfg.palette.cursor_text, Some(Srgb::new(0x07, 0x07, 0x07)));
    }

    #[test]
    fn cursor_table_reports_unknown_fields_and_keeps_valid_colors() {
        for source in [
            "[colors.cursor]\ncolour = 'red'\ntext = '#070707'",
            "[colors]\ncursor = { colour = 'red', text = '#070707' }",
        ] {
            assert_eq!(ignored_keys(source), ["colors.cursor.colour"]);
            let cfg = parse(source);
            assert_eq!(cfg.palette.cursor, None);
            assert_eq!(cfg.palette.cursor_text, Some(Srgb::new(0x07, 0x07, 0x07)));
        }
    }

    #[test]
    fn partial_palette_keeps_defaults_for_unspecified() {
        let cfg = parse(
            r##"
[colors.primary]
foreground = "#ff0000"
"##,
        );
        assert_eq!(cfg.palette.fg, Srgb::new(255, 0, 0));
        assert_eq!(cfg.palette.bg, Srgb::new(0, 0, 0));
        assert_eq!(cfg.palette.ansi[1], Srgb::new(205, 0, 0));
    }

    #[test]
    fn invalid_hex_color_falls_back_to_default() {
        let cfg = parse(
            r##"
[colors.primary]
foreground = "not-a-color"
"##,
        );
        assert_eq!(cfg.palette.fg, Srgb::new(204, 204, 204));
    }
}

#[test]
fn embedded_directories() {
    let parse = |s| {
        Config::parse_embedded(s, vec!["bin".into()])
            .unwrap()
            .command_editor
            .binary_dirs
    };
    assert_eq!(parse(""), [PathBuf::from("bin")]);
    assert!(parse("[command_editor]\nbinary_dirs=[]").is_empty());
    assert_eq!(
        parse("[command_editor]\nbinary_dirs=['extra']\nmerge_extra_dirs=true"),
        [PathBuf::from("bin"), PathBuf::from("extra")]
    );
}
