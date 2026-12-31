use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use utils41::Instant;

use super::AnimationControlParams;
use super::AnimationPlayback;
use super::FrameBlend;
use super::FrameComposeParams;
use super::FrameTransmitParams;
use super::KittyImageStore;
use crate::DecodedImage;

#[cfg(test)]
mod tests;

/// Bounds frame metadata even for animations made of single-pixel frames.
const MAX_FRAMES: usize = 4096;
const DEFAULT_GAP: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyAnimationError {
    MissingImage,
    MissingFrame,
    InvalidArgument,
    StorageLimitExceeded,
}

impl KittyAnimationError {
    pub fn code(self) -> &'static str {
        match self {
            Self::MissingImage | Self::MissingFrame => "ENOENT",
            Self::InvalidArgument => "EINVAL",
            Self::StorageLimitExceeded => "ENOSPC",
        }
    }
}

/// One immutable frame selected by the image-wide animation clock.
pub struct KittyPresentation<'a> {
    pub image: &'a DecodedImage,
    /// Changes whenever these pixels change, including frame deletion and
    /// reuse.
    pub revision: u64,
    /// No timer is needed for stopped, exhausted, or waiting animations.
    pub next_frame_in: Option<Duration>,
}

/// Immutable playback snapshot for an animated Kitty image, allowing renderers
/// to advance animation frames purely from a published terminal snapshot.
#[derive(Debug, Clone)]
pub struct KittyAnimationSnapshot {
    frames: Arc<Vec<AnimationFrame>>,
    clock: PlaybackClock,
}

impl KittyAnimationSnapshot {
    /// Sample this snapshot's playback clock at `now`.
    pub fn presentation(
        &self,
        now: Instant,
    ) -> KittyPresentation<'_> {
        let position = playback_position(&self.frames, self.clock, now);
        let frame = &self.frames[position.index];
        KittyPresentation {
            image: &frame.image,
            revision: frame.revision,
            next_frame_in: position.next_frame_in,
        }
    }
}

/// Stable frame identity within an image transmission. Deleting a frame
/// invalidates it; editing pixels or changing the frame number does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyFrameIdentity(u64);

#[derive(Debug, Clone)]
struct AnimationFrame {
    image: DecodedImage,
    gap: Duration,
    revision: u64,
    identity: KittyFrameIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackMode {
    Stopped,
    Loading,
    Running,
}

#[derive(Debug, Clone, Copy)]
struct PlaybackClock {
    mode: PlaybackMode,
    current: usize,
    // An expired gap can reach further back than Instant can represent.
    settled_at: Instant,
    frame_elapsed: Duration,
    completed_loops: u64,
    loop_limit: Option<u64>,
}

#[derive(Debug)]
pub(super) struct StoredImage {
    pub(super) update_generation: u64,
    frames: Arc<Vec<AnimationFrame>>,
    clock: PlaybackClock,
}

struct PlaybackPosition {
    index: usize,
    elapsed: Duration,
    completed_loops: u64,
    finished: bool,
    next_frame_in: Option<Duration>,
}

impl StoredImage {
    pub(super) fn new(
        image: DecodedImage,
        revision: u64,
    ) -> Self {
        Self {
            update_generation: revision,
            frames: Arc::new(vec![AnimationFrame {
                image,
                gap: Duration::ZERO,
                revision,
                identity: KittyFrameIdentity(revision),
            }]),
            clock: PlaybackClock {
                mode: PlaybackMode::Stopped,
                current: 0,
                settled_at: Instant::now(),
                frame_elapsed: Duration::ZERO,
                completed_loops: 0,
                loop_limit: None,
            },
        }
    }

    pub(super) fn root(&self) -> &DecodedImage {
        &self.frames[0].image
    }

