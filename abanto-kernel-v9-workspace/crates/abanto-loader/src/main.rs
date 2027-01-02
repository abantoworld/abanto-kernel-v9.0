#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]
#![allow(private_interfaces)]

//! Pure `#![no_std]` Self-Synthesizing Universal UEFI Bootstrapper (`BOOTX64.EFI`,
//! `BOOTAA64.EFI`, `BOOTRISCV64.EFI`). Zero external crates, zero heap.

mod scan;
mod smp;
mod synth;
mod trap;

use abanto_abi::{
    driver_base::{DriverSlotInfo, DriverSlotTable},
    ieee_crc32, AbiStatus, Akb9FatHeader, Akb9IrHeader, AppAbiOp, AppAbiRequest, AppSurfaceGrant,
    AudioDeviceOps, BlockDeviceOps, BootHandoff, CapPerm, CapabilityToken, DevIoctlRequest,
    DeviceClass, DeviceEvent, DeviceLifecycleState, DisplayDeviceOps, DriverAbiOp,
    DriverAbiRequest, DriverHandle, FbInfo, GuiAbiHandshake, GuiSurfaceGrant, HidInputOps,
    HotPlugEvent, HotPlugKind, IpcMessage, IrqHandlerFn, IsaKind, KernelServiceVTable,
    KernelTelemetryView, LiveDeviceRegistry, MemRegion, NativeCacheHeader, NetDeviceOps, OsAbiOp,
    OsAbiRequest, PciClass, PowerAction, PowerDeviceOps, SavedHardwareProfile, SpscRing,
    SubsystemKind, TelemetryNodeSummary, UsbHostOps, VfsDirKind, VfsDirSnapshot,
    ABANTO_ABI_VERSION, ABI_OP_ATTACH_APP_SURFACE, ABI_OP_POWER_STATE, ADM9_MAGIC, AEP9_MAGIC,
    AOS9_MAGIC, APP_IPC_OP_VFS_SYNC, AUI9_MAGIC, CACHE_STATUS_HIT, CACHE_STATUS_READY,
    DEV_IOCTL_POWER, GUI_ABI_VERSION, GUI_IPC_OP_POWER_EVENT, HID_OP_HOTPLUG, HID_OP_KEY,
    HID_OP_MOUSE, HID_OP_SCROLL, HID_OP_TOUCHPAD, INVALID_DRIVER_ID, KEY_EXT_TAB, KEY_MOD_ALT,
    MAX_DRIVER_SLOTS, MAX_HARDWARE_NODES, MAX_TELEMETRY_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::panic::PanicInfo;
use core::ptr::{
    copy_nonoverlapping, null_mut, read_unaligned, read_volatile, write_bytes, write_unaligned,
    write_volatile,
};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use synth::{SynthEntryFn, SynthOps, SynthRuntimeCtx};

type Status = usize;
type Handle = *mut c_void;

const EFI_SUCCESS: Status = 0;
const EFI_ALLOCATE_ANY_PAGES: u32 = 0;
const EFI_ALLOCATE_MAX_ADDRESS: u32 = 1;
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

#[cfg(target_arch = "x86_64")]
type ModAppEntryFn = extern "sysv64" fn(*mut AppAbiRequest) -> i32;
#[cfg(not(target_arch = "x86_64"))]
type ModAppEntryFn = extern "C" fn(*mut AppAbiRequest) -> i32;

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
struct EfiRuntimeServices {
    hdr: EfiTableHeader,
    get_time: *const c_void,
    set_time: *const c_void,
    get_wakeup_time: *const c_void,
    set_wakeup_time: *const c_void,
    set_virtual_address_map: *const c_void,
    convert_pointer: *const c_void,
    get_variable: *const c_void,
    get_next_variable_name: *const c_void,
    set_variable: *const c_void,
    get_next_high_monotonic_count: *const c_void,
    reset_system: *const c_void,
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
    runtime_services: *mut EfiRuntimeServices,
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
static UEFI_RESET_SYSTEM_PTR: AtomicU64 = AtomicU64::new(0);
static ABI_CONTRACT_VALID: AtomicBool = AtomicBool::new(false);
static ABI_CONTRACT_STRUCTS: AtomicU32 = AtomicU32::new(0);

const ABI9_MAGIC: [u8; 4] = *b"ABI9";

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

fn verify_abi9_contract(data: &[u8]) -> bool {
    if data.len() < 64 {
        return false;
    }
    if data[0..4] != ABI9_MAGIC {
        return false;
    }
    let ver = read_u32_le(data, 4);
    let hdr_sz = read_u32_le(data, 8);
    let cnt = read_u32_le(data, 12);
    let ent_sz = read_u32_le(data, 16);
    let pay_sz = read_u32_le(data, 20);
    let pay_crc = read_u32_le(data, 24);
    let isa_mask = read_u64_le(data, 28);
    let total_sz = read_u64_le(data, 36);
    let hdr_crc = read_u32_le(data, 60);
    if ver != 9 || hdr_sz != 64 || ent_sz != 40 || isa_mask != 0x7 {
        return false;
    }
    if (total_sz as usize) != data.len()
        || (pay_sz as usize) != (cnt as usize).saturating_mul(ent_sz as usize)
        || 64usize.saturating_add(pay_sz as usize) != data.len()
    {
        return false;
    }
    if ieee_crc32(&data[0..60]) != hdr_crc || ieee_crc32(&data[64..]) != pay_crc {
        return false;
    }
    let required: [(&[u8], usize); 11] = [
        (b"SavedHardwareProfile", core::mem::size_of::<SavedHardwareProfile>()),
        (b"BootHandoff", core::mem::size_of::<BootHandoff>()),
        (b"DriverAbiRequest", core::mem::size_of::<DriverAbiRequest>()),
        (b"OsAbiRequest", core::mem::size_of::<OsAbiRequest>()),
        (b"GuiAbiHandshake", core::mem::size_of::<GuiAbiHandshake>()),
        (b"KernelServiceVTable", core::mem::size_of::<KernelServiceVTable>()),
        (b"FbInfo", core::mem::size_of::<FbInfo>()),
        (b"BlockDeviceOps", core::mem::size_of::<BlockDeviceOps>()),
        (b"NetDeviceOps", core::mem::size_of::<NetDeviceOps>()),
        (b"AudioDeviceOps", core::mem::size_of::<AudioDeviceOps>()),
        (b"PowerDeviceOps", core::mem::size_of::<PowerDeviceOps>()),
    ];
    let mut matched = 0usize;
    let mut i = 0usize;
    while i < cnt as usize {
        let base = 64 + i * 40;
        let name_raw = &data[base..base + 24];
        let mut nlen = 0usize;
        while nlen < 24 && name_raw[nlen] != 0 {
            nlen += 1;
        }
        let sz = read_u32_le(data, base + 24) as usize;
        let ent_ver = read_u16_le(data, base + 34);
        let name_crc = read_u32_le(data, base + 36);
        if ent_ver != 9 || ieee_crc32(name_raw) != name_crc {
            return false;
        }
        let mut r = 0usize;
        while r < required.len() {
            if &name_raw[..nlen] == required[r].0 {
                if sz != required[r].1 {
                    return false;
                }
                matched += 1;
                break;
            }
            r += 1;
        }
        i += 1;
    }
    if matched != required.len() {
        return false;
    }
    ABI_CONTRACT_STRUCTS.store(cnt, Ordering::Release);
    ABI_CONTRACT_VALID.store(true, Ordering::Release);
    true
}

fn pack_gop_pixel_format(info: &EfiGopModeInfo) -> u32 {
    match info.pixel_format {
        0 | 1 | 3 => info.pixel_format,
        2 => {
            let r_mask = read_u32_le(&info._pixel_info, 0);
            let g_mask = read_u32_le(&info._pixel_info, 4);
            let b_mask = read_u32_le(&info._pixel_info, 8);
            let r_shift = if r_mask != 0 { r_mask.trailing_zeros() } else { 16 } & 0x1F;
            let g_shift = if g_mask != 0 { g_mask.trailing_zeros() } else { 8 } & 0x1F;
            let b_shift = if b_mask != 0 { b_mask.trailing_zeros() } else { 0 } & 0x1F;
            0x8000_0000 | (r_shift << 16) | (g_shift << 8) | b_shift
        }
        _ => 1,
    }
}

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
    synth::sync_code_cache(base as *const u8, size);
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

const MAX_CRITICAL_RANGES: usize = 32;
static CRITICAL_MAP_RANGES: StaticCell<[PhysRange; MAX_CRITICAL_RANGES]> =
    StaticCell(UnsafeCell::new([PhysRange { base: 0, size: 0 }; MAX_CRITICAL_RANGES]));
static CRITICAL_MAP_COUNT: StaticCell<usize> = StaticCell(UnsafeCell::new(0));
static MODULES_VALIDATED: StaticCell<u8> = StaticCell(UnsafeCell::new(0));

// Universal Dynamic MMU pre-allocated page-table pool (zero heap allocation post-EBS).
const MMU_PT_POOL_PAGES: usize = 256; // 1 MiB for identity + HHDM page tables
const HHDM_OFFSET_48: u64 = 0xFFFF_8000_0000_0000;
const HHDM_OFFSET_57: u64 = 0xFF00_0000_0000_0000;
#[cfg(target_arch = "riscv64")]
const HHDM_OFFSET_SV39: u64 = 0xFFFF_FFC0_0000_0000;
static MMU_PT_POOL_BASE: AtomicU64 = AtomicU64::new(0);
static MMU_PT_POOL_SIZE: AtomicU64 = AtomicU64::new(0);
static MMU_HHDM_ACTIVE: AtomicBool = AtomicBool::new(false);
static MMU_HHDM_OFFSET: AtomicU64 = AtomicU64::new(0);
static MMU_PAGE_TABLE_ROOT: AtomicU64 = AtomicU64::new(0);
static MMU_HHDM_ROOT: AtomicU64 = AtomicU64::new(0);

// Static fallback page-table pool for non-UEFI direct DTB boot (zero firmware allocator needed).
#[repr(C, align(4096))]
struct DirectPtPool([u8; 64 * 4096]);
static DIRECT_DTB_PT_POOL: StaticCell<DirectPtPool> =
    StaticCell(UnsafeCell::new(DirectPtPool([0u8; 64 * 4096])));

// GUI-First non-blocking bring-up & per-class peripheral quarantine flags.
const PERIPH_STORAGE: usize = 0;
const PERIPH_NETWORK: usize = 1;
const PERIPH_AUDIO: usize = 2;
const PERIPH_GPU: usize = 3;
const PERIPH_HYBRID_INPUT: usize = 4;
const PERIPH_USB: usize = 5;
const PERIPH_PS2: usize = 6;
const PERIPH_I2C: usize = 7;
const MAX_PERIPH_CLASSES: usize = 8;
static PERIPH_QUARANTINED: [AtomicBool; MAX_PERIPH_CLASSES] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];
static EARLY_GUI_SHOWN: AtomicBool = AtomicBool::new(false);
static GUI_POST_EARLY_FULL_SYNC: AtomicBool = AtomicBool::new(false);
static HEADLESS_SERIAL_LOGGED: AtomicBool = AtomicBool::new(false);

#[inline]
fn boot_counter_now() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let lo: u32;
        let hi: u32;
        // SAFETY: `rdtsc` is always available on x86_64.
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
fn boot_budget_ticks(ms: u64) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let freq: u64;
        // SAFETY: `cntfrq_el0` holds the ARMv8 timer frequency in Hz.
        unsafe {
            core::arch::asm!("mrs {}, cntfrq_el0", out(reg) freq, options(nomem, nostack, preserves_flags));
        }
        if freq != 0 { (freq / 1000).max(1).saturating_mul(ms) } else { 0 }
    }
    #[cfg(target_arch = "x86_64")]
    {
        ms.saturating_mul(3_000_000) // conservative ~3 GHz TSC estimate
    }
    #[cfg(target_arch = "riscv64")]
    {
        ms.saturating_mul(50_000) // conservative ~50 MHz time CSR estimate
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        let _ = ms;
        0
    }
}

#[inline]
fn elapsed_over_budget(start: u64, ms: u64) -> bool {
    let budget = boot_budget_ticks(ms);
    if budget == 0 {
        return false;
    }
    let now = boot_counter_now();
    now != start && now.wrapping_sub(start) >= budget
}

const APP_SURF_W: u32 = 460;
const APP_SURF_H: u32 = 240;
const APP_SURF_PIXELS: usize = (APP_SURF_W as usize) * (APP_SURF_H as usize);

static DRV_HYBRID_INPUT_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static DRV_USB_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static DRV_PS2_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static DRV_I2C_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static DRV_STORAGE_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static DRV_NET_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static DRV_AUDIO_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static DRV_GPU_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static APP_TERM_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static APP_FF_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));
static APP_FM_MOD: StaticCell<LoadedModule> = StaticCell(UnsafeCell::new(LoadedModule::empty()));

static DRV_RING_HYBRID: SpscRing<IpcMessage, 64> = SpscRing::new();
static DRV_RING_XHCI: SpscRing<IpcMessage, 64> = SpscRing::new();
static DRV_RING_PS2: SpscRing<IpcMessage, 64> = SpscRing::new();
static DRV_RING_I2C: SpscRing<IpcMessage, 64> = SpscRing::new();
static APP_TX_RING: SpscRing<IpcMessage, 64> = SpscRing::new();
static HID_REPORT_BUF: StaticCell<[u8; 16]> = StaticCell(UnsafeCell::new([0u8; 16]));
static EMPTY_LIVE_REGISTRY: StaticCell<LiveDeviceRegistry> =
    StaticCell(UnsafeCell::new(LiveDeviceRegistry::empty()));
static LIVE_REGISTRY_PTR: AtomicPtr<LiveDeviceRegistry> = AtomicPtr::new(null_mut());
static PANIC_ST: AtomicPtr<EfiSystemTable> = AtomicPtr::new(null_mut());
static BOOT_SERVICES_EXITED: AtomicBool = AtomicBool::new(false);
static FOCUSED_APP_PID: AtomicU32 = AtomicU32::new(5);
static PROFILE_SYNC_REQUESTED: AtomicBool = AtomicBool::new(false);
static VFS_SNAPSHOT: StaticCell<VfsDirSnapshot> = StaticCell(UnsafeCell::new(VfsDirSnapshot::empty()));
static LAST_TELEMETRY: StaticCell<KernelTelemetryView> = StaticCell(UnsafeCell::new(KernelTelemetryView::empty()));
static APP_SURFACES_SENT: StaticCell<u8> = StaticCell(UnsafeCell::new(0));

#[repr(C)]
#[derive(Clone, Copy)]
struct BootWatchdogState {
    magic: [u8; 4],
    boot_attempts: u32,
    last_probed_slot: u32,
    crc32: u32,
}

impl BootWatchdogState {
    const MAGIC: [u8; 4] = *b"AKWD";

    const fn empty() -> Self {
        Self {
            magic: Self::MAGIC,
            boot_attempts: 0,
            last_probed_slot: 0xFFFF_FFFF,
            crc32: 0,
        }
    }

    fn compute_crc(&self) -> u32 {
        let mut buf = [0u8; 12];
        buf[0..4].copy_from_slice(&self.magic);
        buf[4..8].copy_from_slice(&self.boot_attempts.to_le_bytes());
        buf[8..12].copy_from_slice(&self.last_probed_slot.to_le_bytes());
        ieee_crc32(&buf)
    }

    fn seal(&mut self) {
        self.magic = Self::MAGIC;
        self.crc32 = self.compute_crc();
    }

    fn verify(&self) -> bool {
        self.magic == Self::MAGIC && self.crc32 == self.compute_crc()
    }
}

static WATCHDOG_STATE: StaticCell<BootWatchdogState> =
    StaticCell(UnsafeCell::new(BootWatchdogState::empty()));

#[inline]
fn live_registry_mut_ptr() -> *mut LiveDeviceRegistry {
    let p = LIVE_REGISTRY_PTR.load(Ordering::Acquire);
    if !p.is_null() {
        p
    } else {
        EMPTY_LIVE_REGISTRY.0.get()
    }
}

#[inline]
fn live_registry_ptr() -> *const LiveDeviceRegistry {
    live_registry_mut_ptr() as *const LiveDeviceRegistry
}

#[inline]
fn hid_report_buf_ptr() -> *mut u8 {
    HID_REPORT_BUF.0.get().cast::<u8>()
}

static APP_SURF_TERM: StaticCell<[u32; APP_SURF_PIXELS]> = StaticCell(UnsafeCell::new([0u32; APP_SURF_PIXELS]));
static APP_SURF_FF: StaticCell<[u32; APP_SURF_PIXELS]> = StaticCell(UnsafeCell::new([0u32; APP_SURF_PIXELS]));
static APP_SURF_FM: StaticCell<[u32; APP_SURF_PIXELS]> = StaticCell(UnsafeCell::new([0u32; APP_SURF_PIXELS]));

static DRIVER_SLOTS: DriverSlotTable<MAX_DRIVER_SLOTS> = DriverSlotTable::new();
static NODE_DRIVER_HANDLES: [AtomicU32; MAX_HARDWARE_NODES] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_HARDWARE_NODES];
static USB_PORT_HANDLES: [AtomicU32; 32] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; 32];

// ---------------------------------------------------------------------------
// Host KernelServiceVTable + Device Subsystem Registry (Kernel -> .adm ABI)
// ---------------------------------------------------------------------------

const KSVC_DMA_ARENA_BYTES: usize = 128 * 1024;

#[repr(C, align(4096))]
struct KsvcDmaArena([u8; KSVC_DMA_ARENA_BYTES]);

static KSVC_DMA_ARENA: StaticCell<KsvcDmaArena> = StaticCell(UnsafeCell::new(KsvcDmaArena([0u8; KSVC_DMA_ARENA_BYTES])));
static KSVC_DMA_HEAD: AtomicUsize = AtomicUsize::new(0);

#[allow(dead_code)]
#[derive(Clone, Copy)]
struct IrqRegistration {
    vector: u32,
    active: u8,
    _pad: [u8; 3],
    handler_addr: usize,
    ctx: *mut c_void,
}

const MAX_REGISTERED_IRQS: usize = 32;
static IRQ_TABLE: StaticCell<[IrqRegistration; MAX_REGISTERED_IRQS]> = StaticCell(UnsafeCell::new(
    [IrqRegistration {
        vector: 0,
        active: 0,
        _pad: [0; 3],
        handler_addr: 0,
        ctx: core::ptr::null_mut(),
    }; MAX_REGISTERED_IRQS],
));

static SUBSYS_BLOCK_OPS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static SUBSYS_USB_OPS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static SUBSYS_HID_OPS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static SUBSYS_NET_OPS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static SUBSYS_AUDIO_OPS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static SUBSYS_DISPLAY_OPS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static SUBSYS_POWER_OPS: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());

#[cfg(target_arch = "x86_64")]
type SysvBlockReadSectorsFn = extern "sysv64" fn(*mut c_void, u64, u32, *mut u8, usize) -> i32;
#[cfg(not(target_arch = "x86_64"))]
type SysvBlockReadSectorsFn = extern "C" fn(*mut c_void, u64, u32, *mut u8, usize) -> i32;

#[cfg(target_arch = "x86_64")]
type SysvBlockWriteSectorsFn = extern "sysv64" fn(*mut c_void, u64, u32, *const u8, usize) -> i32;
#[cfg(not(target_arch = "x86_64"))]
type SysvBlockWriteSectorsFn = extern "C" fn(*mut c_void, u64, u32, *const u8, usize) -> i32;

fn ksvc_alloc_dma_impl(size: usize, align: usize, out_phys: *mut u64) -> *mut u8 {
    if size == 0 || out_phys.is_null() {
        return core::ptr::null_mut();
    }
    let req_align = align.max(8);
    if !req_align.is_power_of_two() || req_align > 4096 {
        unsafe { *out_phys = 0 };
        return core::ptr::null_mut();
    }
    let base = unsafe { (*KSVC_DMA_ARENA.0.get()).0.as_mut_ptr() as usize };
    let mut cur = KSVC_DMA_HEAD.load(Ordering::Acquire);
    loop {
        let aligned = (base + cur + req_align - 1) & !(req_align - 1);
        let next_off = (aligned - base).saturating_add(size);
        if next_off > KSVC_DMA_ARENA_BYTES {
            unsafe { *out_phys = 0 };
            return core::ptr::null_mut();
        }
        if KSVC_DMA_HEAD
            .compare_exchange_weak(cur, next_off, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let ptr = aligned as *mut u8;
            unsafe {
                write_bytes(ptr, 0, size);
                *out_phys = aligned as u64;
            }
            return ptr;
        }
        cur = KSVC_DMA_HEAD.load(Ordering::Acquire);
    }
}

fn ksvc_free_dma_impl(ptr: *mut u8, size: usize) -> i32 {
    if ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if size == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let base = unsafe { (*KSVC_DMA_ARENA.0.get()).0.as_ptr() as usize };
    let end = base.saturating_add(KSVC_DMA_ARENA_BYTES);
    let addr = ptr as usize;
    let alloc_end = addr.saturating_add(size);
    if addr >= base && alloc_end <= end && alloc_end >= addr {
        unsafe { write_bytes(ptr, 0, size) };
        return AbiStatus::Ok as i32;
    }
    AbiStatus::InvalidBuffer as i32
}

fn ksvc_map_mmio_impl(token: *const CapabilityToken, out_virt: *mut u64) -> i32 {
    if token.is_null() || out_virt.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let tok = unsafe { &*token };
    if tok.active == 0 || !tok.has_perm(CapPerm::MMIO_READ) || tok.mmio_base == 0 {
        unsafe { *out_virt = 0 };
        return AbiStatus::MissingProfileOrCap as i32;
    }
    let handoff = unsafe { &(*SYNTH_CTX.0.get()).handoff };
    // Dynamic universal MMU maps RAM, GOP (NC/WC), ECAM, and all discovered MMIO BARs (identity + HHDM).
    let _mapped = is_addr_in_handoff_map(tok.mmio_base, handoff);
    let _hhdm_ready = MMU_HHDM_ACTIVE.load(Ordering::Acquire)
        && MMU_HHDM_OFFSET.load(Ordering::Acquire) != 0
        && MMU_PAGE_TABLE_ROOT.load(Ordering::Acquire) != 0;
    unsafe { *out_virt = tok.mmio_base };
    AbiStatus::Ok as i32
}

fn ksvc_register_irq_impl(
    token: *const CapabilityToken,
    irq_vector: u32,
    handler: IrqHandlerFn,
    ctx: *mut c_void,
) -> i32 {
    if token.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let tok = unsafe { &*token };
    if tok.active == 0 || !tok.has_perm(CapPerm::IRQ_WAIT) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    let table = unsafe { &mut *IRQ_TABLE.0.get() };
    let mut i = 0usize;
    while i < MAX_REGISTERED_IRQS {
        if table[i].active == 0 || table[i].vector == irq_vector {
            let was_new = table[i].active == 0;
            table[i] = IrqRegistration {
                vector: irq_vector,
                active: 1,
                _pad: [0; 3],
                handler_addr: handler as usize,
                ctx,
            };
            if was_new {
                let sctx = unsafe { &mut *SYNTH_CTX.0.get() };
                sctx.irq_vectors_configured = sctx.irq_vectors_configured.saturating_add(1);
            }
            return AbiStatus::Ok as i32;
        }
        i += 1;
    }
    AbiStatus::InvalidRingOrStorage as i32
}

