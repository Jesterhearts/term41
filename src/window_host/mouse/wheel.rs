use input_encoding41::Key;
use input_encoding41::KeyLocation;
use input_encoding41::KittyInput;
use input_encoding41::KittyKeyEventType;
use input_encoding41::Modifiers;
use input_encoding41::NamedKey;
use input_encoding41::PhysicalKey;
use input_encoding41::kitty_encode_press;
use input_encoding41::kitty_encode_release;
use input_encoding41::legacy_encode_named;
use terminal41::HostInput;
use terminal41::HostInputEffects;
use terminal41::HostMouse;
use terminal41::MouseButton as TermMouseButton;
use terminal41::MouseEventKind;
use terminal41::apply_host_input;
use terminal41::host;
use terminal41::view;

use super::PointerHit;
use super::chrome::PointerChromeSnapshot;
use super::chrome::capture_pointer_chrome;
use super::pane_is_presented;
use super::pointer_hit_for_pane;
use super::reporting::MouseReportScene;
use super::reporting::mouse_modifiers;
use super::reporting::mouse_report_position_on_live_scene;
use super::reporting::mouse_report_scene_at;
use crate::window_host::ModalInput;
use crate::window_host::ViewId;
use crate::window_host::WindowHost;
use crate::window_host::command_palette::move_host_command_palette_selection;
use crate::window_host::geometry::LayoutMetrics;
use crate::window_host::history_actions::HistoryDeletionScroll;
use crate::window_host::history_actions::scroll_host_history_deletion;
use crate::window_host::interaction::PtyWriteKind;
use crate::window_host::mouse::close_gutter_popup;

// Limit PTY output per axis without reducing how far local scrolling can move.
const MAX_WHEEL_REPORTS_PER_AXIS: u32 = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WheelDestination {
    CommandPalette,
    HistoryDeletion,
    Terminal(ViewId),
    MouseTracking(ViewId),
    AlternateScroll(ViewId),
}

#[derive(Default)]
pub(crate) struct WheelScroll {
    destination: Option<WheelDestination>,
    carry: (f64, f64),
}

impl WheelScroll {
    pub(in crate::window_host) fn reset(&mut self) {
        *self = Self::default();
    }

    fn lines(
        &mut self,
        destination: WheelDestination,
        delta: (f64, f64),
        cell: (u32, u32),
        pixels: bool,
    ) -> (i32, i32) {
        if self.destination != Some(destination) {
            self.carry = (0.0, 0.0);
            self.destination = Some(destination);
        }
        wheel_scroll_lines(&mut self.carry, delta, cell, pixels)
    }
}

fn route_wheel(
    host: &WindowHost,
    chrome: PointerChromeSnapshot,
) -> Option<(WheelDestination, view41::ViewRect)> {
    if !host.mouse.position_known {
        return None;
    }
    match chrome.modal {
        Some(ModalInput::CommandPalette) => {
            return Some((WheelDestination::CommandPalette, chrome.active_pane_rect));
        }
        Some(ModalInput::HistoryDeletion) if chrome.history_deletion_open => {
            return Some((WheelDestination::HistoryDeletion, chrome.active_pane_rect));
        }
        Some(_) => return None,
        None => {}
    }
    if chrome.in_tab_bar || chrome.popup_hit.is_some() {
        return None;
    }
    let (tab, rect, presented) = match chrome.split_hit {
        term41::split::SplitHit::Divider(_) => return None,
        term41::split::SplitHit::Pane { view_id, rect } => {
            (view_id, rect, chrome.hit_pane_presented)
        }
        term41::split::SplitHit::None => (
            host.input.active_tab?,
            chrome.active_pane_rect,
            chrome.active_pane_presented,
        ),
    };
    if !pane_is_presented(host, presented, chrome.last_presented_tab)
        || matches!(
            pointer_hit_for_pane(host, chrome, tab, rect).0,
            PointerHit::Find(_) | PointerHit::Popup(_) | PointerHit::Status
        )
    {
        return None;
    }
    host.input
        .endpoints
        .contains_key(&tab)
        .then_some((WheelDestination::Terminal(tab), rect))
}

/// Convert a raw wheel delta into whole scroll lines, carrying the sub-line
/// remainder in `carry` so it survives into the next event.
///
/// Both delta kinds routinely arrive smaller than one line. winit divides a
/// high-resolution wheel's `value120` ticks by 120, so a single detent step can
/// be as little as ~0.083 lines, and pixel deltas from touchpads are a handful
/// of pixels against a cell tens of pixels tall. Rounding each event on its own
/// truncates all of those to zero and the view never moves at all.
///
/// The returned vertical delta is negated into the caller's convention:
/// negative scrolls up into scrollback, positive scrolls down toward the live
/// bottom.
fn wheel_scroll_lines(
    carry: &mut (f64, f64),
    (raw_x, raw_y): (f64, f64),
    (cell_w, cell_h): (u32, u32),
    pixels: bool,
) -> (i32, i32) {
    let (delta_x, delta_y) = if pixels {
        (
            raw_x / f64::from(cell_w.max(1)),
            raw_y / f64::from(cell_h.max(1)),
        )
    } else {
        (raw_x, raw_y)
    };
    (
        take_whole_lines(&mut carry.0, -delta_x),
        take_whole_lines(&mut carry.1, -delta_y),
    )
}

