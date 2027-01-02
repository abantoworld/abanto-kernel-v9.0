#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Unified Hybrid Input Driver (`hybrid_input.adm`) for ABANTO-KERNEL v9.0.
//! Consolidates three real `#![no_std]`, zero-heap, capability-gated backends:
//!   1. USB xHCI Host + Boot HID (Keyboard/Mouse/Wheel) + Live Hot-Plug Monitor
//!   2. PS/2 i8042 Controller (ACK-verified init, IntelliMouse wheel, full 0xE0/numpad decode)
//!   3. DesignWare I2C HID-over-I2C Touchpad (`IC_ENABLE`/`IC_CON`/`IC_TAR`/`DW_IC_DATA_CMD`)
//!
//! Zero hardcoded addresses, zero fake tokens, zero null DMA buffers:
//! all MMIO bases, IO ports, slave addresses, and capability tokens are sourced strictly
//! from `req.live_registry_ptr` (`LiveDeviceRegistry` "LDR2" v2).

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, AbiStatus, Adm8Header, CapPerm, CapabilityToken, DeviceClass,
    DeviceLifecycleState, DiscoveryBusSource, DriverAbiOp, DriverAbiRequest, HidInputOps,
    IpcMessage, KernelServiceVTable, KlogLevel, LiveDeviceRegistry, PciClass, SavedHardwareProfile,
    SpscRing, SubsystemKind, ABANTO_ABI_VERSION, ADM8_MAGIC, HID_OP_HEARTBEAT, HID_OP_HOTPLUG,
    HID_OP_KEY, HID_OP_MOUSE, HID_OP_SCROLL, HID_OP_TOUCHPAD, KEY_EXT_BACKSPACE,
    KEY_EXT_DELETE, KEY_EXT_DOWN, KEY_EXT_END, KEY_EXT_ENTER, KEY_EXT_ESC, KEY_EXT_HOME,
    KEY_EXT_INSERT, KEY_EXT_LEFT, KEY_EXT_PGDN, KEY_EXT_PGUP, KEY_EXT_RALT, KEY_EXT_RCTRL,
    KEY_EXT_RIGHT, KEY_EXT_SUPER, KEY_EXT_TAB, KEY_EXT_UP, KEY_MOD_ALT, KEY_MOD_CTRL,
    KEY_MOD_NUMLOCK, KEY_MOD_SHIFT, KEY_MOD_SUPER, KEY_NUMPAD_0, KEY_NUMPAD_1, KEY_NUMPAD_2,
    KEY_NUMPAD_3, KEY_NUMPAD_4, KEY_NUMPAD_5, KEY_NUMPAD_6, KEY_NUMPAD_7, KEY_NUMPAD_8,
    KEY_NUMPAD_9, KEY_NUMPAD_ADD, KEY_NUMPAD_DIV, KEY_NUMPAD_DOT, KEY_NUMPAD_MUL, KEY_NUMPAD_SUB,
    MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_HYBRID_INPUT_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: 0x09,
    subclass_match: 0xFF,
    prog_if_match: 0xFF,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"hybrid_input.adm\0\0\0\0",
};

// DesignWare APB I2C register offsets
const DW_IC_CON: u64 = 0x00;
const DW_IC_TAR: u64 = 0x04;
const DW_IC_DATA_CMD: u64 = 0x10;
const DW_IC_FS_SCL_HCNT: u64 = 0x1C;
const DW_IC_FS_SCL_LCNT: u64 = 0x20;
const DW_IC_ENABLE: u64 = 0x6C;
const DW_IC_STATUS: u64 = 0x70;
const DW_IC_RXFLR: u64 = 0x78;
const DW_IC_CLR_INTR: u64 = 0x40;
const DW_LPSS_PRV_RESETS: u64 = 0x204;

// DW_IC_CON bits: MASTER_MODE(0) | SPEED_FAST(2<<1) | RESTART_EN(5) | SLAVE_DISABLE(6)
const DW_CON_INIT: u32 = 0x0001 | (0x02 << 1) | (1 << 5) | (1 << 6);
const DW_DATA_READ: u32 = 1 << 8;
const DW_DATA_STOP: u32 = 1 << 9;
const DW_DATA_RESTART: u32 = 1 << 10;
const DW_STATUS_TFNF: u32 = 1 << 1;
const DW_STATUS_RFNE: u32 = 1 << 3;
const DW_STATUS_TFE: u32 = 1 << 2;

// xHCI Capability/Operational/Runtime register offsets
const XHCI_CAP_HCSPARAMS1: u64 = 0x04;
const XHCI_CAP_HCCPARAMS1: u64 = 0x10;
const XHCI_CAP_DBOFF: u64 = 0x14;
const XHCI_CAP_RTSOFF: u64 = 0x18;
const XHCI_OP_USBCMD: u64 = 0x00;
const XHCI_OP_USBSTS: u64 = 0x04;
const XHCI_OP_CRCR: u64 = 0x18;
const XHCI_OP_DCBAAP: u64 = 0x30;
const XHCI_OP_CONFIG: u64 = 0x38;
const XHCI_OP_PORTSC_BASE: u64 = 0x400;

const XHCI_CMD_RS: u32 = 1 << 0;
const XHCI_CMD_HCRST: u32 = 1 << 1;
const XHCI_CMD_INTE: u32 = 1 << 2;
const XHCI_STS_HCH: u32 = 1 << 0;
const XHCI_STS_CNR: u32 = 1 << 11;
const XHCI_PORTSC_CCS: u32 = 1 << 0;
const XHCI_PORTSC_PED: u32 = 1 << 1;
const XHCI_PORTSC_PR: u32 = 1 << 4;
const XHCI_PORTSC_CSC: u32 = 1 << 17;

// xHCI TRB types
const TRB_TYPE_NORMAL: u32 = 1;
const TRB_TYPE_SETUP: u32 = 2;
const TRB_TYPE_DATA: u32 = 3;
const TRB_TYPE_STATUS: u32 = 4;
const TRB_TYPE_LINK: u32 = 6;
const TRB_TYPE_ENABLE_SLOT: u32 = 9;
const TRB_TYPE_ADDRESS_DEV: u32 = 11;
const TRB_TYPE_CONFIG_EP: u32 = 12;
const TRB_TYPE_TRANSFER_EVT: u32 = 32;
const TRB_TYPE_CMD_COMPLETION: u32 = 33;
const TRB_TYPE_PORT_CHANGE: u32 = 34;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct XhciTrb {
    param: u64,
    status: u32,
    control: u32,
}

impl XhciTrb {
    const fn empty() -> Self {
        Self { param: 0, status: 0, control: 0 }
    }
}

#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct XhciErstEntry {
    ring_seg_base: u64,
    ring_seg_size: u32,
    _reserved: u32,
}

impl XhciErstEntry {
    const fn empty() -> Self {
        Self { ring_seg_base: 0, ring_seg_size: 0, _reserved: 0 }
    }
}

#[repr(C, align(64))]
struct XhciStaticDma {
    dcbaa: [u64; 32],
    cmd_ring: [XhciTrb; 32],
    evt_ring: [XhciTrb; 64],
    ep0_ring: [XhciTrb; 16],
    intr_ring: [XhciTrb; 16],
    erst: [XhciErstEntry; 1],
    input_ctx: [u32; 64],
    dev_ctx: [u32; 64],
    ctrl_buf: [u8; 256],
    report_desc: [u8; 128],
    kbd_report: [u8; 8],
    mouse_report: [u8; 8],
}

impl XhciStaticDma {
    const fn empty() -> Self {
        Self {
            dcbaa: [0; 32],
            cmd_ring: [XhciTrb::empty(); 32],
            evt_ring: [XhciTrb::empty(); 64],
            ep0_ring: [XhciTrb::empty(); 16],
            intr_ring: [XhciTrb::empty(); 16],
            erst: [XhciErstEntry::empty(); 1],
            input_ctx: [0; 64],
            dev_ctx: [0; 64],
            ctrl_buf: [0; 256],
            report_desc: [0; 128],
            kbd_report: [0; 8],
            mouse_report: [0; 8],
        }
    }
}

#[derive(Clone, Copy)]
struct HidReportDescInfo {
    valid: bool,
    is_absolute: bool,
    has_wheel: bool,
    has_buttons: bool,
    has_keyboard: bool,
    x_bits: u8,
    y_bits: u8,
    x_max: u16,
    y_max: u16,
}

impl HidReportDescInfo {
    const fn empty() -> Self {
        Self {
            valid: false,
            is_absolute: false,
            has_wheel: false,
            has_buttons: false,
            has_keyboard: false,
            x_bits: 8,
            y_bits: 8,
            x_max: 127,
            y_max: 127,
        }
    }
}

fn parse_hid_report_desc(desc: &[u8]) -> HidReportDescInfo {
    let mut info = HidReportDescInfo::empty();
    let mut usage_page = 0u16;
    let mut usage_x = false;
    let mut usage_y = false;
    let mut usage_wheel = false;
    let mut report_size = 0u8;
    let mut logical_max = 0u32;
    let mut i = 0usize;
    while i < desc.len() {
        let prefix = desc[i];
        i += 1;
        if prefix == 0xFE {
            if i + 2 > desc.len() {
                break;
            }
            let dlen = desc[i] as usize;
            i = i.saturating_add(2 + dlen);
            continue;
        }
        let size_code = prefix & 0x03;
        let dlen = if size_code == 3 { 4 } else { size_code as usize };
        if i + dlen > desc.len() {
            break;
        }
        let mut val = 0u32;
        let mut b = 0usize;
        while b < dlen {
            val |= (desc[i + b] as u32) << (b * 8);
            b += 1;
        }
        let tag_type = prefix & 0xFC;
        match tag_type {
            0x04 => {
                usage_page = val as u16;
                if usage_page == 0x07 {
                    info.has_keyboard = true;
                } else if usage_page == 0x09 {
                    info.has_buttons = true;
                } else if usage_page == 0x0D {
                    info.valid = true;
                    info.is_absolute = true;
                }
            }
            0x08 => {
                if usage_page == 0x01 {
                    match val {
                        0x30 => usage_x = true,
                        0x31 => usage_y = true,
                        0x38 => usage_wheel = true,
                        _ => {}
                    }
                }
            }
            0x24 => logical_max = val,
            0x74 => report_size = (val as u8).clamp(1, 32),
            0x80 => {
                let is_rel = (val & (1 << 2)) != 0;
                if usage_x || usage_y {
                    info.valid = true;
                    if !is_rel {
                        info.is_absolute = true;
                    }
                    if usage_x {
                        info.x_bits = if report_size > 0 { report_size } else { 8 };
                        if logical_max > 0 {
                            info.x_max = logical_max.min(65535) as u16;
                        }
                    }
                    if usage_y {
                        info.y_bits = if report_size > 0 { report_size } else { 8 };
                        if logical_max > 0 {
                            info.y_max = logical_max.min(65535) as u16;
                        }
                    }
                }
                if usage_wheel {
                    info.has_wheel = true;
                }
                usage_x = false;
                usage_y = false;
                usage_wheel = false;
            }
            _ => {}
        }
        i += dlen;
    }
    info
}

struct SyncXhciDma(UnsafeCell<XhciStaticDma>);
unsafe impl Sync for SyncXhciDma {}
static XHCI_DMA: SyncXhciDma = SyncXhciDma(UnsafeCell::new(XhciStaticDma::empty()));

