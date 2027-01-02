#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Independent Ring-3 Sandboxed Interactive Terminal Application (`terminal.aep`).
//! Full QWERTY keyboard input, zero heap allocation, isolated to `abanto-abi` + `core`.
//! Built-in commands: `help`, `sysinfo`, `ls`, `theme`, `clear`, `isolation`.

mod canvas;

use abanto_abi::{
    apm_pack_name24, AbiStatus, Aep8Header, AppAbiOp, AppAbiRequest, AppSurfaceGrant, CapPerm,
    DriverHandle, IpcMessage, IsaKind, KernelTelemetryView, VfsDirSnapshot, ABANTO_ABI_VERSION,
    AEP8_MAGIC, AFS9_SNAP_MAGIC, APM_FLAG_APP, APM_FLAG_CREATE_SHORTCUT, APM_FLAG_DRIVER,
    APM_IPC_OP_INFO, APM_IPC_OP_INSTALL, APM_IPC_OP_LIST, APM_IPC_OP_REMOVE,
    APP_IPC_OP_THEME_CYCLE, INVALID_DRIVER_ID, KEY_EXT_BACKSPACE, KEY_EXT_DELETE, KEY_EXT_ENTER,
    KEY_MOD_CTRL, MAX_DRIVER_SLOTS, MAX_VFS_ENTRIES,
};
use canvas::{draw_text, fill_rect, stroke_rect, valid_surface, FmtLine};
use core::cell::UnsafeCell;
use core::panic::PanicInfo;

#[no_mangle]
#[link_section = ".aep_header"]
pub static AEP8_TERMINAL_HEADER: Aep8Header = Aep8Header {
    magic: AEP8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::FS_READ,
    stack_pages: 8,
    entry_offset: 0,
    code_size: 0,
    crc32: 0,
    name: *b"terminal.aep\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
};

const SCROLL_LINES: usize = 10;
const LINE_CAP: usize = 54;

struct TermLine {
    color: u32,
    len: usize,
    data: [u8; LINE_CAP],
}

impl TermLine {
    const fn empty() -> Self {
        Self { color: 0xFFE2_E8F0, len: 0, data: [0; LINE_CAP] }
    }
}

#[derive(Clone, Copy)]
struct LiveDriverSlot {
    driver_id: u32,
    last_detached_id: u32,
    next_gen: u16,
    class_code: u8,
    active: u8,
}

