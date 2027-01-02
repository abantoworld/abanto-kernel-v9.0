#![deny(unsafe_op_in_unsafe_fn)]

//! Zero-Copy Declarative XML UI & Theme Engine (`#![no_std]`, Zero-Heap) ported from v8.0.
//!
//! Parses `&[u8]` XML documents in-place with a fixed stack of depth `MAX_XML_STACK` (16).
//! Supported tags: `<asutra-desktop>`, `<theme>`, `<topbar>`, `<dock>`, `<window>`, `<row>`,
//! `<col>`, `<panel>`, `<button>`, `<label>`, `<progress>`.
//! Zero heap allocation, zero syscalls, zero floating-point math.

use crate::core_util::{ascii_eq_ignore_case, parse_hex_color, parse_i32_ascii, parse_rgba_hex, parse_u64_ascii, trim_ascii};
use crate::layout::Rect;

pub const MAX_XML_STACK: usize = 16;
pub const MAX_XML_ACTIONS: usize = 32;

#[derive(Copy, Clone, Eq, PartialEq)]
pub enum XmlTagKind {
    AsutraDesktop,
    Theme,
    Topbar,
    Dock,
    Window,
    Row,
    Col,
    Panel,
    Button,
    Label,
    Progress,
    Unknown,
}

impl XmlTagKind {
    pub fn from_name(name: &[u8]) -> Self {
        if ascii_eq_ignore_case(name, b"asutra-desktop") {
            Self::AsutraDesktop
        } else if ascii_eq_ignore_case(name, b"theme") {
            Self::Theme
        } else if ascii_eq_ignore_case(name, b"topbar") {
            Self::Topbar
        } else if ascii_eq_ignore_case(name, b"dock") {
            Self::Dock
        } else if ascii_eq_ignore_case(name, b"window") {
            Self::Window
        } else if ascii_eq_ignore_case(name, b"row") {
            Self::Row
        } else if ascii_eq_ignore_case(name, b"col") {
            Self::Col
        } else if ascii_eq_ignore_case(name, b"panel") {
            Self::Panel
        } else if ascii_eq_ignore_case(name, b"button") {
            Self::Button
        } else if ascii_eq_ignore_case(name, b"label") {
            Self::Label
        } else if ascii_eq_ignore_case(name, b"progress") {
            Self::Progress
        } else {
            Self::Unknown
        }
    }
}

#[derive(Copy, Clone)]
pub struct XmlTheme {
    pub wallpaper_top: u32,
    pub wallpaper_mid: u32,
    pub wallpaper_bot: u32,
    pub window_bg: u32,
    pub window_body: u32,
    pub window_border: u32,
    pub window_border_idle: u32,
    pub topbar_bg: u32,
    pub dock_bg: u32,
    pub accent: u32,
    pub text_fg: u32,
    pub text_muted: u32,
    pub default_radius: u8,
    pub glass_alpha: u8,
}

impl XmlTheme {
    pub const BREEZE_DARK_DEFAULT: Self = Self {
        wallpaper_top: 0xFF11_1C28,
        wallpaper_mid: 0xFF1A_2C3E,
        wallpaper_bot: 0xFF0B_1016,
        window_bg: 0xFF23_2629,
        window_body: 0xFF1B_1E20,
        window_border: 0xFF3D_AEE9,
        window_border_idle: 0xFF31_363B,
        topbar_bg: 0xFF23_2629,
        dock_bg: 0xFF23_2629,
        accent: 0xFF3D_AEE9,
        text_fg: 0xFFEF_F0F1,
        text_muted: 0xFFBD_C3C7,
        default_radius: 6,
        glass_alpha: 230,
    };

    pub const COSMIC_DEFAULT: Self = Self {
        wallpaper_top: 0xFF0B_1120,
        wallpaper_mid: 0xFF0F_2447,
        wallpaper_bot: 0xFF07_1022,
        window_bg: 0xFF12_2747,
        window_body: 0xFF11_1827,
        window_border: 0xFF38_BDF8,
        window_border_idle: 0xFF33_4155,
        topbar_bg: 0xFF0F_172A,
        dock_bg: 0xFF0C_223E,
        accent: 0xFF0E_A5E9,
        text_fg: 0xFFF8_FAFC,
        text_muted: 0xFF94_A3B8,
        default_radius: 8,
        glass_alpha: 232,
    };
}

pub const MAX_XML_DESKTOP_ICONS: usize = 8;
pub const MAX_XML_PANEL_TASKS: usize = 8;
pub const MAX_XML_LAUNCHER_CATS: usize = 12;

#[derive(Copy, Clone)]
pub struct XmlDesktopIcon {
    pub badge: [u8; 8],
    pub badge_len: u8,
    pub label: [u8; 16],
    pub label_len: u8,
    pub sublabel: [u8; 16],
    pub sublabel_len: u8,
    pub action: [u8; 24],
    pub action_len: u8,
    pub bg: u32,
    pub border: u32,
    pub active: bool,
}

impl XmlDesktopIcon {
    pub const EMPTY: Self = Self {
        badge: [0; 8],
        badge_len: 0,
        label: [0; 16],
        label_len: 0,
        sublabel: [0; 16],
        sublabel_len: 0,
        action: [0; 24],
        action_len: 0,
        bg: 0xFF23_2629,
        border: 0xFF3D_AEE9,
        active: false,
    };
}

#[derive(Copy, Clone)]
pub struct XmlDesktopSpec {
    pub start_x: i32,
    pub start_y: i32,
    pub cell_w: i32,
    pub cell_h: i32,
    pub gap: i32,
    pub fg: u32,
    pub muted: u32,
    pub accent: u32,
    pub icons: [XmlDesktopIcon; MAX_XML_DESKTOP_ICONS],
    pub icon_count: usize,
}