fn ksvc_sleep_ns_impl(nanoseconds: u64) -> i32 {
    let iters = (nanoseconds / 10).clamp(1, 1_000_000);
    let mut i = 0u64;
    while i < iters {
        core::hint::spin_loop();
        i += 1;
    }
    AbiStatus::Ok as i32
}

fn ksvc_klog_impl(_level: u32, msg_ptr: *const u8, msg_len: usize) -> i32 {
    if msg_ptr.is_null() || msg_len == 0 {
        return AbiStatus::NullPointer as i32;
    }
    let bounded = msg_len.min(512);
    let msg = unsafe { core::slice::from_raw_parts(msg_ptr, bounded) };
    let sctx = unsafe { &*SYNTH_CTX.0.get() };
    scan::emit_dynamic_serial(sctx.handoff.serial_addr_space, sctx.handoff.serial_base, msg);
    scan::emit_dynamic_serial(sctx.handoff.serial_addr_space, sctx.handoff.serial_base, b"\r\n");
    AbiStatus::Ok as i32
}

fn ksvc_register_subsystem_impl(kind: SubsystemKind, ops_ptr: *const c_void, ops_size: u32) -> i32 {
    if ops_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    match kind {
        SubsystemKind::Storage => {
            if (ops_size as usize) < core::mem::size_of::<BlockDeviceOps>() {
                return AbiStatus::StructSizeMismatch as i32;
            }
            let rc = unsafe { (&*ops_ptr.cast::<BlockDeviceOps>()).validate_abi() };
            if rc != AbiStatus::Ok as i32 {
                return rc;
            }
            SUBSYS_BLOCK_OPS.store(ops_ptr.cast_mut(), Ordering::Release);
            AbiStatus::Ok as i32
        }
        SubsystemKind::UsbHost => {
            if (ops_size as usize) < core::mem::size_of::<UsbHostOps>() {
                return AbiStatus::StructSizeMismatch as i32;
            }
            let rc = unsafe { (&*ops_ptr.cast::<UsbHostOps>()).validate_abi() };
            if rc != AbiStatus::Ok as i32 {
                return rc;
            }
            SUBSYS_USB_OPS.store(ops_ptr.cast_mut(), Ordering::Release);
            AbiStatus::Ok as i32
        }
        SubsystemKind::HidInput => {
            if (ops_size as usize) < core::mem::size_of::<HidInputOps>() {
                return AbiStatus::StructSizeMismatch as i32;
            }
            let rc = unsafe { (&*ops_ptr.cast::<HidInputOps>()).validate_abi() };
            if rc != AbiStatus::Ok as i32 {
                return rc;
            }
            SUBSYS_HID_OPS.store(ops_ptr.cast_mut(), Ordering::Release);
            AbiStatus::Ok as i32
        }
        SubsystemKind::Network => {
            if (ops_size as usize) < core::mem::size_of::<NetDeviceOps>() {
                return AbiStatus::StructSizeMismatch as i32;
            }
            let rc = unsafe { (&*ops_ptr.cast::<NetDeviceOps>()).validate_abi() };
            if rc != AbiStatus::Ok as i32 {
                return rc;
            }
            SUBSYS_NET_OPS.store(ops_ptr.cast_mut(), Ordering::Release);
            AbiStatus::Ok as i32
        }
        SubsystemKind::Audio => {
            if (ops_size as usize) < core::mem::size_of::<AudioDeviceOps>() {
                return AbiStatus::StructSizeMismatch as i32;
            }
            let rc = unsafe { (&*ops_ptr.cast::<AudioDeviceOps>()).validate_abi() };
            if rc != AbiStatus::Ok as i32 {
                return rc;
            }
            SUBSYS_AUDIO_OPS.store(ops_ptr.cast_mut(), Ordering::Release);
            AbiStatus::Ok as i32
        }
        SubsystemKind::Display => {
            if (ops_size as usize) < core::mem::size_of::<DisplayDeviceOps>() {
                return AbiStatus::StructSizeMismatch as i32;
            }
            let rc = unsafe { (&*ops_ptr.cast::<DisplayDeviceOps>()).validate_abi() };
            if rc != AbiStatus::Ok as i32 {
                return rc;
            }
            SUBSYS_DISPLAY_OPS.store(ops_ptr.cast_mut(), Ordering::Release);
            AbiStatus::Ok as i32
        }
        SubsystemKind::Power => {
            if (ops_size as usize) < core::mem::size_of::<PowerDeviceOps>() {
                return AbiStatus::StructSizeMismatch as i32;
            }
            let rc = unsafe { (&*ops_ptr.cast::<PowerDeviceOps>()).validate_abi() };
            if rc != AbiStatus::Ok as i32 {
                return rc;
            }
            SUBSYS_POWER_OPS.store(ops_ptr.cast_mut(), Ordering::Release);
            AbiStatus::Ok as i32
        }
    }
}

fn dispatch_power_ioctl(os_entry_addr: u64, req: &mut DevIoctlRequest) -> i32 {
    let abi_rc = req.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        req.result = abi_rc;
        return abi_rc;
    }
    let Some(action) = PowerAction::from_u32(req.action) else {
        req.result = AbiStatus::UnsupportedOp as i32;
        return req.result;
    };
    let target_state = action.target_state() as u32;
    req.target_state = target_state;

    if os_entry_addr != 0 {
        let mut os_req = OsAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: OsAbiOp::DevIoctl as u32,
            smp_cpu_count: 1,
            _pad: [0; 3],
            result: 0,
            afs24_generation: req.action,
            active_procs: req.flags,
            storage_cap: req.token,
            profile_ptr: core::ptr::null(),
            cache_ptr: core::ptr::null(),
            block_write_addr: (req as *mut DevIoctlRequest as usize) as u64,
            struct_size: core::mem::size_of::<OsAbiRequest>() as u32,
            _reserved: 0,
        };
        let os_fn: ModOsEntryFn = unsafe { core::mem::transmute(os_entry_addr) };
        let rc = os_fn(&mut os_req);
        req.result = rc;
        return rc;
    }

    let pwr_ptr = SUBSYS_POWER_OPS.load(Ordering::Acquire);
    if !pwr_ptr.is_null() {
        // SAFETY: Validated `PowerDeviceOps` registered via `SubsystemKind::Power`.
        let pwr = unsafe { &*pwr_ptr.cast::<PowerDeviceOps>() };
        let _ = (pwr.notify_drivers)(pwr.ctx, req.action, target_state);
        let rc = (pwr.trigger_power)(pwr.ctx, req.action, req.acpi_rsdp_or_dtb, req.flags);
        req.result = rc;
        return rc;
    }
    req.result = AbiStatus::UnsupportedOp as i32;
    req.result
}

