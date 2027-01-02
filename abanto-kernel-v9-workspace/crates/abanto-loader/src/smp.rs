//! Real multi-core SMP secondary CPU bring-up:
//! - x86_64: Local APIC `INIT` + `SIPI` real->protected->long-mode trampoline
//!   (supports both x2APIC MSR and xAPIC MMIO from discovered `IA32_APIC_BASE`/`intc_base`)
//! - AArch64: PSCI `CPU_ON` (`0xC400_0003` / `0x8400_0003`, `HVC`/`SMC` conduit)
//! - RISC-V 64: SBI HSM `hart_start` (`eid = 0x48534D`, `fid = 0`)
//!
//! Pure `#![no_std]`, zero heap, bounded timeouts, zero hardcoded MMIO bases.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const MAX_AP_CORES: usize = 16;
const AP_STACK_BYTES: usize = 16 * 1024;
const AP_MAILBOX_MAGIC: u64 = 0x414B_534D_5030_3930; // "AKSMP090"

#[repr(C, align(16))]
struct ApStack([u8; AP_STACK_BYTES]);

struct SyncApStacks(UnsafeCell<[ApStack; MAX_AP_CORES]>);
// SAFETY: Each secondary CPU receives its own exclusive stack slot indexed by `ap_slot`.
unsafe impl Sync for SyncApStacks {}

static AP_STACKS: SyncApStacks =
    SyncApStacks(UnsafeCell::new([const { ApStack([0u8; AP_STACK_BYTES]) }; MAX_AP_CORES]));

#[repr(C, align(64))]
pub struct ApMailbox {
    pub magic: u64,
    pub stack_top: u64,
    pub ttbr0_or_cr3: u64,
    pub ttbr1_or_extra: u64,
    pub mair: u64,
    pub tcr: u64,
    pub rust_entry: u64,
    pub hw_cpu_id: u64,
    pub slot_index: u32,
    pub online_flag: u32,
}

impl ApMailbox {
    const fn empty() -> Self {
        Self {
            magic: 0,
            stack_top: 0,
            ttbr0_or_cr3: 0,
            ttbr1_or_extra: 0,
            mair: 0,
            tcr: 0,
            rust_entry: 0,
            hw_cpu_id: 0,
            slot_index: 0,
            online_flag: 0,
        }
    }
}

struct SyncMailboxes(UnsafeCell<[ApMailbox; MAX_AP_CORES]>);
// SAFETY: Each slot is written by BSP prior to starting that AP and read by that AP.
unsafe impl Sync for SyncMailboxes {}

static AP_MAILBOXES: SyncMailboxes =
    SyncMailboxes(UnsafeCell::new([const { ApMailbox::empty() }; MAX_AP_CORES]));

static ONLINE_CPU_COUNT: AtomicU32 = AtomicU32::new(1);
static SMP_STARTED: AtomicBool = AtomicBool::new(false);
static X86_TRAMPOLINE_PHYS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn online_cpu_count() -> u32 {
    ONLINE_CPU_COUNT.load(Ordering::Acquire).max(1)
}

#[inline]
#[allow(dead_code)]
pub fn set_x86_trampoline_phys(phys: u64) {
    if phys != 0 && phys < 0x10_0000 && (phys & 0xFFF) == 0 {
        X86_TRAMPOLINE_PHYS.store(phys, Ordering::Release);
    }
}

#[no_mangle]
extern "C" fn abanto_ap_rust_entry(mailbox_ptr: *mut ApMailbox) -> ! {
    if !mailbox_ptr.is_null() {
        // SAFETY: BSP populated this exclusive `ApMailbox` prior to waking this core.
        let mb = unsafe { &mut *mailbox_ptr };
        if mb.magic == AP_MAILBOX_MAGIC {
            // Install the shared early fault-guarded trap vector on this secondary CPU.
            crate::trap::load_ap_traps();
            // Publish online status and increment global online CPU counter atomically.
            unsafe {
                core::ptr::write_volatile(&mut mb.online_flag, 1);
            }
            core::sync::atomic::fence(Ordering::SeqCst);
            ONLINE_CPU_COUNT.fetch_add(1, Ordering::AcqRel);
        }
    }
    loop {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Park secondary AP safely in low-power wait loop.
        unsafe { core::arch::asm!("cli", "hlt", options(nomem, nostack)) };
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Park secondary CPU safely with WFE.
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Park secondary hart safely with WFI.
        unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
        core::hint::spin_loop();
    }
}

