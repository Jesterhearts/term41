use std::io;
use std::io::Write;
use std::time::Duration;

use crate::capabilities::CapabilityReport;
use crate::terminal_io::Query;
use crate::termination;

mod extended;
pub use extended::Live;
pub use extended::LiveId;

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
    Live(Live),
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
}

const DRCS_SAMPLE_SCRIPT: &str = include_str!("../resources/icon.drcs");
use demos41::SIXEL_SAMPLE;
use demos41::STEP_PAUSE as DEMO_STEP_PAUSE;
use demos41::run_sgr_demo;

type ReadReplyFn<'a> = dyn FnMut(&Query, Duration) -> io::Result<Vec<u8>> + 'a;
pub(crate) const CLIPBOARD_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// Return the demos in menu navigation order.
pub fn catalog() -> Vec<Demo> {
    let mut demos = vec![
        Demo {
            title: "Identity & Queries",
            summary: "DA1, DSR, DECRQM, DECRQSS, DECRQPSR, DECRQTSR, and DECCTR queries.",
            detail: "Prints raw terminal replies for the main report/query families and \
                     summarizes the color table.",
            id: DemoId::Identity,
        },
        Demo {
            title: "Reset & State Restore",
            summary: "DECSC/DECRC, DECTST, and DECSR/DECSRC.",
            detail: "Exercises save/restore and reset families, including the secure-reset \
                     confirmation reply.",
            id: DemoId::ResetReports,
        },
        Demo {
            title: "SGR Styles",
            summary: "Bold, italic, underline variants, reverse, conceal, blink, and truecolor.",
            detail: "Exercises the styled text surface with 16-color, 256-color, truecolor, \
                     underline styles, and blink.",
            id: DemoId::Sgr,
        },
        Demo {
            title: "Charset Engine",
            summary: "DEC graphics, technical/supplemental sets, shifts, NRCM, and 8-bit text \
                      mode.",
            detail: "Exercises designation, locking shifts, single shifts, and UTF-8 vs 8-bit \
                     text mode routing.",
            id: DemoId::Charset,
        },
        Demo {
            title: "DRCS Soft Chars",
            summary: "Downloads a bundled soft character icon and prints it.",
            detail: "Exercises DECDLD plus SCS designation for downloadable soft characters.",
            id: DemoId::Drcs,
        },
        Demo {
            title: "Sixel Lifecycle",
            summary: "Draws a bundled sixel image, then exercises clear, alt-screen, and reset \
                      cleanup.",
            detail: "Exercises whether sixel images survive the transitions they should and get \
                     dropped by the ones that are supposed to clear them.",
            id: DemoId::SixelLifecycle,
        },
        Demo {
            title: "Hyperlink Lifecycle",
            summary: "Opens OSC 8 links, then exercises clear, alt-screen, and reset cleanup.",
            detail: "Exercises whether hyperlink spans survive the transitions they should and \
                     get dropped when their line or screen is cleared.",
            id: DemoId::HyperlinkLifecycle,
        },
        Demo {
            title: "DEC Line Attributes",
            summary: "Single-width, double-width, and double-height rows.",
            detail: "Exercises DECSWL, DECDWL, and the double-height top/bottom pair.",
            id: DemoId::LineAttrs,
        },
        Demo {
            title: "Tabs",
            summary: "HT, HTS, CHT, CBT, TBC, and visible tab-stop placement/removal.",
            detail: "Exercises hardware tab-stop creation, clearing, and movement so it is easy \
                     to see where the terminal believes stops exist.",
            id: DemoId::Tabs,
        },
        Demo {
            title: "Cursor, Margins & Edit",
            summary: "DECOM, DECLRMM, tab stops, IRM, ICH/DCH, and IL/DL.",
            detail: "Exercises cursor-addressing modes, left/right margins, hardware tab stops, \
                     insert mode, and editing controls on a live grid.",
            id: DemoId::CursorMarginsEdit,
        },
        Demo {
            title: "Erase & Protection",
            summary: "ED/EL, DECSED/DECSEL, and DECSCA protected text semantics.",
            detail: "Shows the difference between normal erase and selective erase by mixing \
                     protected and unprotected text on the same rows.",
            id: DemoId::EraseProtection,
        },
        Demo {
            title: "Paste & Focus",
            summary: "Bracketed paste and focus in/out reporting.",
            detail: "Enables focus reporting and bracketed paste, then shows input as you paste \
                     or switch focus.",
            id: DemoId::PasteFocus,
        },
        Demo {
            title: "Mouse Reporting",
            summary: "Shows clicks, drags, releases, and scrolling.",
            detail: "Enables SGR mouse reporting and shows the input received for pointer \
                     activity.",
            id: DemoId::MouseReporting,
        },
        Demo {
            title: "Mode Matrix",
            summary: "Queries DECRQM for supported private modes and shows the raw replies.",
            detail: "Exercises the mode-report surface directly so it is easy to see which DEC \
                     private modes are set, reset, or permanently fixed.",
            id: DemoId::ModeMatrix,
        },
        Demo {
            title: "Status & Cursor Reports",
            summary: "Queries CPR, DECXCPR, DECCIR, DECTABSR, and DECRQTSR in one place.",
            detail: "Exercises the cursor/status-oriented report families directly and prints \
                     their raw replies back to the screen.",
            id: DemoId::StatusCursorReports,
        },
        Demo {
            title: "Scroll & Wrap",
            summary: "IND, NEL, RI, DECAWM on/off, REP, and scroll-region movement.",
            detail: "Exercises the core scrolling and wrapping behaviors that many fullscreen \
                     apps depend on, with visible intermediate states.",
            id: DemoId::ScrollWrap,
        },
        Demo {
            title: "Rectangular Ops",
            summary: "DECERA, DECFRA, DECCRA, DECSERA, DECCARA, DECRARA, and DECSACE.",
            detail: "Exercises the full VT420 rectangular-area family with visible mutations.",
            id: DemoId::Rectangles,
        },
        Demo {
            title: "Primary vs Alt Screen",
            summary: "Uses ?1049 to switch screens and shows state surviving the round-trip.",
            detail: "Exercises primary/alternate screen separation, saved cursor behavior, and \
                     visible content restoration.",
            id: DemoId::AltScreen,
        },
        Demo {
            title: "OSC & Shell Integration",
            summary: "OSC 0/2 titles, OSC 7 cwd tracking, OSC 8 hyperlinks, and OSC 52 query.",
            detail: "Exercises the OSC surfaces term41 supports without depending on the GUI \
                     codepath.",
            id: DemoId::OscShell,
        },
        Demo {
            title: "VT525 Colors",
            summary: "DECAC, DECATC, DECCTR, and lookup-table selection.",
            detail: "Exercises the VT525 color-control surface, including alternate text colors \
                     and table remaps.",
            id: DemoId::Vt525Color,
        },
        Demo {
            title: "Status Line",
            summary: "Indicator and host-writable status lines plus visible separation.",
            detail: "Exercises DECSSDT and DECSASD in both indicator and host-writable modes.",
            id: DemoId::StatusLine,
        },
        Demo {
            title: "Macros",
            summary: "Define and invoke a small VT420 macro if the terminal advertises them.",
            detail: "Exercises DECDMAC and DECINVM. If macros are not advertised, the demo \
                     explains that they are gated.",
            id: DemoId::Macros,
        },
        Demo {
            title: "Page Memory & Geometry",
            summary: "PPA, a 72-line window request, DECCRA, and DECXCPR.",
            detail: "Selects pages by number, copies text between pages, and queries the cursor \
                     position and page number.",
            id: DemoId::PageMemory,
        },
        Demo {
            title: "VT52 / Conformance",
            summary: "Switch into VT52, use VT52 cursor motion, then return to ANSI/C1 \
                      negotiation.",
            detail: "Exercises VT52 entry, cursor motion, return to ANSI, DECSCL, and S8C1T.",
            id: DemoId::Vt52,
        },
    ];
    demos.sort_by_key(|demo| demo.title);
    demos.extend(extended::catalog());
    demos
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DemoScreen {
    Alternate,
    Disposable,
    Primary,
}

pub(crate) struct DemoPlan<W> {
    pub screen: DemoScreen,
    pub restore: Option<&'static str>,
    pub action: DemoAction<W>,
}

type Sample<W> = fn(&mut W, &CapabilityReport, (u16, u16), &mut ReadReplyFn<'_>) -> io::Result<()>;

pub(crate) enum DemoAction<W> {
    Sample(Sample<W>),
    Capture(Capture),
}

pub(crate) struct Capture {
    #[cfg(unix)]
    pub utf8_mouse: bool,
    #[cfg(not(unix))]
    pub dcs_replies: &'static [&'static [u8]],
    pub save: &'static str,
    pub setup: &'static str,
    #[cfg(not(unix))]
    pub console_mouse: bool,
    instructions: Option<CaptureInstructions>,
}

struct CaptureInstructions {
    enabled: &'static str,
    action: &'static str,
}

fn sample<W>(
    screen: DemoScreen,
    restore: Option<&'static str>,
    render: Sample<W>,
) -> DemoPlan<W> {
    DemoPlan {
        screen,
        restore,
        action: DemoAction::Sample(render),
    }
}

pub(crate) fn plan<W: Write>(id: DemoId) -> DemoPlan<W> {
    use DemoScreen::Alternate;
    use DemoScreen::Disposable;
    use DemoScreen::Primary;

    // These demos can change settings that survive an alternate screen or
    // cover parts of the primary screen. Require a disposable terminal before
    // running them and reset it before redrawing the menu.
    const RIS: Option<&str> = Some("\x1bc");

    match id {
        DemoId::Identity => sample(Alternate, None, |out, capabilities, _, reply| {
            run_identity_demo(out, capabilities, reply)
        }),
        DemoId::ResetReports => sample(Primary, RIS, |out, _, _, reply| {
            run_reset_reports_demo(out, reply)
        }),
        DemoId::Sgr => sample(Alternate, None, |out, _, _, _| run_sgr_demo(out)),
        DemoId::Charset => sample(Disposable, RIS, |out, _, _, _| run_charset_demo(out)),
        DemoId::Drcs => sample(Disposable, RIS, |out, _, _, _| run_drcs_demo(out)),
        DemoId::SixelLifecycle => {
            sample(Primary, RIS, |out, _, _, _| run_sixel_lifecycle_demo(out))
        }
        DemoId::HyperlinkLifecycle => sample(Primary, RIS, |out, _, _, _| {
            run_hyperlink_lifecycle_demo(out)
        }),
        DemoId::LineAttrs => sample(Alternate, None, |out, _, _, _| run_line_attrs_demo(out)),
        DemoId::Tabs => sample(Disposable, RIS, |out, _, _, _| run_tabs_demo(out)),
        DemoId::CursorMarginsEdit => sample(Disposable, RIS, |out, _, _, _| {
            run_cursor_margins_edit_demo(out)
        }),
        DemoId::EraseProtection => sample(Alternate, None, |out, _, _, _| {
            run_erase_protection_demo(out)
        }),
        DemoId::PasteFocus => DemoPlan {
            screen: Alternate,
            restore: Some("\x1b[?2004l\x1b[?1004l\x1b[?1004;2004r"),
            action: DemoAction::Capture(Capture {
                #[cfg(unix)]
                utf8_mouse: false,
                #[cfg(not(unix))]
                dcs_replies: &[],
                save: "\x1b[?1004;2004s",
                setup: "\x1b[?1004h\x1b[?2004h",
                #[cfg(not(unix))]
                console_mouse: false,
                instructions: Some(CaptureInstructions {
                    enabled: "Focus reporting and bracketed paste are now enabled.",
                    action: "Paste text, switch focus away and back",
                }),
            }),
        },
        DemoId::MouseReporting => DemoPlan {
            screen: Alternate,
            restore: Some("\x1b[?2004l\x1b[?1006l\x1b[?1003l\x1b[?1003;1006;2004r"),
            action: DemoAction::Capture(Capture {
                #[cfg(unix)]
                utf8_mouse: false,
                #[cfg(not(unix))]
                dcs_replies: &[],
                save: "\x1b[?1003;1006;2004s",
                setup: "\x1b[?1003h\x1b[?1006h\x1b[?2004h",
                #[cfg(not(unix))]
                console_mouse: true,
                instructions: Some(CaptureInstructions {
                    enabled: "SGR mouse reporting with any-event tracking is now enabled.",
                    action: "Click, drag, release, and scroll inside the terminal",
                }),
            }),
        },
        DemoId::ModeMatrix => sample(Alternate, None, |out, _, _, reply| {
            run_mode_matrix_demo(out, reply)
        }),
        DemoId::StatusCursorReports => sample(Alternate, None, |out, _, _, reply| {
            run_status_cursor_reports_demo(out, reply)
        }),
        DemoId::ScrollWrap => sample(Alternate, None, |out, _, (cols, _), _| {
            run_scroll_wrap_demo(out, cols)
        }),
        DemoId::Rectangles => sample(Alternate, None, |out, _, _, _| run_rectangles_demo(out)),
        DemoId::AltScreen => sample(Primary, RIS, |out, _, _, _| run_alt_screen_demo(out)),
        DemoId::OscShell => sample(Disposable, RIS, |out, _, _, reply| {
            run_osc_shell_demo(out, reply)
        }),
        DemoId::Vt525Color => sample(Disposable, RIS, |out, _, _, _| run_vt525_color_demo(out)),
        DemoId::StatusLine => sample(Disposable, RIS, |out, _, _, _| run_status_line_demo(out)),
        DemoId::Macros => sample(Disposable, RIS, |out, capabilities, _, _| {
            run_macro_demo(out, capabilities)
        }),
        DemoId::PageMemory => sample(Disposable, RIS, |out, _, (_, rows), reply| {
            run_page_demo(out, rows, reply)
        }),
        DemoId::Vt52 => sample(Disposable, RIS, |out, _, _, _| run_vt52_demo(out)),
        DemoId::Live(live) => DemoPlan {
            screen: if live.disposable {
                Disposable
            } else {
                Alternate
            },
            restore: Some(live.restore),
            action: DemoAction::Capture(Capture {
                #[cfg(unix)]
                utf8_mouse: live.id == LiveId::MouseUtf8,
                #[cfg(not(unix))]
                dcs_replies: extended::dcs_replies(live.id),
                save: "",
                setup: live.setup,
                #[cfg(not(unix))]
                console_mouse: false,
                instructions: None,
            }),
        },
        DemoId::TextSizing => sample(Alternate, None, |out, _, _, _| extended::text(out)),
        DemoId::Graphics => sample(Disposable, RIS, |out, _, _, _| extended::graphics(out)),
        DemoId::Animation => sample(Disposable, RIS, |out, _, _, _| extended::animation(out)),
        DemoId::InlineImages => {
            sample(Disposable, RIS, |out, _, _, _| extended::inline_images(out))
        }
        DemoId::Media => sample(Disposable, RIS, |out, _, _, _| extended::media(out)),
        DemoId::Colors => sample(Disposable, RIS, |out, _, _, _| extended::colors(out)),
        DemoId::Progress => sample(
            Alternate,
            Some("\x1b]9;4;0\x07\x1b]7501;state=clear:id=selftest\x07"),
            |out, _, _, _| extended::progress(out),
        ),
        DemoId::ShellMarks => sample(
            Primary,
            Some(concat!(
                "\x1b]1337;SetUserVar=selftest41\x07\x1b]1337;CurrentDir=\x07",
                "\x1b[23;0t\x1bc"
            )),
            |out, _, _, _| extended::shell_marks(out),
        ),
        DemoId::ClipboardWrite => sample(Disposable, RIS, |out, _, _, _| {
            extended::clipboard_write(out)
        }),
        DemoId::Grid => sample(Disposable, RIS, |out, _, _, _| extended::grid(out)),
        DemoId::Geometry => sample(Disposable, RIS, |out, _, _, _| extended::geometry(out)),
        DemoId::Sync => sample(Alternate, Some("\x1b[?2026l"), |out, _, _, _| {
            extended::sync(out)
        }),
    }
}

pub(crate) fn render_sample<W: Write>(
    out: &mut W,
    render: Sample<W>,
    capabilities: &CapabilityReport,
    size: (u16, u16),
    read_reply: &mut ReadReplyFn<'_>,
) -> io::Result<()> {
    clear_screen(out)?;
    render(out, capabilities, size, read_reply)?;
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

fn heading(
    out: &mut impl Write,
    title: &str,
) -> io::Result<()> {
    write!(out, "\x1b[1m{}\x1b[0m\r\n\r\n", title)
}

fn line(
    out: &mut impl Write,
    text: &str,
) -> io::Result<()> {
    write!(out, "{text}\r\n")
}

fn blank(out: &mut impl Write) -> io::Result<()> {
    line(out, "")
}

fn present_step(out: &mut impl Write) -> io::Result<()> {
    out.flush()?;
    termination::pause(DEMO_STEP_PAUSE)
}

fn query_and_print(
    out: &mut impl Write,
    read_reply: &mut ReadReplyFn<'_>,
    label: &str,
    query: &Query,
    timeout: Duration,
) -> io::Result<()> {
    query.send(out)?;
    print_query_reply(out, label, read_reply(query, timeout))
}

fn print_query_reply(
    out: &mut impl Write,
    label: &str,
    reply: io::Result<Vec<u8>>,
) -> io::Result<()> {
    match reply {
        Ok(reply) => line(out, &format!("{label}: {}", format_reply(&reply))),
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
            line(out, &format!("{label}: <reply truncated>"))
        }
        Err(error) => Err(error),
    }
}

fn format_reply(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::from("<no reply>");
    }
    bytes.escape_ascii().to_string()
}

