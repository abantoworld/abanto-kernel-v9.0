//! Universal Display/GOP Framebuffer Driver (HPD) & HDA/I2S Audio DMA Ring.

use abanto_abi::{CapPerm, CapabilityToken};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioPeriodDesc {
    pub buffer_phys: u64,
    pub frames: u32,
    pub sample_rate: u32,
}

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return -1;
    }
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn gpu_audio_on_power_state_change(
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
pub extern "C" fn gpu_audio_on_power_state_change(
    _ctx: *mut core::ffi::c_void,
    _driver_id: u32,
    _action: u32,
    _target_state: u32,
) -> i32 {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    0
}

