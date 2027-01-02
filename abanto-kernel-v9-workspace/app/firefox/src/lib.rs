#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Independent Ring-3 Sandboxed Browser Surface Application (`firefox.aep`).
//! Zero heap, zero direct syscalls, zero MMIO, communicates solely via `abanto-abi`.

mod canvas;

use abanto_abi::{
    apm_pack_name24, AbiStatus, Aep8Header, AppAbiOp, AppAbiRequest, AppSurfaceGrant, CapPerm,
    DriverHandle, IpcMessage, IsaKind, KernelTelemetryView, ABANTO_ABI_VERSION, AEP8_MAGIC,
    APM_FLAG_APP, APM_FLAG_CREATE_SHORTCUT, APM_FLAG_DRIVER, APP_IPC_OP_LAUNCH_WIZARD,
    APP_IPC_OP_NAV_URL, INVALID_DRIVER_ID, KEY_EXT_ENTER, KEY_EXT_LEFT, KEY_EXT_RIGHT,
    KEY_NUMPAD_1, KEY_NUMPAD_2, KEY_NUMPAD_3, MAX_DRIVER_SLOTS,
};
use canvas::{draw_text, fill_rect, stroke_rect, valid_surface, FmtLine};
use core::cell::UnsafeCell;
use core::panic::PanicInfo;

#[no_mangle]
#[link_section = ".aep_header"]
pub static AEP8_FIREFOX_HEADER: Aep8Header = Aep8Header {
    magic: AEP8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::IPC_RECV,
    stack_pages: 16,
    entry_offset: 0,
    code_size: 0,
    crc32: 0,
    name: *b"firefox.aep\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
};

#[derive(Clone, Copy)]
struct FfDriverSlot {
    driver_id: u32,
    last_detached_id: u32,
    next_gen: u16,
    class_code: u8,
    active: u8,
}

impl FfDriverSlot {
    const fn empty() -> Self {
        Self {
            driver_id: INVALID_DRIVER_ID,
            last_detached_id: INVALID_DRIVER_ID,
            next_gen: 1,
            class_code: 0,
            active: 0,
        }
    }
}

struct FirefoxState {
    initialized: bool,
    active_tab: u8, // 0=Profile, 1=Drivers, 2=Sandbox
    url: [u8; 44],
    url_len: usize,
    nav_count: u32,
    live_count: u32,
    drivers: [FfDriverSlot; MAX_DRIVER_SLOTS],
}

struct SyncFirefox(UnsafeCell<FirefoxState>);
// SAFETY: Managed sequentially via Ring-3 `abanto_app_firefox_entry`.
unsafe impl Sync for SyncFirefox {}

static FF_STATE: SyncFirefox = SyncFirefox(UnsafeCell::new(FirefoxState {
    initialized: false,
    active_tab: 0,
    url: [0; 44],
    url_len: 0,
    nav_count: 1,
    live_count: 0,
    drivers: [FfDriverSlot::empty(); MAX_DRIVER_SLOTS],
}));

fn set_url(st: &mut FirefoxState, s: &[u8]) {
    let n = s.len().min(st.url.len());
    st.url[..n].copy_from_slice(&s[..n]);
    st.url_len = n;
}

fn isa_label(isa: IsaKind) -> &'static [u8] {
    match isa {
        IsaKind::X86_64 => b"x86_64",
        IsaKind::AArch64 => b"AArch64",
        IsaKind::RiscV64 => b"RISC-V 64",
        IsaKind::Unknown => b"UNKNOWN",
    }
}