/// Add `delta` lines to `carry` and return the whole lines that have
/// accumulated, leaving the fraction behind for the next event.
fn take_whole_lines(
    carry: &mut f64,
    delta: f64,
) -> i32 {
    if !delta.is_finite() {
        return 0;
    }
    // Reversing direction should feel immediate instead of first paying off
    // residue built up scrolling the other way.
    if delta != 0.0 && *carry != 0.0 && carry.is_sign_positive() != delta.is_sign_positive() {
        *carry = 0.0;
    }
    *carry += delta;
    // Repeated pixel-to-line conversions can leave a complete step a few
    // floating-point units short of the threshold.
    let nearest = carry.round();
    if nearest != 0.0 && (*carry - nearest).abs() <= 16.0 * f64::EPSILON {
        *carry = 0.0;
        return nearest as i32;
    }
    let whole = carry.trunc();
    *carry -= whole;
    whole as i32
}

pub(crate) fn handle_mouse_wheel(
    host: &mut WindowHost,
    raw_x: f64,
    raw_y: f64,
    pixels: bool,
) {
    let chrome = capture_pointer_chrome(host);
    let Some((destination, pane_rect)) = route_wheel(host, chrome) else {
        host.mouse.wheel.reset();
        return;
    };
    let layout = chrome.layout;
    if let WheelDestination::Terminal(tab) = destination {
        scroll_terminal(host, tab, pane_rect, chrome, (raw_x, raw_y), pixels);
        return;
    }
    let LayoutMetrics {
        cell_width: cell_w,
        cell_height: cell_h,
        ..
    } = layout;
    let lines = host
        .mouse
        .wheel
        .lines(destination, (raw_x, raw_y), (cell_w, cell_h), pixels);
    match destination {
        WheelDestination::CommandPalette if lines.1 != 0 => {
            move_host_command_palette_selection(host, lines.1 as isize);
        }
        WheelDestination::HistoryDeletion if lines.1 != 0 => {
            scroll_host_history_deletion(host, HistoryDeletionScroll::Lines(lines.1 as isize));
        }
        _ => {}
    }
}

fn scroll_terminal(
    host: &mut WindowHost,
    tab: ViewId,
    pane_rect: view41::ViewRect,
    chrome: PointerChromeSnapshot,
    (raw_x, raw_y): (f64, f64),
    pixels: bool,
) {
    let layout = chrome.layout;
    let mods = mouse_modifiers(&host.keyboard);
    let Some(target) = host.input.endpoints.get_mut(&tab) else {
        return;
    };
    let bytes = {
        let mut terminal = target.terminal.lock();
        let mirror = terminal.input_mirror();
        // DEC locator buttons do not include the scroll wheel.
        let tracking = host::mouse_tracking_enabled(mirror.mouse_tracking)
            && !matches!(
                mirror.mouse_tracking,
                terminal41::MouseTracking::Locator { .. }
            );
        let alternate_scroll = !tracking && mirror.alternate_scroll && mirror.on_alt_screen;
        let pos = if mods.shift && !mirror.reports_shift_mouse {
            None
        } else {
            let presented = target.route.presented_scene();
            let scene = mouse_report_scene_at(target, &terminal, &mirror, presented.as_ref());
            if scene.blocks_local_input(tracking) {
                host.mouse.wheel.reset();
                return;
            }
            if matches!(scene, MouseReportScene::Current) && (tracking || alternate_scroll) {
                mouse_report_position_on_live_scene(
                    target,
                    &terminal,
                    presented.as_ref(),
                    layout,
                    pane_rect,
                    host.mouse.pos,
                )
            } else {
                None
            }
        };
        let destination = match (pos.is_some(), tracking) {
            (true, true) => WheelDestination::MouseTracking(tab),
            (true, false) => WheelDestination::AlternateScroll(tab),
            (false, _) => WheelDestination::Terminal(tab),
        };
        let LayoutMetrics {
            cell_width: cell_w,
            cell_height: cell_h,
            ..
        } = layout;
        let (x_lines, y_lines) =
            host.mouse
                .wheel
                .lines(destination, (raw_x, raw_y), (cell_w, cell_h), pixels);
        trace!(
            "wheel delta ({raw_x}, {raw_y}) pixels={pixels} cell=({cell_w}, {cell_h}) -> lines \
             ({x_lines}, {y_lines}) carry {:?}",
            host.mouse.wheel.carry
        );
        if (x_lines, y_lines) == (0, 0) {
            return;
        }
        if let Some(pos) = pos {
            if tracking {
                let mut effects = HostInputEffects::default();
                for (lines, negative, positive) in [
                    (
                        y_lines,
                        TermMouseButton::WheelUp,
                        TermMouseButton::WheelDown,
                    ),
                    (
                        x_lines,
                        TermMouseButton::WheelLeft,
                        TermMouseButton::WheelRight,
                    ),
                ] {
                    let button = if lines < 0 { negative } else { positive };
                    for _ in 0..lines.unsigned_abs().min(MAX_WHEEL_REPORTS_PER_AXIS) {
                        effects.extend(apply_host_input(
                            &mut terminal,
                            HostInput::Mouse(HostMouse {
                                kind: MouseEventKind::Press,
                                button,
                                col: pos.col,
                                row: pos.row,
                                pixel_x: pos.pixel_x,
                                pixel_y: pos.pixel_y,
                                mods,
                            }),
                        ));
                    }
                }
                effects.host_bytes
            } else {
                alternate_scroll_bytes(&terminal, y_lines)
            }
        } else {
            if y_lines < 0 {
                terminal.scroll_viewport_up(y_lines.unsigned_abs());
            } else if y_lines > 0 {
                terminal.scroll_viewport_down(y_lines as u32);
            }
            Vec::new()
        }
    };
    let write_result = if bytes.is_empty() {
        Ok(())
    } else {
        target.writer.write(&bytes)
    };
    if chrome.gutter_popup_tab.is_some() {
        close_gutter_popup(&host.render, &host.input);
    }
    if let Err(error) = write_result {
        host.show_pty_write_error(error, PtyWriteKind::Input);
        return;
    }
    host.redraw_interaction(Some(tab));
}

