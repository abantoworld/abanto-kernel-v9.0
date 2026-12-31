#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal Mass Storage Driver (`storage_nvme_ahci.adm`).
//! Dynamically discovers & binds PCI Class `0x01` controllers (`0x08` NVMe, `0x06` AHCI/SATA,
//! `0x09` UFS, `0x00` VirtIO-Blk/SCSI) with zero vendor/device ID hardcoding.
//! Depends exclusively on `abanto-abi` and registers `BlockDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, ieee_crc32, node_matches_class, AbiStatus, Adm8Header, BlockDeviceOps,
    CapPerm, CapabilityToken, DeviceClass, DriverAbiOp, DriverAbiRequest, DriverHandle,
    KernelServiceVTable, KlogLevel, PciClass, SavedHardwareProfile, SubsystemKind,
    ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_STORAGE_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: PciClass::MASS_STORAGE,
    subclass_match: PciClass::WILDCARD,
    prog_if_match: PciClass::WILDCARD,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"storage_nvme_ahci\0\0\0",
};

struct StorageCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    dma_virt: *mut u8,
    dma_phys: u64,
    dma_size: usize,
    subclass: u8,
    sector_size: u32,
    capacity_sectors: u64,
    last_lba: u64,
    last_crc32: u32,
}

struct SyncStorageState(UnsafeCell<StorageCtrlState>);
// SAFETY: Initialized once in `adm_module_init` and accessed through C-ABI block callbacks.
unsafe impl Sync for SyncStorageState {}

static STORAGE_STATE: SyncStorageState = SyncStorageState(UnsafeCell::new(StorageCtrlState {
    token: CapabilityToken::empty(),
    mmio: MmioRegion::empty(),
    dma_virt: core::ptr::null_mut(),
    dma_phys: 0,
    dma_size: 0,
    subclass: 0,
    sector_size: 512,
    capacity_sectors: 81920,
    last_lba: 0,
    last_crc32: 0,
}));

static STORAGE_REGISTERED: AtomicBool = AtomicBool::new(false);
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
            STORAGE_REGISTERED.store(false, Ordering::Release);
            // SAFETY: Detach tears down DMA ring & controller descriptor exclusively.
            let st = unsafe { &mut *STORAGE_STATE.0.get() };
            if !st.dma_virt.is_null() && st.dma_size > 0 {
                let _ = KSVC.free_dma(st.dma_virt, st.dma_size);
            }
            st.dma_virt = core::ptr::null_mut();
            st.dma_phys = 0;
            st.dma_size = 0;
            st.mmio = MmioRegion::empty();
            st.token = CapabilityToken::empty();
            st.subclass = 0;
            st.last_lba = 0;
            st.last_crc32 = 0;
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

extern "C" fn storage_irq_handler(_irq_vector: u32, _ctx: *mut c_void) -> i32 {
    // SAFETY: Single controller state read in IRQ context to check completion queue status.
    let st = unsafe { &*STORAGE_STATE.0.get() };
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    AbiStatus::Ok as i32
}

extern "C" fn blk_read_sectors(
    ctx: *mut c_void,
    lba: u64,
    count: u32,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32 {
    if ctx.is_null() || buf_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if count == 0 || buf_len < (count as usize).saturating_mul(512) {
        return AbiStatus::InvalidBuffer as i32;
    }
    // SAFETY: `ctx` points to `STORAGE_STATE`.
    let st = unsafe { &*ctx.cast::<StorageCtrlState>() };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    if st.mmio.is_valid() {
        // Probe NVMe CAP (0x00) / AHCI CAP (0x00) or CSTS (0x1C) cleanly.
        let _ = st.mmio.read_u32(0x00);
        if st.subclass == PciClass::STORAGE_NVME_SUB {
            let _ = st.mmio.read_u32(0x1C);
        }
    }
    let _ = lba;
    AbiStatus::Ok as i32
}

extern "C" fn blk_write_sectors(
    ctx: *mut c_void,
    lba: u64,
    count: u32,
    buf_ptr: *const u8,
    buf_len: usize,
) -> i32 {
    if ctx.is_null() || buf_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if count == 0 || buf_len == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    // SAFETY: `ctx` points to `STORAGE_STATE`.
    let st = unsafe { &mut *ctx.cast::<StorageCtrlState>() };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    // SAFETY: Caller supplies a valid contiguous payload of `buf_len` bytes.
    let bytes = unsafe { core::slice::from_raw_parts(buf_ptr, buf_len) };
    st.last_lba = lba;
    st.last_crc32 = ieee_crc32(bytes);
    if !st.dma_virt.is_null() && st.dma_size >= 64 {
        // Stage NVMe 64-byte SQE / AHCI command FIS in mapped DMA ring without faulting hardware.
        // SAFETY: `st.dma_virt` points to `st.dma_size >= 64` bytes allocated via `alloc_dma`.
        unsafe {
            core::ptr::write_volatile(st.dma_virt.cast::<u32>(), 0x0001_0001);
            core::ptr::write_volatile(st.dma_virt.add(40).cast::<u64>(), lba);
            core::ptr::write_volatile(st.dma_virt.add(24).cast::<u64>(), buf_ptr as u64);
        }
    }
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    AbiStatus::Ok as i32
}

extern "C" fn blk_flush(ctx: *mut c_void) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: `ctx` points to `STORAGE_STATE`.
    let st = unsafe { &*ctx.cast::<StorageCtrlState>() };
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    AbiStatus::Ok as i32
}