fn run_identity_demo(
    out: &mut impl Write,
    capabilities: &CapabilityReport,
    read_reply: &mut ReadReplyFn<'_>,
) -> io::Result<()> {
    heading(out, "Identity & Queries")?;
    if let Some(raw) = &capabilities.raw_reply {
        line(out, &format!("Captured DA1 reply: {}", raw.escape_ascii()))?;
    } else {
        line(out, "No startup DA1 reply captured.")?;
    }
    blank(out)?;
    line(out, "Live query round-trip:")?;
    query_and_print(
        out,
        read_reply,
        "  DA1",
        &Query::DA1,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        read_reply,
        "  DSR 5n",
        &Query::DEVICE_STATUS,
        Duration::from_millis(200),
    )?;
    let cpr = Query::CURSOR_POSITION;
    write!(out, "\x1b7\x1b[6;11H")?;
    cpr.send(out)?;
    let reply = read_reply(&cpr, Duration::from_millis(200));
    out.write_all(b"\x1b8")?;
    print_query_reply(out, "  CPR 6n", reply)?;
    query_and_print(
        out,
        read_reply,
        "  DECRQM ?6",
        &Query::private_mode(6),
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        read_reply,
        "  DECRQSS DECSCL",
        &Query::CONFORMANCE_LEVEL,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        read_reply,
        "  DECRQPSR DECCIR",
        &Query::CURSOR_INFORMATION,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        read_reply,
        "  DECRQTSR",
        &Query::TERMINAL_STATE,
        Duration::from_millis(200),
    )?;
    let query = Query::RGB_COLOR_TABLE;
    query.send(out)?;
    let reply = read_reply(&query, Duration::from_millis(200));
    if let Ok(bytes) = &reply
        && !bytes.is_empty()
    {
        return line(
            out,
            &format!("  DECCTR RGB: {}", summarize_color_table(bytes)),
        );
    }
    print_query_reply(out, "  DECCTR RGB", reply)
}

