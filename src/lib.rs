#[doc(hidden)]
pub use runtime41::Redraw;
#[doc(hidden)]
pub use runtime41::RenderWake;
#[doc(hidden)]
pub use scripting41 as scripting;

pub mod split;

pub mod cli {
    use std::ffi::OsStr;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum FirstArg {
        Help,
        Version,
        ClipboardWorker,
        ScriptWorker,
        CommandString,
        Other,
    }

    impl FirstArg {
        pub fn classify(arg: Option<&OsStr>) -> Self {
            match arg.and_then(OsStr::to_str) {
                Some("--help" | "-h") => Self::Help,
                Some("--version" | "-V") => Self::Version,
                Some(clip41::WORKER_ARG) => Self::ClipboardWorker,
                Some(scripting41::WORKER_ARG) => Self::ScriptWorker,
                Some("--cmd") => Self::CommandString,
                _ => Self::Other,
            }
        }

        pub fn opens_window(self) -> bool {
            matches!(self, Self::CommandString | Self::Other)
        }
    }
}
