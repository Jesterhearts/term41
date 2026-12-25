//! Execute clipboard operations and maintain selection fallback state.

use std::time::Duration;
use std::time::Instant;

use arboard::Clipboard as ArboardClipboard;

use crate::ClipboardError;
use crate::ClipboardImage;
use crate::ClipboardKind;
#[cfg(test)]
use crate::REQUEST_TIMEOUT;
use crate::WriteOutcome;
use crate::mime::Operation;
use crate::mime::PasteFormats;
use crate::mime::PasteScope;
use crate::mime::Response;
use crate::mime::snapshot_formats;
use crate::mime::{
    self,
};
use crate::worker_process::ProcessClipboard;
use crate::worker_process::{
    self,
};

pub(super) const RECONNECT_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct WorkerBackend {
    pub(super) clipboard: Option<PlatformClipboard>,
    pub(super) fallback: [FallbackText; 2],
    pub(super) retry_at: Option<Instant>,
    pub(super) write_outcomes: [Option<WriteOutcome>; 2],
}

#[derive(Default)]
pub(super) enum FallbackText {
    #[default]
    Empty,
    Local(String),
    System,
}

pub(super) enum PlatformClipboard {
    Direct(ArboardClipboard),
    Process(ProcessClipboard),
}

impl PlatformClipboard {
    fn open(deadline: Instant) -> Result<Self, ClipboardError> {
        if let Some(executable) = worker_process::worker_executable() {
            ProcessClipboard::open(executable, deadline).map(Self::Process)
        } else {
            worker_process::open_native().map(Self::Direct)
        }
    }
}

impl WorkerBackend {
    pub(super) fn begin_independent_request(&mut self) {
        self.write_outcomes = [None; 2];
    }

    fn local_formats_before(
        &self,
        kind: ClipboardKind,
        operation: Operation,
        deadline: Instant,
    ) -> Response {
        let response = match operation {
            Operation::List => Response::Data(mime::list(std::iter::once(mime::TEXT.into()))),
            Operation::Read(names) => match &self.fallback[kind.index()] {
                FallbackText::Local(text) => mime::read_selection(names, &[], text),
                FallbackText::Empty => Response::Data(vec![]),
                FallbackText::System => Response::Failed,
            },
            Operation::Write(_) => Response::Unsupported,
        };
        if ClipboardError::check_deadline(deadline).is_err() {
            return Response::Failed;
        }
        response
    }

    pub(super) fn paste(
        &mut self,
        kind: ClipboardKind,
        scope: PasteScope,
        ordered_after_copy: bool,
        deadline: Instant,
    ) -> Option<PasteFormats> {
        let Response::Data(mut parts) =
            self.formats(kind, Operation::List, ordered_after_copy, deadline)
        else {
            return None;
        };
        let (_, names) = parts.pop()?;
        if names.is_empty() {
            return None;
        }
        let offered = std::str::from_utf8(&names).ok()?.split_ascii_whitespace();
        let requested: Vec<_> = snapshot_formats(offered, |name| name, scope)
            .map(str::to_owned)
            .collect();
        let parts = if requested.is_empty() {
            Vec::new()
        } else {
            let Response::Data(parts) = self.formats(
                kind,
                Operation::Read(requested),
                ordered_after_copy,
                deadline,
            ) else {
                return None;
            };
            parts
        };
        Some(PasteFormats { names, parts })
    }

