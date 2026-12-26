//! Physical-pixel rectangle for an embedded terminal view.

/// A physical-pixel rectangle inside a host surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ViewRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl ViewRect {
    pub const fn new(
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn from_size(
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn contains_point(
        self,
        x: f64,
        y: f64,
    ) -> bool {
        (f64::from(self.x)..f64::from(self.right())).contains(&x)
            && (f64::from(self.y)..f64::from(self.bottom())).contains(&y)
    }

    /// Translate host-surface coordinates into coordinates relative to this
    /// rectangle's origin.
    pub fn local_point(
        self,
        x: f64,
        y: f64,
    ) -> (f64, f64) {
        (x - f64::from(self.x), y - f64::from(self.y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_point_uses_half_open_bounds() {
        let rect = ViewRect::new(10, 20, 30, 40);
        assert!(rect.contains_point(10.0, 20.0));
        assert!(rect.contains_point(39.9, 59.9));
        assert!(!rect.contains_point(9.9, 20.0));
        assert!(!rect.contains_point(40.0, 20.0));
        assert!(!rect.contains_point(10.0, 60.0));
        assert_eq!(rect.local_point(15.0, 27.5), (5.0, 7.5));
    }
}
