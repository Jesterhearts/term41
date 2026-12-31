use super::*;
use crate::kitty::KittyAction;
use crate::kitty::parse_command;

fn frame_params(keys: &[u8]) -> FrameTransmitParams {
    let Ok(KittyAction::TransmitFrame(params)) = parse_command(&[b"a=f,", keys].concat()).action
    else {
        panic!("expected frame transmission");
    };
    params
}

fn compose_params(keys: &[u8]) -> FrameComposeParams {
    let Ok(KittyAction::ComposeFrame(params)) = parse_command(&[b"a=c,", keys].concat()).action
    else {
        panic!("expected frame composition");
    };
    params
}

fn pixel(rgba: [u8; 4]) -> DecodedImage {
    DecodedImage::single_frame(1, 1, rgba.to_vec())
}

fn store() -> KittyImageStore {
    let mut store = KittyImageStore::new();
    store.store(7, pixel([255, 0, 0, 255]), 1024).unwrap();
    store
}

fn control(
    store: &mut KittyImageStore,
    keys: &str,
    now: Instant,
) {
    let Ok(KittyAction::ControlAnimation(params)) =
        parse_command(&[b"a=a,", keys.as_bytes()].concat()).action
    else {
        panic!("expected animation control");
    };
    store.control_animation(7, &params, now).unwrap();
}

fn append(
    store: &mut KittyImageStore,
    rgba: [u8; 4],
    keys: &str,
    now: Instant,
) -> u32 {
    store
        .transmit_frame(7, &frame_params(keys.as_bytes()), pixel(rgba), 1024, now)
        .unwrap()
}

fn pixels(
    store: &KittyImageStore,
    now: Instant,
) -> &[u8] {
    &store.presentation(7, now).unwrap().image.frames[0].pixels
}

#[test]
fn rendered_composition_cannot_overwrite_a_newer_edit() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "", now);
    let edit = store
        .plan_composition(7, &compose_params(b"r=2,c=1,C=1"))
        .unwrap();
    let rendered = edit.render();
    assert_eq!(pixels(&store, now), [255, 0, 0, 255]);

    append(&mut store, [0, 0, 255, 255], "r=1", now);
    let revision = store.image_update_generation(7);
    assert_eq!(
        store.commit_frame(rendered, 1024, now),
        Err(KittyAnimationError::MissingImage)
    );
    assert_eq!(store.image_update_generation(7), revision);
    assert_eq!(pixels(&store, now), [0, 0, 255, 255]);
}

#[test]
fn rendered_append_rechecks_store_identity_and_available_space() {
    let now = Instant::now();
    let mut original = store();
    let mut other = store();
    let plan = |store: &KittyImageStore| {
        store
            .plan_transmission(7, &frame_params(b"c=1"), pixel([0, 0, 255, 128]), 8)
            .unwrap()
    };
    assert_eq!(
        other.commit_frame(plan(&original).render(), 8, now),
        Err(KittyAnimationError::MissingImage)
    );
    let edit = plan(&original);
    original.store(8, pixel([0; 4]), 8).unwrap();
    assert_eq!(
        original.commit_frame(edit.render(), 8, now),
        Err(KittyAnimationError::StorageLimitExceeded)
    );
    assert_eq!(original.frame_identity(7, 2), None);
    assert_eq!(original.used_bytes, 8);
    let rendered = original
        .plan_transmission(7, &frame_params(b"c=1"), pixel([0, 0, 255, 128]), 12)
        .unwrap()
        .render();
    assert_eq!(original.commit_frame(rendered, 12, now), Ok(2));
    control(&mut original, "c=2", now);
    assert_eq!(pixels(&original, now), [127, 0, 128, 255]);
}

#[test]
fn frames_blend_over_background_and_snapshot_their_base() {
    let now = Instant::now();
    let mut store = KittyImageStore::new();
    store
        .store(
            7,
            DecodedImage::single_frame(2, 1, [255, 0, 0, 255].repeat(2)),
            1024,
        )
        .unwrap();
    append(&mut store, [0, 0, 255, 128], "c=1,x=1", now);
    control(&mut store, "c=2", now);
    assert_eq!(pixels(&store, now), [255, 0, 0, 255, 127, 0, 128, 255]);

    append(&mut store, [0, 255, 0, 255], "r=1", now);
    assert_eq!(pixels(&store, now), [255, 0, 0, 255, 127, 0, 128, 255]);
    append(&mut store, [10, 20, 30, 0], "r=2,x=1,X=1", now);
    assert_eq!(pixels(&store, now), [255, 0, 0, 255, 10, 20, 30, 0]);

    append(&mut store, [0, 0, 255, 128], "Y=4278190335", now);
    control(&mut store, "c=3", now);
    assert_eq!(pixels(&store, now), [127, 0, 128, 255, 255, 0, 0, 255]);
}

