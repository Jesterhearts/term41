#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;

use linux_raw_sys::general as linux;

// The file must be freshly opened. Its read lease lasts until close.
/// Acquire a Linux read lease that lasts until the file is closed.
pub fn acquire(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let owner = linux::f_owner_ex {
        type_: linux::F_OWNER_TID as libc::c_int,
        // SAFETY: gettid has no inputs or caller requirements.
        pid: unsafe { libc::gettid() },
    };
    // F_SETLEASE installs an owner if there is none. Use a thread-directed,
    // default-ignored signal until we can clear the owner. SIGURG is a
    // standard signal, so a full signal queue does not fall back to SIGIO.

    // SAFETY: fd remains open, owner matches F_SETOWN_EX's kernel ABI, and
    // the other commands take integer arguments.
    unsafe {
        if libc::fcntl(fd, linux::F_SETOWN_EX as libc::c_int, &raw const owner) == -1
            || libc::fcntl(fd, linux::F_SETSIG as libc::c_int, libc::SIGURG) == -1
            || libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK as libc::c_int) == -1
        {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETOWN, 0) == -1 {
            let error = io::Error::last_os_error();
            libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK as libc::c_int);
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::mem::MaybeUninit;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::ptr;

    use super::*;

    #[test]
    fn failed_lease_preserves_the_mask_and_pending_signals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let _writer = File::create(&path).unwrap();
        let file = File::open(&path).unwrap();

        for sigio_blocked in [false, true] {
            with_signal_state(sigio_blocked, || {
                let error = acquire(&file).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                assert_signal_state(sigio_blocked);
            });
        }
    }

    #[test]
    fn held_lease_excludes_writers_without_leaving_a_break_signal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "opacity = 0.5").unwrap();
        let open_writer = || {
            OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
        };

        for sigio_blocked in [false, true] {
            with_signal_state(sigio_blocked, || {
                let file = File::open(&path).unwrap();
                acquire(&file).unwrap();
                assert_signal_state(sigio_blocked);
                assert_eq!(open_writer().unwrap_err().kind(), io::ErrorKind::WouldBlock);
                drop(file);
                assert_signal_state(sigio_blocked);
                open_writer().unwrap();
            });
        }
    }

    fn with_signal_state(
        sigio_blocked: bool,
        exercise: impl FnOnce() + Send,
    ) {
        // Use a separate thread so its mask and thread-directed pending
        // signals are discarded on exit, even if the test panics.
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let mut mask = MaybeUninit::<libc::sigset_t>::uninit();
                    unsafe {
                        assert_eq!(libc::sigemptyset(mask.as_mut_ptr()), 0);
                        for signal in [libc::SIGUSR1, libc::SIGURG] {
                            assert_eq!(libc::sigaddset(mask.as_mut_ptr(), signal), 0);
                        }
                        if sigio_blocked {
                            assert_eq!(libc::sigaddset(mask.as_mut_ptr(), libc::SIGIO), 0);
                        }
                        assert_eq!(
                            libc::pthread_sigmask(
                                libc::SIG_SETMASK,
                                mask.as_ptr(),
                                ptr::null_mut()
                            ),
                            0
                        );
                        assert_eq!(libc::raise(libc::SIGUSR1), 0);
                        if sigio_blocked {
                            assert_eq!(libc::raise(libc::SIGIO), 0);
                        }
                    }
                    exercise();
                })
                .join()
                .unwrap();
        });
    }

    fn assert_signal_state(sigio_blocked: bool) {
        let mut mask = MaybeUninit::<libc::sigset_t>::uninit();
        let mut pending = MaybeUninit::<libc::sigset_t>::uninit();
        unsafe {
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_SETMASK, ptr::null(), mask.as_mut_ptr()),
                0
            );
            assert_eq!(libc::sigpending(pending.as_mut_ptr()), 0);
            for (signal, blocked, queued) in [
                (libc::SIGIO, sigio_blocked, sigio_blocked),
                (libc::SIGUSR1, true, true),
                (libc::SIGURG, true, false),
            ] {
                assert_eq!(libc::sigismember(mask.as_ptr(), signal), i32::from(blocked));
                assert_eq!(
                    libc::sigismember(pending.as_ptr(), signal),
                    i32::from(queued)
                );
            }
        }
    }
}
