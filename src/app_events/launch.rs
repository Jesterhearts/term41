use std::path::PathBuf;
use std::sync::Arc;

use font41::FontSystem;
use pty_pipe41::LaunchCommand;
use renderer41::TabId;
use view41::ViewId;

use crate::instance::LaunchId;
use crate::renderer::startup_background::StartupWallpaper;
use crate::session::LaunchEnvironment;
use crate::session::Session;
use crate::split_state::TabSplits;
use crate::workspace::WorkspaceWindowPlan;

pub(crate) enum WindowPreparation {
    Broker(LaunchId),
    Local(u64),
    Transfer { tab: TabId, request: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum WindowPosition {
    Physical(winit::dpi::PhysicalPosition<i32>),
    #[cfg(target_os = "macos")]
    AppKit(objc2_foundation::NSPoint),
}

pub(crate) enum WindowStart {
    Shell,
    Command(LaunchCommand),
    Transfer {
        id: TabId,
        position: Option<WindowPosition>,
    },
    Workspace(Box<WorkspaceWindowPlan>),
}

pub(crate) struct PreparedWindow {
    pub(crate) window: WindowSetup,
    pub(crate) start: WindowStart,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowGeometryOverride {
    pub(crate) dimensions: Option<config41::WindowDimensions>,
    pub(crate) fullscreen: Option<bool>,
}

impl WindowGeometryOverride {
    pub(crate) fn apply(
        self,
        config: &mut Arc<config41::Config>,
    ) {
        let needs_dimensions = self
            .dimensions
            .is_some_and(|dimensions| dimensions != config.dimensions);
        let needs_fullscreen = self
            .fullscreen
            .is_some_and(|fullscreen| fullscreen != config.fullscreen);
        if needs_dimensions || needs_fullscreen {
            let cfg = Arc::make_mut(config);
            if let Some(dimensions) = self.dimensions {
                cfg.dimensions = dimensions;
            }
            if let Some(fullscreen) = self.fullscreen {
                cfg.fullscreen = fullscreen;
            }
        }
    }
}

pub(crate) struct WindowSetup {
    pub(crate) wallpaper: Option<StartupWallpaper>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) environment: Option<LaunchEnvironment>,
    pub(crate) umask: Option<u16>,
    pub(crate) config: Arc<config41::Config>,
    pub(crate) geometry_override: WindowGeometryOverride,
    pub(crate) font_system: FontSystem,
    pub(crate) render_thread_handle: Arc<term41::RenderWake>,
    pub(crate) tab_id: TabId,
    pub(crate) view_id: ViewId,
    #[cfg(target_os = "linux")]
    pub(crate) activation: DesktopActivation,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct DesktopActivation {
    pub(crate) wayland: Option<String>,
    pub(crate) x11: Option<String>,
}

pub(crate) struct SpawnedWorkspace {
    pub(crate) splits: TabSplits,
    pub(crate) active_pane: ViewId,
    pub(crate) sessions: Vec<Session>,
}

pub(crate) enum SpawnedWindowContent {
    None,
    Single(Box<Session>),
    Workspace(Box<SpawnedWorkspace>),
}

pub(crate) struct SpawnedSession {
    pub(crate) prepared: WindowSetup,
    pub(crate) content: SpawnedWindowContent,
}

#[cfg(test)]
impl SpawnedSession {
    pub(crate) fn into_single_session(self) -> Option<Session> {
        match self.content {
            SpawnedWindowContent::Single(session) => Some(*session),
            SpawnedWindowContent::None | SpawnedWindowContent::Workspace(_) => None,
        }
    }
}
