#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! PS/2 i8042 Keyboard & IntelliMouse Driver (`ps2_i8042.adm`).
//! `#![no_std]`, zero-heap, strict `CapabilityToken` validation, pushing decoded QWERTY
//! key events (`HID_OP_KEY`), mouse deltas (`HID_OP_MOUSE`), and IntelliMouse wheel events
//! (`HID_OP_SCROLL`) exclusively over `abanto-abi::SpscRing<IpcMessage, 64>`.

use abanto_abi::{
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, CapPerm, CapabilityToken,
    DeviceClass, DriverAbiOp, DriverAbiRequest, DriverHandle, HidInputOps, IpcMessage, IsaKind,
    KernelServiceVTable, KlogLevel, PciClass, PowerState, SavedHardwareProfile, SpscRing,
    SubsystemKind, ABANTO_ABI_VERSION, ADM8_MAGIC, HID_OP_KEY, HID_OP_MOUSE, HID_OP_SCROLL,
    INVALID_DRIVER_ID, MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_PS2_I8042_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: 0x09,    // Input Device
    subclass_match: 0x00, // Keyboard / PS/2
    prog_if_match: 0x00,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"ps2_i8042.adm\0\0\0\0\0\0\0",
};

#[derive(Clone, Copy)]
struct Ps2State {
    shift_down: bool,
    ctrl_down: bool,
    alt_down: bool,
    caps_lock: bool,
    extended_e0: bool,
    mouse_idx: usize,
    mouse_pkt: [u8; 4],
    intellimouse_4byte: bool,
    active: bool,
}

impl Ps2State {
    const fn empty() -> Self {
        Self {
            shift_down: false,
            ctrl_down: false,
            alt_down: false,
            caps_lock: false,
            extended_e0: false,
            mouse_idx: 0,
            mouse_pkt: [0; 4],
            intellimouse_4byte: false,
            active: false,
        }
    }
}

struct SyncPs2Slots(UnsafeCell<[Ps2State; MAX_DRIVER_SLOTS]>);
// SAFETY: Polled sequentially from single driver poll context via `DriverAbiRequest`.
unsafe impl Sync for SyncPs2Slots {}

static PS2_SLOTS: SyncPs2Slots =
    SyncPs2Slots(UnsafeCell::new([const { Ps2State::empty() }; MAX_DRIVER_SLOTS]));

static PS2_REGISTERED: AtomicBool = AtomicBool::new(false);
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

fn active_ps2_slot_idx() -> usize {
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

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn io_inb(port: u16) -> u8 {
    let val: u8;
    // SAFETY: Caller verified x86_64 I/O port access granted by `CapabilityToken`.
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            out("al") val,
            options(nomem, nostack, preserves_flags),
        );
    }
    val
}

fn scancode_set1_to_ascii(sc: u8, shift: bool, caps: bool) -> u8 {
    let upper = shift ^ caps;
    let letter = |lo: u8, hi: u8| if upper { hi } else { lo };
    match sc {
        0x01 => 0x1B, // ESC
        0x02 => if shift { b'!' } else { b'1' },
        0x03 => if shift { b'@' } else { b'2' },
        0x04 => if shift { b'#' } else { b'3' },
        0x05 => if shift { b'$' } else { b'4' },
        0x06 => if shift { b'%' } else { b'5' },
        0x07 => if shift { b'^' } else { b'6' },
        0x08 => if shift { b'&' } else { b'7' },
        0x09 => if shift { b'*' } else { b'8' },
        0x0A => if shift { b'(' } else { b'9' },
        0x0B => if shift { b')' } else { b'0' },
        0x0C => if shift { b'_' } else { b'-' },
        0x0D => if shift { b'+' } else { b'=' },
        0x0E => 0x08, // Backspace
        0x0F => b'\t',
        0x10 => letter(b'q', b'Q'),
        0x11 => letter(b'w', b'W'),
        0x12 => letter(b'e', b'E'),
        0x13 => letter(b'r', b'R'),
        0x14 => letter(b't', b'T'),
        0x15 => letter(b'y', b'Y'),
        0x16 => letter(b'u', b'U'),
        0x17 => letter(b'i', b'I'),
        0x18 => letter(b'o', b'O'),
        0x19 => letter(b'p', b'P'),
        0x1A => if shift { b'{' } else { b'[' },
        0x1B => if shift { b'}' } else { b']' },
        0x1C => b'\r',
        0x1E => letter(b'a', b'A'),
        0x1F => letter(b's', b'S'),
        0x20 => letter(b'd', b'D'),
        0x21 => letter(b'f', b'F'),
        0x22 => letter(b'g', b'G'),
        0x23 => letter(b'h', b'H'),
        0x24 => letter(b'j', b'J'),
        0x25 => letter(b'k', b'K'),
        0x26 => letter(b'l', b'L'),
        0x27 => if shift { b':' } else { b';' },
        0x28 => if shift { b'"' } else { b'\'' },
        0x29 => if shift { b'~' } else { b'`' },
        0x2B => if shift { b'|' } else { b'\\' },
        0x2C => letter(b'z', b'Z'),
        0x2D => letter(b'x', b'X'),
        0x2E => letter(b'c', b'C'),
        0x2F => letter(b'v', b'V'),
        0x30 => letter(b'b', b'B'),
        0x31 => letter(b'n', b'N'),
        0x32 => letter(b'm', b'M'),
        0x33 => if shift { b'<' } else { b',' },
        0x34 => if shift { b'>' } else { b'.' },
        0x35 => if shift { b'?' } else { b'/' },
        0x39 => b' ',
        _ => 0,
    }
}

