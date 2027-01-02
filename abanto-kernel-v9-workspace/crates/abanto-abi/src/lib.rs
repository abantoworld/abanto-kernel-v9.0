#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

//! Shared zero-heap ABI, magic headers, capability tokens, hardware profile,
//! and lock-free SPSC ring buffers shared across AK v9.0, OS, Drivers, and GUI.

use core::cell::UnsafeCell;
use core::hint::black_box;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicUsize, Ordering};

pub const AKB9_MAGIC: [u8; 4] = *b"AKB9";
pub const AOS9_MAGIC: [u8; 4] = *b"AOS9";
pub const ADM9_MAGIC: [u8; 4] = *b"ADM9";
pub const AUI9_MAGIC: [u8; 4] = *b"AUI9";
pub const ADM8_MAGIC: [u8; 4] = *b"ADM8";
pub const AEP8_MAGIC: [u8; 4] = *b"AEP8";
pub const AEP9_MAGIC: [u8; 4] = *b"AEP9";
pub const AHWP9_MAGIC: [u8; 8] = *b"AHWP9\0\0\0";

pub const ABANTO_ABI_MAJOR: u16 = 9;
pub const ABANTO_ABI_MINOR: u16 = 0;
pub const ABANTO_ABI_VERSION: u32 = 9;

/// Stable C-ABI status codes returned across Kernel <-> Driver / OS / GUI / App boundaries.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbiStatus {
    Ok = 0,
    NullPointer = -1,
    AbiVersionMismatch = -2,
    MissingProfileOrCap = -3,
    InvalidRingOrStorage = -4,
    InvalidBuffer = -5,
    ProfileInvalid = -6,
    UnsupportedOp = -9,
    StructSizeMismatch = -10,
    DeviceNotFound = -11,
    NotFound = -12,
    StaleHandle = -13,
}

#[inline]
pub const fn abi_check_version_and_size(abi_version: u32, struct_size: u32, min_size: usize) -> i32 {
    if abi_version != ABANTO_ABI_VERSION {
        return AbiStatus::AbiVersionMismatch as i32;
    }
    if struct_size == 0 || (struct_size as usize) < min_size {
        return AbiStatus::StructSizeMismatch as i32;
    }
    AbiStatus::Ok as i32
}

pub const ISA_X86_64: u32 = 1;
pub const ISA_AARCH64: u32 = 2;
pub const ISA_RISCV64: u32 = 3;

pub const MAX_HARDWARE_NODES: usize = 64;
pub const MAX_UNIVERSAL_DEVICES: usize = 256;
pub const MAX_ACPI_TABLES: usize = 32;
pub const MAX_MMIO_BARS: usize = 6;
pub const MAX_CAP_TOKENS: usize = 128;
pub const MAX_MEM_REGIONS: usize = 128;
pub const MAX_PCIE_SEGMENTS: usize = 8;
pub const PROFILE_URI: &str = "abanto://system/hardware.profile";

/// Unified virtual MMIO base address mapped into every user-space `.adm` driver's
/// page table (`PAGE_USER` / `TTBR0_EL1` / `PTE_U` + Uncached) by the kernel.
pub const UNIVERSAL_MMIO_BASE: usize = 0x0000_1000_0000;

/// Unified user->kernel syscall IDs across x86_64 (`syscall`), AArch64 (`svc #0`),
/// and RISC-V 64 (`ecall`).
pub const SYS_MAP_MMIO: usize = 1;
pub const SYS_DMA_ALLOC: usize = 2;
pub const SYS_IRQ_ACK: usize = 3;
pub const SYS_KLOG: usize = 4;
pub const SYS_YIELD: usize = 5;
pub const SYS_PORT_IO: usize = 11;

/// Unified user->kernel syscall gate across x86_64 (`syscall`), AArch64 (`svc #0`),
/// and RISC-V 64 (`ecall`). Shared by both `KernelServiceClient` and `ak_driver_base!()`.
#[inline(always)]
pub fn arch_syscall(id: usize, arg0: u64, arg1: u64, arg2: u64) -> isize {
    #[cfg(target_arch = "x86_64")]
    {
        let raw_ret: usize;
        // SAFETY: Unified SysV-style user syscall gate (`rax`=id, `rdi`/`rsi`/`rdx`=args -> `rax`).
        unsafe {
            core::arch::asm!(
                "syscall",
                inout("rax") id => raw_ret,
                in("rdi") arg0,
                in("rsi") arg1,
                in("rdx") arg2,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        return raw_ret as isize;
    }
    #[cfg(target_arch = "aarch64")]
    {
        let raw_ret: u64;
        // SAFETY: Unified user syscall gate (`x8`=id, `x0`/`x1`/`x2`=args -> `x0`).
        unsafe {
            core::arch::asm!(
                "svc #0",
                in("x8") id,
                inout("x0") arg0 => raw_ret,
                in("x1") arg1,
                in("x2") arg2,
                options(nostack),
            );
        }
        return raw_ret as isize;
    }
    #[cfg(target_arch = "riscv64")]
    {
        let raw_ret: u64;
        // SAFETY: Unified user syscall gate (`a7`=id, `a0`/`a1`/`a2`=args -> `a0`).
        unsafe {
            core::arch::asm!(
                "ecall",
                in("a7") id,
                inout("a0") arg0 => raw_ret,
                in("a1") arg1,
                in("a2") arg2,
                options(nostack),
            );
        }
        return raw_ret as isize;
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        let _ = (id, arg0, arg1, arg2);
        AbiStatus::UnsupportedOp as isize
    }
}

/// Detected CPU ISA at boot.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsaKind {
    Unknown = 0,
    X86_64 = 1,
    AArch64 = 2,
    RiscV64 = 3,
}

/// Generic PCI/DTB/USB class classification (no vendor/device ID tables).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceClass {
    Unknown = 0,
    StorageNvme = 1,
    StorageAhci = 2,
    StorageUfs = 3,
    UsbXhci = 4,
    UsbHid = 5,
    NetworkEth = 6,
    NetworkWifi = 7,
    DisplayGpu = 8,
    Audio = 9,
    I2cBus = 10,
    InterruptCtrl = 11,
    Timer = 12,
    PcieBridge = 13,
}

/// Zero-filter device category: never drops unknown, class `0xFF`, or vendor-custom hardware.
#[repr(C, u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceCategory {
    UnknownOrCustom,
    KnownClass(DeviceClass),
}

/// Hardware discovery bus provenance for universal zero-filter device records.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusType {
    Unknown = 0,
    PCIe = 1,
    DTBPlatform = 2,
    AcpiDevice = 3,
    LegacyIsa = 4,
    CustomMmio = 5,
}

/// Bitmask flags for `DeviceResource::flags`.
#[allow(non_snake_case)]
pub mod ResFlags {
    pub const MMIO: u32 = 1 << 0;
    pub const IO_PORT: u32 = 1 << 1;
    pub const PREFETCHABLE: u32 = 1 << 2;
    pub const BIT64: u32 = 1 << 3;
    pub const ACTIVE: u32 = 1 << 4;
}

/// Bitmask permissions stored inside every CapabilityToken.
#[allow(non_snake_case)]
pub mod CapPerm {
    pub const MMIO_READ: u32 = 1 << 0;
    pub const MMIO_WRITE: u32 = 1 << 1;
    pub const DMA_SUBMIT: u32 = 1 << 2;
    pub const IRQ_WAIT: u32 = 1 << 3;
    pub const IPC_SEND: u32 = 1 << 4;
    pub const IPC_RECV: u32 = 1 << 5;
    pub const FS_READ: u32 = 1 << 6;
    pub const FS_WRITE: u32 = 1 << 7;
    pub const FB_PRESENT: u32 = 1 << 8;
    pub const HOTPLUG_MINT: u32 = 1 << 9;
    pub const NET_IO: u32 = 1 << 10;
}

/// Polyglot multi-ISA kernel entry header (`AKB9`, exact 64 bytes).
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Akb9Header {
    pub magic: [u8; 4],
    pub major_version: u32,
    pub flags: u32,
    pub header_size: u32,
    pub x86_64_entry_offset: u64,
    pub aarch64_entry_offset: u64,
    pub riscv64_entry_offset: u64,
    pub reloc_base_hint: u64,
    pub payload_crc32: u32,
    pub reserved: u32,
    pub signature: [u8; 8],
}

/// Architecture slice descriptor inside a universal 3-ISA Fat container (exact 32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Akb9ArchSlice {
    pub isa_id: u32,
    pub crc32: u32,
    pub offset: u64,
    pub size: u64,
    pub entry_vaddr: u64,
}

impl Akb9ArchSlice {
    pub const fn empty() -> Self {
        Self { isa_id: 0, crc32: 0, offset: 0, size: 0, entry_vaddr: 0 }
    }
}

/// Universal Multi-ISA Fat Binary header at offset `0x0000` of `abanto-kernel.akb`,
/// `abanto-os.aos`, `abanto-drivers.adm`, and `asutra-gui.aui` (exact 128 bytes).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Akb9FatHeader {
    pub magic: [u8; 4],
    pub version: u32,
    pub slice_count: u32,
    pub header_size: u32,
    pub slices: [Akb9ArchSlice; 3],
    pub total_size: u64,
    pub header_crc32: u32,
    pub flags: u32,
}

impl Akb9FatHeader {
    pub fn compute_header_crc32(&self) -> u32 {
        let ptr = (self as *const Self).cast::<u8>();
        // SAFETY: First 120 bytes precede `header_crc32` and `flags`.
        let bytes = unsafe { core::slice::from_raw_parts(ptr, 120) };
        ieee_crc32(bytes)
    }

    pub fn verify(&self, expected_magic: [u8; 4], file_len: u64) -> bool {
        self.magic == expected_magic
            && self.version == 9
            && self.slice_count == 3
            && self.header_size == 128
            && self.total_size == file_len
            && self.header_crc32 == self.compute_header_crc32()
    }

    pub fn find_slice(&self, isa_id: u32) -> Option<Akb9ArchSlice> {
        let mut i = 0usize;
        while i < 3 {
            if self.slices[i].isa_id == isa_id && self.slices[i].size > 0 {
                return Some(self.slices[i]);
            }
            i += 1;
        }
        None
    }
}

pub const AKB9_IR_ISA_NEUTRAL: u16 = 0x0000;
pub const AKNC9_MAGIC: [u8; 8] = *b"AKNC9\0\0\0";
pub const CACHE_STATUS_NONE: u8 = 0;
pub const CACHE_STATUS_READY: u8 = 1;
pub const CACHE_STATUS_HIT: u8 = 2;

/// Deterministic register-based `AKB9-IR` opcodes (zero pre-compiled machine code).
#[allow(non_snake_case)]
pub mod Akb9IrOp {
    pub const NOP: u16 = 0x0000;
    pub const INIT_MMU: u16 = 0x0001;
    pub const MINT_CAPS: u16 = 0x0002;
    pub const BIND_DRIVERS: u16 = 0x0003;
    pub const HANDOFF_OS: u16 = 0x0004;
    pub const HANDOFF_GUI: u16 = 0x0005;
    pub const ENTER_IDLE_LOOP: u16 = 0x0006;
    pub const EMIT_SERIAL: u16 = 0x0007;
    pub const SCAN_CHECK: u16 = 0x0008;
    pub const INIT_INTC_TIMER: u16 = 0x0009;
    pub const INIT_SMP_SCHED: u16 = 0x000A;
    pub const HOTPLUG_DAEMON: u16 = 0x000B;
    pub const RET: u16 = 0x00FF;
}

/// Architecture-Neutral `AKB9-IR` Kernel Header (exact 64 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Akb9IrHeader {
    pub magic: [u8; 4],
    pub ir_isa: u16,
    pub ir_version: u16,
    pub ir_flags: u32,
    pub header_size: u32,
    pub ir_inst_count: u32,
    pub ir_inst_bytes: u32,
    pub ir_crc32: u32,
    pub min_abi_version: u32,
    pub profile_magic: [u8; 8],
    pub reserved: [u8; 24],
}

impl Akb9IrHeader {
    pub fn verify(&self, file_len: usize, stream: &[u8]) -> bool {
        let expected_stream = (self.ir_inst_count as usize).saturating_mul(16);
        self.magic == AKB9_MAGIC
            && self.ir_isa == AKB9_IR_ISA_NEUTRAL
            && self.ir_version == 9
            && self.header_size == 64
            && self.ir_inst_count > 0
            && self.ir_inst_bytes as usize == expected_stream
            && file_len == 64usize.saturating_add(expected_stream)
            && stream.len() == expected_stream
            && self.profile_magic == AHWP9_MAGIC
            && ieee_crc32(stream) == self.ir_crc32
    }
}

/// Fixed-width register-based `AKB9-IR` instruction (exact 16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Akb9IrInst {
    pub opcode: u16,
    pub dst_reg: u8,
    pub src_reg: u8,
    pub flags: u32,
    pub imm64: u64,
}

/// Persistent signature header for `abanto://system/native.cache` (`AKNC9`, exact 32 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NativeCacheHeader {
    pub magic: [u8; 8],
    pub isa_id: u32,
    pub ir_crc32: u32,
    pub profile_crc32: u32,
    pub synth_bytes: u32,
    pub flags: u32,
    pub header_crc32: u32,
}

impl NativeCacheHeader {
    pub fn compute_crc32(&self) -> u32 {
        let ptr = (self as *const Self).cast::<u8>();
        // SAFETY: First 28 bytes precede `header_crc32`.
        let bytes = unsafe { core::slice::from_raw_parts(ptr, 28) };
        ieee_crc32(bytes)
    }

    pub fn seal(&mut self) {
        self.magic = AKNC9_MAGIC;
        self.header_crc32 = self.compute_crc32();
    }

    pub fn verify(&self, isa_id: u32, ir_crc32: u32, profile_crc32: u32) -> bool {
        self.magic == AKNC9_MAGIC
            && self.isa_id == isa_id
            && self.ir_crc32 == ir_crc32
            && self.profile_crc32 == profile_crc32
            && self.synth_bytes > 0
            && self.header_crc32 == self.compute_crc32()
    }
}

/// Hot-loadable universal driver module header (`ADM8`, exact 64 bytes).
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Adm8Header {
    pub magic: [u8; 4],
    pub abi_version: u32,
    pub class_match: u8,
    pub subclass_match: u8,
    pub prog_if_match: u8,
    pub flags: u8,
    pub reserved: u32,
    pub init_offset: u64,
    pub hotplug_offset: u64,
    pub irq_offset: u64,
    pub crc32: u32,
    pub name: [u8; 20],
}

/// Sandboxed GUI application package header (`AEP8`).
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Aep8Header {
    pub magic: [u8; 4],
    pub abi_version: u32,
    pub required_caps: u32,
    pub stack_pages: u32,
    pub entry_offset: u64,
    pub code_size: u64,
    pub crc32: u32,
    pub name: [u8; 28],
}

/// Unforgeable zero-trust capability handle issued by Ring-0.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapabilityToken {
    pub slot_id: u32,
    pub generation: u32,
    pub perms: u32,
    pub node_index: u16,
    pub class: u8,
    pub active: u8,
    pub mmio_base: u64,
    pub mmio_size: u64,
    pub irq_vector: u32,
    pub nonce: u32,
}

impl CapabilityToken {
    pub const fn empty() -> Self {
        Self {
            slot_id: 0,
            generation: 0,
            perms: 0,
            node_index: 0,
            class: 0,
            active: 0,
            mmio_base: 0,
            mmio_size: 0,
            irq_vector: 0,
            nonce: 0,
        }
    }

    pub const fn has_perm(&self, perm: u32) -> bool {
        self.active != 0 && (self.perms & perm) == perm
    }
}

/// Dynamically discovered MMIO BAR range.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmioBar {
    pub phys_addr: u64,
    pub size: u64,
    pub is_prefetchable: u8,
    pub is_64bit: u8,
    pub active: u8,
    pub _pad: u8,
}

impl MmioBar {
    pub const fn empty() -> Self {
        Self {
            phys_addr: 0,
            size: 0,
            is_prefetchable: 0,
            is_64bit: 0,
            active: 0,
            _pad: 0,
        }
    }
}

/// Firmware-provided display framebuffer descriptor (GOP / DTB simplefb).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbInfo {
    pub phys_addr: u64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub stride_pixels: u32,
    pub pixel_format: u32,
}

impl FbInfo {
    pub const fn empty() -> Self {
        Self {
            phys_addr: 0,
            size_bytes: 0,
            width: 0,
            height: 0,
            stride_pixels: 0,
            pixel_format: 0,
        }
    }
}

/// Memory region handed off by UEFI or bootstrap loader.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemRegion {
    pub base: u64,
    pub length: u64,
    pub kind: u32, // 1 = usable RAM, 2 = MMIO/reserved, 3 = firmware reclaimable
    pub _pad: u32,
}

impl MemRegion {
    pub const fn empty() -> Self {
        Self { base: 0, length: 0, kind: 0, _pad: 0 }
    }
}

pub const MAX_BOOT_MODULES: usize = 8;

/// Preloaded boot module descriptor populated by Limine (`abanto-os.aos`, `.adm`, `.aui`, `hardware.profile`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootModule {
    pub addr: u64,
    pub size: u64,
    pub kind: u8, // 1=abanto-os, 2=abanto-drivers, 3=asutra-gui, 4=hardware.profile
    pub _pad: [u8; 7],
}

impl BootModule {
    pub const fn empty() -> Self {
        Self { addr: 0, size: 0, kind: 0, _pad: [0; 7] }
    }
}

/// PCIe Configuration Space Allocation Structure (ACPI MCFG / DTB ECAM segment).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciSegmentDesc {
    pub ecam_base: u64,
    pub segment_group: u16,
    pub start_bus: u8,
    pub end_bus: u8,
    pub active: u8,
    pub _pad: [u8; 3],
}

impl PciSegmentDesc {
    pub const fn empty() -> Self {
        Self {
            ecam_base: 0,
            segment_group: 0,
            start_bus: 0,
            end_bus: 0,
            active: 0,
            _pad: [0; 3],
        }
    }
}

/// Universal MMIO/IO resource descriptor (supports 32-bit/64-bit PCIe BARs and DTB `reg` tuples).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceResource {
    pub phys_addr: u64,
    pub size: u64,
    pub flags: u32,
    pub active: u8,
    pub is_io: u8,
    pub is_64bit: u8,
    pub is_prefetchable: u8,
}

impl DeviceResource {
    pub const fn empty() -> Self {
        Self {
            phys_addr: 0,
            size: 0,
            flags: 0,
            active: 0,
            is_io: 0,
            is_64bit: 0,
            is_prefetchable: 0,
        }
    }
}

