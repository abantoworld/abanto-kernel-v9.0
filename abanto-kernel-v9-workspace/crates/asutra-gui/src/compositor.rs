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
use crate::launcher::{
    desktop_icon_rect, hit_test_launcher, launcher_category_rect, launcher_footer_rect,
    launcher_footer_tab_rect, launcher_grid_cell_rect, launcher_grid_rect, launcher_header_rect,
    launcher_popup_rect, launcher_power_btn_rect, launcher_sidebar_rect, AppLaunchTarget,
    LauncherHitAction, LauncherState, LauncherTab, FALLBACK_CATS, LAUNCHER_APPS,
    LAUNCHER_APP_COUNT, LAUNCHER_CAT_COUNT, LAUNCHER_COLS, LAUNCHER_PLACES, LAUNCHER_PLACE_COUNT,
};
use crate::layout::{
    breeze_clock_rect, breeze_launcher_btn_rect, breeze_panel_rect, breeze_task_rect,
    breeze_tray_rect, breeze_ws_rect, dock_container_rect, dock_item_rect, topbar_layout_rect,
    topbar_overview_rect, topbar_palette_rect, topbar_poweroff_rect, topbar_restart_rect,
    topbar_shell_rect, topbar_sleep_rect, topbar_theme_rect, topbar_trash_rect,
    topbar_workspace_rect, win11_pinned_rect, win11_shell_switch_rect, win11_taskbar_rect,
    win11_ws_rect, DockTarget, Rect, ShellParadigm, DOCK_ITEMS, MAX_DOCK_ITEMS, TITLE_H,
    TOPBAR_H, WIN11_PINNED_COUNT, WIN11_PINNED_ITEMS, WORKSPACE_COUNT,
};
use crate::personalize::{
    PersonalizeState, ThemeId, DESKTOP_LAYOUT_XML, LAUNCHER_LAYOUT_XML, PANEL_LAYOUT_XML,
    PLASMA_3D_THEME_XML,
};
use crate::raster3d::{
    draw_centered_text_shadow, draw_icon_3d, draw_shadow_3d, draw_text_shadow,
    draw_twilight_wallpaper_3d, fill_beveled_tile_3d, fill_glass_panel_3d, fill_rounded_grad,
    stroke_rounded_rect, Icon3dKind,
};
use crate::trash::{TrashRegistry, MAX_TRASH_ENTRIES};
use crate::window::{
    CommandAction, CommandPaletteState, LayoutMode, SnapMode, Window, WindowKind, WindowManager,
    COMMAND_COUNT, MAX_WINDOWS, PALETTE_ITEMS, PALETTE_ROW_H, PALETTE_VISIBLE_ROWS,
};
use crate::xml_ui::{
    eval_xml_ui, parse_desktop_xml, parse_launcher_xml, parse_panel_xml, parse_plasma_3d_xml,
    Plasma3dSpec, XmlActionHit, XmlDesktopSpec, XmlDrawNode, XmlLauncherSpec, XmlPanelSpec,
    XmlTagKind, MAX_XML_ACTIONS,
};
use abanto_abi::{
    apm_pack_name24, apm_unpack_name24, CapPerm, DesktopShortcutEntry, DeviceClass, DeviceEvent,
    DriverHandle, FbInfo, IpcMessage, IsaKind, KernelTelemetryView, PowerAction, PowerState,
    SpscRing, ABI_OP_ATTACH_APP_SURFACE, ABI_OP_POWER_STATE, APM_FLAG_APP,
    APM_FLAG_CREATE_SHORTCUT, APM_FLAG_DRIVER, APM_FLAG_SHORTCUT_REMOVE, APM_IPC_OP_INSTALL,
    APM_IPC_OP_SHORTCUT_UPDATE, APM_MAX_SHORTCUTS, APP_IPC_OP_BG_COLOR, APP_IPC_OP_CAP_TOGGLE,
    APP_IPC_OP_DRIVER_DISABLE, APP_IPC_OP_DRIVER_RELOAD, APP_IPC_OP_LAUNCH_APP,
    APP_IPC_OP_LAUNCH_WIZARD, APP_IPC_OP_NAV_URL, APP_IPC_OP_THEME_CYCLE, APP_IPC_OP_VFS_SYNC,
    HID_OP_HEARTBEAT, HID_OP_HOTPLUG, HID_OP_KEY, HID_OP_MOUSE, HID_OP_SCROLL, HID_OP_TOUCHPAD,
    INVALID_DRIVER_ID, KEY_EXT_BACKSPACE, KEY_EXT_DOWN, KEY_EXT_ENTER, KEY_EXT_ESC, KEY_EXT_SUPER,
    KEY_EXT_UP, KEY_MOD_ALT, KEY_MOD_CTRL, MAX_DRIVER_SLOTS, MAX_TELEMETRY_NODES,
};
pub use abanto_abi::GUI_IPC_OP_POWER_EVENT;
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
    next_gen: u16,
    class_code: u8,
    active: u8,
}

impl GuiDriverEntry {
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
    last_rsdp_or_dtb: u64,
    last_power_action: u32,
    last_power_state: u32,
    has_usb_hid: u8,
    has_net: u8,
    has_audio: u8,
    last_key: u8,
    typed_len: usize,
    typed_buf: [u8; 44],
    shaders: [[u8; 16]; 4],
    xml_actions: [XmlActionHit; MAX_XML_ACTIONS],
    xml_action_count: usize,
    live_drivers: [GuiDriverEntry; MAX_DRIVER_SLOTS],
    desktop_spec: XmlDesktopSpec,
    panel_spec: XmlPanelSpec,
    launcher_spec: XmlLauncherSpec,
    plasma_spec: Plasma3dSpec,
    launcher: LauncherState,
    wm: WindowManager,
    personalize: PersonalizeState,
    trash: TrashRegistry,
    wizard: SetupWizardState,
    ctx_menu: DesktopContextMenu,
    shortcuts: [DesktopShortcutEntry; APM_MAX_SHORTCUTS],
    selected_shortcut: i8,
    last_icon_click_idx: i8,
    last_icon_click_tick: u64,
}

#[derive(Clone, Copy)]
struct SetupWizardState {
    open: bool,
    step: u8, // 1=Welcome, 2=Permissions & Options, 3=Installing, 4=Finish
    is_driver: bool,
    create_shortcut: bool,
    progress_pct: u8,
    size_bytes: u32,
    required_caps: u32,
    name_len: u8,
    name: [u8; 24],
    install_dispatched: bool,
}

impl SetupWizardState {
    const fn closed() -> Self {
        Self {
            open: false,
            step: 1,
            is_driver: false,
            create_shortcut: true,
            progress_pct: 0,
            size_bytes: 0,
            required_caps: 0,
            name_len: 0,
            name: [0; 24],
            install_dispatched: false,
        }
    }

    fn open_for(&mut self, name: &[u8], flags: u32, size_bytes: u32, required_caps: u32) {
        let n = name.len().min(24);
        let is_drv = (flags & APM_FLAG_DRIVER) != 0;
        self.open = true;
        self.step = 1;
        self.is_driver = is_drv;
        self.create_shortcut = !is_drv || (flags & APM_FLAG_CREATE_SHORTCUT) != 0;
        self.progress_pct = 0;
        self.size_bytes = size_bytes.max(16384);
        self.required_caps = if required_caps != 0 { required_caps } else if is_drv { 0x07 } else { 0x0F };
        self.name = [0; 24];
        self.name[..n].copy_from_slice(&name[..n]);
        self.name_len = n as u8;
        self.install_dispatched = false;
    }

    #[allow(dead_code)]
    fn name_bytes(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(24)]
    }
}

#[derive(Clone, Copy)]
struct DesktopContextMenu {
    open: bool,
    x: i32,
    y: i32,
    target_is_shortcut: bool,
    target_idx: i8,
    target_len: u8,
    target_name: [u8; 24],
}

impl DesktopContextMenu {
    const fn closed() -> Self {
        Self {
            open: false,
            x: 0,
            y: 0,
            target_is_shortcut: false,
            target_idx: -1,
            target_len: 0,
            target_name: [0; 24],
        }
    }

    #[allow(dead_code)]
    fn name_bytes(&self) -> &[u8] {
        &self.target_name[..(self.target_len as usize).min(24)]
    }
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
    last_rsdp_or_dtb: 0,
    last_power_action: 0,
    last_power_state: PowerState::Active as u32,
    has_usb_hid: 0,
    has_net: 0,
    has_audio: 0,
    last_key: b'_',
    typed_len: 0,
    typed_buf: [0; 44],
    shaders: [[0; 16]; 4],
    xml_actions: [XmlActionHit::EMPTY; MAX_XML_ACTIONS],
    xml_action_count: 0,
    live_drivers: [GuiDriverEntry::empty(); MAX_DRIVER_SLOTS],
    desktop_spec: XmlDesktopSpec::empty(),
    panel_spec: XmlPanelSpec::empty(),
    launcher_spec: XmlLauncherSpec::empty(),
    plasma_spec: Plasma3dSpec::default_spec(),
    launcher: LauncherState::new(),
    wm: WindowManager::new(),
    personalize: PersonalizeState::new(),
    trash: TrashRegistry::new(),
    wizard: SetupWizardState::closed(),
    ctx_menu: DesktopContextMenu::closed(),
    shortcuts: [DesktopShortcutEntry::empty(); APM_MAX_SHORTCUTS],
    selected_shortcut: -1,
    last_icon_click_idx: -1,
    last_icon_click_tick: 0,
}));

