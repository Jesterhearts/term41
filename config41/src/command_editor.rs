#[cfg(feature = "file-config")]
use std::collections::BTreeMap;
#[cfg(feature = "file-config")]
use std::collections::HashSet;
#[cfg(test)]
#[cfg(feature = "file-config")]
use std::fs;
#[cfg(feature = "file-config")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

pub use command_data41::CommandCompletion as CommandCompletionConfig;
pub use command_data41::SubcommandCompletion as SubcommandCompletionConfig;
use command_data41::has_unsupported_shell_controls;
#[cfg(feature = "file-config")]
use indexmap::IndexMap;
use serde::Deserialize;
#[cfg(feature = "file-config")]
use serde::Deserializer;

use crate::dedupe_paths;
use crate::deserialize::HistoryLimit;
#[cfg(feature = "file-config")]
use crate::expand_path;

pub(crate) const KEEP_ALL_PERSISTENT_HISTORY: usize = usize::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandEditorConfig {
    pub enabled: bool,
    pub vim_mode: bool,
    pub completions: Arc<[String]>,
    pub completion_files: Vec<PathBuf>,
    pub command_completions: Arc<[CommandCompletionConfig]>,
    pub binary_dirs: Vec<PathBuf>,
    pub merge_extra_dirs: bool,
    pub deep_history_integration: bool,
    pub max_history: usize,
    pub max_persistent_history_per_dir: usize,
}

