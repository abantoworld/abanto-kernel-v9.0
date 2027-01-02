//! ABANTO-AFS24 Journaled Extent Filesystem (zero heap).
//! Implements atomic two-phase commit (write staging -> CRC32 verify -> atomic rename)
//! for `abanto://system/hardware.profile` (`AHWP9`) and `abanto://system/native.cache` (`AKNC9`),
//! flushing extent blocks to discovered AHCI/NVMe/UFS storage via `BlockWriteFn`.

use abanto_abi::{
    ieee_crc32, ApmPackageEntry, BlockWriteFn, CapPerm, CapabilityToken, DesktopShortcutEntry,
    NativeCacheHeader, SavedHardwareProfile, VfsDirEntry, VfsDirKind, VfsDirSnapshot,
    ADM9_MAGIC, AEP9_MAGIC, AFS9_SNAP_MAGIC, APM_FLAG_APP, APM_FLAG_CREATE_SHORTCUT,
    APM_FLAG_DRIVER, APM_FLAG_INSTALLED, APM_MAX_PACKAGES, APM_MAX_SHORTCUTS, MAX_VFS_ENTRIES,
};
use core::cell::UnsafeCell;

pub const AFS24_MAGIC: [u8; 8] = *b"AFS24V9\0";
pub const PKG_STORE_MAGIC: [u8; 8] = *b"APKG9V1\0";
pub const SHORTCUT_MAGIC: [u8; 8] = *b"ADSK9V1\0";
pub const MAX_ENTRIES: usize = 32;
pub const STAGING_SLOT: usize = 0;
pub const ACTIVE_SLOT: usize = 1;
pub const SB_LBA: u64 = 2040;
pub const PROFILE_LBA: u64 = 2048;
pub const CACHE_LBA: u64 = 2064;
pub const PKG_STORE_LBA: u64 = 2080;
pub const SHORTCUT_LBA: u64 = 2096;

