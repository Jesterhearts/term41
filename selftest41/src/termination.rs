use std::io;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::LazyLock;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use rustix::event::PollFd;
#[cfg(unix)]
use rustix::event::Timespec;

#[cfg(unix)]
static REQUESTED: LazyLock<Arc<AtomicBool>> = LazyLock::new(Arc::default);

pub fn install() -> io::Result<()> {
    #[cfg(unix)]
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&REQUESTED))?;
    Ok(())
}

pub fn requested() -> bool {
    #[cfg(unix)]
    return REQUESTED.load(Ordering::Relaxed);
    #[cfg(not(unix))]
    false
}

pub fn check() -> io::Result<()> {
    if requested() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "SIGTERM received",
        ));
    }
    Ok(())
}

pub fn pause(duration: Duration) -> io::Result<()> {
    #[cfg(unix)]
    poll_until(&mut [], Instant::now() + duration)?;
    #[cfg(not(unix))]
    std::thread::sleep(duration);
    Ok(())
}

#[cfg(unix)]
pub fn poll_until(
    fds: &mut [PollFd<'_>],
    deadline: Instant,
) -> io::Result<bool> {
    loop {
        check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec::try_from(remaining.min(Duration::from_millis(100)))
            .map_err(io::Error::other)?;
        match rustix::event::poll(fds, Some(&timeout)) {
            Err(rustix::io::Errno::INTR) => continue,
            result => {
                check()?;
                if result.map_err(io::Error::other)? != 0 {
                    return Ok(true);
                }
                if Instant::now() >= deadline {
                    return Ok(false);
                }
            }
        }
    }
}
