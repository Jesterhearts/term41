use image41::DecodedImage;
use image41::iterm::ChunkedTransmission;
use image41::iterm::FileCommand;
use image41::iterm::ItermCommand;
use image41::iterm::classify_file_command;
use utils41::Instant;

use super::upload::append_iterm_chunk_unlocked;
use super::upload::append_needs_unlocked_copy;
use crate::PlacedImage;
use crate::Screen;
use crate::Viewport;
use crate::dispatch::PendingApplication;
use crate::offload::OffloadJob;
use crate::processing::TerminalAccess;
use crate::screen;

enum ItermOffloadSource {
    Multipart(ChunkedTransmission),
    Single(Vec<u8>),
}

#[derive(Clone, Copy)]
enum ItermRevision {
    Multipart(u64),
    Reset(u64),
}

impl ItermRevision {
    fn is_current(
        self,
        images: &crate::protocol_state::TerminalImageState,
    ) -> bool {
        match self {
            Self::Multipart(revision) => images.iterm_upload.revision == revision,
            Self::Reset(revision) => images.reset_revision == revision,
        }
    }
}

pub(crate) struct ItermOffload {
    source: ItermOffloadSource,
    payload_limit: usize,
    decoded_limit: usize,
    revision: ItermRevision,
}

enum ItermOffloadOutcome {
    None,
    Download(crate::ItermDownload),
    Inline(ItermCommand, DecodedImage),
}

pub(crate) struct CompletedItermOffload {
    revision: ItermRevision,
    outcome: ItermOffloadOutcome,
}

impl ItermOffload {
    pub(crate) fn run(self) -> CompletedItermOffload {
        let cmd = match self.source {
            ItermOffloadSource::Multipart(mut completed) => completed.finish(self.payload_limit),
            ItermOffloadSource::Single(raw) => classify_file_command(&raw)
                .and_then(|command| command.parse_header(self.payload_limit)),
        };
        let outcome = match cmd {
            None => ItermOffloadOutcome::None,
            Some(cmd) if !cmd.inline => ItermOffloadOutcome::Download(crate::ItermDownload {
                suggested_name: cmd.name,
                bytes: cmd.payload,
            }),
            Some(cmd) => match image41::decode_image_bounded(&cmd.payload, self.decoded_limit) {
                Some(image) => ItermOffloadOutcome::Inline(cmd, image),
                None => ItermOffloadOutcome::None,
            },
        };
        CompletedItermOffload {
            revision: self.revision,
            outcome,
        }
    }
}

pub(crate) fn handle_iterm_graphics(
    rest: &[u8],
    access: &mut TerminalAccess<'_, '_>,
    _effects: &mut crate::TerminalEffects,
) -> PendingApplication {
    let Some(command) = classify_file_command(rest) else {
        return PendingApplication::None;
    };
    let pane = access.pane();
    let limits = pane.protocol.limits;
    let payload_limit = limits.inline_graphics_payload_bytes;
    let decoded_limit = limits.inline_graphics_decoded_bytes;
    let images = &mut pane.images;
    let (source, revision) = match command {
        FileCommand::Part(chunk) => {
            append_iterm_part(access, chunk);
            return PendingApplication::None;
        }
        FileCommand::End => {
            let completed = std::mem::take(&mut images.iterm_chunked);
            images.iterm_upload.update(false);
            let revision = ItermRevision::Multipart(images.iterm_upload.revision);
            (ItermOffloadSource::Multipart(completed), revision)
        }
        FileCommand::MultipartStart(_) => {
            if let Some(header) = command.parse_header(payload_limit) {
                images.iterm_chunked.begin(header);
                images.iterm_upload.update(true);
            } else {
                images.cancel_iterm_upload();
            }
            return PendingApplication::None;
        }
        FileCommand::File(_) => {
            let copied = if rest.len() > crate::processing::PARSE_SLICE {
                let Some(copied) =
                    access.unlocked_unchanged(|pane| pane.images.reset_revision, || rest.to_vec())
                else {
                    return PendingApplication::None;
                };
                copied
            } else {
                rest.to_vec()
            };
            let revision = ItermRevision::Reset(access.pane().images.reset_revision);
            (ItermOffloadSource::Single(copied), revision)
        }
    };
    PendingApplication::Offload(Box::new(OffloadJob::ItermGraphics(ItermOffload {
        source,
        payload_limit,
        decoded_limit,
        revision,
    })))
}