fn render_firefox(
    st: &FirefoxState,
    s: &AppSurfaceGrant,
    tel: Option<&KernelTelemetryView>,
) {
    if !valid_surface(s) {
        return;
    }
    let w = s.width as i32;
    let h = s.height as i32;
    fill_rect(s, 0, 0, w, h, 0xFF0F_172A);

    // Tab strip
    fill_rect(s, 0, 0, w, 24, 0xFF1E_1B4B);
    let tabs: [&[u8]; 3] = [b"Profile", b"Drivers", b"Sandbox"];
    let mut tx = 6i32;
    let mut ti = 0usize;
    while ti < 3 {
        let active = st.active_tab as usize == ti;
        let bg = if active { 0xFF4C_1D95 } else { 0xFF1E_293B };
        let bdr = if active { 0xFFC0_84FC } else { 0xFF47_5569 };
        fill_rect(s, tx, 3, 76, 18, bg);
        stroke_rect(s, tx, 3, 76, 18, bdr);
        draw_text(s, tx + 8, 8, tabs[ti], 0xFFF8_FAFC);
        tx += 82;
        ti += 1;
    }

    // URL Bar
    fill_rect(s, 8, 30, w - 16, 22, 0xFF18_2234);
    stroke_rect(s, 8, 30, w - 16, 22, 0xFF8B_5CF6);
    draw_text(s, 14, 37, &st.url[..st.url_len], 0xFFF8_FAFC);

    // Document card
    fill_rect(s, 8, 60, w - 16, h - 68, 0xFF11_1C33);
    stroke_rect(s, 8, 60, w - 16, h - 68, 0xFF33_4155);

    let mut y = 70i32;
    match st.active_tab {
        0 => {
            draw_text(s, 16, y, b"ABANTO v9.0 WebView [Zero-MMIO Ring-3]", 0xFF38_BDF8);
            y += 16;
            if let Some(t) = tel {
                let mut lf = FmtLine::new();
                lf.push_bytes(b"ISA: ");
                lf.push_bytes(isa_label(t.isa));
                lf.push_bytes(b"  RAM: ");
                lf.push_u64(t.total_ram_mb);
                lf.push_bytes(b"MB  SMP: ");
                lf.push_u64(t.smp_cpu_count as u64);
                draw_text(s, 16, y, lf.as_bytes(), 0xFF10_B981);
                y += 14;

                lf = FmtLine::new();
                lf.push_bytes(b"AKB9-IR Synth: ");
                lf.push_u64(t.synthesized_bytes as u64);
                lf.push_bytes(b"B (insts=");
                lf.push_u64(t.ir_inst_count as u64);
                lf.push_bytes(b")");
                draw_text(s, 16, y, lf.as_bytes(), 0xFFE2_E8F0);
            }
        }
        1 => {
            let mut hdr = FmtLine::new();
            hdr.push_bytes(b"Live /driver/*.adm Slots (active=");
            hdr.push_u64(st.live_count as u64);
            hdr.push_bytes(b")");
            draw_text(s, 16, y, hdr.as_bytes(), 0xFF10_B981);
            y += 16;
            if st.live_count > 0 {
                let mut shown = 0usize;
                let mut i = 0usize;
                while i < MAX_DRIVER_SLOTS && shown < 5 {
                    let d = &st.drivers[i];
                    if d.active != 0 {
                        let mut lf = FmtLine::new();
                        lf.push_bytes(b"id=");
                        lf.push_u64(d.driver_id as u64);
                        lf.push_bytes(b" cls=");
                        lf.push_u64(d.class_code as u64);
                        draw_text(s, 16, y, lf.as_bytes(), 0xFFE2_E8F0);
                        y += 14;
                        shown += 1;
                    }
                    i += 1;
                }
            } else {
                draw_text(s, 16, y, b"1. usb_xhci_hid.adm  [USB xHCI Kbd/Mouse]", 0xFFE2_E8F0);
                y += 14;
                draw_text(s, 16, y, b"2. ps2_i8042.adm     [PS/2 Set1 + Wheel]", 0xFFE2_E8F0);
                y += 14;
                draw_text(s, 16, y, b"3. i2c_touchpad.adm  [HID-I2C + 2F Scroll]", 0xFFE2_E8F0);
            }
        }
        _ => {
            draw_text(s, 16, y, b"Sandbox Guarantee: CapPerm::FB_PRESENT", 0xFFC0_84FC);
            y += 16;
            let mut lf = FmtLine::new();
            lf.push_bytes(b"PID=");
            lf.push_u64(s.pid as u64);
            lf.push_bytes(b" Caps=0x");
            lf.push_u64(s.cap.perms as u64);
            lf.push_bytes(b" Navs=");
            lf.push_u64(st.nav_count as u64);
            draw_text(s, 16, y, lf.as_bytes(), 0xFF10_B981);
            y += 14;
            draw_text(s, 16, y, b"Direct kernel/MMIO symbols: 0", 0xFF94_A3B8);
        }
    }
}

