use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use utils41::Instant;

use crate::test_support::TestTerm;

fn send(
    term: &mut TestTerm,
    keys: &str,
    pixels: &[u8],
) {
    term.process(format!("\x1b_G{keys};{}\x1b\\", BASE64.encode(pixels)).as_bytes());
}

fn visible(
    term: &TestTerm,
    now: Instant,
) -> Vec<crate::VisibleImage> {
    crate::view::visible_images(
        term.active(),
        term.viewport(),
        term.viewport_offset(),
        term.cell_height(),
        term.cell_width(),
        term.kitty_images(),
        term.palette(),
        now,
    )
    .collect()
}

fn seed(term: &mut TestTerm) {
    send(
        term,
        "a=T,i=7,s=2,v=1,C=1",
        &[255, 0, 0, 255, 255, 0, 0, 255],
    );
    term.take_pending_output();
}

fn png_wider_than_root() -> Vec<u8> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 3, 1);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[255; 12])
        .unwrap();
    png
}

#[test]
fn png_decode_budget_is_reported_for_queries_transmissions_and_frames() {
    let png = png_wider_than_root();
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    term.pane.protocol.limits.kitty_graphics_storage_bytes = 8;

    for action in ["q", "t", "T", "f"] {
        let options = format!("a={action},i=7,f=100");
        send(&mut term, &options, &png);
        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=7;ENOMEM: out of memory\x1b\\",
            "{options}"
        );
        send(&mut term, &options, b"not a PNG");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b_Gi=7;EINVAL: invalid data\x1b\\",
            "{options}"
        );
    }
    assert_eq!(term.kitty_images().get(7).unwrap().width, 2);
}

#[test]
#[cfg(feature = "file-media")]
fn png_decode_budget_survives_file_approval() {
    use crate::graphics::file::tests::submit_kitty_transmission;
    use crate::graphics::file::tests::write_temp_payload;

    let path = write_temp_payload("animation-png-budget", &png_wider_than_root());
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    term.pane.protocol.limits.kitty_graphics_storage_bytes = 8;

    for action in ["q", "t", "T", "f"] {
        let options = format!("a={action},i=7,f=100");
        assert_eq!(
            submit_kitty_transmission(&mut term, &options, &[], Some(&path)),
            b"\x1b_Gi=7;ENOMEM: out of memory\x1b\\",
            "{options}"
        );
    }
    std::fs::remove_file(path).unwrap();
    assert_eq!(term.kitty_images().get(7).unwrap().width, 2);
}

#[test]
fn physical_and_virtual_crops_have_distinct_renderer_cache_keys() {
    let mut term = TestTerm::new_80x24();
    send(
        &mut term,
        "a=T,i=7,s=2,v=1,x=1,w=1,C=1",
        &[255, 0, 0, 255, 0, 0, 255, 255],
    );
    term.process(b"\x1b_Ga=p,i=7,U=1,c=2,r=1\x1b\\\x1b[2;1H");
    term.process("\x1b[38;5;7m\u{10eeee}\u{0305}\u{0305}".as_bytes());
    let images = visible(&term, Instant::now());
    assert_eq!(images.len(), 2);
    assert_eq!(images[0].image.width, 1);
    assert_eq!(images[1].image.width, 2);
    assert_ne!(images[0].id, images[1].id);
}

#[test]
fn replacing_root_discards_old_virtual_animation_placements() {
    let mut term = TestTerm::new_80x24();
    send(&mut term, "a=T,i=7,s=1,v=1,U=1,c=1,r=1", &[255, 0, 0, 255]);
    term.process("\x1b[38;5;7m\u{10eeee}\u{0305}\u{0305}".as_bytes());
    assert_eq!(visible(&term, Instant::now()).len(), 1);
    send(&mut term, "a=t,i=7,s=1,v=1", &[0, 0, 255, 255]);
    assert!(visible(&term, Instant::now()).is_empty());
}

