#[cfg(feature = "system-fonts")]
mod discovery;
mod snapshot;

use std::sync::Arc;
use std::sync::OnceLock;
use std::thread;

use arc_swap::ArcSwap;
#[cfg(feature = "system-fonts")]
pub(crate) use discovery::FontLoadStart;
#[cfg(all(test, feature = "system-fonts"))]
pub(crate) use discovery::NERD_SYMBOL_FAMILY;
#[cfg(all(test, feature = "system-fonts"))]
pub(crate) use discovery::NERD_SYMBOL_FAMILY_MONO;
#[cfg(all(test, feature = "system-fonts"))]
pub(crate) use discovery::load_fonts_from_database;
#[cfg(all(test, feature = "system-fonts"))]
pub(crate) use discovery::nerd_symbol_family_priority;
#[cfg(feature = "system-fonts")]
pub(crate) use discovery::start_font_load;
#[cfg(feature = "system-fonts")]
pub(crate) use discovery::start_font_rescan;
use harfrust::Font;
use log::warn;
use read_fonts::FontRef;
use read_fonts::TableProvider;
use read_fonts::tables::head::Head;
use snapshot::shared_font_data_from_source;

use crate::FontId;
use crate::color_tables::ColorTables;
use crate::color_tables::color_tables;
use crate::families::FamilyVariants;
use crate::metrics::FontEmMetrics;
use crate::metrics::font_em_metrics;

pub(crate) type SharedFontData = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// A loaded font with its shaping data and raw bytes.
pub(crate) struct LoadedFont {
    pub(crate) has_truetype_outlines: bool,
    pub(crate) data: SharedFontData,
    pub(crate) face_index: u32,
    pub(crate) shaping_font: Font,
    pub(crate) units_per_em: f32,
    pub(crate) metrics: FontEmMetrics,
    /// True if the font carries colour glyph tables (COLR, CBDT, sbix, or
    /// SVG). Used by shape_row to prefer colour fonts for emoji clusters
    /// over text fonts that might also have a monochrome outline for the
    /// same codepoint.
    pub(crate) is_color: bool,
    pub(crate) foreground_color: bool,
    /// True when the face was loaded as a bold weight variant (fontdb
    /// weight >= 600). Combined with `is_italic` at render time to decide
    /// whether a cell's BOLD attribute still needs synthesis on top.
    pub(crate) is_bold: bool,
    /// True when the face was loaded as an italic/oblique variant.
    pub(crate) is_italic: bool,
    pub(crate) svg_cache: crate::svg::SvgCache,
}

pub(crate) fn font_bytes(data: &SharedFontData) -> &[u8] {
    data.as_ref().as_ref()
}

pub(crate) fn loaded_font_ref(loaded: &LoadedFont) -> Result<FontRef<'_>, read_fonts::ReadError> {
    FontRef::from_index(font_bytes(&loaded.data), loaded.face_index)
}

/// A font face whose shaping data is initialized on demand. For faces probed
/// during selection, retain the exact bytes used to choose the face.
pub(crate) struct LazyFontFace {
    source: fontdb::Source,
    face_index: u32,
    snapshot: Option<SharedFontData>,
    pub(crate) is_color_hint: bool,
    pub(crate) is_bold: bool,
    pub(crate) is_italic: bool,
    loaded: OnceLock<Option<Arc<LoadedFont>>>,
}

impl LazyFontFace {
    #[cfg(any(test, feature = "system-fonts"))]
    pub(crate) fn new(
        source: fontdb::Source,
        face_index: u32,
        is_color_hint: bool,
        is_bold: bool,
        is_italic: bool,
    ) -> Self {
        Self {
            source,
            face_index,
            snapshot: None,
            is_color_hint,
            is_bold,
            is_italic,
            loaded: OnceLock::new(),
        }
    }

    #[cfg(feature = "system-fonts")]
    pub(crate) fn with_snapshot(
        mut self,
        snapshot: SharedFontData,
    ) -> Self {
        self.snapshot = Some(snapshot);
        self
    }

    pub(crate) fn load(&self) -> Option<Arc<LoadedFont>> {
        self.loaded
            .get_or_init(|| {
                let data = match &self.snapshot {
                    Some(snapshot) => snapshot.clone(),
                    None => shared_font_data_from_source(&self.source)?,
                };
                let loaded = load_font(data, self.face_index, self.is_bold, self.is_italic);
                if loaded.is_none() {
                    match &self.source {
                        fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => {
                            warn!(
                                "Skipping font face {} in {}: unsupported font or invalid font \
                                 data",
                                self.face_index,
                                path.display()
                            );
                        }
                        fontdb::Source::Binary(_) => warn!(
                            "Skipping in-memory font face {}: unsupported font or invalid font \
                             data",
                            self.face_index
                        ),
                    }
                }
                loaded.map(Arc::new)
            })
            .clone()
    }

