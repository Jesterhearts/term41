use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::thread;

use log::debug;
use log::info;
use log::warn;

use super::FontLoad;
use super::FontSet;
use super::FontSetId;
use super::LazyFontFace;
use super::PendingFonts;
use super::SharedFontData;
use super::eligible_font_color_score;
use super::snapshot::shared_font_data_from_source;
use super::snapshot::source_within_snapshot_limit;
use crate::FontId;
use crate::charmap::charmap_lookup;
use crate::color_tables::color_table_score;
use crate::families::FamilyVariants;

#[derive(Default)]
enum DatabaseCache {
    #[default]
    Empty,
    Scanning(Arc<OnceLock<Arc<FontDiscovery>>>),
    Ready(Arc<FontDiscovery>),
    Rescanning {
        current: Arc<FontDiscovery>,
        next: Arc<OnceLock<Arc<FontDiscovery>>>,
    },
}

static DATABASE: Mutex<DatabaseCache> = Mutex::new(DatabaseCache::Empty);

pub(crate) enum FontLoadStart {
    Ready(Arc<FontSet>),
    Pending {
        initial: Option<Arc<FontSet>>,
        pending: PendingFonts,
    },
}

enum FontLoadPlan {
    Ready(Arc<FontSet>),
    Prepare {
        discovery: Arc<FontDiscovery>,
    },
    Scan {
        initial: Option<Arc<FontSet>>,
        scan: Arc<OnceLock<Arc<FontDiscovery>>>,
    },
}

enum BackgroundWork {
    Prepare(Arc<FontDiscovery>),
    Scan(Arc<OnceLock<Arc<FontDiscovery>>>),
}

// Face IDs and fallback coverage belong to one scan. Size, scale and shaping
// plans belong to the window and do not affect which faces we load.
struct FontDiscovery {
    database: fontdb::Database,
    sets: Mutex<HashMap<Option<String>, PreparedSet>>,
}

enum PreparedSet {
    Loading(Arc<OnceLock<Arc<FontSet>>>),
    Ready(Weak<FontSet>),
}

impl FontDiscovery {
    fn ready_fonts(
        &self,
        config: Option<&str>,
    ) -> Option<Arc<FontSet>> {
        let key = config.map(str::to_owned);
        let sets = self.sets.lock().expect("prepared font sets");
        match sets.get(&key)? {
            PreparedSet::Loading(loading) => loading.get().cloned(),
            PreparedSet::Ready(fonts) => fonts.upgrade(),
        }
    }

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
        // parsing. Preload text faces and all automatically selected fallback
        // faces on the background loader thread so shaping never blocks on
        // disk I/O for automatic fallbacks, while keeping explicitly
        // configured color fonts lazy.
        loading
            .get_or_init(|| {
                let (fonts, configured_face_count) =
                    load_fonts_from_database_with_configured_count(&self.database, config);
                let fonts = Arc::new(fonts);
                for (index, face) in fonts.faces.iter().enumerate() {
                    if !face.is_color_hint || index >= configured_face_count {
                        face.load();
                    }
                }
                let mut sets = self.sets.lock().expect("prepared font sets");
                sets.insert(key, PreparedSet::Ready(Arc::downgrade(&fonts)));
                fonts
            })
            .clone()
    }
}

#[cfg(test)]
pub(crate) fn load_fonts_from_database(
    db: &fontdb::Database,
    fonts_config: Option<&str>,
) -> FontSet {
    load_fonts_from_database_with_configured_count(db, fonts_config).0
}

fn load_fonts_from_database_with_configured_count(
    db: &fontdb::Database,
    fonts_config: Option<&str>,
) -> (FontSet, usize) {
    let mut fonts: Vec<Arc<LazyFontFace>> = Vec::new();
    let mut family_variants: Vec<FamilyVariants> = Vec::new();
    let mut loaded_faces: HashMap<fontdb::ID, FontId> = HashMap::new();
    let mut configured_families: Vec<&str> = Vec::new();
    let mut configured_nerd_symbol: Option<FontId> = None;
    let mut snapshots = FontSnapshots::default();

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

            if append_family(
                db,
                &mut snapshots,
                &mut fonts,
                &mut family_variants,
                &mut loaded_faces,
                Some(&mut configured_nerd_symbol),
                &family,
                family_name,
            ) {
                configured_families.push(family_name);
            } else {
                warn!("font not found: {family_name}");
            }
        }
    }
    let configured_face_count = fonts.len();
    let configured_face_ids: HashSet<fontdb::ID> = loaded_faces.keys().copied().collect();

    append_default_monospace_fallback(
        db,
        &mut snapshots,
        &mut fonts,
        &mut family_variants,
        &mut loaded_faces,
        &configured_families,
    );
    // Append the auto-detected color emoji font ahead of automatic Nerd Symbol
    // fallback so an automatically selected color Nerd Font cannot override
    // platform emoji during the preferred color pass, while configured color
    // fonts still take precedence over both.
    let auto_color_emoji =
        append_color_emoji_fallback(db, &mut fonts, &mut loaded_faces, &configured_families);
    let nerd_symbol = configured_nerd_symbol.or_else(|| {
        append_nerd_symbol_fallback(
            db,
            &mut snapshots,
            &mut fonts,
            &mut loaded_faces,
            &configured_face_ids,
        )
    });

    (
        FontSet {
            id: FontSetId::default(),
            faces: fonts,
            families: family_variants,
            nerd_symbol,
            auto_color_emoji,
        },
        configured_face_count,
    )
}

#[allow(clippy::too_many_arguments)]
fn append_family<'a>(
    db: &'a fontdb::Database,
    snapshots: &mut FontSnapshots<'a>,
    fonts: &mut Vec<Arc<LazyFontFace>>,
    family_variants: &mut Vec<FamilyVariants>,
    loaded_faces: &mut HashMap<fontdb::ID, FontId>,
    mut nerd_symbol: Option<&mut Option<FontId>>,
    family: &fontdb::Family<'_>,
    family_name: &str,
) -> bool {
    let Some(regular) = load_family_variant(
        db,
        snapshots,
        fonts,
        loaded_faces,
        nerd_symbol.as_deref_mut(),
        family,
        fontdb::Weight::NORMAL,
        fontdb::Style::Normal,
        VariantStyle {
            is_bold: false,
            is_italic: false,
        },
    ) else {
        return false;
    };
    let bold = load_family_variant(
        db,
        snapshots,
        fonts,
        loaded_faces,
        nerd_symbol.as_deref_mut(),
        family,
        fontdb::Weight::BOLD,
        fontdb::Style::Normal,
        VariantStyle {
            is_bold: true,
            is_italic: false,
        },
    );
    let italic = load_family_variant(
        db,
        snapshots,
        fonts,
        loaded_faces,
        nerd_symbol.as_deref_mut(),
        family,
        fontdb::Weight::NORMAL,
        fontdb::Style::Italic,
        VariantStyle {
            is_bold: false,
            is_italic: true,
        },
    );
    let bold_italic = load_family_variant(
        db,
        snapshots,
        fonts,
        loaded_faces,
        nerd_symbol,
        family,
        fontdb::Weight::BOLD,
        fontdb::Style::Italic,
        VariantStyle {
            is_bold: true,
            is_italic: true,
        },
    );
    let variants = FamilyVariants {
        regular,
        bold,
        italic,
        bold_italic,
    };
    if !family_variants.contains(&variants) {
        info!(
            "loaded font family: {family_name} (bold={} italic={} bold_italic={})",
            bold.is_some(),
            italic.is_some(),
            bold_italic.is_some()
        );
        family_variants.push(variants);
    }
    true
}

fn plan_font_load(
    cache: &Mutex<DatabaseCache>,
    config: Option<&str>,
    rescan: bool,
) -> FontLoadPlan {
    enum CacheStep {
        Ready(Arc<FontDiscovery>),
        Scan {
            current: Option<Arc<FontDiscovery>>,
            slot: Arc<OnceLock<Arc<FontDiscovery>>>,
        },
    }

    let step = {
        let mut state = cache.lock().expect("system font database");
        match std::mem::take(&mut *state) {
            DatabaseCache::Empty => {
                let slot = Arc::new(OnceLock::new());
                *state = DatabaseCache::Scanning(slot.clone());
                CacheStep::Scan {
                    current: None,
                    slot,
                }
            }
            DatabaseCache::Scanning(slot) => {
                *state = DatabaseCache::Scanning(slot.clone());
                CacheStep::Scan {
                    current: None,
                    slot,
                }
            }
            DatabaseCache::Ready(discovery) if !rescan => {
                *state = DatabaseCache::Ready(discovery.clone());
                CacheStep::Ready(discovery)
            }
            DatabaseCache::Ready(current) => {
                let next = Arc::new(OnceLock::new());
                *state = DatabaseCache::Rescanning {
                    current,
                    next: next.clone(),
                };
                CacheStep::Scan {
                    current: None,
                    slot: next,
                }
            }
            DatabaseCache::Rescanning { current, next } => {
                let initial = (!rescan).then(|| current.clone());
                *state = DatabaseCache::Rescanning {
                    current,
                    next: next.clone(),
                };
                CacheStep::Scan {
                    current: initial,
                    slot: next,
                }
            }
        }
    };

    match step {
        CacheStep::Ready(discovery) => match discovery.ready_fonts(config) {
            Some(fonts) => FontLoadPlan::Ready(fonts),
            None => FontLoadPlan::Prepare { discovery },
        },
        CacheStep::Scan { current, slot } => FontLoadPlan::Scan {
            initial: current.and_then(|discovery| discovery.ready_fonts(config)),
            scan: slot,
        },
    }
}

