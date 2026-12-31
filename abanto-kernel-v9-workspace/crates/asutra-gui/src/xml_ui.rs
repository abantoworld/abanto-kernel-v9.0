#![deny(unsafe_op_in_unsafe_fn)]

//! Zero-Copy Declarative XML UI & Theme Engine (`#![no_std]`, Zero-Heap) ported from v8.0.
//!
//! Parses `&[u8]` XML documents in-place with a fixed stack of depth `MAX_XML_STACK` (16).
//! Supported tags: `<asutra-desktop>`, `<theme>`, `<topbar>`, `<dock>`, `<window>`, `<row>`,
//! `<col>`, `<panel>`, `<button>`, `<label>`, `<progress>`.
//! Zero heap allocation, zero syscalls, zero floating-point math.

use crate::core_util::{ascii_eq_ignore_case, parse_hex_color, parse_i32_ascii, parse_u64_ascii, trim_ascii};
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
    bg: u32,
    fg: u32,
    border: u32,
    hover_bg: u32,
    pressed_bg: u32,
    alpha: u8,
    radius: u8,
    value: i32,
    max: i32,
    grad_top: u32,
    grad_mid: u32,
    grad_bot: u32,
    title: &'a [u8],
    text: &'a [u8],
    action: &'a [u8],
}

impl<'a> XmlAttrs<'a> {
    fn default_for(tag: XmlTagKind, theme: &XmlTheme) -> Self {
        let def_bg = match tag {
            XmlTagKind::Topbar => theme.topbar_bg,
            XmlTagKind::Dock => theme.dock_bg,
            XmlTagKind::Window => theme.window_bg,
            XmlTagKind::Button => 0xFF1B_3358,
            XmlTagKind::Panel => theme.window_body,
            XmlTagKind::Progress => 0xFF0F_172A,
            _ => theme.window_body,
        };
        Self {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            gap: 6,
            pad: 6,
            bg: def_bg,
            fg: theme.text_fg,
            border: theme.window_border_idle,
            hover_bg: theme.accent,
            pressed_bg: 0xFF02_84C7,
            alpha: theme.glass_alpha,
            radius: theme.default_radius.min(8),
            value: 0,
            max: 100,
            grad_top: theme.wallpaper_top,
            grad_mid: theme.wallpaper_mid,
            grad_bot: theme.wallpaper_bot,
            title: b"",
            text: b"",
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
        } else if ascii_eq_ignore_case(key, b"bg") {
            if let Some(c) = parse_hex_color(val) { self.bg = c; }
        } else if ascii_eq_ignore_case(key, b"fg") {
            if let Some(c) = parse_hex_color(val) { self.fg = c; }
        } else if ascii_eq_ignore_case(key, b"border") {
            if let Some(c) = parse_hex_color(val) { self.border = c; }
        } else if ascii_eq_ignore_case(key, b"hover_bg") {
            if let Some(c) = parse_hex_color(val) { self.hover_bg = c; }
        } else if ascii_eq_ignore_case(key, b"pressed_bg") {
            if let Some(c) = parse_hex_color(val) { self.pressed_bg = c; }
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

/// Parses the first `<theme .../>` element inside an XML document without allocation.
pub fn parse_theme_xml(xml: &[u8]) -> Option<XmlTheme> {
    let mut theme = XmlTheme::COSMIC_DEFAULT;
    let mut found = false;
    let mut i = 0usize;
    while i < xml.len() {
        let Some(rel) = xml[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        let lt = i + rel;
        let Some(end_rel) = xml[lt + 1..].iter().position(|&b| b == b'>') else {
            break;
        };
        let gt = lt + 1 + end_rel;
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
            theme.window_border = attrs.border;
            theme.topbar_bg = attrs.pressed_bg;
            theme.dock_bg = attrs.pressed_bg;
            theme.accent = attrs.hover_bg;
            theme.text_fg = attrs.fg;
            theme.default_radius = attrs.radius;
            theme.glass_alpha = attrs.alpha;
            found = true;
            break;
        }
    }
    if found { Some(theme) } else { None }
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
    let mut sp: usize = 0;
    stack[0] = LayoutFrame {
        tag: XmlTagKind::AsutraDesktop,
        rect: bounds,
        cursor_x: bounds.x + 6,
        cursor_y: bounds.y + 6,
        gap: 6,
        pad: 6,
    };
    sp = 1;

    let mut action_count = 0usize;
    let mut i = 0usize;
    while i < xml.len() {
        let Some(rel) = xml[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        let lt = i + rel;
        let Some(end_rel) = xml[lt + 1..].iter().position(|&b| b == b'>') else {
            break;
        };
        let gt = lt + 1 + end_rel;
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
