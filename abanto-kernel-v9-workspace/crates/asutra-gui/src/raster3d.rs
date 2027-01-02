#![deny(unsafe_op_in_unsafe_fn)]

//! Zero-Heap 3D Software Rasterizer for `asutra-gui.aui` (`AbantoPlasma3D`).
//!
//! Pure `#![no_std]`, zero heap allocation, zero floating-point math, zero SIMD,
//! zero direct MMIO or syscalls. Renders strictly into the capability-granted
//! 32-bpp ARGB/BGRA `FbInfo` linear framebuffer supplied across `abanto-abi`:
//! - Multi-layer soft 3D drop shadows (`elevation_3d`)
//! - Alpha-blended frosted glassmorphism panels with `1px` specular top highlights
//! - Beveled 3D gradient icon tiles with hover glow
//! - Crisp multi-shape 3D vector icons (Terminal, Browser, Settings, File Manager,
//!   System Monitor, Code Editor, App Store, Power, Tray, Category glyphs)
//! - Twilight Lantern 3D wallpaper with vignette & horizon depth
//! - Shadow-backed crisp bitmap text rendering

use crate::core_util::{blend_argb, lerp_argb};
use crate::font8x8;
use crate::layout::Rect;
use abanto_abi::FbInfo;

#[inline]
fn argb_to_fb(fb: &FbInfo, color: u32) -> u32 {
    let r = (color >> 16) & 0xFF;
    let g = (color >> 8) & 0xFF;
    let b = color & 0xFF;
    let fmt = fb.pixel_format;
    if fmt == 0 {
        (b << 16) | (g << 8) | r
    } else if (fmt & 0x8000_0000) != 0 {
        let rs = (fmt >> 16) & 0x1F;
        let gs = (fmt >> 8) & 0x1F;
        let bs = fmt & 0x1F;
        (r << rs) | (g << gs) | (b << bs)
    } else {
        color & 0x00FF_FFFF
    }
}

#[inline]
fn fb_to_argb(fb: &FbInfo, raw: u32) -> u32 {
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
pub fn blend_px(fb: &FbInfo, x: i32, y: i32, color: u32, alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 || (x as u32) >= fb.width || (y as u32) >= fb.height {
        return;
    }
    let idx = (y as usize)
        .saturating_mul(fb.stride_pixels as usize)
        .saturating_add(x as usize);
    let max_px = (fb.size_bytes / 4) as usize;
    if idx >= max_px {
        return;
    }
    let base = fb.phys_addr as *mut u32;
    let out = if alpha == 255 {
        color | 0xFF00_0000
    } else {
        // SAFETY: Strictly bounded by `max_px` derived from kernel-granted `fb.size_bytes`.
        let dst = fb_to_argb(fb, unsafe { core::ptr::read_volatile(base.add(idx)) });
        blend_argb(dst, color, alpha)
    };
    // SAFETY: Strictly bounded by `max_px`.
    unsafe { core::ptr::write_volatile(base.add(idx), argb_to_fb(fb, out)) };
}

#[inline]
fn corner_coverage(px: i32, py: i32, r: Rect, rad: i32) -> u8 {
    if rad <= 0 {
        return 255;
    }
    let dx = if px < r.x + rad {
        (r.x + rad - 1) - px
    } else if px >= r.right() - rad {
        px - (r.right() - rad)
    } else {
        0
    };
    let dy = if py < r.y + rad {
        (r.y + rad - 1) - py
    } else if py >= r.bottom() - rad {
        py - (r.bottom() - rad)
    } else {
        0
    };
    if dx == 0 || dy == 0 {
        return 255;
    }
    // 4x sub-pixel smooth corner SDF coverage (integer-only).
    let d2 = dx * dx + dy * dy;
    let r2 = rad * rad;
    let outer2 = (rad + 1) * (rad + 1);
    if d2 <= (rad - 1) * (rad - 1) {
        255
    } else if d2 >= outer2 {
        0
    } else if d2 <= r2 {
        200
    } else {
        84
    }
}

/// Multi-layer soft alpha-blended 3D drop shadow under floating panels, shortcuts, and tiles.
pub fn draw_shadow_3d(fb: &FbInfo, r: Rect, radius: u8, elevation: u8) {
    if elevation == 0 || r.w <= 0 || r.h <= 0 {
        return;
    }
    let layers = (elevation as i32 / 4).clamp(2, 6);
    let mut l = layers;
    while l >= 1 {
        let spread = l * 2;
        let off_y = (l * 3) / 2;
        let sr = Rect::new(r.x - spread, r.y + off_y - spread / 2, r.w + spread * 2, r.h + spread + off_y / 2);
        let alpha = ((26 * (layers - l + 1)) / layers).clamp(4, 34) as u8;
        let rad = (radius as i32 + spread / 2).min(24);
        let x0 = sr.x.max(0);
        let y0 = sr.y.max(0);
        let x1 = sr.right().min(fb.width as i32);
        let y1 = sr.bottom().min(fb.height as i32);
        let mut y = y0;
        while y < y1 {
            let mut x = x0;
            while x < x1 {
                // Skip interior occluded by the opaque panel itself on deeper layers.
                if x < r.x || x >= r.right() || y < r.y || y >= r.bottom() {
                    let cov = corner_coverage(x, y, sr, rad);
                    if cov > 0 {
                        let a = ((alpha as u32 * cov as u32) / 255) as u8;
                        blend_px(fb, x, y, 0xFF00_0000, a);
                    }
                }
                x += 1;
            }
            y += 1;
        }
        l -= 1;
    }
}

/// Soft vertical gradient rounded rectangle with optional 1px top specular bevel.
pub fn fill_rounded_grad(
    fb: &FbInfo,
    r: Rect,
    radius: u8,
    top_rgb: u32,
    bot_rgb: u32,
    alpha: u8,
) {
    if r.w <= 0 || r.h <= 0 || alpha == 0 {
        return;
    }
    let rad = (radius as i32).min(r.w / 2).min(r.h / 2).max(0);
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(fb.width as i32);
    let y1 = r.bottom().min(fb.height as i32);
    let den = (r.h - 1).max(1);
    let mut y = y0;
    while y < y1 {
        let col = lerp_argb(top_rgb, bot_rgb, y - r.y, den);
        let mut x = x0;
        while x < x1 {
            let cov = corner_coverage(x, y, r, rad);
            if cov > 0 {
                let a = ((alpha as u32 * cov as u32) / 255) as u8;
                blend_px(fb, x, y, col, a);
            }
            x += 1;
        }
        y += 1;
    }
}

/// Rounded alpha-blended border stroke (anti-aliased 4x corner SDF).
pub fn stroke_rounded_rect(fb: &FbInfo, r: Rect, radius: u8, color: u32, alpha: u8) {
    if r.w < 2 || r.h < 2 || alpha == 0 {
        return;
    }
    let rad = (radius as i32).min(r.w / 2).min(r.h / 2).max(0);
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(fb.width as i32);
    let y1 = r.bottom().min(fb.height as i32);
    let inner = Rect::new(r.x + 1, r.y + 1, (r.w - 2).max(0), (r.h - 2).max(0));
    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            let outer_cov = corner_coverage(x, y, r, rad);
            if outer_cov > 0 {
                let inner_cov = if inner.contains(x, y) {
                    corner_coverage(x, y, inner, (rad - 1).max(0))
                } else {
                    0
                };
                if outer_cov > inner_cov {
                    let edge = outer_cov - inner_cov;
                    let a = ((alpha as u32 * edge as u32) / 255) as u8;
                    blend_px(fb, x, y, color, a);
                }
            }
            x += 1;
        }
        y += 1;
    }
}

