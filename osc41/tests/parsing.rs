use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use osc41::directory::DirectoryAction;
use osc41::hyperlink::HyperlinkAction;
use osc41::iterm::Action;
use osc41::iterm::ColorTarget;
use osc41::iterm::Command;
use osc41::iterm::CursorShape;
use osc41::iterm::Notification;
use osc41::iterm::parse_command;
use vte_mode41::TextMode;
use vtepp::Parser;

#[test]
fn clear_and_invalid_metadata_are_distinct() {
    assert_eq!(osc41::parse_title(b""), Some(None));
    assert_eq!(osc41::parse_title(b"\xff"), None);
    assert_eq!(
        osc41::directory::parse_file_uri(b""),
        Some(DirectoryAction::Clear)
    );
    assert_eq!(osc41::directory::parse_file_uri(b"file:///a%00b"), None);
    assert_eq!(
        osc41::hyperlink::parse(b"id=abc;url"),
        HyperlinkAction::Open {
            id: Some("abc"),
            uri: "url"
        }
    );
    assert_eq!(osc41::hyperlink::parse(b";url\n"), HyperlinkAction::Clear);
    assert_eq!(
        osc41::iterm::parse(b"SetUserVar=x=YQ=="),
        Action::SetUserVar {
            name: "x",
            value: Some("a".into())
        }
    );
    assert_eq!(osc41::iterm::parse(b"SetUserVar=x=!"), Action::Unsupported);
}

#[test]
fn iterm_parses_cursor_shape_color_and_clipboard_commands() {
    for (wire, shape) in [
        (b"CursorShape=0", CursorShape::Block),
        (b"CursorShape=1", CursorShape::Beam),
        (b"CursorShape=2", CursorShape::Underline),
    ] {
        assert_eq!(parse_command(wire), Command::CursorShape(shape));
    }
    assert_eq!(
        parse_command(b"SetColors=br_red=srgb:aB0"),
        Command::SetColor(ColorTarget::Indexed(9), [0xaa, 0xbb, 0])
    );
    assert_eq!(
        parse_command(b"SetColors=curfg=rgb:123456"),
        Command::SetColor(ColorTarget::CursorForeground, [0x12, 0x34, 0x56])
    );
    assert_eq!(parse_command(b"Copy=:YQ=="), Command::Copy(b"YQ=="));
    for malformed in [
        b"CursorShape=3".as_slice(),
        b"SetColors=fg=?",
        b"SetColors=fg=abc;bg=def",
        b"SetColors=fg=a\xc3\xa9",
        b"SetColors=br_fg=abc",
        b"Copy=:",
        b"Copy=YQ==",
        b"File=:YQ==",
    ] {
        assert_eq!(
            parse_command(malformed),
            Command::Metadata(Action::Unsupported)
        );
    }
}

#[test]
fn iterm_notifications_decode_named_fields_and_bound_utf8() {
    let title = "a".repeat(127);
    let encoded = STANDARD.encode(format!("{title}\u{e9}"));
    let wire = format!("Notification=title=b2xk;message=Ygo;title={encoded};image=!");
    assert_eq!(
        parse_command(wire.as_bytes()),
        Command::Notification(Notification {
            title,
            message: "b\n".into(),
            ..Notification::default()
        })
    );
    let long = format!("Notification=ignored={}", "a".repeat(8193));
    for malformed in [
        b"Notification=title".as_slice(),
        b"Notification=title=!",
        b"Notification=title=/w==",
        long.as_bytes(),
    ] {
        assert_eq!(
            parse_command(malformed),
            Command::Metadata(Action::Unsupported)
        );
    }
}

#[test]
fn title_limit_is_inclusive() {
    let mut title = "a".repeat(vtepp::STRING_PREFIX_LEN);
    assert_eq!(
        osc41::parse_title(title.as_bytes()),
        Some(Some(title.as_str()))
    );
    title.push('a');
    assert_eq!(osc41::parse_title(title.as_bytes()), None);
}

#[test]
#[cfg(unix)]
fn file_uri_limits_reject_instead_of_truncating() {
    use osc41::directory::parse_file_uri;
    let path = format!("/{}", "%61".repeat(4095));
    let uri = format!("file://{path}");
    let Some(DirectoryAction::Set { path: decoded, .. }) = parse_file_uri(uri.as_bytes()) else {
        panic!("expected a 4096-byte path");
    };
    assert_eq!(decoded.as_os_str().len(), 4096);
    assert_eq!(parse_file_uri(format!("{uri}a").as_bytes()), None);

    let host = "a".repeat(12544 - uri.len());
    assert!(parse_file_uri(format!("file://{host}{path}").as_bytes()).is_some());
    assert_eq!(
        parse_file_uri(format!("file://{host}b{path}").as_bytes()),
        None
    );
}

#[test]
fn oversized_fields_are_rejected_without_allocating() {
    let input = format!("SetUserVar={}", "a".repeat(1 << 20));
    let bytes = input.as_bytes();
    let heap = allocation_counter::measure(|| {
        assert_eq!(osc41::iterm::parse(bytes), Action::Unsupported);
        assert_eq!(osc41::directory::parse_absolute_or_file(bytes), None);
        assert_eq!(osc41::hyperlink::parse(bytes), HyperlinkAction::Clear);
        assert_eq!(osc41::parse_title(bytes), None);
        assert_eq!(osc41::sized_text::parse(bytes), None);
    });
    assert_eq!(heap.count_total, 0);
}

#[test]
fn oversized_strings_cancel_once_and_recover_with_bounded_heap() {
    assert_eq!(
        osc41::sized_text::MAX_PAYLOAD_BYTES,
        vtepp::STRING_PREFIX_LEN
    );
    let input = format!("\x1b]66;{}\x07\x1b]2;ok\x07", "a".repeat(1 << 20));
    for chunk in [1, 4096, input.len()] {
        let mut parser = Parser::with_command_limit(TextMode::Utf8, |kind, prefix| match kind {
            vtepp::StringKind::Osc => osc41::command_limit(prefix),
            vtepp::StringKind::Apc => vtepp::MAX_OSC_LEN,
        });
        let mut count = 0;
        let heap = allocation_counter::measure(|| {
            for bytes in input.as_bytes().chunks(chunk) {
                let mut actions = parser.parse(bytes);
                while let Some(action) = actions.next_action() {
                    match (count, action) {
                        (0, vtepp::Action::CancelOsc { .. }) => {}
                        (1, vtepp::Action::OscDispatch(payload, _)) => assert_eq!(payload, b"2;ok"),
                        _ => panic!("unexpected action"),
                    }
                    count += 1;
                }
            }
        });
        assert_eq!(count, 2);
        // The counting allocator can hold both buffers during a reallocation.
        assert!(
            heap.bytes_max <= 3 * vtepp::STRING_PREFIX_LEN as u64,
            "{heap:?}"
        );
    }
}
