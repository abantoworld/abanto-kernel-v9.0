#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal Network Interface Driver (`net_eth_wifi.adm`).
//! Dynamically discovers & binds PCI Class `0x02` controllers (Ethernet `0x00`, Wi-Fi `0x80`)
//! via `SavedHardwareProfile` and registers `NetDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, ieee_crc32, node_matches_class, AbiStatus, Adm8Header, CapPerm,
    CapabilityToken, DeviceClass, DeviceLifecycleState, DriverAbiOp, DriverAbiRequest, DriverHandle,
    KernelServiceVTable, KlogLevel, LiveDeviceRegistry, NetDeviceOps, PciClass, PowerState,
    SavedHardwareProfile, SubsystemKind, ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID,
    MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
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

const NET_DESC_COUNT: usize = 8;
const NET_BUF_SIZE: usize = 2048;
// Total DMA pool: 8*16B TX desc + 8*16B RX desc + 8*2048B TX bufs + 8*2048B RX bufs = ~33KB -> 36KB
const NET_DMA_SIZE: usize = 36864;
const OFF_TX_DESC: usize = 0x0000;
const OFF_RX_DESC: usize = 0x0100;
const OFF_TX_BUFS: usize = 0x0400;
const OFF_RX_BUFS: usize = 0x4400;

// Intel e1000/e1000e register offsets
const E1000_CTRL: u64 = 0x0000;
const E1000_STATUS: u64 = 0x0008;
const E1000_ICR: u64 = 0x00C0;
const E1000_RCTL: u64 = 0x0100;
const E1000_TCTL: u64 = 0x0400;
const E1000_RDBAL: u64 = 0x2800;
const E1000_RDBAH: u64 = 0x2804;
const E1000_RDLEN: u64 = 0x2808;
const E1000_RDH: u64 = 0x2810;
const E1000_RDT: u64 = 0x2818;
const E1000_TDBAL: u64 = 0x3800;
const E1000_TDBAH: u64 = 0x3804;
const E1000_TDLEN: u64 = 0x3808;
const E1000_TDH: u64 = 0x3810;
const E1000_TDT: u64 = 0x3818;
const E1000_RAL0: u64 = 0x5400;
const E1000_RAH0: u64 = 0x5404;