fn complete_scan(
    cache: &Mutex<DatabaseCache>,
    slot: &OnceLock<Arc<FontDiscovery>>,
    scan: impl FnOnce() -> fontdb::Database,
) -> Arc<FontDiscovery> {
    slot.get_or_init(|| {
        let discovery = Arc::new(FontDiscovery {
            database: scan(),
            sets: Mutex::default(),
        });
        let mut state = cache.lock().expect("system font database");
        *state = DatabaseCache::Ready(discovery.clone());
        discovery
    })
    .clone()
}

fn finish_font_load(
    output: &FontLoad,
    cache: &Mutex<DatabaseCache>,
    work: BackgroundWork,
    config: Option<&str>,
    scan: impl FnOnce() -> fontdb::Database,
) {
    let discovery = match work {
        BackgroundWork::Prepare(discovery) => discovery,
        BackgroundWork::Scan(slot) => complete_scan(cache, &slot, scan),
    };
    output.publish(discovery.prepare_fonts(config));
}

fn spawn_font_loader(
    work: BackgroundWork,
    fonts_config: Option<String>,
    initial: Option<Arc<FontSet>>,
) -> FontLoadStart {
    let pending = Arc::new(FontLoad::default());
    let output = pending.clone();
    let spawn_result = thread::Builder::new()
        .name("font-loader".into())
        .spawn(move || {
            finish_font_load(&output, &DATABASE, work, fonts_config.as_deref(), || {
                let mut db = fontdb::Database::new();
                db.load_system_fonts();
                configure_default_monospace_family(&mut db);
                db
            });
        });
    if let Err(err) = spawn_result {
        warn!("failed to start font-loader thread: {err}");
        if let Some(fonts) = initial {
            return FontLoadStart::Ready(fonts);
        }
        pending.publish(Arc::new(FontSet::default()));
    }
    FontLoadStart::Pending { initial, pending }
}

pub(crate) fn start_font_load(fonts_config: Option<String>) -> FontLoadStart {
    match plan_font_load(&DATABASE, fonts_config.as_deref(), false) {
        FontLoadPlan::Ready(fonts) => FontLoadStart::Ready(fonts),
        FontLoadPlan::Prepare { discovery } => {
            spawn_font_loader(BackgroundWork::Prepare(discovery), fonts_config, None)
        }
        FontLoadPlan::Scan { initial, scan } => {
            spawn_font_loader(BackgroundWork::Scan(scan), fonts_config, initial)
        }
    }
}

pub(crate) fn start_font_rescan(fonts_config: Option<String>) -> PendingFonts {
    let FontLoadPlan::Scan { scan, .. } = plan_font_load(&DATABASE, fonts_config.as_deref(), true)
    else {
        unreachable!("rescan always schedules a database scan");
    };
    match spawn_font_loader(BackgroundWork::Scan(scan), fonts_config, None) {
        FontLoadStart::Pending { pending, .. } => pending,
        FontLoadStart::Ready(_) => unreachable!("rescan does not return an immediate font set"),
    }
}

type FontSnapshots<'a> = HashMap<&'a Path, Option<SharedFontData>>;

#[cfg(target_os = "macos")]
const PLATFORM_MONOSPACE_FAMILIES: &[&str] = &["Menlo", "SF Mono", "Monaco", "Courier New"];
#[cfg(target_os = "windows")]
const PLATFORM_MONOSPACE_FAMILIES: &[&str] =
    &["Cascadia Mono", "Cascadia Code", "Consolas", "Courier New"];
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const PLATFORM_MONOSPACE_FAMILIES: &[&str] = &[
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
    "Courier New",
];

// `fontdb::Database::load_system_fonts()` leaves `Family::Monospace` at
// "Courier New" on macOS and Windows, so query the platform's standard
// monospace families before falling back to `Family::Monospace`. On Linux and
// other Unix platforms, `fontdb` reads Fontconfig's monospace alias into
// `Family::Monospace`, so check `Family::Monospace` first.
const PREFER_PLATFORM_MONOSPACE_LIST: bool = cfg!(any(target_os = "macos", target_os = "windows"));

#[cfg(target_os = "macos")]
const PLATFORM_COLOR_EMOJI_FAMILIES: &[&str] = &["apple color emoji"];
#[cfg(target_os = "windows")]
const PLATFORM_COLOR_EMOJI_FAMILIES: &[&str] = &["segoe ui emoji"];
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const PLATFORM_COLOR_EMOJI_FAMILIES: &[&str] = &[
    "noto color emoji",
    "twemoji",
    "twitter color emoji",
    "emojione color",
    "joypixels",
    "openmoji",
];

const COLOR_EMOJI_SAMPLE: &[char] = &[
    '\u{1f600}', // Grinning face.
    '\u{1f44d}', // Thumbs up.
    '\u{2764}',  // Heavy black heart.
    '\u{2600}',  // Sun.
    '\u{231a}',  // Watch.
    '\u{1f525}', // Fire.
    '\u{1f389}', // Party popper.
];

pub(crate) const NERD_SYMBOL_FAMILY: &str = "nerd font";
pub(crate) const NERD_SYMBOL_FAMILY_MONO: &str = "nerd font mono";
const NERD_SYMBOL_SAMPLE: &[char] = &[
    '\u{e0a0}',  // Powerline branch.
    '\u{e0b0}',  // Powerline separator.
    '\u{e200}',  // Font Awesome Extension.
    '\u{e300}',  // Weather icons.
    '\u{e5fa}',  // Seti UI + custom icons.
    '\u{e700}',  // Devicons.
    '\u{f000}',  // Font Awesome.
    '\u{f400}',  // Octicons.
    '\u{f0001}', // Material Design Icons.
];

#[derive(Debug, Clone, Copy)]
struct VariantStyle {
    is_bold: bool,
    is_italic: bool,
}

/// Look up a face in `db` that matches `family` with *exactly* the requested
/// weight and style. fontdb's `query()` will fuzzy-match (a BOLD query falls
/// back to a NORMAL face when no bold is available); we reject those fuzzy
/// hits so a missing variant stays missing and the caller can record it as
/// `None` in the family table.
#[allow(clippy::too_many_arguments)]
fn load_family_variant<'a>(
    db: &'a fontdb::Database,
    snapshots: &mut FontSnapshots<'a>,
    fonts: &mut Vec<Arc<LazyFontFace>>,
    loaded_faces: &mut HashMap<fontdb::ID, FontId>,
    nerd_symbol: Option<&mut Option<FontId>>,
    family: &fontdb::Family<'_>,
    weight: fontdb::Weight,
    style: fontdb::Style,
    variant_style: VariantStyle,
) -> Option<FontId> {
    let (id, font_face) = if let fontdb::Family::Name(name) = family {
        pick_named_family_face(
            db,
            snapshots,
            loaded_faces,
            name,
            weight,
            style,
            variant_style,
        )?
    } else {
        let query = fontdb::Query {
            families: std::slice::from_ref(family),
            weight,
            stretch: fontdb::Stretch::Normal,
            style,
        };
        let id = db.query(&query)?;
        let face = db.face(id)?;
        if face.weight != weight || face.style != style {
            return None;
        }
        if loaded_faces.contains_key(&id) {
            (id, None)
        } else {
            let color_score = db.with_face_data(id, eligible_font_color_score)??;
            (
                id,
                Some(configured_face(
                    face,
                    snapshots,
                    color_score > 0,
                    variant_style,
                )?),
            )
        }
    };
    let font_id = if let Some(font_face) = font_face {
        let index = u32::try_from(fonts.len()).ok()?;
        let font_id = FontId::Face(index);
        fonts.push(font_face);
        loaded_faces.insert(id, font_id);
        font_id
    } else {
        *loaded_faces.get(&id)?
    };
    if let Some(slot) = nerd_symbol
        && slot.is_none()
        && db
            .face(id)
            .is_some_and(|face| nerd_symbol_family_priority(face).is_some())
    {
        *slot = Some(font_id);
    }
    Some(font_id)
}

fn configure_default_monospace_family(db: &mut fontdb::Database) {
    configure_default_monospace_family_with(
        db,
        PLATFORM_MONOSPACE_FAMILIES,
        PREFER_PLATFORM_MONOSPACE_LIST,
    );
}