/// Alpha-blended frosted glass panel with subtle vertical sheen, 3D border,
/// 1px specular top edge highlight (`#FFFFFF25`), and multi-layer drop shadow.
pub fn fill_glass_panel_3d(
    fb: &FbInfo,
    r: Rect,
    radius: u8,
    bg_rgb: u32,
    bg_alpha: u8,
    border_rgb: u32,
    border_alpha: u8,
    top_hi_rgb: u32,
    top_hi_alpha: u8,
    elevation: u8,
) {
    if elevation > 0 {
        draw_shadow_3d(fb, r, radius, elevation);
    }
    let top_col = lerp_argb(bg_rgb, 0xFF33_4155, 22, 255);
    let bot_col = lerp_argb(bg_rgb, 0xFF09_0D14, 34, 255);
    fill_rounded_grad(fb, r, radius, top_col, bot_col, bg_alpha);
    stroke_rounded_rect(fb, r, radius, border_rgb, border_alpha);
    if top_hi_alpha > 0 && r.w > 8 {
        let pad = (radius as i32).min(r.w / 3);
        let mut x = r.x + pad;
        let x_end = r.right() - pad;
        while x < x_end {
            blend_px(fb, x, r.y + 1, top_hi_rgb, top_hi_alpha);
            x += 1;
        }
    }
}

