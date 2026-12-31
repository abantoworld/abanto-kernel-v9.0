//! RISC-V 64 Multi-Architecture Backend (zero hardcoded PLIC/CLINT addresses).
//! PLIC and CLINT MMIO bases are discovered dynamically from the firmware DTB.

use super::{mmio_write32, ArchBackend, PteFlags};
use abanto_abi::{BootHandoff, SavedHardwareProfile};
use core::cell::UnsafeCell;

pub struct RiscV64Backend;

const PLIC_THRESHOLD_OFFSET: usize = 0x0020_0000;
const PLIC_CLAIM_COMPLETE_OFFSET: usize = 0x0020_0004;

const PTE_V: u64 = 1 << 0;
const PTE_R: u64 = 1 << 1;
const PTE_W: u64 = 1 << 2;
const PTE_X: u64 = 1 << 3;
const PTE_U: u64 = 1 << 4;
const PTE_A: u64 = 1 << 6;
const PTE_D: u64 = 1 << 7;

#[repr(C, align(4096))]
struct Sv39Table {
    entries: [u64; 512],
}

struct SyncSv39(UnsafeCell<Sv39Table>);
unsafe impl Sync for SyncSv39 {}

static SV39_ROOT: SyncSv39 = SyncSv39(UnsafeCell::new(Sv39Table { entries: [0; 512] }));

#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    ".balign 4",
    ".global abanto_riscv_stvec",
    "abanto_riscv_stvec:",
    "sret",
);

#[cfg(target_arch = "riscv64")]
extern "C" {
    static abanto_riscv_stvec: u8;
}

/// Installs Supervisor trap vector (`stvec`) and Sv39 identity page table (`satp`).
pub fn init_mmu_and_traps(handoff: &BootHandoff, _profile: &SavedHardwareProfile) -> u32 {
    #[cfg(target_arch = "riscv64")]
    unsafe {
        let stvec_addr = ((&abanto_riscv_stvec as *const u8) as u64) & !0x3;
        core::arch::asm!("csrw stvec, {}", in(reg) stvec_addr, options(nostack));

        let root = &mut *SV39_ROOT.0.get();
        let mut i = 0usize;
        while i < 64 {
            let ppn = ((i as u64) << 18) << 10;
            root.entries[i] = ppn | PTE_V | PTE_R | PTE_W | PTE_X | PTE_A | PTE_D;
            i += 1;
        }
        if handoff.hhdm_offset == 0 {
            let root_phys = root as *const Sv39Table as u64;
            let satp_val = (8u64 << 60) | (root_phys >> 12);
            core::arch::asm!(
                "csrw satp, {}",
                "sfence.vma zero, zero",
                in(reg) satp_val,
                options(nostack),
            );
        }
        return 64 * 512;
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        let _ = handoff;
        0
    }
}

impl ArchBackend for RiscV64Backend {
    fn init_interrupt_controller(&self, plic_base: u64) {
        if plic_base == 0 {
            return;
        }
        // Set context-0 priority threshold to 0 so all enabled IRQs can fire.
        // SAFETY: `plic_base` originates dynamically from the firmware DTB.
        unsafe {
            mmio_write32(plic_base, PLIC_THRESHOLD_OFFSET, 0);
        }
    }

    fn init_timer(&self, _clint_base: u64) {
        // Timer programming is performed via dynamically located CLINT/SBI.
    }

    fn read_timestamp(&self) -> u64 {
        #[cfg(target_arch = "riscv64")]
        {
            let t: u64;
            // SAFETY: `rdtime` reads platform time CSR.
            unsafe {
                core::arch::asm!("rdtime {}", out(reg) t, options(nomem, nostack));
            }
            t
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            0
        }
    }

    fn encode_pte(&self, phys_addr: u64, flags: u64) -> u64 {
        if flags & PteFlags::PRESENT == 0 {
            return 0;
        }
        let ppn = (phys_addr >> 12) << 10;
        let mut pte = ppn | PTE_V | PTE_R | PTE_A;
        if flags & PteFlags::WRITABLE != 0 {
            pte |= PTE_W | PTE_D;
        }
        if flags & PteFlags::EXECUTE != 0 {
            pte |= PTE_X;
        }
        if flags & PteFlags::USER != 0 {
            pte |= PTE_U;
        }
        pte
    }

    fn invalidate_tlb_page(&self, virt_addr: u64) {
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Flushes single VA mapping in supervisor mode.
        unsafe {
            core::arch::asm!("sfence.vma {}, zero", in(reg) virt_addr, options(nostack));
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            let _ = virt_addr;
        }
    }

    fn acknowledge_irq(&self, plic_base: u64, vector: u32) {
        if plic_base == 0 {
            return;
        }
        // SAFETY: `plic_base` originates dynamically from the firmware DTB.
        unsafe { mmio_write32(plic_base, PLIC_CLAIM_COMPLETE_OFFSET, vector) };
    }

    fn wait_for_interrupt(&self) {
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Suspends hart until interrupt arrives.
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
        #[cfg(not(target_arch = "riscv64"))]
        core::hint::spin_loop();
    }
}
