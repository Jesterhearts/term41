//! Embedded APC 25a1 (`glyf`) vector icons for `term41 --about`.
//!
//! Rich `--about` output intentionally targets terminals that implement
//! term41's protocol set (Kitty graphics, OSC 66 text sizing, and APC 25a1
//! `glyf` outlines) and writes silent (`reply=0`) registrations directly
//! without probing stdin.
//!
//! Design rationale for write-only registrations (no interactive stdin probe):
//! - Probing stdin via `APC 25a1;s`/`APC 25a1;q` + `DA1` requires raw/no-echo
//!   TTY mode and reading replies, which cannot push back user keystrokes that
//!   arrive between the query and `DA1` (since `TIOCSTI` is disabled on modern
//!   Linux), risks stranding partial replies on slow SSH links, and introduces
//!   signal-masking and job-control complexity.
//! - Rich mode is scoped to term41-compatible terminals; terminals that do not
//!   implement APC 25a1 ignore the registrations and display missing-glyph
//!   placeholders for the four row icons, while redirected, narrow, `NO_COLOR`,
//!   non-VT, and multiplexer sessions continue to use plain text mode.
//! - The four icons are placed at the top of the 1024-slot APC 25a1 namespace
//!   (`U+1003FC..=U+1003FF`) rather than `U+100000..=U+100003` to minimize
//!   collisions with applications that allocate glossary slots upward from
//!   `U+100000`.

use std::fmt::Write as _;

use super::encode_base64;

/// Glyph Protocol slot for the processor (Render) icon.
pub(super) const PROCESSOR_ICON: char = '\u{1003fc}';
/// Glyph Protocol slot for the image (Media) icon.
pub(super) const IMAGE_ICON: char = '\u{1003fd}';
/// Glyph Protocol slot for the keyboard (VT420) icon.
pub(super) const KEYBOARD_ICON: char = '\u{1003fe}';
/// Glyph Protocol slot for the multi-language (Text) icon.
pub(super) const TRANSLATE_ICON: char = '\u{1003ff}';

const UPM: u16 = 1000;
// Fit each square 1000x1000 icon into the two-cell icon+space slot at the
// start of each spec row, leaving a clean right margin before the label.
const ALIGN_AND_PAD: &str = "width=2;size=contain;align=start,center;pad=0.14,0.22,0.14,0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GlyfPoint {
    x: i16,
    y: i16,
    on_curve: bool,
}

impl GlyfPoint {
    const fn on(
        x: i16,
        y: i16,
    ) -> Self {
        Self {
            x,
            y,
            on_curve: true,
        }
    }

    const fn off(
        x: i16,
        y: i16,
    ) -> Self {
        Self {
            x,
            y,
            on_curve: false,
        }
    }
}

/// Write silent (`reply=0`) APC 25a1 registration sequences for all four
/// `--about` row icons so the terminal never emits status replies back to
/// stdin.
pub(super) fn write_apc_registrations(out: &mut String) {
    for (cp, contours) in icon_definitions() {
        let glyf = encode_simple_glyf(&contours);
        let encoded = encode_base64(&glyf);
        let _ = write!(
            out,
            "\x1b_25a1;r;cp={:x};fmt=glyf;reply=0;upm={UPM};aw={UPM};lh={UPM};ymin=0;\
             {ALIGN_AND_PAD};{encoded}\x1b\\",
            u32::from(cp)
        );
    }
}

fn icon_definitions() -> [(char, Vec<Vec<GlyfPoint>>); 4] {
    [
        (PROCESSOR_ICON, processor_contours()),
        (IMAGE_ICON, image_contours()),
        (KEYBOARD_ICON, keyboard_contours()),
        (TRANSLATE_ICON, translate_contours()),
    ]
}

/// Clockwise (filled) rectangle in TrueType Y-up coordinates.
fn rect_cw(
    x0: i16,
    y0: i16,
    x1: i16,
    y1: i16,
) -> Vec<GlyfPoint> {
    vec![
        GlyfPoint::on(x0, y0),
        GlyfPoint::on(x0, y1),
        GlyfPoint::on(x1, y1),
        GlyfPoint::on(x1, y0),
    ]
}

/// Counter-clockwise (cutout hole) rectangle in TrueType Y-up coordinates.
fn rect_ccw(
    x0: i16,
    y0: i16,
    x1: i16,
    y1: i16,
) -> Vec<GlyfPoint> {
    vec![
        GlyfPoint::on(x0, y0),
        GlyfPoint::on(x1, y0),
        GlyfPoint::on(x1, y1),
        GlyfPoint::on(x0, y1),
    ]
}

