#[cfg(feature = "window")]
use std::path::PathBuf;
#[cfg(feature = "window")]
use std::sync::Arc;

#[cfg(feature = "window")]
use image41::background::BackgroundFrame;
#[cfg(feature = "window")]
use image41::background::BackgroundPlayback;
use utils41::Instant;

use super::alpha::SurfaceAlpha;
#[cfg(feature = "window")]
use super::images::paint_scaled_wallpaper;
#[cfg(feature = "window")]
use super::images::{
    self,
};

#[cfg(feature = "window")]
pub(super) struct CachedBackground {
    path: PathBuf,
    playback: BackgroundPlayback,
    // Keep one frame for repainting at a new size or over a new backing.
    // This owned frame can outlive its slot in the shared decoder.
    frame: Option<Arc<BackgroundFrame>>,
    sequence: u64,
    dim: f32,
    startup: bool,
    scaled: ScaledWallpaper,
}

// One composited surface per software presenter. A 3840x2160 surface fits.
#[cfg(feature = "window")]
const MAX_SCALED_WALLPAPER_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq)]
#[cfg(feature = "window")]
struct WallpaperKey {
    sequence: u64,
    width: usize,
    height: usize,
    dim: f32,
    backing: u32,
    surface_alpha: SurfaceAlpha,
}

#[derive(Default)]
#[cfg(feature = "window")]
struct ScaledWallpaper {
    key: Option<WallpaperKey>,
    pixels: Box<[u32]>,
}

#[cfg(feature = "window")]
impl ScaledWallpaper {
    fn store(
        &mut self,
        key: WallpaperKey,
        pixels: &[u32],
    ) {
        if size_of_val(pixels) > MAX_SCALED_WALLPAPER_BYTES {
            *self = Self::default();
            return;
        }
        if self.pixels.len() != pixels.len() {
            // Release the old surface before allocating at the new size.
            self.pixels = Box::default();
            self.pixels = pixels.into();
        } else {
            self.pixels.copy_from_slice(pixels);
        }
        self.key = Some(key);
    }
}

#[cfg(feature = "window")]
fn paint_live_wallpaper(
    scaled: &mut ScaledWallpaper,
    buffer: &mut [u32],
    frame: &BackgroundFrame,
    key: WallpaperKey,
) -> bool {
    if scaled.key == Some(key) {
        buffer.copy_from_slice(&scaled.pixels);
        return true;
    }

    buffer.fill(key.backing);
    let painted = paint_scaled_wallpaper(
        buffer,
        key.width,
        key.height,
        frame,
        key.dim,
        key.surface_alpha,
    );
    if painted {
        scaled.store(key, buffer);
    } else {
        *scaled = ScaledWallpaper::default();
    }
    painted
}

#[cfg(feature = "window")]
impl CachedBackground {
    fn set_dim(
        &mut self,
        dim: f32,
    ) {
        self.dim = dim;
        self.startup = false;
        self.playback.set_active(dim != 0.0);
        if dim == 0.0 {
            self.scaled = ScaledWallpaper::default();
        }
    }

    fn paint(
        &mut self,
        buffer: &mut [u32],
        width: usize,
        height: usize,
        backing: u32,
        surface_alpha: SurfaceAlpha,
        now: Instant,
    ) -> (bool, Option<Instant>) {
        if self.dim == 0.0 {
            buffer.fill(backing);
            return (false, None);
        }
        if self.startup {
            buffer.fill(backing);
            // The window thread must not wait on decoder state or request
            // animation redraws while the compositor is configuring the window.
            if self.frame.is_none() {
                self.frame = self.playback.snapshot();
            }
            let painted = self.frame.as_ref().is_some_and(|frame| {
                images::paint_startup_preview(buffer, width, height, frame, self.dim, surface_alpha)
            });
            return (painted, None);
        }
        let advanced = self
            .playback
            .advance_numbered()
            .map(|(sequence, frame)| (sequence, Arc::clone(&frame)));
        if let Some((sequence, frame)) = advanced {
            self.sequence = sequence;
            self.frame = Some(frame);
        } else if self.playback.last_sequence() == 0 && !self.playback.is_usable() {
            self.frame = None;
            self.scaled = ScaledWallpaper::default();
            buffer.fill(backing);
            return (false, None);
        }
        let has_wallpaper = if let Some(frame) = &self.frame {
            // The cache is scoped to one playback. Its sequence identifies the
            // held frame without keeping another decoder slot pinned.
            paint_live_wallpaper(
                &mut self.scaled,
                buffer,
                frame,
                WallpaperKey {
                    sequence: self.sequence,
                    width,
                    height,
                    dim: self.dim,
                    backing,
                    surface_alpha,
                },
            )
        } else {
            buffer.fill(backing);
            false
        };
        let deadline = self.playback.next_frame_in().map(|delay| now + delay);
        (has_wallpaper, deadline)
    }
}