#[test]
fn animation_updates_every_placement_and_preserves_crop_and_cursor() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    term.process(b"\x1b[2;1H\x1b_Ga=p,i=7,x=1,w=1,C=1\x1b\\");
    let before = visible(&term, Instant::now());
    assert_eq!(before.len(), 2);
    let cursor = (term.pane.active.cursor.row, term.pane.active.cursor.col);
    send(&mut term, "a=f,i=7,r=1,s=1,v=1,x=1,X=1", &[0, 255, 0, 128]);
    let edited = visible(&term, Instant::now());
    assert_eq!(
        edited[0].image.frames[0].pixels,
        [255, 0, 0, 255, 0, 255, 0, 128]
    );
    assert_eq!(edited[1].image.frames[0].pixels, [0, 255, 0, 128]);
    assert_eq!(
        before[0].image.frames[0].pixels,
        [255, 0, 0, 255, 255, 0, 0, 255]
    );
    assert_ne!(before[0].id, edited[0].id);
    assert_ne!(before[1].id, edited[1].id);

    send(
        &mut term,
        "a=f,i=7,s=2,v=1,z=10",
        &[0, 0, 255, 255, 0, 0, 255, 255],
    );
    term.process(b"\x1b_Ga=a,i=7,c=2\x1b\\");
    let selected = visible(&term, Instant::now());
    assert_eq!(
        selected[0].image.frames[0].pixels,
        [0, 0, 255, 255, 0, 0, 255, 255]
    );
    assert_eq!(selected[1].image.frames[0].pixels, [0, 0, 255, 255]);
    assert!(selected.iter().all(|image| image.next_frame_in.is_none()));
    assert_eq!(
        (term.pane.active.cursor.row, term.pane.active.cursor.col),
        cursor
    );
    assert_eq!(
        term.take_pending_output(),
        b"\x1b_Gi=7;OK\x1b\\\x1b_Gi=7,r=1;OK\x1b\\\x1b_Gi=7,r=2;OK\x1b\\"
    );
}

#[test]
fn chunked_compressed_rgb_frame_is_atomic_and_preserves_first_chunk_keys() {
    use std::io::Write;
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&[0, 255, 0, 0, 255, 0]).unwrap();
    let encoded = BASE64.encode(encoder.finish().unwrap());
    let first = format!(
        "\x1b_Ga=f,i=7,f=24,s=2,v=1,o=z,z=50,m=1;{}\x1b\\",
        &encoded[..4]
    );
    for byte in first.bytes() {
        term.process(&[byte]);
    }
    assert!(term.take_pending_output().is_empty());
    term.process(format!("\x1b_Ga=f,m=0;{}\x1b\\", &encoded[4..]).as_bytes());
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,r=2;OK\x1b\\");
    term.process(b"\x1b_Ga=a,i=7,c=2\x1b\\");
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [0, 255, 0, 255, 0, 255, 0, 255]
    );
}

#[test]
fn animation_control_reaches_unicode_placeholders_and_stops_scheduling_at_loop_end() {
    let mut term = TestTerm::new_80x24();
    send(&mut term, "a=T,i=7,s=1,v=1,U=1,c=1,r=1", &[255, 0, 0, 255]);
    term.process("\x1b[38;5;7m\u{10eeee}\u{0305}\u{0305}".as_bytes());
    send(&mut term, "a=f,i=7,s=1,v=1,z=100", &[0, 0, 255, 255]);
    // Playback clamps a time before it started to zero elapsed.
    let before_start = Instant::now();
    term.process(b"\x1b_Ga=a,i=7,r=1,z=100,s=3,v=2\x1b\\");
    let after_start = Instant::now();
    let running = visible(&term, before_start);
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].image.frames[0].pixels, [255, 0, 0, 255]);
    assert_eq!(running[0].next_frame_in, Some(Duration::from_millis(100)));
    let finished = visible(&term, after_start + Duration::from_secs(1));
    assert_eq!(finished[0].image.frames[0].pixels, [0, 0, 255, 255]);
    assert!(finished[0].next_frame_in.is_none());
    assert_ne!(running[0].id, finished[0].id);
}

