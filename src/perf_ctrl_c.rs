#[cfg(not(feature = "testonly-perf-ctrl-c"))]
mod disabled {
    use crate::window_host::TabId;

    pub(crate) fn record_ctrl_c_write<T, E>(
        _tab_id: TabId,
        _start: Option<std::time::Instant>,
        write: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        write()
    }

    pub(crate) fn observe_pty_output(
        _tab_id: TabId,
        _bytes: &[u8],
    ) {
    }

    pub(crate) fn forget_tab(_tab_id: TabId) {}
}

#[cfg(not(feature = "testonly-perf-ctrl-c"))]
pub(crate) use disabled::*;
#[cfg(feature = "testonly-perf-ctrl-c")]
pub(crate) use enabled::*;

#[cfg(feature = "testonly-perf-ctrl-c")]
mod enabled {
    use std::collections::HashMap;
    use std::collections::VecDeque;
    use std::collections::hash_map::Entry;
    use std::sync::LazyLock;
    use std::time::Duration;
    use std::time::Instant;

    use parking_lot::Mutex;

    use crate::window_host::TabId;

    const CTRL_C: u8 = 0x03;
    const MAX_PENDING_HITS: usize = 256;
    const ECHO_TIMEOUT: Duration = Duration::from_millis(250);

    #[derive(Default)]
    struct TabCtrlCPerf {
        pending_hits: VecDeque<Instant>,
        previous_byte_was_caret: bool,
    }

    impl TabCtrlCPerf {
        fn expire_hits(
            &mut self,
            now: Instant,
        ) {
            self.pending_hits
                .retain(|start| now.saturating_duration_since(*start) < ECHO_TIMEOUT);
            if self.pending_hits.is_empty() {
                self.previous_byte_was_caret = false;
            }
        }

        fn take_observation(
            &mut self,
            now: Instant,
            markers: usize,
        ) -> Option<Duration> {
            self.expire_hits(now);
            if markers == 0 {
                return None;
            }
            // An echo carries no press identity. If more than one press or
            // marker could explain it, there is no usable latency sample.
            let observation = if markers == 1 && self.pending_hits.len() == 1 {
                self.pending_hits.pop_front()
            } else {
                None
            };
            self.pending_hits.clear();
            observation.map(|start| now.saturating_duration_since(start))
        }
    }

