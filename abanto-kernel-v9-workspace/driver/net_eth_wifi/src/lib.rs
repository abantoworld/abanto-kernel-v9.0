#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal Network Interface Driver (`net_eth_wifi.adm`).
//! Dynamically discovers & binds PCI Class `0x02` controllers (Ethernet `0x00`, Wi-Fi `0x80`)
//! via `SavedHardwareProfile` and registers `NetDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, ieee_crc32, node_matches_class, AbiStatus, Adm8Header, CapPerm,
    CapabilityToken, DeviceClass, DriverAbiOp, DriverAbiRequest, DriverHandle, KernelServiceVTable,
    KlogLevel, NetDeviceOps, PciClass, PowerState, SavedHardwareProfile, SubsystemKind,
    ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_NET_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: PciClass::NETWORK,
    subclass_match: PciClass::WILDCARD,
    prog_if_match: PciClass::WILDCARD,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"net_eth_wifi.adm\0\0\0\0",
};

#[derive(Clone, Copy)]
struct NetCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    tx_ring_virt: *mut u8,
    tx_ring_phys: u64,
    tx_packets: u64,
    rx_packets: u64,
    mac_addr: [u8; 6],
    is_wireless: u8,
}

impl NetCtrlState {
    const fn empty() -> Self {
        Self {
            token: CapabilityToken::empty(),
            mmio: MmioRegion::empty(),
            tx_ring_virt: core::ptr::null_mut(),
            tx_ring_phys: 0,
            tx_packets: 0,
            rx_packets: 0,
            mac_addr: [0x02, 0xAB, 0x90, 0x00, 0x00, 0x01],
            is_wireless: 0,
        }
    }
}

struct SyncNetSlots(UnsafeCell<[NetCtrlState; MAX_DRIVER_SLOTS]>);
// SAFETY: Managed sequentially per slot across C-ABI network callbacks.
unsafe impl Sync for SyncNetSlots {}

static NET_SLOTS: SyncNetSlots =
    SyncNetSlots(UnsafeCell::new([const { NetCtrlState::empty() }; MAX_DRIVER_SLOTS]));

static NET_REGISTERED: AtomicBool = AtomicBool::new(false);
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
                NET_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach tears down only this slot's DMA ring & NIC state.
            let slots = unsafe { &mut *NET_SLOTS.0.get() };
            let st = &mut slots[idx];
            if !st.tx_ring_virt.is_null() {
                let _ = KSVC.free_dma(st.tx_ring_virt, 4096);
            }
            *st = NetCtrlState::empty();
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

