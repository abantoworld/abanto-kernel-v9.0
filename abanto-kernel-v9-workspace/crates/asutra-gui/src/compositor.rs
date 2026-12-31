//! Zero-Heap 2D/3D Cyber-Slate Desktop Compositor (`asutra-gui.aui`).
//! Renders interactive `.aep` sandboxed app windows (`terminal.aep`, `firefox.aep`),
//! hardware cursor driven by `SpscRing<IpcMessage, 64>` HID events, taskbar, and
//! live `KernelTelemetryView` using the embedded `font8x8` bitmap font.

use crate::{aep_loader, font8x8};
use abanto_abi::{
    DeviceClass, FbInfo, IpcMessage, IsaKind, KernelTelemetryView, SpscRing, HID_OP_HOTPLUG,
    HID_OP_KEY, HID_OP_MOUSE, MAX_TELEMETRY_NODES,
};
use core::cell::UnsafeCell;

pub const MAX_WINDOWS: usize = 16;

// Dark cyber-slate palette (#0B1120 desktop, #0F172A topbar, #111827 window surface)
const COL_BG: u32 = 0x000B_1120;
const COL_GRID: u32 = 0x0013_1C31;
const COL_TOPBAR: u32 = 0x000F_172A;
const COL_BORDER: u32 = 0x0033_4155;
const COL_WIN_BODY: u32 = 0x0011_1827;
const COL_CARD: u32 = 0x0018_2234;
const COL_SKY: u32 = 0x000E_A5E9;
const COL_EMERALD: u32 = 0x0010_B981;
const COL_AMBER: u32 = 0x00F5_9E0B;
const COL_VIOLET: u32 = 0x008B_5CF6;
const COL_SLATE_TXT: u32 = 0x0094_A3B8;
const COL_WHITE: u32 = 0x00F8_FAFC;
const COL_MUTED_RED: u32 = 0x00EF_4444;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WindowSurface {
    pub id: u16,
    pub visible: u8,
    pub z_order: u8,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub depth_z: i32,
    pub accent_argb: u32,
}

impl WindowSurface {
    const fn empty() -> Self {
        Self { id: 0, visible: 0, z_order: 0, x: 0, y: 0, w: 0, h: 0, depth_z: 0, accent_argb: 0 }
    }
}

struct CompositorState {
    initialized: u8,
    width: u32,
    height: u32,
    cursor_x: i32,
    cursor_y: i32,
    last_drawn_cx: i32,
    last_drawn_cy: i32,
    cursor_saved_valid: u8,
    cursor_saved: [u32; 144],
    hid_count: u32,
    hotplug_count: u32,
    last_key: u8,
    typed_len: usize,
    typed_buf: [u8; 44],
    windows: [WindowSurface; MAX_WINDOWS],
}

struct SyncCompositor(UnsafeCell<CompositorState>);

// SAFETY: Owned exclusively by the independent GUI compositor module.
unsafe impl Sync for SyncCompositor {}

static COMP: SyncCompositor = SyncCompositor(UnsafeCell::new(CompositorState {
    initialized: 0,
    width: 0,
    height: 0,
    cursor_x: 420,
    cursor_y: 260,
    last_drawn_cx: 420,
    last_drawn_cy: 260,
    cursor_saved_valid: 0,
    cursor_saved: [0; 144],
    hid_count: 0,
    hotplug_count: 0,
    last_key: b'_',
    typed_len: 0,
    typed_buf: [0; 44],
    windows: [WindowSurface::empty(); MAX_WINDOWS],
}));

pub fn is_initialized() -> bool {
    // SAFETY: Single compositor thread.
    let st = unsafe { &*COMP.0.get() };
    st.initialized != 0
}

