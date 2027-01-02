#![deny(unsafe_op_in_unsafe_fn)]

//! KDE Plasma Breeze Dark Desktop Icon Grid & Floating Application Launcher Menu
//! (`#![no_std]`, zero-heap, powered by `xml_ui` declarative XML specs).

use crate::core_util::find_bytes;
use crate::layout::Rect;
use crate::window::{LayoutMode, WindowKind};
use crate::xml_ui::{XmlDesktopSpec, XmlLauncherSpec};
use abanto_abi::PowerAction;

pub const LAUNCHER_MAX_QUERY: usize = 24;
pub const LAUNCHER_CAT_COUNT: usize = 11;
pub const LAUNCHER_APP_COUNT: usize = 14;
pub const LAUNCHER_PLACE_COUNT: usize = 6;
pub const LAUNCHER_COLS: usize = 4;

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum LauncherTab {
    Applications = 0,
    Places = 1,
}

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum LauncherCat {
    Favorites = 0,
    All = 1,
    Development = 2,
    Graphics = 3,
    Internet = 4,
    Multimedia = 5,
    Office = 6,
    Settings = 7,
    System = 8,
    Utilities = 9,
    Help = 10,
}

impl LauncherCat {
    pub fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Favorites,
            1 => Self::All,
            2 => Self::Development,
            3 => Self::Graphics,
            4 => Self::Internet,
            5 => Self::Multimedia,
            6 => Self::Office,
            7 => Self::Settings,
            8 => Self::System,
            9 => Self::Utilities,
            _ => Self::Help,
        }
    }

    pub fn mask(self) -> u16 {
        1u16 << (self as u8)
    }
}

pub const FALLBACK_CATS: [&[u8]; LAUNCHER_CAT_COUNT] = [
    b"Favorites",
    b"All Applications",
    b"Development",
    b"Graphics",
    b"Internet",
    b"Multimedia",
    b"Office",
    b"Settings",
    b"System",
    b"Utilities",
    b"Help",
];

#[derive(Copy, Clone, Eq, PartialEq)]
pub enum AppLaunchTarget {
    OpenWindow(WindowKind),
    ToggleOverview,
    ToggleAutoTile,
    CycleTheme,
    CycleShell,
    SwitchSystemDir(u8),
}

#[derive(Copy, Clone)]
pub struct LauncherAppItem {
    pub label: &'static [u8],
    pub badge: &'static [u8],
    pub keywords: &'static [u8],
    pub cat_mask: u16,
    pub accent: u32,
    pub bg: u32,
    pub target: AppLaunchTarget,
}

const CAT_FAV: u16 = 1 << 0;
const CAT_DEV: u16 = 1 << 2;
const CAT_GFX: u16 = 1 << 3;
const CAT_NET: u16 = 1 << 4;
const CAT_MEDIA: u16 = 1 << 5;
const CAT_OFF: u16 = 1 << 6;
const CAT_SET: u16 = 1 << 7;
const CAT_SYS: u16 = 1 << 8;
const CAT_UTIL: u16 = 1 << 9;
const CAT_HELP: u16 = 1 << 10;

