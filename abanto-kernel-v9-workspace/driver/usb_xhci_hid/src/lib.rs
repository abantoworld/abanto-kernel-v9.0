#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal USB xHCI Controller + Boot HID (Keyboard & Mouse/Tablet) Driver (`usb_xhci_hid.adm`).
//! Multi-architecture (`x86_64`, `aarch64`, `riscv64`), `#![no_std]`, zero-heap, zero hardcoded
//! MMIO addresses: binds strictly via `CapabilityToken` and pushes HID events exclusively through
//! `abanto-abi::SpscRing<IpcMessage, 64>`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, CapPerm, CapabilityToken,
    DeviceClass, DriverAbiOp, DriverAbiRequest, DriverHandle, HidInputOps, HotPlugEvent,
    IpcMessage, KernelServiceVTable, KlogLevel, PciClass, SavedHardwareProfile, SpscRing,
    SubsystemKind, UsbHostOps, ABANTO_ABI_VERSION, ADM8_MAGIC, HID_OP_HEARTBEAT, HID_OP_HOTPLUG,
    HID_OP_KEY, HID_OP_MOUSE, INVALID_DRIVER_ID, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_USB_XHCI_HID_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: 0x0C,   // Serial Bus Controller
    subclass_match: 0x03, // USB
    prog_if_match: 0x30,  // xHCI
    flags: 0x01,          // Hot-loadable
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"usb_xhci_hid.adm\0\0\0\0",
};

static XHCI_PROBED: AtomicBool = AtomicBool::new(false);
static XHCI_LAST_PORTS: AtomicU32 = AtomicU32::new(0);
static HEARTBEAT_SENT: AtomicBool = AtomicBool::new(false);

struct XhciHidState {
    last_key_usage: u8,
    last_buttons: u8,
}

struct SyncXhciHidState(UnsafeCell<XhciHidState>);
// SAFETY: Polled from single driver polling context via `DriverAbiRequest`.
unsafe impl Sync for SyncXhciHidState {}

static STATE: SyncXhciHidState = SyncXhciHidState(UnsafeCell::new(XhciHidState {
    last_key_usage: 0,
    last_buttons: 0,
}));

struct XhciCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    event_ring_virt: *mut u8,
    event_ring_phys: u64,
}

struct SyncXhciCtrl(UnsafeCell<XhciCtrlState>);
// SAFETY: Initialized once during module init / bind.
unsafe impl Sync for SyncXhciCtrl {}

static XHCI_CTRL: SyncXhciCtrl = SyncXhciCtrl(UnsafeCell::new(XhciCtrlState {
    token: CapabilityToken::empty(),
    mmio: MmioRegion::empty(),
    event_ring_virt: core::ptr::null_mut(),
    event_ring_phys: 0,
}));

static USB_REGISTERED: AtomicBool = AtomicBool::new(false);
static CTRL_DRIVER_ID: AtomicU32 = AtomicU32::new(INVALID_DRIVER_ID);
static PORT_DRIVER_IDS: [AtomicU32; 32] = [const { AtomicU32::new(INVALID_DRIVER_ID) }; 32];
static LAST_DETACHED_ID: AtomicU32 = AtomicU32::new(INVALID_DRIVER_ID);

