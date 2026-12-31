use image41::kitty::KittyPacket;

use crate::PaneCore;
use crate::processing::PARSE_SLICE;
use crate::processing::TerminalAccess;

pub(super) fn append_needs_blocking_scope(
    chunk: usize,
    buffered: usize,
    capacity: usize,
) -> bool {
    chunk > PARSE_SLICE || (buffered.saturating_add(chunk) > capacity && buffered > PARSE_SLICE)
}

fn append_chunk_blocking<S, T, R>(
    access: &mut TerminalAccess<'_>,
    take: impl FnOnce(&mut PaneCore) -> S,
    work: impl FnOnce(&mut S) -> T,
    restore: impl FnOnce(&mut PaneCore, S, T) -> R,
) -> R {
    let mut state = take(access.pane());
    let output = access.run_blocking_inline(|| work(&mut state));
    restore(access.pane(), state, output)
}

pub(super) fn append_kitty_chunk_blocking(
    access: &mut TerminalAccess<'_>,
    packet: KittyPacket,
    payload: &[u8],
    limit: usize,
) -> Option<KittyPacket> {
    append_chunk_blocking(
        access,
        |pane| std::mem::take(&mut pane.images.kitty_chunked),
        |chunks| chunks.feed_slice(packet, payload, limit).ok(),
        |pane, chunks, completed| {
            let completed = completed?;
            pane.images.kitty_chunked = chunks;
            completed
        },
    )
}

pub(super) fn append_iterm_chunk_blocking(
    access: &mut TerminalAccess<'_>,
    chunk: &[u8],
    limit: usize,
) {
    append_chunk_blocking(
        access,
        |pane| std::mem::take(&mut pane.images.iterm_chunked),
        |chunks| chunks.push(chunk, limit),
        |pane, chunks, ()| {
            pane.images.iterm_chunked = chunks;
        },
    );
}