fn alternate_scroll_bytes(
    terminal: &terminal41::Terminal,
    lines: i32,
) -> Vec<u8> {
    if lines == 0 {
        return Vec::new();
    }
    let (named, code) = if lines < 0 {
        (NamedKey::ArrowUp, PhysicalKey::ArrowUp)
    } else {
        (NamedKey::ArrowDown, PhysicalKey::ArrowDown)
    };
    let key = Key::Named(named);
    let modes = terminal.keyboard_modes();
    let modifiers = Modifiers::empty();
    let lock_keys = terminal41::KittyKeys::empty();
    let count = lines.unsigned_abs().min(MAX_WHEEL_REPORTS_PER_AXIS) as usize;
    if let Some((mut bytes, release)) = kitty_encode_press(
        KittyInput {
            key,
            key_without_modifiers: key,
            text: None,
            location: KeyLocation::Standard,
            physical: code,
            modifiers,
            lock_keys,
            event_type: KittyKeyEventType::Press,
        },
        &modes,
    ) {
        if let Some(bytes_to_release) = release
            .and_then(|identity| kitty_encode_release(identity, modifiers, lock_keys, &modes))
        {
            bytes.extend_from_slice(&bytes_to_release);
        }
        return bytes.repeat(count);
    }
    legacy_encode_named(
        named,
        modifiers,
        view::app_cursor_keys(terminal.active()),
        modes.c1,
        modes.vt52,
    )
    .map_or_else(Vec::new, |bytes| bytes.repeat(count))
}

#[cfg(test)]
mod wheel_scroll_tests {
    use super::*;

    const CELL: (u32, u32) = (10, 20);

    #[test]
    fn alternate_scroll_arrows_follow_the_active_keyboard_protocol() {
        use terminal41::test_support::TestTerm;

        let mut term = TestTerm::new_80x24();
        assert_eq!(alternate_scroll_bytes(&term, -2), b"\x1b[A\x1b[A");
        term.process(b"\x1b[?1h");
        assert_eq!(alternate_scroll_bytes(&term, 1), b"\x1bOB");
        term.process(b"\x1b G");
        assert_eq!(alternate_scroll_bytes(&term, -1), b"\x8fA");
        term.process(b"\x1b[>2u");
        assert_eq!(alternate_scroll_bytes(&term, 1), b"\x9b1;1:1B\x9b1;1:3B");
        term.process(b"\x1b[?2l");
        assert_eq!(alternate_scroll_bytes(&term, -1), b"\x1bA");
    }

    fn scroll_lines(
        carry: &mut (f64, f64),
        raw_y: f64,
        pixels: bool,
    ) -> i32 {
        wheel_scroll_lines(carry, (0.0, raw_y), CELL, pixels).1
    }