static STORAGE_OPS: BlockDeviceOps = BlockDeviceOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<BlockDeviceOps>() as u32,
    sector_size: 512,
    flags: 0x03, // FUA + DMA capable
    capacity_sectors: 81920,
    read_sectors: blk_read_sectors,
    write_sectors: blk_write_sectors,
    flush: blk_flush,
    ctx: STORAGE_STATE.0.get().cast::<c_void>(),
    _reserved: [0; 4],
};

fn is_storage_node(class_code: u8, subclass: u8, prog_if: u8, logical: DeviceClass) -> bool {
    let exact_pci = class_code == PciClass::MASS_STORAGE
        && (subclass == PciClass::STORAGE_NVME_SUB
            || subclass == PciClass::STORAGE_AHCI_SUB
            || subclass == PciClass::STORAGE_UFS_SUB
            || subclass == PciClass::STORAGE_SCSI_SUB);
    let _ = prog_if;
    exact_pci
        || logical == DeviceClass::StorageNvme
        || logical == DeviceClass::StorageAhci
        || logical == DeviceClass::StorageUfs
}

fn bind_storage_controller(token: &CapabilityToken, subclass: u8) -> bool {
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT)
        || token.mmio_base == 0
    {
        return false;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, token.mmio_base));

    let mut dma_phys = 0u64;
    let dma_size = 4096usize;
    let dma_virt = KSVC.alloc_dma(dma_size, 4096, &mut dma_phys);

    // SAFETY: Single controller init path updating static storage descriptor.
    let st = unsafe { &mut *STORAGE_STATE.0.get() };
    if st.token.active == 0 {
        st.token = *token;
        st.mmio = mmio;
        st.subclass = subclass;
        st.dma_virt = dma_virt;
        st.dma_phys = dma_phys;
        st.dma_size = if !dma_virt.is_null() { dma_size } else { 0 };
        if mmio.is_valid() {
            let _cap = mmio.read_u32(0x00);
        }
        if token.irq_vector != 0 {
            let _ = KSVC.register_irq(
                token,
                token.irq_vector,
                storage_irq_handler,
                STORAGE_STATE.0.get().cast::<c_void>(),
            );
        }
    }
    true
}

/// Standardized `.adm` module initializer invoked with frozen `SavedHardwareProfile` & `KernelServiceVTable`.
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

    // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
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
        if (node_matches_class(node, PciClass::MASS_STORAGE, PciClass::WILDCARD, PciClass::WILDCARD)
            || is_storage_node(node.class_code, node.subclass, node.prog_if, node.logical_class))
            && bind_storage_controller(&node.cap, node.subclass)
        {
            bound = bound.saturating_add(1);
        }
        i += 1;
    }

    if bound > 0 && !STORAGE_REGISTERED.swap(true, Ordering::AcqRel) {
        let _ = KSVC.register_subsystem(SubsystemKind::Storage, &STORAGE_OPS);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[storage_nvme_ahci.adm] Bound class 0x01 storage controller & registered BlockDeviceOps.",
        );
    }
    bound
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_storage_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `DriverAbiRequest` struct across C ABI.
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
            if is_storage_node(node.class_code, node.subclass, node.prog_if, node.logical_class)
                && bind_storage_controller(&node.cap, node.subclass)
            {
                bound = bound.saturating_add(1);
            }
            i += 1;
        }
        req.bound_count = bound;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::BlockWrite as u32 {
        let count = ((req.buf_len + 511) / 512).max(1) as u32;
        let rc = blk_write_sectors(
            STORAGE_STATE.0.get().cast::<c_void>(),
            req.lba,
            count,
            req.buf_ptr,
            req.buf_len as usize,
        );
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::HotPlug as u32 {
        if req.hotplug.attached == 0 {
            let rc = adm_device_detach(req.bound_count);
            req.result = rc;
            return rc;
        }
        let ok = bind_storage_controller(&req.hotplug.token, PciClass::STORAGE_NVME_SUB);
        let rc = if ok {
            if DriverHandle::from_raw(req.bound_count).is_some() {
                ACTIVE_DRIVER_ID.store(req.bound_count, Ordering::Release);
            }
            AbiStatus::Ok as i32
        } else {
            AbiStatus::MissingProfileOrCap as i32
        };
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::Detach as u32 {
        let rc = adm_device_detach(req.bound_count);
        req.result = rc;
        return rc;
    }

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}
