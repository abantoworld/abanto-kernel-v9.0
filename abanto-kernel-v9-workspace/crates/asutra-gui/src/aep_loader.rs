#![deny(unsafe_op_in_unsafe_fn)]

//! Independent Sandboxed `.aep` Application Package & Surface Loader (`AEP8` magic header).
//! Combines v9 `aep_loader.rs` manifest verification with v8.0 `surface_grant.rs` zero-copy
//! surface descriptor tracking. Zero direct syscalls (`sys_grant_map` removed) and zero
//! hardcoded virtual addresses: all surface pointers come strictly via `abanto-abi` grants.

use abanto_abi::{ieee_crc32, Aep8Header, CapPerm, AEP8_MAGIC};
use core::cell::UnsafeCell;

pub const MAX_APPS: usize = 8;
pub const MAX_AEP_SURFACES: usize = 8;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AepSurfaceSlot {
    pub active: bool,
    pub pid: u16,
    pub workspace: u8,
    pub dirty: u8,
    pub width: u32,
    pub height: u32,
    pub stride_px: u32,
    pub granted_caps: u32,
    pub header: Aep8Header,
    pub pixels_ptr: *const u32,
    pub pixel_count: usize,
}

// SAFETY: Managed strictly within single-owner GUI loader state; pointers are read-only
// capability-validated surface descriptors supplied by the host kernel via `abanto-abi`.
unsafe impl Sync for AepSurfaceSlot {}

impl AepSurfaceSlot {
    pub const fn empty() -> Self {
        Self {
            active: false,
            pid: 0,
            workspace: 0,
            dirty: 0,
            width: 0,
            height: 0,
            stride_px: 0,
            granted_caps: 0,
            header: empty_aep(),
            pixels_ptr: core::ptr::null(),
            pixel_count: 0,
        }
    }

    pub fn name_bytes(&self) -> &[u8] {
        let mut len = 0usize;
        while len < self.header.name.len() && self.header.name[len] != 0 {
            len += 1;
        }
        &self.header.name[..len]
    }
}

struct RegistryState {
    count: usize,
    apps: [Aep8Header; MAX_APPS],
    surfaces: [AepSurfaceSlot; MAX_AEP_SURFACES],
}

struct AppRegistry(UnsafeCell<RegistryState>);

// SAFETY: Managed exclusively by the GUI loader subsystem.
unsafe impl Sync for AppRegistry {}

pub const fn empty_aep() -> Aep8Header {
    Aep8Header {
        magic: [0; 4],
        abi_version: 0,
        required_caps: 0,
        stack_pages: 0,
        entry_offset: 0,
        code_size: 0,
        crc32: 0,
        name: [0; 28],
    }
}

static REGISTRY: AppRegistry = AppRegistry(UnsafeCell::new(RegistryState {
    count: 0,
    apps: [empty_aep(); MAX_APPS],
    surfaces: [AepSurfaceSlot::empty(); MAX_AEP_SURFACES],
}));

pub fn validate_package(hdr: &Aep8Header, granted_caps: u32) -> bool {
    hdr.magic == AEP8_MAGIC
        && hdr.abi_version == 8
        && (hdr.required_caps & granted_caps) == hdr.required_caps
}

pub fn validate_package_with_payload(hdr: &Aep8Header, payload: &[u8], granted_caps: u32) -> bool {
    if !validate_package(hdr, granted_caps) {
        return false;
    }
    if hdr.code_size == 0 {
        return true;
    }
    if (hdr.code_size as usize) > payload.len() {
        return false;
    }
    ieee_crc32(&payload[..hdr.code_size as usize]) == hdr.crc32
}

pub fn app_count() -> usize {
    // SAFETY: Single GUI loader owner.
    let st = unsafe { &*REGISTRY.0.get() };
    st.count
}