    #[test]
    fn high_resolution_wheel_ticks_accumulate_into_whole_lines() {
        let mut carry = (0.0, 0.0);
        // winit divides `value120` ticks by 120, so a hi-res wheel reports a
        // detent as twelve steps of 1/12 of a line rather than one step of 1.
        let steps: Vec<i32> = (0..12)
            .map(|_| scroll_lines(&mut carry, 1.0 / 12.0, false))
            .collect();

        assert_eq!(steps.iter().sum::<i32>(), -1);
        assert_eq!(steps.last(), Some(&-1));
    }

    #[test]
    fn sub_cell_pixel_deltas_accumulate_into_whole_lines() {
        let mut carry = (0.0, 0.0);
        // Each event is 8px against a 20px cell: individually below one line.
        assert_eq!(scroll_lines(&mut carry, 8.0, true), 0);
        assert_eq!(scroll_lines(&mut carry, 8.0, true), 0);
        assert_eq!(scroll_lines(&mut carry, 8.0, true), -1);
    }

    #[test]
    fn ten_tenth_cell_steps_scroll_before_stopping_or_reversing() {
        let mut carry = (0.0, 0.0);
        for _ in 0..9 {
            assert_eq!(scroll_lines(&mut carry, 2.0, true), 0);
        }
        assert_eq!(scroll_lines(&mut carry, 2.0, true), -1);
        assert_eq!(scroll_lines(&mut carry, 0.0, true), 0);
        for _ in 0..9 {
            assert_eq!(scroll_lines(&mut carry, -2.0, true), 0);
        }
        assert_eq!(scroll_lines(&mut carry, -2.0, true), 1);
    }

    #[test]
    fn whole_line_deltas_scroll_immediately() {
        let mut carry = (0.0, 0.0);
        assert_eq!(scroll_lines(&mut carry, 1.0, false), -1);
        assert_eq!(scroll_lines(&mut carry, -3.0, false), 3);
    }

    #[test]
    fn direction_reversal_drops_opposite_residue() {
        let mut carry = (0.0, 0.0);
        assert_eq!(scroll_lines(&mut carry, 0.5, false), 0);
        // Without discarding the upward residue this first downward step would
        // be swallowed paying it off.
        assert_eq!(scroll_lines(&mut carry, -1.0, false), 1);
    }

    #[test]
    fn horizontal_and_vertical_carry_independently() {
        let mut carry = (0.0, 0.0);
        assert_eq!(
            wheel_scroll_lines(&mut carry, (0.5, 0.5), CELL, false),
            (0, 0)
        );
        assert_eq!(
            wheel_scroll_lines(&mut carry, (0.5, 0.0), CELL, false),
            (-1, 0)
        );
        assert_eq!(
            wheel_scroll_lines(&mut carry, (0.0, 0.5), CELL, false),
            (0, -1)
        );
    }

    #[test]
    fn zero_cell_size_does_not_divide_by_zero() {
        let mut carry = (0.0, 0.0);
        assert_eq!(
            wheel_scroll_lines(&mut carry, (0.0, 40.0), (0, 0), true),
            (0, -40)
        );
    }
    #[test]
    fn horizontal_wheel_deltas_follow_winit_direction_for_lines_and_pixels() {
        for (step, pixels) in [(0.5, false), (5.0, true)] {
            let mut carry = (0.0, 0.0);
            assert_eq!(
                wheel_scroll_lines(&mut carry, (step, 0.0), (10, 20), pixels),
                (0, 0)
            );
            assert_eq!(
                wheel_scroll_lines(&mut carry, (step, 0.0), (10, 20), pixels),
                (-1, 0)
            );
            assert_eq!(
                wheel_scroll_lines(&mut carry, (-2.0 * step, 0.0), (10, 20), pixels),
                (1, 0)
            );
        }
    }
}

#[cfg(all(test, unix))]
mod destination_tests {
    use terminal41::test_support::TestTerm;

    use super::*;
    use crate::window_host::command_palette::close_command_palette;
    use crate::window_host::command_palette::open_command_palette;
    use crate::window_host::consent_geometry;
    use crate::window_host::history_actions::close_history_deletion;
    use crate::window_host::history_deletion_view;
    use crate::window_host::select_input_tab;
    use crate::window_host::test_support::headless_host;
    use crate::window_host::test_support::reserve_remaining_input;
    use crate::window_host::test_support::test_pty;

    fn wheel_host() -> WindowHost {
        let (mut host, _) = headless_host();
        let mut state = host.render.input_state.lock();
        state.cell_width = 8;
        state.cell_height = 16;
        state.tab_count = 1;
        drop(state);
        host.mouse.pos = (12.0, 40.0);
        host
    }

    fn scrollback() -> TestTerm {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        term.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        term
    }

    fn viewport_offset(
        host: &WindowHost,
        tab: ViewId,
    ) -> u32 {
        host.input.endpoints[&tab].terminal.lock().viewport_offset()
    }

