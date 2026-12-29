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
use super::fallback::SystemFace;
use super::fallback::SystemFonts;
use super::snapshot::shared_font_data_from_source;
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
    database: Arc<fontdb::Database>,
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

pub(crate) fn load_fonts_from_database(
    db: Arc<fontdb::Database>,
    fonts_config: Option<&str>,
) -> FontSet {
    let mut fonts: Vec<Arc<LazyFontFace>> = Vec::new();
    let mut family_variants: Vec<FamilyVariants> = Vec::new();
    let mut loaded_face_ids: HashSet<fontdb::ID> = HashSet::new();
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

            let Some(regular) = load_family_variant(
                &db,
                &mut snapshots,
                &mut fonts,
                &mut loaded_face_ids,
                &family,
                fontdb::Weight::NORMAL,
                fontdb::Style::Normal,
                VariantStyle {
                    is_bold: false,
                    is_italic: false,
                },
            ) else {
                warn!("font not found: {family_name}");
                continue;
            };
            let bold = load_family_variant(
                &db,
                &mut snapshots,
                &mut fonts,
                &mut loaded_face_ids,
                &family,
                fontdb::Weight::BOLD,
                fontdb::Style::Normal,
                VariantStyle {
                    is_bold: true,
                    is_italic: false,
                },
            );
            let italic = load_family_variant(
                &db,
                &mut snapshots,
                &mut fonts,
                &mut loaded_face_ids,
                &family,
                fontdb::Weight::NORMAL,
                fontdb::Style::Italic,
                VariantStyle {
                    is_bold: false,
                    is_italic: true,
                },
            );
            let bold_italic = load_family_variant(
                &db,
                &mut snapshots,
                &mut fonts,
                &mut loaded_face_ids,
                &family,
                fontdb::Weight::BOLD,
                fontdb::Style::Italic,
                VariantStyle {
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

    append_nerd_symbol_fallback(&db, &mut snapshots, &mut fonts, &mut loaded_face_ids);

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
            Some(SystemFace::new(id, font))
        })
        .collect();
    FontSet {
        id: FontSetId::default(),
        faces: fonts,
        families: family_variants,
        system: SystemFonts::new(db, system_faces),
    }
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
            database: Arc::new(scan()),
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
fn load_family_variant<'a>(
    db: &'a fontdb::Database,
    snapshots: &mut FontSnapshots<'a>,
    fonts: &mut Vec<Arc<LazyFontFace>>,
    loaded_face_ids: &mut HashSet<fontdb::ID>,
    family: &fontdb::Family<'_>,
    weight: fontdb::Weight,
    style: fontdb::Style,
    variant_style: VariantStyle,
) -> Option<FontId> {
    let (id, font_face) = if let fontdb::Family::Name(name) = family {
        pick_named_family_face(db, snapshots, name, weight, style, variant_style)?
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
        let color = db.with_face_data(id, color_table_score).unwrap_or_default() > 0;
        (id, configured_face(face, snapshots, color, variant_style)?)
    };
    let index = u32::try_from(fonts.len()).ok()?;
    fonts.push(font_face);
    loaded_face_ids.insert(id);
    Some(FontId::Face(index))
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
        nerd_symbol_family_priority(face).is_some(),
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
    loaded_face_ids: &mut HashSet<fontdb::ID>,
) {
    if fonts.iter().any(|font| font.is_nerd_symbol_hint) {
        return;
    }
    let Some((id, family_name, is_color_hint)) = pick_nerd_symbol_face(db, loaded_face_ids) else {
        return;
    };

    let Some(font) = db.face(id).and_then(|face| {
        configured_face(
            face,
            snapshots,
            is_color_hint,
            VariantStyle {
                is_bold: false,
                is_italic: false,
            },
        )
    }) else {
        return;
    };
    fonts.push(font);
    loaded_face_ids.insert(id);
    info!("loaded Nerd Font symbol fallback: {family_name}");
}