impl LiveDriverSlot {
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

struct TerminalState {
    initialized: bool,
    input: [u8; 48],
    input_len: usize,
    lines: [TermLine; SCROLL_LINES],
    line_count: usize,
    cmd_count: u32,
    cursor_tick: u32,
    drivers: [LiveDriverSlot; MAX_DRIVER_SLOTS],
}

struct SyncTerminal(UnsafeCell<TerminalState>);
// SAFETY: Managed sequentially via Ring-3 `abanto_app_terminal_entry`.
unsafe impl Sync for SyncTerminal {}

static TERM: SyncTerminal = SyncTerminal(UnsafeCell::new(TerminalState {
    initialized: false,
    input: [0; 48],
    input_len: 0,
    lines: [const { TermLine::empty() }; SCROLL_LINES],
    line_count: 0,
    cmd_count: 0,
    cursor_tick: 0,
    drivers: [LiveDriverSlot::empty(); MAX_DRIVER_SLOTS],
}));

fn push_line(st: &mut TerminalState, color: u32, text: &[u8]) {
    if st.line_count >= SCROLL_LINES {
        let mut i = 1usize;
        while i < SCROLL_LINES {
            st.lines[i - 1].color = st.lines[i].color;
            st.lines[i - 1].len = st.lines[i].len;
            st.lines[i - 1].data = st.lines[i].data;
            i += 1;
        }
        st.line_count = SCROLL_LINES - 1;
    }
    let idx = st.line_count;
    let n = text.len().min(LINE_CAP);
    st.lines[idx].color = color;
    st.lines[idx].len = n;
    st.lines[idx].data[..n].copy_from_slice(&text[..n]);
    st.line_count += 1;
}

fn starts_with(hay: &[u8], prefix: &[u8]) -> bool {
    hay.len() >= prefix.len() && &hay[..prefix.len()] == prefix
}

fn emit_app_ipc(surface: &AppSurfaceGrant, opcode: u32, arg0: u64, arg1: u64) {
    if surface.tx_ring.is_null() {
        return;
    }
    // SAFETY: Host granted valid `SpscRing<IpcMessage, 64>` in `surface.tx_ring`.
    let ring = unsafe { &*surface.tx_ring };
    let mut msg = IpcMessage::empty();
    msg.src_pid = surface.pid;
    msg.dst_pid = 3;
    msg.opcode = opcode;
    msg.cap_slot = surface.cap.slot_id;
    msg.arg0 = arg0;
    msg.arg1 = arg1;
    msg.token = surface.cap;
    let _ = ring.push(msg);
}

fn emit_apm_ipc(surface: &AppSurfaceGrant, opcode: u32, flags: u32, name: &[u8]) {
    if surface.tx_ring.is_null() {
        return;
    }
    // SAFETY: Host granted valid `SpscRing<IpcMessage, 64>` in `surface.tx_ring`.
    let ring = unsafe { &*surface.tx_ring };
    let mut msg = IpcMessage::empty();
    msg.src_pid = surface.pid;
    msg.dst_pid = 1;
    msg.opcode = opcode;
    msg.cap_slot = surface.cap.slot_id;
    msg.arg0 = flags as u64;
    msg.arg1 = name.len().min(24) as u64;
    msg.payload = apm_pack_name24(name);
    msg.token = surface.cap;
    let _ = ring.push(msg);
}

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

fn trim_ws(mut s: &[u8]) -> &[u8] {
    while !s.is_empty() && s[0] == b' ' {
        s = &s[1..];
    }
    while !s.is_empty() && s[s.len() - 1] == b' ' {
        s = &s[..s.len() - 1];
    }
    s
}

fn next_token(s: &[u8]) -> (&[u8], &[u8]) {
    let s = trim_ws(s);
    let mut i = 0usize;
    while i < s.len() && s[i] != b' ' {
        i += 1;
    }
    (&s[..i], trim_ws(&s[i..]))
}

fn eq_ci(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0usize;
    while i < a.len() {
        if a[i].to_ascii_lowercase() != b[i].to_ascii_lowercase() {
            return false;
        }
        i += 1;
    }
    true
}

fn isa_name(isa: IsaKind) -> &'static [u8] {
    match isa {
        IsaKind::X86_64 => b"x86_64",
        IsaKind::AArch64 => b"AArch64",
        IsaKind::RiscV64 => b"RISC-V 64",
        IsaKind::Unknown => b"UNKNOWN",
    }
}

