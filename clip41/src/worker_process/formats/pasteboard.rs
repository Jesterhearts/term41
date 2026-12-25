//! Check macOS clipboard sizes before copying or decoding an image.

use std::io::Cursor;

use arboard::ImageData;
use image::ImageDecoder;
use image::codecs::tiff::TiffDecoder;
use objc2_app_kit::NSPasteboard;
use objc2_foundation::NSString;

use super::PNG;
use super::decode_png;
use crate::ClipboardError;
use crate::MAX_CLIPBOARD_IMAGE_BYTES;

const PNG_TYPE: &str = "public.png";
const TIFF_TYPE: &str = "public.tiff";

pub(super) fn read(name: &str) -> Option<Vec<u8>> {
    objc2::rc::autoreleasepool(|_| {
        let data = NSPasteboard::generalPasteboard().dataForType(&NSString::from_str(name))?;
        (data.length() <= MAX_CLIPBOARD_IMAGE_BYTES).then(|| data.to_vec())
    })
}

pub(super) fn image() -> Result<ImageData<'static>, ClipboardError> {
    let representations = [PNG_TYPE, PNG, TIFF_TYPE]
        .into_iter()
        .filter_map(|name| read(name).map(|bytes| (name, bytes)));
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