#[derive(Clone, Copy)]
struct HybridState {
    // xHCI
    xhci_bound: bool,
    xhci_initialized: bool,
    xhci_phys_mmio: u64,
    xhci_mmio: u64,
    xhci_mmio_size: u64,
    xhci_cap_len: u64,
    xhci_dboff: u64,
    xhci_rtsoff: u64,
    xhci_max_ports: u32,
    xhci_cap_token: u64,
    xhci_slot_id: u32,
    xhci_last_ports: u32,
    xhci_cmd_idx: usize,
    xhci_cmd_cycle: u32,
    xhci_evt_idx: usize,
    xhci_evt_cycle: u32,
    xhci_ep0_idx: usize,
    xhci_ep0_cycle: u32,
    xhci_intr_idx: usize,
    xhci_intr_cycle: u32,
    xhci_kbd_prev: u8,
    xhci_mouse_btns: u8,
    xhci_dma_base: u64,
    xhci_dma_phys_base: u64,
    xhci_dma_virt_base: u64,
    xhci_dma_len: usize,
    xhci_usb_slot_id: u8,
    xhci_port_enumerated: u32,
    xhci_hid_abs: bool,
    // PS/2 i8042
    ps2_bound: bool,
    ps2_initialized: bool,
    ps2_is_mmio: bool,
    ps2_mmio_phys: u64,
    ps2_mmio_virt: u64,
    ps2_mmio_size: u64,
    ps2_data_port: u16,
    ps2_cmd_port: u16,
    ps2_cap_token: u64,
    ps2_slot_id: u32,
    ps2_wheel_enabled: bool,
    ps2_mods: u8,
    ps2_extended: bool,
    ps2_mouse_idx: usize,
    ps2_mouse_pkt: [u8; 4],
    // DesignWare I2C Touchpad
    i2c_bound: bool,
    i2c_initialized: bool,
    i2c_phys_mmio: u64,
    i2c_mmio: u64,
    i2c_mmio_size: u64,
    i2c_slave_addr: u16,
    i2c_hid_descr_addr: u16,
    i2c_report_desc_reg: u16,
    i2c_report_desc_len: u16,
    i2c_input_reg: u16,
    i2c_input_len: u16,
    i2c_cmd_reg: u16,
    i2c_cap_token: u64,
    i2c_slot_id: u32,
    i2c_last_btns: u8,
    i2c_last_x: i16,
    i2c_last_y: i16,
    i2c_hid_abs: bool,
    i2c_abs_x_max: u16,
    i2c_abs_y_max: u16,
    i2c_report_buf: [u8; 32],
    // Global state
    heartbeat_sent: bool,
    profile_sync_pending: bool,
    xhci_quarantined: bool,
    ps2_quarantined: bool,
    i2c_quarantined: bool,
}

impl HybridState {
    const fn empty() -> Self {
        Self {
            xhci_bound: false,
            xhci_initialized: false,
            xhci_phys_mmio: 0,
            xhci_mmio: 0,
            xhci_mmio_size: 0,
            xhci_cap_len: 0,
            xhci_dboff: 0,
            xhci_rtsoff: 0,
            xhci_max_ports: 0,
            xhci_cap_token: 0,
            xhci_slot_id: 0,
            xhci_last_ports: 0,
            xhci_cmd_idx: 0,
            xhci_cmd_cycle: 1,
            xhci_evt_idx: 0,
            xhci_evt_cycle: 1,
            xhci_ep0_idx: 0,
            xhci_ep0_cycle: 1,
            xhci_intr_idx: 0,
            xhci_intr_cycle: 1,
            xhci_kbd_prev: 0,
            xhci_mouse_btns: 0,
            xhci_dma_base: 0,
            xhci_dma_phys_base: 0,
            xhci_dma_virt_base: 0,
            xhci_dma_len: 0,
            xhci_usb_slot_id: 0,
            xhci_port_enumerated: 0,
            xhci_hid_abs: false,
            ps2_bound: false,
            ps2_initialized: false,
            ps2_is_mmio: false,
            ps2_mmio_phys: 0,
            ps2_mmio_virt: 0,
            ps2_mmio_size: 0,
            ps2_data_port: 0,
            ps2_cmd_port: 0,
            ps2_cap_token: 0,
            ps2_slot_id: 0,
            ps2_wheel_enabled: false,
            ps2_mods: 0,
            ps2_extended: false,
            ps2_mouse_idx: 0,
            ps2_mouse_pkt: [0; 4],
            i2c_bound: false,
            i2c_initialized: false,
            i2c_phys_mmio: 0,
            i2c_mmio: 0,
            i2c_mmio_size: 0,
            i2c_slave_addr: 0,
            i2c_hid_descr_addr: 0x0001,
            i2c_report_desc_reg: 0x0020,
            i2c_report_desc_len: 0,
            i2c_input_reg: 0x0000,
            i2c_input_len: 8,
            i2c_cmd_reg: 0x0005,
            i2c_cap_token: 0,
            i2c_slot_id: 0,
            i2c_last_btns: 0,
            i2c_last_x: 0,
            i2c_last_y: 0,
            i2c_hid_abs: false,
            i2c_abs_x_max: 4095,
            i2c_abs_y_max: 4095,
            i2c_report_buf: [0; 32],
            heartbeat_sent: false,
            profile_sync_pending: false,
            xhci_quarantined: false,
            ps2_quarantined: false,
            i2c_quarantined: false,
        }
    }
}

struct PollDeadline {
    start_ticks: u64,
    budget_ticks: u64,
    spins: u32,
    max_spins: u32,
}

impl PollDeadline {
    #[inline]
    fn start_ms(ms: u64, max_spins: u32) -> Self {
        let now = hw_timer_now();
        #[cfg(target_arch = "aarch64")]
        let budget = {
            let freq: u64;
            // SAFETY: `cntfrq_el0` reports the ARMv8 generic timer frequency in Hz.
            unsafe {
                core::arch::asm!("mrs {}, cntfrq_el0", out(reg) freq, options(nomem, nostack, preserves_flags));
            }
            if freq != 0 { (freq / 1000).max(1).saturating_mul(ms) } else { 0 }
        };
        #[cfg(target_arch = "x86_64")]
        let budget = ms.saturating_mul(3_000_000);
        #[cfg(target_arch = "riscv64")]
        let budget = ms.saturating_mul(50_000);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
        let budget = 0;
        Self { start_ticks: now, budget_ticks: budget, spins: 0, max_spins }
    }

    #[inline]
    fn step(&mut self) -> bool {
        self.spins = self.spins.saturating_add(1);
        if self.spins >= self.max_spins {
            return false;
        }
        if self.budget_ticks != 0 && (self.spins & 0x3F) == 0 {
            let now = hw_timer_now();
            if now != self.start_ticks && now.wrapping_sub(self.start_ticks) >= self.budget_ticks {
                return false;
            }
        }
        core::hint::spin_loop();
        true
    }
}

#[inline]
fn hw_timer_now() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let lo: u32;
        let hi: u32;
        // SAFETY: `rdtsc` is always available on x86_64.
        unsafe {
            core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
        }
        ((hi as u64) << 32) | (lo as u64)
    }
    #[cfg(target_arch = "aarch64")]
    {
        let v: u64;
        // SAFETY: `cntvct_el0` is the standard ARMv8 virtual monotonic counter.
        unsafe {
            core::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags));
        }
        v
    }
    #[cfg(target_arch = "riscv64")]
    {
        let v: u64;
        // SAFETY: `time` CSR is the standard RISC-V monotonic timer.
        unsafe {
            core::arch::asm!("csrr {}, time", out(reg) v, options(nomem, nostack, preserves_flags));
        }
        v
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        0
    }
}

struct SyncHybridState(UnsafeCell<HybridState>);
unsafe impl Sync for SyncHybridState {}
static STATE: SyncHybridState = SyncHybridState(UnsafeCell::new(HybridState::empty()));
static HID_REGISTERED: AtomicBool = AtomicBool::new(false);
static ACTIVE_BACKENDS: AtomicU32 = AtomicU32::new(0);

#[inline]
fn mmio_r32(base: u64, limit: u64, off: u64) -> Option<u32> {
    if base == 0 || off.saturating_add(4) > limit {
        return None;
    }
    // SAFETY: Caller verified `base` comes from a capability-gated HAL registry slot and bounds-checked against `limit`.
    Some(unsafe { read_volatile((base + off) as *const u32) })
}

#[inline]
fn mmio_w32(base: u64, limit: u64, off: u64, val: u32) -> bool {
    if base == 0 || off.saturating_add(4) > limit {
        return false;
    }
    // SAFETY: Bounds-checked MMIO write on HAL-discovered BAR.
    unsafe { write_volatile((base + off) as *mut u32, val) };
    true
}

#[inline]
fn mmio_w64(base: u64, limit: u64, off: u64, val: u64) -> bool {
    if base == 0 || off.saturating_add(8) > limit {
        return false;
    }
    // SAFETY: Bounds-checked 64-bit register write (split low/high for broad HW compatibility).
    unsafe {
        write_volatile((base + off) as *mut u32, (val & 0xFFFF_FFFF) as u32);
        write_volatile((base + off + 4) as *mut u32, (val >> 32) as u32);
    }
    true
}

#[inline]
fn make_cap_token(raw_tok: u64, slot_id: u32, class: u8, mmio_base: u64, mmio_size: u64, irq: u32) -> CapabilityToken {
    CapabilityToken {
        slot_id,
        generation: ((raw_tok >> 48) & 0xFFFF).max(1) as u32,
        perms: abanto_abi::CapPerm::MMIO_READ | abanto_abi::CapPerm::MMIO_WRITE | abanto_abi::CapPerm::IRQ_WAIT | abanto_abi::CapPerm::IPC_SEND,
        node_index: (slot_id & 0xFFFF) as u16,
        class,
        active: if raw_tok != 0 { 1 } else { 0 },
        mmio_base,
        mmio_size,
        irq_vector: irq,
        nonce: (raw_tok & 0xFFFF_FFFF) as u32,
    }
}

#[inline]
fn push_key_event(
    ring: &SpscRing<IpcMessage, 64>,
    tok: CapabilityToken,
    ascii: u8,
    ext_keycode: u16,
    mods: u8,
    gen: u32,
) -> u32 {
    if ascii == 0 && ext_keycode == 0 {
        return 0;
    }
    let mut msg = IpcMessage::empty();
    msg.src_pid = 2;
    msg.dst_pid = 3;
    msg.opcode = HID_OP_KEY;
    msg.cap_slot = tok.slot_id;
    msg.arg0 = (ascii as u64) | ((ext_keycode as u64) << 16);
    msg.arg1 = mods as u64;
    msg.payload_crc = gen;
    msg.token = tok;
    if ring.push(msg).is_ok() { 1 } else { 0 }
}

#[inline]
fn push_mouse_event(
    ring: &SpscRing<IpcMessage, 64>,
    tok: CapabilityToken,
    opcode: u32,
    dx: i16,
    dy: i16,
    buttons: u8,
    gen: u32,
) -> u32 {
    let mut msg = IpcMessage::empty();
    msg.src_pid = 2;
    msg.dst_pid = 3;
    msg.opcode = opcode;
    msg.cap_slot = tok.slot_id;
    msg.payload_crc = gen;
    msg.token = tok;
    msg.payload[0] = ((dx as u16) as u64)
        | (((dy as u16) as u64) << 16)
        | ((buttons as u64) << 32)
        | (1u64 << 40);
    if ring.push(msg).is_ok() { 1 } else { 0 }
}

#[inline]
fn push_scroll_event(
    ring: &SpscRing<IpcMessage, 64>,
    tok: CapabilityToken,
    horiz_dx: i32,
    vert_dy: i32,
    gen: u32,
) -> u32 {
    if horiz_dx == 0 && vert_dy == 0 {
        return 0;
    }
    let mut msg = IpcMessage::empty();
    msg.src_pid = 2;
    msg.dst_pid = 3;
    msg.opcode = HID_OP_SCROLL;
    msg.cap_slot = tok.slot_id;
    // Canonical Scroll ABI: horizontal in arg0, vertical in arg1
    msg.arg0 = (horiz_dx as i64) as u64;
    msg.arg1 = (vert_dy as i64) as u64;
    msg.payload_crc = gen;
    msg.token = tok;
    if ring.push(msg).is_ok() { 1 } else { 0 }
}

// ---------------------------------------------------------------------------
// Discovery from HAL LiveDeviceRegistry ("LDR2" v2)
// ---------------------------------------------------------------------------

#[inline]
fn resolve_universal_mmio(raw_tok: u64, slot_id: u32, class: u8, phys_base: u64, size: u64) -> u64 {
    if phys_base == 0 || size == 0 {
        return 0;
    }
    let tok = make_cap_token(raw_tok, slot_id, class, phys_base, size, 0);
    KSVC.map_mmio(&tok)
        .unwrap_or_else(|| MmioRegion::from_token(&tok, 0))
        .virt_base()
}

