#![deny(unsafe_op_in_unsafe_fn)]

//! Zero-Heap 30-Day Recycle Bin (`abanto://trash`) ported from v8.0 `trash.rs`.
//! Uses pure static fixed-size arrays (`MAX_TRASH_ENTRIES = 32`), zero-wipe on permanent
//! deletion, `TRSH` binary index serialization with `abanto_abi::ieee_crc32`, and
//! monotonic clock updates delivered strictly via `abanto-abi` IPC/heartbeat messages
//! (zero direct syscalls).

use abanto_abi::ieee_crc32;

pub const MAX_TRASH_ENTRIES: usize = 32;
pub const MAX_TRASH_NAME: usize = 32;
pub const MAX_TRASH_PATH: usize = 64;
pub const DEFAULT_TRASH_RETENTION_DAYS: u16 = 30;
pub const SECS_PER_DAY: u64 = 86_400;

pub const TRASH_DIR_URI: &[u8] = b"abanto://trash";
pub const TRASH_INDEX_URI: &[u8] = b"abanto://trash/index.bin";

const TRASH_MAGIC: u32 = 0x5452_5348; // "TRSH"
const TRASH_VERSION: u16 = 1;
const TRASH_HDR_BYTES: usize = 16;
const TRASH_ENTRY_BYTES: usize = 112;
pub const TRASH_INDEX_BYTES: usize = TRASH_HDR_BYTES + MAX_TRASH_ENTRIES * TRASH_ENTRY_BYTES;

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum TrashItemKind {
    File = 0,
    Folder = 1,
    AepApp = 2,
}

impl TrashItemKind {
    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => TrashItemKind::Folder,
            2 => TrashItemKind::AepApp,
            _ => TrashItemKind::File,
        }
    }

    #[inline]
    pub const fn label(self) -> &'static [u8] {
        match self {
            TrashItemKind::File => b"FILE",
            TrashItemKind::Folder => b"DIR ",
            TrashItemKind::AepApp => b"AEP8",
        }
    }
}

#[derive(Copy, Clone)]
pub struct TrashEntry {
    pub active: bool,
    pub kind: TrashItemKind,
    pub item_name: [u8; MAX_TRASH_NAME],
    pub item_name_len: u8,
    pub original_path: [u8; MAX_TRASH_PATH],
    pub original_path_len: u8,
    pub size_bytes: u32,
    pub deleted_epoch_sec: u64,
}

impl TrashEntry {
    pub const EMPTY: Self = Self {
        active: false,
        kind: TrashItemKind::File,
        item_name: [0; MAX_TRASH_NAME],
        item_name_len: 0,
        original_path: [0; MAX_TRASH_PATH],
        original_path_len: 0,
        size_bytes: 0,
        deleted_epoch_sec: 0,
    };

    #[inline]
    pub fn item_name_bytes(&self) -> &[u8] {
        &self.item_name[..(self.item_name_len as usize).min(MAX_TRASH_NAME)]
    }

    #[inline]
    pub fn original_path_bytes(&self) -> &[u8] {
        &self.original_path[..(self.original_path_len as usize).min(MAX_TRASH_PATH)]
    }

    #[inline]
    pub fn is_expired(&self, now_sec: u64, retention_days: u16) -> bool {
        if !self.active || retention_days == 0 {
            return false;
        }
        now_sec.saturating_sub(self.deleted_epoch_sec) >= u64::from(retention_days) * SECS_PER_DAY
    }

    /// Returns `None` when retention is `0` (keep forever), else remaining whole days.
    #[inline]
    pub fn remaining_days(&self, now_sec: u64, retention_days: u16) -> Option<u32> {
        if retention_days == 0 {
            return None;
        }
        let limit = u64::from(retention_days) * SECS_PER_DAY;
        let elapsed = now_sec.saturating_sub(self.deleted_epoch_sec);
        if elapsed >= limit {
            return Some(0);
        }
        let rem = limit - elapsed;
        let days = (rem + SECS_PER_DAY - 1) / SECS_PER_DAY;
        Some(days.min(u32::MAX as u64) as u32)
    }

