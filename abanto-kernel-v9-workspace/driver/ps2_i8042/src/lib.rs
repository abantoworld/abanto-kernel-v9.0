#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! PS/2 i8042 Keyboard & IntelliMouse Driver (`ps2_i8042.adm`).
//! `#![no_std]`, zero-heap, strict `CapabilityToken` validation, pushing decoded QWERTY
//! key events (`HID_OP_KEY`), mouse deltas (`HID_OP_MOUSE`), and IntelliMouse wheel events
//! (`HID_OP_SCROLL`) exclusively over `abanto-abi::SpscRing<IpcMessage, 64>`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, CapPerm, CapabilityToken,
    DeviceClass, DeviceLifecycleState, DiscoveryBusSource, DriverAbiOp, DriverAbiRequest,
    DriverHandle, HidInputOps, IpcMessage, KernelServiceVTable, KlogLevel, LiveDeviceRegistry,
    PciClass, PowerState, SavedHardwareProfile, SpscRing, SubsystemKind, ABANTO_ABI_VERSION,
    ADM8_MAGIC, HID_OP_KEY, HID_OP_MOUSE, HID_OP_SCROLL, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS,
    MAX_HARDWARE_NODES,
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
    is_mmio: bool,
    data_addr: u64,
    stat_addr: u64,
    token: CapabilityToken,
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
            is_mmio: false,
            data_addr: 0,
            stat_addr: 0,
            token: CapabilityToken::empty(),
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

