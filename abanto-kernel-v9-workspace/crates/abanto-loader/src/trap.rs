//! Early fault-guarded CPU exception/trap vectors, non-faulting MMIO probe
//! table (`ex_table`), unified user->kernel syscall gate (`ak_syscall_dispatch`),
//! preemptive 10ms timer IRQ dispatch, and user-mode crash quarantine/recovery
//! for x86_64 (`lidt` + `SYSCALL`), AArch64 (`VBAR_EL1`/`VBAR_EL2` + `svc #0`),
//! and RISC-V 64 (`stvec` + `ecall`). Pure `#![no_std]`, zero heap.

use abanto_abi::{
    AbiStatus, SYS_DMA_ALLOC, SYS_IRQ_ACK, SYS_KLOG, SYS_MAP_MMIO, SYS_PORT_IO, SYS_YIELD,
};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

const MAX_EX_TABLE: usize = 32;

// Internal trampoline return + KSVC user-bridge syscall IDs (extending SYS_MAP_MMIO..SYS_YIELD).
pub const SYS_USER_RETURN: usize = 0;
pub const SYS_KSVC_FREE_DMA: usize = 6;
pub const SYS_KSVC_REG_IRQ: usize = 7;
pub const SYS_KSVC_REG_SUBSYS: usize = 8;
pub const SYS_BLK_READ: usize = 9;
pub const SYS_BLK_WRITE: usize = 10;

// Peripheral / module quarantine indices shared across `trap.rs` and `main.rs`.
pub const PERIPH_STORAGE: usize = 0;
pub const PERIPH_NETWORK: usize = 1;
pub const PERIPH_AUDIO: usize = 2;
pub const PERIPH_GPU: usize = 3;
pub const PERIPH_HYBRID_INPUT: usize = 4;
pub const PERIPH_USB: usize = 5;
pub const PERIPH_PS2: usize = 6;
pub const PERIPH_I2C: usize = 7;
pub const MAX_PERIPH_CLASSES: usize = 8;
pub const PERIPH_OS: usize = 8;
pub const PERIPH_GUI: usize = 9;
pub const PERIPH_APP: usize = 10;
pub const PERIPH_UNKNOWN_SANDBOX: usize = 11;
pub const TOTAL_QUARANTINE_SLOTS: usize = 12;

pub static PERIPH_QUARANTINED: [AtomicBool; TOTAL_QUARANTINE_SLOTS] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];

pub static KERNEL_RECOVERY_SP: AtomicU64 = AtomicU64::new(0);
pub static KERNEL_RECOVERY_PC: AtomicU64 = AtomicU64::new(0);

#[no_mangle]
pub static mut ABANTO_KERNEL_RECOVERY_SP: u64 = 0;
#[no_mangle]
pub static mut ABANTO_KERNEL_RECOVERY_PC: u64 = 0;
#[no_mangle]
pub static mut ABANTO_X86_SYSCALL_KSTACK: u64 = 0;
#[no_mangle]
pub static mut ABANTO_X86_SYSCALL_URSP: u64 = 0;

const MAX_RECOVERY_DEPTH: usize = 4;

#[derive(Clone, Copy)]
struct RecoveryFrame {
    sp: u64,
    pc: u64,
    slot: usize,
}

impl RecoveryFrame {
    const fn empty() -> Self {
        Self {
            sp: 0,
            pc: 0,
            slot: usize::MAX,
        }
    }
}

struct SyncRecoveryStack(UnsafeCell<[RecoveryFrame; MAX_RECOVERY_DEPTH]>);
// SAFETY: Protected by BSP sequential sandbox entry / depth counter and IRQ-safe save/restore.
unsafe impl Sync for SyncRecoveryStack {}

static RECOVERY_STACK: SyncRecoveryStack =
    SyncRecoveryStack(UnsafeCell::new([RecoveryFrame::empty(); MAX_RECOVERY_DEPTH]));
static RECOVERY_DEPTH: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_SANDBOX_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static SYSCALL_ARG3: AtomicU64 = AtomicU64::new(0);
static USER_FAULT_RECOVERIES: AtomicU64 = AtomicU64::new(0);
static SYSCALL_COUNT: AtomicU64 = AtomicU64::new(0);
static IRQ_ACK_COUNT: AtomicU64 = AtomicU64::new(0);
static TIMER_TICK_COUNT: AtomicU64 = AtomicU64::new(0);
static PREEMPT_SLICE_TASK: AtomicU32 = AtomicU32::new(0);
static PREEMPT_ACTIVE_TASKS: AtomicU32 = AtomicU32::new(5);
static PREEMPT_NEED_RESCHED: AtomicBool = AtomicBool::new(false);
static TIMER_INTERVAL_TICKS: AtomicU64 = AtomicU64::new(0);

// Dynamic interrupt controller info for timer/IRQ EOI (zero hardcoded MMIO addresses).
static INTC_MMIO_BASE: AtomicU64 = AtomicU64::new(0);
static X86_X2APIC_ACTIVE: AtomicBool = AtomicBool::new(false);
static TIMER_CONFIGURED: AtomicBool = AtomicBool::new(false);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UserCallFrame {
    pub entry: u64,
    pub user_sp: u64,
    pub a0: u64,
    pub a1: u64,
    pub a2: u64,
    pub a3: u64,
    pub a4: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExTableEntry {
    pub fault_pc: u64,
    pub fixup_pc: u64,
}

impl ExTableEntry {
    pub const fn empty() -> Self {
        Self {
            fault_pc: 0,
            fixup_pc: 0,
        }
    }
}

struct SyncExTable(UnsafeCell<[ExTableEntry; MAX_EX_TABLE]>);
// SAFETY: Populated once during single-core early trap init before secondary cores start.
unsafe impl Sync for SyncExTable {}

static EX_TABLE: SyncExTable = SyncExTable(UnsafeCell::new([ExTableEntry::empty(); MAX_EX_TABLE]));
static EX_TABLE_LEN: AtomicU32 = AtomicU32::new(0);
static EX_TABLE_READY: AtomicBool = AtomicBool::new(false);
static TRAPS_INSTALLED: AtomicBool = AtomicBool::new(false);
static TRAP_COUNT: AtomicU64 = AtomicU64::new(0);
static LAST_TRAP_VECTOR: AtomicU64 = AtomicU64::new(0);
static LAST_TRAP_PC: AtomicU64 = AtomicU64::new(0);
static LAST_TRAP_ADDR: AtomicU64 = AtomicU64::new(0);

/// Returns total trapped exceptions handled since early vector installation.
#[inline]
#[allow(dead_code)]
pub fn trap_count() -> u64 {
    TRAP_COUNT.load(Ordering::Acquire)
}

/// Returns whether early CPU exception/trap vectors are active.
#[inline]
#[allow(dead_code)]
pub fn traps_active() -> bool {
    TRAPS_INSTALLED.load(Ordering::Acquire)
}

/// Returns `(vector_or_cause, fault_pc, fault_addr)` of the most recent trapped fault.
#[inline]
#[allow(dead_code)]
pub fn last_trap_info() -> (u64, u64, u64) {
    (
        LAST_TRAP_VECTOR.load(Ordering::Acquire),
        LAST_TRAP_PC.load(Ordering::Acquire),
        LAST_TRAP_ADDR.load(Ordering::Acquire),
    )
}

/// Returns total user->kernel syscalls dispatched via `ak_syscall_dispatch`.
#[inline]
#[allow(dead_code)]
pub fn syscall_count() -> u64 {
    SYSCALL_COUNT.load(Ordering::Acquire)
}

/// Returns total user-mode faults cleanly quarantined & recovered without halting.
#[inline]
#[allow(dead_code)]
pub fn user_fault_recoveries() -> u64 {
    USER_FAULT_RECOVERIES.load(Ordering::Acquire)
}

/// Returns total 10ms preemptive timer ticks observed.
#[inline]
#[allow(dead_code)]
pub fn timer_tick_count() -> u64 {
    TIMER_TICK_COUNT.load(Ordering::Acquire)
}

/// Returns current preemptive time-slice task index.
#[inline]
#[allow(dead_code)]
pub fn current_preempt_task() -> u32 {
    PREEMPT_SLICE_TASK.load(Ordering::Acquire)
}

#[inline]
#[allow(dead_code)]
pub fn set_preempt_task_count(tasks: u32) {
    PREEMPT_ACTIVE_TASKS.store(tasks.max(1), Ordering::Release);
}

#[inline]
pub fn configure_timer_state(intc_base: u64, x2apic: bool, interval_ticks: u64) {
    INTC_MMIO_BASE.store(intc_base, Ordering::Release);
    X86_X2APIC_ACTIVE.store(x2apic, Ordering::Release);
    if interval_ticks > 0 {
        TIMER_INTERVAL_TICKS.store(interval_ticks, Ordering::Release);
    }
    TIMER_CONFIGURED.store(true, Ordering::Release);
}

/// Returns whether the CPU is currently inside a sandboxed user-mode invocation.
#[inline]
pub fn in_user_sandbox() -> bool {
    RECOVERY_DEPTH.load(Ordering::Acquire) > 0
}

#[inline]
pub fn current_recovery_depth() -> usize {
    RECOVERY_DEPTH.load(Ordering::Acquire)
}

/// Saves previous recovery slot and activates `slot` for an upcoming user-mode call.
pub fn push_sandbox_context(slot: usize) -> bool {
    let depth = RECOVERY_DEPTH.load(Ordering::Acquire);
    if depth >= MAX_RECOVERY_DEPTH {
        return false;
    }
    // SAFETY: Synchronize recovery pointers before pushing nested frame.
    let (prev_sp, prev_pc) = unsafe {
        let sp = KERNEL_RECOVERY_SP.load(Ordering::Acquire).max(ABANTO_KERNEL_RECOVERY_SP);
        let pc = KERNEL_RECOVERY_PC.load(Ordering::Acquire).max(ABANTO_KERNEL_RECOVERY_PC);
        (sp, pc)
    };
    let prev_slot = ACTIVE_SANDBOX_SLOT.load(Ordering::Acquire);
    // SAFETY: `depth < MAX_RECOVERY_DEPTH` and serialized around sandbox transitions.
    unsafe {
        let stk = &mut *RECOVERY_STACK.0.get();
        stk[depth] = RecoveryFrame {
            sp: prev_sp,
            pc: prev_pc,
            slot: prev_slot,
        };
    }
    ACTIVE_SANDBOX_SLOT.store(slot, Ordering::Release);
    RECOVERY_DEPTH.store(depth + 1, Ordering::Release);
    true
}

/// Restores outer recovery slot after returning or recovering from a user-mode call.
pub fn pop_sandbox_context() {
    let depth = RECOVERY_DEPTH.load(Ordering::Acquire);
    if depth == 0 {
        ACTIVE_SANDBOX_SLOT.store(usize::MAX, Ordering::Release);
        return;
    }
    let new_depth = depth - 1;
    // SAFETY: Matches `push_sandbox_context` stack discipline.
    let prev = unsafe { (*RECOVERY_STACK.0.get())[new_depth] };
    RECOVERY_DEPTH.store(new_depth, Ordering::Release);
    ACTIVE_SANDBOX_SLOT.store(prev.slot, Ordering::Release);
    KERNEL_RECOVERY_SP.store(prev.sp, Ordering::Release);
    KERNEL_RECOVERY_PC.store(prev.pc, Ordering::Release);
    // SAFETY: Single-owner recovery globals synchronized across trap exit.
    unsafe {
        ABANTO_KERNEL_RECOVERY_SP = prev.sp;
        ABANTO_KERNEL_RECOVERY_PC = prev.pc;
        #[cfg(target_arch = "x86_64")]
        {
            if prev.sp != 0 {
                TSS64.rsp0 = prev.sp;
                ABANTO_X86_SYSCALL_KSTACK = prev.sp.saturating_sub(1024);
            }
        }
    }
}

/// Marks the currently executing `.adm` driver or `.aep` app slot as quarantined.
#[inline]
fn mark_active_slot_quarantined() {
    let slot = ACTIVE_SANDBOX_SLOT.load(Ordering::Acquire);
    if slot < TOTAL_QUARANTINE_SLOTS {
        PERIPH_QUARANTINED[slot].store(true, Ordering::Release);
    } else {
        PERIPH_QUARANTINED[PERIPH_UNKNOWN_SANDBOX].store(true, Ordering::Release);
    }
    USER_FAULT_RECOVERIES.fetch_add(1, Ordering::AcqRel);
}

#[inline]
#[allow(dead_code)]
pub fn register_recovery_point(sp: u64, pc: u64) {
    KERNEL_RECOVERY_SP.store(sp, Ordering::Release);
    KERNEL_RECOVERY_PC.store(pc, Ordering::Release);
    // SAFETY: Updated prior to entering user mode.
    unsafe {
        ABANTO_KERNEL_RECOVERY_SP = sp;
        ABANTO_KERNEL_RECOVERY_PC = pc;
    }
}

#[inline]
pub fn ack_active_irq(irq_vector: u32) {
    let _ = irq_vector;
    IRQ_ACK_COUNT.fetch_add(1, Ordering::AcqRel);
    #[cfg(target_arch = "x86_64")]
    {
        if X86_X2APIC_ACTIVE.load(Ordering::Acquire) {
            // SAFETY: x2APIC EOI MSR (`0x80B`) write = 0.
            unsafe {
                core::arch::asm!(
                    "wrmsr",
                    in("ecx") 0x80Bu32,
                    in("eax") 0u32,
                    in("edx") 0u32,
                    options(nomem, nostack, preserves_flags),
                );
            }
        } else {
            let lapic = INTC_MMIO_BASE.load(Ordering::Acquire);
            if lapic != 0 {
                let eoi_va = crate::hhdm_or_ident(lapic.saturating_add(0x00B0));
                // SAFETY: Validated Local APIC EOI register mapped via HHDM/identity MMIO.
                unsafe { core::ptr::write_volatile(eoi_va as *mut u32, 0) };
            }
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        let intc = INTC_MMIO_BASE.load(Ordering::Acquire);
        if intc != 0 && irq_vector != 0 {
            let eoir_va = crate::hhdm_or_ident(intc.saturating_add(0x1010));
            // SAFETY: Best-effort GICC_EOIR write when GIC MMIO base is active.
            unsafe { core::ptr::write_volatile(eoir_va as *mut u32, irq_vector) };
        }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // Clear pending supervisor software interrupt bit if set.
        // SAFETY: CSR `sip` bit 1 (`SSIP`) is supervisor-writable.
        unsafe {
            core::arch::asm!("csrc sip, {}", in(reg) 2usize, options(nomem, nostack));
        }
    }
}

/// Executes 10ms preemptive time-slice accounting and re-arms one-shot arch timers.
#[no_mangle]
pub extern "C" fn abanto_preempt_timer_tick() {
    TIMER_TICK_COUNT.fetch_add(1, Ordering::AcqRel);
    let tasks = PREEMPT_ACTIVE_TASKS.load(Ordering::Acquire).max(1);
    let cur = PREEMPT_SLICE_TASK.load(Ordering::Acquire);
    PREEMPT_SLICE_TASK.store((cur.wrapping_add(1)) % tasks, Ordering::Release);
    PREEMPT_NEED_RESCHED.store(true, Ordering::Release);

    #[cfg(target_arch = "x86_64")]
    {
        ack_active_irq(32);
    }

    #[cfg(target_arch = "aarch64")]
    {
        let interval = TIMER_INTERVAL_TICKS.load(Ordering::Acquire);
        if interval > 0 {
            // SAFETY: Re-arm ARMv8 virtual timer (`CNTV_TVAL_EL0`) for the next 10ms slice.
            unsafe {
                core::arch::asm!(
                    "msr cntv_tval_el0, {}",
                    "isb",
                    in(reg) interval,
                    options(nomem, nostack, preserves_flags),
                );
            }
        }
    }

    #[cfg(target_arch = "riscv64")]
    {
        let interval = TIMER_INTERVAL_TICKS.load(Ordering::Acquire);
        if interval > 0 {
            let now: u64;
            // SAFETY: Reading `time` CSR is permitted in S-mode.
            unsafe {
                core::arch::asm!("csrr {}, time", out(reg) now, options(nomem, nostack, preserves_flags));
            }
            sbi_set_timer(now.saturating_add(interval));
        }
    }
}

/// Issues RISC-V SBI `TIME` (`eid = 0x54494D45`, `fid = 0`) `sbi_set_timer` call
/// with automatic legacy SBI v0.1 (`eid = 0x00`) fallback.
#[cfg(target_arch = "riscv64")]
#[inline]
pub fn sbi_set_timer(stime_value: u64) {
    let err: usize;
    // SAFETY: Standard SBI TIME extension `ecall` from S-mode to M-mode OpenSBI.
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") 0x5449_4D45usize,
            in("a6") 0usize,
            inout("a0") stime_value as usize => err,
            lateout("a1") _,
            options(nostack),
        );
    }
    if (err as isize) != 0 {
        let _leg: usize;
        // SAFETY: Legacy SBI v0.1 `set_timer` (`eid = 0x00`).
        unsafe {
            core::arch::asm!(
                "ecall",
                in("a7") 0usize,
                in("a6") 0usize,
                inout("a0") stime_value as usize => _leg,
                lateout("a1") _,
                options(nostack),
            );
        }
    }
}

