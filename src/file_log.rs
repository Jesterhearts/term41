use std::io;
use std::path::Path;
use std::path::PathBuf;

use tracing_appender::non_blocking::NonBlocking;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::RollingFileAppender;
use tracing_appender::rolling::Rotation;

fn directory() -> Option<PathBuf> {
    if let Some(profile) = config41::profile_dir() {
        return Some(profile.join("logs"));
    }
    #[cfg(target_os = "macos")]
    let path = dirs::home_dir()?.join("Library/Logs/term41");
    #[cfg(windows)]
    let path = dirs::data_local_dir()?.join("term41/logs");
    #[cfg(not(any(target_os = "macos", windows)))]
    let path = dirs::state_dir()?.join("term41/logs");
    Some(path)
}

fn appender(path: &Path) -> io::Result<RollingFileAppender> {
    let mut directory = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory.recursive(true).create(path)?;
    RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("term41")
        .filename_suffix("log")
        .max_log_files(7)
        .build(path)
        .map_err(io::Error::other)
}

pub(crate) fn open() -> Option<(NonBlocking, WorkerGuard)> {
    let Some(path) = directory() else {
        eprintln!("term41: could not locate the log directory");
        return None;
    };
    match appender(&path) {
        Ok(writer) => Some(tracing_appender::non_blocking(writer)),
        Err(error) => {
            eprintln!("term41: could not open log in {}: {error}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn profile_override_keeps_startup_paths_in_the_test_directory() {
        const TEST_DIR: &str = "TERM41_TEST_ISOLATED_PROFILE";
        if let Some(root) = std::env::var_os(TEST_DIR).map(PathBuf::from) {
            assert_eq!(config41::data_dir_path(), Some(root.join("data")));
            assert_eq!(
                config41::scripts_dir_path(),
                Some(root.join("config/scripts"))
            );
            assert_eq!(directory(), Some(root.join("logs")));
            drop(open().expect("open the isolated log"));
            return;
        }

        let profile = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "file_log::tests::profile_override_keeps_startup_paths_in_the_test_directory",
            ])
            .env(TEST_DIR, profile.path())
            .env("TERM41_PROFILE_DIR", profile.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::read_dir(profile.path().join("logs"))
                .unwrap()
                .count(),
            1
        );
    }
}
