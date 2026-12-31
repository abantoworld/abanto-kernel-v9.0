//! ARM64 Multi-Architecture Backend (zero hardcoded GIC/UART/Timer MMIO bases).
//! GICv3 distributor and timer bases are parsed dynamically from the DTB.

use super::{mmio_write32, ArchBackend, PteFlags};

pub struct AArch64Backend;

const GICD_CTLR_OFFSET: usize = 0x0000;
const GICC_EOIR_OFFSET: usize = 0x0010;

const DESC_VALID_PAGE: u64 = 0b11;
const DESC_AP_RW_EL1: u64 = 0b00 << 6;
const DESC_AP_RW_ALL: u64 = 0b01 << 6;
const DESC_AP_RO_ALL: u64 = 0b11 << 6;
const DESC_AF: u64 = 1 << 10;
const DESC_ATTR_DEVICE: u64 = 1 << 2;
const DESC_ATTR_NORMAL: u64 = 0 << 2;
const DESC_UXN: u64 = 1 << 54;
const DESC_PXN: u64 = 1 << 53;

impl ArchBackend for AArch64Backend {
    fn init_interrupt_controller(&self, gicd_base: u64) {
        if gicd_base == 0 {
            return;
        }
        // Enable Group 0 + Group 1 affinity routing on GICv3 distributor.
        // SAFETY: `gicd_base` originates dynamically from the firmware DTB.
        unsafe {
            mmio_write32(gicd_base, GICD_CTLR_OFFSET, 0x0000_0037);
        }
    }

    fn init_timer(&self, _timer_base: u64) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Enables virtual counter timer via CNTV_CTL_EL0.
        unsafe {
            let ctl: u64 = 1;
            core::arch::asm!("msr cntv_ctl_el0, {}", in(reg) ctl, options(nostack));
        }
    }

    fn read_timestamp(&self) -> u64 {
        #[cfg(target_arch = "aarch64")]
        {
            let cnt: u64;
            // SAFETY: CNTVCT_EL0 reads monotonic system counter.
            unsafe {
                core::arch::asm!("mrs {}, cntvct_el0", out(reg) cnt, options(nomem, nostack));
            }
            cnt
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            0
        }
    }

    fn encode_pte(&self, phys_addr: u64, flags: u64) -> u64 {
        if flags & PteFlags::PRESENT == 0 {
            return 0;
        }
        let mut pte = (phys_addr & 0x0000_FFFF_FFFF_F000) | DESC_VALID_PAGE | DESC_AF;
        let user = flags & PteFlags::USER != 0;
        let writable = flags & PteFlags::WRITABLE != 0;
        pte |= match (user, writable) {
            (true, true) => DESC_AP_RW_ALL,
            (true, false) => DESC_AP_RO_ALL,
            (false, _) => DESC_AP_RW_EL1,
        };
        if flags & PteFlags::MMIO_DEVICE != 0 {
            pte |= DESC_ATTR_DEVICE;
        } else {
            pte |= DESC_ATTR_NORMAL;
        }
        if flags & PteFlags::EXECUTE == 0 {
            pte |= DESC_UXN | DESC_PXN;
        }
        pte
    }

    fn invalidate_tlb_page(&self, virt_addr: u64) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Flushes single VA entry from EL1 TLB.
        unsafe {
            core::arch::asm!(
                "tlbi vale1is, {}",
                "dsb ish",
                "isb",
                in(reg) virt_addr >> 12,
                options(nostack),
            );
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = virt_addr;
        }
    }

    fn acknowledge_irq(&self, gicc_base: u64, vector: u32) {
        if gicc_base == 0 {
            return;
        }
        // SAFETY: `gicc_base` originates dynamically from the firmware DTB.
        unsafe { mmio_write32(gicc_base, GICC_EOIR_OFFSET, vector) };
    }

    fn wait_for_interrupt(&self) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Suspends PE in low-power state until IRQ/event.
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
        #[cfg(not(target_arch = "aarch64"))]
        core::hint::spin_loop();
    }
}
