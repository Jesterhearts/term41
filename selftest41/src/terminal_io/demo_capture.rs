//! Capture and display a bounded preview of demo input.

use std::io;
use std::io::Write;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(any(not(unix), test))]
use crossterm::event::Event;
#[cfg(any(not(unix), test))]
use crossterm::event::KeyCode;
#[cfg(any(not(unix), test))]
use crossterm::event::{
    self,
};

#[cfg(any(not(unix), test))]
use super::console_input::ConsoleInput;
#[cfg(not(unix))]
use super::console_input::Input;
#[cfg(unix)]
use super::paste::PASTE_END;
#[cfg(unix)]
use super::paste::PASTE_IDLE_TIMEOUT;
#[cfg(unix)]
use super::paste::PasteDelimiter;
#[cfg(unix)]
use super::paste::PendingPaste;
#[cfg(unix)]
use super::unix_input::CAPTURE_BATCH_BYTES;
#[cfg(unix)]
use super::unix_input::Input;
use crate::demo;
#[cfg(unix)]
use crate::reply_bytes::Utf8Boundary;

pub(super) fn capture_demo_input<W: Write>(
    out: &mut W,
    input: &mut Input,
    selected: &demo::Demo,
    capture: &demo::Capture,
) -> io::Result<()> {
    let mut chunks = Vec::new();
    #[cfg(unix)]
    let mut demo_input = DemoInput {
        utf8_mouse: capture.utf8_mouse,
        ..DemoInput::default()
    };
    loop {
        #[cfg(unix)]
        let event = capture_demo_preview(input, &mut demo_input)?;
        #[cfg(not(unix))]
        let event = console_demo_event(input.poll_demo_input(capture.dcs_replies))?;
        let chunk = match event {
            DemoEvent::Quit => return Ok(()),
            DemoEvent::Ignore => continue,
            DemoEvent::Display(chunk) => chunk,
        };
        if chunks.len() == 12 {
            chunks.remove(0);
        }
        chunks.push(chunk);
        demo::render_capture(out, selected, capture, &chunks)?;
        out.flush()?;
    }
}

pub(super) enum DemoEvent {
    Quit,
    Ignore,
    Display(String),
}

const PREVIEW_BYTES: usize = 256;

fn format_input_preview(
    bytes: &[u8],
    omitted: usize,
) -> String {
    let escaped = bytes.escape_ascii();
    if omitted == 0 {
        escaped.to_string()
    } else {
        format!("{escaped} [... {omitted} bytes omitted]")
    }
}

#[cfg(unix)]
fn capture_demo_preview(
    input: &mut Input,
    demo_input: &mut DemoInput,
) -> io::Result<DemoEvent> {
    let redraw_at = Instant::now() + Duration::from_millis(250);
    let mut preview = [0; PREVIEW_BYTES];
    let mut shown = 0;
    let mut omitted = 0usize;
    loop {
        let deadline = demo_input
            .paste
            .as_ref()
            .map_or(redraw_at, |paste| redraw_at.min(paste.idle_until));
        let bytes = input.capture_bytes(deadline)?;
        let now = Instant::now();
        if let Some(consumed) = demo_input.quit_key_end(&bytes, now) {
            input.retain_captured_tail(&bytes[consumed..]);
            return Ok(DemoEvent::Quit);
        }
        let count = bytes.len().min(preview.len() - shown);
        preview[shown..shown + count].copy_from_slice(&bytes[..count]);
        shown += count;
        omitted += bytes.len() - count;
        if bytes.len() < CAPTURE_BATCH_BYTES || now >= redraw_at {
            break;
        }
    }

    if shown == 0 {
        return Ok(DemoEvent::Ignore);
    }
    Ok(DemoEvent::Display(format_input_preview(
        &preview[..shown],
        omitted,
    )))
}

