#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ASUTRA GUI v9.0 (asutra-gui.aui) — Independent Core 03.
//! Self-contained 3D/2D Compositor, Window Manager, and AEP8 Sandboxed App Loader.

pub mod aep_loader;
pub mod compositor;

use abanto_abi::FbInfo;
use core::panic::PanicInfo;

#[no_mangle]
pub extern "C" fn asutra_gui_boot(fb: *const FbInfo) -> i32 {
    if fb.is_null() {
        return -1;
    }
    // SAFETY: Caller provides a valid firmware-discovered `FbInfo`.
    let info = unsafe { *fb };
    compositor::init(&info);
    aep_loader::register_builtin_manifests();
    compositor::render_desktop_frame(&info);
    0
}

#[cfg(not(test))]
#[panic_handler]
fn gui_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
