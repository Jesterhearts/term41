use std::io;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use terminal41::ItermDownload;
use tokio::sync::oneshot;

use super::PermissionRequest;
use super::ViewId;
use super::WindowHost;
use super::WindowMessage;
use crate::window_host::interaction::show_toast;

#[cfg(target_os = "linux")]
mod linux_picker;
#[cfg(target_os = "linux")]
use linux_picker::SavePicker;
#[cfg(target_os = "linux")]
use linux_picker::pick_destination;
#[cfg(not(target_os = "linux"))]
use rfd::FileDialog as SavePicker;

const PICKER_TITLE: &str = "Save incoming file";
static FILE_WRITES: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn downloads_in_progress() -> bool {
    FILE_WRITES.load(Ordering::Acquire) != 0
}

struct FileWrite;

impl Drop for FileWrite {
    fn drop(&mut self) {
        FILE_WRITES.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct PendingDownload {
    tab_id: ViewId,
    approval: Arc<AtomicBool>,
    _picker_open: oneshot::Sender<()>,
}

pub(crate) enum SaveOutcome {
    Canceled,
    Saved(PathBuf),
    ConfirmSaveCopy { path: PathBuf, bytes: Vec<u8> },
}

pub(super) fn cancel_for_tab(
    slot: &mut Option<PendingDownload>,
    tab_id: ViewId,
) {
    if slot
        .as_ref()
        .is_some_and(|pending| pending.tab_id == tab_id)
    {
        *slot = None;
    }
}

impl Drop for PendingDownload {
    fn drop(&mut self) {
        self.approval.store(false, Ordering::Release);
    }
}

fn suggested_name(name: Option<&str>) -> String {
    let name = name.unwrap_or_default();
    let basename = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let safe: String = basename
        .chars()
        .take(60)
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, ' ' | '.' | '_' | '-' | '(' | ')') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_matches([' ', '.']);
    let stem = safe.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|tail| {
                let mut chars = tail.chars();
                matches!(
                    chars.next(),
                    Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
                ) && chars.next().is_none()
            });
    if safe.is_empty() || reserved {
        "Unnamed file".to_owned()
    } else {
        safe.to_owned()
    }
}

pub(super) fn permission_details(download: &ItermDownload) -> String {
    let name = suggested_name(download.suggested_name.as_deref());
    let size = download.bytes.len();
    let unit = if size == 1 { "byte" } else { "bytes" };
    format!("Save incoming file?\n{name} ({size} {unit})")
}

pub(super) fn save_copy_permission_details(path: &Path) -> String {
    let path = super::permissions::escape_debug_inline(&path.to_string_lossy());
    format!("Save a numbered copy?\n{path}")
}

pub(super) fn start_save(
    host: &mut WindowHost,
    tab_id: ViewId,
    download: ItermDownload,
) {
    let Some(window) = host.window.clone() else {
        show_toast(host, "Could not open the save dialog".to_owned());
        return;
    };
    let name = suggested_name(download.suggested_name.as_deref());
    #[cfg(target_os = "linux")]
    let picker = SavePicker {
        parent: Some(window),
        name,
    };
    // AppKit window handles are only available on the window thread.
    #[cfg(not(target_os = "linux"))]
    let picker = SavePicker::new()
        .set_parent(window.as_ref())
        .set_title(PICKER_TITLE)
        .set_file_name(name);
    run_save_worker(host, tab_id, move |approval, picker_closed| {
        let result = choose_destination_and_save(picker, download.bytes, approval, picker_closed);
        // The picker holds raw parent handles until it returns.
        #[cfg(not(target_os = "linux"))]
        drop(window);
        result
    });
}

pub(super) fn save_copy(
    host: &mut WindowHost,
    tab_id: ViewId,
    path: PathBuf,
    bytes: Vec<u8>,
) {
    run_save_worker(host, tab_id, move |approval, _| {
        save_download(path, bytes, true, approval)
    });
}

fn run_save_worker(
    host: &mut WindowHost,
    tab_id: ViewId,
    work: impl FnOnce(&AtomicBool, oneshot::Receiver<()>) -> io::Result<SaveOutcome> + Send + 'static,
) {
    let approval = Arc::new(AtomicBool::new(true));
    let worker_approval = approval.clone();
    let (picker_open, picker_closed) = oneshot::channel();
    let proxy = host.render.event_proxy.clone();
    let worker = runtime41::spawn_blocking(move || {
        let result = catch_unwind(AssertUnwindSafe(|| work(&worker_approval, picker_closed)))
            .unwrap_or_else(|_| {
                Err(io::Error::other(
                    "The file save worker stopped unexpectedly",
                ))
            });
        proxy.send_event(WindowMessage::DownloadFinished(worker_approval, result));
    });
    match worker {
        Ok(_) => {
            host.modals.pending_download = Some(PendingDownload {
                tab_id,
                approval,
                _picker_open: picker_open,
            })
        }
        Err(error) => show_toast(host, format!("Could not start file save: {error}")),
    }
}

