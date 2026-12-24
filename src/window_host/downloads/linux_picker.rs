use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use ashpd::WindowIdentifier;
use ashpd::desktop::Request;
use ashpd::desktop::ResponseError;
use ashpd::desktop::file_chooser::SelectedFiles;
use winit::raw_window_handle::HasDisplayHandle;
use winit::raw_window_handle::HasWindowHandle;
use winit::window::Window;

use super::PICKER_TITLE;

pub(super) struct SavePicker {
    pub(super) parent: Option<Arc<Window>>,
    pub(super) name: String,
}

pub(super) fn pick_destination(picker: SavePicker) -> io::Result<Option<PathBuf>> {
    let request = runtime41::io_runtime()?.block_on(request_portal_save(&picker));
    let request = match request {
        Ok(request) => request,
        Err(error) => {
            return pick_with_zenity(&picker.name).map_err(|zenity_error| {
                io::Error::other(format!(
                    "File chooser portal failed ({error}); Zenity failed ({zenity_error})"
                ))
            });
        }
    };
    let selection = match request.response() {
        Ok(selection) => selection,
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Ok(None),
        Err(error) => return Err(io::Error::other(error)),
    };
    let uri = selection
        .uris()
        .first()
        .ok_or_else(|| io::Error::other("The file chooser returned no save location"))?;
    local_path(uri.as_str()).map(Some)
}

async fn request_portal_save(picker: &SavePicker) -> Result<Request<SelectedFiles>, ashpd::Error> {
    // The parent must live until the portal releases its exported handle.
    let identifier = match picker.parent.as_deref() {
        Some(window) => parent_identifier(window).await,
        None => None,
    };
    SelectedFiles::save_file()
        .identifier(identifier)
        .title(PICKER_TITLE)
        .current_name(picker.name.as_str())
        .send()
        .await
}

async fn parent_identifier(window: &Window) -> Option<WindowIdentifier> {
    let handle = window.window_handle().ok()?.as_raw();
    let display = window.display_handle().ok().map(|handle| handle.as_raw());
    WindowIdentifier::from_raw_handle(&handle, display.as_ref()).await
}

fn local_path(uri: &str) -> io::Result<PathBuf> {
    let path = uri
        .strip_prefix("file://")
        .filter(|path| path.starts_with('/'))
        .ok_or_else(|| io::Error::other("The file chooser returned a nonlocal save location"))?;
    let bytes = percent_encoding::percent_decode_str(path).collect::<Vec<_>>();
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn pick_with_zenity(name: &str) -> io::Result<Option<PathBuf>> {
    let output = Command::new("zenity")
        .args([
            "--no-markup",
            "--title",
            PICKER_TITLE,
            "--filename",
            name,
            "--file-selection",
            "--save",
            "--confirm-overwrite",
        ])
        .output()?;
    match output.status.code() {
        Some(0) => {
            let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
            if path.is_empty() {
                return Err(io::Error::other("No save location was returned"));
            }
            Ok(Some(PathBuf::from(OsString::from_vec(path.to_vec()))))
        }
        Some(1) => Ok(None),
        _ => Err(io::Error::other(format!(
            "Process ended with {}",
            output.status
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_paths_preserve_escaped_filename_bytes() {
        assert_eq!(
            local_path("file:///tmp/name%20%23%FF").unwrap(),
            PathBuf::from(OsString::from_vec(b"/tmp/name #\xff".to_vec()))
        );
        assert!(local_path("https://example.org/download").is_err());
        assert!(local_path("file://remote/tmp/download").is_err());
    }
}
