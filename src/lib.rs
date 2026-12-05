//! Lock-free fixed-size slab allocator.
//! Atomic bitmap allocation avoids Treiber-stack ABA; zero runtime dependencies.
//! no_std compatible.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

const OBJECTS_PER_SLAB: usize = 1024;
const STORAGE_BYTES: usize = OBJECTS_PER_SLAB * 256;
const BITS_PER_WORD: usize = usize::BITS as usize;
const BITMAP_WORDS: usize = OBJECTS_PER_SLAB.div_ceil(BITS_PER_WORD);

#[repr(C, align(2048))]
struct AlignedStorage([u8; STORAGE_BYTES]);

/// One size class backed by a fixed 256 KiB region.
///
/// Allocation and release use a bounded atomic bitmap. There is no pointer
/// stack, so the allocator does not have a Treiber-stack ABA hazard.
pub struct Slab {
    size: usize,
    capacity: usize,
    state: AtomicU8, // 0 = uninitialized, 1 = initializing, 2 = ready
    free: [AtomicUsize; BITMAP_WORDS],
    storage: UnsafeCell<AlignedStorage>,
}

// Every slot is exclusively claimed by clearing its bitmap bit. The backing
// bytes are exposed only as raw pointers, and callers own their allocated slot.
unsafe impl Sync for Slab {}

impl Slab {
    /// Create a size class. Valid block sizes are multiples of 16 in 16..=2048.
    pub const fn new(size: usize) -> Self {
        let valid = size >= 16 && size <= 2048 && size.is_multiple_of(16);
        let capacity = if valid {
            {
                let count = STORAGE_BYTES / size;
                if count < OBJECTS_PER_SLAB {
                    count
                } else {
                    OBJECTS_PER_SLAB
                }
            }
        } else {
            0
        };
        Self {
            size,
            capacity,
            state: AtomicU8::new(0),
            free: [const { AtomicUsize::new(0) }; BITMAP_WORDS],
            storage: UnsafeCell::new(AlignedStorage([0; STORAGE_BYTES])),
        }
    }

    /// Initialize the free bitmap once. Repeated calls are harmless.
    ///
    /// Concurrent allocators see no blocks until initialization is fully
    /// published with a Release store.
    pub fn init(&self) {
        if self.state.load(Ordering::Acquire) == 2 {
            return;
        }
        if self
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            while self.state.load(Ordering::Acquire) == 1 {
                core::hint::spin_loop();
            }
            return;
        }
        let mut remaining = self.capacity;
        for word in &self.free {
            let count = remaining.min(BITS_PER_WORD);
            let bits = if count == BITS_PER_WORD {
                usize::MAX
            } else if count == 0 {
                0
            } else {
                (1usize << count) - 1
            };
            word.store(bits, Ordering::Relaxed);
            remaining -= count;
        }
        self.state.store(2, Ordering::Release);
    }

    /// Allocate one block from this size class.
    pub fn alloc(&self) -> Option<NonNull<u8>> {
        if self.state.load(Ordering::Acquire) != 2 || self.capacity == 0 {
            return None;
        }
        for (word_index, word) in self.free.iter().enumerate() {
            let mut available = word.load(Ordering::Relaxed);
            while available != 0 {
                let bit = available.trailing_zeros() as usize;
                let claimed = available & !(1usize << bit);
                match word.compare_exchange_weak(
                    available,
                    claimed,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let index = word_index * BITS_PER_WORD + bit;
                        if index >= self.capacity {
                            return None;
                        }
                        let base = unsafe { (*self.storage.get()).0.as_ptr() as *mut u8 };
                        let ptr = unsafe { base.add(index * self.size) };
                        return NonNull::new(ptr);
                    }
                    Err(actual) => available = actual,
                }
            }
        }
        None
    }

    /// Return a block to this slab. Returns false for foreign, misaligned, or
    /// already-free pointers. The caller must not use a successfully released
    /// block again until it is allocated again.
    pub fn dealloc(&self, ptr: NonNull<u8>) -> bool {
        if self.state.load(Ordering::Acquire) != 2 || self.size == 0 {
            return false;
        }
        let base = unsafe { (*self.storage.get()).0.as_ptr() as *mut u8 } as usize;
        let Some(offset) = (ptr.as_ptr() as usize).checked_sub(base) else {
            return false;
        };
        if offset % self.size != 0 {
            return false;
        }
        let index = offset / self.size;
        if index >= self.capacity {
            return false;
        }
        let mask = 1usize << (index % BITS_PER_WORD);
        let previous = self.free[index / BITS_PER_WORD].fetch_or(mask, Ordering::Release);
        previous & mask == 0
    }

    /// Whether every block is currently free. This is a concurrent snapshot.
    pub fn is_empty(&self) -> bool {
        if self.state.load(Ordering::Acquire) != 2 {
            return true;
        }
        self.free
            .iter()
            .map(|word| word.load(Ordering::Acquire).count_ones() as usize)
            .sum::<usize>()
            == self.capacity
    }

    /// Whether no free blocks remain. This is a concurrent snapshot.
    pub fn is_full(&self) -> bool {
        self.state.load(Ordering::Acquire) == 2
            && self
                .free
                .iter()
                .all(|word| word.load(Ordering::Acquire) == 0)
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }
}