pub(super) fn paint_background(
    background: Option<&mut CachedBackground>,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    backing: u32,
    surface_alpha: SurfaceAlpha,
    now: Instant,
) -> (bool, Option<Instant>) {
    #[cfg(feature = "window")]
    if let Some(background) = background {
        return background.paint(buffer, width, height, backing, surface_alpha, now);
    }
    #[cfg(not(feature = "window"))]
    let _ = (background, width, height, surface_alpha, now);
    buffer.fill(backing);
    (false, None)
}

/// Composite the already-selected wallpaper frame over a pane sub-rectangle
/// with its own backing color.
pub(super) fn paint_background_rect(
    background: Option<&CachedBackground>,
    buffer: &mut [u32],
    surface_size: (usize, usize),
    pane_rect: (usize, usize, usize, usize),
    backing: u32,
    surface_alpha: SurfaceAlpha,
) -> bool {
    buffer.fill(backing);
    #[cfg(feature = "window")]
    if let Some(background) = background {
        if background.dim == 0.0 {
            return false;
        }
        if let Some(frame) = &background.frame {
            return if background.startup {
                images::paint_startup_preview_rect(
                    buffer,
                    surface_size,
                    pane_rect,
                    frame,
                    background.dim,
                    surface_alpha,
                )
            } else {
                images::paint_scaled_wallpaper_rect(
                    buffer,
                    surface_size,
                    pane_rect,
                    frame,
                    background.dim,
                    surface_alpha,
                )
            };
        }
    }
    #[cfg(not(feature = "window"))]
    let _ = (background, surface_size, pane_rect, surface_alpha);
    false
}

#[cfg(not(feature = "window"))]
pub(super) enum CachedBackground {}

#[cfg(feature = "window")]
impl super::Painter {
    /// Hold one frame until the GPU takes over or the software loop calls
    /// `set_background` to start the animation clock.
    pub fn set_startup_background(
        &mut self,
        path: PathBuf,
        dim: f32,
        mut playback: BackgroundPlayback,
        frame: Option<Arc<BackgroundFrame>>,
    ) {
        let dim = dim.clamp(0.0, 1.0);
        playback.set_active(false);
        self.background = Some(CachedBackground {
            path,
            sequence: playback.last_sequence(),
            playback,
            frame,
            dim,
            startup: true,
            scaled: ScaledWallpaper::default(),
        });
    }

    pub fn set_background(
        &mut self,
        background: Option<(PathBuf, Option<BackgroundPlayback>)>,
        dim: f32,
        replace: bool,
    ) {
        let dim = dim.clamp(0.0, 1.0);
        if !replace
            && let Some(current) = &mut self.background
            && background
                .as_ref()
                .is_some_and(|(path, _)| *path == current.path)
            && current.playback.is_usable()
        {
            current.set_dim(dim);
            return;
        }
        self.background = background.and_then(|(path, playback)| {
            let mut playback = playback?;
            playback.set_active(dim != 0.0);
            Some(CachedBackground {
                path,
                sequence: playback.last_sequence(),
                playback,
                frame: None,
                dim,
                startup: false,
                scaled: ScaledWallpaper::default(),
            })
        });
    }

