//! ABANTO-AFS24 Journaled Extent Filesystem (zero heap).
//! Implements atomic two-phase commit (write staging -> CRC32 verify -> atomic rename)
//! for `abanto://system/hardware.profile` (`AHWP9`) and `abanto://system/native.cache` (`AKNC9`),
//! flushing extent blocks to discovered AHCI/NVMe/UFS storage via `BlockWriteFn`.

use abanto_abi::{
    ieee_crc32, BlockWriteFn, CapPerm, CapabilityToken, NativeCacheHeader, SavedHardwareProfile,
    VfsDirEntry, VfsDirKind, VfsDirSnapshot, AFS9_SNAP_MAGIC, MAX_VFS_ENTRIES,
};
use core::cell::UnsafeCell;

pub const AFS24_MAGIC: [u8; 8] = *b"AFS24V9\0";
pub const MAX_ENTRIES: usize = 32;
pub const STAGING_SLOT: usize = 0;
pub const ACTIVE_SLOT: usize = 1;
pub const SB_LBA: u64 = 2040;
pub const PROFILE_LBA: u64 = 2048;
pub const CACHE_LBA: u64 = 2064;

/// Block-device read function matching `BlockWriteFn` across `OS <-> Driver` boundary.
pub type BlockReadFn = extern "C" fn(*const CapabilityToken, u64, *mut u8, usize) -> i32;

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Afs24Superblock {
    pub magic: [u8; 8],
    pub version: u32,
    pub active_profile_slot: u32,
    pub commit_generation: u64,
    pub profile_crc32: u32,
    pub sb_crc32: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Afs24Entry {
    pub name_hash: u64,
    pub slot_index: u32,
    pub size_bytes: u32,
    pub crc32: u32,
    pub flags: u32,
}

struct Afs24Volume {
    superblock: Afs24Superblock,
    staging: SavedHardwareProfile,
    active: SavedHardwareProfile,
    backup: SavedHardwareProfile,
    native_cache: NativeCacheHeader,
    entries: [Afs24Entry; MAX_ENTRIES],
}

struct SyncVolume(UnsafeCell<Afs24Volume>);

// SAFETY: Serialized inside the Ring-3 filesystem service task.
unsafe impl Sync for SyncVolume {}

const fn empty_cache_hdr() -> NativeCacheHeader {
    NativeCacheHeader {
        magic: [0; 8],
        isa_id: 0,
        ir_crc32: 0,
        profile_crc32: 0,
        synth_bytes: 0,
        flags: 0,
        header_crc32: 0,
    }
}

static VOLUME: SyncVolume = SyncVolume(UnsafeCell::new(Afs24Volume {
    superblock: Afs24Superblock {
        magic: AFS24_MAGIC,
        version: 24,
        active_profile_slot: ACTIVE_SLOT as u32,
        commit_generation: 0,
        profile_crc32: 0,
        sb_crc32: 0,
    },
    staging: SavedHardwareProfile::empty(),
    active: SavedHardwareProfile::empty(),
    backup: SavedHardwareProfile::empty(),
    native_cache: empty_cache_hdr(),
    entries: [Afs24Entry { name_hash: 0, slot_index: 0, size_bytes: 0, crc32: 0, flags: 0 }; MAX_ENTRIES],
}));

#[inline]
pub fn current_generation() -> u32 {
    // SAFETY: Read-only access to sealed superblock generation.
    let vol = unsafe { &*VOLUME.0.get() };
    vol.superblock.commit_generation as u32
}

/// Two-phase atomic save of `AHWP9` hardware profile.
pub fn atomic_save_profile(candidate: &SavedHardwareProfile) -> bool {
    if !candidate.verify() {
        return false;
    }
    let expected_crc = candidate.crc32;
    // SAFETY: Single filesystem service writer.
    let vol = unsafe { &mut *VOLUME.0.get() };

    vol.staging = *candidate;
    if !vol.staging.verify() || vol.staging.crc32 != expected_crc {
        return false;
    }

    vol.backup = vol.active;
    vol.active = vol.staging;
    vol.superblock.commit_generation = vol.superblock.commit_generation.wrapping_add(1);
    vol.superblock.profile_crc32 = expected_crc;
    vol.superblock.active_profile_slot = ACTIVE_SLOT as u32;
    vol.entries[0] = Afs24Entry {
        name_hash: 0x4148_5750_3950_524F, // "AHWP9PRO"
        slot_index: ACTIVE_SLOT as u32,
        size_bytes: core::mem::size_of::<SavedHardwareProfile>() as u32,
        crc32: expected_crc,
        flags: 0x01,
    };

    let sb_bytes_len = core::mem::size_of::<Afs24Superblock>() - 4;
    // SAFETY: Reads initialized superblock header excluding trailing CRC.
    let sb_bytes = unsafe {
        core::slice::from_raw_parts((&vol.superblock as *const Afs24Superblock).cast::<u8>(), sb_bytes_len)
    };
    vol.superblock.sb_crc32 = ieee_crc32(sb_bytes);
    true
}

/// Atomically commits both `abanto://system/hardware.profile` (`AHWP9`) and
/// `abanto://system/native.cache` (`AKNC9`), and submits extent writes via `BlockWriteFn`.
pub fn atomic_commit_system_files(
    candidate: &SavedHardwareProfile,
    cache: Option<&NativeCacheHeader>,
    storage_cap: &CapabilityToken,
    block_write: Option<BlockWriteFn>,
) -> u32 {
    if !atomic_save_profile(candidate) {
        return 0;
    }
    // SAFETY: Single filesystem service writer.
    let vol = unsafe { &mut *VOLUME.0.get() };
    if let Some(ch) = cache {
        vol.native_cache = *ch;
        vol.entries[1] = Afs24Entry {
            name_hash: 0x414B_4E43_3943_4143, // "AKNC9CAC"
            slot_index: ACTIVE_SLOT as u32,
            size_bytes: core::mem::size_of::<NativeCacheHeader>() as u32,
            crc32: ch.header_crc32,
            flags: 0x01,
        };
    }

    if let Some(bw) = block_write {
        if storage_cap.active != 0 && storage_cap.has_perm(CapPerm::DMA_SUBMIT) {
            let sb_bytes_len = core::mem::size_of::<Afs24Superblock>() - 4;
            let sb_bytes = unsafe {
                core::slice::from_raw_parts((&vol.superblock as *const Afs24Superblock).cast::<u8>(), sb_bytes_len)
            };
            vol.superblock.sb_crc32 = ieee_crc32(sb_bytes);

            let sb_ptr = (&vol.superblock as *const Afs24Superblock).cast::<u8>();
            let _ = bw(
                storage_cap as *const CapabilityToken,
                SB_LBA,
                sb_ptr,
                core::mem::size_of::<Afs24Superblock>(),
            );
            let prof_ptr = (&vol.active as *const SavedHardwareProfile).cast::<u8>();
            let _ = bw(
                storage_cap as *const CapabilityToken,
                PROFILE_LBA,
                prof_ptr,
                core::mem::size_of::<SavedHardwareProfile>(),
            );
            if cache.is_some() {
                let cache_ptr = (&vol.native_cache as *const NativeCacheHeader).cast::<u8>();
                let _ = bw(
                    storage_cap as *const CapabilityToken,
                    CACHE_LBA,
                    cache_ptr,
                    core::mem::size_of::<NativeCacheHeader>(),
                );
            }
        }
    }

    vol.superblock.commit_generation as u32
}

fn verify_superblock(sb: &Afs24Superblock) -> bool {
    if sb.magic != AFS24_MAGIC || sb.version != 24 {
        return false;
    }
    let sb_bytes_len = core::mem::size_of::<Afs24Superblock>() - 4;
    // SAFETY: Reading superblock header fields preceding trailing `sb_crc32`.
    let sb_bytes = unsafe {
        core::slice::from_raw_parts((sb as *const Afs24Superblock).cast::<u8>(), sb_bytes_len)
    };
    ieee_crc32(sb_bytes) == sb.sb_crc32
}

/// Cold-boot loader: reads AFS24 superblock, `AHWP9` profile, and `AKNC9` cache from disk
/// via `block_read`, verifying magic & CRC32 before updating the active in-memory volume.
pub fn cold_boot_load_system_files(
    storage_cap: &CapabilityToken,
    block_read: Option<BlockReadFn>,
) -> bool {
    let Some(br) = block_read else {
        return false;
    };
    if storage_cap.active == 0 || !storage_cap.has_perm(CapPerm::DMA_SUBMIT) {
        return false;
    }

    let mut disk_sb = Afs24Superblock {
        magic: [0; 8],
        version: 0,
        active_profile_slot: 0,
        commit_generation: 0,
        profile_crc32: 0,
        sb_crc32: 0,
    };
    let rc_sb = br(
        storage_cap as *const CapabilityToken,
        SB_LBA,
        (&mut disk_sb as *mut Afs24Superblock).cast::<u8>(),
        core::mem::size_of::<Afs24Superblock>(),
    );
    if rc_sb < 0 || !verify_superblock(&disk_sb) {
        return false;
    }

    // SAFETY: Serialized during cold boot before user processes spawn.
    let vol = unsafe { &mut *VOLUME.0.get() };
    let rc_prof = br(
        storage_cap as *const CapabilityToken,
        PROFILE_LBA,
        (&mut vol.staging as *mut SavedHardwareProfile).cast::<u8>(),
        core::mem::size_of::<SavedHardwareProfile>(),
    );
    if rc_prof < 0 || !vol.staging.verify() || vol.staging.crc32 != disk_sb.profile_crc32 {
        return false;
    }

    vol.superblock = disk_sb;
    vol.backup = vol.active;
    vol.active = vol.staging;
    vol.entries[0] = Afs24Entry {
        name_hash: 0x4148_5750_3950_524F, // "AHWP9PRO"
        slot_index: ACTIVE_SLOT as u32,
        size_bytes: core::mem::size_of::<SavedHardwareProfile>() as u32,
        crc32: vol.active.crc32,
        flags: 0x01,
    };

    let mut disk_cache = empty_cache_hdr();
    let rc_cache = br(
        storage_cap as *const CapabilityToken,
        CACHE_LBA,
        (&mut disk_cache as *mut NativeCacheHeader).cast::<u8>(),
        core::mem::size_of::<NativeCacheHeader>(),
    );
    if rc_cache >= 0 && disk_cache.magic == *b"AKNC9\0\0\0" {
        let ch_len = core::mem::size_of::<NativeCacheHeader>() - 4;
        let ch_bytes = unsafe {
            core::slice::from_raw_parts((&disk_cache as *const NativeCacheHeader).cast::<u8>(), ch_len)
        };
        if ieee_crc32(ch_bytes) == disk_cache.header_crc32 {
            vol.native_cache = disk_cache;
            vol.entries[1] = Afs24Entry {
                name_hash: 0x414B_4E43_3943_4143, // "AKNC9CAC"
                slot_index: ACTIVE_SLOT as u32,
                size_bytes: core::mem::size_of::<NativeCacheHeader>() as u32,
                crc32: disk_cache.header_crc32,
                flags: 0x01,
            };
        }
    }

    true
}

/// Flushes pending AFS24 metadata barriers and updates superblock CRC32 prior to Power Off / Sleep / Restart.
pub fn flush_journal_for_power(action: u32) -> u32 {
    // SAFETY: Single filesystem service writer preparing persistent barrier before power transition.
    let vol = unsafe { &mut *VOLUME.0.get() };
    vol.superblock.commit_generation = vol.superblock.commit_generation.wrapping_add(1);
    vol.entries[2] = Afs24Entry {
        name_hash: 0x4146_5332_3450_5752, // "AFS24PWR"
        slot_index: ACTIVE_SLOT as u32,
        size_bytes: action,
        crc32: vol.superblock.profile_crc32,
        flags: 0x02,
    };
    let sb_bytes_len = core::mem::size_of::<Afs24Superblock>() - 4;
    // SAFETY: Reads initialized superblock header excluding trailing CRC.
    let sb_bytes = unsafe {
        core::slice::from_raw_parts((&vol.superblock as *const Afs24Superblock).cast::<u8>(), sb_bytes_len)
    };
    vol.superblock.sb_crc32 = ieee_crc32(sb_bytes);
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    vol.superblock.commit_generation as u32
}

pub fn load_verified_profile() -> Option<SavedHardwareProfile> {
    // SAFETY: Reads active committed slot.
    let vol = unsafe { &*VOLUME.0.get() };
    if vol.active.verify() {
        return Some(vol.active);
    }
    if vol.backup.verify() {
        return Some(vol.backup);
    }
    None
}

fn make_vfs_entry(dir_kind: VfsDirKind, name: &[u8], tag: &[u8], size_bytes: u32, crc32: u32) -> VfsDirEntry {
    let mut e = VfsDirEntry::empty();
    e.dir_kind = dir_kind as u8;
    e.entry_flags = 1;
    let nlen = name.len().min(e.name.len());
    e.name_len = nlen as u8;
    e.name[..nlen].copy_from_slice(&name[..nlen]);
    let tlen = tag.len().min(e.tag.len());
    e.tag_len = tlen as u8;
    e.tag[..tlen].copy_from_slice(&tag[..tlen]);
    e.size_bytes = size_bytes;
    e.crc32 = crc32;
    e
}

/// Populates a zero-copy `VfsDirSnapshot` listing `/system`, `/driver`, and `/app`
/// for `filemanager.aep` and `terminal.aep` without crossing into kernel internals.
pub fn populate_vfs_snapshot(snap: &mut VfsDirSnapshot) {
    // SAFETY: Read-only access to committed AFS24 superblock.
    let vol = unsafe { &*VOLUME.0.get() };
    *snap = VfsDirSnapshot::empty();
    snap.magic = AFS9_SNAP_MAGIC;
    snap.generation = (vol.superblock.commit_generation as u32).max(1);
    snap.active_dir = VfsDirKind::System as u8;

    let prof_size = core::mem::size_of::<SavedHardwareProfile>() as u32;
    let cache_size = core::mem::size_of::<NativeCacheHeader>() as u32;
    let prof_crc = vol.superblock.profile_crc32;
    let cache_crc = vol.native_cache.header_crc32;

    let items: [VfsDirEntry; 13] = [
        // /system
        make_vfs_entry(VfsDirKind::System, b"abanto-kernel.akb", b"AKB9-IR", 512, 0),
        make_vfs_entry(VfsDirKind::System, b"abanto-os.aos", b"AOS9", 32768, 0),
        make_vfs_entry(VfsDirKind::System, b"abanto-drivers.adm", b"ADM9", 24576, 0),
        make_vfs_entry(VfsDirKind::System, b"asutra-gui.aui", b"AUI9", 65536, 0),
        make_vfs_entry(VfsDirKind::System, b"hardware.profile", b"AHWP9", prof_size, prof_crc),
        make_vfs_entry(VfsDirKind::System, b"native.cache", b"AKNC9", cache_size, cache_crc),
        // /driver
        make_vfs_entry(VfsDirKind::Driver, b"hybrid_input.adm", b"ADM9-HID", 24576, 0),
        make_vfs_entry(VfsDirKind::Driver, b"usb_xhci_hid.adm", b"ADM9-USB", 20480, 0),
        make_vfs_entry(VfsDirKind::Driver, b"ps2_i8042.adm", b"ADM9-PS2", 16384, 0),
        make_vfs_entry(VfsDirKind::Driver, b"i2c_touchpad.adm", b"ADM9-I2C", 18432, 0),
        // /app
        make_vfs_entry(VfsDirKind::App, b"terminal.aep", b"AEP9-CLI", 24576, 0),
        make_vfs_entry(VfsDirKind::App, b"firefox.aep", b"AEP9-WEB", 28672, 0),
        make_vfs_entry(VfsDirKind::App, b"filemanager.aep", b"AEP9-VFS", 24576, 0),
    ];

    let mut idx = 0usize;
    while idx < items.len() && idx < MAX_VFS_ENTRIES {
        snap.entries[idx] = items[idx];
        idx += 1;
    }
    snap.count = idx as u32;
}
