use config41::TerminalLimits;

use crate::TerminalEffects;
use crate::apply;
use crate::charset;
use crate::report;

#[derive(Default)]
pub(crate) struct HookAccumulator {
    active: Option<HookState>,
    limits: TerminalLimits,
}

pub(crate) enum HookAccumulation<'a> {
    NotDcs(vtepp::Action<'a>),
    Pending,
    Complete(HookState),
}

pub(crate) struct HookState {
    pub(crate) bytes: Vec<u8>,
    pub(crate) params: vtepp::Params,
    pub(crate) intermediates: vtepp::Intermediates,
    pub(crate) action: char,
    pub(crate) truncated: bool,
}

impl HookAccumulator {
    pub(crate) fn receiving_payload(&self) -> bool {
        self.active.as_ref().is_some_and(|hook| !hook.truncated)
    }

    pub(crate) fn discard_payload(&mut self) {
        // The parser still consumes the tail up to ST. With no hook,
        // neither that tail nor its terminator can dispatch an operation.
        self.active = None;
    }

    pub(crate) fn set_limits(
        &mut self,
        limits: TerminalLimits,
    ) {
        self.limits = limits;
    }

    pub(crate) fn consume<'a>(
        &mut self,
        action: vtepp::Action<'a>,
    ) -> HookAccumulation<'a> {
        match action {
            vtepp::Action::Hook {
                params,
                intermediates,
                action,
            } => {
                self.push(*params, intermediates, action);
                HookAccumulation::Pending
            }
            vtepp::Action::Put(bytes) => {
                self.append(bytes);
                HookAccumulation::Pending
            }
            vtepp::Action::Unhook => self
                .complete()
                .map(HookAccumulation::Complete)
                .unwrap_or(HookAccumulation::Pending),
            vtepp::Action::CancelDcs => {
                self.complete();
                HookAccumulation::Pending
            }
            action => HookAccumulation::NotDcs(action),
        }
    }

    fn push(
        &mut self,
        params: vtepp::Params,
        intermediates: vtepp::Intermediates,
        action: char,
    ) {
        let limit = hook_payload_limit(action, intermediates.as_slice(), self.limits);
        self.active = Some(HookState {
            bytes: vec![],
            params,
            intermediates,
            action,
            truncated: limit == 0,
        });
    }

    fn append(
        &mut self,
        chunk: &[u8],
    ) {
        let Some(last) = self.active.as_mut() else {
            return;
        };
        if last.truncated {
            return;
        }
        let limit = hook_payload_limit(last.action, last.intermediates.as_slice(), self.limits);
        if !utils41::append_bounded(&mut last.bytes, chunk, limit) {
            last.truncated = true;
            last.bytes = Vec::new();
        }
    }

    fn complete(&mut self) -> Option<HookState> {
        self.active.take()
    }
}

#[derive(Debug)]
enum ParsedDcsAction {
    Ignore,
    XtGetTCaps {
        payload: Vec<u8>,
    },
    RequestStatusString {
        payload: Vec<u8>,
    },
    Sixel {
        params: vtepp::Params,
        payload: Vec<u8>,
    },
    AssignUserPreferredSupplementalSet {
        ps: u16,
        payload: Vec<u8>,
    },
    DefineDrcs {
        params: Vec<u16>,
        payload: Vec<u8>,
    },
    DefineUserDefinedKeys {
        params: vtepp::Params,
        payload: Vec<u8>,
    },
    RestoreCursorInformationReport {
        payload: Vec<u8>,
    },
    RestoreTabStopReport {
        payload: Vec<u8>,
    },
    RestoreTerminalStateReport {
        payload: Vec<u8>,
    },
    RestoreColorTable {
        payload: Vec<u8>,
    },
    DefineMacro {
        params: vtepp::Params,
        payload: Vec<u8>,
    },
}

