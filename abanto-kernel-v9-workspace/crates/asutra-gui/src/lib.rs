#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ASUTRA GUI v9.0 (asutra-gui.aui) — Independent Core 03.
//! Self-contained 2D/3D Compositor, embedded 8x8 bitmap font, HID SPSC event consumer,
//! and AEP8 App Loader. Communicates with `abanto-kernel.akb` exclusively via GUI ABI.

pub mod aep_loader;
pub mod compositor;
pub mod font8x8;

use abanto_abi::{CapPerm, GuiAbiHandshake, GUI_ABI_VERSION};
use core::panic::PanicInfo;

/// Capability-gated ABI entry point invoked after synthesizing `AKB9-IR`.
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn asutra_gui_abi_entry(handshake: *const GuiAbiHandshake) -> i32 {
    if handshake.is_null() {
        return -1;
    }
    // SAFETY: Caller passes a valid `GuiAbiHandshake` across the C ABI boundary.
    let hs = unsafe { &*handshake };
    if hs.abi_version != GUI_ABI_VERSION {
        return -2;
    }
    // Zero-trust gate: refuse to touch framebuffer memory without `CapPerm::FB_PRESENT`.
    if !hs.surface.cap.has_perm(CapPerm::FB_PRESENT) {
        return -3;
    }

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
