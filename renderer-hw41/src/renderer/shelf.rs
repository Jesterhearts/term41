//! Shelf-based rectangle packer shared by the glyph and image atlases.
//!
//! A "shelf" is a horizontal row of fixed height within one layer of the
//! atlas. Rectangles are packed left-to-right into shelves whose height
//! matches the first allocation on them; taller rectangles open new shelves.
//! Freed sub-rectangles within a shelf go on a per-shelf free list so that
//! space vacated by LRU eviction can be recycled.

/// A shelf-based rectangle packer.
pub struct ShelfPacker {
    width: u32,
    height: u32,
    shelves: Vec<Shelf>,
}

/// The region granted for one allocation. Its `y` identifies the shelf
/// even when earlier shelves are removed.
#[derive(Clone, Copy)]
pub struct Allocation {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

struct Shelf {
    y: u32,
    height: u32,
    cursor_x: u32,
    live_allocations: usize,
    /// Freed sub-rectangles on this shelf: (x, width). Each entry spans the
    /// full shelf height.
    free: Vec<(u32, u32)>,
}

impl ShelfPacker {
    pub fn new(size: u32) -> Self {
        Self::new_rect(size, size)
    }

    pub fn new_rect(
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            width,
            height,
            shelves: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.shelves.is_empty()
    }

    /// Try to allocate a `width x height` rectangle. Returns `None` if the
    /// rectangle is larger than the atlas, or if no shelf can fit it.
    pub fn allocate(
        &mut self,
        width: u32,
        height: u32,
    ) -> Option<Allocation> {
        if width == 0 || height == 0 || width > self.width || height > self.height {
            return None;
        }

        if let Some(alloc) = pack_in_existing_shelf(&mut self.shelves, self.width, width, height) {
            return Some(alloc);
        }

        open_new_shelf(&mut self.shelves, self.height, width, height)
    }

    /// Return an allocation's region to its shelf's free list. Safe to call
    /// on any `Allocation` produced by this packer; double-freeing is not
    /// checked - callers must ensure each allocation is freed at most once.
    pub fn free(
        &mut self,
        alloc: &Allocation,
    ) {
        let index = self
            .shelves
            .binary_search_by_key(&alloc.y, |s| s.y)
            .unwrap();
        let shelf = &mut self.shelves[index];
        shelf.live_allocations -= 1;
        if shelf.live_allocations == 0 {
            self.shelves.remove(index);
        } else {
            shelf.free.push((alloc.x, alloc.width));
        }
    }
}

fn pack_in_existing_shelf(
    shelves: &mut [Shelf],
    size: u32,
    width: u32,
    height: u32,
) -> Option<Allocation> {
    for shelf in shelves {
        if height > shelf.height {
            continue;
        }
        if let Some(pos) = shelf.free.iter().position(|&(_, w)| w >= width) {
            let (fx, fw) = shelf.free.swap_remove(pos);
            if fw > width {
                shelf.free.push((fx + width, fw - width));
            }
            shelf.live_allocations += 1;
            return Some(Allocation {
                x: fx,
                y: shelf.y,
                width,
                height,
            });
        }
        if width <= size - shelf.cursor_x {
            let x = shelf.cursor_x;
            shelf.cursor_x += width;
            shelf.live_allocations += 1;
            return Some(Allocation {
                x,
                y: shelf.y,
                width,
                height,
            });
        }
    }
    None
}

fn open_new_shelf(
    shelves: &mut Vec<Shelf>,
    size: u32,
    width: u32,
    height: u32,
) -> Option<Allocation> {
    let mut index = 0;
    let mut y = 0;
    for shelf in shelves.iter() {
        if height <= shelf.y - y {
            break;
        }
        y = shelf.y + shelf.height;
        index += 1;
    }
    if height > size - y {
        return None;
    }

    shelves.insert(
        index,
        Shelf {
            y,
            height,
            cursor_x: width,
            live_allocations: 1,
            free: Vec::new(),
        },
    );
    Some(Allocation {
        x: 0,
        y,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_shelf_opens_at_y_zero() {
        let mut packer = ShelfPacker::new(1024);
        let alloc = packer.allocate(10, 20).unwrap();
        assert_eq!((alloc.x, alloc.y), (0, 0));
    }

    #[test]
    fn same_height_rects_share_shelf() {
        let mut packer = ShelfPacker::new(1024);
        let a = packer.allocate(10, 20).unwrap();
        let b = packer.allocate(15, 20).unwrap();
        assert_eq!(a.y, b.y);
        assert_eq!((b.x, b.y), (10, 0));
    }

    #[test]
    fn taller_rect_opens_new_shelf() {
        let mut packer = ShelfPacker::new(1024);
        let _ = packer.allocate(10, 20).unwrap();
        let tall = packer.allocate(10, 30).unwrap();
        assert_eq!(tall.y, 20);
    }

    #[test]
    fn oversized_rect_returns_none() {
        let mut packer = ShelfPacker::new(256);
        assert!(packer.allocate(300, 10).is_none());
        assert!(packer.allocate(10, 300).is_none());
    }

    #[test]
    fn exhausted_packer_returns_none() {
        let mut packer = ShelfPacker::new(256);
        // Fill the whole atlas with one shelf that covers every pixel.
        let _ = packer.allocate(256, 256).unwrap();
        assert!(packer.allocate(1, 1).is_none());
    }

    #[test]
    fn free_region_is_reused() {
        let mut packer = ShelfPacker::new(1024);
        let a = packer.allocate(10, 20).unwrap();
        let _b = packer.allocate(10, 20).unwrap();
        packer.free(&a);
        let c = packer.allocate(10, 20).unwrap();
        assert_eq!((c.x, c.y), (a.x, a.y));
    }

    #[test]
    fn free_slot_wider_than_request_leaves_remainder() {
        let mut packer = ShelfPacker::new(1024);
        let a = packer.allocate(30, 20).unwrap();
        let _b = packer.allocate(10, 20).unwrap();
        packer.free(&a);
        // Take a portion - the rest should stay on the free list.
        let c = packer.allocate(10, 20).unwrap();
        assert_eq!((c.x, c.width), (a.x, 10));
        let d = packer.allocate(20, 20).unwrap();
        assert_eq!((d.x, d.width), (a.x + 10, 20));
    }

    #[test]
    fn adjacent_empty_shelves_make_room_for_taller_tiles() {
        let mut packer = ShelfPacker::new(16);
        let top = packer.allocate(16, 4).unwrap();
        let middle = packer.allocate(16, 4).unwrap();
        let bottom = packer.allocate(16, 8).unwrap();
        packer.free(&top);
        assert!(packer.allocate(16, 8).is_none());
        packer.free(&middle);
        let replacement = packer.allocate(16, 8).unwrap();
        assert_eq!(replacement.y, 0);
        packer.free(&bottom);
        packer.free(&replacement);
        assert_eq!(packer.allocate(16, 16).unwrap().y, 0);
    }
}