/// 3D beveled gradient tile with specular top bevel and optional hover highlight.
pub fn fill_beveled_tile_3d(
    fb: &FbInfo,
    r: Rect,
    radius: u8,
    top_rgb: u32,
    bot_rgb: u32,
    border_rgb: u32,
    alpha: u8,
    hovered: bool,
) {
    draw_shadow_3d(fb, r, radius, if hovered { 10 } else { 6 });
    let t = if hovered {
        lerp_argb(top_rgb, 0xFFFF_FFFF, 28, 255)
    } else {
        top_rgb
    };
    let b = if hovered {
        lerp_argb(bot_rgb, 0xFFFF_FFFF, 12, 255)
    } else {
        bot_rgb
    };
    fill_rounded_grad(fb, r, radius, t, b, alpha);
    stroke_rounded_rect(fb, r, radius, border_rgb, if hovered { 210 } else { 140 });
    // Specular 1px top highlight and shaded bottom lip for crisp 3D bevel depth.
    let pad = (radius as i32).max(2).min(r.w / 3);
    let mut x = r.x + pad;
    let x_end = r.right() - pad;
    while x < x_end {
        blend_px(fb, x, r.y + 1, 0xFFFF_FFFF, if hovered { 110 } else { 68 });
        blend_px(fb, x, r.bottom() - 2, 0xFF00_0000, 92);
        x += 1;
    }
}

/// Anti-aliased filled circle using integer 2x sub-pixel radial SDF.
pub fn fill_circle_aa(fb: &FbInfo, cx: i32, cy: i32, rad: i32, color: u32, alpha: u8) {
    if rad <= 0 || alpha == 0 {
        return;
    }
    let y0 = (cy - rad - 1).max(0);
    let y1 = (cy + rad + 1).min(fb.height as i32 - 1);
    let x0 = (cx - rad - 1).max(0);
    let x1 = (cx + rad + 1).min(fb.width as i32 - 1);
    let inner2 = (rad - 1).max(0) * (rad - 1).max(0);
    let rad2 = rad * rad;
    let outer2 = (rad + 1) * (rad + 1);
    let mut y = y0;
    while y <= y1 {
        let dy = y - cy;
        let mut x = x0;
        while x <= x1 {
            let dx = x - cx;
            let d2 = dx * dx + dy * dy;
            if d2 <= inner2 {
                blend_px(fb, x, y, color, alpha);
            } else if d2 <= rad2 {
                blend_px(fb, x, y, color, ((alpha as u32 * 195) / 255) as u8);
            } else if d2 < outer2 {
                blend_px(fb, x, y, color, ((alpha as u32 * 72) / 255) as u8);
            }
            x += 1;
        }
        y += 1;
    }
}

/// Crisp twilight lantern 3D wallpaper with glowing radial orbs, layered hills, and vignette.
pub fn draw_twilight_wallpaper_3d(
    fb: &FbInfo,
    top_rgb: u32,
    mid_rgb: u32,
    bot_rgb: u32,
    vignette: bool,
) {
    let w = fb.width as i32;
    let h = fb.height as i32;
    if w <= 0 || h <= 0 {
        return;
    }
    let max_px = (fb.size_bytes / 4) as usize;
    let base = fb.phys_addr as *mut u32;
    let half_h = (h / 2).max(1);
    let horizon = (h * 72) / 100;

    // Lantern focal points (right-center warm glow + left-top cool aurora)
    let orb1_x = (w * 74) / 100;
    let orb1_y = (h * 40) / 100;
    let orb2_x = (w * 28) / 100;
    let orb2_y = (h * 26) / 100;
    let orb1_r2 = ((h / 3).max(40)) * ((h / 3).max(40));
    let orb2_r2 = ((h / 2).max(60)) * ((h / 2).max(60));
    let cx = w / 2;
    let cy = h / 2;
    let max_d2 = (cx * cx + cy * cy).max(1);

    let mut y = 0i32;
    while y < h {
        let base_col = if y < half_h {
            lerp_argb(top_rgb, mid_rgb, y, half_h)
        } else {
            lerp_argb(mid_rgb, bot_rgb, y - half_h, (h - half_h).max(1))
        };
        let row_off = (y as usize).saturating_mul(fb.stride_pixels as usize);
        let dy1 = y - orb1_y;
        let dy2 = y - orb2_y;
        let dyc = y - cy;
        let mut x = 0i32;
        while x < w {
            let mut col = base_col;
            // Subtle warm lantern atmospheric bloom
            let dx1 = x - orb1_x;
            let d1 = dx1 * dx1 + dy1 * dy1;
            if d1 < orb1_r2 {
                let s = ((orb1_r2 - d1) as i64 * 96) / orb1_r2 as i64;
                col = lerp_argb(col, 0xFFF5_9E0B, s as i32, 255);
            }
            // Subtle cyan/indigo ambient aurora bloom
            let dx2 = x - orb2_x;
            let d2 = dx2 * dx2 + dy2 * dy2;
            if d2 < orb2_r2 {
                let s = ((orb2_r2 - d2) as i64 * 62) / orb2_r2 as i64;
                col = lerp_argb(col, 0xFF38_BDF8, s as i32, 255);
            }
            // Layered 3D silhouette hills near horizon
            let wave1 = horizon + ((x / 18) & 15) - 7 + ((x * 3 / 50) & 7);
            if y > wave1 {
                col = lerp_argb(col, 0xFF0A_1220, 145, 255);
            }
            let wave2 = horizon + 28 + (((x + 40) / 24) & 15) - 8;
            if y > wave2 {
                col = lerp_argb(col, 0xFF06_0911, 200, 255);
            }
            // Crisp vignette shading around corners
            if vignette {
                let dxc = x - cx;
                let dc = dxc * dxc + dyc * dyc;
                let v = ((dc as i64 * 108) / max_d2 as i64).clamp(0, 110) as i32;
                if v > 12 {
                    col = lerp_argb(col, 0xFF02_0409, v, 255);
                }
            }
            let idx = row_off.saturating_add(x as usize);
            if idx < max_px {
                // SAFETY: Strictly bounded by `max_px`.
                unsafe { core::ptr::write_volatile(base.add(idx), argb_to_fb(fb, col)) };
            }
            x += 1;
        }
        y += 1;
    }

    // Crisp suspended glowing lantern cores
    let lx = orb1_x;
    let ly = orb1_y;
    fill_circle_aa(fb, lx, ly, 26, 0xFFF5_9E0B, 42);
    fill_circle_aa(fb, lx, ly, 16, 0xFFFB_BF24, 96);
    fill_circle_aa(fb, lx, ly, 9, 0xFFFE_F3C7, 196);
    let mut sx = 0i32;
    while sx < 14 {
        let px = (lx - 180 + sx * 37) % w;
        let py = (36 + sx * 29) % ((h * 58) / 100).max(60);
        fill_circle_aa(fb, px.max(8), py.max(8), if sx % 4 == 0 { 2 } else { 1 }, 0xFFE0_F2FE, 150);
        sx += 1;
    }
}