#[inline]
#[allow(dead_code)]
fn smp_counter_now() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let lo: u32;
        let hi: u32;
        // SAFETY: `rdtsc` is always available on x86_64.
        unsafe {
            core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
        }
        ((hi as u64) << 32) | (lo as u64)
    }
    #[cfg(target_arch = "aarch64")]
    {
        let v: u64;
        // SAFETY: `cntvct_el0` is the standard ARMv8 virtual monotonic counter.
        unsafe {
            core::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags));
        }
        v
    }
    #[cfg(target_arch = "riscv64")]
    {
        let v: u64;
        // SAFETY: `time` CSR is the standard RISC-V monotonic timer.
        unsafe {
            core::arch::asm!("csrr {}, time", out(reg) v, options(nomem, nostack, preserves_flags));
        }
        v
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        0
    }
}

#[inline]
#[allow(dead_code)]
fn smp_ticks_per_ms() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let freq: u64;
        // SAFETY: `cntfrq_el0` reports ARMv8 generic timer frequency in Hz.
        unsafe {
            core::arch::asm!("mrs {}, cntfrq_el0", out(reg) freq, options(nomem, nostack, preserves_flags));
        }
        if freq != 0 { (freq / 1000).max(1) } else { 0 }
    }
    #[cfg(target_arch = "x86_64")]
    {
        3_000_000
    }
    #[cfg(target_arch = "riscv64")]
    {
        50_000
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        0
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn smp_delay_us(us: u64) {
    let ticks_per_ms = smp_ticks_per_ms();
    let target_ticks = ticks_per_ms.saturating_mul(us).saturating_add(999) / 1000;
    let start = smp_counter_now();
    let mut iters = 0u32;
    let cap = (us.saturating_mul(256)).min(4_000_000) as u32;
    while iters < cap {
        if target_ticks > 0 {
            let now = smp_counter_now();
            if now != start && now.wrapping_sub(start) >= target_ticks {
                break;
            }
        }
        core::hint::spin_loop();
        iters += 1;
    }
}

#[inline]
#[allow(dead_code)]
fn wait_for_ap_online_ms(slot_idx: usize, timeout_ms: u64, fallback_max_iters: u32) -> bool {
    let mb_ptr = unsafe { (*AP_MAILBOXES.0.get()).as_ptr().add(slot_idx) };
    let budget = smp_ticks_per_ms().saturating_mul(timeout_ms);
    let start = smp_counter_now();
    let mut i = 0u32;
    while i < fallback_max_iters {
        let fl = unsafe { core::ptr::read_volatile(&(*mb_ptr).online_flag) };
        if fl != 0 {
            return true;
        }
        if budget > 0 {
            let now = smp_counter_now();
            if now != start && now.wrapping_sub(start) >= budget {
                break;
            }
        }
        core::hint::spin_loop();
        i += 1;
    }
    false
}

// ============================================================================
// x86_64: Local APIC INIT + SIPI real-mode -> long-mode trampoline
// ============================================================================
#[cfg(target_arch = "x86_64")]
unsafe fn x86_rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: Caller only queries standard architectural APIC MSRs.
    unsafe {
        core::arch::asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[cfg(target_arch = "x86_64")]
unsafe fn x86_wrmsr(msr: u32, val: u64) {
    let lo = val as u32;
    let hi = (val >> 32) as u32;
    // SAFETY: Caller writes validated x2APIC ICR MSR values.
    unsafe {
        core::arch::asm!("wrmsr", in("ecx") msr, in("eax") lo, in("edx") hi, options(nomem, nostack, preserves_flags));
    }
}

#[cfg(target_arch = "x86_64")]
fn x86_send_ipi_init_sipi(
    use_x2apic: bool,
    apic_mmio: u64,
    target_apic_id: u32,
    sipi_vector: u8,
) -> bool {
    let init_assert: u32 = 0x0000_4500; // Delivery=INIT(101), Level=Assert(1), Trigger=Edge
    let init_deassert: u32 = 0x0000_8500; // Delivery=INIT(101), Level=De-assert(0), Trigger=Level
    let sipi: u32 = 0x0000_4600 | (sipi_vector as u32); // Delivery=SIPI(110), Vector

    if use_x2apic {
        let icr_hi = (target_apic_id as u64) << 32;
        unsafe {
            x86_wrmsr(0x830, icr_hi | (init_assert as u64));
            smp_delay_us(10_000);
            x86_wrmsr(0x830, icr_hi | (init_deassert as u64));
            smp_delay_us(200);
            x86_wrmsr(0x830, icr_hi | (sipi as u64));
            smp_delay_us(200);
            x86_wrmsr(0x830, icr_hi | (sipi as u64));
        }
        return true;
    }
    if apic_mmio == 0 {
        return false;
    }
    // xAPIC MMIO: ICR_HI at +0x310 (bits 24..31 = target APIC ID), ICR_LO at +0x300
    let target_hi = target_apic_id << 24;
    if !crate::trap::safe_mmio_write_u32(apic_mmio + 0x310, target_hi) {
        return false;
    }
    if !crate::trap::safe_mmio_write_u32(apic_mmio + 0x300, init_assert) {
        return false;
    }
    smp_delay_us(10_000);
    let _ = crate::trap::safe_mmio_write_u32(apic_mmio + 0x310, target_hi);
    let _ = crate::trap::safe_mmio_write_u32(apic_mmio + 0x300, init_deassert);
    smp_delay_us(200);
    let _ = crate::trap::safe_mmio_write_u32(apic_mmio + 0x310, target_hi);
    let _ = crate::trap::safe_mmio_write_u32(apic_mmio + 0x300, sipi);
    smp_delay_us(200);
    let _ = crate::trap::safe_mmio_write_u32(apic_mmio + 0x310, target_hi);
    let _ = crate::trap::safe_mmio_write_u32(apic_mmio + 0x300, sipi);
    true
}

/// Compact 16-bit real-mode -> 32-bit protected -> 64-bit long-mode AP startup stub.
/// Mailbox pointers live at fixed offsets at `trampoline_phys + 0x100`:
///   +0x100: u64 cr3_phys
///   +0x108: u64 rust_entry (abanto_ap_rust_entry)
///   +0x110: u64 stack_top
///   +0x118: u64 mailbox_ptr
///   +0x120: u64 la57_flag (1 if CR4.LA57 must be set)
#[cfg(target_arch = "x86_64")]
fn write_x86_ap_trampoline(tramp_phys: u64, cr3_phys: u64, stack_top: u64, mailbox_ptr: u64, la57: bool) {
    let base = tramp_phys as *mut u8;
    // SAFETY: Caller verified `tramp_phys` is a writable 4 KiB low-RAM page (< 1 MiB).
    unsafe { core::ptr::write_bytes(base, 0, 512) };

    // Write GDT (null, 64-bit code 0x08, data 0x10) at +0x80
    let gdt_phys = tramp_phys + 0x80;
    let gdt: [u64; 3] = [
        0x0000_0000_0000_0000,
        0x00AF_9A00_0000_FFFF, // 64-bit ring-0 code descriptor
        0x00CF_9200_0000_FFFF, // ring-0 data descriptor
    ];
    let mut gi = 0usize;
    while gi < 3 {
        unsafe { core::ptr::write_unaligned(base.add(0x80 + gi * 8).cast::<u64>(), gdt[gi]) };
        gi += 1;
    }
    // GDTR at +0xA0 (limit=23, base=gdt_phys)
    unsafe {
        core::ptr::write_unaligned(base.add(0xA0).cast::<u16>(), 23);
        core::ptr::write_unaligned(base.add(0xA2).cast::<u32>(), gdt_phys as u32);
    }

    // Populate mailbox parameters at +0x100
    let entry_fn = abanto_ap_rust_entry as usize as u64;
    unsafe {
        core::ptr::write_unaligned(base.add(0x100).cast::<u64>(), cr3_phys);
        core::ptr::write_unaligned(base.add(0x108).cast::<u64>(), entry_fn);
        core::ptr::write_unaligned(base.add(0x110).cast::<u64>(), stack_top);
        core::ptr::write_unaligned(base.add(0x118).cast::<u64>(), mailbox_ptr);
        core::ptr::write_unaligned(base.add(0x120).cast::<u64>(), if la57 { 1 } else { 0 });
    }

    // 16-bit real-mode -> 64-bit long-mode direct trampoline code at +0x00.
    // On entry: CS = tramp_phys >> 4, IP = 0.
    let seg_cs = (tramp_phys >> 4) as u16;
    let far64_addr = (tramp_phys + 0x48) as u32;
    let gdtr_addr = (tramp_phys + 0xA0) as u16;
    let cr3_off = 0x100u16;
    let la57_off = 0x120u16;
    let mut code = [0u8; 72];
    let mut p = 0usize;
    let mut push = |bytes: &[u8]| {
        let mut k = 0usize;
        while k < bytes.len() && p < code.len() {
            code[p] = bytes[k];
            p += 1;
            k += 1;
        }
    };
    // cli; cld; ax = cs; ds = ax; es = ax; ss = ax
    push(&[0xFA, 0xFC, 0x8C, 0xC8, 0x8E, 0xD8, 0x8E, 0xC0, 0x8E, 0xD0]);
    // lgdt [ds:0xA0]
    let _ = gdtr_addr;
    push(&[0x0F, 0x01, 0x16, 0xA0, 0x00]);
    // Enable PAE (CR4.PAE = bit 5) and optionally LA57 (bit 12)
    push(&[0x0F, 0x20, 0xE0]); // mov eax, cr4
    push(&[0x0C, 0x20]); // or al, 0x20
    let _ = la57_off;
    if la57 {
        push(&[0x0D, 0x00, 0x10, 0x00, 0x00]); // or eax, 0x1000
    }
    push(&[0x0F, 0x22, 0xE0]); // mov cr4, eax
    // mov eax, [ds:0x100]; mov cr3, eax
    let _ = cr3_off;
    push(&[0xA1, 0x00, 0x01, 0x0F, 0x22, 0xD8]);
    // Enable EFER.LME (bit 8) via MSR 0xC0000080
    push(&[0xB9, 0x80, 0x00, 0x00, 0xC0]); // mov ecx, 0xC0000080
    push(&[0x0F, 0x32]); // rdmsr
    push(&[0x0D, 0x00, 0x01, 0x00, 0x00]); // or eax, 0x100
    push(&[0x0F, 0x30]); // wrmsr
    // Enable CR0.PE | CR0.PG
    push(&[0x0F, 0x20, 0xC0]); // mov eax, cr0
    push(&[0x0D, 0x01, 0x00, 0x00, 0x80]); // or eax, 0x80000001
    push(&[0x0F, 0x22, 0xC0]); // mov cr0, eax
    // Far jump to 64-bit long-mode entry at +0x48 (selector 0x08)
    let _ = seg_cs;
    push(&[0x66, 0xEA]);
    push(&far64_addr.to_le_bytes());
    push(&[0x08, 0x00]);

    unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), base, p) };

    // 64-bit entry code at +0x48:
    //   mov ax, 0x10; mov ds/es/ss, ax
    //   mov rax, tramp_phys + 0x100
    //   mov rsp, [rax + 0x10]
    //   mov rdi, [rax + 0x18] (SysV / C arg0)
    //   mov rcx, rdi          (EFI arg0)
    //   mov rax, [rax + 0x08]
    //   call rax
    //   hlt; jmp $-1
    let mut lm = [0u8; 48];
    let mut lp = 0usize;
    let mut lpush = |bytes: &[u8]| {
        let mut k = 0usize;
        while k < bytes.len() && lp < lm.len() {
            lm[lp] = bytes[k];
            lp += 1;
            k += 1;
        }
    };
    lpush(&[0x66, 0xB8, 0x10, 0x00]); // mov ax, 0x10
    lpush(&[0x8E, 0xD8, 0x8E, 0xC0, 0x8E, 0xD0]); // ds, es, ss
    lpush(&[0x48, 0xB8]); // mov rax, imm64
    lpush(&(tramp_phys + 0x100).to_le_bytes());
    lpush(&[0x48, 0x8B, 0x60, 0x10]); // mov rsp, [rax + 0x10]
    lpush(&[0x48, 0x8B, 0x78, 0x18]); // mov rdi, [rax + 0x18]
    lpush(&[0x48, 0x89, 0xF9]); // mov rcx, rdi
    lpush(&[0x48, 0x8B, 0x40, 0x08]); // mov rax, [rax + 0x08]
    lpush(&[0xFF, 0xD0]); // call rax
    lpush(&[0xF4, 0xEB, 0xFD]); // hlt; jmp $-1
    unsafe { core::ptr::copy_nonoverlapping(lm.as_ptr(), base.add(0x48), lp) };
    core::sync::atomic::fence(Ordering::SeqCst);
}