    #[test]
    fn fractional_wheel_wakes_only_after_either_axis_accumulates_a_line() {
        use std::future::Future;
        use std::sync::Arc;
        use std::task::Context;
        use std::task::Waker;

        use term41::Redraw;

        let mut host = wheel_host();
        let tab = ViewId(1);
        let (mut endpoint, _pty, _reader) = test_pty(tab, scrollback().inner, "exec cat");
        let snapshot_wake = Arc::new(tokio::sync::Notify::new());
        endpoint.terminal_thread = snapshot_wake.clone().into();
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let took_snapshot_wake = || {
            std::pin::pin!(snapshot_wake.notified())
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        };

        handle_mouse_wheel(&mut host, 0.5, 0.5, false);
        assert_eq!(host.session.host_wake.take_request(), Redraw::None);
        assert!(!took_snapshot_wake());
        assert_eq!(viewport_offset(&host, tab), 0);

        handle_mouse_wheel(&mut host, 0.5, 0.0, false);
        assert_eq!(host.session.host_wake.take_request(), Redraw::Immediate);
        assert!(took_snapshot_wake());
        assert_eq!(viewport_offset(&host, tab), 0);

        handle_mouse_wheel(&mut host, 0.0, 0.5, false);
        assert_eq!(host.session.host_wake.take_request(), Redraw::Immediate);
        assert!(took_snapshot_wake());
        assert_eq!(viewport_offset(&host, tab), 1);
    }

