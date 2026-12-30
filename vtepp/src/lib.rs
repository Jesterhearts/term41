//! Pull-based VTE parser for ANSI/DEC terminal escape sequences.
//!
//! Implements the standard VTE state machine as a lending pull parser. Feed
//! bytes via [`Parser::parse`] and pull [`Action`] values with
//! [`ParseStream::next_action`]. Because [`ParseStream`] lends from both the
//! input slice and the parser's own buffers, actions avoid per-sequence copies
//! of parameters and small OSC payloads.
//!
//! The hot path - scanning a contiguous run of printable ASCII bytes in the
//! parser's ground state - is dispatched through [`pulp`] so runtime CPU
//! detection picks AVX2 / SSE2 / scalar as available.

mod utf8_boundary;

use pulp::Simd;
pub use utf8_boundary::Utf8Boundary;
use vte_mode41::TextMode;

/// The wire spelling that ended an OSC string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscTerminator {
    Bell,
    Esc,
    C1,
}

const MAX_PARAMS: usize = 32;
const MAX_INTERMEDIATES: usize = 4;

/// Maximum payload the parser delivers for one OSC or APC string.
pub const MAX_OSC_LEN: usize = 32 * 1024 * 1024;

/// The prefix available when choosing a tighter limit for a large string.
pub const STRING_PREFIX_LEN: usize = 16 * 1024;

/// Maximum `string_buf` capacity kept across strings for reuse.
///
/// Small OSCs (titles, shell markers, hyperlinks, color queries) reuse one
/// buffer without reallocating, while large graphics or clipboard payloads
/// release their allocation once the dispatched action is dropped.
const STRING_REUSE_CAP: usize = 4 * 1024;

// With leading zeros, 5113; can start at the last byte of the command prefix.
// Keep the four remaining bytes and the full 16 KiB payload.
const CANCEL_OSC_PREFIX_LEN: usize = 2 * STRING_PREFIX_LEN + 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringKind {
    Osc,
    Apc,
}

// ---------------------------------------------------------------------------
// Params
// ---------------------------------------------------------------------------

/// Parsed parameters from a CSI or DCS sequence.
///
/// Parameters separated by `;` form distinct groups. Sub-parameters within a
/// group are separated by `:`. The iterator yields one `&[u16]` slice per
/// group.
#[derive(Debug, Clone, Copy)]
pub struct Params {
    values: [u16; MAX_PARAMS],
    len: u8,
    group_starts: [u8; MAX_PARAMS],
    num_groups: u8,
}

/// Iterator over parameter groups in a [`Params`] value.
pub struct ParamsIter<'a> {
    params: &'a Params,
    idx: u8,
}

impl Params {
    const EMPTY: Self = Self {
        values: [0; MAX_PARAMS],
        len: 0,
        group_starts: [0; MAX_PARAMS],
        num_groups: 0,
    };

    /// Return the number of semicolon-separated groups.
    pub fn len(&self) -> usize {
        self.num_groups as usize
    }

    /// Return whether there are no parameter groups.
    pub fn is_empty(&self) -> bool {
        self.num_groups == 0
    }

    /// Return the first value in a semicolon-separated group.
    pub fn group_first(
        &self,
        index: usize,
    ) -> Option<u16> {
        (index < self.len()).then(|| self.values[self.group_starts[index] as usize])
    }

    /// Return whether any group has colon-separated subparameters.
    pub fn has_subparams(&self) -> bool {
        self.len > self.num_groups
    }

    /// Return a parameter group by its zero-based index.
    pub fn get(
        &self,
        index: usize,
    ) -> Option<&[u16]> {
        if index >= self.len() {
            return None;
        }
        let start = self.group_starts[index] as usize;
        let end = if index + 1 < self.len() {
            self.group_starts[index + 1] as usize
        } else {
            self.len as usize
        };
        Some(&self.values[start..end])
    }

    /// Iterate over parameter groups, yielding one slice per `;`-separated
    /// group. Subparameters split by `:` stay inside the same yielded slice.
    pub fn iter(&self) -> ParamsIter<'_> {
        ParamsIter {
            params: self,
            idx: 0,
        }
    }
}

impl<'a> Iterator for ParamsIter<'a> {
    type Item = &'a [u16];

    fn next(&mut self) -> Option<Self::Item> {
        let group = self.params.get(self.idx as usize)?;
        self.idx += 1;
        Some(group)
    }
}

// ---------------------------------------------------------------------------
// Intermediates
// ---------------------------------------------------------------------------

/// Small inline buffer for intermediate bytes in escape sequences.
#[derive(Debug, Clone, Copy)]
pub struct Intermediates {
    bytes: [u8; MAX_INTERMEDIATES],
    len: u8,
}

impl Intermediates {
    const EMPTY: Self = Self {
        bytes: [0; MAX_INTERMEDIATES],
        len: 0,
    };

