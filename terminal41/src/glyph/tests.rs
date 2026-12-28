use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use font41::DrcsContext;
use font41::DrcsGeometryClass;
use font41::FontSystem;
use font41::attrs::CellAttrs;
use smol_str::SmolStr;

use crate::test_support::TestTerm;

mod color;

// A 1000-unit square. The header deliberately claims zero bounds.
const SQUARE: &str = "AAEAAAAAAAAAAAADAAAxIREhA+j8GAPo";

fn send(
    term: &mut TestTerm,
    request: &str,
) -> String {
    term.process(format!("\x1b_25a1;{request}\x1b\\").as_bytes());
    String::from_utf8(term.take_pending_output()).unwrap()
}

#[test]
fn probe_and_queries_preserve_order_and_validate_echoed_fields() {
    let mut t = TestTerm::new_80x24();
    t.inner.set_glyph_coverage(Some(std::sync::Arc::new(
        FontSystem::embedded(16., 1).glyph_coverage(),
    )));
    for byte in b"\x1b_025a1;s\x1b\\\x1b_25a1;s\x1b\\\x1b_25a1;q;cp=41\x1b\\\x1b[c" {
        t.process(&[*byte]);
    }
    assert!(t.take_pending_output().starts_with(
        b"\x1b_25a1;s;fmt=glyf,colrv0,colrv1\x1b\\\x1b_25a1;q;cp=41;status=system\x1b\\\x1b[?"
    ));
    for field in [
        "cp=d800",
        "cp=110000",
        "cp=41;grapheme=42",
        "cp=4\x07",
        "grapheme=41,",
    ] {
        assert_eq!(
            send(&mut t, &format!("q;{field}")),
            "\x1b_25a1;q;reason=malformed_query\x1b\\"
        );
    }
    assert_eq!(
        send(&mut t, "q;grapheme=41,301"),
        "\x1b_25a1;q;grapheme=41,301;reason=unsupported\x1b\\"
    );
}

#[test]
fn registration_changes_pixels_and_preserves_cell_text_and_old_snapshots() {
    let mut t = TestTerm::new_80x24();
    let mut fonts = FontSystem::embedded(16., 1);
    t.inner
        .set_glyph_coverage(Some(std::sync::Arc::new(fonts.glyph_coverage())));
    let text = "\u{100000}";
    t.process(format!("\x1b[?1049h{text} X").as_bytes());
    assert_eq!(
        send(
            &mut t,
            &format!("r;cp=100000;width=2;size=stretch;{SQUARE}")
        ),
        "\x1b_25a1;r;cp=100000;status=0\x1b\\"
    );
    assert_eq!(
        send(&mut t, "q;cp=100000"),
        "\x1b_25a1;q;cp=100000;status=system,glossary\x1b\\"
    );
    let old = crate::snapshot::snapshot_terminal(&mut t.inner);
    assert_eq!(t.visible_row(0).cells()[0], text);
    assert_eq!(t.visible_row(0).cells()[2], "X");
    use crate::selection::SelectionMode;
    use crate::selection::selection_text;
    use crate::selection::start_rendered_selection;
    let selection = start_rendered_selection(
        t.active(),
        t.viewport(),
        t.viewport_offset(),
        0,
        0,
        SelectionMode::Line,
    );
    assert_eq!(
        selection_text(selection.as_ref(), t.active()).as_deref(),
        Some("\u{100000} X")
    );
    t.open_search();
    t.update_search(crate::view::SearchAction::Append(text));
    t.refresh_search_for_test(None);
    assert_eq!(t.view.search.matches().len(), 1);
    assert!(
        send(
            &mut t,
            &format!("r;cp=100000;reply=2;pad=0.25,0,0,0;{SQUARE}")
        )
        .is_empty()
    );
    let new = crate::snapshot::snapshot_terminal(&mut t.inner);
    assert_ne!(old.drcs_generation, new.drcs_generation);
    assert_eq!(
        send(&mut t, "c;cp=100000"),
        "\x1b_25a1;c;cp=100000;status=0\x1b\\"
    );
    assert_eq!(
        send(&mut t, "q;cp=100000"),
        "\x1b_25a1;q;cp=100000;status=system\x1b\\"
    );
    for (snapshot, next, width, full) in [
        (&old, " ", 2, true),
        (&old, "X", 1, true),
        (&new, " ", 1, false),
    ] {
        let ctx = DrcsContext {
            glyphs: &snapshot.drcs_glyphs,
            geometry: DrcsGeometryClass::Col80Line24,
        };
        let row = [SmolStr::new(text), SmolStr::new(next)];
        let shaped = fonts.shape_row_with_drcs(&row, &[CellAttrs::empty(); 2], Some(ctx));
        let g = &shaped[0];
        assert_eq!(g.font_id, font41::FontId::Glossary);
        assert_eq!(g.cells_wide, width);
        let raster = font41::GlyphRasterRequest {
            drcs: Some(ctx),
            ..font41::GlyphRasterRequest::unscaled(g, [0; 3])
        }
        .rasterize(&fonts);
        assert_eq!(raster.width, fonts.cell_width() * u32::from(width));
        assert!(raster.bitmap.as_chunks::<4>().0.iter().any(|p| p[3] != 0));
        assert_eq!(raster.bitmap[3] == 255, full);
    }
}

