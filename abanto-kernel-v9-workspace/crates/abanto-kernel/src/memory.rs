//! Static Zero-Heap Physical Frame Bitmap Allocator (4 KiB frames).

use abanto_abi::BootHandoff;
use core::cell::UnsafeCell;

const PAGE_SIZE: u64 = 4096;
const BITMAP_WORDS: usize = 512; // Tracks up to 512 * 64 = 32,768 frames (128 MiB pool window)

struct FramePool {
    base_phys: u64,
    total_frames: usize,
    bitmap: [u64; BITMAP_WORDS],
}

struct SyncFramePool(UnsafeCell<FramePool>);

// SAFETY: Synchronized within Ring-0 kernel core.
unsafe impl Sync for SyncFramePool {}

static POOL: SyncFramePool = SyncFramePool(UnsafeCell::new(FramePool {
    base_phys: 0,
    total_frames: 0,
    bitmap: [0; BITMAP_WORDS],
}));

pub fn init_from_handoff(handoff: &BootHandoff) {
    let mut best_base = 0u64;
    let mut best_len = 0u64;
    let mut i = 0;
    while i < handoff.region_count && i < handoff.regions.len() {
        let r = handoff.regions[i];
        if r.kind == 1 && r.length > best_len {
            best_base = r.base;
            best_len = r.length;
        }
        i += 1;
    }
    let aligned_base = (best_base + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let usable_frames = (best_len / PAGE_SIZE) as usize;
    let capped = usable_frames.min(BITMAP_WORDS * 64);

    // SAFETY: Single-core early boot initialization.
    unsafe {
        let pool = &mut *POOL.0.get();
        pool.base_phys = aligned_base;
        pool.total_frames = capped;
        pool.bitmap = [0; BITMAP_WORDS];
    }
}

pub fn alloc_frame() -> Option<u64> {
    // SAFETY: Ring-0 frame allocation.
    let pool = unsafe { &mut *POOL.0.get() };
    let mut w = 0;
    while w < BITMAP_WORDS {
        if pool.bitmap[w] != u64::MAX {
            let free_bit = (!pool.bitmap[w]).trailing_zeros() as usize;
            let frame_idx = w * 64 + free_bit;
            if frame_idx >= pool.total_frames {
                return None;
            }
            pool.bitmap[w] |= 1u64 << free_bit;
            return Some(pool.base_phys + (frame_idx as u64) * PAGE_SIZE);
        }
        w += 1;
    }
    None
}

pub fn free_frame(phys_addr: u64) {
    // SAFETY: Ring-0 frame release.
    let pool = unsafe { &mut *POOL.0.get() };
    if phys_addr < pool.base_phys {
        return;
    }
    let frame_idx = ((phys_addr - pool.base_phys) / PAGE_SIZE) as usize;
    if frame_idx >= pool.total_frames {
        return;
    }
    pool.bitmap[frame_idx / 64] &= !(1u64 << (frame_idx % 64));
}
