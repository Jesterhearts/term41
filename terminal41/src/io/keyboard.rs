//! Kitty keyboard protocol mode stack.
//!
//! The protocol layers a richer key-event encoding on top of legacy xterm
//! sequences. Apps push a flag set with `CSI > flags u`, pop it back off with
//! `CSI < N u`, and the terminal reports the current flags on `CSI ? u`. We
//! keep the stack here. The app passes the current flags and winit modifier
//! state to `input-encoding41` to encode key events.
//!
//! Spec: <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>

#[cfg(test)]
use vtepp::Params;

use crate::C1Mode;
use crate::conformance;

/// Cap on stack depth. Apps push/pop in pairs around things like inner shells
/// and TUI panes; a single misbehaving program could otherwise grow this
/// unbounded by pushing without popping. 16 is comfortably more than any
/// realistic nesting and matches kitty's own cap.
const MAX_STACK: usize = 16;

bitflags::bitflags! {
    /// Modifier bits carried by Kitty keyboard protocol reports.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct KittyKeys: u8 {
        /// Shift key.
        const SHIFT = 0b0000_0001;
        /// Alt/Meta key.
        const ALT   = 0b0000_0010;
        /// Control key.
        const CTRL  = 0b0000_0100;
        /// Super/Command/Windows key.
        const SUPER = 0b0000_1000;
        /// Caps Lock is active.
        const CAPS_LOCK = 0b0100_0000;
        /// Num Lock is active.
        const NUM_LOCK = 0b1000_0000;
    }
}

bitflags::bitflags! {
    /// Flags advertised by the kitty keyboard protocol. Each bit toggles a
    /// distinct extension; apps OR together what they want.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct KittyFlags: u8 {
        /// Disambiguate keys whose legacy xterm encoding clashes (Ctrl+I vs
        /// Tab, Ctrl+M vs Enter, Esc, Ctrl+letter outside a-z, ...) by emitting
        /// `CSI codepoint ; modifiers u` for the modified form.
        const DISAMBIGUATE_ESCAPE_CODES = 0b0000_0001;
        /// Report key release and repeat as well as press.
        const REPORT_EVENT_TYPES        = 0b0000_0010;
        /// Include the shifted/base layout key codes alongside the primary one.
        const REPORT_ALTERNATE_KEYS     = 0b0000_0100;
        /// Report every key - including pure-text input - as a CSI sequence
        /// instead of the bare codepoint.
        const REPORT_ALL_KEYS_AS_ESCAPE_CODES = 0b0000_1000;
        /// Echo the text the key would produce as extra params.
        const REPORT_ASSOCIATED_TEXT    = 0b0001_0000;
    }
}

/// Main- and alternate-screen push/pop stacks of active flag sets. Each screen
/// has its own stack so a full-screen application cannot overwrite the shell's
/// keyboard mode while using the alternate screen.
#[derive(Debug, Default)]
pub struct KittyKeyboardState {
    stacks: [Vec<KittyFlags>; 2],
    alternate_screen: bool,
}

impl KittyKeyboardState {
    /// Create an empty kitty keyboard mode stack.
    pub fn new() -> Self {
        Self::default()
    }

    /// Effective flags = top of stack, or none when the stack is empty.
    pub fn current(&self) -> KittyFlags {
        self.active_stack()
            .last()
            .copied()
            .unwrap_or(KittyFlags::empty())
    }

    /// Select the keyboard mode stack associated with the visible screen.
    pub fn set_alternate_screen(
        &mut self,
        alternate_screen: bool,
    ) {
        self.alternate_screen = alternate_screen;
    }

    /// Discard modes left behind by programs that exited without popping them.
    pub(crate) fn clear_main_stack(&mut self) {
        self.stacks[0].clear();
    }

    /// `CSI > flags u`. Pushes a new entry. Trims the bottom of the stack
    /// once we exceed the internal stack cap so a runaway pusher can't grow
    /// memory.
    pub fn push(
        &mut self,
        flags: KittyFlags,
    ) {
        let stack = self.active_stack_mut();
        stack.push(flags);
        if stack.len() > MAX_STACK {
            stack.remove(0);
        }
    }

    /// `CSI < N u`. Pops up to `n` entries; popping an empty stack is a
    /// no-op (mirrors kitty's behaviour for over-popping apps).
    pub fn pop(
        &mut self,
        n: u32,
    ) {
        let stack = self.active_stack_mut();
        for _ in 0..n {
            if stack.pop().is_none() {
                break;
            }
        }
    }

    /// `CSI = flags ; mode u`. Mutate the top of stack; if the stack is
    /// empty, behave like a `push(flags)` so the very first `=` from an app
    /// installs a baseline. `mode`: 1=set, 2=or with current, 3=clear bits.
    pub fn set(
        &mut self,
        flags: KittyFlags,
        mode: u32,
    ) {
        if self.active_stack().is_empty() {
            self.push(match mode {
                1 | 2 => flags,
                3 => KittyFlags::empty(),
                _ => KittyFlags::empty(),
            });
            return;
        }
        let cur = self
            .active_stack_mut()
            .last_mut()
            .expect("non-empty by guard");
        *cur = match mode {
            1 => flags,
            2 => *cur | flags,
            3 => *cur & !flags,
            _ => *cur,
        };
    }

