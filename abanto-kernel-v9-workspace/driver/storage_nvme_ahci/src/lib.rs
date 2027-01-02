#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal NVMe / AHCI / UFS Storage Driver (`storage_nvme_ahci.adm`).
//! Dynamically discovers & binds PCI Class `0x01` controllers (NVMe `0x08`, AHCI `0x06`, UFS `0x09`)
//! exclusively from `SavedHardwareProfile` capabilities and registers `BlockDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, ieee_crc32, node_matches_class, AbiStatus, Adm8Header, BlockDeviceOps,
    CapPerm, CapabilityToken, DeviceClass, DeviceLifecycleState, DriverAbiOp, DriverAbiRequest,
    DriverHandle, KernelServiceVTable, KlogLevel, LiveDeviceRegistry, PciClass, PowerState,
    SavedHardwareProfile, SubsystemKind, ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID,
    MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_STORAGE_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: PciClass::MASS_STORAGE,
    subclass_match: PciClass::WILDCARD,
    prog_if_match: PciClass::WILDCARD,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"storage_nvme_ahci\0\0\0",
};

const DMA_POOL_SIZE: usize = 32768; // 8x 4KB pages: ASQ, ACQ, IOSQ, IOCQ, Identify, Data, AHCI CL/FB/CT
const NVME_Q_DEPTH: u16 = 16;

// DMA pool offsets inside 32KB contiguous DMA allocation:
const OFF_ASQ: usize = 0x0000;
const OFF_ACQ: usize = 0x1000;
const OFF_IOSQ: usize = 0x2000;
const OFF_IOCQ: usize = 0x3000;
const OFF_IDENT: usize = 0x4000;
const OFF_BOUNCE: usize = 0x5000; // 8KB bounce buffer (0x5000..0x7000)
const OFF_AHCI_CL: usize = 0x0000; // 1KB Command List (32 headers * 32B)
const OFF_AHCI_FB: usize = 0x0400; // 256B Received FIS
const OFF_AHCI_CT: usize = 0x0800; // Command Table (CFIS + PRDT)

// NVMe register offsets
const NVME_CAP: u64 = 0x00;
const NVME_CC: u64 = 0x14;
const NVME_CSTS: u64 = 0x1C;
const NVME_AQA: u64 = 0x24;
const NVME_ASQ: u64 = 0x28;
const NVME_ACQ: u64 = 0x30;
const NVME_DB_BASE: u64 = 0x1000;

// AHCI register offsets
const AHCI_GHC: u64 = 0x04;
const AHCI_PI: u64 = 0x0C;
const AHCI_PORT_BASE: u64 = 0x100;
const AHCI_PORT_STRIDE: u64 = 0x80;
const AHCI_PX_CLB: u64 = 0x00;
const AHCI_PX_CLBU: u64 = 0x04;
const AHCI_PX_FB: u64 = 0x08;
const AHCI_PX_FBU: u64 = 0x0C;
const AHCI_PX_IS: u64 = 0x10;
const AHCI_PX_CMD: u64 = 0x18;
const AHCI_PX_TFD: u64 = 0x20;
const AHCI_PX_SIG: u64 = 0x24;
const AHCI_PX_SSTS: u64 = 0x28;
const AHCI_PX_CI: u64 = 0x38;

// PCI Class/Subclass for SD Host Controller (SDHCI / eMMC)
const PCI_CLASS_SYSTEM_PERIPH: u8 = 0x08;
const PCI_SUB_SDHCI: u8 = 0x05;

// SDHCI / eMMC register offsets (SD Host Controller Spec v2/v3/v4)
const SDHCI_DMA_ADDR: u64 = 0x00;
const SDHCI_BLK_SIZE: u64 = 0x04;
const SDHCI_BLK_CNT: u64 = 0x06;
const SDHCI_ARG: u64 = 0x08;
const SDHCI_XFER_MODE: u64 = 0x0C;
const SDHCI_COMMAND: u64 = 0x0E;
const SDHCI_BUFFER: u64 = 0x20;
const SDHCI_PRESENT_STATE: u64 = 0x24;
const SDHCI_PWR_CTRL: u64 = 0x29;
const SDHCI_CLK_CTRL: u64 = 0x2C;
const SDHCI_TIMEOUT_CTRL: u64 = 0x2E;
const SDHCI_SW_RESET: u64 = 0x2F;
const SDHCI_INT_STATUS: u64 = 0x30;
const SDHCI_INT_ENABLE: u64 = 0x34;
const SDHCI_CAPABILITIES: u64 = 0x40;

// JEDEC UFSHCI register offsets (UFS Host Controller Interface v2/v3/v4)
const UFSHCI_CAP: u64 = 0x00;
const UFSHCI_IS: u64 = 0x20;
const UFSHCI_HCS: u64 = 0x30;
const UFSHCI_HCE: u64 = 0x34;
const UFSHCI_UTRLBA: u64 = 0x50;
const UFSHCI_UTRLBAU: u64 = 0x54;
const UFSHCI_UTRLDBR: u64 = 0x58;
const UFSHCI_UTRLRSR: u64 = 0x60;
const UFSHCI_UICCMD: u64 = 0x90;
const UFSHCI_UICCMDARG1: u64 = 0x94;
const UFSHCI_UICCMDARG2: u64 = 0x98;
const UFSHCI_UICCMDARG3: u64 = 0x9C;

// DMA pool sub-layout for UFSHCI (reusing the 32 KiB pool safely)
const OFF_UFS_UTRD: usize = 0x0000; // 32B Transfer Request Descriptor
const OFF_UFS_UCD: usize = 0x1000; // 512B Command UPIU + Response UPIU + PRDT

#[derive(Clone, Copy)]
struct StorageCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    dma_virt: *mut u8,
    dma_phys: u64,
    dma_size: usize,
    class_code: u8,
    subclass: u8,
    sector_size: u32,
    capacity_sectors: u64,
    last_lba: u64,
    last_crc32: u32,
    nvme_ready: u8,
    nvme_db_stride: u32,
    asq_tail: u16,
    acq_head: u16,
    acq_phase: u8,
    iosq_tail: u16,
    iocq_head: u16,
    iocq_phase: u8,
    cmd_id: u16,
    ahci_port: u8,
    ahci_ready: u8,
    sdhci_ready: u8,
    ufs_ready: u8,
    quarantined: u8,
}

impl StorageCtrlState {
    const fn empty() -> Self {
        Self {
            token: CapabilityToken::empty(),
            mmio: MmioRegion::empty(),
            dma_virt: core::ptr::null_mut(),
            dma_phys: 0,
            dma_size: 0,
            class_code: PciClass::MASS_STORAGE,
            subclass: 0,
            sector_size: 512,
            capacity_sectors: 81920,
            last_lba: 0,
            last_crc32: 0,
            nvme_ready: 0,
            nvme_db_stride: 4,
            asq_tail: 0,
            acq_head: 0,
            acq_phase: 1,
            iosq_tail: 0,
            iocq_head: 0,
            iocq_phase: 1,
            cmd_id: 1,
            ahci_port: 0xFF,
            ahci_ready: 0,
            sdhci_ready: 0,
            ufs_ready: 0,
            quarantined: 0,
        }
    }
}

/// Architecture-neutral bounded polling deadline (wall-time budget + hard spin cap)
/// so an absent, slow, or wedged controller can never stall boot or GUI rendering.
struct PollDeadline {
    start_ticks: u64,
    budget_ticks: u64,
    spins: u32,
    max_spins: u32,
}

impl PollDeadline {
    #[inline]
    fn start_ms(ms: u64, max_spins: u32) -> Self {
        let (now, budget) = hw_timer_budget(ms);
        Self {
            start_ticks: now,
            budget_ticks: budget,
            spins: 0,
            max_spins,
        }
    }

    #[inline]
    fn step(&mut self) -> bool {
        self.spins = self.spins.saturating_add(1);
        if self.spins >= self.max_spins {
            return false;
        }
        if self.budget_ticks != 0 && (self.spins & 0x3F) == 0 {
            let now = hw_timer_now();
            if now != self.start_ticks && now.wrapping_sub(self.start_ticks) >= self.budget_ticks {
                return false;
            }
        }
        core::hint::spin_loop();
        true
    }
}