fn configure_default_monospace_family_with(
    db: &mut fontdb::Database,
    platform_families: &[&str],
    prefer_platform_list: bool,
) {
    // Preserve an already-valid `Family::Monospace` alias instead of rewriting
    // it to `face.families[0]`, which could collide with another face when
    // Fontconfig matched a localized or secondary family name.
    if !prefer_platform_list
        && eligible_monospace_regular_id(db, &fontdb::Family::Monospace).is_some()
    {
        return;
    }
    if let Some(family) = find_platform_monospace(db, platform_families) {
        db.set_monospace_family(family);
    }
}

fn append_default_monospace_fallback<'a>(
    db: &'a fontdb::Database,
    snapshots: &mut FontSnapshots<'a>,
    fonts: &mut Vec<Arc<LazyFontFace>>,
    family_variants: &mut Vec<FamilyVariants>,
    loaded_faces: &mut HashMap<fontdb::ID, FontId>,
    configured_families: &[&str],
) {
    if eligible_monospace_regular_id(db, &fontdb::Family::Monospace).is_none() {
        return;
    }
    let family_name = db.family_name(&fontdb::Family::Monospace);
    if configured_families.iter().any(|configured| {
        configured.eq_ignore_ascii_case("monospace") || configured.eq_ignore_ascii_case(family_name)
    }) {
        return;
    }
    append_family(
        db,
        snapshots,
        fonts,
        family_variants,
        loaded_faces,
        None,
        &fontdb::Family::Monospace,
        family_name,
    );
}

// Default monospace discovery intentionally trusts `fontdb::Database::query`
// to resolve each family (including `Family::Monospace`) to a single face
// rather than scanning around colliding duplicate faces that share a family
// name. Explicit `fonts = "monospace"` and styled variants of the default
// monospace family likewise delegate directly to `db.query` via
// `load_family_variant`, relying on the OS and Fontconfig to provide a
// coherent family. Users with colliding or non-standard installs can name
// their preferred font explicitly in `fonts = "..."`.
fn eligible_monospace_regular_id(
    db: &fontdb::Database,
    family: &fontdb::Family<'_>,
) -> Option<fontdb::ID> {
    let query = fontdb::Query {
        families: std::slice::from_ref(family),
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    let id = db.query(&query)?;
    let face = db.face(id)?;
    if !face.monospaced
        || face.weight != fontdb::Weight::NORMAL
        || face.style != fontdb::Style::Normal
        || face.stretch != fontdb::Stretch::Normal
        || !source_within_snapshot_limit(&face.source)
    {
        return None;
    }
    let usable = db
        .with_face_data(id, |data, index| {
            eligible_font_color_score(data, index) == Some(0) && covers_basic_ascii(data, index)
        })
        .unwrap_or(false);
    usable.then_some(id)
}

fn find_platform_monospace(
    db: &fontdb::Database,
    platform_families: &[&str],
) -> Option<String> {
    platform_families.iter().find_map(|&name| {
        eligible_monospace_regular_id(db, &fontdb::Family::Name(name)).map(|_| name.to_owned())
    })
}

fn covers_basic_ascii(
    data: &[u8],
    face_index: u32,
) -> bool {
    let Ok(font) = read_fonts::FontRef::from_index(data, face_index) else {
        return false;
    };
    charmap_lookup(&font, 'A') != 0 && charmap_lookup(&font, '0') != 0
}

fn configured_face<'a>(
    face: &'a fontdb::FaceInfo,
    snapshots: &mut FontSnapshots<'a>,
    is_color_hint: bool,
    style: VariantStyle,
) -> Option<Arc<LazyFontFace>> {
    let font = LazyFontFace::new(
        face.source.clone(),
        face.index,
        is_color_hint,
        style.is_bold,
        style.is_italic,
    );
    // Fontdb probes mapped tables. Only take an owned snapshot now for
    // text faces, sharing one file read across variants in a collection.
    let font = match &face.source {
        fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) if !is_color_hint => {
            let data = snapshots
                .entry(path)
                .or_insert_with(|| shared_font_data_from_source(&face.source))
                .clone()?;
            font.with_snapshot(data)
        }
        _ => font,
    };
    Some(Arc::new(font))
}

fn append_nerd_symbol_fallback<'a>(
    db: &'a fontdb::Database,
    snapshots: &mut FontSnapshots<'a>,
    fonts: &mut Vec<Arc<LazyFontFace>>,
    loaded_faces: &mut HashMap<fontdb::ID, FontId>,
    configured_face_ids: &HashSet<fontdb::ID>,
) -> Option<FontId> {
    // Exclude only explicitly configured faces so all style variants of an
    // automatically loaded default monospace family still compete on symbol
    // coverage and reuse their existing `FontId` if selected.
    let (id, family_name, is_color_hint) = pick_nerd_symbol_face(db, configured_face_ids)?;
    if let Some(&existing_font_id) = loaded_faces.get(&id) {
        return Some(existing_font_id);
    }

    let font = db.face(id).and_then(|face| {
        configured_face(
            face,
            snapshots,
            is_color_hint,
            VariantStyle {
                is_bold: false,
                is_italic: false,
            },
        )
    })?;
    let index = u32::try_from(fonts.len()).ok()?;
    let font_id = FontId::Face(index);
    fonts.push(font);
    loaded_faces.insert(id, font_id);
    info!("loaded Nerd Font symbol fallback: {family_name}");
    Some(font_id)
}

fn pick_nerd_symbol_face<'a>(
    db: &'a fontdb::Database,
    excluded_face_ids: &HashSet<fontdb::ID>,
) -> Option<(fontdb::ID, &'a str, bool)> {
    let mut candidates: Vec<_> = db
        .faces()
        .filter(|face| !excluded_face_ids.contains(&face.id))
        .filter_map(|face| {
            let (name, priority) = nerd_symbol_family(face)?;
            let regular_style = face.weight == fontdb::Weight::NORMAL
                && face.style == fontdb::Style::Normal
                && face.stretch == fontdb::Stretch::Normal;
            Some((name, priority, regular_style, face))
        })
        .collect();
    candidates.sort_by_key(|&(_, _, regular, face)| (!regular, !face.monospaced));

    // Try another style only if the preferred face has no usable symbols.
    let mut scored = HashSet::new();
    candidates
        .into_iter()
        .filter_map(|(name, priority, regular, face)| {
            let key = name.to_lowercase();
            if scored.contains(&key) {
                return None;
            }
            let (glyph_score, is_color_hint) = db.with_face_data(face.id, |data, index| {
                let glyph_score = nerd_symbol_coverage_score(data, index);
                (glyph_score != 0).then(|| (glyph_score, color_table_score(data, index) > 0))
            })??;
            scored.insert(key);
            debug!("Nerd Font symbol fallback candidate: {name} (score={glyph_score})");
            let rank = (glyph_score, priority, regular, face.monospaced);
            Some((rank, face.id, name, is_color_hint))
        })
        .max_by_key(|(rank, ..)| *rank)
        .map(|(_, id, name, is_color_hint)| (id, name, is_color_hint))
}

pub(crate) fn nerd_symbol_family_priority(face: &fontdb::FaceInfo) -> Option<u8> {
    nerd_symbol_family(face).map(|(_, priority)| priority)
}

fn nerd_symbol_family(face: &fontdb::FaceInfo) -> Option<(&str, u8)> {
    face.families
        .iter()
        .filter_map(|(name, _)| {
            let normalized = name.to_lowercase();
            if normalized.contains(NERD_SYMBOL_FAMILY_MONO) {
                Some((name.as_str(), 2))
            } else if normalized.contains(NERD_SYMBOL_FAMILY) {
                Some((name.as_str(), 1))
            } else {
                None
            }
        })
        .max_by_key(|&(_, priority)| priority)
}

fn nerd_symbol_coverage_score(
    data: &[u8],
    face_index: u32,
) -> u8 {
    let Ok(font) = read_fonts::FontRef::from_index(data, face_index) else {
        return 0;
    };
    NERD_SYMBOL_SAMPLE
        .iter()
        .filter(|&&ch| charmap_lookup(&font, ch) != 0)
        .count()
        .try_into()
        .unwrap_or(u8::MAX)
}

fn append_color_emoji_fallback(
    db: &fontdb::Database,
    fonts: &mut Vec<Arc<LazyFontFace>>,
    loaded_faces: &mut HashMap<fontdb::ID, FontId>,
    configured_families: &[&str],
) -> Option<FontId> {
    let mut excluded_ids: HashSet<fontdb::ID> = loaded_faces.keys().copied().collect();
    while let Some((id, family_name, expected_sample_hits)) = pick_color_emoji_face(
        db,
        &excluded_ids,
        configured_families,
        PLATFORM_COLOR_EMOJI_FAMILIES,
    ) {
        excluded_ids.insert(id);
        let Some(face) = db.face(id) else {
            continue;
        };
        // Load and validate eagerly on the `font-loader` thread so the
        // rendering thread never stalls on disk I/O, and so a candidate whose
        // file changed or failed to load falls through to the next usable
        // emoji font. Appended after user-configured faces so configured color
        // fonts still take precedence.
        let lazy = LazyFontFace::new(
            face.source.clone(),
            face.index,
            true,
            face.weight.0 >= 600,
            face.style != fontdb::Style::Normal,
        );
        let Some(loaded) = lazy.load() else {
            continue;
        };
        if !loaded.is_color
            || (expected_sample_hits > 0
                && super::loaded_font_ref(&loaded)
                    .map(|font| color_emoji_sample_hits(&font))
                    .unwrap_or(0)
                    == 0)
        {
            continue;
        }
        let index = u32::try_from(fonts.len()).ok()?;
        let font_id = FontId::Face(index);
        fonts.push(Arc::new(lazy));
        loaded_faces.insert(id, font_id);
        info!("loaded color emoji fallback: {family_name}");
        return Some(font_id);
    }
    None
}

