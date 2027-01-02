#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Independent Ring-3 Sandboxed Windows 10-Style Settings Application (`settings.aep`).
//! Zero heap, zero direct syscalls, zero MMIO, communicates solely via `abanto-abi`.
//! Provides a 5-column 13-category home grid with live search filtering, profile banner,
//! quick-status badges, and live sub-pages (System, Devices, Apps, Personalization,
//! Privacy, and all remaining categories).

mod canvas;

use abanto_abi::{
    apm_pack_name24, AbiStatus, Aep8Header, AppAbiOp, AppAbiRequest, AppSurfaceGrant, CapPerm,
    DriverHandle, IpcMessage, IsaKind, KernelTelemetryView, PowerAction, VfsDirSnapshot,
    ABANTO_ABI_VERSION, AEP9_MAGIC, AFS9_SNAP_MAGIC, APM_IPC_OP_LIST, APM_IPC_OP_REMOVE,
    APP_IPC_OP_BG_COLOR, APP_IPC_OP_CAP_TOGGLE, APP_IPC_OP_DRIVER_DISABLE,
    APP_IPC_OP_DRIVER_RELOAD, APP_IPC_OP_THEME_CYCLE, APP_IPC_OP_VFS_SYNC, GUI_IPC_OP_POWER_EVENT,
    INVALID_DRIVER_ID, KEY_EXT_BACKSPACE, KEY_EXT_DELETE, KEY_EXT_ENTER, KEY_EXT_ESC,
    MAX_DRIVER_SLOTS, MAX_TELEMETRY_NODES, MAX_VFS_ENTRIES,
};
use canvas::{
    draw_back_arrow, draw_category_icon, draw_text_fit, fill_circle, fill_rect, fill_rounded_rect,
    stroke_rect, valid_surface, FmtLine,
};
use core::cell::UnsafeCell;
use core::panic::PanicInfo;

#[no_mangle]
#[link_section = ".aep_header"]
pub static AEP9_SETTINGS_HEADER: Aep8Header = Aep8Header {
    magic: AEP9_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::IPC_RECV | CapPerm::FS_READ,
    stack_pages: 12,
    entry_offset: 0,
    code_size: 0,
    crc32: 0,
    name: *b"settings.aep\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
};

const CAT_COUNT: usize = 13;
const GRID_COLS: usize = 5;
const PRIVACY_APP_COUNT: usize = 4;
const MAX_DEV_ROWS: usize = 6;
const MAX_APP_ROWS: usize = 6;

#[derive(Clone, Copy)]
struct CategoryItem {
    id: u8,
    title: &'static [u8],
    sub1: &'static [u8],
    sub2: &'static [u8],
    accent: u32,
}

const CATEGORIES: [CategoryItem; CAT_COUNT] = [
    CategoryItem { id: 0, title: b"System", sub1: b"Display, sound,", sub2: b"notifications, power", accent: 0xFF38_BDF8 },
    CategoryItem { id: 1, title: b"Devices", sub1: b"Bluetooth, printers,", sub2: b"mouse", accent: 0xFF0E_A5E9 },
    CategoryItem { id: 2, title: b"Phone", sub1: b"Link your Android,", sub2: b"iPhone", accent: 0xFF2D_D4BF },
    CategoryItem { id: 3, title: b"Network & Internet", sub1: b"Wi-Fi, airplane mode,", sub2: b"VPN", accent: 0xFF60_A5FA },
    CategoryItem { id: 4, title: b"Personalization", sub1: b"Background, lock", sub2: b"screen, colors", accent: 0xFFC0_84FC },
    CategoryItem { id: 5, title: b"Apps", sub1: b"Uninstall, defaults,", sub2: b"optional features", accent: 0xFF34_D399 },
    CategoryItem { id: 6, title: b"Accounts", sub1: b"Your accounts, email,", sub2: b"sync, work, family", accent: 0xFF81_8CF8 },
    CategoryItem { id: 7, title: b"Time & Language", sub1: b"Speech, region,", sub2: b"date", accent: 0xFF38_BDF8 },
    CategoryItem { id: 8, title: b"Gaming", sub1: b"Game Bar, captures,", sub2: b"Game Mode", accent: 0xFFFB_923C },
    CategoryItem { id: 9, title: b"Ease of Access", sub1: b"Narrator, magnifier,", sub2: b"high contrast", accent: 0xFF2D_D4BF },
    CategoryItem { id: 10, title: b"Search", sub1: b"Find my files,", sub2: b"permissions", accent: 0xFF94_A3B8 },
    CategoryItem { id: 11, title: b"Privacy", sub1: b"Location, camera,", sub2: b"microphone", accent: 0xFFF4_72B6 },
    CategoryItem { id: 12, title: b"Update & Security", sub1: b"Windows/AK Update,", sub2: b"recovery, backup", accent: 0xFF10_B981 },
];

const BG_SWATCHES: [u32; 5] = [
    0xFF0B_1120,
    0xFF11_1C28,
    0xFF1E_1B4B,
    0xFF06_2C30,
    0xFF27_272A,
];

const PRIVACY_APPS: [&[u8]; PRIVACY_APP_COUNT] = [
    b"terminal.aep",
    b"firefox.aep",
    b"filemanager.aep",
    b"settings.aep",
];

