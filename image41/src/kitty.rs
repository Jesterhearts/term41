//! Kitty graphics protocol parser, image decoder, and image store.
//!
//! Handles APC payloads of the form `G key=val,...;base64_payload`. Parses the
//! control keys, decodes the payload (base64 -> optional zlib inflate -> raw
//! pixels or encoded images), and produces a [`DecodedImage`] ready for the
//! atlas.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::RwLock;

use crate::DecodedImage;
pub use crate::rgba_bytes;

mod action;
mod animation;
mod command;
mod decode;

pub use action::*;
pub use animation::KittyAnimationError;
pub use animation::KittyFrameEdit;
pub use animation::KittyFrameIdentity;
pub use animation::KittyPresentation;
pub use animation::RenderedKittyFrame;
use animation::StoredImage;
pub use command::ChunkedTransmission;
pub use command::ChunkedTransmissionError;
pub use command::FeatureQuery;
pub use command::KittyPacket;
pub use command::KittyReply;
pub use command::MalformedKittyCommand;
pub use command::parse_command;
pub use decode::TEMPORARY_FILE_TRANSMISSION_SUPPORTED;
#[cfg(feature = "file-media")]
pub use decode::decode_file_payload_from_path;
#[cfg(feature = "file-media")]
pub use decode::decode_file_payload_with_limits;
pub use decode::decode_payload;
pub use decode::decode_payload_bounded;
pub use decode::decode_payload_with_limits;
pub use decode::file_payload_path;
pub use decode::resolve_file_payload_path;
pub use decode::temporary_media_path;
#[cfg(feature = "file-media")]
pub use decode::try_decode_file_payload_with_limits;
pub use decode::try_decode_payload_with_limits;

/// Apply source-rectangle cropping to a decoded image.
pub fn crop_source_rect(
    image: DecodedImage,
    rect: [u32; 4],
) -> DecodedImage {
    let [src_x, src_y, src_w, src_h] = source_rect(&image, rect);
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
    rect: [u32; 4],
) -> [u32; 4] {
    source_rect_for_size((image.width, image.height), rect)
}