#[test]
fn rejected_replacements_are_atomic_and_storage_is_reclaimed() {
    let mut t = TestTerm::new_80x24();
    t.inner.pane.protocol.limits.glyph_storage_bytes = 256 + 4 * 12;
    assert!(send(&mut t, &format!("r;cp=1003ff;reply=0;{SQUARE}")).is_empty());
    let before = t.drcs_render_glyphs();
    for (fields, reason) in [
        ("cp=100400;fmt=bad;xx", "out_of_namespace"),
        ("cp=f0000;xx", "out_of_namespace"),
        ("cp=1003ff;fmt=vg;width=3;xx", "unsupported_format"),
        ("cp=1003ff;pad=NaN,0,0,0;xx", "malformed_payload"),
        ("cp=1003ff;////", "composite_unsupported"),
        ("cp=1003ff;AA==", "malformed_payload"),
    ] {
        assert!(
            send(&mut t, &format!("r;reply=2;{fields}"))
                .contains(&format!("status=1;reason={reason}"))
        );
    }
    assert!(send(&mut t, "r;reply=0;cp=1003ff;!!!").is_empty());
    assert!(send(&mut t, &format!("r;cp=100000;{SQUARE}")).contains("reason=no_space"));
    assert!(send(&mut t, "c;cp=41").contains("out_of_namespace"));
    assert!(std::sync::Arc::ptr_eq(&before, &t.drcs_render_glyphs()));
    assert!(TestTerm::new_80x24().drcs_render_glyphs().is_empty());
    assert_eq!(send(&mut t, "c"), "\x1b_25a1;c;status=0\x1b\\");
    assert!(send(&mut t, &format!("r;cp=100000;{SQUARE}")).contains("status=0"));
    t.process(b"\x1bc");
    assert!(t.drcs_render_glyphs().is_empty());
}

#[test]
fn extensions_are_ignored_and_replies_are_not_answered() {
    let mut t = TestTerm::new_80x24();
    assert!(send(&mut t, "s;future=1").contains("fmt=glyf"));
    assert!(send(&mut t, "s;fmt=glyf").is_empty());
    assert!(send(&mut t, &format!("r;future=1;cp=100000;{SQUARE}")).contains("status=0"));
    assert_eq!(
        send(&mut t, "q;cp=100000;future=1"),
        "\x1b_25a1;q;cp=100000;status=glossary\x1b\\"
    );
    assert!(send(&mut t, "q;cp=100000;status=glossary").is_empty());
    assert!(send(&mut t, "c;status=0").is_empty());
    assert_eq!(t.drcs_render_glyphs().len(), 1);
    assert!(
        send(&mut t, &format!("r;cp=100000;width=1;width=2;{SQUARE}"))
            .contains("malformed_payload")
    );
    assert!(send(&mut t, "c;cp=100000;future=1;").contains("status=0"));
    assert!(t.drcs_render_glyphs().is_empty());
}

#[test]
fn echoed_registration_replies_do_not_change_the_glyph_store_or_reply() {
    let mut t = TestTerm::new_80x24();
    let ok = send(&mut t, &format!("r;cp=100000;{SQUARE}"));
    assert_eq!(ok, "\x1b_25a1;r;cp=100000;status=0\x1b\\");
    let error = send(&mut t, "r;cp=100000;AA==");
    assert_eq!(
        error,
        "\x1b_25a1;r;cp=100000;status=1;reason=malformed_payload\x1b\\"
    );
    let before = t.drcs_render_glyphs();
    for reply in [ok, error] {
        t.process(reply.as_bytes());
        assert!(t.take_pending_output().is_empty());
        assert!(std::sync::Arc::ptr_eq(&before, &t.drcs_render_glyphs()));
    }
}