    pub(super) fn storage_bytes(&self) -> usize {
        self.frames
            .iter()
            .map(|frame| frame.image.byte_len().unwrap_or(usize::MAX))
            .sum()
    }
}

fn frame_index(
    number: u32,
    count: usize,
) -> Result<usize, KittyAnimationError> {
    let index = number
        .checked_sub(1)
        .ok_or(KittyAnimationError::MissingFrame)? as usize;
    if index >= count {
        return Err(KittyAnimationError::MissingFrame);
    }
    Ok(index)
}

fn frame_gap(
    value: i32,
    previous: Duration,
) -> Duration {
    match value.cmp(&0) {
        std::cmp::Ordering::Less => Duration::ZERO,
        std::cmp::Ordering::Equal => previous,
        std::cmp::Ordering::Greater => Duration::from_millis(value as u64),
    }
}

pub(super) fn valid_image(image: &DecodedImage) -> bool {
    image.width != 0
        && image.height != 0
        && image.frames.len() == 1
        && crate::rgba_bytes(image.width, image.height) == Some(image.frames[0].pixels.len())
}

fn playback_position(
    frames: &[AnimationFrame],
    clock: PlaybackClock,
    now: Instant,
) -> PlaybackPosition {
    let mut position = PlaybackPosition {
        index: clock.current,
        elapsed: Duration::ZERO,
        completed_loops: clock.completed_loops,
        finished: false,
        next_frame_in: None,
    };
    if clock.mode == PlaybackMode::Stopped {
        return position;
    }
    let mut elapsed = clock
        .frame_elapsed
        .saturating_add(now.saturating_duration_since(clock.settled_at));
    if frames.len() == 1 {
        position.elapsed = elapsed.min(frames[0].gap);
        return position;
    }
    let (cycle, timed_frames) = frames
        .iter()
        .fold((Duration::ZERO, 0), |(cycle, count), frame| {
            (cycle + frame.gap, count + usize::from(!frame.gap.is_zero()))
        });
    if cycle.is_zero() {
        return position;
    }

    let last_timed_frame = || {
        frames
            .iter()
            .rposition(|frame| !frame.gap.is_zero())
            .unwrap_or(0)
    };

    loop {
        // Skip whole cycles so a long-hidden tab takes O(frame count), not
        // O(elapsed time).
        if position.index == 0 && clock.mode == PlaybackMode::Running && elapsed >= cycle {
            let cycles = (elapsed.as_nanos() / cycle.as_nanos()).min(u64::MAX as u128) as u64;
            if clock
                .loop_limit
                .is_some_and(|limit| cycles >= limit.saturating_sub(position.completed_loops))
            {
                position.index = last_timed_frame();
                position.completed_loops = clock.loop_limit.unwrap();
                position.finished = true;
                return position;
            }
            position.completed_loops = position.completed_loops.saturating_add(cycles);
            elapsed = crate::duration_from_nanos(elapsed.as_nanos() % cycle.as_nanos());
        }
        let gap = frames[position.index].gap;
        let last = position.index + 1 == frames.len();
        if elapsed < gap {
            position.elapsed = elapsed;
            let has_later_timed_frame = || {
                frames[position.index + 1..]
                    .iter()
                    .any(|frame| !frame.gap.is_zero())
            };
            let changes_frame = match clock.mode {
                PlaybackMode::Loading => has_later_timed_frame(),
                PlaybackMode::Running => {
                    // Ending the last loop holds its last timed frame, even if
                    // gapless frames follow it.
                    let final_loop = clock
                        .loop_limit
                        .is_some_and(|limit| limit.saturating_sub(position.completed_loops) <= 1);
                    timed_frames > 1 && (!final_loop || has_later_timed_frame())
                }
                PlaybackMode::Stopped => false,
            };
            if changes_frame {
                position.next_frame_in = Some(gap - elapsed);
            }
            return position;
        }
        if clock.mode == PlaybackMode::Loading {
            // Keep the last visible frame as the playhead while waiting.
            // The expired gap lets playback advance as soon as a timed frame
            // arrives.
            let next = position.index + 1;
            let Some(offset) = frames[next..].iter().position(|frame| !frame.gap.is_zero()) else {
                position.elapsed = gap;
                return position;
            };
            elapsed -= gap;
            position.index = next + offset;
            continue;
        }
        if last {
            position.completed_loops = position.completed_loops.saturating_add(1);
            if clock
                .loop_limit
                .is_some_and(|limit| position.completed_loops >= limit)
            {
                position.index = last_timed_frame();
                position.finished = true;
                return position;
            }
        }
        elapsed -= gap;
        position.index = (position.index + 1) % frames.len();
    }
}

fn settle_playback(
    image: &mut StoredImage,
    now: Instant,
) {
    let position = playback_position(&image.frames, image.clock, now);
    image.clock.current = position.index;
    image.clock.settled_at = now;
    image.clock.frame_elapsed = position.elapsed;
    image.clock.completed_loops = position.completed_loops;
    if position.finished {
        image.clock.mode = PlaybackMode::Stopped;
    }
}

fn clamp_elapsed_to_gap(
    image: &mut StoredImage,
    index: usize,
) {
    if index == image.clock.current {
        // A shorter gap may expire now. Time spent in the old gap does not
        // count toward later frames.
        image.clock.frame_elapsed = image.clock.frame_elapsed.min(image.frames[index].gap);
    }
}

fn select_frame(
    image: &mut StoredImage,
    index: usize,
) {
    image.clock.current = index;
    image.clock.frame_elapsed = Duration::ZERO;
    if image.clock.mode == PlaybackMode::Loading {
        normalize_loading_playhead(image);
    }
}

fn normalize_loading_playhead(image: &mut StoredImage) {
    let index = image.clock.current;
    if image.frames[index..]
        .iter()
        .all(|frame| frame.gap.is_zero())
        && let Some(previous) = image.frames[..index]
            .iter()
            .rposition(|frame| !frame.gap.is_zero())
    {
        // Wait on the last timed frame with its gap already expired, so an
        // appended timed frame can play immediately.
        image.clock.current = previous;
        image.clock.frame_elapsed = image.frames[previous].gap;
    }
}

#[derive(Clone, Copy)]
struct Rectangle {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Rectangle {
    fn row_bytes(
        self,
        row: u32,
        image_width: u32,
    ) -> Range<usize> {
        let start = ((self.y + row) as usize * image_width as usize + self.x as usize) * 4;
        start..start + self.width as usize * 4
    }
}

fn validate_rectangle(
    rect: Rectangle,
    width: u32,
    height: u32,
) -> Result<(), KittyAnimationError> {
    if rect.width == 0
        || rect.height == 0
        || rect.x > width
        || rect.y > height
        || rect.width > width - rect.x
        || rect.height > height - rect.y
    {
        return Err(KittyAnimationError::InvalidArgument);
    }
    Ok(())
}

fn rectangles_overlap(
    a: Rectangle,
    b: Rectangle,
) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

fn blend_pixel(
    destination: &mut [u8],
    source: &[u8],
) {
    let source_alpha = u32::from(source[3]);
    let destination_alpha = u32::from(destination[3]);
    let alpha = source_alpha * 255 + destination_alpha * (255 - source_alpha);
    if alpha == 0 {
        destination.fill(0);
        return;
    }
    for channel in 0..3 {
        let color = u32::from(source[channel]) * source_alpha * 255
            + u32::from(destination[channel]) * destination_alpha * (255 - source_alpha);
        destination[channel] = ((color + alpha / 2) / alpha) as u8;
    }
    destination[3] = ((alpha + 127) / 255) as u8;
}

fn compose_pixels(
    destination: &mut [u8],
    width: u32,
    source: &DecodedImage,
    src: Rectangle,
    dst: Rectangle,
    overwrite: bool,
) {
    let source_pixels = &source.frames[0].pixels;
    for row in 0..src.height {
        let source_row = &source_pixels[src.row_bytes(row, source.width)];
        let destination_row = &mut destination[dst.row_bytes(row, width)];
        compose_row(destination_row, source_row, overwrite);
    }
}

fn compose_row(
    destination: &mut [u8],
    source: &[u8],
    overwrite: bool,
) {
    if overwrite {
        destination.copy_from_slice(source);
    } else {
        for (destination, source) in destination
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(source.as_chunks::<4>().0)
        {
            blend_pixel(destination, source);
        }
    }
}

fn frame_pixels_mut(image: &mut DecodedImage) -> &mut [u8] {
    // Kitty keeps playback timing outside the decoded pixel frame.
    image.play_count = None;
    let frame = &mut Arc::make_mut(&mut image.frames)[0];
    frame.delay = Duration::ZERO;
    &mut frame.pixels
}

enum Canvas {
    Frame(DecodedImage),
    Background { width: u32, height: u32, rgba: u32 },
}

struct FrameTarget {
    store: super::KittyPlacementLookup,
    id: u32,
    generation: u64,
    output_bytes: usize,
    index: Option<usize>,
    // Composition preserves the clock. Transmissions settle it at publication.
    gap: Option<Duration>,
}

/// Validated pixel work. Snapshots share pixels until `render` runs.
pub struct KittyFrameEdit {
    target: FrameTarget,
    canvas: Canvas,
    patch: FramePatch,
}

struct FramePatch {
    // None copies a disjoint rectangle within the destination.
    source: Option<DecodedImage>,
    src: Rectangle,
    dst: Rectangle,
    overwrite: bool,
}

/// Completed pixels awaiting publication in the original store.
pub struct RenderedKittyFrame {
    target: FrameTarget,
    image: DecodedImage,
}

impl FramePatch {
    fn apply(
        self,
        image: &mut DecodedImage,
    ) {
        let width = image.width;
        let pixels = frame_pixels_mut(image);
        if let Some(source) = self.source {
            compose_pixels(pixels, width, &source, self.src, self.dst, self.overwrite);
        } else {
            for row in 0..self.src.height {
                let [source_row, destination_row] = pixels
                    .get_disjoint_mut([
                        self.src.row_bytes(row, width),
                        self.dst.row_bytes(row, width),
                    ])
                    .expect("validated disjoint rectangles");
                compose_row(destination_row, source_row, self.overwrite);
            }
        }
    }
}

impl KittyFrameEdit {
    /// Full RGBA allocation needed by `render`, even for a one-pixel edit.
    pub fn output_bytes(&self) -> usize {
        self.target.output_bytes
    }

