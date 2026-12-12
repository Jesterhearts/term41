use super::*;

#[test]
fn wallpaper_cover_keeps_fractional_crops_centered() {
    for (window_w, window_h, image_w, image_h) in [(2, 3, 3, 2), (3, 2, 2, 3)] {
        let pixels = (0..image_h)
            .flat_map(|y| {
                (0..image_w).flat_map(move |x| {
                    let center = (image_w == 3 && x == 1) || (image_h == 3 && y == 1);
                    [if center { 240 } else { 0 }, 0, 0, 255]
                })
            })
            .collect();
        let frame = BackgroundFrame {
            width: image_w,
            height: image_h,
            pixels,
            delay: None,
        };
        let mut buffer = [0; 6];
        paint_cached_background(&mut buffer, window_w, window_h, &frame, 1.0);
        assert_eq!(buffer, [0xa00000; 6]);
    }
}

#[test]
fn zero_opacity_hides_wallpaper_without_changing_nonzero_dimming() {
    let frame = BackgroundFrame {
        width: 3,
        height: 1,
        pixels: vec![255, 0, 0, 255, 255, 0, 0, 128, 255, 0, 0, 0],
        delay: None,
    };
    for (dim, expected) in [
        (0.0, [0x0000ff; 3]),
        (0.5, [0x800000, 0x40007f, 0x0000ff]),
        (1.0, [0xff0000, 0x80007f, 0x0000ff]),
    ] {
        let mut buffer = [0x0000ff; 3];
        assert_eq!(
            paint_cached_background(&mut buffer, 3, 1, &frame, dim),
            dim != 0.0
        );
        assert_eq!(buffer, expected, "dim {dim}");
    }
}

#[test]
fn scaled_rgba_blit_clips_negative_destination() {
    let mut buffer = [0; 4];
    let pixels = [255, 0, 0, 255];
    blit_scaled_rgba(
        &mut buffer,
        2,
        2,
        [0.0, 0.0, 2.0, 2.0],
        -1.0,
        -1.0,
        2.0,
        2.0,
        1,
        1,
        [0, 0, 1, 1],
        &pixels,
        1.0,
    );
    assert_eq!(buffer, [0xff0000, 0, 0, 0]);
}

#[test]
fn scaled_rgba_blit_respects_content_clip() {
    let mut buffer = [0; 4];
    let pixels = [255, 0, 0, 255];
    blit_scaled_rgba(
        &mut buffer,
        2,
        2,
        [0.0, 1.0, 2.0, 2.0],
        0.0,
        0.0,
        2.0,
        2.0,
        1,
        1,
        [0, 0, 1, 1],
        &pixels,
        1.0,
    );
    assert_eq!(buffer, [0, 0, 0xff0000, 0xff0000]);
}

#[test]
fn scaled_rgba_blit_samples_from_a_fractional_origin() {
    let pixels = [255, 0, 0, 255, 0, 0, 255, 255];
    for left in [0.0, 0.75] {
        let mut buffer = [0; 4];
        blit_scaled_rgba(
            &mut buffer,
            4,
            1,
            [left, 0.0, 4.0, 1.0],
            0.25,
            0.0,
            4.0,
            1.0,
            2,
            1,
            [0, 0, 2, 1],
            &pixels,
            1.0,
        );
        assert_eq!(buffer[0], if left == 0.0 { 0xff0000 } else { 0 });
        assert_eq!(buffer[1..], [0xdf0020, 0x60009f, 0x0000ff]);
    }
}

#[test]
fn scaled_rgba_blit_averages_stripes_when_minifying() {
    let mut pixels = vec![255; 400 * 400 * 4];
    for row in pixels.as_chunks_mut::<{ 400 * 4 }>().0 {
        for stripe in row.as_chunks_mut::<{ 4 * 4 }>().0 {
            stripe[..3].fill(0);
        }
    }
    let mut buffer = vec![0; 100 * 100];
    blit_scaled_rgba(
        &mut buffer,
        100,
        100,
        [0.0, 0.0, 100.0, 100.0],
        0.0,
        0.0,
        100.0,
        100.0,
        400,
        400,
        [0, 0, 400, 400],
        &pixels,
        1.0,
    );
    assert!(buffer.iter().all(|&pixel| pixel == 0xbfbfbf));
}

#[test]
fn scaled_rgba_blit_weights_fractional_minification_by_alpha() {
    let pixels = [
        [255, 255, 255, 255],
        [0, 255, 0, 0],
        [0, 255, 0, 0],
        [0, 255, 0, 0],
        [255, 0, 0, 255],
        [255, 255, 255, 255],
    ];
    let mut buffer = [0x0000ff];
    blit_scaled_rgba(
        &mut buffer,
        1,
        1,
        [0.0, 0.0, 1.0, 1.0],
        0.125,
        0.0,
        1.0,
        1.0,
        6,
        1,
        [1, 0, 4, 1],
        pixels.as_flattened(),
        1.0,
    );
    assert_eq!(buffer[0], 0x2400db);
}

#[test]
fn scaled_rgba_blit_alpha_blends_over_existing_pixel() {
    let mut buffer = [0x0000ff];
    let pixels = [255, 0, 0, 128];
    blit_scaled_rgba(
        &mut buffer,
        1,
        1,
        [0.0, 0.0, 1.0, 1.0],
        0.0,
        0.0,
        1.0,
        1.0,
        1,
        1,
        [0, 0, 1, 1],
        &pixels,
        1.0,
    );
    assert_eq!(buffer[0], 0x80007f);
}

#[test]
fn bilinear_image_sampling_uses_the_pixel_center_and_premultiplied_alpha() {
    let pair = [255, 0, 0, 255, 0, 0, 255, 255];
    assert_eq!(
        sample_bilinear_rgba(&pair, 2, 2, 1, 0.5, 0.0),
        [128, 0, 128, 255]
    );
    let edge = [255, 0, 0, 255, 0, 0, 0, 0];
    assert_eq!(
        sample_bilinear_rgba(&edge, 2, 2, 1, 0.5, 0.0),
        [255, 0, 0, 128]
    );
}

#[test]
fn kitty_crop_uses_the_selected_pixel_in_the_software_painter() {
    let image = VisibleImage {
        name: None,
        source_rect: Some([1, 0, 1, 1]),
        image: image41::DecodedImage::single_frame(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]),
        id: 1,
        placement_order: 1,
        kitty_image_id: Some(1),
        kitty_pixel_revision: Some(1),
        screen_row: 0,
        screen_col: 0,
        clip_cell: None,
        clip_bottom_row: None,
        cell_fit: None,
        cell_x_offset: 0,
        cell_y_offset: 0,
        clipped_top_px: 0,
        display_width: 2,
        display_height: 1,
        frame_index: 0,
        next_frame_in: None,
        z_index: 0,
    };
    let layout = FrameLayout {
        cell_w: 8.0,
        cell_h: 16.0,
        baseline: 0.0,
        gutter_px: 0.0,
        tab_bar_h: 0.0,
        block_y_offset: 0.0,
    };
    let mut buffer = [0; 2];
    let snap = crate::startup::tests::test_snapshot(1, 1, &[]);
    let clip = layout.terminal_image_clip(&snap, 2.0, 1.0);
    paint_visible_images(&mut buffer, 2, 1, &[image], &layout, clip);
    assert_eq!(buffer, [0x0000ff; 2]);
}