fn hook_payload_limit(
    action: char,
    intermediates: &[u8],
    limits: TerminalLimits,
) -> usize {
    match (action, intermediates) {
        ('q', []) => limits.inline_graphics_payload_bytes,
        ('{', []) => limits.drcs_payload_bytes,
        ('|', []) => limits.decudk_payload_bytes,
        ('q', b"+") => limits.xtgettcap_payload_bytes,
        ('z', b"!") if limits.macro_storage_bytes != 0 => {
            // Hex-encoded definitions need two wire bytes per stored byte.
            limits
                .macro_storage_bytes
                .saturating_mul(2)
                .saturating_add(256)
        }
        ('q', b"$") | ('u', b"!") => 256,
        // Each of the 65535 addressable tab stops needs at most six bytes.
        ('t', b"$") => 384 * 1024,
        // Color table reports can contain 256 entries.
        ('p', b"$") => 8 * 1024,
        _ => 0,
    }
}

pub(crate) fn dispatch_hook(
    hook: HookState,
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
) -> crate::dispatch::PendingApplication {
    use crate::snapshot_dirty::ProtocolBaseline;
    let action = parse_dcs_hook(hook, access.pane().protocol.limits);
    if let ParsedDcsAction::Sixel { params, payload } = action {
        let pane = access.pane();
        let limit = pane.protocol.limits.inline_graphics_decoded_bytes;
        let background = pane.colors.palette.bg;
        return crate::dispatch::PendingApplication::Offload(Box::new(
            crate::offload::OffloadJob::SixelMeasure(
                crate::graphics::sixel::SixelMeasureOffload::new(
                    params, payload, limit, background,
                ),
            ),
        ));
    }
    let (pane, views) = access.parts();
    let baseline = ProtocolBaseline::capture(pane, views, false);
    let hint = apply_dcs_action(action, pane, effects);
    baseline.reconcile(pane, views, hint);
    crate::dispatch::PendingApplication::None
}

fn parse_dcs_hook(
    hook: HookState,
    limits: TerminalLimits,
) -> ParsedDcsAction {
    let HookState {
        bytes,
        params,
        intermediates,
        action,
        truncated,
    } = hook;

    // Limits can change between the last payload bytes and the terminator.
    if truncated || bytes.len() > hook_payload_limit(action, intermediates.as_slice(), limits) {
        return ParsedDcsAction::Ignore;
    }

    match (action, intermediates.as_slice()) {
        ('q', b"+") => ParsedDcsAction::XtGetTCaps { payload: bytes },
        ('q', b"$") => ParsedDcsAction::RequestStatusString { payload: bytes },
        ('q', []) => ParsedDcsAction::Sixel {
            params,
            payload: bytes,
        },
        ('u', b"!") => ParsedDcsAction::AssignUserPreferredSupplementalSet {
            ps: params.group_first(0).unwrap_or(0),
            payload: bytes,
        },
        ('{', []) => ParsedDcsAction::DefineDrcs {
            params: flat_params(&params),
            payload: bytes,
        },
        ('|', []) => ParsedDcsAction::DefineUserDefinedKeys {
            params,
            payload: bytes,
        },
        ('t', b"$") => match params.group_first(0).unwrap_or(0) {
            1 => ParsedDcsAction::RestoreCursorInformationReport { payload: bytes },
            2 => ParsedDcsAction::RestoreTabStopReport { payload: bytes },
            _ => ParsedDcsAction::Ignore,
        },
        ('p', b"$") => match params.group_first(0).unwrap_or(0) {
            1 => ParsedDcsAction::RestoreTerminalStateReport { payload: bytes },
            2 => ParsedDcsAction::RestoreColorTable { payload: bytes },
            _ => ParsedDcsAction::Ignore,
        },
        ('z', b"!") => ParsedDcsAction::DefineMacro {
            params,
            payload: bytes,
        },
        _ => ParsedDcsAction::Ignore,
    }
}

fn flat_params(params: &vtepp::Params) -> Vec<u16> {
    params.iter().flat_map(|g| g.iter().copied()).collect()
}