    /// Allocate, copy and blend pixels without borrowing the store.
    pub fn render(self) -> RenderedKittyFrame {
        let mut image = match self.canvas {
            Canvas::Frame(image) => image,
            Canvas::Background {
                width,
                height,
                rgba,
            } => {
                let pixels = rgba.to_be_bytes().repeat(width as usize * height as usize);
                DecodedImage::single_frame(width, height, pixels)
            }
        };
        self.patch.apply(&mut image);
        RenderedKittyFrame {
            target: self.target,
            image,
        }
    }
}

impl KittyImageStore {
    /// Identify a 1-based frame for deferred commands without retaining pixels.
    pub fn frame_identity(
        &self,
        id: u32,
        number: u32,
    ) -> Option<KittyFrameIdentity> {
        let image = self.images.get(&id)?;
        let index = number.checked_sub(1)? as usize;
        image.frames.get(index).map(|frame| frame.identity)
    }

    /// Sample the shared clock without changing image data or allocating
    /// pixels.
    pub fn presentation(
        &self,
        id: u32,
        now: Instant,
    ) -> Option<KittyPresentation<'_>> {
        let image = self.images.get(&id)?;
        let position = playback_position(&image.frames, image.clock, now);
        let frame = &image.frames[position.index];
        Some(KittyPresentation {
            image: &frame.image,
            revision: frame.revision,
            next_frame_in: position.next_frame_in,
        })
    }

