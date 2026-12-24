//! Legacy Windows readers expect a packed CF_DIB alongside the original PNG.

use super::Error;

fn dib(png: &[u8]) -> Result<Vec<u8>, Error> {
    let image = super::decode_png(png)?;
    let mut data = Vec::with_capacity(40 + image.bytes.len());
    // BITMAPINFOHEADER with negative height stores rows top to bottom.
    // At 32 bits per pixel each row is already DWORD aligned.
    data.extend(40u32.to_le_bytes());
    data.extend((image.width as i32).to_le_bytes());
    data.extend((-(image.height as i32)).to_le_bytes());
    data.extend(1u16.to_le_bytes());
    data.extend(32u16.to_le_bytes());
    data.resize(40, 0);
    for &[red, green, blue, alpha] in image.bytes.as_chunks::<4>().0 {
        // Flatten onto black so invisible RGB values stay invisible.
        let visible = |v: u8| ((u16::from(v) * u16::from(alpha) + 127) / 255) as u8;
        data.extend([visible(blue), visible(green), visible(red), 0]);
    }
    Ok(data)
}

#[cfg(windows)]
pub(super) fn write_mixed(parts: &super::Formats) -> Result<(), Error> {
    use clipboard_win::Clipboard;
    use clipboard_win::formats;
    use clipboard_win::options;
    use clipboard_win::raw;
    use clipboard_win::register_format;

    use super::HTML;
    use super::PNG;
    use super::mime;
    use super::platform_error;
    use super::transferable;

    enum Part<'a> {
        Text(&'a str),
        Html(u32, &'a str),
        Bytes(u32, &'a [u8]),
        Bitmap(Vec<u8>),
    }
    // Validate and decode before taking the clipboard lock or discarding
    // anything the user has copied.
    let mut prepared = Vec::new();
    for (name, bytes) in parts {
        let text = || std::str::from_utf8(bytes).map_err(|_| Error::ConversionFailure);
        if mime::is_text(name) {
            prepared.push(Part::Text(text()?));
        } else if name == HTML {
            let html = formats::Html::new().ok_or(Error::ClipboardNotSupported)?;
            prepared.push(Part::Html(html.code(), text()?));
        } else if transferable(name) {
            let target = if name == PNG { "PNG" } else { name };
            let format = register_format(target).ok_or(Error::ClipboardNotSupported)?;
            prepared.push(Part::Bytes(format.get(), bytes));
            if name == PNG {
                prepared.push(Part::Bitmap(dib(bytes)?));
            }
        } else {
            return Err(Error::ClipboardNotSupported);
        }
    }
    let _clipboard = Clipboard::new_attempts(10).map_err(|_| Error::ClipboardOccupied)?;
    clipboard_win::empty().map_err(platform_error)?;
    for part in prepared {
        match part {
            Part::Text(text) => raw::set_string_with(text, options::NoClear),
            Part::Html(format, text) => raw::set_html_with(format, text, options::NoClear),
            Part::Bytes(format, data) => raw::set_without_clear(format, data),
            Part::Bitmap(data) => raw::set_without_clear(formats::CF_DIB, &data),
        }
        .map_err(platform_error)?;
    }
    Ok(())
}

#[test]
fn legacy_bitmap_has_top_down_bgr_rows() {
    let image = arboard::ImageData {
        width: 1,
        height: 2,
        bytes: [1, 2, 3, 255, 5, 6, 7, 0].as_slice().into(),
    };
    let encoded = super::encode_png(image, 1024).unwrap();
    let bytes = dib(&encoded).unwrap();
    assert_eq!(
        &bytes[..16],
        &[40, 0, 0, 0, 1, 0, 0, 0, 254, 255, 255, 255, 1, 0, 32, 0]
    );
    assert_eq!(&bytes[40..], &[3, 2, 1, 0, 0, 0, 0, 0]);
    assert!(dib(b"not an image").is_err());
}
