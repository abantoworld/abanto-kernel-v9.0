#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! HID-over-I2C Precision Touchpad Driver (`i2c_touchpad.adm`).
//! Multi-architecture (`x86_64`, `aarch64`, `riscv64`), `#![no_std]`, zero-heap, capability-gated.
//! Processes I2C DesignWare/HID-over-I2C reports for cursor X/Y deltas, tap-to-click debounce,
//! and two-finger vertical/horizontal scrolling, pushing exclusively into `abanto-abi::SpscRing`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, CapPerm, CapabilityToken,
    DeviceClass, DeviceLifecycleState, DriverAbiOp, DriverAbiRequest, DriverHandle, HidInputOps,
    IpcMessage, KernelServiceVTable, KlogLevel, LiveDeviceRegistry, PciClass, PowerState,
    SavedHardwareProfile, SpscRing, SubsystemKind, ABANTO_ABI_VERSION, ADM8_MAGIC, HID_OP_MOUSE,
    HID_OP_SCROLL, HID_OP_TOUCHPAD, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_I2C_TOUCHPAD_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: 0x0C,    // Serial Bus Controller
    subclass_match: 0x80, // I2C Bus / Precision HID
    prog_if_match: 0x00,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"i2c_touchpad.adm\0\0\0\0",
};

const DW_IC_STATUS: u64 = 0x70;
const DW_IC_DATA_CMD: u64 = 0x10;
const DW_IC_RXFLR: u64 = 0x78;

#[derive(Clone, Copy)]
struct TouchpadState {
    prev_contacts: u8,
    prev_x: i32,
    prev_y: i32,
    start_x: i32,
    start_y: i32,
    contact_frames: u16,
    tap_active: bool,
    pkt_idx: usize,
    pkt: [u8; 8],
    token: CapabilityToken,
}

impl TouchpadState {
    const fn empty() -> Self {
        Self {
            prev_contacts: 0,
            prev_x: 0,
            prev_y: 0,
            start_x: 0,
            start_y: 0,
            contact_frames: 0,
            tap_active: false,
            pkt_idx: 0,
            pkt: [0; 8],
            token: CapabilityToken::empty(),
        }
    }
}

struct SyncTouchpadSlots(UnsafeCell<[TouchpadState; MAX_DRIVER_SLOTS]>);
// SAFETY: Polled sequentially from single driver polling context.
unsafe impl Sync for SyncTouchpadSlots {}

static TP_SLOTS: SyncTouchpadSlots =
    SyncTouchpadSlots(UnsafeCell::new([const { TouchpadState::empty() }; MAX_DRIVER_SLOTS]));

static I2C_REGISTERED: AtomicBool = AtomicBool::new(false);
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

fn active_tp_slot_idx() -> usize {
    let primary = (PRIMARY_SLOT.load(Ordering::Acquire) as usize).min(MAX_DRIVER_SLOTS - 1);
    if SLOT_DRIVER_IDS[primary].load(Ordering::Acquire) != INVALID_DRIVER_ID {
        return primary;
    }
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) != INVALID_DRIVER_ID {
            return i;
        }
        i += 1;
    }
    primary
}

pub fn bind(token: &CapabilityToken) -> i32 {
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ)
        || token.mmio_base == 0
    {
        return -1;
    }
    0
}

fn bind_tp_slot(slot_idx: usize, token: &CapabilityToken) -> bool {
    if slot_idx >= MAX_DRIVER_SLOTS || bind(token) != 0 {
        return false;
    }
    // SAFETY: Sequential slot initialization path updating slot `slot_idx`.
    let slots = unsafe { &mut *TP_SLOTS.0.get() };
    slots[slot_idx] = TouchpadState::empty();
    slots[slot_idx].token = *token;
    PRIMARY_SLOT.store(slot_idx as u32, Ordering::Release);
    true
}