    static CTRL_C_HITS: LazyLock<Mutex<HashMap<TabId, TabCtrlCPerf>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) fn record_ctrl_c_write<T, E>(
        tab_id: TabId,
        start: Option<Instant>,
        write: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let Some(start) = start else {
            return write();
        };
        // The PTY can echo immediately after the write is enqueued.
        // Publish the hit before the output observer can acquire this lock.
        let mut tabs = CTRL_C_HITS.lock();
        let result = write()?;
        let tab = tabs.entry(tab_id).or_default();
        tab.expire_hits(Instant::now());
        if tab.pending_hits.len() == MAX_PENDING_HITS {
            tab.pending_hits.pop_front();
        }
        tab.pending_hits.push_back(start);
        Ok(result)
    }

    pub(crate) fn observe_pty_output(
        tab_id: TabId,
        bytes: &[u8],
    ) {
        let mut tabs = CTRL_C_HITS.lock();
        let Entry::Occupied(mut tab_entry) = tabs.entry(tab_id) else {
            return;
        };
        let tab = tab_entry.get_mut();
        let now = Instant::now();
        tab.expire_hits(now);
        if tab.pending_hits.is_empty() {
            tab_entry.remove();
            return;
        }
        let ctrl_c_count = ctrl_c_markers_in_output(tab, bytes);
        let observation = tab.take_observation(now, ctrl_c_count);
        if tab.pending_hits.is_empty() {
            tab_entry.remove();
        }
        drop(tabs);
        if let Some(elapsed) = observation {
            log::info!(
                target: "term41::perf",
                "perf ctrl-c: PTY echo observed after {} us ({:.3} ms)",
                elapsed.as_micros(),
                elapsed.as_secs_f64() * 1000.0,
            );
        }
    }

    pub(crate) fn forget_tab(tab_id: TabId) {
        CTRL_C_HITS.lock().remove(&tab_id);
    }

    fn ctrl_c_markers_in_output(
        tab: &mut TabCtrlCPerf,
        bytes: &[u8],
    ) -> usize {
        let mut count = 0;
        for &byte in bytes {
            if byte == CTRL_C {
                count += 1;
                tab.previous_byte_was_caret = false;
                continue;
            }

            if tab.previous_byte_was_caret && byte == b'C' {
                count += 1;
                tab.previous_byte_was_caret = false;
                continue;
            }

            tab.previous_byte_was_caret = byte == b'^';
        }
        count
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_accepted_writes_create_a_latency_sample() {
            let id = TabId(u64::MAX);
            let start = Instant::now();
            assert_eq!(
                record_ctrl_c_write(id, Some(start), || Err::<(), _>("queue full")),
                Err("queue full")
            );
            assert!(!CTRL_C_HITS.lock().contains_key(&id));
            record_ctrl_c_write(id, Some(start), || Ok::<_, ()>(())).unwrap();
            let tab = CTRL_C_HITS.lock().remove(&id).unwrap();
            assert_eq!(tab.pending_hits, [start]);
        }

        #[test]
        fn completed_expired_and_closed_tabs_leave_no_probe_state() {
            let id = TabId(u64::MAX - 2);
            let press = |start| record_ctrl_c_write(id, Some(start), || Ok::<_, ()>(())).unwrap();
            press(Instant::now());
            observe_pty_output(id, b"^C");
            assert!(!CTRL_C_HITS.lock().contains_key(&id));
            press(Instant::now() - ECHO_TIMEOUT);
            observe_pty_output(id, b"^");
            assert!(!CTRL_C_HITS.lock().contains_key(&id));
            press(Instant::now());
            observe_pty_output(id, b"C");
            assert!(CTRL_C_HITS.lock().contains_key(&id));
            forget_tab(id);
            assert!(!CTRL_C_HITS.lock().contains_key(&id));
        }

        #[test]
        fn matches_raw_etx() {
            let mut tab = TabCtrlCPerf::default();
            assert_eq!(ctrl_c_markers_in_output(&mut tab, b"\x03"), 1);
        }

        #[test]
        fn matches_cooked_echo_split_across_chunks() {
            let mut tab = TabCtrlCPerf::default();
            assert_eq!(ctrl_c_markers_in_output(&mut tab, b"before ^"), 0);
            assert_eq!(ctrl_c_markers_in_output(&mut tab, b"C after"), 1);
        }

        #[test]
        fn ignores_other_caret_sequences() {
            let mut tab = TabCtrlCPerf::default();
            assert_eq!(ctrl_c_markers_in_output(&mut tab, b"^X"), 0);
            assert_eq!(ctrl_c_markers_in_output(&mut tab, b"C"), 0);
        }

        #[test]
        fn an_unanswered_press_does_not_skew_the_next_echo_observation() {
            let now = Instant::now();
            let fresh = now - Duration::from_millis(2);
            let mut tab = TabCtrlCPerf::default();
            tab.pending_hits.extend([now - ECHO_TIMEOUT, fresh]);
            let markers = ctrl_c_markers_in_output(&mut tab, b"press-2:\x03");
            assert_eq!(tab.take_observation(now, markers), Some(now - fresh));

            tab.pending_hits
                .extend([now - Duration::from_millis(4), fresh]);
            let markers = ctrl_c_markers_in_output(&mut tab, b"press-4:\x03");
            assert_eq!(tab.take_observation(now, markers), None);
        }

        #[cfg(unix)]
        #[test]
        fn a_controlled_pty_responder_can_skip_a_press() {
            use terminal41::test_support::TestTerm;

            use crate::window_host::read_pty_until;
            use crate::window_host::test_pty;

            let id = TabId(u64::MAX - 1);
            let (mut endpoint, _pty, mut reader) = test_pty(
                id,
                TestTerm::new_80x24().inner,
                "stty raw -echo; printf ready; dd bs=1 count=1 >/dev/null 2>&1; dd bs=1 count=1 \
                 >/dev/null 2>&1; printf 'press-2:\\003'",
            );
            let wait = Duration::from_secs(5);
            assert_eq!(read_pty_until(&mut reader, b"ready", wait), b"ready");
            let unanswered = Instant::now() - ECHO_TIMEOUT;
            record_ctrl_c_write(id, Some(unanswered), || endpoint.writer.write(b"\x03")).unwrap();
            let next = Instant::now();
            record_ctrl_c_write(id, Some(next), || endpoint.writer.write(b"\x03")).unwrap();
            assert_eq!(CTRL_C_HITS.lock()[&id].pending_hits, [next]);
            let reply = read_pty_until(&mut reader, b"press-2:\x03", wait);
            assert_eq!(reply, b"press-2:\x03");
            observe_pty_output(id, &reply);
            assert!(!CTRL_C_HITS.lock().contains_key(&id));
        }
    }
}