#[test]
fn physical_animation_schedules_only_when_pixels_reach_the_viewport() {
    let mut term = TestTerm::new(10, 4, 20, 16, 8);
    term.process(b"\x1b[?1049h\x1b[4;1H");
    send(
        &mut term,
        "a=T,i=7,p=1,s=1,v=1,c=1,r=5,C=1",
        &[255, 0, 0, 255],
    );
    send(&mut term, "a=f,i=7,s=1,v=1,z=100", &[0, 0, 255, 255]);
    let before_start = Instant::now();
    term.process(b"\x1b_Ga=a,i=7,r=1,z=100,s=3\x1b\\");
    assert!(
        visible(&term, before_start)
            .iter()
            .all(|image| image.next_frame_in.is_none())
    );

    term.process(b"\x1b[2;1H\x1b_Ga=p,i=7,p=1,c=1,r=5,C=1\x1b\\");
    assert!(
        visible(&term, before_start)
            .iter()
            .any(|image| image.next_frame_in.is_some())
    );
}

#[test]
fn virtual_animation_ignores_cells_with_only_letterboxing_at_the_render_pitch() {
    let mut term = TestTerm::new(10, 4, 20, 16, 8);
    send(
        &mut term,
        "a=T,i=7,s=1,v=1,U=1,c=1,r=2,Y=7",
        &[255, 0, 0, 255],
    );
    // At 16px pitch the fitted image straddles rows 0 and 1. An offset of
    // 7px moves it entirely into row 1 when the pitch shrinks to 6px.
    send(&mut term, "a=f,i=7,s=1,v=1,z=100", &[0, 0, 255, 255]);
    let before_start = Instant::now();
    term.process(b"\x1b_Ga=a,i=7,r=1,z=100,s=3\x1b\\");
    let schedules_at_pitch = |term: &TestTerm, pitch| {
        crate::view::visible_image_sources_at_pitch(
            term.active(),
            term.viewport(),
            term.viewport_offset(),
            term.cell_height(),
            term.cell_width(),
            pitch,
            term.kitty_images(),
            term.palette(),
            before_start,
        )
        .any(|image| image.next_frame_in.is_some())
    };
    term.process("\x1b[38;5;7m\u{10eeee}\u{0305}\u{0305}".as_bytes());
    assert!(schedules_at_pitch(&term, 16.0));
    assert!(!schedules_at_pitch(&term, 6.0));
    term.process("\r\n\u{10eeee}\u{030d}\u{0305}".as_bytes());
    assert!(schedules_at_pitch(&term, 6.0));
}

#[test]
fn animated_relative_placement_stops_scheduling_when_moved_past_either_edge() {
    for (offset, offscreen_col, visible_col) in [(2, 10, 8), (-2, 2, 3)] {
        let mut term = TestTerm::new(10, 4, 20, 16, 8);
        term.process(format!("\x1b[1;{visible_col}H").as_bytes());
        send(&mut term, "a=T,i=6,p=1,s=1,v=1,C=1", &[0, 0, 0, 255]);
        send(
            &mut term,
            &format!("a=T,i=7,P=6,Q=1,H={offset},p=2,s=1,v=1,c=1,r=1"),
            &[255, 0, 0, 255],
        );
        send(&mut term, "a=f,i=7,s=1,v=1,z=100", &[0, 0, 255, 255]);
        let before_start = Instant::now();
        term.process(b"\x1b_Ga=a,i=7,r=1,z=100,s=3\x1b\\");

        let move_parent = |term: &mut TestTerm, col| {
            term.process(format!("\x1b[1;{col}H\x1b_Ga=p,i=6,p=1,C=1\x1b\\").as_bytes());
        };
        assert!(
            visible(&term, before_start)
                .iter()
                .any(|image| image.next_frame_in.is_some())
        );
        move_parent(&mut term, offscreen_col);
        assert!(
            visible(&term, before_start)
                .iter()
                .all(|image| image.kitty_image_id != Some(7))
        );
        move_parent(&mut term, visible_col);
        assert!(
            visible(&term, before_start)
                .iter()
                .any(|image| image.next_frame_in.is_some())
        );
    }
}

