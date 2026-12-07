#![allow(clippy::too_many_arguments, clippy::type_complexity)]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use pty_pipe41::MAX_READ_CHUNK;
use pty_pipe41::PtyReader;

use crate::SYNCHRONIZED_UPDATE_TIMEOUT;
use crate::TermSnapshotPublisher;
use crate::Terminal;
use crate::TerminalEffects;
use crate::TerminalProcessor;
use crate::processing::BatchBudget;
use crate::processing::TerminalAccess;
use crate::processing::drain_host_reports;
use crate::publish_terminal_snapshot;

pub(crate) const TERMINAL_BATCH_TIME_BUDGET: std::time::Duration =
    std::time::Duration::from_millis(4);

pub(crate) fn run_terminal_thread(
    terminal: Arc<Mutex<Terminal>>,
    mut pty_reader: PtyReader,
    stop: Arc<AtomicBool>,
    mut snapshot_publisher: TermSnapshotPublisher,
    snapshot_ready: &(dyn Fn() + Send + Sync),
    tee_read: Box<dyn Fn(&[u8]) + Send + Sync>,
    deliver_effects: Box<dyn Fn(TerminalEffects) + Send + Sync>,
) {
    let mut processor = TerminalProcessor::new();
    let mut buf = [0u8; MAX_READ_CHUNK];
    let mut read = 0;
    let mut offset = 0;

    loop {
        pty_reader.clear_pending();
        let mut hit_budget = false;
        let mut batch_effects = TerminalEffects::default();
        let mut budget = BatchBudget {
            start: std::time::Instant::now(),
            remaining_repeats: 4096,
        };
        loop {
            if offset == read && !processor.has_pending_work() {
                read = pty_reader.read(&mut buf);
                offset = 0;
                if read == 0 {
                    break;
                }
                trace!("Read {read} bytes from PTY");
                tee_read(&buf[..read]);
            }

            let (consumed, effects) = {
                let mut terminal = terminal.lock();
                processor.process(
                    TerminalAccess::Shared {
                        guard: &mut terminal,
                        host_popped_rows: [0; 2],
                    },
                    &buf[offset..read],
                    Some(&mut budget),
                )
            };
            offset += consumed;
            batch_effects.extend(effects);
            if budget.remaining_repeats == 0 || terminal_batch_budget_exhausted(budget.start) {
                hit_budget = true;
                break;
            }
        }

        if !batch_effects.is_empty() {
            deliver_effects(batch_effects);
        }

        let mut host_effects = TerminalEffects::default();
        let wake_deadline = {
            let mut terminal = terminal.lock();
            let synchronize_start = terminal
                .modes
                .synchronized_update_since
                .filter(|start| start.elapsed() < SYNCHRONIZED_UPDATE_TIMEOUT);
            publish_terminal_snapshot(&mut terminal, &mut snapshot_publisher);
            // Host changes can wake the thread without any new PTY output.
            drain_host_reports(&mut terminal, &mut host_effects.host_bytes);
            synchronize_start
                .map(|start| start + SYNCHRONIZED_UPDATE_TIMEOUT)
                .into_iter()
                .chain(terminal.pending_clipboard_read.deadline())
                .min()
        };
        if !host_effects.is_empty() {
            deliver_effects(host_effects);
        }

        snapshot_ready();

        if stop.load(Ordering::Acquire) {
            break;
        }

        if hit_budget {
            std::thread::yield_now();
            continue;
        }

        if let Some(deadline) = wake_deadline {
            std::thread::park_timeout(
                deadline.saturating_duration_since(std::time::Instant::now()),
            );
        } else {
            std::thread::park();
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
    }
}

pub(crate) fn terminal_batch_budget_exhausted(batch_start: std::time::Instant) -> bool {
    batch_start.elapsed() >= TERMINAL_BATCH_TIME_BUDGET
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use parking_lot::Mutex;

    use crate::TerminalProcessor;
    use crate::processing::BatchBudget;
    use crate::processing::TerminalAccess;
    use crate::test_support::TestTerm;

    #[test]
    fn repeat_slices_keep_later_input_in_order() {
        let mut term = TestTerm::new_80x24();
        let mut reference = TestTerm::new_80x24();
        let data = b"x\x1b[9000b\x1b[5000bZ";
        reference.process(data);
        let terminal = Mutex::new(term.inner);
        let mut processor = TerminalProcessor::new();
        let mut offset = 0;
        let mut batches = 0;
        while offset < data.len() || processor.has_pending_work() {
            let mut budget = BatchBudget {
                start: Instant::now(),
                remaining_repeats: 1024,
            };
            let (consumed, _) = processor.process(
                TerminalAccess::Shared {
                    guard: &mut terminal.lock(),
                    host_popped_rows: [0; 2],
                },
                &data[offset..],
                Some(&mut budget),
            );
            offset += consumed;
            batches += 1;
            assert!(batches < 100, "processor did not advance");
        }
        assert!(batches > 1);
        term.inner = terminal.into_inner();
        assert_eq!(
            term.inner.active.cursor.row,
            reference.inner.active.cursor.row
        );
        assert_eq!(
            term.inner.active.cursor.col,
            reference.inner.active.cursor.col
        );
        assert!(
            term.inner
                .active
                .grid
                .rows
                .iter()
                .zip(&reference.inner.active.grid.rows)
                .all(|(row, expected)| row.cells() == expected.cells())
        );
    }

    #[test]
    fn terminal_batch_budget_trips_on_time_limit() {
        let start = std::time::Instant::now() - super::TERMINAL_BATCH_TIME_BUDGET;
        assert!(super::terminal_batch_budget_exhausted(start));
    }
}
