#[cfg(feature = "system-fonts")]
use std::collections::HashMap;
#[cfg(feature = "system-fonts")]
use std::collections::HashSet;
#[cfg(feature = "system-fonts")]
use std::io::Read;
#[cfg(feature = "system-fonts")]
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(feature = "system-fonts")]
use std::sync::LazyLock;
#[cfg(feature = "system-fonts")]
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
#[cfg(feature = "system-fonts")]
use std::time::Duration;
#[cfg(feature = "system-fonts")]
use std::time::Instant;

use arc_swap::ArcSwap;
use harfrust::Font;
#[cfg(feature = "system-fonts")]
use log::info;
use log::warn;
use read_fonts::FontRef;
use read_fonts::TableProvider;
use read_fonts::collections::IntSet;
#[cfg(feature = "system-fonts")]
use read_fonts::tables::cmap::CmapIterLimits;
use read_fonts::tables::head::Head;

use crate::FontId;
use crate::color_tables::ColorTables;
use crate::color_tables::color_tables;
#[cfg(feature = "system-fonts")]
use crate::families;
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
    pub(crate) is_nerd_symbol_hint: bool,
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
        is_nerd_symbol_hint: bool,
        is_bold: bool,
        is_italic: bool,
    ) -> Self {
        Self {
            source,
            face_index,
            snapshot: None,
            is_color_hint,
            is_nerd_symbol_hint,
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
    pub(crate) system: SystemFonts,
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
        let covers = |face: &LoadedFont| {
            loaded_font_ref(face).is_ok_and(|font| crate::charmap::charmap_lookup(&font, ch) != 0)
        };
        if covers(embedded) {
            return Some(true);
        }
        let private = crate::families::is_private_use_codepoint(ch);
        let mut known = private || self.system.faces.is_empty();
        if !private && let Some(coverage) = self.system.coverage.get() {
            if coverage.contains(ch as u32) {
                return Some(true);
            }
            known = true;
        }
        for face in self
            .faces
            .iter()
            .filter(|face| !face.is_bold && !face.is_italic)
        {
            match face.loaded.get() {
                Some(Some(font)) if covers(font) => return Some(true),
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
            FontId::System(index) => self
                .system
                .faces
                .get(index as usize)
                .map(|face| face.font.as_ref()),
            FontId::EmbeddedFallback
            | FontId::CellGraphic
            | FontId::Drcs
            | FontId::Glossary
            | FontId::Missing => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct SystemFonts {
    pub(crate) faces: Arc<[SystemFace]>,
    pub(crate) coverage: Arc<OnceLock<IntSet<u32>>>,
    requests: Option<mpsc::Sender<FallbackRequest>>,
    scan_requested: AtomicBool,
    revision: Arc<AtomicUsize>,
}

// Only the system worker receives these requests. Embedded sets have no sender.
#[cfg_attr(not(feature = "system-fonts"), allow(dead_code))]
enum FallbackRequest {
    Watch(Weak<thread::Thread>, usize),
    Scan,
    Load(usize),
    #[cfg(all(test, feature = "system-fonts"))]
    Flush(mpsc::Sender<()>),
}

pub(crate) struct SystemFace {
    #[cfg(feature = "system-fonts")]
    id: fontdb::ID,
    font: Arc<LazyFontFace>,
    coverage: OnceLock<Option<SystemCoverage>>,
    requested: AtomicBool,
    published: OnceLock<usize>,
}

pub(crate) struct SystemCoverage {
    pub(crate) is_color: bool,
    pub(crate) codepoints: IntSet<u32>,
}

impl SystemFonts {
    #[cfg(feature = "system-fonts")]
    fn new(
        database: Arc<fontdb::Database>,
        faces: Arc<[SystemFace]>,
    ) -> Self {
        if faces.is_empty() {
            return Self::default();
        }
        let (tx, rx) = mpsc::channel();
        let system = Self {
            faces: faces.clone(),
            requests: Some(tx),
            ..Self::default()
        };
        let revision = system.revision.clone();
        let coverage = system.coverage.clone();
        if let Err(err) = thread::Builder::new()
            .name("font-fallback".into())
            .spawn(move || run_fallback_worker(database, faces, coverage, revision, rx))
        {
            warn!("system fallback disabled for this font set: failed to start worker: {err}");
            return Self::default();
        }
        system
    }

    pub(crate) fn revision(&self) -> usize {
        self.revision.load(Ordering::Acquire)
    }

    pub(crate) fn watch(
        &self,
        thread: &Arc<thread::Thread>,
        revision: usize,
    ) {
        if let Some(tx) = &self.requests {
            let _ = tx.send(FallbackRequest::Watch(Arc::downgrade(thread), revision));
        }
    }

    pub(crate) fn request_scan(&self) {
        self.request_once(&self.scan_requested, FallbackRequest::Scan);
    }

    pub(crate) fn request_face(
        &self,
        index: usize,
    ) {
        self.request_once(&self.faces[index].requested, FallbackRequest::Load(index));
    }

    // The queue holds at most one scan and one load per face across all
    // windows.
    fn request_once(
        &self,
        requested: &AtomicBool,
        request: FallbackRequest,
    ) {
        if let Some(tx) = &self.requests
            && !requested.swap(true, Ordering::Relaxed)
            && tx.send(request).is_err()
        {
            warn!("font fallback worker stopped");
        }
    }

    #[cfg(test)]
    #[cfg(feature = "system-fonts")]
    pub(crate) fn flush(&self) {
        if let Some(tx) = &self.requests {
            let (done, rx) = mpsc::channel();
            tx.send(FallbackRequest::Flush(done)).unwrap();
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
}

#[cfg(feature = "system-fonts")]
fn run_fallback_worker(
    database: Arc<fontdb::Database>,
    faces: Arc<[SystemFace]>,
    coverage: Arc<OnceLock<IntSet<u32>>>,
    revision: Arc<AtomicUsize>,
    requests: mpsc::Receiver<FallbackRequest>,
) {
    let mut watchers = Vec::new();
    let mut current = 0;
    for request in requests {
        match request {
            FallbackRequest::Watch(thread, seen) => {
                if let Some(waiter) = thread.upgrade() {
                    // Publication may have raced with registration.
                    if seen != current {
                        waiter.unpark();
                    }
                    watchers.retain(|w: &Weak<thread::Thread>| w.strong_count() != 0);
                    watchers.push(thread);
                }
                continue;
            }
            FallbackRequest::Scan => {
                let mut combined = IntSet::empty();
                for face in faces.iter() {
                    if Arc::strong_count(&faces) == 1 {
                        return;
                    }
                    let _ = face.coverage.set(read_coverage(&database, face.id));
                    if let Some(face) = face.coverage() {
                        combined.union(&face.codepoints);
                    }
                }
                // Publish the negative lookup filter before the first revision.
                let _ = coverage.set(combined);
            }
            FallbackRequest::Load(index) => {
                let face = &faces[index];
                face.font.load();
                // Publish failures too so the next pass can try later faces.
                let _ = face.published.set(current + 1);
            }
            #[cfg(test)]
            FallbackRequest::Flush(done) => {
                let _ = done.send(());
                continue;
            }
        }
        // One writer, one coverage scan, and at most one result per face.
        current += 1;
        revision.store(current, Ordering::Release);
        for thread in watchers.iter().filter_map(Weak::upgrade) {
            thread.unpark();
        }
    }
}

#[cfg(feature = "system-fonts")]
fn read_coverage(
    database: &fontdb::Database,
    id: fontdb::ID,
) -> Option<SystemCoverage> {
    database.with_face_data(id, |data, index| {
        let font = FontRef::from_index(data, index).ok()?;
        let is_color = color_tables(&font).any();
        if !(is_color || font.glyf().is_ok() && font.loca(None).is_ok()) {
            return None;
        }
        let (_, _, cmap) = font.cmap().ok()?.best_subtable()?;
        let limits = CmapIterLimits::default_for_font(&font);
        let codepoints = cmap
            .iter_with_limits(limits)
            .filter_map(|(cp, glyph)| (glyph.to_u32() != 0).then_some(cp))
            .collect::<IntSet<_>>();
        (!codepoints.is_empty()).then_some(SystemCoverage {
            is_color,
            codepoints,
        })
    })?
}

impl SystemFace {
    pub(crate) fn coverage(&self) -> Option<&SystemCoverage> {
        self.coverage.get()?.as_ref()
    }

    pub(crate) fn published_at(
        &self,
        revision: usize,
    ) -> bool {
        self.published.get().is_some_and(|&at| at <= revision)
    }

    pub(crate) fn loaded(&self) -> Option<&LoadedFont> {
        self.font.loaded.get()?.as_deref()
    }

    #[cfg(test)]
    #[cfg(feature = "system-fonts")]
    pub(crate) fn is_loaded(&self) -> bool {
        self.font.loaded.get().and_then(Option::as_ref).is_some()
    }
}

#[derive(Default)]
pub(crate) struct FontLoad {
    pub(crate) fonts: OnceLock<Arc<FontSet>>,
    pub(crate) cached_fonts: OnceLock<Arc<FontSet>>,
    waiters: ArcSwap<Vec<thread::Thread>>,
}

impl FontLoad {
    pub(crate) fn wake_when_ready(
        &self,
        thread: thread::Thread,
    ) {
        self.waiters.rcu(|current| {
            let mut waiters = current.as_ref().clone();
            if !waiters.iter().any(|waiter| waiter.id() == thread.id()) {
                waiters.push(thread.clone());
            }
            waiters
        });
        // Register before checking so a concurrent publication cannot be
        // missed.
        if self.fonts.get().is_some() || self.cached_fonts.get().is_some() {
            thread.unpark();
        }
    }

    #[cfg(feature = "system-fonts")]
    fn publish_cached(
        &self,
        fonts: Arc<FontSet>,
    ) {
        let _ = self.cached_fonts.set(fonts);
        for waiter in self.waiters.load().iter() {
            waiter.unpark();
        }
    }

    #[cfg(feature = "system-fonts")]
    fn publish(
        &self,
        fonts: Arc<FontSet>,
    ) {
        let _ = self.fonts.set(fonts);
        for waiter in self.waiters.swap(Arc::default()).iter() {
            waiter.unpark();
        }
    }
}

pub(crate) type PendingFonts = Arc<FontLoad>;

#[cfg(feature = "system-fonts")]
const DATABASE_MAX_AGE: Duration = Duration::from_secs(5);

#[derive(Default)]
#[cfg(feature = "system-fonts")]
struct DatabaseCache {
    cached: Option<(Instant, Arc<FontDiscovery>)>,
    refresh: Option<Arc<OnceLock<Arc<FontDiscovery>>>>,
}

#[cfg(feature = "system-fonts")]
static DATABASE: Mutex<DatabaseCache> = Mutex::new(DatabaseCache {
    cached: None,
    refresh: None,
});

// Face IDs and fallback coverage belong to one scan. Size, scale and shaping
// plans belong to the window and do not affect which faces we load.
#[cfg(feature = "system-fonts")]
struct FontDiscovery {
    database: Arc<fontdb::Database>,
    sets: Mutex<HashMap<Option<String>, PreparedSet>>,
}

#[cfg(feature = "system-fonts")]
enum PreparedSet {
    Loading(Arc<OnceLock<Arc<FontSet>>>),
    Ready(Weak<FontSet>),
}

#[cfg(feature = "system-fonts")]
impl FontDiscovery {
    fn prepare_fonts(
        &self,
        config: Option<&str>,
    ) -> Arc<FontSet> {
        let key = config.map(str::to_owned);
        let loading = {
            let mut sets = self.sets.lock().expect("prepared font sets");
            match sets.get(&key) {
                Some(PreparedSet::Loading(loading)) => loading.clone(),
                Some(PreparedSet::Ready(fonts)) if let Some(fonts) = fonts.upgrade() => {
                    return fonts;
                }
                _ => {
                    sets.retain(|_, entry| match entry {
                        PreparedSet::Loading(_) => true,
                        PreparedSet::Ready(fonts) => fonts.strong_count() != 0,
                    });
                    let loading = Arc::new(OnceLock::new());
                    sets.insert(key.clone(), PreparedSet::Loading(loading.clone()));
                    loading
                }
            }
        };

        // Only windows with the same configuration wait for file reads and
        // parsing.
        loading
            .get_or_init(|| {
                let fonts = Arc::new(load_fonts_from_database(self.database.clone(), config));
                for face in fonts.faces.iter().filter(|face| !face.is_color_hint) {
                    face.load();
                }
                let mut sets = self.sets.lock().expect("prepared font sets");
                sets.insert(key, PreparedSet::Ready(Arc::downgrade(&fonts)));
                fonts
            })
            .clone()
    }
}

#[cfg(feature = "system-fonts")]
pub(crate) fn load_fonts_from_database(
    db: Arc<fontdb::Database>,
    fonts_config: Option<&str>,
) -> FontSet {
    let mut fonts: Vec<Arc<LazyFontFace>> = Vec::new();
    let mut family_variants: Vec<FamilyVariants> = Vec::new();
    let mut loaded_face_ids: HashSet<fontdb::ID> = HashSet::new();
    let mut snapshots = families::FontSnapshots::default();

    if let Some(families_str) = fonts_config {
        for family_name in families_str.split(',').map(|s| s.trim()) {
            if family_name.is_empty() {
                continue;
            }

            let family = match family_name.to_lowercase().as_str() {
                "monospace" => fontdb::Family::Monospace,
                "serif" => fontdb::Family::Serif,
                "sans-serif" | "sans serif" => fontdb::Family::SansSerif,
                _ => fontdb::Family::Name(family_name),
            };

            let Some(regular) = families::load_family_variant(
                &db,
                &mut snapshots,
                &mut fonts,
                &mut loaded_face_ids,
                &family,
                fontdb::Weight::NORMAL,
                fontdb::Style::Normal,
                families::VariantStyle {
                    is_bold: false,
                    is_italic: false,
                },
            ) else {
                warn!("font not found: {family_name}");
                continue;
            };
            let bold = families::load_family_variant(
                &db,
                &mut snapshots,
                &mut fonts,
                &mut loaded_face_ids,
                &family,
                fontdb::Weight::BOLD,
                fontdb::Style::Normal,
                families::VariantStyle {
                    is_bold: true,
                    is_italic: false,
                },
            );
            let italic = families::load_family_variant(
                &db,
                &mut snapshots,
                &mut fonts,
                &mut loaded_face_ids,
                &family,
                fontdb::Weight::NORMAL,
                fontdb::Style::Italic,
                families::VariantStyle {
                    is_bold: false,
                    is_italic: true,
                },
            );
            let bold_italic = families::load_family_variant(
                &db,
                &mut snapshots,
                &mut fonts,
                &mut loaded_face_ids,
                &family,
                fontdb::Weight::BOLD,
                fontdb::Style::Italic,
                families::VariantStyle {
                    is_bold: true,
                    is_italic: true,
                },
            );
            info!(
                "loaded font family: {family_name} (bold={} italic={} bold_italic={})",
                bold.is_some(),
                italic.is_some(),
                bold_italic.is_some()
            );
            family_variants.push(FamilyVariants {
                regular,
                bold,
                italic,
                bold_italic,
            });
        }
    }

    families::append_nerd_symbol_fallback(&db, &mut snapshots, &mut fonts, &mut loaded_face_ids);

    let mut candidates: Vec<_> = db
        .faces()
        .filter(|face| !loaded_face_ids.contains(&face.id))
        .collect();
    candidates.sort_by_key(|face| {
        (
            face.style != fontdb::Style::Normal,
            face.stretch != fontdb::Stretch::Normal,
            face.weight.0.abs_diff(fontdb::Weight::NORMAL.0),
            !face.monospaced,
        )
    });
    let system_faces = candidates
        .into_iter()
        .filter_map(|face| {
            let id = face.id;
            let font = lazy_font_face(
                &db,
                id,
                false,
                false,
                face.weight.0 >= 600,
                face.style != fontdb::Style::Normal,
            )?;
            Some(SystemFace {
                id,
                font,
                coverage: OnceLock::new(),
                requested: AtomicBool::new(false),
                published: OnceLock::new(),
            })
        })
        .collect();
    FontSet {
        id: FontSetId::default(),
        faces: fonts,
        families: family_variants,
        system: SystemFonts::new(db, system_faces),
    }
}

#[cfg(feature = "system-fonts")]
fn load_fonts(
    output: &FontLoad,
    cache: &Mutex<DatabaseCache>,
    config: Option<&str>,
    rescan: bool,
    now: impl Fn() -> Instant,
    scan: impl FnOnce() -> fontdb::Database,
) {
    let (cached, refresh) = {
        let mut cache = cache.lock().expect("system font database");
        let cached = cache.cached.as_ref();
        if !rescan
            && cache.refresh.is_none()
            && let Some((loaded_at, db)) = cached
            && now().duration_since(*loaded_at) < DATABASE_MAX_AGE
        {
            let db = db.clone();
            drop(cache);
            output.publish(db.prepare_fonts(config));
            return;
        }
        let cached = cached.filter(|_| !rescan).map(|(_, db)| db.clone());
        let refresh = cache.refresh.get_or_insert_with(Arc::default).clone();
        (cached, refresh)
    };

    if let Some(db) = cached {
        output.publish_cached(db.prepare_fonts(config));
    }
    let db = refresh.get_or_init(|| {
        let db = Arc::new(FontDiscovery {
            database: Arc::new(scan()),
            sets: Mutex::default(),
        });
        let mut cache = cache.lock().expect("system font database");
        cache.cached = Some((now(), db.clone()));
        cache.refresh = None;
        db
    });
    output.publish(db.prepare_fonts(config));
}

#[cfg(feature = "system-fonts")]
pub(crate) fn start_background_font_load(
    fonts_config: Option<String>,
    rescan: bool,
) -> PendingFonts {
    let pending = Arc::new(FontLoad::default());
    let output = pending.clone();
    let spawn_result = thread::Builder::new()
        .name("font-loader".into())
        .spawn(move || {
            load_fonts(
                &output,
                &DATABASE,
                fonts_config.as_deref(),
                rescan,
                Instant::now,
                || {
                    let mut db = fontdb::Database::new();
                    db.load_system_fonts();
                    db
                },
            );
        });
    if let Err(err) = spawn_result {
        warn!("failed to start font-loader thread: {err}");
        pending.publish(Arc::new(FontSet::default()));
    }
    pending
}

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
        FontId::System(_) => Some(LoadedFontCandidate::Lazy(
            fonts.face(font_id)?.loaded.get()?.clone()?,
        )),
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
pub(super) fn eligible_font_color_score(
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

// Allow large multilingual collections while bounding each owned snapshot.
#[cfg(feature = "system-fonts")]
const MAX_FONT_BYTES: u64 = 128 * 1024 * 1024;

#[cfg(feature = "system-fonts")]
fn open_font_snapshot(
    path: &std::path::Path,
    previous: Option<Arc<Vec<u8>>>,
) -> std::io::Result<Arc<Vec<u8>>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Discovery and loading can be separated by a file replacement.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FONT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "expected a regular font file of at most 128 MiB",
        ));
    }
    read_font_snapshot(file, metadata.len() as usize, previous.unwrap_or_default())
}

#[cfg(feature = "system-fonts")]
fn read_font_snapshot(
    mut file: impl Read,
    length: usize,
    previous: Arc<Vec<u8>>,
) -> std::io::Result<Arc<Vec<u8>>> {
    let mut buffer = [0; 64 * 1024];
    let mut matched = 0;
    let mut snapshot = None::<Vec<u8>>;
    while matched < length {
        let count = buffer.len().min(length - matched);
        let chunk = &mut buffer[..count];
        file.read_exact(chunk)?;
        if let Some(data) = &mut snapshot {
            data.extend_from_slice(chunk);
        } else if !previous[matched..].starts_with(chunk) {
            // The prefix already matched. Finish the new snapshot without
            // seeking back or reopening a path that may have been replaced.
            let mut data = Vec::with_capacity(length);
            data.extend_from_slice(&previous[..matched]);
            data.extend_from_slice(chunk);
            snapshot = Some(data);
        }
        matched += count;
    }
    // Reject growth instead of parsing a truncated collection or following
    // a file that is still being written.
    if file.read(&mut buffer[..1])? != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "font grew during loading",
        ));
    }
    Ok(match snapshot {
        Some(data) => Arc::new(data),
        None if length == previous.len() => previous,
        None => Arc::new(previous[..length].to_vec()),
    })
}

