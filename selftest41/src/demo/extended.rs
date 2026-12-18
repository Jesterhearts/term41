use std::io;
use std::io::Write;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use super::Demo;
use super::DemoId;
use super::heading;
use super::line;
use super::present_step;
use super::termination;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveId {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Live {
    pub id: LiveId,
    pub setup: &'static str,
    pub restore: &'static str,
    pub disposable: bool,
}

impl Live {
    #[cfg(unix)]
    pub fn utf8_mouse(self) -> bool {
        self.id == LiveId::MouseUtf8
    }
}

pub(super) fn catalog() -> Vec<Demo> {
    let sample = |id, title, summary, detail| Demo {
        id,
        title,
        summary,
        detail,
    };
    let live = |id, title, summary, detail, setup, restore| {
        sample(
            DemoId::Live(Live {
                id,
                setup,
                restore,
                disposable: false,
            }),
            title,
            summary,
            detail,
        )
    };
    let mouse = |id, title, summary, setup, restore| {
        live(
            id,
            title,
            summary,
            "Click, drag and scroll. Compare the button and position fields.",
            setup,
            restore,
        )
    };
    vec![
        live(
            LiveId::ApplicationKeys,
            "Application Keys",
            "DECCKM, DECKPAM, alternate scroll and auto-repeat.",
            "Try arrows, the numeric keypad and the wheel. Hold a key to test repeat.",
            "\x1b[?1;8;66;1007s\x1b[?1;8;1007h\x1b=",
            "\x1b>\x1b[?1;8;66;1007r",
        ),
        sample(
            DemoId::ClipboardWrite,
            "Clipboard Write",
            "OSC 52 replaces clipboard text with selftest41 if allowed.",
            "Run only if you want to replace the clipboard. Verify with Paste & Focus.",
        ),
        live(
            LiveId::ColorQueries,
            "Color Queries",
            "OSC 4, 10, 11, 12, 21 and CSI # R.",
            "Look for palette index 1, text, background, cursor, Kitty colors and stack depth.",
            "\x1b]4;1;?\x07\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07\x1b]21;foreground=?;\
             selection_background=?;visual_bell=?\x07\x1b[#R",
            "",
        ),
        sample(
            DemoId::Grid,
            "DEC Columns & Cursor",
            "Alignment, cursor styles, column edits, scrolling and state restore.",
            "Watch the cursor and grid, then check the restored cursor and tab positions.",
        ),
        sample(
            DemoId::Geometry,
            "DEC Resize & Pages",
            "Requests 36 rows, 132 and 80 columns, and switches pages.",
            "Host resize needs permission. The window may stay resized.",
        ),
        sample(
            DemoId::Live(Live {
                id: LiveId::DecUserKeys,
                disposable: true,
                setup: concat!(
                    "\x1bP1;1|17/55444B\x1b\\\x1b[1;3*}\x1b[1;2+r\x1b[1;2+q",
                    "\x1b[?25n\x1bP$q*}\x1b\\\x1bP$q+r\x1b\\\x1bP$q+q\x1b\\"
                ),
                restore: "\x1bc",
            }),
            "DEC User Keys",
            "DECUDK, local functions, modifier reports and lock status.",
            "Needs UDK permission. Shift+F6 should send UDK, F1 should be silent. Try left Shift.",
        ),
        live(
            LiveId::ExtendedReports,
            "Extended Reports",
            "DA2/3, XTVERSION, XTGETTCAP, iTerm2 and VT52 identity.",
            "Expect device IDs, version, hex TN/colors/kf1, capabilities, cell size and VT52 ID.",
            concat!(
                "\x1b[>c\x1b[=c\x1b[>q\x1bP+q544E;636F6C6F7273;6B6631\x1b\\",
                "\x1b]1337;Capabilities\x07\x1b]1337;ReportCellSize\x07\x1b[?2l\x1bZ\x1b<"
            ),
            "",
        ),
        sample(
            DemoId::InlineImages,
            "Inline Images",
            "iTerm2 single and multipart inline PNG.",
            "Compare the two four-color tiles. Both use embedded pixels.",
        ),
        sample(
            DemoId::Media,
            "Inline Media",
            "JPEG, GIF, MP4, MOV, WebM, MKV and AVI.",
            "Hover for names. JPEG stays red. The other tiles need an oxideav build.",
        ),
        sample(
            DemoId::Animation,
            "Kitty Animation",
            "Frame upload, edit, composition, selection, deletion and playback.",
            "Watch the tile change color, then cycle through a limited number of loops.",
        ),
        sample(
            DemoId::Graphics,
            "Kitty Graphics",
            "Chunked RGB, RGBA, PNG, placements and Unicode placeholders.",
            "Compare direct images, relative placement, offsets, layering and deletion.",
        ),
        live(
            LiveId::KittyKeyboard,
            "Kitty Keyboard",
            "Keyboard stack, flags, alternate keys, events and text.",
            "Expect ?31u. Hold a letter, try Shift, then commit IME text. Use plain q to exit.",
            "\x1b[>1u\x1b[=30;2u\x1b[?u",
            "\x1b[<u",
        ),
        mouse(
            LiveId::MouseLegacy,
            "Mouse: Legacy",
            "Normal tracking, fixed byte coordinates.",
            "\x1b[?1000h",
            "\x1b[?1000l",
        ),
        mouse(
            LiveId::MousePixels,
            "Mouse: Pixels",
            "SGR pixel coordinates with drag tracking.",
            "\x1b[?1002;1016h",
            "\x1b[?1002;1016l",
        ),
        mouse(
            LiveId::MouseUrxvt,
            "Mouse: URXVT",
            "Decimal coordinates without the SGR prefix.",
            "\x1b[?1002;1015h",
            "\x1b[?1002;1015l",
        ),
        mouse(
            LiveId::MouseUtf8,
            "Mouse: UTF-8",
            "Extended coordinates. Try columns past 95.",
            "\x1b[?1002;1005h",
            "\x1b[?1002;1005l",
        ),
        mouse(
            LiveId::MouseX10,
            "Mouse: X10",
            "Press-only tracking. Releases should be silent.",
            "\x1b[?9h",
            "\x1b[?9l",
        ),
        sample(
            DemoId::Progress,
            "Progress & Status",
            "OSC 9;4 and OSC 7501 tab states.",
            "Watch the tab header and hover over it to see the status message.",
        ),
        sample(
            DemoId::Colors,
            "Runtime Colors",
            "Kitty and xterm palette updates, opacity, bell and shared stack.",
            "Watch the palette change twice and return to its starting colors.",
        ),
        sample(
            DemoId::ShellMarks,
            "Shell Marks",
            "OSC 133 and 633 prompts, title stack and iTerm2 metadata.",
            "Check prompt navigation and session metadata for two simulated commands.",
        ),
        live(
            LiveId::StateQueries,
            "State Queries",
            "ANSI modes, DEC presentation, supplemental set and program status.",
            "Expect IRM, LNM, shape, SGR, margins, page and display sizes, UPSS and OSC 7501.",
            concat!(
                "\x1b[4$p\x1b[20$p\x1bP$q q\x1b\\\x1bP$qm\x1b\\\x1bP$qr\x1b\\",
                "\x1bP$qs\x1b\\\x1bP$qt\x1b\\\x1bP$q*|\x1b\\\x1bP$q$|\x1b\\\x1b[&u\x1b]7501;?\x07"
            ),
            "",
        ),
        sample(
            DemoId::Sync,
            "Synchronized Output",
            "DECSET 2026 redraw batching.",
            "Only the completed line should appear during the synchronized update.",
        ),
        sample(
            DemoId::TextSizing,
            "Text Size & Graphemes",
            "OSC 66 scaling and DECSET 2027 Unicode clusters.",
            "Compare widths, alignment, combining marks, emoji and box drawing.",
        ),
        live(
            LiveId::WindowReports,
            "Window Reports",
            "Size, cell pixels, resize, visibility and light/dark mode.",
            "Resize, switch tabs or change theme. Look for 48t, ?999 and ?997 reports.",
            "\x1b[14t\x1b[16t\x1b[18t\x1b[?996n\x1b[?998n\x1b[?2031;2033;2048s\x1b[?2031;2033;\
             2048h",
            "\x1b[?2031;2033;2048l\x1b[?2031;2033;2048r",
        ),
    ]
}

pub(super) fn text(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Grapheme boundaries and text sizing")?;
    let sample = concat!(
        "|e\u{301}|\u{754c}|\u{1f1fa}\u{1f1f8}|",
        "\u{1f469}\u{200d}\u{1f4bb}|\u{03a9}|\u{2500}\u{2588}|"
    );
    write!(
        out,
        "\x1b[?2027s\x1b[?2027lOff: {sample}\r\n\x1b[?2027hOn:  {sample}\r\n\x1b[?2027r"
    )?;
    line(
        out,
        "The last two drawing characters should each occupy one cell.",
    )?;
    line(out, "\r\nWidth four: |1234|")?;
    line(out, "            |\x1b]66;w=4;X\x07|")?;
    write!(
        out,
        "\x1b[10;1HDouble: \x1b]66;s=2;ABC\x07\x1b[13;1HAligned: \
         \x1b]66;s=3:w=2:n=1:d=3:v=2:h=1;ABC\x07\x1b[16;1H"
    )
}

// The PNG and compressed RGB samples encode the same 2x2 red/green/blue/yellow
// tile.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFElEQVR4nGP4z8DAAMIM////\
                   ZwAAHu8E/KPItPcAAAAASUVORK5CYII=";

pub(super) fn inline_images(out: &mut impl Write) -> io::Result<()> {
    heading(out, "iTerm2: single and multipart tiles should match")?;
    let (first, last) = PNG.split_at(48);
    write!(
        out,
        "\x1b[4;2H\x1b]1337;File=inline=1;width=12;height=6:{PNG}\x07\x1b[4;18H\x1b]1337;\
         MultipartFile=inline=1;width=12;height=6\x07\x1b]1337;FilePart={first}\x07\x1b]1337;\
         FilePart={last}\x07\x1b]1337;FileEnd\x07\x1b[11;1H"
    )
}

// 32x32 solid red, green and blue frames at 3 fps. JPEG uses the first frame.
const MEDIA: &[(&str, &[u8])] = &[
    ("jpg", include_bytes!("../../resources/rgb.jpg")),
    ("gif", include_bytes!("../../resources/rgb.gif")),
    ("mp4", include_bytes!("../../resources/rgb.mp4")),
    ("mov", include_bytes!("../../resources/rgb.mov")),
    ("webm", include_bytes!("../../resources/rgb.webm")),
    ("mkv", include_bytes!("../../resources/rgb.mkv")),
    ("avi", include_bytes!("../../resources/rgb.avi")),
];

pub(super) fn media(out: &mut impl Write) -> io::Result<()> {
    heading(
        out,
        "JPEG stays red. With oxideav, the rest play red, green, blue.",
    )?;
    for (index, (ext, data)) in MEDIA.iter().enumerate() {
        let col = 1 + index * 10;
        let name = BASE64.encode(format!("rgb.{ext}"));
        let payload = BASE64.encode(data);
        write!(out, "\x1b[4;{col}H{ext}\x1b[5;{col}H")?;
        write!(
            out,
            "\x1b]1337;File=inline=1;name={name};width=8;height=4:{payload}\x07"
        )?;
    }
    write!(out, "\x1b[10;1HHover over each tile to see its name.")
}

pub(super) fn graphics(out: &mut impl Write) -> io::Result<()> {
    heading(
        out,
        "Kitty: RGB and PNG tiles, green overlay and placeholder",
    )?;
    write!(
        out,
        "\x1b_Ga=t,f=24,s=2,v=2,o=z,i=41,m=1,q=2;eJz7z8DA\x1b\\"
    )?;
    write!(out, "\x1b_Gm=0,q=2;8B+E//9nAAAc7wT8\x1b\\")?;
    write!(out, "\x1b[4;2H\x1b_Ga=p,i=41,p=1,c=12,r=6,C=1,q=2\x1b\\")?;
    write!(
        out,
        "\x1b[4;18H\x1b_Ga=T,I=42,f=100,c=12,r=6,C=1,q=2;{PNG}\x1b\\"
    )?;
    write!(
        out,
        "\x1b_Ga=T,i=43,f=32,s=1,v=1,p=2,P=41,Q=1,H=4,V=2,X=1,Y=1,z=2,c=3,r=2,q=2;AP8A/w==\x1b\\"
    )?;
    write!(out, "\x1b_Ga=p,i=41,p=3,U=1,c=1,r=1,q=2\x1b\\")?;
    write!(
        out,
        "\x1b[4;34H\x1b[38;5;41;58;5;3m\u{10eeee}\u{305}\u{305}\x1b[0m"
    )?;
    write!(out, "\x1b[11;1HWatch the green overlay disappear.")?;
    present_step(out)?;
    write!(
        out,
        "\x1b_Ga=d,d=I,i=43,q=2\x1b\\\r\nThe tiles and placeholder should remain."
    )
}

pub(super) fn animation(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Kitty: red, blue, then timed red/blue playback")?;
    write!(
        out,
        "\x1b[4;2H\x1b_Ga=T,i=44,f=32,s=1,v=1,c=10,r=5,C=1,q=2;/wAA/w==\x1b\\\x1b_Ga=f,i=44,s=1,\
         v=1,z=400,q=2;AP8A/w==\x1b\\\x1b_Ga=f,i=44,r=2,s=1,v=1,q=2;AAD//w==\x1b\\\x1b_Ga=f,i=44,\
         s=1,v=1,q=2;AP8A/w==\x1b\\\x1b_Ga=c,i=44,r=2,c=3,w=1,h=1,q=2\x1b\\"
    )?;
    present_step(out)?;
    write!(out, "\x1b_Ga=a,i=44,c=3,q=2\x1b\\")?;
    present_step(out)?;
    write!(
        out,
        "\x1b_Ga=a,i=44,c=1,q=2\x1b\\\x1b_Ga=d,d=f,i=44,r=3,q=2\x1b\\\x1b_Ga=a,i=44,r=1,z=400,s=2,\
         q=2\x1b\\\x1b_Ga=a,i=44,s=3,v=6,q=2\x1b\\\x1b[10;1H"
    )
}

pub(super) fn colors(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Palette stack: cyan, orange, cyan, original")?;
    write!(
        out,
        "\x1b[#P\x1b]4;1;#00ffff\x07\x1b]10;#ffffff\x07\x1b]11;#102030\x07"
    )?;
    write!(
        out,
        "\x1b]12;#00ffff\x07\x1b[?25h\x1b[31mIndex one\x1b[0m  \x1b[41m Background \x1b[0m"
    )?;
    present_step(out)?;
    write!(
        out,
        "\x1b]30001\x07\x1b]21;1=orange;cursor=orange;selection_background=blue;visual_bell=red@0.\
         5;transparent_background_color1=#ffa500@0.5\x07"
    )?;
    // Ring the bell after the OSC terminator so the new bell color is visible.
    out.write_all(b"\x07")?;
    present_step(out)?;
    write!(out, "\x1b[#Q")?;
    present_step(out)?;
    // Exercise the xterm resets before restoring any pre-existing overrides.
    write!(
        out,
        "\x1b]104;1\x07\x1b]110\x07\x1b]111\x07\x1b]112\x07\x1b]30101\x07"
    )
}

pub(super) fn progress(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Watch the tab header")?;
    for (label, report) in [
        ("25%", "9;4;1;25"),
        ("Paused", "9;4;4;25"),
        ("Busy", "9;4;3"),
        (
            "Working",
            "7501;state=working:id=selftest:progress=75:msg=VGVzdA",
        ),
        ("Blocked", "7501;state=blocked:id=selftest"),
        ("Error", "7501;state=error:id=selftest"),
        ("Done", "7501;state=done:id=selftest"),
    ] {
        write!(out, "\x1b]{report}\x07{label}\r\n")?;
        present_step(out)?;
    }
    Ok(())
}

pub(super) fn shell_marks(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Two marked prompts: success and failure")?;
    write!(out, "\x1b[22;0t\x1b]2;selftest41 prompts\x07")?;
    write!(
        out,
        "\x1b]1337;CurrentDir=/selftest41\x07\x1b]1337;SetUserVar=selftest41=VGVzdA==\x07"
    )?;
    for (osc, status) in [(133, 0), (633, 1)] {
        write!(out, "\x1b]{osc};A\x07$ \x1b]{osc};B\x07demo-{osc}\r\n")?;
        if osc == 633 {
            write!(out, "\x1b]633;P;Cwd=/selftest41\x07\x1b]633;E;demo-633\x07")?;
        }
        write!(
            out,
            "\x1b]{osc};C\x07output from {osc}\r\n\x1b]{osc};D;{status}\x07"
        )?;
    }
    line(
        out,
        "Look for the title 'selftest41 prompts' and user variable selftest41=Test.",
    )
}

pub(super) fn clipboard_write(out: &mut impl Write) -> io::Result<()> {
    heading(out, "OSC 52 clipboard write")?;
    line(
        out,
        "If allowed, paste in Paste & Focus to check for the text selftest41.",
    )?;
    write!(out, "\x1b]52;c;c2VsZnRlc3Q0MQ==\x07")
}

pub(super) fn grid(out: &mut impl Write) -> io::Result<()> {
    write!(out, "\x1b#8")?;
    present_step(out)?;
    write!(out, "\x1b[2J\x1b[H\x1b[?25h\x1b[?12h")?;
    for (style, name) in [(1, "Blinking block"), (4, "Underline"), (6, "Bar")] {
        write!(out, "\x1b[{style} q{name}: ")?;
        present_step(out)?;
        line(out, "")?;
    }
    line(out, "In reverse video, look for ABC starting in column 3.")?;
    write!(
        out,
        "\x1b[?12l\x1b[?5h\x1b[5;8r\x1b[6;1HxxABCxx\x1b[6G\x1b[2X"
    )?;
    write!(out, "\x1b[1G\x1b[2'~\x1b[2'}}\x1b[2 @\x1b[2 A\x1b[S\x1b[T")?;
    present_step(out)?;
    write!(
        out,
        "\x1b[?5l\x1b[r\x1b[!p\x1b[9;1HRestoring tab stops 1, 5 and 9:\r\n"
    )?;
    write!(out, "\x1bP2$t1/5/9\x1b\\1\t5\t9")?;
    write!(out, "\x1bP1$p\x1b)B\x1b(B\x1b\\\x1bP1!uA\x1b\\")?;
    write!(
        out,
        "\x1bP1$t12;5;1;@;@;@;0;2;@;BB%5%5\x1b\\X at row 12, column 5"
    )?;
    write!(
        out,
        "\x1b[20h\nNewline mode starts here at column 1.\x1b[20l"
    )?;
    // Each pair of opposing moves should return to the next letter.
    write!(out, "\x1b[15;1fA\x1b[2B\x1b[2AB\x1b[2C\x1b[2DC\x1b6\x1b9D")?;
    write!(
        out,
        "\x1b[s\x1b[2E\x1b[1F\x1b[uE\x1b[1e\x1b[15d\x1b[5`\x1b[1aF"
    )?;
    write!(out, "\r\nCursor motion should spell ABCDEF.")
}

pub(super) fn geometry(out: &mut impl Write) -> io::Result<()> {
    line(
        out,
        "Requesting 36 rows and 132 columns. Host policy may ignore resize.",
    )?;
    write!(out, "\x1b[36*|\x1b[132$|")?;
    present_step(out)?;
    write!(
        out,
        "\x1b[?40;95h\x1b[?3l\x1b[80$|\x1b[1 PPage one\x1b[1 QPage two"
    )?;
    present_step(out)?;
    write!(out, "\x1b[1 R\x1b[U\x1b[V\x1b[3;1HExpect page one again.")
}

pub(super) fn sync(out: &mut impl Write) -> io::Result<()> {
    heading(out, "Only 'Complete' should appear below")?;
    write!(out, "\x1b[?2026hIncomplete")?;
    out.flush()?;
    termination::pause(Duration::from_millis(75))?;
    write!(out, "\r\x1b[2KComplete\x1b[?2026l")
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use terminal41::test_support::TestTerm;

    use super::*;

    fn visible(term: &TestTerm) -> Vec<terminal41::VisibleImage> {
        terminal41::view::visible_images(
            term.active(),
            term.viewport(),
            term.cell_height(),
            term.cell_width(),
            term.kitty_images(),
            term.palette(),
            Instant::now(),
        )
        .collect()
    }

    #[test]
    fn color_stack_restores_the_previous_override_after_the_bell() {
        let mut bytes = Vec::new();
        colors(&mut bytes).unwrap();
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]4;1;#123456\x07");
        term.process(&bytes);
        assert!(term.take_bell_pending());
        term.process(b"\x1b]21;1=?\x07");
        assert_eq!(term.take_pending_output(), b"\x1b]21;1=rgb:12/34/56\x07");
    }

    #[test]
    fn sized_text_matches_the_ruler_and_restores_grapheme_mode() {
        let mut bytes = Vec::new();
        text(&mut bytes).unwrap();
        let mut term = TestTerm::new_80x24();
        term.process(&bytes);
        for row in [6, 7] {
            assert_eq!(term.cell_char(row, 12), '|');
            assert_eq!(term.cell_char(row, 17), '|');
        }
        term.process(b"\x1b[?2027$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?2027;2$y");
    }

    #[test]
    fn restored_cursor_tabs_and_moves_land_on_the_labeled_cells() {
        let mut bytes = Vec::new();
        grid(&mut bytes).unwrap();
        let mut term = TestTerm::new_80x24();
        term.process(&bytes);
        assert!(term.row_text(5).starts_with("  ABC"));
        assert!(term.row_text(9).starts_with("1   5   9"));
        assert_eq!(term.cell_char(11, 4), 'X');
        assert!(term.row_text(12).starts_with("Newline"));
        assert!(term.row_text(14).starts_with("ABCDEF"));
    }

    #[test]
    fn media_tiles_have_names_and_playable_frames() {
        let mut bytes = Vec::new();
        media(&mut bytes).unwrap();
        let mut term = TestTerm::new_80x24();
        term.process(&bytes);
        let images = visible(&term);
        for (ext, _) in MEDIA {
            let name = format!("rgb.{ext}");
            let image = images
                .iter()
                .find(|i| i.name.as_deref() == Some(&name))
                .unwrap_or_else(|| panic!("missing {name}"));
            let decoded: &image41::DecodedImage = &image.image;
            assert_eq!(
                decoded.frames.len(),
                if *ext == "jpg" { 1 } else { 3 },
                "{name}"
            );
        }
    }

    #[test]
    fn both_inline_transports_render_the_same_pixels() {
        let mut bytes = Vec::new();
        inline_images(&mut bytes).unwrap();
        let mut term = TestTerm::new_80x24();
        term.process(&bytes);
        let images = visible(&term);
        assert_eq!(images.len(), 2);
        assert_eq!(
            images[0].image.frames[0].pixels,
            images[1].image.frames[0].pixels
        );
    }

    #[test]
    fn deleting_the_overlay_leaves_the_tiles_and_placeholder() {
        let mut bytes = Vec::new();
        graphics(&mut bytes).unwrap();
        let delete = bytes.windows(6).position(|b| b == b"\x1b_Ga=d").unwrap();
        let mut term = TestTerm::new_80x24();
        term.process(&bytes[..delete]);
        assert_eq!(visible(&term).len(), 4);
        term.process(&bytes[delete..]);
        assert_eq!(visible(&term).len(), 3);
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn animation_schedules_a_frame_after_composition_and_deletion() {
        let mut bytes = Vec::new();
        animation(&mut bytes).unwrap();
        let mut term = TestTerm::new_80x24();
        term.process(&bytes);
        assert!(visible(&term)[0].next_frame_in.is_some());
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn live_queries_reach_the_terminal_and_restore_input_modes() {
        for demo in catalog() {
            let DemoId::Live(live) = demo.id else {
                continue;
            };
            let mut term = TestTerm::new_80x24();
            term.process(live.setup.as_bytes());
            let reply = String::from_utf8(term.take_pending_output()).unwrap();
            let expected: &[&str] = match live.id {
                LiveId::ExtendedReports => &[
                    "!|",
                    ">|term41",
                    "1+r",
                    "Capabilities=",
                    "ReportCellSize=",
                    "\x1b/",
                ],
                LiveId::KittyKeyboard => &["?31u"],
                LiveId::WindowReports => &["[4;", "[6;", "[8;", "?997;", "?999;", "[48;"],
                LiveId::ColorQueries => &["]4;", "]10;", "]11;", "]12;", "]21;", "#Q"],
                LiveId::StateQueries => &["4;2$y", "20;2$y", "1$r", "!u", "7501;?"],
                // User-defined keys are disabled in the default TestTerm.
                LiveId::DecUserKeys => &["\x1bP0$r\x1b\\"],
                LiveId::ApplicationKeys
                | LiveId::MouseLegacy
                | LiveId::MousePixels
                | LiveId::MouseUrxvt
                | LiveId::MouseUtf8
                | LiveId::MouseX10 => {
                    assert!(reply.is_empty(), "{:?}: {reply:?}", live.id);
                    &[]
                }
            };
            for fragment in expected {
                assert!(
                    reply.contains(fragment),
                    "{:?}: {reply:?} lacks {fragment}",
                    live.id
                );
            }
            term.process(live.restore.as_bytes());
            term.process(b"\x1b[?u\x1b[?2048$p\x1b[?2031$p\x1b[?2033$p");
            assert_eq!(
                term.take_pending_output(),
                b"\x1b[?0u\x1b[?2048;2$y\x1b[?2031;2$y\x1b[?2033;2$y"
            );
            assert!(!term.app_cursor_keys());
        }
    }
}