/// Unified syscall dispatcher invoked from user-mode `syscall` / `svc #0` / `ecall`.
#[no_mangle]
pub extern "C" fn ak_syscall_dispatch(id: usize, arg0: u64, arg1: u64, arg2: u64) -> isize {
    SYSCALL_COUNT.fetch_add(1, Ordering::AcqRel);
    match id {
        SYS_MAP_MMIO => crate::syscall_map_mmio(arg0, arg1, arg2),
        SYS_DMA_ALLOC => crate::syscall_dma_alloc(arg0 as usize, arg1 as usize, arg2),
        SYS_IRQ_ACK => {
            ack_active_irq(arg0 as u32);
            AbiStatus::Ok as isize
        }
        SYS_KLOG => crate::syscall_klog(arg0 as u32, arg1 as *const u8, arg2 as usize),
        SYS_YIELD => {
            let tasks = PREEMPT_ACTIVE_TASKS.load(Ordering::Acquire).max(1);
            let cur = PREEMPT_SLICE_TASK.load(Ordering::Acquire);
            let next = (cur.wrapping_add(1)) % tasks;
            PREEMPT_SLICE_TASK.store(next, Ordering::Release);
            PREEMPT_NEED_RESCHED.store(false, Ordering::Release);
            core::hint::spin_loop();
            next as isize
        }
        SYS_KSVC_FREE_DMA => crate::syscall_free_dma(arg0 as *mut u8, arg1 as usize),
        SYS_KSVC_REG_IRQ => {
            let ctx = SYSCALL_ARG3.load(Ordering::Acquire);
            crate::syscall_reg_irq(arg0, arg1 as u32, arg2, ctx)
        }
        SYS_KSVC_REG_SUBSYS => crate::syscall_reg_subsys(arg0 as u32, arg1, arg2 as u32),
        SYS_BLK_READ => {
            let len = SYSCALL_ARG3.load(Ordering::Acquire) as usize;
            crate::syscall_blk_read(arg0, arg1, arg2, len)
        }
        SYS_BLK_WRITE => {
            let len = SYSCALL_ARG3.load(Ordering::Acquire) as usize;
            crate::syscall_blk_write(arg0, arg1, arg2, len)
        }
        SYS_PORT_IO => crate::syscall_port_io(arg0 as u16, arg1 as u32, arg2 as u8),
        _ => AbiStatus::UnsupportedOp as isize,
    }
}

/// Registers an explicit `(fault_pc, fixup_pc)` recovery entry in the exception table.
pub fn register_ex_fixup(fault_pc: u64, fixup_pc: u64) -> bool {
    if fault_pc == 0 || fixup_pc == 0 {
        return false;
    }
    let idx = EX_TABLE_LEN.load(Ordering::Acquire) as usize;
    if idx >= MAX_EX_TABLE {
        return false;
    }
    // SAFETY: Registration runs sequentially before concurrent probes execute.
    let tbl = unsafe { &mut *EX_TABLE.0.get() };
    let mut i = 0usize;
    while i < idx {
        if tbl[i].fault_pc == fault_pc {
            tbl[i].fixup_pc = fixup_pc;
            return true;
        }
        i += 1;
    }
    tbl[idx] = ExTableEntry { fault_pc, fixup_pc };
    EX_TABLE_LEN.store((idx + 1) as u32, Ordering::Release);
    true
}

/// Looks up a registered recovery PC for a faulting instruction address.
#[inline]
pub fn lookup_ex_fixup(fault_pc: u64) -> Option<u64> {
    let n = (EX_TABLE_LEN.load(Ordering::Acquire) as usize).min(MAX_EX_TABLE);
    // SAFETY: `tbl` entries below `n` are immutable after registration.
    let tbl = unsafe { &*EX_TABLE.0.get() };
    let mut i = 0usize;
    while i < n {
        if tbl[i].fault_pc == fault_pc {
            return Some(tbl[i].fixup_pc);
        }
        i += 1;
    }
    None
}

#[inline]
fn record_trap(vec_or_cause: u64, fault_pc: u64, fault_addr: u64) {
    TRAP_COUNT.fetch_add(1, Ordering::AcqRel);
    LAST_TRAP_VECTOR.store(vec_or_cause, Ordering::Release);
    LAST_TRAP_PC.store(fault_pc, Ordering::Release);
    LAST_TRAP_ADDR.store(fault_addr, Ordering::Release);
}

// ============================================================================
// x86_64: GDT+TSS + 256-entry IDT (`lidt`) + `SYSCALL` MSRs + `iretq` sandbox
// ============================================================================
#[cfg(target_arch = "x86_64")]
pub const X86_KCODE_SEL: u16 = 0x08;
#[cfg(target_arch = "x86_64")]
pub const X86_KDATA_SEL: u16 = 0x10;
#[cfg(target_arch = "x86_64")]
pub const X86_UDATA_SEL: u16 = 0x1B; // 0x18 | RPL 3
#[cfg(target_arch = "x86_64")]
pub const X86_UCODE_SEL: u16 = 0x23; // 0x20 | RPL 3
#[cfg(target_arch = "x86_64")]
const X86_TSS_SEL: u16 = 0x28;

#[cfg(target_arch = "x86_64")]
#[repr(C, packed)]
struct Tss64 {
    reserved0: u32,
    rsp0: u64,
    rsp1: u64,
    rsp2: u64,
    reserved1: u64,
    ist1: u64,
    ist2: u64,
    ist3: u64,
    ist4: u64,
    ist5: u64,
    ist6: u64,
    ist7: u64,
    reserved2: u64,
    reserved3: u16,
    iopb_offset: u16,
}

#[cfg(target_arch = "x86_64")]
static mut TSS64: Tss64 = Tss64 {
    reserved0: 0,
    rsp0: 0,
    rsp1: 0,
    rsp2: 0,
    reserved1: 0,
    ist1: 0,
    ist2: 0,
    ist3: 0,
    ist4: 0,
    ist5: 0,
    ist6: 0,
    ist7: 0,
    reserved2: 0,
    reserved3: 0,
    iopb_offset: 104,
};

#[cfg(target_arch = "x86_64")]
#[repr(C, align(16))]
struct SyncGdt64(UnsafeCell<[u64; 8]>);
// SAFETY: Initialized on BSP prior to loading GDTR/TR.
#[cfg(target_arch = "x86_64")]
unsafe impl Sync for SyncGdt64 {}

#[cfg(target_arch = "x86_64")]
static GDT64: SyncGdt64 = SyncGdt64(UnsafeCell::new([0u64; 8]));

#[cfg(target_arch = "x86_64")]
#[repr(C, packed)]
struct Gdtr64 {
    limit: u16,
    base: u64,
}

#[cfg(target_arch = "x86_64")]
static X86_GDT_READY: AtomicBool = AtomicBool::new(false);

#[cfg(target_arch = "x86_64")]
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IdtEntry64 {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    zero: u32,
}

#[cfg(target_arch = "x86_64")]
impl IdtEntry64 {
    const fn empty() -> Self {
        Self {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            zero: 0,
        }
    }

    fn set(&mut self, handler: u64, selector: u16, type_attr: u8) {
        self.offset_low = handler as u16;
        self.selector = selector;
        self.ist = 0;
        self.type_attr = type_attr;
        self.offset_mid = (handler >> 16) as u16;
        self.offset_high = (handler >> 32) as u32;
        self.zero = 0;
    }
}

#[cfg(target_arch = "x86_64")]
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Idtr64 {
    limit: u16,
    base: u64,
}

#[cfg(target_arch = "x86_64")]
struct SyncIdt(UnsafeCell<[IdtEntry64; 256]>);
// SAFETY: Initialized on BSP prior to loading IDTR on any CPU.
#[cfg(target_arch = "x86_64")]
unsafe impl Sync for SyncIdt {}

#[cfg(target_arch = "x86_64")]
static IDT64: SyncIdt = SyncIdt(UnsafeCell::new([IdtEntry64::empty(); 256]));
#[cfg(target_arch = "x86_64")]
static IDTR64_ADDR: AtomicU64 = AtomicU64::new(0);
#[cfg(target_arch = "x86_64")]
static IDTR64_LIMIT: AtomicU32 = AtomicU32::new(0);
#[cfg(target_arch = "x86_64")]
static X86_IDT_READY: AtomicBool = AtomicBool::new(false);