pub const LAUNCHER_APPS: [LauncherAppItem; LAUNCHER_APP_COUNT] = [
    LauncherAppItem {
        label: b"File Manager",
        badge: b"DIR",
        keywords: b"filemanager files explorer afs24 home",
        cat_mask: CAT_FAV | CAT_SYS | CAT_UTIL,
        accent: 0xFF3D_AEE9,
        bg: 0xFF1D_4ED8,
        target: AppLaunchTarget::OpenWindow(WindowKind::Explorer),
    },
    LauncherAppItem {
        label: b"Terminal",
        badge: b">_",
        keywords: b"terminal konsole shell cli aep",
        cat_mask: CAT_FAV | CAT_DEV | CAT_SYS | CAT_UTIL,
        accent: 0xFF10_B981,
        bg: 0xFF1B_1E20,
        target: AppLaunchTarget::OpenWindow(WindowKind::Terminal),
    },
    LauncherAppItem {
        label: b"Firefox",
        badge: b"FF",
        keywords: b"firefox browser web internet aep",
        cat_mask: CAT_FAV | CAT_NET,
        accent: 0xFFFB_923C,
        bg: 0xFF9A_3412,
        target: AppLaunchTarget::OpenWindow(WindowKind::Firefox),
    },
    LauncherAppItem {
        label: b"AK9 Telemetry",
        badge: b"AK9",
        keywords: b"telemetry kernel hardware ahwp9 monitor",
        cat_mask: CAT_FAV | CAT_SYS | CAT_DEV,
        accent: 0xFF3D_AEE9,
        bg: 0xFF0C_4A6E,
        target: AppLaunchTarget::OpenWindow(WindowKind::Telemetry),
    },
    LauncherAppItem {
        label: b"Settings",
        badge: b"SET",
        keywords: b"settings personalize xml breeze theme",
        cat_mask: CAT_FAV | CAT_SET,
        accent: 0xFF2D_D4BF,
        bg: 0xFF0F_766E,
        target: AppLaunchTarget::OpenWindow(WindowKind::Personalize),
    },
    LauncherAppItem {
        label: b"AEP8 Loader",
        badge: b"AEP",
        keywords: b"aep8 sandbox app package runtime",
        cat_mask: CAT_DEV | CAT_SYS,
        accent: 0xFF34_D399,
        bg: 0xFF06_5F46,
        target: AppLaunchTarget::OpenWindow(WindowKind::ApmCenter),
    },
    LauncherAppItem {
        label: b"Recycle Bin",
        badge: b"BIN",
        keywords: b"trash recycle bin 30d purge",
        cat_mask: CAT_UTIL | CAT_SYS,
        accent: 0xFFA7_8BFA,
        bg: 0xFF4C_1D95,
        target: AppLaunchTarget::OpenWindow(WindowKind::RecycleBin),
    },
    LauncherAppItem {
        label: b"3D Overview",
        badge: b"3D",
        keywords: b"3d overview workspaces graphics compositor",
        cat_mask: CAT_GFX | CAT_UTIL,
        accent: 0xFF3D_AEE9,
        bg: 0xFF1E_40AF,
        target: AppLaunchTarget::ToggleOverview,
    },
    LauncherAppItem {
        label: b"Notes AFS",
        badge: b"TXT",
        keywords: b"notes txt editor office document",
        cat_mask: CAT_OFF | CAT_UTIL,
        accent: 0xFF3D_AEE9,
        bg: 0xFF23_2629,
        target: AppLaunchTarget::OpenWindow(WindowKind::Terminal),
    },
    LauncherAppItem {
        label: b"Chrome View",
        badge: b"CHR",
        keywords: b"chrome web browser net",
        cat_mask: CAT_NET | CAT_MEDIA,
        accent: 0xFFFA_CC15,
        bg: 0xFF1D_4ED8,
        target: AppLaunchTarget::OpenWindow(WindowKind::Chrome),
    },
    LauncherAppItem {
        label: b"Theme Cycle",
        badge: b"CLR",
        keywords: b"theme breeze cosmic light neon emerald",
        cat_mask: CAT_SET | CAT_GFX,
        accent: 0xFFF4_72B6,
        bg: 0xFF4C_1D95,
        target: AppLaunchTarget::CycleTheme,
    },
    LauncherAppItem {
        label: b"Auto-Tile",
        badge: b"TIL",
        keywords: b"tile layout window manager settings",
        cat_mask: CAT_SET | CAT_UTIL,
        accent: 0xFF34_D399,
        bg: 0xFF1B_1E20,
        target: AppLaunchTarget::ToggleAutoTile,
    },
    LauncherAppItem {
        label: b"Shell Mode",
        badge: b"SHL",
        keywords: b"shell plasma macos win11 hyprland",
        cat_mask: CAT_SET | CAT_SYS,
        accent: 0xFF3D_AEE9,
        bg: 0xFF1E_3A8A,
        target: AppLaunchTarget::CycleShell,
    },
    LauncherAppItem {
        label: b"AK9 Docs",
        badge: b"HLP",
        keywords: b"help documentation abi kernel manual",
        cat_mask: CAT_HELP | CAT_OFF | CAT_MEDIA,
        accent: 0xFF3D_AEE9,
        bg: 0xFF23_2629,
        target: AppLaunchTarget::OpenWindow(WindowKind::Firefox),
    },
];

