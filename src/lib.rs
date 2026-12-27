#[doc(hidden)]
pub use runtime41::Redraw;
#[doc(hidden)]
pub use runtime41::RenderWake;
#[doc(hidden)]
pub use scripting41 as scripting;

pub mod about;
pub mod split;

pub mod cli {
    use std::ffi::OsStr;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FirstArg {
        Help,
        Version,
        About,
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
                Some("--about") => Self::About,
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

    #[cfg(test)]
    mod tests {
        use std::ffi::OsStr;

        use super::FirstArg;

        #[test]
        fn about_flag_does_not_open_a_window() {
            let arg = FirstArg::classify(Some(OsStr::new("--about")));
            assert_eq!(arg, FirstArg::About);
            assert!(!arg.opens_window());
        }

        #[test]
        fn separator_keeps_flags_in_window_launch_mode() {
            let arg = FirstArg::classify(Some(OsStr::new("--")));
            assert_eq!(arg, FirstArg::Other);
            assert!(arg.opens_window());
        }
    }
}
