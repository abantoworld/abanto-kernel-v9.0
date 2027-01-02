#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Independent Ring-3 Sandboxed Visual `AFS24` File & Directory Browser (`filemanager.aep`).
//! Browses `/system`, `/driver`, and `/app` strictly through `VfsDirSnapshot` & `SpscRing` IPC
//! defined in `abanto-abi` (zero heap, zero direct syscalls, zero MMIO).

mod canvas;

use abanto_abi::{
    apm_pack_name24, AbiStatus, Aep8Header, AppAbiOp, AppAbiRequest, AppSurfaceGrant, CapPerm,
    DriverHandle, IpcMessage, VfsDirEntry, VfsDirKind, VfsDirSnapshot, ABANTO_ABI_VERSION,
    AEP8_MAGIC, AFS9_SNAP_MAGIC, APM_FLAG_APP, APM_FLAG_CREATE_SHORTCUT, APM_FLAG_DRIVER,
    APP_IPC_OP_LAUNCH_WIZARD, APP_IPC_OP_VFS_SYNC, INVALID_DRIVER_ID, KEY_EXT_DOWN, KEY_EXT_END,
    KEY_EXT_ENTER, KEY_EXT_HOME, KEY_EXT_PGDN, KEY_EXT_PGUP, KEY_EXT_UP, MAX_DRIVER_SLOTS,
    MAX_VFS_ENTRIES,
};
use canvas::{draw_text, fill_rect, stroke_rect, valid_surface, FmtLine};
use core::cell::UnsafeCell;
use core::panic::PanicInfo;

#[no_mangle]
#[link_section = ".aep_header"]
pub static AEP8_FILEMANAGER_HEADER: Aep8Header = Aep8Header {
    magic: AEP8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    required_caps: CapPerm::FB_PRESENT | CapPerm::FS_READ | CapPerm::FS_WRITE,
    stack_pages: 8,
    entry_offset: 0,
    code_size: 0,
    crc32: 0,
    name: *b"filemanager.aep\0\0\0\0\0\0\0\0\0\0\0\0\0",
};

#[derive(Clone, Copy)]
struct FmDriverSlot {
    driver_id: u32,
    last_detached_id: u32,
    next_gen: u16,
    active: u8,
}

impl FmDriverSlot {
    const fn empty() -> Self {
        Self {
            driver_id: INVALID_DRIVER_ID,
            last_detached_id: INVALID_DRIVER_ID,
            next_gen: 1,
            active: 0,
        }
    }
}

struct FileManagerState {
    initialized: bool,
    active_dir: u8, // 1=/system, 2=/driver, 3=/app
    selected_row: usize,
    scroll_row: usize,
    last_click_row: usize,
    last_click_tick: u32,
    tick_counter: u32,
    live_drivers: u32,
    drivers: [FmDriverSlot; MAX_DRIVER_SLOTS],
}

struct SyncFileManager(UnsafeCell<FileManagerState>);
// SAFETY: Managed sequentially via Ring-3 `abanto_app_filemanager_entry`.
unsafe impl Sync for SyncFileManager {}

static FM_STATE: SyncFileManager = SyncFileManager(UnsafeCell::new(FileManagerState {
    initialized: false,
    active_dir: VfsDirKind::System as u8,
    selected_row: 0,
    scroll_row: 0,
    last_click_row: usize::MAX,
    last_click_tick: 0,
    tick_counter: 0,
    live_drivers: 0,
    drivers: [FmDriverSlot::empty(); MAX_DRIVER_SLOTS],
}));

fn ends_with_ci(s: &[u8], suffix: &[u8]) -> bool {
    if s.len() < suffix.len() {
        return false;
    }
    let off = s.len() - suffix.len();
    let mut i = 0usize;
    while i < suffix.len() {
        if s[off + i].to_ascii_lowercase() != suffix[i].to_ascii_lowercase() {
            return false;
        }
        i += 1;
    }
    true
}

