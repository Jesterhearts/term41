mod glyphs;

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::io::IsTerminal;

const ICON_PNG: &[u8] = include_bytes!("../resources/icon.png");
const ICON_COLS: u32 = 6;
const ICON_ROWS: u32 = 3;
const RIBBON_COLS: usize = 45;
const KITTY_CHUNK_BYTES: usize = 4096;
const TITLE_COL: usize = 9;
const BADGE_COL: usize = 23;

/// Line ending style for plain-text output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    /// Standard LF for redirected or piped streams.
    Lf,
    /// Explicit CR+LF for interactive TTYs so lines stay aligned even with
    /// newline translation disabled (`-onlcr`).
    CrLf,
}

impl LineEnding {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
        }
    }
}

/// Output mode selected for `term41 --about`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AboutFormat {
    /// Full terminal display targeting term41's protocol set (Kitty graphics,
    /// OSC 66 sized text, embedded APC 25a1 vector row icons, TrueColor
    /// gradients, and ANSI palette swatches).
    ///
    /// Rich mode intentionally writes silent (`reply=0`) APC 25a1 registrations
    /// without probing stdin (see `src/about/glyphs.rs` for the rationale). On
    /// terminals that do not implement APC 25a1, the four row icons will not
    /// render as symbols.
    Rich,
    /// Plain text summary without terminal escape sequences.
    Plain(LineEnding),
}

/// Terminal capabilities observed on stdout for format selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AboutEnvironment<'a> {
    pub stdout_is_tty: bool,
    pub vt_supported: bool,
    pub in_multiplexer: bool,
    pub no_color: Option<&'a OsStr>,
    pub term: Option<&'a OsStr>,
    pub terminal_cols: Option<u16>,
    pub terminal_rows: Option<u16>,
}

/// Static capability summary shown by `term41 --about`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AboutInfo {
    pub version: &'static str,
    pub tagline_prefix: &'static str,
    pub render: &'static str,
    pub media: &'static str,
    pub vt420: &'static str,
    pub text_rich: &'static str,
    pub text_plain: &'static str,
}

// Variants are constructed conditionally by Cargo feature flags and
// exhaustively in unit tests.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompiledRenderer {
    Metal,
    Dx12,
    Vulkan,
    OpenGl,
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rgb {
    r: u8,
    g: u8,
    b: u8,
}

impl Rgb {
    const fn new(
        r: u8,
        g: u8,
        b: u8,
    ) -> Self {
        Self { r, g, b }
    }

