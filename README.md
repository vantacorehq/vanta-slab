<p align="center">
  <img src="banner.svg" alt="banner" width="100%">
</p>

# vanta-slab

Lock-free slab allocator written in pure Rust. Allocation uses atomic bitmaps rather than a pointer stack, avoiding the classic Treiber-stack ABA problem.

Implements fixed-size object pools using atomic allocation bitmaps.
No external dependencies. Compatible with `no_std`.

## What it does

- Allocates and frees fixed-size blocks from pre-allocated slabs
- Uses compare-and-swap on per-class availability bitmaps
- Size classes are 16, 32, 64, 128, 256, 512, 1024, and 2048 bytes
- Each slab's backing buffer is `1024 * 256` bytes. Classes of 16 through 256 bytes hold 1024 blocks. Larger classes hold fewer, because that buffer cannot fit 1024 objects of those sizes (512-byte class: 512 blocks, 1024-byte class: 256 blocks, 2048-byte class: 128 blocks)

## Usage

`VantaSlab` is about 2MB. Build it on the heap; a stack temporary can overflow.

```rust
use vanta_slab::VantaSlab;
use std::alloc::{alloc, Layout};

let mem = unsafe { alloc(Layout::new::<VantaSlab>()) as *mut VantaSlab };
let slab = unsafe {
    VantaSlab::write_new(mem);
    Box::from_raw(mem)
};
slab.init();

let layout = Layout::from_size_align(64, 8).unwrap();
if let Some(ptr) = slab.allocate(layout) {
    slab.deallocate(ptr, layout);
}
```

## Global allocator integration

The optional GlobalAlloc adapter initializes the size classes on its first
allocation, so it can be installed before main without a separate init call.
The allocator reserves about 2 MiB of static storage and returns null when its
fixed classes are exhausted; it does not silently fall back to the system heap.

```rust
use vanta_slab::{VantaGlobal, VantaSlab};

#[global_allocator]
static ALLOCATOR: VantaGlobal = VantaGlobal(VantaSlab::new());
```

The backing slab should live in static storage. Avoid constructing VantaSlab as
a large stack local.

## Test

```bash
cargo test
```

`benches/slab_bench.rs` (`harness = false`) initializes a slab, runs an alloc/free loop, and prints the elapsed time. `cargo test` checks that the bench target exists; it does not run it.