fn summarize_color_table(reply: &[u8]) -> String {
    let Some(payload) = reply
        .strip_prefix(b"\x1bP2$s")
        .or_else(|| reply.strip_prefix(b"\x902$s"))
        .and_then(|body| {
            body.strip_suffix(b"\x1b\\")
                .or_else(|| body.strip_suffix(b"\x9c"))
        })
    else {
        return "<unrecognized reply>".to_owned();
    };
    let entries = payload
        .split(|&byte| byte == b'/')
        .filter(|entry| !entry.is_empty())
        .count();
    format!("{entries} entries (table summarized)")
}

#[test]
fn identity_demo_fits_a_full_color_table_report_on_an_80_by_24_screen() {
    let table = (0..256)
        .map(|index| format!("{index};2;100;100;100"))
        .collect::<Vec<_>>()
        .join("/");
    for (start, end) in [
        (b"\x1bP".as_slice(), b"\x1b\\".as_slice()),
        (b"\x90", b"\x9c"),
    ] {
        let mut output = Vec::new();
        let capabilities = crate::capabilities::parse_da1_reply(b"\x1b[?65;4;7c").unwrap();
        let DemoAction::Sample(render) = plan(DemoId::Identity).action else {
            panic!("Identity & Queries must run as a sample");
        };
        render_sample(
            &mut output,
            render,
            &capabilities,
            (80, 24),
            &mut |query, _| {
                Ok(match query.request() {
                    b"\x1b[c" => b"\x1b[?65;4;7c".to_vec(),
                    b"\x1b[5n" => b"\x1b[0n".to_vec(),
                    b"\x1b[6n" => b"\x1b[6;11R".to_vec(),
                    b"\x1b[2;2$u" => [start, b"2$s", table.as_bytes(), end].concat(),
                    _ => Vec::new(),
                })
            },
        )
        .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("DECCTR RGB: 256 entries"));
        assert!(output.contains(r"CPR 6n: \x1b[6;11R"));
        assert!(output.contains("Press any key to return"));
        let rows = output
            .lines()
            .map(|line| line.len().div_ceil(80).max(1))
            .sum::<usize>();
        assert!(rows <= 24, "Identity demo needs up to {rows} rows");
    }
}

