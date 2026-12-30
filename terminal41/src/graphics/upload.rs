use image41::kitty::KittyPacket;
use image41::kitty::KittyReply;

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

// Copy outside the terminal lock. The live revision and limit can change
// while the accumulator is out of the terminal.
pub(super) fn append_kitty_chunk_unlocked(
    access: &mut TerminalAccess<'_, '_>,
    packet: KittyPacket,
    payload: &[u8],
    total: usize,
    limit: usize,
    revision: u64,
) -> UploadAppendOutcome {
    let mut chunks = std::mem::take(&mut access.pane().images.kitty_chunked);
    let Ok(completed) = access.without_lock(|| chunks.feed_slice(packet, payload, limit)) else {
        return UploadAppendOutcome::Discarded;
    };
    let terminal = access.pane();
    let images = &mut terminal.images;
    if images.kitty_upload.revision != revision {
        return UploadAppendOutcome::Discarded;
    }
    if total > terminal.protocol.limits.kitty_graphics_payload_bytes {
        images.cancel_kitty_upload();
        return completed
            .or(chunks.cmd)
            .map_or(UploadAppendOutcome::Discarded, |packet| {
                UploadAppendOutcome::Rejected(packet.reply)
            });
    }
    images.kitty_chunked = chunks;
    UploadAppendOutcome::Complete(completed)
}

pub(super) fn append_iterm_chunk_unlocked(
    access: &mut TerminalAccess<'_, '_>,
    chunk: &[u8],
    total: usize,
    limit: usize,
    revision: u64,
) {
    let mut chunks = std::mem::take(&mut access.pane().images.iterm_chunked);
    access.without_lock(|| chunks.push(chunk, limit));
    let terminal = access.pane();
    let images = &mut terminal.images;
    if images.iterm_upload.revision != revision {
        return;
    }
    if total > terminal.protocol.limits.inline_graphics_payload_bytes {
        images.cancel_iterm_upload();
        return;
    }
    images.iterm_chunked = chunks;
}
