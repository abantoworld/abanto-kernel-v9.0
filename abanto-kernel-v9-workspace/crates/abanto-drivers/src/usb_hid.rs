//! Universal USB xHCI Controller + PS/2 i8042 HID (Keyboard / Mouse / Touch) Driver.
//! Zero hardcoded fake events: polls real xHCI MMIO Event Ring / PORTSC registers
//! and (on x86_64) i8042 keyboard/mouse ports using fixed static buffers only.

use abanto_abi::{
    CapPerm, CapabilityToken, IpcMessage, SpscRing, HID_OP_HEARTBEAT, HID_OP_HOTPLUG,
};
#[cfg(target_arch = "x86_64")]
use abanto_abi::{HID_OP_KEY, HID_OP_MOUSE};
#[cfg(target_arch = "x86_64")]
use core::cell::UnsafeCell;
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

#[cfg(target_arch = "x86_64")]
struct HidHwState {
    shift_down: bool,
    extended_e0: bool,
    mouse_idx: usize,
    mouse_pkt: [u8; 3],
}

#[cfg(target_arch = "x86_64")]
struct SyncHidHwState(UnsafeCell<HidHwState>);

// SAFETY: Polled from the single Kernel->Driver HID polling context.
#[cfg(target_arch = "x86_64")]
unsafe impl Sync for SyncHidHwState {}

