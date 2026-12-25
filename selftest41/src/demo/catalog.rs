//! Menu entries and the screen, setup and restore each demo needs.

use DemoScreen::Alternate;
use DemoScreen::Disposable;
use DemoScreen::Primary;

use super::Capture;
use super::CaptureInstructions;
use super::Demo;
use super::DemoAction;
use super::DemoId;
use super::DemoPlan;
use super::DemoScreen;

struct DemoSpec {
    demo: Demo,
    plan: DemoPlan,
    section: MenuSection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuSection {
    Core,
    Extended,
}

// These demos can change settings that survive the alternate screen.
const RIS: Option<&str> = Some("\x1bc");
const EMPTY_CAPTURE: Capture = Capture {
    utf8_mouse: false,
    dcs_replies: &[],
    save: "",
    setup: "",
    console_mouse: false,
    instructions: None,
};

const fn sample_plan(
    screen: DemoScreen,
    restore: Option<&'static str>,
) -> DemoPlan {
    DemoPlan {
        screen,
        restore,
        action: DemoAction::Sample,
    }
}

const fn capture_plan(
    capture: Capture,
    restore: &'static str,
    screen: DemoScreen,
) -> DemoPlan {
    DemoPlan {
        screen,
        restore: Some(restore),
        action: DemoAction::Capture(capture),
    }
}

const DEMOS: &[DemoSpec] = &[
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Identity,
            title: "Identity & Queries",
            summary: "DA1, DSR, DECRQM, DECRQSS, DECRQPSR, DECRQTSR, and DECCTR queries.",
            detail: "Prints raw terminal replies for the main report/query families and \
                     summarizes the color table.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::ResetReports,
            title: "Reset & State Restore",
            summary: "DECSC/DECRC, DECTST, and DECSR/DECSRC.",
            detail: "Exercises save/restore and reset families, including the secure-reset \
                     confirmation reply.",
        },
        plan: sample_plan(Primary, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Sgr,
            title: "SGR Styles",
            summary: "Bold, italic, underline variants, reverse, conceal, blink, and truecolor.",
            detail: "Exercises the styled text surface with 16-color, 256-color, truecolor, \
                     underline styles, and blink.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Charset,
            title: "Charset Engine",
            summary: "DEC graphics, technical/supplemental sets, shifts, NRCM, and 8-bit text \
                      mode.",
            detail: "Exercises designation, locking shifts, single shifts, and UTF-8 vs 8-bit \
                     text mode routing.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Drcs,
            title: "DRCS Soft Chars",
            summary: "Downloads a bundled soft character icon and prints it.",
            detail: "Exercises DECDLD plus SCS designation for downloadable soft characters.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::SixelLifecycle,
            title: "Sixel Lifecycle",
            summary: "Draws a bundled sixel image, then exercises clear, alt-screen, and reset \
                      cleanup.",
            detail: "Exercises whether sixel images survive the transitions they should and get \
                     dropped by the ones that are supposed to clear them.",
        },
        plan: sample_plan(Primary, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::HyperlinkLifecycle,
            title: "Hyperlink Lifecycle",
            summary: "Opens OSC 8 links, then exercises clear, alt-screen, and reset cleanup.",
            detail: "Exercises whether hyperlink spans survive the transitions they should and \
                     get dropped when their line or screen is cleared.",
        },
        plan: sample_plan(Primary, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::LineAttrs,
            title: "DEC Line Attributes",
            summary: "Single-width, double-width, and double-height rows.",
            detail: "Exercises DECSWL, DECDWL, and the double-height top/bottom pair.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Tabs,
            title: "Tabs",
            summary: "HT, HTS, CHT, CBT, TBC, and visible tab-stop placement/removal.",
            detail: "Exercises hardware tab-stop creation, clearing, and movement so it is easy \
                     to see where the terminal believes stops exist.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::CursorMarginsEdit,
            title: "Cursor, Margins & Edit",
            summary: "DECOM, DECLRMM, tab stops, IRM, ICH/DCH, and IL/DL.",
            detail: "Exercises cursor-addressing modes, left/right margins, hardware tab stops, \
                     insert mode, and editing controls on a live grid.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::EraseProtection,
            title: "Erase & Protection",
            summary: "ED/EL, DECSED/DECSEL, and DECSCA protected text semantics.",
            detail: "Shows the difference between normal erase and selective erase by mixing \
                     protected and unprotected text on the same rows.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::PasteFocus,
            title: "Paste & Focus",
            summary: "Bracketed paste and focus in/out reporting.",
            detail: "Enables focus reporting and bracketed paste, then shows input as you paste \
                     or switch focus.",
        },
        plan: capture_plan(
            Capture {
                utf8_mouse: false,
                dcs_replies: &[],
                save: "\x1b[?1004;2004s",
                setup: "\x1b[?1004h\x1b[?2004h",
                console_mouse: false,
                instructions: Some(CaptureInstructions {
                    enabled: "Focus reporting and bracketed paste are now enabled.",
                    action: "Paste text, switch focus away and back",
                }),
            },
            "\x1b[?2004l\x1b[?1004l\x1b[?1004;2004r",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::MouseReporting,
            title: "Mouse Reporting",
            summary: "Shows clicks, drags, releases, and scrolling.",
            detail: "Enables SGR mouse reporting and shows the input received for pointer \
                     activity.",
        },
        plan: capture_plan(
            Capture {
                utf8_mouse: false,
                dcs_replies: &[],
                save: "\x1b[?1003;1006;2004s",
                setup: "\x1b[?1003h\x1b[?1006h\x1b[?2004h",
                console_mouse: true,
                instructions: Some(CaptureInstructions {
                    enabled: "SGR mouse reporting with any-event tracking is now enabled.",
                    action: "Click, drag, release, and scroll inside the terminal",
                }),
            },
            "\x1b[?2004l\x1b[?1006l\x1b[?1003l\x1b[?1003;1006;2004r",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::ModeMatrix,
            title: "Mode Matrix",
            summary: "Queries DECRQM for supported private modes and shows the raw replies.",
            detail: "Exercises the mode-report surface directly so it is easy to see which DEC \
                     private modes are set, reset, or permanently fixed.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::StatusCursorReports,
            title: "Status & Cursor Reports",
            summary: "Queries CPR, DECXCPR, DECCIR, DECTABSR, and DECRQTSR in one place.",
            detail: "Exercises the cursor/status-oriented report families directly and prints \
                     their raw replies back to the screen.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::ScrollWrap,
            title: "Scroll & Wrap",
            summary: "IND, NEL, RI, DECAWM on/off, REP, and scroll-region movement.",
            detail: "Exercises the core scrolling and wrapping behaviors that many fullscreen \
                     apps depend on, with visible intermediate states.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Rectangles,
            title: "Rectangular Ops",
            summary: "DECERA, DECFRA, DECCRA, DECSERA, DECCARA, DECRARA, and DECSACE.",
            detail: "Exercises the full VT420 rectangular-area family with visible mutations.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::AltScreen,
            title: "Primary vs Alt Screen",
            summary: "Uses ?1049 to switch screens and shows state surviving the round-trip.",
            detail: "Exercises primary/alternate screen separation, saved cursor behavior, and \
                     visible content restoration.",
        },
        plan: sample_plan(Primary, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::OscShell,
            title: "OSC & Shell Integration",
            summary: "OSC 0/2 titles, OSC 7 cwd tracking, OSC 8 hyperlinks, and OSC 52 query.",
            detail: "Exercises the OSC surfaces term41 supports without depending on the GUI \
                     codepath.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Vt525Color,
            title: "VT525 Colors",
            summary: "DECAC, DECATC, DECCTR, and lookup-table selection.",
            detail: "Exercises the VT525 color-control surface, including alternate text colors \
                     and table remaps.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::StatusLine,
            title: "Status Line",
            summary: "Indicator and host-writable status lines plus visible separation.",
            detail: "Exercises DECSSDT and DECSASD in both indicator and host-writable modes.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Macros,
            title: "Macros",
            summary: "Define and invoke a small VT420 macro if the terminal advertises them.",
            detail: "Exercises DECDMAC and DECINVM. If macros are not advertised, the demo \
                     explains that they are gated.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::PageMemory,
            title: "Page Memory & Geometry",
            summary: "PPA, a 72-line window request, DECCRA, and DECXCPR.",
            detail: "Selects pages by number, copies text between pages, and queries the cursor \
                     position and page number.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Core,
        demo: Demo {
            id: DemoId::Vt52,
            title: "VT52 / Conformance",
            summary: "Switch into VT52, use VT52 cursor motion, then return to ANSI/C1 \
                      negotiation.",
            detail: "Exercises VT52 entry, cursor motion, return to ANSI, DECSCL, and S8C1T.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::ApplicationKeys,
            title: "Application Keys",
            summary: "DECCKM, DECKPAM, alternate scroll and auto-repeat.",
            detail: "Try arrows, the numeric keypad and the wheel. Hold a key to test repeat.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b[?1;8;66;1007s\x1b[?1;8;1007h\x1b=",
                ..EMPTY_CAPTURE
            },
            "\x1b>\x1b[?1;8;66;1007r",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::ClipboardWrite,
            title: "Clipboard Write",
            summary: "OSC 52 replaces clipboard text with selftest41 if allowed.",
            detail: "Run only if you want to replace the clipboard. Verify with Paste & Focus.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::ColorQueries,
            title: "Color Queries",
            summary: "OSC 4, 10, 11, 12, 21 and CSI # R.",
            detail: "Look for palette index 1, text, background, cursor, Kitty colors and stack \
                     depth.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b]4;1;?\x07\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07\x1b]21;foreground=?;\
                        selection_background=?;visual_bell=?\x07\x1b[#R",
                ..EMPTY_CAPTURE
            },
            "",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::Grid,
            title: "DEC Columns & Cursor",
            summary: "Alignment, cursor styles, column edits, scrolling and state restore.",
            detail: "Watch the cursor and grid, then check the restored cursor and tab positions.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::Geometry,
            title: "DEC Resize & Pages",
            summary: "Requests 36 rows, 132 and 80 columns, and switches pages.",
            detail: "Host resize needs permission. The window may stay resized.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::DecUserKeys,
            title: "DEC User Keys",
            summary: "DECUDK, local functions, modifier reports and lock status.",
            detail: "Needs UDK permission. Shift+F6 should send UDK, F1 should be silent. Try \
                     left Shift.",
        },
        plan: capture_plan(
            Capture {
                setup: concat!(
                    "\x1bP1;1|17/55444B\x1b\\\x1b[1;3*}\x1b[1;2+r\x1b[1;2+q",
                    "\x1b[?25n\x1bP$q*}\x1b\\\x1bP$q+r\x1b\\\x1bP$q+q\x1b\\"
                ),
                dcs_replies: &[b"0$r", b"1$r"],
                ..EMPTY_CAPTURE
            },
            "\x1bc",
            Disposable,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::ExtendedReports,
            title: "Extended Reports",
            summary: "DA2/3, XTVERSION, XTGETTCAP, iTerm2 and VT52 identity.",
            detail: "Expect device IDs, version, hex TN/colors/kf1, capabilities, cell size and \
                     VT52 ID.",
        },
        plan: capture_plan(
            Capture {
                setup: concat!(
                    "\x1b[>c\x1b[=c\x1b[>q\x1bP+q544E;636F6C6F7273;6B6631\x1b\\",
                    "\x1b]1337;Capabilities\x07\x1b]1337;ReportCellSize\x07\x1b[?2l\x1bZ\x1b<"
                ),
                dcs_replies: &[b"0+r", b"1+r"],
                ..EMPTY_CAPTURE
            },
            "",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::InlineImages,
            title: "Inline Images",
            summary: "iTerm2 single and multipart inline PNG.",
            detail: "Compare the two four-color tiles. Both use embedded pixels.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::Media,
            title: "Inline Media",
            summary: "JPEG, GIF, MP4, MOV, WebM, MKV and AVI.",
            detail: "Hover for names. JPEG stays red. The other tiles need an oxideav build.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::Animation,
            title: "Kitty Animation",
            summary: "Frame upload, edit, composition, selection, deletion and playback.",
            detail: "Watch the tile change color, then cycle through a limited number of loops.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::Graphics,
            title: "Kitty Graphics",
            summary: "Chunked RGB, RGBA, PNG, placements and Unicode placeholders.",
            detail: "Compare direct images, relative placement, offsets, layering and deletion.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::KittyKeyboard,
            title: "Kitty Keyboard",
            summary: "Keyboard stack, flags, alternate keys, events and text.",
            detail: "Expect ?31u. Hold a letter, try Shift, then commit IME text. Use plain q to \
                     exit.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b[>1u\x1b[=30;2u\x1b[?u",
                ..EMPTY_CAPTURE
            },
            "\x1b[<u",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::MouseLegacy,
            title: "Mouse: Legacy",
            summary: "Normal tracking, fixed byte coordinates.",
            detail: "Click, drag and scroll. Compare the button and position fields.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b[?1000h",
                ..EMPTY_CAPTURE
            },
            "\x1b[?1000l",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::MousePixels,
            title: "Mouse: Pixels",
            summary: "SGR pixel coordinates with drag tracking.",
            detail: "Click, drag and scroll. Compare the button and position fields.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b[?1002;1016h",
                ..EMPTY_CAPTURE
            },
            "\x1b[?1002;1016l",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::MouseUrxvt,
            title: "Mouse: URXVT",
            summary: "Decimal coordinates without the SGR prefix.",
            detail: "Click, drag and scroll. Compare the button and position fields.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b[?1002;1015h",
                ..EMPTY_CAPTURE
            },
            "\x1b[?1002;1015l",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::MouseUtf8,
            title: "Mouse: UTF-8",
            summary: "Extended coordinates. Try columns past 95.",
            detail: "Click, drag and scroll. Compare the button and position fields.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b[?1002;1005h",
                utf8_mouse: true,
                ..EMPTY_CAPTURE
            },
            "\x1b[?1002;1005l",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::MouseX10,
            title: "Mouse: X10",
            summary: "Press-only tracking. Releases should be silent.",
            detail: "Click, drag and scroll. Compare the button and position fields.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b[?9h",
                ..EMPTY_CAPTURE
            },
            "\x1b[?9l",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::Progress,
            title: "Progress & Status",
            summary: "OSC 9;4 and OSC 7501 tab states.",
            detail: "Watch the tab header and hover over it to see the status message.",
        },
        plan: sample_plan(
            Alternate,
            Some("\x1b]9;4;0\x07\x1b]7501;state=clear:id=selftest\x07"),
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::Colors,
            title: "Runtime Colors",
            summary: "Kitty and xterm palette updates, opacity, bell and shared stack.",
            detail: "Watch the palette change twice and return to its starting colors.",
        },
        plan: sample_plan(Disposable, RIS),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::ShellMarks,
            title: "Shell Marks",
            summary: "OSC 133 and 633 prompts, title stack and iTerm2 metadata.",
            detail: "Check prompt navigation and session metadata for two simulated commands.",
        },
        plan: sample_plan(
            Primary,
            Some(concat!(
                "\x1b]1337;SetUserVar=selftest41\x07\x1b]1337;CurrentDir=\x07",
                "\x1b[23;0t\x1bc"
            )),
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::StateQueries,
            title: "State Queries",
            summary: "ANSI modes, DEC presentation, supplemental set and program status.",
            detail: "Expect IRM, LNM, shape, SGR, margins, page and display sizes, UPSS and OSC \
                     7501.",
        },
        plan: capture_plan(
            Capture {
                setup: concat!(
                    "\x1b[4$p\x1b[20$p\x1bP$q q\x1b\\\x1bP$qm\x1b\\\x1bP$qr\x1b\\",
                    "\x1bP$qs\x1b\\\x1bP$qt\x1b\\\x1bP$q*|\x1b\\\x1bP$q$|\x1b\\",
                    "\x1b[&u\x1b]7501;?\x07"
                ),
                dcs_replies: &[b"0$r", b"1$r"],
                ..EMPTY_CAPTURE
            },
            "",
            Alternate,
        ),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::Sync,
            title: "Synchronized Output",
            summary: "DECSET 2026 redraw batching.",
            detail: "Only the completed line should appear during the synchronized update.",
        },
        plan: sample_plan(Alternate, Some("\x1b[?2026l")),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::TextSizing,
            title: "Text Size & Graphemes",
            summary: "OSC 66 scaling and DECSET 2027 Unicode clusters.",
            detail: "Compare widths, alignment, combining marks, emoji and box drawing.",
        },
        plan: sample_plan(Alternate, None),
    },
    DemoSpec {
        section: MenuSection::Extended,
        demo: Demo {
            id: DemoId::WindowReports,
            title: "Window Reports",
            summary: "Size, cell pixels, resize, visibility and light/dark mode.",
            detail: "Resize, switch tabs or change theme. Look for 48t, ?999 and ?997 reports.",
        },
        plan: capture_plan(
            Capture {
                setup: "\x1b[14t\x1b[16t\x1b[18t\x1b[?996n\x1b[?998n\x1b[?2031;2033;2048s\x1b[?\
                        2031;2033;2048h",
                ..EMPTY_CAPTURE
            },
            "\x1b[?2031;2033;2048l\x1b[?2031;2033;2048r",
            Alternate,
        ),
    },
];