impl XmlDesktopSpec {
    pub const fn empty() -> Self {
        Self {
            start_x: 18,
            start_y: 18,
            cell_w: 78,
            cell_h: 82,
            gap: 8,
            fg: 0xFFEF_F0F1,
            muted: 0xFFBD_C3C7,
            accent: 0xFF3D_AEE9,
            icons: [XmlDesktopIcon::EMPTY; MAX_XML_DESKTOP_ICONS],
            icon_count: 0,
        }
    }
}

#[derive(Copy, Clone)]
pub struct XmlPanelTask {
    pub badge: [u8; 8],
    pub badge_len: u8,
    pub label: [u8; 16],
    pub label_len: u8,
    pub action: [u8; 24],
    pub action_len: u8,
    pub active: bool,
}

impl XmlPanelTask {
    pub const EMPTY: Self = Self {
        badge: [0; 8],
        badge_len: 0,
        label: [0; 16],
        label_len: 0,
        action: [0; 24],
        action_len: 0,
        active: false,
    };
}

#[derive(Copy, Clone)]
pub struct XmlPanelSpec {
    pub height: i32,
    pub bg: u32,
    pub alpha: u8,
    pub border: u32,
    pub accent: u32,
    pub fg: u32,
    pub muted: u32,
    pub launcher_badge: [u8; 8],
    pub launcher_badge_len: u8,
    pub tasks: [XmlPanelTask; MAX_XML_PANEL_TASKS],
    pub task_count: usize,
}

impl XmlPanelSpec {
    pub const fn empty() -> Self {
        Self {
            height: 44,
            bg: 0xFF23_2629,
            alpha: 230,
            border: 0xFF31_363B,
            accent: 0xFF3D_AEE9,
            fg: 0xFFEF_F0F1,
            muted: 0xFFBD_C3C7,
            launcher_badge: [b'A', b'K', 0, 0, 0, 0, 0, 0],
            launcher_badge_len: 2,
            tasks: [XmlPanelTask::EMPTY; MAX_XML_PANEL_TASKS],
            task_count: 0,
        }
    }
}

#[derive(Copy, Clone)]
pub struct XmlLauncherSpec {
    pub width: i32,
    pub height: i32,
    pub sidebar_pct: i32,
    pub bg: u32,
    pub body_bg: u32,
    pub alpha: u8,
    pub border: u32,
    pub accent: u32,
    pub fg: u32,
    pub muted: u32,
    pub user: [u8; 20],
    pub user_len: u8,
    pub placeholder: [u8; 20],
    pub placeholder_len: u8,
    pub cat_count: usize,
    pub categories: [[u8; 20]; MAX_XML_LAUNCHER_CATS],
    pub cat_lens: [u8; MAX_XML_LAUNCHER_CATS],
}

impl XmlLauncherSpec {
    pub const fn empty() -> Self {
        Self {
            width: 540,
            height: 420,
            sidebar_pct: 28,
            bg: 0xFF23_2629,
            body_bg: 0xFF1B_1E20,
            alpha: 234,
            border: 0xFF31_363B,
            accent: 0xFF3D_AEE9,
            fg: 0xFFEF_F0F1,
            muted: 0xFFBD_C3C7,
            user: [b'A', b'b', b'a', b'n', b't', b'o', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            user_len: 6,
            placeholder: [b'S', b'e', b'a', b'r', b'c', b'h', b'.', b'.', b'.', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            placeholder_len: 9,
            cat_count: 0,
            categories: [[0; 20]; MAX_XML_LAUNCHER_CATS],
            cat_lens: [0; MAX_XML_LAUNCHER_CATS],
        }
    }
}

/// Emitted primitive node from the XML layout engine (rendered through the GPU command ring).
#[derive(Copy, Clone)]
pub struct XmlDrawNode<'a> {
    pub tag: XmlTagKind,
    pub rect: Rect,
    pub bg: u32,
    pub fg: u32,
    pub border: u32,
    pub hover_bg: u32,
    pub pressed_bg: u32,
    pub alpha: u8,
    pub radius: u8,
    pub value: i32,
    pub max: i32,
    pub text: &'a [u8],
    pub action: &'a [u8],
}

/// Fixed-size action hit-test entry recorded when evaluating interactive XML views.
#[derive(Copy, Clone)]
pub struct XmlActionHit {
    pub rect: Rect,
    pub action: [u8; 32],
    pub action_len: u8,
}

impl XmlActionHit {
    pub const EMPTY: Self = Self { rect: Rect::ZERO, action: [0u8; 32], action_len: 0 };

    #[inline]
    pub fn action_bytes(&self) -> &[u8] {
        &self.action[..self.action_len as usize]
    }
}

#[derive(Copy, Clone)]
struct XmlAttrs<'a> {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    gap: i32,
    pad: i32,
    cell_w: i32,
    cell_h: i32,
    sidebar_pct: i32,
    bg: u32,
    body_bg: u32,
    fg: u32,
    muted: u32,
    border: u32,
    border_idle: u32,
    hover_bg: u32,
    pressed_bg: u32,
    accent: u32,
    alpha: u8,
    radius: u8,
    value: i32,
    max: i32,
    grad_top: u32,
    grad_mid: u32,
    grad_bot: u32,
    title: &'a [u8],
    text: &'a [u8],
    label: &'a [u8],
    sublabel: &'a [u8],
    badge: &'a [u8],
    user: &'a [u8],
    placeholder: &'a [u8],
    action: &'a [u8],
}