    #[test]
    fn wheel_waits_for_new_pointer_coordinates_after_cursor_left() {
        use winit::dpi::PhysicalPosition;
        use winit::event::DeviceId;
        use winit::event::MouseScrollDelta;
        use winit::event::TouchPhase;
        use winit::event::WindowEvent;

        let mut host = wheel_host();
        let tab = ViewId(1);
        let (endpoint, _pty, _reader) = test_pty(tab, scrollback().inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let device_id = DeviceId::dummy();
        let wheel = |host: &mut WindowHost, lines| {
            host.handle_window_event(
                WindowEvent::MouseWheel {
                    device_id,
                    delta: MouseScrollDelta::LineDelta(0.0, lines),
                    phase: TouchPhase::Moved,
                },
                false,
            );
        };

        wheel(&mut host, 0.5);
        host.handle_window_event(WindowEvent::CursorLeft { device_id }, false);
        wheel(&mut host, 1.0);
        assert_eq!(viewport_offset(&host, tab), 0);

        host.handle_window_event(
            WindowEvent::CursorMoved {
                device_id,
                position: PhysicalPosition::new(12.0, 40.0),
            },
            false,
        );
        wheel(&mut host, 0.5);
        assert_eq!(viewport_offset(&host, tab), 0);
        wheel(&mut host, 0.5);
        assert_eq!(viewport_offset(&host, tab), 1);
    }

    #[test]
    fn wheel_reports_full_pty_input_queue_for_tracking_and_alternate_scroll() {
        for modes in [b"\x1b[?1000;1006h".as_slice(), b"\x1b[?1049;1007h"] {
            let mut host = wheel_host();
            let tab = ViewId(1);
            let mut term = scrollback();
            term.process(modes);
            let (mut endpoint, _pty, _reader) = test_pty(tab, term.inner, "exec cat");
            let _reservations = reserve_remaining_input(&mut endpoint.writer);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let tab_bar = renderer41::layout::tab_bar_height(16);
            host.metrics.window_size = (80, tab_bar + 48);
            host.mouse.pos.1 = f64::from(tab_bar + 8);

            handle_mouse_wheel(&mut host, 0.0, 1.0, false);

            assert_eq!(
                host.render.input_state.lock().toast.as_ref().unwrap().text,
                "Terminal input was dropped: the queue is full"
            );
        }
    }

    #[test]
    fn stale_tracking_frames_cannot_send_wheel_reports_or_scroll_locally() {
        use std::time::Duration;
        use std::time::Instant;

        use crate::session::PresentedTerminalScene;
        use crate::window_host::test_support::capture_pty_input;
        use crate::window_host::test_support::ready_echo_pty;

        let tracking_on = b"\x1b[?1000;1006h";
        let tracking_off = b"\x1b[?1000l";
        for live_tracking in [false, true] {
            let mut host = wheel_host();
            let tab = ViewId(1);
            let mut term = scrollback();
            if !live_tracking {
                term.process(tracking_on);
            }
            let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
            let present = |endpoint: &crate::window_host::InputEndpoint| {
                let (_, snapshots) =
                    terminal41::terminal_snapshot_buffer(&mut endpoint.terminal.lock());
                endpoint.route.commit_presentation(PresentedTerminalScene {
                    snapshot: snapshots.output_buffer().clone(),
                    images: Default::default(),
                    blink_sampled_at: Instant::now(),
                });
            };
            present(&endpoint);
            let modes = if live_tracking {
                tracking_on.as_slice()
            } else {
                tracking_off.as_slice()
            };
            terminal41::TerminalProcessor::new()
                .process_bytes(&mut endpoint.terminal.lock(), modes);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let tab_bar = renderer41::layout::tab_bar_height(16);
            host.metrics.window_size = (80, tab_bar + 48);
            host.mouse.pos.1 = f64::from(tab_bar + 8);

            handle_mouse_wheel(&mut host, 0.0, 1.5, false);
            assert_eq!(viewport_offset(&host, tab), 0);
            let timeout = Duration::from_secs(5);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");

            present(&host.input.endpoints[&tab]);
            handle_mouse_wheel(&mut host, 0.0, 0.5, false);
            assert_eq!(viewport_offset(&host, tab), 0);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");

            handle_mouse_wheel(&mut host, 0.0, 0.5, false);
            assert_eq!(viewport_offset(&host, tab), u32::from(!live_tracking));
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            let expected = if live_tracking {
                b"\x1b[<64;2;1M|".as_slice()
            } else {
                b"|"
            };
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }
    }

    #[test]
    fn synchronized_displayed_sticky_prompt_blocks_mouse_clicks_and_wheel_reports() {
        use std::sync::Arc;
        use std::time::Duration;
        use std::time::Instant;

        use winit::event::MouseButton;

        use crate::session::PresentedTerminalScene;
        use crate::window_host::mouse::handle_mouse_input;
        use crate::window_host::test_support::capture_pty_input;
        use crate::window_host::test_support::ready_echo_pty;

        let mut host = wheel_host();
        let tab = ViewId(1);
        let mut term = TestTerm::new(20, 4, 20, 16, 8);
        term.process(b"\x1b]133;A\x07$ echo hi\x1b]133;C\x07\r\n");
        for line in 0..8 {
            term.process(format!("out-{line}\r\n").as_bytes());
        }
        term.process(b"\x1b[?1000;1006h");

        let mut presented_snap = terminal41::snapshot_terminal(&mut term.inner);
        let sticky = terminal41::sticky_prompt_for_snapshot(&term.inner, &presented_snap)
            .expect("sticky prompt above scrolling output");
        renderer41::frame_state::apply_sticky_prompt(&mut presented_snap, Some(sticky.into()));
        assert!(presented_snap.rows[0].sticky_prompt);
        assert!(presented_snap.host_mouse_row_at_viewport_row(0).is_some());

        let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
        endpoint.route.commit_presentation(PresentedTerminalScene {
            snapshot: Arc::new(presented_snap),
            images: Default::default(),
            blink_sampled_at: Instant::now(),
        });

        // Start synchronized output, clear scrollback and screen, and home the
        // live cursor so the live terminal has neither a sticky prompt nor a
        // host row at viewport row 0 while the frozen frame still displays the
        // pinned prompt on row 0.
        let mut processor = terminal41::TerminalProcessor::new();
        {
            let mut terminal = endpoint.terminal.lock();
            processor.process_bytes(&mut terminal, b"\x1b[?2026h\x1b[3J\x1b[2J\x1b[H");
            assert!(terminal.host_mouse_row_at_viewport_row(0).is_none());
        }

        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let tab_bar = renderer41::layout::tab_bar_height(16);
        host.metrics.window_size = (160, tab_bar + 4 * 16);

        // Clicking and wheeling on the displayed sticky prompt at row 0 must
        // stay local instead of sending reports to the application.
        host.mouse.pos = (12.0, f64::from(tab_bar + 8));
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);

        // Clicking and wheeling on row 1 (below the displayed sticky prompt)
        // must still reach the application using the presented frame mapping.
        host.mouse.pos = (12.0, f64::from(tab_bar + 16 + 8));
        handle_mouse_input(&mut host, true, MouseButton::Left, false);
        handle_mouse_input(&mut host, false, MouseButton::Left, false);
        handle_mouse_wheel(&mut host, 0.0, 1.0, false);

        let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
        assert_eq!(
            capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
            b"\x1b[<0;2;2M\x1b[<0;2;2m\x1b[<64;2;2M|"
        );
    }

