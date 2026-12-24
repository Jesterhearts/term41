#![allow(clippy::too_many_arguments, clippy::type_complexity)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;
use pty_pipe41::MAX_READ_CHUNK;
use pty_pipe41::PtyOutputEnd;
use pty_pipe41::PtyReader;

use crate::TermSnapshotPublisher;
use crate::Terminal;
use crate::TerminalEffects;
use crate::TerminalOutputEnd;
use crate::TerminalProcessor;
use crate::processing::BatchBudget;
use crate::processing::PARSE_SLICE;
use crate::processing::TerminalAccess;
use crate::processing::drain_host_reports;
use crate::publish_terminal_snapshot;
use crate::thread::OutputPrefixRequest;

pub(crate) struct OutputPrefix {
    pub(crate) request: OutputPrefixRequest,
    remaining: usize,
}

fn finish_output_prefix(
    prefix: &mut Option<OutputPrefix>,
    end: Option<PtyOutputEnd>,
) -> bool {
    let Some(active) = prefix.as_ref() else {
        return false;
    };
    let result = match (active.remaining, end) {
        (_, Some(PtyOutputEnd::ReadFailed)) => Err(PtyOutputEnd::ReadFailed),
        (_, Some(PtyOutputEnd::DrainTimeout)) => Err(PtyOutputEnd::DrainTimeout),
        (0, _) => Ok(()),
        (_, Some(PtyOutputEnd::Eof)) => Err(PtyOutputEnd::DrainTimeout),
        _ if Instant::now() >= active.request.deadline => Err(PtyOutputEnd::DrainTimeout),
        _ => return false,
    };
    if let Some(active) = prefix.take() {
        (active.request.finish)(result);
    }
    true
}

const TERMINAL_BATCH_TIME_BUDGET: Duration = Duration::from_millis(4);
const SCROLL_FRAME_TIME: Duration = Duration::from_millis(16);
const SCROLL_PACING_LIMIT: Duration = Duration::from_millis(64);

fn next_wake_deadline(
    processor: &mut TerminalProcessor,
    terminal: &mut Terminal,
    now: Instant,
) -> Option<Instant> {
    // A stalled sender may never wake the task with another PTY read.
    processor.expire_payloads(terminal, now);
    processor.protocol_deadline(terminal, None)
}

fn can_pace_scroll(
    reader: &PtyReader,
    consumer_started: Instant,
    last_output: Instant,
    drain_requested: bool,
) -> bool {
    !drain_requested
        && !reader.output_ended()
        && reader
            .next_exit_drain_deadline(consumer_started, last_output)
            .is_none()
}