/// Zero-filter universal device record capturing both known and unknown/vendor-custom hardware
/// (FPGA, custom PCIe cards, unknown SoC peripherals, ACPI OEM devices).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UniversalDevice {
    pub category: DeviceCategory,
    pub bus_type: BusType,
    pub present: u8,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub class_code: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub revision_id: u8,
    pub bar_count: u8,
    pub irq_pin: u8,
    pub segment_group: u16,
    pub vendor_id: u16,
    pub device_id: u16,
    pub subsystem_vendor_id: u16,
    pub subsystem_id: u16,
    pub msi_offset: u8,
    pub msix_offset: u8,
    pub vendor_cap_offset: u8,
    pub raw_config_cap_count: u8,
    pub _pad0: [u8; 2],
    pub irq_line: u32,
    pub raw_identifier: [u8; 64],
    pub bars: [DeviceResource; MAX_MMIO_BARS],
}

impl UniversalDevice {
    pub const fn empty() -> Self {
        Self {
            category: DeviceCategory::UnknownOrCustom,
            bus_type: BusType::Unknown,
            present: 0,
            bus: 0,
            device: 0,
            function: 0,
            class_code: 0,
            subclass: 0,
            prog_if: 0,
            revision_id: 0,
            bar_count: 0,
            irq_pin: 0,
            segment_group: 0,
            vendor_id: 0,
            device_id: 0,
            subsystem_vendor_id: 0,
            subsystem_id: 0,
            msi_offset: 0,
            msix_offset: 0,
            vendor_cap_offset: 0,
            raw_config_cap_count: 0,
            _pad0: [0; 2],
            irq_line: 0,
            raw_identifier: [0; 64],
            bars: [DeviceResource::empty(); MAX_MMIO_BARS],
        }
    }
}

/// Summary of every ACPI SDT discovered via RSDP -> XSDT/RSDT (including OEM/custom tables).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpiTableSummary {
    pub signature: [u8; 4],
    pub revision: u8,
    pub checksum_ok: u8,
    pub _pad: [u8; 2],
    pub length: u32,
    pub oem_revision: u32,
    pub phys_addr: u64,
    pub oem_id: [u8; 6],
    pub _pad2: [u8; 2],
}

impl AcpiTableSummary {
    pub const fn empty() -> Self {
        Self {
            signature: [0; 4],
            revision: 0,
            checksum_ok: 0,
            _pad: [0; 2],
            length: 0,
            oem_revision: 0,
            phys_addr: 0,
            oem_id: [0; 6],
            _pad2: [0; 2],
        }
    }
}

/// Firmware/Limine handoff block passed directly to `abanto_universal_main`.
/// Contains zero hardcoded addresses: every pointer originates from firmware or Limine.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BootHandoff {
    pub isa: IsaKind,
    pub serial_addr_space: u8, // 0=none, 1=MMIO, 2=port-io (from ACPI SPCR / DTB)
    pub kaslr_active: u8,
    pub segment_count: u8,
    pub _pad: [u8; 4],
    pub hhdm_offset: u64,
    pub rsdp_phys: u64,
    pub dtb_phys: u64,
    pub serial_base: u64,
    pub fb: FbInfo,
    pub region_count: usize,
    pub regions: [MemRegion; MAX_MEM_REGIONS],
    pub segments: [PciSegmentDesc; MAX_PCIE_SEGMENTS],
    pub module_count: usize,
    pub modules: [BootModule; MAX_BOOT_MODULES],
    pub boot_profile_phys: u64,
    pub boot_profile_len: usize,
    pub acpi_table_count: u32,
    pub device_count: u32,
    pub acpi_tables: [AcpiTableSummary; MAX_ACPI_TABLES],
    pub devices: [UniversalDevice; MAX_UNIVERSAL_DEVICES],
}

impl BootHandoff {
    pub const fn empty() -> Self {
        Self {
            isa: IsaKind::Unknown,
            serial_addr_space: 0,
            kaslr_active: 0,
            segment_count: 0,
            _pad: [0; 4],
            hhdm_offset: 0,
            rsdp_phys: 0,
            dtb_phys: 0,
            serial_base: 0,
            fb: FbInfo::empty(),
            region_count: 0,
            regions: [MemRegion::empty(); MAX_MEM_REGIONS],
            segments: [PciSegmentDesc::empty(); MAX_PCIE_SEGMENTS],
            module_count: 0,
            modules: [BootModule::empty(); MAX_BOOT_MODULES],
            boot_profile_phys: 0,
            boot_profile_len: 0,
            acpi_table_count: 0,
            device_count: 0,
            acpi_tables: [AcpiTableSummary::empty(); MAX_ACPI_TABLES],
            devices: [UniversalDevice::empty(); MAX_UNIVERSAL_DEVICES],
        }
    }
}

/// Complete record for a dynamically discovered hardware node.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareNode {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub class_code: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub logical_class: DeviceClass,
    pub present: u8,
    pub port_id: u16,
    pub numa_domain: u16,
    pub irq_vector: u32,
    pub msi_x_count: u16,
    pub segment_group: u16,
    pub bar_count: u8,
    pub _pad2: [u8; 3],
    pub bars: [MmioBar; MAX_MMIO_BARS],
    pub cap: CapabilityToken,
}

impl HardwareNode {
    pub const fn empty() -> Self {
        Self {
            bus: 0,
            device: 0,
            function: 0,
            class_code: 0,
            subclass: 0,
            prog_if: 0,
            logical_class: DeviceClass::Unknown,
            present: 0,
            port_id: 0,
            numa_domain: 0,
            irq_vector: 0,
            msi_x_count: 0,
            segment_group: 0,
            bar_count: 0,
            _pad2: [0; 3],
            bars: [MmioBar::empty(); MAX_MMIO_BARS],
            cap: CapabilityToken::empty(),
        }
    }
}

/// Zero-heap persistent hardware profile (`abanto://system/hardware.profile`).
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct SavedHardwareProfile {
    pub magic: [u8; 8],
    pub version: u32,
    pub generation: u32,
    pub isa: IsaKind,
    pub smp_cpu_count: u8,
    pub segment_count: u8,
    pub _pad: u8,
    pub node_count: u32,
    pub ecam_base: u64,
    pub intc_base: u64,
    pub timer_base: u64,
    pub fb: FbInfo,
    pub segments: [PciSegmentDesc; MAX_PCIE_SEGMENTS],
    pub nodes: [HardwareNode; MAX_HARDWARE_NODES],
    pub crc32: u32,
    pub _tail_pad: u32,
}

impl SavedHardwareProfile {
    pub const fn empty() -> Self {
        Self {
            magic: AHWP9_MAGIC,
            version: 9,
            generation: 0,
            isa: IsaKind::Unknown,
            smp_cpu_count: 1,
            segment_count: 0,
            _pad: 0,
            node_count: 0,
            ecam_base: 0,
            intc_base: 0,
            timer_base: 0,
            fb: FbInfo::empty(),
            segments: [PciSegmentDesc::empty(); MAX_PCIE_SEGMENTS],
            nodes: [HardwareNode::empty(); MAX_HARDWARE_NODES],
            crc32: 0,
            _tail_pad: 0,
        }
    }

    pub fn compute_crc32(&self) -> u32 {
        let len = core::mem::size_of::<Self>() - 8;
        let ptr = (self as *const Self).cast::<u8>();
        // SAFETY: `self` is a valid, initialized `SavedHardwareProfile`, and `len`
        // excludes the trailing `crc32` and `_tail_pad` fields.
        let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
        ieee_crc32(bytes)
    }

    pub fn seal(&mut self) {
        self.magic = AHWP9_MAGIC;
        self.crc32 = self.compute_crc32();
    }

    pub fn verify(&self) -> bool {
        self.magic == AHWP9_MAGIC && self.version == 9 && self.crc32 == self.compute_crc32()
    }

    pub fn verify_abi(&self, reported_size: usize) -> i32 {
        if reported_size < core::mem::size_of::<Self>() {
            return AbiStatus::StructSizeMismatch as i32;
        }
        if self.version != ABANTO_ABI_VERSION {
            return AbiStatus::AbiVersionMismatch as i32;
        }
        if self.magic != AHWP9_MAGIC || self.crc32 != self.compute_crc32() {
            return AbiStatus::ProfileInvalid as i32;
        }
        AbiStatus::Ok as i32
    }
}

impl BootHandoff {
    pub fn verify_abi(&self, reported_size: usize) -> i32 {
        if reported_size < core::mem::size_of::<Self>() {
            return AbiStatus::StructSizeMismatch as i32;
        }
        AbiStatus::Ok as i32
    }
}

/// Generic PCIe / ACPI / DTB class-code tuple matcher (`0xFF` acts as a wildcard).
#[inline]
pub const fn node_matches_class(
    node: &HardwareNode,
    class_code: u8,
    subclass: u8,
    prog_if: u8,
) -> bool {
    let cls_ok = class_code == 0xFF || node.class_code == class_code;
    let sub_ok = subclass == 0xFF || node.subclass == subclass;
    let pif_ok = prog_if == 0xFF || node.prog_if == prog_if;
    node.present != 0 && cls_ok && sub_ok && pif_ok
}

/// Generic `UniversalDevice` PCIe / ACPI / DTB class-code tuple matcher (`0xFF` wildcard).
#[inline]
pub const fn udev_matches_class(
    dev: &UniversalDevice,
    class_code: u8,
    subclass: u8,
    prog_if: u8,
) -> bool {
    let cls_ok = class_code == 0xFF || dev.class_code == class_code;
    let sub_ok = subclass == 0xFF || dev.subclass == subclass;
    let pif_ok = prog_if == 0xFF || dev.prog_if == prog_if;
    dev.present != 0 && cls_ok && sub_ok && pif_ok
}

/// Pure `#![no_std]` IEEE 802.3 CRC32 (no heap, no lookup table required).
pub fn ieee_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            bit += 1;
        }
    }
    !crc
}

/// Hot-plug event kind reported by Ring-0 interrupt monitors.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotPlugKind {
    XhciPortChange = 1,
    PcieHotPlug = 2,
    DisplayHpd = 3,
    NetPhyLinkChange = 4,
    DeviceRemoved = 5,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HotPlugEvent {
    pub kind: HotPlugKind,
    pub attached: u8,
    pub port_id: u16,
    pub generation: u32,
    pub token: CapabilityToken,
}

/// Fixed-size zero-copy IPC message transferred over SPSC rings.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct IpcMessage {
    pub opcode: u32,
    pub src_pid: u16,
    pub dst_pid: u16,
    pub cap_slot: u32,
    pub payload_crc: u32,
    pub arg0: u64,
    pub arg1: u64,
    pub token: CapabilityToken,
    pub payload: [u64; 3],
}

impl IpcMessage {
    pub const fn empty() -> Self {
        Self {
            opcode: 0,
            src_pid: 0,
            dst_pid: 0,
            cap_slot: 0,
            payload_crc: 0,
            arg0: 0,
            arg1: 0,
            token: CapabilityToken::empty(),
            payload: [0; 3],
        }
    }
}

/// Lock-free Single-Producer Single-Consumer ring buffer (`N` must be a power of 2).
#[repr(C, align(64))]
pub struct SpscRing<T: Copy, const N: usize> {
    head: AtomicUsize,
    tail: AtomicUsize,
    buf: [UnsafeCell<MaybeUninit<T>>; N],
}

// SAFETY: Access to producer/consumer indices is synchronized via acquire/release
// atomics and each slot is owned exclusively by producer or consumer at any instant.
unsafe impl<T: Copy + Send, const N: usize> Sync for SpscRing<T, N> {}

impl<T: Copy, const N: usize> SpscRing<T, N> {
    pub const fn new() -> Self {
        const {
            assert!(N.is_power_of_two() && N >= 2, "SpscRing capacity must be power of 2");
        }
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            buf: [const { UnsafeCell::new(MaybeUninit::uninit()) }; N],
        }
    }

    #[inline]
    pub fn push(&self, item: T) -> Result<(), T> {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= N {
            return Err(item);
        }
        let slot = self.buf[head & (N - 1)].get();
        // SAFETY: Only the single producer writes to `head` when slot is unoccupied.
        unsafe { (*slot).write(item) };
        self.head.store(head.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    #[inline]
    pub fn pop(&self) -> Option<T> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        let slot = self.buf[tail & (N - 1)].get();
        // SAFETY: Only the single consumer reads from `tail` after producer Release.
        let val = unsafe { (*slot).assume_init_read() };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(val)
    }

    #[inline]
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ---------------------------------------------------------------------------
// Independent Capability-Gated GUI ABI (`Kernel <-> asutra-gui.aui`)
// ---------------------------------------------------------------------------

pub const GUI_ABI_VERSION: u32 = 9;
pub const MAX_TELEMETRY_NODES: usize = 16;

/// Capability-gated framebuffer & HID event ring granted by Ring-0 to `asutra-gui.aui`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GuiSurfaceGrant {
    pub cap: CapabilityToken,
    pub fb: FbInfo,
    pub hid_event_ring: *const SpscRing<IpcMessage, 64>,
}

/// Compact read-only summary of one dynamically discovered hardware node.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TelemetryNodeSummary {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub logical_class: DeviceClass,
    pub irq_vector: u32,
    pub bar0_phys: u64,
}

impl TelemetryNodeSummary {
    pub const fn empty() -> Self {
        Self {
            bus: 0,
            dev: 0,
            func: 0,
            logical_class: DeviceClass::Unknown,
            irq_vector: 0,
            bar0_phys: 0,
        }
    }
}

/// HID & HotPlug opcodes carried inside `SpscRing<IpcMessage, 64>`.
///
/// Canonical Input ABI Contract:
/// - `HID_OP_KEY`: `msg.arg0` = ASCII char (0 when extended-only) | `(ext_keycode << 16)`,
///   `msg.arg1` = canonical modifier bitmask (`KEY_MOD_CTRL=1`, `KEY_MOD_ALT=2`,
///   `KEY_MOD_SHIFT=4`, `KEY_MOD_SUPER=8`, `KEY_MOD_NUMLOCK=16`).
/// - `HID_OP_SCROLL`: `msg.arg0` = horizontal delta (`i32 as i64 as u64`),
///   `msg.arg1` = vertical delta (`i32 as i64 as u64`).
/// - `HID_OP_MOUSE` / `HID_OP_TOUCHPAD`: `msg.payload[0]` packs
///   `dx: i16` (0..16), `dy: i16` (16..32), `buttons: u8` (32..40), `is_relative` (bit 40).
pub const HID_OP_KEY: u32 = 0x484B_0001;
pub const HID_OP_MOUSE: u32 = 0x484D_0002;
pub const HID_OP_HOTPLUG: u32 = 0x4850_0003;
pub const HID_OP_HEARTBEAT: u32 = 0x4842_0004;
pub const HID_OP_TOUCHPAD: u32 = 0x4854_0005;
pub const HID_OP_SCROLL: u32 = 0x4853_0006;

/// Canonical keyboard modifier bits carried in `msg.arg1` (`HID_OP_KEY`) and `AppAbiRequest::key_mods`.
pub const KEY_MOD_CTRL: u8 = 1 << 0;
pub const KEY_MOD_ALT: u8 = 1 << 1;
pub const KEY_MOD_SHIFT: u8 = 1 << 2;
pub const KEY_MOD_SUPER: u8 = 1 << 3;
pub const KEY_MOD_NUMLOCK: u8 = 1 << 4;

/// Canonical extended & numpad keycodes (`KEY_EXT_BASE + code`).
pub const KEY_EXT_BASE: u16 = 0xE000;
pub const KEY_EXT_UP: u16 = KEY_EXT_BASE + 0x01;
pub const KEY_EXT_DOWN: u16 = KEY_EXT_BASE + 0x02;
pub const KEY_EXT_LEFT: u16 = KEY_EXT_BASE + 0x03;
pub const KEY_EXT_RIGHT: u16 = KEY_EXT_BASE + 0x04;
pub const KEY_EXT_HOME: u16 = KEY_EXT_BASE + 0x05;
pub const KEY_EXT_END: u16 = KEY_EXT_BASE + 0x06;
pub const KEY_EXT_PGUP: u16 = KEY_EXT_BASE + 0x07;
pub const KEY_EXT_PGDN: u16 = KEY_EXT_BASE + 0x08;
pub const KEY_EXT_INSERT: u16 = KEY_EXT_BASE + 0x09;
pub const KEY_EXT_DELETE: u16 = KEY_EXT_BASE + 0x0A;
pub const KEY_EXT_ESC: u16 = KEY_EXT_BASE + 0x0B;
pub const KEY_EXT_TAB: u16 = KEY_EXT_BASE + 0x0C;
pub const KEY_EXT_ENTER: u16 = KEY_EXT_BASE + 0x0D;
pub const KEY_EXT_BACKSPACE: u16 = KEY_EXT_BASE + 0x0E;
pub const KEY_EXT_RCTRL: u16 = KEY_EXT_BASE + 0x10;
pub const KEY_EXT_RALT: u16 = KEY_EXT_BASE + 0x11;
pub const KEY_EXT_SUPER: u16 = KEY_EXT_BASE + 0x12;
pub const KEY_NUMPAD_MUL: u16 = KEY_EXT_BASE + 0x20;
pub const KEY_NUMPAD_DIV: u16 = KEY_EXT_BASE + 0x21;
pub const KEY_NUMPAD_SUB: u16 = KEY_EXT_BASE + 0x22;
pub const KEY_NUMPAD_ADD: u16 = KEY_EXT_BASE + 0x23;
pub const KEY_NUMPAD_DOT: u16 = KEY_EXT_BASE + 0x24;
pub const KEY_NUMPAD_0: u16 = KEY_EXT_BASE + 0x30;
pub const KEY_NUMPAD_1: u16 = KEY_EXT_BASE + 0x31;
pub const KEY_NUMPAD_2: u16 = KEY_EXT_BASE + 0x32;
pub const KEY_NUMPAD_3: u16 = KEY_EXT_BASE + 0x33;
pub const KEY_NUMPAD_4: u16 = KEY_EXT_BASE + 0x34;
pub const KEY_NUMPAD_5: u16 = KEY_EXT_BASE + 0x35;
pub const KEY_NUMPAD_6: u16 = KEY_EXT_BASE + 0x36;
pub const KEY_NUMPAD_7: u16 = KEY_EXT_BASE + 0x37;
pub const KEY_NUMPAD_8: u16 = KEY_EXT_BASE + 0x38;
pub const KEY_NUMPAD_9: u16 = KEY_EXT_BASE + 0x39;

/// HAL Live Device Registry ("LDR2" v2) constants.
pub const LIVE_REGISTRY_MAGIC: u32 = 0x4C44_5232; // "LDR2"
pub const LIVE_REGISTRY_VERSION: u32 = 2;

/// Lifecycle state tracked per slot inside `LiveDeviceRegistry`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceLifecycleState {
    Empty = 0,
    Discovered = 1,
    Probing = 2,
    Bound = 3,
    Active = 4,
    Detached = 5,
    Quarantined = 6,
    Error = 7,
}

/// Discovery bus source recorded per slot inside `LiveDeviceRegistry`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveryBusSource {
    Unknown = 0,
    Pcie = 1,
    AcpiAml = 2,
    DtbFdt = 3,
    DirectPort = 4,
    UsbRoot = 5,
    I2cChild = 6,
    CustomMmio = 7,
}