#[cfg(target_arch = "x86_64")]
#[repr(C)]
struct X86TrapFrame {
    rbx: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rax: u64,
    vector: u64,
    err_code: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
extern "sysv64" fn abanto_x86_syscall_c_dispatch(
    id: usize,
    arg0: u64,
    arg1: u64,
    arg2: u64,
    arg3: u64,
) -> isize {
    SYSCALL_ARG3.store(arg3, Ordering::Release);
    ak_syscall_dispatch(id, arg0, arg1, arg2)
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
extern "C" fn abanto_x86_trap_dispatch(frame_ptr: *mut X86TrapFrame) {
    if frame_ptr.is_null() {
        return;
    }
    // SAFETY: Assembly stub allocates and passes a valid `X86TrapFrame` on stack.
    let frame = unsafe { &mut *frame_ptr };
    let from_user = (frame.cs & 3) == 3;

    // 10ms Local APIC timer interrupt (vector 0x20 = 32)
    if frame.vector == 32 {
        abanto_preempt_timer_tick();
        return;
    }

    // External or spurious APIC/PIC interrupts (vectors >= 32, excluding user int 0x80 gate)
    if frame.vector >= 32 && frame.vector != 0x80 {
        if frame.vector != 255 {
            ack_active_irq(frame.vector as u32);
        }
        return;
    }

    // Legacy int 0x80 user-mode syscall compatibility gate (CS RPL == 3 check)
    if from_user && frame.vector == 0x80 {
        SYSCALL_ARG3.store(frame.r10, Ordering::Release);
        let id = frame.rax as usize;
        if id == SYS_USER_RETURN {
            // SAFETY: Single-core active sandbox recovery globals populated in trampoline.
            let rec_sp = unsafe { ABANTO_KERNEL_RECOVERY_SP }.max(KERNEL_RECOVERY_SP.load(Ordering::Acquire));
            let rec_pc = unsafe { ABANTO_KERNEL_RECOVERY_PC }.max(KERNEL_RECOVERY_PC.load(Ordering::Acquire));
            if rec_sp != 0 && rec_pc != 0 {
                frame.rax = frame.rdi;
                frame.rip = rec_pc;
                frame.rsp = rec_sp;
                frame.cs = X86_KCODE_SEL as u64;
                frame.ss = X86_KDATA_SEL as u64;
                frame.rflags = 0x0202;
                return;
            }
        }
        let ret = ak_syscall_dispatch(id, frame.rdi, frame.rsi, frame.rdx);
        frame.rax = ret as u64;
        return;
    }

    let mut cr2: u64 = 0;
    if frame.vector == 14 {
        // SAFETY: Reading CR2 on #PF retrieves the faulting linear address.
        unsafe {
            core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
        }
    }
    record_trap(frame.vector, frame.rip, cr2);
    if let Some(fixup) = lookup_ex_fixup(frame.rip) {
        // Non-faulting MMIO probe hit: redirect RIP to fixup handler & flag failure in `rdx`.
        frame.rip = fixup;
        frame.rdx = 1;
        return;
    }

    // User-mode `.adm` driver or `.aep` app exception/page-fault (CS RPL == 3):
    // quarantine the active peripheral/module slot and recover cleanly to kernel mode.
    if from_user {
        mark_active_slot_quarantined();
        // SAFETY: Single-core active sandbox recovery globals populated in trampoline.
        let rec_sp = unsafe { ABANTO_KERNEL_RECOVERY_SP }.max(KERNEL_RECOVERY_SP.load(Ordering::Acquire));
        let rec_pc = unsafe { ABANTO_KERNEL_RECOVERY_PC }.max(KERNEL_RECOVERY_PC.load(Ordering::Acquire));
        if rec_sp != 0 && rec_pc != 0 {
            frame.rax = (-14i64) as u64;
            frame.rip = rec_pc;
            frame.rsp = rec_sp;
            frame.cs = X86_KCODE_SEL as u64;
            frame.ss = X86_KDATA_SEL as u64;
            frame.rflags = 0x0202;
            return;
        }
    }

    // Fatal unguarded kernel fault: halt safely in a low-power loop instead of triple-faulting.
    loop {
        // SAFETY: Disabling interrupts and halting prevents cascading kernel faults.
        unsafe { core::arch::asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".intel_syntax noprefix",
    ".global abanto_x86_isr_common",
    "abanto_x86_isr_common:",
    "push rax",
    "push rcx",
    "push rdx",
    "push rsi",
    "push rdi",
    "push r8",
    "push r9",
    "push r10",
    "push r11",
    "push rbx",
    "mov rcx, rsp",
    "mov rdi, rsp",
    "mov rbx, rsp",
    "and rsp, -16",
    "sub rsp, 32",
    "call abanto_x86_trap_dispatch",
    "mov rsp, rbx",
    // Restore kernel data segments if returning to Ring 0, or user segments if Ring 3 (frame.cs is at +104).
    "test qword ptr [rsp + 104], 3",
    "jnz 1f",
    "mov ax, 0x10",
    "mov ds, ax",
    "mov es, ax",
    "jmp 2f",
    "1:",
    "mov ax, 0x1B",
    "mov ds, ax",
    "mov es, ax",
    "2:",
    "pop rbx",
    "pop r11",
    "pop r10",
    "pop r9",
    "pop r8",
    "pop rdi",
    "pop rsi",
    "pop rdx",
    "pop rcx",
    "pop rax",
    "add rsp, 16",
    "iretq",

    // SYSCALL entry (`IA32_LSTAR`): rax=id, rdi=arg0, rsi=arg1, rdx=arg2, r10=arg3
    // On entry: rcx=user_rip, r11=user_rflags, rsp=user_rsp, IF=0.
    ".global abanto_x86_syscall_entry",
    "abanto_x86_syscall_entry:",
    "test rax, rax",
    "jnz 3f",
    // SYS_USER_RETURN (rax == 0): return cleanly to saved kernel recovery stack/PC with arg0 in rax.
    "mov ax, 0x10",
    "mov ds, ax",
    "mov es, ax",
    "mov rax, rdi",
    "mov rsp, qword ptr [rip + ABANTO_KERNEL_RECOVERY_SP]",
    "jmp qword ptr [rip + ABANTO_KERNEL_RECOVERY_PC]",
    "3:",
    "mov qword ptr [rip + ABANTO_X86_SYSCALL_URSP], rsp",
    "mov rsp, qword ptr [rip + ABANTO_X86_SYSCALL_KSTACK]",
    "push qword ptr [rip + ABANTO_X86_SYSCALL_URSP]",
    "push rcx",
    "push r11",
    "mov r8, r10",   // arg3 -> 5th SysV arg
    "mov rcx, rdx",  // arg2 -> 4th SysV arg
    "mov rdx, rsi",  // arg1 -> 3rd SysV arg
    "mov rsi, rdi",  // arg0 -> 2nd SysV arg
    "mov rdi, rax",  // id   -> 1st SysV arg
    "mov ax, 0x10",
    "mov ds, ax",
    "mov es, ax",
    "push rbp",
    "mov rbp, rsp",
    "and rsp, -16",
    "call abanto_x86_syscall_c_dispatch",
    "mov rsp, rbp",
    "pop rbp",
    "pop r11",
    "pop rcx",
    "pop rsp",
    "sysretq",

    // User-mode entry trampoline (`extern "sysv64" fn(*const UserCallFrame) -> i32`)
    // `rdi` = *const UserCallFrame { +0: entry, +8: user_sp, +16: a0, +24: a1, +32: a2, +40: a3, +48: a4 }
    ".global abanto_x86_enter_user_mode",
    ".global abanto_x86_recovery_resume",
    "abanto_x86_enter_user_mode:",
    "pushfq",
    "push rbx",
    "push rbp",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov qword ptr [rip + ABANTO_KERNEL_RECOVERY_SP], rsp",
    "lea rax, [rip + abanto_x86_recovery_resume]",
    "mov qword ptr [rip + ABANTO_KERNEL_RECOVERY_PC], rax",
    "mov r10, rdi",             // save UserCallFrame ptr in r10
    "mov r11, [r10 + 0]",       // entry
    "mov r12, [r10 + 8]",       // user_sp
    "mov rdi, [r10 + 16]",      // a0
    "mov rsi, [r10 + 24]",      // a1
    "mov rdx, [r10 + 32]",      // a2
    "mov rcx, [r10 + 40]",      // a3
    "mov r8,  [r10 + 48]",      // a4
    // Prepare iretq frame on kernel stack: SS, RSP, RFLAGS, CS, RIP
    "push 0x1B",                // User SS
    "push r12",                 // User RSP (already has abanto_user_exit_stub return addr on top)
    "push 0x0202",              // RFLAGS (IF=1 for 10ms timer preemption)
    "push 0x23",                // User CS (64-bit Ring 3)
    "push r11",                 // User RIP
    "xor eax, eax",
    "xor r9d, r9d",
    "xor r10d, r10d",
    "xor r11d, r11d",
    "mov ax, 0x1B",
    "mov ds, ax",
    "mov es, ax",
    "iretq",
    "abanto_x86_recovery_resume:",
    "mov cx, 0x10",
    "mov ds, cx",
    "mov es, cx",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbp",
    "pop rbx",
    "popfq",
    "ret",

    ".global abanto_x86_isr_de",
    "abanto_x86_isr_de:",
    "push 0",
    "push 0",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_ud",
    "abanto_x86_isr_ud:",
    "push 0",
    "push 6",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_df",
    "abanto_x86_isr_df:",
    "push 8",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_np",
    "abanto_x86_isr_np:",
    "push 11",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_ss",
    "abanto_x86_isr_ss:",
    "push 12",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_gp",
    "abanto_x86_isr_gp:",
    "push 13",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_pf",
    "abanto_x86_isr_pf:",
    "push 14",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_ac",
    "abanto_x86_isr_ac:",
    "push 17",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_mc",
    "abanto_x86_isr_mc:",
    "push 0",
    "push 18",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_timer",
    "abanto_x86_isr_timer:",
    "push 0",
    "push 32",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_syscall80",
    "abanto_x86_isr_syscall80:",
    "push 0",
    "push 0x80",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_isr_generic",
    "abanto_x86_isr_generic:",
    "push 0",
    "push 255",
    "jmp abanto_x86_isr_common",

    ".global abanto_x86_probe_rd8_fault",
    ".global abanto_x86_probe_rd8_fixup",
    ".global abanto_x86_probe_rd8",
    "abanto_x86_probe_rd8:",
    "xor edx, edx",
    "xor eax, eax",
    "abanto_x86_probe_rd8_fault:",
    "mov al, byte ptr [rcx]",
    "abanto_x86_probe_rd8_fixup:",
    "ret",

    ".global abanto_x86_probe_rd16_fault",
    ".global abanto_x86_probe_rd16_fixup",
    ".global abanto_x86_probe_rd16",
    "abanto_x86_probe_rd16:",
    "xor edx, edx",
    "xor eax, eax",
    "abanto_x86_probe_rd16_fault:",
    "mov ax, word ptr [rcx]",
    "abanto_x86_probe_rd16_fixup:",
    "ret",

    ".global abanto_x86_probe_rd32_fault",
    ".global abanto_x86_probe_rd32_fixup",
    ".global abanto_x86_probe_rd32",
    "abanto_x86_probe_rd32:",
    "xor edx, edx",
    "abanto_x86_probe_rd32_fault:",
    "mov eax, dword ptr [rcx]",
    "abanto_x86_probe_rd32_fixup:",
    "ret",

    ".global abanto_x86_probe_rd64_fault",
    ".global abanto_x86_probe_rd64_fixup",
    ".global abanto_x86_probe_rd64",
    "abanto_x86_probe_rd64:",
    "xor edx, edx",
    "abanto_x86_probe_rd64_fault:",
    "mov rax, qword ptr [rcx]",
    "abanto_x86_probe_rd64_fixup:",
    "ret",

    ".global abanto_x86_probe_wr8_fault",
    ".global abanto_x86_probe_wr8_fixup",
    ".global abanto_x86_probe_wr8",
    "abanto_x86_probe_wr8:",
    "mov eax, edx",
    "xor edx, edx",
    "abanto_x86_probe_wr8_fault:",
    "mov byte ptr [rcx], al",
    "abanto_x86_probe_wr8_fixup:",
    "mov eax, edx",
    "ret",

    ".global abanto_x86_probe_wr16_fault",
    ".global abanto_x86_probe_wr16_fixup",
    ".global abanto_x86_probe_wr16",
    "abanto_x86_probe_wr16:",
    "mov eax, edx",
    "xor edx, edx",
    "abanto_x86_probe_wr16_fault:",
    "mov word ptr [rcx], ax",
    "abanto_x86_probe_wr16_fixup:",
    "mov eax, edx",
    "ret",

    ".global abanto_x86_probe_wr32_fault",
    ".global abanto_x86_probe_wr32_fixup",
    ".global abanto_x86_probe_wr32",
    "abanto_x86_probe_wr32:",
    "mov eax, edx",
    "xor edx, edx",
    "abanto_x86_probe_wr32_fault:",
    "mov dword ptr [rcx], eax",
    "abanto_x86_probe_wr32_fixup:",
    "mov eax, edx",
    "ret",
    ".att_syntax prefix",
);

#[cfg(target_arch = "x86_64")]
extern "sysv64" {
    fn abanto_x86_enter_user_mode(frame: *const UserCallFrame) -> i32;
}

#[cfg(target_arch = "x86_64")]
extern "C" {
    fn abanto_x86_syscall_entry();
    fn abanto_x86_recovery_resume();
    fn abanto_x86_isr_de();
    fn abanto_x86_isr_ud();
    fn abanto_x86_isr_df();
    fn abanto_x86_isr_np();
    fn abanto_x86_isr_ss();
    fn abanto_x86_isr_gp();
    fn abanto_x86_isr_pf();
    fn abanto_x86_isr_ac();
    fn abanto_x86_isr_mc();
    fn abanto_x86_isr_timer();
    fn abanto_x86_isr_syscall80();
    fn abanto_x86_isr_generic();
    fn abanto_x86_probe_rd8_fault();
    fn abanto_x86_probe_rd8_fixup();
    fn abanto_x86_probe_rd16_fault();
    fn abanto_x86_probe_rd16_fixup();
    fn abanto_x86_probe_rd32_fault();
    fn abanto_x86_probe_rd32_fixup();
    fn abanto_x86_probe_rd64_fault();
    fn abanto_x86_probe_rd64_fixup();
    fn abanto_x86_probe_wr8_fault();
    fn abanto_x86_probe_wr8_fixup();
    fn abanto_x86_probe_wr16_fault();
    fn abanto_x86_probe_wr16_fixup();
    fn abanto_x86_probe_wr32_fault();
    fn abanto_x86_probe_wr32_fixup();
}

#[cfg(target_arch = "x86_64")]
fn register_arch_ex_table() {
    let _ = register_ex_fixup(
        abanto_x86_probe_rd8_fault as usize as u64,
        abanto_x86_probe_rd8_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_x86_probe_rd16_fault as usize as u64,
        abanto_x86_probe_rd16_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_x86_probe_rd32_fault as usize as u64,
        abanto_x86_probe_rd32_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_x86_probe_rd64_fault as usize as u64,
        abanto_x86_probe_rd64_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_x86_probe_wr8_fault as usize as u64,
        abanto_x86_probe_wr8_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_x86_probe_wr16_fault as usize as u64,
        abanto_x86_probe_wr16_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_x86_probe_wr32_fault as usize as u64,
        abanto_x86_probe_wr32_fixup as usize as u64,
    );
}

#[cfg(target_arch = "x86_64")]
fn install_x86_gdt_tss_and_syscall_msrs() {
    if !X86_GDT_READY.swap(true, Ordering::AcqRel) {
        // SAFETY: Populates BSP static GDT + TSS and loads GDTR, segment selectors, TR, and SYSCALL MSRs.
        unsafe {
            let cur_rsp: u64;
            core::arch::asm!("mov {}, rsp", out(reg) cur_rsp, options(nomem, nostack, preserves_flags));
            TSS64.rsp0 = cur_rsp;
            ABANTO_X86_SYSCALL_KSTACK = cur_rsp.saturating_sub(4096);

            let tss_addr = core::ptr::addr_of!(TSS64) as u64;
            let tss_limit = (core::mem::size_of::<Tss64>() - 1) as u64;
            let tss_lo: u64 = (tss_limit & 0xFFFF)
                | ((tss_addr & 0x00FF_FFFF) << 16)
                | (0x89u64 << 40) // Present | 64-bit Available TSS
                | (((tss_limit >> 16) & 0xF) << 48)
                | (((tss_addr >> 24) & 0xFF) << 56);
            let tss_hi: u64 = tss_addr >> 32;

            let gdt = &mut *GDT64.0.get();
            gdt[0] = 0; // 0x00: Null
            gdt[1] = 0x00AF_9A00_0000_FFFF; // 0x08: Kernel Code 64-bit
            gdt[2] = 0x00CF_9200_0000_FFFF; // 0x10: Kernel Data
            gdt[3] = 0x00CF_F200_0000_FFFF; // 0x18: User Data (RPL3 -> 0x1B)
            gdt[4] = 0x00AF_FA00_0000_FFFF; // 0x20: User Code 64-bit (RPL3 -> 0x23)
            gdt[5] = tss_lo;                // 0x28: TSS low
            gdt[6] = tss_hi;                // 0x30: TSS high
            gdt[7] = 0;

            let gdtr = Gdtr64 {
                limit: (core::mem::size_of::<[u64; 8]>() - 1) as u16,
                base: gdt.as_ptr() as u64,
            };
            core::arch::asm!(
                "lgdt [{gdtr}]",
                "mov ax, 0x10",
                "mov ds, ax",
                "mov es, ax",
                "mov ss, ax",
                "xor eax, eax",
                "mov fs, ax",
                "mov gs, ax",
                "push 0x08",
                "lea rax, [rip + 2f]",
                "push rax",
                "retfq",
                "2:",
                "mov ax, 0x28",
                "ltr ax",
                gdtr = in(reg) &gdtr,
                out("rax") _,
                options(preserves_flags),
            );

            // Configure IA32_EFER.SCE + STAR/LSTAR/FMASK for Ring 3 `syscall`/`sysretq`.
            let mut efer_lo: u32;
            let mut efer_hi: u32;
            core::arch::asm!(
                "rdmsr",
                in("ecx") 0xC000_0080u32,
                out("eax") efer_lo,
                out("edx") efer_hi,
                options(nomem, nostack, preserves_flags),
            );
            efer_lo |= 1; // EFER.SCE
            core::arch::asm!(
                "wrmsr",
                in("ecx") 0xC000_0080u32,
                in("eax") efer_lo,
                in("edx") efer_hi,
                options(nomem, nostack, preserves_flags),
            );
            // IA32_STAR: Kernel CS = 0x08 (bits 47:32), User base = 0x10 (bits 63:48) -> sysret CS=0x23, SS=0x1B
            core::arch::asm!(
                "wrmsr",
                in("ecx") 0xC000_0081u32,
                in("eax") 0u32,
                in("edx") (0x0010_0008u32),
                options(nomem, nostack, preserves_flags),
            );
            let lstar = abanto_x86_syscall_entry as usize as u64;
            core::arch::asm!(
                "wrmsr",
                in("ecx") 0xC000_0082u32,
                in("eax") (lstar as u32),
                in("edx") ((lstar >> 32) as u32),
                options(nomem, nostack, preserves_flags),
            );
            // Mask IF (0x200), TF (0x100), DF (0x400) on syscall entry
            core::arch::asm!(
                "wrmsr",
                in("ecx") 0xC000_0084u32,
                in("eax") 0x0000_0700u32,
                in("edx") 0u32,
                options(nomem, nostack, preserves_flags),
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn populate_x86_idt_with_cs(cs: u16) -> Idtr64 {
    // SAFETY: Populating BSP IDT prior to `lidt`.
    let idt = unsafe { &mut *IDT64.0.get() };
    let generic = abanto_x86_isr_generic as usize as u64;
    let mut i = 0usize;
    while i < 256 {
        idt[i].set(generic, cs, 0x8E);
        i += 1;
    }
    idt[0].set(abanto_x86_isr_de as usize as u64, cs, 0x8E);
    idt[6].set(abanto_x86_isr_ud as usize as u64, cs, 0x8E);
    idt[8].set(abanto_x86_isr_df as usize as u64, cs, 0x8E);
    idt[11].set(abanto_x86_isr_np as usize as u64, cs, 0x8E);
    idt[12].set(abanto_x86_isr_ss as usize as u64, cs, 0x8E);
    idt[13].set(abanto_x86_isr_gp as usize as u64, cs, 0x8E);
    idt[14].set(abanto_x86_isr_pf as usize as u64, cs, 0x8E);
    idt[17].set(abanto_x86_isr_ac as usize as u64, cs, 0x8E);
    idt[18].set(abanto_x86_isr_mc as usize as u64, cs, 0x8E);
    idt[32].set(abanto_x86_isr_timer as usize as u64, cs, 0x8E);
    idt[0x80].set(abanto_x86_isr_syscall80 as usize as u64, cs, 0xEE);

    let limit = (core::mem::size_of::<[IdtEntry64; 256]>() - 1) as u16;
    let base = idt.as_ptr() as u64;
    IDTR64_ADDR.store(base, Ordering::Release);
    IDTR64_LIMIT.store(limit as u32, Ordering::Release);
    X86_IDT_READY.store(true, Ordering::Release);
    Idtr64 { limit, base }
}

#[cfg(target_arch = "x86_64")]
fn ensure_x86_idt_populated() -> Idtr64 {
    if !X86_IDT_READY.load(Ordering::Acquire) {
        let cs: u16;
        // SAFETY: Reading active code segment selector is always valid on x86_64.
        unsafe {
            core::arch::asm!("mov {:x}, cs", out(reg) cs, options(nomem, nostack, preserves_flags));
        }
        return populate_x86_idt_with_cs(cs);
    }
    Idtr64 {
        limit: IDTR64_LIMIT.load(Ordering::Acquire) as u16,
        base: IDTR64_ADDR.load(Ordering::Acquire),
    }
}

#[cfg(target_arch = "x86_64")]
fn ensure_ex_table_registered() {
    if !EX_TABLE_READY.swap(true, Ordering::AcqRel) {
        register_arch_ex_table();
    }
}

/// Saves and restores firmware IDT around a single interrupt-masked probe when
/// global kernel traps have not yet been permanently installed (e.g. pre-EBS).
#[cfg(target_arch = "x86_64")]
#[inline]
fn with_guarded_probe<F: FnOnce() -> R, R>(f: F) -> R {
    ensure_ex_table_registered();
    if traps_active() {
        return f();
    }
    let idtr = ensure_x86_idt_populated();
    let mut saved_rflags: u64;
    let mut saved_idtr = Idtr64 { limit: 0, base: 0 };
    // SAFETY: Mask interrupts, save UEFI IDTR, swap to our static `IDT64` for the single probe instruction, then restore.
    unsafe {
        core::arch::asm!(
            "pushfq",
            "pop {}",
            "cli",
            out(reg) saved_rflags,
            options(preserves_flags),
        );
        core::arch::asm!(
            "sidt [{}]",
            in(reg) &mut saved_idtr,
            options(nostack, preserves_flags),
        );
        core::arch::asm!(
            "lidt [{}]",
            in(reg) &idtr,
            options(readonly, nostack, preserves_flags),
        );
    }
    let res = f();
    // SAFETY: Restore firmware IDTR and original IF state immediately after probe completes.
    unsafe {
        core::arch::asm!(
            "lidt [{}]",
            in(reg) &saved_idtr,
            options(readonly, nostack, preserves_flags),
        );
        if (saved_rflags & 0x200) != 0 {
            core::arch::asm!("sti", options(nomem, nostack, preserves_flags));
        }
    }
    res
}

#[cfg(target_arch = "x86_64")]
pub fn install_early_traps() -> bool {
    ensure_ex_table_registered();
    install_x86_gdt_tss_and_syscall_msrs();
    let idtr = populate_x86_idt_with_cs(X86_KCODE_SEL);
    // SAFETY: `idtr` points to a valid 256-entry static IDT matching `X86_KCODE_SEL` (`0x08`).
    unsafe {
        core::arch::asm!("lidt [{}]", in(reg) &idtr, options(readonly, nostack, preserves_flags));
    }
    TRAPS_INSTALLED.store(true, Ordering::Release);
    true
}

/// Reloads the already-initialized GDT + IDT onto a secondary x86_64 AP core.
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn load_ap_traps() {
    let base = IDTR64_ADDR.load(Ordering::Acquire);
    let limit = IDTR64_LIMIT.load(Ordering::Acquire) as u16;
    if base == 0 || limit == 0 {
        return;
    }
    if X86_GDT_READY.load(Ordering::Acquire) {
        // SAFETY: Points to BSP-initialized static `GDT64`.
        unsafe {
            let gdtr = Gdtr64 {
                limit: (core::mem::size_of::<[u64; 8]>() - 1) as u16,
                base: (*GDT64.0.get()).as_ptr() as u64,
            };
            core::arch::asm!(
                "lgdt [{gdtr}]",
                "mov ax, 0x10",
                "mov ds, ax",
                "mov es, ax",
                "mov ss, ax",
                gdtr = in(reg) &gdtr,
                out("rax") _,
                options(preserves_flags),
            );
        }
    }
    let idtr = Idtr64 { limit, base };
    // SAFETY: Points to BSP-initialized static `IDT64`.
    unsafe {
        core::arch::asm!("lidt [{}]", in(reg) &idtr, options(readonly, nostack, preserves_flags));
    }
}

/// Enters Ring 3 user mode via `iretq` trampoline and returns cleanly on exit or fault recovery.
#[cfg(target_arch = "x86_64")]
pub fn enter_user_mode_trampoline(frame: &UserCallFrame, sandbox_slot: usize) -> i32 {
    if !traps_active() {
        let _ = install_early_traps();
    }
    if !push_sandbox_context(sandbox_slot) {
        return AbiStatus::InvalidRingOrStorage as i32;
    }
    // SAFETY: Updates TSS RSP0 and syscall kernel stack to avoid clobbering outer frames.
    unsafe {
        let cur_rsp: u64;
        core::arch::asm!("mov {}, rsp", out(reg) cur_rsp, options(nomem, nostack, preserves_flags));
        let kstk = cur_rsp.saturating_sub(256) & !0xF;
        TSS64.rsp0 = kstk;
        ABANTO_X86_SYSCALL_KSTACK = kstk.saturating_sub(1024);
    }
    let rec_pc = abanto_x86_recovery_resume as usize as u64;
    KERNEL_RECOVERY_PC.store(rec_pc, Ordering::Release);
    // SAFETY: `frame` points to valid `UserCallFrame` with user-mapped stack & return stub.
    let rc = unsafe { abanto_x86_enter_user_mode(frame as *const UserCallFrame) };
    pop_sandbox_context();
    rc
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u8(addr: u64) -> Option<u8> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Probe instruction is registered in `EX_TABLE` to recover cleanly on #GP/#PF.
        unsafe {
            core::arch::asm!(
                "call abanto_x86_probe_rd8",
                in("rcx") addr,
                lateout("eax") val,
                lateout("rdx") faulted,
                options(nostack),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val as u8)
        }
    })
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u16(addr: u64) -> Option<u16> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Probe instruction is registered in `EX_TABLE` to recover cleanly on #GP/#PF.
        unsafe {
            core::arch::asm!(
                "call abanto_x86_probe_rd16",
                in("rcx") addr,
                lateout("eax") val,
                lateout("rdx") faulted,
                options(nostack),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val as u16)
        }
    })
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u32(addr: u64) -> Option<u32> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Probe instruction is registered in `EX_TABLE` to recover cleanly on #GP/#PF.
        unsafe {
            core::arch::asm!(
                "call abanto_x86_probe_rd32",
                in("rcx") addr,
                lateout("eax") val,
                lateout("rdx") faulted,
                options(nostack),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val)
        }
    })
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u64(addr: u64) -> Option<u64> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u64;
        let faulted: u64;
        // SAFETY: Probe instruction is registered in `EX_TABLE` to recover cleanly on #GP/#PF.
        unsafe {
            core::arch::asm!(
                "call abanto_x86_probe_rd64",
                in("rcx") addr,
                lateout("rax") val,
                lateout("rdx") faulted,
                options(nostack),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val)
        }
    })
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u8(addr: u64, val: u8) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u32;
        // SAFETY: Probe instruction is registered in `EX_TABLE` to recover cleanly on #GP/#PF.
        unsafe {
            core::arch::asm!(
                "call abanto_x86_probe_wr8",
                in("rcx") addr,
                in("edx") val as u32,
                lateout("eax") faulted,
                options(nostack),
            );
        }
        faulted == 0
    })
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u16(addr: u64, val: u16) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u32;
        // SAFETY: Probe instruction is registered in `EX_TABLE` to recover cleanly on #GP/#PF.
        unsafe {
            core::arch::asm!(
                "call abanto_x86_probe_wr16",
                in("rcx") addr,
                in("edx") val as u32,
                lateout("eax") faulted,
                options(nostack),
            );
        }
        faulted == 0
    })
}