#[cfg(target_arch = "x86_64")]
fn poll_ps2_hw_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    generation: u32,
) -> u32 {
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::IPC_SEND)
        || slot_idx >= MAX_DRIVER_SLOTS
    {
        return 0;
    }
    let data_port: u16 = if token.mmio_base != 0 { token.mmio_base as u16 } else { 0x60 };
    let stat_port: u16 = if token.mmio_base != 0 {
        token.mmio_base.saturating_add(4) as u16
    } else {
        0x64
    };

    let mut pushed = 0u32;
    // SAFETY: Single PS/2 driver poll consumer mutating driver-private slot state.
    let slots = unsafe { &mut *PS2_SLOTS.0.get() };
    let st = &mut slots[slot_idx];

    let mut budget = 0usize;
    while budget < 24 {
        // SAFETY: Read i8042 status port.
        let status = unsafe { io_inb(stat_port) };
        if status == 0xFF || (status & 0x01) == 0 {
            break;
        }
        // SAFETY: Bit 0 set -> read pending byte from i8042 data port.
        let data = unsafe { io_inb(data_port) };
        budget += 1;

        if (status & 0x20) != 0 {
            // PS/2 Auxiliary Mouse / IntelliMouse packet
            if st.mouse_idx == 0 && (data & 0x08) == 0 {
                continue;
            }
            st.mouse_pkt[st.mouse_idx] = data;
            st.mouse_idx += 1;
            let pkt_len = if st.intellimouse_4byte { 4 } else { 3 };
            if st.mouse_idx >= pkt_len {
                st.mouse_idx = 0;
                let b0 = st.mouse_pkt[0];
                let raw_dx = if (b0 & 0x10) != 0 {
                    (st.mouse_pkt[1] as i16) - 256
                } else {
                    st.mouse_pkt[1] as i16
                };
                let raw_dy = if (b0 & 0x20) != 0 {
                    (st.mouse_pkt[2] as i16) - 256
                } else {
                    st.mouse_pkt[2] as i16
                };
                let dy_screen = raw_dy.saturating_neg();
                let buttons = (b0 & 0x07) as u64;
                let mut msg = IpcMessage::empty();
                msg.src_pid = 2;
                msg.dst_pid = 3;
                msg.opcode = HID_OP_MOUSE;
                msg.cap_slot = token.slot_id;
                msg.token = *token;
                msg.payload_crc = generation;
                msg.payload[0] = ((raw_dx as u16) as u64)
                    | (((dy_screen as u16) as u64) << 16)
                    | (buttons << 32)
                    | (1u64 << 40);
                if ring.push(msg).is_ok() {
                    pushed = pushed.saturating_add(1);
                }
                if st.intellimouse_4byte {
                    let wheel = (st.mouse_pkt[3] as i8) as i16;
                    if wheel != 0 {
                        let mut smsg = IpcMessage::empty();
                        smsg.src_pid = 2;
                        smsg.dst_pid = 3;
                        smsg.opcode = HID_OP_SCROLL;
                        smsg.cap_slot = token.slot_id;
                        smsg.arg0 = 0;
                        smsg.arg1 = (wheel as i32) as u64;
                        smsg.token = *token;
                        if ring.push(smsg).is_ok() {
                            pushed = pushed.saturating_add(1);
                        }
                    }
                }
            }
        } else {
            // PS/2 Keyboard Scancode Set 1
            if data == 0xE0 {
                st.extended_e0 = true;
                continue;
            }
            if st.extended_e0 {
                st.extended_e0 = false;
                if data == 0x1D {
                    st.ctrl_down = true;
                } else if data == 0x9D {
                    st.ctrl_down = false;
                } else if data == 0x38 {
                    st.alt_down = true;
                } else if data == 0xB8 {
                    st.alt_down = false;
                }
                continue;
            }
            match data {
                0x2A | 0x36 => {
                    st.shift_down = true;
                    continue;
                }
                0xAA | 0xB6 => {
                    st.shift_down = false;
                    continue;
                }
                0x1D => {
                    st.ctrl_down = true;
                    continue;
                }
                0x9D => {
                    st.ctrl_down = false;
                    continue;
                }
                0x38 => {
                    st.alt_down = true;
                    continue;
                }
                0xB8 => {
                    st.alt_down = false;
                    continue;
                }
                0x3A => {
                    st.caps_lock = !st.caps_lock;
                    continue;
                }
                _ => {}
            }
            if (data & 0x80) != 0 {
                continue;
            }
            let ch = scancode_set1_to_ascii(data, st.shift_down, st.caps_lock);
            if ch != 0 {
                let mods = (st.ctrl_down as u64)
                    | ((st.alt_down as u64) << 1)
                    | ((st.shift_down as u64) << 2);
                let mut msg = IpcMessage::empty();
                msg.src_pid = 2;
                msg.dst_pid = 3;
                msg.opcode = HID_OP_KEY;
                msg.cap_slot = token.slot_id;
                msg.arg0 = ch as u64;
                msg.arg1 = mods;
                msg.payload_crc = generation;
                msg.token = *token;
                msg.payload[0] = data as u64;
                if ring.push(msg).is_ok() {
                    pushed = pushed.saturating_add(1);
                }
            }
        }
    }
    pushed
}