fn pick_color_emoji_face<'a>(
    db: &'a fontdb::Database,
    loaded_face_ids: &HashSet<fontdb::ID>,
    configured_families: &[&str],
    platform_families: &[&str],
) -> Option<(fontdb::ID, &'a str, u8)> {
    let eligible = |face: &fontdb::FaceInfo| {
        !loaded_face_ids.contains(&face.id)
            && !configured_families
                .iter()
                .any(|configured| face_matches_family(face, configured))
    };

    // Check known platform emoji families in priority order so systems with a
    // standard emoji font stop at the first usable match without opening other
    // fonts. Keep a zero-hit platform match only as a last resort if no
    // candidate demonstrates standalone color emoji coverage.
    let mut zero_hit_fallback = None;
    for &preferred in platform_families {
        if let Some((id, name, sample_hits)) = pick_best_color_emoji_candidate(
            db,
            db.faces()
                .filter(|face| eligible(face) && face_matches_family(face, preferred)),
            false,
        ) {
            if sample_hits > 0 {
                return Some((id, name, sample_hits));
            }
            zero_hit_fallback.get_or_insert((id, name, sample_hits));
        }
    }

    // Fall back to other installed fonts whose family name indicates an emoji
    // font so minimal systems without an emoji font open zero unrelated files.
    pick_best_color_emoji_candidate(
        db,
        db.faces()
            .filter(|face| eligible(face) && is_emoji_named_family(face)),
        true,
    )
    .or(zero_hit_fallback)
}

fn pick_best_color_emoji_candidate<'a>(
    db: &'a fontdb::Database,
    candidates: impl Iterator<Item = &'a fontdb::FaceInfo>,
    require_sample_hits: bool,
) -> Option<(fontdb::ID, &'a str, u8)> {
    candidates
        .filter_map(|face| {
            let (sample_hits, color_score) = color_emoji_candidate(db, face, require_sample_hits)?;
            let family_name = face.families.first().map_or("", |(name, _)| name.as_str());
            let rank = (
                std::cmp::Reverse(sample_hits),
                std::cmp::Reverse(color_score),
                face.style != fontdb::Style::Normal,
                face.stretch != fontdb::Stretch::Normal,
                face.weight.0.abs_diff(fontdb::Weight::NORMAL.0),
                family_name.to_lowercase(),
            );
            Some((rank, face.id, family_name, sample_hits))
        })
        .min_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, id, name, sample_hits)| (id, name, sample_hits))
}

fn face_matches_family(
    face: &fontdb::FaceInfo,
    family_name: &str,
) -> bool {
    face.families
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(family_name))
}

fn is_emoji_named_family(face: &fontdb::FaceInfo) -> bool {
    // "moji" covers "emoji", "twemoji", "openmoji", "blobmoji", etc.
    face.families
        .iter()
        .any(|(name, _)| name.to_lowercase().contains("moji"))
}

fn color_emoji_candidate(
    db: &fontdb::Database,
    face: &fontdb::FaceInfo,
    require_sample_hits: bool,
) -> Option<(u8, u8)> {
    if !source_within_snapshot_limit(&face.source) {
        return None;
    }
    let (color_score, sample_hits) = db.with_face_data(face.id, |data, index| {
        let color_score = eligible_font_color_score(data, index)?;
        if color_score == 0 {
            return None;
        }
        let font = read_fonts::FontRef::from_index(data, index).ok()?;
        let sample_hits = color_emoji_sample_hits(&font);
        Some((color_score, sample_hits))
    })??;
    if require_sample_hits && sample_hits == 0 {
        return None;
    }
    Some((sample_hits, color_score))
}

fn color_emoji_sample_hits(font: &read_fonts::FontRef<'_>) -> u8 {
    COLOR_EMOJI_SAMPLE
        .iter()
        .filter(|&&ch| {
            let gid = charmap_lookup(font, ch);
            gid != 0
                && u16::try_from(gid)
                    .is_ok_and(|gid| crate::rasterize::has_standalone_color_glyph(font, gid))
        })
        .count()
        .try_into()
        .unwrap_or(u8::MAX)
}