#[no_mangle]
pub extern "C" fn adm_device_detach(driver_id: u32) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };

    if CTRL_DRIVER_ID
        .compare_exchange(
            driver_id,
            INVALID_DRIVER_ID,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        LAST_DETACHED_ID.store(driver_id, Ordering::Release);
        USB_REGISTERED.store(false, Ordering::Release);
        XHCI_PROBED.store(false, Ordering::Release);
        XHCI_LAST_PORTS.store(0, Ordering::Release);
        HEARTBEAT_SENT.store(false, Ordering::Release);
        // SAFETY: Detach clears xHCI controller descriptor and frees DMA event ring.
        let ctrl = unsafe { &mut *XHCI_CTRL.0.get() };
        if !ctrl.event_ring_virt.is_null() {
            let _ = KSVC.free_dma(ctrl.event_ring_virt, 4096);
        }
        ctrl.event_ring_virt = core::ptr::null_mut();
        ctrl.event_ring_phys = 0;
        ctrl.mmio = MmioRegion::empty();
        ctrl.token = CapabilityToken::empty();
        // SAFETY: Reset pending HID key/button latches.
        let st = unsafe { &mut *STATE.0.get() };
        st.last_key_usage = 0;
        st.last_buttons = 0;
        return AbiStatus::Ok as i32;
    }

    let mut p = 0usize;
    while p < 32 {
        if PORT_DRIVER_IDS[p]
            .compare_exchange(
                driver_id,
                INVALID_DRIVER_ID,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            LAST_DETACHED_ID.store(driver_id, Ordering::Release);
            XHCI_LAST_PORTS.fetch_and(!(1u32 << p), Ordering::AcqRel);
            // SAFETY: Reset HID key/button latches for unplugged USB HID device.
            let st = unsafe { &mut *STATE.0.get() };
            st.last_key_usage = 0;
            st.last_buttons = 0;
            return AbiStatus::Ok as i32;
        }
        p += 1;
    }

    if LAST_DETACHED_ID.load(Ordering::Acquire) == driver_id {
        return AbiStatus::StaleHandle as i32;
    }
    if let Some(ctrl_h) = DriverHandle::from_raw(CTRL_DRIVER_ID.load(Ordering::Acquire)) {
        if ctrl_h.slot_index() == handle.slot_index() {
            return AbiStatus::StaleHandle as i32;
        }
    }
    let mut k = 0usize;
    while k < 32 {
        if let Some(port_h) = DriverHandle::from_raw(PORT_DRIVER_IDS[k].load(Ordering::Acquire)) {
            if port_h.slot_index() == handle.slot_index() {
                return AbiStatus::StaleHandle as i32;
            }
        }
        k += 1;
    }
    AbiStatus::NotFound as i32
}

extern "C" fn xhci_irq_handler(_irq_vector: u32, ctx: *mut c_void) -> i32 {
    if !ctx.is_null() {
        // SAFETY: `ctx` points to `XHCI_CTRL`.
        let ctrl = unsafe { &*ctx.cast::<XhciCtrlState>() };
        if ctrl.mmio.is_valid() {
            let _ = ctrl.mmio.read_u32(0x04);
        }
    }
    AbiStatus::Ok as i32
}

extern "C" fn usb_ops_init_controller(ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    if ctx.is_null() || token.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `CapabilityToken`.
    bind(unsafe { &*token })
}

extern "C" fn usb_ops_enumerate_ports(_ctx: *mut c_void, out_bitmap: *mut u32) -> i32 {
    if out_bitmap.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let bmap = XHCI_LAST_PORTS.load(Ordering::Acquire);
    // SAFETY: Caller provides valid writable `out_bitmap`.
    unsafe { core::ptr::write_volatile(out_bitmap, bmap) };
    AbiStatus::Ok as i32
}

extern "C" fn usb_ops_submit_transfer(
    ctx: *mut c_void,
    _slot_id: u8,
    _ep_id: u8,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32 {
    if ctx.is_null() || buf_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if buf_len == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    AbiStatus::Ok as i32
}

extern "C" fn hid_ops_bind_device(_ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    if token.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes valid `CapabilityToken`.
    bind(unsafe { &*token })
}

extern "C" fn hid_ops_poll_events(
    _ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    if token_ptr.is_null() || ring_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes initialized `CapabilityToken` and `SpscRing<IpcMessage, 64>`.
    let tok = unsafe { &*token_ptr };
    // SAFETY: Valid initialized SPSC ring.
    let ring = unsafe { &*ring_ptr };
    let (_ports, pushed) = poll_xhci_ports_and_rings(tok, ring, generation);
    pushed as i32
}

static USB_HOST_OPS: UsbHostOps = UsbHostOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<UsbHostOps>() as u32,
    port_count: 8,
    flags: 0x01,
    init_controller: usb_ops_init_controller,
    enumerate_ports: usb_ops_enumerate_ports,
    submit_transfer: usb_ops_submit_transfer,
    ctx: XHCI_CTRL.0.get().cast::<c_void>(),
    _reserved: [0; 4],
};