#[cfg(feature = "system-fonts")]
pub(crate) fn shared_font_data_from_source(source: &fontdb::Source) -> Option<SharedFontData> {
    let path = match source {
        fontdb::Source::Binary(data) => return Some(data.clone()),
        fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => path,
    };
    // A replacement can have the same path and size. Compare owned bytes
    // across scans so updates cannot change a live shaping snapshot.
    static FILES: LazyLock<ArcSwap<HashMap<PathBuf, Weak<Vec<u8>>>>> =
        LazyLock::new(ArcSwap::default);
    // Keep only the font alive during I/O. Publication retries never read disk.
    let cached = FILES.load().get(path).and_then(Weak::upgrade);
    let data = open_font_snapshot(path, cached)
        .inspect_err(|error| {
            warn!("Skipping font {}: {error}", path.display());
        })
        .ok()?;
    loop {
        let files = FILES.load();
        if let Some(previous) = files.get(path).and_then(Weak::upgrade)
            && (Arc::ptr_eq(&previous, &data) || *previous == *data)
        {
            return Some(previous);
        }
        let mut updated = files.as_ref().clone();
        updated.retain(|_, data| data.strong_count() != 0);
        updated.insert(path.clone(), Arc::downgrade(&data));
        // If another worker published first, check its bytes before retrying.
        let previous = FILES.compare_and_swap(&files, Arc::new(updated));
        if Arc::ptr_eq(&previous, &files) {
            return Some(data);
        }
    }
}