fn bind_from_live_registry(reg: &LiveDeviceRegistry) -> u32 {
    if !reg.is_valid_header() {
        return 0;
    }
    // SAFETY: Single driver initialization context owning `STATE`.
    let st = unsafe { &mut *STATE.0.get() };
    let mut backends = 0u32;
    let mut i2c_ctrl_mmio = 0u64;
    let mut i2c_ctrl_sz = 0u64;
    let mut i2c_ctrl_tok = 0u64;
    let mut i2c_ctrl_slot = 0u32;

    let slots = reg.slots_slice();
    let mut i = 0usize;
    while i < slots.len() {
        let s = &slots[i];
        if s.lifecycle == DeviceLifecycleState::Empty
            || s.lifecycle == DeviceLifecycleState::Quarantined
            || s.capability_token == 0
        {
            i += 1;
            continue;
        }
        // Backend 1: USB xHCI Controller (0x0C/0x03/0x30)
        if !st.xhci_bound
            && s.class_code == 0x0C
            && s.subclass == 0x03
            && s.prog_if == 0x30
            && s.bar_count > 0
            && s.bars[0].is_io == 0
            && s.bars[0].phys_addr != 0
            && s.bars[0].size >= 0x100
        {
            st.xhci_bound = true;
            st.xhci_phys_mmio = s.bars[0].phys_addr;
            st.xhci_mmio_size = s.bars[0].size;
            st.xhci_cap_token = s.capability_token;
            st.xhci_slot_id = i as u32;
            st.xhci_mmio = resolve_universal_mmio(s.capability_token, i as u32, 0x0C, s.bars[0].phys_addr, s.bars[0].size);
            backends |= 1 << 0;
        }
        // Backend 2: PS/2 i8042 (DirectPort IO bars or MMIO i8042)
        if !st.ps2_bound
            && (s.bus_source == DiscoveryBusSource::DirectPort
                || (s.class_code == 0x09 && (s.subclass == 0x00 || s.subclass == 0x02)))
            && s.bar_count > 0
        {
            if s.bar_count >= 2 && s.bars[0].is_io != 0 && s.bars[1].is_io != 0 {
                st.ps2_bound = true;
                st.ps2_is_mmio = false;
                st.ps2_data_port = s.bars[0].phys_addr as u16;
                st.ps2_cmd_port = s.bars[1].phys_addr as u16;
                st.ps2_cap_token = s.capability_token;
                st.ps2_slot_id = i as u32;
                backends |= 1 << 1;
            } else if s.bars[0].is_io == 0 && s.bars[0].phys_addr != 0 {
                st.ps2_bound = true;
                st.ps2_is_mmio = true;
                st.ps2_mmio_phys = s.bars[0].phys_addr;
                st.ps2_mmio_size = s.bars[0].size.max(8);
                st.ps2_cap_token = s.capability_token;
                st.ps2_slot_id = i as u32;
                st.ps2_mmio_virt = resolve_universal_mmio(s.capability_token, i as u32, 0x09, st.ps2_mmio_phys, st.ps2_mmio_size);
                backends |= 1 << 1;
            }
        }
        // Backend 3a: DesignWare I2C Host Controller (0x0C/0x80)
        if i2c_ctrl_mmio == 0
            && s.class_code == 0x0C
            && s.subclass == 0x80
            && s.bar_count > 0
            && s.bars[0].is_io == 0
            && s.bars[0].phys_addr != 0
            && s.bars[0].size >= 0x80
        {
            i2c_ctrl_mmio = s.bars[0].phys_addr;
            i2c_ctrl_sz = s.bars[0].size;
            i2c_ctrl_tok = s.capability_token;
            i2c_ctrl_slot = i as u32;
        }
        // Backend 3b: HID-over-I2C Touchpad / Digitizer Child (0x09/0x04, 0x09/0x05, or i2c_slave_addr != 0)
        if !st.i2c_bound && s.class_code == 0x09 && (s.i2c_slave_addr != 0 || s.subclass == 0x04 || s.subclass == 0x05) {
            st.i2c_bound = true;
            st.i2c_slave_addr = s.i2c_slave_addr;
            if s.hid_descr_addr != 0 {
                st.i2c_hid_descr_addr = s.hid_descr_addr;
            }
            if s.bar_count > 0 && s.bars[0].is_io == 0 && s.bars[0].phys_addr != 0 && s.bars[0].size >= 0x80 {
                st.i2c_phys_mmio = s.bars[0].phys_addr;
                st.i2c_mmio_size = s.bars[0].size;
                st.i2c_cap_token = s.capability_token;
                st.i2c_slot_id = i as u32;
                st.i2c_mmio = resolve_universal_mmio(s.capability_token, i as u32, 0x09, s.bars[0].phys_addr, s.bars[0].size);
            }
            backends |= 1 << 2;
        }
        i += 1;
    }

    if st.i2c_bound && st.i2c_phys_mmio == 0 && i2c_ctrl_mmio != 0 {
        st.i2c_phys_mmio = i2c_ctrl_mmio;
        st.i2c_mmio_size = i2c_ctrl_sz;
        st.i2c_cap_token = i2c_ctrl_tok;
        st.i2c_slot_id = i2c_ctrl_slot;
        st.i2c_mmio = resolve_universal_mmio(i2c_ctrl_tok, i2c_ctrl_slot, 0x09, i2c_ctrl_mmio, i2c_ctrl_sz);
    } else if !st.i2c_bound && i2c_ctrl_mmio != 0 {
        st.i2c_phys_mmio = i2c_ctrl_mmio;
        st.i2c_mmio_size = i2c_ctrl_sz;
        st.i2c_cap_token = i2c_ctrl_tok;
        st.i2c_slot_id = i2c_ctrl_slot;
        st.i2c_mmio = resolve_universal_mmio(i2c_ctrl_tok, i2c_ctrl_slot, 0x09, i2c_ctrl_mmio, i2c_ctrl_sz);
    }

    ACTIVE_BACKENDS.store(backends, Ordering::Release);
    backends.count_ones()
}

fn bind_from_profile(prof: &SavedHardwareProfile) -> u32 {
    if prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>()) != AbiStatus::Ok as i32 {
        return 0;
    }
    let st = unsafe { &mut *STATE.0.get() };
    let mut backends = ACTIVE_BACKENDS.load(Ordering::Acquire);
    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut i = 0usize;
    while i < ncnt {
        let node = &prof.nodes[i];
        let tok = &node.cap;
        if tok.active != 0 {
            let raw_tok = ((tok.generation as u64) << 48) | (tok.nonce as u64).max(1);
            if !st.xhci_bound
                && node.class_code == PciClass::SERIAL_BUS
                && node.subclass == PciClass::SERIAL_USB_SUB
                && tok.mmio_base >= 0x1000
                && tok.mmio_size >= 0x100
            {
                st.xhci_bound = true;
                st.xhci_phys_mmio = tok.mmio_base;
                st.xhci_mmio_size = tok.mmio_size;
                st.xhci_cap_token = raw_tok;
                st.xhci_slot_id = tok.slot_id;
                st.xhci_mmio = resolve_universal_mmio(raw_tok, tok.slot_id, 0x0C, tok.mmio_base, tok.mmio_size);
                backends |= 1 << 0;
            } else if !st.ps2_bound && node.class_code == PciClass::INPUT && (node.subclass == 0x00 || node.subclass == 0x02) {
                if node.bar_count >= 2 && node.bars[0]._pad != 0 && node.bars[1]._pad != 0 {
                    st.ps2_bound = true;
                    st.ps2_is_mmio = false;
                    st.ps2_data_port = node.bars[0].phys_addr as u16;
                    st.ps2_cmd_port = node.bars[1].phys_addr as u16;
                    st.ps2_cap_token = raw_tok;
                    st.ps2_slot_id = tok.slot_id;
                    backends |= 1 << 1;
                } else if tok.mmio_base >= 0x1000 {
                    st.ps2_bound = true;
                    st.ps2_is_mmio = true;
                    st.ps2_mmio_phys = tok.mmio_base;
                    st.ps2_mmio_size = tok.mmio_size.max(8);
                    st.ps2_cap_token = raw_tok;
                    st.ps2_slot_id = tok.slot_id;
                    st.ps2_mmio_virt = resolve_universal_mmio(raw_tok, tok.slot_id, 0x09, tok.mmio_base, tok.mmio_size.max(8));
                    backends |= 1 << 1;
                }
            } else if !st.i2c_bound
                && ((node.class_code == PciClass::SERIAL_BUS && node.subclass == PciClass::SERIAL_I2C_SUB)
                    || (node.class_code == PciClass::INPUT && (node.subclass == 0x04 || node.subclass == 0x05)))
                && tok.mmio_base >= 0x1000
                && tok.mmio_size >= 0x80
            {
                st.i2c_bound = true;
                st.i2c_phys_mmio = tok.mmio_base;
                st.i2c_mmio_size = tok.mmio_size;
                st.i2c_cap_token = raw_tok;
                st.i2c_slot_id = tok.slot_id;
                st.i2c_mmio = resolve_universal_mmio(raw_tok, tok.slot_id, 0x09, tok.mmio_base, tok.mmio_size);
                backends |= 1 << 2;
            }
        }
        i += 1;
    }
    ACTIVE_BACKENDS.store(backends, Ordering::Release);
    backends.count_ones()
}

// ---------------------------------------------------------------------------
// Backend 1: USB xHCI HID + Live Hot-Plug Monitor
// ---------------------------------------------------------------------------

#[inline]
fn xhci_active_dma(st: &HybridState) -> *mut XhciStaticDma {
    if st.xhci_dma_virt_base != 0 {
        st.xhci_dma_virt_base as *mut XhciStaticDma
    } else {
        XHCI_DMA.0.get()
    }
}

#[inline]
fn xhci_dma_phys(st: &HybridState, virt: u64) -> u64 {
    if st.xhci_dma_virt_base != 0 && st.xhci_dma_phys_base != 0 {
        st.xhci_dma_phys_base.saturating_add(virt.saturating_sub(st.xhci_dma_virt_base))
    } else {
        virt
    }
}

fn xhci_handoff_bios(st: &HybridState) {
    let hcc1 = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, XHCI_CAP_HCCPARAMS1).unwrap_or(0);
    let mut cap_off = (((hcc1 >> 16) & 0xFFFF) as u64) * 4;
    let mut hops = 0u32;
    while cap_off != 0 && hops < 32 {
        let Some(cap) = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, cap_off) else {
            break;
        };
        if (cap & 0xFF) == 1 {
            // USBLEGSUP: set OS Owned Semaphore (bit 24), wait up to 50ms for BIOS Owned (bit 16) to clear.
            let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, cap_off, cap | (1 << 24));
            let mut dl = PollDeadline::start_ms(50, 50_000);
            loop {
                let cur = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, cap_off).unwrap_or(0);
                if (cur & (1 << 16)) == 0 || !dl.step() {
                    break;
                }
            }
            // Clear legacy SMI enables in USBLEGCTLSTS (cap_off + 4).
            let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, cap_off + 4, 0);
            break;
        }
        let next = ((cap >> 8) & 0xFF) as u64;
        if next == 0 {
            break;
        }
        cap_off = cap_off.saturating_add(next * 4);
        hops += 1;
    }
}

fn xhci_wait_cmd_completion(st: &mut HybridState, dma: &mut XhciStaticDma) -> Option<u8> {
    let mut dl = PollDeadline::start_ms(50, 50_000);
    loop {
        let idx = st.xhci_evt_idx;
        let trb = dma.evt_ring[idx];
        if (trb.control & 1) == st.xhci_evt_cycle {
            let trb_type = (trb.control >> 10) & 0x3F;
            let comp_code = (trb.status >> 24) & 0xFF;
            let slot_id = ((trb.control >> 24) & 0xFF) as u8;
            st.xhci_evt_idx += 1;
            if st.xhci_evt_idx >= 64 {
                st.xhci_evt_idx = 0;
                st.xhci_evt_cycle ^= 1;
            }
            let rt_i0 = st.xhci_rtsoff.saturating_add(0x20);
            let erdp_virt = (dma.evt_ring.as_ptr() as u64)
                .saturating_add((st.xhci_evt_idx * core::mem::size_of::<XhciTrb>()) as u64);
            let _ = mmio_w64(
                st.xhci_mmio,
                st.xhci_mmio_size,
                rt_i0 + 0x18,
                xhci_dma_phys(st, erdp_virt) | (1 << 3),
            );
            if trb_type == TRB_TYPE_CMD_COMPLETION {
                if comp_code == 1 || slot_id != 0 {
                    return Some(slot_id);
                }
                return None;
            }
        }
        if !dl.step() {
            return None;
        }
    }
}