pub fn surface_slot(idx: usize) -> Option<AepSurfaceSlot> {
    if idx >= MAX_AEP_SURFACES {
        return None;
    }
    // SAFETY: Single GUI loader owner.
    let st = unsafe { &*REGISTRY.0.get() };
    if st.surfaces[idx].active {
        Some(st.surfaces[idx])
    } else {
        None
    }
}

/// Registers an externally granted zero-copy `AEP8` pixel surface after capability validation.
pub fn attach_surface(
    hdr: Aep8Header,
    pid: u16,
    workspace: u8,
    width: u32,
    height: u32,
    stride_px: u32,
    pixels_ptr: *const u32,
    pixel_count: usize,
    granted_caps: u32,
) -> Option<usize> {
    if !validate_package(&hdr, granted_caps) {
        return None;
    }
    if (granted_caps & CapPerm::FB_PRESENT) == 0 {
        return None;
    }
    // SAFETY: Single GUI loader owner.
    let st = unsafe { &mut *REGISTRY.0.get() };
    let mut i = 0usize;
    while i < MAX_AEP_SURFACES {
        if !st.surfaces[i].active {
            st.surfaces[i] = AepSurfaceSlot {
                active: true,
                pid,
                workspace,
                dirty: 1,
                width,
                height,
                stride_px,
                granted_caps,
                header: hdr,
                pixels_ptr,
                pixel_count,
            };
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Updates an existing `pid` surface slot or allocates a new zero-copy `AEP8` pixel surface.
pub fn attach_or_update_surface(
    pid: u16,
    workspace: u8,
    width: u32,
    height: u32,
    stride_px: u32,
    pixels_ptr: *const u32,
    pixel_count: usize,
    granted_caps: u32,
) -> Option<usize> {
    if (granted_caps & CapPerm::FB_PRESENT) == 0 || pixels_ptr.is_null() || pixel_count == 0 {
        return None;
    }
    // SAFETY: Single GUI loader owner.
    let st = unsafe { &mut *REGISTRY.0.get() };
    let mut i = 0usize;
    while i < MAX_AEP_SURFACES {
        if st.surfaces[i].active && st.surfaces[i].pid == pid {
            st.surfaces[i].width = width;
            st.surfaces[i].height = height;
            st.surfaces[i].stride_px = stride_px;
            st.surfaces[i].pixels_ptr = pixels_ptr;
            st.surfaces[i].pixel_count = pixel_count;
            st.surfaces[i].granted_caps = granted_caps;
            st.surfaces[i].dirty = 1;
            return Some(i);
        }
        i += 1;
    }
    let mut name = [0u8; 28];
    let lbl: &[u8] = match pid {
        4 => b"firefox.aep",
        5 => b"terminal.aep",
        6 => b"filemanager.aep",
        8 => b"settings.aep",
        _ => b"app.aep",
    };
    let n = lbl.len().min(28);
    name[..n].copy_from_slice(&lbl[..n]);
    let hdr = Aep8Header {
        magic: AEP8_MAGIC,
        abi_version: 8,
        required_caps: CapPerm::FB_PRESENT,
        stack_pages: 8,
        entry_offset: 0x1000,
        code_size: 0,
        crc32: 0,
        name,
    };
    attach_surface(hdr, pid, workspace, width, height, stride_px, pixels_ptr, pixel_count, granted_caps)
}

fn make_name(src: &[u8]) -> [u8; 28] {
    let mut buf = [0u8; 28];
    let n = src.len().min(28);
    buf[..n].copy_from_slice(&src[..n]);
    buf
}

pub fn set_surface_caps(name: &[u8], new_caps: u32) {
    // SAFETY: Single GUI owner updates capability bitmask on matching surface slot.
    let st = unsafe { &mut *REGISTRY.0.get() };
    let mut i = 0usize;
    while i < MAX_AEP_SURFACES {
        if st.surfaces[i].active {
            let sname = st.surfaces[i].name_bytes();
            if sname.len() == name.len() {
                let mut eq = true;
                let mut bi = 0usize;
                while bi < sname.len() {
                    if sname[bi].to_ascii_lowercase() != name[bi].to_ascii_lowercase() {
                        eq = false;
                        break;
                    }
                    bi += 1;
                }
                if eq {
                    st.surfaces[i].granted_caps = new_caps;
                    st.surfaces[i].dirty = 1;
                }
            }
        }
        i += 1;
    }
}

pub fn register_builtin_manifests() {
    let firefox = Aep8Header {
        magic: AEP8_MAGIC,
        abi_version: 8,
        required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::IPC_RECV,
        stack_pages: 16,
        entry_offset: 0x1000,
        code_size: 0,
        crc32: 0,
        name: make_name(b"firefox.aep"),
    };
    let terminal = Aep8Header {
        magic: AEP8_MAGIC,
        abi_version: 8,
        required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::FS_READ,
        stack_pages: 8,
        entry_offset: 0x1000,
        code_size: 0,
        crc32: 0,
        name: make_name(b"terminal.aep"),
    };
    let filemanager = Aep8Header {
        magic: AEP8_MAGIC,
        abi_version: 8,
        required_caps: CapPerm::FB_PRESENT | CapPerm::FS_READ | CapPerm::FS_WRITE,
        stack_pages: 8,
        entry_offset: 0x1000,
        code_size: 0,
        crc32: 0,
        name: make_name(b"filemanager.aep"),
    };
    let apm = Aep8Header {
        magic: AEP8_MAGIC,
        abi_version: 8,
        required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::FS_READ,
        stack_pages: 12,
        entry_offset: 0x1000,
        code_size: 0,
        crc32: 0,
        name: make_name(b"apm-center.aep"),
    };
    let settings = Aep8Header {
        magic: AEP8_MAGIC,
        abi_version: 8,
        required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::IPC_RECV | CapPerm::FS_READ,
        stack_pages: 12,
        entry_offset: 0x1000,
        code_size: 0,
        crc32: 0,
        name: make_name(b"settings.aep"),
    };

    // SAFETY: Single loader initialization.
    let st = unsafe { &mut *REGISTRY.0.get() };
    st.apps[0] = firefox;
    st.apps[1] = terminal;
    st.apps[2] = filemanager;
    st.apps[3] = apm;
    st.apps[4] = settings;
    st.count = 5;

    st.surfaces[0] = AepSurfaceSlot {
        active: true,
        pid: 4,
        workspace: 0,
        dirty: 1,
        width: 480,
        height: 220,
        stride_px: 480,
        granted_caps: firefox.required_caps,
        header: firefox,
        pixels_ptr: core::ptr::null(),
        pixel_count: 0,
    };
    st.surfaces[1] = AepSurfaceSlot {
        active: true,
        pid: 5,
        workspace: 0,
        dirty: 1,
        width: 480,
        height: 260,
        stride_px: 480,
        granted_caps: terminal.required_caps,
        header: terminal,
        pixels_ptr: core::ptr::null(),
        pixel_count: 0,
    };
    st.surfaces[2] = AepSurfaceSlot {
        active: true,
        pid: 6,
        workspace: 2,
        dirty: 1,
        width: 460,
        height: 240,
        stride_px: 460,
        granted_caps: filemanager.required_caps,
        header: filemanager,
        pixels_ptr: core::ptr::null(),
        pixel_count: 0,
    };
    st.surfaces[3] = AepSurfaceSlot {
        active: true,
        pid: 7,
        workspace: 2,
        dirty: 1,
        width: 420,
        height: 280,
        stride_px: 420,
        granted_caps: apm.required_caps,
        header: apm,
        pixels_ptr: core::ptr::null(),
        pixel_count: 0,
    };
    st.surfaces[4] = AepSurfaceSlot {
        active: true,
        pid: 8,
        workspace: 0,
        dirty: 1,
        width: 480,
        height: 300,
        stride_px: 480,
        granted_caps: settings.required_caps,
        header: settings,
        pixels_ptr: core::ptr::null(),
        pixel_count: 0,
    };
}
