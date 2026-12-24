use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use config41::CommandEditorConfig;
use utils41::executable_search_dirs;

const MAX_CATALOG_SCANS: usize = 8;
const MAX_CACHED_CATALOGS: usize = 8;
const CATALOG_REFRESH: Duration = Duration::from_secs(5);

// Share one allowance across PATH and configured directories. If PATH is
// incomplete, a configured executable could shadow an unvisited PATH entry.
struct ScanBudget {
    deadline: Instant,
    entries: usize,
    bytes: usize,
}

impl ScanBudget {
    fn new() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_millis(750),
            entries: 100_000,
            bytes: 4 * 1024 * 1024,
        }
    }

    fn exhausted(&self) -> bool {
        self.entries == 0 || self.bytes == 0 || Instant::now() >= self.deadline
    }
}

#[derive(Default)]
pub(crate) struct CommandCatalogs {
    loading: Vec<CatalogKey>,
    loaded: VecDeque<(CommandCatalog, Instant)>,
}

impl CommandCatalogs {
    pub(crate) fn get_or_load(
        &mut self,
        key: CatalogKey,
        spawn_load: impl FnOnce(CatalogKey) -> bool,
    ) -> CommandCatalog {
        let cached = self
            .loaded
            .iter()
            .position(|(catalog, _)| catalog.matches(&key))
            .and_then(|index| self.loaded.remove(index));
        let fresh = cached
            .as_ref()
            .is_some_and(|(_, loaded_at)| loaded_at.elapsed() < CATALOG_REFRESH);
        // Filesystem calls can stall. Deduplicate by key and leave room for
        // other keys.
        if !fresh
            && self.loading.len() < MAX_CATALOG_SCANS
            && !self.loading.contains(&key)
            && spawn_load(key.clone())
        {
            self.loading.push(key);
        }
        if let Some((catalog, loaded_at)) = cached {
            self.loaded.push_back((catalog.clone(), loaded_at));
            catalog
        } else {
            CommandCatalog::default()
        }
    }

