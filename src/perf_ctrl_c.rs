#[cfg(not(feature = "testonly-perf-ctrl-c"))]
mod disabled {
    use crate::window_host::ViewId;

    pub(crate) fn record_ctrl_c_write<T, E>(
        _tab_id: ViewId,
        _start: Option<std::time::Instant>,
        write: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        write()
    }

    pub(crate) fn record_ctrl_c_hit(
        _tab_id: ViewId,
        _start: std::time::Instant,
    ) {
    }

    pub(crate) fn observe_pty_output(
        _tab_id: ViewId,
        _bytes: &[u8],
    ) {
    }

    pub(crate) fn forget_tab(_tab_id: ViewId) {}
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
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use std::time::Instant;

    use parking_lot::Mutex;

    use crate::window_host::ViewId;

    const CTRL_C: u8 = 0x03;
    const MAX_PENDING_HITS: usize = 256;
    const ECHO_TIMEOUT: Duration = Duration::from_millis(250);

    #[derive(Default)]
    struct TabCtrlCPerf {
        pending_hits: VecDeque<Instant>,
        latest_ambiguous_hit: Option<Instant>,
        caret_at: Option<Instant>,
    }

    impl TabCtrlCPerf {
        fn expire_hits(
            &mut self,
            now: Instant,
        ) {
            self.pending_hits
                .retain(|start| now.saturating_duration_since(*start) < ECHO_TIMEOUT);
            if self
                .latest_ambiguous_hit
                .is_some_and(|start| now.saturating_duration_since(start) >= ECHO_TIMEOUT)
            {
                self.latest_ambiguous_hit = None;
            }
            if self.pending_hits.is_empty() {
                self.caret_at = None;
                self.latest_ambiguous_hit = None;
            }
        }

        fn take_observation(
            &mut self,
            now: Instant,
            bytes: &[u8],
        ) -> Option<Duration> {
            self.expire_hits(now);
            if self.pending_hits.is_empty() {
                return None;
            }
            let markers = ctrl_c_markers_in_output(self, now, bytes);
            if markers == 0 {
                return None;
            }
            // An echo carries no press identity. If more than one press or
            // marker could explain it, there is no usable latency sample.
            if markers == 1 && self.pending_hits.len() == 1 && self.latest_ambiguous_hit.is_none() {
                return self
                    .pending_hits
                    .pop_front()
                    .map(|start| now.saturating_duration_since(start));
            }
            // Drain only the observed markers. Keep the newest timestamps as
            // the latest possible expiry for echoes whose identity is unknown.
            let drained = markers.min(self.pending_hits.len());
            self.pending_hits.drain(..drained);
            self.latest_ambiguous_hit = self.pending_hits.iter().copied().max();
            None
        }
    }

    #[derive(Default)]
    struct CtrlCPerf {
        tabs: HashMap<ViewId, TabCtrlCPerf>,
        // Removing a hit can leave an earlier deadline. A stale deadline only
        // triggers an extra sweep, and active output avoids sweeping each tab.
        next_expiry: Option<Instant>,
    }

    impl CtrlCPerf {
        fn expire_tabs(
            &mut self,
            now: Instant,
        ) -> usize {
            if self.next_expiry.take_if(|at| *at <= now).is_none() {
                return 0;
            }

            let before = self.tabs.len();
            self.tabs.retain(|_, tab| {
                tab.expire_hits(now);
                !tab.pending_hits.is_empty()
            });
            self.next_expiry = self
                .tabs
                .values()
                .flat_map(|tab| &tab.pending_hits)
                .min()
                .map(|start| *start + ECHO_TIMEOUT);
            before - self.tabs.len()
        }
    }

    static ACTIVE_TABS: AtomicUsize = AtomicUsize::new(0);
    static CTRL_C_HITS: LazyLock<Mutex<CtrlCPerf>> =
        LazyLock::new(|| Mutex::new(CtrlCPerf::default()));

    pub(crate) fn record_ctrl_c_write<T, E>(
        tab_id: ViewId,
        start: Option<Instant>,
        write: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let Some(start) = start else {
            return write();
        };
        let mut perf = CTRL_C_HITS.lock();
        let entry = perf.tabs.entry(tab_id);
        let new_tab = matches!(entry, Entry::Vacant(_));
        if new_tab {
            // A PTY echo can reach the reader as soon as the write is queued.
            // Enable the observer before writing so it waits for this lock.
            ACTIVE_TABS.fetch_add(1, Ordering::Relaxed);
        }
        let result = match write() {
            Ok(result) => result,
            Err(error) => {
                if new_tab {
                    ACTIVE_TABS.fetch_sub(1, Ordering::Relaxed);
                }
                return Err(error);
            }
        };
        let tab = entry.or_default();
        tab.expire_hits(Instant::now());
        if tab.pending_hits.len() == MAX_PENDING_HITS {
            tab.pending_hits.pop_front();
        }
        tab.pending_hits.push_back(start);
        let expires = start + ECHO_TIMEOUT;
        perf.next_expiry = Some(perf.next_expiry.map_or(expires, |at| at.min(expires)));
        Ok(result)
    }

