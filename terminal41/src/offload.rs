//! Off-thread decode and render jobs yielded by [`crate::TerminalProcessor`].
//!
//! Native workers execute each [`OffloadJob`] on Tokio's blocking pool so heavy
//! image decoding, animation frame blending, Sixel rasterization, and transfer
//! archive construction never block parser worker threads or host command
//! responsiveness. Synchronous callers (such as `process_bytes` and WASM) run
//! jobs inline via [`OffloadJob::run`].

use crate::TerminalEffects;
use crate::apply;
use crate::apply::ActionPlan;
use crate::apply::ScrollbackPreparation;
use crate::dispatch::PendingApplication;
use crate::graphics;
use crate::graphics::CompletedKittyAutoApprovedOffload;
use crate::graphics::CompletedKittyDirectOffload;
use crate::graphics::KittyAutoApprovedOffload;
use crate::graphics::KittyDirectOffload;
use crate::graphics::animation;
use crate::graphics::animation::CompletedKittyFrameRenderOffload;
use crate::graphics::animation::KittyFrameRenderOffload;
use crate::graphics::iterm;
use crate::graphics::iterm::CompletedItermOffload;
use crate::graphics::iterm::ItermOffload;
use crate::graphics::sixel;
use crate::graphics::sixel::CompletedSixelMeasureOffload;
use crate::graphics::sixel::CompletedSixelRenderOffload;
use crate::graphics::sixel::SixelMeasureOffload;
use crate::graphics::sixel::SixelRenderOffload;
use crate::osc::kitty_transfer;
use crate::osc::kitty_transfer::ArchiveOffload;
use crate::osc::kitty_transfer::CompletedArchiveOffload;
use crate::processing::TerminalAccess;
use crate::snapshot_dirty::SearchDirtyScope;
use crate::snapshot_dirty::SnapshotDirtyScope;

pub(crate) enum OffloadJob {
    KittyDirectDecode(KittyDirectOffload),
    KittyAutoApprovedFile(KittyAutoApprovedOffload),
    KittyFrameRender(KittyFrameRenderOffload),
    SixelMeasure(SixelMeasureOffload),
    SixelRender(SixelRenderOffload),
    ItermGraphics(ItermOffload),
    KittyTransferArchive(ArchiveOffload),
}

pub(crate) enum CompletedOffload {
    KittyDirectDecode(CompletedKittyDirectOffload),
    KittyAutoApprovedFile(CompletedKittyAutoApprovedOffload),
    KittyFrameRender(CompletedKittyFrameRenderOffload),
    SixelMeasure(CompletedSixelMeasureOffload),
    SixelRender(CompletedSixelRenderOffload),
    ItermGraphics(CompletedItermOffload),
    KittyTransferArchive(CompletedArchiveOffload),
}

impl OffloadJob {
    /// Run pure decode/render work off the parser thread.
    pub(crate) fn run(self) -> CompletedOffload {
        match self {
            Self::KittyDirectDecode(job) => CompletedOffload::KittyDirectDecode(job.run()),
            Self::KittyAutoApprovedFile(job) => CompletedOffload::KittyAutoApprovedFile(job.run()),
            Self::KittyFrameRender(job) => CompletedOffload::KittyFrameRender(job.run()),
            Self::SixelMeasure(job) => CompletedOffload::SixelMeasure(job.run()),
            Self::SixelRender(job) => CompletedOffload::SixelRender(job.run()),
            Self::ItermGraphics(job) => CompletedOffload::ItermGraphics(job.run()),
            Self::KittyTransferArchive(job) => CompletedOffload::KittyTransferArchive(job.run()),
        }
    }
}

/// Commit a completed off-thread job back onto terminal state. Returns any
/// follow-up job that must run before parsing later PTY bytes.
pub(crate) fn complete_offload(
    access: &mut TerminalAccess<'_, '_>,
    completed: CompletedOffload,
    effects: &mut TerminalEffects,
) -> Option<Box<OffloadJob>> {
    match completed {
        CompletedOffload::KittyDirectDecode(done) => {
            run_graphics_commit(access, effects, |access, effects| {
                graphics::complete_kitty_direct_decode(access, done, effects)
            })
        }
        CompletedOffload::KittyAutoApprovedFile(done) => {
            graphics::complete_kitty_auto_approved(access, done, &mut effects.host_bytes)
        }
        CompletedOffload::KittyFrameRender(done) => {
            run_graphics_commit(access, effects, |access, effects| {
                animation::commit_rendered_frame(access, done, &mut effects.host_bytes);
                PendingApplication::None
            })
        }
        CompletedOffload::SixelMeasure(done) => sixel::complete_sixel_measure(access, done),
        CompletedOffload::SixelRender(done) => sixel::complete_sixel_render(access, done),
        CompletedOffload::ItermGraphics(done) => {
            run_graphics_commit(access, effects, |access, effects| {
                iterm::complete_iterm_graphics(access, done, effects);
                PendingApplication::None
            })
        }
        CompletedOffload::KittyTransferArchive(done) => {
            kitty_transfer::complete_archive(access, done, effects);
            None
        }
    }
}

fn run_graphics_commit(
    access: &mut TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
    commit: impl FnOnce(&mut TerminalAccess<'_, '_>, &mut TerminalEffects) -> PendingApplication,
) -> Option<Box<OffloadJob>> {
    let trusted_prompt = access.pane().trusted_shell_prompt();
    let pending = apply::run_planned_action(
        access,
        ActionPlan::new(
            ScrollbackPreparation::Graphics,
            SnapshotDirtyScope::All,
            SearchDirtyScope::Snapshot,
        ),
        effects,
        trusted_prompt,
        |access, _dirty_scope, effects| commit(access, effects),
    );
    unwrap_follow_up(pending)
}

fn unwrap_follow_up(pending: PendingApplication) -> Option<Box<OffloadJob>> {
    match pending {
        PendingApplication::None => None,
        PendingApplication::Offload(job) => Some(job),
        _ => unreachable!("offload completion can only yield another offload"),
    }
}

#[cfg(test)]
pub(crate) fn run_pending_inline(
    access: &mut TerminalAccess<'_, '_>,
    pending: PendingApplication,
    effects: &mut TerminalEffects,
) {
    let mut job = unwrap_follow_up(pending);
    while let Some(next) = job {
        let completed = next.run();
        job = complete_offload(access, completed, effects);
    }
}
