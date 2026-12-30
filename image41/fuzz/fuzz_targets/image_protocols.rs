#![no_main]

use image41::DecodedImage;
use libfuzzer_sys::fuzz_target;

const DECODED_LIMIT: usize = 256 * 1024;
const PAYLOAD_LIMIT: usize = 16 * 1024;
const ITERM_BASE64_LIMIT: usize = 4 * 1024;

fuzz_target!(|input: &[u8]| {
    let Some((&protocol, payload)) = input.split_first() else {
        return;
    };
    if payload.len() > PAYLOAD_LIMIT {
        return;
    }

    if protocol & 8 != 0 {
        parse_control_sequences(protocol, payload);
        return;
    }

    let image = match protocol & 3 {
        0 => image41::decode_image_bounded(payload, DECODED_LIMIT),
        1 => decode_sixel(payload, protocol & 4 != 0),
        2 => {
            let command = image41::kitty::parse_command(payload);
            let Some(data) = command.action.ok().and_then(|action| action.image_data()) else {
                return;
            };
            if data.medium != image41::kitty::TransmissionMedium::Direct {
                return;
            }
            image41::kitty::try_decode_payload_with_limits(
                &data,
                &command.payload,
                DECODED_LIMIT,
                DECODED_LIMIT,
            )
            .ok()
        }
        _ => image41::iterm::parse_file(payload, ITERM_BASE64_LIMIT)
            .and_then(|command| image41::decode_image_bounded(&command.payload, DECODED_LIMIT)),
    };
    if let Some(image) = image {
        assert_decoded_image(image);
    }
});

fn parse_control_sequences(
    selector: u8,
    payload: &[u8],
) {
    let (prefix, suffix): (&[u8], &[u8]) = match selector & 7 {
        0 => (b"\x1b[", b"m"),
        1 => (b"\x1b]", b"\x07"),
        2 => (b"\x1b_G", b"\x1b\\"),
        3 => (b"\x1bP", b"q\x1b\\"),
        _ => (b"", b""),
    };
    let sequence = [prefix, payload, suffix].concat();
    let chunk_size = usize::from(selector >> 4) + 1;
    let mut parser = vtepp::Parser::new();
    for chunk in sequence.chunks(chunk_size) {
        let mut actions = parser.parse(chunk);
        while let Some(action) = actions.next_action() {
            match action {
                vtepp::Action::CsiDispatch { params, .. } | vtepp::Action::Hook { params, .. } => {
                    assert!(params.iter().all(|group| !group.is_empty()));
                    assert!(params.iter().map(<[u16]>::len).sum::<usize>() <= 32);
                }
                vtepp::Action::OscDispatch(bytes, _) | vtepp::Action::ApcDispatch(bytes) => {
                    assert!(bytes.len() <= sequence.len());
                }
                _ => {}
            }
        }
    }
}

fn decode_sixel(
    payload: &[u8],
    transparent: bool,
) -> Option<DecodedImage> {
    let mut parser = vtepp::Parser::new();
    let header: &[u8] = if transparent { b"\x1bP;1q" } else { b"\x1bPq" };
    let mut actions = parser.parse(header);
    let Some(vtepp::Action::Hook { params, .. }) = actions.next_action() else {
        unreachable!("both headers start a sixel");
    };
    image41::sixel::parse_sixel(*params, payload, DECODED_LIMIT)
}

fn assert_decoded_image(image: DecodedImage) {
    assert!(image.width > 0 && image.height > 0);
    assert!(!image.frames.is_empty());
    let expected = u128::from(image.width) * u128::from(image.height) * 4;
    assert!(expected * image.frames.len() as u128 <= DECODED_LIMIT as u128);
    assert!(
        image
            .frames
            .iter()
            .all(|frame| frame.pixels.len() as u128 == expected)
    );
}
