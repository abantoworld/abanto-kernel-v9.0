#![deny(unsafe_op_in_unsafe_fn)]

//! Zero-Heap 2D/3D GPU Command-Ring Compositor (`asutra-gui.aui`, Independent Core 03).
//!
//! Strictly isolated to `abanto-abi` + `core`:
//! - Zero direct syscalls (`int 0x80` / `syscall` / `svc` / `ecall`).
//! - Zero direct MMIO / port I/O / hardcoded hardware addresses.
//! - Zero heap allocation, zero SIMD intrinsics, zero floating-point (`softfloat`-safe Q16.16).
//! - Renders through an internal lock-free `SpscRing<GuiGpuCommand, 256>` (from `abanto-abi`)
//!   and consumes HID/HotPlug/Heartbeat events exclusively from `SpscRing<IpcMessage, 64>`.

use crate::aep_loader;
use crate::core_util::{blend_argb, lerp_argb, q16_cos_deg, q16_mul, q16_sin_deg, LineFmt, Q16_ONE};
use crate::font8x8;
use crate::layout::{
    dock_container_rect, dock_item_rect, topbar_layout_rect, topbar_overview_rect,
    topbar_palette_rect, topbar_shell_rect, topbar_theme_rect, topbar_trash_rect,
    topbar_workspace_rect, win11_pinned_rect, win11_shell_switch_rect, win11_taskbar_rect,
    win11_ws_rect, DockTarget, Rect, ShellParadigm, DOCK_ITEMS, MAX_DOCK_ITEMS, TITLE_H,
    TOPBAR_H, WIN11_PINNED_COUNT, WIN11_PINNED_ITEMS, WORKSPACE_COUNT,
};
use crate::personalize::{PersonalizeState, ThemeId};
use crate::trash::{TrashRegistry, MAX_TRASH_ENTRIES};
use crate::window::{
    CommandAction, CommandPaletteState, LayoutMode, SnapMode, Window, WindowKind, WindowManager,
    MAX_WINDOWS, PALETTE_ITEMS, PALETTE_ROW_H, PALETTE_VISIBLE_ROWS,
};
use crate::xml_ui::{eval_xml_ui, XmlActionHit, XmlDrawNode, XmlTagKind, MAX_XML_ACTIONS};
use abanto_abi::{
    CapPerm, DeviceClass, DeviceEvent, DriverHandle, FbInfo, IpcMessage, IsaKind,
    KernelTelemetryView, SpscRing, ABI_OP_ATTACH_APP_SURFACE, APP_IPC_OP_NAV_URL,
    APP_IPC_OP_THEME_CYCLE, APP_IPC_OP_VFS_SYNC, HID_OP_HEARTBEAT, HID_OP_HOTPLUG, HID_OP_KEY,
    HID_OP_MOUSE, HID_OP_SCROLL, HID_OP_TOUCHPAD, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS,
    MAX_TELEMETRY_NODES,
};
use core::cell::UnsafeCell;

pub const ASUTRA_SHADER_MAGIC: u32 = 0x4342_5341; // "ASBC"
pub const GPU_RING_CAP: usize = 256;
pub const IPC_TX_RING_CAP: usize = 64;

pub const GUI_IPC_OP_SHELL_EVENT: u32 = 0x4755_0001;
pub const GUI_IPC_OP_TRASH_PURGE: u32 = 0x4755_0002;
pub const GUI_IPC_OP_AEP_LAUNCH: u32 = 0x4755_0003;

// Palette accents
const COL_EMERALD: u32 = 0xFF10_B981;
const COL_AMBER: u32 = 0xFFF5_9E0B;
const COL_SKY: u32 = 0xFF0E_A5E9;
const COL_VIOLET: u32 = 0xFF8B_5CF6;
const COL_MUTED_RED: u32 = 0xFFEF_4444;
const COL_WHITE: u32 = 0xFFF8_FAFC;
const COL_CARD: u32 = 0xFF18_2234;

// ---------------------------------------------------------------------------
// ASBC Shader Programs (ported from v8.0 compositor/mod.rs)
// ---------------------------------------------------------------------------

pub fn build_glass_sdf_shader(corner_radius_px: u8) -> [u8; 16] {
    let m = ASUTRA_SHADER_MAGIC.to_le_bytes();
    [m[0], m[1], m[2], m[3], 0x01, corner_radius_px, 0x02, 0x00, 0x10, 0x21, 0x22, 0x23, 0x32, 0xFF, 0, 0]
}

pub fn build_header_sdf_shader(corner_radius_px: u8) -> [u8; 16] {
    let m = ASUTRA_SHADER_MAGIC.to_le_bytes();
    [m[0], m[1], m[2], m[3], 0x02, corner_radius_px, 0x02, 0x00, 0x10, 0x22, 0x32, 0xFF, 0, 0, 0, 0]
}

pub fn build_soft_glass_shader(corner_radius_px: u8) -> [u8; 16] {
    let m = ASUTRA_SHADER_MAGIC.to_le_bytes();
    [m[0], m[1], m[2], m[3], 0x03, corner_radius_px, 0x02, 0x00, 0x10, 0x23, 0xFF, 0, 0, 0, 0, 0]
}

pub fn build_flat_fill_shader() -> [u8; 16] {
    let m = ASUTRA_SHADER_MAGIC.to_le_bytes();
    [m[0], m[1], m[2], m[3], 0x04, 0, 0x02, 0x00, 0x10, 0xFF, 0, 0, 0, 0, 0, 0]
}

// ---------------------------------------------------------------------------
// Zero-Copy Lock-Free GPU Command Ring (`abanto_abi::SpscRing`)
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum GuiGpuOp {
    Nop = 0,
    FillRect = 1,
    FillRoundedRect = 2,
    GradientRect = 3,
    StrokeRect = 4,
    GlassPanel = 5,
    Card3D = 6,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GuiGpuCommand {
    pub op: GuiGpuOp,
    pub alpha: u8,
    pub radius: u8,
    pub shader_slot: u8,
    pub rect: Rect,
    pub color0: u32,
    pub color1: u32,
    pub border: u32,
    pub z_depth: i32,
}

impl GuiGpuCommand {
    pub const fn nop() -> Self {
        Self {
            op: GuiGpuOp::Nop,
            alpha: 255,
            radius: 0,
            shader_slot: 0,
            rect: Rect::ZERO,
            color0: 0,
            color1: 0,
            border: 0,
            z_depth: 0,
        }
    }
}

/// Lock-free GPU command submission ring owned by `asutra-gui.aui`.
static GPU_CMD_RING: SpscRing<GuiGpuCommand, GPU_RING_CAP> = SpscRing::new();
/// Lock-free IPC/Doorbell egress ring for notifying OS/kernel services without syscalls.
static IPC_TX_RING: SpscRing<IpcMessage, IPC_TX_RING_CAP> = SpscRing::new();

pub fn gpu_ring() -> &'static SpscRing<GuiGpuCommand, GPU_RING_CAP> {
    &GPU_CMD_RING
}

pub fn ipc_tx_ring() -> &'static SpscRing<IpcMessage, IPC_TX_RING_CAP> {
    &IPC_TX_RING
}

#[inline]
fn emit_gpu(fb: &FbInfo, cmd: GuiGpuCommand) {
    if GPU_CMD_RING.push(cmd).is_err() {
        flush_gpu_ring(fb);
        let _ = GPU_CMD_RING.push(cmd);
    }
}

#[inline]
fn emit_ipc_event(opcode: u32, arg0: u64, arg1: u64) {
    let mut msg = IpcMessage::empty();
    msg.opcode = opcode;
    msg.arg0 = arg0;
    msg.arg1 = arg1;
    let _ = IPC_TX_RING.push(msg);
}

// ---------------------------------------------------------------------------
// Global Compositor State (zero heap, fixed static buffers)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct GuiDriverEntry {
    driver_id: u32,
    last_detached_id: u32,
    class_code: u8,
    active: u8,
}

impl GuiDriverEntry {
    const fn empty() -> Self {
        Self {
            driver_id: INVALID_DRIVER_ID,
            last_detached_id: INVALID_DRIVER_ID,
            class_code: 0,
            active: 0,
        }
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
    prev_buttons: u8,
    hid_count: u32,
    hotplug_count: u32,
    live_driver_count: u32,
    stale_reject_count: u32,
    heartbeat_ticks: u64,
    last_key: u8,
    typed_len: usize,
    typed_buf: [u8; 44],
    shaders: [[u8; 16]; 4],
    xml_actions: [XmlActionHit; MAX_XML_ACTIONS],
    xml_action_count: usize,
    live_drivers: [GuiDriverEntry; MAX_DRIVER_SLOTS],
    wm: WindowManager,
    personalize: PersonalizeState,
    trash: TrashRegistry,
}

struct SyncCompositor(UnsafeCell<CompositorState>);

// SAFETY: Owned exclusively by the single-threaded GUI compositor module.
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
    prev_buttons: 0,
    hid_count: 0,
    hotplug_count: 0,
    live_driver_count: 0,
    stale_reject_count: 0,
    heartbeat_ticks: 0,
    last_key: b'_',
    typed_len: 0,
    typed_buf: [0; 44],
    shaders: [[0; 16]; 4],
    xml_actions: [XmlActionHit::EMPTY; MAX_XML_ACTIONS],
    xml_action_count: 0,
    live_drivers: [GuiDriverEntry::empty(); MAX_DRIVER_SLOTS],
    wm: WindowManager::new(),
    personalize: PersonalizeState::new(),
    trash: TrashRegistry::new(),
}));

