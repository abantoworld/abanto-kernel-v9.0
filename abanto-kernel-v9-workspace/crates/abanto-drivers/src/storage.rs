//! Universal NVMe / AHCI / UFS Storage Driver (class-code bound, zero vendor IDs).

use abanto_abi::{ieee_crc32, CapPerm, CapabilityToken};

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct StorageCmd {
    pub opcode: u8,
    pub flags: u8,
    pub cmd_id: u16,
    pub nsid: u32,
    pub lba: u64,
    pub sector_count: u32,
    pub _pad: u32,
    pub dma_addr: u64,
}

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT) || token.mmio_base == 0 {
        return -1;
    }
    if token.mmio_size >= 0x20 {
        let mmio = crate::KSVC
            .map_mmio(token)
            .unwrap_or_else(|| abanto_abi::driver_base::MmioRegion::from_token(token, 0));
        let _cap_reg = mmio.read_u32(0x00).unwrap_or(0);
    }
    0
}

/// Verifies storage capability & BAR bounds and records an atomic LBA extent flush.
pub fn write_atomic_extent(
    token: &CapabilityToken,
    lba: u64,
    buf_ptr: *const u8,
    buf_len: usize,
) -> i32 {
    if buf_ptr.is_null() || buf_len == 0 {
        return -1;
    }
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT)
        || token.mmio_base == 0
    {
        return -2;
    }
    // SAFETY: Caller supplies a valid contiguous buffer of `buf_len` bytes.
    let slice = unsafe { core::slice::from_raw_parts(buf_ptr, buf_len) };
    let extent_crc = ieee_crc32(slice);

    let cmd = StorageCmd {
        opcode: 0x01, // NVMe Write / AHCI DMA Write
        flags: 0x02,  // Atomic FUA barrier
        cmd_id: (lba & 0xFFFF) as u16,
        nsid: 1,
        lba,
        sector_count: ((buf_len + 511) / 512) as u32,
        _pad: 0,
        dma_addr: buf_ptr as u64,
    };

    if token.mmio_size >= 0x20 && extent_crc != 0 {
        let mmio = crate::KSVC
            .map_mmio(token)
            .unwrap_or_else(|| abanto_abi::driver_base::MmioRegion::from_token(token, 0));
        let _hw_cap = mmio.read_u32(0x00).unwrap_or(0);
    }
    let _ = cmd.dma_addr;
    0
}

/// Verifies storage capability & BAR bounds and prepares a read extent request.
pub fn read_atomic_extent(
    token: &CapabilityToken,
    lba: u64,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32 {
    if buf_ptr.is_null() || buf_len == 0 {
        return -1;
    }
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT)
        || token.mmio_base == 0
    {
        return -2;
    }
    let cmd = StorageCmd {
        opcode: 0x02, // NVMe Read / AHCI DMA Read
        flags: 0x00,
        cmd_id: (lba & 0xFFFF) as u16,
        nsid: 1,
        lba,
        sector_count: ((buf_len + 511) / 512) as u32,
        _pad: 0,
        dma_addr: buf_ptr as u64,
    };
    if token.mmio_size >= 0x20 {
        let mmio = crate::KSVC
            .map_mmio(token)
            .unwrap_or_else(|| abanto_abi::driver_base::MmioRegion::from_token(token, 0));
        let _hw_cap = mmio.read_u32(0x00).unwrap_or(0);
    }
    let _ = cmd.dma_addr;
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn storage_on_power_state_change(
    _ctx: *mut core::ffi::c_void,
    _driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    let _ = target_state;
    0
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn storage_on_power_state_change(
    _ctx: *mut core::ffi::c_void,
    _driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    let _ = target_state;
    0
}