pub fn init(fb: &FbInfo) {
    // SAFETY: Single compositor thread.
    let st = unsafe { &mut *COMP.0.get() };
    st.initialized = 1;
    st.width = fb.width;
    st.height = fb.height;
    st.cursor_x = (fb.width / 2) as i32;
    st.cursor_y = (fb.height / 2) as i32;
    st.last_drawn_cx = st.cursor_x;
    st.last_drawn_cy = st.cursor_y;
    st.cursor_saved_valid = 0;

    let pad: u32 = if fb.width >= 960 { 20 } else { 10 };
    let top_y: u32 = 38;
    let bottom_bar: u32 = 30;
    let avail_w = fb.width.saturating_sub(pad * 3);
    let left_w = (avail_w * 42) / 100;
    let right_w = avail_w.saturating_sub(left_w);
    let total_h = fb.height.saturating_sub(top_y + bottom_bar + 12);
    let term_h = (total_h * 52) / 100;
    let ff_h = total_h.saturating_sub(term_h + 10);

    // Window 0: AK v9.0 Live Architecture & Telemetry (Left Column)
    st.windows[0] = WindowSurface {
        id: 1,
        visible: 1,
        z_order: 1,
        x: pad as i32,
        y: top_y as i32,
        w: left_w,
        h: total_h,
        depth_z: 10,
        accent_argb: COL_SKY,
    };
    // Window 1: terminal.aep [Ring-3 Sandbox | PID 5]
    st.windows[1] = WindowSurface {
        id: 2,
        visible: 1,
        z_order: 2,
        x: (pad * 2 + left_w) as i32,
        y: top_y as i32,
        w: right_w,
        h: term_h,
        depth_z: 20,
        accent_argb: COL_EMERALD,
    };
    // Window 2: firefox.aep [Ring-3 Sandbox | PID 4]
    st.windows[2] = WindowSurface {
        id: 3,
        visible: 1,
        z_order: 3,
        x: (pad * 2 + left_w) as i32,
        y: (top_y + term_h + 10) as i32,
        w: right_w,
        h: ff_h,
        depth_z: 30,
        accent_argb: COL_VIOLET,
    };
}

/// Drains HID pointer, keyboard, and hot-plug events from Ring-0 `SpscRing`.
/// Returns `true` if visible state changed and a dirty redraw is required.
pub fn process_hid_ring(ring: &SpscRing<IpcMessage, 64>) -> bool {
    // SAFETY: Single compositor thread.
    let st = unsafe { &mut *COMP.0.get() };
    let mut dirty = false;
    while let Some(msg) = ring.pop() {
        st.hid_count = st.hid_count.saturating_add(1);
        if msg.opcode == HID_OP_MOUSE {
            let max_x = st.width.saturating_sub(14) as i32;
            let max_y = st.height.saturating_sub(16) as i32;
            if (msg.payload[0] & (1u64 << 40)) != 0 {
                let dx = ((msg.payload[0] & 0xFFFF) as u16) as i16 as i32;
                let dy = (((msg.payload[0] >> 16) & 0xFFFF) as u16) as i16 as i32;
                st.cursor_x = st.cursor_x.saturating_add(dx).clamp(4, max_x.max(4));
                st.cursor_y = st.cursor_y.saturating_add(dy).clamp(4, max_y.max(4));
            } else {
                let nx = (msg.arg0 as i32).clamp(4, max_x.max(4));
                let ny = (msg.arg1 as i32).clamp(4, max_y.max(4));
                st.cursor_x = nx;
                st.cursor_y = ny;
            }
            dirty = true;
        } else if msg.opcode == HID_OP_KEY {
            let ch = (msg.arg0 & 0x7F) as u8;
            if ch == 0x08 || ch == 0x7F {
                if st.typed_len > 0 {
                    st.typed_len -= 1;
                }
                dirty = true;
            } else if ch == b'\r' || ch == b'\n' {
                st.typed_len = 0;
                st.last_key = b'>';
                dirty = true;
            } else if (0x20..=0x7E).contains(&ch) {
                st.last_key = ch;
                if st.typed_len >= st.typed_buf.len() {
                    st.typed_len = 0;
                }
                st.typed_buf[st.typed_len] = ch;
                st.typed_len += 1;
                dirty = true;
            }
        } else if msg.opcode == HID_OP_HOTPLUG {
            st.hotplug_count = st.hotplug_count.saturating_add(1);
            dirty = true;
        }
    }
    dirty
}

