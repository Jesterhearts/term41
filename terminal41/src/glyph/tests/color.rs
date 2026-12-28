use font41::GlyphRasterRequest;

use super::*;

// Palette zero: opaque red and blue.
const PALETTE: &[u8] = &[
    0, 0, 0, 2, 0, 1, 0, 2, 0, 0, 0, 14, 0, 0, 0, 0, 255, 255, 255, 0, 0, 255,
];
const RED: &[u8] = &[2, 0, 0, 64, 0];
const FG: &[u8] = &[2, 255, 255, 64, 0];

fn container(
    outlines: &[&[u8]],
    table: &[u8],
    palette: &[u8],
) -> Vec<u8> {
    let mut result = (outlines.len() as u16).to_be_bytes().to_vec();
    for data in outlines.iter().copied().chain([table, palette]) {
        result.extend((data.len() as u16).to_be_bytes());
        result.extend(data);
    }
    result
}

fn register(
    t: &mut TestTerm,
    format: &str,
    bytes: &[u8],
) -> String {
    send(
        t,
        &format!(
            "r;cp=100000;fmt={format};size=stretch;{}",
            STANDARD.encode(bytes)
        ),
    )
}

fn table_v1(paint: &[u8]) -> Vec<u8> {
    let mut table = vec![0; 34];
    table[1] = 1;
    table[17] = 34;
    // One base record: glyph 0, root immediately after the record.
    table.extend([0, 0, 0, 1, 0, 0, 0, 0, 0, 10]);
    table.extend(paint);
    table
}

fn masked(brush: &[u8]) -> Vec<u8> {
    let mut paint = vec![10, 0, 0, 6, 0, 0];
    paint.extend(brush);
    paint
}

fn layered(
    root: &[u8],
    children: &[&[u8]],
) -> Vec<u8> {
    let mut table = table_v1(root);
    let start = table.len() as u32;
    table[18..22].copy_from_slice(&start.to_be_bytes());
    table.extend((children.len() as u32).to_be_bytes());
    let mut offset = 4 + 4 * children.len() as u32;
    for child in children {
        table.extend(offset.to_be_bytes());
        offset += child.len() as u32;
    }
    for child in children {
        table.extend(*child);
    }
    container(&[&STANDARD.decode(SQUARE).unwrap()], &table, &[])
}

fn v1(
    paint: &[u8],
    palette: &[u8],
) -> Vec<u8> {
    container(
        &[&STANDARD.decode(SQUARE).unwrap()],
        &table_v1(paint),
        palette,
    )
}

fn raster(
    t: &TestTerm,
    changes_with_fg: bool,
) -> font41::RasterizedGlyph {
    let mut fonts = FontSystem::embedded(16., 1);
    let glyphs = t.drcs_render_glyphs();
    let ctx = DrcsContext {
        geometry: DrcsGeometryClass::Col80Line24,
        glyphs: &glyphs,
    };
    let shaped = fonts.shape_row_with_drcs(
        &[SmolStr::new("\u{100000}")],
        &[CellAttrs::empty()],
        Some(ctx),
    );
    let mut request = GlyphRasterRequest::unscaled(&shaped[0], [0, 255, 0]);
    request.drcs = Some(ctx);
    let key = request.cache_key(&fonts);
    let result = request.rasterize(&fonts);
    assert!(result.is_color);
    request.foreground = [255, 0, 255];
    assert_eq!(key != request.cache_key(&fonts), changes_with_fg);
    assert_eq!(
        result.bitmap != request.rasterize(&fonts).bitmap,
        changes_with_fg
    );
    result
}

#[test]
fn fonttools_blank_base_and_clip_box_render_without_a_base_outline() {
    // Compiled with fontTools from font41's colr-clip-test.ttf, with
    // .notdef removed and clipFill remapped to glyph zero.
    let encoded = concat!(
        "AAMAAAAAABoAAQCWAMgCvALuAAMAADcRIRGWAibIAib92gBSAAEAAAAAAAAAAAAAAAAAAAAi",
        "AAAAAAAAAD0AAAAAAAAAAAAAAAIAAAAAABYAAQAAABAKAAAGAAICAABAAAEAAAABAAAAAAAADAEAlgDIArwC7gASAAAAAQABAAEAAAAOAAAAAP//"
    );
    let mut t = TestTerm::new_80x24();
    assert!(register(&mut t, "colrv1", &STANDARD.decode(encoded).unwrap()).contains("status=0"));
    let glyph = raster(&t, false);
    assert!(
        glyph
            .bitmap
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p == &[255, 0, 0, 255])
    );
}