    pub(crate) fn is_color(&self) -> bool {
        self.loaded
            .get()
            .and_then(Option::as_ref)
            .map(|font| font.is_color)
            .unwrap_or(self.is_color_hint)
    }

    #[cfg(test)]
    pub(crate) fn load_attempted(&self) -> bool {
        self.loaded.get().is_some()
    }
}

/// Faces and their family indices are published and retained as one snapshot.
#[derive(Default)]
pub(crate) struct FontSet {
    pub(crate) id: FontSetId,
    pub(crate) faces: Vec<Arc<LazyFontFace>>,
    pub(crate) families: Vec<FamilyVariants>,
    pub(crate) nerd_symbol: Option<FontId>,
    pub(crate) auto_color_emoji: Option<FontId>,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(crate) struct FontSetId(u64);

impl Default for FontSetId {
    fn default() -> Self {
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl FontSet {
    pub(crate) fn covers(
        &self,
        embedded: &LoadedFont,
        ch: char,
    ) -> Option<bool> {
        let covers = |face: &LoadedFont, require_color: bool| {
            let needs_color = require_color || (!face.has_truetype_outlines && ch != ' ');
            loaded_font_ref(face).is_ok_and(|font| {
                let gid = crate::charmap::charmap_lookup(&font, ch);
                gid != 0
                    && (!needs_color
                        || u16::try_from(gid).is_ok_and(|gid| {
                            crate::rasterize::has_standalone_color_glyph(&font, gid)
                        }))
            })
        };
        if covers(embedded, false) {
            return Some(true);
        }
        let prefers_color = crate::families::has_default_emoji_presentation(ch);
        let private_use = crate::families::is_private_use_codepoint(ch);
        let mut known = true;
        for (index, face) in self.faces.iter().enumerate() {
            let id = FontId::Face(u32::try_from(index).expect("too many configured font faces"));
            let is_auto_emoji = Some(id) == self.auto_color_emoji;
            let is_private_use_nerd = private_use && Some(id) == self.nerd_symbol;
            if is_auto_emoji && !prefers_color && !is_private_use_nerd {
                continue;
            }
            let require_color = is_auto_emoji && !is_private_use_nerd;
            match face.loaded.get() {
                Some(Some(font)) if covers(font, require_color) => return Some(true),
                None => known = false,
                _ => {}
            }
        }
        known.then_some(false)
    }

    pub(crate) fn configured_font_ids(&self) -> impl Iterator<Item = FontId> + use<> {
        let count = u32::try_from(self.faces.len()).expect("too many configured font faces");
        (0..count)
            .map(FontId::Face)
            .chain([FontId::EmbeddedFallback])
    }

    pub(crate) fn face(
        &self,
        id: FontId,
    ) -> Option<&LazyFontFace> {
        match id {
            FontId::Face(index) => self.faces.get(index as usize).map(Arc::as_ref),
            FontId::EmbeddedFallback
            | FontId::CellGraphic
            | FontId::Drcs
            | FontId::Glossary
            | FontId::Missing => None,
        }
    }
}

#[derive(Clone)]
enum FontWaiter {
    Thread(thread::Thread),
    Callback(Arc<dyn Fn() + Send + Sync>),
}

impl FontWaiter {
    fn matches(
        &self,
        other: &Self,
    ) -> bool {
        match (self, other) {
            (Self::Thread(a), Self::Thread(b)) => a.id() == b.id(),
            (Self::Callback(a), Self::Callback(b)) => {
                std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
            }
            _ => false,
        }
    }

    fn wake(&self) {
        match self {
            Self::Thread(thread) => thread.unpark(),
            Self::Callback(callback) => callback(),
        }
    }
}

#[derive(Default)]
pub(crate) struct FontLoad {
    pub(crate) fonts: OnceLock<Arc<FontSet>>,
    waiters: ArcSwap<Vec<FontWaiter>>,
}

impl FontLoad {
    pub(crate) fn wake_when_ready(
        &self,
        thread: thread::Thread,
    ) {
        self.register_waiter(FontWaiter::Thread(thread));
    }

    pub(crate) fn wake_when_ready_with(
        &self,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.register_waiter(FontWaiter::Callback(wake));
    }

    fn register_waiter(
        &self,
        waiter: FontWaiter,
    ) {
        if self.fonts.get().is_some() {
            waiter.wake();
            return;
        }
        self.waiters.rcu(|current| {
            let mut waiters = current.as_ref().clone();
            if !waiters.iter().any(|existing| existing.matches(&waiter)) {
                waiters.push(waiter.clone());
            }
            waiters
        });
        // Register before checking so a concurrent publication cannot be
        // missed. Drain waiters on publication so callbacks are not retained.
        if self.fonts.get().is_some() {
            for waiter in self.waiters.swap(Arc::default()).iter() {
                waiter.wake();
            }
        }
    }

    #[cfg(any(test, feature = "system-fonts"))]
    pub(super) fn publish(
        &self,
        fonts: Arc<FontSet>,
    ) {
        let _ = self.fonts.set(fonts);
        for waiter in self.waiters.swap(Arc::default()).iter() {
            waiter.wake();
        }
    }
}

pub(crate) type PendingFonts = Arc<FontLoad>;

pub(crate) enum LoadedFontCandidate<'a> {
    Lazy(Arc<LoadedFont>),
    Final(&'a LoadedFont),
}

impl<'a> LoadedFontCandidate<'a> {
    pub(crate) fn as_loaded(&'a self) -> &'a LoadedFont {
        match self {
            Self::Lazy(font) => font,
            Self::Final(font) => font,
        }
    }
}

pub(crate) fn load_font_candidate<'a>(
    font_id: FontId,
    fonts: &FontSet,
    final_font: &'a LoadedFont,
) -> Option<LoadedFontCandidate<'a>> {
    match font_id {
        FontId::Face(_) => Some(LoadedFontCandidate::Lazy(fonts.face(font_id)?.load()?)),
        FontId::EmbeddedFallback => Some(LoadedFontCandidate::Final(final_font)),
        FontId::CellGraphic | FontId::Drcs | FontId::Glossary | FontId::Missing => None,
    }
}

struct EligibleFontTables<'a> {
    head: Head<'a>,
    color: ColorTables,
    has_truetype_outlines: bool,
}

fn eligible_font_tables<'a>(font: &FontRef<'a>) -> Option<EligibleFontTables<'a>> {
    let head = font.head().ok()?;
    if head.units_per_em() == 0 {
        return None;
    }
    let color = color_tables(font);
    let has_truetype_outlines = font.glyf().is_ok() && font.loca(None).is_ok();
    (color.any() || has_truetype_outlines).then_some(EligibleFontTables {
        head,
        color,
        has_truetype_outlines,
    })
}