#[cfg(not(target_arch = "x86_64"))]
fn poll_ps2_hw_slot(
    _slot_idx: usize,
    _token: &CapabilityToken,
    _ring: &SpscRing<IpcMessage, 64>,
    _generation: u32,
) -> u32 {
    let _ = scancode_set1_to_ascii(0, false, false);
    0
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
                PS2_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach clears only this slot's PS/2 parser buffers and modifier state.
            let slots = unsafe { &mut *PS2_SLOTS.0.get() };
            slots[idx] = Ps2State::empty();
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

extern "C" fn ps2_hid_bind(_ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    if token.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies valid `CapabilityToken`.
    let tok = unsafe { &*token };
    if tok.active != 0 && tok.has_perm(CapPerm::MMIO_READ | CapPerm::IPC_SEND) {
        AbiStatus::Ok as i32
    } else {
        AbiStatus::MissingProfileOrCap as i32
    }
}

extern "C" fn ps2_hid_poll(
    _ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    if token_ptr.is_null() || ring_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let idx = active_ps2_slot_idx();
    // SAFETY: Caller supplies initialized `CapabilityToken` and `SpscRing<IpcMessage, 64>`.
    poll_ps2_hw_slot(idx, unsafe { &*token_ptr }, unsafe { &*ring_ptr }, generation) as i32
}

#[no_mangle]
pub extern "C" fn ps2_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        PS2_SLOTS.0.get()
    } else {
        ctx.cast::<[Ps2State; MAX_DRIVER_SLOTS]>()
    };
    let quiesce_ps2 = |st: &mut Ps2State, pstate: PowerState| {
        if st.active && pstate != PowerState::Active {
            st.shift_down = false;
            st.ctrl_down = false;
            st.alt_down = false;
            st.extended_e0 = false;
            st.mouse_idx = 0;
            st.mouse_pkt = [0; 4];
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
        // SAFETY: Validated slot index within driver-owned `PS2_SLOTS`.
        let st = unsafe { &mut (*slots_ptr)[idx] };
        quiesce_ps2(st, state);
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast power state transition across all active PS/2 slots.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        quiesce_ps2(&mut slots[i], state);
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

struct SyncPs2HidOps(UnsafeCell<HidInputOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncPs2HidOps {}

static PS2_HID_OPS: SyncPs2HidOps = SyncPs2HidOps(UnsafeCell::new(HidInputOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<HidInputOps>() as u32,
    hid_kind_mask: 0x03,
    flags: 0x01,
    bind_device: ps2_hid_bind,
    poll_events: ps2_hid_poll,
    ctx: PS2_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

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
        if (node_matches_class(node, PciClass::INPUT, PciClass::INPUT_KBD_SUB, PciClass::WILDCARD)
            || node_matches_class(
                node,
                PciClass::INPUT,
                PciClass::INPUT_MOUSE_SUB,
                PciClass::WILDCARD,
            )
            || node.logical_class == DeviceClass::UsbHid)
            && node.cap.has_perm(CapPerm::MMIO_READ | CapPerm::IPC_SEND)
        {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            // SAFETY: Single initialization path setting slot active flag.
            unsafe { (*PS2_SLOTS.0.get())[slot_idx].active = true };
            bound = bound.saturating_add(1);
        }
        i += 1;
    }
    if bound == 0 && prof.isa == IsaKind::X86_64 {
        // SAFETY: Single initialization path marking legacy x86_64 slot active.
        unsafe { (*PS2_SLOTS.0.get())[0].active = true };
        bound = 1;
    }
    if bound > 0 && !PS2_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: Setting `on_power_state_change` hook prior to subsystem registration.
        unsafe { (*PS2_HID_OPS.0.get()).set_power_hook(ps2_on_power_state_change) };
        let ops_ref: &'static HidInputOps = unsafe { &*PS2_HID_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::HidInput, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[ps2_i8042.adm] Bound PS/2 i8042 HID controller & registered HidInputOps.",
        );
    }
    bound
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_ps2_i8042_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller provides a valid `DriverAbiRequest` struct across C ABI.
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
        // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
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
            if (node_matches_class(node, 0x09, 0x00, 0xFF)
                || node_matches_class(node, 0x09, 0x02, 0xFF)
                || node.logical_class == DeviceClass::UsbHid)
                && node.cap.has_perm(CapPerm::MMIO_READ | CapPerm::IPC_SEND)
            {
                let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                // SAFETY: Single bind path setting slot active flag.
                unsafe { (*PS2_SLOTS.0.get())[slot_idx].active = true };
                bound = bound.saturating_add(1);
            }
            i += 1;
        }
        // On x86_64 systems where firmware DSDT omits an explicit i8042 node, report legacy ISA controller binding.
        if bound == 0 && prof.isa == IsaKind::X86_64 {
            // SAFETY: Single bind path marking slot 0 active.
            unsafe { (*PS2_SLOTS.0.get())[0].active = true };
            bound = 1;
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
        if req.hotplug.token.active != 0
            && !req
                .hotplug
                .token
                .has_perm(CapPerm::MMIO_READ | CapPerm::IPC_SEND)
        {
            req.result = AbiStatus::MissingProfileOrCap as i32;
            return req.result;
        }
        // SAFETY: Sequential hot-plug handler initializing this slot.
        let slots = unsafe { &mut *PS2_SLOTS.0.get() };
        slots[slot_idx] = Ps2State::empty();
        slots[slot_idx].active = true;
        SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
        if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
            SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
        }
        PRIMARY_SLOT.store(slot_idx as u32, Ordering::Release);
        if !PS2_REGISTERED.swap(true, Ordering::AcqRel) {
            // SAFETY: Setting `on_power_state_change` hook prior to subsystem registration.
            unsafe { (*PS2_HID_OPS.0.get()).set_power_hook(ps2_on_power_state_change) };
            let ops_ref: &'static HidInputOps = unsafe { &*PS2_HID_OPS.0.get() };
            let _ = KSVC.register_subsystem(SubsystemKind::HidInput, ops_ref);
        }
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::Detach as u32 {
        let rc = adm_device_detach(req.bound_count);
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::OnPowerStateChange as u32 {
        let rc = ps2_on_power_state_change(
            PS2_SLOTS.0.get().cast::<c_void>(),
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
            .unwrap_or_else(active_ps2_slot_idx);
        // SAFETY: Caller passes an initialized lock-free `SpscRing<IpcMessage, 64>`.
        let ring = unsafe { &*req.hid_ring };
        // Also ensure IntelliMouse 4-byte mode flag can be toggled if requested via lba flag.
        if req.lba == 4 {
            // SAFETY: Single driver poll context mutating driver-private slot state.
            unsafe { (*PS2_SLOTS.0.get())[slot_idx].intellimouse_4byte = true };
        }
        let pushed = poll_ps2_hw_slot(slot_idx, &req.token, ring, req.hotplug.generation);
        req.bound_count = pushed;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    // Keep helper symbol reachable on all targets cleanly.
    let _ = scancode_set1_to_ascii(0, false, false);
    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}
