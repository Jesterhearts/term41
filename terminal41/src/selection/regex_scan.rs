//! Resumable, row-streaming regular expression matcher for scrollback search.
//!
//! Every row (short or wrapped) streams directly across terminal rows without
//! buffering the full line in memory:
//! - A forward + reverse lazy DFA (`hybrid::dfa::DFA`) handles ordinary
//!   patterns in linear time while yielding on the scan deadline every few KiB.
//! - If the lazy DFA quits (for example on Unicode word boundaries over
//!   non-ASCII text) or cannot fit its cache, the matcher seamlessly switches
//!   to a resumable Thompson PikeVM (`nfa::thompson::NFA`) that yields on the
//!   scan deadline after a bounded number of NFA state steps.
//! - Wrapped-line boundaries are discovered incrementally without an upfront
//!   full-line walk, so even million-row wrapped lines respect the 1 ms budget.
//! - OSC 66 reserved cells act as non-word barriers that split searchable
//!   segments while preserving true logical-line `^` and `$` anchors.
//! - Total regex work and repeated empty-match suffix work are bounded so
//!   quadratic patterns such as `.*Z|` stop promptly and report an incomplete
//!   result instead of spinning indefinitely.

use std::cell::Cell;
use std::collections::VecDeque;

use regex_automata::Anchored;
use regex_automata::Input;
use regex_automata::MatchKind;
use regex_automata::hybrid;
use regex_automata::nfa::thompson;
use regex_automata::util::look::Look;
use regex_automata::util::primitives::StateID;
use regex_automata::util::syntax;
use smol_str::SmolStr;

use super::search::BudgetOrigin;
use super::search::IncompleteStop;
use super::search::MatchSpan;
use super::search::OmittedMatch;
use super::search::is_reserved_cell;
use super::search::searchable_cells;
use crate::Row;

// Bound regex compilation and lazy DFA cache size so pathological patterns
// cannot stall typing or exhaust memory.
const REGEX_MAX_PATTERN_BYTES: usize = 2048;
const REGEX_MAX_COMPILE_WORK: usize = 2048;
const REGEX_NEST_LIMIT: u32 = 32;
const REGEX_SIZE_LIMIT: usize = 1024 * 1024;
const REGEX_DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;
// Check the scan deadline every few KiB in the streaming DFA, every few
// thousand NFA transitions in the PikeVM, and periodically while skipping
// across rows of a very long wrapped line.
const DFA_DEADLINE_CHECK_BYTES: usize = 4096;
const PIKEVM_DEADLINE_CHECK_STEPS: usize = 2048;
const SKIP_DEADLINE_CHECK_ROWS: usize = 4096;
// Bound cumulative work per scan so quadratic suffix rescans (for example
// `.*Z|` or `a.*Z|a` on a huge wrapped line) stop cleanly and surface an
// incomplete/truncated state rather than spinning indefinitely.
const REGEX_MAX_EMPTY_MATCH_WORK: usize = 4 * 1024 * 1024;
const REGEX_MAX_TOTAL_WORK: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct CompiledRegex {
    nfa: thompson::NFA,
    fwd_dfa: Option<hybrid::dfa::DFA>,
    rev_dfa: Option<hybrid::dfa::DFA>,
}

impl CompiledRegex {
    pub(crate) fn compile(pattern: &str) -> Option<Self> {
        if !pattern_within_compile_budget(pattern) {
            return None;
        }
        let syntax_config = syntax::Config::new().nest_limit(REGEX_NEST_LIMIT);
        let fwd_nfa_config = thompson::Config::new()
            .which_captures(thompson::WhichCaptures::None)
            .nfa_size_limit(Some(REGEX_SIZE_LIMIT));
        let nfa = thompson::Compiler::new()
            .syntax(syntax_config)
            .configure(fwd_nfa_config)
            .build(pattern)
            .ok()?;

        let dfa_half_cache = REGEX_DFA_SIZE_LIMIT / 2;
        let fwd_dfa = hybrid::dfa::Builder::new()
            .configure(
                hybrid::dfa::Config::new()
                    .match_kind(MatchKind::LeftmostFirst)
                    .unicode_word_boundary(true)
                    .cache_capacity(dfa_half_cache),
            )
            .build_from_nfa(nfa.clone())
            .ok();

        let rev_dfa = if fwd_dfa.is_some() {
            let rev_nfa_config = thompson::Config::new()
                .reverse(true)
                .which_captures(thompson::WhichCaptures::None)
                .nfa_size_limit(Some(REGEX_SIZE_LIMIT));
            thompson::Compiler::new()
                .syntax(syntax_config)
                .configure(rev_nfa_config)
                .build(pattern)
                .ok()
                .and_then(|rev_nfa| {
                    hybrid::dfa::Builder::new()
                        .configure(
                            hybrid::dfa::Config::new()
                                .match_kind(MatchKind::All)
                                .unicode_word_boundary(true)
                                .cache_capacity(dfa_half_cache),
                        )
                        .build_from_nfa(rev_nfa)
                        .ok()
                })
        } else {
            None
        };

        let fwd_dfa = if rev_dfa.is_some() { fwd_dfa } else { None };
        Some(Self {
            nfa,
            fwd_dfa,
            rev_dfa,
        })
    }

    #[cfg(test)]
    pub(crate) fn has_dfa(&self) -> bool {
        self.fwd_dfa.is_some() && self.rev_dfa.is_some()
    }
}

/// Reject patterns whose syntax expansion (such as thousands of repeated
/// Unicode property classes inside `[...]`) would spend unbounded time inside
/// `regex-syntax` before `nfa_size_limit` runs.
fn pattern_within_compile_budget(pattern: &str) -> bool {
    if pattern.len() > REGEX_MAX_PATTERN_BYTES {
        return false;
    }
    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    let mut work = 0usize;
    let mut class_depth = 0usize;
    let mut class_just_opened = false;
    let mut paren_depth = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            class_just_opened = false;
            match bytes.get(i + 1).copied() {
                Some(b'p' | b'P') => {
                    work += 256;
                    i += 2;
                }
                Some(b'w' | b'W' | b'd' | b'D' | b's' | b'S' | b'b' | b'B') => {
                    work += 32;
                    i += 2;
                }
                Some(b'x' | b'u' | b'U') => {
                    work += if class_depth > 0 { 16 } else { 4 };
                    i += 2;
                }
                Some(_) => {
                    work += if class_depth > 0 { 4 } else { 2 };
                    i += 2;
                }
                None => {
                    work += 1;
                    i += 1;
                }
            }
        } else if class_depth > 0 {
            if b == b'[' && bytes.get(i + 1) == Some(&b':') {
                class_just_opened = false;
                work += 32;
                i += 2;
            } else if matches!(
                (b, bytes.get(i + 1)),
                (b'&', Some(&b'&')) | (b'-', Some(&b'-')) | (b'~', Some(&b'~'))
            ) {
                class_just_opened = false;
                work += 128;
                i += 2;
            } else if b == b'[' {
                class_depth += 1;
                if class_depth > REGEX_NEST_LIMIT as usize {
                    return false;
                }
                class_just_opened = true;
                work += 16;
                i += 1;
                if bytes.get(i) == Some(&b'^') {
                    work += 32;
                    i += 1;
                }
            } else if b == b']' && !class_just_opened {
                class_depth -= 1;
                work += 1;
                i += 1;
            } else if b == b'-' {
                class_just_opened = false;
                work += 16;
                i += 1;
            } else {
                class_just_opened = false;
                work += 4;
                i += 1;
            }
        } else {
            match b {
                b'[' => {
                    class_depth = 1;
                    class_just_opened = true;
                    work += 16;
                    i += 1;
                    if bytes.get(i) == Some(&b'^') {
                        work += 32;
                        i += 1;
                    }
                }
                b'(' => {
                    paren_depth += 1;
                    if paren_depth > REGEX_NEST_LIMIT as usize {
                        return false;
                    }
                    work += 4;
                    i += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    work += 1;
                    i += 1;
                }
                b'{' => {
                    work += 32;
                    i += 1;
                }
                b'.' => {
                    work += 16;
                    i += 1;
                }
                _ => {
                    work += 1;
                    i += 1;
                }
            }
        }
        if work > REGEX_MAX_COMPILE_WORK {
            return false;
        }
    }
    true
}

/// Identifies which document block an active streaming regex scan belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScannedBlock {
    /// Immutable archived command block identified by its document base row
    /// and row count. Completing newer commands does not invalidate this scan.
    Archived { base: u64, len: u64 },
    /// Live active grid. Remains valid as long as its scanned rows remain
    /// inside the active block, even when unrelated earlier scrollback rows
    /// expire.
    Active,
}

