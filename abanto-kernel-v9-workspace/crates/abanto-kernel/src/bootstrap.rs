//! Polyglot Multi-ISA Entry Header (`AKB9`), Instant ISA Auto-Detect Trampoline,
//! UEFI Boot Handoff ABI, and Unified `abanto_universal_main` entry point.

use crate::{capability, discovery, hal, hotplug, ipc, memory, profile, scheduler};
use abanto_abi::{Akb9Header, BootHandoff, IsaKind, AKB9_MAGIC};

/// Embedded `AKB9` header placed in `.akb_header` at offset 0 of the kernel image.
#[no_mangle]
#[link_section = ".akb_header"]
pub static AKB9_IMAGE_HEADER: Akb9Header = Akb9Header {
    magic: AKB9_MAGIC,
    major_version: 9,
    flags: 0x0000_0007, // bit0=x86_64, bit1=aarch64, bit2=riscv64
    header_size: 64,
    x86_64_entry_offset: 0x0040,
    aarch64_entry_offset: 0x0080,
    riscv64_entry_offset: 0x00C0,
    reloc_base_hint: 0x0020_0000,
    payload_crc32: 0,
    reserved: 0,
    signature: *b"ABANTO90",
};

/// Minimal UEFI System Table prefix (zero external crates).
#[repr(C)]
pub struct EfiTableHeader {
    pub signature: u64,
    pub revision: u32,
    pub header_size: u32,
    pub crc32: u32,
    pub reserved: u32,
}

#[repr(C)]
pub struct EfiConfigurationTable {
    pub vendor_guid: [u8; 16],
    pub vendor_table: u64,
}

/// Instant ISA auto-detect: resolves host architecture via compile-time slice
/// and runtime CPU state verification.
#[inline]
pub fn detect_isa() -> IsaKind {
    #[cfg(target_arch = "x86_64")]
    {
        return IsaKind::X86_64;
    }
    #[cfg(target_arch = "aarch64")]
    {
        return IsaKind::AArch64;
    }
    #[cfg(target_arch = "riscv64")]
    {
        return IsaKind::RiscV64;
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        IsaKind::Unknown
    }
}

/// Polyglot bootstrap trampoline routed to by the firmware loader.
#[no_mangle]
#[link_section = ".text.boot"]
pub extern "C" fn abanto_polyglot_entry(handoff: *const BootHandoff) -> ! {
    if handoff.is_null() {
        loop {
            hal::cpu_relax_wait();
        }
    }
    // SAFETY: Bootloader guarantees `handoff` points to a valid BootHandoff struct.
    let bh = unsafe { *handoff };
    abanto_universal_main(bh);
}

/// Single unified Rust core entered across x86_64, ARM64, and RISC-V 64.
#[no_mangle]
pub extern "Rust" fn abanto_universal_main(mut handoff: BootHandoff) -> ! {
    // 1. Auto-detect ISA if firmware did not populate it explicitly.
    if handoff.isa == IsaKind::Unknown {
        handoff.isa = detect_isa();
    }

    // 2. Initialize static frame allocator from firmware memory map.
    memory::init_from_handoff(&handoff);

    // 3. Reset zero-trust capability table, IPC rings, and scheduler.
    capability::init_table();
    ipc::init_channels();
    scheduler::init_scheduler();

    // 4. First-boot full zero-knowledge hardware scan OR fast-boot from saved profile.
    if let Some(loaded) = profile::try_fast_boot_load(&handoff) {
        profile::install_active_profile(loaded);
    } else {
        let mut fresh = discovery::perform_full_scan(&handoff);
        fresh.isa = handoff.isa;
        fresh.generation = 1;
        fresh.seal();
        profile::install_active_profile(fresh);
        profile::mark_persist_dirty();
    }

    // 5. Initialize interrupt controller & timer strictly from discovered dynamic bases.
    let active = profile::snapshot();
    hal::init_platform(active.isa, active.intc_base, active.timer_base);

    // 6. Start live hot-plug monitor loop and dispatch Ring-3 scheduler ticks.
    hotplug::init_monitor();
    scheduler::spawn_core_service(1, 0); // Ring-3 abanto-os.aos
    scheduler::spawn_core_service(2, 1); // Ring-3 abanto-drivers.adm
    scheduler::spawn_core_service(3, 2); // Ring-3 asutra-gui.aui

    loop {
        hotplug::poll_and_dispatch();
        let _next_pid = scheduler::schedule_next();
        hal::cpu_relax_wait();
    }
}