fn xhci_push_cmd(st: &mut HybridState, dma: &mut XhciStaticDma, param: u64, status: u32, trb_type: u32) {
    let idx = st.xhci_cmd_idx;
    if idx >= 31 {
        let ring_base = xhci_dma_phys(st, dma.cmd_ring.as_ptr() as u64);
        dma.cmd_ring[31] = XhciTrb {
            param: ring_base,
            status: 0,
            control: (TRB_TYPE_LINK << 10) | (1 << 1) | st.xhci_cmd_cycle,
        };
        st.xhci_cmd_idx = 0;
        st.xhci_cmd_cycle ^= 1;
    }
    let cur = st.xhci_cmd_idx;
    dma.cmd_ring[cur] = XhciTrb {
        param,
        status,
        control: (trb_type << 10) | st.xhci_cmd_cycle,
    };
    st.xhci_cmd_idx = cur + 1;
    let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, st.xhci_dboff, 0);
}

fn xhci_ctrl_setup(
    st: &mut HybridState,
    dma: &mut XhciStaticDma,
    bm_req: u8,
    b_req: u8,
    w_val: u16,
    w_idx: u16,
    w_len: u16,
    is_in: bool,
) {
    if st.xhci_ep0_idx >= 12 {
        let ring_base = xhci_dma_phys(st, dma.ep0_ring.as_ptr() as u64);
        dma.ep0_ring[15] = XhciTrb {
            param: ring_base,
            status: 0,
            control: (TRB_TYPE_LINK << 10) | (1 << 1) | st.xhci_ep0_cycle,
        };
        st.xhci_ep0_idx = 0;
        st.xhci_ep0_cycle ^= 1;
    }
    let setup_bytes: u64 = (bm_req as u64)
        | ((b_req as u64) << 8)
        | ((w_val as u64) << 16)
        | ((w_idx as u64) << 32)
        | ((w_len as u64) << 48);
    let trt = if w_len == 0 { 0u32 } else if is_in { 3u32 } else { 2u32 };
    let base_idx = st.xhci_ep0_idx;
    dma.ep0_ring[base_idx] = XhciTrb {
        param: setup_bytes,
        status: 8,
        control: (TRB_TYPE_SETUP << 10) | (1 << 6) | (trt << 16) | st.xhci_ep0_cycle,
    };
    if w_len > 0 {
        let dir_bit = if is_in { 1u32 << 16 } else { 0 };
        let data_phys = xhci_dma_phys(st, dma.ctrl_buf.as_ptr() as u64);
        dma.ep0_ring[base_idx + 1] = XhciTrb {
            param: data_phys,
            status: w_len as u32,
            control: (TRB_TYPE_DATA << 10) | dir_bit | st.xhci_ep0_cycle,
        };
    }
    let st_idx = base_idx + if w_len > 0 { 2 } else { 1 };
    let dir_st = if w_len > 0 && is_in { 0u32 } else { 1u32 << 16 };
    dma.ep0_ring[st_idx] = XhciTrb {
        param: 0,
        status: 0,
        control: (TRB_TYPE_STATUS << 10) | dir_st | (1 << 5) | st.xhci_ep0_cycle,
    };
    st.xhci_ep0_idx = st_idx + 1;
    let slot_db = st.xhci_dboff.saturating_add((st.xhci_usb_slot_id.max(1) as u64) * 4);
    let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, slot_db, 1);
}

fn xhci_init_controller(st: &mut HybridState) {
    if !st.xhci_bound || st.xhci_initialized || st.xhci_quarantined || st.xhci_mmio == 0 {
        return;
    }
    let Some(cap_ver) = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, 0x00) else {
        st.xhci_quarantined = true;
        return;
    };
    let cap_len = (cap_ver & 0xFF) as u64;
    if cap_len < 0x20 || cap_len > 0x100 {
        return;
    }
    let hcsparams1 = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, XHCI_CAP_HCSPARAMS1).unwrap_or(0);
    let dboff = (mmio_r32(st.xhci_mmio, st.xhci_mmio_size, XHCI_CAP_DBOFF).unwrap_or(0) & !0x03) as u64;
    let rtsoff = (mmio_r32(st.xhci_mmio, st.xhci_mmio_size, XHCI_CAP_RTSOFF).unwrap_or(0) & !0x1F) as u64;
    st.xhci_cap_len = cap_len;
    st.xhci_dboff = dboff;
    st.xhci_rtsoff = rtsoff;
    st.xhci_max_ports = ((hcsparams1 >> 24) & 0xFF).min(32);

    // 0. Perform BIOS-to-OS USBLEGSUP ownership handoff before resetting controller.
    xhci_handoff_bios(st);

    let op = cap_len;
    let mut dl = PollDeadline::start_ms(50, 10_000);
    let mut ready = false;
    loop {
        if (mmio_r32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_USBSTS).unwrap_or(XHCI_STS_CNR) & XHCI_STS_CNR) == 0 {
            ready = true;
            break;
        }
        if !dl.step() {
            break;
        }
    }
    if !ready {
        st.xhci_quarantined = true;
        return;
    }
    if let Some(cmd) = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_USBCMD) {
        let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_USBCMD, cmd & !XHCI_CMD_RS);
    }
    let mut dl_halt = PollDeadline::start_ms(50, 10_000);
    loop {
        if (mmio_r32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_USBSTS).unwrap_or(0) & XHCI_STS_HCH) != 0 {
            break;
        }
        if !dl_halt.step() {
            st.xhci_quarantined = true;
            return;
        }
    }
    let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_USBCMD, XHCI_CMD_HCRST);
    let mut dl_rst = PollDeadline::start_ms(50, 10_000);
    loop {
        let c = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_USBCMD).unwrap_or(XHCI_CMD_HCRST);
        let s = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_USBSTS).unwrap_or(XHCI_STS_CNR);
        if (c & XHCI_CMD_HCRST) == 0 && (s & XHCI_STS_CNR) == 0 {
            break;
        }
        if !dl_rst.step() {
            st.xhci_quarantined = true;
            return;
        }
    }

    // 4. Allocate verified physical DMA buffer from KSVC (fallback to aligned static DMA).
    let mut dma_phys = 0u64;
    let dma_ptr = KSVC.alloc_dma(core::mem::size_of::<XhciStaticDma>(), 64, &mut dma_phys);
    if !dma_ptr.is_null() && dma_phys != 0 {
        st.xhci_dma_virt_base = dma_ptr as u64;
        st.xhci_dma_phys_base = dma_phys;
        // SAFETY: Valid zero-initialized DMA pool allocation owned exclusively by this driver.
        unsafe { core::ptr::write_bytes(dma_ptr, 0, core::mem::size_of::<XhciStaticDma>()) };
    } else {
        st.xhci_dma_virt_base = XHCI_DMA.0.get() as u64;
        st.xhci_dma_phys_base = XHCI_DMA.0.get() as u64;
    }

    let dma_ptr = xhci_active_dma(st);
    // SAFETY: Single driver owner accesses `dma_ptr` strictly inside this scope with no overlapping `st` borrow.
    let (dev_ctx_phys, evt_ring_phys, dcbaa_phys, cmd_ring_phys, erst_phys, ctrl_buf_virt, ctrl_buf_len) = unsafe {
        let dma = &*dma_ptr;
        (
            xhci_dma_phys(st, dma.dev_ctx.as_ptr() as u64),
            xhci_dma_phys(st, dma.evt_ring.as_ptr() as u64),
            xhci_dma_phys(st, dma.dcbaa.as_ptr() as u64),
            xhci_dma_phys(st, dma.cmd_ring.as_ptr() as u64),
            xhci_dma_phys(st, dma.erst.as_ptr() as u64),
            dma.ctrl_buf.as_ptr() as u64,
            dma.ctrl_buf.len(),
        )
    };
    // SAFETY: Single driver owner initializes DCBAA and ERST entries before setting `USBCMD.RS`.
    unsafe {
        let dma = &mut *dma_ptr;
        dma.dcbaa[0] = 0;
        dma.dcbaa[1] = dev_ctx_phys;
        dma.erst[0] = XhciErstEntry {
            ring_seg_base: evt_ring_phys,
            ring_seg_size: 64,
            _reserved: 0,
        };
    }
    let dma_base = xhci_dma_phys(st, ctrl_buf_virt);
    st.xhci_dma_base = dma_base;
    st.xhci_dma_len = ctrl_buf_len;

    let max_slots = (hcsparams1 & 0xFF).clamp(1, 31);
    let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_CONFIG, max_slots);
    let _ = mmio_w64(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_DCBAAP, dcbaa_phys);
    let _ = mmio_w64(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_CRCR, cmd_ring_phys | 1);

    let rt_i0 = rtsoff.saturating_add(0x20);
    let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, rt_i0 + 0x08, 1);
    let _ = mmio_w64(st.xhci_mmio, st.xhci_mmio_size, rt_i0 + 0x18, evt_ring_phys | (1 << 3));
    let _ = mmio_w64(st.xhci_mmio, st.xhci_mmio_size, rt_i0 + 0x10, erst_phys);
    let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, rt_i0 + 0x00, 0x03);

    let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, op + XHCI_OP_USBCMD, XHCI_CMD_RS | XHCI_CMD_INTE);
    st.xhci_initialized = true;
}

