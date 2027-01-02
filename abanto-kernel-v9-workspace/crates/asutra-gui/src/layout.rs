#![deny(unsafe_op_in_unsafe_fn)]

//! Responsive Geometric Layout Primitives & Switchable Desktop Shell Paradigms
//! (`macOS Dock`, `Windows 11 Bar`, `Hyprland Tile`) ported from v8.0 `layout/mod.rs`
//! and `shell_modes.rs`. Zero heap, pure integer coordinates.

pub const TOPBAR_H: i32 = 30;
pub const DOCK_H: i32 = 52;
pub const WIN11_TASKBAR_H: i32 = 34;
pub const BREEZE_PANEL_H: i32 = 44;
pub const TITLE_H: i32 = 30;
pub const MIN_WIN_W: i32 = 260;
pub const MIN_WIN_H: i32 = 160;
pub const MAX_DOCK_ITEMS: usize = 10;
pub const WIN11_PINNED_COUNT: usize = 8;
pub const CORNER_RADIUS_DEFAULT: u8 = 6;
pub const WORKSPACE_COUNT: usize = 4;

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum FormFactor {
    Mobile = 0,
    Laptop = 1,
    Desktop = 2,
    Tv4k = 3,
}

impl FormFactor {
    #[inline]
    pub const fn from_width(screen_w: i32) -> Self {
        if screen_w < 600 {
            FormFactor::Mobile
        } else if screen_w <= 1440 {
            FormFactor::Laptop
        } else if screen_w <= 2560 {
            FormFactor::Desktop
        } else {
            FormFactor::Tv4k
        }
    }

    #[inline]
    pub const fn from_viewport(screen_w: i32, screen_h: i32) -> Self {
        if screen_w < 600 || screen_w < screen_h {
            FormFactor::Mobile
        } else {
            Self::from_width(screen_w)
        }
    }

    #[inline]
    pub const fn ui_scale(self) -> i32 {
        match self {
            FormFactor::Mobile => 1,
            FormFactor::Laptop => 1,
            FormFactor::Desktop => 1,
            FormFactor::Tv4k => 2,
        }
    }

    #[inline]
    pub const fn topbar_h(self) -> i32 {
        match self {
            FormFactor::Mobile => 36,
            FormFactor::Laptop => TOPBAR_H,
            FormFactor::Desktop => TOPBAR_H + 2,
            FormFactor::Tv4k => TOPBAR_H + 18,
        }
    }

    #[inline]
    pub const fn bottom_bar_h(self, paradigm: ShellParadigm) -> i32 {
        let base = paradigm.bottom_inset();
        if base == 0 {
            return 0;
        }
        match self {
            FormFactor::Mobile => base + 8,
            FormFactor::Laptop => base,
            FormFactor::Desktop => base + 4,
            FormFactor::Tv4k => base + 20,
        }
    }