fn pick_nerd_symbol_face<'a>(
    db: &'a fontdb::Database,
    loaded_face_ids: &HashSet<fontdb::ID>,
) -> Option<(fontdb::ID, &'a str, bool)> {
    let mut candidates: Vec<_> = db
        .faces()
        .filter(|face| !loaded_face_ids.contains(&face.id))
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

fn pick_named_family_face<'a>(
    db: &'a fontdb::Database,
    snapshots: &mut FontSnapshots<'a>,
    name: &str,
    weight: fontdb::Weight,
    style: fontdb::Style,
    variant_style: VariantStyle,
) -> Option<(fontdb::ID, Arc<LazyFontFace>)> {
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
    // scores. Color faces stay lazy even when another face shares the name.
    let has_alternative = candidates.len() > 1;
    candidates.sort_by_key(|(_, score)| *score);
    candidates.into_iter().rev().find_map(|(face, score)| {
        let font = configured_face(face, snapshots, score > 0, variant_style)?;
        if has_alternative && !font.is_color_hint {
            font.load()?;
        }
        Some((face.id, font))
    })
}

fn lazy_font_face(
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
        let config = "Primary, Explicit";
        let mut initial = fontdb::Database::new();
        initial.push_face_info(fixture_face("Primary", 'A' as u16, false));
        initial.push_face_info(fixture_face("Explicit", 0x0915, false));
        initial.push_face_info(fixture_face("Fallback", 0x0916, false));
        let mut installed = initial.clone();
        installed.push_face_info(fixture_face("Installed", 0x0917, false));
        installed.push_face_info(fixture_face("Other", 0x0915, false));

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
            ["क", "ख", "ग"].map(|text| {
                fonts.shape_settled(&[SmolStr::new(text)], &[CellAttrs::empty()])[0].font_id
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
        assert_eq!(
            indices(&mut first),
            [FontId::Face(1), FontId::System(0), FontId::Missing]
        );
        let settled_revision = first.discovery.fallback_revision;
        assert!(settled_revision > 0);

        // Subsequent launch: Ready hit is synchronous, shares the FontSet, and
        // inherits already-settled system fallback faces without rescanning.
        let (mut second, work) = launch_from_plan(plan_font_load(&cache, Some(config), false));
        assert!(work.is_none());
        assert!(second.has_loaded_fonts());
        assert!(!second.font_discovery_pending());
        assert!(Arc::ptr_eq(&first.snapshot.fonts, &second.snapshot.fonts));
        assert_eq!(second.discovery.fallback_revision, settled_revision);
        assert_eq!(
            second.shape_row(&[SmolStr::new("ख")], &[CellAttrs::empty()])[0].font_id,
            FontId::System(0)
        );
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
            [FontId::Face(1), FontId::System(0), FontId::System(1)]
        );
        assert_eq!(
            (
                during_rescan.display.cell_width,
                during_rescan.display.cell_height
            ),
            metrics
        );
        assert!(!during_rescan.sync_loaded_fonts());
        assert_eq!(
            indices(&mut first),
            [FontId::Face(1), FontId::System(0), FontId::Missing]
        );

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
            [FontId::Face(1), FontId::System(0), FontId::System(1)]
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
            name,
            fontdb::Weight::NORMAL,
            fontdb::Style::Normal,
            VariantStyle {
                is_bold: false,
                is_italic: false,
            },
        )
        .unwrap();
        assert_eq!(id, later_color);
        assert!(face.is_color());
        assert!(!face.load_attempted());
        assert!(!face.is_nerd_symbol_hint);
    }

    #[test]
    fn named_family_uses_truetype_next_to_unsupported_cff_in_either_order() {
        let name = "Duplicate Font";
        let truetype = fixture_face(name, u16::from(b'A'), false);
        let cff = cff_without_color(name);
        for faces in [[truetype.clone(), cff.clone()], [cff, truetype]] {
            let mut db = fontdb::Database::new();
            for face in faces {
                db.push_face_info(face);
            }

            let fonts = load_fonts_from_database(Arc::new(db), Some(name));
            let regular = fonts.face(fonts.families[0].regular).unwrap();
            assert!(regular.load().unwrap().has_truetype_outlines);
        }
    }

    #[test]
    fn named_family_can_fall_back_when_all_duplicates_are_unsupported() {
        let mut db = fontdb::Database::new();
        db.push_face_info(cff_without_color("Duplicate Font"));
        db.push_face_info(cff_without_color("Duplicate Font"));
        db.push_face_info(fixture_face("Fallback", u16::from(b'B'), false));

        let fonts = load_fonts_from_database(Arc::new(db), Some("Duplicate Font, Fallback"));
        assert_eq!(fonts.families.len(), 1);
        let regular = fonts.families[0].regular;
        let loaded = fonts.face(regular).unwrap().load().unwrap();
        assert_ne!(
            charmap_lookup(&super::super::loaded_font_ref(&loaded).unwrap(), 'B'),
            0
        );
    }
}