#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u32(addr: u64, val: u32) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u32;
        // SAFETY: Probe instruction is registered in `EX_TABLE` to recover cleanly on #GP/#PF.
        unsafe {
            core::arch::asm!(
                "call abanto_x86_probe_wr32",
                in("rcx") addr,
                in("edx") val,
                lateout("eax") faulted,
                options(nostack),
            );
        }
        faulted == 0
    })
}

// ============================================================================
// AArch64: 2 KiB-aligned `VBAR_EL1` & `VBAR_EL2` + `svc #0` + `eret` sandbox
// ============================================================================
#[cfg(target_arch = "aarch64")]
#[repr(C)]
struct Aa64TrapFrame {
    regs: [u64; 30], // x0..x29
    x30: u64,
    user_sp: u64,
    elr: u64,
    spsr: u64,
}

#[cfg(target_arch = "aarch64")]
#[no_mangle]
extern "C" fn abanto_aa64_irq_dispatch() {
    let ctl: u64;
    // SAFETY: Reading `cntv_ctl_el0` is permitted at EL1/EL2.
    unsafe {
        core::arch::asm!("mrs {}, cntv_ctl_el0", out(reg) ctl, options(nomem, nostack, preserves_flags));
    }
    if (ctl & 0x4) != 0 {
        abanto_preempt_timer_tick();
    } else {
        ack_active_irq(27);
    }
}