    pub(super) fn formats(
        &mut self,
        kind: ClipboardKind,
        operation: Operation,
        ordered_after_copy: bool,
        deadline: Instant,
    ) -> Response {
        let writing = matches!(operation, Operation::Write(_));
        let index = kind.index();
        if writing {
            self.begin_write(kind);
        }
        if ClipboardError::check_deadline(deadline).is_err() {
            return Response::Failed;
        }
        if !writing {
            match self.use_local_read(kind, ordered_after_copy) {
                Ok(true) => return self.local_formats_before(kind, operation, deadline),
                Ok(false) => {}
                Err(_) => return Response::Failed,
            }
        }
        if let Operation::Write(parts) = &operation
            && parts.len() == 1
            && mime::is_text(&parts[0].0)
        {
            let text = std::str::from_utf8(&parts[0].1).expect("validated text");
            return self
                .set(kind, text, deadline)
                .map(Response::Written)
                .unwrap_or(Response::Failed);
        }
        if self.connect_before(deadline).is_err() {
            return Response::Failed;
        }
        if self.clipboard.is_none() && !writing {
            return self.local_formats_before(kind, operation, deadline);
        }
        let reading = matches!(operation, Operation::Read(_));
        let local_read = (reading && kind == ClipboardKind::Primary).then(|| operation.clone());
        let result = match &mut self.clipboard {
            Some(PlatformClipboard::Process(cb)) => cb.formats(kind, operation, deadline),
            Some(PlatformClipboard::Direct(cb)) => {
                worker_process::native_formats(cb, kind, operation)
            }
            None => Err(ClipboardError::NotSupported),
        };
        let result = self.finish_request(result);
        if reading && result.as_ref().is_ok_and(|parts| !parts.is_empty()) {
            self.fallback[index] = FallbackText::System;
        }
        if writing && result.is_ok() {
            self.fallback[index] = FallbackText::System;
            self.write_outcomes[index] = Some(WriteOutcome::System);
        }
        if !writing && ClipboardError::check_deadline(deadline).is_err() {
            return Response::Failed;
        }
        match result {
            Ok(_) if writing => Response::Written(WriteOutcome::System),
            Ok(data) => Response::Data(data),
            Err(ClipboardError::NotSupported) => match local_read {
                Some(operation) => self.local_formats_before(kind, operation, deadline),
                None => Response::Unsupported,
            },
            Err(_) => Response::Failed,
        }
    }

    fn begin_write(
        &mut self,
        kind: ClipboardKind,
    ) {
        // An expired write must also prevent ordered reads from seeing old
        // contents.
        self.write_outcomes[kind.index()] = Some(WriteOutcome::Failed);
    }

    fn use_local_read(
        &self,
        kind: ClipboardKind,
        ordered_after_copy: bool,
    ) -> Result<bool, ClipboardError> {
        if ordered_after_copy {
            // A recovered backend can hold unrelated data after a local copy.
            match self.write_outcomes[kind.index()] {
                Some(WriteOutcome::Failed) => return Err(ClipboardError::ContentNotAvailable),
                Some(WriteOutcome::LocalOnly) => return Ok(true),
                Some(WriteOutcome::System) | None => {}
            }
        }
        Ok(is_local_selection(kind))
    }

    pub(super) fn fallback_text(
        &self,
        kind: ClipboardKind,
    ) -> Result<String, ClipboardError> {
        match &self.fallback[kind.index()] {
            FallbackText::Empty => Ok(String::new()),
            FallbackText::Local(text) => Ok(text.clone()),
            FallbackText::System => Err(ClipboardError::ContentNotAvailable),
        }
    }

    fn ensure_connected(
        &mut self,
        deadline: Instant,
    ) {
        if self.clipboard.is_none()
            && self
                .retry_at
                .is_none_or(|deadline| Instant::now() >= deadline)
        {
            match PlatformClipboard::open(deadline) {
                Ok(clipboard) => self.clipboard = Some(clipboard),
                Err(error) => {
                    log::debug!("Clipboard unavailable; using the local buffer: {error}");
                    self.retry_at = Some(Instant::now() + RECONNECT_INTERVAL);
                }
            }
        }
    }

    fn connect_before(
        &mut self,
        deadline: Instant,
    ) -> Result<(), ClipboardError> {
        ClipboardError::check_deadline(deadline)?;
        self.ensure_connected(deadline);
        ClipboardError::check_deadline(deadline)
    }

    #[cfg(test)]
    pub(super) fn get(
        &mut self,
        kind: ClipboardKind,
        ordered_after_copy: bool,
    ) -> Result<String, ClipboardError> {
        self.get_before(kind, ordered_after_copy, Instant::now() + REQUEST_TIMEOUT)
    }

    pub(super) fn get_before(
        &mut self,
        kind: ClipboardKind,
        ordered_after_copy: bool,
        deadline: Instant,
    ) -> Result<String, ClipboardError> {
        ClipboardError::check_deadline(deadline)?;
        if self.use_local_read(kind, ordered_after_copy)? {
            return self.fallback_text(kind);
        }
        self.connect_before(deadline)?;
        let result = match &mut self.clipboard {
            Some(PlatformClipboard::Direct(clipboard)) => {
                worker_process::native_get(clipboard, kind)
            }
            Some(PlatformClipboard::Process(clipboard)) => clipboard.get(kind, deadline),
            None => {
                let result = self.fallback_text(kind);
                ClipboardError::check_deadline(deadline)?;
                return result;
            }
        };
        match self.finish_read(kind, result, deadline) {
            Err(ClipboardError::NotSupported) => self.fallback_text(kind),
            result => result,
        }
    }