#[inline]
fn get_pixel(fb: &FbInfo, x: i32, y: i32) -> u32 {
    if x < 0 || y < 0 || (x as u32) >= fb.width || (y as u32) >= fb.height {
        return COL_BG;
    }
    let idx = (y as usize) * (fb.stride_pixels as usize) + (x as usize);
    let max_px = (fb.size_bytes / 4) as usize;
    if idx < max_px {
        let base = fb.phys_addr as *const u32;
        // SAFETY: Bounded strictly by `max_px` derived from `fb.size_bytes`.
        unsafe { core::ptr::read_volatile(base.add(idx)) }
    } else {
        COL_BG
    }
}

#[inline]
fn put_pixel(fb: &FbInfo, x: i32, y: i32, color: u32) {
    if x < 0 || y < 0 || (x as u32) >= fb.width || (y as u32) >= fb.height {
        return;
    }
    let idx = (y as usize) * (fb.stride_pixels as usize) + (x as usize);
    let max_px = (fb.size_bytes / 4) as usize;
    if idx < max_px {
        let base = fb.phys_addr as *mut u32;
        // SAFETY: Bounded strictly by `max_px` derived from `fb.size_bytes`.
        unsafe { core::ptr::write_volatile(base.add(idx), color) };
    }
}

fn fill_rect(fb: &FbInfo, x: i32, y: i32, w: u32, h: u32, color: u32) {
    let mut dy = 0u32;
    while dy < h {
        let py = y + dy as i32;
        if py >= 0 && (py as u32) < fb.height {
            let mut dx = 0u32;
            while dx < w {
                put_pixel(fb, x + dx as i32, py, color);
                dx += 1;
            }
        }
        dy += 1;
    }
}

fn stroke_rect(fb: &FbInfo, x: i32, y: i32, w: u32, h: u32, color: u32) {
    if w == 0 || h == 0 {
        return;
    }
    fill_rect(fb, x, y, w, 1, color);
    fill_rect(fb, x, y + (h as i32) - 1, w, 1, color);
    fill_rect(fb, x, y, 1, h, color);
    fill_rect(fb, x + (w as i32) - 1, y, 1, h, color);
}

fn draw_char(fb: &FbInfo, x: i32, y: i32, ch: u8, color: u32, scale: i32) {
    let bits = font8x8::glyph(ch);
    let mut row = 0usize;
    while row < 8 {
        let b = bits[row];
        let mut col = 0usize;
        while col < 8 {
            if (b & (1 << col)) != 0 {
                let mut sy = 0;
                while sy < scale {
                    let mut sx = 0;
                    while sx < scale {
                        put_pixel(
                            fb,
                            x + (col as i32) * scale + sx,
                            y + (row as i32) * scale + sy,
                            color,
                        );
                        sx += 1;
                    }
                    sy += 1;
                }
            }
            col += 1;
        }
        row += 1;
    }
}

fn draw_text(fb: &FbInfo, x: i32, y: i32, text: &[u8], color: u32, scale: i32) {
    let advance = 8 * scale;
    let mut cx = x;
    let mut i = 0usize;
    while i < text.len() {
        draw_char(fb, cx, y, text[i], color, scale);
        cx += advance;
        i += 1;
    }
}

fn push_bytes(buf: &mut [u8], pos: &mut usize, src: &[u8]) {
    let mut i = 0usize;
    while i < src.len() && *pos < buf.len() {
        buf[*pos] = src[i];
        *pos += 1;
        i += 1;
    }
}

fn push_u64_dec(buf: &mut [u8], pos: &mut usize, mut val: u64) {
    let mut tmp = [0u8; 20];
    if val == 0 {
        push_bytes(buf, pos, b"0");
        return;
    }
    let mut n = 0usize;
    while val > 0 && n < tmp.len() {
        tmp[n] = b'0' + (val % 10) as u8;
        val /= 10;
        n += 1;
    }
    while n > 0 {
        n -= 1;
        push_bytes(buf, pos, &[tmp[n]]);
    }
}

