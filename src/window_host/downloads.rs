use std::fs;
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

use super::PermissionRequest;
use super::TabId;
use super::WindowHost;
use super::WindowMessage;
use super::show_toast;

static FILE_WRITES: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn download_cleanup_pending() -> bool {
    FILE_WRITES.load(Ordering::Acquire) != 0
}

struct FileWrite;

impl Drop for FileWrite {
    fn drop(&mut self) {
        FILE_WRITES.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct PendingDownload {
    tab_id: TabId,
    approval: Option<Arc<AtomicBool>>,
}

pub(crate) enum SaveOutcome {
    Canceled,
    Saved,
    ConfirmReplace {
        path: PathBuf,
        bytes: Vec<u8>,
        version: FileVersion,
    },
}

pub(crate) struct FileVersion {
    file: same_file::Handle,
    len: u64,
    #[cfg(unix)]
    changed: (i64, i64, i64, i64),
    #[cfg(windows)]
    changed: u64,
}

impl FileVersion {
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::Error::other("The destination is not a regular file"));
        }
        let file = same_file::Handle::from_path(path)?;
        let metadata = file.as_file().metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("The destination is not a regular file"));
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        Ok(Self {
            file,
            len: metadata.len(),
            #[cfg(unix)]
            changed: (
                metadata.ctime(),
                metadata.ctime_nsec(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            ),
            #[cfg(windows)]
            changed: metadata.last_write_time(),
        })
    }

    fn matches(
        &self,
        other: &Self,
    ) -> bool {
        self.file == other.file && self.len == other.len && self.changed == other.changed
    }
}

impl PendingDownload {
    pub(crate) fn cancel_for_tab(
        &mut self,
        tab_id: TabId,
    ) {
        if self.tab_id == tab_id
            && let Some(approval) = self.approval.take()
        {
            approval.store(false, Ordering::Release);
        }
    }
}