/// Shadow-backed readable bitmap text clipped to `max_w` pixels.
pub fn draw_text_shadow(
    fb: &FbInfo,
    x: i32,
    y: i32,
    max_w: i32,
    text: &[u8],
    fg: u32,
    shadow_alpha: u8,
) {
    if max_w < 8 {
        return;
    }
    let max_chars = (max_w / 8) as usize;
    let mut i = 0usize;
    while i < text.len() && i < max_chars {
        let glyph = font8x8::glyph_8x8(text[i]);
        let gx = x + (i as i32) * 8;
        let mut row = 0usize;
        while row < 8 {
            let bits = glyph[row];
            let mut col = 0usize;
            while col < 8 {
                if (bits & (1 << (7 - col))) != 0 {
                    if shadow_alpha > 0 {
                        blend_px(fb, gx + col as i32 + 1, y + row as i32 + 1, 0xFF00_0000, shadow_alpha);
                    }
                    blend_px(fb, gx + col as i32, y + row as i32, fg, 255);
                }
                col += 1;
            }
            row += 1;
        }
        i += 1;
    }
}

/// Centered shadow-backed text inside `bounds`.
pub fn draw_centered_text_shadow(fb: &FbInfo, bounds: Rect, y: i32, text: &[u8], fg: u32, shadow_alpha: u8) {
    let max_chars = ((bounds.w - 4).max(0) / 8) as usize;
    let vis_len = text.len().min(max_chars);
    let tx = bounds.x + ((bounds.w - (vis_len as i32) * 8) / 2).max(2);
    draw_text_shadow(fb, tx, y, (vis_len as i32) * 8 + 4, &text[..vis_len], fg, shadow_alpha);
}

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum Icon3dKind {
    AbantoLogo = 0,
    Terminal = 1,
    Firefox = 2,
    Brave = 3,
    CodeEditor = 4,
    AppStore = 5,
    FileManager = 6,
    SysMonitor = 7,
    Settings = 8,
    DocText = 9,
    YouTube = 10,
    Trash = 11,
    Overview3d = 12,
    ThemePalette = 13,
    AutoTile = 14,
    ShellMode = 15,
    DocsHelp = 16,
    Star = 17,
    Grid = 18,
    Code = 19,
    Play = 20,
    Office = 21,
    Wrench = 22,
    Help = 23,
    Compass = 24,
    Moon = 25,
    Refresh = 26,
    Power = 27,
    Exit = 28,
    Usb = 29,
    Wifi = 30,
    Speaker = 31,
    Pin = 32,
}

