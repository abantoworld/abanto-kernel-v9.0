//! Unified Architecture-Neutral Power Management Driver (`PowerDeviceOps`).
//! Supports ACPI FADT/DSDT (`_S5_` PowerOff, `_S3_` Sleep, `RESET_REG` Restart) with
//! virtual/legacy fallbacks on `x86_64`, ARM PSCI (`SYSTEM_OFF`/`SYSTEM_RESET`/`SYSTEM_SUSPEND`)
//! on `aarch64`, and SBI SRST on `riscv64`. Strictly `#![no_std]`, zero kernel imports.

use abanto_abi::{AbiStatus, PowerAction, PowerActionFlags, PowerDeviceOps, PowerState, ABANTO_ABI_VERSION};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const POWER_FLAG_ACPI_READY: u32 = 1 << 0;
pub const POWER_FLAG_PSCI_READY: u32 = 1 << 1;
pub const POWER_FLAG_FALLBACK_READY: u32 = 1 << 2;
pub const POWER_FLAG_PREPARE_ONLY: u32 = 1 << 31;

pub const PSCI_CONDUIT_HVC: u8 = 1;
pub const PSCI_CONDUIT_SMC: u8 = 2;

pub const ARM_BOOT_ARCH_PSCI_COMPLIANT: u16 = 1 << 0;
pub const ARM_BOOT_ARCH_PSCI_USE_HVC: u16 = 1 << 1;

#[cfg(target_arch = "aarch64")]
const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;
#[cfg(target_arch = "aarch64")]
const PSCI_SYSTEM_RESET: u64 = 0x8400_0009;
#[cfg(target_arch = "aarch64")]
const PSCI_SYSTEM_SUSPEND: u64 = 0xC400_000E;

#[derive(Clone, Copy)]
pub struct AcpiPowerPlan {
    pub valid: bool,
    pub s5_valid: bool,
    pub s3_valid: bool,
    pub reset_valid: bool,
    pub pm1a_space: u8,
    pub pm1b_space: u8,
    pub reset_space: u8,
    pub reset_value: u8,
    pub pm1a_cnt_blk: u64,
    pub pm1b_cnt_blk: u64,
    pub reset_reg_addr: u64,
    pub slp_typa_s5: u16,
    pub slp_typb_s5: u16,
    pub slp_typa_s3: u16,
    pub slp_typb_s3: u16,
    pub arm_boot_arch: u16,
    pub arm_boot_arch_valid: bool,
}

impl AcpiPowerPlan {
    pub const fn empty() -> Self {
        Self {
            valid: false,
            s5_valid: false,
            s3_valid: false,
            reset_valid: false,
            pm1a_space: 1,
            pm1b_space: 1,
            reset_space: 1,
            reset_value: 0,
            pm1a_cnt_blk: 0,
            pm1b_cnt_blk: 0,
            reset_reg_addr: 0,
            slp_typa_s5: 0,
            slp_typb_s5: 0,
            slp_typa_s3: 0,
            slp_typb_s3: 0,
            arm_boot_arch: 0,
            arm_boot_arch_valid: false,
        }
    }
}

pub struct PowerDriverState {
    pub current_state: u32,
    pub last_action: u32,
    pub drivers_notified: u32,
    pub rsdp_or_dtb_phys: u64,
    pub psci_conduit: u8, // 1=HVC, 2=SMC
    pub acpi: AcpiPowerPlan,
}

impl PowerDriverState {
    pub const fn empty() -> Self {
        Self {
            current_state: PowerState::Active as u32,
            last_action: 0,
            drivers_notified: 0,
            rsdp_or_dtb_phys: 0,
            psci_conduit: PSCI_CONDUIT_SMC,
            acpi: AcpiPowerPlan::empty(),
        }
    }
}

struct SyncPowerState(UnsafeCell<PowerDriverState>);
// SAFETY: Managed sequentially by the unified power coordinator in driver context.
unsafe impl Sync for SyncPowerState {}

pub static POWER_STATE: SyncPowerState = SyncPowerState(UnsafeCell::new(PowerDriverState::empty()));
pub static POWER_TRANSITION_COUNT: AtomicU32 = AtomicU32::new(0);
pub static POWER_OPS_READY: AtomicBool = AtomicBool::new(false);