#[derive(Copy, Clone)]
pub struct LauncherPlaceItem {
    pub label: &'static [u8],
    pub sublabel: &'static [u8],
    pub badge: &'static [u8],
    pub accent: u32,
    pub target: AppLaunchTarget,
}

pub const LAUNCHER_PLACES: [LauncherPlaceItem; LAUNCHER_PLACE_COUNT] = [
    LauncherPlaceItem {
        label: b"Home",
        sublabel: b"/system",
        badge: b"HOM",
        accent: 0xFF3D_AEE9,
        target: AppLaunchTarget::SwitchSystemDir(1),
    },
    LauncherPlaceItem {
        label: b"Desktop",
        sublabel: b"/app",
        badge: b"DSK",
        accent: 0xFF3D_AEE9,
        target: AppLaunchTarget::SwitchSystemDir(3),
    },
    LauncherPlaceItem {
        label: b"Downloads",
        sublabel: b"/driver",
        badge: b"DL ",
        accent: 0xFF10_B981,
        target: AppLaunchTarget::SwitchSystemDir(2),
    },
    LauncherPlaceItem {
        label: b"C: System",
        sublabel: b"AFS24",
        badge: b"C:",
        accent: 0xFF3D_AEE9,
        target: AppLaunchTarget::OpenWindow(WindowKind::Explorer),
    },
    LauncherPlaceItem {
        label: b"D: Drivers",
        sublabel: b"ADM9",
        badge: b"D:",
        accent: 0xFFF5_9E0B,
        target: AppLaunchTarget::OpenWindow(WindowKind::Telemetry),
    },
    LauncherPlaceItem {
        label: b"Trash",
        sublabel: b"30d Bin",
        badge: b"BIN",
        accent: 0xFFA7_8BFA,
        target: AppLaunchTarget::OpenWindow(WindowKind::RecycleBin),
    },
];

#[derive(Copy, Clone, Eq, PartialEq)]
pub enum LauncherHitAction {
    None,
    Close,
    SelectCategory(usize),
    SelectTab(LauncherTab),
    LaunchApp(usize),
    LaunchPlace(usize),
    Power(PowerAction),
    Scroll(i32),
}

#[derive(Copy, Clone)]
pub struct LauncherState {
    pub open: bool,
    pub tab: LauncherTab,
    pub category: usize,
    pub hovered_item: usize,
    pub scroll_row: usize,
    pub query: [u8; LAUNCHER_MAX_QUERY],
    pub query_len: u8,
    pub selected_desktop_icon: i8,
}

impl LauncherState {
    pub const fn new() -> Self {
        Self {
            open: false,
            tab: LauncherTab::Applications,
            category: 0,
            hovered_item: 0,
            scroll_row: 0,
            query: [0; LAUNCHER_MAX_QUERY],
            query_len: 0,
            selected_desktop_icon: -1,
        }
    }

    #[inline]
    pub fn query_bytes(&self) -> &[u8] {
        &self.query[..(self.query_len as usize).min(LAUNCHER_MAX_QUERY)]
    }

    pub fn push_char(&mut self, ch: u8) {
        let len = self.query_len as usize;
        if len < LAUNCHER_MAX_QUERY && (0x20..=0x7E).contains(&ch) {
            self.query[len] = ch;
            self.query_len = (len + 1) as u8;
            self.scroll_row = 0;
            self.hovered_item = 0;
        }
    }

    pub fn pop_char(&mut self) {
        if self.query_len > 0 {
            self.query_len -= 1;
            self.scroll_row = 0;
            self.hovered_item = 0;
        }
    }

    pub fn clear_query(&mut self) {
        self.query_len = 0;
        self.scroll_row = 0;
        self.hovered_item = 0;
    }

    pub fn matching_apps(&self, out: &mut [usize; LAUNCHER_APP_COUNT]) -> usize {
        let q = self.query_bytes();
        let cat = LauncherCat::from_index(self.category);
        let all_cats = cat == LauncherCat::All || !q.is_empty();
        let mask = cat.mask();
        let mut n = 0usize;
        let mut i = 0usize;
        while i < LAUNCHER_APP_COUNT {
            let item = &LAUNCHER_APPS[i];
            let cat_ok = all_cats || (item.cat_mask & mask) != 0;
            let q_ok = q.is_empty()
                || find_bytes(item.label, q).is_some()
                || find_bytes(item.keywords, q).is_some();
            if cat_ok && q_ok {
                out[n] = i;
                n += 1;
            }
            i += 1;
        }
        n
    }