/// Fixed-size resource BAR/IO descriptor stored in `UniversalDeviceSlot`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceBarResource {
    pub phys_addr: u64,
    pub size: u64,
    pub flags: u32,
    pub is_io: u8,
    pub is_64bit: u8,
    pub is_prefetchable: u8,
    pub active: u8,
}

impl DeviceBarResource {
    pub const fn empty() -> Self {
        Self {
            phys_addr: 0,
            size: 0,
            flags: 0,
            is_io: 0,
            is_64bit: 0,
            is_prefetchable: 0,
            active: 0,
        }
    }
}

/// CPU/ISA topology summary frozen inside `LiveDeviceRegistry`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTopologySummary {
    pub isa_id: u32,
    pub logical_cores: u16,
    pub package_count: u16,
    pub timer_freq_hz: u64,
    pub intc_base: u64,
    pub timer_base: u64,
    pub ecam_base: u64,
    pub features: u64,
}

impl CpuTopologySummary {
    pub const fn empty() -> Self {
        Self {
            isa_id: 0,
            logical_cores: 1,
            package_count: 1,
            timer_freq_hz: 0,
            intc_base: 0,
            timer_base: 0,
            ecam_base: 0,
            features: 0,
        }
    }
}

/// Single zero-filter live device slot in the HAL registry (`LiveDeviceRegistry`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UniversalDeviceSlot {
    pub capability_token: u64,
    pub nonce: u32,
    pub slot_generation: u32,
    pub lifecycle: DeviceLifecycleState,
    pub bus_source: DiscoveryBusSource,
    pub class_code: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub bar_count: u8,
    pub usb_port_num: u8,
    pub usb_slot_id: u8,
    pub hid_protocol: u8,
    pub _pad0: u8,
    pub vendor_id: u16,
    pub device_id: u16,
    pub i2c_slave_addr: u16,
    pub hid_descr_addr: u16,
    pub _pad1: u16,
    pub irq_line: u32,
    pub gsi: u32,
    pub segment_group: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub _pad2: [u8; 7],
    pub bars: [DeviceBarResource; 6],
    pub raw_identifier: [u8; 64],
}

impl UniversalDeviceSlot {
    pub const fn empty() -> Self {
        Self {
            capability_token: 0,
            nonce: 0,
            slot_generation: 0,
            lifecycle: DeviceLifecycleState::Empty,
            bus_source: DiscoveryBusSource::Unknown,
            class_code: 0,
            subclass: 0,
            prog_if: 0,
            bar_count: 0,
            usb_port_num: 0,
            usb_slot_id: 0,
            hid_protocol: 0,
            _pad0: 0,
            vendor_id: 0,
            device_id: 0,
            i2c_slave_addr: 0,
            hid_descr_addr: 0,
            _pad1: 0,
            irq_line: 0,
            gsi: 0,
            segment_group: 0,
            bus: 0,
            device: 0,
            function: 0,
            _pad2: [0; 7],
            bars: [DeviceBarResource::empty(); 6],
            raw_identifier: [0; 64],
        }
    }
}

/// Zero-heap dynamic-capacity HAL Live Device Registry ("LDR2" v2) header.
/// Immediately followed in contiguous memory by `capacity` `UniversalDeviceSlot` entries
/// (`total_bytes = size_of::<Self>() + capacity * size_of::<UniversalDeviceSlot>()`).
/// Shared with drivers via `DriverAbiRequest::live_registry_ptr`.
#[repr(C, align(64))]
pub struct LiveDeviceRegistry {
    pub magic: u32,
    pub version: u32,
    pub active_count: u32,
    pub capacity: u32,
    pub total_bytes: u32,
    pub boot_attempts: u32,
    pub generation_seq: core::sync::atomic::AtomicU64,
    pub last_probed_slot: u32,
    pub recovery_level: u32,
    pub _pad_hdr: [u8; 8],
    pub board_signature: [u8; 32],
    pub hmac_signature: [u8; 32],
    pub cpu_topology: CpuTopologySummary,
    pub _tail_pad: [u8; 32],
}

impl LiveDeviceRegistry {
    pub const fn empty() -> Self {
        Self {
            magic: LIVE_REGISTRY_MAGIC,
            version: LIVE_REGISTRY_VERSION,
            active_count: 0,
            capacity: 0,
            total_bytes: core::mem::size_of::<Self>() as u32,
            boot_attempts: 0,
            generation_seq: core::sync::atomic::AtomicU64::new(0),
            last_probed_slot: 0,
            recovery_level: 0,
            _pad_hdr: [0; 8],
            board_signature: [0; 32],
            hmac_signature: [0; 32],
            cpu_topology: CpuTopologySummary::empty(),
            _tail_pad: [0; 32],
        }
    }

    /// Computes exact contiguous byte size for header + `capacity` dynamic slots.
    #[inline]
    pub fn total_bytes_for_capacity(capacity: usize) -> Option<usize> {
        let slots_bytes = capacity.checked_mul(core::mem::size_of::<UniversalDeviceSlot>())?;
        let total = core::mem::size_of::<Self>().checked_add(slots_bytes)?;
        if total > u32::MAX as usize {
            None
        } else {
            Some(total)
        }
    }

    #[inline]
    pub fn is_valid_header(&self) -> bool {
        if self.magic != LIVE_REGISTRY_MAGIC || self.version != LIVE_REGISTRY_VERSION {
            return false;
        }
        let Some(expected_total) = Self::total_bytes_for_capacity(self.capacity as usize) else {
            return false;
        };
        (self.total_bytes as usize) >= expected_total && self.active_count <= self.capacity
    }

    /// Returns a read-only slice over the contiguous variable-length slot array (`0..capacity`).
    /// Performs strict pointer, alignment, and `total_bytes` bounds checks before constructing the slice.
    #[inline]
    pub fn slots_slice(&self) -> &[UniversalDeviceSlot] {
        if !self.is_valid_header() || self.capacity == 0 {
            return &[];
        }
        let hdr_sz = core::mem::size_of::<Self>();
        let cap = self.capacity as usize;
        let Some(slots_bytes) = cap.checked_mul(core::mem::size_of::<UniversalDeviceSlot>()) else {
            return &[];
        };
        if hdr_sz.saturating_add(slots_bytes) > self.total_bytes as usize {
            return &[];
        }
        let ptr = unsafe { (self as *const Self).cast::<u8>().add(hdr_sz) }
            .cast::<UniversalDeviceSlot>();
        if ptr.is_null()
            || (ptr as usize) < 0x1000
            || (ptr as usize) % core::mem::align_of::<UniversalDeviceSlot>() != 0
        {
            return &[];
        }
        // SAFETY: Caller allocated `total_bytes >= size_of::<Self>() + capacity * size_of::<UniversalDeviceSlot>()`
        // as contiguous aligned memory immediately following the header.
        unsafe { core::slice::from_raw_parts(ptr, cap) }
    }

    /// Returns a mutable slice over the contiguous variable-length slot array (`0..capacity`).
    /// Performs strict pointer, alignment, and `total_bytes` bounds checks before constructing the slice.
    #[inline]
    pub fn slots_mut_slice(&mut self) -> &mut [UniversalDeviceSlot] {
        if !self.is_valid_header() || self.capacity == 0 {
            return &mut [];
        }
        let hdr_sz = core::mem::size_of::<Self>();
        let cap = self.capacity as usize;
        let Some(slots_bytes) = cap.checked_mul(core::mem::size_of::<UniversalDeviceSlot>()) else {
            return &mut [];
        };
        if hdr_sz.saturating_add(slots_bytes) > self.total_bytes as usize {
            return &mut [];
        }
        let ptr = unsafe { (self as *mut Self).cast::<u8>().add(hdr_sz) }
            .cast::<UniversalDeviceSlot>();
        if ptr.is_null()
            || (ptr as usize) < 0x1000
            || (ptr as usize) % core::mem::align_of::<UniversalDeviceSlot>() != 0
        {
            return &mut [];
        }
        // SAFETY: Caller exclusively holds `&mut Self` over `total_bytes` contiguous aligned memory.
        unsafe { core::slice::from_raw_parts_mut(ptr, cap) }
    }
}

/// Pure `#![no_std]`, zero-heap SHA-256 implementation (FIPS 180-4).
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let process_block = |state: &mut [u32; 8], blk: &[u8; 64]| {
        let mut w = [0u32; 64];
        let mut i = 0usize;
        while i < 16 {
            w[i] = black_box(u32::from_be_bytes([
                black_box(blk[i * 4]),
                black_box(blk[i * 4 + 1]),
                black_box(blk[i * 4 + 2]),
                black_box(blk[i * 4 + 3]),
            ]));
            i += 1;
        }
        while i < 64 {
            let w15 = black_box(w[i - 15]);
            let w2 = black_box(w[i - 2]);
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            w[i] = black_box(
                black_box(w[i - 16])
                    .wrapping_add(s0)
                    .wrapping_add(black_box(w[i - 7]))
                    .wrapping_add(s1),
            );
            i += 1;
        }
        let mut a = black_box(state[0]);
        let mut b = black_box(state[1]);
        let mut c = black_box(state[2]);
        let mut d = black_box(state[3]);
        let mut e = black_box(state[4]);
        let mut f = black_box(state[5]);
        let mut g = black_box(state[6]);
        let mut hh = black_box(state[7]);
        i = 0;
        while i < 64 {
            let big_s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(big_s1)
                .wrapping_add(ch)
                .wrapping_add(black_box(K[i]))
                .wrapping_add(black_box(w[i]));
            let big_s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = big_s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = black_box(d.wrapping_add(temp1));
            d = c;
            c = b;
            b = a;
            a = black_box(temp1.wrapping_add(temp2));
            i += 1;
        }
        state[0] = black_box(state[0].wrapping_add(a));
        state[1] = black_box(state[1].wrapping_add(b));
        state[2] = black_box(state[2].wrapping_add(c));
        state[3] = black_box(state[3].wrapping_add(d));
        state[4] = black_box(state[4].wrapping_add(e));
        state[5] = black_box(state[5].wrapping_add(f));
        state[6] = black_box(state[6].wrapping_add(g));
        state[7] = black_box(state[7].wrapping_add(hh));
    };

    let mut off = 0usize;
    let mut blk = [0u8; 64];
    while off + 64 <= data.len() {
        let mut b = 0usize;
        while b < 64 {
            blk[b] = black_box(data[off + b]);
            b += 1;
        }
        process_block(&mut h, &blk);
        off += 64;
    }

    let rem = data.len() - off;
    blk = [0u8; 64];
    let mut r = 0usize;
    while r < rem {
        blk[r] = black_box(data[off + r]);
        r += 1;
    }
    blk[rem] = 0x80;
    if rem >= 56 {
        process_block(&mut h, &blk);
        blk = [0u8; 64];
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    blk[56..64].copy_from_slice(&bit_len.to_be_bytes());
    process_block(&mut h, &blk);

    let mut out = [0u8; 32];
    let mut j = 0usize;
    while j < 8 {
        let be = black_box(h[j]).to_be_bytes();
        out[j * 4] = black_box(be[0]);
        out[j * 4 + 1] = black_box(be[1]);
        out[j * 4 + 2] = black_box(be[2]);
        out[j * 4 + 3] = black_box(be[3]);
        j += 1;
    }
    out
}

/// Pure `#![no_std]`, zero-heap HMAC-SHA256 (RFC 2104) with fixed stack buffers.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let kh = sha256_digest(key);
        k_block[..32].copy_from_slice(&kh);
    } else {
        let mut i = 0usize;
        while i < key.len() {
            k_block[i] = black_box(key[i]);
            i += 1;
        }
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    let mut i = 0usize;
    while i < 64 {
        let kb = black_box(k_block[i]);
        ipad[i] = black_box(kb ^ 0x36);
        opad[i] = black_box(kb ^ 0x5C);
        i += 1;
    }

    // Streaming inner hash using two-step fixed-size SHA-256 wrapper
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let compress = |state: &mut [u32; 8], blk: &[u8; 64]| {
        let mut w = [0u32; 64];
        let mut t = 0usize;
        while t < 16 {
            w[t] = black_box(u32::from_be_bytes([
                black_box(blk[t * 4]),
                black_box(blk[t * 4 + 1]),
                black_box(blk[t * 4 + 2]),
                black_box(blk[t * 4 + 3]),
            ]));
            t += 1;
        }
        while t < 64 {
            let w15 = black_box(w[t - 15]);
            let w2 = black_box(w[t - 2]);
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            w[t] = black_box(
                black_box(w[t - 16])
                    .wrapping_add(s0)
                    .wrapping_add(black_box(w[t - 7]))
                    .wrapping_add(s1),
            );
            t += 1;
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) = (
            black_box(state[0]),
            black_box(state[1]),
            black_box(state[2]),
            black_box(state[3]),
            black_box(state[4]),
            black_box(state[5]),
            black_box(state[6]),
            black_box(state[7]),
        );
        t = 0;
        while t < 64 {
            let big_s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(big_s1)
                .wrapping_add(ch)
                .wrapping_add(black_box(K[t]))
                .wrapping_add(black_box(w[t]));
            let big_s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = big_s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = black_box(d.wrapping_add(temp1));
            d = c;
            c = b;
            b = a;
            a = black_box(temp1.wrapping_add(temp2));
            t += 1;
        }
        state[0] = black_box(state[0].wrapping_add(a));
        state[1] = black_box(state[1].wrapping_add(b));
        state[2] = black_box(state[2].wrapping_add(c));
        state[3] = black_box(state[3].wrapping_add(d));
        state[4] = black_box(state[4].wrapping_add(e));
        state[5] = black_box(state[5].wrapping_add(f));
        state[6] = black_box(state[6].wrapping_add(g));
        state[7] = black_box(state[7].wrapping_add(hh));
    };

    let mut ih: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    compress(&mut ih, &ipad);
    let mut off = 0usize;
    let mut blk = [0u8; 64];
    while off + 64 <= msg.len() {
        let mut b = 0usize;
        while b < 64 {
            blk[b] = black_box(msg[off + b]);
            b += 1;
        }
        compress(&mut ih, &blk);
        off += 64;
    }
    let rem = msg.len() - off;
    blk = [0u8; 64];
    let mut r = 0usize;
    while r < rem {
        blk[r] = black_box(msg[off + r]);
        r += 1;
    }
    blk[rem] = 0x80;
    if rem >= 56 {
        compress(&mut ih, &blk);
        blk = [0u8; 64];
    }
    let inner_bits = (64u64.wrapping_add(msg.len() as u64)).wrapping_mul(8);
    blk[56..64].copy_from_slice(&inner_bits.to_be_bytes());
    compress(&mut ih, &blk);

    let mut inner = [0u8; 32];
    let mut j = 0usize;
    while j < 8 {
        let be = black_box(ih[j]).to_be_bytes();
        inner[j * 4] = black_box(be[0]);
        inner[j * 4 + 1] = black_box(be[1]);
        inner[j * 4 + 2] = black_box(be[2]);
        inner[j * 4 + 3] = black_box(be[3]);
        j += 1;
    }

    let mut outer_buf = [0u8; 96];
    let mut k = 0usize;
    while k < 64 {
        outer_buf[k] = black_box(opad[k]);
        k += 1;
    }
    let mut m = 0usize;
    while m < 32 {
        outer_buf[64 + m] = black_box(inner[m]);
        m += 1;
    }
    sha256_digest(&outer_buf)
}

/// Constant-time 32-byte digest comparison.
#[inline]
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    let mut i = 0usize;
    while i < 32 {
        diff |= a[i] ^ b[i];
        i += 1;
    }
    diff == 0
}


/// Out-of-band GUI & Ring-3 App coordination opcodes carried over `SpscRing<IpcMessage, 64>`.
pub const ABI_OP_ATTACH_APP_SURFACE: u32 = 0x4145_5001;
pub const APP_IPC_OP_THEME_CYCLE: u32 = 0x4150_0001;
pub const APP_IPC_OP_VFS_SYNC: u32 = 0x4150_0002;
pub const APP_IPC_OP_NAV_URL: u32 = 0x4150_0003;
pub const APP_IPC_OP_LAUNCH_WIZARD: u32 = 0x4150_0004;
pub const APP_IPC_OP_LAUNCH_APP: u32 = 0x4150_0005;
pub const APP_IPC_OP_DRIVER_RELOAD: u32 = 0x4150_0006;
pub const APP_IPC_OP_DRIVER_DISABLE: u32 = 0x4150_0007;
pub const APP_IPC_OP_BG_COLOR: u32 = 0x4150_0008;
pub const APP_IPC_OP_CAP_TOGGLE: u32 = 0x4150_0009;
pub const APM_IPC_OP_INSTALL: u32 = 0x4150_4D01;
pub const APM_IPC_OP_REMOVE: u32 = 0x4150_4D02;
pub const APM_IPC_OP_LIST: u32 = 0x4150_4D03;
pub const APM_IPC_OP_INFO: u32 = 0x4150_4D04;
pub const APM_IPC_OP_SHORTCUT_UPDATE: u32 = 0x4150_4D05;
pub const APM_IPC_OP_STATUS: u32 = 0x4150_4D06;
pub const ABI_OP_DEVICE_ADDED: u32 = 0x4445_0001;
pub const ABI_OP_DEVICE_REMOVED: u32 = 0x4445_0002;

/// Unified Package Manager (`apm`) & Setup Wizard flags.
pub const APM_FLAG_CREATE_SHORTCUT: u32 = 1 << 0;
pub const APM_FLAG_DRIVER: u32 = 1 << 1;
pub const APM_FLAG_APP: u32 = 1 << 2;
pub const APM_FLAG_INSTALLED: u32 = 1 << 3;
pub const APM_FLAG_SHORTCUT_REMOVE: u32 = 1 << 4;
pub const APM_FLAG_DYNAMIC_LOAD: u32 = 1 << 5;
pub const APM_MAX_PACKAGES: usize = 32;
pub const APM_MAX_SHORTCUTS: usize = 16;

/// Packs up to 24 ASCII bytes of a package/app name into 3 `u64` IPC payload slots.
#[inline]
pub const fn apm_pack_name24(name: &[u8]) -> [u64; 3] {
    let mut b = [0u8; 24];
    let mut i = 0usize;
    let lim = if name.len() < 24 { name.len() } else { 24 };
    while i < lim {
        b[i] = name[i];
        i += 1;
    }
    [
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
        u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
    ]
}