fn find_selected_entry<'a>(
    st: &FileManagerState,
    vfs: Option<&'a VfsDirSnapshot>,
) -> Option<&'a VfsDirEntry> {
    let snap = vfs?;
    if snap.magic != AFS9_SNAP_MAGIC {
        return None;
    }
    let cnt = (snap.count as usize).min(MAX_VFS_ENTRIES);
    let mut match_idx = 0usize;
    let mut i = 0usize;
    while i < cnt {
        let e = &snap.entries[i];
        if (e.entry_flags & 1) != 0 && e.dir_kind == st.active_dir {
            if match_idx == st.selected_row {
                return Some(e);
            }
            match_idx += 1;
        }
        i += 1;
    }
    None
}

fn maybe_emit_wizard_ipc(surface: &AppSurfaceGrant, entry: &VfsDirEntry) -> bool {
    let name = entry.name_bytes();
    let is_app = ends_with_ci(name, b".aep");
    let is_drv = ends_with_ci(name, b".adm");
    if (!is_app && !is_drv) || surface.tx_ring.is_null() {
        return false;
    }
    let flags = if is_app {
        APM_FLAG_APP | APM_FLAG_CREATE_SHORTCUT
    } else {
        APM_FLAG_DRIVER
    };
    let req_caps = if is_app { 0x0Fu64 } else { 0x07u64 };
    // SAFETY: Host supplies valid `SpscRing<IpcMessage, 64>`.
    let ring = unsafe { &*surface.tx_ring };
    let mut msg = IpcMessage::empty();
    msg.src_pid = surface.pid;
    msg.dst_pid = 3;
    msg.opcode = APP_IPC_OP_LAUNCH_WIZARD;
    msg.arg0 = (flags as u64) | ((entry.size_bytes as u64) << 32);
    msg.arg1 = req_caps;
    msg.payload = apm_pack_name24(name);
    msg.token = surface.cap;
    let _ = ring.push(msg);
    true
}

fn dir_label(dir: u8) -> &'static [u8] {
    match dir {
        1 => b"abanto://system",
        2 => b"abanto://driver",
        _ => b"abanto://app",
    }
}

fn render_filemanager(
    st: &FileManagerState,
    s: &AppSurfaceGrant,
    vfs: Option<&VfsDirSnapshot>,
) {
    if !valid_surface(s) {
        return;
    }
    let w = s.width as i32;
    let h = s.height as i32;
    fill_rect(s, 0, 0, w, h, 0xFF0C_1527);

    // Top path bar
    fill_rect(s, 0, 0, w, 26, 0xFF1E_293B);
    stroke_rect(s, 0, 25, w, 1, 0xFF3B_82F6);
    draw_text(s, 8, 9, dir_label(st.active_dir), 0xFF38_BDF8);
    if let Some(snap) = vfs {
        let mut gf = FmtLine::new();
        gf.push_bytes(b"AFS24 v");
        gf.push_u64(snap.generation as u64);
        draw_text(s, (w - 88).max(160), 9, gf.as_bytes(), 0xFF10_B981);
    }

    // Left sidebar directories: /system, /driver, /app
    let side_w = 96i32;
    fill_rect(s, 0, 26, side_w, h - 26, 0xFF0F_172A);
    stroke_rect(s, side_w - 1, 26, 1, h - 26, 0xFF33_4155);

    let dirs: [(u8, &[u8]); 3] = [
        (VfsDirKind::System as u8, b"/system"),
        (VfsDirKind::Driver as u8, b"/driver"),
        (VfsDirKind::App as u8, b"/app"),
    ];
    let mut di = 0usize;
    while di < 3 {
        let (dk, lbl) = dirs[di];
        let ry = 34 + (di as i32) * 28;
        let active = st.active_dir == dk;
        fill_rect(s, 6, ry, side_w - 12, 22, if active { 0xFF1D_4ED8 } else { 0xFF18_2234 });
        stroke_rect(s, 6, ry, side_w - 12, 22, if active { 0xFF60_A5FA } else { 0xFF33_4155 });
        draw_text(s, 14, ry + 7, lbl, 0xFFF8_FAFC);
        di += 1;
    }

    // Main file pane
    let list_x = side_w + 8;
    let list_w = (w - list_x - 8).max(120);
    draw_text(s, list_x, 34, b"NAME                  FORMAT       SIZE", 0xFF10_B981);
    fill_rect(s, list_x, 46, list_w, 1, 0xFF33_4155);

    let mut y = 52i32;
    let mut matching_idx = 0usize;
    if let Some(snap) = vfs {
        if snap.magic == AFS9_SNAP_MAGIC {
            let cnt = (snap.count as usize).min(MAX_VFS_ENTRIES);
            let mut i = 0usize;
            while i < cnt && y + 18 <= h - 24 {
                let e = &snap.entries[i];
                if (e.entry_flags & 1) != 0 && e.dir_kind == st.active_dir {
                    if matching_idx >= st.scroll_row {
                        let sel = matching_idx == st.selected_row;
                        if sel {
                            fill_rect(s, list_x, y - 2, list_w, 16, 0xFF1E_3A8A);
                        }
                        draw_text(s, list_x + 4, y + 2, e.name_bytes(), 0xFFF8_FAFC);
                        draw_text(s, list_x + 172, y + 2, e.tag_bytes(), 0xFF38_BDF8);
                        let mut sf = FmtLine::new();
                        sf.push_u64((e.size_bytes / 1024).max(1) as u64);
                        sf.push_bytes(b"K");
                        draw_text(s, (list_x + list_w - 44).max(list_x + 210), y + 2, sf.as_bytes(), 0xFFE2_E8F0);
                        y += 18;
                    }
                    matching_idx += 1;
                }
                i += 1;
            }
        }
    }

    if matching_idx == 0 {
        draw_text(s, list_x + 4, y + 4, b"(awaiting AFS24 VfsDirSnapshot)", 0xFF94_A3B8);
    }

    // Bottom status bar
    fill_rect(s, side_w, h - 20, w - side_w, 20, 0xFF0F_172A);
    let mut ft = FmtLine::new();
    ft.push_bytes(b"Entries: ");
    ft.push_u64(matching_idx as u64);
    ft.push_bytes(b" | LiveDrv: ");
    ft.push_u64(st.live_drivers as u64);
    ft.push_bytes(b" | AFS24");
    draw_text(s, list_x, h - 14, ft.as_bytes(), 0xFF94_A3B8);
}