#[derive(Clone, Copy)]
struct DriverSlot {
    driver_id: u32,
    class_code: u8,
    active: u8,
    quarantined: u8,
    _pad: u8,
}

impl DriverSlot {
    const fn empty() -> Self {
        Self {
            driver_id: INVALID_DRIVER_ID,
            class_code: 0,
            active: 0,
            quarantined: 0,
            _pad: 0,
        }
    }
}

struct SettingsState {
    initialized: bool,
    dark_mode: bool,
    active_page: i8, // -1 = Home 5-col grid, 0..=12 = sub-page
    search_focused: bool,
    search: [u8; 32],
    search_len: usize,
    scroll_row: usize,
    cloud_sync_on: bool,
    update_ready: bool,
    selected_bg_idx: u8,
    toggle_flags: u16, // bit per misc sub-page toggle (airplane, vpn, game_mode, narrator, etc.)
    app_caps: [u32; PRIVACY_APP_COUNT],
    status_len: usize,
    status_msg: [u8; 44],
    drivers: [DriverSlot; MAX_DRIVER_SLOTS],
}

struct SyncSettings(UnsafeCell<SettingsState>);
// SAFETY: Managed sequentially inside Ring-3 `abanto_app_settings_entry`.
unsafe impl Sync for SyncSettings {}

static SETTINGS: SyncSettings = SyncSettings(UnsafeCell::new(SettingsState {
    initialized: false,
    dark_mode: true,
    active_page: -1,
    search_focused: false,
    search: [0; 32],
    search_len: 0,
    scroll_row: 0,
    cloud_sync_on: true,
    update_ready: true,
    selected_bg_idx: 0,
    toggle_flags: 0b0000_0001_0001_0100,
    app_caps: [
        CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::FS_READ,
        CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::IPC_RECV,
        CapPerm::FB_PRESENT | CapPerm::FS_READ | CapPerm::FS_WRITE,
        CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::IPC_RECV | CapPerm::FS_READ,
    ],
    status_len: 0,
    status_msg: [0; 44],
    drivers: [DriverSlot::empty(); MAX_DRIVER_SLOTS],
}));

fn set_status(st: &mut SettingsState, msg: &[u8]) {
    let n = msg.len().min(st.status_msg.len());
    st.status_msg[..n].copy_from_slice(&msg[..n]);
    st.status_len = n;
}

fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if hay.len() < needle.len() {
        return false;
    }
    let mut i = 0usize;
    while i + needle.len() <= hay.len() {
        let mut ok = true;
        let mut j = 0usize;
        while j < needle.len() {
            if hay[i + j].to_ascii_lowercase() != needle[j].to_ascii_lowercase() {
                ok = false;
                break;
            }
            j += 1;
        }
        if ok {
            return true;
        }
        i += 1;
    }
    false
}

fn matching_categories(st: &SettingsState, out: &mut [usize; CAT_COUNT]) -> usize {
    let q = &st.search[..st.search_len];
    let mut cnt = 0usize;
    let mut i = 0usize;
    while i < CAT_COUNT {
        let c = &CATEGORIES[i];
        if contains_ci(c.title, q) || contains_ci(c.sub1, q) || contains_ci(c.sub2, q) {
            out[cnt] = i;
            cnt += 1;
        }
        i += 1;
    }
    cnt
}

fn emit_ipc(surface: &AppSurfaceGrant, dst_pid: u16, opcode: u32, arg0: u64, arg1: u64, name: &[u8]) {
    if surface.tx_ring.is_null() {
        return;
    }
    // SAFETY: Host granted valid `SpscRing<IpcMessage, 64>` in `surface.tx_ring`.
    let ring = unsafe { &*surface.tx_ring };
    let mut msg = IpcMessage::empty();
    msg.src_pid = surface.pid;
    msg.dst_pid = dst_pid;
    msg.opcode = opcode;
    msg.cap_slot = surface.cap.slot_id;
    msg.arg0 = arg0;
    msg.arg1 = arg1;
    if !name.is_empty() {
        msg.payload = apm_pack_name24(name);
    }
    msg.token = surface.cap;
    let _ = ring.push(msg);
}

fn isa_name(isa: IsaKind) -> &'static [u8] {
    match isa {
        IsaKind::X86_64 => b"x86_64",
        IsaKind::AArch64 => b"AArch64",
        IsaKind::RiscV64 => b"RISC-V 64",
        IsaKind::Unknown => b"Universal",
    }
}

fn class_name(cls: u8) -> &'static [u8] {
    match cls {
        0x01 => b"Storage NVMe/AHCI",
        0x02 => b"Network Eth/Wi-Fi",
        0x03 => b"GPU Display",
        0x04 => b"Audio HDA",
        0x09 => b"HID Input/PS2/I2C",
        0x0C => b"USB xHCI / Serial",
        _ => b"Platform .adm",
    }
}

struct Palette {
    bg: u32,
    header_bg: u32,
    card_bg: u32,
    card_bdr: u32,
    fg: u32,
    muted: u32,
    accent: u32,
    btn_bg: u32,
}

fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: 0xFF0F_172A,
            header_bg: 0xFF15_1F34,
            card_bg: 0xFF18_2338,
            card_bdr: 0xFF2B_3A55,
            fg: 0xFFF8_FAFC,
            muted: 0xFF94_A3B8,
            accent: 0xFF38_BDF8,
            btn_bg: 0xFF1E_293B,
        }
    } else {
        Palette {
            bg: 0xFFF1_F5F9,
            header_bg: 0xFFE2_E8F0,
            card_bg: 0xFFFF_FFFF,
            card_bdr: 0xFFCB_D5E1,
            fg: 0xFF0F_172A,
            muted: 0xFF47_5569,
            accent: 0xFF02_84C7,
            btn_bg: 0xFFE2_E8F0,
        }
    }
}

fn search_box_rect(w: i32) -> (i32, i32, i32, i32) {
    let bw = 240.min((w - 60).max(140));
    ((w - bw) / 2, 76, bw, 22)
}

fn grid_metrics(w: i32) -> (i32, i32, i32, i32) {
    let pad_x = 8i32;
    let gap = 6i32;
    let cw = ((w - pad_x * 2 - gap * (GRID_COLS as i32 - 1)) / GRID_COLS as i32).max(52);
    let ch = 46i32;
    (pad_x, 106, cw, ch)
}

fn render_home_grid(st: &SettingsState, s: &AppSurfaceGrant, pal: &Palette) {
    let w = s.width as i32;
    let h = s.height as i32;

    // Profile Banner
    fill_rect(s, 0, 26, w, 44, pal.header_bg);
    stroke_rect(s, 0, 69, w, 1, pal.card_bdr);

    // Circular Avatar + Name + Subtitle
    fill_circle(s, 28, 48, 15, pal.accent);
    draw_text_fit(s, 20, 44, 18, b"AK", 0xFF0F_172A);
    draw_text_fit(s, 50, 38, (w - 230).max(80), b"ABANTO User", pal.fg);
    draw_text_fit(s, 50, 50, (w - 230).max(80), b"funyletter@gmail.com", pal.muted);

    // Right-side Quick-Status Badges: Cloud Sync + System Update
    let bx2 = (w - 110).max(200);
    let bx1 = (bx2 - 96).max(120);
    fill_rounded_rect(s, bx1, 37, 88, 22, 4, if st.cloud_sync_on { 0xFF0F_3D3E } else { pal.btn_bg });
    stroke_rect(s, bx1, 37, 88, 22, if st.cloud_sync_on { 0xFF10_B981 } else { pal.card_bdr });
    draw_text_fit(s, bx1 + 4, 44, 80, b"Cloud Sync", if st.cloud_sync_on { 0xFF34_D399 } else { pal.muted });

    fill_rounded_rect(s, bx2, 37, 102, 22, 4, if st.update_ready { 0xFF1E_3A8A } else { pal.btn_bg });
    stroke_rect(s, bx2, 37, 102, 22, pal.accent);
    draw_text_fit(s, bx2 + 3, 44, 96, b"SystemUpdate", pal.fg);

    // Search input box ("Find a setting")
    let (sx, sy, sw, sh) = search_box_rect(w);
    fill_rounded_rect(s, sx, sy, sw, sh, 4, if st.dark_mode { 0xFF0B_1220 } else { 0xFFFF_FFFF });
    stroke_rect(s, sx, sy, sw, sh, if st.search_focused { pal.accent } else { pal.card_bdr });
    if st.search_len == 0 {
        draw_text_fit(s, sx + 8, sy + 7, sw - 24, b"Find a setting", pal.muted);
    } else {
        draw_text_fit(s, sx + 8, sy + 7, sw - 24, &st.search[..st.search_len], pal.fg);
    }
    draw_category_icon(s, sx + sw - 18, sy + 4, 10, pal.muted);

    // 5-Column Grid of 13 Clickable Icon Cards
    let mut matched = [0usize; CAT_COUNT];
    let mcnt = matching_categories(st, &mut matched);
    let (gx0, gy0, cw, ch) = grid_metrics(w);
    let gap = 6i32;

    let mut vi = 0usize;
    while vi < mcnt {
        let row = vi / GRID_COLS;
        let col = vi % GRID_COLS;
        let cx = gx0 + (col as i32) * (cw + gap);
        let cy = gy0 + (row as i32) * (ch + 5);
        if cy + ch > h - 18 {
            break;
        }
        let cat = &CATEGORIES[matched[vi]];
        fill_rounded_rect(s, cx, cy, cw, ch, 4, pal.card_bg);
        stroke_rect(s, cx, cy, cw, ch, pal.card_bdr);
        draw_category_icon(s, cx + 6, cy + 5, cat.id, cat.accent);
        draw_text_fit(s, cx + 24, cy + 6, cw - 28, cat.title, pal.fg);
        draw_text_fit(s, cx + 5, cy + 22, cw - 8, cat.sub1, pal.muted);
        draw_text_fit(s, cx + 5, cy + 32, cw - 8, cat.sub2, pal.muted);
        vi += 1;
    }
    if mcnt == 0 {
        draw_text_fit(s, gx0 + 12, gy0 + 24, w - 24, b"No matching settings found.", pal.muted);
    }
}

