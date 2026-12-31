//! Process & Capability Manager (SMP-aware static table, zero heap).

use abanto_abi::{AbiStatus, CapabilityToken, DriverHandle, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS};
use core::cell::UnsafeCell;

pub const MAX_PROCS: usize = 32;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProcRecord {
    pub pid: u16,
    pub active: u8,
    pub sandbox_tier: u8,
    pub core_affinity: u8,
    pub _pad: [u8; 3],
    pub cap: CapabilityToken,
}

impl ProcRecord {
    const fn empty() -> Self {
        Self {
            pid: 0,
            active: 0,
            sandbox_tier: 3,
            core_affinity: 0,
            _pad: [0; 3],
            cap: CapabilityToken::empty(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OsDriverRecord {
    pub driver_id: u32,
    pub last_detached_id: u32,
    pub class_code: u8,
    pub active: u8,
    pub _pad: [u8; 2],
    pub cap: CapabilityToken,
}

impl OsDriverRecord {
    const fn empty() -> Self {
        Self {
            driver_id: INVALID_DRIVER_ID,
            last_detached_id: INVALID_DRIVER_ID,
            class_code: 0,
            active: 0,
            _pad: [0; 2],
            cap: CapabilityToken::empty(),
        }
    }
}

struct ProcManagerState {
    cpu_count: u8,
    procs: [ProcRecord; MAX_PROCS],
    drivers: [OsDriverRecord; MAX_DRIVER_SLOTS],
}

struct ProcTable(UnsafeCell<ProcManagerState>);

// SAFETY: Serialized by Ring-3 process manager service.
unsafe impl Sync for ProcTable {}

static PROCS: ProcTable = ProcTable(UnsafeCell::new(ProcManagerState {
    cpu_count: 1,
    procs: [ProcRecord::empty(); MAX_PROCS],
    drivers: [OsDriverRecord::empty(); MAX_DRIVER_SLOTS],
}));

pub fn init_with_cores(cpu_count: u8) {
    // SAFETY: Initialization path.
    let st = unsafe { &mut *PROCS.0.get() };
    st.cpu_count = cpu_count.max(1);
    st.procs = [ProcRecord::empty(); MAX_PROCS];
    st.drivers = [OsDriverRecord::empty(); MAX_DRIVER_SLOTS];
}

pub fn init() {
    init_with_cores(1);
}

pub fn register_process(pid: u16, cap: CapabilityToken) -> bool {
    register_process_on_core(pid, 3, 0, cap)
}

pub fn register_process_on_core(pid: u16, sandbox_tier: u8, core_affinity: u8, cap: CapabilityToken) -> bool {
    // SAFETY: Process registration.
    let st = unsafe { &mut *PROCS.0.get() };
    let aff = core_affinity % st.cpu_count.max(1);
    let mut i = 0;
    while i < MAX_PROCS {
        if st.procs[i].active != 0 && st.procs[i].pid == pid {
            st.procs[i] = ProcRecord { pid, active: 1, sandbox_tier, core_affinity: aff, _pad: [0; 3], cap };
            return true;
        }
        if st.procs[i].active == 0 {
            st.procs[i] = ProcRecord { pid, active: 1, sandbox_tier, core_affinity: aff, _pad: [0; 3], cap };
            return true;
        }
        i += 1;
    }
    false
}

pub fn active_count() -> u32 {
    // SAFETY: Read-only scan of process table.
    let st = unsafe { &*PROCS.0.get() };
    let mut count = 0u32;
    let mut i = 0usize;
    while i < MAX_PROCS {
        if st.procs[i].active != 0 {
            count += 1;
        }
        i += 1;
    }
    count
}

pub fn register_hotplug_driver(driver_id: u32, class_code: u8, cap: CapabilityToken) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx >= MAX_DRIVER_SLOTS {
        return AbiStatus::NotFound as i32;
    }
    // SAFETY: Single OS service context managing fixed-size driver table.
    let st = unsafe { &mut *PROCS.0.get() };
    st.drivers[idx].driver_id = driver_id;
    st.drivers[idx].class_code = class_code;
    st.drivers[idx].active = 1;
    st.drivers[idx].cap = cap;
    AbiStatus::Ok as i32
}

pub fn detach_hotplug_driver(driver_id: u32) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx >= MAX_DRIVER_SLOTS {
        return AbiStatus::NotFound as i32;
    }
    // SAFETY: Single OS service context managing fixed-size driver table.
    let st = unsafe { &mut *PROCS.0.get() };
    let rec = &mut st.drivers[idx];
    if rec.active != 0 {
        if rec.driver_id == driver_id {
            rec.last_detached_id = driver_id;
            rec.driver_id = INVALID_DRIVER_ID;
            rec.class_code = 0;
            rec.active = 0;
            rec.cap = CapabilityToken::empty();
            return AbiStatus::Ok as i32;
        }
        return AbiStatus::StaleHandle as i32;
    }
    if rec.last_detached_id == driver_id {
        AbiStatus::StaleHandle as i32
    } else {
        AbiStatus::NotFound as i32
    }
}

pub fn active_driver_count() -> u32 {
    // SAFETY: Read-only scan of fixed OS driver registry.
    let st = unsafe { &*PROCS.0.get() };
    let mut count = 0u32;
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if st.drivers[i].active != 0 {
            count = count.saturating_add(1);
        }
        i += 1;
    }
    count
}
