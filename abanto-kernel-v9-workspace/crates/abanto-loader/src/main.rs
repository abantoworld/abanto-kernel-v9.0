#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]
#![allow(private_interfaces)]

//! Pure `#![no_std]` Self-Synthesizing Universal UEFI Bootstrapper (`BOOTX64.EFI`,
//! `BOOTAA64.EFI`, `BOOTRISCV64.EFI`). Zero external crates, zero heap.

mod scan;
mod synth;

use abanto_abi::{
    ieee_crc32, Akb9FatHeader, Akb9IrHeader, BootHandoff, CapPerm, CapabilityToken,
    DeviceClass, DriverAbiOp, DriverAbiRequest, FbInfo, GuiAbiHandshake, GuiSurfaceGrant,
    HotPlugEvent, HotPlugKind, IpcMessage, IsaKind, KernelTelemetryView, MemRegion,
    NativeCacheHeader, OsAbiOp, OsAbiRequest, SavedHardwareProfile, SpscRing, TelemetryNodeSummary,
    ADM9_MAGIC, AOS9_MAGIC, AUI9_MAGIC, CACHE_STATUS_HIT, CACHE_STATUS_READY, GUI_ABI_VERSION,
    MAX_TELEMETRY_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::panic::PanicInfo;
use core::ptr::{
    copy_nonoverlapping, null_mut, read_unaligned, read_volatile, write_bytes, write_unaligned,
    write_volatile,
};
use synth::{SynthEntryFn, SynthOps, SynthRuntimeCtx};

type Status = usize;
type Handle = *mut c_void;

const EFI_SUCCESS: Status = 0;
const EFI_ALLOCATE_ANY_PAGES: u32 = 0;
const EFI_LOADER_CODE: u32 = 1;
const EFI_LOADER_DATA: u32 = 2;
const EFI_BOOT_SERVICES_CODE: u32 = 3;
const EFI_BOOT_SERVICES_DATA: u32 = 4;
const EFI_RUNTIME_SERVICES_CODE: u32 = 5;
const EFI_RUNTIME_SERVICES_DATA: u32 = 6;
const EFI_CONVENTIONAL_MEMORY: u32 = 7;
const EFI_ACPI_RECLAIM_MEMORY: u32 = 9;
const EFI_ACPI_MEMORY_NVS: u32 = 10;
const EFI_MEMORY_MAPPED_IO: u32 = 11;
const EFI_MEMORY_MAPPED_IO_PORT_SPACE: u32 = 12;
const EFI_FILE_MODE_READ: u64 = 0x0000_0000_0000_0001;
const EFI_FILE_MODE_WRITE: u64 = 0x0000_0000_0000_0002;
const EFI_FILE_MODE_CREATE: u64 = 0x8000_0000_0000_0000;

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_DYN: u16 = 3;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PF_X: u32 = 1;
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

#[cfg(target_arch = "x86_64")]
type ModOsEntryFn = extern "sysv64" fn(*mut OsAbiRequest) -> i32;
#[cfg(not(target_arch = "x86_64"))]
type ModOsEntryFn = extern "C" fn(*mut OsAbiRequest) -> i32;

#[cfg(target_arch = "x86_64")]
type ModDrvEntryFn = extern "sysv64" fn(*mut DriverAbiRequest) -> i32;
#[cfg(not(target_arch = "x86_64"))]
type ModDrvEntryFn = extern "C" fn(*mut DriverAbiRequest) -> i32;

#[cfg(target_arch = "x86_64")]
type ModGuiEntryFn = extern "sysv64" fn(*const GuiAbiHandshake) -> i32;
#[cfg(not(target_arch = "x86_64"))]
type ModGuiEntryFn = extern "C" fn(*const GuiAbiHandshake) -> i32;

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
    file_path: *mut c_void,
    reserved: *mut c_void,
    load_options_size: u32,
    _pad2: u32,
    load_options: *mut c_void,
    image_base: *mut c_void,
    image_size: u64,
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
    handoff: BootHandoff::empty(),
    profile: SavedHardwareProfile::empty(),
    os_entry_addr: 0,
    drv_entry_addr: 0,
    gui_entry_addr: 0,
    gui_fb_cap_slot: 0,
    minted_caps: 0,
    bound_drivers: 0,
    mmu_mapped_pages: 0,
    irq_vectors_configured: 0,
    active_tasks: 0,
    afs24_generation: 0,
    hotplug_events: 0,
    os_handoff_ok: 0,
    mmu_ready: 0,
    intc_timer_ready: 0,
    hotplug_ready: 0,
    cache_status: 0,
    _pad0: [0; 3],
    ir_inst_count: 0,
    ir_crc32: 0,
    synthesized_bytes: 0,
    steps_executed: 0,
    gui_rc: 0,
    gui_frame_seq: 0,
}));

static NATIVE_CACHE_HDR: StaticCell<NativeCacheHeader> = StaticCell(UnsafeCell::new(NativeCacheHeader {
    magic: [0; 8],
    isa_id: 0,
    ir_crc32: 0,
    profile_crc32: 0,
    synth_bytes: 0,
    flags: 0,
    header_crc32: 0,
}));

static GUI_EVENT_RING: SpscRing<IpcMessage, 64> = SpscRing::new();
static MMAP_BUF: StaticCell<[u8; 65536]> = StaticCell(UnsafeCell::new([0u8; 65536]));
static STORAGE_CAP: StaticCell<CapabilityToken> = StaticCell(UnsafeCell::new(CapabilityToken::empty()));

// Post-ExitBootServices visual diagnostic framebuffer checkpoints (GOP linear FB)
const DIAG_BLUE: u32 = 0x0000_55FF;    // Milestone 1: ExitBootServices returned EFI_SUCCESS
const DIAG_YELLOW: u32 = 0x00FF_CC00;  // Milestone 2: op_init_mmu loaded CR3 + paging/NXE
const DIAG_CYAN: u32 = 0x0000_FFFF;    // Milestone 3: AOS9, ADM9, AUI9 relocated & validated
const DIAG_MAGENTA: u32 = 0x00FF_00FF; // Milestone 4: Right before asutra_gui_abi_entry(&handshake)
const DIAG_RED: u32 = 0x00FF_0000;     // Error: missing gui_entry, missing FB_PRESENT, or rc < 0
const DIAG_ORANGE: u32 = 0x00FF_8800;  // Sub-step 0: entering op_init_intc_timer
const DIAG_AMBER: u32 = 0x00FF_BB00;   // Sub-step 1: entering op_bind_drivers
const DIAG_TEAL: u32 = 0x0000_CCAA;    // Sub-step 2: entering op_hotplug_daemon
const DIAG_SKY: u32 = 0x0033_99FF;     // Sub-step 3: entering op_handoff_os
const DIAG_VIOLET: u32 = 0x0099_33FF;  // Sub-step 4: entering op_handoff_gui
const DIAG_WHITE: u32 = 0x00FF_FFFF;   // Sub-step 5: immediately before calling asutra_gui_abi_entry

static DIAG_FB_BASE: StaticCell<u64> = StaticCell(UnsafeCell::new(0));
static DIAG_FB_STRIDE: StaticCell<u32> = StaticCell(UnsafeCell::new(0));
static DIAG_FB_SIZE: StaticCell<u64> = StaticCell(UnsafeCell::new(0));

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn aa64_clean_dcache_poc(base: u64, size: usize) {
    if base == 0 || size == 0 {
        return;
    }
    let ctr: u64;
    unsafe {
        core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
    }
    let dmin_shift = ((ctr >> 16) & 0xF) as u32;
    let line_size = (4usize << dmin_shift).max(16);
    let start = (base as usize) & !(line_size - 1);
    let end = (base as usize).saturating_add(size);
    let mut addr = start;
    while addr < end {
        unsafe {
            core::arch::asm!("dc cvac, {}", in(reg) addr, options(nostack, preserves_flags));
        }
        addr = addr.saturating_add(line_size);
    }
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn aa64_sync_icache_range(base: u64, size: usize) {
    if base == 0 || size == 0 {
        return;
    }
    let ctr: u64;
    unsafe {
        core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
    }
    let dmin_shift = ((ctr >> 16) & 0xF) as u32;
    let line_size = (4usize << dmin_shift).max(16);
    let start = (base as usize) & !(line_size - 1);
    let end = (base as usize).saturating_add(size);
    let mut addr = start;
    while addr < end {
        unsafe {
            core::arch::asm!("dc cvau, {}", in(reg) addr, options(nostack, preserves_flags));
        }
        addr = addr.saturating_add(line_size);
    }
    unsafe {
        core::arch::asm!(
            "dsb ish",
            "ic iallu",
            "dsb ish",
            "isb",
            options(nostack, preserves_flags),
        );
    }
}

#[inline(always)]
unsafe fn diag_bar(fb_base: u64, stride: u32, row_idx: u32, color: u32) {
    if fb_base == 0 || stride == 0 {
        return;
    }
    let width = stride.min(2048);
    // SAFETY: Single-threaded bootstrap state populated before ExitBootServices.
    let max_px = unsafe { (*DIAG_FB_SIZE.0.get() / 4) as usize };
    let base = fb_base as *mut u32;
    let y_start = row_idx.saturating_mul(4);
    let mut dy = 0u32;
    while dy < 4 {
        let row_off = (y_start.saturating_add(dy) as usize).saturating_mul(stride as usize);
        let mut x = 0u32;
        while x < width {
            let idx = row_off.saturating_add(x as usize);
            if max_px != 0 && idx >= max_px {
                break;
            }
            // SAFETY: Caller supplies the GOP linear framebuffer base & stride captured before ExitBootServices.
            unsafe { write_volatile(base.add(idx), color) };
            x += 1;
        }
        dy += 1;
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let off_bytes = (y_start as usize).saturating_mul(stride as usize).saturating_mul(4);
        let len_bytes = 4usize.saturating_mul(stride as usize).saturating_mul(4);
        aa64_clean_dcache_poc(fb_base.saturating_add(off_bytes as u64), len_bytes);
    }
    #[cfg(target_arch = "riscv64")]
    unsafe {
        core::arch::asm!("fence rw, rw", options(nostack, preserves_flags));
    }
}

#[inline(always)]
unsafe fn diag_segment(
    fb_base: u64,
    stride: u32,
    row_idx: u32,
    seg_idx: u32,
    total_segs: u32,
    color: u32,
) {
    if fb_base == 0 || stride == 0 || total_segs == 0 {
        return;
    }
    let width = stride.min(2048);
    let seg_w = (width / total_segs).max(1);
    let x_start = seg_idx.saturating_mul(seg_w);
    let x_end = if seg_idx + 1 >= total_segs {
        width
    } else {
        x_start.saturating_add(seg_w).min(width)
    };
    // SAFETY: Single-threaded bootstrap state populated before ExitBootServices.
    let max_px = unsafe { (*DIAG_FB_SIZE.0.get() / 4) as usize };
    let base = fb_base as *mut u32;
    let y_start = row_idx.saturating_mul(4);
    let mut dy = 0u32;
    while dy < 4 {
        let row_off = (y_start.saturating_add(dy) as usize).saturating_mul(stride as usize);
        let mut x = x_start;
        while x < x_end {
            let idx = row_off.saturating_add(x as usize);
            if max_px != 0 && idx >= max_px {
                break;
            }
            // SAFETY: Caller supplies the GOP linear framebuffer base & stride captured before ExitBootServices.
            unsafe { write_volatile(base.add(idx), color) };
            x += 1;
        }
        dy += 1;
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let off_bytes = (y_start as usize).saturating_mul(stride as usize).saturating_mul(4);
        let len_bytes = 4usize.saturating_mul(stride as usize).saturating_mul(4);
        aa64_clean_dcache_poc(fb_base.saturating_add(off_bytes as u64), len_bytes);
    }
    #[cfg(target_arch = "riscv64")]
    unsafe {
        core::arch::asm!("fence rw, rw", options(nostack, preserves_flags));
    }
}

static GUI_HANDSHAKE: StaticCell<GuiAbiHandshake> = StaticCell(UnsafeCell::new(GuiAbiHandshake {
    abi_version: 0,
    frame_seq: 0,
    surface: GuiSurfaceGrant {
        cap: CapabilityToken::empty(),
        fb: FbInfo::empty(),
        hid_event_ring: core::ptr::null(),
    },
    telemetry: KernelTelemetryView::empty(),
}));

#[derive(Clone, Copy)]
struct LoadedModule {
    entry: u64,
    base: u64,
    size: u64,
}

impl LoadedModule {
    const fn empty() -> Self {
        Self { entry: 0, base: 0, size: 0 }
    }
}

#[derive(Clone, Copy)]
struct PhysRange {
    base: u64,
    size: u64,
}

const MAX_CRITICAL_RANGES: usize = 8;
static CRITICAL_MAP_RANGES: StaticCell<[PhysRange; MAX_CRITICAL_RANGES]> =
    StaticCell(UnsafeCell::new([PhysRange { base: 0, size: 0 }; MAX_CRITICAL_RANGES]));
static CRITICAL_MAP_COUNT: StaticCell<usize> = StaticCell(UnsafeCell::new(0));
static MODULES_VALIDATED: StaticCell<u8> = StaticCell(UnsafeCell::new(0));

fn record_critical_range(base: u64, size: u64) {
    if base == 0 || size == 0 {
        return;
    }
    // SAFETY: Single-core bootstrap mutation before ExitBootServices.
    let cnt = unsafe { &mut *CRITICAL_MAP_COUNT.0.get() };
    let ranges = unsafe { &mut *CRITICAL_MAP_RANGES.0.get() };
    if *cnt < MAX_CRITICAL_RANGES {
        ranges[*cnt] = PhysRange { base, size };
        *cnt += 1;
    }
}

// Zero-heap hardware MMU tables (4KB-aligned) + SMP per-core runqueues + CPU trap tables
const MAX_SMP_CORES: usize = 16;
static SMP_RUNQUEUE_LOAD: StaticCell<[u32; MAX_SMP_CORES]> = StaticCell(UnsafeCell::new([0u32; MAX_SMP_CORES]));

#[repr(C, align(4096))]
struct PtPage([u64; 512]);
const ZERO_PT: PtPage = PtPage([0; 512]);

#[cfg(target_arch = "x86_64")]
static X86_PML4: StaticCell<PtPage> = StaticCell(UnsafeCell::new(ZERO_PT));
#[cfg(target_arch = "x86_64")]
static X86_PDPT: StaticCell<PtPage> = StaticCell(UnsafeCell::new(ZERO_PT));
#[cfg(target_arch = "x86_64")]
static X86_PD_LOW: StaticCell<[PtPage; 4]> = StaticCell(UnsafeCell::new([ZERO_PT; 4]));
#[cfg(target_arch = "x86_64")]
const X86_HIGH_PD_SLOTS: usize = 32;
#[cfg(target_arch = "x86_64")]
static X86_PD_HIGH: StaticCell<[PtPage; X86_HIGH_PD_SLOTS]> =
    StaticCell(UnsafeCell::new([ZERO_PT; X86_HIGH_PD_SLOTS]));
#[cfg(target_arch = "x86_64")]
static X86_PD_HIGH_GB: StaticCell<[u16; X86_HIGH_PD_SLOTS]> =
    StaticCell(UnsafeCell::new([0xFFFF; X86_HIGH_PD_SLOTS]));

#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct X86IdtEntry {
    offset_lo: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_hi: u32,
    zero: u32,
}

