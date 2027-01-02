//! Isolated Platform Firmware & Hardware Conduit Layer (`#![no_std]`).
//!
//! All architecture-specific instructions are confined to this single module so
//! driver logic (`power.rs`, `lib.rs`, device drivers) contains zero fragile
//! inline assembly or compiler-dependent assembler extensions:
//!   1. Primary universal path: UEFI Runtime Services `ResetSystem` and
//!      data-driven ACPI Generic Address Structure (GAS) writes supporting
//!      System Memory (MMIO), System I/O, and PCI Config Space (via ECAM).
//!   2. AArch64 PSCI fallback: encodes the secure monitor call as raw opcode
//!      `.inst 0xd4000003` alongside `hvc #0` (zero compiler-specific target
//!      extension directives).
//!   3. RISC-V SBI fallback: standard SBI SRST (`eid = 0x53525354`, `fid = 0`).
//!   4. x86_64 legacy/hypervisor fallback: only used when UEFI and ACPI GAS
//!      are absent or do not complete the transition.

use abanto_abi::PowerAction;
use core::sync::atomic::{AtomicU64, Ordering};

/// ACPI Generic Address Structure (GAS) Address Space IDs.
pub const GAS_SPACE_SYSTEM_MEMORY: u8 = 0;
pub const GAS_SPACE_SYSTEM_IO: u8 = 1;
pub const GAS_SPACE_PCI_CONFIG: u8 = 2;

/// UEFI Runtime Services `EFI_RESET_TYPE` values.
pub const EFI_RESET_COLD: u32 = 0;
pub const EFI_RESET_SHUTDOWN: u32 = 2;

/// Dynamic ARM PSCI conduit selectors.
pub const PSCI_CONDUIT_HVC: u8 = 1;
pub const PSCI_CONDUIT_SMC: u8 = 2;

/// C-ABI signature matching UEFI `EFI_RUNTIME_SERVICES.ResetSystem`.
pub type UefiResetSystemFn =
    extern "C" fn(reset_type: u32, reset_status: usize, data_size: usize, reset_data: *const u8);

/// Strictly-typed ACPI Generic Address Structure (GAS) descriptor.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GasRegister {
    pub space_id: u8,
    pub bit_width: u8,
    pub bit_offset: u8,
    pub access_size: u8,
    pub address: u64,
}

impl GasRegister {
    pub const fn empty() -> Self {
        Self {
            space_id: GAS_SPACE_SYSTEM_IO,
            bit_width: 0,
            bit_offset: 0,
            access_size: 0,
            address: 0,
        }
    }

    pub const fn from_legacy_io(port: u64, bit_width: u8) -> Self {
        Self {
            space_id: GAS_SPACE_SYSTEM_IO,
            bit_width,
            bit_offset: 0,
            access_size: 0,
            address: port,
        }
    }

    pub const fn is_valid(&self) -> bool {
        self.address != 0
    }

    /// Resolves ACPI access width in bytes (1, 2, 4, or 8).
    pub fn effective_width_bytes(&self, default_bytes: u8) -> u8 {
        match self.access_size {
            1 => 1,
            2 => 2,
            3 => 4,
            4 => 8,
            _ => {
                if self.bit_width == 0 {
                    default_bytes
                } else if self.bit_width <= 8 {
                    1
                } else if self.bit_width <= 16 {
                    2
                } else if self.bit_width <= 32 {
                    4
                } else {
                    8
                }
            }
        }
    }
}

static UEFI_RESET_SYSTEM_ADDR: AtomicU64 = AtomicU64::new(0);
static PCI_ECAM_BASE: AtomicU64 = AtomicU64::new(0);

/// Registers the firmware-provided UEFI Runtime Services `ResetSystem` pointer.
pub fn register_uefi_reset_system(fn_addr: u64) {
    UEFI_RESET_SYSTEM_ADDR.store(fn_addr, Ordering::Release);
}

/// Returns true if a UEFI Runtime Services `ResetSystem` callback is available.
pub fn has_uefi_reset_system(override_addr: u64) -> bool {
    override_addr != 0 || UEFI_RESET_SYSTEM_ADDR.load(Ordering::Acquire) != 0
}