#[test]
fn every_slot_can_be_registered_and_cleared_independently() {
    let mut t = TestTerm::new_80x24();
    t.inner.set_glyph_coverage(Some(std::sync::Arc::new(
        FontSystem::embedded(16., 1).glyph_coverage(),
    )));
    for cp in 0x100000..=0x1003ff {
        assert!(send(&mut t, &format!("r;cp={cp:x};reply=2;{SQUARE}")).is_empty());
    }
    assert_eq!(t.drcs_render_glyphs().len(), 1024);
    assert!(send(&mut t, "c;cp=100000;reply=2").is_empty());
    assert_eq!(t.drcs_render_glyphs().len(), 1023);
    assert_eq!(
        send(&mut t, "q;cp=1003ff"),
        "\x1b_25a1;q;cp=1003ff;status=glossary\x1b\\"
    );
    assert!(send(&mut t, "c;reply=0").is_empty());
    assert!(t.drcs_render_glyphs().is_empty());
}

#[test]
fn split_large_registration_with_padded_base64_reaches_the_decoder() {
    // One contour at the point limit, using full coordinate deltas.
    let mut bytes = vec![0; 14];
    bytes[1] = 1;
    bytes[10..12].copy_from_slice(&5460_u16.to_be_bytes());
    bytes.extend([1; 5461]);
    bytes.resize(14 + 5461 * 5, 0);
    bytes.push(0);
    let payload = STANDARD.encode(bytes);
    assert!(payload.ends_with('='));
    let mut t = TestTerm::new_80x24();
    let request = format!("\x1b_25a1;r;cp=100000;fmt=glyf;{payload}\x1b\\");
    for chunk in request.as_bytes().chunks(517) {
        t.process(chunk);
    }
    assert_eq!(
        t.take_pending_output(),
        b"\x1b_25a1;r;cp=100000;status=0\x1b\\"
    );
}

#[test]
fn discarded_glyphs_leave_kitty_transfers_intact() {
    let mut t = TestTerm::new_80x24();
    t.process(b"\x1b_Ga=t,f=32,s=1,v=1,i=7,m=1;/wAA\x1b\\");
    t.process(b"\x1b_25a1;r;cp=100000;\x18");
    t.process(format!("\x1b_25a1;r;cp=100000;{}\x1b\\", "A".repeat(65536)).as_bytes());
    t.process(b"\x1b_Gm=0;/w==\x1b\\");
    assert_eq!(
        t.kitty_images().get(7).unwrap().frames[0].pixels,
        [255, 0, 0, 255]
    );
}

#[test]
fn parser_limits_and_cancellation_recover_at_the_terminator() {
    let mut t = TestTerm::new_80x24();
    let mut bytes = vec![0; 32768];
    for len in [32768, 32769] {
        bytes.resize(len, 0);
        let response = send(&mut t, &format!("r;cp=100000;{}", STANDARD.encode(&bytes)));
        assert!(response.contains(if len == 32768 {
            "malformed_payload"
        } else {
            "payload_too_large"
        }));
    }
    assert!(send(&mut t, &format!("r;cp=100000;{}", "A".repeat(65536))).is_empty());
    t.process(format!("\x1b_25a1;r;cp=100000;{SQUARE}\x18Z").as_bytes());
    assert!(t.drcs_render_glyphs().is_empty());
    assert_eq!(t.visible_row(0).cells()[0], "Z");
    assert!(send(&mut t, "s").contains("fmt=glyf"));
}

