use std::process::ExitCode;

#[cfg(target_os = "linux")]
#[path = "../ctl.rs"]
mod ctl;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    match ctl::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("term41ctl: {}", error.to_string().escape_debug());
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("term41ctl is currently available only on Linux");
    ExitCode::FAILURE
}
