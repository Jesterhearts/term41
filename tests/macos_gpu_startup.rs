#[cfg(target_os = "macos")]
fn main() {
    use std::fs::File;
    use std::process::Command;
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    let home = tempfile::tempdir().unwrap();
    let inherited_profile = home.path().join("inherited-profile");
    let inherited_data = inherited_profile.join("data");
    std::fs::create_dir_all(&inherited_data).unwrap();
    let sentinel = inherited_data.join("startup_background_.png");
    std::fs::write(&sentinel, b"legacy background").unwrap();
    let log_path = home.path().join("startup.log");
    let log = File::create(&log_path).unwrap();
    let mut app = Command::new(env!("CARGO_BIN_EXE_term41"))
        .args(["--", "/usr/bin/true"])
        .current_dir(home.path())
        .env("HOME", home.path())
        // Use a fixture in place of the caller's override so a regression
        // cannot delete the caller's startup background.
        .env("TERM41_PROFILE_DIR", &inherited_profile)
        .env_remove("TERM41_PROFILE_DIR")
        .env("WAYLAND_SOCKET", "")
        .env("RUST_LOG", "warn,term41::renderer=debug")
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .stdin(Stdio::null())
        .spawn()
        .expect("launch term41");

    let deadline = Instant::now() + Duration::from_secs(30);
    while app.try_wait().unwrap().is_none() && Instant::now() < deadline {
        let log = std::fs::read(&log_path).unwrap();
        if String::from_utf8_lossy(&log).contains("Presented first GPU frame") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = app.kill();
    let status = app.wait().unwrap();
    assert_eq!(std::fs::read(sentinel).unwrap(), b"legacy background");
    let log = std::fs::read(&log_path).unwrap();
    let log = String::from_utf8_lossy(&log);
    assert!(
        log.contains("Presented first GPU frame"),
        "term41 did not present a GPU frame ({status}):\n{log}"
    );
}

#[cfg(not(target_os = "macos"))]
fn main() {}