    /// Capture an immutable playback snapshot when `id` has an active animation
    /// timer at `now`. Returns `None` for static or finished animations.
    pub fn animation_snapshot(
        &self,
        id: u32,
        now: Instant,
    ) -> Option<Arc<KittyAnimationSnapshot>> {
        let image = self.images.get(&id)?;
        let position = playback_position(&image.frames, image.clock, now);
        position.next_frame_in?;
        Some(Arc::new(KittyAnimationSnapshot {
            frames: Arc::clone(&image.frames),
            clock: PlaybackClock {
                mode: image.clock.mode,
                current: position.index,
                settled_at: now,
                frame_elapsed: position.elapsed,
                completed_loops: position.completed_loops,
                loop_limit: image.clock.loop_limit,
            },
        }))
    }

    /// Add or edit a fully composed frame. The output frame must fit the byte
    /// limit. An append must also fit within the total storage limit. Failure
    /// leaves both pixels and playback unchanged. At most 4096 frames are
    /// retained.
    ///
    /// `r=0` or a number past the last frame appends, matching Kitty. Other
    /// `r` values edit that 1-based frame. A new frame copies its `c` base at
    /// creation; later edits to the base do not change that copy. The patch
    /// must fit inside the image. The returned number identifies the frame.
    pub fn transmit_frame(
        &mut self,
        id: u32,
        cmd: &FrameTransmitParams,
        patch: DecodedImage,
        max_bytes: usize,
        now: Instant,
    ) -> Result<u32, KittyAnimationError> {
        let edit = self.plan_transmission(id, cmd, patch, max_bytes)?;
        Ok(self.apply_in_place(edit, now))
    }