/// Clockwise (filled) rounded rectangle using quadratic Bezier corners.
fn rounded_rect_cw(
    x0: i16,
    y0: i16,
    x1: i16,
    y1: i16,
    r: i16,
) -> Vec<GlyfPoint> {
    vec![
        GlyfPoint::on(x0, y0 + r),
        GlyfPoint::on(x0, y1 - r),
        GlyfPoint::off(x0, y1),
        GlyfPoint::on(x0 + r, y1),
        GlyfPoint::on(x1 - r, y1),
        GlyfPoint::off(x1, y1),
        GlyfPoint::on(x1, y1 - r),
        GlyfPoint::on(x1, y0 + r),
        GlyfPoint::off(x1, y0),
        GlyfPoint::on(x1 - r, y0),
        GlyfPoint::on(x0 + r, y0),
        GlyfPoint::off(x0, y0),
    ]
}

fn polygon(points: &[(i16, i16)]) -> Vec<GlyfPoint> {
    points.iter().map(|&(x, y)| GlyfPoint::on(x, y)).collect()
}

/// Processor / chip symbol: hollow package, central die, and 3 pins per side.
fn processor_contours() -> Vec<Vec<GlyfPoint>> {
    let mut contours = Vec::with_capacity(15);
    contours.push(rounded_rect_cw(200, 200, 800, 800, 65));
    contours.push(rect_ccw(300, 300, 700, 700));
    contours.push(rect_cw(400, 400, 600, 600));

    // Overlap pin roots by 20 units into the chip frame so adjacent filled
    // contours never leave an antialiased seam under non-zero winding.
    for &(lo, hi) in &[(280, 360), (460, 540), (640, 720)] {
        contours.push(rect_cw(60, lo, 220, hi));
        contours.push(rect_cw(780, lo, 940, hi));
        contours.push(rect_cw(lo, 60, hi, 220));
        contours.push(rect_cw(lo, 780, hi, 940));
    }
    contours
}

/// Image / photo frame symbol: rounded card with a two-peak mountain cutout.
fn image_contours() -> Vec<Vec<GlyfPoint>> {
    vec![
        rounded_rect_cw(80, 100, 920, 900, 95),
        // Counter-clockwise cutout near the bottom edge.
        polygon(&[(180, 220), (820, 220), (615, 575), (465, 345), (340, 495)]),
    ]
}

/// Keyboard symbol: rounded frame with two key rows and a centered spacebar.
fn keyboard_contours() -> Vec<Vec<GlyfPoint>> {
    let mut contours = Vec::with_capacity(12);
    contours.push(rounded_rect_cw(40, 170, 960, 830, 85));

    let key_columns = [(135, 225), (295, 385), (455, 545), (615, 705), (775, 865)];
    for &(y0, y1) in &[(635, 740), (450, 555)] {
        for &(x0, x1) in &key_columns {
            contours.push(rect_ccw(x0, y0, x1, y1));
        }
    }
    contours.push(rect_ccw(295, 265, 705, 370));
    contours
}

/// Multi-language symbol: bold upper-left CJK character and lower-right `A`.
fn translate_contours() -> Vec<Vec<GlyfPoint>> {
    vec![
        // Top vertical stroke of the upper-left character.
        rect_cw(265, 765, 355, 930),
        // Horizontal crossbar of the upper-left character.
        rect_cw(60, 710, 560, 800),
        // Right-to-left diagonal sweep (clockwise).
        vec![
            GlyfPoint::on(385, 735),
            GlyfPoint::on(475, 735),
            GlyfPoint::off(365, 515),
            GlyfPoint::on(155, 330),
            GlyfPoint::on(80, 395),
            GlyfPoint::off(280, 560),
        ],
        // Left-to-right diagonal sweep (clockwise).
        vec![
            GlyfPoint::on(160, 715),
            GlyfPoint::on(245, 715),
            GlyfPoint::off(345, 555),
            GlyfPoint::on(505, 435),
            GlyfPoint::on(445, 360),
            GlyfPoint::off(280, 490),
        ],
        // Outer silhouette of lower-right `A` (clockwise).
        polygon(&[
            (475, 70),
            (660, 580),
            (760, 580),
            (945, 70),
            (850, 70),
            (802, 200),
            (618, 200),
            (570, 70),
        ]),
        // Inner counter triangle of `A` (counter-clockwise hole).
        polygon(&[(645, 280), (775, 280), (710, 465)]),
    ]
}

