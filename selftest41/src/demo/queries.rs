use std::io::Write;
use std::io::{
    self,
};
use std::time::Duration;

use demos41::heading;
use demos41::line;

use super::CLIPBOARD_REPLY_TIMEOUT;
#[cfg(test)]
use super::DemoAction;
#[cfg(test)]
use super::DemoId;
use super::blank;
use super::clear_screen;
#[cfg(test)]
use super::plan;
use super::present_step;
#[cfg(all(test, unix))]
use super::render_sample;
use super::write_reset;
use crate::capabilities::CapabilityReport;
use crate::terminal_io::Input;
use crate::terminal_io::Query;

fn query_and_print(
    out: &mut impl Write,
    input: &mut Input,
    label: &str,
    query: &Query,
    timeout: Duration,
) -> io::Result<()> {
    query.send(out)?;
    print_query_reply(out, label, query.read(input, timeout))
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

pub(super) fn run_identity_demo(
    out: &mut impl Write,
    capabilities: &CapabilityReport,
    input: &mut Input,
) -> io::Result<()> {
    write_identity_intro(out, capabilities)?;
    for (label, query) in identity_queries() {
        send_identity_query(out, &query)?;
        let reply = query.read(input, Duration::from_millis(200));
        print_identity_reply(out, label, &query, reply)?;
    }
    Ok(())
}

fn write_identity_intro(
    out: &mut impl Write,
    capabilities: &CapabilityReport,
) -> io::Result<()> {
    heading(out, "Identity & Queries")?;
    if let Some(raw) = &capabilities.raw_reply {
        line(out, &format!("Captured DA1 reply: {}", raw.escape_ascii()))?;
    } else {
        line(out, "No startup DA1 reply captured.")?;
    }
    blank(out)?;
    line(out, "Live query round-trip:")
}

fn identity_queries() -> [(&'static str, Query); 8] {
    [
        ("  DA1", Query::DA1),
        ("  DSR 5n", Query::DEVICE_STATUS),
        ("  CPR 6n", Query::CURSOR_POSITION),
        ("  DECRQM ?6", Query::private_mode(6)),
        ("  DECRQSS DECSCL", Query::CONFORMANCE_LEVEL),
        ("  DECRQPSR DECCIR", Query::CURSOR_INFORMATION),
        ("  DECRQTSR", Query::TERMINAL_STATE),
        ("  DECCTR RGB", Query::RGB_COLOR_TABLE),
    ]
}

fn send_identity_query(
    out: &mut impl Write,
    query: &Query,
) -> io::Result<()> {
    if query.request() == Query::CURSOR_POSITION.request() {
        write!(out, "\x1b7\x1b[6;11H")?;
    }
    query.send(out)
}

fn print_identity_reply(
    out: &mut impl Write,
    label: &str,
    query: &Query,
    reply: io::Result<Vec<u8>>,
) -> io::Result<()> {
    if query.request() == Query::CURSOR_POSITION.request() {
        out.write_all(b"\x1b8")?;
    }
    if query.request() == Query::RGB_COLOR_TABLE.request()
        && let Ok(bytes) = &reply
        && !bytes.is_empty()
    {
        return line(out, &format!("{label}: {}", summarize_color_table(bytes)));
    }
    print_query_reply(out, label, reply)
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
        let color_reply = [start, b"2$s", table.as_bytes(), end].concat();
        let capabilities = crate::capabilities::parse_da1_reply(b"\x1b[?65;4;7c").unwrap();
        let DemoAction::Sample = plan(DemoId::Identity).action else {
            panic!("Identity & Queries must run as a sample");
        };
        let replies = [
            (&b"\x1b[c"[..], &b"\x1b[?65;4;7c"[..]),
            (b"\x1b[5n", b"\x1b[0n"),
            (b"\x1b[6n", b"\x1b[6;11R"),
            (b"\x1b[2;2$u", color_reply.as_slice()),
        ];
        let output = String::from_utf8(identity_demo_transcript(&capabilities, &replies)).unwrap();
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

#[cfg(all(test, unix))]
fn identity_demo_transcript(
    capabilities: &CapabilityReport,
    replies: &[(&[u8], &[u8])],
) -> Vec<u8> {
    use std::collections::VecDeque;
    use std::os::unix::net::UnixStream;

    struct Terminal<'a> {
        input: UnixStream,
        output: Vec<u8>,
        replies: VecDeque<(&'a [u8], &'a [u8])>,
    }

    impl Write for Terminal<'_> {
        fn write(
            &mut self,
            bytes: &[u8],
        ) -> io::Result<usize> {
            self.output.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            if let Some(&(request, reply)) = self.replies.front()
                && self.output.ends_with(request)
            {
                self.input.write_all(reply)?;
                self.replies.pop_front();
            }
            Ok(())
        }
    }

    let (terminal, mut input) = crate::terminal_io::test_terminal_input();
    let mut terminal = Terminal {
        input: terminal,
        output: Vec::new(),
        replies: replies.iter().copied().collect(),
    };
    render_sample(
        &mut terminal,
        DemoId::Identity,
        capabilities,
        (80, 24),
        &mut input,
    )
    .unwrap();
    assert!(terminal.replies.is_empty());
    terminal.output
}

#[cfg(all(test, not(unix)))]
fn identity_demo_transcript(
    capabilities: &CapabilityReport,
    replies: &[(&[u8], &[u8])],
) -> Vec<u8> {
    let mut out = Vec::new();
    clear_screen(&mut out).unwrap();
    write_identity_intro(&mut out, capabilities).unwrap();
    for (label, query) in identity_queries() {
        send_identity_query(&mut out, &query).unwrap();
        let reply = replies
            .iter()
            .find(|(request, _)| *request == query.request())
            .map_or_else(Vec::new, |(_, reply)| reply.to_vec());
        print_identity_reply(&mut out, label, &query, Ok(reply)).unwrap();
    }
    super::finish_sample(&mut out).unwrap();
    out
}

pub(super) fn run_reset_reports_demo(
    out: &mut impl Write,
    input: &mut Input,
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
    let reply = query.read(input, Duration::from_millis(200));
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

pub(super) fn run_mode_matrix_demo(
    out: &mut impl Write,
    input: &mut Input,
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
            input,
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

pub(super) fn run_status_cursor_reports_demo(
    out: &mut impl Write,
    input: &mut Input,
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
        input,
        "  CPR 6n",
        &Query::CURSOR_POSITION,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        input,
        "  DECXCPR ?6n",
        &Query::EXTENDED_CURSOR_POSITION,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        input,
        "  DECCIR 1$w",
        &Query::CURSOR_INFORMATION,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        input,
        "  DECTABSR 2$w",
        &Query::TAB_STOPS,
        Duration::from_millis(200),
    )?;
    query_and_print(
        out,
        input,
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

pub(super) fn run_osc_shell_demo(
    out: &mut impl Write,
    input: &mut Input,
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
        input,
        "  OSC 52 ?",
        &Query::CLIPBOARD,
        CLIPBOARD_REPLY_TIMEOUT,
    )?;
    Ok(())
}

pub(super) fn run_page_demo(
    out: &mut impl Write,
    rows: u16,
    input: &mut Input,
) -> io::Result<()> {
    if write_page_copy(out, rows)? {
        query_and_print(
            out,
            input,
            "  DECXCPR",
            &Query::EXTENDED_CURSOR_POSITION,
            Duration::from_millis(200),
        )?;
    }
    Ok(())
}

fn write_page_copy(
    out: &mut impl Write,
    rows: u16,
) -> io::Result<bool> {
    heading(out, "VT420 Page Memory & Geometry")?;
    if rows > 72 {
        line(
            out,
            "This demo needs a window with 72 rows or fewer to fit two pages. Resize and try \
             again.",
        )?;
        return Ok(false);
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
    Ok(true)
}

#[test]
fn page_memory_demo_copies_the_full_message() {
    let mut out = Vec::new();
    assert!(write_page_copy(&mut out, 72).unwrap());
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("\x1b[6;1HThis text is on page 2."));
    assert!(out.contains("\x1b[6;1;6;23;2;10;1;1$v"));
}

#[test]
fn page_memory_demo_explains_the_height_limit_before_selecting_pages() {
    let mut out = Vec::new();
    assert!(!write_page_copy(&mut out, 73).unwrap());
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("72 rows or fewer"));
    assert!(!out.contains("\x1b[2 P"));
}
