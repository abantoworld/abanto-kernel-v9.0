#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal GPU & Display Controller Driver (`gpu_display.adm`).
//! Dynamically discovers & binds PCI Class `0x03` controllers (`0x00` VGA/GPU, `0x02` 3D,
//! `0x80` VirtIO-GPU / Display) plus firmware GOP scanouts, and registers `DisplayDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, CapPerm, CapabilityToken,
    DeviceClass, DeviceLifecycleState, DisplayDeviceOps, DriverAbiOp, DriverAbiRequest, DriverHandle,
    FbInfo, KernelServiceVTable, KlogLevel, LiveDeviceRegistry, PciClass, PowerState,
    SavedHardwareProfile, SubsystemKind, ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID,
    MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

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

#[derive(Clone, Copy)]
struct GpuCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    fb: FbInfo,
    cmd_ring_virt: *mut u8,
    cmd_ring_phys: u64,
    cmds_submitted: u64,
}

impl GpuCtrlState {
    const fn empty() -> Self {
        Self {
            token: CapabilityToken::empty(),
            mmio: MmioRegion::empty(),
            fb: FbInfo::empty(),
            cmd_ring_virt: core::ptr::null_mut(),
            cmd_ring_phys: 0,
            cmds_submitted: 0,
        }
    }
}

struct SyncGpuSlots(UnsafeCell<[GpuCtrlState; MAX_DRIVER_SLOTS]>);
// SAFETY: Managed sequentially per slot across C-ABI driver callbacks.
unsafe impl Sync for SyncGpuSlots {}

static GPU_SLOTS: SyncGpuSlots =
    SyncGpuSlots(UnsafeCell::new([const { GpuCtrlState::empty() }; MAX_DRIVER_SLOTS]));

struct SyncFbCache(UnsafeCell<FbInfo>);
// SAFETY: Populated during init/BindAll/HotPlug from verified hardware/boot handoff info.
unsafe impl Sync for SyncFbCache {}

static BOOT_FB_INFO: SyncFbCache = SyncFbCache(UnsafeCell::new(FbInfo::empty()));

struct SyncGpuOps(UnsafeCell<DisplayDeviceOps>);
// SAFETY: Populated prior to `register_subsystem` and updated sequentially on bind/modeset.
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
    ctx: GPU_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

static GPU_REGISTERED: AtomicBool = AtomicBool::new(false);
static SLOT_DRIVER_IDS: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_LAST_DETACHED: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_NEXT_GEN: [AtomicU16; MAX_DRIVER_SLOTS] =
    [const { AtomicU16::new(1) }; MAX_DRIVER_SLOTS];
static PRIMARY_SLOT: AtomicU32 = AtomicU32::new(0);

#[inline]
fn cache_runtime_fb(fb: &FbInfo) {
    if fb.width > 0 && fb.height > 0 {
        // SAFETY: Single driver initialization context caching verified runtime `FbInfo`.
        unsafe { *BOOT_FB_INFO.0.get() = *fb };
    }
}

fn resolve_hotplug_fb(req: &DriverAbiRequest) -> FbInfo {
    if !req.buf_ptr.is_null() && (req.buf_len as usize) >= core::mem::size_of::<FbInfo>() {
        // SAFETY: Caller explicitly provided an `FbInfo` buffer in `req.buf_ptr`.
        let passed = unsafe { core::ptr::read_unaligned(req.buf_ptr.cast::<FbInfo>()) };
        if passed.width > 0 && passed.height > 0 {
            cache_runtime_fb(&passed);
            return passed;
        }
    }
    if !req.profile_ptr.is_null() {
        // SAFETY: Caller passed a sealed `SavedHardwareProfile` pointer.
        let prof = unsafe { &*req.profile_ptr };
        if prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>()) == AbiStatus::Ok as i32
            && prof.fb.width > 0
            && prof.fb.height > 0
        {
            cache_runtime_fb(&prof.fb);
            return prof.fb;
        }
    }
    // SAFETY: Read cached runtime `FbInfo` captured during boot/init.
    let cached = unsafe { *BOOT_FB_INFO.0.get() };
    if cached.width > 0 && cached.height > 0 {
        return cached;
    }

    // Derive bounded scanout geometry from active MMIO / BAR capability if firmware GOP was absent.
    let tok = &req.hotplug.token;
    let ops = unsafe { &*GPU_OPS.0.get() };
    if ops.width > 0 && ops.height > 0 {
        return FbInfo {
            phys_addr: if ops.fb_phys_addr != 0 { ops.fb_phys_addr } else { tok.mmio_base },
            size_bytes: if ops.fb_size_bytes != 0 { ops.fb_size_bytes } else { tok.mmio_size },
            width: ops.width,
            height: ops.height,
            stride_pixels: ops.stride_pixels.max(ops.width),
            pixel_format: if ops.pixel_format != 0 { ops.pixel_format } else { 32 },
        };
    }

    let fb_size = if tok.mmio_size > 0 { tok.mmio_size } else { 1024 * 768 * 4 };
    FbInfo {
        phys_addr: tok.mmio_base,
        size_bytes: fb_size,
        width: 1024,
        height: 768,
        stride_pixels: 1024,
        pixel_format: 32,
    }
}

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