#[cfg(target_arch = "aarch64")]
#[no_mangle]
extern "C" fn abanto_aa64_trap_dispatch(
    frame_ptr: *mut Aa64TrapFrame,
    elr: u64,
    esr: u64,
    far: u64,
) -> u64 {
    if !frame_ptr.is_null() {
        // SAFETY: Assembly stub allocated and populated `Aa64TrapFrame`.
        let frame = unsafe { &mut *frame_ptr };
        let from_user = (frame.spsr & 0xF) == 0; // SPSR_EL1 M[3:0] == 0 (EL0t)
        let ec = (esr >> 26) & 0x3F;

        // EL0 `svc #0` unified syscall gate (EC == 0x15)
        if from_user && ec == 0x15 {
            let id = frame.regs[8] as usize;
            let arg0 = frame.regs[0];
            let arg1 = frame.regs[1];
            let arg2 = frame.regs[2];
            let arg3 = frame.regs[3];
            if id == SYS_USER_RETURN {
                let rec_pc = KERNEL_RECOVERY_PC.load(Ordering::Acquire);
                if rec_pc != 0 {
                    frame.regs[0] = arg0;
                    // Return to kernel EL1h (0x5) or EL2h (0x9) with DAIF unmasked.
                    let cur_el_raw: u64;
                    // SAFETY: Reading `CurrentEL` at EL1/EL2 is always valid.
                    unsafe {
                        core::arch::asm!("mrs {}, CurrentEL", out(reg) cur_el_raw, options(nomem, nostack, preserves_flags));
                    }
                    let cur_el = (cur_el_raw >> 2) & 0x3;
                    frame.spsr = if cur_el == 2 { 0x9 } else { 0x5 };
                    return rec_pc;
                }
            }
            SYSCALL_ARG3.store(arg3, Ordering::Release);
            let ret = ak_syscall_dispatch(id, arg0, arg1, arg2);
            frame.regs[0] = ret as u64;
            return elr;
        }

        record_trap(esr, elr, far);
        if let Some(fixup) = lookup_ex_fixup(elr) {
            frame.regs[1] = 1;
            return fixup;
        }

        // User-mode exception/page-fault (SPSR_EL1 M[3:0] == 0): quarantine & recover cleanly.
        if from_user {
            mark_active_slot_quarantined();
            let rec_pc = KERNEL_RECOVERY_PC.load(Ordering::Acquire);
            if rec_pc != 0 {
                frame.regs[0] = (-14i64) as u64;
                let cur_el_raw: u64;
                // SAFETY: Reading `CurrentEL` at EL1/EL2 is always valid.
                unsafe {
                    core::arch::asm!("mrs {}, CurrentEL", out(reg) cur_el_raw, options(nomem, nostack, preserves_flags));
                }
                let cur_el = (cur_el_raw >> 2) & 0x3;
                frame.spsr = if cur_el == 2 { 0x9 } else { 0x5 };
                return rec_pc;
            }
        }
    } else {
        record_trap(esr, elr, far);
        if let Some(fixup) = lookup_ex_fixup(elr) {
            return fixup;
        }
    }

    // Fatal unguarded EL1/EL2 kernel abort: park cleanly without cascading aborts.
    loop {
        // SAFETY: Mask interrupts and wait for event.
        unsafe { core::arch::asm!("msr daifset, #0xF", "wfe", options(nomem, nostack)) };
    }
}

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".balign 2048",
    ".global abanto_aa64_vbar_el1",
    "abanto_aa64_vbar_el1:",
    // 0x000: CurrEL SP0
    "b abanto_aa64_sync_el1",
    ".balign 128",
    "b abanto_aa64_irq_el1",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el1",
    // 0x200: CurrEL SPx
    ".balign 128",
    "b abanto_aa64_sync_el1",
    ".balign 128",
    "b abanto_aa64_irq_el1",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el1",
    // 0x400: LowerEL AArch64
    ".balign 128",
    "b abanto_aa64_sync_el1",
    ".balign 128",
    "b abanto_aa64_irq_el1",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el1",
    // 0x600: LowerEL AArch32
    ".balign 128",
    "b abanto_aa64_sync_el1",
    ".balign 128",
    "b abanto_aa64_irq_el1",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el1",

    ".balign 2048",
    ".global abanto_aa64_vbar_el2",
    "abanto_aa64_vbar_el2:",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_irq_el2",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_irq_el2",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_irq_el2",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_irq_el2",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el2",

    "abanto_aa64_irq_park:",
    "eret",

    "abanto_aa64_irq_el1:",
    "sub sp, sp, #272",
    "stp x0, x1, [sp, #0]",
    "stp x2, x3, [sp, #16]",
    "stp x4, x5, [sp, #32]",
    "stp x6, x7, [sp, #48]",
    "stp x8, x9, [sp, #64]",
    "stp x10, x11, [sp, #80]",
    "stp x12, x13, [sp, #96]",
    "stp x14, x15, [sp, #112]",
    "stp x16, x17, [sp, #128]",
    "stp x18, x29, [sp, #144]",
    "str x30, [sp, #160]",
    "mrs x0, elr_el1",
    "mrs x1, spsr_el1",
    "stp x0, x1, [sp, #176]",
    "bl abanto_aa64_irq_dispatch",
    "ldp x0, x1, [sp, #176]",
    "msr elr_el1, x0",
    "msr spsr_el1, x1",
    "ldr x30, [sp, #160]",
    "ldp x18, x29, [sp, #144]",
    "ldp x16, x17, [sp, #128]",
    "ldp x14, x15, [sp, #112]",
    "ldp x12, x13, [sp, #96]",
    "ldp x10, x11, [sp, #80]",
    "ldp x8, x9, [sp, #64]",
    "ldp x6, x7, [sp, #48]",
    "ldp x4, x5, [sp, #32]",
    "ldp x2, x3, [sp, #16]",
    "ldp x0, x1, [sp, #0]",
    "add sp, sp, #272",
    "eret",

    "abanto_aa64_irq_el2:",
    "sub sp, sp, #272",
    "stp x0, x1, [sp, #0]",
    "stp x2, x3, [sp, #16]",
    "stp x4, x5, [sp, #32]",
    "stp x6, x7, [sp, #48]",
    "stp x8, x9, [sp, #64]",
    "stp x10, x11, [sp, #80]",
    "stp x12, x13, [sp, #96]",
    "stp x14, x15, [sp, #112]",
    "stp x16, x17, [sp, #128]",
    "stp x18, x29, [sp, #144]",
    "str x30, [sp, #160]",
    "mrs x0, elr_el2",
    "mrs x1, spsr_el2",
    "stp x0, x1, [sp, #176]",
    "bl abanto_aa64_irq_dispatch",
    "ldp x0, x1, [sp, #176]",
    "msr elr_el2, x0",
    "msr spsr_el2, x1",
    "ldr x30, [sp, #160]",
    "ldp x18, x29, [sp, #144]",
    "ldp x16, x17, [sp, #128]",
    "ldp x14, x15, [sp, #112]",
    "ldp x12, x13, [sp, #96]",
    "ldp x10, x11, [sp, #80]",
    "ldp x8, x9, [sp, #64]",
    "ldp x6, x7, [sp, #48]",
    "ldp x4, x5, [sp, #32]",
    "ldp x2, x3, [sp, #16]",
    "ldp x0, x1, [sp, #0]",
    "add sp, sp, #272",
    "eret",

    // Aa64TrapFrame: regs[0..30] (240 bytes) + x30 (8) + user_sp (8) + elr (8) + spsr (8) = 272 bytes
    "abanto_aa64_sync_el1:",
    "sub sp, sp, #272",
    "stp x0, x1, [sp, #0]",
    "stp x2, x3, [sp, #16]",
    "stp x4, x5, [sp, #32]",
    "stp x6, x7, [sp, #48]",
    "stp x8, x9, [sp, #64]",
    "stp x10, x11, [sp, #80]",
    "stp x12, x13, [sp, #96]",
    "stp x14, x15, [sp, #112]",
    "stp x16, x17, [sp, #128]",
    "stp x18, x19, [sp, #144]",
    "stp x20, x21, [sp, #160]",
    "stp x22, x23, [sp, #176]",
    "stp x24, x25, [sp, #192]",
    "stp x26, x27, [sp, #208]",
    "stp x28, x29, [sp, #224]",
    "mrs x9, sp_el0",
    "stp x30, x9, [sp, #240]",
    "mrs x1, elr_el1",
    "mrs x9, spsr_el1",
    "stp x1, x9, [sp, #256]",
    "mov x0, sp",
    "mrs x2, esr_el1",
    "mrs x3, far_el1",
    "bl abanto_aa64_trap_dispatch",
    "msr elr_el1, x0",
    "ldr x9, [sp, #264]",
    "msr spsr_el1, x9",
    "ldp x30, x9, [sp, #240]",
    "msr sp_el0, x9",
    "ldp x28, x29, [sp, #224]",
    "ldp x26, x27, [sp, #208]",
    "ldp x24, x25, [sp, #192]",
    "ldp x22, x23, [sp, #176]",
    "ldp x20, x21, [sp, #160]",
    "ldp x18, x19, [sp, #144]",
    "ldp x16, x17, [sp, #128]",
    "ldp x14, x15, [sp, #112]",
    "ldp x12, x13, [sp, #96]",
    "ldp x10, x11, [sp, #80]",
    "ldp x8, x9, [sp, #64]",
    "ldp x6, x7, [sp, #48]",
    "ldp x4, x5, [sp, #32]",
    "ldp x2, x3, [sp, #16]",
    "ldp x0, x1, [sp, #0]",
    "add sp, sp, #272",
    "eret",

    "abanto_aa64_sync_el2:",
    "sub sp, sp, #272",
    "stp x0, x1, [sp, #0]",
    "stp x2, x3, [sp, #16]",
    "stp x4, x5, [sp, #32]",
    "stp x6, x7, [sp, #48]",
    "stp x8, x9, [sp, #64]",
    "stp x10, x11, [sp, #80]",
    "stp x12, x13, [sp, #96]",
    "stp x14, x15, [sp, #112]",
    "stp x16, x17, [sp, #128]",
    "stp x18, x19, [sp, #144]",
    "stp x20, x21, [sp, #160]",
    "stp x22, x23, [sp, #176]",
    "stp x24, x25, [sp, #192]",
    "stp x26, x27, [sp, #208]",
    "stp x28, x29, [sp, #224]",
    "mrs x9, sp_el0",
    "stp x30, x9, [sp, #240]",
    "mrs x1, elr_el2",
    "mrs x9, spsr_el2",
    "stp x1, x9, [sp, #256]",
    "mov x0, sp",
    "mrs x2, esr_el2",
    "mrs x3, far_el2",
    "bl abanto_aa64_trap_dispatch",
    "msr elr_el2, x0",
    "ldr x9, [sp, #264]",
    "msr spsr_el2, x9",
    "ldp x30, x9, [sp, #240]",
    "msr sp_el0, x9",
    "ldp x28, x29, [sp, #224]",
    "ldp x26, x27, [sp, #208]",
    "ldp x24, x25, [sp, #192]",
    "ldp x22, x23, [sp, #176]",
    "ldp x20, x21, [sp, #160]",
    "ldp x18, x19, [sp, #144]",
    "ldp x16, x17, [sp, #128]",
    "ldp x14, x15, [sp, #112]",
    "ldp x12, x13, [sp, #96]",
    "ldp x10, x11, [sp, #80]",
    "ldp x8, x9, [sp, #64]",
    "ldp x6, x7, [sp, #48]",
    "ldp x4, x5, [sp, #32]",
    "ldp x2, x3, [sp, #16]",
    "ldp x0, x1, [sp, #0]",
    "add sp, sp, #272",
    "eret",

    // `abanto_aa64_enter_user_mode(frame: *const UserCallFrame, exit_stub: u64) -> i32`
    ".global abanto_aa64_enter_user_mode",
    ".global abanto_aa64_recovery_resume",
    "abanto_aa64_enter_user_mode:",
    "sub sp, sp, #96",
    "stp x19, x20, [sp, #0]",
    "stp x21, x22, [sp, #16]",
    "stp x23, x24, [sp, #32]",
    "stp x25, x26, [sp, #48]",
    "stp x27, x28, [sp, #64]",
    "stp x29, x30, [sp, #80]",
    "adrp x9, ABANTO_KERNEL_RECOVERY_SP",
    "add x9, x9, :lo12:ABANTO_KERNEL_RECOVERY_SP",
    "mov x10, sp",
    "str x10, [x9]",
    "adrp x9, ABANTO_KERNEL_RECOVERY_PC",
    "add x9, x9, :lo12:ABANTO_KERNEL_RECOVERY_PC",
    "adr x10, abanto_aa64_recovery_resume",
    "str x10, [x9]",
    "mov x30, x1",         // LR = abanto_user_exit_stub (EL0)
    "mov x9, x0",          // frame ptr
    "ldr x10, [x9, #0]",   // entry
    "ldr x11, [x9, #8]",   // user_sp
    "msr sp_el0, x11",
    "ldr x0, [x9, #16]",   // a0
    "ldr x1, [x9, #24]",   // a1
    "ldr x2, [x9, #32]",   // a2
    "ldr x3, [x9, #40]",   // a3
    "ldr x4, [x9, #48]",   // a4
    "mrs x12, CurrentEL",
    "lsr x12, x12, #2",
    "and x12, x12, #3",
    "cmp x12, #2",
    "b.eq 1f",
    "msr elr_el1, x10",
    "msr spsr_el1, xzr",   // EL0t (M[3:0]=0), IRQ unmasked
    "eret",
    "1:",
    "msr elr_el2, x10",
    "msr spsr_el2, xzr",   // EL0t (M[3:0]=0), IRQ unmasked
    "eret",
    "abanto_aa64_recovery_resume:",
    "adrp x9, ABANTO_KERNEL_RECOVERY_SP",
    "add x9, x9, :lo12:ABANTO_KERNEL_RECOVERY_SP",
    "ldr x9, [x9]",
    "mov sp, x9",
    "ldp x29, x30, [sp, #80]",
    "ldp x27, x28, [sp, #64]",
    "ldp x25, x26, [sp, #48]",
    "ldp x23, x24, [sp, #32]",
    "ldp x21, x22, [sp, #16]",
    "ldp x19, x20, [sp, #0]",
    "add sp, sp, #96",
    "ret",

    ".global abanto_aa64_probe_rd8_fault",
    ".global abanto_aa64_probe_rd8_fixup",
    ".global abanto_aa64_probe_rd8",
    "abanto_aa64_probe_rd8:",
    "mov x1, #0",
    "abanto_aa64_probe_rd8_fault:",
    "ldrb w0, [x0]",
    "abanto_aa64_probe_rd8_fixup:",
    "ret",

    ".global abanto_aa64_probe_rd16_fault",
    ".global abanto_aa64_probe_rd16_fixup",
    ".global abanto_aa64_probe_rd16",
    "abanto_aa64_probe_rd16:",
    "mov x1, #0",
    "abanto_aa64_probe_rd16_fault:",
    "ldrh w0, [x0]",
    "abanto_aa64_probe_rd16_fixup:",
    "ret",

    ".global abanto_aa64_probe_rd32_fault",
    ".global abanto_aa64_probe_rd32_fixup",
    ".global abanto_aa64_probe_rd32",
    "abanto_aa64_probe_rd32:",
    "mov x1, #0",
    "abanto_aa64_probe_rd32_fault:",
    "ldr w0, [x0]",
    "abanto_aa64_probe_rd32_fixup:",
    "ret",

    ".global abanto_aa64_probe_rd64_fault",
    ".global abanto_aa64_probe_rd64_fixup",
    ".global abanto_aa64_probe_rd64",
    "abanto_aa64_probe_rd64:",
    "mov x1, #0",
    "abanto_aa64_probe_rd64_fault:",
    "ldr x0, [x0]",
    "abanto_aa64_probe_rd64_fixup:",
    "ret",

    ".global abanto_aa64_probe_wr8_fault",
    ".global abanto_aa64_probe_wr8_fixup",
    ".global abanto_aa64_probe_wr8",
    "abanto_aa64_probe_wr8:",
    "mov w2, w1",
    "mov x1, #0",
    "abanto_aa64_probe_wr8_fault:",
    "strb w2, [x0]",
    "abanto_aa64_probe_wr8_fixup:",
    "mov x0, x1",
    "ret",

    ".global abanto_aa64_probe_wr16_fault",
    ".global abanto_aa64_probe_wr16_fixup",
    ".global abanto_aa64_probe_wr16",
    "abanto_aa64_probe_wr16:",
    "mov w2, w1",
    "mov x1, #0",
    "abanto_aa64_probe_wr16_fault:",
    "strh w2, [x0]",
    "abanto_aa64_probe_wr16_fixup:",
    "mov x0, x1",
    "ret",

    ".global abanto_aa64_probe_wr32_fault",
    ".global abanto_aa64_probe_wr32_fixup",
    ".global abanto_aa64_probe_wr32",
    "abanto_aa64_probe_wr32:",
    "mov w2, w1",
    "mov x1, #0",
    "abanto_aa64_probe_wr32_fault:",
    "str w2, [x0]",
    "abanto_aa64_probe_wr32_fixup:",
    "mov x0, x1",
    "ret",
);

