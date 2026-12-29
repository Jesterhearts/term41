//! Check macOS clipboard sizes before copying or decoding an image.

use std::io::Cursor;

use arboard::ImageData;
use image::ImageDecoder;
use image::codecs::tiff::TiffDecoder;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::NSPasteboard;
use objc2_app_kit::NSPasteboardItem;
use objc2_foundation::NSArray;
use objc2_foundation::NSData;
use objc2_foundation::NSString;

use super::HTML;
use super::PNG;
use super::decode_png;
use super::extended::Representation;
use crate::ClipboardError;
use crate::MAX_CLIPBOARD_IMAGE_BYTES;

const TEXT_TYPE: &str = "public.utf8-plain-text";
const HTML_TYPE: &str = "public.html";
const PNG_TYPE: &str = "public.png";
const TIFF_TYPE: &str = "public.tiff";

pub(super) fn offered() -> Vec<String> {
    objc2::rc::autoreleasepool(|_| {
        let Some(types) = NSPasteboard::generalPasteboard().types() else {
            return Vec::new();
        };
        types.iter().map(|name| name.to_string()).collect()
    })
}

pub(super) fn read(
    name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ClipboardError> {
    objc2::rc::autoreleasepool(|_| {
        let Some(data) = NSPasteboard::generalPasteboard().dataForType(&NSString::from_str(name))
        else {
            return Ok(None);
        };
        if data.length() > max_bytes {
            return Err(ClipboardError::ConversionFailed);
        }
        Ok(Some(data.to_vec()))
    })
}

pub(super) fn write_mixed(parts: &[Representation<'_>]) -> Result<(), ClipboardError> {
    objc2::rc::autoreleasepool(|_| {
        let item = NSPasteboardItem::new();
        for part in parts {
            let ok = match part {
                Representation::Text(text) => item
                    .setString_forType(&NSString::from_str(text), &NSString::from_str(TEXT_TYPE)),
                Representation::Html(html) => item
                    .setString_forType(&NSString::from_str(html), &NSString::from_str(HTML_TYPE)),
                Representation::Other(name, bytes) => {
                    let target = if *name == PNG {
                        PNG_TYPE
                    } else if *name == HTML {
                        HTML_TYPE
                    } else {
                        name
                    };
                    item.setData_forType(&NSData::with_bytes(bytes), &NSString::from_str(target))
                }
            };
            if !ok {
                return Err(ClipboardError::backend(
                    "Could not attach representation to macOS pasteboard item",
                ));
            }
        }
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        let objects = NSArray::from_retained_slice(&[ProtocolObject::from_retained(item)]);
        if !pasteboard.writeObjects(&objects) {
            return Err(ClipboardError::backend("NSPasteboard::writeObjects failed"));
        }
        Ok(())
    })
}

pub(super) fn image() -> Result<ImageData<'static>, ClipboardError> {
    let representations = [PNG_TYPE, PNG, TIFF_TYPE].into_iter().filter_map(|name| {
        read(name, MAX_CLIPBOARD_IMAGE_BYTES)
            .ok()
            .flatten()
            .map(|bytes| (name, bytes))
    });
    decode_image(representations)
}

fn decode_image(
    representations: impl IntoIterator<Item = (&'static str, Vec<u8>)>
) -> Result<ImageData<'static>, ClipboardError> {
    let mut failure = ClipboardError::ContentNotAvailable;
    for (name, bytes) in representations {
        let decoded = if name == TIFF_TYPE {
            decode_tiff(&bytes, MAX_CLIPBOARD_IMAGE_BYTES as u64)
        } else {
            decode_png(&bytes)
        };
        match decoded {
            Ok(image) => return Ok(image),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

fn decode_tiff(
    bytes: &[u8],
    limit: u64,
) -> Result<ImageData<'static>, ClipboardError> {
    let mut decoder =
        TiffDecoder::new(Cursor::new(bytes)).map_err(|_| ClipboardError::ConversionFailed)?;
    let (width, height) = decoder.dimensions();
    // A grayscale source can fit the decoder budget but exceed it after
    // conversion to RGBA. Check both layouts before allocating either.
    if u64::from(width) * u64::from(height) > limit / 4 || decoder.total_bytes() > limit {
        return Err(ClipboardError::TooLarge);
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(2 * limit);
    decoder
        .set_limits(limits)
        .map_err(|_| ClipboardError::ConversionFailed)?;
    let image =
        image::DynamicImage::from_decoder(decoder).map_err(|_| ClipboardError::ConversionFailed)?;
    Ok(ImageData {
        width: width as usize,
        height: height as usize,
        bytes: image.into_rgba8().into_raw().into(),
    })
}

#[test]
fn expansion_to_rgba_must_fit() {
    let mut bytes = Cursor::new(Vec::new());
    image::GrayImage::new(2, 1)
        .write_to(&mut bytes, image::ImageFormat::Tiff)
        .unwrap();
    assert!(decode_tiff(bytes.get_ref(), 7).is_err());
    assert_eq!(
        decode_tiff(bytes.get_ref(), 1024 * 1024)
            .unwrap()
            .bytes
            .len(),
        8
    );
}

#[test]
fn png_only_and_tiff_fallback_preserve_mixed_transparency() {
    let pixels = [1, 2, 3, 0, 4, 5, 6, 127, 7, 8, 9, 255];
    let png = super::encode_png(
        ImageData {
            width: 3,
            height: 1,
            bytes: pixels.as_slice().into(),
        },
        1024,
    )
    .unwrap();
    let mut tiff = Cursor::new(Vec::new());
    image::RgbaImage::from_raw(3, 1, pixels.to_vec())
        .unwrap()
        .write_to(&mut tiff, image::ImageFormat::Tiff)
        .unwrap();
    let tiff = tiff.into_inner();
    for representations in [
        vec![(PNG_TYPE, png.clone())],
        vec![(PNG, png), (TIFF_TYPE, b"invalid TIFF".to_vec())],
        vec![(PNG_TYPE, b"invalid PNG".to_vec()), (TIFF_TYPE, tiff)],
    ] {
        let decoded = decode_image(representations).unwrap();
        assert_eq!((decoded.width, decoded.height), (3, 1));
        assert_eq!(decoded.bytes.as_ref(), pixels);
    }
}
