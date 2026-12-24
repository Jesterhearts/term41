use read_fonts::TableProvider;

pub(crate) fn charmap_lookup(
    font: &read_fonts::FontRef<'_>,
    ch: char,
) -> u32 {
    font.cmap()
        .ok()
        .and_then(|cmap| cmap.best_subtable())
        .and_then(|(_, _, subtable)| subtable.map_codepoint(ch))
        .map_or(0, |gid| gid.to_u32())
}

#[test]
fn lookup_uses_the_same_subtable_as_coverage() {
    // The BMP table maps A and B. The full Unicode table maps A to a
    // different glyph and has no B. Put the BMP table first in the file.
    let bmp = [
        4_u16,
        32,
        0,
        4,
        4,
        1,
        0,
        0x42,
        0xFFFF,
        0,
        0x41,
        0xFFFF,
        1_u16.wrapping_sub(0x41),
        1,
        0,
        0,
    ];
    let full_unicode = [0x000C_0000_u32, 28, 0, 1, 0x41, 0x41, 3];
    let mut font = Vec::new();
    for value in [
        0x0001_0000_u32,
        0x0001_0010,
        0,
        u32::from_be_bytes(*b"cmap"),
        0,
        28,
        80,
    ] {
        font.extend(value.to_be_bytes());
    }
    for value in [0_u16, 2, 3, 1, 0, 20, 3, 10, 0, 52].into_iter().chain(bmp) {
        font.extend(value.to_be_bytes());
    }
    for value in full_unicode {
        font.extend(value.to_be_bytes());
    }

    let font = read_fonts::FontRef::new(&font).unwrap();
    assert_eq!(charmap_lookup(&font, 'A'), 3);
    assert_eq!(charmap_lookup(&font, 'B'), 0);
}
