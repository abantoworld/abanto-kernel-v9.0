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
    DeviceClass, DeviceLifecycleState, DriverAbiOp, DriverAbiRequest, DriverHandle, HidInputOps,
    HotPlugEvent, IpcMessage, KernelServiceVTable, KlogLevel, LiveDeviceRegistry, PciClass,
    PowerState, SavedHardwareProfile, SpscRing, SubsystemKind, UsbHostOps, ABANTO_ABI_VERSION,
    ADM8_MAGIC, HID_OP_HEARTBEAT, HID_OP_HOTPLUG, HID_OP_KEY, HID_OP_MOUSE, INVALID_DRIVER_ID,
    MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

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

#[derive(Clone, Copy)]
struct XhciHidState {
    last_key_usage: u8,
    last_buttons: u8,
}

impl XhciHidState {
    const fn empty() -> Self {
        Self {
            last_key_usage: 0,
            last_buttons: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct XhciCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    event_ring_virt: *mut u8,
    event_ring_phys: u64,
    hid: XhciHidState,
}

impl XhciCtrlState {
    const fn empty() -> Self {
        Self {
            token: CapabilityToken::empty(),
            mmio: MmioRegion::empty(),
            event_ring_virt: core::ptr::null_mut(),
            event_ring_phys: 0,
            hid: XhciHidState::empty(),
        }
    }
}

struct SyncXhciSlots(UnsafeCell<[XhciCtrlState; MAX_DRIVER_SLOTS]>);
// SAFETY: Managed sequentially per slot across C-ABI USB/HID callbacks.
unsafe impl Sync for SyncXhciSlots {}

static XHCI_SLOTS: SyncXhciSlots =
    SyncXhciSlots(UnsafeCell::new([const { XhciCtrlState::empty() }; MAX_DRIVER_SLOTS]));

static USB_REGISTERED: AtomicBool = AtomicBool::new(false);
static SLOT_DRIVER_IDS: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_LAST_DETACHED: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_NEXT_GEN: [AtomicU16; MAX_DRIVER_SLOTS] =
    [const { AtomicU16::new(1) }; MAX_DRIVER_SLOTS];
static SLOT_PROBED: [AtomicBool; MAX_DRIVER_SLOTS] = [const { AtomicBool::new(false) }; MAX_DRIVER_SLOTS];
static SLOT_LAST_PORTS: [AtomicU32; MAX_DRIVER_SLOTS] = [const { AtomicU32::new(0) }; MAX_DRIVER_SLOTS];
static SLOT_HEARTBEAT_SENT: [AtomicBool; MAX_DRIVER_SLOTS] =
    [const { AtomicBool::new(false) }; MAX_DRIVER_SLOTS];
static PRIMARY_SLOT: AtomicU32 = AtomicU32::new(0);

static PORT_DRIVER_IDS: [AtomicU32; 32] = [const { AtomicU32::new(INVALID_DRIVER_ID) }; 32];
static PORT_LAST_DETACHED: [AtomicU32; 32] = [const { AtomicU32::new(INVALID_DRIVER_ID) }; 32];
static PORT_NEXT_GEN: [AtomicU16; 32] = [const { AtomicU16::new(1) }; 32];
static PORT_CTRL_SLOT: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];

fn any_slot_or_port_active() -> bool {
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) != INVALID_DRIVER_ID {
            return true;
        }
        i += 1;
    }
    let mut p = 0usize;
    while p < 32 {
        if PORT_DRIVER_IDS[p].load(Ordering::Acquire) != INVALID_DRIVER_ID {
            return true;
        }
        p += 1;
    }
    false
}

fn active_ctrl_slot_idx() -> usize {
    let primary = (PRIMARY_SLOT.load(Ordering::Acquire) as usize).min(MAX_DRIVER_SLOTS - 1);
    if SLOT_DRIVER_IDS[primary].load(Ordering::Acquire) != INVALID_DRIVER_ID {
        return primary;
    }
    // SAFETY: Read-only slot active token check.
    let slots = unsafe { &*XHCI_SLOTS.0.get() };
    if slots[primary].token.active != 0 {
        return primary;
    }
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) != INVALID_DRIVER_ID || slots[i].token.active != 0 {
            return i;
        }
        i += 1;
    }
    primary
}