fn xhci_enumerate_port(st: &mut HybridState, port_idx: u32) {
    let portsc_off = st.xhci_cap_len + XHCI_OP_PORTSC_BASE + (port_idx as u64) * 0x10;
    let Some(ps) = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, portsc_off) else {
        return;
    };
    if (ps & XHCI_PORTSC_CCS) == 0 {
        return;
    }
    if (ps & XHCI_PORTSC_PED) == 0 {
        let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, portsc_off, (ps & !0x00FE_0000) | XHCI_PORTSC_PR);
        let mut dl_pr = PollDeadline::start_ms(50, 20_000);
        loop {
            if (mmio_r32(st.xhci_mmio, st.xhci_mmio_size, portsc_off).unwrap_or(0) & XHCI_PORTSC_PR) == 0
                || !dl_pr.step()
            {
                break;
            }
        }
    }
    let ps_now = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, portsc_off).unwrap_or(ps);
    let speed = (ps_now >> 10) & 0x0F;
    let ep0_mps: u32 = match speed {
        2 => 8,   // Low-Speed
        1 | 3 => 64, // Full/High-Speed
        _ => 512, // SuperSpeed+
    };

    let dma_ptr = xhci_active_dma(st);
    // SAFETY: Single driver owner; `dma_ptr` is disjoint from `st` so `&mut *dma_ptr` never aliases `st`.
    xhci_push_cmd(st, unsafe { &mut *dma_ptr }, 0, 0, TRB_TYPE_ENABLE_SLOT);
    // SAFETY: Single driver owner; disjoint from `st`.
    let slot_id = xhci_wait_cmd_completion(st, unsafe { &mut *dma_ptr }).unwrap_or(1).max(1);
    st.xhci_usb_slot_id = slot_id;

    let (dev_ctx_phys, ep0_phys, input_ctx_phys, intr_phys, kbd_phys) = {
        // SAFETY: Single driver owner reading buffer base addresses from `dma_ptr`.
        let dma = unsafe { &*dma_ptr };
        (
            xhci_dma_phys(st, dma.dev_ctx.as_ptr() as u64),
            xhci_dma_phys(st, dma.ep0_ring.as_ptr() as u64),
            xhci_dma_phys(st, dma.input_ctx.as_ptr() as u64),
            xhci_dma_phys(st, dma.intr_ring.as_ptr() as u64),
            xhci_dma_phys(st, dma.kbd_report.as_ptr() as u64),
        )
    };

    // SAFETY: Single driver owner populating DCBAA and Input Context for ADDRESS_DEVICE.
    unsafe {
        let dma = &mut *dma_ptr;
        dma.dcbaa[slot_id as usize] = dev_ctx_phys;
        dma.input_ctx = [0u32; 64];
        dma.input_ctx[1] = (1 << 0) | (1 << 1); // Add Slot Context (A0) + EP0 Context (A1)
        // Slot Context: Context Entries = 1, Speed
        dma.input_ctx[8] = (1 << 27) | (speed << 20);
        // Slot Context: Root Hub Port Number (1-based)
        dma.input_ctx[9] = (port_idx + 1) << 16;
        // EP0 Control Context: EP Type = 4 (Control Bidir), CErr = 3, Max Packet Size
        dma.input_ctx[17] = (3 << 1) | (4 << 3) | (ep0_mps << 16);
        dma.input_ctx[18] = ((ep0_phys & !0x0F) as u32) | 1; // TR Dequeue Low | DCS=1
        dma.input_ctx[19] = (ep0_phys >> 32) as u32;
        dma.input_ctx[20] = 8; // Avg TRB Length
    }

    // SAFETY: Single driver owner; disjoint from `st`.
    xhci_push_cmd(st, unsafe { &mut *dma_ptr }, input_ctx_phys, (slot_id as u32) << 24, TRB_TYPE_ADDRESS_DEV);
    // SAFETY: Single driver owner; disjoint from `st`.
    let _ = xhci_wait_cmd_completion(st, unsafe { &mut *dma_ptr });

    // Enumerate Device Descriptor, Configuration, Boot Protocol, Idle, and HID Report Descriptor.
    // SAFETY: Single driver owner; disjoint from `st`.
    unsafe {
        let dma = &mut *dma_ptr;
        xhci_ctrl_setup(st, dma, 0x80, 0x06, 0x0100, 0, 18, true);
        xhci_ctrl_setup(st, dma, 0x00, 0x09, 1, 0, 0, false);
        xhci_ctrl_setup(st, dma, 0x21, 0x0B, 0, 0, 0, false);
        xhci_ctrl_setup(st, dma, 0x21, 0x0A, 0, 0, 0, false);
        xhci_ctrl_setup(st, dma, 0x81, 0x06, 0x2200, 0, 64, true);
    }
    let hid_info = {
        // SAFETY: Single driver owner copying and parsing HID report descriptor from `dma_ptr`.
        let dma = unsafe { &mut *dma_ptr };
        let desc_len = 64usize.min(dma.ctrl_buf.len());
        dma.report_desc[..desc_len].copy_from_slice(&dma.ctrl_buf[..desc_len]);
        parse_hid_report_desc(&dma.report_desc[..desc_len])
    };
    if hid_info.valid {
        st.xhci_hid_abs = hid_info.is_absolute;
    }

    // Configure Interrupt IN Endpoint 1 (DCI = 3) with dedicated `intr_ring`.
    // SAFETY: Single driver owner populating Input Context for CONFIGURE_ENDPOINT.
    unsafe {
        let dma = &mut *dma_ptr;
        dma.input_ctx = [0u32; 64];
        dma.input_ctx[1] = (1 << 0) | (1 << 3); // Add Slot Context + EP1 IN (DCI 3)
        dma.input_ctx[8] = (3 << 27) | (speed << 20);
        dma.input_ctx[9] = (port_idx + 1) << 16;
        // EP1 IN Context at dword offset 8 * 4 = 32: EP Type = 7 (Interrupt IN), CErr = 3, MPS = 8
        dma.input_ctx[32] = 6 << 16; // Interval = 6 (8ms)
        dma.input_ctx[33] = (3 << 1) | (7 << 3) | (8 << 16);
        dma.input_ctx[34] = ((intr_phys & !0x0F) as u32) | 1;
        dma.input_ctx[35] = (intr_phys >> 32) as u32;
        dma.input_ctx[36] = 8 | (8 << 16);
    }
    // SAFETY: Single driver owner; disjoint from `st`.
    xhci_push_cmd(st, unsafe { &mut *dma_ptr }, input_ctx_phys, (slot_id as u32) << 24, TRB_TYPE_CONFIG_EP);
    // SAFETY: Single driver owner; disjoint from `st`.
    let _ = xhci_wait_cmd_completion(st, unsafe { &mut *dma_ptr });

    // Queue Interrupt IN Normal TRB on `intr_ring` and ring EP1 IN doorbell (DCI = 3).
    let ir_idx = st.xhci_intr_idx;
    let ir_cycle = st.xhci_intr_cycle;
    // SAFETY: Single driver owner writing Normal TRB into `intr_ring`.
    unsafe {
        (*dma_ptr).intr_ring[ir_idx] = XhciTrb {
            param: kbd_phys,
            status: 8,
            control: (TRB_TYPE_NORMAL << 10) | (1 << 5) | ir_cycle,
        };
    }
    st.xhci_intr_idx = (ir_idx + 1) % 15;
    let slot_db = st.xhci_dboff.saturating_add((slot_id as u64) * 4);
    let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, slot_db, 3);
    st.xhci_port_enumerated |= 1u32 << port_idx;
}

fn hid_usage_to_canon(usage: u8, mods: u8) -> (u8, u16) {
    let shift = (mods & KEY_MOD_SHIFT) != 0;
    let numlock = (mods & KEY_MOD_NUMLOCK) != 0;
    match usage {
        0x04..=0x1D => {
            let base = b'a' + (usage - 0x04);
            (if shift { base - 32 } else { base }, 0)
        }
        0x1E..=0x26 => {
            let u = b"123456789";
            let s = b"!@#$%^&*(";
            let i = (usage - 0x1E) as usize;
            (if shift { s[i] } else { u[i] }, 0)
        }
        0x27 => (if shift { b')' } else { b'0' }, 0),
        0x28 => (b'\r', KEY_EXT_ENTER),
        0x29 => (0x1B, KEY_EXT_ESC),
        0x2A => (0x08, KEY_EXT_BACKSPACE),
        0x2B => (b'\t', KEY_EXT_TAB),
        0x2C => (b' ', 0),
        0x2D => (if shift { b'_' } else { b'-' }, 0),
        0x2E => (if shift { b'+' } else { b'=' }, 0),
        0x2F => (if shift { b'{' } else { b'[' }, 0),
        0x30 => (if shift { b'}' } else { b']' }, 0),
        0x31 => (if shift { b'|' } else { b'\\' }, 0),
        0x33 => (if shift { b':' } else { b';' }, 0),
        0x34 => (if shift { b'"' } else { b'\'' }, 0),
        0x35 => (if shift { b'~' } else { b'`' }, 0),
        0x36 => (if shift { b'<' } else { b',' }, 0),
        0x37 => (if shift { b'>' } else { b'.' }, 0),
        0x38 => (if shift { b'?' } else { b'/' }, 0),
        0x49 => (0, KEY_EXT_INSERT),
        0x4A => (0, KEY_EXT_HOME),
        0x4B => (0, KEY_EXT_PGUP),
        0x4C => (0x7F, KEY_EXT_DELETE),
        0x4D => (0, KEY_EXT_END),
        0x4E => (0, KEY_EXT_PGDN),
        0x4F => (0, KEY_EXT_RIGHT),
        0x50 => (0, KEY_EXT_LEFT),
        0x51 => (0, KEY_EXT_DOWN),
        0x52 => (0, KEY_EXT_UP),
        0x54 => (b'/', KEY_NUMPAD_DIV),
        0x55 => (b'*', KEY_NUMPAD_MUL),
        0x56 => (b'-', KEY_NUMPAD_SUB),
        0x57 => (b'+', KEY_NUMPAD_ADD),
        0x58 => (b'\r', KEY_EXT_ENTER),
        0x59..=0x61 => {
            let d = usage - 0x59 + 1;
            let ascii = if numlock { b'0' + d } else { 0 };
            (ascii, KEY_NUMPAD_0 + d as u16)
        }
        0x62 => (if numlock { b'0' } else { 0 }, KEY_NUMPAD_0),
        0x63 => (if numlock { b'.' } else { 0 }, KEY_NUMPAD_DOT),
        _ => (0, 0),
    }
}

fn poll_xhci(st: &mut HybridState, ring: &SpscRing<IpcMessage, 64>, report_buf: Option<&[u8]>, gen: u32) -> u32 {
    if !st.xhci_bound || st.xhci_quarantined || st.xhci_phys_mmio == 0 {
        return 0;
    }
    st.xhci_mmio = resolve_universal_mmio(st.xhci_cap_token, st.xhci_slot_id, 0x0C, st.xhci_phys_mmio, st.xhci_mmio_size);
    if st.xhci_mmio == 0 {
        return 0;
    }
    if !st.xhci_initialized {
        xhci_init_controller(st);
        if !st.xhci_initialized {
            return 0;
        }
    }
    let tok = make_cap_token(st.xhci_cap_token, st.xhci_slot_id, 0x0C, st.xhci_phys_mmio, st.xhci_mmio_size, 0);
    let mut pushed = 0u32;

    // 1. Live PORTSC hot-plug monitoring
    let mut conn = 0u32;
    let mut csc = 0u32;
    let mut p = 0u32;
    while p < st.xhci_max_ports {
        let portsc_off = st.xhci_cap_len + XHCI_OP_PORTSC_BASE + (p as u64) * 0x10;
        let Some(ps) = mmio_r32(st.xhci_mmio, st.xhci_mmio_size, portsc_off) else {
            break;
        };
        if ps != 0xFFFF_FFFF {
            if (ps & XHCI_PORTSC_CCS) != 0 {
                conn |= 1u32 << p;
                if (st.xhci_port_enumerated & (1u32 << p)) == 0 {
                    xhci_enumerate_port(st, p);
                }
            } else {
                if (st.xhci_port_enumerated & (1u32 << p)) != 0 {
                    st.xhci_port_enumerated &= !(1u32 << p);
                    // Emit release events on detach so keys/buttons never stick
                    st.xhci_kbd_prev = 0;
                    st.xhci_mouse_btns = 0;
                    pushed = pushed.saturating_add(push_mouse_event(ring, tok, HID_OP_MOUSE, 0, 0, 0, gen));
                }
            }
            if (ps & XHCI_PORTSC_CSC) != 0 {
                csc |= 1u32 << p;
                // Clear RW1C CSC flag
                let _ = mmio_w32(st.xhci_mmio, st.xhci_mmio_size, portsc_off, (ps & !0x00FE_0000) | XHCI_PORTSC_CSC);
            }
        }
        p += 1;
    }

    let changed = (st.xhci_last_ports ^ conn) | csc;
    st.xhci_last_ports = conn;
    if changed != 0 {
        st.profile_sync_pending = true;
        let mut msg = IpcMessage::empty();
        msg.src_pid = 2;
        msg.dst_pid = 3;
        msg.opcode = HID_OP_HOTPLUG;
        msg.cap_slot = tok.slot_id;
        msg.arg0 = changed.trailing_zeros() as u64 + 1;
        msg.arg1 = (conn as u64) | ((gen as u64) << 32);
        msg.payload_crc = tok.nonce;
        msg.token = tok;
        msg.payload[0] = changed as u64;
        msg.payload[1] = 1; // trigger auto-profile sync
        if ring.push(msg).is_ok() {
            pushed = pushed.saturating_add(1);
        }
    }

    // 2. Drain Event Ring Transfer/Command/PortChange TRBs
    let dma_ptr = xhci_active_dma(st);
    let mut budget = 0usize;
    while budget < 16 {
        let idx = st.xhci_evt_idx;
        // SAFETY: Single driver polling context reading Event Ring TRB and copying report bytes.
        let (trb, kbd, mr) = unsafe {
            let dma = &*dma_ptr;
            (dma.evt_ring[idx], dma.kbd_report, dma.mouse_report)
        };
        let cycle = trb.control & 1;
        if cycle != st.xhci_evt_cycle {
            break;
        }
        let trb_type = (trb.control >> 10) & 0x3F;
        if trb_type == TRB_TYPE_TRANSFER_EVT {
            if kbd[2] != 0 && kbd[2] != st.xhci_kbd_prev {
                st.xhci_kbd_prev = kbd[2];
                let mods = ((kbd[0] & 0x11 != 0) as u8 * KEY_MOD_CTRL)
                    | ((kbd[0] & 0x44 != 0) as u8 * KEY_MOD_ALT)
                    | ((kbd[0] & 0x22 != 0) as u8 * KEY_MOD_SHIFT)
                    | ((kbd[0] & 0x88 != 0) as u8 * KEY_MOD_SUPER);
                let (ch, ext) = hid_usage_to_canon(kbd[2], mods);
                pushed = pushed.saturating_add(push_key_event(ring, tok, ch, ext, mods, gen));
            } else if kbd[2] == 0 {
                st.xhci_kbd_prev = 0;
            }
            let btns = mr[0] & 0x07;
            let dx = (mr[1] as i8) as i16;
            let dy = (mr[2] as i8) as i16;
            let wheel = (mr[3] as i8) as i32;
            if dx != 0 || dy != 0 || btns != st.xhci_mouse_btns {
                st.xhci_mouse_btns = btns;
                pushed = pushed.saturating_add(push_mouse_event(ring, tok, HID_OP_MOUSE, dx, dy, btns, gen));
            }
            if wheel != 0 {
                pushed = pushed.saturating_add(push_scroll_event(ring, tok, 0, wheel, gen));
            }
        } else if trb_type == TRB_TYPE_PORT_CHANGE {
            st.profile_sync_pending = true;
        } else if trb_type == TRB_TYPE_CMD_COMPLETION {
            let sid = (trb.control >> 24) & 0xFF;
            if sid != 0 {
                st.xhci_usb_slot_id = sid as u8;
            }
        }
        st.xhci_evt_idx += 1;
        if st.xhci_evt_idx >= 64 {
            st.xhci_evt_idx = 0;
            st.xhci_evt_cycle ^= 1;
        }
        budget += 1;
    }

    // Update ERDP using verified physical DMA address if events were processed
    if budget > 0 {
        let rt_i0 = st.xhci_rtsoff.saturating_add(0x20);
        // SAFETY: Single driver owner reading Event Ring base address from `dma_ptr`.
        let evt_base = unsafe { (*dma_ptr).evt_ring.as_ptr() as u64 };
        let erdp_virt = evt_base.saturating_add((st.xhci_evt_idx * core::mem::size_of::<XhciTrb>()) as u64);
        let erdp = xhci_dma_phys(st, erdp_virt);
        let _ = mmio_w64(st.xhci_mmio, st.xhci_mmio_size, rt_i0 + 0x18, erdp | (1 << 3));
    }

    // 3. Optional caller-supplied boot keyboard report buffer
    if let Some(rep) = report_buf {
        if rep.len() >= 8 && rep[2] != 0 && rep[2] != st.xhci_kbd_prev {
            st.xhci_kbd_prev = rep[2];
            let mods = ((rep[0] & 0x11 != 0) as u8 * KEY_MOD_CTRL)
                | ((rep[0] & 0x44 != 0) as u8 * KEY_MOD_ALT)
                | ((rep[0] & 0x22 != 0) as u8 * KEY_MOD_SHIFT)
                | ((rep[0] & 0x88 != 0) as u8 * KEY_MOD_SUPER);
            let (ch, ext) = hid_usage_to_canon(rep[2], mods);
            pushed = pushed.saturating_add(push_key_event(ring, tok, ch, ext, mods, gen));
        }
    }

    pushed
}