fn abanto_app_filemanager_entry_impl(req_ptr: *mut AppAbiRequest) -> i32 {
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

    // SAFETY: Single Ring-3 app dispatch context owning `FM_STATE`.
    let st = unsafe { &mut *FM_STATE.0.get() };
    let vfs = if req.vfs.is_null() {
        None
    } else {
        // SAFETY: Host supplies valid read-only `VfsDirSnapshot`.
        Some(unsafe { &*req.vfs })
    };

    if !st.initialized || req.op == AppAbiOp::Init as u32 {
        st.initialized = true;
        st.active_dir = VfsDirKind::System as u8;
        st.selected_row = 0;
        st.scroll_row = 0;
    }

    st.tick_counter = st.tick_counter.wrapping_add(1);
    if req.op == AppAbiOp::InputPointer as u32 {
        if (req.pointer_buttons & 1) != 0 {
            if req.pointer_x < 96 && req.pointer_y >= 34 {
                let row = ((req.pointer_y - 34) / 28).clamp(0, 2) as u8;
                st.active_dir = row + 1;
                st.selected_row = 0;
                st.scroll_row = 0;
                st.last_click_row = usize::MAX;
                if !req.surface.tx_ring.is_null() {
                    // SAFETY: Host supplies valid `SpscRing<IpcMessage, 64>`.
                    let ring = unsafe { &*req.surface.tx_ring };
                    let mut msg = IpcMessage::empty();
                    msg.src_pid = req.surface.pid;
                    msg.dst_pid = 1;
                    msg.opcode = APP_IPC_OP_VFS_SYNC;
                    msg.arg0 = st.active_dir as u64;
                    let _ = ring.push(msg);
                }
            } else if req.pointer_x >= 104 && req.pointer_y >= 52 {
                let r = ((req.pointer_y - 52) / 18).max(0) as usize;
                let clicked_row = st.scroll_row + r;
                let is_dbl = st.last_click_row == clicked_row
                    && st.tick_counter.wrapping_sub(st.last_click_tick) <= 20;
                st.selected_row = clicked_row;
                st.last_click_row = clicked_row;
                st.last_click_tick = st.tick_counter;
                if is_dbl {
                    if let Some(entry) = find_selected_entry(st, vfs) {
                        let _ = maybe_emit_wizard_ipc(&req.surface, entry);
                    }
                    st.last_click_row = usize::MAX;
                }
            }
        }
        if req.scroll_dy > 0 {
            st.scroll_row = st.scroll_row.saturating_add(1).min(8);
        } else if req.scroll_dy < 0 {
            st.scroll_row = st.scroll_row.saturating_sub(1);
        }
    } else if req.op == AppAbiOp::InputKey as u32 {
        if req.key_char == b'1' {
            st.active_dir = VfsDirKind::System as u8;
            st.selected_row = 0;
            st.scroll_row = 0;
        } else if req.key_char == b'2' {
            st.active_dir = VfsDirKind::Driver as u8;
            st.selected_row = 0;
            st.scroll_row = 0;
        } else if req.key_char == b'3' {
            st.active_dir = VfsDirKind::App as u8;
            st.selected_row = 0;
            st.scroll_row = 0;
        } else if req.ext_keycode == KEY_EXT_UP {
            st.selected_row = st.selected_row.saturating_sub(1);
            if st.selected_row < st.scroll_row {
                st.scroll_row = st.selected_row;
            }
        } else if req.ext_keycode == KEY_EXT_DOWN {
            st.selected_row = st.selected_row.saturating_add(1).min(MAX_VFS_ENTRIES.saturating_sub(1));
            if st.selected_row >= st.scroll_row + 8 {
                st.scroll_row = st.selected_row.saturating_sub(7);
            }
        } else if req.ext_keycode == KEY_EXT_PGUP {
            st.scroll_row = st.scroll_row.saturating_sub(4);
            st.selected_row = st.selected_row.saturating_sub(4);
        } else if req.ext_keycode == KEY_EXT_PGDN {
            st.scroll_row = st.scroll_row.saturating_add(4).min(8);
            st.selected_row = st.selected_row.saturating_add(4).min(MAX_VFS_ENTRIES.saturating_sub(1));
        } else if req.ext_keycode == KEY_EXT_HOME {
            st.selected_row = 0;
            st.scroll_row = 0;
        } else if req.ext_keycode == KEY_EXT_END {
            st.selected_row = MAX_VFS_ENTRIES.saturating_sub(1);
            st.scroll_row = 8;
        } else if req.ext_keycode == KEY_EXT_ENTER && !req.surface.tx_ring.is_null() {
            let launched = if let Some(entry) = find_selected_entry(st, vfs) {
                maybe_emit_wizard_ipc(&req.surface, entry)
            } else {
                false
            };
            if !launched {
                // SAFETY: Host supplies valid `SpscRing<IpcMessage, 64>`.
                let ring = unsafe { &*req.surface.tx_ring };
                let mut msg = IpcMessage::empty();
                msg.src_pid = req.surface.pid;
                msg.dst_pid = 1;
                msg.opcode = APP_IPC_OP_VFS_SYNC;
                msg.arg0 = st.active_dir as u64;
                let _ = ring.push(msg);
            }
        }
    } else if req.op == AppAbiOp::DeviceHotPlug as u32 {
        let driver_id = req.theme_id;
        let attached = (req.flags & 0xFF) != 0;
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
                st.live_drivers = st.live_drivers.saturating_add(1);
            }
            st.drivers[idx].driver_id = driver_id;
            st.drivers[idx].next_gen = handle.generation();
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
                slot.active = 0;
                st.live_drivers = st.live_drivers.saturating_sub(1);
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

    render_filemanager(st, &req.surface, vfs);
    req.result = 0;
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_app_filemanager_entry(req_ptr: *mut AppAbiRequest) -> i32 {
    abanto_app_filemanager_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_app_filemanager_entry(req_ptr: *mut AppAbiRequest) -> i32 {
    abanto_app_filemanager_entry_impl(req_ptr)
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
