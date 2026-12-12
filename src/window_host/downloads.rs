use std::io;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use terminal41::ItermDownload;

use super::PermissionRequest;
use super::TabId;
use super::WindowHost;
use super::WindowMessage;
use super::show_toast;

static FILE_WRITES: AtomicUsize = AtomicUsize::new(0);

const DOWNLOAD_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

pub(crate) fn download_cleanup_pending(
    deadline: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if FILE_WRITES.load(Ordering::Acquire) == 0 {
        *deadline = None;
        return false;
    }
    now < *deadline.get_or_insert(now + DOWNLOAD_SHUTDOWN_GRACE)
}

struct FileWrite;

impl Drop for FileWrite {
    fn drop(&mut self) {
        FILE_WRITES.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct PendingDownload {
    tab_id: TabId,
    approval: Arc<AtomicBool>,
}

pub(crate) enum SaveOutcome {
    Canceled,
    Saved(PathBuf),
    ConfirmSaveCopy { path: PathBuf, bytes: Vec<u8> },
}

pub(super) fn cancel_for_tab(
    slot: &mut Option<PendingDownload>,
    tab_id: TabId,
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

pub(super) fn start_save(
    host: &mut WindowHost,
    tab_id: TabId,
    download: ItermDownload,
) {
    let Some(window) = host.window.clone() else {
        show_toast(host, "Could not open the save dialog".to_owned());
        return;
    };
    let name = suggested_name(download.suggested_name.as_deref());
    // AppKit window handles are only available on the window thread.
    let picker = rfd::FileDialog::new()
        .set_parent(window.as_ref())
        .set_title("Save incoming file")
        .set_file_name(name);
    run_save_worker(host, tab_id, move |approval| {
        let result = choose_destination_and_save(picker, download.bytes, approval);
        // The picker holds raw parent handles until it returns.
        drop(window);
        result
    });
}

pub(super) fn save_copy(
    host: &mut WindowHost,
    tab_id: TabId,
    path: PathBuf,
    bytes: Vec<u8>,
) {
    run_save_worker(host, tab_id, move |approval| {
        save_download(path, bytes, true, approval)
    });
}

fn run_save_worker(
    host: &mut WindowHost,
    tab_id: TabId,
    work: impl FnOnce(&AtomicBool) -> io::Result<SaveOutcome> + Send + 'static,
) {
    let approval = Arc::new(AtomicBool::new(true));
    let worker_approval = approval.clone();
    let proxy = host.render.event_proxy.clone();
    let worker = std::thread::Builder::new()
        .name("iterm-download".to_owned())
        .spawn(move || {
            let result =
                catch_unwind(AssertUnwindSafe(|| work(&worker_approval))).unwrap_or_else(|_| {
                    Err(io::Error::other(
                        "The file save worker stopped unexpectedly",
                    ))
                });
            proxy.send_event(WindowMessage::DownloadFinished(worker_approval, result));
        });
    match worker {
        Ok(_) => host.modals.pending_download = Some(PendingDownload { tab_id, approval }),
        Err(error) => show_toast(host, format!("Could not start file save: {error}")),
    }
}

fn choose_destination_and_save(
    picker: rfd::FileDialog,
    bytes: Vec<u8>,
    approval: &AtomicBool,
) -> io::Result<SaveOutcome> {
    if !approval.load(Ordering::Acquire) {
        return Ok(SaveOutcome::Canceled);
    }
    let destination = pick_destination(picker);
    if !approval.load(Ordering::Acquire) {
        return Ok(SaveOutcome::Canceled);
    }
    let Some(path) = destination? else {
        return Ok(SaveOutcome::Canceled);
    };
    save_download(path, bytes, false, approval)
}

#[cfg(not(target_os = "linux"))]
fn pick_destination(picker: rfd::FileDialog) -> io::Result<Option<PathBuf>> {
    Ok(picker.save_file())
}

#[cfg(target_os = "linux")]
pub(crate) fn enable_download_picker_diagnostics() {
    log::set_max_level(log::max_level().max(log::LevelFilter::Error));
}

#[cfg(target_os = "linux")]
fn pick_destination(picker: rfd::FileDialog) -> io::Result<Option<PathBuf>> {
    use tracing_subscriber::layer::SubscriberExt;

    let failed = Arc::new(AtomicBool::new(false));
    let subscriber = tracing_subscriber::registry().with(PickerFailure(failed.clone()));
    let path = tracing::subscriber::with_default(subscriber, || picker.save_file());
    if path.is_none() && failed.load(Ordering::Relaxed) {
        return Err(io::Error::other(
            "Save dialog unavailable. Install Zenity or enable the file chooser portal.",
        ));
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
struct PickerFailure(Arc<AtomicBool>);

#[cfg(target_os = "linux")]
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PickerFailure {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != tracing::Level::ERROR {
            return;
        }

        struct LogTarget(bool);
        impl tracing::field::Visit for LogTarget {
            fn record_debug(
                &mut self,
                _: &tracing::field::Field,
                _: &dyn std::fmt::Debug,
            ) {
            }

            fn record_str(
                &mut self,
                field: &tracing::field::Field,
                value: &str,
            ) {
                if field.name() == "log.target" && value == "rfd::backend::xdg_desktop_portal" {
                    self.0 = true;
                }
            }
        }

        let mut target = LogTarget(false);
        event.record(&mut target);
        if target.0 {
            self.0.store(true, Ordering::Relaxed);
        }
    }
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

pub(super) fn finish_save(
    host: &mut WindowHost,
    approval: &Arc<AtomicBool>,
    result: io::Result<SaveOutcome>,
) {
    if host
        .modals
        .pending_download
        .as_ref()
        .is_none_or(|pending| !Arc::ptr_eq(&pending.approval, approval))
    {
        if let Ok(SaveOutcome::Saved(path)) = result {
            show_toast(host, format!("File saved to {}", path.display()));
        }
        return;
    }
    if let Some(download) = host.modals.pending_download.take() {
        match result {
            Ok(SaveOutcome::Saved(path)) => {
                show_toast(host, format!("File saved to {}", path.display()));
            }
            Ok(SaveOutcome::ConfirmSaveCopy { path, bytes }) => {
                super::request_permission(
                    host,
                    download.tab_id,
                    PermissionRequest::SaveDownloadCopy { path, bytes },
                );
            }
            Err(error) => {
                show_toast(host, format!("Could not save file: {error}"));
            }
            _ => {}
        }
    }
    super::permissions::show_next_permission(host);
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn receive_save_result(
        events: &std::sync::mpsc::Receiver<crate::app::AppEvent>
    ) -> (Arc<AtomicBool>, io::Result<SaveOutcome>) {
        let event = events
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let crate::app::AppEvent::Window(_, WindowMessage::DownloadFinished(approval, result)) =
            event
        else {
            panic!("expected the save worker result");
        };
        (approval, result)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_picker_failure_is_not_a_cancel() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        use tracing_subscriber::util::SubscriberInitExt;

        const CHILD_MODE: &str = "TERM41_PICKER_TEST_CHILD";
        if let Some(mode) = std::env::var_os(CHILD_MODE) {
            tracing_subscriber::fmt()
                .with_max_level(tracing_subscriber::filter::LevelFilter::OFF)
                .finish()
                .init();
            enable_download_picker_diagnostics();

            let (mut host, events) = super::super::headless_host();
            let id = TabId(1);
            host.input.active_tab = Some(id);
            run_save_worker(&mut host, id, |approval| {
                choose_destination_and_save(
                    rfd::FileDialog::new().set_file_name("download"),
                    b"incoming".to_vec(),
                    approval,
                )
            });
            let (approval, result) = receive_save_result(&events);
            if mode == "missing" {
                assert!(result.is_err());
                finish_save(&mut host, &approval, result);
                let state = host.render.input_state.lock();
                assert!(state.toast.as_ref().unwrap().text.contains("Zenity"));
            } else {
                assert!(matches!(result, Ok(SaveOutcome::Canceled)));
                finish_save(&mut host, &approval, result);
                assert!(host.render.input_state.lock().toast.is_none());
            }
            assert!(host.modals.pending_download.is_none());
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let zenity = directory.path().join("zenity");
        for mode in ["missing", "cancel"] {
            if mode == "cancel" {
                fs::write(&zenity, b"#!/bin/sh\nexit 1\n").unwrap();
                fs::set_permissions(&zenity, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "window_host::downloads::tests::linux_picker_failure_is_not_a_cancel",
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
                usize::from(mode == "cancel")
            );
        }
    }

    #[test]
    fn a_failed_worker_releases_the_permission_queue() {
        let (mut host, events) = super::super::headless_host();
        let id = TabId(1);
        host.input.active_tab = Some(id);
        run_save_worker(&mut host, id, |_| panic!("test worker failure"));
        super::super::request_permission(
            &mut host,
            id,
            PermissionRequest::OpenLink("https://example.org".to_owned()),
        );
        assert!(host.modals.permission_modal.is_none());

        let (approval, result) = receive_save_result(&events);
        assert!(result.is_err());
        finish_save(&mut host, &approval, result);
        assert!(host.modals.pending_download.is_none());
        assert!(host.modals.permission_modal.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_file_requires_approval_to_save_a_copy() {
        use super::super::PermissionDecision;
        use super::super::settle_permission_modal;

        let (mut host, events) = super::super::headless_host();
        let id = TabId(1);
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
        run_save_worker(&mut host, id, move |approval| {
            save_download(destination, b"incoming".to_vec(), false, approval)
        });
        let (approval, result) = receive_save_result(&events);
        finish_save(&mut host, &approval, result);
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(matches!(
            &host.modals.permission_modal.as_ref().unwrap().request,
            PermissionRequest::SaveDownloadCopy { path: offered, .. } if offered == &path
        ));

        fs::write(&path, b"intervening save").unwrap();
        fs::write(dir.path().join("download (1)"), b"another file").unwrap();
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        let (approval, result) = receive_save_result(&events);
        let expected_copy = dir.path().join("download (2)");
        assert!(matches!(&result, Ok(SaveOutcome::Saved(copy)) if copy == &expected_copy));
        finish_save(&mut host, &approval, result);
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
                tab_id: TabId(1),
                approval: approval.clone(),
            });
            cancel_for_tab(&mut pending, TabId(2));
            assert!(approval.load(Ordering::Acquire));
            if close_window {
                drop(pending);
            } else {
                cancel_for_tab(&mut pending, TabId(1));
            }
            assert!(!approval.load(Ordering::Acquire));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_canceled_save_does_not_hold_the_next_tabs_permission_prompt() {
        use std::sync::mpsc;

        let (mut host, events) = super::super::headless_host();
        let old = TabId(1);
        let new = TabId(2);
        let terminal = || terminal41::test_support::TestTerm::new_80x24().inner;
        let (old_endpoint, _old_pty, _old_reader) =
            super::super::test_support::test_pty(old, terminal(), "exec cat");
        let (new_endpoint, _new_pty, _new_reader) =
            super::super::test_support::test_pty(new, terminal(), "exec cat");
        host.input.endpoints.insert(old, old_endpoint);
        host.input.endpoints.insert(new, new_endpoint);
        host.input.active_tab = Some(old);
        let (resume, waiting) = mpsc::channel();
        run_save_worker(&mut host, old, move |approval| {
            waiting.recv().unwrap();
            assert!(!approval.load(Ordering::Acquire));
            Ok(SaveOutcome::Canceled)
        });
        super::super::events::activate_input_tab(&mut host, Some(new));
        super::super::request_permission(
            &mut host,
            new,
            PermissionRequest::ItermDownload(ItermDownload {
                suggested_name: None,
                bytes: vec![1],
            }),
        );
        assert_eq!(host.modals.permission_modal.as_ref().unwrap().tab_id, new);
        assert!(host.modals.pending_download.is_none());
        let (resume_new, wait_new) = mpsc::channel();
        run_save_worker(&mut host, new, move |approval| {
            wait_new.recv().unwrap();
            assert!(approval.load(Ordering::Acquire));
            Ok(SaveOutcome::Canceled)
        });
        resume.send(()).unwrap();
        let (old_approval, result) = receive_save_result(&events);
        finish_save(&mut host, &old_approval, result);
        assert_eq!(host.modals.pending_download.as_ref().unwrap().tab_id, new);
        resume_new.send(()).unwrap();
        let (approval, result) = receive_save_result(&events);
        finish_save(&mut host, &approval, result);
        assert!(host.modals.pending_download.is_none());
    }

    #[test]
    fn a_closed_window_can_abandon_a_blocked_save_without_committing() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        let (mut host, events) = super::super::headless_host();
        let (blocked, writer_blocked) = mpsc::channel();
        let (resume, writer_resume) = mpsc::channel();
        let destination = path.clone();
        run_save_worker(&mut host, TabId(1), move |approval| {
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
        let now = Instant::now();
        let mut deadline = None;
        assert!(download_cleanup_pending(&mut deadline, now));
        assert!(!download_cleanup_pending(
            &mut deadline,
            now + DOWNLOAD_SHUTDOWN_GRACE
        ));
        resume.send(()).unwrap();
        assert!(matches!(
            receive_save_result(&events).1.unwrap(),
            SaveOutcome::Canceled
        ));
        assert!(!path.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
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