impl Default for CommandEditorConfig {
    fn default() -> Self {
        #[cfg(feature = "file-config")]
        let dirs = dedupe_paths(default_binary_dirs());
        #[cfg(not(feature = "file-config"))]
        let dirs = Vec::new();
        Self::with_dirs(dirs)
    }
}
impl CommandEditorConfig {
    fn with_dirs(binary_dirs: Vec<PathBuf>) -> Self {
        Self {
            enabled: false,
            vim_mode: false,
            completions: Arc::default(),
            completion_files: Vec::new(),
            command_completions: Arc::default(),
            binary_dirs,
            merge_extra_dirs: true,
            deep_history_integration: false,
            max_history: 200,
            max_persistent_history_per_dir: 200,
        }
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct CommandEditorSettings {
    /// Enable inline shell editing. Disabled by default so the
    /// normal keyboard path remains unchanged unless the user opts in.
    #[serde(deserialize_with = "crate::deserialize::bool_opt")]
    #[serde(default)]
    enabled: Option<bool>,
    /// Start the command editor in a vim-like normal mode and interpret
    /// unmodified keys as modal editing commands.
    #[serde(deserialize_with = "crate::deserialize::bool_opt")]
    #[serde(default)]
    vim_mode: Option<bool>,
    /// Static completion candidates. Recent command history is always added
    /// at runtime by the editor.
    #[serde(default)]
    completions: Option<Vec<String>>,
    /// JSON files containing command-specific subcommand and argument
    /// completion definitions.
    #[serde(default)]
    completion_files: Option<Vec<PathBuf>>,
    /// Extra executable directories scanned by the command editor.
    #[serde(default)]
    binary_dirs: Option<Vec<PathBuf>>,
    /// When true, `binary_dirs` is appended to the platform default list.
    /// When false, `binary_dirs` replaces the default list.
    #[serde(deserialize_with = "crate::deserialize::bool_opt")]
    #[serde(default)]
    merge_extra_dirs: Option<bool>,
    /// When true, attempt to discover the user's active shell history and
    /// merge it into command editor history navigation/completion.
    #[serde(deserialize_with = "crate::deserialize::bool_opt")]
    #[serde(default)]
    deep_history_integration: Option<bool>,
    #[serde(default)]
    pub(crate) max_history: HistoryLimit<usize>,
    /// Maximum persisted command-editor entries retained for one cwd key.
    #[serde(default)]
    pub(crate) max_persistent_history_per_dir: HistoryLimit<usize>,
}

#[cfg(feature = "file-config")]
pub(crate) fn build_command_editor(raw: Option<CommandEditorSettings>) -> CommandEditorConfig {
    let mut settings = raw.unwrap_or_default();
    let files = settings
        .completion_files
        .take()
        .unwrap_or_default()
        .into_iter()
        .map(|path| {
            let path = expand_path(path);
            std::path::absolute(&path).unwrap_or(path)
        });
    settings.completion_files = Some(files.collect());
    resolve_editor(Some(settings), default_binary_dirs(), BinaryDirsMode::File)
}

#[derive(Clone, Copy)]
pub(crate) enum BinaryDirsMode {
    Embedded,
    #[cfg(feature = "file-config")]
    File,
}

pub(crate) fn resolve_editor(
    raw: Option<CommandEditorSettings>,
    dirs: Vec<PathBuf>,
    mode: BinaryDirsMode,
) -> CommandEditorConfig {
    let settings = raw.unwrap_or_default();
    let completion_files = dedupe_paths(settings.completion_files.unwrap_or_default());
    let defaults = CommandEditorConfig::with_dirs(Vec::new());
    let merge_extra_dirs = settings.merge_extra_dirs.unwrap_or(match mode {
        BinaryDirsMode::Embedded => settings.binary_dirs.is_none(),
        #[cfg(feature = "file-config")]
        BinaryDirsMode::File => true,
    });
    let binary_dirs = match settings.binary_dirs {
        None if matches!(mode, BinaryDirsMode::Embedded) => dedupe_paths(dirs),
        configured => {
            let configured = configured.unwrap_or_default();
            #[cfg(feature = "file-config")]
            let configured = match mode {
                BinaryDirsMode::Embedded => configured,
                BinaryDirsMode::File => configured.into_iter().map(expand_path).collect(),
            };
            build_command_editor_binary_dirs(dirs, configured, merge_extra_dirs)
        }
    };
    let mut completions = settings.completions.unwrap_or_default();
    completions.retain(|text| !has_unsupported_shell_controls(text));
    CommandEditorConfig {
        enabled: settings.enabled.unwrap_or(defaults.enabled),
        vim_mode: settings.vim_mode.unwrap_or(defaults.vim_mode),
        completions: completions.into(),
        completion_files,
        command_completions: Arc::default(),
        binary_dirs,
        merge_extra_dirs,
        deep_history_integration: settings
            .deep_history_integration
            .unwrap_or(defaults.deep_history_integration),
        max_history: settings
            .max_history
            .value()
            .unwrap_or(defaults.max_history)
            .max(1),
        max_persistent_history_per_dir: settings
            .max_persistent_history_per_dir
            .value()
            .unwrap_or(defaults.max_persistent_history_per_dir)
            .max(1),
    }
}

// Keep normalized file entries in source order until they are merged for
// publication.
#[cfg(feature = "file-config")]
#[derive(Default)]
pub(crate) struct CompletionCatalogs(BTreeMap<PathBuf, Vec<CommandCompletionConfig>>);

#[cfg(feature = "file-config")]
impl CompletionCatalogs {
    #[cfg(test)]
    pub(crate) fn refresh(
        &mut self,
        editor: &mut CommandEditorConfig,
        reload: impl Fn(&Path) -> bool,
    ) {
        use std::time::Duration;
        use std::time::Instant;

        for path in &editor.completion_files {
            if reload(path) || !self.0.contains_key(path) {
                let deadline = Instant::now() + Duration::from_secs(5);
                // The watcher retries temporary lease conflicts instead of
                // discarding the catalog's initial entries.
                let result = loop {
                    match read_catalog(path) {
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        result => break result,
                    }
                };
                self.apply(path.clone(), result.unwrap());
            }
        }
        self.update_editor(editor);
    }

    pub(crate) fn apply(
        &mut self,
        path: PathBuf,
        result: Option<Vec<CommandCompletionConfig>>,
    ) {
        if let Some(entries) = result {
            self.0.insert(path, entries);
        }
    }

    pub(crate) fn update_editor(
        &mut self,
        editor: &mut CommandEditorConfig,
    ) {
        editor.command_completions = self.merge(&editor.completion_files).into();
    }

    pub(crate) fn merge(
        &mut self,
        paths: &[PathBuf],
    ) -> Vec<CommandCompletionConfig> {
        let mut configured: HashSet<_> = paths.iter().collect();
        self.0.retain(|path, _| configured.contains(path));
        merge_command_completions(
            paths
                .iter()
                .filter(|path| configured.remove(*path))
                .filter_map(|path| self.0.get(path))
                .flatten(),
        )
    }
}

#[cfg(feature = "file-config")]
pub(crate) fn read_catalog(path: &Path) -> std::io::Result<Option<Vec<CommandCompletionConfig>>> {
    match load_command_completion_file(path) {
        Ok(loaded) => Ok(Some(loaded.into_command_completions())),
        Err(CommandCompletionLoadError::Io(error))
            if error.kind() == std::io::ErrorKind::WouldBlock =>
        {
            Err(error)
        }
        Err(error) => {
            warn!(
                "failed to load command completion file {}: {error}",
                path.display()
            );
            Ok(None)
        }
    }
}

#[cfg(feature = "file-config")]
fn load_command_completion_file(
    path: &Path
) -> Result<CommandCompletionFile, CommandCompletionLoadError> {
    const MAX_CATALOG_BYTES: u64 = 8 * 1024 * 1024;
    let contents = utils41::regular_file::read_completed_text(path, MAX_CATALOG_BYTES)
        .map_err(CommandCompletionLoadError::Io)?;
    serde_json::from_str(&contents).map_err(CommandCompletionLoadError::Json)
}

#[derive(Debug, thiserror::Error)]
#[cfg(feature = "file-config")]
enum CommandCompletionLoadError {
    #[error(transparent)]
    Io(std::io::Error),
    #[error(transparent)]
    Json(serde_json::Error),
}

#[derive(Deserialize)]
#[serde(untagged)]
#[cfg(feature = "file-config")]
enum CommandCompletionFile {
    Wrapped {
        commands: Vec<JsonCommandCompletion>,
    },
    List(Vec<JsonCommandCompletion>),
    Single(JsonCommandCompletion),
}

#[cfg(feature = "file-config")]
impl CommandCompletionFile {
    fn into_command_completions(self) -> Vec<CommandCompletionConfig> {
        match self {
            Self::Wrapped { commands } | Self::List(commands) => {
                normalize_command_completions(commands)
            }
            Self::Single(command) => normalize_command_completions([command]),
        }
    }
}

#[derive(Deserialize)]
#[cfg(feature = "file-config")]
struct JsonCommandCompletion {
    command: String,
    #[serde(default, deserialize_with = "deserialize_json_subcommands")]
    subcommands: Vec<JsonSubcommandCompletion>,
}

#[derive(Debug, Clone)]
#[cfg(feature = "file-config")]
struct JsonSubcommandCompletion {
    name: String,
    arguments: Vec<String>,
}

#[cfg(feature = "file-config")]
fn deserialize_json_subcommands<'de, D>(
    deserializer: D
) -> Result<Vec<JsonSubcommandCompletion>, D::Error>
where
    D: Deserializer<'de>,
{
    let subcommands = JsonSubcommands::deserialize(deserializer)?;
    Ok(match subcommands {
        JsonSubcommands::List(items) => items
            .into_iter()
            .map(JsonSubcommandListEntry::into_subcommand)
            .collect(),
        JsonSubcommands::Map(items) => items
            .into_iter()
            .map(|(name, value)| value.into_subcommand(name))
            .collect(),
    })
}

#[derive(Deserialize)]
#[serde(untagged)]
#[cfg(feature = "file-config")]
enum JsonSubcommands {
    List(Vec<JsonSubcommandListEntry>),
    // A repeated JSON key replaces its value without moving its first position.
    Map(IndexMap<String, JsonSubcommandValue>),
}

#[derive(Deserialize)]
#[serde(untagged)]
#[cfg(feature = "file-config")]
enum JsonSubcommandListEntry {
    Detail {
        name: String,
        #[serde(default)]
        arguments: Vec<String>,
    },
    Name(String),
}

#[cfg(feature = "file-config")]
impl JsonSubcommandListEntry {
    fn into_subcommand(self) -> JsonSubcommandCompletion {
        match self {
            Self::Detail { name, arguments } => JsonSubcommandCompletion { name, arguments },
            Self::Name(name) => JsonSubcommandCompletion {
                name,
                arguments: Vec::new(),
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
#[cfg(feature = "file-config")]
enum JsonSubcommandValue {
    Arguments(Vec<String>),
    Detail {
        #[serde(default)]
        arguments: Vec<String>,
    },
}

#[cfg(feature = "file-config")]
impl JsonSubcommandValue {
    fn into_subcommand(
        self,
        name: String,
    ) -> JsonSubcommandCompletion {
        match self {
            Self::Arguments(arguments) | Self::Detail { arguments } => {
                JsonSubcommandCompletion { name, arguments }
            }
        }
    }
}

#[cfg(feature = "file-config")]
fn normalize_command_completions(
    commands: impl IntoIterator<Item = JsonCommandCompletion>
) -> Vec<CommandCompletionConfig> {
    commands
        .into_iter()
        .filter(|command| !has_unsupported_shell_controls(&command.command))
        .filter_map(|command| {
            let name = command.command.trim();
            (!name.is_empty()).then(|| CommandCompletionConfig {
                command: name.to_owned(),
                subcommands: normalize_subcommands(command.subcommands),
            })
        })
        .collect()
}

#[cfg(feature = "file-config")]
fn normalize_subcommands(
    subcommands: impl IntoIterator<Item = JsonSubcommandCompletion>
) -> Vec<SubcommandCompletionConfig> {
    subcommands
        .into_iter()
        .filter(|subcommand| !has_unsupported_shell_controls(&subcommand.name))
        .filter_map(|mut subcommand| {
            let name = subcommand.name.trim();
            (!name.is_empty()).then(|| {
                subcommand
                    .arguments
                    .retain(|text| !has_unsupported_shell_controls(text));
                SubcommandCompletionConfig {
                    name: name.to_owned(),
                    arguments: subcommand.arguments,
                }
            })
        })
        .collect()
}

#[cfg(feature = "file-config")]
fn merge_command_completions<'a>(
    commands: impl IntoIterator<Item = &'a CommandCompletionConfig>
) -> Vec<CommandCompletionConfig> {
    group_by_name(
        commands
            .into_iter()
            .map(|entry| (entry.command.as_str(), entry.subcommands.as_slice())),
    )
    .into_iter()
    .map(|(command, subcommands)| CommandCompletionConfig {
        command: command.to_owned(),
        subcommands: merge_subcommand_completions(subcommands.into_iter().flatten()),
    })
    .collect()
}

#[cfg(feature = "file-config")]
fn merge_subcommand_completions<'a>(
    subcommands: impl IntoIterator<Item = &'a SubcommandCompletionConfig>
) -> Vec<SubcommandCompletionConfig> {
    group_by_name(
        subcommands
            .into_iter()
            .map(|entry| (entry.name.as_str(), entry.arguments.as_slice())),
    )
    .into_iter()
    .map(|(name, arguments)| {
        let mut seen = HashSet::new();
        let arguments = arguments
            .into_iter()
            .flatten()
            .filter(|argument| !argument.is_empty() && seen.insert(argument.as_str()))
            .cloned()
            .collect();
        SubcommandCompletionConfig {
            name: name.to_owned(),
            arguments,
        }
    })
    .collect()
}

#[cfg(feature = "file-config")]
fn group_by_name<'a, T>(
    entries: impl IntoIterator<Item = (&'a str, T)>
) -> IndexMap<&'a str, Vec<T>> {
    let mut groups = IndexMap::new();
    for (name, value) in entries {
        groups.entry(name).or_insert_with(Vec::new).push(value);
    }
    groups
}

fn build_command_editor_binary_dirs(
    default_dirs: Vec<PathBuf>,
    configured_dirs: Vec<PathBuf>,
    merge_extra_dirs: bool,
) -> Vec<PathBuf> {
    if merge_extra_dirs {
        return dedupe_paths(default_dirs.into_iter().chain(configured_dirs));
    }
    dedupe_paths(configured_dirs)
}

#[cfg(feature = "file-config")]
fn default_binary_dirs() -> Vec<PathBuf> {
    default_binary_dirs_for(
        dirs::executable_dir(),
        dirs::home_dir().as_deref(),
        platform_binary_dirs(),
    )
}

#[cfg(feature = "file-config")]
fn default_binary_dirs_for(
    executable_dir: Option<PathBuf>,
    home: Option<&Path>,
    platform_dirs: impl IntoIterator<Item = PathBuf>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = executable_dir {
        dirs.push(dir);
    }
    if let Some(home) = home {
        dirs.extend([
            home.join(".cargo").join("bin"),
            home.join("bin"),
            home.join("go").join("bin"),
            home.join(".bun").join("bin"),
            home.join(".deno").join("bin"),
            home.join(".local").join("share").join("pnpm"),
        ]);
    }
    dirs.extend(platform_dirs);
    dirs
}

#[cfg(unix)]
#[cfg(feature = "file-config")]
fn platform_binary_dirs() -> Vec<PathBuf> {
    [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/local/sbin",
        "/opt/local/bin",
        "/home/linuxbrew/.linuxbrew/bin",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

#[cfg(windows)]
#[cfg(feature = "file-config")]
fn platform_binary_dirs() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(feature = "file-config")]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_dirs_merge_with_defaults() {
        let home = PathBuf::from("/tmp/term41-home");
        let default_dirs = default_binary_dirs_for(
            Some(home.join(".local").join("bin")),
            Some(&home),
            [PathBuf::from("/usr/local/bin")],
        );

        assert_eq!(
            build_command_editor_binary_dirs(
                default_dirs,
                vec![home.join(".cargo").join("bin"), home.join("tools")],
                true,
            ),
            vec![
                home.join(".local").join("bin"),
                home.join(".cargo").join("bin"),
                home.join("bin"),
                home.join("go").join("bin"),
                home.join(".bun").join("bin"),
                home.join(".deno").join("bin"),
                home.join(".local").join("share").join("pnpm"),
                PathBuf::from("/usr/local/bin"),
                home.join("tools"),
            ]
        );
    }

    #[test]
    fn binary_dirs_replace_defaults_when_merge_disabled() {
        let home = PathBuf::from("/tmp/term41-home");

        assert_eq!(
            build_command_editor_binary_dirs(
                vec![
                    home.join(".cargo").join("bin"),
                    home.join(".local").join("bin")
                ],
                vec![home.join("tools"), home.join("tools")],
                false,
            ),
            vec![home.join("tools")]
        );
    }

    #[test]
    fn history_limits_are_clamped_to_one() {
        let config = build_command_editor(Some(CommandEditorSettings {
            max_history: HistoryLimit::Valid(0),
            max_persistent_history_per_dir: HistoryLimit::Valid(0),
            ..CommandEditorSettings::default()
        }));

        assert_eq!(config.max_history, 1);
        assert_eq!(config.max_persistent_history_per_dir, 1);
    }

    #[test]
    fn configured_completions_drop_unsupported_controls_and_keep_newlines_and_tabs() {
        let settings = CommandEditorSettings {
            completions: Some(
                ["keep\ttab", "keep\nnewline", "drop\x00", "drop\u{0085}"]
                    .map(str::to_owned)
                    .into(),
            ),
            ..Default::default()
        };
        let config = build_command_editor(Some(settings));
        assert_eq!(config.completions.as_ref(), ["keep\ttab", "keep\nnewline"]);

        let catalog: CommandCompletionFile = serde_json::from_str(
            r#"[
                {"command":"drop\u001b"},
                {"command":"\rtrimmed"},
                {"command":" tool ", "subcommands":[
                    {"name":"drop\u007f"},
                    {"name":" run ", "arguments":["keep\ttab", "keep\nnewline", "drop\u0085"]}
                ]}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            catalog.into_command_completions(),
            [CommandCompletionConfig {
                command: "tool".into(),
                subcommands: vec![SubcommandCompletionConfig {
                    name: "run".into(),
                    arguments: ["keep\ttab", "keep\nnewline"].map(str::to_owned).into(),
                }],
            }]
        );
    }

    #[test]
    fn completion_files_deduplicate_resolved_paths_in_first_seen_order() {
        let root = std::env::current_dir().unwrap();
        let first = root.join("z-first.json");
        let second = root.join("a-second.json");
        let config = build_command_editor(Some(CommandEditorSettings {
            completion_files: Some(vec![
                PathBuf::from("z-first.json"),
                second.clone(),
                first.clone(),
                PathBuf::from("a-second.json"),
            ]),
            ..Default::default()
        }));

        assert_eq!(config.completion_files, [first, second]);
    }

    #[test]
    fn completion_files_load_wrapped_json_commands() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("commands.json");
        fs::write(
            &path,
            r#"
{
  "commands": [
    {
      "command": "cargo",
      "subcommands": [
        { "name": "build", "arguments": ["--release", "--workspace"] }
      ]
    }
  ]
}
"#,
        )
        .expect("write completion file");

        let mut config = build_command_editor(Some(CommandEditorSettings {
            completion_files: Some(vec![path.clone()]),
            ..CommandEditorSettings::default()
        }));
        CompletionCatalogs::default().refresh(&mut config, |_| true);

        assert_eq!(config.completion_files, [path]);
        assert_eq!(
            config.command_completions.as_ref(),
            [CommandCompletionConfig {
                command: "cargo".to_owned(),
                subcommands: vec![SubcommandCompletionConfig {
                    name: "build".to_owned(),
                    arguments: vec!["--release".to_owned(), "--workspace".to_owned()],
                }],
            }]
        );
    }