    /// Securely wipes metadata bytes on permanent removal.
    pub fn zero_wipe(&mut self) {
        self.active = false;
        self.kind = TrashItemKind::File;
        let mut i = 0usize;
        while i < MAX_TRASH_NAME {
            self.item_name[i] = 0;
            i += 1;
        }
        let mut j = 0usize;
        while j < MAX_TRASH_PATH {
            self.original_path[j] = 0;
            j += 1;
        }
        self.item_name_len = 0;
        self.original_path_len = 0;
        self.size_bytes = 0;
        self.deleted_epoch_sec = 0;
    }
}

pub struct TrashRegistry {
    pub entries: [TrashEntry; MAX_TRASH_ENTRIES],
    pub retention_days: u16,
    pub now_epoch_sec: u64,
    pub purged_total: u32,
}

impl TrashRegistry {
    pub const fn new() -> Self {
        Self {
            entries: [TrashEntry::EMPTY; MAX_TRASH_ENTRIES],
            retention_days: DEFAULT_TRASH_RETENTION_DAYS,
            now_epoch_sec: 0,
            purged_total: 0,
        }
    }

    pub fn seed_defaults(&mut self) {
        if self.active_count() > 0 {
            return;
        }
        let _ = self.move_to_trash(
            TrashItemKind::File,
            b"boot-legacy.cfg",
            b"abanto://system/boot-legacy.cfg",
            4096,
            self.now_epoch_sec,
        );
        let _ = self.move_to_trash(
            TrashItemKind::AepApp,
            b"demo-calc.aep",
            b"abanto://apps/demo-calc.aep",
            32768,
            self.now_epoch_sec,
        );
    }

    pub fn active_count(&self) -> usize {
        let mut cnt = 0usize;
        let mut i = 0usize;
        while i < MAX_TRASH_ENTRIES {
            if self.entries[i].active {
                cnt += 1;
            }
            i += 1;
        }
        cnt
    }

    pub fn total_bytes(&self) -> u64 {
        let mut total = 0u64;
        let mut i = 0usize;
        while i < MAX_TRASH_ENTRIES {
            if self.entries[i].active {
                total = total.saturating_add(self.entries[i].size_bytes as u64);
            }
            i += 1;
        }
        total
    }

    pub fn move_to_trash(
        &mut self,
        kind: TrashItemKind,
        name: &[u8],
        original_path: &[u8],
        size_bytes: u32,
        now_sec: u64,
    ) -> Option<usize> {
        let mut slot = 0usize;
        while slot < MAX_TRASH_ENTRIES {
            if !self.entries[slot].active {
                let mut entry = TrashEntry::EMPTY;
                entry.active = true;
                entry.kind = kind;
                let nlen = name.len().min(MAX_TRASH_NAME);
                entry.item_name[..nlen].copy_from_slice(&name[..nlen]);
                entry.item_name_len = nlen as u8;
                let plen = original_path.len().min(MAX_TRASH_PATH);
                entry.original_path[..plen].copy_from_slice(&original_path[..plen]);
                entry.original_path_len = plen as u8;
                entry.size_bytes = size_bytes;
                entry.deleted_epoch_sec = now_sec;
                self.entries[slot] = entry;
                return Some(slot);
            }
            slot += 1;
        }
        None
    }

    pub fn restore_entry(&mut self, slot: usize) -> Option<TrashEntry> {
        if slot >= MAX_TRASH_ENTRIES || !self.entries[slot].active {
            return None;
        }
        let copy = self.entries[slot];
        self.entries[slot].zero_wipe();
        Some(copy)
    }

    pub fn delete_permanent(&mut self, slot: usize) -> bool {
        if slot >= MAX_TRASH_ENTRIES || !self.entries[slot].active {
            return false;
        }
        self.entries[slot].zero_wipe();
        self.purged_total = self.purged_total.saturating_add(1);
        true
    }

    pub fn empty_trash(&mut self) -> u32 {
        let mut removed = 0u32;
        let mut i = 0usize;
        while i < MAX_TRASH_ENTRIES {
            if self.entries[i].active {
                self.entries[i].zero_wipe();
                removed += 1;
            }
            i += 1;
        }
        self.purged_total = self.purged_total.saturating_add(removed);
        removed
    }

