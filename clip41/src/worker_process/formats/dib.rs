//! Prepare native Windows clipboard formats before replacing the clipboard.

#[cfg(windows)]
use super::Formats;
#[cfg(windows)]
use super::HTML;
#[cfg(windows)]
use super::PNG;
#[cfg(windows)]
use super::mime;
#[cfg(windows)]
use super::transferable;
use crate::ClipboardError;

fn dib(png: &[u8]) -> Result<Vec<u8>, ClipboardError> {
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
#[allow(unsafe_code)]
pub(super) fn register_format(name: &str) -> Result<u32, ClipboardError> {
    let mut wide: Vec<_> = name.encode_utf16().collect();
    if wide.is_empty() || wide.len() > 255 || wide.contains(&0) {
        return Err(ClipboardError::NotSupported);
    }
    wide.push(0);
    // SAFETY: The buffer contains a single NUL-terminated UTF-16 string and
    // stays alive for the call. Supplying it directly avoids the library's
    // UTF-16 conversion buffer, which is one unit too short for some names.
    unsafe { clipboard_win::raw::register_raw_format(&wide) }
        .map(std::num::NonZeroU32::get)
        .ok_or(ClipboardError::NotSupported)
}

#[cfg(windows)]
enum Part<'a> {
    Text(&'a str),
    Html(u32, &'a str),
    Bytes(u32, &'a [u8]),
    Bitmap(Vec<u8>),
}

#[cfg(windows)]
fn prepare_write(parts: &Formats) -> Result<Vec<Part<'_>>, ClipboardError> {
    let mut prepared = Vec::new();
    for (name, bytes) in parts {
        let text = || std::str::from_utf8(bytes).map_err(|_| ClipboardError::ConversionFailed);
        if mime::is_text(name) {
            prepared.push(Part::Text(text()?));
        } else if name == HTML {
            let html = clipboard_win::formats::Html::new().ok_or(ClipboardError::NotSupported)?;
            prepared.push(Part::Html(html.code(), text()?));
        } else if transferable(name) {
            let target = if name == PNG { "PNG" } else { name };
            prepared.push(Part::Bytes(register_format(target)?, bytes));
            if name == PNG {
                prepared.push(Part::Bitmap(dib(bytes)?));
            }
        } else {
            return Err(ClipboardError::NotSupported);
        }
    }
    Ok(prepared)
}

#[cfg(windows)]
pub(super) fn offered() -> Vec<String> {
    let Ok(_clipboard) = clipboard_win::Clipboard::new_attempts(10) else {
        return Vec::new();
    };
    clipboard_win::raw::EnumFormats::new()
        .filter_map(clipboard_win::raw::format_name_big)
        .collect()
}

#[cfg(windows)]
pub(super) fn read(
    name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ClipboardError> {
    let Ok(format) = register_format(name) else {
        return Ok(None);
    };
    let Ok(bytes) = clipboard_win::get_clipboard(clipboard_win::formats::RawData(format)) else {
        return Ok(None);
    };
    if bytes.len() > max_bytes {
        return Err(ClipboardError::ConversionFailed);
    }
    Ok(Some(bytes))
}

#[cfg(windows)]
pub(super) fn write_mixed(parts: &Formats) -> Result<(), ClipboardError> {
    use clipboard_win::Clipboard;
    use clipboard_win::formats;
    use clipboard_win::options;
    use clipboard_win::raw;

    // Reject the whole write before discarding anything the user has copied.
    let prepared = prepare_write(parts)?;
    let _clipboard = Clipboard::new_attempts(10).map_err(|_| ClipboardError::Occupied)?;
    clipboard_win::empty().map_err(ClipboardError::backend)?;
    for part in prepared {
        match part {
            Part::Text(text) => raw::set_string_with(text, options::NoClear),
            Part::Html(format, text) => raw::set_html_with(format, text, options::NoClear),
            Part::Bytes(format, data) => raw::set_without_clear(format, data),
            Part::Bitmap(data) => raw::set_without_clear(formats::CF_DIB, &data),
        }
        .map_err(ClipboardError::backend)?;
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn custom_names_are_checked_before_replacing_the_clipboard() {
    let mut parts = vec![(mime::TEXT.into(), b"new clipboard text".as_slice().into())];
    for len in [51, 52, 53, 255, 256] {
        let name = format!("application/{}", "x".repeat(len - "application/".len()));
        parts.truncate(1);
        parts.push((name.clone(), [0, 255].as_slice().into()));
        if len == 256 {
            // A valid first part must not make a rejected write publishable.
            assert!(matches!(
                prepare_write(&parts),
                Err(ClipboardError::NotSupported)
            ));
        } else {
            let prepared = prepare_write(&parts).unwrap();
            assert!(matches!(
                prepared.as_slice(),
                [Part::Text("new clipboard text"), Part::Bytes(format, [0, 255])]
                    if clipboard_win::raw::format_name_big(*format).as_deref() == Some(name.as_str())
            ));
        }
    }
    parts[1].0 = "DELETE".into();
    assert!(matches!(
        prepare_write(&parts),
        Err(ClipboardError::NotSupported)
    ));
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