#[test]
fn png_frames_and_composition_work_through_the_protocol() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[0, 0, 255, 255])
            .unwrap();
    }
    send(&mut term, "a=f,i=7,f=100,c=1,x=1", &png);
    term.process(b"\x1b_Ga=c,i=7,r=2,c=1,w=1,h=1,X=1,x=0,C=1\x1b\\");
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [0, 0, 255, 255, 255, 0, 0, 255]
    );
    assert_eq!(
        term.take_pending_output(),
        b"\x1b_Gi=7,r=2;OK\x1b\\\x1b_Gi=7;OK\x1b\\"
    );
    term.process(b"\x1b_Ga=c,i=7,r=1,c=1\x1b\\");
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;EINVAL\x1b\\");
}

#[test]
fn image_numbers_errors_quiet_modes_and_c1_replies() {
    let mut term = TestTerm::new_80x24();
    send(&mut term, "a=t,I=13,s=1,v=1", &[255, 0, 0, 255]);
    term.take_pending_output();
    send(&mut term, "a=f,I=13,s=1,v=1,q=1", &[0, 0, 255, 255]);
    assert!(term.take_pending_output().is_empty());
    term.process(b"\x1b_Ga=c,I=13,c=99,r=1,q=1\x1b\\");
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=1,I=13;ENOENT\x1b\\");
    term.process(b"\x1b_Ga=a,i=99,c=2,q=2\x1b\\");
    assert!(term.take_pending_output().is_empty());
    term.process(b"\x1b G");
    send(&mut term, "a=f,I=13,s=1,v=1", &[0, 255, 0, 255]);
    assert_eq!(term.take_pending_output(), b"\x9fGi=1,I=13,r=3;OK\x9c");
    term.process(b"\x1b_Ga=a,i=1,I=13\x1b\\\x1b_Ga=f,i=1,t=s\x1b\\");
    assert_eq!(
        term.take_pending_output(),
        b"\x9fGi=1,I=13;EINVAL\x9c\x9fGi=1;ENOTSUP\x9c"
    );
}

#[test]
fn invalid_animation_selectors_are_silent_and_valid_controls_still_apply() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(
        &mut term,
        "a=f,i=7,s=2,v=1,z=100",
        &[0, 0, 255, 255].repeat(2),
    );
    term.take_pending_output();
    term.process(b"\x1b_Ga=a,i=7,r=99,c=2,s=1\x1b\\");
    let before_start = Instant::now();
    let stopped = visible(&term, before_start);
    assert_eq!(
        stopped[0].image.frames[0].pixels,
        [0, 0, 255, 255].repeat(2)
    );
    assert!(stopped[0].next_frame_in.is_none());
    // Give the root a duration and play two loops so the blue frame has a
    // visible transition at the end of its first gap.
    term.process(b"\x1b_Ga=a,i=7,r=1,z=40\x1b\\");
    term.process(b"\x1b_Ga=a,i=7,c=99,r=2,z=150,s=3,v=3\x1b\\");
    let after_start = Instant::now();
    let running = visible(&term, before_start);
    assert_eq!(
        running[0].image.frames[0].pixels,
        [0, 0, 255, 255].repeat(2)
    );
    assert_eq!(running[0].next_frame_in, Some(Duration::from_millis(150)));
    let finished = visible(&term, after_start + Duration::from_secs(1));
    assert_eq!(
        finished[0].image.frames[0].pixels,
        [0, 0, 255, 255].repeat(2)
    );
    assert!(finished[0].next_frame_in.is_none());
    assert!(term.take_pending_output().is_empty());
}