#[cfg(any(not(unix), test))]
pub(super) fn console_demo_event(input: io::Result<Option<ConsoleInput>>) -> io::Result<DemoEvent> {
    match input {
        Ok(Some(ConsoleInput::Dcs(bytes))) if !bytes.is_empty() => {
            let shown = bytes.len().min(PREVIEW_BYTES);
            Ok(DemoEvent::Display(format_input_preview(
                &bytes[..shown],
                bytes.len() - shown,
            )))
        }
        Ok(Some(ConsoleInput::Event(event))) => Ok(demo_event(event)),
        Ok(_) => Ok(DemoEvent::Ignore),
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
            Ok(DemoEvent::Display("<reply truncated>".to_owned()))
        }
        Err(error) => Err(error),
    }
}

#[cfg(any(not(unix), test))]
fn demo_event(event: Event) -> DemoEvent {
    match event {
        Event::Key(key) if key.kind == event::KeyEventKind::Release => DemoEvent::Ignore,
        Event::Key(key) if matches!(key.code, KeyCode::Char('q' | 'Q')) => DemoEvent::Quit,
        Event::Resize(..) => DemoEvent::Ignore,
        event => DemoEvent::Display(format!("{event:?}")),
    }
}

#[cfg(unix)]
#[derive(Default)]
struct DemoInput {
    parser: vtepp::Parser,
    utf8: Utf8Boundary,
    paste: Option<PendingPaste>,
    prefix: DemoPrefix,
    mouse_bytes: u8,
    utf8_mouse: bool,
}

#[cfg(unix)]
#[derive(Clone, Copy, Default)]
enum DemoPrefix {
    #[default]
    None,
    Escape,
    OscCommand,
    DcsHeader,
    Ss3,
}

#[cfg(unix)]
impl DemoInput {
    fn quit_key_end(
        &mut self,
        bytes: &[u8],
        now: Instant,
    ) -> Option<usize> {
        if bytes.is_empty()
            && self
                .paste
                .as_ref()
                .is_none_or(|paste| now >= paste.idle_until)
        {
            // Give a paste longer than other sequences to resume after a pause.
            *self = Self {
                utf8_mouse: self.utf8_mouse,
                ..Self::default()
            };
        }
        if let Some(paste) = &mut self.paste
            && !bytes.is_empty()
        {
            paste.idle_until = now + PASTE_IDLE_TIMEOUT;
        }
        for (index, &byte) in bytes.iter().enumerate() {
            if let Some(paste) = &mut self.paste {
                if paste.end.push(byte, PASTE_END).is_some() {
                    self.paste = None;
                }
                continue;
            }
            // X10 and legacy mouse fields can contain a literal q. UTF-8
            // tracking uses the same header but sends one scalar per field.
            if self.mouse_bytes > 0 {
                self.mouse_bytes -= 1;
                if self.utf8_mouse && (0xc2..=0xf4).contains(&byte) {
                    self.mouse_bytes = self
                        .mouse_bytes
                        .saturating_add(byte.leading_ones() as u8 - 1);
                }
                continue;
            }
            let continuation = self.utf8.continuation(byte);
            if byte == 0x9b && !continuation {
                self.parser.finish_input();
            }
            // Alt+] and Alt+Shift+P can look like reply introducers.
            // Require the start of a reply header before shielding its text.
            let incomplete_header = match self.prefix {
                DemoPrefix::OscCommand => !matches!(byte, b'0'..=b'9' | b';'),
                DemoPrefix::DcsHeader => !matches!(byte, b' '..=b'?'),
                _ => false,
            };
            if incomplete_header {
                let mut actions = self.parser.parse(b"\x18");
                while actions.next_action().is_some() {}
            }
            // SS3 function and keypad keys use a final byte that can be Q
            // or q. The output parser treats it as ordinary text.
            let ss3_final = matches!(self.prefix, DemoPrefix::Ss3) && (b'@'..=b'~').contains(&byte);
            self.prefix = match (self.prefix, byte) {
                (_, 0x1b) => DemoPrefix::Escape,
                (DemoPrefix::Escape, b']') | (DemoPrefix::OscCommand, b'0'..=b'9') => {
                    DemoPrefix::OscCommand
                }
                (DemoPrefix::Escape, b'P') => DemoPrefix::DcsHeader,
                (DemoPrefix::Escape, b'O') | (DemoPrefix::Ss3, b'0'..=b'9' | b';') => {
                    DemoPrefix::Ss3
                }
                (_, 0x8f) if !continuation => DemoPrefix::Ss3,
                _ => DemoPrefix::None,
            };
            // Stop on the byte that completes the quit key, even when the
            // terminal packed the next menu event into the same read.
            let mut actions = self.parser.parse(&bytes[index..index + 1]);
            while let Some(action) = actions.next_action() {
                match action {
                    vtepp::Action::CsiDispatch {
                        params,
                        intermediates,
                        action: 'M',
                    } if intermediates.as_slice().is_empty() && params.iter().all(|p| p == [0]) => {
                        self.mouse_bytes = 3;
                    }
                    vtepp::Action::CsiDispatch {
                        params,
                        intermediates,
                        action: 'u',
                    } if intermediates.as_slice().is_empty()
                        && matches!(params.iter().next(), Some([113 | 81, ..]))
                        && params
                            .iter()
                            .nth(1)
                            // Num Lock and Caps Lock add 128 and 64 to the modifier field.
                            .is_none_or(|p| {
                                matches!(p, [1 | 65 | 129 | 193] | [1 | 65 | 129 | 193, 1])
                            }) =>
                    {
                        return Some(index + 1);
                    }
                    vtepp::Action::CsiDispatch {
                        params,
                        intermediates,
                        action: '~',
                    } if intermediates.as_slice().is_empty() && params.iter().eq([&[200][..]]) => {
                        self.paste = Some(PendingPaste {
                            end: PasteDelimiter::default(),
                            idle_until: now + PASTE_IDLE_TIMEOUT,
                        });
                    }
                    vtepp::Action::PrintAscii(b"q" | b"Q") if !ss3_final => return Some(index + 1),
                    _ => {}
                }
            }
        }
        None
    }
}

