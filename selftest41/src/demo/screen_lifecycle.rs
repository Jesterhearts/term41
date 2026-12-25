use std::io::Write;
use std::io::{
    self,
};

use demos41::SIXEL_SAMPLE;
use demos41::heading;
use demos41::line;

#[cfg(test)]
use super::DemoAction;
#[cfg(test)]
use super::DemoId;
#[cfg(test)]
use super::clear_screen;
use super::clear_visible_screen;
#[cfg(test)]
use super::finish_sample;
#[cfg(test)]
use super::plan;
use super::present_step;
use super::reset_demo_terminal;

pub(super) fn run_sixel_lifecycle_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_hyperlink_lifecycle_demo(out: &mut impl Write) -> io::Result<()> {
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

pub(super) fn run_scroll_wrap_demo(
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
    let DemoAction::Sample = plan(DemoId::ScrollWrap).action else {
        panic!("Scroll & Wrap must run as a sample");
    };
    clear_screen(&mut out).unwrap();
    run_scroll_wrap_demo(&mut out, 80).unwrap();
    finish_sample(&mut out).unwrap();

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

pub(super) fn run_alt_screen_demo(out: &mut impl Write) -> io::Result<()> {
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
