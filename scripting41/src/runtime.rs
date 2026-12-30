mod discovery;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use arc_swap::ArcSwap;
use discovery::Discovery;
use discovery::DiscoveryUpdate;
use discovery::ScriptSource;
use runtime41::RenderWake;
use tokio::sync::watch;
use utils41::ScriptPermissions;

use crate::ScriptFile;
use crate::ScriptInput;
use crate::ScriptOutput;
use crate::StatusText;
use crate::WorkerInput;
use crate::worker;

static LIVE_SUPERVISORS: AtomicUsize = AtomicUsize::new(0);

/// Whether any script supervisor in this process is still running.
pub fn script_cleanup_pending() -> bool {
    LIVE_SUPERVISORS.load(Ordering::Acquire) != 0
}

struct SupervisorLifetime {
    live: Arc<AtomicBool>,
    render_thread: Arc<RenderWake>,
}

impl Drop for SupervisorLifetime {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
        LIVE_SUPERVISORS.fetch_sub(1, Ordering::AcqRel);
        // A worker can exit without publishing output to wake the renderer.
        self.render_thread.notify();
    }
}

struct ScriptHandle {
    script: ScriptFile,
    source: Option<String>,
    live: Arc<AtomicBool>,
    permissions: ScriptPermissions,
    tx: watch::Sender<Option<WorkerInput>>,
    output: Arc<ArcSwap<ScriptOutput>>,
    tab_status: BTreeMap<u64, (ScriptInput, StatusText)>,
    last_error: Option<String>,
}

impl ScriptHandle {
    fn reuses_source(
        &self,
        file: &ScriptFile,
        source: &str,
        permissions: ScriptPermissions,
    ) -> bool {
        self.script.path == file.path
            && self.live.load(Ordering::Acquire)
            && Some(source) == self.source.as_deref()
            && permissions == self.permissions
    }

    fn status_for(
        &mut self,
        input: &ScriptInput,
        current: Option<&ScriptOutput>,
    ) -> Option<&StatusText> {
        if let Some(output) = current {
            let Some(status) = &output.status_text else {
                self.tab_status.remove(&input.tab_id);
                return None;
            };
            let (saved, text) = self
                .tab_status
                .entry(input.tab_id)
                .or_insert_with(|| (input.clone(), status.clone()));
            if saved != input {
                saved.clone_from(input);
            }
            if text != status {
                text.clone_from(status);
            }
            return Some(text);
        }

        // Switching tabs starts a new request even when all Lua-visible inputs
        // match.
        let std::collections::btree_map::Entry::Occupied(entry) =
            self.tab_status.entry(input.tab_id)
        else {
            return None;
        };
        let (saved, _) = entry.get();
        if saved != input {
            entry.remove();
            return None;
        }
        Some(&entry.into_mut().1)
    }
}

/// Tracks discovery, worker mailboxes and saved status for one host.
#[derive(Default)]
pub struct ScriptRuntime {
    // Name order keeps output priority independent of read completion order.
    scripts: Vec<ScriptHandle>,
    scripts_dir: Option<PathBuf>,
    permissions: BTreeMap<String, ScriptPermissions>,
    latest_input: Option<WorkerInput>,
    discovery: Discovery,
}

impl ScriptRuntime {
    /// Start discovery in the background. A missing directory setting disables
    /// scripts.
    pub fn discover(
        scripts_dir: Option<PathBuf>,
        permissions: &BTreeMap<String, ScriptPermissions>,
        render_thread_handle: Arc<RenderWake>,
    ) -> Self {
        let mut runtime = Self::default();
        runtime.reload(scripts_dir, permissions, render_thread_handle);
        runtime
    }

    /// Request a rescan and drop handles immediately when the directory or
    /// their permissions change.
    pub fn reload(
        &mut self,
        scripts_dir: Option<PathBuf>,
        permissions: &BTreeMap<String, ScriptPermissions>,
        render_thread_handle: Arc<RenderWake>,
    ) {
        self.permissions.clone_from(permissions);
        if self.scripts_dir != scripts_dir {
            self.scripts.clear();
            self.scripts_dir.clone_from(&scripts_dir);
        }
        self.discovery.request(scripts_dir, render_thread_handle);
        // Revoked permissions take effect even if reading the new files is
        // slow.
        self.scripts.retain(|script| {
            self.permissions
                .get(&script.script.name)
                .copied()
                .unwrap_or_default()
                == script.permissions
        });
    }