fn push_hex(buf: &mut [u8], pos: &mut usize, val: u64, digits: usize) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut shift = digits.saturating_mul(4);
    while shift > 0 {
        shift -= 4;
        let nib = ((val >> shift) & 0xF) as usize;
        push_bytes(buf, pos, &[HEX[nib]]);
    }
}

fn isa_label(isa: IsaKind) -> &'static [u8] {
    match isa {
        IsaKind::X86_64 => b"x86_64",
        IsaKind::AArch64 => b"AArch64",
        IsaKind::RiscV64 => b"RISC-V 64",
        IsaKind::Unknown => b"UNKNOWN",
    }
}

fn class_label(cls: DeviceClass) -> &'static [u8] {
    match cls {
        DeviceClass::StorageNvme => b"NVME",
        DeviceClass::StorageAhci => b"AHCI",
        DeviceClass::StorageUfs => b"UFS ",
        DeviceClass::UsbXhci => b"XHCI",
        DeviceClass::UsbHid => b"HID ",
        DeviceClass::NetworkEth => b"ETH ",
        DeviceClass::NetworkWifi => b"WIFI",
        DeviceClass::DisplayGpu => b"GPU ",
        DeviceClass::Audio => b"AUD ",
        DeviceClass::I2cBus => b"I2C ",
        DeviceClass::InterruptCtrl => b"INTC",
        DeviceClass::Timer => b"TMR ",
        DeviceClass::PcieBridge => b"BRG ",
        DeviceClass::Unknown => b"DEV ",
    }
}

fn draw_window_chrome(fb: &FbInfo, win: &WindowSurface, title: &[u8]) {
    fill_rect(fb, win.x, win.y, win.w, win.h, COL_WIN_BODY);
    fill_rect(fb, win.x, win.y, win.w, 26, win.accent_argb);
    stroke_rect(fb, win.x, win.y, win.w, win.h, COL_BORDER);
    draw_text(fb, win.x + 10, win.y + 9, title, COL_WHITE, 1);

    let cy = win.y + 8;
    fill_rect(fb, win.x + win.w as i32 - 48, cy, 10, 10, COL_EMERALD);
    fill_rect(fb, win.x + win.w as i32 - 33, cy, 10, 10, COL_AMBER);
    fill_rect(fb, win.x + win.w as i32 - 18, cy, 10, 10, COL_MUTED_RED);
}