#[inline]
unsafe fn read_u8(addr: u64) -> u8 {
    // SAFETY: Caller verified non-null ACPI/DTB table bounds within identity/mapped RAM.
    unsafe { core::ptr::read_volatile(addr as *const u8) }
}

#[inline]
unsafe fn read_u16_unaligned(addr: u64) -> u16 {
    // SAFETY: Caller verified readable table bytes within ACPI/DTB structure bounds.
    unsafe { core::ptr::read_unaligned(addr as *const u16) }
}

#[inline]
unsafe fn read_u32_unaligned(addr: u64) -> u32 {
    // SAFETY: Caller verified readable table bytes within ACPI/DTB structure bounds.
    unsafe { core::ptr::read_unaligned(addr as *const u32) }
}

#[inline]
unsafe fn read_u64_unaligned(addr: u64) -> u64 {
    // SAFETY: Caller verified readable table bytes within ACPI/DTB structure bounds.
    unsafe { core::ptr::read_unaligned(addr as *const u64) }
}

fn verify_checksum(base: u64, len: usize) -> bool {
    if base == 0 || len == 0 || len > 0x0040_0000 {
        return false;
    }
    let mut sum = 0u8;
    let mut i = 0usize;
    while i < len {
        // SAFETY: Caller validated table length and base address.
        sum = sum.wrapping_add(unsafe { read_u8(base + i as u64) });
        i += 1;
    }
    sum == 0
}