    /// Record an accepted Ctrl+C write directly from the tab's terminal worker
    /// before that worker reads any subsequent PTY echo.
    pub(crate) fn record_ctrl_c_hit(
        tab_id: ViewId,
        start: Instant,
    ) {
        let mut perf = CTRL_C_HITS.lock();
        let entry = perf.tabs.entry(tab_id);
        if matches!(entry, Entry::Vacant(_)) {
            ACTIVE_TABS.fetch_add(1, Ordering::Relaxed);
        }
        let tab = entry.or_default();
        tab.expire_hits(Instant::now());
        if tab.pending_hits.len() == MAX_PENDING_HITS {
            tab.pending_hits.pop_front();
        }
        tab.pending_hits.push_back(start);
        let expires = start + ECHO_TIMEOUT;
        perf.next_expiry = Some(perf.next_expiry.map_or(expires, |at| at.min(expires)));
    }

    pub(crate) fn observe_pty_output(
        tab_id: ViewId,
        bytes: &[u8],
    ) {
        if ACTIVE_TABS.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut perf = CTRL_C_HITS.lock();
        let now = Instant::now();
        let expired = perf.expire_tabs(now);
        if expired != 0 {
            ACTIVE_TABS.fetch_sub(expired, Ordering::Relaxed);
        }
        let Entry::Occupied(mut tab_entry) = perf.tabs.entry(tab_id) else {
            return;
        };
        let tab = tab_entry.get_mut();
        let observation = tab.take_observation(now, bytes);
        if tab.pending_hits.is_empty() {
            tab_entry.remove();
            ACTIVE_TABS.fetch_sub(1, Ordering::Relaxed);
        }
        drop(perf);
        if let Some(elapsed) = observation {
            log::info!(
                target: "term41::perf",
                "perf ctrl-c: PTY echo observed after {} us ({:.3} ms)",
                elapsed.as_micros(),
                elapsed.as_secs_f64() * 1000.0,
            );
        }
    }