    pub fn matching_places(&self, out: &mut [usize; LAUNCHER_PLACE_COUNT]) -> usize {
        let q = self.query_bytes();
        let mut n = 0usize;
        let mut i = 0usize;
        while i < LAUNCHER_PLACE_COUNT {
            let item = &LAUNCHER_PLACES[i];
            if q.is_empty()
                || find_bytes(item.label, q).is_some()
                || find_bytes(item.sublabel, q).is_some()
            {
                out[n] = i;
                n += 1;
            }
            i += 1;
        }
        n
    }
}

#[inline]
pub fn desktop_icon_rect(spec: &XmlDesktopSpec, screen_h: i32, panel_h: i32, idx: usize) -> Rect {
    let usable_h = (screen_h - panel_h - spec.start_y - 12).max(spec.cell_h);
    let step_y = (spec.cell_h + spec.gap).max(56);
    let rows_per_col = ((usable_h / step_y) as usize).max(1);
    let col = idx / rows_per_col;
    let row = idx % rows_per_col;
    Rect {
        x: spec.start_x + (col as i32) * (spec.cell_w + spec.gap),
        y: spec.start_y + (row as i32) * step_y,
        w: spec.cell_w,
        h: spec.cell_h,
    }
}

#[inline]
pub fn launcher_popup_rect(spec: &XmlLauncherSpec, screen_w: i32, screen_h: i32, panel_h: i32) -> Rect {
    let w = spec.width.min((screen_w - 12).max(200));
    let h = spec.height.min((screen_h - panel_h - 16).max(160));
    Rect {
        x: 6,
        y: (screen_h - panel_h - h - 6).max(8),
        w,
        h,
    }
}

#[inline]
pub fn launcher_header_rect(pop: Rect) -> Rect {
    Rect::new(pop.x, pop.y, pop.w, 52)
}

#[inline]
pub fn launcher_footer_rect(pop: Rect) -> Rect {
    Rect::new(pop.x, pop.bottom() - 44, pop.w, 44)
}

#[inline]
pub fn launcher_body_rect(pop: Rect) -> Rect {
    Rect::new(pop.x, pop.y + 52, pop.w, (pop.h - 96).max(100))
}

#[inline]
pub fn launcher_sidebar_rect(pop: Rect, sidebar_pct: i32) -> Rect {
    let body = launcher_body_rect(pop);
    let sw = ((pop.w * sidebar_pct.clamp(24, 38)) / 100).clamp(132, 205);
    Rect::new(body.x, body.y, sw, body.h)
}

#[inline]
pub fn launcher_grid_rect(pop: Rect, sidebar_pct: i32) -> Rect {
    let body = launcher_body_rect(pop);
    let sb = launcher_sidebar_rect(pop, sidebar_pct);
    Rect::new(sb.right(), body.y, (body.w - sb.w).max(140), body.h)
}

#[inline]
pub fn launcher_category_rect(pop: Rect, sidebar_pct: i32, idx: usize) -> Rect {
    let sb = launcher_sidebar_rect(pop, sidebar_pct);
    let row_h = ((sb.h - 12) / (LAUNCHER_CAT_COUNT as i32)).clamp(22, 34);
    Rect::new(sb.x + 8, sb.y + 6 + (idx as i32) * row_h, sb.w - 16, row_h - 3)
}

#[inline]
pub fn launcher_grid_cell_rect(pop: Rect, sidebar_pct: i32, visible_idx: usize) -> Rect {
    let gr = launcher_grid_rect(pop, sidebar_pct);
    let pad = 10;
    let col_w = ((gr.w - pad * 2) / (LAUNCHER_COLS as i32)).max(68);
    let row_h = 94.min((gr.h - 16).max(76) / 3).max(78);
    let col = (visible_idx % LAUNCHER_COLS) as i32;
    let row = (visible_idx / LAUNCHER_COLS) as i32;
    Rect::new(gr.x + pad + col * col_w, gr.y + 8 + row * row_h, col_w - 6, row_h - 6)
}