fn names_eq_ci_gui(a: &[u8], b: &[u8]) -> bool {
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

fn upsert_desktop_shortcut(st: &mut CompositorState, name: &[u8], icon_kind: u8, flags: u32) {
    if name.is_empty() {
        return;
    }
    let nlen = name.len().min(24);
    let mut free_slot: Option<usize> = None;
    let mut i = 0usize;
    while i < APM_MAX_SHORTCUTS {
        let s = &mut st.shortcuts[i];
        if s.active != 0 && names_eq_ci_gui(s.name_bytes(), &name[..nlen]) {
            s.icon_kind = icon_kind;
            s.flags = flags;
            st.wm.damage.mark_full();
            return;
        }
        if s.active == 0 && free_slot.is_none() {
            free_slot = Some(i);
        }
        i += 1;
    }
    if let Some(slot) = free_slot {
        let mut s = DesktopShortcutEntry::empty();
        s.active = 1;
        s.icon_kind = icon_kind;
        s.name_len = nlen as u8;
        s.flags = flags;
        s.name[..nlen].copy_from_slice(&name[..nlen]);
        st.shortcuts[slot] = s;
        st.wm.damage.mark_full();
    }
}

fn remove_desktop_shortcut(st: &mut CompositorState, name: &[u8]) {
    if name.is_empty() {
        return;
    }
    let nlen = name.len().min(24);
    let mut i = 0usize;
    while i < APM_MAX_SHORTCUTS {
        if st.shortcuts[i].active != 0 && names_eq_ci_gui(st.shortcuts[i].name_bytes(), &name[..nlen]) {
            st.shortcuts[i] = DesktopShortcutEntry::empty();
            st.wm.damage.mark_full();
        }
        i += 1;
    }
}

fn dynamic_shortcut_rect(st: &CompositorState, sh: i32, ph: i32, order_idx: usize) -> Rect {
    let base_idx = st.desktop_spec.icon_count + order_idx;
    desktop_icon_rect(&st.desktop_spec, sh, ph, base_idx)
}

fn wizard_dialog_rect(sw: i32, sh: i32) -> Rect {
    let w = 420.min(sw - 40).max(280);
    let h = 256.min(sh - 60).max(200);
    Rect::new((sw - w) / 2, (sh - h) / 2, w, h)
}

fn push_gui_apm_ipc(opcode: u32, flags: u32, size_bytes: u32, required_caps: u32, name: &[u8]) {
    let mut msg = IpcMessage::empty();
    msg.src_pid = 3;
    msg.dst_pid = 1;
    msg.opcode = opcode;
    msg.arg0 = (flags as u64) | ((size_bytes as u64) << 32);
    msg.arg1 = required_caps as u64;
    msg.payload = apm_pack_name24(name);
    let _ = IPC_TX_RING.push(msg);
}

fn launch_app_by_name(st: &mut CompositorState, name: &[u8]) {
    let mut msg = IpcMessage::empty();
    msg.src_pid = 3;
    msg.dst_pid = 1;
    msg.opcode = APP_IPC_OP_LAUNCH_APP;
    msg.payload = apm_pack_name24(name);
    let _ = IPC_TX_RING.push(msg);
    if names_eq_ci_gui(name, b"terminal.aep") {
        dispatch_app_action(st, b"app:terminal");
    } else if names_eq_ci_gui(name, b"firefox.aep") {
        dispatch_app_action(st, b"app:firefox");
    } else if names_eq_ci_gui(name, b"filemanager.aep") {
        dispatch_app_action(st, b"app:explorer");
    } else if names_eq_ci_gui(name, b"settings.aep") {
        dispatch_app_action(st, b"app:settings");
    } else {
        let _ = st.wm.find_or_focus_kind(WindowKind::ApmCenter, st.personalize.shell);
    }
    st.wm.damage.mark_full();
}

fn handle_right_click(st: &mut CompositorState, px: i32, py: i32) {
    let sh = st.height as i32;
    let ph = st.panel_spec.height;
    let mut menu = DesktopContextMenu::closed();
    menu.open = true;
    menu.x = px.clamp(8, (st.width as i32 - 176).max(8));
    menu.y = py.clamp(8, (sh - 108).max(8));

    // Check dynamic desktop shortcuts first
    let mut ord = 0usize;
    let mut i = 0usize;
    while i < APM_MAX_SHORTCUTS {
        let sc = &st.shortcuts[i];
        if sc.active != 0 {
            let r = dynamic_shortcut_rect(st, sh, ph, ord);
            if r.contains(px, py) {
                menu.target_is_shortcut = true;
                menu.target_idx = i as i8;
                menu.target_len = sc.name_len;
                menu.target_name = sc.name;
                st.ctx_menu = menu;
                st.wm.damage.mark_full();
                return;
            }
            ord += 1;
        }
        i += 1;
    }

    // Check built-in desktop icons
    let cnt = st.desktop_spec.icon_count;
    let mut bi = 0usize;
    while bi < cnt {
        let r = desktop_icon_rect(&st.desktop_spec, sh, ph, bi);
        if r.contains(px, py) {
            let lbl = &st.desktop_spec.icons[bi].label[..(st.desktop_spec.icons[bi].label_len as usize).min(24)];
            let n = lbl.len().min(24);
            menu.target_is_shortcut = false;
            menu.target_idx = bi as i8;
            menu.target_len = n as u8;
            menu.target_name[..n].copy_from_slice(&lbl[..n]);
            st.ctx_menu = menu;
            st.wm.damage.mark_full();
            return;
        }
        bi += 1;
    }

    // Blank desktop right-click targets currently selected shortcut or default app
    let fallback = b"terminal.aep";
    menu.target_len = fallback.len() as u8;
    menu.target_name[..fallback.len()].copy_from_slice(fallback);
    st.ctx_menu = menu;
    st.wm.damage.mark_full();
}

fn refresh_tray_status_from_drivers(st: &mut CompositorState) {
    let mut usb = 0u8;
    let mut net = 0u8;
    let mut aud = 0u8;
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        let d = &st.live_drivers[i];
        if d.active != 0 {
            if d.class_code == DeviceClass::UsbXhci as u8 || d.class_code == DeviceClass::UsbHid as u8 {
                usb = 1;
            } else if d.class_code == DeviceClass::NetworkEth as u8 || d.class_code == DeviceClass::NetworkWifi as u8 {
                net = 1;
            } else if d.class_code == DeviceClass::Audio as u8 {
                aud = 1;
            }
        }
        i += 1;
    }
    if usb != 0 { st.has_usb_hid = 1; }
    if net != 0 { st.has_net = 1; }
    if aud != 0 { st.has_audio = 1; }
}

pub fn sync_telemetry(tel: &KernelTelemetryView) {
    // SAFETY: Single compositor owner.
    let st = unsafe { &mut *COMP.0.get() };
    if tel.rsdp_or_dtb_phys != 0 {
        st.last_rsdp_or_dtb = tel.rsdp_or_dtb_phys;
    }
    let cnt = (tel.node_count as usize).min(MAX_TELEMETRY_NODES);
    let mut usb = 0u8;
    let mut net = 0u8;
    let mut aud = 0u8;
    let mut i = 0usize;
    while i < cnt {
        match tel.nodes[i].logical_class {
            DeviceClass::UsbXhci | DeviceClass::UsbHid => usb = 1,
            DeviceClass::NetworkEth | DeviceClass::NetworkWifi => net = 1,
            DeviceClass::Audio => aud = 1,
            _ => {}
        }
        i += 1;
    }
    st.has_usb_hid = usb;
    st.has_net = net;
    st.has_audio = aud;
    refresh_tray_status_from_drivers(st);
}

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
    st.personalize.apply_theme(ThemeId::BreezeDark);
    let plasma = parse_plasma_3d_xml(PLASMA_3D_THEME_XML);
    st.plasma_spec = plasma;
    st.desktop_spec = parse_desktop_xml(DESKTOP_LAYOUT_XML, &st.personalize.theme);
    st.panel_spec = parse_panel_xml(PANEL_LAYOUT_XML, &st.personalize.theme);
    st.panel_spec.height = plasma.taskbar_h;
    st.panel_spec.bg = plasma.taskbar_bg;
    st.panel_spec.alpha = plasma.taskbar_alpha;
    st.panel_spec.accent = plasma.active_underline;
    st.launcher_spec = parse_launcher_xml(LAUNCHER_LAYOUT_XML, &st.personalize.theme);
    st.launcher_spec.width = plasma.launcher_w;
    st.launcher_spec.height = plasma.launcher_h;
    st.launcher_spec.sidebar_pct = ((plasma.sidebar_w * 100) / plasma.launcher_w.max(1)).clamp(24, 38);
    st.launcher_spec.bg = plasma.launcher_bg;
    st.launcher_spec.body_bg = 0xFF12_141A;
    st.launcher_spec.alpha = plasma.launcher_alpha;
    st.launcher_spec.border = plasma.launcher_border;
    st.launcher_spec.accent = plasma.active_underline;
    st.launcher_spec.user = plasma.user;
    st.launcher_spec.user_len = plasma.user_len;
    st.launcher_spec.placeholder = plasma.placeholder;
    st.launcher_spec.placeholder_len = plasma.placeholder_len;
    if plasma.cat_count > 0 {
        st.launcher_spec.cat_count = plasma.cat_count;
        st.launcher_spec.categories = plasma.categories;
        st.launcher_spec.cat_lens = plasma.cat_lens;
    }
    st.launcher = LauncherState::new();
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
fn argb_to_fb_pixel(fb: &FbInfo, color: u32) -> u32 {
    let r = (color >> 16) & 0xFF;
    let g = (color >> 8) & 0xFF;
    let b = color & 0xFF;
    let fmt = fb.pixel_format;
    if fmt == 0 {
        // UEFI PixelRedGreenBlueReserved8BitPerColor (RGBX in memory on little-endian)
        (b << 16) | (g << 8) | r
    } else if (fmt & 0x8000_0000) != 0 {
        // Packed UEFI BitMask shifts: bit31 | (r_shift<<16) | (g_shift<<8) | b_shift
        let rs = (fmt >> 16) & 0x1F;
        let gs = (fmt >> 8) & 0x1F;
        let bs = fmt & 0x1F;
        (r << rs) | (g << gs) | (b << bs)
    } else {
        // UEFI PixelBlueGreenRedReserved8BitPerColor (1) or legacy BGRX (32)
        color & 0x00FF_FFFF
    }
}

#[inline]
fn fb_pixel_to_argb(fb: &FbInfo, raw: u32) -> u32 {
    let fmt = fb.pixel_format;
    if fmt == 0 {
        let r = raw & 0xFF;
        let g = (raw >> 8) & 0xFF;
        let b = (raw >> 16) & 0xFF;
        0xFF00_0000 | (r << 16) | (g << 8) | b
    } else if (fmt & 0x8000_0000) != 0 {
        let rs = (fmt >> 16) & 0x1F;
        let gs = (fmt >> 8) & 0x1F;
        let bs = fmt & 0x1F;
        let r = (raw >> rs) & 0xFF;
        let g = (raw >> gs) & 0xFF;
        let b = (raw >> bs) & 0xFF;
        0xFF00_0000 | (r << 16) | (g << 8) | b
    } else {
        0xFF00_0000 | (raw & 0x00FF_FFFF)
    }
}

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
        let raw = unsafe { core::ptr::read_volatile(base.add(idx)) };
        fb_pixel_to_argb(fb, raw)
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
        unsafe { core::ptr::write_volatile(base.add(idx), argb_to_fb_pixel(fb, color)) };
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

fn trigger_power_action(st: &mut CompositorState, action: PowerAction) {
    st.last_power_action = action as u32;
    st.last_power_state = action.target_state() as u32;
    emit_ipc_event(GUI_IPC_OP_POWER_EVENT, action as u64, st.last_rsdp_or_dtb);
    st.wm.damage.mark_full();
}

fn execute_launch_target(st: &mut CompositorState, target: AppLaunchTarget) {
    let paradigm = st.personalize.shell;
    match target {
        AppLaunchTarget::OpenWindow(kind) => {
            let pkg_name: Option<&[u8]> = match kind {
                WindowKind::Terminal => Some(b"terminal.aep"),
                WindowKind::Firefox => Some(b"firefox.aep"),
                WindowKind::Explorer => Some(b"filemanager.aep"),
                WindowKind::Personalize => Some(b"settings.aep"),
                _ => None,
            };
            if let Some(name) = pkg_name {
                let mut msg = IpcMessage::empty();
                msg.src_pid = 3;
                msg.dst_pid = 1;
                msg.opcode = APP_IPC_OP_LAUNCH_APP;
                msg.payload = apm_pack_name24(name);
                let _ = IPC_TX_RING.push(msg);
            }
            let _ = st.wm.find_or_focus_kind(kind, paradigm);
        }
        AppLaunchTarget::ToggleOverview => {
            st.wm.overview_open = !st.wm.overview_open;
            st.wm.damage.mark_full();
        }
        AppLaunchTarget::ToggleAutoTile => {
            st.wm.toggle_layout_mode(paradigm);
        }
        AppLaunchTarget::CycleTheme => {
            let next = st.personalize.theme_id.cycle();
            st.personalize.apply_theme(next);
            st.wm.damage.mark_full();
        }
        AppLaunchTarget::CycleShell => {
            st.personalize.shell = st.personalize.shell.cycle();
            if st.personalize.shell == ShellParadigm::HyprlandTile {
                st.wm.layout_mode = LayoutMode::AutoTile;
                st.wm.apply_auto_tile(st.personalize.shell);
            } else {
                st.wm.layout_mode = LayoutMode::Floating;
            }
            st.wm.damage.mark_full();
        }
        AppLaunchTarget::SwitchSystemDir(dir_kind) => {
            let _ = st.wm.find_or_focus_kind(WindowKind::Explorer, paradigm);
            emit_ipc_event(APP_IPC_OP_VFS_SYNC, dir_kind as u64, st.wm.active_workspace as u64);
        }
    }
}