#[cfg(target_arch = "x86_64")]
pub fn start_secondary_cpus(
    hw_ids: &[u64],
    total_cores_hint: usize,
    intc_base: u64,
    active_pt_root: u64,
    _active_hhdm_root: u64,
) -> u32 {
    if SMP_STARTED.swap(true, Ordering::AcqRel) {
        return online_cpu_count();
    }
    let tramp_phys = X86_TRAMPOLINE_PHYS.load(Ordering::Acquire);
    if tramp_phys == 0 || tramp_phys >= 0x10_0000 || active_pt_root == 0 {
        return online_cpu_count();
    }
    let apic_msr = unsafe { x86_rdmsr(0x1B) };
    if (apic_msr & (1 << 11)) == 0 {
        return online_cpu_count();
    }
    let use_x2apic = (apic_msr & (1 << 10)) != 0;
    let apic_mmio = if intc_base != 0 {
        intc_base
    } else {
        apic_msr & 0xFFFF_FFFF_F000
    };
    let bsp_apic_id: u32 = if use_x2apic {
        unsafe { x86_rdmsr(0x802) as u32 }
    } else {
        crate::trap::safe_mmio_read_u32(apic_mmio + 0x20)
            .map(|v| v >> 24)
            .unwrap_or(0)
    };
    let cr4: u64;
    unsafe {
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    let la57 = (cr4 & (1 << 12)) != 0;
    let sipi_vec = (tramp_phys >> 12) as u8;
    let target_count = total_cores_hint.max(hw_ids.len()).min(MAX_AP_CORES);
    let mut slot = 1usize;
    let mut idx = 0usize;
    while idx < target_count && slot < MAX_AP_CORES {
        let target_id = if idx < hw_ids.len() {
            hw_ids[idx] as u32
        } else {
            idx as u32
        };
        if target_id == bsp_apic_id {
            idx += 1;
            continue;
        }
        // SAFETY: Slot `slot` is exclusively assigned to this AP startup attempt.
        let mb = unsafe { &mut (*AP_MAILBOXES.0.get())[slot] };
        let stack_top = unsafe {
            let st_ptr = (*AP_STACKS.0.get())[slot].0.as_ptr() as u64;
            st_ptr + AP_STACK_BYTES as u64
        };
        *mb = ApMailbox {
            magic: AP_MAILBOX_MAGIC,
            stack_top,
            ttbr0_or_cr3: active_pt_root,
            ttbr1_or_extra: 0,
            mair: 0,
            tcr: 0,
            rust_entry: abanto_ap_rust_entry as usize as u64,
            hw_cpu_id: target_id as u64,
            slot_index: slot as u32,
            online_flag: 0,
        };
        write_x86_ap_trampoline(
            tramp_phys,
            active_pt_root,
            stack_top,
            (mb as *mut ApMailbox) as u64,
            la57,
        );
        if x86_send_ipi_init_sipi(use_x2apic, apic_mmio, target_id, sipi_vec) {
            let _ = wait_for_ap_online_ms(slot, 50, 1_500_000);
        }
        slot += 1;
        idx += 1;
    }
    online_cpu_count()
}

// ============================================================================
// AArch64: PSCI `CPU_ON` (0xC400_0003 / 0x8400_0003) secondary core wake-up
// ============================================================================
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".balign 16",
    ".global abanto_aa64_ap_entry",
    "abanto_aa64_ap_entry:",
    // x0 = pointer to ApMailbox
    "msr daifset, #0xF",
    "ldr x1, [x0, #8]",   // stack_top
    "mov sp, x1",
    "mov x19, x0",         // save mailbox pointer
    // Install active TTBR/MAIR/TCR when provided (EL1 or EL2)
    "mrs x2, CurrentEL",
    "lsr x2, x2, #2",
    "and x2, x2, #3",
    "cmp x2, #2",
    "b.eq 2f",
    "ldr x3, [x19, #32]",  // mair
    "cbz x3, 1f",
    "msr mair_el1, x3",
    "ldr x3, [x19, #40]",  // tcr
    "msr tcr_el1, x3",
    "ldr x3, [x19, #16]",  // ttbr0
    "msr ttbr0_el1, x3",
    "ldr x3, [x19, #24]",  // ttbr1
    "msr ttbr1_el1, x3",
    "isb",
    "tlbi vmalle1",
    "dsb ish",
    "isb",
    "b 1f",
    "2:",
    "ldr x3, [x19, #32]",  // mair
    "cbz x3, 1f",
    "msr mair_el2, x3",
    "ldr x3, [x19, #40]",  // tcr
    "msr tcr_el2, x3",
    "ldr x3, [x19, #16]",  // ttbr0
    "msr ttbr0_el2, x3",
    "isb",
    "tlbi alle2",
    "dsb ish",
    "isb",
    "1:",
    "mov x0, x19",
    "ldr x4, [x19, #48]",  // rust_entry
    "blr x4",
    "3: wfe",
    "b 3b",
);

