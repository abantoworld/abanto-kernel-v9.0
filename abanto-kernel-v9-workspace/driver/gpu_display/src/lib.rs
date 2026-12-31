#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal GPU & Display Controller Driver (`gpu_display.adm`).
//! Dynamically discovers & binds PCI Class `0x03` controllers (`0x00` VGA/GPU, `0x02` 3D,
//! `0x80` VirtIO-GPU / Display) plus firmware GOP scanouts, and registers `DisplayDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, CapPerm, CapabilityToken,
    DeviceClass, DisplayDeviceOps, DriverAbiOp, DriverAbiRequest, DriverHandle, FbInfo,
    KernelServiceVTable, KlogLevel, PciClass, SavedHardwareProfile, SubsystemKind,
    ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_GPU_DISPLAY_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: PciClass::DISPLAY,
    subclass_match: PciClass::DISPLAY_VGA_SUB,
    prog_if_match: PciClass::WILDCARD,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"gpu_display.adm\0\0\0\0\0",
};

struct GpuCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    fb: FbInfo,
    cmd_ring_virt: *mut u8,
    cmd_ring_phys: u64,
    cmds_submitted: u64,
}

struct SyncGpuState(UnsafeCell<GpuCtrlState>);
// SAFETY: Initialized once in `adm_module_init` and accessed through C-ABI display callbacks.
unsafe impl Sync for SyncGpuState {}

static GPU_STATE: SyncGpuState = SyncGpuState(UnsafeCell::new(GpuCtrlState {
    token: CapabilityToken::empty(),
    mmio: MmioRegion::empty(),
    fb: FbInfo::empty(),
    cmd_ring_virt: core::ptr::null_mut(),
    cmd_ring_phys: 0,
    cmds_submitted: 0,
}));

struct SyncGpuOps(UnsafeCell<DisplayDeviceOps>);
// SAFETY: Populated prior to `register_subsystem` and immutable afterwards.
unsafe impl Sync for SyncGpuOps {}