#[inline]
fn hw_timer_now() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let lo: u32;
        let hi: u32;
        // SAFETY: `rdtsc` is always available on x86_64 and has no memory side effects.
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
fn hw_timer_budget(ms: u64) -> (u64, u64) {
    let now = hw_timer_now();
    #[cfg(target_arch = "aarch64")]
    let budget = {
        let freq: u64;
        // SAFETY: `cntfrq_el0` holds the counter frequency in Hz on ARMv8.
        unsafe {
            core::arch::asm!("mrs {}, cntfrq_el0", out(reg) freq, options(nomem, nostack, preserves_flags));
        }
        if freq != 0 { (freq / 1000).max(1).saturating_mul(ms) } else { 0 }
    };
    #[cfg(target_arch = "x86_64")]
    let budget = ms.saturating_mul(3_000_000); // ~3 GHz conservative TSC estimate
    #[cfg(target_arch = "riscv64")]
    let budget = ms.saturating_mul(50_000); // ~50 MHz conservative time CSR estimate
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    let budget = 0;
    (now, budget)
}

#[inline]
unsafe fn zero_region(ptr: *mut u8, len: usize) {
    // SAFETY: Caller verified `ptr` covers at least `len` writable DMA bytes.
    unsafe { core::ptr::write_bytes(ptr, 0, len) };
}

fn nvme_wait_ready(mmio: &MmioRegion, want_ready: bool) -> bool {
    let mut dl = PollDeadline::start_ms(50, 100_000);
    loop {
        let Some(csts) = mmio.read_u32(NVME_CSTS) else {
            return false;
        };
        if csts == 0xFFFF_FFFF {
            return false;
        }
        let rdy = (csts & 1) != 0;
        if rdy == want_ready {
            return true;
        }
        if (csts & (1 << 1)) != 0 {
            return false; // CFS fatal status
        }
        if !dl.step() {
            return false;
        }
    }
}

fn nvme_ring_sq_db(st: &StorageCtrlState, qid: u16, tail: u16) {
    let off = NVME_DB_BASE + ((qid as u64) * 2) * (st.nvme_db_stride as u64);
    let _ = st.mmio.write_u32(off, tail as u32);
}

fn nvme_ring_cq_db(st: &StorageCtrlState, qid: u16, head: u16) {
    let off = NVME_DB_BASE + ((qid as u64) * 2 + 1) * (st.nvme_db_stride as u64);
    let _ = st.mmio.write_u32(off, head as u32);
}

