use std::io;
use std::io::Write;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use demos41::heading;
use demos41::line;

use super::present_step;
use crate::termination;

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
    let mut steps = demos41::ANIMATION.into_iter();
    if let Some(first) = steps.next() {
        out.write_all(first)?;
    }
    for step in steps {
        present_step(out)?;
        out.write_all(step)?;
    }
    Ok(())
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
            term.viewport_offset(),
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
        use crate::demo::DemoAction;
        use crate::demo::DemoId;
        use crate::demo::catalog;
        use crate::demo::plan;

        for demo in catalog() {
            let plan = plan(demo.id);
            let DemoAction::Capture(capture) = plan.action else {
                continue;
            };
            if capture.instructions.is_some() {
                continue;
            }
            let mut term = TestTerm::new_80x24();
            term.process(capture.setup.as_bytes());
            let reply = String::from_utf8(term.take_pending_output()).unwrap();
            let expected: &[&str] = match demo.id {
                DemoId::ExtendedReports => &[
                    "!|",
                    ">|term41",
                    "1+r",
                    "Capabilities=",
                    "ReportCellSize=",
                    "\x1b/",
                ],
                DemoId::KittyKeyboard => &["?31u"],
                DemoId::WindowReports => &["[4;", "[6;", "[8;", "?997;", "?999;", "[48;"],
                DemoId::ColorQueries => &["]4;", "]10;", "]11;", "]12;", "]21;", "#Q"],
                DemoId::StateQueries => &["4;2$y", "20;2$y", "1$r", "!u", "7501;?"],
                // User-defined keys are disabled in the default TestTerm.
                DemoId::DecUserKeys => &["\x1bP0$r\x1b\\"],
                DemoId::ApplicationKeys
                | DemoId::MouseLegacy
                | DemoId::MousePixels
                | DemoId::MouseUrxvt
                | DemoId::MouseUtf8
                | DemoId::MouseX10 => {
                    assert!(reply.is_empty(), "{:?}: {reply:?}", demo.id);
                    &[]
                }
                _ => panic!("unexpected capture demo"),
            };
            for fragment in expected {
                assert!(
                    reply.contains(fragment),
                    "{:?}: {reply:?} lacks {fragment}",
                    demo.id
                );
            }
            term.process(plan.restore.unwrap().as_bytes());
            term.process(b"\x1b[?u\x1b[?2048$p\x1b[?2031$p\x1b[?2033$p");
            assert_eq!(
                term.take_pending_output(),
                b"\x1b[?0u\x1b[?2048;2$y\x1b[?2031;2$y\x1b[?2033;2$y"
            );
            assert!(!term.app_cursor_keys());
        }
    }
}
