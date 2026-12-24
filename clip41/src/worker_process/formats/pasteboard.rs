//! Check macOS clipboard sizes before copying or decoding an image.

use std::io::Cursor;

use arboard::Error;
use arboard::ImageData;
use image::ImageDecoder;
use image::codecs::tiff::TiffDecoder;
use objc2_app_kit::NSPasteboard;
use objc2_foundation::NSString;

use super::image_too_large;
use crate::MAX_CLIPBOARD_IMAGE_BYTES;

pub(super) fn read(name: &str) -> Option<Vec<u8>> {
    objc2::rc::autoreleasepool(|_| {
        let data = NSPasteboard::generalPasteboard().dataForType(&NSString::from_str(name))?;
        (data.length() <= MAX_CLIPBOARD_IMAGE_BYTES).then(|| data.to_vec())
    })
}

pub(super) fn image() -> Result<ImageData<'static>, Error> {
    let bytes = read("public.tiff").ok_or(Error::ContentNotAvailable)?;
    decode(&bytes, MAX_CLIPBOARD_IMAGE_BYTES as u64)
}

fn decode(
    bytes: &[u8],
    limit: u64,
) -> Result<ImageData<'static>, Error> {
    let mut decoder = TiffDecoder::new(Cursor::new(bytes)).map_err(|_| Error::ConversionFailure)?;
    let (width, height) = decoder.dimensions();
    // A grayscale source can fit the decoder budget but exceed it after
    // conversion to RGBA. Check both layouts before allocating either.
    if u64::from(width) * u64::from(height) > limit / 4 || decoder.total_bytes() > limit {
        return Err(image_too_large());
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(2 * limit);
    decoder
        .set_limits(limits)
        .map_err(|_| Error::ConversionFailure)?;
    let image = image::DynamicImage::from_decoder(decoder).map_err(|_| Error::ConversionFailure)?;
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
    assert!(decode(bytes.get_ref(), 7).is_err());
    assert_eq!(decode(bytes.get_ref(), 1024 * 1024).unwrap().bytes.len(), 8);
}