    pub(crate) fn finish(
        &mut self,
        mut catalog: CommandCatalog,
    ) {
        let Some(index) = self.loading.iter().position(|key| catalog.matches(key)) else {
            return;
        };
        self.loading.swap_remove(index);
        if let Some(index) = self
            .loaded
            .iter()
            .position(|(entry, _)| entry.matches(&catalog.key))
        {
            let (previous, _) = self.loaded.remove(index).unwrap();
            // The editor uses this Arc's identity to cache its sorted index.
            if previous.names == catalog.names {
                catalog.names = previous.names;
            }
        }
        if self.loaded.len() == MAX_CACHED_CATALOGS {
            self.loaded.pop_front();
        }
        self.loaded.push_back((catalog, Instant::now()));
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CommandCatalog {
    key: CatalogKey,
    names: Arc<[String]>,
    paths: Arc<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CatalogKey {
    binary_dirs: Vec<PathBuf>,
    path: Option<OsString>,
    working_directory: Option<PathBuf>,
    #[cfg(windows)]
    extensions: Option<OsString>,
    #[cfg(windows)]
    extensionless: bool,
}

impl CatalogKey {
    pub(crate) fn new(
        config: &CommandEditorConfig,
        environment: Option<&[(OsString, OsString)]>,
        working_directory: Option<&Path>,
        _shell: Option<hooks41::Shell>,
    ) -> Self {
        let var = |name| launch_var(environment, name);
        let path = var("PATH");
        let uses_working_directory = has_relative_path_entry(path.as_deref())
            || config.binary_dirs.iter().any(|dir| !dir.is_absolute());
        Self {
            binary_dirs: config.binary_dirs.clone(),
            path,
            working_directory: working_directory
                .filter(|_| uses_working_directory)
                .map(Path::to_owned),
            #[cfg(windows)]
            extensions: var("PATHEXT").or_else(|| Some(".EXE".into())),
            #[cfg(windows)]
            extensionless: _shell == Some(hooks41::Shell::Bash),
        }
    }
}

fn launch_var(
    environment: Option<&[(OsString, OsString)]>,
    name: &str,
) -> Option<OsString> {
    let Some(environment) = environment else {
        return std::env::var_os(name);
    };
    utils41::lookup_env(environment, name).map(OsStr::to_owned)
}

impl CommandCatalog {
    pub(crate) fn load(key: CatalogKey) -> Self {
        Self::load_with_budget(key, ScanBudget::new())
    }

    fn load_with_budget(
        key: CatalogKey,
        mut budget: ScanBudget,
    ) -> Self {
        let dirs = command_dirs(key.path.as_deref(), &[], key.working_directory.as_deref());
        #[cfg(windows)]
        let discovery = CommandDiscovery {
            extensions: key.extensions.clone(),
            extensionless: key.extensionless,
        };
        #[cfg(not(windows))]
        let discovery = CommandDiscovery::default();
        let CommandScan {
            mut commands,
            complete,
        } = commands_in_dirs(dirs, &discovery, &mut budget);
        let mut paths = BTreeMap::new();
        // An unresolved PATH directory may contain a command that takes
        // precedence over a configured executable.
        let unresolved_path =
            key.working_directory.is_none() && has_relative_path_entry(key.path.as_deref());
        if complete && !unresolved_path {
            let configured_dirs =
                command_dirs(None, &key.binary_dirs, key.working_directory.as_deref());
            for (comparison_key, (name, path)) in
                commands_in_dirs(configured_dirs, &discovery, &mut budget).commands
            {
                if !commands.contains_key(&comparison_key)
                    && let Some(path) = path
                        .to_str()
                        .filter(|path| !path.chars().any(char::is_control))
                {
                    paths.insert(name.clone(), path.to_owned());
                    commands.insert(comparison_key, (name, path.into()));
                }
            }
        }
        Self {
            names: commands.into_values().map(|(name, _)| name).collect(),
            paths: Arc::new(paths),
            key,
        }
    }

    pub(crate) fn names(&self) -> Arc<[String]> {
        self.names.clone()
    }

    pub(crate) fn paths(&self) -> Arc<BTreeMap<String, String>> {
        self.paths.clone()
    }

    fn matches(
        &self,
        key: &CatalogKey,
    ) -> bool {
        &self.key == key
    }
}

fn has_relative_path_entry(path: Option<&OsStr>) -> bool {
    path.into_iter()
        .flat_map(executable_search_dirs)
        .any(|dir| !dir.is_absolute())
}

fn command_dirs<'a>(
    path: Option<&'a OsStr>,
    binary_dirs: &'a [PathBuf],
    working_directory: Option<&'a Path>,
) -> impl Iterator<Item = PathBuf> + 'a {
    path.into_iter()
        .flat_map(executable_search_dirs)
        .chain(binary_dirs.iter().cloned())
        .filter_map(move |dir| {
            if dir.is_absolute() {
                Some(dir)
            } else {
                Some(working_directory?.join(dir))
            }
        })
}

#[cfg(test)]
fn command_names_in_dirs<I, P>(
    dirs: I,
    _extensions: Option<&OsStr>,
) -> Vec<String>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    #[cfg(windows)]
    let discovery = CommandDiscovery {
        extensions: _extensions.map(OsStr::to_owned),
        extensionless: false,
    };
    #[cfg(not(windows))]
    let discovery = CommandDiscovery::default();
    commands_in_dirs(dirs, &discovery, &mut ScanBudget::new())
        .commands
        .into_values()
        .map(|(name, _)| name)
        .collect()
}

#[derive(Default)]
struct CommandDiscovery {
    #[cfg(windows)]
    extensions: Option<OsString>,
    #[cfg(windows)]
    extensionless: bool,
}

struct CommandScan {
    commands: BTreeMap<String, (String, PathBuf)>,
    complete: bool,
}

fn commands_in_dirs<I, P>(
    dirs: I,
    discovery: &CommandDiscovery,
    budget: &mut ScanBudget,
) -> CommandScan
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut commands = BTreeMap::new();
    let mut complete = true;
    let mut seen = HashSet::new();
    for dir in dirs {
        if budget.exhausted() {
            complete = false;
            break;
        }
        budget.entries -= 1;
        let dir = dir.as_ref();
        budget.bytes = budget.bytes.saturating_sub(dir.as_os_str().len());
        if budget.bytes == 0 {
            complete = false;
            break;
        }
        if seen.insert(dir.to_owned()) {
            complete &= scan_command_directory(dir, discovery, &mut commands, budget);
        }
    }
    CommandScan { commands, complete }
}

