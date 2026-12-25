use std::fmt;
use std::time::Instant;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClipboardError {
    ContentNotAvailable,
    Occupied,
    NotSupported,
    ConversionFailed,
    TooLarge,
    TimedOut,
    BackendFailed(String),
}

impl ClipboardError {
    pub(crate) fn backend(error: impl fmt::Display) -> Self {
        Self::BackendFailed(error.to_string())
    }

    pub(crate) fn check_deadline(deadline: Instant) -> Result<(), Self> {
        if Instant::now() >= deadline {
            return Err(Self::TimedOut);
        }
        Ok(())
    }
}

impl fmt::Display for ClipboardError {
    fn fmt(
        &self,
        out: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let message = match self {
            Self::ContentNotAvailable => {
                "The clipboard contents were not available in the requested format or the \
                 clipboard is empty."
            }
            Self::Occupied => {
                "The native clipboard is not accessible due to being held by another party."
            }
            Self::NotSupported => {
                "The selected clipboard is not supported with the current system configuration."
            }
            Self::ConversionFailed => {
                "The image or the text that was about the be transferred to/from the clipboard \
                 could not be converted to the appropriate format."
            }
            Self::TooLarge => {
                "Unknown error while interacting with the clipboard: Clipboard image exceeds the \
                 128 MiB limit"
            }
            Self::TimedOut => {
                "Unknown error while interacting with the clipboard: Clipboard request timed out"
            }
            Self::BackendFailed(description) => {
                return write!(
                    out,
                    "Unknown error while interacting with the clipboard: {description}"
                );
            }
        };
        out.write_str(message)
    }
}