fn run_reset_reports_demo(
    out: &mut impl Write,
    read_reply: &mut ReadReplyFn<'_>,
) -> io::Result<()> {
    heading(out, "Reset & State Restore")?;
    line(
        out,
        "Saving cursor, moving away, then restoring with DECSC/DECRC.",
    )?;
    write!(out, "\x1b[4;10H\x1b7\x1b[8;30Hmoved\x1b8")?;
    line(out, "Restored cursor should land back near row 4, col 10.")?;
    present_step(out)?;
    blank(out)?;
    line(out, "Now issuing DECSR with confirmation parameter 41.")?;
    let query = Query::SECURE_RESET;
    write_reset(out, query.request())?;
    present_step(out)?;
    let reply = read_reply(&query, Duration::from_millis(200));
    clear_screen(out)?;
    heading(out, "Reset & State Restore")?;
    print_query_reply(out, "DECSR reply (reset state was not verified)", reply)?;
    present_step(out)?;
    blank(out)?;
    line(out, "Issuing DECTST power-up self-test form next.")?;
    write_reset(out, b"\x1b[4;1y")?;
    present_step(out)?;
    clear_screen(out)?;
    heading(out, "Reset & State Restore")?;
    line(out, "Sent DECTST 4;1y. Completion was not verified.")?;
    Ok(())
}

#[cfg(test)]
#[test]
fn missing_reset_reply_does_not_report_success() {
    let mut output = Vec::new();
    print_query_reply(
        &mut output,
        "DECSR reply (reset state was not verified)",
        Ok(Vec::new()),
    )
    .unwrap();
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("reset state was not verified): <no reply>")
    );
}

fn run_charset_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Charset Engine")?;
    line(out, "ASCII:                +-- charset demo --+")?;
    line(
        out,
        "DEC Special Graphics: \x1b(0lqqqqqqqqqqqqqqqqqqk\x1b(B",
    )?;
    line(
        out,
        "                      \x1b(0x\x1b(B  locking shifts  \x1b(0x\x1b(B",
    )?;
    line(
        out,
        "                      \x1b(0mqqqqqqqqqqqqqqqqqqj\x1b(B",
    )?;
    line(out, "DEC Technical via G1/SO: \x1b)> \x0Eabc\x0F\x1b(B")?;
    line(out, "\x1b.AISO Latin-1 via G2/SS2: \x1bN!\x1b(B")?;
    line(out, "\x1b+%5DEC Supplemental via G3/SS3: \x1bO0\x1b(B")?;
    line(out, "G2/G3 locking shifts to GL: \x1bn!\x1bo0\x0f")?;
    line(
        out,
        "NRCM British pound sign: \x1b[?42h\x1b(A#\x1b(B\x1b[?42l",
    )?;
    blank(out)?;
    #[cfg(windows)]
    // Windows console stdout requires UTF-8, even for terminal escape sequences.
    line(out, "8-bit GR reference (shown in UTF-8): \u{00a1}\u{00b0}")?;
    #[cfg(not(windows))]
    out.write_all(b"8-bit GR shifts: \x1b%@\x1b~\xe1\x1b}\xa1\x1b|\xb0\x1b%G\r\n")?;
    Ok(())
}

#[test]
fn charset_demo_designates_dec_supplemental_before_using_ss3() {
    let mut out = Vec::new();
    run_charset_demo(&mut out).unwrap();
    let sample = b"\x1b+%5DEC Supplemental via G3/SS3: \x1bO0";
    assert!(out.windows(sample.len()).any(|window| window == sample));
}

#[test]
fn charset_demo_prints_the_box_label_in_ascii() {
    let mut out = Vec::new();
    run_charset_demo(&mut out).unwrap();
    let row = b"\x1b(0x\x1b(B  locking shifts  \x1b(0x\x1b(B\r\n";
    assert!(out.windows(row.len()).any(|window| window == row));
}