impl Icon3dKind {
    pub fn from_name(name: &[u8]) -> Self {
        if name == b"abanto_logo_3d" || name == b"abanto_gear_3d" {
            Self::AbantoLogo
        } else if name == b"tilix_3d" || name == b"konsole_3d" {
            Self::Terminal
        } else if name == b"firefox_3d" || name == b"globe_3d" {
            Self::Firefox
        } else if name == b"brave_3d" {
            Self::Brave
        } else if name == b"vscode_3d" || name == b"code_3d" {
            Self::CodeEditor
        } else if name == b"discover_3d" {
            Self::AppStore
        } else if name == b"dolphin_3d" || name == b"folder_3d" {
            Self::FileManager
        } else if name == b"sysmon_3d" || name == b"monitor_3d" {
            Self::SysMonitor
        } else if name == b"settings_3d" || name == b"gear_3d" {
            Self::Settings
        } else if name == b"doc_text_3d" {
            Self::DocText
        } else if name == b"youtube_red_3d" {
            Self::YouTube
        } else if name == b"star_blue_3d" {
            Self::Star
        } else if name == b"grid_3d" || name == b"grid_blue_3d" {
            Self::Grid
        } else if name == b"palette_3d" {
            Self::ThemePalette
        } else if name == b"play_3d" {
            Self::Play
        } else if name == b"office_3d" {
            Self::Office
        } else if name == b"wrench_3d" {
            Self::Wrench
        } else if name == b"help_3d" {
            Self::Help
        } else if name == b"compass_3d" {
            Self::Compass
        } else if name == b"moon_3d" {
            Self::Moon
        } else if name == b"refresh_3d" {
            Self::Refresh
        } else if name == b"power_red_3d" {
            Self::Power
        } else if name == b"exit_3d" {
            Self::Exit
        } else if name == b"usb_3d" {
            Self::Usb
        } else if name == b"wifi_3d" {
            Self::Wifi
        } else if name == b"speaker_3d" {
            Self::Speaker
        } else if name == b"pin_3d" {
            Self::Pin
        } else {
            Self::Grid
        }
    }
}