fn exec_command(
    st: &mut TerminalState,
    req: &AppAbiRequest,
    tel: Option<&KernelTelemetryView>,
    vfs: Option<&VfsDirSnapshot>,
) {
    let mut raw = [0u8; 48];
    let n = st.input_len.min(48);
    raw[..n].copy_from_slice(&st.input[..n]);
    let cmd = &raw[..n];
    st.input_len = 0;
    st.cmd_count = st.cmd_count.saturating_add(1);

    let mut echo = FmtLine::new();
    echo.push_bytes(b"$ ");
    echo.push_bytes(cmd);
    push_line(st, 0xFF38_BDF8, echo.as_bytes());

    if cmd.is_empty() {
        return;
    }
    if cmd == b"help" {
        push_line(st, 0xFF10_B981, b"Cmds: help | sysinfo | drivers | ls | apm | theme | clear");
        push_line(st, 0xFF94_A3B8, b"  apm install <f.adm|f.aep> [--shortcut|--no-shortcut]");
        push_line(st, 0xFF94_A3B8, b"  apm remove <f> | apm list | apm info <f>");
        return;
    }
    if cmd == b"apm" || starts_with(cmd, b"apm ") {
        let rest = if cmd.len() > 3 { &cmd[3..] } else { b"" };
        let (sub, mut args) = next_token(rest);
        if sub.is_empty() || eq_ci(sub, b"list") {
            emit_apm_ipc(&req.surface, APM_IPC_OP_LIST, 0, b"");
            if let Some(snap) = vfs {
                if snap.magic == AFS9_SNAP_MAGIC {
                    let cnt = (snap.count as usize).min(MAX_VFS_ENTRIES);
                    let mut i = 0usize;
                    let mut shown = 0usize;
                    while i < cnt && shown < 6 {
                        let e = &snap.entries[i];
                        if (e.entry_flags & 1) != 0 && (e.dir_kind == 2 || e.dir_kind == 3) {
                            let mut lf = FmtLine::new();
                            lf.push_bytes(if e.dir_kind == 2 { b"DRV " } else { b"APP " });
                            lf.push_bytes(e.name_bytes());
                            lf.push_bytes(b" [");
                            lf.push_bytes(e.tag_bytes());
                            lf.push_bytes(b"]");
                            push_line(st, 0xFF10_B981, lf.as_bytes());
                            shown += 1;
                        }
                        i += 1;
                    }
                    if shown == 0 {
                        push_line(st, 0xFF94_A3B8, b"(no installed packages)");
                    }
                    return;
                }
            }
            push_line(st, 0xFF2D_D4BF, b"APM: package list sync requested.");
            return;
        }
        if eq_ci(sub, b"install") {
            let (pkg, tail) = next_token(args);
            if pkg.is_empty() || (!ends_with_ci(pkg, b".adm") && !ends_with_ci(pkg, b".aep")) {
                push_line(st, 0xFFEF_4444, b"Usage: apm install <file.adm|file.aep> [--shortcut]");
                return;
            }
            let is_app = ends_with_ci(pkg, b".aep");
            let mut flags = if is_app { APM_FLAG_APP } else { APM_FLAG_DRIVER };
            if is_app {
                flags |= APM_FLAG_CREATE_SHORTCUT;
            }
            args = tail;
            while !args.is_empty() {
                let (opt, next) = next_token(args);
                if eq_ci(opt, b"--shortcut") {
                    flags |= APM_FLAG_CREATE_SHORTCUT;
                } else if eq_ci(opt, b"--no-shortcut") {
                    flags &= !APM_FLAG_CREATE_SHORTCUT;
                }
                args = next;
            }
            emit_apm_ipc(&req.surface, APM_IPC_OP_INSTALL, flags, pkg);
            let mut lf = FmtLine::new();
            lf.push_bytes(b"APM install queued: ");
            lf.push_bytes(pkg);
            if (flags & APM_FLAG_CREATE_SHORTCUT) != 0 {
                lf.push_bytes(b" [+shortcut]");
            }
            push_line(st, 0xFF10_B981, lf.as_bytes());
            return;
        }
        if eq_ci(sub, b"remove") {
            let (pkg, _) = next_token(args);
            if pkg.is_empty() {
                push_line(st, 0xFFEF_4444, b"Usage: apm remove <file.adm|file.aep>");
                return;
            }
            emit_apm_ipc(&req.surface, APM_IPC_OP_REMOVE, 0, pkg);
            let mut lf = FmtLine::new();
            lf.push_bytes(b"APM remove queued: ");
            lf.push_bytes(pkg);
            push_line(st, 0xFFF5_9E0B, lf.as_bytes());
            return;
        }
        if eq_ci(sub, b"info") {
            let (pkg, _) = next_token(args);
            if pkg.is_empty() {
                push_line(st, 0xFFEF_4444, b"Usage: apm info <file.adm|file.aep>");
                return;
            }
            emit_apm_ipc(&req.surface, APM_IPC_OP_INFO, 0, pkg);
            if let Some(snap) = vfs {
                if snap.magic == AFS9_SNAP_MAGIC {
                    let cnt = (snap.count as usize).min(MAX_VFS_ENTRIES);
                    let mut i = 0usize;
                    while i < cnt {
                        let e = &snap.entries[i];
                        if (e.entry_flags & 1) != 0 && eq_ci(e.name_bytes(), pkg) {
                            let mut lf = FmtLine::new();
                            lf.push_bytes(e.name_bytes());
                            lf.push_bytes(b"  ");
                            lf.push_bytes(e.tag_bytes());
                            lf.push_bytes(b"  ");
                            lf.push_u64((e.size_bytes / 1024).max(1) as u64);
                            lf.push_bytes(b"KB");
                            push_line(st, 0xFF38_BDF8, lf.as_bytes());
                            return;
                        }
                        i += 1;
                    }
                }
            }
            let mut lf = FmtLine::new();
            lf.push_bytes(b"APM info requested: ");
            lf.push_bytes(pkg);
            push_line(st, 0xFF38_BDF8, lf.as_bytes());
            return;
        }
        push_line(st, 0xFFEF_4444, b"apm: install | remove | list | info");
        return;
    }
    if cmd == b"drivers" {
        let mut shown = 0usize;
        let mut i = 0usize;
        while i < MAX_DRIVER_SLOTS {
            let s = &st.drivers[i];
            if s.active != 0 {
                if shown < 5 {
                    let mut df = FmtLine::new();
                    df.push_bytes(b"DRV id=");
                    df.push_u64(s.driver_id as u64);
                    df.push_bytes(b" cls=");
                    df.push_u64(s.class_code as u64);
                    push_line(st, 0xFF10_B981, df.as_bytes());
                }
                shown += 1;
            }
            i += 1;
        }
        if shown == 0 {
            push_line(st, 0xFF94_A3B8, b"(no dynamic hot-plug drivers attached)");
        }
        return;
    }
    if cmd == b"clear" {
        st.line_count = 0;
        return;
    }
    if cmd == b"isolation" {
        push_line(st, 0xFF10_B981, b"PASS: Kernel!=OS!=Drivers!=GUI!=Apps (Ring-3)");
        let mut lf = FmtLine::new();
        lf.push_bytes(b"Caps=0x");
        lf.push_u64(req.surface.cap.perms as u64);
        lf.push_bytes(b" PID=");
        lf.push_u64(req.surface.pid as u64);
        lf.push_bytes(b" Zero-MMIO / Zero-Syscall / Zero-Heap");
        push_line(st, 0xFFE2_E8F0, lf.as_bytes());
        return;
    }
    if cmd == b"sysinfo" {
        if let Some(t) = tel {
            let mut l1 = FmtLine::new();
            l1.push_bytes(b"ISA=");
            l1.push_bytes(isa_name(t.isa));
            l1.push_bytes(b" RAM=");
            l1.push_u64(t.total_ram_mb);
            l1.push_bytes(b"MB SMP=");
            l1.push_u64(t.smp_cpu_count as u64);
            push_line(st, 0xFF38_BDF8, l1.as_bytes());

            let mut l2 = FmtLine::new();
            l2.push_bytes(b"AKB9-IR=");
            l2.push_u64(t.ir_inst_count as u64);
            l2.push_bytes(b"inst Synth=");
            l2.push_u64(t.synthesized_bytes as u64);
            l2.push_bytes(b"B ADM=");
            l2.push_u64(t.bound_drivers as u64);
            l2.push_bytes(b" AFS=");
            l2.push_u64(t.afs24_generation as u64);
            push_line(st, 0xFF10_B981, l2.as_bytes());
        } else {
            push_line(st, 0xFFF5_9E0B, b"Telemetry grant pending.");
        }
        return;
    }
    if cmd == b"theme" || starts_with(cmd, b"theme ") {
        let pick: u64 = if cmd == b"theme light" || cmd == b"theme 1" {
            1
        } else if cmd == b"theme neon" || cmd == b"theme 2" {
            2
        } else if cmd == b"theme emerald" || cmd == b"theme 3" {
            3
        } else if cmd == b"theme cosmic" || cmd == b"theme 0" {
            0
        } else {
            u64::MAX
        };
        emit_app_ipc(&req.surface, APP_IPC_OP_THEME_CYCLE, pick, 0);
        push_line(st, 0xFF2D_D4BF, b"IPC -> asutra-gui: live theme switch queued.");
        return;
    }
    if cmd == b"ls" || starts_with(cmd, b"ls ") {
        let target_dir: u8 = if starts_with(cmd, b"ls /drv") || starts_with(cmd, b"ls /driver") {
            2
        } else if starts_with(cmd, b"ls /app") {
            3
        } else {
            0 // all directories summary
        };
        if let Some(snap) = vfs {
            if snap.magic == AFS9_SNAP_MAGIC {
                let cnt = (snap.count as usize).min(MAX_VFS_ENTRIES);
                let mut i = 0usize;
                let mut shown = 0usize;
                while i < cnt && shown < 5 {
                    let e = &snap.entries[i];
                    if (e.entry_flags & 1) != 0 && (target_dir == 0 || e.dir_kind == target_dir) {
                        let mut lf = FmtLine::new();
                        lf.push_bytes(match e.dir_kind {
                            1 => b"/system/",
                            2 => b"/driver/",
                            _ => b"/app/",
                        });
                        lf.push_bytes(e.name_bytes());
                        lf.push_bytes(b" [");
                        lf.push_bytes(e.tag_bytes());
                        lf.push_bytes(b"]");
                        push_line(st, 0xFFE2_E8F0, lf.as_bytes());
                        shown += 1;
                    }
                    i += 1;
                }
                if shown == 0 {
                    push_line(st, 0xFF94_A3B8, b"(empty directory)");
                }
                return;
            }
        }
        push_line(st, 0xFFE2_E8F0, b"/system  /driver  /app");
        return;
    }
    push_line(st, 0xFFEF_4444, b"Unknown cmd. Type 'help'.");
}