pub fn is_initialized() -> bool {
    // SAFETY: Single compositor owner.
    unsafe { (*COMP.0.get()).initialized != 0 }
}

pub fn init(fb: &FbInfo) {
    // SAFETY: Single compositor owner.
    let st = unsafe { &mut *COMP.0.get() };
    st.initialized = 1;
    st.width = fb.width;
    st.height = fb.height;
    st.cursor_x = (fb.width / 2) as i32;
    st.cursor_y = (fb.height / 2) as i32;
    st.last_drawn_cx = st.cursor_x;
    st.last_drawn_cy = st.cursor_y;
    st.cursor_saved_valid = 0;
    st.prev_buttons = 0;
    st.personalize = PersonalizeState::new();
    st.shaders = [
        build_glass_sdf_shader(st.personalize.corner_radius),
        build_header_sdf_shader(st.personalize.corner_radius),
        build_soft_glass_shader(st.personalize.corner_radius),
        build_flat_fill_shader(),
    ];
    st.trash = TrashRegistry::new();
    st.trash.seed_defaults();
    st.wm.init_default_layout(fb.width as i32, fb.height as i32, st.personalize.shell);
}

// ---------------------------------------------------------------------------
// Bounds-Checked Framebuffer Pixel Primitives
// ---------------------------------------------------------------------------

#[inline]
fn get_pixel(fb: &FbInfo, x: i32, y: i32) -> u32 {
    if x < 0 || y < 0 || (x as u32) >= fb.width || (y as u32) >= fb.height {
        return 0xFF0B_1120;
    }
    let idx = (y as usize).saturating_mul(fb.stride_pixels as usize).saturating_add(x as usize);
    let max_px = (fb.size_bytes / 4) as usize;
    if idx < max_px {
        let base = fb.phys_addr as *const u32;
        // SAFETY: Strictly bounded by `max_px` derived from kernel-granted `fb.size_bytes`.
        unsafe { core::ptr::read_volatile(base.add(idx)) }
    } else {
        0xFF0B_1120
    }
}

#[inline]
fn put_pixel(fb: &FbInfo, x: i32, y: i32, color: u32) {
    if x < 0 || y < 0 || (x as u32) >= fb.width || (y as u32) >= fb.height {
        return;
    }
    let idx = (y as usize).saturating_mul(fb.stride_pixels as usize).saturating_add(x as usize);
    let max_px = (fb.size_bytes / 4) as usize;
    if idx < max_px {
        let base = fb.phys_addr as *mut u32;
        // SAFETY: Strictly bounded by `max_px` derived from kernel-granted `fb.size_bytes`.
        unsafe { core::ptr::write_volatile(base.add(idx), color & 0x00FF_FFFF) };
    }
}

#[inline]
fn put_pixel_alpha(fb: &FbInfo, x: i32, y: i32, color: u32, alpha: u8) {
    if alpha == 255 {
        put_pixel(fb, x, y, color);
    } else if alpha > 0 {
        let dst = get_pixel(fb, x, y);
        put_pixel(fb, x, y, blend_argb(dst, color, alpha));
    }
}

fn fill_rect_raw(fb: &FbInfo, r: Rect, color: u32, alpha: u8) {
    let x1 = r.x.max(0);
    let y1 = r.y.max(0);
    let x2 = r.right().min(fb.width as i32);
    let y2 = r.bottom().min(fb.height as i32);
    let mut y = y1;
    while y < y2 {
        let mut x = x1;
        while x < x2 {
            put_pixel_alpha(fb, x, y, color, alpha);
            x += 1;
        }
        y += 1;
    }
}

#[inline]
fn inside_rounded_corner(px: i32, py: i32, r: Rect, rad: i32) -> bool {
    if rad <= 0 {
        return true;
    }
    let rx = if px < r.x + rad {
        (r.x + rad) - px
    } else if px >= r.right() - rad {
        px - (r.right() - rad - 1)
    } else {
        0
    };
    let ry = if py < r.y + rad {
        (r.y + rad) - py
    } else if py >= r.bottom() - rad {
        py - (r.bottom() - rad - 1)
    } else {
        0
    };
    if rx == 0 || ry == 0 {
        true
    } else {
        rx * rx + ry * ry <= rad * rad
    }
}

fn fill_rounded_rect_raw(fb: &FbInfo, r: Rect, rad: u8, color: u32, alpha: u8) {
    let rad_i = (rad as i32).min(r.w / 2).min(r.h / 2).max(0);
    let x1 = r.x.max(0);
    let y1 = r.y.max(0);
    let x2 = r.right().min(fb.width as i32);
    let y2 = r.bottom().min(fb.height as i32);
    let mut y = y1;
    while y < y2 {
        let mut x = x1;
        while x < x2 {
            if inside_rounded_corner(x, y, r, rad_i) {
                put_pixel_alpha(fb, x, y, color, alpha);
            }
            x += 1;
        }
        y += 1;
    }
}

fn gradient_rect_raw(fb: &FbInfo, r: Rect, c_top: u32, c_bot: u32, alpha: u8) {
    if r.h <= 0 {
        return;
    }
    let x1 = r.x.max(0);
    let y1 = r.y.max(0);
    let x2 = r.right().min(fb.width as i32);
    let y2 = r.bottom().min(fb.height as i32);
    let mut y = y1;
    while y < y2 {
        let col = lerp_argb(c_top, c_bot, y - r.y, r.h);
        let mut x = x1;
        while x < x2 {
            put_pixel_alpha(fb, x, y, col, alpha);
            x += 1;
        }
        y += 1;
    }
}

fn stroke_rect_raw(fb: &FbInfo, r: Rect, color: u32) {
    if r.is_empty() {
        return;
    }
    fill_rect_raw(fb, Rect::new(r.x, r.y, r.w, 1), color, 255);
    fill_rect_raw(fb, Rect::new(r.x, r.bottom() - 1, r.w, 1), color, 255);
    fill_rect_raw(fb, Rect::new(r.x, r.y, 1, r.h), color, 255);
    fill_rect_raw(fb, Rect::new(r.right() - 1, r.y, 1, r.h), color, 255);
}

fn flush_gpu_ring(fb: &FbInfo) {
    while let Some(cmd) = GPU_CMD_RING.pop() {
        match cmd.op {
            GuiGpuOp::Nop => {}
            GuiGpuOp::FillRect => fill_rect_raw(fb, cmd.rect, cmd.color0, cmd.alpha),
            GuiGpuOp::FillRoundedRect => {
                fill_rounded_rect_raw(fb, cmd.rect, cmd.radius, cmd.color0, cmd.alpha);
            }
            GuiGpuOp::GradientRect => {
                gradient_rect_raw(fb, cmd.rect, cmd.color0, cmd.color1, cmd.alpha);
            }
            GuiGpuOp::StrokeRect => stroke_rect_raw(fb, cmd.rect, cmd.border),
            GuiGpuOp::GlassPanel => {
                fill_rounded_rect_raw(fb, cmd.rect, cmd.radius, cmd.color0, cmd.alpha);
                if cmd.border != 0 {
                    stroke_rect_raw(fb, cmd.rect, cmd.border);
                }
            }
            GuiGpuOp::Card3D => {
                // Softfloat-safe pseudo-3D drop shadow + perspective rim highlight
                let depth_off = (cmd.z_depth / 12).clamp(2, 10);
                fill_rounded_rect_raw(
                    fb,
                    Rect::new(cmd.rect.x + depth_off, cmd.rect.y + depth_off, cmd.rect.w, cmd.rect.h),
                    cmd.radius,
                    0xFF02_0617,
                    110,
                );
                fill_rounded_rect_raw(fb, cmd.rect, cmd.radius, cmd.color0, cmd.alpha);
                stroke_rect_raw(fb, cmd.rect, cmd.border);
            }
        }
    }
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
    let advance = 8 * scale.max(1);
    let mut cx = x;
    let mut i = 0usize;
    while i < text.len() {
        draw_char(fb, cx, y, text[i], color, scale);
        cx += advance;
        i += 1;
    }
}