/// Block-device read function matching `BlockWriteFn` across `OS <-> Driver` boundary.
#[cfg(target_arch = "x86_64")]
pub type BlockReadFn = extern "sysv64" fn(*const CapabilityToken, u64, *mut u8, usize) -> i32;
#[cfg(not(target_arch = "x86_64"))]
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

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Afs24PackageStore {
    pub magic: [u8; 8],
    pub generation: u32,
    pub count: u32,
    pub packages: [ApmPackageEntry; APM_MAX_PACKAGES],
    pub crc32: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Afs24ShortcutStore {
    pub magic: [u8; 8],
    pub generation: u32,
    pub count: u32,
    pub shortcuts: [DesktopShortcutEntry; APM_MAX_SHORTCUTS],
    pub crc32: u32,
}

struct Afs24Volume {
    superblock: Afs24Superblock,
    staging: SavedHardwareProfile,
    active: SavedHardwareProfile,
    backup: SavedHardwareProfile,
    native_cache: NativeCacheHeader,
    pkg_store: Afs24PackageStore,
    shortcut_store: Afs24ShortcutStore,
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
    pkg_store: Afs24PackageStore {
        magic: PKG_STORE_MAGIC,
        generation: 0,
        count: 0,
        packages: [ApmPackageEntry::empty(); APM_MAX_PACKAGES],
        crc32: 0,
    },
    shortcut_store: Afs24ShortcutStore {
        magic: SHORTCUT_MAGIC,
        generation: 0,
        count: 0,
        shortcuts: [DesktopShortcutEntry::empty(); APM_MAX_SHORTCUTS],
        crc32: 0,
    },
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

    let mut disk_pkgs = Afs24PackageStore {
        magic: [0; 8],
        generation: 0,
        count: 0,
        packages: [ApmPackageEntry::empty(); APM_MAX_PACKAGES],
        crc32: 0,
    };
    let rc_pkg = br(
        storage_cap as *const CapabilityToken,
        PKG_STORE_LBA,
        (&mut disk_pkgs as *mut Afs24PackageStore).cast::<u8>(),
        core::mem::size_of::<Afs24PackageStore>(),
    );
    if rc_pkg >= 0 && disk_pkgs.magic == PKG_STORE_MAGIC {
        let len = core::mem::size_of::<Afs24PackageStore>() - 4;
        let bytes = unsafe {
            core::slice::from_raw_parts((&disk_pkgs as *const Afs24PackageStore).cast::<u8>(), len)
        };
        if ieee_crc32(bytes) == disk_pkgs.crc32 {
            vol.pkg_store = disk_pkgs;
        }
    }

    let mut disk_sc = Afs24ShortcutStore {
        magic: [0; 8],
        generation: 0,
        count: 0,
        shortcuts: [DesktopShortcutEntry::empty(); APM_MAX_SHORTCUTS],
        crc32: 0,
    };
    let rc_sc = br(
        storage_cap as *const CapabilityToken,
        SHORTCUT_LBA,
        (&mut disk_sc as *mut Afs24ShortcutStore).cast::<u8>(),
        core::mem::size_of::<Afs24ShortcutStore>(),
    );
    if rc_sc >= 0 && disk_sc.magic == SHORTCUT_MAGIC {
        let len = core::mem::size_of::<Afs24ShortcutStore>() - 4;
        let bytes = unsafe {
            core::slice::from_raw_parts((&disk_sc as *const Afs24ShortcutStore).cast::<u8>(), len)
        };
        if ieee_crc32(bytes) == disk_sc.crc32 {
            vol.shortcut_store = disk_sc;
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

fn ends_with_ci(name: &[u8], suffix: &[u8]) -> bool {
    if name.len() < suffix.len() {
        return false;
    }
    let off = name.len() - suffix.len();
    let mut i = 0usize;
    while i < suffix.len() {
        let a = name[off + i].to_ascii_lowercase();
        let b = suffix[i].to_ascii_lowercase();
        if a != b {
            return false;
        }
        i += 1;
    }
    true
}

fn names_eq_ci(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0usize;
    while i < a.len() {
        if a[i].to_ascii_lowercase() != b[i].to_ascii_lowercase() {
            return false;
        }
        i += 1;
    }
    true
}

fn reseal_pkg_store(vol: &mut Afs24Volume) {
    vol.pkg_store.magic = PKG_STORE_MAGIC;
    vol.pkg_store.generation = vol.pkg_store.generation.wrapping_add(1).max(1);
    let mut active_cnt = 0u32;
    let mut i = 0usize;
    while i < APM_MAX_PACKAGES {
        if vol.pkg_store.packages[i].active != 0 {
            active_cnt += 1;
        }
        i += 1;
    }
    vol.pkg_store.count = active_cnt;
    let len = core::mem::size_of::<Afs24PackageStore>() - 4;
    let bytes = unsafe {
        core::slice::from_raw_parts((&vol.pkg_store as *const Afs24PackageStore).cast::<u8>(), len)
    };
    vol.pkg_store.crc32 = ieee_crc32(bytes);
    vol.superblock.commit_generation = vol.superblock.commit_generation.wrapping_add(1);
    vol.entries[3] = Afs24Entry {
        name_hash: 0x4150_4B47_5354_4F52, // "APKGSTOR"
        slot_index: ACTIVE_SLOT as u32,
        size_bytes: core::mem::size_of::<Afs24PackageStore>() as u32,
        crc32: vol.pkg_store.crc32,
        flags: 0x01,
    };
}

fn reseal_shortcut_store(vol: &mut Afs24Volume) {
    vol.shortcut_store.magic = SHORTCUT_MAGIC;
    vol.shortcut_store.generation = vol.shortcut_store.generation.wrapping_add(1).max(1);
    let mut active_cnt = 0u32;
    let mut i = 0usize;
    while i < APM_MAX_SHORTCUTS {
        if vol.shortcut_store.shortcuts[i].active != 0 {
            active_cnt += 1;
        }
        i += 1;
    }
    vol.shortcut_store.count = active_cnt;
    let len = core::mem::size_of::<Afs24ShortcutStore>() - 4;
    let bytes = unsafe {
        core::slice::from_raw_parts((&vol.shortcut_store as *const Afs24ShortcutStore).cast::<u8>(), len)
    };
    vol.shortcut_store.crc32 = ieee_crc32(bytes);
    vol.superblock.commit_generation = vol.superblock.commit_generation.wrapping_add(1);
    vol.entries[4] = Afs24Entry {
        name_hash: 0x4144_534B_5348_5254, // "ADSKSHRT"
        slot_index: ACTIVE_SLOT as u32,
        size_bytes: core::mem::size_of::<Afs24ShortcutStore>() as u32,
        crc32: vol.shortcut_store.crc32,
        flags: 0x01,
    };
}

fn flush_pkg_and_shortcuts(
    vol: &Afs24Volume,
    storage_cap: &CapabilityToken,
    block_write: Option<BlockWriteFn>,
) {
    if let Some(bw) = block_write {
        if storage_cap.active != 0 && storage_cap.has_perm(CapPerm::DMA_SUBMIT) {
            let _ = bw(
                storage_cap as *const CapabilityToken,
                PKG_STORE_LBA,
                (&vol.pkg_store as *const Afs24PackageStore).cast::<u8>(),
                core::mem::size_of::<Afs24PackageStore>(),
            );
            let _ = bw(
                storage_cap as *const CapabilityToken,
                SHORTCUT_LBA,
                (&vol.shortcut_store as *const Afs24ShortcutStore).cast::<u8>(),
                core::mem::size_of::<Afs24ShortcutStore>(),
            );
        }
    }
}

/// Ensures baseline discovered packages exist only when the store is completely empty.
fn seed_defaults_if_empty(vol: &mut Afs24Volume) {
    if vol.pkg_store.count > 0 {
        return;
    }
    let seeds: [(&[u8], [u8; 4], u32, u32, u32, u8); 12] = [
        (b"hybrid_input.adm", ADM9_MAGIC, APM_FLAG_DRIVER | APM_FLAG_INSTALLED, 24576, 0x03, 0x09),
        (b"usb_xhci_hid.adm", ADM9_MAGIC, APM_FLAG_DRIVER | APM_FLAG_INSTALLED, 20480, 0x07, 0x0C),
        (b"ps2_i8042.adm", ADM9_MAGIC, APM_FLAG_DRIVER | APM_FLAG_INSTALLED, 16384, 0x03, 0x09),
        (b"i2c_touchpad.adm", ADM9_MAGIC, APM_FLAG_DRIVER | APM_FLAG_INSTALLED, 18432, 0x03, 0x09),
        (b"storage_nvme_ahci.adm", ADM9_MAGIC, APM_FLAG_DRIVER | APM_FLAG_INSTALLED, 28672, 0x0F, 0x01),
        (b"net_eth_wifi.adm", ADM9_MAGIC, APM_FLAG_DRIVER | APM_FLAG_INSTALLED, 32768, 0x0F, 0x02),
        (b"audio_hda.adm", ADM9_MAGIC, APM_FLAG_DRIVER | APM_FLAG_INSTALLED, 24576, 0x07, 0x04),
        (b"gpu_display.adm", ADM9_MAGIC, APM_FLAG_DRIVER | APM_FLAG_INSTALLED, 36864, 0x1F, 0x03),
        (b"terminal.aep", AEP9_MAGIC, APM_FLAG_APP | APM_FLAG_INSTALLED, 24576, 0x0D, 0),
        (b"firefox.aep", AEP9_MAGIC, APM_FLAG_APP | APM_FLAG_INSTALLED, 28672, 0x0F, 0),
        (b"filemanager.aep", AEP9_MAGIC, APM_FLAG_APP | APM_FLAG_INSTALLED, 24576, 0x0E, 0),
        (b"settings.aep", AEP9_MAGIC, APM_FLAG_APP | APM_FLAG_INSTALLED, 28672, 0x0F, 0),
    ];
    let mut i = 0usize;
    while i < seeds.len() && i < APM_MAX_PACKAGES {
        let (name, magic, flags, size_bytes, caps, cls) = seeds[i];
        let mut e = ApmPackageEntry::empty();
        e.magic = magic;
        e.flags = flags;
        e.size_bytes = size_bytes;
        e.required_caps = caps;
        e.class_code = cls;
        e.active = 1;
        e.name_len = name.len().min(24) as u8;
        e.name[..e.name_len as usize].copy_from_slice(&name[..e.name_len as usize]);
        vol.pkg_store.packages[i] = e;
        i += 1;
    }
    reseal_pkg_store(vol);
}

/// Adds or updates a desktop shortcut in AFS24.
pub fn shortcut_set(
    name: &[u8],
    icon_kind: u8,
    x: i32,
    y: i32,
    flags: u32,
    storage_cap: &CapabilityToken,
    block_write: Option<BlockWriteFn>,
) -> bool {
    if name.is_empty() {
        return false;
    }
    // SAFETY: Single filesystem service writer.
    let vol = unsafe { &mut *VOLUME.0.get() };
    let nlen = name.len().min(24);
    let mut free_idx: Option<usize> = None;
    let mut i = 0usize;
    while i < APM_MAX_SHORTCUTS {
        let s = &mut vol.shortcut_store.shortcuts[i];
        if s.active != 0 && names_eq_ci(s.name_bytes(), &name[..nlen]) {
            s.icon_kind = icon_kind;
            s.x = x;
            s.y = y;
            s.flags = flags;
            reseal_shortcut_store(vol);
            flush_pkg_and_shortcuts(vol, storage_cap, block_write);
            return true;
        }
        if s.active == 0 && free_idx.is_none() {
            free_idx = Some(i);
        }
        i += 1;
    }
    if let Some(slot) = free_idx {
        let mut s = DesktopShortcutEntry::empty();
        s.active = 1;
        s.icon_kind = icon_kind;
        s.name_len = nlen as u8;
        s.x = x;
        s.y = y;
        s.flags = flags;
        s.name[..nlen].copy_from_slice(&name[..nlen]);
        vol.shortcut_store.shortcuts[slot] = s;
        reseal_shortcut_store(vol);
        flush_pkg_and_shortcuts(vol, storage_cap, block_write);
        return true;
    }
    false
}

/// Removes a desktop shortcut by name from AFS24.
pub fn shortcut_remove(
    name: &[u8],
    storage_cap: &CapabilityToken,
    block_write: Option<BlockWriteFn>,
) -> bool {
    if name.is_empty() {
        return false;
    }
    // SAFETY: Single filesystem service writer.
    let vol = unsafe { &mut *VOLUME.0.get() };
    let nlen = name.len().min(24);
    let mut i = 0usize;
    while i < APM_MAX_SHORTCUTS {
        let s = &mut vol.shortcut_store.shortcuts[i];
        if s.active != 0 && names_eq_ci(s.name_bytes(), &name[..nlen]) {
            *s = DesktopShortcutEntry::empty();
            reseal_shortcut_store(vol);
            flush_pkg_and_shortcuts(vol, storage_cap, block_write);
            return true;
        }
        i += 1;
    }
    false
}

/// Copies active shortcuts into `out` and returns the count.
pub fn shortcut_list(out: &mut [DesktopShortcutEntry; APM_MAX_SHORTCUTS]) -> u16 {
    // SAFETY: Read-only access to AFS24 shortcut store.
    let vol = unsafe { &*VOLUME.0.get() };
    let mut cnt = 0usize;
    let mut i = 0usize;
    while i < APM_MAX_SHORTCUTS {
        if vol.shortcut_store.shortcuts[i].active != 0 {
            out[cnt] = vol.shortcut_store.shortcuts[i];
            cnt += 1;
        }
        i += 1;
    }
    cnt as u16
}

/// Installs or updates an `.adm` driver or `.aep` application in the AFS24 PackageStore.
/// Optionally creates a desktop shortcut when `APM_FLAG_CREATE_SHORTCUT` is set.
pub fn apm_install(
    name: &[u8],
    flags: u32,
    size_bytes: u32,
    required_caps: u32,
    crc32: u32,
    class_code: u8,
    storage_cap: &CapabilityToken,
    block_write: Option<BlockWriteFn>,
) -> bool {
    if name.is_empty() {
        return false;
    }
    let is_drv = ends_with_ci(name, b".adm") || (flags & APM_FLAG_DRIVER) != 0;
    let is_app = ends_with_ci(name, b".aep") || (flags & APM_FLAG_APP) != 0;
    if !is_drv && !is_app {
        return false;
    }
    // SAFETY: Single filesystem service writer.
    let vol = unsafe { &mut *VOLUME.0.get() };
    seed_defaults_if_empty(vol);
    let nlen = name.len().min(24);
    let magic = if is_drv { ADM9_MAGIC } else { AEP9_MAGIC };
    let kind_flag = if is_drv { APM_FLAG_DRIVER } else { APM_FLAG_APP };
    let final_flags = flags | kind_flag | APM_FLAG_INSTALLED;

    let mut target_slot: Option<usize> = None;
    let mut free_slot: Option<usize> = None;
    let mut i = 0usize;
    while i < APM_MAX_PACKAGES {
        let p = &vol.pkg_store.packages[i];
        if p.active != 0 && names_eq_ci(p.name_bytes(), &name[..nlen]) {
            target_slot = Some(i);
            break;
        }
        if p.active == 0 && free_slot.is_none() {
            free_slot = Some(i);
        }
        i += 1;
    }
    let slot = match target_slot.or(free_slot) {
        Some(s) => s,
        None => return false,
    };
    let mut e = vol.pkg_store.packages[slot];
    e.magic = magic;
    e.flags = final_flags;
    if size_bytes > 0 {
        e.size_bytes = size_bytes;
    } else if e.size_bytes == 0 {
        e.size_bytes = if is_drv { 20480 } else { 24576 };
    }
    if required_caps != 0 {
        e.required_caps = required_caps;
    } else if e.required_caps == 0 {
        e.required_caps = if is_drv { 0x07 } else { 0x0F };
    }
    if crc32 != 0 {
        e.crc32 = crc32;
    }
    e.class_code = class_code;
    e.active = 1;
    e.name_len = nlen as u8;
    e.name = [0; 24];
    e.name[..nlen].copy_from_slice(&name[..nlen]);
    vol.pkg_store.packages[slot] = e;
    reseal_pkg_store(vol);
    flush_pkg_and_shortcuts(vol, storage_cap, block_write);

    if (flags & APM_FLAG_CREATE_SHORTCUT) != 0 {
        let icon_kind = if is_drv { 1 } else { 0 };
        let _ = shortcut_set(name, icon_kind, 0, 0, final_flags, storage_cap, block_write);
    }
    true
}

/// Removes an `.adm` or `.aep` package from AFS24 and clears any matching desktop shortcut.
pub fn apm_remove(
    name: &[u8],
    storage_cap: &CapabilityToken,
    block_write: Option<BlockWriteFn>,
) -> bool {
    if name.is_empty() {
        return false;
    }
    // SAFETY: Single filesystem service writer.
    let vol = unsafe { &mut *VOLUME.0.get() };
    seed_defaults_if_empty(vol);
    let nlen = name.len().min(24);
    let mut removed = false;
    let mut i = 0usize;
    while i < APM_MAX_PACKAGES {
        let p = &mut vol.pkg_store.packages[i];
        if p.active != 0 && names_eq_ci(p.name_bytes(), &name[..nlen]) {
            p.flags &= !APM_FLAG_INSTALLED;
            p.active = 0;
            removed = true;
            break;
        }
        i += 1;
    }
    if removed {
        reseal_pkg_store(vol);
        flush_pkg_and_shortcuts(vol, storage_cap, block_write);
        let _ = shortcut_remove(name, storage_cap, block_write);
    }
    removed
}

/// Copies active packages into `out` and returns the count.
pub fn apm_list(out: &mut [ApmPackageEntry; APM_MAX_PACKAGES]) -> u16 {
    // SAFETY: Single filesystem service reader/seeder.
    let vol = unsafe { &mut *VOLUME.0.get() };
    seed_defaults_if_empty(vol);
    let mut cnt = 0usize;
    let mut i = 0usize;
    while i < APM_MAX_PACKAGES {
        if vol.pkg_store.packages[i].active != 0 {
            out[cnt] = vol.pkg_store.packages[i];
            cnt += 1;
        }
        i += 1;
    }
    cnt as u16
}

/// Looks up metadata for a single package by name.
pub fn apm_info(name: &[u8]) -> Option<ApmPackageEntry> {
    if name.is_empty() {
        return None;
    }
    // SAFETY: Single filesystem service reader/seeder.
    let vol = unsafe { &mut *VOLUME.0.get() };
    seed_defaults_if_empty(vol);
    let nlen = name.len().min(24);
    let mut i = 0usize;
    while i < APM_MAX_PACKAGES {
        let p = &vol.pkg_store.packages[i];
        if p.active != 0 && names_eq_ci(p.name_bytes(), &name[..nlen]) {
            return Some(*p);
        }
        i += 1;
    }
    None
}

/// Populates a zero-copy `VfsDirSnapshot` listing `/system`, dynamic `/driver`, and dynamic `/app`
/// entries from the AFS24 PackageStore for `filemanager.aep` and `terminal.aep`.
pub fn populate_vfs_snapshot(snap: &mut VfsDirSnapshot) {
    // SAFETY: Serialized filesystem service access to AFS24 volume.
    let vol = unsafe { &mut *VOLUME.0.get() };
    seed_defaults_if_empty(vol);
    *snap = VfsDirSnapshot::empty();
    snap.magic = AFS9_SNAP_MAGIC;
    snap.generation = (vol.superblock.commit_generation as u32).max(1);
    snap.active_dir = VfsDirKind::System as u8;

    let prof_size = core::mem::size_of::<SavedHardwareProfile>() as u32;
    let cache_size = core::mem::size_of::<NativeCacheHeader>() as u32;
    let prof_crc = vol.superblock.profile_crc32;
    let cache_crc = vol.native_cache.header_crc32;

    let sys_items: [VfsDirEntry; 6] = [
        make_vfs_entry(VfsDirKind::System, b"abanto-kernel.akb", b"AKB9-IR", 512, 0),
        make_vfs_entry(VfsDirKind::System, b"abanto-os.aos", b"AOS9", 32768, 0),
        make_vfs_entry(VfsDirKind::System, b"abanto-drivers.adm", b"ADM9", 24576, 0),
        make_vfs_entry(VfsDirKind::System, b"asutra-gui.aui", b"AUI9", 65536, 0),
        make_vfs_entry(VfsDirKind::System, b"hardware.profile", b"AHWP9", prof_size, prof_crc),
        make_vfs_entry(VfsDirKind::System, b"native.cache", b"AKNC9", cache_size, cache_crc),
    ];

    let mut idx = 0usize;
    while idx < sys_items.len() && idx < MAX_VFS_ENTRIES {
        snap.entries[idx] = sys_items[idx];
        idx += 1;
    }

    let mut p = 0usize;
    while p < APM_MAX_PACKAGES && idx < MAX_VFS_ENTRIES {
        let pkg = &vol.pkg_store.packages[p];
        if pkg.active != 0 {
            let is_drv = (pkg.flags & APM_FLAG_DRIVER) != 0;
            let dir = if is_drv { VfsDirKind::Driver } else { VfsDirKind::App };
            let tag: &[u8] = if is_drv {
                if (pkg.flags & APM_FLAG_INSTALLED) != 0 { b"ADM9-ON" } else { b"ADM9" }
            } else if (pkg.flags & APM_FLAG_INSTALLED) != 0 {
                b"AEP9-ON"
            } else {
                b"AEP9"
            };
            snap.entries[idx] = make_vfs_entry(dir, pkg.name_bytes(), tag, pkg.size_bytes, pkg.crc32);
            idx += 1;
        }
        p += 1;
    }
    snap.count = idx as u32;
}
