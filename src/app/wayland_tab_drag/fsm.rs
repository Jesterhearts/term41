//! Pure Wayland tab-drag state machine, independent of `wayland_client`.
//!
//! Multi-seat workflows are intentionally unsupported: the adapter binds a
//! single Wayland seat and forwards its events into `DragFsm`.

use std::time::Duration;
use std::time::Instant;

use winit::window::WindowId;

use super::super::WindowAddress;
use super::CompletedDrag;
use crate::window_host::TabId;

pub(super) const DRAG_DISPATCH_INTERVAL: Duration = Duration::from_millis(16);
pub(super) const DROP_TRANSFER_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DragPhase {
    // start_drag was sent; waiting for the compositor to confirm the grab.
    Starting,
    // The compositor owns the drag grab.
    Grabbed,
    // Pointer focus returned to a term41 surface before Cancelled arrived.
    PointerReentered,
    // The compositor confirmed a drop via DndDropPerformed.
    AwaitingTransfer { deadline: Instant },
}

impl DragPhase {
    fn mark_grabbed(&mut self) {
        if *self == Self::Starting {
            *self = Self::Grabbed;
        }
    }

    fn mark_pointer_reentered(&mut self) {
        if *self == Self::Grabbed {
            *self = Self::PointerReentered;
        }
    }

    fn confirm_drop(
        &mut self,
        deadline: Instant,
    ) {
        if !matches!(self, Self::AwaitingTransfer { .. }) {
            *self = Self::AwaitingTransfer { deadline };
        }
    }

