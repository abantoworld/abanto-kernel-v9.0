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

use abanto_abi::{
    Adm8Header, CapPerm, CapabilityToken, DeviceClass, DriverAbiOp, DriverAbiRequest, HotPlugEvent,
    IpcMessage, ADM8_MAGIC, GUI_ABI_VERSION, HID_OP_HOTPLUG, MAX_HARDWARE_NODES,
};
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

fn bind_token_generic(tok: &CapabilityToken) -> i32 {
    if tok.active == 0 {
        return -1;
    }
    let class = tok.class;
    if class == DeviceClass::StorageNvme as u8
        || class == DeviceClass::StorageAhci as u8
        || class == DeviceClass::StorageUfs as u8
    {
        return storage::bind(tok);
    }
    if class == DeviceClass::UsbXhci as u8 || class == DeviceClass::UsbHid as u8 {
        return usb_hid::bind(tok);
    }
    if class == DeviceClass::NetworkEth as u8 || class == DeviceClass::NetworkWifi as u8 {
        return net_drv::bind(tok);
    }
    if class == DeviceClass::DisplayGpu as u8 || class == DeviceClass::Audio as u8 {
        return gpu_audio::bind(tok);
    }
    // Wildcard ADM8 class-code auto-binder for bridges, I2C, INTC, Timer, and future classes
    if tok.has_perm(CapPerm::MMIO_READ) {
        0
    } else {
        -1
    }
}

/// Standalone `ET_DYN` ELF64 PIE entry point invoked via Kernel->Driver ABI.
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drivers_abi_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return -1;
    }
    // SAFETY: Caller passes a valid `DriverAbiRequest` struct across C ABI.
    let req = unsafe { &mut *req_ptr };
    if req.abi_version != GUI_ABI_VERSION {
        req.result = -2;
        return -2;
    }

    if req.op == DriverAbiOp::BindAll as u32 {
        if req.profile_ptr.is_null() {
            req.result = -3;
            return -3;
        }
        // SAFETY: Caller passes a valid sealed `SavedHardwareProfile`.
        let prof = unsafe { &*req.profile_ptr };
        let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
        let mut bound = 0u32;
        let mut i = 0usize;
        while i < ncnt {
            if bind_token_generic(&prof.nodes[i].cap) == 0 {
                bound = bound.saturating_add(1);
            }
            i += 1;
        }
        req.bound_count = bound;
        req.result = 0;
        return 0;
    }

    if req.op == DriverAbiOp::HotPlug as u32 {
        let rc = abanto_driver_dispatch_hotplug(&req.hotplug);
        if !req.hid_ring.is_null() {
            // SAFETY: Ring-0 passed a valid initialized `SpscRing<IpcMessage, 64>`.
            let ring = unsafe { &*req.hid_ring };
            let mut msg = IpcMessage::empty();
            msg.src_pid = 2;
            msg.dst_pid = 3;
            msg.opcode = HID_OP_HOTPLUG;
            msg.cap_slot = req.hotplug.token.slot_id;
            msg.arg0 = req.hotplug.port_id as u64;
            msg.arg1 = req.hotplug.generation as u64;
            msg.payload_crc = req.hotplug.token.nonce;
            msg.token = req.hotplug.token;
            let _ = ring.push(msg);
            req.bound_count = req.bound_count.saturating_add(1);
        }
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::PollHid as u32 {
        let pushed = usb_hid::poll_into_ring(&req.token, req.hid_ring, req.hotplug.generation);
        req.bound_count = pushed;
        req.result = 0;
        return 0;
    }

    if req.op == DriverAbiOp::BlockWrite as u32 {
        let rc = storage::write_atomic_extent(
            &req.token,
            req.lba,
            req.buf_ptr,
            req.buf_len as usize,
        );
        req.result = rc;
        return rc;
    }

    req.result = -9;
    -9
}

/// Dispatches a live hot-plug event received from Ring-0 SPSC ring to the matching driver.
#[no_mangle]
pub extern "C" fn abanto_driver_dispatch_hotplug(ev: &HotPlugEvent) -> i32 {
    bind_token_generic(&ev.token)
}

#[cfg(not(test))]
#[panic_handler]
fn drv_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