    /// Validate a transmission and retain only the pixels needed to render it.
    pub fn plan_transmission(
        &self,
        id: u32,
        cmd: &FrameTransmitParams,
        patch: DecodedImage,
        max_bytes: usize,
    ) -> Result<KittyFrameEdit, KittyAnimationError> {
        let image = self
            .images
            .get(&id)
            .ok_or(KittyAnimationError::MissingImage)?;
        let width = image.root().width;
        let height = image.root().height;
        let dst = Rectangle {
            x: cmd.destination_x,
            y: cmd.destination_y,
            width: patch.width,
            height: patch.height,
        };
        validate_rectangle(dst, width, height)?;
        if cmd.blend == FrameBlend::Unsupported || !valid_image(&patch) {
            return Err(KittyAnimationError::InvalidArgument);
        }
        let target = if cmd.frame_number == 0 || cmd.frame_number as usize > image.frames.len() {
            None
        } else {
            Some(frame_index(cmd.frame_number, image.frames.len())?)
        };
        let base = if target.is_none() && cmd.base_frame != 0 {
            Some(
                frame_index(cmd.base_frame, image.frames.len())
                    .map_err(|_| KittyAnimationError::InvalidArgument)?,
            )
        } else {
            None
        };
        let bytes = image.root().byte_len().unwrap_or(usize::MAX);
        if target.is_none() && image.frames.len() >= MAX_FRAMES {
            return Err(KittyAnimationError::StorageLimitExceeded);
        }
        self.check_frame_budget(bytes, target.is_none(), max_bytes)?;
        let src = Rectangle {
            x: 0,
            y: 0,
            width: patch.width,
            height: patch.height,
        };
        let canvas = match target.or(base) {
            Some(index) => Canvas::Frame(image.frames[index].image.clone()),
            None => Canvas::Background {
                width,
                height,
                rgba: cmd.background_rgba,
            },
        };
        let previous = target.map_or(DEFAULT_GAP, |index| image.frames[index].gap);
        Ok(KittyFrameEdit {
            target: FrameTarget {
                store: self.placements.clone(),
                id,
                generation: image.update_generation,
                output_bytes: bytes,
                index: target,
                gap: Some(frame_gap(cmd.gap_ms, previous)),
            },
            canvas,
            patch: FramePatch {
                source: Some(patch),
                src,
                dst,
                overwrite: cmd.blend == FrameBlend::Overwrite,
            },
        })
    }

