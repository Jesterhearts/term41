#[cfg(feature = "system-fonts")]
use std::collections::HashMap;
#[cfg(feature = "system-fonts")]
use std::io::Read;
#[cfg(feature = "system-fonts")]
use std::path::PathBuf;
#[cfg(feature = "system-fonts")]
use std::sync::Arc;
#[cfg(feature = "system-fonts")]
use std::sync::LazyLock;
#[cfg(feature = "system-fonts")]
use std::sync::Weak;

#[cfg(feature = "system-fonts")]
use arc_swap::ArcSwap;
#[cfg(feature = "system-fonts")]
use log::warn;

use super::SharedFontData;

// Allow large multilingual and color emoji collections (such as Apple Color
// Emoji) while bounding each owned snapshot.
#[cfg(feature = "system-fonts")]
pub(super) const MAX_FONT_BYTES: u64 = 256 * 1024 * 1024;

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
            "expected a regular font file of at most 256 MiB",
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
pub(super) fn source_within_snapshot_limit(source: &fontdb::Source) -> bool {
    match source {
        fontdb::Source::Binary(_) => true,
        fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_FONT_BYTES),
    }
}

#[cfg(feature = "system-fonts")]
pub(super) fn shared_font_data_from_source(source: &fontdb::Source) -> Option<SharedFontData> {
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

#[cfg(not(feature = "system-fonts"))]
pub(super) fn shared_font_data_from_source(source: &fontdb::Source) -> Option<SharedFontData> {
    match source {
        fontdb::Source::Binary(data) => Some(data.clone()),
        _ => None,
    }
}

#[cfg(all(test, feature = "system-fonts"))]
mod tests {
    use super::super::LazyFontFace;
    use super::super::font_bytes;
    use super::super::loaded_font_ref;
    use super::*;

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
        let face = LazyFontFace::new(fontdb::Source::File(path.clone()), 0, false, false, false);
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
        let face = LazyFontFace::new(fontdb::Source::File(path.clone()), 0, false, false, false);
        let loaded = face.load().unwrap();
        std::fs::write(&path, []).unwrap();
        assert_eq!(font_bytes(&loaded.data), crate::FAIRFAX_HD);
        assert!(loaded_font_ref(&loaded).is_ok());
        std::fs::remove_file(&path).unwrap();
        assert!(Arc::ptr_eq(&loaded, &face.load().unwrap()));
        assert_eq!(font_bytes(&loaded.data), crate::FAIRFAX_HD);
    }
}