    #[test]
    fn synchronized_wheel_respects_the_displayed_tracking_mode_and_screen() {
        use std::time::Duration;
        use std::time::Instant;

        use crate::session::PresentedTerminalScene;
        use crate::window_host::test_support::capture_pty_input;
        use crate::window_host::test_support::ready_echo_pty;

        for (shown_modes, pending_modes, expected) in [
            (
                b"".as_slice(),
                b"\x1b[?1000;1006h".as_slice(),
                b"|".as_slice(),
            ),
            (b"", b"\x1b[?1049;1007h", b"|"),
            (b"\x1b[?1000;1006h", b"", b"\x1b[<64;2;1M|"),
            (b"\x1b[?1049;1007h", b"", b"\x1b[A|"),
        ] {
            let mut host = wheel_host();
            let tab = ViewId(1);
            let mut term = scrollback();
            term.process(shown_modes);
            let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
            endpoint.route.commit_presentation(PresentedTerminalScene {
                snapshot: endpoint.snapshot_output.lock().output_buffer().clone(),
                images: Default::default(),
                blink_sampled_at: Instant::now(),
            });
            let mut processor = terminal41::TerminalProcessor::new();
            {
                let mut terminal = endpoint.terminal.lock();
                processor.process_bytes(&mut terminal, b"\x1b[?2026h");
                processor.process_bytes(&mut terminal, pending_modes);
            }
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let tab_bar = renderer41::layout::tab_bar_height(16);
            host.metrics.window_size = (80, tab_bar + 48);
            host.mouse.pos.1 = f64::from(tab_bar + 8);

            handle_mouse_wheel(&mut host, 0.0, 1.0, false);

            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(
                capture_pty_input(writer, &mut reader, Duration::from_secs(5)),
                expected,
                "displayed {shown_modes:?}, hidden {pending_modes:?}"
            );
        }
    }

    #[test]
    fn huge_wheel_events_emit_bounded_mouse_reports_or_alternate_arrows() {
        use std::time::Duration;

        use crate::window_host::test_support::capture_pty_input;
        use crate::window_host::test_support::ready_echo_pty;

        let count = MAX_WHEEL_REPORTS_PER_AXIS as usize;
        let mut tracking_reports = b"\x1b[<64;2;1M".repeat(count);
        tracking_reports.extend(b"\x1b[<67;2;1M".repeat(count));
        let alternate_arrows = b"\x1b[A".repeat(count);
        for (modes, expected) in [
            (b"\x1b[?1000;1006h".as_slice(), tracking_reports),
            (b"\x1b[?1049;1007h", alternate_arrows),
        ] {
            let mut host = wheel_host();
            let tab = ViewId(1);
            let mut term = scrollback();
            term.process(modes);
            let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let tab_bar = renderer41::layout::tab_bar_height(16);
            host.metrics.window_size = (80, tab_bar + 48);
            host.mouse.pos.1 = f64::from(tab_bar + 8);

            handle_mouse_wheel(&mut host, -1_000_000.0, 1_000_000.0, false);
            handle_mouse_wheel(&mut host, 0.0, 0.5, false);

            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            let actual = capture_pty_input(writer, &mut reader, Duration::from_secs(5));
            assert_eq!(actual.last(), Some(&b'|'));
            assert_eq!(actual.len(), expected.len() + 1);
            assert_eq!(&actual[..expected.len()], expected.as_slice());
        }
    }

    #[test]
    fn partial_local_wheel_input_does_not_leak_to_the_application_after_shift_release() {
        use std::time::Duration;

        use crate::window_host::test_support::capture_pty_input;
        use crate::window_host::test_support::ready_echo_pty;

        for (modes, expected) in [
            (b"\x1b[?1000;1006h".as_slice(), b"\x1b[<64;2;1M|".as_slice()),
            (b"\x1b[?1049;1007h", b"\x1b[A|"),
        ] {
            let mut host = wheel_host();
            let tab = ViewId(1);
            let mut term = scrollback();
            term.process(modes);
            let (endpoint, _pty, mut reader) = ready_echo_pty(tab, term.inner);
            host.input.endpoints.insert(tab, endpoint);
            host.input.active_tab = Some(tab);
            let tab_bar = renderer41::layout::tab_bar_height(16);
            host.metrics.window_size = (80, tab_bar + 48);
            host.mouse.pos.1 = f64::from(tab_bar + 8);
            let half_line_up = |host: &mut WindowHost| handle_mouse_wheel(host, 0.0, 8.0, true);

            host.keyboard.physical_modifiers.shift_left = true;
            half_line_up(&mut host);
            assert_eq!(viewport_offset(&host, tab), 0);
            host.keyboard.physical_modifiers.shift_left = false;
            half_line_up(&mut host);
            let timeout = Duration::from_secs(5);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), b"|");