/// Registers the dynamically discovered PCIe ECAM base (from ACPI MCFG or hardware profile).
pub fn register_ecam_base(ecam_base: u64) {
    if ecam_base != 0 {
        PCI_ECAM_BASE.store(ecam_base, Ordering::Release);
    }
}

/// Returns the currently registered PCIe ECAM base address, or 0 if unavailable.
pub fn current_ecam_base() -> u64 {
    PCI_ECAM_BASE.load(Ordering::Acquire)
}

/// Safe fallback waking/resume entry address for S3 / PSCI / SBI suspend.
#[no_mangle]
pub extern "C" fn abanto_power_resume_trampoline() {
    cpu_wait_low_power(false);
}

pub fn default_resume_vector() -> u64 {
    abanto_power_resume_trampoline as usize as u64
}

/// Attempts power transition via UEFI Runtime Services `ResetSystem`.
/// Returns `false` for `Sleep` (no UEFI reset type) or if firmware is unavailable/returns.
pub fn try_uefi_reset(action: PowerAction, override_fn_addr: u64) -> bool {
    let reset_type = match action {
        PowerAction::Restart => EFI_RESET_COLD,
        PowerAction::PowerOff => EFI_RESET_SHUTDOWN,
        PowerAction::Sleep => return false,
    };
    let fn_addr = if override_fn_addr != 0 {
        override_fn_addr
    } else {
        UEFI_RESET_SYSTEM_ADDR.load(Ordering::Acquire)
    };
    if fn_addr == 0 {
        return false;
    }
    // SAFETY: Caller or bootloader registered a valid C-ABI UEFI `ResetSystem` function pointer.
    let reset_fn: UefiResetSystemFn = unsafe { core::mem::transmute(fn_addr as usize) };
    reset_fn(reset_type, 0, 0, core::ptr::null());
    false
}

/// Resolves an ACPI 6.4 PCI Configuration Space GAS address via ECAM without hardcoded ports.
/// Bits 47:32 = device, bits 31:16 = function, bits 15:0 = register offset (segment 0, bus 0).
fn resolve_pci_ecam_addr(gas_addr: u64, ecam_base_hint: u64) -> Option<u64> {
    let ecam = if ecam_base_hint != 0 {
        ecam_base_hint
    } else {
        current_ecam_base()
    };
    if ecam == 0 {
        return None;
    }
    let dev = (gas_addr >> 32) & 0x1F;
    let func = (gas_addr >> 16) & 0x07;
    let offset = gas_addr & 0x0FFF;
    let addr = ecam
        .checked_add(dev << 15)?
        .checked_add(func << 12)?
        .checked_add(offset)?;
    Some(addr)
}