#[cfg(all(test, unix))]
#[test]
fn mouse_coordinates_and_kitty_releases_do_not_quit_capture() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b[M \xe1\xb0q", now), Some(7));
    input.utf8_mouse = true;
    for bytes in [
        b"\x1b[M qQ".as_slice(),
        b"\x1b[M \xc2",
        b"\xa0q",
        b"\x1b[M \xe1\xb0\x80Q",
        b"\x1b[113;1:3u",
    ] {
        assert_eq!(input.quit_key_end(bytes, now), None);
    }
    let press = b"\x1b[113;1;113u";
    assert_eq!(input.quit_key_end(press, now), Some(press.len()));
    let locked = b"\x1b[113:81;193:1;81u";
    assert_eq!(input.quit_key_end(locked, now), Some(locked.len()));
}

#[cfg(all(test, unix))]
#[test]
fn quit_key_between_mouse_events_is_distinct_from_paste_text() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b[20", now), None);
    assert_eq!(input.quit_key_end(b"0~q\x1b[201~", now), None);
    let bytes = b"\x1b[<0;2;3Mq\x1b[B";
    let consumed = input.quit_key_end(bytes, now).unwrap();
    assert_eq!(&bytes[consumed..], b"\x1b[B");
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_accepts_quit_after_alt_right_bracket() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b", now), None);
    assert_eq!(input.quit_key_end(b"]52", now), None);
    assert_eq!(input.quit_key_end(b"q\x1b[B", now), Some(1));
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_ignores_quit_inside_an_osc_reply() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b]52", now), None);
    assert_eq!(input.quit_key_end(b";c;q", now), None);
    assert_eq!(input.quit_key_end(b"\x07Q", now), Some(2));
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_distinguishes_alt_shift_p_from_a_dcs_reply() {
    let mut input = DemoInput::default();
    let now = Instant::now();
    assert_eq!(input.quit_key_end(b"\x1b", now), None);
    assert_eq!(input.quit_key_end(b"P", now), None);
    assert_eq!(input.quit_key_end(b"q\x1b[B", now), Some(1));

    assert_eq!(input.quit_key_end(b"\x1bP", now), None);
    assert_eq!(input.quit_key_end(b"1$rq", now), None);
    assert_eq!(input.quit_key_end(b"\x1b\\Q", now), Some(3));
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_ignores_ss3_keys_with_a_quit_letter_as_the_final_byte() {
    let now = Instant::now();
    for prefix in [b"\x1bO".as_slice(), b"\x8f"] {
        for final_bytes in [b"Q".as_slice(), b"q", b"1;2Q"] {
            let mut input = DemoInput::default();
            for &byte in prefix {
                assert_eq!(input.quit_key_end(&[byte], now), None);
            }
            assert_eq!(input.quit_key_end(final_bytes, now), None);
            assert_eq!(input.quit_key_end(b"q\x1b[B", now), Some(1));
        }
    }
    assert_eq!(
        DemoInput::default().quit_key_end(b"\xc3\x8fq", now),
        Some(3)
    );
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_recovers_from_unfinished_sequences_after_idle() {
    let now = Instant::now();
    for prefix in [b"\x1bP1$r".as_slice(), b"\x1b]52;c;", b"\x1b_G", b"\x1bO"] {
        let mut input = DemoInput::default();
        assert_eq!(input.quit_key_end(prefix, now), None);
        assert_eq!(input.quit_key_end(b"", now), None);
        assert_eq!(input.quit_key_end(b"q", now), Some(1));
    }
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_ignores_quit_inside_paste_with_either_csi_form() {
    let now = Instant::now();
    let after_pause = now + PASTE_IDLE_TIMEOUT / 2;
    for start in [b"\x1b[200~".as_slice(), b"\x9b200~", b"\xe0\x9b200~"] {
        for end in [b"\x1b[201~".as_slice(), b"\x9b201~", b"\xf4\x9b201~"] {
            let mut input = DemoInput::default();
            for &byte in start {
                assert_eq!(input.quit_key_end(&[byte], now), None);
            }
            assert_eq!(input.quit_key_end(b"\xc3", now), None);
            assert_eq!(input.quit_key_end(b"", after_pause), None);
            assert_eq!(
                input.quit_key_end(b"\x9b201~q\x1b]unfinished Q", after_pause),
                None
            );
            for &byte in end {
                assert_eq!(input.quit_key_end(&[byte], after_pause), None);
            }
            assert_eq!(input.quit_key_end(b"\x9b<0;2;3Mqr", after_pause), Some(9));
        }
    }
    let mut input = DemoInput::default();
    assert_eq!(input.quit_key_end(b"\xc3\x9b200~q", now), Some(7));
}

#[cfg(all(test, unix))]
#[test]
fn raw_demo_accepts_quit_after_an_interrupted_paste_goes_idle() {
    let mut input = DemoInput::default();
    let start = Instant::now();
    let resumed = start + PASTE_IDLE_TIMEOUT / 2;
    let expired = resumed + PASTE_IDLE_TIMEOUT;
    assert_eq!(input.quit_key_end(b"\x1b[200~q", start), None);
    assert_eq!(input.quit_key_end(b"", resumed), None);
    assert_eq!(input.quit_key_end(b"Q\x1b[20", resumed), None);
    assert_eq!(input.quit_key_end(b"", start + PASTE_IDLE_TIMEOUT), None);
    assert_eq!(input.quit_key_end(b"", expired), None);
    assert_eq!(input.quit_key_end(b"q\x1b[B", expired), Some(1));
}