    pub(crate) fn forget_tab(tab_id: ViewId) {
        let mut perf = CTRL_C_HITS.lock();
        if perf.tabs.remove(&tab_id).is_some() {
            ACTIVE_TABS.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn ctrl_c_markers_in_output(
        tab: &mut TabCtrlCPerf,
        now: Instant,
        bytes: &[u8],
    ) -> usize {
        let mut count = 0;
        for &byte in bytes {
            // A split cooked echo cannot come from a press after its caret.
            let cooked_echo = byte == b'C'
                && tab.caret_at.is_some_and(|caret_at| {
                    tab.pending_hits.iter().any(|&start| start <= caret_at)
                });
            if byte == CTRL_C || cooked_echo {
                count += 1;
            }
            tab.caret_at = (byte == b'^').then_some(now);
        }
        count
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_accepted_writes_create_a_latency_sample() {
            let id = ViewId(u64::MAX);
            let start = Instant::now();
            assert_eq!(
                record_ctrl_c_write(id, Some(start), || Err::<(), _>("queue full")),
                Err("queue full")
            );
            assert!(!CTRL_C_HITS.lock().tabs.contains_key(&id));
            record_ctrl_c_write(id, Some(start), || Ok::<_, ()>(())).unwrap();
            assert_eq!(CTRL_C_HITS.lock().tabs[&id].pending_hits, [start]);
            forget_tab(id);
        }

        #[test]
        fn completed_expired_and_closed_tabs_leave_no_probe_state() {
            let id = ViewId(u64::MAX - 2);
            let press = |start| record_ctrl_c_write(id, Some(start), || Ok::<_, ()>(())).unwrap();
            press(Instant::now());
            observe_pty_output(id, b"^C");
            assert!(!CTRL_C_HITS.lock().tabs.contains_key(&id));
            press(Instant::now() - ECHO_TIMEOUT);
            observe_pty_output(id, b"^");
            assert!(!CTRL_C_HITS.lock().tabs.contains_key(&id));
            press(Instant::now());
            observe_pty_output(id, b"C");
            assert!(CTRL_C_HITS.lock().tabs.contains_key(&id));
            forget_tab(id);
            assert!(!CTRL_C_HITS.lock().tabs.contains_key(&id));
        }

        #[test]
        fn output_from_another_tab_expires_a_silent_tabs_observation() {
            let silent = ViewId(u64::MAX - 4);
            let other = ViewId(u64::MAX - 5);
            let expired = Instant::now() - ECHO_TIMEOUT;
            record_ctrl_c_write(silent, Some(expired), || Ok::<_, ()>(())).unwrap();

            observe_pty_output(other, b"unrelated output");

            assert!(!CTRL_C_HITS.lock().tabs.contains_key(&silent));
        }

        #[test]
        fn matches_raw_etx() {
            let now = Instant::now();
            let mut tab = TabCtrlCPerf::default();
            tab.pending_hits.push_back(now);
            assert_eq!(tab.take_observation(now, b"\x03"), Some(Duration::ZERO));
        }

        #[test]
        fn matches_cooked_echo_split_across_chunks() {
            let now = Instant::now();
            let mut tab = TabCtrlCPerf::default();
            tab.pending_hits.push_back(now);
            assert_eq!(tab.take_observation(now, b"before ^"), None);
            assert_eq!(tab.take_observation(now, b"C after"), Some(Duration::ZERO));
        }

        #[test]
        fn ignores_other_caret_sequences() {
            let now = Instant::now();
            let mut tab = TabCtrlCPerf::default();
            tab.pending_hits.push_back(now);
            assert_eq!(tab.take_observation(now, b"^X"), None);
            assert_eq!(tab.take_observation(now, b"C"), None);
        }

        #[test]
        fn a_split_echo_cannot_match_a_press_after_the_caret() {
            let first = Instant::now();
            let second = first + Duration::from_millis(200);
            let now = first + ECHO_TIMEOUT;
            let mut tab = TabCtrlCPerf::default();
            tab.pending_hits.push_back(first);
            assert_eq!(
                tab.take_observation(first + Duration::from_millis(100), b"^"),
                None
            );
            tab.pending_hits.push_back(second);
            assert_eq!(tab.take_observation(now, b"C"), None);
            assert_eq!(tab.take_observation(now, b"^C"), Some(now - second));
        }

        #[test]
        fn an_unanswered_press_does_not_skew_the_next_echo_observation() {
            let now = Instant::now();
            let fresh = now - Duration::from_millis(2);
            let mut tab = TabCtrlCPerf::default();
            tab.pending_hits.extend([now - ECHO_TIMEOUT, fresh]);
            assert_eq!(
                tab.take_observation(now, b"press-2:\x03"),
                Some(now - fresh)
            );

            tab.pending_hits
                .extend([now - Duration::from_millis(4), fresh]);
            assert_eq!(tab.take_observation(now, b"press-4:\x03"), None);
        }

        #[test]
        fn overlapping_presses_remain_ambiguous_until_their_echoes_drain() {
            let first = Instant::now();
            let second = first + Duration::from_millis(1);
            let third = second + Duration::from_millis(1);
            let mut tab = TabCtrlCPerf::default();
            tab.pending_hits.extend([first, second]);
            assert_eq!(tab.take_observation(second, b"^C"), None);

            tab.pending_hits.push_back(third);
            assert_eq!(tab.take_observation(third, b"^C"), None);
            assert_eq!(tab.take_observation(third, b"\x03"), None);

            let next = third + Duration::from_millis(1);
            tab.pending_hits.push_back(next);
            assert_eq!(tab.take_observation(next, b"^C"), Some(Duration::ZERO));
        }

        #[test]
        fn expired_ambiguous_presses_do_not_hide_a_fresh_echo() {
            let first = Instant::now();
            let second = first + Duration::from_millis(1);
            let fresh = second + ECHO_TIMEOUT - Duration::from_millis(1);
            let mut tab = TabCtrlCPerf::default();
            tab.pending_hits.extend([first, second]);
            assert_eq!(tab.take_observation(second, b"^C"), None);

            tab.pending_hits.push_back(fresh);
            assert_eq!(
                tab.take_observation(second + ECHO_TIMEOUT, b"^C"),
                Some(Duration::from_millis(1))
            );
        }

        #[cfg(unix)]
        #[test]
        fn a_controlled_pty_responder_can_skip_a_press() {
            use terminal41::test_support::TestTerm;

            use crate::window_host::read_pty_until;
            use crate::window_host::test_pty;

            let id = ViewId(u64::MAX - 1);
            let (mut endpoint, mut reader) = test_pty(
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
            assert_eq!(CTRL_C_HITS.lock().tabs[&id].pending_hits, [next]);
            let reply = read_pty_until(&mut reader, b"press-2:\x03", wait);
            assert_eq!(reply, b"press-2:\x03");
            observe_pty_output(id, &reply);
            assert!(!CTRL_C_HITS.lock().tabs.contains_key(&id));
        }
    }
}
