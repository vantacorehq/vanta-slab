use std::alloc::{alloc, Layout as AllocLayout};
use std::collections::HashSet;
use std::sync::Arc;
use std::thread;

use vanta_slab::{Slab, VantaSlab};

fn boxed_slab(size: usize) -> Box<Slab> {
    Box::new(Slab::new(size))
}

fn boxed_vanta() -> Box<VantaSlab> {
    let layout = AllocLayout::new::<VantaSlab>();
    unsafe {
        let mem = alloc(layout) as *mut VantaSlab;
        assert!(!mem.is_null(), "failed to allocate VantaSlab");
        VantaSlab::write_new(mem);
        Box::from_raw(mem)
    }
}

#[test]
fn init_then_alloc_returns_non_null() {
    let slab = boxed_slab(32);
    slab.init();
    assert!(
        slab.is_empty(),
        "an initialized slab starts with every block free"
    );
    assert!(!slab.is_full(), "an initialized slab has available blocks");
    let ptr = slab.alloc().expect("alloc after init");
    assert_ne!(ptr.as_ptr() as usize, 0);
    assert!(
        !slab.is_empty(),
        "an allocated block makes the slab non-empty"
    );

    let multi = boxed_vanta();
    multi.init();
    let layout = std::alloc::Layout::from_size_align(64, 8).unwrap();
    let got = multi.allocate(layout).expect("size-class alloc");
    assert_ne!(got.as_ptr() as usize, 0);
}

#[test]
fn dealloc_then_alloc_reuses_the_block() {
    let slab = boxed_slab(32);
    slab.init();
    let first = slab.alloc().unwrap();
    let second = slab.alloc().unwrap();
    assert_ne!(first.as_ptr(), second.as_ptr());
    assert!(slab.dealloc(first));
    let reused = slab.alloc().expect("alloc after dealloc");
    assert_eq!(reused.as_ptr(), first.as_ptr());
}

#[test]
fn double_free_and_foreign_pointer_are_rejected() {
    let slab = boxed_slab(64);
    slab.init();
    let ptr = slab.alloc().unwrap();
    assert!(slab.dealloc(ptr));
    assert!(!slab.dealloc(ptr));
    let mut foreign = 0u8;
    let foreign = std::ptr::NonNull::from(&mut foreign);
    assert!(!slab.dealloc(foreign));
}

#[test]
fn concurrent_init_returns_only_after_the_slab_is_ready() {
    let slab = Arc::new(Slab::new(64));
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut workers = Vec::new();
    for _ in 0..8 {
        let slab = Arc::clone(&slab);
        let barrier = Arc::clone(&barrier);
        workers.push(thread::spawn(move || {
            barrier.wait();
            slab.init();
            slab.alloc()
                .expect("init must have published the bitmap")
                .as_ptr() as usize
        }));
    }
    let mut addresses = HashSet::new();
    for worker in workers {
        let ptr = worker.join().unwrap();
        assert!(addresses.insert(ptr));
    }
}

#[test]
fn repeated_init_does_not_republish_allocated_blocks() {
    let slab = boxed_slab(16);
    slab.init();
    let first = slab.alloc().unwrap();
    slab.init();
    let mut seen = HashSet::new();
    seen.insert(first.as_ptr() as usize);
    while let Some(ptr) = slab.alloc() {
        assert!(seen.insert(ptr.as_ptr() as usize));
    }
    assert_eq!(seen.len(), 1024);
}

#[test]
fn high_alignment_layouts_receive_aligned_blocks() {
    let slab = boxed_vanta();
    slab.init();
    let layout = std::alloc::Layout::from_size_align(1, 2048).unwrap();
    let ptr = slab.allocate(layout).unwrap();
    assert_eq!((ptr.as_ptr() as usize) % 2048, 0);
    assert!(slab.deallocate(ptr, layout));
}

#[test]
fn concurrent_alloc_free_never_duplicates_live_slots() {
    let slab = Arc::new(Slab::new(64));
    slab.init();
    let active = Arc::new(std::sync::Mutex::new(HashSet::new()));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let slab = Arc::clone(&slab);
        let active = Arc::clone(&active);
        handles.push(thread::spawn(move || {
            for _ in 0..10_000 {
                let ptr = slab.alloc().expect("free slot");
                let address = ptr.as_ptr() as usize;
                {
                    let mut live = active.lock().unwrap();
                    assert!(
                        live.insert(address),
                        "same slot allocated twice concurrently"
                    );
                }
                std::hint::spin_loop();
                {
                    let mut live = active.lock().unwrap();
                    assert!(live.remove(&address));
                }
                assert!(slab.dealloc(ptr));
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }
}

#[test]
fn allocating_until_empty_returns_none() {
    // 2048-byte blocks cannot fill 1024 slots in a 1024 * 256 byte buffer.
    let slab = boxed_slab(2048);
    slab.init();
    let mut n = 0usize;
    while slab.alloc().is_some() {
        n += 1;
        assert!(n < 1024, "2048-byte class must not hold 1024 blocks");
    }
    assert_eq!(n, 128, "expected 262144 / 2048 = 128 blocks, got {n}");
    assert!(slab.alloc().is_none());
    assert!(slab.is_full());
    assert!(!slab.is_empty());
}

#[test]
fn backing_buffer_limits_larger_classes() {
    let cases = [
        (16usize, 1024usize),
        (256, 1024),
        (512, 512),
        (1024, 256),
        (2048, 128),
    ];
    for (size, expect) in cases {
        let slab = boxed_slab(size);
        slab.init();
        let mut n = 0usize;
        while slab.alloc().is_some() {
            n += 1;
            if n > expect + 1 {
                break;
            }
        }
        assert_eq!(n, expect, "size class {size}");
    }
}

#[test]
fn two_threads_do_not_receive_the_same_pointer() {
    let slab = Arc::new(Slab::new(64));
    slab.init();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let slab = Arc::clone(&slab);
        handles.push(thread::spawn(move || {
            let mut ptrs = Vec::with_capacity(300);
            for _ in 0..300 {
                let ptr = slab.alloc().expect("slab should have free blocks");
                ptrs.push(ptr.as_ptr() as usize);
            }
            ptrs
        }));
    }
    let mut all = Vec::new();
    for handle in handles {
        all.extend(handle.join().expect("thread"));
    }
    let unique: HashSet<usize> = all.iter().copied().collect();
    assert_eq!(all.len(), 600);
    assert_eq!(
        unique.len(),
        all.len(),
        "racing allocs returned a duplicate pointer"
    );
}

#[test]
fn exhausted_size_class_falls_back_and_deallocates_from_owner() {
    let slab = boxed_vanta();
    slab.init();
    let layout = std::alloc::Layout::from_size_align(16, 16).unwrap();

    let mut pointers = Vec::with_capacity(1025);
    let mut unique = HashSet::new();
    for _ in 0..1025 {
        let ptr = slab.allocate(layout).expect("larger class fallback");
        assert_eq!((ptr.as_ptr() as usize) % layout.align(), 0);
        assert!(unique.insert(ptr.as_ptr() as usize), "duplicate live slot");
        pointers.push(ptr);
    }

    for ptr in pointers {
        assert!(
            slab.deallocate(ptr, layout),
            "must release from owning class"
        );
    }
    assert!(
        slab.allocate(layout).is_some(),
        "freed slots must be reusable"
    );
}