fn dispatch_app_action(st: &mut CompositorState, act: &[u8]) {
    let paradigm = st.personalize.shell;
    if act == b"launcher:toggle" {
        st.launcher.open = !st.launcher.open;
        if st.launcher.open {
            st.launcher.clear_query();
        }
        st.wm.damage.mark_full();
    } else if act == b"app:notes" || act == b"app:terminal" {
        let _ = st.wm.find_or_focus_kind(WindowKind::Terminal, paradigm);
    } else if act == b"app:firefox" {
        let _ = st.wm.find_or_focus_kind(WindowKind::Firefox, paradigm);
    } else if act == b"app:explorer" {
        let _ = st.wm.find_or_focus_kind(WindowKind::Explorer, paradigm);
    } else if act == b"app:trash" {
        let _ = st.wm.find_or_focus_kind(WindowKind::RecycleBin, paradigm);
    } else if act == b"app:telemetry" {
        let _ = st.wm.find_or_focus_kind(WindowKind::Telemetry, paradigm);
    } else if act == b"app:settings" {
        let _ = st.wm.find_or_focus_kind(WindowKind::Personalize, paradigm);
    }
}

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
        CommandAction::ThemeBreezeDark => { st.personalize.apply_theme(ThemeId::BreezeDark); st.wm.damage.mark_full(); }
        CommandAction::ThemeCosmic => { st.personalize.apply_theme(ThemeId::Cosmic); st.wm.damage.mark_full(); }
        CommandAction::ThemeLight => { st.personalize.apply_theme(ThemeId::Light); st.wm.damage.mark_full(); }
        CommandAction::ThemeNeon => { st.personalize.apply_theme(ThemeId::Neon); st.wm.damage.mark_full(); }
        CommandAction::ThemeEmerald => { st.personalize.apply_theme(ThemeId::Emerald); st.wm.damage.mark_full(); }
        CommandAction::ShellBreezePlasma => {
            st.personalize.shell = ShellParadigm::BreezePlasma;
            st.wm.layout_mode = LayoutMode::Floating;
            st.wm.damage.mark_full();
        }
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
        CommandAction::PowerSleep => {
            trigger_power_action(st, PowerAction::Sleep);
            return;
        }
        CommandAction::PowerRestart => {
            trigger_power_action(st, PowerAction::Restart);
            return;
        }
        CommandAction::PowerOff => {
            trigger_power_action(st, PowerAction::PowerOff);
            return;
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
    } else if act == b"power:sleep" {
        trigger_power_action(st, PowerAction::Sleep);
    } else if act == b"power:restart" {
        trigger_power_action(st, PowerAction::Restart);
    } else if act == b"power:off" {
        trigger_power_action(st, PowerAction::PowerOff);
    }
}

