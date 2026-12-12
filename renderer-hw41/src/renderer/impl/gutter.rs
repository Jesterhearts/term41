use renderer41::paint::gutter_marker_rgb;
use terminal41::RowSnapshot;

use super::RowGeometry;
use super::push_rect;

/// Paint a status bar for a prompt row. It spans most of the row height so the
/// prompt boundary is obvious at a glance, and leaves a small horizontal margin
/// so the coloured column doesn't butt up against col 0 of the text.
///
/// Colors:
///
/// * **Green** - command finished with exit `0`.
/// * **Red** - command finished with a non-zero exit code.
/// * **Gray** - prompt seen but no `D` yet: either the command is still
///   running, the shell doesn't emit `D`, or the command was superseded by the
///   next prompt before D arrived. All three look the same at the terminal
///   layer, so we show one "unknown" colour for all of them.
///
/// Drawn into the cached terminal row layer, not the dynamic frame overlay:
/// marker state changes with row contents, so caching it with the row avoids
/// rebuilding and uploading the whole gutter every output-heavy frame.
pub(super) fn append_gutter_marker(
    row: &RowSnapshot,
    gutter_px: f32,
    cell_h: f32,
    y: f32,
    geometry: &mut RowGeometry,
) {
    if gutter_px <= 0.0 || !row.prompt_start {
        return;
    }

    // Leave a small horizontal margin on both sides so the bar doesn't
    // touch either the window edge or the first text column.
    let bar_w = (gutter_px * 0.6).max(3.0);
    let bar_x = (gutter_px - bar_w) * 0.5;
    let bar_h = cell_h * 0.9;
    let bar_y = (cell_h - bar_h) * 0.5;
    let color = gutter_marker_color(row.exit_status);
    let y0 = y + bar_y;

    push_rect(
        bar_x,
        y0,
        bar_w,
        bar_h,
        color,
        &mut geometry.bg.vertices,
        &mut geometry.bg.indices,
    );
}

fn gutter_marker_color(exit_status: Option<i32>) -> u32 {
    let rgb = gutter_marker_rgb(exit_status);
    u32::from_be_bytes([rgb[0], rgb[1], rgb[2], 255])
}

#[cfg(test)]
mod tests {
    use config41::ColorPalette;
    use renderer41::row_cache::blank_row;

    use super::*;

    #[test]
    fn gutter_marker_geometry_is_row_local() {
        let mut row = blank_row(0, 4, &ColorPalette::default());
        let mut geometry = RowGeometry::default();
        append_gutter_marker(&row, 12.0, 20.0, 5.0, &mut geometry);
        assert!(geometry.bg.indices.is_empty());

        row.screen_row = 2;
        row.prompt_start = true;
        row.exit_status = Some(0);
        append_gutter_marker(&row, 12.0, 20.0, 5.0, &mut geometry);

        assert_eq!(geometry.bg.vertices.len(), 4);
        assert_eq!(geometry.bg.indices.len(), 6);
        assert!((geometry.bg.vertices[0].pos[0] - 2.4).abs() < 0.0001);
        assert!((geometry.bg.vertices[0].pos[1] - 6.0).abs() < 0.0001);
        assert!((geometry.bg.vertices[3].pos[0] - 9.6).abs() < 0.0001);
        assert!((geometry.bg.vertices[3].pos[1] - 24.0).abs() < 0.0001);
        assert_eq!(geometry.bg.vertices[0].color, gutter_marker_color(Some(0)));
    }
}