// VirtIO-Net MMIO/PCI modern register offsets (best-effort fallback detection)
const VIRTIO_NET_STATUS: u64 = 0x70;
const VIRTIO_NET_QUEUE_NOTIFY: u64 = 0x50;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct E1000TxDesc {
    addr: u64,
    length: u16,
    cso: u8,
    cmd: u8,
    status: u8,
    css: u8,
    special: u16,
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct E1000RxDesc {
    addr: u64,
    length: u16,
    checksum: u16,
    status: u8,
    errors: u8,
    special: u16,
}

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
    is_e1000: u8,
    is_virtio: u8,
    tx_tail: usize,
    rx_head: usize,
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
            is_e1000: 0,
            is_virtio: 0,
            tx_tail: 0,
            rx_head: 0,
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
                NET_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach tears down only this slot's DMA ring & NIC state.
            let slots = unsafe { &mut *NET_SLOTS.0.get() };
            let st = &mut slots[idx];
            if !st.tx_ring_virt.is_null() {
                let _ = KSVC.free_dma(st.tx_ring_virt, NET_DMA_SIZE);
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

#[inline]
fn refresh_net_mmio(st: &mut NetCtrlState) {
    if st.token.active != 0 && st.token.mmio_base != 0 {
        st.mmio = KSVC
            .map_mmio(&st.token)
            .unwrap_or_else(|| MmioRegion::from_token(&st.token, 0));
    }
}

fn net_irq_handler_impl(_irq_vector: u32, ctx: *mut c_void) -> i32 {
    if !ctx.is_null() {
        // SAFETY: `ctx` points to this slot's `NetCtrlState`.
        let st = unsafe { &mut *ctx.cast::<NetCtrlState>() };
        refresh_net_mmio(st);
        if st.mmio.is_valid() {
            let _ = st.mmio.read_u32(0x00);
        }
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn net_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    net_on_power_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn net_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    net_on_power_state_change_impl(ctx, driver_id, action, target_state)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn net_irq_handler(irq_vector: u32, ctx: *mut c_void) -> i32 {
    net_irq_handler_impl(irq_vector, ctx)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn net_irq_handler(irq_vector: u32, ctx: *mut c_void) -> i32 {
    net_irq_handler_impl(irq_vector, ctx)
}

fn net_get_link_status_impl(ctx: *mut c_void, out_up: *mut u32) -> i32 {
    if ctx.is_null() || out_up.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let Some(st) = active_net_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    refresh_net_mmio(st);
    let mut link = if st.token.active != 0 { 1u32 } else { 0u32 };
    if st.mmio.is_valid() {
        if st.is_e1000 != 0 {
            if let Some(status) = st.mmio.read_u32(E1000_STATUS) {
                if status != 0xFFFF_FFFF {
                    link = ((status & (1 << 1)) != 0) as u32; // LU bit
                }
            }
        } else if st.is_virtio != 0 {
            if let Some(status) = st.mmio.read_u32(VIRTIO_NET_STATUS) {
                if status != 0xFFFF_FFFF {
                    link = ((status & 0x04) != 0) as u32; // DRIVER_OK
                }
            }
        }
    }
    // SAFETY: Caller provides valid writable `out_up` pointer.
    unsafe { core::ptr::write_volatile(out_up, link) };
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn net_get_link_status(ctx: *mut c_void, out_up: *mut u32) -> i32 {
    net_get_link_status_impl(ctx, out_up)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn net_get_link_status(ctx: *mut c_void, out_up: *mut u32) -> i32 {
    net_get_link_status_impl(ctx, out_up)
}

fn net_tx_packet_impl(ctx: *mut c_void, pkt_ptr: *const u8, pkt_len: usize) -> i32 {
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
    refresh_net_mmio(st);
    if !st.tx_ring_virt.is_null() {
        let idx = st.tx_tail % NET_DESC_COUNT;
        let buf_off = OFF_TX_BUFS + idx * NET_BUF_SIZE;
        let buf_phys = st.tx_ring_phys + buf_off as u64;
        // SAFETY: `tx_ring_virt` holds `NET_DMA_SIZE` bytes allocated via `alloc_dma`.
        unsafe {
            core::ptr::copy_nonoverlapping(pkt_ptr, st.tx_ring_virt.add(buf_off), pkt_len);
            let desc = st.tx_ring_virt.add(OFF_TX_DESC + idx * 16).cast::<E1000TxDesc>();
            core::ptr::write_volatile(
                desc,
                E1000TxDesc {
                    addr: buf_phys,
                    length: pkt_len as u16,
                    cso: 0,
                    cmd: 0x0B, // EOP | IFCS | RS
                    status: 0,
                    css: 0,
                    special: 0,
                },
            );
        }
        core::sync::atomic::fence(Ordering::SeqCst);
        let next = (idx + 1) % NET_DESC_COUNT;
        st.tx_tail = next;
        if st.mmio.is_valid() {
            if st.is_e1000 != 0 {
                let _ = st.mmio.write_u32(E1000_TDT, next as u32);
            } else if st.is_virtio != 0 {
                let _ = st.mmio.write_u32(VIRTIO_NET_QUEUE_NOTIFY, 1); // TX virtqueue
            }
        }
    }
    st.tx_packets = st.tx_packets.saturating_add(1);
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn net_tx_packet(ctx: *mut c_void, pkt_ptr: *const u8, pkt_len: usize) -> i32 {
    net_tx_packet_impl(ctx, pkt_ptr, pkt_len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn net_tx_packet(ctx: *mut c_void, pkt_ptr: *const u8, pkt_len: usize) -> i32 {
    net_tx_packet_impl(ctx, pkt_ptr, pkt_len)
}

fn net_rx_packet_impl(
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
    refresh_net_mmio(st);
    let mut rx_len = 0usize;
    if st.is_e1000 != 0 && !st.tx_ring_virt.is_null() {
        let idx = st.rx_head % NET_DESC_COUNT;
        let desc_ptr = unsafe { st.tx_ring_virt.add(OFF_RX_DESC + idx * 16).cast::<E1000RxDesc>() };
        let desc = unsafe { core::ptr::read_volatile(desc_ptr) };
        if (desc.status & 0x01) != 0 {
            // DD bit set: packet received
            let plen = (desc.length as usize).min(max_len).min(NET_BUF_SIZE);
            let buf_off = OFF_RX_BUFS + idx * NET_BUF_SIZE;
            unsafe {
                core::ptr::copy_nonoverlapping(st.tx_ring_virt.add(buf_off), pkt_ptr, plen);
                core::ptr::write_volatile(
                    desc_ptr,
                    E1000RxDesc {
                        addr: st.tx_ring_phys + buf_off as u64,
                        length: 0,
                        checksum: 0,
                        status: 0,
                        errors: 0,
                        special: 0,
                    },
                );
            }
            core::sync::atomic::fence(Ordering::SeqCst);
            let _ = st.mmio.write_u32(E1000_RDT, idx as u32);
            st.rx_head = (idx + 1) % NET_DESC_COUNT;
            st.rx_packets = st.rx_packets.saturating_add(1);
            rx_len = plen;
        }
    } else if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    // SAFETY: Caller supplies valid `out_len` pointer.
    unsafe { core::ptr::write_volatile(out_len, rx_len) };
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn net_rx_packet(
    ctx: *mut c_void,
    pkt_ptr: *mut u8,
    max_len: usize,
    out_len: *mut usize,
) -> i32 {
    net_rx_packet_impl(ctx, pkt_ptr, max_len, out_len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn net_rx_packet(
    ctx: *mut c_void,
    pkt_ptr: *mut u8,
    max_len: usize,
    out_len: *mut usize,
) -> i32 {
    net_rx_packet_impl(ctx, pkt_ptr, max_len, out_len)
}

fn net_on_power_state_change_impl(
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
        .unwrap_or_else(|| MmioRegion::from_token(token, 0));

    // SAFETY: Updating exclusive slot entry sequentially.
    let slots = unsafe { &mut *NET_SLOTS.0.get() };
    let st = &mut slots[slot_idx];
    if st.tx_ring_virt.is_null() {
        let mut tx_phys = 0u64;
        let tx_virt = KSVC.alloc_dma(NET_DMA_SIZE, 4096, &mut tx_phys);
        st.tx_ring_virt = tx_virt;
        st.tx_ring_phys = if tx_phys != 0 { tx_phys } else { tx_virt as u64 };
        if !tx_virt.is_null() {
            unsafe { core::ptr::write_bytes(tx_virt, 0, NET_DMA_SIZE) };
        }
    }
    st.token = *token;
    st.mmio = mmio;
    st.tx_tail = 0;
    st.rx_head = 0;
    st.is_e1000 = 0;
    st.is_virtio = 0;
    st.is_wireless =
        (subclass == PciClass::NET_WIFI_SUB || logical == DeviceClass::NetworkWifi) as u8;
    let nonce_bytes = ieee_crc32(&token.nonce.to_le_bytes()).to_le_bytes();
    st.mac_addr = [0x02, 0xAB, nonce_bytes[0], nonce_bytes[1], nonce_bytes[2], nonce_bytes[3]];

    if mmio.is_valid() {
        let magic = mmio.read_u32(0x00).unwrap_or(0);
        if magic == 0x7472_6976 {
            // VirtIO-Net MMIO ("virt")
            st.is_virtio = 1;
            let _ = mmio.write_u32(VIRTIO_NET_STATUS, 0x01 | 0x02 | 0x04); // ACK | DRIVER | DRIVER_OK
        } else if token.mmio_size >= 0x5800 {
            let ral = mmio.read_u32(E1000_RAL0).unwrap_or(0);
            let rah = mmio.read_u32(E1000_RAH0).unwrap_or(0);
            if ral != 0 && ral != 0xFFFF_FFFF && rah != 0xFFFF_FFFF {
                st.mac_addr[0] = (ral & 0xFF) as u8;
                st.mac_addr[1] = ((ral >> 8) & 0xFF) as u8;
                st.mac_addr[2] = ((ral >> 16) & 0xFF) as u8;
                st.mac_addr[3] = ((ral >> 24) & 0xFF) as u8;
                st.mac_addr[4] = (rah & 0xFF) as u8;
                st.mac_addr[5] = ((rah >> 8) & 0xFF) as u8;
            }
            if !st.tx_ring_virt.is_null() {
                // Initialize RX descriptors with contiguous DMA buffers
                let mut r = 0usize;
                while r < NET_DESC_COUNT {
                    let buf_phys = st.tx_ring_phys + (OFF_RX_BUFS + r * NET_BUF_SIZE) as u64;
                    let desc_ptr = unsafe { st.tx_ring_virt.add(OFF_RX_DESC + r * 16).cast::<E1000RxDesc>() };
                    unsafe {
                        core::ptr::write_volatile(
                            desc_ptr,
                            E1000RxDesc {
                                addr: buf_phys,
                                length: 0,
                                checksum: 0,
                                status: 0,
                                errors: 0,
                                special: 0,
                            },
                        );
                    }
                    r += 1;
                }
                let _ = mmio.write_u32(E1000_CTRL, mmio.read_u32(E1000_CTRL).unwrap_or(0) | (1 << 6)); // SLU
                let _ = mmio.read_u32(E1000_ICR);
                let rd_phys = st.tx_ring_phys + OFF_RX_DESC as u64;
                let _ = mmio.write_u32(E1000_RDBAL, rd_phys as u32);
                let _ = mmio.write_u32(E1000_RDBAH, (rd_phys >> 32) as u32);
                let _ = mmio.write_u32(E1000_RDLEN, (NET_DESC_COUNT * 16) as u32);
                let _ = mmio.write_u32(E1000_RDH, 0);
                let _ = mmio.write_u32(E1000_RDT, (NET_DESC_COUNT - 1) as u32);
                let _ = mmio.write_u32(E1000_RCTL, (1 << 1) | (1 << 3) | (1 << 4) | (1 << 15) | (1 << 26)); // EN|UPE|MPE|BAM|SECRC

                let td_phys = st.tx_ring_phys + OFF_TX_DESC as u64;
                let _ = mmio.write_u32(E1000_TDBAL, td_phys as u32);
                let _ = mmio.write_u32(E1000_TDBAH, (td_phys >> 32) as u32);
                let _ = mmio.write_u32(E1000_TDLEN, (NET_DESC_COUNT * 16) as u32);
                let _ = mmio.write_u32(E1000_TDH, 0);
                let _ = mmio.write_u32(E1000_TDT, 0);
                let _ = mmio.write_u32(E1000_TCTL, (1 << 1) | (1 << 3) | (0x10 << 4) | (0x40 << 12)); // EN|PSP|CT|COLD
                st.is_e1000 = 1;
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
        if slot.class_code == PciClass::NETWORK
            && slot.bars[0].active != 0
            && slot.bars[0].is_io == 0
            && slot.bars[0].phys_addr != 0
        {
            let logical = if slot.subclass == PciClass::NET_WIFI_SUB {
                DeviceClass::NetworkWifi
            } else {
                DeviceClass::NetworkEth
            };
            let tok = CapabilityToken {
                slot_id: (idx as u32) + 1,
                generation: slot.slot_generation.max(gen),
                perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT | CapPerm::IRQ_WAIT,
                node_index: idx as u16,
                class: logical as u8,
                active: 1,
                mmio_base: slot.bars[0].phys_addr,
                mmio_size: slot.bars[0].size.max(0x1000),
                irq_vector: if slot.irq_line != 0 { slot.irq_line } else { slot.gsi },
                nonce: slot.nonce,
            };
            let slot_idx = (*bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_net_controller_slot(slot_idx, &tok, slot.subclass, logical) {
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

fn abanto_drv_net_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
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
            if extra > 0 && !NET_REGISTERED.swap(true, Ordering::AcqRel) {
                unsafe { (*NET_OPS.0.get()).set_power_hook(net_on_power_state_change) };
                let ops_ref: &'static NetDeviceOps = unsafe { &*NET_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Network, ops_ref);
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
            // SAFETY: Caller passes a valid sealed `SavedHardwareProfile`.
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drv_net_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_net_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_net_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_net_entry_impl(req_ptr)
}
