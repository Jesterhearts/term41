use std::io;
use std::io::Write;
use std::time::Duration;

use demos41::line;

use crate::capabilities::CapabilityReport;
use crate::terminal_io::Input;
use crate::termination;

mod catalog;
mod extended;
mod queries;
mod screen_lifecycle;
mod vt_modes;

pub use catalog::catalog;
pub(crate) use catalog::plan;

#[derive(Clone, Copy)]
pub struct Demo {
    pub title: &'static str,
    pub summary: &'static str,
    pub detail: &'static str,
    pub id: DemoId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoId {
    Identity,
    ResetReports,
    Sgr,
    Charset,
    Drcs,
    SixelLifecycle,
    HyperlinkLifecycle,
    LineAttrs,
    Tabs,
    CursorMarginsEdit,
    EraseProtection,
    PasteFocus,
    MouseReporting,
    ModeMatrix,
    StatusCursorReports,
    ScrollWrap,
    Rectangles,
    AltScreen,
    OscShell,
    Vt525Color,
    StatusLine,
    Macros,
    PageMemory,
    Vt52,
    TextSizing,
    Graphics,
    Animation,
    InlineImages,
    Media,
    Colors,
    Progress,
    ShellMarks,
    ClipboardWrite,
    Grid,
    Geometry,
    Sync,
    ApplicationKeys,
    ColorQueries,
    DecUserKeys,
    ExtendedReports,
    KittyKeyboard,
    MouseLegacy,
    MousePixels,
    MouseUrxvt,
    MouseUtf8,
    MouseX10,
    StateQueries,
    WindowReports,
}

pub(crate) const CLIPBOARD_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DemoScreen {
    Alternate,
    Disposable,
    Primary,
}

#[derive(Clone, Copy)]
pub(crate) struct DemoPlan {
    pub screen: DemoScreen,
    pub restore: Option<&'static str>,
    pub action: DemoAction,
}

#[derive(Clone, Copy)]
pub(crate) enum DemoAction {
    Sample,
    Capture(Capture),
}

#[derive(Clone, Copy)]
pub(crate) struct Capture {
    #[cfg_attr(not(unix), allow(dead_code))]
    pub utf8_mouse: bool,
    #[cfg_attr(unix, allow(dead_code))]
    pub dcs_replies: &'static [&'static [u8]],
    pub save: &'static str,
    pub setup: &'static str,
    #[cfg_attr(unix, allow(dead_code))]
    pub console_mouse: bool,
    instructions: Option<CaptureInstructions>,
}

#[derive(Clone, Copy)]
struct CaptureInstructions {
    enabled: &'static str,
    action: &'static str,
}