fn active_net_slot<'a>(ctx: *mut c_void) -> Option<&'a mut NetCtrlState> {
    if ctx.is_null() {
        return None;
    }
    let slots = unsafe { &mut *ctx.cast::<[NetCtrlState; MAX_DRIVER_SLOTS]>() };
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

extern "C" fn net_irq_handler(_irq_vector: u32, ctx: *mut c_void) -> i32 {
    if !ctx.is_null() {
        // SAFETY: `ctx` points to this slot's `NetCtrlState`.
        let st = unsafe { &*ctx.cast::<NetCtrlState>() };
        if st.mmio.is_valid() {
            let _ = st.mmio.read_u32(0x00);
        }
    }
    AbiStatus::Ok as i32
}

extern "C" fn net_get_link_status(ctx: *mut c_void, out_up: *mut u32) -> i32 {
    if ctx.is_null() || out_up.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let Some(st) = active_net_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    let mut link = if st.token.active != 0 { 1u32 } else { 0u32 };
    if st.mmio.is_valid() {
        if let Some(status) = st.mmio.read_u32(0x08) {
            if status != 0xFFFF_FFFF {
                link = ((status & 0x02) != 0 || status != 0) as u32;
            }
        }
    }
    // SAFETY: Caller provides valid writable `out_up` pointer.
    unsafe { core::ptr::write_volatile(out_up, link) };
    AbiStatus::Ok as i32
}

extern "C" fn net_tx_packet(ctx: *mut c_void, pkt_ptr: *const u8, pkt_len: usize) -> i32 {
    if ctx.is_null() || pkt_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if pkt_len == 0 || pkt_len > 1536 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_net_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    if !st.tx_ring_virt.is_null() {
        // SAFETY: `tx_ring_virt` holds a 4096-byte DMA descriptor + packet buffer allocated via `alloc_dma`.
        unsafe {
            core::ptr::copy_nonoverlapping(pkt_ptr, st.tx_ring_virt, pkt_len);
        }
    }
    st.tx_packets = st.tx_packets.saturating_add(1);
    AbiStatus::Ok as i32
}

extern "C" fn net_rx_packet(
    ctx: *mut c_void,
    pkt_ptr: *mut u8,
    max_len: usize,
    out_len: *mut usize,
) -> i32 {
    if ctx.is_null() || pkt_ptr.is_null() || out_len.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if max_len == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_net_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    st.rx_packets = st.rx_packets.saturating_add(0);
    // SAFETY: Caller supplies valid `out_len` pointer.
    unsafe { core::ptr::write_volatile(out_len, 0) };
    AbiStatus::Ok as i32
}

#[no_mangle]
pub extern "C" fn net_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        NET_SLOTS.0.get()
    } else {
        ctx.cast::<[NetCtrlState; MAX_DRIVER_SLOTS]>()
    };
    // SAFETY: Updating shared `NET_OPS.link_up` during serialized power transition.
    unsafe {
        (*NET_OPS.0.get()).link_up = (state == PowerState::Active) as u8;
    }

    let quiesce_nic = |st: &mut NetCtrlState, pstate: PowerState| {
        if st.token.active == 0 {
            return;
        }
        if pstate != PowerState::Active {
            if st.mmio.is_valid() {
                let _ = st.mmio.read_u32(0x00);
            }
            if !st.tx_ring_virt.is_null() {
                // SAFETY: `tx_ring_virt` points to a 4096-byte DMA descriptor ring.
                unsafe { core::ptr::write_volatile(st.tx_ring_virt.cast::<u32>(), 0) };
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
        // SAFETY: Validated slot index within driver-owned `NET_SLOTS`.
        let st = unsafe { &mut (*slots_ptr)[idx] };
        quiesce_nic(st, state);
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast power state transition across all active NIC slots.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        quiesce_nic(&mut slots[i], state);
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

struct SyncNetOps(UnsafeCell<NetDeviceOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncNetOps {}

static NET_OPS: SyncNetOps = SyncNetOps(UnsafeCell::new(NetDeviceOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<NetDeviceOps>() as u32,
    mac_addr: [0x02, 0xAB, 0x90, 0x00, 0x00, 0x01],
    link_up: 1,
    is_wireless: 0,
    mtu: 1500,
    flags: 0x01,
    get_link_status: net_get_link_status,
    tx_packet: net_tx_packet,
    rx_packet: net_rx_packet,
    ctx: NET_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

fn bind_net_controller_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    subclass: u8,
    logical: DeviceClass,
) -> bool {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return false;
    }
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT)
    {
        return false;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, token.mmio_base));

    // SAFETY: Updating exclusive slot entry sequentially.
    let slots = unsafe { &mut *NET_SLOTS.0.get() };
    let st = &mut slots[slot_idx];
    if st.tx_ring_virt.is_null() {
        let mut tx_phys = 0u64;
        let tx_virt = KSVC.alloc_dma(4096, 4096, &mut tx_phys);
        st.tx_ring_virt = tx_virt;
        st.tx_ring_phys = tx_phys;
    }
    st.token = *token;
    st.mmio = mmio;
    st.is_wireless =
        (subclass == PciClass::NET_WIFI_SUB || logical == DeviceClass::NetworkWifi) as u8;
    let nonce_bytes = ieee_crc32(&token.nonce.to_le_bytes()).to_le_bytes();
    st.mac_addr = [0x02, 0xAB, nonce_bytes[0], nonce_bytes[1], nonce_bytes[2], nonce_bytes[3]];
    if mmio.is_valid() {
        if let Some(lo) = mmio.read_u32(0x5400) {
            if lo != 0 && lo != 0xFFFF_FFFF {
                st.mac_addr[0] = (lo & 0xFF) as u8;
                st.mac_addr[1] = ((lo >> 8) & 0xFF) as u8;
                st.mac_addr[2] = ((lo >> 16) & 0xFF) as u8;
                st.mac_addr[3] = ((lo >> 24) & 0xFF) as u8;
            }
        }
    }
    PRIMARY_SLOT.store(slot_idx as u32, Ordering::Release);
    // SAFETY: Written before `register_subsystem` / hot-plug updates `NET_OPS`.
    let ops = unsafe { &mut *NET_OPS.0.get() };
    ops.mac_addr = st.mac_addr;
    ops.is_wireless = st.is_wireless;
    if token.irq_vector != 0 {
        let _ = KSVC.register_irq(
            token,
            token.irq_vector,
            net_irq_handler,
            (st as *mut NetCtrlState).cast::<c_void>(),
        );
    }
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
        let is_net = node_matches_class(node, PciClass::NETWORK, PciClass::WILDCARD, PciClass::WILDCARD)
            || node.logical_class == DeviceClass::NetworkEth
            || node.logical_class == DeviceClass::NetworkWifi;
        if is_net {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_net_controller_slot(slot_idx, &node.cap, node.subclass, node.logical_class) {
                bound = bound.saturating_add(1);
            }
        }
        i += 1;
    }

    if bound > 0 && !NET_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: `NET_OPS` initialized above prior to registration.
        unsafe { (*NET_OPS.0.get()).set_power_hook(net_on_power_state_change) };
        let ops_ref: &'static NetDeviceOps = unsafe { &*NET_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::Network, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[net_eth_wifi.adm] Bound class 0x02 controller & registered NetDeviceOps.",
        );
    }
    bound
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_net_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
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
            let is_net = node_matches_class(node, PciClass::NETWORK, PciClass::WILDCARD, PciClass::WILDCARD)
                || node.logical_class == DeviceClass::NetworkEth
                || node.logical_class == DeviceClass::NetworkWifi;
            if is_net {
                let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                if bind_net_controller_slot(slot_idx, &node.cap, node.subclass, node.logical_class) {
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
        let logical = if req.hotplug.token.class == DeviceClass::NetworkWifi as u8 {
            DeviceClass::NetworkWifi
        } else {
            DeviceClass::NetworkEth
        };
        let subclass = if logical == DeviceClass::NetworkWifi {
            PciClass::NET_WIFI_SUB
        } else {
            PciClass::NET_ETHERNET_SUB
        };
        let ok = bind_net_controller_slot(slot_idx, &req.hotplug.token, subclass, logical);
        let rc = if ok {
            SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
            if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
                SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
            }
            if !NET_REGISTERED.swap(true, Ordering::AcqRel) {
                // SAFETY: `NET_OPS` initialized above prior to registration.
                unsafe { (*NET_OPS.0.get()).set_power_hook(net_on_power_state_change) };
                let ops_ref: &'static NetDeviceOps = unsafe { &*NET_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Network, ops_ref);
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
        let rc = net_on_power_state_change(
            NET_SLOTS.0.get().cast::<c_void>(),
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
