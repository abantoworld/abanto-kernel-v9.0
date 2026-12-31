//! x86_64 Multi-Architecture Backend (zero hardcoded APIC/IOAPIC/port addresses).
//! All controller bases are discovered dynamically from ACPI MADT / HPET tables.
//! Supports xAPIC MMIO and x2APIC MSR (IA32_APIC_BASE bit 10) safely plus static CR3 + IDT.

use super::{mmio_read32, mmio_write32, ArchBackend, PteFlags};
use abanto_abi::{
    BootHandoff, SavedHardwareProfile, MAX_HARDWARE_NODES, MAX_MMIO_BARS, MAX_PCIE_SEGMENTS,
    MAX_UNIVERSAL_DEVICES,
};
use core::cell::UnsafeCell;

pub struct X86_64Backend;

const LAPIC_SVR_OFFSET: usize = 0x00F0;
const LAPIC_EOI_OFFSET: usize = 0x00B0;
const LAPIC_SVR_ENABLE: u32 = 1 << 8;
const LAPIC_SPURIOUS_VEC: u32 = 0xFF;

const IA32_APIC_BASE_MSR: u32 = 0x0000_001B;
const X2APIC_ENABLE_BIT: u64 = 1 << 10;
const IA32_X2APIC_EOI_MSR: u32 = 0x0000_080B;
const IA32_X2APIC_SVR_MSR: u32 = 0x0000_080F;

const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_USER: u64 = 1 << 2;
const PTE_WRITE_THROUGH: u64 = 1 << 3;
const PTE_CACHE_DISABLE: u64 = 1 << 4;
const PTE_PS_2M: u64 = 1 << 7;
const PTE_NO_EXEC: u64 = 1 << 63;

#[repr(C, align(4096))]
struct PageTablePage {
    entries: [u64; 512],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_lo: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_hi: u32,
    zero: u32,
}

impl IdtEntry {
    const fn empty() -> Self {
        Self {
            offset_lo: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_hi: 0,
            zero: 0,
        }
    }
}

#[repr(C, packed)]
struct Idtr {
    limit: u16,
    base: u64,
}

struct SyncPage<T>(UnsafeCell<T>);
unsafe impl<T> Sync for SyncPage<T> {}

const EMPTY_PT: PageTablePage = PageTablePage { entries: [0; 512] };
static PML4: SyncPage<PageTablePage> = SyncPage(UnsafeCell::new(EMPTY_PT));
static PDPT: SyncPage<PageTablePage> = SyncPage(UnsafeCell::new(EMPTY_PT));
static PD_LOW: SyncPage<[PageTablePage; 4]> = SyncPage(UnsafeCell::new([EMPTY_PT; 4]));
static PD_HIGH: SyncPage<[PageTablePage; 8]> = SyncPage(UnsafeCell::new([EMPTY_PT; 8]));
static PD_HIGH_GB: SyncPage<[u16; 8]> = SyncPage(UnsafeCell::new([0xFFFF; 8]));
static IDT: SyncPage<[IdtEntry; 256]> = SyncPage(UnsafeCell::new([IdtEntry::empty(); 256]));

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".global abanto_x86_isr_noerr",
    "abanto_x86_isr_noerr:",
    "iretq",
    ".global abanto_x86_isr_err",
    "abanto_x86_isr_err:",
    "add rsp, 8",
    "iretq",
);

