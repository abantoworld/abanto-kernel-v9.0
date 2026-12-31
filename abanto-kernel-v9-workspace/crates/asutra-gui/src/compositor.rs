//! Zero-Heap 2D/3D Window Compositor with Optional Ray-Tracing Hook Interface.

use abanto_abi::FbInfo;
use core::cell::UnsafeCell;

pub const MAX_WINDOWS: usize = 16;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WindowSurface {
    pub id: u16,
    pub visible: u8,
    pub z_order: u8,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub depth_z: i32,
    pub accent_argb: u32,
}

impl WindowSurface {
    const fn empty() -> Self {
        Self { id: 0, visible: 0, z_order: 0, x: 0, y: 0, w: 0, h: 0, depth_z: 0, accent_argb: 0 }
    }
}

struct CompositorState {
    width: u32,
    height: u32,
    windows: [WindowSurface; MAX_WINDOWS],
}

struct SyncCompositor(UnsafeCell<CompositorState>);

// SAFETY: Owned exclusively by the Ring-3 GUI compositor thread.
unsafe impl Sync for SyncCompositor {}

static COMP: SyncCompositor = SyncCompositor(UnsafeCell::new(CompositorState {
    width: 0,
    height: 0,
    windows: [WindowSurface::empty(); MAX_WINDOWS],
}));

pub fn init(fb: &FbInfo) {
    // SAFETY: Single compositor thread.
    let st = unsafe { &mut *COMP.0.get() };
    st.width = fb.width;
    st.height = fb.height;
    st.windows[0] = WindowSurface {
        id: 1,
        visible: 1,
        z_order: 1,
        x: 64,
        y: 64,
        w: 640,
        h: 400,
        depth_z: 10,
        accent_argb: 0xFF00_B4D8,
    };
    st.windows[1] = WindowSurface {
        id: 2,
        visible: 1,
        z_order: 2,
        x: 180,
        y: 120,
        w: 520,
        h: 320,
        depth_z: 20,
        accent_argb: 0xFF10_B981,
    };
}

/// Renders visible windows directly into the dynamically granted framebuffer surface.
pub fn render_desktop_frame(fb: &FbInfo) {
    if fb.phys_addr == 0 || fb.width == 0 || fb.height == 0 || fb.stride_pixels == 0 {
        return;
    }
    let st = unsafe { &*COMP.0.get() };
    let base = fb.phys_addr as *mut u32;
    let max_px = (fb.size_bytes / 4) as usize;
    let mut w_idx = 0;
    while w_idx < MAX_WINDOWS {
        let win = st.windows[w_idx];
        if win.visible != 0 {
            let mut dy = 0u32;
            while dy < win.h {
                let py = win.y + dy as i32;
                if py >= 0 && (py as u32) < fb.height {
                    let mut dx = 0u32;
                    while dx < win.w {
                        let px = win.x + dx as i32;
                        if px >= 0 && (px as u32) < fb.width {
                            let idx = (py as usize) * (fb.stride_pixels as usize) + (px as usize);
                            if idx < max_px {
                                let color = if dy < 28 { win.accent_argb } else { 0xFF11_1827 };
                                // SAFETY: Bounded by `max_px` derived from `fb.size_bytes`.
                                unsafe { core::ptr::write_volatile(base.add(idx), color) };
                            }
                        }
                        dx += 1;
                    }
                }
                dy += 1;
            }
        }
        w_idx += 1;
    }
}
