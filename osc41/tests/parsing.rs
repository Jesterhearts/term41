use osc41::directory::DirectoryAction;
use osc41::hyperlink::HyperlinkAction;
use osc41::iterm::Action;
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
        assert_eq!(sized_text41::parse(bytes), None);
    });
    assert_eq!(heap.count_total, 0);
}

#[test]
fn oversized_strings_cancel_once_and_recover_with_bounded_heap() {
    assert_eq!(sized_text41::MAX_PAYLOAD_BYTES, vtepp::STRING_PREFIX_LEN);
    let input = format!("\x1b]66;{}\x07\x1b]2;ok\x07", "a".repeat(1 << 20));
    for chunk in [1, 4096, input.len()] {
        let mut parser = Parser::with_command_limit(TextMode::Utf8, osc41::command_limit);
        let mut count = 0;
        let heap = allocation_counter::measure(|| {
            for bytes in input.as_bytes().chunks(chunk) {
                for action in parser.parse(bytes) {
                    match (count, action) {
                        (0, vtepp::Action::CancelOsc) => {}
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