/// Unpacks a 24-byte ASCII name from 3 `u64` IPC payload slots, returning `(bytes, len)`.
#[inline]
pub const fn apm_unpack_name24(payload: [u64; 3]) -> ([u8; 24], usize) {
    let p0 = payload[0].to_le_bytes();
    let p1 = payload[1].to_le_bytes();
    let p2 = payload[2].to_le_bytes();
    let b = [
        p0[0], p0[1], p0[2], p0[3], p0[4], p0[5], p0[6], p0[7],
        p1[0], p1[1], p1[2], p1[3], p1[4], p1[5], p1[6], p1[7],
        p2[0], p2[1], p2[2], p2[3], p2[4], p2[5], p2[6], p2[7],
    ];
    let mut len = 0usize;
    while len < 24 && b[len] != 0 {
        len += 1;
    }
    (b, len)
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApmOp {
    Install = 1,
    Remove = 2,
    List = 3,
    Info = 4,
    ShortcutSet = 5,
    ShortcutRemove = 6,
    ShortcutList = 7,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ApmPackageEntry {
    pub magic: [u8; 4],
    pub flags: u32,
    pub size_bytes: u32,
    pub required_caps: u32,
    pub crc32: u32,
    pub version: u32,
    pub name_len: u8,
    pub class_code: u8,
    pub active: u8,
    pub _pad: u8,
    pub name: [u8; 24],
}

impl ApmPackageEntry {
    pub const fn empty() -> Self {
        Self {
            magic: [0; 4],
            flags: 0,
            size_bytes: 0,
            required_caps: 0,
            crc32: 0,
            version: 9,
            name_len: 0,
            class_code: 0,
            active: 0,
            _pad: 0,
            name: [0; 24],
        }
    }

    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(24)]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DesktopShortcutEntry {
    pub active: u8,
    pub icon_kind: u8, // 0=App(.aep), 1=Driver(.adm), 2=System
    pub name_len: u8,
    pub _pad: u8,
    pub x: i32,
    pub y: i32,
    pub flags: u32,
    pub name: [u8; 24],
}

impl DesktopShortcutEntry {
    pub const fn empty() -> Self {
        Self {
            active: 0,
            icon_kind: 0,
            name_len: 0,
            _pad: 0,
            x: 0,
            y: 0,
            flags: 0,
            name: [0; 24],
        }
    }

    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(24)]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ApmControlRequest {
    pub abi_version: u32,
    pub op: u32,
    pub flags: u32,
    pub size_bytes: u32,
    pub required_caps: u32,
    pub crc32: u32,
    pub class_code: u8,
    pub name_len: u8,
    pub result_count: u16,
    pub name: [u8; 24],
    pub packages: [ApmPackageEntry; APM_MAX_PACKAGES],
    pub shortcuts: [DesktopShortcutEntry; APM_MAX_SHORTCUTS],
}

impl ApmControlRequest {
    pub const fn empty() -> Self {
        Self {
            abi_version: ABANTO_ABI_VERSION,
            op: 0,
            flags: 0,
            size_bytes: 0,
            required_caps: 0,
            crc32: 0,
            class_code: 0,
            name_len: 0,
            result_count: 0,
            name: [0; 24],
            packages: [ApmPackageEntry::empty(); APM_MAX_PACKAGES],
            shortcuts: [DesktopShortcutEntry::empty(); APM_MAX_SHORTCUTS],
        }
    }

    pub fn set_name(&mut self, s: &[u8]) {
        let n = s.len().min(24);
        self.name = [0; 24];
        self.name[..n].copy_from_slice(&s[..n]);
        self.name_len = n as u8;
    }
}

/// Unified Power Management syscall, IOCTL, and GUI IPC opcodes.
pub const SYS_DEV_IOCTL: u32 = 0x5359_4449;
pub const DEV_IOCTL_POWER: u32 = 0x5057_5201;
pub const DEV_IOCTL_POWER_PREPARE: u32 = 0x5057_5202;
pub const ABI_OP_POWER_STATE: u32 = 0x5057_5203;
pub const GUI_IPC_OP_POWER_EVENT: u32 = 0x4755_0004;

/// Reserved invalid dynamic driver ID (`0` is never assigned by `DriverSlotTable`).
pub const INVALID_DRIVER_ID: u32 = 0;
pub const MAX_DRIVER_SLOTS: usize = 64;

/// Generation-tagged dynamic driver handle: `(generation: u16 << 16) | (slot_index: u16)`.
/// Valid handles always carry `generation >= 1` so `raw() != INVALID_DRIVER_ID`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriverHandle(pub u32);

impl DriverHandle {
    pub const INVALID: Self = Self(INVALID_DRIVER_ID);

    #[inline]
    pub const fn encode(generation: u16, slot_index: u16) -> Option<Self> {
        if generation == 0 {
            return None;
        }
        let raw = ((generation as u32) << 16) | (slot_index as u32);
        if raw == INVALID_DRIVER_ID {
            None
        } else {
            Some(Self(raw))
        }
    }

    #[inline]
    pub const fn from_raw(raw: u32) -> Option<Self> {
        if raw == INVALID_DRIVER_ID || ((raw >> 16) as u16) == 0 {
            None
        } else {
            Some(Self(raw))
        }
    }

    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn generation(self) -> u16 {
        (self.0 >> 16) as u16
    }

    #[inline]
    pub const fn slot_index(self) -> u16 {
        (self.0 & 0xFFFF) as u16
    }

    #[inline]
    pub const fn is_valid(self) -> bool {
        self.0 != INVALID_DRIVER_ID && self.generation() != 0
    }
}

/// Lightweight live hot-plug broadcast event shared with OS, GUI, and `.aep` apps.
#[repr(C, u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceEvent {
    Added { driver_id: u32, class_code: u8 } = 1,
    Removed { driver_id: u32 } = 2,
}

impl DeviceEvent {
    #[inline]
    pub const fn driver_id(self) -> u32 {
        match self {
            Self::Added { driver_id, .. } => driver_id,
            Self::Removed { driver_id } => driver_id,
        }
    }

    #[inline]
    pub const fn to_ipc_message(self, token: CapabilityToken) -> IpcMessage {
        let mut msg = IpcMessage::empty();
        msg.src_pid = 2;
        msg.dst_pid = 3;
        msg.cap_slot = token.slot_id;
        msg.token = token;
        match self {
            Self::Added { driver_id, class_code } => {
                msg.opcode = ABI_OP_DEVICE_ADDED;
                msg.payload_crc = driver_id;
                msg.arg0 = driver_id as u64;
                msg.arg1 = class_code as u64;
                msg.payload[0] = ((class_code as u64) << 32) | 1u64;
            }
            Self::Removed { driver_id } => {
                msg.opcode = ABI_OP_DEVICE_REMOVED;
                msg.payload_crc = driver_id;
                msg.arg0 = driver_id as u64;
                msg.arg1 = 0;
                msg.payload[0] = 0;
            }
        }
        msg
    }

    #[inline]
    pub const fn from_ipc_message(msg: &IpcMessage) -> Option<Self> {
        if msg.opcode == ABI_OP_DEVICE_ADDED {
            let driver_id = msg.arg0 as u32;
            if driver_id == INVALID_DRIVER_ID {
                return None;
            }
            Some(Self::Added {
                driver_id,
                class_code: (msg.arg1 & 0xFF) as u8,
            })
        } else if msg.opcode == ABI_OP_DEVICE_REMOVED {
            let driver_id = msg.arg0 as u32;
            if driver_id == INVALID_DRIVER_ID {
                return None;
            }
            Some(Self::Removed { driver_id })
        } else {
            None
        }
    }
}

/// Block-device atomic write-back function exported across `OS <-> Driver` boundary.
#[cfg(target_arch = "x86_64")]
pub type BlockWriteFn = extern "sysv64" fn(*const CapabilityToken, u64, *const u8, usize) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type BlockWriteFn = extern "C" fn(*const CapabilityToken, u64, *const u8, usize) -> i32;

/// Canonical ABI entry function pointer for standalone `.adm` drivers.
#[cfg(target_arch = "x86_64")]
pub type DriverAbiEntryFn = extern "sysv64" fn(*mut DriverAbiRequest) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type DriverAbiEntryFn = extern "C" fn(*mut DriverAbiRequest) -> i32;

/// Canonical ABI hot-plug callback pointer for `.adm` drivers.
#[cfg(target_arch = "x86_64")]
pub type DriverHotplugFn = extern "sysv64" fn(*const HotPlugEvent) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type DriverHotplugFn = extern "C" fn(*const HotPlugEvent) -> i32;

/// Canonical ABI clean device detach/cleanup callback pointer for `.adm` drivers.
#[cfg(target_arch = "x86_64")]
pub type DriverDetachFn = extern "sysv64" fn(driver_id: u32) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type DriverDetachFn = extern "C" fn(driver_id: u32) -> i32;

/// Canonical ABI entry function pointer for standalone `abanto-os.aos`.
#[cfg(target_arch = "x86_64")]
pub type OsAbiEntryFn = extern "sysv64" fn(*mut OsAbiRequest) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type OsAbiEntryFn = extern "C" fn(*mut OsAbiRequest) -> i32;

/// Driver module (`abanto-drivers.adm` / `/driver/*.adm`) ABI operations.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverAbiOp {
    BindAll = 1,
    HotPlug = 2,
    PollHid = 3,
    BlockWrite = 4,
    InitWithServices = 5,
    Detach = 6,
    PowerTransition = 7,
    OnPowerStateChange = 8,
}

/// Request block passed to standalone `.adm` driver modules (`ET_DYN` ELF64 PIE).
/// Fields 0..144 are permanently frozen; extensions may only append after `_reserved`
/// and increase `struct_size`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DriverAbiRequest {
    pub abi_version: u32,
    pub op: u32,
    pub result: i32,
    pub bound_count: u32,
    pub lba: u64,
    pub buf_len: u64,
    pub token: CapabilityToken,
    pub hotplug: HotPlugEvent,
    pub profile_ptr: *const SavedHardwareProfile,
    pub hid_ring: *const SpscRing<IpcMessage, 64>,
    pub buf_ptr: *const u8,
    pub struct_size: u32,
    pub _reserved: u32,
    /// Appended after frozen fields `0..144`: pointer to the HAL `LiveDeviceRegistry` (LDR2 v2).
    pub live_registry_ptr: *const LiveDeviceRegistry,
}

impl DriverAbiRequest {
    pub const fn empty() -> Self {
        Self {
            abi_version: ABANTO_ABI_VERSION,
            op: 0,
            result: 0,
            bound_count: 0,
            lba: 0,
            buf_len: 0,
            token: CapabilityToken::empty(),
            hotplug: HotPlugEvent {
                kind: HotPlugKind::PcieHotPlug,
                attached: 0,
                port_id: 0,
                generation: 0,
                token: CapabilityToken::empty(),
            },
            profile_ptr: core::ptr::null(),
            hid_ring: core::ptr::null(),
            buf_ptr: core::ptr::null(),
            struct_size: core::mem::size_of::<Self>() as u32,
            _reserved: 0,
            live_registry_ptr: core::ptr::null(),
        }
    }

    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }
}

/// OS service (`abanto-os.aos`) ABI operations.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsAbiOp {
    InitSmp = 1,
    Afs24Persist = 2,
    SpawnAep = 3,
    ListVfs = 4,
    HotPlugNotify = 5,
    PollHotPlug = 6,
    DevIoctl = 7,
    PowerControl = 8,
    ApmControl = 9,
}

/// C-ABI descriptor of an active Ring-3 `.aep` application endpoint registered with `abanto-os.aos`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OsAppEndpointDesc {
    pub pid: u16,
    pub active: u8,
    pub _pad: u8,
    pub entry_addr: u64,
    pub surface: AppSurfaceGrant,
}

impl OsAppEndpointDesc {
    pub const fn empty() -> Self {
        Self {
            pid: 0,
            active: 0,
            _pad: 0,
            entry_addr: 0,
            surface: AppSurfaceGrant::empty(),
        }
    }
}

/// C-ABI hot-plug coordinator bridge passed to `abanto-os.aos` (`OsAbiOp::PollHotPlug`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OsHotPlugBridge {
    pub abi_version: u32,
    pub struct_size: u32,
    pub hotplug_ring: *const SpscRing<HotPlugEvent, 64>,
    pub persist_ring: *const SpscRing<IpcMessage, 32>,
    pub gui_event_ring: *const SpscRing<IpcMessage, 64>,
    pub driver_entry_addr: u64,
    pub block_write_addr: u64,
    pub profile_ptr: *const SavedHardwareProfile,
    pub cache_ptr: *const NativeCacheHeader,
    pub telemetry_ptr: *const KernelTelemetryView,
    pub vfs_ptr: *const VfsDirSnapshot,
    pub max_iterations: u32,
    pub events_processed: u32,
}

impl OsHotPlugBridge {
    pub const fn empty() -> Self {
        Self {
            abi_version: ABANTO_ABI_VERSION,
            struct_size: core::mem::size_of::<Self>() as u32,
            hotplug_ring: core::ptr::null(),
            persist_ring: core::ptr::null(),
            gui_event_ring: core::ptr::null(),
            driver_entry_addr: 0,
            block_write_addr: 0,
            profile_ptr: core::ptr::null(),
            cache_ptr: core::ptr::null(),
            telemetry_ptr: core::ptr::null(),
            vfs_ptr: core::ptr::null(),
            max_iterations: 1,
            events_processed: 0,
        }
    }

    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }
}

/// Request block passed to standalone `abanto-os.aos` (`ET_DYN` ELF64 PIE).
/// Fields 0..88 are permanently frozen; extensions may only append after `_reserved`
/// and increase `struct_size`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OsAbiRequest {
    pub abi_version: u32,
    pub op: u32,
    pub smp_cpu_count: u8,
    pub _pad: [u8; 3],
    pub result: i32,
    pub afs24_generation: u32,
    pub active_procs: u32,
    pub storage_cap: CapabilityToken,
    pub profile_ptr: *const SavedHardwareProfile,
    pub cache_ptr: *const NativeCacheHeader,
    pub block_write_addr: u64,
    pub struct_size: u32,
    pub _reserved: u32,
}

impl OsAbiRequest {
    pub const fn empty() -> Self {
        Self {
            abi_version: ABANTO_ABI_VERSION,
            op: 0,
            smp_cpu_count: 1,
            _pad: [0; 3],
            result: 0,
            afs24_generation: 0,
            active_procs: 0,
            storage_cap: CapabilityToken::empty(),
            profile_ptr: core::ptr::null(),
            cache_ptr: core::ptr::null(),
            block_write_addr: 0,
            struct_size: core::mem::size_of::<Self>() as u32,
            _reserved: 0,
        }
    }

    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }
}

/// Read-only hardware discovery telemetry exported across the `Kernel -> GUI` ABI.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KernelTelemetryView {
    pub isa: IsaKind,
    pub kaslr_active: u8,
    pub cache_status: u8,
    pub kernel_is_ir: u8,
    pub smp_cpu_count: u8,
    pub mmu_isolated: u8,
    pub intc_timer_ready: u8,
    pub hotplug_ready: u8,
    pub node_count: u32,
    pub bound_drivers: u32,
    pub afs24_generation: u32,
    pub mmu_mapped_pages: u32,
    pub irq_vectors_configured: u32,
    pub active_tasks: u32,
    pub hid_events_queued: u32,
    pub _pad0: u32,
    pub total_ram_mb: u64,
    pub rsdp_or_dtb_phys: u64,
    pub ecam_base: u64,
    pub intc_base: u64,
    pub timer_base: u64,
    pub profile_crc32: u32,
    pub ir_inst_count: u32,
    pub ir_crc32: u32,
    pub synthesized_bytes: u32,
    pub nodes: [TelemetryNodeSummary; MAX_TELEMETRY_NODES],
}

impl KernelTelemetryView {
    pub const fn empty() -> Self {
        Self {
            isa: IsaKind::Unknown,
            kaslr_active: 0,
            cache_status: 0,
            kernel_is_ir: 0,
            smp_cpu_count: 1,
            mmu_isolated: 0,
            intc_timer_ready: 0,
            hotplug_ready: 0,
            node_count: 0,
            bound_drivers: 0,
            afs24_generation: 0,
            mmu_mapped_pages: 0,
            irq_vectors_configured: 0,
            active_tasks: 0,
            hid_events_queued: 0,
            _pad0: 0,
            total_ram_mb: 0,
            rsdp_or_dtb_phys: 0,
            ecam_base: 0,
            intc_base: 0,
            timer_base: 0,
            profile_crc32: 0,
            ir_inst_count: 0,
            ir_crc32: 0,
            synthesized_bytes: 0,
            nodes: [TelemetryNodeSummary::empty(); MAX_TELEMETRY_NODES],
        }
    }
}

/// Top-level ABI handshake passed from `abanto-kernel.akb` to `asutra_gui_abi_entry`.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct GuiAbiHandshake {
    pub abi_version: u32,
    pub frame_seq: u32,
    pub surface: GuiSurfaceGrant,
    pub telemetry: KernelTelemetryView,
}

impl GuiAbiHandshake {
    #[inline]
    pub fn verify_abi(&self, reported_size: usize) -> i32 {
        if reported_size < core::mem::size_of::<Self>() {
            return AbiStatus::StructSizeMismatch as i32;
        }
        if self.abi_version != ABANTO_ABI_VERSION {
            return AbiStatus::AbiVersionMismatch as i32;
        }
        if !self.surface.cap.has_perm(CapPerm::FB_PRESENT) {
            return AbiStatus::MissingProfileOrCap as i32;
        }
        AbiStatus::Ok as i32
    }
}

/// Function pointer signature for the independent `asutra-gui.aui` module entry point.
#[cfg(target_arch = "x86_64")]
pub type GuiAbiEntryFn = extern "sysv64" fn(*const GuiAbiHandshake) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type GuiAbiEntryFn = extern "C" fn(*const GuiAbiHandshake) -> i32;

// ---------------------------------------------------------------------------
// Independent Ring-3 Application & VFS Snapshot ABI (`OS <-> GUI <-> Apps`)
// ---------------------------------------------------------------------------

pub const MAX_VFS_ENTRIES: usize = 24;
pub const AFS9_SNAP_MAGIC: [u8; 4] = *b"AFS9";

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfsDirKind {
    System = 1,
    Driver = 2,
    App = 3,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VfsDirEntry {
    pub dir_kind: u8,
    pub entry_flags: u8, // bit 0: active, bit 1: directory
    pub name_len: u8,
    pub tag_len: u8,
    pub size_bytes: u32,
    pub crc32: u32,
    pub tag: [u8; 12],
    pub name: [u8; 24],
}

impl VfsDirEntry {
    pub const fn empty() -> Self {
        Self {
            dir_kind: 0,
            entry_flags: 0,
            name_len: 0,
            tag_len: 0,
            size_bytes: 0,
            crc32: 0,
            tag: [0; 12],
            name: [0; 24],
        }
    }

    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(24)]
    }

    pub fn tag_bytes(&self) -> &[u8] {
        &self.tag[..(self.tag_len as usize).min(12)]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VfsDirSnapshot {
    pub magic: [u8; 4],
    pub generation: u32,
    pub count: u32,
    pub active_dir: u8,
    pub _pad: [u8; 3],
    pub entries: [VfsDirEntry; MAX_VFS_ENTRIES],
}

impl VfsDirSnapshot {
    pub const fn empty() -> Self {
        Self {
            magic: AFS9_SNAP_MAGIC,
            generation: 0,
            count: 0,
            active_dir: VfsDirKind::System as u8,
            _pad: [0; 3],
            entries: [VfsDirEntry::empty(); MAX_VFS_ENTRIES],
        }
    }
}

/// Capability-gated Ring-3 `.aep` surface and zero-copy IPC egress descriptor.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AppSurfaceGrant {
    pub cap: CapabilityToken,
    pub pid: u16,
    pub active_dir: u8,
    pub _pad0: u8,
    pub width: u32,
    pub height: u32,
    pub stride_px: u32,
    pub pixels_ptr: *mut u32,
    pub pixel_count: usize,
    pub tx_ring: *const SpscRing<IpcMessage, 64>,
}