#[test]
fn custom_glyph_coverage_answers_queries_and_tracks_stamp_identity() {
    #[derive(Debug)]
    struct StaticCoverage {
        id: usize,
        present: char,
    }

    impl crate::GlyphCoverage for StaticCoverage {
        fn covers(
            &self,
            ch: char,
        ) -> Option<bool> {
            Some(ch == self.present)
        }

        fn identity(&self) -> Option<[usize; 5]> {
            Some([self.id, 0, 0, 0, 0])
        }
    }

    let mut t = TestTerm::new_80x24();
    assert_eq!(
        send(&mut t, "q;cp=41"),
        "\x1b_25a1;q;cp=41;reason=unknown\x1b\\"
    );

    let first = std::sync::Arc::new(StaticCoverage {
        id: 1,
        present: 'A',
    });
    t.inner.set_glyph_coverage(Some(first));
    let stamp = t.inner.grid_metrics_stamp();
    assert_eq!(
        send(&mut t, "q;cp=41"),
        "\x1b_25a1;q;cp=41;status=system\x1b\\"
    );
    assert_eq!(send(&mut t, "q;cp=42"), "\x1b_25a1;q;cp=42;status=\x1b\\");

    // Re-applying the same identity preserves the grid metrics stamp.
    t.inner
        .set_glyph_coverage(Some(std::sync::Arc::new(StaticCoverage {
            id: 1,
            present: 'A',
        })));
    assert!(stamp.is_current());

    // Changing the identity invalidates the stamp.
    t.inner
        .set_glyph_coverage(Some(std::sync::Arc::new(StaticCoverage {
            id: 2,
            present: 'B',
        })));
    assert!(!stamp.is_current());
    assert_eq!(
        send(&mut t, "q;cp=42"),
        "\x1b_25a1;q;cp=42;status=system\x1b\\"
    );

    // Mutating a shared provider's identity in place still invalidates the
    // stamp when the same Arc is reapplied.
    #[derive(Debug)]
    struct MutableCoverage {
        rev: std::sync::atomic::AtomicUsize,
    }
    impl crate::GlyphCoverage for MutableCoverage {
        fn covers(
            &self,
            ch: char,
        ) -> Option<bool> {
            Some(ch == 'A' && self.rev.load(std::sync::atomic::Ordering::Acquire) == 1)
        }

        fn identity(&self) -> Option<[usize; 5]> {
            Some([
                self.rev.load(std::sync::atomic::Ordering::Acquire),
                0,
                0,
                0,
                0,
            ])
        }
    }
    let shared = std::sync::Arc::new(MutableCoverage {
        rev: std::sync::atomic::AtomicUsize::new(1),
    });
    t.inner.set_glyph_coverage(Some(shared.clone()));
    let mutable_stamp = t.inner.grid_metrics_stamp();
    assert_eq!(
        send(&mut t, "q;cp=41"),
        "\x1b_25a1;q;cp=41;status=system\x1b\\"
    );
    shared.rev.store(2, std::sync::atomic::Ordering::Release);
    t.inner.set_glyph_coverage(Some(shared));
    assert!(!mutable_stamp.is_current());
    assert_eq!(send(&mut t, "q;cp=41"), "\x1b_25a1;q;cp=41;status=\x1b\\");

    // Replacing a drifted provider with a different provider whose identity
    // matches the old cached identity still installs the replacement and
    // invalidates the stamp.
    let drifted = std::sync::Arc::new(MutableCoverage {
        rev: std::sync::atomic::AtomicUsize::new(1),
    });
    t.inner.set_glyph_coverage(Some(drifted.clone()));
    let drift_stamp = t.inner.grid_metrics_stamp();
    drifted.rev.store(2, std::sync::atomic::Ordering::Release);
    t.inner
        .set_glyph_coverage(Some(std::sync::Arc::new(StaticCoverage {
            id: 1,
            present: 'A',
        })));
    assert!(!drift_stamp.is_current());
    assert_eq!(
        send(&mut t, "q;cp=41"),
        "\x1b_25a1;q;cp=41;status=system\x1b\\"
    );

    // A provider that does not report an identity conservatively invalidates
    // the stamp even when the same Arc is reapplied.
    #[derive(Debug)]
    struct UnidentifiedCoverage(std::sync::atomic::AtomicBool);
    impl crate::GlyphCoverage for UnidentifiedCoverage {
        fn covers(
            &self,
            ch: char,
        ) -> Option<bool> {
            Some(ch == 'A' && self.0.load(std::sync::atomic::Ordering::Acquire))
        }
    }
    let anon = std::sync::Arc::new(UnidentifiedCoverage(std::sync::atomic::AtomicBool::new(
        true,
    )));
    t.inner.set_glyph_coverage(Some(anon.clone()));
    let anon_stamp = t.inner.grid_metrics_stamp();
    anon.0.store(false, std::sync::atomic::Ordering::Release);
    t.inner.set_glyph_coverage(Some(anon));
    assert!(!anon_stamp.is_current());
    assert_eq!(send(&mut t, "q;cp=41"), "\x1b_25a1;q;cp=41;status=\x1b\\");
}