fn draw_text_fit(fb: &FbInfo, x: i32, y: i32, max_w: i32, text: &[u8], color: u32) {
    let clipped = font8x8::clip_text_fit(text, max_w, 1);
    draw_text(fb, x, y, clipped, color, 1);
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

// ---------------------------------------------------------------------------
// Input Processing (HID SPSC Ring: Mouse, Keyboard, HotPlug, Heartbeat)
// ---------------------------------------------------------------------------

fn execute_palette_action(st: &mut CompositorState, action: CommandAction) {
    let paradigm = st.personalize.shell;
    match action {
        CommandAction::LaunchTelemetry => { let _ = st.wm.find_or_focus_kind(WindowKind::Telemetry, paradigm); }
        CommandAction::LaunchTerminal => { let _ = st.wm.find_or_focus_kind(WindowKind::Terminal, paradigm); }
        CommandAction::LaunchFirefox => { let _ = st.wm.find_or_focus_kind(WindowKind::Firefox, paradigm); }
        CommandAction::LaunchExplorer => { let _ = st.wm.find_or_focus_kind(WindowKind::Explorer, paradigm); }
        CommandAction::LaunchSettings => { let _ = st.wm.find_or_focus_kind(WindowKind::Personalize, paradigm); }
        CommandAction::LaunchRecycleBin => { let _ = st.wm.find_or_focus_kind(WindowKind::RecycleBin, paradigm); }
        CommandAction::ToggleOverview => {
            st.wm.overview_open = !st.wm.overview_open;
            st.wm.damage.mark_full();
        }
        CommandAction::ToggleLayout => st.wm.toggle_layout_mode(paradigm),
        CommandAction::ThemeCosmic => { st.personalize.apply_theme(ThemeId::Cosmic); st.wm.damage.mark_full(); }
        CommandAction::ThemeLight => { st.personalize.apply_theme(ThemeId::Light); st.wm.damage.mark_full(); }
        CommandAction::ThemeNeon => { st.personalize.apply_theme(ThemeId::Neon); st.wm.damage.mark_full(); }
        CommandAction::ThemeEmerald => { st.personalize.apply_theme(ThemeId::Emerald); st.wm.damage.mark_full(); }
        CommandAction::ShellMacOs => {
            st.personalize.shell = ShellParadigm::MacOsDock;
            st.wm.layout_mode = LayoutMode::Floating;
            st.wm.damage.mark_full();
        }
        CommandAction::ShellHyprland => {
            st.personalize.shell = ShellParadigm::HyprlandTile;
            st.wm.layout_mode = LayoutMode::AutoTile;
            st.wm.apply_auto_tile(ShellParadigm::HyprlandTile);
        }
    }
    emit_ipc_event(GUI_IPC_OP_SHELL_EVENT, action as u64, st.wm.active_workspace as u64);
}

fn dispatch_dock_target(st: &mut CompositorState, target: DockTarget) {
    let paradigm = st.personalize.shell;
    match target {
        DockTarget::Overview => {
            st.wm.overview_open = !st.wm.overview_open;
            st.wm.damage.mark_full();
        }
        DockTarget::Telemetry => { let _ = st.wm.find_or_focus_kind(WindowKind::Telemetry, paradigm); }
        DockTarget::Explorer => { let _ = st.wm.find_or_focus_kind(WindowKind::Explorer, paradigm); }
        DockTarget::Terminal => { let _ = st.wm.find_or_focus_kind(WindowKind::Terminal, paradigm); }
        DockTarget::ApmCenter => { let _ = st.wm.find_or_focus_kind(WindowKind::ApmCenter, paradigm); }
        DockTarget::Chrome => { let _ = st.wm.find_or_focus_kind(WindowKind::Chrome, paradigm); }
        DockTarget::Firefox => { let _ = st.wm.find_or_focus_kind(WindowKind::Firefox, paradigm); }
        DockTarget::RecycleBin => { let _ = st.wm.find_or_focus_kind(WindowKind::RecycleBin, paradigm); }
        DockTarget::Palette => {
            st.wm.palette.open = !st.wm.palette.open;
            st.wm.palette.clear();
            st.wm.damage.mark_full();
        }
        DockTarget::Personalize => { let _ = st.wm.find_or_focus_kind(WindowKind::Personalize, paradigm); }
    }
}

fn dispatch_xml_action(st: &mut CompositorState, act: &[u8]) {
    if let Some(tid) = ThemeId::from_action(act) {
        st.personalize.apply_theme(tid);
        st.shaders[0] = build_glass_sdf_shader(st.personalize.corner_radius);
        st.wm.damage.mark_full();
    } else if let Some(sh) = ShellParadigm::from_action(act) {
        st.personalize.shell = sh;
        if sh == ShellParadigm::HyprlandTile {
            st.wm.layout_mode = LayoutMode::AutoTile;
            st.wm.apply_auto_tile(sh);
        } else {
            st.wm.layout_mode = LayoutMode::Floating;
        }
        st.wm.damage.mark_full();
    } else if act == b"opt:glass" {
        st.personalize.glass_enabled = !st.personalize.glass_enabled;
        st.wm.damage.mark_full();
    } else if act == b"opt:radius" {
        st.personalize.cycle_radius();
        st.shaders[0] = build_glass_sdf_shader(st.personalize.corner_radius);
        st.wm.damage.mark_full();
    } else if act == b"opt:trash_days" {
        st.personalize.cycle_trash_retention();
        st.trash.retention_days = st.personalize.trash_retention_days;
        st.wm.damage.mark_full();
    }
}

fn handle_pointer_down(st: &mut CompositorState, px: i32, py: i32) {
    let sw = st.width as i32;
    let sh = st.height as i32;

    // 1. Command Palette hit-test
    if st.wm.palette.open {
        let ov = CommandPaletteState::overlay_rect(sw, sh);
        if !ov.contains(px, py) {
            st.wm.palette.open = false;
            st.wm.damage.mark_full();
            return;
        }
        let mut matched = [0usize; 14];
        let m_cnt = st.wm.palette.matches(&mut matched);
        let list_y = ov.y + 44;
        let mut row = 0usize;
        while row < PALETTE_VISIBLE_ROWS && st.wm.palette.scroll + row < m_cnt {
            let rr = Rect::new(ov.x + 8, list_y + (row as i32) * PALETTE_ROW_H, ov.w - 16, PALETTE_ROW_H - 2);
            if rr.contains(px, py) {
                let item = &PALETTE_ITEMS[matched[st.wm.palette.scroll + row]];
                st.wm.palette.open = false;
                execute_palette_action(st, item.action);
                return;
            }
            row += 1;
        }
        return;
    }

    // 2. Top bar / Win11 taskbar chrome
    if st.personalize.shell.has_topbar() && py < TOPBAR_H {
        if topbar_overview_rect().contains(px, py) {
            st.wm.overview_open = !st.wm.overview_open;
            st.wm.damage.mark_full();
            return;
        }
        let mut ws = 0usize;
        while ws < WORKSPACE_COUNT {
            if topbar_workspace_rect(ws).contains(px, py) {
                st.wm.overview_open = false;
                st.wm.switch_workspace(ws, st.personalize.shell);
                return;
            }
            ws += 1;
        }
        if topbar_layout_rect().contains(px, py) {
            st.wm.toggle_layout_mode(st.personalize.shell);
            return;
        }
        if topbar_shell_rect().contains(px, py) {
            st.personalize.shell = st.personalize.shell.cycle();
            if st.personalize.shell == ShellParadigm::HyprlandTile {
                st.wm.layout_mode = LayoutMode::AutoTile;
                st.wm.apply_auto_tile(st.personalize.shell);
            }
            st.wm.damage.mark_full();
            return;
        }
        if topbar_palette_rect().contains(px, py) {
            st.wm.palette.open = true;
            st.wm.palette.clear();
            st.wm.damage.mark_full();
            return;
        }
        if topbar_theme_rect(sw).contains(px, py) {
            let next = st.personalize.theme_id.cycle();
            st.personalize.apply_theme(next);
            st.wm.damage.mark_full();
            return;
        }
        if topbar_trash_rect(sw).contains(px, py) {
            let _ = st.wm.find_or_focus_kind(WindowKind::RecycleBin, st.personalize.shell);
            return;
        }
        return;
    }

    if st.personalize.shell.has_macos_dock() {
        let mut idx = 0usize;
        while idx < MAX_DOCK_ITEMS {
            if dock_item_rect(sw, sh, idx).contains(px, py) {
                dispatch_dock_target(st, DOCK_ITEMS[idx].target);
                return;
            }
            idx += 1;
        }
    } else if st.personalize.shell.has_win11_bar() && win11_taskbar_rect(sw, sh).contains(px, py) {
        if win11_shell_switch_rect(sh).contains(px, py) {
            st.personalize.shell = st.personalize.shell.cycle();
            st.wm.damage.mark_full();
            return;
        }
        let mut i = 0usize;
        while i < WIN11_PINNED_COUNT {
            if win11_pinned_rect(sw, sh, i).contains(px, py) {
                dispatch_dock_target(st, WIN11_PINNED_ITEMS[i].target);
                return;
            }
            i += 1;
        }
        let mut ws = 0usize;
        while ws < WORKSPACE_COUNT {
            if win11_ws_rect(sw, sh, ws).contains(px, py) {
                st.wm.switch_workspace(ws, st.personalize.shell);
                return;
            }
            ws += 1;
        }
        return;
    }

    // 3. 3D Overview card selection
    if st.wm.overview_open {
        let card_w = (sw / 2 - 48).max(160);
        let card_h = (sh / 2 - 64).max(100);
        let mut ws = 0usize;
        while ws < WORKSPACE_COUNT {
            let cx = if ws % 2 == 0 { 32 } else { sw / 2 + 16 };
            let cy = if ws < 2 { 52 } else { sh / 2 + 12 };
            if Rect::new(cx, cy, card_w, card_h).contains(px, py) {
                st.wm.overview_open = false;
                st.wm.switch_workspace(ws, st.personalize.shell);
                return;
            }
            ws += 1;
        }
        return;
    }

    // 4. XML action hit-test inside focused Personalize window
    let mut ai = 0usize;
    while ai < st.xml_action_count {
        if st.xml_actions[ai].rect.contains(px, py) {
            let mut copy = [0u8; 32];
            let alen = st.xml_actions[ai].action_len as usize;
            copy[..alen].copy_from_slice(&st.xml_actions[ai].action[..alen]);
            dispatch_xml_action(st, &copy[..alen]);
            return;
        }
        ai += 1;
    }

    // 5. Window hit-test (chrome buttons + title-bar drag)
    if let Some(slot) = st.wm.hit_test_window(px, py) {
        st.wm.bring_to_front(slot);
        let w = st.wm.windows[slot];
        if w.close_btn_rect().contains(px, py) {
            st.wm.windows[slot].visible = false;
            st.wm.damage.mark_full();
        } else if w.max_btn_rect().contains(px, py) {
            st.wm.toggle_maximize(slot, st.personalize.shell);
        } else if w.min_btn_rect().contains(px, py) {
            st.wm.windows[slot].minimized = true;
            st.wm.damage.mark_full();
        } else if w.title_bar_rect().contains(px, py) {
            st.wm.switch_to_floating();
            st.wm.dragging_win = Some(slot);
            st.wm.drag_off_x = px - w.rect.x;
            st.wm.drag_off_y = py - w.rect.y;
        } else if w.kind == WindowKind::RecycleBin {
            let empty_btn = Rect::new(w.rect.right() - 104, w.rect.y + 34, 92, 20);
            if empty_btn.contains(px, py) {
                let removed = st.trash.empty_trash();
                emit_ipc_event(GUI_IPC_OP_TRASH_PURGE, removed as u64, st.trash.now_epoch_sec);
                st.wm.damage.mark_dirty(w.rect);
            }
        } else if w.kind == WindowKind::ApmCenter {
            let launch_btn = Rect::new(w.rect.x + 12, w.rect.bottom() - 34, 140, 22);
            if launch_btn.contains(px, py) {
                emit_ipc_event(GUI_IPC_OP_AEP_LAUNCH, aep_loader::app_count() as u64, 0);
            }
        }
    }
}

/// Drains HID pointer, keyboard, hotplug, and heartbeat events from Ring-0 `SpscRing`.
pub fn process_hid_ring(ring: &SpscRing<IpcMessage, 64>) -> bool {
    // SAFETY: Single compositor owner.
    let st = unsafe { &mut *COMP.0.get() };
    let mut dirty = false;
    while let Some(msg) = ring.pop() {
        st.hid_count = st.hid_count.saturating_add(1);
        if msg.opcode == HID_OP_MOUSE || msg.opcode == HID_OP_TOUCHPAD {
            let max_x = st.width.saturating_sub(14) as i32;
            let max_y = st.height.saturating_sub(16) as i32;
            if (msg.payload[0] & (1u64 << 40)) != 0 {
                let dx = ((msg.payload[0] & 0xFFFF) as u16) as i16 as i32;
                let dy = (((msg.payload[0] >> 16) & 0xFFFF) as u16) as i16 as i32;
                st.cursor_x = st.cursor_x.saturating_add(dx).clamp(4, max_x.max(4));
                st.cursor_y = st.cursor_y.saturating_add(dy).clamp(4, max_y.max(4));
            } else {
                st.cursor_x = (msg.arg0 as i32).clamp(4, max_x.max(4));
                st.cursor_y = (msg.arg1 as i32).clamp(4, max_y.max(4));
            }
            let buttons = ((msg.payload[0] >> 32) & 0xFF) as u8;
            let left_down = (buttons & 1) != 0;
            let prev_down = (st.prev_buttons & 1) != 0;
            if left_down && !prev_down {
                handle_pointer_down(st, st.cursor_x, st.cursor_y);
            } else if left_down && prev_down {
                if let Some(slot) = st.wm.dragging_win {
                    let old = st.wm.windows[slot].rect;
                    let nx = (st.cursor_x - st.wm.drag_off_x).clamp(0, (st.width as i32 - 80).max(0));
                    let ny = (st.cursor_y - st.wm.drag_off_y).clamp(TOPBAR_H, (st.height as i32 - 60).max(TOPBAR_H));
                    st.wm.windows[slot].rect.x = nx;
                    st.wm.windows[slot].rect.y = ny;
                    st.wm.snap_preview = if st.cursor_x < 24 {
                        SnapMode::Left
                    } else if st.cursor_x > st.width as i32 - 24 {
                        SnapMode::Right
                    } else if st.cursor_y < TOPBAR_H + 10 {
                        SnapMode::Top
                    } else {
                        SnapMode::None
                    };
                    st.wm.damage.mark_pair_dirty(old, st.wm.windows[slot].rect);
                }
            } else if !left_down && prev_down {
                if let Some(slot) = st.wm.dragging_win.take() {
                    if st.wm.snap_preview != SnapMode::None {
                        st.wm.apply_snap(slot, st.wm.snap_preview, st.personalize.shell);
                        st.wm.snap_preview = SnapMode::None;
                    }
                    st.wm.damage.mark_full();
                }
            }
            st.prev_buttons = buttons;
            dirty = true;
        } else if msg.opcode == HID_OP_SCROLL {
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == ABI_OP_ATTACH_APP_SURFACE {
            let pid = msg.src_pid;
            let pixels_ptr = msg.arg0 as usize as *const u32;
            let pixel_count = msg.arg1 as usize;
            let width = ((msg.payload[0] >> 32) & 0xFFFF_FFFF) as u32;
            let height = (msg.payload[0] & 0xFFFF_FFFF) as u32;
            let stride_px = msg.payload[1] as u32;
            let ws = msg.payload[2] as u8;
            let caps = if msg.token.perms != 0 { msg.token.perms } else { msg.cap_slot };
            let _ = aep_loader::attach_or_update_surface(
                pid,
                ws,
                width,
                height,
                stride_px,
                pixels_ptr,
                pixel_count,
                caps,
            );
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == APP_IPC_OP_THEME_CYCLE {
            let next = match msg.arg0 {
                0 => ThemeId::Cosmic,
                1 => ThemeId::Light,
                2 => ThemeId::Neon,
                3 => ThemeId::Emerald,
                _ => st.personalize.theme_id.cycle(),
            };
            st.personalize.apply_theme(next);
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == APP_IPC_OP_VFS_SYNC || msg.opcode == APP_IPC_OP_NAV_URL {
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == HID_OP_KEY {
            let ch = (msg.arg0 & 0x7F) as u8;
            let mods = (msg.arg1 & 0xFF) as u8;
            let ctrl = (mods & 1) != 0;
            let alt = (mods & 2) != 0;

            if ctrl && (ch == b'k' || ch == b'K') {
                st.wm.palette.open = !st.wm.palette.open;
                st.wm.palette.clear();
                st.wm.damage.mark_full();
            } else if alt && (b'1'..=b'4').contains(&ch) {
                st.wm.overview_open = false;
                st.wm.switch_workspace((ch - b'1') as usize, st.personalize.shell);
            } else if ch == 0x1B {
                st.wm.palette.open = false;
                st.wm.overview_open = false;
                st.wm.damage.mark_full();
            } else if st.wm.palette.open {
                if ch == 0x08 || ch == 0x7F {
                    st.wm.palette.pop_char();
                } else if ch == b'\r' || ch == b'\n' {
                    let mut matched = [0usize; 14];
                    let cnt = st.wm.palette.matches(&mut matched);
                    if cnt > 0 {
                        let pick = st.wm.palette.selected.min(cnt - 1);
                        let act = PALETTE_ITEMS[matched[pick]].action;
                        st.wm.palette.open = false;
                        execute_palette_action(st, act);
                    }
                } else {
                    st.wm.palette.push_char(ch);
                }
                st.wm.damage.mark_full();
            } else if ch == 0x08 || ch == 0x7F {
                if st.typed_len > 0 {
                    st.typed_len -= 1;
                }
            } else if ch == b'\r' || ch == b'\n' {
                st.typed_len = 0;
                st.last_key = b'>';
            } else if (0x20..=0x7E).contains(&ch) {
                st.last_key = ch;
                if st.typed_len >= st.typed_buf.len() {
                    st.typed_len = 0;
                }
                st.typed_buf[st.typed_len] = ch;
                st.typed_len += 1;
            }
            dirty = true;
        } else if let Some(ev) = DeviceEvent::from_ipc_message(&msg) {
            match ev {
                DeviceEvent::Added { driver_id, class_code } => {
                    if let Some(h) = DriverHandle::from_raw(driver_id) {
                        let idx = h.slot_index() as usize;
                        if idx < MAX_DRIVER_SLOTS {
                            if st.live_drivers[idx].active == 0 {
                                st.live_driver_count = st.live_driver_count.saturating_add(1);
                            }
                            st.live_drivers[idx].driver_id = driver_id;
                            st.live_drivers[idx].class_code = class_code;
                            st.live_drivers[idx].active = 1;
                            st.hotplug_count = st.hotplug_count.saturating_add(1);
                        } else {
                            st.stale_reject_count = st.stale_reject_count.saturating_add(1);
                        }
                    } else {
                        st.stale_reject_count = st.stale_reject_count.saturating_add(1);
                    }
                }
                DeviceEvent::Removed { driver_id } => {
                    if let Some(h) = DriverHandle::from_raw(driver_id) {
                        let idx = h.slot_index() as usize;
                        if idx < MAX_DRIVER_SLOTS
                            && st.live_drivers[idx].active != 0
                            && st.live_drivers[idx].driver_id == driver_id
                        {
                            st.live_drivers[idx].last_detached_id = driver_id;
                            st.live_drivers[idx].driver_id = INVALID_DRIVER_ID;
                            st.live_drivers[idx].class_code = 0;
                            st.live_drivers[idx].active = 0;
                            st.live_driver_count = st.live_driver_count.saturating_sub(1);
                            st.hotplug_count = st.hotplug_count.saturating_add(1);
                        } else {
                            st.stale_reject_count = st.stale_reject_count.saturating_add(1);
                        }
                    } else {
                        st.stale_reject_count = st.stale_reject_count.saturating_add(1);
                    }
                }
            }
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == HID_OP_HOTPLUG {
            st.hotplug_count = st.hotplug_count.saturating_add(1);
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == HID_OP_HEARTBEAT {
            st.heartbeat_ticks = st.heartbeat_ticks.saturating_add(1);
            let now_sec = if msg.arg0 > 0 { msg.arg0 } else { st.heartbeat_ticks };
            let purged = st.trash.purge_expired(now_sec);
            if purged > 0 {
                emit_ipc_event(GUI_IPC_OP_TRASH_PURGE, purged as u64, now_sec);
                st.wm.damage.mark_full();
                dirty = true;
            }
            if st.wm.tick_animations() {
                dirty = true;
            }
        }
    }
    dirty
}

// ---------------------------------------------------------------------------
// Window Content Renderers
// ---------------------------------------------------------------------------

fn draw_window_chrome(fb: &FbInfo, win: &Window, st: &CompositorState, focused: bool) {
    let rad = if st.personalize.glass_enabled { st.personalize.corner_radius } else { 0 };
    let body_alpha = if st.personalize.glass_enabled { st.personalize.theme.glass_alpha } else { 255 };
    let bdr = if focused { st.personalize.theme.window_border } else { st.personalize.theme.window_border_idle };

    emit_gpu(
        fb,
        GuiGpuCommand {
            op: GuiGpuOp::Card3D,
            alpha: body_alpha,
            radius: rad,
            shader_slot: 0,
            rect: win.rect,
            color0: st.personalize.theme.window_body,
            color1: st.personalize.theme.window_bg,
            border: bdr,
            z_depth: win.depth_z,
        },
    );
    emit_gpu(
        fb,
        GuiGpuCommand {
            op: GuiGpuOp::FillRect,
            alpha: 240,
            radius: 0,
            shader_slot: 1,
            rect: win.title_bar_rect(),
            color0: win.accent_argb,
            color1: win.accent_argb,
            border: bdr,
            z_depth: win.depth_z,
        },
    );
    flush_gpu_ring(fb);

    draw_text_fit(fb, win.rect.x + 10, win.rect.y + 9, win.rect.w - 64, win.title_bytes(), COL_WHITE);
    fill_rect_raw(fb, win.min_btn_rect(), COL_EMERALD, 255);
    fill_rect_raw(fb, win.max_btn_rect(), COL_AMBER, 255);
    fill_rect_raw(fb, win.close_btn_rect(), COL_MUTED_RED, 255);
}

fn draw_telemetry_window(fb: &FbInfo, win: &Window, tel: &KernelTelemetryView, st: &CompositorState, focused: bool) {
    draw_window_chrome(fb, win, st, focused);
    let lx = win.rect.x + 12;
    let mut y = win.rect.y + 34;
    let max_y = win.rect.bottom() - 10;
    let max_w = win.rect.w - 24;
    let mut lf = LineFmt::new();

    fill_rect_raw(fb, Rect::new(lx, y, max_w.max(20), 36), 0xFF0C_4A6E, 230);
    stroke_rect_raw(fb, Rect::new(lx, y, max_w.max(20), 36), COL_SKY);
    draw_text_fit(fb, lx + 8, y + 6, max_w - 12, b"KERNEL: AKB9-IR (ZERO PRE-COMPILED MACHINE CODE)", COL_WHITE);
    lf.clear();
    lf.push_bytes(b"CODE SYNTHESIS: LIVE JIT/AOT EMITTED FOR ");
    lf.push_bytes(isa_label(tel.isa));
    draw_text_fit(fb, lx + 8, y + 20, max_w - 12, lf.as_bytes(), COL_EMERALD);
    y += 44;

    lf.clear();
    lf.push_bytes(b"SYNTHESIZED BYTES: ");
    lf.push_u64(tel.synthesized_bytes as u64);
    lf.push_bytes(b" B  |  ");
    lf.push_bytes(if tel.kernel_is_ir != 0 { b"IR-ONLY" } else { b"STATIC" });
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_EMERALD);
    y += 14;

    lf.clear();
    lf.push_bytes(b"NATIVE CACHE: ");
    lf.push_bytes(match tel.cache_status {
        2 => b"HIT (AKNC9)",
        1 => b"READY (AKNC9)",
        _ => b"BYPASS",
    });
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_EMERALD);
    y += 14;

    lf.clear();
    lf.push_bytes(b"IR STREAM  : ");
    lf.push_u64(tel.ir_inst_count as u64);
    lf.push_bytes(b" insts  CRC32: 0x");
    lf.push_hex(tel.ir_crc32 as u64, 8);
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_SKY);
    y += 14;

    lf.clear();
    lf.push_bytes(b"SMP CORES  : ");
    lf.push_u64(tel.smp_cpu_count as u64);
    lf.push_bytes(b"  MMU: ");
    lf.push_u64(tel.mmu_mapped_pages as u64);
    lf.push_bytes(b"  ADM8: ");
    lf.push_u64(tel.bound_drivers as u64);
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), st.personalize.theme.text_fg);
    y += 14;

    lf.clear();
    lf.push_bytes(b"AFS24 GEN  : v");
    lf.push_u64(tel.afs24_generation as u64);
    lf.push_bytes(b"  RAM: ");
    lf.push_u64(tel.total_ram_mb);
    lf.push_bytes(b"MB  KASLR: ");
    lf.push_bytes(if tel.kaslr_active != 0 { b"ON" } else { b"OFF" });
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), st.personalize.theme.text_fg);
    y += 14;

    lf.clear();
    lf.push_bytes(b"ECAM BASE  : 0x");
    lf.push_hex(tel.ecam_base, 16);
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), st.personalize.theme.text_muted);
    y += 14;

    lf.clear();
    lf.push_bytes(b"AHWP9 NODES: ");
    lf.push_u64(tel.node_count as u64);
    lf.push_bytes(b"  CRC32: 0x");
    lf.push_hex(tel.profile_crc32 as u64, 8);
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_SKY);
    y += 16;

    if y + 20 < max_y {
        fill_rect_raw(fb, Rect::new(lx, y, max_w.max(20), 1), st.personalize.theme.window_border_idle, 255);
        y += 6;
        draw_text_fit(fb, lx, y, max_w, b"BDF      CLS   BAR0 PHYS           IRQ", COL_EMERALD);
        y += 13;
        let shown = (tel.node_count as usize).min(MAX_TELEMETRY_NODES);
        let mut i = 0usize;
        while i < shown && y + 10 < max_y {
            let nd = tel.nodes[i];
            lf.clear();
            lf.push_hex(nd.bus as u64, 2);
            lf.push_byte(b':');
            lf.push_hex(nd.dev as u64, 2);
            lf.push_byte(b'.');
            lf.push_hex(nd.func as u64, 1);
            lf.push_bytes(b"  ");
            lf.push_bytes(class_label(nd.logical_class));
            lf.push_bytes(b"  0x");
            lf.push_hex(nd.bar0_phys, 16);
            lf.push_bytes(b"  ");
            lf.push_u64(nd.irq_vector as u64);
            draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), st.personalize.theme.text_fg);
            y += 12;
            i += 1;
        }
    }
}