impl AppSurfaceGrant {
    pub const fn empty() -> Self {
        Self {
            cap: CapabilityToken::empty(),
            pid: 0,
            active_dir: 1,
            _pad0: 0,
            width: 0,
            height: 0,
            stride_px: 0,
            pixels_ptr: core::ptr::null_mut(),
            pixel_count: 0,
            tx_ring: core::ptr::null(),
        }
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppAbiOp {
    Init = 1,
    TickAndRender = 2,
    InputKey = 3,
    InputPointer = 4,
    VfsSync = 5,
    DeviceHotPlug = 6,
}

/// Capability-gated C ABI request passed to standalone `.aep` application binaries.
/// Fields 0..136 are permanently frozen; extensions may only append after `_reserved`
/// and increase `struct_size`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AppAbiRequest {
    pub abi_version: u32,
    pub op: u32,
    pub result: i32,
    pub flags: u32,
    pub key_char: u8,
    pub key_mods: u8,
    pub pointer_buttons: u8,
    pub _pad0: u8,
    pub pointer_x: i32,
    pub pointer_y: i32,
    pub scroll_dx: i16,
    pub scroll_dy: i16,
    pub theme_id: u32,
    pub surface: AppSurfaceGrant,
    pub telemetry: *const KernelTelemetryView,
    pub vfs: *const VfsDirSnapshot,
    pub struct_size: u32,
    pub _reserved: u32,
    /// Appended after frozen fields `0..136`: canonical extended/numpad keycode (`KEY_EXT_BASE + code`).
    pub ext_keycode: u16,
    pub _ext_pad: [u8; 6],
}

impl AppAbiRequest {
    pub const fn empty() -> Self {
        Self {
            abi_version: ABANTO_ABI_VERSION,
            op: 0,
            result: 0,
            flags: 0,
            key_char: 0,
            key_mods: 0,
            pointer_buttons: 0,
            _pad0: 0,
            pointer_x: 0,
            pointer_y: 0,
            scroll_dx: 0,
            scroll_dy: 0,
            theme_id: 0,
            surface: AppSurfaceGrant::empty(),
            telemetry: core::ptr::null(),
            vfs: core::ptr::null(),
            struct_size: core::mem::size_of::<Self>() as u32,
            _reserved: 0,
            ext_keycode: 0,
            _ext_pad: [0; 6],
        }
    }

    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }
}

#[cfg(target_arch = "x86_64")]
pub type AppAbiEntryFn = extern "sysv64" fn(*mut AppAbiRequest) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type AppAbiEntryFn = extern "C" fn(*mut AppAbiRequest) -> i32;

/// Frozen C-ABI VTable binding all `extern "C"` module entry points and storage callbacks.
/// Existing slots must never be reordered or modified; future slots append into `_reserved`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AbantoAbiVTable {
    pub abi_version: u32,
    pub struct_size: u32,
    pub driver_entry: DriverAbiEntryFn,
    pub driver_hotplug: DriverHotplugFn,
    pub os_entry: OsAbiEntryFn,
    pub gui_entry: GuiAbiEntryFn,
    pub app_entry: AppAbiEntryFn,
    pub block_write: BlockWriteFn,
    pub _reserved: [u64; 4],
}

impl AbantoAbiVTable {
    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }
}

// ---------------------------------------------------------------------------
// Universal PCI Class / Subclass / Prog-IF Matching & Driver Subsystem ABI
// ---------------------------------------------------------------------------

/// Standard PCI Configuration Space Class, Subclass, and Prog-IF constants
/// (`0xFF` represents a wildcard for `node_matches_class`).
#[allow(non_snake_case)]
pub mod PciClass {
    pub const WILDCARD: u8 = 0xFF;

    pub const MASS_STORAGE: u8 = 0x01;
    pub const STORAGE_SCSI_SUB: u8 = 0x00;
    pub const STORAGE_AHCI_SUB: u8 = 0x06;
    pub const STORAGE_AHCI_PIF: u8 = 0x01;
    pub const STORAGE_NVME_SUB: u8 = 0x08;
    pub const STORAGE_NVME_PIF: u8 = 0x02;
    pub const STORAGE_UFS_SUB: u8 = 0x09;

    pub const NETWORK: u8 = 0x02;
    pub const NET_ETHERNET_SUB: u8 = 0x00;
    pub const NET_WIFI_SUB: u8 = 0x80;

    pub const DISPLAY: u8 = 0x03;
    pub const DISPLAY_VGA_SUB: u8 = 0x00;
    pub const DISPLAY_3D_SUB: u8 = 0x02;
    pub const DISPLAY_OTHER_SUB: u8 = 0x80;

    pub const MULTIMEDIA: u8 = 0x04;
    pub const AUDIO_AC97_SUB: u8 = 0x01;
    pub const AUDIO_HDA_SUB: u8 = 0x03;

    pub const INPUT: u8 = 0x09;
    pub const INPUT_KBD_SUB: u8 = 0x00;
    pub const INPUT_MOUSE_SUB: u8 = 0x02;
    pub const INPUT_DIGITIZER_SUB: u8 = 0x05;

    pub const SERIAL_BUS: u8 = 0x0C;
    pub const SERIAL_SMBUS_SUB: u8 = 0x05;
    pub const SERIAL_USB_SUB: u8 = 0x03;
    pub const USB_XHCI_PIF: u8 = 0x30;
    pub const USB_EHCI_PIF: u8 = 0x20;
    pub const SERIAL_I2C_SUB: u8 = 0x80;
}

/// Standardized subsystem categories under which `.adm` drivers register their C-ABI service ops.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubsystemKind {
    Storage = 1,
    UsbHost = 2,
    HidInput = 3,
    Network = 4,
    Audio = 5,
    Display = 6,
    Power = 7,
}

/// Log severity levels accepted by `KernelServiceVTable::klog`.
#[allow(non_snake_case)]
pub mod KlogLevel {
    pub const INFO: u32 = 1;
    pub const WARN: u32 = 2;
    pub const ERROR: u32 = 3;
}

/// Canonical ABI IRQ handler callback registered via `KernelServiceVTable::register_irq`.
#[cfg(target_arch = "x86_64")]
pub type IrqHandlerFn = extern "sysv64" fn(irq_vector: u32, ctx: *mut core::ffi::c_void) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type IrqHandlerFn = extern "C" fn(irq_vector: u32, ctx: *mut core::ffi::c_void) -> i32;

/// Canonical ABI `.adm` universal module init entry point.
#[cfg(target_arch = "x86_64")]
pub type DriverModuleInitFn = extern "sysv64" fn(
    prof: *const SavedHardwareProfile,
    svc: *const KernelServiceVTable,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type DriverModuleInitFn = extern "C" fn(
    prof: *const SavedHardwareProfile,
    svc: *const KernelServiceVTable,
) -> i32;

#[cfg(target_arch = "x86_64")]
pub type KsvcAllocDmaFn = extern "sysv64" fn(size: usize, align: usize, out_phys: *mut u64) -> *mut u8;
#[cfg(not(target_arch = "x86_64"))]
pub type KsvcAllocDmaFn = extern "C" fn(size: usize, align: usize, out_phys: *mut u64) -> *mut u8;

#[cfg(target_arch = "x86_64")]
pub type KsvcFreeDmaFn = extern "sysv64" fn(virt_ptr: *mut u8, size: usize) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type KsvcFreeDmaFn = extern "C" fn(virt_ptr: *mut u8, size: usize) -> i32;

#[cfg(target_arch = "x86_64")]
pub type KsvcMapMmioFn = extern "sysv64" fn(token: *const CapabilityToken, out_virt: *mut u64) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type KsvcMapMmioFn = extern "C" fn(token: *const CapabilityToken, out_virt: *mut u64) -> i32;

#[cfg(target_arch = "x86_64")]
pub type KsvcRegisterIrqFn = extern "sysv64" fn(
    token: *const CapabilityToken,
    irq_vector: u32,
    handler: IrqHandlerFn,
    ctx: *mut core::ffi::c_void,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type KsvcRegisterIrqFn = extern "C" fn(
    token: *const CapabilityToken,
    irq_vector: u32,
    handler: IrqHandlerFn,
    ctx: *mut core::ffi::c_void,
) -> i32;

#[cfg(target_arch = "x86_64")]
pub type KsvcSleepNsFn = extern "sysv64" fn(nanoseconds: u64) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type KsvcSleepNsFn = extern "C" fn(nanoseconds: u64) -> i32;

#[cfg(target_arch = "x86_64")]
pub type KsvcKlogFn = extern "sysv64" fn(level: u32, msg_ptr: *const u8, msg_len: usize) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type KsvcKlogFn = extern "C" fn(level: u32, msg_ptr: *const u8, msg_len: usize) -> i32;

#[cfg(target_arch = "x86_64")]
pub type KsvcRegisterSubsystemFn =
    extern "sysv64" fn(kind: SubsystemKind, ops_ptr: *const core::ffi::c_void, ops_size: u32) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type KsvcRegisterSubsystemFn =
    extern "C" fn(kind: SubsystemKind, ops_ptr: *const core::ffi::c_void, ops_size: u32) -> i32;

/// Kernel-provided runtime hardware I/O & DMA service VTable passed to standalone `.adm` drivers.
/// Existing slots are permanently frozen; extensions only append into `_reserved` and grow `struct_size`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct KernelServiceVTable {
    pub abi_version: u32,
    pub struct_size: u32,
    pub alloc_dma: KsvcAllocDmaFn,
    pub free_dma: KsvcFreeDmaFn,
    pub map_mmio: KsvcMapMmioFn,
    pub register_irq: KsvcRegisterIrqFn,
    pub sleep_ns: KsvcSleepNsFn,
    pub klog: KsvcKlogFn,
    pub register_subsystem: KsvcRegisterSubsystemFn,
    pub _reserved: [u64; 4],
}

impl KernelServiceVTable {
    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }
}

#[cfg(target_arch = "x86_64")]
pub type BlockReadSectorsFn = extern "sysv64" fn(
    ctx: *mut core::ffi::c_void,
    lba: u64,
    count: u32,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type BlockReadSectorsFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    lba: u64,
    count: u32,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32;

#[cfg(target_arch = "x86_64")]
pub type BlockWriteSectorsFn = extern "sysv64" fn(
    ctx: *mut core::ffi::c_void,
    lba: u64,
    count: u32,
    buf_ptr: *const u8,
    buf_len: usize,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type BlockWriteSectorsFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    lba: u64,
    count: u32,
    buf_ptr: *const u8,
    buf_len: usize,
) -> i32;

#[cfg(target_arch = "x86_64")]
pub type BlockFlushFn = extern "sysv64" fn(ctx: *mut core::ffi::c_void) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type BlockFlushFn = extern "C" fn(ctx: *mut core::ffi::c_void) -> i32;

/// Standardized Storage Driver VTable (`BlockDeviceOps`: NVMe, AHCI/SATA, UFS, VirtIO-Blk).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BlockDeviceOps {
    pub abi_version: u32,
    pub struct_size: u32,
    pub sector_size: u32,
    pub flags: u32,
    pub capacity_sectors: u64,
    pub read_sectors: BlockReadSectorsFn,
    pub write_sectors: BlockWriteSectorsFn,
    pub flush: BlockFlushFn,
    pub ctx: *mut core::ffi::c_void,
    pub _reserved: [u64; 4],
}

impl BlockDeviceOps {
    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }

    #[inline]
    pub fn set_power_hook(&mut self, hook: PowerStateChangeFn) {
        self._reserved[0] = hook as usize as u64;
    }

    #[inline]
    pub fn invoke_power_state_change(&self, driver_id: u32, action: u32, target_state: u32) -> i32 {
        invoke_reserved_power_hook(self._reserved[0], self.ctx, driver_id, action, target_state)
    }
}

#[cfg(target_arch = "x86_64")]
pub type UsbInitControllerFn =
    extern "sysv64" fn(ctx: *mut core::ffi::c_void, token: *const CapabilityToken) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type UsbInitControllerFn =
    extern "C" fn(ctx: *mut core::ffi::c_void, token: *const CapabilityToken) -> i32;

#[cfg(target_arch = "x86_64")]
pub type UsbEnumeratePortsFn = extern "sysv64" fn(ctx: *mut core::ffi::c_void, out_bitmap: *mut u32) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type UsbEnumeratePortsFn = extern "C" fn(ctx: *mut core::ffi::c_void, out_bitmap: *mut u32) -> i32;

#[cfg(target_arch = "x86_64")]
pub type UsbSubmitTransferFn = extern "sysv64" fn(
    ctx: *mut core::ffi::c_void,
    slot_id: u8,
    ep_id: u8,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type UsbSubmitTransferFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    slot_id: u8,
    ep_id: u8,
    buf_ptr: *mut u8,
    buf_len: usize,
) -> i32;

/// Standardized USB Host Controller VTable (`UsbHostOps`: xHCI, EHCI, OHCI/UHCI).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UsbHostOps {
    pub abi_version: u32,
    pub struct_size: u32,
    pub port_count: u32,
    pub flags: u32,
    pub init_controller: UsbInitControllerFn,
    pub enumerate_ports: UsbEnumeratePortsFn,
    pub submit_transfer: UsbSubmitTransferFn,
    pub ctx: *mut core::ffi::c_void,
    pub _reserved: [u64; 4],
}

impl UsbHostOps {
    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }

    #[inline]
    pub fn set_power_hook(&mut self, hook: PowerStateChangeFn) {
        self._reserved[0] = hook as usize as u64;
    }

    #[inline]
    pub fn invoke_power_state_change(&self, driver_id: u32, action: u32, target_state: u32) -> i32 {
        invoke_reserved_power_hook(self._reserved[0], self.ctx, driver_id, action, target_state)
    }
}

#[cfg(target_arch = "x86_64")]
pub type HidBindDeviceFn =
    extern "sysv64" fn(ctx: *mut core::ffi::c_void, token: *const CapabilityToken) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type HidBindDeviceFn =
    extern "C" fn(ctx: *mut core::ffi::c_void, token: *const CapabilityToken) -> i32;

#[cfg(target_arch = "x86_64")]
pub type HidPollEventsFn = extern "sysv64" fn(
    ctx: *mut core::ffi::c_void,
    token: *const CapabilityToken,
    ring: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type HidPollEventsFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    token: *const CapabilityToken,
    ring: *const SpscRing<IpcMessage, 64>,
    generation: u32,
) -> i32;

/// Standardized HID Input VTable (`HidInputOps`: USB HID, PS/2 i8042, I2C Precision Touchpad).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HidInputOps {
    pub abi_version: u32,
    pub struct_size: u32,
    pub hid_kind_mask: u32,
    pub flags: u32,
    pub bind_device: HidBindDeviceFn,
    pub poll_events: HidPollEventsFn,
    pub ctx: *mut core::ffi::c_void,
    pub _reserved: [u64; 4],
}

impl HidInputOps {
    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }

    #[inline]
    pub fn set_power_hook(&mut self, hook: PowerStateChangeFn) {
        self._reserved[0] = hook as usize as u64;
    }

    #[inline]
    pub fn invoke_power_state_change(&self, driver_id: u32, action: u32, target_state: u32) -> i32 {
        invoke_reserved_power_hook(self._reserved[0], self.ctx, driver_id, action, target_state)
    }
}

#[cfg(target_arch = "x86_64")]
pub type NetGetLinkStatusFn = extern "sysv64" fn(ctx: *mut core::ffi::c_void, out_up: *mut u32) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type NetGetLinkStatusFn = extern "C" fn(ctx: *mut core::ffi::c_void, out_up: *mut u32) -> i32;

#[cfg(target_arch = "x86_64")]
pub type NetTxPacketFn =
    extern "sysv64" fn(ctx: *mut core::ffi::c_void, pkt_ptr: *const u8, pkt_len: usize) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type NetTxPacketFn =
    extern "C" fn(ctx: *mut core::ffi::c_void, pkt_ptr: *const u8, pkt_len: usize) -> i32;

#[cfg(target_arch = "x86_64")]
pub type NetRxPacketFn = extern "sysv64" fn(
    ctx: *mut core::ffi::c_void,
    pkt_ptr: *mut u8,
    max_len: usize,
    out_len: *mut usize,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type NetRxPacketFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    pkt_ptr: *mut u8,
    max_len: usize,
    out_len: *mut usize,
) -> i32;

/// Standardized Network Interface VTable (`NetDeviceOps`: e1000/igb, RTL8139/8168, VirtIO-Net, Wi-Fi).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NetDeviceOps {
    pub abi_version: u32,
    pub struct_size: u32,
    pub mac_addr: [u8; 6],
    pub link_up: u8,
    pub is_wireless: u8,
    pub mtu: u32,
    pub flags: u32,
    pub get_link_status: NetGetLinkStatusFn,
    pub tx_packet: NetTxPacketFn,
    pub rx_packet: NetRxPacketFn,
    pub ctx: *mut core::ffi::c_void,
    pub _reserved: [u64; 4],
}

impl NetDeviceOps {
    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }

    #[inline]
    pub fn set_power_hook(&mut self, hook: PowerStateChangeFn) {
        self._reserved[0] = hook as usize as u64;
    }

    #[inline]
    pub fn invoke_power_state_change(&self, driver_id: u32, action: u32, target_state: u32) -> i32 {
        invoke_reserved_power_hook(self._reserved[0], self.ctx, driver_id, action, target_state)
    }
}

#[cfg(target_arch = "x86_64")]
pub type AudioConfigurePcmFn = extern "sysv64" fn(
    ctx: *mut core::ffi::c_void,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type AudioConfigurePcmFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
) -> i32;

#[cfg(target_arch = "x86_64")]
pub type AudioDmaPeriodFn =
    extern "sysv64" fn(ctx: *mut core::ffi::c_void, buf_phys: u64, frames: u32) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type AudioDmaPeriodFn =
    extern "C" fn(ctx: *mut core::ffi::c_void, buf_phys: u64, frames: u32) -> i32;

#[cfg(target_arch = "x86_64")]
pub type AudioSetPlaybackStateFn = extern "sysv64" fn(ctx: *mut core::ffi::c_void, running: u8) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type AudioSetPlaybackStateFn = extern "C" fn(ctx: *mut core::ffi::c_void, running: u8) -> i32;

