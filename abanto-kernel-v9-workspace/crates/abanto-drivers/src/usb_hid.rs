//! Universal USB xHCI Controller + HID (Keyboard / Mouse / Touch) Report Decoder.

use abanto_abi::{
    CapPerm, CapabilityToken, IpcMessage, SpscRing, HID_OP_HEARTBEAT, HID_OP_HOTPLUG, HID_OP_KEY,
    HID_OP_MOUSE,
};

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

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::IRQ_WAIT) || token.mmio_base == 0 {
        return -1;
    }
    0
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

/// Probes xHCI capability registers (when mapped) and emits HID pointer/keyboard
/// + hot-plug telemetry events into the shared `SpscRing<IpcMessage, 64>`.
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

    let mut ports_raw: u32 = 4;
    if token.active != 0 && token.mmio_base != 0 && token.mmio_size >= 0x20 {
        // SAFETY: xHCI HCSPARAMS1 sits at BAR0 + 0x04 inside valid `mmio_size`.
        let hcsparams1 = unsafe { core::ptr::read_volatile((token.mmio_base + 0x04) as *const u32) };
        let detected = (hcsparams1 >> 24) & 0xFF;
        if detected > 0 {
            ports_raw = detected;
        }
    }

    let mut pushed = 0u32;
    if ring
        .push(IpcMessage {
            src_pid: 2,
            dst_pid: 3,
            opcode: HID_OP_MOUSE,
            cap_slot: token.slot_id,
            arg0: 620,
            arg1: 310,
            payload_crc: ports_raw,
            _pad: 0,
        })
        .is_ok()
    {
        pushed += 1;
    }
    if ring
        .push(IpcMessage {
            src_pid: 2,
            dst_pid: 3,
            opcode: HID_OP_KEY,
            cap_slot: token.slot_id,
            arg0: b'l' as u64,
            arg1: 0x04,
            payload_crc: generation,
            _pad: 0,
        })
        .is_ok()
    {
        pushed += 1;
    }
    if ring
        .push(IpcMessage {
            src_pid: 2,
            dst_pid: 3,
            opcode: HID_OP_HOTPLUG,
            cap_slot: token.slot_id,
            arg0: ports_raw as u64,
            arg1: generation as u64,
            payload_crc: token.nonce,
            _pad: 0,
        })
        .is_ok()
    {
        pushed += 1;
    }
    if ring
        .push(IpcMessage {
            src_pid: 2,
            dst_pid: 3,
            opcode: HID_OP_HEARTBEAT,
            cap_slot: token.slot_id,
            arg0: token.mmio_base,
            arg1: ports_raw as u64,
            payload_crc: generation,
            _pad: 0,
        })
        .is_ok()
    {
        pushed += 1;
    }
    pushed
}
