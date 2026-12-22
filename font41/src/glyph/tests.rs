use super::Glyph;
use super::INVALID;
use super::MAX_POINTS;
use super::Placement;

fn record(
    last: u16,
    data: &[u8],
) -> Vec<u8> {
    let mut record = vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    record.extend(last.to_be_bytes());
    record.extend([0, 0]);
    record.extend(data);
    record
}

#[test]
fn repeated_flags_cannot_exceed_either_point_limit() {
    let decode = |bytes: &[u8]| Glyph::decode(bytes, Placement::default());
    let mut flags = [0x39, 255].repeat(MAX_POINTS / 256);
    flags.extend([0x39, (MAX_POINTS % 256 - 1) as u8]);
    let last = (MAX_POINTS - 1) as u16;
    assert!(decode(&record(last, &flags)).is_ok());
    assert_eq!(decode(&record(last - 1, &flags)), Err(INVALID));
    assert_eq!(decode(&record(last + 1, &[])), Err("outline_too_large"));
    assert_eq!(decode(&record(u16::MAX, &[])), Err("outline_too_large"));
}

#[test]
fn bad_endpoints_hinting_and_coordinate_overflow_are_rejected() {
    let decode = |bytes: &[u8]| Glyph::decode(bytes, Placement::default());
    let mut duplicate = record(0, &[0, 0, 0x31]);
    duplicate[1] = 2;
    assert_eq!(decode(&duplicate), Err(INVALID));
    let mut hinted = record(0, &[0, 0x31]);
    hinted[13] = 1;
    assert_eq!(decode(&hinted), Err("hinting_unsupported"));
    assert_eq!(decode(&record(1, &[0x21, 0x33, 127, 255, 1])), Err(INVALID));
    assert_eq!(decode(&record(0, &[0xb1])), Err(INVALID));
}

#[test]
fn blank_records_have_no_ink_and_still_require_a_complete_header() {
    for size in [10, 12] {
        let glyph = Glyph::decode(&vec![0; size], Placement::default()).unwrap();
        assert!(glyph.rasterize(10, 20, 15.).is_none());
    }
    assert_eq!(Glyph::decode(&[0; 9], Placement::default()), Err(INVALID));
}

#[test]
fn placement_uses_the_authored_extent_and_clips_to_the_span() {
    let square = record(3, &[0x31, 0x33, 0x35, 0x23, 100, 100, 100]);
    for (params, expected) in [
        ("upm=200", [5, 15, 15, 25]),
        ("size=advance;align=center,start", [0, 20, 20, 40]),
        ("size=advance;align=center,end", [0, 0, 20, 20]),
        ("size=advance;align=center,baseline", [0, 10, 20, 30]),
        ("size=height", [0, 0, 20, 40]),
        ("size=cover", [0, 0, 20, 40]),
        ("size=stretch;aw=200;lh=200;ymin=-100", [0, 0, 10, 20]),
        ("size=stretch;pad=0.25,0.5,0,0", [0, 10, 10, 40]),
        ("size=stretch;pad=0.5,0,0.5,0", [0, 0, 20, 40]),
    ] {
        let mut metrics = Placement::default();
        for field in params.split(';') {
            let (key, value) = field.split_once('=').unwrap();
            assert!(metrics.set(key, value).unwrap());
        }
        let glyph = Glyph::decode(&square, metrics).unwrap();
        let raster = glyph.rasterize(20, 40, 30.).unwrap();
        let [left, top, right, bottom] = expected;
        for (i, pixel) in raster.bitmap.as_chunks::<4>().0.iter().enumerate() {
            let inside = (left..right).contains(&(i % 20)) && (top..bottom).contains(&(i / 20));
            assert_eq!(
                pixel[3],
                if inside { 255 } else { 0 },
                "{params}, pixel {i}"
            );
        }
    }
}

#[test]
fn a_dense_zigzag_cannot_overload_one_scanline() {
    let mut flags = [0x35, 0x15].repeat(257);
    flags.extend([1; 514]);
    let glyph = Glyph::decode(&record(513, &flags), Placement::default()).unwrap();
    assert!(glyph.rasterize(8, 16, 12.).is_none());
}

#[test]
fn short_deltas_and_implied_midpoints_render_with_bounded_work() {
    // Four off-curve corners with implicit on-curve points between them.
    let data = record(3, &[0x30, 0x32, 0x34, 0x22, 100, 100, 100]);
    let mut metrics = Placement::default();
    metrics.set("size", "stretch").unwrap();
    for i in 0..data.len() {
        assert_eq!(Glyph::decode(&data[..i], metrics), Err(INVALID));
    }
    let glyph = Glyph::decode(&data, metrics).unwrap();
    let raster = glyph.rasterize(16, 16, 12.).unwrap();
    assert_eq!(raster.bitmap[3], 0);
    assert_eq!(raster.bitmap[4 * (8 * 16 + 8) + 3], 255);
    assert!(glyph.rasterize(u32::MAX, 16, 12.).is_none());
    metrics.set("aw", "1").unwrap();
    let huge = Glyph::decode(&data, metrics).unwrap();
    assert!(huge.rasterize(128, 16, 12.).is_none());
}
