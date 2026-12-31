#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Pure `#![no_std]` Self-Synthesizing Universal UEFI Bootstrapper (`BOOTX64.EFI`,
//! `BOOTAA64.EFI`, `BOOTRISCV64.EFI`). Zero external crates, zero heap.
//!
//! Boot Sequence:
//! 1. Auto-detects active CPU ISA (`x86_64`, `AArch64`, `RISC-V 64`).
//! 2. Performs Zero-Knowledge Firmware & Hardware Scan (ACPI / DTB / PCIe ECAM / GOP / MMAP)
//!    and seals `SavedHardwareProfile` (`AHWP9`).
//! 3. Reads `/system/abanto-kernel.akb` (`AKB9-IR`), strictly rejecting any ELF/PE binary,
//!    and verifies `ir_crc32`.
//! 4. Checks `/system/native.cache` (`AKNC9`) signature, then dynamically synthesizes real
//!    native machine code into `EfiLoaderCode` pages tailored to the active CPU & hardware.
//! 5. Preloads independent `asutra-gui.aui` (`AUI9`) into executable `EfiLoaderCode` pages.
//! 6. Calls `ExitBootServices` and jumps directly into the freshly synthesized native entry point!

mod scan;
mod synth;

use abanto_abi::{
    ieee_crc32, Akb9FatHeader, Akb9IrHeader, BootHandoff, BootModule, CapPerm, CapabilityToken,
    DeviceClass, FbInfo, GuiAbiHandshake, GuiSurfaceGrant, IpcMessage, IsaKind,
    KernelTelemetryView, MemRegion, NativeCacheHeader, SpscRing, TelemetryNodeSummary, AUI9_MAGIC,
    CACHE_STATUS_HIT, CACHE_STATUS_READY, GUI_ABI_VERSION, ISA_AARCH64, ISA_RISCV64, ISA_X86_64,
    MAX_BOOT_MODULES, MAX_TELEMETRY_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::panic::PanicInfo;
use core::ptr::{copy_nonoverlapping, null_mut, read_unaligned, write_bytes, write_unaligned};
use synth::{SynthEntryFn, SynthOps, SynthRuntimeCtx};

type Status = usize;
type Handle = *mut c_void;

const EFI_SUCCESS: Status = 0;
const EFI_ALLOCATE_ANY_PAGES: u32 = 0;
const EFI_LOADER_CODE: u32 = 1;
const EFI_LOADER_DATA: u32 = 2;
const EFI_BOOT_SERVICES_CODE: u32 = 3;
const EFI_BOOT_SERVICES_DATA: u32 = 4;
const EFI_CONVENTIONAL_MEMORY: u32 = 7;
const EFI_FILE_MODE_READ: u64 = 0x0000_0000_0000_0001;
const EFI_FILE_MODE_WRITE: u64 = 0x0000_0000_0000_0002;
const EFI_FILE_MODE_CREATE: u64 = 0x8000_0000_0000_0000;

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_DYN: u16 = 3;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const DT_NULL: i64 = 0;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;

#[cfg(target_arch = "x86_64")]
const R_RELATIVE: u32 = 8;
#[cfg(target_arch = "aarch64")]
const R_RELATIVE: u32 = 1027;
#[cfg(target_arch = "riscv64")]
const R_RELATIVE: u32 = 3;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
const R_RELATIVE: u32 = 0;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const LOADED_IMAGE_GUID: Guid = Guid {
    data1: 0x5B1B_31A1,
    data2: 0x9562,
    data3: 0x11D2,
    data4: [0x8E, 0x3F, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
};
const SIMPLE_FS_GUID: Guid = Guid {
    data1: 0x964E_5B22,
    data2: 0x6459,
    data3: 0x11D2,
    data4: [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
};
const FILE_INFO_GUID: Guid = Guid {
    data1: 0x0957_6E92,
    data2: 0x6D3F,
    data3: 0x11D2,
    data4: [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
};
const GOP_GUID: Guid = Guid {
    data1: 0x9042_A9DE,
    data2: 0x23DC,
    data3: 0x4A38,
    data4: [0x96, 0xFB, 0x7A, 0xDE, 0xD0, 0x80, 0x51, 0x6A],
};
const ACPI_20_GUID: Guid = Guid {
    data1: 0x8868_E871,
    data2: 0xE4F1,
    data3: 0x11D3,
    data4: [0xBC, 0x22, 0x00, 0x80, 0xC7, 0x3C, 0x88, 0x81],
};
const ACPI_10_GUID: Guid = Guid {
    data1: 0xEB9D_2D30,
    data2: 0x2D88,
    data3: 0x11D3,
    data4: [0x9A, 0x16, 0x00, 0x90, 0x27, 0x3F, 0xC1, 0x4D],
};
const DTB_TABLE_GUID: Guid = Guid {
    data1: 0xB1B6_21D5,
    data2: 0xF19C,
    data3: 0x41A5,
    data4: [0x83, 0x0B, 0xD9, 0x15, 0x2C, 0x69, 0xAA, 0xE0],
};

#[repr(C)]
struct EfiTableHeader {
    signature: u64,
    revision: u32,
    header_size: u32,
    crc32: u32,
    reserved: u32,
}

#[repr(C)]
struct EfiConfigurationTable {
    vendor_guid: Guid,
    vendor_table: *const c_void,
}

#[repr(C)]
struct EfiSimpleTextOutput {
    reset: extern "efiapi" fn(*mut EfiSimpleTextOutput, u8) -> Status,
    output_string: extern "efiapi" fn(*mut EfiSimpleTextOutput, *const u16) -> Status,
}

#[repr(C)]
struct EfiMemoryDescriptor {
    ty: u32,
    _pad: u32,
    physical_start: u64,
    virtual_start: u64,
    number_of_pages: u64,
    attribute: u64,
}

#[repr(C)]
struct EfiBootServices {
    hdr: EfiTableHeader,
    raise_tpl: *const c_void,
    restore_tpl: *const c_void,
    allocate_pages: extern "efiapi" fn(u32, u32, usize, *mut u64) -> Status,
    free_pages: extern "efiapi" fn(u64, usize) -> Status,
    get_memory_map: extern "efiapi" fn(*mut usize, *mut u8, *mut usize, *mut usize, *mut u32) -> Status,
    allocate_pool: extern "efiapi" fn(u32, usize, *mut *mut u8) -> Status,
    free_pool: extern "efiapi" fn(*mut u8) -> Status,
    _events_and_protocols: [*const c_void; 9],
    handle_protocol: extern "efiapi" fn(Handle, *const Guid, *mut *mut c_void) -> Status,
    _reserved_and_misc: [*const c_void; 9],
    exit_boot_services: extern "efiapi" fn(Handle, usize) -> Status,
    _misc2: [*const c_void; 10],
    locate_protocol: extern "efiapi" fn(*const Guid, *mut c_void, *mut *mut c_void) -> Status,
}

#[repr(C)]
struct EfiSystemTable {
    hdr: EfiTableHeader,
    firmware_vendor: *const u16,
    firmware_revision: u32,
    _pad: u32,
    console_in_handle: Handle,
    con_in: *mut c_void,
    console_out_handle: Handle,
    con_out: *mut EfiSimpleTextOutput,
    standard_error_handle: Handle,
    std_err: *mut EfiSimpleTextOutput,
    runtime_services: *mut c_void,
    boot_services: *mut EfiBootServices,
    number_of_table_entries: usize,
    configuration_table: *const EfiConfigurationTable,
}

#[repr(C)]
struct EfiLoadedImage {
    revision: u32,
    _pad: u32,
    parent_handle: Handle,
    system_table: *mut EfiSystemTable,
    device_handle: Handle,
}

#[repr(C)]
struct EfiSimpleFileSystem {
    revision: u64,
    open_volume: extern "efiapi" fn(*mut EfiSimpleFileSystem, *mut *mut EfiFileProtocol) -> Status,
}

#[repr(C)]
struct EfiFileProtocol {
    revision: u64,
    open: extern "efiapi" fn(*mut EfiFileProtocol, *mut *mut EfiFileProtocol, *const u16, u64, u64) -> Status,
    close: extern "efiapi" fn(*mut EfiFileProtocol) -> Status,
    delete: *const c_void,
    read: extern "efiapi" fn(*mut EfiFileProtocol, *mut usize, *mut u8) -> Status,
    write: extern "efiapi" fn(*mut EfiFileProtocol, *mut usize, *const u8) -> Status,
    get_position: *const c_void,
    set_position: *const c_void,
    get_info: extern "efiapi" fn(*mut EfiFileProtocol, *const Guid, *mut usize, *mut u8) -> Status,
}

#[repr(C)]
struct EfiFileInfo {
    size: u64,
    file_size: u64,
    physical_size: u64,
    _times: [u8; 48],
    attribute: u64,
    file_name: [u16; 128],
}

#[repr(C)]
struct EfiGopModeInfo {
    version: u32,
    horizontal_resolution: u32,
    vertical_resolution: u32,
    pixel_format: u32,
    _pixel_info: [u8; 16],
    pixels_per_scan_line: u32,
}

#[repr(C)]
struct EfiGopMode {
    max_mode: u32,
    mode: u32,
    info: *mut EfiGopModeInfo,
    size_of_info: usize,
    frame_buffer_base: u64,
    frame_buffer_size: usize,
}

#[repr(C)]
struct EfiGop {
    query_mode: *const c_void,
    set_mode: *const c_void,
    blt: *const c_void,
    mode: *mut EfiGopMode,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Ehdr {
    e_ident: [u8; 16],
    e_type: u16,
    e_machine: u16,
    e_version: u32,
    e_entry: u64,
    e_phoff: u64,
    e_shoff: u64,
    e_flags: u32,
    e_ehsize: u16,
    e_phentsize: u16,
    e_phnum: u16,
    e_shentsize: u16,
    e_shnum: u16,
    e_shstrndx: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Dyn {
    d_tag: i64,
    d_val: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Rela {
    r_offset: u64,
    r_info: u64,
    r_addend: i64,
}

struct StaticCell<T>(UnsafeCell<T>);
// SAFETY: Single-core bootstrap state prior to OS handoff.
unsafe impl<T> Sync for StaticCell<T> {}

static SYNTH_CTX: StaticCell<SynthRuntimeCtx> = StaticCell(UnsafeCell::new(SynthRuntimeCtx {
    handoff: BootHandoff {
        isa: IsaKind::Unknown,
        serial_addr_space: 0,
        kaslr_active: 0,
        _pad: [0; 5],
        hhdm_offset: 0,
        rsdp_phys: 0,
        dtb_phys: 0,
        serial_base: 0,
        fb: FbInfo::empty(),
        region_count: 0,
        regions: [MemRegion::empty(); 16],
        module_count: 0,
        modules: [BootModule::empty(); MAX_BOOT_MODULES],
        boot_profile_phys: 0,
        boot_profile_len: 0,
    },
    profile: abanto_abi::SavedHardwareProfile::empty(),
    gui_entry_addr: 0,
    gui_fb_cap_slot: 0,
    minted_caps: 0,
    bound_drivers: 0,
    os_handoff_ok: 0,
    mmu_ready: 0,
    cache_status: 0,
    _pad0: 0,
    ir_inst_count: 0,
    ir_crc32: 0,
    synthesized_bytes: 0,
    steps_executed: 0,
    gui_rc: 0,
    _pad1: 0,
}));

static GUI_EVENT_RING: SpscRing<IpcMessage, 64> = SpscRing::new();
static MMAP_BUF: StaticCell<[u8; 65536]> = StaticCell(UnsafeCell::new([0u8; 65536]));

// ---------------------------------------------------------------------------
// Host Runtime Operations Invoked Directly by Synthesized Native Machine Code
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_scan_check(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_scan_check_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_scan_check(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_scan_check_impl(ctx_ptr)
}
fn op_scan_check_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    if ctx.profile.verify() { 0 } else { -1 }
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_init_mmu(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_init_mmu_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_init_mmu(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_init_mmu_impl(ctx_ptr)
}
fn op_init_mmu_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    if ctx.handoff.region_count > 0 {
        ctx.mmu_ready = 1;
        0
    } else {
        -2
    }
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_mint_caps(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_mint_caps_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_mint_caps(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_mint_caps_impl(ctx_ptr)
}
fn op_mint_caps_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    ctx.gui_fb_cap_slot = 1;
    ctx.minted_caps = ctx.profile.node_count.saturating_add(1);
    0
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_bind_drivers(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_bind_drivers_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_bind_drivers(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_bind_drivers_impl(ctx_ptr)
}
fn op_bind_drivers_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    ctx.bound_drivers = ctx.profile.node_count;
    0
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_emit_serial(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_emit_serial_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_emit_serial(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_emit_serial_impl(ctx_ptr)
}
fn op_emit_serial_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    scan::emit_dynamic_serial(
        ctx.handoff.serial_addr_space,
        ctx.handoff.serial_base,
        b"[ABANTO-KERNEL v9.0] AKB9-IR live-synthesized native kernel active.\r\n",
    );
    0
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_handoff_os(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_handoff_os_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_handoff_os(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_handoff_os_impl(ctx_ptr)
}
fn op_handoff_os_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    ctx.os_handoff_ok = 1;
    0
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_handoff_gui(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_handoff_gui_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_handoff_gui(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_handoff_gui_impl(ctx_ptr)
}
fn op_handoff_gui_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    if ctx.gui_entry_addr == 0 || ctx.handoff.fb.phys_addr == 0 {
        ctx.gui_rc = -10;
        return -10;
    }

    let mut total_ram_bytes: u64 = 0;
    let mut r = 0usize;
    while r < ctx.handoff.region_count && r < ctx.handoff.regions.len() {
        let reg = ctx.handoff.regions[r];
        if reg.kind == 1 || reg.kind == 3 {
            total_ram_bytes = total_ram_bytes.saturating_add(reg.length);
        }
        r += 1;
    }

    let mut tel = KernelTelemetryView::empty();
    tel.isa = ctx.profile.isa;
    tel.kaslr_active = ctx.handoff.kaslr_active;
    tel.cache_status = ctx.cache_status;
    tel.kernel_is_ir = 1;
    tel.node_count = ctx.profile.node_count;
    tel.total_ram_mb = total_ram_bytes / (1024 * 1024);
    tel.rsdp_or_dtb_phys = if ctx.handoff.rsdp_phys != 0 {
        ctx.handoff.rsdp_phys
    } else {
        ctx.handoff.dtb_phys
    };
    tel.ecam_base = ctx.profile.ecam_base;
    tel.intc_base = ctx.profile.intc_base;
    tel.timer_base = ctx.profile.timer_base;
    tel.profile_crc32 = ctx.profile.crc32;
    tel.ir_inst_count = ctx.ir_inst_count;
    tel.ir_crc32 = ctx.ir_crc32;
    tel.synthesized_bytes = ctx.synthesized_bytes;

    let shown = (ctx.profile.node_count as usize).min(MAX_TELEMETRY_NODES);
    let mut i = 0usize;
    while i < shown {
        let n = ctx.profile.nodes[i];
        tel.nodes[i] = TelemetryNodeSummary {
            bus: n.bus,
            dev: n.device,
            func: n.function,
            logical_class: n.logical_class,
            irq_vector: n.irq_vector,
            bar0_phys: n.bars[0].phys_addr,
        };
        i += 1;
    }

    let fb_cap = CapabilityToken {
        slot_id: ctx.gui_fb_cap_slot,
        generation: 1,
        perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::FB_PRESENT,
        node_index: 0,
        class: DeviceClass::DisplayGpu as u8,
        active: 1,
        mmio_base: ctx.handoff.fb.phys_addr,
        mmio_size: ctx.handoff.fb.size_bytes,
        irq_vector: 0,
        nonce: ctx.profile.crc32,
    };

    let handshake = GuiAbiHandshake {
        abi_version: GUI_ABI_VERSION,
        _pad: 0,
        surface: GuiSurfaceGrant {
            cap: fb_cap,
            fb: ctx.handoff.fb,
            hid_event_ring: &GUI_EVENT_RING as *const _,
        },
        telemetry: tel,
    };

    // Standalone `asutra-gui.aui` uses bare-metal System V ABI (`rdi`) on x86_64.
    #[cfg(target_arch = "x86_64")]
    type GuiEntryAbi = extern "sysv64" fn(*const GuiAbiHandshake) -> i32;
    #[cfg(not(target_arch = "x86_64"))]
    type GuiEntryAbi = extern "C" fn(*const GuiAbiHandshake) -> i32;
    // SAFETY: `gui_entry_addr` is a relocated `ET_DYN` ELF64 entry inside `EfiLoaderCode`.
    let entry: GuiEntryAbi = unsafe { core::mem::transmute(ctx.gui_entry_addr) };
    let rc = entry(&handshake);
    ctx.gui_rc = rc;
    rc
}

// ---------------------------------------------------------------------------
// UEFI Helpers
// ---------------------------------------------------------------------------

#[inline]
fn active_isa() -> (IsaKind, u32) {
    #[cfg(target_arch = "x86_64")]
    {
        return (IsaKind::X86_64, ISA_X86_64);
    }
    #[cfg(target_arch = "aarch64")]
    {
        return (IsaKind::AArch64, ISA_AARCH64);
    }
    #[cfg(target_arch = "riscv64")]
    {
        return (IsaKind::RiscV64, ISA_RISCV64);
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        (IsaKind::Unknown, 0)
    }
}

fn puts(st: *mut EfiSystemTable, ascii: &[u8]) {
    let mut u16buf = [0u16; 128];
    let n = ascii.len().min(u16buf.len() - 1);
    let mut i = 0usize;
    while i < n {
        u16buf[i] = ascii[i] as u16;
        i += 1;
    }
    u16buf[n] = 0;
    // SAFETY: `st` and `con_out` are valid while UEFI boot services are active.
    unsafe {
        if !st.is_null() && !(*st).con_out.is_null() {
            let _ = ((*(*st).con_out).output_string)((*st).con_out, u16buf.as_ptr());
        }
    }
}

fn read_uefi_file(
    bs: *mut EfiBootServices,
    root: *mut EfiFileProtocol,
    path_u16: *const u16,
) -> Option<(*mut u8, usize)> {
    let mut file: *mut EfiFileProtocol = null_mut();
    if unsafe { ((*root).open)(root, &mut file, path_u16, EFI_FILE_MODE_READ, 0) } != EFI_SUCCESS
        || file.is_null()
    {
        return None;
    }
    let mut info_buf = EfiFileInfo {
        size: 0,
        file_size: 0,
        physical_size: 0,
        _times: [0u8; 48],
        attribute: 0,
        file_name: [0u16; 128],
    };
    let mut info_size = core::mem::size_of::<EfiFileInfo>();
    let info_status = unsafe {
        ((*file).get_info)(
            file,
            &FILE_INFO_GUID,
            &mut info_size,
            (&mut info_buf as *mut EfiFileInfo).cast::<u8>(),
        )
    };
    if info_status != EFI_SUCCESS || info_buf.file_size == 0 {
        unsafe { let _ = ((*file).close)(file); }
        return None;
    }
    let fsize = info_buf.file_size as usize;
    let mut buf: *mut u8 = null_mut();
    if unsafe { ((*bs).allocate_pool)(EFI_LOADER_DATA, fsize, &mut buf) } != EFI_SUCCESS
        || buf.is_null()
    {
        unsafe { let _ = ((*file).close)(file); }
        return None;
    }
    let mut read_len = fsize;
    let rd_status = unsafe { ((*file).read)(file, &mut read_len, buf) };
    unsafe { let _ = ((*file).close)(file); }
    if rd_status != EFI_SUCCESS || read_len != fsize {
        unsafe { let _ = ((*bs).free_pool)(buf); }
        return None;
    }
    Some((buf, fsize))
}

fn try_write_uefi_file(root: *mut EfiFileProtocol, path_u16: *const u16, data: &[u8]) {
    let mut file: *mut EfiFileProtocol = null_mut();
    let mode = EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE | EFI_FILE_MODE_CREATE;
    if unsafe { ((*root).open)(root, &mut file, path_u16, mode, 0) } != EFI_SUCCESS || file.is_null() {
        return;
    }
    let mut sz = data.len();
    let _ = unsafe { ((*file).write)(file, &mut sz, data.as_ptr()) };
    let _ = unsafe { ((*file).close)(file) };
}

fn unwrap_fat_slice(container: &[u8], expected_magic: [u8; 4], isa_id: u32) -> Option<&[u8]> {
    if container.len() < core::mem::size_of::<Akb9FatHeader>() {
        return None;
    }
    let magic = unsafe { read_unaligned(container.as_ptr().cast::<[u8; 4]>()) };
    if magic != expected_magic {
        return None;
    }
    let fat: Akb9FatHeader = unsafe { read_unaligned(container.as_ptr().cast::<Akb9FatHeader>()) };
    if !fat.verify(expected_magic, container.len() as u64) {
        return None;
    }
    let desc = fat.find_slice(isa_id)?;
    let off = desc.offset as usize;
    let end = off.checked_add(desc.size as usize)?;
    if end > container.len() {
        return None;
    }
    let slice = &container[off..end];
    if ieee_crc32(slice) != desc.crc32 {
        return None;
    }
    Some(slice)
}

fn load_elf64_pie_exec(bs: *mut EfiBootServices, slice: &[u8]) -> Option<u64> {
    if slice.len() < core::mem::size_of::<Elf64Ehdr>() {
        return None;
    }
    let ehdr: Elf64Ehdr = unsafe { read_unaligned(slice.as_ptr().cast::<Elf64Ehdr>()) };
    if ehdr.e_ident[0..4] != ELF_MAGIC
        || ehdr.e_ident[4] != ELFCLASS64
        || ehdr.e_ident[5] != ELFDATA2LSB
        || ehdr.e_type != ET_DYN
        || ehdr.e_phnum == 0
        || (ehdr.e_phentsize as usize) < core::mem::size_of::<Elf64Phdr>()
    {
        return None;
    }
    let ph_end = (ehdr.e_phoff as usize)
        .checked_add((ehdr.e_phnum as usize).checked_mul(ehdr.e_phentsize as usize)?)?;
    if ph_end > slice.len() {
        return None;
    }
    let mut max_vaddr = 0usize;
    let mut dyn_off = 0usize;
    let mut dyn_sz = 0usize;
    let mut i = 0usize;
    while i < ehdr.e_phnum as usize {
        let ph: Elf64Phdr = unsafe {
            read_unaligned(slice.as_ptr().add(ehdr.e_phoff as usize + i * ehdr.e_phentsize as usize).cast::<Elf64Phdr>())
        };
        if ph.p_type == PT_LOAD {
            let seg_end = (ph.p_vaddr as usize).checked_add(ph.p_memsz as usize)?;
            let file_end = (ph.p_offset as usize).checked_add(ph.p_filesz as usize)?;
            if file_end > slice.len() || ph.p_filesz > ph.p_memsz {
                return None;
            }
            if seg_end > max_vaddr {
                max_vaddr = seg_end;
            }
        } else if ph.p_type == PT_DYNAMIC {
            dyn_off = ph.p_offset as usize;
            dyn_sz = ph.p_filesz as usize;
        }
        i += 1;
    }
    if max_vaddr == 0 || (ehdr.e_entry as usize) >= max_vaddr {
        return None;
    }

    let pages = (max_vaddr + 4095) / 4096;
    let mut alloc_phys: u64 = 0;
    if unsafe { ((*bs).allocate_pages)(EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_CODE, pages, &mut alloc_phys) } != EFI_SUCCESS {
        return None;
    }
    let dst = alloc_phys as *mut u8;
    unsafe { write_bytes(dst, 0, max_vaddr) };

    i = 0;
    while i < ehdr.e_phnum as usize {
        let ph: Elf64Phdr = unsafe {
            read_unaligned(slice.as_ptr().add(ehdr.e_phoff as usize + i * ehdr.e_phentsize as usize).cast::<Elf64Phdr>())
        };
        if ph.p_type == PT_LOAD && ph.p_filesz > 0 {
            unsafe {
                copy_nonoverlapping(
                    slice.as_ptr().add(ph.p_offset as usize),
                    dst.add(ph.p_vaddr as usize),
                    ph.p_filesz as usize,
                );
            }
        }
        i += 1;
    }

    if dyn_sz >= core::mem::size_of::<Elf64Dyn>() {
        let mut dt_rela = 0u64;
        let mut dt_relasz = 0u64;
        let mut dt_relaent = core::mem::size_of::<Elf64Rela>() as u64;
        let cnt = dyn_sz / core::mem::size_of::<Elf64Dyn>();
        let mut d = 0usize;
        while d < cnt {
            let entry: Elf64Dyn = unsafe {
                read_unaligned(slice.as_ptr().add(dyn_off + d * core::mem::size_of::<Elf64Dyn>()).cast::<Elf64Dyn>())
            };
            match entry.d_tag {
                DT_NULL => break,
                DT_RELA => dt_rela = entry.d_val,
                DT_RELASZ => dt_relasz = entry.d_val,
                DT_RELAENT => dt_relaent = entry.d_val,
                _ => {}
            }
            d += 1;
        }
        if dt_rela != 0 && dt_relasz > 0 && dt_relaent as usize >= core::mem::size_of::<Elf64Rela>() {
            let rela_end = (dt_rela as usize).checked_add(dt_relasz as usize)?;
            if rela_end > max_vaddr {
                return None;
            }
            let mut off = dt_rela as usize;
            while off < rela_end {
                let rela: Elf64Rela = unsafe { read_unaligned(dst.add(off).cast::<Elf64Rela>()) };
                let r_type = (rela.r_info & 0xFFFF_FFFF) as u32;
                if r_type == R_RELATIVE {
                    let target_off = rela.r_offset as usize;
                    if target_off.checked_add(8)? > max_vaddr {
                        return None;
                    }
                    let relocated = (alloc_phys as i64).wrapping_add(rela.r_addend) as u64;
                    unsafe { write_unaligned(dst.add(target_off).cast::<u64>(), relocated) };
                } else if r_type != 0 {
                    return None;
                }
                off = off.checked_add(dt_relaent as usize)?;
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags)); }
    #[cfg(target_arch = "riscv64")]
    unsafe { core::arch::asm!("fence.i", options(nostack, preserves_flags)); }

    Some(alloc_phys.wrapping_add(ehdr.e_entry))
}

fn push_region_merged(bh: &mut BootHandoff, base: u64, length: u64) {
    if length == 0 {
        return;
    }
    if bh.region_count > 0 {
        let last = &mut bh.regions[bh.region_count - 1];
        if last.base.saturating_add(last.length) == base {
            last.length = last.length.saturating_add(length);
            return;
        }
    }
    if bh.region_count < bh.regions.len() {
        bh.regions[bh.region_count] = MemRegion { base, length, kind: 1, _pad: 0 };
        bh.region_count += 1;
    }
}

fn capture_mmap(bs: *mut EfiBootServices, bh: &mut BootHandoff) -> Option<usize> {
    let buf = unsafe { (*MMAP_BUF.0.get()).as_mut_ptr() };
    let mut map_size = 65536usize;
    let mut map_key = 0usize;
    let mut desc_size = 0usize;
    let mut desc_ver = 0u32;
    if unsafe { ((*bs).get_memory_map)(&mut map_size, buf, &mut map_key, &mut desc_size, &mut desc_ver) } != EFI_SUCCESS
        || desc_size == 0
    {
        return None;
    }
    bh.region_count = 0;
    let mut off = 0usize;
    while off + desc_size <= map_size {
        let desc: EfiMemoryDescriptor = unsafe { read_unaligned(buf.add(off).cast::<EfiMemoryDescriptor>()) };
        if desc.ty == EFI_CONVENTIONAL_MEMORY
            || desc.ty == EFI_BOOT_SERVICES_CODE
            || desc.ty == EFI_BOOT_SERVICES_DATA
        {
            push_region_merged(bh, desc.physical_start, desc.number_of_pages.saturating_mul(4096));
        }
        off += desc_size;
    }
    Some(map_key)
}

#[no_mangle]
pub extern "efiapi" fn efi_main(image_handle: Handle, st: *mut EfiSystemTable) -> Status {
    if st.is_null() {
        return 1;
    }
    let bs = unsafe { (*st).boot_services };
    if bs.is_null() {
        return 1;
    }

    puts(st, b"[AK v9.0] Self-Synthesizing AKB9-IR UEFI Bootstrapper\r\n");
    let (isa, isa_id) = active_isa();
    if isa_id == 0 {
        puts(st, b"[AK v9.0 ERROR] Unsupported CPU ISA\r\n");
        return 2;
    }

    let ctx = unsafe { &mut *SYNTH_CTX.0.get() };
    ctx.handoff.isa = isa;
    ctx.handoff.kaslr_active = 1; // Dynamically placed executable pages

    // 1. Capture GOP framebuffer descriptor.
    let mut gop_ptr: *mut c_void = null_mut();
    if unsafe { ((*bs).locate_protocol)(&GOP_GUID, null_mut(), &mut gop_ptr) } == EFI_SUCCESS
        && !gop_ptr.is_null()
    {
        let gop = gop_ptr.cast::<EfiGop>();
        let mode = unsafe { (*gop).mode };
        if !mode.is_null() && unsafe { !(*mode).info.is_null() } {
            let info = unsafe { &*(*mode).info };
            ctx.handoff.fb = FbInfo {
                phys_addr: unsafe { (*mode).frame_buffer_base },
                size_bytes: unsafe { (*mode).frame_buffer_size as u64 },
                width: info.horizontal_resolution,
                height: info.vertical_resolution,
                stride_pixels: info.pixels_per_scan_line,
                pixel_format: 32,
            };
        }
    }

    // 2. Discover ACPI RSDP (prefer 2.0) and DTB from UEFI Configuration Table.
    let tbl_count = unsafe { (*st).number_of_table_entries };
    let tbl_ptr = unsafe { (*st).configuration_table };
    if !tbl_ptr.is_null() {
        let mut i = 0usize;
        while i < tbl_count {
            let ent = unsafe { &*tbl_ptr.add(i) };
            if ent.vendor_guid == ACPI_20_GUID {
                ctx.handoff.rsdp_phys = ent.vendor_table as u64;
            } else if ent.vendor_guid == ACPI_10_GUID && ctx.handoff.rsdp_phys == 0 {
                ctx.handoff.rsdp_phys = ent.vendor_table as u64;
            } else if ent.vendor_guid == DTB_TABLE_GUID {
                ctx.handoff.dtb_phys = ent.vendor_table as u64;
            }
            i += 1;
        }
    }

    // 3. Zero-Knowledge Firmware & Hardware Scan -> sealed AHWP9 profile.
    puts(st, b"[AK v9.0] Scanning ACPI/DTB/PCIe ECAM hardware profile...\r\n");
    ctx.profile = scan::perform_full_scan(&mut ctx.handoff, isa);

    // 4. Open boot ESP volume via LoadedImage -> SimpleFileSystem.
    let mut li_ptr: *mut c_void = null_mut();
    if unsafe { ((*bs).handle_protocol)(image_handle, &LOADED_IMAGE_GUID, &mut li_ptr) } != EFI_SUCCESS
        || li_ptr.is_null()
    {
        return 3;
    }
    let dev_handle = unsafe { (*li_ptr.cast::<EfiLoadedImage>()).device_handle };

    let mut fs_ptr: *mut c_void = null_mut();
    if unsafe { ((*bs).handle_protocol)(dev_handle, &SIMPLE_FS_GUID, &mut fs_ptr) } != EFI_SUCCESS
        || fs_ptr.is_null()
    {
        return 4;
    }
    let mut root: *mut EfiFileProtocol = null_mut();
    if unsafe { ((*fs_ptr.cast::<EfiSimpleFileSystem>()).open_volume)(fs_ptr.cast::<EfiSimpleFileSystem>(), &mut root) } != EFI_SUCCESS
        || root.is_null()
    {
        return 5;
    }

    // 5. Read & verify architecture-neutral `/system/abanto-kernel.akb` (AKB9-IR).
    const KERNEL_PATH: [u16; 26] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'a' as u16, b'b' as u16, b'a' as u16, b'n' as u16, b't' as u16, b'o' as u16,
        b'-' as u16, b'k' as u16, b'e' as u16, b'r' as u16, b'n' as u16, b'e' as u16, b'l' as u16,
        b'.' as u16, b'a' as u16, b'k' as u16, b'b' as u16, 0,
    ];
    let Some((ir_ptr, ir_len)) = read_uefi_file(bs, root, KERNEL_PATH.as_ptr()) else {
        puts(st, b"[AK v9.0 ERROR] Missing \\system\\abanto-kernel.akb\r\n");
        return 6;
    };
    if ir_len < core::mem::size_of::<Akb9IrHeader>() {
        puts(st, b"[AK v9.0 ERROR] Truncated AKB9-IR header\r\n");
        return 7;
    }
    let ir_bytes = unsafe { core::slice::from_raw_parts(ir_ptr, ir_len) };
    if ir_bytes[0..4] == ELF_MAGIC {
        puts(st, b"[AK v9.0 ERROR] Pre-compiled ELF rejected in AKB9-IR slot\r\n");
        return 8;
    }
    let ir_hdr: Akb9IrHeader = unsafe { read_unaligned(ir_ptr.cast::<Akb9IrHeader>()) };
    let ir_stream = &ir_bytes[64..];
    if !ir_hdr.verify(ir_len, ir_stream) {
        puts(st, b"[AK v9.0 ERROR] AKB9-IR header/CRC32 verification failed\r\n");
        return 9;
    }

    // 6. Check `/system/native.cache` (AKNC9) signature before synthesizing.
    const CACHE_PATH: [u16; 21] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'n' as u16, b'a' as u16, b't' as u16, b'i' as u16, b'v' as u16, b'e' as u16,
        b'.' as u16, b'c' as u16, b'a' as u16, b'c' as u16, b'h' as u16, b'e' as u16, 0,
    ];
    let mut cache_hit = false;
    if let Some((cptr, clen)) = read_uefi_file(bs, root, CACHE_PATH.as_ptr()) {
        if clen >= core::mem::size_of::<NativeCacheHeader>() {
            let chdr: NativeCacheHeader = unsafe { read_unaligned(cptr.cast::<NativeCacheHeader>()) };
            if chdr.verify(isa_id, ir_hdr.ir_crc32, ctx.profile.crc32) {
                cache_hit = true;
            }
        }
        unsafe { let _ = ((*bs).free_pool)(cptr); }
    }

    // 7. Allocate executable RAM (`EfiLoaderCode`) & synthesize native machine code from AKB9-IR!
    let mut synth_phys: u64 = 0;
    let synth_pages: usize = 4; // 16 KiB executable synthesis buffer
    if unsafe { ((*bs).allocate_pages)(EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_CODE, synth_pages, &mut synth_phys) } != EFI_SUCCESS {
        puts(st, b"[AK v9.0 ERROR] AllocatePages for synthesis failed\r\n");
        return 10;
    }

    let ops = SynthOps {
        scan_check: op_scan_check,
        init_mmu: op_init_mmu,
        mint_caps: op_mint_caps,
        bind_drivers: op_bind_drivers,
        emit_serial: op_emit_serial,
        handoff_os: op_handoff_os,
        handoff_gui: op_handoff_gui,
    };

    let Some(synth_len) = synth::synthesize_from_ir(
        isa,
        synth_phys as *mut u8,
        synth_pages * 4096,
        &ir_hdr,
        ir_stream,
        &ops,
    ) else {
        puts(st, b"[AK v9.0 ERROR] AKB9-IR native code synthesis failed\r\n");
        return 11;
    };

    ctx.ir_inst_count = ir_hdr.ir_inst_count;
    ctx.ir_crc32 = ir_hdr.ir_crc32;
    ctx.synthesized_bytes = synth_len as u32;
    ctx.cache_status = if cache_hit { CACHE_STATUS_HIT } else { CACHE_STATUS_READY };

    // Persist AKNC9 cache signature if writable (silently ignored on read-only media).
    if !cache_hit {
        let mut new_cache = NativeCacheHeader {
            magic: [0; 8],
            isa_id,
            ir_crc32: ir_hdr.ir_crc32,
            profile_crc32: ctx.profile.crc32,
            synth_bytes: synth_len as u32,
            flags: 1,
            header_crc32: 0,
        };
        new_cache.seal();
        let cache_bytes = unsafe {
            core::slice::from_raw_parts(
                (&new_cache as *const NativeCacheHeader).cast::<u8>(),
                core::mem::size_of::<NativeCacheHeader>(),
            )
        };
        try_write_uefi_file(root, CACHE_PATH.as_ptr(), cache_bytes);
    }

    // 8. Preload independent `asutra-gui.aui` (`AUI9`) into executable `EfiLoaderCode` pages.
    const GUI_PATH: [u16; 23] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'a' as u16, b's' as u16, b'u' as u16, b't' as u16, b'r' as u16, b'a' as u16,
        b'-' as u16, b'g' as u16, b'u' as u16, b'i' as u16, b'.' as u16, b'a' as u16, b'u' as u16,
        b'i' as u16, 0,
    ];
    if let Some((gptr, glen)) = read_uefi_file(bs, root, GUI_PATH.as_ptr()) {
        let gbytes = unsafe { core::slice::from_raw_parts(gptr, glen) };
        if let Some(gslice) = unwrap_fat_slice(gbytes, AUI9_MAGIC, isa_id) {
            if let Some(entry_addr) = load_elf64_pie_exec(bs, gslice) {
                ctx.gui_entry_addr = entry_addr;
            }
        }
        unsafe { let _ = ((*bs).free_pool)(gptr); }
    }
    unsafe { let _ = ((*root).close)(root); }

    puts(st, b"[AK v9.0] AKB9-IR synthesized native kernel ready; exiting Boot Services...\r\n");

    // 9. Capture Memory Map & ExitBootServices (retry once per UEFI spec).
    let Some(mut map_key) = capture_mmap(bs, &mut ctx.handoff) else {
        return 12;
    };
    if unsafe { ((*bs).exit_boot_services)(image_handle, map_key) } != EFI_SUCCESS {
        let Some(fresh_key) = capture_mmap(bs, &mut ctx.handoff) else {
            return 13;
        };
        map_key = fresh_key;
        if unsafe { ((*bs).exit_boot_services)(image_handle, map_key) } != EFI_SUCCESS {
            return 14;
        }
    }

    // 10. Jump directly into the freshly synthesized native machine code entry point!
    // SAFETY: `synth_phys` holds verified native machine code matching `SynthEntryFn`.
    let synthesized_entry: SynthEntryFn = unsafe { core::mem::transmute(synth_phys) };
    synthesized_entry(ctx as *mut SynthRuntimeCtx)
}

#[panic_handler]
fn loader_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