pub(crate) async fn run_terminal_task(
    wake: &Arc<tokio::sync::Notify>,
    terminal: Arc<Mutex<Terminal>>,
    mut pty_reader: PtyReader,
    stop: Arc<AtomicBool>,
    mut snapshot_publisher: TermSnapshotPublisher,
    snapshot_ready: &(dyn Fn() + Send + Sync),
    tee_read: Box<dyn Fn(&[u8]) + Send + Sync>,
    deliver_effects: Box<dyn Fn(TerminalEffects) + Send + Sync>,
    output_prefix: &Mutex<VecDeque<OutputPrefixRequest>>,
    prefix: &mut Option<OutputPrefix>,
    output_drained: &mut Option<Box<dyn FnOnce(TerminalOutputEnd) + Send>>,
    now: impl Fn() -> Instant,
) {
    let consumer_started = std::time::Instant::now();
    pty_reader.begin_exit_drain_window(consumer_started);
    terminal
        .lock()
        .pending_clipboard_read
        .set_task_wake(wake.clone());
    let mut last_output = consumer_started;
    let mut processor = TerminalProcessor::new();
    let mut buf = vec![0u8; MAX_READ_CHUNK];
    let mut read = 0;
    let mut offset = 0;
    let mut exit_drain_cutoff = None;
    let mut scroll_delay_left = SCROLL_PACING_LIMIT;

    while !stop.load(Ordering::Acquire) {
        pty_reader.clear_pending();
        let mut hit_budget = false;
        let mut pace_scroll = false;
        let mut drained = None;
        let mut batch_effects = TerminalEffects::default();
        let batch_started = now();
        // The cutoff applies to incoming bytes even while the parser has
        // accepted work left to process.
        if output_drained.is_some()
            && pty_reader.advance_exit_drain(consumer_started, last_output, false, batch_started)
        {
            exit_drain_cutoff = Some(PtyOutputEnd::DrainTimeout);
        }
        {
            let mut budget = BatchBudget {
                deadline: batch_started + TERMINAL_BATCH_TIME_BUDGET,
                now: &now,
                remaining_repeats: 4096,
                pace_scroll: false,
            };
            while !stop.load(Ordering::Acquire) {
                if prefix.is_none()
                    && let Some(request) = output_prefix.lock().pop_front()
                {
                    *prefix = Some(OutputPrefix {
                        request,
                        remaining: pty_reader.buffered_output_len(),
                    });
                }
                let end = prefix
                    .as_ref()
                    .filter(|prefix| prefix.remaining == 0)
                    .and_then(|_| pty_reader.output_end().or(exit_drain_cutoff));
                if finish_output_prefix(prefix, end) {
                    // Give the next request a chance to set its own read limit.
                    continue;
                }
                if offset == read && !processor.has_pending_work() {
                    if read != 0 {
                        last_output = std::time::Instant::now();
                    }
                    // An empty read only proves the output is drained if the
                    // pump had already ended before the read.
                    let end = pty_reader.output_end();
                    let read_limit = prefix
                        .as_ref()
                        .map_or(buf.len(), |prefix| prefix.remaining.min(buf.len()));
                    read = pty_reader.read(&mut buf[..read_limit]);
                    offset = 0;
                    if read == 0
                        && output_drained.is_some()
                        && end.is_none()
                        && pty_reader.advance_exit_drain(consumer_started, last_output, true, now())
                    {
                        // The pump may still be committing staged bytes. A
                        // prefix that finishes in the meantime must report the
                        // cutoff.
                        exit_drain_cutoff = Some(PtyOutputEnd::DrainTimeout);
                        continue;
                    }
                    if read == 0 {
                        scroll_delay_left = SCROLL_PACING_LIMIT;
                        if finish_output_prefix(prefix, end) {
                            continue;
                        }
                        drained = end;
                        break;
                    }
                    trace!("Read {read} bytes from PTY");
                    tee_read(&buf[..read]);
                    if let Some(prefix) = prefix.as_mut() {
                        prefix.remaining -= read;
                    }
                    let end = prefix
                        .as_ref()
                        .filter(|prefix| prefix.remaining == 0)
                        .and_then(|_| pty_reader.output_end().or(exit_drain_cutoff));
                    finish_output_prefix(prefix, end);
                }

                // Let small scrolls animate, then catch up until the current
                // stream of output runs dry.
                budget.pace_scroll = !scroll_delay_left.is_zero()
                    && read - offset + pty_reader.buffered_output_len() < PARSE_SLICE
                    && can_pace_scroll(
                        &pty_reader,
                        consumer_started,
                        last_output,
                        exit_drain_cutoff.is_some()
                            || prefix.is_some()
                            || !output_prefix.lock().is_empty(),
                    );
                let (consumed, needs_encoding) = {
                    let mut terminal = terminal.lock();
                    let before = terminal.scroll_generation();
                    // Downloads share the batch limit. Give the parser the
                    // existing queue so Kitty can reply before merging effects.
                    let (consumed, mut effects) = processor.process_with_downloads(
                        TerminalAccess::Shared(&mut terminal),
                        &buf[offset..read.min(offset + PARSE_SLICE)],
                        Some(&mut budget),
                        std::mem::take(&mut batch_effects.iterm_downloads),
                    );
                    batch_effects.iterm_downloads = std::mem::take(&mut effects.iterm_downloads);
                    pace_scroll = budget.pace_scroll && terminal.pace_scroll_since(before);
                    let needs_encoding = effects
                        .clipboard_replies
                        .iter()
                        .any(crate::io::clipboard::ClipboardReply::needs_encoding);
                    batch_effects
                        .extend_in_pty_order(effects, &mut terminal.pending_clipboard_read);
                    parking_lot::MutexGuard::unlock_fair(terminal);
                    (consumed, needs_encoding)
                };
                offset += consumed;
                // Encoding can take most of a batch on its own. Finish this
                // batch before collecting any more clipboard text.
                if needs_encoding || budget.exhausted() || pace_scroll {
                    hit_budget = true;
                    break;
                }
            }

            if stop.load(Ordering::Acquire) {
                break;
            }
        }
        if drained.is_some() {
            let mut terminal = terminal.lock();
            let effects = processor.finish_input_with_access(TerminalAccess::Shared(&mut terminal));
            batch_effects.extend_in_pty_order(effects, &mut terminal.pending_clipboard_read);
        }
        if !batch_effects.is_empty() {
            batch_effects.encode_clipboard_replies();
            deliver_effects(batch_effects);
        }

        let mut host_effects = TerminalEffects::default();
        let (wake_deadline, search_pending) = {
            let mut terminal = terminal.lock();
            crate::screen::palette_sync::flush_palette_rows(&mut terminal);
            publish_terminal_snapshot(&mut terminal, &mut snapshot_publisher);
            // Host changes can wake the task without any new PTY output.
            drain_host_reports(&mut terminal, &mut host_effects);
            let deadline = next_wake_deadline(&mut processor, &mut terminal, Instant::now());
            (deadline, terminal.search.scan_pending())
        };
        if !host_effects.is_empty() {
            host_effects.encode_clipboard_replies();
            deliver_effects(host_effects);
        }

        snapshot_ready();
        if let Some(end) = drained
            && let Some(notify) = output_drained.take()
        {
            notify(TerminalOutputEnd::Pty(end));
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        if hit_budget || search_pending {
            if pace_scroll {
                // A wake can mean new output, a host change, or shutdown.
                // Count the whole frame against the burst's delay limit even
                // if the wait is interrupted.
                scroll_delay_left -= SCROLL_FRAME_TIME;
                let frame_deadline = Instant::now() + SCROLL_FRAME_TIME;
                let deadline =
                    wake_deadline.map_or(frame_deadline, |deadline| deadline.min(frame_deadline));
                let _ = tokio::time::timeout_at(deadline.into(), wake.notified()).await;
            } else {
                tokio::task::yield_now().await;
            }
            continue;
        }

        let drain_deadline = output_drained
            .as_ref()
            .and_then(|_| pty_reader.next_exit_drain_deadline(consumer_started, last_output));
        let prefix_deadline = prefix.as_ref().map(|prefix| prefix.request.deadline);
        if let Some(deadline) = wake_deadline
            .into_iter()
            .chain(drain_deadline)
            .chain(prefix_deadline)
            .min()
        {
            let _ = tokio::time::timeout_at(deadline.into(), wake.notified()).await;
        } else {
            wake.notified().await;
        }
    }
    if output_drained.is_some() {
        // Stop accepting new PTY reads. Save buffered bytes without parsing
        // more terminal actions for a tab that is already gone.
        // Keep the callback available for recovery if the consumer panics.
        pty_reader.drain_buffered_async(wake, tee_read).await;
    }
    if let Some(notify) = output_drained.take() {
        notify(TerminalOutputEnd::Closed);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::collections::VecDeque;
    use std::sync::Arc;
    #[cfg(unix)]
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use parking_lot::Mutex;
    #[cfg(unix)]
    use pty_pipe41::PtyGeometry;
    use pty_pipe41::PtyOutputEnd;
    #[cfg(unix)]
    use pty_pipe41::test_support::TEST_GEOMETRY;
    use pty_pipe41::test_support::reader_with_ended_output;

    use crate::TerminalProcessor;
    use crate::processing::BatchBudget;
    use crate::processing::TerminalAccess;
    use crate::test_support::TestTerm;

    #[cfg(unix)]
    fn spawn_shell(
        geometry: PtyGeometry,
        script: &str,
        data_thread: impl Into<pty_pipe41::ConsumerWake>,
    ) -> (
        pty_pipe41::Pty,
        pty_pipe41::PtyWriter,
        pty_pipe41::PtyReader,
    ) {
        use pty_pipe41::LaunchCommand;
        use pty_pipe41::PtyLaunchOptions;

        pty_pipe41::Pty::spawn_with_options(
            1_u64,
            geometry,
            PtyLaunchOptions {
                command: Some(LaunchCommand::Argv(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    script.into(),
                ])),
                ..PtyLaunchOptions::default()
            },
            data_thread,
            |_, _| {},
        )
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn worker_delivers_approval_before_the_reply_waiting_behind_it() {
        let (_pty, _writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf '\\033[5n\\033]52;c;?\\007\\033[6n'",
            Arc::new(OnceLock::from(thread::current())),
        );
        let timeout = Instant::now() + Duration::from_secs(5);
        while reader.buffered_output_len() < b"\x1b[5n\x1b]52;c;?\x07\x1b[6n".len() {
            assert!(
                Instant::now() < timeout,
                "PTY did not buffer the test input"
            );
            thread::park_timeout(Duration::from_millis(1));
        }

        let mut terminal = TestTerm::new_80x24().inner;
        terminal.protocol.feature_permissions.clipboard.read = config41::PermissionPolicy::Ask;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let stop = Arc::new(AtomicBool::new(false));
        let replies = Arc::new(Mutex::new(Vec::new()));
        let delivered = replies.clone();
        let batch_start = Instant::now();
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &Arc::default(),
                Arc::new(Mutex::new(terminal)),
                reader,
                stop.clone(),
                publisher,
                &|| stop.store(true, Ordering::Release),
                Box::new(|_| {}),
                Box::new(move |effects| {
                    delivered
                        .lock()
                        .push((effects.host_bytes, effects.clipboard_requests.len()));
                    // Drop the approval to deny it. The host-report drain must
                    // then deliver the cursor report without another PTY read.
                    drop(effects.clipboard_requests);
                }),
                &Mutex::default(),
                &mut None,
                &mut None,
                || batch_start,
            ));
        assert_eq!(
            *replies.lock(),
            [(b"\x1b[0n".to_vec(), 1), (b"\x1b[1;1R".to_vec(), 0)]
        );
    }

    #[test]
    fn fifth_kitty_download_in_a_batch_replies_busy_across_parse_slices() {
        use std::fmt::Write;

        let mut input = b"\x1b]5113;ac=send;id=test\x07".to_vec();
        let mut expected = "\x1b]5113;ac=status;id=test;st=T0s=\x1b\\".to_owned();
        for (slice, byte) in (b'a'..=b'e').enumerate() {
            input.resize(input.len().max(slice * super::PARSE_SLICE), 0);
            let name = BASE64.encode([byte]);
            input.extend_from_slice(
                format!(
                    "\x1b]5113;ac=file;id=test;fid={byte};n={name}\x07\x1b]5113;ac=end_data;\
                     id=test;fid={byte};d={name}\x07"
                )
                .as_bytes(),
            );
            write!(
                expected,
                "\x1b]5113;ac=status;id=test;fid={byte};st=U1RBUlRFRA==\x1b\\\x1b]5113;ac=status;\
                 id=test;fid={byte};st={}\x1b\\",
                if byte == b'e' {
                    "RUJVU1k="
                } else {
                    "T0s=;sz=1"
                },
            )
            .unwrap();
        }

        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let reader = reader_with_ended_output(&input, PtyOutputEnd::Eof);
        let stop = Arc::new(AtomicBool::new(false));
        let batches = Arc::new(Mutex::new(Vec::new()));
        let delivered = batches.clone();
        let batch_start = Instant::now();
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &Arc::default(),
                Arc::new(Mutex::new(terminal)),
                reader,
                stop.clone(),
                publisher,
                &|| stop.store(true, Ordering::Release),
                Box::new(|_| {}),
                Box::new(move |effects| delivered.lock().push(effects)),
                &Mutex::default(),
                &mut None,
                &mut None,
                || batch_start,
            ));
        let batches = batches.lock();
        assert_eq!(batches.len(), 1);
        let batch = &batches[0];
        assert_eq!(batch.host_bytes, expected.as_bytes());
        assert_eq!(batch.dropped_iterm_downloads, 1);
        let downloads: Vec<_> = batch
            .iterm_downloads
            .iter()
            .map(|download| download.bytes.as_slice())
            .collect();
        assert_eq!(downloads, [b"a", b"b", b"c", b"d"]);
    }

    #[test]
    fn parser_worker_decodes_a_large_single_part_upload() {
        let runtime = crate::thread::parser_runtime().unwrap();
        runtime
            .block_on(runtime.spawn(async {
                let term = Mutex::new(TestTerm::new_80x24().inner);
                let mut processor = TerminalProcessor::new();
                let pixels = vec![42; 4096];
                let input = format!(
                    "\x1b_Ga=t,f=32,s=32,v=32,i=7;{}\x1b\\",
                    BASE64.encode(&pixels)
                );
                for slice in input.as_bytes().chunks(super::PARSE_SLICE) {
                    let (consumed, _) =
                        processor.process(TerminalAccess::Shared(&mut term.lock()), slice, None);
                    assert_eq!(consumed, slice.len());
                }
                assert_eq!(
                    term.lock().kitty_images().get(7).unwrap().frames[0].pixels,
                    pixels
                );
            }))
            .unwrap();
    }

    #[test]
    fn idle_worker_wakes_for_unfinished_files_and_strings() {
        let mut terminal = TestTerm::new_80x24().inner;
        let mut processor = TerminalProcessor::new();
        let start = Instant::now();
        processor.process_bytes(
            &mut terminal,
            b"\x1b]5113;id=test;ac=send;q=2\x07\x1b]5113;id=test;ac=file;fid=1;n=YQ==\x07",
        );
        let file_deadline = terminal.protocol.kitty_transfers.deadline().unwrap();
        processor.process_bytes(&mut terminal, b"\x1b]2;unfinished");
        let first = super::next_wake_deadline(&mut processor, &mut terminal, start);
        assert_eq!(first, Some(file_deadline));
        let next = super::next_wake_deadline(&mut processor, &mut terminal, file_deadline);
        assert_eq!(terminal.protocol.kitty_transfers.deadline(), None);
        if let Some(next) = next {
            assert!(next > file_deadline);
            assert_eq!(
                super::next_wake_deadline(&mut processor, &mut terminal, next),
                None
            );
        }
        processor.process_bytes(&mut terminal, b"hidden\x07");
        assert!(terminal.metadata.current_title.is_none());
    }

    #[test]
    fn worker_delivers_a_large_osc52_reply_in_pty_order() {
        let mut terminal = TestTerm::new_80x24().inner;
        terminal.clipboard = clip41::Clipboard::in_memory();
        let text = "\u{e9}a".repeat(256 * 1024) + "b";
        terminal
            .clipboard
            .set(clip41::ClipboardKind::Clipboard, &text);
        terminal.protocol.feature_permissions.clipboard.read = config41::PermissionPolicy::Allow;
        terminal.protocol.feature_permissions.clipboard.write = config41::PermissionPolicy::Allow;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let reader = reader_with_ended_output(
            b"\x1b[5n\x1b]52;c;?\x07\x1b[6n\x1b]52;c;bmV3\x07\x1b]52;c;?\x07",
            pty_pipe41::PtyOutputEnd::Eof,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stop_after_drain = stop.clone();
        let replies = Arc::new(Mutex::new(Vec::new()));
        let delivered = replies.clone();
        let now = Instant::now();
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &Arc::default(),
                Arc::new(Mutex::new(terminal)),
                reader,
                stop,
                publisher,
                &|| {},
                Box::new(|_| {}),
                Box::new(move |effects| {
                    assert!(effects.clipboard_replies.is_empty());
                    delivered.lock().extend(effects.host_bytes);
                }),
                &Mutex::default(),
                &mut None,
                &mut Some(Box::new(move |end| {
                    assert_eq!(
                        end,
                        crate::TerminalOutputEnd::Pty(pty_pipe41::PtyOutputEnd::Eof)
                    );
                    stop_after_drain.store(true, Ordering::Release);
                })),
                || now,
            ));
        let replies = replies.lock();
        let encoded = replies
            .strip_prefix(b"\x1b[0n\x1b]52;c;")
            .unwrap()
            .strip_suffix(b"\x1b\\\x1b[1;1R\x1b]52;c;bmV3\x1b\\")
            .unwrap();
        assert_eq!(BASE64.decode(encoded).unwrap(), text.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn idle_task_drains_reports_after_clipboard_approval_or_denial() {
        use std::future::poll_fn;
        use std::pin::pin;
        use std::task::Poll;

        use crate::TerminalEffects;

        let (pty, _writer, _reader) = spawn_shell(
            TEST_GEOMETRY,
            "exec cat",
            Arc::new(OnceLock::from(std::thread::current())),
        );
        let foreground = pty.foreground();
        let group = foreground.process_group().unwrap();

        let text = "approved".repeat(64 * 1024);
        for approved_group in [Some(group), None, Some(group.wrapping_add(1))] {
            let mut terminal = TestTerm::new_80x24().inner;
            terminal.clipboard = clip41::Clipboard::in_memory();
            terminal
                .clipboard
                .set(clip41::ClipboardKind::Clipboard, &text);
            terminal.protocol.feature_permissions.clipboard.read = config41::PermissionPolicy::Ask;
            let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
            let reader = reader_with_ended_output(
                b"\x1b[5n\x1b]52;c;?\x07\x1b[6n",
                pty_pipe41::PtyOutputEnd::Eof,
            );
            let stop = Arc::new(AtomicBool::new(false));
            let effects = Arc::new(Mutex::new(VecDeque::<TerminalEffects>::new()));
            let delivered = effects.clone();
            let stop_after_reply = stop.clone();
            let deliver = move |batch: TerminalEffects| {
                if batch.clipboard_requests.is_empty() {
                    stop_after_reply.store(true, Ordering::Release);
                }
                delivered.lock().push_back(batch);
            };
            crate::thread::parser_runtime().unwrap().block_on(async {
                let wake = Arc::default();
                let output_prefix = Mutex::default();
                let mut prefix = None;
                let mut drained = None;
                let mut task = pin!(super::run_terminal_task(
                    &wake,
                    Arc::new(Mutex::new(terminal)),
                    reader,
                    stop.clone(),
                    publisher,
                    &|| {},
                    Box::new(|_| {}),
                    Box::new(deliver),
                    &output_prefix,
                    &mut prefix,
                    &mut drained,
                    Instant::now,
                ));
                assert!(
                    poll_fn(|cx| Poll::Ready(task.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let mut first = effects.lock().pop_front().unwrap();
                assert_eq!(first.host_bytes, b"\x1b[0n");
                assert!(first.clipboard_replies.is_empty());
                let approval = first.clipboard_requests.pop().unwrap();
                if let Some(group) = approved_group {
                    approval
                        .approve(Some((foreground.clone(), group)), |_| {})
                        .unwrap();
                } else {
                    drop(approval);
                }
                tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .expect("clipboard decision did not wake the idle terminal");
            });
            let reply = effects.lock().pop_front().unwrap();
            if approved_group == Some(group) {
                assert!(reply.host_bytes.is_empty());
                assert_eq!(reply.clipboard_replies.len(), 2);
                assert!(reply.clipboard_replies[0].is_guarded());
                let encoded = reply.clipboard_replies[0]
                    .bytes()
                    .strip_prefix(b"\x1b]52;c;")
                    .unwrap()
                    .strip_suffix(b"\x1b\\")
                    .unwrap();
                assert_eq!(BASE64.decode(encoded).unwrap(), text.as_bytes());
                assert!(!reply.clipboard_replies[1].is_guarded());
                assert_eq!(reply.clipboard_replies[1].bytes(), b"\x1b[1;1R");
            } else {
                assert_eq!(reply.host_bytes, b"\x1b[1;1R");
                assert!(reply.clipboard_replies.is_empty());
            }
        }
    }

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
        let start = Instant::now();
        while offset < data.len() || processor.has_pending_work() {
            let mut budget = BatchBudget {
                deadline: start + Duration::from_secs(1),
                now: &|| start,
                remaining_repeats: 1024,
                pace_scroll: false,
            };
            let (consumed, _) = processor.process(
                TerminalAccess::Shared(&mut terminal.lock()),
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
                .zip(reference.inner.active.grid.rows.iter())
                .all(|(row, expected)| row.cells() == expected.cells())
        );
    }

    #[test]
    fn buffer_switch_and_synchronized_output_do_not_pause_for_scroll_pacing() {
        let mut term = TestTerm::new(10, 2, 0, 16, 8);
        term.process(b"A\r\nB\r\nC\x1b[?4h");
        let before = term.inner.scroll_generation();
        term.process(b"\x1b[?1049h");
        assert!(!term.inner.pace_scroll_since(before));
        term.process(b"\x1b[?2026hA\r\nB\r\nC");
        assert_ne!(before, term.inner.scroll_generation());
        assert!(!term.inner.pace_scroll_since(before));
    }

    #[test]
    fn smooth_scroll_yields_after_a_line_scroll_in_live_batches() {
        let mut term = TestTerm::new(10, 2, 0, 16, 8);
        let mut processor = TerminalProcessor::new();
        let mut budget = BatchBudget {
            deadline: Instant::now() + Duration::from_secs(5),
            now: &Instant::now,
            remaining_repeats: 4096,
            pace_scroll: true,
        };
        let input = b"\x1b[?4hA\r\nB\r\nC";
        let (used, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            input,
            Some(&mut budget),
        );
        assert_eq!(&input[used..], b"C");
        processor.process_bytes(&mut term.inner, &input[used..]);
        assert_eq!(term.row_text(1).trim_end(), "C");
    }

    #[test]
    fn smooth_scroll_yields_at_each_wrap_in_a_continuous_ascii_run() {
        let mut term = TestTerm::new(4, 2, 0, 16, 8);
        let mut processor = TerminalProcessor::new();
        let mut budget = BatchBudget {
            deadline: Instant::now() + Duration::from_secs(5),
            now: &Instant::now,
            remaining_repeats: 4096,
            pace_scroll: true,
        };
        let mode = b"\x1b[?4h";
        let input = b"\x1b[?4habcdefghijklmnopqrst";
        let (first, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            input,
            Some(&mut budget),
        );
        assert_eq!(first, mode.len() + 9);
        assert_eq!(term.row_text(0), "efgh");
        assert_eq!(term.row_text(1), "i   ");
        assert_eq!(term.scroll_generation(), 1);

        let (second, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            &input[first..],
            Some(&mut budget),
        );
        assert_eq!(second, 4);
        assert_eq!(term.row_text(0), "ijkl");
        assert_eq!(term.row_text(1), "m   ");
        assert_eq!(term.scroll_generation(), 2);

        budget.pace_scroll = false;
        let (rest, _) = processor.process(
            TerminalAccess::Exclusive(&mut term.inner),
            &input[first + second..],
            Some(&mut budget),
        );
        assert_eq!(first + second + rest, input.len());
        assert_eq!(term.row_text(0), "mnop");
        assert_eq!(term.row_text(1), "qrst");
        assert_eq!(term.scroll_generation(), 3);
    }

    #[test]
    fn smooth_scroll_yields_between_characters_in_mixed_text() {
        let mut term = TestTerm::new(4, 2, 0, 16, 8);
        let mut reference = TestTerm::new(4, 2, 0, 16, 8);
        let mut processor = TerminalProcessor::new();
        let mut budget = BatchBudget {
            deadline: Instant::now() + Duration::from_secs(5),
            now: &Instant::now,
            remaining_repeats: 4096,
            pace_scroll: true,
        };
        let input = "\x1b[?4h\x1b[?2027habécdéfg界\u{301}hi🦀jklmn";
        let mut remaining = input.as_bytes();
        for (expected, scrolls) in [
            ("\x1b[?4h\x1b[?2027habécdéfg界", 1),
            ("\u{301}hi🦀", 1),
            ("jkl", 1),
            ("mn", 0),
        ] {
            let before = term.scroll_generation();
            let (used, _) = processor.process(
                TerminalAccess::Exclusive(&mut term.inner),
                remaining,
                Some(&mut budget),
            );
            assert_eq!(&remaining[..used], expected.as_bytes());
            assert_eq!(term.scroll_generation() - before, scrolls);
            remaining = &remaining[used..];
        }
        assert!(remaining.is_empty());
        reference.process(input.as_bytes());
        for row in 0..2 {
            assert_eq!(term.row_text(row), reference.row_text(row));
        }
    }

    #[cfg(unix)]
    #[test]
    fn live_smooth_scroll_paces_with_an_output_completion_callback() {
        let (_pty, _writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf '\\033[?4hA\\r\\nB\\r\\nC'; exec cat",
            Arc::new(OnceLock::from(thread::current())),
        );
        let timeout = Instant::now() + Duration::from_secs(5);
        while reader.buffered_output_len() < b"\x1b[?4hA\r\nB\r\nC".len() {
            assert!(
                Instant::now() < timeout,
                "PTY did not buffer the test input"
            );
            thread::park_timeout(Duration::from_millis(1));
        }

        let mut terminal = TestTerm::new(10, 2, 0, 16, 8).inner;
        let (publisher, output) = crate::terminal_snapshot_buffer(&mut terminal);
        let snapshots = Mutex::new((output, None::<Instant>));
        let stop = Arc::new(AtomicBool::new(false));
        let now = Instant::now();
        assert!(!super::can_pace_scroll(&reader, now, now, true));
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &Arc::default(),
                Arc::new(Mutex::new(terminal)),
                reader,
                stop.clone(),
                publisher,
                &|| {
                    let (output, first_snapshot) = &mut *snapshots.lock();
                    let snapshot = output.read();
                    if let Some(first) = *first_snapshot {
                        assert_eq!(snapshot.rows[1].cells[0], "C");
                        assert!(first.elapsed() >= Duration::from_millis(16));
                        stop.store(true, Ordering::Release);
                    } else {
                        assert_eq!(snapshot.rows[0].cells[0], "B");
                        assert_eq!(snapshot.rows[1].cells[0], " ");
                        *first_snapshot = Some(Instant::now());
                    }
                },
                Box::new(|_| {}),
                Box::new(|_| {}),
                &Mutex::default(),
                &mut None,
                &mut Some(Box::new(|end| {
                    assert_eq!(end, crate::TerminalOutputEnd::Closed)
                })),
                || now,
            ));
    }

    #[cfg(unix)]
    #[test]
    fn live_smooth_scroll_catches_up_after_its_delay_limit() {
        let (_pty, _writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "stty -opost; printf '\\033[?4h'; i=0; while [ \"$i\" -lt 4000 ]; do printf '\\n'; \
             i=$((i + 1)); done; printf Z; exec cat",
            Arc::new(OnceLock::from(thread::current())),
        );
        let timeout = Instant::now() + Duration::from_secs(5);
        while reader.buffered_output_len() < b"\x1b[?4h".len() + 4001 {
            assert!(
                Instant::now() < timeout,
                "PTY did not buffer the test input"
            );
            thread::park_timeout(Duration::from_millis(1));
        }

        let mut terminal = TestTerm::new(10, 2, 0, 16, 8).inner;
        let (publisher, output) = crate::terminal_snapshot_buffer(&mut terminal);
        let snapshots = Mutex::new((output, 0));
        let stop = Arc::new(AtomicBool::new(false));
        let now = Instant::now();
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &Arc::default(),
                Arc::new(Mutex::new(terminal)),
                reader,
                stop.clone(),
                publisher,
                &|| {
                    let (output, count) = &mut *snapshots.lock();
                    *count += 1;
                    assert!(*count <= 5, "scrolling did not catch up");
                    if output.read().rows[1].cells[0] == "Z" {
                        stop.store(true, Ordering::Release);
                    }
                },
                Box::new(|_| {}),
                Box::new(|_| {}),
                &Mutex::default(),
                &mut None,
                &mut None,
                || now,
            ));
        assert_eq!(snapshots.into_inner().1, 5);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_batch_yields_at_the_deadline_and_resumes_pending_output() {
        use std::cell::Cell;

        let (_pty, _writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf 'x\\033[2bZ'",
            Arc::new(OnceLock::from(thread::current())),
        );
        let timeout = Instant::now() + Duration::from_secs(5);
        while reader.buffered_output_len() < b"x\x1b[2bZ".len() {
            assert!(
                Instant::now() < timeout,
                "PTY did not buffer the test input"
            );
            thread::park_timeout(Duration::from_millis(1));
        }

        let start = Instant::now();
        let deadline = start + super::TERMINAL_BATCH_TIME_BUDGET;
        // Let the parser queue the repeat just before the deadline, then make
        // the pending repeat and the trailing Z wait for the next batch.
        let clock_reads = Cell::new(0);
        let batch_now = || {
            let read = clock_reads.get();
            clock_reads.set(read + 1);
            assert!(read < 32, "worker did not advance to the next batch");
            match read {
                0 => start,
                1 => deadline - Duration::from_nanos(1),
                _ => deadline,
            }
        };

        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, output) = crate::terminal_snapshot_buffer(&mut terminal);
        let output = Mutex::new(output);
        let stop = Arc::new(AtomicBool::new(false));
        let first_snapshot = AtomicBool::new(true);
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &Arc::default(),
                Arc::new(Mutex::new(terminal)),
                reader,
                stop.clone(),
                publisher,
                &|| {
                    let mut output = output.lock();
                    let cells = &output.read().rows[0].cells;
                    let expected = if first_snapshot.swap(false, Ordering::Relaxed) {
                        ["x", " ", " ", " "]
                    } else {
                        stop.store(true, Ordering::Release);
                        ["x", "x", "x", "Z"]
                    };
                    assert_eq!(cells[..4], expected);
                },
                Box::new(|_| {}),
                Box::new(|_| {}),
                &Mutex::default(),
                &mut None,
                &mut None,
                batch_now,
            ));
        assert!(stop.load(Ordering::Acquire));
    }

    #[cfg(unix)]
    #[test]
    fn worker_failure_reports_an_incomplete_output_end() {
        let worker = crate::TerminalThread::new();
        let (pty, mut writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf output; exec cat",
            worker.wake.clone(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while reader.buffered_output_len() == 0 {
            assert!(Instant::now() < deadline, "PTY did not buffer the prefix");
            std::thread::park_timeout(Duration::from_millis(1));
        }
        let (prefix_done, prefixes) = mpsc::channel();
        for request in 1..=2 {
            let prefix_done = prefix_done.clone();
            worker.drain_output_prefix(Duration::from_secs(5), move |result| {
                prefix_done.send((request, result)).unwrap();
            });
        }
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let (done, end) = mpsc::channel();
        let disable_input = writer.input_shutdown();
        worker
            .spawn_with_shutdown(
                "terminal-failure-test".into(),
                Arc::new(Mutex::new(terminal)),
                reader,
                publisher,
                Box::new(|| {}),
                Box::new(|_| panic!("output consumer failed")),
                Box::new(|_| {}),
                Box::new(move |end| {
                    if end == crate::TerminalOutputEnd::WorkerFailed {
                        disable_input();
                    }
                    done.send(end).unwrap();
                }),
            )
            .unwrap();
        assert_eq!(
            end.recv_timeout(Duration::from_secs(5)).unwrap(),
            crate::TerminalOutputEnd::WorkerFailed
        );
        assert!(worker.has_failed());
        for request in 1..=2 {
            assert_eq!(
                prefixes.recv_timeout(Duration::from_secs(5)).unwrap(),
                (request, Err(pty_pipe41::PtyOutputEnd::ReadFailed))
            );
        }
        worker.drain_output_prefix(Duration::from_secs(5), move |result| {
            prefix_done.send((3, result)).unwrap();
        });
        assert_eq!(
            prefixes.try_recv().unwrap(),
            (3, Err(pty_pipe41::PtyOutputEnd::ReadFailed))
        );
        assert_eq!(
            writer.write(b"hidden input").unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        drop(pty);
    }

    fn close_with_buffered_output(panic_on_tail: bool) -> (crate::TerminalOutputEnd, bool) {
        let worker = crate::TerminalThread::new();
        let mut bytes = vec![0; super::MAX_READ_CHUNK];
        bytes.push(b'Z');
        let reader = reader_with_ended_output(&bytes, PtyOutputEnd::Eof);
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let (first_read, started) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let paused = Mutex::new(paused);
        let (done, drained) = mpsc::channel();
        let tail_received = Arc::new(AtomicBool::new(false));
        let received = tail_received.clone();
        worker
            .spawn_with_shutdown(
                "terminal-buffered-close-test".into(),
                Arc::new(Mutex::new(terminal)),
                reader,
                publisher,
                Box::new(|| {}),
                Box::new(move |chunk| {
                    if chunk.len() == super::MAX_READ_CHUNK {
                        first_read.send(()).unwrap();
                        paused.lock().recv_timeout(Duration::from_secs(5)).unwrap();
                    } else {
                        assert_eq!(chunk, b"Z");
                        received.store(true, Ordering::Release);
                        assert!(!panic_on_tail, "shutdown output consumer failed");
                    }
                }),
                Box::new(|_| {}),
                Box::new(move |end| {
                    done.send((end, tail_received.load(Ordering::Acquire)))
                        .unwrap();
                }),
            )
            .unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(worker);
        resume.send(()).unwrap();
        let completion = drained.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            drained.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        completion
    }

    #[test]
    fn worker_reports_closure_after_saving_buffered_output() {
        assert_eq!(
            close_with_buffered_output(false),
            (crate::TerminalOutputEnd::Closed, true)
        );
    }

    #[test]
    fn worker_reports_failure_when_saving_buffered_output_panics_on_close() {
        assert_eq!(
            close_with_buffered_output(true),
            (crate::TerminalOutputEnd::WorkerFailed, true)
        );
    }

    #[test]
    fn pty_read_failure_flushes_a_trailing_legacy_byte() {
        let worker = crate::TerminalThread::new();
        let reader = reader_with_ended_output(b"A\xe9", PtyOutputEnd::ReadFailed);
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, mut output) = crate::terminal_snapshot_buffer(&mut terminal);
        let (done, drained) = mpsc::channel();
        worker
            .spawn_with_shutdown(
                "pty-read-failure-test".into(),
                Arc::new(Mutex::new(terminal)),
                reader,
                publisher,
                Box::new(|| {}),
                Box::new(|_| {}),
                Box::new(|_| {}),
                Box::new(move |end| done.send(end).unwrap()),
            )
            .unwrap();
        assert_eq!(
            drained.recv_timeout(Duration::from_secs(5)).unwrap(),
            crate::TerminalOutputEnd::Pty(PtyOutputEnd::ReadFailed)
        );
        output.update();
        assert_eq!(output.read().rows[0].cells[..2], ["A", "\u{e9}"]);
    }

    #[cfg(unix)]
    #[test]
    fn worker_closure_reports_queued_prefix_as_incomplete() {
        let worker = crate::TerminalThread::new();
        let (_pty, _writer, reader) = spawn_shell(TEST_GEOMETRY, "exec cat", worker.wake.clone());
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let (ready, first_snapshot) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let paused = Mutex::new(paused);
        let (prefix_done, prefix) = mpsc::channel();
        worker
            .spawn_with_shutdown(
                "terminal-closure-test".into(),
                Arc::new(Mutex::new(terminal)),
                reader,
                publisher,
                Box::new(move || {
                    ready.send(()).unwrap();
                    paused.lock().recv_timeout(Duration::from_secs(5)).unwrap();
                }),
                Box::new(|_| {}),
                Box::new(|_| {}),
                Box::new(|_| {}),
            )
            .unwrap();
        first_snapshot.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.drain_output_prefix(Duration::from_secs(5), move |result| {
            prefix_done.send(result).unwrap();
        });
        drop(worker);
        resume.send(()).unwrap();
        assert_eq!(
            prefix.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(pty_pipe41::PtyOutputEnd::DrainTimeout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn queued_output_prefix_drains_both_complete_in_order() {
        let worker = crate::TerminalThread::new();
        let (_pty, _writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf prefix; exec cat",
            worker.wake.clone(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while reader.buffered_output_len() < b"prefix".len() {
            assert!(Instant::now() < deadline, "PTY did not buffer the prefix");
            std::thread::park_timeout(Duration::from_millis(1));
        }

        let (done, completed) = mpsc::channel();
        let bytes = std::sync::Arc::new(Mutex::new(Vec::new()));
        for request in 1..=2 {
            let done = done.clone();
            let bytes = bytes.clone();
            worker.drain_output_prefix(Duration::from_secs(5), move |result| {
                let _ = done.send((request, result, bytes.lock().clone()));
            });
        }

        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        worker
            .spawn_with_shutdown(
                "queued-prefix-test".into(),
                std::sync::Arc::new(Mutex::new(terminal)),
                reader,
                publisher,
                Box::new(|| {}),
                Box::new(move |chunk| bytes.lock().extend_from_slice(chunk)),
                Box::new(|_| {}),
                Box::new(|_| {}),
            )
            .unwrap();

        for request in 1..=2 {
            assert_eq!(
                completed.recv_timeout(Duration::from_secs(5)).unwrap(),
                (request, Ok(()), b"prefix".to_vec())
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn last_prefix_read_reports_the_exit_drain_cutoff() {
        use super::OutputPrefixRequest;
        use super::TerminalOutputEnd;

        let (_pty, _writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "trap '' HUP; /bin/sleep 8 & printf prefix",
            Arc::new(OnceLock::from(thread::current())),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while reader.buffered_output_len() < b"prefix".len()
            || reader
                .next_exit_drain_deadline(Instant::now(), Instant::now())
                .is_none()
        {
            assert!(
                Instant::now() < deadline,
                "PTY did not buffer the exit prefix"
            );
            thread::park_timeout(Duration::from_millis(1));
        }
        assert_eq!(reader.output_end(), None);

        let start = Instant::now();
        assert!(!super::can_pace_scroll(&reader, start, start, false));
        // Reach the hard cutoff while the worker still has the prefix to read.
        let now = || start + Duration::from_secs(60);
        let (done, completed) = mpsc::channel();
        let requests = Mutex::new(VecDeque::from([OutputPrefixRequest {
            deadline: start + Duration::from_secs(5),
            finish: Box::new(move |result| done.send(result).unwrap()),
        }]));
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_after_drain = stop.clone();
        let (tee, bytes) = mpsc::channel();
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &Arc::default(),
                Arc::new(Mutex::new(terminal)),
                reader,
                stop,
                publisher,
                &|| {},
                Box::new(move |chunk| tee.send(chunk.to_vec()).unwrap()),
                Box::new(|_| {}),
                &requests,
                &mut None,
                &mut Some(Box::new(move |end| {
                    assert_eq!(end, TerminalOutputEnd::Pty(PtyOutputEnd::DrainTimeout));
                    stop_after_drain.store(true, Ordering::Release);
                })),
                now,
            ));
        assert_eq!(bytes.into_iter().flatten().collect::<Vec<_>>(), b"prefix");
        assert_eq!(
            completed.try_recv().unwrap(),
            Err(PtyOutputEnd::DrainTimeout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn pending_repeats_do_not_delay_the_exit_drain_cutoff() {
        let (_pty, writer, mut reader) = spawn_shell(
            TEST_GEOMETRY,
            "trap '' HUP; /bin/sleep 8 & printf 'x\\033[9000bZ'",
            Arc::new(OnceLock::from(thread::current())),
        );
        let data = b"x\x1b[9000bZ";
        let start = Instant::now();
        while reader.buffered_output_len() < data.len()
            || reader.next_exit_drain_deadline(start, start).is_none()
        {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "PTY did not buffer output and report child exit"
            );
            thread::park_timeout(Duration::from_millis(1));
        }

        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, mut output) = crate::terminal_snapshot_buffer(&mut terminal);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_after_drain = stop.clone();
        let snapshots = AtomicBool::new(false);
        let writer = Mutex::new(writer);
        crate::thread::parser_runtime()
            .unwrap()
            .block_on(super::run_terminal_task(
                &Arc::default(),
                Arc::new(Mutex::new(terminal)),
                reader,
                stop.clone(),
                publisher,
                &|| {
                    if snapshots.swap(true, Ordering::Relaxed) {
                        assert_eq!(
                            writer.lock().reserve_write(1).err().unwrap().kind(),
                            std::io::ErrorKind::BrokenPipe
                        );
                    }
                },
                Box::new(move |chunk| assert_eq!(chunk, data)),
                Box::new(|_| {}),
                &Mutex::default(),
                &mut None,
                &mut Some(Box::new(move |end| {
                    assert_eq!(
                        end,
                        crate::TerminalOutputEnd::Pty(pty_pipe41::PtyOutputEnd::DrainTimeout)
                    );
                    stop_after_drain.store(true, Ordering::Release);
                })),
                || {
                    if snapshots.load(Ordering::Relaxed) {
                        start + Duration::from_secs(60)
                    } else {
                        start
                    }
                },
            ));
        assert!(stop.load(Ordering::Acquire));
        output.update();
        assert!(
            output
                .read()
                .rows
                .iter()
                .any(|row| row.cells.iter().any(|cell| cell == "Z"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_update_watchdog_publishes_without_more_pty_output() {
        let worker = crate::TerminalThread::new();
        let (_pty, _writer, reader) = spawn_shell(
            TEST_GEOMETRY,
            "printf '\\033[?2026hA'; exec cat",
            worker.wake.clone(),
        );
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, output) = crate::terminal_snapshot_buffer(&mut terminal);
        let output = Mutex::new(output);
        let (ready, snapshots) = mpsc::channel();
        worker
            .spawn_with_shutdown(
                "synchronized-watchdog-test".into(),
                Arc::new(Mutex::new(terminal)),
                reader,
                publisher,
                Box::new(move || {
                    let mut output = output.lock();
                    let _ = ready.send(output.read().clone());
                }),
                Box::new(|_| {}),
                Box::new(|_| {}),
                Box::new(|_| {}),
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_pending = false;
        loop {
            let snapshot = snapshots
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if snapshot.synchronized_update_active {
                saw_pending = true;
            } else if saw_pending {
                assert_eq!(snapshot.rows[0].cells[0], "A");
                break;
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn child_exit_drain_timeout_flushes_a_trailing_legacy_byte() {
        let worker = crate::TerminalThread::new();
        let (_pty, _writer, reader) = spawn_shell(
            TEST_GEOMETRY,
            "trap '' HUP; /bin/sleep 8 & printf 'before exit\\351'",
            worker.wake.clone(),
        );
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, mut output) = crate::terminal_snapshot_buffer(&mut terminal);
        let (done, drained) = mpsc::channel();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let tee = bytes.clone();
        worker.spawn_with_drain(
            "pty-drain-timeout-test".into(),
            Arc::new(Mutex::new(terminal)),
            reader,
            publisher,
            Box::new(|| {}),
            Box::new(move |chunk| tee.lock().extend_from_slice(chunk)),
            Box::new(|_| {}),
            Box::new(move |timed_out| done.send(timed_out).unwrap()),
        );
        assert!(drained.recv_timeout(Duration::from_secs(6)).unwrap());
        assert_eq!(*bytes.lock(), b"before exit\xe9");
        output.update();
        assert_eq!(output.read().rows[0].cells[11], "\u{e9}");
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_consumer_drains_finite_output_after_its_child_exits() {
        use std::sync::atomic::AtomicUsize;

        let worker = crate::TerminalThread::new();
        let (_pty, _writer, reader) = spawn_shell(
            TEST_GEOMETRY,
            "trap '' HUP; /usr/bin/head -c 524288 /dev/zero &",
            worker.wake.clone(),
        );
        let mut terminal = TestTerm::new_80x24().inner;
        let (publisher, _) = crate::terminal_snapshot_buffer(&mut terminal);
        let (done, drained) = mpsc::channel();
        let length = Arc::new(AtomicUsize::new(0));
        let tee = length.clone();
        let delay = AtomicBool::new(true);
        worker
            .spawn_with_shutdown(
                "pty-finite-drain-test".into(),
                Arc::new(Mutex::new(terminal)),
                reader,
                publisher,
                Box::new(|| {}),
                Box::new(move |bytes| {
                    if delay.swap(false, Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(2250));
                    }
                    tee.fetch_add(bytes.len(), Ordering::Relaxed);
                }),
                Box::new(|_| {}),
                Box::new(move |end| done.send(end).unwrap()),
            )
            .unwrap();
        assert_eq!(
            drained.recv_timeout(Duration::from_secs(10)).unwrap(),
            crate::TerminalOutputEnd::Pty(pty_pipe41::PtyOutputEnd::Eof)
        );
        assert_eq!(length.load(Ordering::Relaxed), 524288);
    }

    #[cfg(unix)]
    #[test]
    fn pty_eof_flushes_a_legacy_byte_without_interrupting_split_utf8() {
        let first_cell = |script: &str| {
            let worker = crate::TerminalThread::new();
            let (_pty, _writer, reader) = spawn_shell(
                PtyGeometry {
                    cols: 10,
                    rows: 4,
                    ..TEST_GEOMETRY
                },
                script,
                worker.wake.clone(),
            );
            let mut terminal = TestTerm::new(10, 4, 10, 16, 8).inner;
            let (publisher, mut output) = crate::terminal_snapshot_buffer(&mut terminal);
            let (done, drained) = mpsc::channel();
            worker
                .spawn_with_shutdown(
                    "pty-encoding-test".into(),
                    Arc::new(Mutex::new(terminal)),
                    reader,
                    publisher,
                    Box::new(|| {}),
                    Box::new(|_| {}),
                    Box::new(|_| {}),
                    Box::new(move |end| done.send(end).unwrap()),
                )
                .unwrap();
            assert_eq!(
                drained.recv_timeout(Duration::from_secs(5)).unwrap(),
                crate::TerminalOutputEnd::Pty(pty_pipe41::PtyOutputEnd::Eof)
            );
            output.update();
            output.read().rows[0].cells[0].clone()
        };

        let legacy = first_cell("printf '\\351\\n'");
        assert_ne!(legacy, " ");
        assert_eq!(first_cell("printf '\\351'"), legacy);
        assert_eq!(
            first_cell("printf '\\347'; sleep .05; printf '\\225\\214'"),
            "\u{754c}"
        );
    }
}