/// Standardized Audio Device VTable (`AudioDeviceOps`: Intel HDA, AC'97, VirtIO-Sound).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioDeviceOps {
    pub abi_version: u32,
    pub struct_size: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub bits_per_sample: u8,
    pub flags: u16,
    pub configure_pcm: AudioConfigurePcmFn,
    pub submit_dma_period: AudioDmaPeriodFn,
    pub capture_dma_period: AudioDmaPeriodFn,
    pub set_playback_state: AudioSetPlaybackStateFn,
    pub ctx: *mut core::ffi::c_void,
    pub _reserved: [u64; 4],
}

impl AudioDeviceOps {
    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }

    #[inline]
    pub fn set_power_hook(&mut self, hook: PowerStateChangeFn) {
        self._reserved[0] = hook as usize as u64;
    }

    #[inline]
    pub fn invoke_power_state_change(&self, driver_id: u32, action: u32, target_state: u32) -> i32 {
        invoke_reserved_power_hook(self._reserved[0], self.ctx, driver_id, action, target_state)
    }
}

#[cfg(target_arch = "x86_64")]
pub type DisplayGetScanoutFn = extern "sysv64" fn(ctx: *mut core::ffi::c_void, out_fb: *mut FbInfo) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type DisplayGetScanoutFn = extern "C" fn(ctx: *mut core::ffi::c_void, out_fb: *mut FbInfo) -> i32;

#[cfg(target_arch = "x86_64")]
pub type DisplayModesetFn =
    extern "sysv64" fn(ctx: *mut core::ffi::c_void, width: u32, height: u32, bpp: u32) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type DisplayModesetFn =
    extern "C" fn(ctx: *mut core::ffi::c_void, width: u32, height: u32, bpp: u32) -> i32;

#[cfg(target_arch = "x86_64")]
pub type DisplaySubmitCmdBufFn =
    extern "sysv64" fn(ctx: *mut core::ffi::c_void, cmd_ptr: *const u8, cmd_len: usize) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type DisplaySubmitCmdBufFn =
    extern "C" fn(ctx: *mut core::ffi::c_void, cmd_ptr: *const u8, cmd_len: usize) -> i32;

/// Standardized Display / GPU VTable (`DisplayDeviceOps`: GOP Framebuffer, VirtIO-GPU, Modesetting).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DisplayDeviceOps {
    pub abi_version: u32,
    pub struct_size: u32,
    pub width: u32,
    pub height: u32,
    pub stride_pixels: u32,
    pub pixel_format: u32,
    pub fb_phys_addr: u64,
    pub fb_size_bytes: u64,
    pub get_scanout: DisplayGetScanoutFn,
    pub modeset: DisplayModesetFn,
    pub submit_cmd_buf: DisplaySubmitCmdBufFn,
    pub ctx: *mut core::ffi::c_void,
    pub _reserved: [u64; 4],
}

impl DisplayDeviceOps {
    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }

    #[inline]
    pub fn set_power_hook(&mut self, hook: PowerStateChangeFn) {
        self._reserved[0] = hook as usize as u64;
    }

    #[inline]
    pub fn invoke_power_state_change(&self, driver_id: u32, action: u32, target_state: u32) -> i32 {
        invoke_reserved_power_hook(self._reserved[0], self.ctx, driver_id, action, target_state)
    }
}

// ---------------------------------------------------------------------------
// Unified Power Management Contract (`abanto-abi` Core Extension)
// ---------------------------------------------------------------------------

/// Standardized unified system power transition actions exposed across the ABI.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    PowerOff = 1,
    Sleep = 2,
    Restart = 3,
}

impl PowerAction {
    #[inline]
    pub const fn from_u32(val: u32) -> Option<Self> {
        match val {
            1 => Some(Self::PowerOff),
            2 => Some(Self::Sleep),
            3 => Some(Self::Restart),
            _ => None,
        }
    }

    #[inline]
    pub const fn target_state(self) -> PowerState {
        match self {
            Self::PowerOff => PowerState::S5Off,
            Self::Sleep => PowerState::S3Suspend,
            Self::Restart => PowerState::Resetting,
        }
    }
}

/// Standardized device/system power state passed to unified driver `on_power_state_change` hooks.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerState {
    Active = 0,
    D3Sleep = 1,
    S3Suspend = 2,
    S5Off = 3,
    Resetting = 4,
}

impl PowerState {
    #[inline]
    pub const fn from_u32(val: u32) -> Option<Self> {
        match val {
            0 => Some(Self::Active),
            1 => Some(Self::D3Sleep),
            2 => Some(Self::S3Suspend),
            3 => Some(Self::S5Off),
            4 => Some(Self::Resetting),
            _ => None,
        }
    }
}

#[allow(non_snake_case)]
pub mod PowerActionFlags {
    pub const POWER_OFF: u32 = 1 << 0;
    pub const SLEEP: u32 = 1 << 1;
    pub const RESTART: u32 = 1 << 2;
    pub const ALL: u32 = POWER_OFF | SLEEP | RESTART;
}

/// Lifecycle hook invoked on every active driver device class prior to/after a power transition
/// so caches flush, DMA engines halt cleanly, and suspend/resume state is synchronized.
#[cfg(target_arch = "x86_64")]
pub type PowerStateChangeFn = extern "sysv64" fn(
    ctx: *mut core::ffi::c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type PowerStateChangeFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32;

/// Unified Power VTable hardware transition callback (`PowerOff`, `Sleep`, `Restart`).
#[cfg(target_arch = "x86_64")]
pub type PowerTriggerFn = extern "sysv64" fn(
    ctx: *mut core::ffi::c_void,
    action: u32,
    acpi_rsdp_or_dtb: u64,
    flags: u32,
) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type PowerTriggerFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    action: u32,
    acpi_rsdp_or_dtb: u64,
    flags: u32,
) -> i32;

/// Broadcasts `on_power_state_change` across all dynamically-assigned active `driver_id`s.
#[cfg(target_arch = "x86_64")]
pub type PowerNotifyDriversFn =
    extern "sysv64" fn(ctx: *mut core::ffi::c_void, action: u32, target_state: u32) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type PowerNotifyDriversFn =
    extern "C" fn(ctx: *mut core::ffi::c_void, action: u32, target_state: u32) -> i32;