#[cfg(target_arch = "aarch64")]
extern "C" {
    fn abanto_aa64_ap_entry();
}

#[cfg(target_arch = "aarch64")]
const PSCI_CPU_ON_SMC64: u64 = 0xC400_0003;
#[cfg(target_arch = "aarch64")]
const PSCI_CPU_ON_SMC32: u64 = 0x8400_0003;

#[cfg(target_arch = "aarch64")]
fn psci_cpu_on_call(use_hvc: bool, fid: u64, target_mpidr: u64, entry_phys: u64, ctx_id: u64) -> i64 {
    let mut ret: i64;
    if use_hvc {
        // SAFETY: Standard ARM PSCI `CPU_ON` hypervisor call (HVC).
        unsafe {
            core::arch::asm!(
                "hvc #0",
                inlateout("x0") fid as i64 => ret,
                in("x1") target_mpidr,
                in("x2") entry_phys,
                in("x3") ctx_id,
                clobber_abi("C"),
            );
        }
    } else {
        // SAFETY: Standard ARM PSCI `CPU_ON` secure monitor call (SMC).
        unsafe {
            core::arch::asm!(
                "smc #0",
                inlateout("x0") fid as i64 => ret,
                in("x1") target_mpidr,
                in("x2") entry_phys,
                in("x3") ctx_id,
                clobber_abi("C"),
            );
        }
    }
    ret
}

