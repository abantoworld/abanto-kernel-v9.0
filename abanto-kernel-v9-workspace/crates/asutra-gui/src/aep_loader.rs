//! Sandboxed `.aep` Application Package Loader (`AEP8` magic header).
//! Enforces capability checks before mapping apps such as `firefox.aep` and `terminal.aep`.

use abanto_abi::{Aep8Header, CapPerm, AEP8_MAGIC};
use core::cell::UnsafeCell;

pub const MAX_APPS: usize = 8;

struct RegistryState {
    count: usize,
    apps: [Aep8Header; MAX_APPS],
}

struct AppRegistry(UnsafeCell<RegistryState>);

// SAFETY: Managed exclusively by the GUI loader task.
unsafe impl Sync for AppRegistry {}

const fn empty_aep() -> Aep8Header {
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
}));

pub fn validate_package(hdr: &Aep8Header, granted_caps: u32) -> bool {
    hdr.magic == AEP8_MAGIC
        && hdr.abi_version == 8
        && (hdr.required_caps & granted_caps) == hdr.required_caps
}

pub fn app_count() -> usize {
    // SAFETY: Single loader thread.
    let st = unsafe { &*REGISTRY.0.get() };
    st.count
}

pub fn register_builtin_manifests() {
    let mut firefox_name = [0u8; 28];
    firefox_name[..11].copy_from_slice(b"firefox.aep");
    let mut term_name = [0u8; 28];
    term_name[..12].copy_from_slice(b"terminal.aep");

    // SAFETY: Single loader initialization.
    unsafe {
        let st = &mut *REGISTRY.0.get();
        st.apps[0] = Aep8Header {
            magic: AEP8_MAGIC,
            abi_version: 8,
            required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::IPC_RECV,
            stack_pages: 16,
            entry_offset: 0x1000,
            code_size: 0,
            crc32: 0,
            name: firefox_name,
        };
        st.apps[1] = Aep8Header {
            magic: AEP8_MAGIC,
            abi_version: 8,
            required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::FS_READ,
            stack_pages: 8,
            entry_offset: 0x1000,
            code_size: 0,
            crc32: 0,
            name: term_name,
        };
        st.count = 2;
    }
}