#[cfg(windows)]
#[test]
fn charset_demo_uses_utf8_for_windows_console_output() {
    let mut out = Vec::new();
    run_charset_demo(&mut out).unwrap();
    let text = std::str::from_utf8(&out).unwrap();
    assert!(text.contains("8-bit GR reference (shown in UTF-8): \u{00a1}\u{00b0}"));
}

fn run_drcs_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "DRCS Soft Characters")?;
    write!(out, "{}", normalized_drcs_script(DRCS_SAMPLE_SCRIPT))?;
    Ok(())
}

fn run_sixel_lifecycle_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Sixel Lifecycle")?;
    line(
        out,
        "Drawing the bundled sixel on the primary screen first.",
    )?;
    write!(out, "\x1b[4;4H{sixel}", sixel = SIXEL_SAMPLE)?;
    present_step(out)?;

    line(out, "")?;
    line(
        out,
        "Switching to the alternate screen. Returning should restore the primary-screen image.",
    )?;
    present_step(out)?;
    write!(out, "\x1b[?1049h")?;
    write!(out, "\x1b[2J\x1b[H")?;
    line(
        out,
        "The primary-screen sixel should be hidden while alt-screen content is active.",
    )?;
    present_step(out)?;
    write!(out, "\x1b[?1049l")?;
    present_step(out)?;

    line(out, "")?;
    line(
        out,
        "ED 2 should clear both the visible text and the sixel image.",
    )?;
    present_step(out)?;
    clear_visible_screen(out)?;
    heading(out, "Sixel Lifecycle")?;
    line(
        out,
        "If ED 2 worked correctly, the earlier sixel should now be gone.",
    )?;
    present_step(out)?;

    line(out, "")?;
    line(
        out,
        "Redrawing the image now so RIS can prove it also drops sixels.",
    )?;
    write!(out, "\x1b[7;4H{sixel}", sixel = SIXEL_SAMPLE)?;
    present_step(out)?;
    reset_demo_terminal(out)?;
    heading(out, "Sixel Lifecycle")?;
    line(
        out,
        "RIS completed. The sixel should be gone and the terminal should be back in default state.",
    )?;
    out.flush()?;
    Ok(())
}

fn run_hyperlink_lifecycle_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Hyperlink Lifecycle")?;
    line(
        out,
        "Opening an OSC 8 hyperlink span on the primary screen first.",
    )?;
    write!(out, "\x1b[4;4H\x1b]8;;https://example.com/primary\x07")?;
    write!(out, "primary-screen link")?;
    write!(out, "\x1b]8;;\x07")?;
    present_step(out)?;

    line(out, "")?;
    line(
        out,
        "Switching to the alternate screen. Returning should restore the primary-screen link.",
    )?;
    present_step(out)?;
    write!(out, "\x1b[?1049h")?;
    write!(out, "\x1b[2J\x1b[H")?;
    write!(out, "\x1b]8;;https://example.com/alt\x07")?;
    line(out, "alternate-screen link")?;
    write!(out, "\x1b]8;;\x07")?;
    line(
        out,
        "The primary-screen link should be hidden while the alt-screen link is visible.",
    )?;
    present_step(out)?;
    write!(out, "\x1b[?1049l")?;
    present_step(out)?;

    line(out, "")?;
    line(
        out,
        "EL 2 should clear the line and drop the hyperlink span on it.",
    )?;
    present_step(out)?;
    write!(out, "\x1b[4;1H\x1b[2K")?;
    line(
        out,
        "If EL 2 worked correctly, the earlier primary-screen hyperlink should now be gone.",
    )?;
    present_step(out)?;

    line(out, "")?;
    line(
        out,
        "Redrawing a link now so RIS can prove it also drops hyperlink state.",
    )?;
    write!(out, "\x1b[9;4H\x1b]8;;https://example.com/reset\x07")?;
    write!(out, "reset-test link")?;
    write!(out, "\x1b]8;;\x07")?;
    present_step(out)?;
    reset_demo_terminal(out)?;
    heading(out, "Hyperlink Lifecycle")?;
    line(
        out,
        "RIS completed. The hyperlink should be gone and the terminal should be back in default \
         state.",
    )?;
    out.flush()?;
    Ok(())
}

fn normalized_drcs_script(script: &str) -> String {
    script
        .replace('\u{0090}', "\x1bP")
        .replace('\u{009c}', "\x1b\\")
        .replace('\n', "\r\n")
}

fn run_line_attrs_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "DEC Line Attributes")?;
    line(out, "Single-width line")?;
    write!(out, "Double-width line: half the columns\x1b#6")?;
    write!(out, "\r\nThis line should appear double-height\x1b#3")?;
    write!(out, "\r\nThis line should appear double-height\x1b#4")?;
    write!(out, "\r\nBack to single width\x1b#5")?;
    out.flush()?;
    Ok(())
}

#[test]
fn double_sized_line_samples_fit_an_80_column_terminal() {
    let mut out = Vec::new();
    run_line_attrs_demo(&mut out).unwrap();
    let output = std::str::from_utf8(&out).unwrap();
    for attribute in ["\x1b#6", "\x1b#3", "\x1b#4"] {
        let sample = output
            .split("\r\n")
            .find_map(|line| line.strip_suffix(attribute))
            .unwrap();
        assert!(
            unicode_width::UnicodeWidthStr::width(sample) <= 40,
            "{sample}"
        );
    }
}

fn run_tabs_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Tabs")?;
    line(
        out,
        "Starting from the default 8-column stops, then placing and clearing custom ones.",
    )?;
    line(
        out,
        "Ruler:    1.......2.......3.......4.......5.......6.......7.......8",
    )?;
    write!(out, "\x1b[5;1Hdefault:\tA\tB\tC")?;
    present_step(out)?;

    write!(out, "\x1b[7;1H")?;
    line(
        out,
        "Clearing all tab stops and setting custom stops at columns 12, 20, and 28.",
    )?;
    write!(out, "\x1b[3g")?;
    write!(out, "\x1b[8;12H\x1bH\x1b[8;20H\x1bH\x1b[8;28H\x1bH")?;
    write!(out, "\x1b[8;1Hcustom:\tA\tB\tC")?;
    present_step(out)?;

    write!(out, "\x1b[10;1H")?;
    line(
        out,
        "CHT should advance to the next stop; CBT should move back to the previous one.",
    )?;
    write!(out, "\x1b[11;1Horigin\x1b[1Iafter CHT")?;
    write!(out, "\x1b[12;20H\x1b[1Zafter CBT")?;
    present_step(out)?;

    write!(out, "\x1b[14;1H")?;
    line(
        out,
        "TBC should remove just the current stop first, then all stops.",
    )?;
    write!(out, "\x1b[15;20H\x1b[0g")?;
    write!(out, "\x1b[15;1HTBC(0):\tA\tB\tC")?;
    present_step(out)?;

    write!(out, "\x1b[3g")?;
    write!(out, "\x1b[16;1HTBC(3):\tA\tB\tC")?;
    out.flush()?;
    Ok(())
}