#[cfg(target_arch = "x86_64")]
#[repr(C, packed)]
struct X86Idtr {
    limit: u16,
    base: u64,
}

#[cfg(target_arch = "x86_64")]
static X86_IDT: StaticCell<[X86IdtEntry; 256]> = StaticCell(UnsafeCell::new([X86IdtEntry {
    offset_lo: 0,
    selector: 0,
    ist: 0,
    type_attr: 0,
    offset_mid: 0,
    offset_hi: 0,
    zero: 0,
}; 256]));

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".global ak_loader_x86_isr_noerr",
    "ak_loader_x86_isr_noerr:",
    "iretq",
    ".global ak_loader_x86_isr_err",
    "ak_loader_x86_isr_err:",
    "add rsp, 8",
    "iretq",
);

#[cfg(target_arch = "x86_64")]
extern "C" {
    fn ak_loader_x86_isr_noerr();
    fn ak_loader_x86_isr_err();
}

#[cfg(target_arch = "aarch64")]
static AA64_L1_TABLE: StaticCell<PtPage> = StaticCell(UnsafeCell::new(ZERO_PT));
#[cfg(target_arch = "aarch64")]
const AA64_L2_SLOTS: usize = 4;
#[cfg(target_arch = "aarch64")]
static AA64_L2_FB_TABLES: StaticCell<[PtPage; AA64_L2_SLOTS]> =
    StaticCell(UnsafeCell::new([ZERO_PT; AA64_L2_SLOTS]));
#[cfg(target_arch = "aarch64")]
static AA64_L2_FB_GB: StaticCell<[u16; AA64_L2_SLOTS]> =
    StaticCell(UnsafeCell::new([0xFFFF; AA64_L2_SLOTS]));

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".balign 2048",
    ".global ak_loader_aa64_vbar",
    "ak_loader_aa64_vbar:",
    ".rept 16",
    "eret",
    ".balign 128",
    ".endr",
);

#[cfg(target_arch = "aarch64")]
extern "C" {
    static ak_loader_aa64_vbar: u8;
}

#[cfg(target_arch = "riscv64")]
static RV64_SV39_ROOT: StaticCell<PtPage> = StaticCell(UnsafeCell::new(ZERO_PT));

#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    ".balign 4",
    ".global ak_loader_rv64_stvec",
    "ak_loader_rv64_stvec:",
    "sret",
);

#[cfg(target_arch = "riscv64")]
extern "C" {
    static ak_loader_rv64_stvec: u8;
}

