//! Helpers for terminal-originated reports sent back to the foreground
//! program.

#![allow(clippy::too_many_arguments)]

use utils41::Instant;
use vte_mode41::C1Mode;

use crate::MouseButton;
use crate::MouseEncoding;
use crate::MouseEventKind;
use crate::MouseModifiers;
use crate::MouseTracking;
use crate::SYNCHRONIZED_UPDATE_TIMEOUT;
use crate::conformance;
use crate::io::mouse::encode_mouse_event;
use crate::io::mouse::should_report;

/// Whether synchronized-output mode is still within its safety deadline.
pub fn synchronized_update_active(since: Option<Instant>) -> bool {
    since.is_some_and(|start| synchronized_update_active_at(start, Instant::now()))
}

pub(crate) fn synchronized_update_active_at(
    start: Instant,
    now: Instant,
) -> bool {
    now.saturating_duration_since(start) < SYNCHRONIZED_UPDATE_TIMEOUT
}

/// Emit a focus-in/focus-out report when focus reporting is enabled.
pub fn report_focus_change(
    host_bytes: &mut Vec<u8>,
    c1_mode: C1Mode,
    focus_reporting: bool,
    focused: bool,
) {
    if !focus_reporting {
        return;
    }
    conformance::write_csi(
        host_bytes,
        c1_mode,
        format_args!("{}", if focused { 'I' } else { 'O' }),
    );
}

/// Whether any mouse tracking mode is active.
pub fn mouse_tracking_enabled(mouse_tracking: MouseTracking) -> bool {
    !matches!(mouse_tracking, MouseTracking::Off)
}

/// Encode and append a mouse report if the current tracking mode wants it.
///
/// Returns `true` when a report was emitted.
pub fn mouse_report(
    host_bytes: &mut Vec<u8>,
    c1_mode: C1Mode,
    mouse_tracking: MouseTracking,
    mouse_encoding: MouseEncoding,
    kind: MouseEventKind,
    button: MouseButton,
    col: u32,
    row: u32,
    pixel_x: u32,
    pixel_y: u32,
    mods: MouseModifiers,
) -> bool {
    mouse_report_with_origin(
        host_bytes,
        c1_mode,
        mouse_tracking,
        mouse_encoding,
        config41::SgrPixelOrigin::OneBased,
        crate::HostMouse {
            kind,
            button,
            col,
            row,
            pixel_x,
            pixel_y,
            mods,
        },
    )
}