#[test]
fn composition_checks_bounds_and_overlap_before_mutation() {
    let now = Instant::now();
    let mut store = KittyImageStore::new();
    store
        .store(
            7,
            DecodedImage::single_frame(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 128]),
            1024,
        )
        .unwrap();
    let original = store.presentation(7, now).unwrap().revision;
    for keys in [
        "r=1,c=1",
        "r=1,c=1,w=1,x=4294967295",
        "r=1,c=1,w=3",
        "r=1,c=3",
    ] {
        assert!(
            store
                .compose_frame(7, &compose_params(keys.as_bytes()))
                .is_err()
        );
        assert_eq!(store.presentation(7, now).unwrap().revision, original);
    }
    let original_pixels = pixels(&store, now).as_ptr();
    store
        .compose_frame(7, &compose_params(b"r=1,c=1,w=1,X=1,x=0"))
        .unwrap();
    assert_eq!(pixels(&store, now), [127, 0, 128, 255, 0, 0, 255, 128]);
    assert_eq!(pixels(&store, now).as_ptr(), original_pixels);
    let snapshot = store.presentation(7, now).unwrap().image.clone();
    store
        .compose_frame(7, &compose_params(b"r=1,c=1,w=1,X=1,x=0,C=1"))
        .unwrap();
    assert_eq!(pixels(&store, now), [0, 0, 255, 128, 0, 0, 255, 128]);
    assert_eq!(
        snapshot.frames[0].pixels,
        [127, 0, 128, 255, 0, 0, 255, 128]
    );
    assert_ne!(store.presentation(7, now).unwrap().revision, original);
}

#[test]
fn frame_patches_reuse_unique_pixels_and_keep_retained_pixels() {
    let now = Instant::now();
    let mut store = store();
    let identity = store.frame_identity(7, 1);
    let original_pixels = pixels(&store, now).as_ptr();
    assert_eq!(append(&mut store, [0, 255, 0, 255], "r=1", now), 1);
    assert_eq!(pixels(&store, now).as_ptr(), original_pixels);

    let snapshot = store.presentation(7, now).unwrap().image.clone();
    let revision = store.presentation(7, now).unwrap().revision;
    append(&mut store, [0, 0, 255, 255], "r=1", now);
    assert_eq!(pixels(&store, now), [0, 0, 255, 255]);
    assert_eq!(snapshot.frames[0].pixels, [0, 255, 0, 255]);
    assert_ne!(store.presentation(7, now).unwrap().revision, revision);
    assert_eq!(store.frame_identity(7, 1), identity);
}

#[test]
fn cross_frame_composition_reuses_only_unique_destination_pixels() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "", now);
    control(&mut store, "c=2", now);
    let original_pixels = pixels(&store, now).as_ptr();
    let compose = compose_params(b"r=1,c=2,C=1");
    store.compose_frame(7, &compose).unwrap();
    assert_eq!(pixels(&store, now), [255, 0, 0, 255]);
    assert_eq!(pixels(&store, now).as_ptr(), original_pixels);

    let snapshot = store.presentation(7, now).unwrap().image.clone();
    append(&mut store, [0, 0, 255, 255], "r=1", now);
    store.compose_frame(7, &compose).unwrap();
    assert_eq!(pixels(&store, now), [0, 0, 255, 255]);
    assert_eq!(snapshot.frames[0].pixels, [255, 0, 0, 255]);
    control(&mut store, "c=1", now);
    assert_eq!(pixels(&store, now), [0, 0, 255, 255]);
}