fn run_cursor_margins_edit_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Cursor, Margins & Edit Controls")?;
    line(out, "Setting tab stop at column 12, then using CHT/CBT.")?;
    write!(out, "\x1b[3g\x1b[4;12H\x1bH")?;
    write!(out, "\x1b[4;1Htab:\x1b[1I<- CHT")?;
    write!(out, "\x1b[5;18H\x1b[1Z<- CBT")?;
    present_step(out)?;
    write!(out, "\x1b[7;1H")?;
    line(out, "Testing insert mode and character insert/delete.")?;
    write!(out, "\x1b[8;1Habcdef")?;
    write!(out, "\x1b[8;3H\x1b[4hX\x1b[4l")?;
    write!(out, "\x1b[9;1H123456")?;
    write!(out, "\x1b[9;3H\x1b[2@<<\x1b[2P")?;
    present_step(out)?;
    write!(out, "\x1b[10;1H")?;
    line(
        out,
        "Testing scroll region, origin mode, and left/right margins.",
    )?;
    write!(out, "\x1b[11;23r\x1b[?6h")?;
    write!(out, "\x1b[1;1Horigin-relative top of region")?;
    write!(out, "\x1b[?69h\x1b[10;30s")?;
    write!(out, "\x1b[9;1Hleft/right margin mode active")?;
    write!(out, "\x1b[10;1Hinside margins only")?;
    write!(out, "\x1b[11;1Hline a\r\nline b\r\nline c")?;
    write!(out, "\x1b[11;1H\x1b[1Linserted line")?;
    write!(out, "\x1b[13;1H\x1b[1M")?;
    present_step(out)?;
    write!(out, "\x1b[r\x1b[?6l\x1b[?69l")?;
    out.flush()?;
    Ok(())
}

fn run_erase_protection_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Erase & Protection")?;
    line(
        out,
        "Building rows with mixed protected/unprotected text, then applying erase variants.",
    )?;
    write!(out, "\x1b[4;1Hleft ")?;
    write!(out, "\x1b[1\"qPROTECTED\x1b[0\"q right")?;
    write!(out, "\x1b[5;1Hkeep ")?;
    write!(out, "\x1b[1\"qSAFE\x1b[0\"q erase-me")?;
    write!(out, "\x1b[6;1Hfull-row ")?;
    write!(out, "\x1b[1\"qGUARD\x1b[0\"q tail")?;
    present_step(out)?;

    line(out, "")?;
    line(
        out,
        "Normal EL/ED should erase both protected and unprotected text.",
    )?;
    write!(out, "\x1b[5;1H\x1b[0K")?;
    write!(out, "\x1b[6;1H\x1b[2K")?;
    present_step(out)?;

    line(out, "")?;
    line(
        out,
        "Rebuilding rows, then selective erase should leave only the DECSCA-protected cells \
         behind.",
    )?;
    write!(out, "\x1b[4;1Hleft ")?;
    write!(out, "\x1b[1\"qPROTECTED\x1b[0\"q right")?;
    write!(out, "\x1b[5;1Hkeep ")?;
    write!(out, "\x1b[1\"qSAFE\x1b[0\"q erase-me")?;
    write!(out, "\x1b[6;1Hfull-row ")?;
    write!(out, "\x1b[1\"qGUARD\x1b[0\"q tail")?;
    present_step(out)?;

    write!(out, "\x1b[4;1H\x1b[?2K")?;
    write!(out, "\x1b[5;1H\x1b[?0K")?;
    write!(out, "\x1b[6;1H\x1b[?2K")?;
    write!(out, "\x1b[5;12H\x1b[?1K")?;
    write!(out, "\x1b[5;1H")?;
    out.write_all(b"\x1b[?1J")?;
    out.flush()?;
    Ok(())
}

fn run_mode_matrix_demo(
    out: &mut impl Write,
    read_reply: &mut ReadReplyFn<'_>,
) -> io::Result<()> {
    heading(out, "Mode Matrix")?;
    line(
        out,
        "Querying DECRQM for a representative set of DEC private modes.",
    )?;
    let mode_queries = [
        (1, "DECCKM"),
        (3, "DECCOLM"),
        (6, "DECOM"),
        (7, "DECAWM"),
        (25, "DECTCEM"),
        (42, "DECNRCM"),
        (66, "DECNKM"),
        (69, "DECLRMM"),
        (1004, "Focus"),
        (1049, "Alt Screen"),
        (2004, "Bracketed Paste"),
        (2026, "Sync Update"),
    ];
    for (mode, name) in mode_queries {
        query_and_print(
            out,
            read_reply,
            &format!("  ?{mode} {name}"),
            &Query::private_mode(mode),
            Duration::from_millis(200),
        )?;
    }
    blank(out)?;
    line(
        out,
        "Reply codes: 1=set, 2=reset, 3=permanently set, 4=permanently reset.",
    )?;
    Ok(())
}

fn run_status_cursor_reports_demo(
    out: &mut impl Write,
    read_reply: &mut ReadReplyFn<'_>,
) -> io::Result<()> {
    heading(out, "Status & Cursor Reports")?;
    line(
        out,
        "Positioning the cursor, then querying the main cursor/status-oriented report families.",
    )?;
    write!(out, "\x1b[6;11H")?;
    out.flush()?;
    query_and_print(
        out,
        read_reply,
        "  CPR 6n",
        &Query::CURSOR_POSITION,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        read_reply,
        "  DECXCPR ?6n",
        &Query::EXTENDED_CURSOR_POSITION,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        read_reply,
        "  DECCIR 1$w",
        &Query::CURSOR_INFORMATION,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        read_reply,
        "  DECTABSR 2$w",
        &Query::TAB_STOPS,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        read_reply,
        "  DECRQTSR 1$u",
        &Query::TERMINAL_STATE,
        Duration::from_millis(200),
    )?;
    blank(out)?;
    line(
        out,
        "These replies are printed raw so formatting mistakes are easy to spot.",
    )?;
    Ok(())
}