#[cfg(target_arch = "aarch64")]
pub fn start_secondary_cpus(
    hw_ids: &[u64],
    total_cores_hint: usize,
    _intc_base: u64,
    active_pt_root: u64,
    active_hhdm_root: u64,
) -> u32 {
    if SMP_STARTED.swap(true, Ordering::AcqRel) {
        return online_cpu_count();
    }
    let mpidr: u64;
    let cur_el_raw: u64;
    unsafe {
        core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mrs {}, CurrentEL", out(reg) cur_el_raw, options(nomem, nostack, preserves_flags));
    }
    let bsp_aff = mpidr & 0x00FF_00FF_FFFF;
    let cur_el = (cur_el_raw >> 2) & 0x3;
    let use_hvc = crate::scan::psci_uses_hvc().unwrap_or(cur_el == 1);
    let (mair, tcr): (u64, u64) = if cur_el == 2 {
        let m: u64;
        let t: u64;
        unsafe {
            core::arch::asm!("mrs {}, mair_el2", out(reg) m, options(nomem, nostack, preserves_flags));
            core::arch::asm!("mrs {}, tcr_el2", out(reg) t, options(nomem, nostack, preserves_flags));
        }
        (m, t)
    } else {
        let m: u64;
        let t: u64;
        unsafe {
            core::arch::asm!("mrs {}, mair_el1", out(reg) m, options(nomem, nostack, preserves_flags));
            core::arch::asm!("mrs {}, tcr_el1", out(reg) t, options(nomem, nostack, preserves_flags));
        }
        (m, t)
    };
    let entry_phys = abanto_aa64_ap_entry as usize as u64;
    let target_count = total_cores_hint.max(hw_ids.len()).min(MAX_AP_CORES);
    let mut slot = 1usize;
    let mut idx = 0usize;
    while idx < target_count && slot < MAX_AP_CORES {
        let target_mpidr = if idx < hw_ids.len() {
            hw_ids[idx]
        } else {
            idx as u64
        };
        if (target_mpidr & 0x00FF_00FF_FFFF) == bsp_aff {
            idx += 1;
            continue;
        }
        let mb = unsafe { &mut (*AP_MAILBOXES.0.get())[slot] };
        let stack_top = unsafe {
            let st_ptr = (*AP_STACKS.0.get())[slot].0.as_ptr() as u64;
            st_ptr + AP_STACK_BYTES as u64
        };
        *mb = ApMailbox {
            magic: AP_MAILBOX_MAGIC,
            stack_top,
            ttbr0_or_cr3: active_pt_root,
            ttbr1_or_extra: active_hhdm_root,
            mair,
            tcr,
            rust_entry: abanto_ap_rust_entry as usize as u64,
            hw_cpu_id: target_mpidr,
            slot_index: slot as u32,
            online_flag: 0,
        };
        let mb_phys = (mb as *mut ApMailbox) as u64;
        // Flush mailbox to PoC so newly powered CPU with caches off sees valid data.
        crate::synth::sync_code_cache(mb_phys as *const u8, core::mem::size_of::<ApMailbox>());
        let mut rc = psci_cpu_on_call(use_hvc, PSCI_CPU_ON_SMC64, target_mpidr, entry_phys, mb_phys);
        if rc == -1 {
            // NOT_SUPPORTED for 64-bit call ID; fall back to SMC32/HVC32 CPU_ON.
            rc = psci_cpu_on_call(use_hvc, PSCI_CPU_ON_SMC32, target_mpidr, entry_phys, mb_phys);
        }
        if rc == 0 {
            let _ = wait_for_ap_online_ms(slot, 50, 1_500_000);
        }
        slot += 1;
        idx += 1;
    }
    online_cpu_count()
}

