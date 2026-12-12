use crate::EditorSettings;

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