fn handle_pointer_down(st: &mut CompositorState, px: i32, py: i32) {
    let sw = st.width as i32;
    let sh = st.height as i32;

    // 0. Right-Click Desktop Context Menu (Open / Create Shortcut / Remove from Desktop)
    if st.ctx_menu.open {
        let mr = Rect::new(st.ctx_menu.x, st.ctx_menu.y, 168, 78);
        if mr.contains(px, py) {
            let row = ((py - mr.y - 6) / 22).clamp(0, 2);
            let mut copy = [0u8; 24];
            let nlen = (st.ctx_menu.target_len as usize).min(24);
            copy[..nlen].copy_from_slice(&st.ctx_menu.target_name[..nlen]);
            let is_sc = st.ctx_menu.target_is_shortcut;
            let tidx = st.ctx_menu.target_idx;
            st.ctx_menu.open = false;
            if row == 0 {
                // Open
                if is_sc {
                    launch_app_by_name(st, &copy[..nlen]);
                } else if tidx >= 0 && (tidx as usize) < st.desktop_spec.icon_count {
                    let mut act = [0u8; 24];
                    let al = (st.desktop_spec.icons[tidx as usize].action_len as usize).min(24);
                    act[..al].copy_from_slice(&st.desktop_spec.icons[tidx as usize].action[..al]);
                    dispatch_app_action(st, &act[..al]);
                } else {
                    launch_app_by_name(st, &copy[..nlen]);
                }
            } else if row == 1 {
                // Create Shortcut
                upsert_desktop_shortcut(st, &copy[..nlen], 0, APM_FLAG_APP | APM_FLAG_CREATE_SHORTCUT);
                push_gui_apm_ipc(
                    APM_IPC_OP_SHORTCUT_UPDATE,
                    APM_FLAG_APP | APM_FLAG_CREATE_SHORTCUT,
                    0,
                    0,
                    &copy[..nlen],
                );
            } else {
                // Remove from Desktop
                remove_desktop_shortcut(st, &copy[..nlen]);
                push_gui_apm_ipc(
                    APM_IPC_OP_SHORTCUT_UPDATE,
                    APM_FLAG_SHORTCUT_REMOVE,
                    0,
                    0,
                    &copy[..nlen],
                );
            }
            st.wm.damage.mark_full();
            return;
        }
        st.ctx_menu.open = false;
        st.wm.damage.mark_full();
    }

    // 0b. Windows-Style 4-Step Setup Wizard modal hit-test
    if st.wizard.open {
        let wr = wizard_dialog_rect(sw, sh);
        if !wr.contains(px, py) {
            return;
        }
        let close_r = Rect::new(wr.right() - 28, wr.y + 6, 20, 18);
        let btn_cancel = Rect::new(wr.right() - 92, wr.bottom() - 34, 78, 24);
        let btn_next = Rect::new(wr.right() - 180, wr.bottom() - 34, 80, 24);
        let btn_back = Rect::new(wr.right() - 268, wr.bottom() - 34, 80, 24);
        if close_r.contains(px, py) {
            st.wizard.open = false;
            st.wm.damage.mark_full();
            return;
        }
        match st.wizard.step {
            1 => {
                if btn_cancel.contains(px, py) {
                    st.wizard.open = false;
                } else if btn_next.contains(px, py) {
                    st.wizard.step = 2;
                }
            }
            2 => {
                let chk_r = Rect::new(wr.x + 20, wr.y + 152, wr.w - 40, 24);
                if chk_r.contains(px, py) {
                    st.wizard.create_shortcut = !st.wizard.create_shortcut;
                } else if btn_back.contains(px, py) {
                    st.wizard.step = 1;
                } else if btn_next.contains(px, py) {
                    st.wizard.step = 3;
                    st.wizard.progress_pct = 15;
                    st.wizard.install_dispatched = false;
                } else if btn_cancel.contains(px, py) {
                    st.wizard.open = false;
                }
            }
            3 => {
                // Installing step advances automatically in render/tick
            }
            _ => {
                if btn_next.contains(px, py) || btn_cancel.contains(px, py) {
                    st.wizard.open = false;
                }
            }
        }
        st.wm.damage.mark_full();
        return;
    }

    // 1. Command Palette hit-test
    if st.wm.palette.open {
        let ov = CommandPaletteState::overlay_rect(sw, sh);
        if !ov.contains(px, py) {
            st.wm.palette.open = false;
            st.wm.damage.mark_full();
            return;
        }
        let mut matched = [0usize; COMMAND_COUNT];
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

    // 1b. Floating Breeze Application Launcher hit-test
    if st.launcher.open {
        let panel_h = st.panel_spec.height;
        match hit_test_launcher(&st.launcher, &st.launcher_spec, sw, sh, panel_h, px, py) {
            LauncherHitAction::Close => {
                st.launcher.open = false;
                st.wm.damage.mark_full();
                return;
            }
            LauncherHitAction::SelectTab(tab) => {
                st.launcher.tab = tab;
                st.launcher.scroll_row = 0;
                st.launcher.hovered_item = 0;
                st.wm.damage.mark_full();
                return;
            }
            LauncherHitAction::SelectCategory(ci) => {
                st.launcher.category = ci;
                st.launcher.scroll_row = 0;
                st.launcher.hovered_item = 0;
                st.wm.damage.mark_full();
                return;
            }
            LauncherHitAction::LaunchApp(app_idx) => {
                st.launcher.open = false;
                if app_idx < LAUNCHER_APP_COUNT {
                    execute_launch_target(st, LAUNCHER_APPS[app_idx].target);
                }
                st.wm.damage.mark_full();
                return;
            }
            LauncherHitAction::LaunchPlace(place_idx) => {
                st.launcher.open = false;
                if place_idx < LAUNCHER_PLACE_COUNT {
                    execute_launch_target(st, LAUNCHER_PLACES[place_idx].target);
                }
                st.wm.damage.mark_full();
                return;
            }
            LauncherHitAction::Power(act) => {
                st.launcher.open = false;
                trigger_power_action(st, act);
                return;
            }
            LauncherHitAction::Scroll(delta) => {
                if delta < 0 {
                    st.launcher.scroll_row = st.launcher.scroll_row.saturating_sub(1);
                } else {
                    st.launcher.scroll_row = st.launcher.scroll_row.saturating_add(1);
                }
                st.wm.damage.mark_full();
                return;
            }
            LauncherHitAction::None => return,
        }
    }

    // 2. Top bar / Win11 taskbar / Breeze Plasma panel chrome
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
        if sw >= 400 && topbar_layout_rect().contains(px, py) {
            st.wm.toggle_layout_mode(st.personalize.shell);
            return;
        }
        if sw >= 480 && topbar_shell_rect().contains(px, py) {
            st.personalize.shell = st.personalize.shell.cycle();
            if st.personalize.shell == ShellParadigm::HyprlandTile {
                st.wm.layout_mode = LayoutMode::AutoTile;
                st.wm.apply_auto_tile(st.personalize.shell);
            }
            st.wm.damage.mark_full();
            return;
        }
        if sw >= 560 && topbar_palette_rect().contains(px, py) {
            st.wm.palette.open = true;
            st.wm.palette.clear();
            st.wm.damage.mark_full();
            return;
        }
        if topbar_sleep_rect(sw).contains(px, py) {
            trigger_power_action(st, PowerAction::Sleep);
            return;
        }
        if topbar_restart_rect(sw).contains(px, py) {
            trigger_power_action(st, PowerAction::Restart);
            return;
        }
        if topbar_poweroff_rect(sw).contains(px, py) {
            trigger_power_action(st, PowerAction::PowerOff);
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
    } else if st.personalize.shell.has_breeze_panel()
        && breeze_panel_rect(sw, sh, st.panel_spec.height).contains(px, py)
    {
        let ph = st.panel_spec.height;
        if breeze_launcher_btn_rect(sh, ph).contains(px, py) {
            dispatch_app_action(st, b"launcher:toggle");
            return;
        }
        let task_cnt = st.panel_spec.task_count;
        let mut ti = 0usize;
        while ti < task_cnt {
            if breeze_task_rect(sw, sh, ph, ti, task_cnt).contains(px, py) {
                let mut copy = [0u8; 24];
                let alen = (st.panel_spec.tasks[ti].action_len as usize).min(24);
                copy[..alen].copy_from_slice(&st.panel_spec.tasks[ti].action[..alen]);
                dispatch_app_action(st, &copy[..alen]);
                return;
            }
            ti += 1;
        }
        if breeze_ws_rect(sw, sh, ph).contains(px, py) {
            let next_ws = (st.wm.active_workspace as usize + 1) % WORKSPACE_COUNT;
            st.wm.overview_open = false;
            st.wm.switch_workspace(next_ws, st.personalize.shell);
            return;
        }
        let mut tri = 0usize;
        while tri < 4 {
            if breeze_tray_rect(sw, sh, ph, tri).contains(px, py) {
                if tri == 3 {
                    st.launcher.open = true;
                    st.launcher.clear_query();
                    st.wm.damage.mark_full();
                } else {
                    let _ = st.wm.find_or_focus_kind(WindowKind::Telemetry, st.personalize.shell);
                }
                return;
            }
            tri += 1;
        }
        if breeze_clock_rect(sw, sh, ph).contains(px, py) {
            let _ = st.wm.find_or_focus_kind(WindowKind::Personalize, st.personalize.shell);
            return;
        }
        return;
    }

    // 3. 3D Overview card selection
    if st.wm.overview_open {
        let card_w = (sw / 2 - 24).clamp(120, 480);
        let card_h = (sh / 2 - 48).clamp(90, 320);
        let mut ws = 0usize;
        while ws < WORKSPACE_COUNT {
            let cx = if ws % 2 == 0 { 16 } else { (sw - card_w - 16).max(sw / 2 + 8) };
            let cy = if ws < 2 { 44 } else { sh / 2 + 8 };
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
        } else if w.kind == WindowKind::Personalize && w.aep_slot >= 0 {
            let rel_x = (px - (w.rect.x + 2)).max(0) as u64;
            let rel_y = (py - (w.rect.y + TITLE_H + 1)).max(0) as u64;
            let mut msg = IpcMessage::empty();
            msg.src_pid = 3;
            msg.dst_pid = 8;
            msg.opcode = HID_OP_MOUSE;
            msg.arg0 = rel_x;
            msg.arg1 = rel_y;
            msg.payload[0] = 1u64 << 32;
            let _ = IPC_TX_RING.push(msg);
            st.wm.damage.mark_dirty(w.rect);
        }
        return;
    }

    // 6. Desktop Icon Grid hit-test (Breeze Plasma on Workspace 0)
    if st.personalize.shell.has_breeze_panel() && !st.wm.overview_open && st.wm.active_workspace == 0 {
        let panel_h = st.panel_spec.height;
        let cnt = st.desktop_spec.icon_count;
        let mut idx = 0usize;
        while idx < cnt {
            let r = desktop_icon_rect(&st.desktop_spec, sh, panel_h, idx);
            if r.contains(px, py) {
                if st.launcher.selected_desktop_icon == idx as i8 {
                    let mut copy = [0u8; 24];
                    let alen = (st.desktop_spec.icons[idx].action_len as usize).min(24);
                    copy[..alen].copy_from_slice(&st.desktop_spec.icons[idx].action[..alen]);
                    dispatch_app_action(st, &copy[..alen]);
                } else {
                    st.launcher.selected_desktop_icon = idx as i8;
                    st.wm.damage.mark_full();
                }
                return;
            }
            idx += 1;
        }
        // Check dynamic desktop shortcuts (created via Wizard / apm / context menu)
        let mut ord = 0usize;
        let mut si = 0usize;
        while si < APM_MAX_SHORTCUTS {
            if st.shortcuts[si].active != 0 {
                let r = dynamic_shortcut_rect(st, sh, panel_h, ord);
                if r.contains(px, py) {
                    let is_dbl = st.selected_shortcut == si as i8
                        || (st.last_icon_click_idx == (100 + si as i8)
                            && st.heartbeat_ticks.wrapping_sub(st.last_icon_click_tick) <= 25);
                    st.last_icon_click_idx = 100 + si as i8;
                    st.last_icon_click_tick = st.heartbeat_ticks;
                    if is_dbl {
                        let mut copy = [0u8; 24];
                        let nlen = (st.shortcuts[si].name_len as usize).min(24);
                        copy[..nlen].copy_from_slice(&st.shortcuts[si].name[..nlen]);
                        launch_app_by_name(st, &copy[..nlen]);
                    } else {
                        st.selected_shortcut = si as i8;
                        st.launcher.selected_desktop_icon = -1;
                        st.wm.damage.mark_full();
                    }
                    return;
                }
                ord += 1;
            }
            si += 1;
        }
        if st.launcher.selected_desktop_icon != -1 || st.selected_shortcut != -1 {
            st.launcher.selected_desktop_icon = -1;
            st.selected_shortcut = -1;
            st.wm.damage.mark_full();
        }
    }
}

/// Drains HID pointer, keyboard, hotplug, and heartbeat events from Ring-0 `SpscRing`
/// with a strict per-frame budget so a noisy peripheral never starves desktop rendering.
pub fn process_hid_ring(ring: &SpscRing<IpcMessage, 64>) -> bool {
    const MAX_EVENTS_PER_FRAME: usize = 64;
    // SAFETY: Single compositor owner.
    let st = unsafe { &mut *COMP.0.get() };
    let mut dirty = false;
    let mut processed = 0usize;
    while processed < MAX_EVENTS_PER_FRAME {
        let Some(msg) = ring.pop() else {
            break;
        };
        processed += 1;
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
            let right_down = (buttons & 2) != 0;
            let prev_right = (st.prev_buttons & 2) != 0;
            if right_down && !prev_right {
                handle_right_click(st, st.cursor_x, st.cursor_y);
            } else if left_down && !prev_down {
                handle_pointer_down(st, st.cursor_x, st.cursor_y);
            } else if left_down && prev_down {
                if let Some(slot) = st.wm.dragging_win {
                    let old = st.wm.windows[slot].rect;
                    let top_lim = st.personalize.shell.top_inset();
                    let bot_lim = (st.height as i32 - st.personalize.shell.bottom_inset() - 28).max(top_lim);
                    let nx = (st.cursor_x - st.wm.drag_off_x).clamp(0, (st.width as i32 - 80).max(0));
                    let ny = (st.cursor_y - st.wm.drag_off_y).clamp(top_lim, bot_lim);
                    st.wm.windows[slot].rect.x = nx;
                    st.wm.windows[slot].rect.y = ny;
                    st.wm.snap_preview = if st.cursor_x < 24 {
                        SnapMode::Left
                    } else if st.cursor_x > st.width as i32 - 24 {
                        SnapMode::Right
                    } else if st.cursor_y < top_lim + 10 {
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
            if st.launcher.open && st.launcher.tab == LauncherTab::Applications {
                let mut matched = [0usize; LAUNCHER_APP_COUNT];
                let cnt = st.launcher.matching_apps(&mut matched);
                let _dx = (msg.arg0 as i64) as i32;
                let dy = (msg.arg1 as i64) as i32;
                if dy < 0 {
                    st.launcher.scroll_row = st.launcher.scroll_row.saturating_sub(1);
                } else if dy > 0 && (st.launcher.scroll_row + 1) * LAUNCHER_COLS < cnt {
                    st.launcher.scroll_row = st.launcher.scroll_row.saturating_add(1);
                }
            }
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
                4 => ThemeId::BreezeDark,
                _ => st.personalize.theme_id.cycle(),
            };
            st.personalize.apply_theme(next);
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == APP_IPC_OP_BG_COLOR {
            let col = (msg.arg0 & 0xFFFF_FFFF) as u32 | 0xFF00_0000;
            st.personalize.theme.wallpaper_top = col;
            st.personalize.theme.wallpaper_mid = lerp_argb(col, 0xFF0B_1220, 96, 255);
            st.personalize.theme.wallpaper_bot = lerp_argb(col, 0xFF02_0617, 160, 255);
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == APP_IPC_OP_CAP_TOGGLE {
            let (nbuf, nlen) = apm_unpack_name24(msg.payload);
            let new_caps = (msg.arg0 & 0xFFFF_FFFF) as u32;
            if nlen > 0 {
                aep_loader::set_surface_caps(&nbuf[..nlen], new_caps);
            }
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == APP_IPC_OP_DRIVER_RELOAD
            || msg.opcode == APP_IPC_OP_DRIVER_DISABLE
            || msg.opcode == APP_IPC_OP_VFS_SYNC
            || msg.opcode == APP_IPC_OP_NAV_URL
        {
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == APP_IPC_OP_LAUNCH_WIZARD {
            let (nbuf, nlen) = apm_unpack_name24(msg.payload);
            let flags = (msg.arg0 & 0xFFFF_FFFF) as u32;
            let size_bytes = ((msg.arg0 >> 32) & 0xFFFF_FFFF) as u32;
            let caps = (msg.arg1 & 0xFFFF_FFFF) as u32;
            st.wizard.open_for(&nbuf[..nlen], flags, size_bytes, caps);
            st.ctx_menu.open = false;
            st.wm.damage.mark_full();
            dirty = true;
        } else if msg.opcode == APM_IPC_OP_INSTALL {
            let (nbuf, nlen) = apm_unpack_name24(msg.payload);
            let flags = (msg.arg0 & 0xFFFF_FFFF) as u32;
            if (flags & APM_FLAG_CREATE_SHORTCUT) != 0 {
                let icon_kind = if (flags & APM_FLAG_DRIVER) != 0 { 1 } else { 0 };
                upsert_desktop_shortcut(st, &nbuf[..nlen], icon_kind, flags);
                dirty = true;
            }
        } else if msg.opcode == APM_IPC_OP_SHORTCUT_UPDATE {
            let (nbuf, nlen) = apm_unpack_name24(msg.payload);
            let flags = (msg.arg0 & 0xFFFF_FFFF) as u32;
            if (flags & APM_FLAG_SHORTCUT_REMOVE) != 0 {
                remove_desktop_shortcut(st, &nbuf[..nlen]);
            } else {
                let icon_kind = if (flags & APM_FLAG_DRIVER) != 0 { 1 } else { 0 };
                upsert_desktop_shortcut(st, &nbuf[..nlen], icon_kind, flags);
            }
            dirty = true;
        } else if msg.opcode == HID_OP_KEY {
            let ch = (msg.arg0 & 0xFF) as u8;
            let ext_kc = ((msg.arg0 >> 16) & 0xFFFF) as u16;
            let mods = (msg.arg1 & 0xFF) as u8;
            let ctrl = (mods & KEY_MOD_CTRL) != 0;
            let alt = (mods & KEY_MOD_ALT) != 0;

            if ctrl && (ch == b'k' || ch == b'K') {
                st.launcher.open = false;
                st.wm.palette.open = !st.wm.palette.open;
                st.wm.palette.clear();
                st.wm.damage.mark_full();
            } else if ext_kc == KEY_EXT_SUPER || ((alt || ctrl) && ch == b' ') {
                st.launcher.open = !st.launcher.open;
                if st.launcher.open {
                    st.launcher.clear_query();
                }
                st.wm.damage.mark_full();
            } else if alt && (b'1'..=b'4').contains(&ch) {
                st.wm.overview_open = false;
                st.wm.switch_workspace((ch - b'1') as usize, st.personalize.shell);
            } else if ch == 0x1B || ext_kc == KEY_EXT_ESC {
                st.wm.palette.open = false;
                st.wm.overview_open = false;
                st.launcher.open = false;
                st.wm.damage.mark_full();
            } else if st.wm.palette.open {
                if ch == 0x08 || ch == 0x7F || ext_kc == KEY_EXT_BACKSPACE {
                    st.wm.palette.pop_char();
                } else if ext_kc == KEY_EXT_UP {
                    st.wm.palette.selected = st.wm.palette.selected.saturating_sub(1);
                } else if ext_kc == KEY_EXT_DOWN {
                    let mut matched = [0usize; COMMAND_COUNT];
                    let cnt = st.wm.palette.matches(&mut matched);
                    if st.wm.palette.selected + 1 < cnt {
                        st.wm.palette.selected += 1;
                    }
                } else if ch == b'\r' || ch == b'\n' || ext_kc == KEY_EXT_ENTER {
                    let mut matched = [0usize; COMMAND_COUNT];
                    let cnt = st.wm.palette.matches(&mut matched);
                    if cnt > 0 {
                        let pick = st.wm.palette.selected.min(cnt - 1);
                        let act = PALETTE_ITEMS[matched[pick]].action;
                        st.wm.palette.open = false;
                        execute_palette_action(st, act);
                    }
                } else if (0x20..=0x7E).contains(&ch) {
                    st.wm.palette.push_char(ch);
                }
                st.wm.damage.mark_full();
            } else if st.launcher.open {
                if ch == 0x08 || ch == 0x7F || ext_kc == KEY_EXT_BACKSPACE {
                    st.launcher.pop_char();
                } else if ext_kc == KEY_EXT_UP {
                    st.launcher.scroll_row = st.launcher.scroll_row.saturating_sub(1);
                } else if ext_kc == KEY_EXT_DOWN {
                    let mut matched = [0usize; LAUNCHER_APP_COUNT];
                    let cnt = st.launcher.matching_apps(&mut matched);
                    if (st.launcher.scroll_row + 1) * LAUNCHER_COLS < cnt {
                        st.launcher.scroll_row = st.launcher.scroll_row.saturating_add(1);
                    }
                } else if ch == b'\r' || ch == b'\n' || ext_kc == KEY_EXT_ENTER {
                    if st.launcher.tab == LauncherTab::Applications {
                        let mut matched = [0usize; LAUNCHER_APP_COUNT];
                        let cnt = st.launcher.matching_apps(&mut matched);
                        if cnt > 0 {
                            st.launcher.open = false;
                            execute_launch_target(st, LAUNCHER_APPS[matched[0]].target);
                        }
                    } else {
                        let mut matched = [0usize; LAUNCHER_PLACE_COUNT];
                        let cnt = st.launcher.matching_places(&mut matched);
                        if cnt > 0 {
                            st.launcher.open = false;
                            execute_launch_target(st, LAUNCHER_PLACES[matched[0]].target);
                        }
                    }
                } else if (0x20..=0x7E).contains(&ch) {
                    st.launcher.push_char(ch);
                }
                st.wm.damage.mark_full();
            } else if ch == 0x08 || ch == 0x7F || ext_kc == KEY_EXT_BACKSPACE {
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
                        if idx < MAX_DRIVER_SLOTS && h.generation() >= st.live_drivers[idx].next_gen {
                            if st.live_drivers[idx].active == 0 {
                                st.live_driver_count = st.live_driver_count.saturating_add(1);
                            }
                            st.live_drivers[idx].driver_id = driver_id;
                            st.live_drivers[idx].next_gen = h.generation();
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
                            st.live_drivers[idx].next_gen = if h.generation() == u16::MAX {
                                1
                            } else {
                                h.generation() + 1
                            };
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
            refresh_tray_status_from_drivers(st);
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
        } else if msg.opcode == ABI_OP_POWER_STATE {
            st.last_power_action = (msg.arg0 & 0xFFFF_FFFF) as u32;
            st.last_power_state = ((msg.arg1 >> 32) & 0xFFFF_FFFF) as u32;
            st.wm.damage.mark_full();
            dirty = true;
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
    let is_breeze = st.personalize.theme_id == ThemeId::BreezeDark;
    let title_bg = if is_breeze { st.personalize.theme.window_bg } else { win.accent_argb };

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
            alpha: 245,
            radius: 0,
            shader_slot: 1,
            rect: win.title_bar_rect(),
            color0: title_bg,
            color1: title_bg,
            border: bdr,
            z_depth: win.depth_z,
        },
    );
    flush_gpu_ring(fb);

    if is_breeze {
        let tb = win.title_bar_rect();
        fill_rect_raw(fb, Rect::new(tb.x + 1, tb.bottom() - 1, tb.w - 2, 1), st.personalize.theme.window_border_idle, 255);
        if focused {
            fill_rect_raw(fb, Rect::new(tb.x + 1, tb.y + 1, tb.w - 2, 2), st.personalize.theme.accent, 255);
        }
        let title_y = win.rect.y + (TITLE_H - 8) / 2;
        draw_text_fit(fb, win.rect.x + 12, title_y, win.rect.w - 76, win.title_bytes(), st.personalize.theme.text_fg);
        let min_r = win.min_btn_rect();
        let max_r = win.max_btn_rect();
        let cls_r = win.close_btn_rect();
        fill_rounded_rect_raw(fb, min_r, 3, 0xFF31_363B, 240);
        draw_text(fb, min_r.x + 3, min_r.y + 3, b"_", st.personalize.theme.text_muted, 1);
        fill_rounded_rect_raw(fb, max_r, 3, 0xFF31_363B, 240);
        draw_text(fb, max_r.x + 3, max_r.y + 3, b"+", st.personalize.theme.text_muted, 1);
        fill_rounded_rect_raw(fb, cls_r, 3, if focused { 0xFFDA_4453 } else { 0xFF31_363B }, 240);
        draw_text(fb, cls_r.x + 3, cls_r.y + 3, b"x", st.personalize.theme.text_fg, 1);
    } else {
        let title_y = win.rect.y + (TITLE_H - 8) / 2;
        draw_text_fit(fb, win.rect.x + 12, title_y, win.rect.w - 76, win.title_bytes(), COL_WHITE);
        fill_rounded_rect_raw(fb, win.min_btn_rect(), 3, COL_EMERALD, 255);
        fill_rounded_rect_raw(fb, win.max_btn_rect(), 3, COL_AMBER, 255);
        fill_rounded_rect_raw(fb, win.close_btn_rect(), 3, COL_MUTED_RED, 255);
    }
}

fn draw_telemetry_window(fb: &FbInfo, win: &Window, tel: &KernelTelemetryView, st: &CompositorState, focused: bool) {
    draw_window_chrome(fb, win, st, focused);
    let lx = win.rect.x + 12;
    let mut y = win.rect.y + TITLE_H + 8;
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
    y += 14;

    lf.clear();
    lf.push_bytes(b"PWR ABI    : ACT=");
    lf.push_u64(st.last_power_action as u64);
    lf.push_bytes(b" ST=");
    lf.push_u64(st.last_power_state as u64);
    lf.push_bytes(b" TBL=0x");
    lf.push_hex(st.last_rsdp_or_dtb, 8);
    draw_text_fit(fb, lx, y, max_w, lf.as_bytes(), COL_AMBER);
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
    let mut y = win.rect.y + TITLE_H + 8;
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
    let mut y = win.rect.y + TITLE_H + 8;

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
    if win.aep_slot >= 0 && blit_aep_surface(fb, win, win.aep_slot as usize) {
        st.xml_action_count = 0;
        return;
    }
    let inner = Rect::new(win.rect.x + 8, win.rect.y + TITLE_H + 6, win.rect.w - 16, win.rect.h - TITLE_H - 14);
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
    let max_w = (win.rect.w - 24).max(60);
    let mut y = win.rect.y + TITLE_H + 8;

    let mut lf = LineFmt::new();
    lf.push_bytes(b"abanto://trash  (");
    lf.push_u64(st.trash.active_count() as u64);
    lf.push_bytes(b" items, ");
    lf.push_u64(st.trash.retention_days as u64);
    lf.push_bytes(b"d retention)");
    draw_text_fit(fb, lx, y, (max_w - 104).max(40), lf.as_bytes(), COL_WHITE);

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
    let max_w = (win.rect.w - 24).max(60);
    let mut y = win.rect.y + TITLE_H + 8;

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
        let btn = Rect::new(
            lx,
            (win.rect.bottom() - 34).max(win.rect.y + TITLE_H + 8),
            140.min(max_w),
            22,
        );
        fill_rounded_rect_raw(fb, btn, 4, 0xFF06_5F46, 240);
        stroke_rect_raw(fb, btn, COL_EMERALD);
        draw_text_fit(fb, btn.x + 12, btn.y + 7, (btn.w - 16).max(24), b"SIGNAL AEP8 IPC", COL_WHITE);
    }
}

// ---------------------------------------------------------------------------
// 3D Perspective Activities Overview (softfloat-safe Q16.16)
// ---------------------------------------------------------------------------

fn draw_3d_overview(fb: &FbInfo, st: &CompositorState) {
    let sw = fb.width as i32;
    let sh = fb.height as i32;
    let card_w = (sw / 2 - 24).clamp(120, 480);
    let card_h = (sh / 2 - 48).clamp(90, 320);
    let s_q = q16_sin_deg(st.wm.overview_angle_deg);
    let c_q = q16_cos_deg(st.wm.overview_angle_deg);
    let bob = q16_mul(s_q, 4 * Q16_ONE) >> 16;
    let persp_x = q16_mul(c_q, 3 * Q16_ONE) >> 16;

    draw_text_fit(fb, 16, 32, (sw - 32).max(100), b"3D WORKSPACE OVERVIEW (Q16.16 SOFTFLOAT - CLICK TO SWITCH)", COL_SKY);

    let mut ws = 0usize;
    while ws < WORKSPACE_COUNT {
        let cx = if ws % 2 == 0 {
            16 + persp_x
        } else {
            (sw - card_w - 16).max(sw / 2 + 8) - persp_x
        };
        let cy = if ws < 2 { 44 + bob } else { sh / 2 + 8 - bob };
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

    let mut matched = [0usize; COMMAND_COUNT];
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

    if sw >= 400 {
        let lay_r = topbar_layout_rect();
        fill_rounded_rect_raw(fb, lay_r, 4, if st.wm.layout_mode == LayoutMode::AutoTile { 0xFF06_5F46 } else { 0xFF1E_293B }, 255);
        draw_text_fit(fb, lay_r.x + 8, lay_r.y + 7, lay_r.w - 10, if st.wm.layout_mode == LayoutMode::AutoTile { b"TILE" } else { b"FLOAT" }, COL_WHITE);
    }

    if sw >= 480 {
        let sh_r = topbar_shell_rect();
        fill_rounded_rect_raw(fb, sh_r, 4, 0xFF1E_293B, 255);
        draw_text_fit(fb, sh_r.x + 6, sh_r.y + 7, sh_r.w - 8, st.personalize.shell.name_bytes(), COL_SKY);
    }

    if sw >= 560 {
        let pal_r = topbar_palette_rect();
        fill_rounded_rect_raw(fb, pal_r, 4, 0xFF1E_293B, 255);
        draw_text_fit(fb, pal_r.x + 8, pal_r.y + 7, pal_r.w - 10, b"CTRL+K", COL_AMBER);
    }

    let slp_r = topbar_sleep_rect(sw);
    if !slp_r.is_empty() {
        fill_rounded_rect_raw(fb, slp_r, 4, 0xFF0F_172A, 255);
        draw_text_fit(fb, slp_r.x + 7, slp_r.y + 7, slp_r.w - 10, b"SLP", COL_SKY);
    }

    let rst_r = topbar_restart_rect(sw);
    if !rst_r.is_empty() {
        fill_rounded_rect_raw(fb, rst_r, 4, 0xFF0F_172A, 255);
        draw_text_fit(fb, rst_r.x + 7, rst_r.y + 7, rst_r.w - 10, b"RST", COL_AMBER);
    }

    let off_r = topbar_poweroff_rect(sw);
    if !off_r.is_empty() {
        fill_rounded_rect_raw(fb, off_r, 4, 0xFF7F_1D1D, 255);
        draw_text_fit(fb, off_r.x + 7, off_r.y + 7, off_r.w - 10, b"OFF", COL_WHITE);
    }

    let th_r = topbar_theme_rect(sw);
    if !th_r.is_empty() {
        fill_rounded_rect_raw(fb, th_r, 4, 0xFF1E_293B, 255);
        draw_text_fit(fb, th_r.x + 6, th_r.y + 7, th_r.w - 8, st.personalize.theme_id.name_bytes(), COL_EMERALD);
    }

    let tr_r = topbar_trash_rect(sw);
    if !tr_r.is_empty() {
        fill_rounded_rect_raw(fb, tr_r, 4, 0xFF4C_1D95, 255);
        let mut lf = LineFmt::new();
        lf.push_bytes(b"BIN:");
        lf.push_u64(st.trash.active_count() as u64);
        draw_text_fit(fb, tr_r.x + 6, tr_r.y + 7, (tr_r.w - 8).max(20), lf.as_bytes(), COL_WHITE);
    }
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
        if !r.is_empty() {
            let it = &WIN11_PINNED_ITEMS[i];
            fill_rounded_rect_raw(fb, r, 4, it.fill, 240);
            stroke_rect_raw(fb, r, it.accent);
            draw_text_fit(fb, r.x + 4, r.y + 8, (r.w - 6).max(16), it.badge, COL_WHITE);
        }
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

// ---------------------------------------------------------------------------
// KDE Plasma Breeze Dark Desktop Grid, Bottom Panel, Tray & App Launcher
// ---------------------------------------------------------------------------

#[inline]
fn draw_centered_text(fb: &FbInfo, r: Rect, y: i32, text: &[u8], color: u32) {
    let max_chars = ((r.w - 4) / 8).max(1) as usize;
    let shown = text.len().min(max_chars);
    let tw = (shown as i32) * 8;
    let tx = r.x + ((r.w - tw) / 2).max(2);
    draw_text(fb, tx, y, &text[..shown], color, 1);
}

#[inline]
fn format_two_digits(val: u64, dst: &mut LineFmt) {
    dst.push_byte(b'0' + ((val / 10) % 10) as u8);
    dst.push_byte(b'0' + (val % 10) as u8);
}

fn desktop_icon_kind(action: &[u8]) -> Icon3dKind {
    if action == b"app:notes" {
        Icon3dKind::DocText
    } else if action == b"app:firefox" {
        Icon3dKind::Firefox
    } else if action == b"app:explorer" {
        Icon3dKind::FileManager
    } else if action == b"app:terminal" {
        Icon3dKind::Terminal
    } else if action == b"app:trash" {
        Icon3dKind::Trash
    } else if action == b"app:telemetry" {
        Icon3dKind::SysMonitor
    } else if action == b"app:settings" {
        Icon3dKind::Settings
    } else {
        Icon3dKind::AppStore
    }
}

fn launcher_app_icon_kind(idx: usize) -> Icon3dKind {
    match idx {
        0 => Icon3dKind::FileManager,
        1 => Icon3dKind::Terminal,
        2 => Icon3dKind::Firefox,
        3 => Icon3dKind::SysMonitor,
        4 => Icon3dKind::Settings,
        5 => Icon3dKind::AppStore,
        6 => Icon3dKind::Trash,
        7 => Icon3dKind::Overview3d,
        8 => Icon3dKind::DocText,
        9 => Icon3dKind::Brave,
        10 => Icon3dKind::ThemePalette,
        11 => Icon3dKind::AutoTile,
        12 => Icon3dKind::ShellMode,
        _ => Icon3dKind::DocsHelp,
    }
}

fn draw_desktop_icons(fb: &FbInfo, st: &CompositorState) {
    if !st.personalize.shell.has_breeze_panel() || st.wm.overview_open || st.wm.active_workspace != 0 {
        return;
    }
    let sh = fb.height as i32;
    let ph = st.panel_spec.height;
    let cnt = st.desktop_spec.icon_count;
    let mut i = 0usize;
    while i < cnt {
        let ic = &st.desktop_spec.icons[i];
        let r = desktop_icon_rect(&st.desktop_spec, sh, ph, i);
        let selected = st.launcher.selected_desktop_icon == i as i8;
        if selected {
            fill_glass_panel_3d(fb, r, 7, 0xFF2B_5B84, 118, 0xFF60_A5FA, 210, 0xFFFF_FFFF, 64, 6);
        }
        let tile = Rect::new(r.x + (r.w - 44) / 2, r.y + 4, 44, 44);
        draw_shadow_3d(fb, tile, 8, 10);
        let act = &ic.action[..(ic.action_len as usize).min(ic.action.len())];
        draw_icon_3d(fb, tile, desktop_icon_kind(act), st.desktop_spec.fg, ic.border);

        let lbl = &ic.label[..(ic.label_len as usize).min(ic.label.len())];
        draw_centered_text_shadow(fb, r, r.y + 52, lbl, 0xFFF8_FAFC, 210);

        if ic.sublabel_len > 0 {
            let sub = &ic.sublabel[..(ic.sublabel_len as usize).min(ic.sublabel.len())];
            draw_centered_text_shadow(fb, r, r.y + 64, sub, 0xFFCB_D5E1, 190);
        }
        i += 1;
    }

    // Dynamic Desktop Shortcuts created by Wizard / `apm install --shortcut`
    let mut ord = 0usize;
    let mut si = 0usize;
    while si < APM_MAX_SHORTCUTS {
        let sc = &st.shortcuts[si];
        if sc.active != 0 {
            let r = dynamic_shortcut_rect(st, sh, ph, ord);
            let selected = st.selected_shortcut == si as i8;
            if selected {
                fill_glass_panel_3d(fb, r, 7, 0xFF2B_5B84, 128, 0xFF60_A5FA, 220, 0xFFFF_FFFF, 72, 6);
            }
            let tile = Rect::new(r.x + (r.w - 44) / 2, r.y + 4, 44, 44);
            let icon_kind = if sc.icon_kind == 1 {
                Icon3dKind::Settings
            } else {
                Icon3dKind::AppStore
            };
            draw_shadow_3d(fb, tile, 8, 12);
            draw_icon_3d(fb, tile, icon_kind, 0xFFF8_FAFC, 0xFF38_BDF8);
            draw_centered_text_shadow(fb, r, r.y + 52, sc.name_bytes(), 0xFFF8_FAFC, 210);
            ord += 1;
        }
        si += 1;
    }
}

fn draw_setup_wizard(fb: &FbInfo, st: &mut CompositorState) {
    if !st.wizard.open {
        return;
    }
    let sw = fb.width as i32;
    let sh = fb.height as i32;
    let wr = wizard_dialog_rect(sw, sh);
    fill_rounded_rect_raw(fb, wr, 8, 0xFF0F_172A, 248);
    stroke_rect_raw(fb, wr, 0xFF38_BDF8);

    // Title bar
    fill_rect_raw(fb, Rect::new(wr.x + 1, wr.y + 1, wr.w - 2, 28), 0xFF1E_293B, 255);
    draw_text_fit(fb, wr.x + 12, wr.y + 10, wr.w - 50, b"ABANTO Setup Wizard", 0xFFF8_FAFC);
    let close_r = Rect::new(wr.right() - 28, wr.y + 6, 20, 18);
    fill_rect_raw(fb, close_r, 0xFF99_1B1B, 255);
    draw_centered_text(fb, close_r, close_r.y + 5, b"X", 0xFFF8_FAFC);

    // Step indicator strip
    let step_lbl: &[u8] = match st.wizard.step {
        1 => b"Step 1/4: Welcome",
        2 => b"Step 2/4: Permissions & Options",
        3 => b"Step 3/4: Installing...",
        _ => b"Step 4/4: Installation Complete",
    };
    draw_text_fit(fb, wr.x + 20, wr.y + 44, wr.w - 40, step_lbl, 0xFF38_BDF8);
    fill_rect_raw(fb, Rect::new(wr.x + 20, wr.y + 62, wr.w - 40, 1), 0xFF33_4155, 255);

    let pkg_type: &[u8] = if st.wizard.is_driver { b"Hardware Driver (.adm)" } else { b"Application (.aep)" };
    let mut name_buf = [0u8; 40];
    let nlen = (st.wizard.name_len as usize).min(24);
    name_buf[..9].copy_from_slice(b"Package: ");
    name_buf[9..9 + nlen].copy_from_slice(&st.wizard.name[..nlen]);

    match st.wizard.step {
        1 => {
            draw_text_fit(fb, wr.x + 20, wr.y + 78, wr.w - 40, &name_buf[..9 + nlen], 0xFFF8_FAFC);
            draw_text_fit(fb, wr.x + 20, wr.y + 100, wr.w - 40, pkg_type, 0xFF10_B981);
            draw_text_fit(fb, wr.x + 20, wr.y + 122, wr.w - 40, b"Ready to verify ADM9/AEP9 signature & CRC32.", 0xFF94_A3B8);
            let mut sz_txt = [0u8; 24];
            sz_txt[..6].copy_from_slice(b"Size: ");
            let mut kb = (st.wizard.size_bytes / 1024).max(1);
            let mut digits = [0u8; 10];
            let mut dc = 0usize;
            while kb > 0 && dc < 10 {
                digits[dc] = b'0' + (kb % 10) as u8;
                kb /= 10;
                dc += 1;
            }
            let mut pos = 6usize;
            while dc > 0 {
                dc -= 1;
                sz_txt[pos] = digits[dc];
                pos += 1;
            }
            sz_txt[pos] = b'K';
            sz_txt[pos + 1] = b'B';
            draw_text_fit(fb, wr.x + 20, wr.y + 144, wr.w - 40, &sz_txt[..pos + 2], 0xFFE2_E8F0);
        }
        2 => {
            draw_text_fit(fb, wr.x + 20, wr.y + 78, wr.w - 40, b"Required Sandbox Capabilities:", 0xFFF8_FAFC);
            let caps_line: &[u8] = if st.wizard.is_driver {
                b"  MMIO_BASE (0x10000000) | DMA_COHERENT | IRQ_ACK"
            } else {
                b"  FB_PRESENT | IPC_SEND | IPC_RECV | AFS24_FS"
            };
            draw_text_fit(fb, wr.x + 20, wr.y + 100, wr.w - 40, caps_line, 0xFF10_B981);
            draw_text_fit(fb, wr.x + 20, wr.y + 124, wr.w - 40, b"Isolated in Ring-3 / EL0 / U-Mode sandbox.", 0xFF94_A3B8);

            // Mouse-clickable "Create a desktop shortcut" checkbox
            let chk_box = Rect::new(wr.x + 20, wr.y + 154, 18, 18);
            fill_rect_raw(fb, chk_box, if st.wizard.create_shortcut { 0xFF02_84C7 } else { 0xFF1E_293B }, 255);
            stroke_rect_raw(fb, chk_box, 0xFF38_BDF8);
            if st.wizard.create_shortcut {
                draw_centered_text(fb, chk_box, chk_box.y + 5, b"X", 0xFFF8_FAFC);
            }
            draw_text_fit(fb, chk_box.right() + 10, wr.y + 158, wr.w - 72, b"Create a desktop shortcut", 0xFFF8_FAFC);
        }
        3 => {
            // Advance live installation progress 0% -> 100%
            if !st.wizard.install_dispatched {
                let mut flags = if st.wizard.is_driver { APM_FLAG_DRIVER } else { APM_FLAG_APP };
                if st.wizard.create_shortcut {
                    flags |= APM_FLAG_CREATE_SHORTCUT;
                }
                let mut copy = [0u8; 24];
                copy[..nlen].copy_from_slice(&st.wizard.name[..nlen]);
                push_gui_apm_ipc(
                    APM_IPC_OP_INSTALL,
                    flags,
                    st.wizard.size_bytes,
                    st.wizard.required_caps,
                    &copy[..nlen],
                );
                if st.wizard.create_shortcut {
                    upsert_desktop_shortcut(st, &copy[..nlen], if st.wizard.is_driver { 1 } else { 0 }, flags);
                }
                st.wizard.install_dispatched = true;
            }
            draw_text_fit(fb, wr.x + 20, wr.y + 84, wr.w - 40, &name_buf[..9 + nlen], 0xFFF8_FAFC);
            draw_text_fit(fb, wr.x + 20, wr.y + 108, wr.w - 40, b"Binding package in AFS24 & DriverStore...", 0xFF94_A3B8);
            let bar = Rect::new(wr.x + 20, wr.y + 138, wr.w - 40, 20);
            fill_rect_raw(fb, bar, 0xFF1E_293B, 255);
            stroke_rect_raw(fb, bar, 0xFF38_BDF8);
            let fill_w = ((bar.w - 4) * (st.wizard.progress_pct as i32)) / 100;
            fill_rect_raw(fb, Rect::new(bar.x + 2, bar.y + 2, fill_w.max(0), bar.h - 4), 0xFF10_B981, 255);
            if st.wizard.progress_pct < 100 {
                st.wizard.progress_pct = st.wizard.progress_pct.saturating_add(17).min(100);
                st.wm.damage.mark_full();
            } else {
                st.wizard.step = 4;
                st.wm.damage.mark_full();
            }
        }
        _ => {
            draw_text_fit(fb, wr.x + 20, wr.y + 88, wr.w - 40, b"Installation Complete", 0xFF10_B981);
            draw_text_fit(fb, wr.x + 20, wr.y + 114, wr.w - 40, &name_buf[..9 + nlen], 0xFFF8_FAFC);
            let sc_note: &[u8] = if st.wizard.create_shortcut {
                b"Desktop shortcut added and saved to AFS24."
            } else {
                b"Installed cleanly without desktop shortcut."
            };
            draw_text_fit(fb, wr.x + 20, wr.y + 140, wr.w - 40, sc_note, 0xFF94_A3B8);
        }
    }

    // Bottom navigation buttons
    fill_rect_raw(fb, Rect::new(wr.x + 1, wr.bottom() - 44, wr.w - 2, 43), 0xFF1E_293B, 255);
    let btn_cancel = Rect::new(wr.right() - 92, wr.bottom() - 34, 78, 24);
    let btn_next = Rect::new(wr.right() - 180, wr.bottom() - 34, 80, 24);
    let btn_back = Rect::new(wr.right() - 268, wr.bottom() - 34, 80, 24);

    if st.wizard.step == 2 {
        fill_rounded_rect_raw(fb, btn_back, 4, 0xFF33_4155, 255);
        draw_centered_text(fb, btn_back, btn_back.y + 8, b"< Back", 0xFFF8_FAFC);
    }
    if st.wizard.step == 1 || st.wizard.step == 2 {
        let lbl: &[u8] = if st.wizard.step == 1 { b"Next >" } else { b"Install" };
        fill_rounded_rect_raw(fb, btn_next, 4, 0xFF02_84C7, 255);
        draw_centered_text(fb, btn_next, btn_next.y + 8, lbl, 0xFFF8_FAFC);
        fill_rounded_rect_raw(fb, btn_cancel, 4, 0xFF33_4155, 255);
        draw_centered_text(fb, btn_cancel, btn_cancel.y + 8, b"Cancel", 0xFFF8_FAFC);
    } else if st.wizard.step == 4 {
        fill_rounded_rect_raw(fb, btn_next, 4, 0xFF10_B981, 255);
        draw_centered_text(fb, btn_next, btn_next.y + 8, b"Finish", 0xFF0F_172A);
    }
}

fn draw_context_menu(fb: &FbInfo, st: &CompositorState) {
    if !st.ctx_menu.open {
        return;
    }
    let mr = Rect::new(st.ctx_menu.x, st.ctx_menu.y, 168, 78);
    fill_rounded_rect_raw(fb, mr, 5, 0xFF0F_172A, 248);
    stroke_rect_raw(fb, mr, 0xFF38_BDF8);
    let items: [&[u8]; 3] = [b"Open", b"Create Shortcut", b"Remove from Desktop"];
    let mut i = 0usize;
    while i < 3 {
        let ry = mr.y + 6 + (i as i32) * 22;
        draw_text_fit(fb, mr.x + 12, ry + 6, mr.w - 20, items[i], 0xFFF8_FAFC);
        i += 1;
    }
}

fn task_action_window_kind(act: &[u8]) -> Option<WindowKind> {
    if act == b"app:explorer" {
        Some(WindowKind::Explorer)
    } else if act == b"app:terminal" || act == b"app:notes" {
        Some(WindowKind::Terminal)
    } else if act == b"app:firefox" {
        Some(WindowKind::Firefox)
    } else if act == b"app:telemetry" {
        Some(WindowKind::Telemetry)
    } else if act == b"app:settings" {
        Some(WindowKind::Personalize)
    } else if act == b"app:trash" {
        Some(WindowKind::RecycleBin)
    } else {
        None
    }
}

fn draw_breeze_tray_glyph(fb: &FbInfo, r: Rect, kind_idx: usize, active: bool, accent: u32, fg: u32, muted: u32) {
    let col = if active { fg } else { muted };
    let cx = r.x + r.w / 2;
    let cy = r.y + r.h / 2;
    match kind_idx {
        0 => {
            // USB / Hot-plug trident indicator
            let c = if active { accent } else { muted };
            fill_rect_raw(fb, Rect::new(cx - 1, cy - 6, 2, 11), c, 255);
            fill_rect_raw(fb, Rect::new(cx - 4, cy - 3, 8, 2), c, 255);
            fill_rect_raw(fb, Rect::new(cx - 4, cy - 5, 2, 2), c, 255);
            fill_rect_raw(fb, Rect::new(cx + 2, cy - 5, 2, 2), c, 255);
            fill_rect_raw(fb, Rect::new(cx - 2, cy + 4, 4, 3), c, 255);
        }
        1 => {
            // Network link bars (3 ascending bars)
            let c = if active { COL_EMERALD } else { muted };
            fill_rect_raw(fb, Rect::new(cx - 5, cy + 1, 2, 5), c, 255);
            fill_rect_raw(fb, Rect::new(cx - 1, cy - 2, 2, 8), c, 255);
            fill_rect_raw(fb, Rect::new(cx + 3, cy - 5, 2, 11), c, 255);
        }
        2 => {
            // Audio speaker + wave
            fill_rect_raw(fb, Rect::new(cx - 6, cy - 2, 3, 4), col, 255);
            fill_rect_raw(fb, Rect::new(cx - 3, cy - 4, 3, 8), col, 255);
            if active {
                fill_rect_raw(fb, Rect::new(cx + 2, cy - 3, 1, 6), accent, 255);
                fill_rect_raw(fb, Rect::new(cx + 4, cy - 5, 1, 10), accent, 255);
            }
        }
        _ => {
            // Power / Battery status indicator
            let bat_col = if active { accent } else { COL_AMBER };
            stroke_rect_raw(fb, Rect::new(cx - 6, cy - 4, 11, 8), col);
            fill_rect_raw(fb, Rect::new(cx + 5, cy - 2, 2, 4), col, 255);
            fill_rect_raw(fb, Rect::new(cx - 4, cy - 2, 7, 4), bat_col, 255);
        }
    }
}

fn draw_breeze_panel(fb: &FbInfo, st: &CompositorState) {
    let sw = fb.width as i32;
    let sh = fb.height as i32;
    let pl = &st.plasma_spec;
    let ph = st.panel_spec.height;
    let bar = breeze_panel_rect(sw, sh, ph);

    // 42px Alpha-blended glassmorphism taskbar with elevation_3d shadow & 1px #FFFFFF25 highlight
    fill_glass_panel_3d(
        fb,
        bar,
        0,
        pl.taskbar_bg,
        pl.taskbar_alpha,
        0xFF2D_3748,
        140,
        pl.taskbar_highlight,
        pl.taskbar_highlight_alpha,
        pl.taskbar_elevation,
    );

    // 1. Beveled 3D Start Button (`abanto_logo_3d`)
    let lbtn = breeze_launcher_btn_rect(sh, ph);
    if st.launcher.open {
        fill_beveled_tile_3d(fb, lbtn, 6, 0xFF25_63EB, 0xFF1E_3A8A, pl.active_underline, 240, true);
        fill_rect_raw(fb, Rect::new(lbtn.x + 4, lbtn.bottom() - 2, lbtn.w - 8, 2), pl.active_underline, 255);
    } else {
        fill_beveled_tile_3d(fb, lbtn, 6, 0xFF26_2C38, 0xFF16_1A22, 0xFF4A_5568, 220, false);
    }
    let logo_r = Rect::new(lbtn.x + 4, lbtn.y + 4, (lbtn.w - 8).max(16), (lbtn.h - 8).max(16));
    draw_icon_3d(fb, logo_r, Icon3dKind::AbantoLogo, 0xFFF8_FAFC, pl.active_underline);

    // 2. Pinned & Running Task Apps with active `#3B82F6` underline
    let task_cnt = st.panel_spec.task_count;
    let mut ti = 0usize;
    while ti < task_cnt {
        let task = &st.panel_spec.tasks[ti];
        let tr = breeze_task_rect(sw, sh, ph, ti, task_cnt);
        if tr.is_empty() {
            ti += 1;
            continue;
        }
        let act = &task.action[..(task.action_len as usize).min(task.action.len())];
        let mut is_open = false;
        let mut is_focused = false;
        if let Some(kind) = task_action_window_kind(act) {
            let mut wi = 0usize;
            while wi < MAX_WINDOWS {
                let w = &st.wm.windows[wi];
                if w.active && w.visible && w.workspace == st.wm.active_workspace && w.kind == kind {
                    is_open = true;
                    if st.wm.focused_slot == Some(wi) && !w.minimized {
                        is_focused = true;
                    }
                    break;
                }
                wi += 1;
            }
        }

        if is_focused {
            fill_beveled_tile_3d(fb, tr, 5, 0xFF2E_3748, 0xFF1E_2430, 0xFF4B_5563, 215, true);
        } else if is_open {
            fill_rounded_grad(fb, tr, 5, 0xFF24_2B36, 0xFF1A_1F28, 165);
        }
        if is_open {
            let bar_h = if is_focused { 3 } else { 2 };
            fill_rect_raw(
                fb,
                Rect::new(tr.x + 6, tr.bottom() - bar_h, tr.w - 12, bar_h),
                pl.active_underline,
                255,
            );
        }

        let label = &task.label[..(task.label_len as usize).min(task.label.len())];
        let icon_r = Rect::new(tr.x + 6, tr.y + (tr.h - 22) / 2, 22, 22);
        if tr.w >= 92 {
            draw_icon_3d(fb, icon_r, desktop_icon_kind(act), st.panel_spec.fg, pl.active_underline);
            draw_text_shadow(
                fb,
                tr.x + 33,
                tr.y + (tr.h - 8) / 2,
                tr.w - 37,
                label,
                if is_focused { 0xFFF8_FAFC } else { 0xFFCB_D5E1 },
                150,
            );
        } else {
            let cr = Rect::new(tr.x + (tr.w - 22) / 2, tr.y + (tr.h - 22) / 2, 22, 22);
            draw_icon_3d(fb, cr, desktop_icon_kind(act), st.panel_spec.fg, pl.active_underline);
        }
        ti += 1;
    }

    // 3. Right Section: Workspace chip + 3D System Tray Icons + Two-Line Clock
    let ws_r = breeze_ws_rect(sw, sh, ph);
    if !ws_r.is_empty() {
        fill_beveled_tile_3d(fb, ws_r, 4, 0xFF27_2E3B, 0xFF1A_1F29, 0xFF47_5569, 210, false);
        let ws_lbl = [b'W', b'1' + st.wm.active_workspace];
        draw_centered_text_shadow(fb, ws_r, ws_r.y + (ws_r.h - 8) / 2, &ws_lbl, 0xFF38_BDF8, 120);
    }

    let tray_icons = [Icon3dKind::Usb, Icon3dKind::Wifi, Icon3dKind::Speaker, Icon3dKind::Power];
    let tray_states = [
        st.has_usb_hid != 0,
        st.has_net != 0,
        st.has_audio != 0,
        st.last_power_state == PowerState::Active as u32,
    ];
    let mut tri = 0usize;
    while tri < 4 {
        let tr = breeze_tray_rect(sw, sh, ph, tri);
        if !tr.is_empty() {
            let ic_col = if tray_states[tri] { 0xFFF8_FAFC } else { 0xFF64_748B };
            let ac_col = if tray_states[tri] { pl.active_underline } else { 0xFF47_5569 };
            let ir = Rect::new(tr.x + (tr.w - 16) / 2, tr.y + (tr.h - 16) / 2, 16, 16);
            draw_icon_3d(fb, ir, tray_icons[tri], ic_col, ac_col);
        }
        tri += 1;
    }

    let clk_r = breeze_clock_rect(sw, sh, ph);
    let total_mins = (16u64 * 60 + 12).saturating_add(st.heartbeat_ticks / 60);
    let mins_in_day = total_mins % (24 * 60);
    let hour24 = mins_in_day / 60;
    let minute = mins_in_day % 60;
    let is_pm = hour24 >= 12;
    let hour12 = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    let mut time_fmt = LineFmt::new();
    time_fmt.push_u64(hour12);
    time_fmt.push_byte(b':');
    format_two_digits(minute, &mut time_fmt);
    time_fmt.push_bytes(if is_pm { b" PM" } else { b" AM" });
    draw_centered_text_shadow(fb, clk_r, clk_r.y + 5, time_fmt.as_bytes(), 0xFFF8_FAFC, 150);

    let day_offset = total_mins / (24 * 60);
    let day = 1 + (day_offset % 31);
    let mut date_fmt = LineFmt::new();
    date_fmt.push_bytes(b"03/");
    format_two_digits(day, &mut date_fmt);
    date_fmt.push_bytes(b"/27");
    draw_centered_text_shadow(fb, clk_r, clk_r.y + 19, date_fmt.as_bytes(), 0xFFCB_D5E1, 130);
}

fn draw_breeze_launcher(fb: &FbInfo, st: &CompositorState) {
    if !st.launcher.open {
        return;
    }
    let sw = fb.width as i32;
    let sh = fb.height as i32;
    let ph = st.panel_spec.height;
    let spec = &st.launcher_spec;
    let pl = &st.plasma_spec;
    let pop = launcher_popup_rect(spec, sw, sh, ph);

    // Outer 3D glassmorphism shell (`#1E222AE6`, `#4A556880` border, `elevation_3d=24`, `#FFFFFF25` top highlight)
    fill_glass_panel_3d(
        fb,
        pop,
        pl.launcher_radius,
        pl.launcher_bg,
        pl.launcher_alpha,
        pl.launcher_border,
        pl.launcher_border_alpha,
        0xFFFF_FFFF,
        0x25,
        pl.launcher_elevation,
    );

    // 1. Top Header Bar (`52px`, `#161920F0`): 3D gear avatar + username + Search... + Pin
    let hdr = launcher_header_rect(pop);
    fill_rounded_grad(fb, Rect::new(hdr.x + 1, hdr.y + 1, hdr.w - 2, hdr.h - 2), pl.launcher_radius.saturating_sub(1), pl.header_bg, 0xFF12_151C, pl.header_alpha);
    fill_rect_raw(fb, Rect::new(hdr.x + 1, hdr.bottom() - 1, hdr.w - 2, 1), 0xFF2D_3748, 220);

    let avatar = Rect::new(hdr.x + 14, hdr.y + 10, 32, 32);
    draw_shadow_3d(fb, avatar, 16, 6);
    draw_icon_3d(fb, avatar, Icon3dKind::AbantoLogo, 0xFFF8_FAFC, pl.active_underline);

    let user = &spec.user[..(spec.user_len as usize).min(spec.user.len())];
    draw_text_shadow(fb, avatar.right() + 10, hdr.y + 22, 132, user, 0xFFF8_FAFC, 140);

    let search_x = hdr.x + 196.min(hdr.w / 3);
    let search_w = (hdr.right() - search_x - 42).max(120);
    let search_r = Rect::new(search_x, hdr.y + 10, search_w, 32);
    fill_rounded_grad(fb, search_r, 4, 0xFF0F_1218, 0xFF16_1A22, 245);
    stroke_rounded_rect(fb, search_r, 4, pl.active_underline, if st.launcher.query_len > 0 { 240 } else { 150 });
    fill_rect_raw(fb, Rect::new(search_r.x + 2, search_r.bottom() - 2, search_r.w - 4, 2), pl.active_underline, 255);

    let mut qfmt = LineFmt::new();
    if st.launcher.query_len == 0 {
        let ph_txt = &spec.placeholder[..(spec.placeholder_len as usize).min(spec.placeholder.len())];
        qfmt.push_bytes(ph_txt);
        draw_text_shadow(fb, search_r.x + 10, search_r.y + 12, search_r.w - 20, qfmt.as_bytes(), 0xFF94_A3B8, 90);
    } else {
        qfmt.push_bytes(st.launcher.query_bytes());
        qfmt.push_byte(b'_');
        draw_text_shadow(fb, search_r.x + 10, search_r.y + 12, search_r.w - 20, qfmt.as_bytes(), 0xFFF8_FAFC, 140);
    }

    let pin_r = Rect::new(hdr.right() - 32, hdr.y + 18, 16, 16);
    draw_icon_3d(fb, pin_r, Icon3dKind::Pin, 0xFFCB_D5E1, pl.active_underline);

    // 2. Left Sidebar (`#181B22D8`) + Right 4-Column 3D Icon Grid
    let sb = launcher_sidebar_rect(pop, spec.sidebar_pct);
    let gr = launcher_grid_rect(pop, spec.sidebar_pct);
    fill_rect_raw(fb, sb, pl.sidebar_bg, pl.sidebar_alpha);
    fill_rect_raw(fb, gr, 0xFF14_171E, 210);
    fill_rect_raw(fb, Rect::new(sb.right() - 1, sb.y, 1, sb.h), 0xFF2D_3748, 220);

    if st.launcher.tab == LauncherTab::Applications {
        let cat_count = spec.cat_count.clamp(1, LAUNCHER_CAT_COUNT);
        let mut ci = 0usize;
        while ci < cat_count {
            let cr = launcher_category_rect(pop, spec.sidebar_pct, ci);
            let active = ci == st.launcher.category;
            if active {
                fill_beveled_tile_3d(fb, cr, 4, pl.cat_highlight_bg, 0xFF1D_4263, 0xFF60_A5FA, 235, false);
                fill_rect_raw(fb, Rect::new(cr.x + 1, cr.y + 3, 3, cr.h - 6), 0xFF60_A5FA, 255);
            }
            let ic_name = if ci < pl.cat_count && pl.cat_icon_lens[ci] > 0 {
                &pl.cat_icons[ci][..(pl.cat_icon_lens[ci] as usize).min(16)]
            } else {
                b"grid_3d"
            };
            let ic_r = Rect::new(cr.x + 9, cr.y + (cr.h - 16) / 2, 16, 16);
            draw_icon_3d(fb, ic_r, Icon3dKind::from_name(ic_name), 0xFFF8_FAFC, pl.active_underline);

            let lbl = if ci < spec.cat_count && spec.cat_lens[ci] > 0 {
                &spec.categories[ci][..(spec.cat_lens[ci] as usize).min(20)]
            } else {
                FALLBACK_CATS[ci]
            };
            draw_text_shadow(
                fb,
                cr.x + 31,
                cr.y + (cr.h - 8) / 2,
                cr.w - 35,
                lbl,
                if active { 0xFFF8_FAFC } else { 0xFFCB_D5E1 },
                130,
            );
            ci += 1;
        }

        let mut matched = [0usize; LAUNCHER_APP_COUNT];
        let cnt = st.launcher.matching_apps(&mut matched);
        let row_h = 94.min((gr.h - 16).max(76) / 3).max(78);
        let max_rows = ((gr.h - 12) / row_h).max(1) as usize;
        let max_vis = max_rows * LAUNCHER_COLS;
        let start = (st.launcher.scroll_row * LAUNCHER_COLS).min(cnt);
        let mut vi = 0usize;
        while vi < max_vis && start + vi < cnt {
            let app_idx = matched[start + vi];
            let app = &LAUNCHER_APPS[app_idx];
            let cell = launcher_grid_cell_rect(pop, spec.sidebar_pct, vi);
            let hovered = vi == st.launcher.hovered_item;
            if hovered {
                fill_beveled_tile_3d(fb, cell, 6, 0xFF28_3040, 0xFF1A_202C, 0xFF60_A5FA, 130, true);
            } else {
                fill_rounded_grad(fb, cell, 6, pl.hover_rgba, pl.hover_rgba, 14);
            }
            let icon_r = Rect::new(cell.x + (cell.w - 48) / 2, cell.y + 6, 48, 48);
            draw_shadow_3d(fb, icon_r, 8, 10);
            draw_icon_3d(fb, icon_r, launcher_app_icon_kind(app_idx), 0xFFF8_FAFC, app.accent);
            draw_centered_text_shadow(fb, cell, cell.y + 60, app.label, 0xFFF8_FAFC, 180);
            vi += 1;
        }
        if cnt > max_vis {
            let track = Rect::new(gr.right() - 7, gr.y + 8, 4, (gr.h - 16).max(20));
            fill_rounded_grad(fb, track, 2, 0xFF2D_3748, 0xFF1E_2530, 210);
            let thumb_h = ((track.h * max_vis as i32) / cnt as i32).max(20);
            let thumb_y = track.y + ((track.h - thumb_h) * start as i32) / (cnt - max_vis).max(1) as i32;
            fill_rounded_grad(fb, Rect::new(track.x, thumb_y, track.w, thumb_h), 2, 0xFF60_A5FA, pl.active_underline, 255);
        }
    } else {
        draw_text_shadow(fb, sb.x + 12, sb.y + 14, sb.w - 20, b"Computer Places", 0xFF38_BDF8, 130);
        draw_text_shadow(fb, sb.x + 12, sb.y + 34, sb.w - 20, b"AFS24 Volumes", 0xFFCB_D5E1, 110);
        draw_text_shadow(fb, sb.x + 12, sb.y + 52, sb.w - 20, b"ADM9 Drivers", 0xFFCB_D5E1, 110);

        let mut matched = [0usize; LAUNCHER_PLACE_COUNT];
        let cnt = st.launcher.matching_places(&mut matched);
        let mut vi = 0usize;
        while vi < cnt {
            let pl_item = &LAUNCHER_PLACES[matched[vi]];
            let cell = launcher_grid_cell_rect(pop, spec.sidebar_pct, vi);
            fill_rounded_grad(fb, cell, 6, 0xFF1F_2633, 0xFF16_1B24, 150);
            let icon_r = Rect::new(cell.x + (cell.w - 44) / 2, cell.y + 6, 44, 44);
            let kind = match matched[vi] {
                5 => Icon3dKind::Trash,
                4 => Icon3dKind::Settings,
                _ => Icon3dKind::FileManager,
            };
            draw_shadow_3d(fb, icon_r, 8, 8);
            draw_icon_3d(fb, icon_r, kind, 0xFFF8_FAFC, pl_item.accent);
            draw_centered_text_shadow(fb, cell, cell.y + 54, pl_item.label, 0xFFF8_FAFC, 170);
            draw_centered_text_shadow(fb, cell, cell.y + 66, pl_item.sublabel, 0xFF94_A3B8, 130);
            vi += 1;
        }
    }

    // 3. Bottom Footer Bar (`44px`, `#14171DF5`): Applications | Places + Sleep | Restart | Shut Down | Leave...
    let ft = launcher_footer_rect(pop);
    fill_rect_raw(fb, ft, pl.footer_bg, pl.footer_alpha);
    fill_rect_raw(fb, Rect::new(ft.x + 1, ft.y, ft.w - 2, 1), pl.footer_border, 255);

    let tab_labels: [&[u8]; 2] = [b"Applications", b"Places"];
    let tab_icons = [Icon3dKind::Grid, Icon3dKind::Compass];
    let tabs = [LauncherTab::Applications, LauncherTab::Places];
    let mut tbi = 0usize;
    while tbi < 2 {
        let tr = launcher_footer_tab_rect(pop, tbi);
        let active = st.launcher.tab == tabs[tbi];
        if active {
            fill_beveled_tile_3d(fb, tr, 4, 0xFF2B_5B84, 0xFF1D_4263, 0xFF60_A5FA, 210, false);
            fill_rect_raw(fb, Rect::new(tr.x + 6, tr.y, tr.w - 12, 2), pl.active_underline, 255);
        }
        draw_icon_3d(fb, Rect::new(tr.x + 6, tr.y + 7, 16, 16), tab_icons[tbi], 0xFFF8_FAFC, pl.active_underline);
        draw_text_shadow(fb, tr.x + 25, tr.y + 11, tr.w - 28, tab_labels[tbi], if active { 0xFFF8_FAFC } else { 0xFF94_A3B8 }, 120);
        tbi += 1;
    }

    let pwr_labels: [&[u8]; 4] = [b"Sleep", b"Restart", b"Shut Down", b"Leave"];
    let pwr_icons = [Icon3dKind::Moon, Icon3dKind::Refresh, Icon3dKind::Power, Icon3dKind::Exit];
    let pwr_accents: [u32; 4] = [0xFF38_BDF8, 0xFFF5_9E0B, 0xFFEF_4444, 0xFF64_748B];
    let mut pi = 0usize;
    while pi < 4 {
        let pr = launcher_power_btn_rect(pop, pi);
        if pr.right() <= ft.right() - 2 {
            fill_beveled_tile_3d(fb, pr, 4, 0xFF22_2834, 0xFF15_1922, pwr_accents[pi], 235, false);
            draw_icon_3d(fb, Rect::new(pr.x + 5, pr.y + 7, 16, 16), pwr_icons[pi], 0xFFF8_FAFC, pwr_accents[pi]);
            draw_text_shadow(fb, pr.x + 22, pr.y + 11, pr.w - 24, pwr_labels[pi], 0xFFF8_FAFC, 120);
        }
        pi += 1;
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

    // HD 3D Twilight Lantern wallpaper for AbantoPlasma3D default theme; GPU gradient for other themes
    if st.personalize.theme_id == ThemeId::BreezeDark {
        draw_twilight_wallpaper_3d(
            fb,
            st.personalize.theme.wallpaper_top,
            st.personalize.theme.wallpaper_mid,
            st.personalize.theme.wallpaper_bot,
            st.plasma_spec.wallpaper_vignette,
        );
    } else {
        let half_h = (fb.height as i32) / 2;
        emit_gpu(
            fb,
            GuiGpuCommand {
                op: GuiGpuOp::GradientRect,
                alpha: 255,
                radius: 0,
                shader_slot: 3,
                rect: Rect::new(0, 0, fb.width as i32, half_h.max(1)),
                color0: st.personalize.theme.wallpaper_top,
                color1: st.personalize.theme.wallpaper_mid,
                border: 0,
                z_depth: 0,
            },
        );
        emit_gpu(
            fb,
            GuiGpuCommand {
                op: GuiGpuOp::GradientRect,
                alpha: 255,
                radius: 0,
                shader_slot: 3,
                rect: Rect::new(0, half_h, fb.width as i32, (fb.height as i32 - half_h).max(1)),
                color0: st.personalize.theme.wallpaper_mid,
                color1: st.personalize.theme.wallpaper_bot,
                border: 0,
                z_depth: 0,
            },
        );
        flush_gpu_ring(fb);
    }

    // Subtle spatial dot matrix for non-Breeze themes
    if st.personalize.theme_id != ThemeId::BreezeDark {
        let mut gy = 48u32;
        while gy < fb.height {
            let mut gx = 24u32;
            while gx < fb.width {
                put_pixel(fb, gx as i32, gy as i32, 0xFF1E_293B);
                gx += 32;
            }
            gy += 32;
        }
    }

    if st.wm.overview_open {
        draw_3d_overview(fb, st);
    } else {
        draw_desktop_icons(fb, st);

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
    } else if st.personalize.shell.has_breeze_panel() {
        draw_breeze_panel(fb, st);
    }

    draw_breeze_launcher(fb, st);
    draw_command_palette(fb, st);
    draw_setup_wizard(fb, st);
    draw_context_menu(fb, st);

    save_cursor_under(fb, st.cursor_x, st.cursor_y, &mut st.cursor_saved);
    st.cursor_saved_valid = 1;
    st.last_drawn_cx = st.cursor_x;
    st.last_drawn_cy = st.cursor_y;
    draw_cursor(fb, st.cursor_x, st.cursor_y);
    st.wm.damage.clear();
}