static HID_OPS: HidInputOps = HidInputOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<HidInputOps>() as u32,
    hid_kind_mask: 0x03, // Keyboard + Mouse/Tablet
    flags: 0x01,
    bind_device: hid_ops_bind_device,
    poll_events: hid_ops_poll_events,
    ctx: XHCI_CTRL.0.get().cast::<c_void>(),
    _reserved: [0; 4],
};

pub fn bind(token: &CapabilityToken) -> i32 {
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::IRQ_WAIT)
        || token.mmio_base == 0
    {
        return -1;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, token.mmio_base));
    let mut ring_phys = 0u64;
    let ring_virt = KSVC.alloc_dma(4096, 4096, &mut ring_phys);
    // SAFETY: Single initialization path updating `XHCI_CTRL`.
    let ctrl = unsafe { &mut *XHCI_CTRL.0.get() };
    if ctrl.token.active == 0 {
        ctrl.token = *token;
        ctrl.mmio = mmio;
        ctrl.event_ring_virt = ring_virt;
        ctrl.event_ring_phys = ring_phys;
        if token.irq_vector != 0 {
            let _ = KSVC.register_irq(
                token,
                token.irq_vector,
                xhci_irq_handler,
                XHCI_CTRL.0.get().cast::<c_void>(),
            );
        }
    }
    0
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
        let tok = &node.cap;
        let cls = tok.class;
        let pci_usb = node_matches_class(node, PciClass::SERIAL_BUS, PciClass::SERIAL_USB_SUB, PciClass::WILDCARD);
        if (pci_usb || cls == DeviceClass::UsbXhci as u8 || cls == DeviceClass::UsbHid as u8)
            && bind(tok) == 0
        {
            bound = bound.saturating_add(1);
        }
        i += 1;
    }

    if bound > 0 && !USB_REGISTERED.swap(true, Ordering::AcqRel) {
        let _ = KSVC.register_subsystem(SubsystemKind::UsbHost, &USB_HOST_OPS);
        let _ = KSVC.register_subsystem(SubsystemKind::HidInput, &HID_OPS);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[usb_xhci_hid.adm] Bound xHCI class 0x0C/0x03 & registered UsbHostOps + HidInputOps.",
        );
    }
    bound
}

/// Decodes USB HID Boot Keyboard Usage ID (0x04..=0x38) + Shift modifier bit into ASCII.
pub fn hid_usage_to_ascii(usage: u8, mods: u8) -> u8 {
    let shift = (mods & 0x22) != 0;
    match usage {
        0x04..=0x1D => {
            let base = b'a' + (usage - 0x04);
            if shift { base - 32 } else { base }
        }
        0x1E..=0x26 => {
            let unshifted = b"123456789";
            let shifted = b"!@#$%^&*(";
            let i = (usage - 0x1E) as usize;
            if shift { shifted[i] } else { unshifted[i] }
        }
        0x27 => if shift { b')' } else { b'0' },
        0x28 => b'\r',
        0x29 => 0x1B, // ESC
        0x2A => 0x08, // Backspace
        0x2B => b'\t',
        0x2C => b' ',
        0x2D => if shift { b'_' } else { b'-' },
        0x2E => if shift { b'+' } else { b'=' },
        0x2F => if shift { b'{' } else { b'[' },
        0x30 => if shift { b'}' } else { b']' },
        0x31 => if shift { b'|' } else { b'\\' },
        0x33 => if shift { b':' } else { b';' },
        0x34 => if shift { b'"' } else { b'\'' },
        0x35 => if shift { b'~' } else { b'`' },
        0x36 => if shift { b'<' } else { b',' },
        0x37 => if shift { b'>' } else { b'.' },
        0x38 => if shift { b'?' } else { b'/' },
        _ => 0,
    }
}