#[test]
fn blank_bases_without_clip_boxes_fit_the_transformed_layers() {
    let mut t = TestTerm::new_80x24();
    let table = [
        0, 0, 0, 1, 0, 0, 0, 14, 0, 0, 0, 20, 0, 2, 0, 0, 0, 0, 0, 2, 0, 1, 0, 0, 0, 2, 0, 1,
    ];
    // Squares above and below the em square, both outside 0..1000.
    let shifted = |y: i16| {
        let mut square = STANDARD.decode(SQUARE).unwrap();
        square[14] = 0x11;
        square.splice(22..22, y.to_be_bytes());
        square
    };
    let bytes = container(&[&[], &shifted(1500), &shifted(-1500)], &table, PALETTE);
    assert!(register(&mut t, "colrv0", &bytes).contains("status=0"));
    let glyph = raster(&t, false);
    assert_eq!(&glyph.bitmap[..4], &[255, 0, 0, 255]);
    assert_eq!(glyph.bitmap.last_chunk::<4>().unwrap(), &[0, 0, 255, 255]);
    assert_eq!(glyph.bitmap[glyph.bitmap.len() / 2 + 3], 0);

    let mut translated = vec![14, 0, 0, 8, 0, 0, 7, 208, 10, 0, 0, 6, 0, 1];
    translated.extend(RED);
    let square = STANDARD.decode(SQUARE).unwrap();
    let bytes = container(&[&[], &square], &table_v1(&translated), PALETTE);
    assert!(register(&mut t, "colrv1", &bytes).contains("status=0"));
    assert!(
        raster(&t, false)
            .bitmap
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p == &[255, 0, 0, 255])
    );
}

#[test]
fn zero_period_gradients_are_transparent_and_unbounded_solids_fill_the_span() {
    let mut t = TestTerm::new_80x24();
    for extend in [1, 2] {
        let brush = [
            4, 0, 0, 16, 0, 0, 0, 0, 3, 232, 0, 0, 0, 0, 3, 232, extend, 0, 2, 0, 0, 0, 0, 64, 0,
            0, 0, 0, 1, 64, 0,
        ];
        assert!(register(&mut t, "colrv1", &v1(&brush, PALETTE)).contains("status=0"));
        assert!(raster(&t, false).bitmap.iter().all(|b| *b == 0));
    }
    assert!(register(&mut t, "colrv1", &v1(RED, PALETTE)).contains("status=0"));
    assert!(
        raster(&t, false)
            .bitmap
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p == &[255, 0, 0, 255])
    );
}

#[test]
fn v0_layers_share_the_base_extent_and_follow_the_cell_foreground() {
    let table = [
        0, 0, 0, 1, 0, 0, 0, 14, 0, 0, 0, 20, 0, 2, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 1, 255, 255,
    ];
    let square = STANDARD.decode(SQUARE).unwrap();
    let mut half = square.clone();
    half[18..22].copy_from_slice(&[1, 244, 254, 12]);
    let bytes = container(&[&square, &half], &table, PALETTE);
    let mut t = TestTerm::new_80x24();
    assert!(register(&mut t, "colrv0", &bytes).contains("status=0"));
    let glyph = raster(&t, true);
    assert_eq!(&glyph.bitmap[..4], &[0, 255, 0, 255]);
    assert_eq!(glyph.bitmap.last_chunk::<4>().unwrap(), &[255, 0, 0, 255]);
    for bad in [
        container(&[&square], &table, PALETTE),
        container(&[&square, &half], &table, &[]),
        container(&[&square, &half], &table, &PALETTE[..17]),
    ] {
        assert!(register(&mut t, "colrv0", &bad).contains("malformed_payload"));
    }
}

#[test]
fn v1_foreground_needs_no_palette_and_composites_in_painter_order() {
    let mut t = TestTerm::new_80x24();
    assert!(register(&mut t, "colrv1", &v1(&masked(FG), &[])).contains("status=0"));
    assert_eq!(&raster(&t, true).bitmap[..4], &[0, 255, 0, 255]);
    // Translate the source right half a cell before painting it over red.
    let mut paint = vec![32, 0, 0, 19, 3, 0, 0, 8];
    paint.extend(masked(RED));
    paint.extend([14, 0, 0, 8, 1, 244, 0, 0]);
    paint.extend(masked(&[2, 0, 1, 64, 0]));
    assert!(register(&mut t, "colrv1", &v1(&paint, PALETTE)).contains("status=0"));
    let glyph = raster(&t, false);
    assert_eq!(&glyph.bitmap[..4], &[255, 0, 0, 255]);
    assert_eq!(glyph.bitmap.last_chunk::<4>().unwrap(), &[0, 0, 255, 255]);
}

#[test]
fn v1_gradients_resolve_foreground_stops_and_cover_the_span() {
    let mut t = TestTerm::new_80x24();
    for mut brush in [
        vec![4, 0, 0, 16, 0, 0, 0, 0, 3, 232, 0, 0, 0, 0, 3, 232],
        vec![6, 0, 0, 16, 1, 244, 1, 244, 0, 0, 1, 244, 1, 244, 3, 232],
        vec![8, 0, 0, 12, 1, 244, 1, 244, 192, 0, 64, 0],
    ] {
        brush.extend([0, 0, 2, 0, 0, 0, 0, 64, 0, 64, 0, 255, 255, 64, 0]);
        assert!(register(&mut t, "colrv1", &v1(&masked(&brush), PALETTE)).contains("status=0"));
        let glyph = raster(&t, true);
        let pixels = glyph.bitmap.as_chunks::<4>().0;
        assert!(pixels.iter().all(|p| p[3] == 255));
        assert!(pixels.iter().any(|p| p[0] > p[1]));
        assert!(pixels.iter().any(|p| p[0] < p[1]));
    }
}