#[cfg(feature = "system-fonts")]
pub(crate) fn lazy_font_face(
    db: &fontdb::Database,
    id: fontdb::ID,
    is_color_hint: bool,
    is_nerd_symbol_hint: bool,
    is_bold: bool,
    is_italic: bool,
) -> Option<Arc<LazyFontFace>> {
    let (source, face_index) = db.face_source(id)?;
    Some(Arc::new(LazyFontFace::new(
        source,
        face_index,
        is_color_hint,
        is_nerd_symbol_hint,
        is_bold,
        is_italic,
    )))
}

#[cfg(test)]
#[cfg(feature = "system-fonts")]
mod tests {
    use smol_str::SmolStr;

    use super::*;
    use crate::FontSystem;
    use crate::attrs::CellAttrs;
    use crate::tests::fixture_face;

    #[test]
    fn single_named_face_stays_lazy_during_selection() {
        let mut database = fontdb::Database::new();
        database.push_face_info(fixture_face("Primary", u16::from(b'A'), false));

        let fonts = load_fonts_from_database(Arc::new(database), Some("Primary"));
        let regular = fonts.face(fonts.families[0].regular).unwrap();
        assert!(regular.loaded.get().is_none());
        assert!(regular.load().is_some());
    }

    #[test]
    fn selected_file_backed_text_faces_share_a_snapshot() {
        let path =
            std::env::temp_dir().join(format!("term41-selected-font-{}.ttf", std::process::id()));
        std::fs::write(&path, crate::FAIRFAX_HD).unwrap();
        let mut database = fontdb::Database::new();
        let mut regular = fixture_face("Primary", u16::from(b'A'), false);
        regular.index = 0;
        regular.source = fontdb::Source::File(path.clone());
        let mut bold = regular.clone();
        bold.weight = fontdb::Weight::BOLD;
        database.push_face_info(regular);
        database.push_face_info(bold);
        let fonts = load_fonts_from_database(Arc::new(database), Some("Primary"));
        std::fs::remove_file(path).unwrap();

        let family = fonts.families[0];
        let regular = fonts.face(family.regular).unwrap().load().unwrap();
        let bold = fonts.face(family.bold.unwrap()).unwrap().load().unwrap();
        assert!(Arc::ptr_eq(&regular.data, &bold.data));
    }