pub(crate) fn render_sample(
    out: &mut impl Write,
    id: DemoId,
    capabilities: &CapabilityReport,
    size: (u16, u16),
    input: &mut Input,
) -> io::Result<()> {
    clear_screen(out)?;
    match id {
        DemoId::Identity => queries::run_identity_demo(out, capabilities, input),
        DemoId::ResetReports => queries::run_reset_reports_demo(out, input),
        DemoId::Sgr => demos41::run_sgr_demo(out),
        DemoId::Charset => vt_modes::run_charset_demo(out),
        DemoId::Drcs => vt_modes::run_drcs_demo(out),
        DemoId::SixelLifecycle => screen_lifecycle::run_sixel_lifecycle_demo(out),
        DemoId::HyperlinkLifecycle => screen_lifecycle::run_hyperlink_lifecycle_demo(out),
        DemoId::LineAttrs => vt_modes::run_line_attrs_demo(out),
        DemoId::Tabs => vt_modes::run_tabs_demo(out),
        DemoId::CursorMarginsEdit => vt_modes::run_cursor_margins_edit_demo(out),
        DemoId::EraseProtection => vt_modes::run_erase_protection_demo(out),
        DemoId::ModeMatrix => queries::run_mode_matrix_demo(out, input),
        DemoId::StatusCursorReports => queries::run_status_cursor_reports_demo(out, input),
        DemoId::ScrollWrap => screen_lifecycle::run_scroll_wrap_demo(out, size.0),
        DemoId::Rectangles => vt_modes::run_rectangles_demo(out),
        DemoId::AltScreen => screen_lifecycle::run_alt_screen_demo(out),
        DemoId::OscShell => queries::run_osc_shell_demo(out, input),
        DemoId::Vt525Color => vt_modes::run_vt525_color_demo(out),
        DemoId::StatusLine => vt_modes::run_status_line_demo(out),
        DemoId::Macros => vt_modes::run_macro_demo(out, capabilities),
        DemoId::PageMemory => queries::run_page_demo(out, size.1, input),
        DemoId::Vt52 => vt_modes::run_vt52_demo(out),
        DemoId::ClipboardWrite => extended::clipboard_write(out),
        DemoId::Grid => extended::grid(out),
        DemoId::Geometry => extended::geometry(out),
        DemoId::InlineImages => extended::inline_images(out),
        DemoId::Media => extended::media(out),
        DemoId::Animation => extended::animation(out),
        DemoId::Graphics => extended::graphics(out),
        DemoId::Progress => extended::progress(out),
        DemoId::Colors => extended::colors(out),
        DemoId::ShellMarks => extended::shell_marks(out),
        DemoId::Sync => extended::sync(out),
        DemoId::TextSizing => extended::text(out),
        DemoId::PasteFocus
        | DemoId::MouseReporting
        | DemoId::ApplicationKeys
        | DemoId::ColorQueries
        | DemoId::DecUserKeys
        | DemoId::ExtendedReports
        | DemoId::KittyKeyboard
        | DemoId::MouseLegacy
        | DemoId::MousePixels
        | DemoId::MouseUrxvt
        | DemoId::MouseUtf8
        | DemoId::MouseX10
        | DemoId::StateQueries
        | DemoId::WindowReports => unreachable!("capture demos do not render samples"),
    }?;
    finish_sample(out)
}

fn finish_sample(out: &mut impl Write) -> io::Result<()> {
    write!(
        out,
        "\r\n\r\n\x1b[0mPress any key to return to selftest41.\x1b[0m"
    )?;
    out.flush()
}

pub(crate) fn render_capture(
    out: &mut impl Write,
    demo: &Demo,
    capture: &Capture,
    chunks: &[String],
) -> io::Result<()> {
    clear_visible_screen(out)?;
    write!(out, "\x1b[1m{}\x1b[0m\r\n", demo.title)?;
    let indent = if let Some(instructions) = &capture.instructions {
        write!(
            out,
            "\r\n{}\r\n{}, then inspect the {INPUT_CAPTURE_KIND} below.\r\nPress q to return to \
             selftest41.\r\n\r\nRecent input chunks:\r\n",
            instructions.enabled, instructions.action
        )?;
        if chunks.is_empty() {
            write!(out, "  <nothing captured yet>\r\n")?;
        }
        "  "
    } else {
        write!(
            out,
            "{}\r\n{}\r\nPress q to return. Recent {INPUT_CAPTURE_KIND}:\r\n\r\n",
            demo.summary, demo.detail
        )?;
        ""
    };
    for chunk in chunks {
        write!(out, "{indent}{chunk}\r\n")?;
    }
    Ok(())
}

fn clear_screen(out: &mut impl Write) -> io::Result<()> {
    write!(out, "\x1b[0m\x1b[2J\x1b[H\x1b[?25l")
}

pub(crate) fn clear_visible_screen(out: &mut impl Write) -> io::Result<()> {
    write!(out, "\x1b[0m\x1b[2J\x1b[H")
}

fn reset_demo_terminal(out: &mut impl Write) -> io::Result<()> {
    write_reset(out, b"\x1bc")
}

fn write_reset(
    out: &mut impl Write,
    reset: &[u8],
) -> io::Result<()> {
    out.write_all(reset)?;
    // Keep pasted text from being read as keys at the return prompt.
    #[cfg(unix)]
    out.write_all(b"\x1b[?2004h")?;
    Ok(())
}

fn blank(out: &mut impl Write) -> io::Result<()> {
    line(out, "")
}

fn present_step(out: &mut impl Write) -> io::Result<()> {
    out.flush()?;
    termination::pause(demos41::STEP_PAUSE)
}

#[cfg(unix)]
pub(crate) const INPUT_CAPTURE_KIND: &str = "raw bytes";
#[cfg(not(unix))]
pub(crate) const INPUT_CAPTURE_KIND: &str = "decoded input events";