fn blit_aep_surface(fb: &FbInfo, win: &Window, aep_slot_idx: usize) -> bool {
    let Some(slot) = aep_loader::surface_slot(aep_slot_idx) else {
        return false;
    };
    if slot.pixels_ptr.is_null() || slot.pixel_count == 0 || (slot.granted_caps & CapPerm::FB_PRESENT) == 0 {
        return false;
    }
    let cx = win.rect.x + 2;
    let cy = win.rect.y + TITLE_H + 1;
    let cw = (win.rect.w - 4).max(0);
    let ch = (win.rect.h - TITLE_H - 3).max(0);
    let blit_w = cw.min(slot.width as i32);
    let blit_h = ch.min(slot.height as i32);
    let stride = slot.stride_px as usize;
    let mut y = 0i32;
    while y < blit_h {
        let row_off = (y as usize).saturating_mul(stride);
        let mut x = 0i32;
        while x < blit_w {
            let idx = row_off.saturating_add(x as usize);
            if idx < slot.pixel_count {
                // SAFETY: `slot.pixels_ptr` is bounds-checked against `slot.pixel_count`.
                let px = unsafe { core::ptr::read(slot.pixels_ptr.add(idx)) };
                put_pixel(fb, cx + x, cy + y, px);
            }
            x += 1;
        }
        y += 1;
    }
    true
}