fn choose_destination_and_save(
    picker: SavePicker,
    bytes: Vec<u8>,
    approval: &AtomicBool,
    picker_closed: oneshot::Receiver<()>,
) -> io::Result<SaveOutcome> {
    if !approval.load(Ordering::Acquire) {
        return Ok(SaveOutcome::Canceled);
    }
    let destination = pick_destination(picker, picker_closed);
    if !approval.load(Ordering::Acquire) {
        return Ok(SaveOutcome::Canceled);
    }
    let Some(path) = destination? else {
        return Ok(SaveOutcome::Canceled);
    };
    save_download(path, bytes, false, approval)
}

#[cfg(not(target_os = "linux"))]
fn pick_destination(
    picker: SavePicker,
    _: oneshot::Receiver<()>,
) -> io::Result<Option<PathBuf>> {
    Ok(picker.save_file())
}

fn save_download(
    path: PathBuf,
    bytes: Vec<u8>,
    save_copy: bool,
    approval: &AtomicBool,
) -> io::Result<SaveOutcome> {
    save_staged_download(path, bytes, save_copy, approval, |staged, bytes| {
        staged.write_all(bytes)?;
        staged.as_file().sync_all()
    })
}

fn save_staged_download(
    path: PathBuf,
    bytes: Vec<u8>,
    save_copy: bool,
    approval: &AtomicBool,
    stage: impl FnOnce(&mut tempfile::NamedTempFile, &[u8]) -> io::Result<()>,
) -> io::Result<SaveOutcome> {
    FILE_WRITES.fetch_add(1, Ordering::AcqRel);
    let _file_write = FileWrite;
    if !approval.load(Ordering::Acquire) {
        return Ok(SaveOutcome::Canceled);
    }
    let parent = path
        .parent()
        .filter(|_| path.is_absolute())
        .ok_or_else(|| io::Error::other("The save location is not an absolute path"))?;
    if !save_copy {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                return Ok(if approval.swap(false, Ordering::AcqRel) {
                    SaveOutcome::ConfirmSaveCopy { path, bytes }
                } else {
                    SaveOutcome::Canceled
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let mut staged = tempfile::Builder::new()
        .prefix(".term41-download-")
        .tempfile_in(parent)?;
    stage(&mut staged, &bytes)?;
    // Cancellation and the commit compete for the same one-use approval.
    if !approval.swap(false, Ordering::AcqRel) {
        return Ok(SaveOutcome::Canceled);
    }
    if !save_copy {
        return match staged.persist_noclobber(&path) {
            Ok(_) => Ok(SaveOutcome::Saved(path)),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                Ok(SaveOutcome::ConfirmSaveCopy { path, bytes })
            }
            Err(error) => Err(error.into()),
        };
    }

    let stem = path
        .file_stem()
        .ok_or_else(|| io::Error::other("Missing file name"))?;
    for number in 1..=1000 {
        let mut name = stem.to_os_string();
        name.push(format!(" ({number})"));
        if let Some(extension) = path.extension() {
            name.push(".");
            name.push(extension);
        }
        let copy = parent.join(name);
        match staged.persist_noclobber(&copy) {
            Ok(_) => return Ok(SaveOutcome::Saved(copy)),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                staged = error.file;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "No unused file name for the copy",
    ))
}

pub(super) enum SaveFollowup {
    AdvanceModals,
    ConfirmCopy(ViewId, PermissionRequest),
}

pub(super) fn finish_save(
    host: &mut WindowHost,
    approval: &Arc<AtomicBool>,
    result: io::Result<SaveOutcome>,
) -> Option<SaveFollowup> {
    let Some(download) = host
        .modals
        .pending_download
        .take_if(|pending| Arc::ptr_eq(&pending.approval, approval))
    else {
        if let Ok(SaveOutcome::Saved(path)) = result {
            show_toast(host, format!("File saved to {}", path.display()));
        }
        return None;
    };
    match result {
        Ok(SaveOutcome::Saved(path)) => {
            show_toast(host, format!("File saved to {}", path.display()));
        }
        Ok(SaveOutcome::ConfirmSaveCopy { path, bytes }) => {
            return Some(SaveFollowup::ConfirmCopy(
                download.tab_id,
                PermissionRequest::SaveDownloadCopy { path, bytes },
            ));
        }
        Err(error) => show_toast(host, format!("Could not save file: {error}")),
        Ok(SaveOutcome::Canceled) => {}
    }
    Some(SaveFollowup::AdvanceModals)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;
    use std::time::Duration;
    #[cfg(target_os = "linux")]
    use std::time::Instant;

    use super::*;

    fn receive_save_result(
        events: &std::sync::mpsc::Receiver<crate::app_events::AppEvent>
    ) -> (Arc<AtomicBool>, io::Result<SaveOutcome>) {
        let event = events
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let crate::app_events::AppEvent::Window(
            _,
            WindowMessage::DownloadFinished(approval, result),
        ) = event
        else {
            panic!("expected the save worker result");
        };
        (approval, result)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_picker_distinguishes_failure_cancellation_and_selection() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        use tracing_subscriber::util::SubscriberInitExt;

        const CHILD_MODE: &str = "TERM41_PICKER_TEST_CHILD";
        if let Some(mode) = std::env::var_os(CHILD_MODE) {
            tracing_subscriber::fmt()
                .with_max_level(tracing_subscriber::filter::LevelFilter::OFF)
                .finish()
                .init();

            let (mut host, events) = super::super::headless_host();
            let id = ViewId(1);
            host.input.active_tab = Some(id);
            run_save_worker(&mut host, id, |approval, picker_closed| {
                choose_destination_and_save(
                    SavePicker {
                        parent: None,
                        name: "download".to_owned(),
                    },
                    b"incoming".to_vec(),
                    approval,
                    picker_closed,
                )
            });
            let revoked_pid = if mode == "revoked" {
                let deadline = Instant::now() + Duration::from_secs(5);
                let pid = loop {
                    if let Ok(contents) = fs::read_to_string("picker.pid")
                        && let Ok(pid) = contents.trim().parse::<u32>()
                    {
                        break pid;
                    }
                    assert!(Instant::now() < deadline, "Zenity did not start");
                    std::thread::sleep(Duration::from_millis(10));
                };
                cancel_for_tab(&mut host.modals.pending_download, id);
                Some(pid)
            } else {
                None
            };
            let (approval, result) = receive_save_result(&events);
            match mode.to_str().unwrap() {
                "missing" | "failed" => {
                    assert!(result.is_err());
                    host.handle_message(WindowMessage::DownloadFinished(approval, result))
                        .unwrap();
                    let state = host.render.input_state.lock();
                    assert!(state.toast.as_ref().unwrap().text.contains("Zenity"));
                }
                "cancel" | "revoked" => {
                    assert!(matches!(result, Ok(SaveOutcome::Canceled)));
                    host.handle_message(WindowMessage::DownloadFinished(approval, result))
                        .unwrap();
                    assert!(host.render.input_state.lock().toast.is_none());
                    if let Some(pid) = revoked_pid {
                        assert!(!PathBuf::from(format!("/proc/{pid}")).exists());
                    }
                }
                "saved" => {
                    let path = std::env::current_dir().unwrap().join("download");
                    assert!(matches!(&result, Ok(SaveOutcome::Saved(saved)) if saved == &path));
                    host.handle_message(WindowMessage::DownloadFinished(approval, result))
                        .unwrap();
                    assert_eq!(fs::read(path).unwrap(), b"incoming");
                }
                _ => panic!("unexpected picker test mode: {mode:?}"),
            }
            assert!(host.modals.pending_download.is_none());
            return;
        }

        for (mode, script, expected_files) in [
            ("missing", None, 0),
            ("cancel", Some("#!/bin/sh\nexit 1\n"), 1),
            ("failed", Some("#!/bin/sh\nexit 255\n"), 1),
            (
                "revoked",
                Some("#!/bin/sh\nprintf '%s\\n' \"$$\" > picker.pid\nexec /bin/sleep 10\n"),
                2,
            ),
            (
                "saved",
                Some("#!/bin/sh\nprintf '%s/download\\n' \"$PWD\"\n"),
                2,
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let zenity = directory.path().join("zenity");
            if let Some(script) = script {
                fs::write(&zenity, script).unwrap();
                fs::set_permissions(&zenity, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "window_host::downloads::tests::linux_picker_distinguishes_failure_cancellation_and_selection",
                ])
                .env(CHILD_MODE, mode)
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
                .env("PATH", directory.path())
                .current_dir(directory.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert_eq!(
                fs::read_dir(directory.path()).unwrap().count(),
                expected_files
            );
        }
    }

    #[test]
    fn a_failed_worker_releases_the_permission_queue() {
        let (mut host, events) = super::super::headless_host();
        let id = ViewId(1);
        host.input.active_tab = Some(id);
        run_save_worker(&mut host, id, |_, _| panic!("test worker failure"));
        crate::window_host::permission_dispatch::request_permission(
            &mut host,
            id,
            PermissionRequest::OpenLink("https://example.org".to_owned()),
        );
        crate::window_host::modals::advance_pending_modals(&mut host);
        assert!(host.modals.permissions.active().is_none());
        assert_eq!(host.modals.permissions.queued().len(), 1);

        let (approval, result) = receive_save_result(&events);
        assert!(result.is_err());
        host.handle_message(WindowMessage::DownloadFinished(approval, result))
            .unwrap();
        assert!(host.modals.pending_download.is_none());
        assert!(host.modals.permissions.active().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_file_requires_approval_to_save_a_copy() {
        use super::super::PermissionDecision;
        use crate::window_host::permission_dispatch::settle_permission_modal;

        let (mut host, events) = super::super::headless_host();
        let id = ViewId(1);
        host.input.active_tab = Some(id);
        let terminal = terminal41::test_support::TestTerm::new_80x24().inner;
        let (endpoint, _pty, _reader) =
            super::super::test_support::test_pty(id, terminal, "exec cat");
        endpoint.route.exited.store(true, Ordering::Release);
        host.input.endpoints.insert(id, endpoint);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        fs::write(&path, b"original").unwrap();
        let destination = path.clone();
        run_save_worker(&mut host, id, move |approval, _| {
            save_download(destination, b"incoming".to_vec(), false, approval)
        });
        let (approval, result) = receive_save_result(&events);
        host.handle_message(WindowMessage::DownloadFinished(approval, result))
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(matches!(
            &host.modals.permissions.active().as_ref().unwrap().request,
            PermissionRequest::SaveDownloadCopy { path: offered, .. } if offered == &path
        ));

        fs::write(&path, b"intervening save").unwrap();
        fs::write(dir.path().join("download (1)"), b"another file").unwrap();
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        let (approval, result) = receive_save_result(&events);
        let expected_copy = dir.path().join("download (2)");
        assert!(matches!(&result, Ok(SaveOutcome::Saved(copy)) if copy == &expected_copy));
        host.handle_message(WindowMessage::DownloadFinished(approval, result))
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"intervening save");
        assert_eq!(
            fs::read(dir.path().join("download (1)")).unwrap(),
            b"another file"
        );
        assert_eq!(fs::read(expected_copy).unwrap(), b"incoming");
    }

    #[test]
    fn sender_name_cannot_supply_a_path_or_controls() {
        assert_eq!(suggested_name(Some("../../notes.txt")), "notes.txt");
        assert_eq!(suggested_name(Some("C:\\temp\\bad\nname")), "bad_name");
        assert_eq!(suggested_name(Some("..")), "Unnamed file");
        assert_eq!(suggested_name(Some("NUL.txt")), "Unnamed file");
    }

    #[test]
    fn leaving_the_owning_tab_or_window_revokes_the_save() {
        for close_window in [false, true] {
            let approval = Arc::new(AtomicBool::new(true));
            let mut pending = Some(PendingDownload {
                tab_id: ViewId(1),
                approval: approval.clone(),
                _picker_open: oneshot::channel().0,
            });
            cancel_for_tab(&mut pending, ViewId(2));
            assert!(approval.load(Ordering::Acquire));
            if close_window {
                drop(pending);
            } else {
                cancel_for_tab(&mut pending, ViewId(1));
            }
            assert!(!approval.load(Ordering::Acquire));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_canceled_save_does_not_hold_the_next_tabs_permission_prompt() {
        let (mut host, events) = super::super::headless_host();
        let old = ViewId(1);
        let new = ViewId(2);
        let terminal = || terminal41::test_support::TestTerm::new_80x24().inner;
        let (old_endpoint, _old_pty, _old_reader) =
            super::super::test_support::test_pty(old, terminal(), "exec cat");
        let (new_endpoint, _new_pty, _new_reader) =
            super::super::test_support::test_pty(new, terminal(), "exec cat");
        host.input.endpoints.insert(old, old_endpoint);
        host.input.endpoints.insert(new, new_endpoint);
        host.input.active_tab = Some(old);
        let (resume, waiting) = mpsc::channel();
        run_save_worker(&mut host, old, move |approval, _| {
            waiting.recv().unwrap();
            assert!(!approval.load(Ordering::Acquire));
            Ok(SaveOutcome::Canceled)
        });
        super::super::events::activate_input_tab(&mut host, Some(new));
        crate::window_host::permission_dispatch::request_permission(
            &mut host,
            new,
            PermissionRequest::ItermDownload(ItermDownload {
                suggested_name: None,
                bytes: vec![1],
            }),
        );
        assert_eq!(
            host.modals.permissions.active().as_ref().unwrap().tab_id,
            new
        );
        assert!(host.modals.pending_download.is_none());
        let (resume_new, wait_new) = mpsc::channel();
        run_save_worker(&mut host, new, move |approval, _| {
            wait_new.recv().unwrap();
            assert!(approval.load(Ordering::Acquire));
            Ok(SaveOutcome::Canceled)
        });
        resume.send(()).unwrap();
        let (old_approval, result) = receive_save_result(&events);
        host.handle_message(WindowMessage::DownloadFinished(old_approval, result))
            .unwrap();
        assert_eq!(host.modals.pending_download.as_ref().unwrap().tab_id, new);
        resume_new.send(()).unwrap();
        let (approval, result) = receive_save_result(&events);
        host.handle_message(WindowMessage::DownloadFinished(approval, result))
            .unwrap();
        assert!(host.modals.pending_download.is_none());
    }

    #[test]
    fn a_closed_window_can_abandon_a_blocked_save_without_committing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        let (mut host, events) = super::super::headless_host();
        let (blocked, writer_blocked) = mpsc::channel();
        let (resume, writer_resume) = mpsc::channel();
        let destination = path.clone();
        run_save_worker(&mut host, ViewId(1), move |approval, _| {
            save_staged_download(
                destination,
                b"incoming".to_vec(),
                false,
                approval,
                |staged, bytes| {
                    blocked.send(()).unwrap();
                    writer_resume.recv().unwrap();
                    staged.write_all(bytes)
                },
            )
        });
        writer_blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(host);
        assert!(downloads_in_progress());
        resume.send(()).unwrap();
        assert!(matches!(
            receive_save_result(&events).1.unwrap(),
            SaveOutcome::Canceled
        ));
        assert!(!path.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_existing_destination_does_not_stage_the_download() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        fs::write(&path, b"original").unwrap();
        let approval = AtomicBool::new(true);
        let outcome = save_staged_download(
            path.clone(),
            b"incoming".to_vec(),
            false,
            &approval,
            |_, _| panic!("an existing destination should skip staging"),
        )
        .unwrap();
        assert!(matches!(
            outcome,
            SaveOutcome::ConfirmSaveCopy { path: found, bytes }
                if found == path && bytes == b"incoming"
        ));
        assert!(!approval.load(Ordering::Acquire));
        assert_eq!(fs::read(path).unwrap(), b"original");
    }

    #[test]
    fn a_destination_created_while_staging_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        let outcome = save_staged_download(
            path.clone(),
            b"incoming".to_vec(),
            false,
            &AtomicBool::new(true),
            |staged, bytes| {
                staged.write_all(bytes)?;
                fs::write(&path, b"racing save")
            },
        )
        .unwrap();
        assert!(matches!(outcome, SaveOutcome::ConfirmSaveCopy { .. }));
        assert_eq!(fs::read(path).unwrap(), b"racing save");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn save_requires_live_approval_and_does_not_clobber_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        let save = |bytes: &[u8], copy, approved| {
            save_download(
                path.clone(),
                bytes.to_vec(),
                copy,
                &AtomicBool::new(approved),
            )
        };
        assert!(matches!(
            save(b"canceled", false, false).unwrap(),
            SaveOutcome::Canceled
        ));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(matches!(
            save(b"original", false, true).unwrap(),
            SaveOutcome::Saved(saved) if saved == path
        ));
        assert!(matches!(
            save(b"new", false, true).unwrap(),
            SaveOutcome::ConfirmSaveCopy { .. }
        ));
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let first_copy = dir.path().join("download (1)");
        let second_copy = dir.path().join("download (2)");
        fs::write(&path, b"intervening edit").unwrap();
        fs::write(&first_copy, b"existing copy").unwrap();
        assert!(matches!(
            save(b"new", true, true).unwrap(),
            SaveOutcome::Saved(saved) if saved == second_copy
        ));
        assert_eq!(fs::read(path).unwrap(), b"intervening edit");
        assert_eq!(fs::read(first_copy).unwrap(), b"existing copy");
        assert_eq!(fs::read(second_copy).unwrap(), b"new");
    }
}
