#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO Universal Hot-Loadable Driver Framework (`abanto-drivers.adm`).
//! Zero hardcoded MMIO addresses or vendor/device ID tables; binds exclusively
//! via generic class codes and Ring-0 minted `CapabilityToken` handles.

pub mod gpu_audio;
pub mod net_drv;
pub mod storage;
pub mod usb_hid;

use abanto_abi::{Adm8Header, DeviceClass, HotPlugEvent, ADM8_MAGIC};
use core::panic::PanicInfo;

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_BUNDLE_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: 8,
    class_match: 0xFF, // wildcard universal bundle
    subclass_match: 0xFF,
    prog_if_match: 0xFF,
    flags: 0x01, // hot-loadable
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"abanto-drivers-v9.0\0",
};

/// Dispatches a live hot-plug event received from Ring-0 SPSC ring to the matching driver.
#[no_mangle]
pub extern "C" fn abanto_driver_dispatch_hotplug(ev: &HotPlugEvent) -> i32 {
    let class = ev.token.class;
    if class == DeviceClass::StorageNvme as u8
        || class == DeviceClass::StorageAhci as u8
        || class == DeviceClass::StorageUfs as u8
    {
        return storage::bind(&ev.token);
    }
    if class == DeviceClass::UsbXhci as u8 || class == DeviceClass::UsbHid as u8 {
        return usb_hid::bind(&ev.token);
    }
    if class == DeviceClass::NetworkEth as u8 || class == DeviceClass::NetworkWifi as u8 {
        return net_drv::bind(&ev.token);
    }
    if class == DeviceClass::DisplayGpu as u8 || class == DeviceClass::Audio as u8 {
        return gpu_audio::bind(&ev.token);
    }
    0
}

#[cfg(not(test))]
#[panic_handler]
fn drv_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