    fn permissions_for(
        &self,
        file: &ScriptFile,
    ) -> ScriptPermissions {
        self.permissions
            .get(&file.name)
            .copied()
            .unwrap_or_default()
    }

    fn install_discovered_scripts(
        &mut self,
        update: DiscoveryUpdate,
    ) {
        if let Some(files) = update.files {
            let paths: BTreeSet<_> = files.iter().map(|file| &file.path).collect();
            self.scripts
                .retain(|handle| paths.contains(&handle.script.path));
        }
        for ScriptSource {
            file,
            source,
            render_thread,
        } in update.sources
        {
            let permissions = self.permissions_for(&file);
            let index = self
                .scripts
                .binary_search_by(|handle| handle.script.name.cmp(&file.name));
            let Some(source) = source.transpose() else {
                if let Ok(index) = index {
                    self.scripts.remove(index);
                }
                continue;
            };
            match index {
                Ok(index) => {
                    let handle = &self.scripts[index];
                    if source
                        .as_ref()
                        .is_ok_and(|source| handle.reuses_source(&file, source, permissions))
                    {
                        continue;
                    }
                    self.scripts[index] = spawn_script(file, source, permissions, render_thread);
                }
                Err(index) => {
                    self.scripts.insert(
                        index,
                        spawn_script(file, source, permissions, render_thread),
                    );
                }
            }
        }
    }

    /// Collect discovery results and send the current snapshot without waiting
    /// for replies. The first matching title and status in script name order
    /// win independently. Worker errors are logged when they change.
    pub fn update(
        &mut self,
        input: ScriptInput,
    ) -> ScriptOutput {
        let discovered = self.discovery.poll(discovery::read_source);
        self.install_discovered_scripts(discovered);
        let generation = self.latest_input.as_ref().map_or(0, |previous| {
            previous
                .generation
                .wrapping_add(u64::from(input != previous.input))
        });
        let input = WorkerInput { generation, input };
        self.send_input(&input);
        let output = self.output_for(&input);
        self.latest_input = Some(input);
        output
    }

    fn send_input(
        &mut self,
        input: &WorkerInput,
    ) {
        for script in &mut self.scripts {
            script.tx.send_if_modified(|current| {
                if current.as_ref() == Some(input) {
                    return false;
                }
                *current = Some(input.clone());
                true
            });
        }
    }

    /// Return true when there are no script handles or pending discovery tasks.
    pub fn is_empty(&self) -> bool {
        self.scripts.is_empty() && !self.discovery.is_pending()
    }

    /// Discard saved status when the host closes a tab.
    pub fn forget_tab(
        &mut self,
        tab_id: u64,
    ) {
        for script in &mut self.scripts {
            script.tab_status.remove(&tab_id);
        }
    }

    fn output_for(
        &mut self,
        input: &WorkerInput,
    ) -> ScriptOutput {
        let mut merged = ScriptOutput::default();
        for script in &mut self.scripts {
            let output = script.output.load_full();
            if script.live.load(Ordering::Acquire) {
                let current = (output.tab_id == input.input.tab_id
                    && output.generation == input.generation)
                    .then_some(output.as_ref());
                if merged.title.is_none() {
                    merged.title = current.and_then(|output| output.title.clone());
                }
                let status = script.status_for(&input.input, current);
                if merged.status_text.is_none() {
                    merged.status_text = status.cloned();
                }
            } else {
                script.tab_status.clear();
            }
            if output.error != script.last_error {
                if let Some(error) = &output.error {
                    log::warn!("lua script error in {}: {error}", script.script.name);
                }
                script.last_error.clone_from(&output.error);
            }
        }
        merged
    }
}