fn adm_device_detach_impl(driver_id: u32) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx < MAX_DRIVER_SLOTS
        && SLOT_DRIVER_IDS[idx]
            .compare_exchange(
                driver_id,
                INVALID_DRIVER_ID,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    {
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
        SLOT_PROBED[idx].store(false, Ordering::Release);
        SLOT_LAST_PORTS[idx].store(0, Ordering::Release);
        SLOT_HEARTBEAT_SENT[idx].store(false, Ordering::Release);
        if !any_slot_or_port_active() {
            USB_REGISTERED.store(false, Ordering::Release);
        }
        // SAFETY: Detach clears only this controller slot's descriptor and frees its DMA event ring.
        let slots = unsafe { &mut *XHCI_SLOTS.0.get() };
        let ctrl = &mut slots[idx];
        if !ctrl.event_ring_virt.is_null() {
            let _ = KSVC.free_dma(ctrl.event_ring_virt, 4096);
        }
        *ctrl = XhciCtrlState::empty();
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
            PORT_LAST_DETACHED[p].store(driver_id, Ordering::Release);
            let next_gen = if handle.generation() == u16::MAX {
                1
            } else {
                handle.generation() + 1
            };
            if next_gen > PORT_NEXT_GEN[p].load(Ordering::Acquire)
                || handle.generation() == u16::MAX
            {
                PORT_NEXT_GEN[p].store(next_gen, Ordering::Release);
            }
            let owner_slot = (PORT_CTRL_SLOT[p].load(Ordering::Acquire) as usize).min(MAX_DRIVER_SLOTS - 1);
            SLOT_LAST_PORTS[owner_slot].fetch_and(!(1u32 << p), Ordering::AcqRel);
            // SAFETY: Reset pending HID key/button latches for unplugged USB HID device on its controller slot.
            let slots = unsafe { &mut *XHCI_SLOTS.0.get() };
            slots[owner_slot].hid = XhciHidState::empty();
            return AbiStatus::Ok as i32;
        }
        p += 1;
    }

    if idx < MAX_DRIVER_SLOTS {
        if SLOT_LAST_DETACHED[idx].load(Ordering::Acquire) == driver_id
            || handle.generation() < SLOT_NEXT_GEN[idx].load(Ordering::Acquire)
        {
            return AbiStatus::StaleHandle as i32;
        }
        if let Some(ctrl_h) = DriverHandle::from_raw(SLOT_DRIVER_IDS[idx].load(Ordering::Acquire)) {
            if ctrl_h.slot_index() == handle.slot_index() {
                return AbiStatus::StaleHandle as i32;
            }
        }
    }

    let mut k = 0usize;
    while k < 32 {
        if PORT_LAST_DETACHED[k].load(Ordering::Acquire) == driver_id {
            return AbiStatus::StaleHandle as i32;
        }
        if let Some(port_h) = DriverHandle::from_raw(PORT_DRIVER_IDS[k].load(Ordering::Acquire)) {
            if port_h.slot_index() == handle.slot_index() {
                return AbiStatus::StaleHandle as i32;
            }
        }
        k += 1;
    }
    AbiStatus::NotFound as i32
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

