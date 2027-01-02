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
pub mod raster3d;
pub mod trash;
pub mod window;
pub mod xml_ui;

pub use personalize::PLASMA_3D_THEME_XML;
use abanto_abi::{AbiStatus, CapPerm, GuiAbiHandshake};
use core::panic::PanicInfo;

/// Capability-gated ABI entry point matching `abanto_abi::GuiAbiEntryFn`.
/// Invoked strictly through the `abanto-abi` boundary with zero direct kernel linkage.
fn asutra_gui_abi_entry_impl(handshake: *const GuiAbiHandshake) -> i32 {
    if handshake.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes a valid 16-byte aligned `GuiAbiHandshake` across the C/SysV ABI boundary.
    let hs = unsafe { &*handshake };
    let abi_rc = hs.verify_abi(core::mem::size_of::<GuiAbiHandshake>());
    if abi_rc != AbiStatus::Ok as i32 {
        return abi_rc;
    }
    if !hs.surface.cap.has_perm(CapPerm::FB_PRESENT) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    if hs.surface.fb.phys_addr == 0
        || hs.surface.fb.width == 0
        || hs.surface.fb.height == 0
        || hs.surface.fb.stride_pixels < hs.surface.fb.width
    {
        return AbiStatus::InvalidRingOrStorage as i32;
    }

    compositor::sync_telemetry(&hs.telemetry);
    if !compositor::is_initialized() || hs.frame_seq == 0 {
        let _plasma = xml_ui::parse_plasma_3d_xml(PLASMA_3D_THEME_XML);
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn asutra_gui_abi_entry(handshake: *const GuiAbiHandshake) -> i32 {
    asutra_gui_abi_entry_impl(handshake)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn asutra_gui_abi_entry(handshake: *const GuiAbiHandshake) -> i32 {
    asutra_gui_abi_entry_impl(handshake)
}

#[cfg(not(test))]
#[panic_handler]
fn gui_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