fn spawn_script(
    script: ScriptFile,
    worker_source: std::io::Result<String>,
    permissions: ScriptPermissions,
    render_thread_handle: Arc<RenderWake>,
) -> ScriptHandle {
    let (tx, rx) = watch::channel(None);
    let output = Arc::new(ArcSwap::from_pointee(ScriptOutput::default()));
    let thread_output = output.clone();
    let script_path = script.path.clone();
    let source = worker_source.as_ref().ok().cloned();
    LIVE_SUPERVISORS.fetch_add(1, Ordering::AcqRel);
    let live = Arc::new(AtomicBool::new(true));
    let lifetime = SupervisorLifetime {
        live: live.clone(),
        render_thread: render_thread_handle.clone(),
    };
    if let Err(e) = runtime41::io_runtime().map(|runtime| {
        runtime.spawn(async move {
            let _lifetime = lifetime;
            let report = |message| {
                if publish_script_output_if_changed(&thread_output, message) {
                    render_thread_handle.notify();
                }
            };
            if let Err(error) = async {
                let executable = runtime41::worker_executable()?;
                let source = worker_source.map_err(|error| {
                    std::io::Error::other(format!(
                        "could not read script {}: {error}",
                        script_path.display()
                    ))
                })?;
                worker::supervise_async(
                    &executable,
                    &script_path,
                    source,
                    permissions,
                    worker::UpdateReceiver::Tagged(rx),
                    &report,
                )
                .await
            }
            .await
            {
                report(ScriptOutput {
                    error: Some(error.to_string()),
                    ..ScriptOutput::default()
                });
            }
        })
    }) {
        publish_script_output(
            &output,
            ScriptOutput {
                error: Some(format!("failed to start script task: {e}")),
                ..ScriptOutput::default()
            },
        );
    }
    ScriptHandle {
        script,
        source,
        live,
        permissions,
        last_error: None,
        tx,
        output,
        tab_status: BTreeMap::new(),
    }
}

fn publish_script_output(
    output: &ArcSwap<ScriptOutput>,
    script_output: ScriptOutput,
) {
    output.store(Arc::new(script_output));
}