            half_line_up(&mut host);
            let writer = &mut host.input.endpoints.get_mut(&tab).unwrap().writer;
            assert_eq!(capture_pty_input(writer, &mut reader, timeout), expected);
        }
    }

    #[test]
    fn fractional_wheel_input_starts_fresh_at_each_modal_destination() {
        let mut host = wheel_host();
        let tab = ViewId(1);
        let (endpoint, _pty, _reader) = test_pty(tab, scrollback().inner, "exec cat");
        host.input.endpoints.insert(tab, endpoint);
        host.input.active_tab = Some(tab);
        let half_line_up = |host: &mut WindowHost| handle_mouse_wheel(host, 0.0, 8.0, true);

        half_line_up(&mut host);
        assert_eq!(viewport_offset(&host, tab), 0);
        open_command_palette(&mut host);
        move_host_command_palette_selection(&mut host, 2);
        let palette_row = |host: &WindowHost| {
            host.render
                .input_state
                .lock()
                .modals
                .command_palette()
                .unwrap()
                .selected
        };
        half_line_up(&mut host);
        assert_eq!(palette_row(&host), 2);
        half_line_up(&mut host);
        assert_eq!(palette_row(&host), 1);
        half_line_up(&mut host);
        close_command_palette(&mut host);

        let geometry = consent_geometry(&host.render.input_state.lock(), host.metrics.window_size);
        let visible_rows = renderer41::overlay::history_deletion_visible_rows(geometry);
        let dir = tempfile::tempdir().unwrap();
        let store = history41::open(&dir.path().join("history.sqlite3")).unwrap();
        for index in 0..=visible_rows {
            history41::store_command(
                &store,
                history41::StoreCommandRequest {
                    command: format!("echo {index}"),
                    cwd: dir.path().to_owned(),
                    submitted_at: std::time::SystemTime::now(),
                    retention: history41::HistoryRetention::default(),
                    ignore_leading_space: true,
                },
            )
            .unwrap();
        }
        let mut history = history_deletion_view(history41::all_commands(&store).unwrap());
        crate::window_host::scroll_history_deletion_view(&mut history, 1, visible_rows);
        host.modals.history_deletion.open(history);
        crate::window_host::history_actions::publish_history_deletion(&mut host);
        let history_scroll = |host: &WindowHost| {
            let state = host.render.input_state.lock();
            let Some(crate::window_host::state::HistoryDeletionSlot::Open(view)) =
                &state.modals.history_deletion
            else {
                panic!("expected the history deletion view");
            };
            view.scroll
        };
        assert_eq!(history_scroll(&host), 1);
        half_line_up(&mut host);
        assert_eq!(history_scroll(&host), 1);
        half_line_up(&mut host);
        assert_eq!(history_scroll(&host), 0);
        half_line_up(&mut host);
        close_history_deletion(&mut host);

        half_line_up(&mut host);
        assert_eq!(viewport_offset(&host, tab), 0);
        half_line_up(&mut host);
        assert_eq!(viewport_offset(&host, tab), 1);
    }

    #[test]
    fn fractional_wheel_input_does_not_follow_tab_switches_or_cross_tab_chrome() {
        let mut host = wheel_host();
        let first_tab = crate::window_host::TabId(10);
        let second_tab = crate::window_host::TabId(20);
        let first = ViewId(1);
        let second = ViewId(2);
        let (first_endpoint, first_pty, _first_reader) =
            test_pty(first, scrollback().inner, "exec cat");
        let (second_endpoint, second_pty, _second_reader) =
            test_pty(second, scrollback().inner, "exec cat");
        let t1 = crate::renderer::test_support::tab_from_pty(
            first,
            &first_endpoint,
            first_pty,
            Default::default(),
        );
        let t2 = crate::renderer::test_support::tab_from_pty(
            second,
            &second_endpoint,
            second_pty,
            Default::default(),
        );
        host.input.endpoints.insert(first, first_endpoint);
        host.input.endpoints.insert(second, second_endpoint);
        host.session.config.gutter = false;
        let cw = host.session.font_system.cell_width();
        let ch = host.session.font_system.cell_height();
        let tab_bar = renderer41::layout::tab_bar_height(ch);
        host.metrics.window_size = (cw * 10, tab_bar + ch * 3);
        host.install_test_tabs_with_ids(vec![(first_tab, t1), (second_tab, t2)]);
        host.input.active_tab = Some(first);
        let terminal_y = f64::from(tab_bar + ch);
        host.mouse.pos = (12.0, terminal_y);
        let half_line_up = |host: &mut WindowHost| handle_mouse_wheel(host, 0.0, 0.5, false);

        half_line_up(&mut host);
        assert_eq!(viewport_offset(&host, first), 0);
        select_input_tab(&mut host, second_tab);
        half_line_up(&mut host);
        assert_eq!(viewport_offset(&host, second), 0);

        host.mouse.pos.1 = 2.0;
        half_line_up(&mut host);
        host.mouse.pos.1 = terminal_y;
        half_line_up(&mut host);
        assert_eq!(viewport_offset(&host, second), 0);
        half_line_up(&mut host);
        assert_eq!(viewport_offset(&host, second), 1);

        half_line_up(&mut host);
        select_input_tab(&mut host, first_tab);
        select_input_tab(&mut host, second_tab);
        half_line_up(&mut host);
        assert_eq!(viewport_offset(&host, second), 1);
        assert_eq!(viewport_offset(&host, first), 0);
    }
}