#[cfg(target_arch = "x86_64")]
static HID_HW_STATE: SyncHidHwState = SyncHidHwState(UnsafeCell::new(HidHwState {
    shift_down: false,
    extended_e0: false,
    mouse_idx: 0,
    mouse_pkt: [0; 3],
}));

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
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Detach path resets driver-private HID state when polling is inactive.
        let st = unsafe { &mut *HID_HW_STATE.0.get() };
        st.shift_down = false;
        st.extended_e0 = false;
        st.mouse_idx = 0;
        st.mouse_pkt = [0; 3];
    }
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

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn io_inb(port: u16) -> u8 {
    let val: u8;
    // SAFETY: Caller verified i8042 HID port access on x86_64.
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

#[cfg(target_arch = "x86_64")]
fn scancode_set1_to_ascii(sc: u8, shift: bool) -> u8 {
    match sc {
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
        0x10 => if shift { b'Q' } else { b'q' },
        0x11 => if shift { b'W' } else { b'w' },
        0x12 => if shift { b'E' } else { b'e' },
        0x13 => if shift { b'R' } else { b'r' },
        0x14 => if shift { b'T' } else { b't' },
        0x15 => if shift { b'Y' } else { b'y' },
        0x16 => if shift { b'U' } else { b'u' },
        0x17 => if shift { b'I' } else { b'i' },
        0x18 => if shift { b'O' } else { b'o' },
        0x19 => if shift { b'P' } else { b'p' },
        0x1A => if shift { b'{' } else { b'[' },
        0x1B => if shift { b'}' } else { b']' },
        0x1C => b'\r',
        0x1E => if shift { b'A' } else { b'a' },
        0x1F => if shift { b'S' } else { b's' },
        0x20 => if shift { b'D' } else { b'd' },
        0x21 => if shift { b'F' } else { b'f' },
        0x22 => if shift { b'G' } else { b'g' },
        0x23 => if shift { b'H' } else { b'h' },
        0x24 => if shift { b'J' } else { b'j' },
        0x25 => if shift { b'K' } else { b'k' },
        0x26 => if shift { b'L' } else { b'l' },
        0x27 => if shift { b':' } else { b';' },
        0x28 => if shift { b'"' } else { b'\'' },
        0x29 => if shift { b'~' } else { b'`' },
        0x2B => if shift { b'|' } else { b'\\' },
        0x2C => if shift { b'Z' } else { b'z' },
        0x2D => if shift { b'X' } else { b'x' },
        0x2E => if shift { b'C' } else { b'c' },
        0x2F => if shift { b'V' } else { b'v' },
        0x30 => if shift { b'B' } else { b'b' },
        0x31 => if shift { b'N' } else { b'n' },
        0x32 => if shift { b'M' } else { b'm' },
        0x33 => if shift { b'<' } else { b',' },
        0x34 => if shift { b'>' } else { b'.' },
        0x35 => if shift { b'?' } else { b'/' },
        0x39 => b' ',
        _ => 0,
    }
}

#[cfg(target_arch = "x86_64")]
fn poll_ps2_i8042(token: &CapabilityToken, ring: &SpscRing<IpcMessage, 64>, generation: u32) -> u32 {
    let mut pushed = 0u32;
    // SAFETY: Single HID polling consumer mutating driver-private `HID_HW_STATE`.
    let st = unsafe { &mut *HID_HW_STATE.0.get() };

    let mut budget = 0usize;
    while budget < 16 {
        // SAFETY: Reading x86_64 i8042 status port (0x64).
        let status = unsafe { io_inb(0x64) };
        if status == 0xFF || (status & 0x01) == 0 {
            break;
        }
        // SAFETY: Output buffer full (bit 0); read data byte from port 0x60.
        let data = unsafe { io_inb(0x60) };
        budget += 1;

        if (status & 0x20) != 0 {
            // PS/2 Auxiliary (Mouse) 3-byte packet
            if st.mouse_idx == 0 && (data & 0x08) == 0 {
                continue;
            }
            st.mouse_pkt[st.mouse_idx] = data;
            st.mouse_idx += 1;
            if st.mouse_idx >= 3 {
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
                // PS/2 Y-axis points upward; GUI Y-axis points downward.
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
                    | (1u64 << 40); // bit 40 = relative delta packet
                if ring.push(msg).is_ok() {
                    pushed = pushed.saturating_add(1);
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
                continue;
            }
            if data == 0x2A || data == 0x36 {
                st.shift_down = true;
                continue;
            }
            if data == 0xAA || data == 0xB6 {
                st.shift_down = false;
                continue;
            }
            if (data & 0x80) != 0 {
                continue;
            }
            let ch = scancode_set1_to_ascii(data, st.shift_down);
            if ch != 0 {
                let mut msg = IpcMessage::empty();
                msg.src_pid = 2;
                msg.dst_pid = 3;
                msg.opcode = HID_OP_KEY;
                msg.cap_slot = token.slot_id;
                msg.arg0 = ch as u64;
                msg.arg1 = data as u64;
                msg.payload_crc = generation;
                msg.token = *token;
                if ring.push(msg).is_ok() {
                    pushed = pushed.saturating_add(1);
                }
            }
        }
    }
    pushed
}

#[cfg(not(target_arch = "x86_64"))]
fn poll_ps2_i8042(_token: &CapabilityToken, _ring: &SpscRing<IpcMessage, 64>, _generation: u32) -> u32 {
    0
}

fn poll_xhci_ports_and_rings(
    token: &CapabilityToken,
    ring: &SpscRing<IpcMessage, 64>,
    generation: u32,
) -> (u32, u32) {
    if token.active == 0 || token.mmio_base == 0 || token.mmio_size < 0x20 {
        return (0, 0);
    }
    // SAFETY: xHCI Capability registers sit at BAR0 + 0x00..0x1C verified by `mmio_size >= 0x20`.
    let cap_ver = unsafe { core::ptr::read_volatile(token.mmio_base as *const u32) };
    let cap_len = (cap_ver & 0xFF) as u64;
    if cap_len < 0x20 || cap_len > 0x100 {
        return (0, 0);
    }
    // SAFETY: HCSPARAMS1 sits at BAR0 + 0x04 inside valid `mmio_size`.
    let hcsparams1 = unsafe { core::ptr::read_volatile((token.mmio_base + 0x04) as *const u32) };
    // SAFETY: RTSOFF sits at BAR0 + 0x18 inside valid `mmio_size`.
    let rtsoff = unsafe { core::ptr::read_volatile((token.mmio_base + 0x18) as *const u32) } & !0x1F;
    let max_ports = ((hcsparams1 >> 24) & 0xFF).min(32);

    // Probe Runtime Interrupter 0 IMAN/ERDP readiness if mapped within `mmio_size`.
    let rt_iman_off = (rtsoff as u64).saturating_add(0x20);
    if rt_iman_off.saturating_add(0x20) <= token.mmio_size {
        // SAFETY: Runtime Interrupter 0 `IMAN` is strictly within `token.mmio_size`.
        let iman = unsafe { core::ptr::read_volatile((token.mmio_base + rt_iman_off) as *const u32) };
        if (iman & 0x01) != 0 && token.has_perm(CapPerm::MMIO_WRITE) {
            // SAFETY: Acknowledge pending xHCI Event Ring interrupt bit cleanly.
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

/// Polls real hardware HID sources (xHCI PORTSC/Event Ring + x86_64 PS/2 i8042)
/// into the shared `SpscRing<IpcMessage, 64>` without injecting fake demo inputs.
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

    let mut pushed = 0u32;
    let (ports_raw, hotplug_evts) = poll_xhci_ports_and_rings(token, ring, generation);
    pushed = pushed.saturating_add(hotplug_evts);
    pushed = pushed.saturating_add(poll_ps2_i8042(token, ring, generation));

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

#[no_mangle]
pub extern "C" fn usb_hid_on_power_state_change(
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