fn publish_script_output_if_changed(
    output: &ArcSwap<ScriptOutput>,
    script_output: ScriptOutput,
) -> bool {
    if output.load().as_ref() == &script_output {
        return false;
    }
    publish_script_output(output, script_output);
    true
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::mpsc as std_mpsc;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use parking_lot::Mutex;

    use super::*;

    fn poll_discovery_until(
        runtime: &mut ScriptRuntime,
        read_source: impl Fn(&Path) -> std::io::Result<Option<String>> + Clone + Send + 'static,
        ready: impl Fn(&ScriptRuntime) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let update = runtime.discovery.poll(read_source.clone());
            runtime.install_discovered_scripts(update);
            if ready(runtime) {
                return;
            }
            assert!(Instant::now() < deadline, "Lua discovery stalled");
            thread::park_timeout(Duration::from_millis(1));
        }
    }

    #[test]
    fn discovery_reads_only_the_first_scripts_and_fills_a_slot_on_rescan() {
        use discovery::MAX_ACTIVE_SCRIPTS;

        let root = tempfile::tempdir().unwrap();
        let path = |index| root.path().join(format!("{index:02}.lua"));
        for index in (0..MAX_ACTIVE_SCRIPTS + 2).rev() {
            fs::write(path(index), "return 1").unwrap();
        }
        fs::write(root.path().join("00.txt"), "").unwrap();

        let reads = Arc::new(Mutex::new(BTreeSet::new()));
        let read_source = {
            let reads = reads.clone();
            move |path: &Path| {
                reads.lock().insert(path.to_owned());
                discovery::read_source(path)
            }
        };
        let directory = Some(root.path().to_owned());
        let permissions = BTreeMap::new();
        let mut runtime = ScriptRuntime::discover(directory.clone(), &permissions, Arc::default());
        let scripts = |runtime: &ScriptRuntime| {
            runtime
                .scripts
                .iter()
                .map(|script| script.script.path.clone())
                .collect::<Vec<_>>()
        };
        let settled = |runtime: &ScriptRuntime| !runtime.discovery.is_pending();
        let initial: Vec<_> = (0..MAX_ACTIVE_SCRIPTS).map(path).collect();
        poll_discovery_until(&mut runtime, read_source.clone(), settled);
        assert_eq!(scripts(&runtime), initial);
        assert!(reads.lock().iter().eq(&initial));

        fs::remove_file(path(0)).unwrap();
        reads.lock().clear();
        runtime.reload(directory, &permissions, Arc::default());
        let promoted: Vec<_> = (1..=MAX_ACTIVE_SCRIPTS).map(path).collect();
        poll_discovery_until(&mut runtime, read_source, settled);
        assert_eq!(scripts(&runtime), promoted);
        assert!(reads.lock().iter().eq(&promoted));
    }

    #[test]
    fn replacing_the_scripts_directory_with_a_file_unloads_scripts() {
        let root = tempfile::tempdir().unwrap();
        let scripts = root.path().join("scripts");
        fs::create_dir(&scripts).unwrap();
        fs::write(scripts.join("example.lua"), "return 1").unwrap();
        let permissions = BTreeMap::new();
        let mut runtime =
            ScriptRuntime::discover(Some(scripts.clone()), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 1);

        fs::rename(&scripts, root.path().join("retired")).unwrap();
        fs::write(&scripts, "").unwrap();
        runtime.reload(Some(scripts), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert!(runtime.is_empty());
    }

    #[test]
    fn changing_to_a_directory_that_cannot_be_listed_unloads_scripts_immediately() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("example.lua"), "return 1").unwrap();
        let permissions = BTreeMap::new();
        let mut runtime =
            ScriptRuntime::discover(Some(root.path().to_owned()), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 1);

        let unlistable = root.path().join("invalid\0directory");
        assert_eq!(
            fs::read_dir(&unlistable).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput,
        );
        runtime.reload(Some(unlistable), &permissions, Arc::default());
        assert!(runtime.scripts.is_empty());
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert!(runtime.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_launch_can_reopen_the_executable_after_atomic_replacement() {
        const CHILD: &str = "TERM41_TEST_REPLACED_WORKER_EXECUTABLE";
        const TEST: &str =
            "runtime::tests::worker_launch_can_reopen_the_executable_after_atomic_replacement";
        let running = std::env::current_exe().unwrap();
        if std::env::var_os(CHILD).as_deref() == Some(running.as_os_str())
            && running
                .file_name()
                .is_some_and(|name| name == "worker-test")
        {
            let replacement = running.with_file_name("replacement");
            std::fs::File::create_new(&replacement).unwrap();
            std::fs::rename(replacement, running).unwrap();
            let child = std::process::Command::new(runtime41::worker_executable().unwrap())
                .args(["--exact", TEST, "--list"])
                .output()
                .unwrap();
            assert!(child.status.success());
            assert!(String::from_utf8(child.stdout).unwrap().contains(TEST));
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let copy = root.path().join("worker-test");
        if std::fs::hard_link(&running, &copy).is_err() {
            std::fs::copy(&running, &copy).unwrap();
        }
        let child = std::process::Command::new(&copy)
            .args(["--exact", TEST])
            .env(CHILD, copy.canonicalize().unwrap())
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_uninspectable_entry_does_not_hide_healthy_script_updates() {
        let root = tempfile::tempdir().unwrap();
        let changed = root.path().join("changed.lua");
        let removed = root.path().join("removed.lua");
        fs::write(&changed, "return 1").unwrap();
        fs::write(&removed, "return 2").unwrap();
        let mut runtime = ScriptRuntime::discover(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 2);
        std::os::unix::fs::symlink("loop.lua", root.path().join("loop.lua")).unwrap();
        fs::write(&changed, "return 3").unwrap();
        fs::remove_file(removed).unwrap();
        runtime.reload(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 1);
        assert_eq!(runtime.scripts[0].script.path, changed);
        assert_eq!(runtime.scripts[0].source.as_deref(), Some("return 3"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn startup_and_rescans_skip_open_writers_without_delaying_healthy_scripts() {
        use std::io::Write as _;

        let root = tempfile::tempdir().unwrap();
        let busy = root.path().join("a-busy.lua");
        let healthy = root.path().join("b-healthy.lua");
        let mut writer = fs::File::create(&busy).unwrap();
        writeln!(writer, "local value = 'finished'").unwrap();
        assert_eq!(
            discovery::read_source(&busy).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        fs::write(&healthy, "return 1").unwrap();
        let permissions = BTreeMap::new();
        let mut runtime =
            ScriptRuntime::discover(Some(root.path().to_owned()), &permissions, Arc::default());
        let assert_healthy = |runtime: &ScriptRuntime, source| {
            assert!(
                runtime
                    .scripts
                    .iter()
                    .all(|script| script.script.path != busy)
            );
            runtime
                .scripts
                .first()
                .is_some_and(|script| script.source.as_deref() == Some(source))
        };
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            assert_healthy(runtime, "return 1")
        });
        fs::write(&healthy, "return 2").unwrap();
        runtime.reload(Some(root.path().to_owned()), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            assert_healthy(runtime, "return 2")
        });

        writeln!(writer, "return value").unwrap();
        drop(writer);
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 2);
        assert_eq!(runtime.scripts[0].script.path, busy);
        assert_eq!(
            runtime.scripts[0].source.as_deref(),
            Some("local value = 'finished'\nreturn value\n")
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_keeps_the_active_script_while_shared_or_exclusive_writers_are_open() {
        use std::io::Write as _;
        use std::os::windows::fs::OpenOptionsExt as _;

        let mut shared_writer = fs::OpenOptions::new();
        shared_writer.write(true).truncate(true);
        let mut exclusive_writer = shared_writer.clone();
        exclusive_writer.share_mode(0);
        for options in [shared_writer, exclusive_writer] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("active.lua");
            let healthy = root.path().join("healthy.lua");
            fs::write(&path, "return 1").unwrap();
            let directory = Some(root.path().to_owned());
            let permissions = BTreeMap::new();
            let mut runtime =
                ScriptRuntime::discover(directory.clone(), &permissions, Arc::default());
            poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
                !runtime.discovery.is_pending()
            });
            assert_eq!(runtime.scripts[0].source.as_deref(), Some("return 1"));

            let mut writer = options.open(&path).unwrap();
            write!(writer, "return 2").unwrap();
            assert_eq!(
                discovery::read_source(&path).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            fs::write(&healthy, "return 3").unwrap();
            runtime.reload(directory, &permissions, Arc::default());
            poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
                runtime
                    .scripts
                    .iter()
                    .any(|script| script.script.path == healthy)
            });
            assert!(runtime.discovery.is_pending());
            assert_eq!(runtime.scripts[0].source.as_deref(), Some("return 1"));

            write!(writer, "0").unwrap();
            drop(writer);
            poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
                !runtime.discovery.is_pending()
            });
            assert_eq!(runtime.scripts[0].source.as_deref(), Some("return 20"));
        }
    }

    #[test]
    fn stalled_script_reads_do_not_hold_up_other_scripts_or_newer_scans() {
        check_stalled_read_across_rescans(false);
    }

    #[test]
    fn a_replacement_supersedes_a_stalled_read() {
        check_stalled_read_across_rescans(true);
    }

    fn check_stalled_read_across_rescans(replace: bool) {
        let root = tempfile::tempdir().unwrap();
        let stalled = root.path().join("a-stalled.lua");
        let healthy = root.path().join("b-healthy.lua");
        fs::write(&stalled, "return 'first'").unwrap();
        fs::write(&healthy, "return 1").unwrap();
        let (release, blocked) = std_mpsc::channel();
        let blocked = Arc::new(Mutex::new(Some(blocked)));
        let reads = Arc::new(AtomicUsize::new(0));
        let started = reads.clone();
        let (captured, first_source) = std_mpsc::channel();
        let read_source = move |path: &Path| {
            if path.file_name().unwrap() == "a-stalled.lua" {
                started.fetch_add(1, Ordering::AcqRel);
                let blocked = blocked.lock().take();
                if let Some(blocked) = blocked {
                    let source = discovery::read_source(path);
                    captured.send(()).unwrap();
                    let _ = blocked.recv();
                    return source;
                }
            }
            discovery::read_source(path)
        };
        let permissions = BTreeMap::new();
        let mut runtime =
            ScriptRuntime::discover(Some(root.path().to_owned()), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, read_source.clone(), |runtime| {
            runtime
                .scripts
                .first()
                .is_some_and(|script| script.source.as_deref() == Some("return 1"))
        });
        first_source.recv_timeout(Duration::from_secs(5)).unwrap();
        let expected = if replace {
            let replacement = root.path().join("replacement");
            fs::write(&replacement, "return 'later'").unwrap();
            fs::rename(replacement, &stalled).unwrap();
            "return 'later'"
        } else {
            "return 'first'"
        };
        for version in 2..=6 {
            let updated = format!("return {version}");
            fs::write(&healthy, &updated).unwrap();
            runtime.reload(Some(root.path().to_owned()), &permissions, Arc::default());
            poll_discovery_until(&mut runtime, read_source.clone(), |runtime| {
                runtime.scripts.len() == 1
                    && runtime.scripts[0].source.as_deref() == Some(updated.as_str())
            });
            assert_eq!(reads.load(Ordering::Acquire), 1);
        }

        release.send(()).unwrap();
        poll_discovery_until(&mut runtime, read_source, |runtime| {
            if let Some(script) = runtime
                .scripts
                .iter()
                .find(|script| script.script.path == stalled)
            {
                assert_eq!(script.source.as_deref(), Some(expected));
            }
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts[0].script.path, stalled);
        assert_eq!(runtime.scripts[0].source.as_deref(), Some(expected));
        assert_eq!(runtime.scripts[1].script.path, healthy);
        assert_eq!(reads.load(Ordering::Acquire), if replace { 2 } else { 1 });
    }

    #[test]
    fn publishing_unchanged_output_does_not_store_again() {
        let output = ArcSwap::from_pointee(ScriptOutput {
            title: Some("build".to_owned()),
            status_text: Some(StatusText::Replace("ok".to_owned())),
            ..ScriptOutput::default()
        });

        assert!(!publish_script_output_if_changed(
            &output,
            ScriptOutput {
                title: Some("build".to_owned()),
                status_text: Some(StatusText::Replace("ok".to_owned())),
                ..ScriptOutput::default()
            }
        ));
        assert!(publish_script_output_if_changed(
            &output,
            ScriptOutput {
                title: Some("build".to_owned()),
                status_text: Some(StatusText::Append("ok".to_owned())),
                ..ScriptOutput::default()
            }
        ));
        assert_eq!(
            output.load().status_text,
            Some(StatusText::Append("ok".to_owned()))
        );
    }

    #[test]
    fn a_rescan_replaces_changed_workers_and_keeps_unchanged_mailboxes() {
        fn script(
            root: &Path,
            name: &str,
        ) -> (ScriptHandle, watch::Receiver<Option<WorkerInput>>) {
            let (tx, rx) = watch::channel(None);
            (
                ScriptHandle {
                    script: ScriptFile {
                        name: name.to_owned(),
                        path: root.join(format!("{name}.lua")),
                    },
                    source: Some("return true".to_owned()),
                    live: Arc::new(AtomicBool::new(true)),
                    permissions: ScriptPermissions::default(),
                    tx,
                    output: Arc::new(ArcSwap::from_pointee(ScriptOutput::default())),
                    tab_status: BTreeMap::new(),
                    last_error: None,
                },
                rx,
            )
        }

        let root = tempfile::tempdir().unwrap();
        let (kept, mut kept_mailbox) = script(root.path(), "kept");
        let (removed, removed_mailbox) = script(root.path(), "removed");
        let (changed, changed_mailbox) = script(root.path(), "changed");
        let (stopped, stopped_mailbox) = script(root.path(), "stopped");
        stopped.live.store(false, Ordering::Release);
        fs::write(&kept.script.path, "return true").unwrap();
        fs::write(&changed.script.path, "return false").unwrap();
        fs::write(&stopped.script.path, "return true").unwrap();
        let mut runtime = ScriptRuntime {
            scripts: vec![changed, kept, removed, stopped],
            scripts_dir: Some(root.path().to_owned()),
            ..ScriptRuntime::default()
        };
        runtime.reload(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });

        let input = ScriptInput {
            tab_id: 7,
            ..Default::default()
        };
        runtime.update(input.clone());
        assert!(kept_mailbox.has_changed().unwrap());
        assert_eq!(
            kept_mailbox.borrow_and_update().as_ref().unwrap().input,
            input
        );
        assert!(removed_mailbox.has_changed().is_err());
        assert!(changed_mailbox.has_changed().is_err());
        assert!(stopped_mailbox.has_changed().is_err());
        assert_eq!(runtime.scripts.len(), 3);
        assert_eq!(runtime.scripts[0].source.as_deref(), Some("return false"));

        runtime.update(input);
        assert!(!kept_mailbox.has_changed().unwrap());
    }

    #[test]
    fn disabling_scripts_discards_a_superseded_discovery() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("disabled.lua"), "return true").unwrap();
        let mut runtime = ScriptRuntime::discover(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );
        assert!(!runtime.is_empty());
        runtime.reload(None, &BTreeMap::new(), Arc::default());
        runtime.update(ScriptInput::default());
        assert!(runtime.is_empty());
    }

    #[test]
    fn rapid_updates_coalesce_to_the_latest_snapshot() {
        let (mut runtime, mut rx, _) = status_runtime();
        let first = ScriptInput {
            tab_id: 1,
            ..Default::default()
        };
        let latest = ScriptInput {
            tab_id: 3,
            ..Default::default()
        };
        runtime.update(first);
        runtime.update(ScriptInput {
            tab_id: 2,
            ..Default::default()
        });
        runtime.update(latest.clone());
        assert!(rx.has_changed().unwrap());
        assert_eq!(
            rx.borrow_and_update().clone(),
            Some(WorkerInput {
                generation: 2,
                input: latest.clone()
            })
        );
        runtime.update(latest);
        assert!(!rx.has_changed().unwrap());
    }

    fn status_runtime() -> (
        ScriptRuntime,
        watch::Receiver<Option<WorkerInput>>,
        Arc<ArcSwap<ScriptOutput>>,
    ) {
        let (tx, rx) = watch::channel(None);
        let output = Arc::new(ArcSwap::from_pointee(ScriptOutput::default()));
        let runtime = ScriptRuntime {
            scripts: vec![ScriptHandle {
                script: ScriptFile {
                    name: "project".to_owned(),
                    ..ScriptFile::default()
                },
                source: None,
                live: Arc::new(AtomicBool::new(true)),
                permissions: ScriptPermissions::default(),
                last_error: None,
                tx,
                output: output.clone(),
                tab_status: BTreeMap::new(),
            }],
            ..ScriptRuntime::default()
        };
        (runtime, rx, output)
    }

    fn take_watch_input(rx: &mut watch::Receiver<Option<WorkerInput>>) -> WorkerInput {
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update().clone().unwrap()
    }

    #[test]
    fn closed_tabs_and_stopped_workers_discard_saved_status() {
        let (mut runtime, mut rx, output) = status_runtime();
        for tab_id in [1, 2] {
            let input = ScriptInput {
                tab_id,
                ..Default::default()
            };
            runtime.update(input.clone());
            let request = take_watch_input(&mut rx);
            output.store(Arc::new(ScriptOutput {
                tab_id,
                generation: request.generation,
                status_text: Some(StatusText::Replace(tab_id.to_string())),
                ..Default::default()
            }));
            assert!(runtime.update(input).status_text.is_some());
        }
        runtime.forget_tab(1);
        assert_eq!(
            runtime
                .update(ScriptInput {
                    tab_id: 1,
                    ..Default::default()
                })
                .status_text,
            None
        );
        take_watch_input(&mut rx);
        runtime.scripts[0].live.store(false, Ordering::Release);
        assert_eq!(
            runtime
                .update(ScriptInput {
                    tab_id: 2,
                    ..Default::default()
                })
                .status_text,
            None
        );
    }

    #[test]
    fn stopped_workers_discard_titles_for_the_current_snapshot() {
        let (mut runtime, mut rx, output) = status_runtime();
        let input = ScriptInput {
            tab_id: 1,
            ..Default::default()
        };
        runtime.update(input.clone());
        let request = take_watch_input(&mut rx);
        output.store(Arc::new(ScriptOutput {
            tab_id: request.input.tab_id,
            generation: request.generation,
            title: Some("Build".into()),
            ..Default::default()
        }));
        assert_eq!(
            runtime.update(input.clone()).title.as_deref(),
            Some("Build")
        );

        runtime.scripts[0].live.store(false, Ordering::Release);
        assert_eq!(runtime.update(input), ScriptOutput::default());
    }

    #[test]
    fn tab_switch_preserves_matching_status_until_the_worker_replies() {
        let (mut runtime, mut rx, output) = status_runtime();
        let a = ScriptInput {
            tab_id: 1,
            ..Default::default()
        };
        let b = ScriptInput {
            tab_id: 2,
            ..Default::default()
        };
        runtime.update(a.clone());
        let first = take_watch_input(&mut rx);
        output.store(Arc::new(ScriptOutput {
            tab_id: first.input.tab_id,
            generation: first.generation,
            title: Some("Project A".into()),
            status_text: Some(StatusText::Replace("A".into())),
            ..Default::default()
        }));
        assert_eq!(
            runtime.update(a.clone()).title.as_deref(),
            Some("Project A")
        );
        assert_eq!(runtime.update(b.clone()), ScriptOutput::default());
        let second = take_watch_input(&mut rx);
        output.store(Arc::new(ScriptOutput {
            tab_id: second.input.tab_id,
            generation: second.generation,
            status_text: Some(StatusText::Append("B".into())),
            ..Default::default()
        }));
        assert_eq!(
            runtime.update(b.clone()).status_text,
            Some(StatusText::Append("B".into()))
        );

        let pending = runtime.update(a.clone());
        assert_eq!(pending.title, None);
        assert_eq!(pending.status_text, Some(StatusText::Replace("A".into())));
        let refresh = take_watch_input(&mut rx);
        output.store(Arc::new(ScriptOutput {
            tab_id: first.input.tab_id,
            generation: first.generation,
            title: Some("Old title".into()),
            status_text: Some(StatusText::Replace("Late reply".into())),
            ..Default::default()
        }));
        assert_eq!(runtime.update(a.clone()), pending);

        output.store(Arc::new(ScriptOutput {
            tab_id: refresh.input.tab_id,
            generation: refresh.generation,
            ..Default::default()
        }));
        assert_eq!(runtime.update(a), ScriptOutput::default());
        assert_eq!(
            runtime.update(ScriptInput {
                cwd: Some("/changed".into()),
                ..b
            }),
            ScriptOutput::default()
        );
    }

    #[test]
    fn revoking_permissions_during_a_stalled_read_applies_the_updated_permissions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("script.lua");
        fs::write(&path, "return 1").unwrap();
        let (release, blocked) = std_mpsc::channel();
        let blocked = Arc::new(Mutex::new(Some(blocked)));
        let (started, reading) = std_mpsc::channel();
        let started = Arc::new(Mutex::new(Some(started)));
        let read_source = move |file: &Path| {
            if let Some(blocked) = blocked.lock().take() {
                let source = discovery::read_source(file);
                if let Some(started) = started.lock().take() {
                    started.send(()).unwrap();
                }
                let _ = blocked.recv();
                return source;
            }
            discovery::read_source(file)
        };

        let mut permissions = BTreeMap::from([(
            "script".to_owned(),
            ScriptPermissions {
                filesystem: true,
                ..ScriptPermissions::default()
            },
        )]);
        let directory = Some(root.path().to_owned());
        let mut runtime = ScriptRuntime::discover(directory.clone(), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, read_source.clone(), |_| {
            reading.try_recv().is_ok()
        });

        permissions.clear();
        runtime.reload(directory, &permissions, Arc::default());
        release.send(()).unwrap();
        poll_discovery_until(&mut runtime, read_source, |runtime| {
            !runtime.discovery.is_pending()
        });

        assert_eq!(runtime.scripts.len(), 1);
        assert_eq!(runtime.scripts[0].permissions, ScriptPermissions::default());
    }
}
