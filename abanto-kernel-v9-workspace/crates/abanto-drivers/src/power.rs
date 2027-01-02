//! Unified Architecture-Neutral Power Management Driver (`PowerDeviceOps`).
//!
//! Contains zero inline assembly: all low-level firmware/hardware conduits are
//! delegated to `crate::platform_conduit`. Execution priority is strictly
//! data-driven across x86_64, AArch64, and RISC-V:
//!   1. UEFI Runtime Services `ResetSystem` (when registered)
//!   2. ACPI Generic Address Structure (GAS: MMIO, System I/O, PCI Config ECAM)
//!   3. Architecture firmware conduit fallback (PSCI SMC/HVC, SBI SRST, legacy x86)

use crate::platform_conduit::{
    self, GasRegister, GAS_SPACE_PCI_CONFIG, GAS_SPACE_SYSTEM_IO, GAS_SPACE_SYSTEM_MEMORY,
    PSCI_CONDUIT_HVC, PSCI_CONDUIT_SMC,
};
use abanto_abi::{
    AbiStatus, PowerAction, PowerActionFlags, PowerDeviceOps, PowerState, ABANTO_ABI_VERSION,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const POWER_FLAG_ACPI_READY: u32 = 1 << 0;
pub const POWER_FLAG_PSCI_READY: u32 = 1 << 1;
pub const POWER_FLAG_FALLBACK_READY: u32 = 1 << 2;
pub const POWER_FLAG_UEFI_READY: u32 = 1 << 3;
pub const POWER_FLAG_PREPARE_ONLY: u32 = 1 << 31;

pub const ARM_BOOT_ARCH_PSCI_COMPLIANT: u16 = 1 << 0;
pub const ARM_BOOT_ARCH_PSCI_USE_HVC: u16 = 1 << 1;

#[derive(Clone, Copy)]
pub struct AcpiPowerPlan {
    pub valid: bool,
    pub s5_valid: bool,
    pub s3_valid: bool,
    pub reset_valid: bool,
    pub arm_boot_arch_valid: bool,
    pub reset_value: u8,
    pub arm_boot_arch: u16,
    pub slp_typa_s5: u16,
    pub slp_typb_s5: u16,
    pub slp_typa_s3: u16,
    pub slp_typb_s3: u16,
    pub ecam_base: u64,
    pub facs_phys: u64,
    pub pm1a_cnt: GasRegister,
    pub pm1b_cnt: GasRegister,
    pub reset_reg: GasRegister,
}

impl AcpiPowerPlan {
    pub const fn empty() -> Self {
        Self {
            valid: false,
            s5_valid: false,
            s3_valid: false,
            reset_valid: false,
            arm_boot_arch_valid: false,
            reset_value: 0,
            arm_boot_arch: 0,
            slp_typa_s5: 0,
            slp_typb_s5: 0,
            slp_typa_s3: 0,
            slp_typb_s3: 0,
            ecam_base: 0,
            facs_phys: 0,
            pm1a_cnt: GasRegister::empty(),
            pm1b_cnt: GasRegister::empty(),
            reset_reg: GasRegister::empty(),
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

#[inline]
fn is_supported_gas_space(space_id: u8) -> bool {
    space_id == GAS_SPACE_SYSTEM_MEMORY
        || space_id == GAS_SPACE_SYSTEM_IO
        || space_id == GAS_SPACE_PCI_CONFIG
}

#[inline]
unsafe fn read_gas(base: u64) -> GasRegister {
    // SAFETY: Caller verified 12-byte ACPI GAS structure lies within table bounds.
    unsafe {
        GasRegister {
            space_id: read_u8(base),
            bit_width: read_u8(base + 1),
            bit_offset: read_u8(base + 2),
            access_size: read_u8(base + 3),
            address: read_u64_unaligned(base + 4),
        }
    }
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
        0x00 => Some((0, 1)),
        0x01 => Some((1, 1)),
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

const MAX_ACPI_SSDTS: usize = 16;

fn inspect_acpi_sdt(
    tbl: u64,
    fadt_out: &mut u64,
    ecam_out: &mut u64,
    ssdts: &mut [u64; MAX_ACPI_SSDTS],
    ssdt_count: &mut usize,
) {
    if tbl == 0 {
        return;
    }
    // SAFETY: Caller read table physical pointer from checksummed XSDT/RSDT.
    let sig = unsafe { read_u32_unaligned(tbl) };
    if *fadt_out == 0 && sig == u32::from_le_bytes(*b"FACP") {
        *fadt_out = tbl;
    } else if *ecam_out == 0 && sig == u32::from_le_bytes(*b"MCFG") {
        let len = unsafe { read_u32_unaligned(tbl + 4) } as usize;
        if len >= 60 && len <= 0x10000 && verify_checksum(tbl, len) {
            let base = unsafe { read_u64_unaligned(tbl + 44) };
            if base != 0 {
                *ecam_out = base;
            }
        }
    } else if sig == u32::from_le_bytes(*b"SSDT") && *ssdt_count < MAX_ACPI_SSDTS {
        ssdts[*ssdt_count] = tbl;
        *ssdt_count += 1;
    }
}

fn scan_aml_table_for_sleep(tbl_phys: u64, expected_sig: &[u8; 4], plan: &mut AcpiPowerPlan) {
    if tbl_phys == 0 {
        return;
    }
    // SAFETY: Table physical address came from checksummed FADT/XSDT/RSDT.
    if unsafe { read_u32_unaligned(tbl_phys) } != u32::from_le_bytes(*expected_sig) {
        return;
    }
    let tbl_len = unsafe { read_u32_unaligned(tbl_phys + 4) } as usize;
    if tbl_len <= 36 || tbl_len > 0x0040_0000 || !verify_checksum(tbl_phys, tbl_len) {
        return;
    }
    let aml_base = tbl_phys + 36;
    let aml_len = tbl_len - 36;
    if !plan.s5_valid {
        if let Some((a, b)) = parse_aml_slp_object(aml_base, aml_len, b"_S5_") {
            plan.s5_valid = true;
            plan.slp_typa_s5 = a;
            plan.slp_typb_s5 = b;
        }
    }
    if !plan.s3_valid {
        if let Some((a, b)) = parse_aml_slp_object(aml_base, aml_len, b"_S3_") {
            plan.s3_valid = true;
            plan.slp_typa_s3 = a;
            plan.slp_typb_s3 = b;
        }
    }
}

/// Programs ACPI FACS `FIRMWARE_WAKING_VECTOR` (offset 12) and `X_FIRMWARE_WAKING_VECTOR` (offset 24).
fn program_facs_waking_vector(facs_phys: u64, wake_addr: u64) -> bool {
    if facs_phys == 0 {
        return false;
    }
    // SAFETY: `facs_phys` validated from FADT FIRMWARE_CTRL / X_FIRMWARE_CTRL.
    if unsafe { read_u32_unaligned(facs_phys) } != u32::from_le_bytes(*b"FACS") {
        return false;
    }
    let facs_len = unsafe { read_u32_unaligned(facs_phys + 4) } as usize;
    if facs_len < 32 {
        return false;
    }
    unsafe {
        if wake_addr <= 0x000F_FFFF {
            core::ptr::write_unaligned((facs_phys + 12) as *mut u32, wake_addr as u32);
        } else {
            core::ptr::write_unaligned((facs_phys + 12) as *mut u32, 0u32);
        }
        core::ptr::write_unaligned((facs_phys + 24) as *mut u64, wake_addr);
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    true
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
    let xsdt_addr = if rev >= 2 {
        let rsdp_len = unsafe { read_u32_unaligned(rsdp_phys + 20) } as usize;
        if rsdp_len >= 36 && rsdp_len <= 128 && verify_checksum(rsdp_phys, rsdp_len) {
            unsafe { read_u64_unaligned(rsdp_phys + 24) }
        } else {
            0
        }
    } else {
        0
    };

    let mut fadt_phys = 0u64;
    let mut ecam_base = 0u64;
    let mut ssdts = [0u64; MAX_ACPI_SSDTS];
    let mut ssdt_count = 0usize;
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
                inspect_acpi_sdt(tbl, &mut fadt_phys, &mut ecam_base, &mut ssdts, &mut ssdt_count);
                i += 1;
            }
        }
    }

    if (fadt_phys == 0 || ecam_base == 0 || ssdt_count == 0) && rsdt_addr != 0 {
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
                inspect_acpi_sdt(tbl, &mut fadt_phys, &mut ecam_base, &mut ssdts, &mut ssdt_count);
                i += 1;
            }
        }
    }

    plan.ecam_base = ecam_base;
    if fadt_phys == 0 {
        return plan;
    }

    let fadt_len = unsafe { read_u32_unaligned(fadt_phys + 4) } as usize;
    if fadt_len < 116 || fadt_len > 0x10000 || !verify_checksum(fadt_phys, fadt_len) {
        return plan;
    }

    plan.valid = true;

    // PM1a_CNT_BLK / PM1b_CNT_BLK (prefer ACPI 2.0+ GAS descriptors when valid).
    let legacy_pm1a = unsafe { read_u32_unaligned(fadt_phys + 64) } as u64;
    let legacy_pm1b = unsafe { read_u32_unaligned(fadt_phys + 68) } as u64;
    plan.pm1a_cnt = GasRegister::from_legacy_io(legacy_pm1a, 16);
    plan.pm1b_cnt = GasRegister::from_legacy_io(legacy_pm1b, 16);

    if fadt_len >= 184 {
        let x_pm1a = unsafe { read_gas(fadt_phys + 172) };
        if x_pm1a.is_valid() && is_supported_gas_space(x_pm1a.space_id) {
            plan.pm1a_cnt = x_pm1a;
        }
    }
    if fadt_len >= 196 {
        let x_pm1b = unsafe { read_gas(fadt_phys + 184) };
        if x_pm1b.is_valid() && is_supported_gas_space(x_pm1b.space_id) {
            plan.pm1b_cnt = x_pm1b;
        }
    }

    // RESET_REG GAS (offset 116) & RESET_VALUE (offset 128) gated by FADT flag bit 10 (offset 112).
    let fadt_flags = unsafe { read_u32_unaligned(fadt_phys + 112) };
    if (fadt_flags & (1 << 10)) != 0 && fadt_len >= 129 {
        let r_gas = unsafe { read_gas(fadt_phys + 116) };
        let r_val = unsafe { read_u8(fadt_phys + 128) };
        if r_gas.is_valid() && is_supported_gas_space(r_gas.space_id) {
            plan.reset_valid = true;
            plan.reset_reg = r_gas;
            plan.reset_value = r_val;
        }
    }

    // ACPI 5.1+ FADT ARM_BOOT_ARCH (offset 129, u16):
    // bit 0 = PSCI_COMPLIANT (0x0001), bit 1 = PSCI_USE_HVC (0x0002).
    if fadt_len >= 131 {
        plan.arm_boot_arch = unsafe { read_u16_unaligned(fadt_phys + 129) };
        plan.arm_boot_arch_valid = true;
    }

    // FACS table pointer (ACPI spec: X_FIRMWARE_CTRL at offset 132, FIRMWARE_CTRL at offset 36).
    let facs_phys = if fadt_len >= 140 {
        let x_facs = unsafe { read_u64_unaligned(fadt_phys + 132) };
        if x_facs != 0 {
            x_facs
        } else {
            (unsafe { read_u32_unaligned(fadt_phys + 36) }) as u64
        }
    } else {
        (unsafe { read_u32_unaligned(fadt_phys + 36) }) as u64
    };
    if facs_phys != 0 && unsafe { read_u32_unaligned(facs_phys) } == u32::from_le_bytes(*b"FACS") {
        plan.facs_phys = facs_phys;
    }

    // DSDT AML table (prefer X_DSDT at offset 140 if present).
    let dsdt_phys = if fadt_len >= 148 {
        let x_dsdt = unsafe { read_u64_unaligned(fadt_phys + 140) };
        if x_dsdt != 0 {
            x_dsdt
        } else {
            (unsafe { read_u32_unaligned(fadt_phys + 40) }) as u64
        }
    } else {
        (unsafe { read_u32_unaligned(fadt_phys + 40) }) as u64
    };

    scan_aml_table_for_sleep(dsdt_phys, b"DSDT", &mut plan);

    // Scan all discovered SSDT tables as well (many OEMs define _S3_/_S5_ in SSDTs).
    let mut s_idx = 0usize;
    while s_idx < ssdt_count && (!plan.s5_valid || !plan.s3_valid) {
        scan_aml_table_for_sleep(ssdts[s_idx], b"SSDT", &mut plan);
        s_idx += 1;
    }

    plan
}

fn select_psci_conduit_from_acpi(plan: &AcpiPowerPlan) -> Option<u8> {
    if plan.valid && plan.arm_boot_arch_valid {
        if (plan.arm_boot_arch & ARM_BOOT_ARCH_PSCI_USE_HVC) != 0 {
            return Some(PSCI_CONDUIT_HVC);
        }
        return Some(PSCI_CONDUIT_SMC);
    }
    None
}

pub fn discover_psci_conduit(rsdp_or_dtb_phys: u64) -> u8 {
    if rsdp_or_dtb_phys == 0 {
        return PSCI_CONDUIT_SMC;
    }
    // 1. Prefer ACPI FADT ARM_BOOT_ARCH (PSCI_USE_HVC bit) when an ACPI RSDP is supplied.
    let acpi_plan = discover_acpi_power_plan(rsdp_or_dtb_phys);
    if let Some(conduit) = select_psci_conduit_from_acpi(&acpi_plan) {
        return conduit;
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

fn spin_briefly() {
    let mut i = 0u32;
    while i < 4096 {
        core::hint::spin_loop();
        i += 1;
    }
}

fn try_acpi_gas_transition(action: PowerAction, plan: &AcpiPowerPlan) -> bool {
    if !plan.valid {
        return false;
    }
    let ecam = plan.ecam_base;
    match action {
        PowerAction::PowerOff => {
            if !plan.s5_valid || !plan.pm1a_cnt.is_valid() {
                return false;
            }
            let val_a = (((plan.slp_typa_s5 & 0x07) << 10) | (1u16 << 13)) as u64;
            let ok_a = platform_conduit::write_gas_register(&plan.pm1a_cnt, val_a, 2, ecam);
            if plan.pm1b_cnt.is_valid() {
                let val_b = (((plan.slp_typb_s5 & 0x07) << 10) | (1u16 << 13)) as u64;
                let _ = platform_conduit::write_gas_register(&plan.pm1b_cnt, val_b, 2, ecam);
            }
            if ok_a {
                spin_briefly();
            }
            ok_a
        }
        PowerAction::Sleep => {
            if !plan.s3_valid || !plan.pm1a_cnt.is_valid() {
                return false;
            }
            if plan.facs_phys != 0 {
                let wake_vec = platform_conduit::default_resume_vector();
                let _ = program_facs_waking_vector(plan.facs_phys, wake_vec);
            }
            let val_a = (((plan.slp_typa_s3 & 0x07) << 10) | (1u16 << 13)) as u64;
            let ok_a = platform_conduit::write_gas_register(&plan.pm1a_cnt, val_a, 2, ecam);
            if plan.pm1b_cnt.is_valid() {
                let val_b = (((plan.slp_typb_s3 & 0x07) << 10) | (1u16 << 13)) as u64;
                let _ = platform_conduit::write_gas_register(&plan.pm1b_cnt, val_b, 2, ecam);
            }
            if ok_a {
                platform_conduit::cpu_wait_low_power(false);
                return true;
            }
            false
        }
        PowerAction::Restart => {
            if !plan.reset_valid || !plan.reset_reg.is_valid() {
                return false;
            }
            let ok = platform_conduit::write_gas_register(
                &plan.reset_reg,
                plan.reset_value as u64,
                1,
                ecam,
            );
            if ok {
                spin_briefly();
            }
            ok
        }
    }
}

fn execute_platform_power_transition(
    action: PowerAction,
    st: &PowerDriverState,
    uefi_reset_override: u64,
) -> i32 {
    // Prepare CPU caches and memory barriers cleanly before entering firmware/hardware.
    platform_conduit::cpu_prepare_power_transition();

    // 1. Primary Universal Path: UEFI Runtime Services `ResetSystem`.
    if platform_conduit::try_uefi_reset(action, uefi_reset_override) {
        return AbiStatus::Ok as i32;
    }

    // 2. Secondary Universal Path: Data-Driven ACPI Generic Address Structure (GAS).
    let acpi_dispatched = try_acpi_gas_transition(action, &st.acpi);
    if action == PowerAction::Sleep && acpi_dispatched {
        return AbiStatus::Ok as i32;
    }

    // 3. Architecture Firmware Conduit Fallback (PSCI SMC/HVC, SBI SRST, legacy x86).
    platform_conduit::execute_fallback_conduit(action, st.psci_conduit);
    AbiStatus::Ok as i32
}

pub fn init_platform_power(rsdp_or_dtb_phys: u64, ops: &mut PowerDeviceOps) {
    // SAFETY: Single coordinator initializes `POWER_STATE` and populates `PowerDeviceOps`.
    let st = unsafe { &mut *POWER_STATE.0.get() };
    let mut ready_flags = POWER_FLAG_FALLBACK_READY;

    if platform_conduit::has_uefi_reset_system(ops._reserved[0]) {
        ready_flags |= POWER_FLAG_UEFI_READY;
    }

    if rsdp_or_dtb_phys != 0 {
        st.rsdp_or_dtb_phys = rsdp_or_dtb_phys;
        st.acpi = discover_acpi_power_plan(rsdp_or_dtb_phys);
        if st.acpi.ecam_base != 0 {
            platform_conduit::register_ecam_base(st.acpi.ecam_base);
        }

        ops.acpi_rsdp_phys = rsdp_or_dtb_phys;
        if st.acpi.valid {
            ops.pm1a_cnt_blk = st.acpi.pm1a_cnt.address;
            ops.pm1b_cnt_blk = st.acpi.pm1b_cnt.address;
            ops.reset_reg_addr = st.acpi.reset_reg.address;
            ops.slp_typ_s5 = st.acpi.slp_typa_s5;
            ops.slp_typ_s3 = st.acpi.slp_typa_s3;
            ops.slp_typ_valid = ((st.acpi.s5_valid as u8) & 1)
                | (((st.acpi.s3_valid as u8) & 1) << 1)
                | (((st.acpi.reset_valid as u8) & 1) << 2);
            ops.reset_addr_space = st.acpi.reset_reg.space_id;
            ops.reset_value = st.acpi.reset_value;
            ready_flags |= POWER_FLAG_ACPI_READY;
        }

        #[cfg(target_arch = "aarch64")]
        {
            st.psci_conduit = select_psci_conduit_from_acpi(&st.acpi)
                .unwrap_or_else(|| discover_psci_conduit(rsdp_or_dtb_phys));
            ops.psci_conduit = st.psci_conduit;
            ready_flags |= POWER_FLAG_PSCI_READY;
        }
        #[cfg(target_arch = "riscv64")]
        {
            ops.psci_conduit = 3; // SBI SRST
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
        {
            ops.psci_conduit = 0;
        }
    }

    ops.flags = ready_flags;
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

    execute_platform_power_transition(action, st, ops._reserved[0])
}

fn power_driver_on_state_change_impl(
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn power_driver_on_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    power_driver_on_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn power_driver_on_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    power_driver_on_state_change_impl(ctx, driver_id, action, target_state)
}