impl Drop for PendingDownload {
    fn drop(&mut self) {
        self.cancel_for_tab(self.tab_id);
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

pub(super) fn replace_file(
    host: &mut WindowHost,
    tab_id: TabId,
    path: PathBuf,
    bytes: Vec<u8>,
    version: FileVersion,
) {
    run_save_worker(host, tab_id, move |approval| {
        save_download(path, bytes, Some(version), approval)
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
            proxy.send_event(WindowMessage::DownloadFinished(result));
        });
    match worker {
        Ok(_) => {
            host.modals.pending_download = Some(PendingDownload {
                tab_id,
                approval: Some(approval),
            })
        }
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
    let Some(path) = picker.save_file() else {
        return Ok(SaveOutcome::Canceled);
    };
    if !approval.load(Ordering::Acquire) {
        return Ok(SaveOutcome::Canceled);
    }
    match FileVersion::read(&path) {
        Ok(version) => Ok(SaveOutcome::ConfirmReplace {
            path,
            bytes,
            version,
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            save_download(path, bytes, None, approval)
        }
        Err(error) => Err(error),
    }
}

fn save_download(
    path: PathBuf,
    bytes: Vec<u8>,
    approved_version: Option<FileVersion>,
    approval: &AtomicBool,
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
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(&bytes)?;
    staged.as_file().sync_all()?;
    if let Some(approved) = &approved_version {
        let version = FileVersion::read(&path)?;
        if !approved.matches(&version) {
            return Ok(SaveOutcome::ConfirmReplace {
                path,
                bytes,
                version,
            });
        }
    }
    // Cancellation and the commit compete for the same one-use approval.
    if !approval.swap(false, Ordering::AcqRel) {
        return Ok(SaveOutcome::Canceled);
    }
    // The checked version can still change between the metadata read and
    // rename.
    if approved_version.is_some() {
        staged.persist(&path)?;
    } else {
        staged.persist_noclobber(&path)?;
    }
    Ok(SaveOutcome::Saved)
}

pub(super) fn finish_save(
    host: &mut WindowHost,
    result: io::Result<SaveOutcome>,
) {
    if let Some(download) = host.modals.pending_download.take() {
        match result {
            Ok(SaveOutcome::Saved) => show_toast(host, "File saved".to_owned()),
            Ok(SaveOutcome::ConfirmReplace {
                path,
                bytes,
                version,
            }) if download.approval.is_some() => {
                super::request_permission(
                    host,
                    download.tab_id,
                    PermissionRequest::ReplaceDownload {
                        path,
                        bytes,
                        version,
                    },
                );
            }
            Err(error) if download.approval.is_some() => {
                show_toast(host, format!("Could not save file: {error}"));
            }
            _ => {}
        }
    }
    super::permissions::show_next_permission(host);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receive_save_result(
        events: &std::sync::mpsc::Receiver<crate::app::AppEvent>
    ) -> io::Result<SaveOutcome> {
        let event = events
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let crate::app::AppEvent::Window(_, WindowMessage::DownloadFinished(result)) = event else {
            panic!("expected the save worker result");
        };
        result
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

        let result = receive_save_result(&events);
        assert!(result.is_err());
        finish_save(&mut host, result);
        assert!(host.modals.pending_download.is_none());
        assert!(host.modals.permission_modal.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_picker_result_needs_separate_approval_to_replace_a_file() {
        use super::super::PermissionDecision;
        use super::super::settle_permission_modal;

        let (mut host, events) = super::super::headless_host();
        let id = TabId(1);
        host.input.active_tab = Some(id);
        let terminal = terminal41::test_support::TestTerm::new_80x24().inner;
        let (endpoint, _pty, _reader) = super::super::tests::test_pty(id, terminal, "exec cat");
        endpoint.route.exited.store(true, Ordering::Release);
        host.input.endpoints.insert(id, endpoint);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        fs::write(&path, b"original").unwrap();
        let destination = path.clone();
        run_save_worker(&mut host, id, move |_| {
            Ok(SaveOutcome::ConfirmReplace {
                version: FileVersion::read(&destination)?,
                path: destination,
                bytes: b"replacement".to_vec(),
            })
        });
        finish_save(&mut host, receive_save_result(&events));
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(matches!(
            &host.modals.permission_modal.as_ref().unwrap().request,
            PermissionRequest::ReplaceDownload { path: offered, .. } if offered == &path
        ));

        fs::write(&path, b"intervening save").unwrap();
        settle_permission_modal(&mut host, PermissionDecision::Allow);
        finish_save(&mut host, receive_save_result(&events));
        assert_eq!(fs::read(&path).unwrap(), b"intervening save");
        assert!(host.modals.permission_modal.is_some());

        settle_permission_modal(&mut host, PermissionDecision::Allow);
        finish_save(&mut host, receive_save_result(&events));
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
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
            let mut pending = PendingDownload {
                tab_id: TabId(1),
                approval: Some(approval.clone()),
            };
            pending.cancel_for_tab(TabId(2));
            assert!(approval.load(Ordering::Acquire));
            if close_window {
                drop(pending);
            } else {
                pending.cancel_for_tab(TabId(1));
            }
            assert!(!approval.load(Ordering::Acquire));
        }
    }

    #[test]
    fn save_requires_live_approval_and_does_not_clobber_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        let save = |bytes: &[u8], version, approved| {
            save_download(
                path.clone(),
                bytes.to_vec(),
                version,
                &AtomicBool::new(approved),
            )
        };
        assert!(matches!(
            save(b"canceled", None, false).unwrap(),
            SaveOutcome::Canceled
        ));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(matches!(
            save(b"original", None, true).unwrap(),
            SaveOutcome::Saved
        ));
        assert!(save(b"unapproved", None, true).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let version = FileVersion::read(&path).unwrap();
        assert!(matches!(
            save(b"replacement", Some(version), true).unwrap(),
            SaveOutcome::Saved
        ));
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
    }
}
