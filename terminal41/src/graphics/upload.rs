use image41::kitty::KittyPacket;
use image41::kitty::KittyReply;

use crate::PaneCore;
use crate::processing::PARSE_SLICE;
use crate::processing::TerminalAccess;

pub(super) fn append_needs_unlocked_copy(
    chunk: usize,
    buffered: usize,
    capacity: usize,
) -> bool {
    chunk > PARSE_SLICE || (buffered.saturating_add(chunk) > capacity && buffered > PARSE_SLICE)
}

pub(super) enum UploadAppendOutcome {
    Complete(Option<KittyPacket>),
    Rejected(KittyReply),
    Discarded,
}

fn append_chunk_unlocked<S, T, R>(
    access: &mut TerminalAccess<'_, '_>,
    revision_of: impl Fn(&PaneCore) -> u64,
    take: impl FnOnce(&mut PaneCore) -> S,
    work: impl FnOnce(&mut S) -> T,
    restore: impl FnOnce(&mut PaneCore, S, T) -> R,
) -> Option<R> {
    let mut state = take(access.pane());
    let output = access.without_lock_unchanged(revision_of, || work(&mut state))?;
    Some(restore(access.pane(), state, output))
}

// Copy outside the terminal lock. The live revision and limit can change
// while the accumulator is out of the terminal.
pub(super) fn append_kitty_chunk_unlocked(
    access: &mut TerminalAccess<'_, '_>,
    packet: KittyPacket,
    payload: &[u8],
    total: usize,
    limit: usize,
) -> UploadAppendOutcome {
    append_chunk_unlocked(
        access,
        |pane| pane.images.kitty_upload.revision,
        |pane| std::mem::take(&mut pane.images.kitty_chunked),
        |chunks| chunks.feed_slice(packet, payload, limit).ok(),
        |pane, chunks, completed| {
            let Some(completed) = completed else {
                return UploadAppendOutcome::Discarded;
            };
            if total > pane.protocol.limits.kitty_graphics_payload_bytes {
                pane.images.cancel_kitty_upload();
                return completed
                    .or(chunks.cmd)
                    .map_or(UploadAppendOutcome::Discarded, |packet| {
                        UploadAppendOutcome::Rejected(packet.reply)
                    });
            }
            pane.images.kitty_chunked = chunks;
            UploadAppendOutcome::Complete(completed)
        },
    )
    .unwrap_or(UploadAppendOutcome::Discarded)
}

pub(super) fn append_iterm_chunk_unlocked(
    access: &mut TerminalAccess<'_, '_>,
    chunk: &[u8],
    total: usize,
    limit: usize,
) {
    let _ = append_chunk_unlocked(
        access,
        |pane| pane.images.iterm_upload.revision,
        |pane| std::mem::take(&mut pane.images.iterm_chunked),
        |chunks| chunks.push(chunk, limit),
        |pane, chunks, ()| {
            if total > pane.protocol.limits.inline_graphics_payload_bytes {
                pane.images.cancel_iterm_upload();
                return;
            }
            pane.images.iterm_chunked = chunks;
        },
    );
}