static GPU_OPS: SyncGpuOps = SyncGpuOps(UnsafeCell::new(DisplayDeviceOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<DisplayDeviceOps>() as u32,
    width: 0,
    height: 0,
    stride_pixels: 0,
    pixel_format: 32,
    fb_phys_addr: 0,
    fb_size_bytes: 0,
    get_scanout: gpu_get_scanout,
    modeset: gpu_modeset,
    submit_cmd_buf: gpu_submit_cmd_buf,
    ctx: GPU_STATE.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

static GPU_REGISTERED: AtomicBool = AtomicBool::new(false);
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
            GPU_REGISTERED.store(false, Ordering::Release);
            // SAFETY: Detach frees command DMA ring and clears GPU descriptor exclusively.
            let st = unsafe { &mut *GPU_STATE.0.get() };
            if !st.cmd_ring_virt.is_null() {
                let _ = KSVC.free_dma(st.cmd_ring_virt, 4096);
            }
            st.cmd_ring_virt = core::ptr::null_mut();
            st.cmd_ring_phys = 0;
            st.mmio = MmioRegion::empty();
            st.token = CapabilityToken::empty();
            st.cmds_submitted = 0;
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

extern "C" fn gpu_get_scanout(ctx: *mut c_void, out_fb: *mut FbInfo) -> i32 {
    if ctx.is_null() || out_fb.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: `ctx` points to `GPU_STATE` and caller provides a valid writable `FbInfo`.
    let st = unsafe { &*ctx.cast::<GpuCtrlState>() };
    // SAFETY: `out_fb` is non-null valid caller memory.
    unsafe { core::ptr::write_unaligned(out_fb, st.fb) };
    AbiStatus::Ok as i32
}

extern "C" fn gpu_modeset(ctx: *mut c_void, width: u32, height: u32, bpp: u32) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if width == 0 || height == 0 || (bpp != 24 && bpp != 32) {
        return AbiStatus::InvalidBuffer as i32;
    }
    // SAFETY: `ctx` points to `GPU_STATE`.
    let st = unsafe { &mut *ctx.cast::<GpuCtrlState>() };
    if st.fb.width == width && st.fb.height == height && st.fb.pixel_format == bpp {
        return AbiStatus::Ok as i32;
    }
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    AbiStatus::Ok as i32
}

extern "C" fn gpu_submit_cmd_buf(ctx: *mut c_void, cmd_ptr: *const u8, cmd_len: usize) -> i32 {
    if ctx.is_null() || cmd_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if cmd_len == 0 || cmd_len > 4096 {
        return AbiStatus::InvalidBuffer as i32;
    }
    // SAFETY: `ctx` points to `GPU_STATE`.
    let st = unsafe { &mut *ctx.cast::<GpuCtrlState>() };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    if !st.cmd_ring_virt.is_null() {
        // SAFETY: `cmd_ring_virt` points to a 4096-byte DMA command buffer.
        unsafe { core::ptr::copy_nonoverlapping(cmd_ptr, st.cmd_ring_virt, cmd_len) };
    }
    st.cmds_submitted = st.cmds_submitted.saturating_add(1);
    AbiStatus::Ok as i32
}

fn bind_gpu_controller(token: &CapabilityToken, fb: &FbInfo) -> bool {
    if token.active == 0 || !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return false;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, token.mmio_base));

    let mut dma_phys = 0u64;
    let dma_virt = KSVC.alloc_dma(4096, 4096, &mut dma_phys);

    // SAFETY: Single initialization path updating static GPU controller state.
    let st = unsafe { &mut *GPU_STATE.0.get() };
    if st.token.active == 0 {
        st.token = *token;
        st.mmio = mmio;
        st.fb = *fb;
        st.cmd_ring_virt = dma_virt;
        st.cmd_ring_phys = dma_phys;
        if mmio.is_valid() {
            let _ = mmio.read_u32(0x00);
        }
        // SAFETY: Populating `GPU_OPS` prior to subsystem publication.
        let ops = unsafe { &mut *GPU_OPS.0.get() };
        ops.width = fb.width;
        ops.height = fb.height;
        ops.stride_pixels = fb.stride_pixels;
        ops.pixel_format = fb.pixel_format;
        ops.fb_phys_addr = fb.phys_addr;
        ops.fb_size_bytes = fb.size_bytes;
    }
    true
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
        let is_gpu =
            node_matches_class(node, PciClass::DISPLAY, PciClass::WILDCARD, PciClass::WILDCARD)
                || node.logical_class == DeviceClass::DisplayGpu;
        if is_gpu && bind_gpu_controller(&node.cap, &prof.fb) {
            bound = bound.saturating_add(1);
        }
        i += 1;
    }

    if bound == 0 && prof.fb.phys_addr != 0 {
        let gop_tok = CapabilityToken {
            slot_id: 1,
            generation: prof.generation.max(1),
            perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::FB_PRESENT,
            node_index: 0,
            class: DeviceClass::DisplayGpu as u8,
            active: 1,
            mmio_base: prof.fb.phys_addr,
            mmio_size: prof.fb.size_bytes,
            irq_vector: 0,
            nonce: prof.crc32,
        };
        if bind_gpu_controller(&gop_tok, &prof.fb) {
            bound = 1;
        }
    }

    if bound > 0 && !GPU_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: `GPU_OPS` populated above prior to registration.
        let ops_ref: &'static DisplayDeviceOps = unsafe { &*GPU_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::Display, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[gpu_display.adm] Bound class 0x03 display controller & registered DisplayDeviceOps.",
        );
    }
    bound
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_gpu_display_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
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
            let is_gpu = node_matches_class(
                node,
                PciClass::DISPLAY,
                PciClass::WILDCARD,
                PciClass::WILDCARD,
            ) || node.logical_class == DeviceClass::DisplayGpu;
            if is_gpu && bind_gpu_controller(&node.cap, &prof.fb) {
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
        let ok = bind_gpu_controller(&req.hotplug.token, &FbInfo::empty());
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
