use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
#[cfg(all(test, feature = "system-fonts"))]
use std::time::Duration;

use log::warn;
#[cfg(feature = "system-fonts")]
use read_fonts::FontRef;
#[cfg(feature = "system-fonts")]
use read_fonts::TableProvider;
use read_fonts::collections::IntSet;
#[cfg(feature = "system-fonts")]
use read_fonts::tables::cmap::CmapIterLimits;

use super::LazyFontFace;
use super::LoadedFont;
#[cfg(feature = "system-fonts")]
use crate::color_tables::color_tables;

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
    pub(super) font: Arc<LazyFontFace>,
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
    pub(super) fn new(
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
    #[cfg(feature = "system-fonts")]
    pub(super) fn new(
        id: fontdb::ID,
        font: Arc<LazyFontFace>,
    ) -> Self {
        Self {
            id,
            font,
            coverage: OnceLock::new(),
            requested: AtomicBool::new(false),
            published: OnceLock::new(),
        }
    }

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
