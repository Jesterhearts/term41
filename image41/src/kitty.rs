//! Kitty graphics protocol parser and image decoder.
//!
//! Handles APC payloads of the form `G key=val,...;base64_payload`. Parses the
//! control keys, decodes the payload (base64 -> optional zlib inflate -> raw
//! pixels or encoded images), and produces a [`DecodedImage`] ready for the
//! atlas.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::RwLock;

use crate::DecodedImage;

mod animation;
pub use animation::KittyAnimationError;
pub use animation::KittyFrameIdentity;
pub use animation::KittyPresentation;
use animation::StoredImage;

// ---------------------------------------------------------------------------
// Parsed command
// ---------------------------------------------------------------------------

/// All key=value fields from a single kitty graphics APC escape.
///
/// Animation actions reuse the layout keys: `s/v` are state/loops for `a=a`,
/// `r/c` are frame numbers, `z` is the frame gap, and `X/Y/C` select
/// composition coordinates, background color, or overwrite mode as defined by
/// the action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyCommand {
    /// Whether the control block contains metadata beyond action and
    /// continuation.
    pub has_command_header: bool,
    /// Whether the action was explicit in the control block.
    pub has_explicit_action: bool,
    /// `a` - action (default `t`).
    pub action: u8,
    /// `e` - action whose supported options a feature query asks about.
    pub feature_query: Option<u8>,
    /// `f` - pixel format: 24 (RGB), 32 (RGBA, default), 100 (PNG by spec;
    /// term41 also accepts JPEG bytes as a compatibility extension).
    pub format: u32,
    /// `t` - transmission medium: `d` direct, `f` file, `t` temp file.
    /// The kitty protocol also defines `s` for shared memory; term41 parses
    /// the value but intentionally rejects it in the terminal layer.
    pub transmission: u8,
    /// `o` - compression: 0 none, `z` zlib.
    pub compression: u8,
    /// `i` - image id (1-4294967295, 0 = unset).
    pub image_id: u32,
    /// `I` - image number (client-assigned, terminal maps to an id).
    pub image_number: u32,
    /// `p` - placement id.
    pub placement_id: u32,
    /// `s` - source image width in pixels (required for raw formats).
    pub width: u32,
    /// `v` - source image height in pixels (required for raw formats).
    pub height: u32,
    /// `S` - bytes to read from file payloads (0 = to end).
    pub data_size: u32,
    /// `O` - byte offset to read from file payloads.
    pub data_offset: u32,
    /// `x` - left edge of the source rectangle (pixels).
    pub src_x: u32,
    /// `y` - top edge of the source rectangle (pixels).
    pub src_y: u32,
    /// `w` - width of the source rectangle (0 = full width).
    pub src_w: u32,
    /// `h` - height of the source rectangle (0 = full height).
    pub src_h: u32,
    /// `c` - display columns (0 = auto).
    pub columns: u32,
    /// `r` - display rows (0 = auto).
    pub rows: u32,
    /// `X` - pixel offset within the cell (horizontal).
    pub cell_x_offset: u32,
    /// `Y` - pixel offset within the cell (vertical).
    pub cell_y_offset: u32,
    /// `z` - z-index for stacking order.
    pub z_index: i32,
    /// `m` - more data: 1 = more chunks follow, 0 = final chunk.
    pub more: u8,
    /// `q` - suppress responses: 0 = normal, 1 = suppress OK, 2 = suppress all.
    pub quiet: u8,
    /// `C` - cursor movement: 0 = move cursor, 1 = don't move.
    pub no_move_cursor: bool,
    /// `U` - create a virtual placement for Unicode placeholders.
    pub virtual_placement: bool,
    /// `P` - parent image id for relative placement.
    pub parent_image_id: u32,
    /// `Q` - parent placement id for relative placement.
    pub parent_placement_id: u32,
    /// `H` - horizontal cell offset from the parent placement.
    pub relative_col_offset: i32,
    /// `V` - vertical cell offset from the parent placement.
    pub relative_row_offset: i32,
    /// `d` - delete specifier character.
    pub delete: u8,
    /// Raw base64 payload (not yet decoded).
    pub payload: Vec<u8>,
}

