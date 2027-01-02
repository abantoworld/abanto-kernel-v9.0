#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ASUTRA GUI v9.0 (`asutra-gui.aui`) — Independent Core 03.
//!
//! Full v8.0 feature port strictly isolated to `abanto-abi` + `core`:
//! - 2D/3D lock-free `SpscRing` GPU command compositor + ASBC shader bytecode
//! - Window manager with 4 virtual workspaces, Master-Stack auto-tiling, Aero Snap,
//!   Z-order occlusion culling, damage tracking, Q16.16 animations, & `Ctrl+K` palette
//! - Switchable shell paradigms (`macOS Dock`, `Windows 11 Bar`, `Hyprland Tile`)
//! - Zero-heap declarative XML UI & live theme engine (`COSMIC`, `LIGHT`, `NEON`, `EMERALD`)
//! - Zero-heap 30-day Recycle Bin (`abanto://trash`, `TRSH` + IEEE CRC32)
//! - Sandboxed `AEP8` app package & surface descriptor loader
//!
//! Zero direct syscalls (`int 0x80` / `syscall` / `svc` / `ecall`), zero MMIO/port I/O,
//! zero heap allocation, zero SIMD intrinsics, zero floating-point math (`softfloat`-safe).

pub mod aep_loader;
pub mod compositor;
pub mod core_util;
pub mod font8x8;
pub mod launcher;
pub mod layout;
pub mod personalize;
pub mod trash;
pub mod window;
pub mod xml_ui;

use abanto_abi::{AbiStatus, GuiAbiHandshake};
use core::panic::PanicInfo;

#[inline(always)]
fn draw_entry_green_bar(fb: &abanto_abi::FbInfo) {
    let width = fb.width.min(fb.stride_pixels).min(2048);
    let max_px = (fb.size_bytes / 4) as usize;
    let base = fb.phys_addr as *mut u32;
    let y_start = 24usize; // Row index 6 (4px tall), below loader diagnostic bars
    let mut dy = 0usize;
    while dy < 4 {
        let row_off = (y_start.saturating_add(dy)).saturating_mul(fb.stride_pixels as usize);
        let mut x = 0u32;
        while x < width {
            let idx = row_off.saturating_add(x as usize);
            if max_px != 0 && idx >= max_px {
                return;
            }
            // SAFETY: Caller verified `CapPerm::FB_PRESENT`, non-null `phys_addr`, and `idx < max_px`.
            unsafe { core::ptr::write_volatile(base.add(idx), 0x0000_FF00) };
            x += 1;
        }
        dy += 1;
    }
}

/// Capability-gated ABI entry point matching `abanto_abi::GuiAbiEntryFn`.
/// Invoked strictly through the `abanto-abi` boundary with zero direct kernel linkage.
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn asutra_gui_abi_entry(handshake: *const GuiAbiHandshake) -> i32 {
    if handshake.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes a valid 16-byte aligned `GuiAbiHandshake` across the C ABI boundary.
    let hs = unsafe { &*handshake };
    let abi_rc = hs.verify_abi(core::mem::size_of::<GuiAbiHandshake>());
    if abi_rc != AbiStatus::Ok as i32 {
        return abi_rc;
    }
    if hs.surface.fb.phys_addr == 0
        || hs.surface.fb.width == 0
        || hs.surface.fb.height == 0
        || hs.surface.fb.stride_pixels < hs.surface.fb.width
    {
        return AbiStatus::InvalidRingOrStorage as i32;
    }

    // Immediate Green (0x0000FF00) checkpoint on initial frame confirming entry into `asutra_gui_abi_entry`.
    if hs.frame_seq == 0 {
        draw_entry_green_bar(&hs.surface.fb);
    }

    compositor::sync_telemetry(&hs.telemetry);
    if !compositor::is_initialized() || hs.frame_seq == 0 {
        compositor::init(&hs.surface.fb);
        aep_loader::register_builtin_manifests();
        if !hs.surface.hid_event_ring.is_null() {
            // SAFETY: Ring-0 granted read-only SPSC consumer handle for HID & HotPlug IPC.
            let ring = unsafe { &*hs.surface.hid_event_ring };
            let _ = compositor::process_hid_ring(ring);
        }
        compositor::render_desktop_with_telemetry(&hs.surface.fb, &hs.telemetry);
    } else {
        let mut dirty = false;
        if !hs.surface.hid_event_ring.is_null() {
            // SAFETY: Ring-0 granted SPSC consumer handle for HID & HotPlug IPC.
            let ring = unsafe { &*hs.surface.hid_event_ring };
            dirty = compositor::process_hid_ring(ring);
        }
        if dirty {
            compositor::render_dirty_region(&hs.surface.fb, &hs.telemetry);
        }
    }
    0
}

#[cfg(not(test))]
#[panic_handler]
fn gui_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
