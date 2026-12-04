#![allow(clippy::too_many_arguments, clippy::type_complexity)]

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread::Thread;

use parking_lot::Mutex;
use pty_pipe41::MAX_READ_CHUNK;
use pty_pipe41::PtyRead;
use pty_pipe41::PtyReader;

use crate::SYNCHRONIZED_UPDATE_TIMEOUT;
use crate::TermSnapshotPublisher;
use crate::Terminal;
use crate::TerminalEffects;
use crate::TerminalProcessor;
use crate::processing::drain_host_reports;
use crate::publish_terminal_snapshot;

pub(crate) const TERMINAL_BATCH_TIME_BUDGET: std::time::Duration =
    std::time::Duration::from_millis(4);

pub(crate) fn run_terminal_thread(
    terminal: Arc<Mutex<Terminal>>,
    mut pty_reader: PtyReader,
    stop: Arc<AtomicBool>,
    render_thread_handle: Arc<OnceLock<Thread>>,
    mut snapshot_publisher: TermSnapshotPublisher,
    startup_redraw: Option<Box<dyn Fn() + Send + Sync>>,
    tee_read: Box<dyn Fn(&[u8]) + Send + Sync>,
    deliver_effects: Box<dyn Fn(TerminalEffects) + Send + Sync>,
) {
    let mut processor = TerminalProcessor::new();
    let mut buf = [0u8; MAX_READ_CHUNK];
    let mut output_finished = false;

    loop {
        pty_reader.clear_pending();
        let mut hit_budget = false;
        let mut batch_effects = TerminalEffects::default();
        let batch_start = std::time::Instant::now();
        while !output_finished {
            let n = match pty_reader.read(&mut buf) {
                PtyRead::Data(n) => n,
                PtyRead::Pending => break,
                PtyRead::Eof => {
                    output_finished = true;
                    break;
                }
                PtyRead::Failed(error) => {
                    warn!("PTY output ended with a read error: {error}");
                    output_finished = true;
                    break;
                }
            };
            trace!("Read {n} bytes from PTY");
            tee_read(&buf[..n]);

            let effects = {
                let mut terminal = terminal.lock();
                processor.process_bytes(&mut terminal, &buf[..n])
            };
            batch_effects.extend(effects);
            if terminal_batch_budget_exhausted(batch_start) {
                hit_budget = true;
                break;
            }
        }

        if !batch_effects.is_empty() {
            deliver_effects(batch_effects);
        }

        let mut host_effects = TerminalEffects::default();
        let synchronize_start = {
            let mut terminal = terminal.lock();
            publish_terminal_snapshot(&mut terminal, &mut snapshot_publisher);
            // Host changes can wake the thread without any new PTY output.
            drain_host_reports(&mut terminal, &mut host_effects.host_bytes);
            terminal.modes.synchronized_update_since
        };
        if !host_effects.is_empty() {
            deliver_effects(host_effects);
        }

        if let Some(request_redraw) = startup_redraw.as_ref() {
            request_redraw();
        }
        if let Some(thread) = render_thread_handle.get() {
            thread.unpark();
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        if hit_budget {
            std::thread::yield_now();
            continue;
        }

        if let Some(synch_start) = synchronize_start {
            let time_until_sync =
                synch_start + SYNCHRONIZED_UPDATE_TIMEOUT - std::time::Instant::now();
            if time_until_sync > std::time::Duration::from_millis(0) {
                std::thread::park_timeout(time_until_sync);
            } else {
                std::thread::yield_now();
            }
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

    #[test]
    fn terminal_batch_budget_trips_on_time_limit() {
        let start = std::time::Instant::now() - super::TERMINAL_BATCH_TIME_BUDGET;
        assert!(super::terminal_batch_budget_exhausted(start));
    }
}