/// Decodes an 8-byte USB HID Boot Keyboard report and pushes `HID_OP_KEY` when pressed.
pub fn dispatch_boot_kbd_report(
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    report: &[u8; 8],
    generation: u32,
) -> u32 {
    // SAFETY: Single driver poll context mutating driver-private `STATE`.
    let st = unsafe { &mut *STATE.0.get() };
    let mods = report[0];
    let usage = report[2];
    if usage == 0 {
        st.last_key_usage = 0;
        return 0;
    }
    if usage == st.last_key_usage {
        return 0;
    }
    st.last_key_usage = usage;
    let ch = hid_usage_to_ascii(usage, mods);
    if ch == 0 {
        return 0;
    }
    let abi_mods = ((mods & 0x11 != 0) as u64) | (((mods & 0x44 != 0) as u64) << 1);
    let mut msg = IpcMessage::empty();
    msg.src_pid = 2;
    msg.dst_pid = 3;
    msg.opcode = HID_OP_KEY;
    msg.cap_slot = token.slot_id;
    msg.arg0 = ch as u64;
    msg.arg1 = abi_mods;
    msg.payload_crc = generation;
    msg.token = *token;
    msg.payload[0] = usage as u64;
    if ring.push(msg).is_ok() { 1 } else { 0 }
}

/// Decodes a USB HID Boot Mouse / Tablet report (4-byte relative `[btn, dx, dy, wheel]`).
pub fn dispatch_boot_mouse_report(
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    report: &[u8; 4],
    generation: u32,
) -> u32 {
    let buttons = report[0] & 0x07;
    let dx = (report[1] as i8) as i16;
    let dy = (report[2] as i8) as i16;
    // SAFETY: Single driver poll context mutating driver-private `STATE`.
    let st = unsafe { &mut *STATE.0.get() };
    if dx == 0 && dy == 0 && buttons == st.last_buttons {
        return 0;
    }
    st.last_buttons = buttons;
    let mut msg = IpcMessage::empty();
    msg.src_pid = 2;
    msg.dst_pid = 3;
    msg.opcode = HID_OP_MOUSE;
    msg.cap_slot = token.slot_id;
    msg.payload_crc = generation;
    msg.token = *token;
    msg.payload[0] = ((dx as u16) as u64)
        | (((dy as u16) as u64) << 16)
        | ((buttons as u64) << 32)
        | (1u64 << 40);
    if ring.push(msg).is_ok() { 1 } else { 0 }
}