#[cfg(target_arch = "x86_64")]
extern "C" {
    fn abanto_x86_isr_noerr();
    fn abanto_x86_isr_err();
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: Caller ensures valid Ring-0 MSR read.
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack, preserves_flags),
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn wrmsr(msr: u32, val: u64) {
    let lo = (val & 0xFFFF_FFFF) as u32;
    let hi = (val >> 32) as u32;
    // SAFETY: Caller ensures valid Ring-0 MSR write.
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") lo,
            in("edx") hi,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[inline]
fn is_2m_uncacheable(addr: u64, handoff: &BootHandoff, profile: &SavedHardwareProfile) -> bool {
    let p_end = addr.saturating_add(0x20_0000);
    let check_range = |base: u64, size: u64| -> bool {
        if base == 0 {
            return false;
        }
        let end = base.saturating_add(size.max(0x1000));
        addr < end && base < p_end
    };
    if check_range(handoff.fb.phys_addr, handoff.fb.size_bytes)
        || check_range(profile.intc_base, 0x1000)
        || check_range(profile.timer_base, 0x1000)
        || check_range(profile.ecam_base, 0x10_0000)
    {
        return true;
    }
    let mut s = 0usize;
    while s < profile.segment_count as usize && s < MAX_PCIE_SEGMENTS {
        let seg = profile.segments[s];
        if seg.active != 0 {
            let sz = (seg.end_bus.saturating_sub(seg.start_bus) as u64 + 1) << 20;
            if check_range(seg.ecam_base, sz) {
                return true;
            }
        }
        s += 1;
    }
    let mut r = 0usize;
    while r < handoff.region_count && r < handoff.regions.len() {
        let reg = handoff.regions[r];
        if reg.kind == 2 && check_range(reg.base, reg.length) {
            return true;
        }
        r += 1;
    }
    let ncnt = (profile.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut n = 0usize;
    while n < ncnt {
        let mut b = 0usize;
        while b < (profile.nodes[n].bar_count as usize).min(MAX_MMIO_BARS) {
            let bar = profile.nodes[n].bars[b];
            if bar.active != 0 && check_range(bar.phys_addr, bar.size) {
                return true;
            }
            b += 1;
        }
        n += 1;
    }
    let dcnt = (handoff.device_count as usize).min(MAX_UNIVERSAL_DEVICES);
    let mut d = 0usize;
    while d < dcnt {
        let udev = &handoff.devices[d];
        let mut b = 0usize;
        while b < (udev.bar_count as usize).min(MAX_MMIO_BARS) {
            let bar = udev.bars[b];
            if bar.active != 0 && bar.is_io == 0 && check_range(bar.phys_addr, bar.size) {
                return true;
            }
            b += 1;
        }
        d += 1;
    }
    false
}

fn ensure_pd_for_gb(
    gb_slot: usize,
    pdpt: &mut PageTablePage,
    pd_low: &mut [PageTablePage; 4],
    pd_high: &mut [PageTablePage; 8],
    pd_high_gb: &mut [u16; 8],
) -> Option<&'static mut PageTablePage> {
    if gb_slot < 4 {
        let ptr = (&mut pd_low[gb_slot]) as *mut PageTablePage;
        pdpt.entries[gb_slot] = (ptr as u64) | PTE_PRESENT | PTE_WRITABLE;
        // SAFETY: Points to static 4KB-aligned `PD_LOW` slot.
        return Some(unsafe { &mut *ptr });
    }
    let mut h = 0usize;
    while h < 8 {
        if pd_high_gb[h] == gb_slot as u16 {
            let ptr = (&mut pd_high[h]) as *mut PageTablePage;
            return Some(unsafe { &mut *ptr });
        }
        if pd_high_gb[h] == 0xFFFF {
            pd_high_gb[h] = gb_slot as u16;
            let ptr = (&mut pd_high[h]) as *mut PageTablePage;
            pdpt.entries[gb_slot] = (ptr as u64) | PTE_PRESENT | PTE_WRITABLE;
            // SAFETY: Points to static 4KB-aligned `PD_HIGH` slot.
            return Some(unsafe { &mut *ptr });
        }
        h += 1;
    }
    None
}

fn map_2m_range(
    base: u64,
    size: u64,
    flags: u64,
    pdpt: &mut PageTablePage,
    pd_low: &mut [PageTablePage; 4],
    pd_high: &mut [PageTablePage; 8],
    pd_high_gb: &mut [u16; 8],
) -> u32 {
    if size == 0 {
        return 0;
    }
    let start = base & !0x1F_FFFF;
    let end = base.saturating_add(size.max(0x1000)).saturating_add(0x1F_FFFF) & !0x1F_FFFF;
    let mut cur = start;
    let mut pages = 0u32;
    while cur < end && cur < (512u64 << 30) {
        let gb_slot = (cur >> 30) as usize;
        let pd_idx = ((cur >> 21) & 0x1FF) as usize;
        if let Some(pd) = ensure_pd_for_gb(gb_slot, pdpt, pd_low, pd_high, pd_high_gb) {
            pd.entries[pd_idx] = cur | PTE_PRESENT | PTE_WRITABLE | PTE_PS_2M | flags;
            pages = pages.saturating_add(512);
        }
        cur = cur.saturating_add(0x20_0000);
    }
    pages
}

/// Initializes static 4-level CR3 identity page tables (RAM + UC MMIO) and a 256-entry IDT.
pub fn init_mmu_and_traps(handoff: &BootHandoff, profile: &SavedHardwareProfile) -> u32 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        // 1. Install static 256-entry IDT with active CS selector and iretq stubs.
        let cs: u16;
        core::arch::asm!("mov {0:x}, cs", out(reg) cs, options(nomem, nostack));
        let idt = &mut *IDT.0.get();
        let noerr_addr = abanto_x86_isr_noerr as usize as u64;
        let err_addr = abanto_x86_isr_err as usize as u64;
        let mut vec = 0usize;
        while vec < 256 {
            let has_err = matches!(vec, 8 | 10 | 11 | 12 | 13 | 14 | 17 | 21 | 29 | 30);
            let handler = if has_err { err_addr } else { noerr_addr };
            idt[vec] = IdtEntry {
                offset_lo: (handler & 0xFFFF) as u16,
                selector: cs,
                ist: 0,
                type_attr: 0x8E,
                offset_mid: ((handler >> 16) & 0xFFFF) as u16,
                offset_hi: (handler >> 32) as u32,
                zero: 0,
            };
            vec += 1;
        }
        let idtr = Idtr {
            limit: (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16,
            base: idt.as_ptr() as u64,
        };
        core::arch::asm!("lidt [{}]", in(reg) &idtr, options(nostack));

        // 2. Build static 4-level identity map for 0..4 GiB + high MMIO/RAM regions.
        let pml4 = &mut *PML4.0.get();
        let pdpt = &mut *PDPT.0.get();
        let pd_low = &mut *PD_LOW.0.get();
        let pd_high = &mut *PD_HIGH.0.get();
        let pd_high_gb = &mut *PD_HIGH_GB.0.get();
        *pml4 = EMPTY_PT;
        *pdpt = EMPTY_PT;
        *pd_high_gb = [0xFFFF; 8];

        if handoff.hhdm_offset != 0 {
            let cur_cr3: u64;
            core::arch::asm!("mov {}, cr3", out(reg) cur_cr3, options(nomem, nostack));
            let cur_pml4_virt = ((cur_cr3 & !0xFFF).wrapping_add(handoff.hhdm_offset)) as *const u64;
            let mut k = 256usize;
            while k < 512 {
                pml4.entries[k] = *cur_pml4_virt.add(k);
                k += 1;
            }
        }

        let pdpt_phys = (pdpt as *const PageTablePage as u64).wrapping_sub(handoff.hhdm_offset);
        pml4.entries[0] = pdpt_phys | PTE_PRESENT | PTE_WRITABLE;

        let mut mapped_pages = 0u32;
        let mut gb = 0usize;
        while gb < 4 {
            let pd_phys = (&pd_low[gb] as *const PageTablePage as u64).wrapping_sub(handoff.hhdm_offset);
            pdpt.entries[gb] = pd_phys | PTE_PRESENT | PTE_WRITABLE;
            let mut j = 0usize;
            while j < 512 {
                let paddr = ((gb as u64) << 30) | ((j as u64) << 21);
                let uc = is_2m_uncacheable(paddr, handoff, profile);
                let flags = if uc {
                    PTE_PRESENT | PTE_WRITABLE | PTE_PS_2M | PTE_WRITE_THROUGH | PTE_CACHE_DISABLE | PTE_NO_EXEC
                } else {
                    PTE_PRESENT | PTE_WRITABLE | PTE_PS_2M
                };
                pd_low[gb].entries[j] = paddr | flags;
                mapped_pages = mapped_pages.saturating_add(512);
                j += 1;
            }
            gb += 1;
        }

        // Map any >4 GiB RAM/MMIO regions discovered in firmware tables.
        let mut r = 0usize;
        while r < handoff.region_count && r < handoff.regions.len() {
            let reg = handoff.regions[r];
            if reg.base.saturating_add(reg.length) > (4u64 << 30) {
                let f = if reg.kind == 2 { PTE_WRITE_THROUGH | PTE_CACHE_DISABLE | PTE_NO_EXEC } else { 0 };
                mapped_pages = mapped_pages.saturating_add(map_2m_range(
                    reg.base,
                    reg.length,
                    f,
                    pdpt,
                    pd_low,
                    pd_high,
                    pd_high_gb,
                ));
            }
            r += 1;
        }
        let uc_mmio = PTE_WRITE_THROUGH | PTE_CACHE_DISABLE | PTE_NO_EXEC;
        if handoff.fb.phys_addr >= (4u64 << 30) {
            mapped_pages = mapped_pages.saturating_add(map_2m_range(
                handoff.fb.phys_addr,
                handoff.fb.size_bytes.max(0x20_0000),
                uc_mmio,
                pdpt,
                pd_low,
                pd_high,
                pd_high_gb,
            ));
        }
        if profile.ecam_base >= (4u64 << 30) {
            mapped_pages = mapped_pages.saturating_add(map_2m_range(
                profile.ecam_base,
                0x100_0000,
                uc_mmio,
                pdpt,
                pd_low,
                pd_high,
                pd_high_gb,
            ));
        }
        let mut s = 0usize;
        while s < profile.segment_count as usize && s < MAX_PCIE_SEGMENTS {
            let seg = profile.segments[s];
            if seg.active != 0 && seg.ecam_base >= (4u64 << 30) {
                let sz = (seg.end_bus.saturating_sub(seg.start_bus) as u64 + 1) << 20;
                mapped_pages = mapped_pages.saturating_add(map_2m_range(
                    seg.ecam_base,
                    sz,
                    uc_mmio,
                    pdpt,
                    pd_low,
                    pd_high,
                    pd_high_gb,
                ));
            }
            s += 1;
        }
        let ncnt = (profile.node_count as usize).min(MAX_HARDWARE_NODES);
        let mut n = 0usize;
        while n < ncnt {
            let mut b = 0usize;
            while b < (profile.nodes[n].bar_count as usize).min(MAX_MMIO_BARS) {
                let bar = profile.nodes[n].bars[b];
                if bar.active != 0 && bar.phys_addr >= (4u64 << 30) {
                    mapped_pages = mapped_pages.saturating_add(map_2m_range(
                        bar.phys_addr,
                        bar.size,
                        uc_mmio,
                        pdpt,
                        pd_low,
                        pd_high,
                        pd_high_gb,
                    ));
                }
                b += 1;
            }
            n += 1;
        }
        let dcnt = (handoff.device_count as usize).min(MAX_UNIVERSAL_DEVICES);
        let mut d = 0usize;
        while d < dcnt {
            let udev = &handoff.devices[d];
            let mut b = 0usize;
            while b < (udev.bar_count as usize).min(MAX_MMIO_BARS) {
                let bar = udev.bars[b];
                if bar.active != 0 && bar.is_io == 0 && bar.phys_addr >= (4u64 << 30) {
                    mapped_pages = mapped_pages.saturating_add(map_2m_range(
                        bar.phys_addr,
                        bar.size,
                        uc_mmio,
                        pdpt,
                        pd_low,
                        pd_high,
                        pd_high_gb,
                    ));
                }
                b += 1;
            }
            d += 1;
        }

        if handoff.hhdm_offset == 0 {
            let pml4_phys = pml4 as *const PageTablePage as u64;
            core::arch::asm!("mov cr3, {}", in(reg) pml4_phys, options(nostack));
        }
        return mapped_pages;
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (handoff, profile);
        0
    }
}