#[test]
fn invalid_upload_base_is_rejected_without_queuing_file_requests() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(&mut term, "a=f,i=7,c=99,s=1,v=1", &[0, 0, 255, 255]);
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;EINVAL\x1b\\");
    send(&mut term, "a=f,i=7,c=99,s=1,v=1,t=f", b"/unused.rgba");
    let file_reply = if cfg!(feature = "file-media") {
        b"\x1b_Gi=7;EINVAL\x1b\\".as_slice()
    } else {
        b"\x1b_Gi=7;ENOTSUP\x1b\\".as_slice()
    };
    assert_eq!(term.take_pending_output(), file_reply);
    assert!(term.effects.kitty_file_requests.is_empty());
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [255, 0, 0, 255].repeat(2)
    );
}

#[test]
fn frame_edits_ignore_the_base_selector() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(
        &mut term,
        "a=f,i=7,r=1,c=99,s=1,v=1,x=1,X=1",
        &[0, 0, 255, 255],
    );
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,r=1;OK\x1b\\");
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [255, 0, 0, 255, 0, 0, 255, 255]
    );
}

#[test]
fn delete_frame_cancels_partial_upload_and_uppercase_removes_last_frame() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(
        &mut term,
        "a=f,i=7,s=2,v=1",
        &[0, 0, 255, 255, 0, 0, 255, 255],
    );
    term.take_pending_output();
    term.process(b"\x1b_Ga=f,i=7,s=2,v=1,m=1;AAAA\x1b\\\x1b_Ga=d,d=f,i=7,r=1\x1b\\");
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [0, 0, 255, 255, 0, 0, 255, 255]
    );
    send(
        &mut term,
        "a=f,i=7,s=2,v=1",
        &[0, 255, 0, 255, 0, 255, 0, 255],
    );
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,r=2;OK\x1b\\");
    term.process(b"\x1b_Ga=d,d=F,i=7,r=2\x1b\\\x1b_Ga=d,d=f,i=7\x1b\\");
    assert_eq!(visible(&term, Instant::now()).len(), 1);
    term.process(b"\x1b_Ga=d,d=F,i=7\x1b\\");
    assert!(visible(&term, Instant::now()).is_empty());
    assert!(term.kitty_images().get(7).is_none());
}

#[test]
fn frame_delete_with_conflicting_ids_replies_without_deleting_the_image() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    term.process(b"\x1b_Ga=d,d=F,i=7,I=8\x1b\\");
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,I=8;EINVAL\x1b\\");
    assert!(term.kitty_images().get(7).is_some());
}

#[test]
fn frame_edits_reserve_the_full_destination_even_when_storage_is_full() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    term.pane.protocol.limits.kitty_graphics_storage_bytes = 8;
    let busy = term.inner.pane.images.render_budget.reserve(4, 8).unwrap();
    let patch = "a=f,i=7,r=1,s=1,v=1";
    let compose = b"\x1b_Ga=c,i=7,r=1,c=1,w=1,x=1,C=1\x1b\\";
    send(&mut term, patch, &[0, 255, 0, 255]);
    term.process(compose);
    assert_eq!(
        term.take_pending_output(),
        b"\x1b_Gi=7,r=1;ENOSPC\x1b\\\x1b_Gi=7;ENOSPC\x1b\\"
    );
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [255, 0, 0, 255].repeat(2)
    );

    drop(busy);
    send(&mut term, patch, &[0, 255, 0, 255]);
    term.process(compose);
    assert_eq!(
        term.take_pending_output(),
        b"\x1b_Gi=7,r=1;OK\x1b\\\x1b_Gi=7;OK\x1b\\"
    );
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [0, 255, 0, 255].repeat(2)
    );
}