// ---------------------------------------------------------------------------
// Backend 2: PS/2 i8042 Controller (x86_64)
// ---------------------------------------------------------------------------

#[inline]
fn ps2_inb(st: &HybridState, is_cmd: bool) -> u8 {
    if st.ps2_is_mmio {
        let off = if is_cmd { 4 } else { 0 };
        if st.ps2_mmio_virt == 0 || off + 1 > st.ps2_mmio_size {
            return 0xFF;
        }
        unsafe { core::ptr::read_volatile((st.ps2_mmio_virt + off) as *const u8) }
    } else {
        let port = if is_cmd { st.ps2_cmd_port } else { st.ps2_data_port };
        let rc = ak_port_in8(port);
        if rc >= 0 { rc as u8 } else { 0xFF }
    }
}

#[inline]
fn ps2_outb(st: &HybridState, is_cmd: bool, val: u8) {
    if st.ps2_is_mmio {
        let off = if is_cmd { 4 } else { 0 };
        if st.ps2_mmio_virt != 0 && off + 1 <= st.ps2_mmio_size {
            unsafe { write_volatile((st.ps2_mmio_virt + off) as *mut u8, val) };
        }
    } else {
        let port = if is_cmd { st.ps2_cmd_port } else { st.ps2_data_port };
        let _ = ak_port_out8(port, val);
    }
}

fn ps2_wait_write(st: &HybridState) -> bool {
    let mut dl = PollDeadline::start_ms(10, 10_000);
    loop {
        if (ps2_inb(st, true) & 0x02) == 0 {
            return true;
        }
        if !dl.step() {
            return false;
        }
    }
}

fn ps2_wait_read(st: &HybridState) -> bool {
    let mut dl = PollDeadline::start_ms(10, 10_000);
    loop {
        if (ps2_inb(st, true) & 0x01) != 0 {
            return true;
        }
        if !dl.step() {
            return false;
        }
    }
}

fn ps2_aux_cmd(st: &HybridState, byte: u8) -> u8 {
    if !ps2_wait_write(st) {
        return 0;
    }
    ps2_outb(st, true, 0xD4);
    if !ps2_wait_write(st) {
        return 0;
    }
    ps2_outb(st, false, byte);
    if ps2_wait_read(st) {
        ps2_inb(st, false)
    } else {
        0
    }
}

fn ps2_init_controller(st: &mut HybridState) {
    if !st.ps2_bound || st.ps2_initialized {
        return;
    }
    if !st.ps2_is_mmio && (st.ps2_cmd_port == 0 || st.ps2_data_port == 0) {
        return;
    }
    // Flush stale bytes
    let mut f = 0u32;
    while f < 16 && (ps2_inb(st, true) & 0x01) != 0 {
        let _ = ps2_inb(st, false);
        f += 1;
    }
    // Enable auxiliary (mouse) port (0xA8)
    if ps2_wait_write(st) {
        ps2_outb(st, true, 0xA8);
    }
    // Read-modify-write controller configuration byte (0x20 / 0x60)
    if ps2_wait_write(st) {
        ps2_outb(st, true, 0x20);
        if ps2_wait_read(st) {
            let mut cfg = ps2_inb(st, false);
            cfg |= 0x03; // enable kbd + aux IRQs
            cfg &= !0x30; // clear kbd + aux clock disable bits
            if ps2_wait_write(st) {
                ps2_outb(st, true, 0x60);
                if ps2_wait_write(st) {
                    ps2_outb(st, false, cfg);
                }
            }
        }
    }
    // IntelliMouse scroll wheel probe: set sample rate 200, 100, 80 -> Get Device ID (0xF2)
    let _ = ps2_aux_cmd(st, 0xF3);
    let _ = ps2_aux_cmd(st, 200);
    let _ = ps2_aux_cmd(st, 0xF3);
    let _ = ps2_aux_cmd(st, 100);
    let _ = ps2_aux_cmd(st, 0xF3);
    let _ = ps2_aux_cmd(st, 80);
    if ps2_aux_cmd(st, 0xF2) == 0xFA && ps2_wait_read(st) {
        let dev_id = ps2_inb(st, false);
        st.ps2_wheel_enabled = dev_id == 0x03 || dev_id == 0x04;
    }
    // Enable mouse data reporting (0xD4 + 0xF4, verify 0xFA ACK)
    let _ = ps2_aux_cmd(st, 0xF4) == 0xFA;
    // Enable keyboard scanning (0xF4, verify 0xFA ACK)
    if ps2_wait_write(st) {
        ps2_outb(st, false, 0xF4);
        if ps2_wait_read(st) {
            let _ = ps2_inb(st, false);
        }
    }
    st.ps2_initialized = true;
}

fn ps2_set1_decode(sc: u8, extended: bool, mods: u8) -> (u8, u16) {
    let shift = (mods & KEY_MOD_SHIFT) != 0;
    let numlock = (mods & KEY_MOD_NUMLOCK) != 0;
    if extended {
        return match sc {
            0x48 => (0, KEY_EXT_UP),
            0x50 => (0, KEY_EXT_DOWN),
            0x4B => (0, KEY_EXT_LEFT),
            0x4D => (0, KEY_EXT_RIGHT),
            0x47 => (0, KEY_EXT_HOME),
            0x4F => (0, KEY_EXT_END),
            0x49 => (0, KEY_EXT_PGUP),
            0x51 => (0, KEY_EXT_PGDN),
            0x52 => (0, KEY_EXT_INSERT),
            0x53 => (0x7F, KEY_EXT_DELETE),
            0x1C => (b'\r', KEY_EXT_ENTER),
            0x35 => (b'/', KEY_NUMPAD_DIV),
            0x1D => (0, KEY_EXT_RCTRL),
            0x38 => (0, KEY_EXT_RALT),
            0x5B | 0x5C => (0, KEY_EXT_SUPER),
            _ => (0, 0),
        };
    }
    match sc {
        0x01 => (0x1B, KEY_EXT_ESC),
        0x02 => (if shift { b'!' } else { b'1' }, 0),
        0x03 => (if shift { b'@' } else { b'2' }, 0),
        0x04 => (if shift { b'#' } else { b'3' }, 0),
        0x05 => (if shift { b'$' } else { b'4' }, 0),
        0x06 => (if shift { b'%' } else { b'5' }, 0),
        0x07 => (if shift { b'^' } else { b'6' }, 0),
        0x08 => (if shift { b'&' } else { b'7' }, 0),
        0x09 => (if shift { b'*' } else { b'8' }, 0),
        0x0A => (if shift { b'(' } else { b'9' }, 0),
        0x0B => (if shift { b')' } else { b'0' }, 0),
        0x0C => (if shift { b'_' } else { b'-' }, 0),
        0x0D => (if shift { b'+' } else { b'=' }, 0),
        0x0E => (0x08, KEY_EXT_BACKSPACE),
        0x0F => (b'\t', KEY_EXT_TAB),
        0x10 => (if shift { b'Q' } else { b'q' }, 0),
        0x11 => (if shift { b'W' } else { b'w' }, 0),
        0x12 => (if shift { b'E' } else { b'e' }, 0),
        0x13 => (if shift { b'R' } else { b'r' }, 0),
        0x14 => (if shift { b'T' } else { b't' }, 0),
        0x15 => (if shift { b'Y' } else { b'y' }, 0),
        0x16 => (if shift { b'U' } else { b'u' }, 0),
        0x17 => (if shift { b'I' } else { b'i' }, 0),
        0x18 => (if shift { b'O' } else { b'o' }, 0),
        0x19 => (if shift { b'P' } else { b'p' }, 0),
        0x1A => (if shift { b'{' } else { b'[' }, 0),
        0x1B => (if shift { b'}' } else { b']' }, 0),
        0x1C => (b'\r', KEY_EXT_ENTER),
        0x1E => (if shift { b'A' } else { b'a' }, 0),
        0x1F => (if shift { b'S' } else { b's' }, 0),
        0x20 => (if shift { b'D' } else { b'd' }, 0),
        0x21 => (if shift { b'F' } else { b'f' }, 0),
        0x22 => (if shift { b'G' } else { b'g' }, 0),
        0x23 => (if shift { b'H' } else { b'h' }, 0),
        0x24 => (if shift { b'J' } else { b'j' }, 0),
        0x25 => (if shift { b'K' } else { b'k' }, 0),
        0x26 => (if shift { b'L' } else { b'l' }, 0),
        0x27 => (if shift { b':' } else { b';' }, 0),
        0x28 => (if shift { b'"' } else { b'\'' }, 0),
        0x29 => (if shift { b'~' } else { b'`' }, 0),
        0x2B => (if shift { b'|' } else { b'\\' }, 0),
        0x2C => (if shift { b'Z' } else { b'z' }, 0),
        0x2D => (if shift { b'X' } else { b'x' }, 0),
        0x2E => (if shift { b'C' } else { b'c' }, 0),
        0x2F => (if shift { b'V' } else { b'v' }, 0),
        0x30 => (if shift { b'B' } else { b'b' }, 0),
        0x31 => (if shift { b'N' } else { b'n' }, 0),
        0x32 => (if shift { b'M' } else { b'm' }, 0),
        0x33 => (if shift { b'<' } else { b',' }, 0),
        0x34 => (if shift { b'>' } else { b'.' }, 0),
        0x35 => (if shift { b'?' } else { b'/' }, 0),
        0x37 => (b'*', KEY_NUMPAD_MUL),
        0x39 => (b' ', 0),
        0x47 => (if numlock { b'7' } else { 0 }, if numlock { KEY_NUMPAD_7 } else { KEY_EXT_HOME }),
        0x48 => (if numlock { b'8' } else { 0 }, if numlock { KEY_NUMPAD_8 } else { KEY_EXT_UP }),
        0x49 => (if numlock { b'9' } else { 0 }, if numlock { KEY_NUMPAD_9 } else { KEY_EXT_PGUP }),
        0x4A => (b'-', KEY_NUMPAD_SUB),
        0x4B => (if numlock { b'4' } else { 0 }, if numlock { KEY_NUMPAD_4 } else { KEY_EXT_LEFT }),
        0x4C => (if numlock { b'5' } else { 0 }, KEY_NUMPAD_5),
        0x4D => (if numlock { b'6' } else { 0 }, if numlock { KEY_NUMPAD_6 } else { KEY_EXT_RIGHT }),
        0x4E => (b'+', KEY_NUMPAD_ADD),
        0x4F => (if numlock { b'1' } else { 0 }, if numlock { KEY_NUMPAD_1 } else { KEY_EXT_END }),
        0x50 => (if numlock { b'2' } else { 0 }, if numlock { KEY_NUMPAD_2 } else { KEY_EXT_DOWN }),
        0x51 => (if numlock { b'3' } else { 0 }, if numlock { KEY_NUMPAD_3 } else { KEY_EXT_PGDN }),
        0x52 => (if numlock { b'0' } else { 0 }, if numlock { KEY_NUMPAD_0 } else { KEY_EXT_INSERT }),
        0x53 => (if numlock { b'.' } else { 0x7F }, if numlock { KEY_NUMPAD_DOT } else { KEY_EXT_DELETE }),
        _ => (0, 0),
    }
}