    #[test]
    fn completion_files_load_map_subcommands_and_merge_duplicates() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("commands.json");
        fs::write(
            &path,
            r#"
[
  {
    "command": "cargo",
    "subcommands": {
      "build": ["--superseded"],
      "test": { "arguments": ["--workspace"] },
      "build": ["--release"]
    }
  },
  {
    "command": "cargo",
    "subcommands": {
      "build": ["--release", "--all-targets"]
    }
  }
]
"#,
        )
        .expect("write completion file");

        let mut config = build_command_editor(Some(CommandEditorSettings {
            completion_files: Some(vec![path]),
            ..CommandEditorSettings::default()
        }));
        CompletionCatalogs::default().refresh(&mut config, |_| true);

        assert_eq!(
            config.command_completions.as_ref(),
            [CommandCompletionConfig {
                command: "cargo".to_owned(),
                subcommands: vec![
                    SubcommandCompletionConfig {
                        name: "build".to_owned(),
                        arguments: vec!["--release".to_owned(), "--all-targets".to_owned()],
                    },
                    SubcommandCompletionConfig {
                        name: "test".to_owned(),
                        arguments: vec!["--workspace".to_owned()],
                    },
                ],
            }]
        );
    }

    #[test]
    fn merging_catalogs_preserves_first_seen_order_at_every_level() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("z-first.json");
        let second = root.path().join("a-second.json");
        fs::write(
            &first,
            r#"[
                {"command":"z","subcommands":{"y":["overwritten"],"x":[],"y":["second","first"]}},
                {"command":"a"},
                {"command":" z ","subcommands":[{"name":" y ","arguments":["first","","local"]},"x"]}
            ]"#,
        )
        .unwrap();
        fs::write(
            &second,
            r#"[
                {"command":"b"},
                {"command":"z","subcommands":[{"name":"y","arguments":["first","","third"]},"a"]}
            ]"#,
        )
        .unwrap();
        let mut config = CommandEditorConfig {
            completion_files: vec![first, second],
            ..Default::default()
        };
        CompletionCatalogs::default().refresh(&mut config, |_| true);

        let commands = &config.command_completions;
        assert_eq!(
            commands
                .iter()
                .map(|entry| entry.command.as_str())
                .collect::<Vec<_>>(),
            ["z", "a", "b"]
        );
        let subcommands = &commands[0].subcommands;
        assert_eq!(
            subcommands
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["y", "x", "a"]
        );
        assert_eq!(
            subcommands[0].arguments,
            ["second", "first", "local", "third"]
        );
    }
}