#[test]
fn frame_quota_failure_preserves_the_image_and_deletion_returns_capacity() {
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    crate::settings::set_terminal_limits(
        &mut term.inner.pane.protocol,
        config41::TerminalLimits {
            kitty_graphics_storage_bytes: 16,
            ..Default::default()
        },
    );
    send(&mut term, "a=f,i=7,s=2,v=1", &[0; 8]);
    term.take_pending_output();
    send(&mut term, "a=f,i=7,s=2,v=1", &[0; 8]);
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOSPC\x1b\\");
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [255, 0, 0, 255, 255, 0, 0, 255]
    );
    term.process(b"\x1b_Ga=d,d=f,i=7,r=2\x1b\\");
    send(&mut term, "a=f,i=7,s=2,v=1", &[0; 8]);
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,r=2;OK\x1b\\");
}

#[test]
fn frame_edits_reach_completed_blocks_and_stale_placements_do_not_bind_reused_ids() {
    let mut term = TestTerm::new_80x24();
    term.process(b"\x1b]133;A\x07prompt\x1b]133;B\x07cmd\x1b]133;C\x07\r\n");
    seed(&mut term);
    term.process(b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07next");
    assert!(!term.pane.active.archive.blocks().is_empty());
    send(
        &mut term,
        "a=f,i=7,r=1,s=2,v=1,X=1",
        &[0, 255, 0, 255, 0, 255, 0, 255],
    );
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [0, 255, 0, 255, 0, 255, 0, 255]
    );
    send(&mut term, "a=t,i=7,s=1,v=1", &[0, 0, 255, 255]);
    assert!(visible(&term, Instant::now()).is_empty());
}

#[test]
#[cfg(feature = "file-media")]
fn shared_terminal_composes_an_approved_file_frame() {
    let path =
        std::env::temp_dir().join(format!("term41-shared-frame-{}.rgba", std::process::id()));
    std::fs::write(&path, [0, 255, 0, 255]).unwrap();
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(
        &mut term,
        "a=f,i=7,t=f,s=1,v=1,c=1",
        path.as_os_str().as_encoded_bytes(),
    );
    let file = term.effects.kitty_file_requests.pop().unwrap().prepare();
    std::fs::remove_file(path).unwrap();
    let terminal = parking_lot::Mutex::new(term.inner);
    let mut guard = terminal.lock();
    let effects = crate::Terminal::apply_prepared_kitty_file_shared(&mut guard, file);
    assert_eq!(effects.host_bytes, b"\x1b_Gi=7,r=2;OK\x1b\\");
    let mut effects = crate::TerminalEffects::default();
    let mut access = crate::processing::TerminalAccess::Shared(&mut guard);
    let pending = super::handle_kitty_graphics(b"Ga=c,i=7,r=2,c=1,C=1", &mut access, &mut effects);
    crate::offload::run_pending_inline(&mut access, pending, &mut effects);
    assert_eq!(effects.host_bytes, b"\x1b_Gi=7;OK\x1b\\");
    let root = guard.pane.images.kitty_images.get(7).unwrap();
    assert_eq!(root.frames[0].pixels, [0, 255, 0, 255, 255, 0, 0, 255]);
}

#[test]
#[cfg(feature = "file-media")]
fn file_frame_uses_existing_permission_flow_and_rejects_replaced_targets() {
    let path = std::env::temp_dir().join(format!("term41-animation-{}.rgba", std::process::id()));
    std::fs::write(&path, [0, 255, 0, 255]).unwrap();
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(
        &mut term,
        "a=f,i=7,t=f,s=1,v=1,c=1",
        path.to_str().unwrap().as_bytes(),
    );
    assert!(term.take_pending_output().is_empty());
    let request = term.effects.kitty_file_requests.pop().unwrap();
    let effects = term.inner.apply_kitty_file_request(request);
    term.effects.extend(effects);
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,r=2;OK\x1b\\");
    send(
        &mut term,
        "a=f,i=7,t=f,s=1,v=1",
        path.to_str().unwrap().as_bytes(),
    );
    let request = term.effects.kitty_file_requests.pop().unwrap();
    seed(&mut term);
    let effects = term.inner.apply_kitty_file_request(request);
    term.effects.extend(effects);
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOENT\x1b\\");
    std::fs::remove_file(path).unwrap();
}

