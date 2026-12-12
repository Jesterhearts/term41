#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::ptr;

    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    use windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR;
    use windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW;

    let result = std::env::current_exe().and_then(|launcher| {
        Command::new(launcher.with_file_name("term41.exe"))
            .args(std::env::args_os().skip(1))
            .creation_flags(CREATE_NO_WINDOW)
            .status()
    });
    match result {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => {
            let message: Vec<u16> =
                format!("Could not start term41.exe next to the desktop launcher: {error}")
                    .encode_utf16()
                    .chain([0])
                    .collect();
            let title: Vec<u16> = "term41".encode_utf16().chain([0]).collect();
            unsafe {
                MessageBoxW(
                    ptr::null_mut(),
                    message.as_ptr(),
                    title.as_ptr(),
                    MB_ICONERROR,
                )
            };
            std::process::exit(1);
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("term41-desktop is only available on Windows; use term41 instead.");
    std::process::ExitCode::FAILURE
}
