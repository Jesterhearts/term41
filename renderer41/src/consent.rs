use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use utils41::Instant;

use crate::layout::FrameLayout;

#[derive(Clone, Copy, PartialEq)]
pub struct ConsentGeometry {
    pub cell: (f32, f32),
    pub surface: (f32, f32),
    pub tab_bar_h: f32,
}

impl ConsentGeometry {
    pub fn from_layout(
        layout: &FrameLayout,
        surface: (f32, f32),
    ) -> Self {
        Self {
            cell: (layout.cell_w, layout.cell_h),
            surface,
            tab_bar_h: layout.tab_bar_h,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ConsentPresentation<Geometry = ConsentGeometry>(
    Arc<Mutex<Option<(Geometry, Instant)>>>,
);

impl<Geometry> Default for ConsentPresentation<Geometry> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<Geometry: Copy + PartialEq> ConsentPresentation<Geometry> {
    /// Give a changed prompt a new acknowledgment so frames in flight can only
    /// acknowledge the prompt they captured.
    pub(crate) fn invalidate(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }

    pub(crate) fn acknowledge(
        &self,
        geometry: Geometry,
        fully_visible: bool,
        now: Instant,
    ) {
        let mut presented = self.0.lock().unwrap();
        if !fully_visible {
            *presented = None;
        } else if presented.is_none_or(|(previous, _)| previous != geometry) {
            *presented = Some((geometry, now));
        }
    }

    pub(crate) fn is_presented_at(
        &self,
        geometry: Geometry,
    ) -> bool {
        self.0
            .lock()
            .unwrap()
            .is_some_and(|(previous, _)| previous == geometry)
    }

    pub(crate) fn visible_for(
        &self,
        geometry: Geometry,
        now: Instant,
    ) -> Option<Duration> {
        self.0
            .lock()
            .unwrap()
            .filter(|(previous, _)| *previous == geometry)
            .map(|(_, first)| now.saturating_duration_since(first))
    }
}