fn render_system_page(st: &SettingsState, s: &AppSurfaceGrant, tel: Option<&KernelTelemetryView>, pal: &Palette) {
    let w = s.width as i32;
    draw_text_fit(s, 14, 34, w - 28, b"System > Display & Power", pal.accent);

    let mut lf = FmtLine::new();
    lf.push_bytes(b"Display (gpu_display.adm): ");
    lf.push_u64(s.width as u64);
    lf.push_bytes(b"x");
    lf.push_u64(s.height as u64);
    lf.push_bytes(b" @ 32bpp");
    draw_text_fit(s, 14, 54, w - 28, lf.as_bytes(), pal.fg);

    if let Some(t) = tel {
        lf = FmtLine::new();
        lf.push_bytes(b"ISA: ");
        lf.push_bytes(isa_name(t.isa));
        lf.push_bytes(b"  RAM: ");
        lf.push_u64(t.total_ram_mb);
        lf.push_bytes(b"MB  SMP: ");
        lf.push_u64(t.smp_cpu_count as u64);
        draw_text_fit(s, 14, 72, w - 28, lf.as_bytes(), pal.muted);
    } else {
        draw_text_fit(s, 14, 72, w - 28, b"ISA: Universal  AKB9-IR  Ring-3 Sandbox", pal.muted);
    }

    draw_text_fit(s, 14, 102, w - 28, b"Power Actions (ACPI / PSCI / SBI):", pal.fg);
    let btns: [(&[u8], u32, i32); 3] = [
        (b"Sleep", 0xFF1E_3A8A, 14),
        (b"Restart", 0xFF92_400E, 114),
        (b"Power Off", 0xFF99_1B1B, 214),
    ];
    let mut i = 0usize;
    while i < 3 {
        let (lbl, col, bx) = btns[i];
        fill_rounded_rect(s, bx, 122, 88, 28, 4, col);
        stroke_rect(s, bx, 122, 88, 28, pal.card_bdr);
        draw_text_fit(s, bx + 8, 132, 76, lbl, 0xFFF8_FAFC);
        i += 1;
    }
    let _ = st;
}

fn render_devices_page(st: &SettingsState, s: &AppSurfaceGrant, tel: Option<&KernelTelemetryView>, pal: &Palette) {
    let w = s.width as i32;
    draw_text_fit(s, 14, 34, w - 28, b"Devices > LiveDeviceRegistry (.adm)", pal.accent);

    let mut y = 56i32;
    let mut shown = 0usize;
    if let Some(t) = tel {
        let ncnt = (t.node_count as usize).min(MAX_TELEMETRY_NODES);
        let mut i = 0usize;
        while i < ncnt && shown < MAX_DEV_ROWS {
            let node = &t.nodes[i];
            fill_rounded_rect(s, 12, y, w - 24, 24, 3, pal.card_bg);
            stroke_rect(s, 12, y, w - 24, 24, pal.card_bdr);
            let mut lf = FmtLine::new();
            lf.push_bytes(class_name(node.logical_class as u8));
            lf.push_bytes(if node.bar0_phys != 0 || node.irq_vector != 0 { b" [ON]" } else { b" [IDLE]" });
            draw_text_fit(s, 18, y + 8, w - 190, lf.as_bytes(), pal.fg);

            fill_rounded_rect(s, w - 156, y + 3, 66, 18, 3, 0xFF0F_3D3E);
            draw_text_fit(s, w - 150, y + 8, 56, b"Reload", 0xFF34_D399);
            fill_rounded_rect(s, w - 84, y + 3, 66, 18, 3, 0xFF45_0A0A);
            draw_text_fit(s, w - 79, y + 8, 58, b"Disable", 0xFFF8_7171);
            y += 28;
            shown += 1;
            i += 1;
        }
    }
    if shown == 0 {
        let mut i = 0usize;
        while i < MAX_DRIVER_SLOTS && shown < MAX_DEV_ROWS {
            let d = &st.drivers[i];
            if d.active != 0 || d.quarantined != 0 {
                fill_rounded_rect(s, 12, y, w - 24, 24, 3, pal.card_bg);
                stroke_rect(s, 12, y, w - 24, 24, pal.card_bdr);
                let mut lf = FmtLine::new();
                lf.push_bytes(class_name(d.class_code));
                lf.push_bytes(if d.quarantined != 0 { b" [QUAR]" } else { b" [ON]" });
                draw_text_fit(s, 18, y + 8, w - 190, lf.as_bytes(), pal.fg);

                fill_rounded_rect(s, w - 156, y + 3, 66, 18, 3, 0xFF0F_3D3E);
                draw_text_fit(s, w - 150, y + 8, 56, b"Reload", 0xFF34_D399);
                fill_rounded_rect(s, w - 84, y + 3, 66, 18, 3, 0xFF45_0A0A);
                draw_text_fit(s, w - 79, y + 8, 58, b"Disable", 0xFFF8_7171);
                y += 28;
                shown += 1;
            }
            i += 1;
        }
    }
    if shown == 0 {
        draw_text_fit(s, 14, y + 8, w - 28, b"No dynamic drivers registered yet.", pal.muted);
    }
}