fn adm_device_detach_impl(driver_id: u32) -> i32 {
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
                GPU_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach frees command DMA ring and clears only this slot's GPU state.
            let slots = unsafe { &mut *GPU_SLOTS.0.get() };
            let st = &mut slots[idx];
            if !st.cmd_ring_virt.is_null() {
                let _ = KSVC.free_dma(st.cmd_ring_virt, 4096);
            }
            *st = GpuCtrlState::empty();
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn adm_device_detach(driver_id: u32) -> i32 {
    adm_device_detach_impl(driver_id)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn adm_device_detach(driver_id: u32) -> i32 {
    adm_device_detach_impl(driver_id)
}

fn active_gpu_slot<'a>(ctx: *mut c_void) -> Option<&'a mut GpuCtrlState> {
    if ctx.is_null() {
        return None;
    }
    let slots = unsafe { &mut *ctx.cast::<[GpuCtrlState; MAX_DRIVER_SLOTS]>() };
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

#[inline]
fn refresh_gpu_mmio(st: &mut GpuCtrlState) {
    if st.token.active != 0 && st.token.mmio_base != 0 {
        st.mmio = KSVC
            .map_mmio(&st.token)
            .unwrap_or_else(|| MmioRegion::from_token(&st.token, 0));
    }
}

fn gpu_get_scanout_impl(ctx: *mut c_void, out_fb: *mut FbInfo) -> i32 {
    if ctx.is_null() || out_fb.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let Some(st) = active_gpu_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    // SAFETY: `out_fb` is non-null valid caller memory.
    unsafe { core::ptr::write_unaligned(out_fb, st.fb) };
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn gpu_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    gpu_on_power_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn gpu_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    gpu_on_power_state_change_impl(ctx, driver_id, action, target_state)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn gpu_get_scanout(ctx: *mut c_void, out_fb: *mut FbInfo) -> i32 {
    gpu_get_scanout_impl(ctx, out_fb)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn gpu_get_scanout(ctx: *mut c_void, out_fb: *mut FbInfo) -> i32 {
    gpu_get_scanout_impl(ctx, out_fb)
}

fn gpu_modeset_impl(ctx: *mut c_void, width: u32, height: u32, bpp: u32) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if width == 0 || height == 0 || (bpp != 24 && bpp != 32) {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_gpu_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.fb.width == width && st.fb.height == height && st.fb.pixel_format == bpp {
        return AbiStatus::Ok as i32;
    }
    refresh_gpu_mmio(st);
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    st.fb.width = width;
    st.fb.height = height;
    st.fb.stride_pixels = st.fb.stride_pixels.max(width);
    st.fb.pixel_format = bpp;
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn gpu_modeset(ctx: *mut c_void, width: u32, height: u32, bpp: u32) -> i32 {
    gpu_modeset_impl(ctx, width, height, bpp)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn gpu_modeset(ctx: *mut c_void, width: u32, height: u32, bpp: u32) -> i32 {
    gpu_modeset_impl(ctx, width, height, bpp)
}

fn gpu_submit_cmd_buf_impl(ctx: *mut c_void, cmd_ptr: *const u8, cmd_len: usize) -> i32 {
    if ctx.is_null() || cmd_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if cmd_len == 0 || cmd_len > 4096 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_gpu_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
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

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn gpu_submit_cmd_buf(ctx: *mut c_void, cmd_ptr: *const u8, cmd_len: usize) -> i32 {
    gpu_submit_cmd_buf_impl(ctx, cmd_ptr, cmd_len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn gpu_submit_cmd_buf(ctx: *mut c_void, cmd_ptr: *const u8, cmd_len: usize) -> i32 {
    gpu_submit_cmd_buf_impl(ctx, cmd_ptr, cmd_len)
}

fn gpu_on_power_state_change_impl(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        GPU_SLOTS.0.get()
    } else {
        ctx.cast::<[GpuCtrlState; MAX_DRIVER_SLOTS]>()
    };
    let quiesce_gpu = |st: &mut GpuCtrlState, pstate: PowerState| {
        if st.token.active == 0 {
            return;
        }
        if pstate != PowerState::Active {
            if st.mmio.is_valid() {
                let _ = st.mmio.read_u32(0x00);
            }
            if !st.cmd_ring_virt.is_null() {
                // SAFETY: `cmd_ring_virt` holds a 4096-byte DMA command buffer.
                unsafe { core::ptr::write_volatile(st.cmd_ring_virt.cast::<u32>(), 0) };
            }
        }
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
        // SAFETY: Validated slot index within driver-owned `GPU_SLOTS`.
        let st = unsafe { &mut (*slots_ptr)[idx] };
        quiesce_gpu(st, state);
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast power state transition across all active GPU slots while preserving `BOOT_FB_INFO`.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        quiesce_gpu(&mut slots[i], state);
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

fn bind_gpu_controller_slot(slot_idx: usize, token: &CapabilityToken, fb: &FbInfo) -> bool {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return false;
    }
    if token.active == 0 || !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return false;
    }
    cache_runtime_fb(fb);
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, 0));

    // SAFETY: Updating exclusive slot entry sequentially.
    let slots = unsafe { &mut *GPU_SLOTS.0.get() };
    let st = &mut slots[slot_idx];
    if st.cmd_ring_virt.is_null() {
        let mut dma_phys = 0u64;
        let dma_virt = KSVC.alloc_dma(4096, 4096, &mut dma_phys);
        st.cmd_ring_virt = dma_virt;
        st.cmd_ring_phys = dma_phys;
    }
    st.token = *token;
    st.mmio = mmio;
    st.fb = *fb;
    if mmio.is_valid() {
        let _ = mmio.read_u32(0x00);
    }

    PRIMARY_SLOT.store(slot_idx as u32, Ordering::Release);
    // SAFETY: Populating `GPU_OPS` prior to subsystem publication / hot-plug update.
    let ops = unsafe { &mut *GPU_OPS.0.get() };
    ops.width = fb.width;
    ops.height = fb.height;
    ops.stride_pixels = fb.stride_pixels;
    ops.pixel_format = fb.pixel_format;
    ops.fb_phys_addr = fb.phys_addr;
    ops.fb_size_bytes = fb.size_bytes;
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

fn bind_from_live_registry(reg: &LiveDeviceRegistry, fb: &FbInfo, bound: &mut i32) {
    if !reg.is_valid_header() {
        return;
    }
    let gen = (reg.generation_seq.load(Ordering::Acquire) as u32).max(1);
    for (idx, slot) in reg.slots_slice().iter().enumerate() {
        if slot.lifecycle == DeviceLifecycleState::Empty
            || slot.lifecycle == DeviceLifecycleState::Detached
            || slot.lifecycle == DeviceLifecycleState::Quarantined
        {
            continue;
        }
        if slot.class_code == PciClass::DISPLAY
            && slot.bars[0].active != 0
            && slot.bars[0].is_io == 0
            && slot.bars[0].phys_addr != 0
        {
            let tok = CapabilityToken {
                slot_id: (idx as u32) + 1,
                generation: slot.slot_generation.max(gen),
                perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::FB_PRESENT,
                node_index: idx as u16,
                class: DeviceClass::DisplayGpu as u8,
                active: 1,
                mmio_base: slot.bars[0].phys_addr,
                mmio_size: slot.bars[0].size.max(0x1000),
                irq_vector: if slot.irq_line != 0 { slot.irq_line } else { slot.gsi },
                nonce: slot.nonce,
            };
            let slot_idx = (*bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_gpu_controller_slot(slot_idx, &tok, fb) {
                *bound = bound.saturating_add(1);
            }
        }
    }
}

fn adm_module_init_impl(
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
    cache_runtime_fb(&prof.fb);

    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut bound = 0i32;
    let mut i = 0usize;
    while i < ncnt {
        let node = &prof.nodes[i];
        let is_gpu =
            node_matches_class(node, PciClass::DISPLAY, PciClass::WILDCARD, PciClass::WILDCARD)
                || node.logical_class == DeviceClass::DisplayGpu;
        if is_gpu {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_gpu_controller_slot(slot_idx, &node.cap, &prof.fb) {
                bound = bound.saturating_add(1);
            }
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
            mmio_size: prof.fb.size_bytes.max(0x1000),
            irq_vector: 0,
            nonce: prof.crc32,
        };
        if bind_gpu_controller_slot(0, &gop_tok, &prof.fb) {
            bound = 1;
        }
    }

    if bound > 0 && !GPU_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: `GPU_OPS` populated above prior to registration.
        unsafe { (*GPU_OPS.0.get()).set_power_hook(gpu_on_power_state_change) };
        let ops_ref: &'static DisplayDeviceOps = unsafe { &*GPU_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::Display, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[gpu_display.adm] Bound class 0x03 display controller & registered DisplayDeviceOps.",
        );
    }
    bound
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn adm_module_init(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    adm_module_init_impl(prof_ptr, svc_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn adm_module_init(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    adm_module_init_impl(prof_ptr, svc_ptr)
}

fn abanto_drv_gpu_display_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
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
        let mut rc = adm_module_init_impl(req.profile_ptr, svc_ptr);
        if rc == 0 && !req.live_registry_ptr.is_null() {
            // SAFETY: Kernel passed valid `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            // SAFETY: Read cached `BOOT_FB_INFO` captured during `adm_module_init_impl`.
            let fb = unsafe { *BOOT_FB_INFO.0.get() };
            let mut extra = 0i32;
            bind_from_live_registry(reg, &fb, &mut extra);
            if extra > 0 && !GPU_REGISTERED.swap(true, Ordering::AcqRel) {
                unsafe { (*GPU_OPS.0.get()).set_power_hook(gpu_on_power_state_change) };
                let ops_ref: &'static DisplayDeviceOps = unsafe { &*GPU_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Display, ops_ref);
            }
            rc = extra;
        }
        if rc >= 0 {
            req.bound_count = rc as u32;
            req.result = AbiStatus::Ok as i32;
            return AbiStatus::Ok as i32;
        }
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::BindAll as u32 {
        let mut bound = 0i32;
        // SAFETY: Read cached runtime `FbInfo`.
        let mut fb = unsafe { *BOOT_FB_INFO.0.get() };
        if !req.profile_ptr.is_null() {
            // SAFETY: Caller passes a valid sealed `SavedHardwareProfile`.
            let prof = unsafe { &*req.profile_ptr };
            if prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>()) == AbiStatus::Ok as i32 {
                cache_runtime_fb(&prof.fb);
                fb = prof.fb;
            }
        }
        if !req.live_registry_ptr.is_null() {
            // SAFETY: Kernel passed valid `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            bind_from_live_registry(reg, &fb, &mut bound);
        }
        if bound == 0 {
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
            cache_runtime_fb(&prof.fb);
            let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
            let mut i = 0usize;
            while i < ncnt {
                let node = &prof.nodes[i];
                let is_gpu = node_matches_class(
                    node,
                    PciClass::DISPLAY,
                    PciClass::WILDCARD,
                    PciClass::WILDCARD,
                ) || node.logical_class == DeviceClass::DisplayGpu;
                if is_gpu {
                    let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                    if bind_gpu_controller_slot(slot_idx, &node.cap, &prof.fb) {
                        bound = bound.saturating_add(1);
                    }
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
                    mmio_size: prof.fb.size_bytes.max(0x1000),
                    irq_vector: 0,
                    nonce: prof.crc32,
                };
                if bind_gpu_controller_slot(0, &gop_tok, &prof.fb) {
                    bound = 1;
                }
            }
        }
        req.bound_count = bound.max(0) as u32;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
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
        let fb = resolve_hotplug_fb(req);
        let ok = bind_gpu_controller_slot(slot_idx, &req.hotplug.token, &fb);
        let rc = if ok {
            SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
            if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
                SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
            }
            if !GPU_REGISTERED.swap(true, Ordering::AcqRel) {
                // SAFETY: `GPU_OPS` populated by `bind_gpu_controller_slot`.
                unsafe { (*GPU_OPS.0.get()).set_power_hook(gpu_on_power_state_change) };
                let ops_ref: &'static DisplayDeviceOps = unsafe { &*GPU_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Display, ops_ref);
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
        let rc = gpu_on_power_state_change(
            GPU_SLOTS.0.get().cast::<c_void>(),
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drv_gpu_display_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_gpu_display_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_gpu_display_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_gpu_display_entry_impl(req_ptr)
}
