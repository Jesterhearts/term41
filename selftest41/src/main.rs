#![forbid(unsafe_code)]

use std::io;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::Ordering;

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let disposable = match args.next().as_deref() {
        None => false,
        Some(arg) if arg == "--disposable-terminal" && args.next().is_none() => true,
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: selftest41 [--disposable-terminal]",
            ));
        }
    };
    #[cfg(unix)]
    let termination = {
        let requested = selftest41::sigterm_flag();
        signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&requested))?;
        requested
    };
    let result = selftest41::run(disposable);
    #[cfg(unix)]
    if termination.load(Ordering::Relaxed)
        && result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
    {
        return Ok(());
    }
    result
}