pub(crate) fn complete_iterm_graphics(
    access: &mut TerminalAccess<'_, '_>,
    completed: CompletedItermOffload,
    effects: &mut crate::TerminalEffects,
) {
    if !completed.revision.is_current(&access.pane().images) {
        return;
    }
    match completed.outcome {
        ItermOffloadOutcome::None => {}
        ItermOffloadOutcome::Download(download) => {
            effects.offer_download(download);
        }
        ItermOffloadOutcome::Inline(cmd, image) => {
            let (pane, views) = access.parts();
            let mut reading_positions = crate::snapshot_dirty::ReadingAnchors::capture(pane, views);
            place_iterm_image(
                cmd,
                image,
                &mut pane.active,
                &pane.viewport,
                &mut pane.images.next_image_id,
                pane.metrics.cell_height,
                pane.metrics.cell_width,
                pane.protocol.limits.inline_graphics_decoded_bytes,
            );
            reading_positions.restore(pane, views);
        }
    }
}

fn append_iterm_part(
    access: &mut TerminalAccess<'_, '_>,
    chunk: &[u8],
) {
    let terminal = access.pane();
    let limit = terminal.protocol.limits.inline_graphics_payload_bytes;
    let images = &mut terminal.images;
    let Some(buffered) = images.iterm_chunked.pending_payload_len() else {
        // If another append is out of the terminal, dropping this part
        // also invalidates that append. Never publish a file with a gap.
        if images.iterm_upload.deadline.is_some() {
            images.cancel_iterm_upload();
        }
        return;
    };
    let total = buffered.saturating_add(chunk.len());
    if total > limit {
        images.cancel_iterm_upload();
        return;
    }
    images.iterm_upload.update(true);
    if !append_needs_unlocked_copy(
        chunk.len(),
        buffered,
        images.iterm_chunked.pending_payload_capacity(),
    ) {
        images.iterm_chunked.push(chunk, limit);
        return;
    }
    append_iterm_chunk_unlocked(access, chunk, total, limit);
}