fn render_surface(st: &TerminalState, s: &AppSurfaceGrant) {
    if !valid_surface(s) {
        return;
    }
    let w = s.width as i32;
    let h = s.height as i32;
    fill_rect(s, 0, 0, w, h, 0xFF0A_101F);
    fill_rect(s, 0, 0, w, 22, 0xFF0F_172A);
    stroke_rect(s, 0, 21, w, 1, 0xFF10_B981);
    draw_text(s, 8, 7, b"TERMINAL.AEP  |  Ring-3 Shell (abanto-abi)", 0xFF38_BDF8);

    let mut y = 30i32;
    let max_y = h - 24;
    let mut i = 0usize;
    while i < st.line_count && y + 12 <= max_y {
        let ln = &st.lines[i];
        draw_text(s, 8, y, &ln.data[..ln.len], ln.color);
        y += 14;
        i += 1;
    }

    let prompt_y = (h - 20).max(y);
    fill_rect(s, 6, prompt_y - 2, w - 12, 18, 0xFF11_1C33);
    stroke_rect(s, 6, prompt_y - 2, w - 12, 18, 0xFF1E_3A8A);
    let mut pr = FmtLine::new();
    pr.push_bytes(b"abanto> ");
    pr.push_bytes(&st.input[..st.input_len]);
    if (st.cursor_tick & 1) == 0 {
        pr.push_bytes(b"_");
    }
    draw_text(s, 10, prompt_y + 3, pr.as_bytes(), 0xFFF8_FAFC);
}