fn decode_touchpad_report_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    pkt: &[u8; 8],
    generation: u32,
) -> u32 {
    let idx = slot_idx.min(MAX_DRIVER_SLOTS - 1);
    // SAFETY: Single driver poll context mutating driver-private slot state.
    let slots = unsafe { &mut *TP_SLOTS.0.get() };
    let st = &mut slots[idx];
    let buttons = pkt[1] & 0x07;
    let contacts = ((pkt[1] >> 4) & 0x0F).max(if (pkt[6] & 0x01) != 0 { 2 } else { 0 });
    let x = i16::from_le_bytes([pkt[2], pkt[3]]) as i32;
    let y = i16::from_le_bytes([pkt[4], pkt[5]]) as i32;

    let mut pushed = 0u32;

    if contacts == 0 {
        if st.prev_contacts == 1 && st.contact_frames <= 14 {
            let travel = (st.prev_x - st.start_x).abs() + (st.prev_y - st.start_y).abs();
            if travel < 18 {
                // Tap-to-click pulse: press then release left button cleanly.
                let mut down = IpcMessage::empty();
                down.src_pid = 2;
                down.dst_pid = 3;
                down.opcode = HID_OP_MOUSE;
                down.cap_slot = token.slot_id;
                down.payload_crc = generation;
                down.token = *token;
                down.payload[0] = (1u64 << 32) | (1u64 << 40);
                if ring.push(down).is_ok() {
                    pushed = pushed.saturating_add(1);
                }
                let mut up = down;
                up.payload[0] = 1u64 << 40;
                if ring.push(up).is_ok() {
                    pushed = pushed.saturating_add(1);
                }
            }
        }
        st.prev_contacts = 0;
        st.contact_frames = 0;
        st.tap_active = false;
        return pushed;
    }

    if st.prev_contacts == 0 {
        st.start_x = x;
        st.start_y = y;
        st.prev_x = x;
        st.prev_y = y;
        st.contact_frames = 1;
        st.prev_contacts = contacts;
        return 0;
    }

    let dx = (x - st.prev_x).clamp(-127, 127) as i16;
    let dy = (y - st.prev_y).clamp(-127, 127) as i16;
    st.prev_x = x;
    st.prev_y = y;
    st.contact_frames = st.contact_frames.saturating_add(1);

    if contacts >= 2 && (dx != 0 || dy != 0) {
        // Two-finger scroll event
        let mut msg = IpcMessage::empty();
        msg.src_pid = 2;
        msg.dst_pid = 3;
        msg.opcode = HID_OP_SCROLL;
        msg.cap_slot = token.slot_id;
        msg.arg0 = (dx as i32) as u64;
        msg.arg1 = (dy as i32) as u64;
        msg.payload_crc = generation;
        msg.token = *token;
        if ring.push(msg).is_ok() {
            pushed = pushed.saturating_add(1);
        }
    } else if dx != 0 || dy != 0 || buttons != 0 {
        let mut msg = IpcMessage::empty();
        msg.src_pid = 2;
        msg.dst_pid = 3;
        msg.opcode = HID_OP_TOUCHPAD;
        msg.cap_slot = token.slot_id;
        msg.arg0 = x as u64;
        msg.arg1 = y as u64;
        msg.payload_crc = generation;
        msg.token = *token;
        msg.payload[0] = ((dx as u16) as u64)
            | (((dy as u16) as u64) << 16)
            | ((buttons as u64) << 32)
            | (1u64 << 40);
        if ring.push(msg).is_ok() {
            pushed = pushed.saturating_add(1);
        }
    }

    st.prev_contacts = contacts;
    pushed
}

