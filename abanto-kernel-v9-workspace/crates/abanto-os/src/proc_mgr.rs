//! Process & Capability Manager (SMP-aware static table, zero heap).

use abanto_abi::CapabilityToken;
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

struct ProcManagerState {
    cpu_count: u8,
    procs: [ProcRecord; MAX_PROCS],
}

struct ProcTable(UnsafeCell<ProcManagerState>);

// SAFETY: Serialized by Ring-3 process manager service.
unsafe impl Sync for ProcTable {}

static PROCS: ProcTable = ProcTable(UnsafeCell::new(ProcManagerState {
    cpu_count: 1,
    procs: [ProcRecord::empty(); MAX_PROCS],
}));

pub fn init_with_cores(cpu_count: u8) {
    // SAFETY: Initialization path.
    let st = unsafe { &mut *PROCS.0.get() };
    st.cpu_count = cpu_count.max(1);
    st.procs = [ProcRecord::empty(); MAX_PROCS];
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