fn scan_command_directory(
    dir: &Path,
    discovery: &CommandDiscovery,
    commands: &mut BTreeMap<String, (String, PathBuf)>,
    budget: &mut ScanBudget,
) -> bool {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            return matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
        }
    };
    collect_commands(entries, discovery, commands, budget)
}

fn collect_commands(
    mut entries: impl Iterator<Item = std::io::Result<fs::DirEntry>>,
    discovery: &CommandDiscovery,
    commands: &mut BTreeMap<String, (String, PathBuf)>,
    budget: &mut ScanBudget,
) -> bool {
    let mut local = BTreeMap::new();
    let mut complete = true;
    while !budget.exhausted() {
        let Some(entry) = entries.next() else { break };
        budget.entries -= 1;
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Some((command, rank)) = command_name(&name, discovery) {
            let path = entry.path();
            match is_executable_file(&path) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    complete = false;
                    continue;
                }
            }
            let key = command_comparison_key(command);
            let bytes = path.as_os_str().len() + key.len() + command.len();
            if bytes > budget.bytes {
                budget.bytes = 0;
                break;
            }
            budget.bytes -= bytes;
            let candidate = (rank, path, command.to_owned());
            use std::collections::btree_map::Entry;
            match local.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(candidate);
                }
                Entry::Occupied(mut entry) if candidate < *entry.get() => {
                    entry.insert(candidate);
                }
                Entry::Occupied(_) => {}
            }
        }
    }
    // If the budget ends the scan, an unvisited file could have higher
    // PATHEXT priority on Windows.
    if budget.exhausted() {
        return false;
    }
    for (key, (_, path, command)) in local {
        commands.entry(key).or_insert((command, path));
    }
    complete
}

fn command_comparison_key(command: &str) -> String {
    if cfg!(windows) {
        command
            .chars()
            .map(|ch| {
                let mut upper = ch.to_uppercase();
                let first = upper.next().unwrap_or(ch);
                if upper.next().is_some() { ch } else { first }
            })
            .collect()
    } else {
        command.to_owned()
    }
}

fn is_executable_file(path: &Path) -> std::io::Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => check_execute_access(path),
        Ok(_) => Ok(false),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn check_execute_access(path: &Path) -> std::io::Result<bool> {
    use rustix::fs::Access;
    use rustix::fs::AtFlags;
    use rustix::fs::CWD;
    use rustix::fs::accessat;

    match accessat(CWD, path, Access::EXEC_OK, AtFlags::EACCESS) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::ACCESS | rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn check_execute_access(_: &Path) -> std::io::Result<bool> {
    Ok(true)
}

#[cfg(unix)]
fn command_name<'a>(
    name: &'a str,
    _: &CommandDiscovery,
) -> Option<(&'a str, usize)> {
    Some((name, 0))
}

