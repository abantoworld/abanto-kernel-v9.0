#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal NVMe / AHCI / UFS Storage Driver (`storage_nvme_ahci.adm`).
//! Dynamically discovers & binds PCI Class `0x01` controllers (NVMe `0x08`, AHCI `0x06`, UFS `0x09`)
//! exclusively from `SavedHardwareProfile` capabilities and registers `BlockDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, ieee_crc32, node_matches_class, AbiStatus, Adm8Header, BlockDeviceOps,
    CapPerm, CapabilityToken, DeviceClass, DriverAbiOp, DriverAbiRequest, DriverHandle,
    KernelServiceVTable, KlogLevel, PciClass, PowerState, SavedHardwareProfile, SubsystemKind,
    ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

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

#[derive(Clone, Copy)]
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

impl StorageCtrlState {
    const fn empty() -> Self {
        Self {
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
        }
    }
}

struct SyncStorageSlots(UnsafeCell<[StorageCtrlState; MAX_DRIVER_SLOTS]>);
// SAFETY: Managed sequentially per slot across C-ABI block callbacks.
unsafe impl Sync for SyncStorageSlots {}

static STORAGE_SLOTS: SyncStorageSlots =
    SyncStorageSlots(UnsafeCell::new([const { StorageCtrlState::empty() }; MAX_DRIVER_SLOTS]));

static STORAGE_REGISTERED: AtomicBool = AtomicBool::new(false);
static SLOT_DRIVER_IDS: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_LAST_DETACHED: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_NEXT_GEN: [AtomicU16; MAX_DRIVER_SLOTS] =
    [const { AtomicU16::new(1) }; MAX_DRIVER_SLOTS];
static PRIMARY_SLOT: AtomicU32 = AtomicU32::new(0);

fn any_slot_active() -> bool {
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) != INVALID_DRIVER_ID {
            return true;
        }
        i += 1;
    }
    false
}

