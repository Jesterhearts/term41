//! Explicit workspace layout and working-directory persistence.
//!
//! Layouts are saved only when the user explicitly runs a save command to the
//! default slot or a named slot. The store tracks which slot was saved most
//! recently so startup restore and the default Restore command can load it.
//!
//! Design notes:
//! - **Window focus ordering:** Saved layouts intentionally omit a dedicated
//!   `focused_window` field and do not attempt post-restore OS focus transfers
//!   (which are restricted or inconsistent across Wayland compositors and
//!   window managers). Instead, saving places the window that invoked Save last
//!   in `windows`, and restoring launches windows in saved order. Precise
//!   focused-window restoration is not a requirement.
//! - **Direct store reads without timeouts:** Startup restore, manual Restore,
//!   and the Restore/Delete slot picker read `workspaces.json` directly with no
//!   custom timeout or async load state machine (user-approved tradeoff). A
//!   small JSON file on a local disk reads in under a millisecond; avoiding
//!   async load round-trips and deadlines keeps workspace orchestration small
//!   and predictable.
//! - **Write serialization without a cross-process lockfile:** Explicit
//!   workspace writes (Save and Delete) run off the UI thread through a 1-slot
//!   `BoundedSlots` permit (`WORKSPACE_WRITE_SLOT`) so directory probing and
//!   `sync_all` stay off the event loop and overlapping writes return a busy
//!   notice instead of racing. Reads check that no write is active before
//!   opening the file. Persistence uses atomic temp-file write + `sync_all` +
//!   `rename` and intentionally omits a cross-process `.lock` file so a
//!   suspended or slow second process can never stall startup or subsequent
//!   saves. Normal launches share one desktop instance; a simultaneous Save
//!   from a separate process (such as an explicit-command instance) is accepted
//!   as last-writer-wins rather than adding lock-contention failure modes.

use std::collections::BTreeMap;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use config41::WindowDimensions;
use renderer41::TabId;
use serde::Deserialize;
use serde::Serialize;
use term41::split::MAX_SPLIT_RATIO;
use term41::split::MIN_SPLIT_RATIO;
use term41::split::SplitAxis;
use term41::split::SplitTree;
use term41::split::SplitTreeNode;
use utils41::regular_file::open_regular_file_with_metadata;
use utils41::regular_file::read_regular_file_with_len;
use view41::ViewId;

use crate::app_events::AppEvent;
use crate::app_events::WindowAddress;
use crate::app_events::WindowEventSender;
use crate::session;
use crate::split_state::SplitTab;
use crate::split_state::TabSplits;

const WORKSPACE_STORE_VERSION: u32 = 1;
const MAX_WORKSPACE_STORE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WORKSPACE_SLOTS: usize = 256;
const MAX_WORKSPACE_WINDOWS: usize = 32;
const MAX_WORKSPACE_TABS: usize = 128;
const MAX_WORKSPACE_PANES_PER_TAB: usize = 64;
const MAX_SPLIT_DEPTH: usize = 32;
const MAX_SLOT_NAME_LEN: usize = 128;

static WORKSPACE_WRITE_SLOT: runtime41::BoundedSlots = runtime41::BoundedSlots::new(1);
static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn workspace_io_in_progress() -> bool {
    WORKSPACE_WRITE_SLOT.has_active()
}

/// Identifies either the default workspace slot or a user-named slot.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub(crate) enum WorkspaceSlot {
    Default,
    Named(String),
}

impl WorkspaceSlot {
    pub(crate) fn parse_name(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Workspace slot name cannot be empty".into());
        }
        if trimmed.chars().count() > MAX_SLOT_NAME_LEN {
            return Err(format!(
                "Workspace slot name is too long (maximum {MAX_SLOT_NAME_LEN} characters)"
            ));
        }
        if trimmed.chars().any(char::is_control) {
            return Err("Workspace slot name cannot contain control characters".into());
        }
        if trimmed.eq_ignore_ascii_case("default") {
            Ok(Self::Default)
        } else {
            Ok(Self::Named(trimmed.to_owned()))
        }
    }

    pub(crate) fn display_name(&self) -> &str {
        match self {
            Self::Default => "default",
            Self::Named(name) => name.as_str(),
        }
    }
}

/// Target slot for a Restore command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceRestoreTarget {
    Latest,
    Slot(WorkspaceSlot),
}

/// Action performed when selecting a slot in the workspace picker modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspacePickerMode {
    Restore,
    Delete,
}

/// Identifies a specific saved version of a workspace slot so a stale delete
/// picker cannot delete a newer save made after the picker opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceSlotRevision {
    pub(crate) saved_at_unix_ms: u64,
    pub(crate) revision: u64,
}

/// Summary of one saved slot for display in the workspace picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceSlotSummary {
    pub(crate) slot: WorkspaceSlot,
    pub(crate) is_latest: bool,
    pub(crate) window_count: usize,
    pub(crate) tab_count: usize,
    pub(crate) pane_count: usize,
    pub(crate) revision: WorkspaceSlotRevision,
}

impl WorkspaceSlotSummary {
    pub(crate) fn picker_label(&self) -> String {
        let prefix = if self.is_latest { "[latest] " } else { "" };
        let name = self.slot.display_name();
        let windows = plural(self.window_count, "window", "windows");
        let tabs = plural(self.tab_count, "tab", "tabs");
        let panes = plural(self.pane_count, "pane", "panes");
        format!("{prefix}{name:?} - {windows}, {tabs}, {panes}")
    }
}

fn plural(
    count: usize,
    singular: &str,
    plural: &str,
) -> String {
    if count == 1 {
        format!("{count} {singular}")
    } else {
        format!("{count} {plural}")
    }
}

