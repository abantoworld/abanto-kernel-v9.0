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
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, CapPerm, CapabilityToken,
    DeviceClass, DriverAbiOp, DriverAbiRequest, DriverHandle, HotPlugEvent, IpcMessage,
    KernelServiceVTable, KlogLevel, PciClass, SavedHardwareProfile, ABANTO_ABI_VERSION,
    ADM8_MAGIC, HID_OP_HOTPLUG, INVALID_DRIVER_ID, MAX_HARDWARE_NODES,
};
use core::sync::atomic::{AtomicU32, Ordering};

ak_driver_base!();

static ACTIVE_DRIVER_ID: AtomicU32 = AtomicU32::new(INVALID_DRIVER_ID);
static LAST_DETACHED_ID: AtomicU32 = AtomicU32::new(INVALID_DRIVER_ID);

#[no_mangle]
pub extern "C" fn adm_device_detach(driver_id: u32) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    match ACTIVE_DRIVER_ID.compare_exchange(
        driver_id,
        INVALID_DRIVER_ID,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => {
            LAST_DETACHED_ID.store(driver_id, Ordering::Release);
            usb_hid::reset_hotplug_state();
            let _ = KSVC.klog(
                KlogLevel::INFO,
                b"[abanto-drivers.adm] Detached dynamic driver handle.",
            );
            AbiStatus::Ok as i32
        }
        Err(cur) => {
            if LAST_DETACHED_ID.load(Ordering::Acquire) == driver_id {
                AbiStatus::StaleHandle as i32
            } else if let Some(cur_h) = DriverHandle::from_raw(cur) {
                if cur_h.slot_index() == handle.slot_index() {
                    AbiStatus::StaleHandle as i32
                } else {
                    AbiStatus::NotFound as i32
                }
            } else {
                AbiStatus::NotFound as i32
            }
        }
    }
}

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_BUNDLE_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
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

fn bind_node_generic(tok: &CapabilityToken, class_code: u8, subclass: u8, prog_if: u8) -> i32 {
    if tok.active == 0 {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    let class = tok.class;
    if class == DeviceClass::StorageNvme as u8
        || class == DeviceClass::StorageAhci as u8
        || class == DeviceClass::StorageUfs as u8
        || class_code == PciClass::MASS_STORAGE
    {
        return storage::bind(tok);
    }
    if class == DeviceClass::UsbXhci as u8
        || class == DeviceClass::UsbHid as u8
        || (class_code == PciClass::SERIAL_BUS && subclass == PciClass::SERIAL_USB_SUB)
        || class_code == 0x09
    {
        return usb_hid::bind(tok);
    }
    if class == DeviceClass::NetworkEth as u8
        || class == DeviceClass::NetworkWifi as u8
        || class_code == PciClass::NETWORK
    {
        return net_drv::bind(tok);
    }
    if class == DeviceClass::DisplayGpu as u8
        || class == DeviceClass::Audio as u8
        || class_code == PciClass::DISPLAY
        || class_code == PciClass::MULTIMEDIA
    {
        return gpu_audio::bind(tok);
    }
    let _ = prog_if;
    // Wildcard ADM8 class-code auto-binder for bridges, I2C, INTC, Timer, and future classes
    if tok.has_perm(CapPerm::MMIO_READ) {
        AbiStatus::Ok as i32
    } else {
        AbiStatus::MissingProfileOrCap as i32
    }
}

#[no_mangle]
pub extern "C" fn adm_module_init(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    if prof_ptr.is_null() || svc_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let svc_rc = KSVC.bind_vtable(svc_ptr);
    if svc_rc != AbiStatus::Ok as i32 {
        return svc_rc;
    }
    DRV_DMA_ALLOC.attach_vtable(svc_ptr);

    // SAFETY: Caller passes a valid sealed `SavedHardwareProfile`.
    let prof = unsafe { &*prof_ptr };
    let prof_rc = prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>());
    if prof_rc != AbiStatus::Ok as i32 {
        return prof_rc;
    }

    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut bound = 0i32;
    let mut i = 0usize;
    while i < ncnt {
        let node = &prof.nodes[i];
        if node_matches_class(node, PciClass::WILDCARD, PciClass::WILDCARD, PciClass::WILDCARD)
            && bind_node_generic(&node.cap, node.class_code, node.subclass, node.prog_if)
                == AbiStatus::Ok as i32
        {
            bound = bound.saturating_add(1);
        }
        i += 1;
    }
    let _ = KSVC.klog(
        KlogLevel::INFO,
        b"[abanto-drivers.adm] Bound universal class driver fallback bundle.",
    );
    bound
}

/// Standalone `ET_DYN` ELF64 PIE entry point invoked via Kernel->Driver ABI.
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drivers_abi_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes a valid `DriverAbiRequest` struct across C ABI.
    let req = unsafe { &mut *req_ptr };
    let abi_rc = req.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        req.result = abi_rc;
        return abi_rc;
    }

    if req.op == DriverAbiOp::InitWithServices as u32 {
        if req.buf_ptr.is_null()
            || (req.buf_len as usize) < core::mem::size_of::<KernelServiceVTable>()
        {
            req.result = AbiStatus::StructSizeMismatch as i32;
            return req.result;
        }
        let svc_ptr = req.buf_ptr.cast::<KernelServiceVTable>();
        let rc = adm_module_init(req.profile_ptr, svc_ptr);
        if rc >= 0 {
            req.bound_count = rc as u32;
            req.result = AbiStatus::Ok as i32;
            return AbiStatus::Ok as i32;
        }
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::BindAll as u32 {
        if req.profile_ptr.is_null() {
            req.result = AbiStatus::MissingProfileOrCap as i32;
            return req.result;
        }
        // SAFETY: Caller passes a valid sealed `SavedHardwareProfile`.
        let prof = unsafe { &*req.profile_ptr };
        let prof_rc = prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>());
        if prof_rc != AbiStatus::Ok as i32 {
            req.result = prof_rc;
            return prof_rc;
        }
        let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
        let mut bound = 0u32;
        let mut i = 0usize;
        while i < ncnt {
            let node = &prof.nodes[i];
            if node_matches_class(node, 0xFF, 0xFF, 0xFF)
                && bind_node_generic(&node.cap, node.class_code, node.subclass, node.prog_if)
                    == AbiStatus::Ok as i32
            {
                bound = bound.saturating_add(1);
            }
            i += 1;
        }
        req.bound_count = bound;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::HotPlug as u32 {
        if req.hotplug.attached == 0 {
            let rc = adm_device_detach(req.bound_count);
            req.result = rc;
            return rc;
        }
        let rc = abanto_driver_dispatch_hotplug(&req.hotplug as *const HotPlugEvent);
        if rc == AbiStatus::Ok as i32 && DriverHandle::from_raw(req.bound_count).is_some() {
            ACTIVE_DRIVER_ID.store(req.bound_count, Ordering::Release);
        }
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

    if req.op == DriverAbiOp::Detach as u32 {
        let rc = adm_device_detach(req.bound_count);
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::PollHid as u32 {
        let pushed = usb_hid::poll_into_ring(&req.token, req.hid_ring, req.hotplug.generation);
        req.bound_count = pushed;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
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

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}

/// Dispatches a live hot-plug event received from Ring-0 SPSC ring to the matching driver.
#[no_mangle]
pub extern "C" fn abanto_driver_dispatch_hotplug(ev_ptr: *const HotPlugEvent) -> i32 {
    if ev_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `HotPlugEvent` across the C ABI boundary.
    let ev = unsafe { &*ev_ptr };
    bind_node_generic(&ev.token, 0xFF, 0xFF, 0xFF)
}