#[test]
fn terminal_playback_skips_gapless_frames_and_honors_loop_limit() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "z=10", now);
    append(&mut store, [0, 0, 255, 255], "z=20", now);
    control(&mut store, "s=3,v=3", now);
    for (ms, expected) in [
        (0, [0, 255, 0, 255]),
        (10, [0, 0, 255, 255]),
        (30, [0, 255, 0, 255]),
        (40, [0, 0, 255, 255]),
        (60, [0, 0, 255, 255]),
        (1000, [0, 0, 255, 255]),
    ] {
        assert_eq!(pixels(&store, now + Duration::from_millis(ms)), expected);
    }
    assert_eq!(
        store
            .presentation(7, now + Duration::from_millis(9))
            .unwrap()
            .next_frame_in,
        Some(Duration::from_millis(1))
    );
    assert!(
        store
            .presentation(7, now + Duration::from_millis(60))
            .unwrap()
            .next_frame_in
            .is_none()
    );
    control(&mut store, "s=1,c=1", now + Duration::from_secs(1));
    assert_eq!(
        pixels(&store, now + Duration::from_secs(2)),
        [255, 0, 0, 255]
    );
    control(&mut store, "s=3,v=1", now + Duration::from_secs(2));
    assert_eq!(
        pixels(&store, now + Duration::from_secs(86402)),
        [0, 255, 0, 255]
    );
}

#[test]
fn finite_playback_only_schedules_redraws_until_the_last_visible_frame() {
    let now = Instant::now();
    for gapless_tail in [false, true] {
        let mut store = store();
        append(&mut store, [0, 255, 0, 255], "z=10", now);
        append(&mut store, [0, 0, 255, 255], "z=20", now);
        if gapless_tail {
            append(&mut store, [255, 255, 255, 255], "z=-1", now);
        }
        control(&mut store, "s=3,v=3", now);

        for (ms, next) in [(10, Some(20)), (39, Some(1)), (40, None), (60, None)] {
            let frame = store
                .presentation(7, now + Duration::from_millis(ms))
                .unwrap();
            assert_eq!(frame.next_frame_in, next.map(Duration::from_millis));
        }
        assert_eq!(
            pixels(&store, now + Duration::from_millis(40)),
            pixels(&store, now + Duration::from_millis(60))
        );
    }
}

#[test]
fn loading_playback_only_schedules_redraws_for_timed_frames() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [255, 255, 255, 255], "z=-1", now);
    append(&mut store, [0, 255, 0, 255], "z=20", now);
    append(&mut store, [0, 0, 255, 255], "z=-1", now);
    control(&mut store, "r=1,z=10,s=2", now);

    for (ms, next) in [(0, Some(10)), (10, None), (30, None)] {
        let frame = store
            .presentation(7, now + Duration::from_millis(ms))
            .unwrap();
        assert_eq!(frame.next_frame_in, next.map(Duration::from_millis));
    }
    assert_eq!(
        pixels(&store, now + Duration::from_millis(30)),
        [0, 255, 0, 255]
    );
}

#[test]
fn deleting_a_gapless_loading_tail_does_not_restart_the_previous_gap() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [255, 255, 255, 255], "z=-1", now);
    control(&mut store, "r=1,z=20,s=2", now);
    let deletion = now + Duration::from_millis(30);
    assert_eq!(pixels(&store, deletion), [255, 0, 0, 255]);
    store.delete_frame(7, 2, false, deletion).unwrap();

    let appended = deletion + Duration::from_millis(5);
    append(&mut store, [0, 255, 0, 255], "z=20", appended);
    assert_eq!(pixels(&store, appended), [0, 255, 0, 255]);
}

#[test]
fn root_gap_and_stop_resume_use_one_shared_clock() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "z=20", now);
    control(&mut store, "r=1,z=10,s=3", now);
    assert_eq!(
        pixels(&store, now + Duration::from_millis(9)),
        [255, 0, 0, 255]
    );
    let stop = now + Duration::from_millis(15);
    control(&mut store, "s=1", stop);
    assert_eq!(
        pixels(&store, now + Duration::from_secs(1)),
        [0, 255, 0, 255]
    );
    assert!(store.presentation(7, stop).unwrap().next_frame_in.is_none());
    control(&mut store, "s=3", now + Duration::from_secs(2));
    assert_eq!(
        pixels(&store, now + Duration::from_millis(2020)),
        [255, 0, 0, 255]
    );
}