pub(crate) enum RegexLineStep {
    Yielded,
    LineDone { line_end: u64 },
    Truncated(OmittedMatch),
    Incomplete(IncompleteStop),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CellBytePos {
    row: u64,
    col: u32,
    byte: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinePoint {
    Byte(CellBytePos),
    Barrier {
        after: CellBytePos,
    },
    /// Reached end of logical line at exclusive row `line_end`.
    EndOfLine {
        line_end: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrevBoundary {
    LineStart,
    Barrier,
    Byte { byte: u8, pos: CellBytePos },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundaryAfterMatch {
    Byte { byte: u8, pos: CellBytePos },
    Barrier { after: CellBytePos },
    EndOfLine { line_end: u64 },
}

#[derive(Debug, Clone, Copy)]
struct DfaMatchEnd {
    after: BoundaryAfterMatch,
    last_byte: Option<CellBytePos>,
}

#[derive(Debug, Clone, Copy)]
enum RevMatchStart {
    AfterEnd,
    AtByte(CellBytePos),
}

#[derive(Debug, Clone, Copy)]
enum LineEndPurpose {
    /// Searching for the next non-reserved text byte of a segment.
    FindSegmentStart,
    /// Skipping the remainder of a dead DFA segment until a reserved-cell
    /// barrier or the end of the logical line.
    SkipDeadSegment,
    Truncated(MatchSpan),
    Incomplete(BudgetOrigin),
}

#[derive(Debug)]
enum StreamDriver {
    DfaForward {
        search_start: CellBytePos,
        cursor: CellBytePos,
        prev_pos: Option<CellBytePos>,
        sid: hybrid::LazyStateID,
        last_match: Option<DfaMatchEnd>,
        attempt_work: usize,
    },
    DfaReverse {
        search_start: CellBytePos,
        end: DfaMatchEnd,
        last_byte: CellBytePos,
        cursor: CellBytePos,
        after_cursor: RevMatchStart,
        sid: hybrid::LazyStateID,
        best_start: Option<RevMatchStart>,
        attempt_work: usize,
    },
    PikeVm(Box<PikeVmState>),
    FindingLineEnd {
        cursor_row: u64,
        cursor_col: u32,
        purpose: LineEndPurpose,
    },
}

#[derive(Debug)]
struct ActiveLineScan {
    block: ScannedBlock,
    line_start: u64,
    /// Exclusive furthest row already inspected in this logical line.
    touched_end: u64,
    line_total_work: usize,
    line_empty_work: usize,
    matches: Vec<MatchSpan>,
    driver: StreamDriver,
}

impl ActiveLineScan {
    fn note_row_read(
        &mut self,
        row: u64,
    ) {
        self.touched_end = self.touched_end.max(row.saturating_add(1));
    }
}

const TAGGED_TRANS_SLOTS: usize = 64;

#[derive(Debug)]
struct TaggedTransCache {
    slots: [Option<(hybrid::LazyStateID, u16, usize)>; TAGGED_TRANS_SLOTS],
}

impl Default for TaggedTransCache {
    fn default() -> Self {
        Self {
            slots: [None; TAGGED_TRANS_SLOTS],
        }
    }
}

struct SlotHasher(u64);

impl std::hash::Hasher for SlotHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(
        &mut self,
        bytes: &[u8],
    ) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }

    fn write_u32(
        &mut self,
        value: u32,
    ) {
        self.0 = (self.0 ^ u64::from(value)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

impl TaggedTransCache {
    /// Return whether `(sid, class)` was already computed under `clear_count`,
    /// recording it in the direct-mapped slot. False positives are impossible
    /// because the exact `(sid, class, clear_count)` tuple is checked; slot
    /// collisions only charge conservatively.
    fn check_and_mark(
        &mut self,
        sid: hybrid::LazyStateID,
        class: u16,
        clear_count: usize,
    ) -> bool {
        let mut hasher = SlotHasher(u64::from(class));
        std::hash::Hash::hash(&sid, &mut hasher);
        let idx = (std::hash::Hasher::finish(&hasher) >> 58) as usize;
        let entry = Some((sid, class, clear_count));
        if self.slots[idx] == entry {
            return true;
        }
        self.slots[idx] = entry;
        false
    }
}

#[derive(Debug, Default)]
struct DfaCaches {
    fwd: Option<hybrid::dfa::Cache>,
    rev: Option<hybrid::dfa::Cache>,
    fwd_tagged: TaggedTransCache,
    rev_tagged: TaggedTransCache,
}

impl DfaCaches {
    fn ensure(
        &mut self,
        fwd_dfa: &hybrid::dfa::DFA,
        rev_dfa: &hybrid::dfa::DFA,
    ) -> (
        &mut hybrid::dfa::Cache,
        &mut TaggedTransCache,
        &mut hybrid::dfa::Cache,
        &mut TaggedTransCache,
    ) {
        let fwd = self.fwd.get_or_insert_with(|| fwd_dfa.create_cache());
        let rev = self.rev.get_or_insert_with(|| rev_dfa.create_cache());
        (fwd, &mut self.fwd_tagged, rev, &mut self.rev_tagged)
    }
}

#[derive(Debug)]
struct PikeVmState {
    search_start: CellBytePos,
    cursor: LinePoint,
    prev_pos: Option<CellBytePos>,
    curr: Vec<(StateID, CellBytePos)>,
    next_raw: Vec<(StateID, CellBytePos)>,
    best_match: Option<(CellBytePos, Option<CellBytePos>, LinePoint)>,
    seen: Vec<u32>,
    generation: u32,
    eps_stack: Vec<(StateID, CellBytePos)>,
    initialized_at_cursor: bool,
    attempt_work: usize,
}

impl PikeVmState {
    fn new(
        nfa: &thompson::NFA,
        search_start: CellBytePos,
    ) -> Self {
        Self {
            search_start,
            cursor: LinePoint::Byte(search_start),
            prev_pos: None,
            curr: Vec::new(),
            next_raw: Vec::new(),
            best_match: None,
            seen: vec![0; nfa.states().len()],
            generation: 0,
            eps_stack: Vec::new(),
            initialized_at_cursor: false,
            attempt_work: 0,
        }
    }

    fn reset_for_search(
        &mut self,
        search_start: CellBytePos,
    ) {
        self.search_start = search_start;
        self.cursor = LinePoint::Byte(search_start);
        self.prev_pos = None;
        self.curr.clear();
        self.next_raw.clear();
        self.best_match = None;
        self.eps_stack.clear();
        self.initialized_at_cursor = false;
        self.attempt_work = 0;
    }

    fn bump_generation(&mut self) -> u32 {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.seen.fill(0);
            self.generation = 1;
        }
        self.generation
    }
}

#[derive(Debug, Default)]
struct BudgetTracker {
    work: usize,
    prior: BudgetOrigin,
}

impl BudgetTracker {
    fn add(
        &mut self,
        line_work: &mut usize,
        delta: usize,
    ) {
        self.work = self.work.saturating_add(delta);
        *line_work = line_work.saturating_add(delta);
    }

    fn record_line(
        &mut self,
        block: ScannedBlock,
        line_start: u64,
        line_end: u64,
    ) {
        match block {
            ScannedBlock::Archived { .. } => self.prior.record_archived(line_start, line_end),
            ScannedBlock::Active => self.prior.record_active(line_start, line_end),
        }
    }

    fn prior_origin_if_shared(
        &self,
        line_start: u64,
        line_work: usize,
        limit: usize,
    ) -> BudgetOrigin {
        if line_work >= limit {
            // This logical line alone exhausted the budget, so evicting
            // earlier rows cannot let it complete.
            BudgetOrigin::default()
        } else {
            self.prior.before(line_start)
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct RegexLineScanner {
    active: Option<ActiveLineScan>,
    dfa_caches: DfaCaches,
    total_budget: BudgetTracker,
    empty_budget: BudgetTracker,
}

impl RegexLineScanner {
    pub(crate) fn clear(&mut self) {
        if let Some(active) = self.active.take() {
            // Refund obsolete work from the discarded line so restarting it
            // after an edit or layout change does not double-charge the scan.
            self.total_budget.work = self
                .total_budget
                .work
                .saturating_sub(active.line_total_work);
            self.empty_budget.work = self
                .empty_budget
                .work
                .saturating_sub(active.line_empty_work);
        }
    }

    fn record_line_budget(
        &mut self,
        block: ScannedBlock,
        line_start: u64,
        line_end: u64,
        line_total_work: usize,
        line_empty_work: usize,
    ) {
        if line_total_work > 0 {
            self.total_budget.record_line(block, line_start, line_end);
        }
        if line_empty_work > 0 {
            self.empty_budget.record_line(block, line_start, line_end);
        }
    }

    fn complete_line(
        &mut self,
        active: ActiveLineScan,
        batch_matches: &mut Vec<MatchSpan>,
        line_end: u64,
    ) -> RegexLineStep {
        self.record_line_budget(
            active.block,
            active.line_start,
            line_end,
            active.line_total_work,
            active.line_empty_work,
        );
        batch_matches.extend(active.matches);
        RegexLineStep::LineDone { line_end }
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.active.is_none()
    }

    /// Exclusive end row of rows already read by the active logical line scan.
    pub(crate) fn touched_end(&self) -> Option<u64> {
        self.active.as_ref().map(|scan| scan.touched_end)
    }

    /// Return whether an in-progress line scan is no longer valid for the
    /// current document layout and scan cursor.
    pub(crate) fn is_stale(
        &self,
        first_row: u64,
        active_start: u64,
        active_base: u64,
        end_row: u64,
        next: u64,
    ) -> bool {
        let Some(active) = &self.active else {
            return false;
        };
        if active.line_start != next || active.line_start < first_row {
            return true;
        }
        match active.block {
            ScannedBlock::Archived { base, len } => base + len > active_start,
            ScannedBlock::Active => active.line_start < active_base || active.touched_end > end_row,
        }
    }

    pub(crate) fn step(
        &mut self,
        compiled: &CompiledRegex,
        rows_deque: &VecDeque<Row>,
        local_start: usize,
        block_base: u64,
        block_end: u64,
        line_start: u64,
        active_base: u64,
        cols: u32,
        batch_matches: &mut Vec<MatchSpan>,
        limit: usize,
        expired: &impl Fn() -> bool,
    ) -> RegexLineStep {
        self.step_with_limits(
            compiled,
            rows_deque,
            local_start,
            block_base,
            block_end,
            line_start,
            active_base,
            cols,
            batch_matches,
            limit,
            REGEX_MAX_EMPTY_MATCH_WORK,
            REGEX_MAX_TOTAL_WORK,
            SKIP_DEADLINE_CHECK_ROWS,
            expired,
        )
    }

    fn step_with_limits(
        &mut self,
        compiled: &CompiledRegex,
        rows_deque: &VecDeque<Row>,
        local_start: usize,
        block_base: u64,
        block_end: u64,
        line_start: u64,
        active_base: u64,
        cols: u32,
        batch_matches: &mut Vec<MatchSpan>,
        limit: usize,
        max_empty_work: usize,
        max_total_work: usize,
        skip_check_rows: usize,
        expired: &impl Fn() -> bool,
    ) -> RegexLineStep {
        let current_block = if block_base < active_base {
            ScannedBlock::Archived {
                base: block_base,
                len: block_end - block_base,
            }
        } else {
            ScannedBlock::Active
        };

        if let Some(active) = &self.active
            && (active.line_start != line_start
                || active.block != current_block
                || active.touched_end > block_end)
        {
            self.clear();
        }

        let view = BlockLineView::new(
            rows_deque,
            local_start,
            block_base,
            block_end,
            line_start,
            cols,
        );

        if self.active.is_none() {
            match view.first_segment_pos(
                CellBytePos {
                    row: line_start,
                    col: 0,
                    byte: 0,
                },
                skip_check_rows,
                expired,
            ) {
                SegmentSeek::Found(first_start) => {
                    let driver = self.start_driver(compiled, &view, first_start);
                    self.active = Some(ActiveLineScan {
                        block: current_block,
                        line_start,
                        touched_end: first_start.row.saturating_add(1),
                        line_total_work: 0,
                        line_empty_work: 0,
                        matches: Vec::new(),
                        driver,
                    });
                }
                SegmentSeek::LineEnd(line_end) => {
                    return RegexLineStep::LineDone { line_end };
                }
                SegmentSeek::Yielded { row, col } => {
                    self.active = Some(ActiveLineScan {
                        block: current_block,
                        line_start,
                        touched_end: row.saturating_add(1),
                        line_total_work: 0,
                        line_empty_work: 0,
                        matches: Vec::new(),
                        driver: StreamDriver::FindingLineEnd {
                            cursor_row: row,
                            cursor_col: col,
                            purpose: LineEndPurpose::FindSegmentStart,
                        },
                    });
                    return RegexLineStep::Yielded;
                }
            }
        }

        let mut active = self.active.take().expect("active line scan initialized");

        // Eviction can free match capacity while `FindingLineEnd` is paused on
        // a truncated wrapped line. Keep the previously omitted match and
        // resume scanning from after it rather than discarding it.
        if let StreamDriver::FindingLineEnd {
            purpose: LineEndPurpose::Truncated(span),
            ..
        } = active.driver
            && batch_matches.len() + active.matches.len() < limit
        {
            active.matches.push(span);
            let Some(next_pos) = view.advance_past_cell(span.end_row, span.end_col) else {
                return self.complete_line(active, batch_matches, span.end_row + 1);
            };
            match view.first_segment_pos(next_pos, skip_check_rows, expired) {
                SegmentSeek::Found(next_start) => {
                    active.note_row_read(next_start.row);
                    active.driver = self.start_driver(compiled, &view, next_start);
                    if expired() {
                        self.active = Some(active);
                        return RegexLineStep::Yielded;
                    }
                }
                SegmentSeek::LineEnd(line_end) => {
                    return self.complete_line(active, batch_matches, line_end);
                }
                SegmentSeek::Yielded { row, col } => {
                    active.note_row_read(row);
                    active.driver = StreamDriver::FindingLineEnd {
                        cursor_row: row,
                        cursor_col: col,
                        purpose: LineEndPurpose::FindSegmentStart,
                    };
                    self.active = Some(active);
                    return RegexLineStep::Yielded;
                }
            }
        }

        loop {
            let mut slice_work = 0usize;
            let outcome = match &mut active.driver {
                StreamDriver::DfaForward { .. } | StreamDriver::DfaReverse { .. } => {
                    step_dfa_driver(
                        compiled,
                        &mut self.dfa_caches,
                        &view,
                        &mut active.driver,
                        &mut active.touched_end,
                        &mut slice_work,
                        expired,
                    )
                }
                StreamDriver::PikeVm(vm) => step_pikevm_driver(
                    &compiled.nfa,
                    &view,
                    vm,
                    &mut active.touched_end,
                    &mut slice_work,
                    expired,
                ),
                StreamDriver::FindingLineEnd {
                    cursor_row,
                    cursor_col,
                    purpose,
                } => step_finding_line_end(
                    &view,
                    cursor_row,
                    cursor_col,
                    purpose,
                    &mut active.touched_end,
                    skip_check_rows,
                    expired,
                ),
            };
            self.total_budget
                .add(&mut active.line_total_work, slice_work);

            let exceeded_total = !matches!(
                active.driver,
                StreamDriver::FindingLineEnd {
                    purpose: LineEndPurpose::Incomplete(_) | LineEndPurpose::Truncated(_),
                    ..
                }
            ) && self.total_budget.work >= max_total_work;

            if exceeded_total {
                let prior_work = self.total_budget.prior_origin_if_shared(
                    active.line_start,
                    active.line_total_work,
                    max_total_work,
                );
                let start_row = active.touched_end.saturating_sub(1).max(active.line_start);
                active.driver = StreamDriver::FindingLineEnd {
                    cursor_row: start_row,
                    cursor_col: 0,
                    purpose: LineEndPurpose::Incomplete(prior_work),
                };
                continue;
            }

            match outcome {
                DriverOutcome::Yielded => {
                    self.active = Some(active);
                    return RegexLineStep::Yielded;
                }
                DriverOutcome::FallbackToPikeVm(search_start) => {
                    active.driver = StreamDriver::PikeVm(Box::new(PikeVmState::new(
                        &compiled.nfa,
                        search_start,
                    )));
                }
                DriverOutcome::LineEndFound { line_end, purpose } => match purpose {
                    LineEndPurpose::FindSegmentStart | LineEndPurpose::SkipDeadSegment => {
                        return self.complete_line(active, batch_matches, line_end);
                    }
                    LineEndPurpose::Truncated(span) => {
                        batch_matches.extend(active.matches);
                        return RegexLineStep::Truncated(OmittedMatch {
                            span,
                            line_start: active.line_start,
                            line_end,
                        });
                    }
                    LineEndPurpose::Incomplete(prior_work) => {
                        batch_matches.extend(active.matches);
                        return RegexLineStep::Incomplete(IncompleteStop {
                            line_start: active.line_start,
                            line_end,
                            prior_work,
                        });
                    }
                },
                DriverOutcome::SegmentStartFound(next_start) => {
                    active.note_row_read(next_start.row);
                    active.driver = restart_driver(
                        compiled,
                        &mut self.dfa_caches,
                        &view,
                        active.driver,
                        next_start,
                    );
                    if expired() {
                        self.active = Some(active);
                        return RegexLineStep::Yielded;
                    }
                }
                DriverOutcome::SegmentDone { next_after } => match next_after {
                    SegmentNext::EndOfLine(line_end) => {
                        return self.complete_line(active, batch_matches, line_end);
                    }
                    SegmentNext::AfterBarrier(pos) => {
                        match view.first_segment_pos(pos, skip_check_rows, expired) {
                            SegmentSeek::Found(next_start) => {
                                active.note_row_read(next_start.row);
                                active.driver = restart_driver(
                                    compiled,
                                    &mut self.dfa_caches,
                                    &view,
                                    active.driver,
                                    next_start,
                                );
                                if expired() {
                                    self.active = Some(active);
                                    return RegexLineStep::Yielded;
                                }
                            }
                            SegmentSeek::LineEnd(line_end) => {
                                return self.complete_line(active, batch_matches, line_end);
                            }
                            SegmentSeek::Yielded { row, col } => {
                                active.note_row_read(row);
                                active.driver = StreamDriver::FindingLineEnd {
                                    cursor_row: row,
                                    cursor_col: col,
                                    purpose: LineEndPurpose::FindSegmentStart,
                                };
                                self.active = Some(active);
                                return RegexLineStep::Yielded;
                            }
                        }
                    }
                    SegmentNext::SkipDeadSegment(pos) => {
                        active.driver = StreamDriver::FindingLineEnd {
                            cursor_row: pos.row,
                            cursor_col: pos.col,
                            purpose: LineEndPurpose::SkipDeadSegment,
                        };
                    }
                },
                DriverOutcome::EmptyMatch { at, attempt_work } => {
                    self.empty_budget
                        .add(&mut active.line_empty_work, attempt_work);
                    if self.empty_budget.work >= max_empty_work {
                        let prior_work = self.empty_budget.prior_origin_if_shared(
                            active.line_start,
                            active.line_empty_work,
                            max_empty_work,
                        );
                        let start_row = active.touched_end.saturating_sub(1).max(active.line_start);
                        active.driver = StreamDriver::FindingLineEnd {
                            cursor_row: start_row,
                            cursor_col: 0,
                            purpose: LineEndPurpose::Incomplete(prior_work),
                        };
                        continue;
                    }
                    let next_pos = match at {
                        LinePoint::EndOfLine { line_end } => {
                            return self.complete_line(active, batch_matches, line_end);
                        }
                        LinePoint::Barrier { after } => Some(after),
                        LinePoint::Byte(pos) => view.advance_one_utf8_char(pos),
                    };
                    let Some(next_pos) = next_pos else {
                        let start_row = active.touched_end.saturating_sub(1).max(active.line_start);
                        active.driver = StreamDriver::FindingLineEnd {
                            cursor_row: start_row,
                            cursor_col: 0,
                            purpose: LineEndPurpose::FindSegmentStart,
                        };
                        continue;
                    };
                    match view.first_segment_pos(next_pos, skip_check_rows, expired) {
                        SegmentSeek::Found(next_start) => {
                            active.note_row_read(next_start.row);
                            active.driver = restart_driver(
                                compiled,
                                &mut self.dfa_caches,
                                &view,
                                active.driver,
                                next_start,
                            );
                            if expired() {
                                self.active = Some(active);
                                return RegexLineStep::Yielded;
                            }
                        }
                        SegmentSeek::LineEnd(line_end) => {
                            return self.complete_line(active, batch_matches, line_end);
                        }
                        SegmentSeek::Yielded { row, col } => {
                            active.note_row_read(row);
                            active.driver = StreamDriver::FindingLineEnd {
                                cursor_row: row,
                                cursor_col: col,
                                purpose: LineEndPurpose::FindSegmentStart,
                            };
                            self.active = Some(active);
                            return RegexLineStep::Yielded;
                        }
                    }
                }
                DriverOutcome::Match { start, last_byte } => {
                    let end_col = view.extended_end_col(last_byte.row, last_byte.col);
                    let span = MatchSpan {
                        row: start.row,
                        start_col: start.col,
                        end_col,
                        end_row: last_byte.row,
                    };
                    if batch_matches.len() + active.matches.len() == limit {
                        let row = view.row(last_byte.row);
                        if !row.wrapped || last_byte.row + 1 == block_end {
                            batch_matches.extend(active.matches);
                            return RegexLineStep::Truncated(OmittedMatch {
                                span,
                                line_start: active.line_start,
                                line_end: last_byte.row + 1,
                            });
                        }
                        active.driver = StreamDriver::FindingLineEnd {
                            cursor_row: last_byte.row + 1,
                            cursor_col: 0,
                            purpose: LineEndPurpose::Truncated(span),
                        };
                        continue;
                    }
                    active.matches.push(span);
                    let Some(next_pos) = view.advance_past_cell(last_byte.row, end_col) else {
                        return self.complete_line(active, batch_matches, last_byte.row + 1);
                    };
                    match view.first_segment_pos(next_pos, skip_check_rows, expired) {
                        SegmentSeek::Found(next_start) => {
                            active.note_row_read(next_start.row);
                            active.driver = restart_driver(
                                compiled,
                                &mut self.dfa_caches,
                                &view,
                                active.driver,
                                next_start,
                            );
                            if expired() {
                                self.active = Some(active);
                                return RegexLineStep::Yielded;
                            }
                        }
                        SegmentSeek::LineEnd(line_end) => {
                            return self.complete_line(active, batch_matches, line_end);
                        }
                        SegmentSeek::Yielded { row, col } => {
                            active.note_row_read(row);
                            active.driver = StreamDriver::FindingLineEnd {
                                cursor_row: row,
                                cursor_col: col,
                                purpose: LineEndPurpose::FindSegmentStart,
                            };
                            self.active = Some(active);
                            return RegexLineStep::Yielded;
                        }
                    }
                }
            }
        }
    }

    fn start_driver(
        &mut self,
        compiled: &CompiledRegex,
        view: &BlockLineView<'_>,
        search_start: CellBytePos,
    ) -> StreamDriver {
        if let (Some(fwd_dfa), Some(rev_dfa)) = (&compiled.fwd_dfa, &compiled.rev_dfa) {
            let (fwd_cache, _, _, _) = self.dfa_caches.ensure(fwd_dfa, rev_dfa);
            if let Some(driver) = start_dfa_forward(fwd_dfa, fwd_cache, view, search_start) {
                return driver;
            }
        }
        StreamDriver::PikeVm(Box::new(PikeVmState::new(&compiled.nfa, search_start)))
    }
}

fn restart_driver(
    compiled: &CompiledRegex,
    caches: &mut DfaCaches,
    view: &BlockLineView<'_>,
    previous: StreamDriver,
    search_start: CellBytePos,
) -> StreamDriver {
    match previous {
        // Stay on the PikeVM for the rest of a logical line once a DFA quit
        // forced fallback, avoiding repeated quit overhead on every match.
        StreamDriver::PikeVm(mut vm) => {
            vm.reset_for_search(search_start);
            StreamDriver::PikeVm(vm)
        }
        StreamDriver::DfaForward { .. }
        | StreamDriver::DfaReverse { .. }
        | StreamDriver::FindingLineEnd { .. } => {
            if let (Some(fwd_dfa), Some(rev_dfa)) = (&compiled.fwd_dfa, &compiled.rev_dfa) {
                let (fwd_cache, _, _, _) = caches.ensure(fwd_dfa, rev_dfa);
                if let Some(driver) = start_dfa_forward(fwd_dfa, fwd_cache, view, search_start) {
                    return driver;
                }
            }
            StreamDriver::PikeVm(Box::new(PikeVmState::new(&compiled.nfa, search_start)))
        }
    }
}

enum SegmentSeek {
    Found(CellBytePos),
    LineEnd(u64),
    Yielded { row: u64, col: u32 },
}

struct BlockLineView<'a> {
    rows: &'a VecDeque<Row>,
    local_start: usize,
    block_base: u64,
    block_end: u64,
    line_start: u64,
    cols: u32,
    cached_row_len: Cell<Option<(u64, usize)>>,
}

impl<'a> BlockLineView<'a> {
    fn new(
        rows: &'a VecDeque<Row>,
        local_start: usize,
        block_base: u64,
        block_end: u64,
        line_start: u64,
        cols: u32,
    ) -> Self {
        Self {
            rows,
            local_start,
            block_base,
            block_end,
            line_start,
            cols,
            cached_row_len: Cell::new(None),
        }
    }

    fn row(
        &self,
        row_id: u64,
    ) -> &'a Row {
        &self.rows[self.local_start + (row_id - self.block_base) as usize]
    }

    fn searchable_cells_for(
        &self,
        row_id: u64,
    ) -> (&'a Row, &'a [SmolStr]) {
        let row = self.row(row_id);
        if let Some((cached_id, len)) = self.cached_row_len.get()
            && cached_id == row_id
        {
            return (row, &row.cells[..len]);
        }
        let cells = searchable_cells(row, self.cols);
        self.cached_row_len.set(Some((row_id, cells.len())));
        (row, cells)
    }

    fn extended_end_col(
        &self,
        row_id: u64,
        col: u32,
    ) -> u32 {
        let (row, cells) = self.searchable_cells_for(row_id);
        let mut end_col = col as usize;
        while cells.get(end_col + 1).is_some_and(SmolStr::is_empty)
            && !is_reserved_cell(row, end_col + 1)
        {
            end_col += 1;
        }
        end_col as u32
    }

    /// Skip reserved or empty cells starting at `pos` to find the first
    /// non-reserved text byte of the next searchable segment in the logical
    /// line, yielding on the deadline after `skip_check_work` units of work.
    fn first_segment_pos(
        &self,
        mut pos: CellBytePos,
        skip_check_work: usize,
        expired: &impl Fn() -> bool,
    ) -> SegmentSeek {
        let interval = skip_check_work.max(1);
        let mut work = 0usize;
        let mut next_check = interval;
        while pos.row < self.block_end {
            if check_deadline_interval(work, &mut next_check, interval, expired) {
                return SegmentSeek::Yielded {
                    row: pos.row,
                    col: pos.col,
                };
            }
            let (row, cells) = self.searchable_cells_for(pos.row);
            let has_sized = !row.sized_text.is_empty();
            while (pos.col as usize) < cells.len() {
                if pos.byte == 0
                    && check_deadline_interval(work, &mut next_check, interval, expired)
                {
                    return SegmentSeek::Yielded {
                        row: pos.row,
                        col: pos.col,
                    };
                }
                let col = pos.col as usize;
                if has_sized
                    && let Some(slice) = row.sized_text_at(col)
                    && slice.row_offset != 0
                {
                    pos.col = (slice.col + slice.width) as u32;
                    pos.byte = 0;
                    work = work.saturating_add(1);
                    continue;
                }
                let text = font41::drcs_cell_text(&cells[col]);
                if pos.byte < text.len() {
                    return SegmentSeek::Found(pos);
                }
                pos.col += 1;
                pos.byte = 0;
                work = work.saturating_add(1);
            }
            if !row.wrapped || pos.row + 1 == self.block_end {
                return SegmentSeek::LineEnd(pos.row + 1);
            }
            pos.row += 1;
            pos.col = 0;
            pos.byte = 0;
            work = work.saturating_add(1);
        }
        SegmentSeek::LineEnd(self.block_end)
    }

    /// Inspect the next event at or after `pos` within the current segment.
    /// Stops at reserved cells (`Barrier`) or true logical line end
    /// (`EndOfLine`).
    fn next_in_segment(
        &self,
        mut pos: CellBytePos,
    ) -> (LinePoint, Option<(u8, CellBytePos)>) {
        while pos.row < self.block_end {
            let (row, cells) = self.searchable_cells_for(pos.row);
            while (pos.col as usize) < cells.len() {
                let col = pos.col as usize;
                if is_reserved_cell(row, col) {
                    let after = CellBytePos {
                        row: pos.row,
                        col: pos.col + 1,
                        byte: 0,
                    };
                    return (LinePoint::Barrier { after }, None);
                }
                let text = font41::drcs_cell_text(&cells[col]);
                if pos.byte < text.len() {
                    let byte = text.as_bytes()[pos.byte];
                    let next_cursor = if pos.byte + 1 < text.len() {
                        CellBytePos {
                            row: pos.row,
                            col: pos.col,
                            byte: pos.byte + 1,
                        }
                    } else {
                        CellBytePos {
                            row: pos.row,
                            col: pos.col + 1,
                            byte: 0,
                        }
                    };
                    return (LinePoint::Byte(pos), Some((byte, next_cursor)));
                }
                pos.col += 1;
                pos.byte = 0;
            }
            if !row.wrapped || pos.row + 1 == self.block_end {
                return (
                    LinePoint::EndOfLine {
                        line_end: pos.row + 1,
                    },
                    None,
                );
            }
            pos.row += 1;
            pos.col = 0;
            pos.byte = 0;
        }
        (
            LinePoint::EndOfLine {
                line_end: self.block_end,
            },
            None,
        )
    }

    fn normalize_segment_point(
        &self,
        pos: CellBytePos,
    ) -> LinePoint {
        self.next_in_segment(pos).0
    }

    fn prev_boundary_before(
        &self,
        pos: CellBytePos,
    ) -> PrevBoundary {
        if pos.byte > 0 {
            let (_, cells) = self.searchable_cells_for(pos.row);
            let text = font41::drcs_cell_text(&cells[pos.col as usize]);
            let prev_byte = pos.byte - 1;
            return PrevBoundary::Byte {
                byte: text.as_bytes()[prev_byte],
                pos: CellBytePos {
                    row: pos.row,
                    col: pos.col,
                    byte: prev_byte,
                },
            };
        }
        let mut row_id = pos.row;
        let mut col_end = pos.col as usize;
        loop {
            let (row, cells) = self.searchable_cells_for(row_id);
            let limit = col_end.min(cells.len());
            for col in (0..limit).rev() {
                if is_reserved_cell(row, col) {
                    return PrevBoundary::Barrier;
                }
                let text = font41::drcs_cell_text(&cells[col]);
                if !text.is_empty() {
                    let last = text.len() - 1;
                    return PrevBoundary::Byte {
                        byte: text.as_bytes()[last],
                        pos: CellBytePos {
                            row: row_id,
                            col: col as u32,
                            byte: last,
                        },
                    };
                }
            }
            if row_id == self.line_start {
                return PrevBoundary::LineStart;
            }
            row_id -= 1;
            col_end = usize::MAX;
        }
    }

    fn byte_at(
        &self,
        pos: CellBytePos,
    ) -> u8 {
        let (_, cells) = self.searchable_cells_for(pos.row);
        font41::drcs_cell_text(&cells[pos.col as usize]).as_bytes()[pos.byte]
    }

    fn is_char_boundary(
        &self,
        pos: CellBytePos,
    ) -> bool {
        let (_, cells) = self.searchable_cells_for(pos.row);
        font41::drcs_cell_text(&cells[pos.col as usize]).is_char_boundary(pos.byte)
    }

    fn advance_one_utf8_char(
        &self,
        pos: CellBytePos,
    ) -> Option<CellBytePos> {
        let (_, cells) = self.searchable_cells_for(pos.row);
        let bytes = font41::drcs_cell_text(cells.get(pos.col as usize)?).as_bytes();
        if pos.byte >= bytes.len() {
            return None;
        }
        let mut next_byte = pos.byte + 1;
        while next_byte < bytes.len() && (bytes[next_byte] & 0xC0) == 0x80 {
            next_byte += 1;
        }
        if next_byte < bytes.len() {
            Some(CellBytePos {
                row: pos.row,
                col: pos.col,
                byte: next_byte,
            })
        } else {
            Some(CellBytePos {
                row: pos.row,
                col: pos.col + 1,
                byte: 0,
            })
        }
    }

    fn advance_past_cell(
        &self,
        row_id: u64,
        end_col: u32,
    ) -> Option<CellBytePos> {
        let (row, cells) = self.searchable_cells_for(row_id);
        if (end_col as usize) + 1 < cells.len() {
            Some(CellBytePos {
                row: row_id,
                col: end_col + 1,
                byte: 0,
            })
        } else if row.wrapped && row_id + 1 < self.block_end {
            Some(CellBytePos {
                row: row_id + 1,
                col: 0,
                byte: 0,
            })
        } else {
            None
        }
    }

    fn look_context_at(
        &self,
        point: LinePoint,
    ) -> LookContext {
        let (prev_buf, prev_len, at_line_start) = match point {
            LinePoint::Byte(pos) => self.prev_char_bytes(pos),
            LinePoint::Barrier { after } => {
                let barrier_pos = CellBytePos {
                    row: after.row,
                    col: after.col - 1,
                    byte: 0,
                };
                self.prev_char_bytes(barrier_pos)
            }
            LinePoint::EndOfLine { line_end } => self.last_char_bytes_before(line_end),
        };
        let (next_buf, next_len, at_line_end) = match point {
            LinePoint::Byte(pos) => self.next_char_bytes(pos),
            LinePoint::Barrier { .. } => ([0, 0, 0, 0], 1, false),
            LinePoint::EndOfLine { .. } => ([0; 4], 0, true),
        };
        let mut window = [0u8; 8];
        window[..prev_len].copy_from_slice(&prev_buf[..prev_len]);
        window[prev_len..prev_len + next_len].copy_from_slice(&next_buf[..next_len]);
        LookContext {
            window,
            prev_len,
            total_len: prev_len + next_len,
            at_line_start,
            at_line_end,
        }
    }

    fn prev_char_bytes(
        &self,
        pos: CellBytePos,
    ) -> ([u8; 4], usize, bool) {
        match self.prev_boundary_before(pos) {
            PrevBoundary::LineStart => ([0; 4], 0, true),
            PrevBoundary::Barrier => ([0, 0, 0, 0], 1, false),
            PrevBoundary::Byte { pos: prev, .. } => {
                let (_, cells) = self.searchable_cells_for(prev.row);
                let bytes = font41::drcs_cell_text(&cells[prev.col as usize]).as_bytes();
                let end = prev.byte + 1;
                let mut start = prev.byte;
                while start > 0 && end - start < 4 && (bytes[start] & 0xC0) == 0x80 {
                    start -= 1;
                }
                let len = end - start;
                let mut buf = [0u8; 4];
                buf[..len].copy_from_slice(&bytes[start..end]);
                (buf, len, false)
            }
        }
    }

    fn last_char_bytes_before(
        &self,
        line_end: u64,
    ) -> ([u8; 4], usize, bool) {
        let mut row_id = line_end;
        while row_id > self.line_start {
            row_id -= 1;
            let (row, cells) = self.searchable_cells_for(row_id);
            for col in (0..cells.len()).rev() {
                if is_reserved_cell(row, col) {
                    return ([0, 0, 0, 0], 1, false);
                }
                let text = font41::drcs_cell_text(&cells[col]);
                if let Some(ch) = text.chars().next_back() {
                    let mut buf = [0u8; 4];
                    let len = ch.encode_utf8(&mut buf).len();
                    return (buf, len, false);
                }
            }
        }
        ([0; 4], 0, true)
    }

    fn next_char_bytes(
        &self,
        pos: CellBytePos,
    ) -> ([u8; 4], usize, bool) {
        let (_, cells) = self.searchable_cells_for(pos.row);
        let bytes = font41::drcs_cell_text(&cells[pos.col as usize]).as_bytes();
        let start = pos.byte;
        let mut end = (start + 1).min(bytes.len());
        while end < bytes.len() && end - start < 4 && (bytes[end] & 0xC0) == 0x80 {
            end += 1;
        }
        let len = end - start;
        let mut buf = [0u8; 4];
        buf[..len].copy_from_slice(&bytes[start..end]);
        (buf, len, false)
    }
}

struct LookContext {
    window: [u8; 8],
    prev_len: usize,
    total_len: usize,
    at_line_start: bool,
    at_line_end: bool,
}

impl LookContext {
    fn prev_byte(&self) -> Option<u8> {
        (self.prev_len > 0).then(|| self.window[self.prev_len - 1])
    }

    fn next_byte(&self) -> Option<u8> {
        (self.prev_len < self.total_len).then(|| self.window[self.prev_len])
    }

    fn matches(
        &self,
        matcher: &regex_automata::util::look::LookMatcher,
        look: Look,
    ) -> bool {
        match look {
            Look::Start => self.at_line_start,
            Look::End => self.at_line_end,
            Look::StartLF => self.at_line_start || self.prev_byte() == Some(b'\n'),
            Look::EndLF => self.at_line_end || self.next_byte() == Some(b'\n'),
            Look::StartCRLF => {
                self.at_line_start
                    || self.prev_byte() == Some(b'\n')
                    || (self.prev_byte() == Some(b'\r') && self.next_byte() != Some(b'\n'))
            }
            Look::EndCRLF => {
                self.at_line_end
                    || self.next_byte() == Some(b'\r')
                    || (self.next_byte() == Some(b'\n') && self.prev_byte() != Some(b'\r'))
            }
            Look::WordAscii
            | Look::WordAsciiNegate
            | Look::WordUnicode
            | Look::WordUnicodeNegate
            | Look::WordStartAscii
            | Look::WordEndAscii
            | Look::WordStartUnicode
            | Look::WordEndUnicode
            | Look::WordStartHalfAscii
            | Look::WordEndHalfAscii
            | Look::WordStartHalfUnicode
            | Look::WordEndHalfUnicode => {
                matcher.matches(look, &self.window[..self.total_len], self.prev_len)
            }
        }
    }
}

enum SegmentNext {
    EndOfLine(u64),
    AfterBarrier(CellBytePos),
    SkipDeadSegment(CellBytePos),
}

enum DriverOutcome {
    Yielded,
    FallbackToPikeVm(CellBytePos),
    LineEndFound {
        line_end: u64,
        purpose: LineEndPurpose,
    },
    SegmentStartFound(CellBytePos),
    SegmentDone {
        next_after: SegmentNext,
    },
    EmptyMatch {
        at: LinePoint,
        attempt_work: usize,
    },
    Match {
        start: CellBytePos,
        last_byte: CellBytePos,
    },
}

fn step_finding_line_end(
    view: &BlockLineView<'_>,
    cursor_row: &mut u64,
    cursor_col: &mut u32,
    purpose: &mut LineEndPurpose,
    touched_end: &mut u64,
    skip_check_rows: usize,
    expired: &impl Fn() -> bool,
) -> DriverOutcome {
    if matches!(*purpose, LineEndPurpose::FindSegmentStart) {
        let start = CellBytePos {
            row: *cursor_row,
            col: *cursor_col,
            byte: 0,
        };
        return match view.first_segment_pos(start, skip_check_rows, expired) {
            SegmentSeek::Found(pos) => {
                *touched_end = (*touched_end).max(pos.row + 1);
                DriverOutcome::SegmentStartFound(pos)
            }
            SegmentSeek::LineEnd(line_end) => {
                *touched_end = (*touched_end).max(line_end);
                DriverOutcome::LineEndFound {
                    line_end,
                    purpose: *purpose,
                }
            }
            SegmentSeek::Yielded { row, col } => {
                *cursor_row = row;
                *cursor_col = col;
                *touched_end = (*touched_end).max(row + 1);
                DriverOutcome::Yielded
            }
        };
    }

    let interval = skip_check_rows.max(1);
    let mut work = 0usize;
    let mut next_check = interval;
    let seek_barrier = matches!(*purpose, LineEndPurpose::SkipDeadSegment);
    while *cursor_row < view.block_end {
        if check_deadline_interval(work, &mut next_check, interval, expired) {
            return DriverOutcome::Yielded;
        }
        *touched_end = (*touched_end).max(*cursor_row + 1);
        let row = view.row(*cursor_row);
        if seek_barrier && !row.sized_text.is_empty() {
            let start_col = *cursor_col as usize;
            let start_slice = row
                .sized_text
                .partition_point(|slice| slice.col + slice.width <= start_col);
            let mut searchable_len = None;
            for slice in &row.sized_text[start_slice..] {
                if check_deadline_interval(work, &mut next_check, interval, expired) {
                    *cursor_col = slice.col.max(start_col) as u32;
                    return DriverOutcome::Yielded;
                }
                work = work.saturating_add(1);
                if slice.row_offset == 0 {
                    continue;
                }
                let cells_len = *searchable_len
                    .get_or_insert_with(|| view.searchable_cells_for(*cursor_row).1.len());
                if slice.col >= cells_len {
                    break;
                }
                let after = CellBytePos {
                    row: *cursor_row,
                    col: (slice.col + slice.width).min(cells_len) as u32,
                    byte: 0,
                };
                match view.first_segment_pos(after, skip_check_rows, expired) {
                    SegmentSeek::Found(pos) => {
                        *touched_end = (*touched_end).max(pos.row + 1);
                        return DriverOutcome::SegmentStartFound(pos);
                    }
                    SegmentSeek::LineEnd(line_end) => {
                        *touched_end = (*touched_end).max(line_end);
                        return DriverOutcome::LineEndFound {
                            line_end,
                            purpose: *purpose,
                        };
                    }
                    SegmentSeek::Yielded { row, col } => {
                        *cursor_row = row;
                        *cursor_col = col;
                        *purpose = LineEndPurpose::FindSegmentStart;
                        *touched_end = (*touched_end).max(row + 1);
                        return DriverOutcome::Yielded;
                    }
                }
            }
        }
        if !row.wrapped || *cursor_row + 1 == view.block_end {
            return DriverOutcome::LineEndFound {
                line_end: *cursor_row + 1,
                purpose: *purpose,
            };
        }
        *cursor_row += 1;
        *cursor_col = 0;
        work = work.saturating_add(1);
    }
    DriverOutcome::LineEndFound {
        line_end: view.block_end,
        purpose: *purpose,
    }
}

fn start_dfa_forward(
    fwd_dfa: &hybrid::dfa::DFA,
    fwd_cache: &mut hybrid::dfa::Cache,
    view: &BlockLineView<'_>,
    search_start: CellBytePos,
) -> Option<StreamDriver> {
    let prev = view.prev_boundary_before(search_start);
    let sid = match prev {
        PrevBoundary::LineStart => {
            let input = Input::new(&[][..]).anchored(Anchored::No);
            fwd_dfa.start_state_forward(fwd_cache, &input).ok()?
        }
        PrevBoundary::Barrier => {
            let buf = [0u8];
            let input = Input::new(&buf[..]).range(1..1).anchored(Anchored::No);
            fwd_dfa.start_state_forward(fwd_cache, &input).ok()?
        }
        PrevBoundary::Byte { byte, .. } => {
            let buf = [byte];
            let input = Input::new(&buf[..]).range(1..1).anchored(Anchored::No);
            fwd_dfa.start_state_forward(fwd_cache, &input).ok()?
        }
    };
    if sid.is_quit() {
        return None;
    }
    Some(StreamDriver::DfaForward {
        search_start,
        cursor: search_start,
        prev_pos: None,
        sid,
        last_match: None,
        attempt_work: 0,
    })
}

fn start_dfa_reverse(
    rev_dfa: &hybrid::dfa::DFA,
    rev_cache: &mut hybrid::dfa::Cache,
    search_start: CellBytePos,
    end: DfaMatchEnd,
    last_byte: CellBytePos,
    attempt_work: usize,
) -> Option<StreamDriver> {
    let sid = match end.after {
        BoundaryAfterMatch::EndOfLine { .. } => {
            let input = Input::new(&[][..]).anchored(Anchored::Yes);
            rev_dfa.start_state_reverse(rev_cache, &input).ok()?
        }
        BoundaryAfterMatch::Barrier { .. } => {
            let buf = [0u8];
            let input = Input::new(&buf[..]).range(0..0).anchored(Anchored::Yes);
            rev_dfa.start_state_reverse(rev_cache, &input).ok()?
        }
        BoundaryAfterMatch::Byte { byte, .. } => {
            let buf = [byte];
            let input = Input::new(&buf[..]).range(0..0).anchored(Anchored::Yes);
            rev_dfa.start_state_reverse(rev_cache, &input).ok()?
        }
    };
    if sid.is_quit() {
        return None;
    }
    Some(StreamDriver::DfaReverse {
        search_start,
        end,
        last_byte,
        cursor: last_byte,
        after_cursor: RevMatchStart::AfterEnd,
        sid,
        best_start: None,
        attempt_work,
    })
}

/// Step a lazy DFA by one input byte, charging `nfa_state_cost` whenever the
/// transition is not already cached (including uncached transitions that land
/// on an existing state without growing cache memory).
fn step_dfa_byte(
    dfa: &hybrid::dfa::DFA,
    cache: &mut hybrid::dfa::Cache,
    tagged_seen: &mut TaggedTransCache,
    sid: hybrid::LazyStateID,
    byte: u8,
    nfa_state_cost: usize,
) -> Result<(hybrid::LazyStateID, usize), hybrid::CacheError> {
    if !sid.is_tagged() {
        let cached = dfa.next_state_untagged(cache, sid, byte);
        if !cached.is_unknown() {
            return Ok((cached, 1));
        }
        let next = dfa.next_state(cache, sid, byte)?;
        return Ok((next, nfa_state_cost));
    }
    let class = u16::from(dfa.byte_classes().get(byte));
    let clears_before = cache.clear_count();
    let mem_before = cache.memory_usage();
    let next = dfa.next_state(cache, sid, byte)?;
    let clears_after = cache.clear_count();
    let known_cached = if clears_after == clears_before {
        let already_seen = tagged_seen.check_and_mark(sid, class, clears_after);
        already_seen && cache.memory_usage() == mem_before
    } else {
        false
    };
    let cost = if known_cached { 1 } else { nfa_state_cost };
    Ok((next, cost))
}

fn step_dfa_eoi(
    dfa: &hybrid::dfa::DFA,
    cache: &mut hybrid::dfa::Cache,
    tagged_seen: &mut TaggedTransCache,
    sid: hybrid::LazyStateID,
    nfa_state_cost: usize,
) -> Result<(hybrid::LazyStateID, usize), hybrid::CacheError> {
    const EOI_CLASS: u16 = 256;
    let clears_before = cache.clear_count();
    let mem_before = cache.memory_usage();
    let next = dfa.next_eoi_state(cache, sid)?;
    let clears_after = cache.clear_count();
    let known_cached = if clears_after == clears_before {
        let already_seen = tagged_seen.check_and_mark(sid, EOI_CLASS, clears_after);
        already_seen && cache.memory_usage() == mem_before
    } else {
        false
    };
    let cost = if known_cached { 1 } else { nfa_state_cost };
    Ok((next, cost))
}

fn check_deadline_interval(
    work: usize,
    next_check: &mut usize,
    interval: usize,
    expired: &impl Fn() -> bool,
) -> bool {
    if work < *next_check {
        return false;
    }
    *next_check = work.saturating_add(interval);
    expired()
}

fn step_dfa_driver(
    compiled: &CompiledRegex,
    caches: &mut DfaCaches,
    view: &BlockLineView<'_>,
    driver: &mut StreamDriver,
    touched_end: &mut u64,
    slice_work: &mut usize,
    expired: &impl Fn() -> bool,
) -> DriverOutcome {
    let (Some(fwd_dfa), Some(rev_dfa)) = (&compiled.fwd_dfa, &compiled.rev_dfa) else {
        let start = match driver {
            StreamDriver::DfaForward { search_start, .. }
            | StreamDriver::DfaReverse { search_start, .. } => *search_start,
            StreamDriver::PikeVm(vm) => vm.search_start,
            StreamDriver::FindingLineEnd { .. } => unreachable!(),
        };
        return DriverOutcome::FallbackToPikeVm(start);
    };
    let nfa_state_cost = compiled.nfa.states().len().max(1);
    let (fwd_cache, fwd_tagged, rev_cache, rev_tagged) = caches.ensure(fwd_dfa, rev_dfa);
    let mut fwd_work_this_slice = 0usize;
    let mut next_deadline_check = DFA_DEADLINE_CHECK_BYTES;

    if let StreamDriver::DfaForward {
        search_start,
        cursor,
        prev_pos,
        sid,
        last_match,
        attempt_work,
    } = driver
    {
        let segment_end_boundary = 'scan: loop {
            if check_deadline_interval(
                fwd_work_this_slice,
                &mut next_deadline_check,
                DFA_DEADLINE_CHECK_BYTES,
                expired,
            ) {
                *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                *attempt_work = attempt_work.saturating_add(fwd_work_this_slice);
                return DriverOutcome::Yielded;
            }
            if cursor.row >= view.block_end {
                let Ok((next_sid, cost)) =
                    step_dfa_eoi(fwd_dfa, fwd_cache, fwd_tagged, *sid, nfa_state_cost)
                else {
                    *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                    return DriverOutcome::FallbackToPikeVm(*search_start);
                };
                fwd_work_this_slice = fwd_work_this_slice.saturating_add(cost);
                *sid = next_sid;
                if sid.is_quit() {
                    *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                    return DriverOutcome::FallbackToPikeVm(*search_start);
                }
                if sid.is_match() {
                    *last_match = Some(DfaMatchEnd {
                        after: BoundaryAfterMatch::EndOfLine {
                            line_end: view.block_end,
                        },
                        last_byte: *prev_pos,
                    });
                }
                break 'scan Some(SegmentNext::EndOfLine(view.block_end));
            }
            *touched_end = (*touched_end).max(cursor.row + 1);
            let (row, cells) = view.searchable_cells_for(cursor.row);
            let has_sized = !row.sized_text.is_empty();
            while (cursor.col as usize) < cells.len() {
                if check_deadline_interval(
                    fwd_work_this_slice,
                    &mut next_deadline_check,
                    DFA_DEADLINE_CHECK_BYTES,
                    expired,
                ) {
                    *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                    *attempt_work = attempt_work.saturating_add(fwd_work_this_slice);
                    return DriverOutcome::Yielded;
                }
                let col = cursor.col as usize;
                if has_sized && is_reserved_cell(row, col) {
                    let after = CellBytePos {
                        row: cursor.row,
                        col: cursor.col + 1,
                        byte: 0,
                    };
                    let Ok((next_sid, cost)) =
                        step_dfa_byte(fwd_dfa, fwd_cache, fwd_tagged, *sid, b'\0', nfa_state_cost)
                    else {
                        *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                        return DriverOutcome::FallbackToPikeVm(*search_start);
                    };
                    fwd_work_this_slice = fwd_work_this_slice.saturating_add(cost);
                    *sid = next_sid;
                    if next_sid.is_quit() {
                        *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                        return DriverOutcome::FallbackToPikeVm(*search_start);
                    }
                    if next_sid.is_match() {
                        *last_match = Some(DfaMatchEnd {
                            after: BoundaryAfterMatch::Barrier { after },
                            last_byte: *prev_pos,
                        });
                    }
                    break 'scan Some(SegmentNext::AfterBarrier(after));
                }
                let bytes = font41::drcs_cell_text(&cells[col]).as_bytes();
                while cursor.byte < bytes.len() {
                    if check_deadline_interval(
                        fwd_work_this_slice,
                        &mut next_deadline_check,
                        DFA_DEADLINE_CHECK_BYTES,
                        expired,
                    ) {
                        *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                        *attempt_work = attempt_work.saturating_add(fwd_work_this_slice);
                        return DriverOutcome::Yielded;
                    }
                    let pos = *cursor;
                    let byte = bytes[pos.byte];
                    let Ok((next_sid, cost)) =
                        step_dfa_byte(fwd_dfa, fwd_cache, fwd_tagged, *sid, byte, nfa_state_cost)
                    else {
                        *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                        return DriverOutcome::FallbackToPikeVm(*search_start);
                    };
                    fwd_work_this_slice = fwd_work_this_slice.saturating_add(cost);
                    *sid = next_sid;
                    if next_sid.is_tagged() {
                        if next_sid.is_match() {
                            *last_match = Some(DfaMatchEnd {
                                after: BoundaryAfterMatch::Byte { byte, pos },
                                last_byte: *prev_pos,
                            });
                        } else if next_sid.is_dead() {
                            break 'scan None;
                        } else if next_sid.is_quit() {
                            *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                            return DriverOutcome::FallbackToPikeVm(*search_start);
                        }
                    }
                    *prev_pos = Some(pos);
                    cursor.byte += 1;
                }
                cursor.col += 1;
                cursor.byte = 0;
            }
            if !row.wrapped || cursor.row + 1 == view.block_end {
                let line_end = cursor.row + 1;
                let Ok((next_sid, cost)) =
                    step_dfa_eoi(fwd_dfa, fwd_cache, fwd_tagged, *sid, nfa_state_cost)
                else {
                    *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                    return DriverOutcome::FallbackToPikeVm(*search_start);
                };
                fwd_work_this_slice = fwd_work_this_slice.saturating_add(cost);
                *sid = next_sid;
                if sid.is_quit() {
                    *slice_work = slice_work.saturating_add(fwd_work_this_slice);
                    return DriverOutcome::FallbackToPikeVm(*search_start);
                }
                if sid.is_match() {
                    *last_match = Some(DfaMatchEnd {
                        after: BoundaryAfterMatch::EndOfLine { line_end },
                        last_byte: *prev_pos,
                    });
                }
                break 'scan Some(SegmentNext::EndOfLine(line_end));
            }
            cursor.row += 1;
            cursor.col = 0;
            cursor.byte = 0;
        };

        *slice_work = slice_work.saturating_add(fwd_work_this_slice);
        *attempt_work = attempt_work.saturating_add(fwd_work_this_slice);
        let search_start = *search_start;
        let dead_cursor = *cursor;
        let attempt_work = *attempt_work;
        let Some(found_end) = *last_match else {
            let next_after =
                segment_end_boundary.unwrap_or(SegmentNext::SkipDeadSegment(dead_cursor));
            return DriverOutcome::SegmentDone { next_after };
        };

        // In UTF-8 mode a match ending on a UTF-8 continuation byte can only
        // come from a zero-width ASCII assertion such as `(?-u:\B)`. Skip the
        // reverse scan and let the empty-match step advance to the next scalar.
        if let BoundaryAfterMatch::Byte { pos, .. } = found_end.after
            && !view.is_char_boundary(pos)
        {
            return DriverOutcome::EmptyMatch {
                at: LinePoint::Byte(pos),
                attempt_work,
            };
        }

        let Some(last_byte) = found_end.last_byte else {
            let at = match found_end.after {
                BoundaryAfterMatch::Byte { pos, .. } => LinePoint::Byte(pos),
                BoundaryAfterMatch::Barrier { after } => LinePoint::Barrier { after },
                BoundaryAfterMatch::EndOfLine { line_end } => LinePoint::EndOfLine { line_end },
            };
            return DriverOutcome::EmptyMatch { at, attempt_work };
        };

        let rev_mem_before = rev_cache.memory_usage();
        let rev_clears_before = rev_cache.clear_count();
        let Some(rev_driver) = start_dfa_reverse(
            rev_dfa,
            rev_cache,
            search_start,
            found_end,
            last_byte,
            attempt_work,
        ) else {
            return DriverOutcome::FallbackToPikeVm(search_start);
        };
        if rev_cache.memory_usage() != rev_mem_before
            || rev_cache.clear_count() != rev_clears_before
        {
            fwd_work_this_slice = fwd_work_this_slice.saturating_add(nfa_state_cost);
            *slice_work = slice_work.saturating_add(nfa_state_cost);
        }
        *driver = rev_driver;
        if check_deadline_interval(
            fwd_work_this_slice,
            &mut next_deadline_check,
            DFA_DEADLINE_CHECK_BYTES,
            expired,
        ) {
            return DriverOutcome::Yielded;
        }
    }

    let StreamDriver::DfaReverse {
        search_start,
        end,
        last_byte,
        cursor,
        after_cursor,
        sid,
        best_start,
        attempt_work,
    } = driver
    else {
        unreachable!()
    };

    let mut rev_work_this_slice = 0usize;
    let reached_start = loop {
        if check_deadline_interval(
            fwd_work_this_slice.saturating_add(rev_work_this_slice),
            &mut next_deadline_check,
            DFA_DEADLINE_CHECK_BYTES,
            expired,
        ) {
            *slice_work = slice_work.saturating_add(rev_work_this_slice);
            *attempt_work = attempt_work.saturating_add(rev_work_this_slice);
            return DriverOutcome::Yielded;
        }
        let byte = view.byte_at(*cursor);
        let Ok((next_sid, cost)) =
            step_dfa_byte(rev_dfa, rev_cache, rev_tagged, *sid, byte, nfa_state_cost)
        else {
            *slice_work = slice_work.saturating_add(rev_work_this_slice);
            return DriverOutcome::FallbackToPikeVm(*search_start);
        };
        rev_work_this_slice = rev_work_this_slice.saturating_add(cost);
        *sid = next_sid;
        if next_sid.is_tagged() {
            if next_sid.is_match() {
                *best_start = Some(*after_cursor);
            } else if next_sid.is_dead() {
                break false;
            } else if next_sid.is_quit() {
                *slice_work = slice_work.saturating_add(rev_work_this_slice);
                return DriverOutcome::FallbackToPikeVm(*search_start);
            }
        }
        *after_cursor = RevMatchStart::AtByte(*cursor);
        if *cursor == *search_start {
            break true;
        }
        match view.prev_boundary_before(*cursor) {
            PrevBoundary::Byte { pos, .. } => *cursor = pos,
            PrevBoundary::LineStart | PrevBoundary::Barrier => break true,
        }
    };

    *slice_work = slice_work.saturating_add(rev_work_this_slice);
    *attempt_work = attempt_work.saturating_add(rev_work_this_slice);

    if reached_start {
        let boundary_step = match view.prev_boundary_before(*search_start) {
            PrevBoundary::LineStart => {
                step_dfa_eoi(rev_dfa, rev_cache, rev_tagged, *sid, nfa_state_cost)
            }
            PrevBoundary::Barrier => {
                step_dfa_byte(rev_dfa, rev_cache, rev_tagged, *sid, b'\0', nfa_state_cost)
            }
            PrevBoundary::Byte { byte, .. } => {
                step_dfa_byte(rev_dfa, rev_cache, rev_tagged, *sid, byte, nfa_state_cost)
            }
        };
        let Ok((next_sid, boundary_cost)) = boundary_step else {
            return DriverOutcome::FallbackToPikeVm(*search_start);
        };
        *slice_work = slice_work.saturating_add(boundary_cost);
        *attempt_work = attempt_work.saturating_add(boundary_cost);
        *sid = next_sid;
        if sid.is_quit() {
            return DriverOutcome::FallbackToPikeVm(*search_start);
        }
        if sid.is_match() {
            *best_start = Some(RevMatchStart::AtByte(*search_start));
        }
    }

    match *best_start {
        Some(RevMatchStart::AtByte(start)) => DriverOutcome::Match {
            start,
            last_byte: *last_byte,
        },
        Some(RevMatchStart::AfterEnd) | None => {
            let at = match end.after {
                BoundaryAfterMatch::Byte { pos, .. } => LinePoint::Byte(pos),
                BoundaryAfterMatch::Barrier { after } => LinePoint::Barrier { after },
                BoundaryAfterMatch::EndOfLine { line_end } => LinePoint::EndOfLine { line_end },
            };
            DriverOutcome::EmptyMatch {
                at,
                attempt_work: *attempt_work,
            }
        }
    }
}

fn step_pikevm_driver(
    nfa: &thompson::NFA,
    view: &BlockLineView<'_>,
    vm: &mut PikeVmState,
    touched_end: &mut u64,
    slice_work: &mut usize,
    expired: &impl Fn() -> bool,
) -> DriverOutcome {
    let mut steps_this_slice = 0usize;
    let mut next_deadline_check = PIKEVM_DEADLINE_CHECK_STEPS;
    let look_matcher = nfa.look_matcher();

    loop {
        if check_deadline_interval(
            steps_this_slice,
            &mut next_deadline_check,
            PIKEVM_DEADLINE_CHECK_STEPS,
            expired,
        ) {
            *slice_work = slice_work.saturating_add(steps_this_slice);
            vm.attempt_work = vm.attempt_work.saturating_add(steps_this_slice);
            return DriverOutcome::Yielded;
        }

        if !vm.initialized_at_cursor {
            let point = match vm.cursor {
                LinePoint::Byte(pos) => view.normalize_segment_point(pos),
                other => other,
            };
            match point {
                LinePoint::Byte(pos) => *touched_end = (*touched_end).max(pos.row + 1),
                LinePoint::Barrier { after } => *touched_end = (*touched_end).max(after.row + 1),
                LinePoint::EndOfLine { line_end } => *touched_end = (*touched_end).max(line_end),
            }
            vm.cursor = point;
            let ctx = view.look_context_at(point);
            let generation = vm.bump_generation();
            vm.curr.clear();
            for (sid, start) in vm.next_raw.drain(..) {
                steps_this_slice += epsilon_close(
                    nfa,
                    look_matcher,
                    &ctx,
                    sid,
                    start,
                    generation,
                    &mut vm.seen,
                    &mut vm.eps_stack,
                    &mut vm.curr,
                );
            }
            if vm.best_match.is_none() {
                let start_pos = match point {
                    LinePoint::Byte(pos) if view.is_char_boundary(pos) => Some(pos),
                    LinePoint::Byte(_) => None,
                    LinePoint::Barrier { after } => Some(after),
                    LinePoint::EndOfLine { line_end } => Some(CellBytePos {
                        row: line_end,
                        col: 0,
                        byte: 0,
                    }),
                };
                if let Some(start_pos) = start_pos {
                    steps_this_slice += epsilon_close(
                        nfa,
                        look_matcher,
                        &ctx,
                        nfa.start_anchored(),
                        start_pos,
                        generation,
                        &mut vm.seen,
                        &mut vm.eps_stack,
                        &mut vm.curr,
                    );
                }
            }
            vm.initialized_at_cursor = true;
        }

        let point = vm.cursor;
        let current_byte = match point {
            LinePoint::Byte(pos) => match view.next_in_segment(pos) {
                (LinePoint::Byte(_), Some((byte, next_cursor))) => Some((byte, next_cursor)),
                _ => None,
            },
            LinePoint::Barrier { .. } | LinePoint::EndOfLine { .. } => None,
        };

        vm.next_raw.clear();
        for &(sid, start) in &vm.curr {
            steps_this_slice += 1;
            match nfa.state(sid) {
                thompson::State::Match { .. } => {
                    vm.best_match = Some((start, vm.prev_pos, point));
                    break;
                }
                state => {
                    if let Some((byte, _)) = current_byte
                        && let Some(next_sid) = step_nfa_byte(state, byte)
                    {
                        vm.next_raw.push((next_sid, start));
                    }
                }
            }
        }

        match (point, current_byte) {
            (LinePoint::Byte(pos), Some((_, next_cursor))) => {
                if vm.best_match.is_some() && vm.next_raw.is_empty() {
                    *slice_work = slice_work.saturating_add(steps_this_slice);
                    vm.attempt_work = vm.attempt_work.saturating_add(steps_this_slice);
                    return finish_pikevm_match(vm);
                }
                vm.prev_pos = Some(pos);
                vm.cursor = LinePoint::Byte(next_cursor);
                vm.initialized_at_cursor = false;
            }
            (LinePoint::Barrier { after }, _) => {
                *slice_work = slice_work.saturating_add(steps_this_slice);
                vm.attempt_work = vm.attempt_work.saturating_add(steps_this_slice);
                if vm.best_match.is_some() {
                    return finish_pikevm_match(vm);
                }
                return DriverOutcome::SegmentDone {
                    next_after: SegmentNext::AfterBarrier(after),
                };
            }
            (LinePoint::EndOfLine { line_end }, _) => {
                *slice_work = slice_work.saturating_add(steps_this_slice);
                vm.attempt_work = vm.attempt_work.saturating_add(steps_this_slice);
                if vm.best_match.is_some() {
                    return finish_pikevm_match(vm);
                }
                return DriverOutcome::SegmentDone {
                    next_after: SegmentNext::EndOfLine(line_end),
                };
            }
            (LinePoint::Byte(_), None) => unreachable!(),
        }
    }
}

fn finish_pikevm_match(vm: &PikeVmState) -> DriverOutcome {
    let (start, last_byte, end_point) = vm.best_match.expect("best match recorded");
    if let Some(last_byte) = last_byte
        && start <= last_byte
    {
        DriverOutcome::Match { start, last_byte }
    } else {
        DriverOutcome::EmptyMatch {
            at: end_point,
            attempt_work: vm.attempt_work,
        }
    }
}

fn step_nfa_byte(
    state: &thompson::State,
    byte: u8,
) -> Option<StateID> {
    let slice = [byte];
    match state {
        thompson::State::ByteRange { trans } => trans.matches(&slice, 0).then_some(trans.next),
        thompson::State::Sparse(sparse) => sparse.matches(&slice, 0),
        thompson::State::Dense(dense) => dense.matches(&slice, 0),
        _ => None,
    }
}

fn epsilon_close(
    nfa: &thompson::NFA,
    look_matcher: &regex_automata::util::look::LookMatcher,
    ctx: &LookContext,
    start_sid: StateID,
    match_start: CellBytePos,
    generation: u32,
    seen: &mut [u32],
    stack: &mut Vec<(StateID, CellBytePos)>,
    out: &mut Vec<(StateID, CellBytePos)>,
) -> usize {
    let mut steps = 0usize;
    stack.clear();
    stack.push((start_sid, match_start));
    while let Some((sid, start)) = stack.pop() {
        let idx = sid.as_usize();
        if seen[idx] == generation {
            continue;
        }
        seen[idx] = generation;
        steps += 1;
        match nfa.state(sid) {
            thompson::State::Fail => {}
            thompson::State::Look { look, next } => {
                if ctx.matches(look_matcher, *look) {
                    stack.push((*next, start));
                }
            }
            thompson::State::Union { alternates } => {
                for &alt in alternates.iter().rev() {
                    stack.push((alt, start));
                }
            }
            thompson::State::BinaryUnion { alt1, alt2 } => {
                stack.push((*alt2, start));
                stack.push((*alt1, start));
            }
            thompson::State::Capture { next, .. } => {
                stack.push((*next, start));
            }
            thompson::State::ByteRange { .. }
            | thompson::State::Sparse(_)
            | thompson::State::Dense(_)
            | thompson::State::Match { .. } => {
                out.push((sid, start));
            }
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTerm;

    fn run_pikevm_only(
        compiled: &CompiledRegex,
        view: &BlockLineView<'_>,
    ) -> Vec<MatchSpan> {
        let SegmentSeek::Found(first_start) = view.first_segment_pos(
            CellBytePos {
                row: view.line_start,
                col: 0,
                byte: 0,
            },
            SKIP_DEADLINE_CHECK_ROWS,
            &|| false,
        ) else {
            return Vec::new();
        };
        let mut vm = PikeVmState::new(&compiled.nfa, first_start);
        let mut out = Vec::new();
        let mut touched = 0u64;
        let mut work = 0usize;
        loop {
            match step_pikevm_driver(
                &compiled.nfa,
                view,
                &mut vm,
                &mut touched,
                &mut work,
                &|| false,
            ) {
                DriverOutcome::Yielded
                | DriverOutcome::FallbackToPikeVm(_)
                | DriverOutcome::LineEndFound { .. }
                | DriverOutcome::SegmentStartFound(_) => {
                    panic!("unexpected outcome")
                }
                DriverOutcome::SegmentDone { next_after } => match next_after {
                    SegmentNext::EndOfLine(_) => break,
                    SegmentNext::AfterBarrier(pos) | SegmentNext::SkipDeadSegment(pos) => {
                        match view.first_segment_pos(pos, SKIP_DEADLINE_CHECK_ROWS, &|| false) {
                            SegmentSeek::Found(next) => vm.reset_for_search(next),
                            SegmentSeek::LineEnd(_) => break,
                            SegmentSeek::Yielded { .. } => unreachable!(),
                        }
                    }
                },
                DriverOutcome::EmptyMatch { at, .. } => {
                    let next = match at {
                        LinePoint::EndOfLine { .. } => None,
                        LinePoint::Barrier { after } => Some(after),
                        LinePoint::Byte(pos) => view.advance_one_utf8_char(pos),
                    };
                    let Some(next) = next else { break };
                    match view.first_segment_pos(next, SKIP_DEADLINE_CHECK_ROWS, &|| false) {
                        SegmentSeek::Found(pos) => vm.reset_for_search(pos),
                        SegmentSeek::LineEnd(_) => break,
                        SegmentSeek::Yielded { .. } => unreachable!(),
                    }
                }
                DriverOutcome::Match { start, last_byte } => {
                    let end_col = view.extended_end_col(last_byte.row, last_byte.col);
                    out.push(MatchSpan {
                        row: start.row,
                        start_col: start.col,
                        end_col,
                        end_row: last_byte.row,
                    });
                    let Some(next) = view.advance_past_cell(last_byte.row, end_col) else {
                        break;
                    };
                    match view.first_segment_pos(next, SKIP_DEADLINE_CHECK_ROWS, &|| false) {
                        SegmentSeek::Found(pos) => vm.reset_for_search(pos),
                        SegmentSeek::LineEnd(_) => break,
                        SegmentSeek::Yielded { .. } => unreachable!(),
                    }
                }
            }
        }
        out
    }

    #[test]
    fn streaming_dfa_and_pikevm_agree_across_wrapped_lines_and_anchors() {
        let mut term = TestTerm::new(4, 6, 100, 16, 8);
        term.process("ababaXYY界e\u{0301}foo".as_bytes());
        let block_end = term.pane.active.grid.rows.len() as u64;
        let view = BlockLineView::new(
            &term.pane.active.grid.rows,
            0,
            0,
            block_end,
            0,
            term.viewport().cols,
        );

        for pattern in [
            "a",
            "ab",
            "a|ab",
            "ab|a",
            "b|ab",
            "a.*Z|a",
            "a*",
            "foo|",
            "^ab",
            "foo$",
            "^ab.*foo$",
            r"X\b",
            r"\bfoo$",
            "XY",
            "界.",
            "\u{0301}",
            ".",
            ".+",
            "(?i)xyy",
            "^$",
            "$",
            "^",
        ] {
            let compiled = CompiledRegex::compile(pattern).expect("valid pattern");
            assert!(compiled.has_dfa(), "DFA must be active for {pattern:?}");
            let pike = run_pikevm_only(&compiled, &view);

            let mut scanner = RegexLineScanner::default();
            let mut dfa_out = Vec::new();
            loop {
                match scanner.step(
                    &compiled,
                    &term.pane.active.grid.rows,
                    0,
                    0,
                    block_end,
                    0,
                    0,
                    term.viewport().cols,
                    &mut dfa_out,
                    8192,
                    &|| false,
                ) {
                    RegexLineStep::Yielded => continue,
                    RegexLineStep::LineDone { .. } => break,
                    RegexLineStep::Truncated(_) | RegexLineStep::Incomplete(_) => {
                        panic!("unexpected truncation or incomplete")
                    }
                }
            }

            assert_eq!(dfa_out, pike, "mismatch for pattern {pattern:?}");
        }
    }

    #[test]
    fn wrapped_line_boundary_discovery_yields_on_deadline() {
        // Searching for `^Z` on a wrapped line starting with `a` kills the DFA
        // on byte 0 and enters `FindingLineEnd` (skipping the rest of the
        // wrapped line). With a small skip-check interval and expired deadline,
        // boundary discovery must yield across multiple slices.
        let mut term = TestTerm::new(4, 30, 0, 16, 8);
        term.process(&[b'a'; 80]);
        let block_end = term.pane.active.grid.rows.len() as u64;
        let compiled = CompiledRegex::compile("^Z").expect("valid pattern");
        assert!(compiled.has_dfa());
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();
        let mut yields = 0usize;
        loop {
            match scanner.step_with_limits(
                &compiled,
                &term.pane.active.grid.rows,
                0,
                0,
                block_end,
                0,
                0,
                term.viewport().cols,
                &mut matches,
                8192,
                REGEX_MAX_EMPTY_MATCH_WORK,
                REGEX_MAX_TOTAL_WORK,
                4,
                &|| true,
            ) {
                RegexLineStep::Yielded => {
                    yields += 1;
                    assert!(yields < 20, "boundary discovery must make forward progress");
                }
                RegexLineStep::LineDone { line_end } => {
                    assert_eq!(line_end, 20);
                    break;
                }
                RegexLineStep::Truncated(_) | RegexLineStep::Incomplete(_) => {
                    panic!("unexpected outcome");
                }
            }
        }
        assert!(yields >= 3, "expected boundary discovery to yield");
        assert!(matches.is_empty());
    }

    #[test]
    fn empty_match_suffix_work_limit_stops_quadratic_regex_as_incomplete() {
        let mut term = TestTerm::new(50, 30, 0, 16, 8);
        term.process(&[b'a'; 1000]);
        let block_end = term.pane.active.grid.rows.len() as u64;
        let compiled = CompiledRegex::compile(".*Z|").expect("valid pattern");
        assert!(compiled.has_dfa());
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();
        let stop = loop {
            match scanner.step_with_limits(
                &compiled,
                &term.pane.active.grid.rows,
                0,
                0,
                block_end,
                0,
                0,
                term.viewport().cols,
                &mut matches,
                8192,
                8_000,
                REGEX_MAX_TOTAL_WORK,
                SKIP_DEADLINE_CHECK_ROWS,
                &|| false,
            ) {
                RegexLineStep::Yielded => continue,
                RegexLineStep::Incomplete(stop) => break stop,
                RegexLineStep::LineDone { .. } | RegexLineStep::Truncated(_) => {
                    panic!("expected work-limited incomplete outcome");
                }
            }
        };
        assert_eq!(stop.line_start, 0);
        assert_eq!(stop.line_end, 20);
        assert!(matches.is_empty());
    }

    #[test]
    fn ascii_non_word_boundary_inside_utf8_matches_pikevm_without_panic() {
        let mut term = TestTerm::new(16, 4, 100, 16, 8);
        term.process("a界foo a\u{0301}bar".as_bytes());
        let block_end = term.pane.active.grid.rows.len() as u64;
        let view = BlockLineView::new(
            &term.pane.active.grid.rows,
            0,
            0,
            block_end,
            0,
            term.viewport().cols,
        );

        for pattern in [
            r"(?-u:\B)",
            r"(?-u:\B)|foo",
            r"(?-u:\B)|界",
            r"(?-u:\B)|\u{0301}",
            r"(?-u:\B)|bar",
        ] {
            let compiled = CompiledRegex::compile(pattern).expect("valid pattern");
            assert!(compiled.has_dfa(), "DFA must be active for {pattern:?}");
            let pike = run_pikevm_only(&compiled, &view);

            let mut scanner = RegexLineScanner::default();
            let mut dfa_out = Vec::new();
            loop {
                match scanner.step(
                    &compiled,
                    &term.pane.active.grid.rows,
                    0,
                    0,
                    block_end,
                    0,
                    0,
                    term.viewport().cols,
                    &mut dfa_out,
                    8192,
                    &|| false,
                ) {
                    RegexLineStep::Yielded => continue,
                    RegexLineStep::LineDone { .. } => break,
                    RegexLineStep::Truncated(_) | RegexLineStep::Incomplete(_) => {
                        panic!("unexpected truncation or incomplete")
                    }
                }
            }

            assert_eq!(dfa_out, pike, "mismatch for pattern {pattern:?}");
        }
    }

    #[test]
    fn expensive_lazy_dfa_state_construction_yields_immediately_on_expired_deadline() {
        let mut term = TestTerm::new(80, 120, 0, 16, 8);
        term.process(&[b'a'; 8192]);
        let block_end = term.pane.active.grid.rows.len() as u64;
        let compiled = CompiledRegex::compile("(?:a?){4000}Z").expect("valid pattern");
        assert!(compiled.has_dfa());
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();

        let first_step = scanner.step(
            &compiled,
            &term.pane.active.grid.rows,
            0,
            0,
            block_end,
            0,
            0,
            term.viewport().cols,
            &mut matches,
            8192,
            &|| true,
        );
        assert!(
            matches!(first_step, RegexLineStep::Yielded),
            "lazy DFA construction must yield on expired deadline"
        );
        assert!(
            scanner.touched_end().is_some_and(|end| end <= 2),
            "expected yield within the first rows, touched_end={:?}",
            scanner.touched_end()
        );
    }

    #[test]
    fn pikevm_retains_transition_buffer_capacity_across_bytes() {
        let mut term = TestTerm::new(40, 20, 0, 16, 8);
        let line = "界".repeat(200);
        term.process(line.as_bytes());
        let block_end = term.pane.active.grid.rows.len() as u64;
        let view = BlockLineView::new(
            &term.pane.active.grid.rows,
            0,
            0,
            block_end,
            0,
            term.viewport().cols,
        );
        let compiled = CompiledRegex::compile(r"\b\w+").expect("valid pattern");
        let mut vm = PikeVmState::new(
            &compiled.nfa,
            CellBytePos {
                row: 0,
                col: 0,
                byte: 0,
            },
        );
        let mut touched = 0u64;
        let mut work = 0usize;
        let outcome = step_pikevm_driver(
            &compiled.nfa,
            &view,
            &mut vm,
            &mut touched,
            &mut work,
            &|| false,
        );
        assert!(matches!(outcome, DriverOutcome::Match { .. }));
        assert!(
            vm.next_raw.capacity() > 0,
            "PikeVM must drain next_raw in place rather than dropping its allocation"
        );
    }

    #[test]
    fn compile_budget_rejects_repeated_unicode_property_classes() {
        let huge = format!("(?i)[{}]", r"\pL".repeat(5_000));
        assert!(CompiledRegex::compile(&huge).is_none());

        let medium = format!("(?i)[{}]", r"\pL".repeat(500));
        assert!(CompiledRegex::compile(&medium).is_none());

        assert!(CompiledRegex::compile(r"(?i)[\pL\pN_]+").is_some());
    }

    #[test]
    fn repeated_reserved_cell_barriers_check_deadline_on_dead_dfa_restart() {
        // Build a wrapped logical line of 1,000 rows (well below
        // SKIP_DEADLINE_CHECK_ROWS) where every row contains text followed by
        // an OSC 66 reserved-cell barrier. An anchored pattern like `^Z` hits
        // a dead DFA state on the first byte of each segment; restarting after
        // each barrier must still check the scan deadline and yield promptly.
        let mut template = TestTerm::new(8, 3, 0, 16, 8);
        template.process(b"aaaa\x1b]66;s=2;X\x07");
        template.process(b"\x1b[2;1Haaaa");
        let barrier_row = template.pane.active.grid.rows[1].clone();
        assert!(is_reserved_cell(&barrier_row, 4));

        let row_count = 1_000usize;
        let mut rows = VecDeque::with_capacity(row_count);
        for idx in 0..row_count {
            let mut row = barrier_row.clone();
            row.wrapped = idx + 1 < row_count;
            rows.push_back(row);
        }

        let compiled = CompiledRegex::compile("^Z").expect("valid pattern");
        assert!(compiled.has_dfa());
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();
        let deadline_checks = Cell::new(0usize);
        let expired = || {
            deadline_checks.set(deadline_checks.get() + 1);
            true
        };

        let first_step = scanner.step(
            &compiled,
            &rows,
            0,
            0,
            row_count as u64,
            0,
            0,
            8,
            &mut matches,
            8192,
            &expired,
        );
        assert!(
            matches!(first_step, RegexLineStep::Yielded),
            "dead-DFA restarts across reserved-cell barriers must yield on deadline"
        );
        assert!(
            deadline_checks.get() >= 1,
            "deadline callback was never invoked"
        );
        assert!(
            scanner.touched_end().is_some_and(|end| end <= 4),
            "expected prompt yield near start of line, touched_end={:?}",
            scanner.touched_end()
        );

        // Resuming without deadline finishes cleanly with no matches.
        loop {
            match scanner.step(
                &compiled,
                &rows,
                0,
                0,
                row_count as u64,
                0,
                0,
                8,
                &mut matches,
                8192,
                &|| false,
            ) {
                RegexLineStep::Yielded => continue,
                RegexLineStep::LineDone { line_end } => {
                    assert_eq!(line_end, row_count as u64);
                    break;
                }
                RegexLineStep::Truncated(_) | RegexLineStep::Incomplete(_) => {
                    panic!("unexpected truncation or incomplete")
                }
            }
        }
        assert!(matches.is_empty());
    }

    #[test]
    fn deadline_checks_stay_periodic_across_long_dfa_and_pikevm_scans() {
        // Forward DFA scan over 100,000 ASCII bytes should check the deadline
        // roughly once per DFA_DEADLINE_CHECK_BYTES (~24 times), not on every
        // byte or cell.
        let mut fwd_term = TestTerm::new(80, 1_300, 0, 16, 8);
        fwd_term.process(&[b'a'; 100_000]);
        let fwd_end = fwd_term.pane.active.grid.rows.len() as u64;
        let compiled_fwd = CompiledRegex::compile("Z").expect("valid pattern");
        let checks = Cell::new(0usize);
        let expired = || {
            checks.set(checks.get() + 1);
            false
        };
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();
        let step = scanner.step(
            &compiled_fwd,
            &fwd_term.pane.active.grid.rows,
            0,
            0,
            fwd_end,
            0,
            0,
            80,
            &mut matches,
            8192,
            &expired,
        );
        assert!(matches!(step, RegexLineStep::LineDone { .. }));
        assert!(matches.is_empty());
        assert!(
            checks.get() <= 40,
            "forward DFA polled deadline too often: {}",
            checks.get()
        );

        // Reverse DFA scan over a 50,000-byte match should also poll
        // periodically.
        let mut rev_term = TestTerm::new(80, 700, 0, 16, 8);
        rev_term.process(&[b'a'; 50_000]);
        rev_term.process(b"Z");
        let rev_end = rev_term.pane.active.grid.rows.len() as u64;
        let compiled_rev = CompiledRegex::compile("a+Z").expect("valid pattern");
        checks.set(0);
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();
        let step = scanner.step(
            &compiled_rev,
            &rev_term.pane.active.grid.rows,
            0,
            0,
            rev_end,
            0,
            0,
            80,
            &mut matches,
            8192,
            &expired,
        );
        assert!(matches!(step, RegexLineStep::LineDone { .. }));
        assert_eq!(matches.len(), 1);
        assert!(
            checks.get() <= 40,
            "forward+reverse DFA polled deadline too often: {}",
            checks.get()
        );

        // PikeVM fallback over non-ASCII text should check once per
        // PIKEVM_DEADLINE_CHECK_STEPS, not on every step after the threshold.
        let mut pike_term = TestTerm::new(80, 200, 0, 16, 8);
        let non_ascii = "界".repeat(5_000);
        pike_term.process(non_ascii.as_bytes());
        let pike_end = pike_term.pane.active.grid.rows.len() as u64;
        let compiled_pike = CompiledRegex::compile(r"\bZ").expect("valid pattern");
        checks.set(0);
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();
        let step = scanner.step(
            &compiled_pike,
            &pike_term.pane.active.grid.rows,
            0,
            0,
            pike_end,
            0,
            0,
            80,
            &mut matches,
            8192,
            &expired,
        );
        assert!(matches!(step, RegexLineStep::LineDone { .. }));
        assert!(matches.is_empty());
        assert!(
            checks.get() <= 200,
            "PikeVM polled deadline too often: {}",
            checks.get()
        );
    }

    #[test]
    fn skip_dead_segment_visits_sized_text_slices_directly_and_yields_on_budget() {
        // 4,000 wrapped 240-column rows each containing one single-row OSC 66
        // glyph (`row_offset == 0`) must inspect sized-text slices directly
        // and yield when work hits SKIP_DEADLINE_CHECK_ROWS instead of
        // scanning all 960,000 cells in a single call.
        let mut template = TestTerm::new(240, 2, 0, 16, 8);
        template.process(b"a\x1b]66;s=1:w=1;X\x07");
        template.process(&[b'a'; 238]);
        let sized_row = template.pane.active.grid.rows[0].clone();
        assert!(!sized_row.sized_text.is_empty());
        assert_eq!(sized_row.sized_text[0].row_offset, 0);

        let row_count = 4_000usize;
        let mut rows = VecDeque::with_capacity(row_count);
        for idx in 0..row_count {
            let mut row = sized_row.clone();
            row.wrapped = idx + 1 < row_count;
            rows.push_back(row);
        }

        let compiled = CompiledRegex::compile("^Z").expect("valid pattern");
        assert!(compiled.has_dfa());
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();
        let checks = Cell::new(0usize);
        let expired = || {
            checks.set(checks.get() + 1);
            true
        };

        let first = scanner.step(
            &compiled,
            &rows,
            0,
            0,
            row_count as u64,
            0,
            0,
            240,
            &mut matches,
            8192,
            &expired,
        );
        assert!(
            matches!(first, RegexLineStep::Yielded),
            "SkipDeadSegment over rows with sized text must yield on deadline"
        );
        assert!(checks.get() >= 1);
        // Each row does 1 slice check + 1 row advance = 2 units of work, so
        // SKIP_DEADLINE_CHECK_ROWS (4096) yields around row 2048.
        assert!(
            scanner.touched_end().is_some_and(|end| end <= 2_100),
            "expected yield near half the 4,000-row line, touched_end={:?}",
            scanner.touched_end()
        );

        // Resuming without deadline completes cleanly with no matches.
        loop {
            match scanner.step(
                &compiled,
                &rows,
                0,
                0,
                row_count as u64,
                0,
                0,
                240,
                &mut matches,
                8192,
                &|| false,
            ) {
                RegexLineStep::Yielded => continue,
                RegexLineStep::LineDone { line_end } => {
                    assert_eq!(line_end, row_count as u64);
                    break;
                }
                RegexLineStep::Truncated(_) | RegexLineStep::Incomplete(_) => {
                    panic!("unexpected truncation or incomplete")
                }
            }
        }
        assert!(matches.is_empty());
    }

    #[test]
    fn uncached_dfa_transition_to_existing_state_checks_deadline() {
        // Verify that an uncached lazy DFA transition landing on an existing
        // state (zero cache memory growth) still charges `nfa_state_cost` and
        // yields promptly on an expired deadline.
        let compiled = CompiledRegex::compile(r"(?:a?){4000}Z\w|X.{30}Y").expect("valid pattern");
        let fwd_dfa = compiled.fwd_dfa.as_ref().expect("DFA enabled");
        let nfa_state_cost = compiled.nfa.states().len().max(1);
        assert!(nfa_state_cost >= DFA_DEADLINE_CHECK_BYTES);

        let mut cache = fwd_dfa.create_cache();
        let mut tagged_seen = TaggedTransCache::default();
        let start = fwd_dfa
            .start_state_forward(&mut cache, &Input::new(&[][..]).anchored(Anchored::No))
            .expect("start state");
        // Advance one `a` to populate an existing non-start state, then step on
        // a byte that transitions back to the already-cached start state
        // without growing cache memory.
        let (after_a, _) = step_dfa_byte(
            fwd_dfa,
            &mut cache,
            &mut tagged_seen,
            start,
            b'a',
            nfa_state_cost,
        )
        .expect("step a");
        let mem_before = cache.memory_usage();
        let clears_before = cache.clear_count();
        let (to_existing, uncached_cost) = step_dfa_byte(
            fwd_dfa,
            &mut cache,
            &mut tagged_seen,
            after_a,
            b'q',
            nfa_state_cost,
        )
        .expect("uncached transition to existing state");
        assert_eq!(cache.memory_usage(), mem_before);
        assert_eq!(cache.clear_count(), clears_before);
        assert_eq!(
            uncached_cost, nfa_state_cost,
            "uncached transition to an existing state must charge full NFA cost"
        );
        // Repeating the now-cached transition must cost 1.
        let (repeated, cached_cost) = step_dfa_byte(
            fwd_dfa,
            &mut cache,
            &mut tagged_seen,
            after_a,
            b'q',
            nfa_state_cost,
        )
        .expect("cached transition");
        assert_eq!(repeated, to_existing);
        assert_eq!(cached_cost, 1);

        // End-to-end check: warm the `a` states on row 0, then scan wrapped
        // text that triggers uncached transitions back to existing states with
        // an already-expired deadline. The scanner must yield on row 1 instead
        // of scanning thousands of bytes.
        let mut term = TestTerm::new(80, 120, 0, 16, 8);
        term.process(&[b'a'; 64]);
        term.process(b"\r\n");
        for _ in 0..80 {
            term.process(&[b'a'; 20]);
            term.process("b\u{00e9}c\u{00f1}d\u{00fc}e".as_bytes());
        }
        let block_end = term.pane.active.grid.rows.len() as u64;
        let mut scanner = RegexLineScanner::default();
        let mut matches = Vec::new();
        // Warm row 0 (`a` states) without deadline.
        let warm = scanner.step(
            &compiled,
            &term.pane.active.grid.rows,
            0,
            0,
            block_end,
            0,
            0,
            80,
            &mut matches,
            8192,
            &|| false,
        );
        assert!(matches!(warm, RegexLineStep::LineDone { line_end: 1 }));

        let checks = Cell::new(0usize);
        let expired = || {
            checks.set(checks.get() + 1);
            true
        };
        let step = scanner.step(
            &compiled,
            &term.pane.active.grid.rows,
            0,
            0,
            block_end,
            1,
            0,
            80,
            &mut matches,
            8192,
            &expired,
        );
        assert!(
            matches!(step, RegexLineStep::Yielded),
            "uncached transitions to existing states must yield on expired deadline"
        );
        assert!(checks.get() >= 1);
        assert!(
            scanner.touched_end().is_some_and(|end| end <= 2),
            "expected yield on the first row of line 1, touched_end={:?}",
            scanner.touched_end()
        );
    }
}