    #[test]
    fn color_file_is_only_loaded_when_needed_for_shaping() {
        let path =
            std::env::temp_dir().join(format!("term41-lazy-color-{}.ttf", std::process::id()));
        let mut color = crate::tests::color_fixture_face("Color", 0x2615);
        let fontdb::Source::Binary(bytes) = color.source else {
            unreachable!();
        };
        std::fs::write(&path, bytes.as_ref().as_ref()).unwrap();
        color.source = fontdb::Source::File(path.clone());
        let mut database = fontdb::Database::new();
        database.push_face_info(fixture_face("Text", u16::from(b'A'), false));
        database.push_face_info(color);
        let discovery = FontDiscovery {
            database: Arc::new(database),
            sets: Mutex::default(),
        };
        let prepared = discovery.prepare_fonts(Some("Text, Color"));
        let color = prepared.face(FontId::Face(1)).unwrap();
        assert!(color.is_color_hint);
        assert!(!color.load_attempted());
        assert!(color.snapshot.is_none());

        let pending = Arc::new(FontLoad::default());
        pending.publish(prepared.clone());
        let mut fonts = FontSystem::with_pending_fonts(None, 18.0, 1, pending);
        assert!(fonts.sync_loaded_fonts());
        let text = fonts.shape_row(&["A".into()], &[CellAttrs::empty()]);
        assert_eq!(text[0].font_id, FontId::Face(0));
        assert!(!color.load_attempted());

        let emoji = fonts.shape_row(&["\u{2615}".into()], &[CellAttrs::empty()]);
        std::fs::remove_file(path).unwrap();
        assert_eq!(emoji[0].font_id, FontId::Face(1));
        assert!(color.load_attempted());
    }