#[test]
fn reselecting_current_frame_preserves_its_remaining_gap() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "z=10", now);
    control(&mut store, "r=1,z=20,s=3", now);
    for (ms, selector, expected, remaining) in [
        (5, "c=1", [255, 0, 0, 255], 15),
        (25, "c=2", [0, 255, 0, 255], 5),
    ] {
        let selected_at = now + Duration::from_millis(ms);
        control(&mut store, selector, selected_at);
        assert_eq!(pixels(&store, selected_at), expected);
        assert_eq!(
            store.presentation(7, selected_at).unwrap().next_frame_in,
            Some(Duration::from_millis(remaining))
        );
    }
    control(&mut store, "s=1,c=2", now + Duration::from_millis(26));
    let later = now + Duration::from_secs(1);
    assert_eq!(pixels(&store, later), [0, 255, 0, 255]);
    assert!(
        store
            .presentation(7, later)
            .unwrap()
            .next_frame_in
            .is_none()
    );
    control(&mut store, "s=3,c=2", later);
    assert_eq!(
        store.presentation(7, later).unwrap().next_frame_in,
        Some(Duration::from_millis(10))
    );
    assert_eq!(
        pixels(&store, later + Duration::from_millis(10)),
        [255, 0, 0, 255]
    );
}

#[test]
fn shortening_the_active_gap_does_not_skip_following_frames() {
    let now = Instant::now();
    for edit_pixels in [false, true] {
        let mut store = store();
        append(&mut store, [0, 255, 0, 255], "z=100", now);
        append(&mut store, [0, 0, 255, 255], "z=100", now);
        append(&mut store, [255, 255, 255, 255], "z=100", now);
        control(&mut store, "r=1,z=1000,s=3,v=2", now);

        let edit_time = now + Duration::from_millis(500);
        if edit_pixels {
            append(&mut store, [255, 0, 0, 255], "r=1,z=100", edit_time);
        } else {
            control(&mut store, "r=1,z=100", edit_time);
        }
        assert_eq!(pixels(&store, edit_time), [0, 255, 0, 255]);
        assert_eq!(
            store.presentation(7, edit_time).unwrap().next_frame_in,
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            pixels(&store, edit_time + Duration::from_millis(100)),
            [0, 0, 255, 255]
        );
    }
}

#[test]
fn reselecting_the_displayed_frame_at_a_gapless_loading_tail_keeps_waiting() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "z=-1", now);
    control(&mut store, "s=2,r=1,z=100", now);
    let later = now + Duration::from_secs(1);

    assert_eq!(pixels(&store, later), [255, 0, 0, 255]);
    control(&mut store, "c=1", later);
    append(&mut store, [0, 0, 255, 255], "z=100", later);
    assert_eq!(pixels(&store, later), [0, 0, 255, 255]);
}

#[test]
fn clearing_the_gap_of_a_waiting_loading_frame_keeps_it_visible() {
    let now = Instant::now();
    for edit_pixels in [false, true] {
        let mut store = store();
        append(&mut store, [0, 255, 0, 255], "z=-1", now);
        control(&mut store, "s=2,r=1,z=100", now);
        let later = now + Duration::from_secs(1);

        assert_eq!(pixels(&store, later), [255, 0, 0, 255]);
        let expected = if edit_pixels {
            append(&mut store, [255, 255, 255, 255], "r=1,z=-1", later);
            [255, 255, 255, 255]
        } else {
            control(&mut store, "r=1,z=-1", later);
            [255, 0, 0, 255]
        };
        assert_eq!(pixels(&store, later), expected);
        assert_eq!(store.presentation(7, later).unwrap().next_frame_in, None);

        append(&mut store, [0, 0, 255, 255], "z=100", later);
        assert_eq!(pixels(&store, later), [0, 0, 255, 255]);
    }
}

#[test]
fn entering_loading_after_selecting_a_gapless_tail_waits_on_the_last_timed_frame() {
    let now = Instant::now();
    for start_loading in ["s=2", "s=2,c=3"] {
        let mut store = store();
        control(&mut store, "r=1,z=10", now);
        append(&mut store, [0, 255, 0, 255], "z=20", now);
        append(&mut store, [255, 255, 255, 255], "z=-1", now);
        control(&mut store, "s=1,c=3", now);
        assert_eq!(pixels(&store, now), [255, 255, 255, 255]);

        control(&mut store, start_loading, now);
        assert_eq!(pixels(&store, now), [0, 255, 0, 255]);
        assert_eq!(store.presentation(7, now).unwrap().next_frame_in, None);

        let later = now + Duration::from_secs(1);
        append(&mut store, [0, 0, 255, 255], "z=30", later);
        assert_eq!(pixels(&store, later), [0, 0, 255, 255]);
    }
}

