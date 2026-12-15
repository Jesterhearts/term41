use std::io;
use std::path::Path;
use std::path::PathBuf;

use tracing_appender::non_blocking::NonBlocking;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::RollingFileAppender;
use tracing_appender::rolling::Rotation;

fn directory() -> Option<PathBuf> {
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