fn render_personalization_page(st: &SettingsState, s: &AppSurfaceGrant, pal: &Palette) {
    let w = s.width as i32;
    draw_text_fit(s, 14, 34, w - 28, b"Personalization > Theme & Wallpaper", pal.accent);

    draw_text_fit(s, 14, 58, w - 28, b"Color Mode:", pal.fg);
    let themes: [(&[u8], u32, i32); 5] = [
        (b"Dark", 0xFF1E_293B, 14),
        (b"Light", 0xFFE2_E8F0, 96),
        (b"Cosmic", 0xFF1E_1B4B, 178),
        (b"Neon", 0xFF4C_1D95, 260),
        (b"Emerald", 0xFF06_4E3B, 342),
    ];
    let mut i = 0usize;
    while i < 5 {
        let (lbl, bg, bx) = themes[i];
        if bx + 74 <= w - 8 {
            let fg = if i == 1 { 0xFF0F_172A } else { 0xFFF8_FAFC };
            fill_rounded_rect(s, bx, 76, 74, 24, 4, bg);
            stroke_rect(s, bx, 76, 74, 24, pal.accent);
            draw_text_fit(s, bx + 8, 84, 62, lbl, fg);
        }
        i += 1;
    }

    draw_text_fit(s, 14, 118, w - 28, b"Desktop Background Color:", pal.fg);
    let mut bi = 0usize;
    while bi < BG_SWATCHES.len() {
        let bx = 14 + (bi as i32) * 52;
        fill_rounded_rect(s, bx, 136, 42, 32, 4, BG_SWATCHES[bi]);
        let bdr = if st.selected_bg_idx as usize == bi { pal.accent } else { pal.card_bdr };
        stroke_rect(s, bx, 136, 42, 32, bdr);
        bi += 1;
    }
}

fn render_apps_page(_st: &SettingsState, s: &AppSurfaceGrant, vfs: Option<&VfsDirSnapshot>, pal: &Palette) {
    let w = s.width as i32;
    draw_text_fit(s, 14, 34, w - 28, b"Apps > Installed Packages (apm list)", pal.accent);

    let mut y = 56i32;
    let mut shown = 0usize;
    if let Some(snap) = vfs {
        if snap.magic == AFS9_SNAP_MAGIC {
            let cnt = (snap.count as usize).min(MAX_VFS_ENTRIES);
            let mut i = 0usize;
            while i < cnt && shown < MAX_APP_ROWS {
                let e = &snap.entries[i];
                if (e.entry_flags & 1) != 0 && (e.dir_kind == 2 || e.dir_kind == 3) {
                    fill_rounded_rect(s, 12, y, w - 24, 24, 3, pal.card_bg);
                    stroke_rect(s, 12, y, w - 24, 24, pal.card_bdr);
                    let mut lf = FmtLine::new();
                    lf.push_bytes(if e.dir_kind == 2 { b"DRV " } else { b"APP " });
                    lf.push_bytes(e.name_bytes());
                    draw_text_fit(s, 18, y + 8, w - 120, lf.as_bytes(), pal.fg);

                    fill_rounded_rect(s, w - 98, y + 3, 82, 18, 3, 0xFF7F_1D1D);
                    draw_text_fit(s, w - 93, y + 8, 76, b"Uninstall", 0xFFF8_FAFC);
                    y += 28;
                    shown += 1;
                }
                i += 1;
            }
        }
    }
    if shown == 0 {
        draw_text_fit(s, 14, y + 8, w - 28, b"Click Refresh or run 'apm list' in terminal.", pal.muted);
    }
}

fn render_privacy_page(st: &SettingsState, s: &AppSurfaceGrant, pal: &Palette) {
    let w = s.width as i32;
    draw_text_fit(s, 14, 34, w - 28, b"Privacy > CapabilityToken Perms (.aep)", pal.accent);
    draw_text_fit(s, 150, 52, w - 160, b"FB    IPC   FSR   FSW   NET", pal.muted);

    let masks: [u32; 5] = [
        CapPerm::FB_PRESENT,
        CapPerm::IPC_SEND,
        CapPerm::FS_READ,
        CapPerm::FS_WRITE,
        CapPerm::NET_IO,
    ];
    let mut ai = 0usize;
    while ai < PRIVACY_APP_COUNT {
        let ry = 68 + (ai as i32) * 32;
        fill_rounded_rect(s, 12, ry, w - 24, 26, 3, pal.card_bg);
        stroke_rect(s, 12, ry, w - 24, 26, pal.card_bdr);
        draw_text_fit(s, 18, ry + 9, 124, PRIVACY_APPS[ai], pal.fg);

        let mut mi = 0usize;
        while mi < 5 {
            let bx = 148 + (mi as i32) * 48;
            let on = (st.app_caps[ai] & masks[mi]) != 0;
            fill_rounded_rect(s, bx, ry + 4, 36, 18, 3, if on { 0xFF06_5F46 } else { 0xFF33_4155 });
            draw_text_fit(s, bx + 6, ry + 9, 26, if on { b"ON" } else { b"OFF" }, 0xFFF8_FAFC);
            mi += 1;
        }
        ai += 1;
    }
}