    fn owns_input(self) -> bool {
        !matches!(self, Self::AwaitingTransfer { .. })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SyncTurn {
    // Wait for a wl_display.sync barrier so compositor events written alongside
    // Cancelled (pointer re-entry, seat loss, Escape) have been read into the
    // client queues even if winit first drains an older queued callback.
    AwaitingSync { id: u64, deadline: Instant },
    // After wl_callback.done arrives, wait one winit event-loop turn so winit
    // dispatches any Escape already queued on its own queue.
    DrainWinitTurn,
    Ready,
}

enum PendingCancelAction {
    // Commit as a new window once the sync barrier and winit drain finish.
    Detach(CompletedDrag),
    // Already aborted (over our window or pointer re-entered before sync);
    // only consume a matching Escape until the sync barrier and winit drain
    // finish.
    ConsumeEscapeOnly { window: WindowId },
    // Sync finished and a fresh mouse press released Escape ownership; commit
    // in about_to_wait after Wayland registry hotplug runs.
    DetachWithoutEscape(CompletedDrag),
}

struct PendingCancel {
    action: PendingCancelAction,
    turn: SyncTurn,
}

impl PendingCancel {
    fn window(&self) -> WindowId {
        match &self.action {
            PendingCancelAction::Detach(drop) | PendingCancelAction::DetachWithoutEscape(drop) => {
                drop.source.id
            }
            PendingCancelAction::ConsumeEscapeOnly { window } => *window,
        }
    }

    fn owns_escape_for(
        &self,
        id: WindowId,
    ) -> bool {
        match &self.action {
            PendingCancelAction::Detach(drop) => drop.source.id == id,
            PendingCancelAction::ConsumeEscapeOnly { window } => *window == id,
            PendingCancelAction::DetachWithoutEscape(_) => false,
        }
    }

    fn is_pending_drop(&self) -> bool {
        matches!(
            self.action,
            PendingCancelAction::Detach(_) | PendingCancelAction::DetachWithoutEscape(_)
        )
    }

    fn matches_source(
        &self,
        address: WindowAddress,
    ) -> bool {
        match &self.action {
            PendingCancelAction::Detach(drop) | PendingCancelAction::DetachWithoutEscape(drop) => {
                drop.source == address
            }
            PendingCancelAction::ConsumeEscapeOnly { window } => *window == address.id,
        }
    }
}

struct ActiveDragFsm {
    source: WindowAddress,
    tab: TabId,
    phase: DragPhase,
}

pub(super) enum DragEvent {
    PointerEnter,
    PointerLeave,
    LeftButtonReleased,
    LocalOfferEnter,
    LocalDrop {
        target: Option<(usize, (f64, f64))>,
    },
    SourceTargetAccepted,
    SourceActionSelected,
    SourceDropPerformed {
        now: Instant,
    },
    SourceFinished,
    SourceCancelled {
        hovering_local_offer: bool,
        now: Instant,
    },
    SyncDone {
        id: u64,
        now: Instant,
    },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DragEffects {
    pub(super) destroy_active: bool,
    pub(super) request_sync: Option<u64>,
}

#[derive(Default)]
pub(super) struct DragFsm {
    active: Option<ActiveDragFsm>,
    completed: Option<CompletedDrag>,
    pending_cancel: Option<PendingCancel>,
    next_sync_id: u64,
}

impl DragFsm {
    pub(super) fn begin(
        &mut self,
        source: WindowAddress,
        tab: TabId,
    ) {
        self.pending_cancel = None;
        self.active = Some(ActiveDragFsm {
            source,
            tab,
            phase: DragPhase::Starting,
        });
    }

    pub(super) fn is_active(&self) -> bool {
        self.active.is_some() || self.pending_cancel.is_some()
    }

    pub(super) fn active_tab(&self) -> Option<TabId> {
        self.active.as_ref().map(|drag| drag.tab)
    }

    pub(super) fn has_active(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn has_pending_drop(&self) -> bool {
        self.pending_cancel
            .as_ref()
            .is_some_and(PendingCancel::is_pending_drop)
    }

    pub(super) fn has_active_or_pending_drop(&self) -> bool {
        self.active.is_some() || self.has_pending_drop()
    }

    pub(super) fn owns_input(
        &self,
        id: WindowId,
    ) -> bool {
        self.active
            .as_ref()
            .is_some_and(|drag| drag.source.id == id && drag.phase.owns_input())
    }

    pub(super) fn owns_escape(
        &self,
        id: WindowId,
    ) -> bool {
        self.owns_input(id)
            || self
                .pending_cancel
                .as_ref()
                .is_some_and(|pending| pending.owns_escape_for(id))
    }

    pub(super) fn consume_pending_cancel_escape(
        &mut self,
        id: WindowId,
    ) -> bool {
        if self
            .pending_cancel
            .as_ref()
            .is_some_and(|pending| pending.owns_escape_for(id))
        {
            self.pending_cancel = None;
            true
        } else {
            false
        }
    }

    pub(super) fn release_pending_escape_on_mouse_press(
        &mut self,
        id: WindowId,
    ) {
        let Some(pending) = self.pending_cancel.take() else {
            return;
        };
        if pending.window() != id {
            self.pending_cancel = Some(pending);
            return;
        }
        match (pending.action, pending.turn) {
            (PendingCancelAction::ConsumeEscapeOnly { .. }, _) => {}
            (PendingCancelAction::Detach(drop), SyncTurn::DrainWinitTurn | SyncTurn::Ready) => {
                // Keep the drop queued until about_to_wait runs registry
                // hotplug, while immediately releasing Escape ownership for
                // the new interaction.
                self.pending_cancel = Some(PendingCancel {
                    action: PendingCancelAction::DetachWithoutEscape(drop),
                    turn: SyncTurn::Ready,
                });
            }
            (action, turn) => {
                self.pending_cancel = Some(PendingCancel { action, turn });
            }
        }
    }

    pub(super) fn dispatch_deadline(
        &self,
        now: Instant,
    ) -> Option<Instant> {
        let active = self.active.as_ref().map(|drag| {
            let next_poll = now + DRAG_DISPATCH_INTERVAL;
            match drag.phase {
                DragPhase::AwaitingTransfer { deadline } => next_poll.min(deadline),
                DragPhase::Starting | DragPhase::Grabbed | DragPhase::PointerReentered => next_poll,
            }
        });
        let pending = self
            .pending_cancel
            .as_ref()
            .map(|pending| match pending.turn {
                SyncTurn::AwaitingSync { deadline, .. } => {
                    (now + DRAG_DISPATCH_INTERVAL).min(deadline)
                }
                SyncTurn::DrainWinitTurn | SyncTurn::Ready => now,
            });
        active.into_iter().chain(pending).min()
    }

    pub(super) fn finish_dispatch(
        &mut self,
        now: Instant,
    ) -> (Option<CompletedDrag>, DragEffects) {
        let mut effects = DragEffects::default();
        if matches!(
            self.active.as_ref().map(|drag| drag.phase),
            Some(DragPhase::AwaitingTransfer { deadline }) if now >= deadline
        ) {
            // With no completion, leave the tab in its source window.
            self.active = None;
            effects.destroy_active = true;
        }
        if self.pending_cancel.as_ref().is_some_and(|pending| {
            matches!(
                pending.turn,
                SyncTurn::AwaitingSync { deadline, .. } if now >= deadline
            )
        }) {
            self.pending_cancel = None;
        }
        (self.completed.take(), effects)
    }

    pub(super) fn advance_pending_cancel(&mut self) -> Option<CompletedDrag> {
        let mut pending = self.pending_cancel.take()?;
        match pending.turn {
            SyncTurn::AwaitingSync { .. } => {
                self.pending_cancel = Some(pending);
                None
            }
            SyncTurn::DrainWinitTurn => {
                pending.turn = SyncTurn::Ready;
                self.pending_cancel = Some(pending);
                None
            }
            SyncTurn::Ready => match pending.action {
                PendingCancelAction::Detach(drop)
                | PendingCancelAction::DetachWithoutEscape(drop) => Some(drop),
                PendingCancelAction::ConsumeEscapeOnly { .. } => None,
            },
        }
    }

    pub(super) fn cancel_active(&mut self) -> DragEffects {
        let destroy_active = self.active.take().is_some();
        DragEffects {
            destroy_active,
            request_sync: None,
        }
    }

    pub(super) fn cancel_all(&mut self) -> DragEffects {
        self.pending_cancel = None;
        self.cancel_active()
    }

    pub(super) fn cancel_from(
        &mut self,
        address: WindowAddress,
    ) -> (bool, DragEffects) {
        let mut cancelled = false;
        let mut effects = DragEffects::default();
        if self
            .active
            .as_ref()
            .is_some_and(|drag| drag.source == address)
        {
            self.active = None;
            effects.destroy_active = true;
            cancelled = true;
        }
        if self
            .pending_cancel
            .as_ref()
            .is_some_and(|pending| pending.matches_source(address))
        {
            self.pending_cancel = None;
            cancelled = true;
        }
        (cancelled, effects)
    }

    /// Cancels any active drag or pending drop when the seat or pointer is
    /// lost. Returns whether an active drag or pending drop was cancelled.
    pub(super) fn cancel_on_seat_loss(&mut self) -> (bool, DragEffects) {
        let mut cancelled = false;
        let mut effects = DragEffects::default();
        if self.active.take().is_some() {
            effects.destroy_active = true;
            cancelled = true;
        }
        if self
            .pending_cancel
            .take()
            .is_some_and(|pending| pending.is_pending_drop())
        {
            cancelled = true;
        }
        (cancelled, effects)
    }

    pub(super) fn handle_event(
        &mut self,
        event: DragEvent,
    ) -> DragEffects {
        match event {
            DragEvent::PointerEnter => {
                if let Some(drag) = self.active.as_mut() {
                    drag.phase.mark_pointer_reentered();
                }
                self.abort_awaiting_sync();
                DragEffects::default()
            }
            DragEvent::PointerLeave => {
                if let Some(drag) = self.active.as_mut() {
                    drag.phase.mark_grabbed();
                }
                DragEffects::default()
            }
            DragEvent::LeftButtonReleased => {
                self.abort_awaiting_sync();
                // If start_drag was ignored, the original pointer grab still
                // delivers its release and there may be no data-source event.
                if self
                    .active
                    .as_ref()
                    .is_some_and(|drag| drag.phase.owns_input())
                {
                    return self.cancel_active();
                }
                DragEffects::default()
            }
            DragEvent::LocalOfferEnter => {
                if let Some(drag) = self.active.as_mut() {
                    drag.phase.mark_grabbed();
                }
                DragEffects::default()
            }
            DragEvent::LocalDrop { target } => self.complete(target),
            DragEvent::SourceTargetAccepted | DragEvent::SourceActionSelected => {
                if let Some(drag) = self.active.as_mut() {
                    drag.phase.mark_grabbed();
                }
                DragEffects::default()
            }
            DragEvent::SourceDropPerformed { now } => {
                if let Some(drag) = self.active.as_mut() {
                    drag.phase.confirm_drop(now + DROP_TRANSFER_TIMEOUT);
                }
                DragEffects::default()
            }
            DragEvent::SourceFinished => self.complete(None),
            DragEvent::SourceCancelled {
                hovering_local_offer,
                now,
            } => self.compositor_cancelled(hovering_local_offer, now),
            DragEvent::SyncDone { id, now } => {
                if let Some(pending) = self.pending_cancel.as_mut()
                    && let SyncTurn::AwaitingSync {
                        id: expected,
                        deadline,
                    } = pending.turn
                    && expected == id
                {
                    if now >= deadline {
                        self.pending_cancel = None;
                    } else {
                        pending.turn = SyncTurn::DrainWinitTurn;
                    }
                }
                DragEffects::default()
            }
        }
    }

    fn abort_awaiting_sync(&mut self) {
        let Some(pending) = self.pending_cancel.as_mut() else {
            return;
        };
        if !matches!(pending.turn, SyncTurn::AwaitingSync { .. }) {
            return;
        }
        let window = pending.window();
        pending.action = PendingCancelAction::ConsumeEscapeOnly { window };
    }

    fn complete(
        &mut self,
        target: Option<(usize, (f64, f64))>,
    ) -> DragEffects {
        let Some(drag) = self.active.take() else {
            return DragEffects::default();
        };
        self.completed = Some(CompletedDrag {
            source: drag.source,
            tab: drag.tab,
            target,
        });
        DragEffects {
            destroy_active: true,
            request_sync: None,
        }
    }

    fn start_pending_cancel(
        &mut self,
        action: PendingCancelAction,
        now: Instant,
    ) -> u64 {
        self.next_sync_id += 1;
        let id = self.next_sync_id;
        self.pending_cancel = Some(PendingCancel {
            action,
            turn: SyncTurn::AwaitingSync {
                id,
                deadline: now + DROP_TRANSFER_TIMEOUT,
            },
        });
        id
    }

    fn compositor_cancelled(
        &mut self,
        hovering_local_offer: bool,
        now: Instant,
    ) -> DragEffects {
        let Some(drag) = self.active.take() else {
            return DragEffects::default();
        };
        let window = drag.source.id;
        match drag.phase {
            DragPhase::AwaitingTransfer { .. } => {
                self.completed = Some(CompletedDrag {
                    source: drag.source,
                    tab: drag.tab,
                    target: None,
                });
                DragEffects {
                    destroy_active: true,
                    request_sync: None,
                }
            }
            DragPhase::Starting | DragPhase::PointerReentered => {
                let id = self
                    .start_pending_cancel(PendingCancelAction::ConsumeEscapeOnly { window }, now);
                DragEffects {
                    destroy_active: true,
                    request_sync: Some(id),
                }
            }
            DragPhase::Grabbed if hovering_local_offer => {
                let id = self
                    .start_pending_cancel(PendingCancelAction::ConsumeEscapeOnly { window }, now);
                DragEffects {
                    destroy_active: true,
                    request_sync: Some(id),
                }
            }
            DragPhase::Grabbed => {
                // Compositors end drops outside accepting surfaces with
                // Cancelled, often without DndDropPerformed. Wait for a
                // wl_display.sync barrier and one winit input turn so Escape,
                // pointer re-entry on our window, or seat removal written
                // alongside cancellation can still abort it.
                let id = self.start_pending_cancel(
                    PendingCancelAction::Detach(CompletedDrag {
                        source: drag.source,
                        tab: drag.tab,
                        target: None,
                    }),
                    now,
                );
                DragEffects {
                    destroy_active: true,
                    request_sync: Some(id),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> WindowAddress {
        WindowAddress {
            id: WindowId::dummy(),
            generation: 0,
        }
    }

    fn begin_in_phase(
        fsm: &mut DragFsm,
        phase: DragPhase,
    ) {
        fsm.begin(source(), TabId(1));
        fsm.active.as_mut().unwrap().phase = phase;
    }

    fn settle_sync(
        fsm: &mut DragFsm,
        sync_id: Option<u64>,
        now: Instant,
    ) -> Option<CompletedDrag> {
        if let Some(id) = sync_id {
            fsm.handle_event(DragEvent::SyncDone { id, now });
        }
        fsm.advance_pending_cancel()
            .or_else(|| fsm.advance_pending_cancel())
    }

    #[test]
    fn releases_input_on_drop_performed_and_handles_completion_and_timeout() {
        let now = Instant::now();
        let src = source();

        for cancel_before_release in [false, true] {
            let mut fsm = DragFsm::default();
            fsm.begin(src, TabId(1));
            assert!(fsm.owns_input(src.id));
            if cancel_before_release {
                fsm.handle_event(DragEvent::SourceCancelled {
                    hovering_local_offer: false,
                    now,
                });
            }
            fsm.handle_event(DragEvent::LeftButtonReleased);
            if !cancel_before_release {
                fsm.handle_event(DragEvent::SourceCancelled {
                    hovering_local_offer: false,
                    now,
                });
            }
            assert!(!fsm.has_active());
            assert!(fsm.finish_dispatch(now).0.is_none());
        }

        for completion in [
            Some(DragEvent::SourceCancelled {
                hovering_local_offer: true,
                now,
            }),
            Some(DragEvent::SourceFinished),
            None,
        ] {
            let mut fsm = DragFsm::default();
            fsm.begin(src, TabId(1));
            assert!(fsm.owns_input(src.id));
            fsm.handle_event(DragEvent::SourceDropPerformed { now });
            assert!(!fsm.owns_input(src.id));
            fsm.handle_event(DragEvent::LeftButtonReleased);

            let deadline = now + DROP_TRANSFER_TIMEOUT;
            let just_before = deadline - DRAG_DISPATCH_INTERVAL / 2;
            assert_eq!(fsm.dispatch_deadline(just_before), Some(deadline));
            assert!(fsm.finish_dispatch(just_before).0.is_none());
            assert!(fsm.has_active());

            if let Some(event) = completion {
                let effects = fsm.handle_event(event);
                assert!(effects.destroy_active);
                let (completed, _) = fsm.finish_dispatch(now);
                assert!(
                    completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none())
                );
            } else {
                let (completed, effects) = fsm.finish_dispatch(deadline);
                assert!(completed.is_none());
                assert!(effects.destroy_active);
                fsm.handle_event(DragEvent::SourceFinished);
                assert!(fsm.finish_dispatch(deadline).0.is_none());
            }
            assert!(!fsm.owns_input(src.id));
            assert_eq!(fsm.dispatch_deadline(deadline), None);
        }
    }

    #[test]
    fn drop_outside_windows_detaches_only_after_grab_confirmation() {
        let now = Instant::now();
        let src = source();

        // Unstarted drag cancelled immediately does not detach.
        let mut fsm = DragFsm::default();
        fsm.begin(src, TabId(1));
        let effects = fsm.handle_event(DragEvent::SourceCancelled {
            hovering_local_offer: false,
            now,
        });
        assert!(settle_sync(&mut fsm, effects.request_sync, now).is_none());

        // Each grab-confirming event allows Cancelled outside windows to
        // detach.
        for grab_event in [
            DragEvent::PointerLeave,
            DragEvent::LocalOfferEnter,
            DragEvent::SourceTargetAccepted,
            DragEvent::SourceActionSelected,
        ] {
            let mut fsm = DragFsm::default();
            fsm.begin(src, TabId(1));
            fsm.handle_event(grab_event);
            let effects = fsm.handle_event(DragEvent::SourceCancelled {
                hovering_local_offer: false,
                now,
            });
            assert!(effects.destroy_active);
            let completed = settle_sync(&mut fsm, effects.request_sync, now);
            assert!(completed.is_some_and(|drop| {
                drop.source == src && drop.tab == TabId(1) && drop.target.is_none()
            }));
            assert_eq!(fsm.dispatch_deadline(now), None);
        }
    }

    #[test]
    fn cancellation_over_local_window_aborts_while_local_drop_completes() {
        let now = Instant::now();

        // Cancelled while hovering local offer aborts without detaching.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        let effects = fsm.handle_event(DragEvent::SourceCancelled {
            hovering_local_offer: true,
            now,
        });
        assert!(settle_sync(&mut fsm, effects.request_sync, now).is_none());

        // Cancelled followed immediately by pointer re-entry aborts.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        let effects = fsm.handle_event(DragEvent::SourceCancelled {
            hovering_local_offer: false,
            now,
        });
        fsm.handle_event(DragEvent::PointerEnter);
        assert!(settle_sync(&mut fsm, effects.request_sync, now).is_none());

        // A real local drop completes even if pointer re-entry follows.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        fsm.handle_event(DragEvent::LocalDrop {
            target: Some((42, (12.0, 24.0))),
        });
        fsm.handle_event(DragEvent::PointerEnter);
        let (completed, _) = fsm.finish_dispatch(now);
        assert!(completed.is_some_and(|drop| {
            drop.tab == TabId(1) && drop.target == Some((42, (12.0, 24.0)))
        }));
    }

    #[test]
    fn sync_barrier_escape_timeout_and_stale_callback_rules() {
        let now = Instant::now();
        let src = source();
        let other_window = WindowId::from(99_u64);
        assert_ne!(other_window, src.id);

        // Escape consumes unconfirmed cancel in every pre-transfer phase.
        for phase in [
            DragPhase::Starting,
            DragPhase::Grabbed,
            DragPhase::PointerReentered,
        ] {
            let mut fsm = DragFsm::default();
            begin_in_phase(&mut fsm, phase);
            fsm.handle_event(DragEvent::SourceCancelled {
                hovering_local_offer: false,
                now,
            });
            assert!(!fsm.owns_input(src.id));
            assert!(fsm.owns_escape(src.id));
            assert!(!fsm.owns_escape(other_window));
            assert!(!fsm.consume_pending_cancel_escape(other_window));
            assert!(fsm.consume_pending_cancel_escape(src.id));
            assert!(!fsm.is_active());
        }

        // Split-read barrier waits for SyncDone and one DrainWinitTurn.
        for pointer_reentered in [false, true] {
            let mut fsm = DragFsm::default();
            begin_in_phase(&mut fsm, DragPhase::Grabbed);
            let effects = fsm.handle_event(DragEvent::SourceCancelled {
                hovering_local_offer: false,
                now,
            });
            if pointer_reentered {
                fsm.handle_event(DragEvent::PointerEnter);
                assert!(!fsm.has_active_or_pending_drop());
                assert!(fsm.owns_escape(src.id));
            }
            assert!(fsm.advance_pending_cancel().is_none());
            assert!(fsm.dispatch_deadline(now).is_some());

            // Stale sync id is ignored.
            fsm.handle_event(DragEvent::SyncDone { id: 999, now });
            assert!(fsm.advance_pending_cancel().is_none());

            // Matching sync id moves to DrainWinitTurn, then Ready.
            fsm.handle_event(DragEvent::SyncDone {
                id: effects.request_sync.unwrap(),
                now,
            });
            assert_eq!(fsm.dispatch_deadline(now), Some(now));
            assert!(fsm.advance_pending_cancel().is_none());
            let completed = fsm.advance_pending_cancel();
            if pointer_reentered {
                assert!(completed.is_none());
            } else {
                assert!(completed.is_some_and(|drop| drop.tab == TabId(1)));
            }
            assert_eq!(fsm.dispatch_deadline(now), None);
        }

        // Sync timeout and late callback past deadline expire without
        // detaching.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        let first_sync = fsm
            .handle_event(DragEvent::SourceCancelled {
                hovering_local_offer: false,
                now,
            })
            .request_sync
            .unwrap();
        let deadline = now + DROP_TRANSFER_TIMEOUT;
        fsm.finish_dispatch(deadline);
        assert!(!fsm.is_active());

        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        let second_sync = fsm
            .handle_event(DragEvent::SourceCancelled {
                hovering_local_offer: false,
                now,
            })
            .request_sync
            .unwrap();
        assert_ne!(first_sync, second_sync);
        fsm.handle_event(DragEvent::SyncDone {
            id: first_sync,
            now,
        });
        assert!(fsm.advance_pending_cancel().is_none());
        fsm.handle_event(DragEvent::SyncDone {
            id: second_sync,
            now: deadline,
        });
        assert!(!fsm.is_active());
    }

    #[test]
    fn pointer_reentry_mouse_press_and_seat_or_window_cancellation() {
        let now = Instant::now();
        let src = source();

        // Pointer re-entry and release after sync preserve the drop.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        let sync_id = fsm
            .handle_event(DragEvent::SourceCancelled {
                hovering_local_offer: false,
                now,
            })
            .request_sync
            .unwrap();
        fsm.handle_event(DragEvent::SyncDone { id: sync_id, now });
        fsm.handle_event(DragEvent::PointerEnter);
        fsm.handle_event(DragEvent::LeftButtonReleased);
        assert!(fsm.advance_pending_cancel().is_none());
        let completed = fsm.advance_pending_cancel();
        assert!(completed.is_some_and(|drop| drop.tab == TabId(1) && drop.target.is_none()));

        // Mouse press before sync keeps Escape ownership; after sync it
        // releases Escape while keeping the drop deferred until advance.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        let sync_id = fsm
            .handle_event(DragEvent::SourceCancelled {
                hovering_local_offer: false,
                now,
            })
            .request_sync
            .unwrap();
        fsm.release_pending_escape_on_mouse_press(src.id);
        assert!(fsm.owns_escape(src.id));
        fsm.handle_event(DragEvent::SyncDone { id: sync_id, now });
        fsm.release_pending_escape_on_mouse_press(src.id);
        assert!(!fsm.owns_escape(src.id));
        assert!(fsm.has_pending_drop());
        let completed = fsm.advance_pending_cancel();
        assert!(completed.is_some_and(|drop| drop.tab == TabId(1)));

        // Seat loss after post-sync mouse press cancels the deferred drop.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        let sync_id = fsm
            .handle_event(DragEvent::SourceCancelled {
                hovering_local_offer: false,
                now,
            })
            .request_sync
            .unwrap();
        fsm.handle_event(DragEvent::SyncDone { id: sync_id, now });
        fsm.release_pending_escape_on_mouse_press(src.id);
        assert!(fsm.cancel_on_seat_loss().0);
        assert!(fsm.advance_pending_cancel().is_none());

        // Mouse press on ConsumeEscapeOnly clears Escape ownership immediately.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        fsm.handle_event(DragEvent::SourceCancelled {
            hovering_local_offer: true,
            now,
        });
        assert!(fsm.owns_escape(src.id));
        fsm.release_pending_escape_on_mouse_press(src.id);
        assert!(!fsm.owns_escape(src.id));

        // Closing the source window aborts the pending drop.
        let mut fsm = DragFsm::default();
        begin_in_phase(&mut fsm, DragPhase::Grabbed);
        fsm.handle_event(DragEvent::SourceCancelled {
            hovering_local_offer: false,
            now,
        });
        assert!(fsm.cancel_from(src).0);
        assert!(!fsm.is_active());
    }
}