#[cfg(windows)]
fn command_name<'a>(
    name: &'a str,
    discovery: &CommandDiscovery,
) -> Option<(&'a str, usize)> {
    let path = Path::new(name);
    let Some(extension) = path.extension().and_then(OsStr::to_str) else {
        return discovery.extensionless.then_some((name, 0));
    };
    let pathext = discovery.extensions.as_deref()?.to_str()?;
    let extension = format!(".{extension}");
    let rank = pathext
        .split(';')
        .position(|ext| ext.eq_ignore_ascii_case(&extension))?;
    Some((path.file_stem()?.to_str()?, rank + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn unreadable_path_entries_suppress_configured_executables() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let unreadable = root.path().join("unreadable");
        let readable = root.path().join("readable");
        let configured = root.path().join("configured");
        for dir in [&unreadable, &readable, &configured] {
            fs::create_dir(dir).unwrap();
        }
        write_executable(unreadable.join("tool"));
        write_executable(readable.join("known"));
        write_executable(configured.join("tool"));
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o111)).unwrap();
        // A privileged test runner can still list the directory. A symlink
        // loop exercises an unexpected read failure without requiring
        // privileges.
        let failing_dir = if fs::read_dir(&unreadable).is_ok() {
            let cycle = root.path().join("cycle");
            symlink(&cycle, &cycle).unwrap();
            cycle
        } else {
            unreadable.clone()
        };
        let catalog = CommandCatalog::load(CatalogKey {
            binary_dirs: vec![configured],
            path: Some(std::env::join_paths([failing_dir, readable]).unwrap()),
            ..Default::default()
        });
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(&*catalog.names(), ["known"]);
        assert!(catalog.paths().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_loop_in_path_suppresses_configured_executable() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let path_dir = root.path().join("path");
        let configured = root.path().join("configured");
        fs::create_dir(&path_dir).unwrap();
        fs::create_dir(&configured).unwrap();
        symlink("tool", path_dir.join("tool")).unwrap();
        write_executable(path_dir.join("known"));
        write_executable(configured.join("tool"));
        let key = CatalogKey {
            binary_dirs: vec![configured],
            path: Some(std::env::join_paths([&path_dir]).unwrap()),
            ..Default::default()
        };

        let incomplete = CommandCatalog::load(key.clone());
        assert_eq!(&*incomplete.names(), ["known"]);
        assert!(incomplete.paths().is_empty());

        fs::remove_file(path_dir.join("tool")).unwrap();
        symlink("missing", path_dir.join("tool")).unwrap();
        let complete = CommandCatalog::load(key);
        assert_eq!(&*complete.names(), ["known", "tool"]);
        assert!(complete.paths().contains_key("tool"));
    }

    #[test]
    fn missing_path_entries_allow_configured_executables() {
        let root = tempfile::tempdir().unwrap();
        let configured = root.path().join("configured");
        fs::create_dir(&configured).unwrap();
        write_executable(configured.join("tool"));
        let catalog = CommandCatalog::load(CatalogKey {
            binary_dirs: vec![configured],
            path: Some(std::env::join_paths([root.path().join("missing")]).unwrap()),
            #[cfg(windows)]
            extensions: Some(".EXE".into()),
            ..Default::default()
        });
        assert_eq!(&*catalog.names(), ["tool"]);
        assert!(catalog.paths().contains_key("tool"));
    }

    #[test]
    fn unresolved_path_entries_keep_known_names_but_suppress_configured_executables() {
        let root = tempfile::tempdir().unwrap();
        let known = root.path().join("known");
        let configured = root.path().join("configured");
        for dir in [&known, &configured] {
            fs::create_dir(dir).unwrap();
        }
        write_executable(known.join("on-path"));
        write_executable(configured.join("tool"));
        let config = CommandEditorConfig {
            binary_dirs: vec![configured],
            ..Default::default()
        };

        #[cfg(unix)]
        let unresolved_entries = ["", ".", "bin"];
        #[cfg(windows)]
        let unresolved_entries = [".", "bin"];
        for unresolved in unresolved_entries {
            let path = std::env::join_paths([Path::new(unresolved), &known]).unwrap();
            let environment = [("PATH".into(), path)];
            let key = CatalogKey::new(&config, Some(&environment), None, None);
            let catalog = CommandCatalog::load(key);
            assert_eq!(catalog.names().as_ref(), ["on-path"]);
            assert!(catalog.paths().is_empty());

            let key = CatalogKey::new(&config, Some(&environment), Some(root.path()), None);
            let catalog = CommandCatalog::load(key);
            assert_eq!(catalog.names().as_ref(), ["on-path", "tool"]);
            assert!(catalog.paths().contains_key("tool"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn trailing_empty_path_entry_allows_configured_executables_without_a_working_directory() {
        let root = tempfile::tempdir().unwrap();
        let known = root.path().join("known");
        let configured = root.path().join("configured");
        for dir in [&known, &configured] {
            fs::create_dir(dir).unwrap();
        }
        write_executable(known.join("on-path"));
        write_executable(configured.join("tool"));
        let config = CommandEditorConfig {
            binary_dirs: vec![configured],
            ..Default::default()
        };
        let mut path = std::env::join_paths([known]).unwrap();
        path.push(";");
        let environment = [("PATH".into(), path)];
        let key = CatalogKey::new(&config, Some(&environment), None, None);
        let known_cwd_key = CatalogKey::new(&config, Some(&environment), Some(root.path()), None);
        assert_eq!(key, known_cwd_key);
        let catalog = CommandCatalog::load(key);
        assert_eq!(catalog.names().as_ref(), ["on-path", "tool"]);
        assert!(catalog.paths().contains_key("tool"));
    }

    #[test]
    fn command_entries_before_and_after_a_read_error_keep_directory_precedence() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let later = root.path().join("later");
        for dir in [&first, &later] {
            fs::create_dir(dir).unwrap();
            write_executable(dir.join("one"));
            write_executable(dir.join("two"));
        }
        let discovery = CommandDiscovery {
            #[cfg(windows)]
            extensions: Some(".EXE".into()),
            #[cfg(windows)]
            extensionless: false,
        };
        let mut entries = fs::read_dir(&first).unwrap();
        let first_entry = entries.next().unwrap();
        let error = std::io::Error::from(ErrorKind::PermissionDenied);
        let entries = [first_entry, Err(error)].into_iter().chain(entries);
        let mut commands = BTreeMap::new();
        let mut budget = ScanBudget::new();
        assert!(!collect_commands(
            entries,
            &discovery,
            &mut commands,
            &mut budget
        ));
        assert!(scan_command_directory(
            &later,
            &discovery,
            &mut commands,
            &mut budget
        ));
        for name in ["one", "two"] {
            let (_, path) = &commands[&command_comparison_key(name)];
            assert_eq!(path.parent(), Some(first.as_path()));
        }
    }

    #[test]
    fn exhausted_scans_keep_complete_directories_and_stop_before_configured_tools() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let extra = root.path().join("extra");
        for dir in [&first, &second, &extra] {
            fs::create_dir(dir).unwrap();
        }
        write_executable(first.join("one"));
        write_executable(second.join("two"));
        write_executable(second.join("three"));
        write_executable(extra.join("two"));
        let first_dir_bytes = first.as_os_str().len();
        let config = CommandEditorConfig {
            binary_dirs: vec![extra],
            ..Default::default()
        };
        let env = [(
            "PATH".into(),
            std::env::join_paths([first, second]).unwrap(),
        )];
        let key = CatalogKey::new(&config, Some(&env), None, None);
        let limited = CommandCatalog::load_with_budget(
            key.clone(),
            ScanBudget {
                entries: 4,
                ..ScanBudget::new()
            },
        );
        assert_eq!(&*limited.names(), ["one"]);
        assert!(limited.paths().is_empty());
        for budget in [
            ScanBudget {
                deadline: Instant::now(),
                ..ScanBudget::new()
            },
            ScanBudget {
                bytes: 1,
                ..ScanBudget::new()
            },
            ScanBudget {
                // Enough for the directory, too little for its executable.
                bytes: first_dir_bytes + 1,
                ..ScanBudget::new()
            },
        ] {
            let catalog = CommandCatalog::load_with_budget(key.clone(), budget);
            assert!(catalog.names().is_empty());
            assert!(catalog.paths().is_empty());
        }
    }

    #[test]
    fn absolute_search_paths_share_one_scan_and_cached_catalog_across_nine_directories() {
        let root = tempfile::tempdir().unwrap();
        let path_dir = root.path().join("path-bin");
        let config_dir = root.path().join("config-bin");
        fs::create_dir(&path_dir).unwrap();
        fs::create_dir(&config_dir).unwrap();
        write_executable(path_dir.join("path-tool"));
        write_executable(config_dir.join("config-tool"));
        let config = CommandEditorConfig {
            binary_dirs: vec![config_dir],
            ..Default::default()
        };
        let environment = [("PATH".into(), std::env::join_paths([path_dir]).unwrap())];
        let keys = (0..9)
            .map(|index| {
                let cwd = root.path().join(index.to_string());
                CatalogKey::new(&config, Some(&environment), Some(&cwd), None)
            })
            .collect::<Vec<_>>();
        let mut catalogs = CommandCatalogs::default();
        let mut requested = Vec::new();
        for key in &keys {
            catalogs.get_or_load(key.clone(), |key| {
                requested.push(key);
                true
            });
        }
        assert_eq!(requested.len(), 1);
        catalogs.finish(CommandCatalog::load(requested.pop().unwrap()));
        for key in keys {
            let catalog = catalogs.get_or_load(key, |_| panic!("fresh catalog should be shared"));
            assert_eq!(catalog.names().as_ref(), ["config-tool", "path-tool"]);
            assert!(catalog.paths().contains_key("config-tool"));
        }
    }

    #[test]
    fn relative_search_dirs_and_empty_path_entries_follow_platform_rules() {
        let root = tempfile::tempdir().unwrap();
        let config = CommandEditorConfig {
            binary_dirs: vec!["extra".into()],
            ..Default::default()
        };
        let empty_path = [("PATH".into(), OsString::new())];
        let explicit_dot = [("PATH".into(), OsString::from("."))];
        for cwd in ["first", "second"] {
            let directory = root.path().join(cwd);
            fs::create_dir_all(directory.join("extra")).unwrap();
            write_executable(directory.join(format!("{cwd}-path-tool")));
            write_executable(directory.join("extra").join(format!("{cwd}-config-tool")));
            let expected = [format!("{cwd}-config-tool"), format!("{cwd}-path-tool")];
            let key = CatalogKey::new(&config, Some(&explicit_dot), Some(&directory), None);
            assert_eq!(CommandCatalog::load(key).names().as_ref(), &expected);

            let key = CatalogKey::new(&config, Some(&empty_path), Some(&directory), None);
            let expected_empty_path = if cfg!(windows) {
                &expected[..1]
            } else {
                &expected[..]
            };
            assert_eq!(
                CommandCatalog::load(key).names().as_ref(),
                expected_empty_path
            );

            let key = CatalogKey::new(&config, Some(&[]), Some(&directory), None);
            assert_eq!(CommandCatalog::load(key).names().as_ref(), &expected[..1]);

            let config = CommandEditorConfig {
                binary_dirs: Vec::new(),
                ..Default::default()
            };
            let key = CatalogKey::new(&config, Some(&explicit_dot), Some(&directory), None);
            assert_eq!(CommandCatalog::load(key).names().as_ref(), &expected[1..]);
        }
    }

    #[test]
    fn catalogs_load_independently_and_keep_late_results_with_their_own_key() {
        let slow = CatalogKey {
            working_directory: Some("slow".into()),
            ..CatalogKey::default()
        };
        let fast = CatalogKey {
            working_directory: Some("fast".into()),
            ..CatalogKey::default()
        };
        let mut catalogs = CommandCatalogs::default();
        let mut requested = Vec::new();
        for key in [&slow, &slow, &fast] {
            let catalog = catalogs.get_or_load(key.clone(), |key| {
                requested.push(key);
                true
            });
            assert!(catalog.names().is_empty());
        }
        assert_eq!(requested, [slow.clone(), fast.clone()]);

        catalogs.finish(CommandCatalog {
            key: fast.clone(),
            names: Arc::from(["fast-tool".to_owned()]),
            ..CommandCatalog::default()
        });
        catalogs.finish(CommandCatalog {
            key: slow.clone(),
            names: Arc::from(["slow-tool".to_owned()]),
            ..CommandCatalog::default()
        });
        let unexpected_load = |_| panic!("fresh catalogs should not reload");
        assert_eq!(
            &*catalogs.get_or_load(fast, unexpected_load).names(),
            ["fast-tool"]
        );
        assert_eq!(
            &*catalogs.get_or_load(slow, unexpected_load).names(),
            ["slow-tool"]
        );
    }

    #[test]
    fn refreshing_a_catalog_reuses_unchanged_names_and_updates_paths() {
        let key = CatalogKey::default();
        let mut catalogs = CommandCatalogs::default();
        let load = |name: &str, path: &str| CommandCatalog {
            key: key.clone(),
            names: Arc::from([name.to_owned()]),
            paths: Arc::new(BTreeMap::from([(name.to_owned(), path.to_owned())])),
        };
        let initial = load("tool", "/old/tool");
        let names = initial.names();
        catalogs.get_or_load(key.clone(), |_| true);
        catalogs.finish(initial);

        for (name, path) in [("tool", "/new/tool"), ("other", "/new/other")] {
            catalogs.loaded.back_mut().unwrap().1 -= CATALOG_REFRESH;
            catalogs.get_or_load(key.clone(), |_| true);
            catalogs.finish(load(name, path));
            let refreshed = catalogs.get_or_load(key.clone(), |_| panic!("catalog is fresh"));
            assert_eq!(Arc::ptr_eq(&names, &refreshed.names()), name == "tool");
            assert_eq!(&refreshed.paths()[name], path);
        }
    }

    #[cfg(windows)]
    #[test]
    fn catalog_includes_file_symlinks_with_an_executable_extension() {
        use std::os::windows::fs::symlink_dir;
        use std::os::windows::fs::symlink_file;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let target = dir.join("target.dat");
        let link = dir.join("tool.exe");
        fs::write(&target, []).unwrap();
        if let Err(error) = symlink_file(&target, &link) {
            // Windows requires Developer Mode or the symlink privilege.
            if error.raw_os_error() == Some(1314) {
                return;
            }
            panic!("could not create a file symlink: {error}");
        }
        symlink_file(dir.join("missing"), dir.join("broken.exe")).unwrap();
        let directory = dir.join("target-dir");
        fs::create_dir(&directory).unwrap();
        symlink_dir(&directory, dir.join("directory.exe")).unwrap();
        let catalog = CommandCatalog::load(CatalogKey {
            binary_dirs: vec![dir.into()],
            extensions: Some(".EXE".into()),
            ..Default::default()
        });
        assert_eq!(catalog.names().as_ref(), ["tool"]);
        assert_eq!(catalog.paths()["tool"], link.to_str().unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn git_bash_catalog_includes_an_extensionless_launcher() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("script"), "#!/bin/bash\n").unwrap();
        fs::write(root.path().join("tool.exe"), "").unwrap();
        let config = CommandEditorConfig {
            binary_dirs: vec![root.path().into()],
            ..Default::default()
        };
        let environment = [("PATHEXT".into(), ".EXE".into())];
        let load = |shell| {
            CommandCatalog::load(CatalogKey::new(
                &config,
                Some(&environment),
                None,
                Some(shell),
            ))
        };
        assert_eq!(&*load(hooks41::Shell::Bash).names(), ["script", "tool"]);
        assert_eq!(&*load(hooks41::Shell::PowerShell).names(), ["tool"]);
    }

    #[cfg(windows)]
    #[test]
    fn path_wins_over_a_configured_command_with_different_capitalization() {
        let root = tempfile::tempdir().unwrap();
        let on_path = root.path().join("path");
        let configured = root.path().join("configured");
        for (directory, filename) in [(&on_path, "Tool.exe"), (&configured, "tool.exe")] {
            fs::create_dir(directory).unwrap();
            fs::write(directory.join(filename), "").unwrap();
        }
        let catalog = CommandCatalog::load(CatalogKey {
            binary_dirs: vec![configured],
            path: Some(std::env::join_paths([on_path]).unwrap()),
            extensions: Some(".EXE".into()),
            ..Default::default()
        });
        assert_eq!(catalog.names().as_ref(), ["Tool"]);
        assert!(catalog.paths().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn extension_priority_breaks_ties_within_the_first_search_directory() {
        let root = unique_test_dir("pathext-order");
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let command = first.join("tool.cmd");
        let executable = first.join("tool.exe");
        for path in [&command, &executable, &second.join("tool.exe")] {
            fs::write(path, "").unwrap();
        }
        for (extensions, expected) in [(".EXE;.CMD", executable), (".CMD;.EXE", command)] {
            assert_eq!(
                commands_in_dirs(
                    [&first, &second],
                    &CommandDiscovery {
                        extensions: Some(extensions.into()),
                        extensionless: false,
                    },
                    &mut ScanBudget::new()
                )
                .commands["TOOL"]
                    .1,
                expected
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn command_names_include_executable_files_only() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        let root = unique_test_dir("path-commands");
        fs::create_dir_all(root.join("bin")).expect("create bin dir");
        fs::write(root.join("bin/rg"), "").expect("write executable");
        fs::write(root.join("bin/readme"), "").expect("write non-executable");
        let mut permissions = fs::metadata(root.join("bin/rg"))
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(root.join("bin/rg"), permissions).expect("set permissions");
        symlink("rg", root.join("bin/ripgrep")).expect("link to executable");
        symlink("readme", root.join("bin/readme-link")).expect("link to non-executable");
        symlink("missing", root.join("bin/broken-link")).expect("link to missing target");
        symlink(".", root.join("bin/directory-link")).expect("link to directory");

        assert_eq!(
            command_names_in_dirs([root.join("bin")], None),
            vec!["rg", "ripgrep"]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn command_names_are_sorted_and_deduplicated() {
        let root = unique_test_dir("path-dedupe");
        fs::create_dir_all(root.join("a")).expect("create dir");
        fs::create_dir_all(root.join("b")).expect("create dir");
        write_executable(root.join("a/git"));
        write_executable(root.join("b/cargo"));
        write_executable(root.join("b/git"));

        assert_eq!(
            command_names_in_dirs([root.join("a"), root.join("b")], Some(OsStr::new(".EXE"))),
            vec!["cargo", "git"]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn command_dirs_keep_path_before_config_dirs() {
        let root = unique_test_dir("config-binary-dirs");
        let path_dir = root.join("path-bin");
        let config_dir = root.join("config-bin");
        let path = std::env::join_paths([path_dir.as_path()]).expect("join path");

        assert_eq!(
            command_dirs(
                Some(path.as_os_str()),
                std::slice::from_ref(&config_dir),
                None,
            )
            .collect::<Vec<_>>(),
            vec![path_dir, config_dir]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn config_binary_dirs_contribute_command_names() {
        let root = unique_test_dir("config-binary-dir-commands");
        let binary_dir = root.join("home").join(".cargo").join("bin");
        fs::create_dir_all(&binary_dir).expect("create binary dir");
        write_executable(binary_dir.join("cargo"));

        let dirs = command_dirs(None, std::slice::from_ref(&binary_dir), None);

        assert_eq!(
            command_names_in_dirs(dirs, Some(OsStr::new(".EXE"))),
            vec!["cargo"]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn catalog_refreshes_when_config_binary_dirs_change() {
        let root = unique_test_dir("catalog-refresh");
        let first_dir = root.join("first");
        let second_dir = root.join("second");
        fs::create_dir_all(&first_dir).expect("create first dir");
        fs::create_dir_all(&second_dir).expect("create second dir");
        write_executable(first_dir.join("first-tool"));
        write_executable(second_dir.join("second-tool"));

        let first = CommandEditorConfig {
            binary_dirs: vec![first_dir],
            ..CommandEditorConfig::default()
        };
        let second = CommandEditorConfig {
            binary_dirs: vec![second_dir],
            ..CommandEditorConfig::default()
        };
        let first_key = CatalogKey::new(&first, Some(&[]), Some(&root), None);
        let second_key = CatalogKey::new(&second, Some(&[]), Some(&root), None);
        let catalog = CommandCatalog::load(first_key);

        assert!(catalog.names().contains(&"first-tool".to_owned()));
        assert!(!catalog.names().contains(&"second-tool".to_owned()));
        assert!(!catalog.matches(&second_key));
        let catalog = CommandCatalog::load(second_key);
        assert!(!catalog.names().contains(&"first-tool".to_owned()));
        assert!(catalog.names().contains(&"second-tool".to_owned()));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn forwarded_catalogs_use_their_own_path_and_launch_directory() {
        let root = unique_test_dir("forwarded-catalog");
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(first.join("bin")).unwrap();
        fs::create_dir_all(second.join("tools")).unwrap();
        write_executable(first.join("bin/first-tool"));
        write_executable(second.join("tools/second-tool"));
        let config = CommandEditorConfig {
            binary_dirs: Vec::new(),
            ..CommandEditorConfig::default()
        };
        let first_env = [
            ("PATH".into(), "bin".into()),
            ("PATHEXT".into(), ".EXE".into()),
        ];
        let second_env = [
            ("PATH".into(), "tools".into()),
            ("PATHEXT".into(), ".EXE".into()),
        ];
        let first_key = CatalogKey::new(&config, Some(&first_env), Some(&first), None);
        let second_key = CatalogKey::new(&config, Some(&second_env), Some(&second), None);
        let catalog = CommandCatalog::load(first_key);
        assert_eq!(catalog.names().as_ref(), ["first-tool"]);
        assert!(!catalog.matches(&second_key));
        assert_eq!(
            CommandCatalog::load(second_key).names().as_ref(),
            ["second-tool"]
        );
        #[cfg(windows)]
        {
            let env = [
                ("path".into(), "bin".into()),
                ("pathext".into(), ".CMD".into()),
            ];
            let key = CatalogKey::new(&config, Some(&env), Some(&first), None);
            assert!(!catalog.matches(&key));
            assert!(CommandCatalog::load(key).names().is_empty());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    fn write_executable(path: std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        fs::write(&path, "").expect("write executable");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("set permissions");
    }

    #[cfg(windows)]
    fn write_executable(path: std::path::PathBuf) {
        fs::write(path.with_extension("exe"), "").expect("write executable");
    }

    fn unique_test_dir(label: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "term41-command-catalog-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&path);
        path
    }
}