fn draw_terminal_window(fb: &FbInfo, win: &Window, tel: &KernelTelemetryView, st: &CompositorState, focused: bool) {
    draw_window_chrome(fb, win, st, focused);
    if win.aep_slot >= 0 && blit_aep_surface(fb, win, win.aep_slot as usize) {
        return;
    }
    let lx = win.rect.x + 12;
    let max_w = win.rect.w - 24;
    let mut y = win.rect.y + 34;
    let mut lf = LineFmt::new();

    draw_text_fit(fb, lx, y, max_w, b"ASUTRA-GUI v9.0 -> Independent Core 03", COL_SKY);
    y += 15;
    draw_text_fit(fb, lx, y, max_w, b"$ abanto-ctl --verify-isolation", COL_EMERALD);
    y += 14;
    draw_text_fit(fb, lx, y, max_w, b"  Kernel!=OS!=GUI: PASS (Cap FB_PRESENT)", st.personalize.theme.text_fg);
    y += 14;

    lf.clear();
    lf.push_bytes(b"  Workspaces: 4 (active=");
    lf.push_u64(st.wm.active_workspace as u64 + 1);
    lf.push_bytes(b")  Shell: ");
    lf.push_bytes(st.personalize.shell.name_bytes());
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), st.personalize.theme.text_muted);
    y += 14;

    lf.clear();
    lf.push_bytes(b"  HID Ring: rx=");
    lf.push_u64(st.hid_count as u64);
    lf.push_bytes(b" hotplug=");
    lf.push_u64(st.hotplug_count as u64);
    lf.push_bytes(b" drv=");
    lf.push_u64(st.live_driver_count as u64);
    lf.push_bytes(b" key='");
    lf.push_byte(st.last_key);
    lf.push_byte(b'\'');
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_AMBER);
    y += 14;

    lf.clear();
    lf.push_bytes(b"  Trash 30d: ");
    lf.push_u64(st.trash.active_count() as u64);
    lf.push_bytes(b" items  AFS24 gen=");
    lf.push_u64(tel.afs24_generation as u64);
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_EMERALD);
    y += 18;

    if y + 14 < win.rect.bottom() {
        lf.clear();
        lf.push_bytes(b"abanto@ak9:/system$ ");
        if st.typed_len > 0 {
            lf.push_bytes(&st.typed_buf[..st.typed_len]);
        } else {
            lf.push_byte(b'_');
        }
        draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_WHITE);
    }
}