fn abanto_app_firefox_entry_impl(req_ptr: *mut AppAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Host supplies a valid `AppAbiRequest` buffer across C ABI.
    let req = unsafe { &mut *req_ptr };
    let abi_rc = req.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        req.result = abi_rc;
        return abi_rc;
    }
    if req.surface.cap.active == 0 || !req.surface.cap.has_perm(CapPerm::FB_PRESENT) {
        req.result = AbiStatus::MissingProfileOrCap as i32;
        return req.result;
    }

    // SAFETY: Single Ring-3 app dispatch context owning `FF_STATE`.
    let st = unsafe { &mut *FF_STATE.0.get() };
    let tel = if req.telemetry.is_null() {
        None
    } else {
        // SAFETY: Host provides valid read-only `KernelTelemetryView`.
        Some(unsafe { &*req.telemetry })
    };

    if !st.initialized || req.op == AppAbiOp::Init as u32 {
        st.initialized = true;
        st.active_tab = 0;
        set_url(st, b"abanto://system/hardware.profile");
    }

    if req.op == AppAbiOp::InputPointer as u32 {
        if (req.pointer_buttons & 1) != 0 && req.pointer_y >= 0 && req.pointer_y <= 24 {
            let new_tab = ((req.pointer_x - 6) / 82).clamp(0, 2) as u8;
            st.active_tab = new_tab;
            st.nav_count = st.nav_count.saturating_add(1);
            match new_tab {
                0 => set_url(st, b"abanto://system/hardware.profile"),
                1 => set_url(st, b"abanto://driver/hid-modules"),
                _ => set_url(st, b"abanto://app/sandbox-audit"),
            }
            if !req.surface.tx_ring.is_null() {
                // SAFETY: Host supplies valid `SpscRing<IpcMessage, 64>` in `tx_ring`.
                let ring = unsafe { &*req.surface.tx_ring };
                let mut msg = IpcMessage::empty();
                msg.src_pid = req.surface.pid;
                msg.dst_pid = 3;
                msg.opcode = APP_IPC_OP_NAV_URL;
                msg.arg0 = new_tab as u64;
                let _ = ring.push(msg);
            }
        } else if (req.pointer_buttons & 1) != 0 && st.active_tab == 1 && req.pointer_y >= 86 && req.pointer_y < 142 {
            let pkg_row = ((req.pointer_y - 86) / 14) as usize;
            let pkg_name: &[u8] = match pkg_row {
                0 => b"usb_xhci_hid.adm",
                1 => b"ps2_i8042.adm",
                2 => b"i2c_touchpad.adm",
                _ => b"terminal.aep",
            };
            let is_app = pkg_row >= 3;
            if !req.surface.tx_ring.is_null() {
                let flags = if is_app { APM_FLAG_APP | APM_FLAG_CREATE_SHORTCUT } else { APM_FLAG_DRIVER };
                let ring = unsafe { &*req.surface.tx_ring };
                let mut msg = IpcMessage::empty();
                msg.src_pid = req.surface.pid;
                msg.dst_pid = 3;
                msg.opcode = APP_IPC_OP_LAUNCH_WIZARD;
                msg.arg0 = (flags as u64) | (24576u64 << 32);
                msg.arg1 = if is_app { 0x0Fu64 } else { 0x07u64 };
                msg.payload = apm_pack_name24(pkg_name);
                msg.token = req.surface.cap;
                let _ = ring.push(msg);
            }
        } else if req.scroll_dy != 0 {
            st.nav_count = st.nav_count.saturating_add(1);
        }
    } else if req.op == AppAbiOp::InputKey as u32 {
        if req.key_char == b'1' || req.ext_keycode == KEY_NUMPAD_1 {
            st.active_tab = 0;
            set_url(st, b"abanto://system/hardware.profile");
        } else if req.key_char == b'2' || req.ext_keycode == KEY_NUMPAD_2 {
            st.active_tab = 1;
            set_url(st, b"abanto://driver/hid-modules");
        } else if req.key_char == b'3' || req.ext_keycode == KEY_NUMPAD_3 {
            st.active_tab = 2;
            set_url(st, b"abanto://app/sandbox-audit");
        } else if req.ext_keycode == KEY_EXT_LEFT {
            st.active_tab = st.active_tab.saturating_sub(1);
            match st.active_tab {
                0 => set_url(st, b"abanto://system/hardware.profile"),
                1 => set_url(st, b"abanto://driver/hid-modules"),
                _ => set_url(st, b"abanto://app/sandbox-audit"),
            }
        } else if req.ext_keycode == KEY_EXT_RIGHT {
            st.active_tab = (st.active_tab + 1).min(2);
            match st.active_tab {
                0 => set_url(st, b"abanto://system/hardware.profile"),
                1 => set_url(st, b"abanto://driver/hid-modules"),
                _ => set_url(st, b"abanto://app/sandbox-audit"),
            }
        } else if req.ext_keycode == KEY_EXT_ENTER && st.active_tab == 1 && !req.surface.tx_ring.is_null() {
            let ring = unsafe { &*req.surface.tx_ring };
            let mut msg = IpcMessage::empty();
            msg.src_pid = req.surface.pid;
            msg.dst_pid = 3;
            msg.opcode = APP_IPC_OP_LAUNCH_WIZARD;
            msg.arg0 = (APM_FLAG_DRIVER as u64) | (20480u64 << 32);
            msg.arg1 = 0x07u64;
            msg.payload = apm_pack_name24(b"usb_xhci_hid.adm");
            msg.token = req.surface.cap;
            let _ = ring.push(msg);
        }
    } else if req.op == AppAbiOp::DeviceHotPlug as u32 {
        let driver_id = req.theme_id;
        let attached = (req.flags & 0xFF) != 0;
        let class_code = ((req.flags >> 8) & 0xFF) as u8;
        let Some(handle) = DriverHandle::from_raw(driver_id) else {
            req.result = AbiStatus::NotFound as i32;
            return req.result;
        };
        let idx = handle.slot_index() as usize;
        if idx >= MAX_DRIVER_SLOTS {
            req.result = AbiStatus::NotFound as i32;
            return req.result;
        }
        if attached {
            if handle.generation() < st.drivers[idx].next_gen {
                req.result = AbiStatus::StaleHandle as i32;
                return req.result;
            }
            if st.drivers[idx].active == 0 {
                st.live_count = st.live_count.saturating_add(1);
            }
            st.drivers[idx].driver_id = driver_id;
            st.drivers[idx].next_gen = handle.generation();
            st.drivers[idx].class_code = class_code;
            st.drivers[idx].active = 1;
        } else {
            let slot = &mut st.drivers[idx];
            if slot.active != 0 && slot.driver_id == driver_id {
                slot.last_detached_id = driver_id;
                slot.next_gen = if handle.generation() == u16::MAX {
                    1
                } else {
                    handle.generation() + 1
                };
                slot.driver_id = INVALID_DRIVER_ID;
                slot.class_code = 0;
                slot.active = 0;
                st.live_count = st.live_count.saturating_sub(1);
            } else {
                req.result = if slot.last_detached_id == driver_id
                    || handle.generation() < slot.next_gen
                    || slot.active != 0
                {
                    AbiStatus::StaleHandle as i32
                } else {
                    AbiStatus::NotFound as i32
                };
                return req.result;
            }
        }
    }

    render_firefox(st, &req.surface, tel);
    req.result = 0;
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_app_firefox_entry(req_ptr: *mut AppAbiRequest) -> i32 {
    abanto_app_firefox_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_app_firefox_entry(req_ptr: *mut AppAbiRequest) -> i32 {
    abanto_app_firefox_entry_impl(req_ptr)
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