    // Synchronous callers can reuse unique pixels since the store never
    // leaves their exclusive borrow between validation and publication.
    fn apply_in_place(
        &mut self,
        edit: KittyFrameEdit,
        now: Instant,
    ) -> u32 {
        if let Some(index) = edit.target.index {
            drop(edit.canvas);
            let image = self
                .images
                .get_mut(&edit.target.id)
                .expect("validated image");
            edit.patch
                .apply(&mut Arc::make_mut(&mut image.frames)[index].image);
            self.publish_frame(edit.target, None, now)
        } else {
            let rendered = edit.render();
            self.publish_frame(rendered.target, Some(rendered.image), now)
        }
    }

    /// Recheck the render and append limits before publication.
    /// A different store or a changed animation returns `MissingImage`.
    pub fn commit_frame(
        &mut self,
        rendered: RenderedKittyFrame,
        max_bytes: usize,
        now: Instant,
    ) -> Result<u32, KittyAnimationError> {
        let target = rendered.target;
        if !Arc::ptr_eq(&target.store.0, &self.placements.0)
            || self.image_update_generation(target.id) != target.generation
        {
            return Err(KittyAnimationError::MissingImage);
        }
        self.check_frame_budget(target.output_bytes, target.index.is_none(), max_bytes)?;
        Ok(self.publish_frame(target, Some(rendered.image), now))
    }

    fn check_frame_budget(
        &self,
        output_bytes: usize,
        appending: bool,
        max_bytes: usize,
    ) -> Result<(), KittyAnimationError> {
        if output_bytes > max_bytes
            || (appending && self.used_bytes.saturating_add(output_bytes) > max_bytes)
        {
            return Err(KittyAnimationError::StorageLimitExceeded);
        }
        Ok(())
    }

    fn publish_frame(
        &mut self,
        target: FrameTarget,
        pixels: Option<DecodedImage>,
        now: Instant,
    ) -> u32 {
        let image = self.images.get_mut(&target.id).expect("validated image");
        let revision = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        image.update_generation = revision;
        if target.gap.is_some() {
            settle_playback(image, now);
        }
        let index = if let Some(index) = target.index {
            let frames = Arc::make_mut(&mut image.frames);
            let frame = &mut frames[index];
            if let Some(pixels) = pixels {
                frame.image = pixels;
            }
            frame.revision = revision;
            if let Some(gap) = target.gap {
                frame.gap = gap;
                clamp_elapsed_to_gap(image, index);
            }
            index
        } else {
            let pixels = pixels.expect("appends always render a new frame");
            self.used_bytes += pixels.byte_len().unwrap_or(usize::MAX);
            let frames = Arc::make_mut(&mut image.frames);
            frames.push(AnimationFrame {
                image: pixels,
                gap: target.gap.expect("only transmissions append"),
                revision,
                identity: KittyFrameIdentity(revision),
            });
            frames.len() - 1
        };
        index as u32 + 1
    }

    /// Apply frame selection, timing, playback mode, and loop count.
    /// Frame numbers are 1-based. Zero and missing frame numbers leave the
    /// corresponding setting alone without blocking other controls.
    /// Selecting the current frame preserves its remaining gap.
    /// Stopping freezes the current frame and resets the completed loop count.
    pub fn control_animation(
        &mut self,
        id: u32,
        cmd: &AnimationControlParams,
        now: Instant,
    ) -> Result<(), KittyAnimationError> {
        let image = self
            .images
            .get_mut(&id)
            .ok_or(KittyAnimationError::MissingImage)?;
        let playback = match cmd.playback {
            AnimationPlayback::Unchanged => None,
            AnimationPlayback::Stopped => Some(PlaybackMode::Stopped),
            AnimationPlayback::Loading => Some(PlaybackMode::Loading),
            AnimationPlayback::Running => Some(PlaybackMode::Running),
            AnimationPlayback::Unsupported => return Err(KittyAnimationError::InvalidArgument),
        };
        let selected = frame_index(cmd.current_frame, image.frames.len()).ok();
        let affected = frame_index(cmd.timed_frame, image.frames.len()).ok();
        settle_playback(image, now);
        if let Some(index) = affected {
            let frames = Arc::make_mut(&mut image.frames);
            frames[index].gap = frame_gap(cmd.gap_ms, frames[index].gap);
            clamp_elapsed_to_gap(image, index);
        }
        let entering_loading =
            playback == Some(PlaybackMode::Loading) && image.clock.mode != PlaybackMode::Loading;
        if let Some(mode) = playback {
            if image.clock.mode == PlaybackMode::Stopped || mode == PlaybackMode::Stopped {
                image.clock.frame_elapsed = Duration::ZERO;
            }
            image.clock.mode = mode;
            image.clock.completed_loops = 0;
        }
        if let Some(index) = selected
            && index != image.clock.current
        {
            select_frame(image, index);
        } else if entering_loading {
            normalize_loading_playhead(image);
        }
        if let Some(count) = cmd.loop_count {
            image.clock.loop_limit = (count != 0).then_some(u64::from(count));
        }
        self.mark_image_updated(id);
        Ok(())
    }

