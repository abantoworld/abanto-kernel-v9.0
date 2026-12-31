#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO OS v9.0 (abanto-os.aos) — Independent Core 02.
//! Ring-3 OS services: ABANTO-AFS24 journaled filesystem, zero-heap Network Stack,
//! and Process & Capability Manager.

pub mod afs24;
pub mod net;
pub mod proc_mgr;

use abanto_abi::SavedHardwareProfile;
use core::panic::PanicInfo;

#[no_mangle]
pub extern "C" fn abanto_os_service_init() {
    proc_mgr::init();
    net::init();
}

#[no_mangle]
pub extern "C" fn abanto_os_persist_profile(profile: *const SavedHardwareProfile) -> i32 {
    if profile.is_null() {
        return -1;
    }
    // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
    let snap = unsafe { *profile };
    if afs24::atomic_save_profile(&snap) { 0 } else { -2 }
}

#[cfg(not(test))]
#[panic_handler]
fn os_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