    /// Return the intermediate bytes in source order.
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

// ---------------------------------------------------------------------------
// Action
// ---------------------------------------------------------------------------

/// A single action produced by the parser.
///
/// Borrowed payloads live until the next call to [`ParseStream::next_action`]
/// or until the [`ParseStream`] is dropped.
#[derive(Debug)]
pub enum Action<'a> {
    /// A contiguous run of printable ASCII bytes (0x20..=0x7E), borrowed from
    /// the input buffer. Emitted by the SIMD scanner in the parser's ground
    /// state for the common case of a text run; callers can fast-path this
    /// without grapheme or width reasoning since every byte is width-1.
    PrintAscii(&'a [u8]),
    /// A contiguous run of validated UTF-8 text that includes at least one
    /// multi-byte codepoint. The payload may contain printable ASCII
    /// (0x20..=0x7E) intermixed with UTF-8 multi-byte sequences; it never
    /// contains C0 controls, DEL, or standalone C1 controls (0x80..=0x9F).
    ///
    /// Emitted by the SIMD text scanner when the current byte in
    /// the parser's ground state is a valid UTF-8 lead (0xC2..=0xF4). The
    /// scanner finds the extent of the text region using SIMD (stopping at
    /// C0/DEL), then validates UTF-8 structure via `std::str::from_utf8`
    /// (which is itself SIMD-optimized). The validated `&str` is zero-copy
    /// from the input buffer.
    ///
    /// Like [`Self::PrintAscii`], this leaves the parser in ground state.
    /// A caller can reparse an unused suffix starting at a character boundary.
    PrintText(&'a str),
    /// A single UTF-8 scalar reassembled in the parser's scalar buffer (or a
    /// replacement character for a disallowed C1 byte). Grapheme-cluster
    /// accumulation happens downstream where the previous cell's contents are
    /// known.
    Print(&'a str),
    /// A raw byte from 0x80 through 0xFF, emitted in 8-bit text mode or as
    /// fallback for invalid or incomplete UTF-8. This can include bytes
    /// 0x80 through 0x9F in eight-bit text mode or when a UTF-8 sequence
    /// fails validation with C1 controls enabled. In UTF-8 mode with C1
    /// disabled these bytes instead produce a replacement character.
    /// Also carries DEL (0x7F) in ground state so the caller can resolve it
    /// against the active 94- or 96-character GL designation.
    Print8Bit(u8),
    /// A C0 or C1 control character.
    Execute(u8),
    /// A complete CSI (Control Sequence Introducer) sequence.
    CsiDispatch {
        /// Parsed parameter groups borrowed from the parser.
        params: &'a Params,
        /// Intermediate bytes between parameters and the final byte.
        intermediates: Intermediates,
        /// Final byte of the CSI sequence.
        action: char,
    },
    /// A complete ESC sequence.
    EscDispatch {
        /// Intermediate bytes between ESC and the final byte.
        intermediates: Intermediates,
        /// Final byte of the ESC sequence.
        byte: u8,
    },
    /// A complete OSC (Operating System Command) string.
    ///
    /// The payload contains the raw bytes between the OSC introducer and its
    /// terminator (BEL or ST), with the terminator itself excluded. Unlike
    /// the DEC parser, this retains controls such as CR in the payload.
    /// Borrowed from the parser's string buffer until the next action.
    OscDispatch(&'a [u8], OscTerminator),
    /// An OSC was canceled or exceeded the string size limit.
    CancelOsc {
        /// Up to `2 * STRING_PREFIX_LEN + 4` bytes, possibly ending mid-field.
        prefix: &'a [u8],
        /// A control interrupted the string before any size or idle discard.
        interrupted: bool,
        /// The prefix contains the full payload up to the `ESC` of ST.
        payload_complete: bool,
    },
    /// A complete APC (Application Program Command) string.
    ///
    /// Used by the kitty graphics protocol (`ESC _ G ...`). Payload contains
    /// the raw bytes between the APC introducer and its terminator (ST).
    ApcDispatch(&'a [u8]),
    /// An APC was canceled or exceeded the string size limit.
    CancelApc {
        /// First byte of the payload, if one was received.
        identifier: Option<u8>,
    },
    /// Start of a DCS (Device Control String) - parameters and intermediates
    /// are available, mirroring CSI dispatch.
    Hook {
        /// Parsed DCS parameter groups borrowed from the parser.
        params: &'a Params,
        /// Intermediate bytes between parameters and the final byte.
        intermediates: Intermediates,
        /// Final byte of the DCS introducer.
        action: char,
    },
    /// A contiguous run of DCS passthrough data, borrowed from the input
    /// buffer. Produced both by the SIMD scanner for printable runs and by
    /// the scalar path for individual kept-control bytes.
    Put(&'a [u8]),
    /// End of a DCS string.
    Unhook,
    /// Drop a DCS payload without dispatching it.
    CancelDcs,
}

// ---------------------------------------------------------------------------
// RawAction (internal)
// ---------------------------------------------------------------------------

/// Compact scalar-path dispatch marker. State handlers leave multi-byte data
/// in `Parser`'s own buffers and return this tag so `ParseStream::next_action`
/// can lend references with the call lifetime without copying parameters or
/// string payloads.
#[derive(Debug, Clone, Copy)]
enum RawAction {
    /// A validated UTF-8 scalar stored in `utf8_buf[..utf8_len]`.
    PrintUtf8Buf,
    Print8Bit(u8),
    Execute(u8),
    CsiDispatch {
        action: char,
    },
    EscDispatch {
        byte: u8,
    },
    OscDispatch(OscTerminator),
    CancelInterruptedOsc {
        payload_complete: bool,
    },
    CancelDiscardedOsc,
    ApcDispatch,
    CancelApc {
        identifier: Option<u8>,
    },
    Hook {
        action: char,
    },
    /// Scalar dispatch of a single DCS passthrough byte (rare - C0 bytes kept
    /// inside DCS). `ParseStream` wraps this into a one-byte slice from the
    /// input buffer.
    PutByte,
    PutCharsetIntroducer(u8),
    Unhook,
    CancelDcs,
}

// ---------------------------------------------------------------------------
// SIMD scanner
// ---------------------------------------------------------------------------

/// Both scans stop at C0 controls and DEL. Candidate text also allows high
/// bytes so UTF-8 validation can distinguish C1 controls from continuations.
struct ScanRun<'a, const ALLOW_HIGH: bool>(&'a [u8]);

impl<const ALLOW_HIGH: bool> pulp::WithSimd for ScanRun<'_, ALLOW_HIGH> {
    type Output = usize;

    #[inline(always)]
    fn with_simd<S: Simd>(
        self,
        simd: S,
    ) -> usize {
        let data = self.0;
        let lanes = S::U8_LANES;
        let base = simd.splat_u8s(0x20);

        let mut i = 0;
        while i + lanes <= data.len() {
            // SAFETY: `i + lanes <= data.len()` guarantees the range
            // `[data.as_ptr().add(i), data.as_ptr().add(i + lanes))` is
            // in-bounds for reads. `read_unaligned` removes any alignment
            // requirement, and `S::u8s: Pod` accepts every possible byte
            // pattern.
            let chunk: S::u8s =
                unsafe { core::ptr::read_unaligned(data.as_ptr().add(i) as *const S::u8s) };
            let stop = if ALLOW_HIGH {
                let is_c0 = simd.less_than_u8s(chunk, base);
                let is_del = simd.equal_u8s(chunk, simd.splat_u8s(0x7F));
                simd.or_m8s(is_c0, is_del)
            } else {
                // Wrapping subtraction maps printable ASCII to 0..0x5F.
                let diff = simd.sub_u8s(chunk, base);
                simd.greater_than_or_equal_u8s(diff, simd.splat_u8s(0x5F))
            };
            let first = simd.first_true_m8s(stop);
            if first < lanes {
                return i + first;
            }
            i += lanes;
        }

        while i < data.len() {
            let b = data[i];
            if b < 0x20 || b == 0x7F || (!ALLOW_HIGH && b >= 0x80) {
                return i;
            }
            i += 1;
        }
        data.len()
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum HeaderKind {
    Csi,
    Dcs,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum HeaderPhase {
    Entry,
    Param,
    Intermediate,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Ground,
    Utf8,
    Escape,
    EscapeIntermediate,
    Header(HeaderKind, HeaderPhase),
    CsiIgnore,
    DcsPassthrough,
    DcsIgnore,
    OscString,
    ApcString,
    SosPmApcString,
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// Pull-based VTE parser.
///
/// Maintains state across calls to [`parse`](Self::parse) so sequences split
/// across buffer boundaries are handled correctly.
#[derive(Debug)]
pub struct Parser {
    arch: pulp::Arch,
    state: State,
    text_mode: TextMode,

    // Parameter builder.
    params: Params,
    param_current: u16,
    param_started: bool,

    // Intermediate bytes.
    intermediates: Intermediates,

    // Buffered Execute byte deferred until after an exit action is emitted.
    pending_execute: Option<u8>,

    // Buffered byte to be reprocessed after aborting an in-flight UTF-8
    // sequence. Keeps control flow in the main stream loop rather than
    // recursing through `process_byte`.
    pending_byte: Option<u8>,
    string_utf8: Utf8Boundary,
    accept_c1: bool,

    // UTF-8 decoder.
    utf8_buf: [u8; 4],
    utf8_len: u8,
    utf8_fallback_next: u8,
    utf8_needed: u8,

    string_buf: Vec<u8>,
    string_limit: usize,
    command_limit: Option<fn(StringKind, &[u8]) -> usize>,
    escaping_string: Option<State>,
    dcs_charset_restore: bool,
    string_storage: StringStorage,
}

#[derive(Debug, Default)]
enum StringStorage {
    /// Idle or actively accumulating bytes into `Parser::string_buf`.
    #[default]
    Active,
    /// Open OSC discarded on overflow or timeout; retains only the cancel
    /// prefix.
    DiscardedOsc(Box<[u8]>),
    /// Open APC discarded on overflow or timeout; retains only the leading
    /// byte.
    DiscardedApc(Option<u8>),
    /// A dispatched OSC, APC, or interrupted OSC cancellation is borrowing
    /// `Parser::string_buf`. Released on the next pull or when `ParseStream`
    /// drops.
    DispatchedBuf,
    /// A dispatched `CancelOsc` is borrowing a previously discarded prefix.
    /// Dropped on the next pull or when `ParseStream` drops.
    DispatchedDiscardedOsc(Box<[u8]>),
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// Create a parser in ground state with UTF-8 text mode enabled.
    pub fn new() -> Self {
        Self {
            arch: pulp::Arch::new(),
            state: State::Ground,
            text_mode: TextMode::Utf8,
            params: Params::EMPTY,
            param_current: 0,
            param_started: false,
            intermediates: Intermediates::EMPTY,
            pending_execute: None,
            pending_byte: None,
            string_utf8: Utf8Boundary::default(),
            accept_c1: true,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_fallback_next: 0,
            utf8_needed: 0,
            string_buf: Vec::new(),
            string_limit: MAX_OSC_LEN,
            command_limit: None,
            escaping_string: None,
            dcs_charset_restore: false,
            string_storage: StringStorage::Active,
        }
    }

    /// Choose a command-specific payload limit once a string grows past
    /// STRING_PREFIX_LEN bytes. The chooser receives exactly that prefix.
    /// Limits are clamped to STRING_PREFIX_LEN..=MAX_OSC_LEN.
    pub fn with_command_limit(
        text_mode: TextMode,
        limit: fn(StringKind, &[u8]) -> usize,
    ) -> Self {
        Self {
            command_limit: Some(limit),
            string_limit: STRING_PREFIX_LEN,
            ..Self::with_text_mode(text_mode)
        }
    }

    /// True while an unfinished OSC or APC can still produce a payload.
    pub fn receiving_string(&self) -> bool {
        self.pending_string().is_some()
    }

    /// True while an OSC is open, even if its payload has been discarded.
    pub fn has_pending_osc(&self) -> bool {
        self.escaping_string.unwrap_or(self.state) == State::OscString
    }

    /// True when an OSC payload is buffered and ESC has ended it.
    /// The parser still needs the following backslash to dispatch the OSC.
    #[inline]
    pub fn osc_payload_complete(&self) -> bool {
        self.escaping_string == Some(State::OscString)
            && matches!(self.string_storage, StringStorage::Active)
    }

    /// Borrow the bytes received so far for an unfinished OSC or APC.
    pub fn pending_string(&self) -> Option<(StringKind, &[u8])> {
        if !matches!(self.string_storage, StringStorage::Active) {
            return None;
        }
        let kind = match self.escaping_string.unwrap_or(self.state) {
            State::OscString => StringKind::Osc,
            State::ApcString => StringKind::Apc,
            _ => return None,
        };
        Some((kind, &self.string_buf))
    }

    /// Borrow the prefix retained for an open, discarded OSC.
    /// The cancellation action carries this same prefix when the OSC ends.
    pub fn discarded_osc_prefix(&self) -> Option<&[u8]> {
        match &self.string_storage {
            StringStorage::DiscardedOsc(prefix) => Some(prefix),
            _ => None,
        }
    }

    /// Release the payload while preserving UTF-8 and terminator state.
    /// The usual cancellation action follows at the end of the string.
    pub fn discard_string(&mut self) {
        if let Some((kind, data)) = self.pending_string() {
            self.string_storage = match kind {
                StringKind::Osc => StringStorage::DiscardedOsc(cancel_osc_prefix(data).into()),
                StringKind::Apc => StringStorage::DiscardedApc(data.first().copied()),
            };
            self.string_buf = Vec::new();
        }
    }

    fn release_string_buf(&mut self) {
        if self.string_buf.capacity() > STRING_REUSE_CAP {
            self.string_buf = Vec::new();
        } else {
            self.string_buf.clear();
        }
    }

    #[inline]
    fn cleanup_dispatched_string(&mut self) {
        match self.string_storage {
            StringStorage::DispatchedBuf => {
                self.string_storage = StringStorage::Active;
                self.release_string_buf();
            }
            StringStorage::DispatchedDiscardedOsc(_) => {
                self.string_storage = StringStorage::Active;
            }
            StringStorage::Active
            | StringStorage::DiscardedOsc(_)
            | StringStorage::DiscardedApc(_) => {}
        }
    }

    fn append_string(
        &mut self,
        bytes: &[u8],
    ) {
        if !matches!(self.string_storage, StringStorage::Active) {
            return;
        }
        let mut bytes = bytes;
        if self.string_limit == STRING_PREFIX_LEN
            && bytes.len() > STRING_PREFIX_LEN - self.string_buf.len()
        {
            let (prefix, rest) = bytes.split_at(STRING_PREFIX_LEN - self.string_buf.len());
            self.string_buf.extend_from_slice(prefix);
            bytes = rest;
            let kind = if self.state == State::OscString {
                StringKind::Osc
            } else {
                StringKind::Apc
            };
            let limit = self.command_limit.expect("prefix limit requires a chooser");
            self.string_limit = limit(kind, &self.string_buf).clamp(STRING_PREFIX_LEN, MAX_OSC_LEN);
        }
        if bytes.len() > self.string_limit - self.string_buf.len() {
            // This run may contain the identifying fields as well as the
            // excess payload. Stop at the command limit so the retained
            // prefix is the same across read splits.
            let prefix_limit = if self.state == State::OscString {
                self.string_limit.min(CANCEL_OSC_PREFIX_LEN)
            } else {
                1
            };
            let prefix_remaining = prefix_limit.saturating_sub(self.string_buf.len());
            self.string_buf
                .extend_from_slice(&bytes[..bytes.len().min(prefix_remaining)]);
            self.discard_string();
            return;
        }
        // Geometric growth can otherwise almost double the payload budget.
        if self.string_buf.capacity().saturating_mul(2) > self.string_limit
            && bytes.len() > self.string_buf.capacity() - self.string_buf.len()
        {
            self.string_buf
                .reserve_exact(self.string_limit - self.string_buf.len());
        }
        self.string_buf.extend_from_slice(bytes);
    }

    /// Parse a chunk of bytes, returning a lending stream of actions.
    ///
    /// The parser retains state between calls so multi-byte sequences that
    /// span buffer boundaries are handled correctly.
    pub fn parse<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> ParseStream<'a> {
        self.cleanup_dispatched_string();
        ParseStream {
            parser: self,
            data,
            pos: 0,
            text_scan_end: 0,
        }
    }

    /// Current high-byte text interpretation mode.
    pub fn text_mode(&self) -> TextMode {
        self.text_mode
    }

    /// Whether the parser has buffered work it can process without more input.
    pub fn has_buffered_work(&self) -> bool {
        self.pending_execute.is_some()
            || self.pending_byte.is_some()
            || self.utf8_fallback_next != 0
    }

    /// Make an incomplete UTF-8 sequence available as legacy graphic bytes.
    /// Drain the resulting actions with `parse(&[])`. Call only at stream EOF.
    pub fn finish_input(&mut self) -> bool {
        if self.state != State::Utf8 {
            return false;
        }
        self.state = State::Ground;
        self.utf8_fallback_next = 1;
        true
    }

    /// Start a parser with this encoding and no pending escape or text bytes.
    pub fn with_text_mode(text_mode: TextMode) -> Self {
        Self {
            text_mode,
            ..Self::new()
        }
    }

    // -- dispatch helpers ---------------------------------------------------

    fn finalize_params(&mut self) {
        if self.param_started && (self.params.len as usize) < MAX_PARAMS {
            self.params.values[self.params.len as usize] = self.param_current;
            self.params.len += 1;
            self.param_started = false;
        }
    }

    fn esc_dispatch(
        &mut self,
        byte: u8,
    ) -> RawAction {
        let intermediates = self.intermediates.as_slice();
        if intermediates == b"%"
            && let Some(mode) = TextMode::from_docs_final(byte)
        {
            self.text_mode = mode;
        } else if intermediates.is_empty() && byte == b'c' {
            self.text_mode = TextMode::Utf8;
        }
        RawAction::EscDispatch { byte }
    }

    fn csi_dispatch(
        &mut self,
        action: char,
    ) -> RawAction {
        self.finalize_params();
        RawAction::CsiDispatch { action }
    }

    // -- builder helpers ----------------------------------------------------

    fn clear_params(&mut self) {
        self.params.len = 0;
        self.params.num_groups = 0;
        self.param_current = 0;
        self.param_started = false;
        self.intermediates.len = 0;
    }

    fn add_param_digit(
        &mut self,
        digit: u8,
    ) {
        if (self.params.len as usize) >= MAX_PARAMS {
            return;
        }
        if !self.param_started {
            self.param_started = true;
            self.params.group_starts[0] = 0;
            self.params.num_groups = 1;
        }
        self.param_current = self
            .param_current
            .saturating_mul(10)
            .saturating_add(digit as u16);
    }

    fn finish_param_group(&mut self) {
        if (self.params.len as usize) >= MAX_PARAMS {
            return;
        }
        if !self.param_started {
            self.param_started = true;
            self.params.group_starts[0] = 0;
            self.params.num_groups = 1;
        }
        self.params.values[self.params.len as usize] = self.param_current;
        self.params.len += 1;
        self.param_current = 0;
        if (self.params.len as usize) < MAX_PARAMS {
            self.params.group_starts[self.params.num_groups as usize] = self.params.len;
            self.params.num_groups += 1;
        }
    }

    fn finish_subparam(&mut self) {
        if (self.params.len as usize) >= MAX_PARAMS {
            return;
        }
        if !self.param_started {
            self.param_started = true;
            self.params.group_starts[0] = 0;
            self.params.num_groups = 1;
        }
        self.params.values[self.params.len as usize] = self.param_current;
        self.params.len += 1;
        self.param_current = 0;
    }

    fn collect_intermediate(
        &mut self,
        byte: u8,
    ) {
        if (self.intermediates.len as usize) < MAX_INTERMEDIATES {
            self.intermediates.bytes[self.intermediates.len as usize] = byte;
            self.intermediates.len += 1;
        }
    }

    // -- exit actions -------------------------------------------------------

    fn exit_action(&mut self) -> Option<RawAction> {
        self.finish_string(Some(OscTerminator::C1))
    }

    fn finish_string(
        &mut self,
        terminator: Option<OscTerminator>,
    ) -> Option<RawAction> {
        let escaped = self.escaping_string.take();
        let state = escaped.unwrap_or(self.state);
        self.reset_string_utf8();
        if self.command_limit.is_some() {
            self.string_limit = STRING_PREFIX_LEN;
        }
        match std::mem::take(&mut self.string_storage) {
            StringStorage::DiscardedOsc(prefix) => {
                self.string_storage = StringStorage::DispatchedDiscardedOsc(prefix);
                return Some(RawAction::CancelDiscardedOsc);
            }
            StringStorage::DiscardedApc(identifier) => {
                return Some(RawAction::CancelApc { identifier });
            }
            StringStorage::Active => {}
            StringStorage::DispatchedBuf | StringStorage::DispatchedDiscardedOsc(_) => {
                unreachable!("dispatched string must be cleaned up before processing bytes")
            }
        }
        match (state, terminator) {
            (State::DcsPassthrough, Some(_)) => Some(RawAction::Unhook),
            (State::DcsPassthrough, None) => Some(RawAction::CancelDcs),
            (State::OscString, Some(terminator)) => {
                self.string_storage = StringStorage::DispatchedBuf;
                Some(RawAction::OscDispatch(terminator))
            }
            (State::OscString, None) => {
                let payload_complete =
                    escaped.is_some() && self.string_buf.len() <= CANCEL_OSC_PREFIX_LEN;
                self.string_storage = StringStorage::DispatchedBuf;
                Some(RawAction::CancelInterruptedOsc { payload_complete })
            }
            (State::ApcString, Some(_)) => {
                self.string_storage = StringStorage::DispatchedBuf;
                Some(RawAction::ApcDispatch)
            }
            (State::ApcString, None) => {
                let identifier = self.string_buf.first().copied();
                self.release_string_buf();
                Some(RawAction::CancelApc { identifier })
            }
            _ => None,
        }
    }

    fn reset_string_utf8(&mut self) {
        self.string_utf8 = Utf8Boundary::default();
    }

    // -- main dispatch ------------------------------------------------------

    fn process_byte(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        if let Some(state) = self.escaping_string {
            if byte == b'\\' {
                self.state = State::Ground;
                return self.finish_string(Some(OscTerminator::Esc));
            }
            if state == State::DcsPassthrough
                && self.dcs_charset_restore
                && matches!(byte, b'(' | b')')
            {
                self.escaping_string = None;
                self.state = state;
                return Some(RawAction::PutCharsetIntroducer(byte));
            }
            if let Some(cancel) = self.finish_string(None) {
                self.pending_byte = Some(byte);
                return Some(cancel);
            }
        }
        // Handle UTF-8 continuation bytes before anywhere transitions.
        if self.state == State::Utf8 {
            if byte & 0xC0 == 0x80 {
                return self.utf8(byte);
            }
            // Not a continuation byte - abort the sequence and reprocess.
            self.pending_byte = Some(byte);
            return Some(self.start_utf8_fallback());
        }

        // 7-bit anywhere transitions. CAN/SUB/ESC are 7-bit controls that
        // fire regardless of state - including string states, because
        // that's how 7-bit hosts terminate an OSC/DCS (ESC \ sequence).
        match byte {
            0x18 | 0x1A => {
                let exit = self.finish_string(None);
                self.state = State::Ground;
                if let Some(exit) = exit {
                    self.pending_execute = Some(byte);
                    return Some(exit);
                }
                return Some(RawAction::Execute(byte));
            }
            0x1B => {
                if matches!(
                    self.state,
                    State::OscString
                        | State::ApcString
                        | State::DcsPassthrough
                        | State::DcsIgnore
                        | State::SosPmApcString
                ) {
                    self.escaping_string = Some(self.state);
                }
                self.clear_params();
                self.state = State::Escape;
                return None;
            }
            _ => {}
        }

        // String payloads can contain UTF-8 continuation bytes in the C1
        // range. Treat 0x9C as ST only when it is not continuing a code point.
        let in_string_state = matches!(
            self.state,
            State::OscString
                | State::ApcString
                | State::DcsPassthrough
                | State::DcsIgnore
                | State::SosPmApcString,
        );
        if in_string_state {
            let continuation =
                self.text_mode == TextMode::Utf8 && self.string_utf8.continuation(byte);
            if self.accept_c1 && byte == 0x9C && !continuation {
                let exit = self.exit_action();
                self.state = State::Ground;
                return exit;
            }
        } else if self.accept_c1 {
            match byte {
                0x90 => {
                    let exit = self.exit_action();
                    self.clear_params();
                    self.state = State::Header(HeaderKind::Dcs, HeaderPhase::Entry);
                    return exit;
                }
                0x9B => {
                    let exit = self.exit_action();
                    self.clear_params();
                    self.state = State::Header(HeaderKind::Csi, HeaderPhase::Entry);
                    return exit;
                }
                0x9C => {
                    let exit = self.exit_action();
                    self.state = State::Ground;
                    return exit;
                }
                0x9D => {
                    let exit = self.exit_action();
                    self.state = State::OscString;
                    return exit;
                }
                0x98 | 0x9E => {
                    let exit = self.exit_action();
                    self.state = State::SosPmApcString;
                    return exit;
                }
                0x9F => {
                    let exit = self.exit_action();
                    self.state = State::ApcString;
                    return exit;
                }
                0x80..=0x8F | 0x91..=0x97 | 0x99 | 0x9A => {
                    let exit = self.exit_action();
                    self.state = State::Ground;
                    if let Some(exit) = exit {
                        self.pending_execute = Some(byte);
                        return Some(exit);
                    }
                    return Some(RawAction::Execute(byte));
                }
                _ => {}
            }
        }

        // State-specific handling.
        match self.state {
            State::Ground => self.ground(byte),
            State::Utf8 => unreachable!(),
            State::Escape => self.escape(byte),
            State::EscapeIntermediate => self.escape_intermediate(byte),
            State::Header(kind, phase) => self.control_header(kind, phase, byte),
            State::CsiIgnore => self.csi_ignore(byte),
            State::DcsPassthrough => self.dcs_passthrough(byte),
            State::DcsIgnore => None,
            State::OscString => self.osc_string(byte),
            State::ApcString => self.apc_string(byte),
            State::SosPmApcString => self.sos_pm_apc(byte),
        }
    }

    // -- state handlers -----------------------------------------------------

    fn ground(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => Some(RawAction::Execute(byte)),
            // Printable ASCII is handled by the SIMD scanner in ParseStream; if
            // we somehow reach it on the scalar path (e.g. after a state
            // transition leaves us on an already-scanned boundary) store it in
            // `utf8_buf` so the branch remains correct.
            0x20..=0x7E => {
                self.utf8_buf[0] = byte;
                self.utf8_len = 1;
                Some(RawAction::PrintUtf8Buf)
            }
            0x80..=0xC1 | 0xF5..=0xFF => Some(RawAction::Print8Bit(byte)),
            0x7F => Some(RawAction::Print8Bit(byte)),
            0xC2..=0xDF => {
                if self.text_mode == TextMode::EightBit {
                    return Some(RawAction::Print8Bit(byte));
                }
                self.utf8_buf[0] = byte;
                self.utf8_len = 1;
                self.utf8_needed = 2;
                self.state = State::Utf8;
                None
            }
            0xE0..=0xEF => {
                if self.text_mode == TextMode::EightBit {
                    return Some(RawAction::Print8Bit(byte));
                }
                self.utf8_buf[0] = byte;
                self.utf8_len = 1;
                self.utf8_needed = 3;
                self.state = State::Utf8;
                None
            }
            0xF0..=0xF4 => {
                if self.text_mode == TextMode::EightBit {
                    return Some(RawAction::Print8Bit(byte));
                }
                self.utf8_buf[0] = byte;
                self.utf8_len = 1;
                self.utf8_needed = 4;
                self.state = State::Utf8;
                None
            }
            _ => None,
        }
    }

    fn utf8(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        self.utf8_buf[self.utf8_len as usize] = byte;
        self.utf8_len += 1;
        if self.utf8_len == self.utf8_needed {
            self.state = State::Ground;
            if std::str::from_utf8(&self.utf8_buf[..self.utf8_len as usize]).is_ok() {
                Some(RawAction::PrintUtf8Buf)
            } else {
                Some(self.start_utf8_fallback())
            }
        } else {
            None
        }
    }

    fn start_utf8_fallback(&mut self) -> RawAction {
        self.state = State::Ground;
        self.utf8_fallback_next = if self.utf8_len > 1 { 2 } else { 0 };
        RawAction::Print8Bit(self.utf8_buf[0])
    }

    fn next_utf8_fallback_byte(&mut self) -> Option<u8> {
        // Zero is inactive; otherwise the index is stored one-based so EOF
        // can replay the first byte as well.
        if self.utf8_fallback_next == 0 {
            return None;
        }
        let byte = self.utf8_buf[(self.utf8_fallback_next - 1) as usize];
        if self.utf8_fallback_next == self.utf8_len {
            self.utf8_fallback_next = 0;
        } else {
            self.utf8_fallback_next += 1;
        }
        // Buffered continuation bytes were text, even in C1 mode.
        Some(byte)
    }

    fn escape(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => Some(RawAction::Execute(byte)),
            0x20..=0x2F => {
                self.collect_intermediate(byte);
                self.state = State::EscapeIntermediate;
                None
            }
            0x30..=0x4F | 0x51..=0x57 | 0x59 | 0x5A | 0x5C | 0x60..=0x7E => {
                self.state = State::Ground;
                Some(self.esc_dispatch(byte))
            }
            0x50 => {
                self.clear_params();
                self.state = State::Header(HeaderKind::Dcs, HeaderPhase::Entry);
                None
            }
            0x58 | 0x5E => {
                self.state = State::SosPmApcString;
                None
            }
            0x5F => {
                self.state = State::ApcString;
                None
            }
            0x5B => {
                self.clear_params();
                self.state = State::Header(HeaderKind::Csi, HeaderPhase::Entry);
                None
            }
            0x5D => {
                self.state = State::OscString;
                None
            }
            0x7F => None,
            _ => None,
        }
    }

    fn escape_intermediate(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => Some(RawAction::Execute(byte)),
            0x20..=0x2F => {
                self.collect_intermediate(byte);
                None
            }
            0x30..=0x7E => {
                self.state = State::Ground;
                Some(self.esc_dispatch(byte))
            }
            0x7F => None,
            _ => None,
        }
    }

    fn control_header(
        &mut self,
        kind: HeaderKind,
        phase: HeaderPhase,
        byte: u8,
    ) -> Option<RawAction> {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => {
                (kind == HeaderKind::Csi).then_some(RawAction::Execute(byte))
            }
            0x20..=0x2F => {
                self.collect_intermediate(byte);
                self.state = State::Header(kind, HeaderPhase::Intermediate);
                None
            }
            0x40..=0x7E => {
                // Each separator starts another value, even if empty.
                let overflow = self.params.len as usize >= MAX_PARAMS;
                match kind {
                    HeaderKind::Csi => {
                        self.state = State::Ground;
                        (!overflow).then(|| self.csi_dispatch(char::from(byte)))
                    }
                    HeaderKind::Dcs if overflow => {
                        self.state = State::DcsIgnore;
                        None
                    }
                    HeaderKind::Dcs => Some(self.dcs_hook(byte)),
                }
            }
            // Private markers are valid only at entry and share the
            // intermediate buffer.
            0x30..=0x3F => {
                if phase == HeaderPhase::Intermediate
                    || (byte >= b'<' && phase != HeaderPhase::Entry)
                {
                    self.state = match kind {
                        HeaderKind::Csi => State::CsiIgnore,
                        HeaderKind::Dcs => State::DcsIgnore,
                    };
                    return None;
                }
                match byte {
                    b'0'..=b'9' => self.add_param_digit(byte - b'0'),
                    b':' => self.finish_subparam(),
                    b';' => self.finish_param_group(),
                    _ => self.collect_intermediate(byte),
                }
                self.state = State::Header(kind, HeaderPhase::Param);
                None
            }
            _ => None,
        }
    }

    fn csi_ignore(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => Some(RawAction::Execute(byte)),
            0x20..=0x3F => None,
            0x40..=0x7E => {
                self.state = State::Ground;
                None
            }
            _ => None,
        }
    }

    fn dcs_hook(
        &mut self,
        byte: u8,
    ) -> RawAction {
        self.finalize_params();
        // DECRSTS carries literal character-set designations. Keep them
        // inside this DCS until it terminates, including across reads.
        self.dcs_charset_restore = byte == b'p'
            && self.intermediates.as_slice() == b"$"
            && self.params.group_first(0) == Some(1);
        self.state = State::DcsPassthrough;
        RawAction::Hook {
            action: char::from(byte),
        }
    }

    fn dcs_passthrough(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        match byte {
            // Printable ASCII is batched by the SIMD scanner; this arm covers
            // the scalar boundary case where ParseStream calls into here with a
            // non-printable-but-kept byte. Emit PutByte so the stream can wrap
            // it in a one-byte slice of the input buffer.
            0x00..=0x17 | 0x19 | 0x1C..=0x1F | 0x20..=0x7E | 0x80..=0xFF => {
                Some(RawAction::PutByte)
            }
            _ => None,
        }
    }

    fn osc_string(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        match byte {
            // BEL terminates the OSC string (xterm extension, widely
            // supported).
            0x07 => {
                let exit = self.finish_string(Some(OscTerminator::Bell));
                self.state = State::Ground;
                exit
            }
            _ => {
                self.append_string(&[byte]);
                None
            }
        }
    }

    fn apc_string(
        &mut self,
        byte: u8,
    ) -> Option<RawAction> {
        self.append_string(&[byte]);
        None
    }

    fn sos_pm_apc(
        &mut self,
        _byte: u8,
    ) -> Option<RawAction> {
        None
    }
}

// ---------------------------------------------------------------------------
// ParseStream
// ---------------------------------------------------------------------------

/// Lending pull stream over actions produced by parsing a byte slice.
///
/// Returned by [`Parser::parse`]. Each call to [`next_action`](Self::next_action) yields an
/// [`Action`] whose borrowed payloads remain valid until the next pull or until
/// the stream is dropped.
pub struct ParseStream<'a> {
    parser: &'a mut Parser,
    data: &'a [u8],
    pos: usize,
    text_scan_end: usize,
}

impl Drop for ParseStream<'_> {
    fn drop(&mut self) {
        self.parser.cleanup_dispatched_string();
    }
}

