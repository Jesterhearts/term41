use cursor_icon::CursorIcon;

use crate::protocol_state::TerminalModes;

const DEPTH: usize = 16;

pub(crate) fn select(
    modes: &mut TerminalModes,
    alternate: bool,
) {
    modes.pointer = modes.pointer_stacks[usize::from(alternate)]
        .last()
        .copied()
        .unwrap_or(if modes.mouse_tracking == crate::MouseTracking::Off {
            modes.default_pointer
        } else {
            modes.grabbed_pointer
        });
}

pub(crate) fn reset_main(modes: &mut TerminalModes) {
    modes.pointer_stacks[0].clear();
    select(modes, false);
}

pub(super) fn apply(
    request: &str,
    modes: &mut TerminalModes,
    alternate: bool,
    out: &mut Vec<u8>,
) {
    let stack = &mut modes.pointer_stacks[usize::from(alternate)];
    if let Some(names) = request.strip_prefix('?') {
        if names.is_empty() || names.len() > 4096 {
            return;
        }
        let mut reply = String::new();
        for name in names.split(',') {
            if !reply.is_empty() {
                reply.push(',');
            }
            reply.push_str(match name {
                "__current__" => stack.last().map_or("0", CursorIcon::name),
                "__default__" => modes.default_pointer.name(),
                "__grabbed__" => modes.grabbed_pointer.name(),
                _ if name.parse::<CursorIcon>().is_ok() => "1",
                _ => "0",
            });
        }
        crate::conformance::write_osc(out, modes.c1_mode, format_args!("22;{reply}"));
        return;
    }
    if request.starts_with('<') {
        stack.pop();
    } else if let Some(names) = request.strip_prefix('>') {
        for icon in names.split(',').filter_map(|name| name.parse().ok()) {
            if stack.len() == DEPTH {
                stack.remove(0);
            }
            stack.push(icon);
        }
    } else {
        let name = request.strip_prefix('=').unwrap_or(request);
        if name.is_empty() {
            stack.clear();
        } else if let Ok(icon) = name.parse() {
            stack.pop();
            stack.push(icon);
        }
    }
    select(modes, alternate);
}

#[cfg(test)]
mod tests {
    use super::CursorIcon;
    use crate::test_support::TestTerm;

    #[test]
    fn configured_pointers_follow_tracking_and_survive_reset() {
        let mut t = TestTerm::new_80x24();
        let mut config = config41::Config::default();
        config.compatibility.default_pointer = CursorIcon::Text;
        config.compatibility.grabbed_pointer = CursorIcon::Crosshair;
        t.apply_settings((&config).into());
        assert_eq!(t.pane.modes.pointer, CursorIcon::Text);
        t.process(b"\x1b[?1000h");
        assert_eq!(t.pane.modes.pointer, CursorIcon::Crosshair);
        t.process(b"\x1b]22;wait\x07\x1b[?1000l");
        assert_eq!(t.pane.modes.pointer, CursorIcon::Wait);
        t.process(b"\x1bc\x1b]22;?__default__,__grabbed__\x07");
        assert_eq!(t.pane.modes.pointer, CursorIcon::Text);
        assert_eq!(t.take_pending_output(), b"\x1b]22;text,crosshair\x1b\\");
    }

    #[test]
    fn pointer_stacks_follow_screens_and_reset() {
        let mut t = TestTerm::new_80x24();
        t.process(b"\x1b]22;=pointer\x07\x1b]22;>wait,help\x07\x1b]22;<\x07\x1b]22;?__current__,help,invalid,__default__,__grabbed__\x07");
        assert_eq!(
            t.take_pending_output(),
            b"\x1b]22;wait,1,0,default,default\x1b\\"
        );
        t.process(b"\x1b[?1049h\x1b]22;?__current__\x07\x1b]22;text\x07\x1b[?1049l");
        assert_eq!(t.pane.modes.pointer, cursor_icon::CursorIcon::Wait);
        t.process(b"\x1b]22;<\x07\x1b]22;?__current__\x07\x1b[?1049h\x1b]22;?__current__\x07");
        assert_eq!(
            t.take_pending_output(),
            b"\x1b]22;0\x1b\\\x1b]22;pointer\x1b\\\x1b]22;text\x1b\\"
        );
        t.process(b"\x1bc\x1b]22;?__current__\x07\x1b[?1049h\x1b]22;?__current__\x07");
        assert_eq!(t.take_pending_output(), b"\x1b]22;0\x1b\\\x1b]22;0\x1b\\");
    }

    #[test]
    fn push_evicts_the_oldest_shape() {
        let mut t = TestTerm::new_80x24();
        t.process(b"\x1b]22;pointer\x07");
        for _ in 0..16 {
            t.process(b"\x1b]22;>wait\x07");
        }
        for _ in 0..16 {
            t.process(b"\x1b]22;<\x07");
        }
        t.process(b"\x1b]22;?__current__\x07");
        assert_eq!(t.take_pending_output(), b"\x1b]22;0\x1b\\");
    }
}