/// Crisp multi-shape gradient-shaded 3D vector icon painter inside `r`.
pub fn draw_icon_3d(fb: &FbInfo, r: Rect, kind: Icon3dKind, fg: u32, accent: u32) {
    let cx = r.x + r.w / 2;
    let cy = r.y + r.h / 2;
    let s = r.w.min(r.h);
    if s < 10 {
        return;
    }

    match kind {
        Icon3dKind::AbantoLogo => {
            fill_circle_aa(fb, cx, cy, s / 2 - 2, 0xFF1E_3A8A, 235);
            fill_circle_aa(fb, cx, cy - 1, s / 2 - 4, 0xFF38_BDF8, 220);
            fill_circle_aa(fb, cx, cy, s / 4, 0xFF0F_172A, 240);
            // 4 beveled gear teeth accents
            let d = (s / 2 - 4).max(4);
            fill_rounded_grad(fb, Rect::new(cx - 2, cy - d, 4, 5), 1, 0xFFE0_F2FE, 0xFF38_BDF8, 255);
            fill_rounded_grad(fb, Rect::new(cx - 2, cy + d - 5, 4, 5), 1, 0xFFE0_F2FE, 0xFF38_BDF8, 255);
            fill_rounded_grad(fb, Rect::new(cx - d, cy - 2, 5, 4), 1, 0xFFE0_F2FE, 0xFF38_BDF8, 255);
            fill_rounded_grad(fb, Rect::new(cx + d - 5, cy - 2, 5, 4), 1, 0xFFE0_F2FE, 0xFF38_BDF8, 255);
        }
        Icon3dKind::Terminal => {
            let box_r = Rect::new(r.x + 2, r.y + 4, r.w - 4, r.h - 8);
            fill_beveled_tile_3d(fb, box_r, 5, 0xFF1E_293B, 0xFF0B_1018, 0xFF10_B981, 250, false);
            // Title bar sheen
            fill_rounded_grad(fb, Rect::new(box_r.x + 2, box_r.y + 2, box_r.w - 4, 6), 2, 0xFF33_4155, 0xFF1E_293B, 255);
            fill_circle_aa(fb, box_r.x + 7, box_r.y + 5, 2, 0xFFEF_4444, 255);
            fill_circle_aa(fb, box_r.x + 13, box_r.y + 5, 2, 0xFF10_B981, 255);
            // Crisp `>_` prompt
            draw_text_shadow(fb, box_r.x + 7, cy - 2, box_r.w - 10, b">_", 0xFF34_D399, 180);
        }
        Icon3dKind::Firefox => {
            let rad = (s / 2 - 3).max(5);
            fill_circle_aa(fb, cx, cy, rad, 0xFF1D_4ED8, 255);
            fill_circle_aa(fb, cx - 2, cy - 2, rad - 2, 0xFFEA_580C, 225);
            fill_circle_aa(fb, cx + 1, cy - 1, rad - 4, 0xFFFB_923C, 235);
            fill_circle_aa(fb, cx - 1, cy + 2, rad / 2, 0xFF0E_A5E9, 255);
            fill_circle_aa(fb, cx + 3, cy - 4, (rad / 3).max(2), 0xFFFD_E047, 230);
        }
        Icon3dKind::Brave => {
            let sh = Rect::new(r.x + 5, r.y + 3, r.w - 10, r.h - 6);
            fill_beveled_tile_3d(fb, sh, 8, 0xFFFB_923C, 0xFFDC_2626, 0xFFFE_D7AA, 255, false);
            fill_rounded_grad(fb, Rect::new(cx - 6, cy - 6, 12, 12), 4, 0xFFFF_FFFF, 0xFFFEE2E2, 235);
            fill_circle_aa(fb, cx, cy - 1, 3, 0xFFEA_580C, 255);
        }
        Icon3dKind::FileManager => {
            let tab = Rect::new(r.x + 4, r.y + 8, (r.w * 42) / 100, 8);
            fill_rounded_grad(fb, tab, 3, 0xFF60_A5FA, 0xFF25_63EB, 255);
            let body = Rect::new(r.x + 3, r.y + 12, r.w - 6, r.h - 17);
            fill_beveled_tile_3d(fb, body, 5, 0xFF3B_82F6, 0xFF1D_4ED8, 0xFF93_C5FD, 255, false);
            fill_rounded_grad(fb, Rect::new(body.x + 4, body.y + 5, body.w - 8, 4), 2, 0xFFBF_DBFE, 0xFF60_A5FA, 190);
        }
        Icon3dKind::Settings => {
            let rad = (s / 2 - 4).max(5);
            fill_circle_aa(fb, cx, cy, rad, 0xFF0F_766E, 255);
            fill_circle_aa(fb, cx, cy, rad - 2, 0xFF2D_D4BF, 235);
            fill_circle_aa(fb, cx, cy, rad / 2, 0xFF11_1827, 255);
            fill_circle_aa(fb, cx, cy, rad / 4 + 1, 0xFF99_F6E4, 220);
            let d = (rad - 1).max(3);
            fill_rounded_grad(fb, Rect::new(cx - 3, cy - d - 2, 6, 6), 1, 0xFF99_F6E4, 0xFF0D_9488, 255);
            fill_rounded_grad(fb, Rect::new(cx - 3, cy + d - 4, 6, 6), 1, 0xFF99_F6E4, 0xFF0D_9488, 255);
            fill_rounded_grad(fb, Rect::new(cx - d - 2, cy - 3, 6, 6), 1, 0xFF99_F6E4, 0xFF0D_9488, 255);
            fill_rounded_grad(fb, Rect::new(cx + d - 4, cy - 3, 6, 6), 1, 0xFF99_F6E4, 0xFF0D_9488, 255);
        }
        Icon3dKind::SysMonitor => {
            let scr = Rect::new(r.x + 2, r.y + 4, r.w - 4, r.h - 12);
            fill_beveled_tile_3d(fb, scr, 4, 0xFF0F_172A, 0xFF02_0617, 0xFF38_BDF8, 255, false);
            // Live-style crisp telemetry waveform bars
            let heights = [6, 12, 8, 16, 11, 18, 9];
            let bw = ((scr.w - 10) / 7).max(2);
            let mut bi = 0usize;
            while bi < 7 {
                let bh = (heights[bi] * (scr.h - 6)) / 22;
                let bx = scr.x + 5 + (bi as i32) * bw;
                let by = scr.bottom() - 3 - bh;
                let c = if bi == 5 { 0xFF34_D399 } else { 0xFF38_BDF8 };
                fill_rounded_grad(fb, Rect::new(bx, by, (bw - 1).max(1), bh), 1, c, 0xFF03_69A1, 255);
                bi += 1;
            }
            fill_rounded_grad(fb, Rect::new(cx - 8, scr.bottom() + 1, 16, 4), 1, 0xFF94_A3B8, 0xFF47_5569, 255);
        }
        Icon3dKind::CodeEditor | Icon3dKind::Code => {
            fill_beveled_tile_3d(fb, Rect::new(r.x + 3, r.y + 3, r.w - 6, r.h - 6), 6, 0xFF1E_3A8A, 0xFF0F_172A, 0xFF38_BDF8, 245, false);
            draw_text_shadow(fb, cx - 10, cy - 4, 24, b"</>", 0xFF38_BDF8, 160);
        }
        Icon3dKind::AppStore => {
            let bag = Rect::new(r.x + 4, r.y + 9, r.w - 8, r.h - 12);
            fill_beveled_tile_3d(fb, bag, 5, 0xFF10_B981, 0xFF04_7857, 0xFF6E_E7B7, 255, false);
            stroke_rounded_rect(fb, Rect::new(cx - 6, r.y + 3, 12, 10), 4, 0xFFA7_F3D0, 240);
            draw_text_shadow(fb, cx - 4, cy + 1, 12, b"A", 0xFFFF_FFFF, 150);
        }
        Icon3dKind::DocText => {
            let pg = Rect::new(r.x + 6, r.y + 3, r.w - 12, r.h - 6);
            fill_beveled_tile_3d(fb, pg, 4, 0xFFF8_FAFC, 0xFFCB_D5E1, 0xFF64_748B, 255, false);
            let mut li = 0i32;
            while li < 4 {
                let lw = if li == 3 { pg.w - 14 } else { pg.w - 8 };
                let lc = if li == 0 { 0xFF3B_82F6 } else { 0xFF47_5569 };
                fill_rounded_grad(fb, Rect::new(pg.x + 4, pg.y + 7 + li * 6, lw, 2), 1, lc, lc, 220);
                li += 1;
            }
        }
        Icon3dKind::YouTube => {
            let btn = Rect::new(r.x + 2, r.y + 7, r.w - 4, r.h - 14);
            fill_beveled_tile_3d(fb, btn, 7, 0xFFEF_4444, 0xFF99_1B1B, 0xFFFCA5A5, 255, false);
            let mut dx = 0i32;
            while dx < 8 {
                let half = (7 - dx) / 2;
                let mut dy = -half;
                while dy <= half {
                    blend_px(fb, cx - 3 + dx, cy + dy, 0xFFFF_FFFF, 255);
                    dy += 1;
                }
                dx += 1;
            }
        }
        Icon3dKind::Trash => {
            let bin = Rect::new(r.x + 6, r.y + 9, r.w - 12, r.h - 13);
            fill_beveled_tile_3d(fb, bin, 4, 0xFF8B_5CF6, 0xFF4C_1D95, 0xFFC4_B5FD, 245, false);
            fill_rounded_grad(fb, Rect::new(r.x + 4, r.y + 6, r.w - 8, 4), 2, 0xFFC4_B5FD, 0xFF7C_3AED, 255);
        }
        Icon3dKind::Overview3d => {
            let cw = (r.w - 10) / 2;
            let ch = (r.h - 10) / 2;
            fill_beveled_tile_3d(fb, Rect::new(r.x + 3, r.y + 3, cw, ch), 3, 0xFF38_BDF8, 0xFF03_69A1, 0xFFBA_E6FD, 250, false);
            fill_beveled_tile_3d(fb, Rect::new(r.x + 7 + cw, r.y + 3, cw, ch), 3, 0xFF81_8CF8, 0xFF43_38CA, 0xFFC7_D2FE, 250, false);
            fill_beveled_tile_3d(fb, Rect::new(r.x + 3, r.y + 7 + ch, cw, ch), 3, 0xFF34_D399, 0xFF04_7857, 0xFFA7_F3D0, 250, false);
            fill_beveled_tile_3d(fb, Rect::new(r.x + 7 + cw, r.y + 7 + ch, cw, ch), 3, 0xFFFB_BF24, 0xFFB4_5309, 0xFFFD_E68A, 250, false);
        }
        Icon3dKind::ThemePalette => {
            fill_circle_aa(fb, cx, cy, (s / 2 - 3).max(4), 0xFF4C_1D95, 245);
            fill_circle_aa(fb, cx - 4, cy - 3, 3, 0xFFF4_72B6, 255);
            fill_circle_aa(fb, cx + 4, cy - 3, 3, 0xFF38_BDF8, 255);
            fill_circle_aa(fb, cx - 3, cy + 4, 3, 0xFF34_D399, 255);
            fill_circle_aa(fb, cx + 4, cy + 3, 3, 0xFFFB_BF24, 255);
        }
        Icon3dKind::AutoTile => {
            fill_rounded_grad(fb, Rect::new(r.x + 3, r.y + 3, (r.w / 2) - 4, r.h - 6), 3, 0xFF34_D399, 0xFF05_9669, 255);
            fill_rounded_grad(fb, Rect::new(cx + 1, r.y + 3, (r.w / 2) - 4, (r.h / 2) - 4), 3, 0xFF38_BDF8, 0xFF02_84C7, 255);
            fill_rounded_grad(fb, Rect::new(cx + 1, cy + 1, (r.w / 2) - 4, (r.h / 2) - 4), 3, 0xFF81_8CF8, 0xFF4F_46E5, 255);
        }
        Icon3dKind::ShellMode => {
            fill_beveled_tile_3d(fb, Rect::new(r.x + 2, r.y + 5, r.w - 4, r.h - 10), 4, 0xFF1E_3A8A, 0xFF0F_172A, 0xFF38_BDF8, 250, false);
            fill_rounded_grad(fb, Rect::new(r.x + 4, r.bottom() - 10, r.w - 8, 4), 2, 0xFF38_BDF8, 0xFF0E_A5E9, 255);
        }
        Icon3dKind::DocsHelp | Icon3dKind::Help => {
            fill_circle_aa(fb, cx, cy, (s / 2 - 2).max(4), accent, 235);
            draw_text_shadow(fb, cx - 3, cy - 4, 12, b"?", fg, 140);
        }
        Icon3dKind::Star => {
            fill_circle_aa(fb, cx, cy, (s / 2 - 2).max(3), 0xFF38_BDF8, 220);
            fill_circle_aa(fb, cx, cy, (s / 4).max(2), 0xFFE0_F2FE, 255);
        }
        Icon3dKind::Grid => {
            let cw = ((s - 6) / 2).max(3);
            fill_rounded_grad(fb, Rect::new(cx - cw - 1, cy - cw - 1, cw, cw), 1, accent, accent, 240);
            fill_rounded_grad(fb, Rect::new(cx + 1, cy - cw - 1, cw, cw), 1, fg, accent, 220);
            fill_rounded_grad(fb, Rect::new(cx - cw - 1, cy + 1, cw, cw), 1, fg, accent, 220);
            fill_rounded_grad(fb, Rect::new(cx + 1, cy + 1, cw, cw), 1, accent, accent, 240);
        }
        Icon3dKind::Play => {
            fill_circle_aa(fb, cx, cy, (s / 2 - 2).max(4), 0xFF8B_5CF6, 230);
            draw_text_shadow(fb, cx - 3, cy - 4, 12, b">", 0xFFFF_FFFF, 120);
        }
        Icon3dKind::Office => {
            fill_rounded_grad(fb, Rect::new(cx - 5, cy - 6, 10, 12), 2, 0xFF3B_82F6, 0xFF1D_4ED8, 245);
            fill_rounded_grad(fb, Rect::new(cx - 3, cy - 3, 6, 2), 1, 0xFFE0_F2FE, 0xFFE0_F2FE, 230);
            fill_rounded_grad(fb, Rect::new(cx - 3, cy + 1, 6, 2), 1, 0xFFE0_F2FE, 0xFFE0_F2FE, 230);
        }
        Icon3dKind::Wrench => {
            fill_circle_aa(fb, cx, cy, (s / 2 - 2).max(4), 0xFF64_748B, 235);
            draw_text_shadow(fb, cx - 4, cy - 4, 12, b"T", 0xFFF8_FAFC, 120);
        }
        Icon3dKind::Compass => {
            fill_circle_aa(fb, cx, cy, (s / 2 - 2).max(4), 0xFF0E_A5E9, 230);
            fill_circle_aa(fb, cx, cy, (s / 4).max(2), 0xFFE0_F2FE, 240);
        }
        Icon3dKind::Moon => {
            fill_circle_aa(fb, cx, cy, 5, 0xFF38_BDF8, 255);
            fill_circle_aa(fb, cx + 2, cy - 2, 4, 0xFF14_171D, 255);
        }
        Icon3dKind::Refresh => {
            fill_circle_aa(fb, cx, cy, 5, 0xFFF5_9E0B, 240);
            fill_circle_aa(fb, cx, cy, 3, 0xFF14_171D, 255);
        }
        Icon3dKind::Power => {
            fill_circle_aa(fb, cx, cy, 5, 0xFFEF_4444, 245);
            fill_circle_aa(fb, cx, cy, 3, 0xFF14_171D, 255);
            fill_rounded_grad(fb, Rect::new(cx - 1, cy - 6, 2, 5), 1, 0xFFFCA5A5, 0xFFEF_4444, 255);
        }
        Icon3dKind::Exit => {
            stroke_rounded_rect(fb, Rect::new(cx - 4, cy - 5, 7, 10), 1, 0xFF94_A3B8, 240);
            fill_rounded_grad(fb, Rect::new(cx + 1, cy - 1, 5, 2), 1, 0xFFE2_E8F0, 0xFFE2_E8F0, 255);
        }
        Icon3dKind::Usb => {
            fill_rounded_grad(fb, Rect::new(cx - 1, cy - 5, 2, 10), 1, fg, accent, 255);
            fill_circle_aa(fb, cx, cy + 4, 2, accent, 255);
            fill_circle_aa(fb, cx - 3, cy - 2, 1, fg, 240);
            fill_circle_aa(fb, cx + 3, cy - 3, 1, fg, 240);
        }
        Icon3dKind::Wifi => {
            fill_circle_aa(fb, cx, cy + 3, 2, accent, 255);
            fill_rounded_grad(fb, Rect::new(cx - 4, cy - 1, 8, 2), 1, fg, fg, 220);
            fill_rounded_grad(fb, Rect::new(cx - 6, cy - 4, 12, 2), 1, accent, accent, 240);
        }
        Icon3dKind::Speaker => {
            fill_rounded_grad(fb, Rect::new(cx - 5, cy - 2, 4, 5), 1, fg, fg, 240);
            fill_rounded_grad(fb, Rect::new(cx - 1, cy - 4, 3, 9), 1, accent, accent, 255);
            fill_rounded_grad(fb, Rect::new(cx + 4, cy - 2, 2, 5), 1, accent, accent, 220);
        }
        Icon3dKind::Pin => {
            fill_circle_aa(fb, cx, cy - 2, 3, 0xFF94_A3B8, 240);
            fill_rounded_grad(fb, Rect::new(cx - 1, cy + 1, 2, 5), 1, 0xFFCB_D5E1, 0xFF64_748B, 255);
        }
    }
}