fn cancel_osc_prefix(data: &[u8]) -> &[u8] {
    &data[..data.len().min(CANCEL_OSC_PREFIX_LEN)]
}

impl<'a> ParseStream<'a> {
    /// Pull the next action from the input slice.
    pub fn next_action(&mut self) -> Option<Action<'_>> {
        self.parser.cleanup_dispatched_string();

        if let Some(byte) = self.parser.pending_execute.take() {
            return Some(Action::Execute(byte));
        }

        loop {
            if let Some(byte) = self.parser.next_utf8_fallback_byte() {
                return Some(self.convert_raw(RawAction::Print8Bit(byte)));
            }
            if let Some(byte) = self.parser.pending_byte.take() {
                if let Some(raw) = self.parser.process_byte(byte) {
                    return Some(self.convert_raw(raw));
                }
                continue;
            }

            if self.pos < self.data.len() {
                let first = self.data[self.pos];

                // Ground fast path: check the first byte before paying for
                // SIMD target-feature dispatch so control and ESC bytes skip
                // directly to the scalar state machine.
                if self.parser.state == State::Ground && (0x20..=0x7E).contains(&first) {
                    let start = self.pos;
                    let n = self
                        .parser
                        .arch
                        .dispatch(ScanRun::<false>(&self.data[start..]));
                    debug_assert!(n > 0);
                    self.pos += n;
                    return Some(Action::PrintAscii(&self.data[start..start + n]));
                }

                // SIMD text fast path: when the current byte in Ground state is
                // a valid UTF-8 lead (0xC2..=0xF4), find the extent of the
                // candidate region (everything up to the first C0 control or
                // DEL), then validate UTF-8 structure with std::str::from_utf8
                // (itself SIMD-optimized). This disambiguates standalone C1
                // bytes (0x80..=0x9F, rejected as invalid UTF-8) from valid
                // continuation bytes for free.
                if self.parser.state == State::Ground
                    && self.parser.text_mode == TextMode::Utf8
                    && matches!(first, 0xC2..=0xF4)
                {
                    // Reuse the scan across validation errors. UTF-8 validation
                    // stops at the first error, so invalid input cannot force
                    // repeated scans of the rest of the chunk.
                    if self.pos >= self.text_scan_end {
                        self.text_scan_end = self.pos
                            + self
                                .parser
                                .arch
                                .dispatch(ScanRun::<true>(&self.data[self.pos..]));
                    }
                    if self.pos < self.text_scan_end {
                        let candidate = &self.data[self.pos..self.text_scan_end];
                        let valid_len = match std::str::from_utf8(candidate) {
                            Ok(s) => s.len(),
                            Err(e) => e.valid_up_to(),
                        };
                        if valid_len > 0 {
                            // SAFETY: `candidate` is exactly
                            // `data[pos..text_scan_end]`, and
                            // `str::from_utf8(candidate)` reported
                            // `valid_len > 0` valid bytes at the start of that
                            // slice. Therefore `data[pos..pos + valid_len]` is
                            // valid UTF-8 and remains inside `self.data`.
                            let s = unsafe {
                                std::str::from_utf8_unchecked(
                                    &self.data[self.pos..self.pos + valid_len],
                                )
                            };
                            self.pos += valid_len;
                            return Some(Action::PrintText(s));
                        }
                    }
                }

                // Inline image payloads in OSC and APC are often printable
                // ASCII. Leave non-printable bytes to the state machine for
                // termination and UTF-8 handling.
                if matches!(self.parser.state, State::OscString | State::ApcString)
                    && (0x20..=0x7E).contains(&first)
                {
                    let start = self.pos;
                    let n = self
                        .parser
                        .arch
                        .dispatch(ScanRun::<false>(&self.data[start..]));
                    debug_assert!(n > 0);
                    let buf = &self.data[start..start + n];
                    self.parser.reset_string_utf8();
                    self.parser.append_string(buf);
                    self.pos += n;
                    continue;
                }

                // DCS passthrough fast path: sixel streams are dominantly
                // 0x3F..=0x7E so the same printable range covers the bulk. The
                // scalar path handles the kept-C0 bytes that fall outside it.
                if self.parser.state == State::DcsPassthrough && (0x20..=0x7E).contains(&first) {
                    let start = self.pos;
                    let n = self
                        .parser
                        .arch
                        .dispatch(ScanRun::<false>(&self.data[start..]));
                    debug_assert!(n > 0);
                    self.parser.reset_string_utf8();
                    self.pos += n;
                    return Some(Action::Put(&self.data[start..start + n]));
                }
            }

            let byte = *self.data.get(self.pos)?;
            self.pos += 1;
            if let Some(raw) = self.parser.process_byte(byte) {
                return Some(self.convert_raw(raw));
            }
        }
    }

    /// Restore UTF-8 when the host applies a terminal reset.
    pub fn reset_text_encoding(&mut self) {
        self.parser.text_mode = TextMode::Utf8;
    }

    /// Choose whether raw C1 bytes are controls on subsequent pulls.
    /// Valid UTF-8 continuation bytes are text regardless of this setting.
    pub fn set_accept_c1(
        &mut self,
        accept: bool,
    ) {
        self.parser.accept_c1 = accept;
    }

    /// Number of input bytes consumed so far.
    pub fn tell(&self) -> usize {
        self.pos
    }

    /// Finish this stream, releasing any dispatched string buffer, and return
    /// the number of input bytes consumed.
    pub fn finish(self) -> usize {
        self.pos
    }

    fn convert_raw(
        &self,
        raw: RawAction,
    ) -> Action<'_> {
        match raw {
            RawAction::PrintUtf8Buf => Action::Print(
                std::str::from_utf8(&self.parser.utf8_buf[..self.parser.utf8_len as usize])
                    .expect("validated UTF-8 buffer"),
            ),
            // A standalone continuation byte is neither text nor a control
            // when the application has selected seven-bit controls.
            RawAction::Print8Bit(0x80..=0x9f)
                if !self.parser.accept_c1 && self.parser.text_mode == TextMode::Utf8 =>
            {
                Action::Print("\u{fffd}")
            }
            RawAction::Print8Bit(b) => Action::Print8Bit(b),
            RawAction::Execute(b) => Action::Execute(b),
            RawAction::CsiDispatch { action } => Action::CsiDispatch {
                params: &self.parser.params,
                intermediates: self.parser.intermediates,
                action,
            },
            RawAction::EscDispatch { byte } => Action::EscDispatch {
                intermediates: self.parser.intermediates,
                byte,
            },
            RawAction::OscDispatch(terminator) => {
                Action::OscDispatch(&self.parser.string_buf, terminator)
            }
            RawAction::CancelInterruptedOsc { payload_complete } => Action::CancelOsc {
                prefix: cancel_osc_prefix(&self.parser.string_buf),
                interrupted: true,
                payload_complete,
            },
            RawAction::CancelDiscardedOsc => {
                let StringStorage::DispatchedDiscardedOsc(prefix) = &self.parser.string_storage
                else {
                    unreachable!("discarded OSC prefix must be retained until cancellation")
                };
                Action::CancelOsc {
                    prefix,
                    interrupted: false,
                    payload_complete: false,
                }
            }
            RawAction::ApcDispatch => Action::ApcDispatch(&self.parser.string_buf),
            RawAction::CancelApc { identifier } => Action::CancelApc { identifier },
            RawAction::Hook { action } => Action::Hook {
                params: &self.parser.params,
                intermediates: self.parser.intermediates,
                action,
            },
            // The byte that produced this was at self.pos - 1.
            RawAction::PutByte => Action::Put(&self.data[self.pos - 1..self.pos]),
            RawAction::PutCharsetIntroducer(b'(') => Action::Put(b"\x1b("),
            RawAction::PutCharsetIntroducer(_) => Action::Put(b"\x1b)"),
            RawAction::Unhook => Action::Unhook,
            RawAction::CancelDcs => Action::CancelDcs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_boundaries_match_byte_rules_in_vectors_and_tails() {
        let arch = pulp::Arch::new();
        let mut data = [b' '; 79];
        for index in 0..data.len() {
            for byte in 0..=u8::MAX {
                data[index] = byte;
                let end = |stop| if stop { index } else { data.len() };
                assert_eq!(
                    arch.dispatch(ScanRun::<false>(&data)),
                    end(!(32..=126).contains(&byte))
                );
                assert_eq!(
                    arch.dispatch(ScanRun::<true>(&data)),
                    end(byte.is_ascii_control())
                );
            }
            data[index] = b' ';
        }
    }

    #[test]
    fn csi_parameter_limit_includes_empty_trailing_values() {
        let full = vec!["1"; MAX_PARAMS].join(":");
        let input = format!("\x1b[{full}m");
        let mut parser = Parser::new();
        let mut actions = parser.parse(input.as_bytes());
        let Some(Action::CsiDispatch { params, .. }) = actions.next_action() else {
            panic!("expected CSI dispatch");
        };
        assert_eq!(params.iter().collect::<Vec<_>>(), [&[1; MAX_PARAMS][..]]);
        drop(actions);
        for extra in [";", ":2", ";3"] {
            let input = format!("\x1b[{full}{extra}mX");
            assert!(matches!(
                parser.parse(input.as_bytes()).next_action(),
                Some(Action::PrintAscii(b"X"))
            ));
        }
    }

    /// Owned mirror of [`Action`] so tests can collect into a `Vec` without
    /// the original actions' input-buffer lifetime escaping.
    #[derive(Debug, PartialEq, Eq)]
    enum Owned {
        PrintAscii(Vec<u8>),
        PrintText(String),
        Print(String),
        Print8Bit(u8),
        Execute(u8),
        Csi(Vec<u8>, char),
        Esc(Vec<u8>, u8),
        Osc(Vec<u8>, OscTerminator),
        CancelOsc,
        Apc(Vec<u8>),
        CancelApc,
        Hook(char),
        Put(Vec<u8>),
        Unhook,
        CancelDcs,
    }

    fn count_actions(
        parser: &mut Parser,
        input: &[u8],
    ) -> usize {
        let mut count = 0;
        let mut actions = parser.parse(input);
        while actions.next_action().is_some() {
            count += 1;
        }
        count
    }

    fn collect_from(
        parser: &mut Parser,
        input: &[u8],
    ) -> Vec<Owned> {
        let mut out = Vec::new();
        let mut actions = parser.parse(input);
        while let Some(a) = actions.next_action() {
            out.push(match a {
                Action::PrintAscii(b) => Owned::PrintAscii(b.to_vec()),
                Action::PrintText(s) => Owned::PrintText(s.to_owned()),
                Action::Print(s) => Owned::Print(s.to_owned()),
                Action::Print8Bit(b) => Owned::Print8Bit(b),
                Action::Execute(b) => Owned::Execute(b),
                Action::CsiDispatch {
                    intermediates,
                    action,
                    ..
                } => Owned::Csi(intermediates.as_slice().to_vec(), action),
                Action::EscDispatch {
                    intermediates,
                    byte,
                } => Owned::Esc(intermediates.as_slice().to_vec(), byte),
                Action::OscDispatch(data, terminator) => Owned::Osc(data.to_vec(), terminator),
                Action::CancelOsc { .. } => Owned::CancelOsc,
                Action::ApcDispatch(d) => Owned::Apc(d.to_vec()),
                Action::CancelApc { .. } => Owned::CancelApc,
                Action::Hook { action, .. } => Owned::Hook(action),
                Action::Put(b) => Owned::Put(b.to_vec()),
                Action::Unhook => Owned::Unhook,
                Action::CancelDcs => Owned::CancelDcs,
            });
        }
        out
    }

    fn collect(input: &[u8]) -> Vec<Owned> {
        let mut parser = Parser::new();
        collect_from(&mut parser, input)
    }

    #[test]
    fn action_is_compact() {
        assert!(std::mem::size_of::<Action<'_>>() <= 24);
        assert!(std::mem::size_of::<Option<Action<'_>>>() <= 24);
    }

    #[test]
    fn small_osc_reuses_buffer_and_large_osc_releases_capacity_on_drop() {
        let mut parser = Parser::new();

        {
            let mut actions = parser.parse(b"\x1b]0;first\x07\x1b]0;second\x07");
            assert!(matches!(
                actions.next_action(),
                Some(Action::OscDispatch(b"0;first", OscTerminator::Bell))
            ));
            assert!(matches!(
                actions.next_action(),
                Some(Action::OscDispatch(b"0;second", OscTerminator::Bell))
            ));
            assert!(actions.next_action().is_none());
        }
        let small_cap = parser.string_buf.capacity();
        assert!(small_cap > 0 && small_cap <= STRING_REUSE_CAP);
        assert!(parser.string_buf.is_empty());

        let mut large = b"\x1b]0;".to_vec();
        large.resize(STRING_REUSE_CAP + 64, b'x');
        large.push(0x07);
        {
            let mut actions = parser.parse(&large);
            assert!(matches!(
                actions.next_action(),
                Some(Action::OscDispatch(payload, OscTerminator::Bell))
                    if payload.len() == STRING_REUSE_CAP + 62
            ));
            // Drop without pulling again; Drop must still release the large
            // buffer.
        }
        assert_eq!(parser.string_buf.capacity(), 0);
        assert!(parser.string_buf.is_empty());
    }

    #[test]
    fn osc_dispatch_reports_each_wire_terminator() {
        assert_eq!(
            collect(b"\x1b]52;c;aGVsbG8=\x07\x1b]0;title\x1b\\\x1b]2;window\x9cX"),
            [
                Owned::Osc(b"52;c;aGVsbG8=".to_vec(), OscTerminator::Bell),
                Owned::Osc(b"0;title".to_vec(), OscTerminator::Esc),
                Owned::Osc(b"2;window".to_vec(), OscTerminator::C1),
                Owned::PrintAscii(b"X".to_vec()),
            ]
        );
    }

    #[test]
    fn osc_payload_is_complete_while_waiting_for_the_st_backslash() {
        let packet = b"\x1b]0;title\x1b\\";
        for split in 0..=packet.len() {
            let mut parser = Parser::new();
            let mut actions = count_actions(&mut parser, &packet[..split]);
            assert_eq!(parser.osc_payload_complete(), split == packet.len() - 1);
            if parser.osc_payload_complete() {
                assert_eq!(
                    parser.pending_string(),
                    Some((StringKind::Osc, b"0;title".as_slice()))
                );
                assert_eq!(actions, 0);
            }
            actions += count_actions(&mut parser, &packet[split..]);
            assert_eq!(actions, 1);
            assert!(!parser.osc_payload_complete());
        }
    }

    #[test]
    fn pending_st_reports_no_complete_osc_payload_for_apc_or_discarded_osc() {
        let mut parser = Parser::new();
        assert_eq!(count_actions(&mut parser, b"\x1b_Gdata\x1b"), 0);
        assert!(!parser.osc_payload_complete());
        assert_eq!(count_actions(&mut parser, b"\\\x1b]0;title\x1b"), 1);
        assert!(parser.osc_payload_complete());
        parser.discard_string();
        assert!(parser.has_pending_osc());
        assert!(!parser.osc_payload_complete());
        assert!(matches!(
            parser.parse(b"\\").next_action(),
            Some(Action::CancelOsc {
                payload_complete: false,
                ..
            })
        ));
        assert!(!parser.osc_payload_complete());
    }

    #[test]
    fn osc_interrupted_after_esc_marks_only_an_intact_prefix_complete() {
        let mut payload = vec![b'A'; CANCEL_OSC_PREFIX_LEN + 1];
        payload[..2].copy_from_slice(b"0;");
        for (mut parser, len, expected_interrupted, expected_complete) in [
            (Parser::new(), STRING_PREFIX_LEN, true, true),
            (Parser::new(), STRING_PREFIX_LEN + 1, true, true),
            (Parser::new(), CANCEL_OSC_PREFIX_LEN, true, true),
            (Parser::new(), CANCEL_OSC_PREFIX_LEN + 1, true, false),
            (
                Parser::with_command_limit(TextMode::Utf8, |_, _| STRING_PREFIX_LEN),
                STRING_PREFIX_LEN + 1,
                false,
                false,
            ),
        ] {
            for control in [0x18, 0x1a] {
                assert_eq!(count_actions(&mut parser, b"\x1b]"), 0);
                assert_eq!(count_actions(&mut parser, &payload[..len]), 0);
                assert_eq!(count_actions(&mut parser, b"\x1b"), 0);
                let input = [control];
                let mut actions = parser.parse(&input);
                let Some(Action::CancelOsc {
                    prefix,
                    interrupted,
                    payload_complete,
                }) = actions.next_action()
                else {
                    panic!("expected OSC cancellation");
                };
                let retained_len = if expected_interrupted {
                    len.min(CANCEL_OSC_PREFIX_LEN)
                } else {
                    STRING_PREFIX_LEN
                };
                assert_eq!(prefix, &payload[..retained_len]);
                assert_eq!(interrupted, expected_interrupted);
                assert_eq!(payload_complete, expected_complete);
                assert!(
                    matches!(actions.next_action(), Some(Action::Execute(byte)) if byte == control)
                );
                assert!(actions.next_action().is_none());
            }
        }
    }

    #[test]
    fn printable_osc_runs_preserve_payload_across_chunk_boundaries() {
        let input = b"\x1b]0;ascii\xe2\x9c\xb3more\x1b\\\x1b]0;again\x07";
        for chunk_size in 1..=input.len() {
            let mut parser = Parser::new();
            let mut dispatches = Vec::new();
            for chunk in input.chunks(chunk_size) {
                let mut actions = parser.parse(chunk);
                while let Some(action) = actions.next_action() {
                    match action {
                        Action::OscDispatch(payload, terminator) => {
                            dispatches.push((payload.to_vec(), terminator));
                        }
                        other => panic!("unexpected OSC action: {other:?}"),
                    }
                }
            }
            assert_eq!(
                dispatches,
                [
                    (b"0;ascii\xe2\x9c\xb3more".to_vec(), OscTerminator::Esc),
                    (b"0;again".to_vec(), OscTerminator::Bell),
                ],
                "chunk size {chunk_size}"
            );
        }
    }

    #[test]
    fn parameter_group_access_matches_iteration() {
        let mut parser = Parser::new();
        for (input, expected) in [
            (b"\x1b[m".as_slice(), &[][..]),
            (b"\x1b[12::34;;5m", &[&[12, 0, 34][..], &[0], &[5]]),
        ] {
            let mut actions = parser.parse(input);
            let Some(Action::CsiDispatch { params, .. }) = actions.next_action() else {
                panic!("expected CSI");
            };
            assert_eq!(params.len(), expected.len());
            assert_eq!(params.is_empty(), expected.is_empty());
            assert_eq!(params.iter().collect::<Vec<_>>(), expected);
            for (i, &group) in expected.iter().enumerate() {
                assert_eq!(params.get(i), Some(group));
            }
            assert_eq!(params.get(expected.len()), None);
            assert_eq!(params.get(usize::MAX), None);
        }
    }

    #[test]
    fn csi_and_dcs_preserve_private_markers_and_subparameter_groups() {
        for (introducer, is_csi) in [(b"\x1b[".as_slice(), true), (b"\x1bP".as_slice(), false)] {
            let mut parser = Parser::new();
            assert!(parser.parse(introducer).next_action().is_none());
            assert!(parser.parse(b"?12:").next_action().is_none());
            let mut actions = parser.parse(b":34;5$ \x7f\x07qX");
            if is_csi {
                assert!(matches!(actions.next_action(), Some(Action::Execute(0x07))));
            }
            let (params, intermediates) = match (is_csi, actions.next_action()) {
                (
                    true,
                    Some(Action::CsiDispatch {
                        params,
                        intermediates,
                        action: 'q',
                    }),
                )
                | (
                    false,
                    Some(Action::Hook {
                        params,
                        intermediates,
                        action: 'q',
                    }),
                ) => (*params, intermediates),
                other => panic!("unexpected header action: {other:?}"),
            };
            assert_eq!(params.iter().collect::<Vec<_>>(), [&[12, 0, 34][..], &[5]]);
            assert_eq!(intermediates.as_slice(), b"?$ ");
            if is_csi {
                assert!(matches!(
                    actions.next_action(),
                    Some(Action::PrintAscii(b"X"))
                ));
            } else {
                assert!(matches!(actions.next_action(), Some(Action::Put(b"X"))));
            }
            assert!(actions.next_action().is_none());
            drop(actions);
            if !is_csi {
                assert_eq!(
                    collect_from(&mut parser, b"\x1b\\Y"),
                    [Owned::Unhook, Owned::PrintAscii(b"Y".to_vec())]
                );
            }
        }
    }

    #[test]
    fn malformed_csi_ends_at_final_but_malformed_dcs_waits_for_st() {
        for header in [b"?>".as_slice(), b"1?", b"?1$2", b"$:"] {
            let csi = [b"\x1b[".as_slice(), header, b"\x07qX\x1b[H"].concat();
            assert_eq!(
                collect(&csi),
                [
                    Owned::Execute(0x07),
                    Owned::PrintAscii(b"X".to_vec()),
                    Owned::Csi(vec![], 'H')
                ],
                "header {header:?}"
            );
            let dcs = [b"\x1bP".as_slice(), header, b"\x07qX\x1b\\Y"].concat();
            assert_eq!(
                collect(&dcs),
                [Owned::PrintAscii(b"Y".to_vec())],
                "header {header:?}"
            );
        }
    }

    #[test]
    fn csi_space_intermediate_is_preserved_for_page_commands() {
        assert_eq!(collect(b"\x1b[2 P"), vec![Owned::Csi(vec![b' '], 'P')]);
        assert_eq!(collect(b"\x1b[3 Q"), vec![Owned::Csi(vec![b' '], 'Q')]);
        assert_eq!(collect(b"\x1b[1 R"), vec![Owned::Csi(vec![b' '], 'R')]);
    }

    #[test]
    fn discarded_strings_preserve_boundaries_and_release_storage() {
        for start in [b"\x1b]".as_slice(), b"\x1b_"] {
            let mut parser = Parser::new();
            assert!(parser.parse(start).next_action().is_none());
            assert!(parser.parse(b"data\xe2").next_action().is_none());
            parser.discard_string();
            assert_eq!(parser.string_buf.capacity(), 0);
            assert!(!parser.receiving_string());
            assert!(parser.parse(b"\x9c\xb3hidden\x1b").next_action().is_none());
            assert_eq!(
                collect_from(&mut parser, b"\\X"),
                [
                    if start == b"\x1b]" {
                        Owned::CancelOsc
                    } else {
                        Owned::CancelApc
                    },
                    Owned::PrintAscii(b"X".to_vec()),
                ]
            );

            assert!(parser.parse(start).next_action().is_none());
            assert!(parser.parse(b"data\x1b").next_action().is_none());
            assert!(parser.receiving_string());
            parser.discard_string();
            assert!(matches!(
                parser.parse(b"\\").next_action(),
                Some(Action::CancelOsc { .. } | Action::CancelApc { .. })
            ));
        }
    }

    #[test]
    fn cancellation_details_belong_to_each_action() {
        let mut parser = Parser::new();
        let mut actions = parser.parse(b"\x1b]8;uri\x18\x1b_Gpayload\x18\x1b_\x18");
        assert!(matches!(
            actions.next_action(),
            Some(Action::CancelOsc {
                prefix: b"8;uri",
                interrupted: true,
                payload_complete: false,
            })
        ));
        let mut identifiers = Vec::new();
        while let Some(action) = actions.next_action() {
            if let Action::CancelApc { identifier } = action {
                identifiers.push(identifier);
            }
        }
        assert_eq!(identifiers, [Some(b'G'), None]);
    }

    #[test]
    fn command_limit_uses_the_same_prefix_across_chunks() {
        let mut parser = Parser::with_command_limit(TextMode::Utf8, |kind, prefix| {
            assert_eq!(kind, StringKind::Osc);
            assert_eq!(prefix.len(), STRING_PREFIX_LEN);
            STRING_PREFIX_LEN + 1
        });
        for split in [0, 3, STRING_PREFIX_LEN, STRING_PREFIX_LEN + 1] {
            let input = vec![b'x'; STRING_PREFIX_LEN + 1];
            assert!(parser.parse(b"\x1b]").next_action().is_none());
            assert!(parser.parse(&input[..split]).next_action().is_none());
            assert!(parser.parse(&input[split..]).next_action().is_none());
            assert!(
                matches!(parser.parse(b"\x07").next_action(), Some(Action::OscDispatch(data, _)) if data == input.as_slice())
            );
            assert!(parser.parse(b"\x1b]").next_action().is_none());
            assert!(parser.parse(&input).next_action().is_none());
            assert!(parser.parse(b"x").next_action().is_none());
            assert_eq!(parser.string_buf.capacity(), 0);
            assert!(matches!(
                parser.parse(b"tail\x07").next_action(),
                Some(Action::CancelOsc { .. })
            ));
        }
    }

    #[test]
    fn discarded_osc_prefix_is_available_before_cancellation() {
        let mut parser = Parser::with_command_limit(TextMode::Utf8, |_, _| STRING_PREFIX_LEN);
        let mut payload = b"5113;id=t;ac=data;fid=f;d=".to_vec();
        payload.resize(STRING_PREFIX_LEN, b'A');
        assert_eq!(count_actions(&mut parser, b"\x1b]"), 0);
        assert_eq!(count_actions(&mut parser, &payload), 0);
        assert!(parser.discarded_osc_prefix().is_none());
        assert_eq!(count_actions(&mut parser, b"A"), 0);
        assert!(parser.pending_string().is_none());
        assert_eq!(parser.discarded_osc_prefix(), Some(payload.as_slice()));
        assert_eq!(count_actions(&mut parser, b"\x1b"), 0);
        assert_eq!(parser.discarded_osc_prefix(), Some(payload.as_slice()));
        assert!(matches!(
            parser.parse(b"\\").next_action(),
            Some(Action::CancelOsc { prefix, interrupted: false, payload_complete: false })
                if prefix == payload.as_slice()
        ));
        assert!(parser.discarded_osc_prefix().is_none());
    }

    #[test]
    fn discarding_a_buffered_osc_retains_only_the_cancellation_prefix() {
        let mut parser = Parser::new();
        let mut payload = b"5113;id=t;ac=data;fid=f;d=".to_vec();
        payload.resize(CANCEL_OSC_PREFIX_LEN + 1, b'A');
        assert_eq!(count_actions(&mut parser, b"\x1b]"), 0);
        assert_eq!(count_actions(&mut parser, &payload), 0);
        assert_eq!(count_actions(&mut parser, b"\x1b"), 0);
        assert!(parser.osc_payload_complete());
        parser.discard_string();

        let retained = &payload[..CANCEL_OSC_PREFIX_LEN];
        assert_eq!(parser.discarded_osc_prefix(), Some(retained));
        assert!(matches!(
            parser.parse(b"\\").next_action(),
            Some(Action::CancelOsc { prefix, interrupted: false, payload_complete: false })
                if prefix == retained
        ));
    }

    #[test]
    fn oversized_strings_preserve_identifiers_across_read_splits() {
        for (mut parser, limit) in [
            (Parser::new(), MAX_OSC_LEN),
            (
                Parser::with_command_limit(TextMode::Utf8, |_, _| STRING_PREFIX_LEN),
                STRING_PREFIX_LEN,
            ),
        ] {
            let mut payload = vec![b'x'; limit + 1];
            for (start, identifier) in [
                (b"\x1b]".as_slice(), b"1337;FilePart=".as_slice()),
                (b"\x1b_", b"G"),
            ] {
                payload[..identifier.len()].copy_from_slice(identifier);
                for split in [0, 1, identifier.len(), limit] {
                    assert!(parser.parse(start).next_action().is_none());
                    assert!(parser.parse(&payload[..split]).next_action().is_none());
                    assert!(parser.parse(&payload[split..]).next_action().is_none());
                    assert_eq!(parser.string_buf.capacity(), 0);
                    assert!(parser.parse(b"\x1b").next_action().is_none());
                    let mut actions = parser.parse(b"\\X");
                    if start == b"\x1b]" {
                        assert!(matches!(
                            actions.next_action(),
                            Some(Action::CancelOsc { prefix, interrupted: false, payload_complete: false })
                                if prefix == &payload[..limit.min(CANCEL_OSC_PREFIX_LEN)]
                        ));
                    } else {
                        assert!(matches!(
                            actions.next_action(),
                            Some(Action::CancelApc {
                                identifier: Some(b'G')
                            })
                        ));
                    }
                    assert!(matches!(
                        actions.next_action(),
                        Some(Action::PrintAscii(b"X"))
                    ));
                    assert!(actions.next_action().is_none());
                }
            }
        }
    }

    #[test]
    fn osc_preserves_utf8_with_c1_continuation_bytes() {
        // U+2733 encodes to \xe2\x9c\xb3. The \x9c byte is also the 8-bit
        // encoding of ST (String Terminator). A VT500-accurate parser with
        // anywhere-transitions on 0x9C would truncate the payload at the
        // \x9c and dispatch a half-codepoint - which is exactly what Claude
        // Code, tmux status lines, and any shell with emoji in PS1 hit.
        // The payload must survive intact.
        assert_eq!(
            collect(b"\x1b]0;\xe2\x9c\xb3 Claude Code\x07"),
            [Owned::Osc(
                b"0;\xe2\x9c\xb3 Claude Code".to_vec(),
                OscTerminator::Bell
            )]
        );
    }

    #[test]
    fn osc_preserves_cyrillic_payload() {
        // U+0410 encodes to \xd0\x90. \x90 is 8-bit DCS. A legacy anywhere
        // transition would switch to DcsEntry mid-OSC and lose the rest of
        // the title to a phantom DCS.
        assert_eq!(
            collect(b"\x1b]2;\xd0\x90\xd0\xbb\xd0\xb0\x07"),
            [Owned::Osc(
                b"2;\xd0\x90\xd0\xbb\xd0\xb0".to_vec(),
                OscTerminator::Bell
            )]
        );
    }

    #[test]
    fn print_ascii_run_batches_full_buffer() {
        let out = collect(b"hello world");
        assert_eq!(out, vec![Owned::PrintAscii(b"hello world".to_vec())]);
    }

    #[test]
    fn print_ascii_run_ends_at_control() {
        let out = collect(b"hello\nworld");
        assert_eq!(
            out,
            vec![
                Owned::PrintAscii(b"hello".to_vec()),
                Owned::Execute(0x0A),
                Owned::PrintAscii(b"world".to_vec()),
            ]
        );
    }

    #[test]
    fn del_in_ground_is_available_for_gl_translation() {
        for select_mode in [b"".as_slice(), b"\x1b%@"] {
            let mut input = select_mode.to_vec();
            input.extend_from_slice(b"A\x7fB");
            let actions = collect(&input);
            assert_eq!(
                &actions[actions.len() - 3..],
                &[
                    Owned::PrintAscii(b"A".to_vec()),
                    Owned::Print8Bit(0x7f),
                    Owned::PrintAscii(b"B".to_vec()),
                ]
            );
        }
    }

    #[test]
    fn print_ascii_run_ends_at_esc() {
        let out = collect(b"hi\x1b[31mred");
        assert_eq!(out[0], Owned::PrintAscii(b"hi".to_vec()));
        assert!(matches!(out[1], Owned::Csi(_, 'm')));
        assert_eq!(out[2], Owned::PrintAscii(b"red".to_vec()));
    }

    #[test]
    fn print_ascii_run_ends_at_utf8_lead() {
        // "hi" then "é" (0xc3 0xa9): the ASCII scanner stops at the 0xc3
        // lead byte, then the text scanner batches the two UTF-8 bytes into
        // a single PrintText action.
        let out = collect(b"hi\xc3\xa9");
        assert_eq!(
            out,
            vec![
                Owned::PrintAscii(b"hi".to_vec()),
                Owned::PrintText("é".to_owned()),
            ]
        );
    }

    #[test]
    fn print_text_batches_cjk_run() {
        // 3-byte CJK characters: the text fast path should batch all of
        // them into a single PrintText action instead of one Print per char.
        let input = "你好世界";
        let out = collect(input.as_bytes());
        assert_eq!(out.len(), 1, "expected one PrintText, got: {out:?}");
        assert_eq!(out[0], Owned::PrintText(input.to_owned()));
    }

    #[test]
    fn print_text_mixed_ascii_and_utf8() {
        // A run that starts with a UTF-8 sequence but also contains ASCII:
        // the whole thing arrives as one PrintText because the scan continues
        // through printable ASCII bytes too.
        let input = "é world"; // \xc3\xa9 + b" world"
        let out = collect(input.as_bytes());
        assert_eq!(out.len(), 1, "expected one PrintText, got: {out:?}");
        assert_eq!(out[0], Owned::PrintText(input.to_owned()));
    }

    #[test]
    fn print_text_terminates_at_c0_control() {
        // A C0 control in the middle of a UTF-8 run stops the text scan.
        let input = b"\xe4\xbd\xa0\x0a\xe5\xa5\xbd"; // 你 LF 好
        let out = collect(input);
        // PrintText("你"), Execute(LF), PrintText("好")
        assert_eq!(out.len(), 3, "got: {out:?}");
        assert_eq!(out[0], Owned::PrintText("你".to_owned()));
        assert_eq!(out[1], Owned::Execute(0x0A));
        assert_eq!(out[2], Owned::PrintText("好".to_owned()));
    }

    #[test]
    fn print_text_terminates_at_c1_control() {
        // A C1 control (0x9B = 8-bit CSI) interrupts the text scan so
        // the C1 anywhere-transition fires correctly.
        let out = collect(b"\xe4\xbd\xa0\x9b0J");
        // PrintText("你"), then the 8-bit CSI is processed as a state
        // transition -> CsiDispatch 'J' with param 0.
        assert!(
            out.iter().any(|a| matches!(a, Owned::PrintText(_))),
            "expected PrintText: {out:?}"
        );
        assert!(
            out.iter().any(|a| matches!(a, Owned::Csi(_, 'J'))),
            "expected CSI J: {out:?}"
        );
    }

    #[test]
    fn print_text_large_cjk_buffer() {
        // Exercises the SIMD main loop across many AVX2 chunks.
        let reps = 64 * 1024 / 3 + 1;
        let text: String = "你".repeat(reps);
        let out = collect(text.as_bytes());
        assert_eq!(out.len(), 1, "expected single PrintText, got {}", out.len());
        match &out[0] {
            Owned::PrintText(s) => assert_eq!(s.len(), text.len()),
            other => panic!("expected PrintText, got {other:?}"),
        }
    }

    #[test]
    fn print_ascii_run_spans_large_buffer() {
        // Exercises the SIMD main loop across multiple chunks plus tail.
        let buf = vec![b'a'; 64 * 1024 + 7];
        let out = collect(&buf);
        assert_eq!(out.len(), 1);
        match &out[0] {
            Owned::PrintAscii(b) => assert_eq!(b.len(), buf.len()),
            other => panic!("expected PrintAscii, got {:?}", other),
        }
    }

    #[test]
    fn print_ascii_run_split_across_two_parse_calls() {
        let mut parser = Parser::new();
        let mut first = Vec::new();
        let mut actions = parser.parse(b"hello");
        while let Some(a) = actions.next_action() {
            if let Action::PrintAscii(b) = a {
                first.push(b.to_vec());
            }
        }
        drop(actions);
        assert_eq!(first, vec![b"hello".to_vec()]);
        let mut second = Vec::new();
        let mut actions = parser.parse(b"world");
        while let Some(a) = actions.next_action() {
            if let Action::PrintAscii(b) = a {
                second.push(b.to_vec());
            }
        }
        assert_eq!(second, vec![b"world".to_vec()]);
    }

    #[test]
    fn invalid_utf8_lead_surfaces_raw_8bit_byte() {
        let out = collect(b"\xe1A");
        assert_eq!(
            out,
            vec![Owned::Print8Bit(0xE1), Owned::Print("A".to_owned())]
        );
    }

    #[test]
    fn fallback_keeps_buffered_graphic_bytes_across_input_splits() {
        for (input, expected) in [
            (b"\x80\x9b!".as_slice(), "\u{fffd}\u{fffd}!"),
            (b"\xe0\x80\x9f!", "\u{e0}\u{fffd}\u{fffd}!"),
            (b"\xe9\xa0!".as_slice(), "\u{e9}\u{a0}!"),
            (b"\xed\xa0\xaf!", "\u{ed}\u{a0}\u{af}!"),
            ("\u{754c}!".as_bytes(), "\u{754c}!"),
        ] {
            for split in 0..=input.len() {
                let mut parser = Parser::new();
                let mut text = String::new();
                for chunk in [&input[..split], &input[split..]] {
                    let mut actions = parser.parse(chunk);
                    actions.set_accept_c1(false);
                    while let Some(action) = actions.next_action() {
                        match action {
                            Action::Print8Bit(byte) => text.push(char::from(byte)),
                            Action::PrintAscii(bytes) => {
                                text.push_str(std::str::from_utf8(bytes).unwrap())
                            }
                            Action::PrintText(s) => text.push_str(s),
                            Action::Print(s) => text.push_str(s),
                            other => panic!("unexpected action: {other:?}"),
                        }
                    }
                }
                assert_eq!(text, expected, "split at {split}");
            }
        }
    }

    #[test]
    fn buffered_work_clears_as_soon_as_the_last_utf8_fallback_byte_is_emitted() {
        for (input, finish, bytes) in [
            (
                b"\xe0\x80\x9f".as_slice(),
                false,
                b"\xe0\x80\x9f".as_slice(),
            ),
            (b"\xe0\x80", true, b"\xe0\x80"),
            (b"\xe0", true, b"\xe0"),
        ] {
            let mut parser = Parser::new();
            let rest = if finish {
                assert!(parser.parse(input).next_action().is_none());
                assert!(!parser.has_buffered_work());
                assert!(parser.finish_input());
                b"".as_slice()
            } else {
                input
            };
            for (index, &byte) in bytes.iter().enumerate() {
                let data = if index == 0 { rest } else { b"" };
                assert!(matches!(
                    parser.parse(data).next_action(),
                    Some(Action::Print8Bit(actual)) if actual == byte
                ));
                assert_eq!(parser.has_buffered_work(), index + 1 < bytes.len());
            }
            assert!(parser.parse(b"").next_action().is_none());
        }
    }

    #[test]
    fn c1_mode_keeps_standalone_controls_out_of_utf8_fallback() {
        assert_eq!(
            collect(b"\xe0\x80\x9f\x9b2C"),
            [
                Owned::Print8Bit(0xE0),
                Owned::Print8Bit(0x80),
                Owned::Print8Bit(0x9F),
                Owned::Csi(vec![], 'C'),
            ]
        );
    }

    #[test]
    fn malformed_utf8_does_not_let_later_text_overtake_pending_input() {
        assert_eq!(
            collect(b"\xe1\x1b[HX"),
            [
                Owned::Print8Bit(0xE1),
                Owned::Csi(vec![], 'H'),
                Owned::PrintAscii(b"X".to_vec()),
            ]
        );
        assert_eq!(
            collect(b"\xe1ABC"),
            [
                Owned::Print8Bit(0xE1),
                Owned::Print("A".to_owned()),
                Owned::PrintAscii(b"BC".to_vec()),
            ]
        );
    }

    #[test]
    fn standalone_8bit_st_ends_strings_but_utf8_continuations_do_not() {
        for (introducer, dispatch) in [
            (
                b"\x1b]".as_slice(),
                (|data| Owned::Osc(data, OscTerminator::C1)) as fn(Vec<u8>) -> Owned,
            ),
            (b"\x1b_".as_slice(), Owned::Apc as fn(Vec<u8>) -> Owned),
        ] {
            let data = [introducer, b"\xe2\x9c\xb3title\x9cX"].concat();
            assert_eq!(
                collect(&data),
                [
                    dispatch(b"\xe2\x9c\xb3title".to_vec()),
                    Owned::PrintAscii(b"X".to_vec())
                ]
            );
        }
        assert_eq!(
            collect(b"\x1bPqpayload\x9cX"),
            [
                Owned::Hook('q'),
                Owned::Put(b"payload".to_vec()),
                Owned::Unhook,
                Owned::PrintAscii(b"X".to_vec()),
            ]
        );
        assert_eq!(
            collect(b"\x1b^ignored\x9cX"),
            [Owned::PrintAscii(b"X".to_vec())]
        );
    }

    #[test]
    fn apc_preserves_bell_across_reads_until_st() {
        let mut parser = Parser::new();
        assert!(
            parser
                .parse(b"\x1b_payload\x07hidden")
                .next_action()
                .is_none()
        );
        assert!(parser.parse(b"\x1b").next_action().is_none());
        let mut actions = parser.parse(b"\\X");
        assert!(matches!(
            actions.next_action(),
            Some(Action::ApcDispatch(payload)) if payload == b"payload\x07hidden"
        ));
        assert!(matches!(
            actions.next_action(),
            Some(Action::PrintAscii(b"X"))
        ));
        assert!(actions.next_action().is_none());
    }

    #[test]
    fn utf8_inside_a_string_can_span_parser_chunks() {
        let mut parser = Parser::new();
        assert!(parser.parse(b"\x1b]0;\xe2").next_action().is_none());
        assert!(parser.parse(b"\x9c").next_action().is_none());
        assert_eq!(
            collect_from(&mut parser, b"\xb3\x9cX"),
            [
                Owned::Osc(b"0;\xe2\x9c\xb3".to_vec(), OscTerminator::C1),
                Owned::PrintAscii(b"X".to_vec()),
            ]
        );
    }

    #[test]
    fn eight_bit_text_mode_treats_st_as_a_control_after_a_utf8_lead() {
        assert_eq!(
            collect(b"\x1b%@\x1b]0;\xe2\x9cX\x1b%G\x1b]0;\xe2\x9c\xb3\x9cY"),
            [
                Owned::Esc(b"%".to_vec(), b'@'),
                Owned::Osc(b"0;\xe2".to_vec(), OscTerminator::C1),
                Owned::PrintAscii(b"X".to_vec()),
                Owned::Esc(b"%".to_vec(), b'G'),
                Owned::Osc(b"0;\xe2\x9c\xb3".to_vec(), OscTerminator::C1),
                Owned::PrintAscii(b"Y".to_vec()),
            ]
        );
    }

    #[test]
    fn raw_8bit_graphic_bytes_in_ground_are_not_dropped() {
        let out = collect(b"\xa1\xa2");
        assert_eq!(out, vec![Owned::Print8Bit(0xA1), Owned::Print8Bit(0xA2)]);
    }

    #[test]
    fn valid_utf8_still_beats_raw_8bit_fallback() {
        let out = collect("áA".as_bytes());
        assert_eq!(out, vec![Owned::PrintText("áA".to_owned())]);
    }

    #[test]
    fn docs_switch_to_8bit_mode_surfaces_raw_high_bytes() {
        let out = collect(b"\x1b%@\xe1A");
        assert_eq!(
            out,
            vec![
                Owned::Esc(b"%".to_vec(), b'@'),
                Owned::Print8Bit(0xE1),
                Owned::PrintAscii(b"A".to_vec()),
            ]
        );
    }

    #[test]
    fn docs_switch_back_to_utf8_mode_restores_text_batching() {
        let out = collect(b"\x1b%@\xe1\x1b%G\xc3\xa1");
        assert_eq!(
            out,
            vec![
                Owned::Esc(b"%".to_vec(), b'@'),
                Owned::Print8Bit(0xE1),
                Owned::Esc(b"%".to_vec(), b'G'),
                Owned::PrintText("á".to_owned()),
            ]
        );
    }

    #[test]
    fn dcs_passthrough_batches_put_slices() {
        // DCS hook + payload + ST
        let out = collect(b"\x1bPq#0;2;0;0;0#1!14~-\x1b\\");
        let hooks: Vec<_> = out.iter().filter(|a| matches!(a, Owned::Hook(_))).collect();
        assert_eq!(hooks.len(), 1);
        let puts: Vec<&[u8]> = out
            .iter()
            .filter_map(|a| match a {
                Owned::Put(b) => Some(b.as_slice()),
                _ => None,
            })
            .collect();
        // All payload bytes are printable ASCII so the SIMD path batches them
        // into a single Put slice.
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0], b"#0;2;0;0;0#1!14~-");
        assert!(out.iter().any(|a| matches!(a, Owned::Unhook)));
    }

    #[test]
    fn dcs_parameter_limit_recovers_after_st_across_read_splits() {
        for separator in [";", ":"] {
            for (count, terminator) in [MAX_PARAMS, MAX_PARAMS + 1]
                .into_iter()
                .flat_map(|count| [(count, b"\x1b\\".as_slice()), (count, b"\x9c")])
            {
                let values = vec!["1"; count].join(separator);
                let mut dcs = format!("\x1bP{values}qabc").into_bytes();
                dcs.extend_from_slice(terminator);
                for split in 0..=dcs.len() {
                    let mut parser = Parser::new();
                    let mut hooked = false;
                    let mut unhooked = false;
                    let mut payload = Vec::new();
                    for chunk in [&dcs[..split], &dcs[split..]] {
                        let mut actions = parser.parse(chunk);
                        while let Some(action) = actions.next_action() {
                            match action {
                                Action::Hook {
                                    params,
                                    action: 'q',
                                    ..
                                } => {
                                    assert!(!hooked);
                                    assert_eq!(
                                        params.iter().flatten().copied().collect::<Vec<_>>(),
                                        [1; MAX_PARAMS]
                                    );
                                    hooked = true;
                                }
                                Action::Put(bytes) => payload.extend_from_slice(bytes),
                                Action::Unhook => unhooked = true,
                                other => panic!("unexpected DCS action: {other:?}"),
                            }
                        }
                    }
                    let accepted = count == MAX_PARAMS;
                    assert_eq!(hooked, accepted);
                    assert_eq!(unhooked, accepted);
                    assert_eq!(payload, if accepted { b"abc".as_slice() } else { b"" });
                    assert!(matches!(
                        parser.parse(b"X").next_action(),
                        Some(Action::PrintAscii(b"X"))
                    ));
                }
            }
        }
    }

    #[test]
    fn sub_discards_an_unterminated_osc() {
        let out = collect(b"\x1b]0;title\x1a");
        assert_eq!(out, [Owned::CancelOsc, Owned::Execute(0x1A)]);
    }

    #[test]
    fn embedded_c0_controls_execute_in_order_before_csi_dispatch() {
        let first_groups: &[&[u16]] = &[&[1], &[1]];
        let cases = [
            (
                b"\x1b[1\x08;1H".as_slice(),
                b"\x08".as_slice(),
                'H',
                first_groups,
            ),
            (b"\x1b\n[H", b"\n", 'H', &[]),
            (b"\x1b[3\t;1H", b"\t", 'H', &[&[3], &[1]]),
            (b"\x1b[2\r\n;1G", b"\r\n", 'G', &[&[2], &[1]]),
            (
                b"\x1b[38:2:12\x083:45:67;1m",
                b"\x08",
                'm',
                &[&[38, 2, 123, 45, 67], &[1]],
            ),
        ];
        for (input, controls, final_char, groups) in cases {
            let mut parser = Parser::new();
            let mut actions = parser.parse(input);
            for &control in controls {
                let next = actions.next_action();
                assert!(
                    matches!(next, Some(Action::Execute(byte)) if byte == control),
                    "{input:?}: expected Execute({control}), got {next:?}"
                );
            }
            let next = actions.next_action();
            let Some(Action::CsiDispatch {
                params,
                intermediates,
                action,
            }) = next
            else {
                panic!("{input:?}: expected CSI dispatch, got {next:?}");
            };
            assert_eq!(action, final_char, "{input:?}");
            assert_eq!(intermediates.as_slice(), b"", "{input:?}");
            assert_eq!(params.iter().collect::<Vec<_>>(), groups, "{input:?}");
            assert!(actions.next_action().is_none(), "{input:?}: extra action");
        }
    }
}