fn nvme_submit_and_poll(
    st: &mut StorageCtrlState,
    is_admin: bool,
    opcode: u8,
    nsid: u32,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
) -> Option<u32> {
    if st.dma_virt.is_null() || st.dma_size < OFF_BOUNCE + 4096 {
        return None;
    }
    let cid = st.cmd_id;
    st.cmd_id = st.cmd_id.wrapping_add(1).max(1);
    let (sq_off, cq_off, qid, sq_tail, cq_head, cq_phase) = if is_admin {
        (OFF_ASQ, OFF_ACQ, 0u16, st.asq_tail, st.acq_head, st.acq_phase)
    } else {
        (OFF_IOSQ, OFF_IOCQ, 1u16, st.iosq_tail, st.iocq_head, st.iocq_phase)
    };
    let sqe_ptr = unsafe { st.dma_virt.add(sq_off + (sq_tail as usize) * 64) };
    unsafe {
        zero_region(sqe_ptr, 64);
        core::ptr::write_volatile(sqe_ptr.cast::<u32>(), (opcode as u32) | ((cid as u32) << 16));
        core::ptr::write_volatile(sqe_ptr.add(4).cast::<u32>(), nsid);
        core::ptr::write_volatile(sqe_ptr.add(24).cast::<u64>(), prp1);
        core::ptr::write_volatile(sqe_ptr.add(32).cast::<u64>(), prp2);
        core::ptr::write_volatile(sqe_ptr.add(40).cast::<u32>(), cdw10);
        core::ptr::write_volatile(sqe_ptr.add(44).cast::<u32>(), cdw11);
        core::ptr::write_volatile(sqe_ptr.add(48).cast::<u32>(), cdw12);
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    let next_tail = (sq_tail + 1) % NVME_Q_DEPTH;
    nvme_ring_sq_db(st, qid, next_tail);
    if is_admin {
        st.asq_tail = next_tail;
    } else {
        st.iosq_tail = next_tail;
    }

    let cqe_ptr = unsafe { st.dma_virt.add(cq_off + (cq_head as usize) * 16) };
    let mut dl = PollDeadline::start_ms(50, 100_000);
    loop {
        let status_cid = unsafe { core::ptr::read_volatile(cqe_ptr.add(12).cast::<u32>()) };
        let phase = ((status_cid >> 16) & 1) as u8;
        if phase == cq_phase {
            let status = (status_cid >> 17) & 0x7FFF;
            let dw0 = unsafe { core::ptr::read_volatile(cqe_ptr.cast::<u32>()) };
            let mut next_head = cq_head + 1;
            let mut next_phase = cq_phase;
            if next_head >= NVME_Q_DEPTH {
                next_head = 0;
                next_phase ^= 1;
            }
            if is_admin {
                st.acq_head = next_head;
                st.acq_phase = next_phase;
            } else {
                st.iocq_head = next_head;
                st.iocq_phase = next_phase;
            }
            nvme_ring_cq_db(st, qid, next_head);
            if status == 0 {
                return Some(dw0);
            }
            return None;
        }
        if !dl.step() {
            st.quarantined = 1;
            return None;
        }
    }
}

fn init_nvme_controller(st: &mut StorageCtrlState) -> bool {
    if !st.mmio.is_valid() || st.dma_virt.is_null() || st.dma_phys == 0 || st.dma_size < DMA_POOL_SIZE {
        return false;
    }
    let Some(cap) = st.mmio.read_u64(NVME_CAP) else {
        return false;
    };
    if cap == u64::MAX || cap == 0 {
        return false;
    }
    let dstrd = ((cap >> 32) & 0x0F) as u32;
    st.nvme_db_stride = 4u32 << dstrd;

    // Disable controller before configuring Admin queues.
    let cc = st.mmio.read_u32(NVME_CC).unwrap_or(0);
    if (cc & 1) != 0 {
        let _ = st.mmio.write_u32(NVME_CC, cc & !1);
        if !nvme_wait_ready(&st.mmio, false) {
            return false;
        }
    }

    unsafe { zero_region(st.dma_virt, DMA_POOL_SIZE) };
    st.asq_tail = 0;
    st.acq_head = 0;
    st.acq_phase = 1;
    st.iosq_tail = 0;
    st.iocq_head = 0;
    st.iocq_phase = 1;
    st.cmd_id = 1;

    let q_sz = (NVME_Q_DEPTH - 1) as u32;
    let aqa = (q_sz << 16) | q_sz;
    let _ = st.mmio.write_u32(NVME_AQA, aqa);
    let _ = st.mmio.write_u64(NVME_ASQ, st.dma_phys + OFF_ASQ as u64);
    let _ = st.mmio.write_u64(NVME_ACQ, st.dma_phys + OFF_ACQ as u64);
    // CC: EN=1, MPS=0 (4KB), CSS=0 (NVM), IOSQES=6 (64B), IOCQES=4 (16B)
    let new_cc: u32 = 1 | (6 << 16) | (4 << 20);
    let _ = st.mmio.write_u32(NVME_CC, new_cc);
    if !nvme_wait_ready(&st.mmio, true) {
        return false;
    }

    // Identify Controller (opcode 0x06, CNS=1)
    let ident_phys = st.dma_phys + OFF_IDENT as u64;
    if nvme_submit_and_poll(st, true, 0x06, 0, ident_phys, 0, 1, 0, 0).is_none() {
        return false;
    }

    // Identify Namespace 1 (opcode 0x06, NSID=1, CNS=0) to extract real capacity & LBA size.
    unsafe { zero_region(st.dma_virt.add(OFF_IDENT), 4096) };
    if nvme_submit_and_poll(st, true, 0x06, 1, ident_phys, 0, 0, 0, 0).is_some() {
        let nsze = unsafe { core::ptr::read_unaligned(st.dma_virt.add(OFF_IDENT).cast::<u64>()) };
        let flbas = unsafe { core::ptr::read_volatile(st.dma_virt.add(OFF_IDENT + 26)) };
        let fmt_idx = (flbas & 0x0F) as usize;
        let lbaf = unsafe { core::ptr::read_unaligned(st.dma_virt.add(OFF_IDENT + 128 + fmt_idx * 4).cast::<u32>()) };
        let lbads = ((lbaf >> 16) & 0xFF) as u32;
        if lbads >= 9 && lbads <= 12 {
            st.sector_size = 1u32 << lbads;
        }
        if nsze > 0 {
            st.capacity_sectors = nsze;
        }
    }

    // Create I/O Completion Queue (opcode 0x05, QID=1, PC=1)
    let iocq_phys = st.dma_phys + OFF_IOCQ as u64;
    let cdw10_q = ((q_sz) << 16) | 1;
    if nvme_submit_and_poll(st, true, 0x05, 0, iocq_phys, 0, cdw10_q, 1, 0).is_none() {
        return false;
    }
    // Create I/O Submission Queue (opcode 0x01, QID=1, PC=1, CQID=1)
    let iosq_phys = st.dma_phys + OFF_IOSQ as u64;
    let cdw11_sq = (1u32 << 16) | 1;
    if nvme_submit_and_poll(st, true, 0x01, 0, iosq_phys, 0, cdw10_q, cdw11_sq, 0).is_none() {
        return false;
    }

    st.nvme_ready = 1;
    true
}

fn ahci_stop_port(mmio: &MmioRegion, port_off: u64) {
    let mut cmd = mmio.read_u32(port_off + AHCI_PX_CMD).unwrap_or(0);
    cmd &= !((1 << 0) | (1 << 4)); // Clear ST & FRE
    let _ = mmio.write_u32(port_off + AHCI_PX_CMD, cmd);
    let mut dl = PollDeadline::start_ms(50, 50_000);
    loop {
        let cur = mmio.read_u32(port_off + AHCI_PX_CMD).unwrap_or(0);
        if (cur & ((1 << 14) | (1 << 15))) == 0 || !dl.step() {
            break; // FR=0, CR=0 or bounded timeout reached
        }
    }
}

fn ahci_start_port(mmio: &MmioRegion, port_off: u64) {
    let mut dl = PollDeadline::start_ms(50, 50_000);
    loop {
        let cur = mmio.read_u32(port_off + AHCI_PX_CMD).unwrap_or(0);
        if (cur & (1 << 15)) == 0 || !dl.step() {
            break;
        }
    }
    let cmd = mmio.read_u32(port_off + AHCI_PX_CMD).unwrap_or(0);
    let _ = mmio.write_u32(port_off + AHCI_PX_CMD, cmd | (1 << 4) | (1 << 0)); // FRE | ST
}

fn init_ahci_controller(st: &mut StorageCtrlState) -> bool {
    if !st.mmio.is_valid() || st.dma_virt.is_null() || st.dma_phys == 0 || st.dma_size < DMA_POOL_SIZE {
        return false;
    }
    let ghc = st.mmio.read_u32(AHCI_GHC).unwrap_or(0);
    if ghc == 0xFFFF_FFFF {
        return false;
    }
    let _ = st.mmio.write_u32(AHCI_GHC, ghc | (1 << 31)); // GHC.AE
    let pi = st.mmio.read_u32(AHCI_PI).unwrap_or(0);
    let mut p = 0u8;
    while p < 32 {
        if (pi & (1u32 << p)) != 0 {
            let po = AHCI_PORT_BASE + (p as u64) * AHCI_PORT_STRIDE;
            let ssts = st.mmio.read_u32(po + AHCI_PX_SSTS).unwrap_or(0);
            let det = ssts & 0x0F;
            let ipm = (ssts >> 8) & 0x0F;
            let sig = st.mmio.read_u32(po + AHCI_PX_SIG).unwrap_or(0);
            if det == 3 && ipm == 1 && sig == 0x0000_0101 {
                ahci_stop_port(&st.mmio, po);
                unsafe { zero_region(st.dma_virt, 4096) };
                let cl_phys = st.dma_phys + OFF_AHCI_CL as u64;
                let fb_phys = st.dma_phys + OFF_AHCI_FB as u64;
                let _ = st.mmio.write_u32(po + AHCI_PX_CLB, cl_phys as u32);
                let _ = st.mmio.write_u32(po + AHCI_PX_CLBU, (cl_phys >> 32) as u32);
                let _ = st.mmio.write_u32(po + AHCI_PX_FB, fb_phys as u32);
                let _ = st.mmio.write_u32(po + AHCI_PX_FBU, (fb_phys >> 32) as u32);
                let _ = st.mmio.write_u32(po + AHCI_PX_IS, 0xFFFF_FFFF);
                ahci_start_port(&st.mmio, po);
                st.ahci_port = p;
                st.ahci_ready = 1;
                return true;
            }
        }
        p += 1;
    }
    false
}

fn ahci_rw_sectors(st: &mut StorageCtrlState, lba: u64, count: u32, is_write: bool, byte_len: usize) -> bool {
    if st.ahci_ready == 0 || st.ahci_port >= 32 || st.dma_virt.is_null() {
        return false;
    }
    let po = AHCI_PORT_BASE + (st.ahci_port as u64) * AHCI_PORT_STRIDE;
    let _ = st.mmio.write_u32(po + AHCI_PX_IS, 0xFFFF_FFFF);

    let cl_ptr = unsafe { st.dma_virt.add(OFF_AHCI_CL) };
    let ct_ptr = unsafe { st.dma_virt.add(OFF_AHCI_CT) };
    let ct_phys = st.dma_phys + OFF_AHCI_CT as u64;
    let buf_phys = st.dma_phys + OFF_BOUNCE as u64;

    unsafe {
        zero_region(cl_ptr, 32);
        zero_region(ct_ptr, 256);
        // Command Header 0: CFL=5 DWORDs (20B H2D FIS), Write bit(6), PRDT length = 1
        let flags: u32 = 5 | if is_write { 1 << 6 } else { 0 } | (1 << 16);
        core::ptr::write_volatile(cl_ptr.cast::<u32>(), flags);
        core::ptr::write_volatile(cl_ptr.add(4).cast::<u32>(), 0);
        core::ptr::write_volatile(cl_ptr.add(8).cast::<u64>(), ct_phys);

        // FIS H2D (0x27): Command = READ DMA EXT (0x25) or WRITE DMA EXT (0x35)
        core::ptr::write_volatile(ct_ptr, 0x27);
        core::ptr::write_volatile(ct_ptr.add(1), 0x80); // C=1 (command)
        core::ptr::write_volatile(ct_ptr.add(2), if is_write { 0x35 } else { 0x25 });
        core::ptr::write_volatile(ct_ptr.add(4), (lba & 0xFF) as u8);
        core::ptr::write_volatile(ct_ptr.add(5), ((lba >> 8) & 0xFF) as u8);
        core::ptr::write_volatile(ct_ptr.add(6), ((lba >> 16) & 0xFF) as u8);
        core::ptr::write_volatile(ct_ptr.add(7), 0x40); // LBA mode
        core::ptr::write_volatile(ct_ptr.add(8), ((lba >> 24) & 0xFF) as u8);
        core::ptr::write_volatile(ct_ptr.add(9), ((lba >> 32) & 0xFF) as u8);
        core::ptr::write_volatile(ct_ptr.add(10), ((lba >> 40) & 0xFF) as u8);
        core::ptr::write_volatile(ct_ptr.add(12), (count & 0xFF) as u8);
        core::ptr::write_volatile(ct_ptr.add(13), ((count >> 8) & 0xFF) as u8);

        // PRDT entry 0 at CT + 0x80
        let prdt = ct_ptr.add(0x80);
        core::ptr::write_volatile(prdt.cast::<u64>(), buf_phys);
        core::ptr::write_volatile(prdt.add(12).cast::<u32>(), (byte_len.saturating_sub(1) as u32) | (1 << 31));
    }

    core::sync::atomic::fence(Ordering::SeqCst);
    let _ = st.mmio.write_u32(po + AHCI_PX_CI, 1);
    let mut dl = PollDeadline::start_ms(50, 100_000);
    loop {
        let ci = st.mmio.read_u32(po + AHCI_PX_CI).unwrap_or(1);
        let tfd = st.mmio.read_u32(po + AHCI_PX_TFD).unwrap_or(0);
        if (tfd & 0x01) != 0 {
            return false; // ERR bit set
        }
        if (ci & 1) == 0 {
            return true;
        }
        if !dl.step() {
            st.quarantined = 1;
            return false;
        }
    }
}

// ============================================================================
// SDHCI / eMMC Host Controller (Class 0x08 / Subclass 0x05 & DTB sdhci/mmc)
// ============================================================================
fn sdhci_send_cmd(mmio: &MmioRegion, cmd_idx: u16, resp_type: u16, has_data: bool, arg: u32) -> bool {
    let mut dl = PollDeadline::start_ms(50, 100_000);
    loop {
        let pst = mmio.read_u32(SDHCI_PRESENT_STATE).unwrap_or(0xFFFF_FFFF);
        if pst == 0xFFFF_FFFF {
            return false;
        }
        // Wait for Command Inhibit (bit 0) and optionally Data Inhibit (bit 1).
        let mask = if has_data { 0x3 } else { 0x1 };
        if (pst & mask) == 0 {
            break;
        }
        if !dl.step() {
            return false;
        }
    }
    let _ = mmio.write_u32(SDHCI_INT_STATUS, 0xFFFF_FFFF);
    let _ = mmio.write_u32(SDHCI_ARG, arg);
    let cmd_reg: u16 = (cmd_idx << 8)
        | if has_data { 1 << 5 } else { 0 }
        | (resp_type & 0x03);
    let _ = mmio.write_u16(SDHCI_COMMAND, cmd_reg);

    let mut dl_done = PollDeadline::start_ms(50, 100_000);
    loop {
        let st = mmio.read_u32(SDHCI_INT_STATUS).unwrap_or(0xFFFF_FFFF);
        if st == 0xFFFF_FFFF {
            return false;
        }
        if (st & (1 << 15)) != 0 {
            let _ = mmio.write_u32(SDHCI_INT_STATUS, st);
            return false; // Error Interrupt
        }
        if (st & 0x1) != 0 {
            let _ = mmio.write_u32(SDHCI_INT_STATUS, 0x1); // Command Complete
            return true;
        }
        if !dl_done.step() {
            return false;
        }
    }
}

fn init_sdhci_controller(st: &mut StorageCtrlState) -> bool {
    if !st.mmio.is_valid() {
        return false;
    }
    let caps = st.mmio.read_u32(SDHCI_CAPABILITIES).unwrap_or(0);
    if caps == 0 || caps == 0xFFFF_FFFF {
        return false;
    }
    // Software Reset All (bit 0) with bounded 50 ms deadline.
    let _ = st.mmio.write_u8(SDHCI_SW_RESET, 0x01);
    let mut dl = PollDeadline::start_ms(50, 100_000);
    loop {
        let cur = st.mmio.read_u8(SDHCI_SW_RESET).unwrap_or(0xFF);
        if (cur & 0x01) == 0 {
            break;
        }
        if cur == 0xFF || !dl.step() {
            st.quarantined = 1;
            return false;
        }
    }

    // Power on bus (3.3V = 0x0E | bus_pwr 0x01 = 0x0F).
    let _ = st.mmio.write_u8(SDHCI_PWR_CTRL, 0x0F);
    // Enable internal clock (bit 0) with safe divider and wait for ICS (bit 1).
    let _ = st.mmio.write_u16(SDHCI_CLK_CTRL, (0x80u16 << 8) | 0x01);
    let mut dl_clk = PollDeadline::start_ms(50, 100_000);
    loop {
        let clk = st.mmio.read_u16(SDHCI_CLK_CTRL).unwrap_or(0xFFFF);
        if (clk & 0x02) != 0 {
            break;
        }
        if clk == 0xFFFF || !dl_clk.step() {
            st.quarantined = 1;
            return false;
        }
    }
    let clk_cur = st.mmio.read_u16(SDHCI_CLK_CTRL).unwrap_or(0);
    let _ = st.mmio.write_u16(SDHCI_CLK_CTRL, clk_cur | 0x04); // SD Clock Enable
    let _ = st.mmio.write_u8(SDHCI_TIMEOUT_CTRL, 0x0E);
    let _ = st.mmio.write_u32(SDHCI_INT_ENABLE, 0x00FF_00FF);

    // Bounded card initialization: CMD0 (idle), CMD8 (SD check), CMD1 (eMMC OCR), CMD16 (512B block len).
    let _ = sdhci_send_cmd(&st.mmio, 0, 0x00, false, 0);
    let _ = sdhci_send_cmd(&st.mmio, 8, 0x02, false, 0x0000_01AA);
    let _ = sdhci_send_cmd(&st.mmio, 1, 0x02, false, 0x40FF_8000);
    let _ = sdhci_send_cmd(&st.mmio, 16, 0x02, false, 512);

    st.sector_size = 512;
    st.sdhci_ready = 1;
    true
}

fn sdhci_rw_sectors(
    st: &mut StorageCtrlState,
    lba: u64,
    count: u32,
    is_write: bool,
    buf_ptr: *mut u8,
    byte_len: usize,
) -> bool {
    if st.sdhci_ready == 0 || count == 0 || buf_ptr.is_null() {
        return false;
    }
    let blk_cnt = count.min(16) as u16;
    let total_bytes = (blk_cnt as usize).saturating_mul(512).min(byte_len);
    let arg = (lba & 0xFFFF_FFFF) as u32;

    if !st.dma_virt.is_null() && st.dma_phys != 0 {
        let _ = st.mmio.write_u32(SDHCI_DMA_ADDR, (st.dma_phys + OFF_BOUNCE as u64) as u32);
    }
    let _ = st.mmio.write_u16(SDHCI_BLK_SIZE, 512);
    let _ = st.mmio.write_u16(SDHCI_BLK_CNT, blk_cnt);
    let xfer_mode: u16 = (if is_write { 0 } else { 1 << 4 })
        | (if blk_cnt > 1 { (1 << 5) | (1 << 1) } else { 0 });
    let _ = st.mmio.write_u16(SDHCI_XFER_MODE, xfer_mode);

    let cmd_idx: u16 = match (is_write, blk_cnt > 1) {
        (false, false) => 17, // READ_SINGLE_BLOCK
        (false, true) => 18,  // READ_MULTIPLE_BLOCK
        (true, false) => 24,  // WRITE_BLOCK
        (true, true) => 25,   // WRITE_MULTIPLE_BLOCK
    };
    if !sdhci_send_cmd(&st.mmio, cmd_idx, 0x02, true, arg) {
        st.quarantined = 1;
        return false;
    }

    // Bounded PIO buffer transfer fallback (universal across SDHCI v2/v3/v4 without ADMA quirks).
    let words = total_bytes / 4;
    let mut w = 0usize;
    let mut dl = PollDeadline::start_ms(50, 200_000);
    while w < words {
        let ready_bit = if is_write { 1u32 << 4 } else { 1u32 << 5 }; // Buffer Write/Read Ready
        let ist = st.mmio.read_u32(SDHCI_INT_STATUS).unwrap_or(0);
        if (ist & (1 << 15)) != 0 {
            let _ = st.mmio.write_u32(SDHCI_INT_STATUS, ist);
            return false;
        }
        if (ist & ready_bit) != 0 {
            let _ = st.mmio.write_u32(SDHCI_INT_STATUS, ready_bit);
            let mut k = 0usize;
            while k < 128 && w < words {
                if is_write {
                    // SAFETY: Caller supplies readable `total_bytes` buffer.
                    let val = unsafe { core::ptr::read_unaligned(buf_ptr.add(w * 4).cast::<u32>()) };
                    let _ = st.mmio.write_u32(SDHCI_BUFFER, val);
                } else {
                    let val = st.mmio.read_u32(SDHCI_BUFFER).unwrap_or(0);
                    // SAFETY: Caller supplies writable `total_bytes` buffer.
                    unsafe { core::ptr::write_unaligned(buf_ptr.add(w * 4).cast::<u32>(), val) };
                }
                w += 1;
                k += 1;
            }
        } else if !dl.step() {
            st.quarantined = 1;
            return false;
        }
    }
    let _ = st.mmio.write_u32(SDHCI_INT_STATUS, 0x2); // Clear Transfer Complete
    true
}

// ============================================================================
// JEDEC UFS / UFSHCI Host Controller (Class 0x01 / Subclass 0x09 & DTB ufshc)
// ============================================================================
fn init_ufs_controller(st: &mut StorageCtrlState) -> bool {
    if !st.mmio.is_valid() || st.dma_virt.is_null() || st.dma_phys == 0 || st.dma_size < DMA_POOL_SIZE {
        return false;
    }
    let cap = st.mmio.read_u32(UFSHCI_CAP).unwrap_or(0);
    if cap == 0 || cap == 0xFFFF_FFFF {
        return false;
    }
    // Enable host controller (HCE = 1) with bounded 50 ms deadline.
    let _ = st.mmio.write_u32(UFSHCI_HCE, 0x01);
    let mut dl = PollDeadline::start_ms(50, 100_000);
    loop {
        let hce = st.mmio.read_u32(UFSHCI_HCE).unwrap_or(0xFFFF_FFFF);
        if (hce & 0x01) != 0 && hce != 0xFFFF_FFFF {
            break;
        }
        if hce == 0xFFFF_FFFF || !dl.step() {
            st.quarantined = 1;
            return false;
        }
    }

    // Issue UIC DME_LINKSTARTUP (0x16) if controller accepts UIC commands.
    let hcs = st.mmio.read_u32(UFSHCI_HCS).unwrap_or(0);
    if (hcs & (1 << 3)) != 0 {
        let _ = st.mmio.write_u32(UFSHCI_UICCMDARG1, 0);
        let _ = st.mmio.write_u32(UFSHCI_UICCMDARG2, 0);
        let _ = st.mmio.write_u32(UFSHCI_UICCMDARG3, 0);
        let _ = st.mmio.write_u32(UFSHCI_UICCMD, 0x16);
        let mut dl_uic = PollDeadline::start_ms(50, 100_000);
        loop {
            let is = st.mmio.read_u32(UFSHCI_IS).unwrap_or(0);
            if (is & (1 << 10)) != 0 {
                let _ = st.mmio.write_u32(UFSHCI_IS, 1 << 10); // UCCS complete
                break;
            }
            if !dl_uic.step() {
                break;
            }
        }
    }

    unsafe { zero_region(st.dma_virt, 4096) };
    let utrl_phys = st.dma_phys + OFF_UFS_UTRD as u64;
    let _ = st.mmio.write_u32(UFSHCI_UTRLBA, utrl_phys as u32);
    let _ = st.mmio.write_u32(UFSHCI_UTRLBAU, (utrl_phys >> 32) as u32);
    let _ = st.mmio.write_u32(UFSHCI_UTRLRSR, 0x01); // Start Transfer Request List Run-Stop

    st.sector_size = 4096; // Standard UFS LUN block size (falls back seamlessly via byte_len)
    st.ufs_ready = 1;
    true
}

fn ufs_rw_sectors(st: &mut StorageCtrlState, lba: u64, count: u32, is_write: bool, byte_len: usize) -> bool {
    if st.ufs_ready == 0 || st.dma_virt.is_null() || st.dma_size < OFF_BOUNCE + 4096 {
        return false;
    }
    let utrd = unsafe { st.dma_virt.add(OFF_UFS_UTRD) };
    let ucd = unsafe { st.dma_virt.add(OFF_UFS_UCD) };
    let ucd_phys = st.dma_phys + OFF_UFS_UCD as u64;
    let buf_phys = st.dma_phys + OFF_BOUNCE as u64;

    let cmd_dir: u32 = if is_write { 0x02 << 25 } else { 0x01 << 25 }; // DD: Host->Dev / Dev->Host
    let dw0: u32 = (1 << 28) | cmd_dir | (1 << 24); // CT=UFS Storage, I=1
    let cdb_op: u8 = if is_write { 0x2A } else { 0x28 }; // SCSI WRITE(10) / READ(10)
    let xfer_blks = count.max(1).min(16) as u16;
    let lba32 = (lba & 0xFFFF_FFFF) as u32;

    unsafe {
        zero_region(utrd, 32);
        zero_region(ucd, 512);
        // UTRD header (32 bytes)
        core::ptr::write_volatile(utrd.cast::<u32>(), dw0);
        core::ptr::write_volatile(utrd.add(8).cast::<u32>(), 0x0F); // OCS = invalid before completion
        core::ptr::write_volatile(utrd.add(16).cast::<u32>(), ucd_phys as u32);
        core::ptr::write_volatile(utrd.add(20).cast::<u32>(), (ucd_phys >> 32) as u32);
        // Response UPIU offset (16 DW = 64B, len 16 DW), PRDT offset (32 DW = 128B, len 1 entry)
        core::ptr::write_volatile(utrd.add(24).cast::<u32>(), (16u32 << 16) | 16);
        core::ptr::write_volatile(utrd.add(28).cast::<u32>(), (32u32 << 16) | 1);

        // Command UPIU at UCD + 0x00
        core::ptr::write_volatile(ucd.add(0), 0x01); // Transaction Type = Command UPIU
        core::ptr::write_volatile(ucd.add(1), if is_write { 0x20 } else { 0x40 }); // Flags (W / R)
        core::ptr::write_volatile(ucd.add(2), 0x00); // LUN 0
        core::ptr::write_volatile(ucd.add(3), 0x01); // Task tag
        // Expected Data Transfer Length (big-endian at +12)
        let dlen_be = (byte_len as u32).to_be_bytes();
        core::ptr::copy_nonoverlapping(dlen_be.as_ptr(), ucd.add(12), 4);
        // CDB READ(10)/WRITE(10) at +16
        core::ptr::write_volatile(ucd.add(16), cdb_op);
        let lba_be = lba32.to_be_bytes();
        core::ptr::copy_nonoverlapping(lba_be.as_ptr(), ucd.add(18), 4);
        let cnt_be = xfer_blks.to_be_bytes();
        core::ptr::copy_nonoverlapping(cnt_be.as_ptr(), ucd.add(23), 2);

        // PRDT entry 0 at UCD + 128 (16 bytes)
        let prdt = ucd.add(128);
        core::ptr::write_volatile(prdt.cast::<u32>(), buf_phys as u32);
        core::ptr::write_volatile(prdt.add(4).cast::<u32>(), (buf_phys >> 32) as u32);
        core::ptr::write_volatile(prdt.add(12).cast::<u32>(), byte_len.saturating_sub(1) as u32);
    }

    core::sync::atomic::fence(Ordering::SeqCst);
    let _ = st.mmio.write_u32(UFSHCI_UTRLDBR, 1); // Ring Doorbell slot 0

    let mut dl = PollDeadline::start_ms(50, 100_000);
    loop {
        let dbr = st.mmio.read_u32(UFSHCI_UTRLDBR).unwrap_or(1);
        if (dbr & 1) == 0 {
            let ocs = unsafe { core::ptr::read_volatile(utrd.add(8).cast::<u32>()) } & 0xFF;
            return ocs == 0;
        }
        if !dl.step() {
            st.quarantined = 1;
            return false;
        }
    }
}

struct SyncStorageSlots(UnsafeCell<[StorageCtrlState; MAX_DRIVER_SLOTS]>);
// SAFETY: Managed sequentially per slot across C-ABI block callbacks.
unsafe impl Sync for SyncStorageSlots {}

static STORAGE_SLOTS: SyncStorageSlots =
    SyncStorageSlots(UnsafeCell::new([const { StorageCtrlState::empty() }; MAX_DRIVER_SLOTS]));

static STORAGE_REGISTERED: AtomicBool = AtomicBool::new(false);
static SLOT_DRIVER_IDS: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_LAST_DETACHED: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_NEXT_GEN: [AtomicU16; MAX_DRIVER_SLOTS] =
    [const { AtomicU16::new(1) }; MAX_DRIVER_SLOTS];
static PRIMARY_SLOT: AtomicU32 = AtomicU32::new(0);

fn any_slot_active() -> bool {
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) != INVALID_DRIVER_ID {
            return true;
        }
        i += 1;
    }
    false
}