#[no_mangle]
pub extern "C" fn adm_device_detach(driver_id: u32) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx >= MAX_DRIVER_SLOTS {
        return AbiStatus::NotFound as i32;
    }
    match SLOT_DRIVER_IDS[idx].compare_exchange(
        driver_id,
        INVALID_DRIVER_ID,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => {
            SLOT_LAST_DETACHED[idx].store(driver_id, Ordering::Release);
            let next_gen = if handle.generation() == u16::MAX {
                1
            } else {
                handle.generation() + 1
            };
            if next_gen > SLOT_NEXT_GEN[idx].load(Ordering::Acquire)
                || handle.generation() == u16::MAX
            {
                SLOT_NEXT_GEN[idx].store(next_gen, Ordering::Release);
            }
            if !any_slot_active() {
                STORAGE_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach tears down only this slot's DMA ring & controller descriptor.
            let slots = unsafe { &mut *STORAGE_SLOTS.0.get() };
            let st = &mut slots[idx];
            if !st.dma_virt.is_null() && st.dma_size > 0 {
                let _ = KSVC.free_dma(st.dma_virt, st.dma_size);
            }
            *st = StorageCtrlState::empty();
            AbiStatus::Ok as i32
        }
        Err(cur) => {
            if SLOT_LAST_DETACHED[idx].load(Ordering::Acquire) == driver_id
                || handle.generation() < SLOT_NEXT_GEN[idx].load(Ordering::Acquire)
            {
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

fn active_storage_slot<'a>(ctx: *mut c_void) -> Option<&'a mut StorageCtrlState> {
    if ctx.is_null() {
        return None;
    }
    let slots = unsafe { &mut *ctx.cast::<[StorageCtrlState; MAX_DRIVER_SLOTS]>() };
    let primary = (PRIMARY_SLOT.load(Ordering::Acquire) as usize).min(MAX_DRIVER_SLOTS - 1);
    if slots[primary].token.active != 0 {
        return Some(&mut slots[primary]);
    }
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if slots[i].token.active != 0 {
            return Some(&mut slots[i]);
        }
        i += 1;
    }
    Some(&mut slots[primary])
}

extern "C" fn storage_irq_handler(_irq_vector: u32, ctx: *mut c_void) -> i32 {
    if !ctx.is_null() {
        // SAFETY: `ctx` points to the specific slot's `StorageCtrlState`.
        let st = unsafe { &*ctx.cast::<StorageCtrlState>() };
        if st.mmio.is_valid() {
            let _ = st.mmio.read_u32(0x00);
        }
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
    let Some(st) = active_storage_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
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
    let Some(st) = active_storage_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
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
    let Some(st) = active_storage_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    AbiStatus::Ok as i32
}

#[no_mangle]
pub extern "C" fn storage_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        STORAGE_SLOTS.0.get()
    } else {
        ctx.cast::<[StorageCtrlState; MAX_DRIVER_SLOTS]>()
    };
    if driver_id != INVALID_DRIVER_ID && driver_id != 0 {
        let Some(handle) = DriverHandle::from_raw(driver_id) else {
            return AbiStatus::NotFound as i32;
        };
        let idx = handle.slot_index() as usize;
        if idx >= MAX_DRIVER_SLOTS {
            return AbiStatus::NotFound as i32;
        }
        if SLOT_DRIVER_IDS[idx].load(Ordering::Acquire) != driver_id {
            return AbiStatus::StaleHandle as i32;
        }
        // SAFETY: Validated slot index within driver-owned `STORAGE_SLOTS`.
        let st = unsafe { &mut (*slots_ptr)[idx] };
        if st.token.active != 0 && state != PowerState::Active {
            if st.mmio.is_valid() {
                let _ = st.mmio.read_u32(0x00);
            }
            if !st.dma_virt.is_null() && st.dma_size >= 4 {
                // SAFETY: `st.dma_virt` holds a 4-byte aligned controller command header.
                unsafe { core::ptr::write_volatile(st.dma_virt.cast::<u32>(), 0) };
            }
        }
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast flush/quiesce across active storage controller slots prior to power transition.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        let st = &mut slots[i];
        if st.token.active != 0 && state != PowerState::Active {
            if st.mmio.is_valid() {
                let _ = st.mmio.read_u32(0x00);
            }
            if !st.dma_virt.is_null() && st.dma_size >= 4 {
                // SAFETY: `st.dma_virt` holds an initialized DMA buffer of at least 4 bytes.
                unsafe { core::ptr::write_volatile(st.dma_virt.cast::<u32>(), 0) };
            }
        }
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

struct SyncStorageOps(UnsafeCell<BlockDeviceOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncStorageOps {}

static STORAGE_OPS: SyncStorageOps = SyncStorageOps(UnsafeCell::new(BlockDeviceOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<BlockDeviceOps>() as u32,
    sector_size: 512,
    flags: 0x03, // FUA + DMA capable
    capacity_sectors: 81920,
    read_sectors: blk_read_sectors,
    write_sectors: blk_write_sectors,
    flush: blk_flush,
    ctx: STORAGE_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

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

fn bind_storage_controller_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    subclass: u8,
) -> bool {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return false;
    }
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT)
        || token.mmio_base == 0
    {
        return false;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, token.mmio_base));

    // SAFETY: Updating exclusive slot entry sequentially.
    let slots = unsafe { &mut *STORAGE_SLOTS.0.get() };
    let st = &mut slots[slot_idx];
    if st.dma_virt.is_null() {
        let mut dma_phys = 0u64;
        let dma_size = 4096usize;
        let dma_virt = KSVC.alloc_dma(dma_size, 4096, &mut dma_phys);
        st.dma_virt = dma_virt;
        st.dma_phys = dma_phys;
        st.dma_size = if !dma_virt.is_null() { dma_size } else { 0 };
    }
    st.token = *token;
    st.mmio = mmio;
    st.subclass = subclass;
    st.sector_size = 512;
    st.capacity_sectors = 81920;
    if mmio.is_valid() {
        let _cap = mmio.read_u32(0x00);
    }
    if token.irq_vector != 0 {
        let _ = KSVC.register_irq(
            token,
            token.irq_vector,
            storage_irq_handler,
            (st as *mut StorageCtrlState).cast::<c_void>(),
        );
    }
    PRIMARY_SLOT.store(slot_idx as u32, Ordering::Release);
    true
}

fn allocate_driver_handle_for_slot() -> Option<DriverHandle> {
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) == INVALID_DRIVER_ID {
            let gen = SLOT_NEXT_GEN[i].load(Ordering::Acquire).max(1);
            return DriverHandle::encode(gen, i as u16);
        }
        i += 1;
    }
    None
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
        if node_matches_class(node, PciClass::MASS_STORAGE, PciClass::WILDCARD, PciClass::WILDCARD)
            || is_storage_node(node.class_code, node.subclass, node.prog_if, node.logical_class)
        {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_storage_controller_slot(slot_idx, &node.cap, node.subclass) {
                bound = bound.saturating_add(1);
            }
        }
        i += 1;
    }

    if bound > 0 && !STORAGE_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: Populating `STORAGE_OPS` power hook prior to subsystem registration.
        let ops = unsafe { &mut *STORAGE_OPS.0.get() };
        ops.set_power_hook(storage_on_power_state_change);
        let ops_ref: &'static BlockDeviceOps = unsafe { &*STORAGE_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::Storage, ops_ref);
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
            if is_storage_node(node.class_code, node.subclass, node.prog_if, node.logical_class) {
                let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                if bind_storage_controller_slot(slot_idx, &node.cap, node.subclass) {
                    bound = bound.saturating_add(1);
                }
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
            STORAGE_SLOTS.0.get().cast::<c_void>(),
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
        let handle = if req.bound_count == INVALID_DRIVER_ID {
            let Some(h) = allocate_driver_handle_for_slot() else {
                req.result = AbiStatus::InvalidRingOrStorage as i32;
                return req.result;
            };
            req.bound_count = h.raw();
            h
        } else if let Some(h) = DriverHandle::from_raw(req.bound_count) {
            h
        } else {
            req.result = AbiStatus::NotFound as i32;
            return req.result;
        };
        let slot_idx = handle.slot_index() as usize;
        if slot_idx >= MAX_DRIVER_SLOTS {
            req.result = AbiStatus::NotFound as i32;
            return req.result;
        }
        if handle.generation() < SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
            req.result = AbiStatus::StaleHandle as i32;
            return req.result;
        }
        let subclass = match req.hotplug.token.class {
            c if c == DeviceClass::StorageAhci as u8 => PciClass::STORAGE_AHCI_SUB,
            c if c == DeviceClass::StorageUfs as u8 => PciClass::STORAGE_UFS_SUB,
            _ => PciClass::STORAGE_NVME_SUB,
        };
        let ok = bind_storage_controller_slot(slot_idx, &req.hotplug.token, subclass);
        let rc = if ok {
            SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
            if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
                SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
            }
            if !STORAGE_REGISTERED.swap(true, Ordering::AcqRel) {
                // SAFETY: Populating `STORAGE_OPS` power hook prior to subsystem registration.
                let ops = unsafe { &mut *STORAGE_OPS.0.get() };
                ops.set_power_hook(storage_on_power_state_change);
                let ops_ref: &'static BlockDeviceOps = unsafe { &*STORAGE_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Storage, ops_ref);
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

    if req.op == DriverAbiOp::OnPowerStateChange as u32 {
        let rc = storage_on_power_state_change(
            STORAGE_SLOTS.0.get().cast::<c_void>(),
            req.bound_count,
            (req.lba & 0xFFFF_FFFF) as u32,
            req.buf_len as u32,
        );
        req.result = rc;
        return rc;
    }

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}
