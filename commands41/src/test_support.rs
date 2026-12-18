use std::sync::Arc;

use crate::CommandCompletion;
use crate::EditorSettings;
use crate::SubcommandCompletion;

pub(crate) fn structured_completions(
    command: &str,
    subcommands: &[(&str, &[&str])],
) -> Arc<[CommandCompletion]> {
    let subcommands = subcommands
        .iter()
        .map(|&(name, arguments)| SubcommandCompletion {
            name: name.into(),
            arguments: arguments.iter().map(|&arg| arg.into()).collect(),
        })
        .collect();
    [CommandCompletion {
        command: command.into(),
        subcommands,
    }]
    .into()
}

pub(crate) fn editor_settings() -> EditorSettings {
    EditorSettings {
        home_dir: None,
        max_history: 20,
        ..EditorSettings::default()
    }
}

pub(crate) fn completion_settings(words: &[&str]) -> EditorSettings {
    EditorSettings {
        completion_words: words.iter().map(|word| (*word).to_owned()).collect(),
        ..editor_settings()
    }
}

pub(crate) fn command_settings(words: &[&str]) -> EditorSettings {
    EditorSettings {
        command_words: words.iter().map(|word| (*word).to_owned()).collect(),
        ..editor_settings()
    }
}