#[test]
fn invalid_graphs_and_tables_never_replace_a_live_registration() {
    let mut t = TestTerm::new_80x24();
    let valid = v1(&masked(RED), PALETTE);
    assert!(register(&mut t, "colrv1", &valid).contains("status=0"));
    let old = t.drcs_render_glyphs();
    for n in 0..valid.len() {
        assert!(register(&mut t, "colrv1", &valid[..n]).contains("malformed_payload"));
    }
    let mut deep = [14, 0, 0, 8, 0, 0, 0, 0].repeat(33);
    deep.extend(FG);
    for paint in [
        &[11, 0, 0][..],                            // PaintColrGlyph references itself.
        &[1, 1, 0, 0, 0, 0],                        // Missing layer list.
        &[10, 0, 0, 6, 0, 1, 2, 255, 255, 64, 0],   // Missing outline.
        &[2, 0, 2, 64, 0],                          // Missing palette entry.
        &[3, 0, 0, 64, 0, 0, 0, 0, 0],              // Variable solid.
        &[32, 0, 0, 8, 4, 0, 0, 8, 2, 0, 0, 64, 0], // Unsupported blend.
        &deep,
    ] {
        assert!(register(&mut t, "colrv1", &v1(paint, PALETTE)).contains("malformed_payload"));
    }
    assert!(register(&mut t, "colrv0", &valid).contains("malformed_payload"));
    assert!(std::sync::Arc::ptr_eq(&old, &t.drcs_render_glyphs()));
}

#[test]
fn all_outlines_share_one_decoded_point_budget() {
    let mut record = vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 11, 255, 0, 0];
    record.extend([0x39, 255].repeat(12));
    let bytes = container(&[&record, &record], &table_v1(FG), &[]);
    let mut t = TestTerm::new_80x24();
    assert!(register(&mut t, "colrv1", &bytes).contains("outline_too_large"));
    assert!(t.drcs_render_glyphs().is_empty());
}

#[test]
fn clip_boxes_set_the_implicit_extent_and_clip_declared_extents() {
    let mut table = table_v1(RED);
    let start = table.len() as u32;
    table[22..26].copy_from_slice(&start.to_be_bytes());
    table.extend([
        1, 0, 0, 0, 1, // One clip record, for glyph zero.
        0, 0, 0, 0, 0, 0, 12, 1, 0, 0, 0, 0, 1, 244, 3, 232, // (0,0) to (500,1000).
    ]);
    let bytes = container(&[&STANDARD.decode(SQUARE).unwrap()], &table, PALETTE);
    let mut t = TestTerm::new_80x24();
    assert!(register(&mut t, "colrv1", &bytes).contains("status=0"));
    assert!(
        raster(&t, false)
            .bitmap
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p == &[255, 0, 0, 255])
    );
    let request = format!(
        "r;cp=100000;fmt=colrv1;size=stretch;aw=1000;{}",
        STANDARD.encode(&bytes)
    );
    assert!(send(&mut t, &request).contains("status=0"));
    let glyph = raster(&t, false);
    assert_eq!(&glyph.bitmap[..4], &[255, 0, 0, 255]);
    assert_eq!(glyph.bitmap.last_chunk::<4>().unwrap(), &[0; 4]);
}

#[test]
fn layer_lists_allow_sharing_but_reject_cycles_and_excessive_expansion() {
    let mut t = TestTerm::new_80x24();
    let root = [1, 2, 0, 0, 0, 0];
    let shared = [1, 1, 0, 0, 0, 2];
    let half_alpha = [2, 255, 255, 32, 0];
    let bytes = layered(&root, &[&shared, &shared, &half_alpha]);
    assert!(register(&mut t, "colrv1", &bytes).contains("status=0"));
    let glyph = raster(&t, true);
    assert_eq!(&glyph.bitmap[..4], &[0, 191, 0, 191]);

    let cycle = layered(&root, &[&root, FG]);
    assert!(register(&mut t, "colrv1", &cycle).contains("malformed_payload"));
    let mut children = vec![&[1, 255, 0, 0, 0, 2][..]; 2];
    children.extend([FG; 255]);
    let too_many = layered(&root, &children);
    assert!(register(&mut t, "colrv1", &too_many).contains("malformed_payload"));
    let invalid_offset = layered(&[1, 2, 255, 255, 255, 255], &[FG]);
    assert!(register(&mut t, "colrv1", &invalid_offset).contains("malformed_payload"));
}

#[test]
fn color_storage_is_charged_before_replacing_a_monochrome_slot() {
    let mut t = TestTerm::new_80x24();
    t.inner.pane.protocol.limits.glyph_storage_bytes = 256 + 4 * 12;
    assert!(send(&mut t, &format!("r;cp=100000;{SQUARE}")).contains("status=0"));
    let old = t.drcs_render_glyphs();
    assert!(register(&mut t, "colrv1", &v1(&masked(RED), PALETTE)).contains("no_space"));
    assert!(std::sync::Arc::ptr_eq(&old, &t.drcs_render_glyphs()));
}