/// Intersect a Kitty source rectangle with known pixel dimensions.
pub fn source_rect_for_size(
    (image_width, image_height): (u32, u32),
    [x, y, width, height]: [u32; 4],
) -> [u32; 4] {
    let x = x.min(image_width);
    let y = y.min(image_height);
    let remaining_width = image_width - x;
    let remaining_height = image_height - y;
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
        if let Some(placement_id) = placement_id {
            if self
                .virtual_placements
                .remove(&(image_id, placement_id))
                .is_some()
            {
                self.mark_virtual_placements_changed();
            }
        } else {
            self.remove_virtual_placements_range(image_id, image_id);
        }
    }

    fn remove_virtual_placements_range(
        &mut self,
        lo: u32,
        hi: u32,
    ) {
        if lo <= hi
            && self
                .virtual_placements
                .extract_if((lo, 0)..=(hi, u32::MAX), |_, _| true)
                .count()
                != 0
        {
            self.mark_virtual_placements_changed();
        }
    }

    fn remove_matching_virtual_placements(
        &mut self,
        mut remove: impl FnMut(u32) -> bool,
    ) {
        let before = self.virtual_placements.len();
        self.virtual_placements.retain(|&(id, _), _| !remove(id));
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
        identity: ImageIdentity,
    ) -> Option<u32> {
        if identity.image_id != 0 || identity.image_number == 0 {
            return Some(identity.image_id);
        }
        self.numbered_images
            .get(&identity.image_number)?
            .last()
            .copied()
    }

    /// Resolve or assign the id for a new image transmission.
    pub fn resolve_transmission_id(
        &mut self,
        identity: ImageIdentity,
    ) -> u32 {
        if identity.image_id != 0 {
            return identity.image_id;
        }
        if identity.image_number == 0 {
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
        identity: ImageIdentity,
        id: u32,
    ) {
        if identity.image_number == 0 || identity.image_id != 0 || !self.images.contains_key(&id) {
            return;
        }
        self.remove_numbered_ids(|candidate| candidate == id);
        self.numbered_images
            .entry(identity.image_number)
            .or_default()
            .push(id);
    }

    /// Store or replace a single-frame RGBA image under `id`.
    /// Replacement resets animation state and invalidates the previous image
    /// identity and its number alias.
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
        let replaces_image = self
            .images
            .insert(id, StoredImage::new(image, self.next_generation))
            .is_some();
        if replaces_image {
            self.remove_numbered_ids(|candidate| candidate == id);
        }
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
            let evicted = candidates
                .into_iter()
                .take(eviction_count)
                .map(|(_, _, candidate)| candidate)
                .collect();
            self.remove_batch(&evicted);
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
            .saturating_add(image.byte_len().unwrap_or(usize::MAX))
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
        cmd: &PlacementParams,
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
            src_x: cmd.source_rect[0],
            src_y: cmd.source_rect[1],
            src_w: cmd.source_rect[2],
            src_h: cmd.source_rect[3],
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
            || index.virtual_placement(image_id, 0).is_some()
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

    fn remove_batch(
        &mut self,
        ids: &HashSet<u32>,
    ) {
        if ids.is_empty() {
            return;
        }
        for id in ids {
            if let Some(image) = self.images.remove(id) {
                self.used_bytes = self.used_bytes.saturating_sub(image.storage_bytes());
            }
        }
        {
            let mut index = self.placements.0.write();
            for id in ids {
                index.image_generations.remove(id);
            }
            index.remove_matching_virtual_placements(|id| ids.contains(&id));
        }
        self.remove_numbered_ids(|id| ids.contains(&id));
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
        let ids = self
            .image_ids()
            .filter(|id| !referenced.contains(id))
            .collect();
        self.remove_batch(&ids);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_number_transmissions_allocate_fresh_ids() {
        let mut store = KittyImageStore::new();
        let cmd = ImageIdentity {
            image_number: 13,
            ..Default::default()
        };

        let first = store.resolve_transmission_id(cmd);
        let image = DecodedImage::single_frame(1, 1, vec![255; 4]);
        store.store(first, image.clone(), 12).unwrap();
        store.publish_transmission_number(cmd, first);
        let second = store.resolve_transmission_id(cmd);

        assert_ne!(first, second);
        assert_eq!(store.resolve_existing_id(cmd), Some(first));
        store.store(second, image, 12).unwrap();
        store.publish_transmission_number(cmd, second);
        assert_eq!(store.resolve_existing_id(cmd), Some(second));
        store.remove(second);
        assert_eq!(store.resolve_existing_id(cmd), Some(first));
    }

    #[test]
    fn image_number_transmission_skips_occupied_explicit_ids() {
        let mut store = KittyImageStore::new();
        let image = DecodedImage::single_frame(1, 1, vec![255; 4]);
        store.store(1, image.clone(), 12).unwrap();
        store.store(2, image, 12).unwrap();
        let id = store.resolve_transmission_id(ImageIdentity {
            image_number: 19,
            ..Default::default()
        });
        assert_eq!(id, 3);
    }

    #[test]
    fn replacing_an_image_id_removes_only_its_number_alias() {
        let mut store = KittyImageStore::new();
        let numbered = ImageIdentity {
            image_number: 42,
            ..Default::default()
        };
        let pixel = DecodedImage::single_frame(1, 1, vec![255; 4]);
        let first = store.resolve_transmission_id(numbered);
        store.store(first, pixel.clone(), 8).unwrap();
        store.publish_transmission_number(numbered, first);
        let latest = store.resolve_transmission_id(numbered);
        store.store(latest, pixel, 8).unwrap();
        store.publish_transmission_number(numbered, latest);

        let replacement = DecodedImage::single_frame(1, 1, vec![0; 4]);
        assert_eq!(
            store.store(latest, replacement.clone(), 4),
            Err(KittyStoreError::StorageLimitExceeded)
        );
        assert_eq!(store.resolve_existing_id(numbered), Some(latest));
        store.store(latest, replacement.clone(), 8).unwrap();
        assert_eq!(store.resolve_existing_id(numbered), Some(first));
        store.store(first, replacement, 8).unwrap();
        assert_eq!(store.resolve_existing_id(numbered), None);
        assert_eq!(store.get(latest).unwrap().frames[0].pixels, [0; 4]);
    }

    #[test]
    fn default_image_store_auto_assigns_nonzero_ids() {
        let mut store = KittyImageStore::default();
        let cmd = ImageIdentity {
            image_number: 13,
            ..Default::default()
        };

        assert_ne!(store.resolve_transmission_id(cmd), 0);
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
    fn admission_evicts_unreferenced_images_first_and_oldest_within_each_group() {
        let mut store = KittyImageStore::new();
        let pixel = DecodedImage::single_frame(1, 1, vec![255; 4]);
        let budget = 20;
        for id in [90, 80, 70, 30, 20] {
            store.store(id, pixel.clone(), budget).unwrap();
        }
        let protected = HashSet::from([90]);
        let referenced = HashSet::from([80, 30, 10]);

        store
            .store_with_eviction(10, pixel, budget, &referenced, &protected)
            .unwrap();
        assert_eq!(
            store.image_ids().collect::<HashSet<_>>(),
            HashSet::from([90, 80, 30, 20, 10])
        );

        let two_pixels = DecodedImage::single_frame(2, 1, vec![255; 8]);
        store
            .store_with_eviction(5, two_pixels, budget, &referenced, &protected)
            .unwrap();
        assert_eq!(
            store.image_ids().collect::<HashSet<_>>(),
            HashSet::from([90, 30, 10, 5])
        );
    }

    #[test]
    fn failed_admission_preserves_images_aliases_and_placements() {
        let mut store = KittyImageStore::new();
        let pixel = DecodedImage::single_frame(1, 1, vec![255; 4]);
        let budget = 12;
        let numbered = ImageIdentity {
            image_number: 42,
            ..Default::default()
        };
        let placement = PlacementParams {
            placement_id: 7,
            ..Default::default()
        };
        let candidate = store.resolve_transmission_id(numbered);
        store.store(candidate, pixel.clone(), budget).unwrap();
        store.publish_transmission_number(numbered, candidate);
        store
            .store_virtual_placement(candidate, &placement)
            .unwrap();
        let placement = store.virtual_placement(candidate, 7).unwrap();
        store.store(2, pixel.clone(), budget).unwrap();
        store.store(3, pixel, budget).unwrap();
        let generation = store.image_generation(3);

        let replacement = DecodedImage::single_frame(3, 1, vec![0; 12]);
        assert_eq!(
            store.store_with_eviction(3, replacement, budget, &HashSet::new(), &HashSet::from([2])),
            Err(KittyStoreError::StorageLimitExceeded)
        );
        assert_eq!(
            store.image_ids().collect::<HashSet<_>>(),
            HashSet::from([candidate, 2, 3])
        );
        assert_eq!(store.resolve_existing_id(numbered), Some(candidate));
        let surviving_placement = store.virtual_placement(candidate, 7).unwrap();
        assert_eq!(surviving_placement.identity, placement.identity);
        assert_eq!(surviving_placement.generation, placement.generation);
        assert_eq!(store.image_generation(3), generation);
        assert_eq!(store.get(3).unwrap().frames[0].pixels, [255; 4]);
    }

    #[test]
    fn retransmission_clears_only_the_target_virtual_placements() {
        let mut store = KittyImageStore::new();
        let pixel = DecodedImage::single_frame(1, 1, vec![255; 4]);
        let budget = 32;
        for id in [6, 7, 8] {
            store.store(id, pixel.clone(), budget).unwrap();
            for placement_id in [0, u32::MAX] {
                let placement = PlacementParams {
                    placement_id,
                    ..Default::default()
                };
                store.store_virtual_placement(id, &placement).unwrap();
            }
        }
        let revision = store.virtual_placement_revision();
        store.store(9, pixel.clone(), budget).unwrap();
        assert_eq!(store.virtual_placement_revision(), revision);

        store.store(7, pixel, budget).unwrap();
        assert_ne!(store.virtual_placement_revision(), revision);
        assert!(store.virtual_placement(7, 0).is_none());
        for id in [6, 8] {
            assert_eq!(store.virtual_placement(id, 0).unwrap().placement_id, 0);
            assert!(store.virtual_placement(id, u32::MAX).is_some());
        }
    }

    #[test]
    fn batch_eviction_preserves_protected_aliases_and_placements() {
        let mut store = KittyImageStore::new();
        let numbered = ImageIdentity {
            image_number: 42,
            ..Default::default()
        };
        let placement = PlacementParams {
            placement_id: 7,
            ..Default::default()
        };
        let discarded_number = ImageIdentity {
            image_number: 43,
            ..Default::default()
        };
        let discarded_placement = PlacementParams {
            placement_id: 8,
            ..Default::default()
        };
        let pixel = DecodedImage::single_frame(1, 1, vec![255; 4]);
        let budget = 16;
        for (id, identity, placement) in [
            (1, numbered, placement),
            (2, numbered, placement),
            (3, discarded_number, discarded_placement),
        ] {
            store.store(id, pixel.clone(), budget).unwrap();
            store.publish_transmission_number(identity, id);
            store.store_virtual_placement(id, &placement).unwrap();
        }
        let lookup = store.placement_lookup();
        let generation = store.image_generation(1);
        let placement = store.virtual_placement(1, 7).unwrap();
        let revision = store.virtual_placement_revision();

        let three_pixels = DecodedImage::single_frame(3, 1, vec![0; 12]);
        store
            .store_with_eviction(
                4,
                three_pixels,
                budget,
                &HashSet::from([3]),
                &HashSet::from([1]),
            )
            .unwrap();

        let index = lookup.read();
        assert_eq!(store.resolve_existing_id(numbered), Some(1));
        assert_eq!(store.resolve_existing_id(discarded_number), None);
        assert_eq!(index.image_generation(1), generation);
        let surviving_placement = index.virtual_placement(1, 7).unwrap();
        assert_eq!(surviving_placement.identity, placement.identity);
        assert_eq!(surviving_placement.generation, placement.generation);
        assert_ne!(index.virtual_revision(), revision);
        for id in [2, 3] {
            assert!(store.get(id).is_none());
            assert_eq!(index.image_generation(id), 0);
            assert!(index.virtual_placement(id, 0).is_none());
        }
        assert!(store.get(4).is_some());
        assert!(!store.can_store(5, &pixel, budget));
    }

    #[test]
    fn image_store_removes_unreferenced_images_and_their_metadata() {
        let mut store = KittyImageStore::new();
        let numbered = ImageIdentity {
            image_number: 42,
            ..Default::default()
        };
        let placement = PlacementParams {
            placement_id: 7,
            ..Default::default()
        };
        let discarded_number = ImageIdentity {
            image_number: 43,
            ..Default::default()
        };
        let discarded_placement = PlacementParams {
            placement_id: 8,
            ..Default::default()
        };
        let pixel = DecodedImage::single_frame(1, 1, vec![0; 4]);
        let budget = 12;
        for (id, identity, placement) in [
            (1, numbered, placement),
            (2, numbered, placement),
            (3, discarded_number, discarded_placement),
        ] {
            store.store(id, pixel.clone(), budget).unwrap();
            store.publish_transmission_number(identity, id);
            store.store_virtual_placement(id, &placement).unwrap();
        }
        let generation = store.image_generation(1);
        let placement = store.virtual_placement(1, 7).unwrap();
        let revision = store.virtual_placement_revision();

        store.remove_unreferenced(&HashSet::from([1]));

        assert!(store.get(1).is_some());
        assert_eq!(store.image_generation(1), generation);
        assert_eq!(store.resolve_existing_id(numbered), Some(1));
        assert_eq!(store.resolve_existing_id(discarded_number), None);
        let surviving_placement = store.virtual_placement(1, 7).unwrap();
        assert_eq!(surviving_placement.identity, placement.identity);
        assert_eq!(surviving_placement.generation, placement.generation);
        assert_ne!(store.virtual_placement_revision(), revision);
        for id in [2, 3] {
            assert!(store.get(id).is_none());
            assert_eq!(store.image_generation(id), 0);
            assert!(store.virtual_placement(id, 0).is_none());
        }
        store
            .store(4, DecodedImage::single_frame(2, 1, vec![0; 8]), budget)
            .unwrap();
        assert!(!store.can_store(5, &pixel, budget));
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
    fn crop_identity() {
        let image = DecodedImage::single_frame(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        let cropped = crop_source_rect(image.clone(), [0; 4]);
        assert_eq!(cropped.frames[0].pixels, image.frames[0].pixels);
    }
}
