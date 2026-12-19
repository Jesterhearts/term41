pub(super) fn apply(
    title: Option<&str>,
    current_title: &mut Option<String>,
) {
    *current_title = title.map(|title| super::bounded_metadata(title, 1024));
}