    pub(super) fn set(
        &mut self,
        kind: ClipboardKind,
        text: &str,
        deadline: Instant,
    ) -> Result<WriteOutcome, ClipboardError> {
        let selection = kind.index();
        self.begin_write(kind);
        ClipboardError::check_deadline(deadline)?;
        if is_local_selection(kind) {
            self.fallback[selection] = FallbackText::Local(text.into());
            self.write_outcomes[selection] = Some(WriteOutcome::LocalOnly);
            return Ok(WriteOutcome::LocalOnly);
        }
        self.connect_before(deadline)?;
        let result = match &mut self.clipboard {
            Some(PlatformClipboard::Direct(clipboard)) => {
                worker_process::native_set(clipboard, kind, text).map(|()| WriteOutcome::System)
            }
            Some(PlatformClipboard::Process(clipboard)) => clipboard
                .set(kind, text, deadline)
                .map(|()| WriteOutcome::System),
            None => Ok(WriteOutcome::LocalOnly),
        };
        let result = match result {
            Err(ClipboardError::NotSupported) => Ok(WriteOutcome::LocalOnly),
            result => result,
        };
        match result {
            Ok(WriteOutcome::LocalOnly) => {
                self.fallback[selection] = FallbackText::Local(text.into());
            }
            Ok(WriteOutcome::System) => {
                self.fallback[selection] = FallbackText::System;
            }
            _ => {}
        }
        self.write_outcomes[selection] =
            Some(result.as_ref().copied().unwrap_or(WriteOutcome::Failed));
        self.finish_request(result)
    }

    pub(super) fn set_primary_before(
        &mut self,
        text: &str,
        deadline: Instant,
    ) {
        if let Err(error) = self.set(ClipboardKind::Primary, text, deadline) {
            log::warn!("could not copy primary selection: {error}");
        }
    }

    pub(super) fn get_image(
        &mut self,
        deadline: Instant,
    ) -> Result<ClipboardImage, ClipboardError> {
        self.connect_before(deadline)?;
        let result = match &mut self.clipboard {
            Some(PlatformClipboard::Direct(clipboard)) => {
                worker_process::native_image(clipboard, ClipboardKind::Clipboard).and_then(
                    |image| {
                        if image.bytes.len() > crate::MAX_CLIPBOARD_IMAGE_BYTES {
                            return Err(ClipboardError::TooLarge);
                        }
                        Ok(ClipboardImage {
                            width: image.width as u32,
                            height: image.height as u32,
                            rgba: image.bytes.into_owned(),
                        })
                    },
                )
            }
            Some(PlatformClipboard::Process(clipboard)) => clipboard.get_image(deadline),
            None => Err(ClipboardError::ContentNotAvailable),
        };
        self.finish_read(ClipboardKind::Clipboard, result, deadline)
    }

    #[cfg(any(target_os = "macos", windows))]
    pub(super) fn get_encoded_image(
        &mut self,
        deadline: Instant,
    ) -> Result<Vec<u8>, ClipboardError> {
        self.connect_before(deadline)?;
        let result = match &mut self.clipboard {
            Some(PlatformClipboard::Process(process)) => process.encoded_image(deadline),
            Some(PlatformClipboard::Direct(_)) => worker_process::encoded_image(),
            None => Err(ClipboardError::ContentNotAvailable),
        };
        self.finish_read(ClipboardKind::Clipboard, result, deadline)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn record_system_image(&mut self) {
        self.fallback[ClipboardKind::Clipboard.index()] = FallbackText::System;
    }

    fn finish_read<T>(
        &mut self,
        kind: ClipboardKind,
        result: Result<T, ClipboardError>,
        deadline: Instant,
    ) -> Result<T, ClipboardError> {
        if result.is_ok() {
            self.fallback[kind.index()] = FallbackText::System;
        }
        let result = self.finish_request(result);
        ClipboardError::check_deadline(deadline)?;
        result
    }

    fn finish_request<T>(
        &mut self,
        result: Result<T, ClipboardError>,
    ) -> Result<T, ClipboardError> {
        if matches!(&self.clipboard, Some(PlatformClipboard::Process(process)) if process.failed())
        {
            self.clipboard = None;
            self.retry_at = Some(Instant::now() + RECONNECT_INTERVAL);
        }
        result
    }
}

fn is_local_selection(kind: ClipboardKind) -> bool {
    !cfg!(target_os = "linux") && kind == ClipboardKind::Primary
}