fn draw_firefox_window(fb: &FbInfo, win: &Window, tel: &KernelTelemetryView, st: &CompositorState, focused: bool) {
    draw_window_chrome(fb, win, st, focused);
    if win.aep_slot >= 0 && blit_aep_surface(fb, win, win.aep_slot as usize) {
        return;
    }
    let lx = win.rect.x + 12;
    let max_w = (win.rect.w - 24).max(20);
    let mut y = win.rect.y + 34;

    fill_rect_raw(fb, Rect::new(lx, y, max_w, 22), COL_CARD, 240);
    stroke_rect_raw(fb, Rect::new(lx, y, max_w, 22), COL_VIOLET);
    draw_text_fit(fb, lx + 8, y + 7, max_w - 14, b"abanto://system/hardware.profile  [Zero-MMIO]", COL_WHITE);
    y += 30;

    draw_text_fit(
        fb,
        lx,
        y,
        max_w,
        if tel.kernel_is_ir != 0 {
            b"Engine : AKB9-IR -> LIVE SYNTHESIZED NATIVE"
        } else {
            b"Engine : AK v9.0 Static"
        },
        COL_SKY,
    );
    y += 14;

    let mut lf = LineFmt::new();
    lf.push_bytes(b"AEP8   : ");
    lf.push_u64(aep_loader::app_count() as u64);
    lf.push_bytes(b" sandboxed apps (CapPerm gated)");
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_EMERALD);
    y += 14;

    lf.clear();
    lf.push_bytes(b"Surface: ");
    lf.push_u64(fb.width as u64);
    lf.push_byte(b'x');
    lf.push_u64(fb.height as u64);
    lf.push_bytes(b"  Theme: ");
    lf.push_bytes(st.personalize.theme_id.name_bytes());
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), st.personalize.theme.text_muted);
}

fn draw_personalize_window(fb: &FbInfo, win: &Window, st: &mut CompositorState, focused: bool) {
    draw_window_chrome(fb, win, st, focused);
    let inner = Rect::new(win.rect.x + 8, win.rect.y + 32, win.rect.w - 16, win.rect.h - 40);
    let xml = st.personalize.build_settings_xml();
    let theme = st.personalize.theme;
    let count = eval_xml_ui(xml, inner, &theme, &mut st.xml_actions, |node: XmlDrawNode<'_>| {
        match node.tag {
            XmlTagKind::Panel => {
                fill_rounded_rect_raw(fb, node.rect, node.radius, node.bg, node.alpha);
                stroke_rect_raw(fb, node.rect, node.border);
            }
            XmlTagKind::Button => {
                fill_rounded_rect_raw(fb, node.rect, 4, node.bg, 240);
                stroke_rect_raw(fb, node.rect, node.border);
                draw_text_fit(fb, node.rect.x + 6, node.rect.y + 8, node.rect.w - 10, node.text, node.fg);
            }
            XmlTagKind::Label => {
                draw_text_fit(fb, node.rect.x, node.rect.y + 3, node.rect.w, node.text, node.fg);
            }
            XmlTagKind::Progress => {
                fill_rect_raw(fb, node.rect, node.bg, 255);
                let fill_w = (node.rect.w.saturating_mul(node.value.max(0))) / node.max.max(1);
                fill_rect_raw(fb, Rect::new(node.rect.x, node.rect.y, fill_w.min(node.rect.w), node.rect.h), node.border, 255);
            }
            _ => {}
        }
    });
    st.xml_action_count = count;

    let mut lf = LineFmt::new();
    lf.push_bytes(b"ACTIVE: ");
    lf.push_bytes(st.personalize.theme_id.name_bytes());
    lf.push_bytes(b"  GLASS: ");
    lf.push_bytes(if st.personalize.glass_enabled { b"ON" } else { b"OFF" });
    lf.push_bytes(b"  R=");
    lf.push_u64(st.personalize.corner_radius as u64);
    lf.push_bytes(b"px  TRASH=");
    lf.push_u64(st.trash.retention_days as u64);
    lf.push_byte(b'd');
    draw_text_fit(fb, inner.x + 6, win.rect.bottom() - 22, inner.w - 12, lf.as_bytes(), COL_SKY);
}

fn draw_trash_window(fb: &FbInfo, win: &Window, st: &CompositorState, focused: bool) {
    draw_window_chrome(fb, win, st, focused);
    let lx = win.rect.x + 12;
    let max_w = win.rect.w - 24;
    let mut y = win.rect.y + 34;

    let mut lf = LineFmt::new();
    lf.push_bytes(b"abanto://trash  (");
    lf.push_u64(st.trash.active_count() as u64);
    lf.push_bytes(b" items, ");
    lf.push_u64(st.trash.retention_days as u64);
    lf.push_bytes(b"d retention)");
    draw_text_fit(fb, lx, y, max_w - 104, lf.as_bytes(), COL_WHITE);

    let empty_btn = Rect::new(win.rect.right() - 104, y, 92, 20);
    fill_rounded_rect_raw(fb, empty_btn, 4, 0xFF7F_1D1D, 240);
    stroke_rect_raw(fb, empty_btn, COL_MUTED_RED);
    draw_text_fit(fb, empty_btn.x + 10, empty_btn.y + 6, empty_btn.w - 12, b"EMPTY BIN", COL_WHITE);
    y += 28;

    draw_text_fit(fb, lx, y, max_w, b"TYPE  NAME                  BYTES   TTL", COL_EMERALD);
    y += 14;
    let mut i = 0usize;
    while i < MAX_TRASH_ENTRIES && y + 12 < win.rect.bottom() - 10 {
        let e = &st.trash.entries[i];
        if e.active {
            lf.clear();
            lf.push_bytes(e.kind.label());
            lf.push_bytes(b"  ");
            lf.push_bytes(e.item_name_bytes());
            lf.push_bytes(b"  ");
            lf.push_u64(e.size_bytes as u64);
            lf.push_bytes(b"B  ");
            match e.remaining_days(st.trash.now_epoch_sec, st.trash.retention_days) {
                Some(d) => {
                    lf.push_u64(d as u64);
                    lf.push_byte(b'd');
                }
                None => lf.push_bytes(b"KEEP"),
            }
            draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), st.personalize.theme.text_fg);
            y += 14;
        }
        i += 1;
    }
}