impl<'a> XmlAttrs<'a> {
    fn default_for(tag: XmlTagKind, theme: &XmlTheme) -> Self {
        let def_bg = match tag {
            XmlTagKind::Topbar => theme.topbar_bg,
            XmlTagKind::Dock => theme.dock_bg,
            XmlTagKind::Window => theme.window_bg,
            XmlTagKind::Button => 0xFF31_363B,
            XmlTagKind::Panel => theme.window_body,
            XmlTagKind::Progress => 0xFF1B_1E20,
            _ => theme.window_body,
        };
        Self {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            gap: 6,
            pad: 6,
            cell_w: 78,
            cell_h: 82,
            sidebar_pct: 28,
            bg: def_bg,
            body_bg: theme.window_body,
            fg: theme.text_fg,
            muted: theme.text_muted,
            border: theme.window_border_idle,
            border_idle: theme.window_border_idle,
            hover_bg: theme.accent,
            pressed_bg: theme.topbar_bg,
            accent: theme.accent,
            alpha: theme.glass_alpha,
            radius: theme.default_radius.min(8),
            value: 0,
            max: 100,
            grad_top: theme.wallpaper_top,
            grad_mid: theme.wallpaper_mid,
            grad_bot: theme.wallpaper_bot,
            title: b"",
            text: b"",
            label: b"",
            sublabel: b"",
            badge: b"",
            user: b"",
            placeholder: b"",
            action: b"",
        }
    }

    fn apply_attr(&mut self, key: &[u8], val: &'a [u8]) {
        if ascii_eq_ignore_case(key, b"x") {
            if let Some(v) = parse_i32_ascii(val) { self.x = v; }
        } else if ascii_eq_ignore_case(key, b"y") {
            if let Some(v) = parse_i32_ascii(val) { self.y = v; }
        } else if ascii_eq_ignore_case(key, b"w") {
            if let Some(v) = parse_i32_ascii(val) { self.w = v.max(0); }
        } else if ascii_eq_ignore_case(key, b"h") {
            if let Some(v) = parse_i32_ascii(val) { self.h = v.max(0); }
        } else if ascii_eq_ignore_case(key, b"gap") {
            if let Some(v) = parse_i32_ascii(val) { self.gap = v.clamp(0, 64); }
        } else if ascii_eq_ignore_case(key, b"pad") {
            if let Some(v) = parse_i32_ascii(val) { self.pad = v.clamp(0, 64); }
        } else if ascii_eq_ignore_case(key, b"cell_w") {
            if let Some(v) = parse_i32_ascii(val) { self.cell_w = v.clamp(48, 140); }
        } else if ascii_eq_ignore_case(key, b"cell_h") {
            if let Some(v) = parse_i32_ascii(val) { self.cell_h = v.clamp(48, 140); }
        } else if ascii_eq_ignore_case(key, b"sidebar_pct") {
            if let Some(v) = parse_i32_ascii(val) { self.sidebar_pct = v.clamp(20, 45); }
        } else if ascii_eq_ignore_case(key, b"bg") {
            if let Some(c) = parse_hex_color(val) { self.bg = c; }
        } else if ascii_eq_ignore_case(key, b"body_bg") {
            if let Some(c) = parse_hex_color(val) { self.body_bg = c; }
        } else if ascii_eq_ignore_case(key, b"fg") {
            if let Some(c) = parse_hex_color(val) { self.fg = c; }
        } else if ascii_eq_ignore_case(key, b"muted") {
            if let Some(c) = parse_hex_color(val) { self.muted = c; }
        } else if ascii_eq_ignore_case(key, b"border") {
            if let Some(c) = parse_hex_color(val) { self.border = c; }
        } else if ascii_eq_ignore_case(key, b"border_idle") {
            if let Some(c) = parse_hex_color(val) { self.border_idle = c; }
        } else if ascii_eq_ignore_case(key, b"hover_bg") {
            if let Some(c) = parse_hex_color(val) { self.hover_bg = c; }
        } else if ascii_eq_ignore_case(key, b"pressed_bg") {
            if let Some(c) = parse_hex_color(val) { self.pressed_bg = c; }
        } else if ascii_eq_ignore_case(key, b"accent") {
            if let Some(c) = parse_hex_color(val) { self.accent = c; }
        } else if ascii_eq_ignore_case(key, b"grad_top") {
            if let Some(c) = parse_hex_color(val) { self.grad_top = c; }
        } else if ascii_eq_ignore_case(key, b"grad_mid") {
            if let Some(c) = parse_hex_color(val) { self.grad_mid = c; }
        } else if ascii_eq_ignore_case(key, b"grad_bot") {
            if let Some(c) = parse_hex_color(val) { self.grad_bot = c; }
        } else if ascii_eq_ignore_case(key, b"alpha") {
            if let Some(v) = parse_u64_ascii(val) { self.alpha = v.min(255) as u8; }
        } else if ascii_eq_ignore_case(key, b"radius") {
            if let Some(v) = parse_u64_ascii(val) { self.radius = v.min(24) as u8; }
        } else if ascii_eq_ignore_case(key, b"value") {
            if let Some(v) = parse_i32_ascii(val) { self.value = v; }
        } else if ascii_eq_ignore_case(key, b"max") {
            if let Some(v) = parse_i32_ascii(val) { self.max = v.max(1); }
        } else if ascii_eq_ignore_case(key, b"title") {
            self.title = val;
        } else if ascii_eq_ignore_case(key, b"text") {
            self.text = val;
        } else if ascii_eq_ignore_case(key, b"label") {
            self.label = val;
        } else if ascii_eq_ignore_case(key, b"sublabel") {
            self.sublabel = val;
        } else if ascii_eq_ignore_case(key, b"badge") {
            self.badge = val;
        } else if ascii_eq_ignore_case(key, b"user") {
            self.user = val;
        } else if ascii_eq_ignore_case(key, b"placeholder") {
            self.placeholder = val;
        } else if ascii_eq_ignore_case(key, b"action") {
            self.action = val;
        }
    }
}

