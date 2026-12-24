use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::STANDARD_NO_PAD;

/// The state shown in a tab header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityState {
    Working,
    Paused,
    Blocked,
    Done,
    Error,
}

/// The selected activity for a terminal, independent of its active screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabActivity {
    pub state: ActivityState,
    pub progress: Option<u8>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockedKind {
    Permission,
    Question,
    Auth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgramState {
    Idle,
    Active(ActivityState),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProgramRecord {
    id: String,
    state: ProgramState,
    kind: Option<BlockedKind>,
    progress: Option<u8>,
    app: Option<String>,
    title: Option<String>,
    message: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProgramReport {
    Query,
    Clear(String),
    Set(ProgramRecord),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProgressReport {
    Clear,
    Working(u8),
    Indeterminate,
    Paused(Option<u8>),
    Error(Option<u8>),
}

#[derive(Debug)]
struct Reported<T> {
    value: T,
    sequence: u64,
}

/// Program status and progress reported to one PTY.
#[derive(Debug, Default)]
pub(crate) struct TerminalActivity {
    // Oldest update first. Evict the oldest record and prefer the newest on
    // ties.
    records: Vec<Reported<ProgramRecord>>,
    progress: Option<Reported<TabActivity>>,
    last_percent: Option<u8>,
    tab: Option<TabActivity>,
    sequence: u64,
}

const MAX_RECORDS: usize = 256;

impl TerminalActivity {
    pub(crate) fn apply_program(
        &mut self,
        report: ProgramReport,
    ) {
        match report {
            ProgramReport::Query => return,
            ProgramReport::Clear(id) => self.records.retain(|record| {
                let record = &record.value;
                !id.is_empty()
                    && record.id != id
                    && !record
                        .id
                        .strip_prefix(&id)
                        .is_some_and(|tail| tail.starts_with('/'))
            }),
            ProgramReport::Set(record) => {
                if let Some(index) = self
                    .records
                    .iter()
                    .position(|old| old.value.id == record.id)
                {
                    self.records.remove(index);
                } else if self.records.len() == MAX_RECORDS {
                    self.records.remove(0);
                }
                self.sequence = self.sequence.saturating_add(1);
                self.records.push(Reported {
                    value: record,
                    sequence: self.sequence,
                });
            }
        }
        self.tab = self.select_for_tab();
    }

    pub(crate) fn apply_progress(
        &mut self,
        report: ProgressReport,
    ) {
        let (state, progress) = match report {
            ProgressReport::Clear => {
                self.progress = None;
                self.last_percent = None;
                self.tab = self.select_for_tab();
                return;
            }
            ProgressReport::Working(value) => (ActivityState::Working, Some(value)),
            ProgressReport::Indeterminate => (ActivityState::Working, None),
            ProgressReport::Paused(value) => (ActivityState::Paused, value.or(self.last_percent)),
            ProgressReport::Error(value) => (ActivityState::Error, value.or(self.last_percent)),
        };
        self.last_percent = progress.or(self.last_percent);
        self.sequence = self.sequence.saturating_add(1);
        self.progress = Some(Reported {
            value: TabActivity {
                state,
                progress,
                detail: None,
            },
            sequence: self.sequence,
        });
        self.tab = self.select_for_tab();
    }

    pub(crate) fn clear_transient_activity(&mut self) {
        if self.progress.as_ref().is_some_and(|report| {
            matches!(
                report.value.state,
                ActivityState::Working | ActivityState::Paused
            )
        }) {
            self.progress = None;
            self.last_percent = None;
        }
        self.records.retain(|record| {
            !matches!(
                record.value.state,
                ProgramState::Active(ActivityState::Working | ActivityState::Blocked)
            )
        });
        self.tab = self.select_for_tab();
    }

    pub(crate) fn for_tab(&self) -> Option<TabActivity> {
        self.tab.clone()
    }

    fn select_for_tab(&self) -> Option<TabActivity> {
        let selected = self
            .records
            .iter()
            .rev()
            .filter_map(|record| {
                let ProgramState::Active(state) = record.value.state else {
                    return None;
                };
                // An active progress report can hide an older result. A later
                // result still takes effect if the app never clears progress.
                if matches!(state, ActivityState::Done | ActivityState::Error)
                    && self
                        .progress
                        .as_ref()
                        .is_some_and(|progress| progress.sequence > record.sequence)
                {
                    return None;
                }
                Some((&record.value, state))
            })
            .min_by_key(|(_, state)| match state {
                ActivityState::Blocked => 0,
                ActivityState::Error => 1,
                ActivityState::Working | ActivityState::Paused => 2,
                ActivityState::Done => 3,
            });
        let Some((record, state)) = selected else {
            return self
                .progress
                .as_ref()
                .map(|progress| progress.value.clone());
        };
        let app = self.inherited_app(record);
        let kind = record.kind.map(|kind| match kind {
            BlockedKind::Permission => "Approval required",
            BlockedKind::Question => "Answer required",
            BlockedKind::Auth => "Authentication required",
        });
        let detail = [
            app,
            record.title.as_deref(),
            kind,
            record.message.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(": ");
        Some(TabActivity {
            state,
            progress: record.progress,
            detail: (!detail.is_empty()).then_some(detail),
        })
    }

    fn inherited_app<'a>(
        &'a self,
        record: &'a ProgramRecord,
    ) -> Option<&'a str> {
        let mut id = record.id.as_str();
        let mut app = record.app.as_deref();
        while app.is_none() && !id.is_empty() {
            id = id.rsplit_once('/').map_or("", |(parent, _)| parent);
            app = self
                .records
                .iter()
                .map(|record| &record.value)
                .find(|record| record.id == id)
                .and_then(|record| record.app.as_deref());
        }
        app
    }
}

pub(crate) fn parse_program(
    payload: &[u8],
    body: &[u8],
) -> Option<ProgramReport> {
    // Reserve two bytes each for OSC and ST so the same limit applies to BEL
    // and ST.
    if payload.len() > 4092 {
        return None;
    }
    if body == b"?" {
        return Some(ProgramReport::Query);
    }
    let mut state = None;
    let mut id = None;
    let mut kind = None;
    let mut progress = None;
    let mut app = None;
    let mut title = None;
    let mut message = None;
    for pair in body.split(|&byte| byte == b':') {
        let Some(separator) = pair.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let key = pair[..separator].trim_ascii();
        let value = pair[separator + 1..].trim_ascii();
        let limit = match key {
            b"id" => 128,
            b"app" => 32,
            b"title" => 256,
            b"msg" => 2732,
            _ => usize::MAX,
        };
        if key.len() > 16 || value.len() > limit {
            return None;
        }
        if !value
            .iter()
            .all(|&byte| is_segment_byte(byte) || matches!(byte, b',' | b'/' | b'='))
        {
            if key == b"id" {
                return None;
            }
            continue;
        }
        let value = std::str::from_utf8(value).ok()?;
        match key {
            b"state" => state = Some(value),
            b"id" => id = Some(value),
            b"kind" => {
                kind = match value {
                    "permission" => Some(BlockedKind::Permission),
                    "question" => Some(BlockedKind::Question),
                    "auth" => Some(BlockedKind::Auth),
                    _ => None,
                }
            }
            b"progress" => progress = parse_percent(value),
            b"app" => app = is_segment(value).then_some(value),
            b"title" => title = Some(decode_text(value, 192)?),
            b"msg" => message = Some(decode_text(value, 2048)?),
            _ => {}
        }
    }
    if let Some(id) = id
        && (id.split('/').count() > 8 || !id.split('/').all(is_segment))
    {
        return None;
    }
    let id = id.unwrap_or_default().to_owned();
    let state = match state? {
        "clear" => return Some(ProgramReport::Clear(id)),
        "idle" => ProgramState::Idle,
        "working" => ProgramState::Active(ActivityState::Working),
        "blocked" => ProgramState::Active(ActivityState::Blocked),
        "done" => ProgramState::Active(ActivityState::Done),
        "error" => ProgramState::Active(ActivityState::Error),
        _ => return None,
    };
    let blocked = state == ProgramState::Active(ActivityState::Blocked);
    let busy = blocked || state == ProgramState::Active(ActivityState::Working);
    Some(ProgramReport::Set(ProgramRecord {
        id,
        state,
        kind: kind.filter(|_| blocked),
        progress: progress.filter(|_| busy),
        app: app.map(str::to_owned),
        title,
        message,
    }))
}

fn is_segment_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-')
}

fn is_segment(value: &str) -> bool {
    (1..=32).contains(&value.len()) && value.bytes().all(is_segment_byte)
}

fn decode_text(
    value: &str,
    max_bytes: usize,
) -> Option<String> {
    let engine = if value.ends_with('=') {
        STANDARD
    } else {
        STANDARD_NO_PAD
    };
    let bytes = engine.decode(value).ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    let mut text = String::from_utf8(bytes).ok()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    // Keep excluding the reserved code point in the U+2060..U+206F range.
    text.retain(|ch| ch != '\u{2065}');
    Some(crate::single_line_display_text(&text, None))
}

#[test]
fn activity_text_rejects_controls_and_strips_invisible_separators() {
    let text = STANDARD.encode("a\u{2028}b\u{2029}c\u{2065}\u{202e}\u{600} d");
    assert_eq!(decode_text(&text, 64).as_deref(), Some("abc d"));
    assert_eq!(decode_text(&STANDARD.encode("a\nb"), 64), None);
}

fn parse_percent(value: &str) -> Option<u8> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u8>().ok().filter(|&percent| percent <= 100)
}

pub(crate) fn parse_progress(body: &[u8]) -> Option<ProgressReport> {
    let args = std::str::from_utf8(body.strip_prefix(b"4;")?).ok()?;
    let (state, value) = args.split_once(';').unwrap_or((args, ""));
    let percent = if value.is_empty() {
        None
    } else {
        parse_percent(value)
    };
    let report = match state {
        "0" => ProgressReport::Clear,
        "1" => ProgressReport::Working(percent?),
        "2" if value.is_empty() || percent.is_some() => ProgressReport::Error(percent),
        "3" => ProgressReport::Indeterminate,
        "4" if value.is_empty() || percent.is_some() => ProgressReport::Paused(percent),
        _ => return None,
    };
    Some(report)
}