    fn scaled(
        self,
        num: u16,
        den: u16,
    ) -> Self {
        Self {
            r: (u16::from(self.r) * num / den) as u8,
            g: (u16::from(self.g) * num / den) as u8,
            b: (u16::from(self.b) * num / den) as u8,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct GradientStop {
    position: f32,
    color: Rgb,
}

#[derive(Debug, Clone, Copy)]
struct SpecRow {
    icon: char,
    icon_color: Rgb,
    label: &'static str,
    value: &'static str,
}

const BRAND_STOPS: &[GradientStop] = &[
    GradientStop {
        position: 0.00,
        color: Rgb::new(0x8c, 0x3b, 0xff),
    },
    GradientStop {
        position: 0.30,
        color: Rgb::new(0xd9, 0x36, 0xf2),
    },
    GradientStop {
        position: 0.65,
        color: Rgb::new(0xe8, 0x56, 0x84),
    },
    GradientStop {
        position: 1.00,
        color: Rgb::new(0xf5, 0x9b, 0x1a),
    },
];

const SPECTRUM_STOPS: &[GradientStop] = &[
    GradientStop {
        position: 0.00,
        color: Rgb::new(0x75, 0x00, 0xff),
    },
    GradientStop {
        position: 0.22,
        color: Rgb::new(0xcd, 0x00, 0xed),
    },
    GradientStop {
        position: 0.44,
        color: Rgb::new(0xe8, 0x48, 0x7a),
    },
    GradientStop {
        position: 0.66,
        color: Rgb::new(0xf5, 0x9b, 0x1a),
    },
    GradientStop {
        position: 0.84,
        color: Rgb::new(0x4f, 0xd1, 0x8b),
    },
    GradientStop {
        position: 1.00,
        color: Rgb::new(0x4c, 0xd4, 0xe0),
    },
];

/// Return the effective compile-time feature summary for this binary, reading
/// backend and codec capabilities directly from the crates that implement them.
pub const fn current_about_info() -> AboutInfo {
    #[cfg(feature = "hardware-accelerated")]
    const RENDERER: CompiledRenderer = match renderer_hw41::CompiledBackend::current() {
        renderer_hw41::CompiledBackend::Metal => CompiledRenderer::Metal,
        renderer_hw41::CompiledBackend::Dx12 => CompiledRenderer::Dx12,
        renderer_hw41::CompiledBackend::Vulkan => CompiledRenderer::Vulkan,
        renderer_hw41::CompiledBackend::OpenGl => CompiledRenderer::OpenGl,
    };
    #[cfg(not(feature = "hardware-accelerated"))]
    const RENDERER: CompiledRenderer = CompiledRenderer::Software;

    about_info_for(RENDERER, image41::OXIDEAV_ENABLED)
}

const fn about_info_for(
    renderer: CompiledRenderer,
    oxideav: bool,
) -> AboutInfo {
    let (tagline_prefix, render) = match renderer {
        CompiledRenderer::Software => ("Terminal emulator in ", "Software \u{00b7} CPU rasterizer"),
        CompiledRenderer::Metal => (
            "GPU-accelerated terminal in ",
            "Metal / wgpu \u{00b7} <1 frame target",
        ),
        CompiledRenderer::Dx12 => (
            "GPU-accelerated terminal in ",
            "DX12 / wgpu \u{00b7} <1 frame target",
        ),
        CompiledRenderer::Vulkan => (
            "GPU-accelerated terminal in ",
            "Vulkan / wgpu \u{00b7} <1 frame target",
        ),
        CompiledRenderer::OpenGl => (
            "GPU-accelerated terminal in ",
            "OpenGL / wgpu \u{00b7} <1 frame target",
        ),
    };
    let media = if oxideav {
        "Kitty \u{00b7} Sixel \u{00b7} iTerm2 \u{00b7} AV"
    } else {
        "Kitty \u{00b7} Sixel \u{00b7} iTerm2"
    };

    AboutInfo {
        version: env!("CARGO_PKG_VERSION"),
        tagline_prefix,
        render,
        media,
        vt420: "DRCS \u{00b7} Status \u{00b7} OSC 66 \u{00b7} 133",
        text_rich: "日本語 \u{00b7} 한국어 \u{00b7} \u{1f3a8} \u{1f680} \u{2728}",
        text_plain: "Unicode \u{00b7} Emoji \u{00b7} Ligatures",
    }
}

/// Minimum terminal columns needed for the rich header and gradient ribbon to
/// render without wrapping or overlapping the inline icon.
///
/// Rich mode targets term41's rendering model (and compatible terminals), where
/// block elements such as U+2580 always occupy one cell even under grapheme
/// mode (DECSET 2027). Using U+2580 keeps both the dual-tone gradient ribbon
/// and the 16-color normal/bright swatches to one compact row each instead of
/// doubling their height with colored spaces.
pub fn min_rich_cols(info: &AboutInfo) -> u16 {
    let ribbon_width = 1 + RIBBON_COLS;
    // Badge format is " v{version} " starting at BADGE_COL.
    let badge_width = BADGE_COL + 3 + info.version.len();
    // Subtitle format is "{tagline_prefix}Rust " plus a two-cell crab emoji
    // (U+1F980).
    let subtitle_width = TITLE_COL + info.tagline_prefix.len() + "Rust ".len() + 2;
    let max_width = ribbon_width.max(badge_width).max(subtitle_width);
    u16::try_from(max_width).unwrap_or(u16::MAX)
}

/// Inspect stdout and environment variables to choose the output format.
pub fn detect_format(info: &AboutInfo) -> AboutFormat {
    let no_color = std::env::var_os("NO_COLOR");
    let term = std::env::var_os("TERM");
    // GNU Screen (STY) aborts APC strings longer than 768 bytes into literal
    // text, and tmux (TMUX) interprets APC payloads as pane titles.
    let in_multiplexer = env_var_nonempty("STY") || env_var_nonempty("TMUX");
    let stdout_is_tty = io::stdout().is_terminal();
    let (vt_supported, terminal_cols, terminal_rows) = if stdout_is_tty {
        probe_stdout_terminal(term.as_deref())
    } else {
        (false, None, None)
    };
    select_format(
        info,
        AboutEnvironment {
            stdout_is_tty,
            vt_supported,
            in_multiplexer,
            no_color: no_color.as_deref(),
            term: term.as_deref(),
            terminal_cols,
            terminal_rows,
        },
    )
}

fn env_var_nonempty(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

#[cfg(unix)]
fn probe_stdout_terminal(term: Option<&OsStr>) -> (bool, Option<u16>, Option<u16>) {
    let vt_supported = term
        .and_then(OsStr::to_str)
        .is_some_and(term_supports_rich_vt);
    let (cols, rows) = match rustix::termios::tcgetwinsize(io::stdout()) {
        Ok(size) => (
            (size.ws_col > 0).then_some(size.ws_col),
            (size.ws_row > 0).then_some(size.ws_row),
        ),
        Err(_) => (None, None),
    };
    (vt_supported, cols, rows)
}

#[cfg(windows)]
fn probe_stdout_terminal(_term: Option<&OsStr>) -> (bool, Option<u16>, Option<u16>) {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::CONSOLE_SCREEN_BUFFER_INFO;
    use windows_sys::Win32::System::Console::ENABLE_PROCESSED_OUTPUT;
    use windows_sys::Win32::System::Console::ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    use windows_sys::Win32::System::Console::GetConsoleMode;
    use windows_sys::Win32::System::Console::GetConsoleScreenBufferInfo;
    use windows_sys::Win32::System::Console::GetStdHandle;
    use windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE;

    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return (false, None, None);
    }
    let mut mode = 0;
    // Windows console host uses its legacy writer unless both flags are set.
    let required = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    let vt_supported =
        unsafe { GetConsoleMode(handle, &mut mode) } != 0 && (mode & required) == required;
    let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
    let (cols, rows) = if unsafe { GetConsoleScreenBufferInfo(handle, &mut info) } != 0 {
        let cols = i32::from(info.srWindow.Right) - i32::from(info.srWindow.Left) + 1;
        let rows = i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1;
        (
            u16::try_from(cols).ok().filter(|&c| c > 0),
            u16::try_from(rows).ok().filter(|&r| r > 0),
        )
    } else {
        (None, None)
    };
    (vt_supported, cols, rows)
}

#[cfg(not(any(unix, windows)))]
fn probe_stdout_terminal(_term: Option<&OsStr>) -> (bool, Option<u16>, Option<u16>) {
    (false, None, None)
}

/// Return whether a `TERM` value identifies a modern ANSI/CSI terminal family
/// that safely handles the cursor controls, SGR colors, and APC image framing
/// used by rich output. GNU Screen (`screen*`), tmux (`tmux*`), and
/// rxvt-unicode (`rxvt*`) are excluded because Screen aborts long APC strings
/// into text, tmux treats APC payloads as pane titles, and rxvt-unicode prints
/// APC payloads as visible text. Emulation variants such as `xterm-vt52` and
/// `xterm-mono` are also excluded.
fn term_supports_rich_vt(term: &str) -> bool {
    const INCOMPATIBLE_TOKENS: &[&str] = &["dumb", "mono", "vt52"];
    if term.split(['-', '.']).any(|token| {
        INCOMPATIBLE_TOKENS
            .iter()
            .any(|bad| token.eq_ignore_ascii_case(bad))
    }) {
        return false;
    }

    const MODERN_FAMILIES: &[&str] = &[
        "alacritty",
        "contour",
        "foot",
        "ghostty",
        "gnome",
        "iterm",
        "iterm2",
        "kitty",
        "konsole",
        "mintty",
        "ms-terminal",
        "rio",
        "st",
        "term41",
        "vte",
        "wezterm",
        "xterm",
    ];
    MODERN_FAMILIES
        .iter()
        .any(|family| matches_term_family(term, family))
}

fn matches_term_family(
    term: &str,
    family: &str,
) -> bool {
    let Some(prefix) = term.get(..family.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(family) {
        return false;
    }
    matches!(term.as_bytes().get(family.len()), None | Some(b'-' | b'.'))
}

/// Choose rich or plain output from stdout TTY state, VT support, `NO_COLOR`,
/// `TERM`, and pane dimensions.
pub fn select_format(
    info: &AboutInfo,
    env: AboutEnvironment<'_>,
) -> AboutFormat {
    if !env.stdout_is_tty {
        return AboutFormat::Plain(LineEnding::Lf);
    }

    let color_disabled = env.no_color.is_some_and(|value| !value.is_empty());
    let term_compatible = match env.term {
        Some(value) => value.to_str().is_some_and(term_supports_rich_vt),
        // Windows consoles with VT processing enabled often leave TERM unset.
        None => true,
    };
    let fits_width = env
        .terminal_cols
        .is_none_or(|cols| cols >= min_rich_cols(info));
    let fits_height = env
        .terminal_rows
        .is_none_or(|rows| u32::from(rows) >= ICON_ROWS);

    if env.vt_supported
        && !env.in_multiplexer
        && !color_disabled
        && term_compatible
        && fits_width
        && fits_height
    {
        AboutFormat::Rich
    } else {
        AboutFormat::Plain(LineEnding::CrLf)
    }
}

/// Render the `term41 --about` output for the selected format.
pub fn render_about(
    info: &AboutInfo,
    format: AboutFormat,
) -> String {
    match format {
        AboutFormat::Rich => render_rich(info, ICON_PNG),
        AboutFormat::Plain(ending) => render_plain(info, ending),
    }
}

/// Write the `term41 --about` display to `writer` and flush it.
pub fn write_about(
    writer: &mut impl io::Write,
    info: &AboutInfo,
    format: AboutFormat,
) -> io::Result<()> {
    writer.write_all(render_about(info, format).as_bytes())?;
    writer.flush()
}

fn render_plain(
    info: &AboutInfo,
    ending: LineEnding,
) -> String {
    let eol = ending.as_str();
    format!(
        "term41 v{}{eol}{}Rust{eol}{eol}Render  {}{eol}Media   {}{eol}VT420   {}{eol}Text    \
         {}{eol}",
        info.version, info.tagline_prefix, info.render, info.media, info.vt420, info.text_plain
    )
}

fn render_rich(
    info: &AboutInfo,
    icon_png: &[u8],
) -> String {
    let mut out = String::with_capacity(12 * 1024);

    // Reserve three visible rows before drawing the 6x3 icon and 2x title so
    // running at the bottom of a scrolling terminal keeps them vertically
    // aligned. Explicit CR+LF line endings keep columns aligned even with
    // `-onlcr`.
    out.push_str("\r\n\r\n\r\n\x1b[2A\r");

    // Place the embedded app icon at column 1 without moving the cursor.
    out.push_str("\x1b[1C");
    write_kitty_png(&mut out, icon_png, ICON_COLS, ICON_ROWS);

    // Paint a normal-size gradient title first, then return to column 9 and
    // overwrite it with the 2x OSC 66 title. Terminals that implement OSC 66
    // replace these cells with the 2x heading; terminals that ignore OSC 66
    // keep the visible gradient title intact.
    let _ = write!(out, "\r\x1b[{TITLE_COL}C\x1b[1m");
    write_gradient_text(&mut out, "term41", BRAND_STOPS);
    let _ = write!(out, "\r\x1b[{TITLE_COL}C");
    write_sized_gradient_title(&mut out, "term41", BRAND_STOPS);
    out.push_str("\x1b[0m");

    // Place the version badge on row 1 after the 12-column scaled title.
    let _ = write!(
        out,
        "\x1b[1B\r\x1b[{BADGE_COL}C\x1b[48;2;36;32;66m\x1b[38;2;223;155;255m v{} \x1b[0m",
        info.version
    );

    // Place the subtitle on row 2 aligned with the bottom of the 6x3 icon.
    let _ = write!(
        out,
        "\x1b[1B\r\x1b[{TITLE_COL}C{}\x1b[38;2;245;155;26mRust\x1b[39m \u{1f980}\x1b[0m\r\n\r\n",
        info.tagline_prefix
    );

    write_spec_rows(&mut out, info);
    out.push_str("\r\n");
    write_gradient_ribbon(&mut out, RIBBON_COLS);
    write_ansi_swatches(&mut out);

    out
}

fn write_gradient_text(
    out: &mut String,
    title: &str,
    stops: &[GradientStop],
) {
    let count = title.chars().count();
    let denom = count.saturating_sub(1).max(1) as f32;
    for (idx, ch) in title.chars().enumerate() {
        let color = sample_gradient(idx as f32 / denom, stops);
        let _ = write!(out, "\x1b[38;2;{};{};{}m{ch}", color.r, color.g, color.b);
    }
}

fn write_sized_gradient_title(
    out: &mut String,
    title: &str,
    stops: &[GradientStop],
) {
    let count = title.chars().count();
    let denom = count.saturating_sub(1).max(1) as f32;
    for (idx, ch) in title.chars().enumerate() {
        let color = sample_gradient(idx as f32 / denom, stops);
        let _ = write!(
            out,
            "\x1b[38;2;{};{};{}m\x1b]66;s=2;{ch}\x1b\\",
            color.r, color.g, color.b
        );
    }
}

fn write_spec_rows(
    out: &mut String,
    info: &AboutInfo,
) {
    // Intentionally emit silent (`reply=0`) APC 25a1 `glyf` registrations
    // without interactive stdin probing (see `glyphs.rs` for rationale). Rich
    // mode assumes a terminal supporting term41's protocol set and uses the top
    // four namespace slots (`U+1003FC..=U+1003FF`) to avoid colliding with
    // typical `U+100000+` allocations.
    glyphs::write_apc_registrations(out);

    let rows = [
        SpecRow {
            icon: glyphs::PROCESSOR_ICON,
            icon_color: Rgb::new(0x8c, 0x3b, 0xff),
            label: "Render ",
            value: info.render,
        },
        SpecRow {
            icon: glyphs::IMAGE_ICON,
            icon_color: Rgb::new(0xd9, 0x36, 0xf2),
            label: "Media  ",
            value: info.media,
        },
        SpecRow {
            icon: glyphs::KEYBOARD_ICON,
            icon_color: Rgb::new(0xe8, 0x56, 0x84),
            label: "VT420  ",
            value: info.vt420,
        },
        SpecRow {
            icon: glyphs::TRANSLATE_ICON,
            icon_color: Rgb::new(0xf5, 0x9b, 0x1a),
            label: "Text   ",
            value: info.text_rich,
        },
    ];
    for row in rows {
        let _ = write!(
            out,
            " \x1b[38;2;{};{};{}m{}\x1b[0m \x1b[2m{}\x1b[0m {}\r\n",
            row.icon_color.r, row.icon_color.g, row.icon_color.b, row.icon, row.label, row.value
        );
    }
}

fn write_gradient_ribbon(
    out: &mut String,
    width: usize,
) {
    out.push(' ');
    let denom = width.saturating_sub(1).max(1) as f32;
    for i in 0..width {
        let top = sample_gradient(i as f32 / denom, SPECTRUM_STOPS);
        let bottom = top.scaled(7, 10);
        let _ = write!(
            out,
            "\x1b[38;2;{};{};{};48;2;{};{};{}m\u{2580}",
            top.r, top.g, top.b, bottom.r, bottom.g, bottom.b
        );
    }
    out.push_str("\x1b[0m\r\n");
}

fn write_ansi_swatches(out: &mut String) {
    // Use standard ANSI foreground (30..=37) and bright background (100..=107)
    // so the swatches display the active terminal theme's 16-color palette.
    out.push(' ');
    for index in 0..8u8 {
        if index > 0 {
            out.push(' ');
        }
        let fg = 30 + index;
        let bg = 100 + index;
        let _ = write!(
            out,
            "\x1b[{fg};{bg}m\u{2580}\u{2580}\u{2580}\u{2580}\x1b[0m"
        );
    }
    out.push_str("\r\n");
}

fn write_kitty_png(
    out: &mut String,
    png_bytes: &[u8],
    cols: u32,
    rows: u32,
) {
    let encoded = encode_base64(png_bytes);
    let total_chunks = encoded.len().div_ceil(KITTY_CHUNK_BYTES).max(1);
    for (index, chunk) in encoded.as_bytes().chunks(KITTY_CHUNK_BYTES).enumerate() {
        let more = usize::from(index + 1 < total_chunks);
        let chunk_str = std::str::from_utf8(chunk).expect("base64 output is ASCII");
        if index == 0 {
            // Omit `i=` so repeated invocations create fresh anonymous
            // placements instead of overwriting earlier output in scrollback.
            let _ = write!(
                out,
                "\x1b_Ga=T,f=100,c={cols},r={rows},C=1,q=2,m={more};{chunk_str}\x1b\\"
            );
        } else {
            let _ = write!(out, "\x1b_Gm={more};{chunk_str}\x1b\\");
        }
    }
}

fn sample_gradient(
    t: f32,
    stops: &[GradientStop],
) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    for pair in stops.windows(2) {
        let start = pair[0];
        let end = pair[1];
        if t >= start.position && t <= end.position {
            let span = end.position - start.position;
            let u = if span.abs() < 1e-6 {
                0.0
            } else {
                (t - start.position) / span
            };
            return Rgb::new(
                lerp_u8(start.color.r, end.color.r, u),
                lerp_u8(start.color.g, end.color.g, u),
                lerp_u8(start.color.b, end.color.b, u),
            );
        }
    }
    stops
        .last()
        .map_or(Rgb::new(0xff, 0xff, 0xff), |stop| stop.color)
}

fn lerp_u8(
    a: u8,
    b: u8,
    t: f32,
) -> u8 {
    (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use config41::ColorPalette;
    use config41::FeaturePermissions;
    use config41::StatusLineMode;
    use config41::TerminalLimits;
    use terminal41::Terminal;
    use terminal41::TerminalProcessor;
    use terminal41::snapshot_terminal;

    use super::*;

    fn row_text(row: &terminal41::RowSnapshot) -> String {
        row.cells
            .iter()
            .map(smol_str::SmolStr::as_str)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn strip_osc66(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("\x1b]66;") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 5..];
            if let Some(end) = after.find("\x1b\\") {
                rest = &after[end + 2..];
            } else {
                break;
            }
        }
        out.push_str(rest);
        out
    }

    fn rich_env() -> AboutEnvironment<'static> {
        AboutEnvironment {
            stdout_is_tty: true,
            vt_supported: true,
            in_multiplexer: false,
            no_color: None,
            term: Some(OsStr::new("xterm-256color")),
            terminal_cols: Some(80),
            terminal_rows: Some(24),
        }
    }

    #[test]
    fn about_info_matches_renderer_and_codec_matrix() {
        let mac_gpu = about_info_for(CompiledRenderer::Metal, true);
        assert_eq!(mac_gpu.render, "Metal / wgpu \u{00b7} <1 frame target");
        assert_eq!(mac_gpu.tagline_prefix, "GPU-accelerated terminal in ");
        assert_eq!(
            mac_gpu.media,
            "Kitty \u{00b7} Sixel \u{00b7} iTerm2 \u{00b7} AV"
        );

        let win_gpu = about_info_for(CompiledRenderer::Dx12, true);
        assert_eq!(win_gpu.render, "DX12 / wgpu \u{00b7} <1 frame target");
        assert_eq!(win_gpu.tagline_prefix, "GPU-accelerated terminal in ");

        let linux_vk = about_info_for(CompiledRenderer::Vulkan, true);
        assert_eq!(linux_vk.render, "Vulkan / wgpu \u{00b7} <1 frame target");

        let linux_gl = about_info_for(CompiledRenderer::OpenGl, false);
        assert_eq!(linux_gl.render, "OpenGL / wgpu \u{00b7} <1 frame target");
        assert_eq!(linux_gl.media, "Kitty \u{00b7} Sixel \u{00b7} iTerm2");

        let software = about_info_for(CompiledRenderer::Software, false);
        assert_eq!(software.render, "Software \u{00b7} CPU rasterizer");
        assert_eq!(software.tagline_prefix, "Terminal emulator in ");
        assert!(
            !render_about(&software, AboutFormat::Plain(LineEnding::Lf))
                .contains("GPU-accelerated")
        );
        assert!(!render_about(&software, AboutFormat::Rich).contains("GPU-accelerated"));
    }

    #[test]
    fn select_format_checks_tty_vt_no_color_term_and_pane_size() {
        let info = current_about_info();
        let min_cols = min_rich_cols(&info);

        for term in [
            "xterm-256color",
            "xterm-kitty",
            "ms-terminal",
            "ms-terminal-direct",
            "alacritty",
            "foot",
            "ghostty",
            "wezterm",
            "term41",
        ] {
            assert_eq!(
                select_format(
                    &info,
                    AboutEnvironment {
                        term: Some(OsStr::new(term)),
                        ..rich_env()
                    }
                ),
                AboutFormat::Rich,
                "expected rich for TERM={term}"
            );
        }

        assert_eq!(
            select_format(
                &info,
                AboutEnvironment {
                    no_color: Some(OsStr::new("")),
                    ..rich_env()
                }
            ),
            AboutFormat::Rich
        );
        assert_eq!(
            select_format(
                &info,
                AboutEnvironment {
                    terminal_cols: Some(min_cols),
                    terminal_rows: Some(3),
                    ..rich_env()
                }
            ),
            AboutFormat::Rich
        );
        assert_eq!(
            select_format(
                &info,
                AboutEnvironment {
                    terminal_cols: None,
                    terminal_rows: None,
                    ..rich_env()
                }
            ),
            AboutFormat::Rich
        );
        // Redirected stdout always gets LF-only plain text.
        assert_eq!(
            select_format(
                &info,
                AboutEnvironment {
                    stdout_is_tty: false,
                    ..rich_env()
                }
            ),
            AboutFormat::Plain(LineEnding::Lf)
        );

        // Interactive TTY fallbacks use CR+LF so `-onlcr` terminals stay
        // aligned.
        let tty_plain_cases = [
            AboutEnvironment {
                vt_supported: false,
                ..rich_env()
            },
            AboutEnvironment {
                no_color: Some(OsStr::new("1")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("dumb")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("DUMB")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("unknown")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("vt52")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("xterm-vt52")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("xterm-mono")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("vt100")),
                ..rich_env()
            },
            AboutEnvironment {
                in_multiplexer: true,
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("screen")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("screen-256color")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("tmux")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("tmux-256color")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("rxvt")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("rxvt-unicode-256color")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("standard")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("linux")),
                ..rich_env()
            },
            AboutEnvironment {
                term: Some(OsStr::new("")),
                ..rich_env()
            },
            AboutEnvironment {
                terminal_cols: Some(min_cols - 1),
                ..rich_env()
            },
            AboutEnvironment {
                terminal_cols: Some(24),
                ..rich_env()
            },
            AboutEnvironment {
                terminal_cols: Some(14),
                ..rich_env()
            },
            AboutEnvironment {
                terminal_rows: Some(2),
                ..rich_env()
            },
        ];
        for env in tty_plain_cases {
            assert_eq!(
                select_format(&info, env),
                AboutFormat::Plain(LineEnding::CrLf),
                "{env:?}"
            );
        }
    }

    #[test]
    fn encode_base64_matches_rfc_4648_vectors() {
        let vectors = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (input, expected) in vectors {
            assert_eq!(encode_base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn plain_output_contains_summary_without_escape_sequences() {
        let info = current_about_info();
        let lf = render_about(&info, AboutFormat::Plain(LineEnding::Lf));
        assert!(!lf.contains('\x1b'));
        assert!(!lf.contains('\r'));
        assert!(!lf.chars().any(is_private_use));
        assert!(lf.starts_with(&format!("term41 v{}\n", info.version)));
        assert!(lf.contains(&format!("{}Rust", info.tagline_prefix)));
        assert!(lf.contains(info.render));
        assert!(lf.contains(info.media));
        assert!(lf.contains(info.vt420));
        assert!(lf.contains(info.text_plain));

        let crlf = render_about(&info, AboutFormat::Plain(LineEnding::CrLf));
        assert!(!crlf.contains('\x1b'));
        assert_eq!(crlf.replace("\r\n", "\n"), lf);

        // Feeding interactive plain output without ONLCR keeps every row at
        // column 0.
        let mut term = Terminal::new(
            80,
            24,
            200,
            StatusLineMode::Off,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            18,
            9,
            ColorPalette::default(),
        );
        let mut proc = TerminalProcessor::new();
        let _ = proc.process_bytes(&mut term, crlf.as_bytes());
        let snap = snapshot_terminal(&mut term);
        assert!(
            snap.rows
                .iter()
                .any(|row| row_text(row) == format!("Render  {}", info.render))
        );
        assert!(
            snap.rows
                .iter()
                .any(|row| row_text(row) == format!("Text    {}", info.text_plain))
        );
        assert_eq!(snap.cursor.map(|(_, col)| col), Some(0));
    }

    #[test]
    fn rich_output_uses_relative_positioning_and_anonymous_kitty_image() {
        let info = current_about_info();
        let output = render_about(&info, AboutFormat::Rich);
        assert!(output.contains("\x1b_Ga=T,f=100,c=6,r=3,C=1,q=2,m="));
        assert!(!output.contains(",i="));
        assert!(output.contains("\x1b]66;s=2;t\x1b\\"));
        assert!(!contains_csi_final_byte(&output, b'H'));
        assert!(!contains_csi_final_byte(&output, b'f'));

        let registered_icons = [
            glyphs::PROCESSOR_ICON,
            glyphs::IMAGE_ICON,
            glyphs::KEYBOARD_ICON,
            glyphs::TRANSLATE_ICON,
        ];
        for cp in registered_icons {
            let reg_prefix = format!("\x1b_25a1;r;cp={:x};fmt=glyf;reply=0;", u32::from(cp));
            let reg_pos = output.find(&reg_prefix).unwrap_or_else(|| {
                panic!("missing APC 25a1 registration for U+{:X}", u32::from(cp))
            });
            let use_pos = output
                .find(cp)
                .unwrap_or_else(|| panic!("missing icon character U+{:X}", u32::from(cp)));
            assert!(
                reg_pos < use_pos,
                "APC 25a1 glyph U+{:X} must be registered before it is printed",
                u32::from(cp)
            );
        }
        assert!(
            output
                .chars()
                .filter(|&ch| is_private_use(ch))
                .all(|ch| registered_icons.contains(&ch)),
            "rich output must only emit Private Use Area characters registered via APC 25a1"
        );
        assert!(output.ends_with("\x1b[0m\r\n"));
    }

    fn is_private_use(ch: char) -> bool {
        matches!(
            ch as u32,
            0xe000..=0xf8ff | 0xf0000..=0xffffd | 0x100000..=0x10fffd
        )
    }

    fn contains_csi_final_byte(
        text: &str,
        target: u8,
    ) -> bool {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i + 1 < bytes.len() {
            if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == target {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    #[test]
    fn rich_output_renders_aligned_without_onlcr_at_min_width_and_scrolled_bottom() {
        let info = current_about_info();
        let slots = [
            glyphs::PROCESSOR_ICON,
            glyphs::IMAGE_ICON,
            glyphs::KEYBOARD_ICON,
            glyphs::TRANSLATE_ICON,
        ];
        let rendered = render_about(&info, AboutFormat::Rich);
        let expected_tagline = format!("{}Rust", info.tagline_prefix);
        let min_cols = u32::from(min_rich_cols(&info));

        for cols in [min_cols, 80] {
            for prefill_lines in [0usize, 30] {
                // Verify both default width mode and DECSET 2027 grapheme mode
                // keep the ribbon and swatch rows on single lines at min_cols.
                for grapheme_mode in [false, true] {
                    let mut term = Terminal::new(
                        cols,
                        24,
                        200,
                        StatusLineMode::Off,
                        FeaturePermissions::default(),
                        TerminalLimits::default(),
                        18,
                        9,
                        ColorPalette::default(),
                    );
                    let mut proc = TerminalProcessor::new();
                    if grapheme_mode {
                        view41::sync::sync_font_coverage(
                            &mut term,
                            &font41::FontSystem::embedded(18.0, 1),
                        );
                        let _ = proc.process_bytes(&mut term, b"\x1b[?2027h");
                    }
                    for line in 0..prefill_lines {
                        let _ = proc
                            .process_bytes(&mut term, format!("prior line {line}\r\n").as_bytes());
                    }

                    // Feed unmodified output directly (no ONLCR translation).
                    let effects = proc.process_bytes(&mut term, rendered.as_bytes());
                    assert!(
                        effects.host_bytes.is_empty(),
                        "rich --about output must not trigger terminal replies"
                    );
                    let snap = snapshot_terminal(&mut term);

                    for cp in slots {
                        let slot = font41::glyph::Slot::new(cp).unwrap();
                        assert!(
                            snap.drcs_glyphs.registration(slot).is_some(),
                            "missing APC 25a1 registration for U+{:X}",
                            u32::from(cp)
                        );
                    }

                    assert_eq!(
                        snap.visuals.images.len(),
                        1,
                        "expected 1 inline icon placement (cols={cols}, prefill={prefill_lines})"
                    );
                    let icon = &snap.visuals.images[0];
                    assert_eq!(icon.screen_col, 1);
                    assert_eq!(icon.display_width, 6 * 9);
                    assert_eq!(icon.display_height, 3 * 18);

                    let title_row = snap
                        .rows
                        .iter()
                        .find(|row| row.screen_row as i32 == icon.screen_row)
                        .expect("title row present");
                    let sized_title: String = title_row
                        .sized_text
                        .iter()
                        .map(|slice| slice.text.as_str())
                        .collect();
                    assert_eq!(sized_title, "term41");

                    let subtitle_row = snap
                        .rows
                        .iter()
                        .find(|row| row_text(row).contains(&expected_tagline))
                        .expect("subtitle row present");
                    assert_eq!(
                        subtitle_row.screen_row as i32,
                        icon.screen_row + 2,
                        "subtitle must align with bottom row of icon (cols={cols}, \
                         prefill={prefill_lines})"
                    );

                    let badge_row = snap
                        .rows
                        .iter()
                        .find(|row| row_text(row).contains(&format!("v{}", info.version)))
                        .expect("version badge row present");
                    assert_eq!(
                        badge_row.screen_row as i32,
                        icon.screen_row + 1,
                        "version badge must align with middle row of icon (cols={cols})"
                    );

                    // Every spec row must start cleanly at column 1 with its
                    // registered APC 25a1 icon followed by a space so `width=2`
                    // can span the icon+space slot without colliding with text.
                    for (icon, expected) in [
                        (slots[0], info.render),
                        (slots[1], info.media),
                        (slots[2], info.vt420),
                        (slots[3], info.text_rich),
                    ] {
                        let row = snap
                            .rows
                            .iter()
                            .find(|row| row_text(row).contains(expected))
                            .unwrap_or_else(|| {
                                panic!("missing spec row `{expected}` (cols={cols})")
                            });
                        assert_eq!(row.cells[0], " ");
                        assert_eq!(row.cells[1], icon.to_string());
                        assert_eq!(row.cells[2], " ");
                    }

                    // Ribbon and ANSI swatch rows must not wrap in term41.
                    let ribbon_rows: Vec<_> = snap
                        .rows
                        .iter()
                        .filter(|row| {
                            row_text(row).contains("\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}")
                        })
                        .collect();
                    assert_eq!(
                        ribbon_rows.len(),
                        1,
                        "ribbon must stay on one row (cols={cols}, grapheme={grapheme_mode})"
                    );
                    assert_eq!(snap.cursor.map(|(_, col)| col), Some(0));
                }
            }
        }
    }

    #[test]
    fn rich_output_preserves_visible_title_when_osc66_is_ignored() {
        let info = current_about_info();
        let without_osc66 = strip_osc66(&render_about(&info, AboutFormat::Rich));
        let mut term = Terminal::new(
            48,
            24,
            200,
            StatusLineMode::Off,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            18,
            9,
            ColorPalette::default(),
        );
        let mut proc = TerminalProcessor::new();

        let _ = proc.process_bytes(&mut term, without_osc66.as_bytes());
        let snap = snapshot_terminal(&mut term);

        assert!(
            snap.rows.iter().any(|row| row_text(row).contains("term41")),
            "title must remain visible when a terminal ignores OSC 66"
        );
    }

    #[test]
    fn repeated_rich_output_keeps_both_icon_placements() {
        let info = current_about_info();
        let rendered = render_about(&info, AboutFormat::Rich);
        let mut term = Terminal::new(
            50,
            40,
            200,
            StatusLineMode::Off,
            FeaturePermissions::default(),
            TerminalLimits::default(),
            18,
            9,
            ColorPalette::default(),
        );
        let mut proc = TerminalProcessor::new();

        let _ = proc.process_bytes(&mut term, rendered.as_bytes());
        let _ = proc.process_bytes(&mut term, rendered.as_bytes());
        let snap = snapshot_terminal(&mut term);

        assert_eq!(snap.visuals.images.len(), 2);
        assert_ne!(
            snap.visuals.images[0].screen_row,
            snap.visuals.images[1].screen_row
        );
    }
}