fn run_scroll_wrap_demo(
    out: &mut impl Write,
    cols: u16,
) -> io::Result<()> {
    heading(out, "Scroll & Wrap")?;
    line(
        out,
        "Filling the screen tail, then using IND / NEL / RI and autowrap transitions.",
    )?;
    write!(out, "\x1b[6;1Hrow 6 seed")?;
    write!(out, "\x1b[7;1Hrow 7 seed")?;
    write!(out, "\x1b[8;1Hrow 8 seed")?;
    present_step(out)?;

    write!(out, "\x1b[4;1HIND moves down without changing columns.")?;
    write!(out, "\x1b[8;5H\x1bDIND")?;
    present_step(out)?;

    write!(out, "\x1b[5;1HNEL moves to the next line at column 1.")?;
    write!(out, "\x1b[9;12H\x1bENEL")?;
    present_step(out)?;

    write!(out, "\x1b[2;1HRI moves up without changing columns.")?;
    write!(out, "\x1b[7;20H\x1bMRI")?;
    present_step(out)?;

    write!(out, "\x1b[11;1H")?;
    line(
        out,
        "Autowrap on: a run at the right edge should continue on the next line.",
    )?;
    let wrap_result = show_autowrap(out, cols);
    let restore_result = out
        .write_all(b"\x1b[?7h\x1b[?7r")
        .and_then(|()| out.flush());
    wrap_result.and(restore_result)?;

    write!(
        out,
        "\x1b[16;1HREP repeats the preceding character: *\x1b[10b"
    )?;
    present_step(out)?;

    write!(out, "\x1b[17;1H")?;
    line(
        out,
        "Now restricting the scroll region and exercising IND/RI inside it.",
    )?;
    let region_result = show_scroll_region(out);
    // Resetting the margins homes the cursor. Put the return prompt below the
    // region.
    let reset_result = out.write_all(b"\x1b[r").and_then(|()| out.flush());
    region_result.and(reset_result)?;
    write!(out, "\x1b[22;1H")
}

fn show_autowrap(
    out: &mut impl Write,
    cols: u16,
) -> io::Result<()> {
    write!(out, "\x1b[?7s\x1b[?7h")?;
    let start_col = cols.saturating_sub(7).max(1);
    write!(out, "\x1b[12;{start_col}HWRAP-ON-ABCDE")?;
    present_step(out)?;

    write!(
        out,
        "\x1b[14;1HAutowrap off: the rightmost cell is overwritten."
    )?;
    write!(out, "\x1b[?7l")?;
    write!(out, "\x1b[15;{start_col}HWRAP-OFF-ABCDE")?;
    present_step(out)
}

#[test]
fn scroll_wrap_positions_the_return_prompt_below_the_scroll_region() {
    let mut out = Vec::new();
    let DemoAction::Sample(render) = plan(DemoId::ScrollWrap).action else {
        panic!("Scroll & Wrap must run as a sample");
    };
    render_sample(
        &mut out,
        render,
        &CapabilityReport::default(),
        (80, 24),
        &mut |_, _| Ok(Vec::new()),
    )
    .unwrap();

    assert!(out.ends_with(
        b"\x1b[r\x1b[22;1H\r\n\r\n\x1b[0mPress any key to return to selftest41.\x1b[0m"
    ));
}

fn show_scroll_region(out: &mut impl Write) -> io::Result<()> {
    write!(out, "\x1b[18;22r")?;
    write!(out, "\x1b[18;1Hregion top")?;
    write!(out, "\x1b[19;1Hregion mid")?;
    write!(out, "\x1b[20;1Hregion low")?;
    write!(out, "\x1b[21;1Hregion bot")?;
    present_step(out)?;

    write!(out, "\x1b[22;12H\x1bDinside region via IND")?;
    present_step(out)?;
    write!(out, "\x1b[18;22H\x1bMinside region via RI")
}

fn run_rectangles_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "VT420 Rectangular Operations")?;
    line(
        out,
        "Building a box with DECERA / DECFRA / DECCRA / DECSERA / DECCARA / DECRARA.",
    )?;
    let rectangles_result = show_rectangles(out);
    let restore_result = out.write_all(b"\x1b[1*x").and_then(|()| out.flush());
    rectangles_result.and(restore_result)?;
    write!(out, "\x1b[5;32;14;57;1$r")?;
    out.flush()
}

fn show_rectangles(out: &mut impl Write) -> io::Result<()> {
    write!(out, "\x1b[2*x")?;
    write!(out, "\x1b#8")?;
    present_step(out)?;
    write!(out, "\x1b[5;5;14;30$z")?;
    write!(out, "\x1b[35;5;5;14;30$x")?;
    present_step(out)?;
    out.write_all(b"\x1b[6;6;13;29${")?;
    write!(out, "\x1b[5;5;14;30;7$r")?;
    write!(out, "\x1b[6;6;13;29;7$t")?;
    present_step(out)?;
    write!(out, "\x1b[5;5;14;30;1;5;32;1$v")
}

fn run_alt_screen_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Primary vs Alternate Screen")?;
    line(
        out,
        "This text is on the primary screen before entering ?1049.",
    )?;
    write!(out, "\x1b7")?;
    write!(out, "\r\nSwitching to alternate screen now...\r\n")?;
    present_step(out)?;
    write!(out, "\x1b[?1049h")?;
    write!(out, "\x1b[2J\x1b[H")?;
    line(
        out,
        "Alternate screen content should replace the primary surface.",
    )?;
    line(out, "Returning to primary should restore the earlier text.")?;
    present_step(out)?;
    write!(out, "\r\n\x1b[?1049l")?;
    write!(out, "\r\nBack on the primary screen after 1049l.")?;
    write!(
        out,
        "\r\n\x1b[?1048h\x1b[?47h\x1b[HAlternate marker\x1b[?47l"
    )?;
    write!(
        out,
        "\x1b[?47h\x1b[3;1HMode 47 should keep the marker above."
    )?;
    present_step(out)?;
    write!(
        out,
        "\x1b[?1047l\x1b[?47h\x1b[3;1HMode 1047 should have cleared it."
    )?;
    present_step(out)?;
    write!(out, "\x1b[?47l\x1b[?1048lCursor restored with 1048.")?;
    out.flush()?;
    Ok(())
}