#[inline]
fn invoke_reserved_power_hook(
    hook_raw: u64,
    ctx: *mut core::ffi::c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    if hook_raw == 0 {
        return AbiStatus::Ok as i32;
    }
    // SAFETY: Caller installed a valid `PowerStateChangeFn` pointer in VTable `_reserved[0]`.
    let hook: PowerStateChangeFn = unsafe { core::mem::transmute(hook_raw as usize) };
    hook(ctx, driver_id, action, target_state)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn nop_power_trigger(
    _ctx: *mut core::ffi::c_void,
    _action: u32,
    _acpi_rsdp_or_dtb: u64,
    _flags: u32,
) -> i32 {
    AbiStatus::UnsupportedOp as i32
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn nop_power_trigger(
    _ctx: *mut core::ffi::c_void,
    _action: u32,
    _acpi_rsdp_or_dtb: u64,
    _flags: u32,
) -> i32 {
    AbiStatus::UnsupportedOp as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn nop_power_notify(
    _ctx: *mut core::ffi::c_void,
    _action: u32,
    _target_state: u32,
) -> i32 {
    AbiStatus::Ok as i32
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn nop_power_notify(
    _ctx: *mut core::ffi::c_void,
    _action: u32,
    _target_state: u32,
) -> i32 {
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn nop_power_state_change(
    _ctx: *mut core::ffi::c_void,
    _driver_id: u32,
    _action: u32,
    _target_state: u32,
) -> i32 {
    AbiStatus::Ok as i32
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn nop_power_state_change(
    _ctx: *mut core::ffi::c_void,
    _driver_id: u32,
    _action: u32,
    _target_state: u32,
) -> i32 {
    AbiStatus::Ok as i32
}

/// Standardized Unified Power Management VTable (`PowerDeviceOps`: ACPI S5/S3/Reset, ARM PSCI).
/// Registered under `SubsystemKind::Power` alongside Storage, USB, HID, Network, Audio, Display.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PowerDeviceOps {
    pub abi_version: u32,
    pub struct_size: u32,
    pub supported_actions: u32,
    pub flags: u32,
    pub acpi_rsdp_phys: u64,
    pub pm1a_cnt_blk: u64,
    pub pm1b_cnt_blk: u64,
    pub reset_reg_addr: u64,
    pub slp_typ_s5: u16,
    pub slp_typ_s3: u16,
    pub slp_typ_valid: u8,
    pub reset_addr_space: u8,
    pub reset_value: u8,
    pub psci_conduit: u8,
    pub trigger_power: PowerTriggerFn,
    pub notify_drivers: PowerNotifyDriversFn,
    pub on_power_state_change: PowerStateChangeFn,
    pub ctx: *mut core::ffi::c_void,
    pub _reserved: [u64; 4],
}

impl PowerDeviceOps {
    pub const fn empty() -> Self {
        Self {
            abi_version: ABANTO_ABI_VERSION,
            struct_size: core::mem::size_of::<Self>() as u32,
            supported_actions: PowerActionFlags::ALL,
            flags: 0,
            acpi_rsdp_phys: 0,
            pm1a_cnt_blk: 0,
            pm1b_cnt_blk: 0,
            reset_reg_addr: 0,
            slp_typ_s5: 0,
            slp_typ_s3: 0,
            slp_typ_valid: 0,
            reset_addr_space: 0,
            reset_value: 0,
            psci_conduit: 0,
            trigger_power: nop_power_trigger,
            notify_drivers: nop_power_notify,
            on_power_state_change: nop_power_state_change,
            ctx: core::ptr::null_mut(),
            _reserved: [0; 4],
        }
    }

    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }
}

/// Capability-gated user-space IOCTL request (`SYS_DEV_IOCTL`) exposing Unified Power Control
/// to `abanto-os.aos` and `asutra-gui.aui` across the single ABI boundary.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DevIoctlRequest {
    pub abi_version: u32,
    pub struct_size: u32,
    pub ioctl_cmd: u32,
    pub action: u32,
    pub driver_id: u32,
    pub flags: u32,
    pub result: i32,
    pub target_state: u32,
    pub acpi_rsdp_or_dtb: u64,
    pub arg1: u64,
    pub token: CapabilityToken,
    pub _reserved: [u64; 2],
}

impl DevIoctlRequest {
    pub const fn empty() -> Self {
        Self {
            abi_version: ABANTO_ABI_VERSION,
            struct_size: core::mem::size_of::<Self>() as u32,
            ioctl_cmd: DEV_IOCTL_POWER,
            action: 0,
            driver_id: 0,
            flags: 0,
            result: 0,
            target_state: 0,
            acpi_rsdp_or_dtb: 0,
            arg1: 0,
            token: CapabilityToken::empty(),
            _reserved: [0; 2],
        }
    }

    #[inline]
    pub const fn validate_abi(&self) -> i32 {
        abi_check_version_and_size(self.abi_version, self.struct_size, core::mem::size_of::<Self>())
    }
}

// ---------------------------------------------------------------------------
// Reusable Driver Base Helpers (`ak-driver-base` inside `abanto-abi`)
// ---------------------------------------------------------------------------

pub mod driver_base {
    use super::{
        AbiStatus, CapPerm, CapabilityToken, DriverHandle, IrqHandlerFn, KernelServiceVTable,
        SubsystemKind, UNIVERSAL_MMIO_BASE,
    };
    use core::alloc::{GlobalAlloc, Layout};
    use core::cell::UnsafeCell;
    use core::ffi::c_void;
    use core::ptr::{null_mut, read_volatile, write_volatile};
    use core::sync::atomic::{AtomicPtr, AtomicU16, AtomicU8, AtomicUsize, Ordering};

    /// Capability-validated, bounds-checked MMIO BAR window helper (`read_volatile`/`write_volatile`).
    #[derive(Clone, Copy)]
    pub struct MmioRegion {
        base: u64,
        size: u64,
        perms: u32,
    }

    impl MmioRegion {
        #[inline]
        pub const fn empty() -> Self {
            Self { base: 0, size: 0, perms: 0 }
        }

        /// Constructs an `MmioRegion` from a `CapabilityToken`.
        /// For user-mode drivers, passing `mapped_virt == 0` on an active capability token
        /// defaults to `UNIVERSAL_MMIO_BASE` (`0x0000_1000_0000`).
        #[inline]
        pub const fn from_token(token: &CapabilityToken, mapped_virt: u64) -> Self {
            let base = if mapped_virt != 0 {
                mapped_virt
            } else if token.active != 0 && token.mmio_size > 0 {
                (UNIVERSAL_MMIO_BASE as u64).saturating_add(token.mmio_base & 0xFFF)
            } else {
                token.mmio_base
            };
            Self {
                base,
                size: token.mmio_size,
                perms: token.perms,
            }
        }

        /// Constructs a user-mode `MmioRegion` bound unconditionally to `UNIVERSAL_MMIO_BASE`
        /// (`0x0000_1000_0000`).
        #[inline]
        pub const fn from_user_token(token: &CapabilityToken) -> Self {
            let base = if token.active != 0 {
                (UNIVERSAL_MMIO_BASE as u64).saturating_add(token.mmio_base & 0xFFF)
            } else {
                0
            };
            Self {
                base,
                size: token.mmio_size,
                perms: token.perms,
            }
        }

        #[inline]
        pub const fn is_valid(&self) -> bool {
            self.base != 0 && self.size > 0
        }

        #[inline]
        pub const fn base(&self) -> u64 {
            self.base
        }

        #[inline]
        pub const fn virt_base(&self) -> u64 {
            self.base
        }

        #[inline]
        pub const fn size(&self) -> u64 {
            self.size
        }

        #[inline]
        fn check_read(&self, offset: u64, width: u64) -> Option<*const u8> {
            if self.base == 0 || (self.perms & CapPerm::MMIO_READ) == 0 {
                return None;
            }
            let end = offset.checked_add(width)?;
            if end > self.size {
                return None;
            }
            Some(self.base.wrapping_add(offset) as *const u8)
        }

        #[inline]
        fn check_write(&self, offset: u64, width: u64) -> Option<*mut u8> {
            if self.base == 0 || (self.perms & CapPerm::MMIO_WRITE) == 0 {
                return None;
            }
            let end = offset.checked_add(width)?;
            if end > self.size {
                return None;
            }
            Some(self.base.wrapping_add(offset) as *mut u8)
        }

        #[inline]
        pub fn read_u8(&self, offset: u64) -> Option<u8> {
            let ptr = self.check_read(offset, 1)?.cast::<u8>();
            // SAFETY: Offset and `CapPerm::MMIO_READ` verified against capability BAR size.
            Some(unsafe { read_volatile(ptr) })
        }

        #[inline]
        pub fn read_u16(&self, offset: u64) -> Option<u16> {
            if (offset & 1) != 0 {
                return None;
            }
            let ptr = self.check_read(offset, 2)?.cast::<u16>();
            // SAFETY: Aligned 16-bit offset verified against capability BAR size.
            Some(unsafe { read_volatile(ptr) })
        }

        #[inline]
        pub fn read_u32(&self, offset: u64) -> Option<u32> {
            if (offset & 3) != 0 {
                return None;
            }
            let ptr = self.check_read(offset, 4)?.cast::<u32>();
            // SAFETY: Aligned 32-bit offset verified against capability BAR size.
            Some(unsafe { read_volatile(ptr) })
        }

        #[inline]
        pub fn read_u64(&self, offset: u64) -> Option<u64> {
            if (offset & 7) != 0 {
                return None;
            }
            let ptr = self.check_read(offset, 8)?.cast::<u64>();
            // SAFETY: Aligned 64-bit offset verified against capability BAR size.
            Some(unsafe { read_volatile(ptr) })
        }

        #[inline]
        pub fn write_u8(&self, offset: u64, value: u8) -> bool {
            let Some(ptr) = self.check_write(offset, 1) else {
                return false;
            };
            // SAFETY: Offset and `CapPerm::MMIO_WRITE` verified against capability BAR size.
            unsafe { write_volatile(ptr.cast::<u8>(), value) };
            true
        }

        #[inline]
        pub fn write_u16(&self, offset: u64, value: u16) -> bool {
            if (offset & 1) != 0 {
                return false;
            }
            let Some(ptr) = self.check_write(offset, 2) else {
                return false;
            };
            // SAFETY: Aligned 16-bit offset verified against capability BAR size.
            unsafe { write_volatile(ptr.cast::<u16>(), value) };
            true
        }

        #[inline]
        pub fn write_u32(&self, offset: u64, value: u32) -> bool {
            if (offset & 3) != 0 {
                return false;
            }
            let Some(ptr) = self.check_write(offset, 4) else {
                return false;
            };
            // SAFETY: Aligned 32-bit offset verified against capability BAR size.
            unsafe { write_volatile(ptr.cast::<u32>(), value) };
            true
        }

        #[inline]
        pub fn write_u64(&self, offset: u64, value: u64) -> bool {
            if (offset & 7) != 0 {
                return false;
            }
            let Some(ptr) = self.check_write(offset, 8) else {
                return false;
            };
            // SAFETY: Aligned 64-bit offset verified against capability BAR size.
            unsafe { write_volatile(ptr.cast::<u64>(), value) };
            true
        }
    }

    /// Safe ergonomic wrapper around the kernel-provided `KernelServiceVTable`.
    pub struct KernelServiceClient {
        vtable: AtomicPtr<KernelServiceVTable>,
    }

    impl KernelServiceClient {
        pub const fn new() -> Self {
            Self {
                vtable: AtomicPtr::new(null_mut()),
            }
        }

        #[inline]
        pub fn bind_vtable(&self, svc: *const KernelServiceVTable) -> i32 {
            if svc.is_null() {
                return AbiStatus::NullPointer as i32;
            }
            // SAFETY: Caller supplies a C-ABI `KernelServiceVTable` pointer.
            let vt = unsafe { &*svc };
            let rc = vt.validate_abi();
            if rc != AbiStatus::Ok as i32 {
                return rc;
            }
            self.vtable.store(svc.cast_mut(), Ordering::Release);
            AbiStatus::Ok as i32
        }

        #[inline]
        fn get(&self) -> Option<&'static KernelServiceVTable> {
            let ptr = self.vtable.load(Ordering::Acquire);
            if ptr.is_null() {
                None
            } else {
                // SAFETY: Validated non-null `KernelServiceVTable` bound for module lifetime.
                Some(unsafe { &*ptr })
            }
        }

        #[inline]
        pub fn alloc_dma(&self, size: usize, align: usize, out_phys: &mut u64) -> *mut u8 {
            if let Some(vt) = self.get() {
                return (vt.alloc_dma)(size, align, out_phys as *mut u64);
            }
            let rc = crate::arch_syscall(
                crate::SYS_DMA_ALLOC,
                size as u64,
                align as u64,
                (out_phys as *mut u64) as u64,
            );
            if rc <= 0 && rc >= -64 {
                *out_phys = 0;
                return null_mut();
            }
            rc as usize as *mut u8
        }

        #[inline]
        pub fn free_dma(&self, ptr: *mut u8, size: usize) -> i32 {
            if let Some(vt) = self.get() {
                return (vt.free_dma)(ptr, size);
            }
            crate::arch_syscall(6, ptr as u64, size as u64, 0) as i32
        }

        #[inline]
        pub fn map_mmio(&self, token: &CapabilityToken) -> Option<MmioRegion> {
            let mut virt: u64 = 0;
            let rc = if let Some(vt) = self.get() {
                (vt.map_mmio)(token as *const CapabilityToken, &mut virt as *mut u64)
            } else {
                crate::arch_syscall(
                    crate::SYS_MAP_MMIO,
                    token as *const CapabilityToken as u64,
                    &mut virt as *mut u64 as u64,
                    0,
                ) as i32
            };
            if rc != AbiStatus::Ok as i32 || virt == 0 {
                return None;
            }
            Some(MmioRegion::from_token(token, virt))
        }

        #[inline]
        pub fn register_irq(
            &self,
            token: &CapabilityToken,
            irq_vector: u32,
            handler: IrqHandlerFn,
            ctx: *mut c_void,
        ) -> i32 {
            let Some(vt) = self.get() else {
                return AbiStatus::UnsupportedOp as i32;
            };
            (vt.register_irq)(token as *const CapabilityToken, irq_vector, handler, ctx)
        }

        #[inline]
        pub fn sleep_ns(&self, nanoseconds: u64) -> i32 {
            if let Some(vt) = self.get() {
                return (vt.sleep_ns)(nanoseconds);
            }
            crate::arch_syscall(crate::SYS_YIELD, nanoseconds, 0, 0) as i32
        }

        #[inline]
        pub fn klog(&self, level: u32, msg: &[u8]) -> i32 {
            if let Some(vt) = self.get() {
                return (vt.klog)(level, msg.as_ptr(), msg.len());
            }
            crate::arch_syscall(crate::SYS_KLOG, level as u64, msg.as_ptr() as u64, msg.len() as u64)
                as i32
        }

        #[inline]
        pub fn register_subsystem<T>(&self, kind: SubsystemKind, ops: &'static T) -> i32 {
            let Some(vt) = self.get() else {
                return AbiStatus::UnsupportedOp as i32;
            };
            (vt.register_subsystem)(
                kind,
                (ops as *const T).cast::<c_void>(),
                core::mem::size_of::<T>() as u32,
            )
        }

        #[inline]
        pub fn port_in8(&self, port: u16) -> Option<u8> {
            let rc = crate::arch_syscall(crate::SYS_PORT_IO, port as u64, 0, 0);
            if rc < 0 {
                None
            } else {
                Some((rc & 0xFF) as u8)
            }
        }

        #[inline]
        pub fn port_out8(&self, port: u16, val: u8) -> bool {
            crate::arch_syscall(crate::SYS_PORT_IO, port as u64, 1, val as u64) >= 0
        }
    }

    const FALLBACK_SCRATCH_BYTES: usize = 8192;

    /// Lock-free `core::alloc::GlobalAlloc` wrapper backed by `KernelServiceVTable::alloc_dma` /
    /// `free_dma`, with a deterministic static scratch arena when DMA callbacks are unbound.
    pub struct DmaPoolAllocator {
        vtable: AtomicPtr<KernelServiceVTable>,
        bump: AtomicUsize,
        scratch: UnsafeCell<[u8; FALLBACK_SCRATCH_BYTES]>,
    }

    // SAFETY: Internal state synchronized via `AtomicPtr` / `AtomicUsize` CAS.
    unsafe impl Sync for DmaPoolAllocator {}

    impl DmaPoolAllocator {
        pub const fn new() -> Self {
            Self {
                vtable: AtomicPtr::new(null_mut()),
                bump: AtomicUsize::new(0),
                scratch: UnsafeCell::new([0u8; FALLBACK_SCRATCH_BYTES]),
            }
        }

        #[inline]
        pub fn attach_vtable(&self, svc: *const KernelServiceVTable) {
            if !svc.is_null() {
                self.vtable.store(svc.cast_mut(), Ordering::Release);
            }
        }
    }

    // SAFETY: Respects alignment, non-overlapping bump slots, and `alloc_dma` / `free_dma` C-ABI contract.
    unsafe impl GlobalAlloc for DmaPoolAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let size = layout.size().max(1);
            let align = layout.align().max(1);
            let vt = self.vtable.load(Ordering::Acquire);
            if !vt.is_null() {
                let mut phys = 0u64;
                // SAFETY: Validated `KernelServiceVTable` attached via `attach_vtable`.
                let dma = unsafe { ((*vt).alloc_dma)(size, align, &mut phys as *mut u64) };
                if !dma.is_null() {
                    return dma;
                }
            }
            // Fallback lock-free bump within static scratch buffer
            // SAFETY: Single-owner address range for aligned sub-slices.
            let base = unsafe { (*self.scratch.get()).as_mut_ptr() as usize };
            let mut cur = self.bump.load(Ordering::Relaxed);
            loop {
                let aligned = (base + cur + align - 1) & !(align - 1);
                let next_off = (aligned - base).saturating_add(size);
                if next_off > FALLBACK_SCRATCH_BYTES {
                    return null_mut();
                }
                match self.bump.compare_exchange_weak(
                    cur,
                    next_off,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return aligned as *mut u8,
                    Err(actual) => cur = actual,
                }
            }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if ptr.is_null() {
                return;
            }
            // SAFETY: Address comparison only against static scratch region bounds.
            let base = unsafe { (*self.scratch.get()).as_ptr() as usize };
            let addr = ptr as usize;
            if addr >= base && addr < base + FALLBACK_SCRATCH_BYTES {
                return;
            }
            let vt = self.vtable.load(Ordering::Acquire);
            if !vt.is_null() {
                // SAFETY: `ptr` was returned by `alloc_dma` for `layout.size()`.
                let _ = unsafe { ((*vt).free_dma)(ptr, layout.size().max(1)) };
            }
        }
    }

    /// Snapshot metadata for one bound dynamic `.adm` driver slot.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DriverSlotInfo {
        pub handle: DriverHandle,
        pub class_code: u8,
        pub subclass: u8,
        pub prog_if: u8,
        pub _pad0: u8,
        pub port_or_bus_id: u16,
        pub _pad1: u16,
        pub mod_entry: u64,
        pub detach_entry: u64,
        pub token: CapabilityToken,
    }

    impl DriverSlotInfo {
        pub const fn empty() -> Self {
            Self {
                handle: DriverHandle::INVALID,
                class_code: 0,
                subclass: 0,
                prog_if: 0,
                _pad0: 0,
                port_or_bus_id: 0,
                _pad1: 0,
                mod_entry: 0,
                detach_entry: 0,
                token: CapabilityToken::empty(),
            }
        }
    }

    #[derive(Clone, Copy)]
    struct DriverSlotMeta {
        class_code: u8,
        subclass: u8,
        prog_if: u8,
        port_or_bus_id: u16,
        mod_entry: u64,
        detach_entry: u64,
        token: CapabilityToken,
    }

    impl DriverSlotMeta {
        const fn empty() -> Self {
            Self {
                class_code: 0,
                subclass: 0,
                prog_if: 0,
                port_or_bus_id: 0,
                mod_entry: 0,
                detach_entry: 0,
                token: CapabilityToken::empty(),
            }
        }
    }

    struct DriverSlot {
        generation: AtomicU16,
        occupied: AtomicU8, // 0 = free, 1 = active, 2 = transitioning
        meta: UnsafeCell<DriverSlotMeta>,
    }

    impl DriverSlot {
        const fn new() -> Self {
            Self {
                generation: AtomicU16::new(1),
                occupied: AtomicU8::new(0),
                meta: UnsafeCell::new(DriverSlotMeta::empty()),
            }
        }
    }

    /// Fixed-capacity `#![no_std]` zero-heap generation-tagged driver handle table.
    /// Every handle is encoded as `(generation << 16) | slot_index` with `generation >= 1`,
    /// guaranteeing `INVALID_DRIVER_ID (0)` is never issued and stale handles fail cleanly.
    pub struct DriverSlotTable<const N: usize> {
        slots: [DriverSlot; N],
    }

    // SAFETY: Slot lifecycle state is synchronized atomically via `occupied` state transitions
    // (`0 -> 2 -> 1 -> 2 -> 0`) and generation fences.
    unsafe impl<const N: usize> Sync for DriverSlotTable<N> {}

    impl<const N: usize> DriverSlotTable<N> {
        pub const fn new() -> Self {
            const {
                assert!(N > 0 && N <= 4096, "DriverSlotTable capacity must fit in 1..=4096");
            }
            Self {
                slots: [const { DriverSlot::new() }; N],
            }
        }

        pub fn allocate(
            &self,
            class_code: u8,
            subclass: u8,
            prog_if: u8,
            port_or_bus_id: u16,
            mod_entry: u64,
            detach_entry: u64,
            token: CapabilityToken,
        ) -> Result<DriverHandle, AbiStatus> {
            let mut i = 0usize;
            while i < N {
                let slot = &self.slots[i];
                if slot
                    .occupied
                    .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let mut cur_gen = slot.generation.load(Ordering::Acquire);
                    if cur_gen == 0 {
                        cur_gen = 1;
                        slot.generation.store(cur_gen, Ordering::Release);
                    }
                    // SAFETY: Exclusive slot ownership guaranteed while `occupied == 2`.
                    unsafe {
                        *slot.meta.get() = DriverSlotMeta {
                            class_code,
                            subclass,
                            prog_if,
                            port_or_bus_id,
                            mod_entry,
                            detach_entry,
                            token,
                        };
                    }
                    slot.occupied.store(1, Ordering::Release);
                    return DriverHandle::encode(cur_gen, i as u16)
                        .ok_or(AbiStatus::InvalidRingOrStorage);
                }
                i += 1;
            }
            Err(AbiStatus::InvalidRingOrStorage)
        }

        pub fn resolve(&self, handle: DriverHandle) -> Result<DriverSlotInfo, AbiStatus> {
            if !handle.is_valid() {
                return Err(AbiStatus::NotFound);
            }
            let idx = handle.slot_index() as usize;
            if idx >= N {
                return Err(AbiStatus::NotFound);
            }
            let slot = &self.slots[idx];
            let occ = slot.occupied.load(Ordering::Acquire);
            let cur_gen = slot.generation.load(Ordering::Acquire);
            if cur_gen != handle.generation() {
                return Err(AbiStatus::StaleHandle);
            }
            if occ != 1 {
                return Err(AbiStatus::NotFound);
            }
            // SAFETY: Single-writer slot metadata validated via generation before and after read.
            let meta = unsafe { *slot.meta.get() };
            if slot.occupied.load(Ordering::Acquire) != 1
                || slot.generation.load(Ordering::Acquire) != handle.generation()
            {
                return Err(AbiStatus::StaleHandle);
            }
            Ok(DriverSlotInfo {
                handle,
                class_code: meta.class_code,
                subclass: meta.subclass,
                prog_if: meta.prog_if,
                _pad0: 0,
                port_or_bus_id: meta.port_or_bus_id,
                _pad1: 0,
                mod_entry: meta.mod_entry,
                detach_entry: meta.detach_entry,
                token: meta.token,
            })
        }

        pub fn detach(&self, handle: DriverHandle) -> Result<DriverSlotInfo, AbiStatus> {
            if !handle.is_valid() {
                return Err(AbiStatus::NotFound);
            }
            let idx = handle.slot_index() as usize;
            if idx >= N {
                return Err(AbiStatus::NotFound);
            }
            let slot = &self.slots[idx];
            let cur_gen = slot.generation.load(Ordering::Acquire);
            if cur_gen != handle.generation() {
                return Err(AbiStatus::StaleHandle);
            }
            if slot
                .occupied
                .compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return if slot.generation.load(Ordering::Acquire) != handle.generation() {
                    Err(AbiStatus::StaleHandle)
                } else {
                    Err(AbiStatus::NotFound)
                };
            }
            if slot.generation.load(Ordering::Acquire) != handle.generation() {
                slot.occupied.store(1, Ordering::Release);
                return Err(AbiStatus::StaleHandle);
            }
            // SAFETY: Exclusive slot ownership held under `occupied == 2`.
            let meta = unsafe { *slot.meta.get() };
            // SAFETY: Zero slot metadata prior to freeing slot and advancing generation.
            unsafe { *slot.meta.get() = DriverSlotMeta::empty() };
            let next_gen = if cur_gen == u16::MAX { 1 } else { cur_gen + 1 };
            slot.generation.store(next_gen, Ordering::Release);
            slot.occupied.store(0, Ordering::Release);
            Ok(DriverSlotInfo {
                handle,
                class_code: meta.class_code,
                subclass: meta.subclass,
                prog_if: meta.prog_if,
                _pad0: 0,
                port_or_bus_id: meta.port_or_bus_id,
                _pad1: 0,
                mod_entry: meta.mod_entry,
                detach_entry: meta.detach_entry,
                token: meta.token,
            })
        }

        pub fn sync_external(
            &self,
            handle: DriverHandle,
            class_code: u8,
            subclass: u8,
            prog_if: u8,
            port_or_bus_id: u16,
            mod_entry: u64,
            detach_entry: u64,
            token: CapabilityToken,
        ) -> Result<(), AbiStatus> {
            if !handle.is_valid() {
                return Err(AbiStatus::NotFound);
            }
            let idx = handle.slot_index() as usize;
            if idx >= N {
                return Err(AbiStatus::NotFound);
            }
            let slot = &self.slots[idx];
            loop {
                let occ = slot.occupied.load(Ordering::Acquire);
                if occ == 2 {
                    core::hint::spin_loop();
                    continue;
                }
                if slot
                    .occupied
                    .compare_exchange(occ, 2, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let cur_gen = slot.generation.load(Ordering::Acquire);
                    if handle.generation() < cur_gen {
                        slot.occupied.store(occ, Ordering::Release);
                        return Err(AbiStatus::StaleHandle);
                    }
                    slot.generation.store(handle.generation(), Ordering::Release);
                    // SAFETY: Exclusive slot ownership guaranteed while `occupied == 2`.
                    unsafe {
                        *slot.meta.get() = DriverSlotMeta {
                            class_code,
                            subclass,
                            prog_if,
                            port_or_bus_id,
                            mod_entry,
                            detach_entry,
                            token,
                        };
                    }
                    slot.occupied.store(1, Ordering::Release);
                    return Ok(());
                }
            }
        }

        pub fn find_by_port(&self, port_or_bus_id: u16) -> Option<DriverHandle> {
            let mut i = 0usize;
            while i < N {
                let slot = &self.slots[i];
                if slot.occupied.load(Ordering::Acquire) == 1 {
                    let g = slot.generation.load(Ordering::Acquire);
                    // SAFETY: Slot active; verified again below against torn reads.
                    let meta = unsafe { *slot.meta.get() };
                    if slot.occupied.load(Ordering::Acquire) == 1
                        && slot.generation.load(Ordering::Acquire) == g
                        && meta.port_or_bus_id == port_or_bus_id
                    {
                        return DriverHandle::encode(g, i as u16);
                    }
                }
                i += 1;
            }
            None
        }

        pub fn resolve_slot_handle(&self, slot_idx: u16) -> Option<DriverHandle> {
            let idx = slot_idx as usize;
            if idx >= N {
                return None;
            }
            let slot = &self.slots[idx];
            if slot.occupied.load(Ordering::Acquire) == 1 {
                let g = slot.generation.load(Ordering::Acquire);
                DriverHandle::encode(g, slot_idx)
            } else {
                None
            }
        }

        pub fn active_count(&self) -> u32 {
            let mut cnt = 0u32;
            let mut i = 0usize;
            while i < N {
                if self.slots[i].occupied.load(Ordering::Acquire) == 1 {
                    cnt = cnt.saturating_add(1);
                }
                i += 1;
            }
            cnt
        }
    }
}

/// Boilerplate-free `.adm` driver base macro: instantiates `#![no_std]` panic handler,
/// `KernelServiceClient`, and DMA-backed `DmaPoolAllocator` wrapper without pulling in `alloc`/`std`.
#[macro_export]
macro_rules! ak_driver_base {
    () => {
        static KSVC: $crate::driver_base::KernelServiceClient =
            $crate::driver_base::KernelServiceClient::new();
        static DRV_DMA_ALLOC: $crate::driver_base::DmaPoolAllocator =
            $crate::driver_base::DmaPoolAllocator::new();

        #[inline]
        #[allow(dead_code)]
        fn ak_dma_allocator_ref() -> &'static $crate::driver_base::DmaPoolAllocator {
            &DRV_DMA_ALLOC
        }

        /// Unified user-space syscall gate across x86_64 (`syscall`), AArch64 (`svc #0`),
        /// and RISC-V 64 (`ecall`).
        #[inline(always)]
        #[allow(dead_code)]
        pub fn ak_syscall(id: usize, arg0: u64, arg1: u64, arg2: u64) -> isize {
            $crate::arch_syscall(id, arg0, arg1, arg2)
        }

        /// Reads a 32-bit device register at `UNIVERSAL_MMIO_BASE + offset`.
        #[inline(always)]
        #[allow(dead_code)]
        pub fn ak_mmio_read32(offset: usize) -> u32 {
            let addr = $crate::UNIVERSAL_MMIO_BASE.wrapping_add(offset) as *const u32;
            // SAFETY: Uniform user-mode MMIO window mapped by kernel MMU at `UNIVERSAL_MMIO_BASE`.
            unsafe { core::ptr::read_volatile(addr) }
        }

        /// Writes a 32-bit device register at `UNIVERSAL_MMIO_BASE + offset`.
        #[inline(always)]
        #[allow(dead_code)]
        pub fn ak_mmio_write32(offset: usize, val: u32) {
            let addr = $crate::UNIVERSAL_MMIO_BASE.wrapping_add(offset) as *mut u32;
            // SAFETY: Uniform user-mode MMIO window mapped by kernel MMU at `UNIVERSAL_MMIO_BASE`.
            unsafe { core::ptr::write_volatile(addr, val) };
        }

        /// Allocates automatically cache-coherent DMA memory via `KSVC` or `SYS_DMA_ALLOC`.
        #[inline]
        #[allow(dead_code)]
        pub fn ak_dma_alloc(size: usize, align: usize, out_phys: &mut u64) -> *mut u8 {
            KSVC.alloc_dma(size, align, out_phys)
        }

        /// Reads an 8-bit legacy I/O port through the kernel `SYS_PORT_IO` syscall gate.
        #[inline(always)]
        #[allow(dead_code)]
        pub fn ak_port_in8(port: u16) -> u8 {
            let rc = ak_syscall($crate::SYS_PORT_IO, port as u64, 0, 0);
            if rc < 0 { 0xFF } else { (rc & 0xFF) as u8 }
        }

        /// Writes an 8-bit legacy I/O port through the kernel `SYS_PORT_IO` syscall gate.
        #[inline(always)]
        #[allow(dead_code)]
        pub fn ak_port_out8(port: u16, val: u8) -> bool {
            ak_syscall($crate::SYS_PORT_IO, port as u64, 1, val as u64) >= 0
        }

        #[cfg(not(test))]
        #[panic_handler]
        fn ak_driver_panic(_info: &core::panic::PanicInfo<'_>) -> ! {
            loop {
                core::hint::spin_loop();
            }
        }
    };
}