fn place_iterm_image(
    cmd: image41::iterm::ItermCommand,
    image: image41::DecodedImage,
    screen: &mut Screen,
    viewport: &Viewport,
    next_image_id: &mut u64,
    cell_height: u32,
    cell_width: u32,
    inline_limit: usize,
) {
    let row = screen::active_row_index(screen, viewport);
    let col = crate::screen::visible_cursor_column(screen, viewport);
    let columns = crate::screen::current_row_display_cols(screen, viewport);
    let remaining = columns.saturating_sub(col);
    use image41::iterm::Dimension;
    let available_width = if matches!(cmd.width, Dimension::Pixels(_)) {
        Dimension::Pixels(remaining.saturating_mul(cell_width))
    } else {
        Dimension::Cells(remaining)
    };
    let geometry = super::layout::ItermPlacementGeometry {
        width: cmd.width,
        height: cmd.height,
        viewport_size: (viewport.cols, viewport.rows),
        available_width,
        preserve_aspect: cmd.preserve_aspect_ratio,
    };
    let Some(layout) = geometry.layout((image.width, image.height), (cell_width, cell_height))
    else {
        return;
    };
    let Some((image, placement_charge)) = crate::screen::placement::retain_inline_replacement(
        screen,
        image,
        inline_limit,
        (row, col),
        layout.rows as usize,
        cell_height,
    ) else {
        return;
    };

    let id = *next_image_id;
    *next_image_id += 1;

    screen.images.insert(
        id,
        PlacedImage {
            placement_charge,
            kind: crate::screen::placement::PlacementKind::Iterm(
                image,
                super::layout::ItermPlacementState::new(geometry, cell_height),
            ),
            name: cmd
                .name
                .as_deref()
                .map(|name| crate::osc::bounded_metadata(name, 1024).into()),
            id,
            relative_to: None,
            row,
            col,
            display_width: layout.width,
            display_height: layout.height,
            cell_x_offset: layout.x,
            cell_y_offset: layout.y,
            z_index: 0,
            placed_at: Instant::now(),
        },
    );

    if !cmd.do_not_move_cursor {
        crate::screen::placement::advance_cursor_after_inline_image(
            screen,
            viewport,
            layout.rows - 1,
        );
        screen.last_char = None;
        screen.cursor.col =
            (col + layout.cols).min(crate::screen::current_row_display_cols(screen, viewport));
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;

    use crate::TerminalLimits;
    use crate::graphics::tests::visible_images;
    use crate::settings;
    use crate::test_support::TestTerm;

    #[test]
    fn iterm_downloads_offer_bytes_without_displaying_them() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]1337;File=name=YS50eHQ=;size=999:YQ==\x07");
        term.process(b"\x1b]1337;MultipartFile=name=Yi50eHQ=;inline=0\x1b\\");
        term.process(b"\x1b]1337;FilePart=Y\x1b\\\x1b]1337;FilePart=mM=\x1b\\");
        assert_eq!(term.effects.iterm_downloads.len(), 1);
        term.process(b"\x1b]1337;FileEnd\x1b\\");

        let downloads = &term.effects.iterm_downloads;
        assert_eq!(downloads.len(), 2);
        assert_eq!(downloads[0].suggested_name.as_deref(), Some("a.txt"));
        assert_eq!(downloads[0].bytes, b"a");
        assert_eq!(downloads[1].suggested_name.as_deref(), Some("b.txt"));
        assert_eq!(downloads[1].bytes, b"bc");
        assert!(visible_images(&term).is_empty());
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn iterm_download_batches_keep_the_first_four_and_count_overflow() {
        let downloads = [
            "\x1b]1337;File=name=YQ==:YQ==\x07",
            "\x1b]1337;File=name=Yg==:Yg==\x07",
            "\x1b]1337;File=name=Yw==:Yw==\x07",
            "\x1b]1337;File=name=ZA==:ZA==\x07",
            "\x1b]1337;File=name=ZQ==:ZQ==\x07",
        ];
        for split in [0, 3] {
            let mut term = TestTerm::new_80x24();
            term.process(downloads[..split].concat().as_bytes());
            term.process(downloads[split..].concat().as_bytes());
            let offers = &term.effects.iterm_downloads;
            let names: Vec<_> = offers
                .iter()
                .map(|offer| offer.suggested_name.as_deref().unwrap())
                .collect();
            assert_eq!(names, ["a", "b", "c", "d"]);
            assert_eq!(term.effects.dropped_iterm_downloads, 1);
        }
    }

    #[test]
    fn iterm_does_not_offer_invalid_or_partial_downloads() {
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                inline_graphics_payload_bytes: 4,
                ..TerminalLimits::default()
            },
        );
        term.process(b"\x1b]1337;File=:%%%%\x07\x1b]1337;File=:YWJjZA==\x07");
        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07");
        term.process(b"\x1b]1337;FilePart=x\x07\x1b]1337;FileEnd\x07");
        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07");
        term.process(b"\x1b]1337;FilePart=Yg==\x18\x1b]1337;FileEnd\x07");
        assert!(term.effects.iterm_downloads.is_empty());
        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=Y\x07");
        term.process(b"\x1b]1337;FilePart=w==\x07\x1b]1337;FileEnd\x07");
        assert_eq!(term.effects.iterm_downloads.len(), 1);
        assert_eq!(term.effects.iterm_downloads.pop().unwrap().bytes, b"c");

        term.process(b"\x1b]1337;MultipartFile=\x07\x1b]1337;FilePart=YQ==\x07");
        term.process(b"\x1bc\x1b]1337;FileEnd\x07");
        assert!(term.effects.iterm_downloads.is_empty());

        term.process(b"\x1b]1337;File=:\x07");
        assert_eq!(term.effects.iterm_downloads.len(), 1);
        assert!(term.effects.iterm_downloads[0].bytes.is_empty());
    }

    #[test]
    fn iterm_discards_over_budget_multipart_and_accepts_a_new_transfer() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        let mut term = TestTerm::new_80x24();
        settings::set_terminal_limits(
            &mut term.inner.pane.protocol,
            TerminalLimits {
                inline_graphics_payload_bytes: PNG.len(),
                inline_graphics_decoded_bytes: crate::screen::placement::PlacementCharge::BYTES + 4,
                ..TerminalLimits::default()
            },
        );
        let (first, last) = PNG.split_at(37);
        let parts = format!("\x1b]1337;FilePart={first}\x07\x1b]1337;FilePart={last}\x07");
        let start = b"\x1b]1337;MultipartFile=inline=1;name=cGljdHVyZS5wbmc=\x07";
        let finish = b"\x1b]1337;FileEnd\x07";

        term.process(start);
        term.process(parts.as_bytes());
        term.process(b"\x1b]1337;FilePart= \x07");
        term.process(finish);
        assert!(visible_images(&term).is_empty());

        term.process(format!("\x1b]1337;File=inline=1;height=50000px:{PNG}\x07").as_bytes());
        assert!(visible_images(&term).is_empty());
        assert_eq!(term.pane.active.cursor.row, 0);

        term.process(start);
        term.process(parts.as_bytes());
        term.process(finish);
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name.as_deref(), Some("picture.png"));
    }

    #[test]
    fn iterm_animation_is_omitted_when_centered_below_the_viewport() {
        use std::sync::Arc;
        use std::time::Duration;

        let mut term = TestTerm::new(10, 5, 0, 16, 8);
        term.process(b"\x1b[5;1H");
        let cmd = image41::iterm::parse_file(
            b"File=inline=1;width=1;height=5;doNotMoveCursor=1:AAAA",
            usize::MAX,
        )
        .unwrap();
        let delay = Duration::from_secs(1);
        let image = image41::DecodedImage {
            width: 1,
            height: 1,
            frames: Arc::from([
                image41::Frame {
                    pixels: vec![255, 0, 0, 255],
                    delay,
                },
                image41::Frame {
                    pixels: vec![0, 255, 0, 255],
                    delay,
                },
            ]),
            play_count: None,
        };
        let terminal = &mut term.inner;
        super::place_iterm_image(
            cmd,
            image,
            &mut terminal.pane.active,
            &terminal.pane.viewport,
            &mut terminal.pane.images.next_image_id,
            terminal.pane.metrics.cell_height,
            terminal.pane.metrics.cell_width,
            terminal.pane.protocol.limits.inline_graphics_decoded_bytes,
        );
        assert!(visible_images(&term).is_empty());
        assert!(
            crate::view::visible_image_sources_at_pitch(
                term.active(),
                term.viewport(),
                term.viewport_offset(),
                term.cell_height(),
                term.cell_width(),
                8.0,
                term.kitty_images(),
                term.palette(),
                utils41::Instant::now(),
            )
            .next()
            .is_none()
        );

        term.process(b"\n\n");
        let images = visible_images(&term);
        assert_eq!(images.len(), 1);
        assert!(images[0].next_frame_in.is_some());
    }

    #[test]
    fn iterm_automatic_width_fits_remaining_columns_before_enforcing_placement_limits() {
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 5000, 1);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[255; 5000 * 4]).unwrap();
        }
        let payload = BASE64.encode(&png);
        for height in ["auto", "32px"] {
            let mut term = TestTerm::new(10, 4, 0, 16, 1);
            term.process(b"\x1b[1;9H");
            term.process(
                format!("\x1b]1337;File=inline=1;doNotMoveCursor=1;height={height}:{payload}\x07")
                    .as_bytes(),
            );
            let images = visible_images(&term);
            assert_eq!(images.len(), 1, "height={height}");
            let image = &images[0];
            assert_eq!(image.screen_col, 8);
            assert_eq!((image.display_width, image.display_height), (2, 1));
        }
    }

    #[test]
    fn iterm_cells_refit_on_cell_metric_changes_without_scaling_pixel_dimensions() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        let mut term = TestTerm::new(10, 8, 0, 16, 8);
        for (col, width, height) in [
            (1, "2", "3"),
            (4, "2", "23px"),
            (8, "9px", "19px"),
            (10, "8px", "2"),
        ] {
            term.process(
                format!(
                    "\x1b[1;{col}H\x1b]1337;File=inline=1;doNotMoveCursor=1;preserveAspectRatio=0;\
                     width={width};height={height}:{PNG}\x07"
                )
                .as_bytes(),
            );
        }
        let cursor = term.cursor();
        let images = visible_images(&term);
        for (image, size) in images.iter().zip([(16, 48), (16, 23), (9, 19), (8, 32)]) {
            assert_eq!((image.display_width, image.display_height), size);
        }
        assert_eq!(images.len(), 4);
        term.set_cell_dimensions(6, 24);
        let zoomed = visible_images(&term);
        assert_eq!(zoomed.len(), 4);
        for ((old, new), size) in
            images
                .iter()
                .zip(zoomed)
                .zip([(12, 72), (12, 23), (9, 19), (8, 48)])
        {
            assert_eq!((new.display_width, new.display_height), size);
            assert_eq!(old.id, new.id);
            assert_eq!(old.source_bounds(), new.source_bounds());
            assert_eq!(old.screen_col, new.screen_col);
        }
        assert_eq!(term.cursor(), cursor);
    }

    #[test]
    fn iterm_percent_dimensions_refit_on_cell_metric_changes() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        for (width, height, initial, resized) in [
            ("50%", "auto", (40, 40), (30, 30)),
            ("50%", "3", (40, 40), (30, 30)),
            ("auto", "25%", (32, 32), (48, 48)),
        ] {
            let mut term = TestTerm::new(10, 8, 0, 16, 8);
            term.process(
                format!(
                    "\x1b]1337;File=inline=1;doNotMoveCursor=1;width={width};height={height}:\
                     {PNG}\x07"
                )
                .as_bytes(),
            );
            let original = visible_images(&term).pop().unwrap();
            assert_eq!((original.display_width, original.display_height), initial);
            term.set_cell_dimensions(6, 24);
            let image = visible_images(&term).pop().unwrap();
            assert_eq!((image.display_width, image.display_height), resized);
            assert_eq!(image.id, original.id);
        }
    }

    #[test]
    fn iterm_cell_resize_preserves_the_fraction_of_source_already_cropped() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        let mut term = TestTerm::new(10, 4, 0, 16, 8);
        term.process(format!("\x1b]1337;File=inline=1;width=40px;height=3:{PNG}\x07").as_bytes());
        let original = visible_images(&term).pop().unwrap();
        assert_eq!(original.cell_y_offset, 4);
        term.process(b"\x1b[4;1H\n");
        let trimmed = visible_images(&term).pop().unwrap();
        assert_eq!((trimmed.display_height, trimmed.clipped_top_px), (28, 12));
        term.set_cell_dimensions(12, 10);
        let zoomed = visible_images(&term).pop().unwrap();
        assert_eq!(zoomed.id, original.id);
        assert_eq!(zoomed.cell_y_offset, 0);
        assert_eq!(
            (
                zoomed.display_width,
                zoomed.display_height,
                zoomed.clipped_top_px
            ),
            (30, 21, 9)
        );
        assert_eq!(zoomed.source_bounds(), original.source_bounds());
    }

    #[test]
    fn iterm_keeps_its_visible_rows_and_scale_after_the_anchor_is_recycled() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        for history in [0, 1] {
            let mut term = TestTerm::new(10, 4, history, 16, 8);
            term.process(
                format!("\x1b]1337;File=inline=1;width=23px;height=47px:{PNG}\x07").as_bytes(),
            );
            assert_eq!(term.cursor(), (2, 3));
            let original = visible_images(&term).pop().unwrap();
            assert_eq!(original.cell_y_offset, 12);
            assert_eq!((original.display_width, original.display_height), (23, 23));

            term.process(b"\x1b[4;1H");
            if history != 0 {
                term.process(b"\n");
                let image = visible_images(&term).pop().unwrap();
                assert_eq!(image.screen_row, -1);
                assert_eq!(image.clipped_top_px, 0);
            }
            for clipped in [4, 20] {
                term.process(b"\n");
                if history != 0 {
                    assert_eq!(visible_images(&term).len(), usize::from(clipped == 4));
                    term.scroll_viewport_up(1);
                }
                let images = visible_images(&term);
                assert_eq!(images.len(), 1);
                let image = &images[0];
                assert_eq!(image.id, original.id);
                assert_eq!(image.screen_row, 0);
                assert_eq!(image.cell_y_offset, 0);
                assert_eq!(image.clipped_top_px, clipped);
                assert_eq!(image.display_height + clipped, original.display_height);
                assert_eq!(image.display_width, original.display_width);
                assert_eq!(image.source_bounds(), original.source_bounds());
                if history != 0 {
                    term.scroll_viewport_down(1);
                }
            }
            term.process(b"\n");
            assert!(term.pane.active.images.is_empty());
        }
    }

    #[test]
    fn iterm_full_erase_clips_inline_images_at_the_scrollback_boundary() {
        const PNG: &str = concat!(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/",
            "iZk9HQAAAABJRU5ErkJggg==",
        );
        for height in ["47px", "3"] {
            let input =
                format!("\x1b]1337;File=inline=1;width=23px;height={height}:{PNG}\x07\x1b[4;1H\n");
            let mut term = TestTerm::new(10, 4, 1, 16, 8);
            term.process(input.as_bytes());
            let original = visible_images(&term).pop().unwrap();
            assert_eq!(original.screen_row, -1);

            term.process(b"\x1b[2J");
            assert!(visible_images(&term).is_empty());
            assert_eq!(term.scroll_viewport_up(1), 1);
            let retained = visible_images(&term).pop().unwrap();
            assert_eq!(retained.id, original.id);
            assert_eq!(retained.screen_row, 0);
            assert_eq!(retained.clip_bottom_row, Some(1));
            assert_eq!(retained.display_width, original.display_width);
            assert_eq!(retained.display_height, original.display_height);
            assert_eq!(retained.cell_y_offset, original.cell_y_offset);
            assert_eq!(retained.source_bounds(), original.source_bounds());
            assert_eq!(retained.cell_fit.is_some(), height == "3");
            assert_eq!(term.scroll_viewport_down(1), 1);

            term.process(b"\x1b[3J");
            assert!(visible_images(&term).is_empty());
            assert!(term.pane.active.images.is_empty());

            for erase in [b"\x1b[H\x1b[2J\x1b[3J", b"\x1b[H\x1b[0J\x1b[3J"] {
                let mut term = TestTerm::new(10, 4, 1, 16, 8);
                term.process(input.as_bytes());
                term.process(erase);
                assert!(visible_images(&term).is_empty());
                assert!(term.pane.active.images.is_empty());
            }
        }
    }
}
