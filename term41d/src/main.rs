//! Foreground local daemon for term41.
//! Managed PTYs use pidfds (Linux 5.3 or newer).

use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod pane;
#[cfg(target_os = "linux")]
mod sessions;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    if std::env::args_os().nth(1).is_some() {
        eprintln!("Usage: term41d");
        return ExitCode::from(2);
    }
    match linux::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("term41d: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("term41d is currently available only on Linux");
    ExitCode::FAILURE
}