#[derive(Copy, Clone)]
struct LayoutFrame {
    tag: XmlTagKind,
    rect: Rect,
    cursor_x: i32,
    cursor_y: i32,
    gap: i32,
    pad: i32,
}

impl LayoutFrame {
    const EMPTY: Self = Self {
        tag: XmlTagKind::Unknown,
        rect: Rect::ZERO,
        cursor_x: 0,
        cursor_y: 0,
        gap: 6,
        pad: 6,
    };
}

fn is_ws(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\r' || b == b'\n'
}

fn parse_tag_attrs<'a>(inner: &'a [u8], tag: XmlTagKind, theme: &XmlTheme) -> XmlAttrs<'a> {
    let mut attrs = XmlAttrs::default_for(tag, theme);
    let mut i = 0usize;
    while i < inner.len() {
        while i < inner.len() && is_ws(inner[i]) {
            i += 1;
        }
        let k_start = i;
        while i < inner.len() && !is_ws(inner[i]) && inner[i] != b'=' {
            i += 1;
        }
        let key = trim_ascii(&inner[k_start..i]);
        while i < inner.len() && is_ws(inner[i]) {
            i += 1;
        }
        if i >= inner.len() || inner[i] != b'=' {
            continue;
        }
        i += 1;
        while i < inner.len() && is_ws(inner[i]) {
            i += 1;
        }
        if i >= inner.len() {
            break;
        }
        let quote = inner[i];
        let val = if quote == b'"' || quote == b'\'' {
            i += 1;
            let v_start = i;
            while i < inner.len() && inner[i] != quote {
                i += 1;
            }
            let slice = &inner[v_start..i];
            if i < inner.len() {
                i += 1;
            }
            slice
        } else {
            let v_start = i;
            while i < inner.len() && !is_ws(inner[i]) {
                i += 1;
            }
            &inner[v_start..i]
        };
        if !key.is_empty() {
            attrs.apply_attr(key, val);
        }
    }
    attrs
}