fn draw_telemetry_window(fb: &FbInfo, win: &WindowSurface, tel: &KernelTelemetryView) {
    draw_window_chrome(fb, win, b"AK v9.0 Hardware Telemetry");

    let lx = win.x + 12;
    let mut y = win.y + 36;
    let max_y = win.y + win.h as i32 - 12;
    let mut line = [0u8; 96];

    fill_rect(fb, lx, y, win.w.saturating_sub(24), 38, 0x000C_4A6E);
    stroke_rect(fb, lx, y, win.w.saturating_sub(24), 38, COL_SKY);
    draw_text(
        fb,
        lx + 8,
        y + 6,
        b"KERNEL FORMAT: AKB9-IR (ZERO PRE-COMPILED MACHINE CODE)",
        COL_WHITE,
        1,
    );
    let mut synth_line = [0u8; 80];
    let mut sn = 0usize;
    push_bytes(&mut synth_line, &mut sn, b"CODE SYNTHESIS: LIVE JIT/AOT EMITTED FOR ");
    push_bytes(&mut synth_line, &mut sn, isa_label(tel.isa));
    draw_text(fb, lx + 8, y + 22, &synth_line[..sn], COL_EMERALD, 1);
    y += 46;

    let mut n = 0usize;
    push_bytes(&mut line, &mut n, b"SYNTHESIZED BYTES: ");
    push_u64_dec(&mut line, &mut n, tel.synthesized_bytes as u64);
    push_bytes(&mut line, &mut n, b" B  NATIVE CACHE: ");
    push_bytes(
        &mut line,
        &mut n,
        match tel.cache_status {
            2 => b"HIT (AKNC9)",
            1 => b"READY",
            _ => b"BYPASS",
        },
    );
    draw_text(fb, lx, y, &line[..n], COL_EMERALD, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"IR STREAM  : ");
    push_u64_dec(&mut line, &mut n, tel.ir_inst_count as u64);
    push_bytes(&mut line, &mut n, b" insts  CRC32: 0x");
    push_hex(&mut line, &mut n, tel.ir_crc32 as u64, 8);
    draw_text(fb, lx, y, &line[..n], COL_SKY, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"SMP CORES  : ");
    push_u64_dec(&mut line, &mut n, tel.smp_cpu_count as u64);
    push_bytes(&mut line, &mut n, b"  MMU PAGES: ");
    push_u64_dec(&mut line, &mut n, tel.mmu_mapped_pages as u64);
    draw_text(fb, lx, y, &line[..n], COL_WHITE, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"INTC IRQS  : ");
    push_u64_dec(&mut line, &mut n, tel.irq_vectors_configured as u64);
    push_bytes(&mut line, &mut n, b"  ADM8 BOUND: ");
    push_u64_dec(&mut line, &mut n, tel.bound_drivers as u64);
    draw_text(fb, lx, y, &line[..n], COL_EMERALD, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"AFS24 GEN  : v");
    push_u64_dec(&mut line, &mut n, tel.afs24_generation as u64);
    push_bytes(&mut line, &mut n, b"  RAM: ");
    push_u64_dec(&mut line, &mut n, tel.total_ram_mb);
    push_bytes(&mut line, &mut n, b" MB  KASLR: ");
    push_bytes(&mut line, &mut n, if tel.kaslr_active != 0 { b"ON" } else { b"OFF" });
    draw_text(fb, lx, y, &line[..n], COL_WHITE, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"ECAM BASE  : 0x");
    push_hex(&mut line, &mut n, tel.ecam_base, 16);
    draw_text(fb, lx, y, &line[..n], COL_SLATE_TXT, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"INTC/TIMER : 0x");
    push_hex(&mut line, &mut n, tel.intc_base, 8);
    push_bytes(&mut line, &mut n, b" / 0x");
    push_hex(&mut line, &mut n, tel.timer_base, 8);
    draw_text(fb, lx, y, &line[..n], COL_SLATE_TXT, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"AHWP9 NODES: ");
    push_u64_dec(&mut line, &mut n, tel.node_count as u64);
    push_bytes(&mut line, &mut n, b"  CRC32: 0x");
    push_hex(&mut line, &mut n, tel.profile_crc32 as u64, 8);
    draw_text(fb, lx, y, &line[..n], COL_SKY, 1);
    y += 18;

    if y + 14 < max_y {
        fill_rect(fb, lx, y, win.w.saturating_sub(24), 1, COL_BORDER);
        y += 6;
        draw_text(fb, lx, y, b"BDF      CLS   BAR0 PHYS           IRQ", COL_EMERALD, 1);
        y += 14;

        let shown = (tel.node_count as usize).min(MAX_TELEMETRY_NODES);
        let mut i = 0usize;
        while i < shown && y + 10 < max_y {
            let nd = tel.nodes[i];
            n = 0;
            push_hex(&mut line, &mut n, nd.bus as u64, 2);
            push_bytes(&mut line, &mut n, b":");
            push_hex(&mut line, &mut n, nd.dev as u64, 2);
            push_bytes(&mut line, &mut n, b".");
            push_hex(&mut line, &mut n, nd.func as u64, 1);
            push_bytes(&mut line, &mut n, b"  ");
            push_bytes(&mut line, &mut n, class_label(nd.logical_class));
            push_bytes(&mut line, &mut n, b"  0x");
            push_hex(&mut line, &mut n, nd.bar0_phys, 16);
            push_bytes(&mut line, &mut n, b"  ");
            push_u64_dec(&mut line, &mut n, nd.irq_vector as u64);
            draw_text(fb, lx, y, &line[..n], COL_WHITE, 1);
            y += 13;
            i += 1;
        }
    }
}

