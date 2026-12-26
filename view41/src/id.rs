//! Stable identifier for a single terminal view (pane).

/// Stable identifier for an embedded terminal view.
///
/// The host assigns IDs without reusing them so cached render rows, image
/// tiles, and input routing stay tied to the session that produced them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ViewId(pub u64);

impl From<ViewId> for u64 {
    fn from(val: ViewId) -> Self {
        val.0
    }
}