#[inline]
fn ps2_read_reg_u8(mmio: Option<&MmioRegion>, is_mmio: bool, port_or_off: u64) -> u8 {
    if is_mmio {
        mmio.and_then(|m| m.read_u8(port_or_off)).unwrap_or(0xFF)
    } else if port_or_off != 0 {
        let rc = ak_port_in8(port_or_off as u16);
        if rc >= 0 { rc as u8 } else { 0xFF }
    } else {
        0xFF
    }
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

fn poll_ps2_hw_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    generation: u32,
) -> u32 {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return 0;
    }
    // SAFETY: Single PS/2 driver poll consumer mutating driver-private slot state.
    let slots = unsafe { &mut *PS2_SLOTS.0.get() };
    let st = &mut slots[slot_idx];
    let eff_tok = if token.active != 0 { token } else { &st.token };
    if eff_tok.active == 0 || !eff_tok.has_perm(CapPerm::MMIO_READ | CapPerm::IPC_SEND) {
        return 0;
    }

    let is_mmio = if st.active {
        st.is_mmio
    } else {
        eff_tok.mmio_base >= 0x1000
    };
    let mmio_opt = if is_mmio && eff_tok.mmio_base != 0 {
        Some(
            KSVC.map_mmio(eff_tok)
                .unwrap_or_else(|| MmioRegion::from_token(eff_tok, 0)),
        )
    } else {
        None
    };
    let data_addr = if is_mmio {
        0u64
    } else if st.data_addr != 0 {
        st.data_addr
    } else {
        eff_tok.mmio_base
    };
    let stat_addr = if is_mmio {
        4u64
    } else if st.stat_addr != 0 {
        st.stat_addr
    } else if data_addr != 0 {
        data_addr.saturating_add(4)
    } else {
        0
    };
    if !is_mmio && (data_addr == 0 || stat_addr == 0) {
        return 0;
    }

    let mut pushed = 0u32;
    let mut budget = 0usize;
    while budget < 24 {
        let status = ps2_read_reg_u8(mmio_opt.as_ref(), is_mmio, stat_addr);
        if status == 0xFF || (status & 0x01) == 0 {
            break;
        }
        let data = ps2_read_reg_u8(mmio_opt.as_ref(), is_mmio, data_addr);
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
                msg.cap_slot = eff_tok.slot_id;
                msg.token = *eff_tok;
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
                        smsg.cap_slot = eff_tok.slot_id;
                        smsg.arg0 = 0;
                        smsg.arg1 = (wheel as i32) as u64;
                        smsg.token = *eff_tok;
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
                msg.cap_slot = eff_tok.slot_id;
                msg.arg0 = ch as u64;
                msg.arg1 = mods;
                msg.payload_crc = generation;
                msg.token = *eff_tok;
                msg.payload[0] = data as u64;
                if ring.push(msg).is_ok() {
                    pushed = pushed.saturating_add(1);
                }
            }
        }
    }
    pushed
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

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ps2_hid_bind(_ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    ps2_hid_bind_impl(token)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ps2_hid_bind(_ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    ps2_hid_bind_impl(token)
}

fn ps2_hid_bind_impl(token: *const CapabilityToken) -> i32 {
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

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ps2_hid_poll(
    _ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    ps2_hid_poll_impl(token_ptr, ring_ptr, generation)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ps2_hid_poll(
    _ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    ps2_hid_poll_impl(token_ptr, ring_ptr, generation)
}

fn ps2_hid_poll_impl(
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn ps2_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    ps2_on_power_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn ps2_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    ps2_on_power_state_change_impl(ctx, driver_id, action, target_state)
}

fn ps2_on_power_state_change_impl(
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

fn bind_ps2_slot_hw(
    slot_idx: usize,
    tok: &CapabilityToken,
    is_mmio: bool,
    data_addr: u64,
    stat_addr: u64,
) {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return;
    }
    // SAFETY: Sequential slot initialization path updating slot `slot_idx`.
    let slots = unsafe { &mut *PS2_SLOTS.0.get() };
    slots[slot_idx].is_mmio = is_mmio;
    slots[slot_idx].data_addr = data_addr;
    slots[slot_idx].stat_addr = stat_addr;
    slots[slot_idx].token = *tok;
    slots[slot_idx].active = true;
}

fn bind_from_live_registry_ps2(reg: &LiveDeviceRegistry) -> u32 {
    if !reg.is_valid_header() {
        return 0;
    }
    let slots = reg.slots_slice();
    let mut bound = 0u32;
    let mut i = 0usize;
    while i < slots.len() {
        let s = &slots[i];
        if s.lifecycle != DeviceLifecycleState::Empty
            && s.lifecycle != DeviceLifecycleState::Quarantined
            && s.capability_token != 0
            && (s.bus_source == DiscoveryBusSource::DirectPort
                || (s.class_code == PciClass::INPUT && (s.subclass == 0x00 || s.subclass == 0x02)))
        {
            let is_mmio = s.bar_count > 0 && s.bars[0].is_io == 0 && s.bars[0].phys_addr != 0;
            let data_addr = if s.bar_count > 0 { s.bars[0].phys_addr } else { 0 };
            let stat_addr = if s.bar_count >= 2 && s.bars[1].phys_addr != 0 {
                s.bars[1].phys_addr
            } else if data_addr != 0 {
                data_addr.saturating_add(4)
            } else {
                0
            };
            let tok = CapabilityToken {
                slot_id: i as u32,
                generation: s.slot_generation.max(1),
                perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::IRQ_WAIT | CapPerm::IPC_SEND,
                node_index: i as u16,
                class: DeviceClass::UsbHid as u8,
                active: 1,
                mmio_base: data_addr,
                mmio_size: if s.bar_count > 0 { s.bars[0].size.max(8) } else { 8 },
                irq_vector: if s.irq_line != 0 { s.irq_line } else { s.gsi },
                nonce: s.nonce,
            };
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            bind_ps2_slot_hw(slot_idx, &tok, is_mmio, data_addr, stat_addr);
            bound = bound.saturating_add(1);
        }
        i += 1;
    }
    bound
}

fn bind_from_profile_ps2(prof: &SavedHardwareProfile) -> u32 {
    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut bound = 0u32;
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
            let is_mmio = node.bar_count > 0 && node.bars[0]._pad == 0 && node.bars[0].phys_addr != 0;
            let data_addr = if node.bar_count > 0 && node.bars[0].phys_addr != 0 {
                node.bars[0].phys_addr
            } else {
                node.cap.mmio_base
            };
            let stat_addr = if node.bar_count >= 2 && node.bars[1].phys_addr != 0 {
                node.bars[1].phys_addr
            } else if data_addr != 0 {
                data_addr.saturating_add(4)
            } else {
                0
            };
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            bind_ps2_slot_hw(slot_idx, &node.cap, is_mmio, data_addr, stat_addr);
            bound = bound.saturating_add(1);
        }
        i += 1;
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

    let bound = bind_from_profile_ps2(prof) as i32;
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drv_ps2_i8042_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    ps2_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_ps2_i8042_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    ps2_entry_impl(req_ptr)
}

fn ps2_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller provides a valid `DriverAbiRequest` struct across C/SysV ABI.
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
        let _ = KSVC.bind_vtable(svc_ptr);
        let mut bound = 0i32;
        if !req.live_registry_ptr.is_null() {
            bound = bind_from_live_registry_ps2(unsafe { &*req.live_registry_ptr }) as i32;
        }
        let rc = if !req.profile_ptr.is_null() {
            adm_module_init_impl(req.profile_ptr, svc_ptr)
        } else {
            bound
        };
        let final_bound = if rc > bound { rc } else { bound };
        if final_bound >= 0 {
            if final_bound > 0 && !PS2_REGISTERED.swap(true, Ordering::AcqRel) {
                unsafe { (*PS2_HID_OPS.0.get()).set_power_hook(ps2_on_power_state_change) };
                let ops_ref: &'static HidInputOps = unsafe { &*PS2_HID_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::HidInput, ops_ref);
            }
            req.bound_count = final_bound as u32;
            req.result = AbiStatus::Ok as i32;
            return AbiStatus::Ok as i32;
        }
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::BindAll as u32 {
        let mut bound = 0u32;
        if !req.live_registry_ptr.is_null() {
            bound = bind_from_live_registry_ps2(unsafe { &*req.live_registry_ptr });
        }
        if bound == 0 && !req.profile_ptr.is_null() {
            // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
            let prof = unsafe { &*req.profile_ptr };
            let prof_rc = prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>());
            if prof_rc != AbiStatus::Ok as i32 {
                req.result = prof_rc;
                return prof_rc;
            }
            bound = bind_from_profile_ps2(prof);
        }
        if req.live_registry_ptr.is_null() && req.profile_ptr.is_null() {
            req.result = AbiStatus::MissingProfileOrCap as i32;
            return req.result;
        }
        req.bound_count = bound;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::HotPlug as u32 {
        if req.hotplug.attached == 0 {
            let rc = adm_device_detach_impl(req.bound_count);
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
        let is_mmio = req.hotplug.token.mmio_base >= 0x1000;
        let data_addr = req.hotplug.token.mmio_base;
        let stat_addr = if data_addr != 0 { data_addr.saturating_add(4) } else { 0 };
        // SAFETY: Sequential hot-plug handler initializing this slot.
        let slots = unsafe { &mut *PS2_SLOTS.0.get() };
        slots[slot_idx] = Ps2State::empty();
        bind_ps2_slot_hw(slot_idx, &req.hotplug.token, is_mmio, data_addr, stat_addr);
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
        let rc = adm_device_detach_impl(req.bound_count);
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::OnPowerStateChange as u32 {
        let rc = ps2_on_power_state_change_impl(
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