#[no_mangle]
pub extern "C" fn abanto_loader_sys_dev_ioctl(req_ptr: *mut DevIoctlRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let sctx = unsafe { &*SYNTH_CTX.0.get() };
    // SAFETY: Caller passes valid mutable `DevIoctlRequest` across C ABI.
    dispatch_power_ioctl(sctx.os_entry_addr, unsafe { &mut *req_ptr })
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ksvc_alloc_dma(size: usize, align: usize, out_phys: *mut u64) -> *mut u8 {
    ksvc_alloc_dma_impl(size, align, out_phys)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ksvc_alloc_dma(size: usize, align: usize, out_phys: *mut u64) -> *mut u8 {
    ksvc_alloc_dma_impl(size, align, out_phys)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ksvc_free_dma(ptr: *mut u8, size: usize) -> i32 {
    ksvc_free_dma_impl(ptr, size)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ksvc_free_dma(ptr: *mut u8, size: usize) -> i32 {
    ksvc_free_dma_impl(ptr, size)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ksvc_map_mmio(token: *const CapabilityToken, out_virt: *mut u64) -> i32 {
    ksvc_map_mmio_impl(token, out_virt)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ksvc_map_mmio(token: *const CapabilityToken, out_virt: *mut u64) -> i32 {
    ksvc_map_mmio_impl(token, out_virt)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ksvc_register_irq(
    token: *const CapabilityToken,
    irq_vector: u32,
    handler: IrqHandlerFn,
    ctx: *mut c_void,
) -> i32 {
    ksvc_register_irq_impl(token, irq_vector, handler, ctx)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ksvc_register_irq(
    token: *const CapabilityToken,
    irq_vector: u32,
    handler: IrqHandlerFn,
    ctx: *mut c_void,
) -> i32 {
    ksvc_register_irq_impl(token, irq_vector, handler, ctx)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ksvc_sleep_ns(nanoseconds: u64) -> i32 {
    ksvc_sleep_ns_impl(nanoseconds)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ksvc_sleep_ns(nanoseconds: u64) -> i32 {
    ksvc_sleep_ns_impl(nanoseconds)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ksvc_klog(level: u32, msg_ptr: *const u8, msg_len: usize) -> i32 {
    ksvc_klog_impl(level, msg_ptr, msg_len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ksvc_klog(level: u32, msg_ptr: *const u8, msg_len: usize) -> i32 {
    ksvc_klog_impl(level, msg_ptr, msg_len)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn ksvc_register_subsystem(kind: SubsystemKind, ops_ptr: *const c_void, ops_size: u32) -> i32 {
    ksvc_register_subsystem_impl(kind, ops_ptr, ops_size)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn ksvc_register_subsystem(kind: SubsystemKind, ops_ptr: *const c_void, ops_size: u32) -> i32 {
    ksvc_register_subsystem_impl(kind, ops_ptr, ops_size)
}

static KSVC_VTABLE_READY: AtomicBool = AtomicBool::new(false);
static KSVC_VTABLE_STORAGE: StaticCell<KernelServiceVTable> = StaticCell(UnsafeCell::new(KernelServiceVTable {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<KernelServiceVTable>() as u32,
    alloc_dma: ksvc_dummy_alloc_dma,
    free_dma: ksvc_dummy_free_dma,
    map_mmio: ksvc_dummy_map_mmio,
    register_irq: ksvc_dummy_register_irq,
    sleep_ns: ksvc_dummy_sleep_ns,
    klog: ksvc_dummy_klog,
    register_subsystem: ksvc_dummy_register_subsystem,
    _reserved: [0; 4],
}));

extern "C" fn ksvc_dummy_alloc_dma(_size: usize, _align: usize, out_phys: *mut u64) -> *mut u8 {
    if !out_phys.is_null() {
        unsafe { *out_phys = 0 };
    }
    core::ptr::null_mut()
}
extern "C" fn ksvc_dummy_free_dma(_ptr: *mut u8, _size: usize) -> i32 { AbiStatus::UnsupportedOp as i32 }
extern "C" fn ksvc_dummy_map_mmio(_token: *const CapabilityToken, _out_virt: *mut u64) -> i32 { AbiStatus::UnsupportedOp as i32 }
extern "C" fn ksvc_dummy_register_irq(_t: *const CapabilityToken, _v: u32, _h: IrqHandlerFn, _c: *mut c_void) -> i32 { AbiStatus::UnsupportedOp as i32 }
extern "C" fn ksvc_dummy_sleep_ns(_ns: u64) -> i32 { AbiStatus::UnsupportedOp as i32 }
extern "C" fn ksvc_dummy_klog(_lvl: u32, _ptr: *const u8, _len: usize) -> i32 { AbiStatus::UnsupportedOp as i32 }
extern "C" fn ksvc_dummy_register_subsystem(_k: SubsystemKind, _ops: *const c_void, _sz: u32) -> i32 { AbiStatus::UnsupportedOp as i32 }

fn ensure_ksvc_vtable() -> *const KernelServiceVTable {
    if !KSVC_VTABLE_READY.swap(true, Ordering::AcqRel) {
        let vt = unsafe { &mut *KSVC_VTABLE_STORAGE.0.get() };
        *vt = KernelServiceVTable {
            abi_version: ABANTO_ABI_VERSION,
            struct_size: core::mem::size_of::<KernelServiceVTable>() as u32,
            alloc_dma: unsafe { core::mem::transmute(ksvc_alloc_dma as usize) },
            free_dma: unsafe { core::mem::transmute(ksvc_free_dma as usize) },
            map_mmio: unsafe { core::mem::transmute(ksvc_map_mmio as usize) },
            register_irq: unsafe { core::mem::transmute(ksvc_register_irq as usize) },
            sleep_ns: unsafe { core::mem::transmute(ksvc_sleep_ns as usize) },
            klog: unsafe { core::mem::transmute(ksvc_klog as usize) },
            register_subsystem: unsafe { core::mem::transmute(ksvc_register_subsystem as usize) },
            _reserved: [UEFI_RESET_SYSTEM_PTR.load(Ordering::Acquire), 0, 0, 0],
        };
    } else {
        let vt = unsafe { &mut *KSVC_VTABLE_STORAGE.0.get() };
        let reset_fn = UEFI_RESET_SYSTEM_PTR.load(Ordering::Acquire);
        if vt._reserved[0] == 0 && reset_fn != 0 {
            vt._reserved[0] = reset_fn;
        }
    }
    KSVC_VTABLE_STORAGE.0.get() as *const KernelServiceVTable
}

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
// Cross-Module Driver Block Bridge (OS -> Bootloader -> BlockDeviceOps / .adm)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn block_read_bridge(tok: *const CapabilityToken, lba: u64, buf: *mut u8, len: usize) -> i32 {
    block_read_bridge_impl(tok, lba, buf, len)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn block_read_bridge(tok: *const CapabilityToken, lba: u64, buf: *mut u8, len: usize) -> i32 {
    block_read_bridge_impl(tok, lba, buf, len)
}

fn block_read_bridge_impl(tok: *const CapabilityToken, lba: u64, buf: *mut u8, len: usize) -> i32 {
    if tok.is_null() || buf.is_null() || len == 0 {
        return -1;
    }
    if PERIPH_QUARANTINED[PERIPH_STORAGE].load(Ordering::Acquire) {
        return -3;
    }
    let t0 = boot_counter_now();
    let blk_ptr = SUBSYS_BLOCK_OPS.load(Ordering::Acquire).cast::<BlockDeviceOps>();
    if !blk_ptr.is_null() {
        let ops = unsafe { &*blk_ptr };
        if ops.validate_abi() == AbiStatus::Ok as i32 {
            let sectors = ((len + 511) / 512).max(1) as u32;
            let read_fn: SysvBlockReadSectorsFn = unsafe { core::mem::transmute(ops.read_sectors as usize) };
            let rc = read_fn(ops.ctx, lba, sectors, buf, len);
            if elapsed_over_budget(t0, 50) {
                PERIPH_QUARANTINED[PERIPH_STORAGE].store(true, Ordering::Release);
            }
            if rc >= 0 {
                return rc;
            }
            PERIPH_QUARANTINED[PERIPH_STORAGE].store(true, Ordering::Release);
        }
    }
    -2
}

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
    if PERIPH_QUARANTINED[PERIPH_STORAGE].load(Ordering::Acquire) {
        return -3;
    }
    let t0 = boot_counter_now();
    let blk_ptr = SUBSYS_BLOCK_OPS.load(Ordering::Acquire).cast::<BlockDeviceOps>();
    if !blk_ptr.is_null() {
        let ops = unsafe { &*blk_ptr };
        if ops.validate_abi() == AbiStatus::Ok as i32 {
            let sectors = ((len + 511) / 512).max(1) as u32;
            let write_fn: SysvBlockWriteSectorsFn = unsafe { core::mem::transmute(ops.write_sectors as usize) };
            let rc = write_fn(ops.ctx, lba, sectors, buf, len);
            if elapsed_over_budget(t0, 50) {
                PERIPH_QUARANTINED[PERIPH_STORAGE].store(true, Ordering::Release);
            }
            if rc >= 0 {
                return rc;
            }
            PERIPH_QUARANTINED[PERIPH_STORAGE].store(true, Ordering::Release);
        }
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
        struct_size: core::mem::size_of::<DriverAbiRequest>() as u32,
        _reserved: 0,
        live_registry_ptr: live_registry_ptr(),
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum MmuAttr {
    NormalWb,
    FramebufferNc,
    MmioDevice,
}

struct PtBumpAlloc {
    base: u64,
    size: u64,
    used: u64,
}

impl PtBumpAlloc {
    #[inline]
    fn from_pool() -> Option<Self> {
        let base = MMU_PT_POOL_BASE.load(Ordering::Acquire);
        let size = MMU_PT_POOL_SIZE.load(Ordering::Acquire);
        if base == 0 || size < 4096 || (base & 0xFFF) != 0 {
            return None;
        }
        Some(Self { base, size, used: 0 })
    }

    #[inline]
    fn alloc_page(&mut self) -> Option<u64> {
        let next = self.used.checked_add(4096)?;
        if next > self.size {
            return None;
        }
        let addr = self.base.saturating_add(self.used);
        self.used = next;
        // SAFETY: Pool was allocated as RW `EFI_LOADER_DATA` before ExitBootServices.
        unsafe { write_bytes(addr as *mut u8, 0, 4096) };
        Some(addr)
    }
}

#[derive(Clone, Copy)]
struct MmuMapEntry {
    base: u64,
    size: u64,
    attr: MmuAttr,
}

const MAX_MMU_ENTRIES: usize = 256;

fn push_mmu_entry(out: &mut [MmuMapEntry; MAX_MMU_ENTRIES], cnt: &mut usize, base: u64, size: u64, attr: MmuAttr) {
    if size == 0 {
        return;
    }
    let aligned_base = base & !0xFFF;
    let end = base.saturating_add(size).saturating_add(0xFFF) & !0xFFF;
    if end <= aligned_base {
        return;
    }
    let aligned_size = end - aligned_base;
    if *cnt < MAX_MMU_ENTRIES {
        out[*cnt] = MmuMapEntry {
            base: aligned_base,
            size: aligned_size,
            attr,
        };
        *cnt += 1;
    }
}

/// Collects all UEFI memory map regions, exact GOP framebuffer (NC/WC), discovered MMIO BARs
/// from `LiveDeviceRegistry`, ECAM/INTC/timer/serial/firmware windows, critical executable ranges,
/// and the active stack window. Ordering places FB/MMIO entries *after* generic RAM regions so
/// non-cacheable / device attributes strictly override WB on every page table entry.
fn collect_mmu_map_entries(ctx: &SynthRuntimeCtx, cur_sp: u64, out: &mut [MmuMapEntry; MAX_MMU_ENTRIES]) -> usize {
    let mut cnt = 0usize;

    // 1. All UEFI memory map regions
    let mut r = 0usize;
    let rcnt = ctx.handoff.region_count.min(ctx.handoff.regions.len());
    while r < rcnt {
        let reg = ctx.handoff.regions[r];
        let attr = if reg.kind == 2 { MmuAttr::MmioDevice } else { MmuAttr::NormalWb };
        push_mmu_entry(out, &mut cnt, reg.base, reg.length, attr);
        r += 1;
    }

    // 2. All critical ranges (loader image, LiveDeviceRegistry, relocated modules, AKNC9, PT pool)
    // SAFETY: Single-core bootstrap read after ExitBootServices.
    let crit_cnt = unsafe { (*CRITICAL_MAP_COUNT.0.get()).min(MAX_CRITICAL_RANGES) };
    let crit = unsafe { *CRITICAL_MAP_RANGES.0.get() };
    let mut c = 0usize;
    while c < crit_cnt {
        push_mmu_entry(out, &mut cnt, crit[c].base, crit[c].size, MmuAttr::NormalWb);
        c += 1;
    }

    // 3. Active stack window (cur_sp - 256 KiB .. cur_sp + 256 KiB)
    if cur_sp != 0 {
        let sp_base = cur_sp.saturating_sub(256 * 1024);
        push_mmu_entry(out, &mut cnt, sp_base, 512 * 1024, MmuAttr::NormalWb);
    }

    // 4. Firmware tables (RSDP, DTB)
    if ctx.handoff.rsdp_phys != 0 {
        push_mmu_entry(out, &mut cnt, ctx.handoff.rsdp_phys, 64 * 1024, MmuAttr::NormalWb);
    }
    if ctx.handoff.dtb_phys != 0 {
        push_mmu_entry(out, &mut cnt, ctx.handoff.dtb_phys, 256 * 1024, MmuAttr::NormalWb);
    }

    // 5. GOP framebuffer explicitly mapped Non-Cacheable / Write-Combining
    if ctx.handoff.fb.phys_addr != 0 && ctx.handoff.fb.size_bytes != 0 {
        push_mmu_entry(
            out,
            &mut cnt,
            ctx.handoff.fb.phys_addr,
            ctx.handoff.fb.size_bytes,
            MmuAttr::FramebufferNc,
        );
    }

    // 6. Discovered MMIO BARs from LiveDeviceRegistry (LDR2)
    let reg_ptr = live_registry_ptr();
    if !reg_ptr.is_null() {
        // SAFETY: Sealed read-only LiveDeviceRegistry allocated in EFI_LOADER_DATA.
        let reg = unsafe { &*reg_ptr };
        let slots = reg.slots_slice();
        let mut s = 0usize;
        while s < slots.len() {
            let slot = &slots[s];
            if slot.lifecycle != DeviceLifecycleState::Empty
                && slot.lifecycle != DeviceLifecycleState::Quarantined
            {
                let mut b = 0usize;
                while b < slot.bars.len() {
                    let bar = slot.bars[b];
                    if bar.active != 0 && bar.is_io == 0 && bar.phys_addr != 0 && bar.size != 0 {
                        let clamped = bar.size.min(256 * 1024 * 1024);
                        push_mmu_entry(out, &mut cnt, bar.phys_addr, clamped, MmuAttr::MmioDevice);
                    }
                    b += 1;
                }
            }
            s += 1;
        }
    }

    // 7. PCIe ECAM windows, INTC, timer, and serial MMIO apertures
    let seg_cnt = (ctx.profile.segment_count as usize).min(ctx.profile.segments.len());
    let mut si = 0usize;
    while si < seg_cnt {
        let seg = ctx.profile.segments[si];
        if seg.ecam_base != 0 {
            let buses = (seg.end_bus.saturating_sub(seg.start_bus) as u64).saturating_add(1).min(256);
            push_mmu_entry(out, &mut cnt, seg.ecam_base, buses * 1024 * 1024, MmuAttr::MmioDevice);
        }
        si += 1;
    }
    if ctx.profile.intc_base != 0 {
        push_mmu_entry(out, &mut cnt, ctx.profile.intc_base, 1024 * 1024, MmuAttr::MmioDevice);
    }
    if ctx.profile.timer_base != 0 {
        push_mmu_entry(out, &mut cnt, ctx.profile.timer_base, 64 * 1024, MmuAttr::MmioDevice);
    }
    if ctx.handoff.serial_base != 0 {
        push_mmu_entry(out, &mut cnt, ctx.handoff.serial_base, 4096, MmuAttr::MmioDevice);
    }

    cnt
}

#[cfg(target_arch = "x86_64")]
fn x86_pte_flags(attr: MmuAttr) -> u64 {
    match attr {
        MmuAttr::NormalWb => 0x003,      // Present | RW (WB)
        MmuAttr::FramebufferNc => 0x01B, // Present | RW | PWT | PCD (NC/WC-safe)
        MmuAttr::MmioDevice => 0x01B,    // Present | RW | PWT | PCD (Uncached Device)
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn x86_get_or_alloc_tbl(alloc: &mut PtBumpAlloc, entry_ptr: *mut u64, phys_mask: u64) -> Option<*mut u64> {
    let cur = unsafe { *entry_ptr };
    if (cur & 1) != 0 && (cur & 0x80) == 0 {
        return Some((cur & phys_mask) as *mut u64);
    }
    let page = alloc.alloc_page()?;
    unsafe { *entry_ptr = (page & phys_mask) | 0x03 };
    Some(page as *mut u64)
}

#[cfg(target_arch = "x86_64")]
unsafe fn x86_split_pd_2m(alloc: &mut PtBumpAlloc, pd_entry_ptr: *mut u64, phys_mask: u64) -> Option<*mut u64> {
    let cur = unsafe { *pd_entry_ptr };
    if (cur & 1) != 0 && (cur & 0x80) == 0 {
        return Some((cur & phys_mask) as *mut u64);
    }
    let pt_phys = alloc.alloc_page()?;
    let pt_ptr = pt_phys as *mut u64;
    if (cur & 1) != 0 && (cur & 0x80) != 0 {
        let old_base = cur & phys_mask & !0x1F_FFFF;
        let old_flags = cur & 0x01F; // preserve P|RW|US|PWT|PCD
        let mut i = 0usize;
        while i < 512 {
            unsafe { *pt_ptr.add(i) = old_base.saturating_add((i as u64) * 4096) | old_flags };
            i += 1;
        }
    }
    unsafe { *pd_entry_ptr = (pt_phys & phys_mask) | 0x03 };
    Some(pt_ptr)
}

#[cfg(target_arch = "x86_64")]
unsafe fn x86_map_4k(
    alloc: &mut PtBumpAlloc,
    root: *mut u64,
    la57: bool,
    virt: u64,
    phys: u64,
    flags: u64,
    phys_mask: u64,
) -> bool {
    let pml4 = if la57 {
        let i5 = ((virt >> 48) & 0x1FF) as usize;
        let Some(next) = (unsafe { x86_get_or_alloc_tbl(alloc, root.add(i5), phys_mask) }) else { return false };
        next
    } else {
        root
    };
    let i4 = ((virt >> 39) & 0x1FF) as usize;
    let i3 = ((virt >> 30) & 0x1FF) as usize;
    let i2 = ((virt >> 21) & 0x1FF) as usize;
    let i1 = ((virt >> 12) & 0x1FF) as usize;
    let Some(pdpt) = (unsafe { x86_get_or_alloc_tbl(alloc, pml4.add(i4), phys_mask) }) else { return false };
    let Some(pd) = (unsafe { x86_get_or_alloc_tbl(alloc, pdpt.add(i3), phys_mask) }) else { return false };
    let Some(pt) = (unsafe { x86_split_pd_2m(alloc, pd.add(i2), phys_mask) }) else { return false };
    unsafe { *pt.add(i1) = (phys & phys_mask) | flags };
    true
}

#[cfg(target_arch = "x86_64")]
unsafe fn x86_map_2m(
    alloc: &mut PtBumpAlloc,
    root: *mut u64,
    la57: bool,
    virt: u64,
    phys: u64,
    flags: u64,
    phys_mask: u64,
) -> bool {
    let pml4 = if la57 {
        let i5 = ((virt >> 48) & 0x1FF) as usize;
        let Some(next) = (unsafe { x86_get_or_alloc_tbl(alloc, root.add(i5), phys_mask) }) else { return false };
        next
    } else {
        root
    };
    let i4 = ((virt >> 39) & 0x1FF) as usize;
    let i3 = ((virt >> 30) & 0x1FF) as usize;
    let i2 = ((virt >> 21) & 0x1FF) as usize;
    let Some(pdpt) = (unsafe { x86_get_or_alloc_tbl(alloc, pml4.add(i4), phys_mask) }) else { return false };
    let Some(pd) = (unsafe { x86_get_or_alloc_tbl(alloc, pdpt.add(i3), phys_mask) }) else { return false };
    let pd_ent = unsafe { *pd.add(i2) };
    if (pd_ent & 1) != 0 && (pd_ent & 0x80) == 0 {
        let pt = (pd_ent & phys_mask) as *mut u64;
        let mut i = 0usize;
        while i < 512 {
            unsafe { *pt.add(i) = (phys & phys_mask).saturating_add((i as u64) * 4096) | flags };
            i += 1;
        }
    } else {
        unsafe { *pd.add(i2) = (phys & phys_mask & !0x1F_FFFF) | flags | 0x80 };
    }
    true
}

#[cfg(target_arch = "x86_64")]
unsafe fn x86_walk_valid(root: *const u64, la57: bool, virt: u64, phys_mask: u64) -> bool {
    let pml4 = if la57 {
        let i5 = ((virt >> 48) & 0x1FF) as usize;
        let e5 = unsafe { *root.add(i5) };
        if (e5 & 1) == 0 { return false; }
        (e5 & phys_mask) as *const u64
    } else {
        root
    };
    let i4 = ((virt >> 39) & 0x1FF) as usize;
    let e4 = unsafe { *pml4.add(i4) };
    if (e4 & 1) == 0 { return false; }
    let pdpt = (e4 & phys_mask) as *const u64;
    let i3 = ((virt >> 30) & 0x1FF) as usize;
    let e3 = unsafe { *pdpt.add(i3) };
    if (e3 & 1) == 0 { return false; }
    if (e3 & 0x80) != 0 { return true; }
    let pd = (e3 & phys_mask) as *const u64;
    let i2 = ((virt >> 21) & 0x1FF) as usize;
    let e2 = unsafe { *pd.add(i2) };
    if (e2 & 1) == 0 { return false; }
    if (e2 & 0x80) != 0 { return true; }
    let pt = (e2 & phys_mask) as *const u64;
    let i1 = ((virt >> 12) & 0x1FF) as usize;
    let e1 = unsafe { *pt.add(i1) };
    (e1 & 1) != 0
}

#[cfg(target_arch = "x86_64")]
unsafe fn x86_install_universal_mmu(ctx: &SynthRuntimeCtx, caps: X86CpuCaps) -> bool {
    let cr4: u64;
    unsafe {
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    // Dynamically support both 4-level paging (PML4) and 5-level paging (CR4.LA57 / PML5).
    let la57 = (cr4 & (1 << 12)) != 0;
    let hhdm_offset = if la57 { HHDM_OFFSET_57 } else { HHDM_OFFSET_48 };
    let max_phys = if la57 {
        1u64 << caps.phys_bits.min(52)
    } else {
        1u64 << caps.phys_bits.min(46)
    };

    let Some(mut alloc) = PtBumpAlloc::from_pool() else { return false };
    let Some(root_phys) = alloc.alloc_page() else { return false };
    let root = root_phys as *mut u64;
    let phys_mask = if caps.phys_bits >= 52 {
        0x000F_FFFF_FFFF_F000
    } else {
        ((1u64 << caps.phys_bits) - 1) & !0xFFF
    };

    let cur_rsp: u64;
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) cur_rsp, options(nomem, nostack, preserves_flags));
    }
    let mut entries = [MmuMapEntry { base: 0, size: 0, attr: MmuAttr::NormalWb }; MAX_MMU_ENTRIES];
    let cnt = collect_mmu_map_entries(ctx, cur_rsp, &mut entries);

    let mut idx = 0usize;
    while idx < cnt {
        let e = entries[idx];
        let mut p = e.base;
        let end = e.base.saturating_add(e.size).min(max_phys);
        let flags = x86_pte_flags(e.attr);
        while p < end {
            let rem = end - p;
            let use_2m = e.attr == MmuAttr::NormalWb && (p & 0x1F_FFFF) == 0 && rem >= 0x20_0000;
            let step = if use_2m { 0x20_0000 } else { 0x1000 };
            let ok_id = if use_2m {
                unsafe { x86_map_2m(&mut alloc, root, la57, p, p, flags, phys_mask) }
            } else {
                unsafe { x86_map_4k(&mut alloc, root, la57, p, p, flags, phys_mask) }
            };
            let hhdm_va = hhdm_offset.saturating_add(p);
            let ok_hh = if use_2m {
                unsafe { x86_map_2m(&mut alloc, root, la57, hhdm_va, p, flags, phys_mask) }
            } else {
                unsafe { x86_map_4k(&mut alloc, root, la57, hhdm_va, p, flags, phys_mask) }
            };
            if !ok_id || !ok_hh {
                return false;
            }
            p = p.saturating_add(step);
        }
        idx += 1;
    }

    // Safety invariant: verify EVERY critical runtime address walks valid before loading CR3.
    let checks: [u64; 8] = [
        op_init_mmu_impl as usize as u64,
        cur_rsp,
        ctx as *const SynthRuntimeCtx as u64,
        live_registry_ptr() as u64,
        ctx.handoff.fb.phys_addr,
        ctx.gui_entry_addr,
        ctx.os_entry_addr,
        hhdm_offset.saturating_add(ctx as *const SynthRuntimeCtx as u64),
    ];
    let mut ci = 0usize;
    while ci < checks.len() {
        let addr = checks[ci];
        if addr != 0 && !unsafe { x86_walk_valid(root, la57, addr, phys_mask) } {
            return false;
        }
        ci += 1;
    }

    unsafe {
        core::arch::asm!(
            "mfence",
            "mov cr3, {}",
            "mfence",
            in(reg) root_phys,
            options(nostack, preserves_flags),
        );
    }
    MMU_PAGE_TABLE_ROOT.store(root_phys, Ordering::Release);
    MMU_HHDM_ROOT.store(root_phys, Ordering::Release);
    MMU_HHDM_OFFSET.store(hhdm_offset, Ordering::Release);
    MMU_HHDM_ACTIVE.store(true, Ordering::Release);
    true
}

#[cfg(target_arch = "aarch64")]
fn aa64_attr_bits(attr: MmuAttr, is_page: bool) -> u64 {
    let type_bit = if is_page { 0x3u64 } else { 0x1u64 }; // L3 page = 0b11, L2 block = 0b01
    let af_sh = (1u64 << 10) | (3u64 << 8); // AF=1, Inner Shareable
    match attr {
        MmuAttr::NormalWb => type_bit | af_sh | (0u64 << 2),
        MmuAttr::FramebufferNc => type_bit | af_sh | (1u64 << 2) | (1u64 << 54), // Normal-NC, UXN
        MmuAttr::MmioDevice => type_bit | af_sh | (2u64 << 2) | (1u64 << 54) | (1u64 << 53), // Device-nGnRE, UXN|PXN
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn aa64_get_or_alloc_tbl(alloc: &mut PtBumpAlloc, ent_ptr: *mut u64) -> Option<*mut u64> {
    const OA_MASK: u64 = 0x0000_FFFF_FFFF_F000;
    let cur = unsafe { *ent_ptr };
    if (cur & 0x3) == 0x3 {
        return Some((cur & OA_MASK) as *mut u64);
    }
    let page = alloc.alloc_page()?;
    unsafe { *ent_ptr = (page & OA_MASK) | 0x3 };
    Some(page as *mut u64)
}

#[cfg(target_arch = "aarch64")]
unsafe fn aa64_split_l2_block(alloc: &mut PtBumpAlloc, l2_ent_ptr: *mut u64) -> Option<*mut u64> {
    const OA_MASK: u64 = 0x0000_FFFF_FFFF_F000;
    let cur = unsafe { *l2_ent_ptr };
    if (cur & 0x3) == 0x3 {
        return Some((cur & OA_MASK) as *mut u64);
    }
    let l3_phys = alloc.alloc_page()?;
    let l3_ptr = l3_phys as *mut u64;
    if (cur & 0x3) == 0x1 {
        let old_base = cur & OA_MASK & !0x1F_FFFF;
        let old_attrs = (cur & !OA_MASK) | 0x3; // promote L2 block (0b01) to L3 page (0b11)
        let mut i = 0usize;
        while i < 512 {
            unsafe { *l3_ptr.add(i) = old_base.saturating_add((i as u64) * 4096) | old_attrs };
            i += 1;
        }
    }
    unsafe { *l2_ent_ptr = (l3_phys & OA_MASK) | 0x3 };
    Some(l3_ptr)
}

#[cfg(target_arch = "aarch64")]
unsafe fn aa64_map_4k(alloc: &mut PtBumpAlloc, root: *mut u64, va: u64, pa: u64, attr: MmuAttr) -> bool {
    const OA_MASK: u64 = 0x0000_FFFF_FFFF_F000;
    let i0 = ((va >> 39) & 0x1FF) as usize;
    let i1 = ((va >> 30) & 0x1FF) as usize;
    let i2 = ((va >> 21) & 0x1FF) as usize;
    let i3 = ((va >> 12) & 0x1FF) as usize;
    let Some(l1) = (unsafe { aa64_get_or_alloc_tbl(alloc, root.add(i0)) }) else { return false };
    let Some(l2) = (unsafe { aa64_get_or_alloc_tbl(alloc, l1.add(i1)) }) else { return false };
    let Some(l3) = (unsafe { aa64_split_l2_block(alloc, l2.add(i2)) }) else { return false };
    unsafe { *l3.add(i3) = (pa & OA_MASK) | aa64_attr_bits(attr, true) };
    true
}

#[cfg(target_arch = "aarch64")]
unsafe fn aa64_map_2m(alloc: &mut PtBumpAlloc, root: *mut u64, va: u64, pa: u64, attr: MmuAttr) -> bool {
    const OA_MASK: u64 = 0x0000_FFFF_FFFF_F000;
    let i0 = ((va >> 39) & 0x1FF) as usize;
    let i1 = ((va >> 30) & 0x1FF) as usize;
    let i2 = ((va >> 21) & 0x1FF) as usize;
    let Some(l1) = (unsafe { aa64_get_or_alloc_tbl(alloc, root.add(i0)) }) else { return false };
    let Some(l2) = (unsafe { aa64_get_or_alloc_tbl(alloc, l1.add(i1)) }) else { return false };
    let cur = unsafe { *l2.add(i2) };
    if (cur & 0x3) == 0x3 {
        let l3 = (cur & OA_MASK) as *mut u64;
        let attrs = aa64_attr_bits(attr, true);
        let mut i = 0usize;
        while i < 512 {
            unsafe { *l3.add(i) = (pa & OA_MASK).saturating_add((i as u64) * 4096) | attrs };
            i += 1;
        }
    } else {
        unsafe { *l2.add(i2) = (pa & OA_MASK & !0x1F_FFFF) | aa64_attr_bits(attr, false) };
    }
    true
}

#[cfg(target_arch = "aarch64")]
unsafe fn aa64_walk_valid(root: *const u64, va: u64) -> bool {
    const OA_MASK: u64 = 0x0000_FFFF_FFFF_F000;
    let e0 = unsafe { *root.add(((va >> 39) & 0x1FF) as usize) };
    if (e0 & 0x3) != 0x3 { return false; }
    let l1 = (e0 & OA_MASK) as *const u64;
    let e1 = unsafe { *l1.add(((va >> 30) & 0x1FF) as usize) };
    if (e1 & 0x1) == 0 { return false; }
    if (e1 & 0x3) == 0x1 { return true; }
    let l2 = (e1 & OA_MASK) as *const u64;
    let e2 = unsafe { *l2.add(((va >> 21) & 0x1FF) as usize) };
    if (e2 & 0x1) == 0 { return false; }
    if (e2 & 0x3) == 0x1 { return true; }
    let l3 = (e2 & OA_MASK) as *const u64;
    let e3 = unsafe { *l3.add(((va >> 12) & 0x1FF) as usize) };
    (e3 & 0x3) == 0x3
}

#[cfg(target_arch = "aarch64")]
unsafe fn aa64_install_universal_mmu(ctx: &SynthRuntimeCtx, cur_el: u64) -> bool {
    if cur_el != 1 && cur_el != 2 {
        return false;
    }
    let mmfr0: u64;
    unsafe {
        core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) mmfr0, options(nomem, nostack, preserves_flags));
    }
    let tgran4 = (mmfr0 >> 28) & 0xF;
    if tgran4 != 0 && tgran4 != 1 {
        return false;
    }
    let parange = (mmfr0 & 0xF).min(5);

    let Some(mut alloc) = PtBumpAlloc::from_pool() else { return false };
    let Some(ttbr0_phys) = alloc.alloc_page() else { return false };
    let ttbr1_phys = if cur_el == 1 {
        let Some(p) = alloc.alloc_page() else { return false };
        p
    } else {
        0
    };
    let ttbr0 = ttbr0_phys as *mut u64;
    let ttbr1 = ttbr1_phys as *mut u64;

    let cur_sp: u64;
    unsafe {
        core::arch::asm!("mov {}, sp", out(reg) cur_sp, options(nomem, nostack, preserves_flags));
    }
    let mut entries = [MmuMapEntry { base: 0, size: 0, attr: MmuAttr::NormalWb }; MAX_MMU_ENTRIES];
    let cnt = collect_mmu_map_entries(ctx, cur_sp, &mut entries);
    let max_pa: u64 = 1u64 << 46;

    let mut idx = 0usize;
    while idx < cnt {
        let e = entries[idx];
        let mut p = e.base;
        let end = e.base.saturating_add(e.size).min(max_pa);
        while p < end {
            let rem = end - p;
            let use_2m = e.attr == MmuAttr::NormalWb && (p & 0x1F_FFFF) == 0 && rem >= 0x20_0000;
            let step = if use_2m { 0x20_0000 } else { 0x1000 };
            let ok0 = if use_2m {
                unsafe { aa64_map_2m(&mut alloc, ttbr0, p, p, e.attr) }
            } else {
                unsafe { aa64_map_4k(&mut alloc, ttbr0, p, p, e.attr) }
            };
            let ok1 = if cur_el == 1 {
                let hh_va = HHDM_OFFSET_48.saturating_add(p);
                if use_2m {
                    unsafe { aa64_map_2m(&mut alloc, ttbr1, hh_va, p, e.attr) }
                } else {
                    unsafe { aa64_map_4k(&mut alloc, ttbr1, hh_va, p, e.attr) }
                }
            } else {
                true
            };
            if !ok0 || !ok1 {
                return false;
            }
            p = p.saturating_add(step);
        }
        idx += 1;
    }

    let checks0: [u64; 7] = [
        op_init_mmu_impl as usize as u64,
        cur_sp,
        ctx as *const SynthRuntimeCtx as u64,
        live_registry_ptr() as u64,
        ctx.handoff.fb.phys_addr,
        ctx.gui_entry_addr,
        ctx.os_entry_addr,
    ];
    let mut ci = 0usize;
    while ci < checks0.len() {
        let addr = checks0[ci];
        if addr != 0 && !unsafe { aa64_walk_valid(ttbr0, addr) } {
            return false;
        }
        ci += 1;
    }

    // Attr0=Normal-WB (0xFF), Attr1=Normal-NC (0x44 for FB), Attr2=Device-nGnRE (0x04 for MMIO)
    let mair: u64 = 0x0000_0000_0004_44FF;
    if cur_el == 2 {
        // Configure HCR_EL2 (RW=1 for AArch64 EL1) and install stage-1 EL2 tables via TTBR0_EL2.
        let tcr_el2: u64 = 16u64
            | (1u64 << 8)
            | (1u64 << 10)
            | (3u64 << 12)
            | (parange << 16)
            | (1u64 << 23)
            | (1u64 << 31);
        unsafe {
            let hcr: u64;
            core::arch::asm!("mrs {}, hcr_el2", out(reg) hcr, options(nomem, nostack, preserves_flags));
            let new_hcr = hcr | (1u64 << 31); // RW=1 (AArch64 EL1)
            core::arch::asm!(
                "dsb ishst",
                "msr hcr_el2, {hcr}",
                "msr mair_el2, {mair}",
                "msr tcr_el2, {tcr}",
                "msr ttbr0_el2, {t0}",
                "isb",
                "tlbi alle2",
                "dsb ish",
                "isb",
                hcr = in(reg) new_hcr,
                mair = in(reg) mair,
                tcr = in(reg) tcr_el2,
                t0 = in(reg) ttbr0_phys,
                options(nostack, preserves_flags),
            );
        }
        MMU_PAGE_TABLE_ROOT.store(ttbr0_phys, Ordering::Release);
        MMU_HHDM_ROOT.store(0, Ordering::Release);
        MMU_HHDM_OFFSET.store(0, Ordering::Release);
        MMU_HHDM_ACTIVE.store(false, Ordering::Release);
        return true;
    }

    let ctx_hh = HHDM_OFFSET_48.saturating_add(ctx as *const SynthRuntimeCtx as u64);
    if !unsafe { aa64_walk_valid(ttbr1, ctx_hh) } {
        return false;
    }
    let tcr: u64 = 16u64
        | (1u64 << 8)
        | (1u64 << 10)
        | (3u64 << 12)
        | (16u64 << 16)
        | (1u64 << 24)
        | (1u64 << 26)
        | (3u64 << 28)
        | (2u64 << 30)
        | (parange << 32);

    unsafe {
        core::arch::asm!(
            "dsb ishst",
            "msr mair_el1, {mair}",
            "msr tcr_el1, {tcr}",
            "msr ttbr0_el1, {t0}",
            "msr ttbr1_el1, {t1}",
            "isb",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            mair = in(reg) mair,
            tcr = in(reg) tcr,
            t0 = in(reg) ttbr0_phys,
            t1 = in(reg) ttbr1_phys,
            options(nostack, preserves_flags),
        );
    }
    MMU_PAGE_TABLE_ROOT.store(ttbr0_phys, Ordering::Release);
    MMU_HHDM_ROOT.store(ttbr1_phys, Ordering::Release);
    MMU_HHDM_OFFSET.store(HHDM_OFFSET_48, Ordering::Release);
    MMU_HHDM_ACTIVE.store(true, Ordering::Release);
    true
}

#[cfg(target_arch = "riscv64")]
unsafe fn rv_get_or_alloc_tbl(alloc: &mut PtBumpAlloc, ent_ptr: *mut u64) -> Option<*mut u64> {
    let cur = unsafe { *ent_ptr };
    if (cur & 1) != 0 && (cur & 0x0E) == 0 {
        return Some((((cur >> 10) & 0x0FFF_FFFF_FFFF) << 12) as *mut u64);
    }
    let page = alloc.alloc_page()?;
    unsafe { *ent_ptr = ((page >> 12) << 10) | 1 };
    Some(page as *mut u64)
}

#[cfg(target_arch = "riscv64")]
unsafe fn rv_split_2m(alloc: &mut PtBumpAlloc, l1_ent_ptr: *mut u64) -> Option<*mut u64> {
    let cur = unsafe { *l1_ent_ptr };
    if (cur & 1) != 0 && (cur & 0x0E) == 0 {
        return Some((((cur >> 10) & 0x0FFF_FFFF_FFFF) << 12) as *mut u64);
    }
    let l0_phys = alloc.alloc_page()?;
    let l0_ptr = l0_phys as *mut u64;
    if (cur & 1) != 0 && (cur & 0x0E) != 0 {
        let old_base = (((cur >> 10) & 0x0FFF_FFFF_FFFF) << 12) & !0x1F_FFFF;
        let old_flags = cur & 0xFF;
        let mut i = 0usize;
        while i < 512 {
            let pa = old_base.saturating_add((i as u64) * 4096);
            unsafe { *l0_ptr.add(i) = ((pa >> 12) << 10) | old_flags };
            i += 1;
        }
    }
    unsafe { *l1_ent_ptr = ((l0_phys >> 12) << 10) | 1 };
    Some(l0_ptr)
}

#[cfg(target_arch = "riscv64")]
unsafe fn rv_map(
    alloc: &mut PtBumpAlloc,
    root: *mut u64,
    levels: u8, // 3 = Sv39, 4 = Sv48, 5 = Sv57
    va: u64,
    pa: u64,
    attr: MmuAttr,
    use_2m: bool,
) -> bool {
    let flags: u64 = match attr {
        MmuAttr::NormalWb => 0xCF, // V|R|W|X|A|D
        MmuAttr::FramebufferNc | MmuAttr::MmioDevice => 0xC7, // V|R|W|A|D
    };
    let mut tbl = root;
    if levels >= 5 {
        let i4 = ((va >> 48) & 0x1FF) as usize;
        let Some(next) = (unsafe { rv_get_or_alloc_tbl(alloc, tbl.add(i4)) }) else { return false };
        tbl = next;
    }
    if levels >= 4 {
        let i3 = ((va >> 39) & 0x1FF) as usize;
        let Some(next) = (unsafe { rv_get_or_alloc_tbl(alloc, tbl.add(i3)) }) else { return false };
        tbl = next;
    }
    let i2 = ((va >> 30) & 0x1FF) as usize;
    let Some(l1) = (unsafe { rv_get_or_alloc_tbl(alloc, tbl.add(i2)) }) else { return false };
    let i1 = ((va >> 21) & 0x1FF) as usize;
    if use_2m {
        let cur = unsafe { *l1.add(i1) };
        if (cur & 1) != 0 && (cur & 0x0E) == 0 {
            let l0 = (((cur >> 10) & 0x0FFF_FFFF_FFFF) << 12) as *mut u64;
            let mut i = 0usize;
            while i < 512 {
                let p4 = (pa & !0x1F_FFFF).saturating_add((i as u64) * 4096);
                unsafe { *l0.add(i) = ((p4 >> 12) << 10) | flags };
                i += 1;
            }
        } else {
            unsafe { *l1.add(i1) = (((pa & !0x1F_FFFF) >> 12) << 10) | flags };
        }
        return true;
    }
    let Some(l0) = (unsafe { rv_split_2m(alloc, l1.add(i1)) }) else { return false };
    let i0 = ((va >> 12) & 0x1FF) as usize;
    unsafe { *l0.add(i0) = ((pa >> 12) << 10) | flags };
    true
}

#[cfg(target_arch = "riscv64")]
unsafe fn rv_walk_valid(root: *const u64, levels: u8, va: u64) -> bool {
    let mut tbl = root;
    if levels >= 5 {
        let e4 = unsafe { *tbl.add(((va >> 48) & 0x1FF) as usize) };
        if (e4 & 1) == 0 { return false; }
        if (e4 & 0x0E) != 0 { return true; }
        tbl = (((e4 >> 10) & 0x0FFF_FFFF_FFFF) << 12) as *const u64;
    }
    if levels >= 4 {
        let e3 = unsafe { *tbl.add(((va >> 39) & 0x1FF) as usize) };
        if (e3 & 1) == 0 { return false; }
        if (e3 & 0x0E) != 0 { return true; }
        tbl = (((e3 >> 10) & 0x0FFF_FFFF_FFFF) << 12) as *const u64;
    }
    let e2 = unsafe { *tbl.add(((va >> 30) & 0x1FF) as usize) };
    if (e2 & 1) == 0 { return false; }
    if (e2 & 0x0E) != 0 { return true; }
    let l1 = (((e2 >> 10) & 0x0FFF_FFFF_FFFF) << 12) as *const u64;
    let e1 = unsafe { *l1.add(((va >> 21) & 0x1FF) as usize) };
    if (e1 & 1) == 0 { return false; }
    if (e1 & 0x0E) != 0 { return true; }
    let l0 = (((e1 >> 10) & 0x0FFF_FFFF_FFFF) << 12) as *const u64;
    let e0 = unsafe { *l0.add(((va >> 12) & 0x1FF) as usize) };
    (e0 & 1) != 0
}

#[cfg(target_arch = "riscv64")]
unsafe fn rv_install_universal_mmu(ctx: &SynthRuntimeCtx, active_satp: u64) -> bool {
    let mode = active_satp >> 60;
    let (target_mode, levels, hhdm, max_pa): (u64, u8, u64, u64) = match mode {
        0 | 8 => (8, 3, HHDM_OFFSET_SV39, 1u64 << 38),
        9 => (9, 4, HHDM_OFFSET_48, 1u64 << 46),
        10 => (10, 5, HHDM_OFFSET_57, 1u64 << 52),
        _ => return false,
    };
    let Some(mut alloc) = PtBumpAlloc::from_pool() else { return false };
    let Some(root_phys) = alloc.alloc_page() else { return false };
    let root = root_phys as *mut u64;

    let cur_sp: u64;
    unsafe {
        core::arch::asm!("mv {}, sp", out(reg) cur_sp, options(nomem, nostack, preserves_flags));
    }
    let mut entries = [MmuMapEntry { base: 0, size: 0, attr: MmuAttr::NormalWb }; MAX_MMU_ENTRIES];
    let cnt = collect_mmu_map_entries(ctx, cur_sp, &mut entries);

    let mut idx = 0usize;
    while idx < cnt {
        let e = entries[idx];
        let mut p = e.base;
        let end = e.base.saturating_add(e.size).min(max_pa);
        while p < end {
            let rem = end - p;
            let use_2m = e.attr == MmuAttr::NormalWb && (p & 0x1F_FFFF) == 0 && rem >= 0x20_0000;
            let step = if use_2m { 0x20_0000 } else { 0x1000 };
            let ok_id = unsafe { rv_map(&mut alloc, root, levels, p, p, e.attr, use_2m) };
            let ok_hh = unsafe { rv_map(&mut alloc, root, levels, hhdm.saturating_add(p), p, e.attr, use_2m) };
            if !ok_id || !ok_hh {
                return false;
            }
            p = p.saturating_add(step);
        }
        idx += 1;
    }

    let checks: [u64; 8] = [
        op_init_mmu_impl as usize as u64,
        cur_sp,
        ctx as *const SynthRuntimeCtx as u64,
        live_registry_ptr() as u64,
        ctx.handoff.fb.phys_addr,
        ctx.gui_entry_addr,
        ctx.os_entry_addr,
        hhdm.saturating_add(ctx as *const SynthRuntimeCtx as u64),
    ];
    let mut ci = 0usize;
    while ci < checks.len() {
        let addr = checks[ci];
        if addr != 0 && !unsafe { rv_walk_valid(root, levels, addr) } {
            return false;
        }
        ci += 1;
    }

    let new_satp = (target_mode << 60) | (root_phys >> 12);
    unsafe {
        core::arch::asm!(
            "fence rw, rw",
            "csrw satp, {}",
            "sfence.vma zero, zero",
            "fence.i",
            in(reg) new_satp,
            options(nostack, preserves_flags),
        );
    }
    MMU_PAGE_TABLE_ROOT.store(root_phys, Ordering::Release);
    MMU_HHDM_ROOT.store(root_phys, Ordering::Release);
    MMU_HHDM_OFFSET.store(hhdm, Ordering::Release);
    MMU_HHDM_ACTIVE.store(true, Ordering::Release);
    true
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
        core::arch::asm!("cli", options(nomem, nostack));
        let cpu_caps = x86_probe_cpu_caps();
        let _ = x86_install_universal_mmu(ctx, cpu_caps);
        core::arch::asm!("mfence", options(nostack, preserves_flags));
        if !EARLY_GUI_SHOWN.load(Ordering::Acquire) {
            diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
            if *MODULES_VALIDATED.0.get() != 0 {
                diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 2, DIAG_CYAN);
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("msr daifset, #0xF", "isb", options(nomem, nostack));
        let cur_el_raw: u64;
        core::arch::asm!("mrs {}, CurrentEL", out(reg) cur_el_raw, options(nomem, nostack));
        let cur_el = (cur_el_raw >> 2) & 0x3;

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
        let _ = aa64_install_universal_mmu(ctx, cur_el);
        core::arch::asm!("dsb ish", "ic iallu", "dsb ish", "isb", options(nostack, preserves_flags));

        if !EARLY_GUI_SHOWN.load(Ordering::Acquire) {
            diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
            if *MODULES_VALIDATED.0.get() != 0 {
                diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 2, DIAG_CYAN);
            }
        }
    }

    #[cfg(target_arch = "riscv64")]
    unsafe {
        core::arch::asm!(
            "csrci sstatus, 0x2",
            "csrw sie, zero",
            options(nomem, nostack),
        );
        let active_satp: u64;
        core::arch::asm!("csrr {}, satp", out(reg) active_satp, options(nomem, nostack));
        let _ = rv_install_universal_mmu(ctx, active_satp);
        core::arch::asm!("fence rw, rw", "fence.i", options(nostack, preserves_flags));

        if !EARLY_GUI_SHOWN.load(Ordering::Acquire) {
            diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 1, DIAG_YELLOW);
            if *MODULES_VALIDATED.0.get() != 0 {
                diag_bar(*DIAG_FB_BASE.0.get(), *DIAG_FB_STRIDE.0.get(), 2, DIAG_CYAN);
            }
        }
    }

    ctx.mmu_mapped_pages = mapped.max(1);
    if ctx.handoff.region_count > 0 {
        ctx.mmu_ready = 1;
        // GUI-First invariant: bring up ASUTRA-GUI immediately using the boot-validated GOP
        // framebuffer BEFORE probing storage, USB, I2C, Network, or Audio controllers.
        if !EARLY_GUI_SHOWN.load(Ordering::Acquire) && ctx.gui_entry_addr != 0 && ctx.handoff.fb.phys_addr != 0 {
            let early_rc = render_gui_frame(ctx, true);
            if early_rc >= 0 {
                EARLY_GUI_SHOWN.store(true, Ordering::Release);
            }
        }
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
    if ctx.gui_frame_seq == 0 && !EARLY_GUI_SHOWN.load(Ordering::Acquire) {
        unsafe { diag_segment(fb_base, fb_stride, 5, 0, 6, DIAG_ORANGE) };
    }
    let intc = ctx.profile.intc_base;
    let tmr = ctx.profile.timer_base;

    // Install permanent fault-guarded trap vectors only if not already active (e.g. direct tests).
    if !trap::traps_active() {
        let _ = trap::install_early_traps();
    }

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
                        if let Some(cur) = trap::safe_mmio_read_u32(intc + 0x00F0) {
                            let _ = trap::safe_mmio_write_u32(intc + 0x00F0, cur | (1 << 8) | 0xFF);
                        }
                    }
                }
            }
            if tmr != 0 && is_addr_in_handoff_map(tmr + 0x0010, &ctx.handoff) {
                // Enable HPET main counter dynamically via non-faulting MMIO probe.
                if let Some(cfg) = trap::safe_mmio_read_u32(tmr + 0x0010) {
                    let _ = trap::safe_mmio_write_u32(tmr + 0x0010, cfg | 1);
                }
            }
        }
        IsaKind::AArch64 => {
            if intc != 0 && is_addr_in_handoff_map(intc, &ctx.handoff) {
                let _ = trap::safe_mmio_write_u32(intc, 0x0000_0037);
            }
        }
        IsaKind::RiscV64 => {
            if intc != 0 && is_addr_in_handoff_map(intc + 0x0020_0000, &ctx.handoff) {
                let _ = trap::safe_mmio_write_u32(intc + 0x0020_0000, 0);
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
    let hint_cores = (ctx.profile.smp_cpu_count as usize).max(1).min(MAX_SMP_CORES);
    let hw_ids = scan::discovered_cpu_hw_ids();
    let online = smp::start_secondary_cpus(
        hw_ids,
        hint_cores,
        ctx.profile.intc_base,
        MMU_PAGE_TABLE_ROOT.load(Ordering::Acquire),
        MMU_HHDM_ROOT.load(Ordering::Acquire),
    );
    let cores = (online as usize).max(1).min(MAX_SMP_CORES);
    ctx.profile.smp_cpu_count = cores.min(255) as u8;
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

fn bind_extra_driver_guarded(
    periph_class: usize,
    mod_entry: u64,
    prof: &SavedHardwareProfile,
    ring: &SpscRing<IpcMessage, 64>,
) -> u32 {
    if mod_entry == 0 {
        return 0;
    }
    if periph_class < MAX_PERIPH_CLASSES && PERIPH_QUARANTINED[periph_class].load(Ordering::Acquire) {
        return 0;
    }
    let t0 = boot_counter_now();
    let svc_ptr = ensure_ksvc_vtable();
    let mut init_req = DriverAbiRequest {
        abi_version: GUI_ABI_VERSION,
        op: DriverAbiOp::InitWithServices as u32,
        result: 0,
        bound_count: 0,
        lba: 0,
        buf_len: core::mem::size_of::<KernelServiceVTable>() as u64,
        token: CapabilityToken::empty(),
        hotplug: HotPlugEvent {
            kind: HotPlugKind::PcieHotPlug,
            attached: 1,
            port_id: 0,
            generation: prof.generation,
            token: CapabilityToken::empty(),
        },
        profile_ptr: prof,
        hid_ring: ring,
        buf_ptr: svc_ptr.cast::<u8>(),
        struct_size: core::mem::size_of::<DriverAbiRequest>() as u32,
        _reserved: 0,
        live_registry_ptr: live_registry_ptr(),
    };
    let entry: ModDrvEntryFn = unsafe { core::mem::transmute(mod_entry) };
    let rc = entry(&mut init_req);
    if elapsed_over_budget(t0, 50) && periph_class < MAX_PERIPH_CLASSES {
        PERIPH_QUARANTINED[periph_class].store(true, Ordering::Release);
    }
    if rc == AbiStatus::Ok as i32 && init_req.result == AbiStatus::Ok as i32 {
        return init_req.bound_count;
    }
    if rc < 0 && periph_class < MAX_PERIPH_CLASSES {
        PERIPH_QUARANTINED[periph_class].store(true, Ordering::Release);
        return 0;
    }
    let mut req = init_req;
    req.op = DriverAbiOp::BindAll as u32;
    req.buf_len = 16;
    req.buf_ptr = hid_report_buf_ptr() as *const u8;
    let brc = entry(&mut req);
    if (brc < 0 || elapsed_over_budget(t0, 50)) && periph_class < MAX_PERIPH_CLASSES {
        PERIPH_QUARANTINED[periph_class].store(true, Ordering::Release);
    }
    req.bound_count
}

fn dispatch_app_op(
    mod_info: LoadedModule,
    pid: u16,
    active_dir: u8,
    surf_ptr: *mut u32,
    op: AppAbiOp,
    key_char: u8,
    ext_keycode: u16,
    key_mods: u8,
    scroll_dx: i16,
    scroll_dy: i16,
    generation: u32,
) {
    if mod_info.entry == 0 || surf_ptr.is_null() {
        return;
    }
    let perms = CapPerm::FB_PRESENT
        | CapPerm::IPC_SEND
        | CapPerm::IPC_RECV
        | CapPerm::FS_READ
        | CapPerm::FS_WRITE;
    let cap = CapabilityToken {
        slot_id: pid as u32 + 20,
        generation: generation.max(1),
        perms,
        node_index: 0,
        class: 0,
        active: 1,
        mmio_base: 0,
        mmio_size: 0,
        irq_vector: 0,
        nonce: 0xAE99_0000 ^ (pid as u32),
    };
    let mut req = AppAbiRequest {
        abi_version: GUI_ABI_VERSION,
        op: op as u32,
        result: 0,
        flags: 0,
        key_char,
        key_mods,
        pointer_buttons: 0,
        _pad0: 0,
        pointer_x: 0,
        pointer_y: 0,
        scroll_dx,
        scroll_dy,
        theme_id: 0,
        surface: AppSurfaceGrant {
            cap,
            pid,
            active_dir,
            _pad0: 0,
            width: APP_SURF_W,
            height: APP_SURF_H,
            stride_px: APP_SURF_W,
            pixels_ptr: surf_ptr,
            pixel_count: APP_SURF_PIXELS,
            tx_ring: &APP_TX_RING as *const _,
        },
        telemetry: LAST_TELEMETRY.0.get() as *const KernelTelemetryView,
        vfs: VFS_SNAPSHOT.0.get() as *const VfsDirSnapshot,
        struct_size: core::mem::size_of::<AppAbiRequest>() as u32,
        _reserved: 0,
        ext_keycode,
        _ext_pad: [0; 6],
    };
    let entry: ModAppEntryFn = unsafe { core::mem::transmute(mod_info.entry) };
    let _ = entry(&mut req);
}

fn push_attach_app_surface(pid: u16, workspace: u8, surf_ptr: *const u32, generation: u32) {
    let mut msg = IpcMessage::empty();
    msg.opcode = ABI_OP_ATTACH_APP_SURFACE;
    msg.src_pid = pid;
    msg.dst_pid = 3;
    msg.cap_slot = CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::FS_READ | CapPerm::FS_WRITE;
    msg.arg0 = surf_ptr as usize as u64;
    msg.arg1 = APP_SURF_PIXELS as u64;
    msg.token = CapabilityToken {
        slot_id: pid as u32 + 20,
        generation: generation.max(1),
        perms: msg.cap_slot,
        node_index: 0,
        class: 0,
        active: 1,
        mmio_base: 0,
        mmio_size: 0,
        irq_vector: 0,
        nonce: 0xAE99_0000 ^ (pid as u32),
    };
    msg.payload[0] = ((APP_SURF_W as u64) << 32) | (APP_SURF_H as u64);
    msg.payload[1] = APP_SURF_W as u64;
    msg.payload[2] = workspace as u64;
    let _ = GUI_EVENT_RING.push(msg);
}

fn dispatch_app_hotplug_op(
    mod_info: LoadedModule,
    pid: u16,
    surf_ptr: *mut u32,
    driver_id: u32,
    attached: u8,
    class_code: u8,
    generation: u32,
) -> i32 {
    if mod_info.entry == 0 || surf_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let perms = CapPerm::FB_PRESENT
        | CapPerm::IPC_SEND
        | CapPerm::IPC_RECV
        | CapPerm::FS_READ
        | CapPerm::FS_WRITE;
    let cap = CapabilityToken {
        slot_id: pid as u32 + 20,
        generation: generation.max(1),
        perms,
        node_index: 0,
        class: class_code,
        active: 1,
        mmio_base: 0,
        mmio_size: 0,
        irq_vector: 0,
        nonce: 0xAE99_0000 ^ (pid as u32),
    };
    let mut req = AppAbiRequest {
        abi_version: GUI_ABI_VERSION,
        op: AppAbiOp::DeviceHotPlug as u32,
        result: 0,
        flags: ((class_code as u32) << 8) | (attached as u32),
        key_char: 0,
        key_mods: 0,
        pointer_buttons: 0,
        _pad0: 0,
        pointer_x: 0,
        pointer_y: 0,
        scroll_dx: 0,
        scroll_dy: 0,
        theme_id: driver_id,
        surface: AppSurfaceGrant {
            cap,
            pid,
            active_dir: VfsDirKind::System as u8,
            _pad0: 0,
            width: APP_SURF_W,
            height: APP_SURF_H,
            stride_px: APP_SURF_W,
            pixels_ptr: surf_ptr,
            pixel_count: APP_SURF_PIXELS,
            tx_ring: &APP_TX_RING as *const _,
        },
        telemetry: LAST_TELEMETRY.0.get() as *const KernelTelemetryView,
        vfs: VFS_SNAPSHOT.0.get() as *const VfsDirSnapshot,
        struct_size: core::mem::size_of::<AppAbiRequest>() as u32,
        _reserved: 0,
        ext_keycode: 0,
        _ext_pad: [0; 6],
    };
    let entry: ModAppEntryFn = unsafe { core::mem::transmute(mod_info.entry) };
    let rc = entry(&mut req);
    if rc < 0 { rc } else { req.result }
}

fn notify_os_and_apps_hotplug(
    os_entry_addr: u64,
    profile_ptr: *const SavedHardwareProfile,
    generation: u32,
    event: DeviceEvent,
    token: CapabilityToken,
) {
    let _ = GUI_EVENT_RING.push(event.to_ipc_message(token));
    let (driver_id, attached, class_code) = match event {
        DeviceEvent::Added { driver_id, class_code } => (driver_id, 1u8, class_code),
        DeviceEvent::Removed { driver_id } => (driver_id, 0u8, 0u8),
    };
    if os_entry_addr != 0 {
        let smp_cpus = if !profile_ptr.is_null() {
            unsafe { (*profile_ptr).smp_cpu_count }
        } else {
            1
        };
        let mut os_req = OsAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: OsAbiOp::HotPlugNotify as u32,
            smp_cpu_count: smp_cpus,
            _pad: [0; 3],
            result: 0,
            afs24_generation: driver_id,
            active_procs: ((attached as u32) << 8) | (class_code as u32),
            storage_cap: token,
            profile_ptr,
            cache_ptr: unsafe { &*NATIVE_CACHE_HDR.0.get() },
            block_write_addr: 0,
            struct_size: core::mem::size_of::<OsAbiRequest>() as u32,
            _reserved: 0,
        };
        let os_fn: ModOsEntryFn = unsafe { core::mem::transmute(os_entry_addr) };
        let _ = os_fn(&mut os_req);
    }
    let term_mod = unsafe { *APP_TERM_MOD.0.get() };
    let ff_mod = unsafe { *APP_FF_MOD.0.get() };
    let fm_mod = unsafe { *APP_FM_MOD.0.get() };
    let term_surf = unsafe { (*APP_SURF_TERM.0.get()).as_mut_ptr() };
    let ff_surf = unsafe { (*APP_SURF_FF.0.get()).as_mut_ptr() };
    let fm_surf = unsafe { (*APP_SURF_FM.0.get()).as_mut_ptr() };
    let _ = dispatch_app_hotplug_op(term_mod, 5, term_surf, driver_id, attached, class_code, generation);
    let _ = dispatch_app_hotplug_op(ff_mod, 4, ff_surf, driver_id, attached, class_code, generation);
    let _ = dispatch_app_hotplug_op(fm_mod, 6, fm_surf, driver_id, attached, class_code, generation);
}

fn mod_entry_for_class(class_code: u8, subclass: u8, prog_if: u8, fallback_entry: u64) -> u64 {
    let cand = match class_code {
        PciClass::MASS_STORAGE => unsafe { (*DRV_STORAGE_MOD.0.get()).entry },
        PciClass::NETWORK => unsafe { (*DRV_NET_MOD.0.get()).entry },
        PciClass::DISPLAY => unsafe { (*DRV_GPU_MOD.0.get()).entry },
        PciClass::MULTIMEDIA => unsafe { (*DRV_AUDIO_MOD.0.get()).entry },
        PciClass::SERIAL_BUS => {
            if subclass == PciClass::SERIAL_USB_SUB || prog_if == PciClass::USB_XHCI_PIF {
                unsafe { (*DRV_USB_MOD.0.get()).entry }
            } else if subclass == PciClass::SERIAL_I2C_SUB {
                unsafe { (*DRV_I2C_MOD.0.get()).entry }
            } else {
                0
            }
        }
        PciClass::INPUT => unsafe { (*DRV_PS2_MOD.0.get()).entry },
        _ => 0,
    };
    if cand != 0 { cand } else { fallback_entry }
}

fn hotplug_resolve_device(driver_id: u32) -> Result<DriverSlotInfo, AbiStatus> {
    match DriverHandle::from_raw(driver_id) {
        Some(h) => DRIVER_SLOTS.resolve(h),
        None => Err(AbiStatus::NotFound),
    }
}

fn hotplug_attach_device(
    os_entry_addr: u64,
    profile_ptr: *const SavedHardwareProfile,
    class_code: u8,
    subclass: u8,
    prog_if: u8,
    port_or_bus_id: u16,
    kind: HotPlugKind,
    mod_entry: u64,
    token: CapabilityToken,
    generation: u32,
) -> Result<DriverHandle, AbiStatus> {
    let handle = DRIVER_SLOTS.allocate(
        class_code,
        subclass,
        prog_if,
        port_or_bus_id,
        mod_entry,
        0,
        token,
    )?;
    if mod_entry != 0 {
        let mut req = DriverAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: DriverAbiOp::HotPlug as u32,
            result: 0,
            bound_count: handle.raw(),
            lba: 0,
            buf_len: 16,
            token,
            hotplug: HotPlugEvent {
                kind,
                attached: 1,
                port_id: port_or_bus_id,
                generation,
                token,
            },
            profile_ptr,
            hid_ring: &DRV_RING_HYBRID,
            buf_ptr: hid_report_buf_ptr() as *const u8,
            struct_size: core::mem::size_of::<DriverAbiRequest>() as u32,
            _reserved: 0,
            live_registry_ptr: live_registry_ptr(),
        };
        let entry: ModDrvEntryFn = unsafe { core::mem::transmute(mod_entry) };
        let rc = entry(&mut req);
        if rc < 0 || req.result < 0 {
            let _ = DRIVER_SLOTS.detach(handle);
            return Err(AbiStatus::MissingProfileOrCap);
        }
    }
    notify_os_and_apps_hotplug(
        os_entry_addr,
        profile_ptr,
        generation,
        DeviceEvent::Added {
            driver_id: handle.raw(),
            class_code,
        },
        token,
    );
    Ok(handle)
}

fn hotplug_detach_device(
    os_entry_addr: u64,
    profile_ptr: *const SavedHardwareProfile,
    driver_id: u32,
    generation: u32,
) -> Result<(), AbiStatus> {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return Err(AbiStatus::NotFound);
    };
    let info = DRIVER_SLOTS.detach(handle)?;
    if info.mod_entry != 0 {
        let mut req = DriverAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: DriverAbiOp::Detach as u32,
            result: 0,
            bound_count: driver_id,
            lba: 0,
            buf_len: 16,
            token: info.token,
            hotplug: HotPlugEvent {
                kind: HotPlugKind::DeviceRemoved,
                attached: 0,
                port_id: info.port_or_bus_id,
                generation,
                token: info.token,
            },
            profile_ptr,
            hid_ring: &DRV_RING_HYBRID,
            buf_ptr: hid_report_buf_ptr() as *const u8,
            struct_size: core::mem::size_of::<DriverAbiRequest>() as u32,
            _reserved: 0,
            live_registry_ptr: live_registry_ptr(),
        };
        let entry: ModDrvEntryFn = unsafe { core::mem::transmute(info.mod_entry) };
        let _ = entry(&mut req);
    }
    notify_os_and_apps_hotplug(
        os_entry_addr,
        profile_ptr,
        generation,
        DeviceEvent::Removed { driver_id },
        info.token,
    );
    Ok(())
}

fn poll_extra_driver_ring(
    mod_entry: u64,
    tok: CapabilityToken,
    prof: &SavedHardwareProfile,
    ring: &SpscRing<IpcMessage, 64>,
    generation: u32,
) -> (u32, u32, u32, CapabilityToken) {
    if mod_entry != 0 {
        let mut req = DriverAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: DriverAbiOp::PollHid as u32,
            result: 0,
            bound_count: 0,
            lba: 0,
            buf_len: 16,
            token: tok,
            hotplug: HotPlugEvent {
                kind: HotPlugKind::XhciPortChange,
                attached: 1,
                port_id: 1,
                generation,
                token: tok,
            },
            profile_ptr: prof,
            hid_ring: ring,
            buf_ptr: hid_report_buf_ptr() as *const u8,
            struct_size: core::mem::size_of::<DriverAbiRequest>() as u32,
            _reserved: 0,
            live_registry_ptr: live_registry_ptr(),
        };
        let entry: ModDrvEntryFn = unsafe { core::mem::transmute(mod_entry) };
        let _ = entry(&mut req);
    }
    let mut forwarded = 0u32;
    let mut hp_changed = 0u32;
    let mut hp_conn = 0u32;
    let mut hp_tok = CapabilityToken::empty();
    let term_mod = unsafe { *APP_TERM_MOD.0.get() };
    let ff_mod = unsafe { *APP_FF_MOD.0.get() };
    let fm_mod = unsafe { *APP_FM_MOD.0.get() };
    let term_surf = unsafe { (*APP_SURF_TERM.0.get()).as_mut_ptr() };
    let ff_surf = unsafe { (*APP_SURF_FF.0.get()).as_mut_ptr() };
    let fm_surf = unsafe { (*APP_SURF_FM.0.get()).as_mut_ptr() };

    while let Some(msg) = ring.pop() {
        if msg.opcode == HID_OP_KEY {
            let ch = (msg.arg0 & 0xFF) as u8;
            let ext_kc = ((msg.arg0 >> 16) & 0xFFFF) as u16;
            let mods = (msg.arg1 & 0xFF) as u8;
            if (mods & KEY_MOD_ALT) != 0 && (ext_kc == KEY_EXT_TAB || ch == b'\t') {
                let cur = FOCUSED_APP_PID.load(Ordering::Acquire);
                let next = match cur {
                    5 => 4,
                    4 => 6,
                    _ => 5,
                };
                FOCUSED_APP_PID.store(next, Ordering::Release);
            } else {
                match FOCUSED_APP_PID.load(Ordering::Acquire) {
                    4 => dispatch_app_op(
                        ff_mod,
                        4,
                        VfsDirKind::System as u8,
                        ff_surf,
                        AppAbiOp::InputKey,
                        ch,
                        ext_kc,
                        mods,
                        0,
                        0,
                        generation,
                    ),
                    6 => dispatch_app_op(
                        fm_mod,
                        6,
                        VfsDirKind::System as u8,
                        fm_surf,
                        AppAbiOp::InputKey,
                        ch,
                        ext_kc,
                        mods,
                        0,
                        0,
                        generation,
                    ),
                    _ => dispatch_app_op(
                        term_mod,
                        5,
                        VfsDirKind::System as u8,
                        term_surf,
                        AppAbiOp::InputKey,
                        ch,
                        ext_kc,
                        mods,
                        0,
                        0,
                        generation,
                    ),
                }
            }
        } else if msg.opcode == HID_OP_SCROLL {
            let dx = (msg.arg0 as i64) as i16;
            let dy = (msg.arg1 as i64) as i16;
            match FOCUSED_APP_PID.load(Ordering::Acquire) {
                4 => dispatch_app_op(
                    ff_mod,
                    4,
                    VfsDirKind::System as u8,
                    ff_surf,
                    AppAbiOp::InputPointer,
                    0,
                    0,
                    0,
                    dx,
                    dy,
                    generation,
                ),
                5 => dispatch_app_op(
                    term_mod,
                    5,
                    VfsDirKind::System as u8,
                    term_surf,
                    AppAbiOp::InputPointer,
                    0,
                    0,
                    0,
                    dx,
                    dy,
                    generation,
                ),
                _ => dispatch_app_op(
                    fm_mod,
                    6,
                    VfsDirKind::System as u8,
                    fm_surf,
                    AppAbiOp::InputPointer,
                    0,
                    0,
                    0,
                    dx,
                    dy,
                    generation,
                ),
            }
        } else if msg.opcode == HID_OP_MOUSE || msg.opcode == HID_OP_TOUCHPAD {
            let buttons = ((msg.payload[0] >> 32) & 0xFF) as u8;
            if (buttons & 1) != 0 {
                // Keep pointer events routed strictly through OS->GUI IPC ring.
            }
        } else if msg.opcode == HID_OP_HOTPLUG {
            hp_changed |= msg.payload[0] as u32;
            hp_conn = (msg.arg1 & 0xFFFF_FFFF) as u32;
            if msg.payload[1] != 0 {
                PROFILE_SYNC_REQUESTED.store(true, Ordering::Release);
            }
            if msg.token.active != 0 {
                hp_tok = msg.token;
            }
        }
        let _ = GUI_EVENT_RING.push(msg);
        forwarded = forwarded.saturating_add(1);
    }
    (forwarded, hp_changed, hp_conn, hp_tok)
}

fn find_live_hid_capability(handoff: &BootHandoff, prof: &SavedHardwareProfile) -> CapabilityToken {
    let reg = unsafe { &*live_registry_ptr() };
    let slots = reg.slots_slice();
    let mut i = 0usize;
    while i < slots.len() {
        let s = &slots[i];
        if s.lifecycle != DeviceLifecycleState::Empty
            && s.lifecycle != DeviceLifecycleState::Quarantined
            && s.capability_token != 0
            && (s.class_code == 0x09 || s.class_code == 0x0C)
        {
            let b0 = s.bars[0];
            return CapabilityToken {
                slot_id: i as u32,
                generation: s.slot_generation.max(prof.generation.max(1)),
                perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::IPC_SEND,
                node_index: i as u16,
                class: s.class_code,
                active: 1,
                mmio_base: b0.phys_addr,
                mmio_size: b0.size,
                irq_vector: s.irq_line,
                nonce: s.nonce,
            };
        }
        i += 1;
    }
    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut j = 0usize;
    while j < ncnt {
        let cls = prof.nodes[j].logical_class;
        let cand = prof.nodes[j].cap;
        let mapped = cand.mmio_base == 0 || is_addr_in_handoff_map(cand.mmio_base, handoff);
        if (cls == DeviceClass::UsbXhci || cls == DeviceClass::UsbHid || cls == DeviceClass::I2cBus)
            && cand.active != 0
            && mapped
        {
            return cand;
        }
        j += 1;
    }
    CapabilityToken::empty()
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
    if ctx.gui_frame_seq == 0 && !EARLY_GUI_SHOWN.load(Ordering::Acquire) {
        unsafe { diag_segment(fb_base, fb_stride, 5, 1, 6, DIAG_AMBER) };
    }
    let hybrid_entry = unsafe { (*DRV_HYBRID_INPUT_MOD.0.get()).entry };
    let usb_entry = unsafe { (*DRV_USB_MOD.0.get()).entry };
    let ps2_entry = unsafe { (*DRV_PS2_MOD.0.get()).entry };
    let i2c_entry = unsafe { (*DRV_I2C_MOD.0.get()).entry };
    let stor_entry = unsafe { (*DRV_STORAGE_MOD.0.get()).entry };
    let net_entry = unsafe { (*DRV_NET_MOD.0.get()).entry };
    let audio_entry = unsafe { (*DRV_AUDIO_MOD.0.get()).entry };
    let gpu_entry = unsafe { (*DRV_GPU_MOD.0.get()).entry };
    let mut extra_bound = 0u32;
    extra_bound = extra_bound.saturating_add(bind_extra_driver_guarded(PERIPH_STORAGE, stor_entry, &ctx.profile, &GUI_EVENT_RING));
    extra_bound = extra_bound.saturating_add(bind_extra_driver_guarded(PERIPH_NETWORK, net_entry, &ctx.profile, &GUI_EVENT_RING));
    extra_bound = extra_bound.saturating_add(bind_extra_driver_guarded(PERIPH_AUDIO, audio_entry, &ctx.profile, &GUI_EVENT_RING));
    extra_bound = extra_bound.saturating_add(bind_extra_driver_guarded(PERIPH_GPU, gpu_entry, &ctx.profile, &GUI_EVENT_RING));
    if hybrid_entry != 0 {
        extra_bound = extra_bound.saturating_add(bind_extra_driver_guarded(PERIPH_HYBRID_INPUT, hybrid_entry, &ctx.profile, &DRV_RING_HYBRID));
    } else {
        extra_bound = extra_bound.saturating_add(bind_extra_driver_guarded(PERIPH_USB, usb_entry, &ctx.profile, &DRV_RING_XHCI));
        extra_bound = extra_bound.saturating_add(bind_extra_driver_guarded(PERIPH_PS2, ps2_entry, &ctx.profile, &DRV_RING_PS2));
        extra_bound = extra_bound.saturating_add(bind_extra_driver_guarded(PERIPH_I2C, i2c_entry, &ctx.profile, &DRV_RING_I2C));
    }

    let mut drv_rc = 0i32;
    let mut base_bound = ctx.profile.node_count;
    if ctx.drv_entry_addr != 0 {
        let svc_ptr = ensure_ksvc_vtable();
        let mut svc_req = DriverAbiRequest {
            abi_version: GUI_ABI_VERSION,
            op: DriverAbiOp::InitWithServices as u32,
            result: 0,
            bound_count: 0,
            lba: 0,
            buf_len: core::mem::size_of::<KernelServiceVTable>() as u64,
            token: CapabilityToken::empty(),
            hotplug: HotPlugEvent {
                kind: HotPlugKind::PcieHotPlug,
                attached: 1,
                port_id: 0,
                generation: ctx.profile.generation,
                token: CapabilityToken::empty(),
            },
            profile_ptr: &ctx.profile,
            hid_ring: &DRV_RING_HYBRID,
            buf_ptr: svc_ptr.cast::<u8>(),
            struct_size: core::mem::size_of::<DriverAbiRequest>() as u32,
            _reserved: 0,
            live_registry_ptr: live_registry_ptr(),
        };
        let entry: ModDrvEntryFn = unsafe { core::mem::transmute(ctx.drv_entry_addr) };
        let init_rc = entry(&mut svc_req);
        if init_rc == AbiStatus::Ok as i32 && svc_req.result == AbiStatus::Ok as i32 {
            base_bound = svc_req.bound_count;
            drv_rc = init_rc;
        } else {
            let mut req = svc_req;
            req.op = DriverAbiOp::BindAll as u32;
            req.buf_len = 16;
            req.buf_ptr = hid_report_buf_ptr() as *const u8;
            drv_rc = entry(&mut req);
            base_bound = req.bound_count;
        }
    }

    let os_entry = ctx.os_entry_addr;
    let fallback_drv = ctx.drv_entry_addr;
    let gen = ctx.profile.generation.max(1);
    let ncnt = (ctx.profile.node_count as usize).min(MAX_HARDWARE_NODES);
    let profile_ptr: *const SavedHardwareProfile = &ctx.profile;
    let mut i = 0usize;
    while i < ncnt {
        let node = ctx.profile.nodes[i];
        if node.cap.active != 0 && NODE_DRIVER_HANDLES[i].load(Ordering::Acquire) == INVALID_DRIVER_ID {
            let target_entry = mod_entry_for_class(node.class_code, node.subclass, node.prog_if, fallback_drv);
            let res = hotplug_attach_device(
                os_entry,
                profile_ptr,
                node.class_code,
                node.subclass,
                node.prog_if,
                0,
                HotPlugKind::PcieHotPlug,
                target_entry,
                node.cap,
                gen,
            );
            match res {
                Ok(h) => NODE_DRIVER_HANDLES[i].store(h.raw(), Ordering::Release),
                Err(_) if target_entry != fallback_drv && fallback_drv != 0 => {
                    if let Ok(h) = hotplug_attach_device(
                        os_entry,
                        profile_ptr,
                        node.class_code,
                        node.subclass,
                        node.prog_if,
                        0,
                        HotPlugKind::PcieHotPlug,
                        fallback_drv,
                        node.cap,
                        gen,
                    ) {
                        NODE_DRIVER_HANDLES[i].store(h.raw(), Ordering::Release);
                    }
                }
                Err(_) => {}
            }
        }
        i += 1;
    }

    let slot_cnt = DRIVER_SLOTS.active_count();
    ctx.bound_drivers = base_bound.saturating_add(extra_bound).max(slot_cnt);
    drv_rc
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
    if ctx.gui_frame_seq == 0 && !EARLY_GUI_SHOWN.load(Ordering::Acquire) {
        unsafe { diag_segment(fb_base, fb_stride, 5, 2, 6, DIAG_TEAL) };
    }

    let hybrid_tok = find_live_hid_capability(&ctx.handoff, &ctx.profile);
    let hybrid_entry = unsafe { (*DRV_HYBRID_INPUT_MOD.0.get()).entry };
    let os_entry = ctx.os_entry_addr;
    let fallback_drv = ctx.drv_entry_addr;
    let gen = ctx.profile.generation.max(1);
    let profile_ptr: *const SavedHardwareProfile = &ctx.profile;

    let active_input_entry = if hybrid_entry != 0 { hybrid_entry } else { fallback_drv };
    let (mut total_events, hp_changed, hp_conn, hp_tok) = poll_extra_driver_ring(
        active_input_entry,
        hybrid_tok,
        &ctx.profile,
        &DRV_RING_HYBRID,
        gen,
    );

    if hp_changed != 0 {
        let use_tok = if hp_tok.active != 0 { hp_tok } else { hybrid_tok };
        let mut p = 0u32;
        while p < 32 {
            let bit = 1u32 << p;
            if (hp_changed & bit) != 0 {
                let port_id = (p + 1) as u16;
                if (hp_conn & bit) != 0 {
                    if USB_PORT_HANDLES[p as usize].load(Ordering::Acquire) == INVALID_DRIVER_ID {
                        if let Ok(h) = hotplug_attach_device(
                            os_entry,
                            profile_ptr,
                            PciClass::INPUT,
                            PciClass::INPUT_KBD_SUB,
                            0,
                            port_id,
                            HotPlugKind::XhciPortChange,
                            active_input_entry,
                            use_tok,
                            gen,
                        ) {
                            USB_PORT_HANDLES[p as usize].store(h.raw(), Ordering::Release);
                        }
                    }
                } else {
                    let prev_id = USB_PORT_HANDLES[p as usize].swap(INVALID_DRIVER_ID, Ordering::AcqRel);
                    if prev_id != INVALID_DRIVER_ID {
                        let _ = hotplug_detach_device(os_entry, profile_ptr, prev_id, gen);
                    }
                }
            }
            p += 1;
        }
    }

    if PROFILE_SYNC_REQUESTED.swap(false, Ordering::AcqRel) {
        let reg = unsafe { &mut *live_registry_mut_ptr() };
        let prev_attempts = reg.boot_attempts;
        let prev_slot = reg.last_probed_slot;
        scan::populate_live_registry(reg, &ctx.handoff, &ctx.profile, prev_attempts, prev_slot);
        total_events = total_events.saturating_add(1);
    }

    while let Some(app_msg) = APP_TX_RING.pop() {
        if app_msg.opcode == GUI_IPC_OP_POWER_EVENT || app_msg.opcode == ABI_OP_POWER_STATE {
            let mut pwr_ioctl = DevIoctlRequest::empty();
            pwr_ioctl.ioctl_cmd = DEV_IOCTL_POWER;
            pwr_ioctl.action = (app_msg.arg0 & 0xFFFF_FFFF) as u32;
            pwr_ioctl.acpi_rsdp_or_dtb = if app_msg.arg1 != 0 {
                app_msg.arg1
            } else if ctx.handoff.rsdp_phys != 0 {
                ctx.handoff.rsdp_phys
            } else {
                ctx.handoff.dtb_phys
            };
            pwr_ioctl.flags = app_msg.payload_crc;
            pwr_ioctl.token = app_msg.token;
            let _ = dispatch_power_ioctl(ctx.os_entry_addr, &mut pwr_ioctl);
        } else if app_msg.opcode == APP_IPC_OP_VFS_SYNC && ctx.os_entry_addr != 0 {
            let mut vfs_req = OsAbiRequest {
                abi_version: GUI_ABI_VERSION,
                op: OsAbiOp::ListVfs as u32,
                smp_cpu_count: ctx.profile.smp_cpu_count,
                _pad: [0; 3],
                result: 0,
                afs24_generation: 0,
                active_procs: 0,
                storage_cap: CapabilityToken::empty(),
                profile_ptr: &ctx.profile,
                cache_ptr: core::ptr::null(),
                block_write_addr: (VFS_SNAPSHOT.0.get() as usize) as u64,
                struct_size: core::mem::size_of::<OsAbiRequest>() as u32,
                _reserved: 0,
            };
            let os_fn: ModOsEntryFn = unsafe { core::mem::transmute(ctx.os_entry_addr) };
            let _ = os_fn(&mut vfs_req);
            let fm_mod = unsafe { *APP_FM_MOD.0.get() };
            let fm_surf = unsafe { (*APP_SURF_FM.0.get()).as_mut_ptr() };
            dispatch_app_op(
                fm_mod,
                6,
                app_msg.arg0 as u8,
                fm_surf,
                AppAbiOp::VfsSync,
                0,
                0,
                0,
                0,
                0,
                ctx.profile.generation,
            );
        }
        let _ = GUI_EVENT_RING.push(app_msg);
    }

    ctx.hotplug_events = total_events;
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
    if ctx.gui_frame_seq == 0 && !EARLY_GUI_SHOWN.load(Ordering::Acquire) {
        unsafe { diag_segment(fb_base, fb_stride, 5, 3, 6, DIAG_SKY) };
    }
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
            struct_size: core::mem::size_of::<OsAbiRequest>() as u32,
            _reserved: 0,
        };
        let _ = entry(&mut init_req);

        // Non-blocking AFS24 cold-boot load/persist: if storage is absent or quarantined,
        // perform an in-memory AFS24 commit (`block_write_addr = 0`) so VFS/generation still come up.
        let mut spawn_req;
        let storage_live = storage_cap.active != 0
            && !SUBSYS_BLOCK_OPS.load(Ordering::Acquire).is_null()
            && !PERIPH_QUARANTINED[PERIPH_STORAGE].load(Ordering::Acquire);
        if storage_live {
            let mut load_req = init_req;
            load_req.op = OsAbiOp::Afs24Persist as u32;
            load_req.block_write_addr = block_read_bridge as usize as u64;
            load_req._reserved = 1;
            let _ = entry(&mut load_req);
        }
        let mut persist_req = init_req;
        persist_req.op = OsAbiOp::Afs24Persist as u32;
        persist_req.block_write_addr = if storage_live
            && !PERIPH_QUARANTINED[PERIPH_STORAGE].load(Ordering::Acquire)
        {
            block_write_bridge as usize as u64
        } else {
            0
        };
        let _ = entry(&mut persist_req);
        spawn_req = persist_req;

        spawn_req.op = OsAbiOp::SpawnAep as u32;
        let _ = entry(&mut spawn_req);

        let mut vfs_req = spawn_req;
        vfs_req.op = OsAbiOp::ListVfs as u32;
        vfs_req.block_write_addr = (VFS_SNAPSHOT.0.get() as usize) as u64;
        let _ = entry(&mut vfs_req);

        ctx.afs24_generation = spawn_req.afs24_generation;
        if spawn_req.active_procs > ctx.active_tasks {
            ctx.active_tasks = spawn_req.active_procs;
        }

        let mut s = 0usize;
        while s < MAX_HARDWARE_NODES {
            let did = NODE_DRIVER_HANDLES[s].load(Ordering::Acquire);
            if did != INVALID_DRIVER_ID {
                if let Ok(info) = hotplug_resolve_device(did) {
                    let mut hp_req = vfs_req;
                    hp_req.op = OsAbiOp::HotPlugNotify as u32;
                    hp_req.afs24_generation = did;
                    hp_req.active_procs = (1u32 << 8) | (info.class_code as u32);
                    hp_req.storage_cap = info.token;
                    hp_req.block_write_addr = 0;
                    let _ = entry(&mut hp_req);
                }
            }
            s += 1;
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
fn render_gui_frame(ctx: &mut SynthRuntimeCtx, early_mode: bool) -> i32 {
    let fb_base = unsafe { *DIAG_FB_BASE.0.get() }.max(ctx.handoff.fb.phys_addr);
    let fb_stride = unsafe { *DIAG_FB_STRIDE.0.get() }.max(ctx.handoff.fb.stride_pixels);
    if !early_mode && ctx.gui_frame_seq == 0 && !EARLY_GUI_SHOWN.load(Ordering::Acquire) {
        unsafe { diag_segment(fb_base, fb_stride, 5, 4, 6, DIAG_VIOLET) };
    }
    if ctx.gui_entry_addr == 0 {
        unsafe { diag_bar(fb_base, fb_stride, 4, DIAG_RED) };
        ctx.gui_rc = -10;
        return -10;
    }
    if ctx.handoff.fb.phys_addr == 0 || ctx.handoff.fb.width == 0 || ctx.handoff.fb.height == 0 {
        if !HEADLESS_SERIAL_LOGGED.swap(true, Ordering::AcqRel) {
            scan::emit_dynamic_serial(
                ctx.handoff.serial_addr_space,
                ctx.handoff.serial_base,
                b"[AK v9.0] Headless/Serial mode: no framebuffer in boot context; drivers, OS & telemetry active.\r\n",
            );
            let reg = unsafe { &mut *live_registry_mut_ptr() };
            reg.boot_attempts = 0;
            reg.recovery_level = 0;
            scan::seal_live_registry(reg);
        }
        ctx.gui_rc = 0;
        return 0;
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

    unsafe { *LAST_TELEMETRY.0.get() = tel };

    if !early_mode && unsafe { *APP_SURFACES_SENT.0.get() } == 0 {
        let term_mod = unsafe { *APP_TERM_MOD.0.get() };
        let ff_mod = unsafe { *APP_FF_MOD.0.get() };
        let fm_mod = unsafe { *APP_FM_MOD.0.get() };
        let term_surf = unsafe { (*APP_SURF_TERM.0.get()).as_mut_ptr() };
        let ff_surf = unsafe { (*APP_SURF_FF.0.get()).as_mut_ptr() };
        let fm_surf = unsafe { (*APP_SURF_FM.0.get()).as_mut_ptr() };

        dispatch_app_op(term_mod, 5, VfsDirKind::System as u8, term_surf, AppAbiOp::Init, 0, 0, 0, 0, 0, ctx.profile.generation);
        dispatch_app_op(ff_mod, 4, VfsDirKind::System as u8, ff_surf, AppAbiOp::Init, 0, 0, 0, 0, 0, ctx.profile.generation);
        dispatch_app_op(fm_mod, 6, VfsDirKind::System as u8, fm_surf, AppAbiOp::Init, 0, 0, 0, 0, 0, ctx.profile.generation);

        let mut s = 0usize;
        while s < MAX_HARDWARE_NODES {
            let did = NODE_DRIVER_HANDLES[s].load(Ordering::Acquire);
            if did != INVALID_DRIVER_ID {
                if let Ok(info) = hotplug_resolve_device(did) {
                    let _ = dispatch_app_hotplug_op(term_mod, 5, term_surf, did, 1, info.class_code, ctx.profile.generation);
                    let _ = dispatch_app_hotplug_op(ff_mod, 4, ff_surf, did, 1, info.class_code, ctx.profile.generation);
                    let _ = dispatch_app_hotplug_op(fm_mod, 6, fm_surf, did, 1, info.class_code, ctx.profile.generation);
                }
            }
            s += 1;
        }

        if term_mod.entry != 0 {
            push_attach_app_surface(5, 0, term_surf as *const u32, ctx.profile.generation);
        }
        if ff_mod.entry != 0 {
            push_attach_app_surface(4, 0, ff_surf as *const u32, ctx.profile.generation);
        }
        if fm_mod.entry != 0 {
            push_attach_app_surface(6, 2, fm_surf as *const u32, ctx.profile.generation);
        }
        unsafe { *APP_SURFACES_SENT.0.get() = 1 };
    }

    let hs_ptr = GUI_HANDSHAKE.0.get();
    if ((hs_ptr as usize) & 0xF) != 0 {
        unsafe { diag_bar(fb_base, fb_stride, 4, DIAG_RED) };
        ctx.gui_rc = -11;
        return -11;
    }
    let post_early_full_sync =
        !early_mode && !GUI_POST_EARLY_FULL_SYNC.swap(true, Ordering::AcqRel);
    let effective_seq = if early_mode || post_early_full_sync {
        0
    } else if EARLY_GUI_SHOWN.load(Ordering::Acquire) {
        ctx.gui_frame_seq.max(1)
    } else {
        ctx.gui_frame_seq
    };
    unsafe {
        *hs_ptr = GuiAbiHandshake {
            abi_version: GUI_ABI_VERSION,
            frame_seq: effective_seq,
            surface: GuiSurfaceGrant {
                cap: fb_cap,
                fb: ctx.handoff.fb,
                hid_event_ring: &GUI_EVENT_RING as *const _,
            },
            telemetry: tel,
        };
    }

    let entry: ModGuiEntryFn = unsafe { core::mem::transmute(ctx.gui_entry_addr) };
    let rc = entry(hs_ptr as *const GuiAbiHandshake);
    if rc < 0 {
        unsafe { diag_bar(fb_base, fb_stride, 4, DIAG_RED) };
    } else if effective_seq == 0 || (!early_mode && ctx.gui_frame_seq == 0) {
        let reg = unsafe { &mut *live_registry_mut_ptr() };
        reg.boot_attempts = 0;
        reg.recovery_level = 0;
        scan::seal_live_registry(reg);
    }
    ctx.gui_rc = rc;
    rc
}

fn op_handoff_gui_impl(ctx_ptr: *mut SynthRuntimeCtx) -> i32 {
    let ctx = unsafe { &mut *ctx_ptr };
    ctx.steps_executed = ctx.steps_executed.saturating_add(1);
    render_gui_frame(ctx, false)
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
    if (ctx.gui_frame_seq % 30) == 0 {
        let term_mod = unsafe { *APP_TERM_MOD.0.get() };
        let term_surf = unsafe { (*APP_SURF_TERM.0.get()).as_mut_ptr() };
        dispatch_app_op(
            term_mod,
            5,
            VfsDirKind::System as u8,
            term_surf,
            AppAbiOp::TickAndRender,
            0,
            0,
            0,
            0,
            0,
            ctx.profile.generation,
        );
    }
    if ctx.handoff.fb.phys_addr != 0 && ctx.handoff.fb.width != 0 && ctx.handoff.fb.height != 0 {
        let _ = op_handoff_gui_impl(ctx_ptr);
    }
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
    if bs.is_null() || root.is_null() || path_u16.is_null() {
        return None;
    }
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
    if info_status != EFI_SUCCESS || info_buf.file_size == 0 || info_buf.file_size > 16 * 1024 * 1024 {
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

fn try_write_uefi_file(root: *mut EfiFileProtocol, path_u16: *const u16, data: &[u8]) -> bool {
    const EFI_FILE_READ_ONLY: u64 = 0x0000_0000_0000_0001;
    if root.is_null() || path_u16.is_null() || data.is_empty() {
        return false;
    }
    let mut file: *mut EfiFileProtocol = null_mut();
    let mode = EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE | EFI_FILE_MODE_CREATE;
    if unsafe { ((*root).open)(root, &mut file, path_u16, mode, 0) } != EFI_SUCCESS || file.is_null() {
        return false;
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
    if info_status == EFI_SUCCESS && (info_buf.attribute & EFI_FILE_READ_ONLY) != 0 {
        let _ = unsafe { ((*file).close)(file) };
        return false;
    }
    let mut sz = data.len();
    let wr_status = unsafe { ((*file).write)(file, &mut sz, data.as_ptr()) };
    let _ = unsafe { ((*file).close)(file) };
    wr_status == EFI_SUCCESS && sz == data.len()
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

fn alloc_exec_pages(bs: *mut EfiBootServices, pages: usize) -> Option<u64> {
    if pages == 0 {
        return None;
    }
    if !bs.is_null() {
        let mut alloc_phys: u64 = 0;
        if unsafe { ((*bs).allocate_pages)(EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_CODE, pages, &mut alloc_phys) } == EFI_SUCCESS
            && alloc_phys != 0
            && (alloc_phys & 0xFFF) == 0
        {
            return Some(alloc_phys);
        }
        return None;
    }
    direct_alloc_pages(pages)
}

fn load_elf64_pie_exec(bs: *mut EfiBootServices, slice: &[u8]) -> Option<LoadedModule> {
    if slice.len() < core::mem::size_of::<Elf64Ehdr>() {
        return None;
    }
    let ehdr: Elf64Ehdr = unsafe { read_unaligned(slice.as_ptr().cast::<Elf64Ehdr>()) };
    #[cfg(target_arch = "x86_64")]
    const EXPECTED_E_MACHINE: u16 = 62;
    #[cfg(target_arch = "aarch64")]
    const EXPECTED_E_MACHINE: u16 = 183;
    #[cfg(target_arch = "riscv64")]
    const EXPECTED_E_MACHINE: u16 = 243;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    const EXPECTED_E_MACHINE: u16 = 0;

    if ehdr.e_ident[0..4] != ELF_MAGIC
        || ehdr.e_ident[4] != ELFCLASS64
        || ehdr.e_ident[5] != ELFDATA2LSB
        || ehdr.e_type != ET_DYN
        || (EXPECTED_E_MACHINE != 0 && ehdr.e_machine != EXPECTED_E_MACHINE)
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
    let alloc_phys = alloc_exec_pages(bs, pages)?;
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

    synth::sync_code_cache(alloc_phys as *const u8, alloc_size);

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
    if bs.is_null() || root.is_null() || path_u16.is_null() {
        return loaded;
    }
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

fn preload_bundle_module(bundle: &[u8], path: &[u8], magic: [u8; 4], isa_id: u32) -> LoadedModule {
    let mut loaded = LoadedModule::empty();
    if let Some(bytes) = akbd9_find_entry(bundle, path) {
        if let Some(slice) = unwrap_fat_slice(bytes, magic, isa_id) {
            if let Some(m) = load_elf64_pie_exec(null_mut(), slice) {
                loaded = m;
            }
        }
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

// Linux ARM64 Image header in `.text.head` so U-Boot `booti`, Android `boot.img`,
// and QEMU `-kernel` can boot directly into `abanto_direct_dtb_entry(x0 = dtb_phys)`.
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".section .text.head, \"ax\"",
    ".global _abanto_arm64_image_head",
    "_abanto_arm64_image_head:",
    "b abanto_direct_dtb_entry",   // code0
    ".word 0",                     // code1
    ".quad 0x80000",               // text_offset
    ".quad 0",                     // image_size (filled by packer/linker)
    ".quad 0xA",                   // flags: LE, 4K pages, place anywhere
    ".quad 0",                     // res2
    ".quad 0",                     // res3
    ".quad 0",                     // res4
    ".ascii \"ARM\\x64\"",         // magic at offset 0x38
    ".word 0",                     // res5
    ".text",
);

#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum BootProtocol {
    Uefi = 0,
    DirectDtb = 1,
    OpenSbi = 2,
}

#[derive(Clone, Copy)]
struct UnifiedBootContext {
    protocol: BootProtocol,
    isa: IsaKind,
    bsp_hart_id: u64,
    dtb_phys: u64,
    rsdp_phys: u64,
    fb: FbInfo,
    kaslr_active: u8,
}

static BOOT_PROTOCOL_MODE: AtomicU32 = AtomicU32::new(BootProtocol::Uefi as u32);
static BSP_HW_CPU_ID: AtomicU64 = AtomicU64::new(0);

#[inline]
fn detect_bsp_hw_cpu_id() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let mpidr: u64;
        // SAFETY: Reading `mpidr_el1` returns hardware affinity ID for BSP.
        unsafe {
            core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags));
        }
        mpidr & 0x00FF_00FF_FFFF
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

fn apply_unified_boot_context(uboot: &UnifiedBootContext, handoff: &mut BootHandoff) {
    BOOT_PROTOCOL_MODE.store(uboot.protocol as u32, Ordering::Release);
    BSP_HW_CPU_ID.store(uboot.bsp_hart_id, Ordering::Release);
    handoff.isa = uboot.isa;
    handoff.dtb_phys = uboot.dtb_phys;
    handoff.rsdp_phys = uboot.rsdp_phys;
    handoff.kaslr_active = uboot.kaslr_active;
    if uboot.fb.phys_addr != 0 && uboot.fb.size_bytes != 0 {
        handoff.fb = uboot.fb;
    }
}

const AKBD9_MAGIC: [u8; 4] = *b"AKBD";

#[repr(C)]
#[derive(Clone, Copy)]
struct Akbd9Header {
    magic: [u8; 4],
    version: u32,
    header_size: u32,
    entry_count: u32,
    entry_size: u32,
    index_bytes: u32,
    total_bytes: u64,
    payload_offset: u64,
    payload_crc32: u32,
    isa_mask: u32,
    flags: u32,
    index_crc32: u32,
    _reserved: u32,
    header_crc32: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Akbd9Entry {
    path: [u8; 32],
    offset: u64,
    size: u64,
    crc32: u32,
    kind: u32,
    _reserved: u64,
}

// Embedded/appended AKBD9 section anchor for linker-embedded or raw-appended payloads.
#[used]
#[link_section = ".akbd9"]
static AKBD9_EMBEDDED_ANCHOR: [u8; 64] = *b"AKBD9LOC\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

static DIRECT_ARENA_CUR: AtomicU64 = AtomicU64::new(0);
static DIRECT_ARENA_END: AtomicU64 = AtomicU64::new(0);

#[inline]
fn direct_overlaps_any(base: u64, len: u64, excl: &[(u64, u64)]) -> Option<u64> {
    let end = base.saturating_add(len);
    let mut i = 0usize;
    while i < excl.len() {
        let (eb, el) = excl[i];
        if el > 0 {
            let ee = eb.saturating_add(el);
            if base < ee && end > eb {
                return Some((ee + 4095) & !4095);
            }
        }
        i += 1;
    }
    None
}

fn init_direct_phys_arena(handoff: &BootHandoff, bundle_base: u64, bundle_len: u64) {
    let mut cur_sp: u64 = 0;
    #[cfg(target_arch = "x86_64")]
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) cur_sp, options(nomem, nostack)) };
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("mov {}, sp", out(reg) cur_sp, options(nomem, nostack)) };
    #[cfg(target_arch = "riscv64")]
    unsafe { core::arch::asm!("mv {}, sp", out(reg) cur_sp, options(nomem, nostack)) };

    let fn_addr = abanto_direct_dtb_entry as usize as u64;
    let pool_addr = unsafe { (*DIRECT_DTB_PT_POOL.0.get()).0.as_ptr() as u64 };
    let anchor_addr = core::ptr::addr_of!(AKBD9_EMBEDDED_ANCHOR) as u64;
    let loader_lo = fn_addr.min(pool_addr).min(anchor_addr) & !0xFFF;
    let loader_hi = fn_addr
        .max(pool_addr.saturating_add((64 * 4096) as u64))
        .max(anchor_addr.saturating_add(64))
        .saturating_add(512 * 1024);

    let excl: [(u64, u64); 5] = [
        (loader_lo, loader_hi.saturating_sub(loader_lo)),
        (cur_sp.saturating_sub(256 * 1024), 512 * 1024),
        (handoff.dtb_phys, 512 * 1024),
        (bundle_base, bundle_len),
        (handoff.fb.phys_addr, handoff.fb.size_bytes),
    ];

    let mut best_base = 0u64;
    let mut best_len = 0u64;
    let mut r = 0usize;
    while r < handoff.region_count && r < handoff.regions.len() {
        let reg = handoff.regions[r];
        if reg.kind == 1 && reg.length >= 256 * 1024 {
            let mut cand = reg.base.max(0x0010_0000);
            cand = (cand + 4095) & !4095;
            let reg_end = reg.base.saturating_add(reg.length);
            let mut tries = 0usize;
            while cand < reg_end && tries < 16 {
                tries += 1;
                if let Some(skip_to) = direct_overlaps_any(cand, 4 * 1024 * 1024, &excl) {
                    cand = skip_to;
                    continue;
                }
                break;
            }
            if cand < reg_end {
                let mut avail = reg_end - cand;
                let mut e = 0usize;
                while e < excl.len() {
                    let (eb, el) = excl[e];
                    if el > 0 && eb > cand && eb < cand.saturating_add(avail) {
                        avail = eb - cand;
                    }
                    e += 1;
                }
                if avail > best_len {
                    best_base = cand;
                    best_len = avail & !0xFFF;
                }
            }
        }
        r += 1;
    }

    DIRECT_ARENA_CUR.store(best_base, Ordering::Release);
    DIRECT_ARENA_END.store(best_base.saturating_add(best_len), Ordering::Release);
}

fn direct_alloc_pages(pages: usize) -> Option<u64> {
    let bytes = (pages as u64).checked_mul(4096)?;
    if bytes == 0 {
        return None;
    }
    loop {
        let cur = DIRECT_ARENA_CUR.load(Ordering::Acquire);
        let end = DIRECT_ARENA_END.load(Ordering::Acquire);
        let aligned = (cur + 4095) & !4095;
        let next = aligned.checked_add(bytes)?;
        if cur == 0 || next > end {
            return None;
        }
        if DIRECT_ARENA_CUR
            .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            unsafe { write_bytes(aligned as *mut u8, 0, bytes as usize) };
            return Some(aligned);
        }
    }
}

fn verify_akbd9_bundle_ptr(base: u64, max_len: u64) -> Option<(&'static [u8], u32)> {
    const MAX_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
    if base < 0x1000 || (base & 3) != 0 {
        return None;
    }
    let word0 = trap::safe_mmio_read_u32(base)?;
    if word0 != u32::from_le_bytes(AKBD9_MAGIC) {
        return None;
    }
    let hdr_sz = core::mem::size_of::<Akbd9Header>();
    let hdr_bytes = unsafe { core::slice::from_raw_parts(base as *const u8, hdr_sz) };
    let hdr: Akbd9Header = unsafe { read_unaligned((base as *const u8).cast::<Akbd9Header>()) };
    if hdr.magic != AKBD9_MAGIC
        || hdr.version != 9
        || hdr.header_size as usize != hdr_sz
        || hdr.entry_size as usize != core::mem::size_of::<Akbd9Entry>()
        || hdr.entry_count == 0
        || hdr.entry_count > 128
        || (hdr.isa_mask & 0x7) == 0
        || hdr.flags == 0
    {
        return None;
    }
    let expected_idx = hdr.entry_count.checked_mul(hdr.entry_size)?;
    if hdr.index_bytes != expected_idx {
        return None;
    }
    if hdr.payload_offset < (hdr_sz as u64).saturating_add(hdr.index_bytes as u64)
        || hdr.total_bytes <= hdr.payload_offset
        || hdr.total_bytes > MAX_BUNDLE_BYTES
    {
        return None;
    }
    if max_len != 0 && hdr.total_bytes > max_len {
        return None;
    }
    if ieee_crc32(&hdr_bytes[0..60]) != hdr.header_crc32 {
        return None;
    }
    let total = hdr.total_bytes as usize;
    let slice = unsafe { core::slice::from_raw_parts(base as *const u8, total) };
    let idx_end = hdr_sz + hdr.index_bytes as usize;
    if ieee_crc32(&slice[hdr_sz..idx_end]) != hdr.index_crc32 {
        return None;
    }
    let pay_off = hdr.payload_offset as usize;
    if ieee_crc32(&slice[pay_off..total]) != hdr.payload_crc32 {
        return None;
    }
    Some((slice, hdr.entry_count))
}

fn akbd9_find_entry<'a>(bundle: &'a [u8], target_path: &[u8]) -> Option<&'a [u8]> {
    if bundle.len() < core::mem::size_of::<Akbd9Header>() {
        return None;
    }
    let hdr: Akbd9Header = unsafe { read_unaligned(bundle.as_ptr().cast::<Akbd9Header>()) };
    let hdr_sz = core::mem::size_of::<Akbd9Header>();
    let ent_sz = core::mem::size_of::<Akbd9Entry>();
    let mut i = 0u32;
    while i < hdr.entry_count {
        let off = hdr_sz + (i as usize) * ent_sz;
        if off + ent_sz > bundle.len() {
            return None;
        }
        let ent: Akbd9Entry = unsafe { read_unaligned(bundle.as_ptr().add(off).cast::<Akbd9Entry>()) };
        let mut plen = 0usize;
        while plen < ent.path.len() && ent.path[plen] != 0 {
            plen += 1;
        }
        if plen == target_path.len() && &ent.path[..plen] == target_path {
            if ent.kind == 0 {
                return None;
            }
            let start = ent.offset as usize;
            let end = start.checked_add(ent.size as usize)?;
            if start < hdr.payload_offset as usize || end > bundle.len() {
                return None;
            }
            let data = &bundle[start..end];
            if ieee_crc32(data) != ent.crc32 {
                return None;
            }
            return Some(data);
        }
        i += 1;
    }
    None
}

fn locate_direct_akbd9_bundle(handoff: &BootHandoff) -> Option<(u64, &'static [u8])> {
    // (a) Standard DTB /chosen linux,initrd-start / linux,initrd-end
    if let Some((start, end)) = scan::dtb_initrd_range() {
        let len = end.saturating_sub(start);
        if len >= 64 && scan::is_valid_probe_phys_addr(start, len, handoff, true) {
            if let Some((slice, _cnt)) = verify_akbd9_bundle_ptr(start, len) {
                return Some((start, slice));
            }
        }
    }

    // (b1) Embedded .akbd9 section marker (if patched directly by linker/packer)
    let anchor = core::ptr::addr_of!(AKBD9_EMBEDDED_ANCHOR) as u64;
    let first_word = unsafe { read_volatile(core::ptr::addr_of!(AKBD9_EMBEDDED_ANCHOR).cast::<u32>()) };
    if first_word == u32::from_le_bytes(AKBD9_MAGIC) {
        if let Some((slice, _cnt)) = verify_akbd9_bundle_ptr(anchor, 0) {
            return Some((anchor, slice));
        }
    }

    // (b2) Scan 4 KiB-aligned boundaries right after the kernel image tail in valid RAM
    let scan_start = ((anchor.max(abanto_direct_dtb_entry as usize as u64)) + 4095) & !4095;
    let max_pages = 4096usize; // up to 16 MiB scan window
    let mut p = 0usize;
    while p < max_pages {
        let cand = scan_start.saturating_add((p as u64) * 4096);
        if scan::is_valid_probe_phys_addr(cand, 64, handoff, true) {
            if let Some((slice, _cnt)) = verify_akbd9_bundle_ptr(cand, 0) {
                return Some((cand, slice));
            }
        }
        p += 1;
    }
    None
}

fn abanto_boot_direct_normalized(uboot: UnifiedBootContext) -> ! {
    // 1. Install permanent fault-guarded trap vectors (no firmware BootServices remain).
    let _ = trap::install_early_traps();
    BOOT_SERVICES_EXITED.store(true, Ordering::Release);
    PANIC_ST.store(null_mut(), Ordering::Release);

    // Bind static fallback page-table pool initially before DTB memory is parsed.
    let static_pool_ptr = unsafe { (*DIRECT_DTB_PT_POOL.0.get()).0.as_mut_ptr() };
    let static_pool_bytes = (64 * 4096) as u64;
    unsafe { write_bytes(static_pool_ptr, 0, static_pool_bytes as usize) };
    MMU_PT_POOL_BASE.store(static_pool_ptr as u64, Ordering::Release);
    MMU_PT_POOL_SIZE.store(static_pool_bytes, Ordering::Release);

    let (_isa_chk, isa_id) = active_isa();
    let ctx = unsafe { &mut *SYNTH_CTX.0.get() };
    ctx.handoff = BootHandoff::empty();
    apply_unified_boot_context(&uboot, &mut ctx.handoff);

    // 2. Parse DTB (memory, /chosen initrd & stdout, simple-framebuffer, ECAM, DTB devices) + PCIe scan.
    scan::init_profile_in_place(&mut ctx.handoff, uboot.isa, &mut ctx.profile);
    if ctx.handoff.dtb_phys != 0 || ctx.handoff.rsdp_phys != 0 {
        scan::scan_acpi_and_dtb(&mut ctx.handoff, &mut ctx.profile);
        if ctx.handoff.fb.phys_addr != 0 && ctx.profile.fb.phys_addr == 0 {
            ctx.profile.fb = ctx.handoff.fb;
        }
    }
    scan::scan_pcie_and_direct(&mut ctx.handoff, &mut ctx.profile);
    scan::normalize_and_merge_regions(&mut ctx.handoff);

    if ctx.handoff.fb.phys_addr != 0 {
        unsafe {
            *DIAG_FB_BASE.0.get() = ctx.handoff.fb.phys_addr;
            *DIAG_FB_STRIDE.0.get() = ctx.handoff.fb.stride_pixels;
            *DIAG_FB_SIZE.0.get() = ctx.handoff.fb.size_bytes;
        }
    }

    // Record loader's own image/stack bounds as critical MMU mappings.
    let fn_addr = abanto_direct_dtb_entry as usize as u64;
    let anchor_addr = core::ptr::addr_of!(AKBD9_EMBEDDED_ANCHOR) as u64;
    let img_lo = fn_addr.min(static_pool_ptr as u64).min(anchor_addr) & !0xFFF;
    let img_hi = fn_addr
        .max((static_pool_ptr as u64).saturating_add(static_pool_bytes))
        .max(anchor_addr.saturating_add(64))
        .saturating_add(512 * 1024);
    record_critical_range(img_lo, img_hi.saturating_sub(img_lo));

    // 3. Locate Non-UEFI AKBD9 Bundle (from DTB initrd or embedded/appended payload) & init RAM arena.
    let bundle_opt = locate_direct_akbd9_bundle(&ctx.handoff);
    let (bundle_base, bundle_len) = if let Some((baddr, bslice)) = bundle_opt {
        (baddr, bslice.len() as u64)
    } else {
        (0, 0)
    };
    init_direct_phys_arena(&ctx.handoff, bundle_base, bundle_len);

    // Upgrade MMU page-table pool from full RAM arena if available.
    if let Some(pt_phys) = direct_alloc_pages(MMU_PT_POOL_PAGES) {
        let pt_bytes = (MMU_PT_POOL_PAGES * 4096) as u64;
        MMU_PT_POOL_BASE.store(pt_phys, Ordering::Release);
        MMU_PT_POOL_SIZE.store(pt_bytes, Ordering::Release);
        record_critical_range(pt_phys, pt_bytes);
    } else {
        record_critical_range(static_pool_ptr as u64, static_pool_bytes);
    }

    // 4. Allocate & seal LiveDeviceRegistry ("LDR2") with full discovered capacity.
    let discovered_cnt = scan::count_discovered_devices(&ctx.handoff);
    let reg_capacity = discovered_cnt.max(1).saturating_add(32);
    let mut reg_ptr = live_registry_mut_ptr();
    if let Some(total_bytes) = LiveDeviceRegistry::total_bytes_for_capacity(reg_capacity) {
        let reg_pages = (total_bytes + 4095) / 4096;
        if let Some(reg_phys) = direct_alloc_pages(reg_pages) {
            record_critical_range(reg_phys, (reg_pages * 4096) as u64);
            reg_ptr = reg_phys as *mut LiveDeviceRegistry;
            unsafe {
                (*reg_ptr).magic = abanto_abi::LIVE_REGISTRY_MAGIC;
                (*reg_ptr).version = abanto_abi::LIVE_REGISTRY_VERSION;
                (*reg_ptr).capacity = reg_capacity as u32;
                (*reg_ptr).total_bytes = total_bytes as u32;
                (*reg_ptr).active_count = 0;
            }
            LIVE_REGISTRY_PTR.store(reg_ptr, Ordering::Release);
        }
    }
    if LIVE_REGISTRY_PTR.load(Ordering::Acquire).is_null() {
        unsafe {
            (*reg_ptr).magic = abanto_abi::LIVE_REGISTRY_MAGIC;
            (*reg_ptr).version = abanto_abi::LIVE_REGISTRY_VERSION;
            (*reg_ptr).capacity = 1;
            (*reg_ptr).total_bytes = core::mem::size_of::<LiveDeviceRegistry>() as u32;
            (*reg_ptr).active_count = 0;
        }
    }
    scan::populate_live_registry_unsealed_logged(
        reg_ptr,
        &ctx.handoff as *const BootHandoff,
        &ctx.profile as *const SavedHardwareProfile,
        0,
        0xFFFF_FFFF,
        |msg| scan::emit_dynamic_serial(ctx.handoff.serial_addr_space, ctx.handoff.serial_base, msg),
    );
    let live_reg = unsafe { &mut *reg_ptr };
    scan::seal_live_registry_logged(live_reg, |msg| {
        scan::emit_dynamic_serial(ctx.handoff.serial_addr_space, ctx.handoff.serial_base, msg)
    });

    // 5. If AKBD9 bundle found: verify ABI9, load PIE modules, synthesize AKB9-IR -> AKNC9, & jump!
    if let Some((_baddr, bundle)) = bundle_opt {
        if let Some(abi_slice) = akbd9_find_entry(bundle, b"system/abanto-kernel.abi") {
            if verify_abi9_contract(abi_slice) {
                scan::emit_dynamic_serial(
                    ctx.handoff.serial_addr_space,
                    ctx.handoff.serial_base,
                    b"[ABI9 OK] Frozen abanto-kernel.abi verified (direct bundle)\r\n",
                );
            }
        }

        if let Some(ir_bytes) = akbd9_find_entry(bundle, b"system/abanto-kernel.akb") {
            if ir_bytes.len() >= 64 && ir_bytes[0..4] != ELF_MAGIC {
                let ir_hdr: Akb9IrHeader = unsafe { read_unaligned(ir_bytes.as_ptr().cast::<Akb9IrHeader>()) };
                let ir_stream = &ir_bytes[64..];
                if ir_hdr.verify(ir_bytes.len(), ir_stream) {
                    let hybrid_mod = preload_bundle_module(bundle, b"driver/hybrid_input.adm", ADM9_MAGIC, isa_id);
                    let os_mod = preload_bundle_module(bundle, b"system/abanto-os.aos", AOS9_MAGIC, isa_id);
                    let drv_mod = preload_bundle_module(bundle, b"system/abanto-drivers.adm", ADM9_MAGIC, isa_id);
                    let gui_mod = preload_bundle_module(bundle, b"system/asutra-gui.aui", AUI9_MAGIC, isa_id);
                    let usb_mod = preload_bundle_module(bundle, b"driver/usb_xhci_hid.adm", ADM9_MAGIC, isa_id);
                    let ps2_mod = preload_bundle_module(bundle, b"driver/ps2_i8042.adm", ADM9_MAGIC, isa_id);
                    let i2c_mod = preload_bundle_module(bundle, b"driver/i2c_touchpad.adm", ADM9_MAGIC, isa_id);
                    let stor_mod = preload_bundle_module(bundle, b"driver/storage_nvme_ahci.adm", ADM9_MAGIC, isa_id);
                    let net_mod = preload_bundle_module(bundle, b"driver/net_eth_wifi.adm", ADM9_MAGIC, isa_id);
                    let audio_mod = preload_bundle_module(bundle, b"driver/audio_hda.adm", ADM9_MAGIC, isa_id);
                    let gpu_mod = preload_bundle_module(bundle, b"driver/gpu_display.adm", ADM9_MAGIC, isa_id);
                    let term_mod = preload_bundle_module(bundle, b"app/terminal.aep", AEP9_MAGIC, isa_id);
                    let ff_mod = preload_bundle_module(bundle, b"app/firefox.aep", AEP9_MAGIC, isa_id);
                    let fm_mod = preload_bundle_module(bundle, b"app/filemanager.aep", AEP9_MAGIC, isa_id);

                    record_critical_range(os_mod.base, os_mod.size);
                    record_critical_range(drv_mod.base, drv_mod.size);
                    record_critical_range(gui_mod.base, gui_mod.size);
                    record_critical_range(hybrid_mod.base, hybrid_mod.size);
                    record_critical_range(usb_mod.base, usb_mod.size);
                    record_critical_range(ps2_mod.base, ps2_mod.size);
                    record_critical_range(i2c_mod.base, i2c_mod.size);
                    record_critical_range(stor_mod.base, stor_mod.size);
                    record_critical_range(net_mod.base, net_mod.size);
                    record_critical_range(audio_mod.base, audio_mod.size);
                    record_critical_range(gpu_mod.base, gpu_mod.size);
                    record_critical_range(term_mod.base, term_mod.size);
                    record_critical_range(ff_mod.base, ff_mod.size);
                    record_critical_range(fm_mod.base, fm_mod.size);

                    unsafe {
                        *DRV_HYBRID_INPUT_MOD.0.get() = hybrid_mod;
                        *DRV_USB_MOD.0.get() = usb_mod;
                        *DRV_PS2_MOD.0.get() = ps2_mod;
                        *DRV_I2C_MOD.0.get() = i2c_mod;
                        *DRV_STORAGE_MOD.0.get() = stor_mod;
                        *DRV_NET_MOD.0.get() = net_mod;
                        *DRV_AUDIO_MOD.0.get() = audio_mod;
                        *DRV_GPU_MOD.0.get() = gpu_mod;
                        *APP_TERM_MOD.0.get() = term_mod;
                        *APP_FF_MOD.0.get() = ff_mod;
                        *APP_FM_MOD.0.get() = fm_mod;
                    }
                    ctx.os_entry_addr = os_mod.entry;
                    ctx.drv_entry_addr = drv_mod.entry;
                    ctx.gui_entry_addr = gui_mod.entry;
                    let in_mod = |m: LoadedModule| -> bool {
                        m.base != 0 && m.size != 0 && m.entry >= m.base && m.entry < m.base.saturating_add(m.size)
                    };
                    let mods_ok = in_mod(os_mod) && in_mod(drv_mod) && in_mod(gui_mod);
                    unsafe { *MODULES_VALIDATED.0.get() = if mods_ok { 1 } else { 0 } };

                    if let Some(synth_phys) = direct_alloc_pages(8) {
                        let synth_cap = 8 * 4096;
                        record_critical_range(synth_phys, synth_cap as u64);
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
                        if let Some(synth_len) = synth::synthesize_from_ir(
                            uboot.isa,
                            synth_phys as *mut u8,
                            synth_cap,
                            &ir_hdr,
                            ir_stream,
                            &ops,
                        ) {
                            ctx.ir_inst_count = ir_hdr.ir_inst_count;
                            ctx.ir_crc32 = ir_hdr.ir_crc32;
                            ctx.synthesized_bytes = synth_len as u32;
                            ctx.cache_status = CACHE_STATUS_READY;

                            scan::emit_dynamic_serial(
                                ctx.handoff.serial_addr_space,
                                ctx.handoff.serial_base,
                                b"[AK v9.0] Direct boot jumping to synthesized AKNC9 kernel.\r\n",
                            );
                            let synthesized_entry: SynthEntryFn = unsafe { core::mem::transmute(synth_phys) };
                            synthesized_entry(ctx as *mut SynthRuntimeCtx);
                        }
                    }
                }
            }
        }
    }

    // Fallback when no AKBD9 bundle or synthesis RAM exists: bring up MMU/INTC/SMP/caps cleanly without hanging.
    let _ = op_init_mmu_impl(ctx as *mut SynthRuntimeCtx);
    let _ = op_init_intc_timer_impl(ctx as *mut SynthRuntimeCtx);
    let _ = op_init_smp_sched_impl(ctx as *mut SynthRuntimeCtx);
    let _ = op_mint_caps_impl(ctx as *mut SynthRuntimeCtx);

    scan::emit_dynamic_serial(
        ctx.handoff.serial_addr_space,
        ctx.handoff.serial_base,
        b"[AK v9.0] Direct boot fallback telemetry active (no AKBD9 bundle).\r\n",
    );

    loop {
        let _ = op_enter_idle_tick_impl(ctx as *mut SynthRuntimeCtx);
        #[cfg(target_arch = "x86_64")]
        unsafe { core::arch::asm!("pause", options(nomem, nostack)) };
        #[cfg(target_arch = "aarch64")]
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
        #[cfg(target_arch = "riscv64")]
        unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
    }
}

/// Non-UEFI Direct DTB Boot Entry compatible with U-Boot and Android Bootloader (`boot.img`).
#[no_mangle]
pub extern "C" fn abanto_direct_dtb_entry(dtb_phys: usize) -> ! {
    let (isa, _isa_id) = active_isa();
    abanto_boot_direct_normalized(UnifiedBootContext {
        protocol: BootProtocol::DirectDtb,
        isa,
        bsp_hart_id: detect_bsp_hw_cpu_id(),
        dtb_phys: dtb_phys as u64,
        rsdp_phys: 0,
        fb: FbInfo::empty(),
        kaslr_active: 0,
    })
}

/// Non-UEFI OpenSBI Boot Entry (`a0 = hart_id`, `a1 = dtb_phys`).
#[no_mangle]
pub extern "C" fn abanto_opensbi_entry(hart_id: usize, dtb_phys: usize) -> ! {
    let (isa, _isa_id) = active_isa();
    abanto_boot_direct_normalized(UnifiedBootContext {
        protocol: BootProtocol::OpenSbi,
        isa,
        bsp_hart_id: hart_id as u64,
        dtb_phys: dtb_phys as u64,
        rsdp_phys: 0,
        fb: FbInfo::empty(),
        kaslr_active: 0,
    })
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
    PANIC_ST.store(st, Ordering::Release);
    BOOT_SERVICES_EXITED.store(false, Ordering::Release);
    // Keep UEFI firmware IDT/VBAR/stvec intact until ExitBootServices; pre-EBS MMIO probes
    // save & restore firmware trap vectors tightly per instruction.
    // Capture UEFI RuntimeServices.ResetSystem before ExitBootServices.
    let rt_ptr = unsafe { (*st).runtime_services };
    if !rt_ptr.is_null() {
        let rst = unsafe { (*rt_ptr).reset_system };
        if !rst.is_null() {
            UEFI_RESET_SYSTEM_PTR.store(rst as usize as u64, Ordering::Release);
        }
    }

    puts(st, b"[AK v9.0] Self-Synthesizing AKB9-IR UEFI Bootstrapper\r\n");
    let (isa, isa_id) = active_isa();
    if isa_id == 0 {
        puts(st, b"[AK v9.0 ERROR] Unsupported CPU ISA\r\n");
        return 2;
    }

    let ctx = unsafe { &mut *SYNTH_CTX.0.get() };
    let mut uboot = UnifiedBootContext {
        protocol: BootProtocol::Uefi,
        isa,
        bsp_hart_id: detect_bsp_hw_cpu_id(),
        dtb_phys: 0,
        rsdp_phys: 0,
        fb: FbInfo::empty(),
        kaslr_active: 1,
    };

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
            uboot.fb = FbInfo {
                phys_addr: unsafe { (*mode).frame_buffer_base },
                size_bytes: reported_bytes.max(min_bytes),
                width: info.horizontal_resolution,
                height: info.vertical_resolution,
                stride_pixels: stride,
                pixel_format: pack_gop_pixel_format(info),
            };
            unsafe {
                *DIAG_FB_BASE.0.get() = uboot.fb.phys_addr;
                *DIAG_FB_STRIDE.0.get() = uboot.fb.stride_pixels;
                *DIAG_FB_SIZE.0.get() = uboot.fb.size_bytes;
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
                uboot.rsdp_phys = ent.vendor_table as u64;
            } else if ent.vendor_guid == ACPI_10_GUID && uboot.rsdp_phys == 0 {
                uboot.rsdp_phys = ent.vendor_table as u64;
            } else if ent.vendor_guid == DTB_TABLE_GUID {
                uboot.dtb_phys = ent.vendor_table as u64;
            }
            i += 1;
        }
    }
    apply_unified_boot_context(&uboot, &mut ctx.handoff);
    // Capture initial UEFI memory map so pre-EBS firmware/ECAM scans validate physical addresses.
    let _ = capture_mmap(bs, &mut ctx.handoff);

    // 3. Open boot ESP volume via LoadedImage -> SimpleFileSystem.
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

    // 4. [SCAN-1] Watchdog & A/B Cache check (missing files handled gracefully on first boot).
    puts(st, b"[SCAN-1] Watchdog & A/B Cache check\r\n");
    const KERNEL_PATH: [u16; 26] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'a' as u16, b'b' as u16, b'a' as u16, b'n' as u16, b't' as u16, b'o' as u16,
        b'-' as u16, b'k' as u16, b'e' as u16, b'r' as u16, b'n' as u16, b'e' as u16, b'l' as u16,
        b'.' as u16, b'a' as u16, b'k' as u16, b'b' as u16, 0,
    ];
    const PROFILE_PATH: [u16; 25] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'h' as u16, b'a' as u16, b'r' as u16, b'd' as u16, b'w' as u16, b'a' as u16,
        b'r' as u16, b'e' as u16, b'.' as u16, b'p' as u16, b'r' as u16, b'o' as u16, b'f' as u16,
        b'i' as u16, b'l' as u16, b'e' as u16, 0,
    ];
    const PROFILE_LKG_PATH: [u16; 29] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'h' as u16, b'a' as u16, b'r' as u16, b'd' as u16, b'w' as u16, b'a' as u16,
        b'r' as u16, b'e' as u16, b'.' as u16, b'p' as u16, b'r' as u16, b'o' as u16, b'f' as u16,
        b'i' as u16, b'l' as u16, b'e' as u16, b'.' as u16, b'l' as u16, b'k' as u16, b'g' as u16,
        0,
    ];
    const WATCHDOG_PATH: [u16; 22] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'b' as u16, b'o' as u16, b'o' as u16, b't' as u16, b'.' as u16, b'w' as u16,
        b'a' as u16, b't' as u16, b'c' as u16, b'h' as u16, b'd' as u16, b'o' as u16, b'g' as u16,
        0,
    ];
    const CACHE_PATH: [u16; 21] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'n' as u16, b'a' as u16, b't' as u16, b'i' as u16, b'v' as u16, b'e' as u16,
        b'.' as u16, b'c' as u16, b'a' as u16, b'c' as u16, b'h' as u16, b'e' as u16, 0,
    ];

    let mut wd = BootWatchdogState::empty();
    if let Some((wptr, wlen)) = read_uefi_file(bs, root, WATCHDOG_PATH.as_ptr()) {
        if wlen >= core::mem::size_of::<BootWatchdogState>() {
            let disk_wd: BootWatchdogState = unsafe { read_unaligned(wptr.cast::<BootWatchdogState>()) };
            if disk_wd.verify() {
                wd = disk_wd;
            }
        }
        unsafe { let _ = ((*bs).free_pool)(wptr); }
    }
    let boot_attempts = wd.boot_attempts.min(3);
    let last_probed_slot = wd.last_probed_slot;
    unsafe { *WATCHDOG_STATE.0.get() = wd };

    // 5. [SCAN-2] Zero-Knowledge ACPI/MADT/AML & DTB parse (in-place, zero stack temp).
    puts(st, b"[SCAN-2] ACPI/MADT/AML & DTB parse\r\n");
    scan::init_profile_in_place(&mut ctx.handoff, isa, &mut ctx.profile);
    scan::scan_acpi_and_dtb(&mut ctx.handoff, &mut ctx.profile);

    // 6. [SCAN-3] PCIe ECAM & Direct Bus probe -> sealed AHWP9 profile.
    puts(st, b"[SCAN-3] PCIe ECAM & Direct Bus probe\r\n");
    scan::scan_pcie_and_direct(&mut ctx.handoff, &mut ctx.profile);

    // Verify cached A/B profile using static BSS scratch (zero 14 KiB stack copy).
    let mut profile_hit = false;
    if boot_attempts == 0 {
        if let Some((pptr, plen)) = read_uefi_file(bs, root, PROFILE_PATH.as_ptr()) {
            if scan::verify_saved_profile_bytes(pptr, plen, ctx.profile.crc32) {
                profile_hit = true;
            }
            unsafe { let _ = ((*bs).free_pool)(pptr); }
        }
    } else if boot_attempts >= 2 {
        if let Some((lptr, llen)) = read_uefi_file(bs, root, PROFILE_LKG_PATH.as_ptr()) {
            if scan::verify_saved_profile_bytes(lptr, llen, ctx.profile.crc32) {
                profile_hit = true;
            }
            unsafe { let _ = ((*bs).free_pool)(lptr); }
        }
    }

    // 7. [SCAN-4] Allocate & seal LiveDeviceRegistry ("LDR2" v2) in RW EFI_LOADER_DATA
    // (never marked Read-Only before all loader writes & handoff bindings complete).
    puts(st, b"[SCAN-4] Registry Seal & Hand-off to AKB9-IR\r\n");
    puts(st, b"[S4.0a] Entering HMAC seal\r\n");
    const LIVE_REG_HEADROOM_SLOTS: usize = 32; // extra dynamic slots for runtime USB/PCIe hot-plug
    let discovered_cnt = scan::count_discovered_devices(&ctx.handoff);
    let reg_capacity = discovered_cnt.max(1).saturating_add(LIVE_REG_HEADROOM_SLOTS);
    let Some(total_bytes) = LiveDeviceRegistry::total_bytes_for_capacity(reg_capacity) else {
        puts(st, b"[AK v9.0 ERROR] LiveDeviceRegistry size overflow\r\n");
        return 9;
    };
    let reg_pages = (total_bytes + 4095) / 4096;
    let mut reg_phys: u64 = 0;
    let alloc_status = unsafe {
        ((*bs).allocate_pages)(
            EFI_ALLOCATE_ANY_PAGES,
            EFI_LOADER_DATA,
            reg_pages,
            &mut reg_phys,
        )
    };
    if alloc_status != EFI_SUCCESS || reg_phys < 0x1000 || (reg_phys & 63) != 0 {
        puts(st, b"[AK v9.0 ERROR] LiveDeviceRegistry dynamic allocate_pages failed\r\n");
        return 9;
    }
    record_critical_range(reg_phys, (reg_pages * 4096) as u64);
    unsafe { write_bytes(reg_phys as *mut u8, 0, reg_pages * 4096) };
    let reg_ptr = reg_phys as *mut LiveDeviceRegistry;
    if reg_ptr.is_null() || (reg_ptr as usize) < 0x1000 || ((reg_ptr as usize) & 63) != 0 {
        puts(st, b"[AK v9.0 ERROR] Invalid LiveDeviceRegistry pointer\r\n");
        return 9;
    }
    // Seed dynamic header dimensions before populating contiguous slot memory in-place.
    unsafe {
        (*reg_ptr).magic = abanto_abi::LIVE_REGISTRY_MAGIC;
        (*reg_ptr).version = abanto_abi::LIVE_REGISTRY_VERSION;
        (*reg_ptr).capacity = reg_capacity as u32;
        (*reg_ptr).total_bytes = total_bytes as u32;
        (*reg_ptr).active_count = 0;
    }
    LIVE_REGISTRY_PTR.store(reg_ptr, Ordering::Release);

    puts(st, b"[S4.0a1] Registry valid, populating\r\n");
    {
        let mut msg = [0u8; 96];
        let mut pos = 0usize;
        let append_str = |buf: &mut [u8], p: &mut usize, s: &[u8]| {
            let mut k = 0usize;
            while k < s.len() && *p < buf.len() {
                buf[*p] = s[k];
                *p += 1;
                k += 1;
            }
        };
        let append_num = |buf: &mut [u8], p: &mut usize, mut v: usize| {
            let mut d = [0u8; 20];
            let mut dl = 0usize;
            if v == 0 {
                d[0] = b'0';
                dl = 1;
            } else {
                while v > 0 && dl < d.len() {
                    d[dl] = b'0' + (v % 10) as u8;
                    v /= 10;
                    dl += 1;
                }
            }
            while dl > 0 && *p < buf.len() {
                dl -= 1;
                buf[*p] = d[dl];
                *p += 1;
            }
        };
        let append_hex = |buf: &mut [u8], p: &mut usize, mut v: usize| {
            let mut d = [0u8; 16];
            let mut dl = 0usize;
            if v == 0 {
                d[0] = b'0';
                dl = 1;
            } else {
                while v > 0 && dl < d.len() {
                    let nib = (v & 0xF) as u8;
                    d[dl] = if nib < 10 { b'0' + nib } else { b'a' + (nib - 10) };
                    v >>= 4;
                    dl += 1;
                }
            }
            while dl > 0 && *p < buf.len() {
                dl -= 1;
                buf[*p] = d[dl];
                *p += 1;
            }
        };
        append_str(&mut msg, &mut pos, b"[S4.0a2] Populating reg=0x");
        append_hex(&mut msg, &mut pos, reg_ptr as usize);
        append_str(&mut msg, &mut pos, b" cap=");
        append_num(&mut msg, &mut pos, reg_capacity);
        append_str(&mut msg, &mut pos, b" total_bytes=");
        append_num(&mut msg, &mut pos, total_bytes);
        append_str(&mut msg, &mut pos, b"\r\n");
        puts(st, &msg[..pos]);
    }
    scan::populate_live_registry_unsealed_logged(
        reg_ptr,
        &ctx.handoff as *const BootHandoff,
        &ctx.profile as *const SavedHardwareProfile,
        boot_attempts,
        last_probed_slot,
        |msg| puts(st, msg),
    );
    let live_reg = unsafe { &mut *reg_ptr };
    scan::seal_live_registry_logged(live_reg, |msg| puts(st, msg));
    if !scan::verify_live_registry_hmac(live_reg) {
        puts(st, b"[AK v9.0 ERROR] LiveDeviceRegistry HMAC verification failed\r\n");
        return 9;
    }
    puts(st, b"[S4.0b] HMAC seal complete\r\n");

    puts(st, b"[S4.0c] Loading abanto-kernel.akb\r\n");
    let Some((ir_ptr, ir_len)) = read_uefi_file(bs, root, KERNEL_PATH.as_ptr()) else {
        puts(st, b"[AK v9.0 ERROR] Missing \\system\\abanto-kernel.akb\r\n");
        return 6;
    };
    if ir_len < core::mem::size_of::<Akb9IrHeader>() || ir_len < 64 {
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

    let mut cache_hit = false;
    if profile_hit && boot_attempts == 0 {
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

    // Non-blocking ESP persistence: stop further writes immediately on a read-only/failing volume.
    puts(st, b"[S4.1] Saving hardware.profile & .lkg\r\n");
    let mut esp_writable = true;
    if !profile_hit {
        let prof_bytes = unsafe {
            core::slice::from_raw_parts(
                (&ctx.profile as *const SavedHardwareProfile).cast::<u8>(),
                core::mem::size_of::<SavedHardwareProfile>(),
            )
        };
        if !try_write_uefi_file(root, PROFILE_PATH.as_ptr(), prof_bytes) {
            esp_writable = false;
        } else if boot_attempts == 0 {
            let _ = try_write_uefi_file(root, PROFILE_LKG_PATH.as_ptr(), prof_bytes);
        }
    }
    puts(st, b"[S4.2] Updating boot.watchdog\r\n");
    if esp_writable {
        let mut next_wd = wd;
        next_wd.boot_attempts = boot_attempts.saturating_add(1).min(3);
        next_wd.seal();
        let wd_bytes = unsafe {
            core::slice::from_raw_parts(
                (&next_wd as *const BootWatchdogState).cast::<u8>(),
                core::mem::size_of::<BootWatchdogState>(),
            )
        };
        if !try_write_uefi_file(root, WATCHDOG_PATH.as_ptr(), wd_bytes) {
            esp_writable = false;
        }
    }

    // 8. Preload modular `/driver/*.adm` (starting with `hybrid_input.adm`), core PIEs & `/app/*.aep`.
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
    const DRV_HYBRID_PATH: [u16; 25] = [
        b'\\' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b'\\' as u16, b'h' as u16, b'y' as u16, b'b' as u16, b'r' as u16, b'i' as u16, b'd' as u16,
        b'_' as u16, b'i' as u16, b'n' as u16, b'p' as u16, b'u' as u16, b't' as u16, b'.' as u16,
        b'a' as u16, b'd' as u16, b'm' as u16, 0,
    ];
    const DRV_USB_PATH: [u16; 25] = [
        b'\\' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b'\\' as u16, b'u' as u16, b's' as u16, b'b' as u16, b'_' as u16, b'x' as u16, b'h' as u16,
        b'c' as u16, b'i' as u16, b'_' as u16, b'h' as u16, b'i' as u16, b'd' as u16, b'.' as u16,
        b'a' as u16, b'd' as u16, b'm' as u16, 0,
    ];
    const DRV_PS2_PATH: [u16; 22] = [
        b'\\' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b'\\' as u16, b'p' as u16, b's' as u16, b'2' as u16, b'_' as u16, b'i' as u16, b'8' as u16,
        b'0' as u16, b'4' as u16, b'2' as u16, b'.' as u16, b'a' as u16, b'd' as u16, b'm' as u16, 0,
    ];
    const DRV_I2C_PATH: [u16; 25] = [
        b'\\' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b'\\' as u16, b'i' as u16, b'2' as u16, b'c' as u16, b'_' as u16, b't' as u16, b'o' as u16,
        b'u' as u16, b'c' as u16, b'h' as u16, b'p' as u16, b'a' as u16, b'd' as u16, b'.' as u16,
        b'a' as u16, b'd' as u16, b'm' as u16, 0,
    ];
    const DRV_STOR_PATH: [u16; 30] = [
        b'\\' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b'\\' as u16, b's' as u16, b't' as u16, b'o' as u16, b'r' as u16, b'a' as u16, b'g' as u16,
        b'e' as u16, b'_' as u16, b'n' as u16, b'v' as u16, b'm' as u16, b'e' as u16, b'_' as u16,
        b'a' as u16, b'h' as u16, b'c' as u16, b'i' as u16, b'.' as u16, b'a' as u16, b'd' as u16,
        b'm' as u16, 0,
    ];
    const DRV_NET_PATH: [u16; 25] = [
        b'\\' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b'\\' as u16, b'n' as u16, b'e' as u16, b't' as u16, b'_' as u16, b'e' as u16, b't' as u16,
        b'h' as u16, b'_' as u16, b'w' as u16, b'i' as u16, b'f' as u16, b'i' as u16, b'.' as u16,
        b'a' as u16, b'd' as u16, b'm' as u16, 0,
    ];
    const DRV_AUDIO_PATH: [u16; 22] = [
        b'\\' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b'\\' as u16, b'a' as u16, b'u' as u16, b'd' as u16, b'i' as u16, b'o' as u16, b'_' as u16,
        b'h' as u16, b'd' as u16, b'a' as u16, b'.' as u16, b'a' as u16, b'd' as u16, b'm' as u16, 0,
    ];
    const DRV_GPU_PATH: [u16; 24] = [
        b'\\' as u16, b'd' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'r' as u16,
        b'\\' as u16, b'g' as u16, b'p' as u16, b'u' as u16, b'_' as u16, b'd' as u16, b'i' as u16,
        b's' as u16, b'p' as u16, b'l' as u16, b'a' as u16, b'y' as u16, b'.' as u16, b'a' as u16,
        b'd' as u16, b'm' as u16, 0,
    ];
    const APP_TERM_PATH: [u16; 18] = [
        b'\\' as u16, b'a' as u16, b'p' as u16, b'p' as u16, b'\\' as u16, b't' as u16, b'e' as u16,
        b'r' as u16, b'm' as u16, b'i' as u16, b'n' as u16, b'a' as u16, b'l' as u16, b'.' as u16,
        b'a' as u16, b'e' as u16, b'p' as u16, 0,
    ];
    const APP_FF_PATH: [u16; 17] = [
        b'\\' as u16, b'a' as u16, b'p' as u16, b'p' as u16, b'\\' as u16, b'f' as u16, b'i' as u16,
        b'r' as u16, b'e' as u16, b'f' as u16, b'o' as u16, b'x' as u16, b'.' as u16, b'a' as u16,
        b'e' as u16, b'p' as u16, 0,
    ];
    const APP_FM_PATH: [u16; 21] = [
        b'\\' as u16, b'a' as u16, b'p' as u16, b'p' as u16, b'\\' as u16, b'f' as u16, b'i' as u16,
        b'l' as u16, b'e' as u16, b'm' as u16, b'a' as u16, b'n' as u16, b'a' as u16, b'g' as u16,
        b'e' as u16, b'r' as u16, b'.' as u16, b'a' as u16, b'e' as u16, b'p' as u16, 0,
    ];

    const ABI_CONTRACT_PATH: [u16; 26] = [
        b'\\' as u16, b's' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
        b'\\' as u16, b'a' as u16, b'b' as u16, b'a' as u16, b'n' as u16, b't' as u16, b'o' as u16,
        b'-' as u16, b'k' as u16, b'e' as u16, b'r' as u16, b'n' as u16, b'e' as u16, b'l' as u16,
        b'.' as u16, b'a' as u16, b'b' as u16, b'i' as u16, 0,
    ];
    if let Some((abi_ptr, abi_len)) = read_uefi_file(bs, root, ABI_CONTRACT_PATH.as_ptr()) {
        // SAFETY: `read_uefi_file` returned a valid pool buffer of length `abi_len`.
        let abi_slice = unsafe { core::slice::from_raw_parts(abi_ptr, abi_len) };
        if verify_abi9_contract(abi_slice) {
            puts(st, b"[ABI9 OK] Frozen abanto-kernel.abi verified\r\n");
        } else {
            puts(st, b"[ABI9 WARN] abanto-kernel.abi validation failed\r\n");
        }
        unsafe { let _ = ((*bs).free_pool)(abi_ptr); }
    } else {
        puts(st, b"[ABI9 WARN] \\system\\abanto-kernel.abi not found on ESP\r\n");
    }

    puts(st, b"[S4.3] Preloading \\driver\\hybrid_input.adm\r\n");
    let hybrid_mod = preload_fat_module(bs, root, DRV_HYBRID_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let os_mod = preload_fat_module(bs, root, OS_PATH.as_ptr(), AOS9_MAGIC, isa_id);
    let drv_mod = preload_fat_module(bs, root, DRV_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let gui_mod = preload_fat_module(bs, root, GUI_PATH.as_ptr(), AUI9_MAGIC, isa_id);
    let usb_mod = preload_fat_module(bs, root, DRV_USB_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let ps2_mod = preload_fat_module(bs, root, DRV_PS2_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let i2c_mod = preload_fat_module(bs, root, DRV_I2C_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let stor_mod = preload_fat_module(bs, root, DRV_STOR_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let net_mod = preload_fat_module(bs, root, DRV_NET_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let audio_mod = preload_fat_module(bs, root, DRV_AUDIO_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let gpu_mod = preload_fat_module(bs, root, DRV_GPU_PATH.as_ptr(), ADM9_MAGIC, isa_id);
    let term_mod = preload_fat_module(bs, root, APP_TERM_PATH.as_ptr(), AEP9_MAGIC, isa_id);
    let ff_mod = preload_fat_module(bs, root, APP_FF_PATH.as_ptr(), AEP9_MAGIC, isa_id);
    let fm_mod = preload_fat_module(bs, root, APP_FM_PATH.as_ptr(), AEP9_MAGIC, isa_id);

    record_critical_range(os_mod.base, os_mod.size);
    record_critical_range(drv_mod.base, drv_mod.size);
    record_critical_range(gui_mod.base, gui_mod.size);
    record_critical_range(hybrid_mod.base, hybrid_mod.size);
    record_critical_range(usb_mod.base, usb_mod.size);
    record_critical_range(ps2_mod.base, ps2_mod.size);
    record_critical_range(i2c_mod.base, i2c_mod.size);
    record_critical_range(stor_mod.base, stor_mod.size);
    record_critical_range(net_mod.base, net_mod.size);
    record_critical_range(audio_mod.base, audio_mod.size);
    record_critical_range(gpu_mod.base, gpu_mod.size);
    record_critical_range(term_mod.base, term_mod.size);
    record_critical_range(ff_mod.base, ff_mod.size);
    record_critical_range(fm_mod.base, fm_mod.size);

    puts(st, b"[S4.4] Binding DRV_HYBRID_INPUT_MOD & modules\r\n");
    unsafe {
        *DRV_HYBRID_INPUT_MOD.0.get() = hybrid_mod;
        *DRV_USB_MOD.0.get() = usb_mod;
        *DRV_PS2_MOD.0.get() = ps2_mod;
        *DRV_I2C_MOD.0.get() = i2c_mod;
        *DRV_STORAGE_MOD.0.get() = stor_mod;
        *DRV_NET_MOD.0.get() = net_mod;
        *DRV_AUDIO_MOD.0.get() = audio_mod;
        *DRV_GPU_MOD.0.get() = gpu_mod;
        *APP_TERM_MOD.0.get() = term_mod;
        *APP_FF_MOD.0.get() = ff_mod;
        *APP_FM_MOD.0.get() = fm_mod;
    }

    ctx.os_entry_addr = os_mod.entry;
    ctx.drv_entry_addr = drv_mod.entry;
    ctx.gui_entry_addr = gui_mod.entry;
    let in_mod = |m: LoadedModule| -> bool {
        m.base != 0 && m.size != 0 && m.entry >= m.base && m.entry < m.base.saturating_add(m.size)
    };
    let mods_ok = in_mod(os_mod) && in_mod(drv_mod) && in_mod(gui_mod);
    unsafe { *MODULES_VALIDATED.0.get() = if mods_ok { 1 } else { 0 } };

    puts(st, b"[S4.5] Modules validated; entering BOOT-1\r\n");
    puts(st, b"[BOOT-1] Profile saved & preloading hybrid_input.adm\r\n");

    // 9. [BOOT-2] Allocate executable RAM (`EfiLoaderCode`) & synthesize native machine code from AKB9-IR!
    puts(st, b"[BOOT-2] Synthesizing AKB9-IR native kernel\r\n");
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
    unsafe { let _ = ((*bs).free_pool)(ir_ptr); }

    ctx.ir_inst_count = ir_hdr.ir_inst_count;
    ctx.ir_crc32 = ir_hdr.ir_crc32;
    ctx.synthesized_bytes = synth_len as u32;
    ctx.cache_status = if cache_hit { CACHE_STATUS_HIT } else { CACHE_STATUS_READY };

    // Seal AKNC9 header & persist if ESP is writable.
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

    if esp_writable && !cache_hit {
        let cache_bytes = unsafe {
            core::slice::from_raw_parts(
                (cache_hdr as *const NativeCacheHeader).cast::<u8>(),
                core::mem::size_of::<NativeCacheHeader>(),
            )
        };
        let _ = try_write_uefi_file(root, CACHE_PATH.as_ptr(), cache_bytes);
    }
    unsafe { let _ = ((*root).close)(root); }

    // 10. [BOOT-3] Capture Memory Map & ExitBootServices, then jump into synthesized kernel!
    puts(st, b"[BOOT-3] Exiting UEFI BootServices & jumping to kernel\r\n");

    let fb_base = ctx.handoff.fb.phys_addr;
    let fb_stride = ctx.handoff.fb.stride_pixels;

    // Pre-allocate zeroed page-table pool before ExitBootServices (zero post-EBS allocation).
    let mut mmu_pool_phys: u64 = 0;
    if unsafe {
        ((*bs).allocate_pages)(
            EFI_ALLOCATE_ANY_PAGES,
            EFI_LOADER_DATA,
            MMU_PT_POOL_PAGES,
            &mut mmu_pool_phys,
        )
    } == EFI_SUCCESS && mmu_pool_phys != 0
    {
        let pool_bytes = (MMU_PT_POOL_PAGES * 4096) as u64;
        unsafe { write_bytes(mmu_pool_phys as *mut u8, 0, pool_bytes as usize) };
        MMU_PT_POOL_BASE.store(mmu_pool_phys, Ordering::Release);
        MMU_PT_POOL_SIZE.store(pool_bytes, Ordering::Release);
        record_critical_range(mmu_pool_phys, pool_bytes);
    }

    // Allocate a low < 1 MiB page for x86_64 AP INIT+SIPI real-mode trampoline before EBS.
    #[cfg(target_arch = "x86_64")]
    {
        let mut tramp_phys: u64 = 0x0009_0000;
        if unsafe {
            ((*bs).allocate_pages)(
                EFI_ALLOCATE_MAX_ADDRESS,
                EFI_LOADER_CODE,
                1,
                &mut tramp_phys,
            )
        } == EFI_SUCCESS
            && tramp_phys != 0
            && tramp_phys < 0x10_0000
        {
            smp::set_x86_trampoline_phys(tramp_phys);
            record_critical_range(tramp_phys, 4096);
        }
    }

    // Capture Memory Map & ExitBootServices (retry once per UEFI spec).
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
    BOOT_SERVICES_EXITED.store(true, Ordering::Release);
    PANIC_ST.store(null_mut(), Ordering::Release);
    // Re-install our own fault-guarded trap vectors now that BootServices has exited.
    let _ = trap::install_early_traps();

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
fn loader_panic(info: &PanicInfo<'_>) -> ! {
    let mut msg = [0u8; 160];
    let mut pos = 0usize;
    let head = b"[PANIC] ";
    let mut k = 0usize;
    while k < head.len() && pos < msg.len() {
        msg[pos] = head[k];
        pos += 1;
        k += 1;
    }
    if let Some(loc) = info.location() {
        let fbytes = loc.file().as_bytes();
        let max_file = 96usize;
        let start = fbytes.len().saturating_sub(max_file);
        let mut i = start;
        while i < fbytes.len() && pos < msg.len() {
            msg[pos] = fbytes[i];
            pos += 1;
            i += 1;
        }
        if pos < msg.len() {
            msg[pos] = b':';
            pos += 1;
        }
        let mut line = loc.line();
        let mut d = [0u8; 16];
        let mut dl = 0usize;
        if line == 0 {
            d[0] = b'0';
            dl = 1;
        } else {
            while line > 0 && dl < d.len() {
                d[dl] = b'0' + (line % 10) as u8;
                line /= 10;
                dl += 1;
            }
        }
        while dl > 0 && pos < msg.len() {
            dl -= 1;
            msg[pos] = d[dl];
            pos += 1;
        }
    } else {
        let unk = b"unknown";
        let mut i = 0usize;
        while i < unk.len() && pos < msg.len() {
            msg[pos] = unk[i];
            pos += 1;
            i += 1;
        }
    }
    if pos + 2 <= msg.len() {
        msg[pos] = b'\r';
        msg[pos + 1] = b'\n';
        pos += 2;
    }
    if !BOOT_SERVICES_EXITED.load(Ordering::Acquire) {
        let st = PANIC_ST.load(Ordering::Acquire);
        if !st.is_null() {
            puts(st, &msg[..pos]);
        }
    }
    let sctx = unsafe { &*SYNTH_CTX.0.get() };
    scan::emit_dynamic_serial(
        sctx.handoff.serial_addr_space,
        sctx.handoff.serial_base,
        &msg[..pos],
    );
    loop {
        core::hint::spin_loop();
    }
}