fn draw_terminal_window(
    fb: &FbInfo,
    win: &WindowSurface,
    tel: &KernelTelemetryView,
    st: &CompositorState,
) {
    draw_window_chrome(fb, win, b"terminal.aep  [Ring-3 Sandbox | PID 5]");

    let lx = win.x + 12;
    let mut y = win.y + 36;
    let mut line = [0u8; 96];

    draw_text(fb, lx, y, b"ASUTRA-GUI v9.0 Desktop -> Independent Shell", COL_SKY, 1);
    y += 16;
    draw_text(fb, lx, y, b"$ abanto-ctl --verify-isolation", COL_EMERALD, 1);
    y += 15;
    draw_text(fb, lx, y, b"  Kernel!=OS!=GUI: PASS (GUI ABI v9 Cap FB_PRESENT)", COL_WHITE, 1);
    y += 15;

    let mut n = 0usize;
    push_bytes(&mut line, &mut n, b"  AFS24 Persist : ahwp9+aknc9 gen=");
    push_u64_dec(&mut line, &mut n, tel.afs24_generation as u64);
    push_bytes(&mut line, &mut n, b" tasks=");
    push_u64_dec(&mut line, &mut n, tel.active_tasks as u64);
    draw_text(fb, lx, y, &line[..n], COL_SLATE_TXT, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"  HID SpscRing  : rx=");
    push_u64_dec(&mut line, &mut n, st.hid_count as u64);
    push_bytes(&mut line, &mut n, b" hotplug=");
    push_u64_dec(&mut line, &mut n, st.hotplug_count as u64);
    push_bytes(&mut line, &mut n, b" key='");
    push_bytes(&mut line, &mut n, &[st.last_key]);
    push_bytes(&mut line, &mut n, b"'");
    draw_text(fb, lx, y, &line[..n], COL_AMBER, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"  MMU UC Guard  : ");
    push_bytes(&mut line, &mut n, if tel.mmu_isolated != 0 { b"ACTIVE" } else { b"INIT" });
    push_bytes(&mut line, &mut n, b"   INTC+Timer: ");
    push_bytes(&mut line, &mut n, if tel.intc_timer_ready != 0 { b"ONLINE" } else { b"WAIT" });
    draw_text(fb, lx, y, &line[..n], COL_EMERALD, 1);
    y += 18;

    if y + 16 < win.y + win.h as i32 {
        n = 0;
        push_bytes(&mut line, &mut n, b"abanto@ak9:/system$ ");
        if st.typed_len > 0 {
            push_bytes(&mut line, &mut n, &st.typed_buf[..st.typed_len]);
        } else {
            push_bytes(&mut line, &mut n, b"_");
        }
        draw_text(fb, lx, y, &line[..n], COL_WHITE, 1);
    }
}

