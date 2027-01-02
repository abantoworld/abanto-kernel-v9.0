//! Universal Network PHY/MAC Driver (TX/RX rings + Link Change event reporting).

use abanto_abi::{CapPerm, CapabilityToken};

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct DmaDescriptor {
    pub buffer_phys: u64,
    pub length: u32,
    pub status: u32,
}

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT) {
        return -1;
    }
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn net_drv_on_power_state_change(
    _ctx: *mut core::ffi::c_void,
    _driver_id: u32,
    _action: u32,
    _target_state: u32,
) -> i32 {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    0
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn net_drv_on_power_state_change(
    _ctx: *mut core::ffi::c_void,
    _driver_id: u32,
    _action: u32,
    _target_state: u32,
) -> i32 {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    0
}