fn draw_explorer_or_apm_window(fb: &FbInfo, win: &Window, st: &CompositorState, focused: bool) {
    draw_window_chrome(fb, win, st, focused);
    let lx = win.rect.x + 12;
    let max_w = win.rect.w - 24;
    let mut y = win.rect.y + 34;

    if win.kind == WindowKind::Explorer {
        if win.aep_slot >= 0 && blit_aep_surface(fb, win, win.aep_slot as usize) {
            return;
        }
        draw_text_fit(fb, lx, y, max_w, b"URI: abanto://system  (zero POSIX / zero heap)", COL_SKY);
        y += 18;
        let files: [&[u8]; 5] = [
            b"abanto-kernel.akb   [AKB9-IR Bytecode]",
            b"abanto-os.aos       [AOS9 3-ISA PIE]",
            b"abanto-drivers.adm  [ADM9 3-ISA PIE]",
            b"asutra-gui.aui      [AUI9 Core 03]",
            b"hardware.profile    [AHWP9 CRC32]",
        ];
        let mut i = 0usize;
        while i < files.len() && y + 12 < win.rect.bottom() {
            draw_text_fit(fb, lx, y, max_w, files[i], st.personalize.theme.text_fg);
            y += 16;
            i += 1;
        }
    } else {
        draw_text_fit(fb, lx, y, max_w, b"AEP8 SANDBOXED SURFACE REGISTRY (TOP LAYER)", COL_EMERALD);
        y += 18;
        let mut lf = LineFmt::new();
        let mut i = 0usize;
        while i < aep_loader::MAX_AEP_SURFACES && y + 12 < win.rect.bottom() - 42 {
            if let Some(slot) = aep_loader::surface_slot(i) {
                lf.clear();
                lf.push_bytes(b"PID ");
                lf.push_u64(slot.pid as u64);
                lf.push_bytes(b"  ");
                lf.push_bytes(slot.name_bytes());
                lf.push_bytes(b"  ");
                lf.push_u64(slot.width as u64);
                lf.push_byte(b'x');
                lf.push_u64(slot.height as u64);
                draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), st.personalize.theme.text_fg);
                y += 16;
            }
            i += 1;
        }
        let btn = Rect::new(lx, win.rect.bottom() - 34, 140, 22);
        fill_rounded_rect_raw(fb, btn, 4, 0xFF06_5F46, 240);
        stroke_rect_raw(fb, btn, COL_EMERALD);
        draw_text_fit(fb, btn.x + 12, btn.y + 7, btn.w - 16, b"SIGNAL AEP8 IPC", COL_WHITE);
    }
}

// ---------------------------------------------------------------------------
// 3D Perspective Activities Overview (softfloat-safe Q16.16)
// ---------------------------------------------------------------------------

fn draw_3d_overview(fb: &FbInfo, st: &CompositorState) {
    let sw = fb.width as i32;
    let sh = fb.height as i32;
    let card_w = (sw / 2 - 48).max(160);
    let card_h = (sh / 2 - 64).max(100);
    let s_q = q16_sin_deg(st.wm.overview_angle_deg);
    let c_q = q16_cos_deg(st.wm.overview_angle_deg);
    let bob = q16_mul(s_q, 4 * Q16_ONE) >> 16;
    let persp_x = q16_mul(c_q, 3 * Q16_ONE) >> 16;

    draw_text_fit(fb, 32, 34, sw - 64, b"3D WORKSPACE OVERVIEW (Q16.16 SOFTFLOAT PROJECTION - CLICK TO SWITCH)", COL_SKY);

    let mut ws = 0usize;
    while ws < WORKSPACE_COUNT {
        let cx = if ws % 2 == 0 { 32 + persp_x } else { sw / 2 + 16 - persp_x };
        let cy = if ws < 2 { 52 + bob } else { sh / 2 + 12 - bob };
        let active = ws as u8 == st.wm.active_workspace;
        let bdr = if active { COL_SKY } else { st.personalize.theme.window_border_idle };
        emit_gpu(
            fb,
            GuiGpuCommand {
                op: GuiGpuOp::Card3D,
                alpha: 230,
                radius: st.personalize.corner_radius,
                shader_slot: 0,
                rect: Rect::new(cx, cy, card_w, card_h),
                color0: st.personalize.theme.window_bg,
                color1: st.personalize.theme.window_body,
                border: bdr,
                z_depth: if active { 48 } else { 20 },
            },
        );
        flush_gpu_ring(fb);

        let mut lf = LineFmt::new();
        lf.push_bytes(b"WORKSPACE ");
        lf.push_u64(ws as u64 + 1);
        lf.push_bytes(b"  (");
        lf.push_u64(st.wm.window_count_in_workspace(ws) as u64);
        lf.push_bytes(b" windows)");
        draw_text_fit(fb, cx + 12, cy + 12, card_w - 24, lf.as_bytes(), if active { COL_SKY } else { COL_WHITE });

        // Miniaturized window thumbnails inside each 3D workspace card
        let mut wi = 0usize;
        let mut thumb_x = cx + 12;
        while wi < MAX_WINDOWS {
            let w = &st.wm.windows[wi];
            if w.active && w.workspace == ws as u8 {
                let tw = 46.min(card_w / 3 - 10).max(24);
                let th = 32;
                if thumb_x + tw < cx + card_w - 8 {
                    fill_rect_raw(fb, Rect::new(thumb_x, cy + 38, tw, th), w.accent_argb, 190);
                    stroke_rect_raw(fb, Rect::new(thumb_x, cy + 38, tw, th), COL_WHITE);
                    thumb_x += tw + 8;
                }
            }
            wi += 1;
        }
        ws += 1;
    }
}

fn draw_command_palette(fb: &FbInfo, st: &CompositorState) {
    if !st.wm.palette.open {
        return;
    }
    let ov = CommandPaletteState::overlay_rect(fb.width as i32, fb.height as i32);
    emit_gpu(
        fb,
        GuiGpuCommand {
            op: GuiGpuOp::Card3D,
            alpha: 242,
            radius: st.personalize.corner_radius,
            shader_slot: 0,
            rect: ov,
            color0: 0xFF0F_172A,
            color1: 0xFF1E_293B,
            border: COL_SKY,
            z_depth: 96,
        },
    );
    flush_gpu_ring(fb);

    fill_rect_raw(fb, Rect::new(ov.x + 8, ov.y + 8, ov.w - 16, 26), COL_CARD, 255);
    stroke_rect_raw(fb, Rect::new(ov.x + 8, ov.y + 8, ov.w - 16, 26), COL_SKY);
    let mut lf = LineFmt::new();
    lf.push_bytes(b"> ");
    lf.push_bytes(st.wm.palette.query_bytes());
    lf.push_byte(b'_');
    draw_text_fit(fb, ov.x + 14, ov.y + 17, ov.w - 28, lf.as_bytes(), COL_WHITE);

    let mut matched = [0usize; 14];
    let cnt = st.wm.palette.matches(&mut matched);
    let mut row = 0usize;
    let list_y = ov.y + 44;
    while row < PALETTE_VISIBLE_ROWS && st.wm.palette.scroll + row < cnt {
        let idx = matched[st.wm.palette.scroll + row];
        let it = &PALETTE_ITEMS[idx];
        let rr = Rect::new(ov.x + 8, list_y + (row as i32) * PALETTE_ROW_H, ov.w - 16, PALETTE_ROW_H - 2);
        if st.wm.palette.scroll + row == st.wm.palette.selected {
            fill_rect_raw(fb, rr, 0xFF1E_3A8A, 220);
        }
        draw_text_fit(fb, rr.x + 8, rr.y + 6, 48, it.category, it.accent);
        draw_text_fit(fb, rr.x + 62, rr.y + 6, rr.w - 70, it.label, COL_WHITE);
        row += 1;
    }
}

// ---------------------------------------------------------------------------
// Top Bar, Dock, Windows 11 Bar & Cursor
// ---------------------------------------------------------------------------

fn draw_topbar(fb: &FbInfo, st: &CompositorState) {
    let sw = fb.width as i32;
    fill_rect_raw(fb, Rect::new(0, 0, sw, TOPBAR_H), st.personalize.theme.topbar_bg, 240);
    fill_rect_raw(fb, Rect::new(0, TOPBAR_H - 1, sw, 1), st.personalize.theme.window_border_idle, 255);

    let ov_r = topbar_overview_rect();
    fill_rounded_rect_raw(fb, ov_r, 4, if st.wm.overview_open { COL_SKY } else { 0xFF1E_293B }, 255);
    draw_text_fit(fb, ov_r.x + 8, ov_r.y + 7, ov_r.w - 10, b"3D ACT", COL_WHITE);

    let mut ws = 0usize;
    while ws < WORKSPACE_COUNT {
        let r = topbar_workspace_rect(ws);
        let active = ws as u8 == st.wm.active_workspace;
        fill_rounded_rect_raw(fb, r, 4, if active { COL_SKY } else { 0xFF1E_293B }, 255);
        let ch = [b'1' + ws as u8];
        draw_text(fb, r.x + 7, r.y + 7, &ch, COL_WHITE, 1);
        ws += 1;
    }

    let lay_r = topbar_layout_rect();
    fill_rounded_rect_raw(fb, lay_r, 4, if st.wm.layout_mode == LayoutMode::AutoTile { 0xFF06_5F46 } else { 0xFF1E_293B }, 255);
    draw_text_fit(fb, lay_r.x + 8, lay_r.y + 7, lay_r.w - 10, if st.wm.layout_mode == LayoutMode::AutoTile { b"TILE" } else { b"FLOAT" }, COL_WHITE);

    let sh_r = topbar_shell_rect();
    fill_rounded_rect_raw(fb, sh_r, 4, 0xFF1E_293B, 255);
    draw_text_fit(fb, sh_r.x + 6, sh_r.y + 7, sh_r.w - 8, st.personalize.shell.name_bytes(), COL_SKY);

    let pal_r = topbar_palette_rect();
    fill_rounded_rect_raw(fb, pal_r, 4, 0xFF1E_293B, 255);
    draw_text_fit(fb, pal_r.x + 8, pal_r.y + 7, pal_r.w - 10, b"CTRL+K", COL_AMBER);

    let th_r = topbar_theme_rect(sw);
    fill_rounded_rect_raw(fb, th_r, 4, 0xFF1E_293B, 255);
    draw_text_fit(fb, th_r.x + 6, th_r.y + 7, th_r.w - 8, st.personalize.theme_id.name_bytes(), COL_EMERALD);

    let tr_r = topbar_trash_rect(sw);
    fill_rounded_rect_raw(fb, tr_r, 4, 0xFF4C_1D95, 255);
    let mut lf = LineFmt::new();
    lf.push_bytes(b"BIN:");
    lf.push_u64(st.trash.active_count() as u64);
    draw_text_fit(fb, tr_r.x + 8, tr_r.y + 7, tr_r.w - 10, lf.as_bytes(), COL_WHITE);
}