fn poll_xhci_ports_and_rings(
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    generation: u32,
) -> (u32, u32) {
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::IRQ_WAIT)
        || token.mmio_base == 0
        || token.mmio_size < 0x20
    {
        return (0, 0);
    }

    // SAFETY: xHCI Capability register offset 0x00 verified inside `token.mmio_size >= 0x20`.
    let cap_ver = unsafe { core::ptr::read_volatile(token.mmio_base as *const u32) };
    let cap_len = (cap_ver & 0xFF) as u64;
    if cap_len < 0x20 || cap_len > 0x100 {
        return (0, 0);
    }
    // SAFETY: `HCSPARAMS1` at BAR0 + 0x04 inside `token.mmio_size >= 0x20`.
    let hcsparams1 = unsafe { core::ptr::read_volatile((token.mmio_base + 0x04) as *const u32) };
    // SAFETY: `RTSOFF` at BAR0 + 0x18 inside `token.mmio_size >= 0x20`.
    let rtsoff = unsafe { core::ptr::read_volatile((token.mmio_base + 0x18) as *const u32) } & !0x1F;
    let max_ports = ((hcsparams1 >> 24) & 0xFF).min(32);

    // Acknowledge Interrupter 0 IMAN if pending & mapped within `mmio_size`.
    let rt_iman_off = (rtsoff as u64).saturating_add(0x20);
    if rt_iman_off.saturating_add(0x20) <= token.mmio_size {
        // SAFETY: `IMAN` bounds-checked against `token.mmio_size`.
        let iman = unsafe { core::ptr::read_volatile((token.mmio_base + rt_iman_off) as *const u32) };
        if (iman & 0x01) != 0 && token.has_perm(CapPerm::MMIO_WRITE) {
            // SAFETY: Clear RW1C interrupt pending flag.
            unsafe { core::ptr::write_volatile((token.mmio_base + rt_iman_off) as *mut u32, iman | 0x01) };
        }
    }

    let mut conn_bitmap = 0u32;
    let mut csc_ports = 0u32;
    let mut p = 0u32;
    while p < max_ports {
        let portsc_off = cap_len + 0x400 + (p as u64) * 0x10;
        if portsc_off.saturating_add(4) > token.mmio_size {
            break;
        }
        // SAFETY: `PORTSC` offset bounds-checked against `token.mmio_size`.
        let portsc = unsafe { core::ptr::read_volatile((token.mmio_base + portsc_off) as *const u32) };
        if portsc != 0xFFFF_FFFF {
            if (portsc & 0x01) != 0 {
                conn_bitmap |= 1u32 << p;
            }
            if (portsc & (1u32 << 17)) != 0 {
                csc_ports |= 1u32 << p;
            }
        }
        p += 1;
    }

    let mut pushed = 0u32;
    let was_probed = XHCI_PROBED.swap(true, Ordering::AcqRel);
    let prev_bitmap = XHCI_LAST_PORTS.swap(conn_bitmap, Ordering::AcqRel);
    let changed = if was_probed { prev_bitmap ^ conn_bitmap } else { csc_ports };

    if changed != 0 {
        let mut msg = IpcMessage::empty();
        msg.src_pid = 2;
        msg.dst_pid = 3;
        msg.opcode = HID_OP_HOTPLUG;
        msg.cap_slot = token.slot_id;
        msg.arg0 = changed.trailing_zeros() as u64 + 1;
        msg.arg1 = (conn_bitmap as u64) | ((generation as u64) << 32);
        msg.payload_crc = token.nonce;
        msg.token = *token;
        msg.payload[0] = changed as u64;
        if ring.push(msg).is_ok() {
            pushed = pushed.saturating_add(1);
        }
    }

    (max_ports, pushed)
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_usb_xhci_hid_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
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
            let tok = &node.cap;
            let cls = tok.class;
            let pci_usb = node_matches_class(node, 0x0C, 0x03, 0xFF);
            if (pci_usb || cls == DeviceClass::UsbXhci as u8 || cls == DeviceClass::UsbHid as u8)
                && bind(tok) == 0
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
        let hp: &HotPlugEvent = &req.hotplug;
        let bind_rc = bind(&hp.token);
        let rc = if bind_rc == 0 {
            if DriverHandle::from_raw(req.bound_count).is_some() {
                if hp.port_id == 0 {
                    CTRL_DRIVER_ID.store(req.bound_count, Ordering::Release);
                } else {
                    let port_idx = ((hp.port_id - 1) as usize) & 31;
                    PORT_DRIVER_IDS[port_idx].store(req.bound_count, Ordering::Release);
                }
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
        let (ports_raw, mut pushed) = poll_xhci_ports_and_rings(&req.token, ring, req.hotplug.generation);

        if !req.buf_ptr.is_null() && req.buf_len >= 8 {
            // SAFETY: Caller provides a valid 8-byte USB HID boot keyboard report in `buf_ptr`.
            let rep = unsafe { &*req.buf_ptr.cast::<[u8; 8]>() };
            pushed = pushed.saturating_add(dispatch_boot_kbd_report(&req.token, ring, rep, req.hotplug.generation));
        }

        if !HEARTBEAT_SENT.swap(true, Ordering::AcqRel) {
            let mut msg = IpcMessage::empty();
            msg.src_pid = 2;
            msg.dst_pid = 3;
            msg.opcode = HID_OP_HEARTBEAT;
            msg.cap_slot = req.token.slot_id;
            msg.arg0 = req.token.mmio_base;
            msg.arg1 = ports_raw as u64;
            msg.payload_crc = req.hotplug.generation;
            msg.token = req.token;
            if ring.push(msg).is_ok() {
                pushed = pushed.saturating_add(1);
            }
        }
        req.bound_count = pushed;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}
