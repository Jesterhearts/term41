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

    let image = match protocol & 3 {
        0 => image41::decode_image_bounded(payload, DECODED_LIMIT),
        1 => decode_sixel(payload, protocol & 4 != 0),
        2 => {
            let command = image41::kitty::parse_command(payload);
            if command.transmission != b'd' {
                return;
            }
            image41::kitty::decode_payload_bounded(&command, &command.payload, DECODED_LIMIT)
        }
        _ => image41::iterm::parse_file(payload, ITERM_BASE64_LIMIT)
            .and_then(|command| image41::decode_image_bounded(&command.payload, DECODED_LIMIT)),
    };
    if let Some(image) = image {
        assert_decoded_image(image);
    }
});

fn decode_sixel(
    payload: &[u8],
    transparent: bool,
) -> Option<DecodedImage> {
    let mut parser = vtepp::Parser::new();
    let header: &[u8] = if transparent { b"\x1bP;1q" } else { b"\x1bPq" };
    let Some(vtepp::Action::Hook { params, .. }) = parser.parse(header).next() else {
        unreachable!("both headers start a sixel");
    };
    image41::sixel::parse_sixel(params, payload, DECODED_LIMIT)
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