fn find_tag_close(xml: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: u8 = 0;
    while i < xml.len() {
        let b = xml[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn copy_decoded_attr<const N: usize>(src: &[u8], dst: &mut [u8; N]) -> u8 {
    let mut si = 0usize;
    let mut di = 0usize;
    while si < src.len() && di < N {
        if si + 4 <= src.len() && &src[si..si + 4] == b"&gt;" {
            dst[di] = b'>';
            di += 1;
            si += 4;
        } else if si + 4 <= src.len() && &src[si..si + 4] == b"&lt;" {
            dst[di] = b'<';
            di += 1;
            si += 4;
        } else if si + 5 <= src.len() && &src[si..si + 5] == b"&amp;" {
            dst[di] = b'&';
            di += 1;
            si += 5;
        } else {
            dst[di] = src[si];
            di += 1;
            si += 1;
        }
    }
    di as u8
}

/// Parses the first `<theme .../>` element inside an XML document without allocation.
pub fn parse_theme_xml(xml: &[u8]) -> Option<XmlTheme> {
    let mut theme = XmlTheme::BREEZE_DARK_DEFAULT;
    let mut found = false;
    let mut i = 0usize;
    while i < xml.len() {
        let Some(rel) = xml[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        let lt = i + rel;
        let Some(gt) = find_tag_close(xml, lt + 1) else {
            break;
        };
        let mut body = trim_ascii(&xml[lt + 1..gt]);
        i = gt + 1;
        if body.is_empty() || body[0] == b'/' || body[0] == b'!' || body[0] == b'?' {
            continue;
        }
        if body.last() == Some(&b'/') {
            body = trim_ascii(&body[..body.len() - 1]);
        }
        let name_end = body.iter().position(|&b| is_ws(b)).unwrap_or(body.len());
        let tag = XmlTagKind::from_name(&body[..name_end]);
        if tag == XmlTagKind::Theme {
            let attrs = parse_tag_attrs(&body[name_end..], tag, &theme);
            theme.wallpaper_top = attrs.grad_top;
            theme.wallpaper_mid = attrs.grad_mid;
            theme.wallpaper_bot = attrs.grad_bot;
            theme.window_bg = attrs.bg;
            theme.window_body = attrs.body_bg;
            theme.window_border = attrs.border;
            theme.window_border_idle = attrs.border_idle;
            theme.topbar_bg = attrs.pressed_bg;
            theme.dock_bg = attrs.pressed_bg;
            theme.accent = attrs.hover_bg;
            theme.text_fg = attrs.fg;
            theme.text_muted = attrs.muted;
            theme.default_radius = attrs.radius;
            theme.glass_alpha = attrs.alpha;
            found = true;
            break;
        }
    }
    if found { Some(theme) } else { None }
}

/// Parses `<desktop ...><icon .../></desktop>` zero-heap into `XmlDesktopSpec`.
pub fn parse_desktop_xml(xml: &[u8], theme: &XmlTheme) -> XmlDesktopSpec {
    let mut spec = XmlDesktopSpec::empty();
    let mut i = 0usize;
    while i < xml.len() {
        let Some(rel) = xml[i..].iter().position(|&b| b == b'<') else { break; };
        let lt = i + rel;
        let Some(gt) = find_tag_close(xml, lt + 1) else { break; };
        let mut body = trim_ascii(&xml[lt + 1..gt]);
        i = gt + 1;
        if body.is_empty() || body[0] == b'/' || body[0] == b'!' || body[0] == b'?' {
            continue;
        }
        if body.last() == Some(&b'/') {
            body = trim_ascii(&body[..body.len() - 1]);
        }
        let name_end = body.iter().position(|&b| is_ws(b)).unwrap_or(body.len());
        let name = &body[..name_end];
        let attrs = parse_tag_attrs(&body[name_end..], XmlTagKind::Unknown, theme);
        if ascii_eq_ignore_case(name, b"desktop") {
            if attrs.x != 0 { spec.start_x = attrs.x; }
            if attrs.y != 0 { spec.start_y = attrs.y; }
            spec.cell_w = attrs.cell_w;
            spec.cell_h = attrs.cell_h;
            spec.gap = attrs.gap;
            spec.fg = attrs.fg;
            spec.muted = attrs.muted;
            spec.accent = attrs.accent;
        } else if ascii_eq_ignore_case(name, b"icon") && spec.icon_count < MAX_XML_DESKTOP_ICONS {
            let mut ic = XmlDesktopIcon::EMPTY;
            ic.badge_len = copy_decoded_attr(attrs.badge, &mut ic.badge);
            ic.label_len = copy_decoded_attr(attrs.label, &mut ic.label);
            ic.sublabel_len = copy_decoded_attr(attrs.sublabel, &mut ic.sublabel);
            ic.action_len = copy_decoded_attr(attrs.action, &mut ic.action);
            ic.bg = attrs.bg;
            ic.border = attrs.border;
            ic.active = true;
            spec.icons[spec.icon_count] = ic;
            spec.icon_count += 1;
        }
    }
    spec
}

/// Parses `<panel_bar ...><launcher .../><task .../></panel_bar>` zero-heap into `XmlPanelSpec`.
pub fn parse_panel_xml(xml: &[u8], theme: &XmlTheme) -> XmlPanelSpec {
    let mut spec = XmlPanelSpec::empty();
    let mut i = 0usize;
    while i < xml.len() {
        let Some(rel) = xml[i..].iter().position(|&b| b == b'<') else { break; };
        let lt = i + rel;
        let Some(gt) = find_tag_close(xml, lt + 1) else { break; };
        let mut body = trim_ascii(&xml[lt + 1..gt]);
        i = gt + 1;
        if body.is_empty() || body[0] == b'/' || body[0] == b'!' || body[0] == b'?' {
            continue;
        }
        if body.last() == Some(&b'/') {
            body = trim_ascii(&body[..body.len() - 1]);
        }
        let name_end = body.iter().position(|&b| is_ws(b)).unwrap_or(body.len());
        let name = &body[..name_end];
        let attrs = parse_tag_attrs(&body[name_end..], XmlTagKind::Unknown, theme);
        if ascii_eq_ignore_case(name, b"panel_bar") {
            if attrs.h > 0 { spec.height = attrs.h.clamp(32, 64); }
            spec.bg = attrs.bg;
            spec.alpha = attrs.alpha;
            spec.border = attrs.border;
            spec.accent = attrs.accent;
            spec.fg = attrs.fg;
            spec.muted = attrs.muted;
        } else if ascii_eq_ignore_case(name, b"launcher") {
            spec.launcher_badge_len = copy_decoded_attr(attrs.badge, &mut spec.launcher_badge);
        } else if ascii_eq_ignore_case(name, b"task") && spec.task_count < MAX_XML_PANEL_TASKS {
            let mut t = XmlPanelTask::EMPTY;
            t.badge_len = copy_decoded_attr(attrs.badge, &mut t.badge);
            t.label_len = copy_decoded_attr(attrs.text, &mut t.label);
            t.action_len = copy_decoded_attr(attrs.action, &mut t.action);
            t.active = true;
            spec.tasks[spec.task_count] = t;
            spec.task_count += 1;
        }
    }
    spec
}

/// Parses `<launcher_menu ...><header .../><category .../></launcher_menu>` zero-heap.
pub fn parse_launcher_xml(xml: &[u8], theme: &XmlTheme) -> XmlLauncherSpec {
    let mut spec = XmlLauncherSpec::empty();
    let mut i = 0usize;
    while i < xml.len() {
        let Some(rel) = xml[i..].iter().position(|&b| b == b'<') else { break; };
        let lt = i + rel;
        let Some(gt) = find_tag_close(xml, lt + 1) else { break; };
        let mut body = trim_ascii(&xml[lt + 1..gt]);
        i = gt + 1;
        if body.is_empty() || body[0] == b'/' || body[0] == b'!' || body[0] == b'?' {
            continue;
        }
        if body.last() == Some(&b'/') {
            body = trim_ascii(&body[..body.len() - 1]);
        }
        let name_end = body.iter().position(|&b| is_ws(b)).unwrap_or(body.len());
        let name = &body[..name_end];
        let attrs = parse_tag_attrs(&body[name_end..], XmlTagKind::Unknown, theme);
        if ascii_eq_ignore_case(name, b"launcher_menu") {
            if attrs.w > 0 { spec.width = attrs.w; }
            if attrs.h > 0 { spec.height = attrs.h; }
            spec.sidebar_pct = attrs.sidebar_pct;
            spec.bg = attrs.bg;
            spec.body_bg = attrs.body_bg;
            spec.alpha = attrs.alpha;
            spec.border = attrs.border;
            spec.accent = attrs.accent;
            spec.fg = attrs.fg;
            spec.muted = attrs.muted;
        } else if ascii_eq_ignore_case(name, b"header") {
            if !attrs.user.is_empty() {
                spec.user_len = copy_decoded_attr(attrs.user, &mut spec.user);
            }
            if !attrs.placeholder.is_empty() {
                spec.placeholder_len = copy_decoded_attr(attrs.placeholder, &mut spec.placeholder);
            }
        } else if ascii_eq_ignore_case(name, b"category") && spec.cat_count < MAX_XML_LAUNCHER_CATS {
            let idx = spec.cat_count;
            spec.cat_lens[idx] = copy_decoded_attr(attrs.label, &mut spec.categories[idx]);
            spec.cat_count += 1;
        }
    }
    spec
}

/// Evaluates an XML UI document inside `bounds`, emitting resolved `XmlDrawNode` primitives
/// to `emit` and populating clickable `actions` for zero-heap pointer dispatch.
pub fn eval_xml_ui<'a, F>(
    xml: &'a [u8],
    bounds: Rect,
    theme: &XmlTheme,
    actions: &mut [XmlActionHit; MAX_XML_ACTIONS],
    mut emit: F,
) -> usize
where
    F: FnMut(XmlDrawNode<'a>),
{
    let mut stack = [LayoutFrame::EMPTY; MAX_XML_STACK];
    stack[0] = LayoutFrame {
        tag: XmlTagKind::AsutraDesktop,
        rect: bounds,
        cursor_x: bounds.x + 6,
        cursor_y: bounds.y + 6,
        gap: 6,
        pad: 6,
    };
    let mut sp: usize = 1;

    let mut action_count = 0usize;
    let mut i = 0usize;
    while i < xml.len() {
        let Some(rel) = xml[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        let lt = i + rel;
        let Some(gt) = find_tag_close(xml, lt + 1) else {
            break;
        };
        let mut body = trim_ascii(&xml[lt + 1..gt]);
        i = gt + 1;

        if body.is_empty() || body[0] == b'!' || body[0] == b'?' {
            continue;
        }
        if body[0] == b'/' {
            if sp > 1 {
                sp -= 1;
            }
            continue;
        }
        let self_closing = body.last() == Some(&b'/');
        if self_closing {
            body = trim_ascii(&body[..body.len() - 1]);
        }

        let name_end = body.iter().position(|&b| is_ws(b)).unwrap_or(body.len());
        let tag = XmlTagKind::from_name(&body[..name_end]);
        let attrs = parse_tag_attrs(&body[name_end..], tag, theme);

        let parent_idx = sp - 1;
        let parent = stack[parent_idx];
        let in_row = parent.tag == XmlTagKind::Row;

        let default_w = if attrs.w > 0 {
            attrs.w
        } else if in_row {
            match tag {
                XmlTagKind::Button => 78,
                XmlTagKind::Label => (attrs.text.len() as i32) * 8 + 8,
                _ => 90,
            }
        } else {
            (parent.rect.w - parent.pad * 2).max(40)
        };
        let default_h = if attrs.h > 0 {
            attrs.h
        } else {
            match tag {
                XmlTagKind::Row => 26,
                XmlTagKind::Button => 22,
                XmlTagKind::Label => 14,
                XmlTagKind::Progress => 12,
                XmlTagKind::Panel => 42,
                _ => 24,
            }
        };

        let rx = if attrs.x != 0 {
            parent.rect.x + attrs.x
        } else {
            parent.cursor_x
        };
        let ry = if attrs.y != 0 {
            parent.rect.y + attrs.y
        } else {
            parent.cursor_y
        };
        let rect = Rect { x: rx, y: ry, w: default_w, h: default_h };

        if in_row {
            stack[parent_idx].cursor_x = stack[parent_idx].cursor_x.saturating_add(rect.w + parent.gap);
        } else {
            stack[parent_idx].cursor_y = stack[parent_idx].cursor_y.saturating_add(rect.h + parent.gap);
        }

        if tag == XmlTagKind::Button && !attrs.action.is_empty() && action_count < MAX_XML_ACTIONS {
            let mut act = [0u8; 32];
            let n = attrs.action.len().min(32);
            act[..n].copy_from_slice(&attrs.action[..n]);
            actions[action_count] = XmlActionHit { rect, action: act, action_len: n as u8 };
            action_count += 1;
        }

        if !matches!(tag, XmlTagKind::AsutraDesktop | XmlTagKind::Theme | XmlTagKind::Unknown) {
            emit(XmlDrawNode {
                tag,
                rect,
                bg: attrs.bg,
                fg: attrs.fg,
                border: attrs.border,
                hover_bg: attrs.hover_bg,
                pressed_bg: attrs.pressed_bg,
                alpha: attrs.alpha,
                radius: attrs.radius,
                value: attrs.value,
                max: attrs.max,
                text: if !attrs.text.is_empty() { attrs.text } else { attrs.title },
                action: attrs.action,
            });
        }

        if !self_closing && sp < MAX_XML_STACK {
            stack[sp] = LayoutFrame {
                tag,
                rect,
                cursor_x: rect.x + attrs.pad,
                cursor_y: rect.y + attrs.pad,
                gap: attrs.gap,
                pad: attrs.pad,
            };
            sp += 1;
        }
    }
    action_count
}

/// Zero-heap parsed specification for `themes/asutra_plasma_3d.xml`.
#[derive(Copy, Clone)]
pub struct Plasma3dSpec {
    pub wallpaper_vignette: bool,
    pub launcher_w: i32,
    pub launcher_h: i32,
    pub launcher_bg: u32,
    pub launcher_alpha: u8,
    pub launcher_border: u32,
    pub launcher_border_alpha: u8,
    pub launcher_radius: u8,
    pub launcher_elevation: u8,
    pub header_h: i32,
    pub header_bg: u32,
    pub header_alpha: u8,
    pub sidebar_w: i32,
    pub sidebar_bg: u32,
    pub sidebar_alpha: u8,
    pub cat_highlight_bg: u32,
    pub footer_h: i32,
    pub footer_bg: u32,
    pub footer_alpha: u8,
    pub footer_border: u32,
    pub hover_rgba: u32,
    pub hover_alpha: u8,
    pub taskbar_h: i32,
    pub taskbar_bg: u32,
    pub taskbar_alpha: u8,
    pub taskbar_highlight: u32,
    pub taskbar_highlight_alpha: u8,
    pub taskbar_elevation: u8,
    pub active_underline: u32,
    pub user: [u8; 20],
    pub user_len: u8,
    pub placeholder: [u8; 20],
    pub placeholder_len: u8,
    pub cat_count: usize,
    pub categories: [[u8; 20]; MAX_XML_LAUNCHER_CATS],
    pub cat_lens: [u8; MAX_XML_LAUNCHER_CATS],
    pub cat_icons: [[u8; 16]; MAX_XML_LAUNCHER_CATS],
    pub cat_icon_lens: [u8; MAX_XML_LAUNCHER_CATS],
}

impl Plasma3dSpec {
    pub const fn default_spec() -> Self {
        Self {
            wallpaper_vignette: true,
            launcher_w: 660,
            launcher_h: 520,
            launcher_bg: 0xFF1E_222A,
            launcher_alpha: 0xE6,
            launcher_border: 0xFF4A_5568,
            launcher_border_alpha: 0x80,
            launcher_radius: 6,
            launcher_elevation: 24,
            header_h: 52,
            header_bg: 0xFF16_1920,
            header_alpha: 0xF0,
            sidebar_w: 205,
            sidebar_bg: 0xFF18_1B22,
            sidebar_alpha: 0xD8,
            cat_highlight_bg: 0xFF2B_5B84,
            footer_h: 44,
            footer_bg: 0xFF14_171D,
            footer_alpha: 0xF5,
            footer_border: 0xFF2D_3748,
            hover_rgba: 0xFFFF_FFFF,
            hover_alpha: 0x1A,
            taskbar_h: 42,
            taskbar_bg: 0xFF14_171C,
            taskbar_alpha: 0xE8,
            taskbar_highlight: 0xFFFF_FFFF,
            taskbar_highlight_alpha: 0x25,
            taskbar_elevation: 12,
            active_underline: 0xFF3B_82F6,
            user: [b'J', b'i', b'v', b'e', b'n', b'd', b'r', b'a', b' ', b'S', b'a', b'h', 0, 0, 0, 0, 0, 0, 0, 0],
            user_len: 12,
            placeholder: [b'S', b'e', b'a', b'r', b'c', b'h', b'.', b'.', b'.', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            placeholder_len: 9,
            cat_count: 0,
            categories: [[0; 20]; MAX_XML_LAUNCHER_CATS],
            cat_lens: [0; MAX_XML_LAUNCHER_CATS],
            cat_icons: [[0; 16]; MAX_XML_LAUNCHER_CATS],
            cat_icon_lens: [0; MAX_XML_LAUNCHER_CATS],
        }
    }
}

fn find_attr<'a>(inner: &'a [u8], target_key: &[u8]) -> Option<&'a [u8]> {
    let mut i = 0usize;
    while i < inner.len() {
        while i < inner.len() && is_ws(inner[i]) {
            i += 1;
        }
        let ks = i;
        while i < inner.len() && !is_ws(inner[i]) && inner[i] != b'=' {
            i += 1;
        }
        let key = trim_ascii(&inner[ks..i]);
        while i < inner.len() && is_ws(inner[i]) {
            i += 1;
        }
        if i >= inner.len() || inner[i] != b'=' {
            continue;
        }
        i += 1;
        while i < inner.len() && is_ws(inner[i]) {
            i += 1;
        }
        if i >= inner.len() {
            break;
        }
        let q = inner[i];
        let val = if q == b'"' || q == b'\'' {
            i += 1;
            let vs = i;
            while i < inner.len() && inner[i] != q {
                i += 1;
            }
            let slice = &inner[vs..i];
            if i < inner.len() {
                i += 1;
            }
            slice
        } else {
            let vs = i;
            while i < inner.len() && !is_ws(inner[i]) {
                i += 1;
            }
            &inner[vs..i]
        };
        if ascii_eq_ignore_case(key, target_key) {
            return Some(val);
        }
    }
    None
}

/// Parses `themes/asutra_plasma_3d.xml` zero-heap into `Plasma3dSpec`.
pub fn parse_plasma_3d_xml(xml: &[u8]) -> Plasma3dSpec {
    let mut spec = Plasma3dSpec::default_spec();
    let mut i = 0usize;
    while i < xml.len() {
        let Some(rel) = xml[i..].iter().position(|&b| b == b'<') else { break; };
        let lt = i + rel;
        let Some(gt) = find_tag_close(xml, lt + 1) else { break; };
        let mut body = trim_ascii(&xml[lt + 1..gt]);
        i = gt + 1;
        if body.is_empty() || body[0] == b'/' || body[0] == b'!' || body[0] == b'?' {
            continue;
        }
        if body.last() == Some(&b'/') {
            body = trim_ascii(&body[..body.len() - 1]);
        }
        let name_end = body.iter().position(|&b| is_ws(b)).unwrap_or(body.len());
        let name = &body[..name_end];
        let attrs = &body[name_end..];

        if ascii_eq_ignore_case(name, b"DesktopWallpaper") {
            if let Some(v) = find_attr(attrs, b"vignette") {
                spec.wallpaper_vignette = ascii_eq_ignore_case(v, b"true");
            }
        } else if ascii_eq_ignore_case(name, b"AppLauncherPopup") {
            if let Some(v) = find_attr(attrs, b"width").and_then(parse_i32_ascii) {
                spec.launcher_w = v.clamp(320, 900);
            }
            if let Some(v) = find_attr(attrs, b"height").and_then(parse_i32_ascii) {
                spec.launcher_h = v.clamp(240, 720);
            }
            if let Some((rgb, a)) = find_attr(attrs, b"bg_rgba").and_then(parse_rgba_hex) {
                spec.launcher_bg = rgb;
                spec.launcher_alpha = a;
            }
            if let Some((rgb, a)) = find_attr(attrs, b"border_rgba").and_then(parse_rgba_hex) {
                spec.launcher_border = rgb;
                spec.launcher_border_alpha = a;
            }
            if let Some(v) = find_attr(attrs, b"corner_radius").and_then(parse_u64_ascii) {
                spec.launcher_radius = v.min(20) as u8;
            }
            if let Some(v) = find_attr(attrs, b"elevation_3d").and_then(parse_u64_ascii) {
                spec.launcher_elevation = v.min(36) as u8;
            }
        } else if ascii_eq_ignore_case(name, b"LauncherHeader") {
            if let Some(v) = find_attr(attrs, b"height").and_then(parse_i32_ascii) {
                spec.header_h = v.clamp(40, 72);
            }
            if let Some((rgb, a)) = find_attr(attrs, b"bg_rgba").and_then(parse_rgba_hex) {
                spec.header_bg = rgb;
                spec.header_alpha = a;
            }
        } else if ascii_eq_ignore_case(name, b"UserProfile") {
            if let Some(v) = find_attr(attrs, b"name") {
                spec.user_len = copy_decoded_attr(v, &mut spec.user);
            }
        } else if ascii_eq_ignore_case(name, b"SearchInput") {
            if let Some(v) = find_attr(attrs, b"placeholder") {
                spec.placeholder_len = copy_decoded_attr(v, &mut spec.placeholder);
            }
        } else if ascii_eq_ignore_case(name, b"CategorySidebar") {
            if let Some(v) = find_attr(attrs, b"width").and_then(parse_i32_ascii) {
                spec.sidebar_w = v.clamp(120, 260);
            }
            if let Some((rgb, a)) = find_attr(attrs, b"bg_rgba").and_then(parse_rgba_hex) {
                spec.sidebar_bg = rgb;
                spec.sidebar_alpha = a;
            }
        } else if ascii_eq_ignore_case(name, b"CategoryItem") && spec.cat_count < MAX_XML_LAUNCHER_CATS {
            let idx = spec.cat_count;
            if let Some(lbl) = find_attr(attrs, b"label") {
                spec.cat_lens[idx] = copy_decoded_attr(lbl, &mut spec.categories[idx]);
            }
            if let Some(ic) = find_attr(attrs, b"icon") {
                spec.cat_icon_lens[idx] = copy_decoded_attr(ic, &mut spec.cat_icons[idx]);
            }
            if let Some((rgb, _)) = find_attr(attrs, b"highlight_bg").and_then(parse_rgba_hex) {
                spec.cat_highlight_bg = rgb;
            }
            spec.cat_count += 1;
        } else if ascii_eq_ignore_case(name, b"AppIconGrid") {
            if let Some((rgb, a)) = find_attr(attrs, b"hover_rgba").and_then(parse_rgba_hex) {
                spec.hover_rgba = rgb;
                spec.hover_alpha = a;
            }
        } else if ascii_eq_ignore_case(name, b"LauncherFooter") {
            if let Some(v) = find_attr(attrs, b"height").and_then(parse_i32_ascii) {
                spec.footer_h = v.clamp(36, 60);
            }
            if let Some((rgb, a)) = find_attr(attrs, b"bg_rgba").and_then(parse_rgba_hex) {
                spec.footer_bg = rgb;
                spec.footer_alpha = a;
            }
            if let Some((rgb, _)) = find_attr(attrs, b"border_top").and_then(parse_rgba_hex) {
                spec.footer_border = rgb;
            }
        } else if ascii_eq_ignore_case(name, b"BottomTaskbar") {
            if let Some(v) = find_attr(attrs, b"height").and_then(parse_i32_ascii) {
                spec.taskbar_h = v.clamp(36, 56);
            }
            if let Some((rgb, a)) = find_attr(attrs, b"bg_rgba").and_then(parse_rgba_hex) {
                spec.taskbar_bg = rgb;
                spec.taskbar_alpha = a;
            }
            if let Some((rgb, a)) = find_attr(attrs, b"top_highlight_3d").and_then(parse_rgba_hex) {
                spec.taskbar_highlight = rgb;
                spec.taskbar_highlight_alpha = a;
            }
            if let Some(v) = find_attr(attrs, b"elevation_3d").and_then(parse_u64_ascii) {
                spec.taskbar_elevation = v.min(24) as u8;
            }
        } else if ascii_eq_ignore_case(name, b"TaskbarPinnedApps") {
            if let Some((rgb, _)) = find_attr(attrs, b"active_underline").and_then(parse_rgba_hex) {
                spec.active_underline = rgb;
            }
        }
    }
    spec
}