#[test]
fn loading_can_expire_a_gap_that_predates_the_clock() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [255, 255, 255, 255], "z=-1", now);
    // Force underflow even on platforms that support instants before boot.
    Arc::make_mut(&mut store.images.get_mut(&7).unwrap().frames)[0].gap = Duration::MAX;
    control(&mut store, "s=2,c=2", now);
    assert_eq!(pixels(&store, now), [255, 0, 0, 255]);

    let later = now + Duration::from_millis(1);
    control(&mut store, "r=1,z=100", later);
    append(&mut store, [0, 0, 255, 255], "z=30", later);
    assert_eq!(pixels(&store, later), [0, 0, 255, 255]);
}

#[test]
fn loading_waits_without_redraws_and_resumes_when_a_frame_arrives() {
    let now = Instant::now();
    let mut store = store();
    control(&mut store, "s=2", now);
    append(&mut store, [0, 255, 0, 255], "z=10", now);
    let later = now + Duration::from_secs(100);
    assert_eq!(pixels(&store, later), [0, 255, 0, 255]);
    assert!(
        store
            .presentation(7, later)
            .unwrap()
            .next_frame_in
            .is_none()
    );
    append(&mut store, [0, 0, 255, 255], "z=20", later);
    assert_eq!(pixels(&store, later), [0, 0, 255, 255]);
    control(&mut store, "s=3", later);
    assert_eq!(
        pixels(&store, later + Duration::from_millis(20)),
        [0, 255, 0, 255]
    );
}

#[test]
fn zero_gap_animation_does_not_spin() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "z=-1", now);
    control(&mut store, "s=3", now);
    assert!(
        store
            .presentation(7, now + Duration::from_secs(100))
            .unwrap()
            .next_frame_in
            .is_none()
    );
    assert_eq!(pixels(&store, now), [255, 0, 0, 255]);
    control(&mut store, "c=2,s=1", now);
    assert_eq!(pixels(&store, now), [0, 255, 0, 255]);
}

#[test]
fn continuous_playback_only_schedules_a_change_to_a_different_frame() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "z=40", now);
    control(&mut store, "r=1,z=-1,s=3", now);
    let later = now + Duration::from_secs(100);
    let sample = store.presentation(7, later).unwrap();
    assert_eq!(sample.image.frames[0].pixels, [0, 255, 0, 255]);
    assert_eq!(sample.next_frame_in, None);
    append(&mut store, [0, 0, 255, 255], "z=20", later);
    assert_eq!(
        store.presentation(7, later).unwrap().next_frame_in,
        Some(Duration::from_millis(40))
    );
    assert_eq!(
        pixels(&store, later + Duration::from_millis(40)),
        [0, 0, 255, 255]
    );
}

#[test]
fn invalid_control_frame_numbers_do_not_block_valid_controls() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "z=10", now);
    control(&mut store, "c=99,r=1,z=20,s=3,v=2", now);
    assert_eq!(pixels(&store, now), [255, 0, 0, 255]);
    assert_eq!(
        store.presentation(7, now).unwrap().next_frame_in,
        Some(Duration::from_millis(20))
    );
    let finished = now + Duration::from_millis(30);
    assert_eq!(pixels(&store, finished), [0, 255, 0, 255]);
    assert!(
        store
            .presentation(7, finished)
            .unwrap()
            .next_frame_in
            .is_none()
    );

    control(&mut store, "r=99,z=-1,c=1,s=3,v=1", finished);
    let later = finished + Duration::from_millis(35);
    assert_eq!(pixels(&store, later), [255, 0, 0, 255]);
    assert_eq!(
        store.presentation(7, later).unwrap().next_frame_in,
        Some(Duration::from_millis(15))
    );
    control(&mut store, "r=99,c=99,s=1", later);
    assert_eq!(
        pixels(&store, later + Duration::from_secs(1)),
        [255, 0, 0, 255]
    );
    assert!(
        store
            .presentation(7, later)
            .unwrap()
            .next_frame_in
            .is_none()
    );
}

