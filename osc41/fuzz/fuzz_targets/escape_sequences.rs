#![no_main]

use libfuzzer_sys::fuzz_target;
use osc41::iterm::ColorTarget;
use osc41::iterm::Command;
use vte_mode41::TextMode;
use vtepp::Action;
use vtepp::Parser;

fn check_payload(data: &[u8]) {
    if let Some(Some(title)) = osc41::parse_title(data) {
        assert!(title.len() <= vtepp::STRING_PREFIX_LEN);
        assert_eq!(title.as_bytes(), data);
    }
    if let Some(osc41::directory::DirectoryAction::Set { path, .. }) =
        osc41::directory::parse_absolute_or_file(data)
    {
        assert!(path.is_absolute());
    }
    match osc41::iterm::parse_command(data) {
        Command::Metadata(osc41::iterm::Action::SetUserVar { name, value }) => {
            assert!((1..=256).contains(&name.len()));
            assert!(value.is_none_or(|text| text.len() <= 4096));
        }
        Command::Notification(notification) => {
            assert!(notification.title.len() <= 128);
            assert!(notification.subtitle.len() <= 128);
            assert!(notification.message.len() <= 512);
        }
        Command::SetColor(ColorTarget::Indexed(index), _) => assert!(index < 16),
        Command::Copy(encoded) => {
            assert!(!encoded.is_empty());
            assert_eq!(data.strip_prefix(b"Copy=:"), Some(encoded));
        }
        _ => {}
    }
    if let osc41::hyperlink::HyperlinkAction::Open { uri, .. } = osc41::hyperlink::parse(data) {
        assert!(!uri.is_empty() && uri.len() <= osc41::hyperlink::MAX_URI_BYTES);
        assert!(uri.chars().all(osc41::is_metadata_character));
    }
    if let Some(command) = osc41::sized_text::parse(data) {
        assert!((1..=7).contains(&command.size.rows()));
        assert!(command.width <= 7);
        assert!(!command.text.chars().any(char::is_control));
        // A single invalid byte can become a three-byte replacement character.
        assert!((1..=3 * osc41::sized_text::MAX_TEXT_BYTES).contains(&command.text.len()));
    }
}

#[derive(Debug, PartialEq)]
enum Event {
    Osc(Vec<u8>, vtepp::OscTerminator),
    Apc(Vec<u8>),
    CancelOsc,
    CancelApc,
}

fn strings(
    data: &[u8],
    chunk: usize,
) -> Vec<Event> {
    let mut parser = Parser::with_command_limit(TextMode::Utf8, |kind, prefix| match kind {
        vtepp::StringKind::Osc => osc41::command_limit(prefix),
        vtepp::StringKind::Apc => vtepp::STRING_PREFIX_LEN,
    });
    let mut events = Vec::new();
    for bytes in data.chunks(chunk) {
        let mut index = 0;
        let mut actions = parser.parse(bytes);
        while let Some(action) = actions.next_action() {
            // Allow pending actions and incomplete UTF-8 carried from the
            // previous slice.
            assert!(index < 2 * bytes.len() + 8);
            index += 1;
            events.push(match action {
                Action::OscDispatch(payload, end) => Event::Osc(payload.to_vec(), end),
                Action::ApcDispatch(payload) => Event::Apc(payload.to_vec()),
                Action::CancelOsc { .. } => Event::CancelOsc,
                Action::CancelApc { .. } => Event::CancelApc,
                _ => continue,
            });
        }
    }
    events
}

fuzz_target!(|data: &[u8]| {
    check_payload(data);
    let whole = strings(data, data.len().max(1));
    assert_eq!(whole, strings(data, 1));
    if data.len() > 4096 {
        assert_eq!(whole, strings(data, 4096));
    }
    for event in whole {
        if let Event::Osc(payload, _) = event {
            check_payload(&payload);
            check_payload(osc41::split_osc(&payload).1);
        }
    }
});
