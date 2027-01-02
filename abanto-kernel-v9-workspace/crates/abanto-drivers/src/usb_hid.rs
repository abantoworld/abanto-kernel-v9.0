//! Universal USB xHCI Controller HID (Keyboard / Mouse / HotPlug) helper.
//! PS/2 i8042 input handling has been consolidated into the unified `driver/hybrid_input.adm`
//! module so zero duplicate input polling exists in `abanto-drivers`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    CapPerm, CapabilityToken, IpcMessage, SpscRing, HID_OP_HEARTBEAT, HID_OP_HOTPLUG,
};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HidInputEvent {
    pub device_kind: u8, // 1=keyboard, 2=mouse, 3=touch
    pub buttons: u8,
    pub keycode: u16,
    pub dx: i16,
    pub dy: i16,
    pub touch_x: u16,
    pub touch_y: u16,
}

static XHCI_PROBED: AtomicBool = AtomicBool::new(false);
static XHCI_LAST_PORTS: AtomicU32 = AtomicU32::new(0);
static HEARTBEAT_SENT: AtomicBool = AtomicBool::new(false);

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::IRQ_WAIT) || token.mmio_base == 0 {
        return -1;
    }
    0
}

pub fn reset_hotplug_state() {
    XHCI_PROBED.store(false, Ordering::Release);
    XHCI_LAST_PORTS.store(0, Ordering::Release);
    HEARTBEAT_SENT.store(false, Ordering::Release);
}

pub fn decode_boot_keyboard(report: &[u8; 8]) -> HidInputEvent {
    HidInputEvent {
        device_kind: 1,
        buttons: report[0],
        keycode: report[2] as u16,
        dx: 0,
        dy: 0,
        touch_x: 0,
        touch_y: 0,
    }
}


fn poll_xhci_ports_and_rings(
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    generation: u32,
) -> (u32, u32) {
    if token.active == 0 || token.mmio_base == 0 || token.mmio_size < 0x20 {
        return (0, 0);
    }
    let mmio = crate::KSVC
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

    // Probe Runtime Interrupter 0 IMAN/ERDP readiness if mapped within `mmio_size`.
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

/// Polls xHCI PORTSC/Event Ring status into the shared `SpscRing<IpcMessage, 64>`
/// without injecting fake demo inputs or duplicating PS/2 i8042 handling.
pub fn poll_into_ring(
    token: &CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> u32 {
    if ring_ptr.is_null() {
        return 0;
    }
    // SAFETY: Caller passes an initialized lock-free `SpscRing<IpcMessage, 64>`.
    let ring = unsafe { &*ring_ptr };

    let (ports_raw, pushed_hotplug) = poll_xhci_ports_and_rings(token, ring, generation);
    let mut pushed = pushed_hotplug;

    if !HEARTBEAT_SENT.swap(true, Ordering::AcqRel) {
        let mut msg = IpcMessage::empty();
        msg.src_pid = 2;
        msg.dst_pid = 3;
        msg.opcode = HID_OP_HEARTBEAT;
        msg.cap_slot = token.slot_id;
        msg.arg0 = token.mmio_base;
        msg.arg1 = ports_raw as u64;
        msg.payload_crc = generation;
        msg.token = *token;
        if ring.push(msg).is_ok() {
            pushed = pushed.saturating_add(1);
        }
    }
    pushed
}

fn usb_hid_on_power_state_change_impl(
    _ctx: *mut core::ffi::c_void,
    _driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    if target_state != abanto_abi::PowerState::Active as u32 {
        reset_hotplug_state();
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn usb_hid_on_power_state_change(
    ctx: *mut core::ffi::c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    usb_hid_on_power_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn usb_hid_on_power_state_change(
    ctx: *mut core::ffi::c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    usb_hid_on_power_state_change_impl(ctx, driver_id, action, target_state)
}

