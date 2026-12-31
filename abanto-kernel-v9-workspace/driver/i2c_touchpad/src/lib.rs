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
    DeviceClass, DriverAbiOp, DriverAbiRequest, DriverHandle, HidInputOps, IpcMessage,
    KernelServiceVTable, KlogLevel, PciClass, SavedHardwareProfile, SpscRing, SubsystemKind,
    ABANTO_ABI_VERSION, ADM8_MAGIC, HID_OP_MOUSE, HID_OP_SCROLL, HID_OP_TOUCHPAD,
    INVALID_DRIVER_ID, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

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
}

struct SyncTouchpadState(UnsafeCell<TouchpadState>);
// SAFETY: Polled sequentially from the single driver polling context.
unsafe impl Sync for SyncTouchpadState {}

static TP_STATE: SyncTouchpadState = SyncTouchpadState(UnsafeCell::new(TouchpadState {
    prev_contacts: 0,
    prev_x: 0,
    prev_y: 0,
    start_x: 0,
    start_y: 0,
    contact_frames: 0,
    tap_active: false,
    pkt_idx: 0,
    pkt: [0; 8],
}));

pub fn bind(token: &CapabilityToken) -> i32 {
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ)
        || token.mmio_base == 0
    {
        return -1;
    }
    0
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
    // SAFETY: Single driver poll context mutating driver-private `TP_STATE`.
    let st = unsafe { &mut *TP_STATE.0.get() };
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

static I2C_REGISTERED: AtomicBool = AtomicBool::new(false);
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
            I2C_REGISTERED.store(false, Ordering::Release);
            // SAFETY: Detach clears I2C touchpad contact & packet accumulator state.
            let st = unsafe { &mut *TP_STATE.0.get() };
            st.prev_contacts = 0;
            st.contact_frames = 0;
            st.tap_active = false;
            st.pkt_idx = 0;
            st.pkt = [0; 8];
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

extern "C" fn i2c_hid_bind(_ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    if token.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes valid `CapabilityToken`.
    bind(unsafe { &*token })
}

extern "C" fn i2c_hid_poll(
    _ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    if token_ptr.is_null() || ring_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes initialized `CapabilityToken` and `SpscRing<IpcMessage, 64>`.
    poll_i2c_mmio(unsafe { &*token_ptr }, unsafe { &*ring_ptr }, generation) as i32
}

static I2C_HID_OPS: HidInputOps = HidInputOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<HidInputOps>() as u32,
    hid_kind_mask: 0x04, // Precision Touchpad
    flags: 0x01,
    bind_device: i2c_hid_bind,
    poll_events: i2c_hid_poll,
    ctx: TP_STATE.0.get().cast::<c_void>(),
    _reserved: [0; 4],
};

fn poll_i2c_mmio(token: &CapabilityToken, ring: &SpscRing<IpcMessage, 64>, generation: u32) -> u32 {
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ)
        || token.mmio_base == 0
        || token.mmio_size < 0x80
    {
        return 0;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, token.mmio_base));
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
    // SAFETY: Single driver poll context mutating driver-private `TP_STATE`.
    let st = unsafe { &mut *TP_STATE.0.get() };
    let mut i = 0u32;
    while i < rx_lvl {
        let word = mmio.read_u32(DW_IC_DATA_CMD).unwrap_or(0);
        st.pkt[st.pkt_idx] = (word & 0xFF) as u8;
        st.pkt_idx += 1;
        if st.pkt_idx >= 8 {
            st.pkt_idx = 0;
            let copy = st.pkt;
            pushed = pushed.saturating_add(decode_touchpad_report(token, ring, &copy, generation));
        }
        i += 1;
    }
    pushed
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
        let tok = &node.cap;
        let pci_i2c = node_matches_class(node, PciClass::SERIAL_BUS, PciClass::SERIAL_I2C_SUB, PciClass::WILDCARD)
            || node_matches_class(node, PciClass::SERIAL_BUS, PciClass::SERIAL_SMBUS_SUB, PciClass::WILDCARD)
            || node_matches_class(node, PciClass::INPUT, PciClass::INPUT_DIGITIZER_SUB, PciClass::WILDCARD);
        if (pci_i2c || tok.class == DeviceClass::I2cBus as u8) && bind(tok) == 0 {
            bound = bound.saturating_add(1);
        }
        i += 1;
    }

    if bound > 0 && !I2C_REGISTERED.swap(true, Ordering::AcqRel) {
        let _ = KSVC.register_subsystem(SubsystemKind::HidInput, &I2C_HID_OPS);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[i2c_touchpad.adm] Bound I2C/HID precision touchpad & registered HidInputOps.",
        );
    }
    bound
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_i2c_touchpad_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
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
        // SAFETY: Caller provides a valid sealed `SavedHardwareProfile`.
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
            let tok = &node.cap;
            let pci_i2c = node_matches_class(node, 0x0C, 0x80, 0xFF)
                || node_matches_class(node, 0x0C, 0x05, 0xFF)
                || node_matches_class(node, 0x09, 0x05, 0xFF);
            if (pci_i2c || tok.class == DeviceClass::I2cBus as u8) && bind(tok) == 0 {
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
        let bind_rc = bind(&req.hotplug.token);
        let rc = if bind_rc == 0 {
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

    if req.op == DriverAbiOp::PollHid as u32 {
        if req.hid_ring.is_null() {
            req.result = AbiStatus::InvalidRingOrStorage as i32;
            return req.result;
        }
        // SAFETY: Caller passes an initialized lock-free `SpscRing<IpcMessage, 64>`.
        let ring = unsafe { &*req.hid_ring };
        let mut pushed = poll_i2c_mmio(&req.token, ring, req.hotplug.generation);
        if !req.buf_ptr.is_null() && req.buf_len >= 8 {
            // SAFETY: Caller supplies a valid 8-byte HID-over-I2C report in `buf_ptr`.
            let rep = unsafe { &*req.buf_ptr.cast::<[u8; 8]>() };
            pushed = pushed.saturating_add(decode_touchpad_report(&req.token, ring, rep, req.hotplug.generation));
        }
        req.bound_count = pushed;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}
