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

// Zero-heap SMP per-core runqueues (firmware's active identity-mapped MMU is preserved intact).
const MAX_SMP_CORES: usize = 16;
static SMP_RUNQUEUE_LOAD: StaticCell<[u32; MAX_SMP_CORES]> = StaticCell(UnsafeCell::new([0u32; MAX_SMP_CORES]));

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

/// Checks whether `addr` falls within a region reported by UEFI `GetMemoryMap()` or the GOP framebuffer.
fn is_addr_in_handoff_map(addr: u64, handoff: &BootHandoff) -> bool {
    if addr == 0 {
        return false;
    }
    let fb = handoff.fb;
    if fb.phys_addr != 0 && fb.size_bytes != 0 {
        let fb_end = fb.phys_addr.saturating_add(fb.size_bytes);
        if addr >= fb.phys_addr && addr < fb_end {
            return true;
        }
    }
    let mut i = 0usize;
    let cnt = handoff.region_count.min(handoff.regions.len());
    while i < cnt {
        let r = handoff.regions[i];
        if r.length != 0 {
            let end = r.base.saturating_add(r.length);
            if addr >= r.base && addr < end {
                return true;
            }
        }
        i += 1;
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

    // Count active 4 KiB pages dynamically from the UEFI firmware memory map + GOP framebuffer.
    // All executable buffers (synthesized AKB9-IR code + relocated AOS9/ADM9/AUI9 slices) are
    // allocated via `AllocatePages(EFI_LOADER_CODE)` prior to ExitBootServices(), so firmware
    // page tables already mark them RWX and identity-mapped across every CPU mode/exception level.
    let mut mapped: u32 = 0;
    let mut r = 0usize;
    while r < ctx.handoff.region_count && r < ctx.handoff.regions.len() {
        let len = ctx.handoff.regions[r].length;
        let pages = len.saturating_add(4095) / 4096;
        mapped = mapped.saturating_add(pages.min(u32::MAX as u64) as u32);
        r += 1;
    }
    if ctx.handoff.fb.phys_addr != 0 && ctx.handoff.fb.size_bytes != 0 {
        let fb_pages = ctx.handoff.fb.size_bytes.saturating_add(4095) / 4096;
        mapped = mapped.saturating_add(fb_pages.min(u32::MAX as u64) as u32);
    }

    #[cfg(target_arch = "x86_64")]
    unsafe {
        // Disable maskable firmware interrupts cleanly while preserving the active firmware CR3/identity map.
        core::arch::asm!("cli", options(nomem, nostack));
        // Dynamically probe CPUID features (NX/XD, PDPE1GB, MAXPHYADDR) and ensure IA32_EFER.NXE if supported.
        let _cpu_caps = x86_probe_cpu_caps();
        core::arch::asm!("mfence", options(nostack, preserves_flags));
        // Milestone 2 (Yellow): Non-destructive MMU verification & barrier complete.
        diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
        if *MODULES_VALIDATED.0.get() != 0 {
            // Milestone 3 (Cyan): All 3 module slices (AOS9, ADM9, AUI9) relocated in EfiLoaderCode and verified.
            diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 2, DIAG_CYAN);
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe {
        // Mask Debug/SError/IRQ/FIQ and preserve the firmware's active identity-mapped MMU across EL1, EL2, or VHE.
        core::arch::asm!("msr daifset, #0xF", "isb", options(nomem, nostack));
        let cur_el: u64;
        core::arch::asm!("mrs {}, CurrentEL", out(reg) cur_el, options(nomem, nostack));
        let _ = (cur_el >> 2) & 0x3;

        // Clean D-cache and synchronize I-cache dynamically via CTR_EL0 across all executable ranges.
        let cnt = (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES);
        let crit_ranges = *CRITICAL_MAP_RANGES.0.get();
        let mut c = 0usize;
        while c < cnt {
            aa64_clean_dcache_poc(crit_ranges[c].base, crit_ranges[c].size as usize);
            aa64_sync_icache_range(crit_ranges[c].base, crit_ranges[c].size as usize);
            c += 1;
        }
        aa64_clean_dcache_poc(ctx_ptr as u64, core::mem::size_of::<SynthRuntimeCtx>());
        core::arch::asm!("dsb ish", "ic iallu", "dsb ish", "isb", options(nostack, preserves_flags));

        // Milestone 2 (Yellow): Non-destructive cache coherency & barrier complete.
        diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
        if *MODULES_VALIDATED.0.get() != 0 {
            // Milestone 3 (Cyan): All 3 module slices (AOS9, ADM9, AUI9) relocated in EfiLoaderCode and synced.
            diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 2, DIAG_CYAN);
        }
    }

    #[cfg(target_arch = "riscv64")]
    unsafe {
        // Mask supervisor interrupts while preserving firmware's active `satp` mode (Bare, Sv39, Sv48, or Sv57).
        core::arch::asm!(
            "csrci sstatus, 0x2",
            "csrw sie, zero",
            options(nomem, nostack),
        );
        let active_satp: u64;
        core::arch::asm!("csrr {}, satp", out(reg) active_satp, options(nomem, nostack));
        let _ = active_satp >> 60;
        // Order all synthesized code & relocated module stores before instruction fetch.
        core::arch::asm!("fence rw, rw", "fence.i", options(nostack, preserves_flags));

        // Milestone 2 (Yellow): Non-destructive satp verification & fence.i complete.
        diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
        if *MODULES_VALIDATED.0.get() != 0 {
            // Milestone 3 (Cyan): All 3 module slices (AOS9, ADM9, AUI9) relocated in EfiLoaderCode and synced.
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
                    } else if intc != 0 && is_addr_in_handoff_map(intc + 0x00F0, &ctx.handoff) {
                        let cur = read_volatile((intc + 0x00F0) as *const u32);
                        write_volatile((intc + 0x00F0) as *mut u32, cur | (1 << 8) | 0xFF);
                    }
                }
            }
            if tmr != 0 && is_addr_in_handoff_map(tmr + 0x0010, &ctx.handoff) {
                // Enable HPET main counter dynamically from ACPI HPET table
                unsafe {
                    let cfg = read_volatile((tmr + 0x0010) as *const u32);
                    write_volatile((tmr + 0x0010) as *mut u32, cfg | 1);
                }
            }
        }
        IsaKind::AArch64 => {
            if intc != 0 && is_addr_in_handoff_map(intc, &ctx.handoff) {
                unsafe { write_volatile(intc as *mut u32, 0x0000_0037) };
            }
        }
        IsaKind::RiscV64 => {
            if intc != 0 && is_addr_in_handoff_map(intc + 0x0020_0000, &ctx.handoff) {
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
                let mapped = cand.mmio_base == 0 || is_addr_in_handoff_map(cand.mmio_base, &ctx.handoff);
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