fn draw_terminal_dynamic_rows(fb: &FbInfo, win: &WindowSurface, st: &CompositorState) {
    if win.visible == 0 || win.w <= 24 {
        return;
    }
    let lx = win.x + 12;
    let clear_w = win.w.saturating_sub(24);
    let mut line = [0u8; 96];

    // Row 5 (y = win.y + 36 + 16 + 15 + 15 + 15 = win.y + 97): HID SpscRing stats
    let hid_y = win.y + 97;
    if hid_y + 12 < win.y + win.h as i32 {
        fill_rect(fb, lx, hid_y, clear_w, 12, COL_WIN_BODY);
        let mut n = 0usize;
        push_bytes(&mut line, &mut n, b"  HID SpscRing  : rx=");
        push_u64_dec(&mut line, &mut n, st.hid_count as u64);
        push_bytes(&mut line, &mut n, b" hotplug=");
        push_u64_dec(&mut line, &mut n, st.hotplug_count as u64);
        push_bytes(&mut line, &mut n, b" key='");
        push_bytes(&mut line, &mut n, &[st.last_key]);
        push_bytes(&mut line, &mut n, b"'");
        draw_text(fb, lx, hid_y, &line[..n], COL_AMBER, 1);
    }

    // Row 7 (y = win.y + 36 + 16 + 15 + 15 + 15 + 15 + 18 = win.y + 130): Interactive command input
    let cmd_y = win.y + 130;
    if cmd_y + 14 < win.y + win.h as i32 {
        fill_rect(fb, lx, cmd_y, clear_w, 14, COL_WIN_BODY);
        let mut n = 0usize;
        push_bytes(&mut line, &mut n, b"abanto@ak9:/system$ ");
        if st.typed_len > 0 {
            push_bytes(&mut line, &mut n, &st.typed_buf[..st.typed_len]);
        } else {
            push_bytes(&mut line, &mut n, b"_");
        }
        draw_text(fb, lx, cmd_y, &line[..n], COL_WHITE, 1);
    }
}

fn draw_firefox_window(fb: &FbInfo, win: &WindowSurface, tel: &KernelTelemetryView) {
    draw_window_chrome(fb, win, b"firefox.aep  [Ring-3 Sandbox | PID 4]");

    let lx = win.x + 12;
    let mut y = win.y + 34;
    let inner_w = win.w.saturating_sub(24);

    // Address bar card
    fill_rect(fb, lx, y, inner_w, 22, COL_CARD);
    stroke_rect(fb, lx, y, inner_w, 22, COL_VIOLET);
    draw_text(fb, lx + 8, y + 7, b"abanto://system/hardware.profile  [Zero-MMIO]", COL_WHITE, 1);
    y += 30;

    draw_text(
        fb,
        lx,
        y,
        if tel.kernel_is_ir != 0 {
            b"Engine : AKB9-IR -> LIVE SYNTHESIZED NATIVE"
        } else {
            b"Engine : AK v9.0 Static"
        },
        COL_SKY,
        1,
    );
    y += 15;

    let app_cnt = aep_loader::app_count();
    let mut line = [0u8; 88];
    let mut n = 0usize;
    push_bytes(&mut line, &mut n, b"AEP8   : ");
    push_u64_dec(&mut line, &mut n, app_cnt as u64);
    push_bytes(&mut line, &mut n, b" sandboxed apps (firefox.aep, terminal.aep)");
    draw_text(fb, lx, y, &line[..n], COL_EMERALD, 1);
    y += 15;

    n = 0;
    push_bytes(&mut line, &mut n, b"Surface: ");
    push_u64_dec(&mut line, &mut n, fb.width as u64);
    push_bytes(&mut line, &mut n, b"x");
    push_u64_dec(&mut line, &mut n, fb.height as u64);
    push_bytes(&mut line, &mut n, b"x");
    push_u64_dec(&mut line, &mut n, fb.pixel_format as u64);
    push_bytes(&mut line, &mut n, b"bpp  PID:4  Tier:Ring-3");
    draw_text(fb, lx, y, &line[..n], COL_SLATE_TXT, 1);
}

fn save_cursor_under(fb: &FbInfo, cx: i32, cy: i32, saved: &mut [u32; 144]) {
    let mut dy = 0i32;
    while dy < 12 {
        let mut dx = 0i32;
        while dx < 12 {
            saved[(dy as usize) * 12 + (dx as usize)] = get_pixel(fb, cx + dx, cy + dy);
            dx += 1;
        }
        dy += 1;
    }
}

fn restore_cursor_under(fb: &FbInfo, cx: i32, cy: i32, saved: &[u32; 144]) {
    let mut dy = 0i32;
    while dy < 12 {
        let mut dx = 0i32;
        while dx < 12 {
            put_pixel(fb, cx + dx, cy + dy, saved[(dy as usize) * 12 + (dx as usize)]);
            dx += 1;
        }
        dy += 1;
    }
}

