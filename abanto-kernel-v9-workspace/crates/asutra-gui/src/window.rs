#![deny(unsafe_op_in_unsafe_fn)]

//! Window Manager, 4 Virtual Workspaces, Auto-Tiling/Aero Snap, Damage Tracker,
//! Z-Order Occlusion Culling, Frame Animations, and `Ctrl+K` Command Palette ported
//! from v8.0 `window/mod.rs`, `occlusion.rs`, `animation/mod.rs`, and `command_palette.rs`.
//! Zero heap, pure integer & Q16.16 fixed-point math.

use crate::core_util::{find_bytes, Q16_ONE};
use crate::layout::{usable_desktop_rect, Rect, ShellParadigm, TITLE_H, WORKSPACE_COUNT};

pub const MAX_WINDOWS: usize = 32;
pub const MAX_GUI_DAMAGE: usize = 32;
pub const MAX_TITLE_LEN: usize = 48;

pub const PALETTE_W: i32 = 380;
pub const PALETTE_H: i32 = 216;
pub const PALETTE_MAX_QUERY: usize = 24;
pub const PALETTE_VISIBLE_ROWS: usize = 6;
pub const PALETTE_ROW_H: i32 = 22;
pub const COMMAND_COUNT: usize = 19;

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum WindowKind {
    Telemetry = 0,
    Terminal = 1,
    Firefox = 2,
    Explorer = 3,
    ApmCenter = 4,
    Chrome = 5,
    Personalize = 6,
    RecycleBin = 7,
    ExternalAep = 8,
}

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum SnapMode {
    None = 0,
    Left = 1,
    Right = 2,
    Top = 3,
}

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum ResizeEdge {
    None = 0,
    Right = 1,
    Bottom = 2,
    Corner = 3,
}

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum LayoutMode {
    AutoTile = 0,
    Floating = 1,
}

#[derive(Copy, Clone)]
pub struct Window {
    pub id: u16,
    pub active: bool,
    pub visible: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub workspace: u8,
    pub kind: WindowKind,
    pub snap: SnapMode,
    pub rect: Rect,
    pub restore_rect: Rect,
    pub depth_z: i32,
    pub tilt_q16: i32,
    pub accent_argb: u32,
    pub aep_slot: i8,
    pub anim_ticks: u16,
    pub title: [u8; MAX_TITLE_LEN],
    pub title_len: u8,
}

impl Window {
    pub const EMPTY: Self = Self {
        id: 0,
        active: false,
        visible: false,
        minimized: false,
        maximized: false,
        workspace: 0,
        kind: WindowKind::Telemetry,
        snap: SnapMode::None,
        rect: Rect::ZERO,
        restore_rect: Rect::ZERO,
        depth_z: 0,
        tilt_q16: 0,
        accent_argb: 0xFF0E_A5E9,
        aep_slot: -1,
        anim_ticks: 0,
        title: [0u8; MAX_TITLE_LEN],
        title_len: 0,
    };

    pub fn set_title(&mut self, s: &[u8]) {
        let n = s.len().min(MAX_TITLE_LEN);
        self.title[..n].copy_from_slice(&s[..n]);
        self.title_len = n as u8;
    }

    #[inline]
    pub fn title_bytes(&self) -> &[u8] {
        &self.title[..(self.title_len as usize).min(MAX_TITLE_LEN)]
    }

    #[inline]
    pub fn title_bar_rect(&self) -> Rect {
        Rect { x: self.rect.x, y: self.rect.y, w: self.rect.w, h: TITLE_H }
    }

    #[inline]
    pub fn close_btn_rect(&self) -> Rect {
        Rect { x: self.rect.right() - 22, y: self.rect.y + (TITLE_H - 14) / 2, w: 14, h: 14 }
    }

    #[inline]
    pub fn max_btn_rect(&self) -> Rect {
        Rect { x: self.rect.right() - 40, y: self.rect.y + (TITLE_H - 14) / 2, w: 14, h: 14 }
    }

    #[inline]
    pub fn min_btn_rect(&self) -> Rect {
        Rect { x: self.rect.right() - 58, y: self.rect.y + (TITLE_H - 14) / 2, w: 14, h: 14 }
    }
}

/// Zero-heap dirty-region damage tracker ported from v8.0 `GuiDamageTracker`.
pub struct GuiDamageTracker {
    rects: [Rect; MAX_GUI_DAMAGE],
    count: usize,
    full_dirty: bool,
}