fn run_osc_shell_demo(
    out: &mut impl Write,
    read_reply: &mut ReadReplyFn<'_>,
) -> io::Result<()> {
    heading(out, "OSC & Shell Integration")?;
    line(
        out,
        "Setting title via OSC 0 / OSC 2, then opening a hyperlink span.",
    )?;
    write!(out, "\x1b]0;selftest41 osc title\x07")?;
    write!(out, "\x1b]2;selftest41 osc icon+title\x07")?;
    write!(out, "\x1b]7;file://localhost/tmp/selftest41/demo\x07")?;
    write!(out, "\x1b]8;;https://vt100.net/\x07")?;
    line(out, "Clickable OSC 8 hyperlink to vt100.net")?;
    write!(out, "\x1b]8;;\x07")?;
    blank(out)?;
    line(
        out,
        "Waiting for clipboard readback. If asked, approve or deny access.",
    )?;
    line(
        out,
        "Press Ctrl+C to cancel once the permission dialog is closed.",
    )?;
    query_and_print(
        out,
        read_reply,
        "  OSC 52 ?",
        &Query::CLIPBOARD,
        CLIPBOARD_REPLY_TIMEOUT,
    )?;
    Ok(())
}

fn run_vt525_color_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "VT525 Color Controls")?;
    line(
        out,
        "Assign normal text to white-on-black and load a dim blue cloud color.",
    )?;
    write!(out, "\x1b[1;7;0,|")?;
    write!(out, "\x1bP2$p0;2;12;12;12/4;2;33;33;44/7;2;90;90;90\x1b\\")?;
    line(out, "Normal text under DECAC.")?;
    out.write_all(b"\x1b[1;4;0,}")?;
    out.write_all(b"\x1b[1){")?;
    line(out, "\x1b[1mAlternate-color bold text\x1b[0m")?;
    out.write_all(b"\x1b[?114h")?;
    out.write_all(b"\x1b[4;2;1,}")?;
    line(out, "\x1b[4mAlternate-color underline text\x1b[0m")?;
    write!(out, "\x1b[?115l\x1b[?116h\x1b[?117h")?;
    line(
        out,
        "DECATCUM/DECATCBM/DECBBSM/DECECM toggled for this row.",
    )?;
    Ok(())
}

fn run_status_line_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Status Line")?;
    line(out, "Switching to indicator line first.")?;
    write!(out, "\x1b[1$~")?;
    line(
        out,
        "The bottom row should now be emulator-owned indicator content.",
    )?;
    present_step(out)?;
    blank(out)?;
    line(
        out,
        "Switching to host-writable status line and routing output there.",
    )?;
    write!(out, "\x1b[2$~")?;
    out.write_all(b"\x1b[1$}STATUS > selftest41 > host-writable demo")?;
    out.write_all(b"\x1b[0$}")?;
    line(
        out,
        "Main display remains separate from the bottom status row.",
    )?;
    Ok(())
}

fn run_macro_demo(
    out: &mut impl Write,
    capabilities: &CapabilityReport,
) -> io::Result<()> {
    heading(out, "VT420 Macros")?;
    if !capabilities.features.contains(&32) {
        line(out, "Macros are not currently advertised in DA1.")?;
        line(
            out,
            "This usually means the terminal denied DECDMAC/DECINVM for the current program.",
        )?;
        return Ok(());
    }
    line(
        out,
        "Defining macro 1 to print a short status line, then invoking it.",
    )?;
    write!(out, "\x1bP1;0;0!zMacro path: DECDMAC works here.\x1b\\")?;
    write!(out, "\x1b[1*z")?;
    Ok(())
}

fn run_page_demo(
    out: &mut impl Write,
    rows: u16,
    read_reply: &mut ReadReplyFn<'_>,
) -> io::Result<()> {
    heading(out, "VT420 Page Memory & Geometry")?;
    if rows > 72 {
        return line(
            out,
            "This demo needs a window with 72 rows or fewer to fit two pages. Resize and try \
             again.",
        );
    }
    line(
        out,
        "Creating page memory, writing to page 2, then copying back to page 1.",
    )?;
    let page_text = "This text is on page 2.";
    write!(out, "\x1b[2 P\x1b[72t\x1b[6;1H{page_text}")?;
    present_step(out)?;
    write!(out, "\x1b[1 P\x1b[8;1HBack on page 1.")?;
    present_step(out)?;
    write!(out, "\x1b[6;1;6;{};2;10;1;1$v", page_text.len())?;
    blank(out)?;
    query_and_print(
        out,
        read_reply,
        "  DECXCPR",
        &Query::EXTENDED_CURSOR_POSITION,
        Duration::from_millis(200),
    )?;
    Ok(())
}

#[test]
fn page_memory_demo_copies_the_full_message() {
    let mut out = Vec::new();
    run_page_demo(&mut out, 72, &mut |_, _| Ok(Vec::new())).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("\x1b[6;1HThis text is on page 2."));
    assert!(out.contains("\x1b[6;1;6;23;2;10;1;1$v"));
}

#[test]
fn page_memory_demo_explains_the_height_limit_before_selecting_pages() {
    let mut out = Vec::new();
    run_page_demo(&mut out, 73, &mut |_, _| panic!("demo should skip queries")).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("72 rows or fewer"));
    assert!(!out.contains("\x1b[2 P"));
}

fn run_vt52_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "VT52 / Conformance")?;
    line(
        out,
        "Entering VT52 mode, drawing one line, then returning to ANSI and 8-bit C1.",
    )?;
    write!(out, "\x1b[?2l")?;
    write!(out, "\x1bHVT52 home\x1bJ\x1bY#$cursor addr\x1bK")?;
    write!(out, "\x1bB\x1bA\x1bC\x1bD\x1bI\x1bFqqqq\x1bG")?;
    let pause = present_step(out);
    out.write_all(b"\x1b<")?;
    pause?;
    write!(out, "\r\n\x1b[61\"p\x1b[62;1\"p\x1b F\x1b[64;2\"p\x1b G")?;
    line(
        out,
        "Returned to ANSI level 4 with 8-bit C1 negotiation selected.",
    )?;
    Ok(())
}
#[cfg(unix)]
pub(crate) const INPUT_CAPTURE_KIND: &str = "raw bytes";
#[cfg(not(unix))]
pub(crate) const INPUT_CAPTURE_KIND: &str = "decoded input events";