pub struct VantaSlab {
    slabs: [Slab; 8],
}

impl Default for VantaSlab {
    fn default() -> Self {
        Self::new()
    }
}

impl VantaSlab {
    pub const fn new() -> Self {
        Self {
            slabs: [
                Slab::new(16),
                Slab::new(32),
                Slab::new(64),
                Slab::new(128),
                Slab::new(256),
                Slab::new(512),
                Slab::new(1024),
                Slab::new(2048),
            ],
        }
    }

    pub fn init(&self) {
        for slab in &self.slabs {
            slab.init();
        }
    }

    /// Write a new VantaSlab to caller-provided aligned memory.
    ///
    /// # Safety
    /// - `dst` must be non-null and aligned for `VantaSlab`.
    /// - `dst` must point to at least `size_of::<VantaSlab>()` writable bytes.
    /// - The destination range must be uninitialized or otherwise valid to overwrite.
    /// - No other thread may access the destination while this function writes it.
    pub unsafe fn write_new(dst: *mut Self) {
        const SIZES: [usize; 8] = [16, 32, 64, 128, 256, 512, 1024, 2048];
        let stride = core::mem::size_of::<Slab>();
        for (index, size) in SIZES.into_iter().enumerate() {
            let slot = unsafe { (dst as *mut u8).add(index * stride) as *mut Slab };
            unsafe { core::ptr::write(slot, Slab::new(size)) };
        }
    }

    /// Allocate a block whose size and alignment fit one of the fixed classes.
    ///
    /// If the smallest fitting class is exhausted, allocation continues through
    /// larger fitting classes instead of failing prematurely.
    pub fn allocate(&self, layout: Layout) -> Option<NonNull<u8>> {
        let required = layout.size().max(layout.align());
        self.slabs
            .iter()
            .filter(|slab| slab.size >= required)
            .find_map(Slab::alloc)
    }

    /// Release a block previously returned by allocate with this layout.
    ///
    /// The pointer is located by its owning slab rather than by the smallest
    /// fitting class, because allocation may have fallen back to a larger class.
    pub fn deallocate(&self, ptr: NonNull<u8>, _layout: Layout) -> bool {
        self.slabs.iter().any(|slab| slab.dealloc(ptr))
    }
}

/// Optional GlobalAlloc wrapper. Exhaustion is reported as null; it never
/// silently falls back to another allocator.
pub struct VantaGlobal(pub VantaSlab);

unsafe impl GlobalAlloc for VantaGlobal {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // GlobalAlloc may be called before application code reaches main().
        // Initialize without allocating so the first allocation is usable.
        self.0.init();
        self.0
            .allocate(layout)
            .map(|ptr| ptr.as_ptr())
            .unwrap_or(ptr::null_mut())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if let Some(ptr) = NonNull::new(ptr) {
            let _ = self.0.deallocate(ptr, layout);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static GLOBAL: VantaGlobal = VantaGlobal(VantaSlab::new());

    #[test]
    fn global_allocator_initializes_before_first_allocation() {
        let layout = Layout::from_size_align(48, 16).unwrap();
        let ptr = unsafe { GlobalAlloc::alloc(&GLOBAL, layout) };
        assert!(!ptr.is_null());
        assert_eq!((ptr as usize) % layout.align(), 0);
        unsafe { GlobalAlloc::dealloc(&GLOBAL, ptr, layout) };
    }

    #[test]
    fn size_class_selection_preserves_large_alignment() {
        GLOBAL.0.init();
        let layout = Layout::from_size_align(24, 256).unwrap();
        let ptr = GLOBAL
            .0
            .allocate(layout)
            .expect("256-byte class allocation");
        assert_eq!((ptr.as_ptr() as usize) % 256, 0);
        assert!(GLOBAL.0.deallocate(ptr, layout));
    }
}