impl GuiDamageTracker {
    pub const fn new() -> Self {
        Self { rects: [Rect::ZERO; MAX_GUI_DAMAGE], count: 0, full_dirty: true }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.count = 0;
        self.full_dirty = false;
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.full_dirty || self.count > 0
    }

    #[inline]
    pub fn is_full_dirty(&self) -> bool {
        self.full_dirty
    }

    #[inline]
    pub fn mark_full(&mut self) {
        self.full_dirty = true;
    }

    pub fn mark_dirty(&mut self, rect: Rect) {
        if rect.is_empty() || self.full_dirty {
            return;
        }
        let mut i = 0usize;
        while i < self.count {
            if self.rects[i].intersects(rect) {
                self.rects[i] = self.rects[i].union(rect);
                return;
            }
            i += 1;
        }
        if self.count < MAX_GUI_DAMAGE {
            self.rects[self.count] = rect;
            self.count += 1;
        } else {
            self.full_dirty = true;
        }
    }

    #[inline]
    pub fn mark_pair_dirty(&mut self, old_rect: Rect, new_rect: Rect) {
        self.mark_dirty(old_rect);
        self.mark_dirty(new_rect);
    }

    pub fn snapshot_into(&self, out: &mut [Rect; MAX_GUI_DAMAGE]) -> (usize, bool) {
        let mut i = 0usize;
        while i < self.count {
            out[i] = self.rects[i];
            i += 1;
        }
        (self.count, self.full_dirty)
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub enum CommandAction {
    LaunchTelemetry,
    LaunchTerminal,
    LaunchFirefox,
    LaunchExplorer,
    LaunchSettings,
    LaunchRecycleBin,
    ToggleOverview,
    ToggleLayout,
    ThemeCosmic,
    ThemeLight,
    ThemeNeon,
    ThemeEmerald,
    ThemeBreezeDark,
    ShellMacOs,
    ShellHyprland,
    ShellBreezePlasma,
    PowerSleep,
    PowerRestart,
    PowerOff,
}

#[derive(Copy, Clone)]
pub struct PaletteItem {
    pub action: CommandAction,
    pub label: &'static [u8],
    pub category: &'static [u8],
    pub keywords: &'static [u8],
    pub accent: u32,
}

pub const PALETTE_ITEMS: [PaletteItem; COMMAND_COUNT] = [
    PaletteItem { action: CommandAction::LaunchTelemetry, label: b"AK v9.0 Telemetry", category: b"APP", keywords: b"telemetry kernel hardware ahwp9", accent: 0xFF3D_AEE9 },
    PaletteItem { action: CommandAction::LaunchTerminal, label: b"terminal.aep", category: b"APP", keywords: b"terminal term shell cli console", accent: 0xFF10_B981 },
    PaletteItem { action: CommandAction::LaunchFirefox, label: b"firefox.aep", category: b"APP", keywords: b"firefox ff browser web aep8", accent: 0xFFFB_923C },
    PaletteItem { action: CommandAction::LaunchExplorer, label: b"filemanager.aep", category: b"APP", keywords: b"filemanager explorer files afs24 abanto", accent: 0xFF3D_AEE9 },
    PaletteItem { action: CommandAction::LaunchSettings, label: b"XML Personalize", category: b"APP", keywords: b"settings personalize xml theme", accent: 0xFF2D_D4BF },
    PaletteItem { action: CommandAction::LaunchRecycleBin, label: b"Recycle Bin (30d)", category: b"APP", keywords: b"trash recycle bin 30 day delete", accent: 0xFFA7_8BFA },
    PaletteItem { action: CommandAction::ToggleOverview, label: b"3D Overview", category: b"WM", keywords: b"3d overview workspaces activities", accent: 0xFF3D_AEE9 },
    PaletteItem { action: CommandAction::ToggleLayout, label: b"Toggle Auto-Tile", category: b"WM", keywords: b"tile autotile floating snap", accent: 0xFF34_D399 },
    PaletteItem { action: CommandAction::ThemeBreezeDark, label: b"Theme: Breeze Dark", category: b"XML", keywords: b"theme breeze dark kde plasma", accent: 0xFF3D_AEE9 },
    PaletteItem { action: CommandAction::ThemeCosmic, label: b"Theme: Cosmic", category: b"XML", keywords: b"theme cosmic blue dark glass", accent: 0xFF38_BDF8 },
    PaletteItem { action: CommandAction::ThemeLight, label: b"Theme: Light", category: b"XML", keywords: b"theme light bright daylight", accent: 0xFF93_C5FD },
    PaletteItem { action: CommandAction::ThemeNeon, label: b"Theme: Neon", category: b"XML", keywords: b"theme neon cyber purple pink", accent: 0xFFF4_72B6 },
    PaletteItem { action: CommandAction::ThemeEmerald, label: b"Theme: Emerald", category: b"XML", keywords: b"theme emerald green teal", accent: 0xFF34_D399 },
    PaletteItem { action: CommandAction::ShellBreezePlasma, label: b"Shell: Breeze Plasma", category: b"SHELL", keywords: b"shell breeze plasma panel launcher", accent: 0xFF3D_AEE9 },
    PaletteItem { action: CommandAction::ShellMacOs, label: b"Shell: macOS Dock", category: b"SHELL", keywords: b"shell macos dock topbar", accent: 0xFF7D_D3FC },
    PaletteItem { action: CommandAction::ShellHyprland, label: b"Shell: Hyprland", category: b"SHELL", keywords: b"shell hyprland tile tiling", accent: 0xFF34_D399 },
    PaletteItem { action: CommandAction::PowerSleep, label: b"Power: Sleep (S3/PSCI)", category: b"PWR", keywords: b"power sleep suspend s3 psci", accent: 0xFF3D_AEE9 },
    PaletteItem { action: CommandAction::PowerRestart, label: b"Power: Restart System", category: b"PWR", keywords: b"power restart reboot reset acpi psci", accent: 0xFFF5_9E0B },
    PaletteItem { action: CommandAction::PowerOff, label: b"Power: Shut Down", category: b"PWR", keywords: b"power off shutdown halt s5 acpi psci", accent: 0xFFEF_4444 },
];

#[derive(Copy, Clone)]
pub struct CommandPaletteState {
    pub open: bool,
    pub query: [u8; PALETTE_MAX_QUERY],
    pub query_len: u8,
    pub selected: usize,
    pub scroll: usize,
}

impl CommandPaletteState {
    pub const fn new() -> Self {
        Self { open: false, query: [0u8; PALETTE_MAX_QUERY], query_len: 0, selected: 0, scroll: 0 }
    }

    #[inline]
    pub fn query_bytes(&self) -> &[u8] {
        &self.query[..(self.query_len as usize).min(PALETTE_MAX_QUERY)]
    }

    pub fn push_char(&mut self, ch: u8) {
        let len = self.query_len as usize;
        if len < PALETTE_MAX_QUERY && (0x20..=0x7E).contains(&ch) {
            self.query[len] = ch;
            self.query_len = (len + 1) as u8;
            self.selected = 0;
            self.scroll = 0;
        }
    }

    pub fn pop_char(&mut self) {
        if self.query_len > 0 {
            self.query_len -= 1;
            self.selected = 0;
            self.scroll = 0;
        }
    }

    pub fn clear(&mut self) {
        self.query_len = 0;
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn matches(&self, out: &mut [usize; COMMAND_COUNT]) -> usize {
        let q = self.query_bytes();
        let mut n = 0usize;
        let mut i = 0usize;
        while i < COMMAND_COUNT {
            let it = &PALETTE_ITEMS[i];
            if q.is_empty()
                || find_bytes(it.label, q).is_some()
                || find_bytes(it.category, q).is_some()
                || find_bytes(it.keywords, q).is_some()
            {
                out[n] = i;
                n += 1;
            }
            i += 1;
        }
        n
    }

    #[inline]
    pub fn overlay_rect(screen_w: i32, screen_h: i32) -> Rect {
        let w = PALETTE_W.min((screen_w - 32).max(260));
        let h = PALETTE_H.min((screen_h - 48).max(160));
        Rect { x: (screen_w - w) / 2, y: (screen_h - h) / 3, w, h }
    }
}

pub struct WindowManager {
    pub windows: [Window; MAX_WINDOWS],
    pub z_order: [usize; MAX_WINDOWS],
    pub z_count: usize,
    pub next_win_id: u16,
    pub active_workspace: u8,
    pub focused_slot: Option<usize>,
    pub layout_mode: LayoutMode,
    pub overview_open: bool,
    pub overview_angle_deg: i32,
    pub snap_preview: SnapMode,
    pub dragging_win: Option<usize>,
    pub drag_off_x: i32,
    pub drag_off_y: i32,
    pub resizing_win: Option<usize>,
    pub resize_edge: ResizeEdge,
    pub screen_w: i32,
    pub screen_h: i32,
    pub damage: GuiDamageTracker,
    pub palette: CommandPaletteState,
}

impl WindowManager {
    pub const fn new() -> Self {
        Self {
            windows: [Window::EMPTY; MAX_WINDOWS],
            z_order: [0usize; MAX_WINDOWS],
            z_count: 0,
            next_win_id: 1,
            active_workspace: 0,
            focused_slot: None,
            layout_mode: LayoutMode::Floating,
            overview_open: false,
            overview_angle_deg: 0,
            snap_preview: SnapMode::None,
            dragging_win: None,
            drag_off_x: 0,
            drag_off_y: 0,
            resizing_win: None,
            resize_edge: ResizeEdge::None,
            screen_w: 1024,
            screen_h: 768,
            damage: GuiDamageTracker::new(),
            palette: CommandPaletteState::new(),
        }
    }

    pub fn init_default_layout(&mut self, screen_w: i32, screen_h: i32, paradigm: ShellParadigm) {
        self.screen_w = screen_w.max(320);
        self.screen_h = screen_h.max(200);
        self.windows = [Window::EMPTY; MAX_WINDOWS];
        self.z_count = 0;
        self.next_win_id = 1;
        self.active_workspace = 0;
        self.overview_open = false;

        let desk = usable_desktop_rect(self.screen_w, self.screen_h, paradigm);
        let pad = if desk.w >= 900 { 16 } else { 8 };
        if desk.w < 760 {
            let win_w = (desk.w - pad * 2).max(200);
            let stack_h3 = ((desk.h - pad * 4) / 3).max(96);
            let stack_h2 = ((desk.h - pad * 3) / 2).max(110);
            self.spawn_window(
                WindowKind::Telemetry,
                0,
                Rect::new(desk.x + pad, desk.y + pad, win_w, stack_h3),
                b"AK v9.0 Hardware Telemetry",
                0xFF3D_AEE9,
                -1,
            );
            self.spawn_window(
                WindowKind::Terminal,
                0,
                Rect::new(desk.x + pad, desk.y + pad * 2 + stack_h3, win_w, stack_h3),
                b"terminal.aep  [Ring-3 Sandbox | PID 5]",
                0xFF10_B981,
                1,
            );
            self.spawn_window(
                WindowKind::Firefox,
                0,
                Rect::new(desk.x + pad, desk.y + pad * 3 + stack_h3 * 2, win_w, stack_h3),
                b"firefox.aep  [Ring-3 Sandbox | PID 4]",
                0xFF3D_AEE9,
                0,
            );
            self.spawn_window(
                WindowKind::Personalize,
                1,
                Rect::new(desk.x + pad, desk.y + pad, win_w, stack_h2),
                b"ASUTRA XML Personalize & Themes",
                0xFF14_B8A6,
                -1,
            );
            self.spawn_window(
                WindowKind::RecycleBin,
                1,
                Rect::new(desk.x + pad, desk.y + pad * 2 + stack_h2, win_w, stack_h2),
                b"Recycle Bin  [abanto://trash | 30d]",
                0xFFA7_8BFA,
                -1,
            );
            self.spawn_window(
                WindowKind::Explorer,
                2,
                Rect::new(desk.x + pad, desk.y + pad, win_w, stack_h2),
                b"filemanager.aep  [Ring-3 AFS24 | PID 6]",
                0xFF3B_82F6,
                2,
            );
            self.spawn_window(
                WindowKind::ApmCenter,
                2,
                Rect::new(desk.x + pad, desk.y + pad * 2 + stack_h2, win_w, stack_h2),
                b"AEP8 Surface Loader & Sandbox",
                0xFF10_B981,
                3,
            );
            self.damage.mark_full();
            return;
        }

        let icon_gutter = if paradigm == ShellParadigm::BreezePlasma { 184 } else { 0 };
        let avail_w = desk.w.saturating_sub(pad * 3 + icon_gutter).max(400);
        let left_w = ((avail_w * 42) / 100).max(200);
        let right_w = avail_w.saturating_sub(left_w).max(200);
        let total_h = desk.h.saturating_sub(pad * 2).max(220);
        let term_h = ((total_h * 52) / 100).max(110);
        let ff_h = total_h.saturating_sub(term_h + 10).max(100);
        let base_x = desk.x + icon_gutter;

        // Workspace 0: Telemetry + terminal.aep + firefox.aep (clear of top-left desktop icon grid)
        self.spawn_window(
            WindowKind::Telemetry,
            0,
            Rect::new(base_x + pad, desk.y + pad, left_w, total_h),
            b"AK v9.0 Hardware Telemetry",
            0xFF3D_AEE9,
            -1,
        );
        self.spawn_window(
            WindowKind::Terminal,
            0,
            Rect::new(base_x + pad * 2 + left_w, desk.y + pad, right_w, term_h),
            b"terminal.aep  [Ring-3 Sandbox | PID 5]",
            0xFF10_B981,
            1,
        );
        self.spawn_window(
            WindowKind::Firefox,
            0,
            Rect::new(base_x + pad * 2 + left_w, desk.y + pad + term_h + 10, right_w, ff_h),
            b"firefox.aep  [Ring-3 Sandbox | PID 4]",
            0xFF3D_AEE9,
            0,
        );

        // Workspace 1: XML Personalize + Recycle Bin (30-day)
        let ws_avail_w = desk.w.saturating_sub(pad * 3).max(400);
        let half_w = ws_avail_w / 2;
        self.spawn_window(
            WindowKind::Personalize,
            1,
            Rect::new(desk.x + pad, desk.y + pad, half_w, total_h.min(340)),
            b"ASUTRA XML Personalize & Themes",
            0xFF14_B8A6,
            -1,
        );
        self.spawn_window(
            WindowKind::RecycleBin,
            1,
            Rect::new(desk.x + pad * 2 + half_w, desk.y + pad, ws_avail_w - half_w, total_h.min(340)),
            b"Recycle Bin  [abanto://trash | 30d]",
            0xFFA7_8BFA,
            -1,
        );

        // Workspace 2: AEP8 Sandboxed App Manager + Explorer
        self.spawn_window(
            WindowKind::Explorer,
            2,
            Rect::new(desk.x + pad, desk.y + pad, half_w, total_h.min(320)),
            b"filemanager.aep  [Ring-3 AFS24 | PID 6]",
            0xFF3B_82F6,
            2,
        );
        self.spawn_window(
            WindowKind::ApmCenter,
            2,
            Rect::new(desk.x + pad * 2 + half_w, desk.y + pad, ws_avail_w - half_w, total_h.min(320)),
            b"AEP8 Surface Loader & Sandbox",
            0xFF10_B981,
            3,
        );

        self.damage.mark_full();
    }

    pub fn spawn_window(
        &mut self,
        kind: WindowKind,
        workspace: u8,
        rect: Rect,
        title: &[u8],
        accent_argb: u32,
        aep_slot: i8,
    ) -> Option<usize> {
        let mut slot = 0usize;
        while slot < MAX_WINDOWS {
            if !self.windows[slot].active {
                let mut w = Window::EMPTY;
                w.id = self.next_win_id;
                self.next_win_id = self.next_win_id.wrapping_add(1).max(1);
                w.active = true;
                w.visible = true;
                w.workspace = workspace % (WORKSPACE_COUNT as u8);
                w.kind = kind;
                w.rect = rect;
                w.restore_rect = rect;
                w.depth_z = (self.z_count as i32 + 1) * 10;
                w.accent_argb = accent_argb;
                w.aep_slot = aep_slot;
                w.set_title(title);
                self.windows[slot] = w;
                if self.z_count < MAX_WINDOWS {
                    self.z_order[self.z_count] = slot;
                    self.z_count += 1;
                }
                if w.workspace == self.active_workspace {
                    self.focused_slot = Some(slot);
                }
                self.damage.mark_dirty(rect);
                return Some(slot);
            }
            slot += 1;
        }
        None
    }

    pub fn find_or_focus_kind(&mut self, kind: WindowKind, paradigm: ShellParadigm) -> Option<usize> {
        let mut i = 0usize;
        while i < self.z_count {
            let slot = self.z_order[i];
            if self.windows[slot].active && self.windows[slot].kind == kind {
                let ws = self.windows[slot].workspace;
                self.active_workspace = ws;
                self.windows[slot].minimized = false;
                self.windows[slot].visible = true;
                self.bring_to_front(slot);
                self.damage.mark_full();
                return Some(slot);
            }
            i += 1;
        }
        let desk = usable_desktop_rect(self.screen_w, self.screen_h, paradigm);
        let w = (desk.w - 16).clamp(180, 560);
        let h = (desk.h - 16).clamp(120, 360);
        let x = desk.x + ((desk.w - w) / 2).max(4);
        let y = desk.y + ((desk.h - h) / 2).max(4);
        let rect = Rect::new(x, y, w, h);
        let (title, accent, aep_slot) = match kind {
            WindowKind::Telemetry => (&b"AK v9.0 Hardware Telemetry"[..], 0xFF0E_A5E9, -1),
            WindowKind::Terminal => (&b"terminal.aep  [Ring-3 Sandbox | PID 5]"[..], 0xFF10_B981, 1),
            WindowKind::Firefox => (&b"firefox.aep  [Ring-3 Sandbox | PID 4]"[..], 0xFF8B_5CF6, 0),
            WindowKind::Explorer => (&b"filemanager.aep  [Ring-3 AFS24 | PID 6]"[..], 0xFF3B_82F6, 2),
            WindowKind::ApmCenter => (&b"AEP8 Surface Loader & Sandbox"[..], 0xFF10_B981, 3),
            WindowKind::Chrome => (&b"chrome.aep  [Sandboxed Surface]"[..], 0xFFFA_CC15, -1),
            WindowKind::Personalize => (&b"Settings  [settings.aep | Ring-3 | PID 8]"[..], 0xFF14_B8A6, 4),
            WindowKind::RecycleBin => (&b"Recycle Bin  [abanto://trash | 30d]"[..], 0xFFA7_8BFA, -1),
            WindowKind::ExternalAep => (&b"app.aep  [Sandboxed Surface]"[..], 0xFF38_BDF8, -1),
        };
        let spawned = self.spawn_window(kind, self.active_workspace, rect, title, accent, aep_slot);
        if self.layout_mode == LayoutMode::AutoTile {
            self.apply_auto_tile(paradigm);
        }
        self.damage.mark_full();
        spawned
    }

    pub fn bring_to_front(&mut self, slot: usize) {
        if slot >= MAX_WINDOWS || !self.windows[slot].active {
            return;
        }
        let mut pos = None;
        let mut i = 0usize;
        while i < self.z_count {
            if self.z_order[i] == slot {
                pos = Some(i);
                break;
            }
            i += 1;
        }
        if let Some(p) = pos {
            let mut j = p;
            while j + 1 < self.z_count {
                self.z_order[j] = self.z_order[j + 1];
                j += 1;
            }
            self.z_order[self.z_count - 1] = slot;
        }
        let mut k = 0usize;
        while k < self.z_count {
            let s = self.z_order[k];
            self.windows[s].depth_z = (k as i32 + 1) * 10;
            k += 1;
        }
        self.focused_slot = Some(slot);
        self.damage.mark_dirty(self.windows[slot].rect);
    }

    pub fn switch_workspace(&mut self, ws: usize, paradigm: ShellParadigm) {
        let next = (ws % WORKSPACE_COUNT) as u8;
        if next != self.active_workspace {
            self.active_workspace = next;
            self.dragging_win = None;
            self.resizing_win = None;
            self.snap_preview = SnapMode::None;
            self.focused_slot = None;
            let mut i = self.z_count;
            while i > 0 {
                i -= 1;
                let s = self.z_order[i];
                if self.windows[s].active && self.windows[s].workspace == next && !self.windows[s].minimized {
                    self.focused_slot = Some(s);
                    break;
                }
            }
            if self.layout_mode == LayoutMode::AutoTile {
                self.apply_auto_tile(paradigm);
            }
            self.damage.mark_full();
        }
    }

    pub fn move_window_to_workspace(&mut self, slot: usize, ws: usize) {
        if slot >= MAX_WINDOWS || !self.windows[slot].active {
            return;
        }
        self.windows[slot].workspace = (ws % WORKSPACE_COUNT) as u8;
        self.damage.mark_full();
    }

    pub fn window_count_in_workspace(&self, ws: usize) -> usize {
        let target = (ws % WORKSPACE_COUNT) as u8;
        let mut cnt = 0usize;
        let mut i = 0usize;
        while i < MAX_WINDOWS {
            if self.windows[i].active && self.windows[i].workspace == target {
                cnt += 1;
            }
            i += 1;
        }
        cnt
    }

    pub fn toggle_maximize(&mut self, slot: usize, paradigm: ShellParadigm) {
        if slot >= MAX_WINDOWS || !self.windows[slot].active {
            return;
        }
        let desk = usable_desktop_rect(self.screen_w, self.screen_h, paradigm);
        let old = self.windows[slot].rect;
        if self.windows[slot].maximized || self.windows[slot].snap != SnapMode::None {
            self.windows[slot].rect = self.windows[slot].restore_rect;
            self.windows[slot].maximized = false;
            self.windows[slot].snap = SnapMode::None;
        } else {
            self.windows[slot].restore_rect = old;
            self.windows[slot].rect = desk.inset(4);
            self.windows[slot].maximized = true;
            self.windows[slot].snap = SnapMode::Top;
        }
        self.damage.mark_pair_dirty(old, self.windows[slot].rect);
    }

    pub fn apply_snap(&mut self, slot: usize, mode: SnapMode, paradigm: ShellParadigm) {
        if slot >= MAX_WINDOWS || !self.windows[slot].active {
            return;
        }
        let desk = usable_desktop_rect(self.screen_w, self.screen_h, paradigm);
        let old = self.windows[slot].rect;
        if !self.windows[slot].maximized && self.windows[slot].snap == SnapMode::None {
            self.windows[slot].restore_rect = old;
        }
        let gap = 6;
        let half = (desk.w - gap * 3) / 2;
        match mode {
            SnapMode::Top => {
                self.windows[slot].rect = desk.inset(4);
                self.windows[slot].maximized = true;
                self.windows[slot].snap = SnapMode::Top;
            }
            SnapMode::Left => {
                self.windows[slot].rect = Rect::new(desk.x + gap, desk.y + gap, half, desk.h - gap * 2);
                self.windows[slot].maximized = false;
                self.windows[slot].snap = SnapMode::Left;
            }
            SnapMode::Right => {
                self.windows[slot].rect = Rect::new(desk.x + gap * 2 + half, desk.y + gap, desk.w - half - gap * 3, desk.h - gap * 2);
                self.windows[slot].maximized = false;
                self.windows[slot].snap = SnapMode::Right;
            }
            SnapMode::None => {
                self.windows[slot].rect = self.windows[slot].restore_rect;
                self.windows[slot].maximized = false;
                self.windows[slot].snap = SnapMode::None;
            }
        }
        self.damage.mark_pair_dirty(old, self.windows[slot].rect);
    }

    pub fn snap_preview_rect(&self, mode: SnapMode, paradigm: ShellParadigm) -> Rect {
        let desk = usable_desktop_rect(self.screen_w, self.screen_h, paradigm);
        let gap = 6;
        let half = (desk.w - gap * 3) / 2;
        match mode {
            SnapMode::Top => desk.inset(4),
            SnapMode::Left => Rect::new(desk.x + gap, desk.y + gap, half, desk.h - gap * 2),
            SnapMode::Right => Rect::new(desk.x + gap * 2 + half, desk.y + gap, desk.w - half - gap * 3, desk.h - gap * 2),
            SnapMode::None => Rect::ZERO,
        }
    }

    pub fn switch_to_floating(&mut self) {
        self.layout_mode = LayoutMode::Floating;
    }

    pub fn toggle_layout_mode(&mut self, paradigm: ShellParadigm) {
        if self.layout_mode == LayoutMode::AutoTile {
            self.layout_mode = LayoutMode::Floating;
        } else {
            self.layout_mode = LayoutMode::AutoTile;
            self.apply_auto_tile(paradigm);
        }
        self.damage.mark_full();
    }

    /// Master-Stack Auto-Tiling for the active workspace (ported from v8.0 `apply_auto_tile`).
    pub fn apply_auto_tile(&mut self, paradigm: ShellParadigm) {
        let desk = usable_desktop_rect(self.screen_w, self.screen_h, paradigm);
        let mut slots = [0usize; MAX_WINDOWS];
        let mut count = 0usize;
        let mut i = 0usize;
        while i < self.z_count {
            let s = self.z_order[i];
            let w = &self.windows[s];
            if w.active && w.visible && !w.minimized && w.workspace == self.active_workspace {
                slots[count] = s;
                count += 1;
            }
            i += 1;
        }
        if count == 0 {
            return;
        }
        let gap = 8;
        if count == 1 {
            let s = slots[0];
            self.windows[s].rect = desk.inset(gap);
            self.windows[s].snap = SnapMode::None;
            self.windows[s].maximized = false;
            self.damage.mark_full();
            return;
        }
        if desk.w < 600 {
            let full_w = (desk.w - gap * 2).max(160);
            let rows = count as i32;
            let row_h = ((desk.h - gap * (rows + 1)) / rows).max(80);
            let mut row = 0usize;
            while row < count {
                let s = slots[row];
                let ry = desk.y + gap + (row as i32) * (row_h + gap);
                let rh = if row == count - 1 {
                    (desk.bottom() - gap - ry).max(80)
                } else {
                    row_h
                };
                self.windows[s].rect = Rect::new(desk.x + gap, ry, full_w, rh);
                self.windows[s].snap = SnapMode::None;
                self.windows[s].maximized = false;
                row += 1;
            }
            self.damage.mark_full();
            return;
        }
        // Topmost tileable window takes the left Master pane
        let master = slots[count - 1];
        let master_w = (desk.w - gap * 3) / 2;
        let stack_w = desk.w - master_w - gap * 3;
        self.windows[master].rect = Rect::new(desk.x + gap, desk.y + gap, master_w, desk.h - gap * 2);
        self.windows[master].snap = SnapMode::None;
        self.windows[master].maximized = false;

        let stack_cnt = (count - 1) as i32;
        let avail_h = desk.h - gap * (stack_cnt + 1);
        let row_h = (avail_h / stack_cnt).max(80);
        let mut row = 0usize;
        while row < count - 1 {
            let s = slots[row];
            let ry = desk.y + gap + (row as i32) * (row_h + gap);
            let rh = if row == count - 2 {
                (desk.bottom() - gap - ry).max(60)
            } else {
                row_h
            };
            self.windows[s].rect = Rect::new(desk.x + gap * 2 + master_w, ry, stack_w, rh);
            self.windows[s].snap = SnapMode::None;
            self.windows[s].maximized = false;
            row += 1;
        }
        self.damage.mark_full();
    }

    pub fn hit_test_window(&self, px: i32, py: i32) -> Option<usize> {
        let mut i = self.z_count;
        while i > 0 {
            i -= 1;
            let s = self.z_order[i];
            let w = &self.windows[s];
            if w.active && w.visible && !w.minimized && w.workspace == self.active_workspace && w.rect.contains(px, py) {
                return Some(s);
            }
        }
        None
    }

    /// Zero-heap Z-order occlusion culling mask ported from v8.0 `occlusion.rs`.
    pub fn compute_occluded_mask(&self, glass_enabled: bool) -> [bool; MAX_WINDOWS] {
        let mut occluded = [false; MAX_WINDOWS];
        if glass_enabled || self.overview_open {
            return occluded;
        }
        let z_count = self.z_count.min(MAX_WINDOWS);
        let mut i = 0usize;
        while i < z_count {
            let back_slot = self.z_order[i];
            let back = &self.windows[back_slot];
            if !back.active || !back.visible || back.minimized || back.workspace != self.active_workspace {
                i += 1;
                continue;
            }
            let (bx1, by1, bx2, by2) = (back.rect.x, back.rect.y, back.rect.right(), back.rect.bottom());
            let mut j = i + 1;
            while j < z_count {
                let front_slot = self.z_order[j];
                let front = &self.windows[front_slot];
                if !front.active || !front.visible || front.minimized || front.workspace != self.active_workspace {
                    j += 1;
                    continue;
                }
                if front.rect.x <= bx1
                    && front.rect.y <= by1
                    && front.rect.right() >= bx2
                    && front.rect.bottom() >= by2
                {
                    occluded[back_slot] = true;
                    break;
                }
                j += 1;
            }
            i += 1;
        }
        occluded
    }

    /// Ticks fixed-point Q16.16 window animations (3D overview tilt and focus pulse).
    pub fn tick_animations(&mut self) -> bool {
        let mut dirty = false;
        if self.overview_open {
            self.overview_angle_deg = (self.overview_angle_deg + 2) % 360;
            dirty = true;
        }
        let mut i = 0usize;
        while i < self.z_count {
            let s = self.z_order[i];
            let w = &mut self.windows[s];
            if w.active && w.anim_ticks > 0 {
                w.anim_ticks -= 1;
                w.tilt_q16 = (w.anim_ticks as i32) * (Q16_ONE / 16);
                self.damage.mark_dirty(w.rect);
                dirty = true;
            }
            i += 1;
        }
        dirty
    }
}