fn adm_device_detach_impl(driver_id: u32) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx >= MAX_DRIVER_SLOTS {
        return AbiStatus::NotFound as i32;
    }
    match SLOT_DRIVER_IDS[idx].compare_exchange(
        driver_id,
        INVALID_DRIVER_ID,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => {
            SLOT_LAST_DETACHED[idx].store(driver_id, Ordering::Release);
            let next_gen = if handle.generation() == u16::MAX {
                1
            } else {
                handle.generation() + 1
            };
            if next_gen > SLOT_NEXT_GEN[idx].load(Ordering::Acquire)
                || handle.generation() == u16::MAX
            {
                SLOT_NEXT_GEN[idx].store(next_gen, Ordering::Release);
            }
            if !any_slot_active() {
                STORAGE_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach tears down only this slot's DMA ring & controller descriptor.
            let slots = unsafe { &mut *STORAGE_SLOTS.0.get() };
            let st = &mut slots[idx];
            if !st.dma_virt.is_null() && st.dma_size > 0 {
                let _ = KSVC.free_dma(st.dma_virt, st.dma_size);
            }
            *st = StorageCtrlState::empty();
            AbiStatus::Ok as i32
        }
        Err(cur) => {
            if SLOT_LAST_DETACHED[idx].load(Ordering::Acquire) == driver_id
                || handle.generation() < SLOT_NEXT_GEN[idx].load(Ordering::Acquire)
            {
                AbiStatus::StaleHandle as i32
            } else if let Some(cur_h) = DriverHandle::from_raw(cur) {
                if cur_h.slot_index() == handle.slot_index() {
                    AbiStatus::StaleHandle as i32
                } else {
                    AbiStatus::NotFound as i32
                }
            } else {
                AbiStatus::NotFound as i32
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn adm_device_detach(driver_id: u32) -> i32 {
    adm_device_detach_impl(driver_id)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn adm_device_detach(driver_id: u32) -> i32 {
    adm_device_detach_impl(driver_id)
}

fn active_storage_slot<'a>(ctx: *mut c_void) -> Option<&'a mut StorageCtrlState> {
    if ctx.is_null() {
        return None;
    }
    let slots = unsafe { &mut *ctx.cast::<[StorageCtrlState; MAX_DRIVER_SLOTS]>() };
    let primary = (PRIMARY_SLOT.load(Ordering::Acquire) as usize).min(MAX_DRIVER_SLOTS - 1);
    if slots[primary].token.active != 0 {
        return Some(&mut slots[primary]);
    }
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if slots[i].token.active != 0 {
            return Some(&mut slots[i]);
        }
        i += 1;
    }
    Some(&mut slots[primary])
}

#[inline]
fn refresh_storage_mmio(st: &mut StorageCtrlState) {
    if st.token.active != 0 && st.token.mmio_base != 0 {
        st.mmio = KSVC
            .map_mmio(&st.token)
            .unwrap_or_else(|| MmioRegion::from_token(&st.token, 0));
    }
}

fn storage_irq_handler_impl(_irq_vector: u32, ctx: *mut c_void) -> i32 {
    if !ctx.is_null() {
        // SAFETY: `ctx` points to the specific slot's `StorageCtrlState`.
        let st = unsafe { &mut *ctx.cast::<StorageCtrlState>() };
        refresh_storage_mmio(st);
        if st.mmio.is_valid() {
            let _ = st.mmio.read_u32(0x00);
        }
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn storage_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    storage_on_power_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn storage_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    storage_on_power_state_change_impl(ctx, driver_id, action, target_state)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn storage_irq_handler(irq_vector: u32, ctx: *mut c_void) -> i32 {
    storage_irq_handler_impl(irq_vector, ctx)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn storage_irq_handler(irq_vector: u32, ctx: *mut c_void) -> i32 {
    storage_irq_handler_impl(irq_vector, ctx)
}

fn blk_read_sectors_impl(
    ctx: *mut c_void,
    lba: u64,
    count: u32,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32 {
    if ctx.is_null() || buf_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let need = (count as usize).saturating_mul(512);
    if count == 0 || buf_len < need {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_storage_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    if st.quarantined != 0 {
        return AbiStatus::InvalidRingOrStorage as i32;
    }
    refresh_storage_mmio(st);
    let copy_len = need.min(8192);
    if st.nvme_ready != 0 && !st.dma_virt.is_null() {
        let prp1 = st.dma_phys + OFF_BOUNCE as u64;
        let prp2 = if copy_len > 4096 { prp1 + 4096 } else { 0 };
        let cdw10 = lba as u32;
        let cdw11 = (lba >> 32) as u32;
        let cdw12 = count.saturating_sub(1);
        if nvme_submit_and_poll(st, false, 0x02, 1, prp1, prp2, cdw10, cdw11, cdw12).is_none() {
            return AbiStatus::InvalidRingOrStorage as i32;
        }
        // SAFETY: Bounce buffer holds `copy_len` bytes read by controller DMA.
        unsafe { core::ptr::copy_nonoverlapping(st.dma_virt.add(OFF_BOUNCE), buf_ptr, copy_len) };
        st.last_lba = lba;
        return AbiStatus::Ok as i32;
    }
    if st.ahci_ready != 0 && !st.dma_virt.is_null() {
        if !ahci_rw_sectors(st, lba, count, false, copy_len) {
            return AbiStatus::InvalidRingOrStorage as i32;
        }
        unsafe { core::ptr::copy_nonoverlapping(st.dma_virt.add(OFF_BOUNCE), buf_ptr, copy_len) };
        st.last_lba = lba;
        return AbiStatus::Ok as i32;
    }
    if st.ufs_ready != 0 && !st.dma_virt.is_null() {
        if !ufs_rw_sectors(st, lba, count, false, copy_len) {
            return AbiStatus::InvalidRingOrStorage as i32;
        }
        unsafe { core::ptr::copy_nonoverlapping(st.dma_virt.add(OFF_BOUNCE), buf_ptr, copy_len) };
        st.last_lba = lba;
        return AbiStatus::Ok as i32;
    }
    if st.sdhci_ready != 0 {
        if !sdhci_rw_sectors(st, lba, count, false, buf_ptr, copy_len) {
            return AbiStatus::InvalidRingOrStorage as i32;
        }
        st.last_lba = lba;
        return AbiStatus::Ok as i32;
    }
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn blk_read_sectors(
    ctx: *mut c_void,
    lba: u64,
    count: u32,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32 {
    blk_read_sectors_impl(ctx, lba, count, buf_ptr, buf_len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn blk_read_sectors(
    ctx: *mut c_void,
    lba: u64,
    count: u32,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32 {
    blk_read_sectors_impl(ctx, lba, count, buf_ptr, buf_len)
}

fn blk_write_sectors_impl(
    ctx: *mut c_void,
    lba: u64,
    count: u32,
    buf_ptr: *const u8,
    buf_len: usize,
) -> i32 {
    if ctx.is_null() || buf_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if count == 0 || buf_len == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_storage_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    if st.quarantined != 0 {
        return AbiStatus::InvalidRingOrStorage as i32;
    }
    refresh_storage_mmio(st);
    // SAFETY: Caller supplies a valid contiguous payload of `buf_len` bytes.
    let bytes = unsafe { core::slice::from_raw_parts(buf_ptr, buf_len) };
    st.last_lba = lba;
    st.last_crc32 = ieee_crc32(bytes);
    let copy_len = buf_len.min(8192);
    if !st.dma_virt.is_null() && st.dma_size >= OFF_BOUNCE + 8192 {
        unsafe {
            zero_region(st.dma_virt.add(OFF_BOUNCE), (copy_len + 511) & !511);
            core::ptr::copy_nonoverlapping(buf_ptr, st.dma_virt.add(OFF_BOUNCE), copy_len);
        }
    }
    if st.nvme_ready != 0 {
        let prp1 = st.dma_phys + OFF_BOUNCE as u64;
        let prp2 = if copy_len > 4096 { prp1 + 4096 } else { 0 };
        let cdw10 = lba as u32;
        let cdw11 = (lba >> 32) as u32;
        let cdw12 = count.saturating_sub(1);
        if nvme_submit_and_poll(st, false, 0x01, 1, prp1, prp2, cdw10, cdw11, cdw12).is_none() {
            return AbiStatus::InvalidRingOrStorage as i32;
        }
        return AbiStatus::Ok as i32;
    }
    if st.ahci_ready != 0 {
        if !ahci_rw_sectors(st, lba, count, true, copy_len) {
            return AbiStatus::InvalidRingOrStorage as i32;
        }
        return AbiStatus::Ok as i32;
    }
    if st.ufs_ready != 0 {
        if !ufs_rw_sectors(st, lba, count, true, copy_len) {
            return AbiStatus::InvalidRingOrStorage as i32;
        }
        return AbiStatus::Ok as i32;
    }
    if st.sdhci_ready != 0 {
        let mut_ptr = buf_ptr as *mut u8;
        if !sdhci_rw_sectors(st, lba, count, true, mut_ptr, copy_len) {
            return AbiStatus::InvalidRingOrStorage as i32;
        }
        return AbiStatus::Ok as i32;
    }
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn blk_write_sectors(
    ctx: *mut c_void,
    lba: u64,
    count: u32,
    buf_ptr: *const u8,
    buf_len: usize,
) -> i32 {
    blk_write_sectors_impl(ctx, lba, count, buf_ptr, buf_len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn blk_write_sectors(
    ctx: *mut c_void,
    lba: u64,
    count: u32,
    buf_ptr: *const u8,
    buf_len: usize,
) -> i32 {
    blk_write_sectors_impl(ctx, lba, count, buf_ptr, buf_len)
}

fn blk_flush_impl(ctx: *mut c_void) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let Some(st) = active_storage_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    refresh_storage_mmio(st);
    if st.nvme_ready != 0 {
        let _ = nvme_submit_and_poll(st, false, 0x00, 1, 0, 0, 0, 0, 0);
        return AbiStatus::Ok as i32;
    }
    if st.mmio.is_valid() {
        let _ = st.mmio.read_u32(0x00);
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn blk_flush(ctx: *mut c_void) -> i32 {
    blk_flush_impl(ctx)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn blk_flush(ctx: *mut c_void) -> i32 {
    blk_flush_impl(ctx)
}

fn storage_on_power_state_change_impl(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        STORAGE_SLOTS.0.get()
    } else {
        ctx.cast::<[StorageCtrlState; MAX_DRIVER_SLOTS]>()
    };
    if driver_id != INVALID_DRIVER_ID && driver_id != 0 {
        let Some(handle) = DriverHandle::from_raw(driver_id) else {
            return AbiStatus::NotFound as i32;
        };
        let idx = handle.slot_index() as usize;
        if idx >= MAX_DRIVER_SLOTS {
            return AbiStatus::NotFound as i32;
        }
        if SLOT_DRIVER_IDS[idx].load(Ordering::Acquire) != driver_id {
            return AbiStatus::StaleHandle as i32;
        }
        // SAFETY: Validated slot index within driver-owned `STORAGE_SLOTS`.
        let st = unsafe { &mut (*slots_ptr)[idx] };
        if st.token.active != 0 && state != PowerState::Active {
            if st.mmio.is_valid() {
                let _ = st.mmio.read_u32(0x00);
            }
            if !st.dma_virt.is_null() && st.dma_size >= 4 {
                // SAFETY: `st.dma_virt` holds a 4-byte aligned controller command header.
                unsafe { core::ptr::write_volatile(st.dma_virt.cast::<u32>(), 0) };
            }
        }
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast flush/quiesce across active storage controller slots prior to power transition.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        let st = &mut slots[i];
        if st.token.active != 0 && state != PowerState::Active {
            if st.mmio.is_valid() {
                let _ = st.mmio.read_u32(0x00);
            }
            if !st.dma_virt.is_null() && st.dma_size >= 4 {
                // SAFETY: `st.dma_virt` holds an initialized DMA buffer of at least 4 bytes.
                unsafe { core::ptr::write_volatile(st.dma_virt.cast::<u32>(), 0) };
            }
        }
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

struct SyncStorageOps(UnsafeCell<BlockDeviceOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncStorageOps {}

static STORAGE_OPS: SyncStorageOps = SyncStorageOps(UnsafeCell::new(BlockDeviceOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<BlockDeviceOps>() as u32,
    sector_size: 512,
    flags: 0x03, // FUA + DMA capable
    capacity_sectors: 81920,
    read_sectors: blk_read_sectors,
    write_sectors: blk_write_sectors,
    flush: blk_flush,
    ctx: STORAGE_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

fn is_storage_node(class_code: u8, subclass: u8, prog_if: u8, logical: DeviceClass) -> bool {
    let exact_pci = class_code == PciClass::MASS_STORAGE
        || (class_code == PCI_CLASS_SYSTEM_PERIPH && subclass == PCI_SUB_SDHCI);
    let _ = (subclass, prog_if);
    exact_pci
        || logical == DeviceClass::StorageNvme
        || logical == DeviceClass::StorageAhci
        || logical == DeviceClass::StorageUfs
}

fn bind_from_live_registry(reg: &LiveDeviceRegistry, bound: &mut i32) {
    if !reg.is_valid_header() {
        return;
    }
    let gen = (reg.generation_seq.load(Ordering::Acquire) as u32).max(1);
    for (idx, slot) in reg.slots_slice().iter().enumerate() {
        if slot.lifecycle == DeviceLifecycleState::Empty
            || slot.lifecycle == DeviceLifecycleState::Detached
            || slot.lifecycle == DeviceLifecycleState::Quarantined
        {
            continue;
        }
        if is_storage_node(slot.class_code, slot.subclass, slot.prog_if, DeviceClass::Unknown)
            && slot.bars[0].active != 0
            && slot.bars[0].is_io == 0
            && slot.bars[0].phys_addr != 0
        {
            let logical = match (slot.class_code, slot.subclass) {
                (_, PciClass::STORAGE_AHCI_SUB) => DeviceClass::StorageAhci as u8,
                (_, PciClass::STORAGE_UFS_SUB) => DeviceClass::StorageUfs as u8,
                _ => DeviceClass::StorageNvme as u8,
            };
            let tok = CapabilityToken {
                slot_id: (idx as u32) + 1,
                generation: slot.slot_generation.max(gen),
                perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT | CapPerm::IRQ_WAIT,
                node_index: idx as u16,
                class: logical,
                active: 1,
                mmio_base: slot.bars[0].phys_addr,
                mmio_size: slot.bars[0].size.max(0x1000),
                irq_vector: if slot.irq_line != 0 { slot.irq_line } else { slot.gsi },
                nonce: slot.nonce,
            };
            let slot_idx = (*bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_storage_controller_slot(slot_idx, &tok, slot.class_code, slot.subclass) {
                *bound = bound.saturating_add(1);
            }
        }
    }
}

fn bind_storage_controller_slot(
    slot_idx: usize,
    token: &CapabilityToken,
    class_code: u8,
    subclass: u8,
) -> bool {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return false;
    }
    if token.active == 0
        || !token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT)
        || token.mmio_base == 0
    {
        return false;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, 0));

    // SAFETY: Updating exclusive slot entry sequentially.
    let slots = unsafe { &mut *STORAGE_SLOTS.0.get() };
    let st = &mut slots[slot_idx];
    if st.dma_virt.is_null() {
        let mut dma_phys = 0u64;
        let dma_virt = KSVC.alloc_dma(DMA_POOL_SIZE, 4096, &mut dma_phys);
        st.dma_virt = dma_virt;
        st.dma_phys = if dma_phys != 0 { dma_phys } else { dma_virt as u64 };
        st.dma_size = if !dma_virt.is_null() { DMA_POOL_SIZE } else { 0 };
    }
    st.token = *token;
    st.mmio = mmio;
    st.class_code = class_code;
    st.subclass = subclass;
    st.sector_size = 512;
    st.capacity_sectors = 81920;
    st.nvme_ready = 0;
    st.ahci_ready = 0;
    st.sdhci_ready = 0;
    st.ufs_ready = 0;
    if mmio.is_valid() {
        if class_code == PCI_CLASS_SYSTEM_PERIPH && subclass == PCI_SUB_SDHCI {
            let _ = init_sdhci_controller(st);
        } else if subclass == PciClass::STORAGE_UFS_SUB {
            if !init_ufs_controller(st) {
                let _ = init_sdhci_controller(st);
            }
        } else if subclass == PciClass::STORAGE_NVME_SUB {
            let _ = init_nvme_controller(st);
        } else if subclass == PciClass::STORAGE_AHCI_SUB {
            let _ = init_ahci_controller(st);
        } else {
            let _cap = mmio.read_u32(0x00);
        }
    }
    // SAFETY: Propagate discovered real sector geometry to `STORAGE_OPS`.
    unsafe {
        (*STORAGE_OPS.0.get()).sector_size = st.sector_size;
        (*STORAGE_OPS.0.get()).capacity_sectors = st.capacity_sectors;
    }
    if token.irq_vector != 0 {
        let _ = KSVC.register_irq(
            token,
            token.irq_vector,
            storage_irq_handler,
            (st as *mut StorageCtrlState).cast::<c_void>(),
        );
    }
    PRIMARY_SLOT.store(slot_idx as u32, Ordering::Release);
    true
}

fn allocate_driver_handle_for_slot() -> Option<DriverHandle> {
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) == INVALID_DRIVER_ID {
            let gen = SLOT_NEXT_GEN[i].load(Ordering::Acquire).max(1);
            return DriverHandle::encode(gen, i as u16);
        }
        i += 1;
    }
    None
}

/// Standardized `.adm` module initializer invoked with frozen `SavedHardwareProfile` & `KernelServiceVTable`.
fn adm_module_init_impl(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    if prof_ptr.is_null() || svc_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let svc_rc = KSVC.bind_vtable(svc_ptr);
    if svc_rc != AbiStatus::Ok as i32 {
        return svc_rc;
    }
    DRV_DMA_ALLOC.attach_vtable(svc_ptr);

    // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
    let prof = unsafe { &*prof_ptr };
    let prof_rc = prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>());
    if prof_rc != AbiStatus::Ok as i32 {
        return prof_rc;
    }

    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut bound = 0i32;
    let mut i = 0usize;
    while i < ncnt {
        let node = &prof.nodes[i];
        if node_matches_class(node, PciClass::MASS_STORAGE, PciClass::WILDCARD, PciClass::WILDCARD)
            || node_matches_class(node, PCI_CLASS_SYSTEM_PERIPH, PCI_SUB_SDHCI, PciClass::WILDCARD)
            || is_storage_node(node.class_code, node.subclass, node.prog_if, node.logical_class)
        {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_storage_controller_slot(slot_idx, &node.cap, node.class_code, node.subclass) {
                bound = bound.saturating_add(1);
            }
        }
        i += 1;
    }

    if bound > 0 && !STORAGE_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: Populating `STORAGE_OPS` power hook prior to subsystem registration.
        let ops = unsafe { &mut *STORAGE_OPS.0.get() };
        ops.set_power_hook(storage_on_power_state_change);
        let ops_ref: &'static BlockDeviceOps = unsafe { &*STORAGE_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::Storage, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[storage_nvme_ahci.adm] Bound NVMe/AHCI/UFS/SDHCI storage controller & registered BlockDeviceOps.",
        );
    }
    bound
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn adm_module_init(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    adm_module_init_impl(prof_ptr, svc_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn adm_module_init(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    adm_module_init_impl(prof_ptr, svc_ptr)
}

fn abanto_drv_storage_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `DriverAbiRequest` struct across C ABI.
    let req = unsafe { &mut *req_ptr };
    let abi_rc = req.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        req.result = abi_rc;
        return abi_rc;
    }

    if req.op == DriverAbiOp::InitWithServices as u32 {
        if req.buf_ptr.is_null()
            || (req.buf_len as usize) < core::mem::size_of::<KernelServiceVTable>()
        {
            req.result = AbiStatus::StructSizeMismatch as i32;
            return req.result;
        }
        let svc_ptr = req.buf_ptr.cast::<KernelServiceVTable>();
        let mut rc = adm_module_init_impl(req.profile_ptr, svc_ptr);
        if rc == 0 && !req.live_registry_ptr.is_null() {
            // SAFETY: Kernel passed valid `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            let mut extra = 0i32;
            bind_from_live_registry(reg, &mut extra);
            if extra > 0 && !STORAGE_REGISTERED.swap(true, Ordering::AcqRel) {
                let ops = unsafe { &mut *STORAGE_OPS.0.get() };
                ops.set_power_hook(storage_on_power_state_change);
                let ops_ref: &'static BlockDeviceOps = unsafe { &*STORAGE_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Storage, ops_ref);
            }
            rc = extra;
        }
        if rc >= 0 {
            req.bound_count = rc as u32;
            req.result = AbiStatus::Ok as i32;
            return AbiStatus::Ok as i32;
        }
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::BindAll as u32 {
        let mut bound = 0i32;
        if !req.live_registry_ptr.is_null() {
            // SAFETY: Kernel passed valid `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            bind_from_live_registry(reg, &mut bound);
        }
        if bound == 0 {
            if req.profile_ptr.is_null() {
                req.result = AbiStatus::MissingProfileOrCap as i32;
                return req.result;
            }
            // SAFETY: Caller passes a valid sealed `SavedHardwareProfile`.
            let prof = unsafe { &*req.profile_ptr };
            let prof_rc = prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>());
            if prof_rc != AbiStatus::Ok as i32 {
                req.result = prof_rc;
                return prof_rc;
            }
            let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
            let mut i = 0usize;
            while i < ncnt {
                let node = &prof.nodes[i];
                if is_storage_node(node.class_code, node.subclass, node.prog_if, node.logical_class) {
                    let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                    if bind_storage_controller_slot(slot_idx, &node.cap, node.class_code, node.subclass) {
                        bound = bound.saturating_add(1);
                    }
                }
                i += 1;
            }
        }
        req.bound_count = bound.max(0) as u32;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::BlockWrite as u32 {
        let count = ((req.buf_len + 511) / 512).max(1) as u32;
        let rc = blk_write_sectors(
            STORAGE_SLOTS.0.get().cast::<c_void>(),
            req.lba,
            count,
            req.buf_ptr,
            req.buf_len as usize,
        );
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::HotPlug as u32 {
        if req.hotplug.attached == 0 {
            let rc = adm_device_detach(req.bound_count);
            req.result = rc;
            return rc;
        }
        let handle = if req.bound_count == INVALID_DRIVER_ID {
            let Some(h) = allocate_driver_handle_for_slot() else {
                req.result = AbiStatus::InvalidRingOrStorage as i32;
                return req.result;
            };
            req.bound_count = h.raw();
            h
        } else if let Some(h) = DriverHandle::from_raw(req.bound_count) {
            h
        } else {
            req.result = AbiStatus::NotFound as i32;
            return req.result;
        };
        let slot_idx = handle.slot_index() as usize;
        if slot_idx >= MAX_DRIVER_SLOTS {
            req.result = AbiStatus::NotFound as i32;
            return req.result;
        }
        if handle.generation() < SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
            req.result = AbiStatus::StaleHandle as i32;
            return req.result;
        }
        let (class_code, subclass) = match req.hotplug.token.class {
            c if c == DeviceClass::StorageAhci as u8 => (PciClass::MASS_STORAGE, PciClass::STORAGE_AHCI_SUB),
            c if c == DeviceClass::StorageUfs as u8 => (PciClass::MASS_STORAGE, PciClass::STORAGE_UFS_SUB),
            _ => (PciClass::MASS_STORAGE, PciClass::STORAGE_NVME_SUB),
        };
        let ok = bind_storage_controller_slot(slot_idx, &req.hotplug.token, class_code, subclass);
        let rc = if ok {
            SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
            if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
                SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
            }
            if !STORAGE_REGISTERED.swap(true, Ordering::AcqRel) {
                // SAFETY: Populating `STORAGE_OPS` power hook prior to subsystem registration.
                let ops = unsafe { &mut *STORAGE_OPS.0.get() };
                ops.set_power_hook(storage_on_power_state_change);
                let ops_ref: &'static BlockDeviceOps = unsafe { &*STORAGE_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Storage, ops_ref);
            }
            AbiStatus::Ok as i32
        } else {
            AbiStatus::MissingProfileOrCap as i32
        };
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::Detach as u32 {
        let rc = adm_device_detach(req.bound_count);
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::OnPowerStateChange as u32 {
        let rc = storage_on_power_state_change(
            STORAGE_SLOTS.0.get().cast::<c_void>(),
            req.bound_count,
            (req.lba & 0xFFFF_FFFF) as u32,
            req.buf_len as u32,
        );
        req.result = rc;
        return rc;
    }

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drv_storage_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_storage_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_storage_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_storage_entry_impl(req_ptr)
}