/// Decodes a standardized 8-byte HID-over-I2C Precision Touchpad report:
/// `[report_id, buttons_contacts, x_lo, x_hi, y_lo, y_hi, tip2_contacts, scan_time]`
/// Emits relative cursor motion (`HID_OP_MOUSE`/`HID_OP_TOUCHPAD`), tap-to-click,
/// and two-finger scroll (`HID_OP_SCROLL`) into `SpscRing<IpcMessage, 64>`.
pub fn decode_touchpad_report(
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    pkt: &[u8; 8],
    generation: u32,
) -> u32 {
    decode_touchpad_report_slot(active_tp_slot_idx(), token, ring, pkt, generation)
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
                I2C_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach clears only this slot's I2C touchpad contact & packet accumulator state.
            let slots = unsafe { &mut *TP_SLOTS.0.get() };
            slots[idx] = TouchpadState::empty();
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

fn i2c_hid_bind_impl(_ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    if token.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes valid `CapabilityToken`.
    bind(unsafe { &*token })
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn i2c_hid_bind(ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    i2c_hid_bind_impl(ctx, token)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn i2c_hid_bind(ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    i2c_hid_bind_impl(ctx, token)
}

fn i2c_hid_poll_impl(
    _ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    if token_ptr.is_null() || ring_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let idx = active_tp_slot_idx();
    // SAFETY: Caller passes initialized `CapabilityToken` and `SpscRing<IpcMessage, 64>`.
    poll_i2c_mmio_slot(idx, unsafe { &*token_ptr }, unsafe { &*ring_ptr }, generation) as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn i2c_hid_poll(
    ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    i2c_hid_poll_impl(ctx, token_ptr, ring_ptr, generation)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn i2c_hid_poll(
    ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    i2c_hid_poll_impl(ctx, token_ptr, ring_ptr, generation)
}

fn i2c_on_power_state_change_impl(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        TP_SLOTS.0.get()
    } else {
        ctx.cast::<[TouchpadState; MAX_DRIVER_SLOTS]>()
    };
    let quiesce_tp = |st: &mut TouchpadState, pstate: PowerState| {
        if st.token.active != 0 && pstate != PowerState::Active {
            st.prev_contacts = 0;
            st.contact_frames = 0;
            st.pkt_idx = 0;
            st.tap_active = false;
            st.pkt = [0; 8];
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
        // SAFETY: Validated slot index within driver-owned `TP_SLOTS`.
        let st = unsafe { &mut (*slots_ptr)[idx] };
        quiesce_tp(st, state);
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast power state transition across all active touchpad slots.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        quiesce_tp(&mut slots[i], state);
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn i2c_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    i2c_on_power_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn i2c_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    i2c_on_power_state_change_impl(ctx, driver_id, action, target_state)
}

struct SyncI2cHidOps(UnsafeCell<HidInputOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncI2cHidOps {}

static I2C_HID_OPS: SyncI2cHidOps = SyncI2cHidOps(UnsafeCell::new(HidInputOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<HidInputOps>() as u32,
    hid_kind_mask: 0x04, // Precision Touchpad
    flags: 0x01,
    bind_device: i2c_hid_bind,
    poll_events: i2c_hid_poll,
    ctx: TP_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

fn poll_i2c_mmio_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    generation: u32,
) -> u32 {
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ)
        || token.mmio_base == 0
        || token.mmio_size < 0x80
        || slot_idx >= MAX_DRIVER_SLOTS
    {
        return 0;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, 0));
    let Some(status) = mmio.read_u32(DW_IC_STATUS) else {
        return 0;
    };
    if status == 0xFFFF_FFFF {
        return 0;
    }
    let rx_lvl = mmio.read_u32(DW_IC_RXFLR).unwrap_or(0).min(16);
    if rx_lvl == 0 {
        return 0;
    }

    let mut pushed = 0u32;
    let mut i = 0u32;
    while i < rx_lvl {
        let word = mmio.read_u32(DW_IC_DATA_CMD).unwrap_or(0);
        // SAFETY: Single driver poll context mutating driver-private slot state.
        let copy_opt = unsafe {
            let slots = &mut *TP_SLOTS.0.get();
            let st = &mut slots[slot_idx];
            st.pkt[st.pkt_idx] = (word & 0xFF) as u8;
            st.pkt_idx += 1;
            if st.pkt_idx >= 8 {
                st.pkt_idx = 0;
                Some(st.pkt)
            } else {
                None
            }
        };
        if let Some(copy) = copy_opt {
            pushed = pushed.saturating_add(decode_touchpad_report_slot(
                slot_idx,
                token,
                ring,
                &copy,
                generation,
            ));
        }
        i += 1;
    }
    pushed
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

fn is_i2c_or_touch_slot(class_code: u8, subclass: u8) -> bool {
    (class_code == PciClass::SERIAL_BUS
        && (subclass == PciClass::SERIAL_I2C_SUB || subclass == PciClass::SERIAL_SMBUS_SUB))
        || (class_code == PciClass::INPUT
            && (subclass == 0x04 || subclass == PciClass::INPUT_DIGITIZER_SUB))
}

fn bind_from_live_registry(reg: &LiveDeviceRegistry, bound: &mut i32) {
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
        if is_i2c_or_touch_slot(slot.class_code, slot.subclass)
            && slot.bars[0].active != 0
            && slot.bars[0].is_io == 0
            && slot.bars[0].phys_addr != 0
        {
            let tok = CapabilityToken {
                slot_id: (idx as u32) + 1,
                generation: slot.slot_generation.max(gen),
                perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::IRQ_WAIT,
                node_index: idx as u16,
                class: DeviceClass::I2cBus as u8,
                active: 1,
                mmio_base: slot.bars[0].phys_addr,
                mmio_size: slot.bars[0].size.max(0x1000),
                irq_vector: if slot.irq_line != 0 { slot.irq_line } else { slot.gsi },
                nonce: slot.nonce,
            };
            let slot_idx = (*bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_tp_slot(slot_idx, &tok) {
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

    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut bound = 0i32;
    let mut i = 0usize;
    while i < ncnt {
        let node = &prof.nodes[i];
        let tok = &node.cap;
        let pci_i2c = is_i2c_or_touch_slot(node.class_code, node.subclass)
            || node_matches_class(node, 0x09, 0x04, 0xFF);
        if pci_i2c || tok.class == DeviceClass::I2cBus as u8 {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_tp_slot(slot_idx, tok) {
                bound = bound.saturating_add(1);
            }
        }
        i += 1;
    }

    if bound > 0 && !I2C_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: Setting `on_power_state_change` hook prior to subsystem registration.
        unsafe { (*I2C_HID_OPS.0.get()).set_power_hook(i2c_on_power_state_change) };
        let ops_ref: &'static HidInputOps = unsafe { &*I2C_HID_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::HidInput, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[i2c_touchpad.adm] Bound I2C/HID precision touchpad & registered HidInputOps.",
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

fn abanto_drv_i2c_touchpad_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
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
        let mut rc = adm_module_init_impl(req.profile_ptr, svc_ptr);
        if rc == 0 && !req.live_registry_ptr.is_null() {
            // SAFETY: Kernel passed valid `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            let mut extra = 0i32;
            bind_from_live_registry(reg, &mut extra);
            if extra > 0 && !I2C_REGISTERED.swap(true, Ordering::AcqRel) {
                unsafe { (*I2C_HID_OPS.0.get()).set_power_hook(i2c_on_power_state_change) };
                let ops_ref: &'static HidInputOps = unsafe { &*I2C_HID_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::HidInput, ops_ref);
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
        if !req.live_registry_ptr.is_null() {
            // SAFETY: Kernel passed valid `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            bind_from_live_registry(reg, &mut bound);
        }
        if bound == 0 {
            if req.profile_ptr.is_null() {
                req.result = AbiStatus::MissingProfileOrCap as i32;
                return req.result;
            }
            // SAFETY: Caller provides a valid sealed `SavedHardwareProfile`.
            let prof = unsafe { &*req.profile_ptr };
            let prof_rc = prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>());
            if prof_rc != AbiStatus::Ok as i32 {
                req.result = prof_rc;
                return prof_rc;
            }
            let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
            let mut i = 0usize;
            while i < ncnt {
                let node = &prof.nodes[i];
                let tok = &node.cap;
                let pci_i2c = is_i2c_or_touch_slot(node.class_code, node.subclass)
                    || node_matches_class(node, 0x09, 0x04, 0xFF);
                if pci_i2c || tok.class == DeviceClass::I2cBus as u8 {
                    let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                    if bind_tp_slot(slot_idx, tok) {
                        bound = bound.saturating_add(1);
                    }
                }
                i += 1;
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
        let ok = bind_tp_slot(slot_idx, &req.hotplug.token);
        let rc = if ok {
            SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
            if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
                SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
            }
            if !I2C_REGISTERED.swap(true, Ordering::AcqRel) {
                // SAFETY: Setting `on_power_state_change` hook prior to subsystem registration.
                unsafe { (*I2C_HID_OPS.0.get()).set_power_hook(i2c_on_power_state_change) };
                let ops_ref: &'static HidInputOps = unsafe { &*I2C_HID_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::HidInput, ops_ref);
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
        let rc = i2c_on_power_state_change(
            TP_SLOTS.0.get().cast::<c_void>(),
            req.bound_count,
            (req.lba & 0xFFFF_FFFF) as u32,
            req.buf_len as u32,
        );
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::PollHid as u32 {
        if req.hid_ring.is_null() {
            req.result = AbiStatus::InvalidRingOrStorage as i32;
            return req.result;
        }
        let slot_idx = DriverHandle::from_raw(req.bound_count)
            .map(|h| (h.slot_index() as usize).min(MAX_DRIVER_SLOTS - 1))
            .unwrap_or_else(active_tp_slot_idx);
        // SAFETY: Caller passes an initialized lock-free `SpscRing<IpcMessage, 64>`.
        let ring = unsafe { &*req.hid_ring };
        let mut pushed = poll_i2c_mmio_slot(slot_idx, &req.token, ring, req.hotplug.generation);
        if !req.buf_ptr.is_null() && req.buf_len >= 8 {
            // SAFETY: Caller supplies a valid 8-byte HID-over-I2C report in `buf_ptr`.
            let rep = unsafe { &*req.buf_ptr.cast::<[u8; 8]>() };
            pushed = pushed.saturating_add(decode_touchpad_report_slot(
                slot_idx,
                &req.token,
                ring,
                rep,
                req.hotplug.generation,
            ));
        }
        req.bound_count = pushed;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drv_i2c_touchpad_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_i2c_touchpad_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_i2c_touchpad_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_i2c_touchpad_entry_impl(req_ptr)
}
