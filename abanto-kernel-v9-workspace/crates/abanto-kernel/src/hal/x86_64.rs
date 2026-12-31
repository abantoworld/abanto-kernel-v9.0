//! x86_64 Multi-Architecture Backend (zero hardcoded APIC/IOAPIC/port addresses).
//! All controller bases are discovered dynamically from ACPI MADT / HPET tables.

use super::{mmio_read32, mmio_write32, ArchBackend, PteFlags};

pub struct X86_64Backend;

const LAPIC_SVR_OFFSET: usize = 0x00F0;
const LAPIC_EOI_OFFSET: usize = 0x00B0;
const LAPIC_SVR_ENABLE: u32 = 1 << 8;
const LAPIC_SPURIOUS_VEC: u32 = 0xFF;

const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_USER: u64 = 1 << 2;
const PTE_WRITE_THROUGH: u64 = 1 << 3;
const PTE_CACHE_DISABLE: u64 = 1 << 4;
const PTE_NO_EXEC: u64 = 1 << 63;

impl ArchBackend for X86_64Backend {
    fn init_interrupt_controller(&self, lapic_base: u64) {
        if lapic_base == 0 {
            return;
        }
        // SAFETY: `lapic_base` originates dynamically from ACPI MADT.
        unsafe {
            let cur = mmio_read32(lapic_base, LAPIC_SVR_OFFSET);
            mmio_write32(lapic_base, LAPIC_SVR_OFFSET, cur | LAPIC_SVR_ENABLE | LAPIC_SPURIOUS_VEC);
        }
    }

    fn init_timer(&self, hpet_base: u64) {
        if hpet_base == 0 {
            return;
        }
        // General Configuration Register (offset 0x10): enable main counter.
        // SAFETY: `hpet_base` originates dynamically from ACPI HPET table.
        unsafe {
            let cfg = mmio_read32(hpet_base, 0x10);
            mmio_write32(hpet_base, 0x10, cfg | 1);
        }
    }

    fn read_timestamp(&self) -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            let lo: u32;
            let hi: u32;
            // SAFETY: RDTSC is non-privileged when CR4.TSD is clear.
            unsafe {
                core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
            }
            ((hi as u64) << 32) | (lo as u64)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            0
        }
    }

    fn encode_pte(&self, phys_addr: u64, flags: u64) -> u64 {
        let mut pte = phys_addr & 0x000F_FFFF_FFFF_F000;
        if flags & PteFlags::PRESENT != 0 {
            pte |= PTE_PRESENT;
        }
        if flags & PteFlags::WRITABLE != 0 {
            pte |= PTE_WRITABLE;
        }
        if flags & PteFlags::USER != 0 {
            pte |= PTE_USER;
        }
        if flags & PteFlags::MMIO_DEVICE != 0 {
            pte |= PTE_WRITE_THROUGH | PTE_CACHE_DISABLE;
        }
        if flags & PteFlags::EXECUTE == 0 {
            pte |= PTE_NO_EXEC;
        }
        pte
    }

    fn invalidate_tlb_page(&self, virt_addr: u64) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Ring-0 INVLPG flushes the single translation entry.
        unsafe {
            core::arch::asm!("invlpg [{}]", in(reg) virt_addr, options(nostack, preserves_flags));
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = virt_addr;
        }
    }

    fn acknowledge_irq(&self, lapic_base: u64, _vector: u32) {
        if lapic_base == 0 {
            return;
        }
        // SAFETY: `lapic_base` is dynamically parsed from ACPI MADT.
        unsafe { mmio_write32(lapic_base, LAPIC_EOI_OFFSET, 0) };
    }

    fn wait_for_interrupt(&self) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Halts CPU core until next external interrupt.
        unsafe {
            core::arch::asm!("hlt", options(nomem, nostack));
        }
        #[cfg(not(target_arch = "x86_64"))]
        core::hint::spin_loop();
    }
}
