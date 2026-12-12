use super::super::*;

/// Resolve "is the cursor visible right now and what does it look like"
/// once per frame. Hidden cases - scrolled away from live or in the
/// blink-off phase - collapse to [`CursorRenderState::Hidden`] so the
/// per-cell loops don't have to know the rules.
/// Compute the cursor render state from the snapshot.
pub(in crate::renderer::r#impl) fn cursor_state_from_snapshot(
    snap: &TermSnapshot,
    editor: Option<&commands41::CommandLineView>,
    blink_off: bool,
) -> CursorRenderState {
    let Some((row, col)) = snap.cursor else {
        return CursorRenderState::Hidden;
    };
    let style = snap.cursor_style;
    if style.blink && blink_off {
        return CursorRenderState::Hidden;
    }
    CursorRenderState::Visible {
        row,
        col,
        shape: command_cursor_shape(style.shape, editor),
    }
}
