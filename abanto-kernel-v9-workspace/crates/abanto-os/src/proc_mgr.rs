//! Process & Capability Manager (static table, zero heap).

use abanto_abi::CapabilityToken;
use core::cell::UnsafeCell;

pub const MAX_PROCS: usize = 32;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProcRecord {
    pub pid: u16,
    pub active: u8,
    pub sandbox_tier: u8,
    pub cap: CapabilityToken,
}

impl ProcRecord {
    const fn empty() -> Self {
        Self { pid: 0, active: 0, sandbox_tier: 3, cap: CapabilityToken::empty() }
    }
}

struct ProcTable(UnsafeCell<[ProcRecord; MAX_PROCS]>);

// SAFETY: Serialized by Ring-3 process manager service.
unsafe impl Sync for ProcTable {}

static PROCS: ProcTable = ProcTable(UnsafeCell::new([ProcRecord::empty(); MAX_PROCS]));

pub fn init() {
    // SAFETY: Initialization path.
    unsafe { *PROCS.0.get() = [ProcRecord::empty(); MAX_PROCS]; }
}

pub fn register_process(pid: u16, cap: CapabilityToken) -> bool {
    // SAFETY: Process registration.
    let table = unsafe { &mut *PROCS.0.get() };
    let mut i = 0;
    while i < MAX_PROCS {
        if table[i].active == 0 {
            table[i] = ProcRecord { pid, active: 1, sandbox_tier: 3, cap };
            return true;
        }
        i += 1;
    }
    false
}
