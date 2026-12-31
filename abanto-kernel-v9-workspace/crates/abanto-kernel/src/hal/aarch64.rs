//! ARM64 Multi-Architecture Backend (zero hardcoded GIC/UART/Timer MMIO bases).
//! GICv3 distributor and timer bases are parsed dynamically from the DTB.

use super::{mmio_write32, ArchBackend, PteFlags};
use abanto_abi::{BootHandoff, SavedHardwareProfile};
use core::cell::UnsafeCell;

pub struct AArch64Backend;

const GICD_CTLR_OFFSET: usize = 0x0000;
const GICC_EOIR_OFFSET: usize = 0x0010;

const DESC_VALID_PAGE: u64 = 0b11;
const DESC_VALID_BLOCK: u64 = 0b01;
const DESC_AP_RW_EL1: u64 = 0b00 << 6;
const DESC_AP_RW_ALL: u64 = 0b01 << 6;
const DESC_AP_RO_ALL: u64 = 0b11 << 6;
const DESC_AF: u64 = 1 << 10;
const DESC_SH_INNER: u64 = 0b11 << 8;
const DESC_ATTR_DEVICE: u64 = 1 << 2;
const DESC_ATTR_NORMAL: u64 = 0 << 2;
const DESC_UXN: u64 = 1 << 54;
const DESC_PXN: u64 = 1 << 53;

#[repr(C, align(4096))]
struct Aarch64Table {
    entries: [u64; 512],
}

struct SyncTable(UnsafeCell<Aarch64Table>);
unsafe impl Sync for SyncTable {}

static L1_TABLE: SyncTable = SyncTable(UnsafeCell::new(Aarch64Table { entries: [0; 512] }));

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".balign 2048",
    ".global abanto_aarch64_vbar",
    "abanto_aarch64_vbar:",
    ".rept 16",
    "eret",
    ".balign 128",
    ".endr",
);

#[cfg(target_arch = "aarch64")]
extern "C" {
    static abanto_aarch64_vbar: u8;
}

/// Configures VBAR_EL1/EL2 trap vectors and EL1 identity TTBR0_EL1 translation table.
pub fn init_mmu_and_traps(handoff: &BootHandoff, _profile: &SavedHardwareProfile) -> u32 {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let cur_el: u64;
        core::arch::asm!("mrs {}, CurrentEL", out(reg) cur_el, options(nomem, nostack));
        let el = (cur_el >> 2) & 0x3;
        let vbar = (&abanto_aarch64_vbar as *const u8) as u64;
        if el == 2 {
            core::arch::asm!("msr vbar_el2, {}", "isb", in(reg) vbar, options(nostack));
            return 256;
        }
        if el == 1 {
            core::arch::asm!("msr vbar_el1, {}", "isb", in(reg) vbar, options(nostack));
            let l1 = &mut *L1_TABLE.0.get();
            let mut gb = 0usize;
            while gb < 64 {
                let phys = (gb as u64) << 30;
                let mut attr = DESC_VALID_BLOCK | DESC_AF | DESC_SH_INNER;
                if phys == 0 || phys >= 0x4000_0000 {
                    attr |= DESC_ATTR_NORMAL;
                }
                if handoff.fb.phys_addr >= phys && handoff.fb.phys_addr < phys.saturating_add(1u64 << 30) {
                    attr = DESC_VALID_BLOCK | DESC_AF | DESC_ATTR_DEVICE | DESC_UXN | DESC_PXN;
                }
                l1.entries[gb] = phys | attr;
                gb += 1;
            }
            let l1_phys = (l1 as *const Aarch64Table as u64).wrapping_sub(handoff.hhdm_offset);
            let mair: u64 = 0x00FF;
            let tcr: u64 = (16u64 << 0) | (0b01 << 8) | (0b01 << 10) | (0b11 << 12) | (0b101u64 << 32);
            if handoff.hhdm_offset == 0 {
                core::arch::asm!(
                    "msr mair_el1, {mair}",
                    "msr tcr_el1, {tcr}",
                    "msr ttbr0_el1, {ttbr}",
                    "dsb ish",
                    "tlbi vmalle1",
                    "isb",
                    mair = in(reg) mair,
                    tcr = in(reg) tcr,
                    ttbr = in(reg) l1_phys,
                    options(nostack),
                );
            }
            return 64 * 512;
        }
        return 0;
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = handoff;
        0
    }
}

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