#[inline]
pub fn launcher_footer_tab_rect(pop: Rect, idx: usize) -> Rect {
    let ft = launcher_footer_rect(pop);
    Rect::new(ft.x + 10 + (idx as i32) * 108, ft.y + 7, 102, 30)
}

#[inline]
pub fn launcher_power_btn_rect(pop: Rect, idx: usize) -> Rect {
    let ft = launcher_footer_rect(pop);
    // idx 0 = Sleep, 1 = Restart, 2 = Shut Down, 3 = Leave... (right-aligned)
    let w = match idx {
        2 => 92,
        3 => 74,
        _ => 76,
    };
    let x = match idx {
        0 => ft.right() - 332,
        1 => ft.right() - 252,
        2 => ft.right() - 172,
        _ => ft.right() - 78,
    };
    Rect::new(x.max(ft.x + 224), ft.y + 7, w, 30)
}

pub fn hit_test_launcher(
    st: &LauncherState,
    spec: &XmlLauncherSpec,
    sw: i32,
    sh: i32,
    panel_h: i32,
    px: i32,
    py: i32,
) -> LauncherHitAction {
    let pop = launcher_popup_rect(spec, sw, sh, panel_h);
    if !pop.contains(px, py) {
        return LauncherHitAction::Close;
    }

    if launcher_footer_tab_rect(pop, 0).contains(px, py) {
        return LauncherHitAction::SelectTab(LauncherTab::Applications);
    }
    if launcher_footer_tab_rect(pop, 1).contains(px, py) {
        return LauncherHitAction::SelectTab(LauncherTab::Places);
    }
    if launcher_power_btn_rect(pop, 0).contains(px, py) {
        return LauncherHitAction::Power(PowerAction::Sleep);
    }
    if launcher_power_btn_rect(pop, 1).contains(px, py) {
        return LauncherHitAction::Power(PowerAction::Restart);
    }
    if launcher_power_btn_rect(pop, 2).contains(px, py) {
        return LauncherHitAction::Power(PowerAction::PowerOff);
    }
    if launcher_power_btn_rect(pop, 3).contains(px, py) {
        return LauncherHitAction::Close;
    }

    if st.tab == LauncherTab::Applications {
        let cat_count = spec.cat_count.clamp(1, LAUNCHER_CAT_COUNT);
        let mut ci = 0usize;
        while ci < cat_count {
            if launcher_category_rect(pop, spec.sidebar_pct, ci).contains(px, py) {
                return LauncherHitAction::SelectCategory(ci);
            }
            ci += 1;
        }
        let mut matched = [0usize; LAUNCHER_APP_COUNT];
        let cnt = st.matching_apps(&mut matched);
        let start = st.scroll_row * LAUNCHER_COLS;
        let gr = launcher_grid_rect(pop, spec.sidebar_pct);
        let max_rows = ((gr.h - 12) / 84).max(1) as usize;
        let max_vis = max_rows * LAUNCHER_COLS;
        let mut vi = 0usize;
        while vi < max_vis && start + vi < cnt {
            if launcher_grid_cell_rect(pop, spec.sidebar_pct, vi).contains(px, py) {
                return LauncherHitAction::LaunchApp(matched[start + vi]);
            }
            vi += 1;
        }
        if gr.contains(px, py) {
            if py < gr.y + 18 && st.scroll_row > 0 {
                return LauncherHitAction::Scroll(-1);
            }
            if py > gr.bottom() - 18 && start + max_vis < cnt {
                return LauncherHitAction::Scroll(1);
            }
        }
    } else {
        let mut matched = [0usize; LAUNCHER_PLACE_COUNT];
        let cnt = st.matching_places(&mut matched);
        let mut vi = 0usize;
        while vi < cnt {
            if launcher_grid_cell_rect(pop, spec.sidebar_pct, vi).contains(px, py) {
                return LauncherHitAction::LaunchPlace(matched[vi]);
            }
            vi += 1;
        }
    }

    LauncherHitAction::None
}

#[inline]
pub fn auto_tile_hint(mode: LayoutMode) -> &'static [u8] {
    match mode {
        LayoutMode::AutoTile => b"TILE",
        LayoutMode::Floating => b"FLOAT",
    }
}
