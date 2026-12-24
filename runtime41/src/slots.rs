use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// A fixed number of slots that can be reserved without blocking.
pub struct BoundedSlots {
    limit: usize,
    active: AtomicUsize,
}

impl BoundedSlots {
    pub const fn new(limit: usize) -> Self {
        Self {
            limit,
            active: AtomicUsize::new(0),
        }
    }

    /// Reserve a slot while borrowing this counter.
    pub fn try_acquire(&self) -> Option<SlotPermit<'_>> {
        self.reserve().then(|| SlotPermit(Slots::Borrowed(self)))
    }

    /// Reserve a slot and keep the counter alive independently of the caller.
    pub fn try_acquire_owned(self: &Arc<Self>) -> Option<SlotPermit<'static>> {
        self.reserve()
            .then(|| SlotPermit(Slots::Shared(self.clone())))
    }

    pub fn has_active(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }

    fn reserve(&self) -> bool {
        self.active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < self.limit).then(|| active + 1)
            })
            .is_ok()
    }
}

enum Slots<'a> {
    Borrowed(&'a BoundedSlots),
    Shared(Arc<BoundedSlots>),
}

/// Releases its slot when dropped.
#[must_use = "dropping the permit releases its slot"]
pub struct SlotPermit<'a>(Slots<'a>);

impl Drop for SlotPermit<'_> {
    fn drop(&mut self) {
        let slots = match &self.0 {
            Slots::Borrowed(slots) => *slots,
            Slots::Shared(slots) => slots,
        };
        slots.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[test]
fn borrowed_and_owned_permits_share_capacity() {
    let slots = Arc::new(BoundedSlots::new(2));
    assert!(!slots.has_active());
    let borrowed = slots.try_acquire().unwrap();
    let owned = slots.try_acquire_owned().unwrap();
    assert!(slots.has_active());
    assert!(slots.try_acquire().is_none());
    drop(borrowed);
    assert!(slots.try_acquire().is_some());
    drop(owned);
    assert!(!slots.has_active());

    let owned = slots.try_acquire_owned().unwrap();
    let counter = Arc::downgrade(&slots);
    drop(slots);
    assert!(counter.upgrade().is_some());
    drop(owned);
    assert!(counter.upgrade().is_none());
}