#[cfg(target_arch = "aarch64")]
extern "C" {
    fn abanto_aa64_enter_user_mode(frame: *const UserCallFrame, exit_stub: u64) -> i32;
    fn abanto_aa64_recovery_resume();
    fn abanto_aa64_vbar_el1();
    fn abanto_aa64_vbar_el2();
    fn abanto_aa64_probe_rd8_fault();
    fn abanto_aa64_probe_rd8_fixup();
    fn abanto_aa64_probe_rd16_fault();
    fn abanto_aa64_probe_rd16_fixup();
    fn abanto_aa64_probe_rd32_fault();
    fn abanto_aa64_probe_rd32_fixup();
    fn abanto_aa64_probe_rd64_fault();
    fn abanto_aa64_probe_rd64_fixup();
    fn abanto_aa64_probe_wr8_fault();
    fn abanto_aa64_probe_wr8_fixup();
    fn abanto_aa64_probe_wr16_fault();
    fn abanto_aa64_probe_wr16_fixup();
    fn abanto_aa64_probe_wr32_fault();
    fn abanto_aa64_probe_wr32_fixup();
}

#[cfg(target_arch = "aarch64")]
fn register_arch_ex_table() {
    let _ = register_ex_fixup(
        abanto_aa64_probe_rd8_fault as usize as u64,
        abanto_aa64_probe_rd8_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_aa64_probe_rd16_fault as usize as u64,
        abanto_aa64_probe_rd16_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_aa64_probe_rd32_fault as usize as u64,
        abanto_aa64_probe_rd32_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_aa64_probe_rd64_fault as usize as u64,
        abanto_aa64_probe_rd64_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_aa64_probe_wr8_fault as usize as u64,
        abanto_aa64_probe_wr8_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_aa64_probe_wr16_fault as usize as u64,
        abanto_aa64_probe_wr16_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_aa64_probe_wr32_fault as usize as u64,
        abanto_aa64_probe_wr32_fixup as usize as u64,
    );
}

#[cfg(target_arch = "aarch64")]
fn ensure_ex_table_registered() {
    if !EX_TABLE_READY.swap(true, Ordering::AcqRel) {
        register_arch_ex_table();
    }
}

/// Saves and restores firmware `VBAR_EL1`/`VBAR_EL2` tightly around a single DAIF-masked probe pre-EBS.
#[cfg(target_arch = "aarch64")]
#[inline]
fn with_guarded_probe<F: FnOnce() -> R, R>(f: F) -> R {
    ensure_ex_table_registered();
    if traps_active() {
        return f();
    }
    let saved_daif: u64;
    let el_raw: u64;
    let mut saved_vbar: u64 = 0;
    // SAFETY: Mask interrupts, save firmware VBAR_ELx, install our vector table for one probe, then restore.
    unsafe {
        core::arch::asm!(
            "mrs {}, daif",
            "msr daifset, #0xF",
            "isb",
            "mrs {}, CurrentEL",
            out(reg) saved_daif,
            out(reg) el_raw,
            options(nomem, nostack),
        );
    }
    let cur_el = (el_raw >> 2) & 0x3;
    if cur_el == 2 {
        let ours = abanto_aa64_vbar_el2 as usize as u64;
        unsafe {
            core::arch::asm!("mrs {}, vbar_el2", "msr vbar_el2, {}", "isb", out(reg) saved_vbar, in(reg) ours, options(nomem, nostack));
        }
    } else if cur_el == 1 {
        let ours = abanto_aa64_vbar_el1 as usize as u64;
        unsafe {
            core::arch::asm!("mrs {}, vbar_el1", "msr vbar_el1, {}", "isb", out(reg) saved_vbar, in(reg) ours, options(nomem, nostack));
        }
    }
    let res = f();
    if cur_el == 2 {
        unsafe {
            core::arch::asm!("msr vbar_el2, {}", "isb", in(reg) saved_vbar, options(nomem, nostack));
        }
    } else if cur_el == 1 {
        unsafe {
            core::arch::asm!("msr vbar_el1, {}", "isb", in(reg) saved_vbar, options(nomem, nostack));
        }
    }
    unsafe {
        core::arch::asm!("msr daif, {}", "isb", in(reg) saved_daif, options(nomem, nostack));
    }
    res
}

#[cfg(target_arch = "aarch64")]
pub fn install_early_traps() -> bool {
    ensure_ex_table_registered();
    load_ap_traps();
    TRAPS_INSTALLED.store(true, Ordering::Release);
    true
}

#[cfg(target_arch = "aarch64")]
pub fn load_ap_traps() {
    let el_raw: u64;
    // SAFETY: Reading `CurrentEL` is always permitted in EL1/EL2.
    unsafe {
        core::arch::asm!("mrs {}, CurrentEL", out(reg) el_raw, options(nomem, nostack, preserves_flags));
    }
    let cur_el = (el_raw >> 2) & 0x3;
    let vbar1 = abanto_aa64_vbar_el1 as usize as u64;
    if cur_el == 2 {
        let vbar2 = abanto_aa64_vbar_el2 as usize as u64;
        // SAFETY: Both `abanto_aa64_vbar_el2` and `abanto_aa64_vbar_el1` are 2 KiB-aligned valid vector tables.
        unsafe {
            core::arch::asm!(
                "msr vbar_el2, {}",
                "msr vbar_el1, {}",
                "isb",
                in(reg) vbar2,
                in(reg) vbar1,
                options(nomem, nostack),
            );
        }
    } else if cur_el == 1 {
        // SAFETY: `abanto_aa64_vbar_el1` is 2 KiB-aligned valid vector table.
        unsafe {
            core::arch::asm!("msr vbar_el1, {}", "isb", in(reg) vbar1, options(nomem, nostack));
        }
    }
}

