use crate::ReplayEligibility;
use crate::replay_eligibility;

/// Retention policy for a history source ordered from newest to oldest.
#[derive(Clone, Copy)]
pub struct RetentionLimit {
    window: usize,
    replay: bool,
}

#[derive(Clone, Copy)]
pub enum RetainedCommand {
    General,
    SingleLine,
}

impl RetentionLimit {
    /// Keep the newest commands regardless of what the editor can replay.
    pub const fn all(window: usize) -> Self {
        Self {
            window,
            replay: false,
        }
    }

    /// Keep a full window of replayable commands and of single-line commands.
    pub const fn replay(window: usize) -> Self {
        Self {
            window,
            replay: true,
        }
    }

    pub const fn window(self) -> usize {
        self.window
    }

    pub const fn max_retained(self) -> usize {
        if self.replay {
            self.window.saturating_mul(2)
        } else {
            self.window
        }
    }

    pub fn classify(
        self,
        command: &str,
    ) -> Option<RetainedCommand> {
        if !self.replay {
            return Some(RetainedCommand::General);
        }
        match replay_eligibility(command) {
            ReplayEligibility::SingleLine => Some(RetainedCommand::SingleLine),
            ReplayEligibility::Multiline => Some(RetainedCommand::General),
            ReplayEligibility::Blank | ReplayEligibility::UnsupportedControl => None,
        }
    }

    pub const fn count(self) -> RetentionCount {
        RetentionCount {
            limit: self,
            total: 0,
            single_lines: 0,
        }
    }
}

/// Counts unique commands retained in newest-first order. Replay mode keeps
/// an older single-line fallback when the first window contains multiline text.
pub struct RetentionCount {
    limit: RetentionLimit,
    total: usize,
    single_lines: usize,
}

impl RetentionCount {
    pub fn needs(
        &self,
        command: RetainedCommand,
    ) -> bool {
        self.total < self.limit.window
            || (self.limit.replay
                && matches!(command, RetainedCommand::SingleLine)
                && self.single_lines < self.limit.window)
    }

    /// Record a command after checking that it is needed and not a duplicate.
    pub fn record(
        &mut self,
        command: RetainedCommand,
    ) {
        self.total += 1;
        self.single_lines += usize::from(matches!(command, RetainedCommand::SingleLine));
    }

    pub fn is_full(&self) -> bool {
        self.total >= self.limit.window
            && (!self.limit.replay || self.single_lines >= self.limit.window)
    }
}

/// Shell history needs a full window beyond possible duplicates in persistent
/// and local history. Local history can still reflect a previously larger
/// limit.
pub const fn shell_replay_headroom(
    window: usize,
    local_retained: usize,
) -> usize {
    let source_capacity = RetentionLimit::replay(window).max_retained();
    let local = if local_retained > source_capacity {
        local_retained
    } else {
        source_capacity
    };
    source_capacity.saturating_add(local)
}

#[test]
fn replay_retains_full_windows_with_and_without_multiline_support() {
    let limit = RetentionLimit::replay(2);
    let mut count = limit.count();
    let retained: Vec<_> = [
        "line\none",
        "\u{1b}",
        "line\ttwo",
        "old one",
        "skip\nme",
        "old two",
        "older",
    ]
    .into_iter()
    .filter(|command| {
        let Some(kind) = limit.classify(command).filter(|&kind| count.needs(kind)) else {
            return false;
        };
        count.record(kind);
        true
    })
    .collect();
    assert_eq!(retained, ["line\none", "line\ttwo", "old one", "old two"]);
    assert_eq!(retained.len(), limit.max_retained());
    assert!(count.is_full());
    assert_eq!(shell_replay_headroom(2, 1), 8);
    assert_eq!(shell_replay_headroom(2, 6), 10);
    assert_eq!(shell_replay_headroom(usize::MAX, 6), usize::MAX);
}
