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
}

pub(crate) struct PreparedWindow {
    pub(crate) window: WindowSetup,
    pub(crate) start: WindowStart,
}

pub(crate) struct WindowSetup {
    pub(crate) wallpaper: Option<StartupWallpaper>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) environment: Option<LaunchEnvironment>,
    pub(crate) umask: Option<u16>,
    pub(crate) config: Arc<config41::Config>,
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

pub(crate) struct SpawnedSession {
    pub(crate) prepared: WindowSetup,
    pub(crate) session: Option<Session>,
}