impl Default for KittyCommand {
    fn default() -> Self {
        Self {
            has_command_header: false,
            has_explicit_action: false,
            action: b't',
            feature_query: None,
            format: 32,
            transmission: b'd',
            compression: 0,
            image_id: 0,
            image_number: 0,
            placement_id: 0,
            width: 0,
            height: 0,
            data_size: 0,
            data_offset: 0,
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            columns: 0,
            rows: 0,
            cell_x_offset: 0,
            cell_y_offset: 0,
            z_index: 0,
            more: 0,
            quiet: 0,
            no_move_cursor: false,
            virtual_placement: false,
            parent_image_id: 0,
            parent_placement_id: 0,
            relative_col_offset: 0,
            relative_row_offset: 0,
            delete: 0,
            payload: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parse an APC payload into a `KittyCommand`.
///
/// Expected format: `G<key>=<val>,<key>=<val>,...;<base64 payload>`
/// The leading `G` must already have been verified by the caller.
pub fn parse_command(payload: &[u8]) -> KittyCommand {
    let mut cmd = KittyCommand::default();

    // Find semicolon separating control data from base64 payload.
    let (control, data) = match payload.iter().position(|&b| b == b';') {
        Some(pos) => (&payload[..pos], &payload[pos + 1..]),
        None => (payload, &[] as &[u8]),
    };

    cmd.payload = data.to_vec();

    // Parse comma-separated key=value pairs.
    for kv in control.split(|&b| b == b',') {
        if let Some(eq) = kv.iter().position(|&b| b == b'=') {
            let key = &kv[..eq];
            let val = &kv[eq + 1..];
            if key.len() == 1 {
                cmd.has_command_header |= !matches!(key[0], b'a' | b'm' | b'q');
                cmd.has_explicit_action |= key[0] == b'a';
                apply_key(&mut cmd, key[0], val);
            }
        }
    }

    cmd
}

fn parse_u32(val: &[u8]) -> u32 {
    let mut n: u32 = 0;
    for &b in val {
        if b.is_ascii_digit() {
            n = n.saturating_mul(10).saturating_add((b - b'0') as u32);
        } else {
            break;
        }
    }
    n
}

fn parse_i32(val: &[u8]) -> i32 {
    if val.first() == Some(&b'-') {
        -(i64::from(parse_u32(&val[1..])).min(1_i64 << 31)) as i32
    } else {
        parse_u32(val).min(i32::MAX as u32) as i32
    }
}

fn apply_key(
    cmd: &mut KittyCommand,
    key: u8,
    val: &[u8],
) {
    match key {
        b'a' => {
            if let Some(&v) = val.first() {
                cmd.action = v;
            }
        }
        b'e' => cmd.feature_query = val.first().copied(),
        b'f' => cmd.format = parse_u32(val),
        b't' => {
            if let Some(&v) = val.first() {
                cmd.transmission = v;
            }
        }
        b'o' => {
            if let Some(&v) = val.first() {
                cmd.compression = v;
            }
        }
        b'i' => cmd.image_id = parse_u32(val),
        b'I' => cmd.image_number = parse_u32(val),
        b'p' => cmd.placement_id = parse_u32(val),
        b's' => cmd.width = parse_u32(val),
        b'v' => cmd.height = parse_u32(val),
        b'S' => cmd.data_size = parse_u32(val),
        b'O' => cmd.data_offset = parse_u32(val),
        b'x' => cmd.src_x = parse_u32(val),
        b'y' => cmd.src_y = parse_u32(val),
        b'w' => cmd.src_w = parse_u32(val),
        b'h' => cmd.src_h = parse_u32(val),
        b'c' => cmd.columns = parse_u32(val),
        b'r' => cmd.rows = parse_u32(val),
        b'X' => cmd.cell_x_offset = parse_u32(val),
        b'Y' => cmd.cell_y_offset = parse_u32(val),
        b'z' => cmd.z_index = parse_i32(val),
        b'm' => cmd.more = parse_u32(val) as u8,
        b'q' => cmd.quiet = parse_u32(val) as u8,
        b'C' => cmd.no_move_cursor = parse_u32(val) == 1,
        b'U' => cmd.virtual_placement = parse_u32(val) == 1,
        b'P' => cmd.parent_image_id = parse_u32(val),
        b'Q' => cmd.parent_placement_id = parse_u32(val),
        b'H' => cmd.relative_col_offset = parse_i32(val),
        b'V' => cmd.relative_row_offset = parse_i32(val),
        b'd' => {
            if let Some(&v) = val.first() {
                cmd.delete = v;
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Payload decoding
// ---------------------------------------------------------------------------

/// Decode a base64 payload, optionally decompress, then interpret as pixels.
///
/// Returns `None` on any decoding failure (bad base64, corrupt PNG, wrong
/// dimensions, etc.).
pub fn decode_payload(
    cmd: &KittyCommand,
    raw_b64: &[u8],
) -> Option<DecodedImage> {
    decode_payload_bounded(cmd, raw_b64, usize::MAX)
}

/// Decode with a bound on inflated data and decoded RGBA bytes.
pub fn decode_payload_bounded(
    cmd: &KittyCommand,
    raw_b64: &[u8],
    max_bytes: usize,
) -> Option<DecodedImage> {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;

    let decoded = engine.decode(raw_b64).ok()?;

    decode_data(cmd, decoded, max_bytes, max_bytes)
}

/// Bound the encoded payload, inflated file data, and retained pixels
/// independently.
pub fn decode_payload_with_limits(
    cmd: &KittyCommand,
    raw_b64: &[u8],
    payload_limit: usize,
    decoded_limit: usize,
) -> Option<DecodedImage> {
    use base64::Engine;
    if raw_b64.len() > payload_limit {
        return None;
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(raw_b64)
        .ok()?;
    decode_data(cmd, data, payload_limit, decoded_limit)
}

pub fn file_payload_path(raw_b64: &[u8]) -> Option<PathBuf> {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;

    // A file request needs only a path, not the full inline payload budget.
    if raw_b64.len() > 4 * 4096usize.div_ceil(3) {
        return None;
    }
    let path_bytes = engine.decode(raw_b64).ok()?;
    let path_str = std::str::from_utf8(&path_bytes).ok()?;
    Some(PathBuf::from(path_str))
}

/// Resolve the path that will be used and shown in the approval dialog.
pub fn resolve_file_payload_path(
    path: &Path,
    delete: bool,
) -> Option<PathBuf> {
    // The temporary-file protocol requires unlinking the opened file. Unix
    // cannot unlink a name conditionally on it still naming that file.
    (!delete && path.is_absolute()).then(|| path.to_owned())
}

pub fn decode_file_payload_from_path(
    cmd: &KittyCommand,
    path: &Path,
    delete: bool,
    max_bytes: usize,
) -> Option<DecodedImage> {
    decode_file_payload_with_limits(cmd, path, delete, max_bytes, max_bytes)
}

pub fn decode_file_payload_with_limits(
    cmd: &KittyCommand,
    path: &Path,
    delete: bool,
    payload_limit: usize,
    decoded_limit: usize,
) -> Option<DecodedImage> {
    let path = resolve_file_payload_path(path, delete || cmd.transmission == b't')?;
    let file_limit = if cmd.format == 100 || cmd.compression == b'z' {
        payload_limit
    } else {
        payload_limit.min(decoded_limit)
    };
    let file_data = read_file_payload(&path, cmd, file_limit)?;

    decode_data(cmd, file_data, payload_limit, decoded_limit)
}

#[cfg(unix)]
fn read_file_payload(
    path: &Path,
    cmd: &KittyCommand,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    use rustix::fs::OFlags;
    use rustix::fs::{
        self,
    };

    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    let file = open_regular_kitty_file(fs::CWD, path, flags)?;
    read_ranged_file(File::from(file), cmd, max_bytes)
}

#[cfg(target_os = "linux")]
fn open_regular_kitty_file(
    parent: impl rustix::fd::AsFd,
    path: &Path,
    flags: rustix::fs::OFlags,
) -> Option<rustix::fd::OwnedFd> {
    use rustix::fd::AsRawFd;
    use rustix::fs::FileType;
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::{
        self,
    };

    // O_PATH inspects the inode without opening a potentially special file
    // for I/O. Reopen that same inode, even if the path changes in between.
    let flags_for_path = OFlags::PATH | OFlags::CLOEXEC | (flags & OFlags::NOFOLLOW);
    let metadata = fs::openat(parent, path, flags_for_path, Mode::empty()).ok()?;
    let stat = fs::fstat(&metadata).ok()?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return None;
    }
    fs::open(
        format!("/proc/self/fd/{}", metadata.as_raw_fd()),
        flags - OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn open_regular_kitty_file(
    parent: impl rustix::fd::AsFd,
    path: &Path,
    flags: rustix::fs::OFlags,
) -> Option<rustix::fd::OwnedFd> {
    use rustix::fs::AtFlags;
    use rustix::fs::FileType;
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::{
        self,
    };

    let stat_flags = if flags.contains(OFlags::NOFOLLOW) {
        AtFlags::SYMLINK_NOFOLLOW
    } else {
        AtFlags::empty()
    };
    let before = fs::statat(&parent, path, stat_flags).ok()?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile {
        return None;
    }
    let file = fs::openat(parent, path, flags, Mode::empty()).ok()?;
    let after = fs::fstat(&file).ok()?;
    (before.st_dev == after.st_dev && before.st_ino == after.st_ino).then_some(file)
}

#[cfg(not(unix))]
fn read_file_payload(
    path: &Path,
    cmd: &KittyCommand,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    read_ranged_file(File::open(path).ok()?, cmd, max_bytes)
}

pub const TEMPORARY_FILE_TRANSMISSION_SUPPORTED: bool = false;

fn decode_data(
    cmd: &KittyCommand,
    data: Vec<u8>,
    payload_limit: usize,
    decoded_limit: usize,
) -> Option<DecodedImage> {
    if !matches!(cmd.compression, 0 | b'z') {
        return None;
    }
    let data_limit = if cmd.format == 100 {
        payload_limit
    } else {
        if rgba_bytes(cmd.width, cmd.height)? > decoded_limit {
            return None;
        }
        decoded_limit
    };
    let pixels = if cmd.compression == b'z' {
        let mut inflated = Vec::new();
        flate2::read::ZlibDecoder::new(&data[..])
            .take((data_limit as u64).saturating_add(1))
            .read_to_end(&mut inflated)
            .ok()?;
        inflated
    } else {
        data
    };

    if pixels.len() > data_limit && (cmd.format != 100 || cmd.compression == b'z') {
        return None;
    }

    match cmd.format {
        100 => crate::decode_png_or_jpeg_bounded(&pixels, decoded_limit),
        24 => decode_rgb(&pixels, cmd.width, cmd.height),
        32 => decode_rgba(&pixels, cmd.width, cmd.height),
        _ => None,
    }
}

fn read_ranged_file(
    mut file: File,
    cmd: &KittyCommand,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }

    let data_len = metadata.len();
    let start = cmd.data_offset as u64;
    if start > data_len {
        return None;
    }

    let requested_len = if cmd.data_size == 0 {
        data_len - start
    } else {
        u64::from(cmd.data_size).min(data_len - start)
    };
    if requested_len > max_bytes as u64 {
        return None;
    }

    file.seek(SeekFrom::Start(start)).ok()?;
    let mut data = Vec::with_capacity(requested_len as usize);
    file.take(requested_len).read_to_end(&mut data).ok()?;
    Some(data)
}

fn decode_rgb(
    data: &[u8],
    width: u32,
    height: u32,
) -> Option<DecodedImage> {
    let rgba_size = rgba_bytes(width, height)?;
    let expected = rgba_size / 4 * 3;
    if width == 0 || height == 0 || data.len() < expected {
        return None;
    }

    let mut rgba = Vec::with_capacity(rgba_size);
    for chunk in data[..expected].as_chunks::<3>().0 {
        rgba.extend_from_slice(chunk);
        rgba.push(255);
    }

    Some(DecodedImage::single_frame(width, height, rgba))
}

fn decode_rgba(
    data: &[u8],
    width: u32,
    height: u32,
) -> Option<DecodedImage> {
    let expected = rgba_bytes(width, height)?;
    if width == 0 || height == 0 || data.len() < expected {
        return None;
    }

    Some(DecodedImage::single_frame(
        width,
        height,
        data[..expected].to_vec(),
    ))
}

pub(crate) fn rgba_bytes(
    width: u32,
    height: u32,
) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
}

/// Apply source-rectangle cropping to a decoded image.
pub fn crop_source_rect(
    image: DecodedImage,
    cmd: &KittyCommand,
) -> DecodedImage {
    let [src_x, src_y, src_w, src_h] =
        source_rect(&image, [cmd.src_x, cmd.src_y, cmd.src_w, cmd.src_h]);
    if src_x == 0 && src_y == 0 && src_w == image.width && src_h == image.height {
        return image;
    }

    // Kitty presentation snapshots contain only the selected animation frame.
    let src_pixels = &image.frames[0].pixels;
    let mut pixels = Vec::with_capacity(src_w as usize * src_h as usize * 4);
    for row in src_y..src_y + src_h {
        let start = (row as usize * image.width as usize + src_x as usize) * 4;
        let end = start + src_w as usize * 4;
        pixels.extend_from_slice(&src_pixels[start..end]);
    }

    DecodedImage::single_frame(src_w, src_h, pixels)
}

/// Intersect a Kitty source rectangle with the image dimensions.
pub fn source_rect(
    image: &DecodedImage,
    [x, y, width, height]: [u32; 4],
) -> [u32; 4] {
    let x = x.min(image.width);
    let y = y.min(image.height);
    let remaining_width = image.width - x;
    let remaining_height = image.height - y;
    [
        x,
        y,
        if width == 0 {
            remaining_width
        } else {
            width.min(remaining_width)
        },
        if height == 0 {
            remaining_height
        } else {
            height.min(remaining_height)
        },
    ]
}

// ---------------------------------------------------------------------------
// Kitty image store
// ---------------------------------------------------------------------------

/// Stores transmitted images that have not yet been placed (or that can be
/// placed multiple times via `a=p`).
#[derive(Debug)]
pub struct KittyImageStore {
    /// Images keyed by their kitty image id.
    images: HashMap<u32, StoredImage>,
    /// Identity of each image transmission. Frame mutations preserve identity;
    /// replacing the root invalidates placements bound to its previous
    /// identity.
    placements: KittyPlacementLookup,
    next_generation: u64,
    next_virtual_generation: u64,
    /// Maps client-assigned image numbers to terminal-assigned image ids.
    numbered_images: HashMap<u32, Vec<u32>>,
    /// Next auto-assigned image id (when client sends `I=` without `i=`).
    next_id: u32,
    /// Decoded image bytes currently retained in `images`.
    used_bytes: usize,
}

#[derive(Debug, Default)]
pub struct KittyPlacementIndex {
    image_generations: HashMap<u32, u64>,
    virtual_placements: BTreeMap<(u32, u32), KittyVirtualPlacement>,
    virtual_revision: u64,
}

#[derive(Debug, Default, Clone)]
pub struct KittyPlacementLookup(Arc<RwLock<KittyPlacementIndex>>);

impl KittyPlacementLookup {
    pub fn read(&self) -> parking_lot::RwLockReadGuard<'_, KittyPlacementIndex> {
        self.0.read()
    }
}

impl KittyPlacementIndex {
    pub fn image_generation(
        &self,
        id: u32,
    ) -> u64 {
        self.image_generations.get(&id).copied().unwrap_or(0)
    }

    pub fn virtual_revision(&self) -> u64 {
        self.virtual_revision
    }

    pub fn has_virtual_placements(&self) -> bool {
        !self.virtual_placements.is_empty()
    }

    pub fn virtual_placement(
        &self,
        image_id: u32,
        placement_id: u32,
    ) -> Option<&KittyVirtualPlacement> {
        if placement_id != 0 {
            return self.virtual_placements.get(&(image_id, placement_id));
        }
        self.virtual_placements
            .range((image_id, 0)..=(image_id, u32::MAX))
            .next()
            .map(|(_, placement)| placement)
    }

    fn remove_virtual_placements(
        &mut self,
        image_id: u32,
        placement_id: Option<u32>,
    ) {
        let before = self.virtual_placements.len();
        if let Some(placement_id) = placement_id {
            self.virtual_placements.remove(&(image_id, placement_id));
        } else {
            self.virtual_placements.retain(|&(id, _), _| id != image_id);
        }
        if self.virtual_placements.len() != before {
            self.mark_virtual_placements_changed();
        }
    }

    fn remove_virtual_placements_range(
        &mut self,
        lo: u32,
        hi: u32,
    ) {
        let before = self.virtual_placements.len();
        self.virtual_placements
            .retain(|&(id, _), _| id < lo || id > hi);
        if self.virtual_placements.len() != before {
            self.mark_virtual_placements_changed();
        }
    }

    fn mark_virtual_placements_changed(&mut self) {
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.virtual_revision = NEXT.fetch_add(1, Ordering::Relaxed);
    }
}

const MAX_STORED_IMAGES: usize = 8192;
const MAX_VIRTUAL_PLACEMENTS: usize = 8192;

/// Metadata for a kitty virtual placement (`U=1`). The placement has no fixed
/// screen location; text cells containing `U+10EEEE` decide where it appears.
#[derive(Debug, Clone)]
pub struct KittyVirtualPlacement {
    pub image_id: u32,
    pub placement_id: u32,
    pub columns: u32,
    pub rows: u32,
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub cell_x_offset: u32,
    pub cell_y_offset: u32,
    pub z_index: i32,
    /// Stable across edits to this placement, until it is deleted.
    pub identity: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyStoreError {
    StorageLimitExceeded,
    InvalidImage,
}

impl Default for KittyImageStore {
    fn default() -> Self {
        Self::new()
    }
}

impl KittyImageStore {
    /// Create an empty image store with ids auto-assigned from 1 upward.
    pub fn new() -> Self {
        Self {
            images: HashMap::new(),
            placements: Default::default(),
            next_generation: 1,
            next_virtual_generation: 1,
            numbered_images: HashMap::new(),
            next_id: 1,
            used_bytes: 0,
        }
    }

    /// Resolve an existing image id from `i=` / `I=` keys.
    pub fn resolve_existing_id(
        &self,
        cmd: &KittyCommand,
    ) -> Option<u32> {
        if cmd.image_id != 0 || cmd.image_number == 0 {
            return Some(cmd.image_id);
        }
        self.numbered_images.get(&cmd.image_number)?.last().copied()
    }

    /// Resolve or assign the id for a new image transmission.
    pub fn resolve_transmission_id(
        &mut self,
        cmd: &KittyCommand,
    ) -> u32 {
        if cmd.image_id != 0 {
            return cmd.image_id;
        }
        if cmd.image_number == 0 {
            return 0;
        }
        loop {
            let candidate = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if !self.images.contains_key(&candidate) {
                break candidate;
            }
        }
    }

    /// Publish a numbered transmission only after its image has been stored.
    pub fn publish_transmission_number(
        &mut self,
        cmd: &KittyCommand,
        id: u32,
    ) {
        if cmd.image_number == 0 || cmd.image_id != 0 || !self.images.contains_key(&id) {
            return;
        }
        self.remove_numbered_ids(|candidate| candidate == id);
        self.numbered_images
            .entry(cmd.image_number)
            .or_default()
            .push(id);
    }

    /// Store or replace a single-frame RGBA image under `id`.
    /// Replacement resets animation state and invalidates the previous image
    /// identity.
    pub fn store(
        &mut self,
        id: u32,
        image: DecodedImage,
        max_storage_bytes: usize,
    ) -> Result<(), KittyStoreError> {
        if !animation::valid_image(&image) {
            return Err(KittyStoreError::InvalidImage);
        }
        if !self.can_store(id, &image, max_storage_bytes) {
            return Err(KittyStoreError::StorageLimitExceeded);
        }
        self.used_bytes = self.projected_storage_bytes(id, &image);
        self.images
            .insert(id, StoredImage::new(image, self.next_generation));
        let mut index = self.placements.0.write();
        index.remove_virtual_placements(id, None);
        index.image_generations.insert(id, self.next_generation);
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        Ok(())
    }

    pub fn can_store(
        &self,
        id: u32,
        image: &DecodedImage,
        max_storage_bytes: usize,
    ) -> bool {
        (self.images.len() < MAX_STORED_IMAGES || self.images.contains_key(&id))
            && self.projected_storage_bytes(id, image) <= max_storage_bytes
    }

    /// Admit an upload by evicting unreferenced images first, then the oldest
    /// referenced images. If the upload cannot fit, leave all images intact.
    pub fn store_with_eviction(
        &mut self,
        id: u32,
        image: DecodedImage,
        max_storage_bytes: usize,
        referenced: &HashSet<u32>,
        protected: &HashSet<u32>,
    ) -> Result<(), KittyStoreError> {
        if !animation::valid_image(&image) {
            return Err(KittyStoreError::InvalidImage);
        }
        if !self.can_store(id, &image, max_storage_bytes) {
            let mut candidates: Vec<_> = self
                .placements
                .read()
                .image_generations
                .iter()
                .filter(|&(&candidate, _)| candidate != id && !protected.contains(&candidate))
                .map(|(&candidate, &generation)| {
                    (referenced.contains(&candidate), generation, candidate)
                })
                .collect();
            candidates.sort_unstable();
            let mut count = self.images.len() + usize::from(!self.images.contains_key(&id));
            let mut bytes = self.projected_storage_bytes(id, &image);
            let mut eviction_count = 0;
            for &(_, _, candidate) in &candidates {
                bytes -= self.images[&candidate].storage_bytes();
                count -= 1;
                eviction_count += 1;
                if count <= MAX_STORED_IMAGES && bytes <= max_storage_bytes {
                    break;
                }
            }
            if count > MAX_STORED_IMAGES || bytes > max_storage_bytes {
                return Err(KittyStoreError::StorageLimitExceeded);
            }
            for (_, _, candidate) in candidates.into_iter().take(eviction_count) {
                self.remove(candidate);
            }
        }
        self.store(id, image, max_storage_bytes)
    }

    fn projected_storage_bytes(
        &self,
        id: u32,
        image: &DecodedImage,
    ) -> usize {
        let previous_bytes = self.images.get(&id).map_or(0, StoredImage::storage_bytes);
        self.used_bytes
            .saturating_sub(previous_bytes)
            .saturating_add(image_storage_bytes(image))
    }

    /// Return the root frame stored under `id`, if any.
    /// Use [`Self::presentation`] to select a frame for display.
    pub fn get(
        &self,
        id: u32,
    ) -> Option<&DecodedImage> {
        self.images.get(&id).map(StoredImage::root)
    }

    pub fn image_generation(
        &self,
        id: u32,
    ) -> u64 {
        self.placements.read().image_generation(id)
    }

    pub fn placement_lookup(&self) -> KittyPlacementLookup {
        self.placements.clone()
    }

    pub fn placement_index(&self) -> parking_lot::RwLockReadGuard<'_, KittyPlacementIndex> {
        self.placements.read()
    }

    /// Revision of an image and its explicit updates, independent of placement
    /// identity.
    pub fn image_update_generation(
        &self,
        id: u32,
    ) -> u64 {
        self.images
            .get(&id)
            .map_or(0, |image| image.update_generation)
    }

    pub fn mark_image_updated(
        &mut self,
        id: u32,
    ) {
        if let Some(image) = self.images.get_mut(&id) {
            image.update_generation = self.next_generation;
            self.next_generation = self.next_generation.wrapping_add(1).max(1);
        }
    }

    pub fn store_virtual_placement(
        &mut self,
        image_id: u32,
        cmd: &KittyCommand,
    ) -> Result<(), KittyStoreError> {
        let mut index = self.placements.0.write();
        let key = (image_id, cmd.placement_id);
        if index.virtual_placements.len() >= MAX_VIRTUAL_PLACEMENTS
            && !index.virtual_placements.contains_key(&key)
        {
            return Err(KittyStoreError::StorageLimitExceeded);
        }
        let placement = KittyVirtualPlacement {
            image_id,
            placement_id: cmd.placement_id,
            columns: cmd.columns,
            rows: cmd.rows,
            src_x: cmd.src_x,
            src_y: cmd.src_y,
            src_w: cmd.src_w,
            src_h: cmd.src_h,
            cell_x_offset: cmd.cell_x_offset,
            cell_y_offset: cmd.cell_y_offset,
            z_index: cmd.z_index,
            identity: index
                .virtual_placements
                .get(&key)
                .map_or(self.next_virtual_generation, |placement| placement.identity),
            generation: self.next_virtual_generation,
        };
        self.next_virtual_generation = self.next_virtual_generation.wrapping_add(1).max(1);
        index.virtual_placements.insert(key, placement);
        index.mark_virtual_placements_changed();
        drop(index);
        self.mark_image_updated(image_id);
        Ok(())
    }

    /// A new transmission replaces all virtual placements of its image.
    pub fn can_add_virtual_after_transmit(
        &self,
        image_id: u32,
    ) -> bool {
        let index = self.placements.read();
        index.virtual_placements.len() < MAX_VIRTUAL_PLACEMENTS
            || index
                .virtual_placements
                .keys()
                .any(|(id, _)| *id == image_id)
    }

    pub fn has_virtual_placements(&self) -> bool {
        self.placements.read().has_virtual_placements()
    }

    pub fn virtual_placement_revision(&self) -> u64 {
        self.placements.read().virtual_revision()
    }

    pub fn virtual_placement(
        &self,
        image_id: u32,
        placement_id: u32,
    ) -> Option<KittyVirtualPlacement> {
        self.placements
            .read()
            .virtual_placement(image_id, placement_id)
            .cloned()
    }

    pub fn remove_virtual_placements(
        &mut self,
        image_id: u32,
        placement_id: Option<u32>,
    ) {
        self.placements
            .0
            .write()
            .remove_virtual_placements(image_id, placement_id);
    }

    pub fn remove_virtual_placements_range(
        &mut self,
        lo: u32,
        hi: u32,
    ) {
        self.placements
            .0
            .write()
            .remove_virtual_placements_range(lo, hi);
    }

    /// Remove one image id and any image-number aliases that resolve to it.
    pub fn remove(
        &mut self,
        id: u32,
    ) {
        if let Some(image) = self.images.remove(&id) {
            self.used_bytes = self.used_bytes.saturating_sub(image.storage_bytes());
        }
        {
            let mut index = self.placements.0.write();
            index.image_generations.remove(&id);
            index.remove_virtual_placements(id, None);
        }
        self.remove_numbered_ids(|candidate| candidate == id);
    }

    fn remove_numbered_ids(
        &mut self,
        mut remove: impl FnMut(u32) -> bool,
    ) {
        self.numbered_images.retain(|_, ids| {
            ids.retain(|&id| !remove(id));
            !ids.is_empty()
        });
    }

    /// Drop all stored images and aliases.
    pub fn clear(&mut self) {
        self.images.clear();
        *self.placements.0.write() = KittyPlacementIndex::default();
        self.numbered_images.clear();
        self.used_bytes = 0;
    }

    /// Remove images by id range [lo, hi].
    pub fn remove_range(
        &mut self,
        lo: u32,
        hi: u32,
    ) {
        let mut index = self.placements.0.write();
        self.images.retain(|&id, image| {
            let keep = id < lo || id > hi;
            if !keep {
                self.used_bytes = self.used_bytes.saturating_sub(image.storage_bytes());
                index.image_generations.remove(&id);
            }
            keep
        });
        index.remove_virtual_placements_range(lo, hi);
        drop(index);
        self.remove_numbered_ids(|id| (lo..=hi).contains(&id));
    }

    pub fn image_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.images.keys().copied()
    }

    /// Drop stored images that no live terminal content still references.
    pub fn remove_unreferenced(
        &mut self,
        referenced: &HashSet<u32>,
    ) {
        let ids: Vec<u32> = self
            .images
            .keys()
            .copied()
            .filter(|id| !referenced.contains(id))
            .collect();
        for id in ids {
            self.remove(id);
        }
    }

    pub fn remove_oldest_except(
        &mut self,
        retained: &HashSet<u32>,
    ) -> bool {
        let id = self
            .placements
            .read()
            .image_generations
            .iter()
            .filter(|(id, _)| !retained.contains(id))
            .min_by_key(|(_, generation)| *generation)
            .map(|(id, _)| *id);
        let Some(id) = id else {
            return false;
        };
        self.remove(id);
        true
    }
}

fn image_storage_bytes(image: &DecodedImage) -> usize {
    image
        .frames
        .iter()
        .map(|frame| frame.pixels.len())
        .sum::<usize>()
}

// ---------------------------------------------------------------------------
// Chunked transmission accumulator
// ---------------------------------------------------------------------------

/// Accumulates chunks for a multi-part kitty graphics transmission.
#[derive(Debug, Default)]
pub struct ChunkedTransmission {
    /// The command from the first chunk (carries the control keys).
    pub cmd: Option<KittyCommand>,
    /// Accumulated base64 payload across chunks.
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkedTransmissionError {
    PayloadLimitExceeded,
}

impl ChunkedTransmission {
    pub fn discard_interrupted_transmission(
        &mut self,
        command: &KittyCommand,
    ) {
        if self.cmd.as_ref().is_some_and(|pending| {
            command.has_command_header
                || (command.has_explicit_action && command.action != pending.action)
        }) {
            self.clear();
        }
    }

    /// Create an empty chunk accumulator.
    pub fn new() -> Self {
        Self::default()
    }

    /// Abort any in-progress multi-part upload.
    pub fn clear(&mut self) {
        self.cmd = None;
        self.payload = Vec::new();
    }

    /// Feed a command. Returns `Some(merged_command)` when the final chunk
    /// arrives (`m=0`), or `None` while accumulating (`m=1`).
    pub fn feed(
        &mut self,
        cmd: KittyCommand,
        max_payload_bytes: usize,
    ) -> Result<Option<KittyCommand>, ChunkedTransmissionError> {
        self.discard_interrupted_transmission(&cmd);
        let more = cmd.more;
        let quiet = cmd.quiet;
        if self.payload.len().saturating_add(cmd.payload.len()) > max_payload_bytes {
            self.clear();
            return Err(ChunkedTransmissionError::PayloadLimitExceeded);
        }
        self.payload.extend_from_slice(&cmd.payload);

        if self.cmd.is_none() {
            self.cmd = Some(cmd);
        }

        if let Some(ref mut stored) = self.cmd {
            stored.more = more;
            if quiet != 0 {
                stored.quiet = quiet;
            }
        }

        if more == 1 {
            return Ok(None);
        }

        let mut final_cmd = self.cmd.take().unwrap();
        final_cmd.payload = std::mem::take(&mut self.payload);
        final_cmd.more = 0;
        Ok(Some(final_cmd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn refuses_temporary_file_transfers_and_preserves_the_file() {
        let timestamp = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("term41-image-{}-{timestamp}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let cmd = parse_command(b"t=t,f=32,s=1,v=1");
        let marked_dir = dir.join("tty-graphics-protocol-dir");
        std::fs::create_dir(&marked_dir).unwrap();
        for path in [
            dir.join("tty-graphics-protocol-test"),
            marked_dir.join("pixel"),
        ] {
            std::fs::write(&path, [12, 34, 56, 255]).unwrap();
            assert!(decode_file_payload_from_path(&cmd, &path, true, 4).is_none());
            assert!(decode_file_payload_from_path(&cmd, &path, false, 4).is_none());
            let file_cmd = parse_command(b"t=f,f=32,s=1,v=1");
            let image = decode_file_payload_from_path(&file_cmd, &path, false, 4).unwrap();
            assert_eq!(image.frames[0].pixels, [12, 34, 56, 255]);
            assert_eq!(std::fs::read(&path).unwrap(), [12, 34, 56, 255]);
            std::fs::remove_file(path).unwrap();
        }
        assert!(resolve_file_payload_path(&dir.join("pixel"), true).is_none());
        std::fs::remove_dir(marked_dir).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn bounded_decode_rejects_expansion_and_dimension_overflow() {
        use std::io::Write;

        use base64::Engine;

        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&[0; 1024]).unwrap();
        let payload = base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap());
        let compressed = parse_command(b"a=f,f=32,s=1,v=1,o=z");
        assert!(decode_payload_bounded(&compressed, payload.as_bytes(), 16).is_none());

        let huge = parse_command(b"a=f,f=32,s=4294967295,v=4294967295");
        assert!(decode_payload_bounded(&huge, b"AAAAAA==", usize::MAX).is_none());
        let cmd = parse_command(b"a=f,f=32,s=1,v=1");
        assert!(decode_payload_bounded(&cmd, b"AAAAAA==", 4).is_some());
        assert!(decode_payload_bounded(&cmd, b"AAAAAA==", 3).is_none());
    }

    #[test]
    fn bounded_png_decode_checks_canvas_size_before_pixel_allocation() {
        use base64::Engine;

        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 32, 32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[0; 4096])
                .unwrap();
        }
        assert!(png.len() < 1024);
        let payload = base64::engine::general_purpose::STANDARD.encode(png);
        let cmd = parse_command(b"a=f,f=100");
        assert!(decode_payload_bounded(&cmd, payload.as_bytes(), 1024).is_none());
        assert!(decode_payload_bounded(&cmd, payload.as_bytes(), 4096).is_some());
    }

    #[test]
    fn a_png_can_use_the_entire_rgba_budget() {
        use base64::Engine;
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[1, 2, 3, 255])
            .unwrap();
        let payload = base64::engine::general_purpose::STANDARD.encode(png);
        let cmd = parse_command(b"a=t,f=100");
        assert_eq!(
            decode_payload_with_limits(&cmd, payload.as_bytes(), payload.len(), 4)
                .unwrap()
                .frames[0]
                .pixels,
            [1, 2, 3, 255]
        );
        assert!(decode_payload_with_limits(&cmd, payload.as_bytes(), payload.len(), 3).is_none());
        assert!(
            decode_payload_with_limits(&cmd, payload.as_bytes(), payload.len() - 1, 4).is_none()
        );
    }

    #[test]
    fn animation_gap_accepts_the_full_signed_integer_range() {
        assert_eq!(parse_command(b"a=f,z=-2147483648").z_index, i32::MIN);
        assert_eq!(parse_command(b"a=f,z=2147483647").z_index, i32::MAX);
    }

    #[test]
    fn parse_transmit_display_png() {
        let cmd = parse_command(b"a=T,f=100,s=200,v=150,i=42;AAAA");
        assert_eq!(cmd.action, b'T');
        assert_eq!(cmd.format, 100);
        assert_eq!(cmd.width, 200);
        assert_eq!(cmd.height, 150);
        assert_eq!(cmd.image_id, 42);
        assert_eq!(cmd.payload, b"AAAA");
    }

    #[test]
    fn parse_defaults() {
        let cmd = parse_command(b";AAAA");
        assert_eq!(cmd.action, b't');
        assert_eq!(cmd.format, 32);
        assert_eq!(cmd.transmission, b'd');
        assert_eq!(cmd.payload, b"AAAA");
    }

    #[test]
    fn parse_file_range_and_relative_placement_keys() {
        let cmd = parse_command(b"a=p,i=5,p=9,S=123,O=7,U=1,P=3,Q=4,H=-2,V=6;");
        assert_eq!(cmd.action, b'p');
        assert_eq!(cmd.image_id, 5);
        assert_eq!(cmd.placement_id, 9);
        assert_eq!(cmd.data_size, 123);
        assert_eq!(cmd.data_offset, 7);
        assert!(cmd.virtual_placement);
        assert_eq!(cmd.parent_image_id, 3);
        assert_eq!(cmd.parent_placement_id, 4);
        assert_eq!(cmd.relative_col_offset, -2);
        assert_eq!(cmd.relative_row_offset, 6);
    }

    #[test]
    fn parse_delete_command() {
        let cmd = parse_command(b"a=d,d=i,i=7");
        assert_eq!(cmd.action, b'd');
        assert_eq!(cmd.delete, b'i');
        assert_eq!(cmd.image_id, 7);
    }

    #[test]
    fn parse_negative_z_index() {
        let cmd = parse_command(b"z=-1,i=1;");
        assert_eq!(cmd.z_index, -1);
    }

    #[test]
    fn chunked_accumulation() {
        let mut chunked = ChunkedTransmission::new();

        let c1 = KittyCommand {
            action: b'T',
            format: 100,
            image_id: 5,
            more: 1,
            payload: b"AAAA".to_vec(),
            ..Default::default()
        };
        assert!(chunked.feed(c1, usize::MAX).unwrap().is_none());

        let c2 = KittyCommand {
            more: 1,
            payload: b"BBBB".to_vec(),
            ..Default::default()
        };
        assert!(chunked.feed(c2, usize::MAX).unwrap().is_none());

        let c3 = KittyCommand {
            more: 0,
            payload: b"CCCC".to_vec(),
            ..Default::default()
        };
        let final_cmd = chunked.feed(c3, usize::MAX).unwrap().unwrap();
        assert_eq!(final_cmd.action, b'T');
        assert_eq!(final_cmd.format, 100);
        assert_eq!(final_cmd.image_id, 5);
        assert_eq!(final_cmd.payload, b"AAAABBBBCCCC");
    }

    #[test]
    fn chunked_accumulation_enforces_payload_limit() {
        let mut chunked = ChunkedTransmission::new();
        let first = KittyCommand {
            more: 1,
            payload: b"AAAA".to_vec(),
            ..Default::default()
        };
        assert!(chunked.feed(first, 8).unwrap().is_none());

        let second = KittyCommand {
            more: 0,
            payload: b"BBBBB".to_vec(),
            ..Default::default()
        };
        assert!(chunked.feed(second, 8).is_err());
        assert!(chunked.cmd.is_none());
        assert!(chunked.payload.is_empty());
    }

    #[test]
    fn image_number_transmissions_allocate_fresh_ids() {
        let mut store = KittyImageStore::new();
        let cmd = KittyCommand {
            image_number: 13,
            ..Default::default()
        };

        let first = store.resolve_transmission_id(&cmd);
        let image = DecodedImage::single_frame(1, 1, vec![255; 4]);
        store.store(first, image.clone(), 12).unwrap();
        store.publish_transmission_number(&cmd, first);
        let second = store.resolve_transmission_id(&cmd);

        assert_ne!(first, second);
        assert_eq!(store.resolve_existing_id(&cmd), Some(first));
        store.store(second, image, 12).unwrap();
        store.publish_transmission_number(&cmd, second);
        assert_eq!(store.resolve_existing_id(&cmd), Some(second));
        store.remove(second);
        assert_eq!(store.resolve_existing_id(&cmd), Some(first));
    }

    #[test]
    fn image_number_transmission_skips_occupied_explicit_ids() {
        let mut store = KittyImageStore::new();
        let image = DecodedImage::single_frame(1, 1, vec![255; 4]);
        store.store(1, image.clone(), 12).unwrap();
        store.store(2, image, 12).unwrap();
        let id = store.resolve_transmission_id(&KittyCommand {
            image_number: 19,
            ..Default::default()
        });
        assert_eq!(id, 3);
    }

    #[test]
    fn default_image_store_auto_assigns_nonzero_ids() {
        let mut store = KittyImageStore::default();
        let cmd = KittyCommand {
            image_number: 13,
            ..Default::default()
        };

        assert_ne!(store.resolve_transmission_id(&cmd), 0);
    }

    #[test]
    fn image_store_enforces_decoded_storage_limit() {
        let mut store = KittyImageStore::new();
        let image = DecodedImage::single_frame(2, 1, vec![0; 8]);

        assert!(store.store(1, image.clone(), 7).is_err());
        assert!(store.get(1).is_none());
        assert!(store.store(1, image, 8).is_ok());
        assert!(store.get(1).is_some());
    }

    #[test]
    fn image_store_removes_unreferenced_images() {
        let mut store = KittyImageStore::new();
        let image = DecodedImage::single_frame(2, 1, vec![0; 8]);
        store.store(1, image.clone(), 16).unwrap();
        store.store(2, image, 16).unwrap();

        store.remove_unreferenced(&HashSet::from([2]));

        assert!(store.get(1).is_none());
        assert!(store.get(2).is_some());
    }

    #[test]
    fn image_store_removes_oldest_non_retained_image() {
        let mut store = KittyImageStore::new();
        let image = DecodedImage::single_frame(2, 1, vec![0; 8]);
        store.store(1, image.clone(), 24).unwrap();
        store.store(2, image.clone(), 24).unwrap();
        store.store(3, image, 24).unwrap();

        assert!(store.remove_oldest_except(&HashSet::from([1])));

        assert!(store.get(1).is_some());
        assert!(store.get(2).is_none());
        assert!(store.get(3).is_some());
    }

    #[test]
    fn decode_rgba_pixels() {
        use base64::Engine;
        let engine = base64::engine::general_purpose::STANDARD;

        let pixels: Vec<u8> = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
        ];
        let b64 = engine.encode(&pixels);

        let cmd = KittyCommand {
            format: 32,
            width: 2,
            height: 1,
            ..Default::default()
        };
        let image = decode_payload(&cmd, b64.as_bytes()).unwrap();
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 1);
        assert_eq!(image.frames[0].pixels, pixels);
    }

    #[test]
    fn decode_rgb_pixels() {
        use base64::Engine;
        let engine = base64::engine::general_purpose::STANDARD;

        let rgb: Vec<u8> = vec![255, 0, 0, 0, 255, 0];
        let b64 = engine.encode(&rgb);

        let cmd = KittyCommand {
            format: 24,
            width: 2,
            height: 1,
            ..Default::default()
        };
        let image = decode_payload(&cmd, b64.as_bytes()).unwrap();
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 1);
        assert_eq!(image.frames[0].pixels, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn decode_png_format_accepts_jpeg_payload() {
        use base64::Engine;
        let engine = base64::engine::general_purpose::STANDARD;

        let jpeg = engine
            .decode(crate::SMALL_JPEG_B64)
            .expect("valid JPEG fixture");
        let b64 = engine.encode(jpeg);

        let cmd = KittyCommand {
            format: 100,
            ..Default::default()
        };
        let image = decode_payload(&cmd, b64.as_bytes()).unwrap();
        assert_eq!((image.width, image.height), (15, 7));
        assert_eq!(image.frames[0].pixels.len(), 15 * 7 * 4);
    }

    #[test]
    fn crop_identity() {
        let image = DecodedImage::single_frame(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        let cmd = KittyCommand::default();
        let cropped = crop_source_rect(image.clone(), &cmd);
        assert_eq!(cropped.frames[0].pixels, image.frames[0].pixels);
    }
}