#[test]
fn stopping_a_loading_animation_freezes_the_visible_frame_not_a_gapless_tail() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "z=-1", now);
    control(&mut store, "s=2,r=1,z=10", now);
    let later = now + Duration::from_secs(1);
    assert_eq!(pixels(&store, later), [255, 0, 0, 255]);
    control(&mut store, "s=1", later);
    assert_eq!(pixels(&store, later), [255, 0, 0, 255]);
    assert!(
        store
            .presentation(7, later)
            .unwrap()
            .next_frame_in
            .is_none()
    );
}

#[test]
fn deletion_promotes_root_renumbers_frames_and_releases_quota() {
    let now = Instant::now();
    let mut store = store();
    append(&mut store, [0, 255, 0, 255], "", now);
    append(&mut store, [0, 0, 255, 255], "", now);
    control(&mut store, "c=3", now);
    let revision = store.presentation(7, now).unwrap().revision;
    store.delete_frame(7, 1, false, now).unwrap();
    assert_eq!(store.get(7).unwrap().frames[0].pixels, [0, 255, 0, 255]);
    assert_eq!(store.presentation(7, now).unwrap().revision, revision);
    store.delete_frame(7, 99, false, now).unwrap();
    assert_eq!(pixels(&store, now), [0, 255, 0, 255]);
    store.delete_frame(7, 0, false, now).unwrap();
    assert!(store.get(7).is_some());
    store.store(8, pixel([1; 4]), 8).unwrap();
    store.delete_frame(7, 1, true, now).unwrap();
    assert!(store.get(7).is_none());
    store.store(9, pixel([2; 4]), 8).unwrap();
}

#[test]
fn quota_and_invalid_patch_fail_without_changing_existing_frames() {
    let now = Instant::now();
    let mut store = store();
    let cmd = FrameTransmitParams::default();
    let old = store.presentation(7, now).unwrap().revision;
    assert_eq!(
        store.transmit_frame(7, &cmd, pixel([0; 4]), 7, now),
        Err(KittyAnimationError::StorageLimitExceeded)
    );
    assert_eq!(store.presentation(7, now).unwrap().revision, old);
    assert_eq!(
        store.transmit_frame(7, &cmd, DecodedImage::single_frame(1, 1, vec![]), 1024, now),
        Err(KittyAnimationError::InvalidArgument)
    );
    assert_eq!(
        store.transmit_frame(7, &frame_params(b"x=4294967295"), pixel([0; 4]), 1024, now),
        Err(KittyAnimationError::InvalidArgument)
    );
    assert_eq!(
        store.transmit_frame(7, &frame_params(b"c=5"), pixel([0; 4]), 1024, now),
        Err(KittyAnimationError::InvalidArgument)
    );
    assert_eq!(store.presentation(7, now).unwrap().revision, old);
    let edit = frame_params(b"r=1,X=1");
    assert_eq!(
        store.transmit_frame(7, &edit, pixel([0; 4]), 3, now),
        Err(KittyAnimationError::StorageLimitExceeded)
    );
    let rendered = store
        .plan_transmission(7, &edit, pixel([0; 4]), 4)
        .unwrap()
        .render();
    assert_eq!(
        store.commit_frame(rendered, 3, now),
        Err(KittyAnimationError::StorageLimitExceeded)
    );
    assert_eq!(store.presentation(7, now).unwrap().revision, old);
    assert_eq!(pixels(&store, now), [255, 0, 0, 255]);
    store
        .transmit_frame(7, &edit, pixel([0; 4]), 4, now)
        .unwrap();
    assert_eq!(pixels(&store, now), [0; 4]);
}

#[test]
fn frame_count_is_bounded_even_when_pixel_quota_has_room() {
    let now = Instant::now();
    let mut store = store();
    for _ in 1..MAX_FRAMES {
        store
            .transmit_frame(
                7,
                &FrameTransmitParams::default(),
                pixel([0; 4]),
                usize::MAX,
                now,
            )
            .unwrap();
    }
    assert_eq!(
        store.transmit_frame(
            7,
            &FrameTransmitParams::default(),
            pixel([0; 4]),
            usize::MAX,
            now
        ),
        Err(KittyAnimationError::StorageLimitExceeded)
    );
}
