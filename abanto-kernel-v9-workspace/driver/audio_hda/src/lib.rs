#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal Multimedia / HD Audio & AC'97 Driver (`audio_hda.adm`).
//! Dynamically discovers & binds PCI Class `0x04` devices (`0x03` Intel HDA, `0x01` AC'97/Audio)
//! via `SavedHardwareProfile` and registers `AudioDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, AudioDeviceOps, CapPerm,
    CapabilityToken, DeviceClass, DriverAbiOp, DriverAbiRequest, DriverHandle, KernelServiceVTable,
    KlogLevel, PciClass, PowerState, SavedHardwareProfile, SubsystemKind, ABANTO_ABI_VERSION,
    ADM8_MAGIC, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_AUDIO_HDA_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: PciClass::MULTIMEDIA,
    subclass_match: PciClass::AUDIO_HDA_SUB,
    prog_if_match: PciClass::WILDCARD,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"audio_hda.adm\0\0\0\0\0\0\0",
};

#[derive(Clone, Copy)]
struct AudioCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    corb_rirb_virt: *mut u8,
    corb_rirb_phys: u64,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
    running: u8,
    periods_submitted: u64,
}

impl AudioCtrlState {
    const fn empty() -> Self {
        Self {
            token: CapabilityToken::empty(),
            mmio: MmioRegion::empty(),
            corb_rirb_virt: core::ptr::null_mut(),
            corb_rirb_phys: 0,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            running: 0,
            periods_submitted: 0,
        }
    }
}

struct SyncAudioSlots(UnsafeCell<[AudioCtrlState; MAX_DRIVER_SLOTS]>);
// SAFETY: Managed sequentially per slot across C-ABI audio callbacks.
unsafe impl Sync for SyncAudioSlots {}

static AUDIO_SLOTS: SyncAudioSlots =
    SyncAudioSlots(UnsafeCell::new([const { AudioCtrlState::empty() }; MAX_DRIVER_SLOTS]));

static AUDIO_REGISTERED: AtomicBool = AtomicBool::new(false);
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
                AUDIO_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach frees only this slot's CORB/RIRB DMA page and resets its state cleanly.
            let slots = unsafe { &mut *AUDIO_SLOTS.0.get() };
            let st = &mut slots[idx];
            if !st.corb_rirb_virt.is_null() {
                let _ = KSVC.free_dma(st.corb_rirb_virt, 4096);
            }
            *st = AudioCtrlState::empty();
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

fn active_audio_slot<'a>(ctx: *mut c_void) -> Option<&'a mut AudioCtrlState> {
    if ctx.is_null() {
        return None;
    }
    // SAFETY: `ctx` points to `AUDIO_SLOTS` array.
    let slots = unsafe { &mut *ctx.cast::<[AudioCtrlState; MAX_DRIVER_SLOTS]>() };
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

extern "C" fn audio_irq_handler(_irq_vector: u32, ctx: *mut c_void) -> i32 {
    if !ctx.is_null() {
        // SAFETY: `ctx` points to this slot's `AudioCtrlState` (HDA INTSTS = 0x24).
        let st = unsafe { &*ctx.cast::<AudioCtrlState>() };
        if st.mmio.is_valid() {
            let _ = st.mmio.read_u32(0x24);
        }
    }
    AbiStatus::Ok as i32
}

extern "C" fn audio_configure_pcm(
    ctx: *mut c_void,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if sample_rate == 0
        || channels == 0
        || (bits_per_sample != 16 && bits_per_sample != 24 && bits_per_sample != 32)
    {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_audio_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    st.sample_rate = sample_rate;
    st.channels = channels;
    st.bits_per_sample = bits_per_sample;
    AbiStatus::Ok as i32
}

extern "C" fn audio_submit_dma_period(ctx: *mut c_void, buf_phys: u64, frames: u32) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if buf_phys == 0 || frames == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_audio_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    if !st.corb_rirb_virt.is_null() {
        // Record BDL descriptor entry `(buf_phys, byte_len)` in DMA buffer.
        let bytes = frames.saturating_mul((st.channels as u32) * ((st.bits_per_sample as u32) / 8));
        // SAFETY: `corb_rirb_virt` is a 4096-byte page allocated via `alloc_dma`.
        unsafe {
            core::ptr::write_volatile(st.corb_rirb_virt.cast::<u64>(), buf_phys);
            core::ptr::write_volatile(st.corb_rirb_virt.add(8).cast::<u32>(), bytes);
        }
    }
    st.periods_submitted = st.periods_submitted.saturating_add(1);
    AbiStatus::Ok as i32
}

extern "C" fn audio_capture_dma_period(ctx: *mut c_void, buf_phys: u64, frames: u32) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if buf_phys == 0 || frames == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_audio_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    AbiStatus::Ok as i32
}