fn parse_aml_slp_object(aml_base: u64, aml_len: usize, tag: &[u8; 4]) -> Option<(u16, u16)> {
    if aml_base == 0 || aml_len < 12 {
        return None;
    }
    let limit = aml_len.saturating_sub(8);
    let mut i = 0usize;
    while i < limit {
        // SAFETY: `i + 4 <= aml_len`.
        let b0 = unsafe { read_u8(aml_base + i as u64) };
        let b1 = unsafe { read_u8(aml_base + i as u64 + 1) };
        let b2 = unsafe { read_u8(aml_base + i as u64 + 2) };
        let b3 = unsafe { read_u8(aml_base + i as u64 + 3) };
        if [b0, b1, b2, b3] == *tag {
            let mut pos = i + 4;
            // PackageOp = 0x12
            if pos + 4 <= aml_len && unsafe { read_u8(aml_base + pos as u64) } == 0x12 {
                pos += 1;
                let lead = unsafe { read_u8(aml_base + pos as u64) };
                let pkg_len_bytes = if (lead & 0xC0) == 0 {
                    1usize
                } else {
                    ((lead >> 6) as usize) + 1
                };
                pos += pkg_len_bytes;
                if pos + 2 <= aml_len {
                    let num_elems = unsafe { read_u8(aml_base + pos as u64) };
                    pos += 1;
                    if num_elems >= 2 {
                        let (typa, step1) = decode_aml_int(aml_base, aml_len, pos)?;
                        pos += step1;
                        let (typb, _) = decode_aml_int(aml_base, aml_len, pos)?;
                        return Some((typa, typb));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn decode_aml_int(base: u64, len: usize, pos: usize) -> Option<(u16, usize)> {
    if pos >= len {
        return None;
    }
    // SAFETY: `pos < len` bounds checked above.
    let op = unsafe { read_u8(base + pos as u64) };
    match op {
        0x00 => Some((0, 1)), // ZeroOp
        0x01 => Some((1, 1)), // OneOp
        0x0A => {
            if pos + 1 >= len {
                return None;
            }
            // SAFETY: `pos + 1 < len`.
            let v = unsafe { read_u8(base + pos as u64 + 1) } as u16;
            Some((v & 0x07, 2))
        }
        0x0B => {
            if pos + 2 >= len {
                return None;
            }
            // SAFETY: `pos + 2 < len`.
            let v = unsafe { read_u16_unaligned(base + pos as u64 + 1) };
            Some((v & 0x07, 3))
        }
        v if v < 0x10 => Some((v as u16, 1)),
        _ => None,
    }
}

pub fn discover_acpi_power_plan(rsdp_phys: u64) -> AcpiPowerPlan {
    let mut plan = AcpiPowerPlan::empty();
    if rsdp_phys == 0 {
        return plan;
    }

    // Verify "RSD PTR " signature (8 bytes).
    let sig_lo = unsafe { read_u32_unaligned(rsdp_phys) };
    let sig_hi = unsafe { read_u32_unaligned(rsdp_phys + 4) };
    if sig_lo != u32::from_le_bytes(*b"RSD ") || sig_hi != u32::from_le_bytes(*b"PTR ") {
        return plan;
    }
    if !verify_checksum(rsdp_phys, 20) {
        return plan;
    }

    let rev = unsafe { read_u8(rsdp_phys + 15) };
    let rsdt_addr = unsafe { read_u32_unaligned(rsdp_phys + 16) } as u64;
    let mut xsdt_addr = 0u64;
    if rev >= 2 {
        let rsdp_len = unsafe { read_u32_unaligned(rsdp_phys + 20) } as usize;
        if rsdp_len >= 36 && rsdp_len <= 128 && verify_checksum(rsdp_phys, rsdp_len) {
            xsdt_addr = unsafe { read_u64_unaligned(rsdp_phys + 24) };
        }
    }

    let mut fadt_phys = 0u64;
    if xsdt_addr != 0 {
        let hdr_sig = unsafe { read_u32_unaligned(xsdt_addr) };
        let hdr_len = unsafe { read_u32_unaligned(xsdt_addr + 4) } as usize;
        if hdr_sig == u32::from_le_bytes(*b"XSDT")
            && hdr_len >= 36
            && hdr_len <= 0x10000
            && verify_checksum(xsdt_addr, hdr_len)
        {
            let count = (hdr_len - 36) / 8;
            let mut i = 0usize;
            while i < count {
                let tbl = unsafe { read_u64_unaligned(xsdt_addr + 36 + (i as u64) * 8) };
                if tbl != 0 && unsafe { read_u32_unaligned(tbl) } == u32::from_le_bytes(*b"FACP") {
                    fadt_phys = tbl;
                    break;
                }
                i += 1;
            }
        }
    }

    if fadt_phys == 0 && rsdt_addr != 0 {
        let hdr_sig = unsafe { read_u32_unaligned(rsdt_addr) };
        let hdr_len = unsafe { read_u32_unaligned(rsdt_addr + 4) } as usize;
        if hdr_sig == u32::from_le_bytes(*b"RSDT")
            && hdr_len >= 36
            && hdr_len <= 0x10000
            && verify_checksum(rsdt_addr, hdr_len)
        {
            let count = (hdr_len - 36) / 4;
            let mut i = 0usize;
            while i < count {
                let tbl = unsafe { read_u32_unaligned(rsdt_addr + 36 + (i as u64) * 4) } as u64;
                if tbl != 0 && unsafe { read_u32_unaligned(tbl) } == u32::from_le_bytes(*b"FACP") {
                    fadt_phys = tbl;
                    break;
                }
                i += 1;
            }
        }
    }

    if fadt_phys == 0 {
        return plan;
    }

    let fadt_len = unsafe { read_u32_unaligned(fadt_phys + 4) } as usize;
    if fadt_len < 116 || fadt_len > 0x10000 || !verify_checksum(fadt_phys, fadt_len) {
        return plan;
    }

    plan.valid = true;

    // PM1a_CNT_BLK / PM1b_CNT_BLK (prefer ACPI 2.0+ GAS if present and non-zero).
    let legacy_pm1a = unsafe { read_u32_unaligned(fadt_phys + 64) } as u64;
    let legacy_pm1b = unsafe { read_u32_unaligned(fadt_phys + 68) } as u64;
    plan.pm1a_cnt_blk = legacy_pm1a;
    plan.pm1a_space = 1;
    plan.pm1b_cnt_blk = legacy_pm1b;
    plan.pm1b_space = 1;

    if fadt_len >= 184 {
        let x_pm1a_space = unsafe { read_u8(fadt_phys + 172) };
        let x_pm1a_addr = unsafe { read_u64_unaligned(fadt_phys + 176) };
        if x_pm1a_addr != 0 && (x_pm1a_space == 0 || x_pm1a_space == 1) {
            plan.pm1a_space = x_pm1a_space;
            plan.pm1a_cnt_blk = x_pm1a_addr;
        }
    }
    if fadt_len >= 196 {
        let x_pm1b_space = unsafe { read_u8(fadt_phys + 184) };
        let x_pm1b_addr = unsafe { read_u64_unaligned(fadt_phys + 188) };
        if x_pm1b_addr != 0 && (x_pm1b_space == 0 || x_pm1b_space == 1) {
            plan.pm1b_space = x_pm1b_space;
            plan.pm1b_cnt_blk = x_pm1b_addr;
        }
    }

    // RESET_REG GAS (offset 116) & RESET_VALUE (offset 128) gated by FADT flag bit 10 (offset 112).
    let fadt_flags = unsafe { read_u32_unaligned(fadt_phys + 112) };
    if (fadt_flags & (1 << 10)) != 0 && fadt_len >= 129 {
        let r_space = unsafe { read_u8(fadt_phys + 116) };
        let r_addr = unsafe { read_u64_unaligned(fadt_phys + 120) };
        let r_val = unsafe { read_u8(fadt_phys + 128) };
        if r_addr != 0 && (r_space == 0 || r_space == 1) {
            plan.reset_valid = true;
            plan.reset_space = r_space;
            plan.reset_reg_addr = r_addr;
            plan.reset_value = r_val;
        }
    }

    // ACPI 5.1+ FADT ARM_BOOT_ARCH (offset 129, u16):
    // bit 0 = PSCI_COMPLIANT (0x0001), bit 1 = PSCI_USE_HVC (0x0002).
    if fadt_len >= 131 {
        plan.arm_boot_arch = unsafe { read_u16_unaligned(fadt_phys + 129) };
        plan.arm_boot_arch_valid = true;
    }

    // DSDT AML table (prefer X_DSDT at offset 140 if present).
    let mut dsdt_phys = unsafe { read_u32_unaligned(fadt_phys + 40) } as u64;
    if fadt_len >= 148 {
        let x_dsdt = unsafe { read_u64_unaligned(fadt_phys + 140) };
        if x_dsdt != 0 {
            dsdt_phys = x_dsdt;
        }
    }
    if dsdt_phys != 0 && unsafe { read_u32_unaligned(dsdt_phys) } == u32::from_le_bytes(*b"DSDT") {
        let dsdt_len = unsafe { read_u32_unaligned(dsdt_phys + 4) } as usize;
        if dsdt_len > 36 && dsdt_len <= 0x0040_0000 && verify_checksum(dsdt_phys, dsdt_len) {
            let aml_base = dsdt_phys + 36;
            let aml_len = dsdt_len - 36;
            if let Some((a, b)) = parse_aml_slp_object(aml_base, aml_len, b"_S5_") {
                plan.s5_valid = true;
                plan.slp_typa_s5 = a;
                plan.slp_typb_s5 = b;
            }
            if let Some((a, b)) = parse_aml_slp_object(aml_base, aml_len, b"_S3_") {
                plan.s3_valid = true;
                plan.slp_typa_s3 = a;
                plan.slp_typb_s3 = b;
            }
        }
    }

    plan
}

pub fn discover_psci_conduit(rsdp_or_dtb_phys: u64) -> u8 {
    if rsdp_or_dtb_phys == 0 {
        return PSCI_CONDUIT_SMC; // Default to SMC on physical ARM hardware (fallback tries HVC)
    }
    // 1. Prefer ACPI FADT ARM_BOOT_ARCH (PSCI_USE_HVC bit) when an ACPI RSDP is supplied.
    let acpi_plan = discover_acpi_power_plan(rsdp_or_dtb_phys);
    if acpi_plan.valid && acpi_plan.arm_boot_arch_valid {
        return if (acpi_plan.arm_boot_arch & ARM_BOOT_ARCH_PSCI_USE_HVC) != 0 {
            PSCI_CONDUIT_HVC
        } else {
            PSCI_CONDUIT_SMC
        };
    }
    // 2. Otherwise inspect Flattened Device Tree magic 0xD00DFEED for PSCI method ("smc" vs "hvc").
    let be_magic = u32::from_be(unsafe { read_u32_unaligned(rsdp_or_dtb_phys) });
    if be_magic != 0xD00D_FEED {
        return PSCI_CONDUIT_SMC;
    }
    let total_size = u32::from_be(unsafe { read_u32_unaligned(rsdp_or_dtb_phys + 4) }) as usize;
    if total_size < 40 || total_size > 0x0040_0000 {
        return PSCI_CONDUIT_SMC;
    }
    let off_dt_struct = u32::from_be(unsafe { read_u32_unaligned(rsdp_or_dtb_phys + 8) }) as usize;
    let size_dt_struct = u32::from_be(unsafe { read_u32_unaligned(rsdp_or_dtb_phys + 36) }) as usize;
    if off_dt_struct.saturating_add(size_dt_struct) > total_size {
        return PSCI_CONDUIT_SMC;
    }
    // Scan DTB struct section cleanly for ASCII "smc\0" vs "hvc\0" near "psci".
    let start = rsdp_or_dtb_phys + off_dt_struct as u64;
    let end_off = size_dt_struct.saturating_sub(4);
    let mut found_psci = false;
    let mut i = 0usize;
    while i < end_off {
        let w = unsafe { read_u32_unaligned(start + i as u64) };
        if w == u32::from_le_bytes(*b"psci") {
            found_psci = true;
        }
        if found_psci {
            let b0 = unsafe { read_u8(start + i as u64) };
            let b1 = unsafe { read_u8(start + i as u64 + 1) };
            let b2 = unsafe { read_u8(start + i as u64 + 2) };
            let b3 = unsafe { read_u8(start + i as u64 + 3) };
            if [b0, b1, b2, b3] == *b"smc\0" {
                return PSCI_CONDUIT_SMC;
            }
            if [b0, b1, b2, b3] == *b"hvc\0" {
                return PSCI_CONDUIT_HVC;
            }
        }
        i += 1;
    }
    PSCI_CONDUIT_SMC
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn x86_outb(port: u16, val: u8) {
    // SAFETY: Caller explicitly triggered hardware power transition on x86_64.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") val,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn x86_outw(port: u16, val: u16) {
    // SAFETY: Caller explicitly triggered ACPI/virtual power port transition on x86_64.
    unsafe {
        core::arch::asm!(
            "out dx, ax",
            in("dx") port,
            in("ax") val,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn x86_inb(port: u16) -> u8 {
    let val: u8;
    // SAFETY: Caller probes keyboard/system controller port status cleanly.
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            out("al") val,
            options(nomem, nostack, preserves_flags),
        );
    }
    val
}

#[cfg(target_arch = "x86_64")]
fn x86_write_pm1_cnt(addr_space: u8, addr: u64, slp_typ: u16) {
    if addr == 0 {
        return;
    }
    let slp_en: u16 = 1u16 << 13;
    let val = ((slp_typ & 0x07) << 10) | slp_en;
    if addr_space == 1 {
        // SAFETY: ACPI FADT Port I/O `PM1a_CNT_BLK` / `PM1b_CNT_BLK`.
        unsafe { x86_outw(addr as u16, val) };
    } else if addr_space == 0 {
        // SAFETY: ACPI FADT MMIO `X_PM1a_CNT_BLK` / `X_PM1b_CNT_BLK`.
        unsafe { core::ptr::write_volatile(addr as *mut u16, val) };
    }
}

#[cfg(target_arch = "x86_64")]
fn execute_arch_power_transition(action: PowerAction, st: &PowerDriverState) -> i32 {
    // Flush processor write-back caches cleanly before platform power state change.
    // SAFETY: All drivers already flushed DMA/caches via `on_power_state_change`.
    unsafe { core::arch::asm!("wbinvd", options(nomem, nostack, preserves_flags)) };

    match action {
        PowerAction::PowerOff => {
            if st.acpi.valid && st.acpi.s5_valid && st.acpi.pm1a_cnt_blk != 0 {
                x86_write_pm1_cnt(st.acpi.pm1a_space, st.acpi.pm1a_cnt_blk, st.acpi.slp_typa_s5);
                if st.acpi.pm1b_cnt_blk != 0 {
                    x86_write_pm1_cnt(
                        st.acpi.pm1b_space,
                        st.acpi.pm1b_cnt_blk,
                        st.acpi.slp_typb_s5,
                    );
                }
            }
            // Virtual/legacy fallbacks (QEMU Q35/PIIX4 `0x604`, Bochs `0xB004`, VBox `0x4004`).
            // SAFETY: Standard platform shutdown I/O ports after ACPI S5 fallback.
            unsafe {
                x86_outw(0x0604, 0x2000);
                x86_outw(0xB004, 0x2000);
                x86_outw(0x4004, 0x3400);
                core::arch::asm!("cli; hlt", options(nomem, nostack, preserves_flags));
            }
            AbiStatus::Ok as i32
        }
        PowerAction::Sleep => {
            if st.acpi.valid && st.acpi.s3_valid && st.acpi.pm1a_cnt_blk != 0 {
                x86_write_pm1_cnt(st.acpi.pm1a_space, st.acpi.pm1a_cnt_blk, st.acpi.slp_typa_s3);
                if st.acpi.pm1b_cnt_blk != 0 {
                    x86_write_pm1_cnt(
                        st.acpi.pm1b_space,
                        st.acpi.pm1b_cnt_blk,
                        st.acpi.slp_typb_s3,
                    );
                }
            }
            // SAFETY: Enter halted suspend state until wake interrupt.
            unsafe { core::arch::asm!("hlt", options(nomem, nostack, preserves_flags)) };
            AbiStatus::Ok as i32
        }
        PowerAction::Restart => {
            // SAFETY: Interrupts off during hardware reset sequence.
            unsafe { core::arch::asm!("cli", options(nomem, nostack, preserves_flags)) };
            if st.acpi.valid && st.acpi.reset_valid && st.acpi.reset_reg_addr != 0 {
                if st.acpi.reset_space == 1 {
                    // SAFETY: ACPI FADT Port I/O `RESET_REG`.
                    unsafe { x86_outb(st.acpi.reset_reg_addr as u16, st.acpi.reset_value) };
                } else if st.acpi.reset_space == 0 {
                    // SAFETY: ACPI FADT MMIO `RESET_REG`.
                    unsafe {
                        core::ptr::write_volatile(
                            st.acpi.reset_reg_addr as *mut u8,
                            st.acpi.reset_value,
                        );
                    }
                }
            }
            // Safe legacy fallbacks: PCI Reset Control (`0xCF9`) then i8042 keyboard reset (`0x64`).
            // SAFETY: Standard PCI Reset Control (`0xCF9`) hard-reset pulse.
            unsafe {
                x86_outb(0x0CF9, 0x02);
                x86_outb(0x0CF9, 0x06);
            }
            let mut spins = 0u32;
            while spins < 4096 {
                // SAFETY: Polling i8042 status port (`0x64`) input-buffer-full bit 1.
                if (unsafe { x86_inb(0x0064) } & 0x02) == 0 {
                    break;
                }
                spins += 1;
            }
            // SAFETY: Standard i8042 System Reset command `0xFE`.
            unsafe {
                x86_outb(0x0064, 0xFE);
                core::arch::asm!("hlt", options(nomem, nostack, preserves_flags));
            }
            AbiStatus::Ok as i32
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn psci_call_smc(fn_id: u64, arg0: u64, arg1: u64, arg2: u64) -> i64 {
    let mut r0 = fn_id;
    // SAFETY: ARM SMC Calling Convention (`SMC #0`) for PSCI v0.2+ on physical ARM silicon.
    // `.arch_extension sec` enables EL3 secure-monitor `smc` encoding on `aarch64-unknown-none`.
    unsafe {
        core::arch::asm!(
            ".arch_extension sec\n smc #0",
            inout("x0") r0,
            in("x1") arg0,
            in("x2") arg1,
            in("x3") arg2,
            options(nomem, nostack),
        );
    }
    r0 as i64
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn psci_call_hvc(fn_id: u64, arg0: u64, arg1: u64, arg2: u64) -> i64 {
    let mut r0 = fn_id;
    // SAFETY: ARM SMC Calling Convention (`HVC #0`) for PSCI v0.2+ under hypervisors / QEMU VMs.
    unsafe {
        core::arch::asm!(
            "hvc #0",
            inout("x0") r0,
            in("x1") arg0,
            in("x2") arg1,
            in("x3") arg2,
            options(nomem, nostack),
        );
    }
    r0 as i64
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn psci_call(conduit: u8, fn_id: u64, arg0: u64, arg1: u64, arg2: u64) -> i64 {
    if conduit == PSCI_CONDUIT_HVC {
        // SAFETY: Caller selected hypervisor `HVC #0` PSCI conduit.
        unsafe { psci_call_hvc(fn_id, arg0, arg1, arg2) }
    } else {
        // SAFETY: Caller selected bare-metal `SMC #0` PSCI conduit.
        unsafe { psci_call_smc(fn_id, arg0, arg1, arg2) }
    }
}

#[cfg(target_arch = "aarch64")]
fn execute_arch_power_transition(action: PowerAction, st: &PowerDriverState) -> i32 {
    // SAFETY: ARMv8 Data Synchronization Barrier before PSCI firmware transition.
    unsafe { core::arch::asm!("dsb sy; isb", options(nomem, nostack, preserves_flags)) };
    let primary = if st.psci_conduit == PSCI_CONDUIT_HVC {
        PSCI_CONDUIT_HVC
    } else {
        PSCI_CONDUIT_SMC
    };
    let fallback = if primary == PSCI_CONDUIT_HVC {
        PSCI_CONDUIT_SMC
    } else {
        PSCI_CONDUIT_HVC
    };
    let fn_id = match action {
        PowerAction::PowerOff => PSCI_SYSTEM_OFF,
        PowerAction::Restart => PSCI_SYSTEM_RESET,
        PowerAction::Sleep => PSCI_SYSTEM_SUSPEND,
    };
    // SAFETY: Invoke dynamically selected PSCI conduit (`HVC #0` or `SMC #0`).
    let rc = unsafe { psci_call(primary, fn_id, 0, 0, 0) };
    // Automatic fallback if primary conduit returns an error (or returns at all for Off/Reset).
    let needs_fallback = match action {
        PowerAction::Sleep => rc < 0,
        PowerAction::PowerOff | PowerAction::Restart => true,
    };
    if needs_fallback {
        // SAFETY: Retry via alternate PSCI conduit (`SMC #0` <-> `HVC #0`).
        let _ = unsafe { psci_call(fallback, fn_id, 0, 0, 0) };
    }
    // SAFETY: Enter low-power wait-for-interrupt if firmware/emulator returns from PSCI.
    unsafe { core::arch::asm!("wfi", options(nomem, nostack, preserves_flags)) };
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "riscv64")]
fn execute_arch_power_transition(action: PowerAction, _st: &PowerDriverState) -> i32 {
    let reset_type: u64 = match action {
        PowerAction::PowerOff | PowerAction::Sleep => 0, // SBI_SRST_RESET_TYPE_SHUTDOWN
        PowerAction::Restart => 1,                       // SBI_SRST_RESET_TYPE_COLD_REBOOT
    };
    // SAFETY: RISC-V SBI SRST extension (`EID = 0x53525354`, `FID = 0`).
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") 0x5352_5354u64,
            in("a6") 0u64,
            in("a0") reset_type,
            in("a1") 0u64,
            options(nomem, nostack),
        );
        core::arch::asm!("wfi", options(nomem, nostack, preserves_flags));
    }
    AbiStatus::Ok as i32
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
fn execute_arch_power_transition(_action: PowerAction, _st: &PowerDriverState) -> i32 {
    AbiStatus::Ok as i32
}

pub fn init_platform_power(rsdp_or_dtb_phys: u64, ops: &mut PowerDeviceOps) {
    // SAFETY: Single coordinator initializes `POWER_STATE` and populates `PowerDeviceOps`.
    let st = unsafe { &mut *POWER_STATE.0.get() };
    if rsdp_or_dtb_phys != 0 {
        st.rsdp_or_dtb_phys = rsdp_or_dtb_phys;
        #[cfg(target_arch = "x86_64")]
        {
            st.acpi = discover_acpi_power_plan(rsdp_or_dtb_phys);
            ops.acpi_rsdp_phys = rsdp_or_dtb_phys;
            ops.pm1a_cnt_blk = st.acpi.pm1a_cnt_blk;
            ops.pm1b_cnt_blk = st.acpi.pm1b_cnt_blk;
            ops.reset_reg_addr = st.acpi.reset_reg_addr;
            ops.slp_typ_s5 = st.acpi.slp_typa_s5;
            ops.slp_typ_s3 = st.acpi.slp_typa_s3;
            ops.slp_typ_valid = ((st.acpi.s5_valid as u8) & 1)
                | (((st.acpi.s3_valid as u8) & 1) << 1)
                | (((st.acpi.reset_valid as u8) & 1) << 2);
            ops.reset_addr_space = st.acpi.reset_space;
            ops.reset_value = st.acpi.reset_value;
            ops.flags = if st.acpi.valid {
                POWER_FLAG_ACPI_READY | POWER_FLAG_FALLBACK_READY
            } else {
                POWER_FLAG_FALLBACK_READY
            };
        }
        #[cfg(target_arch = "aarch64")]
        {
            st.acpi = discover_acpi_power_plan(rsdp_or_dtb_phys);
            st.psci_conduit = if st.acpi.valid && st.acpi.arm_boot_arch_valid {
                if (st.acpi.arm_boot_arch & ARM_BOOT_ARCH_PSCI_USE_HVC) != 0 {
                    PSCI_CONDUIT_HVC
                } else {
                    PSCI_CONDUIT_SMC
                }
            } else {
                discover_psci_conduit(rsdp_or_dtb_phys)
            };
            ops.acpi_rsdp_phys = rsdp_or_dtb_phys;
            ops.psci_conduit = st.psci_conduit;
            ops.flags = if st.acpi.valid {
                POWER_FLAG_ACPI_READY | POWER_FLAG_PSCI_READY | POWER_FLAG_FALLBACK_READY
            } else {
                POWER_FLAG_PSCI_READY | POWER_FLAG_FALLBACK_READY
            };
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            ops.acpi_rsdp_phys = rsdp_or_dtb_phys;
            ops.psci_conduit = 3;
            ops.flags = POWER_FLAG_FALLBACK_READY;
        }
    } else {
        ops.flags |= POWER_FLAG_FALLBACK_READY;
    }
    ops.abi_version = ABANTO_ABI_VERSION;
    ops.struct_size = core::mem::size_of::<PowerDeviceOps>() as u32;
    ops.supported_actions = PowerActionFlags::ALL;
    POWER_OPS_READY.store(true, Ordering::Release);
}

pub fn execute_power_action(
    action: PowerAction,
    rsdp_or_dtb_phys: u64,
    flags: u32,
    notify_all_drivers: fn(u32, u32) -> u32,
    ops: &mut PowerDeviceOps,
) -> i32 {
    let target_state = action.target_state() as u32;

    if rsdp_or_dtb_phys != 0 {
        init_platform_power(rsdp_or_dtb_phys, ops);
    }

    let notified = notify_all_drivers(action as u32, target_state);
    core::sync::atomic::fence(Ordering::SeqCst);

    // SAFETY: Unified power transition serialized by coordinator.
    let st = unsafe { &mut *POWER_STATE.0.get() };
    st.last_action = action as u32;
    st.current_state = target_state;
    st.drivers_notified = notified;
    POWER_TRANSITION_COUNT.fetch_add(1, Ordering::AcqRel);

    if (flags & POWER_FLAG_PREPARE_ONLY) != 0 {
        return AbiStatus::Ok as i32;
    }

    execute_arch_power_transition(action, st)
}

#[no_mangle]
pub extern "C" fn power_driver_on_state_change(
    _ctx: *mut c_void,
    _driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    // SAFETY: Power subsystem records target state and issues full memory fence.
    let st = unsafe { &mut *POWER_STATE.0.get() };
    st.last_action = action;
    st.current_state = target_state;
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}