/// Writes a value to an ACPI Generic Address Structure (System Memory, System I/O, or PCI Config).
/// Returns `true` if the address space was supported and the write was dispatched.
pub fn write_gas_register(reg: &GasRegister, raw_value: u64, default_width: u8, ecam_hint: u64) -> bool {
    if !reg.is_valid() {
        return false;
    }
    let width = reg.effective_width_bytes(default_width);
    let value = if reg.bit_offset < 64 {
        raw_value << (reg.bit_offset as u32)
    } else {
        raw_value
    };
    match reg.space_id {
        GAS_SPACE_SYSTEM_MEMORY => {
            // SAFETY: Caller validated ACPI GAS MMIO address from checksummed FADT.
            unsafe {
                match width {
                    1 => core::ptr::write_volatile(reg.address as *mut u8, value as u8),
                    2 => core::ptr::write_volatile(reg.address as *mut u16, value as u16),
                    4 => core::ptr::write_volatile(reg.address as *mut u32, value as u32),
                    _ => core::ptr::write_volatile(reg.address as *mut u64, value),
                }
            }
            true
        }
        GAS_SPACE_SYSTEM_IO => write_system_io(reg.address as u16, width, value),
        GAS_SPACE_PCI_CONFIG => {
            let Some(ecam_addr) = resolve_pci_ecam_addr(reg.address, ecam_hint) else {
                return false;
            };
            // SAFETY: ECAM address computed from verified ACPI MCFG / hardware profile base.
            unsafe {
                match width {
                    1 => core::ptr::write_volatile(ecam_addr as *mut u8, value as u8),
                    2 => core::ptr::write_volatile(ecam_addr as *mut u16, value as u16),
                    _ => core::ptr::write_volatile(ecam_addr as *mut u32, value as u32),
                }
            }
            true
        }
        _ => false,
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn x86_outb(port: u16, val: u8) {
    // SAFETY: Caller requested validated System I/O port write on x86_64.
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
    // SAFETY: Caller requested validated System I/O port write on x86_64.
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
unsafe fn x86_outd(port: u16, val: u32) {
    // SAFETY: Caller requested validated System I/O port write on x86_64.
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") val,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn x86_inb(port: u16) -> u8 {
    let val: u8;
    // SAFETY: Caller probes system controller port status cleanly on x86_64.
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
fn write_system_io(port: u16, width: u8, value: u64) -> bool {
    // SAFETY: Dynamic ACPI GAS System I/O dispatch on x86_64.
    unsafe {
        match width {
            1 => x86_outb(port, value as u8),
            2 => x86_outw(port, value as u16),
            _ => x86_outd(port, value as u32),
        }
    }
    true
}

#[cfg(not(target_arch = "x86_64"))]
fn write_system_io(_port: u16, _width: u8, _value: u64) -> bool {
    false
}

/// Architecture cache/barrier preparation executed before any firmware power transition.
pub fn cpu_prepare_power_transition() {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: All drivers already flushed DMA/caches via `on_power_state_change`.
        unsafe { core::arch::asm!("wbinvd", options(nomem, nostack, preserves_flags)) };
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: ARMv8 Data & Instruction Synchronization Barriers before firmware transition.
        unsafe { core::arch::asm!("dsb sy; isb", options(nomem, nostack, preserves_flags)) };
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Full RISC-V memory/MMIO fence before SBI SRST transition.
        unsafe { core::arch::asm!("fence iorw, iorw", options(nomem, nostack, preserves_flags)) };
    }
}

/// Places the calling CPU into a low-power wait state.
pub fn cpu_wait_low_power(disable_irq: bool) {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Halting x86_64 CPU after power transition request.
        unsafe {
            if disable_irq {
                core::arch::asm!("cli; hlt", options(nomem, nostack, preserves_flags));
            } else {
                core::arch::asm!("hlt", options(nomem, nostack, preserves_flags));
            }
        }
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    {
        let _ = disable_irq;
        // SAFETY: Entering low-power wait-for-interrupt state.
        unsafe { core::arch::asm!("wfi", options(nomem, nostack, preserves_flags)) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        let _ = disable_irq;
    }
}

/// AArch64 PSCI secure monitor call encoded directly as raw opcode `.inst 0xd4000003`
/// so future LLVM/Rust updates never depend on assembler target-extension directives.
#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn psci_call_smc_raw(fn_id: u64, arg0: u64, arg1: u64, arg2: u64) -> i64 {
    let mut r0 = fn_id;
    // SAFETY: ARMv8-A `SMC #0` encoding (`0xD400_0003`) per SMCCC for PSCI v0.2+.
    unsafe {
        core::arch::asm!(
            ".inst 0xd4000003",
            inout("x0") r0,
            in("x1") arg0,
            in("x2") arg1,
            in("x3") arg2,
            options(nomem, nostack),
        );
    }
    r0 as i64
}

/// AArch64 PSCI HVC conduit for hypervisors / QEMU virtual machines.
#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn psci_call_hvc_raw(fn_id: u64, arg0: u64, arg1: u64, arg2: u64) -> i64 {
    let mut r0 = fn_id;
    // SAFETY: ARMv8-A `HVC #0` per SMCCC for PSCI v0.2+ under hypervisors.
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

/// Executes the architecture-specific firmware fallback when UEFI `ResetSystem`
/// and ACPI GAS are unavailable or return without completing the transition.
pub fn execute_fallback_conduit(action: PowerAction, psci_conduit: u8) {
    #[cfg(target_arch = "x86_64")]
    {
        let _ = psci_conduit;
        match action {
            PowerAction::PowerOff => {
                // Virtual/legacy last-resort shutdown ports (QEMU Q35/PIIX4, Bochs, VirtualBox).
                // SAFETY: Last-resort shutdown after UEFI ResetSystem and ACPI GAS fallback.
                unsafe {
                    x86_outw(0x0604, 0x2000);
                    x86_outw(0xB004, 0x2000);
                    x86_outw(0x4004, 0x3400);
                }
                cpu_wait_low_power(true);
            }
            PowerAction::Sleep => {
                cpu_wait_low_power(false);
            }
            PowerAction::Restart => {
                // SAFETY: Interrupts disabled before legacy PCI/i8042 reset sequence.
                unsafe {
                    core::arch::asm!("cli", options(nomem, nostack, preserves_flags));
                    x86_outb(0x0CF9, 0x02);
                    x86_outb(0x0CF9, 0x06);
                }
                let mut spins = 0u32;
                while spins < 4096 {
                    // SAFETY: Polling i8042 status port input-buffer-full bit 1.
                    if (unsafe { x86_inb(0x0064) } & 0x02) == 0 {
                        break;
                    }
                    spins += 1;
                }
                // SAFETY: Standard i8042 System Reset command `0xFE`.
                unsafe { x86_outb(0x0064, 0xFE) };
                cpu_wait_low_power(true);
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;
        const PSCI_SYSTEM_RESET: u64 = 0x8400_0009;
        const PSCI_SYSTEM_SUSPEND: u64 = 0xC400_000E;

        let fn_id = match action {
            PowerAction::PowerOff => PSCI_SYSTEM_OFF,
            PowerAction::Restart => PSCI_SYSTEM_RESET,
            PowerAction::Sleep => PSCI_SYSTEM_SUSPEND,
        };
        let try_hvc_first = psci_conduit == PSCI_CONDUIT_HVC;
        // SAFETY: Dispatch selected PSCI conduit (`HVC #0` or raw-encoded `SMC #0`).
        let rc = unsafe {
            if try_hvc_first {
                psci_call_hvc_raw(fn_id, 0, 0, 0)
            } else {
                psci_call_smc_raw(fn_id, 0, 0, 0)
            }
        };
        let needs_alt = match action {
            PowerAction::Sleep => rc < 0,
            PowerAction::PowerOff | PowerAction::Restart => true,
        };
        if needs_alt {
            // SAFETY: Automatic alternate PSCI conduit fallback (`SMC <-> HVC`).
            let _ = unsafe {
                if try_hvc_first {
                    psci_call_smc_raw(fn_id, 0, 0, 0)
                } else {
                    psci_call_hvc_raw(fn_id, 0, 0, 0)
                }
            };
        }
        cpu_wait_low_power(true);
    }

    #[cfg(target_arch = "riscv64")]
    {
        let _ = psci_conduit;
        const SBI_SRST_EID: u64 = 0x5352_5354;
        const SBI_SRST_FID_SYSTEM_RESET: u64 = 0;
        const SBI_SUSP_EID: u64 = 0x5355_5350;
        const SBI_SUSP_FID_SYSTEM_SUSPEND: u64 = 0;
        const SBI_SUSP_TYPE_RETENTIVE: u64 = 0;

        if action == PowerAction::Sleep {
            let resume_addr = default_resume_vector();
            // SAFETY: Standard RISC-V SBI SUSP extension (`eid = 0x53555350`, `fid = 0`).
            let err: isize;
            unsafe {
                core::arch::asm!(
                    "ecall",
                    inout("a0") SBI_SUSP_TYPE_RETENTIVE => err,
                    in("a1") resume_addr,
                    in("a2") 0u64,
                    in("a6") SBI_SUSP_FID_SYSTEM_SUSPEND,
                    in("a7") SBI_SUSP_EID,
                    options(nomem, nostack),
                );
            }
            if err < 0 {
                cpu_wait_low_power(false);
            }
            return;
        }

        let reset_type: u64 = match action {
            PowerAction::PowerOff => 0, // SHUTDOWN
            PowerAction::Restart => 1,  // COLD_REBOOT
            PowerAction::Sleep => 0,
        };
        // SAFETY: Standard RISC-V SBI SRST extension (`eid = 0x53525354`, `fid = 0`).
        unsafe {
            core::arch::asm!(
                "ecall",
                in("a7") SBI_SRST_EID,
                in("a6") SBI_SRST_FID_SYSTEM_RESET,
                in("a0") reset_type,
                in("a1") 0u64,
                options(nomem, nostack),
            );
        }
        cpu_wait_low_power(true);
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        let _ = (action, psci_conduit);
    }
}