// ---------------------------------------------------------------------------
// Compile-Time Binary Layout Freeze Assertions (Size, Alignment, Offsets)
// ---------------------------------------------------------------------------

const _: () = {
    use core::mem::{align_of, offset_of, size_of};

    assert!(size_of::<Akb9Header>() == 64 && align_of::<Akb9Header>() == 64);
    assert!(offset_of!(Akb9Header, magic) == 0);
    assert!(offset_of!(Akb9Header, major_version) == 4);
    assert!(offset_of!(Akb9Header, header_size) == 12);
    assert!(offset_of!(Akb9Header, x86_64_entry_offset) == 16);
    assert!(offset_of!(Akb9Header, reserved) == 52);
    assert!(offset_of!(Akb9Header, signature) == 56);

    assert!(size_of::<Akb9ArchSlice>() == 32 && align_of::<Akb9ArchSlice>() == 8);
    assert!(offset_of!(Akb9ArchSlice, isa_id) == 0);
    assert!(offset_of!(Akb9ArchSlice, offset) == 8);
    assert!(offset_of!(Akb9ArchSlice, entry_vaddr) == 24);

    assert!(size_of::<Akb9FatHeader>() == 128 && align_of::<Akb9FatHeader>() == 16);
    assert!(offset_of!(Akb9FatHeader, slices) == 16);
    assert!(offset_of!(Akb9FatHeader, total_size) == 112);
    assert!(offset_of!(Akb9FatHeader, header_crc32) == 120);

    assert!(size_of::<Akb9IrHeader>() == 64 && align_of::<Akb9IrHeader>() == 4);
    assert!(offset_of!(Akb9IrHeader, ir_inst_count) == 16);
    assert!(offset_of!(Akb9IrHeader, profile_magic) == 32);
    assert!(offset_of!(Akb9IrHeader, reserved) == 40);

    assert!(size_of::<Akb9IrInst>() == 16 && align_of::<Akb9IrInst>() == 8);
    assert!(size_of::<NativeCacheHeader>() == 32 && align_of::<NativeCacheHeader>() == 4);
    assert!(size_of::<Adm8Header>() == 64 && align_of::<Adm8Header>() == 64);
    assert!(offset_of!(Adm8Header, reserved) == 12);
    assert!(offset_of!(Adm8Header, name) == 44);
    assert!(size_of::<Aep8Header>() == 64 && align_of::<Aep8Header>() == 64);
    assert!(offset_of!(Aep8Header, name) == 36);

    assert!(size_of::<CapabilityToken>() == 40 && align_of::<CapabilityToken>() == 8);
    assert!(offset_of!(CapabilityToken, slot_id) == 0);
    assert!(offset_of!(CapabilityToken, perms) == 8);
    assert!(offset_of!(CapabilityToken, mmio_base) == 16);
    assert!(offset_of!(CapabilityToken, mmio_size) == 24);
    assert!(offset_of!(CapabilityToken, irq_vector) == 32);
    assert!(offset_of!(CapabilityToken, nonce) == 36);

    assert!(size_of::<MmioBar>() == 24 && align_of::<MmioBar>() == 8);
    assert!(offset_of!(MmioBar, phys_addr) == 0);
    assert!(offset_of!(MmioBar, size) == 8);

    assert!(size_of::<FbInfo>() == 32 && align_of::<FbInfo>() == 8);
    assert!(offset_of!(FbInfo, phys_addr) == 0);
    assert!(offset_of!(FbInfo, size_bytes) == 8);
    assert!(offset_of!(FbInfo, width) == 16);
    assert!(offset_of!(FbInfo, height) == 20);
    assert!(offset_of!(FbInfo, stride_pixels) == 24);
    assert!(offset_of!(FbInfo, pixel_format) == 28);

    assert!(size_of::<MemRegion>() == 24 && align_of::<MemRegion>() == 8);
    assert!(size_of::<BootModule>() == 24 && align_of::<BootModule>() == 8);
    assert!(size_of::<PciSegmentDesc>() == 16 && align_of::<PciSegmentDesc>() == 8);
    assert!(offset_of!(PciSegmentDesc, ecam_base) == 0);
    assert!(offset_of!(PciSegmentDesc, segment_group) == 8);

    assert!(size_of::<DeviceResource>() == 24 && align_of::<DeviceResource>() == 8);
    assert!(size_of::<UniversalDevice>() == 248 && align_of::<UniversalDevice>() == 8);
    assert!(offset_of!(UniversalDevice, class_code) == 7);
    assert!(offset_of!(UniversalDevice, irq_line) == 32);
    assert!(offset_of!(UniversalDevice, raw_identifier) == 36);
    assert!(offset_of!(UniversalDevice, bars) == 104);

    assert!(size_of::<AcpiTableSummary>() == 32 && align_of::<AcpiTableSummary>() == 8);
    assert!(offset_of!(AcpiTableSummary, phys_addr) == 16);

    assert!(size_of::<BootHandoff>() == 68016 && align_of::<BootHandoff>() == 8);
    assert!(offset_of!(BootHandoff, hhdm_offset) == 8);
    assert!(offset_of!(BootHandoff, rsdp_phys) == 16);
    assert!(offset_of!(BootHandoff, dtb_phys) == 24);
    assert!(offset_of!(BootHandoff, serial_base) == 32);
    assert!(offset_of!(BootHandoff, fb) == 40);
    assert!(offset_of!(BootHandoff, regions) == 80);
    assert!(offset_of!(BootHandoff, segments) == 3152);
    assert!(offset_of!(BootHandoff, modules) == 3288);
    assert!(offset_of!(BootHandoff, acpi_tables) == 3504);
    assert!(offset_of!(BootHandoff, devices) == 4528);

    assert!(size_of::<HardwareNode>() == 208 && align_of::<HardwareNode>() == 8);
    assert!(offset_of!(HardwareNode, class_code) == 3);
    assert!(offset_of!(HardwareNode, logical_class) == 6);
    assert!(offset_of!(HardwareNode, irq_vector) == 12);
    assert!(offset_of!(HardwareNode, bars) == 24);
    assert!(offset_of!(HardwareNode, cap) == 168);

    assert!(size_of::<SavedHardwareProfile>() == 13568 && align_of::<SavedHardwareProfile>() == 64);
    assert!(offset_of!(SavedHardwareProfile, magic) == 0);
    assert!(offset_of!(SavedHardwareProfile, version) == 8);
    assert!(offset_of!(SavedHardwareProfile, node_count) == 20);
    assert!(offset_of!(SavedHardwareProfile, ecam_base) == 24);
    assert!(offset_of!(SavedHardwareProfile, fb) == 48);
    assert!(offset_of!(SavedHardwareProfile, segments) == 80);
    assert!(offset_of!(SavedHardwareProfile, nodes) == 208);
    assert!(offset_of!(SavedHardwareProfile, crc32) == 13520);

    assert!(size_of::<HotPlugEvent>() == 48 && align_of::<HotPlugEvent>() == 8);
    assert!(size_of::<IpcMessage>() == 128 && align_of::<IpcMessage>() == 64);
    assert!(size_of::<GuiSurfaceGrant>() == 80 && align_of::<GuiSurfaceGrant>() == 8);
    assert!(size_of::<TelemetryNodeSummary>() == 16 && align_of::<TelemetryNodeSummary>() == 8);
    assert!(size_of::<KernelTelemetryView>() == 352 && align_of::<KernelTelemetryView>() == 8);

    assert!(size_of::<GuiAbiHandshake>() == 448 && align_of::<GuiAbiHandshake>() == 16);
    assert!(offset_of!(GuiAbiHandshake, abi_version) == 0);
    assert!(offset_of!(GuiAbiHandshake, frame_seq) == 4);
    assert!(offset_of!(GuiAbiHandshake, surface) == 8);
    assert!(offset_of!(GuiAbiHandshake, telemetry) == 88);

    assert!(size_of::<DriverAbiRequest>() == 160 && align_of::<DriverAbiRequest>() == 8);
    assert!(offset_of!(DriverAbiRequest, abi_version) == 0);
    assert!(offset_of!(DriverAbiRequest, op) == 4);
    assert!(offset_of!(DriverAbiRequest, token) == 32);
    assert!(offset_of!(DriverAbiRequest, hotplug) == 72);
    assert!(offset_of!(DriverAbiRequest, profile_ptr) == 120);
    assert!(offset_of!(DriverAbiRequest, hid_ring) == 128);
    assert!(offset_of!(DriverAbiRequest, buf_ptr) == 136);
    assert!(offset_of!(DriverAbiRequest, struct_size) == 144);
    assert!(offset_of!(DriverAbiRequest, _reserved) == 148);
    assert!(offset_of!(DriverAbiRequest, live_registry_ptr) == 152);

    assert!(size_of::<DeviceBarResource>() == 24 && align_of::<DeviceBarResource>() == 8);
    assert!(size_of::<CpuTopologySummary>() == 48 && align_of::<CpuTopologySummary>() == 8);
    assert!(size_of::<UniversalDeviceSlot>() == 264 && align_of::<UniversalDeviceSlot>() == 8);
    assert!(offset_of!(UniversalDeviceSlot, capability_token) == 0);
    assert!(offset_of!(UniversalDeviceSlot, bars) == 56);
    assert!(offset_of!(UniversalDeviceSlot, raw_identifier) == 200);
    assert!(size_of::<LiveDeviceRegistry>() == 192 && align_of::<LiveDeviceRegistry>() == 64);
    assert!(offset_of!(LiveDeviceRegistry, capacity) == 12);
    assert!(offset_of!(LiveDeviceRegistry, total_bytes) == 16);
    assert!(offset_of!(LiveDeviceRegistry, generation_seq) == 24);
    assert!(offset_of!(LiveDeviceRegistry, board_signature) == 48);
    assert!(offset_of!(LiveDeviceRegistry, hmac_signature) == 80);
    assert!(offset_of!(LiveDeviceRegistry, cpu_topology) == 112);

    assert!(size_of::<OsAbiRequest>() == 96 && align_of::<OsAbiRequest>() == 8);
    assert!(offset_of!(OsAbiRequest, abi_version) == 0);
    assert!(offset_of!(OsAbiRequest, storage_cap) == 24);
    assert!(offset_of!(OsAbiRequest, profile_ptr) == 64);
    assert!(offset_of!(OsAbiRequest, block_write_addr) == 80);
    assert!(offset_of!(OsAbiRequest, struct_size) == 88);
    assert!(offset_of!(OsAbiRequest, _reserved) == 92);

    assert!(size_of::<VfsDirEntry>() == 48 && align_of::<VfsDirEntry>() == 4);
    assert!(size_of::<VfsDirSnapshot>() == 1168 && align_of::<VfsDirSnapshot>() == 4);
    assert!(size_of::<AppSurfaceGrant>() == 80 && align_of::<AppSurfaceGrant>() == 8);

    assert!(size_of::<AppAbiRequest>() == 152 && align_of::<AppAbiRequest>() == 8);
    assert!(offset_of!(AppAbiRequest, abi_version) == 0);
    assert!(offset_of!(AppAbiRequest, surface) == 40);
    assert!(offset_of!(AppAbiRequest, telemetry) == 120);
    assert!(offset_of!(AppAbiRequest, vfs) == 128);
    assert!(offset_of!(AppAbiRequest, struct_size) == 136);
    assert!(offset_of!(AppAbiRequest, _reserved) == 140);
    assert!(offset_of!(AppAbiRequest, ext_keycode) == 144);

    assert!(size_of::<AbantoAbiVTable>() == 88 && align_of::<AbantoAbiVTable>() == 8);
    assert!(offset_of!(AbantoAbiVTable, abi_version) == 0);
    assert!(offset_of!(AbantoAbiVTable, struct_size) == 4);
    assert!(offset_of!(AbantoAbiVTable, driver_entry) == 8);
    assert!(offset_of!(AbantoAbiVTable, driver_hotplug) == 16);
    assert!(offset_of!(AbantoAbiVTable, os_entry) == 24);
    assert!(offset_of!(AbantoAbiVTable, gui_entry) == 32);
    assert!(offset_of!(AbantoAbiVTable, app_entry) == 40);
    assert!(offset_of!(AbantoAbiVTable, block_write) == 48);
    assert!(offset_of!(AbantoAbiVTable, _reserved) == 56);

    assert!(size_of::<KernelServiceVTable>() == 96 && align_of::<KernelServiceVTable>() == 8);
    assert!(offset_of!(KernelServiceVTable, alloc_dma) == 8);
    assert!(offset_of!(KernelServiceVTable, free_dma) == 16);
    assert!(offset_of!(KernelServiceVTable, map_mmio) == 24);
    assert!(offset_of!(KernelServiceVTable, register_irq) == 32);
    assert!(offset_of!(KernelServiceVTable, sleep_ns) == 40);
    assert!(offset_of!(KernelServiceVTable, klog) == 48);
    assert!(offset_of!(KernelServiceVTable, register_subsystem) == 56);
    assert!(offset_of!(KernelServiceVTable, _reserved) == 64);

    assert!(size_of::<BlockDeviceOps>() == 88 && align_of::<BlockDeviceOps>() == 8);
    assert!(offset_of!(BlockDeviceOps, capacity_sectors) == 16);
    assert!(offset_of!(BlockDeviceOps, read_sectors) == 24);
    assert!(offset_of!(BlockDeviceOps, write_sectors) == 32);
    assert!(offset_of!(BlockDeviceOps, flush) == 40);
    assert!(offset_of!(BlockDeviceOps, ctx) == 48);
    assert!(offset_of!(BlockDeviceOps, _reserved) == 56);

    assert!(size_of::<UsbHostOps>() == 80 && align_of::<UsbHostOps>() == 8);
    assert!(offset_of!(UsbHostOps, init_controller) == 16);
    assert!(offset_of!(UsbHostOps, enumerate_ports) == 24);
    assert!(offset_of!(UsbHostOps, submit_transfer) == 32);
    assert!(offset_of!(UsbHostOps, ctx) == 40);
    assert!(offset_of!(UsbHostOps, _reserved) == 48);

    assert!(size_of::<HidInputOps>() == 72 && align_of::<HidInputOps>() == 8);
    assert!(offset_of!(HidInputOps, bind_device) == 16);
    assert!(offset_of!(HidInputOps, poll_events) == 24);
    assert!(offset_of!(HidInputOps, ctx) == 32);
    assert!(offset_of!(HidInputOps, _reserved) == 40);

    assert!(size_of::<NetDeviceOps>() == 88 && align_of::<NetDeviceOps>() == 8);
    assert!(offset_of!(NetDeviceOps, mac_addr) == 8);
    assert!(offset_of!(NetDeviceOps, mtu) == 16);
    assert!(offset_of!(NetDeviceOps, get_link_status) == 24);
    assert!(offset_of!(NetDeviceOps, tx_packet) == 32);
    assert!(offset_of!(NetDeviceOps, rx_packet) == 40);
    assert!(offset_of!(NetDeviceOps, ctx) == 48);
    assert!(offset_of!(NetDeviceOps, _reserved) == 56);

    assert!(size_of::<AudioDeviceOps>() == 88 && align_of::<AudioDeviceOps>() == 8);
    assert!(offset_of!(AudioDeviceOps, sample_rate) == 8);
    assert!(offset_of!(AudioDeviceOps, configure_pcm) == 16);
    assert!(offset_of!(AudioDeviceOps, submit_dma_period) == 24);
    assert!(offset_of!(AudioDeviceOps, capture_dma_period) == 32);
    assert!(offset_of!(AudioDeviceOps, set_playback_state) == 40);
    assert!(offset_of!(AudioDeviceOps, ctx) == 48);
    assert!(offset_of!(AudioDeviceOps, _reserved) == 56);

    assert!(size_of::<DisplayDeviceOps>() == 104 && align_of::<DisplayDeviceOps>() == 8);
    assert!(offset_of!(DisplayDeviceOps, fb_phys_addr) == 24);
    assert!(offset_of!(DisplayDeviceOps, fb_size_bytes) == 32);
    assert!(offset_of!(DisplayDeviceOps, get_scanout) == 40);
    assert!(offset_of!(DisplayDeviceOps, modeset) == 48);
    assert!(offset_of!(DisplayDeviceOps, submit_cmd_buf) == 56);
    assert!(offset_of!(DisplayDeviceOps, ctx) == 64);
    assert!(offset_of!(DisplayDeviceOps, _reserved) == 72);

    assert!(size_of::<PowerDeviceOps>() == 120 && align_of::<PowerDeviceOps>() == 8);
    assert!(offset_of!(PowerDeviceOps, acpi_rsdp_phys) == 16);
    assert!(offset_of!(PowerDeviceOps, pm1a_cnt_blk) == 24);
    assert!(offset_of!(PowerDeviceOps, pm1b_cnt_blk) == 32);
    assert!(offset_of!(PowerDeviceOps, reset_reg_addr) == 40);
    assert!(offset_of!(PowerDeviceOps, slp_typ_s5) == 48);
    assert!(offset_of!(PowerDeviceOps, trigger_power) == 56);
    assert!(offset_of!(PowerDeviceOps, notify_drivers) == 64);
    assert!(offset_of!(PowerDeviceOps, on_power_state_change) == 72);
    assert!(offset_of!(PowerDeviceOps, ctx) == 80);
    assert!(offset_of!(PowerDeviceOps, _reserved) == 88);

    assert!(size_of::<DevIoctlRequest>() == 104 && align_of::<DevIoctlRequest>() == 8);
    assert!(offset_of!(DevIoctlRequest, ioctl_cmd) == 8);
    assert!(offset_of!(DevIoctlRequest, action) == 12);
    assert!(offset_of!(DevIoctlRequest, acpi_rsdp_or_dtb) == 32);
    assert!(offset_of!(DevIoctlRequest, token) == 48);
    assert!(offset_of!(DevIoctlRequest, _reserved) == 88);

    assert!(size_of::<DriverHandle>() == 4 && align_of::<DriverHandle>() == 4);
    assert!(size_of::<driver_base::DriverSlotInfo>() == 72 && align_of::<driver_base::DriverSlotInfo>() == 8);
    assert!(size_of::<OsAppEndpointDesc>() == 96 && align_of::<OsAppEndpointDesc>() == 8);
    assert!(size_of::<OsHotPlugBridge>() == 88 && align_of::<OsHotPlugBridge>() == 8);
};