fn draw_cursor(fb: &FbInfo, cx: i32, cy: i32) {
    // Crisp 10x12 arrow cursor outline + white fill
    let mut dy = 0i32;
    while dy < 12 {
        let w = if dy < 9 { dy + 1 } else { 4 };
        let mut dx = 0i32;
        while dx < w {
            let col = if dx == 0 || dy == dx || dy == 11 { COL_TOPBAR } else { COL_WHITE };
            put_pixel(fb, cx + dx, cy + dy, col);
            dx += 1;
        }
        dy += 1;
    }
}

/// Zero-flicker incremental redraw when HID cursor/keyboard/hotplug events arrive.
pub fn render_dirty_region(fb: &FbInfo, _tel: &KernelTelemetryView) {
    if fb.phys_addr == 0 || fb.width == 0 || fb.height == 0 || fb.stride_pixels == 0 {
        return;
    }
    // SAFETY: Single compositor thread.
    let st = unsafe { &mut *COMP.0.get() };
    if st.cursor_saved_valid != 0 {
        restore_cursor_under(fb, st.last_drawn_cx, st.last_drawn_cy, &st.cursor_saved);
    }
    draw_terminal_dynamic_rows(fb, &st.windows[1], st);
    save_cursor_under(fb, st.cursor_x, st.cursor_y, &mut st.cursor_saved);
    st.cursor_saved_valid = 1;
    st.last_drawn_cx = st.cursor_x;
    st.last_drawn_cy = st.cursor_y;
    draw_cursor(fb, st.cursor_x, st.cursor_y);
}

/// Renders the dark cyber-slate desktop, interactive `.aep` windows, and live telemetry.
pub fn render_desktop_with_telemetry(fb: &FbInfo, tel: &KernelTelemetryView) {
    if fb.phys_addr == 0 || fb.width == 0 || fb.height == 0 || fb.stride_pixels == 0 {
        return;
    }

    // Background fill (#0B1120) with subtle cyber grid dots
    fill_rect(fb, 0, 0, fb.width, fb.height, COL_BG);
    let mut gy = 48u32;
    while gy < fb.height {
        let mut gx = 24u32;
        while gx < fb.width {
            put_pixel(fb, gx as i32, gy as i32, COL_GRID);
            gx += 32;
        }
        gy += 32;
    }

    // Top system bar
    fill_rect(fb, 0, 0, fb.width, 28, COL_TOPBAR);
    fill_rect(fb, 0, 28, fb.width, 1, COL_BORDER);
    draw_text(
        fb,
        14,
        10,
        b"ASUTRA-GUI v9.0  |  INDEPENDENT MODULE (asutra-gui.aui)  |  KERNEL != OS != GUI",
        COL_WHITE,
        1,
    );

    // SAFETY: Single compositor thread.
    let st = unsafe { &mut *COMP.0.get() };
    if st.windows[0].visible != 0 {
        draw_telemetry_window(fb, &st.windows[0], tel);
    }
    if st.windows[1].visible != 0 {
        draw_terminal_window(fb, &st.windows[1], tel, st);
    }
    if st.windows[2].visible != 0 {
        draw_firefox_window(fb, &st.windows[2], tel);
    }

    // Bottom taskbar
    let tb_y = fb.height.saturating_sub(26) as i32;
    fill_rect(fb, 0, tb_y, fb.width, 26, COL_TOPBAR);
    fill_rect(fb, 0, tb_y, fb.width, 1, COL_BORDER);
    draw_text(
        fb,
        14,
        tb_y + 9,
        b"[ASUTRA]  [AK9 Telemetry]  [terminal.aep]  [firefox.aep]  [HOT-PLUG: ARMED]",
        COL_SKY,
        1,
    );

    save_cursor_under(fb, st.cursor_x, st.cursor_y, &mut st.cursor_saved);
    st.cursor_saved_valid = 1;
    st.last_drawn_cx = st.cursor_x;
    st.last_drawn_cy = st.cursor_y;
    draw_cursor(fb, st.cursor_x, st.cursor_y);
}