fn pick_named_family_face<'a>(
    db: &'a fontdb::Database,
    snapshots: &mut FontSnapshots<'a>,
    loaded_faces: &HashMap<fontdb::ID, FontId>,
    name: &str,
    weight: fontdb::Weight,
    style: fontdb::Style,
    variant_style: VariantStyle,
) -> Option<(fontdb::ID, Option<Arc<LazyFontFace>>)> {
    let mut candidates: Vec<_> = db
        .faces()
        .filter(|face| {
            face.weight == weight
                && face.style == style
                && face.stretch == fontdb::Stretch::Normal
                && face.families.iter().any(|family| family.0 == name)
        })
        .filter_map(|face| {
            let score = db.with_face_data(face.id, eligible_font_color_score)??;
            Some((face, score))
        })
        .collect();

    // Try the highest color score first, keeping the last face on equal
    // scores. If the preferred face is already loaded, reuse its existing
    // `FontId` instead of falling through to a lower-ranked duplicate or
    // dropping distinct styled variants on the caller. Color faces stay lazy
    // even when another face shares the name.
    let has_alternative = candidates.len() > 1;
    candidates.sort_by_key(|(_, score)| *score);
    for (face, score) in candidates.into_iter().rev() {
        if loaded_faces.contains_key(&face.id) {
            return Some((face.id, None));
        }
        let Some(font) = configured_face(face, snapshots, score > 0, variant_style) else {
            continue;
        };
        if has_alternative && !font.is_color_hint && font.load().is_none() {
            continue;
        }
        return Some((face.id, Some(font)));
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use smol_str::SmolStr;

    use super::*;
    use crate::FontSystem;
    use crate::attrs::CellAttrs;
    use crate::tests::fixture_face;

    #[test]
    fn single_named_face_stays_lazy_during_selection() {
        let mut database = fontdb::Database::new();
        database.push_face_info(fixture_face("Primary", u16::from(b'A'), false));

        let fonts = load_fonts_from_database(&database, Some("Primary"));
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
        let fonts = load_fonts_from_database(&database, Some("Primary"));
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
            database,
            sets: Mutex::default(),
        };
        let prepared = discovery.prepare_fonts(Some("Text, Color"));
        let color = prepared.face(FontId::Face(1)).unwrap();
        assert!(color.is_color_hint);
        assert!(!color.load_attempted());
        assert!(color.snapshot.is_none());

        let pending = Arc::new(FontLoad::default());
        pending.publish(prepared.clone());
        let mut fonts = FontSystem::with_fonts(None, 18.0, 1, None, Some(pending));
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
    fn launches_reuse_cached_fonts_until_explicit_rescan() {
        let cache = Mutex::new(DatabaseCache::default());
        let config = "Primary, Explicit, Installed";
        let mut initial = fontdb::Database::new();
        initial.push_face_info(fixture_face("Primary", 'A' as u16, false));
        initial.push_face_info(fixture_face("Explicit", 0x0915, false));
        let mut installed = initial.clone();
        installed.push_face_info(fixture_face("Installed", 0x0916, false));

        let launch_from_plan = |plan: FontLoadPlan| match plan {
            FontLoadPlan::Ready(fonts) => {
                let fonts = FontSystem::with_fonts(Some(config.into()), 18.0, 1, Some(fonts), None);
                (fonts, None)
            }
            FontLoadPlan::Prepare { discovery } => {
                let pending = Arc::new(FontLoad::default());
                let fonts = FontSystem::with_fonts(
                    Some(config.into()),
                    18.0,
                    1,
                    None,
                    Some(pending.clone()),
                );
                (fonts, Some((pending, BackgroundWork::Prepare(discovery))))
            }
            FontLoadPlan::Scan { initial, scan } => {
                let pending = Arc::new(FontLoad::default());
                let fonts = FontSystem::with_fonts(
                    Some(config.into()),
                    18.0,
                    1,
                    initial,
                    Some(pending.clone()),
                );
                (fonts, Some((pending, BackgroundWork::Scan(scan))))
            }
        };
        let indices = |fonts: &mut FontSystem| {
            ["क", "ख"].map(|text| {
                fonts.shape_row(&[SmolStr::new(text)], &[CellAttrs::empty()])[0].font_id
            })
        };

        // Cold start: Empty -> Scanning -> Ready.
        let (mut first, work) = launch_from_plan(plan_font_load(&cache, Some(config), false));
        assert!(!first.has_loaded_fonts());
        assert!(first.font_discovery_pending());
        let (pending, work) = work.expect("cold start requires a scan");
        finish_font_load(&pending, &cache, work, Some(config), || initial);
        assert!(first.sync_loaded_fonts());
        assert!(!first.font_discovery_pending());
        assert!(first.has_loaded_fonts());
        assert_eq!(indices(&mut first), [FontId::Face(1), FontId::Missing]);

        // Subsequent launch: Ready hit is synchronous and shares the FontSet.
        let (mut second, work) = launch_from_plan(plan_font_load(&cache, Some(config), false));
        assert!(work.is_none());
        assert!(second.has_loaded_fonts());
        assert!(!second.font_discovery_pending());
        assert!(Arc::ptr_eq(&first.snapshot.fonts, &second.snapshot.fonts));
        assert_eq!(indices(&mut second), [FontId::Face(1), FontId::Missing]);
        assert!(!second.sync_loaded_fonts());

        // Different config while Ready reuses the cached database without
        // rescanning.
        let other_plan = plan_font_load(&cache, Some("Primary"), false);
        let FontLoadPlan::Prepare { discovery } = other_plan else {
            panic!("uncached config on Ready database must prepare without rescanning");
        };
        let other_pending = Arc::new(FontLoad::default());
        finish_font_load(
            &other_pending,
            &cache,
            BackgroundWork::Prepare(discovery),
            Some("Primary"),
            || panic!("cached database must not be scanned again"),
        );
        let other_fonts = other_pending.fonts.get().unwrap().clone();
        assert!(!Arc::ptr_eq(&first.snapshot.fonts, &other_fonts));
        drop(other_fonts);

        // Explicit rescan transitions Ready -> Rescanning. A new window opened
        // during the rescan starts synchronously with the existing font set
        // (never falling back to the embedded font) and adopts the rescanned
        // set once complete.
        let rescan_plan = plan_font_load(&cache, Some(config), true);
        let FontLoadPlan::Scan {
            initial: rescan_initial,
            scan: rescan_slot,
        } = rescan_plan
        else {
            panic!("explicit rescan must schedule a scan");
        };
        assert!(rescan_initial.is_none());

        // A concurrent explicit rescan shares the same scan slot.
        let FontLoadPlan::Scan {
            initial: second_rescan_initial,
            scan: second_rescan_slot,
        } = plan_font_load(&cache, Some(config), true)
        else {
            panic!("concurrent rescan must share the in-flight scan");
        };
        assert!(second_rescan_initial.is_none());
        assert!(Arc::ptr_eq(&rescan_slot, &second_rescan_slot));

        let (mut during_rescan, during_work) =
            launch_from_plan(plan_font_load(&cache, Some(config), false));
        assert!(during_rescan.has_loaded_fonts());
        assert!(during_rescan.font_discovery_pending());
        assert!(Arc::ptr_eq(
            &first.snapshot.fonts,
            &during_rescan.snapshot.fonts
        ));
        assert_eq!(
            during_rescan.shape_row(&[SmolStr::new("क")], &[CellAttrs::empty()])[0].font_id,
            FontId::Face(1)
        );
        let (during_pending, during_work) = during_work.expect("rescanning keeps pending work");
        let BackgroundWork::Scan(during_slot) = &during_work else {
            panic!("launch during rescan must await the in-flight scan");
        };
        assert!(Arc::ptr_eq(&rescan_slot, during_slot));

        let rescan_pending = Arc::new(FontLoad::default());
        finish_font_load(
            &rescan_pending,
            &cache,
            BackgroundWork::Scan(rescan_slot),
            Some(config),
            || installed,
        );
        finish_font_load(&during_pending, &cache, during_work, Some(config), || {
            panic!("shared rescan must run only once")
        });

        let metrics = (
            during_rescan.display.cell_width,
            during_rescan.display.cell_height,
        );
        assert!(during_rescan.sync_loaded_fonts());
        assert!(!during_rescan.font_discovery_pending());
        assert!(during_rescan.has_loaded_fonts());
        assert!(!Arc::ptr_eq(
            &first.snapshot.fonts,
            &during_rescan.snapshot.fonts
        ));
        assert_eq!(
            indices(&mut during_rescan),
            [FontId::Face(1), FontId::Face(2)]
        );
        assert_eq!(
            (
                during_rescan.display.cell_width,
                during_rescan.display.cell_height
            ),
            metrics
        );
        assert!(!during_rescan.sync_loaded_fonts());
        assert_eq!(indices(&mut first), [FontId::Face(1), FontId::Missing]);

        // Launches after rescan complete synchronously with the refreshed set.
        let (mut after_rescan, work) =
            launch_from_plan(plan_font_load(&cache, Some(config), false));
        assert!(work.is_none());
        assert!(after_rescan.has_loaded_fonts());
        assert!(!after_rescan.font_discovery_pending());
        assert!(Arc::ptr_eq(
            &during_rescan.snapshot.fonts,
            &after_rescan.snapshot.fonts
        ));
        assert_eq!(
            indices(&mut after_rescan),
            [FontId::Face(1), FontId::Face(2)]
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
                database,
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
        let load = |config| match plan_font_load(&cache, Some(config), false) {
            FontLoadPlan::Ready(fonts) => fonts,
            FontLoadPlan::Prepare { discovery } => {
                let output = FontLoad::default();
                finish_font_load(
                    &output,
                    &cache,
                    BackgroundWork::Prepare(discovery),
                    Some(config),
                    || panic!("cached database must not be scanned again"),
                );
                output.fonts.into_inner().unwrap()
            }
            FontLoadPlan::Scan { scan, .. } => {
                let output = FontLoad::default();
                finish_font_load(
                    &output,
                    &cache,
                    BackgroundWork::Scan(scan),
                    Some(config),
                    || database.clone(),
                );
                output.fonts.into_inner().unwrap()
            }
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

    fn cff_without_color(name: &str) -> fontdb::FaceInfo {
        let mut data = include_bytes!("../../resources/fonts/mixed-cff-svg-test.otf").to_vec();
        // Rename the SVG table so the fixture has only CFF outlines.
        let table_count = usize::from(u16::from_be_bytes([data[4], data[5]]));
        let table = data[12..12 + 16 * table_count]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .find(|entry| &entry[..4] == b"SVG ")
            .unwrap();
        table[..4].copy_from_slice(b"SVG!");
        let mut face = fixture_face(name, u16::from(b'A'), false);
        face.source = fontdb::Source::Binary(Arc::new(data));
        face
    }

    fn without_outlines_or_color(name: &str) -> fontdb::FaceInfo {
        let mut data = include_bytes!("../../resources/fonts/mixed-cff-svg-test.otf").to_vec();
        let table_count = usize::from(u16::from_be_bytes([data[4], data[5]]));
        for entry in data[12..12 + 16 * table_count].as_chunks_mut::<16>().0 {
            if &entry[..4] == b"SVG " {
                entry[..4].copy_from_slice(b"SVG!");
            } else if &entry[..4] == b"CFF " {
                entry[..4].copy_from_slice(b"CFF!");
            }
        }
        let mut face = fixture_face(name, u16::from(b'A'), false);
        face.source = fontdb::Source::Binary(Arc::new(data));
        face
    }

    #[test]
    fn named_face_prefers_color_and_keeps_the_last_equal_score() {
        let mut db = fontdb::Database::new();
        let name = "Duplicate Font";
        let text = fixture_face(name, u16::from(b'A'), false);
        let mut color = text.clone();
        let svg = include_bytes!("../../resources/fonts/mixed-cff-svg-test.otf");
        color.source = fontdb::Source::Binary(Arc::new(svg));
        for face in [color.clone(), color, text] {
            db.push_face_info(face);
        }
        let later_color = db.faces().nth(1).unwrap().id;
        let (id, face) = pick_named_family_face(
            &db,
            &mut FontSnapshots::default(),
            &HashMap::new(),
            name,
            fontdb::Weight::NORMAL,
            fontdb::Style::Normal,
            VariantStyle {
                is_bold: false,
                is_italic: false,
            },
        )
        .unwrap();
        let face = face.unwrap();
        assert_eq!(id, later_color);
        assert!(face.is_color());
        assert!(!face.load_attempted());

        // Repeating the configured family name must not fall through to the
        // lower-ranked monochrome duplicate.
        let repeated = load_fonts_from_database(&db, Some("Duplicate Font, Duplicate Font"));
        assert_eq!(repeated.families.len(), 1);
        assert_eq!(repeated.faces.len(), 1);
        assert!(repeated.faces[0].is_color());

        // Two configured family names sharing a regular face reuse it without
        // dropping distinct styled variants on the second name.
        let mut shared_db = fontdb::Database::new();
        let mut regular = fixture_face("PrimaryName", u16::from(b'A'), false);
        regular
            .families
            .push(("LocalizedName".into(), fontdb::Language::Japanese_Japan));
        shared_db.push_face_info(regular);
        let mut bold = fixture_face("LocalizedName", u16::from(b'B'), false);
        bold.weight = fontdb::Weight::BOLD;
        shared_db.push_face_info(bold);
        let shared = load_fonts_from_database(&shared_db, Some("PrimaryName, LocalizedName"));
        assert_eq!(shared.faces.len(), 2);
        assert_eq!(shared.families.len(), 2);
        assert_eq!(shared.families[0].regular, FontId::Face(0));
        assert_eq!(shared.families[0].bold, None);
        assert_eq!(shared.families[1].regular, FontId::Face(0));
        assert_eq!(shared.families[1].bold, Some(FontId::Face(1)));
    }

    #[test]
    fn named_family_loads_monochrome_cff_face() {
        let mut db = fontdb::Database::new();
        db.push_face_info(cff_without_color("Mono CFF"));

        let fonts = load_fonts_from_database(&db, Some("Mono CFF"));
        assert_eq!(fonts.families.len(), 1);
        let loaded = fonts
            .face(fonts.families[0].regular)
            .unwrap()
            .load()
            .unwrap();
        assert!(loaded.has_outlines);
        assert!(!loaded.is_color);
    }

    #[test]
    fn named_family_uses_outline_face_next_to_unsupported_duplicate_in_either_order() {
        let name = "Duplicate Font";
        let truetype = fixture_face(name, u16::from(b'A'), false);
        let unsupported = without_outlines_or_color(name);
        for faces in [
            [truetype.clone(), unsupported.clone()],
            [unsupported, truetype],
        ] {
            let mut db = fontdb::Database::new();
            for face in faces {
                db.push_face_info(face);
            }

            let fonts = load_fonts_from_database(&db, Some(name));
            let regular = fonts.face(fonts.families[0].regular).unwrap();
            assert!(regular.load().unwrap().has_outlines);
        }
    }

    #[test]
    fn named_family_can_fall_back_when_all_duplicates_are_unsupported() {
        let mut db = fontdb::Database::new();
        db.push_face_info(without_outlines_or_color("Duplicate Font"));
        db.push_face_info(without_outlines_or_color("Duplicate Font"));
        db.push_face_info(fixture_face("Fallback", u16::from(b'B'), false));

        let fonts = load_fonts_from_database(&db, Some("Duplicate Font, Fallback"));
        assert_eq!(fonts.families.len(), 1);
        let regular = fonts.families[0].regular;
        let loaded = fonts.face(regular).unwrap().load().unwrap();
        assert_ne!(
            charmap_lookup(&super::super::loaded_font_ref(&loaded).unwrap(), 'B'),
            0
        );
    }

    fn monospaced_ascii_face(name: &str) -> fontdb::FaceInfo {
        let mut face = fixture_face(name, u16::from(b'A'), false);
        face.monospaced = true;
        // Include '0' as well so `covers_basic_ascii` recognizes it.
        let fontdb::Source::Binary(bytes) = face.source else {
            unreachable!();
        };
        let mut data = bytes.as_ref().as_ref().to_vec();
        crate::tests::remap_fixture(&mut data, u16::from(b'0'), u16::from(b'A'));
        face.source = fontdb::Source::Binary(Arc::new(data));
        face
    }

    fn resolved_monospace_family(
        db: &fontdb::Database,
        platform_families: &[&str],
        prefer_platform_list: bool,
    ) -> Option<String> {
        let mut db = db.clone();
        configure_default_monospace_family_with(&mut db, platform_families, prefer_platform_list);
        let id = eligible_monospace_regular_id(&db, &fontdb::Family::Monospace)?;
        db.face(id)?.families.first().map(|(name, _)| name.clone())
    }

    #[test]
    fn default_monospace_prefers_platform_list_on_mac_and_windows_and_fontconfig_on_unix() {
        let mut db = fontdb::Database::new();
        db.push_face_info(monospaced_ascii_face("Courier New"));
        db.push_face_info(monospaced_ascii_face("Menlo"));
        db.push_face_info(monospaced_ascii_face("Consolas"));
        db.push_face_info(monospaced_ascii_face("Custom Fontconfig Mono"));
        db.set_monospace_family("Custom Fontconfig Mono");

        // macOS/Windows mode prefers platform list ahead of generic Monospace.
        assert_eq!(
            resolved_monospace_family(&db, &["Menlo", "SF Mono", "Monaco", "Courier New"], true)
                .as_deref(),
            Some("Menlo")
        );
        assert_eq!(
            resolved_monospace_family(
                &db,
                &["Cascadia Mono", "Cascadia Code", "Consolas", "Courier New"],
                true
            )
            .as_deref(),
            Some("Consolas")
        );

        // Linux/Unix mode prefers Fontconfig's Family::Monospace first.
        assert_eq!(
            resolved_monospace_family(
                &db,
                &["DejaVu Sans Mono", "Liberation Mono", "Courier New"],
                false
            )
            .as_deref(),
            Some("Custom Fontconfig Mono")
        );
    }

    #[test]
    fn default_monospace_rejects_proportional_and_returns_none_without_matching_query() {
        let mut db = fontdb::Database::new();
        let mut proportional = monospaced_ascii_face("Proportional Sans");
        proportional.monospaced = false;
        db.push_face_info(proportional);
        db.push_face_info(monospaced_ascii_face("Unlisted Mono"));
        db.set_monospace_family("Proportional Sans");

        // A proportional Fontconfig monospace alias is rejected; when no
        // platform monospace matches either, discovery returns None so
        // embedded Fairfax HD serves as the fallback without scanning every
        // installed font.
        assert_eq!(resolved_monospace_family(&db, &["Missing"], false), None);
        assert!(load_fonts_from_database(&db, None).families.is_empty());

        // When a valid monospaced platform family exists, it replaces the
        // proportional alias.
        db.push_face_info(monospaced_ascii_face("DejaVu Sans Mono"));
        assert_eq!(
            resolved_monospace_family(&db, &["DejaVu Sans Mono"], false).as_deref(),
            Some("DejaVu Sans Mono")
        );
    }

    #[test]
    fn default_monospace_preserves_validated_secondary_alias() {
        let mut db = fontdb::Database::new();
        let mut colliding_first = monospaced_ascii_face("SharedFirst");
        colliding_first.monospaced = false;
        db.push_face_info(colliding_first);
        let mut localized = monospaced_ascii_face("SharedFirst");
        localized
            .families
            .push(("LocalizedMono".into(), fontdb::Language::Japanese_Japan));
        let localized_id = db.push_face_info(localized);
        db.set_monospace_family("LocalizedMono");

        // Preserves the validated alias on Unix without rewriting it to
        // `SharedFirst` (which would collide with the proportional face).
        let mut unix_db = db.clone();
        configure_default_monospace_family_with(&mut unix_db, &["DejaVu Sans Mono"], false);
        assert_eq!(
            eligible_monospace_regular_id(&unix_db, &fontdb::Family::Monospace),
            Some(localized_id)
        );
        assert_eq!(load_fonts_from_database(&unix_db, None).families.len(), 1);
        assert_eq!(
            load_fonts_from_database(&unix_db, Some("monospace"))
                .families
                .len(),
            1
        );

        // Configuring a distinct proportional font whose secondary alias
        // matches the system monospace name must not suppress the monospace
        // fallback.
        let mut overlap_db = fontdb::Database::new();
        overlap_db.push_face_info(monospaced_ascii_face("SystemMono"));
        let mut configured_prop = monospaced_ascii_face("ConfiguredProp");
        configured_prop.monospaced = false;
        configured_prop
            .families
            .push(("SystemMono".into(), fontdb::Language::Japanese_Japan));
        overlap_db.push_face_info(configured_prop);
        overlap_db.set_monospace_family("SystemMono");
        assert_eq!(
            load_fonts_from_database(&overlap_db, Some("ConfiguredProp"))
                .families
                .len(),
            2
        );

        // Also preserves the validated alias when no platform list entry
        // exists.
        let mut platform_db = db;
        configure_default_monospace_family_with(&mut platform_db, &["Missing"], true);
        assert_eq!(
            eligible_monospace_regular_id(&platform_db, &fontdb::Family::Monospace),
            Some(localized_id)
        );
    }

    #[test]
    fn default_monospace_appends_after_configured_and_before_embedded_without_duplication() {
        let mut db = fontdb::Database::new();
        db.push_face_info(fixture_face("Primary", u16::from(b'A'), false));
        let sys_mono = monospaced_ascii_face("SysMono");
        let mut sys_mono_bold = sys_mono.clone();
        sys_mono_bold.weight = fontdb::Weight::BOLD;
        db.push_face_info(sys_mono);
        db.push_face_info(sys_mono_bold);
        db.set_monospace_family("SysMono");

        // Configured font + default system monospace (before Fairfax HD).
        let fonts = load_fonts_from_database(&db, Some("Primary"));
        assert_eq!(fonts.families.len(), 2);
        assert_eq!(fonts.families[0].regular, FontId::Face(0));
        assert_eq!(fonts.families[1].regular, FontId::Face(1));
        assert_eq!(fonts.families[1].bold, Some(FontId::Face(2)));

        // Already configured "SysMono" is not duplicated.
        let deduped = load_fonts_from_database(&db, Some("SysMono"));
        assert_eq!(deduped.families.len(), 1);
        assert_eq!(deduped.faces.len(), 2);

        // No configured fonts: default monospace becomes the primary family.
        let default_only = load_fonts_from_database(&db, None);
        assert_eq!(default_only.families.len(), 1);
        assert_eq!(default_only.families[0].regular, FontId::Face(0));
        assert_eq!(default_only.families[0].bold, Some(FontId::Face(1)));
    }

    #[test]
    fn color_emoji_fallback_prefers_platform_family_and_skips_non_emoji_color_fonts() {
        let mut db = fontdb::Database::new();
        db.push_face_info(crate::tests::color_fixture_face("Decorative", 0x2615));
        assert!(pick_color_emoji_face(&db, &HashSet::new(), &[], &["noto color emoji"]).is_none());

        db.push_face_info(crate::tests::color_fixture_face("Generic Emoji", 0x2600));
        let (_, name, _) =
            pick_color_emoji_face(&db, &HashSet::new(), &[], &["noto color emoji"]).unwrap();
        assert_eq!(name, "Generic Emoji");

        db.push_face_info(crate::tests::color_fixture_face("Noto Color Emoji", 0x2600));
        let (_, name, _) =
            pick_color_emoji_face(&db, &HashSet::new(), &[], &["noto color emoji"]).unwrap();
        assert_eq!(name, "Noto Color Emoji");
    }

    #[test]
    fn color_emoji_prefers_usable_coverage_over_zero_hit_platform_family() {
        let mut db = fontdb::Database::new();
        // Preferred platform family with color tables but no sample emoji hits.
        let noto_id =
            db.push_face_info(crate::tests::color_fixture_face("Noto Color Emoji", 0x2615));
        // Still kept as last resort when no other emoji font has coverage.
        assert_eq!(
            pick_color_emoji_face(&db, &HashSet::new(), &[], &["noto color emoji", "twemoji"]),
            Some((noto_id, "Noto Color Emoji", 0))
        );

        // Once a font with demonstrated sample coverage exists, it wins over
        // the zero-hit preferred family.
        let twemoji_id = db.push_face_info(crate::tests::color_fixture_face("Twemoji", 0x2600));
        assert_eq!(
            pick_color_emoji_face(&db, &HashSet::new(), &[], &["noto color emoji", "twemoji"]),
            Some((twemoji_id, "Twemoji", 1))
        );
    }

    #[test]
    fn duplicate_configured_emoji_family_is_not_selected_as_auto_fallback() {
        let mut db = fontdb::Database::new();
        db.push_face_info(crate::tests::color_fixture_face("Noto Color Emoji", 0x2600));
        db.push_face_info(crate::tests::color_fixture_face("Noto Color Emoji", 0x2600));

        let fonts = load_fonts_from_database(&db, Some("Noto Color Emoji"));
        assert_eq!(fonts.faces.len(), 1);
        assert_eq!(fonts.auto_color_emoji, None);

        // A different installed emoji family is still selected as fallback.
        db.push_face_info(crate::tests::color_fixture_face("Twemoji", 0x231a));
        let with_backup = load_fonts_from_database(&db, Some("Noto Color Emoji"));
        assert_eq!(with_backup.faces.len(), 2);
        assert_eq!(with_backup.auto_color_emoji, Some(FontId::Face(1)));
    }

    #[test]
    fn color_nerd_font_does_not_disable_color_emoji_fallback() {
        let mut db = fontdb::Database::new();
        // Nerd Font with color tables covering both a Private Use icon and an
        // emoji codepoint that overlaps the system color emoji font.
        let mut color_nerd = crate::tests::color_fixture_face("Symbols Nerd Font Mono", 0x2600);
        let fontdb::Source::Binary(bytes) = color_nerd.source else {
            unreachable!();
        };
        let mut data = bytes.as_ref().as_ref().to_vec();
        crate::tests::remap_fixture(&mut data, 0x2600, 0xe0b0);
        color_nerd.source = fontdb::Source::Binary(Arc::new(data));
        db.push_face_info(color_nerd);
        db.push_face_info(crate::tests::color_fixture_face("Installed Emoji", 0x2600));

        let fonts = Arc::new(load_fonts_from_database(&db, None));
        assert_eq!(fonts.faces.len(), 2);
        assert_eq!(fonts.auto_color_emoji, Some(FontId::Face(0)));
        assert_eq!(fonts.nerd_symbol, Some(FontId::Face(1)));

        // Emoji presentation prefers the detected emoji font over the
        // automatic color Nerd Font, while Private Use prefers Nerd Symbols.
        let pending = Arc::new(FontLoad::default());
        pending.publish(fonts);
        let mut system = FontSystem::with_fonts(None, 18.0, 1, None, Some(pending));
        assert!(system.sync_loaded_fonts());
        let emoji = system.shape_row(&[SmolStr::new("☀\u{fe0f}")], &[CellAttrs::empty()]);
        assert_eq!(emoji[0].font_id, FontId::Face(0));
        let icon = system.shape_row(&[SmolStr::new("\u{e0b0}")], &[CellAttrs::empty()]);
        assert_eq!(icon[0].font_id, FontId::Face(1));
    }

    #[test]
    fn default_monospace_skips_condensed_and_symbol_only_candidates() {
        let mut db = fontdb::Database::new();
        let mut condensed = monospaced_ascii_face("Condensed Mono");
        condensed.stretch = fontdb::Stretch::Condensed;
        db.push_face_info(condensed);
        let mut symbol_only = fixture_face("Symbol Mono", 0x0915, false);
        symbol_only.monospaced = true;
        db.push_face_info(symbol_only);
        let mut color_mono = crate::tests::color_fixture_face("Color Mono", u16::from(b'A'));
        color_mono.monospaced = true;
        db.push_face_info(color_mono);
        db.push_face_info(monospaced_ascii_face("Real Mono"));

        // Fontconfig pointing to symbol-only, condensed, or color must fall
        // through.
        db.set_monospace_family("Symbol Mono");
        assert_eq!(
            resolved_monospace_family(&db, &["Condensed Mono", "Color Mono", "Real Mono"], false)
                .as_deref(),
            Some("Real Mono")
        );
        assert_eq!(
            resolved_monospace_family(&db, &["Condensed Mono", "Color Mono", "Symbol Mono"], true),
            None
        );
    }

    #[test]
    fn color_emoji_ranking_counts_only_standalone_color_glyphs() {
        // `mixed-cff-svg-test.otf` has an SVG glyph for U+2615 (gid 1) and a
        // monochrome CFF glyph for 'A' (gid 2). Remap its cmap so U+2600 maps
        // to the monochrome glyph (gid 2) while the font still has an SVG
        // table.
        let mut mixed_data =
            include_bytes!("../../resources/fonts/mixed-cff-svg-test.otf").to_vec();
        {
            use read_fonts::TableProvider;
            use read_fonts::tables::cmap::CmapSubtable;

            let font = read_fonts::FontRef::from_index(&mixed_data, 0).unwrap();
            let (_, _, CmapSubtable::Format4(cmap)) = font.cmap().unwrap().best_subtable().unwrap()
            else {
                panic!("expected format 4 cmap");
            };
            let offset =
                cmap.offset_data().as_bytes().as_ptr() as usize - mixed_data.as_ptr() as usize;
            // Entry 0 in the fixture maps 'A' (0x41) -> gid 2 (monochrome).
            // Remap entry 0 to U+2600 -> gid 2 (still monochrome).
            let start = cmap.start_code_byte_range().start;
            let end = cmap.end_code_byte_range().start;
            let delta = cmap.id_delta_byte_range().start;
            let cp = 0x2600_u16;
            mixed_data[offset + start..offset + start + 2].copy_from_slice(&cp.to_be_bytes());
            mixed_data[offset + end..offset + end + 2].copy_from_slice(&cp.to_be_bytes());
            mixed_data[offset + delta..offset + delta + 2]
                .copy_from_slice(&2_u16.wrapping_sub(cp).to_be_bytes());
        }
        let mixed_font = read_fonts::FontRef::from_index(&mixed_data, 0).unwrap();
        assert_eq!(color_emoji_sample_hits(&mixed_font), 0);

        let mut db = fontdb::Database::new();
        let mut mixed_face = fixture_face("Mixed Emoji", 0x2600, false);
        mixed_face.source = fontdb::Source::Binary(Arc::new(mixed_data));
        db.push_face_info(mixed_face);
        assert!(pick_color_emoji_face(&db, &HashSet::new(), &[], &[]).is_none());

        db.push_face_info(crate::tests::color_fixture_face("Real Emoji", 0x2600));
        let (_, name, _) = pick_color_emoji_face(&db, &HashSet::new(), &[], &[]).unwrap();
        assert_eq!(name, "Real Emoji");
    }

    #[test]
    fn color_emoji_discovery_short_circuits_and_falls_through_configured_preferred_families() {
        struct PanicOnRead;

        impl AsRef<[u8]> for PanicOnRead {
            fn as_ref(&self) -> &[u8] {
                panic!("font must not be opened during emoji discovery");
            }
        }

        let mut db = fontdb::Database::new();
        let mut unrelated = fixture_face("Unrelated Installed", u16::from(b'A'), false);
        unrelated.source = fontdb::Source::Binary(Arc::new(PanicOnRead));
        db.push_face_info(unrelated);

        // Minimal systems with no emoji fonts open zero unrelated files.
        assert!(
            pick_color_emoji_face(&db, &HashSet::new(), &[], &["noto color emoji", "twemoji"])
                .is_none()
        );

        // Matching the highest-priority preferred family stops without opening
        // lower-priority preferred families.
        let mut lower_preferred = fixture_face("Twemoji", 0x2600, false);
        lower_preferred.source = fontdb::Source::Binary(Arc::new(PanicOnRead));
        let lower_id = db.push_face_info(lower_preferred);
        let noto_id =
            db.push_face_info(crate::tests::color_fixture_face("Noto Color Emoji", 0x2600));
        let (id, name, _) =
            pick_color_emoji_face(&db, &HashSet::new(), &[], &["noto color emoji", "twemoji"])
                .unwrap();
        assert_eq!((id, name), (noto_id, "Noto Color Emoji"));

        // When the top preferred emoji font is already configured, discovery
        // tries the next preferred emoji font instead of discarding it, while
        // still never opening unrelated fonts.
        db.remove_face(lower_id);
        let twemoji_id = db.push_face_info(crate::tests::color_fixture_face("Twemoji", 0x2600));
        let loaded = HashSet::from([noto_id]);
        let (fallback_id, fallback_name, _) =
            pick_color_emoji_face(&db, &loaded, &[], &["noto color emoji", "twemoji"]).unwrap();
        assert_eq!((fallback_id, fallback_name), (twemoji_id, "Twemoji"));

        // When all installed emoji fonts are already loaded, discovery returns
        // None without opening unrelated fonts.
        let all_loaded = HashSet::from([noto_id, twemoji_id]);
        assert!(
            pick_color_emoji_face(&db, &all_loaded, &[], &["noto color emoji", "twemoji"])
                .is_none()
        );
    }

    #[test]
    fn default_monospace_nerd_font_still_competes_with_better_nerd_symbol_fallback() {
        let mut db = fontdb::Database::new();
        // Default system monospace is a Nerd Font that covers ASCII
        // (`'0'..'A'`) without dedicated Nerd Font icons.
        db.push_face_info(monospaced_ascii_face("Patched Nerd Font"));
        db.set_monospace_family("Patched Nerd Font");

        let mut symbols = fixture_face("Symbols Nerd Font Mono", 0xe0b0, false);
        symbols.monospaced = true;
        db.push_face_info(symbols);

        // Unconfigured default monospace does not suppress the dedicated
        // Symbols Nerd Font Mono fallback.
        let fonts = load_fonts_from_database(&db, None);
        assert_eq!(fonts.faces.len(), 2);
        assert_eq!(fonts.nerd_symbol, Some(FontId::Face(1)));

        // Explicitly configuring the patched Nerd Font still skips automatic
        // Nerd Symbol fallback.
        let configured = load_fonts_from_database(&db, Some("Patched Nerd Font"));
        assert_eq!(configured.faces.len(), 1);
        assert_eq!(configured.nerd_symbol, Some(FontId::Face(0)));

        // When only a styled variant (bold) of the default monospace Nerd Font
        // carries Nerd Font symbols, it remains eligible and reuses its
        // existing FontId without duplicating the face.
        let mut bold_db = fontdb::Database::new();
        bold_db.push_face_info(monospaced_ascii_face("Patched Nerd Font"));
        let mut bold_symbols = fixture_face("Patched Nerd Font", 0xe0b0, false);
        bold_symbols.weight = fontdb::Weight::BOLD;
        bold_db.push_face_info(bold_symbols);
        bold_db.set_monospace_family("Patched Nerd Font");
        let bold_fonts = load_fonts_from_database(&bold_db, None);
        assert_eq!(bold_fonts.faces.len(), 2);
        assert_eq!(bold_fonts.nerd_symbol, Some(FontId::Face(1)));
    }

    #[test]
    fn auto_color_emoji_is_preloaded_on_font_loader_before_shaping() {
        let path =
            std::env::temp_dir().join(format!("term41-preloaded-emoji-{}.ttf", std::process::id()));
        let mut emoji = crate::tests::color_fixture_face("Noto Color Emoji", 0x2600);
        let fontdb::Source::Binary(bytes) = emoji.source else {
            unreachable!();
        };
        std::fs::write(&path, bytes.as_ref().as_ref()).unwrap();
        emoji.source = fontdb::Source::File(path.clone());
        let mut db = fontdb::Database::new();
        db.push_face_info(emoji);

        let discovery = FontDiscovery {
            database: db,
            sets: Mutex::default(),
        };
        let prepared = discovery.prepare_fonts(None);
        // Remove the file before shaping to prove the shaping thread performs
        // zero disk I/O.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(prepared.auto_color_emoji, Some(FontId::Face(0)));
        assert!(prepared.faces[0].load_attempted());

        let pending = Arc::new(FontLoad::default());
        pending.publish(prepared);
        let mut fonts = FontSystem::with_fonts(None, 18.0, 1, None, Some(pending));
        assert!(fonts.sync_loaded_fonts());
        let shaped = fonts.shape_row(&[SmolStr::new("☀\u{fe0f}")], &[CellAttrs::empty()]);
        assert_eq!(shaped[0].font_id, FontId::Face(0));
    }

    #[test]
    fn auto_color_nerd_fallback_is_preloaded_while_configured_color_stays_lazy() {
        let nerd_path = std::env::temp_dir().join(format!(
            "term41-preloaded-nerd-color-{}.ttf",
            std::process::id()
        ));
        let mut nerd = crate::tests::color_fixture_face("Symbols Nerd Font Mono", 0xe0b0);
        let fontdb::Source::Binary(nerd_bytes) = nerd.source else {
            unreachable!();
        };
        std::fs::write(&nerd_path, nerd_bytes.as_ref().as_ref()).unwrap();
        nerd.source = fontdb::Source::File(nerd_path.clone());

        let mut db = fontdb::Database::new();
        db.push_face_info(crate::tests::color_fixture_face("Configured Color", 0x2615));
        db.push_face_info(nerd);

        let discovery = FontDiscovery {
            database: db,
            sets: Mutex::default(),
        };
        let prepared = discovery.prepare_fonts(Some("Configured Color"));
        std::fs::remove_file(&nerd_path).unwrap();

        assert!(!prepared.faces[0].load_attempted());
        assert_eq!(prepared.nerd_symbol, Some(FontId::Face(1)));
        assert!(prepared.faces[1].load_attempted());
    }

    #[test]
    fn auto_color_emoji_retries_next_candidate_when_top_candidate_fails_to_load() {
        let path =
            std::env::temp_dir().join(format!("term41-corrupt-emoji-{}.ttf", std::process::id()));
        // Simulate a font file replaced with corrupt bytes OR a valid
        // monochrome font after fontdb mapped the original color emoji font.
        for replacement in [b"corrupt".as_slice(), crate::FAIRFAX_HD] {
            std::fs::write(&path, replacement).unwrap();
            let mut stale = crate::tests::color_fixture_face("Noto Color Emoji", 0x2600);
            let fontdb::Source::Binary(valid_bytes) = stale.source else {
                unreachable!();
            };
            stale.source = fontdb::Source::SharedFile(path.clone(), valid_bytes);
            let mut db = fontdb::Database::new();
            db.push_face_info(stale);
            db.push_face_info(crate::tests::color_fixture_face("Twemoji", 0x231a));

            let fonts = load_fonts_from_database(&db, None);
            assert_eq!(fonts.auto_color_emoji, Some(FontId::Face(0)));
            let loaded = fonts.faces[0].load().unwrap();
            assert!(loaded.is_color);
            let font_ref = super::super::loaded_font_ref(&loaded).unwrap();
            assert_ne!(charmap_lookup(&font_ref, '\u{231a}'), 0);
            assert_eq!(charmap_lookup(&font_ref, '\u{2600}'), 0);
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn color_emoji_discovery_skips_oversized_files_that_cannot_be_snapshotted() {
        let path =
            std::env::temp_dir().join(format!("term41-oversized-emoji-{}.ttf", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(super::super::snapshot::MAX_FONT_BYTES + 1)
            .unwrap();
        drop(file);

        let mut db = fontdb::Database::new();
        let mut oversized = crate::tests::color_fixture_face("Noto Color Emoji", 0x2600);
        oversized.source = fontdb::Source::File(path.clone());
        db.push_face_info(oversized);
        let twemoji_id = db.push_face_info(crate::tests::color_fixture_face("Twemoji", 0x2600));

        let picked =
            pick_color_emoji_face(&db, &HashSet::new(), &[], &["noto color emoji", "twemoji"]);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(picked, Some((twemoji_id, "Twemoji", 1)));
    }
}