impl ArchBackend for X86_64Backend {
    fn init_interrupt_controller(&self, lapic_base: u64) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Checks `IA32_APIC_BASE` MSR (0x1B) bit 10 before touching MMIO or x2APIC MSRs.
        unsafe {
            let apic_base_msr = rdmsr(IA32_APIC_BASE_MSR);
            if (apic_base_msr & X2APIC_ENABLE_BIT) != 0 {
                let cur = rdmsr(IA32_X2APIC_SVR_MSR) as u32;
                wrmsr(IA32_X2APIC_SVR_MSR, (cur | LAPIC_SVR_ENABLE | LAPIC_SPURIOUS_VEC) as u64);
                return;
            }
            if lapic_base == 0 {
                return;
            }
            let cur = mmio_read32(lapic_base, LAPIC_SVR_OFFSET);
            mmio_write32(lapic_base, LAPIC_SVR_OFFSET, cur | LAPIC_SVR_ENABLE | LAPIC_SPURIOUS_VEC);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = lapic_base;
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
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Uses x2APIC MSR EOI when bit 10 of IA32_APIC_BASE is active.
        unsafe {
            if (rdmsr(IA32_APIC_BASE_MSR) & X2APIC_ENABLE_BIT) != 0 {
                wrmsr(IA32_X2APIC_EOI_MSR, 0);
                return;
            }
            if lapic_base == 0 {
                return;
            }
            mmio_write32(lapic_base, LAPIC_EOI_OFFSET, 0);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = lapic_base;
        }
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
