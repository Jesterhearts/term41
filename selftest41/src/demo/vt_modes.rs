use std::io::Write;
use std::io::{
    self,
};

use demos41::heading;
use demos41::line;

use super::blank;
use super::present_step;
use crate::capabilities::CapabilityReport;

const DRCS_SAMPLE_SCRIPT: &str = include_str!("../../resources/icon.drcs");

pub(super) fn run_charset_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_drcs_demo(out: &mut impl Write) -> io::Result<()> {
    heading(out, "DRCS Soft Characters")?;
    write!(out, "{}", normalized_drcs_script(DRCS_SAMPLE_SCRIPT))?;
    Ok(())
}

fn normalized_drcs_script(script: &str) -> String {
    script
        .replace('\u{0090}', "\x1bP")
        .replace('\u{009c}', "\x1b\\")
        .replace('\n', "\r\n")
}

pub(super) fn run_line_attrs_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_tabs_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_cursor_margins_edit_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_erase_protection_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_rectangles_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_vt525_color_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_status_line_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_macro_demo(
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

pub(super) fn run_vt52_demo(out: &mut impl Write) -> io::Result<()> {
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