#[cfg(feature = "system-fonts")]
fn eligible_font_color_score(
    data: &[u8],
    face_index: u32,
) -> Option<u8> {
    let font = FontRef::from_index(data, face_index).ok()?;
    Some(eligible_font_tables(&font)?.color.score())
}

pub(crate) fn load_font(
    data: SharedFontData,
    face_index: u32,
    is_bold: bool,
    is_italic: bool,
) -> Option<LoadedFont> {
    let bytes = font_bytes(&data);
    let rf = FontRef::from_index(bytes, face_index).ok()?;
    let EligibleFontTables {
        head,
        color,
        has_truetype_outlines,
    } = eligible_font_tables(&rf)?;
    let shaping_font = Font::new(data.clone(), face_index)?;
    let units_per_em = head.units_per_em() as f32;
    let metrics = font_em_metrics(&rf, head);
    let foreground_color = rf.svg().is_ok() || (rf.colr().is_ok() && has_truetype_outlines);

    Some(LoadedFont {
        has_truetype_outlines,
        data,
        face_index,
        shaping_font,
        units_per_em,
        metrics,
        is_color: color.any(),
        foreground_color,
        is_bold,
        is_italic,
        svg_cache: Default::default(),
    })
}

#[cfg(test)]
mod wake_tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::FontLoad;
    use super::FontSet;

    #[test]
    fn callback_waiter_wakes_once_on_publish_and_immediately_after() {
        let load = FontLoad::default();
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });

        load.wake_when_ready_with(wake.clone());
        load.wake_when_ready_with(wake.clone());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);

        load.publish(Arc::new(FontSet::default()));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        // Registering after publication wakes immediately without retaining the
        // callback.
        load.wake_when_ready_with(wake);
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        assert!(load.waiters.load().is_empty());
    }
}