/// Enters AArch64 EL0 user mode via `eret` trampoline and returns cleanly on exit or fault recovery.
#[cfg(target_arch = "aarch64")]
pub fn enter_user_mode_trampoline(
    frame: &UserCallFrame,
    exit_stub_addr: u64,
    sandbox_slot: usize,
) -> i32 {
    if !traps_active() {
        let _ = install_early_traps();
    }
    if !push_sandbox_context(sandbox_slot) {
        return AbiStatus::InvalidRingOrStorage as i32;
    }
    let rec_pc = abanto_aa64_recovery_resume as usize as u64;
    KERNEL_RECOVERY_PC.store(rec_pc, Ordering::Release);
    // SAFETY: Saves recovery SP, drops to EL0t via `eret`, returns cleanly or via fault recovery.
    let rc = unsafe { abanto_aa64_enter_user_mode(frame as *const UserCallFrame, exit_stub_addr) };
    pop_sandbox_context();
    rc
}

#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u8(addr: u64) -> Option<u8> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Faulting load instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "bl abanto_aa64_probe_rd8",
                in("x0") addr,
                lateout("w0") val,
                lateout("x1") faulted,
                clobber_abi("C"),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val as u8)
        }
    })
}

#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u16(addr: u64) -> Option<u16> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Faulting load instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "bl abanto_aa64_probe_rd16",
                in("x0") addr,
                lateout("w0") val,
                lateout("x1") faulted,
                clobber_abi("C"),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val as u16)
        }
    })
}

#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u32(addr: u64) -> Option<u32> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Faulting load instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "bl abanto_aa64_probe_rd32",
                in("x0") addr,
                lateout("w0") val,
                lateout("x1") faulted,
                clobber_abi("C"),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val)
        }
    })
}

#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u64(addr: u64) -> Option<u64> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u64;
        let faulted: u64;
        // SAFETY: Faulting load instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "bl abanto_aa64_probe_rd64",
                in("x0") addr,
                lateout("x0") val,
                lateout("x1") faulted,
                clobber_abi("C"),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val)
        }
    })
}

#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u8(addr: u64, val: u8) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u64;
        // SAFETY: Faulting store instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "bl abanto_aa64_probe_wr8",
                in("x0") addr,
                in("w1") val as u32,
                lateout("x0") faulted,
                clobber_abi("C"),
            );
        }
        faulted == 0
    })
}

#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u16(addr: u64, val: u16) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u64;
        // SAFETY: Faulting store instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "bl abanto_aa64_probe_wr16",
                in("x0") addr,
                in("w1") val as u32,
                lateout("x0") faulted,
                clobber_abi("C"),
            );
        }
        faulted == 0
    })
}

#[cfg(target_arch = "aarch64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u32(addr: u64, val: u32) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u64;
        // SAFETY: Faulting store instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "bl abanto_aa64_probe_wr32",
                in("x0") addr,
                in("w1") val,
                lateout("x0") faulted,
                clobber_abi("C"),
            );
        }
        faulted == 0
    })
}

// ============================================================================
// RISC-V 64: Direct-mode `stvec` + `sscratch` U/S trap gate + `sret` sandbox
// ============================================================================
#[cfg(target_arch = "riscv64")]
#[repr(C)]
struct Rv64TrapFrame {
    ra: u64,
    t0: u64,
    t1: u64,
    t2: u64,
    t3: u64,
    t4: u64,
    t5: u64,
    t6: u64,
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
    a6: u64,
    a7: u64,
    user_sp: u64,
    sstatus: u64,
    sepc: u64,
}

#[cfg(target_arch = "riscv64")]
#[no_mangle]
extern "C" fn abanto_rv64_trap_dispatch(
    frame_ptr: *mut Rv64TrapFrame,
    sepc: u64,
    scause: u64,
    stval: u64,
) -> u64 {
    if !frame_ptr.is_null() {
        // SAFETY: Assembly stub allocated and populated `Rv64TrapFrame`.
        let frame = unsafe { &mut *frame_ptr };
        let from_user = (frame.sstatus & (1u64 << 8)) == 0; // sstatus.SPP == 0 (U-mode)
        let is_interrupt = (scause >> 63) != 0;
        let cause_code = scause & 0x7FFF_FFFF_FFFF_FFFF;

        // 10ms Supervisor Timer Interrupt (scause = (1<<63) | 5)
        if is_interrupt && cause_code == 5 {
            abanto_preempt_timer_tick();
            return sepc;
        }

        // Remaining external/software interrupts must not trigger fault quarantine
        if is_interrupt {
            ack_active_irq(cause_code as u32);
            return sepc;
        }

        // U-mode `ecall` unified syscall gate (scause == 8)
        if from_user && !is_interrupt && cause_code == 8 {
            let id = frame.a7 as usize;
            let arg0 = frame.a0;
            let arg1 = frame.a1;
            let arg2 = frame.a2;
            let arg3 = frame.a3;
            if id == SYS_USER_RETURN {
                let rec_pc = KERNEL_RECOVERY_PC.load(Ordering::Acquire);
                if rec_pc != 0 {
                    frame.a0 = arg0;
                    // Return to S-mode (SPP = 1, SUM = 1)
                    frame.sstatus |= (1u64 << 8) | (1u64 << 18);
                    return rec_pc;
                }
            }
            SYSCALL_ARG3.store(arg3, Ordering::Release);
            let ret = ak_syscall_dispatch(id, arg0, arg1, arg2);
            frame.a0 = ret as u64;
            return sepc.wrapping_add(4);
        }

        record_trap(scause, sepc, stval);
        if let Some(fixup) = lookup_ex_fixup(sepc) {
            frame.a1 = 1;
            return fixup;
        }

        // User-mode exception/page-fault (sstatus.SPP == 0): quarantine & recover cleanly.
        if from_user {
            mark_active_slot_quarantined();
            let rec_pc = KERNEL_RECOVERY_PC.load(Ordering::Acquire);
            if rec_pc != 0 {
                frame.a0 = (-14i64) as u64;
                frame.sstatus |= (1u64 << 8) | (1u64 << 18); // SPP = 1 (S-mode), SUM = 1
                return rec_pc;
            }
        }
    } else {
        record_trap(scause, sepc, stval);
        if let Some(fixup) = lookup_ex_fixup(sepc) {
            return fixup;
        }
    }

    // Fatal unguarded S-mode trap: park hart cleanly.
    loop {
        // SAFETY: Clear SIE and wait for interrupt.
        unsafe { core::arch::asm!("csrci sstatus, 0x2", "wfi", options(nomem, nostack)) };
    }
}

#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    ".balign 4",
    ".global abanto_rv64_stvec",
    "abanto_rv64_stvec:",
    // Swap sp <-> sscratch: if old sscratch != 0 we trapped from U-mode and sp is now kernel_sp.
    "csrrw sp, sscratch, sp",
    "bnez sp, 1f",
    "csrrw sp, sscratch, sp",
    "1:",
    "addi sp, sp, -160",
    "sd ra, 0(sp)",
    "sd t0, 8(sp)",
    "sd t1, 16(sp)",
    "sd t2, 24(sp)",
    "sd t3, 32(sp)",
    "sd t4, 40(sp)",
    "sd t5, 48(sp)",
    "sd t6, 56(sp)",
    "sd a0, 64(sp)",
    "sd a1, 72(sp)",
    "sd a2, 80(sp)",
    "sd a3, 88(sp)",
    "sd a4, 96(sp)",
    "sd a5, 104(sp)",
    "sd a6, 112(sp)",
    "sd a7, 120(sp)",
    "csrr t0, sscratch",
    "sd t0, 128(sp)",      // frame.user_sp
    "csrw sscratch, zero",  // Inside S-mode now: nested traps keep sscratch == 0
    "csrr t1, sstatus",
    "sd t1, 136(sp)",      // frame.sstatus
    "csrr a1, sepc",
    "sd a1, 144(sp)",      // frame.sepc
    "mv a0, sp",
    "csrr a2, scause",
    "csrr a3, stval",
    "call abanto_rv64_trap_dispatch",
    "csrw sepc, a0",
    "ld t0, 136(sp)",
    "csrw sstatus, t0",
    "li t1, 0x100",
    "and t0, t0, t1",
    "bnez t0, 2f",
    // Returning to U-mode (SPP == 0): stash user_sp in sscratch, restore GPRs, swap sp <-> sscratch
    "ld t0, 128(sp)",
    "csrw sscratch, t0",
    "ld a7, 120(sp)",
    "ld a6, 112(sp)",
    "ld a5, 104(sp)",
    "ld a4, 96(sp)",
    "ld a3, 88(sp)",
    "ld a2, 80(sp)",
    "ld a1, 72(sp)",
    "ld a0, 64(sp)",
    "ld t6, 56(sp)",
    "ld t5, 48(sp)",
    "ld t4, 40(sp)",
    "ld t3, 32(sp)",
    "ld t2, 24(sp)",
    "ld t1, 16(sp)",
    "ld t0, 8(sp)",
    "ld ra, 0(sp)",
    "addi sp, sp, 160",
    "csrrw sp, sscratch, sp",
    "sret",
    "2:",
    // Returning to S-mode (SPP == 1): sscratch stays zero, sp returns directly to kernel_sp
    "csrw sscratch, zero",
    "ld a7, 120(sp)",
    "ld a6, 112(sp)",
    "ld a5, 104(sp)",
    "ld a4, 96(sp)",
    "ld a3, 88(sp)",
    "ld a2, 80(sp)",
    "ld a1, 72(sp)",
    "ld a0, 64(sp)",
    "ld t6, 56(sp)",
    "ld t5, 48(sp)",
    "ld t4, 40(sp)",
    "ld t3, 32(sp)",
    "ld t2, 24(sp)",
    "ld t1, 16(sp)",
    "ld t0, 8(sp)",
    "ld ra, 0(sp)",
    "addi sp, sp, 160",
    "sret",

    // `abanto_rv64_enter_user_mode(frame: *const UserCallFrame, exit_stub: u64) -> i32`
    ".global abanto_rv64_enter_user_mode",
    ".global abanto_rv64_recovery_resume",
    "abanto_rv64_enter_user_mode:",
    "addi sp, sp, -112",
    "sd ra, 0(sp)",
    "sd s0, 8(sp)",
    "sd s1, 16(sp)",
    "sd s2, 24(sp)",
    "sd s3, 32(sp)",
    "sd s4, 40(sp)",
    "sd s5, 48(sp)",
    "sd s6, 56(sp)",
    "sd s7, 64(sp)",
    "sd s8, 72(sp)",
    "sd s9, 80(sp)",
    "sd s10, 88(sp)",
    "sd s11, 96(sp)",
    "la t0, ABANTO_KERNEL_RECOVERY_SP",
    "sd sp, 0(t0)",
    "csrw sscratch, sp",
    "la t0, ABANTO_KERNEL_RECOVERY_PC",
    "la t1, abanto_rv64_recovery_resume",
    "sd t1, 0(t0)",
    "mv ra, a1",            // ra = abanto_user_exit_stub (U-mode)
    "mv t0, a0",            // frame ptr
    "ld t1, 0(t0)",         // entry
    "csrw sepc, t1",
    // Set SPP=0 (U-mode), SPIE=1 (enable interrupts in U-mode), SUM=1
    "csrr t2, sstatus",
    "li t3, ~0x100",
    "and t2, t2, t3",
    "ori t2, t2, 0x20",
    "csrw sstatus, t2",
    "ld t4, 8(t0)",         // user_sp
    "ld a0, 16(t0)",        // a0
    "ld a1, 24(t0)",        // a1
    "ld a2, 32(t0)",        // a2
    "ld a3, 40(t0)",        // a3
    "ld a4, 48(t0)",        // a4
    "mv sp, t4",
    "sret",
    "abanto_rv64_recovery_resume:",
    "la t0, ABANTO_KERNEL_RECOVERY_SP",
    "ld sp, 0(t0)",
    "csrw sscratch, zero",
    "ld s11, 96(sp)",
    "ld s10, 88(sp)",
    "ld s9, 80(sp)",
    "ld s8, 72(sp)",
    "ld s7, 64(sp)",
    "ld s6, 56(sp)",
    "ld s5, 48(sp)",
    "ld s4, 40(sp)",
    "ld s3, 32(sp)",
    "ld s2, 24(sp)",
    "ld s1, 16(sp)",
    "ld s0, 8(sp)",
    "ld ra, 0(sp)",
    "addi sp, sp, 112",
    "ret",

    ".global abanto_rv64_probe_rd8_fault",
    ".global abanto_rv64_probe_rd8_fixup",
    ".global abanto_rv64_probe_rd8",
    "abanto_rv64_probe_rd8:",
    "li a1, 0",
    "abanto_rv64_probe_rd8_fault:",
    "lbu a0, 0(a0)",
    "abanto_rv64_probe_rd8_fixup:",
    "ret",

    ".global abanto_rv64_probe_rd16_fault",
    ".global abanto_rv64_probe_rd16_fixup",
    ".global abanto_rv64_probe_rd16",
    "abanto_rv64_probe_rd16:",
    "li a1, 0",
    "abanto_rv64_probe_rd16_fault:",
    "lhu a0, 0(a0)",
    "abanto_rv64_probe_rd16_fixup:",
    "ret",

    ".global abanto_rv64_probe_rd32_fault",
    ".global abanto_rv64_probe_rd32_fixup",
    ".global abanto_rv64_probe_rd32",
    "abanto_rv64_probe_rd32:",
    "li a1, 0",
    "abanto_rv64_probe_rd32_fault:",
    "lw a0, 0(a0)",
    "abanto_rv64_probe_rd32_fixup:",
    "ret",

    ".global abanto_rv64_probe_rd64_fault",
    ".global abanto_rv64_probe_rd64_fixup",
    ".global abanto_rv64_probe_rd64",
    "abanto_rv64_probe_rd64:",
    "li a1, 0",
    "abanto_rv64_probe_rd64_fault:",
    "ld a0, 0(a0)",
    "abanto_rv64_probe_rd64_fixup:",
    "ret",

    ".global abanto_rv64_probe_wr8_fault",
    ".global abanto_rv64_probe_wr8_fixup",
    ".global abanto_rv64_probe_wr8",
    "abanto_rv64_probe_wr8:",
    "mv a2, a1",
    "li a1, 0",
    "abanto_rv64_probe_wr8_fault:",
    "sb a2, 0(a0)",
    "abanto_rv64_probe_wr8_fixup:",
    "mv a0, a1",
    "ret",

    ".global abanto_rv64_probe_wr16_fault",
    ".global abanto_rv64_probe_wr16_fixup",
    ".global abanto_rv64_probe_wr16",
    "abanto_rv64_probe_wr16:",
    "mv a2, a1",
    "li a1, 0",
    "abanto_rv64_probe_wr16_fault:",
    "sh a2, 0(a0)",
    "abanto_rv64_probe_wr16_fixup:",
    "mv a0, a1",
    "ret",

    ".global abanto_rv64_probe_wr32_fault",
    ".global abanto_rv64_probe_wr32_fixup",
    ".global abanto_rv64_probe_wr32",
    "abanto_rv64_probe_wr32:",
    "mv a2, a1",
    "li a1, 0",
    "abanto_rv64_probe_wr32_fault:",
    "sw a2, 0(a0)",
    "abanto_rv64_probe_wr32_fixup:",
    "mv a0, a1",
    "ret",
);