/// Serializable absolute directory path. Uses a plain JSON string for UTF-8
/// paths and falls back to raw bytes on Unix for non-UTF-8 paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum SavedDirectory {
    Utf8(String),
    #[cfg(unix)]
    UnixBytes {
        unix_bytes: Vec<u8>,
    },
}

impl SavedDirectory {
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        if !path.is_absolute() {
            return None;
        }
        if let Some(text) = path.to_str() {
            return Some(Self::Utf8(text.to_owned()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bytes = path.as_os_str().as_bytes();
            if bytes.contains(&0) {
                return None;
            }
            Some(Self::UnixBytes {
                unix_bytes: bytes.to_vec(),
            })
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub(crate) fn to_path_buf(&self) -> Option<PathBuf> {
        let path = match self {
            Self::Utf8(text) => {
                if text.is_empty() || text.contains('\0') {
                    return None;
                }
                PathBuf::from(text)
            }
            #[cfg(unix)]
            Self::UnixBytes { unix_bytes } => {
                use std::os::unix::ffi::OsStringExt;
                if unix_bytes.is_empty() || unix_bytes.contains(&0) {
                    return None;
                }
                PathBuf::from(std::ffi::OsString::from_vec(unix_bytes.clone()))
            }
        };
        path.is_absolute().then_some(path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SavedSplitAxis {
    Horizontal,
    Vertical,
}

impl From<SplitAxis> for SavedSplitAxis {
    fn from(axis: SplitAxis) -> Self {
        match axis {
            SplitAxis::Horizontal => Self::Horizontal,
            SplitAxis::Vertical => Self::Vertical,
        }
    }
}

impl From<SavedSplitAxis> for SplitAxis {
    fn from(axis: SavedSplitAxis) -> Self {
        match axis {
            SavedSplitAxis::Horizontal => Self::Horizontal,
            SavedSplitAxis::Vertical => Self::Vertical,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum SavedSplitNode {
    Leaf {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<SavedDirectory>,
    },
    Branch {
        axis: SavedSplitAxis,
        ratio: f32,
        first: Box<SavedSplitNode>,
        second: Box<SavedSplitNode>,
    },
}

impl SavedSplitNode {
    fn validate_and_sanitize(
        &mut self,
        depth: usize,
        pane_count: &mut usize,
    ) -> Result<(), String> {
        if depth > MAX_SPLIT_DEPTH {
            return Err(format!(
                "Split layout exceeds maximum nesting depth of {MAX_SPLIT_DEPTH}"
            ));
        }
        match self {
            Self::Leaf { cwd } => {
                *pane_count += 1;
                if *pane_count > MAX_WORKSPACE_PANES_PER_TAB {
                    return Err(format!(
                        "Tab exceeds maximum of {MAX_WORKSPACE_PANES_PER_TAB} panes"
                    ));
                }
                if cwd.as_ref().is_some_and(|dir| dir.to_path_buf().is_none()) {
                    *cwd = None;
                }
                Ok(())
            }
            Self::Branch {
                ratio,
                first,
                second,
                ..
            } => {
                *ratio = sanitize_ratio(*ratio);
                first.validate_and_sanitize(depth + 1, pane_count)?;
                second.validate_and_sanitize(depth + 1, pane_count)
            }
        }
    }

    fn pane_count(&self) -> usize {
        match self {
            Self::Leaf { .. } => 1,
            Self::Branch { first, second, .. } => first.pane_count() + second.pane_count(),
        }
    }

    fn build_plan_nodes(
        &self,
        panes: &mut Vec<(ViewId, Option<PathBuf>)>,
    ) -> SplitTreeNode<ViewId> {
        match self {
            Self::Leaf { cwd } => {
                let id = session::next_view_id();
                panes.push((id, cwd.as_ref().and_then(SavedDirectory::to_path_buf)));
                SplitTreeNode::Leaf(id)
            }
            Self::Branch {
                axis,
                ratio,
                first,
                second,
            } => SplitTreeNode::Branch {
                axis: (*axis).into(),
                ratio: sanitize_ratio(*ratio),
                first: Box::new(first.build_plan_nodes(panes)),
                second: Box::new(second.build_plan_nodes(panes)),
            },
        }
    }
}

fn sanitize_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
    } else {
        0.5
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedTab {
    pub(crate) tree: SavedSplitNode,
    #[serde(default)]
    pub(crate) focused_pane: usize,
    #[serde(default)]
    pub(crate) zoomed: bool,
}

impl SavedTab {
    fn validate_and_sanitize(&mut self) -> Result<(), String> {
        let mut pane_count = 0;
        self.tree.validate_and_sanitize(0, &mut pane_count)?;
        if pane_count == 0 {
            return Err("Tab has no panes".into());
        }
        self.focused_pane = self.focused_pane.min(pane_count - 1);
        if pane_count <= 1 {
            self.zoomed = false;
        }
        Ok(())
    }

    fn pane_count(&self) -> usize {
        self.tree.pane_count()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dimensions: Option<(u32, u32)>,
    #[serde(default)]
    pub(crate) fullscreen: bool,
    pub(crate) tabs: Vec<SavedTab>,
    #[serde(default)]
    pub(crate) active_tab: usize,
}

impl SavedWindow {
    fn validate_and_sanitize(&mut self) -> Result<(), String> {
        if self.tabs.is_empty() {
            return Err("Window has no tabs".into());
        }
        if self.tabs.len() > MAX_WORKSPACE_TABS {
            return Err(format!(
                "Window exceeds maximum of {MAX_WORKSPACE_TABS} tabs"
            ));
        }
        self.dimensions = self
            .dimensions
            .and_then(|(cols, rows)| WindowDimensions::clamped(cols, rows))
            .map(WindowDimensions::grid);
        for tab in &mut self.tabs {
            tab.validate_and_sanitize()?;
        }
        self.active_tab = self.active_tab.min(self.tabs.len() - 1);
        Ok(())
    }

    fn pane_count(&self) -> usize {
        self.tabs.iter().map(SavedTab::pane_count).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct WorkspaceLayout {
    pub(crate) windows: Vec<SavedWindow>,
    #[serde(default)]
    pub(crate) saved_at_unix_ms: u64,
    #[serde(default)]
    pub(crate) revision: u64,
}

impl WorkspaceLayout {
    pub(crate) fn revision_token(&self) -> WorkspaceSlotRevision {
        WorkspaceSlotRevision {
            saved_at_unix_ms: self.saved_at_unix_ms,
            revision: self.revision,
        }
    }

    pub(crate) fn validate_and_sanitize(&mut self) -> Result<(), String> {
        if self.windows.is_empty() {
            return Err("Workspace layout has no windows".into());
        }
        if self.windows.len() > MAX_WORKSPACE_WINDOWS {
            return Err(format!(
                "Workspace layout exceeds maximum of {MAX_WORKSPACE_WINDOWS} windows"
            ));
        }
        for window in &mut self.windows {
            window.validate_and_sanitize()?;
        }
        Ok(())
    }

    pub(crate) fn tab_count(&self) -> usize {
        self.windows.iter().map(|window| window.tabs.len()).sum()
    }

    pub(crate) fn pane_count(&self) -> usize {
        self.windows.iter().map(SavedWindow::pane_count).sum()
    }

    pub(crate) fn summary(
        &self,
        slot: WorkspaceSlot,
        is_latest: bool,
    ) -> WorkspaceSlotSummary {
        WorkspaceSlotSummary {
            slot,
            is_latest,
            window_count: self.windows.len(),
            tab_count: self.tab_count(),
            pane_count: self.pane_count(),
            revision: self.revision_token(),
        }
    }
}

fn default_store_version() -> u32 {
    WORKSPACE_STORE_VERSION
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct WorkspaceStore {
    #[serde(default = "default_store_version")]
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest: Option<WorkspaceSlot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default: Option<WorkspaceLayout>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    named: BTreeMap<String, WorkspaceLayout>,
}

impl Default for WorkspaceStore {
    fn default() -> Self {
        Self {
            version: WORKSPACE_STORE_VERSION,
            latest: None,
            default: None,
            named: BTreeMap::new(),
        }
    }
}

impl WorkspaceStore {
    fn validate_and_sanitize(&mut self) -> Result<(), String> {
        if self.version != WORKSPACE_STORE_VERSION {
            return Err(format!(
                "Unsupported workspace store version {}",
                self.version
            ));
        }
        if self.named.len() > MAX_WORKSPACE_SLOTS {
            return Err(format!(
                "Workspace store exceeds maximum of {MAX_WORKSPACE_SLOTS} named slots"
            ));
        }
        if let Some(default) = &mut self.default {
            default.validate_and_sanitize()?;
        }
        let mut normalized_named = BTreeMap::new();
        for (raw_name, mut layout) in std::mem::take(&mut self.named) {
            let slot = WorkspaceSlot::parse_name(&raw_name)?;
            layout.validate_and_sanitize()?;
            match slot {
                WorkspaceSlot::Default => {
                    if self.default.is_none() {
                        self.default = Some(layout);
                    }
                }
                WorkspaceSlot::Named(name) => {
                    normalized_named.insert(name, layout);
                }
            }
        }
        self.named = normalized_named;
        self.reconcile_latest();
        Ok(())
    }

    fn reconcile_latest(&mut self) {
        if let Some(slot) = &self.latest
            && self.get_slot(slot).is_some()
        {
            return;
        }
        self.latest = self.newest_slot();
    }

    fn iter_slots(&self) -> impl Iterator<Item = (WorkspaceSlot, &WorkspaceLayout)> {
        self.default
            .as_ref()
            .map(|layout| (WorkspaceSlot::Default, layout))
            .into_iter()
            .chain(
                self.named
                    .iter()
                    .map(|(name, layout)| (WorkspaceSlot::Named(name.clone()), layout)),
            )
    }

    fn newest_slot(&self) -> Option<WorkspaceSlot> {
        self.iter_slots()
            .max_by_key(|(_, layout)| (layout.revision, layout.saved_at_unix_ms))
            .map(|(slot, _)| slot)
    }

    pub(crate) fn save_slot(
        &mut self,
        slot: WorkspaceSlot,
        mut layout: WorkspaceLayout,
    ) -> Result<(), String> {
        layout.validate_and_sanitize()?;
        let next_revision = self
            .iter_slots()
            .map(|(_, existing)| existing.revision)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        layout.revision = next_revision;
        match &slot {
            WorkspaceSlot::Default => {
                self.default = Some(layout);
            }
            WorkspaceSlot::Named(name) => {
                let normalized = WorkspaceSlot::parse_name(name)?;
                match normalized {
                    WorkspaceSlot::Default => {
                        self.default = Some(layout);
                        self.latest = Some(WorkspaceSlot::Default);
                        return Ok(());
                    }
                    WorkspaceSlot::Named(name) => {
                        if !self.named.contains_key(&name)
                            && self.named.len() >= MAX_WORKSPACE_SLOTS
                        {
                            return Err(format!(
                                "Cannot save more than {MAX_WORKSPACE_SLOTS} named workspace slots"
                            ));
                        }
                        self.named.insert(name.clone(), layout);
                        self.latest = Some(WorkspaceSlot::Named(name));
                        return Ok(());
                    }
                }
            }
        }
        self.latest = Some(slot);
        Ok(())
    }

    pub(crate) fn delete_slot_matching(
        &mut self,
        slot: &WorkspaceSlot,
        expected_revision: Option<WorkspaceSlotRevision>,
    ) -> Result<(), String> {
        let label = slot.display_name();
        let Some(existing) = self.get_slot(slot) else {
            return Err(format!("No saved workspace layout in slot \"{label}\""));
        };
        if let Some(expected) = expected_revision
            && existing.revision_token() != expected
        {
            return Err(format!(
                "Workspace layout \"{label}\" changed since the picker opened; open the delete \
                 picker again to confirm"
            ));
        }
        let _ = self.delete_slot(slot);
        Ok(())
    }

    pub(crate) fn delete_slot(
        &mut self,
        slot: &WorkspaceSlot,
    ) -> bool {
        let removed = match slot {
            WorkspaceSlot::Default => self.default.take().is_some(),
            WorkspaceSlot::Named(name) => self.named.remove(name).is_some(),
        };
        if removed {
            self.reconcile_latest();
        }
        removed
    }

    pub(crate) fn get_slot(
        &self,
        slot: &WorkspaceSlot,
    ) -> Option<&WorkspaceLayout> {
        match slot {
            WorkspaceSlot::Default => self.default.as_ref(),
            WorkspaceSlot::Named(name) => self.named.get(name),
        }
    }

    pub(crate) fn latest_slot(&self) -> Option<(WorkspaceSlot, &WorkspaceLayout)> {
        if let Some(slot) = &self.latest
            && let Some(layout) = self.get_slot(slot)
        {
            return Some((slot.clone(), layout));
        }
        let slot = self.newest_slot()?;
        let layout = self.get_slot(&slot)?;
        Some((slot, layout))
    }

    pub(crate) fn resolve_target(
        &self,
        target: &WorkspaceRestoreTarget,
    ) -> Result<(WorkspaceSlot, WorkspaceLayout), String> {
        match target {
            WorkspaceRestoreTarget::Latest => self
                .latest_slot()
                .map(|(slot, layout)| (slot, layout.clone()))
                .ok_or_else(|| "No saved workspace layout found".into()),
            WorkspaceRestoreTarget::Slot(slot) => self
                .get_slot(slot)
                .map(|layout| (slot.clone(), layout.clone()))
                .ok_or_else(|| {
                    format!(
                        "No saved workspace layout in slot \"{}\"",
                        slot.display_name()
                    )
                }),
        }
    }

    pub(crate) fn summaries(&self) -> Vec<WorkspaceSlotSummary> {
        let latest = self.latest_slot().map(|(slot, _)| slot);
        let mut entries: Vec<_> = self
            .iter_slots()
            .map(|(slot, layout)| {
                let is_latest = latest.as_ref() == Some(&slot);
                layout.summary(slot, is_latest)
            })
            .collect();
        entries.sort_by(|left, right| {
            right
                .is_latest
                .cmp(&left.is_latest)
                .then_with(|| {
                    matches!(right.slot, WorkspaceSlot::Default)
                        .cmp(&matches!(left.slot, WorkspaceSlot::Default))
                })
                .then_with(|| {
                    left.slot
                        .display_name()
                        .bytes()
                        .map(|byte| byte.to_ascii_lowercase())
                        .cmp(
                            right
                                .slot
                                .display_name()
                                .bytes()
                                .map(|byte| byte.to_ascii_lowercase()),
                        )
                })
        });
        entries
    }
}

/// Deferred working-directory lookup captured on the UI thread and resolved on
/// the blocking pool so saving never blocks the event loop.
#[derive(Clone)]
pub(crate) struct PaneDirectoryProbe {
    pub(crate) foreground: Option<pty_pipe41::PtyForeground>,
    pub(crate) reported: Option<PathBuf>,
    pub(crate) initial: Option<PathBuf>,
}

impl PaneDirectoryProbe {
    fn resolve(&self) -> Option<SavedDirectory> {
        // Prefer the working directory captured from the shell at Save request
        // time so queued workspace operations cannot drift if the user runs
        // `cd` later. Fall back to the live foreground process directory when
        // no shell-reported directory was captured.
        if let Some(reported) = self
            .reported
            .as_deref()
            .filter(|dir| session::usable_launch_directory(dir))
            .and_then(SavedDirectory::from_path)
        {
            return Some(reported);
        }
        let foreground = self
            .foreground
            .as_ref()
            .and_then(pty_pipe41::PtyForeground::working_directory);
        [foreground.as_deref(), self.initial.as_deref()]
            .into_iter()
            .flatten()
            .find(|dir| session::usable_launch_directory(dir))
            .and_then(SavedDirectory::from_path)
    }
}

#[derive(Clone)]
pub(crate) struct CapturedTab {
    pub(crate) tree: SplitTreeNode<PaneDirectoryProbe>,
    pub(crate) focused_pane: usize,
    pub(crate) zoomed: bool,
}

pub(crate) struct CapturedWindow {
    pub(crate) dimensions: Option<(u32, u32)>,
    pub(crate) fullscreen: bool,
    pub(crate) tabs: Vec<CapturedTab>,
    pub(crate) active_tab: usize,
}

pub(crate) struct CapturedWorkspace {
    pub(crate) windows: Vec<CapturedWindow>,
}

impl CapturedWorkspace {
    pub(crate) fn resolve(self) -> Result<WorkspaceLayout, String> {
        let windows = self
            .windows
            .into_iter()
            .map(|window| SavedWindow {
                dimensions: window.dimensions,
                fullscreen: window.fullscreen,
                tabs: window
                    .tabs
                    .into_iter()
                    .map(|tab| SavedTab {
                        tree: resolve_probe_node(tab.tree),
                        focused_pane: tab.focused_pane,
                        zoomed: tab.zoomed,
                    })
                    .collect(),
                active_tab: window.active_tab,
            })
            .collect();
        let mut layout = WorkspaceLayout {
            windows,
            saved_at_unix_ms: now_unix_ms(),
            revision: 0,
        };
        layout.validate_and_sanitize()?;
        Ok(layout)
    }
}

fn resolve_probe_node(node: SplitTreeNode<PaneDirectoryProbe>) -> SavedSplitNode {
    match node {
        SplitTreeNode::Leaf(probe) => SavedSplitNode::Leaf {
            cwd: probe.resolve(),
        },
        SplitTreeNode::Branch {
            axis,
            ratio,
            first,
            second,
        } => SavedSplitNode::Branch {
            axis: axis.into(),
            ratio,
            first: Box::new(resolve_probe_node(*first)),
            second: Box::new(resolve_probe_node(*second)),
        },
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Concrete spawn plan for one restored window, with pre-allocated tab and
/// pane IDs and a validated [`TabSplits`] topology.
pub(crate) struct WorkspaceWindowPlan {
    pub(crate) dimensions: Option<WindowDimensions>,
    pub(crate) fullscreen: bool,
    pub(crate) splits: TabSplits,
    pub(crate) active_pane: ViewId,
    pub(crate) panes: Vec<(ViewId, Option<PathBuf>)>,
}

impl WorkspaceWindowPlan {
    pub(crate) fn from_saved(saved: &SavedWindow) -> Option<Self> {
        let mut splits = TabSplits::default();
        let mut panes = Vec::new();
        let mut tab_focuses = Vec::with_capacity(saved.tabs.len());

        for tab in &saved.tabs {
            let tab_id: TabId = session::next_tab_id();
            let start = panes.len();
            let nodes = tab.tree.build_plan_nodes(&mut panes);
            let tab_panes = &panes[start..];
            if tab_panes.is_empty() {
                return None;
            }
            let focused_idx = tab.focused_pane.min(tab_panes.len() - 1);
            let focused_view = tab_panes[focused_idx].0;
            let tree = SplitTree::from_nodes(nodes, focused_view, tab.zoomed)?;
            splits.insert_split_tab(SplitTab { tab_id, tree }, None);
            tab_focuses.push(focused_view);
        }

        if tab_focuses.is_empty() {
            return None;
        }
        let active_idx = saved.active_tab.min(tab_focuses.len() - 1);
        let active_pane = tab_focuses[active_idx];
        let dimensions = saved
            .dimensions
            .and_then(|(cols, rows)| WindowDimensions::clamped(cols, rows));
        Some(Self {
            dimensions,
            fullscreen: saved.fullscreen,
            splits,
            active_pane,
            panes,
        })
    }

    pub(crate) fn pane_count(&self) -> usize {
        self.panes.len()
    }
}

pub(crate) fn load_store_from_path(path: &Path) -> Result<WorkspaceStore, String> {
    let (file, metadata) = match open_regular_file_with_metadata(path) {
        Ok(opened) => opened,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(WorkspaceStore::default());
        }
        Err(error) => {
            return Err(format!("Could not read {}: {error}", path.display()));
        }
    };
    let text = read_regular_file_with_len(&file, metadata.len(), MAX_WORKSPACE_STORE_BYTES)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    drop(file);
    let mut store: WorkspaceStore = serde_json::from_str(&text)
        .map_err(|error| format!("Could not parse {}: {error}", path.display()))?;
    store.validate_and_sanitize()?;
    Ok(store)
}

struct TempFileGuard(Option<PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn save_store_to_path(
    path: &Path,
    store: &WorkspaceStore,
) -> Result<(), String> {
    let json = serde_json::to_string_pretty(store)
        .map_err(|error| format!("Could not encode workspace store: {error}"))?;
    let encoded_bytes = (json.len() as u64).saturating_add(1);
    if encoded_bytes > MAX_WORKSPACE_STORE_BYTES {
        return Err(format!(
            "Workspace store exceeds maximum size of {MAX_WORKSPACE_STORE_BYTES} bytes"
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("Workspace path {} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    let temp_path = parent.join(format!(
        ".workspaces-{}-{}.tmp",
        std::process::id(),
        NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed),
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp_path)
        .map_err(|error| format!("Could not create temporary workspace file: {error}"))?;
    let mut guard = TempFileGuard(Some(temp_path.clone()));
    file.write_all(json.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("Could not write workspace layout: {error}"))?;
    drop(file);
    std::fs::rename(&temp_path, path)
        .map_err(|error| format!("Could not save {}: {error}", path.display()))?;
    guard.0 = None;
    Ok(())
}

fn workspaces_path() -> Result<PathBuf, String> {
    config41::workspaces_file_path()
        .ok_or_else(|| "No application data directory is available".into())
}

/// Load the latest saved workspace layout directly without a timeout.
pub(crate) fn load_latest_layout() -> Result<Option<(WorkspaceSlot, WorkspaceLayout)>, String> {
    let store = load_store_from_path(&workspaces_path()?)?;
    Ok(store
        .latest_slot()
        .map(|(slot, layout)| (slot, layout.clone())))
}

/// Load saved workspace slot summaries directly for the Restore/Delete picker.
pub(crate) fn load_slot_summaries() -> Result<Vec<WorkspaceSlotSummary>, String> {
    if WORKSPACE_WRITE_SLOT.has_active() {
        return Err("A workspace save or delete is already in progress".into());
    }
    let store = load_store_from_path(&workspaces_path()?)?;
    Ok(store.summaries())
}

/// Load a saved workspace layout directly for a manual Restore command.
pub(crate) fn load_layout_for_restore(
    target: &WorkspaceRestoreTarget
) -> Result<(WorkspaceSlot, WorkspaceLayout), String> {
    if WORKSPACE_WRITE_SLOT.has_active() {
        return Err("A workspace save or delete is already in progress".into());
    }
    let store = load_store_from_path(&workspaces_path()?)?;
    store.resolve_target(target)
}

fn spawn_workspace_write_task<T: Send + 'static>(
    events: WindowEventSender,
    panic_message: &'static str,
    work: impl FnOnce(&Path) -> Result<T, String> + Send + 'static,
    to_event: impl FnOnce(Result<T, String>) -> AppEvent + Send + 'static,
) -> Result<(), String> {
    let permit = WORKSPACE_WRITE_SLOT
        .try_acquire()
        .ok_or_else(|| "A workspace save or delete is already in progress".to_owned())?;
    let path = workspaces_path()?;
    runtime41::spawn_blocking(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || work(&path)))
            .unwrap_or_else(|_| Err(panic_message.into()));
        drop(permit);
        events.send(to_event(result));
    })
    .map_err(|error| format!("Could not start workspace worker: {error}"))
}

pub(crate) fn spawn_save_workspace(
    requester: WindowAddress,
    slot: WorkspaceSlot,
    captured: CapturedWorkspace,
    events: WindowEventSender,
) -> Result<(), String> {
    spawn_workspace_write_task(
        events,
        "Workspace save worker stopped unexpectedly",
        move |path| {
            let layout = captured.resolve()?;
            // Intentionally omit a cross-process lockfile around this
            // read-modify-write transaction (user-approved tradeoff; see
            // module-level design notes). Atomic temp-file + sync_all + rename
            // prevents store corruption, and normal launches share one process;
            // rare simultaneous saves from separate processes are accepted as
            // last-writer-wins to avoid cross-process lock stalls.
            let mut store = load_store_from_path(path)?;
            let label = slot.display_name().to_owned();
            store.save_slot(slot, layout)?;
            save_store_to_path(path, &store)?;
            Ok(format!("Saved workspace layout to \"{label}\""))
        },
        move |result| AppEvent::WorkspaceSaved(requester, result),
    )
}

pub(crate) fn spawn_delete_workspace_slot(
    requester: WindowAddress,
    slot: WorkspaceSlot,
    expected_revision: Option<WorkspaceSlotRevision>,
    events: WindowEventSender,
) -> Result<(), String> {
    spawn_workspace_write_task(
        events,
        "Workspace delete worker stopped unexpectedly",
        move |path| {
            // Intentionally omit a cross-process lockfile here as well (see
            // module-level design notes and `spawn_save_workspace`).
            let mut store = load_store_from_path(path)?;
            let label = slot.display_name().to_owned();
            store.delete_slot_matching(&slot, expected_revision)?;
            save_store_to_path(path, &store)?;
            Ok(format!("Deleted workspace layout \"{label}\""))
        },
        move |result| AppEvent::WorkspaceDeleted(requester, result),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_layout(
        dir: &str,
        saved_at_unix_ms: u64,
    ) -> WorkspaceLayout {
        WorkspaceLayout {
            windows: vec![SavedWindow {
                dimensions: Some((120, 40)),
                fullscreen: false,
                tabs: vec![
                    SavedTab {
                        tree: SavedSplitNode::Branch {
                            axis: SavedSplitAxis::Horizontal,
                            ratio: 0.35,
                            first: Box::new(SavedSplitNode::Leaf {
                                cwd: Some(SavedDirectory::Utf8(dir.to_owned())),
                            }),
                            second: Box::new(SavedSplitNode::Branch {
                                axis: SavedSplitAxis::Vertical,
                                ratio: 0.65,
                                first: Box::new(SavedSplitNode::Leaf { cwd: None }),
                                second: Box::new(SavedSplitNode::Leaf {
                                    cwd: Some(SavedDirectory::Utf8(dir.to_owned())),
                                }),
                            }),
                        },
                        focused_pane: 2,
                        zoomed: true,
                    },
                    SavedTab {
                        tree: SavedSplitNode::Leaf {
                            cwd: Some(SavedDirectory::Utf8(dir.to_owned())),
                        },
                        focused_pane: 0,
                        zoomed: false,
                    },
                ],
                active_tab: 1,
            }],
            saved_at_unix_ms,
            revision: 0,
        }
    }

    #[test]
    fn slot_name_validation_normalizes_default_and_rejects_invalid_names() {
        assert_eq!(
            WorkspaceSlot::parse_name("default").unwrap(),
            WorkspaceSlot::Default
        );
        assert_eq!(
            WorkspaceSlot::parse_name("  DEFAULT ").unwrap(),
            WorkspaceSlot::Default
        );
        assert_eq!(
            WorkspaceSlot::parse_name("  my work  ").unwrap(),
            WorkspaceSlot::Named("my work".into())
        );
        for invalid in ["", "   ", "bad\nname", "bad\0name", &"x".repeat(129)] {
            assert!(WorkspaceSlot::parse_name(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn store_round_trips_tracks_latest_and_recomputes_latest_on_delete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspaces.json");
        assert_eq!(
            load_store_from_path(&path).unwrap(),
            WorkspaceStore::default()
        );

        let cwd = if cfg!(windows) {
            r"C:\work"
        } else {
            "/tmp/work"
        };
        let mut store = WorkspaceStore::default();
        store
            .save_slot(WorkspaceSlot::Default, sample_layout(cwd, 100))
            .unwrap();
        store
            .save_slot(
                WorkspaceSlot::Named("project".into()),
                sample_layout(cwd, 200),
            )
            .unwrap();
        save_store_to_path(&path, &store).unwrap();

        let mut loaded = load_store_from_path(&path).unwrap();
        assert_eq!(
            loaded.latest_slot().map(|(slot, _)| slot),
            Some(WorkspaceSlot::Named("project".into()))
        );
        let summaries = loaded.summaries();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].slot, WorkspaceSlot::Named("project".into()));
        assert!(summaries[0].is_latest);
        assert_eq!(summaries[0].window_count, 1);
        assert_eq!(summaries[0].tab_count, 2);
        assert_eq!(summaries[0].pane_count, 4);
        assert_eq!(summaries[1].slot, WorkspaceSlot::Default);
        assert!(!summaries[1].is_latest);

        // Saving default again makes default the latest slot.
        loaded
            .save_slot(WorkspaceSlot::Default, sample_layout(cwd, 300))
            .unwrap();
        assert_eq!(
            loaded.latest_slot().map(|(slot, _)| slot),
            Some(WorkspaceSlot::Default)
        );

        // Deleting default falls back to the newest remaining slot.
        assert!(loaded.delete_slot(&WorkspaceSlot::Default));
        assert_eq!(
            loaded.latest_slot().map(|(slot, _)| slot),
            Some(WorkspaceSlot::Named("project".into()))
        );
        assert!(loaded.delete_slot(&WorkspaceSlot::Named("project".into())));
        assert!(loaded.latest_slot().is_none());
    }

    #[test]
    fn load_sanitizes_out_of_bounds_values_and_rejects_corrupt_or_empty_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspaces.json");

        std::fs::write(&path, "{not json").unwrap();
        assert!(load_store_from_path(&path).is_err());

        std::fs::write(&path, r#"{"version": 99}"#).unwrap();
        assert!(load_store_from_path(&path).is_err());

        std::fs::write(&path, r#"{"version": 1, "default": {"windows": []}}"#).unwrap();
        assert!(load_store_from_path(&path).is_err());

        // Relative cwd, out-of-range dimensions, extreme ratio, and oversize
        // indices are sanitized cleanly instead of crashing.
        std::fs::write(
            &path,
            r#"{
  "version": 1,
  "default": {
    "windows": [{
      "dimensions": [9999, 0],
      "active_tab": 99,
      "tabs": [{
        "focused_pane": 42,
        "zoomed": true,
        "tree": {
          "kind": "branch",
          "axis": "horizontal",
          "ratio": 0.99,
          "first": { "kind": "leaf", "cwd": "relative/path" },
          "second": { "kind": "leaf" }
        }
      }]
    }]
  }
}"#,
        )
        .unwrap();
        let loaded = load_store_from_path(&path).unwrap();
        let (_, layout) = loaded.latest_slot().unwrap();
        let window = &layout.windows[0];
        assert_eq!(window.dimensions, None);
        assert_eq!(window.active_tab, 0);
        assert_eq!(window.tabs[0].focused_pane, 1);
        assert!(window.tabs[0].zoomed);
        let SavedSplitNode::Branch { ratio, first, .. } = &window.tabs[0].tree else {
            panic!("expected branch");
        };
        assert_eq!(*ratio, MAX_SPLIT_RATIO);
        assert_eq!(**first, SavedSplitNode::Leaf { cwd: None });

        // Building a window plan produces a valid SplitTree with exact focus
        // and zoom.
        let plan = WorkspaceWindowPlan::from_saved(window).unwrap();
        assert_eq!(plan.splits.tab_count(), 1);
        assert_eq!(plan.pane_count(), 2);
        let tab = &plan.splits.tabs()[0];
        assert!(tab.tree.is_zoomed());
        assert_eq!(tab.focused_pane(), plan.panes[1].0);
        assert_eq!(plan.active_pane, plan.panes[1].0);
        // Oversized positive dimensions clamp to the WindowDimensions maximum
        // instead of discarding both dimensions.
        std::fs::write(
            &path,
            r#"{
  "version": 1,
  "default": {
    "windows": [{
      "dimensions": [640, 80],
      "tabs": [{
        "tree": { "kind": "leaf" }
      }]
    }]
  }
}"#,
        )
        .unwrap();
        let loaded = load_store_from_path(&path).unwrap();
        let (_, layout) = loaded.latest_slot().unwrap();
        assert_eq!(layout.windows[0].dimensions, Some((512, 80)));
    }

    #[test]
    fn save_rejects_oversized_store_without_overwriting_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspaces.json");
        let cwd = if cfg!(windows) { r"C:\work" } else { "/work" };

        let mut valid = WorkspaceStore::default();
        valid
            .save_slot(WorkspaceSlot::Default, sample_layout(cwd, 100))
            .unwrap();
        save_store_to_path(&path, &valid).unwrap();

        let long_segment = "a".repeat(2000);
        let long_path = if cfg!(windows) {
            format!(r"C:\{long_segment}\{long_segment}")
        } else {
            format!("/{long_segment}/{long_segment}")
        };
        let mut oversized = WorkspaceStore::default();
        for index in 0..200 {
            let tab = SavedTab {
                tree: SavedSplitNode::Branch {
                    axis: SavedSplitAxis::Horizontal,
                    ratio: 0.5,
                    first: Box::new(SavedSplitNode::Leaf {
                        cwd: Some(SavedDirectory::Utf8(long_path.clone())),
                    }),
                    second: Box::new(SavedSplitNode::Leaf {
                        cwd: Some(SavedDirectory::Utf8(long_path.clone())),
                    }),
                },
                focused_pane: 0,
                zoomed: false,
            };
            let layout = WorkspaceLayout {
                windows: vec![SavedWindow {
                    dimensions: Some((80, 24)),
                    fullscreen: false,
                    tabs: vec![tab; 10],
                    active_tab: 0,
                }],
                saved_at_unix_ms: index as u64,
                revision: 0,
            };
            oversized
                .save_slot(WorkspaceSlot::Named(format!("slot-{index}")), layout)
                .unwrap();
        }
        let err = save_store_to_path(&path, &oversized).unwrap_err();
        assert!(err.contains("maximum size"), "unexpected error: {err}");

        // The previously saved store must remain readable and unchanged.
        let reloaded = load_store_from_path(&path).unwrap();
        assert_eq!(
            reloaded.latest_slot().map(|(s, _)| s),
            Some(WorkspaceSlot::Default)
        );
    }

    #[test]
    fn pane_directory_probe_prefers_request_time_reported_directory() {
        let dir = tempfile::tempdir().unwrap();
        let reported = dir.path().join("reported");
        let initial = dir.path().join("initial");
        let deleted = dir.path().join("deleted");
        std::fs::create_dir(&reported).unwrap();
        std::fs::create_dir(&initial).unwrap();

        let probe = PaneDirectoryProbe {
            foreground: None,
            reported: Some(reported.clone()),
            initial: Some(initial.clone()),
        };
        assert_eq!(probe.resolve(), SavedDirectory::from_path(&reported));

        let fallback_probe = PaneDirectoryProbe {
            foreground: None,
            reported: Some(deleted),
            initial: Some(initial.clone()),
        };
        assert_eq!(
            fallback_probe.resolve(),
            SavedDirectory::from_path(&initial)
        );
    }

    #[test]
    fn stale_delete_revision_does_not_remove_updated_slot() {
        let cwd = if cfg!(windows) { r"C:\work" } else { "/work" };
        let mut store = WorkspaceStore::default();
        store
            .save_slot(WorkspaceSlot::Named("work".into()), sample_layout(cwd, 100))
            .unwrap();
        let old_revision = store.summaries()[0].revision;

        // Overwriting the slot bumps its revision even if the timestamp is the
        // same.
        store
            .save_slot(WorkspaceSlot::Named("work".into()), sample_layout(cwd, 100))
            .unwrap();
        let new_revision = store.summaries()[0].revision;
        assert_ne!(old_revision, new_revision);

        let err = store
            .delete_slot_matching(&WorkspaceSlot::Named("work".into()), Some(old_revision))
            .unwrap_err();
        assert!(err.contains("changed"), "unexpected error: {err}");
        assert!(
            store
                .get_slot(&WorkspaceSlot::Named("work".into()))
                .is_some()
        );

        store
            .delete_slot_matching(&WorkspaceSlot::Named("work".into()), Some(new_revision))
            .unwrap();
        assert!(
            store
                .get_slot(&WorkspaceSlot::Named("work".into()))
                .is_none()
        );
    }

    #[test]
    fn newest_slot_prefers_save_revision_even_if_clock_moves_backward() {
        let cwd = if cfg!(windows) { r"C:\work" } else { "/work" };
        let mut store = WorkspaceStore::default();
        store
            .save_slot(
                WorkspaceSlot::Named("older".into()),
                sample_layout(cwd, 500),
            )
            .unwrap();
        // Second save has an earlier wall-clock timestamp, simulating clock
        // skew, but gets a higher revision.
        store
            .save_slot(
                WorkspaceSlot::Named("newer".into()),
                sample_layout(cwd, 100),
            )
            .unwrap();
        store
            .save_slot(WorkspaceSlot::Default, sample_layout(cwd, 200))
            .unwrap();

        assert!(store.delete_slot(&WorkspaceSlot::Default));
        assert_eq!(
            store.latest_slot().map(|(slot, _)| slot),
            Some(WorkspaceSlot::Named("newer".into()))
        );
    }

    #[test]
    fn write_slot_rejects_overlapping_writes_and_reads() {
        let write_permit = WORKSPACE_WRITE_SLOT.try_acquire();
        assert!(write_permit.is_some());
        assert!(workspace_io_in_progress());
        assert!(WORKSPACE_WRITE_SLOT.try_acquire().is_none());
        assert!(load_slot_summaries().is_err());
        assert!(load_layout_for_restore(&WorkspaceRestoreTarget::Latest).is_err());
        drop(write_permit);
        assert!(!workspace_io_in_progress());
    }

    #[test]
    fn picker_labels_distinguish_latest_marker_from_slot_names() {
        let summary = |name: &str, is_latest: bool| WorkspaceSlotSummary {
            slot: WorkspaceSlot::Named(name.into()),
            is_latest,
            window_count: 1,
            tab_count: 1,
            pane_count: 1,
            revision: WorkspaceSlotRevision {
                saved_at_unix_ms: 1,
                revision: 1,
            },
        };
        assert_ne!(
            summary("work", true).picker_label(),
            summary("work (latest)", false).picker_label()
        );
        assert_ne!(
            summary("work", true).picker_label(),
            summary("[latest] work", false).picker_label()
        );
        assert_ne!(
            summary("work", true).picker_label(),
            summary("[latest] \"work\"", false).picker_label()
        );
    }
}
