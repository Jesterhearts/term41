use crate::metadata::TerminalMetadata;
use crate::metadata::TitleTarget;

pub(super) fn apply(
    target: TitleTarget,
    title: Option<&str>,
    metadata: &mut TerminalMetadata,
) {
    let title = title.map(|title| super::bounded_metadata(title, 1024));
    if target != TitleTarget::Window {
        metadata.icon_title.clone_from(&title);
    }
    if target != TitleTarget::Icon {
        metadata.current_title = title;
    }
}