    #[test]
    fn new_system_refreshes_expired_fallbacks_without_waiting_for_the_scan() {
        let cache = Mutex::new(DatabaseCache::default());
        let start = Instant::now();
        let config = "Primary, Explicit";
        let mut initial = fontdb::Database::new();
        initial.push_face_info(fixture_face("Primary", 'A' as u16, false));
        initial.push_face_info(fixture_face("Explicit", 0x0915, false));
        let mut installed = initial.clone();
        installed.push_face_info(fixture_face("Installed", 0x0917, false));
        installed.push_face_info(fixture_face("Other", 0x0915, false));

        let launch = || {
            let pending = Arc::new(FontLoad::default());
            let fonts =
                FontSystem::with_pending_fonts(Some(config.into()), 18.0, 1, pending.clone());
            (fonts, pending)
        };
        let indices = |fonts: &mut FontSystem| {
            ["क", "ग"].map(|text| {
                fonts.shape_settled(&[SmolStr::new(text)], &[CellAttrs::empty()])[0].font_id
            })
        };
        let (mut old, pending) = launch();
        load_fonts(&pending, &cache, Some(config), false, || start, || initial);
        assert!(old.sync_loaded_fonts());
        assert!(!old.font_discovery_pending());
        assert!(old.has_loaded_fonts());
        assert_eq!(indices(&mut old), [FontId::Face(1), FontId::Missing]);

        let (mut recent, pending) = launch();
        load_fonts(
            &pending,
            &cache,
            Some(config),
            false,
            || start + DATABASE_MAX_AGE - Duration::from_millis(1),
            || panic!("fresh database must not be scanned again"),
        );
        assert!(recent.sync_loaded_fonts());
        assert!(!recent.font_discovery_pending());
        assert!(Arc::ptr_eq(&old.snapshot.fonts, &recent.snapshot.fonts));
        assert_eq!(indices(&mut recent), [FontId::Face(1), FontId::Missing]);

        let (mut new, pending) = launch();
        let refresh_time = || start + DATABASE_MAX_AGE;
        load_fonts(&pending, &cache, Some(config), false, refresh_time, || {
            assert!(!new.has_loaded_fonts());
            assert!(new.sync_loaded_fonts());
            assert!(new.has_loaded_fonts());
            assert!(new.font_discovery_pending());
            assert!(Arc::ptr_eq(&old.snapshot.fonts, &new.snapshot.fonts));
            assert_eq!(indices(&mut new), [FontId::Face(1), FontId::Missing]);
            assert!(!new.sync_loaded_fonts());
            installed
        });
        let metrics = (new.display.cell_width, new.display.cell_height);
        assert!(new.sync_loaded_fonts());
        assert!(!new.font_discovery_pending());
        assert!(new.has_loaded_fonts());
        assert!(!Arc::ptr_eq(&old.snapshot.fonts, &new.snapshot.fonts));
        assert_eq!(indices(&mut new), [FontId::Face(1), FontId::System(0)]);
        assert_eq!((new.display.cell_width, new.display.cell_height), metrics);
        assert!(!new.sync_loaded_fonts());
        assert_eq!(indices(&mut old), [FontId::Face(1), FontId::Missing]);

        let (mut subsequent, pending) = launch();
        load_fonts(&pending, &cache, Some(config), false, refresh_time, || {
            panic!("new windows must reuse a completed refresh");
        });
        assert!(subsequent.sync_loaded_fonts());
        assert!(Arc::ptr_eq(&new.snapshot.fonts, &subsequent.snapshot.fonts));
        assert_eq!(
            indices(&mut subsequent),
            [FontId::Face(1), FontId::System(0)]
        );
    }