/// Encode contours into a standard unhinted OpenType simple `glyf` record.
fn encode_simple_glyf(contours: &[Vec<GlyfPoint>]) -> Vec<u8> {
    let total_points: usize = contours.iter().map(Vec::len).sum();
    debug_assert!(total_points > 0 && total_points <= usize::from(u16::MAX));
    debug_assert!(contours.len() <= usize::from(i16::MAX as u16));

    let (mut x_min, mut y_min) = (i16::MAX, i16::MAX);
    let (mut x_max, mut y_max) = (i16::MIN, i16::MIN);
    for point in contours.iter().flatten() {
        x_min = x_min.min(point.x);
        y_min = y_min.min(point.y);
        x_max = x_max.max(point.x);
        y_max = y_max.max(point.y);
    }

    let mut out = Vec::with_capacity(14 + contours.len() * 2 + total_points * 5);
    out.extend_from_slice(&(contours.len() as i16).to_be_bytes());
    out.extend_from_slice(&x_min.to_be_bytes());
    out.extend_from_slice(&y_min.to_be_bytes());
    out.extend_from_slice(&x_max.to_be_bytes());
    out.extend_from_slice(&y_max.to_be_bytes());

    let mut running_end = 0usize;
    for contour in contours {
        debug_assert!(!contour.is_empty());
        running_end += contour.len();
        out.extend_from_slice(&((running_end - 1) as u16).to_be_bytes());
    }
    // Zero hinting instructions.
    out.extend_from_slice(&0u16.to_be_bytes());

    let mut flags = Vec::with_capacity(total_points);
    let mut xs = Vec::with_capacity(total_points * 2);
    let mut ys = Vec::with_capacity(total_points * 2);
    let mut prev_x = 0i16;
    let mut prev_y = 0i16;

    for point in contours.iter().flatten() {
        let mut flag = u8::from(point.on_curve);
        let dx = i32::from(point.x) - i32::from(prev_x);
        let dy = i32::from(point.y) - i32::from(prev_y);
        prev_x = point.x;
        prev_y = point.y;

        flag |= encode_delta(dx, 0x02, 0x10, &mut xs);
        flag |= encode_delta(dy, 0x04, 0x20, &mut ys);
        flags.push(flag);
    }

    out.extend_from_slice(&flags);
    out.extend_from_slice(&xs);
    out.extend_from_slice(&ys);
    out
}

fn encode_delta(
    delta: i32,
    short_bit: u8,
    same_or_pos_bit: u8,
    buf: &mut Vec<u8>,
) -> u8 {
    if delta == 0 {
        same_or_pos_bit
    } else if (1..=255).contains(&delta) {
        buf.push(delta as u8);
        short_bit | same_or_pos_bit
    } else if (-255..=-1).contains(&delta) {
        buf.push((-delta) as u8);
        short_bit
    } else {
        let delta = i16::try_from(delta).expect("glyf coordinate delta fits in i16");
        buf.extend_from_slice(&delta.to_be_bytes());
        0
    }
}

#[cfg(test)]
mod tests {
    use font41::DrcsContext;
    use font41::DrcsGeometryClass;
    use font41::FontSystem;
    use font41::GlyphRasterRequest;
    use font41::attrs::CellAttrs;
    use font41::glyph::Glyph;
    use font41::glyph::Placement;
    use font41::glyph::Slot;
    use smol_str::SmolStr;
    use terminal41::Terminal;
    use terminal41::TerminalProcessor;
    use terminal41::snapshot_terminal;

    use super::*;

    fn signed_area(contour: &[GlyfPoint]) -> i64 {
        let n = contour.len();
        let mut sum = 0i64;
        for i in 0..n {
            let a = contour[i];
            let b = contour[(i + 1) % n];
            sum += i64::from(a.x) * i64::from(b.y) - i64::from(b.x) * i64::from(a.y);
        }
        sum
    }

