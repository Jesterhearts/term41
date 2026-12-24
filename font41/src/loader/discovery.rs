use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::thread;
use std::time::Duration;
use std::time::Instant;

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

const DATABASE_MAX_AGE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct DatabaseCache {
    cached: Option<(Instant, Arc<FontDiscovery>)>,
    refresh: Option<Arc<OnceLock<Arc<FontDiscovery>>>>,
}

static DATABASE: Mutex<DatabaseCache> = Mutex::new(DatabaseCache {
    cached: None,
    refresh: None,
});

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