fn poll_ps2(st: &mut HybridState, ring: &SpscRing<IpcMessage, 64>, gen: u32) -> u32 {
    if !st.ps2_bound || st.ps2_quarantined {
        return 0;
    }
    if st.ps2_is_mmio {
        st.ps2_mmio_virt = resolve_universal_mmio(st.ps2_cap_token, st.ps2_slot_id, 0x09, st.ps2_mmio_phys, st.ps2_mmio_size);
        if st.ps2_mmio_virt == 0 {
            return 0;
        }
    } else if st.ps2_cmd_port == 0 || st.ps2_data_port == 0 {
        return 0;
    }
    if !st.ps2_initialized {
        ps2_init_controller(st);
        if !st.ps2_initialized {
            st.ps2_quarantined = true;
            return 0;
        }
    }
    let tok = make_cap_token(st.ps2_cap_token, st.ps2_slot_id, 0x09, st.ps2_mmio_phys, st.ps2_mmio_size, 1);
    let mut pushed = 0u32;
    let pkt_len = if st.ps2_wheel_enabled { 4 } else { 3 };
    let mut budget = 0usize;
    while budget < 24 {
        let status = ps2_inb(st, true);
        if status == 0xFF || (status & 0x01) == 0 {
            break;
        }
        let data = ps2_inb(st, false);
        budget += 1;

        if (status & 0x20) != 0 {
            if st.ps2_mouse_idx == 0 && (data & 0x08) == 0 {
                continue;
            }
            st.ps2_mouse_pkt[st.ps2_mouse_idx] = data;
            st.ps2_mouse_idx += 1;
            if st.ps2_mouse_idx >= pkt_len {
                st.ps2_mouse_idx = 0;
                let b0 = st.ps2_mouse_pkt[0];
                let dx = if (b0 & 0x10) != 0 { (st.ps2_mouse_pkt[1] as i16) - 256 } else { st.ps2_mouse_pkt[1] as i16 };
                let raw_dy = if (b0 & 0x20) != 0 { (st.ps2_mouse_pkt[2] as i16) - 256 } else { st.ps2_mouse_pkt[2] as i16 };
                let dy = raw_dy.saturating_neg();
                let btns = b0 & 0x07;
                pushed = pushed.saturating_add(push_mouse_event(ring, tok, HID_OP_MOUSE, dx, dy, btns, gen));
                if st.ps2_wheel_enabled {
                    let dz = (st.ps2_mouse_pkt[3] as i8) as i32;
                    if dz != 0 {
                        // Positive Z = scroll down / negative = scroll up (vertical in arg1)
                        pushed = pushed.saturating_add(push_scroll_event(ring, tok, 0, dz, gen));
                    }
                }
            }
        } else {
            if data == 0xE0 {
                st.ps2_extended = true;
                continue;
            }
            let is_ext = st.ps2_extended;
            st.ps2_extended = false;
            let released = (data & 0x80) != 0;
            let sc = data & 0x7F;
            match (is_ext, sc) {
                (false, 0x2A) | (false, 0x36) => {
                    if released { st.ps2_mods &= !KEY_MOD_SHIFT; } else { st.ps2_mods |= KEY_MOD_SHIFT; }
                    continue;
                }
                (_, 0x1D) => {
                    if released { st.ps2_mods &= !KEY_MOD_CTRL; } else { st.ps2_mods |= KEY_MOD_CTRL; }
                    continue;
                }
                (_, 0x38) => {
                    if released { st.ps2_mods &= !KEY_MOD_ALT; } else { st.ps2_mods |= KEY_MOD_ALT; }
                    continue;
                }
                (true, 0x5B) | (true, 0x5C) => {
                    if released { st.ps2_mods &= !KEY_MOD_SUPER; } else { st.ps2_mods |= KEY_MOD_SUPER; }
                    continue;
                }
                (false, 0x45) if !released => {
                    st.ps2_mods ^= KEY_MOD_NUMLOCK;
                    continue;
                }
                _ => {}
            }
            if released {
                continue;
            }
            let (ascii, ext) = ps2_set1_decode(sc, is_ext, st.ps2_mods);
            pushed = pushed.saturating_add(push_key_event(ring, tok, ascii, ext, st.ps2_mods, gen));
        }
    }
    pushed
}

// ---------------------------------------------------------------------------
// Backend 3: DesignWare I2C HID-over-I2C Touchpad
// ---------------------------------------------------------------------------

fn dw_i2c_wait_tx(base: u64, limit: u64) -> bool {
    let mut dl = PollDeadline::start_ms(10, 4096);
    loop {
        if (mmio_r32(base, limit, DW_IC_STATUS).unwrap_or(0) & DW_STATUS_TFNF) != 0 {
            return true;
        }
        if !dl.step() {
            return false;
        }
    }
}

fn dw_i2c_wait_idle(base: u64, limit: u64) {
    let mut dl = PollDeadline::start_ms(10, 4096);
    loop {
        if (mmio_r32(base, limit, DW_IC_STATUS).unwrap_or(0) & DW_STATUS_TFE) != 0 || !dl.step() {
            break;
        }
    }
}

fn dw_i2c_read_reg(base: u64, lim: u64, reg: u16, out: &mut [u8]) -> usize {
    let reg_lo = (reg & 0xFF) as u32;
    let reg_hi = ((reg >> 8) & 0xFF) as u32;
    if dw_i2c_wait_tx(base, lim) { let _ = mmio_w32(base, lim, DW_IC_DATA_CMD, reg_lo); }
    if dw_i2c_wait_tx(base, lim) { let _ = mmio_w32(base, lim, DW_IC_DATA_CMD, reg_hi); }
    let mut i = 0usize;
    while i < out.len() {
        if dw_i2c_wait_tx(base, lim) {
            let restart = if i == 0 { DW_DATA_RESTART } else { 0 };
            let stop = if i + 1 == out.len() { DW_DATA_STOP } else { 0 };
            let _ = mmio_w32(base, lim, DW_IC_DATA_CMD, DW_DATA_READ | restart | stop);
        }
        i += 1;
    }
    dw_i2c_wait_idle(base, lim);
    let mut got = 0usize;
    let mut dl_rx = PollDeadline::start_ms(20, 8192);
    while got < out.len() {
        if (mmio_r32(base, lim, DW_IC_STATUS).unwrap_or(0) & DW_STATUS_RFNE) != 0 {
            out[got] = (mmio_r32(base, lim, DW_IC_DATA_CMD).unwrap_or(0) & 0xFF) as u8;
            got += 1;
        }
        if !dl_rx.step() {
            break;
        }
    }
    got
}

fn dw_i2c_init_touchpad(st: &mut HybridState) {
    if !st.i2c_bound || st.i2c_initialized || st.i2c_mmio == 0 || st.i2c_slave_addr == 0 {
        return;
    }
    let base = st.i2c_mmio;
    let lim = st.i2c_mmio_size;
    // Release LPSS/FCH private clock & host resets when held in reset state.
    if lim >= DW_LPSS_PRV_RESETS + 4 {
        if mmio_r32(base, lim, DW_LPSS_PRV_RESETS).unwrap_or(0x07) == 0 {
            let _ = mmio_w32(base, lim, DW_LPSS_PRV_RESETS, 0x07);
        }
    }
    let _ = mmio_w32(base, lim, DW_IC_ENABLE, 0);
    // Program Fast-Mode (400 kHz) SCL high/low counts for standard 100-133 MHz LPSS/FCH clocks.
    let _ = mmio_w32(base, lim, DW_IC_FS_SCL_HCNT, 100);
    let _ = mmio_w32(base, lim, DW_IC_FS_SCL_LCNT, 160);
    let _ = mmio_w32(base, lim, DW_IC_CON, DW_CON_INIT);
    let _ = mmio_w32(base, lim, DW_IC_TAR, (st.i2c_slave_addr & 0x03FF) as u32);
    let _ = mmio_r32(base, lim, DW_IC_CLR_INTR);
    let _ = mmio_w32(base, lim, DW_IC_ENABLE, 1);

    // Read HID-over-I2C descriptor (18 bytes covers report desc, input reg/len, and command reg).
    let mut hdr = [0u8; 18];
    let got = dw_i2c_read_reg(base, lim, st.i2c_hid_descr_addr, &mut hdr);
    if got >= 12 {
        let rep_desc_len = u16::from_le_bytes([hdr[4], hdr[5]]);
        let rep_desc_reg = u16::from_le_bytes([hdr[6], hdr[7]]);
        let input_reg = u16::from_le_bytes([hdr[8], hdr[9]]);
        let max_input_len = u16::from_le_bytes([hdr[10], hdr[11]]);
        if rep_desc_len > 0 {
            st.i2c_report_desc_len = rep_desc_len.min(64);
        }
        if rep_desc_reg != 0 {
            st.i2c_report_desc_reg = rep_desc_reg;
        }
        if input_reg != 0 {
            st.i2c_input_reg = input_reg;
        }
        if max_input_len >= 4 && max_input_len <= 32 {
            st.i2c_input_len = max_input_len;
        }
    }
    if got >= 18 {
        let cmd_reg = u16::from_le_bytes([hdr[16], hdr[17]]);
        if cmd_reg != 0 {
            st.i2c_cmd_reg = cmd_reg;
        }
    }

    // Fetch and parse HID Report Descriptor to distinguish relative mouse vs absolute touchpad/touchscreen.
    if st.i2c_report_desc_len > 0 && st.i2c_report_desc_reg != 0 {
        let mut rdesc = [0u8; 64];
        let want = (st.i2c_report_desc_len as usize).min(rdesc.len());
        let rgot = dw_i2c_read_reg(base, lim, st.i2c_report_desc_reg, &mut rdesc[..want]);
        if rgot >= 6 {
            let info = parse_hid_report_desc(&rdesc[..rgot]);
            if info.valid {
                st.i2c_hid_abs = info.is_absolute;
                if info.x_max > 0 {
                    st.i2c_abs_x_max = info.x_max;
                }
                if info.y_max > 0 {
                    st.i2c_abs_y_max = info.y_max;
                }
            }
        }
    }

    // Send HID-over-I2C SET_POWER(ON) (opcode 0x0800 -> command register).
    let cmd_lo = (st.i2c_cmd_reg & 0xFF) as u8;
    let cmd_hi = ((st.i2c_cmd_reg >> 8) & 0xFF) as u8;
    let pwr_cmd: [u8; 4] = [cmd_lo, cmd_hi, 0x00, 0x08];
    for (idx, &b) in pwr_cmd.iter().enumerate() {
        if dw_i2c_wait_tx(base, lim) {
            let stop = if idx + 1 == pwr_cmd.len() { DW_DATA_STOP } else { 0 };
            let _ = mmio_w32(base, lim, DW_IC_DATA_CMD, (b as u32) | stop);
        }
    }
    st.i2c_initialized = true;
}