#[test]
#[cfg(feature = "file-media")]
fn deferred_file_frame_rejects_renumbered_targets() {
    let path = std::env::temp_dir().join(format!(
        "term41-animation-renumber-{}.rgba",
        std::process::id()
    ));
    std::fs::write(&path, [0, 255, 0, 255]).unwrap();
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(
        &mut term,
        "a=f,i=7,s=2,v=1",
        &[0, 0, 255, 255, 0, 0, 255, 255],
    );
    send(&mut term, "a=f,i=7,s=2,v=1", &[255; 8]);
    term.take_pending_output();
    send(
        &mut term,
        "a=f,i=7,r=2,t=f,s=1,v=1",
        path.to_str().unwrap().as_bytes(),
    );
    let request = term.effects.kitty_file_requests.pop().unwrap();
    term.process(b"\x1b_Ga=d,d=f,i=7,r=1\x1b\\");
    let effects = term.inner.apply_kitty_file_request(request);
    term.effects.extend(effects);
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,r=2;ENOENT\x1b\\");
    term.process(b"\x1b_Ga=a,i=7,c=2\x1b\\");
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [255; 8]
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
#[cfg(feature = "file-media")]
fn deferred_file_frame_rejects_a_deleted_base() {
    let path =
        std::env::temp_dir().join(format!("term41-animation-base-{}.rgba", std::process::id()));
    std::fs::write(&path, [0, 255, 0, 255]).unwrap();
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(&mut term, "a=f,i=7,s=2,v=1", &[0, 0, 255, 255].repeat(2));
    term.take_pending_output();
    send(
        &mut term,
        "a=f,i=7,c=1,t=f,s=1,v=1",
        path.to_str().unwrap().as_bytes(),
    );
    let request = term.effects.kitty_file_requests.pop().unwrap();
    term.process(b"\x1b_Ga=d,d=f,i=7,r=1\x1b\\");
    let effects = term.inner.apply_kitty_file_request(request);
    term.effects.extend(effects);
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7;ENOENT\x1b\\");
    assert!(term.kitty_images().frame_identity(7, 2).is_none());
    assert_eq!(
        visible(&term, Instant::now())[0].image.frames[0].pixels,
        [0, 0, 255, 255].repeat(2)
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
#[cfg(feature = "file-media")]
fn deferred_file_frames_preserve_append_intent_and_allow_successive_edits() {
    let path = std::env::temp_dir().join(format!(
        "term41-animation-queue-{}.rgba",
        std::process::id()
    ));
    std::fs::write(&path, [0, 255, 0, 255]).unwrap();
    let mut term = TestTerm::new_80x24();
    seed(&mut term);
    send(
        &mut term,
        "a=f,i=7,r=2,t=f,s=1,v=1,c=1",
        path.to_str().unwrap().as_bytes(),
    );
    let request = term.effects.kitty_file_requests.pop().unwrap();
    send(&mut term, "a=f,i=7,s=1,v=1", &[0, 0, 255, 255]);
    term.take_pending_output();
    let effects = term.inner.apply_kitty_file_request(request);
    term.effects.extend(effects);
    assert_eq!(term.take_pending_output(), b"\x1b_Gi=7,r=3;OK\x1b\\");
    for _ in 0..2 {
        send(
            &mut term,
            "a=f,i=7,r=2,c=99,t=f,s=1,v=1",
            path.to_str().unwrap().as_bytes(),
        );
    }
    let requests = std::mem::take(&mut term.effects.kitty_file_requests);
    for request in requests {
        let effects = term.inner.apply_kitty_file_request(request);
        term.effects.extend(effects);
    }
    assert_eq!(
        term.take_pending_output(),
        b"\x1b_Gi=7,r=2;OK\x1b\\\x1b_Gi=7,r=2;OK\x1b\\"
    );
    std::fs::remove_file(path).unwrap();
}