    fn active_stack(&self) -> &[KittyFlags] {
        &self.stacks[usize::from(self.alternate_screen)]
    }

    fn active_stack_mut(&mut self) -> &mut Vec<KittyFlags> {
        &mut self.stacks[usize::from(self.alternate_screen)]
    }
}

/// Dispatcher for `CSI <intermediate> <params> u`. The intermediate (one of
/// `>`, `<`, `=`, `?`) selects which kitty operation runs; query writes its
/// reply through `pending_output`.
#[cfg(test)]
pub fn handle_kitty_keyboard(
    intermediate: u8,
    params: &Params,
    state: &mut KittyKeyboardState,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let groups: Vec<&[u16]> = params.iter().collect();
    handle_kitty_keyboard_groups(intermediate, &groups, state, c1_mode, pending_output);
}

pub fn handle_kitty_keyboard_groups(
    intermediate: u8,
    params: &[&[u16]],
    state: &mut KittyKeyboardState,
    c1_mode: C1Mode,
    pending_output: &mut Vec<u8>,
) {
    let first = params.first().and_then(|g| g.first().copied());
    let second = params.get(1).and_then(|g| g.first().copied());

    match intermediate {
        b'>' => {
            let flags = KittyFlags::from_bits_truncate(first.unwrap_or(0) as u8);
            state.push(flags);
        }
        b'<' => {
            // Default pop count is 1 when no parameter is given.
            let n = first.map(u32::from).unwrap_or(1);
            state.pop(n);
        }
        b'=' => {
            let flags = KittyFlags::from_bits_truncate(first.unwrap_or(0) as u8);
            // Mode defaults to 1 (set) when omitted, per the spec.
            let mode = second.map(u32::from).unwrap_or(1);
            state.set(flags, mode);
        }
        b'?' if params.is_empty() => {
            // Queries have no parameters. A parameter here denotes a reply.
            let flags = state.current().bits();
            conformance::write_csi(pending_output, c1_mode, format_args!("?{flags}u"));
        }
        _ => {}
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::test_support::TestTerm;

    #[test]
    fn kitty_push_records_flags_through_process() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[>1u");
        assert_eq!(
            term.kitty_keyboard.current(),
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES
        );
    }

    #[test]
    fn kitty_pop_default_unwinds_one_frame_through_process() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[>1u\x1b[<u");
        assert!(term.kitty_keyboard.current().is_empty());
    }

    #[test]
    fn kitty_query_writes_response_to_pending_output_through_process() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[>3u\x1b[?u");
        assert_eq!(term.take_pending_output(), b"\x1b[?3u");
    }

    #[test]
    fn kitty_keyboard_replies_do_not_trigger_another_reply() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[>3u\x1b[?u");
        let reply = term.take_pending_output();
        term.process(&reply);
        term.process(b"\x1b[?0u");
        assert!(term.take_pending_output().is_empty());
        assert_eq!(term.kitty_keyboard.current().bits(), 3);
    }

    #[test]
    fn authenticated_prompt_clears_only_the_main_stack() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        let start = b"\x1b]133;A;term41=local;bash=1\x07";
        term.process(b"\x1b[>1u\x1b[>3u\x1b[?1049h\x1b[>2u");
        term.process(start);
        term.process(b"\x1b[?1049l\x1b[?u");
        assert_eq!(term.take_pending_output(), b"\x1b[?3u");

        term.process(start);
        term.process(b"\x1b[?u\x1b[<u\x1b[?u\x1b[?1049h\x1b[?u");
        assert_eq!(term.take_pending_output(), b"\x1b[?0u\x1b[?0u\x1b[?2u");
    }

    #[test]
    fn untrusted_starts_and_prompt_redraws_preserve_keyboard_flags() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        term.process(b"\x1b[>3u\x1b]133;A\x07\x1b]133;A;term41=wrong;bash=1\x07");
        assert_eq!(term.kitty_keyboard.current().bits(), 3);

        let start = b"\x1b]133;A;term41=local;bash=1\x07";
        term.process(start);
        term.process(b"\x1b[>2u\x1b]133;B;term41=local\x07");
        term.process(start);
        assert_eq!(term.kitty_keyboard.current().bits(), 2);
        term.process(b"\x1b]133;A;term41=local;bash=2\x07");
        assert!(term.kitty_keyboard.current().is_empty());
    }

    #[test]
    fn main_and_alternate_screen_stacks_survive_screen_switches() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b[>1u\x1b[?1049h");
        assert!(term.kitty_keyboard.current().is_empty());

        term.process(b"\x1b[>2u\x1b[?1049l");
        assert_eq!(
            term.kitty_keyboard.current(),
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES
        );

        term.process(b"\x1b[?1049h");
        assert_eq!(
            term.kitty_keyboard.current(),
            KittyFlags::REPORT_EVENT_TYPES
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_stack_yields_no_flags() {
        let s = KittyKeyboardState::new();
        assert!(s.current().is_empty());
    }

    #[test]
    fn push_pop_round_trip() {
        let mut s = KittyKeyboardState::new();
        s.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        assert_eq!(s.current(), KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        s.pop(1);
        assert!(s.current().is_empty());
    }

    #[test]
    fn pop_more_than_size_is_clamped() {
        let mut s = KittyKeyboardState::new();
        s.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        s.pop(10);
        assert!(s.current().is_empty());
    }

    #[test]
    fn set_replaces_top_in_place() {
        let mut s = KittyKeyboardState::new();
        s.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        s.set(KittyFlags::REPORT_EVENT_TYPES, 1);
        assert_eq!(s.current(), KittyFlags::REPORT_EVENT_TYPES);
        s.pop(1);
        // No second entry was pushed by `set`, so we're back to empty.
        assert!(s.current().is_empty());
    }

    #[test]
    fn set_or_mode_combines_bits() {
        let mut s = KittyKeyboardState::new();
        s.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        s.set(KittyFlags::REPORT_EVENT_TYPES, 2);
        assert_eq!(
            s.current(),
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_EVENT_TYPES
        );
    }

    #[test]
    fn set_clear_mode_strips_bits() {
        let mut s = KittyKeyboardState::new();
        s.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_EVENT_TYPES);
        s.set(KittyFlags::REPORT_EVENT_TYPES, 3);
        assert_eq!(s.current(), KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
    }

    #[test]
    fn set_on_empty_stack_pushes() {
        let mut s = KittyKeyboardState::new();
        s.set(KittyFlags::DISAMBIGUATE_ESCAPE_CODES, 1);
        assert_eq!(s.current(), KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
    }

    #[test]
    fn clear_mode_on_empty_stack_keeps_flags_clear() {
        let mut s = KittyKeyboardState::new();
        s.set(KittyFlags::DISAMBIGUATE_ESCAPE_CODES, 3);
        assert!(s.current().is_empty());
    }

    #[test]
    fn stack_is_capped() {
        let mut s = KittyKeyboardState::new();
        for _ in 0..(MAX_STACK + 5) {
            s.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        }
        // Bottom entries trimmed away - depth never exceeds the cap.
        s.pop(MAX_STACK as u32);
        assert!(s.current().is_empty());
    }

    #[test]
    fn main_and_alternate_screens_have_independent_stacks() {
        let mut s = KittyKeyboardState::new();
        s.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);

        s.set_alternate_screen(true);
        assert!(s.current().is_empty());
        s.push(KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);

        s.set_alternate_screen(false);
        assert_eq!(s.current(), KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        s.set_alternate_screen(true);
        assert_eq!(s.current(), KittyFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
    }
}

#[cfg(test)]
mod dispatch_tests {
    use vtepp::Action;
    use vtepp::Parser;

    use super::*;

    fn parse_csi(input: &[u8]) -> (u8, Params) {
        let mut parser = Parser::new();
        for action in parser.parse(input) {
            if let Action::CsiDispatch {
                params,
                intermediates,
                action,
            } = action
            {
                assert_eq!(action, 'u');
                return (intermediates.as_slice()[0], params);
            }
        }
        panic!("no CSI dispatch from input {input:?}");
    }

    #[test]
    fn push_records_flags() {
        let mut state = KittyKeyboardState::new();
        let mut out = Vec::new();
        let (intr, params) = parse_csi(b"\x1b[>1u");
        handle_kitty_keyboard(intr, &params, &mut state, C1Mode::SevenBit, &mut out);
        assert_eq!(state.current(), KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
    }

    #[test]
    fn pop_default_is_one() {
        let mut state = KittyKeyboardState::new();
        let mut out = Vec::new();
        state.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        let (intr, params) = parse_csi(b"\x1b[<u");
        handle_kitty_keyboard(intr, &params, &mut state, C1Mode::SevenBit, &mut out);
        assert!(state.current().is_empty());
    }

    #[test]
    fn query_emits_current_flags() {
        let mut state = KittyKeyboardState::new();
        state.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_EVENT_TYPES);
        let mut out = Vec::new();
        let (intr, params) = parse_csi(b"\x1b[?u");
        handle_kitty_keyboard(intr, &params, &mut state, C1Mode::SevenBit, &mut out);
        assert_eq!(out, b"\x1b[?3u");
    }

    #[test]
    fn set_with_mode_2_unions_bits() {
        let mut state = KittyKeyboardState::new();
        state.push(KittyFlags::DISAMBIGUATE_ESCAPE_CODES);
        let mut out = Vec::new();
        let (intr, params) = parse_csi(b"\x1b[=2;2u");
        handle_kitty_keyboard(intr, &params, &mut state, C1Mode::SevenBit, &mut out);
        assert_eq!(
            state.current(),
            KittyFlags::DISAMBIGUATE_ESCAPE_CODES | KittyFlags::REPORT_EVENT_TYPES
        );
    }
}