// ============================================================================
// RISC-V 64: SBI HSM `hart_start` (eid = 0x48534D, fid = 0)
// ============================================================================
#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    ".balign 4",
    ".global abanto_rv64_ap_entry",
    "abanto_rv64_ap_entry:",
    // a0 = hart_id, a1 = opaque (pointer to ApMailbox)
    "csrci sstatus, 0x2",
    "csrw sie, zero",
    "mv s0, a1",
    "ld sp, 8(s0)",       // stack_top
    "ld t0, 16(s0)",      // satp value
    "beqz t0, 1f",
    "fence rw, rw",
    "csrw satp, t0",
    "sfence.vma zero, zero",
    "fence.i",
    "1:",
    "mv a0, s0",
    "ld t1, 48(s0)",      // rust_entry
    "jalr ra, t1, 0",
    "2: wfi",
    "j 2b",
);

#[cfg(target_arch = "riscv64")]
extern "C" {
    fn abanto_rv64_ap_entry();
}

#[cfg(target_arch = "riscv64")]
const SBI_EXT_HSM: u64 = 0x48534D; // "HSM"
#[cfg(target_arch = "riscv64")]
const SBI_HSM_HART_START: u64 = 0;

#[cfg(target_arch = "riscv64")]
fn sbi_hart_start(hart_id: u64, start_addr: u64, opaque: u64) -> i64 {
    let err: i64;
    let _val: i64;
    // SAFETY: Standard RISC-V SBI HSM extension call (`ecall`).
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") SBI_EXT_HSM,
            in("a6") SBI_HSM_HART_START,
            inlateout("a0") hart_id as i64 => err,
            inlateout("a1") start_addr as i64 => _val,
            in("a2") opaque,
            options(nostack),
        );
    }
    err
}

