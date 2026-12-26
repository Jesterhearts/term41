use palette::Srgb;
use renderer41::paint::scale_alpha;

/// Destination pixel encoding and default background opacity for software
/// frames.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum SurfaceAlpha {
    /// Opaque `0x00RRGGBB` frame buffer (matches `softbuffer` and `web41`).
    #[default]
    Opaque,
    /// Premultiplied `0xAARRGGBB` frame buffer for translucent windows
    /// (`bg_alpha < 255`).
    Premultiplied(u8),
}

impl SurfaceAlpha {
    pub(super) fn from_opacity(opacity: f32) -> Self {
        let clamped = if opacity.is_finite() {
            opacity.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let alpha = (clamped * 255.0) as u8;
        if alpha == 255 {
            Self::Opaque
        } else {
            Self::Premultiplied(alpha)
        }
    }

    pub(super) fn bg_alpha(self) -> u8 {
        match self {
            Self::Opaque => 255,
            Self::Premultiplied(alpha) => alpha,
        }
    }

    pub(super) fn is_translucent(self) -> bool {
        matches!(self, Self::Premultiplied(_))
    }

    pub(super) fn pack_opaque(
        self,
        color: Srgb<u8>,
    ) -> u32 {
        let rgb = pack_rgb_channels(color.red, color.green, color.blue);
        match self {
            Self::Opaque => rgb,
            Self::Premultiplied(_) => 0xFF00_0000 | rgb,
        }
    }

    /// Pack a color and alpha as a surface pixel. In translucent mode, RGB is
    /// premultiplied by `alpha` and stored in `0xAARRGGBB`.
    pub(super) fn pack_premultiplied(
        self,
        color: Srgb<u8>,
        alpha: u8,
    ) -> u32 {
        match self {
            Self::Opaque => pack_rgb_channels(color.red, color.green, color.blue),
            Self::Premultiplied(_) => pack_argb(
                scale_alpha(color.red, alpha),
                scale_alpha(color.green, alpha),
                scale_alpha(color.blue, alpha),
                alpha,
            ),
        }
    }

    /// Composite a straight-alpha source pixel over `dst`.
    pub(super) fn blend_rgba_over(
        self,
        dst: u32,
        r: u8,
        g: u8,
        b: u8,
        a: u8,
    ) -> u32 {
        if a == 255 {
            return self.pack_opaque(Srgb::new(r, g, b));
        }
        if a == 0 {
            return dst;
        }
        let alpha = u32::from(a);
        let inv = 255 - alpha;
        let dr = (dst >> 16) & 0xff;
        let dg = (dst >> 8) & 0xff;
        let db = dst & 0xff;
        let out_r = (u32::from(r) * alpha + dr * inv + 127) / 255;
        let out_g = (u32::from(g) * alpha + dg * inv + 127) / 255;
        let out_b = (u32::from(b) * alpha + db * inv + 127) / 255;
        match self {
            Self::Opaque => (out_r << 16) | (out_g << 8) | out_b,
            Self::Premultiplied(_) => {
                let da = (dst >> 24) & 0xff;
                let out_a = (alpha + (da * inv + 127) / 255).min(255);
                (out_a << 24) | (out_r.min(255) << 16) | (out_g.min(255) << 8) | out_b.min(255)
            }
        }
    }

    /// Composite a premultiplied-alpha source pixel over `dst`.
    pub(super) fn blend_premultiplied_over(
        self,
        dst: u32,
        r: u8,
        g: u8,
        b: u8,
        a: u8,
    ) -> u32 {
        let inv = 255 - u32::from(a);
        let out_r = u32::from(r) + ((dst >> 16) & 0xff) * inv / 255;
        let out_g = u32::from(g) + ((dst >> 8) & 0xff) * inv / 255;
        let out_b = u32::from(b) + (dst & 0xff) * inv / 255;
        match self {
            Self::Opaque => (out_r << 16) | (out_g << 8) | out_b,
            Self::Premultiplied(_) => {
                let da = (dst >> 24) & 0xff;
                let out_a = (u32::from(a) + (da * inv + 127) / 255).min(255);
                (out_a << 24) | (out_r.min(255) << 16) | (out_g.min(255) << 8) | out_b.min(255)
            }
        }
    }

    /// Composite a wallpaper pixel over the cleared surface base, matching the
    /// hardware renderer's `Constant(bg_alpha)` + `OneMinusSrcAlpha` blend so
    /// window opacity is applied once to the wallpaper-plus-base composition.
    #[cfg(any(feature = "window", test))]
    pub(super) fn blend_wallpaper_over(
        self,
        dst: u32,
        r: u8,
        g: u8,
        b: u8,
        a: u8,
    ) -> u32 {
        match self {
            Self::Opaque => self.blend_rgba_over(dst, r, g, b, a),
            Self::Premultiplied(bg_alpha) => {
                if a == 0 {
                    return dst;
                }
                // Premultiply the dimmed wallpaper texel, then scale by window
                // opacity while masking the already-scaled destination base by
                // `(1 - src_a)`.
                let src_r = scale_alpha(scale_alpha(r, a), bg_alpha);
                let src_g = scale_alpha(scale_alpha(g, a), bg_alpha);
                let src_b = scale_alpha(scale_alpha(b, a), bg_alpha);
                let src_a = scale_alpha(a, bg_alpha);
                let inv = 255 - a;
                let dr = ((dst >> 16) & 0xff) as u8;
                let dg = ((dst >> 8) & 0xff) as u8;
                let db = (dst & 0xff) as u8;
                let da = ((dst >> 24) & 0xff) as u8;
                pack_argb(
                    src_r.saturating_add(scale_alpha(dr, inv)),
                    src_g.saturating_add(scale_alpha(dg, inv)),
                    src_b.saturating_add(scale_alpha(db, inv)),
                    src_a.saturating_add(scale_alpha(da, inv)),
                )
            }
        }
    }
}

fn pack_rgb_channels(
    r: u8,
    g: u8,
    b: u8,
) -> u32 {
    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

fn pack_argb(
    r: u8,
    g: u8,
    b: u8,
    a: u8,
) -> u32 {
    (u32::from(a) << 24) | pack_rgb_channels(r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opacity_maps_unit_and_non_finite_values_to_opaque_and_fractional_to_premultiplied() {
        assert_eq!(SurfaceAlpha::from_opacity(1.0), SurfaceAlpha::Opaque);
        assert_eq!(SurfaceAlpha::from_opacity(1.5), SurfaceAlpha::Opaque);
        assert_eq!(SurfaceAlpha::from_opacity(f32::NAN), SurfaceAlpha::Opaque);
        assert_eq!(
            SurfaceAlpha::from_opacity(0.0),
            SurfaceAlpha::Premultiplied(0)
        );
        assert_eq!(
            SurfaceAlpha::from_opacity(-0.5),
            SurfaceAlpha::Premultiplied(0)
        );
        assert_eq!(
            SurfaceAlpha::from_opacity(0.5),
            SurfaceAlpha::Premultiplied(127)
        );
    }

    #[test]
    fn premultiplied_source_over_updates_rgb_and_destination_alpha() {
        let mode = SurfaceAlpha::Premultiplied(128);
        let base = mode.pack_premultiplied(Srgb::new(0, 0, 255), 128);
        assert_eq!(base, 0x8000_0080);

        // Opaque red glyph over translucent blue base becomes fully opaque red.
        assert_eq!(mode.blend_rgba_over(base, 255, 0, 0, 255), 0xFFFF_0000);

        // Half-alpha red over half-alpha blue yields alpha = 128 + 128 * 127 /
        // 255 = 192.
        let blended = mode.blend_rgba_over(base, 255, 0, 0, 128);
        assert_eq!(blended >> 24, 192);
        assert_eq!((blended >> 16) & 0xff, 128);
        assert_eq!(blended & 0xff, 64);
    }

    #[test]
    fn wallpaper_compositing_applies_window_opacity_once() {
        let mode = SurfaceAlpha::Premultiplied(128);
        let base = mode.pack_premultiplied(Srgb::new(0, 0, 255), 128);
        // Opaque red wallpaper at window opacity 128 replaces the base color
        // while keeping window opacity 128.
        let opaque_wp = mode.blend_wallpaper_over(base, 255, 0, 0, 255);
        assert_eq!(opaque_wp, 0x8080_0000);

        // Transparent wallpaper pixel leaves the translucent base untouched.
        assert_eq!(mode.blend_wallpaper_over(base, 255, 0, 0, 0), base);

        // Half-transparent wallpaper blends over the base and still ends at
        // window alpha ~128 (not double-applied).
        let half_wp = mode.blend_wallpaper_over(base, 255, 0, 0, 128);
        assert!((127..=129).contains(&(half_wp >> 24)));
        assert!((63..=65).contains(&((half_wp >> 16) & 0xff)));
        assert!((63..=65).contains(&(half_wp & 0xff)));
    }
}
