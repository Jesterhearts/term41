use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use ashpd::WindowIdentifier;
use ashpd::desktop::Request;
use ashpd::desktop::ResponseError;
use ashpd::desktop::file_chooser::SelectedFiles;
use ashpd::zbus;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::oneshot;
use winit::raw_window_handle::HasDisplayHandle;
use winit::raw_window_handle::HasWindowHandle;
use winit::window::Window;

use super::PICKER_TITLE;

pub(super) struct SavePicker {
    pub(super) parent: Option<Arc<Window>>,
    pub(super) name: String,
}

pub(super) fn pick_destination(
    picker: SavePicker,
    picker_closed: oneshot::Receiver<()>,
) -> io::Result<Option<PathBuf>> {
    runtime41::io_runtime()?.block_on(pick_destination_async(picker, picker_closed))
}

async fn pick_destination_async(
    picker: SavePicker,
    mut picker_closed: oneshot::Receiver<()>,
) -> io::Result<Option<PathBuf>> {
    let connection = tokio::select! {
        biased;
        _ = &mut picker_closed => return Ok(None),
        connection = zbus::Connection::session() => connection,
    };
    let request = match connection {
        Ok(connection) => {
            tokio::select! {
                biased;
                _ = &mut picker_closed => {
                    // ashpd does not return the request handle until the dialog answers.
                    // xdg-desktop-portal closes requests when their D-Bus client disconnects.
                    let _ = tokio::time::timeout(Duration::from_millis(500), connection.close()).await;
                    return Ok(None);
                }
                request = request_portal_save(&picker, connection.clone()) => request,
            }
        }
        Err(error) => Err(error.into()),
    };
    let request = match request {
        Ok(request) => request,
        Err(error) => {
            return pick_with_zenity(&picker.name, picker_closed)
                .await
                .map_err(|zenity_error| {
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

async fn request_portal_save(
    picker: &SavePicker,
    connection: zbus::Connection,
) -> Result<Request<SelectedFiles>, ashpd::Error> {
    // The parent must live until the portal releases its exported handle.
    let identifier = match picker.parent.as_deref() {
        Some(window) => parent_identifier(window).await,
        None => None,
    };
    SelectedFiles::save_file()
        .connection(Some(connection))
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

async fn pick_with_zenity(
    name: &str,
    mut picker_closed: oneshot::Receiver<()>,
) -> io::Result<Option<PathBuf>> {
    if picker_closed.try_recv() != Err(oneshot::error::TryRecvError::Empty) {
        return Ok(None);
    }
    let mut child = Command::new("zenity")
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
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let mut bytes = Vec::new();
    let status = tokio::select! {
        biased;
        _ = &mut picker_closed => {
            child.kill().await?;
            return Ok(None);
        }
        output = async { tokio::try_join!(child.wait(), stdout.read_to_end(&mut bytes)) } => {
            output?.0
        }
    };
    match status.code() {
        Some(0) => {
            let path = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
            if path.is_empty() {
                return Err(io::Error::other("No save location was returned"));
            }
            Ok(Some(PathBuf::from(OsString::from_vec(path.to_vec()))))
        }
        Some(1) => Ok(None),
        _ => Err(io::Error::other(format!("Process ended with {status}"))),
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