    #[test]
    fn reading_font_bytes_leaves_the_set_cache_available() {
        struct Probe(Weak<FontDiscovery>, Arc<AtomicBool>);

        impl AsRef<[u8]> for Probe {
            fn as_ref(&self) -> &[u8] {
                let discovery = self.0.upgrade().unwrap();
                assert!(discovery.sets.try_lock().is_ok());
                self.1.store(true, Ordering::Relaxed);
                crate::FAIRFAX_HD
            }
        }

        let read = Arc::new(AtomicBool::new(false));
        let discovery = Arc::new_cyclic(|weak| {
            let mut database = fontdb::Database::new();
            let mut face = fixture_face("Primary", 'A' as u16, false);
            face.source = fontdb::Source::Binary(Arc::new(Probe(weak.clone(), read.clone())));
            database.push_face_info(face);
            FontDiscovery {
                database: Arc::new(database),
                sets: Mutex::default(),
            }
        });
        discovery.prepare_fonts(Some("Primary"));
        assert!(read.load(Ordering::Relaxed));
    }

    #[test]
    fn concurrent_launches_share_only_matching_live_sets() {
        let mut database = fontdb::Database::new();
        database.push_face_info(fixture_face("Primary", 'A' as u16, false));
        database.push_face_info(fixture_face("Other", 'B' as u16, false));
        let cache = Mutex::new(DatabaseCache::default());
        let load = |config| {
            let output = FontLoad::default();
            load_fonts(&output, &cache, Some(config), false, Instant::now, || {
                database.clone()
            });
            output.fonts.into_inner().unwrap()
        };
        let first = thread::scope(|scope| {
            let worker = scope.spawn(|| load("Primary"));
            let first = load("Primary");
            assert!(Arc::ptr_eq(&first, &worker.join().unwrap()));
            first
        });
        let other = load("Other");
        assert!(!Arc::ptr_eq(&first, &other));
        let weak = Arc::downgrade(&first);
        drop(first);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn reject_font_changes_during_snapshot() {
        for previous in [b"".as_slice(), b"abc"] {
            let cached = Arc::new(previous.to_vec());
            assert!(read_font_snapshot(b"abcd".as_slice(), 3, cached.clone()).is_err());
            assert!(read_font_snapshot(b"ab".as_slice(), 3, cached).is_err());
        }
    }

    #[test]
    fn oversized_font_is_rejected_on_initial_load_and_refresh() {
        let path =
            std::env::temp_dir().join(format!("term41-oversized-{}.ttf", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_FONT_BYTES + 1).unwrap();
        assert!(open_font_snapshot(&path, None).is_err());
        assert!(open_font_snapshot(&path, Some(Arc::new(vec![1]))).is_err());
        std::fs::remove_file(path).unwrap();
        assert!(open_font_snapshot(&std::env::temp_dir(), None).is_err());
    }

    #[test]
    fn rediscovery_shares_unchanged_bytes_but_detects_same_size_replacements() {
        let path =
            std::env::temp_dir().join(format!("term41-shared-font-{}.ttf", std::process::id()));
        let source = fontdb::Source::File(path.clone());
        std::fs::write(&path, b"first").unwrap();
        let first = shared_font_data_from_source(&source).unwrap();
        let second = shared_font_data_from_source(&source).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        std::fs::write(&path, b"other").unwrap();
        let replacement = shared_font_data_from_source(&source).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(font_bytes(&replacement), b"other");
        assert_eq!(font_bytes(&first), b"first");
        assert!(shared_font_data_from_source(&source).is_none());
        let weak = Arc::downgrade(&replacement);
        drop(replacement);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn rediscovery_detects_changes_after_a_matching_prefix() {
        let path =
            std::env::temp_dir().join(format!("term41-long-font-{}.ttf", std::process::id()));
        let source = fontdb::Source::File(path.clone());
        let mut bytes = vec![1; 150_000];
        std::fs::write(&path, &bytes).unwrap();
        let first = shared_font_data_from_source(&source).unwrap();
        let same = shared_font_data_from_source(&source).unwrap();
        assert!(Arc::ptr_eq(&first, &same));

        bytes[80_000] = 2;
        std::fs::write(&path, &bytes).unwrap();
        let changed = shared_font_data_from_source(&source).unwrap();
        assert_eq!(font_bytes(&changed), bytes);
        assert_eq!(font_bytes(&first)[80_000], 1);

        bytes.truncate(70_000);
        std::fs::write(&path, &bytes).unwrap();
        let shorter = shared_font_data_from_source(&source).unwrap();
        assert_eq!(font_bytes(&shorter), bytes);
        bytes.extend_from_slice(b"new suffix");
        std::fs::write(&path, &bytes).unwrap();
        let longer = shared_font_data_from_source(&source).unwrap();
        assert_eq!(font_bytes(&longer), bytes);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_invalid_font_file_is_not_reloaded_until_rediscovery() {
        let path =
            std::env::temp_dir().join(format!("term41-invalid-font-{}.ttf", std::process::id()));
        std::fs::write(&path, []).unwrap();
        let face = LazyFontFace::new(
            fontdb::Source::File(path.clone()),
            0,
            false,
            false,
            false,
            false,
        );
        assert!(face.load().is_none());
        std::fs::write(&path, crate::FAIRFAX_HD).unwrap();
        assert!(face.load().is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn loaded_font_bytes_survive_file_truncation_and_removal() {
        let path =
            std::env::temp_dir().join(format!("term41-owned-font-{}.ttf", std::process::id()));
        std::fs::write(&path, crate::FAIRFAX_HD).unwrap();
        let face = LazyFontFace::new(
            fontdb::Source::File(path.clone()),
            0,
            false,
            false,
            false,
            false,
        );
        let loaded = face.load().unwrap();
        std::fs::write(&path, []).unwrap();
        assert_eq!(font_bytes(&loaded.data), crate::FAIRFAX_HD);
        assert!(loaded_font_ref(&loaded).is_ok());
        std::fs::remove_file(&path).unwrap();
        assert!(Arc::ptr_eq(&loaded, &face.load().unwrap()));
        assert_eq!(font_bytes(&loaded.data), crate::FAIRFAX_HD);
    }
}

#[cfg(not(feature = "system-fonts"))]
fn shared_font_data_from_source(source: &fontdb::Source) -> Option<SharedFontData> {
    match source {
        fontdb::Source::Binary(data) => Some(data.clone()),
        _ => None,
    }
}