/// Return the demos in menu navigation order.
pub fn catalog() -> Vec<Demo> {
    let (mut core, extended): (Vec<_>, Vec<_>) = DEMOS
        .iter()
        .partition(|spec| spec.section == MenuSection::Core);
    core.sort_by_key(|spec| spec.demo.title);
    core.into_iter()
        .chain(extended)
        .map(|spec| spec.demo)
        .collect()
}

pub(crate) fn plan(id: DemoId) -> DemoPlan {
    DEMOS
        .iter()
        .find(|spec| spec.demo.id == id)
        .expect("every demo ID has a specification")
        .plan
}

#[test]
fn menu_preserves_core_sort_and_extended_navigation_order() {
    let titles: Vec<_> = catalog().into_iter().map(|demo| demo.title).collect();
    assert_eq!(
        titles,
        [
            "Charset Engine",
            "Cursor, Margins & Edit",
            "DEC Line Attributes",
            "DRCS Soft Chars",
            "Erase & Protection",
            "Hyperlink Lifecycle",
            "Identity & Queries",
            "Macros",
            "Mode Matrix",
            "Mouse Reporting",
            "OSC & Shell Integration",
            "Page Memory & Geometry",
            "Paste & Focus",
            "Primary vs Alt Screen",
            "Rectangular Ops",
            "Reset & State Restore",
            "SGR Styles",
            "Scroll & Wrap",
            "Sixel Lifecycle",
            "Status & Cursor Reports",
            "Status Line",
            "Tabs",
            "VT52 / Conformance",
            "VT525 Colors",
            "Application Keys",
            "Clipboard Write",
            "Color Queries",
            "DEC Columns & Cursor",
            "DEC Resize & Pages",
            "DEC User Keys",
            "Extended Reports",
            "Inline Images",
            "Inline Media",
            "Kitty Animation",
            "Kitty Graphics",
            "Kitty Keyboard",
            "Mouse: Legacy",
            "Mouse: Pixels",
            "Mouse: URXVT",
            "Mouse: UTF-8",
            "Mouse: X10",
            "Progress & Status",
            "Runtime Colors",
            "Shell Marks",
            "State Queries",
            "Synchronized Output",
            "Text Size & Graphemes",
            "Window Reports",
        ]
    );
}