#[cfg(target_arch = "riscv64")]
pub fn start_secondary_cpus(
    hw_ids: &[u64],
    total_cores_hint: usize,
    _intc_base: u64,
    active_pt_root: u64,
    _active_hhdm_root: u64,
) -> u32 {
    if SMP_STARTED.swap(true, Ordering::AcqRel) {
        return online_cpu_count();
    }
    let satp_val: u64;
    unsafe {
        core::arch::asm!("csrr {}, satp", out(reg) satp_val, options(nomem, nostack, preserves_flags));
    }
    let use_satp = if active_pt_root != 0 && (satp_val >> 60) != 0 {
        (satp_val & (0xF << 60)) | (active_pt_root >> 12)
    } else {
        satp_val
    };
    let entry_phys = abanto_rv64_ap_entry as usize as u64;
    let target_count = total_cores_hint.max(hw_ids.len()).min(MAX_AP_CORES);
    let mut slot = 1usize;
    let mut idx = 0usize;
    while idx < target_count && slot < MAX_AP_CORES {
        let hart_id = if idx < hw_ids.len() {
            hw_ids[idx]
        } else {
            idx as u64
        };
        let mb = unsafe { &mut (*AP_MAILBOXES.0.get())[slot] };
        let stack_top = unsafe {
            let st_ptr = (*AP_STACKS.0.get())[slot].0.as_ptr() as u64;
            st_ptr + AP_STACK_BYTES as u64
        };
        *mb = ApMailbox {
            magic: AP_MAILBOX_MAGIC,
            stack_top,
            ttbr0_or_cr3: use_satp,
            ttbr1_or_extra: 0,
            mair: 0,
            tcr: 0,
            rust_entry: abanto_ap_rust_entry as usize as u64,
            hw_cpu_id: hart_id,
            slot_index: slot as u32,
            online_flag: 0,
        };
        let mb_phys = (mb as *mut ApMailbox) as u64;
        let rc = sbi_hart_start(hart_id, entry_phys, mb_phys);
        // SBI returns 0 on success, -6 (SBI_ERR_ALREADY_AVAILABLE) if this is the boot hart.
        if rc == 0 {
            let _ = wait_for_ap_online_ms(slot, 50, 1_500_000);
        }
        slot += 1;
        idx += 1;
    }
    online_cpu_count()
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
pub fn start_secondary_cpus(
    _hw_ids: &[u64],
    _total_cores_hint: usize,
    _intc_base: u64,
    _active_pt_root: u64,
    _active_hhdm_root: u64,
) -> u32 {
    online_cpu_count()
}