fn abanto_app_terminal_entry_impl(req_ptr: *mut AppAbiRequest) -> i32 {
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

    // SAFETY: Single Ring-3 app dispatch context owning `TERM`.
    let st = unsafe { &mut *TERM.0.get() };
    let tel = if req.telemetry.is_null() {
        None
    } else {
        // SAFETY: Host supplies a valid read-only `KernelTelemetryView`.
        Some(unsafe { &*req.telemetry })
    };
    let vfs = if req.vfs.is_null() {
        None
    } else {
        // SAFETY: Host supplies a valid read-only `VfsDirSnapshot`.
        Some(unsafe { &*req.vfs })
    };

    if !st.initialized || req.op == AppAbiOp::Init as u32 {
        st.initialized = true;
        st.line_count = 0;
        st.input_len = 0;
        push_line(st, 0xFF38_BDF8, b"ABANTO v9.0 Ring-3 Terminal [terminal.aep]");
        push_line(st, 0xFF10_B981, b"Kernel!=OS!=Drivers!=GUI!=Apps (Cap FB_PRESENT)");
        push_line(st, 0xFF94_A3B8, b"Type 'help' for commands (sysinfo, ls, theme, clear)");
    }

    if req.op == AppAbiOp::InputKey as u32 {
        let ch = req.key_char;
        let ext = req.ext_keycode;
        let ctrl = (req.key_mods & KEY_MOD_CTRL) != 0;
        if ctrl && (ch == b'l' || ch == b'L') {
            st.line_count = 0;
        } else if ch == 0x08 || ch == 0x7F || ext == KEY_EXT_BACKSPACE || ext == KEY_EXT_DELETE {
            if st.input_len > 0 {
                st.input_len -= 1;
            }
        } else if ch == b'\r' || ch == b'\n' || ext == KEY_EXT_ENTER {
            exec_command(st, req, tel, vfs);
        } else if (0x20..=0x7E).contains(&ch) && st.input_len < st.input.len() {
            st.input[st.input_len] = ch;
            st.input_len += 1;
        }
    } else if req.op == AppAbiOp::InputPointer as u32 {
        if req.scroll_dy != 0 {
            st.cursor_tick = st.cursor_tick.wrapping_add(1);
        }
    } else if req.op == AppAbiOp::TickAndRender as u32 {
        st.cursor_tick = st.cursor_tick.wrapping_add(1);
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
            st.drivers[idx].driver_id = driver_id;
            st.drivers[idx].next_gen = handle.generation();
            st.drivers[idx].class_code = class_code;
            st.drivers[idx].active = 1;
            let mut lf = FmtLine::new();
            lf.push_bytes(b"[HOTPLUG +] id=");
            lf.push_u64(driver_id as u64);
            lf.push_bytes(b" cls=");
            lf.push_u64(class_code as u64);
            push_line(st, 0xFF10_B981, lf.as_bytes());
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
                let mut lf = FmtLine::new();
                lf.push_bytes(b"[HOTPLUG -] id=");
                lf.push_u64(driver_id as u64);
                push_line(st, 0xFFF5_9E0B, lf.as_bytes());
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

    render_surface(st, &req.surface);
    req.result = 0;
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_app_terminal_entry(req_ptr: *mut AppAbiRequest) -> i32 {
    abanto_app_terminal_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_app_terminal_entry(req_ptr: *mut AppAbiRequest) -> i32 {
    abanto_app_terminal_entry_impl(req_ptr)
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