extern "C" fn audio_set_playback_state(ctx: *mut c_void, running: u8) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let Some(st) = active_audio_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    st.running = (running != 0) as u8;
    AbiStatus::Ok as i32
}

#[no_mangle]
pub extern "C" fn audio_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        AUDIO_SLOTS.0.get()
    } else {
        ctx.cast::<[AudioCtrlState; MAX_DRIVER_SLOTS]>()
    };
    let quiesce_audio = |st: &mut AudioCtrlState, pstate: PowerState| {
        if st.token.active == 0 {
            return;
        }
        if pstate != PowerState::Active {
            st.running = 0;
            if st.mmio.is_valid() {
                let _ = st.mmio.read_u32(0x08);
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
        // SAFETY: Validated slot index within driver-owned `AUDIO_SLOTS`.
        let st = unsafe { &mut (*slots_ptr)[idx] };
        quiesce_audio(st, state);
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast power state transition across all active audio slots.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        quiesce_audio(&mut slots[i], state);
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

struct SyncAudioOps(UnsafeCell<AudioDeviceOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncAudioOps {}

static AUDIO_OPS: SyncAudioOps = SyncAudioOps(UnsafeCell::new(AudioDeviceOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<AudioDeviceOps>() as u32,
    sample_rate: 48_000,
    channels: 2,
    bits_per_sample: 16,
    flags: 0x01,
    configure_pcm: audio_configure_pcm,
    submit_dma_period: audio_submit_dma_period,
    capture_dma_period: audio_capture_dma_period,
    set_playback_state: audio_set_playback_state,
    ctx: AUDIO_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

fn bind_audio_controller_slot(slot_idx: usize, token: &CapabilityToken) -> bool {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return false;
    }
    if token.active == 0 || !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return false;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, token.mmio_base));

    // SAFETY: Sequential slot initialization path updating slot `slot_idx`.
    let slots = unsafe { &mut *AUDIO_SLOTS.0.get() };
    let st = &mut slots[slot_idx];
    if st.corb_rirb_virt.is_null() {
        let mut dma_phys = 0u64;
        let dma_virt = KSVC.alloc_dma(4096, 4096, &mut dma_phys);
        st.corb_rirb_virt = dma_virt;
        st.corb_rirb_phys = dma_phys;
    }
    st.token = *token;
    st.mmio = mmio;
    if mmio.is_valid() {
        // Probe HDA GCAP (0x00) / GCTL (0x08) safely.
        let _gcap = mmio.read_u16(0x00);
        let _gctl = mmio.read_u32(0x08);
    }
    if token.irq_vector != 0 {
        let _ = KSVC.register_irq(
            token,
            token.irq_vector,
            audio_irq_handler,
            (st as *mut AudioCtrlState).cast::<c_void>(),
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
        let is_audio = node_matches_class(
            node,
            PciClass::MULTIMEDIA,
            PciClass::AUDIO_HDA_SUB,
            PciClass::WILDCARD,
        ) || node_matches_class(
            node,
            PciClass::MULTIMEDIA,
            PciClass::AUDIO_AC97_SUB,
            PciClass::WILDCARD,
        ) || node.logical_class == DeviceClass::Audio;
        if is_audio {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_audio_controller_slot(slot_idx, &node.cap) {
                bound = bound.saturating_add(1);
            }
        }
        i += 1;
    }

    if bound > 0 && !AUDIO_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: Populating `AUDIO_OPS` power hook prior to subsystem registration.
        unsafe { (*AUDIO_OPS.0.get()).set_power_hook(audio_on_power_state_change) };
        let ops_ref: &'static AudioDeviceOps = unsafe { &*AUDIO_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::Audio, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[audio_hda.adm] Bound class 0x04 audio controller & registered AudioDeviceOps.",
        );
    }
    bound
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_audio_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `DriverAbiRequest` across C ABI.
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
            let is_audio = node_matches_class(
                node,
                PciClass::MULTIMEDIA,
                PciClass::WILDCARD,
                PciClass::WILDCARD,
            ) || node.logical_class == DeviceClass::Audio;
            if is_audio {
                let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                if bind_audio_controller_slot(slot_idx, &node.cap) {
                    bound = bound.saturating_add(1);
                }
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
        let ok = bind_audio_controller_slot(slot_idx, &req.hotplug.token);
        let rc = if ok {
            SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
            if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
                SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
            }
            if !AUDIO_REGISTERED.swap(true, Ordering::AcqRel) {
                // SAFETY: Populating `AUDIO_OPS` power hook prior to subsystem registration.
                unsafe { (*AUDIO_OPS.0.get()).set_power_hook(audio_on_power_state_change) };
                let ops_ref: &'static AudioDeviceOps = unsafe { &*AUDIO_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Audio, ops_ref);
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
        let rc = audio_on_power_state_change(
            AUDIO_SLOTS.0.get().cast::<c_void>(),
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