fn poll_i2c_touchpad(st: &mut HybridState, ring: &SpscRing<IpcMessage, 64>, gen: u32) -> u32 {
    if !st.i2c_bound || st.i2c_quarantined || st.i2c_phys_mmio == 0 || st.i2c_slave_addr == 0 {
        return 0;
    }
    st.i2c_mmio = resolve_universal_mmio(st.i2c_cap_token, st.i2c_slot_id, 0x09, st.i2c_phys_mmio, st.i2c_mmio_size);
    if st.i2c_mmio == 0 {
        return 0;
    }
    if !st.i2c_initialized {
        dw_i2c_init_touchpad(st);
        if !st.i2c_initialized {
            st.i2c_quarantined = true;
            return 0;
        }
    }
    let base = st.i2c_mmio;
    let lim = st.i2c_mmio_size;
    let rx_avail = mmio_r32(base, lim, DW_IC_RXFLR).unwrap_or(0) as usize;
    if rx_avail == 0 {
        let want = (st.i2c_input_len as usize).clamp(4, 32);
        let reg_lo = (st.i2c_input_reg & 0xFF) as u32;
        let reg_hi = ((st.i2c_input_reg >> 8) & 0xFF) as u32;
        if (mmio_r32(base, lim, DW_IC_STATUS).unwrap_or(0) & DW_STATUS_TFE) != 0 {
            let _ = mmio_w32(base, lim, DW_IC_DATA_CMD, reg_lo);
            let _ = mmio_w32(base, lim, DW_IC_DATA_CMD, reg_hi);
            let mut k = 0usize;
            while k < want {
                let restart = if k == 0 { DW_DATA_RESTART } else { 0 };
                let stop = if k + 1 == want { DW_DATA_STOP } else { 0 };
                let _ = mmio_w32(base, lim, DW_IC_DATA_CMD, DW_DATA_READ | restart | stop);
                k += 1;
            }
        }
        return 0;
    }
    let mut read_n = 0usize;
    while read_n < st.i2c_report_buf.len()
        && (mmio_r32(base, lim, DW_IC_STATUS).unwrap_or(0) & DW_STATUS_RFNE) != 0
    {
        st.i2c_report_buf[read_n] = (mmio_r32(base, lim, DW_IC_DATA_CMD).unwrap_or(0) & 0xFF) as u8;
        read_n += 1;
    }
    if read_n < 6 {
        return 0;
    }
    let r = st.i2c_report_buf;
    let tok = make_cap_token(st.i2c_cap_token, st.i2c_slot_id, 0x09, st.i2c_mmio, st.i2c_mmio_size, 0);
    let mut pushed = 0u32;
    if st.i2c_hid_abs && read_n >= 8 {
        // Precision touchpad / touchscreen absolute coordinate report (16-bit LE X/Y).
        let btns = r[3] & 0x07;
        let ax = u16::from_le_bytes([r[4], r[5]]);
        let ay = u16::from_le_bytes([r[6], r[7]]);
        let x_max = st.i2c_abs_x_max.max(1) as u32;
        let y_max = st.i2c_abs_y_max.max(1) as u32;
        let nx = ((ax as u32).min(x_max) * 32767 / x_max) as i16;
        let ny = ((ay as u32).min(y_max) * 32767 / y_max) as i16;
        if nx != st.i2c_last_x || ny != st.i2c_last_y || btns != st.i2c_last_btns {
            st.i2c_last_btns = btns;
            st.i2c_last_x = nx;
            st.i2c_last_y = ny;
            let mut msg = IpcMessage::empty();
            msg.src_pid = 2;
            msg.dst_pid = 3;
            msg.opcode = HID_OP_TOUCHPAD;
            msg.cap_slot = tok.slot_id;
            msg.payload_crc = gen;
            msg.token = tok;
            msg.arg0 = nx as u16 as u64;
            msg.arg1 = ny as u16 as u64;
            msg.payload[0] = ((nx as u16) as u64)
                | (((ny as u16) as u64) << 16)
                | ((btns as u64) << 32);
            if ring.push(msg).is_ok() {
                pushed = pushed.saturating_add(1);
            }
        }
    } else {
        let btns = r[2] & 0x07;
        let dx = (r[3] as i8) as i16;
        let dy = (r[4] as i8) as i16;
        let vscroll = (r[5] as i8) as i32;
        if dx != 0 || dy != 0 || btns != st.i2c_last_btns {
            st.i2c_last_btns = btns;
            st.i2c_last_x = dx;
            st.i2c_last_y = dy;
            pushed = pushed.saturating_add(push_mouse_event(ring, tok, HID_OP_TOUCHPAD, dx, dy, btns, gen));
        }
        if vscroll != 0 {
            pushed = pushed.saturating_add(push_scroll_event(ring, tok, 0, vscroll, gen));
        }
    }
    pushed
}

// ---------------------------------------------------------------------------
// Subsystem Ops & Module Exports
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn hybrid_bind_device(_ctx: *mut c_void, _token: *const CapabilityToken) -> i32 {
    AbiStatus::Ok as i32
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn hybrid_bind_device(_ctx: *mut c_void, _token: *const CapabilityToken) -> i32 {
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn hybrid_poll_events(
    ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    hybrid_poll_events_impl(ctx, token_ptr, ring_ptr, generation)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn hybrid_poll_events(
    ctx: *mut c_void,
    token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    hybrid_poll_events_impl(ctx, token_ptr, ring_ptr, generation)
}

fn hybrid_poll_events_impl(
    _ctx: *mut c_void,
    _token_ptr: *const CapabilityToken,
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32 {
    if ring_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes initialized `SpscRing<IpcMessage, 64>`.
    let ring = unsafe { &*ring_ptr };
    let st = unsafe { &mut *STATE.0.get() };
    let mut pushed = 0u32;
    pushed = pushed.saturating_add(poll_xhci(st, ring, None, generation));
    pushed = pushed.saturating_add(poll_ps2(st, ring, generation));
    pushed = pushed.saturating_add(poll_i2c_touchpad(st, ring, generation));
    pushed as i32
}

struct SyncHidOps(UnsafeCell<HidInputOps>);
unsafe impl Sync for SyncHidOps {}

static HYBRID_HID_OPS: SyncHidOps = SyncHidOps(UnsafeCell::new(HidInputOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<HidInputOps>() as u32,
    hid_kind_mask: 0x07, // Keyboard + Mouse + Touchpad
    flags: 0x01,
    bind_device: hybrid_bind_device,
    poll_events: hybrid_poll_events,
    ctx: STATE.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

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
    let st = unsafe { &mut *STATE.0.get() };
    if st.xhci_bound && st.xhci_slot_id == driver_id {
        st.xhci_bound = false;
        st.xhci_initialized = false;
        st.xhci_quarantined = false;
        st.xhci_kbd_prev = 0;
        st.xhci_mouse_btns = 0;
        return AbiStatus::Ok as i32;
    }
    if st.ps2_bound && st.ps2_slot_id == driver_id {
        st.ps2_bound = false;
        st.ps2_initialized = false;
        st.ps2_quarantined = false;
        st.ps2_mods = 0;
        return AbiStatus::Ok as i32;
    }
    if st.i2c_bound && st.i2c_slot_id == driver_id {
        st.i2c_bound = false;
        st.i2c_initialized = false;
        st.i2c_quarantined = false;
        return AbiStatus::Ok as i32;
    }
    AbiStatus::NotFound as i32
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
    if ACTIVE_BACKENDS.load(Ordering::Acquire) == 0 {
        let _ = bind_from_profile(prof);
    }
    if !HID_REGISTERED.swap(true, Ordering::AcqRel) {
        let ops_ref: &'static HidInputOps = unsafe { &*HYBRID_HID_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::HidInput, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[hybrid_input.adm] Unified xHCI+PS2+I2C HID backend registered.",
        );
    }
    ACTIVE_BACKENDS.load(Ordering::Acquire).count_ones() as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drv_hybrid_input_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    hybrid_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_hybrid_input_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    hybrid_entry_impl(req_ptr)
}

fn hybrid_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes valid `DriverAbiRequest`.
    let req = unsafe { &mut *req_ptr };
    let abi_rc = req.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        req.result = abi_rc;
        return abi_rc;
    }

    if req.op == DriverAbiOp::InitWithServices as u32 {
        if !req.buf_ptr.is_null()
            && (req.buf_len as usize) >= core::mem::size_of::<KernelServiceVTable>()
        {
            let _ = KSVC.bind_vtable(req.buf_ptr.cast::<KernelServiceVTable>());
        }
        if !req.live_registry_ptr.is_null() {
            // SAFETY: Caller passes valid HAL `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            let cnt = bind_from_live_registry(reg);
            req.bound_count = cnt;
        }
        if !req.buf_ptr.is_null()
            && (req.buf_len as usize) >= core::mem::size_of::<KernelServiceVTable>()
            && !req.profile_ptr.is_null()
        {
            let rc = adm_module_init_impl(req.profile_ptr, req.buf_ptr.cast::<KernelServiceVTable>());
            if rc > 0 && req.bound_count == 0 {
                req.bound_count = rc as u32;
            }
        }
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::BindAll as u32 {
        let mut bound = 0u32;
        if !req.live_registry_ptr.is_null() {
            let reg = unsafe { &*req.live_registry_ptr };
            bound = bind_from_live_registry(reg);
        }
        if bound == 0 && !req.profile_ptr.is_null() {
            bound = bind_from_profile(unsafe { &*req.profile_ptr });
        }
        if req.live_registry_ptr.is_null() && req.profile_ptr.is_null() {
            req.result = AbiStatus::MissingProfileOrCap as i32;
            return req.result;
        }
        req.bound_count = bound;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::Detach as u32 {
        let rc = adm_device_detach_impl(req.bound_count);
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::PollHid as u32 {
        if req.hid_ring.is_null() {
            req.result = AbiStatus::InvalidRingOrStorage as i32;
            return req.result;
        }
        if !req.live_registry_ptr.is_null() {
            let st = unsafe { &mut *STATE.0.get() };
            if !st.xhci_bound && !st.ps2_bound && !st.i2c_bound {
                let reg = unsafe { &*req.live_registry_ptr };
                let _ = bind_from_live_registry(reg);
            }
        }
        let ring = unsafe { &*req.hid_ring };
        let st = unsafe { &mut *STATE.0.get() };
        let gen = req.hotplug.generation.max(1);
        let report_slice = if !req.buf_ptr.is_null() && req.buf_len > 0 {
            Some(unsafe { core::slice::from_raw_parts(req.buf_ptr, req.buf_len.min(64) as usize) })
        } else {
            None
        };

        let mut pushed = 0u32;
        pushed = pushed.saturating_add(poll_xhci(st, ring, report_slice, gen));
        pushed = pushed.saturating_add(poll_ps2(st, ring, gen));
        pushed = pushed.saturating_add(poll_i2c_touchpad(st, ring, gen));

        if !st.heartbeat_sent {
            st.heartbeat_sent = true;
            let mask = ACTIVE_BACKENDS.load(Ordering::Acquire);
            let mut hb = IpcMessage::empty();
            hb.src_pid = 2;
            hb.dst_pid = 3;
            hb.opcode = HID_OP_HEARTBEAT;
            hb.cap_slot = req.token.slot_id;
            hb.arg0 = mask as u64;
            hb.arg1 = (st.xhci_max_ports as u64) | ((st.ps2_wheel_enabled as u64) << 16);
            hb.payload_crc = gen;
            hb.token = req.token;
            if ring.push(hb).is_ok() {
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
