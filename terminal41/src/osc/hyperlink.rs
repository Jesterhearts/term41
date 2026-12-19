pub(super) use osc41::hyperlink::HyperlinkAction;
pub(super) use osc41::hyperlink::parse;

use crate::screen::hyperlink::HyperlinkId;
use crate::screen::hyperlink::HyperlinkRegistry;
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