#[cfg(target_arch = "riscv64")]
extern "C" {
    fn abanto_rv64_enter_user_mode(frame: *const UserCallFrame, exit_stub: u64) -> i32;
    fn abanto_rv64_recovery_resume();
    fn abanto_rv64_stvec();
    fn abanto_rv64_probe_rd8_fault();
    fn abanto_rv64_probe_rd8_fixup();
    fn abanto_rv64_probe_rd16_fault();
    fn abanto_rv64_probe_rd16_fixup();
    fn abanto_rv64_probe_rd32_fault();
    fn abanto_rv64_probe_rd32_fixup();
    fn abanto_rv64_probe_rd64_fault();
    fn abanto_rv64_probe_rd64_fixup();
    fn abanto_rv64_probe_wr8_fault();
    fn abanto_rv64_probe_wr8_fixup();
    fn abanto_rv64_probe_wr16_fault();
    fn abanto_rv64_probe_wr16_fixup();
    fn abanto_rv64_probe_wr32_fault();
    fn abanto_rv64_probe_wr32_fixup();
}

#[cfg(target_arch = "riscv64")]
fn register_arch_ex_table() {
    let _ = register_ex_fixup(
        abanto_rv64_probe_rd8_fault as usize as u64,
        abanto_rv64_probe_rd8_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_rv64_probe_rd16_fault as usize as u64,
        abanto_rv64_probe_rd16_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_rv64_probe_rd32_fault as usize as u64,
        abanto_rv64_probe_rd32_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_rv64_probe_rd64_fault as usize as u64,
        abanto_rv64_probe_rd64_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_rv64_probe_wr8_fault as usize as u64,
        abanto_rv64_probe_wr8_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_rv64_probe_wr16_fault as usize as u64,
        abanto_rv64_probe_wr16_fixup as usize as u64,
    );
    let _ = register_ex_fixup(
        abanto_rv64_probe_wr32_fault as usize as u64,
        abanto_rv64_probe_wr32_fixup as usize as u64,
    );
}

#[cfg(target_arch = "riscv64")]
fn ensure_ex_table_registered() {
    if !EX_TABLE_READY.swap(true, Ordering::AcqRel) {
        register_arch_ex_table();
    }
}

/// Saves and restores firmware `stvec` tightly around a single SIE-masked probe pre-EBS.
#[cfg(target_arch = "riscv64")]
#[inline]
fn with_guarded_probe<F: FnOnce() -> R, R>(f: F) -> R {
    ensure_ex_table_registered();
    if traps_active() {
        return f();
    }
    let saved_sstatus: u64;
    let saved_stvec: u64;
    let ours = (abanto_rv64_stvec as usize as u64) & !3;
    // SAFETY: Mask SIE, save firmware stvec, swap in direct-mode `abanto_rv64_stvec`, then restore.
    unsafe {
        core::arch::asm!(
            "csrr {ss}, sstatus",
            "csrci sstatus, 0x2",
            "csrr {sv}, stvec",
            "csrw stvec, {nv}",
            ss = out(reg) saved_sstatus,
            sv = out(reg) saved_stvec,
            nv = in(reg) ours,
            options(nomem, nostack),
        );
    }
    let res = f();
    // SAFETY: Restore firmware stvec and SIE bit immediately after probe completes.
    unsafe {
        core::arch::asm!("csrw stvec, {}", in(reg) saved_stvec, options(nomem, nostack));
        if (saved_sstatus & 0x2) != 0 {
            core::arch::asm!("csrsi sstatus, 0x2", options(nomem, nostack));
        }
    }
    res
}

#[cfg(target_arch = "riscv64")]
pub fn install_early_traps() -> bool {
    ensure_ex_table_registered();
    load_ap_traps();
    TRAPS_INSTALLED.store(true, Ordering::Release);
    true
}

#[cfg(target_arch = "riscv64")]
pub fn load_ap_traps() {
    let stvec = (abanto_rv64_stvec as usize as u64) & !3; // Direct mode (bits [1:0] == 00)
    // SAFETY: `abanto_rv64_stvec` is 4-byte aligned valid trap entry.
    unsafe {
        core::arch::asm!(
            "csrw sscratch, zero",
            "csrw stvec, {}",
            in(reg) stvec,
            options(nomem, nostack),
        );
    }
}

/// Enters RISC-V 64 U-mode via `sret` trampoline and returns cleanly on exit or fault recovery.
#[cfg(target_arch = "riscv64")]
pub fn enter_user_mode_trampoline(
    frame: &UserCallFrame,
    exit_stub_addr: u64,
    sandbox_slot: usize,
) -> i32 {
    if !traps_active() {
        let _ = install_early_traps();
    }
    if !push_sandbox_context(sandbox_slot) {
        return AbiStatus::InvalidRingOrStorage as i32;
    }
    let rec_pc = abanto_rv64_recovery_resume as usize as u64;
    KERNEL_RECOVERY_PC.store(rec_pc, Ordering::Release);
    // SAFETY: Saves recovery SP, drops to U-mode via `sret`, returns cleanly or via fault recovery.
    let rc = unsafe { abanto_rv64_enter_user_mode(frame as *const UserCallFrame, exit_stub_addr) };
    pop_sandbox_context();
    rc
}

#[cfg(target_arch = "riscv64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u8(addr: u64) -> Option<u8> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Faulting load instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "call abanto_rv64_probe_rd8",
                in("a0") addr,
                lateout("a0") val,
                lateout("a1") faulted,
                clobber_abi("C"),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val as u8)
        }
    })
}

#[cfg(target_arch = "riscv64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u16(addr: u64) -> Option<u16> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Faulting load instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "call abanto_rv64_probe_rd16",
                in("a0") addr,
                lateout("a0") val,
                lateout("a1") faulted,
                clobber_abi("C"),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val as u16)
        }
    })
}

#[cfg(target_arch = "riscv64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u32(addr: u64) -> Option<u32> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u32;
        let faulted: u64;
        // SAFETY: Faulting load instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "call abanto_rv64_probe_rd32",
                in("a0") addr,
                lateout("a0") val,
                lateout("a1") faulted,
                clobber_abi("C"),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val)
        }
    })
}

#[cfg(target_arch = "riscv64")]
#[allow(dead_code)]
pub fn safe_mmio_read_u64(addr: u64) -> Option<u64> {
    if addr == 0 {
        return None;
    }
    with_guarded_probe(|| {
        let val: u64;
        let faulted: u64;
        // SAFETY: Faulting load instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "call abanto_rv64_probe_rd64",
                in("a0") addr,
                lateout("a0") val,
                lateout("a1") faulted,
                clobber_abi("C"),
            );
        }
        if faulted != 0 {
            None
        } else {
            Some(val)
        }
    })
}

#[cfg(target_arch = "riscv64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u8(addr: u64, val: u8) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u64;
        // SAFETY: Faulting store instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "call abanto_rv64_probe_wr8",
                in("a0") addr,
                in("a1") val as u32,
                lateout("a0") faulted,
                clobber_abi("C"),
            );
        }
        faulted == 0
    })
}

#[cfg(target_arch = "riscv64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u16(addr: u64, val: u16) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u64;
        // SAFETY: Faulting store instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "call abanto_rv64_probe_wr16",
                in("a0") addr,
                in("a1") val as u32,
                lateout("a0") faulted,
                clobber_abi("C"),
            );
        }
        faulted == 0
    })
}

#[cfg(target_arch = "riscv64")]
#[allow(dead_code)]
pub fn safe_mmio_write_u32(addr: u64, val: u32) -> bool {
    if addr == 0 {
        return false;
    }
    with_guarded_probe(|| {
        let faulted: u64;
        // SAFETY: Faulting store instruction is registered in `EX_TABLE`.
        unsafe {
            core::arch::asm!(
                "call abanto_rv64_probe_wr32",
                in("a0") addr,
                in("a1") val,
                lateout("a0") faulted,
                clobber_abi("C"),
            );
        }
        faulted == 0
    })
}

// Fallback for any other architecture target (e.g. host test).
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
pub fn install_early_traps() -> bool {
    TRAPS_INSTALLED.store(true, Ordering::Release);
    true
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
#[allow(dead_code)]
pub fn load_ap_traps() {}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
#[allow(dead_code)]
pub fn safe_mmio_read_u8(addr: u64) -> Option<u8> {
    if addr == 0 {
        return None;
    }
    Some(unsafe { core::ptr::read_volatile(addr as *const u8) })
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
#[allow(dead_code)]
pub fn safe_mmio_read_u16(addr: u64) -> Option<u16> {
    if addr == 0 {
        return None;
    }
    Some(unsafe { core::ptr::read_volatile(addr as *const u16) })
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
#[allow(dead_code)]
pub fn safe_mmio_read_u32(addr: u64) -> Option<u32> {
    if addr == 0 {
        return None;
    }
    Some(unsafe { core::ptr::read_volatile(addr as *const u32) })
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
#[allow(dead_code)]
pub fn safe_mmio_read_u64(addr: u64) -> Option<u64> {
    if addr == 0 {
        return None;
    }
    Some(unsafe { core::ptr::read_volatile(addr as *const u64) })
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
#[allow(dead_code)]
pub fn safe_mmio_write_u8(addr: u64, val: u8) -> bool {
    if addr == 0 {
        return false;
    }
    unsafe { core::ptr::write_volatile(addr as *mut u8, val) };
    true
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
#[allow(dead_code)]
pub fn safe_mmio_write_u16(addr: u64, val: u16) -> bool {
    if addr == 0 {
        return false;
    }
    unsafe { core::ptr::write_volatile(addr as *mut u16, val) };
    true
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
#[allow(dead_code)]
pub fn safe_mmio_write_u32(addr: u64, val: u32) -> bool {
    if addr == 0 {
        return false;
    }
    unsafe { core::ptr::write_volatile(addr as *mut u32, val) };
    true
}

// ============================================================================
// Non-faulting Sentinel Probes (returning all-1s on fault via explicit ex_table)
// ============================================================================
#[inline]
#[allow(dead_code)]
pub fn probe_mmio_u8(addr: u64) -> u8 {
    safe_mmio_read_u8(addr).unwrap_or(0xFF)
}

#[inline]
#[allow(dead_code)]
pub fn probe_mmio_u16(addr: u64) -> u16 {
    safe_mmio_read_u16(addr).unwrap_or(0xFFFF)
}

#[inline]
#[allow(dead_code)]
pub fn probe_mmio_u32(addr: u64) -> u32 {
    safe_mmio_read_u32(addr).unwrap_or(0xFFFF_FFFF)
}

#[inline]
#[allow(dead_code)]
pub fn probe_mmio_u64(addr: u64) -> u64 {
    safe_mmio_read_u64(addr).unwrap_or(u64::MAX)
}