fn xhci_irq_handler_impl(_irq_vector: u32, ctx: *mut c_void) -> i32 {
    if !ctx.is_null() {
        // SAFETY: `ctx` points to this slot's `XhciCtrlState`.
        let ctrl = unsafe { &*ctx.cast::<XhciCtrlState>() };
        if ctrl.mmio.is_valid() {
            let _ = ctrl.mmio.read_u32(0x04);
        }
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn usb_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    usb_on_power_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn usb_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    usb_on_power_state_change_impl(ctx, driver_id, action, target_state)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn xhci_irq_handler(irq_vector: u32, ctx: *mut c_void) -> i32 {
    xhci_irq_handler_impl(irq_vector, ctx)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn xhci_irq_handler(irq_vector: u32, ctx: *mut c_void) -> i32 {
    xhci_irq_handler_impl(irq_vector, ctx)
}

fn usb_ops_init_controller_impl(ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    if ctx.is_null() || token.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `CapabilityToken`.
    bind(unsafe { &*token })
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn usb_ops_init_controller(ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    usb_ops_init_controller_impl(ctx, token)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn usb_ops_init_controller(ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    usb_ops_init_controller_impl(ctx, token)
}

fn usb_ops_enumerate_ports_impl(_ctx: *mut c_void, out_bitmap: *mut u32) -> i32 {
    if out_bitmap.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let idx = active_ctrl_slot_idx();
    let bmap = SLOT_LAST_PORTS[idx].load(Ordering::Acquire);
    // SAFETY: Caller provides valid writable `out_bitmap`.
    unsafe { core::ptr::write_volatile(out_bitmap, bmap) };
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn usb_ops_enumerate_ports(ctx: *mut c_void, out_bitmap: *mut u32) -> i32 {
    usb_ops_enumerate_ports_impl(ctx, out_bitmap)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn usb_ops_enumerate_ports(ctx: *mut c_void, out_bitmap: *mut u32) -> i32 {
    usb_ops_enumerate_ports_impl(ctx, out_bitmap)
}

fn usb_ops_submit_transfer_impl(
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

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn usb_ops_submit_transfer(
    ctx: *mut c_void,
    slot_id: u8,
    ep_id: u8,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32 {
    usb_ops_submit_transfer_impl(ctx, slot_id, ep_id, buf_ptr, buf_len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn usb_ops_submit_transfer(
    ctx: *mut c_void,
    slot_id: u8,
    ep_id: u8,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32 {
    usb_ops_submit_transfer_impl(ctx, slot_id, ep_id, buf_ptr, buf_len)
}

fn hid_ops_bind_device_impl(_ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    if token.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes valid `CapabilityToken`.
    bind(unsafe { &*token })
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn hid_ops_bind_device(ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    hid_ops_bind_device_impl(ctx, token)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn hid_ops_bind_device(ctx: *mut c_void, token: *const CapabilityToken) -> i32 {
    hid_ops_bind_device_impl(ctx, token)
}

fn hid_ops_poll_events_impl(
    _ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    if token_ptr.is_null() || ring_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let idx = active_ctrl_slot_idx();
    // SAFETY: Caller passes initialized `CapabilityToken` and `SpscRing<IpcMessage, 64>`.
    let tok = unsafe { &*token_ptr };
    // SAFETY: Valid initialized SPSC ring.
    let ring = unsafe { &*ring_ptr };
    let (_ports, pushed) = poll_xhci_ports_and_rings(idx, tok, ring, generation);
    pushed as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn hid_ops_poll_events(
    ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    hid_ops_poll_events_impl(ctx, token_ptr, ring_ptr, generation)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn hid_ops_poll_events(
    ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    hid_ops_poll_events_impl(ctx, token_ptr, ring_ptr, generation)
}

fn usb_on_power_state_change_impl(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        XHCI_SLOTS.0.get()
    } else {
        ctx.cast::<[XhciCtrlState; MAX_DRIVER_SLOTS]>()
    };
    let quiesce_ctrl = |ctrl: &mut XhciCtrlState, st: PowerState| {
        if ctrl.token.active == 0 {
            return;
        }
        if st != PowerState::Active {
            ctrl.hid = XhciHidState::empty();
            if ctrl.mmio.is_valid() {
                let cap_len = ctrl.mmio.read_u32(0x00).unwrap_or(0x20) & 0xFF;
                let op_base = cap_len as u64;
                if let Some(usbcmd) = ctrl.mmio.read_u32(op_base) {
                    let _ = ctrl.mmio.write_u32(op_base, usbcmd & !0x0001);
                }
            }
        } else if ctrl.mmio.is_valid() {
            let cap_len = ctrl.mmio.read_u32(0x00).unwrap_or(0x20) & 0xFF;
            let op_base = cap_len as u64;
            if let Some(usbcmd) = ctrl.mmio.read_u32(op_base) {
                let _ = ctrl.mmio.write_u32(op_base, usbcmd | 0x0001);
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
        let is_ctrl = SLOT_DRIVER_IDS[idx].load(Ordering::Acquire) == driver_id;
        let is_port = !is_ctrl && PORT_DRIVER_IDS.iter().any(|p| p.load(Ordering::Acquire) == driver_id);
        if !is_ctrl && !is_port {
            return AbiStatus::StaleHandle as i32;
        }
        // SAFETY: Quiescing/resuming targeted xHCI controller slot.
        let ctrl = unsafe { &mut (*slots_ptr)[idx] };
        quiesce_ctrl(ctrl, state);
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast power state transition across all active xHCI controller slots.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        quiesce_ctrl(&mut slots[i], state);
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

struct SyncUsbHostOps(UnsafeCell<UsbHostOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncUsbHostOps {}

struct SyncHidInputOps(UnsafeCell<HidInputOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncHidInputOps {}

static USB_HOST_OPS: SyncUsbHostOps = SyncUsbHostOps(UnsafeCell::new(UsbHostOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<UsbHostOps>() as u32,
    port_count: 8,
    flags: 0x01,
    init_controller: usb_ops_init_controller,
    enumerate_ports: usb_ops_enumerate_ports,
    submit_transfer: usb_ops_submit_transfer,
    ctx: XHCI_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

static HID_OPS: SyncHidInputOps = SyncHidInputOps(UnsafeCell::new(HidInputOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<HidInputOps>() as u32,
    hid_kind_mask: 0x03, // Keyboard + Mouse/Tablet
    flags: 0x01,
    bind_device: hid_ops_bind_device,
    poll_events: hid_ops_poll_events,
    ctx: XHCI_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

fn bind_slot(slot_idx: usize, token: &CapabilityToken) -> i32 {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return -1;
    }
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::IRQ_WAIT)
        || token.mmio_base == 0
    {
        return -1;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, 0));
    // SAFETY: Single initialization path updating controller slot `slot_idx`.
    let slots = unsafe { &mut *XHCI_SLOTS.0.get() };
    let ctrl = &mut slots[slot_idx];
    if ctrl.event_ring_virt.is_null() {
        let mut ring_phys = 0u64;
        let ring_virt = KSVC.alloc_dma(4096, 4096, &mut ring_phys);
        ctrl.event_ring_virt = ring_virt;
        ctrl.event_ring_phys = ring_phys;
    }
    ctrl.token = *token;
    ctrl.mmio = mmio;
    ctrl.hid = XhciHidState::empty();
    if token.irq_vector != 0 {
        let _ = KSVC.register_irq(
            token,
            token.irq_vector,
            xhci_irq_handler,
            (ctrl as *mut XhciCtrlState).cast::<c_void>(),
        );
    }
    PRIMARY_SLOT.store(slot_idx as u32, Ordering::Release);
    0
}

pub fn bind(token: &CapabilityToken) -> i32 {
    bind_slot(active_ctrl_slot_idx(), token)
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
        if slot.class_code == PciClass::SERIAL_BUS
            && slot.subclass == PciClass::SERIAL_USB_SUB
            && slot.bars[0].active != 0
            && slot.bars[0].is_io == 0
            && slot.bars[0].phys_addr != 0
        {
            let tok = CapabilityToken {
                slot_id: (idx as u32) + 1,
                generation: slot.slot_generation.max(gen),
                perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::IRQ_WAIT | CapPerm::DMA_SUBMIT,
                node_index: idx as u16,
                class: DeviceClass::UsbXhci as u8,
                active: 1,
                mmio_base: slot.bars[0].phys_addr,
                mmio_size: slot.bars[0].size.max(0x1000),
                irq_vector: if slot.irq_line != 0 { slot.irq_line } else { slot.gsi },
                nonce: slot.nonce,
            };
            let slot_idx = (*bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_slot(slot_idx, &tok) == 0 {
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
        let pci_usb = node_matches_class(
            node,
            PciClass::SERIAL_BUS,
            PciClass::SERIAL_USB_SUB,
            PciClass::WILDCARD,
        );
        if pci_usb || cls == DeviceClass::UsbXhci as u8 || cls == DeviceClass::UsbHid as u8 {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_slot(slot_idx, tok) == 0 {
                bound = bound.saturating_add(1);
            }
        }
        i += 1;
    }

    if bound > 0 && !USB_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: Setting `on_power_state_change` hooks on USB & HID VTables prior to registration.
        unsafe {
            (*USB_HOST_OPS.0.get()).set_power_hook(usb_on_power_state_change);
            (*HID_OPS.0.get()).set_power_hook(usb_on_power_state_change);
        }
        let usb_ops_ref: &'static UsbHostOps = unsafe { &*USB_HOST_OPS.0.get() };
        let hid_ops_ref: &'static HidInputOps = unsafe { &*HID_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::UsbHost, usb_ops_ref);
        let _ = KSVC.register_subsystem(SubsystemKind::HidInput, hid_ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[usb_xhci_hid.adm] Bound xHCI class 0x0C/0x03 & registered UsbHostOps + HidInputOps.",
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

fn dispatch_boot_kbd_report_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    report: &[u8; 8],
    generation: u32,
) -> u32 {
    let idx = slot_idx.min(MAX_DRIVER_SLOTS - 1);
    // SAFETY: Single driver poll context mutating driver-private slot HID state.
    let slots = unsafe { &mut *XHCI_SLOTS.0.get() };
    let st = &mut slots[idx].hid;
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

/// Decodes an 8-byte USB HID Boot Keyboard report and pushes `HID_OP_KEY` when pressed.
pub fn dispatch_boot_kbd_report(
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    report: &[u8; 8],
    generation: u32,
) -> u32 {
    dispatch_boot_kbd_report_slot(active_ctrl_slot_idx(), token, ring, report, generation)
}

fn dispatch_boot_mouse_report_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    report: &[u8; 4],
    generation: u32,
) -> u32 {
    let idx = slot_idx.min(MAX_DRIVER_SLOTS - 1);
    let buttons = report[0] & 0x07;
    let dx = (report[1] as i8) as i16;
    let dy = (report[2] as i8) as i16;
    // SAFETY: Single driver poll context mutating driver-private slot HID state.
    let slots = unsafe { &mut *XHCI_SLOTS.0.get() };
    let st = &mut slots[idx].hid;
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

/// Decodes a USB HID Boot Mouse / Tablet report (4-byte relative `[btn, dx, dy, wheel]`).
pub fn dispatch_boot_mouse_report(
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    report: &[u8; 4],
    generation: u32,
) -> u32 {
    dispatch_boot_mouse_report_slot(active_ctrl_slot_idx(), token, ring, report, generation)
}

fn poll_xhci_ports_and_rings(
    slot_idx: usize,
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    generation: u32,
) -> (u32, u32) {
    let idx = slot_idx.min(MAX_DRIVER_SLOTS - 1);
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::IRQ_WAIT)
        || token.mmio_base == 0
        || token.mmio_size < 0x20
    {
        return (0, 0);
    }

    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, 0));
    if !mmio.is_valid() {
        return (0, 0);
    }

    let cap_ver = mmio.read_u32(0x00).unwrap_or(0);
    let cap_len = (cap_ver & 0xFF) as u64;
    if cap_len < 0x20 || cap_len > 0x100 {
        return (0, 0);
    }
    let hcsparams1 = mmio.read_u32(0x04).unwrap_or(0);
    let rtsoff = mmio.read_u32(0x18).unwrap_or(0) & !0x1F;
    let max_ports = ((hcsparams1 >> 24) & 0xFF).min(32);

    // Acknowledge Interrupter 0 IMAN if pending & mapped within `mmio_size`.
    let rt_iman_off = (rtsoff as u64).saturating_add(0x20);
    if rt_iman_off.saturating_add(0x20) <= token.mmio_size {
        if let Some(iman) = mmio.read_u32(rt_iman_off) {
            if (iman & 0x01) != 0 && token.has_perm(CapPerm::MMIO_WRITE) {
                let _ = mmio.write_u32(rt_iman_off, iman | 0x01);
            }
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
        let portsc = mmio.read_u32(portsc_off).unwrap_or(0xFFFF_FFFF);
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
    let was_probed = SLOT_PROBED[idx].swap(true, Ordering::AcqRel);
    let prev_bitmap = SLOT_LAST_PORTS[idx].swap(conn_bitmap, Ordering::AcqRel);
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

fn abanto_drv_usb_xhci_hid_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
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
            if extra > 0 && !USB_REGISTERED.swap(true, Ordering::AcqRel) {
                unsafe {
                    (*USB_HOST_OPS.0.get()).set_power_hook(usb_on_power_state_change);
                    (*HID_OPS.0.get()).set_power_hook(usb_on_power_state_change);
                }
                let usb_ops_ref: &'static UsbHostOps = unsafe { &*USB_HOST_OPS.0.get() };
                let hid_ops_ref: &'static HidInputOps = unsafe { &*HID_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::UsbHost, usb_ops_ref);
                let _ = KSVC.register_subsystem(SubsystemKind::HidInput, hid_ops_ref);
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
            // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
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
                let cls = tok.class;
                let pci_usb = node_matches_class(node, 0x0C, 0x03, 0xFF);
                if pci_usb || cls == DeviceClass::UsbXhci as u8 || cls == DeviceClass::UsbHid as u8 {
                    let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                    if bind_slot(slot_idx, tok) == 0 {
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
        let hp: HotPlugEvent = req.hotplug;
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
        if hp.port_id != 0 {
            let port_idx = ((hp.port_id - 1) as usize) & 31;
            if handle.generation() < PORT_NEXT_GEN[port_idx].load(Ordering::Acquire) {
                req.result = AbiStatus::StaleHandle as i32;
                return req.result;
            }
        }
        let bind_rc = bind_slot(slot_idx, &hp.token);
        let rc = if bind_rc == 0 {
            if hp.port_id == 0 {
                SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
                if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
                    SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
                }
            } else {
                let port_idx = ((hp.port_id - 1) as usize) & 31;
                PORT_DRIVER_IDS[port_idx].store(handle.raw(), Ordering::Release);
                PORT_CTRL_SLOT[port_idx].store(slot_idx as u32, Ordering::Release);
                if handle.generation() > PORT_NEXT_GEN[port_idx].load(Ordering::Acquire) {
                    PORT_NEXT_GEN[port_idx].store(handle.generation(), Ordering::Release);
                }
            }
            if !USB_REGISTERED.swap(true, Ordering::AcqRel) {
                // SAFETY: Setting `on_power_state_change` hooks on USB & HID VTables prior to registration.
                unsafe {
                    (*USB_HOST_OPS.0.get()).set_power_hook(usb_on_power_state_change);
                    (*HID_OPS.0.get()).set_power_hook(usb_on_power_state_change);
                }
                let usb_ops_ref: &'static UsbHostOps = unsafe { &*USB_HOST_OPS.0.get() };
                let hid_ops_ref: &'static HidInputOps = unsafe { &*HID_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::UsbHost, usb_ops_ref);
                let _ = KSVC.register_subsystem(SubsystemKind::HidInput, hid_ops_ref);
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
        let rc = usb_on_power_state_change(
            XHCI_SLOTS.0.get().cast::<c_void>(),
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
            .unwrap_or_else(active_ctrl_slot_idx);
        // SAFETY: Caller passes an initialized lock-free `SpscRing<IpcMessage, 64>`.
        let ring = unsafe { &*req.hid_ring };
        let (ports_raw, mut pushed) =
            poll_xhci_ports_and_rings(slot_idx, &req.token, ring, req.hotplug.generation);

        if !req.buf_ptr.is_null() && req.buf_len >= 8 {
            // SAFETY: Caller provides a valid 8-byte USB HID boot keyboard report in `buf_ptr`.
            let rep = unsafe { &*req.buf_ptr.cast::<[u8; 8]>() };
            pushed = pushed.saturating_add(dispatch_boot_kbd_report_slot(
                slot_idx,
                &req.token,
                ring,
                rep,
                req.hotplug.generation,
            ));
        }

        if !SLOT_HEARTBEAT_SENT[slot_idx].swap(true, Ordering::AcqRel) {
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drv_usb_xhci_hid_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_usb_xhci_hid_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_usb_xhci_hid_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_usb_xhci_hid_entry_impl(req_ptr)
}