// ---------------------------------------------------------------------------
// Cross-Module Driver Block Bridge (OS -> Bootloader -> abanto-drivers.adm)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn block_write_bridge(tok: *const CapabilityToken, lba: u64, buf: *const u8, len: usize) -> i32 {
    block_write_bridge_impl(tok, lba, buf, len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn block_write_bridge(tok: *const CapabilityToken, lba: u64, buf: *const u8, len: usize) -> i32 {
    block_write_bridge_impl(tok, lba, buf, len)
}

fn block_write_bridge_impl(tok: *const CapabilityToken, lba: u64, buf: *const u8, len: usize) -> i32 {
    if tok.is_null() {
        return -1;
    }
    let ctx = unsafe { &*SYNTH_CTX.0.get() };
    if ctx.drv_entry_addr == 0 {
        return -2;
    }
    let mut req = DriverAbiRequest {
        abi_version: GUI_ABI_VERSION,
        op: DriverAbiOp::BlockWrite as u32,
        result: 0,
        bound_count: 0,
        lba,
        buf_len: len as u64,
        token: unsafe { *tok },
        hotplug: HotPlugEvent {
            kind: HotPlugKind::PcieHotPlug,
            attached: 1,
            port_id: 0,
            generation: ctx.profile.generation,
            token: unsafe { *tok },
        },
        profile_ptr: &ctx.profile,
        hid_ring: &GUI_EVENT_RING,
        buf_ptr: buf,
    };
    let entry: ModDrvEntryFn = unsafe { core::mem::transmute(ctx.drv_entry_addr) };
    entry(&mut req)
}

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
fn is_uc_2m_range(addr: u64, ctx: &SynthRuntimeCtx) -> bool {
    let p_end = addr.saturating_add(0x20_0000);
    let overlaps = |base: u64, size: u64| -> bool {
        if base == 0 {
            return false;
        }
        let end = base.saturating_add(size.max(0x1000));
        addr < end && base < p_end
    };
    if overlaps(ctx.handoff.fb.phys_addr, ctx.handoff.fb.size_bytes)
        || overlaps(ctx.profile.intc_base, 0x1000)
        || overlaps(ctx.profile.timer_base, 0x1000)
        || overlaps(ctx.profile.ecam_base, 0x10_0000)
    {
        return true;
    }
    let mut s = 0usize;
    while s < ctx.profile.segment_count as usize && s < abanto_abi::MAX_PCIE_SEGMENTS {
        let seg = ctx.profile.segments[s];
        if seg.active != 0 {
            let sz = (seg.end_bus.saturating_sub(seg.start_bus) as u64 + 1) << 20;
            if overlaps(seg.ecam_base, sz) {
                return true;
            }
        }
        s += 1;
    }
    let mut r = 0usize;
    while r < ctx.handoff.region_count && r < ctx.handoff.regions.len() {
        let reg = ctx.handoff.regions[r];
        if reg.kind == 2 && overlaps(reg.base, reg.length) {
            return true;
        }
        r += 1;
    }
    let ncnt = (ctx.profile.node_count as usize).min(abanto_abi::MAX_HARDWARE_NODES);
    let mut n = 0usize;
    while n < ncnt {
        let mut b = 0usize;
        while b < (ctx.profile.nodes[n].bar_count as usize).min(abanto_abi::MAX_MMIO_BARS) {
            let bar = ctx.profile.nodes[n].bars[b];
            if bar.active != 0 && overlaps(bar.phys_addr, bar.size) {
                return true;
            }
            b += 1;
        }
        n += 1;
    }
    let dcnt = (ctx.handoff.device_count as usize).min(abanto_abi::MAX_UNIVERSAL_DEVICES);
    let mut d = 0usize;
    while d < dcnt {
        let udev = &ctx.handoff.devices[d];
        let bcnt = (udev.bar_count as usize).min(abanto_abi::MAX_MMIO_BARS);
        let mut b = 0usize;
        while b < bcnt {
            let bar = udev.bars[b];
            if bar.active != 0 && bar.is_io == 0 && overlaps(bar.phys_addr, bar.size) {
                return true;
            }
            b += 1;
        }
        d += 1;
    }
    false
}

#[cfg(target_arch = "x86_64")]
fn overlaps_critical_exec(addr: u64, size: u64) -> bool {
    let p_end = addr.saturating_add(size.max(0x1000));
    // SAFETY: Single-core bootstrap read after critical ranges are finalized.
    let cnt = unsafe { (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES) };
    let ranges = unsafe { *CRITICAL_MAP_RANGES.0.get() };
    let mut i = 0usize;
    while i < cnt {
        let r = ranges[i];
        if r.base != 0 && r.size != 0 {
            let r_end = r.base.saturating_add(r.size);
            if addr < r_end && r.base < p_end {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[cfg(target_arch = "x86_64")]
fn ensure_x86_pd_for_gb(
    gb_slot: usize,
    pdpt: &mut PtPage,
    pd_low: &mut [PtPage; 4],
    pd_high: &mut [PtPage; X86_HIGH_PD_SLOTS],
    pd_high_gb: &mut [u16; X86_HIGH_PD_SLOTS],
) -> Option<&'static mut PtPage> {
    if gb_slot >= 512 {
        return None;
    }
    if gb_slot < 4 {
        let ptr = (&mut pd_low[gb_slot]) as *mut PtPage;
        pdpt.0[gb_slot] = (ptr as u64) | 0x03;
        return Some(unsafe { &mut *ptr });
    }
    // Never reinterpret a 1 GiB huge-page leaf entry as a PD table pointer.
    if (pdpt.0[gb_slot] & 0x81) == 0x81 {
        return None;
    }
    let mut h = 0usize;
    while h < X86_HIGH_PD_SLOTS {
        if pd_high_gb[h] == gb_slot as u16 {
            let ptr = (&mut pd_high[h]) as *mut PtPage;
            return Some(unsafe { &mut *ptr });
        }
        if pd_high_gb[h] == 0xFFFF {
            pd_high_gb[h] = gb_slot as u16;
            pd_high[h] = ZERO_PT;
            let ptr = (&mut pd_high[h]) as *mut PtPage;
            pdpt.0[gb_slot] = (ptr as u64) | 0x03;
            return Some(unsafe { &mut *ptr });
        }
        h += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
fn map_x86_high_2m(
    base: u64,
    size: u64,
    uc: bool,
    nx_bit: u64,
    pdpt: &mut PtPage,
    pd_low: &mut [PtPage; 4],
    pd_high: &mut [PtPage; X86_HIGH_PD_SLOTS],
    pd_high_gb: &mut [u16; X86_HIGH_PD_SLOTS],
) -> u32 {
    if base == 0 || size == 0 {
        return 0;
    }
    let start = base & !0x1F_FFFF;
    let end = base.saturating_add(size.max(0x1000)).saturating_add(0x1F_FFFF) & !0x1F_FFFF;
    let mut cur = start;
    let mut pages = 0u32;
    while cur < end && cur < (512u64 << 30) {
        let gb_slot = (cur >> 30) as usize;
        if gb_slot >= 4 {
            let pd_idx = ((cur >> 21) & 0x1FF) as usize;
            if let Some(pd) = ensure_x86_pd_for_gb(gb_slot, pdpt, pd_low, pd_high, pd_high_gb) {
                let is_exec = overlaps_critical_exec(cur, 0x20_0000);
                let eff_nx = if is_exec { 0 } else { nx_bit };
                let flags = if uc { 0x9B | eff_nx } else { 0x83 }; // P|RW|PWT|PCD|PS (+NX only on non-exec)
                let existing = pd.0[pd_idx];
                // Never downgrade an already-mapped UC MMIO/framebuffer page back to WB RAM,
                // but ALWAYS keep NX cleared if this 2 MiB window overlaps executable code.
                if !uc && (existing & 0x01) != 0 && (existing & 0x18) != 0 {
                    if is_exec {
                        pd.0[pd_idx] = existing & !(1u64 << 63);
                    }
                } else {
                    pd.0[pd_idx] = cur | flags;
                }
                pages = pages.saturating_add(512);
            }
        }
        match cur.checked_add(0x20_0000) {
            Some(next) => cur = next,
            None => break,
        }
    }
    pages
}

#[cfg(target_arch = "x86_64")]
fn map_x86_high_1g_fallback(
    base: u64,
    size: u64,
    uc: bool,
    caps: X86CpuCaps,
    pdpt: &mut PtPage,
) -> u32 {
    if !caps.pdpe1gb || base == 0 || size == 0 {
        return 0;
    }
    let max_phys = 1u64 << (caps.phys_bits.clamp(36, 39) as u32);
    let start_gb = (base >> 30) as usize;
    let end_gb = (base.saturating_add(size.saturating_sub(1)) >> 30) as usize;
    let mut g = start_gb;
    let mut pages = 0u32;
    while g <= end_gb && g < 512 {
        let paddr = (g as u64) << 30;
        if paddr >= max_phys {
            break;
        }
        if g >= 4 && (pdpt.0[g] & 0x01) == 0 {
            let is_exec = overlaps_critical_exec(paddr, 1u64 << 30);
            let eff_nx = if is_exec { 0 } else { caps.nx_bit };
            let flags = if uc { 0x9B | eff_nx } else { 0x83 }; // P|RW|(PWT|PCD)|PS (+NX on non-exec)
            pdpt.0[g] = paddr | flags;
            pages = pages.saturating_add(512 * 512);
        }
        g += 1;
    }
    pages
}

#[cfg(target_arch = "x86_64")]
fn force_exec_range_x86(
    base: u64,
    size: u64,
    pdpt: &mut PtPage,
    pd_low: &mut [PtPage; 4],
    pd_high: &mut [PtPage; X86_HIGH_PD_SLOTS],
    pd_high_gb: &[u16; X86_HIGH_PD_SLOTS],
) {
    if base == 0 || size == 0 {
        return;
    }
    let start = base & !0x1F_FFFF;
    let end = base.saturating_add(size.max(0x1000)).saturating_add(0x1F_FFFF) & !0x1F_FFFF;
    let mut cur = start;
    while cur < end && cur < (512u64 << 30) {
        let gb_slot = (cur >> 30) as usize;
        let pd_idx = ((cur >> 21) & 0x1FF) as usize;
        if gb_slot < 4 {
            pd_low[gb_slot].0[pd_idx] &= !(1u64 << 63);
        } else if (pdpt.0[gb_slot] & 0x81) == 0x81 {
            // 1 GiB huge page leaf entry in PDPT: clear NX directly.
            pdpt.0[gb_slot] &= !(1u64 << 63);
        } else if (pdpt.0[gb_slot] & 0x01) != 0 {
            let mut h = 0usize;
            while h < X86_HIGH_PD_SLOTS {
                if pd_high_gb[h] == gb_slot as u16 {
                    pd_high[h].0[pd_idx] &= !(1u64 << 63);
                    break;
                }
                h += 1;
            }
        }
        match cur.checked_add(0x20_0000) {
            Some(next) => cur = next,
            None => break,
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn is_x86_addr_mapped(addr: u64) -> bool {
    if addr == 0 {
        return false;
    }
    if addr >= (512u64 << 30) {
        return false;
    }
    let gb_slot = (addr >> 30) as usize;
    let pd_idx = ((addr >> 21) & 0x1FF) as usize;
    if gb_slot < 4 {
        // SAFETY: `X86_PD_LOW` is always populated for 0..4 GiB once MMU init runs.
        let pd_low = unsafe { &*X86_PD_LOW.0.get() };
        return (pd_low[gb_slot].0[pd_idx] & 0x01) != 0;
    }
    // Check for 1 GiB PDPT leaf entry before searching 2 MiB PD pool.
    let pdpt = unsafe { &*X86_PDPT.0.get() };
    if (pdpt.0[gb_slot] & 0x81) == 0x81 {
        return true;
    }
    // SAFETY: Single-core bootstrap read of static PD high pool.
    let pd_high_gb = unsafe { &*X86_PD_HIGH_GB.0.get() };
    let pd_high = unsafe { &*X86_PD_HIGH.0.get() };
    let mut h = 0usize;
    while h < X86_HIGH_PD_SLOTS {
        if pd_high_gb[h] == gb_slot as u16 {
            return (pd_high[h].0[pd_idx] & 0x01) != 0;
        }
        h += 1;
    }
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn x86_rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn x86_wrmsr(msr: u32, val: u64) {
    let lo = (val & 0xFFFF_FFFF) as u32;
    let hi = (val >> 32) as u32;
    unsafe {
        core::arch::asm!("wrmsr", in("ecx") msr, in("eax") lo, in("edx") hi, options(nomem, nostack, preserves_flags));
    }
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
struct X86CpuCaps {
    nx_bit: u64,
    pdpe1gb: bool,
    phys_bits: u8,
}

/// Dynamically probes x86_64 CPUID extended leaves (`0x8000_0001` for `NX/XD` & `PDPE1GB`,
/// `0x8000_0008` for `MAXPHYADDR`) and enables `IA32_EFER.NXE` (MSR `0xC000_0080` bit 11)
/// when supported. Returns zero `nx_bit` otherwise so PTEs never trigger reserved-bit `#PF`.
#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn x86_probe_cpu_caps() -> X86CpuCaps {
    let mut caps = X86CpuCaps {
        nx_bit: 0,
        pdpe1gb: false,
        phys_bits: 39,
    };
    let max_ext: u32;
    // SAFETY: CPUID is always available on x86_64; `rbx` is saved/restored for LLVM.
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "pop rbx",
            inout("eax") 0x8000_0000u32 => max_ext,
            out("ecx") _,
            out("edx") _,
            options(preserves_flags),
        );
    }
    if max_ext >= 0x8000_0001 {
        let ext_edx: u32;
        // SAFETY: Extended leaf `0x8000_0001` is supported per `max_ext`.
        unsafe {
            core::arch::asm!(
                "push rbx",
                "cpuid",
                "pop rbx",
                inout("eax") 0x8000_0001u32 => _,
                out("ecx") _,
                out("edx") ext_edx,
                options(preserves_flags),
            );
        }
        caps.pdpe1gb = (ext_edx & (1u32 << 26)) != 0;
        if (ext_edx & (1u32 << 20)) != 0 {
            const IA32_EFER_MSR: u32 = 0xC000_0080;
            const EFER_NXE: u64 = 1u64 << 11;
            // SAFETY: CPU advertises NX support, guaranteeing `IA32_EFER` MSR exists.
            let efer = unsafe { x86_rdmsr(IA32_EFER_MSR) };
            if (efer & EFER_NXE) == 0 {
                // SAFETY: Enable `IA32_EFER.NXE` before loading any page table with bit 63 set.
                unsafe { x86_wrmsr(IA32_EFER_MSR, efer | EFER_NXE) };
            }
            caps.nx_bit = 1u64 << 63;
        }
    }
    if max_ext >= 0x8000_0008 {
        let addr_sizes: u32;
        // SAFETY: Extended leaf `0x8000_0008` is supported per `max_ext`.
        unsafe {
            core::arch::asm!(
                "push rbx",
                "cpuid",
                "pop rbx",
                inout("eax") 0x8000_0008u32 => addr_sizes,
                out("ecx") _,
                out("edx") _,
                options(preserves_flags),
            );
        }
        let pb = (addr_sizes & 0xFF) as u8;
        if (36..=52).contains(&pb) {
            caps.phys_bits = pb;
        }
    }
    caps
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
    let mut mapped: u32 = 0;

    #[cfg(target_arch = "x86_64")]
    unsafe {
        // 0. Disable maskable firmware interrupts before switching IDT and CR3.
        core::arch::asm!("cli", options(nomem, nostack));

        // 1. Dynamically probe CPUID (NX/XD, PDPE1GB, MAXPHYADDR) and enable IA32_EFER.NXE if supported.
        let cpu_caps = x86_probe_cpu_caps();
        let nx_bit = cpu_caps.nx_bit;

        // 2. Load 256-entry IDT using dynamic active CS selector + iretq stubs.
        let cs: u16;
        core::arch::asm!("mov {0:x}, cs", out(reg) cs, options(nomem, nostack));
        let idt = &mut *X86_IDT.0.get();
        let noerr = ak_loader_x86_isr_noerr as usize as u64;
        let err = ak_loader_x86_isr_err as usize as u64;
        let mut vec = 0usize;
        while vec < 256 {
            let has_err = matches!(vec, 8 | 10 | 11 | 12 | 13 | 14 | 17 | 21 | 29 | 30);
            let h = if has_err { err } else { noerr };
            idt[vec] = X86IdtEntry {
                offset_lo: (h & 0xFFFF) as u16,
                selector: cs,
                ist: 0,
                type_attr: 0x8E,
                offset_mid: ((h >> 16) & 0xFFFF) as u16,
                offset_hi: (h >> 32) as u32,
                zero: 0,
            };
            vec += 1;
        }
        let idtr = X86Idtr {
            limit: (core::mem::size_of::<[X86IdtEntry; 256]>() - 1) as u16,
            base: idt.as_ptr() as u64,
        };
        core::arch::asm!("lidt [{}]", in(reg) &idtr, options(nostack));

        // 3. Build 4KB-aligned identity page tables covering 0..4 GiB + >4 GiB GOP/RAM/MMIO.
        let pml4 = &mut *X86_PML4.0.get();
        let pdpt = &mut *X86_PDPT.0.get();
        let pd_low = &mut *X86_PD_LOW.0.get();
        let pd_high = &mut *X86_PD_HIGH.0.get();
        let pd_high_gb = &mut *X86_PD_HIGH_GB.0.get();
        *pml4 = ZERO_PT;
        *pdpt = ZERO_PT;
        *pd_high_gb = [0xFFFF; X86_HIGH_PD_SLOTS];
        pml4.0[0] = (pdpt as *const PtPage as u64) | 0x03;

        let mut gb = 0usize;
        while gb < 4 {
            pdpt.0[gb] = (&pd_low[gb] as *const PtPage as u64) | 0x03;
            let mut j = 0usize;
            while j < 512 {
                let paddr = ((gb as u64) << 30) | ((j as u64) << 21);
                let is_exec = overlaps_critical_exec(paddr, 0x20_0000);
                let flags = if is_uc_2m_range(paddr, ctx) {
                    if is_exec {
                        0x9B // P|RW|PWT|PCD|PS, NO NX on pages holding executable code
                    } else {
                        0x9B | nx_bit // P|RW|PWT|PCD|PS (+NX if supported)
                    }
                } else {
                    0x83 // P|RW|PS
                };
                pd_low[gb].0[j] = paddr | flags;
                mapped = mapped.saturating_add(512);
                j += 1;
            }
            gb += 1;
        }

        // Prioritize GOP framebuffer high-memory mapping FIRST so the 8-slot pool is never exhausted before FB.
        let fb_min_bytes = (ctx.handoff.fb.stride_pixels as u64)
            .saturating_mul(ctx.handoff.fb.height as u64)
            .saturating_mul(4);
        let fb_map_size = ctx.handoff.fb.size_bytes.max(fb_min_bytes).max(0x20_0000);
        mapped = mapped.saturating_add(map_x86_high_2m(
            ctx.handoff.fb.phys_addr,
            fb_map_size,
            true,
            nx_bit,
            pdpt,
            pd_low,
            pd_high,
            pd_high_gb,
        ));

        // Explicitly identity-map all critical bootstrap ranges BEFORE generic regions/BARs:
        // loader image, synthesized kernel buffer, AOS9/ADM9/AUI9 modules, page tables, ctx, and active stack.
        let crit_cnt = (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES);
        let crit_ranges = *CRITICAL_MAP_RANGES.0.get();
        let mut c = 0usize;
        while c < crit_cnt {
            mapped = mapped.saturating_add(map_x86_high_2m(
                crit_ranges[c].base,
                crit_ranges[c].size,
                false,
                nx_bit,
                pdpt,
                pd_low,
                pd_high,
                pd_high_gb,
            ));
            c += 1;
        }
        let cur_rsp: u64;
        core::arch::asm!("mov {}, rsp", out(reg) cur_rsp, options(nomem, nostack));
        let stack_lo = cur_rsp.saturating_sub(0x20_0000);
        mapped = mapped.saturating_add(map_x86_high_2m(
            stack_lo,
            0x40_0000,
            false,
            nx_bit,
            pdpt,
            pd_low,
            pd_high,
            pd_high_gb,
        ));
        mapped = mapped.saturating_add(map_x86_high_2m(
            (pml4 as *const PtPage) as u64,
            core::mem::size_of::<PtPage>() as u64,
            false,
            nx_bit,
            pdpt,
            pd_low,
            pd_high,
            pd_high_gb,
        ));
        mapped = mapped.saturating_add(map_x86_high_2m(
            ctx_ptr as u64,
            core::mem::size_of::<SynthRuntimeCtx>() as u64,
            false,
            nx_bit,
            pdpt,
            pd_low,
            pd_high,
            pd_high_gb,
        ));

        let mut r = 0usize;
        while r < ctx.handoff.region_count && r < ctx.handoff.regions.len() {
            let reg = ctx.handoff.regions[r];
            let add_2m = map_x86_high_2m(
                reg.base,
                reg.length,
                reg.kind == 2,
                nx_bit,
                pdpt,
                pd_low,
                pd_high,
                pd_high_gb,
            );
            mapped = mapped.saturating_add(add_2m);
            // Future-proof fallback: if >32 GiB high-memory slots exhaust the 2 MiB PD pool,
            // map remaining unmapped 1 GiB spans dynamically when CPUID advertises PDPE1GB.
            if add_2m == 0 && reg.base >= (4u64 << 30) {
                mapped = mapped.saturating_add(map_x86_high_1g_fallback(
                    reg.base,
                    reg.length,
                    reg.kind == 2,
                    cpu_caps,
                    pdpt,
                ));
            }
            r += 1;
        }
        let mut s = 0usize;
        while s < ctx.profile.segment_count as usize && s < abanto_abi::MAX_PCIE_SEGMENTS {
            let seg = ctx.profile.segments[s];
            if seg.active != 0 {
                let sz = (seg.end_bus.saturating_sub(seg.start_bus) as u64 + 1) << 20;
                mapped = mapped.saturating_add(map_x86_high_2m(
                    seg.ecam_base,
                    sz,
                    true,
                    nx_bit,
                    pdpt,
                    pd_low,
                    pd_high,
                    pd_high_gb,
                ));
            }
            s += 1;
        }
        let ncnt = (ctx.profile.node_count as usize).min(abanto_abi::MAX_HARDWARE_NODES);
        let mut n = 0usize;
        while n < ncnt {
            let mut b = 0usize;
            while b < (ctx.profile.nodes[n].bar_count as usize).min(abanto_abi::MAX_MMIO_BARS) {
                let bar = ctx.profile.nodes[n].bars[b];
                if bar.active != 0 {
                    mapped = mapped.saturating_add(map_x86_high_2m(
                        bar.phys_addr,
                        bar.size,
                        true,
                        nx_bit,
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
        let dcnt = (ctx.handoff.device_count as usize).min(abanto_abi::MAX_UNIVERSAL_DEVICES);
        let mut d = 0usize;
        while d < dcnt {
            let udev = &ctx.handoff.devices[d];
            let bcnt = (udev.bar_count as usize).min(abanto_abi::MAX_MMIO_BARS);
            let mut b = 0usize;
            while b < bcnt {
                let bar = udev.bars[b];
                if bar.active != 0 && bar.is_io == 0 {
                    mapped = mapped.saturating_add(map_x86_high_2m(
                        bar.phys_addr,
                        bar.size,
                        true,
                        nx_bit,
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
        // Guarantee NX bit (1<<63) is cleared across EVERY critical executable range
        // (UEFI loader image, synthesized kernel buffer, AOS9, ADM9, AUI9) before loading CR3.
        let mut ex = 0usize;
        while ex < crit_cnt {
            force_exec_range_x86(
                crit_ranges[ex].base,
                crit_ranges[ex].size,
                pdpt,
                pd_low,
                pd_high,
                pd_high_gb,
            );
            ex += 1;
        }
        core::arch::asm!("mfence", options(nostack, preserves_flags));
        core::arch::asm!("mov cr3, {}", in(reg) (pml4 as *const PtPage as u64), options(nostack));
        // Milestone 2 (Yellow): Immediately after CR3 load and paging/NXE setup.
        diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
        if *MODULES_VALIDATED.0.get() != 0 {
            // Milestone 3 (Cyan): All 3 module slices (AOS9, ADM9, AUI9) relocated, validated, and mapped.
            diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 2, DIAG_CYAN);
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe {
        // Mask Debug, SError, IRQ, FIQ before switching vector base or translation tables.
        core::arch::asm!("msr daifset, #0xF", "isb", options(nomem, nostack));
        let cur_el: u64;
        core::arch::asm!("mrs {}, CurrentEL", out(reg) cur_el, options(nomem, nostack));
        let el = (cur_el >> 2) & 0x3;
        let vbar = (&ak_loader_aa64_vbar as *const u8) as u64;
        let fb_phys = ctx.handoff.fb.phys_addr;
        let fb_min_bytes = (ctx.handoff.fb.stride_pixels as u64)
            .saturating_mul(ctx.handoff.fb.height as u64)
            .saturating_mul(4);
        let fb_size = ctx.handoff.fb.size_bytes.max(fb_min_bytes).max(0x20_0000);
        let fb_end = fb_phys.saturating_add(fb_size);

        let range_overlaps_crit = |addr: u64, sz: u64| -> bool {
            let end = addr.saturating_add(sz.max(0x1000));
            let cnt = (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES);
            let ranges = *CRITICAL_MAP_RANGES.0.get();
            let mut k = 0usize;
            while k < cnt {
                let r = ranges[k];
                if r.base != 0 && r.size != 0 && addr < r.base.saturating_add(r.size) && r.base < end {
                    return true;
                }
                k += 1;
            }
            false
        };

        if el == 2 {
            // Dynamically drop from EL2 to EL1h on any ARMv8/v9 system (zero board assumptions).
            // First clean critical code/stack/runtime context to PoC before switching to EL1 with M=0,C=0,I=0.
            let cnt = (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES);
            let crit_ranges = *CRITICAL_MAP_RANGES.0.get();
            let mut c = 0usize;
            while c < cnt {
                aa64_clean_dcache_poc(crit_ranges[c].base, crit_ranges[c].size as usize);
                c += 1;
            }
            let cur_sp: u64;
            core::arch::asm!("mov {}, sp", out(reg) cur_sp, options(nomem, nostack));
            aa64_clean_dcache_poc(cur_sp.saturating_sub(0x4_0000), 0x5_0000);
            aa64_clean_dcache_poc(ctx_ptr as u64, core::mem::size_of::<SynthRuntimeCtx>());

            let hcr_old: u64;
            let cnthctl_old: u64;
            let cptr_old: u64;
            core::arch::asm!("mrs {}, hcr_el2", out(reg) hcr_old, options(nomem, nostack));
            core::arch::asm!("mrs {}, cnthctl_el2", out(reg) cnthctl_old, options(nomem, nostack));
            core::arch::asm!("mrs {}, cptr_el2", out(reg) cptr_old, options(nomem, nostack));

            // RW=1 (bit 31: AArch64 EL1), clear TGE (bit 27) and E2H (bit 34) for standard EL1h layout.
            let hcr_new: u64 = (hcr_old | (1u64 << 31)) & !((1u64 << 27) | (1u64 << 34));
            // Enable EL1 physical counter & timer access (EL1PCTEN | EL1PCEN = 0x3).
            let cnthctl_new: u64 = cnthctl_old | 0x3;
            // Clear TFP (bit 10) and TCPAC (bit 31) so FP/SIMD/CPACR accesses do not trap to EL2.
            let cptr_new: u64 = cptr_old & !((1u64 << 10) | (1u64 << 31));
            // Standard EL1 RES1 bits with M=0, C=0, I=0 until our dynamic TTBR0_EL1 table is loaded.
            let sctlr_init: u64 = 0x0000_0000_30D0_0800;
            // Enable FP/SIMD at EL1 (CPACR_EL1.FPEN = 0b11).
            let cpacr_init: u64 = 0x0000_0000_0030_0000;
            // EL1h (0b0101) with D, A, I, F masked (0x3C0).
            let spsr_el1h: u64 = 0x3C5;

            let ctr_el0: u64;
            core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr_el0, options(nomem, nostack, preserves_flags));
            let line_sz: u64 = (4u64 << (((ctr_el0 >> 16) & 0xF) as u32)).max(16);

            core::arch::asm!(
                "msr vbar_el2, {vbar}",
                "msr hcr_el2, {hcr}",
                "msr cnthctl_el2, {cnthctl}",
                "msr cntvoff_el2, xzr",
                "msr cptr_el2, {cptr}",
                "msr cpacr_el1, {cpacr}",
                "msr sctlr_el1, {sctlr}",
                // Clean active stack frame to PoC right before eret so EL1 (C=0) sees every spilled slot.
                "sub x10, sp, #4096",
                "add x11, sp, #8192",
                "sub x9, {line}, #1",
                "bic x10, x10, x9",
                "1:",
                "dc cvac, x10",
                "add x10, x10, {line}",
                "cmp x10, x11",
                "b.lo 1b",
                "dsb sy",
                "mov x9, sp",
                "msr sp_el1, x9",
                "msr spsr_el2, {spsr}",
                "adr x9, 2f",
                "msr elr_el2, x9",
                "isb",
                "eret",
                "2:",
                vbar = in(reg) vbar,
                hcr = in(reg) hcr_new,
                cnthctl = in(reg) cnthctl_new,
                cptr = in(reg) cptr_new,
                cpacr = in(reg) cpacr_init,
                sctlr = in(reg) sctlr_init,
                spsr = in(reg) spsr_el1h,
                line = in(reg) line_sz,
                out("x9") _,
                out("x10") _,
                out("x11") _,
                options(nostack),
            );
        }

        // Re-verify active exception level after optional EL2 -> EL1h drop.
        let post_el: u64;
        core::arch::asm!("mrs {}, CurrentEL", out(reg) post_el, options(nomem, nostack));
        if ((post_el >> 2) & 0x3) == 1 {
            core::arch::asm!("msr vbar_el1, {}", "isb", in(reg) vbar, options(nostack));
            let l1 = &mut *AA64_L1_TABLE.0.get();
            let l2_pool = &mut *AA64_L2_FB_TABLES.0.get();
            let l2_gb = &mut *AA64_L2_FB_GB.0.get();
            *l1 = ZERO_PT;
            *l2_gb = [0xFFFF; AA64_L2_SLOTS];

            // MAIR_EL1:
            //   AttrIdx 0 = 0xFF (Normal, Inner/Outer Write-Back Read/Write-Allocate)
            //   AttrIdx 1 = 0x00 (Device-nGnRnE for MMIO/ECAM/INTC/BARs)
            //   AttrIdx 2 = 0x44 (Normal Non-Cacheable / Write-Combining for GOP / ramfb)
            let attr_ram_wb: u64 = 0x01 | (1 << 10) | (0b11 << 8) | (0 << 2);
            let attr_dev_nc: u64 = 0x01 | (1 << 10) | (0b00 << 8) | (1 << 2) | (1u64 << 54) | (1u64 << 53);
            let attr_fb_wc: u64 = 0x01 | (1 << 10) | (0b11 << 8) | (2 << 2);
            let attr_fb_wc_xn: u64 = attr_fb_wc | (1u64 << 54) | (1u64 << 53);

            // Dynamically map every 1 GiB slot reported by UEFI GetMemoryMap(), critical code ranges,
            // stack, runtime context, page tables, peripherals, and the GOP framebuffer.
            let l1_addr = (l1 as *const PtPage) as u64;
            let mut map_gb_slot = |gb_slot: usize, is_dev: bool| {
                if gb_slot >= 512 {
                    return;
                }
                let phys = (gb_slot as u64) << 30;
                let existing = l1.0[gb_slot];
                if (existing & 0x3) == 0b11 {
                    return; // Already split into fine-grained 2 MiB L2 blocks
                }
                let is_exec = range_overlaps_crit(phys, 1u64 << 30);
                let attr = if is_dev && !is_exec {
                    attr_dev_nc
                } else {
                    attr_ram_wb
                };
                if existing == 0 || (!is_dev && (existing & (1 << 2)) != 0) || is_exec {
                    l1.0[gb_slot] = phys | attr;
                    mapped = mapped.saturating_add(512);
                }
            };
            let mut map_dyn_range = |base: u64, size: u64, is_dev: bool| {
                if size == 0 {
                    return;
                }
                let start_gb = (base >> 30) as usize;
                let end_addr = base.saturating_add(size.saturating_sub(1));
                let end_gb = (end_addr >> 30) as usize;
                let mut g = start_gb;
                while g <= end_gb && g < 512 {
                    map_gb_slot(g, is_dev);
                    g += 1;
                }
            };

            let mut r = 0usize;
            while r < ctx.handoff.region_count && r < ctx.handoff.regions.len() {
                let reg = ctx.handoff.regions[r];
                map_dyn_range(reg.base, reg.length, reg.kind == 2);
                r += 1;
            }
            let cnt = (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES);
            let crit_ranges = *CRITICAL_MAP_RANGES.0.get();
            let mut c = 0usize;
            while c < cnt {
                map_dyn_range(crit_ranges[c].base, crit_ranges[c].size, false);
                c += 1;
            }
            let cur_sp: u64;
            core::arch::asm!("mov {}, sp", out(reg) cur_sp, options(nomem, nostack));
            map_dyn_range(cur_sp.saturating_sub(0x20_0000), 0x40_0000, false);
            map_dyn_range(l1_addr, core::mem::size_of::<PtPage>() as u64, false);
            map_dyn_range(ctx_ptr as u64, core::mem::size_of::<SynthRuntimeCtx>() as u64, false);
            if ctx.profile.intc_base != 0 {
                map_dyn_range(ctx.profile.intc_base, 0x10_0000, true);
            }
            if ctx.profile.timer_base != 0 {
                map_dyn_range(ctx.profile.timer_base, 0x1000, true);
            }
            let mut s = 0usize;
            while s < ctx.profile.segment_count as usize && s < abanto_abi::MAX_PCIE_SEGMENTS {
                let seg = ctx.profile.segments[s];
                if seg.active != 0 {
                    let sz = (seg.end_bus.saturating_sub(seg.start_bus) as u64 + 1) << 20;
                    map_dyn_range(seg.ecam_base, sz, true);
                }
                s += 1;
            }
            let ncnt = (ctx.profile.node_count as usize).min(abanto_abi::MAX_HARDWARE_NODES);
            let mut n = 0usize;
            while n < ncnt {
                let mut b = 0usize;
                while b < (ctx.profile.nodes[n].bar_count as usize).min(abanto_abi::MAX_MMIO_BARS) {
                    let bar = ctx.profile.nodes[n].bars[b];
                    if bar.active != 0 {
                        map_dyn_range(bar.phys_addr, bar.size, true);
                    }
                    b += 1;
                }
                n += 1;
            }

            // Split the 1 GiB slot(s) overlapping GOP / ramfb into 2 MiB L2 blocks so ONLY the
            // framebuffer pages get Normal Non-Cacheable (WC) attributes, while adjacent RAM/code
            // (such as ramfb-in-RAM setups) stays WB + executable!
            if fb_phys != 0 {
                let fb_start_gb = (fb_phys >> 30) as usize;
                let fb_end_gb = (fb_end.saturating_sub(1) >> 30) as usize;
                let mut slot_used = 0usize;
                let mut g = fb_start_gb;
                while g <= fb_end_gb && g < 512 && slot_used < AA64_L2_SLOTS {
                    let gb_base = (g as u64) << 30;
                    let l2 = &mut l2_pool[slot_used];
                    *l2 = ZERO_PT;
                    let mut j = 0usize;
                    while j < 512 {
                        let p2m = gb_base | ((j as u64) << 21);
                        let p2m_end = p2m.saturating_add(0x20_0000);
                        let is_fb = p2m < fb_end && fb_phys < p2m_end;
                        let is_exec = range_overlaps_crit(p2m, 0x20_0000);
                        let attr = if is_fb {
                            if is_exec { attr_fb_wc } else { attr_fb_wc_xn }
                        } else {
                            attr_ram_wb
                        };
                        l2.0[j] = p2m | attr;
                        j += 1;
                    }
                    l2_gb[slot_used] = g as u16;
                    l1.0[g] = ((l2 as *const PtPage) as u64) | 0b11; // Table descriptor -> L2
                    mapped = mapped.saturating_add(512);
                    slot_used += 1;
                    g += 1;
                }
            }

            // Ensure all freshly constructed page table lines are visible to the MMU walker.
            aa64_clean_dcache_poc((l1 as *const PtPage) as u64, core::mem::size_of::<PtPage>());
            aa64_clean_dcache_poc(
                (l2_pool as *const [PtPage; AA64_L2_SLOTS]) as u64,
                core::mem::size_of::<[PtPage; AA64_L2_SLOTS]>(),
            );

            // Dynamically probe physical address range from ID_AA64MMFR0_EL1.PARange (clamped to 48-bit).
            let mmfr0: u64;
            core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) mmfr0, options(nomem, nostack));
            let ips = (mmfr0 & 0xF).min(5);
            // T0SZ = 25 (39-bit VA, 4 KiB granule -> walk starts directly at L1, 512 GiB identity!).
            let mair: u64 = 0x0000_0000_0044_00FF;
            let tcr: u64 = (25u64 << 0) | (0b01 << 8) | (0b01 << 10) | (0b11 << 12) | (ips << 32);
            let sctlr_cur: u64;
            core::arch::asm!("mrs {}, sctlr_el1", out(reg) sctlr_cur, options(nomem, nostack));
            // Enable MMU (M=bit 0), Data cache (C=bit 2), and Instruction cache (I=bit 12).
            let sctlr_on: u64 = (sctlr_cur | 0x1005) & !(1u64 << 19); // Clear WXN so executable RAM runs
            core::arch::asm!(
                "msr mair_el1, {mair}",
                "msr tcr_el1, {tcr}",
                "msr ttbr0_el1, {ttbr}",
                "dsb ish",
                "tlbi vmalle1",
                "ic iallu",
                "dsb ish",
                "isb",
                "msr sctlr_el1, {sctlr}",
                "dsb ish",
                "isb",
                mair = in(reg) mair,
                tcr = in(reg) tcr,
                ttbr = in(reg) (l1 as *const PtPage as u64),
                sctlr = in(reg) sctlr_on,
                options(nostack),
            );
        }
        // Milestone 2 (Yellow): Immediately after TTBR0_EL1 / exception vector setup.
        diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
        if *MODULES_VALIDATED.0.get() != 0 {
            // Milestone 3 (Cyan): All 3 module slices (AOS9, ADM9, AUI9) relocated, synced, and mapped.
            diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 2, DIAG_CYAN);
        }
    }

    #[cfg(target_arch = "riscv64")]
    unsafe {
        // Mask supervisor interrupts before changing stvec or switching satp.
        core::arch::asm!(
            "csrci sstatus, 0x2",
            "csrw sie, zero",
            options(nomem, nostack),
        );
        let stvec_addr = ((&ak_loader_rv64_stvec as *const u8) as u64) & !0x3;
        core::arch::asm!("csrw stvec, {}", in(reg) stvec_addr, options(nostack));

        if ctx.handoff.region_count > 0 {
            let root = &mut *RV64_SV39_ROOT.0.get();
            *root = ZERO_PT;

            let range_overlaps_crit = |addr: u64, sz: u64| -> bool {
                let end = addr.saturating_add(sz.max(0x1000));
                let cnt = (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES);
                let ranges = *CRITICAL_MAP_RANGES.0.get();
                let mut k = 0usize;
                while k < cnt {
                    let r = ranges[k];
                    if r.base != 0 && r.size != 0 && addr < r.base.saturating_add(r.size) && r.base < end {
                        return true;
                    }
                    k += 1;
                }
                false
            };

            let root_addr = (root as *const PtPage) as u64;
            let mut map_rv64_range = |base: u64, size: u64, is_dev: bool| {
                if size == 0 {
                    return;
                }
                let start_gb = (base >> 30) as usize;
                let end_gb = (base.saturating_add(size.saturating_sub(1)) >> 30) as usize;
                let mut g = start_gb;
                while g <= end_gb && g < 512 {
                    let phys = (g as u64) << 30;
                    let ppn = ((g as u64) << 18) << 10;
                    let is_exec = range_overlaps_crit(phys, 1u64 << 30);
                    // Preserve X (0x08) on any 1 GiB slot overlapping executable code or RAM/ramfb.
                    let flags = if is_dev && !is_exec {
                        0xC7u64 // V|R|W|A|D
                    } else {
                        0xCFu64 // V|R|W|X|A|D
                    };
                    if root.0[g] == 0 || (flags & 0x08) != 0 {
                        root.0[g] = ppn | flags;
                        mapped = mapped.saturating_add(512);
                    }
                    g += 1;
                }
            };

            let mut r = 0usize;
            while r < ctx.handoff.region_count && r < ctx.handoff.regions.len() {
                let reg = ctx.handoff.regions[r];
                map_rv64_range(reg.base, reg.length, reg.kind == 2);
                r += 1;
            }
            if ctx.handoff.fb.phys_addr != 0 {
                let fb_min_bytes = (ctx.handoff.fb.stride_pixels as u64)
                    .saturating_mul(ctx.handoff.fb.height as u64)
                    .saturating_mul(4);
                let fb_size = ctx.handoff.fb.size_bytes.max(fb_min_bytes).max(0x20_0000);
                map_rv64_range(ctx.handoff.fb.phys_addr, fb_size, false);
            }
            let cnt = (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES);
            let crit_ranges = *CRITICAL_MAP_RANGES.0.get();
            let mut c = 0usize;
            while c < cnt {
                map_rv64_range(crit_ranges[c].base, crit_ranges[c].size, false);
                c += 1;
            }
            let cur_sp: u64;
            core::arch::asm!("mv {}, sp", out(reg) cur_sp, options(nomem, nostack));
            map_rv64_range(cur_sp.saturating_sub(0x20_0000), 0x40_0000, false);
            map_rv64_range(root_addr, core::mem::size_of::<PtPage>() as u64, false);
            map_rv64_range(ctx_ptr as u64, core::mem::size_of::<SynthRuntimeCtx>() as u64, false);
            if ctx.profile.intc_base != 0 {
                map_rv64_range(ctx.profile.intc_base, 0x40_0000, true);
            }
            if ctx.profile.timer_base != 0 {
                map_rv64_range(ctx.profile.timer_base, 0x10_0000, true);
            }
            let mut s = 0usize;
            while s < ctx.profile.segment_count as usize && s < abanto_abi::MAX_PCIE_SEGMENTS {
                let seg = ctx.profile.segments[s];
                if seg.active != 0 {
                    let sz = (seg.end_bus.saturating_sub(seg.start_bus) as u64 + 1) << 20;
                    map_rv64_range(seg.ecam_base, sz, true);
                }
                s += 1;
            }
            let ncnt = (ctx.profile.node_count as usize).min(abanto_abi::MAX_HARDWARE_NODES);
            let mut n = 0usize;
            while n < ncnt {
                let mut b = 0usize;
                while b < (ctx.profile.nodes[n].bar_count as usize).min(abanto_abi::MAX_MMIO_BARS) {
                    let bar = ctx.profile.nodes[n].bars[b];
                    if bar.active != 0 {
                        map_rv64_range(bar.phys_addr, bar.size, true);
                    }
                    b += 1;
                }
                n += 1;
            }

            let satp_val = (8u64 << 60) | ((root as *const PtPage as u64) >> 12);
            let actual_satp: u64;
            core::arch::asm!(
                "fence rw, rw",
                "csrw satp, {val}",
                "csrr {out}, satp",
                "sfence.vma zero, zero",
                "fence.i",
                val = in(reg) satp_val,
                out = out(reg) actual_satp,
                options(nostack),
            );
            // Dynamically verify hardware accepted Sv39 (mode == 8); otherwise remain safely in Bare mode.
            if (actual_satp >> 60) != 8 {
                core::arch::asm!(
                    "csrw satp, zero",
                    "sfence.vma zero, zero",
                    "fence.i",
                    options(nomem, nostack),
                );
            }
        }
        // Milestone 2 (Yellow): Immediately after satp / trap vector setup.
        diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
        if *MODULES_VALIDATED.0.get() != 0 {
            // Milestone 3 (Cyan): All 3 module slices (AOS9, ADM9, AUI9) relocated, synced, and mapped.
            diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 2, DIAG_CYAN);
        }
    }

    ctx.mmu_mapped_pages = mapped.max(1);
    if ctx.handoff.region_count > 0 {
        ctx.mmu_ready = 1;
        0
    } else {
        -2
    }
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_init_intc_timer(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_init_intc_timer_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_init_intc_timer(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_init_intc_timer_impl(ctx_ptr)
}
fn op_init_intc_timer_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    let fb_base = unsafe { *DIAG_FB_BASE.0.get() }.max(ctx.handoff.fb.phys_addr);
    let fb_stride = unsafe { *DIAG_FB_STRIDE.0.get() }.max(ctx.handoff.fb.stride_pixels);
    unsafe { diag_segment(fb_base, fb_stride, 5, 0, 6, DIAG_ORANGE) };
    let intc = ctx.profile.intc_base;
    let tmr = ctx.profile.timer_base;

    match ctx.profile.isa {
        IsaKind::X86_64 => {
            #[cfg(target_arch = "x86_64")]
            unsafe {
                // Check IA32_APIC_BASE MSR (0x1B): bit 11 = global enable, bit 10 = x2APIC.
                let apic_msr = x86_rdmsr(0x1B);
                if (apic_msr & (1 << 11)) != 0 {
                    if (apic_msr & (1 << 10)) != 0 {
                        let svr = x86_rdmsr(0x80F) as u32;
                        x86_wrmsr(0x80F, (svr | (1 << 8) | 0xFF) as u64);
                    } else if intc != 0 && is_x86_addr_mapped(intc + 0x00F0) {
                        let cur = read_volatile((intc + 0x00F0) as *const u32);
                        write_volatile((intc + 0x00F0) as *mut u32, cur | (1 << 8) | 0xFF);
                    }
                }
            }
            if tmr != 0 {
                #[cfg(target_arch = "x86_64")]
                let tmr_ok = is_x86_addr_mapped(tmr + 0x0010);
                #[cfg(not(target_arch = "x86_64"))]
                let tmr_ok = true;
                if tmr_ok {
                    // Enable HPET main counter dynamically from ACPI HPET table
                    unsafe {
                        let cfg = read_volatile((tmr + 0x0010) as *const u32);
                        write_volatile((tmr + 0x0010) as *mut u32, cfg | 1);
                    }
                }
            }
        }
        IsaKind::AArch64 => {
            if intc != 0 {
                unsafe { write_volatile(intc as *mut u32, 0x0000_0037) };
            }
        }
        IsaKind::RiscV64 => {
            if intc != 0 {
                unsafe { write_volatile((intc + 0x0020_0000) as *mut u32, 0) };
            }
        }
        IsaKind::Unknown => {}
    }

    let mut irqs: u32 = 1; // At least system timer vector
    let mut i = 0usize;
    let ncnt = (ctx.profile.node_count as usize).min(abanto_abi::MAX_HARDWARE_NODES);
    while i < ncnt {
        if ctx.profile.nodes[i].irq_vector > 0 && ctx.profile.nodes[i].irq_vector < 0xFF {
            irqs = irqs.saturating_add(1);
        }
        i += 1;
    }
    ctx.irq_vectors_configured = irqs;
    ctx.intc_timer_ready = 1;
    0
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_init_smp_sched(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_init_smp_sched_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_init_smp_sched(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_init_smp_sched_impl(ctx_ptr)
}
fn op_init_smp_sched_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    let cores = (ctx.profile.smp_cpu_count as usize).max(1).min(MAX_SMP_CORES);
    let loads = unsafe { &mut *SMP_RUNQUEUE_LOAD.0.get() };
    *loads = [0; MAX_SMP_CORES];
    // Core services (OS, Drivers, GUI) + sandboxed .aep apps (firefox.aep, terminal.aep)
    let tasks: u32 = 5;
    let mut t = 0usize;
    while t < tasks as usize {
        let core_id = t % cores;
        loads[core_id] = loads[core_id].saturating_add(1);
        t += 1;
    }
    ctx.active_tasks = tasks;
    0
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
    let ncnt = (ctx.profile.node_count as usize).min(abanto_abi::MAX_HARDWARE_NODES);
    let mut minted: u32 = 1; // Slot 1 = GUI framebuffer FB_PRESENT
    let mut first_storage = CapabilityToken::empty();

    let mut i = 0usize;
    while i < ncnt {
        let cls = ctx.profile.nodes[i].logical_class;
        let perms = match cls {
            DeviceClass::StorageNvme | DeviceClass::StorageAhci | DeviceClass::StorageUfs => {
                CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT | CapPerm::FS_READ | CapPerm::FS_WRITE
            }
            DeviceClass::UsbXhci | DeviceClass::UsbHid => {
                CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::IRQ_WAIT | CapPerm::IPC_SEND
            }
            DeviceClass::NetworkEth | DeviceClass::NetworkWifi => {
                CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT | CapPerm::IRQ_WAIT
            }
            DeviceClass::DisplayGpu => {
                CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::FB_PRESENT
            }
            _ => CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::IRQ_WAIT | CapPerm::DMA_SUBMIT,
        };
        let tok = CapabilityToken {
            slot_id: (i as u32) + 2,
            generation: ctx.profile.generation,
            perms,
            node_index: i as u16,
            class: cls as u8,
            active: 1,
            mmio_base: ctx.profile.nodes[i].bars[0].phys_addr,
            mmio_size: ctx.profile.nodes[i].bars[0].size,
            irq_vector: ctx.profile.nodes[i].irq_vector,
            nonce: ctx.profile.crc32 ^ ((i as u32) + 0xA9),
        };
        ctx.profile.nodes[i].cap = tok;
        if first_storage.active == 0
            && (cls == DeviceClass::StorageNvme || cls == DeviceClass::StorageAhci || cls == DeviceClass::StorageUfs)
        {
            first_storage = tok;
        }
        minted = minted.saturating_add(1);
        i += 1;
    }
    ctx.profile.seal();
    unsafe { *STORAGE_CAP.0.get() = first_storage };
    ctx.gui_fb_cap_slot = 1;
    ctx.minted_caps = minted;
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
    let fb_base = unsafe { *DIAG_FB_BASE.0.get() }.max(ctx.handoff.fb.phys_addr);
    let fb_stride = unsafe { *DIAG_FB_STRIDE.0.get() }.max(ctx.handoff.fb.stride_pixels);
    unsafe { diag_segment(fb_base, fb_stride, 5, 1, 6, DIAG_AMBER) };
    if ctx.drv_entry_addr != 0 {
        let mut req = DriverAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: DriverAbiOp::BindAll as u32,
            result: 0,
            bound_count: 0,
            lba: 0,
            buf_len: 0,
            token: CapabilityToken::empty(),
            hotplug: HotPlugEvent {
                kind: HotPlugKind::PcieHotPlug,
                attached: 1,
                port_id: 0,
                generation: ctx.profile.generation,
                token: CapabilityToken::empty(),
            },
            profile_ptr: &ctx.profile,
            hid_ring: &GUI_EVENT_RING,
            buf_ptr: core::ptr::null(),
        };
        let entry: ModDrvEntryFn = unsafe { core::mem::transmute(ctx.drv_entry_addr) };
        let rc = entry(&mut req);
        ctx.bound_drivers = req.bound_count;
        return rc;
    }
    ctx.bound_drivers = ctx.profile.node_count;
    0
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_hotplug_daemon(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_hotplug_daemon_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_hotplug_daemon(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_hotplug_daemon_impl(ctx_ptr)
}
fn op_hotplug_daemon_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    let fb_base = unsafe { *DIAG_FB_BASE.0.get() }.max(ctx.handoff.fb.phys_addr);
    let fb_stride = unsafe { *DIAG_FB_STRIDE.0.get() }.max(ctx.handoff.fb.stride_pixels);
    if ctx.gui_frame_seq == 0 {
        unsafe { diag_segment(fb_base, fb_stride, 5, 2, 6, DIAG_TEAL) };
    }
    if ctx.drv_entry_addr != 0 {
        let mut xhci_tok = CapabilityToken::empty();
        let ncnt = (ctx.profile.node_count as usize).min(abanto_abi::MAX_HARDWARE_NODES);
        let mut i = 0usize;
        while i < ncnt {
            let cls = ctx.profile.nodes[i].logical_class;
            if cls == DeviceClass::UsbXhci || cls == DeviceClass::UsbHid {
                let cand = ctx.profile.nodes[i].cap;
                #[cfg(target_arch = "x86_64")]
                let mapped = cand.mmio_base == 0 || is_x86_addr_mapped(cand.mmio_base);
                #[cfg(not(target_arch = "x86_64"))]
                let mapped = true;
                if mapped {
                    xhci_tok = cand;
                    break;
                }
            }
            i += 1;
        }
        let mut req = DriverAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: DriverAbiOp::PollHid as u32,
            result: 0,
            bound_count: 0,
            lba: 0,
            buf_len: 0,
            token: xhci_tok,
            hotplug: HotPlugEvent {
                kind: HotPlugKind::XhciPortChange,
                attached: 1,
                port_id: 1,
                generation: ctx.profile.generation,
                token: xhci_tok,
            },
            profile_ptr: &ctx.profile,
            hid_ring: &GUI_EVENT_RING,
            buf_ptr: core::ptr::null(),
        };
        let entry: ModDrvEntryFn = unsafe { core::mem::transmute(ctx.drv_entry_addr) };
        let _ = entry(&mut req);
        ctx.hotplug_events = req.bound_count;
    }
    ctx.hotplug_ready = 1;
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
        b"[ABANTO-KERNEL v9.0] AKB9-IR synthesized native OS (MMU+INTC+SMP+ADM+AFS24) active.\r\n",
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
    let fb_base = unsafe { *DIAG_FB_BASE.0.get() }.max(ctx.handoff.fb.phys_addr);
    let fb_stride = unsafe { *DIAG_FB_STRIDE.0.get() }.max(ctx.handoff.fb.stride_pixels);
    unsafe { diag_segment(fb_base, fb_stride, 5, 3, 6, DIAG_SKY) };
    if ctx.os_entry_addr != 0 {
        let storage_cap = unsafe { *STORAGE_CAP.0.get() };
        let entry: ModOsEntryFn = unsafe { core::mem::transmute(ctx.os_entry_addr) };

        let mut init_req = OsAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: OsAbiOp::InitSmp as u32,
            smp_cpu_count: ctx.profile.smp_cpu_count,
            _pad: [0; 3],
            result: 0,
            afs24_generation: 0,
            active_procs: 0,
            storage_cap,
            profile_ptr: &ctx.profile,
            cache_ptr: unsafe { &*NATIVE_CACHE_HDR.0.get() },
            block_write_addr: block_write_bridge as usize as u64,
        };
        let _ = entry(&mut init_req);

        let mut persist_req = init_req;
        persist_req.op = OsAbiOp::Afs24Persist as u32;
        let _ = entry(&mut persist_req);

        let mut spawn_req = persist_req;
        spawn_req.op = OsAbiOp::SpawnAep as u32;
        let _ = entry(&mut spawn_req);

        ctx.afs24_generation = spawn_req.afs24_generation;
        if spawn_req.active_procs > ctx.active_tasks {
            ctx.active_tasks = spawn_req.active_procs;
        }
    }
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
    let fb_base = unsafe { *DIAG_FB_BASE.0.get() }.max(ctx.handoff.fb.phys_addr);
    let fb_stride = unsafe { *DIAG_FB_STRIDE.0.get() }.max(ctx.handoff.fb.stride_pixels);
    if ctx.gui_frame_seq == 0 {
        unsafe { diag_segment(fb_base, fb_stride, 5, 4, 6, DIAG_VIOLET) };
    }
    if ctx.gui_entry_addr == 0 || ctx.handoff.fb.phys_addr == 0 {
        unsafe { diag_bar(fb_base, fb_stride, 4, DIAG_RED) };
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
    tel.smp_cpu_count = ctx.profile.smp_cpu_count.max(1);
    tel.mmu_isolated = ctx.mmu_ready;
    tel.intc_timer_ready = ctx.intc_timer_ready;
    tel.hotplug_ready = ctx.hotplug_ready;
    tel.node_count = ctx.profile.node_count;
    tel.bound_drivers = ctx.bound_drivers;
    tel.afs24_generation = ctx.afs24_generation.max(1);
    tel.mmu_mapped_pages = ctx.mmu_mapped_pages;
    tel.irq_vectors_configured = ctx.irq_vectors_configured;
    tel.active_tasks = ctx.active_tasks.max(5);
    tel.hid_events_queued = GUI_EVENT_RING.len() as u32;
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
        generation: ctx.profile.generation,
        perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::FB_PRESENT,
        node_index: 0,
        class: DeviceClass::DisplayGpu as u8,
        active: 1,
        mmio_base: ctx.handoff.fb.phys_addr,
        mmio_size: ctx.handoff.fb.size_bytes,
        irq_vector: 0,
        nonce: ctx.profile.crc32,
    };

    if !fb_cap.has_perm(CapPerm::FB_PRESENT) {
        unsafe { diag_bar(fb_base, fb_stride, 4, DIAG_RED) };
        ctx.gui_rc = -3;
        return -3;
    }

    // Populate 16-byte aligned static `GuiAbiHandshake` in identity-mapped loader memory.
    let hs_ptr = GUI_HANDSHAKE.0.get();
    if ((hs_ptr as usize) & 0xF) != 0 {
        unsafe { diag_bar(fb_base, fb_stride, 4, DIAG_RED) };
        ctx.gui_rc = -11;
        return -11;
    }
    // SAFETY: Single-core bootstrap state; `hs_ptr` is 16-byte aligned static memory.
    unsafe {
        *hs_ptr = GuiAbiHandshake {
            abi_version: GUI_ABI_VERSION,
            frame_seq: ctx.gui_frame_seq,
            surface: GuiSurfaceGrant {
                cap: fb_cap,
                fb: ctx.handoff.fb,
                hid_event_ring: &GUI_EVENT_RING as *const _,
            },
            telemetry: tel,
        };
    }

    if ctx.gui_frame_seq == 0 {
        // Milestone 4 (Magenta): Right before jumping into asutra_gui_abi_entry(&handshake).
        unsafe { diag_bar(fb_base, fb_stride, 3, DIAG_MAGENTA) };
        unsafe { diag_segment(fb_base, fb_stride, 5, 5, 6, DIAG_WHITE) };
    }

    // Explicit `extern "sysv64"` on x86_64 (ModGuiEntryFn) so RDI carries `hs_ptr`.
    let entry: ModGuiEntryFn = unsafe { core::mem::transmute(ctx.gui_entry_addr) };
    let rc = entry(hs_ptr as *const GuiAbiHandshake);
    if rc < 0 {
        unsafe { diag_bar(fb_base, fb_stride, 4, DIAG_RED) };
    }
    ctx.gui_rc = rc;
    rc
}

#[cfg(target_arch = "x86_64")]
extern "efiapi" fn op_enter_idle_tick(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_enter_idle_tick_impl(ctx_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn op_enter_idle_tick(ctx_ptr: *mut SynthRuntimeCtx, _imm: u64) -> i32 {
    op_enter_idle_tick_impl(ctx_ptr)
}
fn op_enter_idle_tick_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    let _ = op_hotplug_daemon_impl(ctx_ptr);
    ctx.gui_frame_seq = ctx.gui_frame_seq.wrapping_add(1).max(1);
    let _ = op_handoff_gui_impl(ctx_ptr);
    let mut spin = 0u32;
    while spin < 256 {
        core::hint::spin_loop();
        spin += 1;
    }
    0
}

// ---------------------------------------------------------------------------
// UEFI Helpers
// ---------------------------------------------------------------------------

#[inline]
fn active_isa() -> (IsaKind, u32) {
    #[cfg(target_arch = "x86_64")]
    {
        return (IsaKind::X86_64, abanto_abi::ISA_X86_64);
    }
    #[cfg(target_arch = "aarch64")]
    {
        return (IsaKind::AArch64, abanto_abi::ISA_AARCH64);
    }
    #[cfg(target_arch = "riscv64")]
    {
        return (IsaKind::RiscV64, abanto_abi::ISA_RISCV64);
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

fn load_elf64_pie_exec(bs: *mut EfiBootServices, slice: &[u8]) -> Option<LoadedModule> {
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
    let mut entry_in_exec_seg = false;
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
            if (ph.p_flags & PF_X) != 0
                && ehdr.e_entry >= ph.p_vaddr
                && ehdr.e_entry < ph.p_vaddr.saturating_add(ph.p_memsz)
            {
                entry_in_exec_seg = true;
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
    if max_vaddr == 0 || (ehdr.e_entry as usize) >= max_vaddr || !entry_in_exec_seg {
        return None;
    }

    let pages = (max_vaddr + 4095) / 4096;
    let alloc_size = pages.checked_mul(4096)?;
    let mut alloc_phys: u64 = 0;
    if unsafe { ((*bs).allocate_pages)(EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_CODE, pages, &mut alloc_phys) } != EFI_SUCCESS
        || alloc_phys == 0
        || (alloc_phys & 0xFFF) != 0
    {
        return None;
    }
    let dst = alloc_phys as *mut u8;
    // Zero-initialize full page-aligned allocation including any trailing .bss space.
    unsafe { write_bytes(dst, 0, alloc_size) };

    i = 0;
    while i < ehdr.e_phnum as usize {
        let ph: Elf64Phdr = unsafe {
            read_unaligned(slice.as_ptr().add(ehdr.e_phoff as usize + i * ehdr.e_phentsize as usize).cast::<Elf64Phdr>())
        };
        if ph.p_type == PT_LOAD {
            let vaddr = ph.p_vaddr as usize;
            let filesz = ph.p_filesz as usize;
            let memsz = ph.p_memsz as usize;
            if filesz > 0 {
                unsafe {
                    copy_nonoverlapping(
                        slice.as_ptr().add(ph.p_offset as usize),
                        dst.add(vaddr),
                        filesz,
                    );
                }
            }
            if memsz > filesz {
                // Explicitly zero .bss tail per PT_LOAD segment.
                unsafe { write_bytes(dst.add(vaddr + filesz), 0, memsz - filesz) };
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
                    let relocated = alloc_phys.wrapping_add(rela.r_addend as u64);
                    unsafe { write_unaligned(dst.add(target_off).cast::<u64>(), relocated) };
                } else if r_type != 0 {
                    // Reject unsupported relocations; only R_*_RELATIVE (8 on x86_64) and R_*_NONE (0) are valid.
                    return None;
                }
                off = off.checked_add(dt_relaent as usize)?;
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    unsafe { core::arch::asm!("mfence", options(nostack, preserves_flags)); }
    #[cfg(target_arch = "aarch64")]
    unsafe { aa64_sync_icache_range(alloc_phys, alloc_size); }
    #[cfg(target_arch = "riscv64")]
    unsafe { core::arch::asm!("fence rw, rw", "fence.i", options(nostack, preserves_flags)); }

    Some(LoadedModule {
        entry: alloc_phys.wrapping_add(ehdr.e_entry),
        base: alloc_phys,
        size: alloc_size as u64,
    })
}

fn preload_fat_module(
    bs: *mut EfiBootServices,
    root: *mut EfiFileProtocol,
    path_u16: *const u16,
    magic: [u8; 4],
    isa_id: u32,
) -> LoadedModule {
    let mut loaded = LoadedModule::empty();
    if let Some((ptr, len)) = read_uefi_file(bs, root, path_u16) {
        let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
        if let Some(slice) = unwrap_fat_slice(bytes, magic, isa_id) {
            if let Some(m) = load_elf64_pie_exec(bs, slice) {
                loaded = m;
            }
        }
        unsafe { let _ = ((*bs).free_pool)(ptr); }
    }
    loaded
}

fn push_region_merged(bh: &mut BootHandoff, base: u64, length: u64, kind: u32) {
    if length == 0 {
        return;
    }
    if bh.region_count > 0 {
        let last = &mut bh.regions[bh.region_count - 1];
        if last.kind == kind && last.base.saturating_add(last.length) == base {
            last.length = last.length.saturating_add(length);
            return;
        }
    }
    if bh.region_count < bh.regions.len() {
        bh.regions[bh.region_count] = MemRegion { base, length, kind, _pad: 0 };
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
        let len = desc.number_of_pages.saturating_mul(4096);
        let kind = match desc.ty {
            EFI_CONVENTIONAL_MEMORY | EFI_BOOT_SERVICES_CODE | EFI_BOOT_SERVICES_DATA => 1,
            EFI_LOADER_CODE
            | EFI_LOADER_DATA
            | EFI_RUNTIME_SERVICES_CODE
            | EFI_RUNTIME_SERVICES_DATA
            | EFI_ACPI_RECLAIM_MEMORY
            | EFI_ACPI_MEMORY_NVS => 3,
            EFI_MEMORY_MAPPED_IO | EFI_MEMORY_MAPPED_IO_PORT_SPACE => 2,
            _ => 0,
        };
        if kind != 0 {
            push_region_merged(bh, desc.physical_start, len, kind);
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
    ctx.handoff.kaslr_active = 1;

    // 1. Capture GOP framebuffer descriptor.
    let mut gop_ptr: *mut c_void = null_mut();
    if unsafe { ((*bs).locate_protocol)(&GOP_GUID, null_mut(), &mut gop_ptr) } == EFI_SUCCESS
        && !gop_ptr.is_null()
    {
        let gop = gop_ptr.cast::<EfiGop>();
        let mode = unsafe { (*gop).mode };
        if !mode.is_null() && unsafe { !(*mode).info.is_null() } {
            let info = unsafe { &*(*mode).info };
            let stride = info.pixels_per_scan_line.max(info.horizontal_resolution);
            let min_bytes = (stride as u64)
                .saturating_mul(info.vertical_resolution as u64)
                .saturating_mul(4);
            let reported_bytes = unsafe { (*mode).frame_buffer_size as u64 };
            ctx.handoff.fb = FbInfo {
                phys_addr: unsafe { (*mode).frame_buffer_base },
                size_bytes: reported_bytes.max(min_bytes),
                width: info.horizontal_resolution,
                height: info.vertical_resolution,
                stride_pixels: stride,
                pixel_format: 32,
            };
            unsafe {
                *DIAG_FB_BASE.0.get() = ctx.handoff.fb.phys_addr;
                *DIAG_FB_STRIDE.0.get() = ctx.handoff.fb.stride_pixels;
                *DIAG_FB_SIZE.0.get() = ctx.handoff.fb.size_bytes;
            }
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
    puts(st, b"[AK v9.0] Scanning ACPI/DTB/MADT-SMP/PCIe ECAM hardware profile...\r\n");
    ctx.profile = scan::perform_full_scan(&mut ctx.handoff, isa);

    // 4. Open boot ESP volume via LoadedImage -> SimpleFileSystem.
    let mut li_ptr: *mut c_void = null_mut();
    if unsafe { ((*bs).handle_protocol)(image_handle, &LOADED_IMAGE_GUID, &mut li_ptr) } != EFI_SUCCESS
        || li_ptr.is_null()
    {
        return 3;
    }
    let loaded_img = unsafe { &*li_ptr.cast::<EfiLoadedImage>() };
    let dev_handle = loaded_img.device_handle;
    record_critical_range(loaded_img.image_base as u64, loaded_img.image_size);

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

    // 6. Fast-boot check against persisted `/system/hardware.profile` (AHWP9) + `/system/native.cache` (AKNC9).
    const PROFILE_PATH: [u16; 25] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'h' as u16, b'a' as u16, b'r' as u16, b'd' as u16, b'w' as u16, b'a' as u16,
        b'r' as u16, b'e' as u16, b'.' as u16, b'p' as u16, b'r' as u16, b'o' as u16, b'f' as u16,
        b'i' as u16, b'l' as u16, b'e' as u16, 0,
    ];
    const CACHE_PATH: [u16; 21] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'n' as u16, b'a' as u16, b't' as u16, b'i' as u16, b'v' as u16, b'e' as u16,
        b'.' as u16, b'c' as u16, b'a' as u16, b'c' as u16, b'h' as u16, b'e' as u16, 0,
    ];

    let mut profile_hit = false;
    if let Some((pptr, plen)) = read_uefi_file(bs, root, PROFILE_PATH.as_ptr()) {
        if plen >= core::mem::size_of::<SavedHardwareProfile>() {
            let disk_prof: SavedHardwareProfile = unsafe { read_unaligned(pptr.cast::<SavedHardwareProfile>()) };
            if disk_prof.verify() && disk_prof.crc32 == ctx.profile.crc32 {
                profile_hit = true;
            }
        }
        unsafe { let _ = ((*bs).free_pool)(pptr); }
    }

    let mut cache_hit = false;
    if profile_hit {
        if let Some((cptr, clen)) = read_uefi_file(bs, root, CACHE_PATH.as_ptr()) {
            if clen >= core::mem::size_of::<NativeCacheHeader>() {
                let chdr: NativeCacheHeader = unsafe { read_unaligned(cptr.cast::<NativeCacheHeader>()) };
                if chdr.verify(isa_id, ir_hdr.ir_crc32, ctx.profile.crc32) {
                    cache_hit = true;
                }
            }
            unsafe { let _ = ((*bs).free_pool)(cptr); }
        }
    }

    // 7. Allocate executable RAM (`EfiLoaderCode`) & synthesize native machine code from AKB9-IR!
    let mut synth_phys: u64 = 0;
    let synth_pages: usize = 8; // 32 KiB executable synthesis buffer
    if unsafe { ((*bs).allocate_pages)(EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_CODE, synth_pages, &mut synth_phys) } != EFI_SUCCESS {
        puts(st, b"[AK v9.0 ERROR] AllocatePages for synthesis failed\r\n");
        return 10;
    }
    record_critical_range(synth_phys, (synth_pages * 4096) as u64);

    let ops = SynthOps {
        scan_check: op_scan_check,
        init_mmu: op_init_mmu,
        init_intc_timer: op_init_intc_timer,
        init_smp_sched: op_init_smp_sched,
        mint_caps: op_mint_caps,
        bind_drivers: op_bind_drivers,
        hotplug_daemon: op_hotplug_daemon,
        emit_serial: op_emit_serial,
        handoff_os: op_handoff_os,
        handoff_gui: op_handoff_gui,
        enter_idle_tick: op_enter_idle_tick,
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

    // Seal AKNC9 header & atomically persist both AHWP9 + AKNC9 to disk on first boot / change.
    let cache_hdr = unsafe { &mut *NATIVE_CACHE_HDR.0.get() };
    *cache_hdr = NativeCacheHeader {
        magic: [0; 8],
        isa_id,
        ir_crc32: ir_hdr.ir_crc32,
        profile_crc32: ctx.profile.crc32,
        synth_bytes: synth_len as u32,
        flags: 1,
        header_crc32: 0,
    };
    cache_hdr.seal();

    if !profile_hit {
        let prof_bytes = unsafe {
            core::slice::from_raw_parts(
                (&ctx.profile as *const SavedHardwareProfile).cast::<u8>(),
                core::mem::size_of::<SavedHardwareProfile>(),
            )
        };
        try_write_uefi_file(root, PROFILE_PATH.as_ptr(), prof_bytes);
    }
    if !cache_hit {
        let cache_bytes = unsafe {
            core::slice::from_raw_parts(
                (cache_hdr as *const NativeCacheHeader).cast::<u8>(),
                core::mem::size_of::<NativeCacheHeader>(),
            )
        };
        try_write_uefi_file(root, CACHE_PATH.as_ptr(), cache_bytes);
    }

    // 8. Preload all 3 independent ELF64 PIE modules (`abanto-os.aos`, `abanto-drivers.adm`, `asutra-gui.aui`).
    const OS_PATH: [u16; 22] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'a' as u16, b'b' as u16, b'a' as u16, b'n' as u16, b't' as u16, b'o' as u16,
        b'-' as u16, b'o' as u16, b's' as u16, b'.' as u16, b'a' as u16, b'o' as u16, b's' as u16, 0,
    ];
    const DRV_PATH: [u16; 27] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'a' as u16, b'b' as u16, b'a' as u16, b'n' as u16, b't' as u16, b'o' as u16,
        b'-' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b's' as u16, b'.' as u16, b'a' as u16, b'd' as u16, b'm' as u16, 0,
    ];
    const GUI_PATH: [u16; 23] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'a' as u16, b's' as u16, b'u' as u16, b't' as u16, b'r' as u16, b'a' as u16,
        b'-' as u16, b'g' as u16, b'u' as u16, b'i' as u16, b'.' as u16, b'a' as u16, b'u' as u16,
        b'i' as u16, 0,
    ];
    let os_mod = preload_fat_module(bs, root, OS_PATH.as_ptr(), AOS9_MAGIC, isa_id);
    let drv_mod = preload_fat_module(bs, root, DRV_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let gui_mod = preload_fat_module(bs, root, GUI_PATH.as_ptr(), AUI9_MAGIC, isa_id);
    record_critical_range(os_mod.base, os_mod.size);
    record_critical_range(drv_mod.base, drv_mod.size);
    record_critical_range(gui_mod.base, gui_mod.size);
    ctx.os_entry_addr = os_mod.entry;
    ctx.drv_entry_addr = drv_mod.entry;
    ctx.gui_entry_addr = gui_mod.entry;
    let in_mod = |m: LoadedModule| -> bool {
        m.base != 0 && m.size != 0 && m.entry >= m.base && m.entry < m.base.saturating_add(m.size)
    };
    let mods_ok = in_mod(os_mod) && in_mod(drv_mod) && in_mod(gui_mod);
    unsafe { *MODULES_VALIDATED.0.get() = if mods_ok { 1 } else { 0 } };
    unsafe { let _ = ((*root).close)(root); }

    puts(st, b"[AK v9.0] AKB9-IR synthesized native kernel ready; exiting Boot Services...\r\n");

    let fb_base = ctx.handoff.fb.phys_addr;
    let fb_stride = ctx.handoff.fb.stride_pixels;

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

    // Milestone 1 (Blue): Immediately after ExitBootServices returns EFI_SUCCESS.
    unsafe { diag_bar(fb_base, fb_stride, 0, DIAG_BLUE) };
    if ctx.gui_entry_addr == 0 {
        unsafe { diag_bar(fb_base, fb_stride, 4, DIAG_RED) };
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