fn draw_dock(fb: &FbInfo, st: &CompositorState) {
    let sw = fb.width as i32;
    let sh = fb.height as i32;
    let cont = dock_container_rect(sw, sh);
    emit_gpu(
        fb,
        GuiGpuCommand {
            op: GuiGpuOp::GlassPanel,
            alpha: 225,
            radius: 10,
            shader_slot: 2,
            rect: cont,
            color0: st.personalize.theme.dock_bg,
            color1: st.personalize.theme.dock_bg,
            border: st.personalize.theme.window_border_idle,
            z_depth: 60,
        },
    );
    flush_gpu_ring(fb);

    let mut i = 0usize;
    while i < MAX_DOCK_ITEMS {
        let r = dock_item_rect(sw, sh, i);
        let it = &DOCK_ITEMS[i];
        fill_rounded_rect_raw(fb, r, 6, it.fill, 240);
        stroke_rect_raw(fb, r, it.accent);
        draw_text_fit(fb, r.x + 4, r.y + 12, r.w - 6, it.badge, COL_WHITE);
        i += 1;
    }
}

fn draw_win11_bar(fb: &FbInfo, st: &CompositorState) {
    let sw = fb.width as i32;
    let sh = fb.height as i32;
    let bar = win11_taskbar_rect(sw, sh);
    fill_rect_raw(fb, bar, st.personalize.theme.topbar_bg, 245);
    fill_rect_raw(fb, Rect::new(bar.x, bar.y, bar.w, 1), st.personalize.theme.window_border_idle, 255);

    let sw_r = win11_shell_switch_rect(sh);
    fill_rounded_rect_raw(fb, sw_r, 4, 0xFF1E_3A8A, 255);
    draw_text_fit(fb, sw_r.x + 6, sw_r.y + 8, sw_r.w - 10, b"WIN11", COL_WHITE);

    let mut i = 0usize;
    while i < WIN11_PINNED_COUNT {
        let r = win11_pinned_rect(sw, sh, i);
        let it = &WIN11_PINNED_ITEMS[i];
        fill_rounded_rect_raw(fb, r, 4, it.fill, 240);
        stroke_rect_raw(fb, r, it.accent);
        draw_text_fit(fb, r.x + 4, r.y + 8, r.w - 6, it.badge, COL_WHITE);
        i += 1;
    }

    let mut ws = 0usize;
    while ws < WORKSPACE_COUNT {
        let r = win11_ws_rect(sw, sh, ws);
        let active = ws as u8 == st.wm.active_workspace;
        fill_rounded_rect_raw(fb, r, 4, if active { COL_SKY } else { 0xFF1E_293B }, 255);
        draw_text(fb, r.x + 7, r.y + 8, &[b'1' + ws as u8], COL_WHITE, 1);
        ws += 1;
    }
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
    let mut dy = 0i32;
    while dy < 12 {
        let w = if dy < 9 { dy + 1 } else { 4 };
        let mut dx = 0i32;
        while dx < w {
            let col = if dx == 0 || dy == dx || dy == 11 { 0xFF0F_172A } else { COL_WHITE };
            put_pixel(fb, cx + dx, cy + dy, col);
            dx += 1;
        }
        dy += 1;
    }
}

/// Zero-flicker incremental redraw driven by damage tracker and cursor sprite restore.
pub fn render_dirty_region(fb: &FbInfo, tel: &KernelTelemetryView) {
    if fb.phys_addr == 0 || fb.width == 0 || fb.height == 0 || fb.stride_pixels == 0 {
        return;
    }
    // SAFETY: Single compositor owner.
    let full = unsafe { (*COMP.0.get()).wm.damage.is_full_dirty() };
    if full {
        render_desktop_with_telemetry(fb, tel);
        return;
    }
    // SAFETY: Single compositor owner.
    let st = unsafe { &mut *COMP.0.get() };
    if st.cursor_saved_valid != 0 {
        restore_cursor_under(fb, st.last_drawn_cx, st.last_drawn_cy, &st.cursor_saved);
    }
    if st.wm.snap_preview != SnapMode::None {
        let pr = st.wm.snap_preview_rect(st.wm.snap_preview, st.personalize.shell);
        stroke_rect_raw(fb, pr, COL_SKY);
    }
    save_cursor_under(fb, st.cursor_x, st.cursor_y, &mut st.cursor_saved);
    st.cursor_saved_valid = 1;
    st.last_drawn_cx = st.cursor_x;
    st.last_drawn_cy = st.cursor_y;
    draw_cursor(fb, st.cursor_x, st.cursor_y);
    st.wm.damage.clear();
}

/// Full composited frame: gradient wallpaper, topbar/dock/taskbar, Z-order occlusion-culled
/// windows across 4 workspaces, optional 3D overview, `Ctrl+K` command palette, and cursor.
pub fn render_desktop_with_telemetry(fb: &FbInfo, tel: &KernelTelemetryView) {
    if fb.phys_addr == 0 || fb.width == 0 || fb.height == 0 || fb.stride_pixels == 0 {
        return;
    }
    // SAFETY: Single compositor owner.
    let st = unsafe { &mut *COMP.0.get() };
    st.xml_action_count = 0;

    // Gradient wallpaper via GPU command ring
    emit_gpu(
        fb,
        GuiGpuCommand {
            op: GuiGpuOp::GradientRect,
            alpha: 255,
            radius: 0,
            shader_slot: 3,
            rect: Rect::new(0, 0, fb.width as i32, fb.height as i32),
            color0: st.personalize.theme.wallpaper_top,
            color1: st.personalize.theme.wallpaper_bot,
            border: 0,
            z_depth: 0,
        },
    );
    flush_gpu_ring(fb);

    // Subtle spatial dot matrix
    let mut gy = 48u32;
    while gy < fb.height {
        let mut gx = 24u32;
        while gx < fb.width {
            put_pixel(fb, gx as i32, gy as i32, 0xFF1E_293B);
            gx += 32;
        }
        gy += 32;
    }

    if st.wm.overview_open {
        draw_3d_overview(fb, st);
    } else {
        let occluded = st.wm.compute_occluded_mask(st.personalize.glass_enabled);
        let z_count = st.wm.z_count.min(MAX_WINDOWS);
        let mut zi = 0usize;
        while zi < z_count {
            let slot = st.wm.z_order[zi];
            let win = st.wm.windows[slot];
            if win.active
                && win.visible
                && !win.minimized
                && win.workspace == st.wm.active_workspace
                && !occluded[slot]
            {
                let focused = st.wm.focused_slot == Some(slot);
                match win.kind {
                    WindowKind::Telemetry => draw_telemetry_window(fb, &win, tel, st, focused),
                    WindowKind::Terminal => draw_terminal_window(fb, &win, tel, st, focused),
                    WindowKind::Firefox | WindowKind::Chrome => draw_firefox_window(fb, &win, tel, st, focused),
                    WindowKind::Personalize => draw_personalize_window(fb, &win, st, focused),
                    WindowKind::RecycleBin => draw_trash_window(fb, &win, st, focused),
                    WindowKind::Explorer | WindowKind::ApmCenter | WindowKind::ExternalAep => {
                        draw_explorer_or_apm_window(fb, &win, st, focused);
                    }
                }
            }
            zi += 1;
        }

        if st.wm.snap_preview != SnapMode::None {
            let pr = st.wm.snap_preview_rect(st.wm.snap_preview, st.personalize.shell);
            fill_rect_raw(fb, pr, COL_SKY, 48);
            stroke_rect_raw(fb, pr, COL_SKY);
        }
    }

    if st.personalize.shell.has_topbar() {
        draw_topbar(fb, st);
    }
    if st.personalize.shell.has_macos_dock() {
        draw_dock(fb, st);
    } else if st.personalize.shell.has_win11_bar() {
        draw_win11_bar(fb, st);
    }

    draw_command_palette(fb, st);

    save_cursor_under(fb, st.cursor_x, st.cursor_y, &mut st.cursor_saved);
    st.cursor_saved_valid = 1;
    st.last_drawn_cx = st.cursor_x;
    st.last_drawn_cy = st.cursor_y;
    draw_cursor(fb, st.cursor_x, st.cursor_y);
    st.wm.damage.clear();
}
