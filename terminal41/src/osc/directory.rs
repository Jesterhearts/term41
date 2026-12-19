use std::path::PathBuf;

pub(super) use osc41::directory::DirectoryAction;
pub(super) use osc41::directory::parse_absolute_or_file;
pub(super) use osc41::directory::parse_file_uri;
pub(super) fn apply(
    action: DirectoryAction,
    current_directory: &mut Option<PathBuf>,
    current_directory_is_local_uri: &mut bool,
) {
    let (path, local_uri) = match action {
        DirectoryAction::Clear => (None, false),
        DirectoryAction::Set { path, local_uri } => (Some(path), local_uri),
    };
    *current_directory = path;
    *current_directory_is_local_uri = local_uri;
}
