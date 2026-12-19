use super::split_key_value;
use super::split_osc;
use crate::screen::hyperlink::HyperlinkId;
use crate::screen::hyperlink::HyperlinkRegistry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HyperlinkAction<'a> {
    Clear,
    Open { id: Option<&'a str>, uri: &'a str },
}

pub(super) fn parse(rest: &[u8]) -> HyperlinkAction<'_> {
    const MAX_PARAMS_BYTES: usize = 1024;
    // A missing separator must not require scanning a whole bulk payload.
    if rest.len() > MAX_PARAMS_BYTES + 1 + crate::screen::hyperlink::MAX_URI_BYTES {
        return HyperlinkAction::Clear;
    }
    let (params, uri) = split_osc(rest);

    if uri.is_empty()
        || uri.len() > crate::screen::hyperlink::MAX_URI_BYTES
        || params.len() > MAX_PARAMS_BYTES
    {
        return HyperlinkAction::Clear;
    }

    let Ok(uri) = std::str::from_utf8(uri) else {
        return HyperlinkAction::Clear;
    };
    if !uri.chars().all(super::is_metadata_character) {
        return HyperlinkAction::Clear;
    }

    let id = params.split(|&b| b == b':').find_map(|kv| {
        let (key, value) = split_key_value(kv)?;
        (key == b"id").then(|| std::str::from_utf8(value).ok())?
    });

    HyperlinkAction::Open { id, uri }
}

pub(super) fn apply(
    action: HyperlinkAction<'_>,
    registry: &mut HyperlinkRegistry,
    current: &mut Option<HyperlinkId>,
) {
    match action {
        HyperlinkAction::Clear => *current = None,
        HyperlinkAction::Open { id, uri } => *current = registry.intern(id, uri),
    }
}