    pub fn set_prepared_background(
        &mut self,
        path: PathBuf,
        dim: f32,
        mut playback: BackgroundPlayback,
        first: Arc<BackgroundFrame>,
        replace: bool,
    ) {
        let dim = dim.clamp(0.0, 1.0);
        if !replace
            && let Some(current) = self.background.as_mut()
            && current.path == path
            && current.playback.is_usable()
        {
            current.set_dim(dim);
            return;
        }
        playback.set_active(dim != 0.0);
        self.background = Some(CachedBackground {
            path,
            sequence: playback.last_sequence(),
            playback,
            frame: Some(first),
            dim,
            startup: false,
            scaled: ScaledWallpaper::default(),
        });
    }
}

#[cfg(all(test, feature = "window"))]
mod tests {
    use super::*;

    #[test]
    fn scaled_wallpaper_uses_the_frame_sequence_dimensions_dimming_and_backing() {
        let frame = BackgroundFrame {
            known_opaque: false,
            width: 2,
            height: 1,
            pixels: vec![255, 0, 0, 128, 0, 0, 0, 0],
            delay: None,
        };
        let next = BackgroundFrame {
            pixels: vec![0, 255, 0, 128, 0, 0, 0, 0],
            ..frame
        };
        let key = WallpaperKey {
            sequence: 1,
            width: 2,
            height: 1,
            dim: 0.5,
            backing: 0x0000ff,
            surface_alpha: SurfaceAlpha::Opaque,
        };
        for (changed, source) in [
            (WallpaperKey { sequence: 2, ..key }, &next),
            (WallpaperKey { width: 3, ..key }, &frame),
            (WallpaperKey { height: 2, ..key }, &frame),
            (
                WallpaperKey {
                    width: 1,
                    height: 2,
                    ..key
                },
                &frame,
            ),
            (WallpaperKey { dim: 1.0, ..key }, &frame),
            (
                WallpaperKey {
                    backing: 0xffffff,
                    ..key
                },
                &frame,
            ),
            (
                WallpaperKey {
                    surface_alpha: SurfaceAlpha::Premultiplied(128),
                    backing: SurfaceAlpha::Premultiplied(128)
                        .pack_premultiplied(palette::Srgb::new(0, 0, 255), 128),
                    ..key
                },
                &frame,
            ),
        ] {
            let mut scaled = ScaledWallpaper::default();
            let mut first = [0; 2];
            assert!(paint_live_wallpaper(&mut scaled, &mut first, &frame, key));
            assert_eq!(first, [0x40007f, 0x0000ff]);
            let mut warm = [0xff00ff; 2];
            assert!(paint_live_wallpaper(&mut scaled, &mut warm, &frame, key));
            assert_eq!(warm, first);

            let mut expected = vec![changed.backing; changed.width * changed.height];
            paint_scaled_wallpaper(
                &mut expected,
                changed.width,
                changed.height,
                source,
                changed.dim,
                changed.surface_alpha,
            );
            assert_ne!(expected, first);
            let mut redrawn = vec![0; expected.len()];
            assert!(paint_live_wallpaper(
                &mut scaled,
                &mut redrawn,
                source,
                changed
            ));
            assert_eq!(redrawn, expected);
        }
    }

    #[test]
    fn scaled_wallpaper_drops_the_previous_surface_when_the_window_exceeds_the_limit() {
        let mut scaled = ScaledWallpaper::default();
        let key = WallpaperKey {
            sequence: 1,
            width: 2,
            height: 1,
            dim: 1.0,
            backing: 0,
            surface_alpha: SurfaceAlpha::Opaque,
        };
        scaled.store(key, &[0; 2]);
        let width = 4097;
        let height = 2048;
        let pixels = vec![0; width * height];
        scaled.store(
            WallpaperKey {
                width,
                height,
                ..key
            },
            &pixels,
        );
        assert!(scaled.key.is_none());
        assert!(scaled.pixels.is_empty());
    }