pub fn mouse_report_with_origin(
    host_bytes: &mut Vec<u8>,
    c1_mode: C1Mode,
    mouse_tracking: MouseTracking,
    mouse_encoding: MouseEncoding,
    origin: config41::SgrPixelOrigin,
    mouse: crate::HostMouse,
) -> bool {
    let crate::HostMouse {
        kind,
        button,
        col,
        row,
        pixel_x,
        pixel_y,
        mods,
    } = mouse;
    if !should_report(mouse_tracking, kind, button) {
        return false;
    }
    let (x, y) = match mouse_encoding {
        MouseEncoding::SgrPixels if origin == config41::SgrPixelOrigin::ZeroBased => {
            (pixel_x, pixel_y)
        }
        MouseEncoding::SgrPixels => (pixel_x.saturating_add(1), pixel_y.saturating_add(1)),
        _ => (col.saturating_add(1), row.saturating_add(1)),
    };
    let mods = if mouse_tracking == MouseTracking::X10 {
        MouseModifiers::default()
    } else {
        mods
    };
    encode_mouse_event(
        c1_mode,
        mouse_encoding,
        kind,
        button,
        x,
        y,
        mods,
        host_bytes,
    );
    true
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use utils41::Instant;

    use super::*;
    use crate::HostInput;
    use crate::HostMouse;
    use crate::apply_host_input;
    use crate::test_support::TestTerm;

    #[test]
    fn shift_escape_requires_modifier_tracking_and_accepts_only_zero_or_one() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[>1s");
        assert!(!term.pane.modes.reports_shift_mouse());
        term.process(b"\x1b[?9h");
        assert!(!term.pane.modes.reports_shift_mouse());
        term.process(b"\x1b[?1000h");
        assert!(term.pane.modes.reports_shift_mouse());
        term.process(b"\x1b[>2s\x1b[>3s\x1b[>0;1s\x1b[>0:1s");
        assert!(term.pane.modes.reports_shift_mouse());
        term.process(b"\x1b[>0s");
        assert!(!term.pane.modes.reports_shift_mouse());
        term.process(b"\x1b[>1s\x1b[>s");
        assert!(!term.pane.modes.reports_shift_mouse());
        for reset in [b"\x1b[!p".as_slice(), b"\x1bc"] {
            term.process(b"\x1b[>1s");
            assert!(term.pane.modes.reports_shift_mouse());
            term.process(reset);
            term.process(b"\x1b[?1003h");
            assert!(!term.pane.modes.reports_shift_mouse());
        }
    }

    #[test]
    fn disabling_shift_escape_revokes_capture_and_survives_reset() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1000h\x1b[>1s");
        let config = config41::Config {
            allow_shift_escape: false,
            ..Default::default()
        };
        term.apply_settings((&config).into());
        assert!(!term.pane.modes.reports_shift_mouse());
        term.process(b"\x1bc\x1b[?1000h\x1b[>1s");
        assert!(!term.pane.modes.reports_shift_mouse());
        term.apply_settings((&config41::Config::default()).into());
        assert!(!term.pane.modes.reports_shift_mouse());
        term.process(b"\x1b[>1s");
        assert!(term.pane.modes.reports_shift_mouse());
    }

    #[test]
    fn decset_1006_switches_to_sgr_encoding() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?1006h");
        assert_eq!(term.pane.modes.mouse_encoding, MouseEncoding::Sgr);
        term.process(b"\x1b[?1006l");
        assert_eq!(term.pane.modes.mouse_encoding, MouseEncoding::Default);
    }

    #[test]
    fn alternate_scroll_reports_and_restores_independently_of_mouse_modes() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1007$p\x1b[?1007;1000;1006h\x1b[?1007$p\x1b[?1007s");
        assert_eq!(term.take_pending_output(), b"\x1b[?1007;1$y\x1b[?1007;1$y");
        term.process(b"\x1b[?1007l\x1b[?1007$p\x1b[?1007r\x1b[?1049h\x1b[?1007$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?1007;2$y\x1b[?1007;1$y");
        assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::Normal);
        assert_eq!(term.pane.modes.mouse_encoding, MouseEncoding::Sgr);
        term.process(b"\x1b[!p\x1b[?1007$p\x1bc\x1b[?1007$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?1007;1$y\x1b[?1007;1$y");
        assert!(!term.on_alt_screen());
    }

    #[test]
    fn decset_1016_switches_to_sgr_pixels_encoding() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?1016h");
        assert_eq!(term.pane.modes.mouse_encoding, MouseEncoding::SgrPixels);
        term.process(b"\x1b[?1016l");
        assert_eq!(term.pane.modes.mouse_encoding, MouseEncoding::Default);
    }

    #[test]
    fn decset_1002_enables_button_event_tracking() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?1002h");
        assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::ButtonEvent);
        term.process(b"\x1b[?1002l");
        assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::Off);
    }

    #[test]
    fn tracking_mode_is_replaced_not_layered() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?1000h");
        term.process(b"\x1b[?1003h");
        assert_eq!(term.pane.modes.mouse_tracking, MouseTracking::AnyEvent);
    }

    #[test]
    fn resetting_inactive_mouse_encoding_preserves_pixel_reports() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1000h\x1b[?1006h\x1b[?1016h\x1b[?1006l\x1b[?1006$p\x1b[?1016$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?1006;2$y\x1b[?1016;1$y");

        let press = HostInput::Mouse(HostMouse {
            kind: MouseEventKind::Press,
            button: MouseButton::Left,
            col: 4,
            row: 9,
            pixel_x: 39,
            pixel_y: 79,
            mods: MouseModifiers::default(),
        });
        let effects = apply_host_input(&mut term.inner, press);
        assert_eq!(effects.host_bytes, b"\x1b[<0;40;80M");

        term.process(b"\x1b[?1006h\x1b[?1016h\x1b[?1016l\x1b[?1006$p\x1b[?1016$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?1006;2$y\x1b[?1016;2$y");
        let effects = apply_host_input(&mut term.inner, press);
        assert_eq!(effects.host_bytes, b"\x1b[M %*");
    }

    #[test]
    fn resetting_inactive_mouse_tracking_preserves_unbuttoned_motion_reports() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?1006h\x1b[?1000h\x1b[?1003h\x1b[?1000l\x1b[?1000$p\x1b[?1003$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?1000;2$y\x1b[?1003;1$y");
        assert!(term.mouse_report(
            MouseEventKind::Motion,
            MouseButton::None,
            4,
            9,
            MouseModifiers::default(),
        ));
        assert_eq!(term.take_pending_output(), b"\x1b[<35;5;10M");

        term.process(b"\x1b[?1000h\x1b[?1003h\x1b[?1003l\x1b[?1000$p\x1b[?1003$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?1000;2$y\x1b[?1003;2$y");
        assert!(!term.mouse_report(
            MouseEventKind::Press,
            MouseButton::Left,
            4,
            9,
            MouseModifiers::default(),
        ));
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn mouse_report_emits_into_pending_output() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?1000h\x1b[?1006h");
        let emitted = term.mouse_report(
            MouseEventKind::Press,
            MouseButton::Left,
            4,
            9,
            MouseModifiers::default(),
        );
        assert!(emitted);
        assert_eq!(term.take_pending_output(), b"\x1b[<0;5;10M");
    }

    #[test]
    fn x10_mouse_reports_omit_modifiers() {
        let mut term = TestTerm::new_80x24();
        let mods = MouseModifiers {
            shift: true,
            alt: true,
            ctrl: true,
        };
        let mut report_press = |mode: &[u8]| {
            term.process(mode);
            assert!(term.mouse_report(MouseEventKind::Press, MouseButton::Right, 4, 9, mods));
            term.take_pending_output()
        };

        assert_eq!(report_press(b"\x1b[?9h"), b"\x1b[M\"%*");
        assert_eq!(report_press(b"\x1b[?1006h"), b"\x1b[<2;5;10M");
        assert_eq!(report_press(b"\x1b[?1000h"), b"\x1b[<30;5;10M");
    }

    #[test]
    fn mouse_report_uses_8bit_csi_after_s8c1t() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?1000h\x1b[?1006h\x1b G");
        let emitted = term.mouse_report(
            MouseEventKind::Press,
            MouseButton::Left,
            4,
            9,
            MouseModifiers::default(),
        );
        assert!(emitted);
        assert_eq!(term.take_pending_output(), b"\x9b<0;5;10M");
    }

    #[test]
    fn zero_based_pixel_origin_does_not_change_cell_reports() {
        let mut term = TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.compatibility.sgr_pixel_origin = config41::SgrPixelOrigin::ZeroBased;
        term.apply_settings((&config).into());
        term.process(b"\x1bc\x1b[?1000;1016h");
        let press = || {
            HostInput::Mouse(HostMouse {
                kind: MouseEventKind::Press,
                button: MouseButton::Left,
                col: 0,
                row: 0,
                pixel_x: 0,
                pixel_y: 0,
                mods: MouseModifiers::default(),
            })
        };
        assert_eq!(
            apply_host_input(&mut term.inner, press()).host_bytes,
            b"\x1b[<0;0;0M"
        );
        term.process(b"\x1b[?1006h");
        assert_eq!(
            apply_host_input(&mut term.inner, press()).host_bytes,
            b"\x1b[<0;1;1M"
        );
    }

    #[test]
    fn mouse_report_uses_pixels_when_sgr_pixels_is_enabled() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?1000h\x1b[?1016h");
        let effects = apply_host_input(
            &mut term.inner,
            HostInput::Mouse(HostMouse {
                kind: MouseEventKind::Press,
                button: MouseButton::Left,
                col: 4,
                row: 9,
                pixel_x: 39,
                pixel_y: 79,
                mods: MouseModifiers::default(),
            }),
        );
        term.effects.host_bytes.extend(effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1b[<0;40;80M");
    }

    #[test]
    fn mouse_report_returns_false_when_tracking_off() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        let emitted = term.mouse_report(
            MouseEventKind::Press,
            MouseButton::Left,
            0,
            0,
            MouseModifiers::default(),
        );
        assert!(!emitted);
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn focus_change_silent_when_reporting_disabled() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        let effects = apply_host_input(&mut term.inner, HostInput::FocusChanged { focused: true });
        term.effects.host_bytes.extend(effects.host_bytes);
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn focus_change_emits_csi_i_o_when_enabled() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[?1004h");
        let effects = apply_host_input(&mut term.inner, HostInput::FocusChanged { focused: true });
        term.effects.host_bytes.extend(effects.host_bytes);
        let effects = apply_host_input(&mut term.inner, HostInput::FocusChanged { focused: false });
        term.effects.host_bytes.extend(effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x1b[I\x1b[O");
    }

    #[test]
    fn focus_change_uses_8bit_csi_after_s8c1t() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[?1004h\x1b G");
        let effects = apply_host_input(&mut term.inner, HostInput::FocusChanged { focused: true });
        term.effects.host_bytes.extend(effects.host_bytes);
        let effects = apply_host_input(&mut term.inner, HostInput::FocusChanged { focused: false });
        term.effects.host_bytes.extend(effects.host_bytes);
        assert_eq!(term.take_pending_output(), b"\x9bI\x9bO");
    }

    #[test]
    fn decrst_1004_disables_focus_reporting() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[?1004h\x1b[?1004l");
        let effects = apply_host_input(&mut term.inner, HostInput::FocusChanged { focused: true });
        term.effects.host_bytes.extend(effects.host_bytes);
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn bsu_sets_synchronized_update_flag() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        assert!(term.pane.modes.synchronized_update_since.is_none());
        term.process(b"\x1b[?2026h");
        assert!(term.pane.modes.synchronized_update_since.is_some());
    }

    #[test]
    fn esu_clears_synchronized_update_flag() {
        let mut term = TestTerm::new(80, 24, 100, 16, 8);
        term.process(b"\x1b[?2026h");
        term.process(b"\x1b[?2026l");
        assert!(term.pane.modes.synchronized_update_since.is_none());
    }

    #[test]
    fn repeated_synchronized_update_begin_preserves_the_original_start() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2026h\x1b[?2026s");
        let start = Some(Instant::now() - Duration::from_millis(50));
        term.pane.modes.synchronized_update_since = start;
        term.process(b"A\x1b[?2026hB");
        assert_eq!(term.pane.modes.synchronized_update_since, start);
        term.process(b"\x1b[?2026rC");
        assert_eq!(term.pane.modes.synchronized_update_since, start);
    }

    #[test]
    fn synchronized_update_expires_after_timeout() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(150);
        assert!(!synchronized_update_active(None));
        assert!(!synchronized_update_active(Some(
            start - SYNCHRONIZED_UPDATE_TIMEOUT
        )));
        assert!(synchronized_update_active_at(
            start,
            deadline - Duration::from_nanos(1)
        ));
        assert!(!synchronized_update_active_at(start, deadline));
    }

    #[test]
    fn expired_synchronized_update_reports_and_saves_as_reset() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?2026h\x1b[?2026$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?2026;1$y");

        term.pane.modes.synchronized_update_since =
            Some(Instant::now() - SYNCHRONIZED_UPDATE_TIMEOUT);
        term.process(b"\x1b[?2026$p\x1b[?2026s\x1b[?2026l\x1b[?2026r\x1b[?2026$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?2026;2$y\x1b[?2026;2$y");
    }
}
