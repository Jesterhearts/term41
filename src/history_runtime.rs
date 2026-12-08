use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use config41::CommandEditorConfig;
use history41::HistoryRetention;
use history41::HistoryStore;
use history41::StoreCommandRequest;

const HISTORY_WRITE_QUEUE_SIZE: usize = 1024;
const GLOBAL_HISTORY_RETENTION_MULTIPLIER: usize = 20;

pub(crate) struct HistoryWriter {
    tx: Option<mpsc::SyncSender<HistoryJob>>,
    join_handle: Option<JoinHandle<()>>,
    dropped_writes: u64,
}

type HistoryJob = Box<dyn FnOnce(Option<&HistoryStore>) + Send>;

impl HistoryWriter {
    pub(crate) fn enqueue(
        &mut self,
        request: StoreCommandRequest,
    ) {
        if !self.submit(move |store| match store {
            Some(store) => {
                if let Err(error) = history41::store_command(store, request) {
                    warn!("persistent command history write failed: {error}");
                }
            }
            None => warn!("persistent command history dropped a write: database unavailable"),
        }) {
            self.record_drop();
        }
    }

    pub(crate) fn submit(
        &self,
        job: impl FnOnce(Option<&HistoryStore>) + Send + 'static,
    ) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(Box::new(job)).is_ok())
    }

    fn record_drop(&mut self) {
        self.dropped_writes = self.dropped_writes.saturating_add(1);
        if self.dropped_writes == 1 || self.dropped_writes.is_multiple_of(100) {
            warn!(
                "persistent command history dropped {} write request(s)",
                self.dropped_writes
            );
        }
    }
}

impl Drop for HistoryWriter {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.join_handle.take()
            && let Err(error) = handle.join()
        {
            debug!("persistent command history writer join failed: {error:?}");
        }
    }
}

pub(crate) fn spawn_history_writer(path: PathBuf) -> Option<HistoryWriter> {
    let (tx, rx) = mpsc::sync_channel::<HistoryJob>(HISTORY_WRITE_QUEUE_SIZE);
    let join_handle = thread::Builder::new()
        .name("history-writer".into())
        .spawn(move || {
            run_history_jobs(
                &path,
                rx,
                history41::open_recovering,
                Duration::from_secs(1),
            )
        })
        .map_err(|error| {
            warn!("persistent command history: failed to spawn writer thread: {error}");
            error
        })
        .ok()?;
    Some(HistoryWriter {
        tx: Some(tx),
        join_handle: Some(join_handle),
        dropped_writes: 0,
    })
}

fn run_history_jobs(
    path: &Path,
    rx: mpsc::Receiver<HistoryJob>,
    mut open: impl FnMut(&Path) -> Result<HistoryStore, history41::HistoryError>,
    retry_delay: Duration,
) {
    let mut store = None;
    let mut retry_at = Instant::now();
    while let Ok(job) = rx.recv() {
        if store.is_none() && Instant::now() >= retry_at {
            let opened = open(path).or_else(|error| {
                warn!(
                    "persistent command history: retrying {}: {error}",
                    path.display()
                );
                thread::sleep(retry_delay);
                open(path)
            });
            match opened {
                Ok(opened) => store = Some(opened),
                Err(error) => {
                    warn!(
                        "persistent command history: failed to open {}: {error}",
                        path.display()
                    );
                    retry_at = Instant::now() + retry_delay;
                }
            }
        }
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(store.as_ref()))).is_err() {
            error!("A persistent history operation stopped unexpectedly");
        }
    }
}

pub(crate) fn history_db_path() -> Option<PathBuf> {
    config41::data_dir_path().map(|dir| dir.join("history.sqlite3"))
}

pub(crate) fn store_request(
    command: String,
    cwd: PathBuf,
    config: &CommandEditorConfig,
) -> StoreCommandRequest {
    StoreCommandRequest {
        command,
        cwd,
        submitted_at: std::time::SystemTime::now(),
        retention: HistoryRetention {
            max_entries_per_cwd: config.max_persistent_history_per_dir.max(1),
            max_global_entries: global_retention_limit(config.max_persistent_history_per_dir),
        },
        ignore_leading_space: true,
    }
}

fn global_retention_limit(max_entries_per_cwd: usize) -> usize {
    max_entries_per_cwd
        .max(1)
        .saturating_mul(GLOBAL_HISTORY_RETENTION_MULTIPLIER)
        .max(max_entries_per_cwd.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_retention_scales_from_per_directory_limit() {
        assert_eq!(global_retention_limit(0), 20);
        assert_eq!(global_retention_limit(5), 100);
    }

    #[test]
    fn a_temporary_open_failure_keeps_writes_before_a_following_read() {
        let stamp = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "term41-history-retry-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("history.sqlite3");
        let (tx, rx) = mpsc::sync_channel(3);
        let join_handle = thread::spawn(move || {
            let mut fail = true;
            run_history_jobs(
                &path,
                rx,
                |path| {
                    if std::mem::take(&mut fail) {
                        return Err(std::io::Error::other("temporary open failure").into());
                    }
                    history41::open_recovering(path)
                },
                Duration::ZERO,
            );
        });
        let mut writer = HistoryWriter {
            tx: Some(tx),
            join_handle: Some(join_handle),
            dropped_writes: 0,
        };
        let config = CommandEditorConfig::default();
        writer.enqueue(store_request("first".into(), dir.clone(), &config));
        writer.enqueue(store_request("second".into(), dir.clone(), &config));
        let (answer, response) = mpsc::channel();
        let cwd = dir.clone();
        assert!(writer.submit(move |store| {
            let entries = store.and_then(|store| {
                history41::recent_commands(store, history41::HistoryQuery::cwd(cwd, 10)).ok()
            });
            answer.send(entries).unwrap();
        }));
        let entries = response
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(
            entries
                .into_iter()
                .map(|entry| entry.command)
                .collect::<Vec<_>>(),
            ["second", "first"]
        );
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
