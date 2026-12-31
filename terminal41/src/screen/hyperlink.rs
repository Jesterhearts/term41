use std::collections::HashMap;
use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::Arc;

const MAX_LINKS: usize = 4096;
use osc41::hyperlink::MAX_URI_BYTES;
pub(crate) const MAX_ID_BYTES: usize = 256;

/// Identifier for a hyperlink interned in [`HyperlinkRegistry`]. Stored
/// per-cell in [`Row`](super::Row); `NonZeroU32` lets `Option<HyperlinkId>`
/// fit in 4 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HyperlinkId(NonZeroU32);

/// Interns OSC 8 hyperlink targets so each cell only has to carry a 4-byte
/// id. Two OSC 8 spans coalesce to the same id only when both their `id=...`
/// parameter and their URI match - that's the rule apps use to indicate "this
/// is the same link reflowed across cells", which avoids visually splitting a
/// long URL into several adjacent-but-distinct underlines.
///
/// Evict the oldest entries when the registry fills. IDs are never reused,
/// so a forgotten link in scrollback can never open a different target.
#[derive(Debug, Default)]
pub struct HyperlinkRegistry {
    entries: VecDeque<HyperlinkKey>,
    by_key: HashMap<HyperlinkKey, HyperlinkId>,
    last_id: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HyperlinkKey {
    id_param: Option<Arc<str>>,
    uri: Arc<str>,
}

impl HyperlinkRegistry {
    /// Create an empty hyperlink registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the id for `(id_param, uri)`, allocating a new one if this
    /// pair hasn't been seen. The mapping is stable across calls so a
    /// re-emitted span lands on the same id.
    pub fn intern(
        &mut self,
        id_param: Option<&str>,
        uri: &str,
    ) -> Option<HyperlinkId> {
        if uri.len() > MAX_URI_BYTES || id_param.is_some_and(|id| id.len() > MAX_ID_BYTES) {
            return None;
        }
        let key = HyperlinkKey {
            id_param: id_param.map(Arc::from),
            uri: Arc::from(uri),
        };
        if let Some(&existing) = self.by_key.get(&key) {
            return Some(existing);
        }
        let id = HyperlinkId(NonZeroU32::new(self.last_id.checked_add(1)?)?);
        self.last_id = id.0.get();
        if self.entries.len() == MAX_LINKS
            && let Some(oldest) = self.entries.pop_front()
        {
            self.by_key.remove(&oldest);
        }
        self.entries.push_back(key.clone());
        self.by_key.insert(key, id);
        Some(id)
    }

    /// Resolve a hyperlink id to its URI.
    pub fn get(
        &self,
        id: HyperlinkId,
    ) -> Option<&str> {
        let from_end = self.last_id.checked_sub(id.0.get())? as usize;
        let idx = self.entries.len().checked_sub(1 + from_end)?;
        self.entries.get(idx).map(|entry| entry.uri.as_ref())
    }

    /// Resolve a hyperlink id to a shared `Arc<str>` URI without copying.
    pub fn get_arc(
        &self,
        id: HyperlinkId,
    ) -> Option<Arc<str>> {
        let from_end = self.last_id.checked_sub(id.0.get())? as usize;
        let idx = self.entries.len().checked_sub(1 + from_end)?;
        self.entries.get(idx).map(|entry| Arc::clone(&entry.uri))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intern_same_pair_returns_same_id() {
        let mut r = HyperlinkRegistry::new();
        let a = r.intern(None, "https://example.com");
        let b = r.intern(None, "https://example.com");
        assert_eq!(a, b);
    }

    #[test]
    fn intern_distinct_uri_returns_distinct_id() {
        let mut r = HyperlinkRegistry::new();
        let a = r.intern(None, "https://a.example");
        let b = r.intern(None, "https://b.example");
        assert_ne!(a, b);
    }

    #[test]
    fn intern_distinct_id_param_returns_distinct_id() {
        let mut r = HyperlinkRegistry::new();
        let a = r.intern(Some("a"), "https://example.com");
        let b = r.intern(Some("b"), "https://example.com");
        assert_ne!(a, b);
    }

    #[test]
    fn get_returns_uri() {
        let mut r = HyperlinkRegistry::new();
        let id = r.intern(None, "https://example.com").unwrap();
        assert_eq!(r.get(id), Some("https://example.com"));
    }
}