fn render_misc_page(st: &SettingsState, s: &AppSurfaceGrant, page_id: u8, pal: &Palette) {
    let w = s.width as i32;
    let cat = &CATEGORIES[page_id as usize];
    draw_text_fit(s, 14, 34, w - 28, cat.title, pal.accent);
    let mut desc = FmtLine::new();
    desc.push_bytes(cat.sub1);
    desc.push_bytes(b" ");
    desc.push_bytes(cat.sub2);
    draw_text_fit(s, 14, 54, w - 28, desc.as_bytes(), pal.muted);

    let items: [(&[u8], u8); 2] = match page_id {
        2 => [(b"Android/iPhone Companion Bridge", 0), (b"Clipboard Cross-Device Sync", 1)],
        3 => [(b"Wi-Fi Radio (net_eth_wifi.adm)", 2), (b"Airplane Mode / VPN Tunnel", 3)],
        6 => [(b"Local Administrator Account", 4), (b"AFS24 Cloud Profile Sync", 5)],
        7 => [(b"UTC/Local Time Auto-Sync", 6), (b"Unicode Keyboard Layout", 7)],
        8 => [(b"Game Bar Overlay (Ring-3)", 8), (b"Low-Latency Game Mode", 9)],
        9 => [(b"High-Contrast Accent Mode", 10), (b"Screen Magnifier Support", 11)],
        10 => [(b"Index /system, /driver, /app", 12), (b"Safe Search Permissions", 13)],
        _ => [(b"Verify AKB9-IR & AFS24 Updates", 14), (b"Snapshot Backup before Install", 15)],
    };

    let mut i = 0usize;
    while i < 2 {
        let (lbl, bit) = items[i];
        let ry = 84 + (i as i32) * 38;
        fill_rounded_rect(s, 14, ry, w - 28, 30, 4, pal.card_bg);
        stroke_rect(s, 14, ry, w - 28, 30, pal.card_bdr);
        draw_text_fit(s, 22, ry + 11, w - 110, lbl, pal.fg);
        let on = (st.toggle_flags & (1u16 << bit)) != 0;
        fill_rounded_rect(s, w - 74, ry + 6, 48, 18, 4, if on { 0xFF02_84C7 } else { 0xFF33_4155 });
        draw_text_fit(s, w - 65, ry + 11, 32, if on { b"ON" } else { b"OFF" }, 0xFFF8_FAFC);
        i += 1;
    }
}

fn render_settings(
    st: &SettingsState,
    s: &AppSurfaceGrant,
    tel: Option<&KernelTelemetryView>,
    vfs: Option<&VfsDirSnapshot>,
) {
    if !valid_surface(s) {
        return;
    }
    let w = s.width as i32;
    let h = s.height as i32;
    let pal = palette(st.dark_mode);
    fill_rect(s, 0, 0, w, h, pal.bg);

    // Top Header Bar with Back Button ("← Settings")
    fill_rect(s, 0, 0, w, 26, pal.header_bg);
    stroke_rect(s, 0, 25, w, 1, pal.card_bdr);
    draw_back_arrow(s, 10, 8, pal.fg);
    draw_text_fit(s, 28, 9, 140, b"Settings", pal.fg);
    if st.active_page >= 0 && (st.active_page as usize) < CAT_COUNT {
        draw_text_fit(s, 106, 9, w - 120, CATEGORIES[st.active_page as usize].title, pal.accent);
    }

    match st.active_page {
        -1 => render_home_grid(st, s, &pal),
        0 => render_system_page(st, s, tel, &pal),
        1 => render_devices_page(st, s, tel, &pal),
        4 => render_personalization_page(st, s, &pal),
        5 => render_apps_page(st, s, vfs, &pal),
        11 => render_privacy_page(st, s, &pal),
        id if id >= 0 && (id as usize) < CAT_COUNT => render_misc_page(st, s, id as u8, &pal),
        _ => render_home_grid(st, s, &pal),
    }

    // Bottom status bar
    fill_rect(s, 0, h - 16, w, 16, pal.header_bg);
    let foot: &[u8] = if st.status_len > 0 {
        &st.status_msg[..st.status_len]
    } else {
        b"settings.aep | AEP9 Ring-3 | Zero-Heap"
    };
    draw_text_fit(s, 8, h - 12, w - 16, foot, pal.muted);
}