    #[test]
    fn startup_paints_the_preview_until_playback_supplies_pixels() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../resources/icon.png");
        let playback = BackgroundPlayback::open_with_activity(&path, false, false).unwrap();
        let mut background = CachedBackground {
            path,
            sequence: playback.last_sequence(),
            playback,
            frame: Some(Arc::new(BackgroundFrame {
                known_opaque: false,
                width: 4,
                height: 1,
                pixels: vec![
                    0, 0, 0, 255, 200, 100, 40, 255, 120, 40, 20, 255, 0, 0, 0, 255,
                ],
                delay: None,
            })),
            dim: 0.5,
            startup: true,
            scaled: ScaledWallpaper::default(),
        };
        let mut buffer = [0; 2];
        assert_eq!(
            background.paint(&mut buffer, 2, 1, 0, SurfaceAlpha::Opaque, Instant::now()),
            (true, None)
        );
        assert_eq!(buffer, [0x643214, 0x3c140a]);
        assert!(background.scaled.key.is_none());
        let live = background.playback.clone().first_frame().unwrap();
        background.set_dim(0.5);
        assert!(
            background
                .paint(&mut buffer, 2, 1, 0, SurfaceAlpha::Opaque, Instant::now())
                .0
        );
        assert!(Arc::ptr_eq(background.frame.as_ref().unwrap(), &live));
        assert_eq!(background.scaled.pixels.as_ref(), &buffer);
    }

    #[cfg(feature = "oxideav")]
    #[test]
    fn hidden_wallpaper_retains_frame_without_scheduling_redraw() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../image41/tests/fixtures/vp8-25fps.webm");
        let mut playback = BackgroundPlayback::open_with_activity(&path, false, false).unwrap();
        let first = playback.first_frame().unwrap();
        let mut background = CachedBackground {
            path,
            sequence: playback.last_sequence(),
            playback,
            frame: Some(first.clone()),
            dim: 0.0,
            startup: false,
            scaled: ScaledWallpaper::default(),
        };
        let mut buffer = [0; 1];
        assert_eq!(
            background.paint(&mut buffer, 1, 1, 0, SurfaceAlpha::Opaque, Instant::now()),
            (false, None)
        );
        assert!(Arc::ptr_eq(background.frame.as_ref().unwrap(), &first));
        background.set_dim(f32::EPSILON / 2.0);
        let (visible, deadline) =
            background.paint(&mut buffer, 1, 1, 0, SurfaceAlpha::Opaque, Instant::now());
        assert!(visible);
        assert!(deadline.is_some());
        background.set_dim(0.0);
        assert_eq!(
            background.paint(&mut buffer, 1, 1, 0, SurfaceAlpha::Opaque, Instant::now()),
            (false, None)
        );
        assert_eq!(buffer, [0]);
        assert!(background.scaled.pixels.is_empty());
    }

    #[cfg(all(feature = "oxideav", feature = "window"))]
    #[test]
    fn background_only_paint_requests_redraw_only_after_preview() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../image41/tests/fixtures/vp8-25fps.webm");
        let mut playback = BackgroundPlayback::open_with_activity(&path, false, false).unwrap();
        let first = playback.first_frame().unwrap();
        let mut background = CachedBackground {
            path,
            sequence: playback.last_sequence(),
            playback,
            frame: Some(first),
            dim: 1.0,
            startup: true,
            scaled: ScaledWallpaper::default(),
        };
        let mut buffer = vec![0; 16 * 16];
        assert_eq!(
            paint_background(
                Some(&mut background),
                &mut buffer,
                16,
                16,
                0,
                SurfaceAlpha::Opaque,
                Instant::now()
            ),
            (true, None)
        );
        background.set_dim(1.0);
        let (painted, deadline) = paint_background(
            Some(&mut background),
            &mut buffer,
            16,
            16,
            0,
            SurfaceAlpha::Opaque,
            Instant::now(),
        );
        assert!(painted);
        assert!(deadline.is_some());
    }
}