    #[inline]
    pub const fn pad(self) -> i32 {
        match self {
            FormFactor::Mobile => 6,
            FormFactor::Laptop => 10,
            FormFactor::Desktop => 14,
            FormFactor::Tv4k => 24,
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(C)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const ZERO: Self = Self { x: 0, y: 0, w: 0, h: 0 };

    #[inline]
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    #[inline]
    pub const fn right(&self) -> i32 {
        self.x.saturating_add(self.w)
    }

    #[inline]
    pub const fn bottom(&self) -> i32 {
        self.y.saturating_add(self.h)
    }

    #[inline]
    pub const fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x.saturating_add(self.w) && py >= self.y && py < self.y.saturating_add(self.h)
    }

    #[inline]
    pub fn intersects(&self, other: Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    #[inline]
    pub fn intersection(&self, other: Self) -> Self {
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        if x2 <= x1 || y2 <= y1 {
            Self::ZERO
        } else {
            Self { x: x1, y: y1, w: x2 - x1, h: y2 - y1 }
        }
    }

    #[inline]
    pub fn union(&self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return *self;
        }
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = self.right().max(other.right());
        let y2 = self.bottom().max(other.bottom());
        Self { x: x1, y: y1, w: x2 - x1, h: y2 - y1 }
    }

    #[inline]
    pub fn inset(&self, pad: i32) -> Self {
        let w = self.w.saturating_sub(pad.saturating_mul(2)).max(0);
        let h = self.h.saturating_sub(pad.saturating_mul(2)).max(0);
        Self { x: self.x.saturating_add(pad), y: self.y.saturating_add(pad), w, h }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub enum DockTarget {
    Overview,
    Telemetry,
    Explorer,
    Terminal,
    ApmCenter,
    Chrome,
    Firefox,
    RecycleBin,
    Palette,
    Personalize,
}

#[derive(Copy, Clone)]
pub struct DockItem {
    pub target: DockTarget,
    pub badge: &'static [u8],
    pub label: &'static [u8],
    pub fill: u32,
    pub accent: u32,
}

pub const DOCK_ITEMS: [DockItem; MAX_DOCK_ITEMS] = [
    DockItem { target: DockTarget::Overview, badge: b"3D", label: b"Overview", fill: 0xFF1E_40AF, accent: 0xFF38_BDF8 },
    DockItem { target: DockTarget::Telemetry, badge: b"AK9", label: b"Telem", fill: 0xFF0C_4A6E, accent: 0xFF0E_A5E9 },
    DockItem { target: DockTarget::Explorer, badge: b"FILE", label: b"Files", fill: 0xFF1D_4ED8, accent: 0xFF60_A5FA },
    DockItem { target: DockTarget::Terminal, badge: b">_", label: b"Term", fill: 0xFF0F_172A, accent: 0xFF10_B981 },
    DockItem { target: DockTarget::ApmCenter, badge: b"AEP", label: b"Apps", fill: 0xFF06_5F46, accent: 0xFF34_D399 },
    DockItem { target: DockTarget::Chrome, badge: b"CHR", label: b"Chrome", fill: 0xFF1D_4ED8, accent: 0xFFFA_CC15 },
    DockItem { target: DockTarget::Firefox, badge: b"FF", label: b"Firefox", fill: 0xFF9A_3412, accent: 0xFFFB_923C },
    DockItem { target: DockTarget::RecycleBin, badge: b"BIN", label: b"Trash", fill: 0xFF4C_1D95, accent: 0xFFA7_8BFA },
    DockItem { target: DockTarget::Palette, badge: b"CMD", label: b"Ctrl+K", fill: 0xFF1E_293B, accent: 0xFF93_C5FD },
    DockItem { target: DockTarget::Personalize, badge: b"XML", label: b"Themes", fill: 0xFF0F_766E, accent: 0xFF2D_D4BF },
];

pub const WIN11_PINNED_ITEMS: [DockItem; WIN11_PINNED_COUNT] = [
    DockItem { target: DockTarget::Telemetry, badge: b"AK9", label: b"Telem", fill: 0xFF0C_4A6E, accent: 0xFF0E_A5E9 },
    DockItem { target: DockTarget::Terminal, badge: b">_", label: b"Term", fill: 0xFF0F_172A, accent: 0xFF10_B981 },
    DockItem { target: DockTarget::Firefox, badge: b"FF", label: b"Firefox", fill: 0xFF9A_3412, accent: 0xFFFB_923C },
    DockItem { target: DockTarget::Explorer, badge: b"FILE", label: b"Files", fill: 0xFF1D_4ED8, accent: 0xFF60_A5FA },
    DockItem { target: DockTarget::ApmCenter, badge: b"AEP", label: b"AEP8", fill: 0xFF06_5F46, accent: 0xFF34_D399 },
    DockItem { target: DockTarget::RecycleBin, badge: b"BIN", label: b"Trash", fill: 0xFF4C_1D95, accent: 0xFFA7_8BFA },
    DockItem { target: DockTarget::Personalize, badge: b"XML", label: b"Theme", fill: 0xFF0F_766E, accent: 0xFF2D_D4BF },
    DockItem { target: DockTarget::Overview, badge: b"3D", label: b"3D", fill: 0xFF1E_40AF, accent: 0xFF38_BDF8 },
];

/// Active desktop shell paradigm (switchable live without closing `.aep` windows).
#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum ShellParadigm {
    MacOsDock = 0,
    Windows11Bar = 1,
    HyprlandTile = 2,
    BreezePlasma = 3,
}

impl ShellParadigm {
    #[inline]
    pub fn name_bytes(self) -> &'static [u8] {
        match self {
            ShellParadigm::MacOsDock => b"MACOS",
            ShellParadigm::Windows11Bar => b"WIN11",
            ShellParadigm::HyprlandTile => b"HYPRLAND",
            ShellParadigm::BreezePlasma => b"PLASMA",
        }
    }

    #[inline]
    pub fn from_action(act: &[u8]) -> Option<Self> {
        if act == b"shell:macos" {
            Some(ShellParadigm::MacOsDock)
        } else if act == b"shell:win11" {
            Some(ShellParadigm::Windows11Bar)
        } else if act == b"shell:hyprland" {
            Some(ShellParadigm::HyprlandTile)
        } else if act == b"shell:breeze" {
            Some(ShellParadigm::BreezePlasma)
        } else {
            None
        }
    }

    #[inline]
    pub fn cycle(self) -> Self {
        match self {
            ShellParadigm::BreezePlasma => ShellParadigm::MacOsDock,
            ShellParadigm::MacOsDock => ShellParadigm::Windows11Bar,
            ShellParadigm::Windows11Bar => ShellParadigm::HyprlandTile,
            ShellParadigm::HyprlandTile => ShellParadigm::BreezePlasma,
        }
    }

    #[inline]
    pub fn has_topbar(self) -> bool {
        matches!(self, ShellParadigm::MacOsDock | ShellParadigm::HyprlandTile)
    }

    #[inline]
    pub fn has_macos_dock(self) -> bool {
        matches!(self, ShellParadigm::MacOsDock)
    }

    #[inline]
    pub fn has_win11_bar(self) -> bool {
        matches!(self, ShellParadigm::Windows11Bar)
    }

    #[inline]
    pub fn has_breeze_panel(self) -> bool {
        matches!(self, ShellParadigm::BreezePlasma)
    }

    #[inline]
    pub fn top_inset(self) -> i32 {
        if self.has_topbar() { TOPBAR_H } else { 0 }
    }

    #[inline]
    pub const fn bottom_inset(self) -> i32 {
        match self {
            ShellParadigm::MacOsDock => DOCK_H,
            ShellParadigm::Windows11Bar => WIN11_TASKBAR_H,
            ShellParadigm::HyprlandTile => 0,
            ShellParadigm::BreezePlasma => BREEZE_PANEL_H,
        }
    }
}

#[inline]
pub fn dock_container_rect(screen_w: i32, screen_h: i32) -> Rect {
    let slot_step = 50i32;
    let pad = 16i32;
    let dock_w = ((MAX_DOCK_ITEMS as i32) * slot_step + pad).min((screen_w - 16).max(200));
    Rect {
        x: ((screen_w - dock_w) / 2).max(8),
        y: screen_h - DOCK_H + 4,
        w: dock_w,
        h: DOCK_H - 8,
    }
}

#[inline]
pub fn dock_item_rect(screen_w: i32, screen_h: i32, idx: usize) -> Rect {
    let cont = dock_container_rect(screen_w, screen_h);
    let inner_w = (cont.w - 12).max(100);
    let step = (inner_w / (MAX_DOCK_ITEMS as i32)).max(20);
    let icon_w = (step - 4).clamp(18, 44);
    let x_pad = (cont.w - step * (MAX_DOCK_ITEMS as i32)) / 2;
    Rect {
        x: cont.x + x_pad + (idx as i32) * step + (step - icon_w) / 2,
        y: cont.y + 6,
        w: icon_w,
        h: 32,
    }
}

#[inline]
const fn topbar_left_end(screen_w: i32) -> i32 {
    if screen_w >= 560 {
        422
    } else if screen_w >= 480 {
        348
    } else if screen_w >= 400 {
        268
    } else {
        188
    }
}

#[inline]
pub fn topbar_overview_rect() -> Rect {
    Rect { x: 8, y: 4, w: 66, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_workspace_rect(ws: usize) -> Rect {
    Rect { x: 80 + (ws as i32) * 26, y: 4, w: 22, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_layout_rect() -> Rect {
    Rect { x: 192, y: 4, w: 72, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_shell_rect() -> Rect {
    Rect { x: 270, y: 4, w: 74, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_palette_rect() -> Rect {
    Rect { x: 350, y: 4, w: 68, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_sleep_rect(screen_w: i32) -> Rect {
    let x = screen_w - 206;
    if x < topbar_left_end(screen_w) {
        return Rect::ZERO;
    }
    Rect { x, y: 4, w: 40, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_restart_rect(screen_w: i32) -> Rect {
    let x = screen_w - 162;
    if x < topbar_left_end(screen_w) {
        return Rect::ZERO;
    }
    Rect { x, y: 4, w: 40, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_poweroff_rect(screen_w: i32) -> Rect {
    let x = screen_w - 118;
    if x < topbar_left_end(screen_w) {
        return Rect::ZERO;
    }
    Rect { x, y: 4, w: 40, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_theme_rect(screen_w: i32) -> Rect {
    let x = screen_w - 282;
    if x < topbar_left_end(screen_w) {
        return Rect::ZERO;
    }
    Rect { x, y: 4, w: 72, h: TOPBAR_H - 8 }
}

#[inline]
pub fn topbar_trash_rect(screen_w: i32) -> Rect {
    let x = screen_w - 74;
    if x < topbar_left_end(screen_w) {
        return Rect::ZERO;
    }
    Rect { x, y: 4, w: 66, h: TOPBAR_H - 8 }
}

#[inline]
pub fn win11_taskbar_rect(screen_w: i32, screen_h: i32) -> Rect {
    Rect { x: 0, y: screen_h - WIN11_TASKBAR_H, w: screen_w, h: WIN11_TASKBAR_H }
}

#[inline]
pub fn win11_pinned_rect(screen_w: i32, screen_h: i32, idx: usize) -> Rect {
    let ws_base = (screen_w - 108).max(76);
    let avail = (ws_base - 80).max(0);
    let max_fit = (avail / 28).min(WIN11_PINNED_COUNT as i32).max(0) as usize;
    if idx >= max_fit || max_fit == 0 {
        return Rect::ZERO;
    }
    let step = (avail / max_fit as i32).min(44);
    let icon_w = (step - 4).clamp(20, 40);
    let total_w = (max_fit as i32) * step;
    let start_x = 76 + (avail - total_w) / 2;
    Rect { x: start_x + (idx as i32) * step, y: screen_h - WIN11_TASKBAR_H + 5, w: icon_w, h: 24 }
}

#[inline]
pub fn win11_shell_switch_rect(screen_h: i32) -> Rect {
    Rect { x: 8, y: screen_h - WIN11_TASKBAR_H + 5, w: 64, h: 24 }
}

#[inline]
pub fn win11_ws_rect(screen_w: i32, screen_h: i32, ws: usize) -> Rect {
    let base = (screen_w - 108).max(76);
    Rect { x: base + (ws as i32) * 26, y: screen_h - WIN11_TASKBAR_H + 5, w: 22, h: 24 }
}

#[inline]
pub fn breeze_panel_rect(screen_w: i32, screen_h: i32, panel_h: i32) -> Rect {
    let h = if panel_h > 0 { panel_h } else { BREEZE_PANEL_H };
    Rect { x: 0, y: screen_h - h, w: screen_w, h }
}

#[inline]
pub fn breeze_launcher_btn_rect(screen_h: i32, panel_h: i32) -> Rect {
    let h = if panel_h > 0 { panel_h } else { BREEZE_PANEL_H };
    Rect { x: 6, y: screen_h - h + 4, w: 42, h: h - 8 }
}

#[inline]
pub fn breeze_task_rect(screen_w: i32, screen_h: i32, panel_h: i32, idx: usize, count: usize) -> Rect {
    let h = if panel_h > 0 { panel_h } else { BREEZE_PANEL_H };
    let start_x = 54;
    let clk_x = (screen_w - 76).max(120);
    let tray_base = clk_x - 98;
    let ws_x = if tray_base >= 84 { tray_base - 34 } else { clk_x };
    let right_limit = if ws_x >= 56 { ws_x - 6 } else { clk_x - 4 };
    let avail = right_limit - start_x;
    if avail < 40 {
        return Rect::ZERO;
    }
    let max_fit = (avail / 38).clamp(1, count.max(1) as i32) as usize;
    if idx >= max_fit {
        return Rect::ZERO;
    }
    let step = (avail / max_fit as i32).clamp(36, 118);
    let w = (step - 4).max(32);
    Rect { x: start_x + (idx as i32) * step, y: screen_h - h + 4, w, h: h - 8 }
}

#[inline]
pub fn breeze_ws_rect(screen_w: i32, screen_h: i32, panel_h: i32) -> Rect {
    let h = if panel_h > 0 { panel_h } else { BREEZE_PANEL_H };
    let clk_x = (screen_w - 76).max(120);
    let tray_base = clk_x - 98;
    if tray_base < 84 {
        return Rect::ZERO;
    }
    Rect { x: tray_base - 34, y: screen_h - h + 8, w: 30, h: h - 16 }
}

#[inline]
pub fn breeze_tray_rect(screen_w: i32, screen_h: i32, panel_h: i32, idx: usize) -> Rect {
    let h = if panel_h > 0 { panel_h } else { BREEZE_PANEL_H };
    let clk_x = (screen_w - 76).max(120);
    let base = clk_x - 98;
    if base < 84 {
        return Rect::ZERO;
    }
    Rect { x: base + (idx as i32) * 24, y: screen_h - h + 8, w: 22, h: h - 16 }
}

#[inline]
pub fn breeze_clock_rect(screen_w: i32, screen_h: i32, panel_h: i32) -> Rect {
    let h = if panel_h > 0 { panel_h } else { BREEZE_PANEL_H };
    Rect { x: (screen_w - 76).max(120), y: screen_h - h + 4, w: 72, h: h - 8 }
}

#[inline]
pub fn usable_desktop_rect(screen_w: i32, screen_h: i32, paradigm: ShellParadigm) -> Rect {
    let ff = FormFactor::from_viewport(screen_w, screen_h);
    let top = if paradigm.has_topbar() { ff.topbar_h() } else { 0 };
    let bot = ff.bottom_bar_h(paradigm);
    Rect {
        x: 0,
        y: top,
        w: screen_w.max(320),
        h: screen_h.saturating_sub(top + bot).max(160),
    }
}