fn handle_pointer_click(
    st: &mut SettingsState,
    req: &AppAbiRequest,
    tel: Option<&KernelTelemetryView>,
    vfs: Option<&VfsDirSnapshot>,
) {
    let w = req.surface.width as i32;
    let px = req.pointer_x;
    let py = req.pointer_y;

    // Back button ("← Settings")
    if py >= 0 && py <= 26 && px >= 0 && px <= 120 {
        st.active_page = -1;
        st.search_focused = false;
        set_status(st, b"Returned to Settings home.");
        return;
    }

    if st.active_page == -1 {
        // Quick status badges
        let bx2 = (w - 110).max(200);
        let bx1 = (bx2 - 96).max(120);
        if py >= 37 && py <= 59 && px >= bx1 && px <= bx1 + 88 {
            st.cloud_sync_on = !st.cloud_sync_on;
            set_status(st, if st.cloud_sync_on { b"Cloud Sync enabled." } else { b"Cloud Sync paused." });
            return;
        }
        if py >= 37 && py <= 59 && px >= bx2 && px <= bx2 + 102 {
            st.active_page = 12;
            set_status(st, b"Opened Update & Security.");
            return;
        }
        // Search box focus
        let (sx, sy, sw, sh) = search_box_rect(w);
        if px >= sx && px <= sx + sw && py >= sy && py <= sy + sh {
            st.search_focused = true;
            set_status(st, b"Type to filter settings.");
            return;
        }
        st.search_focused = false;

        // 5-column card grid hit-test
        let mut matched = [0usize; CAT_COUNT];
        let mcnt = matching_categories(st, &mut matched);
        let (gx0, gy0, cw, ch) = grid_metrics(w);
        let gap = 6i32;
        let mut vi = 0usize;
        while vi < mcnt {
            let row = vi / GRID_COLS;
            let col = vi % GRID_COLS;
            let cx = gx0 + (col as i32) * (cw + gap);
            let cy = gy0 + (row as i32) * (ch + 5);
            if px >= cx && px <= cx + cw && py >= cy && py <= cy + ch {
                let page = matched[vi] as i8;
                st.active_page = page;
                if page == 5 {
                    emit_ipc(&req.surface, 1, APM_IPC_OP_LIST, 0, 0, b"");
                    emit_ipc(&req.surface, 1, APP_IPC_OP_VFS_SYNC, 3, 0, b"");
                }
                set_status(st, CATEGORIES[matched[vi]].title);
                return;
            }
            vi += 1;
        }
        return;
    }

    match st.active_page {
        0 => {
            // System power buttons
            if py >= 122 && py <= 150 {
                if px >= 14 && px <= 102 {
                    emit_ipc(&req.surface, 1, GUI_IPC_OP_POWER_EVENT, PowerAction::Sleep as u64, 0, b"");
                    set_status(st, b"Power: Sleep requested.");
                } else if px >= 114 && px <= 202 {
                    emit_ipc(&req.surface, 1, GUI_IPC_OP_POWER_EVENT, PowerAction::Restart as u64, 0, b"");
                    set_status(st, b"Power: Restart requested.");
                } else if px >= 214 && px <= 302 {
                    emit_ipc(&req.surface, 1, GUI_IPC_OP_POWER_EVENT, PowerAction::PowerOff as u64, 0, b"");
                    set_status(st, b"Power: Power Off requested.");
                }
            }
        }
        1 => {
            // Devices Reload / Disable buttons
            let mut row = 0usize;
            while row < MAX_DEV_ROWS {
                let ry = 56 + (row as i32) * 28;
                if py >= ry + 3 && py <= ry + 21 {
                    let cls = if let Some(t) = tel {
                        if row < (t.node_count as usize).min(MAX_TELEMETRY_NODES) {
                            t.nodes[row].logical_class as u64
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    if px >= w - 156 && px <= w - 90 {
                        emit_ipc(&req.surface, 1, APP_IPC_OP_DRIVER_RELOAD, row as u64, cls, b"");
                        set_status(st, b"Driver reload queued.");
                        return;
                    }
                    if px >= w - 84 && px <= w - 18 {
                        emit_ipc(&req.surface, 1, APP_IPC_OP_DRIVER_DISABLE, row as u64, cls, b"");
                        set_status(st, b"Driver disable queued.");
                        return;
                    }
                }
                row += 1;
            }
        }
        4 => {
            // Personalization themes + background swatches
            if py >= 76 && py <= 100 {
                let theme_map: [(i32, u64, bool); 5] = [
                    (14, 4, true),  // Dark / BreezeDark
                    (96, 1, false), // Light
                    (178, 0, true), // Cosmic
                    (260, 2, true), // Neon
                    (342, 3, true), // Emerald
                ];
                let mut i = 0usize;
                while i < 5 {
                    let (bx, tid, is_dark) = theme_map[i];
                    if px >= bx && px <= bx + 74 {
                        st.dark_mode = is_dark;
                        emit_ipc(&req.surface, 3, APP_IPC_OP_THEME_CYCLE, tid, 0, b"");
                        set_status(st, b"Theme switched live.");
                        return;
                    }
                    i += 1;
                }
            } else if py >= 136 && py <= 168 {
                let mut bi = 0usize;
                while bi < BG_SWATCHES.len() {
                    let bx = 14 + (bi as i32) * 52;
                    if px >= bx && px <= bx + 42 {
                        st.selected_bg_idx = bi as u8;
                        emit_ipc(&req.surface, 3, APP_IPC_OP_BG_COLOR, BG_SWATCHES[bi] as u64, 0, b"");
                        set_status(st, b"Desktop background updated.");
                        return;
                    }
                    bi += 1;
                }
            }
        }
        5 => {
            // Apps Uninstall button -> emits `APM_IPC_OP_REMOVE` (`apm remove`)
            if let Some(snap) = vfs {
                if snap.magic == AFS9_SNAP_MAGIC {
                    let cnt = (snap.count as usize).min(MAX_VFS_ENTRIES);
                    let mut i = 0usize;
                    let mut shown = 0usize;
                    while i < cnt && shown < MAX_APP_ROWS {
                        let e = &snap.entries[i];
                        if (e.entry_flags & 1) != 0 && (e.dir_kind == 2 || e.dir_kind == 3) {
                            let ry = 56 + (shown as i32) * 28;
                            if py >= ry + 3 && py <= ry + 21 && px >= w - 98 && px <= w - 16 {
                                emit_ipc(&req.surface, 1, APM_IPC_OP_REMOVE, 0, 0, e.name_bytes());
                                set_status(st, b"apm remove queued.");
                                return;
                            }
                            shown += 1;
                        }
                        i += 1;
                    }
                }
            }
        }
        11 => {
            // Privacy CapabilityToken toggles
            let masks: [u32; 5] = [
                CapPerm::FB_PRESENT,
                CapPerm::IPC_SEND,
                CapPerm::FS_READ,
                CapPerm::FS_WRITE,
                CapPerm::NET_IO,
            ];
            let mut ai = 0usize;
            while ai < PRIVACY_APP_COUNT {
                let ry = 68 + (ai as i32) * 32;
                if py >= ry + 4 && py <= ry + 22 {
                    let mut mi = 0usize;
                    while mi < 5 {
                        let bx = 148 + (mi as i32) * 48;
                        if px >= bx && px <= bx + 36 {
                            st.app_caps[ai] ^= masks[mi];
                            emit_ipc(
                                &req.surface,
                                1,
                                APP_IPC_OP_CAP_TOGGLE,
                                st.app_caps[ai] as u64,
                                ai as u64,
                                PRIVACY_APPS[ai],
                            );
                            set_status(st, b"CapabilityToken updated.");
                            return;
                        }
                        mi += 1;
                    }
                }
                ai += 1;
            }
        }
        page if page >= 0 && (page as usize) < CAT_COUNT => {
            let base_bit = match page {
                2 => 0u8,
                3 => 2,
                6 => 4,
                7 => 6,
                8 => 8,
                9 => 10,
                10 => 12,
                _ => 14,
            };
            if px >= w - 74 && px <= w - 26 {
                if py >= 90 && py <= 108 {
                    st.toggle_flags ^= 1u16 << base_bit;
                    set_status(st, b"Option updated.");
                } else if py >= 128 && py <= 146 {
                    st.toggle_flags ^= 1u16 << (base_bit + 1);
                    set_status(st, b"Option updated.");
                }
            }
        }
        _ => {}
    }
}

fn abanto_app_settings_entry_impl(req_ptr: *mut AppAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Host supplies a valid `AppAbiRequest` across C/SysV ABI.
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

    // SAFETY: Single Ring-3 app dispatch context owning `SETTINGS`.
    let st = unsafe { &mut *SETTINGS.0.get() };
    let tel = if req.telemetry.is_null() {
        None
    } else {
        // SAFETY: Host supplies valid read-only `KernelTelemetryView`.
        Some(unsafe { &*req.telemetry })
    };
    let vfs = if req.vfs.is_null() {
        None
    } else {
        // SAFETY: Host supplies valid read-only `VfsDirSnapshot`.
        Some(unsafe { &*req.vfs })
    };

    if !st.initialized || req.op == AppAbiOp::Init as u32 {
        st.initialized = true;
        st.active_page = -1;
        st.search_len = 0;
        st.search_focused = false;
        set_status(st, b"Ready.");
    }

    if req.op == AppAbiOp::InputPointer as u32 {
        if (req.pointer_buttons & 1) != 0 {
            handle_pointer_click(st, req, tel, vfs);
        } else if req.scroll_dy > 0 {
            st.scroll_row = st.scroll_row.saturating_add(1).min(4);
        } else if req.scroll_dy < 0 {
            st.scroll_row = st.scroll_row.saturating_sub(1);
        }
    } else if req.op == AppAbiOp::InputKey as u32 {
        if req.ext_keycode == KEY_EXT_ESC || req.key_char == 0x1B {
            st.active_page = -1;
            st.search_focused = false;
        } else if st.active_page == -1 {
            if req.key_char == 0x08
                || req.key_char == 0x7F
                || req.ext_keycode == KEY_EXT_BACKSPACE
                || req.ext_keycode == KEY_EXT_DELETE
            {
                if st.search_len > 0 {
                    st.search_len -= 1;
                }
            } else if req.key_char == b'\r' || req.key_char == b'\n' || req.ext_keycode == KEY_EXT_ENTER {
                let mut matched = [0usize; CAT_COUNT];
                if matching_categories(st, &mut matched) > 0 {
                    st.active_page = matched[0] as i8;
                }
            } else if (0x20..=0x7E).contains(&req.key_char) && st.search_len < st.search.len() {
                st.search[st.search_len] = req.key_char;
                st.search_len += 1;
                st.search_focused = true;
            }
        }
    } else if req.op == AppAbiOp::DeviceHotPlug as u32 {
        let driver_id = req.theme_id;
        let attached = (req.flags & 0xFF) != 0;
        let class_code = ((req.flags >> 8) & 0xFF) as u8;
        if let Some(handle) = DriverHandle::from_raw(driver_id) {
            let idx = handle.slot_index() as usize;
            if idx < MAX_DRIVER_SLOTS {
                if attached {
                    st.drivers[idx] = DriverSlot {
                        driver_id,
                        class_code,
                        active: 1,
                        quarantined: 0,
                        _pad: 0,
                    };
                } else {
                    st.drivers[idx].active = 0;
                    st.drivers[idx].quarantined = 1;
                }
            }
        }
    }

    render_settings(st, &req.surface, tel, vfs);
    req.result = AbiStatus::Ok as i32;
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_app_settings_entry(req_ptr: *mut AppAbiRequest) -> i32 {
    abanto_app_settings_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_app_settings_entry(req_ptr: *mut AppAbiRequest) -> i32 {
    abanto_app_settings_entry_impl(req_ptr)
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Halt CPU cleanly on unrecoverable app panic.
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)) };
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Wait-for-event on unrecoverable app panic.
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Wait-for-interrupt on unrecoverable app panic.
        unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
    }
}
