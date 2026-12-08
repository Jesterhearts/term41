use renderer41::frame_state::blink_phase_off;
use renderer41::frame_state::duration_until_next_phase;

use super::super::*;

pub(in crate::renderer::r#impl) fn cursor_blink_phase(
    frame_time: Instant,
    elapsed: Duration,
) -> (bool, Instant) {
    let off = blink_phase_off(elapsed, CURSOR_BLINK_HALF_PERIOD);
    let deadline = frame_time + duration_until_next_phase(elapsed, CURSOR_BLINK_HALF_PERIOD);
    (off, deadline)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_redraws_keep_the_same_cursor_blink_deadline() {
        let started = Instant::now();
        let first_deadline = started + Duration::from_millis(500);

        for elapsed in [100, 300, 499] {
            let elapsed = Duration::from_millis(elapsed);
            assert_eq!(
                cursor_blink_phase(started + elapsed, elapsed),
                (false, first_deadline)
            );
        }

        assert_eq!(
            cursor_blink_phase(first_deadline, Duration::from_millis(500)),
            (true, started + Duration::from_secs(1))
        );
    }
}
