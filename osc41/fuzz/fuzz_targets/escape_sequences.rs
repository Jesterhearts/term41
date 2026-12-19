#![no_main]

use libfuzzer_sys::fuzz_target;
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
    if let osc41::iterm::Action::SetUserVar { name, value } = osc41::iterm::parse(data) {
        assert!((1..=256).contains(&name.len()));
        assert!(value.is_none_or(|text| text.len() <= 4096));
    }
    if let osc41::hyperlink::HyperlinkAction::Open { uri, .. } = osc41::hyperlink::parse(data) {
        assert!(!uri.is_empty() && uri.len() <= osc41::hyperlink::MAX_URI_BYTES);
        assert!(uri.chars().all(osc41::is_metadata_character));
    }
    if let Some(command) = sized_text41::parse(data) {
        assert!((1..=7).contains(&command.size.rows()));
        assert!(command.width <= 7);
        assert!(!command.text.chars().any(char::is_control));
        // A single invalid byte can become a three-byte replacement character.
        assert!((1..=3 * sized_text41::MAX_TEXT_BYTES).contains(&command.text.len()));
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
    let mut parser = Parser::with_command_limit(TextMode::Utf8, osc41::command_limit);
    let mut events = Vec::new();
    for bytes in data.chunks(chunk) {
        for (index, action) in parser.parse(bytes).enumerate() {
            // Allow pending actions and incomplete UTF-8 carried from the
            // previous slice.
            assert!(index < 2 * bytes.len() + 8);
            events.push(match action {
                Action::OscDispatch(payload, end) => Event::Osc(payload, end),
                Action::ApcDispatch(payload) => Event::Apc(payload),
                Action::CancelOsc => Event::CancelOsc,
                Action::CancelApc => Event::CancelApc,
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
