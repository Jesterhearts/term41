//! Typed host-originated commands executed on the terminal worker task.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;

use config41::Config;
use config41::FeaturePermissions;
use pty_pipe41::PtyGeometry;
use pty_pipe41::PtyResize;

use crate::GlyphCoverage;
use crate::PreparedKittyFile;
use crate::Terminal;
use crate::TerminalEffects;
use crate::graphics::animation::KittyFrameRenderOffload;
use crate::processing::TerminalAccess;
use crate::settings::RuntimeSettings;

/// Opaque drop token carried alongside a host command until the worker
/// finishes consuming (or discarding) it.
pub type HostCommandSlot = Box<dyn Any + Send>;

/// Host-originated mutation queued for execution on the terminal worker task.
pub enum HostCommand {
    /// Synchronize the terminal grid, font metrics, and PTY geometry.
    /// Supersedes queued `ResizeGrid`, `CellDimensions`, and `RetryPtySize`
    /// commands in the trailing coalesceable run.
    ResizeGrid {
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
        coverage: Arc<dyn GlyphCoverage>,
        resize_epoch: Option<u64>,
    },
    /// Synchronize pixel cell dimensions, glyph coverage, and PTY geometry.
    /// Supersedes queued `CellDimensions` commands in the trailing
    /// coalesceable run.
    CellDimensions {
        cell_width: u32,
        cell_height: u32,
        coverage: Arc<dyn GlyphCoverage>,
        resize_epoch: Option<u64>,
    },
    /// Re-apply the terminal's current geometry to the PTY if a prior resize
    /// fell out of sync. Supersedes queued `RetryPtySize` commands in the
    /// trailing coalesceable run.
    RetryPtySize { coverage: Arc<dyn GlyphCoverage> },
    /// Apply runtime configuration settings and optional scrollback trim.
    ApplySettings {
        config: Box<Config>,
        approved_trim_limit: Option<u32>,
        allow_host_resize: bool,
        resize_epoch: Option<u64>,
    },
    /// Replace the pane's feature permissions.
    SetFeaturePermissions(Box<FeaturePermissions>),
    /// Update whether VT host-resize sequences are permitted on this pane.
    SetHostResizePermission(bool),
    /// Update the monitor pixel dimensions reported to XTWINOPS queries.
    /// Supersedes queued `SetMonitorPixels` commands in the trailing
    /// coalesceable run.
    SetMonitorPixels(Option<(u32, u32)>),
    /// Update whether the terminal view is hidden (minimized/occluded/tabbed).
    /// Supersedes queued `SetViewHidden` commands in the trailing coalesceable
    /// run.
    SetViewHidden(bool),
    /// Cycle the runtime emoji compatibility mode and report the resulting
    /// mode via [`TerminalEffects::emoji_compatibility_mode`].
    CycleEmojiCompatibility,
    /// Deliver queued Kitty graphics file denial replies in order.
    KittyFileDenials {
        replies: Vec<Vec<u8>>,
        slot: Option<HostCommandSlot>,
    },
    /// Apply a prepared Kitty graphics file reply. Any animation frame render
    /// runs on Tokio's blocking pool without holding the terminal lock or
    /// occupying a parser worker thread.
    ApplyKittyFile {
        file: Box<PreparedKittyFile>,
        slot: Option<HostCommandSlot>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoalesceClass {
    ResizeGrid,
    CellDimensions,
    RetryPtySize,
    MonitorPixels,
}

impl CoalesceClass {
    fn supersedes(
        self,
        older: Self,
    ) -> bool {
        match self {
            Self::ResizeGrid => matches!(
                older,
                Self::ResizeGrid | Self::CellDimensions | Self::RetryPtySize
            ),
            Self::CellDimensions => older == Self::CellDimensions,
            Self::RetryPtySize => older == Self::RetryPtySize,
            Self::MonitorPixels => older == Self::MonitorPixels,
        }
    }
}

impl HostCommand {
    fn coalesce_class(&self) -> Option<CoalesceClass> {
        match self {
            Self::ResizeGrid { .. } => Some(CoalesceClass::ResizeGrid),
            Self::CellDimensions { .. } => Some(CoalesceClass::CellDimensions),
            Self::RetryPtySize { .. } => Some(CoalesceClass::RetryPtySize),
            Self::SetMonitorPixels(_) => Some(CoalesceClass::MonitorPixels),
            Self::SetViewHidden(_)
            | Self::ApplySettings { .. }
            | Self::SetFeaturePermissions(_)
            | Self::SetHostResizePermission(_)
            | Self::CycleEmojiCompatibility
            | Self::KittyFileDenials { .. }
            | Self::ApplyKittyFile { .. } => None,
        }
    }

    pub(crate) fn is_kitty_file_command(&self) -> bool {
        matches!(
            self,
            Self::ApplyKittyFile { .. } | Self::KittyFileDenials { .. }
        )
    }
}

/// Push `command` onto `queue`, collapsing any older superseded commands in
/// the trailing coalesceable suffix while treating non-coalesceable commands
/// as strict ordering barriers.
pub(crate) fn enqueue_coalesced(
    queue: &mut VecDeque<HostCommand>,
    command: HostCommand,
) {
    // Preserve every visibility transition (mode 2033 reports both hide and
    // show) while avoiding back-to-back duplicate states.
    if let HostCommand::SetViewHidden(hidden) = command
        && matches!(queue.back(), Some(HostCommand::SetViewHidden(prev)) if *prev == hidden)
    {
        return;
    }
    if let Some(key) = command.coalesce_class() {
        let mut barrier = queue.len();
        while barrier > 0 && queue[barrier - 1].coalesce_class().is_some() {
            barrier -= 1;
        }
        let mut idx = barrier;
        while idx < queue.len() {
            if queue[idx]
                .coalesce_class()
                .is_some_and(|old| key.supersedes(old))
            {
                queue.remove(idx);
            } else {
                idx += 1;
            }
        }
    }
    queue.push_back(command);
}

pub(crate) struct HostKittyFileOffload {
    pub(crate) job: KittyFrameRenderOffload,
    pub(crate) slot: Option<HostCommandSlot>,
}

fn pty_geometry(terminal: &Terminal) -> PtyGeometry {
    let viewport = terminal.viewport();
    PtyGeometry {
        cols: viewport.cols,
        rows: viewport.rows,
        cell_width: terminal.cell_width(),
        cell_height: terminal.cell_height(),
    }
}

fn resize_pty_and_report(
    terminal: &mut Terminal,
    pty_resize: Option<&PtyResize>,
    name: &str,
) {
    let Some(pty_resize) = pty_resize else {
        return;
    };
    match pty_resize.resize_to(pty_geometry(terminal)) {
        Ok(()) => terminal.queue_resize_report(),
        Err(error) => warn!("could not resize PTY for {name}: {error}"),
    }
}

/// Execute one [`HostCommand`] against `terminal` on the worker task,
/// collecting host-visible effects and returning any Kitty animation frame
/// render that must run on Tokio's blocking pool.
pub(crate) fn execute_host_command(
    terminal: &mut Terminal,
    pty_resize: Option<&PtyResize>,
    name: &str,
    command: HostCommand,
    effects: &mut TerminalEffects,
) -> Option<HostKittyFileOffload> {
    let mut command_effects = TerminalEffects::default();
    let mut offload = None;
    let mut check_mirror = false;

    let (pane_before, view_before) = match &command {
        HostCommand::ResizeGrid { .. }
        | HostCommand::CellDimensions { .. }
        | HostCommand::ApplySettings { .. }
        | HostCommand::SetFeaturePermissions(_)
        | HostCommand::SetHostResizePermission(_) => {
            check_mirror = true;
            (
                Some(crate::InputMirror::capture_pane(&terminal.pane)),
                Some(crate::snapshot_dirty::ViewInputContextBaseline::capture(
                    &terminal.pane,
                    std::slice::from_ref(&terminal.view),
                )),
            )
        }
        _ => (None, None),
    };

    match command {
        HostCommand::ResizeGrid {
            cols,
            rows,
            cell_width,
            cell_height,
            coverage,
            resize_epoch,
        } => {
            terminal.set_glyph_coverage(Some(coverage));
            let cell_size_changed =
                (terminal.cell_width(), terminal.cell_height()) != (cell_width, cell_height);
            if cell_size_changed {
                terminal.set_cell_dimensions(cell_width, cell_height);
            }
            let grid_changed = terminal.viewport().cols != cols
                || crate::view::total_rows(terminal.active(), terminal.viewport()) != rows;
            if grid_changed {
                terminal.resize(cols, rows);
            }
            if let Some(epoch) = resize_epoch {
                terminal.mark_host_resize_epoch(epoch);
            }
            let geometry = pty_geometry(terminal);
            if pty_resize.is_some_and(|pty| {
                cell_size_changed || grid_changed || !pty.is_current_geometry(geometry)
            }) {
                resize_pty_and_report(terminal, pty_resize, name);
            }
        }
        HostCommand::CellDimensions {
            cell_width,
            cell_height,
            coverage,
            resize_epoch,
        } => {
            terminal.set_glyph_coverage(Some(coverage));
            let changed =
                (terminal.cell_width(), terminal.cell_height()) != (cell_width, cell_height);
            if changed {
                terminal.set_cell_dimensions(cell_width, cell_height);
            }
            if let Some(epoch) = resize_epoch {
                terminal.mark_host_resize_epoch(epoch);
            }
            if changed {
                resize_pty_and_report(terminal, pty_resize, name);
            }
        }
        HostCommand::RetryPtySize { coverage } => {
            terminal.set_glyph_coverage(Some(coverage));
            let geometry = pty_geometry(terminal);
            if pty_resize.is_some_and(|pty| !pty.is_current_geometry(geometry)) {
                resize_pty_and_report(terminal, pty_resize, name);
            }
        }
        HostCommand::ApplySettings {
            config,
            approved_trim_limit,
            allow_host_resize,
            resize_epoch,
        } => {
            let before = (terminal.viewport().cols, terminal.viewport().rows);
            let mut settings = RuntimeSettings::from(config.as_ref());
            if let Some(approved) = approved_trim_limit {
                settings.scrollback_lines = settings.scrollback_lines.max(approved);
                terminal.apply_settings(settings);
            } else {
                terminal.apply_settings_preserving_scrollback(settings);
            }
            if terminal.pane().protocol.feature_permissions.host_resize != allow_host_resize {
                terminal.with_pane_mut(|pane| {
                    pane.protocol.feature_permissions.host_resize = allow_host_resize;
                });
            }
            if let Some(epoch) = resize_epoch {
                terminal.mark_host_resize_epoch(epoch);
            }
            if before != (terminal.viewport().cols, terminal.viewport().rows) {
                resize_pty_and_report(terminal, pty_resize, name);
            }
        }
        HostCommand::SetFeaturePermissions(permissions) => {
            terminal.set_feature_permissions(*permissions);
        }
        HostCommand::SetHostResizePermission(allow) => {
            if terminal.pane().protocol.feature_permissions.host_resize != allow {
                terminal.with_pane_mut(|pane| {
                    pane.protocol.feature_permissions.host_resize = allow;
                });
            }
        }
        HostCommand::SetMonitorPixels(monitor_pixels) => {
            terminal.with_pane_mut(|pane| {
                pane.protocol.monitor_pixels = monitor_pixels;
            });
        }
        HostCommand::SetViewHidden(hidden) => {
            terminal.set_view_hidden(hidden);
        }
        HostCommand::CycleEmojiCompatibility => {
            command_effects.emoji_compatibility_mode =
                Some(terminal.cycle_emoji_compatibility_mode());
        }
        HostCommand::KittyFileDenials { replies, slot } => {
            for reply in replies {
                terminal.append_pty_replies(&mut command_effects, reply);
            }
            drop(slot);
        }
        HostCommand::ApplyKittyFile { file, slot } => {
            let (mut file_effects, frame_offload) = crate::graphics::start_kitty_file_with_access(
                &mut TerminalAccess::Exclusive(terminal),
                *file,
            );
            let reply_bytes = std::mem::take(&mut file_effects.host_bytes);
            terminal.append_pty_replies(&mut command_effects, reply_bytes);
            command_effects
                .extend_in_pty_order(file_effects, &mut terminal.pane.pending_clipboard_read);
            if let Some(job) = frame_offload {
                offload = Some(HostKittyFileOffload { job, slot });
            } else {
                drop(slot);
            }
        }
    }

    if check_mirror {
        if let Some(before) = pane_before {
            let changed = before != crate::InputMirror::capture_pane(&terminal.pane);
            command_effects.pane_input_mirror_changed |= changed;
            command_effects.input_context_changed |= changed;
        }
        if let Some(before) = view_before {
            command_effects.view_input_mirror_changed |=
                before.changed(&terminal.pane, std::slice::from_ref(&terminal.view));
        }
    }
    effects.extend_in_pty_order(command_effects, &mut terminal.pane.pending_clipboard_read);
    offload
}

/// Synchronously execute one [`HostCommand`] for callers without a running
/// worker task (such as synchronous unit tests).
pub fn apply_host_command_sync(
    terminal: &mut Terminal,
    pty_resize: Option<&PtyResize>,
    command: HostCommand,
) -> TerminalEffects {
    let mut effects = TerminalEffects::default();
    if let Some(HostKittyFileOffload { job, slot }) =
        execute_host_command(terminal, pty_resize, "terminal", command, &mut effects)
    {
        let completed = job.run();
        let mut frame_effects = crate::graphics::finish_kitty_file_frame(
            &mut TerminalAccess::Exclusive(terminal),
            completed,
        );
        let reply_bytes = std::mem::take(&mut frame_effects.host_bytes);
        terminal.append_pty_replies(&mut effects, reply_bytes);
        effects.extend_in_pty_order(frame_effects, &mut terminal.pane.pending_clipboard_read);
        drop(slot);
    }
    effects
}