    /// Compose two in-bounds, non-overlapping (when on the same frame)
    /// rectangles.
    pub fn compose_frame(
        &mut self,
        id: u32,
        cmd: &FrameComposeParams,
    ) -> Result<(), KittyAnimationError> {
        let edit = self.plan_composition(id, cmd)?;
        self.apply_in_place(edit, Instant::now());
        Ok(())
    }

    /// Validate a composition and snapshot its source and destination.
    pub fn plan_composition(
        &self,
        id: u32,
        cmd: &FrameComposeParams,
    ) -> Result<KittyFrameEdit, KittyAnimationError> {
        let image = self
            .images
            .get(&id)
            .ok_or(KittyAnimationError::MissingImage)?;
        let source = frame_index(cmd.source_frame, image.frames.len())?;
        let destination = frame_index(cmd.destination_frame, image.frames.len())?;
        let width = image.root().width;
        let height = image.root().height;
        let rect_width = if cmd.region_width == 0 {
            width
        } else {
            cmd.region_width
        };
        let rect_height = if cmd.region_height == 0 {
            height
        } else {
            cmd.region_height
        };
        let src = Rectangle {
            x: cmd.source_x,
            y: cmd.source_y,
            width: rect_width,
            height: rect_height,
        };
        let dst = Rectangle {
            x: cmd.destination_x,
            y: cmd.destination_y,
            ..src
        };
        validate_rectangle(src, width, height)?;
        validate_rectangle(dst, width, height)?;
        if source == destination && rectangles_overlap(src, dst) {
            return Err(KittyAnimationError::InvalidArgument);
        }
        Ok(KittyFrameEdit {
            target: FrameTarget {
                store: self.placements.clone(),
                id,
                generation: image.update_generation,
                output_bytes: image.root().byte_len().unwrap_or(usize::MAX),
                index: Some(destination),
                gap: None,
            },
            canvas: Canvas::Frame(image.frames[destination].image.clone()),
            patch: FramePatch {
                source: (source != destination).then(|| image.frames[source].image.clone()),
                src,
                dst,
                overwrite: cmd.overwrite,
            },
        })
    }

    /// Delete a 1-based frame, clamping zero to the root and large numbers to
    /// the last. Lowercase deletion keeps the last frame. Uppercase
    /// deletion removes its image.
    pub fn delete_frame(
        &mut self,
        id: u32,
        number: u32,
        delete_last: bool,
        now: Instant,
    ) -> Result<(), KittyAnimationError> {
        let image = self
            .images
            .get_mut(&id)
            .ok_or(KittyAnimationError::MissingImage)?;
        if image.frames.len() == 1 {
            if delete_last {
                self.remove(id);
            }
            return Ok(());
        }
        settle_playback(image, now);
        let index = (number.saturating_sub(1) as usize).min(image.frames.len() - 1);
        let removed = Arc::make_mut(&mut image.frames).remove(index);
        self.used_bytes -= removed.image.byte_len().unwrap_or(usize::MAX);
        if index < image.clock.current {
            image.clock.current -= 1;
        } else if index == image.clock.current {
            select_frame(image, index.min(image.frames.len() - 1));
        }
        self.mark_image_updated(id);
        Ok(())
    }
}
