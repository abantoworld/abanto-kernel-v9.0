//! Early fault-guarded CPU exception/trap vectors and non-faulting MMIO probe
//! table (`ex_table`) for x86_64 (`lidt`), AArch64 (`VBAR_EL1`/`VBAR_EL2`), and
//! RISC-V (`stvec`). Pure `#![no_std]`, zero heap, zero hardcoded device MMIO.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

const MAX_EX_TABLE: usize = 32;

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
// x86_64: Real 256-entry IDT (`lidt`) + #DE/#UD/#DF/#NP/#SS/#GP/#PF/#AC/#MC
// ============================================================================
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
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
extern "C" fn abanto_x86_trap_dispatch(frame_ptr: *mut X86TrapFrame) {
    if frame_ptr.is_null() {
        return;
    }
    // SAFETY: Assembly stub allocates and passes a valid `X86TrapFrame` on stack.
    let frame = unsafe { &mut *frame_ptr };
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
    // Fatal unguarded CPU fault: halt safely in a low-power loop instead of triple-faulting.
    loop {
        // SAFETY: Disabling interrupts and halting prevents cascading faults.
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
extern "C" {
    fn abanto_x86_isr_de();
    fn abanto_x86_isr_ud();
    fn abanto_x86_isr_df();
    fn abanto_x86_isr_np();
    fn abanto_x86_isr_ss();
    fn abanto_x86_isr_gp();
    fn abanto_x86_isr_pf();
    fn abanto_x86_isr_ac();
    fn abanto_x86_isr_mc();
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
fn ensure_x86_idt_populated() -> Idtr64 {
    if !X86_IDT_READY.load(Ordering::Acquire) {
        let cs: u16;
        // SAFETY: Reading active code segment selector is always valid on x86_64.
        unsafe {
            core::arch::asm!("mov {:x}, cs", out(reg) cs, options(nomem, nostack, preserves_flags));
        }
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

        let limit = (core::mem::size_of::<[IdtEntry64; 256]>() - 1) as u16;
        let base = idt.as_ptr() as u64;
        IDTR64_ADDR.store(base, Ordering::Release);
        IDTR64_LIMIT.store(limit as u32, Ordering::Release);
        X86_IDT_READY.store(true, Ordering::Release);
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
    let idtr = ensure_x86_idt_populated();
    // SAFETY: `idtr` points to a valid 256-entry static IDT matching the active CS selector.
    unsafe {
        core::arch::asm!("lidt [{}]", in(reg) &idtr, options(readonly, nostack, preserves_flags));
    }
    TRAPS_INSTALLED.store(true, Ordering::Release);
    true
}

/// Reloads the already-initialized IDT onto a secondary x86_64 AP core.
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn load_ap_traps() {
    let base = IDTR64_ADDR.load(Ordering::Acquire);
    let limit = IDTR64_LIMIT.load(Ordering::Acquire) as u16;
    if base == 0 || limit == 0 {
        return;
    }
    let idtr = Idtr64 { limit, base };
    // SAFETY: Points to BSP-initialized static `IDT64`.
    unsafe {
        core::arch::asm!("lidt [{}]", in(reg) &idtr, options(readonly, nostack, preserves_flags));
    }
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
// AArch64: 2 KiB-aligned `VBAR_EL1` & `VBAR_EL2` synchronous abort handlers
// ============================================================================
#[cfg(target_arch = "aarch64")]
#[no_mangle]
extern "C" fn abanto_aa64_trap_dispatch(frame_ptr: *mut u64, elr: u64, esr: u64, far: u64) -> u64 {
    record_trap(esr, elr, far);
    if let Some(fixup) = lookup_ex_fixup(elr) {
        if !frame_ptr.is_null() {
            // SAFETY: Assembly stub saves x0 at [sp+0] and x1 at [sp+8].
            unsafe { core::ptr::write_volatile(frame_ptr.add(1), 1) };
        }
        return fixup;
    }
    // Fatal unguarded abort: park cleanly without cascading aborts.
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
    // 0x000: CurrEL SP0 Sync
    "b abanto_aa64_sync_el1",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el1",
    // 0x200: CurrEL SPx Sync
    ".balign 128",
    "b abanto_aa64_sync_el1",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el1",
    // 0x400: LowerEL AArch64 Sync
    ".balign 128",
    "b abanto_aa64_sync_el1",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el1",
    // 0x600: LowerEL AArch32 Sync
    ".balign 128",
    "b abanto_aa64_sync_el1",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el1",

    ".balign 2048",
    ".global abanto_aa64_vbar_el2",
    "abanto_aa64_vbar_el2:",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_sync_el2",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_irq_park",
    ".balign 128",
    "b abanto_aa64_sync_el2",

    "abanto_aa64_irq_park:",
    "eret",

    "abanto_aa64_sync_el1:",
    "stp x0, x1, [sp, #-64]!",
    "stp x2, x3, [sp, #16]",
    "stp x29, x30, [sp, #32]",
    "mov x0, sp",
    "mrs x1, elr_el1",
    "mrs x2, esr_el1",
    "mrs x3, far_el1",
    "bl abanto_aa64_trap_dispatch",
    "msr elr_el1, x0",
    "ldp x29, x30, [sp, #32]",
    "ldp x2, x3, [sp, #16]",
    "ldp x0, x1, [sp], #64",
    "eret",

    "abanto_aa64_sync_el2:",
    "stp x0, x1, [sp, #-64]!",
    "stp x2, x3, [sp, #16]",
    "stp x29, x30, [sp, #32]",
    "mov x0, sp",
    "mrs x1, elr_el2",
    "mrs x2, esr_el2",
    "mrs x3, far_el2",
    "bl abanto_aa64_trap_dispatch",
    "msr elr_el2, x0",
    "ldp x29, x30, [sp, #32]",
    "ldp x2, x3, [sp, #16]",
    "ldp x0, x1, [sp], #64",
    "eret",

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
    if cur_el == 2 {
        let vbar = abanto_aa64_vbar_el2 as usize as u64;
        // SAFETY: `abanto_aa64_vbar_el2` is 2 KiB-aligned valid vector table.
        unsafe {
            core::arch::asm!("msr vbar_el2, {}", "isb", in(reg) vbar, options(nomem, nostack));
        }
    } else if cur_el == 1 {
        let vbar = abanto_aa64_vbar_el1 as usize as u64;
        // SAFETY: `abanto_aa64_vbar_el1` is 2 KiB-aligned valid vector table.
        unsafe {
            core::arch::asm!("msr vbar_el1, {}", "isb", in(reg) vbar, options(nomem, nostack));
        }
    }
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
// RISC-V 64: Direct-mode `stvec` trap handler + non-faulting MMIO probe
// ============================================================================
#[cfg(target_arch = "riscv64")]
#[no_mangle]
extern "C" fn abanto_rv64_trap_dispatch(frame_ptr: *mut u64, sepc: u64, scause: u64, stval: u64) -> u64 {
    record_trap(scause, sepc, stval);
    if let Some(fixup) = lookup_ex_fixup(sepc) {
        if !frame_ptr.is_null() {
            // SAFETY: Assembly stub saves `a1` at [sp + 16].
            unsafe { core::ptr::write_volatile(frame_ptr.add(2), 1) };
        }
        return fixup;
    }
    // Fatal unguarded trap: park hart cleanly.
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
    "addi sp, sp, -64",
    "sd ra, 0(sp)",
    "sd a0, 8(sp)",
    "sd a1, 16(sp)",
    "sd a2, 24(sp)",
    "sd t0, 32(sp)",
    "sd t1, 40(sp)",
    "mv a0, sp",
    "csrr a1, sepc",
    "csrr a2, scause",
    "csrr a3, stval",
    "call abanto_rv64_trap_dispatch",
    "csrw sepc, a0",
    "ld t1, 40(sp)",
    "ld t0, 32(sp)",
    "ld a2, 24(sp)",
    "ld a1, 16(sp)",
    "ld a0, 8(sp)",
    "ld ra, 0(sp)",
    "addi sp, sp, 64",
    "sret",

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
        core::arch::asm!("csrw stvec, {}", in(reg) stvec, options(nomem, nostack));
    }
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

// Fallback for any other architecture target.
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