    /// Auto-purges items older than `retention_days` (default 30 days) using IPC epoch seconds.
    pub fn purge_expired(&mut self, now_sec: u64) -> u32 {
        self.now_epoch_sec = now_sec;
        let mut purged = 0u32;
        let mut i = 0usize;
        while i < MAX_TRASH_ENTRIES {
            if self.entries[i].is_expired(now_sec, self.retention_days) {
                self.entries[i].zero_wipe();
                purged += 1;
            }
            i += 1;
        }
        self.purged_total = self.purged_total.saturating_add(purged);
        purged
    }

    /// Serializes the recycle bin index into `out` (`TRSH` header + IEEE CRC32).
    pub fn serialize(&self, out: &mut [u8; TRASH_INDEX_BYTES]) -> usize {
        let mut pos = 0usize;
        out[0..4].copy_from_slice(&TRASH_MAGIC.to_le_bytes());
        out[4..6].copy_from_slice(&TRASH_VERSION.to_le_bytes());
        out[6..8].copy_from_slice(&self.retention_days.to_le_bytes());
        out[8..12].copy_from_slice(&(self.active_count() as u32).to_le_bytes());
        out[12..16].copy_from_slice(&0u32.to_le_bytes());
        pos += TRASH_HDR_BYTES;

        let mut i = 0usize;
        while i < MAX_TRASH_ENTRIES {
            let e = &self.entries[i];
            out[pos] = u8::from(e.active);
            out[pos + 1] = e.kind as u8;
            out[pos + 2] = e.item_name_len;
            out[pos + 3] = e.original_path_len;
            out[pos + 4..pos + 8].copy_from_slice(&e.size_bytes.to_le_bytes());
            out[pos + 8..pos + 16].copy_from_slice(&e.deleted_epoch_sec.to_le_bytes());
            out[pos + 16..pos + 48].copy_from_slice(&e.item_name);
            out[pos + 48..pos + 112].copy_from_slice(&e.original_path);
            pos += TRASH_ENTRY_BYTES;
            i += 1;
        }
        let crc = ieee_crc32(&out[TRASH_HDR_BYTES..pos]);
        out[12..16].copy_from_slice(&crc.to_le_bytes());
        pos
    }

    /// Deserializes and CRC32-verifies a `TRSH` index buffer.
    pub fn deserialize(&mut self, data: &[u8]) -> bool {
        if data.len() < TRASH_INDEX_BYTES {
            return false;
        }
        let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let ver = u16::from_le_bytes([data[4], data[5]]);
        let ret = u16::from_le_bytes([data[6], data[7]]);
        let stored_crc = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
        if magic != TRASH_MAGIC || ver != TRASH_VERSION {
            return false;
        }
        if ieee_crc32(&data[TRASH_HDR_BYTES..TRASH_INDEX_BYTES]) != stored_crc {
            return false;
        }
        self.retention_days = ret;
        let mut pos = TRASH_HDR_BYTES;
        let mut i = 0usize;
        while i < MAX_TRASH_ENTRIES {
            let mut e = TrashEntry::EMPTY;
            e.active = data[pos] != 0;
            e.kind = TrashItemKind::from_u8(data[pos + 1]);
            e.item_name_len = data[pos + 2].min(MAX_TRASH_NAME as u8);
            e.original_path_len = data[pos + 3].min(MAX_TRASH_PATH as u8);
            e.size_bytes = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
            e.deleted_epoch_sec = u64::from_le_bytes([
                data[pos + 8], data[pos + 9], data[pos + 10], data[pos + 11],
                data[pos + 12], data[pos + 13], data[pos + 14], data[pos + 15],
            ]);
            e.item_name.copy_from_slice(&data[pos + 16..pos + 48]);
            e.original_path.copy_from_slice(&data[pos + 48..pos + 112]);
            self.entries[i] = e;
            pos += TRASH_ENTRY_BYTES;
            i += 1;
        }
        true
    }
}