fn apply_dcs_action(
    action: ParsedDcsAction,
    terminal: &mut crate::PaneCore,
    effects: &mut TerminalEffects,
) -> crate::snapshot_dirty::DirtyHint {
    use crate::snapshot_dirty::DirtyHint;
    match action {
        ParsedDcsAction::Ignore => {}
        ParsedDcsAction::XtGetTCaps { payload } => {
            let c1_mode = terminal.modes.c1_mode;
            report::handle_xtgettcap(
                &payload,
                c1_mode,
                &terminal.protocol.feature_permissions,
                &mut effects.host_bytes,
            );
        }
        ParsedDcsAction::RequestStatusString { payload } => {
            report::handle_decrqss(&payload, terminal, &mut effects.host_bytes);
        }
        ParsedDcsAction::Sixel { .. } => unreachable!("sixel is applied with off-lock rendering"),
        ParsedDcsAction::AssignUserPreferredSupplementalSet { ps, payload } => {
            if let Some(upss) = charset::parse_upss_assignment(ps, &payload) {
                for screen in [&mut terminal.active, &mut terminal.stash] {
                    screen.upss = upss;
                }
            }
        }
        ParsedDcsAction::DefineDrcs { params, payload } => {
            let Some((buffer_id, size)) =
                terminal
                    .protocol
                    .drcs
                    .define(&params, &payload, terminal.protocol.limits)
            else {
                return DirtyHint::NONE;
            };
            // Designated slots still refer to this buffer after a reload.
            // Keep the size used for translation and cursor reports in sync.
            for screen in [&mut terminal.active, &mut terminal.stash] {
                screen.charset.update_drcs_size(buffer_id, size);
                if let Some(saved) = screen.saved_cursor.as_mut() {
                    saved.charset.update_drcs_size(buffer_id, size);
                }
            }
        }
        ParsedDcsAction::DefineUserDefinedKeys { params, payload } => {
            apply::define_udk(terminal, params, &payload);
        }
        ParsedDcsAction::RestoreCursorInformationReport { payload } => {
            let page_before = terminal
                .active
                .page_memory
                .as_ref()
                .map(|page| page.active_page);
            report::restore_deccir(
                &payload,
                &mut terminal.active,
                &terminal.viewport,
                &terminal.protocol.drcs,
            );
            let page_after = terminal
                .active
                .page_memory
                .as_ref()
                .map(|page| page.active_page);
            return if page_before != page_after {
                DirtyHint::PAGE
            } else {
                DirtyHint::NONE
            };
        }
        ParsedDcsAction::RestoreTabStopReport { payload } => {
            report::restore_dectabsr(&payload, &mut terminal.active);
        }
        ParsedDcsAction::RestoreTerminalStateReport { payload } => {
            report::restore_dectsr(&payload, &mut terminal.active);
        }
        ParsedDcsAction::RestoreColorTable { payload } => {
            return crate::dynamic_color::restore_dec_color_table(terminal, &payload);
        }
        ParsedDcsAction::DefineMacro { params, payload } => {
            apply::define_macro(terminal, params, &payload);
        }
    }
    DirtyHint::NONE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_queries_and_definitions_leave_no_effects() {
        use config41::ProgramAllowlist;

        use crate::test_support::TestTerm;

        for abort in [b"\x18".as_slice(), b"\x1a", b"\x1b[0m"] {
            let mut term = TestTerm::new_80x24();
            term.pane.protocol.feature_permissions.udks = ProgramAllowlist::AllowAll;
            term.pane.protocol.feature_permissions.macros = ProgramAllowlist::AllowAll;
            term.process(b"\x1bP0;1|17/41\x1b\\\x1bP1;0;0!zA\x1b\\");
            for request in [
                b"\x1bP$qm".as_slice(),
                b"\x1bP+q524742",
                b"\x1bP0;0|17/42",
                b"\x1bP1;0;0!zB",
                b"\x1bP1!uA",
            ] {
                for byte in request.iter().chain(abort) {
                    term.process(std::slice::from_ref(byte));
                }
            }
            term.process(b"\x1b[?63n\x1b[&u\x1b[6n");
            assert_eq!(term.user_defined_key(17), Some(b"A".to_vec()));
            assert_eq!(
                term.take_pending_output(),
                b"\x1bP0!~FFBF\x1b\\\x1bP0!u%5\x1b\\\x1b[1;1R"
            );
        }
    }

    #[test]
    fn preferred_supplemental_set_assignment_and_soft_reset_apply_to_both_screens() {
        use crate::test_support::TestTerm;

        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[?47h\x1bP1!uA\x1b\\\x1b[&u\x1b[?47l\x1b[&u");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP1!uA\x1b\\\x1bP1!uA\x1b\\"
        );

        term.process(b"\x1b[?47h\x1b[!p\x1b[&u\x1b[?47l\x1b[&u");
        assert_eq!(
            term.take_pending_output(),
            b"\x1bP0!u%5\x1b\\\x1bP0!u%5\x1b\\"
        );
    }

    #[test]
    fn accumulator_returns_non_dcs_actions_to_caller() {
        let mut accumulator = HookAccumulator::default();
        let mut parser = vtepp::Parser::new();
        let mut actions = parser.parse(b"text");
        let action = actions.next_action().expect("print action");
        assert!(matches!(
            accumulator.consume(action),
            HookAccumulation::NotDcs(vtepp::Action::PrintAscii(b"text"))
        ));
    }

    #[test]
    fn accumulator_collects_completed_hook_payload() {
        let mut accumulator = HookAccumulator::default();
        let mut parser = vtepp::Parser::new();
        let mut completed = None;

        let mut actions = parser.parse(b"\x1bP$qpayload\x1b\\");
        while let Some(action) = actions.next_action() {
            if let HookAccumulation::Complete(hook) = accumulator.consume(action) {
                completed = Some(hook);
            }
        }

        let hook = completed.expect("completed DCS hook");
        assert_eq!(hook.action, 'q');
        assert_eq!(hook.intermediates.as_slice(), b"$");
        assert_eq!(hook.bytes, b"payload");
        assert!(!hook.truncated);
    }

    #[test]
    fn accumulator_truncates_limited_payloads() {
        let mut accumulator = HookAccumulator::default();
        let mut parser = vtepp::Parser::new();
        let payload = vec![b'0'; TerminalLimits::default().drcs_payload_bytes + 1];
        let input = [b"\x1bP{" as &[u8], payload.as_slice(), b"\x1b\\"].concat();
        let mut completed = None;

        let mut actions = parser.parse(&input);
        while let Some(action) = actions.next_action() {
            if let HookAccumulation::Complete(hook) = accumulator.consume(action) {
                completed = Some(hook);
            }
        }

        let hook = completed.expect("completed DCS hook");
        assert_eq!(hook.action, '{');
        assert!(hook.bytes.is_empty());
        assert!(hook.truncated);
    }

    #[test]
    fn accumulator_discards_oversized_status_requests_across_chunks() {
        let mut accumulator = HookAccumulator::default();
        let mut parser = vtepp::Parser::new();
        for chunk in [b"\x1bP$q".as_slice(), &[b'x'; 256], b"y"] {
            let mut actions = parser.parse(chunk);
            while let Some(action) = actions.next_action() {
                assert!(matches!(
                    accumulator.consume(action),
                    HookAccumulation::Pending
                ));
            }
        }
        let mut actions = parser.parse(b"\x1b\\");
        let HookAccumulation::Complete(hook) = accumulator.consume(actions.next_action().unwrap())
        else {
            panic!("expected a completed DCS hook");
        };
        assert!(hook.truncated);
        assert!(hook.bytes.is_empty());
    }
}