    #[test]
    fn icon_outlines_stay_within_em_box_and_have_valid_winding() {
        // Expected winding per contour (true = CW filled, false = CCW hole).
        let expected_fill_winding: [&[bool]; 4] = [
            // Processor: body, cavity hole, center die, 12 pins.
            &[
                true, false, true, true, true, true, true, true, true, true, true, true, true,
                true, true,
            ],
            // Image: card, mountain cutout hole.
            &[true, false],
            // Keyboard: body, 10 key holes, spacebar hole.
            &[
                true, false, false, false, false, false, false, false, false, false, false, false,
            ],
            // Multi-language: 4 strokes of CJK char, outer A, inner A hole.
            &[true, true, true, true, true, false],
        ];

        for ((cp, contours), expected_cw) in
            icon_definitions().into_iter().zip(expected_fill_winding)
        {
            assert!(
                Slot::new(cp).is_some(),
                "icon U+{:X} must be in APC 25a1 namespace",
                u32::from(cp)
            );
            assert_eq!(contours.len(), expected_cw.len());
            for (idx, (contour, &is_cw)) in contours.iter().zip(expected_cw).enumerate() {
                let area = signed_area(contour);
                if is_cw {
                    assert!(
                        area < 0,
                        "filled contour {idx} for U+{:X} must wind clockwise (area={area})",
                        u32::from(cp)
                    );
                } else {
                    assert!(
                        area > 0,
                        "hole contour {idx} for U+{:X} must wind counter-clockwise (area={area})",
                        u32::from(cp)
                    );
                }
            }
            for point in contours.iter().flatten() {
                assert!(
                    (0..=UPM as i16).contains(&point.x) && (0..=UPM as i16).contains(&point.y),
                    "point ({}, {}) outside 0..={UPM} for U+{:X}",
                    point.x,
                    point.y,
                    u32::from(cp)
                );
            }
            let raw = encode_simple_glyf(&contours);
            assert!(raw.len() <= Glyph::MAX_BYTES);
            Glyph::decode(&raw, Placement::default()).expect("valid glyf record");
        }
    }

    #[test]
    fn apc_registrations_register_silently_and_rasterize_with_ink() {
        let mut seq = String::new();
        write_apc_registrations(&mut seq);
        for (cp, label) in [
            (PROCESSOR_ICON, "R"),
            (IMAGE_ICON, "M"),
            (KEYBOARD_ICON, "V"),
            (TRANSLATE_ICON, "T"),
        ] {
            let _ = write!(seq, " {cp} {label}\r\n");
        }

        let mut term = Terminal::new(
            40,
            10,
            100,
            config41::StatusLineMode::Off,
            config41::FeaturePermissions::default(),
            config41::TerminalLimits::default(),
            18,
            9,
            config41::ColorPalette::default(),
        );
        let mut proc = TerminalProcessor::new();
        let effects = proc.process_bytes(&mut term, seq.as_bytes());
        assert!(
            effects.host_bytes.is_empty(),
            "reply=0 registrations must not emit terminal responses"
        );

        let snap = snapshot_terminal(&mut term);
        let mut fonts = FontSystem::embedded(16.0, 1);
        let ctx = DrcsContext {
            glyphs: &snap.drcs_glyphs,
            geometry: DrcsGeometryClass::Col80Line24,
        };

        for (row_idx, cp) in [PROCESSOR_ICON, IMAGE_ICON, KEYBOARD_ICON, TRANSLATE_ICON]
            .into_iter()
            .enumerate()
        {
            let slot = Slot::new(cp).unwrap();
            assert!(
                snap.drcs_glyphs.registration(slot).is_some(),
                "slot U+{:X} must be registered",
                u32::from(cp)
            );
            let cells = [
                SmolStr::new(" "),
                SmolStr::new(cp.to_string()),
                SmolStr::new(" "),
                SmolStr::new("R"),
            ];
            let shaped = fonts.shape_row_with_drcs(&cells, &[CellAttrs::empty(); 4], Some(ctx));
            let icon = shaped
                .iter()
                .find(|g| g.col == 1)
                .unwrap_or_else(|| panic!("row {row_idx} icon missing"));
            assert_eq!(icon.font_id, font41::FontId::Glossary);
            assert_eq!(icon.cells_wide, 2);

            let raster = GlyphRasterRequest {
                drcs: Some(ctx),
                ..GlyphRasterRequest::unscaled(icon, [0; 3])
            }
            .rasterize(&fonts);
            assert!(!raster.is_color);
            assert_eq!(raster.width, fonts.cell_width() * 2);
            let ink_pixels = raster
                .bitmap
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] > 0)
                .count();
            assert!(
                ink_pixels > 0,
                "icon U+{:X} must produce visible ink",
                u32::from(cp)
            );
        }
    }
}
